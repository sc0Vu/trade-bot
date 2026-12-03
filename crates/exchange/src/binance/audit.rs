//! The Binance half of the book audit (`crate::audit`): spot balances,
//! futures positions, and stored trades against Binance's trade history.
//! Signed GETs only: nothing is placed, cancelled or recorded.
//!
//! Trade history: from the oldest stored trade id of each instrument
//! onward (`fromId`, pages of 1000), every stored trade must be on Binance
//! with the same side, quantity, price, fee and time; every Binance trade
//! of an order in this database's journal (or one the books adopted,
//! `venue-<orderId>`) must be stored. Other trades on the symbol belong to
//! someone else (manual, another bot on the account) and are only counted.
//! A third-asset fee (BNB) is compared by asset and amount: its quote value
//! is the books' own estimate.

use super::broker::trade_id;
use super::signed::{Method, SignedClient};
use crate::ExchangeError;
use crate::audit::Finding;
use bot_core::{Fee, Fill, Instrument, InstrumentId, OrderId, Position, Side};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use storage::{JournalOrder, LoggedTrade};

/// Most pages of trade history read per instrument (1000 trades each),
/// bounding the request weight of one audit.
pub const MAX_PAGES: usize = 50;

/// Spot: each instrument the books hold against the account's base asset
/// (free + locked; the books may hold less: coins the bot didn't buy),
/// then trade history.
pub async fn spot(
    client: &SignedClient,
    instruments: &[Instrument],
    trades: &[LoggedTrade],
    holdings: &[Position],
    orders: &[JournalOrder],
) -> Result<Vec<Finding>, ExchangeError> {
    let mut out = Vec::new();
    let account = client.signed(Method::Get, "/api/v3/account", &[]).await?;
    let mut balances: HashMap<String, Decimal> = HashMap::new();
    for b in account["balances"]
        .as_array()
        .ok_or_else(|| ExchangeError::Decode("account balances".into()))?
    {
        let amount = |k: &str| dec(&b[k], k);
        let asset = b["asset"]
            .as_str()
            .ok_or_else(|| ExchangeError::Decode("balance asset".into()))?;
        *balances.entry(asset.to_owned()).or_default() += amount("free")? + amount("locked")?;
    }
    for inst in instruments {
        let held = holding(holdings, &inst.id).normalize();
        if held.is_zero() {
            continue;
        }
        let have = balances
            .get(inst.base.as_str())
            .copied()
            .unwrap_or_default()
            .normalize();
        let id = Some(&inst.id);
        out.push(if held > have {
            Finding::error(
                id,
                format!(
                    "the books hold {held} {} but the account only {have}: fills the books \
                     counted didn't happen, or coins left the account outside the bot",
                    inst.base
                ),
            )
        } else if held == have {
            Finding::ok(
                id,
                format!("account holds {have} {}, as the books", inst.base),
            )
        } else {
            Finding::note(
                id,
                format!(
                    "account holds {have} {}, the books {held}: the rest isn't the bot's \
                     (bought outside it, or another bot's on this account)",
                    inst.base
                ),
            )
        });
    }
    for inst in instruments {
        out.extend(
            history(
                client,
                inst,
                trades,
                orders,
                "/api/v3/myTrades",
                |t, oid| {
                    let side = if t["isBuyer"].as_bool() == Some(true) {
                        Side::Buy
                    } else {
                        Side::Sell
                    };
                    super::broker::trade_to_fill(inst, oid, side, t)
                },
            )
            .await?,
        );
    }
    Ok(out)
}

/// USDⓈ-M: each instrument's signed position on Binance against the books
/// (equal: the bot needs its symbols to itself), then trade history.
pub async fn usdm(
    client: &SignedClient,
    instruments: &[Instrument],
    trades: &[LoggedTrade],
    holdings: &[Position],
    orders: &[JournalOrder],
) -> Result<Vec<Finding>, ExchangeError> {
    let mut out = Vec::new();
    for inst in instruments {
        let held = holding(holdings, &inst.id).normalize();
        let venue = super::usdm_live::venue_qty(client, inst).await?.normalize();
        out.push(if held == venue {
            Finding::ok(
                Some(&inst.id),
                format!("Binance position {venue}, as the books"),
            )
        } else {
            Finding::error(
                Some(&inst.id),
                format!(
                    "Binance position {venue}, the books {held}: a trade the books missed, or \
                     another trader on this symbol"
                ),
            )
        });
        out.extend(
            history(
                client,
                inst,
                trades,
                orders,
                "/fapi/v1/userTrades",
                |t, oid| super::usdm_live::trade_to_fill(inst, oid, t),
            )
            .await?,
        );
    }
    Ok(out)
}

fn holding(holdings: &[Position], id: &InstrumentId) -> Decimal {
    holdings
        .iter()
        .find(|p| p.instrument() == id)
        .map_or(Decimal::ZERO, |p| p.qty().get())
}

fn dec(v: &Value, what: &str) -> Result<Decimal, ExchangeError> {
    v.as_str()
        .and_then(|s| Decimal::from_str(s).ok())
        .ok_or_else(|| ExchangeError::Decode(what.to_string()))
}

/// Stored trades of `inst` against Binance's history at `path` (module
/// docs). `to_fill` reads one venue trade as a fill of the given order.
async fn history(
    client: &SignedClient,
    inst: &Instrument,
    trades: &[LoggedTrade],
    orders: &[JournalOrder],
    path: &str,
    to_fill: impl Fn(&Value, &OrderId) -> Result<Fill, ExchangeError>,
) -> Result<Vec<Finding>, ExchangeError> {
    let id = Some(&inst.id);
    let mut out = Vec::new();
    let mut stored: Vec<(i64, &LoggedTrade)> = Vec::new();
    for t in trades.iter().filter(|t| t.fill.instrument == inst.id) {
        let Some(v) = &t.venue_trade_id else {
            continue; // a paper fill: nothing on the venue to match
        };
        match v.parse::<i64>() {
            Ok(n) => stored.push((n, t)),
            Err(_) => out.push(Finding::error(
                id,
                format!("trade #{} has an unreadable Binance trade id {v:?}", t.id),
            )),
        }
    }
    let Some(from) = stored.iter().map(|(n, _)| *n).min() else {
        return Ok(out); // no venue trades stored: nothing to match
    };
    let mut ours: HashSet<i64> = orders
        .iter()
        .filter(|o| o.instrument == inst.id)
        .filter_map(|o| o.venue_order_id)
        .collect();
    ours.extend(stored.iter().filter_map(|(_, t)| {
        t.client_order_id
            .as_deref()?
            .strip_prefix("venue-")?
            .parse::<i64>()
            .ok()
    }));

    let mut venue: HashMap<i64, Value> = HashMap::new();
    let mut next = from;
    let mut pages = 0;
    loop {
        let page = client
            .signed(
                Method::Get,
                path,
                &[
                    ("symbol", inst.id.symbol().to_string()),
                    ("fromId", next.to_string()),
                    ("limit", "1000".to_owned()),
                ],
            )
            .await?;
        let rows = page
            .as_array()
            .ok_or_else(|| ExchangeError::Decode(format!("{path} reply")))?;
        for t in rows {
            let n = trade_id(t)?;
            next = next.max(n + 1);
            venue.insert(n, t.clone());
        }
        pages += 1;
        if rows.len() < 1000 {
            break;
        }
        if pages == MAX_PAGES {
            out.push(Finding::note(
                id,
                format!(
                    "stopped reading Binance's trade history after {} trades; later ones \
                     are unchecked",
                    venue.len()
                ),
            ));
            break;
        }
    }

    let mut missing = Vec::new();
    let mut matched = 0;
    for (n, t) in &stored {
        let Some(v) = venue.get(n) else {
            if *n < next {
                missing.push(*n);
            }
            continue;
        };
        let theirs = to_fill(v, &t.fill.order_id)?;
        if same(&theirs, &t.fill) {
            matched += 1;
        } else {
            out.push(Finding::error(
                id,
                format!(
                    "trade {n} differs: books {}, Binance {}",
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
                "{} stored trade(s) not in Binance's history (ids {}): the books counted \
                 fills that didn't happen here; wrong network or account?",
                missing.len(),
                list(&missing)
            ),
        ));
    }
    let stored_ids: HashSet<i64> = stored.iter().map(|(n, _)| *n).collect();
    let mut unrecorded = Vec::new();
    let mut others = 0;
    for (n, t) in &venue {
        if stored_ids.contains(n) {
            continue;
        }
        let order = t["orderId"]
            .as_i64()
            .ok_or_else(|| ExchangeError::Decode("trade orderId".into()))?;
        if ours.contains(&order) {
            unrecorded.push(*n);
        } else {
            others += 1;
        }
    }
    unrecorded.sort_unstable();
    if !unrecorded.is_empty() {
        out.push(Finding::error(
            id,
            format!(
                "{} trade(s) of the bot's own orders on Binance are missing from the books \
                 (ids {}); the next start's reconcile records those of unfinished orders",
                unrecorded.len(),
                list(&unrecorded)
            ),
        ));
    }
    out.push(Finding::ok(
        id,
        format!("{matched} stored trade(s) match Binance's history"),
    ));
    if others > 0 {
        out.push(Finding::note(
            id,
            format!(
                "{others} later trade(s) on Binance aren't from this database's orders \
                 (manual, or another bot on the account)"
            ),
        ));
    }
    Ok(out)
}

/// Same trade: side, quantity, price, time, liquidity, and fee (a third
/// asset's by asset and amount only; its value is the books' estimate).
fn same(venue: &Fill, books: &Fill) -> bool {
    let fee = match (&venue.fee, &books.fee) {
        (
            Fee::Other {
                asset: a,
                amount: x,
                ..
            },
            Fee::Other {
                asset: b,
                amount: y,
                ..
            },
        ) => a == b && x == y,
        (a, b) => a == b,
    };
    fee && venue.side == books.side
        && venue.qty == books.qty
        && venue.price == books.price
        && venue.ts == books.ts
        && venue.liquidity == books.liquidity
}

fn describe(f: &Fill) -> String {
    format!(
        "{:?} {} @ {} fee {:?} at {} ({:?})",
        f.side,
        f.qty.get(),
        f.price.get(),
        f.fee,
        f.ts.as_millis(),
        f.liquidity
    )
}

/// The first few ids, and how many more.
fn list(ids: &[i64]) -> String {
    let shown: Vec<String> = ids.iter().take(5).map(|n| n.to_string()).collect();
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
    use crate::audit::tests::{fill, spot as spot_inst};
    use crate::binance::signed::Credentials;
    use crate::binance::signed::fake::{FakeTransport, FixedClock, param};
    use crate::test_db::TempDb;
    use rust_decimal_macros::dec;
    use storage::{AuditLog, HoldingRepository, Ledger, OrderJournal};

    fn client(t: &FakeTransport) -> SignedClient {
        SignedClient::new(
            "x",
            Box::new(t.clone()),
            Credentials::new("k", "s"),
            Box::new(FixedClock(0)),
        )
    }

    /// A spot trade as `myTrades` lists it.
    fn mytrade(id: i64, order: i64, buyer: bool, qty: &str, price: &str, fee: &str) -> String {
        format!(
            r#"{{"id":{id},"orderId":{order},"price":"{price}","qty":"{qty}","commission":"{fee}","commissionAsset":"USDT","time":1,"isBuyer":{buyer},"isMaker":false}}"#
        )
    }

    /// Books: order 11 bought 1 @ 100 (trade 7), order 12 sold 0.4 @ 110
    /// (trade 9). Binance lists 7 and 9 as stored, plus trade 10 of order
    /// 12 the books never recorded and trade 8 of someone else's order 99.
    /// Account: 0.6 BTC free + 0 locked = the books' 0.6 → ok.
    #[tokio::test]
    async fn spot_trades_and_balance() {
        let db = TempDb::new().await;
        let s = &db.store;
        let btc = spot_inst("BTCUSDT", "BTC");
        for (cid, side, venue_id) in [("tb1-o-1", Side::Buy, 11), ("tb1-o-2", Side::Sell, 12)] {
            s.insert_pending(cid, &btc.id, side, bot_core::Timestamp::from_millis(0))
                .await
                .unwrap();
            s.mark_open(cid, venue_id).await.unwrap();
            s.mark_closed(cid).await.unwrap();
        }
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(1), dec!(100), dec!(0.1)),
            &btc,
            "7",
            "tb1-o-1",
        )
        .await
        .unwrap();
        s.record_venue_fill(
            &fill(&btc, Side::Sell, dec!(0.4), dec!(110), dec!(0.044)),
            &btc,
            "9",
            "tb1-o-2",
        )
        .await
        .unwrap();
        let t = FakeTransport::default();
        t.reply(
            200,
            r#"{"balances":[{"asset":"BTC","free":"0.6","locked":"0"},{"asset":"USDT","free":"5","locked":"0"}]}"#,
        );
        t.reply(
            200,
            &format!(
                "[{},{},{},{}]",
                mytrade(7, 11, true, "1", "100", "0.1"),
                mytrade(8, 99, true, "3", "100", "0"),
                mytrade(9, 12, false, "0.4", "110", "0.044"),
                mytrade(10, 12, false, "0.1", "110", "0.011"),
            ),
        );
        let found = spot(
            &client(&t),
            std::slice::from_ref(&btc),
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        let has = |level: Level, text: &str| {
            found
                .iter()
                .any(|f| f.level == level && f.text.contains(text))
        };
        assert!(
            has(Level::Ok, "account holds 0.6 BTC, as the books"),
            "{lines:#?}"
        );
        assert!(has(Level::Ok, "2 stored trade(s) match"), "{lines:#?}");
        assert!(
            has(
                Level::Error,
                "1 trade(s) of the bot's own orders on Binance are missing from the books (ids 10)"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Note,
                "1 later trade(s) on Binance aren't from this database's orders"
            ),
            "{lines:#?}"
        );
        assert_eq!(found.len(), 4, "{lines:#?}");
        let sent = t.sent();
        assert_eq!(sent[1].path, "/api/v3/myTrades");
        assert_eq!(param(&sent[1].query, "fromId"), Some("7"));
        assert_eq!(param(&sent[1].query, "symbol"), Some("BTCUSDT"));
    }

    /// The books hold more than the account (1 > 0.5), a stored trade is
    /// missing from Binance (3), and one differs in price (books 100,
    /// Binance 101).
    #[tokio::test]
    async fn spot_disagreements_are_errors() {
        let db = TempDb::new().await;
        let s = &db.store;
        let btc = spot_inst("BTCUSDT", "BTC");
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(0.5), dec!(100), dec!(0)),
            &btc,
            "3",
            "venue-1",
        )
        .await
        .unwrap();
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(0.5), dec!(100), dec!(0)),
            &btc,
            "4",
            "venue-1",
        )
        .await
        .unwrap();
        let t = FakeTransport::default();
        t.reply(
            200,
            r#"{"balances":[{"asset":"BTC","free":"0.25","locked":"0.25"}]}"#,
        );
        t.reply(
            200,
            &format!("[{}]", mytrade(4, 1, true, "0.5", "101", "0")),
        );
        let found = spot(
            &client(&t),
            std::slice::from_ref(&btc),
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        let has = |level: Level, text: &str| {
            found
                .iter()
                .any(|f| f.level == level && f.text.contains(text))
        };
        assert!(
            has(
                Level::Error,
                "the books hold 1 BTC but the account only 0.5:"
            ),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Error,
                "1 stored trade(s) not in Binance's history (ids 3)"
            ),
            "{lines:#?}"
        );
        assert!(has(Level::Error, "trade 4 differs"), "{lines:#?}");
        assert!(has(Level::Ok, "0 stored trade(s) match"), "{lines:#?}");
    }

    /// USDⓈ-M: books short 2, Binance −2 → ok; trade history read from
    /// `/fapi/v1/userTrades` and matched.
    #[tokio::test]
    async fn usdm_position_and_trades() {
        let db = TempDb::new().await;
        let s = &db.store;
        let perp = Instrument::new(bot_core::InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: bot_core::AssetClass::Perpetual,
            ..(*spot_inst("BTCUSDT", "BTC")).clone()
        })
        .unwrap();
        s.record_venue_fill(
            &fill(&perp, Side::Sell, dec!(2), dec!(100), dec!(0.08)),
            &perp,
            "5",
            "venue-3",
        )
        .await
        .unwrap();
        let t = FakeTransport::default();
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","positionAmt":"-2.000","positionSide":"BOTH"}]"#,
        );
        t.reply(
            200,
            r#"[{"id":5,"orderId":3,"side":"SELL","price":"100","qty":"2","commission":"0.08","commissionAsset":"USDT","time":1,"maker":false,"buyer":false}]"#,
        );
        let found = usdm(
            &client(&t),
            std::slice::from_ref(&perp),
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        assert_eq!(found.len(), 2, "{lines:#?}");
        assert!(found.iter().all(|f| f.level == Level::Ok), "{lines:#?}");
        assert!(
            lines[0].contains("Binance position -2, as the books"),
            "{lines:#?}"
        );
        assert_eq!(t.sent()[1].path, "/fapi/v1/userTrades");
        // Off by one: an error.
        let t = FakeTransport::default();
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","positionAmt":"-1","positionSide":"BOTH"}]"#,
        );
        t.reply(200, "[]");
        let found = usdm(
            &client(&t),
            &[perp],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(found[0].level, Level::Error, "{found:?}");
    }
}
