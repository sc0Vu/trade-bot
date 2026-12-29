//! Test support: a throwaway migrated database for broker books.

use async_trait::async_trait;
use bot_core::{Fill, Instrument, InstrumentId, Notional, Position, Side, Split, Timestamp};
use std::sync::Arc;
use storage::{
    AuditLog, FundingEntry, HoldingRepository, JournalOrder, Ledger, LoggedTrade, OrderJournal,
    PaperAccountRepository, PaperStep, SqlStore, StorageError, TradeId,
};

/// A migrated SQLite file, deleted on drop. A file rather than
/// `:memory:`, where each pooled connection could see its own database.
pub struct TempDb {
    pub store: Arc<SqlStore>,
    path: std::path::PathBuf,
}

impl TempDb {
    pub async fn new() -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("trade-bot-broker-{}-{n}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let store = Arc::new(SqlStore::open(&url).await.unwrap());
        Self { store, path }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Books whose fill writes can be made to fail, as a full disk or a
/// lost database file would: [`FailingBooks::fail_writes`] turns every
/// `record_venue_fill`, `record_fill` and `record_paper_step` into a
/// backend error; everything else (journal, reads) goes to the real
/// store. For the fault matrix's "database fails after a venue fill".
pub struct FailingBooks {
    pub store: Arc<SqlStore>,
    fail: std::sync::atomic::AtomicBool,
}

impl FailingBooks {
    pub fn new(store: Arc<SqlStore>) -> Arc<Self> {
        Arc::new(Self {
            store,
            fail: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// From now on fill writes fail (`true`) or reach the store (`false`).
    pub fn fail_writes(&self, on: bool) {
        self.fail.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    fn check(&self) -> Result<(), StorageError> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            Err(StorageError::Backend(Box::new(std::io::Error::other(
                "disk I/O error",
            ))))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl Ledger for FailingBooks {
    async fn record_fill(
        &self,
        fill: &Fill,
        instrument: &Instrument,
    ) -> Result<(TradeId, Position), StorageError> {
        self.check()?;
        self.store.record_fill(fill, instrument).await
    }

    async fn record_venue_fill(
        &self,
        fill: &Fill,
        instrument: &Instrument,
        venue_trade_id: &str,
        client_order_id: &str,
    ) -> Result<Option<(TradeId, Position)>, StorageError> {
        self.check()?;
        self.store
            .record_venue_fill(fill, instrument, venue_trade_id, client_order_id)
            .await
    }

    async fn record_funding(
        &self,
        instrument: &InstrumentId,
        venue_id: &str,
        amount: Notional,
        ts: Timestamp,
    ) -> Result<Option<Position>, StorageError> {
        self.store
            .record_funding(instrument, venue_id, amount, ts)
            .await
    }

    async fn record_split(&self, split: &Split) -> Result<Option<Position>, StorageError> {
        self.store.record_split(split).await
    }
}

#[async_trait]
impl OrderJournal for FailingBooks {
    async fn insert_pending(
        &self,
        client_order_id: &str,
        instrument: &InstrumentId,
        side: Side,
        created_at: Timestamp,
    ) -> Result<(), StorageError> {
        self.store
            .insert_pending(client_order_id, instrument, side, created_at)
            .await
    }

    async fn mark_open(
        &self,
        client_order_id: &str,
        venue_order_id: i64,
    ) -> Result<(), StorageError> {
        self.store.mark_open(client_order_id, venue_order_id).await
    }

    async fn mark_closed(&self, client_order_id: &str) -> Result<(), StorageError> {
        self.store.mark_closed(client_order_id).await
    }

    async fn unfinished_orders(&self) -> Result<Vec<JournalOrder>, StorageError> {
        self.store.unfinished_orders().await
    }

    async fn recent_orders(&self, limit: u64) -> Result<Vec<JournalOrder>, StorageError> {
        self.store.recent_orders(limit).await
    }
}

#[async_trait]
impl HoldingRepository for FailingBooks {
    async fn upsert_holding(&self, position: &Position) -> Result<(), StorageError> {
        self.store.upsert_holding(position).await
    }

    async fn get_holding(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Option<Position>, StorageError> {
        self.store.get_holding(instrument).await
    }

    async fn list_holdings(&self) -> Result<Vec<Position>, StorageError> {
        self.store.list_holdings().await
    }
}

#[async_trait]
impl AuditLog for FailingBooks {
    async fn all_trades(&self) -> Result<Vec<LoggedTrade>, StorageError> {
        self.store.all_trades().await
    }

    async fn all_funding(&self) -> Result<Vec<FundingEntry>, StorageError> {
        self.store.all_funding().await
    }

    async fn all_splits(&self) -> Result<Vec<Split>, StorageError> {
        self.store.all_splits().await
    }

    async fn all_orders(&self) -> Result<Vec<JournalOrder>, StorageError> {
        self.store.all_orders().await
    }

    async fn trades_after(
        &self,
        after: Option<TradeId>,
    ) -> Result<Vec<(TradeId, Fill)>, StorageError> {
        self.store.trades_after(after).await
    }

    async fn last_trade_id(&self) -> Result<Option<TradeId>, StorageError> {
        self.store.last_trade_id().await
    }
}

#[async_trait]
impl PaperAccountRepository for FailingBooks {
    async fn load_paper_account(&self) -> Result<Option<String>, StorageError> {
        self.store.load_paper_account().await
    }

    async fn record_paper_step(&self, step: &PaperStep) -> Result<Option<TradeId>, StorageError> {
        self.check()?;
        self.store.record_paper_step(step).await
    }
}
