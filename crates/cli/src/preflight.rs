//! What a `run` decides from its config and flags before it connects to
//! anything: which kind of run it is (venue, network, local or venue
//! fills), where its books live, and where its kill-switch marker is.
//!
//! One function for both `run` and `config check`, so a check can't pass
//! a config that `run` would refuse for a reason decided here.

use crate::config::{self, Config, PerpFills, Venue};
use crate::gate;
use anyhow::Context;
use exchange::binance::Network;
use std::path::PathBuf;
use std::time::Duration;

/// The kind of run a config and its flags select. Every variant with a
/// network has passed the live gate (invariant 7) for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Binance spot orders on the network.
    Spot(Network),
    /// Binance USDⓈ-M orders on the network's futures host
    /// (`perp.fills = "venue"`).
    UsdmOrders(Network),
    /// Binance USDⓈ-M prices, local paper fills and margin
    /// (`perp.fills = "local"`).
    UsdmPaper,
    /// eToro: the demo account on a fake-money network, the real one on
    /// live.
    Etoro(Network),
    /// MAX prices, local paper fills (MAX has no testnet).
    MaxPaper,
    /// Binance.US prices, local paper fills (Binance.US has no testnet).
    BinanceUsPaper,
    /// OKX prices, local paper fills (`[paper]` set).
    OkxPaper,
    /// Orders on OKX spot: demo trading on a fake-money network, real
    /// money on live (`[paper]` unset).
    OkxOrders(Network),
    /// Alpaca's IEX bars, local paper fills (no orders on Alpaca yet).
    AlpacaPaper,
    /// Bybit prices, local paper fills (no orders on Bybit).
    BybitPaper,
    /// Hyperliquid perp prices and funding, local paper fills and margin
    /// (no orders on Hyperliquid).
    HyperliquidPaper,
    /// Orders on Binance.US: real money only (no testnet), through all
    /// three locks; never run by this project (no account).
    BinanceUsOrders,
    /// eToro prices (the network's account), local CFD paper fills
    /// (`[etoro] cfd`).
    EtoroCfdPaper(Network),
    /// eToro orders with CFD shorts (`[etoro] cfd`, `cfd_fills =
    /// "venue"`): the demo account on a fake-money network, the real one
    /// on live; books apart from real-only runs.
    EtoroCfd(Network),
}

impl Route {
    /// Where this run keeps its books: `db.url` if set, else its default
    /// SQLite file under `data/`, one per network and venue family, with
    /// the bot's `name` in it when set (several bots on one machine).
    /// `None` for the local paper runs, whose books are in memory (every
    /// run starts flat) unless `[paper] persist` ([`paper_books_url`](Self::paper_books_url),
    /// [`crate::preflight::books_url`]).
    pub fn books_url(self, db: &config::DbSection, name: Option<&str>) -> Option<String> {
        let (network, family) = match self {
            Self::Spot(n) => (n, ""),
            Self::BinanceUsOrders => (Network::Live, "-binance-us"),
            Self::UsdmOrders(n) => (n, "-usdm"),
            Self::Etoro(n) => (n, "-etoro"),
            Self::EtoroCfd(n) => (n, "-etoro-cfd"),
            Self::OkxOrders(n) => (n, "-okx"),
            Self::UsdmPaper
            | Self::MaxPaper
            | Self::BinanceUsPaper
            | Self::OkxPaper
            | Self::AlpacaPaper
            | Self::BybitPaper
            | Self::HyperliquidPaper
            | Self::EtoroCfdPaper(_) => {
                return None;
            }
        };
        Some(db.url.clone().unwrap_or_else(|| {
            let bot = name.map(|n| format!("-{n}")).unwrap_or_default();
            format!(
                "sqlite://data/{}{family}{bot}.db?mode=rwc",
                config::network_name(network)
            )
        }))
    }

    /// True for the local paper runs: a venue's live prices, the local
    /// paper broker, nothing sent.
    pub fn is_local_paper(self) -> bool {
        self.paper_family().is_some()
    }

    /// Whether `[limits] account_max` is enforced on this route: order
    /// routes whose broker reads the account (`exchange::account_cap`). A
    /// local paper run has no account: its limit is `max_exposure`.
    pub fn checks_account_max(self) -> bool {
        matches!(
            self,
            Self::Spot(_)
                | Self::BinanceUsOrders
                | Self::UsdmOrders(_)
                | Self::OkxOrders(_)
                | Self::Etoro(_)
                | Self::EtoroCfd(_)
        )
    }

    /// The venue part of a local paper run's books file; `None` for runs
    /// with orders.
    fn paper_family(self) -> Option<&'static str> {
        Some(match self {
            Self::UsdmPaper => "binance-usdm",
            Self::MaxPaper => "max",
            Self::BinanceUsPaper => "binance-us",
            Self::OkxPaper => "okx",
            Self::AlpacaPaper => "alpaca",
            Self::BybitPaper => "bybit",
            Self::HyperliquidPaper => "hyperliquid",
            Self::EtoroCfdPaper(_) => "etoro-cfd",
            Self::Spot(_)
            | Self::BinanceUsOrders
            | Self::UsdmOrders(_)
            | Self::Etoro(_)
            | Self::EtoroCfd(_)
            | Self::OkxOrders(_) => return None,
        })
    }

    /// Where a local paper run keeps its books when `[paper] persist` is
    /// on: `db.url` if set, else `data/paper-<venue>[-<name>].db` (stamped
    /// network `paper`, so testnet or live books are never opened as
    /// paper ones). `None` for runs with orders ([`books_url`](Self::books_url)).
    pub fn paper_books_url(self, db: &config::DbSection, name: Option<&str>) -> Option<String> {
        let family = self.paper_family()?;
        Some(db.url.clone().unwrap_or_else(|| {
            let bot = name.map(|n| format!("-{n}")).unwrap_or_default();
            format!("sqlite://data/{PAPER_NETWORK}-{family}{bot}.db?mode=rwc")
        }))
    }

    /// True when orders reach a real-money account.
    pub fn is_live(self) -> bool {
        matches!(
            self,
            Self::Spot(Network::Live)
                | Self::BinanceUsOrders
                | Self::UsdmOrders(Network::Live)
                | Self::Etoro(Network::Live)
                | Self::EtoroCfd(Network::Live)
                | Self::OkxOrders(Network::Live)
        )
    }

    /// False for the local paper runs that read no key at all (MAX,
    /// Binance.US, OKX, Bybit and Hyperliquid paper); every other run needs its venue's keys
    /// (USDⓈ-M paper signs its bracket read, eToro CFD paper reads eToro).
    pub fn reads_keys(self) -> bool {
        !matches!(
            self,
            Self::MaxPaper
                | Self::BinanceUsPaper
                | Self::OkxPaper
                | Self::BybitPaper
                | Self::HyperliquidPaper
        )
    }

    /// What the run does, in a few words.
    pub fn describe(self) -> String {
        let n = config::network_name;
        match self {
            Self::Spot(net) => format!("orders on Binance spot {}", n(net)),
            Self::UsdmOrders(net) => format!("orders on Binance USDⓈ-M futures {}", n(net)),
            Self::UsdmPaper => {
                "Binance USDⓈ-M prices, local paper fills; nothing sent to Binance".into()
            }
            Self::Etoro(Network::Live) => "orders on the real eToro account".into(),
            Self::Etoro(_) => "orders on the eToro demo account".into(),
            Self::EtoroCfd(Network::Live) => {
                "orders on the real eToro account, CFD shorts included".into()
            }
            Self::EtoroCfd(_) => "orders on the eToro demo account, CFD shorts included".into(),
            Self::MaxPaper => "MAX prices, local paper fills; nothing sent to MAX".into(),
            Self::BinanceUsPaper => {
                "Binance.US prices, local paper fills; nothing sent to Binance.US".into()
            }
            Self::OkxPaper => "OKX prices, local paper fills; nothing sent to OKX".into(),
            Self::OkxOrders(Network::Live) => "orders on OKX spot (real money)".into(),
            Self::OkxOrders(_) => "orders on OKX demo trading".into(),
            Self::AlpacaPaper => "Alpaca bars, local paper fills; nothing sent to Alpaca".into(),
            Self::BybitPaper => "Bybit prices, local paper fills; nothing sent to Bybit".into(),
            Self::HyperliquidPaper => {
                "Hyperliquid perp prices and funding, local paper fills and margin; nothing \
                 sent to Hyperliquid"
                    .into()
            }
            Self::BinanceUsOrders => "orders on Binance.US (real money; never tested there)".into(),
            Self::EtoroCfdPaper(_) => {
                "eToro prices, local CFD paper fills (shorts, 1x); nothing sent to eToro".into()
            }
        }
    }
}

/// Decides the run from `cfg` and the `run` flags, or refuses: a run that
/// can't be built, a gate lock missing (any venue), a Binance URL
/// override pointing a fake-money run at mainnet.
pub fn route(cfg: &Config, live: bool, i_understand: bool) -> anyhow::Result<Route> {
    // Spot and futures in one run aren't built: started, it would see one
    // leg's instrument and quietly do nothing.
    anyhow::ensure!(
        cfg.strategy.name != "funding_carry",
        "funding_carry trades Binance spot and USDⓈ-M together; a run trades one venue, \
         so it is backtest only for now (backtest --perp-symbol)"
    );
    let route = match cfg.exchange.venue {
        Venue::BinanceUsdm => {
            let venue_fills = cfg
                .perp
                .as_ref()
                .is_some_and(|p| p.fills == PerpFills::Venue);
            if venue_fills {
                // The same three locks as spot: --paper = testnet/demo only.
                Route::UsdmOrders(gate::decide(
                    cfg.mode,
                    cfg.exchange.network,
                    live,
                    i_understand,
                )?)
            } else {
                anyhow::ensure!(
                    !live,
                    "perp.fills = \"local\" is a paper run; set perp.fills = \"venue\" for orders on Binance"
                );
                Route::UsdmPaper
            }
        }
        Venue::Etoro if cfg.etoro.as_ref().is_some_and(|e| e.cfd) => {
            if cfg
                .etoro
                .as_ref()
                .is_some_and(|e| e.cfd_fills == config::CfdFills::Venue)
            {
                // The same three locks: --paper = demo account only.
                Route::EtoroCfd(gate::decide(
                    cfg.mode,
                    cfg.exchange.network,
                    live,
                    i_understand,
                )?)
            } else {
                anyhow::ensure!(
                    !live,
                    "etoro.cfd_fills = \"local\" is a paper run; set cfd_fills = \"venue\" for CFD orders on eToro"
                );
                Route::EtoroCfdPaper(cfg.exchange.network)
            }
        }
        // The same three locks: --paper = demo account only.
        Venue::Etoro => Route::Etoro(gate::decide(
            cfg.mode,
            cfg.exchange.network,
            live,
            i_understand,
        )?),
        Venue::Max => {
            gate::decide_max(cfg.mode, live)?;
            Route::MaxPaper
        }
        Venue::Binance => {
            let network = gate::decide(cfg.mode, cfg.exchange.network, live, i_understand)?;
            gate::check_overrides(
                network,
                &[
                    cfg.exchange.rest_url.as_deref(),
                    cfg.exchange.ws_url.as_deref(),
                ],
            )?;
            Route::Spot(network)
        }
        Venue::RevolutX => anyhow::bail!(
            "Revolut X runs are not built yet: fetch-data and backtest --venue revolut-x only"
        ),
        // No signed client: paper on Hyperliquid's live prices only.
        Venue::Hyperliquid => {
            anyhow::ensure!(
                !live && cfg.mode == config::Mode::Paper,
                "live orders on Hyperliquid are not supported; run it with --paper and mode = \
                 \"paper\" (Hyperliquid prices, local paper fills and margin)"
            );
            Route::HyperliquidPaper
        }
        // No signed client: paper on Bybit's live prices only.
        Venue::Bybit => {
            anyhow::ensure!(
                !live && cfg.mode == config::Mode::Paper,
                "live orders on Bybit are not supported; run it with --paper and mode = \
                 \"paper\" (Bybit prices, local paper fills)"
            );
            Route::BybitPaper
        }
        // No orders yet: paper on Alpaca's bars only.
        Venue::Alpaca => {
            anyhow::ensure!(
                !live && cfg.mode == config::Mode::Paper,
                "live orders on Alpaca are not supported yet; run it with --paper and mode = \
                 \"paper\" (Alpaca bars, local paper fills)"
            );
            Route::AlpacaPaper
        }
        // [paper]: local fills on OKX's live prices. Without it, orders,
        // through the same three locks: --paper = demo trading only.
        Venue::Okx if cfg.paper.is_some() => {
            anyhow::ensure!(
                !live && cfg.mode == config::Mode::Paper,
                "[paper] makes an OKX run local paper fills; remove it for orders on OKX"
            );
            Route::OkxPaper
        }
        Venue::Okx => Route::OkxOrders(gate::decide(
            cfg.mode,
            cfg.exchange.network,
            live,
            i_understand,
        )?),
        // No testnet: a fake-money run is local paper on its live prices;
        // orders are real money, through the same three locks.
        Venue::BinanceUs if !live && cfg.mode == config::Mode::Paper => Route::BinanceUsPaper,
        Venue::BinanceUs => {
            gate::decide(cfg.mode, cfg.exchange.network, live, i_understand)?;
            Route::BinanceUsOrders
        }
    };
    cancel_after(cfg, route)?;
    // Sized by the broker's quote cash: a venue broker's books hold the
    // bot's fills, not the account's balance.
    anyhow::ensure!(
        cfg.depeg.exit_to.is_none() || route.is_local_paper(),
        "[depeg] exit_to is built for local paper runs only: a venue broker doesn't track \
         the account's quote cash, so the buy couldn't be sized; on a venue, convert the \
         quote by hand when it depegs"
    );
    if cfg.limits.account_max.is_some() && !route.checks_account_max() {
        anyhow::bail!(
            "[limits] account_max needs a run with orders on a venue account it can read \
             (Binance spot, Binance.US, Binance USDⓈ-M, OKX, eToro); a local paper run has \
             no account: use \
             [limits] max_exposure"
        );
    }
    Ok(route)
}

/// The venue cancel-after timeout `route` runs with (`exchange.
/// cancel_after_secs`; [`exchange::cancel_after`]): OKX orders
/// default to [`config::DEFAULT_CANCEL_AFTER_SECS`] (raised to 3 ×
/// `http_timeout_secs` if that is longer), Binance USDⓈ-M orders to off
/// (its timer cancels stops too: on only when asked), 0 = off. Refused on
/// a local paper route (no venue orders to cancel).
pub fn cancel_after(cfg: &Config, route: Route) -> anyhow::Result<Option<Duration>> {
    let asked = cfg.exchange.cancel_after_secs;
    let secs = match route {
        Route::OkxOrders(_) => {
            let secs = asked.unwrap_or_else(|| {
                config::DEFAULT_CANCEL_AFTER_SECS.max(3 * cfg.exchange.http_timeout_secs)
            });
            if secs != 0 {
                cfg.exchange.check_cancel_after(secs).with_context(|| {
                    "the default cancel-after timer doesn't fit http_timeout_secs: set \
                     exchange.cancel_after_secs (0 turns it off)"
                })?;
            }
            secs
        }
        Route::UsdmOrders(_) => asked.unwrap_or(0),
        _ => {
            anyhow::ensure!(
                asked.is_none(),
                "exchange.cancel_after_secs: a local paper run sends no orders to the venue"
            );
            0
        }
    };
    Ok((secs > 0).then(|| Duration::from_secs(secs)))
}

/// The network a persisted local paper run's books are stamped with:
/// never `testnet`, `demo` or `live`, so neither kind of books is ever
/// opened as the other.
pub const PAPER_NETWORK: &str = "paper";

/// Where `route`'s books live for `cfg`: a run with orders always keeps
/// them ([`Route::books_url`]); a local paper run only with `[paper]
/// persist` ([`Route::paper_books_url`]), else `None` (in memory).
pub fn books_url(cfg: &Config, route: Route) -> Option<String> {
    let name = cfg.name.as_deref();
    route.books_url(&cfg.db, name).or_else(|| {
        cfg.paper
            .as_ref()
            .is_some_and(|p| p.persist)
            .then(|| route.paper_books_url(&cfg.db, name))
            .flatten()
    })
}

/// The books a config's runs keep, for a read-only check (`audit`): the
/// configured venue and network, with no gate (nothing is sent; a live
/// account is only read). A local paper run's only with `[paper] persist`:
/// otherwise its books are in memory and gone with the process.
pub fn books_route(cfg: &Config) -> anyhow::Result<Route> {
    let route = venue_books_route(cfg)?;
    if route.is_local_paper() && !cfg.paper.as_ref().is_some_and(|p| p.persist) {
        anyhow::bail!(
            "a local paper run keeps its books in memory unless [paper] persist = true: \
             nothing on disk to audit"
        );
    }
    Ok(route)
}

fn venue_books_route(cfg: &Config) -> anyhow::Result<Route> {
    let network = cfg.exchange.network;
    Ok(match cfg.exchange.venue {
        Venue::Binance => Route::Spot(network),
        Venue::Etoro
            if cfg
                .etoro
                .as_ref()
                .is_some_and(|e| e.cfd && e.cfd_fills == config::CfdFills::Venue) =>
        {
            Route::EtoroCfd(network)
        }
        Venue::Etoro if cfg.etoro.as_ref().is_some_and(|e| e.cfd) => Route::EtoroCfdPaper(network),
        Venue::Etoro => Route::Etoro(network),
        Venue::BinanceUsdm
            if cfg
                .perp
                .as_ref()
                .is_some_and(|p| p.fills == PerpFills::Venue) =>
        {
            Route::UsdmOrders(network)
        }
        Venue::BinanceUs if cfg.mode == config::Mode::Live => Route::BinanceUsOrders,
        Venue::BinanceUsdm => Route::UsdmPaper,
        Venue::Max => Route::MaxPaper,
        Venue::BinanceUs => Route::BinanceUsPaper,
        Venue::RevolutX => anyhow::bail!("Revolut X runs keep no books yet"),
        Venue::Hyperliquid => Route::HyperliquidPaper,
        Venue::Bybit => Route::BybitPaper,
        Venue::Alpaca => Route::AlpacaPaper,
        Venue::Okx if cfg.paper.is_some() => Route::OkxPaper,
        Venue::Okx => Route::OkxOrders(network),
    })
}

/// Where a tripped kill switch is remembered for this venue, network and
/// bot (`data/kill-switch/<venue>-<network>-<name>.txt`; the strategy's
/// name when the config names no bot).
pub fn kill_marker(cfg: &Config) -> PathBuf {
    PathBuf::from("data/kill-switch").join(format!(
        "{}-{}-{}.txt",
        cfg.exchange.venue.id().as_str(),
        config::network_name(cfg.exchange.network),
        cfg.name.as_deref().unwrap_or(&cfg.strategy.name)
    ))
}

#[cfg(test)]
// figment's Jail API returns its own large error type; not ours to shrink.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use figment::Jail;

    /// `body` after a whitelist and strategy on `venue`, parsed in a jail
    /// so no `BOT_*` variable in the shell leaks in.
    fn cfg(head: &str, venue_symbol: &str, body: &str) -> Config {
        let text = format!(
            r#"{head}
            whitelist = ["{venue_symbol}"]
            {body}
            [strategy]
            name = "buy_and_hold"
            params = {{ coin = "{venue_symbol}", quote_amount = "100", fee = "0.001", slippage_bps = "5" }}
            "#
        );
        let mut out = None;
        Jail::expect_with(|_| {
            out = Some(Config::parse_str(&text).unwrap_or_else(|e| panic!("{e:#}\n{text}")));
            Ok(())
        });
        out.unwrap()
    }

    const PAPER: &str = r#"[paper]
            initial_cash = "1000"
            fee = "0.001"
            slippage_bps = "5""#;

    /// `[paper] persist`: a local paper run's books go on disk (its own
    /// file, auditable); without it they stay in memory (nothing to
    /// audit). A run with orders keeps its books either way.
    #[test]
    fn persisted_paper_books_live_on_disk() {
        let kept = cfg(
            "name = \"grid\"",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}\npersist = true"),
        );
        let route = route(&kept, false, false).unwrap();
        assert_eq!(route, Route::MaxPaper);
        assert!(route.is_local_paper());
        assert_eq!(
            books_url(&kept, route).as_deref(),
            Some("sqlite://data/paper-max-grid.db?mode=rwc")
        );
        assert_eq!(books_route(&kept).unwrap(), Route::MaxPaper);
        let memory = cfg(
            "",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}"),
        );
        assert_eq!(books_url(&memory, Route::MaxPaper), None);
        assert!(books_route(&memory).is_err());
        let spot = cfg("", "binance:BTCUSDT", "[exchange]\nnetwork = \"demo\"");
        assert!(!Route::Spot(Network::Demo).is_local_paper());
        assert_eq!(
            books_url(&spot, Route::Spot(Network::Demo)).as_deref(),
            Some("sqlite://data/demo.db?mode=rwc")
        );
    }

    /// `[limits] account_max` needs an account: accepted on Binance spot
    /// orders, refused on a local paper run (MAX) before anything starts.
    #[test]
    fn account_max_needs_an_order_route() {
        let limits = "[limits]\naccount_max = \"5000\"";
        let spot = cfg(
            "",
            "binance:BTCUSDT",
            &format!("[exchange]\nnetwork = \"demo\"\n{limits}"),
        );
        assert_eq!(
            route(&spot, false, false).unwrap(),
            Route::Spot(Network::Demo)
        );
        let paper = cfg(
            "",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}\n{limits}"),
        );
        let e = route(&paper, false, false).unwrap_err().to_string();
        assert!(e.contains("account_max"), "{e}");
    }

    /// Each venue's config picks its run; the network is the configured
    /// one on paper and live only with every lock.
    #[test]
    fn each_venue_picks_its_run() {
        let spot = cfg("", "binance:BTCUSDT", "[exchange]\nnetwork = \"demo\"");
        assert_eq!(
            route(&spot, false, false).unwrap(),
            Route::Spot(Network::Demo)
        );
        let live = cfg(
            "mode = \"live\"",
            "binance:BTCUSDT",
            "[exchange]\nnetwork = \"live\"",
        );
        assert!(
            route(&live, false, false).is_err(),
            "live config, no --live"
        );
        assert!(route(&live, true, false).is_err(), "no --i-understand");
        assert_eq!(
            route(&live, true, true).unwrap(),
            Route::Spot(Network::Live)
        );

        let max = cfg(
            "",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}"),
        );
        assert_eq!(route(&max, false, false).unwrap(), Route::MaxPaper);
        assert!(route(&max, true, true).is_err(), "MAX has no live orders");

        // Binance.US: no testnet, so paper is local fills on live prices;
        // no books on disk, nothing to audit.
        let us = cfg(
            "",
            "binance-us:BTCUSD",
            &format!("[exchange]\nvenue = \"binance-us\"\n{PAPER}"),
        );
        assert_eq!(route(&us, false, false).unwrap(), Route::BinanceUsPaper);
        assert!(route(&us, true, true).is_err(), "--live on a paper config");
        assert_eq!(Route::BinanceUsPaper.books_url(&us.db, None), None);
        assert!(books_route(&us).is_err());
        // Its orders are real money: all three locks, books of their own.
        let us_live = cfg(
            "mode = \"live\"",
            "binance-us:BTCUSD",
            "[exchange]\nvenue = \"binance-us\"\nnetwork = \"live\"",
        );
        assert!(route(&us_live, false, false).is_err(), "no --live");
        assert!(route(&us_live, true, false).is_err(), "no --i-understand");
        assert_eq!(route(&us_live, true, true).unwrap(), Route::BinanceUsOrders);
        // Revolut X: data and backtests only so far, no run of any kind.
        let revx = cfg("", "revolut-x:BTCUSD", "[exchange]\nvenue = \"revolut-x\"");
        let e = route(&revx, false, false).unwrap_err().to_string();
        assert!(e.contains("not built yet"), "{e}");
        assert!(route(&revx, true, true).is_err());
        assert!(books_route(&revx).is_err());
        // Bybit: local paper on its prices; no orders, so no live run of
        // any kind, and no books on disk.
        let bybit = cfg(
            "",
            "bybit:BTCUSDT",
            &format!("[exchange]\nvenue = \"bybit\"\n{PAPER}"),
        );
        assert_eq!(route(&bybit, false, false).unwrap(), Route::BybitPaper);
        // Hyperliquid: local perp paper on its prices; no orders, no key.
        let hl = cfg(
            "mode = \"paper\"",
            "hyperliquid:BTC",
            &format!("[exchange]\nvenue = \"hyperliquid\"\n{PAPER}\n[perp]\nleverage = 2\n"),
        );
        assert_eq!(route(&hl, false, false).unwrap(), Route::HyperliquidPaper);
        let e = route(&hl, true, true).unwrap_err().to_string();
        assert!(e.contains("not supported"), "{e}");
        assert!(!Route::HyperliquidPaper.is_live() && !Route::HyperliquidPaper.reads_keys());
        assert_eq!(Route::HyperliquidPaper.books_url(&hl.db, None), None);
        assert!(books_route(&hl).is_err());
        let e = route(&bybit, true, true).unwrap_err().to_string();
        assert!(e.contains("not supported"), "{e}");
        assert!(!Route::BybitPaper.is_live() && !Route::BybitPaper.reads_keys());
        assert_eq!(Route::BybitPaper.books_url(&bybit.db, None), None);
        assert!(books_route(&bybit).is_err());
        // Alpaca: local paper on its bars; no orders, so no live run of
        // any kind, and no books on disk.
        let alpaca = cfg(
            "",
            "alpaca:AAPL",
            &format!("[exchange]\nvenue = \"alpaca\"\n{PAPER}"),
        );
        assert_eq!(route(&alpaca, false, false).unwrap(), Route::AlpacaPaper);
        let e = route(&alpaca, true, true).unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "{e}");
        assert!(!Route::AlpacaPaper.is_live());
        assert_eq!(Route::AlpacaPaper.books_url(&alpaca.db, None), None);
        assert!(books_route(&alpaca).is_err());
        // OKX with [paper]: local paper on its prices, no live run, no
        // books on disk, no keys read.
        let okx = cfg(
            "",
            "okx:BTCUSDT",
            &format!("[exchange]\nvenue = \"okx\"\n{PAPER}"),
        );
        assert_eq!(route(&okx, false, false).unwrap(), Route::OkxPaper);
        let e = route(&okx, true, true).unwrap_err().to_string();
        assert!(e.contains("remove it for orders"), "{e}");
        assert!(!Route::OkxPaper.is_live() && !Route::OkxPaper.reads_keys());
        assert_eq!(Route::OkxPaper.books_url(&okx.db, None), None);
        assert!(books_route(&okx).is_err());
        // Without [paper]: orders. --paper = demo trading (testnet and
        // demo both mean it), books per network; live needs all three locks.
        let okx_demo = cfg(
            "",
            "okx:BTCUSDT",
            "[exchange]\nvenue = \"okx\"\nnetwork = \"demo\"",
        );
        let demo_route = route(&okx_demo, false, false).unwrap();
        assert_eq!(demo_route, Route::OkxOrders(Network::Demo));
        assert!(!demo_route.is_live() && demo_route.reads_keys());
        assert_eq!(
            demo_route.books_url(&okx_demo.db, None).as_deref(),
            Some("sqlite://data/demo-okx.db?mode=rwc")
        );
        assert_eq!(
            books_route(&okx_demo).unwrap(),
            Route::OkxOrders(Network::Demo)
        );
        let okx_live = cfg(
            "mode = \"live\"",
            "okx:BTCUSDT",
            "[exchange]\nvenue = \"okx\"\nnetwork = \"live\"",
        );
        assert!(route(&okx_live, false, false).is_err(), "no --live");
        assert!(route(&okx_live, true, false).is_err(), "no --i-understand");
        let live_route = route(&okx_live, true, true).unwrap();
        assert_eq!(live_route, Route::OkxOrders(Network::Live));
        assert!(live_route.is_live());
        assert!(live_route.describe().contains("real money"));
        assert!(Route::BinanceUsOrders.is_live());
        assert_eq!(
            Route::BinanceUsOrders
                .books_url(&us_live.db, None)
                .as_deref(),
            Some("sqlite://data/live-binance-us.db?mode=rwc")
        );
        assert_eq!(books_route(&us_live).unwrap(), Route::BinanceUsOrders);
        let demo = cfg(
            "mode = \"live\"",
            "binance-us:BTCUSD",
            "[exchange]\nvenue = \"binance-us\"\nnetwork = \"demo\"",
        );
        assert!(route(&demo, true, true).is_err(), "network must say live");

        let etoro = cfg(
            "",
            "etoro:AAPL",
            "[exchange]\nvenue = \"etoro\"\ninterval = \"1d\"",
        );
        assert_eq!(
            route(&etoro, false, false).unwrap(),
            Route::Etoro(Network::Testnet)
        );
        let cfd = cfg(
            "",
            "etoro:KO",
            &format!(
                "[exchange]\nvenue = \"etoro\"\ninterval = \"1d\"\n{PAPER}\n[etoro]\ncfd = true"
            ),
        );
        assert_eq!(
            route(&cfd, false, false).unwrap(),
            Route::EtoroCfdPaper(Network::Testnet)
        );
        assert!(route(&cfd, true, true).is_err(), "no CFD orders on eToro");
        assert!(books_route(&cfd).is_err(), "in-memory books");
        assert_eq!(
            Route::EtoroCfdPaper(Network::Demo).books_url(&Default::default(), None),
            None
        );
        // CFD orders on the account: gated like any eToro run, books apart.
        let cfd_venue = |head: &str, network: &str| {
            cfg(
                head,
                "etoro:KO",
                &format!(
                    "[exchange]\nvenue = \"etoro\"\ninterval = \"1d\"\nnetwork = \"{network}\"\n\
                     [etoro]\ncfd = true\ncfd_fills = \"venue\""
                ),
            )
        };
        assert_eq!(
            route(&cfd_venue("", "demo"), false, false).unwrap(),
            Route::EtoroCfd(Network::Demo)
        );
        assert!(
            route(&cfd_venue("", "demo"), true, true).is_err(),
            "--live on demo"
        );
        let real = cfd_venue("mode = \"live\"", "live");
        assert!(route(&real, true, false).is_err(), "no --i-understand");
        assert_eq!(
            route(&real, true, true).unwrap(),
            Route::EtoroCfd(Network::Live)
        );
        assert!(Route::EtoroCfd(Network::Live).is_live());
        assert_eq!(
            books_route(&cfd_venue("", "demo")).unwrap(),
            Route::EtoroCfd(Network::Demo)
        );
        assert_eq!(
            Route::EtoroCfd(Network::Demo)
                .books_url(&Default::default(), None)
                .as_deref(),
            Some("sqlite://data/demo-etoro-cfd.db?mode=rwc")
        );

        let usdm = |fills: &str| {
            cfg(
                "",
                "binance-usdm:BTCUSDT",
                &format!(
                    "[exchange]\nvenue = \"binance-usdm\"\ninterval = \"1m\"\n{PAPER}\n\
                     [perp]\nleverage = 2\nmargin = \"isolated\"\nfills = \"{fills}\""
                ),
            )
        };
        assert_eq!(
            route(&usdm("local"), false, false).unwrap(),
            Route::UsdmPaper
        );
        let err = route(&usdm("local"), true, true).unwrap_err().to_string();
        assert!(err.contains("is a paper run"), "{err}");
        assert_eq!(
            route(&usdm("venue"), false, false).unwrap(),
            Route::UsdmOrders(Network::Testnet)
        );
    }

    /// The audit's books: each venue's own, on the configured network even
    /// when it is live (no gate: nothing is sent); none for a local paper
    /// run.
    #[test]
    fn books_route_needs_no_gate() {
        let live = cfg(
            "mode = \"live\"",
            "binance:BTCUSDT",
            "[exchange]\nnetwork = \"live\"",
        );
        assert_eq!(books_route(&live).unwrap(), Route::Spot(Network::Live));
        let etoro = cfg(
            "",
            "etoro:AAPL",
            "[exchange]\nvenue = \"etoro\"\nnetwork = \"demo\"\ninterval = \"1d\"",
        );
        assert_eq!(books_route(&etoro).unwrap(), Route::Etoro(Network::Demo));
        let usdm = |fills: &str| {
            cfg(
                "",
                "binance-usdm:BTCUSDT",
                &format!(
                    "[exchange]\nvenue = \"binance-usdm\"\ninterval = \"1m\"\n{PAPER}\n\
                     [perp]\nleverage = 2\nmargin = \"isolated\"\nfills = \"{fills}\""
                ),
            )
        };
        assert_eq!(
            books_route(&usdm("venue")).unwrap(),
            Route::UsdmOrders(Network::Testnet)
        );
        let err = books_route(&usdm("local")).unwrap_err().to_string();
        assert!(err.contains("nothing on disk"), "{err}");
        let max = cfg(
            "",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}"),
        );
        assert!(books_route(&max).is_err());
    }

    /// funding_carry is backtest only; a fake-money spot run pointed at a
    /// mainnet host is refused before any key is read.
    #[test]
    fn refusals_before_connecting() {
        let mut carry = cfg("", "binance:BTCUSDT", "[exchange]");
        carry.strategy.name = "funding_carry".into();
        let err = route(&carry, false, false).unwrap_err().to_string();
        assert!(err.contains("backtest only"), "{err}");
        let pointed = cfg(
            "",
            "binance:BTCUSDT",
            "[exchange]\nrest_url = \"https://api.binance.com\"",
        );
        let err = route(&pointed, false, false).unwrap_err().to_string();
        assert!(err.contains("mainnet host"), "{err}");
        let exit_to = |venue: &str, extra: &str| {
            let text = format!(
                r#"whitelist = ["{venue}:BTCUSDT", "{venue}:USDCUSDT"]
                [exchange]
                venue = "{venue}"
                {extra}
                [depeg]
                assets = ["USDT", "USDC"]
                exit = true
                exit_to = "USDCUSDT"
                [strategy]
                name = "buy_and_hold"
                params = {{ coin = "{venue}:BTCUSDT", quote_amount = "100", fee = "0.001", slippage_bps = "5" }}
                "#
            );
            let mut out = None;
            Jail::expect_with(|_| {
                out = Some(Config::parse_str(&text).unwrap_or_else(|e| panic!("{e:#}\n{text}")));
                Ok(())
            });
            out.unwrap()
        };
        let err = route(&exit_to("binance", ""), false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("local paper runs only"), "{err}");
        let paper = exit_to("max", PAPER);
        assert!(route(&paper, false, false).unwrap().is_local_paper());
    }

    /// Books: one file per network and venue family unless `db.url`; the
    /// local paper runs keep none on disk.
    #[test]
    fn books_live_where_each_run_opens_them() {
        let none = config::DbSection::default();
        let set = config::DbSection {
            url: Some("sqlite://x.db".into()),
        };
        assert_eq!(
            Route::Spot(Network::Testnet)
                .books_url(&none, None)
                .as_deref(),
            Some("sqlite://data/testnet.db?mode=rwc")
        );
        assert_eq!(
            Route::UsdmOrders(Network::Demo)
                .books_url(&none, None)
                .as_deref(),
            Some("sqlite://data/demo-usdm.db?mode=rwc")
        );
        assert_eq!(
            Route::Etoro(Network::Live)
                .books_url(&none, None)
                .as_deref(),
            Some("sqlite://data/live-etoro.db?mode=rwc")
        );
        assert_eq!(
            Route::Etoro(Network::Live).books_url(&set, None).as_deref(),
            Some("sqlite://x.db")
        );
        // A named bot gets its own file; an explicit url still wins.
        assert_eq!(
            Route::Spot(Network::Demo)
                .books_url(&none, Some("btc-trend"))
                .as_deref(),
            Some("sqlite://data/demo-btc-trend.db?mode=rwc")
        );
        assert_eq!(
            Route::UsdmOrders(Network::Testnet)
                .books_url(&none, Some("a"))
                .as_deref(),
            Some("sqlite://data/testnet-usdm-a.db?mode=rwc")
        );
        assert_eq!(
            Route::Etoro(Network::Live)
                .books_url(&set, Some("a"))
                .as_deref(),
            Some("sqlite://x.db")
        );
        assert_eq!(Route::UsdmPaper.books_url(&set, None), None);
        assert_eq!(Route::MaxPaper.books_url(&none, None), None);
        // Persisted paper books: their own file per venue (and bot),
        // never a network's; db.url still wins; none for order routes.
        assert_eq!(
            Route::MaxPaper.paper_books_url(&none, None).as_deref(),
            Some("sqlite://data/paper-max.db?mode=rwc")
        );
        assert_eq!(
            Route::UsdmPaper
                .paper_books_url(&none, Some("a"))
                .as_deref(),
            Some("sqlite://data/paper-binance-usdm-a.db?mode=rwc")
        );
        assert_eq!(
            Route::EtoroCfdPaper(Network::Demo)
                .paper_books_url(&none, None)
                .as_deref(),
            Some("sqlite://data/paper-etoro-cfd.db?mode=rwc")
        );
        assert_eq!(
            Route::HyperliquidPaper
                .paper_books_url(&set, None)
                .as_deref(),
            Some("sqlite://x.db")
        );
        assert_eq!(
            Route::Spot(Network::Demo).paper_books_url(&none, None),
            None
        );
    }

    #[test]
    fn kill_marker_names_venue_network_strategy() {
        let c = cfg(
            "",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}"),
        );
        assert_eq!(
            kill_marker(&c),
            PathBuf::from("data/kill-switch/max-testnet-buy_and_hold.txt")
        );
        let named = cfg(
            "name = \"two\"",
            "max:BTCUSDT",
            &format!("[exchange]\nvenue = \"max\"\n{PAPER}"),
        );
        assert_eq!(
            kill_marker(&named),
            PathBuf::from("data/kill-switch/max-testnet-two.txt")
        );
    }

    /// The cancel-after timer per route: OKX orders on by default (60 s,
    /// or 3 × the HTTP timeout when longer), Binance USDⓈ-M orders off
    /// unless asked (its timer takes stops too), 0 = off; local paper and
    /// other venues refused, as are values outside 10–120 or under three
    /// request timeouts.
    #[test]
    fn cancel_after_per_route() {
        let secs = |c: &Config| {
            let r = route(c, false, false).unwrap();
            cancel_after(c, r).unwrap().map(|d| d.as_secs())
        };
        let okx = |extra: &str| {
            cfg(
                "",
                "okx:BTCUSDT",
                &format!("[exchange]\nvenue = \"okx\"\nnetwork = \"demo\"\n{extra}"),
            )
        };
        assert_eq!(secs(&okx("")), Some(60));
        assert_eq!(secs(&okx("cancel_after_secs = 0")), None);
        assert_eq!(secs(&okx("cancel_after_secs = 120")), Some(120));
        assert_eq!(secs(&okx("http_timeout_secs = 30")), Some(90));
        // Default 3 × 50 = 150 s: past OKX's 120, refused with the hint.
        let slow = okx("http_timeout_secs = 50");
        let e = format!("{:#}", route(&slow, false, false).unwrap_err());
        assert!(e.contains("set exchange.cancel_after_secs"), "{e}");
        assert_eq!(
            secs(&okx("http_timeout_secs = 50\ncancel_after_secs = 0")),
            None
        );

        let usdm = |fills: &str, extra: &str| {
            cfg(
                "",
                "binance-usdm:BTCUSDT",
                &format!(
                    "[exchange]\nvenue = \"binance-usdm\"\ninterval = \"1m\"\n{extra}\n{PAPER}\n\
                     [perp]\nleverage = 2\nmargin = \"isolated\"\nfills = \"{fills}\""
                ),
            )
        };
        assert_eq!(secs(&usdm("venue", "")), None);
        assert_eq!(secs(&usdm("venue", "cancel_after_secs = 30")), Some(30));
        let e = route(&usdm("local", "cancel_after_secs = 30"), false, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("local paper"), "{e}");
        let e = route(
            &okx(&format!("cancel_after_secs = 60\n{PAPER}")),
            false,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("local paper"), "{e}");

        let refused = |head: &str, symbol: &str, body: &str| {
            let text = format!(
                r#"whitelist = ["{symbol}"]
                {head}
                {body}
                [strategy]
                name = "buy_and_hold"
                params = {{ coin = "{symbol}", quote_amount = "100", fee = "0.001", slippage_bps = "5" }}
                "#
            );
            let mut err = None;
            Jail::expect_with(|_| {
                err = Config::parse_str(&text).err().map(|e| format!("{e:#}"));
                Ok(())
            });
            err.unwrap_or_else(|| panic!("accepted:\n{text}"))
        };
        let e = refused("", "binance:BTCUSDT", "[exchange]\ncancel_after_secs = 60");
        assert!(e.contains("only orders on OKX"), "{e}");
        for (n, why) in [
            (5, "10 to 120"),
            (121, "10 to 120"),
            (20, "3 × http_timeout_secs"),
        ] {
            let e = refused(
                "",
                "okx:BTCUSDT",
                &format!("[exchange]\nvenue = \"okx\"\ncancel_after_secs = {n}"),
            );
            assert!(e.contains(why), "{n}: {e}");
        }
    }
}
