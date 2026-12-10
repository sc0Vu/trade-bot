//! Live quotes for the API: a poller beside the engine, never inside it.
//!
//! The engine marks positions at the last closed bar, so between bars (a
//! day, on a daily strategy) the dashboard's P&L stands still. This polls
//! the venue's bid and ask every [`QUOTE_POLL`] and publishes them on a
//! `watch` channel the API streams (`/events`, event `quotes`). Display
//! only: the strategy never sees a quote (it is not a `MarketEvent`), so
//! no lookahead and no backtest/live difference. One poll serves every
//! open page, so readers can't spend the venue's rate limit.

use api::LiveQuote;
use async_trait::async_trait;
use bot_core::{Price, Timestamp};
use exchange::ExchangeError;
use exchange::streak::FailureStreak;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::watch;

/// How often quotes are polled. eToro: one rates request (market data
/// pool, 120/min per key) every 10 s = 6/min.
pub(crate) const QUOTE_POLL: Duration = Duration::from_secs(10);

/// Where a run's quotes come from.
#[async_trait]
pub(crate) trait QuoteSource: Send + Sync {
    /// The universe's quotes now; an instrument without one is left out.
    async fn fetch(&self) -> Result<Vec<LiveQuote>, ExchangeError>;
}

/// Sender and receiver when the API is on (nothing to poll for otherwise).
pub(crate) type Channel = (
    Option<watch::Sender<Vec<LiveQuote>>>,
    Option<watch::Receiver<Vec<LiveQuote>>>,
);

/// A quote channel if `api_enabled`, else none.
pub(crate) fn channel(api_enabled: bool) -> Channel {
    if !api_enabled {
        return (None, None);
    }
    let (tx, rx) = watch::channel(Vec::new());
    (Some(tx), Some(rx))
}

/// Polls `source` every `every` into `tx`, forever (run it beside the
/// engine in the run's `select!`); without a sender it just waits. The
/// first poll comes after one period, so it doesn't race the engine's
/// startup. A failure keeps the last quotes and warns once per streak
/// (debug while it lasts, info on recovery); only a change is published.
pub(crate) async fn poll(
    source: &dyn QuoteSource,
    tx: Option<watch::Sender<Vec<LiveQuote>>>,
    every: Duration,
) -> Infallible {
    let Some(tx) = tx else {
        return std::future::pending().await;
    };
    let mut streak = FailureStreak::default();
    loop {
        tokio::time::sleep(every).await;
        match source.fetch().await {
            Ok(quotes) => {
                if let Some(n) = streak.ok() {
                    tracing::info!(failures = n, "quotes for the API recovered");
                }
                publish(&tx, quotes);
            }
            Err(e) if streak.fail() => {
                tracing::warn!(error = %e, "quotes for the API failed; dashboard values at the last bar meanwhile")
            }
            Err(e) => tracing::debug!(error = %e, "quotes for the API still failing"),
        }
    }
}

/// Replaces the published quotes if they changed (an unchanged poll wakes
/// no reader).
fn publish(tx: &watch::Sender<Vec<LiveQuote>>, quotes: Vec<LiveQuote>) -> bool {
    tx.send_if_modified(|cur| {
        if *cur == quotes {
            return false;
        }
        *cur = quotes;
        true
    })
}

/// eToro's quotes (`EtoroProvider::quotes`: one rates request for the
/// universe), stamped with eToro's own price time.
pub(crate) struct EtoroQuotes<'a>(pub(crate) &'a exchange::etoro::feed::EtoroProvider);

#[async_trait]
impl QuoteSource for EtoroQuotes<'_> {
    async fn fetch(&self) -> Result<Vec<LiveQuote>, ExchangeError> {
        Ok(self
            .0
            .quotes()
            .await?
            .into_iter()
            .map(|(instrument, q)| LiveQuote {
                instrument,
                bid: Price::new(q.bid),
                ask: Price::new(q.ask),
                at: Timestamp::from_millis(q.at),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::sync::Mutex;

    fn quote(bid: rust_decimal::Decimal) -> LiveQuote {
        LiveQuote {
            instrument: "etoro:AAPL".parse().unwrap(),
            bid: Price::new(bid),
            ask: Price::new(bid + dec!(0.1)),
            at: Timestamp::from_millis(1),
        }
    }

    /// Answers from a script, one per fetch; past its end, the last one.
    struct Script(Mutex<Vec<Result<Vec<LiveQuote>, ()>>>);

    #[async_trait]
    impl QuoteSource for Script {
        async fn fetch(&self) -> Result<Vec<LiveQuote>, ExchangeError> {
            let mut s = self.0.lock().unwrap();
            let next = if s.len() > 1 {
                s.remove(0)
            } else {
                s[0].clone()
            };
            next.map_err(|()| ExchangeError::Feed("down".into()))
        }
    }

    #[test]
    fn only_a_change_is_published() {
        let (tx, rx) = watch::channel(Vec::new());
        assert!(publish(&tx, vec![quote(dec!(250))]));
        assert!(!publish(&tx, vec![quote(dec!(250))]), "same quotes");
        assert!(publish(&tx, vec![quote(dec!(251))]));
        assert_eq!(rx.borrow()[0].bid, Price::new(dec!(251)));
    }

    /// A failed poll keeps the quotes before it; the next good one
    /// replaces them.
    #[tokio::test(start_paused = true)]
    async fn a_failure_keeps_the_last_quotes() {
        let source = Script(Mutex::new(vec![
            Ok(vec![quote(dec!(250))]),
            Err(()),
            Ok(vec![quote(dec!(252))]),
        ]));
        let (tx, mut rx) = watch::channel(Vec::new());
        let every = Duration::from_secs(10);
        let poller = poll(&source, Some(tx), every);
        tokio::pin!(poller);
        let seen = |rx: &mut watch::Receiver<Vec<LiveQuote>>| rx.borrow_and_update()[0].bid;
        tokio::select! {
            n = &mut poller => match n {},
            r = rx.changed() => r.unwrap(),
        }
        assert_eq!(seen(&mut rx), Price::new(dec!(250)));
        // The failure (second poll) publishes nothing; the third does.
        tokio::select! {
            n = &mut poller => match n {},
            r = rx.changed() => r.unwrap(),
        }
        assert_eq!(seen(&mut rx), Price::new(dec!(252)));
    }

    /// No sender (API off): nothing is fetched.
    #[tokio::test(start_paused = true)]
    async fn without_the_api_nothing_is_polled() {
        let source = Script(Mutex::new(vec![Err(())]));
        let waited = tokio::time::timeout(
            Duration::from_secs(3600),
            poll(&source, None, Duration::from_secs(1)),
        )
        .await;
        assert!(waited.is_err(), "still waiting");
        assert_eq!(source.0.lock().unwrap().len(), 1, "never fetched");
    }
}
