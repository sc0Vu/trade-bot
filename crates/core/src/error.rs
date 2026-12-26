use thiserror::Error as ThisError;

/// Validation failure when building a core type. Messages name the broken
/// rule, never the money values involved, so they are safe to log.
#[derive(Debug, Clone, PartialEq, Eq, ThisError)]
pub enum Error {
    /// Identifier is empty, too long, or contains a character outside its
    /// allowed set.
    #[error("invalid {kind}: {value:?}")]
    InvalidId { kind: &'static str, value: String },
    /// Text is not an exact decimal (floats, exponents and overflow are rejected).
    #[error("invalid decimal: {0:?}")]
    InvalidDecimal(String),
    #[error("invalid instrument: {0}")]
    InvalidInstrument(&'static str),
    #[error("invalid candle: {0}")]
    InvalidCandle(&'static str),
    #[error("invalid quote: {0}")]
    InvalidQuote(&'static str),
    #[error("invalid split: {0}")]
    InvalidSplit(&'static str),
    #[error("invalid dividend: {0}")]
    InvalidDividend(&'static str),
    /// A market-wide series value that would be known before its day ended.
    #[error("invalid indicator value: {0}")]
    InvalidIndicator(&'static str),
    /// A regulatory filing that is malformed or known before it was
    /// accepted.
    #[error("invalid filing: {0}")]
    InvalidFiling(&'static str),
    #[error("invalid order: {0}")]
    InvalidOrder(&'static str),
    #[error("invalid fill: {0}")]
    InvalidFill(&'static str),
    #[error("invalid position: {0}")]
    InvalidPosition(&'static str),
    /// Fill can't be applied to the position (wrong instrument, oversell,
    /// fee in an asset v1 can't value). The position is left unchanged.
    #[error("position update rejected: {0}")]
    PositionUpdate(&'static str),
}

/// Why an order would be rejected by the venue's filters. Checked by
/// `Instrument::check_order` before submit, identically in backtest and live,
/// so a backtest never fills an order the venue would refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ThisError)]
pub enum FilterError {
    #[error("quantity must be positive")]
    NonPositiveQty,
    #[error("price must be positive")]
    NonPositivePrice,
    #[error("quantity below instrument minimum")]
    BelowMinQty,
    #[error("quantity is not a multiple of lot size")]
    QtyNotOnLot,
    #[error("price is not a multiple of tick size")]
    PriceNotOnTick,
    #[error("notional below instrument minimum")]
    BelowMinNotional,
    /// Binance `PERCENT_PRICE_BY_SIDE` (`-1013`): see [`crate::PriceBand`].
    #[error("price outside the venue's band around its average price")]
    OutsidePriceBand,
    /// Binance `MAX_NUM_ORDERS` (`-1013`).
    #[error("too many open orders on the instrument")]
    TooManyOpenOrders,
    /// Binance `MAX_NUM_ALGO_ORDERS` (`-1013`).
    #[error("too many open stop orders on the instrument")]
    TooManyOpenStops,
    /// A price, quantity or notional past what `Decimal` holds (~7.9e28)
    /// or a quotient too fine for it: no venue trades it, so the order is
    /// refused instead of the arithmetic panicking.
    #[error("value out of range for the instrument's arithmetic")]
    Overflow,
}
