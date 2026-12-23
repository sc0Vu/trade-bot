//! The account half of `trade-bot audit` on OKX, read-only (GETs only).
//!
//! Holdings: per base coin (one coin's pairs summed), the books against
//! the account's `cashBal` (more in the books = error; less = note: coins
//! the bot didn't buy). History: each pair's fills from
//! `/trade/fills-history` (the last 3 months, 100 a page, at most
//! [`MAX_PAGES`]), back to the oldest stored trade: every stored OKX trade
//! in that window must be there with the same side, size, price, time,
//! liquidity and fee; every fill of a journaled order must be stored.
//! Stored trades older than 3 months can't be checked (a note).

use super::broker::{inst_id, to_fill, trade_id};
use super::reconcile::cash_balances;
use super::signed::OkxSignedClient;
use crate::ExchangeError;
use crate::audit::Finding;
use crate::binance::audit::{describe, same};
use bot_core::{Instrument, InstrumentId, Position, Side, Timestamp};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use storage::{JournalOrder, LoggedTrade};

/// Pages of fills history read per pair (5,000 fills).
pub const MAX_PAGES: usize = 50;
/// How far back `/trade/fills-history` reaches (docs: 3 months; 90 days).
const HORIZON_MS: i64 = 90 * 86_400_000;

fn holding(holdings: &[Position], id: &InstrumentId) -> Decimal {
    holdings
        .iter()
        .find(|p| p.instrument() == id)
        .map_or(Decimal::ZERO, |p| p.qty().get())
}

/// See the module docs. `now` dates the history's horizon.
pub async fn spot(
    client: &OkxSignedClient,
    instruments: &[Instrument],
    trades: &[LoggedTrade],
    holdings: &[Position],
    orders: &[JournalOrder],
    now: Timestamp,
) -> Result<Vec<Finding>, ExchangeError> {
    let mut out = Vec::new();
    let mut assets: Vec<(&bot_core::Asset, Vec<&Instrument>)> = Vec::new();
    for inst in instruments {
        match assets.iter_mut().find(|(a, _)| **a == inst.base) {
            Some((_, v)) => v.push(inst),
            None => assets.push((&inst.base, vec![inst])),
        }
    }
    let ccys: Vec<&str> = assets.iter().map(|(a, _)| a.as_str()).collect();
    let balances = if ccys.is_empty() {
        HashMap::new()
    } else {
        cash_balances(client, &ccys).await?
    };
    for (asset, pairs) in assets {
        let held: Decimal = pairs
            .iter()
            .map(|i| holding(holdings, &i.id))
            .sum::<Decimal>()
            .normalize();
        if held.is_zero() {
            continue;
        }
        let id = (pairs.len() == 1).then(|| &pairs[0].id);
        if let Some(q) = instruments.iter().find(|i| i.quote == *asset) {
            out.push(Finding::note(
                id,
                format!(
                    "{asset} is also {}'s quote: the books don't track quote cash, so their \
                     {held} {asset} can't be checked against the account",
                    q.id
                ),
            ));
            continue;
        }
        let have = balances
            .get(asset.as_str())
            .copied()
            .unwrap_or_default()
            .normalize();
        out.push(if held > have {
            Finding::error(
                id,
                format!(
                    "the books hold {held} {asset} but the OKX account only {have}: fills the \
                     books counted didn't happen, or coins left the account outside the bot"
                ),
            )
        } else if held == have {
            Finding::ok(
                id,
                format!("OKX account holds {have} {asset}, as the books"),
            )
        } else {
            Finding::note(
                id,
                format!(
                    "OKX account holds {have} {asset}, the books {held}: the rest isn't the \
                     bot's (bought outside it, or another bot's on this account)"
                ),
            )
        });
    }
    for inst in instruments {
        out.extend(history(client, inst, trades, orders, now).await?);
    }
    Ok(out)
}

async fn history(
    client: &OkxSignedClient,
    inst: &Instrument,
    trades: &[LoggedTrade],
    orders: &[JournalOrder],
    now: Timestamp,
) -> Result<Vec<Finding>, ExchangeError> {
    let id = Some(&inst.id);
    let mut out = Vec::new();
    let stored: Vec<(&str, &LoggedTrade)> = trades
        .iter()
        .filter(|t| t.fill.instrument == inst.id)
        .filter_map(|t| Some((t.venue_trade_id.as_deref()?, t)))
        .collect();
    let horizon = now.as_millis() - HORIZON_MS;
    let (checkable, old): (Vec<_>, Vec<_>) = stored
        .iter()
        .partition(|(_, t)| t.fill.ts.as_millis() >= horizon);
    if !old.is_empty() {
        out.push(Finding::note(
            id,
            format!(
                "{} stored trade(s) older than OKX's 3-month fills history: unchecked",
                old.len()
            ),
        ));
    }
    let Some(oldest) = checkable.iter().map(|(_, t)| t.fill.ts.as_millis()).min() else {
        return Ok(out);
    };
    let ours: HashSet<String> = orders
        .iter()
        .filter(|o| o.instrument == inst.id)
        .filter_map(|o| o.venue_order_id.map(|v| v.to_string()))
        .collect();

    let mut venue: HashMap<String, Value> = HashMap::new();
    let mut after: Option<String> = None;
    // Fill time down to which the history was read completely.
    let mut read_down_to = i64::MAX;
    let mut complete = false;
    for _ in 0..MAX_PAGES {
        let mut q = vec![
            ("instType", "SPOT".to_owned()),
            ("instId", inst_id(inst)),
            ("limit", "100".to_owned()),
        ];
        if let Some(a) = &after {
            q.push(("after", a.clone()));
        }
        let page = client.get("/api/v5/trade/fills-history", &q).await?;
        let rows = page
            .as_array()
            .ok_or_else(|| ExchangeError::Decode("fills-history: not a list".into()))?;
        for r in rows {
            let t: i64 = r["fillTime"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| ExchangeError::Decode("fill fillTime".into()))?;
            read_down_to = read_down_to.min(t);
            after = r["billId"].as_str().map(str::to_owned);
            venue.insert(trade_id(r)?, r.clone());
        }
        if rows.len() < 100 || read_down_to < oldest {
            complete = true;
            break;
        }
    }
    if !complete {
        out.push(Finding::note(
            id,
            format!(
                "stopped reading OKX's fills history after {} fills; older stored trades are \
                 unchecked",
                venue.len()
            ),
        ));
    }

    let mut missing = Vec::new();
    let mut matched = 0;
    for (tid, t) in &checkable {
        let Some(v) = venue.get(*tid) else {
            if complete || t.fill.ts.as_millis() >= read_down_to {
                missing.push(tid.to_string());
            }
            continue;
        };
        let side = match v["side"].as_str() {
            Some("buy") => Side::Buy,
            _ => Side::Sell,
        };
        let theirs = to_fill(inst, &t.fill.order_id, side, v)?;
        if same(&theirs, &t.fill) {
            matched += 1;
        } else {
            out.push(Finding::error(
                id,
                format!(
                    "trade {tid} differs: books {}, OKX {}",
                    describe(&t.fill),
                    describe(&theirs)
                ),
            ));
        }
    }
    if !missing.is_empty() {
        out.push(Finding::error(
            id,
            format!(
                "{} stored trade(s) not in OKX's fills history ({}): the books counted fills \
                 that didn't happen here; wrong environment (demo or production) or account?",
                missing.len(),
                list(&missing)
            ),
        ));
    }
    let stored_ids: HashSet<&str> = stored.iter().map(|(n, _)| *n).collect();
    let mut unrecorded = Vec::new();
    let mut others = 0;
    for (tid, r) in &venue {
        if stored_ids.contains(tid.as_str()) {
            continue;
        }
        if r["ordId"].as_str().is_some_and(|o| ours.contains(o)) {
            unrecorded.push(tid.clone());
        } else {
            others += 1;
        }
    }
    unrecorded.sort();
    if !unrecorded.is_empty() {
        out.push(Finding::error(
            id,
            format!(
                "{} fill(s) of the bot's own orders on OKX are missing from the books ({}); \
                 the next start's reconcile records those of unfinished orders",
                unrecorded.len(),
                list(&unrecorded)
            ),
        ));
    }
    out.push(Finding::ok(
        id,
        format!("{matched} stored trade(s) match OKX's fills history"),
    ));
    if others > 0 {
        out.push(Finding::note(
            id,
            format!(
                "{others} fill(s) on OKX aren't from this database's orders (manual, or another \
                 bot on the account)"
            ),
        ));
    }
    Ok(out)
}

/// The first few ids, and how many more.
fn list(ids: &[String]) -> String {
    let shown: Vec<&str> = ids.iter().take(5).map(String::as_str).collect();
    if ids.len() > 5 {
        format!("{}, … {} more", shown.join(", "), ids.len() - 5)
    } else {
        shown.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::Level;
    use crate::okx::broker::tests::{btcusdt, fill_row};
    use crate::okx::signed::fake::{FakeOkx, client};
    use crate::test_db::TempDb;
    use bot_core::{Fee, Fill, FillSpec, Liquidity, OrderId, Price, Qty};
    use rust_decimal_macros::dec;
    use storage::{AuditLog, HoldingRepository, Ledger, OrderJournal};

    /// The fill `fill_row` describes (buy 1 @ 100, fee 0.001 BTC, taker,
    /// at 1,708,587,373,361 ms).
    fn books_fill() -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new("tbold-o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            price: Price::new(dec!(100)),
            fee: Fee::Base(Qty::new(dec!(0.001))),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1_708_587_373_361),
        })
        .unwrap()
    }

    /// Books with trade "1" of journaled order 5; `now` a day after it.
    async fn books() -> TempDb {
        let db = TempDb::new().await;
        db.store
            .insert_pending(
                "tbold-o-1",
                &btcusdt().id,
                Side::Buy,
                Timestamp::from_millis(1),
            )
            .await
            .unwrap();
        db.store.mark_open("tbold-o-1", 5).await.unwrap();
        db.store
            .record_venue_fill(&books_fill(), &btcusdt(), "1", "tbold-o-1")
            .await
            .unwrap();
        db
    }

    async fn audit(t: &FakeOkx, db: &TempDb) -> Vec<Finding> {
        spot(
            &client(t),
            &[btcusdt()],
            &db.store.all_trades().await.unwrap(),
            &db.store.list_holdings().await.unwrap(),
            &db.store.all_orders().await.unwrap(),
            Timestamp::from_millis(1_708_587_373_361 + 86_400_000),
        )
        .await
        .unwrap()
    }

    fn errors(f: &[Finding]) -> Vec<&str> {
        f.iter()
            .filter(|f| f.level == Level::Error)
            .map(|f| f.text.as_str())
            .collect()
    }

    /// Books = account (0.999 BTC after the base fee), the trade matches:
    /// no error.
    #[tokio::test]
    async fn matching_books_pass() {
        let db = books().await;
        let t = FakeOkx::default();
        t.ok(r#"[{"details":[{"ccy":"BTC","cashBal":"0.999"}]}]"#);
        t.ok(&format!(
            "[{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        let f = audit(&t, &db).await;
        assert!(errors(&f).is_empty(), "{f:?}");
        assert!(f.iter().any(|f| f.text.contains("1 stored trade(s) match")));
        assert!(
            t.paths()[1].starts_with("/api/v5/trade/fills-history?instType=SPOT&instId=BTC-USDT")
        );
    }

    /// A differing fee, a fill of our order the books lack, and books
    /// above the account: three errors; someone else's fill: a note.
    #[tokio::test]
    async fn differences_are_errors() {
        let db = books().await;
        let t = FakeOkx::default();
        t.ok(r#"[{"details":[{"ccy":"BTC","cashBal":"0.5"}]}]"#);
        t.ok(&format!(
            "[{},{},{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.002", "BTC"),
            fill_row("2", "5", "buy", "100", "1", "-0.001", "BTC"),
            fill_row("3", "77", "buy", "100", "1", "-0.001", "BTC"),
        ));
        let f = audit(&t, &db).await;
        let e = errors(&f);
        assert_eq!(e.len(), 3, "{f:?}");
        assert!(e.iter().any(|t| t.contains("only 0.5")));
        assert!(e.iter().any(|t| t.contains("trade 1 differs")));
        assert!(e.iter().any(|t| t.contains("missing from the books (2)")));
        assert!(
            f.iter()
                .any(|f| f.level == Level::Note && f.text.contains("1 fill(s) on OKX aren't"))
        );
    }

    /// A stored trade OKX doesn't list is an error (wrong environment?).
    #[tokio::test]
    async fn a_trade_okx_lacks_is_an_error() {
        let db = books().await;
        let t = FakeOkx::default();
        t.ok(r#"[{"details":[{"ccy":"BTC","cashBal":"0.999"}]}]"#);
        t.ok("[]");
        let f = audit(&t, &db).await;
        assert!(
            errors(&f)[0].contains("not in OKX's fills history (1)"),
            "{f:?}"
        );
        assert!(db.store.get_holding(&btcusdt().id).await.unwrap().is_some());
    }
}
