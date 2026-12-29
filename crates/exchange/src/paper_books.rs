//! Books on disk for a local paper run (`[paper] persist`), so a restart
//! resumes where the run stopped instead of starting flat.
//!
//! [`WithPaperBooks`] wraps a provider whose broker is a paper broker
//! ([`crate::paper::PaperBroker`], [`crate::paper::PerpPaperBroker`]).
//! After every event its broker writes what the event did, synchronously,
//! in one transaction ([`PaperAccountRepository::record_paper_step`]):
//!
//! - the fills, appended to the trade log and folded into the holdings by
//!   storage itself (`Position::apply`), exactly as a venue run's are;
//! - realized P&L no fill explains (funding, dividends) as credits in the
//!   `funding` table, and splits in `splits`, so a replay of the books
//!   (`trade-bot audit`) adds up;
//! - the broker's account ([`SavedAccount`]: cash or wallet, isolated
//!   margins, last prices, terms, and the instruments the fills were
//!   booked against).
//!
//! Storage compares each touched holding with the broker's position and
//! writes nothing if they differ; a failed write stops the run (as a venue
//! run's books failure does). So the account row, the trade log and the
//! holdings always describe the same moment, and the broker can't drift
//! from its books unnoticed.
//!
//! At the next start the broker is restored from them: the books' trade
//! log, funding and splits are replayed from flat and must equal the
//! stored holdings (`audit::check_books`), the saved positions must equal
//! the holdings, and the broker's own restore checks its settings and
//! that the money adds up ([`crate::Broker::restore_paper_account`]).
//! Any disagreement refuses the start: books that tell two stories need a
//! person.
//!
//! Working orders are not kept: the restarted broker has none, as a venue
//! run's reconcile cancels what was left working. The broker reports the
//! newest trade id written ([`Broker::fills_mark`]), so a strategy state
//! saved one event behind the books gets the fills it missed at the next
//! start ([`crate::fills_mark::WithFillsMark`], wrapped around this).

use crate::audit::{Level, check_books};
use crate::paper::PaperAccount;
use crate::{Books, Broker, ExchangeError, Forgiven, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::{
    AssetClass, CorpAction, Fill, Instrument, InstrumentId, MarketEvent, Notional, Order, OrderId,
    Position, Timestamp, VenueId,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use storage::{PaperAccountRepository, PaperCredit, PaperStep};

/// The books a persisted paper run keeps: a venue run's (trade log,
/// holdings, journal, audit reads) plus the paper account row. Any type
/// with both (`storage::SqlStore`) qualifies.
pub trait PaperBooks: Books + PaperAccountRepository {}
impl<T: Books + PaperAccountRepository + ?Sized> PaperBooks for T {}

/// Version of [`SavedAccount`]'s layout; another one is refused.
pub const SAVED_VERSION: u32 = 1;

/// The paper account row as stored: the broker's account and the
/// instruments its fills were booked against (an `audit` of the books
/// replays them with these, offline, and a symbol since dropped from the
/// whitelist stays checkable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedAccount {
    pub version: u32,
    pub account: PaperAccount,
    pub instruments: Vec<Instrument>,
}

impl SavedAccount {
    /// Reads a stored row; another layout version is refused.
    pub fn decode(text: &str) -> Result<Self, ExchangeError> {
        let saved: Self = serde_json::from_str(text).map_err(|e| {
            ExchangeError::PaperBooks(format!("the saved paper account doesn't read: {e}"))
        })?;
        if saved.version != SAVED_VERSION {
            return Err(ExchangeError::PaperBooks(format!(
                "the saved paper account is layout {}, this build reads {SAVED_VERSION}",
                saved.version
            )));
        }
        Ok(saved)
    }

    fn encode(&self) -> Result<String, ExchangeError> {
        serde_json::to_string(self)
            .map_err(|e| ExchangeError::PaperBooks(format!("paper account: {e}")))
    }

    /// The instruments by id.
    pub fn instruments_by_id(&self) -> HashMap<InstrumentId, Instrument> {
        self.instruments
            .iter()
            .map(|i| (i.id.clone(), i.clone()))
            .collect()
    }
}

/// `Err` naming the first instrument whose saved position differs from
/// the stored holding (a missing one counts as flat).
pub fn check_positions(saved: &PaperAccount, holdings: &[Position]) -> Result<(), String> {
    let flat = |id: &InstrumentId| Position::flat(id.clone());
    for h in holdings {
        let s = saved
            .positions()
            .iter()
            .find(|p| p.instrument() == h.instrument())
            .cloned()
            .unwrap_or_else(|| flat(h.instrument()));
        if &s != h {
            return Err(format!(
                "{}: the saved account's position differs from the books' holding",
                h.instrument()
            ));
        }
    }
    for p in saved.positions() {
        if !holdings.iter().any(|h| h.instrument() == p.instrument()) && p != &flat(p.instrument())
        {
            return Err(format!(
                "{}: the saved account holds a position the books don't",
                p.instrument()
            ));
        }
    }
    Ok(())
}

/// A provider whose paper broker keeps its books in `books` (module
/// docs). Feed and reference data are the inner provider's.
pub struct WithPaperBooks<'a, P: ?Sized> {
    inner: &'a P,
    books: Arc<dyn PaperBooks>,
    universe: Vec<InstrumentId>,
}

impl<'a, P: Provider + ?Sized> WithPaperBooks<'a, P> {
    /// `books` = the run's own database (stamped `paper`), `universe` =
    /// the whitelist (its instruments are what fills are booked against).
    pub fn new(
        inner: &'a P,
        books: Arc<dyn PaperBooks>,
        universe: impl IntoIterator<Item = InstrumentId>,
    ) -> Self {
        Self {
            inner,
            books,
            universe: universe.into_iter().collect(),
        }
    }
}

#[async_trait]
impl<P: Provider + ?Sized> Provider for WithPaperBooks<'_, P> {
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
        let resolved = self
            .inner
            .resolve(&InstrumentQuery::Ids(self.universe.clone()))
            .await?;
        Ok(Box::new(
            Persisted::open(inner, self.books.clone(), resolved).await?,
        ))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        self.inner.resolve(query).await
    }
}

/// The broker of [`WithPaperBooks`]: the paper broker plus its books.
struct Persisted {
    inner: Box<dyn Broker>,
    books: Arc<dyn PaperBooks>,
    /// Every instrument fills are booked against: the saved ones, the
    /// universe's (fresher) over them.
    instruments: BTreeMap<InstrumentId, Instrument>,
    /// The account last written: an unchanged one isn't written again.
    written: Option<PaperAccount>,
    /// Newest trade id written.
    mark: Option<i64>,
    /// Time of the latest event (a margin change has none of its own).
    now: Timestamp,
}

impl Persisted {
    /// Restores `inner` from `books` (see the module docs) or, on books
    /// that hold nothing yet, keeps it fresh.
    async fn open(
        mut inner: Box<dyn Broker>,
        books: Arc<dyn PaperBooks>,
        resolved: Vec<Instrument>,
    ) -> Result<Self, ExchangeError> {
        let refuse = |m: String| ExchangeError::PaperBooks(m);
        if inner.paper_account().is_none() {
            return Err(refuse("this run's broker is not a paper broker".into()));
        }
        let mut instruments: BTreeMap<InstrumentId, Instrument> = BTreeMap::new();
        let holdings = books.list_holdings().await?;
        let trades = books.all_trades().await?;
        let mut now = Timestamp::from_millis(0);
        let mut written = None;
        match books.load_paper_account().await? {
            Some(text) => {
                let saved = SavedAccount::decode(&text)?;
                instruments.extend(saved.instruments.iter().map(|i| (i.id.clone(), i.clone())));
                let by_id: HashMap<InstrumentId, Instrument> = instruments
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                // The books replay from flat to their holdings, or they
                // can't be trusted to resume on.
                let funding = books.all_funding().await?;
                let splits = books.all_splits().await?;
                if let Some(bad) = check_books(&trades, &funding, &splits, &holdings, &[], &by_id)
                    .into_iter()
                    .find(|f| f.level == Level::Error)
                {
                    return Err(refuse(format!(
                        "the books don't replay to their holdings ({bad}); run `trade-bot \
                         audit` and sort them out, or start new books"
                    )));
                }
                check_positions(&saved.account, &holdings).map_err(refuse)?;
                inner.restore_paper_account(saved.account.clone())?;
                if let Some(t) = trades.last() {
                    now = t.fill.ts;
                }
                written = Some(saved.account);
                tracing::info!(
                    trades = trades.len(),
                    "paper books resumed: positions and cash as the last run left them"
                );
            }
            None if !holdings.is_empty() || !trades.is_empty() => {
                return Err(refuse(
                    "these books hold trades but no paper account: not a paper run's books".into(),
                ));
            }
            None => tracing::info!("paper books: new, starting from [paper] initial_cash"),
        }
        instruments.extend(resolved.into_iter().map(|i| (i.id.clone(), i)));
        let mark = books.last_trade_id().await?.map(storage::TradeId::get);
        Ok(Self {
            inner,
            books,
            instruments,
            written,
            mark,
            now,
        })
    }

    /// Writes what the latest event (or margin change) did: `fills`,
    /// `credits`, `split` and the account now. Skipped when nothing moved.
    async fn write(
        &mut self,
        fills: &[Fill],
        credits: Vec<PaperCredit>,
        split: Option<bot_core::Split>,
    ) -> Result<(), ExchangeError> {
        let account = self.inner.paper_account().ok_or_else(|| {
            ExchangeError::PaperBooks("the paper broker stopped reporting its account".into())
        })?;
        if fills.is_empty()
            && credits.is_empty()
            && split.is_none()
            && self.written.as_ref() == Some(&account)
        {
            return Ok(());
        }
        let mut booked = Vec::with_capacity(fills.len());
        for f in fills {
            let i = self.instruments.get(&f.instrument).ok_or_else(|| {
                ExchangeError::PaperBooks(format!(
                    "a fill on {} outside the universe",
                    f.instrument
                ))
            })?;
            booked.push((f.clone(), i.clone()));
        }
        let saved = SavedAccount {
            version: SAVED_VERSION,
            account: account.clone(),
            instruments: self.instruments.values().cloned().collect(),
        };
        let step = PaperStep {
            fills: booked,
            credits,
            split,
            expect: account.positions().to_vec(),
            account: saved.encode()?,
            at: self.now,
        };
        if let Some(id) = self.books.record_paper_step(&step).await? {
            self.mark = Some(id.get());
        }
        self.written = Some(account);
        Ok(())
    }
}

#[async_trait]
impl Broker for Persisted {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        self.inner.submit(order).await
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        self.inner.cancel(id).await
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        // Realized P&L an event moves without a fill: booked as a credit
        // under an id unique per instrument and event.
        let credited = match event {
            MarketEvent::Funding { instrument, ts, .. } => {
                Some((instrument.clone(), format!("funding-{}", ts.as_millis())))
            }
            MarketEvent::CorporateAction(CorpAction::Dividend(d)) => Some((
                d.instrument.clone(),
                format!("dividend-{}", d.at.as_millis()),
            )),
            _ => None,
        };
        let before = credited
            .as_ref()
            .map(|(id, _)| self.inner.position(id).realized_pnl());
        let fills = self.inner.settle(event).await?;
        self.now = event.ts();
        let mut credits = Vec::new();
        if let (Some((id, venue_id)), Some(before)) = (credited, before) {
            let amount: Notional = self.inner.position(&id).realized_pnl() - before;
            if !amount.is_zero() {
                credits.push(PaperCredit {
                    instrument: id,
                    venue_id,
                    amount,
                    ts: event.ts(),
                });
            }
        }
        let split = match event {
            MarketEvent::CorporateAction(CorpAction::Split(s)) => Some(s.clone()),
            _ => None,
        };
        self.write(&fills, credits, split).await?;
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

    fn forgiven(&self) -> Vec<Forgiven> {
        self.inner.forgiven()
    }

    fn quote_cash(&self, asset: &bot_core::Asset) -> Option<crate::QuoteCash> {
        self.inner.quote_cash(asset)
    }

    fn client_order_id(&self, id: &OrderId) -> String {
        self.inner.client_order_id(id)
    }

    fn fills_mark(&self) -> Option<i64> {
        self.mark
    }

    async fn adjust_margin(
        &mut self,
        instrument: &InstrumentId,
        delta: Notional,
    ) -> Result<(), ExchangeError> {
        self.inner.adjust_margin(instrument, delta).await?;
        self.write(&[], Vec::new(), None).await
    }

    async fn transfer(
        &mut self,
        from: &VenueId,
        to: &VenueId,
        amount: Notional,
    ) -> Result<(), ExchangeError> {
        self.inner.transfer(from, to, amount).await?;
        self.write(&[], Vec::new(), None).await
    }

    fn paper_account(&self) -> Option<PaperAccount> {
        self.inner.paper_account()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::test_support::{btcusdt, candle};
    use crate::paper::{BpsSlippage, FeeAsset, NextOpenFillModel, PaperBroker, RateFee};
    use crate::test_db::TempDb;
    use bot_core::{OrderKind, OrderSpec, Qty, Side, Size};
    use rust_decimal_macros::dec;
    use storage::{HoldingRepository, Ledger, TradeRepository};

    /// A provider minting a fresh spot paper broker (fee 0.1% in the
    /// received asset, no slippage) from `cash`, as a restarted process
    /// would.
    struct Fresh {
        cash: rust_decimal::Decimal,
    }

    struct NoFeed;

    #[async_trait]
    impl MarketData for NoFeed {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl Provider for Fresh {
        fn id(&self) -> &str {
            "fresh"
        }
        fn asset_classes(&self) -> &[AssetClass] {
            &[AssetClass::Spot]
        }
        async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
            Ok(Box::new(NoFeed))
        }
        async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
            Ok(Box::new(
                PaperBroker::new(
                    vec![btcusdt()],
                    Box::new(NextOpenFillModel),
                    Box::new(BpsSlippage::zero()),
                    Box::new(RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Received).unwrap()),
                )
                .with_cash(btcusdt().quote.clone(), Notional::new(self.cash)),
            ))
        }
        async fn resolve(&self, _: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
            Ok(vec![btcusdt()])
        }
    }

    fn buy(qty: rust_decimal::Decimal, decided_on: i64) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            size: Size::Base(Qty::new(qty)),
            kind: OrderKind::Market,
            created_at: candle(decided_on, ["1", "1", "1", "1"]).close_time,
        })
        .unwrap()
    }

    async fn open(
        db: &TempDb,
        cash: rust_decimal::Decimal,
    ) -> Result<Box<dyn Broker>, ExchangeError> {
        let p = Fresh { cash };
        WithPaperBooks::new(&p, db.store.clone(), [btcusdt().id.clone()])
            .broker()
            .await
    }

    /// From 2,000: buy 10 @ 101 (base fee 0.01) → 9.99 held, cash 990.
    /// A second broker opened on the same books (a restart) holds the
    /// same, reports the same account, and its fills mark is that trade.
    /// The trade log has the one fill, the holding equals it.
    #[tokio::test]
    async fn a_restarted_broker_resumes_from_its_books() {
        let db = TempDb::new().await;
        let mut b = open(&db, dec!(2000)).await.unwrap();
        assert_eq!(b.fills_mark(), None);
        b.settle(&MarketEvent::Candle(candle(
            0,
            ["100", "100", "100", "100"],
        )))
        .await
        .unwrap();
        b.submit(buy(dec!(10), 0)).await.unwrap();
        let f = b
            .settle(&MarketEvent::Candle(candle(
                1,
                ["101", "101", "101", "101"],
            )))
            .await
            .unwrap();
        assert_eq!(f.len(), 1);
        let mark = b.fills_mark();
        assert!(mark.is_some());
        let account = b.paper_account().unwrap();
        drop(b);

        let again = open(&db, dec!(2000)).await.unwrap();
        assert_eq!(again.paper_account(), Some(account));
        assert_eq!(again.position(&btcusdt().id).qty(), Qty::new(dec!(9.99)));
        assert_eq!(again.fills_mark(), mark);
        assert!(again.open_orders().is_empty());
        assert_eq!(db.store.recent_trades(10).await.unwrap().len(), 1);
        let PaperAccount::Spot(a) = again.paper_account().unwrap() else {
            panic!("spot")
        };
        assert_eq!(a.cash.unwrap().balance, Notional::new(dec!(990)));
    }

    /// Refused at open: another initial cash than the books started with;
    /// a holding edited by hand (the trade log no longer replays to it);
    /// books with trades but no paper account.
    #[tokio::test]
    async fn books_that_tell_two_stories_are_refused() {
        let db = TempDb::new().await;
        let mut b = open(&db, dec!(2000)).await.unwrap();
        b.settle(&MarketEvent::Candle(candle(
            0,
            ["100", "100", "100", "100"],
        )))
        .await
        .unwrap();
        b.submit(buy(dec!(10), 0)).await.unwrap();
        b.settle(&MarketEvent::Candle(candle(
            1,
            ["101", "101", "101", "101"],
        )))
        .await
        .unwrap();
        drop(b);
        let refused = |r: Result<Box<dyn Broker>, ExchangeError>| {
            assert!(
                matches!(r, Err(ExchangeError::PaperBooks(_))),
                "{:?}",
                r.err()
            )
        };
        refused(open(&db, dec!(3000)).await);
        let held = db.store.get_holding(&btcusdt().id).await.unwrap().unwrap();
        let edited = Position::from_parts(
            held.instrument().clone(),
            Qty::new(dec!(9)),
            held.cost_basis(),
            held.realized_pnl(),
        )
        .unwrap();
        db.store.upsert_holding(&edited).await.unwrap();
        refused(open(&db, dec!(2000)).await);

        let bare = TempDb::new().await;
        let fill = Fill::new(bot_core::FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            price: bot_core::Price::new(dec!(100)),
            fee: bot_core::Fee::Quote(Notional::ZERO),
            liquidity: bot_core::Liquidity::Taker,
            ts: Timestamp::from_millis(1),
        })
        .unwrap();
        bare.store.record_fill(&fill, &btcusdt()).await.unwrap();
        refused(open(&bare, dec!(2000)).await);
    }

    /// Fault matrix 6 on a persisted paper run: the step write fails as
    /// the buy fills (10 @ 101). Settle stops the run with the storage
    /// error and nothing of that step is on disk; the restart resumes from
    /// the last whole step (flat, cash 2,000, no trade), never from half
    /// a step. The fill existed only in the stopped process: no venue
    /// holds it, so nothing is lost that the books once had.
    #[tokio::test]
    async fn a_failed_step_write_stops_the_run_and_the_restart_resumes_whole() {
        use crate::test_db::FailingBooks;
        let db = TempDb::new().await;
        let books = FailingBooks::new(db.store.clone());
        let p = Fresh { cash: dec!(2000) };
        let mut b = WithPaperBooks::new(&p, books.clone(), [btcusdt().id.clone()])
            .broker()
            .await
            .unwrap();
        b.settle(&MarketEvent::Candle(candle(
            0,
            ["100", "100", "100", "100"],
        )))
        .await
        .unwrap();
        b.submit(buy(dec!(10), 0)).await.unwrap();
        books.fail_writes(true);
        let e = b
            .settle(&MarketEvent::Candle(candle(
                1,
                ["101", "101", "101", "101"],
            )))
            .await
            .unwrap_err();
        assert!(matches!(e, ExchangeError::Storage(_)), "{e}");
        drop(b);

        let again = open(&db, dec!(2000)).await.unwrap();
        assert!(again.position(&btcusdt().id).is_flat());
        assert!(db.store.recent_trades(10).await.unwrap().is_empty());
        let PaperAccount::Spot(a) = again.paper_account().unwrap() else {
            panic!("spot")
        };
        assert_eq!(a.cash.unwrap().balance, Notional::new(dec!(2000)));
    }
}
