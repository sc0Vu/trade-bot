//! Bringing the books back in line with OKX, at startup (before trading)
//! and at exit: the rules of [`crate::binance::reconcile`] on OKX's API.
//!
//! Every order the journal hasn't closed is looked up (by `ordId`, or by
//! `clOrdId` when the submit's reply was lost), cancelled if still
//! working, waited on until OKX reports it ended with its fills adding up
//! to `accFillSz`, and its fills recorded idempotently. OKX forgets a
//! cancelled order without fills after 2 hours (51603): with an `ordId`
//! that is read as ended, and whatever fills OKX lists for it (3 months
//! back) are recorded; without one, at startup, as never placed (as
//! Binance's `-2013`), at exit left pending (the submit may still land).
//!
//! A stop's row (its client id from [`super::broker::stop_client_id`]) is
//! read as an algo order first (`GET /trade/order-algo`, by `algoId`, or by
//! `algoClOrdId` when the reply was lost): untriggered → cancelled
//! (`cancel-algos`) and read again until it ends or triggers; ended
//! untriggered → closed without fills; triggered → the order it placed is
//! settled like any other. An algo order OKX doesn't know (51603) is
//! handled as an unknown order is (assumed: the docs list no algo-specific
//! code).
//!
//! Startup also refuses orphans (open orders, and pending algo orders,
//! with this bot's `tb` prefix the books don't know) unless told to cancel
//! them, and checks that the books hold no more of a coin than the
//! account (`cashBal`).

use super::broker::{
    AlgoState, NO_SUCH_ORDER, algo_id, algo_state, cancel_algo, inst_id, is_stop_client_id,
    order_fills, order_status, parse_algo, parse_status, to_fill, trade_id,
};
use super::signed::OkxSignedClient;
use crate::binance::CLIENT_ID_PREFIX;
use crate::binance::reconcile::{Orphans, Phase, Reconciled, never_placed_closes};
use crate::{Books, ExchangeError};
use bot_core::{Instrument, InstrumentId, OrderId, Qty};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use storage::JournalOrder;

/// OKX: cancel refused because the order already ended (or is unknown).
const CANCEL_ENDED: i64 = 51400;
/// OKX: cancel refused because a cancel is already under way.
const CANCEL_UNDER_WAY: i64 = 51410;
/// OKX: algo cancel refused because it already triggered.
const ALGO_TRIGGERED: i64 = 51416;
/// Status polls per order before giving up on it settling.
const ATTEMPTS: u32 = 10;
/// Wait between polls while OKX catches up.
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Reconciles the books with OKX for `instruments`, which must cover every
/// instrument with an unfinished journal order. Any failure stops the run.
pub async fn reconcile(
    client: &OkxSignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
    phase: Phase,
) -> Result<Reconciled, ExchangeError> {
    reconcile_with(client, instruments, books, phase, RETRY_DELAY).await
}

pub(crate) async fn reconcile_with(
    client: &OkxSignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
    phase: Phase,
    retry_delay: Duration,
) -> Result<Reconciled, ExchangeError> {
    if let Phase::Startup(_) = phase {
        crate::binance::reconcile::check_assets(instruments)?;
    }
    let by_id: HashMap<&InstrumentId, &Instrument> =
        instruments.iter().map(|i| (&i.id, i)).collect();
    let mut done = Reconciled::default();
    for order in books.unfinished_orders().await? {
        let inst = by_id
            .get(&order.instrument)
            .ok_or_else(|| ExchangeError::UnknownInstrument(order.instrument.clone()))?;
        let Some(fills) = close_out(client, inst, books, &order, phase, retry_delay).await? else {
            continue;
        };
        done.fills_recovered += fills.len();
        done.fills.extend(fills);
        done.orders_closed += 1;
    }
    let label = match phase {
        Phase::Startup(_) => "startup",
        Phase::Exit => "exit",
    };
    metrics::counter!(crate::metrics::RECONCILE_ORDERS, "phase" => label)
        .increment(done.orders_closed as u64);
    metrics::counter!(crate::metrics::RECONCILE_FILLS, "phase" => label)
        .increment(done.fills_recovered as u64);
    if let Phase::Startup(orphans) = phase {
        unknown_open_orders(client, instruments, orphans).await?;
        check_balances(client, instruments, books).await?;
    }
    Ok(done)
}

/// Settles one journal order; its recovered fills, or `None` when the row
/// is left for the next startup.
async fn close_out(
    client: &OkxSignedClient,
    inst: &Instrument,
    books: &dyn Books,
    order: &JournalOrder,
    phase: Phase,
    retry_delay: Duration,
) -> Result<Option<Vec<bot_core::Fill>>, ExchangeError> {
    let order_id = OrderId::new(order.client_order_id.as_str())
        .map_err(|e| ExchangeError::Decode(format!("journaled client id: {e}")))?;
    let first = if is_stop_client_id(&order.client_order_id) {
        let lookup = match order.venue_order_id {
            Some(id) => ("algoId", id.to_string()),
            None => ("algoClOrdId", order.client_order_id.clone()),
        };
        match settle_algo(client, inst, order, lookup, retry_delay).await {
            // Triggered: settle the order it placed, as any other.
            Ok(Some(placed)) => client
                .get(
                    "/api/v5/trade/order",
                    &[("instId", inst_id(inst)), ("ordId", placed.to_string())],
                )
                .await
                .map_err(|e| (e, Some(placed))),
            // Ended untriggered: nothing filled.
            Ok(None) => {
                books.mark_closed(&order.client_order_id).await?;
                return Ok(Some(Vec::new()));
            }
            // Placed (its algoId journaled) and OKX doesn't know it: the
            // order it may have placed can't be found from here.
            Err(ExchangeError::Venue {
                code: NO_SUCH_ORDER,
                ..
            }) if order.venue_order_id.is_some() => {
                tracing::warn!(
                    client_order_id = %order.client_order_id,
                    "OKX no longer knows this stop; closed without fills (check the account's \
                     fills if it may have triggered)"
                );
                books.mark_closed(&order.client_order_id).await?;
                return Ok(Some(Vec::new()));
            }
            Err(e) => Err((e, None)),
        }
    } else {
        let lookup = match order.venue_order_id {
            Some(id) => ("ordId", id.to_string()),
            None => ("clOrdId", order.client_order_id.clone()),
        };
        client
            .get("/api/v5/trade/order", &[("instId", inst_id(inst)), lookup])
            .await
            .map_err(|e| (e, order.venue_order_id))
    };
    let status = match first {
        Err((
            ExchangeError::Venue {
                code: NO_SUCH_ORDER,
                ..
            },
            known,
        )) => match known {
            None if !never_placed_closes(phase) => {
                tracing::warn!(
                    client_order_id = %order.client_order_id,
                    "submit unanswered and not on OKX yet; left for the next startup"
                );
                return Ok(None);
            }
            None => {
                books.mark_closed(&order.client_order_id).await?;
                return Ok(Some(Vec::new()));
            }
            // Placed, and forgotten: ended. Its fills, if any, are listed.
            Some(venue_id) => {
                let fills = record(client, inst, books, order, &order_id, venue_id).await?;
                books.mark_closed(&order.client_order_id).await?;
                return Ok(Some(fills.0));
            }
        },
        Err((e, _)) => return Err(e),
        Ok(data) => parse_status(&data)?,
    };
    let venue_id = status.venue_id;
    if !status.ended {
        match client
            .post_one(
                "/api/v5/trade/cancel-order",
                &json!({ "instId": inst_id(inst), "ordId": venue_id.to_string() }),
            )
            .await
        {
            Ok(_)
            | Err(ExchangeError::Venue {
                code: CANCEL_ENDED | CANCEL_UNDER_WAY,
                ..
            }) => {}
            Err(e) => return Err(e),
        }
    }
    let mut recovered = Vec::new();
    let mut status = status;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry_delay).await;
            status = order_status(client, inst, venue_id).await?;
        }
        let (fills, seen) = record(client, inst, books, order, &order_id, venue_id).await?;
        recovered.extend(fills);
        if status.ended && seen == status.filled {
            books.mark_closed(&order.client_order_id).await?;
            return Ok(Some(recovered));
        }
    }
    Err(ExchangeError::Decode(format!(
        "order {} did not settle on OKX; check the account before restarting",
        order.client_order_id
    )))
}

/// Brings stop `order`'s algo order (looked up `by` algoId or algoClOrdId)
/// to an end: cancelled while untriggered, then read until it ended
/// (`None`) or triggered (`Some(ordId)` of the order it placed).
async fn settle_algo(
    client: &OkxSignedClient,
    inst: &Instrument,
    order: &JournalOrder,
    by: (&str, String),
    retry_delay: Duration,
) -> Result<Option<i64>, ExchangeError> {
    let data = client.get("/api/v5/trade/order-algo", &[by]).await?;
    // Read by algoId from here on, whichever way it was found.
    let algo = data
        .as_array()
        .and_then(|a| a.first())
        .map(algo_id)
        .ok_or_else(|| ExchangeError::Decode("algo order details: no order".into()))??;
    let mut state = parse_algo(&data)?;
    if state == AlgoState::Working {
        match cancel_algo(client, inst, algo).await {
            Ok(())
            | Err(ExchangeError::Venue {
                code: CANCEL_ENDED | CANCEL_UNDER_WAY | ALGO_TRIGGERED,
                ..
            }) => {}
            Err(e) => return Err(e),
        }
    }
    for attempt in 0..=ATTEMPTS {
        match state {
            AlgoState::Triggered(id) => return Ok(Some(id)),
            AlgoState::Ended { .. } => return Ok(None),
            AlgoState::Working if attempt < ATTEMPTS => {
                tokio::time::sleep(retry_delay).await;
                state = algo_state(client, ("algoId", algo.to_string())).await?;
            }
            AlgoState::Working => break,
        }
    }
    Err(ExchangeError::Decode(format!(
        "stop {} did not end on OKX after a cancel; check the account before restarting",
        order.client_order_id
    )))
}

/// Records every fill OKX lists for `venue_id` (idempotently): the ones
/// new to the books, and the base units of all of them.
async fn record(
    client: &OkxSignedClient,
    inst: &Instrument,
    books: &dyn Books,
    order: &JournalOrder,
    order_id: &OrderId,
    venue_id: i64,
) -> Result<(Vec<bot_core::Fill>, Decimal), ExchangeError> {
    let rows = order_fills(client, inst, venue_id, order.created_at).await?;
    let mut new = Vec::new();
    let mut seen = Qty::ZERO;
    let mut handled = HashSet::new();
    for r in &rows {
        let tid = trade_id(r)?;
        if !handled.insert(tid.clone()) {
            continue;
        }
        let fill = to_fill(inst, order_id, order.side, r)?;
        seen += fill.qty;
        if books
            .record_venue_fill(&fill, inst, &tid, &order.client_order_id)
            .await?
            .is_some()
        {
            new.push(fill);
        }
    }
    Ok((new, seen.get()))
}

/// Open orders and pending stops (algo orders, `ordType` `conditional`:
/// the kind this bot places) on a traded pair the books don't know: this
/// bot's (`tb` prefix) refused or cancelled as `orphans` says, anyone
/// else's logged.
async fn unknown_open_orders(
    client: &OkxSignedClient,
    instruments: &[Instrument],
    orphans: Orphans,
) -> Result<(), ExchangeError> {
    let mut unknown = Vec::new();
    for inst in instruments {
        let open = client
            .get(
                "/api/v5/trade/orders-pending",
                &[("instType", "SPOT".to_owned()), ("instId", inst_id(inst))],
            )
            .await?;
        let algos = client
            .get(
                "/api/v5/trade/orders-algo-pending",
                &[
                    ("ordType", "conditional".to_owned()),
                    ("instType", "SPOT".to_owned()),
                    ("instId", inst_id(inst)),
                ],
            )
            .await?;
        let list = |v: &serde_json::Value, what: &str| {
            v.as_array()
                .cloned()
                .ok_or_else(|| ExchangeError::Decode(what.into()))
        };
        let regular = list(&open, "orders-pending")?
            .into_iter()
            .map(|o| (o["clOrdId"].as_str().unwrap_or("?").to_owned(), o, false));
        let stops = list(&algos, "orders-algo-pending")?
            .into_iter()
            .map(|o| (o["algoClOrdId"].as_str().unwrap_or("?").to_owned(), o, true));
        for (cid, o, stop) in regular.chain(stops) {
            if !cid.starts_with(CLIENT_ID_PREFIX) {
                tracing::warn!(
                    instrument = %inst.id,
                    client_order_id = %cid,
                    "open order not placed by this bot; its fills are not counted"
                );
            } else if orphans == Orphans::Cancel {
                let cancelled = if stop {
                    cancel_algo(client, inst, algo_id(&o)?).await
                } else {
                    let ord = o["ordId"].as_str().unwrap_or_default().to_owned();
                    client
                        .post_one(
                            "/api/v5/trade/cancel-order",
                            &json!({ "instId": inst_id(inst), "ordId": ord }),
                        )
                        .await
                        .map(|_| ())
                };
                match cancelled {
                    Ok(())
                    | Err(ExchangeError::Venue {
                        code: CANCEL_ENDED | CANCEL_UNDER_WAY | ALGO_TRIGGERED,
                        ..
                    }) => {}
                    Err(e) => return Err(e),
                }
                tracing::warn!(
                    instrument = %inst.id,
                    client_order_id = %cid,
                    "cancelled an order this bot placed under another database; its fills \
                     are not in the books"
                );
            } else {
                unknown.push(format!("{} {cid}", inst.id));
            }
        }
    }
    if unknown.is_empty() {
        return Ok(());
    }
    if let Some(i) = instruments.first() {
        crate::metrics::mismatch(i.id.venue(), "orphan");
    }
    Err(ExchangeError::Decode(format!(
        "open orders placed by this bot but missing from this database: {}; was it run with \
         another db.url? Use that database, or cancel them (by hand or with run \
         --cancel-orphans) and start without their fills",
        unknown.join(", ")
    )))
}

/// Each currency's `cashBal` (`GET /api/v5/account/balance?ccy=`), for
/// `ccys` (at most 20 per request, docs); a currency OKX leaves out holds
/// nothing (it omits currencies with zero cash and equity).
pub(super) async fn cash_balances(
    client: &OkxSignedClient,
    ccys: &[&str],
) -> Result<HashMap<String, Decimal>, ExchangeError> {
    let mut out = HashMap::new();
    for chunk in ccys.chunks(20) {
        let data = client
            .get("/api/v5/account/balance", &[("ccy", chunk.join(","))])
            .await?;
        let details = data
            .as_array()
            .and_then(|a| a.first())
            .and_then(|a| a["details"].as_array())
            .ok_or_else(|| ExchangeError::Decode("account balance details".into()))?;
        for d in details {
            let ccy = d["ccy"]
                .as_str()
                .ok_or_else(|| ExchangeError::Decode("balance ccy".into()))?;
            let cash = d["cashBal"]
                .as_str()
                .ok_or_else(|| ExchangeError::Decode("balance cashBal".into()))?;
            *out.entry(ccy.to_owned()).or_default() += super::public::dec(cash, "cashBal")?;
        }
    }
    Ok(out)
}

/// Every currency's `cashBal` (`GET /api/v5/account/balance`, no `ccy`:
/// all the account holds), for `[limits] account_max`.
pub(super) async fn all_cash_balances(
    client: &OkxSignedClient,
) -> Result<HashMap<String, Decimal>, ExchangeError> {
    let data = client.get("/api/v5/account/balance", &[]).await?;
    let details = data
        .as_array()
        .and_then(|a| a.first())
        .and_then(|a| a["details"].as_array())
        .ok_or_else(|| ExchangeError::Decode("account balance details".into()))?;
    let mut out = HashMap::new();
    for d in details {
        let ccy = d["ccy"]
            .as_str()
            .ok_or_else(|| ExchangeError::Decode("balance ccy".into()))?;
        let cash = d["cashBal"]
            .as_str()
            .ok_or_else(|| ExchangeError::Decode("balance cashBal".into()))?;
        *out.entry(ccy.to_owned()).or_default() += super::public::dec(cash, "cashBal")?;
    }
    Ok(out)
}

/// The books may hold less of a coin than the account (coins the bot never
/// bought), never more (fills that didn't happen, or coins moved outside
/// the bot). Holdings of one coin's pairs are summed first.
pub async fn check_balances(
    client: &OkxSignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
) -> Result<(), ExchangeError> {
    let mut held: Vec<(&str, Decimal)> = Vec::new();
    for inst in instruments {
        let Some(h) = books.get_holding(&inst.id).await? else {
            continue;
        };
        match held.iter_mut().find(|(a, _)| *a == inst.base.as_str()) {
            Some((_, q)) => *q += h.qty().get(),
            None => held.push((inst.base.as_str(), h.qty().get())),
        }
    }
    held.retain(|(_, q)| !q.is_zero());
    if held.is_empty() {
        return Ok(());
    }
    let ccys: Vec<&str> = held.iter().map(|(a, _)| *a).collect();
    let balances = cash_balances(client, &ccys).await?;
    for (asset, qty) in held {
        let have = balances.get(asset).copied().unwrap_or_default();
        if qty > have {
            if let Some(i) = instruments.first() {
                crate::metrics::mismatch(i.id.venue(), "balance");
            }
            return Err(ExchangeError::Decode(format!(
                "the books hold more {asset} than the OKX account does: coins left the \
                 account outside the bot (sold or withdrawn by hand, a demo reset); after a \
                 reset start from a fresh db.url"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::okx::broker::tests::{algo_row, btcusdt, fill_row, order_row};
    use crate::okx::signed::fake::{FakeOkx, client};
    use crate::test_db::TempDb;
    use bot_core::{Side, Timestamp};
    use rust_decimal_macros::dec;
    use storage::{HoldingRepository, OrderJournal};

    async fn journal(db: &TempDb, venue_id: Option<i64>) {
        journal_as(db, "tbold-o-3", venue_id).await;
    }

    async fn journal_as(db: &TempDb, cid: &str, venue_id: Option<i64>) {
        db.store
            .insert_pending(
                cid,
                &btcusdt().id,
                Side::Buy,
                // The fake client's clock: recent fills endpoint.
                Timestamp::from_millis(1_607_418_537_715),
            )
            .await
            .unwrap();
        if let Some(id) = venue_id {
            db.store.mark_open(cid, id).await.unwrap();
        }
    }

    async fn run(t: &FakeOkx, db: &TempDb, phase: Phase) -> Result<Reconciled, ExchangeError> {
        reconcile_with(&client(t), &[btcusdt()], &*db.store, phase, Duration::ZERO).await
    }

    const NONE_OPEN: &str = "[]";

    /// Startup tail: no orders nor stops pending on OKX; no holding = no
    /// balance read.
    fn startup_tail(t: &FakeOkx) {
        t.ok(NONE_OPEN);
        t.ok(NONE_OPEN);
    }

    #[tokio::test]
    async fn a_submit_that_never_reached_okx_is_closed_at_startup_only() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, None).await;
        t.reply(
            200,
            r#"{"code":"51603","msg":"Order does not exist.","data":[]}"#,
        );
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!(r.orders_closed, 0, "at exit the submit may still land");
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);
        assert!(t.paths()[0].ends_with("clOrdId=tbold-o-3"));

        t.reply(
            200,
            r#"{"code":"51603","msg":"Order does not exist.","data":[]}"#,
        );
        startup_tail(&t);
        let r = run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!(r.orders_closed, 1);
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// A working order is cancelled, polled until ended, its fills
    /// recorded once and handed over; the balance check then sees the
    /// holding the fill made (1 − 0.001 fee) within the account's cash.
    #[tokio::test]
    async fn a_working_order_is_cancelled_and_its_fills_recovered() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, Some(5)).await;
        t.ok(&order_row("5", "partially_filled", "1"));
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        t.ok(&format!(
            "[{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        t.ok(&order_row("5", "canceled", "1"));
        t.ok(&format!(
            "[{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        startup_tail(&t);
        t.ok(r#"[{"details":[{"ccy":"BTC","cashBal":"0.999"}]}]"#);
        let r = run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(r.fills[0].order_id.as_str(), "tbold-o-3");
        let held = db.store.get_holding(&btcusdt().id).await.unwrap().unwrap();
        assert_eq!(held.qty(), Qty::new(dec!(0.999)));
        assert!(t.paths()[0].starts_with("/api/v5/trade/order?"), "lookup");
        assert_eq!(t.sent()[1].path, "/api/v5/trade/cancel-order");
        assert!(
            t.paths()
                .last()
                .unwrap()
                .ends_with("account/balance?ccy=BTC")
        );
    }

    /// Forgotten by OKX with an ordId: ended; its (no) fills recorded,
    /// row closed.
    #[tokio::test]
    async fn an_order_okx_forgot_is_closed_with_its_fills() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, Some(5)).await;
        t.reply(
            200,
            r#"{"code":"51603","msg":"Order does not exist.","data":[]}"#,
        );
        t.ok("[]");
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!(r.orders_closed, 1);
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// An open order with the bot's prefix the books don't know stops the
    /// start; with Orphans::Cancel it is cancelled instead. Someone else's
    /// is only logged.
    #[tokio::test]
    async fn orphans_are_refused_or_cancelled() {
        let pending = r#"[{"ordId":"9","clOrdId":"tbzzzzo1"},{"ordId":"8","clOrdId":"manual1"}]"#;
        let stops = r#"[{"algoId":"6","algoClOrdId":"tbzzzzSo2"},{"algoId":"5","algoClOrdId":""}]"#;
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        t.ok(pending);
        t.ok(stops);
        let e = run(&t, &db, Phase::Startup(Orphans::Refuse))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("tbzzzzo1"), "{e}");
        assert!(e.to_string().contains("tbzzzzSo2"), "{e}");
        assert!(!e.to_string().contains("manual1"), "{e}");
        assert_eq!(
            t.paths()[1],
            "/api/v5/trade/orders-algo-pending?ordType=conditional&instType=SPOT&instId=BTC-USDT"
        );

        let t = FakeOkx::default();
        t.ok(pending);
        t.ok(stops);
        t.ok(r#"[{"ordId":"9","sCode":"0"}]"#);
        t.ok(r#"[{"algoId":"6","sCode":"0"}]"#);
        run(&t, &db, Phase::Startup(Orphans::Cancel)).await.unwrap();
        assert_eq!(t.sent()[2].body, r#"{"instId":"BTC-USDT","ordId":"9"}"#);
        assert_eq!(t.sent()[3].path, "/api/v5/trade/cancel-algos");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&t.sent()[3].body).unwrap(),
            json!([{"instId":"BTC-USDT","algoId":"6"}])
        );
        assert_eq!(t.sent().len(), 4, "only the bot's own are cancelled");
    }

    /// More in the books than the account: the start is refused.
    #[tokio::test]
    async fn books_above_the_account_refuse_the_start() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, Some(5)).await;
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&format!(
            "[{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        startup_tail(&t);
        t.ok(r#"[{"details":[{"ccy":"BTC","cashBal":"0.5"}]}]"#);
        let e = run(&t, &db, Phase::Startup(Orphans::Refuse))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("more BTC"), "{e}");
        // OKX leaves out a currency with nothing: zero, still refused.
        let t = FakeOkx::default();
        startup_tail(&t);
        t.ok(r#"[{"details":[]}]"#);
        assert!(run(&t, &db, Phase::Startup(Orphans::Refuse)).await.is_err());
    }

    /// An untriggered stop (row = algoId 9) is cancelled through
    /// cancel-algos and read until canceled: closed, no fills.
    #[tokio::test]
    async fn an_untriggered_stop_is_cancelled() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal_as(&db, "tboldSo3", Some(9)).await;
        t.ok(&algo_row("9", "live", &[], "0"));
        t.ok(r#"[{"algoId":"9","sCode":"0"}]"#);
        t.ok(&algo_row("9", "canceled", &[], ""));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 0));
        assert_eq!(
            t.paths(),
            [
                "/api/v5/trade/order-algo?algoId=9",
                "/api/v5/trade/cancel-algos",
                "/api/v5/trade/order-algo?algoId=9"
            ]
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// A stop that triggered while the bot was down: the order it placed
    /// (77, filled) is settled as any other and its fill recovered under
    /// the stop's client id (holding 1 − 0.001 fee).
    #[tokio::test]
    async fn a_triggered_stop_settles_the_order_it_placed() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal_as(&db, "tboldSo3", Some(9)).await;
        t.ok(&algo_row("9", "effective", &["77"], ""));
        t.ok(&order_row("77", "filled", "1"));
        t.ok(&format!(
            "[{}]",
            fill_row("1", "77", "buy", "100", "1", "-0.001", "BTC")
        ));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(r.fills[0].order_id.as_str(), "tboldSo3");
        assert_eq!(t.paths()[1], "/api/v5/trade/order?instId=BTC-USDT&ordId=77");
        assert!(t.paths()[2].contains("ordId=77"));
        let held = db.store.get_holding(&btcusdt().id).await.unwrap().unwrap();
        assert_eq!(held.qty(), Qty::new(dec!(0.999)));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// A stop whose submit went unanswered is looked up by algoClOrdId;
    /// unknown to OKX it is left at exit and closed at startup, as an
    /// order. One OKX found that way is cancelled by its algoId.
    #[tokio::test]
    async fn a_stop_without_its_algo_id() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal_as(&db, "tboldSo3", None).await;
        t.reply(
            200,
            r#"{"code":"51603","msg":"Order does not exist.","data":[]}"#,
        );
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!(r.orders_closed, 0);
        assert_eq!(t.paths(), ["/api/v5/trade/order-algo?algoClOrdId=tboldSo3"]);
        t.reply(
            200,
            r#"{"code":"51603","msg":"Order does not exist.","data":[]}"#,
        );
        startup_tail(&t);
        let r = run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!(r.orders_closed, 1);

        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal_as(&db, "tboldSo3", None).await;
        t.ok(&algo_row("12", "live", &[], "0"));
        t.ok(r#"[{"algoId":"12","sCode":"0"}]"#);
        t.ok(&algo_row("12", "canceled", &[], ""));
        run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&t.sent()[1].body).unwrap(),
            json!([{"instId":"BTC-USDT","algoId":"12"}])
        );
        assert_eq!(t.paths()[2], "/api/v5/trade/order-algo?algoId=12");
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    fn one_fill(ord: &str) -> String {
        format!(
            "[{}]",
            fill_row("1", ord, "buy", "100", "1", "-0.001", "BTC")
        )
    }

    async fn held(db: &TempDb) -> Option<Qty> {
        db.store
            .get_holding(&btcusdt().id)
            .await
            .unwrap()
            .map(|p| p.qty())
    }

    /// Fault matrix 2: the submit reply was lost but OKX took the order
    /// (row pending, no ordId). Reconcile finds it by clOrdId, filled:
    /// its fill booked (1 − 0.001 fee), the row closed.
    #[tokio::test]
    async fn a_pending_order_whose_reply_was_lost_is_found_by_client_id() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, None).await;
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&one_fill("5"));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(
            t.paths()[0],
            "/api/v5/trade/order?instId=BTC-USDT&clOrdId=tbold-o-3"
        );
        assert!(t.paths()[1].contains("ordId=5"), "{:?}", t.paths());
        assert_eq!(held(&db).await, Some(Qty::new(dec!(0.999))));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Fault matrix 3: the fill was booked before a crash beat the row's
    /// close; reconcile reads it again and books nothing twice.
    #[tokio::test]
    async fn a_fill_already_in_the_books_is_not_recovered_again() {
        use storage::AuditLog;
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, Some(5)).await;
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&one_fill("5"));
        run(&t, &db, Phase::Exit).await.unwrap();
        // Reopen a row for the same order, as if the close never landed.
        journal_as(&db, "tbold-o-4", Some(5)).await;
        let stored = db.store.all_trades().await.unwrap();
        assert_eq!(stored.len(), 1);
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&one_fill("5"));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 0));
        assert_eq!(db.store.all_trades().await.unwrap().len(), 1);
        assert_eq!(held(&db).await, Some(Qty::new(dec!(0.999))));
    }

    /// Fault matrix 5: the cancel lost the race to the fill (51400,
    /// already filled): not an error; the whole fill booked once.
    #[tokio::test]
    async fn an_order_that_filled_as_the_cancel_went_out_is_booked_whole() {
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        journal(&db, Some(5)).await;
        t.ok(&order_row("5", "live", "0"));
        t.reply(
            200,
            r#"{"code":"1","msg":"","data":[{"ordId":"5","sCode":"51400","sMsg":"Order cancellation failed as the order has been filled"}]}"#,
        );
        t.ok("[]"); // fills not listed yet
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&one_fill("5"));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(t.sent()[1].path, "/api/v5/trade/cancel-order");
        assert_eq!(held(&db).await, Some(Qty::new(dec!(0.999))));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Fault matrix 6: the database fails right after OKX filled a
    /// market buy. Settle stops with the storage error, nothing booked,
    /// the row left open; the next start's reconcile books the fill under
    /// the row, closes it and hands it over (for `on_fill`).
    #[tokio::test]
    async fn a_fill_the_books_failed_to_store_is_recovered_at_the_next_start() {
        use crate::Broker;
        use crate::okx::broker::OkxBroker;
        use crate::test_db::FailingBooks;
        use bot_core::{MarketEvent, Order, OrderKind, OrderSpec, Size};
        let (t, db) = (FakeOkx::default(), TempDb::new().await);
        let books = FailingBooks::new(db.store.clone());
        let mut b = OkxBroker::open(client(&t), vec![btcusdt()], "tbrun".into(), books.clone())
            .await
            .unwrap();
        t.ok(r#"[{"ordId":"5","clOrdId":"tbruno1","sCode":"0","sMsg":""}]"#);
        let buy = Order::new(OrderSpec {
            id: OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Market,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap();
        b.submit(buy).await.unwrap();
        books.fail_writes(true);
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&one_fill("5"));
        let tick = MarketEvent::SessionOpen {
            venue: bot_core::VenueId::new("okx").unwrap(),
            ts: Timestamp::from_millis(0),
        };
        let e = b.settle(&tick).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Storage(_)), "{e}");
        assert_eq!(held(&db).await, None);
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);
        drop(b);

        books.fail_writes(false);
        let t = FakeOkx::default();
        t.ok(&order_row("5", "filled", "1"));
        t.ok(&one_fill("5"));
        startup_tail(&t);
        t.ok(r#"[{"details":[{"ccy":"BTC","cashBal":"0.999"}]}]"#);
        let r = run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(r.fills[0].order_id.as_str(), "tbruno1");
        assert_eq!(held(&db).await, Some(Qty::new(dec!(0.999))));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }
}
