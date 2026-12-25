//! Hyperliquid coin status as `MarketEvent::TradingStatus`, through the
//! shared [`crate::binance::status::StatusWatch`].
//!
//! The perpetuals list marks a coin Hyperliquid stopped trading
//! `isDelisted` (58 of 235 on 2026-12-25) and keeps it listed; a coin that
//! left the list entirely counts as not trading too. Each poll reads the
//! whole list once (`metaAndAssetCtxs`, weight 20), whatever the number of
//! coins.

use super::HyperliquidClient;
use super::public::{PerpCoin, find};
use crate::ExchangeError;
use crate::binance::status::StatusSource;
use async_trait::async_trait;
use bot_core::{Symbol, VenueId};
use std::collections::HashMap;
use std::sync::Arc;

/// How often a run asks for its coins' status: each minute (a delisting
/// comes without notice here).
pub const STATUS_POLL: std::time::Duration = std::time::Duration::from_secs(60);

/// [`StatusSource`] over Hyperliquid's perpetuals list.
pub struct HyperliquidStatus(pub Arc<HyperliquidClient>);

#[async_trait]
impl StatusSource for HyperliquidStatus {
    async fn statuses(
        &mut self,
        symbols: &[Symbol],
    ) -> Result<HashMap<Symbol, bool>, ExchangeError> {
        let coins = self.0.read_coins().await?;
        Ok(trading(&coins, symbols))
    }
}

/// Per symbol: listed and not delisted.
pub(crate) fn trading(coins: &[PerpCoin], symbols: &[Symbol]) -> HashMap<Symbol, bool> {
    let venue = VenueId::new(super::VENUE).unwrap_or_else(|_| unreachable!("valid venue id"));
    symbols
        .iter()
        .map(|s| {
            let ok = find(coins, s, &venue).is_ok_and(|c| !c.delisted);
            (s.clone(), ok)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyperliquid::public::parse_meta;

    /// BTC trades; HPOS is listed `isDelisted`; NOPE isn't listed.
    #[test]
    fn delisted_or_missing_coins_halt() {
        let meta = r#"[{"universe":[
            {"szDecimals":5,"name":"BTC","maxLeverage":40,"marginTableId":40},
            {"szDecimals":0,"name":"HPOS","maxLeverage":3,"marginTableId":3,"onlyIsolated":true,"isDelisted":true}],
            "marginTables":[]},[{"markPx":"49405.0","oraclePx":"49422.0"},{}]]"#;
        let coins = parse_meta(meta, &VenueId::new("hyperliquid").unwrap()).unwrap();
        let syms: Vec<Symbol> = ["BTC", "HPOS", "NOPE"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let t = trading(&coins, &syms);
        assert!(t[&syms[0]]);
        assert!(!t[&syms[1]]);
        assert!(!t[&syms[2]]);
    }
}
