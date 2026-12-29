//! Safety events in a running bot: what `backtest --filings` / `--depeg`
//! replay from their caches (`crate::filings`, `crate::depeg`), delivered
//! live by the same rule as the market indicators (`crate::macro_live`).
//!
//! Each event carries the time its source rule says it became known (a
//! filing's acceptance plus a margin, a reference bar's close plus a
//! margin). The backtest puts it in the stream at that time; here it goes
//! out just before the first market event stamped at or after it, so the
//! strategy and the engine's gates see it at the same decision. An event
//! that turns up later than its time (a slow poll, a source down) goes out
//! before the next event, stamped with the previous event's time: later
//! than a backtest would see it, never earlier (invariants 2 and 3).
//!
//! Every source's cache is read once before the first event, so a restart
//! hands the engine the same history the backtest replays (a bankruptcy
//! filed months ago still gates; a depeg still in force still refuses).
//! A background task per source then refreshes its cache every period
//! and re-reads it; events already delivered are recognised by a key and
//! dropped. A failed refresh is a warning (once per streak): the gates
//! keep what they have.

use async_trait::async_trait;
use bot_core::{AssetClass, Instrument, MarketEvent, Timestamp};
use exchange::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Longest single sleep of a poller: a timer over the whole period stalls
/// while a laptop sleeps; short naps re-check the wall clock.
const NAP: Duration = Duration::from_secs(30);

/// A source of safety events with a local cache.
#[async_trait]
pub(crate) trait GuardSource: Send + Sync {
    /// For logs (`filings`, `depeg`).
    fn name(&self) -> &'static str;
    /// Every event the cache holds, each stamped with its rule's time
    /// (no network): the same list the backtest replays.
    fn cached(&self) -> anyhow::Result<Vec<MarketEvent>>;
    /// Downloads what is new into the cache.
    async fn refresh(&self) -> anyhow::Result<()>;
    /// Time between refreshes.
    fn every(&self) -> Duration;
}

/// The identity of an event across re-reads: a filing by its accession,
/// a depeg transition by asset, time and direction.
fn key(e: &MarketEvent) -> Option<String> {
    match e {
        MarketEvent::Filing(f) => Some(format!("filing {} {}", f.instrument, f.accession)),
        MarketEvent::Depeg {
            asset,
            depegged,
            ts,
            ..
        } => Some(format!("depeg {asset} {} {depegged}", ts.as_millis())),
        _ => None,
    }
}

/// `e` stamped no earlier than `at` (its own time if later).
fn known_by(e: MarketEvent, at: Timestamp) -> MarketEvent {
    match e {
        MarketEvent::Filing(f) => MarketEvent::Filing(f.known_later(at)),
        MarketEvent::Depeg {
            asset,
            depegged,
            price,
            ts,
        } => MarketEvent::Depeg {
            asset,
            depegged,
            price,
            ts: ts.max(at),
        },
        other => other,
    }
}

/// Events not yet delivered, released in time order.
#[derive(Default)]
struct Queue {
    /// (time, key) → event.
    pending: BTreeMap<(Timestamp, String), MarketEvent>,
    /// Keys already queued or delivered.
    seen: HashSet<String>,
}

impl Queue {
    fn offer(&mut self, events: Vec<MarketEvent>) {
        for e in events {
            let Some(k) = key(&e) else { continue };
            if self.seen.insert(k.clone()) {
                self.pending.insert((e.ts(), k), e);
            }
        }
    }

    /// Every queued event known by `ts`, oldest first, each stamped with
    /// its own time or `last` (the previous event's time) if later.
    fn release(&mut self, ts: Timestamp, last: Option<Timestamp>) -> Vec<MarketEvent> {
        let mut out = Vec::new();
        while let Some(entry) = self.pending.first_entry() {
            if entry.key().0 > ts {
                break;
            }
            let e = entry.remove();
            out.push(match last {
                Some(l) => known_by(e, l),
                None => e,
            });
        }
        out
    }
}

/// A run's feed with safety events merged in ([module docs](self)).
pub(crate) struct GuardFeed {
    inner: Box<dyn MarketData>,
    rx: mpsc::UnboundedReceiver<Vec<MarketEvent>>,
    queue: Queue,
    ready: VecDeque<MarketEvent>,
    last: Option<Timestamp>,
}

impl GuardFeed {
    fn new(inner: Box<dyn MarketData>, rx: mpsc::UnboundedReceiver<Vec<MarketEvent>>) -> Self {
        Self {
            inner,
            rx,
            queue: Queue::default(),
            ready: VecDeque::new(),
            last: None,
        }
    }
}

#[async_trait]
impl MarketData for GuardFeed {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        if let Some(e) = self.ready.pop_front() {
            return Ok(Some(e));
        }
        let Some(event) = self.inner.next().await? else {
            return Ok(None);
        };
        while let Ok(batch) = self.rx.try_recv() {
            self.queue.offer(batch);
        }
        let ts = event.ts();
        let released = self.queue.release(ts, self.last);
        if self.last.is_none() && !released.is_empty() {
            tracing::info!(
                events = released.len(),
                "filing / depeg history handed to the engine"
            );
        }
        self.ready.extend(released);
        self.ready.push_back(event);
        self.last = Some(ts);
        Ok(self.ready.pop_front())
    }
}

/// Refreshes `source` every period and hands the feed its cached events;
/// ends when the feed is gone. Failures warn once per streak.
async fn poll(source: Arc<dyn GuardSource>, tx: mpsc::UnboundedSender<Vec<MarketEvent>>) {
    let mut failing = 0u32;
    loop {
        match source.refresh().await {
            Ok(()) => {
                if failing > 0 {
                    tracing::info!(
                        source = source.name(),
                        failures = failing,
                        "download recovered"
                    );
                }
                failing = 0;
            }
            Err(e) => {
                if failing == 0 {
                    tracing::warn!(source = source.name(), error = %format!("{e:#}"), "download failed; keeping the cache");
                } else {
                    tracing::debug!(source = source.name(), error = %format!("{e:#}"), "download failed again");
                }
                failing += 1;
            }
        }
        match source.cached() {
            Ok(events) => {
                if tx.send(events).is_err() {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!(source = source.name(), error = %format!("{e:#}"), "cache unreadable")
            }
        }
        let due = std::time::Instant::now() + source.every();
        let wall_due = std::time::SystemTime::now() + source.every();
        loop {
            if tx.is_closed() {
                return;
            }
            let now = std::time::Instant::now();
            if now >= due || std::time::SystemTime::now() >= wall_due {
                break;
            }
            tokio::time::sleep(NAP.min(due - now)).await;
        }
    }
}

/// The sources `cfg` asks for (`[filings]`, `[depeg]`); none when both
/// are empty. Filings without env `SEC_USER_AGENT` replay the cache only,
/// with one warning.
pub(crate) fn sources(cfg: &crate::config::Config) -> anyhow::Result<Vec<Arc<dyn GuardSource>>> {
    let mut out: Vec<Arc<dyn GuardSource>> = Vec::new();
    let symbols = cfg.filings.checked(&cfg.whitelist)?;
    if !symbols.is_empty() {
        let sec = crate::filings::SecClient::from_env(crate::filings::Hosts::default())?;
        if sec.is_none() {
            tracing::warn!(
                var = crate::filings::UA_VAR,
                "SEC filings: no User-Agent set; the cache alone gates (nothing new is downloaded)"
            );
        }
        out.push(Arc::new(crate::filings::Source {
            symbols,
            data_dir: cfg.filings.data_dir.clone(),
            every: Duration::from_secs(cfg.filings.poll_minutes.saturating_mul(60)),
            sec,
        }));
    }
    let (assets, rule) = cfg.depeg.checked()?;
    if !assets.is_empty() {
        out.push(Arc::new(crate::depeg::Source {
            assets,
            rule,
            data_dir: cfg.depeg.data_dir.clone(),
            every: Duration::from_secs(cfg.depeg.poll_minutes.saturating_mul(60)),
            base: crate::depeg::BITSTAMP.to_owned(),
        }));
    }
    Ok(out)
}

/// `provider` with the configured safety sources merged into its feed;
/// broker and instruments are the provider's own. Without sources it is
/// the provider unchanged.
pub(crate) struct WithGuards<'a, P: ?Sized> {
    inner: &'a P,
    sources: Vec<Arc<dyn GuardSource>>,
}

impl<'a, P: ?Sized> WithGuards<'a, P> {
    pub(crate) fn new(inner: &'a P, sources: Vec<Arc<dyn GuardSource>>) -> Self {
        Self { inner, sources }
    }
}

#[async_trait]
impl<P: Provider + ?Sized> Provider for WithGuards<'_, P> {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn asset_classes(&self) -> &[AssetClass] {
        self.inner.asset_classes()
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let feed = self.inner.market_data().await?;
        if self.sources.is_empty() {
            return Ok(feed);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let mut feed = GuardFeed::new(feed, rx);
        for s in &self.sources {
            match s.cached() {
                Ok(events) => feed.queue.offer(events),
                Err(e) => {
                    tracing::warn!(source = s.name(), error = %format!("{e:#}"), "cache unreadable")
                }
            }
            tokio::spawn(poll(s.clone(), tx.clone()));
        }
        Ok(Box::new(feed))
    }

    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        self.inner.broker().await
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        self.inner.resolve(query).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Asset, Filing, FilingSpec, Price};
    use rust_decimal_macros::dec;

    const HOUR: i64 = 3_600_000;

    /// A feed of bare session events at the given times.
    struct Times(VecDeque<i64>);

    #[async_trait]
    impl MarketData for Times {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front().map(|t| MarketEvent::SessionOpen {
                venue: "alpaca".parse().unwrap(),
                ts: Timestamp::from_millis(t),
            }))
        }
    }

    pub(crate) fn filing(n: u32, known: i64) -> MarketEvent {
        MarketEvent::Filing(
            Filing::new(FilingSpec {
                instrument: "alpaca:ACME".parse().unwrap(),
                form: "8-K".into(),
                items: vec!["1.03".into()],
                accession: format!("0000000001-23-{n:06}"),
                accepted_at: Timestamp::from_millis(known),
                known_at: Timestamp::from_millis(known),
            })
            .unwrap(),
        )
    }

    fn depeg(depegged: bool, ts: i64) -> MarketEvent {
        MarketEvent::Depeg {
            asset: Asset::new("USDC").unwrap(),
            depegged,
            price: Price::new(dec!(0.9)),
            ts: Timestamp::from_millis(ts),
        }
    }

    /// (kind, stamped at) of what came out.
    fn seen(e: &MarketEvent) -> (&'static str, i64) {
        let kind = match e {
            MarketEvent::Filing(_) => "filing",
            MarketEvent::Depeg { .. } => "depeg",
            _ => "market",
        };
        (kind, e.ts().as_millis())
    }

    async fn drain(feed: &mut GuardFeed) -> Vec<(&'static str, i64)> {
        let mut out = Vec::new();
        while let Some(e) = feed.next().await.unwrap() {
            out.push(seen(&e));
        }
        out
    }

    /// A filing known at 2h goes out before the first event at or after
    /// it (2h itself: ties go to the filing, as in the backtest's sorted
    /// merge), stamped 2h; the cache's older events all go out before the
    /// first event, at their own times.
    #[tokio::test]
    async fn events_go_out_with_the_first_market_event_at_or_after_their_time() {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(vec![
            filing(2, 2 * HOUR),
            depeg(true, 0),
            filing(1, HOUR / 2),
        ])
        .unwrap();
        let mut feed = GuardFeed::new(Box::new(Times([HOUR, 2 * HOUR, 3 * HOUR].into())), rx);
        assert_eq!(
            drain(&mut feed).await,
            vec![
                ("depeg", 0),
                ("filing", HOUR / 2),
                ("market", HOUR),
                ("filing", 2 * HOUR),
                ("market", 2 * HOUR),
                ("market", 3 * HOUR),
            ]
        );
    }

    /// Learned late (sent after the 1h and 2h events passed its 1h time):
    /// out before the next event, stamped with the previous event's time;
    /// sent again, nothing.
    #[tokio::test]
    async fn late_events_carry_the_previous_event_time_and_repeats_are_dropped() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut feed = GuardFeed::new(
            Box::new(Times([HOUR, 2 * HOUR, 3 * HOUR, 4 * HOUR].into())),
            rx,
        );
        assert_eq!(seen(&feed.next().await.unwrap().unwrap()), ("market", HOUR));
        assert_eq!(
            seen(&feed.next().await.unwrap().unwrap()),
            ("market", 2 * HOUR)
        );
        tx.send(vec![depeg(true, HOUR)]).unwrap();
        assert_eq!(
            seen(&feed.next().await.unwrap().unwrap()),
            ("depeg", 2 * HOUR)
        );
        assert_eq!(
            seen(&feed.next().await.unwrap().unwrap()),
            ("market", 3 * HOUR)
        );
        tx.send(vec![depeg(true, HOUR)]).unwrap();
        assert_eq!(drain(&mut feed).await, vec![("market", 4 * HOUR)]);
    }

    /// Parity with the backtest (invariant 3): the same caches replayed as
    /// `backtest --filings --depeg` does and through the live wrapper (SEC
    /// without a `User-Agent`, Bitstamp unreachable: the caches alone) show
    /// the strategy the same filings and peg state at every bar, and the
    /// engine refuses the same buys. Not vacuous: 1.03 known at 2h15,
    /// USDT off from 4h10 to 6h10 (0.9 at the bars opening 2h and 3h, 1.0
    /// from 4h: the second in-peg close is the 5h bar's, known 6h10).
    #[tokio::test]
    async fn the_engine_sees_what_the_backtest_replays() {
        use backtest::{BacktestProvider, PaperConfig};
        use bot_core::{
            AssetClass, Candle, CandleSpec, InstrumentId, InstrumentSpec, Interval, Notional, Qty,
            Side, Signal, Size,
        };
        use engine::EngineConfig;
        use strategy::{Context, Params, Strategy};

        type Seen = (i64, usize, bool);
        #[derive(Default)]
        struct Reads(Vec<Seen>);
        impl Strategy for Reads {
            fn name(&self) -> &str {
                "reads"
            }
            fn on_candle(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
                self.0.push((
                    c.close_time.as_millis(),
                    ctx.filings(&c.instrument).len(),
                    ctx.quote_depegged(&c.instrument),
                ));
                vec![Signal::Submit {
                    instrument: c.instrument.clone(),
                    side: Side::Buy,
                    size: Size::Base(Qty::new(dec!(0.1))),
                    kind: bot_core::OrderKind::Market,
                }]
            }
        }

        let dir = crate::filings::tests::temp("live-parity");
        let id: InstrumentId = "alpaca:ACME".parse().unwrap();
        std::fs::create_dir_all(dir.join("filings").join("sec")).unwrap();
        std::fs::write(
            dir.join("filings").join("sec").join("ACME.json"),
            format!(
                r#"{{"ticker":"ACME","cik":1,"filings":[
                {{"accession":"0000000001-70-000001","form":"8-K","items":["2.02"],"accepted_at":{}}},
                {{"accession":"0000000001-70-000002","form":"8-K","items":["1.03"],"accepted_at":{}}}]}}"#,
                HOUR / 2,
                2 * HOUR
            ),
        )
        .unwrap();
        let mut csv = String::from("open_ms,close\n");
        for h in 0..12i64 {
            let c = if (2..4).contains(&h) { "0.9" } else { "1.0" };
            csv.push_str(&format!("{},{c}\n", h * HOUR));
        }
        std::fs::create_dir_all(dir.join("depeg").join("bitstamp")).unwrap();
        std::fs::write(
            dir.join("depeg").join("bitstamp").join("USDTUSD-1h.csv"),
            csv,
        )
        .unwrap();

        let instrument = Instrument::new(InstrumentSpec {
            id: id.clone(),
            class: AssetClass::Spot,
            base: Asset::new("ACME").unwrap(),
            quote: Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.01)),
            min_qty: Qty::new(dec!(0.01)),
            min_notional: Notional::new(dec!(1)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap();
        let bars: Vec<Candle> = (0..10)
            .map(|i: i64| {
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i * HOUR),
                    close_time: Timestamp::from_millis((i + 1) * HOUR - 1),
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
        let provider = || {
            BacktestProvider::new(
                vec![instrument.clone()],
                bars.clone(),
                PaperConfig {
                    fees: exchange::paper::RateFee::new(
                        dec!(0),
                        dec!(0),
                        exchange::paper::FeeAsset::Quote,
                    )
                    .unwrap(),
                    slippage: exchange::paper::BpsSlippage::new(dec!(0)).unwrap(),
                    initial_cash: Notional::new(dec!(100000)),
                },
            )
        };
        let config = EngineConfig {
            whitelist: vec![id.clone()],
            history_len: 4,
            ..Default::default()
        };
        let usdt = vec![Asset::new("USDT").unwrap()];
        let rule = crate::depeg::Rule::default();

        let (mut events, _) = crate::filings::events(&dir, std::slice::from_ref(&id)).unwrap();
        events.extend(crate::depeg::events(&dir, &usdt, rule).unwrap().0);
        let replayed = provider().with_events(events);
        let mut a = Reads::default();
        let ra = engine::run(&replayed, &mut a, Params::default(), &config)
            .await
            .unwrap();

        let plain = provider();
        let live = WithGuards::new(
            &plain,
            vec![
                Arc::new(crate::filings::Source {
                    symbols: vec![id.clone()],
                    data_dir: dir.clone(),
                    every: Duration::from_secs(3600),
                    sec: None,
                }),
                Arc::new(crate::depeg::Source {
                    assets: usdt.clone(),
                    rule,
                    data_dir: dir.clone(),
                    every: Duration::from_secs(3600),
                    base: "http://127.0.0.1:9".into(),
                }),
            ],
        );
        let mut b = Reads::default();
        let rb = engine::run(&live, &mut b, Params::default(), &config)
            .await
            .unwrap();

        assert_eq!(a.0, b.0);
        assert_eq!(ra.rejections, rb.rejections);
        assert_eq!(ra.fills, rb.fills);
        let h = |n: i64| n * HOUR - 1;
        assert_eq!(
            a.0,
            vec![
                (h(1), 1, false),
                (h(2), 1, false),
                (h(3), 2, false),
                (h(4), 2, false),
                (h(5), 2, true),
                (h(6), 2, true),
                (h(7), 2, false),
                (h(8), 2, false),
                (h(9), 2, false),
                (h(10), 2, false),
            ]
        );
        // Bought at the first two bars only: from 2h15 the 1.03 refuses.
        assert_eq!(ra.fills.len(), 2);
        assert_eq!(ra.rejections.len(), 8);
    }

    /// `[depeg] exit_to` in a live run (cache through `WithGuards`) does
    /// what the backtest does: 1000 USDT, buy 1 BTC at the first bar
    /// (filled at 100: 900 left); USDT off its peg from bar 3's known
    /// time (4h10) → BTC sold at 100 (1000), then 1000 USDC bought at 1
    /// with all of it.
    #[tokio::test]
    async fn the_depeg_exit_into_another_stable_matches_the_backtest() {
        use backtest::{BacktestProvider, PaperConfig};
        use bot_core::{
            AssetClass, Candle, CandleSpec, InstrumentId, InstrumentSpec, Interval, Notional, Qty,
            Side, Signal, Size,
        };
        use engine::{DepegGate, EngineConfig};
        use strategy::{Context, Params, Strategy};

        struct BuyOnce(bool);
        impl Strategy for BuyOnce {
            fn name(&self) -> &str {
                "buy_once"
            }
            fn on_candle(&mut self, _: &mut Context, c: &Candle) -> Vec<Signal> {
                if self.0 || c.instrument.symbol().as_str() != "BTCUSDT" {
                    return vec![];
                }
                self.0 = true;
                vec![Signal::Submit {
                    instrument: c.instrument.clone(),
                    side: Side::Buy,
                    size: Size::Base(Qty::new(dec!(1))),
                    kind: bot_core::OrderKind::Market,
                }]
            }
        }

        let dir = crate::filings::tests::temp("live-parity-exit-to");
        let mut csv = String::from("open_ms,close\n");
        for h in 0..12i64 {
            let c = if (2..4).contains(&h) { "0.9" } else { "1.0" };
            csv.push_str(&format!("{},{c}\n", h * HOUR));
        }
        std::fs::create_dir_all(dir.join("depeg").join("bitstamp")).unwrap();
        std::fs::write(
            dir.join("depeg").join("bitstamp").join("USDTUSD-1h.csv"),
            csv,
        )
        .unwrap();

        let spot = |symbol: &str, base: &str, tick, lot| {
            Instrument::new(InstrumentSpec {
                id: format!("binance:{symbol}").parse().unwrap(),
                class: AssetClass::Spot,
                base: Asset::new(base).unwrap(),
                quote: Asset::new("USDT").unwrap(),
                tick_size: Price::new(tick),
                lot_size: Qty::new(lot),
                min_qty: Qty::new(lot),
                min_notional: Notional::new(dec!(5)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap()
        };
        let btc = spot("BTCUSDT", "BTC", dec!(0.01), dec!(0.0001));
        let usdc = spot("USDCUSDT", "USDC", dec!(0.0001), dec!(0.1));
        let bar = |id: &InstrumentId, i: i64, p: Price| {
            Candle::new(CandleSpec {
                instrument: id.clone(),
                interval: Interval::H1,
                open_time: Timestamp::from_millis(i * HOUR),
                close_time: Timestamp::from_millis((i + 1) * HOUR - 1),
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Qty::new(dec!(1)),
                quote_volume: Notional::new(p.get()),
            })
            .unwrap()
        };
        let bars: Vec<Candle> = (0..10)
            .flat_map(|i| {
                [
                    bar(&btc.id, i, Price::new(dec!(100))),
                    bar(&usdc.id, i, Price::new(dec!(1))),
                ]
            })
            .collect();
        let provider = || {
            BacktestProvider::new(
                vec![btc.clone(), usdc.clone()],
                bars.clone(),
                PaperConfig {
                    fees: exchange::paper::RateFee::new(
                        dec!(0),
                        dec!(0),
                        exchange::paper::FeeAsset::Quote,
                    )
                    .unwrap(),
                    slippage: exchange::paper::BpsSlippage::new(dec!(0)).unwrap(),
                    initial_cash: Notional::new(dec!(1000)),
                },
            )
        };
        let config = EngineConfig {
            whitelist: vec![btc.id.clone(), usdc.id.clone()],
            history_len: 4,
            depeg: DepegGate {
                refuse: true,
                exit: true,
                exit_to: Some(usdc.id.clone()),
            },
            ..Default::default()
        };
        let usdt = vec![Asset::new("USDT").unwrap()];
        let rule = crate::depeg::Rule::default();

        let replayed = provider().with_events(crate::depeg::events(&dir, &usdt, rule).unwrap().0);
        let ra = engine::run(&replayed, &mut BuyOnce(false), Params::default(), &config)
            .await
            .unwrap();
        let plain = provider();
        let live = WithGuards::new(
            &plain,
            vec![Arc::new(crate::depeg::Source {
                assets: usdt.clone(),
                rule,
                data_dir: dir.clone(),
                every: Duration::from_secs(3600),
                base: "http://127.0.0.1:9".into(),
            })],
        );
        let rb = engine::run(&live, &mut BuyOnce(false), Params::default(), &config)
            .await
            .unwrap();

        assert_eq!(ra.fills, rb.fills);
        assert_eq!(ra.rejections, rb.rejections);
        assert_eq!(ra.depegs, rb.depegs);
        let seen: Vec<_> = ra
            .fills
            .iter()
            .map(|f| {
                (
                    f.instrument.symbol().to_string(),
                    f.side,
                    f.qty.get(),
                    f.price.get(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                ("BTCUSDT".to_owned(), Side::Buy, dec!(1), dec!(100)),
                ("BTCUSDT".to_owned(), Side::Sell, dec!(1), dec!(100)),
                ("USDCUSDT".to_owned(), Side::Buy, dec!(1000), dec!(1)),
            ]
        );
        assert_eq!(ra.depegs.len(), 1);
        assert_eq!(ra.depegs[0].held_at_start, Some(Notional::new(dec!(900))));
    }
}
