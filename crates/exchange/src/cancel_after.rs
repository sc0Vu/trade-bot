//! Venue-side dead-man's switch: the venue cancels this run's working
//! orders when the bot stops renewing a timer.
//!
//! Without it an order the bot placed stays working after a `kill -9`, a
//! power cut or a lost network until the next start's reconcile cancels
//! it: minutes under a supervisor, forever without one. Venues that offer
//! a countdown ([`Countdown`]: Binance USDⓈ-M `countdownCancelAll`, OKX
//! `cancel-all-after`) cancel instead `timeout` after the last renewal.
//!
//! **Renewal follows the engine, not just the process.** [`Heartbeat`]
//! renews every `timeout / 3` from its own task (an hourly strategy has
//! no event for an hour, so renewing from the event loop alone would let
//! every timer run out), but only while the engine has touched the broker
//! ([`Heartbeat::beat`], from `settle` and `submit`) within
//! [`Switch::quiet_limit`]. That limit is the longest a healthy run goes
//! without an event: the feed's own stall timeout plus its reconnect
//! budget ([`quiet_limit`]); past it the run would have stopped itself
//! anyway, so an engine still silent is stuck and the venue is left to
//! cancel. A dead process stops the task with it; a dead network fails
//! every renewal. Either way the venue cancels within `timeout`.
//!
//! A venue cancel reaches the books the ordinary way: the next `settle`
//! (or the next start's reconcile) reads the order as cancelled, records
//! any fills it had, and closes its journal row; the strategy sees it
//! leave `open_orders`, as an expiry.
//!
//! Cadence `timeout / 3` leaves two more renewals before the timer runs
//! out after one fails, and the CLI requires the timeout to cover three
//! whole requests (`3 × exchange.http_timeout_secs`), so one hung request
//! can't take the whole window.

use crate::ExchangeError;
use crate::streak::FailureStreak;
use async_trait::async_trait;
use bot_core::Interval;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior};

/// A venue's cancel-after timer.
#[async_trait]
pub trait Countdown: Send + Sync {
    /// Starts or restarts the timer: what it covers is cancelled `timeout`
    /// after the last call unless called again.
    async fn arm(&self, timeout: Duration) -> Result<(), ExchangeError>;
    /// Turns the timer off.
    async fn disarm(&self) -> Result<(), ExchangeError>;
}

/// How long the venue waits and how long the engine may be quiet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    /// The venue cancels this long after the last renewal.
    pub timeout: Duration,
    /// Renewals stop once the engine hasn't touched the broker this long.
    pub quiet_limit: Duration,
}

impl Switch {
    /// A switch for a run on `interval` bars whose feed reconnects for up
    /// to `max_outage` ([`quiet_limit`]).
    pub fn for_feed(timeout: Duration, interval: Interval, max_outage: Duration) -> Self {
        Self {
            timeout,
            quiet_limit: quiet_limit(interval, max_outage),
        }
    }

    /// Time between renewals: a third of the timeout.
    pub fn every(&self) -> Duration {
        self.timeout / 3
    }
}

/// The longest a healthy run goes without an event: the feed calls a
/// socket stalled after [`crate::binance::ws::stale_after`] (two bars and
/// a minute) and then reconnects for up to `max_outage` before the run
/// stops.
pub fn quiet_limit(interval: Interval, max_outage: Duration) -> Duration {
    crate::binance::ws::stale_after(interval) + max_outage
}

/// When the engine last touched the broker.
#[derive(Clone, Debug)]
struct Pulse(Arc<Mutex<Instant>>);

impl Pulse {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn beat(&self) {
        if let Ok(mut t) = self.0.lock() {
            *t = Instant::now();
        }
    }

    fn since(&self) -> Duration {
        self.0.lock().map_or(Duration::MAX, |t| t.elapsed())
    }
}

/// Renews a [`Countdown`] while the engine makes progress (module docs).
/// Dropping it (the broker with it, however the run ends) stops the
/// renewals; the timer then runs out unless close-out disarms it.
pub struct Heartbeat {
    pulse: Pulse,
    task: tokio::task::JoinHandle<()>,
}

impl Heartbeat {
    /// Arms the timer once (a refusal is the caller's: a run configured
    /// with the switch shouldn't start without it), then renews it from a
    /// task of its own.
    pub async fn start(
        countdown: Arc<dyn Countdown>,
        switch: Switch,
    ) -> Result<Self, ExchangeError> {
        countdown.arm(switch.timeout).await?;
        let pulse = Pulse::new();
        let task = tokio::spawn(renew(countdown, switch, pulse.clone()));
        Ok(Self { pulse, task })
    }

    /// The engine made progress: renewals go on.
    pub fn beat(&self) {
        self.pulse.beat();
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn renew(countdown: Arc<dyn Countdown>, switch: Switch, pulse: Pulse) {
    let every = switch.every();
    let mut tick = tokio::time::interval_at(Instant::now() + every, every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failing = FailureStreak::default();
    let mut paused = false;
    loop {
        tick.tick().await;
        let quiet = pulse.since();
        if quiet > switch.quiet_limit {
            if !paused {
                tracing::warn!(
                    quiet_secs = quiet.as_secs(),
                    "engine made no progress: cancel-after heartbeat paused, the venue \
                     cancels working orders when its timer runs out"
                );
                paused = true;
            }
            continue;
        }
        if paused {
            tracing::info!("engine progressing again: cancel-after heartbeat resumed");
            paused = false;
        }
        match countdown.arm(switch.timeout).await {
            Ok(()) => {
                if let Some(n) = failing.ok() {
                    tracing::info!(failures = n, "cancel-after heartbeat recovered");
                }
            }
            Err(e) => {
                if failing.fail() {
                    tracing::warn!(
                        error = %e,
                        "cancel-after heartbeat failed; the venue cancels working orders \
                         if it keeps failing"
                    );
                } else {
                    tracing::debug!(error = %e, "cancel-after heartbeat still failing");
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Records each call as (time since the test's start, timeout; 0 =
    /// disarm); fails while `failing` is set.
    #[derive(Default)]
    pub(crate) struct Recorder {
        pub calls: Mutex<Vec<(Duration, Duration)>>,
        pub failing: std::sync::atomic::AtomicBool,
        pub start: Mutex<Option<Instant>>,
    }

    impl Recorder {
        fn at(&self) -> Duration {
            let mut s = self.start.lock().unwrap();
            s.get_or_insert_with(Instant::now).elapsed()
        }

        fn times(&self) -> Vec<u64> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(t, _)| t.as_secs())
                .collect()
        }
    }

    #[async_trait]
    impl Countdown for Recorder {
        async fn arm(&self, timeout: Duration) -> Result<(), ExchangeError> {
            let at = self.at();
            self.calls.lock().unwrap().push((at, timeout));
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ExchangeError::Http("down".into()));
            }
            Ok(())
        }

        async fn disarm(&self) -> Result<(), ExchangeError> {
            let at = self.at();
            self.calls.lock().unwrap().push((at, Duration::ZERO));
            Ok(())
        }
    }

    const SWITCH: Switch = Switch {
        timeout: Duration::from_secs(60),
        quiet_limit: Duration::from_secs(100),
    };

    /// Lets the renewal task run up to `secs` from now (paused clock: the
    /// runtime jumps from timer to timer, the task's ticks included).
    async fn advance(secs: u64) {
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }

    /// 1m bars, 600 s of reconnecting: 2 × 60 + 60 + 600 = 780 s.
    #[test]
    fn quiet_limit_is_the_feeds_stall_time_plus_its_outage_budget() {
        assert_eq!(
            quiet_limit(Interval::M1, Duration::from_secs(600)),
            Duration::from_secs(780)
        );
        let s = Switch::for_feed(
            Duration::from_secs(60),
            Interval::H1,
            Duration::from_secs(600),
        );
        // 2 × 3600 + 60 + 600.
        assert_eq!(s.quiet_limit, Duration::from_secs(7_860));
        assert_eq!(s.every(), Duration::from_secs(20));
    }

    /// Timeout 60 → a renewal every 20 s after the arm at 0; the engine
    /// beats at 50 and 90, then goes quiet. Quiet limit 100: ticks up to
    /// 180 (90 s after the last beat) renew, 200 and 220 (110, 130 s
    /// quiet) don't. A beat at 225 resumes them at 240.
    #[tokio::test(start_paused = true)]
    async fn renews_while_the_engine_progresses_and_stops_when_it_doesnt() {
        let rec = Arc::new(Recorder::default());
        let hb = Heartbeat::start(rec.clone(), SWITCH).await.unwrap();
        advance(50).await;
        hb.beat();
        advance(40).await;
        hb.beat();
        advance(135).await; // t = 225
        assert_eq!(rec.times(), [0, 20, 40, 60, 80, 100, 120, 140, 160, 180]);
        hb.beat();
        advance(20).await; // t = 245
        assert_eq!(rec.times().last(), Some(&240));
        assert!(
            rec.calls
                .lock()
                .unwrap()
                .iter()
                .all(|(_, t)| *t == Duration::from_secs(60))
        );
        // Dropped (the run ended): no renewal after.
        drop(hb);
        advance(100).await;
        assert_eq!(rec.times().last(), Some(&240));
    }

    /// A failing renewal is retried on the next tick, not abandoned; the
    /// first arm failing refuses the start.
    #[tokio::test(start_paused = true)]
    async fn failures_keep_renewing_and_a_refused_start_is_an_error() {
        let rec = Arc::new(Recorder::default());
        let hb = Heartbeat::start(rec.clone(), SWITCH).await.unwrap();
        rec.failing.store(true, std::sync::atomic::Ordering::SeqCst);
        advance(45).await;
        hb.beat();
        rec.failing
            .store(false, std::sync::atomic::Ordering::SeqCst);
        advance(20).await;
        assert_eq!(rec.times(), [0, 20, 40, 60]);

        let down = Arc::new(Recorder::default());
        down.failing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(Heartbeat::start(down.clone(), SWITCH).await.is_err());
        advance(60).await;
        assert_eq!(down.times(), [0], "no task after a refused start");
    }
}
