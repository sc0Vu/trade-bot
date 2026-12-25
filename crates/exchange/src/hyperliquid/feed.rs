//! Hyperliquid's closed candles as a live feed, by polling REST.
//!
//! Hyperliquid's `candle` WebSocket subscription pushes the forming bar on
//! trades with no "closed" flag, and its last push for a bar is not always
//! the bar's final state: on 2026-12-25 a BTC 1m bar's last push held 296
//! trades and close 49560 where the REST bar (the one backtests are fetched
//! with) held 297 and 49559. The REST bar was already final 0.3 s after
//! the boundary (three bars, BTC and ETH). So the feed polls REST, the
//! backtest's own source (invariant 3):
//!
//! - at start, each coin's newest `warmup` closed bars, as `Backfill`;
//! - then [`LAG`] after every bar boundary, each coin's bars since its last
//!   delivered one; each coin's newest new bar is a `Candle` (a decision),
//!   older ones caught up after a gap are `Backfill`; in (close time, id)
//!   order.
//!
//! A coin with no trade in a bar has no REST bar for it until it trades
//! again (Hyperliquid then fills the gap with flat bars at the previous
//! close, volume 0: checked 2026-12-25 on kNEIRO, 79 of 82 minutes). The
//! feed fills such a closed bar itself, flat at the coin's last close,
//! volume 0: the bar Hyperliquid will serve, delivered on time, so a quiet
//! coin neither holds up a multi-coin strategy nor looks stalled. A coin
//! never seen (nothing in its warm-up) gets no filled bar.
//!
//! A bar that turns up after a newer one was delivered can't be delivered
//! without time running backwards: dropped (debug log). A poll that fails
//! is retried (5 s doubling to 60 s, never past the next boundary); failing
//! longer than `max_outage` stops the run. The local clock decides what has
//! closed ([`super::public::CLOCK_SKEW_MS`]): keep it synced.
//!
//! Cost: one `candleSnapshot` per coin per bar (weight 21 for a few bars):
//! 1m bars on 40 coins use ~840 of the 1200 per minute.

use super::HyperliquidClient;
use super::public::{CLOCK_SKEW_MS, now_ms};
use crate::etoro::feed::{poll_target, wait_step};
use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{
    Candle, CandleSpec, InstrumentId, Interval, MarketEvent, Notional, Qty, Symbol, Timestamp,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// After a boundary, how long before the poll: the clock allowance
/// ([`CLOCK_SKEW_MS`], 2 s) plus 1 s (REST was final within 0.3 s).
pub const LAG: Duration = Duration::from_secs(3);
/// Most bars per coin one poll catches up after a gap (sleep, outage);
/// older ones are skipped (the warm-up already covers history).
const CATCH_UP: i64 = 1_000;

/// Where the feed reads closed bars from (the client; a fake in tests).
#[async_trait]
pub trait BarSource: Send + Sync {
    /// Closed bars of `symbol` opening in `[start, end)`, oldest first.
    async fn bars(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError>;
}

#[async_trait]
impl BarSource for Arc<HyperliquidClient> {
    async fn bars(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        self.klines(symbol, interval, start, end).await
    }
}

/// See the module docs.
pub struct HyperliquidFeed {
    source: Box<dyn BarSource>,
    ids: Vec<InstrumentId>,
    interval: Interval,
    warmup: usize,
    max_outage: Duration,
    /// Last bar delivered per coin (its close fills a quiet bar).
    last: HashMap<InstrumentId, Candle>,
    newest: Option<Timestamp>,
    queue: VecDeque<MarketEvent>,
    warmed: bool,
    failing_since: Option<Instant>,
    failures: u32,
    streak: crate::streak::FailureStreak,
}

impl HyperliquidFeed {
    /// `warmup` bars per coin first (the engine's `history_len`); polls
    /// failing for longer than `max_outage` stop the run.
    pub fn new(
        source: Box<dyn BarSource>,
        ids: Vec<InstrumentId>,
        interval: Interval,
        warmup: usize,
        max_outage: Duration,
    ) -> Self {
        Self {
            source,
            ids,
            interval,
            warmup,
            max_outage,
            last: HashMap::new(),
            newest: None,
            queue: VecDeque::new(),
            warmed: false,
            failing_since: None,
            failures: 0,
            streak: crate::streak::FailureStreak::default(),
        }
    }

    /// Open time of the newest bar closed at `now` (with the clock
    /// allowance).
    fn newest_closed_open(&self, now: i64) -> i64 {
        let bar = self.interval.as_millis();
        (now - CLOCK_SKEW_MS).div_euclid(bar) * bar - bar
    }

    /// Where a poll at `now` starts for `id`: just after its last
    /// delivered bar, no more than [`CATCH_UP`] bars back.
    fn poll_start(&self, id: &InstrumentId, now: i64) -> i64 {
        let bar = self.interval.as_millis();
        let floor = self.newest_closed_open(now) - (CATCH_UP - 1) * bar;
        self.last
            .get(id)
            .map_or(floor, |c| c.open_time.as_millis() + bar)
            .max(floor)
    }

    /// `id`'s fetched closed `bars` with every closed bar from `from` to
    /// the newest closed at `now` that Hyperliquid hasn't served filled
    /// flat at the previous close, volume 0 (module docs). Before the
    /// first known bar nothing is filled.
    fn fill(&self, id: &InstrumentId, bars: Vec<Candle>, from: i64, now: i64) -> Vec<Candle> {
        let bar = self.interval.as_millis();
        let mut by_open: HashMap<i64, Candle> = bars
            .into_iter()
            .filter(|c| c.open_time.as_millis() >= from)
            .map(|c| (c.open_time.as_millis(), c))
            .collect();
        let mut prev = self.last.get(id).cloned();
        let mut out = Vec::new();
        let mut t = from;
        let until = self.newest_closed_open(now);
        while t <= until {
            let next = match by_open.remove(&t) {
                Some(c) => Some(c),
                None => prev.as_ref().and_then(|p| flat(p, t, bar)),
            };
            if let Some(c) = next {
                out.push(c.clone());
                prev = Some(c);
            }
            t += bar;
        }
        out
    }

    /// Queues the bars not yet delivered, in (close time, id) order. A
    /// warm-up is all `Backfill`; otherwise each coin's newest new bar is a
    /// `Candle` and older ones `Backfill`.
    fn take(&mut self, mut bars: Vec<Candle>, backfill: bool) {
        bars.sort_by(|a, b| (a.close_time, &a.instrument).cmp(&(b.close_time, &b.instrument)));
        let mut newest: HashMap<InstrumentId, Timestamp> = HashMap::new();
        for c in &bars {
            let t = newest.entry(c.instrument.clone()).or_insert(c.close_time);
            *t = (*t).max(c.close_time);
        }
        for c in bars {
            if self
                .last
                .get(&c.instrument)
                .is_some_and(|l| c.close_time <= l.close_time)
            {
                continue;
            }
            if self.newest.is_some_and(|n| c.close_time < n) {
                tracing::debug!(instrument = %c.instrument, "Hyperliquid bar arrived after newer ones; dropped");
                self.last.insert(c.instrument.clone(), c);
                continue;
            }
            self.newest = Some(c.close_time);
            let decision = !backfill && newest.get(&c.instrument) == Some(&c.close_time);
            self.last.insert(c.instrument.clone(), c.clone());
            self.queue.push_back(if decision {
                MarketEvent::Candle(c)
            } else {
                MarketEvent::Backfill(c)
            });
        }
    }

    /// Each coin's newest `warmup` closed bars. Read at least
    /// [`CATCH_UP`] bars back, so a coin quiet for the whole warm-up still
    /// has a last close to fill its bars from.
    async fn warm_up(&self, now: i64) -> Result<Vec<Candle>, ExchangeError> {
        let bar = self.interval.as_millis();
        let end = self.newest_closed_open(now) + bar;
        let back = i64::try_from(self.warmup)
            .unwrap_or(i64::MAX)
            .clamp(CATCH_UP, CATCH_UP * 10);
        let start = end - back * bar;
        let mut all = Vec::new();
        for id in &self.ids {
            let bars = self
                .source
                .bars(
                    id.symbol(),
                    self.interval,
                    Timestamp::from_millis(start),
                    Timestamp::from_millis(end),
                )
                .await?;
            let first = bars.first().map_or(end, |c| c.open_time.as_millis());
            let mut filled = self.fill(id, bars, first, now);
            let drop = filled.len().saturating_sub(self.warmup);
            filled.drain(..drop);
            all.extend(filled);
        }
        Ok(all)
    }

    async fn poll(&self, now: i64) -> Result<Vec<Candle>, ExchangeError> {
        let bar = self.interval.as_millis();
        let end = self.newest_closed_open(now) + bar;
        let mut all = Vec::new();
        for id in &self.ids {
            let start = self.poll_start(id, now);
            if start >= end {
                continue;
            }
            let bars = self
                .source
                .bars(
                    id.symbol(),
                    self.interval,
                    Timestamp::from_millis(start),
                    Timestamp::from_millis(end),
                )
                .await?;
            all.extend(self.fill(id, bars, start, now));
        }
        Ok(all)
    }
}

/// A no-trade bar at `open`: open = high = low = close = `prev`'s close,
/// volume 0 (what Hyperliquid serves for one).
fn flat(prev: &Candle, open: i64, bar: i64) -> Option<Candle> {
    Candle::new(CandleSpec {
        instrument: prev.instrument.clone(),
        interval: prev.interval,
        open_time: Timestamp::from_millis(open),
        close_time: Timestamp::from_millis(open + bar - 1),
        open: prev.close,
        high: prev.close,
        low: prev.close,
        close: prev.close,
        volume: Qty::new(Decimal::ZERO),
        quote_volume: Notional::new(Decimal::ZERO),
    })
    .ok()
}

#[async_trait]
impl MarketData for HyperliquidFeed {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(Some(e));
            }
            if !self.warmed {
                let bars = self.warm_up(now_ms()).await?;
                self.take(bars, true);
                self.warmed = true;
                continue;
            }
            // Short sleeps against the wall clock: a timer for the whole
            // wait stalls while a laptop sleeps (see the eToro feed).
            let target = poll_target(now_ms(), self.interval.as_millis(), LAG, self.failures);
            while let Some(step) = wait_step(now_ms(), target) {
                tokio::time::sleep(step).await;
            }
            match self.poll(now_ms()).await {
                Ok(bars) => {
                    self.failing_since = None;
                    self.failures = 0;
                    if let Some(n) = self.streak.ok() {
                        tracing::info!(failures = n, "Hyperliquid market data back");
                    }
                    self.take(bars, false);
                }
                Err(e @ ExchangeError::Decode(_)) => return Err(e),
                Err(e) => {
                    let since = *self.failing_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > self.max_outage {
                        return Err(ExchangeError::Feed(format!(
                            "Hyperliquid market data unavailable for over {:?}: {e}",
                            self.max_outage
                        )));
                    }
                    self.failures = self.failures.saturating_add(1);
                    if self.streak.fail() {
                        tracing::warn!(error = %e, "Hyperliquid poll failed; retrying");
                    } else {
                        tracing::debug!(error = %e, failures = self.failures, "Hyperliquid poll still failing");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::Price;
    use rust_decimal_macros::dec;

    const M: i64 = 60_000;

    fn bar(sym: &str, i: i64, close: Decimal) -> Candle {
        Candle::new(CandleSpec {
            instrument: format!("hyperliquid:{sym}").parse().unwrap(),
            interval: Interval::M1,
            open_time: Timestamp::from_millis(i * M),
            close_time: Timestamp::from_millis(i * M + M - 1),
            open: Price::new(dec!(10)),
            high: Price::new(dec!(20)),
            low: Price::new(dec!(0.5)),
            close: Price::new(close),
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(dec!(10)),
        })
        .unwrap()
    }

    /// Serves the bars it holds that open in the asked range.
    struct Fake(Vec<Candle>);

    #[async_trait]
    impl BarSource for Fake {
        async fn bars(
            &self,
            symbol: &Symbol,
            _: Interval,
            start: Timestamp,
            end: Timestamp,
        ) -> Result<Vec<Candle>, ExchangeError> {
            Ok(self
                .0
                .iter()
                .filter(|c| {
                    c.instrument.symbol() == symbol && c.open_time >= start && c.open_time < end
                })
                .cloned()
                .collect())
        }
    }

    fn feed(bars: Vec<Candle>, warmup: usize) -> HyperliquidFeed {
        HyperliquidFeed::new(
            Box::new(Fake(bars)),
            vec![
                "hyperliquid:BTC".parse().unwrap(),
                "hyperliquid:ETH".parse().unwrap(),
            ],
            Interval::M1,
            warmup,
            Duration::from_secs(60),
        )
    }

    /// (decision?, symbol, minute, close, volume)
    fn label(e: &MarketEvent) -> (bool, String, i64, Decimal, Decimal) {
        let (d, c) = match e {
            MarketEvent::Candle(c) => (true, c),
            MarketEvent::Backfill(c) => (false, c),
            other => panic!("{other:?}"),
        };
        (
            d,
            c.instrument.symbol().to_string(),
            c.open_time.as_millis() / M,
            c.close.get(),
            c.volume.get(),
        )
    }

    /// At 10:00:03 (minute 600 + 3 s) the newest closed bar is minute 599.
    /// Warm-up of 3: BTC served 597..599; ETH's last trade was in minute
    /// 597, so 598 and 599 are filled flat at its close (7), volume 0. SOL
    /// last traded in minute 100, long before the warm-up: its bars are
    /// filled from that close (3).
    #[tokio::test]
    async fn warm_up_fills_a_quiet_coins_closed_bars() {
        let now = 600 * M + 3_000;
        let bars = vec![
            bar("BTC", 596, dec!(1)),
            bar("BTC", 597, dec!(2)),
            bar("BTC", 598, dec!(3)),
            bar("BTC", 599, dec!(4)),
            bar("ETH", 597, dec!(7)),
            bar("SOL", 100, dec!(3)),
        ];
        let mut f = feed(bars, 3);
        f.ids.push("hyperliquid:SOL".parse().unwrap());
        let warm = f.warm_up(now).await.unwrap();
        f.take(warm, true);
        let got: Vec<_> = f.queue.drain(..).map(|e| label(&e)).collect();
        assert_eq!(
            got,
            vec![
                (false, "BTC".into(), 597, dec!(2), dec!(1)),
                (false, "ETH".into(), 597, dec!(7), dec!(1)),
                (false, "SOL".into(), 597, dec!(3), dec!(0)),
                (false, "BTC".into(), 598, dec!(3), dec!(1)),
                (false, "ETH".into(), 598, dec!(7), dec!(0)),
                (false, "SOL".into(), 598, dec!(3), dec!(0)),
                (false, "BTC".into(), 599, dec!(4), dec!(1)),
                (false, "ETH".into(), 599, dec!(7), dec!(0)),
                (false, "SOL".into(), 599, dec!(3), dec!(0)),
            ]
        );
    }

    /// A poll after a three-minute gap: BTC's served 600..602, the newest a
    /// decision, the rest history; ETH served nothing → 600..602 filled
    /// flat, only 602 a decision. A coin never seen gets nothing.
    #[tokio::test]
    async fn a_poll_decides_on_each_newest_bar_and_fills_quiet_ones() {
        let mut f = feed(
            vec![
                bar("BTC", 600, dec!(5)),
                bar("BTC", 601, dec!(6)),
                bar("BTC", 602, dec!(8)),
            ],
            0,
        );
        f.take(
            vec![bar("BTC", 599, dec!(4)), bar("ETH", 599, dec!(7))],
            true,
        );
        f.queue.clear();
        let now = 603 * M + 3_000;
        assert_eq!(
            f.poll_start(&"hyperliquid:BTC".parse().unwrap(), now),
            600 * M
        );
        let polled = f.poll(now).await.unwrap();
        f.take(polled, false);
        let got: Vec<_> = f.queue.drain(..).map(|e| label(&e)).collect();
        assert_eq!(
            got,
            vec![
                (false, "BTC".into(), 600, dec!(5), dec!(1)),
                (false, "ETH".into(), 600, dec!(7), dec!(0)),
                (false, "BTC".into(), 601, dec!(6), dec!(1)),
                (false, "ETH".into(), 601, dec!(7), dec!(0)),
                (true, "BTC".into(), 602, dec!(8), dec!(1)),
                (true, "ETH".into(), 602, dec!(7), dec!(0)),
            ]
        );
        // Nothing new a bar later than the clock allowance: before 604:02
        // minute 603 isn't closed, so nothing is asked or filled.
        let early = 604 * M + 1_000;
        assert!(f.poll(early).await.unwrap().is_empty());
        // A bar older than one delivered is never sent again.
        f.take(vec![bar("BTC", 601, dec!(6))], false);
        assert!(f.queue.is_empty());
    }

    /// Never seen and nothing delivered: the catch-up limit, 1,000 bars
    /// back from the newest closed one.
    #[test]
    fn polls_start_after_the_last_bar_within_the_catch_up_limit() {
        let mut f = feed(Vec::new(), 0);
        let btc: InstrumentId = "hyperliquid:BTC".parse().unwrap();
        let now = 2_000 * M + 3_000;
        assert_eq!(f.newest_closed_open(now), 1_999 * M);
        assert_eq!(f.poll_start(&btc, now), 1_000 * M);
        f.take(vec![bar("BTC", 1_500, dec!(1))], true);
        assert_eq!(f.poll_start(&btc, now), 1_501 * M);
    }
}
