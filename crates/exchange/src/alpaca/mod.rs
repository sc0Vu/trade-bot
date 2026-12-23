//! Alpaca, US equities (`alpaca:AAPL` = Alpaca's `AAPL`). Reference: the
//! docs at docs.alpaca.markets (Market Data API v2 historical bars, assets,
//! fractional trading, authentication; read 2026-12-24).
//!
//! Built so far: [`client`] reads assets (filters) and historical bars
//! with a key (`fetch-data`, backtests); [`feed`] polls those bars as a
//! live feed; [`paper`] pairs it with the local paper broker. No order
//! reaches Alpaca. Never run against Alpaca: no key was at hand, every
//! test plays Alpaca from canned replies.
//!
//! Alpaca serves even its free IEX bars only to a key
//! (`APCA-API-KEY-ID` / `APCA-API-SECRET-KEY` headers; docs: "all market
//! data endpoints require authentication" except crypto). Prices are bare
//! JSON numbers (`"o":172.02`): read from their text into `Decimal`, never
//! through `f64` (invariant 1).
//!
//! Bars are always asked `adjustment=raw`: what traded, on the scale of
//! the day it traded. A split- or dividend-adjusted series is rewritten
//! with knowledge of corporate actions that came later (a lookahead in the
//! price scale), and a live run's bars are raw, so an adjusted backtest
//! would see a different series than the same strategy live (invariant 3).
//! Splits and dividends are replayed from `config/splits/alpaca.toml` and
//! `config/dividends/alpaca.toml` instead, as on eToro.
//!
//! Bars are always the IEX feed (`feed=iex`): the only real-time feed of
//! Alpaca's free plan, so a paper run's bars and a backtest's come from
//! the same source. The cache has no room for a second feed of one symbol
//! (`data/klines/alpaca/<SYM>-<iv>.jsonl`); SIP isn't offered.

pub mod client;
pub mod feed;
pub mod paper;

pub use client::{AlpacaAsset, AlpacaClient, AlpacaKeys};

use crate::rate_limit::{Kind, Limit};
use std::time::Duration;

/// Alpaca's market data host (paper and live keys alike).
pub const DATA_URL: &str = "https://data.alpaca.markets";
/// Trading API host of a paper account (fake money, its own keys).
pub const PAPER_URL: &str = "https://paper-api.alpaca.markets";
/// Trading API host of a live account (real money).
pub const LIVE_URL: &str = "https://api.alpaca.markets";
/// Venue id of Alpaca instruments (`alpaca:AAPL`).
pub const VENUE: &str = "alpaca";
/// Default environment variable holding the API key id.
pub const KEY_ID_VAR: &str = "ALPACA_API_KEY_ID";
/// Default environment variable holding the API secret key.
pub const SECRET_KEY_VAR: &str = "ALPACA_API_SECRET_KEY";
/// The bar feed every request names (see the module docs).
pub const FEED: &str = "iex";

/// Which Alpaca account a key belongs to: paper and live accounts have
/// separate keys and separate trading hosts (docs, 2026-12-24); market
/// data is one host for both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Account {
    Paper,
    Live,
}

impl Account {
    /// The account's trading API host (assets, and later orders).
    pub fn trading_url(self) -> &'static str {
        match self {
            Self::Paper => PAPER_URL,
            Self::Live => LIVE_URL,
        }
    }
}

/// Alpaca's free (Basic) plan allows 200 historical market data calls a
/// minute (docs, 2026-12-24). No trading API limit is published on the
/// pages read; its few calls here (one asset lookup per symbol) share this
/// window, with the process's share ([`crate::rate_limit::headroom`]).
pub fn default_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(60),
        200,
        crate::rate_limit::headroom(),
    )]
}
