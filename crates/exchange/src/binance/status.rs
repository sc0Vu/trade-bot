//! Binance's trading status per pair, turned into
//! `MarketEvent::TradingStatus`.
//!
//! A pair can stop trading with no schedule (`exchangeInfo` status `HALT`
//! or `BREAK`: a suspension) and resume later. [`StatusWatch`] wraps the
//! market-data feed: it asks for the whitelisted pairs' status before the
//! first event and then every `every`, and slips a status event in front of
//! the next market event for each pair whose status changed (at start:
//! each pair not trading). Like the delisting watch it stamps events with
//! the next market event's time, never the wall clock, and a failed poll is
//! a warning retried at the next poll. Every network serves `exchangeInfo`,
//! so demo and testnet runs see halts too.
//!
//! The wrapped feed can halt a pair too: a `TradingStatus` from it (OKX
//! and Bybit report a pair whose candle subscription the venue refused,
//! [`super::feed`]) is folded in, not passed on, so one writer decides
//! what the engine sees. A pair is halted while either side says so: a
//! poll calling it trading doesn't resume a pair the feed has no bars
//! for, and the feed's bars coming back don't resume a pair the venue
//! reports halted.

use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{InstrumentId, MarketEvent, Symbol};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::PublicClient;

/// Where pair statuses come from: Binance, or a fake in tests.
#[async_trait]
pub trait StatusSource: Send {
    /// Trading (`true`) or not, per symbol asked.
    async fn statuses(
        &mut self,
        symbols: &[Symbol],
    ) -> Result<HashMap<Symbol, bool>, ExchangeError>;
}

/// `GET /api/v3/exchangeInfo?symbols=[..]` (weight 20).
pub struct BinanceStatus(pub PublicClient);

#[async_trait]
impl StatusSource for BinanceStatus {
    async fn statuses(
        &mut self,
        symbols: &[Symbol],
    ) -> Result<HashMap<Symbol, bool>, ExchangeError> {
        self.0.trading_status(symbols).await
    }
}

/// A feed that also reports halts and resumptions; see the module docs.
pub struct StatusWatch {
    inner: Box<dyn MarketData>,
    source: Box<dyn StatusSource>,
    universe: Vec<InstrumentId>,
    every: Duration,
    last_poll: Option<Instant>,
    /// Pairs the last successful poll reported not trading.
    venue_down: HashSet<InstrumentId>,
    /// Pairs the wrapped feed reported halted (no bars for them).
    feed_down: HashSet<InstrumentId>,
    /// Pairs the events sent so far report halted.
    halted: HashSet<InstrumentId>,
    queue: VecDeque<MarketEvent>,
    failing: crate::streak::FailureStreak,
}

impl StatusWatch {
    pub fn new(
        inner: Box<dyn MarketData>,
        source: Box<dyn StatusSource>,
        universe: Vec<InstrumentId>,
        every: Duration,
    ) -> Self {
        Self {
            inner,
            source,
            universe,
            every,
            last_poll: None,
            venue_down: HashSet::new(),
            feed_down: HashSet::new(),
            halted: HashSet::new(),
            queue: VecDeque::new(),
            failing: Default::default(),
        }
    }
}

impl StatusWatch {
    /// Queues a status event for `id` at `ts` if what the venue and the
    /// feed say together differs from what the events sent so far say.
    fn report(&mut self, id: &InstrumentId, ts: bot_core::Timestamp) {
        let down = self.venue_down.contains(id) || self.feed_down.contains(id);
        if down == self.halted.contains(id) {
            return;
        }
        if down {
            self.halted.insert(id.clone());
        } else {
            self.halted.remove(id);
        }
        self.queue.push_back(MarketEvent::TradingStatus {
            instrument: id.clone(),
            trading: !down,
            ts,
        });
    }

    /// Asks for the universe's statuses and queues the changes at `ts`.
    async fn poll(&mut self, ts: bot_core::Timestamp) {
        let symbols: Vec<Symbol> = self.universe.iter().map(|i| i.symbol().clone()).collect();
        match self.source.statuses(&symbols).await {
            Ok(status) => {
                if let Some(n) = self.failing.ok() {
                    tracing::info!(failed_polls = n, "pair status available again");
                }
                for id in self.universe.clone() {
                    let Some(&trading) = status.get(id.symbol()) else {
                        continue;
                    };
                    if trading == self.venue_down.contains(&id) {
                        if trading {
                            self.venue_down.remove(&id);
                            tracing::info!(instrument = %id, "venue reports trading again");
                        } else {
                            self.venue_down.insert(id.clone());
                            tracing::warn!(instrument = %id, "venue reports the pair halted");
                        }
                    }
                    self.report(&id, ts);
                }
            }
            Err(e) => {
                if self.failing.fail() {
                    tracing::warn!(error = %e, "pair status unavailable; retrying at the next poll")
                } else {
                    tracing::debug!(error = %e, "pair status still unavailable")
                }
            }
        }
    }
}

#[async_trait]
impl MarketData for StatusWatch {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(Some(e));
            }
            let Some(event) = self.inner.next().await? else {
                return Ok(None);
            };
            let ts = event.ts();
            let folded = match &event {
                MarketEvent::TradingStatus {
                    instrument,
                    trading,
                    ..
                } if self.universe.contains(instrument) => {
                    if *trading {
                        self.feed_down.remove(instrument);
                    } else {
                        self.feed_down.insert(instrument.clone());
                    }
                    self.report(&instrument.clone(), ts);
                    true
                }
                _ => false,
            };
            if self.last_poll.is_none_or(|t| t.elapsed() >= self.every) {
                self.last_poll = Some(Instant::now());
                self.poll(ts).await;
            }
            if !folded {
                self.queue.push_back(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::Timestamp;
    use std::sync::{Arc, Mutex};

    struct Feed(VecDeque<MarketEvent>);

    #[async_trait]
    impl MarketData for Feed {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front())
        }
    }

    type Answers = Arc<Mutex<VecDeque<Result<HashMap<Symbol, bool>, ExchangeError>>>>;

    struct Script(Answers);

    #[async_trait]
    impl StatusSource for Script {
        async fn statuses(&mut self, _: &[Symbol]) -> Result<HashMap<Symbol, bool>, ExchangeError> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(HashMap::new()))
        }
    }

    fn btc() -> InstrumentId {
        "binance:BTCUSDT".parse().unwrap()
    }

    fn tick(ts: i64) -> MarketEvent {
        MarketEvent::SessionOpen {
            venue: "binance".parse().unwrap(),
            ts: Timestamp::from_millis(ts),
        }
    }

    fn status(trading: bool, ts: i64) -> MarketEvent {
        MarketEvent::TradingStatus {
            instrument: btc(),
            trading,
            ts: Timestamp::from_millis(ts),
        }
    }

    fn answer(trading: bool) -> Result<HashMap<Symbol, bool>, ExchangeError> {
        Ok(HashMap::from([(Symbol::new("BTCUSDT").unwrap(), trading)]))
    }

    /// Trading at start says nothing; a halt is reported in front of the
    /// next event with its time, once; a failed poll changes nothing; the
    /// resumption is reported once.
    #[tokio::test]
    async fn reports_halts_and_resumptions_once() {
        let answers: Answers = Arc::new(Mutex::new(VecDeque::from(vec![
            answer(true),
            answer(false),
            answer(false),
            Err(ExchangeError::Http("down".into())),
            answer(true),
        ])));
        let feed = Feed((1..=5).map(|i| tick(10 * i)).collect());
        let mut w = StatusWatch::new(
            Box::new(feed),
            Box::new(Script(answers)),
            vec![btc()],
            Duration::ZERO,
        );
        let mut got = Vec::new();
        while let Some(e) = w.next().await.unwrap() {
            got.push(e);
        }
        assert_eq!(
            got,
            vec![
                tick(10),
                status(false, 20),
                tick(20),
                tick(30),
                tick(40),
                status(true, 50),
                tick(50),
            ]
        );
    }

    /// The feed halts BTC (its candles refused) at 20: reported once, not
    /// passed on raw. Polls calling BTC trading (at 20) don't resume it; a
    /// poll calling it halted (at 30) adds nothing; the feed's bars coming
    /// back at 40 don't resume it while the venue says halted (the poll on
    /// that event); the next poll's "trading" (at 40) does.
    #[tokio::test]
    async fn folds_the_feeds_halts_with_the_venues() {
        let answers: Answers = Arc::new(Mutex::new(VecDeque::from(vec![
            answer(true),
            answer(true),
            answer(true),
            answer(false),
            answer(false),
            answer(true),
            answer(true),
        ])));
        let feed = Feed(VecDeque::from(vec![
            tick(10),
            status(false, 20),
            tick(20),
            tick(30),
            status(true, 40),
            tick(40),
            tick(50),
        ]));
        let mut w = StatusWatch::new(
            Box::new(feed),
            Box::new(Script(answers)),
            vec![btc()],
            Duration::ZERO,
        );
        let mut got = Vec::new();
        while let Some(e) = w.next().await.unwrap() {
            got.push(e);
        }
        assert_eq!(
            got,
            vec![
                tick(10),
                status(false, 20),
                tick(20),
                tick(30),
                status(true, 40),
                tick(40),
                tick(50),
            ]
        );
    }
}
