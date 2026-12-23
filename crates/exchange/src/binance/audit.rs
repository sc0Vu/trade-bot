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
//! A USDⓈ-M stop is journaled under its `algoId` while its trades carry
//! the `actualOrderId` it triggered into: journaled ids no trade carries
//! are read as algo orders (`/fapi/v1/algoOrder`), and a triggered one's
//! order counts as the bot's.
//! A third-asset fee (BNB) is compared by asset and amount: its quote value
//! is the books' own estimate.
//!
//! Journaled orders older than the oldest stored trade (or all, when none
//! is stored) with no stored trade are looked up one by one (`orderId`, at
//! most [`MAX_ORDER_LOOKUPS`]): a fill there would be outside the scan
//! above. USDⓈ-M funding: from the first stored trade on, every stored
//! payment must be in `/fapi/v1/income` (`FUNDING_FEE`) with the same
//! amount, and every payment there must be stored (the bot holds its
//! symbols alone, so all funding on them is its own). Binance serves about
//! three months of income: older stored payments are a note.

use super::broker::trade_id;
use super::signed::{Method, SignedClient};
use crate::ExchangeError;
use crate::audit::Finding;
use bot_core::{Fee, Fill, Instrument, InstrumentId, OrderId, Position, Side, Timestamp};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use storage::{FundingEntry, JournalOrder, LoggedTrade};

/// Most pages of trade history read per instrument (1000 trades each),
/// bounding the request weight of one audit.
pub const MAX_PAGES: usize = 50;

/// Most journaled orders looked up one by one per instrument (weight 5
/// each).
pub const MAX_ORDER_LOOKUPS: usize = 200;

/// How far back Binance serves income history (about three months; a
/// stored payment older than this can't be checked).
const INCOME_KEPT_MS: i64 = 90 * 86_400_000;

/// Spot: what the books hold of each base asset (summed over its pairs)
/// against the account's balance of it (free + locked; the books may hold
/// less: coins the bot didn't buy), then trade history.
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
    // Per base asset: two pairs of one coin (BTCUSDT, BTCFDUSD) draw on
    // one balance. A coin that also quotes another pair can't be checked
    // (the books don't track quote cash; runs refuse such a whitelist).
    let mut assets: Vec<(&bot_core::Asset, Vec<&Instrument>)> = Vec::new();
    for inst in instruments {
        match assets.iter_mut().find(|(a, _)| **a == inst.base) {
            Some((_, v)) => v.push(inst),
            None => assets.push((&inst.base, vec![inst])),
        }
    }
    for (asset, pairs) in assets {
        let held: Decimal = pairs
            .iter()
            .map(|i| holding(holdings, &i.id))
            .sum::<Decimal>()
            .normalize();
        if held.is_zero() {
            continue;
        }
        // One pair: findings carry its id, as before; several: none.
        let id = (pairs.len() == 1).then(|| &pairs[0].id);
        let of = if pairs.len() == 1 {
            String::new()
        } else {
            let ids: Vec<String> = pairs.iter().map(|i| i.id.to_string()).collect();
            format!(" (summed over {})", ids.join(", "))
        };
        if let Some(q) = instruments.iter().find(|i| i.quote == *asset) {
            out.push(Finding::note(
                id,
                format!(
                    "{asset} is also {}'s quote: the books don't track quote cash, so \
                     their {held} {asset}{of} can't be checked against the account",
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
                    "the books hold {held} {asset}{of} but the account only {have}: fills \
                     the books counted didn't happen, or coins left the account outside the bot"
                ),
            )
        } else if held == have {
            Finding::ok(
                id,
                format!("account holds {have} {asset}, as the books{of}"),
            )
        } else {
            Finding::note(
                id,
                format!(
                    "account holds {have} {asset}, the books {held}{of}: the rest isn't the \
                     bot's (bought outside it, or another bot's on this account)"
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
                false,
            )
            .await?,
        );
        out.extend(older_orders(client, inst, trades, orders, "/api/v3/myTrades", false).await?);
    }
    Ok(out)
}

/// USDⓈ-M: each instrument's signed position on Binance against the books
/// (equal: the bot needs its symbols to itself), then trade history and
/// funding (`now` dates the income history's horizon).
pub async fn usdm(
    client: &SignedClient,
    instruments: &[Instrument],
    trades: &[LoggedTrade],
    holdings: &[Position],
    orders: &[JournalOrder],
    funding: &[FundingEntry],
    now: Timestamp,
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
                true,
            )
            .await?,
        );
        out.extend(older_orders(client, inst, trades, orders, "/fapi/v1/userTrades", true).await?);
        out.extend(income(client, inst, trades, funding, now).await?);
    }
    Ok(out)
}

/// Journaled orders the trade scan can't reach (module docs), looked up by
/// `orderId` at `path`: any trade found is missing from the books. With
/// `algo` (USDⓈ-M), a row's id may be a stop's `algoId`: it is read as an
/// algo order first ([`super::usdm_live::algo_by_id`]); a triggered one's
/// trades are looked up under its `actualOrderId`, an untriggered one has
/// none.
async fn older_orders(
    client: &SignedClient,
    inst: &Instrument,
    trades: &[LoggedTrade],
    orders: &[JournalOrder],
    path: &str,
    algo: bool,
) -> Result<Vec<Finding>, ExchangeError> {
    let id = Some(&inst.id);
    let mine: Vec<&LoggedTrade> = trades
        .iter()
        .filter(|t| t.fill.instrument == inst.id && t.venue_trade_id.is_some())
        .collect();
    let first = mine.iter().map(|t| t.fill.ts).min();
    let with_trades: HashSet<&str> = mine
        .iter()
        .filter_map(|t| t.client_order_id.as_deref())
        .collect();
    let candidates: Vec<(&JournalOrder, i64)> = orders
        .iter()
        .filter(|o| o.instrument == inst.id)
        .filter(|o| !with_trades.contains(o.client_order_id.as_str()))
        .filter(|o| first.is_none_or(|f| o.created_at <= f))
        .filter_map(|o| o.venue_order_id.map(|v| (o, v)))
        .collect();
    let mut out = Vec::new();
    if candidates.is_empty() {
        return Ok(out);
    }
    let mut missing = Vec::new();
    for (o, venue_id) in candidates.iter().take(MAX_ORDER_LOOKUPS) {
        let mut venue_id = *venue_id;
        if algo
            && let Some(a) =
                super::usdm_live::algo_by_id(client, venue_id, &o.client_order_id).await?
        {
            match super::usdm_live::actual_order_id(&a)? {
                Some(actual) => venue_id = actual,
                None => continue, // never triggered: no trades
            }
        }
        let rows = client
            .signed(
                Method::Get,
                path,
                &[
                    ("symbol", inst.id.symbol().to_string()),
                    ("orderId", venue_id.to_string()),
                ],
            )
            .await?;
        let n = rows
            .as_array()
            .ok_or_else(|| ExchangeError::Decode(format!("{path} reply")))?
            .len();
        if n > 0 {
            missing.push(format!("{} ({n})", o.client_order_id));
        }
    }
    let looked = candidates.len().min(MAX_ORDER_LOOKUPS);
    if missing.is_empty() {
        out.push(Finding::ok(
            id,
            format!("{looked} older journaled order(s) without stored trades have none on Binance"),
        ));
    } else {
        out.push(Finding::error(
            id,
            format!(
                "journaled order(s) with trades on Binance the books lack: {}",
                missing.join(", ")
            ),
        ));
    }
    if candidates.len() > MAX_ORDER_LOOKUPS {
        out.push(Finding::note(
            id,
            format!(
                "{} more older journaled order(s) not looked up",
                candidates.len() - MAX_ORDER_LOOKUPS
            ),
        ));
    }
    Ok(out)
}

/// Stored funding of `inst` against Binance's income history (module
/// docs).
async fn income(
    client: &SignedClient,
    inst: &Instrument,
    trades: &[LoggedTrade],
    funding: &[FundingEntry],
    now: Timestamp,
) -> Result<Vec<Finding>, ExchangeError> {
    let id = Some(&inst.id);
    let stored: Vec<&FundingEntry> = funding.iter().filter(|f| f.instrument == inst.id).collect();
    let first_trade = trades
        .iter()
        .filter(|t| t.fill.instrument == inst.id)
        .map(|t| t.fill.ts)
        .min();
    let first = stored.iter().map(|f| f.ts).chain(first_trade).min();
    let Some(first) = first else {
        return Ok(Vec::new()); // never traded, never funded: nothing ours
    };
    let horizon = now.as_millis() - INCOME_KEPT_MS;
    let mut venue: HashMap<String, (Decimal, i64)> = HashMap::new();
    let from = first.as_millis().max(horizon);
    // How far each income type was read (all of it unless MAX_PAGES hit).
    let mut start = i64::MAX;
    let mut out = Vec::new();
    for (kind, prefix) in super::usdm_live::funding_income(client.base()) {
        let mut at = from;
        for page in 1..=MAX_PAGES {
            let rows = client
                .signed(
                    Method::Get,
                    "/fapi/v1/income",
                    &[
                        ("symbol", inst.id.symbol().to_string()),
                        ("incomeType", (*kind).to_owned()),
                        ("startTime", at.to_string()),
                        ("limit", "1000".to_owned()),
                    ],
                )
                .await?;
            let rows = rows
                .as_array()
                .ok_or_else(|| ExchangeError::Decode("income".into()))?;
            for r in rows {
                let tran = r["tranId"]
                    .as_i64()
                    .ok_or_else(|| ExchangeError::Decode("income tranId".into()))?;
                let time = r["time"]
                    .as_i64()
                    .ok_or_else(|| ExchangeError::Decode("income time".into()))?;
                venue.insert(
                    format!("{prefix}{tran}"),
                    (dec(&r["income"], "income amount")?, time),
                );
                at = at.max(time + 1);
            }
            if rows.len() < 1000 {
                at = i64::MAX;
                break;
            }
            if page == MAX_PAGES {
                out.push(Finding::note(
                    id,
                    format!("stopped reading {kind} after {} payments", venue.len()),
                ));
            }
        }
        start = start.min(at);
    }
    let mut matched = 0;
    let mut too_old = 0;
    for f in &stored {
        match venue.get(&f.venue_id) {
            Some((amount, _)) if *amount == f.amount.get() => matched += 1,
            Some((amount, _)) => out.push(Finding::error(
                id,
                format!(
                    "funding {}: books {}, Binance {}",
                    f.venue_id,
                    f.amount.get().normalize(),
                    amount.normalize()
                ),
            )),
            None if f.ts.as_millis() < horizon => too_old += 1,
            None if f.ts.as_millis() < start => out.push(Finding::error(
                id,
                format!(
                    "funding {} ({}) stored but not in Binance's income history",
                    f.venue_id,
                    f.amount.get().normalize()
                ),
            )),
            None => {} // past what was read (stopped at MAX_PAGES)
        }
    }
    let stored_ids: HashSet<&str> = stored.iter().map(|f| f.venue_id.as_str()).collect();
    let mut unrecorded: Vec<(i64, Decimal)> = venue
        .iter()
        .filter(|(tran, _)| !stored_ids.contains(tran.as_str()))
        .map(|(_, (amount, time))| (*time, *amount))
        .collect();
    unrecorded.sort_unstable();
    if !unrecorded.is_empty() {
        let total: Decimal = unrecorded.iter().map(|(_, a)| *a).sum();
        out.push(Finding::error(
            id,
            format!(
                "{} funding payment(s) on Binance missing from the books (total {}): the bot \
                 was down longer than its 7-day look-back, or another position on this symbol",
                unrecorded.len(),
                total.normalize()
            ),
        ));
    }
    if too_old > 0 {
        out.push(Finding::note(
            id,
            format!("{too_old} stored funding payment(s) older than Binance's income history"),
        ));
    }
    out.push(Finding::ok(
        id,
        format!("{matched} stored funding payment(s) match Binance's income history"),
    ));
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
/// With `algo` (USDⓈ-M), a journaled id no scanned trade carries may be a
/// stop's `algoId`, while its trades carry the `actualOrderId`: each such
/// row created since the oldest stored trade (at most
/// [`MAX_ORDER_LOOKUPS`]) is read as an algo order, and a triggered one's
/// order counts as ours.
async fn history(
    client: &SignedClient,
    inst: &Instrument,
    trades: &[LoggedTrade],
    orders: &[JournalOrder],
    path: &str,
    to_fill: impl Fn(&Value, &OrderId) -> Result<Fill, ExchangeError>,
    algo: bool,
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

    if algo {
        let traded: HashSet<i64> = venue
            .values()
            .filter_map(|t| t["orderId"].as_i64())
            .collect();
        let first = stored.iter().map(|(_, t)| t.fill.ts).min();
        let unseen: Vec<(&JournalOrder, i64)> = orders
            .iter()
            .filter(|o| o.instrument == inst.id)
            .filter(|o| first.is_none_or(|f| o.created_at >= f))
            .filter_map(|o| o.venue_order_id.map(|v| (o, v)))
            .filter(|(_, v)| !traded.contains(v))
            .collect();
        for (o, v) in unseen.iter().take(MAX_ORDER_LOOKUPS) {
            if let Some(a) = super::usdm_live::algo_by_id(client, *v, &o.client_order_id).await?
                && let Some(actual) = super::usdm_live::actual_order_id(&a)?
            {
                ours.insert(actual);
            }
        }
        if unseen.len() > MAX_ORDER_LOOKUPS {
            out.push(Finding::note(
                id,
                format!(
                    "{} journaled order(s) without trades not read as stops",
                    unseen.len() - MAX_ORDER_LOOKUPS
                ),
            ));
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
pub(crate) fn same(venue: &Fill, books: &Fill) -> bool {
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

pub(crate) fn describe(f: &Fill) -> String {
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
    /// BTCUSDT and BTCFDUSD hold 0.5 BTC each: checked as 1 BTC against
    /// the one balance (0.6 → error; each alone would pass). With ETHBTC
    /// also whitelisted, BTC is a quote too: a note, no comparison.
    #[tokio::test]
    async fn spot_balances_are_checked_per_asset() {
        let pos = |i: &Instrument, q| {
            Position::from_parts(
                i.id.clone(),
                bot_core::Qty::new(q),
                bot_core::Notional::new(dec!(50)),
                bot_core::Notional::ZERO,
            )
            .unwrap()
        };
        let quoted = |symbol: &str, base: &str, quote: &str| {
            Instrument::new(bot_core::InstrumentSpec {
                id: format!("binance:{symbol}").parse().unwrap(),
                base: bot_core::Asset::new(base).unwrap(),
                quote: bot_core::Asset::new(quote).unwrap(),
                ..spot_inst("BTCUSDT", "BTC").into()
            })
            .unwrap()
        };
        let usdt = spot_inst("BTCUSDT", "BTC");
        let fdusd = quoted("BTCFDUSD", "BTC", "FDUSD");
        let holdings = [pos(&usdt, dec!(0.5)), pos(&fdusd, dec!(0.5))];
        let balance = r#"{"balances":[{"asset":"BTC","free":"0.1","locked":"0.5"}]}"#;
        let t = FakeTransport::default();
        t.reply(200, balance);
        let found = spot(
            &client(&t),
            &[usdt.clone(), fdusd.clone()],
            &[],
            &holdings,
            &[],
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        assert!(
            found.iter().any(|f| f.level == Level::Error
                && f.instrument.is_none()
                && f.text.contains(
                    "the books hold 1 BTC (summed over binance:BTCUSDT, binance:BTCFDUSD) \
                     but the account only 0.6:"
                )),
            "{lines:#?}"
        );
        let t = FakeTransport::default();
        t.reply(200, balance);
        let ethbtc = quoted("ETHBTC", "ETH", "BTC");
        let found = spot(&client(&t), &[usdt, fdusd, ethbtc], &[], &holdings, &[])
            .await
            .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        assert!(found.iter().all(|f| f.level != Level::Error), "{lines:#?}");
        assert!(
            found
                .iter()
                .any(|f| f.level == Level::Note
                    && f.text.contains("BTC is also binance:ETHBTC's quote")),
            "{lines:#?}"
        );
    }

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
        t.reply(200, "[]"); // income: no funding yet
        t.reply(200, "[]"); // nor special funding
        let found = usdm(
            &client(&t),
            std::slice::from_ref(&perp),
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
            &[],
            Timestamp::from_millis(1000),
        )
        .await
        .unwrap();
        let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
        assert_eq!(found.len(), 3, "{lines:#?}");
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
        t.reply(200, "[]");
        t.reply(200, "[]"); // special funding
        let found = usdm(
            &client(&t),
            &[perp],
            &s.all_trades().await.unwrap(),
            &s.list_holdings().await.unwrap(),
            &s.all_orders().await.unwrap(),
            &[],
            Timestamp::from_millis(1000),
        )
        .await
        .unwrap();
        assert_eq!(found[0].level, Level::Error, "{found:?}");
    }

    fn perp() -> Instrument {
        Instrument::new(bot_core::InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: bot_core::AssetClass::Perpetual,
            ..(*spot_inst("BTCUSDT", "BTC")).clone()
        })
        .unwrap()
    }

    /// A futures trade row: `id`, of order `order`, sell 1 @ 100, at ts 1.
    fn ftrade(id: i64, order: i64) -> String {
        format!(
            r#"{{"id":{id},"orderId":{order},"side":"SELL","price":"100","qty":"1","commission":"0.04","commissionAsset":"USDT","time":1,"maker":false,"buyer":false}}"#
        )
    }

    /// USDⓈ-M stops: the journal holds a stop's algoId (7), its trades
    /// carry the order it triggered into (555). Stored: trade 5 (an
    /// adopted order 3, ts 1). Stop row created at 2 (inside the scan):
    /// Binance's trade 6 of order 555 is the bot's own, missing from the
    /// books → error, not "someone else's". Stop row created at 0 (older
    /// than the scan) without stored trades: read by algoId, its trades
    /// looked up under 555 → found → error.
    #[tokio::test]
    async fn usdm_stop_trades_are_matched_through_their_algo_order() {
        let perp = perp();
        for (created, scan_sees_it) in [(2, true), (0, false)] {
            let db = TempDb::new().await;
            let s = &db.store;
            s.record_venue_fill(
                &fill(&perp, Side::Sell, dec!(1), dec!(100), dec!(0.04)),
                &perp,
                "5",
                "venue-3",
            )
            .await
            .unwrap();
            s.insert_pending(
                "tb1-o-2",
                &perp.id,
                Side::Sell,
                Timestamp::from_millis(created),
            )
            .await
            .unwrap();
            s.mark_open("tb1-o-2", 7).await.unwrap();
            s.mark_closed("tb1-o-2").await.unwrap();
            let algo = r#"{"algoId":7,"clientAlgoId":"tb1-o-2","algoStatus":"FINISHED","actualOrderId":"555"}"#;
            let t = FakeTransport::default();
            t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"-1"}]"#);
            if scan_sees_it {
                t.reply(200, &format!("[{},{}]", ftrade(5, 3), ftrade(6, 555)));
                t.reply(200, algo);
            } else {
                t.reply(200, &format!("[{}]", ftrade(5, 3)));
                t.reply(200, algo);
                t.reply(200, &format!("[{}]", ftrade(4, 555)));
            }
            t.reply(200, "[]"); // income
            t.reply(200, "[]"); // special funding
            let found = usdm(
                &client(&t),
                std::slice::from_ref(&perp),
                &s.all_trades().await.unwrap(),
                &s.list_holdings().await.unwrap(),
                &s.all_orders().await.unwrap(),
                &[],
                Timestamp::from_millis(1000),
            )
            .await
            .unwrap();
            let lines: Vec<String> = found.iter().map(|f| f.to_string()).collect();
            let sent = t.sent();
            assert_eq!(
                (sent[2].path.as_str(), param(&sent[2].query, "algoId")),
                ("/fapi/v1/algoOrder", Some("7")),
                "{created}"
            );
            if scan_sees_it {
                assert!(
                    found.iter().any(|f| f.level == Level::Error
                        && f.text.contains("1 trade(s) of the bot's own orders")
                        && f.text.contains("(ids 6)")),
                    "{lines:#?}"
                );
            } else {
                assert_eq!(param(&sent[3].query, "orderId"), Some("555"));
                assert!(
                    found.iter().any(|f| f.level == Level::Error
                        && f.text.contains("the books lack: tb1-o-2 (1)")),
                    "{lines:#?}"
                );
            }
        }
    }

    /// Journal: o-1 (Binance 11, created 0) and o-3 (13, created 5) have no
    /// stored trade; o-2 (12) has trade 7 at ts 1. The scan from trade 7
    /// can't see o-1's trades (older), so o-1 is looked up by orderId and
    /// has one → error; o-3 is newer than trade 7, the scan covers it, no
    /// lookup.
    #[tokio::test]
    async fn orders_older_than_the_scan_are_looked_up() {
        let db = TempDb::new().await;
        let s = &db.store;
        let btc = spot_inst("BTCUSDT", "BTC");
        for (cid, venue_id, at) in [("tb1-o-1", 11, 0), ("tb1-o-2", 12, 0), ("tb1-o-3", 13, 5)] {
            s.insert_pending(cid, &btc.id, Side::Buy, Timestamp::from_millis(at))
                .await
                .unwrap();
            s.mark_open(cid, venue_id).await.unwrap();
            s.mark_closed(cid).await.unwrap();
        }
        s.record_venue_fill(
            &fill(&btc, Side::Buy, dec!(1), dec!(100), dec!(0.1)),
            &btc,
            "7",
            "tb1-o-2",
        )
        .await
        .unwrap();
        let t = FakeTransport::default();
        t.reply(
            200,
            r#"{"balances":[{"asset":"BTC","free":"1","locked":"0"}]}"#,
        );
        t.reply(
            200,
            &format!("[{}]", mytrade(7, 12, true, "1", "100", "0.1")),
        );
        t.reply(
            200,
            &format!("[{}]", mytrade(3, 11, true, "0.5", "90", "0")),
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
        assert!(
            found.iter().any(|f| f.level == Level::Error
                && f.text
                    .contains("trades on Binance the books lack: tb1-o-1 (1)")),
            "{lines:#?}"
        );
        let sent = t.sent();
        assert_eq!(sent.len(), 3, "o-3 not looked up");
        assert_eq!(param(&sent[2].query, "orderId"), Some("11"));
    }

    /// Income history from the horizon (now − 90 days = 864,000,000 ms;
    /// the first trade is older): stored 501 (+6.1) matches, stored 502
    /// (−1) differs from Binance's −2, Binance's 503 (+0.5) isn't stored,
    /// stored 400 is older than the horizon (note).
    #[tokio::test]
    async fn funding_against_income() {
        let perp = Instrument::new(bot_core::InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: bot_core::AssetClass::Perpetual,
            ..(*spot_inst("BTCUSDT", "BTC")).clone()
        })
        .unwrap();
        let db = TempDb::new().await;
        db.store
            .record_venue_fill(
                &fill(&perp, Side::Sell, dec!(1), dec!(100), dec!(0)),
                &perp,
                "5",
                "venue-3",
            )
            .await
            .unwrap();
        let trades = db.store.all_trades().await.unwrap();
        let paid = |tran: &str, amount, ts| FundingEntry {
            instrument: perp.id.clone(),
            venue_id: tran.into(),
            amount: bot_core::Notional::new(amount),
            ts: Timestamp::from_millis(ts),
        };
        let funding = [
            paid("400", dec!(0.3), 1000),
            paid("501", dec!(6.1), 900_000_000),
            paid("502", dec!(-1), 900_000_100),
            // An off-schedule settlement, its own id space.
            paid("special-7", dec!(-0.25), 900_000_300),
        ];
        let t = FakeTransport::default();
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","incomeType":"FUNDING_FEE","income":"6.10000000","asset":"USDT","time":900000000,"tranId":501},
                {"symbol":"BTCUSDT","incomeType":"FUNDING_FEE","income":"-2","asset":"USDT","time":900000100,"tranId":502},
                {"symbol":"BTCUSDT","incomeType":"FUNDING_FEE","income":"0.5","asset":"USDT","time":900000200,"tranId":503}]"#,
        );
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","incomeType":"SPECIAL_FUNDING_FEE","income":"-0.25","asset":"USDT","time":900000300,"tranId":7}]"#,
        );
        let found = income(
            &client(&t),
            &perp,
            &trades,
            &funding,
            Timestamp::from_millis(100 * 86_400_000),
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
            has(Level::Error, "funding 502: books -1, Binance -2"),
            "{lines:#?}"
        );
        assert!(
            has(
                Level::Error,
                "1 funding payment(s) on Binance missing from the books (total 0.5)"
            ),
            "{lines:#?}"
        );
        assert!(
            has(Level::Note, "1 stored funding payment(s) older than"),
            "{lines:#?}"
        );
        assert!(
            has(Level::Ok, "2 stored funding payment(s) match"),
            "{lines:#?}"
        );
        assert_eq!(found.len(), 4, "{lines:#?}");
        let q = &t.sent()[0].query;
        assert_eq!(param(q, "startTime"), Some("864000000"));
        assert_eq!(param(q, "incomeType"), Some("FUNDING_FEE"));
        let q = &t.sent()[1].query;
        assert_eq!(param(q, "incomeType"), Some("SPECIAL_FUNDING_FEE"));
        assert_eq!(param(q, "startTime"), Some("864000000"));
    }
}
