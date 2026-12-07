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
            anyhow::bail!(
                "another run is using these books ({}); stop it first: two runs on one \
                 account cancel and sell each other's orders. Lock: {}",
                if holder.is_empty() {
                    "holder unknown"
                } else {
                    holder
                },
                path.display()
            );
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
    Ok(Some(BooksLock { _file: file, path }))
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
}
