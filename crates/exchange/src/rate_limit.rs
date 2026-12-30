//! Client-side rate limiting: a sliding-window log per limit.
//!
//! Venues count requests in windows: Binance allows so much request weight
//! per IP per minute and so many orders per account per 10 seconds and per
//! day, and bans an IP that keeps exceeding them. The limiter makes a
//! request wait until it fits every limit it is counted against.
//!
//! Why a sliding-window log rather than a leaky or token bucket: Binance's
//! windows are fixed (the minute resets on the minute). A bucket holding
//! the full budget can spend it at :59 and refill by :00 and spend again,
//! close to twice the budget inside one venue minute; making it safe means
//! halving its capacity. The log keeps `(time, cost)` for the last window
//! and admits a request only if the window's total plus the request stays
//! within budget, so *every* span of that length is within budget, fixed
//! ones included. Requests are few (a handful per candle), so the log stays
//! tiny.
//!
//! The venue's own count wins when it is higher (another program on the
//! same IP, or a restart that forgot recent requests): [`observe_used`]
//! raises the window's total to what the venue reported. A `Retry-After`
//! from the venue blocks every request until it passes ([`block_for`]).
//!
//! **Shared between processes** (`[exchange] rate_limit_share`): bots on
//! one IP (Binance weight) or one key (eToro, Binance orders) spend one
//! venue budget, which `rate_budget` could only split statically. A
//! limiter labelled with its venue scope ([`RateLimiter::shared_as`])
//! then also asks a [`WindowStore`] (Redis: the same log, one sorted set
//! per scope and limit, checked and appended atomically on the server's
//! clock) before every request, after its own log admits it. Its own log
//! keeps counting (what it sent, plus the venue's reported usage), so the
//! venue's headers still win, and it is what the limiter falls back to.
//!
//! **Fallback: local, not closed.** A store that fails (unreachable, slow
//! past its timeout) is skipped for [`SHARE_RETRY`] and the request goes
//! by the local log alone at the local budget, warned once per streak.
//! Rate limits guard against a ban, not against spending money: refusing
//! every request while coordination is down would stop exits and
//! reconciliation too, whereas the local limiter plus the venue's usage
//! headers (Binance reports the IP's weight in every reply, eToro its
//! remaining budget) already keep each bot near its limit; the worst case
//! is a 429 and its `Retry-After`, which the bots honour.
//!
//! [`observe_used`]: RateLimiter::observe_used
//! [`block_for`]: RateLimiter::block_for

use crate::streak::FailureStreak;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use thiserror::Error;
use tokio::time::Instant;

/// What a limit counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Request weight (Binance `REQUEST_WEIGHT`).
    Weight,
    /// Orders placed (Binance `ORDERS`).
    Orders,
}

/// One limit: at most `budget` of `kind` in any `window`. The budget is
/// what the limiter allows, already below the venue's own limit if headroom
/// is wanted (see [`Limit::with_headroom`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub kind: Kind,
    pub window: Duration,
    pub budget: u64,
}

impl Limit {
    /// A limit allowing `fraction` (0..=1) of the venue's `limit`, rounded
    /// down, so other programs sharing the IP or account keep some room.
    pub fn with_headroom(kind: Kind, window: Duration, limit: u64, fraction: f64) -> Self {
        let budget = ((limit as f64) * fraction.clamp(0.0, 1.0)).floor() as u64;
        Self {
            kind,
            window,
            budget,
        }
    }
}

/// Share of each venue's published limits a process uses when nothing
/// sets another: room left for other programs on the same IP or key.
pub const DEFAULT_HEADROOM: f64 = 0.8;

/// The share in force, as `f64` bits (no money: a request budget).
static HEADROOM: AtomicU64 = AtomicU64::new(DEFAULT_HEADROOM.to_bits());

/// Sets the share of every venue's published limits this process uses
/// (`exchange.rate_budget`): several runs on one IP (Binance limits per
/// IP) or one key (eToro) split the venue's limit between them, so
/// together they stay under it. Call before building any client; limits
/// built earlier keep the old share. `share` in (0, 1].
pub fn set_headroom(share: f64) -> Result<(), &'static str> {
    if !(share > 0.0 && share <= 1.0) {
        return Err("the rate budget must be in (0, 1]");
    }
    HEADROOM.store(share.to_bits(), Ordering::Relaxed);
    Ok(())
}

/// The share set by [`set_headroom`], else [`DEFAULT_HEADROOM`].
pub fn headroom() -> f64 {
    f64::from_bits(HEADROOM.load(Ordering::Relaxed))
}

/// How long a failed [`WindowStore`] is left alone before it is tried
/// again: requests meanwhile go by the local log without waiting on it.
pub const SHARE_RETRY: Duration = Duration::from_secs(30);

/// How long one store call may take before the request goes by the local
/// log (the Redis client has its own 2 s timeout; this bounds the rest).
pub const SHARE_TIMEOUT: Duration = Duration::from_secs(3);

/// One limit's share of a request, as a [`WindowStore`] checks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedWindow {
    /// The store's key for this scope and limit (`<scope>:<kind>:<ms>`).
    pub key: String,
    pub window: Duration,
    /// This process's budget (each checks its own against the one log).
    pub budget: u64,
    /// What the request costs against it (> 0).
    pub cost: u64,
}

/// Window logs kept outside the process, for limits shared with other
/// processes (module docs). Redis: [`crate::share_redis::RedisWindows`].
#[async_trait]
pub trait WindowStore: Send + Sync {
    /// Atomically: if no key of `blocks` is held and the request fits
    /// every window (expired entries dropped first), records it in each
    /// and answers `None`; else how long until it could fit, recording
    /// nothing.
    async fn try_acquire(
        &self,
        windows: &[SharedWindow],
        blocks: &[String],
    ) -> std::io::Result<Option<Duration>>;

    /// Holds every request checked against `block` for `d` (a venue's
    /// `Retry-After` seen by one process holds them all). Best effort,
    /// not awaited.
    fn block(&self, block: &str, d: Duration);
}

/// Who a shared limit is counted for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Per public IP (Binance request weight): the configured
    /// `rate_scope` (bots behind one IP name the same) and the venue host
    /// (each Binance host counts apart).
    Ip { host: String },
    /// Per credential (eToro per user key, Binance orders per account):
    /// an id made with [`Scope::key`], never the key.
    Key { id: String },
}

impl Scope {
    /// A per-credential scope: the first 32 hex digits of SHA-256 over
    /// `parts` (key values, each followed by a 0 byte) and `label` (the
    /// host or pool, so one key's limits stay apart).
    pub fn key(parts: &[&str], label: &str) -> Self {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for p in parts {
            h.update(p.as_bytes());
            h.update([0]);
        }
        let digest = hex::encode(h.finalize());
        Self::Key {
            id: format!("{}@{label}", &digest[..32]),
        }
    }

    fn prefix(&self, ip_scope: &str) -> String {
        match self {
            Self::Ip { host } => format!("tradebot:{{rate}}:ip:{ip_scope}@{host}"),
            Self::Key { id } => format!("tradebot:{{rate}}:key:{id}"),
        }
    }
}

/// The process's store and IP scope, set once before clients are built.
#[derive(Clone)]
struct ShareConfig {
    store: Arc<dyn WindowStore>,
    ip_scope: String,
}

static SHARE: RwLock<Option<ShareConfig>> = RwLock::new(None);

/// Shares the limits of every limiter labelled afterwards
/// ([`RateLimiter::shared_as`]) through `store`; `ip_scope` names this
/// machine's public IP among the bots (`[exchange] rate_scope`). Call
/// before building any client, as [`set_headroom`].
pub fn set_share(store: Arc<dyn WindowStore>, ip_scope: &str) {
    let mut s = SHARE.write().unwrap_or_else(|p| p.into_inner());
    *s = Some(ShareConfig {
        store,
        ip_scope: ip_scope.to_owned(),
    });
}

fn share() -> Option<ShareConfig> {
    SHARE.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// A limiter's place in the shared store.
struct Shared {
    store: Arc<dyn WindowStore>,
    /// Key prefix of its weight limits, and of its order limits.
    weight: String,
    orders: String,
    /// Until when the store is skipped after a failure, and the streak.
    down: Mutex<(Option<Instant>, FailureStreak)>,
}

impl Shared {
    fn prefix(&self, kind: Kind) -> &str {
        match kind {
            Kind::Weight => &self.weight,
            Kind::Orders => &self.orders,
        }
    }

    fn blocks(&self) -> Vec<String> {
        let mut b = vec![format!("{}:block", self.weight)];
        if self.orders != self.weight {
            b.push(format!("{}:block", self.orders));
        }
        b
    }

    fn usable(&self, now: Instant) -> bool {
        let d = self.down.lock().unwrap_or_else(|p| p.into_inner());
        d.0.is_none_or(|until| now >= until)
    }

    fn ok(&self) {
        let mut d = self.down.lock().unwrap_or_else(|p| p.into_inner());
        d.0 = None;
        if let Some(n) = d.1.ok() {
            tracing::info!(failures = n, "shared rate limits reachable again");
        }
    }

    fn failed(&self, e: &dyn std::fmt::Display) {
        let mut d = self.down.lock().unwrap_or_else(|p| p.into_inner());
        d.0 = Some(Instant::now() + SHARE_RETRY);
        if d.1.fail() {
            tracing::warn!(error = %e, "shared rate limits unreachable: this bot's own limits only until they answer");
        } else {
            tracing::debug!(error = %e, "shared rate limits still unreachable");
        }
    }
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Weight => "weight",
        Kind::Orders => "orders",
    }
}

/// A request can never fit: its cost alone exceeds a limit's budget.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("request costs {cost} {kind:?} but the budget is {budget} per {window:?}")]
pub struct TooLarge {
    pub kind: Kind,
    pub cost: u64,
    pub budget: u64,
    pub window: Duration,
}

struct Window {
    limit: Limit,
    /// Oldest first.
    log: VecDeque<(Instant, u64)>,
    total: u64,
}

impl Window {
    fn expire(&mut self, now: Instant) {
        while let Some(&(t, c)) = self.log.front() {
            if now.duration_since(t) < self.limit.window {
                break;
            }
            self.log.pop_front();
            self.total -= c;
        }
    }

    /// When `cost` more would fit, given the log as it stands.
    fn fits_at(&self, now: Instant, cost: u64) -> Instant {
        let over = (self.total + cost).saturating_sub(self.limit.budget);
        if over == 0 {
            return now;
        }
        let mut freed = 0;
        for &(t, c) in &self.log {
            freed += c;
            if freed >= over {
                return t + self.limit.window;
            }
        }
        // Unreachable when cost <= budget: the whole log frees enough.
        now + self.limit.window
    }
}

struct State {
    windows: Vec<Window>,
    blocked_until: Option<Instant>,
}

/// Admits requests within every configured limit; see the module docs.
/// Share one per venue host (one IP budget) across all its clients.
pub struct RateLimiter {
    state: Mutex<State>,
    shared: Option<Shared>,
}

impl RateLimiter {
    pub fn new(limits: impl IntoIterator<Item = Limit>) -> Self {
        Self {
            state: Mutex::new(State {
                windows: limits
                    .into_iter()
                    .map(|limit| Window {
                        limit,
                        log: VecDeque::new(),
                        total: 0,
                    })
                    .collect(),
                blocked_until: None,
            }),
            shared: None,
        }
    }

    /// Counts this limiter's weight limits under `weight` and its order
    /// limits under `orders` in the store [`set_share`] installed, if any
    /// (else unchanged): the venue's scopes (Binance: weight per IP and
    /// host, orders per account; eToro: per key and pool).
    pub fn shared_as(self, weight: Scope, orders: Scope) -> Self {
        match share() {
            Some(c) => {
                let (w, o) = (weight.prefix(&c.ip_scope), orders.prefix(&c.ip_scope));
                self.with_store(c.store, w, o)
            }
            None => self,
        }
    }

    /// [`Self::shared_as`] with an explicit store and key prefixes.
    pub fn with_store(
        mut self,
        store: Arc<dyn WindowStore>,
        weight: String,
        orders: String,
    ) -> Self {
        self.shared = Some(Shared {
            store,
            weight,
            orders,
            down: Mutex::new((None, FailureStreak::default())),
        });
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain counters behind;
        // carrying on with them is safe.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits until a request costing `weight` and placing `orders` orders
    /// fits every limit, records it, and returns how long it waited: exactly
    /// zero if it didn't have to. Shared (module docs): once the local log
    /// admits it, the store must too; a store failure leaves it to the
    /// local log.
    pub async fn acquire(&self, weight: u64, orders: u64) -> Result<Duration, TooLarge> {
        let cost = |kind: Kind| match kind {
            Kind::Weight => weight,
            Kind::Orders => orders,
        };
        let started = Instant::now();
        let mut slept = false;
        loop {
            let (wake, limits) = {
                let mut s = self.lock();
                let now = Instant::now();
                let mut wake = s.blocked_until.filter(|b| *b > now).unwrap_or(now);
                for w in &mut s.windows {
                    let c = cost(w.limit.kind);
                    if c > w.limit.budget {
                        return Err(TooLarge {
                            kind: w.limit.kind,
                            cost: c,
                            budget: w.limit.budget,
                            window: w.limit.window,
                        });
                    }
                    w.expire(now);
                    wake = wake.max(w.fits_at(now, c));
                }
                let shared = self.shared.as_ref().filter(|sh| sh.usable(now));
                if wake <= now && shared.is_none() {
                    Self::record(&mut s, now, cost);
                    return Ok(Self::waited(slept, started, now));
                }
                (wake, s.windows.iter().map(|w| w.limit).collect::<Vec<_>>())
            };
            let now = Instant::now();
            if wake > now {
                tokio::time::sleep_until(wake).await;
                slept = true;
                continue;
            }
            let Some(sh) = self.shared.as_ref() else {
                continue;
            };
            let windows: Vec<SharedWindow> = limits
                .iter()
                .filter(|l| cost(l.kind) > 0)
                .map(|l| SharedWindow {
                    key: format!(
                        "{}:{}:{}",
                        sh.prefix(l.kind),
                        kind_name(l.kind),
                        l.window.as_millis()
                    ),
                    window: l.window,
                    budget: l.budget,
                    cost: cost(l.kind),
                })
                .collect();
            if windows.is_empty() {
                return Ok(self.record_now(cost, slept, started));
            }
            let answer =
                tokio::time::timeout(SHARE_TIMEOUT, sh.store.try_acquire(&windows, &sh.blocks()))
                    .await;
            match answer {
                Ok(Ok(Some(wait))) => {
                    sh.ok();
                    tokio::time::sleep(wait).await;
                    slept = true;
                }
                Ok(Ok(None)) => {
                    sh.ok();
                    return Ok(self.record_now(cost, slept, started));
                }
                Ok(Err(e)) => {
                    sh.failed(&e);
                    return Ok(self.record_now(cost, slept, started));
                }
                Err(_) => {
                    sh.failed(&"timed out");
                    return Ok(self.record_now(cost, slept, started));
                }
            }
        }
    }

    fn waited(slept: bool, started: Instant, now: Instant) -> Duration {
        if slept {
            now.duration_since(started)
        } else {
            Duration::ZERO
        }
    }

    fn record(s: &mut State, now: Instant, cost: impl Fn(Kind) -> u64) {
        for w in &mut s.windows {
            let c = cost(w.limit.kind);
            if c > 0 {
                w.log.push_back((now, c));
                w.total += c;
            }
        }
    }

    /// Records an admitted request in the local log now (after the store
    /// admitted it, or failed: another task may have been admitted since
    /// the local check, so the local total can pass its budget by a
    /// request; the store is the one that counts then).
    fn record_now(&self, cost: impl Fn(Kind) -> u64, slept: bool, started: Instant) -> Duration {
        let mut s = self.lock();
        let now = Instant::now();
        Self::record(&mut s, now, cost);
        Self::waited(slept, started, now)
    }

    /// The venue reports `used` of `kind` in its current `window`. If that
    /// is more than this limiter has counted, the difference is recorded
    /// now: someone else is spending the same budget.
    pub fn observe_used(&self, kind: Kind, window: Duration, used: u64) {
        let mut s = self.lock();
        let now = Instant::now();
        for w in s
            .windows
            .iter_mut()
            .filter(|w| w.limit.kind == kind && w.limit.window == window)
        {
            w.expire(now);
            if used > w.total {
                w.log.push_back((now, used - w.total));
                w.total = used;
            }
        }
    }

    /// Replaces the limits (say, with the venue's published ones). A limit
    /// with the same kind and window as an old one keeps its log, so what
    /// was spent still counts; others start empty.
    pub fn set_limits(&self, limits: impl IntoIterator<Item = Limit>) {
        let mut s = self.lock();
        let mut old = std::mem::take(&mut s.windows);
        s.windows = limits
            .into_iter()
            .map(|limit| {
                match old
                    .iter()
                    .position(|w| w.limit.kind == limit.kind && w.limit.window == limit.window)
                {
                    Some(i) => {
                        let mut w = old.swap_remove(i);
                        w.limit = limit;
                        w
                    }
                    None => Window {
                        limit,
                        log: VecDeque::new(),
                        total: 0,
                    },
                }
            })
            .collect();
    }

    /// The limits in force.
    pub fn limits(&self) -> Vec<Limit> {
        self.lock().windows.iter().map(|w| w.limit).collect()
    }

    /// Holds every request for `d` (the venue's `Retry-After`); shared,
    /// every process's requests in the weight scope too.
    pub fn block_for(&self, d: Duration) {
        {
            let mut s = self.lock();
            let until = Instant::now() + d;
            s.blocked_until = Some(s.blocked_until.map_or(until, |b| b.max(until)));
        }
        if let Some(sh) = &self.shared {
            sh.store.block(&format!("{}:block", sh.weight), d);
        }
    }

    /// What has been spent of `kind` in the last `window`, by this
    /// limiter's count (venue reports included).
    pub fn used(&self, kind: Kind, window: Duration) -> Option<u64> {
        let mut s = self.lock();
        let now = Instant::now();
        s.windows
            .iter_mut()
            .find(|w| w.limit.kind == kind && w.limit.window == window)
            .map(|w| {
                w.expire(now);
                w.total
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    fn weight(budget: u64) -> Limit {
        Limit {
            kind: Kind::Weight,
            window: MIN,
            budget,
        }
    }

    #[test]
    fn headroom_rounds_down() {
        let l = Limit::with_headroom(Kind::Weight, MIN, 6000, 0.8);
        assert_eq!(l.budget, 4800);
        assert_eq!(Limit::with_headroom(Kind::Orders, MIN, 7, 0.5).budget, 3);
    }

    /// On a real clock too: taking the lock is not a wait. (Seen live:
    /// every request was reported as held for 0 ms.)
    #[tokio::test]
    async fn no_wait_is_exactly_zero_on_a_real_clock() {
        let l = RateLimiter::new([weight(10)]);
        for _ in 0..5 {
            assert_eq!(l.acquire(1, 0).await, Ok(Duration::ZERO));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn within_budget_does_not_wait() {
        let l = RateLimiter::new([weight(10)]);
        assert_eq!(l.acquire(6, 0).await, Ok(Duration::ZERO));
        assert_eq!(l.acquire(4, 0).await, Ok(Duration::ZERO));
        assert_eq!(l.used(Kind::Weight, MIN), Some(10));
    }

    /// 6 at t=0, 6 more would make 12 > 10: it waits until the first 6
    /// leave the window, at t=60 s exactly.
    #[tokio::test(start_paused = true)]
    async fn over_budget_waits_for_the_window_to_slide() {
        let l = RateLimiter::new([weight(10)]);
        l.acquire(6, 0).await.unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(l.acquire(6, 0).await, Ok(Duration::from_secs(50)));
        assert_eq!(l.used(Kind::Weight, MIN), Some(6));
    }

    /// Only as much of the log as needed must expire: with 3 at t=0, 3 at
    /// t=20 and 3 at t=40, a cost of 4 (budget 10) needs 2 freed, so it
    /// waits for the first entry only, until t=60.
    #[tokio::test(start_paused = true)]
    async fn waits_only_for_enough_to_expire() {
        let l = RateLimiter::new([weight(10)]);
        for _ in 0..3 {
            l.acquire(3, 0).await.unwrap();
            tokio::time::advance(Duration::from_secs(20)).await;
        }
        // Now t=60: the t=0 entry has just left; 6 used, 4 fits at once.
        assert_eq!(l.acquire(4, 0).await, Ok(Duration::ZERO));
        // 10 used; 3 more waits for the t=20 entry, 20 s away.
        assert_eq!(l.acquire(3, 0).await, Ok(Duration::from_secs(20)));
    }

    /// The property that matters against Binance's fixed minutes: however
    /// requests arrive, no 60 s span (so no fixed minute) holds more than
    /// the budget.
    #[tokio::test(start_paused = true)]
    async fn no_window_ever_exceeds_the_budget() {
        let l = RateLimiter::new([weight(100)]);
        let start = Instant::now();
        let mut sent: Vec<(Duration, u64)> = Vec::new();
        // A fixed pseudo-random pattern of costs and gaps.
        let mut x: u64 = 7;
        for _ in 0..400 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let cost = 1 + (x >> 33) % 20;
            let gap = Duration::from_millis((x >> 45) % 3000);
            tokio::time::advance(gap).await;
            l.acquire(cost, 0).await.unwrap();
            sent.push((Instant::now().duration_since(start), cost));
        }
        for (i, (t0, _)) in sent.iter().enumerate() {
            let in_window: u64 = sent[i..]
                .iter()
                .take_while(|(t, _)| *t < *t0 + MIN)
                .map(|(_, c)| c)
                .sum();
            assert!(in_window <= 100, "{in_window} in the 60 s from {t0:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_larger_than_the_budget_is_refused() {
        let l = RateLimiter::new([weight(10)]);
        assert!(l.acquire(11, 0).await.is_err());
        assert_eq!(l.used(Kind::Weight, MIN), Some(0), "nothing recorded");
    }

    /// Orders count only against order limits, weight only against weight.
    #[tokio::test(start_paused = true)]
    async fn each_kind_has_its_own_limits() {
        let tens = Duration::from_secs(10);
        let l = RateLimiter::new([
            weight(1000),
            Limit {
                kind: Kind::Orders,
                window: tens,
                budget: 2,
            },
        ]);
        l.acquire(1, 1).await.unwrap();
        l.acquire(1, 1).await.unwrap();
        // A non-order request isn't held back by the full order window...
        assert_eq!(l.acquire(20, 0).await, Ok(Duration::ZERO));
        // ...but a third order waits for the first to age out.
        assert_eq!(l.acquire(1, 1).await, Ok(tens));
    }

    /// The venue says 9 of 10 are used though we spent 2: the rest belongs
    /// to someone else, and the next 2 must wait.
    #[tokio::test(start_paused = true)]
    async fn the_venues_higher_count_wins() {
        let l = RateLimiter::new([weight(10)]);
        l.acquire(2, 0).await.unwrap();
        l.observe_used(Kind::Weight, MIN, 9);
        assert_eq!(l.used(Kind::Weight, MIN), Some(9));
        assert!(l.acquire(2, 0).await.unwrap() > Duration::ZERO);
        // A lower venue count changes nothing.
        let l = RateLimiter::new([weight(10)]);
        l.acquire(5, 0).await.unwrap();
        l.observe_used(Kind::Weight, MIN, 1);
        assert_eq!(l.used(Kind::Weight, MIN), Some(5));
    }

    /// New limits keep what was already spent in matching windows.
    #[tokio::test(start_paused = true)]
    async fn new_limits_keep_the_spending_history() {
        let l = RateLimiter::new([weight(10)]);
        l.acquire(8, 0).await.unwrap();
        l.set_limits([
            weight(20),
            Limit {
                kind: Kind::Orders,
                window: Duration::from_secs(10),
                budget: 5,
            },
        ]);
        assert_eq!(l.used(Kind::Weight, MIN), Some(8));
        assert_eq!(l.used(Kind::Orders, Duration::from_secs(10)), Some(0));
        // 8 + 12 = 20 fits the new budget at once.
        assert_eq!(l.acquire(12, 0).await, Ok(Duration::ZERO));
        assert_eq!(l.limits().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_holds_every_request() {
        let l = RateLimiter::new([weight(10)]);
        l.block_for(Duration::from_secs(30));
        assert_eq!(l.acquire(1, 0).await, Ok(Duration::from_secs(30)));
        assert_eq!(
            l.acquire(1, 0).await,
            Ok(Duration::ZERO),
            "block has passed"
        );
    }

    /// The store's semantics in memory: one log per key on the tokio
    /// clock, blocks as deadlines; `fail` makes every call an error;
    /// `calls` counts them.
    #[derive(Default)]
    struct FakeStore {
        logs: Mutex<std::collections::HashMap<String, VecDeque<(Instant, u64)>>>,
        blocks: Mutex<std::collections::HashMap<String, Instant>>,
        fail: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicU32,
    }

    #[async_trait]
    impl WindowStore for FakeStore {
        async fn try_acquire(
            &self,
            windows: &[SharedWindow],
            blocks: &[String],
        ) -> std::io::Result<Option<Duration>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("down"));
            }
            let now = Instant::now();
            let mut wait = Duration::ZERO;
            for b in blocks {
                if let Some(until) = self.blocks.lock().unwrap().get(b) {
                    wait = wait.max(until.saturating_duration_since(now));
                }
            }
            let mut logs = self.logs.lock().unwrap();
            for w in windows {
                let log = logs.entry(w.key.clone()).or_default();
                log.retain(|(t, _)| now.duration_since(*t) < w.window);
                let total: u64 = log.iter().map(|(_, c)| c).sum();
                let over = (total + w.cost).saturating_sub(w.budget);
                let mut freed = 0;
                for (t, c) in log.iter() {
                    if over == 0 {
                        break;
                    }
                    freed += c;
                    if freed >= over {
                        wait = wait.max(*t + w.window - now);
                        break;
                    }
                }
            }
            if wait > Duration::ZERO {
                return Ok(Some(wait));
            }
            for w in windows {
                logs.entry(w.key.clone())
                    .or_default()
                    .push_back((now, w.cost));
            }
            Ok(None)
        }

        fn block(&self, block: &str, d: Duration) {
            self.blocks
                .lock()
                .unwrap()
                .insert(block.to_owned(), Instant::now() + d);
        }
    }

    fn shared(store: &Arc<FakeStore>, budget: u64) -> RateLimiter {
        RateLimiter::new([weight(budget)]).with_store(
            store.clone(),
            "ip:vps-1@api.binance.com".into(),
            "key:abc@api.binance.com".into(),
        )
    }

    /// Two bots on one scope, budget 10 each: A spends 8 at t=0; B's 5
    /// fits its own log but not the shared one (8 + 5 > 10), so B waits
    /// for A's entry to leave, at t=60 s. B's own log counts its request.
    #[tokio::test(start_paused = true)]
    async fn bots_on_one_scope_share_the_window() {
        let store = Arc::new(FakeStore::default());
        let (a, b) = (shared(&store, 10), shared(&store, 10));
        assert_eq!(a.acquire(8, 0).await, Ok(Duration::ZERO));
        assert_eq!(b.acquire(5, 0).await, Ok(MIN));
        assert_eq!(b.used(Kind::Weight, MIN), Some(5));
        let keys: Vec<String> = store.logs.lock().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["ip:vps-1@api.binance.com:weight:60000"]);
        // Alone, B would not have waited.
        let alone = RateLimiter::new([weight(10)]);
        assert_eq!(alone.acquire(8, 0).await, Ok(Duration::ZERO));
    }

    /// A store failure lets the request go by the local log at once and
    /// leaves the store alone for SHARE_RETRY (no call meanwhile); then it
    /// is asked again. The local log still holds the budget.
    #[tokio::test(start_paused = true)]
    async fn a_failed_store_falls_back_to_the_local_log() {
        let store = Arc::new(FakeStore::default());
        store.fail.store(true, Ordering::Relaxed);
        let l = shared(&store, 10);
        assert_eq!(l.acquire(4, 0).await, Ok(Duration::ZERO));
        assert_eq!(store.calls.load(Ordering::Relaxed), 1);
        assert_eq!(l.acquire(4, 0).await, Ok(Duration::ZERO));
        assert_eq!(store.calls.load(Ordering::Relaxed), 1, "skipped while down");
        // Local log: 8 of 10; 4 more waits for t=60 s (store still skipped).
        assert_eq!(l.acquire(4, 0).await, Ok(MIN));
        assert_eq!(store.calls.load(Ordering::Relaxed), 2, "retried after 30 s");
        store.fail.store(false, Ordering::Relaxed);
        tokio::time::advance(SHARE_RETRY).await;
        assert_eq!(l.acquire(1, 0).await, Ok(Duration::ZERO));
        assert_eq!(store.calls.load(Ordering::Relaxed), 3);
    }

    /// A store that never answers is a failure after SHARE_TIMEOUT, then
    /// skipped.
    #[tokio::test(start_paused = true)]
    async fn a_hung_store_times_out_to_the_local_log() {
        struct Hung;
        #[async_trait]
        impl WindowStore for Hung {
            async fn try_acquire(
                &self,
                _: &[SharedWindow],
                _: &[String],
            ) -> std::io::Result<Option<Duration>> {
                std::future::pending().await
            }
            fn block(&self, _: &str, _: Duration) {}
        }
        let l = RateLimiter::new([weight(10)]).with_store(Arc::new(Hung), "w".into(), "o".into());
        let t0 = Instant::now();
        // The store's time isn't a rate wait: reported as none.
        assert_eq!(l.acquire(1, 0).await, Ok(Duration::ZERO));
        assert_eq!(t0.elapsed(), SHARE_TIMEOUT);
        assert_eq!(l.acquire(1, 0).await, Ok(Duration::ZERO));
        assert_eq!(t0.elapsed(), SHARE_TIMEOUT, "skipped now");
    }

    /// One bot's Retry-After holds the other's requests on the scope.
    #[tokio::test(start_paused = true)]
    async fn a_retry_after_holds_the_whole_scope() {
        let store = Arc::new(FakeStore::default());
        let (a, b) = (shared(&store, 10), shared(&store, 10));
        a.block_for(Duration::from_secs(30));
        assert_eq!(b.acquire(1, 0).await, Ok(Duration::from_secs(30)));
    }

    /// Orders go under their own scope (Binance: per account), weight under
    /// the IP's; a request costing no orders never touches the order key.
    #[tokio::test(start_paused = true)]
    async fn weight_and_orders_count_in_their_own_scopes() {
        let store = Arc::new(FakeStore::default());
        let orders = Limit {
            kind: Kind::Orders,
            window: Duration::from_secs(10),
            budget: 5,
        };
        let l = RateLimiter::new([weight(10), orders]).with_store(
            store.clone(),
            "ip:vps-1@h".into(),
            "key:k@h".into(),
        );
        l.acquire(1, 0).await.unwrap();
        l.acquire(1, 1).await.unwrap();
        let logs = store.logs.lock().unwrap();
        assert_eq!(logs["ip:vps-1@h:weight:60000"].len(), 2);
        assert_eq!(logs["key:k@h:orders:10000"].len(), 1);
    }

    /// A key scope holds a digest, never the key; IP scopes carry the
    /// configured name and the host; all keys share one hash tag.
    #[test]
    fn scopes_never_hold_a_key() {
        let Scope::Key { id } = Scope::key(&["SECRETKEY1", "SECRETKEY2"], "etoro-market") else {
            panic!("not a key scope");
        };
        assert!(!id.contains("SECRET"), "{id}");
        assert_eq!(id.len(), 32 + "@etoro-market".len());
        assert_ne!(Scope::key(&["a", "b"], "x"), Scope::key(&["ab", ""], "x"));
        assert_eq!(
            Scope::Ip {
                host: "api.binance.com".into()
            }
            .prefix("vps-1"),
            "tradebot:{rate}:ip:vps-1@api.binance.com"
        );
        assert!(
            Scope::key(&["k"], "h")
                .prefix("x")
                .starts_with("tradebot:{rate}:key:")
        );
    }

    /// A share outside (0, 1] is refused and leaves the one in force.
    /// (Setting a valid one would change every other test's limits: the
    /// share is process-wide; the scaling itself is `with_headroom`'s.)
    #[test]
    fn a_bad_rate_budget_is_refused() {
        for bad in [0.0, -0.1, 1.01, f64::NAN] {
            assert!(set_headroom(bad).is_err(), "{bad}");
        }
        assert_eq!(headroom(), DEFAULT_HEADROOM);
        assert_eq!(
            Limit::with_headroom(Kind::Weight, MIN, 6000, 0.4).budget,
            2400
        );
    }
}
