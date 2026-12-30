//! Bot binary: `run | backtest | sweep | fetch-data | config | console | service | audit |
//! replay | research`.
//!
//! Safe by default: paper against testnet. Live trading requires
//! `mode = "live"`, `exchange.network = "live"`, and `--i-understand`.

mod audit;
mod books_lock;
mod config;
mod configure;
mod console;
mod cost_sweep;
mod date;
mod depeg;
mod dividends;
mod dsr;
mod filings;
mod gate;
mod guard_live;
mod logging;
mod macro_data;
mod macro_live;
mod paper_books;
mod preflight;
mod quotes;
mod replay;
mod research;
#[cfg(test)]
mod results_page;
mod service;
mod shutdown;
mod sources;
mod splits;
mod state;
mod stats;
mod sweep;
mod symbols;
mod telemetry;
mod wizard;

use anyhow::Context;
use backtest::{BacktestProvider, DataDir, HistorySource, PaperConfig, fetch, run_backtest};
use bot_core::{Decimal, InstrumentId, Interval, MarketEvent, Notional, Symbol, Timestamp};
use clap::{ArgGroup, Args, Parser, Subcommand};
use config::Venue;
use engine::EngineConfig;
use exchange::Provider;
use exchange::binance::reconcile::Orphans;
use exchange::binance::{
    BinanceConfig, BinanceSpotProvider, Credentials, Network, PUBLIC_DATA_URL, PublicClient,
    SpotExchange,
};
use exchange::max::paper::{MaxPaperConfig, MaxPaperProvider};
use exchange::max::public::MaxPublicClient;
use exchange::paper::{BpsSlippage, FeeAsset, FeeTable, RateFee};
use preflight::Route;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use storage::SqlStore;
use strategy::Params;

#[derive(Parser)]
#[command(
    name = "trade-bot",
    bin_name = "trade-bot",
    version,
    about = "Event-driven trading bot"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Download public Binance klines and instrument filters into the cache.
    FetchData(FetchArgs),
    /// Download market indicators (VIX, S&P 500 vs its 200-day average,
    /// US high-yield spread) from Cboe and FRED for the console. Keyless,
    /// display only.
    FetchMacro(macro_data::FetchMacroArgs),
    /// Replay cached klines through the engine with a paper broker.
    Backtest(Box<BacktestArgs>),
    /// Walk-forward test of a parameter grid: pick the best combination on
    /// each train window, score only that pick on the unseen window after.
    Sweep(Box<sweep::SweepArgs>),
    /// Trade on Binance: testnet or demo (`--paper`), mainnet only behind
    /// the live gate.
    Run(RunArgs),
    /// Local web console: edit script strategies, backtest them against
    /// buy-and-hold. Loopback only; places no orders.
    Console(console::ConsoleArgs),
    /// Write and check run configs: `list` strategies, `init` one from its
    /// example, `check` it as `run` would without connecting.
    Config {
        #[command(subcommand)]
        cmd: configure::ConfigCommand,
    },
    /// Run a config as an OS service (systemd user unit / launchd agent):
    /// started at boot or login, restarted after a failure.
    Service {
        #[command(subcommand)]
        cmd: service::ServiceCommand,
    },
    /// Check a run's books, read-only: replay every stored trade against
    /// the stored holdings, then compare with the account (balances,
    /// positions, trade history). Exit 1 on any disagreement.
    Audit(audit::AuditArgs),
    /// Explain why a run placed or refused an order: replay the run's
    /// bars from the cache through the engine around a time (or an order's
    /// client id), from the books' positions, and print each decision
    /// (position, the strategy's lines, signals, risk's sizing or refusal,
    /// the model's fill), then compare with the books. Read-only, offline.
    /// `replay backtest` explains a backtest's decision.
    Replay(replay::ReplayArgs),
    /// Write a dated research note on one stock: facts computed from the
    /// cache (and SEC filings with SEC_USER_AGENT set), prose by Claude,
    /// every figure checked against a cited fact. Costs an API call
    /// unless `--facts-only`.
    Research(research::ResearchArgs),
}

#[derive(Args)]
#[command(group(ArgGroup::new("network").args(["paper", "live"])))]
struct RunArgs {
    /// Trade fake balances on the configured network (testnet or demo).
    /// The default.
    #[arg(long)]
    paper: bool,
    /// Trade real money on mainnet. Also needs `mode = "live"` and
    /// `exchange.network = "live"` in config, and `--i-understand`.
    #[arg(long)]
    live: bool,
    /// Acknowledge that `--live` sends real orders.
    #[arg(long, requires = "live")]
    i_understand: bool,
    /// Cancel open orders this bot placed under another database (the
    /// startup refusal "missing from this database") instead of stopping.
    /// Their fills so far stay in the account, outside the books. Only for
    /// a lost database: if another instance is still running, it cancels
    /// that instance's orders.
    #[arg(long)]
    cancel_orphans: bool,
    /// Start although the kill switch stopped this strategy before
    /// (removes its marker under `data/kill-switch/`).
    #[arg(long)]
    clear_kill_switch: bool,
    /// Config file (default `BOT_CONFIG`, else config/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,
}

/// Opens (and migrates) `route`'s database ([`preflight::books_url`])
/// and checks it belongs to network `stamp` (`testnet`, `demo`, `live`,
/// or `paper` for a persisted local paper run). Takes the books' lock
/// first ([`books_lock`]): a second run on the same books is refused.
/// Keep the returned lock for the whole run.
async fn open_books(
    cfg: &config::Config,
    route: Route,
    stamp: &str,
) -> anyhow::Result<(Arc<SqlStore>, Option<books_lock::BooksLock>)> {
    let db = &cfg.db;
    let url = preflight::books_url(cfg, route)
        .context("a local paper run keeps no books on disk unless [paper] persist = true")?;
    if db.url.is_none() {
        // The default SQLite file lives under data/ (gitignored).
        std::fs::create_dir_all("data").context("creating data/")?;
    }
    let lock = books_lock::acquire(&url, Path::new("data"))?;
    if let Some(l) = &lock {
        tracing::debug!(lock = %l.path().display(), "books locked for this run");
    }
    let store = SqlStore::open(&url).await.context("opening the database")?;
    store.bind_network(stamp).await?;
    Ok((Arc::new(store), lock))
}

async fn run_bot(a: RunArgs, cfg: config::Config) -> anyhow::Result<()> {
    let route = preflight::route(&cfg, a.live, a.i_understand)?;
    if let Some(share) = cfg.exchange.rate_budget {
        // Before any client is built: every limiter takes the share then.
        let share = share
            .to_string()
            .parse::<f64>()
            .context("exchange.rate_budget")?;
        exchange::rate_limit::set_headroom(share)
            .map_err(|e| anyhow::anyhow!("exchange.rate_budget: {e}"))?;
    }
    share_rate_limits(&cfg).await?;
    // Held all run: no second bot on one symbol of this account.
    let _instrument_locks = instrument_locks(&cfg, route)?;
    match route {
        Route::UsdmOrders(network) => run_usdm_orders(cfg, network, a.cancel_orphans).await,
        Route::UsdmPaper => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: a local-fill paper run places no orders on Binance"
                );
            }
            run_usdm_paper(cfg).await
        }
        Route::Etoro(network) => run_etoro(cfg, network, false).await,
        Route::EtoroCfd(network) => run_etoro(cfg, network, true).await,
        Route::EtoroCfdPaper(network) => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: a CFD paper run places no orders on eToro"
                );
            }
            run_etoro_cfd_paper(cfg, network).await
        }
        Route::MaxPaper => {
            if a.cancel_orphans {
                tracing::warn!("--cancel-orphans ignored: a MAX paper run places no orders on MAX");
            }
            run_max_paper(cfg).await
        }
        Route::BinanceUsPaper => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: a Binance.US paper run places no orders on Binance.US"
                );
            }
            run_binance_us_paper(cfg).await
        }
        Route::OkxPaper => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: an OKX paper run places no orders on OKX"
                );
            }
            run_okx_paper(cfg).await
        }
        Route::OkxOrders(network) => run_okx(cfg, network, a.cancel_orphans).await,
        Route::AlpacaPaper => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: an Alpaca paper run places no orders on Alpaca"
                );
            }
            run_alpaca_paper(cfg).await
        }
        Route::BybitPaper => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: a Bybit paper run places no orders on Bybit"
                );
            }
            run_bybit_paper(cfg).await
        }
        Route::HyperliquidPaper => {
            if a.cancel_orphans {
                tracing::warn!(
                    "--cancel-orphans ignored: a Hyperliquid paper run places no orders on Hyperliquid"
                );
            }
            run_hyperliquid_paper(cfg).await
        }
        Route::Spot(_) | Route::BinanceUsOrders => run_spot(cfg, route, a.cancel_orphans).await,
    }
}

/// The account a run sends orders to: its keys' values (joined, to be
/// hashed, never written) and its network's name; `None` for local paper
/// runs (nothing shared: each has its own in-memory broker) and when the
/// keys are unset (the run's own credential check refuses it). Two env
/// names holding one key still name one account.
fn order_account(cfg: &config::Config, route: Route) -> Option<(String, String)> {
    let network = match route {
        Route::Spot(n)
        | Route::UsdmOrders(n)
        | Route::Etoro(n)
        | Route::EtoroCfd(n)
        | Route::OkxOrders(n) => n,
        Route::BinanceUsOrders => Network::Live,
        Route::UsdmPaper
        | Route::MaxPaper
        | Route::BinanceUsPaper
        | Route::OkxPaper
        | Route::AlpacaPaper
        | Route::BybitPaper
        | Route::HyperliquidPaper
        | Route::EtoroCfdPaper(_) => return None,
    };
    let (key, secret) = cfg.exchange.key_vars()?;
    let (Ok(key), Ok(secret)) = (std::env::var(key), std::env::var(secret)) else {
        return None;
    };
    Some((format!("{key}\n{secret}"), format!("{network:?}")))
}

/// The per-instrument account locks ([`books_lock::acquire_instruments`])
/// of a run that sends orders to an account ([`order_account`]); none
/// otherwise.
fn instrument_locks(
    cfg: &config::Config,
    route: Route,
) -> anyhow::Result<Vec<books_lock::BooksLock>> {
    let Some((account, network)) = order_account(cfg, route) else {
        return Ok(Vec::new());
    };
    books_lock::acquire_instruments(&cfg.whitelist, &account, &network, Path::new("data"))
}

/// The `[limits] share_url` Redis password, from the variable
/// `share_password_env` names: required off loopback.
fn share_password(
    cfg: &config::Config,
) -> anyhow::Result<Option<exchange::share_redis::SharePassword>> {
    let Some(var) = cfg.limits.share_password_var() else {
        return Ok(None);
    };
    let password = std::env::var(&var)
        .ok()
        .filter(|p| !p.is_empty())
        .map(exchange::share_redis::SharePassword::new);
    if password.is_none() && !cfg.limits.share_is_loopback() {
        anyhow::bail!(
            "[limits] share_url: {var} is not set (the Redis password comes from the \
             environment only; required off loopback)"
        );
    }
    Ok(password)
}

/// `[exchange] rate_limit_share`: connects to the `share_url` Redis and
/// installs it for every limiter built afterwards. Unreachable now → the
/// start is refused (a person is there to fix the config; mid-run the
/// limiters fall back to their own logs instead).
async fn share_rate_limits(cfg: &config::Config) -> anyhow::Result<()> {
    let (true, Some(url), Some(scope)) = (
        cfg.exchange.rate_limit_share,
        cfg.limits.share_url.as_deref(),
        cfg.exchange.rate_scope.as_deref(),
    ) else {
        return Ok(());
    };
    let password = share_password(cfg)?;
    let store = exchange::share_redis::RedisWindows::open(url, password.as_ref())
        .await
        .with_context(|| format!("exchange.rate_limit_share: the Redis at {url}"))?;
    exchange::rate_limit::set_share(Arc::new(store), scope);
    tracing::info!(%url, scope, "rate limits shared");
    Ok(())
}

/// `[limits] account_max` for an order route, with the reservations
/// every bot trading the same account (keys, network, venue:
/// [`books_lock::account_share_key`]) shares, so their orders together
/// stay under the cap: a folder on this machine, or the Redis at
/// `[limits] share_url` (password from `share_password_env`, required
/// unless the host is loopback).
fn account_max(
    cfg: &config::Config,
    route: Route,
) -> anyhow::Result<Option<exchange::account_cap::AccountMax>> {
    use exchange::account_cap::Share;
    let Some(max) = cfg.limits.account_max else {
        return Ok(None);
    };
    let venue = cfg.whitelist.first().map(|id| id.venue().to_string());
    let Some(((account, network), venue)) = order_account(cfg, route).zip(venue) else {
        return Ok(Some(exchange::account_cap::AccountMax::alone(max)));
    };
    let share = match &cfg.limits.share_url {
        Some(url) => {
            let password = share_password(cfg)?;
            Share::Redis {
                url: url.clone(),
                password,
                account: books_lock::account_share_key(&account, &network, &venue),
            }
        }
        _ => Share::Dir(books_lock::account_share_dir(
            &account,
            &network,
            &venue,
            Path::new("data"),
        )),
    };
    Ok(Some(exchange::account_cap::AccountMax {
        max,
        share: Some(share),
    }))
}

/// A Binance spot run on `network` (gated by [`preflight::route`]).
async fn run_spot(cfg: config::Config, route: Route, cancel_orphans: bool) -> anyhow::Result<()> {
    let (exchange, network) = match route {
        Route::BinanceUsOrders => (SpotExchange::BinanceUs, Network::Live),
        Route::Spot(n) => (SpotExchange::Binance, n),
        other => anyhow::bail!("not a spot route: {other:?}"),
    };
    // Hard error in every mode: fake-money networks need their own keys too.
    let creds = cfg.exchange.binance_credentials()?;
    let (books, _books_lock) = open_books(&cfg, route, config::network_name(network)).await?;
    // Fail before connecting: a public API without a token is refused.
    config::api_token(&cfg.api, std::env::var(config::API_TOKEN_VAR).ok())?;
    let provider = BinanceSpotProvider::new(
        BinanceConfig {
            exchange,
            network,
            rest_url: cfg.exchange.rest_url.clone(),
            ws_url: cfg.exchange.ws_url.clone(),
            interval: cfg.exchange.interval,
            http_timeout: std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            user_stream: cfg.exchange.user_stream,
            earn: cfg.earn.to_exchange(),
            account_max: account_max(&cfg, route)?,
        },
        creds,
        cfg.whitelist.clone(),
        books.clone(),
    )
    .with_orphans(if cancel_orphans {
        Orphans::Cancel
    } else {
        Orphans::Refuse
    });
    let (mut observer, resume, day) =
        observe_run(&cfg, books.clone(), config::network_name(network), None).await?;
    let indicators = macro_live::Setup::from_config(&cfg)?;
    let fed = macro_live::WithIndicators::new(&provider, indicators);
    let fed = guard_live::WithGuards::new(&fed, guard_live::sources(&cfg)?);
    // The fills booked after the resumed state reach the strategy.
    let fed = exchange::fills_mark::WithFillsMark::new(
        &fed,
        books.clone(),
        resume.as_ref().and_then(|r| r.fills_mark),
        cfg.whitelist.clone(),
    );
    let resume = resume.map(|r| r.state);
    let params = Params::new(cfg.strategy.params);
    let mut strategy = strategy::build(&cfg.strategy.name, &params)?;
    let engine_cfg = EngineConfig {
        whitelist: cfg.whitelist,
        history_len: cfg.engine.history_len,
        delist_exit: cfg.engine.delist_exit(),
        kill_switch: cfg.engine.kill_switch(),
        filings: cfg.filings.gate(),
        depeg: cfg.depeg.gate(),
        max_exposure: cfg.limits.max_exposure,
        exposure_groups: cfg.limits.groups().to_vec(),
        daily_loss: cfg.engine.daily_loss(),
        daily_resume: day,
        stale_after_bars: cfg.engine.stale_after_bars,
    };
    match (exchange, network) {
        (SpotExchange::BinanceUs, _) => eprintln!(
            "LIVE: sending real orders to Binance.US (this bot has never been run against it)"
        ),
        (SpotExchange::Binance, Network::Live) => {
            eprintln!("LIVE: sending real orders to Binance mainnet")
        }
        _ => {}
    }
    tracing::info!(provider = provider.id(), strategy = %cfg.strategy.name, run_tag = provider.run_tag(), "starting");
    let outcome = tokio::select! {
        r = engine::run_observed(&fed, strategy.as_mut(), params, &engine_cfg, &mut observer, resume) => r.map(Some),
        s = shutdown::signal() => {
            eprintln!("{}: stopping; cancelling open orders (signal again to skip)", s?);
            Ok(None)
        }
    };
    // However the run ended, no order may be left working on the venue
    // with no strategy watching it.
    let closed = match shutdown::close_out_unless(provider.close_out(), shutdown::signal()).await {
        shutdown::CloseOut::Done(r) => r.map_err(anyhow::Error::from),
        shutdown::CloseOut::Abandoned(s) => Err(anyhow::anyhow!(
            "{s} during close-out: abandoned; orders may still be open on Binance \
             until the next start reconciles them"
        )),
    };
    match &closed {
        Ok(c) => tracing::info!(
            orders_closed = c.orders_closed,
            fills_recovered = c.fills_recovered,
            "closed out open orders"
        ),
        Err(e) => eprintln!("could not close out open orders: {e}; check the account"),
    }
    observer.finish_state().await;
    let killed = finish_run(outcome?);
    closed?;
    tripped(killed)
}

/// Orders on OKX spot on `network` (gated by [`preflight::route`]):
/// demo trading on testnet / demo, production on live. Books per
/// network (`data/<network>-okx.db`), reconcile at start and at exit,
/// strategy state and the API as on Binance spot.
async fn run_okx(
    cfg: config::Config,
    network: Network,
    cancel_orphans: bool,
) -> anyhow::Result<()> {
    use exchange::okx::provider::{OkxConfig, OkxProvider};
    use exchange::okx::signed::Env;
    let creds = cfg.exchange.okx_credentials()?;
    let route = Route::OkxOrders(network);
    let (books, _books_lock) = open_books(&cfg, route, config::network_name(network)).await?;
    config::api_token(&cfg.api, std::env::var(config::API_TOKEN_VAR).ok())?;
    let env = if network == Network::Live {
        Env::Live
    } else {
        Env::Demo
    };
    let provider = OkxProvider::new(
        OkxConfig {
            env,
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
            cancel_after: preflight::cancel_after(&cfg, route)?,
            account_max: account_max(&cfg, route)?,
        },
        creds,
        cfg.whitelist.clone(),
        books.clone(),
    )
    .with_orphans(if cancel_orphans {
        Orphans::Cancel
    } else {
        Orphans::Refuse
    });
    let (mut observer, resume, day) =
        observe_run(&cfg, books.clone(), config::network_name(network), None).await?;
    let indicators = macro_live::Setup::from_config(&cfg)?;
    let fed = macro_live::WithIndicators::new(&provider, indicators);
    let fed = guard_live::WithGuards::new(&fed, guard_live::sources(&cfg)?);
    let fed = exchange::fills_mark::WithFillsMark::new(
        &fed,
        books.clone(),
        resume.as_ref().and_then(|r| r.fills_mark),
        cfg.whitelist.clone(),
    );
    let resume = resume.map(|r| r.state);
    let params = Params::new(cfg.strategy.params);
    let mut strategy = strategy::build(&cfg.strategy.name, &params)?;
    let engine_cfg = EngineConfig {
        whitelist: cfg.whitelist,
        history_len: cfg.engine.history_len,
        delist_exit: cfg.engine.delist_exit(),
        kill_switch: cfg.engine.kill_switch(),
        filings: cfg.filings.gate(),
        depeg: cfg.depeg.gate(),
        max_exposure: cfg.limits.max_exposure,
        exposure_groups: cfg.limits.groups().to_vec(),
        daily_loss: cfg.engine.daily_loss(),
        daily_resume: day,
        stale_after_bars: cfg.engine.stale_after_bars,
    };
    if env == Env::Live {
        eprintln!("LIVE: sending real orders to OKX");
    }
    tracing::info!(provider = provider.id(), strategy = %cfg.strategy.name, run_tag = provider.run_tag(), "starting");
    let outcome = tokio::select! {
        r = engine::run_observed(&fed, strategy.as_mut(), params, &engine_cfg, &mut observer, resume) => r.map(Some),
        s = shutdown::signal() => {
            eprintln!("{}: stopping; cancelling open orders (signal again to skip)", s?);
            Ok(None)
        }
    };
    let closed = match shutdown::close_out_unless(provider.close_out(), shutdown::signal()).await {
        shutdown::CloseOut::Done(r) => r.map_err(anyhow::Error::from),
        shutdown::CloseOut::Abandoned(s) => Err(anyhow::anyhow!(
            "{s} during close-out: abandoned; orders may still be open on OKX \
             until the next start reconciles them"
        )),
    };
    match &closed {
        Ok(c) => tracing::info!(
            orders_closed = c.orders_closed,
            fills_recovered = c.fills_recovered,
            "closed out open orders"
        ),
        Err(e) => eprintln!("could not close out open orders: {e}; check the account"),
    }
    observer.finish_state().await;
    let killed = finish_run(outcome?);
    closed?;
    tripped(killed)
}

/// A paper run on MAX: MAX's live klines, the local paper broker. No key is
/// read and no order leaves the process. Books in memory (every run starts
/// flat, no state resume) unless `[paper] persist` ([`run_local_paper`]).
async fn run_max_paper(cfg: config::Config) -> anyhow::Result<()> {
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"max\" needs a [paper] section")?;
    let provider = MaxPaperProvider::new(
        MaxPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
            fees: paper_fee(
                paper,
                FeeAsset::Received,
                "MAX",
                Some(
                    MaxPublicClient::with_timeout(
                        exchange::max::REST_URL,
                        std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
                    )
                    .base_fees(),
                ),
                (
                    MAX_VIP0_FEES.0,
                    MAX_VIP0_FEES.1,
                    "MAX VIP 0 as read 2026-12-21",
                ),
            )
            .await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
        },
        cfg.whitelist.clone(),
    );
    run_local_paper(
        &cfg,
        &provider,
        Route::MaxPaper,
        "starting: MAX prices, local paper fills, nothing sent to MAX",
    )
    .await
}

/// A Binance.US paper run: as [`run_max_paper`] on Binance.US's live bars
/// (no testnet, so no orders); fees in the received asset.
async fn run_binance_us_paper(cfg: config::Config) -> anyhow::Result<()> {
    use exchange::binance::us_paper::{UsPaperConfig, UsPaperProvider};
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"binance-us\" needs a [paper] section")?;
    let provider = UsPaperProvider::new(
        UsPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
            fees: paper_fee(
                paper,
                FeeAsset::Received,
                "Binance.US",
                None::<std::future::Ready<Result<(Decimal, Decimal), exchange::ExchangeError>>>,
                (
                    Decimal::ZERO,
                    BINANCE_US_TAKER_FEE,
                    "Binance.US 0% maker / 0.02% taker, announced 2026-04-22 (unverified)",
                ),
            )
            .await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
        },
        cfg.whitelist.clone(),
    );
    run_local_paper(
        &cfg,
        &provider,
        Route::BinanceUsPaper,
        "starting: Binance.US prices, local paper fills, nothing sent to Binance.US",
    )
    .await
}

/// An OKX paper run: as [`run_max_paper`] on OKX's live candles (no orders
/// on OKX yet); fees in the received asset, as OKX charges spot fees.
async fn run_okx_paper(cfg: config::Config) -> anyhow::Result<()> {
    use exchange::okx::paper::{OkxPaperConfig, OkxPaperProvider};
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"okx\" needs a [paper] section")?;
    let provider = OkxPaperProvider::new(
        OkxPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
            fees: paper_fee(
                paper,
                FeeAsset::Received,
                "OKX",
                None::<std::future::Ready<Result<(Decimal, Decimal), exchange::ExchangeError>>>,
                (
                    OKX_MAKER_FEE,
                    OKX_TAKER_FEE,
                    "OKX Regular user 0.08% maker / 0.1% taker, fee page 2026-12-23 (unverified)",
                ),
            )
            .await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
        },
        cfg.whitelist.clone(),
    );
    run_local_paper(
        &cfg,
        &provider,
        Route::OkxPaper,
        "starting: OKX prices, local paper fills, nothing sent to OKX",
    )
    .await
}

/// An Alpaca paper run: as [`run_okx_paper`] on Alpaca's IEX bars (polled;
/// no orders on Alpaca yet), keyed (Alpaca serves bars only to a key),
/// with the known splits and dividends replayed; fees in USD, none by
/// default (no commission).
async fn run_alpaca_paper(cfg: config::Config) -> anyhow::Result<()> {
    use exchange::alpaca::paper::{AlpacaPaperConfig, AlpacaPaperProvider};
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"alpaca\" needs a [paper] section")?;
    let alpaca = cfg.alpaca.clone().unwrap_or_default();
    let (key_var, secret_var) = cfg.exchange.key_vars().context("Alpaca reads a key")?;
    let keys = exchange::alpaca::AlpacaKeys::from_env_named(&key_var, &secret_var)?;
    let venue = cfg.exchange.venue.id();
    let provider = AlpacaPaperProvider::new(
        AlpacaPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: std::time::Duration::from_secs(cfg.exchange.http_timeout_secs),
            account: alpaca.account.account(),
            fees: paper_fee(
                paper,
                FeeAsset::Quote,
                "Alpaca",
                None::<std::future::Ready<Result<(Decimal, Decimal), exchange::ExchangeError>>>,
                (
                    Decimal::ZERO,
                    Decimal::ZERO,
                    "Alpaca: no commission on US stocks (FINRA TAF / CAT on sells unmodelled)",
                ),
            )
            .await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
            splits: splits::load(&venue, alpaca.splits_file.as_deref())?,
            dividends: dividends::for_run(&venue)?,
            dividend_terms: alpaca.dividend_terms()?,
        },
        cfg.whitelist.clone(),
        keys,
    );
    run_local_paper(
        &cfg,
        &provider,
        Route::AlpacaPaper,
        "starting: Alpaca bars, local paper fills, nothing sent to Alpaca",
    )
    .await
}

/// A Bybit paper run: as [`run_okx_paper`] on Bybit's live candles (no
/// orders on Bybit); fees in the received asset, as Bybit charges spot
/// fees, per pair ([`bybit_paper_fees`]).
async fn run_bybit_paper(cfg: config::Config) -> anyhow::Result<()> {
    use exchange::bybit::paper::{BybitPaperConfig, BybitPaperProvider};
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"bybit\" needs a [paper] section")?;
    let http_timeout = std::time::Duration::from_secs(cfg.exchange.http_timeout_secs);
    let client =
        exchange::bybit::BybitPublicClient::with_timeout(exchange::bybit::REST_URL, http_timeout);
    let provider = BybitPaperProvider::new(
        BybitPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: std::time::Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout,
            fees: bybit_paper_fees(paper, &client, &cfg.whitelist).await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
        },
        cfg.whitelist.clone(),
    );
    run_local_paper(
        &cfg,
        &provider,
        Route::BybitPaper,
        "starting: Bybit prices, local paper fills, nothing sent to Bybit",
    )
    .await
}

/// A Bybit paper run's fees, in the received asset: `[paper] fee` (one
/// rate, both sides, every pair) when set, else each pair's VIP 0 rate from
/// Bybit's published tables for its class
/// ([`exchange::bybit::published_fee`]: crypto 0.1%, fiat 0.15% / 0.2%,
/// Adventure Zone / xStocks 0.2%), logged per pair (unverified: Bybit's
/// fee endpoint needs a key).
async fn bybit_paper_fees(
    paper: &config::PaperSection,
    client: &exchange::bybit::BybitPublicClient,
    whitelist: &[InstrumentId],
) -> anyhow::Result<FeeTable> {
    use exchange::paper::FeeRule;
    let rate = |maker, taker| {
        RateFee::new(maker, taker, FeeAsset::Received)
            .map(FeeRule::Rate)
            .context("paper.fee must be in [0, 1)")
    };
    if let Some(f) = paper.fee {
        tracing::info!(maker = %f, taker = %f, source = "[paper] fee", "paper fee");
        return Ok(FeeTable::new(rate(f, f)?));
    }
    let mut table = FeeTable::new(FeeRule::Rate(RateFee::zero()));
    for id in whitelist {
        let f = client
            .market(id.symbol())
            .await
            .with_context(|| format!("{id}: Bybit pair (or set [paper] fee)"))?
            .fee();
        tracing::info!(
            instrument = %id,
            maker = %f.maker,
            taker = %f.taker,
            table = f.table,
            "paper fee: Bybit VIP 0 published rate, 2026-12-24 (unverified)"
        );
        table = table.with(id.clone(), rate(f.maker, f.taker)?);
    }
    Ok(table)
}

/// A Hyperliquid perp paper run: its live candles and funding, the local
/// perp broker with `[paper]` costs and `[perp]` leverage and margin over
/// brackets from Hyperliquid's keyless margin tables ([`hyperliquid_terms`]),
/// clearance `[perp] clearance` else 0 (Hyperliquid charges none). No key,
/// no wallet; books as [`run_local_paper`]; nothing sent to Hyperliquid but
/// info requests.
async fn run_hyperliquid_paper(cfg: config::Config) -> anyhow::Result<()> {
    use exchange::hyperliquid::paper::{HyperliquidPaperConfig, HyperliquidPaperProvider};
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"hyperliquid\" needs a [paper] section")?;
    let perp = cfg
        .perp
        .as_ref()
        .context("exchange.venue = \"hyperliquid\" needs a [perp] section")?;
    let http_timeout = Duration::from_secs(cfg.exchange.http_timeout_secs);
    let client = Arc::new(HyperliquidPaperProvider::client(http_timeout));
    let terms = hyperliquid_terms(perp, &client, &cfg.whitelist).await?;
    let provider = HyperliquidPaperProvider::new(
        HyperliquidPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout,
            fees: hyperliquid_paper_fees(paper)?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
            terms,
            clearance: perp.clearance.unwrap_or(Decimal::ZERO),
        },
        cfg.whitelist.clone(),
        client,
    );
    run_local_paper(
        &cfg,
        &provider,
        Route::HyperliquidPaper,
        "starting: Hyperliquid perp prices and funding, local paper fills and margin, nothing sent to Hyperliquid",
    )
    .await
}

/// Each whitelisted coin's paper terms: `[perp]` leverage and margin mode
/// (per symbol where set) over the coin's brackets. Refused before any
/// trade: leverage above the coin's `maxLeverage`, cross margin on an
/// isolated-only coin.
async fn hyperliquid_terms(
    perp: &config::PerpSection,
    client: &exchange::hyperliquid::HyperliquidClient,
    whitelist: &[InstrumentId],
) -> anyhow::Result<std::collections::HashMap<InstrumentId, exchange::paper::PerpTerms>> {
    let mut terms = std::collections::HashMap::new();
    for id in whitelist {
        let coin = client
            .coin(id.symbol())
            .await
            .with_context(|| format!("{id}: Hyperliquid perpetual"))?;
        let m = perp.margin_for(id);
        anyhow::ensure!(
            m.leverage <= coin.max_leverage,
            "{id}: Hyperliquid allows at most {}x on {}",
            coin.max_leverage,
            coin.coin
        );
        anyhow::ensure!(
            !(coin.only_isolated && m.mode == bot_core::margin::MarginMode::Cross),
            "{id}: Hyperliquid trades {} isolated only; set its margin = \"isolated\"",
            coin.coin
        );
        terms.insert(
            id.clone(),
            exchange::paper::PerpTerms {
                leverage: m.leverage,
                mode: m.mode,
                brackets: coin.brackets.clone(),
                close_out: None,
            },
        );
    }
    Ok(terms)
}

/// A Hyperliquid paper run's fee, in USDC: `[paper] fee` (both sides) when
/// set, else the base-tier perps rate the docs publish (0.015% maker /
/// 0.045% taker, unverified: an account's rate depends on its volume and
/// staking), logged.
fn hyperliquid_paper_fees(paper: &config::PaperSection) -> anyhow::Result<FeeTable> {
    use exchange::hyperliquid::{BASE_MAKER_FEE, BASE_TAKER_FEE};
    let (maker, taker, source) = match paper.fee {
        Some(f) => (f, f, "[paper] fee"),
        None => (
            BASE_MAKER_FEE,
            BASE_TAKER_FEE,
            "Hyperliquid base tier, docs 2026-12-25 (unverified)",
        ),
    };
    tracing::info!(%maker, %taker, source, "paper fee");
    let rule = RateFee::new(maker, taker, FeeAsset::Quote)
        .map(exchange::paper::FeeRule::Rate)
        .context("paper.fee must be in [0, 1)")?;
    Ok(FeeTable::new(rule))
}

/// The engine over a local paper `provider` (live prices, local paper
/// broker): indicators, observer, stop on a signal, kill switch. Books in
/// memory (the API reads in-memory books fed from the run; every run
/// starts flat, no state resume), unless `[paper] persist`: then in
/// `route`'s paper database ([`preflight::books_url`], stamped `paper`),
/// written every event and restored at start
/// ([`exchange::paper_books`]), with strategy state saved and resumed
/// and the API over those books, as a run with orders.
async fn run_local_paper<P: exchange::Provider + Sync>(
    cfg: &config::Config,
    provider: &P,
    route: Route,
    start: &str,
) -> anyhow::Result<()> {
    let indicators = macro_live::Setup::from_config(cfg)?;
    let params = Params::new(cfg.strategy.params.clone());
    let mut strategy = strategy::build(&cfg.strategy.name, &params)?;
    let mut engine_cfg = EngineConfig {
        whitelist: cfg.whitelist.clone(),
        history_len: cfg.engine.history_len,
        delist_exit: cfg.engine.delist_exit(),
        kill_switch: cfg.engine.kill_switch(),
        filings: cfg.filings.gate(),
        depeg: cfg.depeg.gate(),
        max_exposure: cfg.limits.max_exposure,
        exposure_groups: cfg.limits.groups().to_vec(),
        daily_loss: cfg.engine.daily_loss(),
        stale_after_bars: cfg.engine.stale_after_bars,
        ..Default::default()
    };
    if !cfg.paper.as_ref().is_some_and(|p| p.persist) {
        let fed = macro_live::WithIndicators::new(provider, indicators);
        let fed = guard_live::WithGuards::new(&fed, guard_live::sources(cfg)?);
        telemetry::start(cfg);
        let mut observer = paper_observer(cfg).await?;
        tracing::info!(
            provider = provider.id(),
            strategy = %cfg.strategy.name,
            "{start}"
        );
        let outcome = tokio::select! {
            r = engine::run_observed(&fed, strategy.as_mut(), params, &engine_cfg, &mut observer, None) => r.map(Some),
            s = shutdown::signal() => {
                eprintln!("{}: stopping", s?);
                Ok(None)
            }
        };
        let killed = finish_run(outcome?);
        return tripped(killed);
    }
    let (books, _books_lock) = open_books(cfg, route, preflight::PAPER_NETWORK).await?;
    let (mut observer, resume, day) =
        observe_run(cfg, books.clone(), preflight::PAPER_NETWORK, None).await?;
    // In-memory books start flat every run: only books on disk keep a day.
    engine_cfg.daily_resume = day;
    let paper =
        exchange::paper_books::WithPaperBooks::new(provider, books.clone(), cfg.whitelist.clone());
    // The fills booked after the resumed state reach the strategy.
    let marked = exchange::fills_mark::WithFillsMark::new(
        &paper,
        books.clone(),
        resume.as_ref().and_then(|r| r.fills_mark),
        cfg.whitelist.clone(),
    );
    let fed = macro_live::WithIndicators::new(&marked, indicators);
    let fed = guard_live::WithGuards::new(&fed, guard_live::sources(cfg)?);
    let resume = resume.map(|r| r.state);
    tracing::info!(
        provider = provider.id(),
        strategy = %cfg.strategy.name,
        books = %preflight::books_url(cfg, route).unwrap_or_default(),
        "{start}; paper books on disk"
    );
    let outcome = tokio::select! {
        r = engine::run_observed(&fed, strategy.as_mut(), params, &engine_cfg, &mut observer, resume) => r.map(Some),
        s = shutdown::signal() => {
            eprintln!("{}: stopping", s?);
            Ok(None)
        }
    };
    observer.finish_state().await;
    let killed = finish_run(outcome?);
    tripped(killed)
}

/// A USDⓈ-M paper run: live futures prices and funding, the local perp
/// broker with `[paper]` costs and `[perp]` margin; brackets read from
/// the account (signed, keys from env). Books as [`run_local_paper`];
/// nothing sent to Binance but data requests.
async fn run_usdm_paper(cfg: config::Config) -> anyhow::Result<()> {
    use exchange::binance::usdm_paper::{UsdmPaperConfig, UsdmPaperProvider};
    let paper = cfg
        .paper
        .as_ref()
        .context("exchange.venue = \"binance-usdm\" needs a [paper] section")?;
    let perp = cfg
        .perp
        .as_ref()
        .context("exchange.venue = \"binance-usdm\" needs a [perp] section")?;
    let signed = usdm_signed(perp.brackets_from, cfg.exchange.binance_credentials()?)
        .context("a perpetual paper run reads the account's margin brackets (signed)")?;
    let mut terms = std::collections::HashMap::new();
    for id in &cfg.whitelist {
        let brackets = exchange::binance::usdm::brackets(&signed, id.symbol())
            .await
            .with_context(|| format!("{id}: margin brackets"))?;
        let m = perp.margin_for(id);
        terms.insert(
            id.clone(),
            exchange::paper::PerpTerms {
                leverage: m.leverage,
                mode: m.mode,
                brackets,
                close_out: None,
            },
        );
    }
    let provider = UsdmPaperProvider::new(
        UsdmPaperConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: Duration::from_secs(cfg.exchange.http_timeout_secs),
            fees: usdm_paper_fees(paper, &signed, &cfg.whitelist).await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
            terms,
            clearance: perp.clearance,
        },
        cfg.whitelist.clone(),
    );
    tracing::info!(leverage = perp.leverage, "perpetual paper margin");
    run_local_paper(
        &cfg,
        &provider,
        Route::UsdmPaper,
        "starting: Binance futures prices and funding, local paper fills and margin, nothing sent to Binance",
    )
    .await
}

/// Serves the read-only API (and its dashboard, if asked) over `books`
/// when `[api]` enables it; the sender for the live view, or `None` when
/// off. A bind failure is a warning: the API never stops trading.
async fn serve_api(
    cfg: &config::Config,
    books: Arc<dyn api::ApiBooks>,
    network: &str,
    token: Option<String>,
    quotes: Option<tokio::sync::watch::Receiver<Vec<api::LiveQuote>>>,
) -> Option<api::LiveFeed> {
    if !cfg.api.enabled {
        return None;
    }
    let (tx, rx) = tokio::sync::watch::channel(None);
    // The dashboard's chart: as many bars per instrument as the strategy sees.
    let candles = api::CandleHistory::new(cfg.engine.history_len);
    let state = api::ApiState {
        info: api::RunInfo {
            network: network.to_owned(),
            strategy: cfg.strategy.name.clone(),
            started_at: now(),
        },
        live: rx,
        books,
        token,
        dashboard: cfg.api.dashboard,
        quotes,
        candles: candles.clone(),
        overlay: if cfg.api.dashboard {
            chart_overlay(cfg)
        } else {
            None
        },
    };
    match api::serve(cfg.api.listen, state).await {
        Ok(addr) if cfg.api.dashboard => {
            tracing::info!(%addr, url = %format!("http://{addr}/"), chart = %format!("http://{addr}/chart"), "API listening; dashboard at /, full-window chart at /chart")
        }
        Ok(addr) => tracing::info!(%addr, "API listening"),
        Err(e) => {
            tracing::warn!(error = %e, listen = %cfg.api.listen, "API not started; trading continues");
        }
    }
    Some(api::LiveFeed {
        snapshot: tx,
        candles,
    })
}

/// The dashboard's strategy lines ([`api::ChartOverlay`]): a strategy built
/// afresh from the run's name and params, apart from the one the engine
/// drives, and asked only for `overlay` / `overlay_panes` (pure functions
/// of the bars passed and the params), each bar from at most
/// `history_len` bars up to it, as the engine's history. The running
/// strategy object and its state are never reached. `None` when it can't
/// be built (the run's own build reports why).
fn chart_overlay(cfg: &config::Config) -> Option<api::ChartOverlay> {
    let s = strategy::build(
        &cfg.strategy.name,
        &Params::new(cfg.strategy.params.clone()),
    )
    .ok()?;
    let s = std::sync::Mutex::new(s);
    let history_len = cfg.engine.history_len;
    Some(Arc::new(move |id, bars| {
        let s = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        strategy::chart_lines(s.as_ref(), id, bars, 0..bars.len(), history_len)
    }))
}

/// The observer of a local paper run without `[paper] persist` (no
/// database): metrics, and the API over in-memory books fed from its
/// snapshots ([`paper_books`]); network shown as `paper`. No state saved:
/// the broker starts flat every run.
async fn paper_observer(cfg: &config::Config) -> anyhow::Result<telemetry::RunObserver> {
    let mut observer = telemetry::RunObserver {
        include_money: cfg.metrics.include_money,
        live: None,
        state: None,
        day: None,
        paper: None,
    };
    if cfg.api.enabled {
        let token = config::api_token(&cfg.api, std::env::var(config::API_TOKEN_VAR).ok())?;
        let books = Arc::new(
            SqlStore::in_memory()
                .await
                .context("the API's in-memory books")?,
        );
        observer.live = serve_api(cfg, books.clone(), "paper", token, None).await;
        observer.paper = Some(paper_books::Recorder::start(books));
    }
    Ok(observer)
}

/// What a run with books observes: saved strategy state (loaded for
/// resume under the same params, then written after every event), the
/// daily loss limit's day (`[engine] daily_loss`: loaded for resume,
/// written when it changes, in the same books: the P&L it measures from
/// is theirs), the metrics exporter, and the read-only API when `[api]`
/// enables it (a bind failure is a warning; the API never stops trading).
async fn observe_run(
    cfg: &config::Config,
    books: Arc<SqlStore>,
    network: &str,
    quotes: Option<tokio::sync::watch::Receiver<Vec<api::LiveQuote>>>,
) -> anyhow::Result<(
    telemetry::RunObserver,
    Option<state::Resume>,
    Option<engine::DayMark>,
)> {
    let api_token = config::api_token(&cfg.api, std::env::var(config::API_TOKEN_VAR).ok())?;
    let state_hash = state::params_hash(&cfg.strategy.name, &cfg.strategy.params);
    let resume = state::load(&*books, &cfg.strategy.name, &state_hash).await?;
    if resume.is_some() {
        tracing::info!("resuming saved strategy state");
    }
    let saver = state::Saver::start(
        books.clone(),
        cfg.strategy.name.clone(),
        state_hash,
        resume.clone(),
        now,
    );
    let (day, day_saver) = match cfg.engine.daily_loss() {
        Some(_) => {
            let day = state::load_day(&*books).await?;
            (day, Some(state::day_saver(books.clone(), day, now)))
        }
        None => (None, None),
    };
    telemetry::start(cfg);
    let live = serve_api(cfg, books, network, api_token, quotes).await;
    Ok((
        telemetry::RunObserver {
            include_money: cfg.metrics.include_money,
            live,
            state: Some(saver),
            day: day_saver,
            paper: None,
        },
        resume,
        day,
    ))
}

/// A USDⓈ-M run with orders on `network`'s futures exchange (gated by
/// the caller): account set up to `[perp]`, reconciled at start, open
/// orders cancelled at exit (positions stay open on Binance). Books in
/// their own database (`data/<network>-usdm.db` unless `db.url`), so a
/// spot run never meets a futures journal row. Strategy state and the
/// API as a spot run ([`observe_run`]).
async fn run_usdm_orders(
    cfg: config::Config,
    network: Network,
    cancel_orphans: bool,
) -> anyhow::Result<()> {
    use exchange::binance::usdm_live::{UsdmConfig, UsdmProvider};
    let perp = cfg
        .perp
        .as_ref()
        .context("exchange.venue = \"binance-usdm\" needs a [perp] section")?;
    let creds = cfg.exchange.binance_credentials()?;
    let (books, _books_lock) = open_books(
        &cfg,
        Route::UsdmOrders(network),
        config::network_name(network),
    )
    .await?;
    let books_ref = books.clone();
    let provider = UsdmProvider::new(
        UsdmConfig {
            network,
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: Duration::from_secs(cfg.exchange.max_outage_secs),
            http_timeout: Duration::from_secs(cfg.exchange.http_timeout_secs),
            leverage: perp.leverage,
            mode: perp.margin,
            per_symbol: perp.overrides().clone(),
            cancel_after: preflight::cancel_after(&cfg, Route::UsdmOrders(network))?,
            account_max: account_max(&cfg, Route::UsdmOrders(network))?,
        },
        creds,
        cfg.whitelist.clone(),
        books,
    )
    .with_orphans(if cancel_orphans {
        Orphans::Cancel
    } else {
        Orphans::Refuse
    });
    let (mut observer, resume, day) =
        observe_run(&cfg, books_ref.clone(), config::network_name(network), None).await?;
    let indicators = macro_live::Setup::from_config(&cfg)?;
    let fed = macro_live::WithIndicators::new(&provider, indicators);
    let fed = guard_live::WithGuards::new(&fed, guard_live::sources(&cfg)?);
    // The fills booked after the resumed state reach the strategy.
    let fed = exchange::fills_mark::WithFillsMark::new(
        &fed,
        books_ref.clone(),
        resume.as_ref().and_then(|r| r.fills_mark),
        cfg.whitelist.clone(),
    );
    let resume = resume.map(|r| r.state);
    let params = Params::new(cfg.strategy.params);
    let mut strategy = strategy::build(&cfg.strategy.name, &params)?;
    let engine_cfg = EngineConfig {
        whitelist: cfg.whitelist,
        history_len: cfg.engine.history_len,
        delist_exit: cfg.engine.delist_exit(),
        kill_switch: cfg.engine.kill_switch(),
        filings: cfg.filings.gate(),
        depeg: cfg.depeg.gate(),
        max_exposure: cfg.limits.max_exposure,
        exposure_groups: cfg.limits.groups().to_vec(),
        daily_loss: cfg.engine.daily_loss(),
        daily_resume: day,
        stale_after_bars: cfg.engine.stale_after_bars,
    };
    if network == Network::Live {
        eprintln!("LIVE: sending real orders to Binance USDⓈ-M futures");
    }
    tracing::info!(
        provider = provider.id(),
        network = config::network_name(network),
        strategy = %cfg.strategy.name,
        leverage = perp.leverage,
        run_tag = provider.run_tag(),
        "starting"
    );
    let outcome = tokio::select! {
        r = engine::run_observed(&fed, strategy.as_mut(), params, &engine_cfg, &mut observer, resume) => r.map(Some),
        s = shutdown::signal() => {
            eprintln!("{}: stopping; cancelling open orders (signal again to skip)", s?);
            Ok(None)
        }
    };
    let closed = match shutdown::close_out_unless(provider.close_out(), shutdown::signal()).await {
        shutdown::CloseOut::Done(r) => r.map_err(anyhow::Error::from),
        shutdown::CloseOut::Abandoned(s) => Err(anyhow::anyhow!(
            "{s} during close-out: abandoned; orders may still be open on Binance \
             until the next start reconciles them"
        )),
    };
    match &closed {
        Ok(c) => tracing::info!(
            orders_closed = c.orders_closed,
            fills_recovered = c.fills_recovered,
            "closed out open orders; positions stay open on Binance"
        ),
        Err(e) => eprintln!("could not close out open orders: {e}; check the account"),
    }
    observer.finish_state().await;
    let killed = finish_run(outcome?);
    closed?;
    tripped(killed)
}

/// An eToro run: the demo account for a fake-money network, the real one
/// for `live` (gated by the caller). Books in `data/<network>-etoro.db`
/// (`-etoro-cfd.db` with `cfd`: 1x CFD shorts, real longs) unless
/// `db.url`; strategy state and the API as a spot run. At exit, orders
/// still in flight are settled and recorded; positions stay.
async fn run_etoro(cfg: config::Config, network: Network, cfd: bool) -> anyhow::Result<()> {
    use exchange::etoro::feed::{EtoroConfig, EtoroProvider};
    use exchange::etoro::{Account, EtoroClient, REST_URL};
    let account = if network == Network::Live {
        Account::Real
    } else {
        Account::Demo
    };
    let client = EtoroClient::new(
        REST_URL,
        cfg.exchange.etoro_keys()?,
        account,
        Duration::from_secs(cfg.exchange.http_timeout_secs),
    );
    let route = if cfd {
        Route::EtoroCfd(network)
    } else {
        Route::Etoro(network)
    };
    let (books, _books_lock) = open_books(&cfg, route, config::network_name(network)).await?;
    let provider = EtoroProvider::new(
        client,
        EtoroConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: Duration::from_secs(cfg.exchange.max_outage_secs),
            w8ben_signed: cfg.etoro.as_ref().is_some_and(|e| e.w8ben_signed),
            splits: etoro_splits(&cfg)?,
            dividends: dividends::for_run(&exchange::etoro::VENUE.parse()?)?,
            cfd,
            account_max: account_max(&cfg, route)?,
        },
        cfg.whitelist.clone(),
        books.clone(),
    );
    let (quote_tx, quote_rx) = quotes::channel(cfg.api.enabled);
    let (mut observer, resume, day) =
        observe_run(&cfg, books.clone(), config::network_name(network), quote_rx).await?;
    let indicators = macro_live::Setup::from_config(&cfg)?;
    let fed = macro_live::WithIndicators::new(&provider, indicators);
    let fed = guard_live::WithGuards::new(&fed, guard_live::sources(&cfg)?);
    // The fills booked after the resumed state reach the strategy.
    let fed = exchange::fills_mark::WithFillsMark::new(
        &fed,
        books.clone(),
        resume.as_ref().and_then(|r| r.fills_mark),
        cfg.whitelist.clone(),
    );
    let resume = resume.map(|r| r.state);
    let params = Params::new(cfg.strategy.params);
    let mut strategy = strategy::build(&cfg.strategy.name, &params)?;
    let engine_cfg = EngineConfig {
        whitelist: cfg.whitelist,
        history_len: cfg.engine.history_len,
        delist_exit: cfg.engine.delist_exit(),
        kill_switch: cfg.engine.kill_switch(),
        filings: cfg.filings.gate(),
        depeg: cfg.depeg.gate(),
        max_exposure: cfg.limits.max_exposure,
        exposure_groups: cfg.limits.groups().to_vec(),
        daily_loss: cfg.engine.daily_loss(),
        daily_resume: day,
        stale_after_bars: cfg.engine.stale_after_bars,
    };
    let quote_source = quotes::EtoroQuotes(&provider);
    if account == Account::Real {
        eprintln!(
            "LIVE: sending real orders to eToro{}",
            if cfd { " (CFD shorts included)" } else { "" }
        );
    }
    tracing::info!(
        provider = provider.id(),
        account = ?account,
        strategy = %cfg.strategy.name,
        run_tag = provider.run_tag(),
        "starting"
    );
    let outcome = tokio::select! {
        r = engine::run_observed(&fed, strategy.as_mut(), params, &engine_cfg, &mut observer, resume) => r.map(Some),
        n = quotes::poll(&quote_source, quote_tx, quotes::QUOTE_POLL) => match n {},
        s = shutdown::signal() => {
            eprintln!("{}: stopping; settling orders in flight (signal again to skip)", s?);
            Ok(None)
        }
    };
    let closed = match shutdown::close_out_unless(provider.close_out(), shutdown::signal()).await {
        shutdown::CloseOut::Done(r) => r.map_err(anyhow::Error::from),
        shutdown::CloseOut::Abandoned(s) => Err(anyhow::anyhow!(
            "{s} during close-out: abandoned; the next start settles orders in flight"
        )),
    };
    match &closed {
        Ok(n) => tracing::info!(
            fills_recovered = n,
            "settled orders in flight; positions stay on eToro"
        ),
        Err(e) => eprintln!("could not settle orders in flight: {e}; check the account"),
    }
    observer.finish_state().await;
    let killed = finish_run(outcome?);
    closed?;
    tripped(killed)
}

/// The stock splits an eToro run knows: `config/splits/etoro.toml` (or
/// the built-in copy) plus `[etoro] splits_file`.
fn etoro_splits(cfg: &config::Config) -> anyhow::Result<Vec<bot_core::Split>> {
    let extra = cfg.etoro.as_ref().and_then(|e| e.splits_file.as_deref());
    splits::load(&exchange::etoro::VENUE.parse()?, extra)
}

/// An eToro CFD paper run (`[etoro] cfd`): the network's account for
/// prices only (demo unless `live`), the local CFD broker with `[paper]`
/// costs. Books as the other local paper runs ([`run_local_paper`]);
/// nothing sent to eToro but data requests.
async fn run_etoro_cfd_paper(cfg: config::Config, network: Network) -> anyhow::Result<()> {
    use exchange::etoro::cfd_paper::{CfdPaper, EtoroCfdPaperProvider};
    use exchange::etoro::feed::EtoroConfig;
    use exchange::etoro::{Account, EtoroClient, REST_URL};
    let paper = cfg
        .paper
        .as_ref()
        .context("etoro.cfd needs a [paper] section")?;
    let account = if network == Network::Live {
        Account::Real
    } else {
        Account::Demo
    };
    let client = EtoroClient::new(
        REST_URL,
        cfg.exchange.etoro_keys()?,
        account,
        Duration::from_secs(cfg.exchange.http_timeout_secs),
    );
    let provider = EtoroCfdPaperProvider::new(
        client,
        EtoroConfig {
            interval: cfg.exchange.interval,
            warmup: cfg.engine.history_len,
            max_outage: Duration::from_secs(cfg.exchange.max_outage_secs),
            w8ben_signed: true,
            splits: etoro_splits(&cfg)?,
            dividends: dividends::for_run(&exchange::etoro::VENUE.parse()?)?,
            // The CFD paper provider re-classes its own instruments.
            cfd: false,
            // A paper run has no account (preflight refuses the setting).
            account_max: None,
        },
        CfdPaper {
            fees: paper_fee(
                paper,
                FeeAsset::Quote,
                "eToro",
                None::<std::future::Ready<Result<(Decimal, Decimal), exchange::ExchangeError>>>,
                (
                    ETORO_CFD_FEE,
                    ETORO_CFD_FEE,
                    "eToro CFD 0.15% per side (demo probe 2026-11-23)",
                ),
            )
            .await?,
            slippage: paper.slippage()?,
            initial_cash: paper.initial_cash,
            dividend_terms: cfg.etoro.as_ref().map_or_else(
                || config::EtoroSection::default().dividend_terms(),
                |e| e.dividend_terms(),
            )?,
        },
        cfg.whitelist.clone(),
    );
    tracing::warn!(
        "CFD paper: dividends are not paid or received, overnight fees not charged (1x)"
    );
    tracing::info!(account = ?account, "eToro account for prices");
    run_local_paper(
        &cfg,
        &provider,
        Route::EtoroCfdPaper(network),
        "starting: eToro prices, local CFD paper fills, nothing sent to eToro",
    )
    .await
}

/// A signed client of `network`'s USDⓈ-M host with `creds`.
fn usdm_signed(
    network: Network,
    creds: Credentials,
) -> anyhow::Result<exchange::binance::SignedClient> {
    use exchange::binance::usdm;
    let host = match network {
        Network::Live => usdm::LIVE_URL,
        Network::Demo => usdm::DEMO_URL,
        Network::Testnet => usdm::TESTNET_URL,
    };
    Ok(exchange::binance::SignedClient::new(
        host,
        Box::new(exchange::binance::ReqwestTransport::default()),
        creds,
        Box::new(exchange::binance::SystemClock),
    ))
}

/// Prints the summary of a run that ended on its own (`None`: stopped by
/// a signal); the kill switch's reason if it tripped.
fn finish_run(report: Option<engine::RunReport>) -> Option<String> {
    let r = report?;
    print_summary(&r);
    r.killed
}

/// A run ended by its kill switch (`[engine] kill_drawdown`): an error,
/// so the process exits non-zero, and `run` leaves a marker that refuses
/// the next start (a supervisor restarting it must not trade on).
#[derive(Debug)]
struct KillSwitchTripped(String);

impl std::fmt::Display for KillSwitchTripped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "kill switch tripped: {}; every position closed, strategy stopped",
            self.0
        )
    }
}

impl std::error::Error for KillSwitchTripped {}

/// `Err` when the kill switch ended the run.
fn tripped(killed: Option<String>) -> anyhow::Result<()> {
    match killed {
        Some(why) => Err(KillSwitchTripped(why).into()),
        None => Ok(()),
    }
}

/// Refuses to start while `marker` exists, unless `clear` (which removes
/// it): a kill switch stays tripped until a person says otherwise.
fn check_kill_marker(marker: &std::path::Path, clear: bool) -> anyhow::Result<()> {
    let Ok(text) = std::fs::read_to_string(marker) else {
        return Ok(());
    };
    if clear {
        std::fs::remove_file(marker).with_context(|| format!("removing {}", marker.display()))?;
        tracing::warn!(marker = %marker.display(), "kill switch cleared by --clear-kill-switch");
        return Ok(());
    }
    Err(KillSwitchSet(format!(
        "the kill switch stopped this strategy earlier ({}); review it, then start with \
         --clear-kill-switch (or delete {})",
        text.trim(),
        marker.display()
    ))
    .into())
}

/// A start refused because an earlier run's kill switch is still set.
#[derive(Debug)]
struct KillSwitchSet(String);

impl std::fmt::Display for KillSwitchSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KillSwitchSet {}

/// The end-of-run summary `run` prints.
fn print_summary(r: &engine::RunReport) {
    println!(
        "events {}  fills {}  rejected signals {}",
        r.events,
        r.fills.len(),
        r.rejections.len()
    );
    for p in &r.positions {
        println!(
            "{}  qty {}  realized {}",
            p.instrument(),
            p.qty(),
            p.realized_pnl()
        );
    }
}

/// Where `fetch-data` downloads `venue`'s public market data from.
fn data_url(venue: Venue) -> &'static str {
    match venue {
        Venue::Binance => PUBLIC_DATA_URL,
        Venue::Max => exchange::max::REST_URL,
        Venue::BinanceUsdm => exchange::binance::usdm::LIVE_URL,
        Venue::Etoro => exchange::etoro::REST_URL,
        Venue::BinanceUs => exchange::binance::US_REST_URL,
        Venue::RevolutX => exchange::revolut_x::REST_URL,
        Venue::Okx => exchange::okx::REST_URL,
        Venue::Bybit => exchange::bybit::REST_URL,
        Venue::Hyperliquid => exchange::hyperliquid::REST_URL,
        Venue::Alpaca => exchange::alpaca::DATA_URL,
    }
}

#[derive(Args, Clone)]
struct BacktestArgs {
    /// Registered strategy name.
    #[arg(long)]
    strategy: String,
    /// Venue the symbols are on (their cache directory).
    #[arg(long, value_enum, default_value = "binance")]
    venue: Venue,
    /// Strategy params as a TOML file (money values as strings).
    #[arg(long)]
    params: Option<PathBuf>,
    /// Whitelisted spot symbols, comma-separated; must be fetched already.
    #[arg(long, value_delimiter = ',', required = true)]
    symbol: Vec<Symbol>,
    #[arg(long, default_value = "1h", value_parser = parse_interval)]
    interval: Interval,
    /// First day, `YYYY-MM-DD` (UTC).
    #[arg(long, value_parser = date::parse)]
    from: Timestamp,
    /// Day to stop before, `YYYY-MM-DD` (UTC).
    #[arg(long, value_parser = date::parse)]
    to: Timestamp,
    /// Starting cash in quote: the paper broker's balance (buys beyond it
    /// are refused) and the report's starting equity.
    #[arg(long, default_value = "1000", value_parser = parse_decimal)]
    initial_cash: Decimal,
    /// Maker and taker fee as a fraction (`0.001` = 0.1%), charged in the
    /// received asset like Binance spot (quote on futures and eToro), on
    /// every symbol. Omitted: each symbol's fee as `fetch-data` cached it
    /// from the venue (MAX: VIP 0 maker / taker; eToro: $1 per stock order
    /// or a crypto rate), eToro `--cfd` 0.15%, Binance spot its base 0.1%;
    /// `binance-usdm` has no keyless source and needs it.
    #[arg(long, value_parser = parse_decimal)]
    fee: Option<Decimal>,
    /// Taker slippage in basis points. Required, no default: a market order
    /// never fills at the price the decision saw, and a silent 0 would hide
    /// that cost.
    #[arg(long, value_parser = parse_decimal)]
    slippage_bps: Decimal,
    /// Slippage in US pre- and after-market hours (4:00–9:30, 16:00–20:00
    /// New York), when it differs: eToro's plain stock symbols trade then
    /// at wider spreads. Default: `--slippage-bps`.
    #[arg(long, value_parser = parse_decimal)]
    slippage_extended_bps: Option<Decimal>,
    /// Slippage at night (20:00–4:00 New York) and on weekends: eToro's
    /// 24/5 session. Default: `--slippage-bps`.
    #[arg(long, value_parser = parse_decimal)]
    slippage_overnight_bps: Option<Decimal>,
    /// Lets an order fill only on a bar where it is at most this share of
    /// the volume traded (`0.1` = 10%): a bigger one waits for a bar with
    /// enough, an IOC expires; never a partial fill. Shows orders a thin
    /// market couldn't have taken at the bar assumed. Not for eToro (its
    /// bars often carry no volume).
    #[arg(long, value_parser = parse_decimal)]
    max_volume_share: Option<Decimal>,
    /// Announced delistings to replay (see `config/delistings/`): default
    /// `config/delistings/<venue>.toml` when it exists.
    #[arg(long)]
    delistings: Option<PathBuf>,
    /// More stock splits to replay, besides `config/splits/<venue>.toml`
    /// (or, outside the source tree, eToro's list built into the binary).
    #[arg(long)]
    splits: Option<PathBuf>,
    /// Cash dividends to replay (see `config/dividends/`): default
    /// `config/dividends/<venue>.toml` when it exists. eToro's bars aren't
    /// dividend-adjusted: without them a short is credited each ex-date
    /// drop and a long misses the payment.
    #[arg(long)]
    dividends: Option<PathBuf>,
    /// Share of a dividend withheld from a long (US tax: eToro withholds
    /// 30% without a treaty rate). Shorts pay the gross dividend. In [0, 1].
    #[arg(long, value_parser = parse_decimal, default_value = "0.3")]
    dividend_tax: Decimal,
    /// A series that stops for longer than this many hours, or ends this
    /// long before `--to`, is cut there and delisted with no notice (a halt
    /// nobody announced; also keeps a reused symbol's later bars out).
    /// Default 48; 120 on eToro and Alpaca (stock markets close over weekends and
    /// holidays).
    #[arg(long)]
    max_gap_hours: Option<u64>,
    /// Share of cash kept in Simple Earn (`[earn] ratio` live): out of what
    /// buys may spend. In [0, 1).
    #[arg(long, value_parser = parse_decimal)]
    earn_ratio: Option<Decimal>,
    /// Annual rate assumed for that share (`0.05` = 5%), labelled in the
    /// report as an assumption; needs `--earn-ratio`. Without it the share
    /// is held back but earns nothing.
    #[arg(long, value_parser = parse_decimal, requires = "earn_ratio")]
    earn_apr: Option<Decimal>,
    /// Hours before an announced delisting at which the engine sells the
    /// holding, as `[engine] delist_exit_hours` live.
    #[arg(long, default_value_t = 24)]
    delist_exit_hours: u64,
    /// Kill switch, as `[engine] kill_drawdown` live: once equity falls
    /// this fraction below its peak (from `--initial-cash`), the strategy
    /// is stopped and everything closed (`0.25` = 25%).
    #[arg(long, value_parser = parse_decimal)]
    kill_drawdown: Option<Decimal>,
    /// Daily loss limit, as `[engine] daily_loss` live: once the run's P&L
    /// is this much (quote) below where it stood when the UTC day began,
    /// orders that would open or add are refused until the next UTC day.
    #[arg(long, value_parser = parse_positive_decimal)]
    daily_loss: Option<Decimal>,
    /// With `--daily-loss`: also close every position when it is reached,
    /// as `[engine] daily_loss_flatten` live.
    #[arg(long, requires = "daily_loss")]
    daily_loss_flatten: bool,
    /// Stale-data guard, as `[engine] stale_after_bars` live: orders that
    /// would open or add on a coin whose newest bar is more than this many
    /// bars older than the event decided on are refused.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    stale_after_bars: Option<u32>,
    /// Exposure budget, as `[limits] max_exposure` live: the most the bot
    /// may hold, in the quote (Σ |qty · last close|, working orders
    /// included); orders that would add past it are refused, sales never.
    #[arg(long, value_parser = parse_positive_decimal)]
    max_exposure: Option<Decimal>,
    /// A correlated group's budget, as `[limits.groups.<name>]` live:
    /// `name=SYM,SYM:amount` (bare symbols of the run, or full ids), the
    /// most those instruments may hold together, in the quote. Repeat for
    /// more groups; a symbol may be in several.
    #[arg(long = "group", value_parser = parse_group)]
    group: Vec<GroupArg>,
    /// Hedge: USDⓈ-M perpetuals traded beside the spot `--symbol`s
    /// (`--venue binance`), in their own wallet (`--perp-cash`), with
    /// `--leverage`, `--margin` and `--perp-fee`; funding and mark prices
    /// from the `binance-usdm` cache.
    #[arg(long, value_delimiter = ',')]
    perp_symbol: Vec<Symbol>,
    /// The futures wallet of a hedge, in USDT, apart from `--initial-cash`
    /// (spot): Binance keeps them apart and the bot never transfers.
    #[arg(long, value_parser = parse_decimal)]
    perp_cash: Option<Decimal>,
    /// A hedge's futures fee rate, in the quote (default Binance's 0.05%
    /// taker).
    #[arg(long, default_value = "0.0005", value_parser = parse_decimal)]
    perp_fee: Decimal,
    /// Market-wide series to replay (`vix,sp500,hy_oas,nasdaq,baa10y,stlfsi`,
    /// rates `fed_funds,tbill_3m,ust_2y,ust_10y,curve_10y2y,curve_10y3m,
    /// real_10y,breakeven_10y,usd_broad`, and `vix3m,crypto_fng,stablecoins,
    /// net_liquidity`; cached by `fetch-macro`; one not
    /// cached yet is downloaded once, a cached one never refreshed), read
    /// by strategies through `ctx.indicator`. Each value is taken as known
    /// after its source publishes it (an assumed delay per series; see the
    /// notes printed).
    #[arg(long, value_delimiter = ',')]
    indicators: Vec<String>,
    /// A rate series (`tbill_3m`, `fed_funds`, …: see `--indicators`) to
    /// report Sharpe over, besides Sharpe over zero: what the strategy
    /// earned beyond idle cash in bills. Cached like `--indicators`.
    #[arg(long)]
    risk_free: Option<String>,
    /// A rate series in percent (`tbill_3m`, `fed_funds`: see
    /// `--indicators`) idle cash is credited with, at `--cash-share` of it:
    /// what the broker would pay on the balance a strategy leaves
    /// uninvested. Simple interest added to equity, never spent; spot only.
    /// An assumption the report labels: whether and how much an account is
    /// paid isn't measured. Cached like `--indicators`.
    #[arg(long)]
    cash_interest: Option<String>,
    /// Share of `--cash-interest`'s rate paid, in (0, 1] (default 1: the
    /// whole rate, an upper bound).
    #[arg(long, value_parser = parse_decimal, requires = "cash_interest")]
    cash_share: Option<Decimal>,
    /// Candles of history kept per instrument for the strategy. As many
    /// cached bars before `--from` are replayed first as warm-up (history,
    /// no decisions), as `run` does before trading.
    #[arg(long, default_value_t = 500)]
    history_len: usize,
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
    /// `binance-usdm`: leverage every position is margined at (≥ 1, at
    /// most what the cached brackets allow at the order's size).
    #[arg(long)]
    leverage: Option<u32>,
    /// `binance-usdm`: margin mode.
    #[arg(long, value_enum, default_value = "isolated")]
    margin: MarginArg,
    /// `etoro`: trade every symbol as a CFD (shorts allowed), 1x, closed
    /// out where a position's loss reaches half its margin. Leverage above
    /// 1 is refused: leveraged CFDs pay overnight fees, not modelled.
    /// Dividends (paid by shorts) are not replayed either.
    #[arg(long)]
    cfd: bool,
    /// `binance-usdm`: liquidation clearance fee rate; default the highest
    /// cached `liquidationFee` of the symbols.
    #[arg(long, value_parser = parse_decimal)]
    clearance: Option<Decimal>,
    #[command(flatten)]
    guards: GuardArgs,
    #[command(flatten)]
    stats: StatsArgs,
    /// Bars from a data source instead of the venue (`--source`).
    #[command(flatten)]
    source: sources::SourceArgs,
    /// Every cost × this (fees, flat fees, slippage at every session, the
    /// hedge's futures fee; not the liquidation clearance): 1 = as given.
    /// Set by `--cost-sweep`, never a flag.
    #[arg(skip = Decimal::ONE)]
    cost_scale: Decimal,
}

/// What `backtest` reports beyond the run itself: a benchmark run and
/// statistics about the result. `sweep` refuses them (each would multiply
/// its grid's runs).
#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
struct StatsArgs {
    /// Also backtest buy-and-hold of this symbol (cached on `--venue`)
    /// with the same cash, fee, slippage and period, as the yardstick:
    /// its report and the strategy's beta and correlation to it are
    /// printed after the strategy's.
    #[arg(long)]
    benchmark: Option<Symbol>,
    /// Quote the benchmark buys with, once (`--benchmark-amount 1000`):
    /// set it to what the strategy deploys (its `quote_amount`,
    /// `notional`, `capital`) so the comparison is at equal exposure; the
    /// rest of the cash idles, as the strategy's does. Omitted: 99% of
    /// `--initial-cash` (room for the buy's fee). At most the cash.
    #[arg(long, requires = "benchmark", value_parser = parse_positive_decimal)]
    benchmark_amount: Option<Decimal>,
    /// The benchmark's leverage on a perpetual venue (`--benchmark-leverage
    /// 1`: holding the perp unleveraged beside a 2x strategy). Omitted: the
    /// run's `--leverage`.
    #[arg(long, requires = "benchmark")]
    benchmark_leverage: Option<u32>,
    /// Resample the run's per-step returns this many times (stationary
    /// block bootstrap, fixed seed: reruns print the same) and print 5–95%
    /// ranges for total return, Sharpe and max drawdown; with
    /// `--benchmark`, for the difference to it too. 1000 is plenty for
    /// these percentiles.
    #[arg(long, value_parser = clap::value_parser!(u32).range(100..=100_000))]
    bootstrap: Option<u32>,
    /// Rerun strategy and `--benchmark` with fees and slippage × 0, 0.5, 1
    /// and 2, and bisect the multiplier where the strategy's total return
    /// falls to the benchmark's: how much cost the edge survives.
    #[arg(long, requires = "benchmark")]
    cost_sweep: bool,
    /// Split the run's returns by market regime: bull / bear / sideways by
    /// the `--benchmark` symbol's (else the first `--symbol`'s) trailing
    /// 200-day return at each step's start (above +10% / below −10%), set
    /// against holding that symbol over the same steps. Needs its cached
    /// bars 200 days before `--from` to judge the start.
    #[arg(long)]
    regimes: bool,
}

/// The backtest's filing and depeg gates (`[filings]` / `[depeg]` of a
/// run). Off by default.
#[derive(Args, Clone, Debug, Default)]
struct GuardArgs {
    /// Whitelisted US stocks whose SEC 8-K filings to replay, each known
    /// 15 minutes after EDGAR accepted it: after a bankruptcy (item 1.03)
    /// or listing notice (3.01) opening orders are refused. A symbol not
    /// cached, or cached before `--to`, is downloaded first (needs env
    /// `SEC_USER_AGENT`: a name and contact email, as SEC asks).
    #[arg(long, value_delimiter = ',')]
    filings: Vec<String>,
    /// Days the filing gate holds after the filing (default 365).
    #[arg(long)]
    filing_window_days: Option<u64>,
    /// Also refuse opening orders after an item 3.01 (listing notice; off
    /// by default: a voluntary move between exchanges is filed under it too).
    #[arg(long)]
    listing_gate: bool,
    /// Close the position at market after an item 1.03.
    #[arg(long)]
    exit_on_bankruptcy: bool,
    /// Quote stablecoins to watch (`USDT`, `USDC`) against Bitstamp's
    /// hourly USD prices (keyless, downloaded up to `--to` when the cache
    /// ends before): while one is off its peg, opening orders priced in it
    /// are refused.
    #[arg(long, value_delimiter = ',')]
    depeg: Vec<String>,
    /// Largest distance from $1 still counted as pegged (default 0.02).
    #[arg(long, value_parser = parse_decimal)]
    depeg_threshold: Option<Decimal>,
    /// Consecutive hourly closes that change the peg state (default 2).
    #[arg(long)]
    depeg_bars: Option<usize>,
    /// Close positions priced in a depegged coin at market (paid in that
    /// coin).
    #[arg(long)]
    depeg_exit: bool,
    /// With --depeg-exit: a whitelisted stablecoin pair quoted in the
    /// depegged coin (`USDCUSDT`) bought with all the quote once the other
    /// positions are closed; not bought while its own coin is off its peg
    /// (watch both: --depeg USDT,USDC).
    #[arg(long)]
    depeg_exit_to: Option<String>,
}

impl GuardArgs {
    fn filing_gate(&self) -> engine::FilingGate {
        engine::FilingGate {
            bankruptcy: true,
            listing_notice: self.listing_gate,
            exit_on_bankruptcy: self.exit_on_bankruptcy,
            window: self
                .filing_window_days
                .map_or(engine::DEFAULT_FILING_WINDOW, |d| {
                    Duration::from_secs(d.saturating_mul(86_400))
                }),
        }
    }

    /// The depeg gate, `--depeg-exit-to` resolved against `whitelist`.
    fn depeg_gate(&self, whitelist: &[InstrumentId]) -> anyhow::Result<engine::DepegGate> {
        let exit_to = match &self.depeg_exit_to {
            Some(key) => {
                anyhow::ensure!(self.depeg_exit, "--depeg-exit-to needs --depeg-exit");
                Some(config::whitelisted(key, whitelist, "--depeg-exit-to")?)
            }
            None => None,
        };
        Ok(engine::DepegGate {
            refuse: true,
            exit: self.depeg_exit,
            exit_to,
        })
    }

    /// The `--filings` symbols as ids of `whitelist`, checked.
    fn watched(&self, whitelist: &[InstrumentId]) -> anyhow::Result<Vec<InstrumentId>> {
        anyhow::ensure!(
            self.filing_window_days != Some(0),
            "--filing-window-days must be >= 1"
        );
        self.filings
            .iter()
            .map(|k| config::whitelisted(k, whitelist, "--filings"))
            .collect()
    }

    /// Brings the filing and depeg caches up to `to` (what the flags ask
    /// for only); notes what it did.
    async fn fetch_missing(
        &self,
        data_dir: &std::path::Path,
        whitelist: &[InstrumentId],
        to: Timestamp,
    ) -> anyhow::Result<Vec<String>> {
        let mut notes = Vec::new();
        if !self.filings.is_empty() {
            let watched = self.watched(whitelist)?;
            notes.extend(
                filings::fetch_missing(&filings::Hosts::default(), data_dir, &watched, to).await?,
            );
        }
        if !self.depeg.is_empty() {
            let (assets, _) = self.depeg_rule()?;
            notes.extend(depeg::fetch_missing(depeg::BITSTAMP, data_dir, &assets, to).await?);
        }
        Ok(notes)
    }

    /// The cached filings and depeg transitions the flags ask for, as
    /// events oldest first, with notes. Reads the caches only (backtest and
    /// the console's lookahead check alike).
    fn events(
        &self,
        data_dir: &std::path::Path,
        whitelist: &[InstrumentId],
    ) -> anyhow::Result<(Vec<MarketEvent>, Vec<String>)> {
        let mut out = Vec::new();
        let mut notes = Vec::new();
        if !self.filings.is_empty() {
            let (events, n) = filings::events(data_dir, &self.watched(whitelist)?)?;
            out.extend(events);
            notes.extend(n);
        }
        if !self.depeg.is_empty() {
            let (assets, rule) = self.depeg_rule()?;
            let (events, n) = depeg::events(data_dir, &assets, rule)?;
            out.extend(events);
            notes.extend(n);
        }
        out.sort_by_key(MarketEvent::ts);
        Ok((out, notes))
    }

    /// The watched coins and the rule, checked.
    fn depeg_rule(&self) -> anyhow::Result<(Vec<bot_core::Asset>, depeg::Rule)> {
        let d = depeg::Rule::default();
        let rule = depeg::Rule {
            threshold: self.depeg_threshold.unwrap_or(d.threshold),
            bars: self.depeg_bars.unwrap_or(d.bars),
        }
        .checked()?;
        let mut assets = Vec::new();
        for a in &self.depeg {
            let asset =
                bot_core::Asset::new(a.as_str()).with_context(|| format!("--depeg {a:?}"))?;
            depeg::pair_of(&asset)?;
            assets.push(asset);
        }
        Ok((assets, rule))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum MarginArg {
    Isolated,
    Cross,
}

/// One report line per depeg spell: how long the quote was off its peg
/// and how much of the run's cash sat in it.
fn depeg_lines(spells: &[engine::DepegSpell]) -> Vec<String> {
    let held =
        |h: Option<Notional>| h.map_or("n/a".to_owned(), |n| n.get().round_dp(8).to_string());
    spells
        .iter()
        .map(|s| {
            format!(
                "depeg            {} off its peg {} → {}: held {} {} then, {} at the end",
                s.asset,
                date::format(s.from),
                s.to.map_or_else(|| "the end of the run".to_owned(), date::format),
                held(s.held_at_start),
                s.asset,
                held(s.held_at_end),
            )
        })
        .collect()
}

/// Exact decimal from text; never via a float (invariant 1).
fn parse_decimal(s: &str) -> anyhow::Result<Decimal> {
    Decimal::from_str_exact(s).with_context(|| format!("{s:?} is not an exact decimal"))
}

/// `backtest --group name=SYM,SYM:amount`, before its symbols are matched
/// against the run's (`config::exposure_group`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct GroupArg {
    name: String,
    symbols: Vec<String>,
    max_exposure: Decimal,
}

/// Parses `name=SYM,SYM:amount`; the amount follows the last `:` (a full
/// id `venue:SYMBOL` holds one too).
fn parse_group(s: &str) -> anyhow::Result<GroupArg> {
    let (name, rest) = s
        .split_once('=')
        .with_context(|| format!("{s:?}: expected name=SYM,SYM:amount"))?;
    let (list, amount) = rest
        .rsplit_once(':')
        .with_context(|| format!("{s:?}: expected name=SYM,SYM:amount"))?;
    let symbols: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect();
    anyhow::ensure!(!symbols.is_empty(), "{s:?}: list at least one symbol");
    Ok(GroupArg {
        name: name.trim().to_owned(),
        symbols,
        max_exposure: parse_positive_decimal(amount.trim())?,
    })
}

/// A positive exact decimal (a limit: zero would refuse every order).
fn parse_positive_decimal(s: &str) -> anyhow::Result<Decimal> {
    let d = parse_decimal(s)?;
    anyhow::ensure!(d > Decimal::ZERO, "{s:?} must be positive");
    Ok(d)
}

async fn backtest(a: BacktestArgs) -> anyhow::Result<()> {
    let params = match &a.params {
        Some(path) => Params::from_toml(
            &std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?,
        None => Params::default(),
    };
    let (report, notes) = backtest_report(&a, params.clone()).await?;
    for n in notes {
        eprintln!("{n}");
    }
    println!("{report}");
    for line in depeg_lines(&report.depegs) {
        println!("{line}");
    }
    if let Some(c) = stats::SharpeConfidence::of(&report.equity_curve) {
        println!("{c}");
    }
    let mut bench = None;
    if let Some(sym) = &a.stats.benchmark {
        let b = benchmark_args(&a, sym)?;
        let (r, notes) = backtest_report(&b, benchmark_params(&b, a.stats.benchmark_amount)?)
            .await
            .context("benchmark")?;
        for n in notes {
            eprintln!("benchmark: {n}");
        }
        println!(
            "\nbenchmark: buy_and_hold {sym}{}\n{r}",
            benchmark_sizing(&a.stats)
        );
        match report.versus(&r) {
            Some(rel) => println!(
                "beta             {} (correlation {}, over {} shared steps)",
                rel.beta.round_dp(2),
                rel.correlation.round_dp(2),
                rel.steps
            ),
            None => println!("beta             n/a (too few shared steps, or one side flat)"),
        }
        bench = Some(r);
    }
    if let Some(n) = a.stats.bootstrap {
        let n = n as usize;
        let run = stats::Bootstrap::of(&report.equity_curve, n, stats::SEED);
        let versus = bench.as_ref().and_then(|b| {
            stats::Bootstrap::versus(&report.equity_curve, &b.equity_curve, n, stats::SEED)
        });
        println!(
            "\n{}",
            stats::BootstrapLines {
                run: run.as_ref(),
                versus: versus.as_ref(),
            }
        );
    }
    if a.stats.regimes {
        println!("\n{}", regimes(&a, &report)?);
    }
    if a.stats.cost_sweep {
        let sym = a
            .stats
            .benchmark
            .as_ref()
            .context("--cost-sweep needs --benchmark")?;
        println!("\n{}", cost_sweep::run(&a, &params, sym).await?);
    }
    println!("(model output under the stated fill model; unverified against live)");
    Ok(())
}

/// `report` split by the regime of `a`'s benchmark symbol, else its first
/// symbol ([`stats::Regimes`]), from that symbol's cached bars at `a`'s
/// interval (all of them: the window reaches before `--from`).
fn regimes(a: &BacktestArgs, report: &backtest::Report) -> anyhow::Result<stats::Regimes> {
    let sym = a
        .stats
        .benchmark
        .as_ref()
        .or(a.symbol.first())
        .context("no symbol to judge regimes by")?;
    let id = InstrumentId::new(a.venue.id(), sym.clone());
    let mut by = a.source.clone();
    by.source_symbol.retain(|(v, _)| v == sym);
    let closes: Vec<(Timestamp, Decimal)> = by
        .data_dir(
            DataDir::new(a.data_dir.clone()),
            a.venue,
            std::slice::from_ref(&id),
            a.interval,
            &mut Vec::new(),
        )?
        .read_klines(&id, a.interval)?
        .iter()
        .map(|c| (c.close_time, c.close.get()))
        .collect();
    Ok(stats::Regimes::of(
        &report.equity_curve,
        sym.as_str(),
        &closes,
        stats::REGIME_DAYS,
        stats::REGIME_BAND,
    ))
}

/// The benchmark run beside `a`: buy-and-hold of `sym` with `a`'s venue,
/// period, cash, costs and history; only `sym`'s filings gate it (its
/// universe); no kill switch, exposure cap or hedge (plain holding).
///
/// Its leverage is `--benchmark-leverage` when given (perpetual venues
/// only), else the run's; its amount is [`benchmark_params`]'s.
fn benchmark_args(a: &BacktestArgs, sym: &Symbol) -> anyhow::Result<BacktestArgs> {
    let mut b = a.clone();
    b.strategy = "buy_and_hold".into();
    b.params = None;
    b.symbol = vec![sym.clone()];
    b.kill_drawdown = None;
    b.daily_loss = None;
    b.daily_loss_flatten = false;
    b.max_exposure = None;
    b.group = Vec::new();
    b.perp_symbol = Vec::new();
    b.perp_cash = None;
    // A hedge's margin terms belong to its futures leg: the benchmark
    // holds spot, where `--leverage` / `--clearance` are refused.
    if !matches!(a.venue, Venue::BinanceUsdm | Venue::Hyperliquid) && !a.cfd {
        b.leverage = None;
        b.clearance = None;
    }
    b.guards.filings.retain(|k| {
        k.rsplit(':')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case(sym.as_str()))
    });
    // No depeg exit either (as no kill switch): buy_and_hold decides once,
    // so an exit would leave the hold in the depegged coin for good, and
    // `--depeg-exit-to`'s pair isn't in its one-symbol universe ("not
    // whitelisted" failed every benchmark and cost-sweep run). The refusal
    // stays: it only gates the one buy.
    b.guards.depeg_exit = false;
    b.guards.depeg_exit_to = None;
    b.stats = StatsArgs::default();
    // The benchmark's universe is its one symbol: other mappings don't apply.
    b.source.source_symbol.retain(|(v, _)| v == sym);
    with_benchmark_leverage(&mut b, a.stats.benchmark_leverage)?;
    Ok(b)
}

/// `--benchmark-leverage` on the benchmark run `b`: replaces the run's
/// leverage on a perpetual venue; refused elsewhere (spot has none).
fn with_benchmark_leverage(b: &mut BacktestArgs, leverage: Option<u32>) -> anyhow::Result<()> {
    if let Some(l) = leverage {
        anyhow::ensure!(
            matches!(b.venue, Venue::BinanceUsdm | Venue::Hyperliquid),
            "--benchmark-leverage is for --venue binance-usdm or hyperliquid"
        );
        anyhow::ensure!(l >= 1, "--benchmark-leverage must be >= 1");
        b.leverage = Some(l);
    }
    Ok(())
}

/// How the benchmark is sized beyond the default, for its report's
/// heading: ` with 1000 at 1x`, empty when neither flag is given.
fn benchmark_sizing(s: &StatsArgs) -> String {
    let mut t = String::new();
    if let Some(x) = s.benchmark_amount {
        t.push_str(&format!(" with {x}"));
    }
    if let Some(l) = s.benchmark_leverage {
        t.push_str(&format!(" at {l}x"));
    }
    t
}

/// buy_and_hold's params for the benchmark run `b` (its one symbol):
/// `amount` (`--benchmark-amount`, at most the cash), else 99% of the
/// cash, so a quote-budget buy plus its fee fits (as the examples do); fee
/// and slippage stated, unused in its decision.
fn benchmark_params(b: &BacktestArgs, amount: Option<Decimal>) -> anyhow::Result<Params> {
    let sym = b.symbol.first().context("benchmark needs a symbol")?;
    let budget = match amount {
        Some(x) => {
            anyhow::ensure!(
                x > Decimal::ZERO && x <= b.initial_cash,
                "--benchmark-amount {x} must be positive and at most --initial-cash {}",
                b.initial_cash
            );
            x
        }
        None => (b.initial_cash * Decimal::new(99, 2)).round_dp(2),
    };
    let text = format!(
        "coin = {coin}\nquote_amount = \"{budget}\"\nfee = \"{fee}\"\nslippage_bps = \"{slip}\"\n",
        coin = toml::Value::String(format!("{}:{sym}", b.venue.id())),
        fee = b.fee.unwrap_or_default(),
        slip = b.slippage_bps,
    );
    Ok(Params::from_toml(&text)?)
}

/// Runs the backtest `a` describes: the report, and the notes and warnings
/// about the data it ran on (shorter warm-up, delistings replayed, funding
/// estimated), each a line for the user. `backtest` prints them; the
/// console shows them beside the result.
async fn backtest_report(
    a: &BacktestArgs,
    params: Params,
) -> anyhow::Result<(backtest::Report, Vec<String>)> {
    let PreparedBacktest {
        provider,
        params,
        config,
        mut notes,
    } = prepare_backtest(a, params).await?;
    let mut strategy = strategy::build(&a.strategy, &params)?;
    let mut report = run_backtest(&provider, strategy.as_mut(), params, &config).await?;
    if let Some(key) = &a.risk_free {
        notes.extend(
            macro_data::fetch_missing(
                &macro_data::Sources::default(),
                &a.data_dir,
                std::slice::from_ref(key),
            )
            .await?,
        );
        let rf = macro_data::risk_free(&a.data_dir, key)?;
        report = report.with_risk_free(&rf);
        if report.excess_sharpe.is_none() {
            notes.push(format!(
                "note: {key}: no rate at the run's start (or too few returns): \
                 no Sharpe over it"
            ));
        }
    }
    Ok((report, notes))
}

/// The backtest `a` describes, built and not yet run: the provider (cached
/// feed, paper broker, every replayed event), the params with bare symbols
/// qualified, the engine config, and the notes about the data. `backtest`
/// runs it for a report; `replay` runs it to explain decisions.
struct PreparedBacktest {
    provider: BacktestProvider,
    params: Params,
    config: EngineConfig,
    notes: Vec<String>,
}

/// Builds the backtest `a` describes ([`PreparedBacktest`]).
async fn prepare_backtest(a: &BacktestArgs, params: Params) -> anyhow::Result<PreparedBacktest> {
    let mut notes = Vec::new();
    let venue = a.venue.id();
    let mut ids: Vec<InstrumentId> = a
        .symbol
        .iter()
        .map(|s| InstrumentId::new(venue.clone(), s.clone()))
        .collect();
    let perp = matches!(a.venue, Venue::BinanceUsdm | Venue::Hyperliquid);
    // A hedge: Binance spot symbols plus USDⓈ-M ones, two wallets.
    let hedged: Vec<InstrumentId> = a
        .perp_symbol
        .iter()
        .map(|s| InstrumentId::new(Venue::BinanceUsdm.id(), s.clone()))
        .collect();
    if !hedged.is_empty() {
        anyhow::ensure!(
            a.venue == Venue::Binance,
            "--perp-symbol hedges Binance spot: use --venue binance"
        );
        anyhow::ensure!(
            a.perp_cash.is_some(),
            "--perp-symbol needs --perp-cash (the futures wallet, apart from --initial-cash)"
        );
        ids.extend(hedged.iter().cloned());
    } else if a.perp_cash.is_some() {
        anyhow::bail!("--perp-cash is for --perp-symbol");
    }
    // Bare symbols in the params name instruments of this universe.
    let params = {
        let mut table: toml::Table = params.parse("params")?;
        symbols::qualify_params(&mut table, &ids).context("params")?;
        Params::new(table)
    };
    // Futures charge every fee in the quote (margin) asset.
    // Futures, eToro and Alpaca charge in the quote (USD).
    let fee_asset = if perp || matches!(a.venue, Venue::Etoro | Venue::Alpaca) {
        FeeAsset::Quote
    } else {
        FeeAsset::Received
    };
    anyhow::ensure!(a.cost_scale >= Decimal::ZERO, "cost scale must be >= 0");
    let (fees, fee_table) = match a.fee {
        Some(f) => (
            RateFee::new(f * a.cost_scale, f * a.cost_scale, fee_asset).with_context(|| {
                format!("fee {} × {} must be in [0, 1)", f, a.cost_scale.normalize())
            })?,
            None,
        ),
        None => {
            let spot: Vec<InstrumentId> = ids
                .iter()
                .filter(|i| !hedged.contains(i))
                .cloned()
                .collect();
            let table = venue_fees(
                &DataDir::new(a.data_dir.clone()),
                a,
                &spot,
                fee_asset,
                &mut notes,
            )?;
            (RateFee::zero(), Some(table))
        }
    };
    let k = a.cost_scale;
    let slippage = BpsSlippage::new(a.slippage_bps * k)
        .and_then(|s| {
            s.with_sessions(
                a.slippage_extended_bps.map(|b| b * k),
                a.slippage_overnight_bps.map(|b| b * k),
            )
        })
        .context("slippage must be >= 0")?;
    // Bars from `--source` when set (the venue's filters and fees kept).
    let dir = a.source.data_dir(
        DataDir::new(a.data_dir.clone()),
        a.venue,
        &ids,
        a.interval,
        &mut notes,
    )?;
    let provider = BacktestProvider::from_cache(
        &dir,
        &ids,
        a.interval,
        a.from,
        a.to,
        PaperConfig {
            fees,
            slippage,
            initial_cash: Notional::new(a.initial_cash),
        },
    )?
    // As `run` warms up `history_len` bars before its first decision.
    .warm_up_from_cache(&dir, a.interval, a.from, a.history_len)?;
    let provider = match fee_table {
        Some(t) => provider.with_fees(t),
        None => provider,
    };
    let reference = a
        .delistings
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("config/delistings/{}.toml", venue.as_str())));
    let announced = if reference.exists() {
        backtest::read_delistings(&reference, &venue)?
    } else if a.delistings.is_some() {
        anyhow::bail!("no delistings file at {}", reference.display());
    } else {
        Vec::new()
    };
    let mut provider = provider.with_delistings(&announced).cut_at_gaps(
        Duration::from_secs(
            a.max_gap_hours
                .unwrap_or(if matches!(a.venue, Venue::Etoro | Venue::Alpaca) {
                    120
                } else {
                    48
                })
                .saturating_mul(3600),
        ),
        a.to,
    );
    let (p, _) = provider.with_splits(&splits::load(&venue, a.splits.as_deref())?);
    provider = p;
    let (lists, read) = dividends::load(&a.data_dir, &venue, a.dividends.as_deref())?;
    let terms = bot_core::DividendTerms::new(Decimal::ONE - a.dividend_tax, Decimal::ONE)
        .map_err(|_| anyhow::anyhow!("--dividend-tax must be in [0, 1]"))?;
    let (p, listed) = provider.with_dividends(&lists, terms);
    provider = p;
    for (symbol, n, from) in &listed {
        if *from > a.from {
            notes.push(format!(
                "warning: {symbol}: dividends listed only from {}; the backtest starts {}: \
                 earlier ones aren't replayed (a short is credited their ex-date drops)",
                date::format(*from),
                date::format(a.from)
            ));
        } else {
            notes.push(format!(
                "note: {symbol}: {n} dividends listed, replayed at their ex-dates (longs \
                 receive {}%, shorts pay the gross)",
                ((Decimal::ONE - a.dividend_tax) * Decimal::ONE_HUNDRED).normalize()
            ));
        }
    }
    if !read.is_empty() || matches!(a.venue, Venue::Etoro | Venue::Alpaca) {
        let where_ = if a.venue == Venue::Etoro {
            "fetch-data caches eToro's for a stock; an ETF's go in config/dividends/etoro.toml"
                .to_owned()
        } else {
            format!("list them in config/dividends/{}.toml", venue.as_str())
        };
        for id in &ids {
            if !lists.iter().any(|l| l.symbols.contains(id.symbol())) {
                notes.push(format!(
                    "warning: {id}: no dividends listed ({where_}): none replayed; unadjusted \
                     bars credit a short each ex-date drop, a long misses the payment"
                ));
            }
        }
    }
    if a.venue == Venue::Etoro {
        // eToro's resting limit is market-if-touched; IOC and stops refused.
        provider = provider.with_touch_fills();
    }
    if let Some(share) = a.max_volume_share {
        anyhow::ensure!(
            a.venue != Venue::Etoro,
            "--max-volume-share needs real bar volume; eToro's bars often have none"
        );
        provider = provider
            .with_max_volume_share(share)
            .map_err(|e| anyhow::anyhow!("--max-volume-share: {e}"))?;
    }
    if a.cfd {
        anyhow::ensure!(a.venue == Venue::Etoro, "--cfd is for --venue etoro");
        anyhow::ensure!(
            a.leverage.unwrap_or(1) == 1,
            "--cfd trades 1x only: leveraged CFDs pay overnight fees, which aren't modelled"
        );
        anyhow::ensure!(a.earn_ratio.is_none(), "--earn-ratio is spot only");
        provider = provider.as_cfds(1)?;
        notes.push(
            "note: CFDs at 1x, a short closed out at half its margin; a 1x long is the real \
             share (never closed out; eToro charges it $1 per order, not the fee rate)"
                .to_owned(),
        );
    }
    if perp {
        let (setup, events) = perp_setup(&provider, &dir, &ids, a, &mut notes)?;
        provider = provider.with_perp(setup).with_events(events);
    } else if !hedged.is_empty() {
        let (setup, events) = perp_setup(&provider, &dir, &hedged, a, &mut notes)?;
        let perp_fee = a.perp_fee * a.cost_scale;
        let fees = RateFee::new(perp_fee, perp_fee, FeeAsset::Quote)
            .context("--perp-fee must be in [0, 1)")?;
        provider = provider
            .with_hedge(backtest::HedgeSetup {
                perp: setup,
                wallet: Notional::new(a.perp_cash.unwrap_or(Decimal::ZERO)),
                fees,
            })
            .with_events(events);
    } else if (a.leverage.is_some() && !a.cfd) || a.clearance.is_some() {
        anyhow::bail!(
            "--leverage and --clearance are for --venue binance-usdm, hyperliquid or --perp-symbol"
        );
    }
    if let Some(ratio) = a.earn_ratio {
        anyhow::ensure!(
            !perp,
            "--earn-ratio is spot only (Simple Earn holds spot cash)"
        );
        let apr = a.earn_apr.unwrap_or(Decimal::ZERO);
        anyhow::ensure!(
            ratio >= Decimal::ZERO && ratio < Decimal::ONE,
            "--earn-ratio must be in [0, 1)"
        );
        anyhow::ensure!(apr >= Decimal::ZERO, "--earn-apr must be >= 0");
        provider = provider.with_earn(backtest::EarnModel { ratio, apr });
    }
    if let Some(key) = &a.cash_interest {
        anyhow::ensure!(
            !perp && !a.cfd && a.perp_symbol.is_empty(),
            "--cash-interest is spot only (a margined account's wallet isn't idle cash)"
        );
        let share = a.cash_share.unwrap_or(Decimal::ONE);
        anyhow::ensure!(
            share > Decimal::ZERO && share <= Decimal::ONE,
            "--cash-share must be in (0, 1]"
        );
        notes.extend(
            macro_data::fetch_missing(
                &macro_data::Sources::default(),
                &a.data_dir,
                std::slice::from_ref(key),
            )
            .await?,
        );
        let rate = macro_data::risk_free(&a.data_dir, key)?;
        if rate.daily.first().is_some_and(|(d, _)| *d > a.from) {
            notes.push(format!(
                "warning: {key}: no rate before {}: cash earns nothing until then",
                date::format(rate.daily[0].0)
            ));
        }
        notes.push(format!(
            "note: idle cash earns {} of {key} (assumed: the broker's rate isn't measured)",
            share.normalize()
        ));
        provider = provider.with_cash_interest(backtest::CashInterest { rate, share });
    }
    if !a.indicators.is_empty() {
        notes.extend(
            macro_data::fetch_missing(&macro_data::Sources::default(), &a.data_dir, &a.indicators)
                .await?,
        );
        let (events, n) = macro_data::events(&a.data_dir, &a.indicators, a.to)?;
        provider = provider.with_events(events);
        notes.extend(n);
    }
    if !a.guards.filings.is_empty() || !a.guards.depeg.is_empty() {
        notes.extend(a.guards.fetch_missing(&a.data_dir, &ids, a.to).await?);
        let (events, n) = a.guards.events(&a.data_dir, &ids)?;
        provider = provider.with_events(events);
        notes.extend(n);
    }
    for e in provider.events() {
        if let MarketEvent::Delisting {
            instrument,
            at: Some(at),
            ts,
        } = e
        {
            notes.push(format!(
                "note: {instrument} delists at {} (known from {})",
                date::format(*at),
                date::format(*ts)
            ));
        }
        if let MarketEvent::CorporateAction(bot_core::CorpAction::Split(s)) = e
            && s.at >= a.from
            && s.at < a.to
        {
            notes.push(format!(
                "note: {} splits {} for 1 at {}: units and history rescaled, orders cancelled",
                s.instrument,
                s.ratio.normalize(),
                date::format(s.at)
            ));
        }
    }
    for (id, n) in provider.warmup_bars() {
        if n < a.history_len {
            notes.push(format!(
                "warning: {id}: {n} of {} warm-up bars cached before --from; the first \
                 decisions see a shorter history than a live run would (fetch-data from earlier)",
                a.history_len
            ));
        }
    }
    notes.extend(suspect_notes(&provider));
    let depeg = a.guards.depeg_gate(&ids)?;
    let exposure_groups = a
        .group
        .iter()
        .map(|g| config::exposure_group(&g.name, &g.symbols, Notional::new(g.max_exposure), &ids))
        .collect::<anyhow::Result<Vec<_>>>()
        .context("--group")?;
    let config = EngineConfig {
        whitelist: ids,
        history_len: a.history_len,
        delist_exit: Duration::from_secs(a.delist_exit_hours.saturating_mul(3600)),
        kill_switch: a.kill_drawdown.map(|d| engine::KillSwitch {
            capital: Notional::new(a.initial_cash),
            max_drawdown: d,
        }),
        filings: a.guards.filing_gate(),
        depeg,
        max_exposure: a.max_exposure.map(Notional::new),
        exposure_groups,
        daily_loss: a.daily_loss.map(|limit| engine::DailyLoss {
            limit: Notional::new(limit),
            flatten: a.daily_loss_flatten,
        }),
        stale_after_bars: a.stale_after_bars,
        ..Default::default()
    };
    Ok(PreparedBacktest {
        provider,
        params,
        config,
        notes,
    })
}

/// Moves above this between bars are reported before a backtest.
const SUSPECT_MOVE: Decimal = Decimal::from_parts(3, 0, 0, false, 1);
/// Suspect bars listed per symbol; the rest are counted.
const SUSPECT_SHOWN: usize = 3;

/// Warnings for bars that moved more than 30% (warm-up included): a split
/// the history doesn't adjust for, or a bad print. Reported, never
/// corrected; the strategy trades them as real.
fn suspect_notes(provider: &BacktestProvider) -> Vec<String> {
    let bars: Vec<bot_core::Candle> = provider.all_candles().cloned().collect();
    let moves = backtest::suspect_moves(&bars, SUSPECT_MOVE);
    let mut notes = Vec::new();
    for chunk in moves.chunk_by(|a, b| a.instrument == b.instrument) {
        for m in chunk.iter().take(SUSPECT_SHOWN) {
            notes.push(format!(
                "warning: {}: {} → {} on {} ({:+.1}%): a split, or a bad bar? \
                 The backtest trades it as real; check the series or pick a window without it",
                m.instrument,
                m.from,
                m.to,
                date::format(m.at),
                m.change() * Decimal::ONE_HUNDRED
            ));
        }
        if chunk.len() > SUSPECT_SHOWN {
            notes.push(format!(
                "warning: {}: {} more bars moved over 30%",
                chunk[0].instrument,
                chunk.len() - SUSPECT_SHOWN
            ));
        }
    }
    notes
}

/// A perpetual backtest's margin terms (cached brackets, `--leverage`,
/// `--margin`) and the funding and mark-price events to replay (cached
/// history; missing marks stood in by last price, noted), for `ids`.
fn perp_setup(
    provider: &BacktestProvider,
    dir: &DataDir,
    ids: &[InstrumentId],
    a: &BacktestArgs,
    notes: &mut Vec<String>,
) -> anyhow::Result<(backtest::PerpSetup, Vec<MarketEvent>)> {
    use bot_core::margin::MarginMode;
    let venue = ids
        .first()
        .map_or_else(|| "binance-usdm".to_owned(), |i| i.venue().to_string());
    let leverage = a
        .leverage
        .with_context(|| format!("--venue {venue} needs --leverage"))?;
    anyhow::ensure!(leverage >= 1, "--leverage must be >= 1");
    let mode = match a.margin {
        MarginArg::Isolated => MarginMode::Isolated,
        MarginArg::Cross => MarginMode::Cross,
    };
    let mut terms = std::collections::HashMap::new();
    let mut clearance = Decimal::ZERO;
    let mut events = Vec::new();
    for id in ids {
        let data = dir
            .read_perp(id)
            .with_context(|| format!("{id}: run fetch-data --venue {venue}"))?;
        let brackets = data.brackets.with_context(|| {
            format!("{id}: no margin brackets cached; fetch-data --venue binance-usdm with BINANCE_API_KEY/SECRET set")
        })?;
        clearance = clearance.max(data.liquidation_fee);
        terms.insert(
            id.clone(),
            exchange::paper::PerpTerms {
                leverage,
                mode,
                brackets,
                close_out: None,
            },
        );
        let rates = dir.read_funding(id)?;
        if rates.is_empty() {
            notes.push(format!(
                "warning: {id}: no funding history cached: funding not modelled"
            ));
        }
        let (ev, estimated) =
            backtest::funding_events(id, &rates, provider.candles(), a.from, a.to);
        if estimated > 0 {
            notes.push(format!(
                "note: {id}: {estimated} funding settlements without a venue mark price valued at last price"
            ));
        }
        events.extend(ev);
        let marks = dir.read_marks(id, a.interval)?;
        if marks.is_empty() && venue == exchange::hyperliquid::VENUE {
            notes.push(format!(
                "warning: {id}: Hyperliquid publishes no mark-price history: liquidation checked on last price"
            ));
        } else if marks.is_empty() {
            notes.push(format!(
                "warning: {id}: no mark-price bars cached: liquidation checked on last price (fetch-data again)"
            ));
        }
        events.extend(backtest::mark_events(marks, a.from, a.to));
    }
    let clearance = a.clearance.unwrap_or(clearance);
    anyhow::ensure!(
        clearance >= Decimal::ZERO && clearance < Decimal::ONE,
        "--clearance must be in [0, 1)"
    );
    Ok((backtest::PerpSetup { terms, clearance }, events))
}

#[derive(Args)]
struct FetchArgs {
    /// Spot symbols, comma-separated (`BTCUSDT,ETHUSDT`).
    #[arg(long, value_delimiter = ',', required = true)]
    symbol: Vec<Symbol>,
    /// Bar width (`1s`, `1m`, `5m`, `15m`, `1h`, `4h`, `1d`). `1s` is 86,400
    /// bars per day per symbol: fetch short ranges.
    #[arg(long, default_value = "1h", value_parser = parse_interval)]
    interval: Interval,
    /// First day to fetch, `YYYY-MM-DD` (UTC).
    #[arg(long, value_parser = date::parse)]
    from: Timestamp,
    /// Day to stop before, `YYYY-MM-DD` (UTC); default now.
    #[arg(long, value_parser = date::parse)]
    to: Option<Timestamp>,
    /// Cache root.
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
    /// Venue to download from.
    #[arg(long, value_enum, default_value = "binance")]
    venue: Venue,
    /// REST host for public market data; default follows `--venue`.
    #[arg(long)]
    base_url: Option<String>,
    /// `binance-usdm`: whose host the account's margin brackets come from
    /// (signed; keys from `BINANCE_API_KEY` / `BINANCE_API_SECRET`, which
    /// belong to one network).
    #[arg(long, value_enum, default_value = "demo")]
    brackets_from: BracketsHost,
    /// `alpaca`: which account the key (`ALPACA_API_KEY_ID` /
    /// `ALPACA_API_SECRET_KEY`) belongs to; its trading host serves the
    /// assets (filters). Paper and live accounts have separate keys.
    #[arg(long, value_enum, default_value = "paper")]
    alpaca_account: AlpacaAccount,
    /// Bars from a data source instead of the venue (`--source`): the
    /// venue's filters and fee are still fetched (its keys needed), the
    /// bars go to the source's own cache.
    #[command(flatten)]
    source: sources::SourceArgs,
}

/// Whose Alpaca key `fetch-data` holds (see [`exchange::alpaca::Account`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum AlpacaAccount {
    Paper,
    Live,
}

impl AlpacaAccount {
    fn account(self) -> exchange::alpaca::Account {
        match self {
            Self::Paper => exchange::alpaca::Account::Paper,
            Self::Live => exchange::alpaca::Account::Live,
        }
    }
}

/// Which Binance futures host `fetch-data` reads margin brackets from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum BracketsHost {
    Live,
    Demo,
    Testnet,
}

fn parse_interval(s: &str) -> anyhow::Result<Interval> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .with_context(|| format!("interval {s:?}: want 1s, 1m, 5m, 15m, 1h, 4h or 1d"))
}

fn now() -> Timestamp {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    Timestamp::from_millis(ms)
}

async fn fetch_data(a: FetchArgs) -> anyhow::Result<()> {
    let base = a.base_url.unwrap_or_else(|| data_url(a.venue).to_owned());
    let client: Box<dyn HistorySource> = match a.venue {
        Venue::Binance => Box::new(PublicClient::new(base.clone())),
        Venue::Max => Box::new(MaxPublicClient::new(base.clone())),
        Venue::BinanceUsdm => Box::new(PublicClient::usdm(base.clone())),
        Venue::BinanceUs => Box::new(PublicClient::binance_us(base.clone())),
        Venue::Okx => Box::new(exchange::okx::OkxPublicClient::new(base.clone())),
        Venue::Bybit => Box::new(exchange::bybit::BybitPublicClient::new(base.clone())),
        Venue::Hyperliquid => Box::new(exchange::hyperliquid::HyperliquidClient::new(base.clone())),
        // Revolut X serves candles only to a signed request.
        Venue::RevolutX => Box::new(exchange::revolut_x::RevxClient::new(
            base.clone(),
            exchange::revolut_x::RevxKeys::from_env()?,
        )),
        // Alpaca serves even its free IEX bars only to a key.
        Venue::Alpaca => Box::new(exchange::alpaca::AlpacaClient::new(
            base.clone(),
            a.alpaca_account.account(),
            exchange::alpaca::AlpacaKeys::from_env()?,
        )),
        // eToro serves data only to a keyed account; a demo key will do.
        Venue::Etoro => Box::new(exchange::etoro::EtoroClient::new(
            base.clone(),
            exchange::etoro::EtoroKeys::from_env()?,
            exchange::etoro::Account::Demo,
            Duration::from_secs(30),
        )),
    };
    let dir = DataDir::new(a.data_dir.clone());
    let to = a.to.unwrap_or_else(now);
    let venue = a.venue.id();
    let symbols = a.symbol.clone();
    sources::check_fetch(&a.source, a.venue, &symbols, a.interval)?;
    let bars = match a.source.source {
        Some(s) => Some((s, sources::client(s, a.alpaca_account.account())?)),
        None => None,
    };
    for symbol in a.symbol {
        let id = InstrumentId::new(venue.clone(), symbol);
        if let Some((source, bars)) = &bars {
            let (series, s) = sources::fetch(
                &a.source,
                *source,
                client.as_ref(),
                bars.as_ref(),
                &dir,
                &id,
                a.interval,
                a.from,
                to,
            )
            .await?;
            println!(
                "{id} {} from {series}: {} downloaded, {} cached",
                a.interval.code(),
                s.downloaded,
                s.cached
            );
            continue;
        }
        let s = fetch(client.as_ref(), &dir, &id, a.interval, a.from, to)
            .await
            .with_context(|| format!("fetching {id}"))?;
        println!(
            "{id} {}: {} downloaded, {} cached",
            a.interval.code(),
            s.downloaded,
            s.cached
        );
        for note in &s.notes {
            eprintln!("note: {note}");
        }
        if a.venue == Venue::BinanceUsdm {
            fetch_perp_data(&base, &dir, &id, a.interval, a.from, to, a.brackets_from).await?;
        }
        if a.venue == Venue::Hyperliquid {
            fetch_hyperliquid_perp_data(&base, &dir, &id, a.from, to).await?;
        }
    }
    if a.venue == Venue::Etoro {
        fetch_etoro_dividends(&base, &a.data_dir, &venue, &symbols).await?;
    }
    Ok(())
}

/// eToro's CFD fee per side (probe on demo, 2026-11-23): `--cfd` without
/// `--fee`. The what-if costs endpoint prices only the real asset.
const ETORO_CFD_FEE: Decimal = Decimal::from_parts(15, 0, 0, false, 4);

/// Binance spot's base maker and taker rate, keyless backtests' default on
/// `--venue binance` without `--fee` (a VIP tier or BNB pays less).
const BINANCE_SPOT_FEE: Decimal = Decimal::from_parts(1, 0, 0, false, 3);

/// Binance.US spot taker rate for every pair and volume below $500M, maker
/// 0, as announced 2026-04-22 (BusinessWire; Binance.US fee page cited by
/// Coinranking, 2026-12). Read from press, not from the venue: its fee
/// endpoint needs a key.
const BINANCE_US_TAKER_FEE: Decimal = Decimal::from_parts(2, 0, 0, false, 4);

/// A USDⓈ-M paper run's fees per symbol: `[paper] fee` for all when set,
/// else the account's own commission on each (signed, the key the
/// brackets are read with; a failure stops the start: no guessed rate).
async fn usdm_paper_fees(
    paper: &config::PaperSection,
    signed: &exchange::binance::SignedClient,
    whitelist: &[InstrumentId],
) -> anyhow::Result<exchange::paper::FeeTable> {
    use exchange::paper::{FeeRule, FeeTable};
    let rate = |m, t| {
        RateFee::new(m, t, FeeAsset::Quote)
            .map(FeeRule::Rate)
            .context("paper.fee must be in [0, 1)")
    };
    if let Some(f) = paper.fee {
        return Ok(FeeTable::new(rate(f, f)?));
    }
    let mut table = FeeTable::new(FeeRule::Rate(RateFee::zero()));
    for id in whitelist {
        let (maker, taker) = exchange::binance::usdm::commission(signed, id.symbol())
            .await
            .with_context(|| format!("{id}: commission rate (or set [paper] fee)"))?;
        tracing::info!(instrument = %id, %maker, %taker, "paper fee: account commission");
        table = table.with(id.clone(), rate(maker, taker)?);
    }
    Ok(table)
}

/// MAX's VIP 0 spot maker / taker on 2026-12-21: a MAX paper run's fee
/// when `[paper] fee` is omitted and `/api/v2/vip_levels/0` can't be read.
/// Never used silently: the run says which it charged.
const MAX_VIP0_FEES: (Decimal, Decimal) = (
    Decimal::from_parts(8, 0, 0, false, 4),
    Decimal::from_parts(16, 0, 0, false, 4),
);

/// A local paper run's fee: `[paper] fee` (one rate, both sides) when set,
/// else the venue's own, logged with its source. `fetch` reads the
/// venue's published rate (MAX keyless VIP 0); `stated` is the rate the
/// venue states elsewhere (press, probe) for venues with no keyless
/// source.
async fn paper_fee<F>(
    paper: &config::PaperSection,
    asset: FeeAsset,
    venue: &str,
    fetch: Option<F>,
    stated: (Decimal, Decimal, &str),
) -> anyhow::Result<RateFee>
where
    F: std::future::Future<Output = Result<(Decimal, Decimal), exchange::ExchangeError>>,
{
    let (maker, taker, source) = match (paper.fee, fetch) {
        (Some(f), _) => (f, f, "[paper] fee".to_owned()),
        (None, Some(fetch)) => match fetch.await {
            Ok((m, t)) => (m, t, format!("{venue}'s published fee")),
            Err(e) => {
                tracing::warn!(error = %e, "{venue} fee unreadable; charging its stated fee");
                (stated.0, stated.1, stated.2.to_owned())
            }
        },
        (None, None) => (stated.0, stated.1, stated.2.to_owned()),
    };
    tracing::info!(%maker, %taker, source, "paper fee");
    RateFee::new(maker, taker, asset).context("paper.fee must be in [0, 1)")
}

/// OKX spot maker rate of a Regular user (the lowest tier, no OKB
/// discount): 0.08%. Read 2026-12-23 from the fee schedule okx.com/fees
/// embeds (`levelName` "Regular user", `makerFee` 0.0008, `takerFee` 0.001;
/// the en-eu page the global one redirects to; OKX US, en-us, charges more).
/// Unverified against an account: the venue's own rate endpoint
/// (`/api/v5/account/trade-fee`) needs a key.
const OKX_MAKER_FEE: Decimal = Decimal::from_parts(8, 0, 0, false, 4);
/// OKX spot taker rate of a Regular user: 0.1% (see [`OKX_MAKER_FEE`]).
const OKX_TAKER_FEE: Decimal = Decimal::from_parts(1, 0, 0, false, 3);

/// The fee of each of `ids` when `--fee` is omitted, with one note per
/// symbol saying what is charged and where it came from: the venue's cached
/// fee (`fetch-data`), eToro `--cfd` [`ETORO_CFD_FEE`], else the published
/// base rate where the fee endpoint needs a key (Binance spot
/// [`BINANCE_SPOT_FEE`], Binance.US [`BINANCE_US_TAKER_FEE`], OKX
/// [`OKX_TAKER_FEE`]), or 0 on Alpaca (no commission; regulatory fees on
/// sells unmodelled). Refused where nothing states it: `binance-usdm`
/// (no keyless source), or a MAX / eToro symbol never fetched.
fn venue_fees(
    dir: &DataDir,
    a: &BacktestArgs,
    ids: &[InstrumentId],
    asset: FeeAsset,
    notes: &mut Vec<String>,
) -> anyhow::Result<FeeTable> {
    use exchange::paper::FeeRule;
    let rate = |r: Decimal| FeeRule::Rate(RateFee::new(r, r, asset).unwrap_or_else(RateFee::zero));
    let mut rules = Vec::new();
    for id in ids {
        let (rule, what) = match a.venue {
            Venue::BinanceUsdm => anyhow::bail!(
                "--venue binance-usdm needs --fee: Binance publishes the futures fee only to a \
                 signed request (your account's rate)"
            ),
            Venue::Etoro if a.cfd => (
                rate(ETORO_CFD_FEE),
                "0.15% (eToro CFD, demo probe)".to_owned(),
            ),
            venue => match dir.read_fee(id)? {
                Some(f) => (
                    f.rule(asset)
                        .with_context(|| format!("cached fee of {id} out of range"))?,
                    f.describe(),
                ),
                None if venue == Venue::Binance => (
                    rate(BINANCE_SPOT_FEE),
                    "0.1% (Binance spot base rate; a VIP tier or BNB pays less)".to_owned(),
                ),
                None if venue == Venue::BinanceUs => (
                    FeeRule::Rate(
                        RateFee::new(Decimal::ZERO, BINANCE_US_TAKER_FEE, asset)
                            .unwrap_or_else(RateFee::zero),
                    ),
                    "0% maker / 0.02% taker (Binance.US, announced 2026-04-22; unverified: \
                     its fee endpoint needs a key)"
                        .to_owned(),
                ),
                None if venue == Venue::Alpaca => (
                    rate(Decimal::ZERO),
                    "0 (Alpaca: no commission on US stocks; the FINRA TAF and CAT fees on \
                     sells are not modelled)"
                        .to_owned(),
                ),
                None if venue == Venue::Okx => (
                    FeeRule::Rate(
                        RateFee::new(OKX_MAKER_FEE, OKX_TAKER_FEE, asset)
                            .unwrap_or_else(RateFee::zero),
                    ),
                    "0.08% maker / 0.1% taker (OKX Regular user, okx.com/fees 2026-12-23; \
                     unverified: its fee endpoint needs a key)"
                        .to_owned(),
                ),
                None => anyhow::bail!(
                    "no fee cached for {id}: run fetch-data (it records the venue's fee) or \
                     pass --fee"
                ),
            },
        };
        notes.push(format!("note: fee {id}: {what}"));
        let rule = rule
            .scaled(a.cost_scale)
            .with_context(|| format!("fee of {id} × {} out of range", a.cost_scale.normalize()))?;
        rules.push((id.clone(), rule));
    }
    let default = rules
        .first()
        .map(|(_, r)| *r)
        .unwrap_or(FeeRule::Rate(RateFee::zero()));
    Ok(rules
        .into_iter()
        .fold(FeeTable::new(default), |t, (id, r)| t.with(id, r)))
}

/// Caches each stock's dividends as eToro lists them
/// (`<data_dir>/dividends/etoro/<STOCK>.toml`, see [`dividends`]),
/// rewritten every fetch (eToro adds the next one when declared). A
/// symbol and its `.RTH` twin share one list. Not a stock (an ETF, crypto)
/// → none written, a note: eToro lists no ETF's dividends.
async fn fetch_etoro_dividends(
    base: &str,
    data_dir: &Path,
    venue: &bot_core::VenueId,
    symbols: &[Symbol],
) -> anyhow::Result<()> {
    let client = exchange::etoro::EtoroClient::new(
        base.to_owned(),
        exchange::etoro::EtoroKeys::from_env()?,
        exchange::etoro::Account::Demo,
        Duration::from_secs(30),
    );
    let splits = splits::load(venue, None)?;
    let dir = dividends::cache_dir(data_dir, venue);
    let fetched = date::format(now());
    let fetched = fetched.split(' ').next().unwrap_or_default().to_owned();
    let mut done: Vec<Symbol> = Vec::new();
    for s in symbols {
        let stock = dividends::base_symbol(s)?;
        if done.contains(&stock) {
            continue;
        }
        done.push(stock.clone());
        let info = client
            .instrument(&stock)
            .await
            .with_context(|| format!("looking up {stock}"))?;
        if info.kind != "Stocks" {
            println!(
                "{venue}:{stock}: {} — eToro lists no dividends for it; if it pays any, \
                 list them in config/dividends/{}.toml",
                info.kind,
                venue.as_str()
            );
            continue;
        }
        let rows = client
            .dividends(&stock, info.etoro_id)
            .await
            .with_context(|| format!("fetching {stock} dividends"))?;
        let text = dividends::render(venue, &stock, &rows, &splits, &fetched)?;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(format!("{stock}.toml"));
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        println!(
            "{venue}:{stock} dividends: {} listed (cached from {})",
            rows.iter()
                .filter(|r| r.ex_date.as_str() >= dividends::LIST_FROM)
                .count(),
            dividends::LIST_FROM
        );
    }
    Ok(())
}

/// Funding history, clearance fee and (with a key) margin brackets of a
/// perpetual. Brackets are the account's (`/fapi/v1/leverageBracket`,
/// signed) from `brackets_from`'s host; without `BINANCE_API_KEY` /
/// `BINANCE_API_SECRET`, or if that call fails, the cached ones are kept
/// (a warning) and a backtest without any refuses to run.
async fn fetch_perp_data(
    base: &str,
    dir: &DataDir,
    id: &InstrumentId,
    interval: Interval,
    from: Timestamp,
    to: Timestamp,
    brackets_from: BracketsHost,
) -> anyhow::Result<()> {
    use exchange::binance::usdm;
    let client = PublicClient::usdm(base.to_owned());
    let f = backtest::fetch_funding(&client, dir, id, from, to)
        .await
        .with_context(|| format!("fetching {id} funding"))?;
    println!(
        "{id} funding: {} downloaded, {} cached",
        f.downloaded, f.cached
    );
    let m = backtest::fetch_marks(&client, dir, id, interval, from, to)
        .await
        .with_context(|| format!("fetching {id} mark price"))?;
    println!(
        "{id} mark price {}: {} downloaded, {} cached",
        interval.code(),
        m.downloaded,
        m.cached
    );
    let info = client.perp_instrument(id.symbol()).await?;
    let mut brackets = dir.read_perp(id).ok().and_then(|p| p.brackets);
    let network = match brackets_from {
        BracketsHost::Live => Network::Live,
        BracketsHost::Demo => Network::Demo,
        BracketsHost::Testnet => Network::Testnet,
    };
    let host = network;
    match Credentials::from_env()
        .map_err(anyhow::Error::from)
        .and_then(|c| usdm_signed(network, c))
    {
        Ok(signed) => match usdm::brackets(&signed, id.symbol()).await {
            Ok(b) => {
                println!(
                    "{id} margin brackets: {} tiers from {host:?}",
                    b.iter().count()
                );
                brackets = Some(b);
            }
            Err(e) => {
                eprintln!("warning: {id}: margin brackets from {host:?}: {e}; kept the cached ones")
            }
        },
        Err(_) => eprintln!(
            "warning: {id}: no BINANCE_API_KEY/SECRET: margin brackets not fetched (signed endpoint); kept the cached ones"
        ),
    }
    dir.write_perp(
        id,
        &backtest::PerpData {
            liquidation_fee: info.liquidation_fee,
            brackets,
        },
    )?;
    Ok(())
}

/// Caches what a Hyperliquid perp backtest needs besides candles: the
/// funding history over `[from, to)` and the coin's margin tiers as
/// brackets (keyless, from `metaAndAssetCtxs`), clearance 0 (Hyperliquid
/// charges no clearance fee). Hyperliquid publishes no mark-price history:
/// nothing to cache for it.
async fn fetch_hyperliquid_perp_data(
    base: &str,
    dir: &DataDir,
    id: &InstrumentId,
    from: Timestamp,
    to: Timestamp,
) -> anyhow::Result<()> {
    let client = exchange::hyperliquid::HyperliquidClient::new(base.to_owned());
    let f = backtest::fetch_funding(&client, dir, id, from, to)
        .await
        .with_context(|| format!("fetching {id} funding"))?;
    println!(
        "{id} funding: {} downloaded, {} cached",
        f.downloaded, f.cached
    );
    let coin = client.coin(id.symbol()).await?;
    println!(
        "{id} margin tiers: {} (max leverage {})",
        coin.brackets.iter().count(),
        coin.max_leverage
    );
    dir.write_perp(
        id,
        &backtest::PerpData {
            liquidation_fee: Decimal::ZERO,
            brackets: Some(coin.brackets.clone()),
        },
    )?;
    Ok(())
}

/// Exit code of a run refused until a person acts: the kill switch tripped
/// (now or earlier). A service manager mustn't just restart it.
pub(crate) const NEEDS_A_PERSON: i32 = 3;

/// The kill switch said stop (this run, or a marker from an earlier one).
fn needs_a_person(e: &anyhow::Error) -> bool {
    e.downcast_ref::<KillSwitchTripped>().is_some() || e.downcast_ref::<KillSwitchSet>().is_some()
}

fn main() -> std::process::ExitCode {
    match real_main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::ExitCode::from(if needs_a_person(&e) {
                NEEDS_A_PERSON as u8
            } else {
                1
            })
        }
    }
}

#[tokio::main]
async fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let rust_log = std::env::var("RUST_LOG").ok();
    match cli.command {
        Command::Service { cmd } => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            service::run(cmd)
        }
        Command::Audit(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            audit::run(a).await
        }
        Command::Research(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            research::run(a).await
        }
        Command::Replay(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            replay::run(a).await
        }
        Command::Config { cmd } => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            configure::run(cmd)
        }
        Command::Console(a) => {
            init_logging(&config::log_filter(rust_log, None, "info,sqlx=warn"));
            console::run(a).await
        }
        Command::Run(a) => {
            // Config first: it may set the level. Loading logs nothing, and
            // a bad config is reported as main's error. A live run must
            // show its orders and fills by default; sqlx logs every SQL
            // statement at info.
            let cfg = config::Config::load(a.config.as_deref())?;
            logging::init(
                &config::log_filter(rust_log, cfg.log.level.as_deref(), "info,sqlx=warn"),
                &cfg.log,
            );
            let marker = preflight::kill_marker(&cfg);
            check_kill_marker(&marker, a.clear_kill_switch)?;
            let ran = run_bot(a, cfg).await;
            if let Err(e) = &ran
                && let Some(k) = e.downcast_ref::<KillSwitchTripped>()
            {
                let stamp = date::format(Timestamp::from_millis(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0),
                ));
                if let Err(w) = std::fs::create_dir_all("data/kill-switch")
                    .and_then(|()| std::fs::write(&marker, format!("{stamp}: {}\n", k.0)))
                {
                    tracing::error!(error = %w, marker = %marker.display(), "could not record the kill switch");
                }
            }
            // Also as a log line, so the log file (and whatever ships it)
            // says why the bot stopped, not only the terminal.
            if let Err(e) = &ran {
                tracing::error!(error = format!("{e:#}"), "run stopped");
            }
            ran
        }
        // A backtest logging every simulated order would bury its report.
        Command::FetchData(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            fetch_data(a).await
        }
        Command::FetchMacro(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            macro_data::fetch_command(a).await
        }
        Command::Backtest(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            backtest(*a).await
        }
        Command::Sweep(a) => {
            init_logging(&config::log_filter(rust_log, None, "warn"));
            let result = sweep::run(&a).await?;
            for n in &result.notes {
                eprintln!("{n}");
            }
            println!("{result}");
            println!("(model output under the stated fill model; unverified against live)");
            Ok(())
        }
    }
}

/// Text logs on the console with `filter` (already validated): for the
/// commands without a config file.
fn init_logging(filter: &str) {
    logging::init(filter, &config::LogSection::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2h and 5h after the epoch; cash known at the start, the end
    /// unknown (a venue broker), and a spell still open at the end.
    #[test]
    fn each_depeg_spell_is_one_report_line() {
        let usdt = bot_core::Asset::new("USDT").unwrap();
        let spell = |to: Option<i64>, end: Option<Notional>| engine::DepegSpell {
            asset: usdt.clone(),
            from: Timestamp::from_millis(2 * 3_600_000),
            to: to.map(Timestamp::from_millis),
            held_at_start: Some(Notional::new(Decimal::new(9005, 1))),
            held_at_end: end,
        };
        assert_eq!(
            depeg_lines(&[
                spell(Some(5 * 3_600_000), None),
                spell(None, Some(Notional::ZERO))
            ]),
            vec![
                "depeg            USDT off its peg 1970-01-01 02:00 UTC → 1970-01-01 05:00 UTC: \
                 held 900.5 USDT then, n/a at the end",
                "depeg            USDT off its peg 1970-01-01 02:00 UTC → the end of the run: \
                 held 900.5 USDT then, 0 at the end",
            ]
        );
    }

    /// The dashboard's lines come from a fresh build of the run's
    /// strategy: the rsi_reversion example (rsi_period 14, levels 30 / 70)
    /// over 20 rising 1h bars has an RSI from bar 14 on (15 closes), all
    /// 100 (no losses), in the `rsi` pane. A strategy that doesn't build
    /// draws nothing.
    #[test]
    fn the_dashboard_lines_are_the_run_strategys_own() {
        use rust_decimal_macros::dec;
        let mut cfg = config::Config::load(Some(std::path::Path::new(
            "../../config/examples/rsi_reversion.toml",
        )))
        .unwrap();
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        let bars: Vec<bot_core::Candle> = (0..20i64)
            .map(|i| {
                let p = bot_core::Price::new(dec!(100) + Decimal::from(i));
                bot_core::Candle::new(bot_core::CandleSpec {
                    instrument: id.clone(),
                    interval: bot_core::Interval::H1,
                    open_time: Timestamp::from_millis(i * 3_600_000),
                    close_time: Timestamp::from_millis(i * 3_600_000 + 3_599_999),
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: bot_core::Qty::new(dec!(1)),
                    quote_volume: Notional::new(p.get()),
                })
                .unwrap()
            })
            .collect();
        let refs: Vec<&bot_core::Candle> = bars.iter().collect();
        let f = chart_overlay(&cfg).unwrap();
        let lines = f(&id, &refs);
        assert_eq!(lines.len(), 1);
        assert_eq!((lines[0].name, lines[0].pane), ("rsi", Some("rsi")));
        assert_eq!(lines[0].levels, vec!["30".to_owned(), "70".to_owned()]);
        let pts: Vec<(i64, &str)> = lines[0]
            .points
            .iter()
            .map(|(t, v)| (t / 3_600_000, v.as_str()))
            .collect();
        assert_eq!(pts, (14..20).map(|i| (i, "100")).collect::<Vec<_>>());
        cfg.strategy.name = "no_such_strategy".into();
        assert!(chart_overlay(&cfg).is_none());
    }

    /// `backtest --filings` / `--depeg` end to end, through the function the
    /// CLI and console share, on cached data only (no download: both caches
    /// reach past `--to`). dca buys every hour from flat 100 bars. Without
    /// flags the first buy fills at 1h, so equity first moves at the bar
    /// closing 2h − 1 ms. USDT off its peg from the cache's start (0.95 at
    /// −3h, −2h: known −50 min), back at the 3h and 4h closes (1.0: known
    /// 5h10): the buys decided at bars closing 1h − 1 … 5h − 1 are refused,
    /// the one at 6h − 1 fills at 6h, equity moves at 7h − 1. An 8-K with
    /// item 1.03 accepted at 0 (known 0:15) refuses every buy for its year;
    /// with `--listing-gate` too it still does (1.03 gates either way).
    #[tokio::test]
    async fn backtests_gate_on_cached_filings_and_depegs() {
        use bot_core::{
            Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Price, Qty,
        };
        use rust_decimal_macros::dec;
        const HOUR: i64 = 3_600_000;
        let dir = std::env::temp_dir().join(format!("bt-guards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = DataDir::new(dir.clone());
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        data.write_instrument(
            &Instrument::new(InstrumentSpec {
                id: id.clone(),
                class: AssetClass::Spot,
                base: Asset::new("BTC").unwrap(),
                quote: Asset::new("USDT").unwrap(),
                tick_size: Price::new(dec!(0.01)),
                lot_size: Qty::new(dec!(0.00001)),
                min_qty: Qty::new(dec!(0.00001)),
                min_notional: Notional::new(dec!(5)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap(),
        )
        .unwrap();
        let bars: Vec<Candle> = (0..49)
            .map(|i: i64| {
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i * HOUR),
                    close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                    open: Price::new(dec!(100)),
                    high: Price::new(dec!(100)),
                    low: Price::new(dec!(100)),
                    close: Price::new(dec!(100)),
                    volume: Qty::new(dec!(1)),
                    quote_volume: Notional::new(dec!(100)),
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::H1, &bars).unwrap();
        let params = dir.join("p.toml");
        std::fs::write(
            &params,
            "coin = \"BTCUSDT\"\nquote_amount = \"10\"\nevery = \"hour\"\nfee = \"0.001\"\nslippage_bps = \"0\"\n",
        )
        .unwrap();
        let args = |extra: &[&str]| {
            let mut v: Vec<String> = [
                "cli",
                "backtest",
                "--strategy",
                "dca",
                "--symbol",
                "BTCUSDT",
                "--interval",
                "1h",
                "--from",
                "1970-01-01",
                "--to",
                "1970-01-03",
                "--initial-cash",
                "1000",
                "--fee",
                "0.001",
                "--slippage-bps",
                "0",
                "--history-len",
                "1",
            ]
            .map(String::from)
            .to_vec();
            v.extend([
                "--params".into(),
                params.display().to_string(),
                "--data-dir".into(),
                dir.display().to_string(),
            ]);
            v.extend(extra.iter().map(|s| (*s).to_owned()));
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            a
        };
        let p = || Params::from_toml(&std::fs::read_to_string(&params).unwrap()).unwrap();
        let first_move = |r: &backtest::Report| {
            r.equity_curve
                .iter()
                .find(|(_, e)| e.get() != dec!(1000))
                .map(|(t, _)| t.as_millis())
        };

        let (plain, _) = backtest_report(&args(&[]), p()).await.unwrap();
        assert_eq!(first_move(&plain), Some(2 * HOUR - 1));

        let mut csv = String::from("open_ms,close\n");
        for h in -3..60i64 {
            let c = if h < 3 { "0.95" } else { "1.0" };
            csv.push_str(&format!("{},{c}\n", h * HOUR));
        }
        let p_dir = dir.join("depeg").join("bitstamp");
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::write(p_dir.join("USDTUSD-1h.csv"), csv).unwrap();
        let (r, notes) = backtest_report(&args(&["--depeg", "USDT"]), p())
            .await
            .unwrap();
        assert_eq!(first_move(&r), Some(7 * HOUR - 1), "{notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("1 depeg episode")),
            "{notes:?}"
        );

        let f_dir = dir.join("filings").join("sec");
        std::fs::create_dir_all(&f_dir).unwrap();
        std::fs::write(
            f_dir.join("BTCUSDT.json"),
            r#"{"ticker":"BTCUSDT","cik":1,"filings":[{"accession":"0000000001-70-000001","form":"8-K","items":["1.03"],"accepted_at":0}]}"#,
        )
        .unwrap();
        for extra in [
            &["--filings", "BTCUSDT"][..],
            &["--filings", "btcusdt", "--listing-gate"],
        ] {
            let (r, notes) = backtest_report(&args(extra), p()).await.unwrap();
            assert_eq!(r.fills, 0, "{notes:?}");
            assert!(
                notes.iter().any(|n| n.contains("1 SEC 8-Ks replayed")),
                "{notes:?}"
            );
        }
        let err = backtest_report(&args(&["--filings", "ETHUSDT"]), p())
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("not in the whitelist"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--benchmark ETHUSDT` beside a BTC run: buy-and-hold of ETH alone,
    /// 99% of the 1000 cash (990, room for the buy's fee), the run's fee
    /// and slippage stated, only ETH's filings, no kill switch.
    #[test]
    fn the_benchmark_holds_its_symbol_with_the_runs_cash_and_costs() {
        let Command::Backtest(a) = Cli::parse_from([
            "cli",
            "backtest",
            "--strategy",
            "sma_trend",
            "--symbol",
            "BTCUSDT",
            "--from",
            "2024-01-01",
            "--to",
            "2024-02-01",
            "--fee",
            "0.001",
            "--slippage-bps",
            "5",
            "--kill-drawdown",
            "0.2",
            "--filings",
            "BTCUSDT,ethusdt",
            "--benchmark",
            "ETHUSDT",
        ])
        .command
        else {
            panic!("not backtest");
        };
        let sym = a.stats.benchmark.clone().unwrap();
        let b = benchmark_args(&a, &sym).unwrap();
        assert_eq!(b.strategy, "buy_and_hold");
        assert_eq!(b.symbol, vec![Symbol::new("ETHUSDT").unwrap()]);
        assert_eq!(b.guards.filings, vec!["ethusdt".to_owned()]);
        assert_eq!(b.kill_drawdown, None);
        assert_eq!((b.daily_loss, b.daily_loss_flatten), (None, false));
        assert_eq!(b.stats, StatsArgs::default());
        let t: toml::Table = benchmark_params(&b, None).unwrap().parse("params").unwrap();
        assert_eq!(t["coin"].as_str(), Some("binance:ETHUSDT"));
        assert_eq!(t["quote_amount"].as_str(), Some("990.00"));
        assert_eq!(t["fee"].as_str(), Some("0.001"));
        assert_eq!(t["slippage_bps"].as_str(), Some("5"));
        strategy::build("buy_and_hold", &benchmark_params(&b, None).unwrap()).unwrap();
        let t: toml::Table = benchmark_params(&b, Some(Decimal::new(250, 0)))
            .unwrap()
            .parse("params")
            .unwrap();
        assert_eq!(t["quote_amount"].as_str(), Some("250"));
        // More than the cash would only be refused at the buy: refused here.
        let err = benchmark_params(&b, Some(Decimal::new(1001, 0))).unwrap_err();
        assert!(
            format!("{err:#}").contains("at most --initial-cash"),
            "{err:#}"
        );
    }

    /// A run with `--depeg USDT,USDC --depeg-exit --depeg-exit-to
    /// USDCUSDT` and `--benchmark BTCUSDT`: the benchmark keeps the watch
    /// (its buy is still refused while USDT is off) but neither exit, so
    /// its depeg gate resolves against its one-symbol whitelist.
    #[test]
    fn the_benchmark_drops_the_depeg_exit() {
        let Command::Backtest(a) = Cli::parse_from([
            "cli",
            "backtest",
            "--strategy",
            "sma_trend",
            "--symbol",
            "BTCUSDT,USDCUSDT",
            "--from",
            "2024-01-01",
            "--to",
            "2024-02-01",
            "--slippage-bps",
            "5",
            "--depeg",
            "USDT,USDC",
            "--depeg-exit",
            "--depeg-exit-to",
            "USDCUSDT",
            "--benchmark",
            "BTCUSDT",
        ])
        .command
        else {
            panic!("not backtest");
        };
        let b = benchmark_args(&a, a.stats.benchmark.as_ref().unwrap()).unwrap();
        assert_eq!(b.guards.depeg, vec!["USDT".to_owned(), "USDC".to_owned()]);
        assert!(!b.guards.depeg_exit);
        assert_eq!(b.guards.depeg_exit_to, None);
        let gate = b
            .guards
            .depeg_gate(&["binance:BTCUSDT".parse::<InstrumentId>().unwrap()])
            .unwrap();
        assert!(gate.refuse && !gate.exit && gate.exit_to.is_none());
    }

    /// `--benchmark-leverage` replaces the run's leverage on a perpetual
    /// venue only; spot has none to replace (refused, not ignored). The
    /// sizing flags need `--benchmark`.
    #[test]
    fn the_benchmark_leverage_is_its_own_on_perps_only() {
        let parse = |venue: &str, extra: &[&str]| {
            let mut v = vec![
                "cli",
                "backtest",
                "--venue",
                venue,
                "--strategy",
                "sma_long_short",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "5",
            ];
            v.extend_from_slice(extra);
            Cli::try_parse_from(v).map(|c| match c.command {
                Command::Backtest(a) => a,
                _ => panic!("not backtest"),
            })
        };
        let bench = |a: &BacktestArgs| benchmark_args(a, a.stats.benchmark.as_ref().unwrap());
        let a = parse(
            "binance-usdm",
            &[
                "--leverage",
                "2",
                "--benchmark",
                "BTCUSDT",
                "--benchmark-leverage",
                "1",
            ],
        )
        .unwrap();
        assert_eq!(bench(&a).unwrap().leverage, Some(1));
        let a = parse(
            "binance-usdm",
            &["--leverage", "2", "--benchmark", "BTCUSDT"],
        )
        .unwrap();
        assert_eq!(bench(&a).unwrap().leverage, Some(2));
        let a = parse(
            "binance",
            &["--benchmark", "BTCUSDT", "--benchmark-leverage", "1"],
        )
        .unwrap();
        let err = bench(&a).err().unwrap();
        assert!(format!("{err:#}").contains("binance-usdm"), "{err:#}");
        assert!(parse("binance", &["--benchmark-amount", "100"]).is_err());
        assert!(parse("binance-usdm", &["--benchmark-leverage", "1"]).is_err());
        assert!(
            parse(
                "binance",
                &["--benchmark", "BTCUSDT", "--benchmark-amount", "0"]
            )
            .is_err()
        );
    }

    /// `--benchmark-amount` sizes the benchmark's one buy; the rest of the
    /// cash idles. 1h bars at 100 (bars 0–4) then 200 (5–9), cash 1000, fee
    /// 0.1% in the received asset (base on a buy), no slippage: decided at
    /// bar 0's close, filled at bar 1's open 100. With 300: 3 BTC bought,
    /// 2.997 kept, equity 700 + 2.997·200 = 1299.4. Default 99% (990): 9.9
    /// bought, 9.8901 kept, 10 + 9.8901·200 = 1988.02.
    #[tokio::test]
    async fn the_benchmark_amount_sizes_its_buy() {
        use bot_core::{
            Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Price, Qty,
        };
        use rust_decimal_macros::dec;
        const HOUR: i64 = 3_600_000;
        let dir = std::env::temp_dir().join(format!("bt-bench-amount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = DataDir::new(dir.clone());
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        data.write_instrument(
            &Instrument::new(InstrumentSpec {
                id: id.clone(),
                class: AssetClass::Spot,
                base: Asset::new("BTC").unwrap(),
                quote: Asset::new("USDT").unwrap(),
                tick_size: Price::new(dec!(0.01)),
                lot_size: Qty::new(dec!(0.00001)),
                min_qty: Qty::new(dec!(0.00001)),
                min_notional: Notional::new(dec!(5)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap(),
        )
        .unwrap();
        let bars: Vec<Candle> = (0..10)
            .map(|i: i64| {
                let p = Price::new(if i < 5 { dec!(100) } else { dec!(200) });
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i * HOUR),
                    close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Qty::new(dec!(1)),
                    quote_volume: Notional::new(p.get()),
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::H1, &bars).unwrap();
        let equity = |extra: &[&str]| {
            let mut v: Vec<String> = [
                "cli",
                "backtest",
                "--strategy",
                "sma_trend",
                "--symbol",
                "BTCUSDT",
                "--interval",
                "1h",
                "--from",
                "1970-01-01",
                "--to",
                "1970-01-02",
                "--initial-cash",
                "1000",
                "--fee",
                "0.001",
                "--slippage-bps",
                "0",
                "--history-len",
                "1",
                "--benchmark",
                "BTCUSDT",
            ]
            .map(String::from)
            .to_vec();
            v.extend(extra.iter().map(|s| s.to_string()));
            v.push("--data-dir".into());
            v.push(dir.display().to_string());
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            async move {
                let b = benchmark_args(&a, a.stats.benchmark.as_ref().unwrap()).unwrap();
                let p = benchmark_params(&b, a.stats.benchmark_amount).unwrap();
                let (r, notes) = backtest_report(&b, p).await.unwrap();
                (r.final_equity.get(), notes)
            }
        };
        let (e, notes) = equity(&["--benchmark-amount", "300"]).await;
        assert_eq!(e, dec!(1299.4), "{notes:?}");
        let (e, notes) = equity(&[]).await;
        assert_eq!(e, dec!(1988.02), "{notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A spot + futures hedge (`--perp-symbol`) with `--benchmark`: the
    /// benchmark holds spot alone, so the hedge's `--leverage` and
    /// `--clearance` are dropped (kept, `backtest_report` refuses them on
    /// spot and the benchmark never runs); a perp venue keeps them.
    #[test]
    fn a_hedges_benchmark_holds_spot_without_the_futures_leverage() {
        let parse = |venue: &str, extra: &[&str]| {
            let mut v = vec![
                "cli",
                "backtest",
                "--venue",
                venue,
                "--strategy",
                "funding_carry",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "5",
                "--leverage",
                "2",
                "--clearance",
                "0.01",
                "--benchmark",
                "BTCUSDT",
            ];
            v.extend_from_slice(extra);
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            a
        };
        let a = parse(
            "binance",
            &["--perp-symbol", "BTCUSDT", "--perp-cash", "500"],
        );
        let b = benchmark_args(&a, a.stats.benchmark.as_ref().unwrap()).unwrap();
        assert_eq!((b.leverage, b.clearance), (None, None));
        assert!(b.perp_symbol.is_empty() && b.perp_cash.is_none());
        let a = parse("binance-usdm", &[]);
        let b = benchmark_args(&a, a.stats.benchmark.as_ref().unwrap()).unwrap();
        assert_eq!(b.leverage, Some(2));
        assert_eq!(b.clearance, Some(Decimal::new(1, 2)));
    }

    /// `backtest --indicators` end to end, through the same function as the
    /// CLI and the console: `strategies/regime_trend.rhai` on a triangle
    /// wave, VIX 40 on days −10..=4 and 15 from day 5, S&P rising. Day 5's
    /// 15 is known at day 7 00:00 UTC (2 days later), so nothing is bought
    /// before day 7; with VIX 15 throughout it buys days earlier (the
    /// series decided). Without `--indicators` it never buys.
    #[cfg(feature = "rhai")]
    #[tokio::test]
    async fn backtests_replay_indicators_two_days_after_their_day() {
        use bot_core::{
            Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Price, Qty,
        };
        use rust_decimal_macros::dec;
        const DAY: i64 = 86_400_000;
        const HOUR: i64 = 3_600_000;
        let dir = std::env::temp_dir().join(format!("bt-macro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = DataDir::new(dir.clone());
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        data.write_instrument(
            &Instrument::new(InstrumentSpec {
                id: id.clone(),
                class: AssetClass::Spot,
                base: Asset::new("BTC").unwrap(),
                quote: Asset::new("USDT").unwrap(),
                tick_size: Price::new(dec!(0.01)),
                lot_size: Qty::new(dec!(0.00001)),
                min_qty: Qty::new(dec!(0.00001)),
                min_notional: Notional::new(dec!(5)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap(),
        )
        .unwrap();
        let closes: Vec<Decimal> = (0..=264)
            .map(|i: i64| {
                let k = i % 40;
                dec!(80) + Decimal::from(if k < 20 { k * 2 } else { (40 - k) * 2 })
            })
            .collect();
        let bars: Vec<Candle> = (1..closes.len())
            .map(|i| {
                let (o, c) = (closes[i - 1], closes[i]);
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i as i64 * HOUR),
                    close_time: Timestamp::from_millis(i as i64 * HOUR + HOUR - 1),
                    open: Price::new(o),
                    high: Price::new(o.max(c) + dec!(0.5)),
                    low: Price::new(o.min(c) - dec!(0.5)),
                    close: Price::new(c),
                    volume: Qty::new(dec!(1)),
                    quote_volume: Notional::new(c),
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::H1, &bars).unwrap();
        let day = |d: i64| {
            let t = date::format(Timestamp::from_millis(d * DAY));
            t[..10].to_owned()
        };
        let cache = |key: &str, rows: Vec<(i64, Decimal)>| {
            let mut text = String::from("date,value\n");
            for (d, v) in rows {
                text.push_str(&format!("{},{v}\n", day(d)));
            }
            let p = dir.join("macro").join(format!("{key}.csv"));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        cache(
            "sp500",
            (-10..12).map(|d| (d, Decimal::from(4000 + d))).collect(),
        );
        let params = dir.join("regime.toml");
        std::fs::write(
            &params,
            format!(
                "script = {:?}\ncoin = \"BTCUSDT\"\nsma_period = 5\nquote_amount = \"100\"\n\
                 vix_max = \"25\"\nsp500_days = 3\nmax_age_days = 5\nfee = \"0.001\"\n\
                 slippage_bps = \"0\"",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../strategies/regime_trend.rhai"
                )
            ),
        )
        .unwrap();
        let args = |indicators: &str| {
            let mut v = vec![
                "cli".to_owned(),
                "backtest".into(),
                "--strategy".into(),
                "rhai".into(),
                "--symbol".into(),
                "BTCUSDT".into(),
                "--interval".into(),
                "1h".into(),
                "--from".into(),
                day(1),
                "--to".into(),
                day(11),
                "--initial-cash".into(),
                "1000".into(),
                "--slippage-bps".into(),
                "0".into(),
                "--history-len".into(),
                "20".into(),
                "--params".into(),
                params.display().to_string(),
                "--data-dir".into(),
                dir.display().to_string(),
            ];
            if !indicators.is_empty() {
                v.extend(["--indicators".into(), indicators.into()]);
            }
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            a
        };
        // The first close time at which equity left the starting cash: the
        // first buy's fill (its fee moves equity).
        let p = || Params::from_toml(&std::fs::read_to_string(&params).unwrap()).unwrap();
        let first_trade = |r: &backtest::Report| {
            r.equity_curve
                .iter()
                .find(|(_, e)| e.get() != dec!(1000))
                .map(|(t, _)| t.as_millis())
        };

        let (none, _) = backtest_report(&args(""), p()).await.unwrap();
        assert_eq!(none.fills, 0, "no series: no buy");

        cache(
            "vix",
            (-10..12)
                .map(|d| (d, if d <= 4 { dec!(40) } else { dec!(15) }))
                .collect(),
        );
        let (gated, notes) = backtest_report(&args("vix,sp500"), p()).await.unwrap();
        assert!(
            notes
                .iter()
                .any(|n| n.contains("vix: ") && n.contains("2 days after")),
            "{notes:?}"
        );
        let t = first_trade(&gated).expect("bought once calm");
        assert!(t >= 7 * DAY, "bought at {t}, before day 5's VIX was known");

        cache("vix", (-10..12).map(|d| (d, dec!(15))).collect());
        let (calm, _) = backtest_report(&args("vix,sp500"), p()).await.unwrap();
        assert!(
            first_trade(&calm).unwrap() < 7 * DAY,
            "the series didn't decide"
        );

        let e = backtest_report(&args("vix,fear_greed"), p())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("unknown indicator"), "{e:#}");

        // --risk-free: the same run, Sharpe also over the cached bill rate
        // (lower: the bill's return comes off every step); a non-rate
        // series is refused.
        cache("tbill_3m", (-10..12).map(|d| (d, dec!(5))).collect());
        let mut rf = args("vix,sp500");
        rf.risk_free = Some("tbill_3m".into());
        let (over, _) = backtest_report(&rf, p()).await.unwrap();
        assert_eq!(over.sharpe, calm.sharpe);
        assert_eq!(over.risk_free.as_deref(), Some("tbill_3m"));
        assert!(over.excess_sharpe.unwrap() < over.sharpe.unwrap());
        assert!(over.to_string().contains("sharpe over tbill_3m"), "{over}");
        rf.risk_free = Some("vix".into());
        let e = backtest_report(&rf, p()).await.unwrap_err();
        assert!(format!("{e:#}").contains("not a rate"), "{e:#}");

        // --cash-interest: no series, so never a buy: all 1000 idle from
        // the first close to the last at the flat 5%: 1000·0.05·span/365 d.
        // Orders unchanged; a share outside (0, 1] refused.
        let mut ci = args("");
        ci.cash_interest = Some("tbill_3m".into());
        let (paid, notes) = backtest_report(&ci, p()).await.unwrap();
        assert_eq!(paid.fills, none.fills);
        let span =
            paid.equity_curve.last().unwrap().0.as_millis() - paid.equity_curve[0].0.as_millis();
        let want = dec!(50) * Decimal::from(span) / Decimal::from(365 * DAY);
        assert_eq!(paid.cash_interest.get().round_dp(12), want.round_dp(12));
        assert_eq!(
            paid.final_equity.get().round_dp(12),
            (dec!(1000) + want).round_dp(12)
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("idle cash earns 1 of tbill_3m")),
            "{notes:?}"
        );
        ci.cash_share = Some(dec!(0));
        let e = backtest_report(&ci, p()).await.unwrap_err();
        assert!(format!("{e:#}").contains("(0, 1]"), "{e:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn venue_picks_ids_and_data_host() {
        assert_eq!(Venue::Binance.id().as_str(), "binance");
        assert_eq!(Venue::Max.id().as_str(), "max");
        assert_eq!(data_url(Venue::Binance), "https://data-api.binance.vision");
        assert_eq!(data_url(Venue::Max), "https://max-api.maicoin.com");
        let cli = Cli::try_parse_from([
            "cli",
            "fetch-data",
            "--venue",
            "max",
            "--symbol",
            "BTCTWD",
            "--from",
            "2024-01-01",
        ])
        .unwrap();
        let Command::FetchData(a) = cli.command else {
            panic!("not fetch-data");
        };
        assert_eq!((a.venue, a.base_url), (Venue::Max, None));
    }

    /// `backtest --daily-loss`: an exact positive amount, flatten only
    /// beside it; zero refused.
    #[test]
    fn daily_loss_flags() {
        let parse = |extra: &[&str]| {
            let mut args = vec![
                "cli",
                "backtest",
                "--strategy",
                "sma_trend",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "5",
            ];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        let Command::Backtest(a) = parse(&["--daily-loss", "50", "--daily-loss-flatten"])
            .unwrap()
            .command
        else {
            panic!("not backtest");
        };
        assert_eq!(
            (a.daily_loss, a.daily_loss_flatten),
            (Some(Decimal::new(50, 0)), true)
        );
        assert!(parse(&["--daily-loss-flatten"]).is_err());
        assert!(parse(&["--daily-loss", "0"]).is_err());
    }

    /// `backtest --stale-after-bars`: a whole number of bars, at least 1.
    #[test]
    fn stale_after_bars_flag() {
        let parse = |v: &str| {
            Cli::try_parse_from([
                "cli",
                "backtest",
                "--strategy",
                "sma_trend",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "5",
                "--stale-after-bars",
                v,
            ])
        };
        let Command::Backtest(a) = parse("3").unwrap().command else {
            panic!("not backtest");
        };
        assert_eq!(a.stale_after_bars, Some(3));
        assert!(parse("0").is_err());
        assert!(parse("1.5").is_err());
    }

    /// `backtest --max-exposure`: an exact positive amount; zero refused
    /// (it would refuse every buy).
    #[test]
    fn max_exposure_flag_is_positive() {
        let parse = |v: &str| {
            Cli::try_parse_from([
                "cli",
                "backtest",
                "--strategy",
                "sma_trend",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "5",
                "--max-exposure",
                v,
            ])
        };
        let Command::Backtest(a) = parse("5000").unwrap().command else {
            panic!("not backtest");
        };
        assert_eq!(a.max_exposure, Some(Decimal::new(5000, 0)));
        assert!(parse("0").is_err());
        assert!(parse("1e3").is_err());
    }

    /// `backtest --group`: name, symbols (bare or full ids: the amount
    /// follows the last `:`), positive exact amount; repeatable.
    #[test]
    fn group_flags_parse_and_repeat() {
        let parse = |vs: &[&str]| {
            let mut v = vec![
                "cli",
                "backtest",
                "--strategy",
                "sma_trend",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "5",
            ];
            for g in vs {
                v.extend(["--group", g]);
            }
            Cli::try_parse_from(v)
        };
        let Command::Backtest(a) =
            parse(&["majors=BTCUSDT, ETHUSDT:5000", "one=binance:SOLUSDT:250.5"])
                .unwrap()
                .command
        else {
            panic!("not backtest");
        };
        assert_eq!(
            a.group,
            vec![
                GroupArg {
                    name: "majors".into(),
                    symbols: vec!["BTCUSDT".into(), "ETHUSDT".into()],
                    max_exposure: Decimal::new(5000, 0),
                },
                GroupArg {
                    name: "one".into(),
                    symbols: vec!["binance:SOLUSDT".into()],
                    max_exposure: Decimal::new(2505, 1),
                },
            ]
        );
        for bad in [
            "majors",
            "majors=BTCUSDT",
            "majors=:100",
            "majors=BTCUSDT:0",
            "m=BTCUSDT:1e3",
        ] {
            assert!(parse(&[bad]).is_err(), "{bad}");
        }
    }

    /// A group through the backtest command (the live engine's check, on
    /// replayed bars): rebalance, weights 0.3 each of BTC, ETH, SOL
    /// (capital 1000, fee and slippage 0, every bar 100), so each coin's
    /// target is 300 = 3 units, bought in one event in coin order. Group
    /// "all" capped at 700: BTC 0 + 300, ETH 300 routed + 300 = 600 fit;
    /// SOL 600 + 300 = 900 > 700 refused. Rebalance's backoff spaces the
    /// retries (BTC and ETH stay on target, SOL 0.3 off): bar 0 refused
    /// (skip 1); bar 1's fills reset it, refused again (skip 1); bar 2
    /// skipped; bar 3 refused: 3 refusals. Without the group: all three
    /// fill, nothing refused. A group naming a symbol outside the run is
    /// refused before any bar.
    #[tokio::test]
    async fn a_backtest_group_caps_what_its_coins_hold_together() {
        use bot_core::{
            Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Price, Qty,
        };
        let root = std::env::temp_dir().join(format!("group-bt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = DataDir::new(root.clone());
        for base in ["BTC", "ETH", "SOL"] {
            let id: InstrumentId = format!("binance:{base}USDT").parse().unwrap();
            let one = |v: &str| v.parse::<Decimal>().unwrap();
            data.write_instrument(
                &Instrument::new(InstrumentSpec {
                    id: id.clone(),
                    class: AssetClass::Spot,
                    base: Asset::new(base).unwrap(),
                    quote: Asset::new("USDT").unwrap(),
                    tick_size: Price::new(one("0.01")),
                    lot_size: Qty::new(one("0.00001")),
                    min_qty: Qty::new(one("0.00001")),
                    min_notional: Notional::new(one("5")),
                    max_open_orders: None,
                    max_open_stops: None,
                    price_band: None,
                })
                .unwrap(),
            )
            .unwrap();
            let bars: Vec<Candle> = (0..4)
                .map(|i| {
                    const HOUR: i64 = 3_600_000;
                    let px = Price::new(one("100"));
                    Candle::new(CandleSpec {
                        instrument: id.clone(),
                        interval: Interval::H1,
                        open_time: Timestamp::from_millis(i * HOUR),
                        close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                        open: px,
                        high: px,
                        low: px,
                        close: px,
                        volume: Qty::new(one("100")),
                        quote_volume: Notional::new(one("10000")),
                    })
                    .unwrap()
                })
                .collect();
            data.write_klines(&id, Interval::H1, &bars).unwrap();
        }
        let params = Params::from_toml(
            "weights = { BTCUSDT = \"0.3\", ETHUSDT = \"0.3\", SOLUSDT = \"0.3\" }\n\
             capital = \"1000\"\nband = \"0.05\"\nfee = \"0\"\nslippage_bps = \"0\"\n",
        )
        .unwrap();
        let args = |groups: &[&str]| -> BacktestArgs {
            let mut v = vec![
                "cli",
                "backtest",
                "--strategy",
                "rebalance",
                "--symbol",
                "BTCUSDT,ETHUSDT,SOLUSDT",
                "--interval",
                "1h",
                "--from",
                "1970-01-01",
                "--to",
                "1970-01-02",
                "--initial-cash",
                "1000",
                "--fee",
                "0",
                "--slippage-bps",
                "0",
                "--history-len",
                "2",
                "--data-dir",
                root.to_str().unwrap(),
            ];
            for g in groups {
                v.extend(["--group", g]);
            }
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            *a
        };
        let bought = |r: &backtest::Report| -> Vec<(String, Decimal)> {
            r.trades
                .iter()
                .map(|t| (t.fill.instrument.symbol().to_string(), t.fill.qty.get()))
                .collect()
        };
        let (r, _) = backtest_report(&args(&["all=BTCUSDT,ETHUSDT,SOLUSDT:700"]), params.clone())
            .await
            .unwrap();
        assert_eq!(
            bought(&r),
            vec![
                ("BTCUSDT".into(), Decimal::new(3, 0)),
                ("ETHUSDT".into(), Decimal::new(3, 0)),
            ]
        );
        assert_eq!(r.rejected_signals, 3);
        let (r, _) = backtest_report(&args(&[]), params.clone()).await.unwrap();
        assert_eq!(bought(&r).len(), 3);
        assert_eq!(r.rejected_signals, 0);
        let e = backtest_report(&args(&["x=DOGEUSDT:700"]), params)
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("DOGEUSDT: not in the whitelist"),
            "{e:#}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Revolut X: its own ids and host; its candles need a key, so
    /// `fetch-data` without one names the variable before any request.
    #[tokio::test]
    async fn revolut_x_fetch_needs_its_key() {
        assert_eq!(Venue::RevolutX.id().as_str(), "revolut-x");
        assert_eq!(data_url(Venue::RevolutX), "https://revx.revolut.com");
        let cli = Cli::try_parse_from([
            "cli",
            "fetch-data",
            "--venue",
            "revolut-x",
            "--symbol",
            "BTCUSD",
            "--from",
            "2024-01-01",
            "--base-url",
            "http://127.0.0.1:9",
        ])
        .unwrap();
        let Command::FetchData(a) = cli.command else {
            panic!("not fetch-data");
        };
        assert_eq!(a.venue, Venue::RevolutX);
        if std::env::var_os(exchange::revolut_x::API_KEY_VAR).is_none() {
            let e = fetch_data(a).await.unwrap_err();
            assert!(
                format!("{e:#}").contains("REVOLUT_X_API_KEY is not set"),
                "{e:#}"
            );
        }
    }

    /// OKX: its own ids and keyless host; `fetch-data --venue okx` parses
    /// with no key in the environment.
    #[test]
    fn okx_fetch_is_keyless() {
        assert_eq!(Venue::Okx.id().as_str(), "okx");
        assert_eq!(data_url(Venue::Okx), "https://www.okx.com");
        let cli = Cli::try_parse_from([
            "cli",
            "fetch-data",
            "--venue",
            "okx",
            "--symbol",
            "BTCUSDT",
            "--from",
            "2024-01-01",
        ])
        .unwrap();
        let Command::FetchData(a) = cli.command else {
            panic!("not fetch-data");
        };
        assert_eq!((a.venue, a.base_url), (Venue::Okx, None));
    }

    /// Bybit: its own ids and keyless host; `fetch-data --venue bybit`
    /// parses with no key in the environment.
    #[test]
    fn bybit_fetch_is_keyless() {
        assert_eq!(Venue::Bybit.id().as_str(), "bybit");
        assert_eq!(data_url(Venue::Bybit), "https://api.bybit.com");
        let cli = Cli::try_parse_from([
            "cli",
            "fetch-data",
            "--venue",
            "bybit",
            "--symbol",
            "BTCUSDT",
            "--from",
            "2024-01-01",
        ])
        .unwrap();
        let Command::FetchData(a) = cli.command else {
            panic!("not fetch-data");
        };
        assert_eq!((a.venue, a.base_url), (Venue::Bybit, None));
    }

    /// Hyperliquid: its own ids and keyless host; `fetch-data --venue
    /// hyperliquid` needs no key or wallet.
    #[test]
    fn hyperliquid_fetch_is_keyless() {
        assert_eq!(Venue::Hyperliquid.id().as_str(), "hyperliquid");
        assert_eq!(data_url(Venue::Hyperliquid), "https://api.hyperliquid.xyz");
        let cli = Cli::try_parse_from([
            "cli",
            "fetch-data",
            "--venue",
            "hyperliquid",
            "--symbol",
            "BTC",
            "--from",
            "2026-12-01",
        ])
        .unwrap();
        let Command::FetchData(a) = cli.command else {
            panic!("not fetch-data");
        };
        assert_eq!((a.venue, a.base_url), (Venue::Hyperliquid, None));
    }

    /// A Hyperliquid perp backtest from the cache `fetch-data` writes:
    /// candles, the coin's margin tiers (40x, keyless), the base-tier fee,
    /// funding without a price. buy_and_hold's 100 USDC budget buys 100 /
    /// 100 = 1 BTC of notional at bar 1's open (a perp's quote size is
    /// notional; the fee comes from the wallet). Funding 0.0001 at 3h +
    /// 5 ms is valued at bar 3's open (100, no mark): −1·100·0.0001 =
    /// −0.01. No mark history: the warning says so.
    #[tokio::test]
    async fn hyperliquid_backtests_from_the_cache() {
        use bot_core::{
            Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec, Price, Qty,
        };
        use rust_decimal_macros::dec;
        const HOUR: i64 = 3_600_000;
        let dir = std::env::temp_dir().join(format!("bt-hl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = DataDir::new(dir.clone());
        let id: InstrumentId = "hyperliquid:BTC".parse().unwrap();
        data.write_instrument(
            &Instrument::new(InstrumentSpec {
                id: id.clone(),
                class: AssetClass::Perpetual,
                base: Asset::new("BTC").unwrap(),
                quote: Asset::new("USDC").unwrap(),
                tick_size: Price::new(dec!(1)),
                lot_size: Qty::new(dec!(0.00001)),
                min_qty: Qty::new(dec!(0.00001)),
                min_notional: Notional::new(dec!(10)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap(),
        )
        .unwrap();
        let bars: Vec<Candle> = (0..6)
            .map(|i: i64| {
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i * HOUR),
                    close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                    open: Price::new(dec!(100)),
                    high: Price::new(dec!(101)),
                    low: Price::new(dec!(99)),
                    close: Price::new(dec!(100)),
                    volume: Qty::new(dec!(1)),
                    quote_volume: Notional::new(dec!(100)),
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::H1, &bars).unwrap();
        let meta = r#"[{"universe":[{"szDecimals":5,"name":"BTC","maxLeverage":40,"marginTableId":56}],
            "marginTables":[[56,{"marginTiers":[{"lowerBound":"0.0","maxLeverage":40},{"lowerBound":"150000000.0","maxLeverage":20}]}]]},
            [{"markPx":"100.0","oraclePx":"100.0"}]]"#;
        let coin = exchange::hyperliquid::public::parse_meta(meta, &Venue::Hyperliquid.id())
            .unwrap()
            .remove(0);
        data.write_perp(
            &id,
            &backtest::PerpData {
                liquidation_fee: Decimal::ZERO,
                brackets: Some(coin.brackets),
            },
        )
        .unwrap();
        data.write_funding(
            &id,
            &[backtest::FundingRate {
                ts: Timestamp::from_millis(3 * HOUR + 5),
                rate: dec!(0.0001),
                mark: None,
            }],
        )
        .unwrap();
        data.write_fee(
            &id,
            &backtest::VenueFee {
                kind: backtest::FeeKind::Rate {
                    maker: exchange::hyperliquid::BASE_MAKER_FEE,
                    taker: exchange::hyperliquid::BASE_TAKER_FEE,
                },
                source: "Hyperliquid base tier".into(),
            },
        )
        .unwrap();
        let params = dir.join("p.toml");
        std::fs::write(
            &params,
            "coin = \"BTC\"\nquote_amount = \"100\"\nfee = \"0.00045\"\nslippage_bps = \"0\"\n",
        )
        .unwrap();
        let Command::Backtest(a) = Cli::parse_from([
            "cli",
            "backtest",
            "--strategy",
            "buy_and_hold",
            "--venue",
            "hyperliquid",
            "--symbol",
            "BTC",
            "--interval",
            "1h",
            "--from",
            "1970-01-01",
            "--to",
            "1970-01-02",
            "--initial-cash",
            "1000",
            "--slippage-bps",
            "0",
            "--history-len",
            "1",
            "--leverage",
            "1",
            "--params",
            &params.display().to_string(),
            "--data-dir",
            &dir.display().to_string(),
        ])
        .command
        else {
            panic!("not backtest");
        };
        let p = Params::from_toml(&std::fs::read_to_string(&params).unwrap()).unwrap();
        let (r, notes) = backtest_report(&a, p).await.unwrap();
        assert_eq!(r.fills, 1, "{notes:?}");
        assert_eq!(r.funding, Notional::new(dec!(-0.01)), "{notes:?}");
        assert!(
            notes
                .iter()
                .any(|n| n.contains("publishes no mark-price history")),
            "{notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("Hyperliquid base tier")),
            "{notes:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Alpaca: its own ids and data host; the key's account picks the
    /// trading host (paper unless told).
    #[test]
    fn alpaca_fetch_names_the_keys_account() {
        assert_eq!(Venue::Alpaca.id().as_str(), "alpaca");
        assert_eq!(data_url(Venue::Alpaca), "https://data.alpaca.markets");
        let parse = |extra: &[&str]| {
            let mut v = vec![
                "cli",
                "fetch-data",
                "--venue",
                "alpaca",
                "--symbol",
                "AAPL",
                "--from",
                "2024-01-01",
            ];
            v.extend(extra);
            let Command::FetchData(a) = Cli::try_parse_from(v).unwrap().command else {
                panic!("not fetch-data");
            };
            a
        };
        assert_eq!(parse(&[]).venue, Venue::Alpaca);
        assert_eq!(
            parse(&[]).alpaca_account.account(),
            exchange::alpaca::Account::Paper
        );
        assert_eq!(
            parse(&["--alpaca-account", "live"])
                .alpaca_account
                .account(),
            exchange::alpaca::Account::Live
        );
    }

    #[test]
    fn perpetual_venue_parses_with_margin_flags() {
        assert_eq!(Venue::BinanceUsdm.id().as_str(), "binance-usdm");
        assert_eq!(data_url(Venue::BinanceUsdm), "https://fapi.binance.com");
        let cli = Cli::try_parse_from([
            "cli",
            "fetch-data",
            "--venue",
            "binance-usdm",
            "--symbol",
            "BTCUSDT",
            "--from",
            "2024-01-01",
            "--brackets-from",
            "testnet",
        ])
        .unwrap();
        let Command::FetchData(a) = cli.command else {
            panic!("not fetch-data");
        };
        assert_eq!(
            (a.venue, a.brackets_from),
            (Venue::BinanceUsdm, BracketsHost::Testnet)
        );
        let cli = Cli::try_parse_from([
            "cli",
            "backtest",
            "--venue",
            "binance-usdm",
            "--strategy",
            "buy_and_hold",
            "--symbol",
            "BTCUSDT",
            "--from",
            "2024-01-01",
            "--to",
            "2024-02-01",
            "--slippage-bps",
            "2",
            "--leverage",
            "3",
            "--margin",
            "cross",
            "--clearance",
            "0.0125",
        ])
        .unwrap();
        let Command::Backtest(b) = cli.command else {
            panic!("not backtest");
        };
        assert_eq!((b.leverage, b.margin), (Some(3), MarginArg::Cross));
        assert_eq!(b.clearance, Some(Decimal::new(125, 4)));
    }

    /// A perpetual backtest without its margin data is refused with a hint,
    /// never run on made-up brackets.
    #[test]
    fn perpetual_backtest_needs_cached_brackets() {
        let dir = std::env::temp_dir().join(format!("tb-perp-cli-{}", std::process::id()));
        let data = DataDir::new(&dir);
        let id: InstrumentId = "binance-usdm:BTCUSDT".parse().unwrap();
        let cli = Cli::try_parse_from([
            "cli",
            "backtest",
            "--venue",
            "binance-usdm",
            "--strategy",
            "buy_and_hold",
            "--symbol",
            "BTCUSDT",
            "--from",
            "2024-01-01",
            "--to",
            "2024-02-01",
            "--slippage-bps",
            "2",
            "--leverage",
            "3",
        ])
        .unwrap();
        let Command::Backtest(a) = cli.command else {
            panic!("not backtest");
        };
        let provider = || {
            BacktestProvider::new(
                vec![],
                vec![],
                PaperConfig {
                    fees: RateFee::new(Decimal::ZERO, Decimal::ZERO, FeeAsset::Quote).unwrap(),
                    slippage: BpsSlippage::zero(),
                    initial_cash: Notional::new(Decimal::ONE),
                },
            )
        };
        let err = perp_setup(
            &provider(),
            &data,
            std::slice::from_ref(&id),
            &a,
            &mut Vec::new(),
        )
        .err()
        .unwrap();
        assert!(
            format!("{err:#}").contains("fetch-data --venue binance-usdm"),
            "{err:#}"
        );
        data.write_perp(
            &id,
            &backtest::PerpData {
                liquidation_fee: Decimal::new(125, 4),
                brackets: None,
            },
        )
        .unwrap();
        let err = perp_setup(
            &provider(),
            &data,
            std::slice::from_ref(&id),
            &a,
            &mut Vec::new(),
        )
        .err()
        .unwrap();
        assert!(format!("{err:#}").contains("no margin brackets"), "{err:#}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A marker refuses the start and names its reason; `--clear-kill-switch`
    /// removes it and starts; no marker, no question.
    #[test]
    fn a_tripped_kill_switch_refuses_the_next_start() {
        let dir = std::env::temp_dir().join(format!("kill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("binance-demo-sma_trend.txt");
        let _ = std::fs::remove_file(&marker);
        assert!(check_kill_marker(&marker, false).is_ok());
        std::fs::write(&marker, "2026-11-18: equity 700 fell\n").unwrap();
        let err = check_kill_marker(&marker, false).unwrap_err().to_string();
        assert!(
            err.contains("equity 700 fell") && err.contains("--clear-kill-switch"),
            "{err}"
        );
        assert!(check_kill_marker(&marker, true).is_ok());
        assert!(!marker.exists());
        let e = tripped(Some("why".into())).unwrap_err();
        assert!(e.downcast_ref::<KillSwitchTripped>().is_some());
        assert!(tripped(None).is_ok());
    }

    /// A hedge is Binance spot plus USDⓈ-M, with its own wallet: another
    /// venue, or no --perp-cash, is refused before any data is read.
    #[tokio::test]
    async fn hedge_flags_are_checked_first() {
        let args = |extra: &[&str]| {
            let mut v = vec![
                "cli",
                "backtest",
                "--strategy",
                "funding_carry",
                "--symbol",
                "BTCUSDT",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "2",
                "--data-dir",
                "/nonexistent",
            ];
            v.extend_from_slice(extra);
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            a
        };
        let err = |a: Box<BacktestArgs>| async move {
            format!(
                "{:#}",
                backtest_report(&a, Params::default()).await.unwrap_err()
            )
        };
        let e = err(args(&[
            "--venue",
            "max",
            "--perp-symbol",
            "BTCUSDT",
            "--perp-cash",
            "500",
        ]))
        .await;
        assert!(e.contains("--venue binance"), "{e}");
        let e = err(args(&["--perp-symbol", "BTCUSDT"])).await;
        assert!(e.contains("--perp-cash"), "{e}");
        let e = err(args(&["--perp-cash", "500"])).await;
        assert!(e.contains("--perp-cash is for --perp-symbol"), "{e}");
    }

    /// `--fee` omitted: each symbol's cached venue fee (eToro SPY $1 per
    /// order, BTC 0.99%), eToro `--cfd` 0.15%, Binance spot 0.1% with
    /// nothing cached; refused for binance-usdm and an unfetched symbol.
    /// `[paper] fee` set: that rate both sides, the venue never asked.
    /// Omitted: the venue's published fee; unreadable: its stated fee.
    /// Checked on what a 1 BTC buy at 100 pays in quote (asset Quote).
    #[tokio::test]
    async fn paper_fee_prefers_config_then_published_then_stated() {
        use bot_core::{Fee, Liquidity, Notional, Price, Qty, Side};
        use exchange::paper::FeeModel;
        use rust_decimal_macros::dec;
        let i = bot_core::Instrument::new(bot_core::InstrumentSpec {
            id: "binance:BTCUSDT".parse().unwrap(),
            class: bot_core::AssetClass::Spot,
            base: bot_core::Asset::new("BTC").unwrap(),
            quote: bot_core::Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.00001)),
            min_qty: Qty::new(dec!(0.00001)),
            min_notional: Notional::new(dec!(5)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap();
        let taker = |f: RateFee| {
            f.fee(
                &i,
                Side::Buy,
                Qty::new(dec!(1)),
                Price::new(dec!(100)),
                Liquidity::Taker,
            )
        };
        let maker = |f: RateFee| {
            f.fee(
                &i,
                Side::Buy,
                Qty::new(dec!(1)),
                Price::new(dec!(100)),
                Liquidity::Maker,
            )
        };
        let paper = |fee| config::PaperSection {
            initial_cash: Notional::new(dec!(1000)),
            fee,
            slippage_bps: dec!(5),
            slippage_extended_bps: None,
            slippage_overnight_bps: None,
            persist: false,
        };
        let stated = (dec!(0.001), dec!(0.002), "stated");
        let ok = || Some(std::future::ready(Ok((dec!(0.0003), dec!(0.0007)))));
        let set = paper_fee(
            &paper(Some(dec!(0.005))),
            FeeAsset::Quote,
            "v",
            ok(),
            stated,
        )
        .await
        .unwrap();
        assert_eq!(taker(set), Fee::Quote(Notional::new(dec!(0.5))));
        assert_eq!(maker(set), Fee::Quote(Notional::new(dec!(0.5))));
        let published = paper_fee(&paper(None), FeeAsset::Quote, "v", ok(), stated)
            .await
            .unwrap();
        assert_eq!(taker(published), Fee::Quote(Notional::new(dec!(0.07))));
        assert_eq!(maker(published), Fee::Quote(Notional::new(dec!(0.03))));
        let down = Some(std::future::ready(Err(exchange::ExchangeError::Decode(
            "x".into(),
        ))));
        let fallback = paper_fee(&paper(None), FeeAsset::Quote, "v", down, stated)
            .await
            .unwrap();
        assert_eq!(taker(fallback), Fee::Quote(Notional::new(dec!(0.2))));
        assert_eq!(maker(fallback), Fee::Quote(Notional::new(dec!(0.1))));
    }

    /// A Bybit paper run's fee per pair: a local server plays Bybit with a
    /// crypto pair and an xStocks pair. Without `[paper] fee` each pays its
    /// published VIP 0 rate in the received asset: selling 10 at 200
    /// (2,000) costs 2 USDT on BTCUSDT (0.1%), 4 on AAPLXUSDT (0.2%);
    /// buying 10 BTC costs 0.01 BTC. With `[paper] fee` 0.005 every pair
    /// pays it: 10 on the same sale.
    #[tokio::test]
    async fn bybit_paper_fees_follow_each_pairs_table() {
        use bot_core::{Fee, Liquidity, Price, Qty, Side};
        use exchange::paper::FeeModel;
        use rust_decimal_macros::dec;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = s.read(&mut buf).await.unwrap();
            let row = |sym: &str, base: &str, kind: &str| {
                format!(
                    r#"{{"symbol":"{sym}","baseCoin":"{base}","quoteCoin":"USDT","status":"Trading","lotSizeFilter":{{"basePrecision":"0.000001","minOrderAmt":"5"}},"priceFilter":{{"tickSize":"0.01"}},"symbolType":"{kind}"}}"#
                )
            };
            let body = format!(
                r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"spot","list":[{},{}]}},"time":1798102517076}}"#,
                row("BTCUSDT", "BTC", ""),
                row("AAPLXUSDT", "AAPLX", "xstocks")
            );
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(reply.as_bytes()).await.unwrap();
        });
        let client = exchange::bybit::BybitPublicClient::new(format!("http://{addr}"));
        let ids: Vec<InstrumentId> = vec![
            "bybit:BTCUSDT".parse().unwrap(),
            "bybit:AAPLXUSDT".parse().unwrap(),
        ];
        let paper = |fee| config::PaperSection {
            initial_cash: Notional::new(dec!(1000)),
            fee,
            slippage_bps: dec!(5),
            slippage_extended_bps: None,
            slippage_overnight_bps: None,
            persist: false,
        };
        let insts: Vec<bot_core::Instrument> = {
            let mut v = Vec::new();
            for id in &ids {
                v.push(client.instrument(id.symbol()).await.unwrap());
            }
            v
        };
        server.await.unwrap();
        let table = bybit_paper_fees(&paper(None), &client, &ids).await.unwrap();
        let fee = |t: &FeeTable, i: usize, side| {
            t.fee(
                &insts[i],
                side,
                Qty::new(dec!(10)),
                Price::new(dec!(200)),
                Liquidity::Taker,
            )
        };
        assert_eq!(
            fee(&table, 0, Side::Sell),
            Fee::Quote(Notional::new(dec!(2)))
        );
        assert_eq!(
            fee(&table, 1, Side::Sell),
            Fee::Quote(Notional::new(dec!(4)))
        );
        assert_eq!(fee(&table, 0, Side::Buy), Fee::Base(Qty::new(dec!(0.01))));
        let set = bybit_paper_fees(&paper(Some(dec!(0.005))), &client, &ids)
            .await
            .unwrap();
        for i in 0..2 {
            assert_eq!(
                fee(&set, i, Side::Sell),
                Fee::Quote(Notional::new(dec!(10)))
            );
        }
    }

    #[test]
    fn venue_fees_charge_what_each_venue_states() {
        use backtest::{FeeKind, VenueFee};
        use bot_core::{Fee, Liquidity, Price, Qty, Side};
        use exchange::paper::FeeModel;
        use rust_decimal_macros::dec;
        let root = std::env::temp_dir().join(format!("cli-fees-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = DataDir::new(root.clone());
        let id = |s: &str| -> InstrumentId { s.parse().unwrap() };
        dir.write_fee(
            &id("etoro:SPY"),
            &VenueFee {
                kind: FeeKind::PerOrder { amount: dec!(1) },
                source: "eToro".into(),
            },
        )
        .unwrap();
        dir.write_fee(
            &id("etoro:BTC"),
            &VenueFee {
                kind: FeeKind::Rate {
                    maker: dec!(0.0099),
                    taker: dec!(0.0099),
                },
                source: "eToro".into(),
            },
        )
        .unwrap();
        let args = |venue: &str, extra: &[&str]| {
            let mut v = vec![
                "cli",
                "backtest",
                "--strategy",
                "buy_and_hold",
                "--venue",
                venue,
                "--symbol",
                "X",
                "--interval",
                "1d",
                "--from",
                "2024-01-01",
                "--to",
                "2024-02-01",
                "--slippage-bps",
                "0",
            ];
            v.extend_from_slice(extra);
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            a
        };
        let inst = |s: &str| {
            bot_core::Instrument::new(bot_core::InstrumentSpec {
                id: id(s),
                class: bot_core::AssetClass::Spot,
                base: bot_core::Asset::new("B").unwrap(),
                quote: bot_core::Asset::new("USD").unwrap(),
                tick_size: Price::new(dec!(0.01)),
                lot_size: Qty::new(dec!(0.000001)),
                min_qty: Qty::new(dec!(0.000001)),
                min_notional: Notional::new(dec!(1)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap()
        };
        // A $2,000 buy: 10 units at 200.
        let charged = |t: &FeeTable, s: &str| {
            t.fee(
                &inst(s),
                Side::Buy,
                Qty::new(dec!(10)),
                Price::new(dec!(200)),
                Liquidity::Taker,
            )
        };
        let mut notes = Vec::new();
        let etoro = [id("etoro:SPY"), id("etoro:BTC")];
        let t = venue_fees(
            &dir,
            &args("etoro", &[]),
            &etoro,
            FeeAsset::Quote,
            &mut notes,
        )
        .unwrap();
        assert_eq!(charged(&t, "etoro:SPY"), Fee::Quote(Notional::new(dec!(1))));
        // 0.99% of 2,000 = 19.8.
        assert_eq!(
            charged(&t, "etoro:BTC"),
            Fee::Quote(Notional::new(dec!(19.8)))
        );
        assert_eq!(notes[0], "note: fee etoro:SPY: 1 per order (eToro)");
        // CFDs: 0.15% of 2,000 = 3, cache or not.
        let t = venue_fees(
            &dir,
            &args("etoro", &["--cfd"]),
            &etoro,
            FeeAsset::Quote,
            &mut notes,
        )
        .unwrap();
        assert_eq!(charged(&t, "etoro:SPY"), Fee::Quote(Notional::new(dec!(3))));
        // Binance spot, nothing cached: 0.1% of the 10 units bought = 0.01.
        let t = venue_fees(
            &dir,
            &args("binance", &[]),
            &[id("binance:BTCUSDT")],
            FeeAsset::Received,
            &mut notes,
        )
        .unwrap();
        assert_eq!(
            charged(&t, "binance:BTCUSDT"),
            Fee::Base(Qty::new(dec!(0.01)))
        );
        let e = venue_fees(
            &dir,
            &args("binance-usdm", &[]),
            &[id("binance-usdm:BTCUSDT")],
            FeeAsset::Quote,
            &mut notes,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("needs --fee"), "{e}");
        // Binance.US: maker 0, taker 0.02% of the 2,000 sold = 0.4.
        let t = venue_fees(
            &dir,
            &args("binance-us", &[]),
            &[id("binance-us:BTCUSD")],
            FeeAsset::Received,
            &mut notes,
        )
        .unwrap();
        let sell = |l| {
            t.fee(
                &inst("binance-us:BTCUSD"),
                Side::Sell,
                Qty::new(dec!(10)),
                Price::new(dec!(200)),
                l,
            )
        };
        assert_eq!(sell(Liquidity::Taker), Fee::Quote(Notional::new(dec!(0.4))));
        assert_eq!(sell(Liquidity::Maker), Fee::Quote(Notional::ZERO));
        // OKX, nothing cached: Regular user. Selling 10 at 200 (2,000):
        // taker 0.1% = 2, maker 0.08% = 1.6, in the received quote; buying
        // 10: taker 0.1% of the units = 0.01 in base.
        let t = venue_fees(
            &dir,
            &args("okx", &[]),
            &[id("okx:BTCUSDT")],
            FeeAsset::Received,
            &mut notes,
        )
        .unwrap();
        let okx = |side, l| {
            t.fee(
                &inst("okx:BTCUSDT"),
                side,
                Qty::new(dec!(10)),
                Price::new(dec!(200)),
                l,
            )
        };
        assert_eq!(
            okx(Side::Sell, Liquidity::Taker),
            Fee::Quote(Notional::new(dec!(2)))
        );
        assert_eq!(
            okx(Side::Sell, Liquidity::Maker),
            Fee::Quote(Notional::new(dec!(1.6)))
        );
        assert_eq!(
            okx(Side::Buy, Liquidity::Taker),
            Fee::Base(Qty::new(dec!(0.01)))
        );
        assert!(notes.last().unwrap().contains("OKX Regular user"));
        // Alpaca, nothing cached: no commission either side, in USD; the
        // note says the regulatory fees on sells aren't charged.
        let t = venue_fees(
            &dir,
            &args("alpaca", &[]),
            &[id("alpaca:AAPL")],
            FeeAsset::Quote,
            &mut notes,
        )
        .unwrap();
        for (side, l) in [
            (Side::Buy, Liquidity::Taker),
            (Side::Sell, Liquidity::Maker),
        ] {
            assert_eq!(
                t.fee(
                    &inst("alpaca:AAPL"),
                    side,
                    Qty::new(dec!(10)),
                    Price::new(dec!(200)),
                    l
                ),
                Fee::Quote(Notional::ZERO)
            );
        }
        assert!(notes.last().unwrap().contains("not modelled"));
        let e = venue_fees(
            &dir,
            &args("max", &[]),
            &[id("max:BTCUSDT")],
            FeeAsset::Received,
            &mut notes,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("run fetch-data"), "{e}");
        // Bybit: its rate comes only from what fetch-data cached (the
        // pair's class decides it), never a guess.
        let e = venue_fees(
            &dir,
            &args("bybit", &[]),
            &[id("bybit:BTCUSDT")],
            FeeAsset::Received,
            &mut notes,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("run fetch-data"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
