//! Paper trading on Hyperliquid perpetuals: its live candles and funding,
//! the local [`PerpPaperBroker`].
//!
//! Nothing is sent to Hyperliquid but public info requests, and no wallet
//! or key is used. An order decided on a bar fills at the next bar's open
//! with the stated fee and slippage (the backtest's [`NextOpenFillModel`]);
//! margin and liquidation are the paper broker's, over brackets built from
//! Hyperliquid's margin tables and clearance 0 (Hyperliquid charges none).
//! Paper and backtest are the same model on different data (invariant 3).
//! The broker lives in memory: every run starts flat from `initial_cash`.
//!
//! Feed: [`HyperliquidFeed`] (REST polls), inside
//! [`StatusWatch`] (a coin delisted mid-run halts), inside
//! [`FundingWatch`] (settlements every 5 min, delivered before the next
//! event). Hyperliquid's funding records carry no price; funding is paid
//! on the oracle price, so each new settlement is valued at the oracle
//! price read when it is first seen (at most a poll after the hour), an
//! approximation (a backtest takes the trade bar's open instead). No mark
//! price is published as bars: liquidation is checked on the trade bar.

use super::HyperliquidClient;
use super::feed::HyperliquidFeed;
use super::public::find;
use super::status::{HyperliquidStatus, STATUS_POLL};
use crate::binance::status::StatusWatch;
use crate::binance::usdm::FundingRate;
use crate::binance::usdm_paper::{FUNDING_POLL, FundingSource, FundingWatch};
use crate::paper::{BpsSlippage, FeeTable, NextOpenFillModel, PerpPaperBroker, PerpTerms};
use crate::rate_limit::RateLimiter;
use crate::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{
    AssetClass, Decimal, Instrument, InstrumentId, Interval, Notional, Symbol, Timestamp,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// How a Hyperliquid paper run trades.
#[derive(Clone, Debug)]
pub struct HyperliquidPaperConfig {
    /// Candle interval (Hyperliquid serves no 1s bars).
    pub interval: Interval,
    /// Closed bars per coin fetched on start (the engine's `history_len`).
    pub warmup: usize,
    /// How long the feed keeps retrying before the run stops.
    pub max_outage: Duration,
    /// Longest one REST request may take.
    pub http_timeout: Duration,
    /// Paper fees per instrument (maker and taker), in USDC.
    pub fees: FeeTable,
    pub slippage: BpsSlippage,
    /// The paper wallet, in USDC.
    pub initial_cash: Notional,
    /// Leverage, margin mode and brackets per instrument
    /// ([`PerpCoin::brackets`](super::PerpCoin::brackets)).
    pub terms: HashMap<InstrumentId, PerpTerms>,
    /// Clearance fee rate on liquidation: 0 on Hyperliquid ("no clearance
    /// fee on liquidations").
    pub clearance: Decimal,
}

/// See the module docs.
pub struct HyperliquidPaperProvider {
    config: HyperliquidPaperConfig,
    universe: Vec<InstrumentId>,
    /// One client for feed, status, funding and broker: one request budget
    /// (Hyperliquid limits per IP) and one perpetuals list.
    client: Arc<HyperliquidClient>,
}

impl HyperliquidPaperProvider {
    /// `universe` is the whitelist, all `hyperliquid:` instruments with
    /// terms in `config`; `client` is shared with whoever built the terms.
    pub fn new(
        config: HyperliquidPaperConfig,
        universe: Vec<InstrumentId>,
        client: Arc<HyperliquidClient>,
    ) -> Self {
        Self {
            config,
            universe,
            client,
        }
    }

    /// A client for `http_timeout` with the venue's limiter.
    pub fn client(http_timeout: Duration) -> HyperliquidClient {
        HyperliquidClient::with_timeout(super::REST_URL, http_timeout)
            .with_limiter(Arc::new(RateLimiter::new(super::default_limits())))
    }
}

/// [`FundingSource`] over Hyperliquid: new settlements, each valued at the
/// oracle price read once per poll that found any (module docs).
pub struct HyperliquidFunding(pub Arc<HyperliquidClient>);

#[async_trait]
impl FundingSource for HyperliquidFunding {
    async fn after(
        &self,
        symbol: &Symbol,
        after: Timestamp,
    ) -> Result<Vec<FundingRate>, ExchangeError> {
        let now = super::public::now_ms();
        let rates = self
            .0
            .funding_rates(
                symbol,
                Timestamp::from_millis(after.as_millis() + 1),
                Timestamp::from_millis(now + 1),
            )
            .await?;
        if rates.is_empty() {
            return Ok(rates);
        }
        let coins = self.0.read_coins().await?;
        let venue =
            bot_core::VenueId::new(super::VENUE).unwrap_or_else(|_| unreachable!("valid venue id"));
        let oracle = find(&coins, symbol, &venue)?.oracle;
        Ok(with_mark(rates, oracle))
    }
}

/// `rates` each valued at `oracle` (none: left without, and the watch
/// skips them with a warning).
fn with_mark(rates: Vec<FundingRate>, oracle: Option<bot_core::Price>) -> Vec<FundingRate> {
    rates
        .into_iter()
        .map(|r| FundingRate { mark: oracle, ..r })
        .collect()
}

#[async_trait]
impl Provider for HyperliquidPaperProvider {
    fn id(&self) -> &str {
        "hyperliquid-paper"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::Perpetual]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let feed = Box::new(HyperliquidFeed::new(
            Box::new(self.client.clone()),
            self.universe.clone(),
            self.config.interval,
            self.config.warmup,
            self.config.max_outage,
        ));
        let status = Box::new(StatusWatch::new(
            feed,
            Box::new(HyperliquidStatus(self.client.clone())),
            self.universe.clone(),
            STATUS_POLL,
        ));
        Ok(Box::new(FundingWatch::new(
            status,
            Box::new(HyperliquidFunding(self.client.clone())),
            self.universe.clone(),
            Timestamp::from_millis(super::public::now_ms()),
            FUNDING_POLL,
        )))
    }

    /// A fresh [`PerpPaperBroker`] over today's filters and the configured
    /// terms, from `initial_cash`.
    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        let instruments = self
            .resolve(&InstrumentQuery::Ids(self.universe.clone()))
            .await?;
        Ok(Box::new(PerpPaperBroker::new(
            instruments,
            self.config.terms.clone(),
            Box::new(NextOpenFillModel),
            Box::new(self.config.slippage),
            Box::new(self.config.fees.clone()),
            self.config.initial_cash,
            self.config.clearance,
        )?))
    }

    /// Each id's perpetual; another venue's id or an unknown coin is
    /// [`ExchangeError::UnknownInstrument`], a delisted coin refused (paper
    /// would fill what Hyperliquid wouldn't take).
    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if id.venue().as_str() != super::VENUE {
                return Err(ExchangeError::UnknownInstrument(id.clone()));
            }
            let c = self.client.coin(id.symbol()).await?;
            if c.delisted {
                return Err(ExchangeError::Decode(format!(
                    "{id}: Hyperliquid has delisted {}",
                    c.coin
                )));
            }
            out.push(c.instrument.clone());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::Price;
    use rust_decimal_macros::dec;

    /// Every new settlement takes the oracle price read with it; none read
    /// → left without a mark.
    #[test]
    fn settlements_take_the_oracle_price() {
        let r = |ts| FundingRate {
            ts: Timestamp::from_millis(ts),
            rate: dec!(0.0000125),
            mark: None,
        };
        let px = Price::new(dec!(49422));
        let got = with_mark(vec![r(1), r(2)], Some(px));
        assert!(got.iter().all(|f| f.mark == Some(px)));
        assert_eq!(got[1].ts, Timestamp::from_millis(2));
        assert!(with_mark(vec![r(1)], None)[0].mark.is_none());
    }
}
