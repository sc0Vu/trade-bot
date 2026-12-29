//! Spot and perpetuals in one backtest, each in its own paper broker and
//! wallet, as Binance keeps the spot and USDⓈ-M wallets apart. Money moves
//! between them only when the strategy asks (`Signal::Transfer`), at once,
//! as Binance's universal transfer does.

use async_trait::async_trait;
use bot_core::{Fill, InstrumentId, MarketEvent, Order, OrderId, Position};
use exchange::paper::{PaperBroker, PerpPaperBroker};
use exchange::{Broker, ExchangeError};
use std::collections::HashSet;

/// Routes each order by instrument: perpetuals to `perp`, the rest to
/// `spot`. Both settle every event (each ignores instruments it doesn't
/// hold); fills come back spot first, then perp, each in its own order.
pub(crate) struct SplitBroker {
    pub spot: PaperBroker,
    pub perp: PerpPaperBroker,
    /// The instruments `perp` trades.
    pub perps: HashSet<InstrumentId>,
    /// The venue of the spot instruments (`binance`) and of the perps
    /// (`binance-usdm`): the two wallets a transfer names.
    pub spot_venue: Option<bot_core::VenueId>,
    pub perp_venue: Option<bot_core::VenueId>,
}

impl SplitBroker {
    fn perp_order(&self, id: &OrderId) -> bool {
        self.perp
            .open_orders()
            .iter()
            .chain(&self.perp.cancelling_orders())
            .any(|o| o.id == *id)
    }
}

#[async_trait]
impl Broker for SplitBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        if self.perps.contains(&order.instrument) {
            self.perp.submit(order).await
        } else {
            self.spot.submit(order).await
        }
    }

    fn forgiven(&self) -> Vec<exchange::Forgiven> {
        self.perp.forgiven()
    }

    /// Both wallets held; only the spot side spendable (where a buy of
    /// another stablecoin goes).
    fn quote_cash(&self, asset: &bot_core::Asset) -> Option<exchange::QuoteCash> {
        let spot = self.spot.quote_cash(asset);
        let perp = self.perp.quote_cash(asset);
        match (spot, perp) {
            (None, None) => None,
            (s, p) => Some(exchange::QuoteCash {
                held: s.map_or(bot_core::Notional::ZERO, |c| c.held)
                    + p.map_or(bot_core::Notional::ZERO, |c| c.held),
                spendable: s.map_or(bot_core::Notional::ZERO, |c| c.spendable),
            }),
        }
    }

    async fn adjust_margin(
        &mut self,
        instrument: &InstrumentId,
        delta: bot_core::Notional,
    ) -> Result<(), ExchangeError> {
        if self.perps.contains(instrument) {
            self.perp.adjust_margin(instrument, delta).await
        } else {
            self.spot.adjust_margin(instrument, delta).await
        }
    }

    /// Spot → futures or back, refused unless `from` and `to` are the two
    /// wallets' venues; the withdrawal is checked first (nothing moves on
    /// a refusal).
    async fn transfer(
        &mut self,
        from: &bot_core::VenueId,
        to: &bot_core::VenueId,
        amount: bot_core::Notional,
    ) -> Result<(), ExchangeError> {
        let (spot, perp) = (self.spot_venue.as_ref(), self.perp_venue.as_ref());
        if spot == Some(from) && perp == Some(to) {
            self.spot.withdraw(amount)?;
            self.perp.deposit(amount)
        } else if perp == Some(from) && spot == Some(to) {
            self.perp.withdraw(amount)?;
            self.spot.deposit(amount)
        } else {
            Err(ExchangeError::Rejected(
                "a transfer goes between this run's spot and futures wallets",
            ))
        }
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        if self.perp_order(&id) {
            self.perp.cancel(id).await
        } else {
            self.spot.cancel(id).await
        }
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        let mut fills = self.spot.settle(event).await?;
        fills.extend(self.perp.settle(event).await?);
        Ok(fills)
    }

    fn position(&self, instrument: &InstrumentId) -> Position {
        if self.perps.contains(instrument) {
            self.perp.position(instrument)
        } else {
            self.spot.position(instrument)
        }
    }

    fn open_orders(&self) -> Vec<Order> {
        let mut all = self.spot.open_orders();
        all.extend(self.perp.open_orders());
        all
    }

    fn cancelling_orders(&self) -> Vec<Order> {
        let mut all = self.spot.cancelling_orders();
        all.extend(self.perp.cancelling_orders());
        all
    }
}
