//! Delivers known stock splits to a live run, in time order.
//!
//! A split is corporate-action data, not something a venue's feed sends:
//! the run is given the list (`config/splits/`, see `cli::splits`) and
//! this wrapper turns each entry into `MarketEvent::CorporateAction`
//! just before the first event stamped at or after its time, as the
//! backtest's merge does (backtest = live). A split older than the first
//! event (the oldest warm-up bar) is before everything the run sees and
//! isn't delivered: the books take such a split at start
//! (`Ledger::record_split`), the engine never needs it.

use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{CorpAction, InstrumentId, MarketEvent, Split};
use std::collections::VecDeque;

/// See the module docs.
pub struct SplitWatch {
    inner: Box<dyn MarketData>,
    /// Not yet delivered, oldest first.
    splits: VecDeque<Split>,
    /// The inner event held back while splits before it go out.
    held: Option<MarketEvent>,
    started: bool,
}

impl SplitWatch {
    /// Wraps `inner`; splits of instruments outside `universe` are dropped.
    pub fn new(inner: Box<dyn MarketData>, splits: &[Split], universe: &[InstrumentId]) -> Self {
        let mut mine: Vec<Split> = splits
            .iter()
            .filter(|s| universe.contains(&s.instrument))
            .cloned()
            .collect();
        mine.sort_by_key(|s| s.at);
        Self {
            inner,
            splits: mine.into(),
            held: None,
            started: false,
        }
    }
}

#[async_trait]
impl MarketData for SplitWatch {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        let event = match self.held.take() {
            Some(e) => Some(e),
            None => self.inner.next().await?,
        };
        let Some(event) = event else {
            return Ok(None); // the run is over: later splits don't matter
        };
        let ts = event.ts();
        if !self.started {
            self.started = true;
            while self.splits.pop_front_if(|s| s.at < ts).is_some() {}
        }
        if let Some(s) = self.splits.pop_front_if(|s| s.at <= ts) {
            self.held = Some(event);
            tracing::info!(
                instrument = %s.instrument,
                ratio = %s.ratio,
                at = s.at.as_millis(),
                "stock split delivered"
            );
            return Ok(Some(MarketEvent::CorporateAction(CorpAction::Split(s))));
        }
        Ok(Some(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Candle, CandleSpec, Interval, Notional, Price, Qty, SplitSpec, Timestamp};
    use rust_decimal_macros::dec;

    struct Fixed(VecDeque<MarketEvent>);

    #[async_trait]
    impl MarketData for Fixed {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front())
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

    fn split(id: &InstrumentId, at: i64) -> Split {
        Split::new(SplitSpec {
            instrument: id.clone(),
            ratio: dec!(4),
            at: Timestamp::from_millis(at),
        })
        .unwrap()
    }

    /// Bars close at 59 999, 119 999, 179 999. Splits at 30 000 (before
    /// the first bar: dropped), 90 000 and 119 999 (each just before the
    /// first bar at or after it: both before the second bar), 500 000
    /// (after the end: never), and one of another instrument (dropped).
    /// Times never go backwards.
    #[tokio::test]
    async fn splits_arrive_before_the_first_event_at_or_after_them() {
        let nvda: InstrumentId = "etoro:NVDA".parse().unwrap();
        let ko: InstrumentId = "etoro:KO".parse().unwrap();
        let feed = Fixed([1, 2, 3].iter().map(|k| candle(&nvda, *k)).collect());
        let mut w = SplitWatch::new(
            Box::new(feed),
            &[
                split(&nvda, 500_000),
                split(&nvda, 119_999),
                split(&nvda, 30_000),
                split(&ko, 90_000),
                split(&nvda, 90_000),
            ],
            std::slice::from_ref(&nvda),
        );
        let mut seen = Vec::new();
        while let Some(e) = w.next().await.unwrap() {
            seen.push(match &e {
                MarketEvent::CorporateAction(CorpAction::Split(s)) => {
                    format!("split@{}", s.at.as_millis())
                }
                _ => format!("bar@{}", e.ts().as_millis()),
            });
        }
        assert_eq!(
            seen,
            [
                "bar@59999",
                "split@90000",
                "split@119999",
                "bar@119999",
                "bar@179999"
            ]
        );
    }
}
