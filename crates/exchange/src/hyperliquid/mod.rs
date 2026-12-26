//! Hyperliquid perpetuals (`hyperliquid:BTC` = Hyperliquid's coin `BTC`,
//! quoted and margined in USDC). Reference: the API docs,
//! hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api (read
//! 2026-12-25).
//!
//! Keyless only: [`public`] reads the perpetuals' reference data, margin
//! tables, candles and funding history from the one info endpoint
//! (`POST /info`); [`feed`] polls closed candles; [`paper`] pairs them with
//! the local perpetual paper broker; [`mark`] samples the live mark price
//! into bars for it; [`status`] follows each coin's listing. No order is
//! ever sent to Hyperliquid and no wallet is used.
//!
//! Numbers arrive as JSON strings (`"szDecimals"` and leverage are
//! integers); prices and sizes are parsed exactly into `Decimal`
//! (invariant 1).
//!
//! What the venue's rules mean here (docs read 2026-12-25, shapes checked
//! against the live endpoint the same day):
//!
//! - **Ids.** Coins are case-sensitive (`kPEPE`, `kBONK`); our symbols are
//!   uppercase, so `hyperliquid:KPEPE` is matched to `kPEPE` without case
//!   (two coins differing only in case → refused). Only the first perp dex
//!   (HIP-3 dexes' `dex:COIN` names are not served).
//! - **Tick.** Hyperliquid has no fixed tick: a perp price may carry 5
//!   significant figures and at most `6 − szDecimals` decimals, integers
//!   always allowed (docs, "Tick and lot size"). An [`bot_core::Instrument`]
//!   holds one tick, so [`tick_for`] takes the step those rules allow at
//!   today's mark price (BTC near 50,000 → 1; ETH near 1,600 → 0.1). Like
//!   every venue's filters here it is today's, not historical: a price far
//!   above today's could be finer than Hyperliquid accepts, one far below
//!   coarser (fewer prices, never an invalid one). No order is sent, so
//!   only paper rounding depends on it.
//! - **Lot.** `10^−szDecimals`, the minimum size too. **Minimum notional**
//!   10 USDC ([`MIN_NOTIONAL`]: the `MinTradeNtl` rejection, "Order must have
//!   minimum value of $10", docs "Error responses").
//! - **Margin.** Maintenance margin is half the initial margin at the tier's
//!   maximum leverage (docs, "Margining"), so a tier of max leverage L has
//!   rate 1/(2L); the deduction is Binance's "cum" exactly
//!   (`deduction_n = deduction_{n−1} + lower_bound_n · (rate_n −
//!   rate_{n−1})`, docs "Margin tiers"). [`public::parse_meta`] turns each
//!   coin's margin table into [`bot_core::margin::Brackets`] without a key.
//!   1/(2·3) = 1/6 is not a finite decimal: held to 28 places.
//! - **Liquidation.** At mark price, when equity falls below maintenance;
//!   the docs' formula `price − side·margin_available/size/(1 − l·side)`
//!   (`l` = maintenance rate) has the same root as the Binance formula
//!   [`bot_core::margin::liquidation_price`] uses (both solve equity =
//!   maintenance, linear in price), so the paper broker's is reused. No
//!   clearance fee ("Unlike CEXs there is no clearance fee"): clearance 0,
//!   what is left of the margin stays with the trader. Not modelled:
//!   partial liquidation of positions over 100,000 USDC (20% at a time),
//!   the book fill being worse than the liquidation price, and the
//!   backstop (below 2/3 of maintenance: the rest of the margin is lost).
//! - **Mark price.** Liquidation is on the mark price ("Liquidations use
//!   the mark price", docs "Liquidations", read 2026-12-26), a median of
//!   oracle-, book- and CEX-based prices updated ~every 3 s. Hyperliquid
//!   publishes no mark-price history and no mark candles: backtests check
//!   liquidation on the trade bar's range (a warning says so); paper runs
//!   sample the live mark ([`mark`]) and check each fully sampled bar on
//!   its sampled mark range, others on the trade range.
//! - **Funding.** Hourly (8-hourly in the oldest history, 2023), capped at
//!   0.5%/hour, paid on the oracle price (docs, "Funding"). The history
//!   carries no price: a backtest values a settlement at the open of the
//!   bar containing it, a paper run at the oracle price read when the
//!   settlement is first seen ([`paper`]).
//! - **Fees.** Base tier (Tier 0, under $5M 14-day volume) 0.045% taker /
//!   0.015% maker on perps (docs, "Fees"), in USDC: [`BASE_TAKER_FEE`],
//!   [`BASE_MAKER_FEE`]; unverified against an account (its rate depends on
//!   its volume and staking).

pub mod feed;
pub mod mark;
pub mod paper;
pub mod public;
pub mod status;

pub use public::{HyperliquidClient, PerpCoin};

use crate::rate_limit::{Kind, Limit};
use bot_core::{Decimal, Notional, Price};
use std::time::Duration;

/// Hyperliquid's REST host (mainnet; its info endpoint is `POST /info`).
pub const REST_URL: &str = "https://api.hyperliquid.xyz";
/// Venue id of Hyperliquid perpetuals (`hyperliquid:BTC`).
pub const VENUE: &str = "hyperliquid";
/// The quote and margin asset of every first-dex perpetual.
pub const QUOTE: &str = "USDC";
/// Smallest order value (docs, "Error responses": `MinTradeNtl`).
pub const MIN_NOTIONAL: Notional = Notional::new(Decimal::from_parts(10, 0, 0, false, 0));
/// Base-tier perps taker fee, 0.045% (docs, "Fees", read 2026-12-25).
pub const BASE_TAKER_FEE: Decimal = Decimal::from_parts(45, 0, 0, false, 5);
/// Base-tier perps maker fee, 0.015% (docs, "Fees", read 2026-12-25).
pub const BASE_MAKER_FEE: Decimal = Decimal::from_parts(15, 0, 0, false, 5);

/// The perp price decimals cap before `szDecimals` (docs: `MAX_DECIMALS`
/// is 6 for perps, 8 for spot).
const MAX_DECIMALS: u32 = 6;
/// Significant figures a non-integer price may carry.
const SIG_FIGS: i64 = 5;

/// Hyperliquid's REST limit: an aggregated weight of 1200 per minute per
/// IP (docs, "Rate limits and user limits", read 2026-12-25), with the
/// process's share ([`crate::rate_limit::headroom`]). Each info request
/// weighs [`INFO_WEIGHT`], candles one more per 60 returned, funding one
/// more per 20.
pub fn default_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(60),
        1200,
        crate::rate_limit::headroom(),
    )]
}

/// Weight of an info request (`meta`, `metaAndAssetCtxs`, `candleSnapshot`,
/// `fundingHistory`: "All other documented info requests have weight 20").
pub const INFO_WEIGHT: u64 = 20;

/// The finest price step Hyperliquid accepts for a perp of `sz_decimals`
/// at price `px` (module docs): `10^−d` with d = min(6 − szDecimals,
/// 4 − ⌊log10 px⌋), never coarser than 1 (integers are always valid).
/// `px` must be positive.
pub fn tick_for(px: Price, sz_decimals: u32) -> Price {
    let cap = MAX_DECIMALS.saturating_sub(sz_decimals);
    let sig = (SIG_FIGS - 1 - magnitude(px.get())).max(0);
    let d = u32::try_from(sig).unwrap_or(u32::MAX).min(cap);
    Price::new(Decimal::new(1, d.min(28)))
}

/// ⌊log10 x⌋ for x > 0, exactly (by digits, not floats).
fn magnitude(x: Decimal) -> i64 {
    if x >= Decimal::ONE {
        let digits = x.trunc().normalize().to_string().len();
        i64::try_from(digits).unwrap_or(i64::MAX) - 1
    } else {
        let mut m = 0i64;
        let mut y = x;
        while y < Decimal::ONE && y > Decimal::ZERO && m > -40 {
            y *= Decimal::TEN;
            m -= 1;
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// The docs' own examples, and today's coins: BTC (szDecimals 5) near
    /// 49,440 → 5 figures leave no decimals: 1; above 100,000 still 1
    /// (integers always valid); ETH (4) at 1,579.3 → 1 decimal (5 figures)
    /// = 0.1 (cap 2); SOL (2) at 61.165 → 3 decimals; kNEIRO (1) at
    /// 0.04035 → 6 decimals by figures, capped at 6 − 1 = 5; a coin of
    /// szDecimals 0 at 0.001234 → 7 by figures, capped at 6.
    #[test]
    fn tick_follows_significant_figures_and_the_decimals_cap() {
        let t = |px, sz| tick_for(Price::new(px), sz).get();
        assert_eq!(t(dec!(49440), 5), dec!(1));
        assert_eq!(t(dec!(123456), 5), dec!(1));
        assert_eq!(t(dec!(1579.3), 4), dec!(0.1));
        assert_eq!(t(dec!(61.165), 2), dec!(0.001));
        assert_eq!(t(dec!(0.04035), 1), dec!(0.00001));
        assert_eq!(t(dec!(0.001234), 0), dec!(0.000001));
        // Docs: "1234.5 is valid but 1234.56 is not" (szDecimals 0..2).
        assert_eq!(t(dec!(1234.5), 1), dec!(0.1));
        // Docs: szDecimals 1 → "0.01234 is valid but 0.012345 is not".
        assert_eq!(t(dec!(0.01234), 1), dec!(0.00001));
        // Exactly a power of ten.
        assert_eq!(t(dec!(10000), 0), dec!(1));
        assert_eq!(t(dec!(1), 0), dec!(0.0001));
        assert_eq!(t(dec!(0.1), 0), dec!(0.00001));
    }
}
