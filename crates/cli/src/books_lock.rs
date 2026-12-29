//! One run per set of books: a second `run` on the same database refuses
//! to start.
//!
//! Two runs on one books file trade one account: each reconciles, cancels
//! and sells what the other placed, and both write the same holdings. The
//! lock is an operating-system lock on a file beside the database
//! (`<file>.lock` for SQLite; `data/locks/<sha256 of the url>.lock` for
//! another backend, so a password in the url never reaches the disk). The
//! system drops it when the process ends, however it ends (a crash or
//! `kill -9` too), so no stale lock can block a restart. The file holds
//! the holder's process id and start time, shown to a second run.
//!
//! Scope: processes on this machine. Two machines sharing one MySQL
//! database aren't stopped (a lease row in the database would be needed).
//! `audit` reads without locking: it writes nothing.

use anyhow::Context;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

/// Held for the whole run; dropping it (or the process ending) releases
/// the books.
#[derive(Debug)]
pub(crate) struct BooksLock {
    _file: File,
    path: PathBuf,
}

impl BooksLock {
    /// Where the lock file is.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// The lock file for the books at `url`: beside a SQLite file, else under
/// `data_dir/locks/`. `None` for an in-memory database (nothing shared).
pub(crate) fn lock_path(url: &str, data_dir: &Path) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("sqlite:") {
        let file = rest.trim_start_matches("//");
        let file = file.split('?').next().unwrap_or(file);
        if file.is_empty() || file.starts_with(":memory:") {
            return None;
        }
        return Some(PathBuf::from(format!("{file}.lock")));
    }
    let digest = Sha256::digest(url.as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    Some(data_dir.join("locks").join(format!("{hex}.lock")))
}

/// Takes the lock for the books at `url`, or says who holds it.
pub(crate) fn acquire(url: &str, data_dir: &Path) -> anyhow::Result<Option<BooksLock>> {
    let Some(path) = lock_path(url, data_dir) else {
        return Ok(None);
    };
    take(path, |holder, path| {
        format!(
            "another run is using these books ({holder}); stop it first: two runs on one \
             account cancel and sell each other's orders. Lock: {}",
            path.display()
        )
    })
    .map(Some)
}

/// One lock per instrument a run sends orders on, scoped to the account
/// (`account` = the venue's account key, hashed with the instrument into
/// the file name, so no key reaches the disk) and the network. Two bots
/// with their own books (config `name`) on one account and one symbol
/// would each see the other's fills as outside trades and sell each
/// other's holdings; the books lock can't see that (different files).
/// Different accounts (sub-account keys) on one symbol stay allowed.
pub(crate) fn acquire_instruments(
    ids: &[bot_core::InstrumentId],
    account: &str,
    network: &str,
    data_dir: &Path,
) -> anyhow::Result<Vec<BooksLock>> {
    ids.iter()
        .map(|id| {
            let path = instrument_lock_path(id, account, network, data_dir);
            take(path, |holder, path| {
                format!(
                    "another run trades {id} on this account and network ({holder}); stop it \
                     or drop {id} from one whitelist: two bots on one symbol of one account \
                     sell each other's holdings. Lock: {}",
                    path.display()
                )
            })
        })
        .collect()
}

/// `data_dir/locks/instrument-<hash>.lock`, the hash over account,
/// network and instrument id.
pub(crate) fn instrument_lock_path(
    id: &bot_core::InstrumentId,
    account: &str,
    network: &str,
    data_dir: &Path,
) -> PathBuf {
    let digest = Sha256::digest(format!("{account}\n{network}\n{id}").as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    data_dir
        .join("locks")
        .join(format!("instrument-{hex}.lock"))
}

/// The hash naming one venue account's shared `[limits] account_max`
/// reservations: over account (its keys' values: never stored), network
/// and venue (Binance spot and USDⓈ-M share a key but not a wallet).
/// Folder name on this machine, key prefix in a shared Redis.
pub(crate) fn account_share_key(account: &str, network: &str, venue: &str) -> String {
    let digest = Sha256::digest(format!("{account}\n{network}\n{venue}").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// `data_dir/locks/account-<hash>/`: the `[limits] account_max`
/// reservations folder (`exchange::account_share`) of one account
/// ([`account_share_key`]). Every bot on this machine trading that
/// account meets there.
pub(crate) fn account_share_dir(
    account: &str,
    network: &str,
    venue: &str,
    data_dir: &Path,
) -> PathBuf {
    data_dir.join("locks").join(format!(
        "account-{}",
        account_share_key(account, network, venue)
    ))
}

/// Locks `path` (creating it and its folder) and writes this process's id
/// and start time into it; held by another process → `refused(holder,
/// path)` as the error.
fn take(path: PathBuf, refused: impl Fn(&str, &Path) -> String) -> anyhow::Result<BooksLock> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let mut holder = String::new();
            let _ = file.read_to_string(&mut holder);
            let holder = holder.trim();
            let holder = if holder.is_empty() {
                "holder unknown"
            } else {
                holder
            };
            anyhow::bail!(refused(holder, &path));
        }
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", path.display()));
        }
    }
    let started = crate::date::format(bot_core::Timestamp::from_millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0)),
    ));
    file.set_len(0)?;
    file.rewind()?;
    writeln!(file, "pid {}, started {started}", std::process::id())?;
    file.flush()?;
    Ok(BooksLock { _file: file, path })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_sits_beside_a_sqlite_file_and_hides_other_urls() {
        let d = Path::new("data");
        assert_eq!(
            lock_path("sqlite://data/demo-etoro.db?mode=rwc", d),
            Some(PathBuf::from("data/demo-etoro.db.lock"))
        );
        assert_eq!(
            lock_path("sqlite:///abs/bot.db", d),
            Some(PathBuf::from("/abs/bot.db.lock"))
        );
        assert_eq!(lock_path("sqlite::memory:", d), None);
        let mysql = lock_path("mysql://bot:secret@db/books", d).unwrap();
        assert!(mysql.starts_with("data/locks"));
        assert!(!mysql.to_string_lossy().contains("secret"));
        assert_eq!(
            lock_path("mysql://bot:secret@db/books", d),
            Some(mysql),
            "same url, same lock"
        );
    }

    /// The second taker is refused and told who holds it; once the first
    /// lets go, the books are free again.
    #[test]
    fn a_second_run_is_refused_until_the_first_ends() {
        let dir = std::env::temp_dir().join(format!("books-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite://{}/bot.db?mode=rwc", dir.display());
        let first = acquire(&url, &dir).unwrap().unwrap();
        let held = std::fs::read_to_string(first.path()).unwrap();
        assert!(
            held.starts_with(&format!("pid {}", std::process::id())),
            "{held}"
        );
        let e = acquire(&url, &dir).unwrap_err().to_string();
        assert!(e.contains("another run is using these books"), "{e}");
        assert!(e.contains(&format!("pid {}", std::process::id())), "{e}");
        drop(first);
        assert!(acquire(&url, &dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Same account + network + symbol: the second bot is refused, named
    /// the symbol. Another account, another network or another symbol:
    /// allowed. Released when the first ends.
    #[test]
    fn two_bots_on_one_symbol_of_one_account_are_refused() {
        let dir = std::env::temp_dir().join(format!("instr-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let btc: bot_core::InstrumentId = "binance:BTCUSDT".parse().unwrap();
        let eth: bot_core::InstrumentId = "binance:ETHUSDT".parse().unwrap();
        let first = acquire_instruments(&[btc.clone(), eth.clone()], "keyA", "demo", &dir).unwrap();
        let e = acquire_instruments(std::slice::from_ref(&btc), "keyA", "demo", &dir)
            .unwrap_err()
            .to_string();
        assert!(e.contains("another run trades binance:BTCUSDT"), "{e}");
        assert!(!e.contains("keyA"), "no key in the message: {e}");
        let other_account = acquire_instruments(std::slice::from_ref(&btc), "keyB", "demo", &dir);
        let other_network = acquire_instruments(std::slice::from_ref(&btc), "keyA", "live", &dir);
        let sol: bot_core::InstrumentId = "binance:SOLUSDT".parse().unwrap();
        let other_symbol = acquire_instruments(&[sol], "keyA", "demo", &dir);
        assert!(other_account.is_ok() && other_network.is_ok() && other_symbol.is_ok());
        let p = instrument_lock_path(&btc, "keyA", "demo", &dir);
        assert!(!p.to_string_lossy().contains("keyA"));
        drop(first);
        assert!(acquire_instruments(&[btc], "keyA", "demo", &dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One folder per (account, network, venue); the key never in its name.
    #[test]
    fn the_account_share_folder_is_per_account_network_and_venue() {
        let d = Path::new("data");
        let a = account_share_dir("keyA\nsecretA", "Demo", "binance", d);
        assert!(a.starts_with("data/locks"));
        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("account-") && !name.contains("keyA"),
            "{name}"
        );
        assert_eq!(a, account_share_dir("keyA\nsecretA", "Demo", "binance", d));
        assert_ne!(a, account_share_dir("keyB\nsecretB", "Demo", "binance", d));
        assert_ne!(a, account_share_dir("keyA\nsecretA", "Live", "binance", d));
        assert_ne!(
            a,
            account_share_dir("keyA\nsecretA", "Demo", "binance-usdm", d)
        );
        // The Redis prefix is the folder's hash: one name per account.
        let key = account_share_key("keyA\nsecretA", "Demo", "binance");
        assert_eq!(a, d.join("locks").join(format!("account-{key}")));
        assert_eq!(key.len(), 32);
        assert!(!key.contains("keyA"));
    }
}
