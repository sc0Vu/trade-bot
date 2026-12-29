//! Bringing the books back in line with Binance: at startup, before
//! trading, and at exit.
//!
//! Binance is the source of truth for what happened; the books record
//! which orders and fills are this bot's. Every order the journal hasn't
//! closed is found on Binance, cancelled if still working, waited on until
//! Binance reports it closed with every executed unit visible as a trade,
//! and its trades recorded (idempotently, so nothing counts twice). Strategy
//! state isn't persisted, so a leftover order has no strategy to manage it:
//! cancelling is the only safe choice.

use super::broker::{CLIENT_ID_PREFIX, executed_qty, is_terminal, trade_id, trade_to_fill};
use super::fees::FeeValuer;
use super::signed::{Method, SignedClient};
use crate::{Books, ExchangeError};
use bot_core::{Instrument, InstrumentId, OrderId, Qty};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::Duration;
use storage::JournalOrder;

/// Binance: the order doesn't exist (never placed, or unknown id).
const NO_SUCH_ORDER: i64 = -2013;
/// Binance: cancel rejected, typically because the order just closed.
const CANCEL_REJECTED: i64 = -2011;
/// Status polls per order before giving up on it settling.
const ATTEMPTS: u32 = 10;
/// Wait between status polls while Binance catches up.
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// When a reconcile runs. Startup also deals with open orders the books
/// don't know ([`Orphans`]) and checks holdings against the account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Startup(Orphans),
    Exit,
}

/// What startup does with orphans: open orders carrying this bot's
/// client-id prefix that the books don't know, i.e. placed under another
/// database (deleted, or another `db.url`).
///
/// Binance can't tell a lost database from a second instance still
/// trading the account under its own one, so refusing is the default and
/// cancelling is the operator's explicit call (`run --cancel-orphans`).
/// Neither adopts them: the books would hold only those orders' fills,
/// not the lost database's history, a position that looks right and isn't.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Orphans {
    /// Stop before trading; the operator cancels them or restores the
    /// database that placed them.
    #[default]
    Refuse,
    /// Cancel them and start. Fills they already had stay in the account
    /// but outside the books, like any coin the bot didn't buy.
    Cancel,
}

/// What a reconcile changed. Log the counts; the fills carry money
/// values and are for the strategy (`Broker::take_recovered_fills`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Journal orders closed (cancelled, finished, or never placed).
    pub orders_closed: usize,
    /// Fills recorded that the books didn't have yet.
    pub fills_recovered: usize,
    /// Those fills, in the order recorded.
    pub fills: Vec<bot_core::Fill>,
}

/// Reconciles the books with Binance for `instruments`, which must cover
/// every instrument with an unfinished journal order. See the module docs.
///
/// Any failure stops: trading on books that disagree with the venue would
/// size orders from a wrong position.
pub async fn reconcile(
    client: &SignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
    phase: Phase,
) -> Result<Reconciled, ExchangeError> {
    reconcile_with(client, instruments, books, phase, RETRY_DELAY).await
}

pub(crate) async fn reconcile_with(
    client: &SignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
    phase: Phase,
    retry_delay: Duration,
) -> Result<Reconciled, ExchangeError> {
    if let Phase::Startup(_) = phase {
        check_assets(instruments)?;
    }
    let by_id: HashMap<&InstrumentId, &Instrument> =
        instruments.iter().map(|i| (&i.id, i)).collect();
    let mut done = Reconciled::default();
    let mut fees = FeeValuer::default();
    for order in books.unfinished_orders().await? {
        let inst = by_id
            .get(&order.instrument)
            .ok_or_else(|| ExchangeError::UnknownInstrument(order.instrument.clone()))?;
        let Some(fills) = close_out(
            client,
            inst,
            instruments,
            books,
            &mut fees,
            &order,
            phase,
            retry_delay,
        )
        .await?
        else {
            continue; // left for the next startup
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

/// Settles one journal order; returns the fills it recovered, or `None`
/// when the row is left open for the next startup (see
/// [`never_placed_closes`]).
#[allow(clippy::too_many_arguments)]
async fn close_out(
    client: &SignedClient,
    inst: &Instrument,
    bases: &[Instrument],
    books: &dyn Books,
    fees: &mut FeeValuer,
    order: &JournalOrder,
    phase: Phase,
    retry_delay: Duration,
) -> Result<Option<Vec<bot_core::Fill>>, ExchangeError> {
    let symbol = inst.id.symbol().to_string();
    // A pending order has no venue id yet: the reply to its submit was
    // lost. Its client id is unique (run tag), so it finds the order.
    let lookup = match order.venue_order_id {
        Some(id) => ("orderId", id.to_string()),
        None => ("origClientOrderId", order.client_order_id.clone()),
    };
    let first = client
        .signed(
            Method::Get,
            "/api/v3/order",
            &[("symbol", symbol.clone()), lookup],
        )
        .await;
    let mut status = match first {
        Err(ExchangeError::Venue {
            code: NO_SUCH_ORDER,
            ..
        }) if order.venue_order_id.is_none() => {
            if !never_placed_closes(phase) {
                tracing::warn!(
                    client_order_id = %order.client_order_id,
                    "submit unanswered and not on Binance yet; left for the next startup"
                );
                return Ok(None);
            }
            // The submit never reached Binance.
            books.mark_closed(&order.client_order_id).await?;
            return Ok(Some(Vec::new()));
        }
        other => other?,
    };
    let venue_id = status["orderId"]
        .as_i64()
        .ok_or_else(|| ExchangeError::Decode("order orderId".into()))?;
    let by_venue_id = [
        ("symbol", symbol.clone()),
        ("orderId", venue_id.to_string()),
    ];
    if !is_terminal(&status) {
        match client
            .signed(Method::Delete, "/api/v3/order", &by_venue_id)
            .await
        {
            Ok(_)
            | Err(ExchangeError::Venue {
                code: CANCEL_REJECTED,
                ..
            }) => {}
            Err(e) => return Err(e),
        }
    }
    let order_id = OrderId::new(order.client_order_id.as_str())
        .map_err(|e| ExchangeError::Decode(format!("journaled client id: {e}")))?;
    let mut recovered = Vec::new();
    // Trades already handled by an earlier attempt: counted, not re-valued.
    let mut handled = HashSet::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(retry_delay).await;
            status = client
                .signed(Method::Get, "/api/v3/order", &by_venue_id)
                .await?;
        }
        let trades =
            super::broker::order_trades(client, "/api/v3/myTrades", &symbol, venue_id).await?;
        let mut seen = Qty::ZERO;
        for t in &trades {
            let fill = trade_to_fill(inst, &order_id, order.side, t)?;
            seen += fill.qty;
            let id = trade_id(t)?;
            if !handled.insert(id) {
                continue;
            }
            check_fee_asset(bases, &fill)?;
            let fill = fees.complete(client, inst, fill).await?;
            if books
                .record_venue_fill(&fill, inst, &id.to_string(), &order.client_order_id)
                .await?
                .is_some()
            {
                recovered.push(fill);
            }
        }
        // Same rule as the broker: closed only when Binance says so AND
        // every executed unit is visible as a trade.
        if is_terminal(&status) && seen.get() == executed_qty(&status)? {
            books.mark_closed(&order.client_order_id).await?;
            return Ok(Some(recovered));
        }
    }
    Err(ExchangeError::Decode(format!(
        "order {} did not settle on Binance; check the account before restarting",
        order.client_order_id
    )))
}

/// Whether a pending row (submit sent, no reply) that the venue doesn't
/// know (`-2013`) may be closed as never placed. At startup, yes: the
/// previous process is gone and its request with it. At exit, no: the
/// submit may have just timed out and still be in flight to the matching
/// engine, so "unknown now" isn't "never". The row stays pending and the
/// next startup looks it up again by its client id.
pub(crate) fn never_placed_closes(phase: Phase) -> bool {
    matches!(phase, Phase::Startup(_))
}

/// After the journal is closed out, any order still open on a traded
/// symbol is one the books don't know.
///
/// One with this bot's client-id prefix was placed by the bot under
/// another database: its fills would never reach these books, so it is
/// refused or cancelled as `orphans` says. Anyone else's (placed by hand, by other software) is only
/// logged: the books count only this bot's fills, so it can't corrupt
/// them. At worst it uses balance a bot order needed, and that order is
/// refused by Binance (`-2010`), which the engine records and survives.
async fn unknown_open_orders(
    client: &SignedClient,
    instruments: &[Instrument],
    orphans: Orphans,
) -> Result<(), ExchangeError> {
    let mut unknown = Vec::new();
    for inst in instruments {
        let open = client
            .signed(
                Method::Get,
                "/api/v3/openOrders",
                &[("symbol", inst.id.symbol().to_string())],
            )
            .await?;
        for o in open
            .as_array()
            .ok_or_else(|| ExchangeError::Decode("openOrders".into()))?
        {
            let cid = o["clientOrderId"].as_str().unwrap_or("?");
            if !cid.starts_with(CLIENT_ID_PREFIX) {
                tracing::warn!(
                    instrument = %inst.id,
                    client_order_id = cid,
                    "open order not placed by this bot; its fills are not counted"
                );
            } else if orphans == Orphans::Cancel {
                cancel_orphan(client, inst, o).await?;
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
        "open orders placed by this bot but missing from this database: {}; \
         was it run with another db.url? Use that database, or cancel them \
         (by hand or with run --cancel-orphans) and start without their fills",
        unknown.join(", ")
    )))
}

/// Cancels one orphan by its venue id. A cancel refused because the order
/// just closed (`-2011`) is fine: either way it no longer works.
async fn cancel_orphan(
    client: &SignedClient,
    inst: &Instrument,
    order: &serde_json::Value,
) -> Result<(), ExchangeError> {
    let venue_id = order["orderId"]
        .as_i64()
        .ok_or_else(|| ExchangeError::Decode("openOrders orderId".into()))?;
    let partly_filled = executed_qty(order)? > Decimal::ZERO;
    match client
        .signed(
            Method::Delete,
            "/api/v3/order",
            &[
                ("symbol", inst.id.symbol().to_string()),
                ("orderId", venue_id.to_string()),
            ],
        )
        .await
    {
        Ok(_)
        | Err(ExchangeError::Venue {
            code: CANCEL_REJECTED,
            ..
        }) => {}
        Err(e) => return Err(e),
    }
    tracing::warn!(
        instrument = %inst.id,
        client_order_id = order["clientOrderId"].as_str().unwrap_or("?"),
        partly_filled,
        "cancelled an order this bot placed under another database; \
         its fills are not in the books"
    );
    Ok(())
}

/// Refuses a spot universe in which one asset is both a traded coin (a
/// pair's base) and another pair's quote (BTCUSDT beside ETHBTC). The
/// books hold base coins only and never track quote cash, so ETHBTC's
/// trades would move the BTC balance without touching the BTC the books
/// hold for BTCUSDT: the books-vs-account rule ([`check_balances`]) would
/// then stop a correct run, or pass a wrong one.
pub(crate) fn check_assets(instruments: &[Instrument]) -> Result<(), ExchangeError> {
    for quoted in instruments {
        if let Some(base) = instruments.iter().find(|i| i.base == quoted.quote) {
            return Err(ExchangeError::Decode(format!(
                "{} is both a traded coin ({}) and {}'s quote: the books track coins, not \
                 quote cash, so they can't be checked against the account; drop one of \
                 the two from the whitelist",
                quoted.quote, base.id, quoted.id
            )));
        }
    }
    Ok(())
}

/// Refuses a fill whose fee was charged in a coin the books hold as a
/// traded base (BNB fee burn with BNBUSDT whitelisted): the fee leaves
/// the account's BNB, but the books count it as quote paid, so their BNB
/// would overstate the account and the next balance check stop the run
/// blaming an outside withdrawal. Turn off BNB fee burn, or drop the BNB
/// pair.
pub(crate) fn check_fee_asset<'a>(
    instruments: impl IntoIterator<Item = &'a Instrument>,
    fill: &bot_core::Fill,
) -> Result<(), ExchangeError> {
    if let bot_core::Fee::Other { asset, .. } = &fill.fee
        && let Some(i) = instruments.into_iter().find(|i| i.base == *asset)
    {
        return Err(ExchangeError::Decode(format!(
            "a fee was paid in {asset}, which the books hold for {}: turn off BNB fee burn \
             (or drop {} from the whitelist), else the books overstate the account",
            i.id, i.id
        )));
    }
    Ok(())
}

/// The books may hold less than the account (coins the bot never bought),
/// never more: more means fills the books counted didn't happen, or the
/// balance moved outside the bot (a withdrawal, a testnet reset). At
/// startup and, with `BinanceBroker::with_account_check`, during a run.
/// Compared per asset: two pairs of one coin (BTCUSDT, BTCFDUSD) draw on
/// one balance, so their holdings are summed first. Returns the balances
/// read, for `[limits] account_max`.
pub(crate) async fn check_balances(
    client: &SignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
) -> Result<HashMap<String, Decimal>, ExchangeError> {
    let balances = account_balances(client).await?;
    // Per base asset, in whitelist order (deterministic message).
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
    for (asset, qty) in held {
        let have = balances.get(asset).copied().unwrap_or_default();
        if qty > have {
            if let Some(i) = instruments.first() {
                crate::metrics::mismatch(i.id.venue(), "balance");
            }
            return Err(ExchangeError::Decode(format!(
                "the books hold more {asset} than the account does: coins left the account \
                 outside the bot (sold or withdrawn by hand, a network reset); if the \
                 network was reset, start from a fresh db.url"
            )));
        }
    }
    Ok(balances)
}

/// Every asset's free + locked units (`GET /api/v3/account`, weight 20):
/// what [`check_balances`] compares and `[limits] account_max` values.
pub(crate) async fn account_balances(
    client: &SignedClient,
) -> Result<HashMap<String, Decimal>, ExchangeError> {
    let account = client.signed(Method::Get, "/api/v3/account", &[]).await?;
    let mut balances: HashMap<String, Decimal> = HashMap::new();
    for b in account["balances"]
        .as_array()
        .ok_or_else(|| ExchangeError::Decode("account balances".into()))?
    {
        let amount = |k: &str| {
            b[k].as_str()
                .and_then(|s| Decimal::from_str(s).ok())
                .ok_or_else(|| ExchangeError::Decode(format!("balance {k}")))
        };
        let asset = b["asset"]
            .as_str()
            .ok_or_else(|| ExchangeError::Decode("balance asset".into()))?;
        *balances.entry(asset.to_owned()).or_default() += amount("free")? + amount("locked")?;
    }
    Ok(balances)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::fees::tests::{BNBUSDT_INFO, bnb_kline};
    use crate::binance::signed::Credentials;
    use crate::binance::signed::fake::{FakeTransport, FixedClock, param};
    use crate::test_db::TempDb;
    use bot_core::{Asset, AssetClass, InstrumentSpec, Notional, Position, Price, Side, Timestamp};
    use rust_decimal_macros::dec;
    use storage::{HoldingRepository, OrderJournal};

    fn btcusdt() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "binance:BTCUSDT".parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new("BTC").unwrap(),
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

    fn client(t: &FakeTransport) -> SignedClient {
        SignedClient::new(
            "x",
            Box::new(t.clone()),
            Credentials::new("k", "s"),
            Box::new(FixedClock(0)),
        )
    }

    fn trade(id: i64, qty: &str) -> String {
        format!(
            r#"{{"id":{id},"orderId":28,"price":"100","qty":"{qty}","commission":"0","commissionAsset":"USDT","time":5,"isBuyer":true,"isMaker":true}}"#
        )
    }

    async fn journal(db: &TempDb, venue_id: Option<i64>) {
        db.store
            .insert_pending(
                "tbold-o-3",
                &btcusdt().id,
                Side::Buy,
                Timestamp::from_millis(1),
            )
            .await
            .unwrap();
        if let Some(id) = venue_id {
            db.store.mark_open("tbold-o-3", id).await.unwrap();
        }
    }

    async fn run(
        t: &FakeTransport,
        db: &TempDb,
        phase: Phase,
    ) -> Result<Reconciled, ExchangeError> {
        reconcile_with(&client(t), &[btcusdt()], &*db.store, phase, Duration::ZERO).await
    }

    async fn held(db: &TempDb) -> Option<Qty> {
        db.store
            .get_holding(&btcusdt().id)
            .await
            .unwrap()
            .map(|p| p.qty())
    }

    #[tokio::test]
    async fn submit_that_never_reached_binance_is_closed() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, None).await;
        t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
        t.reply(200, "[]"); // openOrders
        t.reply(200, &account("0"));
        let r = run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 0));
        assert_eq!(
            param(&t.sent()[0].query, "origClientOrderId"),
            Some("tbold-o-3")
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// At exit an unanswered submit Binance doesn't know yet may still be
    /// in flight: the row stays pending (nothing closed) for the next
    /// startup, which looks it up again.
    #[tokio::test]
    async fn exit_leaves_an_unanswered_submit_for_the_next_startup() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, None).await;
        t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (0, 0));
        assert_eq!(t.sent().len(), 1);
        let left = db.store.unfinished_orders().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].client_order_id, "tbold-o-3");
        assert_eq!(left[0].venue_order_id, None);
    }

    #[tokio::test]
    async fn fill_that_happened_while_down_is_recovered() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, &format!("[{}]", trade(7, "1")));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        // The fill itself, for the strategy: under the journaled client id.
        assert_eq!(r.fills.len(), 1);
        assert_eq!(r.fills[0].order_id.as_str(), "tbold-o-3");
        assert_eq!(r.fills[0].qty, Qty::new(dec!(1)));
        assert_eq!(held(&db).await, Some(Qty::new(dec!(1))));
        let trades = storage::TradeRepository::recent_trades(db.store.as_ref(), 10)
            .await
            .unwrap();
        assert_eq!(trades[0].client_order_id.as_deref(), Some("tbold-o-3"));
        assert!(
            t.sent().iter().all(|r| r.method != Method::Delete),
            "a closed order is not cancelled"
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn working_order_is_cancelled_and_its_partial_fill_kept() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        t.reply(200, r#"{"orderId":28,"status":"NEW","executedQty":"0"}"#);
        t.reply(200, r#"{"orderId":28,"status":"CANCELED"}"#); // DELETE
        t.reply(200, "[]"); // trades not caught up yet
        t.reply(
            200,
            r#"{"orderId":28,"status":"CANCELED","executedQty":"0.4"}"#,
        );
        t.reply(200, &format!("[{}]", trade(7, "0.4")));
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        let del = &t.sent()[1];
        assert_eq!(
            (del.method, param(&del.query, "orderId")),
            (Method::Delete, Some("28"))
        );
        assert_eq!(held(&db).await, Some(Qty::new(dec!(0.4))));
    }

    #[tokio::test]
    async fn order_that_filled_as_the_cancel_went_out_is_fine() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        t.reply(200, r#"{"orderId":28,"status":"NEW","executedQty":"0"}"#);
        t.reply(400, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
        t.reply(200, "[]");
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, &format!("[{}]", trade(7, "1")));
        assert_eq!(run(&t, &db, Phase::Exit).await.unwrap().fills_recovered, 1);
    }

    #[tokio::test]
    async fn pending_order_whose_reply_was_lost_is_found_by_client_id() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, None).await;
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, &format!("[{}]", trade(7, "1")));
        assert_eq!(run(&t, &db, Phase::Exit).await.unwrap().fills_recovered, 1);
        assert_eq!(param(&t.sent()[1].query, "orderId"), Some("28"));
    }

    #[tokio::test]
    async fn fills_already_in_the_books_are_not_counted_again() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        for _ in 0..2 {
            t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
            t.reply(200, &format!("[{}]", trade(7, "1")));
        }
        run(&t, &db, Phase::Exit).await.unwrap();
        // The row is closed now; reopen it as if a crash beat mark_closed.
        db.store
            .insert_pending(
                "tbold-o-4",
                &btcusdt().id,
                Side::Buy,
                Timestamp::from_millis(2),
            )
            .await
            .unwrap();
        db.store.mark_open("tbold-o-4", 28).await.unwrap();
        let r = run(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!(r.fills_recovered, 0);
        assert_eq!(held(&db).await, Some(Qty::new(dec!(1))));
    }

    /// The demo-account case: an order filled with BNB fees before the
    /// bot could value them. Reconcile now values and records them.
    #[tokio::test]
    async fn bnb_fee_trades_are_valued_on_recovery() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            r#"[{"id":7,"orderId":28,"price":"100","qty":"1","commission":"0.0001","commissionAsset":"BNB","time":5,"isBuyer":true,"isMaker":true}]"#,
        );
        t.reply(200, BNBUSDT_INFO);
        t.reply(200, &bnb_kline(0, "600.00"));
        assert_eq!(run(&t, &db, Phase::Exit).await.unwrap().fills_recovered, 1);
        let pos = db.store.get_holding(&btcusdt().id).await.unwrap().unwrap();
        assert_eq!(pos.cost_basis(), Notional::new(dec!(100.06)));
    }

    #[tokio::test]
    async fn order_that_never_settles_stops_with_the_row_left_open() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, "[]");
        for _ in 1..ATTEMPTS {
            t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
            t.reply(200, "[]");
        }
        let err = run(&t, &db, Phase::Exit).await.unwrap_err();
        assert!(err.to_string().contains("did not settle"), "{err}");
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);
    }

    fn account(btc: &str) -> String {
        format!(
            r#"{{"balances":[{{"asset":"BTC","free":"{btc}","locked":"0.5"}},{{"asset":"USDT","free":"10","locked":"0"}}]}}"#
        )
    }

    #[tokio::test]
    async fn startup_refuses_bot_orders_missing_from_the_books() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        t.reply(200, r#"[{"orderId":99,"clientOrderId":"tbother-o-1"}]"#);
        let err = run(&t, &db, Phase::Startup(Orphans::Refuse))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("tbother-o-1"), "{err}");
        assert_eq!(
            crate::metrics::mismatches(&snapshotter, "binance", "orphan"),
            1
        );
    }

    fn orphan_and_foreign(executed: &str) -> String {
        format!(
            r#"[{{"orderId":99,"clientOrderId":"tbother-o-1","executedQty":"{executed}"}},{{"orderId":5,"clientOrderId":"web_abc","executedQty":"0"}}]"#
        )
    }

    async fn run_cancelling(t: &FakeTransport, db: &TempDb) -> Result<Reconciled, ExchangeError> {
        let phase = Phase::Startup(Orphans::Cancel);
        reconcile_with(&client(t), &[btcusdt()], &*db.store, phase, Duration::ZERO).await
    }

    #[tokio::test]
    async fn cancel_orphans_cancels_only_this_bots_unknown_orders() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        t.reply(200, &orphan_and_foreign("0.3"));
        t.reply(200, r#"{"orderId":99,"status":"CANCELED"}"#); // DELETE
        t.reply(200, &account("0"));
        let r = run_cancelling(&t, &db).await.unwrap();
        let deletes: Vec<_> = t
            .sent()
            .into_iter()
            .filter(|r| r.method == Method::Delete)
            .collect();
        assert_eq!(deletes.len(), 1, "someone else's order is left alone");
        assert_eq!(param(&deletes[0].query, "orderId"), Some("99"));
        assert_eq!(param(&deletes[0].query, "symbol"), Some("BTCUSDT"));
        // Not adopted: its 0.3 filled stays outside the books.
        assert_eq!(r, Reconciled::default());
        assert_eq!(held(&db).await, None);
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancel_orphans_accepts_an_order_that_closed_meanwhile() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        t.reply(200, &orphan_and_foreign("0"));
        t.reply(400, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
        t.reply(200, &account("0"));
        run_cancelling(&t, &db).await.unwrap();
    }

    #[tokio::test]
    async fn cancel_orphans_stops_on_any_other_cancel_failure() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        t.reply(200, &orphan_and_foreign("0"));
        t.reply(401, r#"{"code":-2015,"msg":"Invalid API-key."}"#);
        assert!(run_cancelling(&t, &db).await.is_err());
    }

    #[tokio::test]
    async fn startup_tolerates_orders_placed_by_others() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        t.reply(200, r#"[{"orderId":99,"clientOrderId":"web_abc"}]"#);
        t.reply(200, &account("0"));
        run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert!(
            t.sent().iter().all(|r| r.method != Method::Delete),
            "someone else's order is left alone"
        );
    }

    #[tokio::test]
    async fn startup_checks_books_against_balances() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        db.store
            .upsert_holding(
                &Position::from_parts(
                    btcusdt().id.clone(),
                    Qty::new(dec!(1)),
                    Notional::new(dec!(100)),
                    Notional::ZERO,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        // 0.5 free + 0.5 locked covers the 1 BTC the books hold.
        t.reply(200, "[]");
        t.reply(200, &account("0.5"));
        run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!(
            crate::metrics::mismatches(&snapshotter, "binance", "balance"),
            0
        );
        // 0.4 + 0.5 does not.
        t.reply(200, "[]");
        t.reply(200, &account("0.4"));
        let err = run(&t, &db, Phase::Startup(Orphans::Refuse))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("more BTC"), "{err}");
        assert_eq!(
            crate::metrics::mismatches(&snapshotter, "binance", "balance"),
            1
        );
    }

    fn pair(symbol: &str, base: &str, quote: &str) -> Instrument {
        Instrument::new(InstrumentSpec {
            id: format!("binance:{symbol}").parse().unwrap(),
            base: Asset::new(base).unwrap(),
            quote: Asset::new(quote).unwrap(),
            ..btcusdt().into()
        })
        .unwrap()
    }

    async fn hold(db: &TempDb, inst: &Instrument, qty: Decimal) {
        db.store
            .upsert_holding(
                &Position::from_parts(
                    inst.id.clone(),
                    Qty::new(qty),
                    Notional::new(dec!(100)),
                    Notional::ZERO,
                )
                .unwrap(),
            )
            .await
            .unwrap();
    }

    /// BTCUSDT and BTCFDUSD each hold 0.5 BTC in the books: one balance
    /// backs both, so the account needs 1. 0.1 free + 0.5 locked = 0.6 is
    /// short (each pair alone would pass); 0.5 + 0.5 covers it.
    #[tokio::test]
    async fn two_pairs_of_one_coin_are_checked_against_one_balance() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let pairs = [btcusdt(), pair("BTCFDUSD", "BTC", "FDUSD")];
        hold(&db, &pairs[0], dec!(0.5)).await;
        hold(&db, &pairs[1], dec!(0.5)).await;
        let c = client(&t);
        let startup = || {
            reconcile_with(
                &c,
                &pairs,
                &*db.store,
                Phase::Startup(Orphans::Refuse),
                Duration::ZERO,
            )
        };
        t.reply(200, "[]");
        t.reply(200, "[]");
        t.reply(200, &account("0.1"));
        let err = startup().await.unwrap_err().to_string();
        assert!(err.contains("more BTC"), "{err}");
        t.reply(200, "[]");
        t.reply(200, "[]");
        t.reply(200, &account("0.5"));
        startup().await.unwrap();
    }

    /// BTC traded (BTCUSDT) and quoting ETHBTC: refused at startup before
    /// any request; two USDT-quoted pairs are fine.
    #[test]
    fn a_coin_that_quotes_another_pair_is_refused() {
        let err = check_assets(&[btcusdt(), pair("ETHBTC", "ETH", "BTC")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("BTC is both a traded coin (binance:BTCUSDT) and binance:ETHBTC's quote"),
            "{err}"
        );
        check_assets(&[btcusdt(), pair("ETHUSDT", "ETH", "USDT")]).unwrap();
    }

    #[tokio::test]
    async fn startup_refuses_a_coin_that_quotes_another_pair() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let r = reconcile_with(
            &client(&t),
            &[pair("ETHBTC", "ETH", "BTC"), btcusdt()],
            &*db.store,
            Phase::Startup(Orphans::Refuse),
            Duration::ZERO,
        )
        .await;
        assert!(r.is_err());
        assert!(t.sent().is_empty());
    }

    /// A recovered BTCUSDT trade paid its fee in BNB while BNBUSDT is
    /// whitelisted (fee burn on): refused, nothing recorded.
    #[tokio::test]
    async fn a_fee_in_a_traded_coin_is_refused() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        journal(&db, Some(28)).await;
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            r#"[{"id":7,"orderId":28,"price":"100","qty":"1","commission":"0.0001","commissionAsset":"BNB","time":5,"isBuyer":true,"isMaker":true}]"#,
        );
        let err = reconcile_with(
            &client(&t),
            &[btcusdt(), pair("BNBUSDT", "BNB", "USDT")],
            &*db.store,
            Phase::Exit,
            Duration::ZERO,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("fee burn"), "{err}");
        assert_eq!(held(&db).await, None);
    }

    #[tokio::test]
    async fn exit_skips_the_startup_checks() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        run(&t, &db, Phase::Exit).await.unwrap();
        assert!(t.sent().is_empty());
    }

    /// The database fails right after Binance filled an order (fault
    /// matrix 6): the broker's settle stops with the storage error,
    /// nothing booked and the journal row left open. The next start's
    /// reconcile reads the order again, books its trade (1 BTC) under the
    /// row's client id, closes the row and hands the fill over for the
    /// strategy's `on_fill`.
    #[tokio::test]
    async fn a_fill_the_books_failed_to_store_is_recovered_at_the_next_start() {
        use crate::Broker;
        use crate::binance::broker::BinanceBroker;
        use crate::test_db::FailingBooks;
        use bot_core::{MarketEvent, Order, OrderKind, OrderSpec, Size};
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let books = FailingBooks::new(db.store.clone());
        let mut b = BinanceBroker::open(client(&t), vec![btcusdt()], "tbrun".into(), books.clone())
            .await
            .unwrap();
        t.reply(200, r#"{"orderId":28}"#);
        let buy = Order::new(OrderSpec {
            id: bot_core::OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            size: Size::Base(Qty::new(dec!(1))),
            kind: OrderKind::Market,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap();
        b.submit(buy).await.unwrap();
        books.fail_writes(true);
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, &format!("[{}]", trade(7, "1")));
        let tick = MarketEvent::SessionOpen {
            venue: bot_core::VenueId::new("binance").unwrap(),
            ts: Timestamp::from_millis(0),
        };
        let e = b.settle(&tick).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Storage(_)), "{e}");
        assert_eq!(held(&db).await, None);
        let left = db.store.unfinished_orders().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].client_order_id, "tbrun-o-1");
        drop(b);

        books.fail_writes(false);
        let t = FakeTransport::default();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, &format!("[{}]", trade(7, "1")));
        t.reply(200, "[]"); // openOrders
        t.reply(200, &account("1"));
        let r = run(&t, &db, Phase::Startup(Orphans::Refuse)).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(r.fills[0].order_id.as_str(), "tbrun-o-1");
        assert_eq!(held(&db).await, Some(Qty::new(dec!(1))));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }
}
