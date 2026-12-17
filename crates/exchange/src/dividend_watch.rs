//! Delivers cash dividends to a live run, in time order.
//!
//! Like a split, a dividend is corporate-action data no venue feed sends.
//! The run is given a list (the committed `config/dividends/`, see
//! `cli::dividends`) and, optionally, a [`DividendSource`] polled every
//! `poll` (eToro's own list, [`crate::etoro::feed`]). Each dividend of the
//! universe becomes `MarketEvent::CorporateAction` just before the first
//! event stamped at or after its cut, as the backtest merges it
//! (backtest = live). One whose cut is before the first event (the oldest
//! warm-up bar) predates the run and isn't delivered.
//!
//! A dividend first seen after its cut has passed (eToro lists one only
//! once its ex-date is past: PCAR's of 2026-12-18 wasn't listed the day
//! before) can't go out at its cut: the feed never goes back in time. It
//! goes out before the next event, stamped with the newest time already
//! delivered, and is booked on the position held then (a warning says
//! so): right unless the position changed since the cut.

use crate::streak::FailureStreak;
use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{CorpAction, Dividend, DividendSpec, InstrumentId, MarketEvent, Timestamp};
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;

/// Where a run learns dividends while it runs.
#[async_trait]
pub trait DividendSource: Send + Sync {
    /// Every dividend the source knows (any time; the watch keeps new ones).
    async fn dividends(&self) -> Result<Vec<Dividend>, ExchangeError>;
}

/// See the module docs.
pub struct DividendWatch {
    inner: Box<dyn MarketData>,
    universe: Vec<InstrumentId>,
    source: Option<Box<dyn DividendSource>>,
    poll: Duration,
    next_poll: Option<Instant>,
    /// Known, not yet delivered, oldest cut first.
    pending: Vec<Dividend>,
    /// (instrument, cut) of every dividend delivered or dropped.
    done: HashSet<(InstrumentId, Timestamp)>,
    /// The inner event held back while dividends before it go out.
    held: Option<MarketEvent>,
    /// The newest time delivered (`None` before the first event).
    last: Option<Timestamp>,
    failures: FailureStreak,
}

impl DividendWatch {
    /// Wraps `inner` with the dividends of `universe` in `known`, and those
    /// `source` lists (polled before the first event, then every `poll`).
    pub fn new(
        inner: Box<dyn MarketData>,
        known: &[Dividend],
        universe: &[InstrumentId],
        source: Option<Box<dyn DividendSource>>,
        poll: Duration,
    ) -> Self {
        let mut w = Self {
            inner,
            universe: universe.to_vec(),
            source,
            poll,
            next_poll: None,
            pending: Vec::new(),
            done: HashSet::new(),
            held: None,
            last: None,
            failures: FailureStreak::default(),
        };
        w.add(known.iter().cloned());
        w
    }

    fn add(&mut self, list: impl IntoIterator<Item = Dividend>) {
        for d in list {
            let key = (d.instrument.clone(), d.at);
            if self.universe.contains(&d.instrument)
                && !self.done.contains(&key)
                && !self
                    .pending
                    .iter()
                    .any(|p| p.instrument == key.0 && p.at == key.1)
            {
                self.pending.push(d);
            }
        }
        self.pending.sort_by_key(|d| d.at);
    }

    async fn poll_if_due(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        if self.next_poll.is_some_and(|t| Instant::now() < t) {
            return;
        }
        self.next_poll = Some(Instant::now() + self.poll);
        match source.dividends().await {
            Ok(list) => {
                if let Some(n) = self.failures.ok() {
                    tracing::info!(failures = n, "dividend list read again");
                }
                self.add(list);
            }
            Err(e) => {
                if self.failures.fail() {
                    tracing::warn!(error = %e, "dividend list unread; retrying each poll");
                } else {
                    tracing::debug!(error = %e, "dividend list unread");
                }
            }
        }
    }
}

#[async_trait]
impl MarketData for DividendWatch {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        self.poll_if_due().await;
        let event = match self.held.take() {
            Some(e) => Some(e),
            None => self.inner.next().await?,
        };
        let Some(event) = event else {
            return Ok(None);
        };
        let ts = event.ts();
        if self.last.is_none() {
            // Before the run's first event: not the run's to book.
            for d in self.pending.extract_if(.., |d| d.at < ts) {
                self.done.insert((d.instrument.clone(), d.at));
            }
        }
        if self.pending.first().is_some_and(|d| d.at <= ts) {
            let d = self.pending.remove(0);
            self.done.insert((d.instrument.clone(), d.at));
            self.held = Some(event);
            let d = match self.last {
                Some(last) if d.at < last => {
                    tracing::warn!(
                        instrument = %d.instrument,
                        cut = d.at.as_millis(),
                        delivered = last.as_millis(),
                        "dividend learned after its cut: booked on the position held now"
                    );
                    Dividend::new(DividendSpec {
                        instrument: d.instrument.clone(),
                        per_unit: d.per_unit,
                        at: last,
                    })
                    .map_err(|e| ExchangeError::Decode(e.to_string()))?
                }
                _ => d,
            };
            tracing::info!(instrument = %d.instrument, at = d.at.as_millis(), "dividend delivered");
            self.last = Some(self.last.map_or(d.at, |l| l.max(d.at)));
            return Ok(Some(MarketEvent::CorporateAction(CorpAction::Dividend(d))));
        }
        self.last = Some(self.last.map_or(ts, |l| l.max(ts)));
        Ok(Some(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Candle, CandleSpec, Interval, Notional, Price, Qty};
    use rust_decimal_macros::dec;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Fixed(VecDeque<MarketEvent>);

    #[async_trait]
    impl MarketData for Fixed {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front())
        }
    }

    /// Answers each poll with the next reply (an error when `None`).
    struct Replies(Arc<Mutex<VecDeque<Option<Vec<Dividend>>>>>);

    #[async_trait]
    impl DividendSource for Replies {
        async fn dividends(&self) -> Result<Vec<Dividend>, ExchangeError> {
            match self.0.lock().unwrap().pop_front().flatten() {
                Some(l) => Ok(l),
                None => Err(ExchangeError::Http("down".into())),
            }
        }
    }

    /// The `k`th one-minute bar: closes at k·60 000 − 1 ms.
    fn candle(id: &InstrumentId, k: i64) -> MarketEvent {
        let p = Price::new(dec!(100));
        MarketEvent::Candle(
            Candle::new(CandleSpec {
                instrument: id.clone(),
                interval: Interval::M1,
                open_time: Timestamp::from_millis((k - 1) * 60_000),
                close_time: Timestamp::from_millis(k * 60_000 - 1),
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Qty::new(dec!(0)),
                quote_volume: Notional::new(dec!(0)),
            })
            .unwrap(),
        )
    }

    fn div(id: &InstrumentId, at: i64) -> Dividend {
        Dividend::new(DividendSpec {
            instrument: id.clone(),
            per_unit: dec!(1.8),
            at: Timestamp::from_millis(at),
        })
        .unwrap()
    }

    /// Bars close at 59 999 … 239 999 (4 bars), one poll per event.
    /// Known: 30 000 (before the first bar: dropped), 90 000 (before bar 2),
    /// another stock's (dropped). Source: poll 1 fails (run goes on), poll
    /// 4 (after bar 2 went out) lists 100 000 (past: stamped 119 999, the
    /// newest delivered) and 200 000 (before bar 4); later polls repeat
    /// both: never delivered twice. Times never go backwards.
    #[tokio::test]
    async fn dividends_arrive_in_order_and_late_ones_are_restamped() {
        let ko: InstrumentId = "etoro:KO".parse().unwrap();
        let nvda: InstrumentId = "etoro:NVDA".parse().unwrap();
        let feed = Fixed((1..=4).map(|k| candle(&ko, k)).collect());
        let later = vec![div(&ko, 100_000), div(&ko, 200_000)];
        let replies = Arc::new(Mutex::new(VecDeque::from([
            None,
            Some(vec![]),
            Some(vec![]),
            Some(later.clone()),
            Some(later.clone()),
            Some(later.clone()),
            Some(later.clone()),
            Some(later),
        ])));
        let mut w = DividendWatch::new(
            Box::new(feed),
            &[div(&ko, 90_000), div(&ko, 30_000), div(&nvda, 90_000)],
            std::slice::from_ref(&ko),
            Some(Box::new(Replies(replies))),
            Duration::ZERO,
        );
        let mut seen = Vec::new();
        while let Some(e) = w.next().await.unwrap() {
            seen.push(match &e {
                MarketEvent::CorporateAction(CorpAction::Dividend(d)) => {
                    format!("div@{}", d.at.as_millis())
                }
                _ => format!("bar@{}", e.ts().as_millis()),
            });
        }
        assert_eq!(
            seen,
            [
                "bar@59999",
                "div@90000",
                "bar@119999",
                "div@119999",
                "bar@179999",
                "div@200000",
                "bar@239999"
            ]
        );
    }
}
