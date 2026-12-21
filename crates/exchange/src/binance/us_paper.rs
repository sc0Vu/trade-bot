//! Paper trading on Binance.US: its live klines, the local [`PaperBroker`].
//!
//! Binance.US has no testnet, so a fake-money run can't send orders
//! anywhere. As on MAX, the engine sees Binance.US's real closed bars
//! (through the same [`ReconnectingFeed`] as a Binance run, with its pair
//! status followed) and trades against the paper broker with the
//! backtest's [`NextOpenFillModel`]. Paper and backtest are the same model
//! on different data (invariant 3). No key is read; nothing reaches
//! Binance.US but public data requests. Every run starts from
//! `initial_cash` and flat (books in memory).

use super::feed::{ReconnectingFeed, RestKlines, WsConnector};
use super::public::PublicClient;
use super::status::{BinanceStatus, StatusWatch};
use crate::paper::{BpsSlippage, NextOpenFillModel, PaperBroker, RateFee};
use crate::rate_limit::RateLimiter;
use crate::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{AssetClass, Instrument, InstrumentId, Interval, Notional};
use std::sync::Arc;
use std::time::Duration;

/// How often the pair status (HALT, BREAK) is polled, as on Binance.
const STATUS_POLL: Duration = Duration::from_secs(60);

/// How a Binance.US paper run trades.
#[derive(Clone, Debug)]
pub struct UsPaperConfig {
    /// Kline interval the feed subscribes to (1m or longer: no 1s).
    pub interval: Interval,
    /// Closed bars per coin fetched on start (the engine's `history_len`).
    pub warmup: usize,
    /// How long the feed keeps reconnecting before the run stops.
    pub max_outage: Duration,
    /// Longest one REST request may take.
    pub http_timeout: Duration,
    /// Paper fees (maker and taker rates, in the received asset).
    pub fees: RateFee,
    /// Paper taker slippage.
    pub slippage: BpsSlippage,
    /// Starting balance in the first instrument's quote asset.
    pub initial_cash: Notional,
}

/// See the module docs.
pub struct UsPaperProvider {
    config: UsPaperConfig,
    universe: Vec<InstrumentId>,
    /// One budget for every request to Binance.US's host (per IP).
    limiter: Arc<RateLimiter>,
}

impl UsPaperProvider {
    /// `universe` is the whitelist, all `binance-us:` instruments.
    pub fn new(config: UsPaperConfig, universe: Vec<InstrumentId>) -> Self {
        Self {
            config,
            universe,
            limiter: Arc::new(RateLimiter::new(super::limits::default_limits())),
        }
    }

    fn client(&self) -> PublicClient {
        let mut c = PublicClient::with_timeout(super::US_REST_URL, self.config.http_timeout)
            .with_limiter(self.limiter.clone());
        c.set_venue(super::US_VENUE);
        c
    }
}

#[async_trait]
impl Provider for UsPaperProvider {
    fn id(&self) -> &str {
        "binance-us-paper"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::Spot]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let feed: Box<dyn MarketData> = Box::new(ReconnectingFeed::new(
            Box::new(WsConnector {
                url: super::US_WS_URL.to_owned(),
                ids: self.universe.clone(),
                interval: self.config.interval,
            }),
            Box::new(RestKlines {
                client: self.client(),
                interval: self.config.interval,
            }),
            self.universe.clone(),
            self.config.warmup,
            self.config.max_outage,
        ));
        Ok(Box::new(StatusWatch::new(
            feed,
            Box::new(BinanceStatus(self.client())),
            self.universe.clone(),
            STATUS_POLL,
        )))
    }

    /// A fresh [`PaperBroker`] over the universe's Binance.US filters,
    /// trading from `initial_cash` in the first instrument's quote.
    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        let instruments = self
            .resolve(&InstrumentQuery::Ids(self.universe.clone()))
            .await?;
        let quote = instruments
            .first()
            .map(|i| i.quote.clone())
            .ok_or_else(|| ExchangeError::Decode("empty universe".into()))?;
        Ok(Box::new(
            PaperBroker::new(
                instruments,
                Box::new(NextOpenFillModel),
                Box::new(self.config.slippage),
                Box::new(self.config.fees),
            )
            .with_cash(quote, self.config.initial_cash),
        ))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let client = self.client();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if id.venue().as_str() != super::US_VENUE {
                return Err(ExchangeError::UnknownInstrument(id.clone()));
            }
            out.push(client.instrument(id.symbol()).await?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::FeeAsset;
    use rust_decimal_macros::dec;

    fn provider(universe: &[&str]) -> UsPaperProvider {
        UsPaperProvider::new(
            UsPaperConfig {
                interval: Interval::M1,
                warmup: 5,
                max_outage: Duration::from_secs(60),
                http_timeout: Duration::from_secs(10),
                fees: RateFee::new(dec!(0), dec!(0.0002), FeeAsset::Received).unwrap(),
                slippage: BpsSlippage::new(dec!(10)).unwrap(),
                initial_cash: Notional::new(dec!(1000)),
            },
            universe.iter().map(|s| s.parse().unwrap()).collect(),
        )
    }

    /// A binance.com id is another exchange's coin, never quietly traded
    /// on Binance.US's prices.
    #[tokio::test]
    async fn refuses_instruments_of_another_venue() {
        let p = provider(&["binance:BTCUSDT"]);
        assert_eq!(p.id(), "binance-us-paper");
        let r = p
            .resolve(&InstrumentQuery::Ids(vec![
                "binance:BTCUSDT".parse().unwrap(),
            ]))
            .await;
        assert!(matches!(r, Err(ExchangeError::UnknownInstrument(_))));
    }

    /// Against Binance.US itself (run with `--ignored`): the broker starts
    /// flat with the configured cash, on Binance.US's own filters, and the
    /// feed delivers warm-up bars of the right venue.
    #[tokio::test]
    #[ignore = "network: live Binance.US"]
    async fn starts_flat_on_binance_us_filters_and_bars() {
        let p = provider(&["binance-us:BTCUSD"]);
        let id: InstrumentId = "binance-us:BTCUSD".parse().unwrap();
        let b = p.broker().await.unwrap();
        assert!(b.position(&id).is_flat());
        let i = &p
            .resolve(&InstrumentQuery::Ids(vec![id.clone()]))
            .await
            .unwrap()[0];
        assert_eq!(i.quote.as_str(), "USD");
        let mut feed = p.market_data().await.unwrap();
        match feed.next().await.unwrap() {
            Some(bot_core::MarketEvent::Backfill(c)) => assert_eq!(c.instrument, id),
            other => panic!("expected a warm-up bar, got {other:?}"),
        }
    }
}
