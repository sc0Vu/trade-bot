//! OKX spot (`okx:BTCUSDT` = instrument `BTC-USDT`). Reference: the v5 API
//! docs, www.okx.com/docs-v5/en (read 2026-12-23).
//!
//! Built so far: [`public`] reads instruments and candles without a key
//! (`fetch-data`, backtests, paper warm-up); [`ws`] streams closed candles
//! from the public business WebSocket; [`paper`] pairs them with the local
//! paper broker; [`status`] follows each pair's `state` (a suspension
//! halts the pair for the engine). No order reaches OKX: there is no
//! signed client yet.
//!
//! OKX sends every number as a JSON string (`"tickSz":"0.1"`,
//! `["1798020000000","47167.6",…]`); they are parsed exactly into
//! `Decimal` (invariant 1).

pub mod paper;
pub mod public;
pub mod signed;
pub mod status;
pub mod ws;

pub use public::OkxPublicClient;

use crate::rate_limit::{Kind, Limit};
use std::time::Duration;

/// OKX's REST host (production; the demo-trading environment shares it,
/// told apart by a header on signed requests).
pub const REST_URL: &str = "https://www.okx.com";
/// OKX's public business WebSocket, where candle channels live (the docs'
/// URL, without the `:8443` port older pages gave; checked 2026-12-23).
pub const WS_URL: &str = "wss://ws.okx.com/ws/v5/business";
/// Demo trading's business WebSocket (docs: `wss://wspap.okx.com/ws/v5/
/// business`; the handshake answered 101 on 2026-12-24): demo candles,
/// which follow demo trading's own book.
pub const DEMO_WS_URL: &str = "wss://wspap.okx.com/ws/v5/business";
/// Venue id of OKX instruments (`okx:BTCUSDT`).
pub const VENUE: &str = "okx";

/// Weight of one request in [`default_limits`]' window: OKX limits each
/// endpoint on its own, per IP, over 2 s (docs, read 2026-12-23):
/// `/market/candles` 40, `/market/history-candles` 20,
/// `/public/instruments` 20 (per IP and instrument type). One shared window
/// of 40 with the 20-a-window endpoints weighing 2 keeps every endpoint
/// under its limit, whatever the mix.
pub mod weight {
    /// `/api/v5/market/candles`: 40 per 2 s.
    pub const CANDLES: u64 = 1;
    /// `/api/v5/market/history-candles`: 20 per 2 s.
    pub const HISTORY_CANDLES: u64 = 2;
    /// `/api/v5/public/instruments`: 20 per 2 s.
    pub const INSTRUMENTS: u64 = 2;
}

/// OKX's public REST limits as one weight window (see [`weight`]): 40 per
/// 2 s, with the process's share ([`crate::rate_limit::headroom`]).
pub fn default_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(2),
        40,
        crate::rate_limit::headroom(),
    )]
}
