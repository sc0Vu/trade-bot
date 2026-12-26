use crate::StorageError;
use async_trait::async_trait;
use bot_core::{Fill, Instrument, InstrumentId, Notional, Position, Side, Split, Timestamp};
use std::fmt;

/// Database id of a stored trade. Assigned on insert, increasing in insert
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TradeId(pub(crate) i64);

impl TradeId {
    pub fn get(self) -> i64 {
        self.0
    }

    /// An id read back from where it was kept as a number (a saved
    /// [`SavedState::fills_mark`]); only meaningful against the same books.
    pub fn from_saved(id: i64) -> Self {
        Self(id)
    }
}

impl fmt::Display for TradeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Append-only log of fills. Trades are never updated or deleted: the log
/// is the record that holdings and reports are derived from.
#[async_trait]
pub trait TradeRepository: Send + Sync {
    /// Appends one fill.
    async fn insert_trade(&self, fill: &Fill) -> Result<TradeId, StorageError>;

    /// The fill stored under `id`, or `None` if there is none.
    async fn get_trade(&self, id: TradeId) -> Result<Option<Fill>, StorageError>;

    /// Fills for `instrument` with `from <= ts < to`, oldest first (ties in
    /// insert order), so replaying them reproduces the position.
    async fn list_trades(
        &self,
        instrument: &InstrumentId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<Vec<(TradeId, Fill)>, StorageError>;

    /// The latest `limit` fills across all instruments, newest first (by
    /// fill time, then insert order), each with the order it belongs to.
    /// For display: a status page or API.
    async fn recent_trades(&self, limit: u64) -> Result<Vec<StoredTrade>, StorageError>;
}

/// A trade as stored, with what the fill alone can't say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredTrade {
    pub id: TradeId,
    pub fill: Fill,
    /// The journal's id for the fill's order (`JournalOrder::client_order_id`,
    /// run-tagged, unique across runs; `fill.order_id` restarts at `o-1`
    /// every run). `None` for paper fills and fills recorded before the
    /// column existed.
    pub client_order_id: Option<String>,
}

/// A stored trade with every id it was recorded under: what an audit needs
/// to match it against the venue's own record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedTrade {
    pub id: TradeId,
    pub fill: Fill,
    /// The venue's trade id (`Ledger::record_venue_fill`); `None` for a
    /// paper fill.
    pub venue_trade_id: Option<String>,
    /// As [`StoredTrade::client_order_id`].
    pub client_order_id: Option<String>,
}

/// A funding payment as stored by [`Ledger::record_funding`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FundingEntry {
    pub instrument: InstrumentId,
    /// The venue's id for the payment (Binance `tranId`).
    pub venue_id: String,
    /// Positive: received.
    pub amount: Notional,
    pub ts: Timestamp,
}

/// The whole record, read back for an audit: every trade, funding payment
/// and journaled order, so the holdings can be rebuilt from scratch and
/// compared with what is stored and with the venue. Read-only.
#[async_trait]
pub trait AuditLog: Send + Sync {
    /// Every trade in insert order: the order [`Ledger`] folded them into
    /// the holdings, so replaying them in this order must reproduce the
    /// stored holdings exactly (average cost is order-dependent).
    async fn all_trades(&self) -> Result<Vec<LoggedTrade>, StorageError>;

    /// Every funding payment, in insert order.
    async fn all_funding(&self) -> Result<Vec<FundingEntry>, StorageError>;

    /// Every split applied to the books, in the order recorded.
    async fn all_splits(&self) -> Result<Vec<Split>, StorageError>;

    /// Every journaled order in any status, oldest first.
    async fn all_orders(&self) -> Result<Vec<JournalOrder>, StorageError>;

    /// Every trade recorded after `after` (all when `None`), in insert
    /// order: what a strategy hasn't been given since its saved
    /// [`SavedState::fills_mark`].
    async fn trades_after(
        &self,
        after: Option<TradeId>,
    ) -> Result<Vec<(TradeId, Fill)>, StorageError>;

    /// The newest trade's id, `None` while no trade is stored: a broker's
    /// [`SavedState::fills_mark`] once it has handed every stored fill on.
    async fn last_trade_id(&self) -> Result<Option<TradeId>, StorageError>;
}

/// Current position per instrument, one row each. A cache of the trade log
/// so startup needn't replay every fill.
#[async_trait]
pub trait HoldingRepository: Send + Sync {
    /// Inserts or replaces the holding for `position.instrument()`. Bypasses
    /// the trade log: use it to rebuild from a replay; record live fills
    /// with [`Ledger::record_fill`].
    async fn upsert_holding(&self, position: &Position) -> Result<(), StorageError>;

    /// The stored holding, or `None` if the instrument was never held.
    async fn get_holding(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Option<Position>, StorageError>;

    /// Every stored holding, flat ones included, ordered by instrument.
    async fn list_holdings(&self) -> Result<Vec<Position>, StorageError>;
}

/// Writes that must change trades and holdings together.
#[async_trait]
pub trait Ledger: Send + Sync {
    /// Records one fill atomically. In a single transaction it appends the
    /// fill to the trade log and folds it into the stored holding (flat if
    /// none) with `Position::apply`. Returns the trade id and the new
    /// position.
    ///
    /// Either both writes land or neither does: a fill the position rejects
    /// (`StorageError::Rejected`) or a database failure leaves storage
    /// unchanged. Storage applies the fill itself rather than accepting a
    /// caller-computed position, so the holding can't drift from the log.
    async fn record_fill(
        &self,
        fill: &Fill,
        instrument: &Instrument,
    ) -> Result<(TradeId, Position), StorageError>;

    /// [`record_fill`](Self::record_fill) for a fill the venue reported
    /// under `venue_trade_id`, for the journaled order `client_order_id`,
    /// idempotently: if that trade is already recorded for this
    /// instrument, nothing is written and `None` comes back. Lets a restart
    /// replay the venue's trade history without counting a fill twice.
    async fn record_venue_fill(
        &self,
        fill: &Fill,
        instrument: &Instrument,
        venue_trade_id: &str,
        client_order_id: &str,
    ) -> Result<Option<(TradeId, Position)>, StorageError>;

    /// Records a funding payment the venue booked under `venue_id`
    /// (positive: received) and adds it to the holding's realized P&L
    /// (`Position::credit`), in one transaction, idempotently: already
    /// recorded for this instrument → nothing written, `None`. Returns
    /// the new position.
    async fn record_funding(
        &self,
        instrument: &InstrumentId,
        venue_id: &str,
        amount: Notional,
        ts: Timestamp,
    ) -> Result<Option<Position>, StorageError>;

    /// Applies `split` to the instrument's holding (units × ratio, money
    /// unchanged: `Position::apply_split`) and records it, in one
    /// transaction, idempotently: already recorded (same instrument and
    /// time) → nothing written, `None`. No trade stored before the split's
    /// time → it predates the books: nothing written, `None`. Refused
    /// (nothing written) when trades are stored on both sides of it: the
    /// later ones' units are on the new scale, so multiplying the whole
    /// holding would be wrong; such books need sorting by hand. Returns
    /// the new position.
    async fn record_split(&self, split: &Split) -> Result<Option<Position>, StorageError>;
}

/// A strategy's saved state, as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedState {
    /// Hash of the params it was saved under: state saved for other params
    /// (another coin list) doesn't apply.
    pub params_hash: String,
    /// JSON from the strategy's `save_state`.
    pub state: String,
    pub updated_at: Timestamp,
    /// The highest trade the strategy had been given when this state was
    /// taken (`Broker::fills_mark`); `None` without books, or saved before
    /// the mark existed.
    pub fills_mark: Option<TradeId>,
}

/// The last state each strategy saved, one row per strategy name.
#[async_trait]
pub trait StrategyStateRepository: Send + Sync {
    /// The state `strategy` last saved, if any.
    async fn load_state(&self, strategy: &str) -> Result<Option<SavedState>, StorageError>;

    /// Replaces `strategy`'s saved state.
    async fn save_state(&self, strategy: &str, saved: &SavedState) -> Result<(), StorageError>;
}

/// Where an order stands in the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderStatus {
    /// Written before the submit request went out; the venue may or may
    /// not have it.
    Pending,
    /// The venue acknowledged it and gave its own id.
    Open,
    /// Nothing more can fill, and every fill is recorded.
    Closed,
}

/// One journaled order: enough to find it on the venue again and to check
/// its trades, not a full copy of the order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalOrder {
    /// The id sent as the venue's client order id.
    pub client_order_id: String,
    pub instrument: InstrumentId,
    pub side: Side,
    pub status: OrderStatus,
    /// Set once the venue acknowledged the order.
    pub venue_order_id: Option<i64>,
    pub created_at: Timestamp,
}

/// Journal of orders sent to a venue, so a restart can find every order
/// the bot may still have out there.
///
/// Write order matters: [`insert_pending`](Self::insert_pending) *before*
/// the request is sent, [`mark_open`](Self::mark_open) on the ack,
/// [`mark_closed`](Self::mark_closed) only after the order's last fill is
/// recorded. A crash at any point then leaves a row that is either closed
/// or worth checking.
#[async_trait]
pub trait OrderJournal: Send + Sync {
    /// Journals a new order as [`OrderStatus::Pending`]. A reused
    /// `client_order_id` is an error.
    async fn insert_pending(
        &self,
        client_order_id: &str,
        instrument: &InstrumentId,
        side: Side,
        created_at: Timestamp,
    ) -> Result<(), StorageError>;

    /// Records the venue's ack. Unknown `client_order_id` is an error.
    async fn mark_open(
        &self,
        client_order_id: &str,
        venue_order_id: i64,
    ) -> Result<(), StorageError>;

    /// Marks the order finished. Unknown `client_order_id` is an error.
    async fn mark_closed(&self, client_order_id: &str) -> Result<(), StorageError>;

    /// Every order not yet closed, oldest first.
    async fn unfinished_orders(&self) -> Result<Vec<JournalOrder>, StorageError>;

    /// The latest `limit` journaled orders in any status, newest first. For
    /// display: a status page or API.
    async fn recent_orders(&self, limit: u64) -> Result<Vec<JournalOrder>, StorageError>;
}

/// A credit to a holding's realized P&L that no fill explains (a perp
/// funding payment, a dividend), booked by a paper step into the
/// `funding` table under `venue_id` (unique per instrument) so a replay
/// of the books (`audit`) finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaperCredit {
    pub instrument: InstrumentId,
    pub venue_id: String,
    /// Positive: received.
    pub amount: Notional,
    pub ts: Timestamp,
}

/// Everything one event did to a persisted paper account, written as one
/// transaction by [`PaperAccountRepository::record_paper_step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaperStep {
    /// Fills in the order the broker made them, each with the instrument
    /// it is booked against (asset-class math, invariant 4).
    pub fills: Vec<(Fill, Instrument)>,
    pub credits: Vec<PaperCredit>,
    /// A split the broker applied (units × ratio).
    pub split: Option<Split>,
    /// The broker's positions after the event, every instrument it holds a
    /// row for (flat ones with realized P&L included): each holding the
    /// step touches must come out of storage's own fold equal to its entry
    /// (missing = flat), or nothing is written.
    pub expect: Vec<Position>,
    /// The broker's account (JSON) after the event.
    pub account: String,
    /// The event's time, stored with the account.
    pub at: Timestamp,
}

/// The durable state of a persisted local paper run (`[paper] persist`):
/// the fills go to the trade log and fold into the holdings exactly as a
/// venue run's do, and the broker state the log can't give back (cash or
/// wallet, isolated margins, last prices) is kept beside them, in the
/// same transaction.
#[async_trait]
pub trait PaperAccountRepository: Send + Sync {
    /// The account JSON last written, if any.
    async fn load_paper_account(&self) -> Result<Option<String>, StorageError>;

    /// Writes `step` in one transaction: fills appended and folded into
    /// their holdings (`Position::apply`, as [`Ledger::record_fill`]),
    /// credits booked (as [`Ledger::record_funding`]; one already recorded
    /// under its id is an error here: the broker counted it), the split
    /// applied (as [`Ledger::record_split`]), every touched holding
    /// compared with [`PaperStep::expect`], then the account replaced.
    /// Any refusal or mismatch ([`StorageError::Diverged`]) writes
    /// nothing. Returns the id of the last trade appended (`None`: no
    /// fill).
    async fn record_paper_step(&self, step: &PaperStep) -> Result<Option<TradeId>, StorageError>;
}
