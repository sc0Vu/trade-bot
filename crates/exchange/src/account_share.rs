//! Reservations shared by the bots of one machine that trade one venue
//! account, so `[limits] account_max` holds across them
//! ([`crate::account_cap`]).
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
//! **Layout.** `<dir>` (the caller hashes the account's key, network and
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
//! **Scope.** One machine: the lock is a local file lock. Bots on two
//! machines sharing one account see each other only through the venue's
//! open orders (each can still overshoot by one order when both decide
//! within one read's age). Amounts are in the writer's quote; a
//! reservation in another quote can't be summed and is skipped with one
//! warning.

use bot_core::Notional;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

/// One bot's file.
#[derive(Debug, Serialize, Deserialize)]
struct OwnerFile {
    version: u32,
    pid: u32,
    quote: String,
    orders: Vec<Reservation>,
}

const VERSION: u32 = 1;

/// This bot's place in an account's shared folder (module docs). Holding
/// it keeps the bot visible as alive to the others.
#[derive(Debug)]
pub struct AccountShare {
    dir: PathBuf,
    owner: String,
    quote: String,
    clock: Clock,
    /// Locked for the run: liveness for the others.
    _live: File,
    /// Owners whose quote differs, warned once each.
    warned: Mutex<HashSet<String>>,
}

/// The folder's lock, held while reading others and writing ours.
pub struct Guard(File);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl AccountShare {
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
            warned: Mutex::new(HashSet::new()),
        })
    }

    /// This bot's owner name (`p<pid>-<start ms>-<n>`).
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Takes the folder's lock (blocks while another bot reads or writes:
    /// file work only, milliseconds).
    pub fn guard(&self) -> io::Result<Guard> {
        guard_at(&self.dir)
    }

    /// What the other bots' reservations add against an account read
    /// started at `read_started` (ms), less those whose order that read
    /// already shows open (`visible`: its orders' venue and client ids). Tidies on the way: a dead owner's
    /// working reservations are marked ended now, expired ones dropped, a
    /// dead owner with none left deleted. An unreadable file of a live
    /// owner is an error (the caller refuses: fail closed); a dead one's
    /// is deleted.
    pub fn others(
        &self,
        _guard: &Guard,
        read_started: i64,
        visible: &HashSet<String>,
    ) -> io::Result<Notional> {
        let now = self.clock.now();
        let mut total = Notional::ZERO;
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let Some(owner) = owner_of(&path) else {
                continue;
            };
            if owner == self.owner {
                continue;
            }
            let alive = self.alive(&owner)?;
            let parsed = std::fs::read(&path)
                .map_err(io::Error::other)
                .and_then(|b| serde_json::from_slice::<OwnerFile>(&b).map_err(io::Error::other));
            let mut file = match parsed {
                Ok(f) => f,
                Err(e) if alive => {
                    return Err(io::Error::other(format!(
                        "account reservations of {owner} unreadable: {e}"
                    )));
                }
                Err(_) => {
                    self.remove_owner(&owner);
                    continue;
                }
            };
            if !alive {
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
                    self.remove_owner(&owner);
                    continue;
                }
                if changed || file.orders.len() != before {
                    write_owner(&self.dir, &owner, &file.quote, &file.orders)?;
                }
            }
            if file.quote != self.quote {
                let first = self
                    .warned
                    .lock()
                    .map(|mut w| w.insert(owner.clone()))
                    .unwrap_or(false);
                if first {
                    tracing::warn!(
                        other = %owner,
                        quote = %file.quote,
                        "another bot on this account counts account_max in another quote: its reservations are skipped"
                    );
                }
                continue;
            }
            let counted = file
                .orders
                .iter()
                .filter(|r| r.counts(read_started) && !r.visible_in(visible))
                .map(|r| r.amount);
            total = crate::exposure::sum([total, crate::exposure::sum(counted)]);
        }
        Ok(total)
    }

    /// Writes this bot's reservations (replacing the file).
    pub fn publish(&self, _guard: &Guard, own: &[Reservation]) -> io::Result<()> {
        write_owner(&self.dir, &self.owner, &self.quote, own)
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
    let body = serde_json::to_vec(&OwnerFile {
        version: VERSION,
        pid: owner_pid(owner),
        quote: quote.to_owned(),
        orders: orders.to_vec(),
    })
    .map_err(io::Error::other)?;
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

    /// Two owners in one folder: each sees the other's reservations only;
    /// a reservation in another quote is skipped.
    #[test]
    fn each_owner_counts_the_others_only() {
        let dir = temp_dir("others");
        let clock = Clock::from_fn(|| 1_000);
        let a = AccountShare::open(&dir, "USDT", clock.clone()).unwrap();
        let b = AccountShare::open(&dir, "USDT", clock.clone()).unwrap();
        let c = AccountShare::open(&dir, "USDC", clock).unwrap();
        let g = a.guard().unwrap();
        a.publish(&g, &[r("o-1", dec!(300), None)]).unwrap();
        b.publish(
            &g,
            &[r("o-1", dec!(200), None), r("o-2", dec!(50), Some(0))],
        )
        .unwrap();
        c.publish(&g, &[r("o-9", dec!(7), None)]).unwrap();
        // b's o-2 ended at 0: out of a read started at 3 000.
        assert_eq!(
            a.others(&g, 3_000, &HashSet::new()).unwrap(),
            Notional::new(dec!(200))
        );
        assert_eq!(
            a.others(&g, 2_000, &HashSet::new()).unwrap(),
            Notional::new(dec!(250))
        );
        assert_eq!(
            b.others(&g, 3_000, &HashSet::new()).unwrap(),
            Notional::new(dec!(300))
        );
        drop(g);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
