//! Reservations of one venue account kept in Redis, for bots on different
//! machines (`[limits] share_url`): the same [`ReservationStore`] the
//! per-machine folder ([`crate::account_share::FileStore`]) is, so the
//! counting rule ([`crate::account_share`], What counts) is the one code
//! path for both.
//!
//! **Keys** (all under one hash tag, so a Redis Cluster keeps them on one
//! slot): `tradebot:share:{<account>}:res` = a hash, field = owner, value
//! = that owner's reservations as JSON (the file backend's format: amounts
//! are decimal strings); `…:alive:<owner>` = the owner's heartbeat, set
//! with a [`ALIVE_TTL`] expiry and renewed every [`HEARTBEAT_EVERY`] from
//! a task; `…:lock` = the check-and-reserve lock. `<account>` = the
//! SHA-256 the caller makes of the key values, network and venue: never
//! the key itself.
//!
//! **Atomic check-and-reserve, exact.** Redis's Lua numbers are doubles:
//! exact integers only to 2^53, so summing amounts in a script would mean
//! a fixed scale (8 dp gives a ceiling of ~9·10^7 in the quote) and a
//! second, float-shaped copy of the counting rule. Instead the sum is done
//! in Rust, in `Decimal`, under a lease: `SET lock <random token> NX PX`
//! ([`LOCK_LEASE`]), read every owner's reservations and heartbeat, decide,
//! then write through one script that applies the writes only if the lock
//! still holds our token (and releases it). Only string compares and
//! `HSET`s happen in Lua. A lease that ran out while we decided (a stall
//! longer than [`LOCK_LEASE`]) makes the write a no-op and the order is
//! refused: someone else may have reserved meanwhile. The fence holds
//! because every reservation that adds goes through the lock; writes that
//! only end reservations (an order of ours finished) need no lock, since
//! a reader that missed one counted more, never less.
//!
//! **Liveness.** No file lock across machines: an owner whose heartbeat
//! key expired is dead; its working reservations are marked ended at
//! discovery (written back under the lock, only if its heartbeat is still
//! missing at that instant, so a live owner whose renewal was late is
//! never overwritten) and age out as on the file backend. An owner that
//! can't reach Redis for [`ALIVE_TTL`] is taken for dead by the others,
//! which then stop counting its unfilled reservations; its own opening
//! orders are refused meanwhile (Redis unreachable), and orders already on
//! the venue are still counted through the others' account reads.
//!
//! **Time.** Ended reservations are compared with read times across
//! machines, so every bot stamps them with Redis's clock (`TIME`, offset
//! measured at open and at each heartbeat), not its own: a skew between
//! machines would otherwise stretch or cut [`SETTLE_MARGIN`](crate::account_share::SETTLE_MARGIN).
//!
//! **Rate limits** ([`RedisWindows`], `[exchange] rate_limit_share`): the
//! same Redis also holds the request-rate window logs bots on one IP or
//! key share ([`crate::rate_limit`], Shared). One sorted set per scope and
//! limit, `tradebot:{rate}:<scope>:<kind>:<window ms>`, member
//! `<request id>:<cost>`, score = Redis's clock in ms; checked, trimmed and
//! appended by one script ([`RATE_ACQUIRE`]), so no lease is needed: costs
//! are small integers, exact in Lua's doubles. Keys expire a window after
//! their last request. A Retry-After = `…:block` with that expiry.
//! Failures there fall back to the local limiter (not closed: see
//! `rate_limit`).
//!
//! **Failures.** Redis unreachable, a timeout, the lock busy past
//! [`LOCK_WAIT`], a lost lease: the check fails and the cap refuses opening
//! orders (`SHARE_FAILED`, warned once per streak). Fail closed.

use crate::account_share::{
    Clock, Decide, OwnerEntry, OwnerFile, Reservation, ReservationStore, tidy,
};
use async_trait::async_trait;
use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long an owner's heartbeat lives without renewal.
pub const ALIVE_TTL: Duration = Duration::from_secs(15);
/// How often an owner renews its heartbeat (three chances per TTL).
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// How long the check-and-reserve lock is held at most: far above one
/// read and one write at [`RESPONSE_TIMEOUT`] each.
pub const LOCK_LEASE: Duration = Duration::from_secs(10);
/// How long a check waits for another bot's lock before refusing.
pub const LOCK_WAIT: Duration = Duration::from_secs(3);
/// Connection and per-command timeouts: a stalled Redis refuses orders
/// within seconds rather than holding the engine.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Writes ours, and dead owners' tidied lists, if the lock still holds our
/// token; renews our heartbeat; releases the lock. No arithmetic.
/// KEYS: 1 lock, 2 reservations hash, 3 our heartbeat, 4.. each dead
/// owner's heartbeat (same order as their ARGV pairs). ARGV: 1 token, 2
/// heartbeat ms, 3 our field, 4 our JSON ('' = unchanged), then per dead
/// owner its field and JSON ('' = delete). Returns 1, or 0 (lease lost:
/// nothing written).
const FENCED_WRITE: &str = r"
if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
if ARGV[4] ~= '' then redis.call('HSET', KEYS[2], ARGV[3], ARGV[4]) end
redis.call('SET', KEYS[3], '1', 'PX', ARGV[2])
local k = 4
for i = 5, #ARGV, 2 do
  if redis.call('EXISTS', KEYS[k]) == 0 then
    if ARGV[i + 1] == '' then
      redis.call('HDEL', KEYS[2], ARGV[i])
    else
      redis.call('HSET', KEYS[2], ARGV[i], ARGV[i + 1])
    end
  end
  k = k + 1
end
redis.call('DEL', KEYS[1])
return 1
";

/// Releases the lock if it is still ours (after a failure).
const RELEASE: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) end
return 0
";

/// The shared rate-limit check-and-append, on Redis's clock. KEYS: the
/// window logs (n of them), then the block keys. ARGV: 1 n, then per log
/// its window ms, budget and cost, then the request id. Drops entries a
/// window old (score ≤ now − window, as the local log does), then: a
/// block key alive or a log whose total + cost passes the budget →
/// answers the ms to wait (the block's PTTL; the oldest entries that must
/// leave: entry + window − now), writing nothing; else appends `id:cost`
/// at now to every log, sets each to expire a window later, answers 0.
pub const RATE_ACQUIRE: &str = r"
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
local n = tonumber(ARGV[1])
local wait = 0
for i = n + 1, #KEYS do
  local ttl = redis.call('PTTL', KEYS[i])
  if ttl > wait then wait = ttl end
end
for i = 1, n do
  local win = tonumber(ARGV[2 + (i - 1) * 3])
  local budget = tonumber(ARGV[3 + (i - 1) * 3])
  local cost = tonumber(ARGV[4 + (i - 1) * 3])
  redis.call('ZREMRANGEBYSCORE', KEYS[i], '-inf', now - win)
  local entries = redis.call('ZRANGE', KEYS[i], 0, -1, 'WITHSCORES')
  local total = 0
  for j = 1, #entries, 2 do
    total = total + tonumber(string.match(entries[j], ':(%d+)$'))
  end
  local over = total + cost - budget
  if over > 0 then
    local freed = 0
    local w = win
    for j = 1, #entries, 2 do
      freed = freed + tonumber(string.match(entries[j], ':(%d+)$'))
      if freed >= over then
        w = tonumber(entries[j + 1]) + win - now
        break
      end
    end
    if w > wait then wait = w end
  end
end
if wait > 0 then return wait end
local id = ARGV[#ARGV]
for i = 1, n do
  local win = tonumber(ARGV[2 + (i - 1) * 3])
  local cost = ARGV[4 + (i - 1) * 3]
  redis.call('ZADD', KEYS[i], now, id .. ':' .. cost)
  redis.call('PEXPIRE', KEYS[i], win)
end
return 0
";

/// Holds a scope: KEYS[1] the block key, ARGV[1] ms. Only lengthens a
/// block already set (PTTL −2 = none, −1 = no expiry: never set here).
const RATE_BLOCK: &str = r"
if redis.call('PTTL', KEYS[1]) < tonumber(ARGV[1]) then
  redis.call('SET', KEYS[1], '1', 'PX', ARGV[1])
end
return 1
";

/// The shared rate-limit logs in Redis (module docs, Rate limits).
pub struct RedisWindows {
    conn: ConnectionManager,
}

impl std::fmt::Debug for RedisWindows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RedisWindows")
    }
}

impl RedisWindows {
    /// Connects (the `share_url` rules: [`check_url`]) and checks the server
    /// answers the script (a first call on a key nobody uses). Needs a
    /// tokio runtime.
    pub async fn open(url: &str, password: Option<&SharePassword>) -> io::Result<Self> {
        let store = Self {
            conn: connect(url, password).await?,
        };
        let probe = crate::rate_limit::SharedWindow {
            key: format!("tradebot:{{rate}}:probe:{}", uuid::Uuid::new_v4().simple()),
            window: Duration::from_millis(1000),
            budget: 1,
            cost: 1,
        };
        use crate::rate_limit::WindowStore;
        store.try_acquire(&[probe], &[]).await?;
        Ok(store)
    }
}

#[async_trait]
impl crate::rate_limit::WindowStore for RedisWindows {
    async fn try_acquire(
        &self,
        windows: &[crate::rate_limit::SharedWindow],
        blocks: &[String],
    ) -> io::Result<Option<Duration>> {
        let script = redis::Script::new(RATE_ACQUIRE);
        let mut call = script.prepare_invoke();
        for w in windows {
            call.key(&w.key);
        }
        for b in blocks {
            call.key(b);
        }
        call.arg(windows.len());
        for w in windows {
            call.arg(ms(w.window)).arg(w.budget).arg(w.cost);
        }
        call.arg(uuid::Uuid::new_v4().simple().to_string());
        let mut conn = self.conn.clone();
        let wait: i64 = call.invoke_async(&mut conn).await.map_err(other)?;
        Ok((wait > 0).then(|| Duration::from_millis(wait.unsigned_abs())))
    }

    fn block(&self, block: &str, d: Duration) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut conn = self.conn.clone();
        let (key, d) = (block.to_owned(), ms(d).max(1));
        rt.spawn(async move {
            let r: redis::RedisResult<i64> = redis::Script::new(RATE_BLOCK)
                .key(key)
                .arg(d)
                .invoke_async(&mut conn)
                .await;
            if let Err(e) = r {
                tracing::debug!(error = %e, "shared rate block not written");
            }
        });
    }
}

/// Why a `share_url` is refused (checked at config load, and again at
/// open): not `redis://` / `rediss://`; plain `redis://` to a host that
/// isn't loopback; a password in the URL (it comes from the env var
/// only); certificate checks turned off (`#insecure`); unparsable.
///
/// Why TLS off loopback: the amounts aren't secret, but the reservations
/// are what keeps the bots under the cap. Anyone on the path of a plain
/// connection can answer a read with no reservations (bots overshoot) or
/// fill it with fake ones (bots refuse everything), and the password
/// itself would cross the network in clear. TLS authenticates the server
/// and protects the replies; on loopback there is no path to be on.
pub fn check_url(url: &str) -> Result<(), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "share_url must start with redis:// or rediss://".to_owned())?;
    if !matches!(scheme, "redis" | "rediss") {
        return Err("share_url must start with redis:// or rediss://".into());
    }
    if url.contains('#') {
        return Err(
            "share_url must not carry a #fragment (#insecure would turn certificate checks off)"
                .into(),
        );
    }
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    if userinfo.is_some_and(|u| u.contains(':')) {
        return Err(
            "share_url must not carry a password: it is read from the env var named by share_password_env"
                .into(),
        );
    }
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    if host.is_empty() {
        return Err("share_url has no host".into());
    }
    if scheme == "redis" && !is_loopback(host) {
        return Err(format!(
            "share_url: plain redis:// only to a loopback host (got {host}); use rediss:// (TLS)"
        ));
    }
    redis::Client::open(url)
        .map(|_| ())
        .map_err(|e| format!("share_url: {e}"))
}

/// Whether `host` names this machine only.
pub fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A password that never shows in logs or `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct SharePassword(String);

impl SharePassword {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
}

impl std::fmt::Debug for SharePassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharePassword(…)")
    }
}

/// This bot's place among an account's reservations in Redis.
pub struct RedisStore {
    conn: ConnectionManager,
    prefix: String,
    owner: String,
    quote: String,
    clock: Clock,
    heartbeat: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for RedisStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisStore")
            .field("prefix", &self.prefix)
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

fn local_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Redis's clock minus ours (ms), from `TIME` taken halfway through.
async fn clock_offset(conn: &mut ConnectionManager) -> redis::RedisResult<i64> {
    let before = local_ms();
    let (secs, micros): (i64, i64) = redis::cmd("TIME").query_async(conn).await?;
    let after = local_ms();
    let server = secs.saturating_mul(1000).saturating_add(micros / 1000);
    Ok(server - (before + after) / 2)
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("redis: {e}"))
}

/// Connects to `url` (checked by [`check_url`]) with `password` (from the
/// env var), with [`CONNECT_TIMEOUT`] / [`RESPONSE_TIMEOUT`] and one retry
/// per command: the connection every use of the share Redis opens.
pub(crate) async fn connect(
    url: &str,
    password: Option<&SharePassword>,
) -> io::Result<ConnectionManager> {
    check_url(url).map_err(io::Error::other)?;
    let mut info = redis::IntoConnectionInfo::into_connection_info(url).map_err(other)?;
    if let Some(p) = password {
        let settings = info.redis_settings().clone().set_password(&p.0);
        info = info.set_redis_settings(settings);
    }
    let client = redis::Client::open(info).map_err(other)?;
    let config = redis::aio::ConnectionManagerConfig::new()
        .set_connection_timeout(Some(CONNECT_TIMEOUT))
        .set_response_timeout(Some(RESPONSE_TIMEOUT))
        .set_number_of_retries(1);
    tokio::time::timeout(
        CONNECT_TIMEOUT * 2,
        client.get_connection_manager_with_config(config),
    )
    .await
    .map_err(|_| other("connect timed out"))?
    .map_err(other)
}

impl RedisStore {
    /// Connects to `url` (checked by [`check_url`]) with `password` (from
    /// the env var), joins account `account` (the caller's hash) as a new
    /// owner counting in `quote`, writes its heartbeat and an empty list,
    /// and starts the heartbeat task. Needs a tokio runtime.
    pub async fn open(
        url: &str,
        password: Option<&SharePassword>,
        account: &str,
        quote: &str,
    ) -> io::Result<Self> {
        let mut conn = connect(url, password).await?;
        let offset = Arc::new(AtomicI64::new(
            clock_offset(&mut conn).await.map_err(other)?,
        ));
        let read = offset.clone();
        let clock = Clock::from_fn(move || local_ms().saturating_add(read.load(Ordering::Relaxed)));
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let owner = format!(
            "{}-p{}-{}-{n}",
            uuid::Uuid::new_v4().simple(),
            std::process::id(),
            clock.now()
        );
        let prefix = format!("tradebot:share:{{{account}}}");
        let store = Self {
            heartbeat: tokio::spawn(heartbeat(
                conn.clone(),
                format!("{prefix}:alive:{owner}"),
                offset,
            )),
            conn,
            prefix,
            owner,
            quote: quote.to_owned(),
            clock,
        };
        store.publish(&[]).await?;
        Ok(store)
    }

    fn key(&self, what: &str) -> String {
        format!("{}:{what}", self.prefix)
    }

    fn alive_key(&self, owner: &str) -> String {
        format!("{}:alive:{owner}", self.prefix)
    }

    fn body(&self, own: &[Reservation]) -> io::Result<String> {
        serde_json::to_string(&OwnerFile::new(&self.quote, own)).map_err(other)
    }

    /// Takes the lock: `SET NX PX` with a fresh token, retried every
    /// 25 ms for [`LOCK_WAIT`].
    async fn lock(&self) -> io::Result<String> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let deadline = tokio::time::Instant::now() + LOCK_WAIT;
        let mut conn = self.conn.clone();
        loop {
            let got: Option<String> = redis::cmd("SET")
                .arg(self.key("lock"))
                .arg(&token)
                .arg("NX")
                .arg("PX")
                .arg(ms(LOCK_LEASE))
                .query_async(&mut conn)
                .await
                .map_err(other)?;
            if got.is_some() {
                return Ok(token);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(other("reservations lock busy (another bot holds it)"));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn release(&self, token: &str) {
        let mut conn = self.conn.clone();
        let _: redis::RedisResult<i64> = redis::Script::new(RELEASE)
            .key(self.key("lock"))
            .arg(token)
            .invoke_async(&mut conn)
            .await;
    }

    /// Every owner's entry and whether its heartbeat is alive, ours left
    /// out.
    async fn entries(&self) -> io::Result<Vec<OwnerEntry>> {
        let mut conn = self.conn.clone();
        let all: Vec<(String, String)> = conn.hgetall(self.key("res")).await.map_err(other)?;
        let others: Vec<(String, String)> =
            all.into_iter().filter(|(o, _)| *o != self.owner).collect();
        let mut pipe = redis::pipe();
        for (o, _) in &others {
            pipe.exists(self.alive_key(o));
        }
        let alive: Vec<bool> = if others.is_empty() {
            Vec::new()
        } else {
            pipe.query_async(&mut conn).await.map_err(other)?
        };
        Ok(others
            .into_iter()
            .zip(alive)
            .map(|((owner, body), alive)| OwnerEntry {
                owner,
                alive,
                file: serde_json::from_str::<OwnerFile>(&body).map_err(|e| e.to_string()),
            })
            .collect())
    }

    async fn reserve_locked(&self, token: &str, decide: &mut Decide<'_>) -> io::Result<bool> {
        let entries = self.entries().await?;
        let tidied = tidy(entries, self.clock.now())?;
        let mine = decide(&tidied.counted);
        let fenced = redis::Script::new(FENCED_WRITE);
        let mut script = fenced.prepare_invoke();
        script
            .key(self.key("lock"))
            .key(self.key("res"))
            .key(self.alive_key(&self.owner));
        for (owner, _) in &tidied.rewrite {
            script.key(self.alive_key(owner));
        }
        script
            .arg(token)
            .arg(ms(ALIVE_TTL))
            .arg(&self.owner)
            .arg(match &mine {
                Some(own) => self.body(own)?,
                None => String::new(),
            });
        for (owner, file) in &tidied.rewrite {
            script.arg(owner).arg(match file {
                Some(f) => serde_json::to_string(f).map_err(other)?,
                None => String::new(),
            });
        }
        let mut conn = self.conn.clone();
        let done: i64 = script.invoke_async(&mut conn).await.map_err(other)?;
        if done != 1 {
            return Err(other(
                "reservations lock lost before the write (stalled past its lease)",
            ));
        }
        Ok(mine.is_some())
    }
}

#[async_trait]
impl ReservationStore for RedisStore {
    fn owner(&self) -> &str {
        &self.owner
    }

    fn quote(&self) -> &str {
        &self.quote
    }

    fn clock(&self) -> Clock {
        self.clock.clone()
    }

    async fn reserve(&self, decide: &mut Decide<'_>) -> io::Result<bool> {
        let token = self.lock().await?;
        let out = self.reserve_locked(&token, decide).await;
        if out.is_err() {
            self.release(&token).await;
        }
        out
    }

    async fn publish(&self, own: &[Reservation]) -> io::Result<()> {
        let body = self.body(own)?;
        let mut conn = self.conn.clone();
        redis::pipe()
            .atomic()
            .hset(self.key("res"), &self.owner, body)
            .ignore()
            .cmd("SET")
            .arg(self.alive_key(&self.owner))
            .arg("1")
            .arg("PX")
            .arg(ms(ALIVE_TTL))
            .ignore()
            .query_async::<()>(&mut conn)
            .await
            .map_err(other)
    }

    fn close(&self, own: &[Reservation]) {
        // Best effort, in the background: the run is ending. Whatever is
        // left is ended by the others once the heartbeat expires.
        self.heartbeat.abort();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(body) = self.body(own) else {
            return;
        };
        let mut conn = self.conn.clone();
        let res = self.key("res");
        let owner = self.owner.clone();
        let alive = self.alive_key(&self.owner);
        handle.spawn(async move {
            let r: redis::RedisResult<()> = redis::pipe()
                .atomic()
                .hset(res, owner, body)
                .ignore()
                .del(alive)
                .ignore()
                .query_async(&mut conn)
                .await;
            if let Err(e) = r {
                tracing::debug!(error = %e, "account reservations not closed in redis at exit");
            }
        });
    }
}

impl Drop for RedisStore {
    fn drop(&mut self) {
        self.heartbeat.abort();
    }
}

/// Renews `key` every [`HEARTBEAT_EVERY`] and re-measures the clock
/// offset; a failure warns once per streak (the cap refuses meanwhile:
/// every check goes to Redis too).
async fn heartbeat(mut conn: ConnectionManager, key: String, offset: Arc<AtomicI64>) {
    let mut streak = crate::streak::FailureStreak::default();
    let mut tick = tokio::time::interval(HEARTBEAT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let set: redis::RedisResult<()> = redis::cmd("SET")
            .arg(&key)
            .arg("1")
            .arg("PX")
            .arg(ms(ALIVE_TTL))
            .query_async(&mut conn)
            .await;
        let measured = match set {
            Ok(()) => clock_offset(&mut conn).await,
            Err(e) => Err(e),
        };
        match measured {
            Ok(o) => {
                offset.store(o, Ordering::Relaxed);
                if let Some(n) = streak.ok() {
                    tracing::info!(failures = n, "account reservations heartbeat works again");
                }
            }
            Err(e) => {
                if streak.fail() {
                    tracing::warn!(error = %e, "account reservations heartbeat failed: other bots will take this one for gone after 15 s");
                } else {
                    tracing::debug!(error = %e, "account reservations heartbeat failed again");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_redis_only_on_loopback_and_never_a_password_in_the_url() {
        assert!(check_url("redis://127.0.0.1:6379/0").is_ok());
        assert!(check_url("redis://localhost/2").is_ok());
        assert!(check_url("redis://[::1]:6379").is_ok());
        assert!(check_url("rediss://cache.example.net:6380/0").is_ok());
        assert!(check_url("rediss://bots@cache.example.net:6380/0").is_ok());
        let e = check_url("redis://10.0.0.5:6379").unwrap_err();
        assert!(e.contains("rediss"), "{e}");
        let e = check_url("rediss://:hunter2@cache.example.net").unwrap_err();
        assert!(e.contains("password") && !e.contains("hunter2"), "{e}");
        assert!(check_url("rediss://u:p@cache.example.net").is_err());
        assert!(check_url("rediss://cache.example.net/#insecure").is_err());
        assert!(check_url("http://cache.example.net").is_err());
        assert!(check_url("rediss:///0").is_err());
    }

    #[test]
    fn the_password_never_prints() {
        let p = SharePassword::new("hunter2");
        assert!(!format!("{p:?}").contains("hunter2"));
    }

    /// The fenced write's Lua against a fake `redis.call` over a table (no
    /// server; Lua 5.4 here, 5.1 in Redis: the script uses nothing that
    /// differs). Returns the reply, the hash after, whether our heartbeat
    /// was set, and whether the lock is gone.
    fn run_fenced(
        lock: Option<&str>,
        hash: &[(&str, &str)],
        alive: &[&str],
        keys: &[&str],
        args: &[&str],
    ) -> (i64, Vec<(String, String)>, bool, bool) {
        let lua = mlua::Lua::new();
        let store = lua.create_table().unwrap();
        if let Some(l) = lock {
            store.set("lock", l).unwrap();
        }
        let h = lua.create_table().unwrap();
        for (k, v) in hash {
            h.set(*k, *v).unwrap();
        }
        store.set("res", h).unwrap();
        for a in alive {
            store.set(*a, "1").unwrap();
        }
        lua.globals().set("store", store).unwrap();
        lua.load(
            r#"
            redis = { call = function(cmd, key, a, b, ...)
              if cmd == 'GET' then return store[key] or false end
              if cmd == 'SET' then store[key] = a; return 'OK' end
              if cmd == 'DEL' then store[key] = nil; return 1 end
              if cmd == 'EXISTS' then return store[key] and 1 or 0 end
              if cmd == 'HSET' then store[key][a] = b; return 1 end
              if cmd == 'HDEL' then store[key][a] = nil; return 1 end
              error('unexpected ' .. cmd)
            end }
            "#,
        )
        .exec()
        .unwrap();
        lua.globals().set("KEYS", keys.to_vec()).unwrap();
        lua.globals().set("ARGV", args.to_vec()).unwrap();
        let reply: i64 = lua.load(FENCED_WRITE).eval().unwrap();
        let store: mlua::Table = lua.globals().get("store").unwrap();
        let res: mlua::Table = store.get("res").unwrap();
        let mut after: Vec<(String, String)> = res.pairs().map(|p| p.unwrap()).collect();
        after.sort();
        let ours_alive = store.get::<Option<String>>("alive:me").unwrap().is_some();
        let unlocked = store.get::<Option<String>>("lock").unwrap().is_none();
        (reply, after, ours_alive, unlocked)
    }

    /// Lock held by our token: ours written, heartbeat set, the dead
    /// owner `d1` (heartbeat absent) rewritten and `d2` deleted, but `d3`
    /// (its heartbeat back meanwhile: alive after all) left alone; lock
    /// released. Lock held by another token: nothing written, lock kept.
    #[test]
    fn the_fenced_write_applies_only_under_our_lock() {
        let keys = [
            "lock", "res", "alive:me", "alive:d1", "alive:d2", "alive:d3",
        ];
        let args = [
            "tok", "15000", "me", "MINE", "d1", "D1-ENDED", "d2", "", "d3", "D3-ENDED",
        ];
        let hash = [("d1", "D1"), ("d2", "D2"), ("d3", "D3"), ("x", "X")];
        let (reply, after, alive, unlocked) =
            run_fenced(Some("tok"), &hash, &["alive:d3"], &keys, &args);
        assert_eq!(reply, 1);
        let want: Vec<(String, String)> =
            [("d1", "D1-ENDED"), ("d3", "D3"), ("me", "MINE"), ("x", "X")]
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect();
        assert_eq!(after, want);
        assert!(alive && unlocked);
        // Our list unchanged ('' = keep): only the heartbeat and tidying.
        let keep = ["tok", "15000", "me", ""];
        let (reply, after, _, _) =
            run_fenced(Some("tok"), &[("me", "OLD")], &[], &keys[..3], &keep);
        assert_eq!(reply, 1);
        assert_eq!(after, [("me".to_owned(), "OLD".to_owned())]);
        // Lease lost: someone else's token, or none.
        for lock in [Some("other"), None] {
            let (reply, after, alive, unlocked) = run_fenced(lock, &hash, &[], &keys, &args);
            assert_eq!(reply, 0);
            assert_eq!(after.len(), 4);
            assert!(after.contains(&("d1".to_owned(), "D1".to_owned())));
            assert!(!alive);
            assert_eq!(unlocked, lock.is_none());
        }
    }

    /// A sorted set after a run: key, (member, score) sorted.
    type ZSet = (String, Vec<(String, i64)>);

    /// The rate script against a fake `redis.call` over Lua tables (no
    /// server): `time` = server ms, `zsets` = key → {member → score},
    /// `ttls` = block key → ms. Returns the reply and every set after
    /// (sorted members with scores).
    fn run_rate(
        time: i64,
        zsets: &[(&str, &[(&str, i64)])],
        ttls: &[(&str, i64)],
        keys: &[&str],
        args: &[&str],
    ) -> (i64, Vec<ZSet>) {
        let lua = mlua::Lua::new();
        let z = lua.create_table().unwrap();
        for (k, members) in zsets {
            let t = lua.create_table().unwrap();
            for (m, sc) in *members {
                t.set(*m, *sc).unwrap();
            }
            z.set(*k, t).unwrap();
        }
        let tt = lua.create_table().unwrap();
        for (k, v) in ttls {
            tt.set(*k, *v).unwrap();
        }
        lua.globals().set("zsets", z).unwrap();
        lua.globals().set("ttls", tt).unwrap();
        lua.globals().set("now_ms", time).unwrap();
        lua.load(
            r#"
            expires = {}
            redis = { call = function(cmd, key, a, b, c)
              if cmd == 'TIME' then
                return { tostring(now_ms // 1000), tostring((now_ms % 1000) * 1000 + 999) }
              end
              if cmd == 'PTTL' then return ttls[key] or -2 end
              local z = zsets[key]
              if cmd == 'ZREMRANGEBYSCORE' then
                assert(a == '-inf')
                if z then for m, s in pairs(z) do if s <= b then z[m] = nil end end end
                return 0
              end
              if cmd == 'ZRANGE' then
                assert(a == 0 and b == -1 and c == 'WITHSCORES')
                local out, ms = {}, {}
                if z then for m, s in pairs(z) do ms[#ms + 1] = {m, s} end end
                table.sort(ms, function(x, y) return x[2] < y[2] or (x[2] == y[2] and x[1] < y[1]) end)
                for _, e in ipairs(ms) do out[#out + 1] = e[1]; out[#out + 1] = tostring(e[2]) end
                return out
              end
              if cmd == 'ZADD' then
                if not z then z = {}; zsets[key] = z end
                z[b] = a
                return 1
              end
              if cmd == 'PEXPIRE' then expires[key] = a; return 1 end
              error('unexpected ' .. cmd)
            end }
            "#,
        )
        .exec()
        .unwrap();
        lua.globals().set("KEYS", keys.to_vec()).unwrap();
        lua.globals().set("ARGV", args.to_vec()).unwrap();
        let reply: i64 = lua.load(RATE_ACQUIRE).eval().unwrap();
        let z: mlua::Table = lua.globals().get("zsets").unwrap();
        let mut after: Vec<ZSet> = z
            .pairs::<String, mlua::Table>()
            .map(|p| {
                let (k, t) = p.unwrap();
                let mut ms: Vec<(String, i64)> = t.pairs().map(|e| e.unwrap()).collect();
                ms.sort();
                (k, ms)
            })
            .collect();
        after.sort();
        (reply, after)
    }

    /// Server time 100 000 ms, window 60 000, budget 10. The log holds
    /// `a:3` at 40 000 (exactly a window old: dropped), `b:4` at 50 000,
    /// `c:3` at 70 000: 7 counted. A cost of 3 fits (10): appended as
    /// `id:3` at 100 000 → 0. A cost of 5 (12, 2 over) needs `b` (4 ≥ 2)
    /// to leave: 50 000 + 60 000 − 100 000 = 10 000 ms; nothing written.
    /// Two logs: the order log over (5 + 1 > 5, entry at 95 000 → wait
    /// 95 000 + 10 000 − 100 000 = 5 000) holds the weight log too. A live
    /// block (PTTL 1 500) answers its ttl when nothing waits longer.
    #[test]
    fn the_rate_script_admits_within_budget_and_says_how_long_otherwise() {
        let log: &[(&str, i64)] = &[("a:3", 40_000), ("b:4", 50_000), ("c:3", 70_000)];
        let (reply, after) = run_rate(
            100_000,
            &[("w", log)],
            &[],
            &["w"],
            &["1", "60000", "10", "3", "id"],
        );
        assert_eq!(reply, 0);
        assert_eq!(
            after,
            [(
                "w".to_owned(),
                vec![
                    ("b:4".to_owned(), 50_000),
                    ("c:3".to_owned(), 70_000),
                    ("id:3".to_owned(), 100_000)
                ]
            )]
        );
        let (reply, after) = run_rate(
            100_000,
            &[("w", log)],
            &[],
            &["w"],
            &["1", "60000", "10", "5", "id"],
        );
        assert_eq!(reply, 10_000);
        assert_eq!(after[0].1.len(), 2, "a dropped, nothing added");
        let orders: &[(&str, i64)] = &[("x:5", 95_000)];
        let (reply, after) = run_rate(
            100_000,
            &[("w", log), ("o", orders)],
            &[],
            &["w", "o"],
            &["2", "60000", "10", "1", "10000", "5", "1", "id"],
        );
        assert_eq!(reply, 5_000);
        assert!(
            after
                .iter()
                .all(|(_, m)| !m.iter().any(|(k, _)| k.starts_with("id")))
        );
        let (reply, _) = run_rate(
            100_000,
            &[],
            &[("blk", 1_500)],
            &["w", "blk"],
            &["1", "60000", "10", "1", "id"],
        );
        assert_eq!(reply, 1_500);
        let (reply, _) = run_rate(
            100_000,
            &[],
            &[("blk", -2)],
            &["w", "blk"],
            &["1", "60000", "10", "1", "id"],
        );
        assert_eq!(reply, 0, "no block key");
    }

    /// Against a real Redis (`TRADEBOT_TEST_REDIS_URL`, a throwaway
    /// server): two limiters on one scope share its window (budget 3 per
    /// 2 s: the fourth request waits until the first leaves), a block set
    /// by one holds the other, and the keys expire.
    #[tokio::test]
    #[ignore = "needs a redis-server: TRADEBOT_TEST_REDIS_URL"]
    async fn live_rate_limits_are_shared() {
        use crate::rate_limit::{Kind, Limit, RateLimiter};
        let url = std::env::var("TRADEBOT_TEST_REDIS_URL").expect("TRADEBOT_TEST_REDIS_URL");
        let store = Arc::new(RedisWindows::open(&url, None).await.unwrap());
        let scope = format!(
            "tradebot:{{rate}}:ip:test-{}@h",
            uuid::Uuid::new_v4().simple()
        );
        let limiter = || {
            RateLimiter::new([Limit {
                kind: Kind::Weight,
                window: Duration::from_secs(2),
                budget: 3,
            }])
            .with_store(store.clone(), scope.clone(), scope.clone())
        };
        let (a, b) = (limiter(), limiter());
        for _ in 0..3 {
            assert_eq!(a.acquire(1, 0).await.unwrap(), Duration::ZERO);
        }
        let waited = b.acquire(1, 0).await.unwrap();
        assert!(
            waited > Duration::from_millis(1500) && waited <= Duration::from_millis(2100),
            "{waited:?}"
        );
        a.block_for(Duration::from_millis(800));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let held = b.acquire(1, 0).await.unwrap();
        assert!(held >= Duration::from_millis(500), "{held:?}");
        let mut conn = store.conn.clone();
        let ttl: i64 = redis::cmd("PTTL")
            .arg(format!("{scope}:weight:2000"))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(ttl > 0 && ttl <= 2000, "{ttl}");
    }

    /// Against a real Redis: `TRADEBOT_TEST_REDIS_URL` (e.g.
    /// `redis://127.0.0.1:6390/0`, a throwaway server: keys are written).
    /// Two owners on one account: the second sees the first's
    /// reservation; a dead owner (heartbeat deleted) is marked ended and
    /// written back; a lost lease writes nothing.
    #[tokio::test]
    #[ignore = "needs a redis-server: TRADEBOT_TEST_REDIS_URL"]
    async fn live_two_owners_share_reservations() {
        use rust_decimal_macros::dec;
        let url = std::env::var("TRADEBOT_TEST_REDIS_URL").expect("TRADEBOT_TEST_REDIS_URL");
        let account = format!("test-{}", uuid::Uuid::new_v4().simple());
        let a = RedisStore::open(&url, None, &account, "USDT")
            .await
            .unwrap();
        let b = RedisStore::open(&url, None, &account, "USDT")
            .await
            .unwrap();
        let r = Reservation {
            order: "o-1".into(),
            amount: bot_core::Notional::new(dec!(1500.25)),
            created_at: a.clock.now(),
            ended_at: None,
            client_id: Some("tbA-o-1".into()),
            venue_id: None,
        };
        let wrote = a
            .reserve(&mut |others: &[OwnerFile]| {
                assert!(others.iter().all(|o| o.orders.is_empty()));
                Some(vec![r.clone()])
            })
            .await
            .unwrap();
        assert!(wrote);
        let mut seen = Vec::new();
        b.reserve(&mut |others: &[OwnerFile]| {
            seen = others.iter().flat_map(|o| o.orders.clone()).collect();
            None
        })
        .await
        .unwrap();
        assert_eq!(seen, std::slice::from_ref(&r));
        // A dies: its heartbeat gone (task stopped, key deleted).
        a.heartbeat.abort();
        let mut conn = a.conn.clone();
        let _: () = conn.del(a.alive_key(&a.owner)).await.unwrap();
        let mut ended = None;
        b.reserve(&mut |others: &[OwnerFile]| {
            ended = others
                .iter()
                .flat_map(|o| o.orders.iter())
                .find(|o| o.order == "o-1")
                .and_then(|o| o.ended_at);
            None
        })
        .await
        .unwrap();
        assert!(
            ended.is_some(),
            "a dead owner's working reservation is ended"
        );
        let stored: String = conn.hget(a.key("res"), &a.owner).await.unwrap();
        assert!(stored.contains("\"ended_at\":"), "{stored}");
        assert!(!stored.contains("null"), "{stored}");
        // A lost lease: someone else's token in the lock → nothing written.
        let token = b.lock().await.unwrap();
        let _: () = conn.set(b.key("lock"), "someone-else").await.unwrap();
        let e = b
            .reserve_locked(&token, &mut |_: &[OwnerFile]| Some(vec![r.clone()]))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("lock lost"), "{e}");
        let _: () = conn.del(b.key("lock")).await.unwrap();
        let _: () = conn.del(b.key("res")).await.unwrap();
    }
}
