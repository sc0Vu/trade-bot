//! Paper trading on Alpaca's bars: the polled IEX feed
//! ([`AlpacaFeed`]), the local [`PaperBroker`].
//!
//! No order reaches Alpaca. The engine sees Alpaca's closed bars and trades
//! against the paper broker with the backtest's [`NextOpenFillModel`]:
//! paper and backtest are the same model on the same data (invariant 3).
//! Known splits and dividends (`config/splits/alpaca.toml`,
//! `config/dividends/alpaca.toml`) are delivered in time order
//! ([`SplitWatch`], [`DividendWatch`]), so the broker's position and cash
//! follow them as a backtest's do. Every run starts from `initial_cash`
//! and flat (books in memory). Market hours aren't reported (no
//! `MarketSession`): the paper broker fills an order at the next bar's
//! open, extended-hours bars included, as a backtest does. A key is still
//! needed: Alpaca serves its bars and assets only to one. Never run
//! against Alpaca (no key at hand).

use super::feed::AlpacaFeed;
use super::{Account, AlpacaClient, AlpacaKeys};
use crate::dividend_watch::DividendWatch;
use crate::paper::{BpsSlippage, NextOpenFillModel, PaperBroker, RateFee};
use crate::split_watch::SplitWatch;
use crate::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{
    AssetClass, Dividend, DividendTerms, Instrument, InstrumentId, Interval, Notional, Split,
};
use std::sync::Arc;
use std::time::Duration;

/// How an Alpaca paper run trades.
#[derive(Clone, Debug)]
pub struct AlpacaPaperConfig {
    /// Bar interval (1m or longer).
    pub interval: Interval,
    /// Closed bars per symbol fetched on start (the engine's `history_len`).
    pub warmup: usize,
    /// How long polls may keep failing before the run stops.
    pub max_outage: Duration,
    /// Longest one REST request may take.
    pub http_timeout: Duration,
    /// The account the key belongs to (its trading host serves assets).
    pub account: Account,
    /// Paper fees, in USD (Alpaca charges no commission: normally zero).
    pub fees: RateFee,
    /// Paper taker slippage (US-session rates allowed).
    pub slippage: BpsSlippage,
    /// Starting balance in USD.
    pub initial_cash: Notional,
    /// Known splits (any instruments; the universe's are delivered).
    pub splits: Vec<Split>,
    /// Known cash dividends (any instruments; the universe's are booked).
    pub dividends: Vec<Dividend>,
    /// What a long receives and a short pays of a dividend.
    pub dividend_terms: DividendTerms,
}

/// See the module docs.
pub struct AlpacaPaperProvider {
    config: AlpacaPaperConfig,
    universe: Vec<InstrumentId>,
    /// One client for feed and broker: one request budget (Alpaca limits
    /// per key) and one asset cache.
    client: Arc<AlpacaClient>,
}

impl AlpacaPaperProvider {
    /// `universe` is the whitelist, all `alpaca:` instruments; `keys` the
    /// account's (data only: nothing is ordered).
    pub fn new(config: AlpacaPaperConfig, universe: Vec<InstrumentId>, keys: AlpacaKeys) -> Self {
        let client =
            AlpacaClient::with_timeout(super::DATA_URL, config.account, keys, config.http_timeout);
        Self::with_client(config, universe, client)
    }

    /// [`new`](Self::new) over a given client (tests: a local server).
    pub fn with_client(
        config: AlpacaPaperConfig,
        universe: Vec<InstrumentId>,
        client: AlpacaClient,
    ) -> Self {
        Self {
            config,
            universe,
            client: Arc::new(client),
        }
    }
}

#[async_trait]
impl Provider for AlpacaPaperProvider {
    fn id(&self) -> &str {
        "alpaca-paper"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::UsEquity]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        super::client::timeframe(self.config.interval)?;
        let feed = AlpacaFeed::new(
            Box::new(self.client.clone()),
            self.universe.clone(),
            self.config.interval,
            self.config.warmup,
            self.config.max_outage,
        );
        let splits = SplitWatch::new(Box::new(feed), &self.config.splits, &self.universe);
        Ok(Box::new(DividendWatch::new(
            Box::new(splits),
            &self.config.dividends,
            &self.universe,
            None,
            Duration::from_secs(3600),
        )))
    }

    /// A fresh [`PaperBroker`] over the universe's Alpaca filters, trading
    /// from `initial_cash` USD, dividends on the configured terms.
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
            .with_cash(quote, self.config.initial_cash)
            .with_dividend_terms(self.config.dividend_terms),
        ))
    }

    /// Each id's Alpaca filters; another venue's id, or a symbol Alpaca
    /// doesn't list, is [`ExchangeError::UnknownInstrument`]. An inactive
    /// or untradable asset is refused: paper would fill what Alpaca
    /// wouldn't take.
    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if id.venue().as_str() != super::VENUE {
                return Err(ExchangeError::UnknownInstrument(id.clone()));
            }
            let a = self.client.asset(id.symbol()).await?;
            if !a.is_tradable() {
                return Err(ExchangeError::Decode(format!(
                    "{id}: Alpaca asset is {} and{} tradable",
                    a.status,
                    if a.tradable { "" } else { " not" }
                )));
            }
            out.push(a.instrument);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::FeeAsset;
    use bot_core::MarketEvent;
    use rust_decimal_macros::dec;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> AlpacaPaperConfig {
        AlpacaPaperConfig {
            interval: Interval::M1,
            warmup: 2,
            max_outage: Duration::from_secs(60),
            http_timeout: Duration::from_secs(10),
            account: Account::Paper,
            fees: RateFee::new(dec!(0), dec!(0), FeeAsset::Quote).unwrap(),
            slippage: BpsSlippage::new(dec!(1)).unwrap(),
            initial_cash: Notional::new(dec!(1000)),
            splits: Vec::new(),
            dividends: Vec::new(),
            dividend_terms: DividendTerms::GROSS,
        }
    }

    /// A local server playing Alpaca: AAPL tradable, OTC untradable, and
    /// two closed minute bars of AAPL newest first.
    async fn serve() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = req.lines().next().unwrap_or_default().to_owned();
                let body = if line.contains("/v2/assets/AAPL") {
                    r#"{"class":"us_equity","exchange":"NASDAQ","fractionable":true,"status":"active","symbol":"AAPL","tradable":true}"#.to_owned()
                } else if line.contains("/v2/assets/OTC") {
                    r#"{"class":"us_equity","exchange":"OTC","fractionable":false,"status":"active","symbol":"OTC","tradable":false}"#.to_owned()
                } else {
                    r#"{"bars":{"AAPL":[{"t":"2024-01-02T14:31:00Z","o":185.5,"h":185.6,"l":185.4,"c":185.55,"v":300},{"t":"2024-01-02T14:30:00Z","o":185.1,"h":185.5,"l":185.0,"c":185.5,"v":500}]},"next_page_token":null}"#.to_owned()
                };
                let out = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(out.as_bytes()).await.unwrap();
            }
        });
        format!("http://{addr}")
    }

    fn provider(url: &str, universe: &[&str]) -> AlpacaPaperProvider {
        let keys = AlpacaKeys::new("PKTEST", "secret").unwrap();
        AlpacaPaperProvider::with_client(
            config(),
            universe.iter().map(|s| s.parse().unwrap()).collect(),
            AlpacaClient::with_hosts(url, url, keys),
        )
    }

    /// The broker starts flat on Alpaca's filters; the feed's first events
    /// are the warm-up bars, oldest first, as history.
    #[tokio::test]
    async fn starts_flat_on_alpaca_filters_and_warms_up() {
        let url = serve().await;
        let p = provider(&url, &["alpaca:AAPL"]);
        assert_eq!(p.id(), "alpaca-paper");
        assert_eq!(p.asset_classes(), &[AssetClass::UsEquity]);
        let id: InstrumentId = "alpaca:AAPL".parse().unwrap();
        let b = p.broker().await.unwrap();
        assert!(b.position(&id).is_flat());
        let mut feed = p.market_data().await.unwrap();
        let mut closes = Vec::new();
        for _ in 0..2 {
            match feed.next().await.unwrap() {
                Some(MarketEvent::Backfill(c)) => closes.push(c.close.get()),
                other => panic!("expected a warm-up bar, got {other:?}"),
            }
        }
        assert_eq!(closes, vec![dec!(185.5), dec!(185.55)]);
    }

    /// Another venue's id is refused before any request; an untradable
    /// asset at start.
    #[tokio::test]
    async fn refuses_other_venues_and_untradable_assets() {
        let url = serve().await;
        let r = provider(&url, &[])
            .resolve(&InstrumentQuery::Ids(vec!["etoro:AAPL".parse().unwrap()]))
            .await;
        assert!(matches!(r, Err(ExchangeError::UnknownInstrument(_))));
        let e = provider(&url, &["alpaca:OTC"])
            .broker()
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("not tradable"), "{e}");
    }
}
