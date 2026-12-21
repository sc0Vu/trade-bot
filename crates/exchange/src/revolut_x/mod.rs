//! Revolut X, Revolut's crypto exchange (`revolut-x:BTCUSD` = pair
//! `BTC/USD`). Reference: github.com/revolut-engineering/revolut-x-api
//! (`revolut-x-api-for-llm.md`, read 2026-12-21).
//!
//! One production host, no sandbox: every order would be real money. Every
//! useful endpoint is signed, candles and pair filters included (`GET
//! /candles/BTC-USD` answers 401 without a key, checked 2026-12-21); the
//! keyless ones serve only the latest 100 trades and 5 book levels. So even
//! a backtest needs a key ([`RevxKeys`]).
//!
//! Built so far: [`RevxClient`] reads pairs, candles and the account's fee
//! tier, for `fetch-data` and backtests. Not yet run with a real key: the
//! parsing is pinned to the reference's examples only.

pub mod client;
pub mod sign;

pub use client::RevxClient;
pub use sign::RevxKeys;

use crate::rate_limit::{Kind, Limit};
use std::time::Duration;

/// Revolut X's REST host; request paths start at `/api/1.0`.
pub const REST_URL: &str = "https://revx.revolut.com";
/// Venue id of Revolut X instruments (`revolut-x:BTCUSD`).
pub const VENUE: &str = "revolut-x";
/// Default environment variable of the API key (64 characters).
pub const API_KEY_VAR: &str = "REVOLUT_X_API_KEY";
/// Default environment variable of the Ed25519 private key: the PEM file's
/// text, or its base64 body alone (one line, for env files).
pub const PRIVATE_KEY_VAR: &str = "REVOLUT_X_PRIVATE_KEY";

/// Revolut X's published limit on signed endpoints: 1000 requests a minute
/// (reference, read 2026-12-21), with this process's headroom.
pub fn default_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(60),
        1000,
        crate::rate_limit::headroom(),
    )]
}
