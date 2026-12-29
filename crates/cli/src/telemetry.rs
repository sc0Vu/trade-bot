//! Metrics export for `run`: a Prometheus endpoint, process metrics, and
//! the live-state gauges fed from the engine's [`Observer`].
//!
//! Off unless `metrics.enabled`. The endpoint has no authentication, so it
//! binds to loopback unless `metrics.allow_public` says otherwise. It can
//! never stop trading: if it can't start, the run logs a warning and goes
//! on without it. Money values (positions, cost basis, realized P&L) are
//! exported only with `metrics.include_money`.

use bot_core::Decimal;
use engine::{Observer, Snapshot};
use rust_decimal::prelude::ToPrimitive;

/// Gauge: orders working on the venue.
pub const OPEN_ORDERS: &str = "tradebot_open_orders";
/// Gauge, per `instrument`: latest close. Public market data, always on.
pub const LAST_CLOSE: &str = "tradebot_last_close";
/// Gauge, per `instrument` (money; `include_money` only): units held.
pub const POSITION_QTY: &str = "tradebot_position_qty";
/// Gauge, per `instrument` (money): total cost of the units held, in quote.
pub const POSITION_COST: &str = "tradebot_position_cost_basis";
/// Gauge, per `instrument` (money): realized P&L, in quote.
pub const REALIZED_PNL: &str = "tradebot_realized_pnl";
/// Gauge, per `asset` (a quote of the whitelist): 1 while it is off its
/// USD peg (`[depeg]`), else 0. Not money: always on.
pub const QUOTE_DEPEGGED: &str = "tradebot_quote_depegged";
/// Gauge, per `asset` (money; `include_money` only): quote cash the broker
/// holds in it (`engine::QuoteExposure::cash`; absent when the broker
/// doesn't track cash, as a venue broker).
pub const QUOTE_EXPOSURE: &str = "tradebot_quote_exposure";

/// How often process metrics (memory, CPU, open files) are sampled.
const PROCESS_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// Buckets of the fill slippage histogram, basis points (negative =
/// better than the reference). Fills are few, so the engine's histograms
/// are exported as buckets, not the exporter's default rolling summary: a
/// quantile over hours of fills stays computable in Prometheus.
const SLIPPAGE_BUCKETS: &[f64] = &[
    -50.0, -20.0, -10.0, -5.0, -2.0, 0.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0,
];
/// Buckets of the order acknowledgement histogram, seconds.
const ACK_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0];

/// Starts the exporter and the process sampler if enabled, and publishes
/// the run's assumed slippage ([`assumed_slippage`]). Never fails the run.
pub fn start(config: &crate::config::Config) {
    let cfg = &config.metrics;
    if !cfg.enabled {
        return;
    }
    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
    let installed = PrometheusBuilder::new()
        .with_http_listener(cfg.listen)
        .set_buckets_for_metric(
            Matcher::Full(engine::metrics::FILL_SLIPPAGE.to_owned()),
            SLIPPAGE_BUCKETS,
        )
        .and_then(|b| {
            b.set_buckets_for_metric(
                Matcher::Full(engine::metrics::ORDER_ACK.to_owned()),
                ACK_BUCKETS,
            )
        })
        .and_then(PrometheusBuilder::install);
    if let Err(e) = installed {
        tracing::warn!(error = %e, listen = %cfg.listen, "metrics exporter not started; trading continues");
        return;
    }
    tracing::info!(listen = %cfg.listen, "metrics at /metrics");
    register_alerted_counters(config);
    for (venue, bps) in assumed_slippage(config) {
        metrics::gauge!(engine::metrics::ASSUMED_SLIPPAGE, "venue" => venue).set(shown(bps));
    }
    tokio::spawn(async {
        let process = metrics_process::Collector::default();
        process.describe();
        loop {
            process.collect();
            tokio::time::sleep(PROCESS_EVERY).await;
        }
    });
}

/// Registers at 0 the counters an alert watches for any rise
/// (`deploy/prometheus/alerts.yml`): kill switch, daily loss, rate limit,
/// reconcile mismatches per whitelisted venue × kind, fills recovered per
/// phase. A counter first seen at 1 has no earlier sample, so
/// `increase()` reads its first trip as 0; scraped at 0 first, the trip is
/// a rise. A trip before the first scrape (a startup reconcile, a mismatch
/// that stops the process at once) is still never scraped: the alert
/// rules catch a series first seen above 0, and the log (error level,
/// shipped by `[log] file`) is the record when the process exits first.
fn register_alerted_counters(config: &crate::config::Config) {
    metrics::counter!(engine::metrics::KILL_SWITCH).increment(0);
    metrics::counter!(engine::metrics::DAILY_LOSS).increment(0);
    metrics::counter!(exchange::metrics::RATE_LIMITED).increment(0);
    for phase in ["startup", "exit"] {
        metrics::counter!(exchange::metrics::RECONCILE_FILLS, "phase" => phase).increment(0);
    }
    let mut venues: Vec<String> = config
        .whitelist
        .iter()
        .map(|id| id.venue().to_string())
        .collect();
    venues.sort();
    venues.dedup();
    for venue in venues {
        for kind in exchange::metrics::MISMATCH_KINDS {
            metrics::counter!(exchange::metrics::RECONCILE_MISMATCH, "venue" => venue.clone(), "kind" => *kind)
                .increment(0);
        }
    }
}

/// The slippage the run assumes, per whitelisted venue, basis points: the
/// paper model's `[paper] slippage_bps` (what a local paper broker
/// applies), else the strategy's `slippage_bps` param (the estimate its
/// backtest ran with); none when neither is set. Not money: a rate.
pub fn assumed_slippage(config: &crate::config::Config) -> Vec<(String, Decimal)> {
    let bps = match &config.paper {
        Some(p) => Some(p.slippage_bps),
        None => config
            .strategy
            .params
            .get("slippage_bps")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Decimal>().ok()),
    };
    let Some(bps) = bps else {
        return Vec::new();
    };
    let mut venues: Vec<String> = config
        .whitelist
        .iter()
        .map(|id| id.venue().to_string())
        .collect();
    venues.sort();
    venues.dedup();
    venues.into_iter().map(|v| (v, bps)).collect()
}

/// Feeds the live-state gauges, and the API's live view, from each engine
/// snapshot.
pub struct RunObserver {
    pub include_money: bool,
    /// The API's live view and the dashboard chart's bars, when the API is
    /// on. Publishing never waits for a reader.
    pub live: Option<api::LiveFeed>,
    /// Saves the strategy's state when it changes.
    pub state: Option<crate::state::Saver>,
    /// Saves the daily loss limit's day when it changes
    /// ([`crate::state::day_saver`]).
    pub day: Option<crate::state::Saver>,
    /// A local paper run's API books, fed from each snapshot.
    pub paper: Option<crate::paper_books::Recorder>,
}

/// Exporter-only conversion: a gauge is display and alerting, never read
/// back into a decision or the books (invariant 1 holds where money is
/// decided).
fn shown(d: Decimal) -> f64 {
    d.to_f64().unwrap_or(f64::NAN)
}

impl RunObserver {
    /// Writes the last published strategy state (and daily loss day) and
    /// stops their writers.
    /// Every run calls it once the engine has stopped and before any error
    /// is returned, so an error exit loses no state either; a second call
    /// does nothing.
    pub async fn finish_state(&mut self) {
        if let Some(saver) = self.state.take() {
            saver.finish().await;
        }
        if let Some(saver) = self.day.take() {
            saver.finish().await;
        }
    }
}

impl Observer for RunObserver {
    fn on_snapshot(&mut self, s: &Snapshot) {
        if let Some(feed) = &self.live {
            feed.publish(s);
        }
        if let Some(saver) = &self.state {
            saver.publish(&s.strategy_state, s.fills_mark);
        }
        if let Some(saver) = &self.day {
            crate::state::publish_day(saver, s.daily_loss);
        }
        if let Some(books) = &mut self.paper {
            books.publish(s);
        }
        metrics::gauge!(OPEN_ORDERS).set(s.open_orders.len() as f64);
        for c in &s.last_candles {
            metrics::gauge!(LAST_CLOSE, "instrument" => c.instrument.to_string())
                .set(shown(c.close.get()));
        }
        for q in &s.quote_exposure {
            metrics::gauge!(QUOTE_DEPEGGED, "asset" => q.asset.to_string()).set(if q.depegged {
                1.0
            } else {
                0.0
            });
        }
        if !self.include_money {
            return;
        }
        for q in &s.quote_exposure {
            if let Some(cash) = q.cash {
                metrics::gauge!(QUOTE_EXPOSURE, "asset" => q.asset.to_string())
                    .set(shown(cash.get()));
            }
        }
        for p in &s.positions {
            let id = p.instrument().to_string();
            metrics::gauge!(POSITION_QTY, "instrument" => id.clone()).set(shown(p.qty().get()));
            metrics::gauge!(POSITION_COST, "instrument" => id.clone())
                .set(shown(p.cost_basis().get()));
            metrics::gauge!(REALIZED_PNL, "instrument" => id).set(shown(p.realized_pnl().get()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Notional, Position, Qty};
    use rust_decimal_macros::dec;

    fn snapshot() -> Snapshot {
        Snapshot {
            positions: vec![
                Position::from_parts(
                    "binance:BTCUSDT".parse().unwrap(),
                    Qty::new(dec!(0.5)),
                    Notional::new(dec!(30000)),
                    Notional::new(dec!(12.5)),
                )
                .unwrap(),
            ],
            quote_exposure: vec![engine::QuoteExposure {
                asset: bot_core::Asset::new("USDT").unwrap(),
                depegged: true,
                cash: Some(Notional::new(dec!(900))),
                quoted_positions: Notional::new(dec!(30000)),
            }],
            ..Snapshot::default()
        }
    }

    /// Prometheus text the observer produces for `snapshot()`.
    fn render(include_money: bool) -> String {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            RunObserver {
                include_money,
                live: None,
                state: None,
                day: None,
                paper: None,
            }
            .on_snapshot(&snapshot());
        });
        handle.render()
    }

    /// Every alerted counter is exported at 0 before anything trips it:
    /// one mismatch series per whitelisted venue (one here, two symbols)
    /// × kind.
    #[test]
    fn alerted_counters_start_at_zero() {
        let config = crate::config::Config::parse_str(
            r#"
            whitelist = ["binance:BTCUSDT", "binance:ETHUSDT"]
            [exchange]
            [strategy]
            name = "buy_and_hold"
            [strategy.params]
            coin = "binance:BTCUSDT"
            quote_amount = "10"
            fee = "0.001"
            slippage_bps = "5"
            "#,
        )
        .unwrap();
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || register_alerted_counters(&config));
        let text = handle.render();
        for line in [
            "tradebot_kill_switch_total 0",
            "tradebot_daily_loss_total 0",
            "tradebot_binance_rate_limited_total 0",
            "tradebot_reconcile_fills_recovered_total{phase=\"startup\"} 0",
        ] {
            assert!(text.contains(line), "{line} missing from\n{text}");
        }
        let mismatches = text
            .lines()
            .filter(|l| l.starts_with("tradebot_reconcile_mismatch_total{") && l.ends_with(" 0"))
            .count();
        assert_eq!(
            mismatches,
            exchange::metrics::MISMATCH_KINDS.len(),
            "{text}"
        );
    }

    /// The paper model's rate wins (it is what the broker applies); else
    /// the strategy's estimate; else nothing to compare against.
    #[test]
    fn the_assumed_slippage_is_the_paper_models_else_the_strategys() {
        let paper = crate::config::Config::parse_str(
            r#"
            whitelist = ["max:BTCTWD"]
            [exchange]
            venue = "max"
            [paper]
            initial_cash = "30000"
            fee = "0.0015"
            slippage_bps = "20"
            [strategy]
            name = "dca"
            params = { coin = "max:BTCTWD", quote_amount = "1000", every = "day", fee = "0.0015", slippage_bps = "7" }
            "#,
        )
        .unwrap();
        assert_eq!(assumed_slippage(&paper), vec![("max".to_owned(), dec!(20))]);
        let strategy_only = |params: &str| {
            crate::config::Config::parse_str(&format!(
                r#"
                whitelist = ["binance:BTCUSDT"]
                [exchange]
                [strategy]
                name = "buy_and_hold"
                params = {{ coin = "binance:BTCUSDT", quote_amount = "100", fee = "0.001"{params} }}
                "#
            ))
        };
        let own = strategy_only(r#", slippage_bps = "5""#).unwrap();
        assert_eq!(
            assumed_slippage(&own),
            vec![("binance".to_owned(), dec!(5))]
        );
        // buy_and_hold requires the param; the rule needs only the table.
        let mut none = own;
        none.strategy.params.remove("slippage_bps");
        assert!(assumed_slippage(&none).is_empty());
    }

    #[test]
    fn snapshots_reach_the_api_view() {
        let (tx, rx) = tokio::sync::watch::channel(None);
        let candles = api::CandleHistory::new(10);
        let mut o = RunObserver {
            include_money: false,
            live: Some(api::LiveFeed {
                snapshot: tx,
                candles: candles.clone(),
            }),
            state: None,
            day: None,
            paper: None,
        };
        let p = bot_core::Price::new(dec!(60000));
        let bar = bot_core::Candle::new(bot_core::CandleSpec {
            instrument: "binance:BTCUSDT".parse().unwrap(),
            interval: bot_core::Interval::H1,
            open_time: bot_core::Timestamp::from_millis(0),
            close_time: bot_core::Timestamp::from_millis(3_599_999),
            open: p,
            high: p,
            low: p,
            close: p,
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(dec!(60000)),
        })
        .unwrap();
        let snap = Snapshot {
            last_candles: vec![bar.clone()],
            ..snapshot()
        };
        o.on_snapshot(&snap);
        assert_eq!(*rx.borrow(), Some(snap));
        // Its bars reach the chart's history.
        let kept: Vec<_> = candles.all().into_iter().flat_map(|b| b.candles).collect();
        assert_eq!(kept, vec![bar]);
    }

    #[test]
    fn money_stays_out_unless_asked_for() {
        let text = render(false);
        assert!(text.contains(OPEN_ORDERS), "{text}");
        assert!(!text.contains(POSITION_QTY), "{text}");
        assert!(!text.contains(REALIZED_PNL), "{text}");
    }

    #[test]
    fn money_is_exported_when_enabled() {
        let text = render(true);
        assert!(
            text.contains(r#"tradebot_position_qty{instrument="binance:BTCUSDT"} 0.5"#),
            "{text}"
        );
        assert!(
            text.contains(r#"tradebot_position_cost_basis{instrument="binance:BTCUSDT"} 30000"#),
            "{text}"
        );
        assert!(
            text.contains(r#"tradebot_realized_pnl{instrument="binance:BTCUSDT"} 12.5"#),
            "{text}"
        );
        assert!(
            text.contains(r#"tradebot_quote_exposure{asset="USDT"} 900"#),
            "{text}"
        );
    }

    /// The depeg flag is no money: exported either way; the cash only
    /// with include_money.
    #[test]
    fn the_depeg_flag_is_always_exported_the_cash_only_with_money() {
        let text = render(false);
        assert!(
            text.contains(r#"tradebot_quote_depegged{asset="USDT"} 1"#),
            "{text}"
        );
        assert!(!text.contains("tradebot_quote_exposure"), "{text}");
    }
}
