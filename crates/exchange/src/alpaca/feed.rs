//! Alpaca's bars as a live feed, by polling REST.
//!
//! Alpaca's market data WebSocket streams minute bars only (`bars`;
//! `dailyBars` is the day so far, re-sent each minute), and nothing at all
//! while the market is closed, so a stream judged stalled after two silent
//! bars (Binance's rule) would fail every night; the free plan also allows
//! one connection per feed, which another app on the same key takes. The
//! historical endpoint serves every interval, the same bars a backtest is
//! fetched with (invariant 3). So the feed polls it, as eToro's does:
//!
//! - at start, the newest `warmup` closed bars per symbol, as `Backfill`;
//! - then [`LAG`] after every hour boundary (every bar boundary for
//!   intervals under an hour), one request for every symbol's bars since
//!   the last delivered, each symbol's newest new one as `Candle` (a
//!   decision), older ones caught up after a gap as `Backfill`; in
//!   (close time, id) order. Hourly polls for 4h and day bars: a day bar
//!   closes at New York midnight, 04:00 or 05:00 UTC, which a UTC-aligned
//!   day or 4 h grid would miss by hours.
//!
//! A closed market produces no bar: not a stall. A bar that turns up after
//! a newer one was delivered can't be delivered without time running
//! backwards: dropped (debug log). A bar Alpaca revises after delivery
//! (a late trade) keeps its first version here; [`LAG`] lets the usual
//! revision land first. A poll that fails is retried (5 s doubling to
//! 60 s, never past the next boundary); failing longer than `max_outage`
//! stops the run. The local clock decides what has closed: keep it synced.

use super::AlpacaClient;
use crate::etoro::feed::{now_ms, poll_target, wait_step};
use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{Candle, InstrumentId, Interval, MarketEvent, Symbol, Timestamp};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// After a boundary, how long Alpaca gets to finish the closed bar. A
/// trade reported late is folded into its minute's bar after the next
/// half-minute mark (`updatedBars`, docs: a 16:49:59.998 trade arriving
/// after 16:50:00 revises the 16:49 bar just after 16:50:30), so polling
/// 35 s after the boundary reads the revised bar. The cost is decision
/// delay only: a paper order fills at the next bar's open whenever it is
/// placed within the bar.
pub const LAG: Duration = Duration::from_secs(35);
/// Most bars per symbol one poll catches up after a gap (sleep, outage);
/// older ones are skipped (the warm-up already covers history).
const CATCH_UP: i64 = 1_000;
const HOUR_MS: i64 = 3_600_000;

/// Where the feed reads bars from (the client; a fake in tests).
#[async_trait]
pub trait BarSource: Send + Sync {
    /// The newest `n` closed bars of `symbol`, oldest first.
    async fn recent(
        &self,
        symbol: &Symbol,
        interval: Interval,
        n: usize,
    ) -> Result<Vec<Candle>, ExchangeError>;
    /// Closed bars of `symbols` opening in `[start, end)`.
    async fn bars(
        &self,
        symbols: &[Symbol],
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError>;
}

#[async_trait]
impl BarSource for std::sync::Arc<AlpacaClient> {
    async fn recent(
        &self,
        symbol: &Symbol,
        interval: Interval,
        n: usize,
    ) -> Result<Vec<Candle>, ExchangeError> {
        AlpacaClient::recent(self, symbol, interval, n).await
    }
    async fn bars(
        &self,
        symbols: &[Symbol],
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        AlpacaClient::bars(self, symbols, interval, start, end).await
    }
}

/// See the module docs.
pub struct AlpacaFeed {
    source: Box<dyn BarSource>,
    ids: Vec<InstrumentId>,
    interval: Interval,
    warmup: usize,
    max_outage: Duration,
    last: HashMap<InstrumentId, Timestamp>,
    newest: Option<Timestamp>,
    queue: VecDeque<MarketEvent>,
    warmed: bool,
    failing_since: Option<Instant>,
    failures: u32,
    streak: crate::streak::FailureStreak,
}

impl AlpacaFeed {
    /// `warmup` bars per symbol first (the engine's `history_len`); polls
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

    /// The poll grid: the bar width up to an hour, else an hour (see the
    /// module docs).
    fn grid(&self) -> i64 {
        self.interval.as_millis().min(HOUR_MS)
    }

    /// Queues the bars not yet delivered, in (close time, id) order. A
    /// warm-up is all `Backfill`; otherwise each symbol's newest new bar is
    /// a `Candle` and older ones `Backfill` (history, never a decision on a
    /// stale close).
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
                .is_some_and(|t| c.close_time <= *t)
            {
                continue;
            }
            if self.newest.is_some_and(|n| c.close_time < n) {
                tracing::debug!(instrument = %c.instrument, "Alpaca bar arrived after newer ones; dropped");
                self.last.insert(c.instrument.clone(), c.close_time);
                continue;
            }
            self.last.insert(c.instrument.clone(), c.close_time);
            self.newest = Some(c.close_time);
            let decision = !backfill && newest.get(&c.instrument) == Some(&c.close_time);
            self.queue.push_back(if decision {
                MarketEvent::Candle(c)
            } else {
                MarketEvent::Backfill(c)
            });
        }
    }

    /// The first open time a poll at `now` asks for: just after the
    /// oldest symbol's last delivered close (a symbol never delivered
    /// counts as the catch-up limit), but no more than [`CATCH_UP`] bars
    /// back.
    fn poll_start(&self, now: i64) -> i64 {
        let floor = now - CATCH_UP * self.interval.as_millis();
        self.ids
            .iter()
            .map(|id| self.last.get(id).map_or(floor, |t| t.as_millis() + 1))
            .min()
            .unwrap_or(floor)
            .max(floor)
    }

    async fn warm_up(&self) -> Result<Vec<Candle>, ExchangeError> {
        let mut all = Vec::new();
        for id in &self.ids {
            all.extend(
                self.source
                    .recent(id.symbol(), self.interval, self.warmup)
                    .await?,
            );
        }
        Ok(all)
    }

    async fn poll(&self, now: i64) -> Result<Vec<Candle>, ExchangeError> {
        let symbols: Vec<Symbol> = self.ids.iter().map(|id| id.symbol().clone()).collect();
        self.source
            .bars(
                &symbols,
                self.interval,
                Timestamp::from_millis(self.poll_start(now)),
                Timestamp::from_millis(now),
            )
            .await
    }
}

#[async_trait]
impl MarketData for AlpacaFeed {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(Some(e));
            }
            if !self.warmed {
                let bars = self.warm_up().await?;
                self.take(bars, true);
                self.warmed = true;
                continue;
            }
            // Short sleeps against the wall clock: a timer for the whole
            // wait stalls while a laptop sleeps (see the eToro feed).
            let target = poll_target(now_ms(), self.grid(), LAG, self.failures);
            while let Some(step) = wait_step(now_ms(), target) {
                tokio::time::sleep(step).await;
            }
            match self.poll(now_ms()).await {
                Ok(bars) => {
                    self.failing_since = None;
                    self.failures = 0;
                    if let Some(n) = self.streak.ok() {
                        tracing::info!(failures = n, "Alpaca market data back");
                    }
                    self.take(bars, false);
                }
                Err(e @ ExchangeError::Credentials(_)) => return Err(e),
                Err(e) => {
                    let since = *self.failing_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > self.max_outage {
                        return Err(ExchangeError::Feed(format!(
                            "Alpaca market data unavailable for over {:?}: {e}",
                            self.max_outage
                        )));
                    }
                    self.failures = self.failures.saturating_add(1);
                    if self.streak.fail() {
                        tracing::warn!(error = %e, "Alpaca poll failed; retrying");
                    } else {
                        tracing::debug!(error = %e, failures = self.failures, "Alpaca poll still failing");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{CandleSpec, Notional, Price, Qty};
    use rust_decimal_macros::dec;

    const M: i64 = 60_000;

    fn bar(sym: &str, i: i64) -> Candle {
        Candle::new(CandleSpec {
            instrument: format!("alpaca:{sym}").parse().unwrap(),
            interval: Interval::M1,
            open_time: Timestamp::from_millis(i * M),
            close_time: Timestamp::from_millis(i * M + M - 1),
            open: Price::new(dec!(10)),
            high: Price::new(dec!(10)),
            low: Price::new(dec!(10)),
            close: Price::new(dec!(10)),
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(dec!(10)),
        })
        .unwrap()
    }

    /// Serves fixed warm-up bars; polls find nothing new.
    struct Fake {
        warm: Vec<Candle>,
    }

    #[async_trait]
    impl BarSource for Fake {
        async fn recent(
            &self,
            symbol: &Symbol,
            _: Interval,
            n: usize,
        ) -> Result<Vec<Candle>, ExchangeError> {
            let mine: Vec<Candle> = self
                .warm
                .iter()
                .filter(|c| c.instrument.symbol() == symbol)
                .cloned()
                .collect();
            Ok(mine[mine.len().saturating_sub(n)..].to_vec())
        }
        async fn bars(
            &self,
            _: &[Symbol],
            _: Interval,
            _: Timestamp,
            _: Timestamp,
        ) -> Result<Vec<Candle>, ExchangeError> {
            Ok(Vec::new())
        }
    }

    fn feed(warm: Vec<Candle>, warmup: usize) -> AlpacaFeed {
        let ids = vec![
            "alpaca:AAPL".parse().unwrap(),
            "alpaca:MSFT".parse().unwrap(),
        ];
        AlpacaFeed::new(
            Box::new(Fake { warm }),
            ids,
            Interval::M1,
            warmup,
            Duration::from_secs(60),
        )
    }

    fn label(e: &MarketEvent) -> (bool, String, i64) {
        match e {
            MarketEvent::Candle(c) => (
                true,
                c.instrument.symbol().to_string(),
                c.open_time.as_millis() / M,
            ),
            MarketEvent::Backfill(c) => (
                false,
                c.instrument.symbol().to_string(),
                c.open_time.as_millis() / M,
            ),
            other => panic!("{other:?}"),
        }
    }

    /// The warm-up: each symbol's newest `warmup` bars, all history,
    /// merged by close time then symbol.
    #[tokio::test]
    async fn warm_up_is_backfill_in_time_order() {
        let warm = vec![
            bar("AAPL", 1),
            bar("AAPL", 2),
            bar("AAPL", 3),
            bar("MSFT", 2),
        ];
        let mut f = feed(warm, 2);
        let mut got = Vec::new();
        for _ in 0..3 {
            got.push(label(&f.next().await.unwrap().unwrap()));
        }
        assert_eq!(
            got,
            vec![
                (false, "AAPL".into(), 2),
                (false, "MSFT".into(), 2),
                (false, "AAPL".into(), 3),
            ]
        );
    }

    /// After a gap the newest bar of each symbol decides, older ones are
    /// history; bars already delivered, or older than one delivered, are
    /// not sent again.
    #[test]
    fn a_poll_decides_on_each_newest_bar_only() {
        let mut f = feed(Vec::new(), 0);
        f.take(vec![bar("AAPL", 5), bar("MSFT", 5)], true);
        f.queue.clear();
        f.take(
            vec![
                bar("AAPL", 5),
                bar("AAPL", 6),
                bar("AAPL", 7),
                bar("MSFT", 6),
            ],
            false,
        );
        let got: Vec<_> = f.queue.drain(..).map(|e| label(&e)).collect();
        assert_eq!(
            got,
            vec![
                (false, "AAPL".into(), 6),
                (true, "MSFT".into(), 6),
                (true, "AAPL".into(), 7),
            ]
        );
        // MSFT's minute 4, older than what it delivered: not sent again.
        f.take(vec![bar("MSFT", 4)], false);
        assert!(f.queue.is_empty());
    }

    /// A poll asks for every symbol from just after the oldest last close,
    /// never more than 1,000 bars back.
    #[test]
    fn polls_start_after_the_oldest_last_close() {
        let mut f = feed(Vec::new(), 0);
        let now = 2_000 * M;
        // Nothing delivered: the catch-up limit.
        assert_eq!(f.poll_start(now), 1_000 * M);
        f.take(vec![bar("AAPL", 1_500)], true);
        // MSFT never delivered: still the limit.
        assert_eq!(f.poll_start(now), 1_000 * M);
        f.take(vec![bar("MSFT", 1_400), bar("AAPL", 1_600)], true);
        // MSFT's last bar closed at 1,401·M − 1: ask from 1,401·M.
        assert_eq!(f.poll_start(now), 1_401 * M);
        assert_eq!(f.grid(), M);
        let mut day = f;
        day.interval = Interval::D1;
        assert_eq!(day.grid(), HOUR_MS, "day bars polled hourly");
    }
}
