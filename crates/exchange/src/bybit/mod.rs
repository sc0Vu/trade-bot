//! Bybit spot (`bybit:BTCUSDT` = Bybit's `BTCUSDT`). Reference: the v5 API
//! docs, bybit-exchange.github.io/docs/v5/intro (read 2026-12-24).
//!
//! Keyless only: [`public`] reads spot instruments and candles
//! (`fetch-data`, backtests, paper warm-up); [`ws`] streams closed candles
//! from the public spot WebSocket; [`paper`] pairs them with the local
//! paper broker; [`status`] follows each pair's listing (a pair Bybit stops
//! listing halts for the engine). No order is ever sent to Bybit.
//!
//! Bybit sends every number as a JSON string (`"tickSize":"0.1"`,
//! `["1798099200000","47822.6",…]`); they are parsed exactly into
//! `Decimal` (invariant 1).

pub mod paper;
pub mod public;
pub mod status;
pub mod ws;

pub use public::BybitPublicClient;

use crate::rate_limit::{Kind, Limit};
use bot_core::Decimal;
use std::time::Duration;

/// Bybit's REST host (production; no testnet is used: its book trades
/// apart from production's).
pub const REST_URL: &str = "https://api.bybit.com";
/// Bybit's public spot WebSocket (docs, "Connect"; the handshake answered
/// on 2026-12-24).
pub const WS_URL: &str = "wss://stream.bybit.com/v5/public/spot";
/// Venue id of Bybit instruments (`bybit:BTCUSDT`).
pub const VENUE: &str = "bybit";

/// Bybit's REST limit as one window: 600 requests per 5 s per IP, every
/// endpoint alike (docs, "Rate Limit", read 2026-12-24; past it Bybit
/// answers HTTP 403 and bans the IP for at least 10 minutes), with the
/// process's share ([`crate::rate_limit::headroom`]).
pub fn default_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(5),
        600,
        crate::rate_limit::headroom(),
    )]
}

/// A Bybit spot pair's published fee for the lowest tier (VIP 0), as
/// Bybit's help center states it (read 2026-12-24, "Trading Fee
/// Structure"); unverified against an account: Bybit's own rate endpoint
/// (`/v5/account/fee-rate`) needs a key. Fees are charged in the asset
/// received ("The trading fee unit charged is based on the purchased
/// cryptocurrency", "Bybit Spot Fees Explained").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishedFee {
    pub maker: Decimal,
    pub taker: Decimal,
    /// Which of Bybit's tables it comes from (for the note shown).
    pub table: &'static str,
}

/// Quote currencies Bybit's fiat-crypto table applies to: the fiat quotes
/// its spot list carried on 2026-12-24 (EUR, USD, PLN, AED), plus BRL, TRY,
/// GBP and JPY in case a pair in them is listed. A stablecoin quote (USDT,
/// USDC, USD1, ...) is crypto.
const FIAT_QUOTES: [&str; 8] = ["EUR", "USD", "PLN", "AED", "BRL", "TRY", "GBP", "JPY"];

/// The VIP 0 fee of a pair from its `symbolType` and quote: Adventure Zone
/// and xStocks 0.2% / 0.2%; fiat-crypto (a fiat quote: EUR, USD, PLN,
/// AED, BRL, TRY, GBP, JPY) 0.15% maker / 0.2% taker (the under-100,000 USD
/// volume row); every other (crypto-crypto) pair 0.1% / 0.1%.
pub fn published_fee(symbol_type: &str, quote: &str) -> PublishedFee {
    let pct = |n: i64, scale: u32| Decimal::new(n, scale);
    match symbol_type {
        "adventure" | "xstocks" => PublishedFee {
            maker: pct(2, 3),
            taker: pct(2, 3),
            table: "Adventure Zone & xStocks",
        },
        _ if FIAT_QUOTES.contains(&quote) => PublishedFee {
            maker: pct(15, 4),
            taker: pct(2, 3),
            table: "fiat-crypto",
        },
        _ => PublishedFee {
            maker: pct(1, 3),
            taker: pct(1, 3),
            table: "crypto-crypto",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn fee_follows_bybits_three_vip0_tables() {
        let btc = published_fee("", "USDT");
        assert_eq!((btc.maker, btc.taker), (dec!(0.001), dec!(0.001)));
        assert_eq!(btc.table, "crypto-crypto");
        let usdc = published_fee("", "USDC");
        assert_eq!(usdc.taker, dec!(0.001));
        let eur = published_fee("", "EUR");
        assert_eq!((eur.maker, eur.taker), (dec!(0.0015), dec!(0.002)));
        let stock = published_fee("xstocks", "USDT");
        assert_eq!((stock.maker, stock.taker), (dec!(0.002), dec!(0.002)));
        assert_eq!(published_fee("adventure", "USDT").taker, dec!(0.002));
    }
}
