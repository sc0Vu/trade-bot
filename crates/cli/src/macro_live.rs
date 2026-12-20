//! Market-wide series in a running bot: what `backtest --indicators`
//! replays from the cache (`crate::macro_data::events`), delivered live.
//!
//! The same lookahead rule holds in both (invariants 2 and 3). A value of
//! day D counts as known at [`macro_data::known_at`] (D + 2 days, 00:00
//! UTC; the weekly stress index D + 7). The
//! backtest puts it in the stream at that time, before a bar closing at
//! the same instant; here it goes out just before the first market event
//! stamped at or after that time, so the strategy sees it at the same
//! decision. A value that turns up later than its known time (a source
//! publishing late, a revision, a failed download retried) goes out before
//! the next event, stamped with the previous event's time (the feed never
//! runs backwards): later than a backtest would see it, never earlier.
//!
//! A background task downloads the configured series every
//! `poll_minutes` into the shared cache (`crate::macro_data::fetch`, as
//! `fetch-macro` does) and hands the feed every cached row; the feed passes
//! on only new or revised ones, and of those released at one event only the
//! newest `history_len` days per series (the most the strategy's context
//! keeps: the rest it would drop at once). The cache is read once before
//! the first event, so a restart sees the same history as the backtest. A failed download is a warning:
//! the strategy keeps the values it has and checks their age, as it must
//! in a backtest whose data ends.

use crate::macro_data::{self, Indicator, Sources};
use async_trait::async_trait;
use bot_core::{
    AssetClass, Decimal, IndicatorSpec, IndicatorValue, Instrument, MarketEvent, SeriesId,
    Timestamp,
};
use exchange::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

const DAY_MS: i64 = 86_400_000;
/// Longest single sleep of the poller: a timer over the whole interval
/// stalls while a laptop sleeps; short naps re-check the wall clock.
const NAP: Duration = Duration::from_secs(30);

/// Rows of one series: (day, value), oldest first.
type Batch = (SeriesId, Vec<(Timestamp, Decimal)>);

/// What a run fetches: [`crate::config::IndicatorsSection`], checked.
#[derive(Clone, Debug)]
pub(crate) struct Setup {
    pub(crate) series: Vec<Indicator>,
    pub(crate) every: Duration,
    pub(crate) data_dir: PathBuf,
    /// Days per series the strategy's context keeps (`history_len`).
    pub(crate) keep: usize,
    pub(crate) sources: Sources,
}

impl Setup {
    /// From the config; `None` when no series is configured (the run
    /// fetches nothing).
    pub(crate) fn from_config(cfg: &crate::config::Config) -> anyhow::Result<Option<Self>> {
        let series = cfg.indicators.checked()?;
        if series.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            series,
            every: Duration::from_secs(cfg.indicators.poll_minutes.saturating_mul(60)),
            data_dir: cfg.indicators.data_dir.clone(),
            keep: cfg.engine.history_len,
            sources: Sources::default(),
        }))
    }
}

/// Values not yet delivered, released in known-time order.
struct Queue {
    /// Values per series the strategy's context keeps (`history_len`):
    /// of one release, older days than that would be dropped by the
    /// context at once, so they never go out (a restart hands over the
    /// whole cache before the first event).
    keep: usize,
    /// (known at, series, day) → value.
    pending: BTreeMap<(Timestamp, SeriesId, Timestamp), Decimal>,
    /// What the strategy has, per (series, day).
    delivered: HashMap<(SeriesId, Timestamp), Decimal>,
}

impl Queue {
    /// Queues `value` of `series` for `day` unless the strategy already
    /// has exactly it (a re-download); a changed value is a revision.
    fn offer(&mut self, series: &SeriesId, day: Timestamp, value: Decimal) {
        if self.delivered.get(&(series.clone(), day)) == Some(&value) {
            return;
        }
        // Every series a run polls is an `Indicator` (its key is the id).
        let known = match Indicator::from_key(&series.to_string()) {
            Some(ind) => macro_data::known_at(ind, day),
            None => Timestamp::from_millis(day.as_millis() + macro_data::KNOWN_AFTER_DAYS * DAY_MS),
        };
        self.pending.insert((known, series.clone(), day), value);
    }

    fn new(keep: usize) -> Self {
        Self {
            keep,
            pending: BTreeMap::new(),
            delivered: HashMap::new(),
        }
    }

    /// Every queued value known by `ts`, oldest known first, each stamped
    /// with its known time or `last` (the previous event's time) if later;
    /// per series only the newest `keep` days of them (the rest count as
    /// delivered: the context would have dropped them).
    fn release(
        &mut self,
        ts: Timestamp,
        last: Option<Timestamp>,
    ) -> Result<Vec<IndicatorValue>, ExchangeError> {
        let mut out = Vec::new();
        while let Some(entry) = self.pending.first_entry() {
            let (known, series, day) = entry.key().clone();
            if known > ts {
                break;
            }
            let value = entry.remove();
            let known_at = last.map_or(known, |l| l.max(known));
            out.push(
                IndicatorValue::new(IndicatorSpec {
                    series: series.clone(),
                    day,
                    value,
                    known_at,
                })
                .map_err(|e| ExchangeError::Feed(format!("indicator {series}: {e}")))?,
            );
            self.delivered.insert((series, day), value);
        }
        let mut newest: HashMap<&SeriesId, Vec<Timestamp>> = HashMap::new();
        for v in &out {
            newest.entry(&v.series).or_default().push(v.day);
        }
        let floor: HashMap<SeriesId, Timestamp> = newest
            .into_iter()
            .filter(|(_, days)| days.len() > self.keep)
            .map(|(series, mut days)| {
                days.sort_unstable_by(|a, b| b.cmp(a));
                days.dedup();
                let k = self.keep.max(1).min(days.len());
                (series.clone(), days[k - 1])
            })
            .collect();
        out.retain(|v| floor.get(&v.series).is_none_or(|f| v.day >= *f));
        Ok(out)
    }
}

/// A run's feed with the series merged in ([module docs](self)).
pub(crate) struct IndicatorFeed {
    inner: Box<dyn MarketData>,
    rx: mpsc::UnboundedReceiver<Batch>,
    queue: Queue,
    ready: VecDeque<MarketEvent>,
    last: Option<Timestamp>,
}

impl IndicatorFeed {
    fn new(inner: Box<dyn MarketData>, rx: mpsc::UnboundedReceiver<Batch>, keep: usize) -> Self {
        Self {
            inner,
            rx,
            queue: Queue::new(keep),
            ready: VecDeque::new(),
            last: None,
        }
    }

    fn take(&mut self, (series, rows): Batch) {
        for (day, value) in rows {
            self.queue.offer(&series, day, value);
        }
    }
}

#[async_trait]
impl MarketData for IndicatorFeed {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        if let Some(e) = self.ready.pop_front() {
            return Ok(Some(e));
        }
        let Some(event) = self.inner.next().await? else {
            return Ok(None);
        };
        // Whatever arrived while the inner feed waited counts for this
        // event: its rows describe days before it.
        while let Ok(batch) = self.rx.try_recv() {
            self.take(batch);
        }
        let ts = event.ts();
        let released = self.queue.release(ts, self.last)?;
        if self.last.is_none() {
            tracing::info!(
                values = released.len(),
                "indicator history handed to the strategy"
            );
        }
        // One info line per live batch; each value (and anything released
        // during warm-up, ~2 per series per bar replayed) only at debug, so
        // a restart doesn't add hundreds of lines to the log file.
        if self.last.is_some() && !released.is_empty() && !matches!(event, MarketEvent::Backfill(_))
        {
            let newest = released
                .iter()
                .map(|v| v.day)
                .max()
                .map(crate::date::format);
            tracing::info!(values = released.len(), newest_day = ?newest, "indicator values released");
        }
        for v in released {
            tracing::debug!(series = %v.series, day = %crate::date::format(v.day), value = %v.value, "indicator value");
            self.ready.push_back(MarketEvent::Indicator(v));
        }
        self.ready.push_back(event);
        self.last = Some(ts);
        Ok(self.ready.pop_front())
    }
}

/// Every cached row of `ind`, oldest first (empty when nothing is cached).
fn cached(data_dir: &Path, ind: Indicator) -> anyhow::Result<Batch> {
    let rows = macro_data::read_cache(data_dir, ind)?;
    let mut out = Vec::with_capacity(rows.len());
    for (d, v) in rows {
        out.push((crate::date::parse(&d)?, v));
    }
    Ok((SeriesId::new(ind.key())?, out))
}

/// Downloads every series of `setup` each `every`, then hands the feed
/// their cached rows; ends when the feed is gone. Failures are warnings.
async fn poll(setup: Setup, tx: mpsc::UnboundedSender<Batch>) {
    let http = match macro_data::client() {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "indicators: no HTTP client; cache only");
            return;
        }
    };
    loop {
        for ind in &setup.series {
            if let Err(e) = macro_data::fetch(&http, &setup.sources, &setup.data_dir, *ind).await {
                tracing::warn!(series = ind.key(), error = %format!("{e:#}"), "indicator download failed");
            }
            match cached(&setup.data_dir, *ind) {
                Ok(batch) => {
                    if tx.send(batch).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    tracing::warn!(series = ind.key(), error = %format!("{e:#}"), "indicator cache unreadable")
                }
            }
        }
        let due = std::time::Instant::now() + setup.every;
        let wall_due = std::time::SystemTime::now() + setup.every;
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

/// `provider` with the configured series merged into its feed; the rest
/// (broker, instruments) is the provider's own. Without a setup it is the
/// provider unchanged.
pub(crate) struct WithIndicators<'a, P: ?Sized> {
    inner: &'a P,
    setup: Option<Setup>,
}

impl<'a, P: ?Sized> WithIndicators<'a, P> {
    pub(crate) fn new(inner: &'a P, setup: Option<Setup>) -> Self {
        Self { inner, setup }
    }
}

#[async_trait]
impl<P: Provider + ?Sized> Provider for WithIndicators<'_, P> {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn asset_classes(&self) -> &[AssetClass] {
        self.inner.asset_classes()
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let feed = self.inner.market_data().await?;
        let Some(setup) = &self.setup else {
            return Ok(feed);
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let mut feed = IndicatorFeed::new(feed, rx, setup.keep);
        for ind in &setup.series {
            match cached(&setup.data_dir, *ind) {
                Ok(batch) => {
                    if batch.1.is_empty() {
                        tracing::warn!(
                            series = ind.key(),
                            "no indicator cached yet; waiting for the first download"
                        );
                    }
                    feed.take(batch);
                }
                Err(e) => {
                    tracing::warn!(series = ind.key(), error = %format!("{e:#}"), "indicator cache unreadable")
                }
            }
        }
        tokio::spawn(poll(setup.clone(), tx));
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
    use rust_decimal_macros::dec;

    const HOUR: i64 = 3_600_000;

    /// A feed of bare session events at the given times.
    struct Times(VecDeque<i64>);

    #[async_trait]
    impl MarketData for Times {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front().map(|t| MarketEvent::SessionOpen {
                venue: "binance".parse().unwrap(),
                ts: Timestamp::from_millis(t),
            }))
        }
    }

    fn vix() -> SeriesId {
        "vix".parse().unwrap()
    }

    fn day(n: i64) -> Timestamp {
        Timestamp::from_millis(n * DAY_MS)
    }

    /// (series, day, value, stamped at) of an indicator; `None` for a
    /// market event, with its time.
    fn seen(e: &MarketEvent) -> (Option<(String, i64, Decimal)>, i64) {
        match e {
            MarketEvent::Indicator(v) => (
                Some((v.series.to_string(), v.day.as_millis() / DAY_MS, v.value)),
                v.known_at.as_millis(),
            ),
            other => (None, other.ts().as_millis()),
        }
    }

    async fn drain(feed: &mut IndicatorFeed) -> Vec<(Option<(String, i64, Decimal)>, i64)> {
        let mut out = Vec::new();
        while let Some(e) = feed.next().await.unwrap() {
            out.push(seen(&e));
        }
        out
    }

    /// Day 10's value is known at day 12 00:00: it goes out just before
    /// the first event at or after that (the 00:00 one: ties go to the
    /// indicator, as in the backtest's merge), stamped with its known
    /// time; day 11's waits for day 13. Same as the backtest replay.
    #[tokio::test]
    async fn a_value_goes_out_with_the_first_event_at_or_after_its_known_time() {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send((vix(), vec![(day(10), dec!(21.5)), (day(11), dec!(23))]))
            .unwrap();
        let times = [
            12 * DAY_MS - HOUR,
            12 * DAY_MS,
            12 * DAY_MS + HOUR,
            13 * DAY_MS + HOUR,
        ];
        let mut feed = IndicatorFeed::new(Box::new(Times(times.into())), rx, 10);
        assert_eq!(
            drain(&mut feed).await,
            vec![
                (None, 12 * DAY_MS - HOUR),
                (Some(("vix".into(), 10, dec!(21.5))), 12 * DAY_MS),
                (None, 12 * DAY_MS),
                (None, 12 * DAY_MS + HOUR),
                (Some(("vix".into(), 11, dec!(23))), 13 * DAY_MS),
                (None, 13 * DAY_MS + HOUR),
            ]
        );
    }

    /// A value downloaded after its known time (here: sent once two events
    /// have passed it) goes out before the next event, stamped with the
    /// previous event's time: the stream never runs backwards. The same
    /// rows sent again change nothing; a revised one goes out again.
    #[tokio::test]
    async fn late_values_carry_the_previous_event_time_and_repeats_are_dropped() {
        let (tx, rx) = mpsc::unbounded_channel();
        let t0 = 20 * DAY_MS;
        let mut feed = IndicatorFeed::new(
            Box::new(Times([t0, t0 + HOUR, t0 + 2 * HOUR, t0 + 3 * HOUR].into())),
            rx,
            10,
        );
        assert_eq!(seen(&feed.next().await.unwrap().unwrap()), (None, t0));
        tx.send((vix(), vec![(day(10), dec!(30))])).unwrap();
        assert_eq!(
            seen(&feed.next().await.unwrap().unwrap()),
            (Some(("vix".into(), 10, dec!(30))), t0)
        );
        assert_eq!(
            seen(&feed.next().await.unwrap().unwrap()),
            (None, t0 + HOUR)
        );
        tx.send((vix(), vec![(day(10), dec!(30))])).unwrap();
        assert_eq!(
            seen(&feed.next().await.unwrap().unwrap()),
            (None, t0 + 2 * HOUR)
        );
        tx.send((vix(), vec![(day(10), dec!(29.5))])).unwrap();
        assert_eq!(
            drain(&mut feed).await,
            vec![
                (Some(("vix".into(), 10, dec!(29.5))), t0 + 2 * HOUR),
                (None, t0 + 3 * HOUR),
            ]
        );
    }

    /// A run releases the weekly stress index by the backtest's rule:
    /// day 1's value not at day 7, at day 8 (vix: day 3). Days counted
    /// from 2023-01-01, after the index's launch (2022-11-10).
    #[test]
    fn the_weekly_stress_index_waits_a_week_live_too() {
        let base = crate::date::parse("2023-01-01").unwrap().as_millis() / DAY_MS;
        let on = |d: i64| Timestamp::from_millis((base + d) * DAY_MS);
        let mut q = Queue::new(5);
        q.offer(&"stlfsi".parse().unwrap(), on(1), dec!(0.5));
        q.offer(&vix(), on(1), dec!(20));
        let at = on;
        let got = q.release(at(7), None).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].series.to_string(), "vix");
        let got = q.release(at(8), None).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].series.to_string(), "stlfsi");
    }

    /// One release carrying more days of a series than the context keeps
    /// sends only the newest `keep` of them; the dropped ones count as
    /// delivered (re-sent, they stay out).
    #[test]
    fn a_release_sends_only_the_newest_days_the_context_keeps() {
        let mut q = Queue::new(2);
        for (d, v) in [(1, dec!(10)), (2, dec!(11)), (3, dec!(12))] {
            q.offer(&vix(), day(d), v);
        }
        q.offer(&"sp500".parse().unwrap(), day(3), dec!(7000));
        let out = q.release(Timestamp::from_millis(5 * DAY_MS), None).unwrap();
        let got: Vec<(String, i64)> = out
            .iter()
            .map(|v| (v.series.to_string(), v.day.as_millis() / DAY_MS))
            .collect();
        assert_eq!(
            got,
            vec![("vix".into(), 2), ("sp500".into(), 3), ("vix".into(), 3)]
        );
        q.offer(&vix(), day(1), dec!(10));
        assert!(
            q.release(Timestamp::from_millis(6 * DAY_MS), None)
                .unwrap()
                .is_empty()
        );
    }

    /// The cache read hands over every row, oldest first.
    #[test]
    fn cached_reads_every_row() {
        let dir = macro_data::tests::temp("live-cached");
        macro_data::merge(
            &dir,
            Indicator::Vix,
            vec![
                ("2026-12-01".into(), dec!(20)),
                ("2026-12-02".into(), dec!(21)),
                ("2026-12-03".into(), dec!(22)),
            ],
        )
        .unwrap();
        let (series, rows) = cached(&dir, Indicator::Vix).unwrap();
        assert_eq!(series, vix());
        let d = |s: &str| crate::date::parse(s).unwrap();
        assert_eq!(
            rows,
            vec![
                (d("2026-12-01"), dec!(20)),
                (d("2026-12-02"), dec!(21)),
                (d("2026-12-03"), dec!(22))
            ]
        );
        assert!(cached(&dir, Indicator::Sp500).unwrap().1.is_empty());
    }

    /// Parity with the backtest (invariant 3): the same cache, once
    /// replayed as `backtest --indicators` does and once through the live
    /// wrapper (its downloads failing: the cache alone), shows the
    /// strategy the same series history at every bar. `history_len` 4 <
    /// the 14 cached rows, so the live side's trimming is covered too.
    #[tokio::test]
    async fn the_strategy_sees_what_the_backtest_replays() {
        use backtest::{BacktestProvider, PaperConfig};
        use bot_core::Signal;
        use bot_core::{
            Asset, Candle, CandleSpec, InstrumentId, InstrumentSpec, Interval, Notional, Price, Qty,
        };
        use engine::EngineConfig;
        use strategy::{Context, Params, Strategy};

        #[derive(Default)]
        struct Reads(Vec<(i64, Vec<(i64, Decimal)>)>);
        impl Strategy for Reads {
            fn name(&self) -> &str {
                "reads"
            }
            fn on_candle(&mut self, ctx: &mut Context, c: &Candle) -> Vec<Signal> {
                let seen = ctx
                    .indicator_history(&vix())
                    .map(|v| (v.day.as_millis() / DAY_MS, v.value))
                    .collect();
                self.0.push((c.close_time.as_millis(), seen));
                Vec::new()
            }
        }

        let dir = macro_data::tests::temp("live-parity");
        let rows = (-5..9)
            .map(|d: i64| {
                let t = crate::date::format(day(d));
                (t[..10].to_owned(), Decimal::from(15 + d.rem_euclid(4)))
            })
            .collect();
        macro_data::merge(&dir, Indicator::Vix, rows).unwrap();

        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        let instrument = Instrument::new(InstrumentSpec {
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
        .unwrap();
        // 4h bars over days 0..10.
        let bars: Vec<Candle> = (0..60)
            .map(|i: i64| {
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H4,
                    open_time: Timestamp::from_millis(i * 4 * HOUR),
                    close_time: Timestamp::from_millis((i + 1) * 4 * HOUR - 1),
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
        let to = Timestamp::from_millis(10 * DAY_MS);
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
                    initial_cash: Notional::new(dec!(1000)),
                },
            )
        };
        let config = EngineConfig {
            whitelist: vec![id.clone()],
            history_len: 4,
            ..Default::default()
        };

        let (events, _) = macro_data::events(&dir, &["vix".to_owned()], to).unwrap();
        let replayed = provider().with_events(events);
        let mut a = Reads::default();
        engine::run(&replayed, &mut a, Params::default(), &config)
            .await
            .unwrap();

        let plain = provider();
        let live = WithIndicators::new(
            &plain,
            Some(Setup {
                series: vec![Indicator::Vix],
                every: Duration::from_secs(3600),
                data_dir: dir.clone(),
                keep: 4,
                sources: Sources::at("http://127.0.0.1:9"),
            }),
        );
        let mut b = Reads::default();
        engine::run(&live, &mut b, Params::default(), &config)
            .await
            .unwrap();

        assert_eq!(a.0.len(), 60);
        assert_eq!(a.0, b.0);
        // Not vacuous: the first bar (day 0, 04:00) knows days -5..=-2
        // (4 kept), the last (day 10 00:00 − 1 ms) days 4..=7.
        let days = |v: &[(i64, Decimal)]| v.iter().map(|(d, _)| *d).collect::<Vec<_>>();
        assert_eq!(days(&a.0[0].1), vec![-5, -4, -3, -2]);
        assert_eq!(days(&a.0[59].1), vec![4, 5, 6, 7]);
    }
}
