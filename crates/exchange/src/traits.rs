use crate::ExchangeError;
use async_trait::async_trait;
use bot_core::{
    AssetClass, Fill, Instrument, InstrumentId, MarketEvent, Notional, Order, OrderId, Position,
};
use storage::{AuditLog, HoldingRepository, Ledger, OrderJournal};

/// The persistence a venue broker keeps its books in: holdings to start
/// from, an idempotent fill ledger, the order journal, and the stored
/// trades with their venue ids (reconcile reads which positions are
/// ours). Any type with all four (`storage::SqlStore`) qualifies.
pub trait Books: Ledger + OrderJournal + HoldingRepository + AuditLog {}
impl<T: Ledger + OrderJournal + HoldingRepository + AuditLog + ?Sized> Books for T {}

/// Which instruments to fetch reference data for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstrumentQuery {
    /// Exactly these (the whitelist). Unknown ids are an error, not skipped,
    /// so a typo can't silently shrink the universe.
    Ids(Vec<InstrumentId>),
}

/// A venue and what it can do. Mints the market data feed and the broker,
/// and declares the asset classes it serves, so the engine can refuse a
/// strategy pointed at a venue that can't trade its instruments before
/// anything runs.
///
/// Backtest and live are both providers; the engine never knows which.
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;

    fn asset_classes(&self) -> &[AssetClass];

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError>;

    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError>;

    /// Reference data (tick, lot, minimums) for the requested instruments.
    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError>;
}

/// Ordered stream of market events. Backtest replays the same event types
/// live produces, so parity holds for every variant.
#[async_trait]
pub trait MarketData: Send {
    /// The next event, `Ok(None)` at end of stream. Events arrive in
    /// non-decreasing `ts()` order.
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError>;
}

/// Order execution. Submits and cancels orders, reports fills, and owns the
/// positions that result. Never values an instrument (invariant 4).
#[async_trait]
pub trait Broker: Send {
    /// Accepts an order to execute on a later event. Returns its id.
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError>;

    /// Cancels an order that hasn't filled yet.
    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError>;

    /// Settles pending orders against `event`, the newest market event, and
    /// returns the resulting fills in execution order. The engine calls this
    /// before the strategy sees `event`, so an order decided on event t
    /// fills no earlier than t+1. A live broker returns fills the venue
    /// reported since the last call.
    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError>;

    /// Current position; flat if never traded.
    fn position(&self, instrument: &InstrumentId) -> Position;

    /// Orders accepted but not yet filled, cancelled or expired, in
    /// submission order. The engine copies this into the strategy's
    /// `Context` so a strategy can cancel by id without a broker handle.
    fn open_orders(&self) -> Vec<Order>;

    /// Orders cancelled but not yet confirmed closed with every fill
    /// reported: they may still fill. Kept apart from `open_orders` so a
    /// strategy won't cancel twice, and copied into `Context` so it can
    /// wait until a cancelled order's last fill is in. Default: none (a
    /// broker whose cancel is final at once, like the paper broker).
    fn cancelling_orders(&self) -> Vec<Order> {
        Vec::new()
    }

    /// Fills that happened while the bot was down, recovered by the
    /// broker's startup reconcile, each returned once. Already in the
    /// positions; the engine hands them to the strategy's `on_fill` so it
    /// learns what became of its orders. Default: none (a paper broker
    /// never misses a fill).
    fn take_recovered_fills(&mut self) -> Vec<Fill> {
        Vec::new()
    }

    /// Losses the venue took over at a forced close (insurance fund,
    /// negative balance protection), in the order they happened: the
    /// account never paid them, so a report replaying fills must not
    /// either. Default: none (spot; a live venue's books show it).
    fn forgiven(&self) -> Vec<Forgiven> {
        Vec::new()
    }

    /// The id the venue knows order `id` by, for log lines only: never a
    /// decision input, so backtest and live stay identical. A live broker
    /// returns the client order id it sent; a fill recovered from an
    /// earlier run already carries that id. Default: `id` itself (the
    /// paper broker has no venue).
    fn client_order_id(&self, id: &OrderId) -> String {
        id.to_string()
    }

    /// The newest books trade id whose fill has reached the engine (from
    /// `settle` or `take_recovered_fills`), saved with the strategy's
    /// state: a restart hands the strategy every trade stored after it
    /// ([`crate::fills_mark`]). Default: none (a broker without books).
    fn fills_mark(&self) -> Option<i64> {
        None
    }

    /// Moves `delta` of quote into (positive) or out of (negative) the
    /// isolated margin of `instrument`'s open position: more margin moves
    /// the liquidation price away, less frees wallet. Takes effect at
    /// once, as on the venue (no fill, nothing to settle). Refused
    /// ([`ExchangeError::Rejected`] or a venue rejection) when there is no
    /// isolated position, the wallet can't cover an addition, or a removal
    /// would leave less than the position's initial margin. Default:
    /// refused (spot and brokers without isolated margin).
    async fn adjust_margin(
        &mut self,
        instrument: &InstrumentId,
        delta: Notional,
    ) -> Result<(), ExchangeError> {
        let _ = (instrument, delta);
        Err(ExchangeError::Rejected(
            "this broker holds no isolated margin to adjust",
        ))
    }

    /// Moves `amount` (> 0) of quote from venue `from`'s wallet to `to`'s
    /// ([`bot_core::Signal::Transfer`]), at once. Refused when the broker
    /// holds no such pair of wallets or `from` can't spare it. Default:
    /// refused (one wallet; no live broker transfers yet).
    async fn transfer(
        &mut self,
        from: &bot_core::VenueId,
        to: &bot_core::VenueId,
        amount: Notional,
    ) -> Result<(), ExchangeError> {
        let _ = (from, to, amount);
        Err(ExchangeError::Rejected(
            "this broker can't move funds between wallets",
        ))
    }

    /// What the broker holds in quote `asset` ([`QuoteCash`]): for showing
    /// the run's exposure to a stablecoin that lost its peg, and for
    /// sizing the depeg exit's buy of another one
    /// (`engine::DepegGate::exit_to`). Default: none (a venue broker's
    /// books hold the bot's fills, not the account's cash; the account's
    /// quote is other bots' and the owner's too).
    fn quote_cash(&self, asset: &bot_core::Asset) -> Option<QuoteCash> {
        let _ = asset;
        None
    }

    /// A paper broker's durable state ([`crate::paper::PaperAccount`]):
    /// what a persisted local paper run (`[paper] persist`) writes after
    /// every event and restores at its next start. Default: none (a venue
    /// broker's books are the venue's account).
    fn paper_account(&self) -> Option<crate::paper::PaperAccount> {
        None
    }

    /// Puts a fresh paper broker (no position, no order yet) in the state
    /// `account` describes. Refused ([`ExchangeError::PaperBooks`]) when
    /// its settings contradict the saved ones where it matters (another
    /// starting balance or quote asset, other margin terms under an open
    /// position, an open position outside the universe) or its money
    /// doesn't add up with its positions. Default: refused (not a paper
    /// broker).
    fn restore_paper_account(
        &mut self,
        account: crate::paper::PaperAccount,
    ) -> Result<(), ExchangeError> {
        let _ = account;
        Err(ExchangeError::PaperBooks(
            "this broker keeps no paper account".into(),
        ))
    }
}

/// A loss the venue absorbed at a forced close: `amount` (positive) of
/// Quote cash a broker holds ([`Broker::quote_cash`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteCash {
    /// What is held in the asset: a spot balance (its earn share
    /// included), a margin wallet plus isolated margins.
    pub held: bot_core::Notional,
    /// What a new buy may spend now (reservations and the earn share
    /// out; a margin account's available balance), never negative.
    pub spendable: bot_core::Notional,
}

/// quote the account kept that its fills say it lost, booked right after
/// the liquidation fill on `instrument` stamped `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forgiven {
    pub at: bot_core::Timestamp,
    pub instrument: bot_core::InstrumentId,
    pub amount: bot_core::Notional,
}
