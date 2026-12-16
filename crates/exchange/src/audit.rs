//! Book audit: does the stored record add up, and does it agree with the
//! venue?
//!
//! Two halves. [`check_books`] needs no network: it replays every stored
//! trade (in insert order, the order the ledger folded them) and funding
//! payment from flat through `Position::apply` / `Position::credit`, and
//! compares the result with the stored holding exactly. A difference means
//! a holding was written outside the ledger, or a row was edited. It also
//! lists journal orders not yet closed (the bot is running, or the next
//! start reconciles them) and trades whose order isn't in the journal.
//!
//! The venue half lives with each venue (`binance::audit`,
//! `etoro::audit`): positions and balances against the account, stored
//! trades against the venue's trade history. Every check reads; none
//! writes to the books or the venue.

use bot_core::{Instrument, InstrumentId, Position, Split};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use storage::{FundingEntry, JournalOrder, LoggedTrade, OrderStatus};

/// How bad a finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Checked and agrees.
    Ok,
    /// Worth a look, not wrong by itself (an order in flight, coins the
    /// bot didn't buy).
    Note,
    /// The books are wrong, or disagree with the venue.
    Error,
}

/// One result line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    /// The instrument it is about; `None` for the whole database.
    pub instrument: Option<InstrumentId>,
    pub text: String,
}

impl Finding {
    pub fn ok(instrument: Option<&InstrumentId>, text: impl Into<String>) -> Self {
        Self::new(Level::Ok, instrument, text)
    }
    pub fn note(instrument: Option<&InstrumentId>, text: impl Into<String>) -> Self {
        Self::new(Level::Note, instrument, text)
    }
    pub fn error(instrument: Option<&InstrumentId>, text: impl Into<String>) -> Self {
        Self::new(Level::Error, instrument, text)
    }
    fn new(level: Level, instrument: Option<&InstrumentId>, text: impl Into<String>) -> Self {
        Self {
            level,
            instrument: instrument.cloned(),
            text: text.into(),
        }
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tag = match self.level {
            Level::Ok => "ok   ",
            Level::Note => "note ",
            Level::Error => "ERROR",
        };
        match &self.instrument {
            Some(i) => write!(f, "{tag} {i}: {}", self.text),
            None => write!(f, "{tag} {}", self.text),
        }
    }
}

/// Every instrument the record mentions (trades, funding, holdings), in
/// order: what an audit has to resolve.
pub fn instruments_in(
    trades: &[LoggedTrade],
    funding: &[FundingEntry],
    holdings: &[Position],
) -> Vec<InstrumentId> {
    let mut ids: Vec<InstrumentId> = trades
        .iter()
        .map(|t| t.fill.instrument.clone())
        .chain(funding.iter().map(|f| f.instrument.clone()))
        .chain(holdings.iter().map(|p| p.instrument().clone()))
        .collect();
    ids.sort_by_key(|i| i.to_string());
    ids.dedup();
    ids
}

/// The offline half (module docs). `instruments` holds those resolved; an
/// instrument of the record missing from it can't be replayed and is an
/// error (asset-class math lives in `Instrument`).
pub fn check_books(
    trades: &[LoggedTrade],
    funding: &[FundingEntry],
    splits: &[Split],
    holdings: &[Position],
    orders: &[JournalOrder],
    instruments: &HashMap<InstrumentId, Instrument>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let stored: HashMap<&InstrumentId, &Position> =
        holdings.iter().map(|p| (p.instrument(), p)).collect();
    let mut by_inst: BTreeMap<String, (InstrumentId, Vec<&LoggedTrade>, Vec<&FundingEntry>)> =
        BTreeMap::new();
    for id in instruments_in(trades, funding, holdings) {
        by_inst.insert(id.to_string(), (id, Vec::new(), Vec::new()));
    }
    for t in trades {
        if let Some(e) = by_inst.get_mut(&t.fill.instrument.to_string()) {
            e.1.push(t);
        }
    }
    for f in funding {
        if let Some(e) = by_inst.get_mut(&f.instrument.to_string()) {
            e.2.push(f);
        }
    }
    for (id, ts, fs) in by_inst.values() {
        let Some(inst) = instruments.get(id) else {
            out.push(Finding::error(
                Some(id),
                "not found on the venue; its trades can't be replayed",
            ));
            continue;
        };
        let ss: Vec<&Split> = splits.iter().filter(|s| s.instrument == *id).collect();
        out.push(replay_one(inst, ts, fs, &ss, stored.get(id).copied()));
    }

    let journal: HashSet<&str> = orders.iter().map(|o| o.client_order_id.as_str()).collect();
    for o in orders.iter().filter(|o| o.status != OrderStatus::Closed) {
        out.push(Finding::note(
            Some(&o.instrument),
            format!(
                "order {} is still {:?} in the journal: the bot is running, or its next \
                 start reconciles it",
                o.client_order_id, o.status
            ),
        ));
    }
    let mut unjournaled: BTreeMap<String, (InstrumentId, Vec<String>)> = BTreeMap::new();
    let mut adopted: BTreeMap<String, (InstrumentId, usize)> = BTreeMap::new();
    for t in trades {
        let Some(c) = &t.client_order_id else {
            continue; // a paper fill, or recorded before the column existed
        };
        if journal.contains(c.as_str()) {
            continue;
        }
        let key = t.fill.instrument.to_string();
        if c.starts_with("venue-") {
            adopted
                .entry(key)
                .or_insert_with(|| (t.fill.instrument.clone(), 0))
                .1 += 1;
        } else {
            let orders = &mut unjournaled
                .entry(key)
                .or_insert_with(|| (t.fill.instrument.clone(), Vec::new()))
                .1;
            if !orders.contains(c) {
                orders.push(c.clone());
            }
        }
    }
    for (id, n) in adopted.values() {
        out.push(Finding::note(
            Some(id),
            format!(
                "{n} trade(s) adopted from the venue (not placed by the bot: liquidation, \
                 deleverage or manual)"
            ),
        ));
    }
    // The trade itself is in the replay (and, with the account read, in
    // the venue's history): what's missing is the order's row, so the
    // trail from fill to order breaks, not the amounts.
    for (id, orders) in unjournaled.values() {
        out.push(Finding::note(
            Some(id),
            format!(
                "trades of order(s) the journal has no row for: {}",
                orders.join(", ")
            ),
        ));
    }
    out
}

/// Replays one instrument's trades then funding from flat and compares
/// with the stored holding. Each split is applied before the first trade
/// at or after its time (the ledger refuses to record one with such a
/// trade already booked), the rest after the last trade.
fn replay_one(
    inst: &Instrument,
    trades: &[&LoggedTrade],
    funding: &[&FundingEntry],
    splits: &[&Split],
    stored: Option<&Position>,
) -> Finding {
    let id = &inst.id;
    let mut p = Position::flat(id.clone());
    let mut sorted = splits.to_vec();
    sorted.sort_by_key(|s| s.at);
    let mut pending = sorted.into_iter().peekable();
    for t in trades {
        while let Some(s) = pending.next_if(|s| s.at <= t.fill.ts) {
            p.apply_split(s.ratio);
        }
        if let Err(e) = p.apply(&t.fill, inst) {
            return Finding::error(Some(id), format!("trade #{} can't be replayed: {e}", t.id));
        }
    }
    for s in pending {
        p.apply_split(s.ratio);
    }
    // A credit only adds to realized P&L, so where funding falls between
    // fills doesn't change the result.
    for f in funding {
        p.credit(f.amount);
    }
    let what = if splits.is_empty() {
        format!(
            "{} trade(s), {} funding payment(s)",
            trades.len(),
            funding.len()
        )
    } else {
        format!(
            "{} trade(s), {} funding payment(s), {} split(s)",
            trades.len(),
            funding.len(),
            splits.len()
        )
    };
    let flat = Position::flat(id.clone());
    let stored = stored.unwrap_or(&flat);
    if p == *stored {
        Finding::ok(
            Some(id),
            format!(
                "{what} replay to the stored holding (qty {}, cost basis {}, realized {})",
                p.qty().get(),
                p.cost_basis().get(),
                p.realized_pnl().get()
            ),
        )
    } else {
        Finding::error(
            Some(id),
            format!(
                "{what} replay to qty {} / cost basis {} / realized {}, but the stored holding \
                 is qty {} / cost basis {} / realized {}: it was written outside the ledger, \
                 or a row was edited",
                p.qty().get(),
                p.cost_basis().get(),
                p.realized_pnl().get(),
                stored.qty().get(),
                stored.cost_basis().get(),
                stored.realized_pnl().get()
            ),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_db::TempDb;
    use bot_core::{
        Asset, AssetClass, Fee, Fill, FillSpec, InstrumentSpec, Liquidity, Notional, OrderId,
        Price, Qty, Side, Timestamp,
    };
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use storage::{AuditLog, HoldingRepository, Ledger, OrderJournal};

    pub(crate) fn spot(symbol: &str, base: &str) -> Instrument {
        Instrument::new(InstrumentSpec {
            id: format!("binance:{symbol}").parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new(base).unwrap(),
            quote: Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.00001)),
            min_qty: Qty::new(dec!(0.00001)),
            min_notional: Notional::new(dec!(5)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap()
    }

    pub(crate) fn fill(
        inst: &Instrument,
        side: Side,
        qty: Decimal,
        price: Decimal,
        fee: Decimal,
    ) -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: inst.id.clone(),
            side,
            qty: Qty::new(qty),
            price: Price::new(price),
            fee: Fee::Quote(Notional::new(fee)),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1),
        })
        .unwrap()
    }

    fn map(insts: &[&Instrument]) -> HashMap<InstrumentId, Instrument> {
        insts.iter().map(|i| (i.id.clone(), (*i).clone())).collect()
    }

    async fn audit(db: &TempDb, insts: &[&Instrument]) -> Vec<Finding> {
        let s = &db.store;
        check_books(
            &s.all_trades().await.unwrap(),
            &s.all_funding().await.unwrap(),
            &s.all_splits().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
            &map(insts),
        )
    }

    /// Buy 3 @ 100 (fee 0) at t=1, a 4-for-1 split at t=10, buy 1 @ 25 at
    /// t=20: the ledger holds 3 × 4 + 1 = 13 units, basis 325. The replay
    /// applies the split between the two trades and agrees; applied after
    /// both (16 units) it would not.
    #[tokio::test]
    async fn replay_applies_a_split_between_the_trades_around_it() {
        let db = TempDb::new().await;
        let btc = spot("BTCUSDT", "BTC");
        let s = &db.store;
        s.record_fill(&fill(&btc, Side::Buy, dec!(3), dec!(100), dec!(0)), &btc)
            .await
            .unwrap();
        let split = bot_core::Split::new(bot_core::SplitSpec {
            instrument: btc.id.clone(),
            ratio: dec!(4),
            at: Timestamp::from_millis(10),
        })
        .unwrap();
        s.record_split(&split).await.unwrap().unwrap();
        let later = Fill::new(FillSpec {
            ts: Timestamp::from_millis(20),
            ..fill(&btc, Side::Buy, dec!(1), dec!(25), dec!(0)).into()
        })
        .unwrap();
        s.record_fill(&later, &btc).await.unwrap();
        let found = audit(&db, &[&btc]).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].level, Level::Ok, "{}", found[0].text);
        assert!(found[0].text.contains("1 split(s)"), "{}", found[0].text);
        assert!(
            found[0].text.contains("qty 13, cost basis 325"),
            "{}",
            found[0].text
        );
    }

    /// Buy 1 @ 100 (fee 0.1) → qty 1, basis 100.1; sell 0.4 @ 110 (fee
    /// 0.044): proceeds 43.956, cost removed 100.1·0.4 = 40.04 → realized
    /// 3.916, left qty 0.6, basis 60.06. The ledger stored exactly that, so
    /// the replay agrees; a holding overwritten to 0.7 is caught.
    #[tokio::test]
    async fn replay_matches_the_ledger_and_catches_an_edited_holding() {
        let db = TempDb::new().await;
        let btc = spot("BTCUSDT", "BTC");
        let s = &db.store;
        s.insert_pending("tb1-o-1", &btc.id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        s.mark_open("tb1-o-1", 11).await.unwrap();
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(1), dec!(100), dec!(0.1)),
            &btc,
            "1",
            "tb1-o-1",
        )
        .await
        .unwrap();
        s.mark_closed("tb1-o-1").await.unwrap();
        s.insert_pending("tb1-o-2", &btc.id, Side::Sell, Timestamp::from_millis(0))
            .await
            .unwrap();
        s.mark_closed("tb1-o-2").await.unwrap();
        s.record_venue_fill(
            &fill(&btc, Side::Sell, dec!(0.4), dec!(110), dec!(0.044)),
            &btc,
            "2",
            "tb1-o-2",
        )
        .await
        .unwrap();
        let found = audit(&db, &[&btc]).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].level, Level::Ok);
        assert!(
            found[0]
                .text
                .contains("qty 0.6, cost basis 60.06, realized 3.916"),
            "{}",
            found[0].text
        );

        let edited = Position::from_parts(
            btc.id.clone(),
            Qty::new(dec!(0.7)),
            Notional::new(dec!(60.06)),
            Notional::new(dec!(3.916)),
        )
        .unwrap();
        s.upsert_holding(&edited).await.unwrap();
        let found = audit(&db, &[&btc]).await;
        assert_eq!(found[0].level, Level::Error);
        assert!(
            found[0].text.contains("stored holding is qty 0.7"),
            "{}",
            found[0].text
        );
    }

    /// A holding with no trades behind it (error), an unresolved
    /// instrument (error), an order still open, a trade naming an order
    /// the journal lacks and an adopted venue trade (notes) are each
    /// reported.
    #[tokio::test]
    async fn every_kind_of_finding() {
        let db = TempDb::new().await;
        let s = &db.store;
        let btc = spot("BTCUSDT", "BTC");
        let eth = spot("ETHUSDT", "ETH");
        let sol = spot("SOLUSDT", "SOL");
        // ETH: a holding nobody traded into.
        s.upsert_holding(
            &Position::from_parts(
                eth.id.clone(),
                Qty::new(dec!(2)),
                Notional::new(dec!(10)),
                Notional::ZERO,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        // BTC: one trade under an unknown order, one adopted, one order open.
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(1), dec!(100), dec!(0)),
            &btc,
            "1",
            "tb9-o-1",
        )
        .await
        .unwrap();
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(1), dec!(100), dec!(0)),
            &btc,
            "2",
            "venue-77",
        )
        .await
        .unwrap();
        s.insert_pending("tb1-o-5", &btc.id, Side::Sell, Timestamp::from_millis(0))
            .await
            .unwrap();
        // SOL: traded, but not resolvable now.
        s.record_venue_fill(
            &fill(&sol, Side::Buy, dec!(1), dec!(10), dec!(0)),
            &sol,
            "1",
            "venue-1",
        )
        .await
        .unwrap();
        let found = audit(&db, &[&btc, &eth]).await;
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        let has = |level: Level, inst: &Instrument, text: &str| {
            found.iter().any(|f| {
                f.level == level && f.instrument.as_ref() == Some(&inst.id) && f.text.contains(text)
            })
        };
        assert!(
            has(Level::Ok, &btc, "2 trade(s), 0 funding payment(s) replay"),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Error,
                &eth,
                "0 trade(s), 0 funding payment(s) replay to qty 0"
            ),
            "{lines:#?}"
        );
        assert!(
            has(Level::Error, &sol, "not found on the venue"),
            "{lines:#?}"
        );
        assert!(
            has(Level::Note, &btc, "order tb1-o-5 is still Pending"),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Note,
                &btc,
                "trades of order(s) the journal has no row for: tb9-o-1"
            ),
            "{lines:#?}"
        );
        assert!(has(Level::Note, &btc, "1 trade(s) adopted"), "{lines:#?}");
        assert!(has(Level::Note, &sol, "1 trade(s) adopted"), "{lines:#?}");
        assert_eq!(found.len(), 7, "{lines:#?}");
    }

    /// Perp: short 2 @ 100 (fee 0.08) then funding +0.3 and −0.1 → qty −2,
    /// basis −200, realized −0.08 + 0.2 = 0.12; replay matches the ledger.
    #[tokio::test]
    async fn funding_is_part_of_the_replay() {
        let db = TempDb::new().await;
        let s = &db.store;
        let perp = Instrument::new(InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: AssetClass::Perpetual,
            ..(*spot("BTCUSDT", "BTC")).clone()
        })
        .unwrap();
        s.record_venue_fill(
            &fill(&perp, Side::Sell, dec!(2), dec!(100), dec!(0.08)),
            &perp,
            "1",
            "venue-1",
        )
        .await
        .unwrap();
        s.record_funding(
            &perp.id,
            "a",
            Notional::new(dec!(0.3)),
            Timestamp::from_millis(2),
        )
        .await
        .unwrap();
        s.record_funding(
            &perp.id,
            "b",
            Notional::new(dec!(-0.1)),
            Timestamp::from_millis(3),
        )
        .await
        .unwrap();
        let found = audit(&db, &[&perp]).await;
        assert_eq!(found[0].level, Level::Ok, "{found:?}");
        assert!(
            found[0].text.contains("1 trade(s), 2 funding payment(s) replay to the stored holding (qty -2, cost basis -200, realized 0.12)"),
            "{}",
            found[0].text
        );
    }
}
