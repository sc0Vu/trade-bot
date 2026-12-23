//! Paper trading eToro stock CFDs on live eToro prices: the backtest's CFD
//! model (`backtest --venue etoro --cfd`) on the run's bars, with no order
//! sent to eToro.
//!
//! The feed is an eToro run's (`market_feed`: bars plus the market's open
//! and close). The broker is a [`PerpPaperBroker`] with each instrument
//! re-classed [`AssetClass::Cfd`] (so a strategy may short) and
//! [`PerpTerms::cfd`] at 1x: isolated margin per position, closed out where
//! its loss reaches half its margin (eToro's rule), the wallet never below
//! zero. Fills follow eToro's model ([`TouchFillModel`]: a resting limit is
//! market-if-touched), as the backtest's do. Like the backtest: 1x only
//! (leveraged CFDs pay overnight fees, not modelled), and dividends the
//! feed delivers are booked on the position and the wallet, each side's
//! share per [`CfdPaper::dividend_terms`] (`[etoro] dividend_tax` withheld
//! from longs; shorts pay gross). Books in memory (every run starts flat).

use super::EtoroClient;
use super::feed::{EtoroConfig, market_feed, resolve_universe};
use crate::paper::{BpsSlippage, PerpPaperBroker, PerpTerms, RateFee, TouchFillModel};
use crate::{Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{AssetClass, Instrument, InstrumentId, InstrumentSpec, Notional};
use std::collections::HashMap;

/// The paper broker's costs and starting cash (`[paper]`).
#[derive(Clone, Debug)]
pub struct CfdPaper {
    pub fees: RateFee,
    pub slippage: BpsSlippage,
    pub initial_cash: Notional,
    /// Share of a dividend a long receives / a short pays (the feed's
    /// [`crate::dividend_watch::DividendWatch`] delivers them).
    pub dividend_terms: bot_core::DividendTerms,
}

/// eToro prices, local CFD fills ([module docs](self)).
pub struct EtoroCfdPaperProvider {
    client: EtoroClient,
    config: EtoroConfig,
    paper: CfdPaper,
    universe: Vec<InstrumentId>,
    resolved: tokio::sync::OnceCell<Vec<Instrument>>,
}

/// `i` as a CFD: same filters, margined, shortable.
pub fn as_cfd(i: &Instrument) -> Result<Instrument, ExchangeError> {
    Instrument::new(InstrumentSpec {
        class: AssetClass::Cfd,
        ..(**i).clone()
    })
    .map_err(|_| ExchangeError::Rejected("bad CFD instrument"))
}

impl EtoroCfdPaperProvider {
    pub fn new(
        client: EtoroClient,
        config: EtoroConfig,
        paper: CfdPaper,
        universe: Vec<InstrumentId>,
    ) -> Self {
        Self {
            client,
            config,
            paper,
            universe,
            resolved: tokio::sync::OnceCell::new(),
        }
    }

    async fn resolved(&self) -> Result<Vec<Instrument>, ExchangeError> {
        self.resolved
            .get_or_try_init(|| async {
                // Nothing is traded on the account: no W-8BEN question.
                resolve_universe(&self.client, &self.universe, true)
                    .await?
                    .iter()
                    .map(|(i, _)| as_cfd(i))
                    .collect()
            })
            .await
            .cloned()
    }
}

/// The local broker for `instruments` (already CFDs): 1x CFD terms each.
pub fn cfd_broker(
    instruments: Vec<Instrument>,
    paper: &CfdPaper,
) -> Result<PerpPaperBroker, ExchangeError> {
    let mut terms = HashMap::new();
    for i in &instruments {
        terms.insert(i.id.clone(), PerpTerms::cfd(1)?);
    }
    PerpPaperBroker::new(
        instruments,
        terms,
        Box::new(TouchFillModel),
        Box::new(paper.slippage),
        Box::new(paper.fees),
        paper.initial_cash,
        bot_core::Decimal::ZERO,
    )
    .map(|b| b.with_dividend_terms(paper.dividend_terms))
}

#[async_trait]
impl Provider for EtoroCfdPaperProvider {
    fn id(&self) -> &str {
        "etoro-cfd-paper"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::Cfd]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        market_feed(&self.client, &self.universe, &self.config).await
    }

    /// A fresh broker from `initial_cash`: every run starts flat.
    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        Ok(Box::new(cfd_broker(self.resolved().await?, &self.paper)?))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let known = self.resolved().await?;
        ids.iter()
            .map(|id| {
                known
                    .iter()
                    .find(|i| i.id == *id)
                    .cloned()
                    .ok_or_else(|| ExchangeError::UnknownInstrument(id.clone()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::FeeAsset;
    use bot_core::{
        Asset, Candle, CandleSpec, Interval, MarketEvent, OrderKind, Price, Qty, Side, Size,
        Timestamp,
    };
    use rust_decimal_macros::dec;

    fn stock() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "etoro:KO".parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new("KO").unwrap(),
            quote: Asset::new("USD").unwrap(),
            tick_size: Price::new(dec!(0.00000001)),
            lot_size: Qty::new(dec!(0.000001)),
            min_qty: Qty::new(dec!(0.000001)),
            min_notional: Notional::new(dec!(10)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap()
    }

    fn bar(i: i64, o: &str, h: &str, l: &str, c: &str) -> MarketEvent {
        let p = |s: &str| Price::new(s.parse().unwrap());
        MarketEvent::Candle(
            Candle::new(CandleSpec {
                instrument: "etoro:KO".parse().unwrap(),
                interval: Interval::D1,
                open_time: Timestamp::from_millis(i * 86_400_000),
                close_time: Timestamp::from_millis((i + 1) * 86_400_000 - 1),
                open: p(o),
                high: p(h),
                low: p(l),
                close: p(c),
                volume: Qty::new(dec!(1)),
                quote_volume: Notional::new(dec!(100)),
            })
            .unwrap(),
        )
    }

    /// A short opened at 100 on 1x CFD terms (margin = its notional),
    /// eToro's 0.15% fee each side, no slippage: closed out where the loss
    /// reaches half the margin, at 150 = 100·(1 + 0.5/1), the bar's high
    /// going through it. Realized = −1·(150 − 100) − fees 0.15 + 0.225.
    #[tokio::test]
    async fn a_short_is_closed_out_at_half_its_margin() {
        let ko = as_cfd(&stock()).unwrap();
        assert!(ko.allows_short());
        let paper = CfdPaper {
            fees: RateFee::new(dec!(0.0015), dec!(0.0015), FeeAsset::Quote).unwrap(),
            slippage: BpsSlippage::zero(),
            initial_cash: Notional::new(dec!(1000)),
            dividend_terms: bot_core::DividendTerms::GROSS,
        };
        let mut b = cfd_broker(vec![ko.clone()], &paper).unwrap();
        b.settle(&bar(0, "100", "100", "100", "100")).await.unwrap();
        let order = bot_core::Order::new(bot_core::OrderSpec {
            id: bot_core::OrderId::new("o-1").unwrap(),
            instrument: ko.id.clone(),
            side: Side::Sell,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Market,
            created_at: Timestamp::from_millis(86_400_000 - 1),
        })
        .unwrap();
        b.submit(order).await.unwrap();
        let fills = b.settle(&bar(1, "100", "101", "99", "100")).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(b.position(&ko.id).qty().get(), dec!(-1));
        let out = b.settle(&bar(2, "120", "160", "119", "155")).await.unwrap();
        assert_eq!(out.len(), 1, "closed out");
        assert_eq!(out[0].price.get(), dec!(150));
        let p = b.position(&ko.id);
        assert!(p.is_flat());
        assert_eq!(p.realized_pnl().get(), dec!(-50) - dec!(0.15) - dec!(0.225));
    }
}
