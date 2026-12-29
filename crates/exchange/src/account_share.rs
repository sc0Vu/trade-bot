//! Reservations shared by the bots that trade one venue account, so
//! `[limits] account_max` holds across them ([`crate::account_cap`]):
//! kept in a folder on this machine ([`FileStore`], the default) or in
//! Redis for bots on several machines ([`crate::share_redis`]), both
//! behind [`ReservationStore`].
//!
//! Each bot checks the cap against the account's holdings, which show an
//! order only once it has filled. Without this, two bots that each pass
//! the check at the same moment overshoot the cap by one order each. With
//! it, a bot writes what each of its opening orders could add (a
//! [`Reservation`]) into a folder shared by every bot on the account, and
//! counts the other bots' reservations in its own check; check and write
//! happen under one operating-system lock, so the second bot sees the
//! first's order before it decides.
//!
//! **Layout ([`FileStore`]).** `<dir>` (the caller hashes the account's key, network and
//! venue into its name: no key on disk) holds `guard.lock` (taken for each
//! check-and-write, held for file reads and writes only, never across a
//! venue request), and per running bot `<owner>.json` (its reservations)
//! and `<owner>.live`. The bot holds an OS lock on `<owner>.live` for its
//! whole run; the system drops it however the process ends (crash and
//! `kill -9` too), so a reader that can take that lock knows the owner is
//! gone. No process id is trusted on its own: ids are reused, locks are
//! not. `owner` = `p<pid>-<start ms>-<n>`.
//!
//! **What counts.** A reservation counts while its order works; after the
//! order ends (filled, cancelled, refused) it counts until a reader's
//! account read started at least [`SETTLE_MARGIN`] after the end, by
//! which time the account read holds whatever filled. A read begun
//! earlier might predate the fill, so the reservation still stands in for
//! it. A fill can thus be counted twice for a few seconds (in the read and
//! as a reservation): too strict, never too loose. A dead owner's
//! reservations still marked working are marked ended when a reader finds
//! it gone, then age out the same way (an order the crashed bot left on
//! the venue is not counted after that: its next start reconciles it).
//! Ended reservations older than [`PRUNE_AFTER`] are deleted, and a dead
//! owner's files with them.
//!
//! **Visible orders.** A reservation whose order the reader's account
//! read already shows open (same client order id, or the venue id its
//! owner noted once placed) is not counted: the read counts the order.
//!
//! **Scope.** [`FileStore`]: one machine (the lock is a local file lock).
//! Bots on two machines sharing one account see each other only through
//! the venue's open orders (each can still overshoot by one order when
//! both decide within one read's age), unless they share a Redis
//! (`[limits] share_url`: [`crate::share_redis::RedisStore`], same rule,
//! a lease lock and heartbeats in place of file locks). Amounts are in the writer's quote; a
//! reservation in another quote can't be summed and is skipped with one
//! warning.

use bot_core::Notional;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long after an order's end its reservation still counts against an
/// account read that started before then: the venue has booked the fill
/// by the time its owner saw the order end, and a read sent this much
/// later sees it.
pub const SETTLE_MARGIN: Duration = Duration::from_secs(2);

/// Ended reservations older than this are deleted. Far past any read's
/// age plus its duration, so a deleted one can no longer count.
pub const PRUNE_AFTER: Duration = Duration::from_secs(600);

/// Milliseconds since the Unix epoch, wall clock: the one time base every
/// process on the machine shares. Replaceable in tests.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> i64 + Send + Sync>);

impl Clock {
    /// The system clock.
    pub fn system() -> Self {
        Self(Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        }))
    }

    /// A clock reading `f` (tests: a settable time).
    pub fn from_fn(f: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Now, in ms since the epoch.
    pub fn now(&self) -> i64 {
        (self.0)()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock")
    }
}

/// What one opening order could add to the account, as its bot wrote it
/// at submit (valued then, as the cap valued it).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    /// The engine's order id (unique within its run).
    pub order: String,
    /// What the order could add, in the quote.
    pub amount: Notional,
    /// When it was written (ms since the epoch).
    pub created_at: i64,
    /// When its order stopped working, as its bot saw it; `None` = working.
    pub ended_at: Option<i64>,
    /// The client order id the order carries on the venue, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The venue's order id, once known (`AccountCap::placed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue_id: Option<String>,
}

impl Reservation {
    /// Whether it counts against an account read started at `read_started`
    /// (module docs, What counts).
    pub fn counts(&self, read_started: i64) -> bool {
        let margin = i64::try_from(SETTLE_MARGIN.as_millis()).unwrap_or(i64::MAX);
        self.ended_at
            .is_none_or(|end| end.saturating_add(margin) >= read_started)
    }

    /// Whether an account read already shows its order open: `visible`
    /// holds the ids (venue and client) of the orders it found. Then the
    /// read counts the order and the reservation must not count again.
    pub fn visible_in(&self, visible: &HashSet<String>) -> bool {
        self.client_id.as_ref().is_some_and(|c| visible.contains(c))
            || self.venue_id.as_ref().is_some_and(|v| visible.contains(v))
    }

    /// Whether it ended longer ago than [`PRUNE_AFTER`].
    pub fn expired(&self, now: i64) -> bool {
        let prune = i64::try_from(PRUNE_AFTER.as_millis()).unwrap_or(i64::MAX);
        self.ended_at
            .is_some_and(|end| end.saturating_add(prune) < now)
    }
}

/// One owner's reservations as a store keeps them (a file's body, a
/// Redis hash field's value): JSON, amounts as decimal strings.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnerFile {
    pub version: u32,
    /// The writer's process id (display only).
    pub pid: u32,
    /// The quote its amounts are in.
    pub quote: String,
    pub orders: Vec<Reservation>,
    /// The owner's name (the file name / hash field), filled on read.
    #[serde(skip)]
    pub owner: String,
}

const VERSION: u32 = 1;

impl OwnerFile {
    /// This process's reservations `orders` in `quote`.
    pub fn new(quote: &str, orders: &[Reservation]) -> Self {
        Self {
            version: VERSION,
            pid: std::process::id(),
            quote: quote.to_owned(),
            orders: orders.to_vec(),
            owner: String::new(),
        }
    }
}

/// Another owner as a store found it: its body (or why it couldn't be
/// read) and whether it is alive.
#[derive(Debug)]
pub struct OwnerEntry {
    pub owner: String,
    pub alive: bool,
    pub file: Result<OwnerFile, String>,
}

/// What [`tidy`] makes of the other owners.
#[derive(Debug, Default)]
pub struct Tidied {
    /// Every other owner's reservations to count (dead owners' working
    /// ones marked ended, expired ones dropped), owner names filled.
    pub counted: Vec<OwnerFile>,
    /// Dead owners whose stored list must change: the new list, or `None`
    /// to delete it.
    pub rewrite: Vec<(String, Option<OwnerFile>)>,
}

/// The rule every store applies to the other owners before counting
/// (module docs, What counts): a dead owner's working reservations are
/// marked ended `now`, ended ones older than [`PRUNE_AFTER`] dropped, a
/// dead owner left with none deleted (with an unreadable body, too). A
/// live owner's unreadable body is an error: the caller refuses (fail
/// closed) rather than count it as nothing.
pub fn tidy(entries: Vec<OwnerEntry>, now: i64) -> io::Result<Tidied> {
    let mut out = Tidied::default();
    for e in entries {
        let mut file = match e.file {
            Ok(f) => f,
            Err(why) if e.alive => {
                return Err(io::Error::other(format!(
                    "account reservations of {} unreadable: {why}",
                    e.owner
                )));
            }
            Err(_) => {
                out.rewrite.push((e.owner, None));
                continue;
            }
        };
        file.owner = e.owner.clone();
        if !e.alive {
            let mut changed = false;
            for r in &mut file.orders {
                if r.ended_at.is_none() {
                    r.ended_at = Some(now);
                    changed = true;
                }
            }
            let before = file.orders.len();
            file.orders.retain(|r| !r.expired(now));
            if file.orders.is_empty() {
                out.rewrite.push((e.owner, None));
                continue;
            }
            if changed || file.orders.len() != before {
                out.rewrite.push((e.owner, Some(file.clone())));
            }
        }
        out.counted.push(file);
    }
    Ok(out)
}

/// What a check decides from the other owners' reservations: this bot's
/// new list, or `None` (refused: nothing of ours written).
pub type Decide<'a> = dyn for<'o> FnMut(&'o [OwnerFile]) -> Option<Vec<Reservation>> + Send + 'a;

/// Where the reservations of one venue account are kept, shared by the
/// bots trading it: a folder on this machine ([`FileStore`], the default)
/// or Redis for bots on several machines
/// ([`crate::share_redis::RedisStore`]). Both apply [`tidy`]; the cap
/// ([`crate::account_cap::AccountCap`]) does the counting, so the rule is
/// one code path.
#[async_trait::async_trait]
pub trait ReservationStore: Send + Sync + std::fmt::Debug {
    /// This bot's owner name.
    fn owner(&self) -> &str;
    /// The quote this bot's amounts are in.
    fn quote(&self) -> &str;
    /// The clock reservations are stamped with (Redis: the server's).
    fn clock(&self) -> Clock;
    /// Under the store's exclusive lock: hands `decide` the other owners'
    /// reservations (after [`tidy`]); when it returns a list, that list
    /// becomes this bot's, written before the lock is released, and the
    /// answer is `true`. `false`: nothing of ours written. An error: no
    /// decision could be made safely (the caller refuses).
    async fn reserve(&self, decide: &mut Decide<'_>) -> io::Result<bool>;
    /// Writes this bot's list outside a check: only ever ends or annotates
    /// reservations, so a reader that missed it counted more, never less.
    async fn publish(&self, own: &[Reservation]) -> io::Result<()>;
    /// The run ends: writes `own` (all ended) as best it can, without
    /// waiting (called from `Drop`).
    fn close(&self, own: &[Reservation]);
}

/// This bot's place in an account's shared folder (module docs). Holding
/// it keeps the bot visible as alive to the others.
#[derive(Debug)]
pub struct FileStore {
    dir: PathBuf,
    owner: String,
    quote: String,
    clock: Clock,
    /// Locked for the run: liveness for the others.
    _live: File,
}

/// The folder's lock, held while reading others and writing ours.
pub struct Guard(File);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl FileStore {
    /// Joins the folder `dir` (created if missing) as a new owner counting
    /// in `quote`: takes the liveness lock and writes an empty file, under
    /// the guard (a reader never sees our file without our lock held).
    pub fn open(dir: &Path, quote: &str, clock: Clock) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let pid = std::process::id();
        // The sequence tells apart two owners one process opens in one ms
        // (tests; a run opens one).
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let owner = format!("p{pid}-{}-{n}", clock.now());
        let live = {
            let _g = guard_at(dir)?;
            let live = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(format!("{owner}.live")))?;
            match live.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::other(format!(
                        "account reservations: owner {owner} already running"
                    )));
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
            write_owner(dir, &owner, quote, &[])?;
            live
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            owner,
            quote: quote.to_owned(),
            clock,
            _live: live,
        })
    }

    /// Takes the folder's lock (blocks while another bot reads or writes:
    /// file work only, milliseconds).
    fn guard(&self) -> io::Result<Guard> {
        guard_at(&self.dir)
    }

    /// Every other owner's file, with its liveness.
    fn entries(&self, _guard: &Guard) -> io::Result<Vec<OwnerEntry>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let Some(owner) = owner_of(&path) else {
                continue;
            };
            if owner == self.owner {
                continue;
            }
            let alive = self.alive(&owner)?;
            let file = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<OwnerFile>(&b).map_err(|e| e.to_string()));
            out.push(OwnerEntry { owner, alive, file });
        }
        Ok(out)
    }

    /// Whether `owner` still holds its liveness lock.
    fn alive(&self, owner: &str) -> io::Result<bool> {
        let path = self.dir.join(format!("{owner}.live"));
        let file = match OpenOptions::new().write(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(false)
            }
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn remove_owner(&self, owner: &str) {
        let _ = std::fs::remove_file(self.dir.join(format!("{owner}.json")));
        let _ = std::fs::remove_file(self.dir.join(format!("{owner}.live")));
    }

    /// The check-and-write, synchronously (file work only).
    fn reserve_now(&self, decide: &mut Decide<'_>) -> io::Result<bool> {
        let guard = self.guard()?;
        let tidied = tidy(self.entries(&guard)?, self.clock.now())?;
        for (owner, file) in &tidied.rewrite {
            match file {
                Some(f) => write_owner(&self.dir, owner, &f.quote, &f.orders)?,
                None => self.remove_owner(owner),
            }
        }
        match decide(&tidied.counted) {
            Some(own) => {
                write_owner(&self.dir, &self.owner, &self.quote, &own)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn publish_now(&self, own: &[Reservation]) -> io::Result<()> {
        let _guard = self.guard()?;
        write_owner(&self.dir, &self.owner, &self.quote, own)
    }
}

#[async_trait::async_trait]
impl ReservationStore for FileStore {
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
        self.reserve_now(decide)
    }

    async fn publish(&self, own: &[Reservation]) -> io::Result<()> {
        self.publish_now(own)
    }

    fn close(&self, own: &[Reservation]) {
        if let Err(e) = self.publish_now(own) {
            tracing::warn!(error = %e, "account reservations not closed at exit: other bots drop them once they see the run gone");
        }
    }
}

/// Locks `dir/guard.lock`, waiting for it.
fn guard_at(dir: &Path) -> io::Result<Guard> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("guard.lock"))?;
    file.lock()?;
    Ok(Guard(file))
}

/// The owner a `<owner>.json` path names.
fn owner_of(path: &Path) -> Option<String> {
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return None;
    }
    path.file_stem().and_then(|s| s.to_str()).map(str::to_owned)
}

/// Writes `<owner>.json` whole: to a temporary file, then renamed over,
/// so a crash mid-write never leaves half a file.
fn write_owner(dir: &Path, owner: &str, quote: &str, orders: &[Reservation]) -> io::Result<()> {
    let mut file = OwnerFile::new(quote, orders);
    file.pid = owner_pid(owner);
    let body = serde_json::to_vec(&file).map_err(io::Error::other)?;
    let tmp = dir.join(format!("{owner}.json.tmp"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, dir.join(format!("{owner}.json")))
}

/// The pid in `p<pid>-<ms>-<n>` (display only; 0 if unparsable).
fn owner_pid(owner: &str) -> u32 {
    owner
        .strip_prefix('p')
        .and_then(|r| r.split('-').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("account-share-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn r(order: &str, amount: rust_decimal::Decimal, ended_at: Option<i64>) -> Reservation {
        Reservation {
            order: order.into(),
            amount: Notional::new(amount),
            created_at: 0,
            ended_at,
            client_id: None,
            venue_id: None,
        }
    }

    /// An in-memory store: owners in one shared map, liveness a flag.
    /// Stands in for any backend (tests of the counting rule, no
    /// network): the same [`tidy`], an exclusive lock = the map's mutex.
    #[derive(Debug)]
    pub(crate) struct MemoryStore {
        pub(crate) shared: Arc<Mutex<std::collections::HashMap<String, (bool, OwnerFile)>>>,
        owner: String,
        quote: String,
        clock: Clock,
    }

    impl MemoryStore {
        pub(crate) fn join(
            shared: &Arc<Mutex<std::collections::HashMap<String, (bool, OwnerFile)>>>,
            owner: &str,
            quote: &str,
            clock: Clock,
        ) -> Self {
            let mut file = OwnerFile::new(quote, &[]);
            file.owner = owner.into();
            shared.lock().unwrap().insert(owner.into(), (true, file));
            Self {
                shared: shared.clone(),
                owner: owner.into(),
                quote: quote.into(),
                clock,
            }
        }
    }

    #[async_trait::async_trait]
    impl ReservationStore for MemoryStore {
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
            let mut map = self.shared.lock().unwrap();
            let entries = map
                .iter()
                .filter(|(o, _)| **o != self.owner)
                .map(|(o, (alive, f))| OwnerEntry {
                    owner: o.clone(),
                    alive: *alive,
                    file: Ok(f.clone()),
                })
                .collect();
            let tidied = tidy(entries, self.clock.now())?;
            for (owner, file) in tidied.rewrite.iter().cloned() {
                match file {
                    Some(f) => {
                        map.insert(owner, (false, f));
                    }
                    None => {
                        map.remove(&owner);
                    }
                }
            }
            match decide(&tidied.counted) {
                Some(own) => {
                    let mut f = OwnerFile::new(&self.quote, &own);
                    f.owner = self.owner.clone();
                    map.insert(self.owner.clone(), (true, f));
                    Ok(true)
                }
                None => Ok(false),
            }
        }
        async fn publish(&self, own: &[Reservation]) -> io::Result<()> {
            let mut f = OwnerFile::new(&self.quote, own);
            f.owner = self.owner.clone();
            self.shared
                .lock()
                .unwrap()
                .insert(self.owner.clone(), (true, f));
            Ok(())
        }
        fn close(&self, own: &[Reservation]) {
            if let Ok(mut map) = self.shared.lock() {
                let mut f = OwnerFile::new(&self.quote, own);
                f.owner = self.owner.clone();
                map.insert(self.owner.clone(), (false, f));
            }
        }
    }

    /// Ended at 10 000 ms: counts for a read started up to 12 000 (2 s
    /// margin), not at 12 001; working always counts; expired 600 s after
    /// its end.
    #[test]
    fn an_ended_reservation_counts_until_a_later_read() {
        let ended = r("o-1", dec!(1), Some(10_000));
        assert!(ended.counts(9_000));
        assert!(ended.counts(12_000));
        assert!(!ended.counts(12_001));
        assert!(r("o-2", dec!(1), None).counts(i64::MAX));
        assert!(!ended.expired(610_000));
        assert!(ended.expired(610_001));
    }

    /// The tidy rule at now = 700 000: a dead owner's working reservation
    /// is marked ended now and its expired one (ended at 0) dropped
    /// (rewritten); a dead owner with only expired ones deleted; a dead
    /// unreadable owner deleted; a live owner untouched (its expired one
    /// too: only its own bot prunes it); a live unreadable owner an error.
    #[test]
    fn tidy_ends_dead_owners_work_and_drops_what_expired() {
        let file = |orders: Vec<Reservation>| Ok(OwnerFile::new("USDT", &orders));
        let entry = |owner: &str, alive, file| OwnerEntry {
            owner: owner.into(),
            alive,
            file,
        };
        let t = tidy(
            vec![
                entry(
                    "dead",
                    false,
                    file(vec![r("o-1", dec!(5), None), r("o-2", dec!(1), Some(0))]),
                ),
                entry("gone", false, file(vec![r("o-3", dec!(1), Some(0))])),
                entry("junk", false, Err("bad".into())),
                entry("live", true, file(vec![r("o-4", dec!(2), Some(0))])),
            ],
            700_000,
        )
        .unwrap();
        let counted: Vec<(&str, Vec<Option<i64>>)> = t
            .counted
            .iter()
            .map(|f| {
                (
                    f.owner.as_str(),
                    f.orders.iter().map(|o| o.ended_at).collect(),
                )
            })
            .collect();
        assert_eq!(
            counted,
            [("dead", vec![Some(700_000)]), ("live", vec![Some(0)])]
        );
        let rewrite: Vec<(&str, Option<usize>)> = t
            .rewrite
            .iter()
            .map(|(o, f)| (o.as_str(), f.as_ref().map(|f| f.orders.len())))
            .collect();
        assert_eq!(rewrite, [("dead", Some(1)), ("gone", None), ("junk", None)]);
        assert!(tidy(vec![entry("live", true, Err("bad".into()))], 0).is_err());
    }

    /// Two owners in one folder: each sees the other's reservations only.
    #[test]
    fn each_owner_sees_the_others_only() {
        let dir = temp_dir("others");
        let clock = Clock::from_fn(|| 1_000);
        let a = FileStore::open(&dir, "USDT", clock.clone()).unwrap();
        let b = FileStore::open(&dir, "USDT", clock).unwrap();
        a.publish_now(&[r("o-1", dec!(300), None)]).unwrap();
        let mut seen = Vec::new();
        b.reserve_now(&mut |others: &[OwnerFile]| {
            seen = others
                .iter()
                .map(|f| (f.owner.clone(), f.orders.len()))
                .collect();
            Some(vec![r("o-9", dec!(1), None)])
        })
        .unwrap();
        assert_eq!(seen, [(a.owner.clone(), 1)]);
        let mut seen = Vec::new();
        a.reserve_now(&mut |others: &[OwnerFile]| {
            seen = others.iter().flat_map(|f| f.orders.clone()).collect();
            None
        })
        .unwrap();
        assert_eq!(seen, [r("o-9", dec!(1), None)]);
        drop((a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
