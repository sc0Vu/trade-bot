//! Venue boundary: the [`Provider`], [`MarketData`], and [`Broker`] traits,
//! and [`paper::PaperBroker`], the simulated broker used by backtest and
//! paper trading, [`binance`], the Binance spot client and provider, and
//! [`max`], the MAX (MaiCoin) spot client.
//!
//! A broker submits orders and reports fills; it never values an instrument
//! (invariant 4). How a simulated order fills is a pluggable
//! [`paper::FillModel`], so backtest and live differ only by which fill
//! model is plugged in; live's "model" is the real exchange.

pub mod account_cap;
pub mod account_share;
pub mod alpaca;
pub mod audit;
pub mod binance;
pub mod bybit;
pub mod cancel_after;
pub mod dividend_watch;
mod error;
pub mod etoro;
pub mod exposure;
#[cfg(test)]
mod fault_matrix;
pub mod fills_mark;
pub mod hyperliquid;
pub mod max;
pub mod metrics;
pub mod okx;
pub mod paper;
pub mod paper_books;
pub mod rate_limit;
pub mod revolut_x;
pub mod share_redis;
pub mod split_watch;
pub mod streak;
#[cfg(test)]
mod test_db;
pub mod tiingo;
mod traits;

pub use error::ExchangeError;
pub(crate) use error::{check_cfd_order, check_open_count, check_reduce_only};
pub use traits::{Books, Broker, Forgiven, InstrumentQuery, MarketData, Provider, QuoteCash};
