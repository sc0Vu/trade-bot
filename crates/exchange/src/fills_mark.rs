//! Fills the strategy never saw, handed over at the next start.
//!
//! A live run books fills its strategy is never given: the exit close-out
//! records what cancelled orders filled after the last event, a settle
//! that errors may have recorded some before failing, and a crash leaves
//! fills for the next reconcile. A restored strategy (ratio_hop's Buying
//! or Selling leg) must learn of them, or it re-buys what it bought and
//! waits forever for a sale that already happened.
//!
//! [`WithFillsMark`] wraps a provider; its broker reports the newest books
//! trade id whose fill reached the engine ([`Broker::fills_mark`]). The run
//! saves that mark with every strategy state, so the state and the mark
//! describe the same moment. The next start, given the saved mark, hands
//! the strategy every trade of its universe stored after it, in insert
//! order (the reconcile's own recoveries are among them), instead of the
//! reconcile's list. Without a mark (no saved state, or one saved before
//! the mark existed) the reconcile's list is handed over, as before.

use crate::{Books, Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{AssetClass, Fill, Instrument, InstrumentId, MarketEvent, Order, OrderId, Position};
use std::collections::HashSet;
use std::sync::Arc;
use storage::TradeId;

/// A provider whose broker hands the strategy every fill stored after
/// `saved` (see the module docs). The feed and reference data are the
/// inner provider's.
pub struct WithFillsMark<'a, P: ?Sized> {
    inner: &'a P,
    books: Arc<dyn Books>,
    saved: Option<i64>,
    universe: HashSet<InstrumentId>,
}

impl<'a, P: Provider + ?Sized> WithFillsMark<'a, P> {
    /// `books` = the run's books (the ones the inner broker records into),
    /// `saved` = the mark stored with the state being resumed (`None`
    /// when starting fresh), `universe` = the run's whitelist: books shared
    /// with another strategy's earlier runs hold fills this one never had.
    pub fn new(
        inner: &'a P,
        books: Arc<dyn Books>,
        saved: Option<i64>,
        universe: impl IntoIterator<Item = InstrumentId>,
    ) -> Self {
        Self {
            inner,
            books,
            saved,
            universe: universe.into_iter().collect(),
        }
    }
}

#[async_trait]
impl<P: Provider + ?Sized> Provider for WithFillsMark<'_, P> {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn asset_classes(&self) -> &[AssetClass] {
        self.inner.asset_classes()
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        self.inner.market_data().await
    }

    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        let inner = self.inner.broker().await?;
        Ok(Box::new(
            Marked::open(inner, self.books.clone(), self.saved, &self.universe).await?,
        ))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        self.inner.resolve(query).await
    }
}

/// The broker of [`WithFillsMark`]: the inner broker plus the mark.
struct Marked {
    inner: Box<dyn Broker>,
    books: Arc<dyn Books>,
    /// For the strategy, until the engine takes them.
    recovered: Vec<Fill>,
    taken: bool,
    mark: Option<i64>,
}

impl Marked {
    async fn open(
        mut inner: Box<dyn Broker>,
        books: Arc<dyn Books>,
        saved: Option<i64>,
        universe: &HashSet<InstrumentId>,
    ) -> Result<Self, ExchangeError> {
        // Taken now either way, so they're never handed over twice.
        let reconciled = inner.take_recovered_fills();
        let recovered = match saved {
            Some(m) => books
                .trades_after(Some(TradeId::from_saved(m)))
                .await?
                .into_iter()
                .map(|(_, f)| f)
                .filter(|f| universe.contains(&f.instrument))
                .collect(),
            None => reconciled,
        };
        // Until they're taken the mark stays where the strategy's view
        // stands: the saved one (none without it: the next start then
        // falls back to its reconcile, as without a mark).
        let mark = if recovered.is_empty() {
            last(&*books).await?
        } else {
            saved
        };
        Ok(Self {
            inner,
            books,
            recovered,
            taken: false,
            mark,
        })
    }
}

async fn last(books: &dyn Books) -> Result<Option<i64>, ExchangeError> {
    Ok(books.last_trade_id().await?.map(TradeId::get))
}

#[async_trait]
impl Broker for Marked {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        self.inner.submit(order).await
    }

    async fn adjust_margin(
        &mut self,
        instrument: &InstrumentId,
        delta: bot_core::Notional,
    ) -> Result<(), ExchangeError> {
        self.inner.adjust_margin(instrument, delta).await
    }

    async fn transfer(
        &mut self,
        from: &bot_core::VenueId,
        to: &bot_core::VenueId,
        amount: bot_core::Notional,
    ) -> Result<(), ExchangeError> {
        self.inner.transfer(from, to, amount).await
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        self.inner.cancel(id).await
    }

    /// The inner settle; then, once the recovered fills are out, every
    /// stored trade has reached the engine: what this settle recorded is
    /// in the fills it returns, the engine's next step.
    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        let fills = self.inner.settle(event).await?;
        if self.taken || self.recovered.is_empty() {
            self.mark = last(&*self.books).await?;
        }
        Ok(fills)
    }

    fn position(&self, instrument: &InstrumentId) -> Position {
        self.inner.position(instrument)
    }

    fn open_orders(&self) -> Vec<Order> {
        self.inner.open_orders()
    }

    fn cancelling_orders(&self) -> Vec<Order> {
        self.inner.cancelling_orders()
    }

    fn take_recovered_fills(&mut self) -> Vec<Fill> {
        self.taken = true;
        std::mem::take(&mut self.recovered)
    }

    fn client_order_id(&self, id: &OrderId) -> String {
        self.inner.client_order_id(id)
    }

    fn forgiven(&self) -> Vec<crate::Forgiven> {
        self.inner.forgiven()
    }

    fn quote_cash(&self, asset: &bot_core::Asset) -> Option<crate::QuoteCash> {
        self.inner.quote_cash(asset)
    }

    fn fills_mark(&self) -> Option<i64> {
        self.mark
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_db::TempDb;
    use bot_core::{
        Candle, CandleSpec, Fee, FillSpec, Liquidity, Notional, Price, Qty, Side, Timestamp,
    };
    use rust_decimal_macros::dec;
    use storage::TradeRepository;

    fn fill(sym: &str, order: &str) -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new(order).unwrap(),
            instrument: sym.parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            price: Price::new(dec!(100)),
            fee: Fee::Quote(Notional::ZERO),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1),
        })
        .unwrap()
    }

    /// Hands out `reconciled` once; each settle books `per_settle` (as a
    /// live broker records a fill before returning it).
    struct Inner {
        books: Arc<storage::SqlStore>,
        reconciled: Vec<Fill>,
        per_settle: Vec<Fill>,
    }

    #[async_trait]
    impl Broker for Inner {
        async fn submit(&mut self, _: Order) -> Result<OrderId, ExchangeError> {
            unreachable!()
        }
        async fn cancel(&mut self, _: OrderId) -> Result<(), ExchangeError> {
            unreachable!()
        }
        async fn settle(&mut self, _: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
            let fills = std::mem::take(&mut self.per_settle);
            for f in &fills {
                self.books.insert_trade(f).await?;
            }
            Ok(fills)
        }
        fn position(&self, i: &InstrumentId) -> Position {
            Position::flat(i.clone())
        }
        fn open_orders(&self) -> Vec<Order> {
            Vec::new()
        }
        fn take_recovered_fills(&mut self) -> Vec<Fill> {
            std::mem::take(&mut self.reconciled)
        }
    }

    fn event() -> MarketEvent {
        MarketEvent::Candle(
            Candle::new(CandleSpec {
                instrument: "binance:BTCUSDT".parse().unwrap(),
                interval: bot_core::Interval::M1,
                open_time: Timestamp::from_millis(0),
                close_time: Timestamp::from_millis(59_999),
                open: Price::new(dec!(100)),
                high: Price::new(dec!(100)),
                low: Price::new(dec!(100)),
                close: Price::new(dec!(100)),
                volume: Qty::new(dec!(1)),
                quote_volume: Notional::new(dec!(100)),
            })
            .unwrap(),
        )
    }

    fn universe() -> HashSet<InstrumentId> {
        ["binance:BTCUSDT".parse().unwrap()].into()
    }

    /// The last run's strategy saw trades 1–2 (mark 2); its exit
    /// close-out booked 3 after the last snapshot, and another strategy's
    /// run booked 4 on a coin outside this universe. The restart hands
    /// over 3 only (not the reconcile's empty list), keeps the mark at 2
    /// until it's taken, then marks everything stored.
    #[tokio::test]
    async fn fills_booked_after_the_saved_mark_reach_the_strategy() {
        let db = TempDb::new().await;
        for (s, o) in [
            ("binance:BTCUSDT", "o-1"),
            ("binance:BTCUSDT", "o-2"),
            ("binance:BTCUSDT", "tb1-o-3"),
            ("binance:ETHUSDT", "o-9"),
        ] {
            db.store.insert_trade(&fill(s, o)).await.unwrap();
        }
        let inner = Inner {
            books: db.store.clone(),
            reconciled: Vec::new(),
            per_settle: vec![fill("binance:BTCUSDT", "o-1")],
        };
        let mut b = Marked::open(Box::new(inner), db.store.clone(), Some(2), &universe())
            .await
            .unwrap();
        assert_eq!(b.fills_mark(), Some(2));
        // Warm-up settles (recovered still waiting) don't move the mark.
        b.settle(&event()).await.unwrap();
        assert_eq!(b.fills_mark(), Some(2));
        let got = b.take_recovered_fills();
        assert_eq!(got, vec![fill("binance:BTCUSDT", "tb1-o-3")]);
        b.settle(&event()).await.unwrap();
        assert_eq!(b.fills_mark(), Some(5));
        assert!(b.take_recovered_fills().is_empty());
    }

    /// No saved mark (fresh start, or state saved before marks): the
    /// reconcile's list is handed over as before, and the mark stays
    /// unknown until it's taken (a stop before then falls back again).
    #[tokio::test]
    async fn without_a_saved_mark_the_reconciled_fills_are_handed_over() {
        let db = TempDb::new().await;
        db.store
            .insert_trade(&fill("binance:BTCUSDT", "o-1"))
            .await
            .unwrap();
        let recovered = fill("binance:BTCUSDT", "tb1-o-2");
        db.store.insert_trade(&recovered).await.unwrap();
        let inner = Inner {
            books: db.store.clone(),
            reconciled: vec![recovered.clone()],
            per_settle: Vec::new(),
        };
        let mut b = Marked::open(Box::new(inner), db.store.clone(), None, &universe())
            .await
            .unwrap();
        assert_eq!(b.fills_mark(), None);
        assert_eq!(b.take_recovered_fills(), vec![recovered]);
        b.settle(&event()).await.unwrap();
        assert_eq!(b.fills_mark(), Some(2));
    }

    /// Nothing to hand over: everything stored is already seen.
    #[tokio::test]
    async fn with_nothing_recovered_the_mark_is_the_newest_trade() {
        let db = TempDb::new().await;
        db.store
            .insert_trade(&fill("binance:BTCUSDT", "o-1"))
            .await
            .unwrap();
        let inner = Inner {
            books: db.store.clone(),
            reconciled: Vec::new(),
            per_settle: Vec::new(),
        };
        let b = Marked::open(Box::new(inner), db.store.clone(), Some(1), &universe())
            .await
            .unwrap();
        assert_eq!(b.fills_mark(), Some(1));
    }
}
