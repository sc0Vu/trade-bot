//! Log output: the console, as text or JSON, and for `run` an optional
//! JSON-lines file for a log shipper (Grafana Alloy into Loki, Vector, the
//! Datadog agent).
//!
//! A JSON line is one flat object: `timestamp` (RFC 3339, UTC), `level`
//! (`INFO`, `WARN`, …), `target` (module path), `message`, then the
//! event's own fields (order lines: `order` = the client order id Binance
//! holds, `<run tag>-o-N`). `deploy/alloy/config.alloy` reads exactly
//! these keys; keep them in step. Logging can never stop trading: a file that
//! can't be opened is a warning on the console, and the run goes on.
//!
//! The file rotates by size ([`RotatingFile`]): at `max_mb` it is renamed
//! `<file>.1` (older ones shift to `.2` .. `.keep`, the oldest deleted) and
//! a new `<file>` started. Shippers (Alloy, Promtail, Vector, Fluent Bit)
//! follow a renamed file by inode and finish reading it; the rotated names
//! don't end in `.jsonl`, so a `*.jsonl` glob never reads a line twice.

use crate::config::{LogFormat, LogSection};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Mutex;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

type Boxed = Box<dyn Layer<Registry> + Send + Sync>;

/// A JSON-lines layer writing to `w`, in the shape the module doc states.
fn json<W>(w: W) -> Boxed
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .json()
        .flatten_event(true)
        .with_ansi(false)
        .with_writer(w)
        .boxed()
}

/// The log file, renamed aside once it reaches `max` bytes (module docs).
/// A rotation that fails (disk, permissions) is reported on stderr and
/// writing goes on in the current file: logging never stops a run.
pub(crate) struct RotatingFile {
    path: std::path::PathBuf,
    file: File,
    size: u64,
    /// Bytes at which to rotate; 0 = never.
    max: u64,
    keep: u32,
}

impl RotatingFile {
    pub(crate) fn open(path: &Path, max: u64, keep: u32) -> std::io::Result<Self> {
        let file = open(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            size,
            max,
            keep: keep.max(1),
        })
    }

    fn aside(&self, n: u32) -> std::path::PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        s.into()
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        let _ = std::fs::remove_file(self.aside(self.keep));
        for n in (1..self.keep).rev() {
            let from = self.aside(n);
            if from.exists() {
                std::fs::rename(&from, self.aside(n + 1))?;
            }
        }
        std::fs::rename(&self.path, self.aside(1))?;
        self.file = open(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

impl std::io::Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.max > 0
            && self.size > 0
            && self.size + buf.len() as u64 > self.max
            && let Err(e) = self.rotate()
        {
            eprintln!("log file {} not rotated: {e}", self.path.display());
        }
        // Whole line or nothing, so a line never straddles two files.
        self.file.write_all(buf)?;
        self.size += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Opens `path` for appending, creating it and its directory.
fn open(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Installs the global subscriber: `filter` (already validated) for every
/// output, the console in `cfg.format`, and JSON lines appended to
/// `cfg.file` if set.
pub fn init(filter: &str, cfg: &LogSection) {
    let mut layers: Vec<Boxed> = vec![match cfg.format {
        LogFormat::Text => tracing_subscriber::fmt::layer().boxed(),
        LogFormat::Json => json(std::io::stdout),
    }];
    let mut failed = None;
    if let Some(path) = &cfg.file {
        match RotatingFile::open(path, cfg.max_mb.saturating_mul(1024 * 1024), cfg.keep) {
            Ok(f) => layers.push(json(Mutex::new(f))),
            Err(e) => failed = Some((path, e)),
        }
    }
    tracing_subscriber::registry()
        .with(layers)
        .with(EnvFilter::new(filter))
        .init();
    if let Some((path, e)) = failed {
        tracing::warn!(error = %e, file = %path.display(), "log file not opened; logging to the console only");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn lines(buf: &Buf) -> Vec<serde_json::Value> {
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The keys the log shipper config parses: flat, not nested under
    /// `fields`, one object per line, no colour codes.
    #[test]
    fn json_lines_are_flat_with_the_shipped_keys() {
        let buf = Buf::default();
        let b = buf.clone();
        let sub = tracing_subscriber::registry().with(vec![json(move || b.clone())]);
        tracing::subscriber::with_default(sub, || {
            tracing::info!(target: "engine", order = "o-1", "order submitted");
            tracing::warn!(target: "exchange::binance", code = -2010, "order refused");
        });
        let got = lines(&buf);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["level"], "INFO");
        assert_eq!(got[0]["target"], "engine");
        assert_eq!(got[0]["message"], "order submitted");
        assert_eq!(got[0]["order"], "o-1");
        assert!(got[0].get("fields").is_none(), "{}", got[0]);
        let ts = got[0]["timestamp"].as_str().unwrap();
        assert!(ts.contains('T') && ts.ends_with('Z'), "{ts}");
        assert_eq!(got[1]["level"], "WARN");
        assert_eq!(got[1]["code"], -2010);
    }

    /// The shipper parses the keys the JSON test above pins; a renamed key
    /// would silently drop the level label or the bot's timestamps in Loki.
    #[test]
    fn alloy_config_reads_the_keys_written() {
        let alloy = include_str!("../../../deploy/alloy/config.alloy");
        for key in [
            r#"level = "level""#,
            r#"ts    = "timestamp""#,
            r#"format = "RFC3339Nano""#,
        ] {
            assert!(alloy.contains(key), "deploy/alloy/config.alloy lacks {key}");
        }
    }

    /// 10-byte cap, keep 2: lines go to run.jsonl until the next would
    /// pass the cap; then run.jsonl → .1, .1 → .2, the old .2 dropped. A
    /// line is never split; a reopened file continues its size.
    #[test]
    fn rotates_by_size_and_keeps_n() {
        let dir = std::env::temp_dir().join(format!("tradebot-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run.jsonl");
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap_or_default();
        let aside = |n: u32| dir.join(format!("run.jsonl.{n}"));
        let mut f = RotatingFile::open(&path, 10, 2).unwrap();
        f.write_all(b"aaaa\n").unwrap(); // 5
        f.write_all(b"bbbb\n").unwrap(); // 10: at the cap, not past it
        f.write_all(b"cccc\n").unwrap(); // would be 15 → rotate first
        assert_eq!(
            (read(&path), read(&aside(1))),
            ("cccc\n".into(), "aaaa\nbbbb\n".into())
        );
        drop(f);
        let mut f = RotatingFile::open(&path, 10, 2).unwrap(); // size 5 carried
        f.write_all(b"dddd\n").unwrap(); // 10
        f.write_all(b"eeee\n").unwrap(); // rotate: .1 → .2
        f.write_all(b"ffffffffffffffff\n").unwrap(); // longer than the cap: rotate, then whole
        f.write_all(b"g\n").unwrap(); // rotate again: the oldest file dropped
        assert_eq!(read(&path), "g\n");
        assert_eq!(read(&aside(1)), "ffffffffffffffff\n");
        assert_eq!(read(&aside(2)), "eeee\n");
        assert!(!aside(3).exists());
        let mut never = RotatingFile::open(&dir.join("big.jsonl"), 0, 1).unwrap();
        for _ in 0..10 {
            never.write_all(b"0123456789\n").unwrap();
        }
        assert!(!dir.join("big.jsonl.1").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_creates_the_directory_and_appends() {
        let dir = std::env::temp_dir().join(format!("tradebot-log-{}", std::process::id()));
        let path = dir.join("nested").join("run.jsonl");
        open(&path).unwrap().write_all(b"one\n").unwrap();
        open(&path).unwrap().write_all(b"two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
