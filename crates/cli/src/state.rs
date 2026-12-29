//! Saving and restoring the strategy's state for `run`.
//!
//! State is saved under the strategy's name with a hash of its params:
//! state saved for other params (another coin list, another period) doesn't
//! apply and is ignored. The engine's observer only publishes the latest
//! state on a `watch` channel; a background task writes it, so the trading
//! loop never waits for the database, and quick successive changes collapse
//! into one write. A failed write is a warning: it costs restart state, not
//! money.
//!
//! Each state is saved with the broker's fills mark of the same event
//! (`exchange::fills_mark`): the restart hands the strategy every fill
//! booked after it.
//!
//! The engine's daily loss limit (`[engine] daily_loss`) keeps its day
//! ([`engine::DayMark`]) in the same table under [`DAILY_LOSS_KEY`]: the
//! P&L it measures from is the books', so the mark belongs with them, and
//! a restart in the middle of a UTC day keeps the day's baseline.

use anyhow::Context as _;
use bot_core::Timestamp;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use storage::{SavedState, StrategyStateRepository};
use tokio::sync::watch;

/// SHA-256 over the strategy's name and its params table (whose keys
/// serialize in sorted order), in hex.
pub fn params_hash(name: &str, params: &toml::Table) -> String {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.update([0]);
    h.update(params.to_string().as_bytes());
    hex::encode(h.finalize())
}

/// What a run resumes from: the strategy's saved state and the fills mark
/// saved with it.
#[derive(Clone, Debug, PartialEq)]
pub struct Resume {
    pub state: serde_json::Value,
    /// `None`: saved before the mark existed.
    pub fills_mark: Option<i64>,
}

/// One saved moment: a state and the fills mark of the same event.
type Moment = Option<(serde_json::Value, Option<i64>)>;

/// The state to resume from: `strategy`'s saved state, if it was saved
/// under the same params.
pub async fn load(
    books: &dyn StrategyStateRepository,
    strategy: &str,
    hash: &str,
) -> anyhow::Result<Option<Resume>> {
    let Some(saved) = books
        .load_state(strategy)
        .await
        .context("loading strategy state")?
    else {
        return Ok(None);
    };
    if saved.params_hash != hash {
        tracing::warn!(strategy, "saved state is for other params; starting fresh");
        return Ok(None);
    }
    match serde_json::from_str(&saved.state) {
        Ok(state) => Ok(Some(Resume {
            state,
            fills_mark: saved.fills_mark.map(storage::TradeId::get),
        })),
        Err(e) => {
            tracing::warn!(strategy, error = %e, "saved state is not valid JSON; starting fresh");
            Ok(None)
        }
    }
}

/// The row the daily loss limit's day is saved under in the strategy state
/// table: never a strategy's name (registered names have no colon).
pub const DAILY_LOSS_KEY: &str = "engine:daily_loss";
/// The params hash the day is saved with: the mark's own format version
/// (the limit itself may change between runs: the baseline doesn't
/// depend on it).
const DAY_FORMAT: &str = "day-mark-v1";

/// The daily loss limit's saved day, if the books hold one. Unreadable →
/// warning and none (the day starts afresh at the first candle).
pub async fn load_day(
    books: &dyn StrategyStateRepository,
) -> anyhow::Result<Option<engine::DayMark>> {
    let Some(saved) = load(books, DAILY_LOSS_KEY, DAY_FORMAT).await? else {
        return Ok(None);
    };
    match serde_json::from_value(saved.state) {
        Ok(mark) => Ok(Some(mark)),
        Err(e) => {
            tracing::warn!(error = %e, "saved daily loss day unreadable; the day starts afresh");
            Ok(None)
        }
    }
}

/// A writer for the daily loss limit's day ([`DayMark`](engine::DayMark)):
/// publish each snapshot's with [`publish_day`].
pub fn day_saver(
    books: Arc<dyn StrategyStateRepository>,
    initial: Option<engine::DayMark>,
    now: fn() -> Timestamp,
) -> Saver {
    let initial = initial.and_then(|m| serde_json::to_value(m).ok());
    Saver::start(
        books,
        DAILY_LOSS_KEY.to_owned(),
        DAY_FORMAT.to_owned(),
        initial.map(|state| Resume {
            state,
            fills_mark: None,
        }),
        now,
    )
}

/// Publishes `mark` to a [`day_saver`]: written only when it changed (a
/// new day, the limit reached).
pub fn publish_day(saver: &Saver, mark: Option<engine::DayMark>) {
    let Some(value) = mark.and_then(|m| serde_json::to_value(m).ok()) else {
        return;
    };
    saver.publish(&Some(value), None);
}

/// Writes the latest published state in the background.
pub struct Saver {
    tx: watch::Sender<Moment>,
    task: tokio::task::JoinHandle<()>,
}

impl Saver {
    /// Starts the writer; `initial` is what is already stored, so it isn't
    /// written again.
    pub fn start(
        books: Arc<dyn StrategyStateRepository>,
        strategy: String,
        hash: String,
        initial: Option<Resume>,
        now: fn() -> Timestamp,
    ) -> Self {
        let (tx, mut rx) = watch::channel(initial.map(|r| (r.state, r.fills_mark)));
        rx.mark_unchanged();
        let task = tokio::spawn(async move {
            // Ends once the sender is dropped and the last value is written.
            while rx.changed().await.is_ok() {
                let Some((state, fills_mark)) = rx.borrow_and_update().clone() else {
                    continue;
                };
                let saved = SavedState {
                    params_hash: hash.clone(),
                    state: state.to_string(),
                    updated_at: now(),
                    fills_mark: fills_mark.map(storage::TradeId::from_saved),
                };
                if let Err(e) = books.save_state(&strategy, &saved).await {
                    tracing::warn!(error = %e, "strategy state not saved; a restart would start fresh");
                }
            }
        });
        Self { tx, task }
    }

    /// Publishes `state` with the fills mark of the same event if either
    /// differs from the last published.
    pub fn publish(&self, state: &Option<serde_json::Value>, fills_mark: Option<i64>) {
        let Some(state) = state else { return };
        self.tx.send_if_modified(|cur| {
            if cur
                .as_ref()
                .is_some_and(|(s, m)| s == state && *m == fills_mark)
            {
                false
            } else {
                *cur = Some((state.clone(), fills_mark));
                true
            }
        });
    }

    /// Waits until the last published state is written.
    pub async fn finish(self) {
        drop(self.tx);
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage::SqlStore;

    #[test]
    fn hash_depends_on_name_and_params_only() {
        let a: toml::Table = toml::from_str("coins = [\"binance:BTCUSDT\"]\nlookback = 2").unwrap();
        let reordered: toml::Table =
            toml::from_str("lookback = 2\ncoins = [\"binance:BTCUSDT\"]").unwrap();
        let other: toml::Table =
            toml::from_str("coins = [\"binance:BTCUSDT\"]\nlookback = 3").unwrap();
        assert_eq!(params_hash("m", &a), params_hash("m", &reordered));
        assert_ne!(params_hash("m", &a), params_hash("m", &other));
        assert_ne!(params_hash("m", &a), params_hash("n", &a));
    }

    struct Db(Arc<SqlStore>, std::path::PathBuf);
    impl Drop for Db {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.1);
        }
    }
    /// A fresh database per test (tests run in parallel).
    async fn db() -> Db {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("trade-bot-state-{}-{n}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let s = SqlStore::open(&format!("sqlite://{}?mode=rwc", path.display()))
            .await
            .unwrap();
        Db(Arc::new(s), path)
    }

    fn at() -> Timestamp {
        Timestamp::from_millis(42)
    }

    /// A run's observer writes the last state it saw when the run ends,
    /// on the error path too (`finish_state` runs before the error is
    /// returned); a second call is a no-op.
    #[tokio::test]
    async fn the_run_observer_flushes_state_at_the_end() {
        use engine::Observer;
        let db = db().await;
        let mut obs = crate::telemetry::RunObserver {
            include_money: false,
            live: None,
            state: Some(Saver::start(
                db.0.clone(),
                "s".into(),
                "h1".into(),
                None,
                at,
            )),
            day: None,
            paper: None,
        };
        obs.on_snapshot(&engine::Snapshot {
            strategy_state: Some(serde_json::json!({ "v": 1, "n": 7 })),
            fills_mark: Some(5),
            ..engine::Snapshot::default()
        });
        // Same state, mark moved on (the fills it marks changed nothing
        // the strategy saves): written all the same.
        obs.on_snapshot(&engine::Snapshot {
            strategy_state: Some(serde_json::json!({ "v": 1, "n": 7 })),
            fills_mark: Some(6),
            ..engine::Snapshot::default()
        });
        obs.finish_state().await;
        obs.finish_state().await;
        assert_eq!(
            load(&*db.0, "s", "h1").await.unwrap(),
            Some(Resume {
                state: serde_json::json!({ "v": 1, "n": 7 }),
                fills_mark: Some(6)
            })
        );
    }

    /// The last state published before finish is the one stored, it loads
    /// back under the same params, and not under others.
    #[tokio::test]
    async fn latest_state_is_written_and_loads_back() {
        let db = db().await;
        let saver = Saver::start(db.0.clone(), "s".into(), "h1".into(), None, at);
        saver.publish(&Some(serde_json::json!({ "v": 1, "n": 1 })), None);
        saver.publish(&Some(serde_json::json!({ "v": 1, "n": 2 })), Some(3));
        saver.publish(&None, Some(4));
        saver.finish().await;
        assert_eq!(
            load(&*db.0, "s", "h1").await.unwrap(),
            Some(Resume {
                state: serde_json::json!({ "v": 1, "n": 2 }),
                fills_mark: Some(3)
            })
        );
        assert_eq!(load(&*db.0, "s", "other").await.unwrap(), None);
        assert_eq!(load(&*db.0, "nobody", "h1").await.unwrap(), None);
    }

    /// The daily loss day round-trips through the books under its own key,
    /// money as a string; a strategy's row beside it is untouched, and a
    /// row of another format loads as none.
    #[tokio::test]
    async fn the_daily_loss_day_is_saved_beside_the_strategy_state() {
        let db = db().await;
        assert_eq!(load_day(&*db.0).await.unwrap(), None);
        let mark = engine::DayMark {
            day: Timestamp::from_millis(86_400_000),
            baseline: bot_core::Notional::new(rust_decimal_macros::dec!(-12.5)),
            tripped: true,
        };
        let saver = day_saver(db.0.clone(), None, at);
        publish_day(&saver, None);
        publish_day(&saver, Some(mark));
        saver.finish().await;
        assert_eq!(load_day(&*db.0).await.unwrap(), Some(mark));
        let raw = load(&*db.0, DAILY_LOSS_KEY, DAY_FORMAT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(raw.state["baseline"], serde_json::json!("-12.5"));
        assert_eq!(load(&*db.0, "s", "h1").await.unwrap(), None);
        let other = Saver::start(db.0.clone(), DAILY_LOSS_KEY.into(), "v0".into(), None, at);
        other.publish(&Some(serde_json::json!({ "x": 1 })), None);
        other.finish().await;
        assert_eq!(load_day(&*db.0).await.unwrap(), None);
    }
}
