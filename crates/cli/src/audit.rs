//! `trade-bot audit`: checks a config's books, read-only.
//!
//! Opens the run's database read-only (never migrated, never stamped),
//! replays every stored trade and funding payment and compares the result
//! with the stored holdings (`exchange::audit::check_books`), then, unless
//! `--books-only`, reads the account with the config's keys and compares
//! (`exchange::binance::audit`, `exchange::etoro::audit`). Nothing is sent
//! but GETs; safe while the bot runs (orders in flight then show as notes
//! or as differences that the next audit no longer finds).
//!
//! Instruments are fetched from the venue (asset-class math lives in
//! `Instrument`), so even `--books-only` needs the network; eToro also
//! needs its keys for that. A persisted local paper run's books (`[paper]
//! persist`, stamped `paper`) are the exception: replayed with the
//! instruments the run saved, offline, plus the saved paper account
//! against the holdings and its money against its positions; there is no
//! venue account to read.

use crate::config::{self, Config};
use crate::preflight::{self, Route};
use anyhow::Context;
use bot_core::{Instrument, InstrumentId};
use clap::Args;
use exchange::ExchangeError;
use exchange::audit::{Finding, Level, check_books, instruments_in};
use exchange::binance::{
    Credentials, DEMO_REST_URL, LIVE_REST_URL, Network, PublicClient, ReqwestTransport,
    SignedClient, SystemClock, TESTNET_REST_URL, usdm,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use storage::{AuditLog, HoldingRepository, SqlStore};

#[derive(Args)]
pub struct AuditArgs {
    /// Config file (default `BOT_CONFIG`, else config/config.toml): its
    /// venue, network, `name` and `db.url` pick the books.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Audit this database instead of the config's (`sqlite://data/x.db`).
    #[arg(long)]
    db: Option<String>,
    /// Only replay the books; don't read the account.
    #[arg(long)]
    books_only: bool,
    /// Apply the database's pending migrations first (schema only, as
    /// `run` would at its next start). Without it an old database is
    /// refused: the audit itself never writes.
    #[arg(long)]
    migrate: bool,
    /// Read the keys from this file (`KEY=value` lines, chmod 600; the one
    /// `service install --env-file` gets) instead of the shell's
    /// environment.
    #[arg(long)]
    env_file: Option<PathBuf>,
}

/// Where keys come from: the shell's environment, or an env file's
/// variables (never put into the process environment).
struct Keys(Option<HashMap<String, String>>);

impl Keys {
    fn load(env_file: Option<&std::path::Path>) -> anyhow::Result<Self> {
        let Some(path) = env_file else {
            return Ok(Self(None));
        };
        crate::service::check_env_file(path)?;
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let vars = crate::configure::read_env_file(&text)
            .with_context(|| format!("env file {}", path.display()))?;
        Ok(Self(Some(vars)))
    }

    /// `name`'s value; missing or blank is an error naming it (never a value).
    fn need(&self, name: &str) -> anyhow::Result<String> {
        let v = match &self.0 {
            Some(vars) => vars.get(name).cloned(),
            None => std::env::var(name).ok(),
        };
        v.filter(|v| !v.trim().is_empty())
            .with_context(|| format!("{name} is not set"))
    }

    /// The two variables `exchange` names (its venue's defaults unless
    /// `key_env` / `secret_env`).
    fn pair(&self, exchange: &config::ExchangeSection) -> anyhow::Result<(String, String)> {
        let (k, s) = exchange.key_vars().context("this venue takes no key")?;
        Ok((self.need(&k)?, self.need(&s)?))
    }

    fn binance(&self, exchange: &config::ExchangeSection) -> anyhow::Result<Credentials> {
        let (k, s) = self.pair(exchange)?;
        Ok(Credentials::new(k, s))
    }

    /// OKX's key, secret and passphrase (`passphrase_env`, default
    /// `OKX_API_PASSPHRASE`).
    fn okx(
        &self,
        exchange: &config::ExchangeSection,
    ) -> anyhow::Result<exchange::okx::signed::OkxCredentials> {
        let (k, s) = self.pair(exchange)?;
        let p = exchange
            .passphrase_var()
            .context("only OKX takes a passphrase")?;
        Ok(exchange::okx::signed::OkxCredentials::new(
            k,
            s,
            self.need(&p)?,
        ))
    }

    fn etoro(
        &self,
        exchange: &config::ExchangeSection,
    ) -> anyhow::Result<exchange::etoro::EtoroKeys> {
        let (k, s) = self.pair(exchange)?;
        Ok(exchange::etoro::EtoroKeys::new(k, s))
    }
}

/// Runs the audit and prints every finding. Errors (non-zero exit) when
/// any finding is an error.
pub async fn run(a: AuditArgs) -> anyhow::Result<()> {
    let cfg = Config::load(a.config.as_deref())?;
    let keys = Keys::load(a.env_file.as_deref())?;
    let route = preflight::books_route(&cfg)?;
    let want = books_network(route);
    let url = match a.db {
        Some(u) => u,
        None => preflight::books_url(&cfg, route).context("no books on disk")?,
    };
    if a.migrate {
        SqlStore::open(&url)
            .await
            .with_context(|| format!("migrating {url}"))?;
    }
    let url = read_only(&url);
    println!("auditing {url} ({})", route.describe());
    let store = SqlStore::connect(&url)
        .await
        .with_context(|| format!("opening {url}"))?;
    let pending = store.pending_migrations().await?;
    anyhow::ensure!(
        pending.is_empty(),
        "the database is from an older version ({} migration(s) pending: {}); \
         rerun with --migrate (schema only; `run` would apply them too)",
        pending.len(),
        pending.join(", ")
    );
    let stamped = store.network().await?;
    if let Some(n) = &stamped {
        anyhow::ensure!(
            n == want,
            "the database belongs to network {n}, the config to {want}: wrong db or config"
        );
    }
    let trades = store.all_trades().await?;
    let funding = store.all_funding().await?;
    let splits = store.all_splits().await?;
    let holdings = store.list_holdings().await?;
    let orders = store.all_orders().await?;
    println!(
        "{} trade(s), {} funding payment(s), {} split(s), {} holding(s), {} journaled order(s)",
        trades.len(),
        funding.len(),
        splits.len(),
        holdings.len(),
        orders.len()
    );

    let mut ids = instruments_in(&trades, &funding, &holdings);
    for id in &cfg.whitelist {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let timeout = Duration::from_secs(cfg.exchange.http_timeout_secs);
    let mut findings = Vec::new();
    match route {
        Route::Spot(_) | Route::BinanceUsOrders => {
            let network = match route {
                Route::Spot(n) => n,
                _ => Network::Live,
            };
            let us = route == Route::BinanceUsOrders;
            let rest = cfg.exchange.rest_url.clone().unwrap_or_else(|| {
                if us {
                    exchange::binance::US_REST_URL.to_owned()
                } else {
                    spot_rest(network).to_owned()
                }
            });
            let public = if us {
                PublicClient::binance_us(rest.clone())
            } else {
                PublicClient::with_timeout(rest.clone(), timeout)
            };
            let resolved = resolve(&ids, &mut findings, |id| public.instrument(id.symbol())).await;
            findings.extend(check_books(
                &trades,
                &funding,
                &splits,
                &holdings,
                &orders,
                &by_id(&resolved),
            ));
            if !a.books_only {
                let mut client = SignedClient::new(
                    rest,
                    Box::new(ReqwestTransport::new(timeout)?),
                    keys.binance(&cfg.exchange)?,
                    Box::new(SystemClock),
                );
                client.sync_time().await?;
                findings.extend(
                    exchange::binance::audit::spot(&client, &resolved, &trades, &holdings, &orders)
                        .await?,
                );
            }
        }
        Route::UsdmOrders(n) => {
            let host = match n {
                Network::Live => usdm::LIVE_URL,
                Network::Demo => usdm::DEMO_URL,
                Network::Testnet => usdm::TESTNET_URL,
            };
            let public = PublicClient::usdm(host);
            let resolved = resolve(&ids, &mut findings, |id| public.instrument(id.symbol())).await;
            findings.extend(check_books(
                &trades,
                &funding,
                &splits,
                &holdings,
                &orders,
                &by_id(&resolved),
            ));
            if !a.books_only {
                let mut client = SignedClient::new(
                    host,
                    Box::new(ReqwestTransport::new(timeout)?),
                    keys.binance(&cfg.exchange)?,
                    Box::new(SystemClock),
                );
                client.sync_time_at("/fapi/v1/time").await?;
                findings.extend(
                    exchange::binance::audit::usdm(
                        &client,
                        &resolved,
                        &trades,
                        &holdings,
                        &orders,
                        &funding,
                        crate::now(),
                    )
                    .await?,
                );
            }
        }
        Route::Etoro(n) | Route::EtoroCfd(n) => {
            use exchange::etoro::{Account, EtoroClient, REST_URL};
            // A CFD run's books hold signed (short) positions.
            let cfd = matches!(route, Route::EtoroCfd(_));
            let account = if n == Network::Live {
                Account::Real
            } else {
                Account::Demo
            };
            let client = EtoroClient::new(REST_URL, keys.etoro(&cfg.exchange)?, account, timeout);
            let mut resolved = Vec::new();
            for id in &ids {
                match client.instrument(id.symbol()).await {
                    Ok(e) if cfd => resolved.push((
                        exchange::etoro::cfd_paper::as_cfd(&e.instrument)?,
                        e.etoro_id,
                    )),
                    Ok(e) => resolved.push((e.instrument, e.etoro_id)),
                    Err(e) => findings.push(unresolved(id, &e)),
                }
            }
            let plain: Vec<Instrument> = resolved.iter().map(|(i, _)| i.clone()).collect();
            findings.extend(check_books(
                &trades,
                &funding,
                &splits,
                &holdings,
                &orders,
                &by_id(&plain),
            ));
            if !a.books_only {
                findings.extend(
                    exchange::etoro::audit::positions(
                        &client,
                        &resolved,
                        &trades,
                        &holdings,
                        &splits,
                        &crate::etoro_splits(&cfg)?,
                    )
                    .await?,
                );
            }
        }
        Route::OkxOrders(n) => {
            use exchange::okx::signed::{Env, OkxSignedClient, ReqwestOkx};
            let env = if n == Network::Live {
                Env::Live
            } else {
                Env::Demo
            };
            let public =
                exchange::okx::OkxPublicClient::with_timeout(exchange::okx::REST_URL, timeout);
            let public = if env == Env::Demo {
                public.demo()
            } else {
                public
            };
            let resolved = resolve(&ids, &mut findings, |id| public.instrument(id.symbol())).await;
            findings.extend(check_books(
                &trades,
                &funding,
                &splits,
                &holdings,
                &orders,
                &by_id(&resolved),
            ));
            if !a.books_only {
                let mut client = OkxSignedClient::new(
                    exchange::okx::REST_URL,
                    Box::new(ReqwestOkx::new(timeout)?),
                    keys.okx(&cfg.exchange)?,
                    Box::new(SystemClock),
                    env,
                );
                client.sync_time().await?;
                findings.extend(
                    exchange::okx::audit::spot(
                        &client,
                        &resolved,
                        &trades,
                        &holdings,
                        &orders,
                        crate::now(),
                    )
                    .await?,
                );
            }
        }
        Route::UsdmPaper
        | Route::MaxPaper
        | Route::BinanceUsPaper
        | Route::OkxPaper
        | Route::AlpacaPaper
        | Route::BybitPaper
        | Route::HyperliquidPaper
        | Route::EtoroCfdPaper(_) => {
            findings.extend(paper(&store, &trades, &funding, &splits, &holdings, &orders).await?);
        }
    }

    findings.sort_by(|a, b| {
        let key = |f: &Finding| f.instrument.as_ref().map(ToString::to_string);
        key(a).cmp(&key(b))
    });
    for f in &findings {
        println!("{f}");
    }
    let errors = findings.iter().filter(|f| f.level == Level::Error).count();
    let notes = findings.iter().filter(|f| f.level == Level::Note).count();
    if route.is_local_paper() {
        println!("(paper books: no venue account to read)");
    } else if a.books_only {
        println!("(books only: the account was not read)");
    }
    anyhow::ensure!(
        errors == 0,
        "audit found {errors} error(s), {notes} note(s)"
    );
    println!("audit: no errors, {notes} note(s)");
    Ok(())
}

/// A persisted paper run's books (`[paper] persist`): the trade log,
/// credits and splits replayed with the instruments the run saved (no
/// venue asked, no key needed), the saved account's positions against
/// the holdings, and its money against its positions
/// ([`exchange::paper::PaperAccount::check_money`]).
async fn paper(
    store: &SqlStore,
    trades: &[storage::LoggedTrade],
    funding: &[storage::FundingEntry],
    splits: &[bot_core::Split],
    holdings: &[bot_core::Position],
    orders: &[storage::JournalOrder],
) -> anyhow::Result<Vec<Finding>> {
    use exchange::paper_books::{SavedAccount, check_positions};
    use storage::PaperAccountRepository;
    let Some(text) = store.load_paper_account().await? else {
        let level = if trades.is_empty() && holdings.is_empty() {
            Finding::note(
                None,
                "no paper account saved yet: the run never settled an event",
            )
        } else {
            Finding::error(None, "trades but no paper account: not a paper run's books")
        };
        return Ok(vec![level]);
    };
    let saved = SavedAccount::decode(&text)?;
    let mut out = check_books(
        trades,
        funding,
        splits,
        holdings,
        orders,
        &saved.instruments_by_id(),
    );
    out.push(match check_positions(&saved.account, holdings) {
        Ok(()) => Finding::ok(None, "saved paper account: positions = holdings"),
        Err(e) => Finding::error(None, e),
    });
    out.push(match saved.account.check_money() {
        Ok(()) => Finding::ok(None, "saved paper account: cash adds up with the positions"),
        Err(e) => Finding::error(None, e),
    });
    Ok(out)
}

fn spot_rest(n: Network) -> &'static str {
    match n {
        Network::Live => LIVE_REST_URL,
        Network::Demo => DEMO_REST_URL,
        Network::Testnet => TESTNET_REST_URL,
    }
}

/// Resolves each id on its own: one that fails (delisted since, a typo in
/// an old whitelist) leaves a finding, not a failed audit.
async fn resolve<'a, F, Fut>(
    ids: &'a [InstrumentId],
    findings: &mut Vec<Finding>,
    fetch: F,
) -> Vec<Instrument>
where
    F: Fn(&'a InstrumentId) -> Fut,
    Fut: std::future::Future<Output = Result<Instrument, ExchangeError>>,
{
    let mut out = Vec::new();
    for id in ids {
        match fetch(id).await {
            Ok(i) => out.push(i),
            Err(e) => findings.push(unresolved(id, &e)),
        }
    }
    out
}

fn unresolved(id: &InstrumentId, e: &ExchangeError) -> Finding {
    Finding::note(Some(id), format!("instrument data not fetched: {e}"))
}

fn by_id(instruments: &[Instrument]) -> HashMap<InstrumentId, Instrument> {
    instruments
        .iter()
        .map(|i| (i.id.clone(), i.clone()))
        .collect()
}

/// The network `route`'s books are stamped with; a persisted paper run's
/// are stamped `paper` and read no venue account.
pub(crate) fn books_network(route: Route) -> &'static str {
    match route {
        Route::Spot(n)
        | Route::UsdmOrders(n)
        | Route::Etoro(n)
        | Route::EtoroCfd(n)
        | Route::OkxOrders(n) => config::network_name(n),
        Route::BinanceUsOrders => config::network_name(Network::Live),
        Route::UsdmPaper
        | Route::MaxPaper
        | Route::BinanceUsPaper
        | Route::OkxPaper
        | Route::AlpacaPaper
        | Route::BybitPaper
        | Route::HyperliquidPaper
        | Route::EtoroCfdPaper(_) => preflight::PAPER_NETWORK,
    }
}

/// `url` opened read-only: SQLite `mode=ro` in place of `rwc` (a missing
/// file is then an error, not a new empty database). Other backends as is.
pub(crate) fn read_only(url: &str) -> String {
    if !url.starts_with("sqlite:") {
        return url.to_owned();
    }
    if url.contains("mode=") {
        url.replace("mode=rwc", "mode=ro")
            .replace("mode=rw", "mode=ro")
    } else if url.contains('?') {
        format!("{url}&mode=ro")
    } else {
        format!("{url}?mode=ro")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keys from an env file win over the shell's; a blank one is missing.
    #[test]
    fn keys_from_an_env_file() {
        let keys = Keys(Some(HashMap::from([
            ("BINANCE_API_KEY".to_owned(), "k".to_owned()),
            ("BINANCE_API_SECRET".to_owned(), " ".to_owned()),
        ])));
        assert_eq!(keys.need("BINANCE_API_KEY").unwrap(), "k");
        let section = |t: &str| toml::from_str::<config::ExchangeSection>(t).unwrap();
        let binance = section("");
        let err = keys.binance(&binance).unwrap_err().to_string();
        assert_eq!(err, "BINANCE_API_SECRET is not set");
        assert!(keys.etoro(&section("venue = \"etoro\"")).is_err());
        // A config naming its own variables reads those.
        let sub = Keys(Some(HashMap::from([
            ("SUB1_KEY".to_owned(), "k1".to_owned()),
            ("SUB1_SECRET".to_owned(), "s1".to_owned()),
        ])));
        let named = section("key_env = \"SUB1_KEY\"\nsecret_env = \"SUB1_SECRET\"");
        assert_eq!(
            sub.pair(&named).unwrap(),
            ("k1".to_owned(), "s1".to_owned())
        );
        assert!(sub.binance(&binance).is_err());
    }

    async fn paper_errors(store: &SqlStore) -> usize {
        paper(
            store,
            &store.all_trades().await.unwrap(),
            &store.all_funding().await.unwrap(),
            &store.all_splits().await.unwrap(),
            &store.list_holdings().await.unwrap(),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .filter(|f| f.level == Level::Error)
        .count()
    }

    /// Paper books: bought 1 @ 100 with a 0.1 quote fee from 1,000 →
    /// holding basis 100.1, saved cash 899.9 (= 1,000 − 100.1): the replay,
    /// the positions and the money all check out. A saved cash of 900
    /// doesn't add up: one error.
    #[tokio::test]
    async fn paper_books_are_audited_offline() {
        use bot_core::{
            Asset, AssetClass, Fee, Fill, FillSpec, InstrumentSpec, Liquidity, Notional, OrderId,
            Position, Price, Qty, Side, Timestamp,
        };
        use exchange::paper::{PaperAccount, SpotAccount, SpotCash};
        use exchange::paper_books::{SAVED_VERSION, SavedAccount};
        use rust_decimal_macros::dec;
        use storage::{PaperAccountRepository, PaperStep};
        let btc = Instrument::new(InstrumentSpec {
            id: "max:BTCUSDT".parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new("BTC").unwrap(),
            quote: Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.0001)),
            min_qty: Qty::new(dec!(0.0001)),
            min_notional: Notional::ZERO,
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap();
        let held = Position::from_parts(
            btc.id.clone(),
            Qty::new(dec!(1)),
            Notional::new(dec!(100.1)),
            Notional::ZERO,
        )
        .unwrap();
        let saved = |balance| SavedAccount {
            version: SAVED_VERSION,
            account: PaperAccount::Spot(SpotAccount {
                cash: Some(SpotCash {
                    asset: Asset::new("USDT").unwrap(),
                    initial: Notional::new(dec!(1000)),
                    transferred: Notional::ZERO,
                    balance: Notional::new(balance),
                }),
                positions: vec![held.clone()],
                last_close: Default::default(),
            }),
            instruments: vec![btc.clone()],
        };
        let fill = Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btc.id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            price: Price::new(dec!(100)),
            fee: Fee::Quote(Notional::new(dec!(0.1))),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1),
        })
        .unwrap();
        let store = SqlStore::in_memory().await.unwrap();
        let step = |fills: Vec<(Fill, Instrument)>, s: SavedAccount| PaperStep {
            fills,
            credits: vec![],
            split: None,
            expect: vec![held.clone()],
            account: serde_json::to_string(&s).unwrap(),
            at: Timestamp::from_millis(1),
        };
        store
            .record_paper_step(&step(vec![(fill, btc.clone())], saved(dec!(899.9))))
            .await
            .unwrap();
        assert_eq!(paper_errors(&store).await, 0);
        store
            .record_paper_step(&step(vec![], saved(dec!(900))))
            .await
            .unwrap();
        assert_eq!(paper_errors(&store).await, 1);
    }

    #[test]
    fn sqlite_urls_open_read_only() {
        assert_eq!(
            read_only("sqlite://data/demo.db?mode=rwc"),
            "sqlite://data/demo.db?mode=ro"
        );
        assert_eq!(read_only("sqlite://bot.db"), "sqlite://bot.db?mode=ro");
        assert_eq!(
            read_only("sqlite://bot.db?x=1"),
            "sqlite://bot.db?x=1&mode=ro"
        );
        assert_eq!(
            read_only("sqlite://bot.db?mode=ro"),
            "sqlite://bot.db?mode=ro"
        );
        assert_eq!(read_only("mysql://u@h/db"), "mysql://u@h/db");
    }

    /// The whole command against a fake Binance spot demo on loopback:
    /// books hold 0.5 BTC from trade 7 of order 11; Binance lists that
    /// trade and an account with 0.5 BTC → no errors. The holding edited
    /// to 0.6 → the replay and the balance both disagree → error exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn audits_a_spot_database_end_to_end() {
        use axum::Router;
        use axum::routing::get;
        use bot_core::{
            Fee, Fill, FillSpec, Liquidity, Notional, OrderId, Position, Price, Qty, Side,
            Timestamp,
        };
        use rust_decimal_macros::dec;
        use std::os::unix::fs::PermissionsExt;
        use storage::{Ledger, OrderJournal};

        const INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING",
          "baseAsset":"BTC","quoteAsset":"USDT","filters":[
            {"filterType":"PRICE_FILTER","minPrice":"0.01","maxPrice":"1000000","tickSize":"0.01"},
            {"filterType":"LOT_SIZE","minQty":"0.00001","maxQty":"9000","stepSize":"0.00001"},
            {"filterType":"NOTIONAL","minNotional":"5","applyMinToMarket":true}]}]}"#;
        let json = |body: String| ([("content-type", "application/json")], body);
        let app = Router::new()
            .route("/api/v3/exchangeInfo", get(move || async move { json(INFO.into()) }))
            .route(
                "/api/v3/time",
                get(move || async move { json(format!(r#"{{"serverTime":{}}}"#, crate::now().as_millis())) }),
            )
            .route(
                "/api/v3/account",
                get(move || async move {
                    json(r#"{"balances":[{"asset":"BTC","free":"0.5","locked":"0"}]}"#.into())
                }),
            )
            .route(
                "/api/v3/myTrades",
                get(move || async move {
                    json(r#"[{"id":7,"orderId":11,"price":"100","qty":"0.5","commission":"0","commissionAsset":"USDT","time":1,"isBuyer":true,"isMaker":false}]"#.into())
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let dir = std::env::temp_dir().join(format!("trade-bot-audit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_url = format!("sqlite://{}/books.db?mode=rwc", dir.display());
        let store = SqlStore::open(&db_url).await.unwrap();
        store.bind_network("demo").await.unwrap();
        let btc = PublicClient::with_timeout(format!("http://{addr}"), Duration::from_secs(5))
            .instrument(&"BTCUSDT".parse().unwrap())
            .await
            .unwrap();
        store
            .insert_pending("tb1-o-1", &btc.id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        store.mark_open("tb1-o-1", 11).await.unwrap();
        store
            .record_venue_fill(
                &Fill::new(FillSpec {
                    order_id: OrderId::new("o-1").unwrap(),
                    instrument: btc.id.clone(),
                    side: Side::Buy,
                    qty: Qty::new(dec!(0.5)),
                    price: Price::new(dec!(100)),
                    fee: Fee::Quote(Notional::ZERO),
                    liquidity: Liquidity::Taker,
                    ts: Timestamp::from_millis(1),
                })
                .unwrap(),
                &btc,
                "7",
                "tb1-o-1",
            )
            .await
            .unwrap();
        store.mark_closed("tb1-o-1").await.unwrap();

        let config = dir.join("audit.toml");
        std::fs::write(
            &config,
            format!(
                r#"whitelist = ["binance:BTCUSDT"]
[exchange]
network = "demo"
rest_url = "http://{addr}"
[strategy]
name = "buy_and_hold"
params = {{ coin = "binance:BTCUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }}
[db]
url = "{db_url}"
"#
            ),
        )
        .unwrap();
        let env_file = dir.join("keys.env");
        std::fs::write(&env_file, "BINANCE_API_KEY=k\nBINANCE_API_SECRET=s\n").unwrap();
        std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let args = || AuditArgs {
            config: Some(config.clone()),
            db: None,
            books_only: false,
            migrate: false,
            env_file: Some(env_file.clone()),
        };

        run(args()).await.unwrap();

        use storage::HoldingRepository;
        store
            .upsert_holding(
                &Position::from_parts(
                    btc.id.clone(),
                    Qty::new(dec!(0.6)),
                    Notional::new(dec!(50)),
                    Notional::ZERO,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let err = run(args()).await.unwrap_err().to_string();
        assert_eq!(err, "audit found 2 error(s), 0 note(s)");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
