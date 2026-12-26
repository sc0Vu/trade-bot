//! A paper broker's durable state, for a local paper run that survives a
//! restart (`[paper] persist`): [`PaperAccount`].
//!
//! What must survive is what the trade log can't give back on its own:
//! the cash balance (spot) or the futures wallet and each isolated
//! position's margin (margined), the last price per instrument (the
//! balance check prices market orders at it, unrealized P&L marks at it),
//! and, for margined accounts, the margin terms the open positions were
//! opened under. Positions are in it too, so a restore can check them
//! against the books' own replay of the trade log.
//!
//! Not in it: working orders and their reservations. A restarted paper
//! run starts with none, as a venue run's startup reconcile cancels what
//! was left working: the strategy restores against a broker with no
//! orders, exactly as live.
//!
//! Each account also carries what it started with and what moved in or
//! out without a fill, so a restore can check the money adds up:
//!
//! - spot: `balance = initial + transferred + Σ (realized − basis)` over
//!   every position (a buy moves basis and cash together, a sale realized
//!   and cash, a dividend realized and cash);
//! - margined: `wallet + Σ isolated = initial + transferred + absorbed +
//!   Σ realized`, `absorbed` being what the venue took over at forced
//!   closes (an isolated liquidation's loss past its margin, the
//!   insurance fund, negative balance protection).
//!
//! Both within [`TOLERANCE`]: margin shares and partial-close basis shares
//! are divisions, rounded at Decimal's 28 digits, and the two sides of
//! each identity add them in a different order.

use bot_core::margin::MarginMode;
use bot_core::{Asset, Decimal, InstrumentId, Notional, Position, Price};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How far the money identities (module docs) may be off: Decimal
/// rounding of divided shares, never a real amount.
pub const TOLERANCE: Decimal = Decimal::from_parts(1, 0, 0, false, 12);

/// A paper broker's durable state (module docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaperAccount {
    /// [`super::PaperBroker`]: owned inventory and one quote balance.
    Spot(SpotAccount),
    /// [`super::PerpPaperBroker`]: perpetuals or CFDs on margin.
    Margin(MarginAccount),
}

impl PaperAccount {
    /// Every position the broker keeps a row for, flat ones with realized
    /// P&L included, by instrument.
    pub fn positions(&self) -> &[Position] {
        match self {
            Self::Spot(a) => &a.positions,
            Self::Margin(a) => &a.positions,
        }
    }

    /// `Err` unless its money adds up with its positions (module docs).
    pub fn check_money(&self) -> Result<(), String> {
        match self {
            Self::Spot(a) => a.check_money(),
            Self::Margin(a) => a.check_money(),
        }
    }
}

impl SpotAccount {
    /// `balance = initial + transferred + Σ (realized − basis)`, within
    /// [`TOLERANCE`]; always true without a balance.
    pub fn check_money(&self) -> Result<(), String> {
        let Some(c) = &self.cash else {
            return Ok(());
        };
        let flows: Notional = self
            .positions
            .iter()
            .map(|p| p.realized_pnl() - p.cost_basis())
            .sum();
        check_sum("cash balance", c.balance, c.initial + c.transferred + flows)
    }
}

impl MarginAccount {
    /// `wallet + Σ isolated = initial + transferred + absorbed + Σ
    /// realized`, within [`TOLERANCE`].
    pub fn check_money(&self) -> Result<(), String> {
        let realized: Notional = self.positions.iter().map(Position::realized_pnl).sum();
        let held: Notional = self.isolated.values().copied().sum();
        check_sum(
            "futures wallet and margins",
            self.wallet + held,
            self.initial + self.transferred + self.absorbed + realized,
        )
    }
}

/// [`PaperAccount::Spot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpotAccount {
    /// `None`: a broker that keeps no balance (refuses nothing for quote).
    pub cash: Option<SpotCash>,
    pub positions: Vec<Position>,
    /// Latest close per instrument.
    pub last_close: BTreeMap<InstrumentId, Price>,
}

/// A spot broker's quote balance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpotCash {
    pub asset: Asset,
    /// The balance it started with (`[paper] initial_cash`).
    pub initial: Notional,
    /// Net transfers in (positive) and out since.
    pub transferred: Notional,
    /// The balance now, fills applied.
    pub balance: Notional,
}

/// [`PaperAccount::Margin`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarginAccount {
    /// The wallet it started with (`[paper] initial_cash`).
    pub initial: Notional,
    /// Net transfers in (positive) and out since.
    pub transferred: Notional,
    /// Losses the venue took over at forced closes, in total.
    pub absorbed: Notional,
    /// Quote not held as isolated margin, realized P&L and fees included.
    pub wallet: Notional,
    /// Margin held by each open isolated position.
    pub isolated: BTreeMap<InstrumentId, Notional>,
    pub positions: Vec<Position>,
    /// Latest mark (funding mark or trade close) per instrument.
    pub marks: BTreeMap<InstrumentId, Price>,
    /// Leverage and margin mode per instrument when saved.
    pub terms: BTreeMap<InstrumentId, SavedTerms>,
    /// Number of the next forced close's order id (`liq-N`).
    pub next_liq: u64,
}

/// The part of a symbol's margin terms an open position depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedTerms {
    pub leverage: u32,
    pub mode: MarginMode,
}

/// `positions` sorted by instrument, so the same state always serializes
/// the same way.
pub(super) fn sorted(mut positions: Vec<Position>) -> Vec<Position> {
    positions.sort_by(|a, b| a.instrument().cmp(b.instrument()));
    positions
}

/// `Err` unless `got` and `want` are within [`TOLERANCE`]. The message
/// names what, never the amounts (errors are logged; money stays out of
/// logs).
fn check_sum(what: &str, got: Notional, want: Notional) -> Result<(), String> {
    if (got - want).get().abs() > TOLERANCE {
        return Err(format!(
            "the saved {what} doesn't add up with the books' positions: the saved account \
             and the trade log disagree"
        ));
    }
    Ok(())
}
