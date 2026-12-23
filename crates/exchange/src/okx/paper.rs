//! Paper trading on OKX: its live candles, the local [`PaperBroker`].
//!
//! No order reaches OKX (orders are [`super::provider`]'s). As on MAX and
//! Binance.US, the engine sees OKX's real closed bars, through the same
//! [`ReconnectingFeed`] (warm-up and gap backfill over REST), and trades
//! against the paper broker with the backtest's [`NextOpenFillModel`]:
//! paper and backtest are the same model on different data (invariant 3).
//! No key is read. Every run starts from `initial_cash` and flat (books
//! in memory). Pair state is followed during the run ([`super::status`]):
//! a pair OKX suspends is halted for the engine (risk and the paper broker
//! refuse its orders), as OKX would refuse them.

use super::OkxPublicClient;
use super::status::{OkxStatus, STATUS_POLL};
use super::ws::{OkxRestKlines, OkxWsConnector};
use crate::binance::feed::ReconnectingFeed;
use crate::binance::status::StatusWatch;
use crate::paper::{BpsSlippage, NextOpenFillModel, PaperBroker, RateFee};
use crate::rate_limit::RateLimiter;
use crate::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{AssetClass, Instrument, InstrumentId, Interval, Notional};
use std::sync::Arc;
use std::time::Duration;

/// How an OKX paper run trades.
#[derive(Clone, Debug)]
pub struct OkxPaperConfig {
    /// Candle interval the feed subscribes to (OKX serves 1s too).
    pub interval: Interval,
    /// Closed bars per coin fetched on start (the engine's `history_len`).
    pub warmup: usize,
    /// How long the feed keeps reconnecting before the run stops.
    pub max_outage: Duration,
    /// Longest one REST request may take.
    pub http_timeout: Duration,
    /// Paper fees (maker and taker rates, in the received asset, as OKX
    /// charges spot fees).
    pub fees: RateFee,
    /// Paper taker slippage.
    pub slippage: BpsSlippage,
    /// Starting balance in the first instrument's quote asset.
    pub initial_cash: Notional,
}

/// See the module docs.
pub struct OkxPaperProvider {
    config: OkxPaperConfig,
    universe: Vec<InstrumentId>,
    /// One client for feed, backfill and broker: one request budget (OKX
    /// limits per IP) and one instrument list.
    client: Arc<OkxPublicClient>,
}

impl OkxPaperProvider {
    /// `universe` is the whitelist, all `okx:` instruments.
    pub fn new(config: OkxPaperConfig, universe: Vec<InstrumentId>) -> Self {
        let client = OkxPublicClient::with_timeout(super::REST_URL, config.http_timeout)
            .with_limiter(Arc::new(RateLimiter::new(super::default_limits())));
        Self {
            config,
            universe,
            client: Arc::new(client),
        }
    }
}

#[async_trait]
impl Provider for OkxPaperProvider {
    fn id(&self) -> &str {
        "okx-paper"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::Spot]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let feed = Box::new(ReconnectingFeed::new(
            Box::new(OkxWsConnector {
                url: super::WS_URL.to_owned(),
                ids: self.universe.clone(),
                interval: self.config.interval,
                client: self.client.clone(),
            }),
            Box::new(OkxRestKlines {
                client: self.client.clone(),
                interval: self.config.interval,
            }),
            self.universe.clone(),
            self.config.warmup,
            self.config.max_outage,
        ));
        Ok(Box::new(StatusWatch::new(
            feed,
            Box::new(OkxStatus(self.client.clone())),
            self.universe.clone(),
            STATUS_POLL,
        )))
    }

    /// A fresh [`PaperBroker`] over the universe's OKX filters, trading
    /// from `initial_cash` in the first instrument's quote.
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

    /// Each id's OKX filters; another venue's id, or a pair OKX doesn't
    /// list, is [`ExchangeError::UnknownInstrument`]. A pair not `live`
    /// (suspended, not yet listed) is refused too: paper would fill what
    /// OKX wouldn't take.
    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if id.venue().as_str() != super::VENUE {
                return Err(ExchangeError::UnknownInstrument(id.clone()));
            }
            let m = self.client.market(id.symbol()).await?;
            if m.state != "live" {
                return Err(ExchangeError::Decode(format!(
                    "{id}: OKX pair {} is {}, not live",
                    m.inst_id, m.state
                )));
            }
            out.push(m.instrument.clone());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::FeeAsset;
    use rust_decimal_macros::dec;

    fn provider(universe: &[&str]) -> OkxPaperProvider {
        OkxPaperProvider::new(
            OkxPaperConfig {
                interval: Interval::M1,
                warmup: 5,
                max_outage: Duration::from_secs(60),
                http_timeout: Duration::from_secs(10),
                fees: RateFee::new(dec!(0.0008), dec!(0.001), FeeAsset::Received).unwrap(),
                slippage: BpsSlippage::new(dec!(5)).unwrap(),
                initial_cash: Notional::new(dec!(1000)),
            },
            universe.iter().map(|s| s.parse().unwrap()).collect(),
        )
    }

    /// A binance.com id is another exchange's coin, never quietly traded
    /// on OKX's prices (refused before any request).
    #[tokio::test]
    async fn refuses_instruments_of_another_venue() {
        let p = provider(&["binance:BTCUSDT"]);
        assert_eq!(p.id(), "okx-paper");
        assert_eq!(p.asset_classes(), &[AssetClass::Spot]);
        let r = p
            .resolve(&InstrumentQuery::Ids(vec![
                "binance:BTCUSDT".parse().unwrap(),
            ]))
            .await;
        assert!(matches!(r, Err(ExchangeError::UnknownInstrument(_))));
    }

    /// Against OKX itself (run with `--ignored`): the broker starts flat
    /// on OKX's filters, and the feed's first event is a warm-up bar of
    /// the right pair.
    #[tokio::test]
    #[ignore = "network: live OKX"]
    async fn starts_flat_on_okx_filters_and_bars() {
        let p = provider(&["okx:BTCUSDT"]);
        let id: InstrumentId = "okx:BTCUSDT".parse().unwrap();
        let b = p.broker().await.unwrap();
        assert!(b.position(&id).is_flat());
        let i = &p
            .resolve(&InstrumentQuery::Ids(vec![id.clone()]))
            .await
            .unwrap()[0];
        assert_eq!(i.quote.as_str(), "USDT");
        let mut feed = p.market_data().await.unwrap();
        match feed.next().await.unwrap() {
            Some(bot_core::MarketEvent::Backfill(c)) => assert_eq!(c.instrument, id),
            other => panic!("expected a warm-up bar, got {other:?}"),
        }
    }
}
