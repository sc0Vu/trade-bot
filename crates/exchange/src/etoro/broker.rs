//! Orders on eToro: [`EtoroBroker`] and its startup / exit [`reconcile`].
//!
//! eToro holds *positions*, not a balance of units: a buy opens one, and a
//! sell closes positions (eToro's guide: "you must close the specific line
//! item"). Every write is accepted first and executed later, so every
//! order is polled to its outcome. Shapes checked on the demo account
//! 2026-11-18.
//!
//! - **Buy** (the real asset, `settlementType real`, leverage 1): market,
//!   or a resting limit below the last close as `mit` (market-if-touched:
//!   executes at market once the price falls to `triggerRate`, so it can
//!   fill worse than the limit; waits as status 12; cancelled by `DELETE
//!   .../execution[/demo]/orders/{id}`); a limit at or above the last close
//!   is marketable and sent as a market buy (an `mit` above the market
//!   waits for the price to rise to it, like a buy-stop: demo 2026-11-18).
//!   A triggered `mit` executes under a new order id while its own lookup
//!   stays "PendingTriggeredRate"; the broker finds the execution through
//!   the position it opened (`triggered_execution`): `POST /api/v2/trading/execution[/demo]/orders` by `amount` (a
//!   quote budget; eToro charges its fee on top, so a budget can be
//!   overspent by up to the fee, ~1% on crypto) or by `units`. Polled by
//!   `orderId` (`GET /api/v2/trading/info[/demo]/orders:lookup`; lookup by
//!   request id answers 404 although documented): `Filled` → one fill per
//!   `positionExecutions[]` (units, `avgPrice`, `fees` in USD).
//! - **Sell**: closes the instrument's real positions oldest first (the
//!   account's: the bot needs its symbols to itself) through
//!   `POST /api/v1/trading/execution[/demo]/market-close-orders/positions/
//!   {id}` (`InstrumentId`, demo `InstrumentID`; `UnitsToDeduct` only for a
//!   partial close, which eToro refuses below ~$10 deducted). Polled at
//!   `GET /api/v1/trading/info[/demo]/close-orders/{orderId}`: each closed
//!   `positions[]` entry is a fill at `rate`; the fee is `units × rate −
//!   proceeds` (proceeds are cent-rounded, so the fee is exact to the cent).
//!   The fee is eToro's own from the private feed ([`EtoroStream`]) when it
//!   reported that close; the derivation is the fallback.
//! - **Resting sell limit** above the last close: a take-profit (`PATCH
//!   /api/v2/trading[/demo]/positions/{id}`) on the oldest positions whose
//!   units add up exactly to the order (eToro closes a position whole);
//!   at or below the last close it is marketable and sent as a market
//!   close. Confirmed or refused through the private feed (REST answers
//!   202 either way) or seen on the position; filled when the position is
//!   gone, from the feed's close record (exact fee) or trade history (fee
//!   unknown, logged, booked 0). Cancelled by clearing it.
//! - Refused locally, as the backtest's [`TouchFillModel`] refuses them:
//!   immediate-or-cancel limits (eToro's `limitIOC` filled a buy 3% above
//!   its limit on demo) and stops.
//! - A late refusal (status `Rejected`, e.g. eToro's minimum) drops the
//!   order unfilled, logged with eToro's message.
//!
//! [`TouchFillModel`]: crate::paper::TouchFillModel
//! - **Books**: as Binance's: every venue order journaled `pending` before
//!   it is sent (`<tag>-o-N`, a close `<tag>-o-N.c<k>`), `open` with its
//!   eToro order id, fills recorded once by `open-<order>-<position>` /
//!   `close-<order>-<position>`.
//! - **Splits**: a stored trade's units are on the scale of its time (old
//!   before the split's `at`, new from it), as `Ledger::record_split` and
//!   the audit assume. A delivered split is booked once no order of ours
//!   on the instrument is working (a working one may still report a fill
//!   stamped before `at`, which must be stored before the split), or just
//!   before a fill stamped at or after `at` is recorded; meanwhile the
//!   broker's position shows it applied. eToro may keep trading the old
//!   scale after `at` until it adjusts (AAPL's 24/5 session after the
//!   16:00 New York close): a fill stamped within 7 days after `at` whose
//!   price reads old ([`Split::is_old_scale`], against the last close
//!   before the split was delivered ÷ ratio, else the latest close) is
//!   booked rescaled, units × ratio and price ÷ ratio (fee unchanged:
//!   money). A fill stamped before a split the run already booked stops
//!   the run: those books need a person. At start (and exit) [`reconcile`]
//!   books the listed splits itself, interleaved by time with the fills
//!   it recovers, so an order that executed before a split while the bot
//!   was down lands on the old scale before the split rescales it.

use super::client::{Account, EtoroClient, Pool, Reply, ok};
use super::market::parse_iso;
use super::stream::{EtoroStream, TakeProfit};
use crate::max::public::raw_decimal;
use crate::{Books, Broker, ExchangeError};
use async_trait::async_trait;
use bot_core::{
    AssetClass, Decimal, Fee, Fill, FillSpec, Instrument, InstrumentId, Liquidity, MarketEvent,
    Notional, Order, OrderId, OrderKind, Position, Price, Qty, Side, Size, Split, Timestamp,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::Arc;
use storage::JournalOrder;

/// What the broker needs from eToro; [`EtoroClient`] in a run, canned
/// replies in tests.
#[async_trait]
pub trait EtoroApi: Send + Sync {
    fn account(&self) -> Account;
    async fn get(&self, pool: Pool, path: &str) -> Result<String, ExchangeError>;
    async fn post(
        &self,
        pool: Pool,
        path: &str,
        body: serde_json::Value,
    ) -> Result<Reply, ExchangeError>;
    async fn delete(&self, pool: Pool, path: &str) -> Result<Reply, ExchangeError>;
    async fn patch(
        &self,
        pool: Pool,
        path: &str,
        body: serde_json::Value,
    ) -> Result<Reply, ExchangeError>;
}

#[async_trait]
impl EtoroApi for EtoroClient {
    fn account(&self) -> Account {
        EtoroClient::account(self)
    }
    async fn get(&self, pool: Pool, path: &str) -> Result<String, ExchangeError> {
        EtoroClient::get(self, pool, path, &[]).await
    }
    async fn post(
        &self,
        pool: Pool,
        path: &str,
        body: serde_json::Value,
    ) -> Result<Reply, ExchangeError> {
        EtoroClient::post(self, pool, path, &body, &uuid::Uuid::new_v4().to_string()).await
    }
    async fn delete(&self, pool: Pool, path: &str) -> Result<Reply, ExchangeError> {
        EtoroClient::delete(self, pool, path).await
    }
    async fn patch(
        &self,
        pool: Pool,
        path: &str,
        body: serde_json::Value,
    ) -> Result<Reply, ExchangeError> {
        EtoroClient::patch(self, pool, path, &body).await
    }
}

fn decode(what: impl Into<String>) -> ExchangeError {
    ExchangeError::Decode(what.into())
}

/// An order's eToro status id, eToro's message, and its fills keyed by
/// the venue id they are recorded under.
type Outcome = (i64, String, Vec<(String, Fill)>);

/// eToro order status ids that end an order.
fn terminal(status: i64) -> bool {
    matches!(status, 3 | 4 | 7 | 8 | 9 | 10)
}

/// One of the account's positions the bot can own: a real-asset long, or
/// (in a CFD run) a 1x CFD short.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EtoroPosition {
    pub position_id: i64,
    /// The order that opened it: for a triggered `mit`, the execution's
    /// own id, not the `mit`'s.
    pub order_id: i64,
    pub etoro_id: i64,
    /// Units, positive either way (see `short`).
    pub units: Decimal,
    /// A 1x CFD short (`settlementTypeID` 0, `isBuy` false); else a real
    /// long.
    pub short: bool,
    pub open_time: i64,
    /// The take-profit on it, if any (`isNoTakeProfit` false).
    pub take_profit: Option<Decimal>,
}

impl EtoroPosition {
    /// Units signed like the books: negative for a short.
    pub fn signed_units(&self) -> Decimal {
        if self.short { -self.units } else { self.units }
    }
}

/// The account's real-asset positions (`GET .../info[/demo]/pnl`), oldest
/// first; with `cfd`, its 1x CFD shorts too (checked on demo 2026-12-17:
/// AAPL `sellShort` = `settlementTypeID` 0, `isBuy` false, leverage 1).
/// Everything else (leveraged, CFD longs) is someone else's.
pub(crate) fn parse_positions(body: &str, cfd: bool) -> Result<Vec<EtoroPosition>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        #[serde(borrow)]
        client_portfolio: Portfolio<'a>,
    }
    #[derive(Deserialize)]
    struct Portfolio<'a> {
        #[serde(borrow)]
        positions: Vec<Pos<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Pos<'a> {
        #[serde(rename = "positionID", alias = "positionId")]
        position_id: i64,
        #[serde(rename = "instrumentID", alias = "instrumentId")]
        instrument_id: i64,
        #[serde(rename = "orderID", alias = "orderId", default)]
        order_id: i64,
        #[serde(borrow)]
        units: &'a RawValue,
        open_date_time: String,
        #[serde(rename = "settlementTypeID", alias = "settlementTypeId", default)]
        settlement_type_id: i64,
        #[serde(default = "one")]
        leverage: i64,
        #[serde(default = "default_true")]
        is_buy: bool,
        #[serde(borrow, default)]
        take_profit_rate: Option<&'a RawValue>,
        #[serde(default = "yes")]
        is_no_take_profit: bool,
    }
    fn one() -> i64 {
        1
    }
    fn yes() -> bool {
        true
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("pnl: {e}")))?;
    let mut out = Vec::new();
    for p in r.client_portfolio.positions {
        // 1 = real asset (long); 0 = CFD, ours only short at 1x in a CFD run.
        let short = cfd && p.settlement_type_id == 0 && !p.is_buy;
        if p.leverage != 1 || !(p.settlement_type_id == 1 || short) {
            continue;
        }
        out.push(EtoroPosition {
            position_id: p.position_id,
            order_id: p.order_id,
            etoro_id: p.instrument_id,
            units: raw_decimal(p.units, "units")?,
            short,
            open_time: parse_iso(&p.open_date_time)?,
            take_profit: match (p.is_no_take_profit, p.take_profit_rate) {
                (false, Some(r)) => Some(raw_decimal(r, "takeProfitRate")?),
                _ => None,
            },
        });
    }
    out.sort_by_key(|p| (p.open_time, p.position_id));
    Ok(out)
}

fn default_true() -> bool {
    true
}

/// Whether a run trades its instruments as CFDs (the provider re-classes
/// them `Cfd`): then 1x CFD shorts are the bot's positions too.
pub(crate) fn cfd_run(instruments: &[(Instrument, i64)]) -> bool {
    instruments.iter().any(|(i, _)| i.class == AssetClass::Cfd)
}

/// The ids of the account's orders still waiting (`clientPortfolio.orders`:
/// a `mit` not yet triggered is listed here, and leaves the list when it
/// triggers or is cancelled).
pub(crate) fn parse_pending(body: &str) -> Result<Vec<i64>, ExchangeError> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| decode(format!("pnl: {e}")))?;
    Ok(v["clientPortfolio"]["orders"]
        .as_array()
        .map(|a| a.iter().filter_map(|o| o["orderID"].as_i64()).collect())
        .unwrap_or_default())
}

/// The account's positions and waiting orders, read once per settle.
pub(crate) struct Portfolio {
    positions: Vec<EtoroPosition>,
    pending: Vec<i64>,
}

impl Portfolio {
    fn parse(body: &str, cfd: bool) -> Result<Self, ExchangeError> {
        Ok(Self {
            positions: parse_positions(body, cfd)?,
            pending: parse_pending(body)?,
        })
    }
}

/// A triggered `mit`'s execution. eToro runs a triggered `mit` as a new
/// order with its own id; a lookup of the `mit`'s id keeps answering
/// "PendingTriggeredRate" (demo 2026-11-18), while a lookup of the
/// execution's id answers with the `mit`'s id as `orderId`, Filled, and the
/// position. So: for each position on `etoro_id` opened by an order not in
/// `seen`, look that order up; the one naming `mit_id` is it. Returns its
/// lookup body; every id looked up goes into `seen`.
async fn triggered_execution(
    api: &dyn EtoroApi,
    paths: &Paths,
    mit_id: i64,
    etoro_id: i64,
    positions: &[EtoroPosition],
    seen: &mut std::collections::HashSet<i64>,
) -> Result<Option<String>, ExchangeError> {
    for p in positions.iter().filter(|p| p.etoro_id == etoro_id) {
        if p.order_id == mit_id || !seen.insert(p.order_id) {
            continue;
        }
        let body = api.get(Pool::Info, &paths.lookup(p.order_id)).await?;
        let v: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| decode(format!("lookup: {e}")))?;
        if v["orderId"].as_i64() == Some(mit_id) {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

/// An open order's outcome: status, and its executions as fills.
pub(crate) fn parse_open(
    body: &str,
    order: &OrderId,
    inst: &InstrumentId,
) -> Result<Outcome, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        order_id: i64,
        status: Status,
        #[serde(default)]
        asset: Option<Asset>,
        #[serde(borrow, default)]
        position_executions: Vec<Exec<'a>>,
    }
    /// `side` "short" = a CFD `sellShort` (demo 2026-12-17); else a buy.
    #[derive(Deserialize)]
    struct Asset {
        #[serde(default)]
        side: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Status {
        id: i64,
        #[serde(default)]
        error_message: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Exec<'a> {
        position_id: i64,
        #[serde(borrow)]
        opening_data: Opening<'a>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Opening<'a> {
        execution_time: String,
        #[serde(borrow)]
        units: &'a RawValue,
        #[serde(borrow)]
        avg_price: &'a RawValue,
        #[serde(borrow)]
        fees: &'a RawValue,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("lookup: {e}")))?;
    let side = match r.asset.and_then(|a| a.side).as_deref() {
        Some(s) if s.eq_ignore_ascii_case("short") => Side::Sell,
        _ => Side::Buy,
    };
    let mut fills = Vec::new();
    for x in r.position_executions {
        let fill = Fill::new(FillSpec {
            order_id: order.clone(),
            instrument: inst.clone(),
            side,
            qty: Qty::new(raw_decimal(x.opening_data.units, "units")?),
            price: Price::new(raw_decimal(x.opening_data.avg_price, "avgPrice")?),
            fee: Fee::Quote(Notional::new(raw_decimal(x.opening_data.fees, "fees")?)),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(parse_iso(&x.opening_data.execution_time)?),
        })
        .map_err(|e| decode(e.to_string()))?;
        fills.push((format!("open-{}-{}", r.order_id, x.position_id), fill));
    }
    Ok((
        r.status.id,
        r.status.error_message.unwrap_or_default(),
        fills,
    ))
}

/// A close order's outcome: status, message, and closed positions as
/// fills. `side`: `Sell` closes real longs (fee = units × rate −
/// proceeds; module docs), `Buy` closes CFD shorts: proceeds = margin back
/// (`amount` = units × open rate) + units × (open − rate) − fee, so fee =
/// 2 × amount − units × rate − proceeds (demo 2026-12-17, AAPL 0.04 short
/// at 328.0 closed at 328.8: amount 13.12, proceeds 13.07 → fee 0.018).
pub(crate) fn parse_close(
    body: &str,
    order: &OrderId,
    inst: &Instrument,
    side: Side,
) -> Result<Outcome, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        #[serde(rename = "orderID")]
        order_id: i64,
        #[serde(rename = "statusID")]
        status_id: i64,
        #[serde(default)]
        error_message: Option<String>,
        #[serde(borrow)]
        proceeds: &'a RawValue,
        #[serde(borrow, default)]
        positions: Vec<Closed<'a>>,
    }
    #[derive(Deserialize)]
    struct Closed<'a> {
        #[serde(rename = "positionID", alias = "positionId")]
        position_id: i64,
        #[serde(default)]
        occurred: Option<String>,
        #[serde(borrow, default)]
        rate: Option<&'a RawValue>,
        #[serde(borrow, default)]
        units: Option<&'a RawValue>,
        #[serde(borrow, default)]
        amount: Option<&'a RawValue>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("close order: {e}")))?;
    // Entries without a rate are placeholders (seen on demo): skipped.
    // Each: (position, time, rate, units, what it returns before the fee).
    let closed: Vec<(i64, String, Decimal, Decimal, Decimal)> = r
        .positions
        .iter()
        .filter_map(|p| Some((p, p.occurred.clone()?, p.rate?, p.units?)))
        .map(|(p, t, rate, units)| {
            let (rate, units) = (raw_decimal(rate, "rate")?, raw_decimal(units, "units")?);
            let gross = match side {
                Side::Sell => rate * units,
                Side::Buy => {
                    let amount = p
                        .amount
                        .ok_or_else(|| decode("a CFD close without its amount"))?;
                    Decimal::TWO * raw_decimal(amount, "amount")? - units * rate
                }
            };
            Ok((p.position_id, t, rate, units, gross))
        })
        .collect::<Result<_, ExchangeError>>()?;
    let mut fills = Vec::new();
    if r.status_id == 3 || r.status_id == 5 || r.status_id == 9 || r.status_id == 10 {
        let gross: Decimal = closed.iter().map(|c| c.4).sum();
        let fee_total = (gross - raw_decimal(r.proceeds, "proceeds")?).max(Decimal::ZERO);
        let mut fee_left = fee_total;
        for (k, (pid, t, rate, units, share)) in closed.iter().enumerate() {
            // The fee is per order: split by gross share, the last takes
            // the remainder so the shares sum exactly.
            let fee = if k + 1 == closed.len() {
                fee_left
            } else if gross.is_zero() {
                Decimal::ZERO
            } else {
                fee_total * share / gross
            };
            fee_left -= fee;
            let fill = Fill::new(FillSpec {
                order_id: order.clone(),
                instrument: inst.id.clone(),
                side,
                qty: Qty::new(*units),
                price: Price::new(*rate),
                fee: Fee::Quote(Notional::new(fee)),
                liquidity: Liquidity::Taker,
                ts: Timestamp::from_millis(parse_iso(t)?),
            })
            .map_err(|e| decode(e.to_string()))?;
            fills.push((format!("close-{}-{pid}", r.order_id), fill));
        }
    }
    Ok((r.status_id, r.error_message.unwrap_or_default(), fills))
}

/// One venue-side piece of an order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LegKind {
    /// An opening order (market, or `mit` for a resting buy limit).
    Open,
    /// A market close of one position.
    Close,
    /// A take-profit set on one position (a resting sell limit).
    TakeProfit { position_id: i64, rate: Decimal },
}

#[derive(Clone, Debug)]
struct VenueOrder {
    client_id: String,
    /// eToro's order id (Open, Close); for a take-profit, the position id.
    order_id: i64,
    kind: LegKind,
    /// A take-profit eToro confirmed (stream, or seen on the position).
    confirmed: bool,
    /// Settles a triggered `mit` went without its execution found.
    misses: u8,
}

struct Live {
    order: Order,
    legs: Vec<VenueOrder>,
    cancelling: bool,
}

/// See the module docs.
pub struct EtoroBroker {
    api: Box<dyn EtoroApi>,
    stream: Option<EtoroStream>,
    instruments: HashMap<InstrumentId, (Instrument, i64)>,
    positions: HashMap<InstrumentId, Position>,
    open: Vec<Live>,
    run_tag: String,
    books: Arc<dyn Books>,
    recovered: Vec<Fill>,
    last_close: HashMap<InstrumentId, Price>,
    /// Orders already looked up while searching for triggered `mit`s.
    seen_orders: std::collections::HashSet<i64>,
    /// Compare the books with the account each close time (`with_account_check`).
    account_check: bool,
    /// Close time last compared.
    checked_at: Option<bot_core::Timestamp>,
    /// Known stock splits (`with_splits`): booked when delivered, and the
    /// account check's grace around each.
    splits: Vec<Split>,
    /// Splits delivered, each with the reference its fills' scale is judged
    /// against (last close before it ÷ ratio, when there was one).
    delivered: Vec<(Split, Option<Price>)>,
    /// Delivered splits not yet booked: an order on the instrument was
    /// working (module docs, Splits).
    pending_splits: Vec<Split>,
    /// `[limits] account_max` ([`crate::account_cap`]) and the universe
    /// as the cap values it.
    cap: Option<(
        crate::account_cap::AccountCap,
        HashMap<InstrumentId, Instrument>,
    )>,
}

/// Every position of the account's portfolio (the pnl read), whoever
/// opened it, as [`Held`](crate::account_cap::Held): units on a universe
/// instrument (signed: a short negative, a leveraged CFD by its units, so
/// by notional) valued at our last close; any other instrument unpriced.
/// For `[limits] account_max`.
pub(crate) fn account_holdings(
    body: &str,
    universe: &HashMap<InstrumentId, (Instrument, i64)>,
) -> Result<Vec<crate::account_cap::Held>, ExchangeError> {
    use crate::account_cap::Held;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        #[serde(borrow)]
        client_portfolio: Portfolio<'a>,
    }
    #[derive(Deserialize)]
    struct Portfolio<'a> {
        #[serde(borrow)]
        positions: Vec<Pos<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Pos<'a> {
        #[serde(rename = "instrumentID", alias = "instrumentId")]
        instrument_id: i64,
        #[serde(borrow)]
        units: &'a RawValue,
        #[serde(default = "default_true")]
        is_buy: bool,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("pnl: {e}")))?;
    let mut out = Vec::new();
    for p in r.client_portfolio.positions {
        let units = raw_decimal(p.units, "units")?;
        let qty = if p.is_buy { units } else { -units };
        let ours = universe
            .iter()
            .find(|(_, (_, etoro_id))| *etoro_id == p.instrument_id);
        out.push(match ours {
            Some((id, _)) => Held::Priced {
                instrument: id.clone(),
                qty,
            },
            None => Held::Unpriced(format!("eToro instrument {}", p.instrument_id)),
        });
    }
    Ok(out)
}

/// Every order of the account's portfolio still waiting to open a
/// position (the pnl read's `orders`: a `mit` not yet triggered; and
/// `ordersForOpen`: queued opens, e.g. while the market is closed),
/// whoever placed it, as [`VenueOrder`](crate::account_cap::VenueOrder)s
/// for `[limits] account_max`. Field names per eToro's OpenAPI reference
/// (v1.471.0, read 2026-12-29: `orderId`, `instrumentId`, `isBuy`,
/// `amount` USD, `units` / `amountInUnits`, `leverage`), read
/// case-tolerantly (the reference mixes `orderID` and `orderId`). By units
/// on a universe instrument → its signed units (judged against the
/// account's position, at our last close); by amount → amount ×
/// leverage (the position's notional); by units elsewhere → unpriced.
/// `ordersForClose` only reduce: not read.
pub(crate) fn account_orders(
    body: &str,
    universe: &HashMap<InstrumentId, (Instrument, i64)>,
) -> Result<Vec<crate::account_cap::VenueOrder>, ExchangeError> {
    use crate::account_cap::{Adds, Held, VenueOrder};
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        #[serde(borrow)]
        client_portfolio: Lists<'a>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Lists<'a> {
        #[serde(borrow, default)]
        orders: Vec<Waiting<'a>>,
        #[serde(borrow, default)]
        orders_for_open: Vec<Waiting<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Waiting<'a> {
        #[serde(alias = "orderID")]
        order_id: i64,
        #[serde(alias = "instrumentID", default)]
        instrument_id: i64,
        #[serde(default = "default_true")]
        is_buy: bool,
        #[serde(borrow, default)]
        amount: Option<&'a RawValue>,
        #[serde(borrow, default, alias = "amountInUnits")]
        units: Option<&'a RawValue>,
        #[serde(borrow, default)]
        leverage: Option<&'a RawValue>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("pnl: {e}")))?;
    let num = |v: Option<&RawValue>, what: &str| -> Result<Decimal, ExchangeError> {
        match v {
            None => Ok(Decimal::ZERO),
            Some(v) if v.get() == "null" => Ok(Decimal::ZERO),
            Some(v) => raw_decimal(v, what),
        }
    };
    let lists = r.client_portfolio;
    let mut out = Vec::new();
    for o in lists.orders.into_iter().chain(lists.orders_for_open) {
        let units = num(o.units, "units")?;
        let amount = num(o.amount, "amount")?;
        let leverage = num(o.leverage, "leverage")?.max(Decimal::ONE);
        let ours = universe
            .iter()
            .find(|(_, (_, etoro_id))| *etoro_id == o.instrument_id);
        let adds = if units > Decimal::ZERO {
            match ours {
                Some((id, _)) => Adds::Position {
                    instrument: id.clone(),
                    qty: if o.is_buy { units } else { -units },
                },
                None => Adds::Holding(Held::Unpriced(format!(
                    "eToro instrument {}",
                    o.instrument_id
                ))),
            }
        } else if amount > Decimal::ZERO {
            Adds::Holding(Held::Valued(Notional::new(
                amount.checked_mul(leverage).unwrap_or(Decimal::MAX),
            )))
        } else {
            Adds::Nothing
        };
        out.push(VenueOrder {
            venue_id: o.order_id.to_string(),
            client_id: None,
            adds,
        });
    }
    Ok(out)
}

/// Settles a triggered `mit` may go unmatched before it counts as ended
/// unfilled (the position can show a moment after the order leaves the
/// waiting list).
const MIT_PATIENCE: u8 = 5;

impl EtoroBroker {
    /// Starts from the books' holdings; `instruments` pairs each with its
    /// eToro id. A close [`reconcile`] left queued for the market's open
    /// (a `.c<k>` journal row still unfinished) is taken over as a working
    /// market order under its run-tagged id (legs of one order together),
    /// sized at the books' holding (for display: the close takes what
    /// eToro queued), so settle records its fills once it runs and the
    /// strategy sees an order working meanwhile.
    pub async fn open(
        api: Box<dyn EtoroApi>,
        instruments: Vec<(Instrument, i64)>,
        run_tag: String,
        books: Arc<dyn Books>,
    ) -> Result<Self, ExchangeError> {
        let mut positions = HashMap::new();
        for (i, _) in &instruments {
            if let Some(p) = books.get_holding(&i.id).await? {
                p.check_against(i)
                    .map_err(|e| decode(format!("stored holding: {e}")))?;
                positions.insert(i.id.clone(), p);
            }
        }
        let mut open: Vec<Live> = Vec::new();
        for row in books.unfinished_orders().await? {
            let (Some(order_id), Some((base, _))) =
                (row.venue_order_id, row.client_order_id.rsplit_once(".c"))
            else {
                continue;
            };
            let Some((inst, _)) = instruments.iter().find(|(i, _)| i.id == row.instrument) else {
                continue;
            };
            let leg = VenueOrder {
                client_id: row.client_order_id.clone(),
                order_id,
                kind: LegKind::Close,
                confirmed: false,
                misses: 0,
            };
            if let Some(live) = open.iter_mut().find(|o| o.order.id.as_str() == base) {
                live.legs.push(leg);
                continue;
            }
            let held = positions
                .get(&inst.id)
                .map_or(Decimal::ZERO, |p: &Position| p.qty().get().abs());
            let size = if held.is_zero() {
                inst.min_qty
            } else {
                Qty::new(held)
            };
            let order = Order::new(bot_core::OrderSpec {
                id: OrderId::new(base).map_err(|e| decode(e.to_string()))?,
                instrument: inst.id.clone(),
                side: row.side,
                size: Size::Base(size),
                kind: OrderKind::Market,
                created_at: row.created_at,
            })
            .map_err(|e| decode(e.to_string()))?;
            tracing::info!(order = %row.client_order_id, "eToro close queued for the market's open: tracked");
            open.push(Live {
                order,
                legs: vec![leg],
                cancelling: false,
            });
        }
        Ok(Self {
            api,
            stream: None,
            instruments: instruments
                .into_iter()
                .map(|(i, id)| (i.id.clone(), (i, id)))
                .collect(),
            positions,
            open,
            run_tag,
            books,
            recovered: Vec::new(),
            last_close: HashMap::new(),
            seen_orders: std::collections::HashSet::new(),
            account_check: false,
            checked_at: None,
            splits: Vec::new(),
            delivered: Vec::new(),
            pending_splits: Vec::new(),
            cap: None,
        })
    }

    /// Refuses an order that would take the account past `cap` (`[limits]
    /// account_max`): before each order that could open or grow a
    /// position, every portfolio position (`account_holdings`) + every
    /// other waiting order (`account_orders`; one pnl read holds both,
    /// again when older than the cap's max age) + what our working
    /// orders could add + this one. See [`crate::account_cap`].
    pub fn with_account_cap(mut self, cap: crate::account_cap::AccountCap) -> Self {
        let universe = self
            .instruments
            .iter()
            .map(|(id, (i, _))| (id.clone(), i.clone()))
            .collect();
        self.cap = Some((cap, universe));
        self
    }

    /// `[limits] account_max` on one order.
    async fn check_cap(&mut self, order: &Order) -> Result<(), ExchangeError> {
        let Some((inst, _)) = self.instruments.get(&order.instrument) else {
            return Err(ExchangeError::UnknownInstrument(order.instrument.clone()));
        };
        let held = self.position(&order.instrument).qty();
        if self.cap.is_none() || !crate::exposure::opens(inst, held, order) {
            return Ok(());
        }
        let due = self.cap.as_ref().filter(|(c, _)| c.due());
        if let Some(started) = due.map(|(c, _)| c.begin_read()) {
            let read = match self.api.get(Pool::Info, &self.paths().pnl()).await {
                Ok(body) => account_holdings(&body, &self.instruments).and_then(|held| {
                    account_orders(&body, &self.instruments)
                        .map(|orders| crate::account_cap::AccountRead { held, orders })
                }),
                Err(e) => Err(e),
            };
            let own: std::collections::HashSet<String> = self
                .open
                .iter()
                .flat_map(|o| o.legs.iter().map(|l| l.order_id.to_string()))
                .collect();
            if let Some((cap, universe)) = self.cap.as_mut() {
                cap.record(started, read, universe, &own)?;
            }
        }
        // Not `self.position`: the closure would borrow all of `self`,
        // and the cap is borrowed mutably below.
        let positions = &self.positions;
        let working: Vec<_> = self
            .open
            .iter()
            .filter_map(|o| {
                let (i, _) = self.instruments.get(&o.order.instrument)?;
                let held = positions
                    .get(&o.order.instrument)
                    .map_or(Qty::ZERO, |p| p.qty());
                Some((i, held, &o.order))
            })
            .collect();
        match self.cap.as_mut() {
            Some((cap, _)) => cap.check(inst, held, order, None, working).await,
            None => Ok(()),
        }
    }

    /// The stock splits the run knows: the account check (and its
    /// errors) allow for eToro adjusting the units at another moment
    /// than the books (7 days either side of a split).
    pub fn with_splits(mut self, splits: Vec<Split>) -> Self {
        self.splits = splits;
        self
    }

    /// Once per close time, while nothing of ours is working, compares
    /// each instrument's books with the account's units and stops the run
    /// (an error) when they differ: a stock split missing from the list
    /// (`with_splits`; a listed one is booked) or other corporate action,
    /// or positions opened or closed outside the bot. Trading on would sell the wrong amount. One
    /// portfolio read per close time.
    pub fn with_account_check(mut self) -> Self {
        self.account_check = true;
        self
    }

    pub fn with_recovered(mut self, fills: Vec<Fill>) -> Self {
        self.recovered = fills;
        self
    }

    /// Reads exact close fees and take-profit outcomes from `stream`.
    pub fn with_stream(mut self, stream: EtoroStream) -> Self {
        self.stream = Some(stream);
        self
    }

    /// A CFD run ([`cfd_run`]): sells from flat open 1x CFD shorts.
    fn cfd(&self) -> bool {
        self.instruments
            .values()
            .any(|(i, _)| i.class == AssetClass::Cfd)
    }

    /// A CFD run's order on the short side (`held` ≤ 0; module docs): a
    /// sell from flat or short opens a 1x CFD short (`sellShort`, by units,
    /// at market) with the mandatory stop loss asked at twice the last
    /// close: eToro clamps it to its maximum, 50% of the margin = 1.5 ×
    /// the entry (demo 2026-12-17: 524.8 asked → 492.0 on a 328.0 entry),
    /// the close-out the paper broker models. A buy while short closes
    /// shorts oldest first, like a sell closes longs. Only market orders
    /// (eToro: no resting order on a short here), sized in units, and never
    /// past flat: a flip is a close, then an open (the paper broker
    /// refuses the same).
    async fn short_legs(
        &mut self,
        order: &Order,
        etoro_id: i64,
        held: Decimal,
        base_id: &str,
    ) -> Result<Vec<VenueOrder>, ExchangeError> {
        crate::check_cfd_order(held, order)?;
        let Size::Base(qty) = order.size else {
            return Err(ExchangeError::Rejected("a CFD short is sized in units"));
        };
        let paths = self.paths();
        let last = self.last_close.get(&order.instrument).copied();
        match order.side {
            Side::Sell => {
                let last = last.ok_or(ExchangeError::Rejected(
                    "no price yet to set the short's stop loss",
                ))?;
                let body = serde_json::json!({
                    "action": "open", "transaction": "sellShort", "instrumentId": etoro_id,
                    "settlementType": "cfd", "leverage": 1, "orderCurrency": "usd",
                    "orderType": "mkt", "units": number(qty.get())?,
                    "stopLossRate": number((last.get() * Decimal::TWO).round_dp(2))?,
                });
                Ok(vec![
                    self.send(base_id, order, &paths.open(), body, LegKind::Open)
                        .await?,
                ])
            }
            Side::Buy => {
                let free: Vec<EtoroPosition> = self
                    .free_positions(etoro_id)
                    .await?
                    .into_iter()
                    .filter(|p| p.short)
                    .collect();
                let (inst, _) = self.instruments[&order.instrument].clone();
                let plan = close_plan(&free, qty.get(), &inst, last)?;
                let mut legs = Vec::new();
                for (k, (p, deduct)) in plan.into_iter().enumerate() {
                    let mut body = serde_json::json!({ paths.instrument_key(): etoro_id });
                    if let Some(d) = deduct {
                        body["UnitsToDeduct"] = number(d)?;
                    }
                    let cid = format!("{base_id}.c{k}");
                    legs.push(
                        self.send(
                            &cid,
                            order,
                            &paths.close(p.position_id),
                            body,
                            LegKind::Close,
                        )
                        .await?,
                    );
                }
                if legs.is_empty() {
                    return Err(ExchangeError::Rejected("no eToro short to close"));
                }
                Ok(legs)
            }
        }
    }

    fn paths(&self) -> Paths {
        Paths(self.api.account())
    }

    /// Journals then sends one venue order. eToro's answer decides what
    /// the journal row and the run make of a failure:
    /// - 401/403: the key can't trade: nothing placed, the run stops
    ///   (`Credentials`);
    /// - 429 (after the client's waits): nothing placed, the run stops;
    /// - any other 4xx: eToro refused this order (amount under its
    ///   minimum, no funds): nothing placed, a rejection the strategy
    ///   handles (`Rejected`, the body logged), the run goes on;
    /// - 5xx or a transport failure: the order may have been placed, and
    ///   eToro can't be asked by request id: the row stays pending and the
    ///   run stops; reconcile closes it, and books ≠ account refuses the
    ///   next start if it was placed (a person decides).
    async fn send(
        &mut self,
        client_id: &str,
        order: &Order,
        path: &str,
        body: serde_json::Value,
        kind: LegKind,
    ) -> Result<VenueOrder, ExchangeError> {
        self.books
            .insert_pending(client_id, &order.instrument, order.side, order.created_at)
            .await?;
        let reply = match &kind {
            LegKind::TakeProfit { .. } => self.api.patch(Pool::Info, path, body).await?,
            _ => self.api.post(Pool::Trading, path, body).await?,
        };
        let text = match reply.status {
            200..=299 => reply.body,
            401 | 403 => {
                self.books.mark_closed(client_id).await?;
                return Err(ExchangeError::Credentials(format!(
                    "eToro refused the key on {path}: HTTP {}: {}",
                    reply.status, reply.body
                )));
            }
            429 => {
                self.books.mark_closed(client_id).await?;
                return Err(ok(path, reply).unwrap_err());
            }
            400..=499 => {
                self.books.mark_closed(client_id).await?;
                tracing::warn!(
                    client_order_id = client_id,
                    status = reply.status,
                    body = %reply.body,
                    "eToro refused the order"
                );
                return Err(ExchangeError::Rejected("eToro refused the order"));
            }
            _ => return Err(ok(path, reply).unwrap_err()),
        };
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| decode(format!("order ack: {e}")))?;
        let order_id = match &kind {
            LegKind::Close => v["orderForClose"]["orderID"].as_i64(),
            LegKind::Open => v["orderId"].as_i64(),
            LegKind::TakeProfit { position_id, .. } => Some(*position_id),
        }
        .ok_or_else(|| decode("order ack without an order id"))?;
        self.books.mark_open(client_id, order_id).await?;
        if kind == LegKind::Open
            && let Some((cap, _)) = self.cap.as_mut()
        {
            cap.placed(&order.id, &order_id.to_string()).await;
        }
        Ok(VenueOrder {
            client_id: client_id.to_owned(),
            order_id,
            kind,
            confirmed: false,
            misses: 0,
        })
    }

    /// The account's real positions on eToro instrument `etoro_id`, minus
    /// those a take-profit of ours holds, oldest first.
    async fn free_positions(&self, etoro_id: i64) -> Result<Vec<EtoroPosition>, ExchangeError> {
        let body = self.api.get(Pool::Info, &self.paths().pnl()).await?;
        let held: Vec<i64> = self
            .open
            .iter()
            .flat_map(|o| &o.legs)
            .filter_map(|l| match l.kind {
                LegKind::TakeProfit { position_id, .. } => Some(position_id),
                _ => None,
            })
            .collect();
        Ok(parse_positions(&body, self.cfd())?
            .into_iter()
            .filter(|p| p.etoro_id == etoro_id && !held.contains(&p.position_id))
            .collect())
    }

    /// A fill for `position_id`'s close by order `close_order` (0: not
    /// known yet, a take-profit) from the stream's record if it has one;
    /// else from trade history, its fee unknown (logged; 0 booked).
    async fn close_fill(
        &self,
        order: &Order,
        position_id: i64,
        close_order: i64,
    ) -> Result<Option<(String, Fill)>, ExchangeError> {
        let (inst, _) = &self.instruments[&order.instrument];
        let streamed = self
            .stream
            .as_ref()
            .and_then(|s| s.close_of(position_id))
            .filter(|c| close_order == 0 || c.order_id == close_order);
        let (venue_order, units, price, fee, ts) = if let Some(c) = streamed {
            (c.order_id, c.units, c.price, c.fee, c.time)
        } else {
            let Some(h) = self.history_close(position_id).await? else {
                return Ok(None); // not in history yet: next settle
            };
            tracing::warn!(
                position = position_id,
                "eToro close fee not reported (private feed down): booked as 0"
            );
            (close_order, h.1, h.0, Decimal::ZERO, h.2)
        };
        let fill = Fill::new(FillSpec {
            order_id: order.id.clone(),
            instrument: inst.id.clone(),
            // A sell closes a long; a buy, a CFD short.
            side: order.side,
            qty: Qty::new(units),
            price: Price::new(price),
            fee: Fee::Quote(Notional::new(fee)),
            liquidity: Liquidity::Taker,
            ts,
        })
        .map_err(|e| decode(e.to_string()))?;
        Ok(Some((format!("close-{venue_order}-{position_id}"), fill)))
    }

    /// `position_id`'s close (rate, units, time) from trade history.
    async fn history_close(
        &self,
        position_id: i64,
    ) -> Result<Option<(Decimal, Decimal, Timestamp)>, ExchangeError> {
        let now = now_millis();
        let body = trade_history(&*self.api, now - 86_400_000, now).await?;
        parse_history_close(&body, position_id)
    }

    /// Reads a leg; `Some(fills)` once it ended.
    async fn poll_leg(
        &mut self,
        idx: usize,
        k: usize,
        portfolio: &Option<Portfolio>,
    ) -> Result<Option<Vec<Fill>>, ExchangeError> {
        let positions = portfolio.as_ref().map(|p| &p.positions);
        let order = self.open[idx].order.clone();
        let leg = self.open[idx].legs[k].clone();
        let (inst, _) = self.instruments[&order.instrument].clone();
        let paths = self.paths();
        let ended: Option<Vec<(String, Fill)>> = match &leg.kind {
            LegKind::Open => {
                let body = self
                    .api
                    .get(Pool::Info, &paths.lookup(leg.order_id))
                    .await?;
                let (status, msg, fills) = parse_open(&body, &order.id, &inst.id)?;
                if terminal(status) {
                    if fills.is_empty() && status != 7 {
                        tracing::warn!(order = %leg.client_id, status, reason = %msg, "eToro order ended unfilled");
                    }
                    Some(fills)
                } else if status == 12 {
                    // Waiting for its trigger — or triggered: then it has
                    // left the waiting list and runs under another id.
                    match portfolio {
                        Some(pf) if !pf.pending.contains(&leg.order_id) => {
                            let etoro_id = self.instruments[&order.instrument].1;
                            let mut seen = std::mem::take(&mut self.seen_orders);
                            let found = triggered_execution(
                                &*self.api,
                                &paths,
                                leg.order_id,
                                etoro_id,
                                &pf.positions,
                                &mut seen,
                            )
                            .await;
                            self.seen_orders = seen;
                            match found? {
                                Some(body) => Some(parse_open(&body, &order.id, &inst.id)?.2),
                                None => {
                                    self.open[idx].legs[k].misses += 1;
                                    if self.open[idx].legs[k].misses >= MIT_PATIENCE {
                                        tracing::warn!(order = %leg.client_id, "eToro mit left the waiting list without a position; ended unfilled");
                                        Some(Vec::new())
                                    } else {
                                        None
                                    }
                                }
                            }
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            LegKind::Close => {
                let body = self
                    .api
                    .get(Pool::Info, &paths.close_order(leg.order_id))
                    .await?;
                let (status, msg, mut fills) = parse_close(&body, &order.id, &inst, order.side)?;
                if terminal(status) {
                    if fills.is_empty() {
                        tracing::warn!(order = %leg.client_id, status, reason = %msg, "eToro close ended unfilled");
                    }
                    // eToro's own fee, when the private feed reported it.
                    if let Some(s) = &self.stream {
                        for (venue_id, f) in &mut fills {
                            let pid = venue_id.rsplit('-').next().and_then(|p| p.parse().ok());
                            if let Some(c) = pid
                                .and_then(|p| s.close_of(p))
                                .filter(|c| c.order_id == leg.order_id)
                            {
                                *f = Fill::new(FillSpec {
                                    fee: Fee::Quote(Notional::new(c.fee)),
                                    ..f.clone().into()
                                })
                                .map_err(|e| decode(e.to_string()))?;
                            }
                        }
                    }
                    Some(fills)
                } else {
                    None
                }
            }
            LegKind::TakeProfit { position_id, rate } => {
                let pos =
                    positions.and_then(|ps| ps.iter().find(|p| p.position_id == *position_id));
                let refused = match self
                    .stream
                    .as_ref()
                    .and_then(|s| s.take_profit(*position_id))
                {
                    Some(TakeProfit::Refused(why)) => Some(why),
                    Some(TakeProfit::Set(r)) if r == *rate => {
                        self.open[idx].legs[k].confirmed = true;
                        None
                    }
                    _ => None,
                };
                if let Some(why) = refused {
                    tracing::warn!(order = %leg.client_id, reason = %why, "eToro refused the take-profit");
                    Some(Vec::new())
                } else {
                    match pos {
                        // Still open: confirmed if it carries our rate.
                        Some(p) => {
                            if p.take_profit == Some(*rate) {
                                self.open[idx].legs[k].confirmed = true;
                            } else if self.open[idx].cancelling && p.take_profit.is_none() {
                                return self.finish_leg(idx, k, Vec::new()).await;
                            }
                            None
                        }
                        // Gone: the take-profit (or a cancel race) closed it.
                        None => self
                            .close_fill(&order, *position_id, 0)
                            .await?
                            .map(|f| vec![f]),
                    }
                }
            }
        };
        match ended {
            Some(fills) => self.finish_leg(idx, k, fills).await,
            None => Ok(None),
        }
    }

    /// Records a leg's fills once each and closes its journal row.
    async fn finish_leg(
        &mut self,
        idx: usize,
        k: usize,
        fills: Vec<(String, Fill)>,
    ) -> Result<Option<Vec<Fill>>, ExchangeError> {
        let client_id = self.open[idx].legs[k].client_id.clone();
        let (inst, _) = self.instruments[&self.open[idx].order.instrument].clone();
        let mut out = Vec::new();
        for (venue_id, fill) in fills {
            let fill = self.on_split_scale(&inst, fill).await?;
            if self
                .books
                .record_venue_fill(&fill, &inst, &venue_id, &client_id)
                .await?
                .is_some()
            {
                out.push(fill);
            }
        }
        self.books.mark_closed(&client_id).await?;
        Ok(Some(out))
    }

    /// Books `s` (idempotent) and takes the broker's position from the
    /// books.
    async fn book_split(&mut self, s: &Split) -> Result<(), ExchangeError> {
        if self.books.record_split(s).await?.is_some() {
            tracing::info!(instrument = %s.instrument, ratio = %s.ratio, "split booked");
        }
        self.pending_splits.retain(|p| p != s);
        self.refresh_position(&s.instrument).await
    }

    /// The broker's position on `id`: the books' holding, with any split
    /// delivered but not yet booked applied (what the account will hold).
    async fn refresh_position(&mut self, id: &InstrumentId) -> Result<(), ExchangeError> {
        let mut p = self
            .books
            .get_holding(id)
            .await?
            .unwrap_or_else(|| Position::flat(id.clone()));
        for s in self.pending_splits.iter().filter(|s| s.instrument == *id) {
            p.apply_split(s.ratio);
        }
        self.positions.insert(id.clone(), p);
        Ok(())
    }

    /// `fill` on the scale the books expect at its time (module docs,
    /// Splits): books the delivered splits it comes after first; refuses a
    /// fill from before a split already booked; rescales one eToro made
    /// at the old scale after a split.
    async fn on_split_scale(
        &mut self,
        inst: &Instrument,
        mut fill: Fill,
    ) -> Result<Fill, ExchangeError> {
        let due: Vec<Split> = self
            .pending_splits
            .iter()
            .filter(|s| s.instrument == inst.id && s.at <= fill.ts)
            .cloned()
            .collect();
        for s in &due {
            self.book_split(s).await?;
        }
        let booked_after = self.delivered.iter().any(|(s, _)| {
            s.instrument == inst.id && fill.ts < s.at && !self.pending_splits.contains(s)
        });
        if booked_after {
            return Err(decode(format!(
                "{}: a fill stamped {} came in after the split at a later time was                  booked (its units are on the old scale); sort the books by hand",
                inst.id,
                fill.ts.as_millis()
            )));
        }
        let mut recent: Vec<&Split> = self
            .splits
            .iter()
            .filter(|s| {
                s.instrument == inst.id
                    && s.at <= fill.ts
                    && fill.ts.as_millis() - s.at.as_millis() <= SPLIT_GRACE_MS
            })
            .collect();
        recent.sort_by_key(|s| s.at);
        for s in recent {
            let reference = self
                .delivered
                .iter()
                .find(|(d, _)| d == s)
                .and_then(|(_, r)| *r)
                .or_else(|| self.last_close.get(&inst.id).copied());
            let Some(reference) = reference else {
                return Err(decode(format!(
                    "{}: a fill after the split at {} with no price to judge its                      scale by; sort the books by hand",
                    inst.id,
                    s.at.as_millis()
                )));
            };
            if s.is_old_scale(fill.price, reference) {
                tracing::warn!(
                    instrument = %inst.id,
                    ratio = %s.ratio,
                    "eToro filled at the old scale after the split: booked rescaled"
                );
                fill = Fill::new(FillSpec {
                    qty: Qty::new(fill.qty.get() * s.ratio),
                    price: Price::new(fill.price.get() / s.ratio),
                    ..fill.clone().into()
                })
                .map_err(|e| decode(e.to_string()))?;
            }
        }
        Ok(fill)
    }
}

/// `position_id`'s close in a trade-history reply: (rate, units, time).
/// How far back eToro's trade history reaches: "maximum 1 year minus 1
/// day" (reference v1.454.0); an older `minDate` is answered 404.
pub(crate) const HISTORY_WINDOW_MS: i64 = 364 * 86_400_000;
/// Rows asked per trade-history page. eToro's default is 20 (seen on demo
/// 2026-12-07: 28 closes came as 20 + 8); one page was read before, so a
/// busy account lost the rest.
const HISTORY_PAGE: usize = 500;
/// Pages read at most (`HISTORY_PAGE` each).
const HISTORY_MAX_PAGES: u32 = 100;

/// The day trade history is read from: `since_ms`, no older than eToro's
/// window allows at `now_ms`.
pub(crate) fn history_from(since_ms: i64, now_ms: i64) -> i64 {
    since_ms.max(now_ms - HISTORY_WINDOW_MS)
}

/// Every position closed since the day of `since_ms` (clamped by
/// [`history_from`]), all pages, as one JSON array (rows kept as eToro's
/// text: numbers never pass through `f64`).
pub(crate) async fn trade_history(
    api: &dyn EtoroApi,
    since_ms: i64,
    now_ms: i64,
) -> Result<String, ExchangeError> {
    let day = super::market::iso(history_from(since_ms, now_ms).max(0));
    let day = &day[..10];
    let mut rows: Vec<String> = Vec::new();
    for page in 1..=HISTORY_MAX_PAGES {
        let path = api.account().path(
            &format!(
                "/api/v1/trading/info/trade/history?minDate={day}&pageSize={HISTORY_PAGE}&page={page}"
            ),
            &format!(
                "/api/v1/trading/info/trade/demo/history?minDate={day}&pageSize={HISTORY_PAGE}&page={page}"
            ),
        );
        let body = api.get(Pool::Info, &path).await?;
        let got: Vec<&RawValue> =
            serde_json::from_str(&body).map_err(|e| decode(format!("trade history: {e}")))?;
        let n = got.len();
        rows.extend(got.into_iter().map(|r| r.get().to_owned()));
        if n < HISTORY_PAGE {
            return Ok(format!("[{}]", rows.join(",")));
        }
    }
    Err(decode(format!(
        "trade history: more than {} rows since {day}",
        HISTORY_PAGE * HISTORY_MAX_PAGES as usize
    )))
}

pub(crate) fn parse_history_close(
    body: &str,
    position_id: i64,
) -> Result<Option<(Decimal, Decimal, Timestamp)>, ExchangeError> {
    Ok(parse_history_close_side(body, position_id)?.map(|(r, u, t, _)| (r, u, t)))
}

/// [`parse_history_close`] with the side that closed it: `Sell` for a
/// long, `Buy` for a short (`isBuy` false: a CFD short, demo 2026-12-17).
pub(crate) fn parse_history_close_side(
    body: &str,
    position_id: i64,
) -> Result<Option<(Decimal, Decimal, Timestamp, Side)>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        position_id: i64,
        #[serde(default = "default_true")]
        is_buy: bool,
        #[serde(borrow)]
        close_rate: &'a RawValue,
        #[serde(borrow)]
        units: &'a RawValue,
        close_timestamp: String,
    }
    let rows: Vec<Row> =
        serde_json::from_str(body).map_err(|e| decode(format!("trade history: {e}")))?;
    rows.iter()
        .find(|r| r.position_id == position_id)
        .map(|r| {
            Ok((
                raw_decimal(r.close_rate, "closeRate")?,
                raw_decimal(r.units, "units")?,
                Timestamp::from_millis(parse_iso(&r.close_timestamp)?),
                if r.is_buy { Side::Sell } else { Side::Buy },
            ))
        })
        .transpose()
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Account-specific paths.
struct Paths(Account);

impl Paths {
    fn open(&self) -> String {
        self.0.path(
            "/api/v2/trading/execution/orders",
            "/api/v2/trading/execution/demo/orders",
        )
    }
    fn cancel_open(&self, id: i64) -> String {
        self.0.path(
            &format!("/api/v2/trading/execution/orders/{id}"),
            &format!("/api/v2/trading/execution/demo/orders/{id}"),
        )
    }
    fn lookup(&self, id: i64) -> String {
        self.0.path(
            &format!("/api/v2/trading/info/orders:lookup?orderId={id}"),
            &format!("/api/v2/trading/info/demo/orders:lookup?orderId={id}"),
        )
    }
    fn close(&self, position: i64) -> String {
        self.0.path(
            &format!("/api/v1/trading/execution/market-close-orders/positions/{position}"),
            &format!("/api/v1/trading/execution/demo/market-close-orders/positions/{position}"),
        )
    }
    fn close_order(&self, id: i64) -> String {
        self.0.path(
            &format!("/api/v1/trading/info/real/close-orders/{id}"),
            &format!("/api/v1/trading/info/demo/close-orders/{id}"),
        )
    }
    fn position(&self, id: i64) -> String {
        self.0.path(
            &format!("/api/v2/trading/positions/{id}"),
            &format!("/api/v2/trading/demo/positions/{id}"),
        )
    }
    fn pnl(&self) -> String {
        self.0.path(
            "/api/v1/trading/info/real/pnl",
            "/api/v1/trading/info/demo/pnl",
        )
    }
    fn instrument_key(&self) -> &'static str {
        // The close body's field casing differs between the two (docs and
        // demo agree on it).
        match self.0 {
            Account::Real => "InstrumentId",
            Account::Demo => "InstrumentID",
        }
    }
}

fn number(d: Decimal) -> Result<serde_json::Value, ExchangeError> {
    // eToro takes JSON numbers; written from the decimal's text, so no
    // float rounding happens on our side.
    serde_json::from_str(&d.normalize().to_string()).map_err(|e| decode(e.to_string()))
}

/// What eToro leaves at least in a position after a partial close (its
/// refusal reads "remaining live position amount in dollars: 0.01 < 1",
/// demo 2026-11-18).
const MIN_REMAINDER_USD: Decimal = Decimal::ONE;

/// Which positions a market sell of `qty` closes, oldest first, and how
/// many units of the last one (`None`: all of it). Checked before anything
/// is sent, against eToro's rules for a partial close:
///
/// - units are rounded down to the instrument's step (eToro's positions
///   carry 6 decimals; it publishes none);
/// - one that would leave less than $1 closes the whole position instead
///   (eToro refuses the crumb, and a crumb can never be sold on its own);
/// - one that would deduct less than the minimum position amount
///   (`min_notional`; eToro: "deducted equity … under the allowed
///   MinPositionAmount") is refused here, as a rejection the strategy
///   handles, rather than by eToro after the fact.
///
/// The value checks use the last close; with none yet, eToro decides.
pub(crate) fn close_plan<'a>(
    free: &'a [EtoroPosition],
    qty: Decimal,
    inst: &Instrument,
    last_close: Option<Price>,
) -> Result<Vec<(&'a EtoroPosition, Option<Decimal>)>, ExchangeError> {
    let total: Decimal = free.iter().map(|p| p.units).sum();
    let mut left = if qty == total {
        total
    } else {
        inst.round_qty(Qty::new(qty)).get()
    };
    let mut plan = Vec::new();
    for p in free {
        if left <= Decimal::ZERO {
            break;
        }
        if left >= p.units {
            plan.push((p, None));
            left -= p.units;
            continue;
        }
        if let Some(px) = last_close.map(|c| c.get()) {
            if (p.units - left) * px < MIN_REMAINDER_USD {
                plan.push((p, None));
                break;
            }
            if left * px < inst.min_notional.get() {
                return Err(ExchangeError::Rejected(
                    "eToro refuses a partial close under its minimum position amount",
                ));
            }
        }
        plan.push((p, Some(left)));
        break;
    }
    Ok(plan)
}

/// Oldest-first positions whose units add up to exactly `qty` (a
/// take-profit closes a position whole), if a prefix does.
fn exact_prefix(positions: &[EtoroPosition], qty: Decimal) -> Option<Vec<&EtoroPosition>> {
    let mut sum = Decimal::ZERO;
    let mut out = Vec::new();
    for p in positions {
        if sum == qty {
            break;
        }
        sum += p.units;
        out.push(p);
    }
    (sum == qty && !out.is_empty()).then_some(out)
}

#[async_trait]
impl Broker for EtoroBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        let Some((_, etoro_id)) = self.instruments.get(&order.instrument).cloned() else {
            return Err(ExchangeError::UnknownInstrument(order.instrument.clone()));
        };
        if self.open.iter().any(|o| o.order.id == order.id) {
            return Err(ExchangeError::DuplicateOrder(order.id.clone()));
        }
        // Same refusals as the backtest's model (invariant 3).
        crate::paper::FillModel::accepts(&crate::paper::TouchFillModel, &order)
            .map_err(ExchangeError::Rejected)?;
        crate::check_reduce_only(self.position(&order.instrument).qty().get(), &order)?;
        self.check_cap(&order).await?;
        let base_id = self.client_order_id(&order.id);
        let paths = self.paths();
        let held = self.position(&order.instrument).qty().get();
        if self.cfd()
            && (held.is_sign_negative() && !held.is_zero()
                || order.side == Side::Sell && held.is_zero())
        {
            let legs = self.short_legs(&order, etoro_id, held, &base_id).await?;
            let id = order.id.clone();
            self.open.push(Live {
                order,
                legs,
                cancelling: false,
            });
            return Ok(id);
        }
        let legs = match order.side {
            Side::Buy => {
                let mut body = serde_json::json!({
                    "action": "open", "transaction": "buy", "instrumentId": etoro_id,
                    "settlementType": "real", "leverage": 1, "orderCurrency": "usd",
                });
                // A buy limit at or above the last close is marketable: a
                // market order (eToro's `mit` above the market would wait
                // for the price to *rise* to it, like a buy-stop — seen on
                // demo 2026-11-18). Below it, `mit` waits for the fall.
                let resting = match order.kind {
                    OrderKind::Limit { price, .. } => self
                        .last_close
                        .get(&order.instrument)
                        .is_none_or(|c| price < *c)
                        .then_some(price),
                    _ => None,
                };
                match resting {
                    Some(price) => {
                        body["orderType"] = "mit".into();
                        body["triggerRate"] = number(price.get())?;
                    }
                    None => body["orderType"] = "mkt".into(),
                }
                match order.size {
                    Size::Quote(n) => body["amount"] = number(n.get())?,
                    Size::Base(q) => body["units"] = number(q.get())?,
                }
                vec![
                    self.send(&base_id, &order, &paths.open(), body, LegKind::Open)
                        .await?,
                ]
            }
            Side::Sell => {
                let Size::Base(qty) = order.size else {
                    return Err(ExchangeError::Rejected("a sell is sized in units"));
                };
                let held = self.position(&order.instrument).qty().get();
                if qty.get() > held {
                    return Err(ExchangeError::Rejected("sell exceeds holding"));
                }
                let free: Vec<EtoroPosition> = self
                    .free_positions(etoro_id)
                    .await?
                    .into_iter()
                    .filter(|p| !p.short)
                    .collect();
                let resting = match order.kind {
                    // At or below the last close a limit sell is
                    // marketable: closed at market, as the model fills it.
                    OrderKind::Limit { price, .. } => self
                        .last_close
                        .get(&order.instrument)
                        .is_none_or(|c| price > *c)
                        .then_some(price),
                    _ => None,
                };
                let mut legs = Vec::new();
                if let Some(rate) = resting {
                    let chosen = exact_prefix(&free, qty.get()).ok_or(ExchangeError::Rejected(
                        "an eToro limit sell must close whole positions (oldest first)",
                    ))?;
                    for (k, p) in chosen.into_iter().enumerate() {
                        let cid = format!("{base_id}.t{k}");
                        let body = serde_json::json!({ "takeProfitRate": number(rate.get())? });
                        legs.push(
                            self.send(
                                &cid,
                                &order,
                                &paths.position(p.position_id),
                                body,
                                LegKind::TakeProfit {
                                    position_id: p.position_id,
                                    rate: rate.get(),
                                },
                            )
                            .await?,
                        );
                    }
                } else {
                    let total: Decimal = free.iter().map(|p| p.units).sum();
                    if qty.get() > total {
                        return Err(ExchangeError::Rejected(
                            "units held under a take-profit; cancel it first",
                        ));
                    }
                    let (inst, _) = self.instruments[&order.instrument].clone();
                    let plan = close_plan(
                        &free,
                        qty.get(),
                        &inst,
                        self.last_close.get(&order.instrument).copied(),
                    )?;
                    for (k, (p, deduct)) in plan.into_iter().enumerate() {
                        let mut body = serde_json::json!({ paths.instrument_key(): etoro_id });
                        if let Some(d) = deduct {
                            body["UnitsToDeduct"] = number(d)?;
                        }
                        let cid = format!("{base_id}.c{k}");
                        legs.push(
                            self.send(
                                &cid,
                                &order,
                                &paths.close(p.position_id),
                                body,
                                LegKind::Close,
                            )
                            .await?,
                        );
                    }
                }
                if legs.is_empty() {
                    return Err(ExchangeError::Rejected("no eToro position to close"));
                }
                legs
            }
        };
        let id = order.id.clone();
        self.open.push(Live {
            order,
            legs,
            cancelling: false,
        });
        Ok(id)
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        let Some(idx) = self
            .open
            .iter()
            .position(|o| o.order.id == id && !o.cancelling)
        else {
            return Err(ExchangeError::UnknownOrder(id));
        };
        if self.open[idx].order.kind == OrderKind::Market {
            // Market orders fill or end by themselves.
            return Err(ExchangeError::Rejected(
                "eToro market orders can't be cancelled",
            ));
        }
        let paths = self.paths();
        for leg in self.open[idx].legs.clone() {
            let reply = match leg.kind {
                LegKind::Open => {
                    self.api
                        .delete(Pool::Trading, &paths.cancel_open(leg.order_id))
                        .await?
                }
                LegKind::TakeProfit { position_id, .. } => {
                    self.api
                        .patch(
                            Pool::Info,
                            &paths.position(position_id),
                            serde_json::json!({ "clearTakeProfit": true }),
                        )
                        .await?
                }
                LegKind::Close => continue,
            };
            // Accepted only: the outcome is read at settle (a cancel can
            // lose the race to a fill, which is then reported).
            ok("cancel", reply)?;
        }
        self.open[idx].cancelling = true;
        Ok(())
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        if let MarketEvent::Candle(c) = event {
            self.last_close.insert(c.instrument.clone(), c.close);
        }
        if let Some((cap, _)) = self.cap.as_mut() {
            cap.observe(event);
        }
        if let MarketEvent::CorporateAction(bot_core::CorpAction::Split(s)) = event
            && self.instruments.contains_key(&s.instrument)
            && !self.delivered.iter().any(|(d, _)| d == s)
        {
            // Booked below once nothing on it is working, or before a fill
            // stamped after it (module docs, Splits).
            let reference = self.last_close.get_mut(&s.instrument).map(|px| {
                *px = Price::new(px.get() / s.ratio);
                *px
            });
            self.delivered.push((s.clone(), reference));
            if !self.splits.contains(s) {
                self.splits.push(s.clone());
            }
            self.pending_splits.push(s.clone());
            self.refresh_position(&s.instrument).await?;
        }
        // One portfolio read serves every resting leg (take-profits, and
        // `mit`s that may have triggered).
        let resting = self.open.iter().any(|o| {
            o.order.kind != OrderKind::Market && o.legs.iter().any(|l| l.kind != LegKind::Close)
        });
        let portfolio = if resting {
            let body = self.api.get(Pool::Info, &self.paths().pnl()).await?;
            Some(Portfolio::parse(&body, self.cfd())?)
        } else {
            None
        };
        let mut fills = Vec::new();
        let mut i = 0;
        while i < self.open.len() {
            let mut k = 0;
            while k < self.open[i].legs.len() {
                match self.poll_leg(i, k, &portfolio).await? {
                    Some(new) => {
                        fills.extend(new);
                        self.open[i].legs.remove(k);
                    }
                    None => k += 1,
                }
            }
            if self.open[i].legs.is_empty() {
                self.open.remove(i);
            } else {
                i += 1;
            }
        }
        if let Some((cap, _)) = self.cap.as_mut() {
            cap.sync(self.open.iter().map(|o| &o.order.id)).await;
        }
        // Idempotent: a split booked at start comes back as `None`.
        let idle: Vec<Split> = self
            .pending_splits
            .iter()
            .filter(|s| !self.open.iter().any(|o| o.order.instrument == s.instrument))
            .cloned()
            .collect();
        for s in &idle {
            self.book_split(s).await?;
        }
        for f in &fills {
            self.refresh_position(&f.instrument).await?;
        }
        if let MarketEvent::Candle(c) = event
            && self.account_check
            && self.open.is_empty()
            && fills.is_empty()
            && self.checked_at.is_none_or(|t| c.close_time > t)
        {
            self.checked_at = Some(c.close_time);
            let body = self.api.get(Pool::Info, &self.paths().pnl()).await?;
            let positions = parse_positions(&body, self.cfd())?;
            // A position of ours eToro closed (a short's mandatory stop
            // loss, the app): booked from the trade history as at start,
            // and delivered like any fill, before the comparison.
            let universe: Vec<(Instrument, i64)> = self.instruments.values().cloned().collect();
            let outside = record_outside_closes(
                &*self.api,
                &universe,
                &*self.books,
                &positions,
                now_millis(),
            )
            .await?;
            for f in &outside {
                if let Some(p) = self.books.get_holding(&f.instrument).await? {
                    self.positions.insert(f.instrument.clone(), p);
                }
            }
            fills.extend(outside);
            let instruments: Vec<(InstrumentId, i64)> = self
                .instruments
                .iter()
                .map(|(id, (_, etoro_id))| (id.clone(), *etoro_id))
                .collect();
            for (id, etoro_id) in instruments {
                let held = self.position(&id).qty().get();
                account_matches(&id, held, etoro_id, &positions, &self.splits, c.close_time)?;
            }
        }
        fills.sort_by_key(|f| f.ts);
        Ok(fills)
    }

    fn position(&self, instrument: &InstrumentId) -> Position {
        self.positions
            .get(instrument)
            .cloned()
            .unwrap_or_else(|| Position::flat(instrument.clone()))
    }

    fn open_orders(&self) -> Vec<Order> {
        self.open
            .iter()
            .filter(|o| !o.cancelling)
            .map(|o| o.order.clone())
            .collect()
    }

    fn cancelling_orders(&self) -> Vec<Order> {
        self.open
            .iter()
            .filter(|o| o.cancelling)
            .map(|o| o.order.clone())
            .collect()
    }

    fn client_order_id(&self, id: &OrderId) -> String {
        if id.as_str().starts_with(crate::binance::CLIENT_ID_PREFIX) {
            id.to_string()
        } else {
            format!("{}-{}", self.run_tag, id)
        }
    }

    fn take_recovered_fills(&mut self) -> Vec<Fill> {
        std::mem::take(&mut self.recovered)
    }
}

/// Settles every unfinished journal row on `instruments` (strategy state
/// doesn't own leftover orders, so resting ones are cancelled): a row with
/// no eToro id can't be looked up (lookup by request id answers 404) and
/// is closed with a warning; an opening order still waiting for its
/// trigger or the market is cancelled, then polled to its end and its fills
/// recorded; a close is polled to its end, except one eToro queued for the
/// market's open (status 11, WaitingForMarket: a weekend), which is left
/// working, its row open, for [`EtoroBroker::open`] to take over (eToro
/// offers no cancel for a close order; until it runs the account still
/// holds its units, as the books do); a take-profit (`.t<k>`, id =
/// position) is cleared if its position is open, else its close recorded
/// from trade history (fee unknown). The fills found are recorded in time
/// order, each of `splits` (the run's list; those at or before now on
/// `instruments`) booked just before the first fill stamped at or after
/// its `at`, the rest after the last fill: an order that executed before
/// a split while the bot was down is stored on the old scale before the
/// split rescales the holding, one after it on the new scale (module
/// docs, Splits). Then positions closed outside the bot are booked and
/// the start is refused if the books and the account's real positions
/// differ.
pub async fn reconcile(
    api: &dyn EtoroApi,
    instruments: &[(Instrument, i64)],
    books: &dyn Books,
    retry: std::time::Duration,
    splits: &[Split],
) -> Result<Vec<Fill>, ExchangeError> {
    let paths = Paths(api.account());
    let cfd = cfd_run(instruments);
    let by_id: HashMap<&InstrumentId, &Instrument> =
        instruments.iter().map(|(i, _)| (&i.id, i)).collect();
    // Fills found and rows they end, recorded once every row is read:
    // in time order, each split booked between the fills it separates.
    let mut found = Vec::new();
    let mut ended = Vec::new();
    for row in books.unfinished_orders().await? {
        let Some(inst) = by_id.get(&row.instrument) else {
            continue;
        };
        let JournalOrder {
            client_order_id,
            venue_order_id,
            ..
        } = &row;
        let Some(order_id) = venue_order_id else {
            tracing::warn!(order = %client_order_id, "eToro order without an id (reply lost): can't be looked up; closed");
            books.mark_closed(client_order_id).await?;
            continue;
        };
        let oid = OrderId::new(client_order_id.clone()).map_err(|e| decode(e.to_string()))?;
        if client_order_id.contains(".t") {
            let body = api.get(Pool::Info, &paths.pnl()).await?;
            let open = parse_positions(&body, cfd)?
                .into_iter()
                .any(|p| p.position_id == *order_id);
            if open {
                ok(
                    "clear take-profit",
                    api.patch(
                        Pool::Info,
                        &paths.position(*order_id),
                        serde_json::json!({ "clearTakeProfit": true }),
                    )
                    .await?,
                )?;
            } else {
                let now = now_millis();
                let body = trade_history(api, now - 7 * 86_400_000, now).await?;
                if let Some((rate, units, ts)) = parse_history_close(&body, *order_id)? {
                    tracing::warn!(
                        position = order_id,
                        "take-profit closed while the bot was down; fee unknown, booked as 0"
                    );
                    let fill = Fill::new(FillSpec {
                        order_id: oid.clone(),
                        instrument: inst.id.clone(),
                        side: Side::Sell,
                        qty: Qty::new(units),
                        price: Price::new(rate),
                        fee: Fee::Quote(Notional::ZERO),
                        liquidity: Liquidity::Taker,
                        ts,
                    })
                    .map_err(|e| decode(e.to_string()))?;
                    found.push(Recovered {
                        inst: (*inst).clone(),
                        venue_id: format!("close-0-{order_id}"),
                        client: client_order_id.clone(),
                        fill,
                    });
                }
            }
            ended.push(client_order_id.clone());
            continue;
        }
        let close = client_order_id.contains(".c");
        if !close {
            // A `mit` still waiting is cancelled below; one that already
            // triggered runs under another id (see `triggered_execution`).
            let body = api.get(Pool::Info, &paths.lookup(*order_id)).await?;
            if parse_open(&body, &oid, &inst.id)?.0 == 12 {
                let pnl = api.get(Pool::Info, &paths.pnl()).await?;
                if !parse_pending(&pnl)?.contains(order_id) {
                    let etoro_id = instruments
                        .iter()
                        .find(|(i, _)| i.id == inst.id)
                        .map_or(0, |(_, e)| *e);
                    let mut seen = std::collections::HashSet::new();
                    match triggered_execution(
                        api,
                        &paths,
                        *order_id,
                        etoro_id,
                        &parse_positions(&pnl, cfd)?,
                        &mut seen,
                    )
                    .await?
                    {
                        Some(exec) => {
                            for (venue_id, fill) in parse_open(&exec, &oid, &inst.id)?.2 {
                                found.push(Recovered {
                                    inst: (*inst).clone(),
                                    venue_id,
                                    client: client_order_id.clone(),
                                    fill,
                                });
                            }
                        }
                        None => {
                            tracing::warn!(order = %client_order_id, "eToro mit gone from the waiting list without a position found; closed")
                        }
                    }
                    ended.push(client_order_id.clone());
                    continue;
                }
            }
        }
        let mut done = false;
        for attempt in 0..20 {
            let (status, _, fills) = if close {
                let body = api.get(Pool::Info, &paths.close_order(*order_id)).await?;
                parse_close(&body, &oid, inst, row.side)?
            } else {
                let body = api.get(Pool::Info, &paths.lookup(*order_id)).await?;
                parse_open(&body, &oid, &inst.id)?
            };
            if terminal(status) {
                for (venue_id, fill) in fills {
                    found.push(Recovered {
                        inst: (*inst).clone(),
                        venue_id,
                        client: client_order_id.clone(),
                        fill,
                    });
                }
                ended.push(client_order_id.clone());
                done = true;
                break;
            }
            if close && status == 11 {
                tracing::info!(order = %client_order_id, "eToro close waits for the market to open; left working");
                done = true;
                break;
            }
            // Waiting for a trigger (12) or the market (11): cancel.
            if attempt == 0 && !close && matches!(status, 11 | 12) {
                ok(
                    "cancel",
                    api.delete(Pool::Trading, &paths.cancel_open(*order_id))
                        .await?,
                )?;
            }
            tokio::time::sleep(retry).await;
        }
        if !done {
            return Err(decode(format!(
                "eToro order {client_order_id} still in flight; retry when it ends"
            )));
        }
    }
    let mut recovered = record_recovered(books, splits, found).await?;
    for row in &ended {
        books.mark_closed(row).await?;
    }
    // Splits since then (each booked once; none for one older than the
    // books), before the account is compared.
    let now = Timestamp::from_millis(now_millis());
    let mut due: Vec<&Split> = splits
        .iter()
        .filter(|s| s.at <= now && by_id.contains_key(&s.instrument))
        .collect();
    due.sort_by_key(|s| s.at);
    for s in due {
        if books.record_split(s).await?.is_some() {
            tracing::info!(instrument = %s.instrument, ratio = %s.ratio, "split booked");
        }
    }
    let body = api.get(Pool::Info, &paths.pnl()).await?;
    let positions = parse_positions(&body, cfd)?;
    recovered
        .extend(record_outside_closes(api, instruments, books, &positions, now_millis()).await?);
    for (inst, etoro_id) in instruments {
        let held = books
            .get_holding(&inst.id)
            .await?
            .map_or(Decimal::ZERO, |p| p.qty().get());
        account_matches(
            &inst.id,
            held,
            *etoro_id,
            &positions,
            splits,
            Timestamp::from_millis(now_millis()),
        )?;
    }
    Ok(recovered)
}

/// A fill [`reconcile`] found for an unfinished journal row.
struct Recovered {
    inst: Instrument,
    venue_id: String,
    client: String,
    fill: Fill,
}

/// Records `found` once each, in time order (a stable sort: one order's
/// fills keep eToro's order), each split of `splits` stamped at or before
/// a fill booked first (`Ledger::record_split`: idempotent, nothing for a
/// split older than the books). A fill stamped before a split the books
/// already hold is refused: its units are on the old scale, the holding
/// on the new one, and folding it in would mix them (startup reconciles
/// every row before booking, so only books sorted by hand or written by
/// another version get here). Returns the fills newly recorded.
async fn record_recovered(
    books: &dyn Books,
    splits: &[Split],
    mut found: Vec<Recovered>,
) -> Result<Vec<Fill>, ExchangeError> {
    if found.is_empty() {
        return Ok(Vec::new());
    }
    found.sort_by_key(|r| r.fill.ts);
    let stored = books.all_splits().await?;
    let mut ordered: Vec<&Split> = splits.iter().collect();
    ordered.sort_by_key(|s| s.at);
    let mut out = Vec::new();
    for r in found {
        let id = &r.inst.id;
        if let Some(s) = stored
            .iter()
            .find(|s| s.instrument == *id && r.fill.ts < s.at)
        {
            return Err(decode(format!(
                "{id}: eToro order {} filled at {} (old scale), before the split at {} \
                 the books already hold; sort the books by hand",
                r.client,
                r.fill.ts.as_millis(),
                s.at.as_millis()
            )));
        }
        for s in ordered
            .iter()
            .filter(|s| s.instrument == *id && s.at <= r.fill.ts)
        {
            if books.record_split(s).await?.is_some() {
                tracing::info!(instrument = %s.instrument, ratio = %s.ratio, "split booked");
            }
        }
        if books
            .record_venue_fill(&r.fill, &r.inst, &r.venue_id, &r.client)
            .await?
            .is_some()
        {
            out.push(r.fill);
        }
    }
    Ok(out)
}

/// Positions the books hold that the account no longer has were closed
/// outside the bot (the eToro app, a stop loss, eToro itself), found at
/// start and at each account check during the run. Each one
/// found in eToro's trade history (the last year) is booked as a sell at
/// its close rate, fee 0 (unknown: history reports none), venue id
/// `close-0-<position>`, client order id `outside-<position>`, with a
/// warning; the fills go to the strategy like other recovered ones. One
/// not in the history is left alone: [`account_matches`] then refuses the
/// start, as before. Positions opened outside stay refused: they aren't
/// the bot's to sell.
///
/// A partial close by the bot is booked under the child position eToro
/// split off (`close-<order>-<child>`), so units are counted against the
/// parent ([`super::audit::parents`], from the same history): else a
/// parent later closed whole would look partly open, and its last close
/// would be booked a second time. A trade stamped before a stored split
/// counts × its ratio ([`super::audit::split_scaled`]), as the holding.
async fn record_outside_closes(
    api: &dyn EtoroApi,
    instruments: &[(Instrument, i64)],
    books: &dyn Books,
    positions: &[EtoroPosition],
    now_ms: i64,
) -> Result<Vec<Fill>, ExchangeError> {
    let trades = books.all_trades().await?;
    let splits = books.all_splits().await?;
    // Books' units per position no longer in the account; `rows` = the
    // trade history, to count partial closes against their parent.
    let gone_with = |rows: &[super::audit::HistoryRow]| {
        let mut gone: Vec<(&Instrument, i64, Decimal)> = Vec::new();
        for (inst, etoro_id) in instruments {
            let ours: Vec<_> = trades
                .iter()
                .filter(|t| t.fill.instrument == inst.id)
                .collect();
            let parent = super::audit::parents(
                ours.iter().filter_map(|t| t.venue_trade_id.as_deref()),
                rows,
            );
            let mut units: std::collections::BTreeMap<i64, Decimal> = Default::default();
            for t in &ours {
                let Some(pid) = t
                    .venue_trade_id
                    .as_deref()
                    .and_then(super::audit::position_of)
                else {
                    continue;
                };
                let u = units
                    .entry(parent.get(&pid).copied().unwrap_or(pid))
                    .or_default();
                // Opened +, closed −, whichever side (a short opens with
                // a sell).
                let qty =
                    super::audit::split_scaled(t.fill.qty.get(), &inst.id, t.fill.ts, &splits);
                if super::audit::is_open_trade(t.venue_trade_id.as_deref()) {
                    *u += qty;
                } else {
                    *u -= qty;
                }
            }
            for (pid, u) in units {
                let open = positions
                    .iter()
                    .any(|p| p.position_id == pid && p.etoro_id == *etoro_id);
                if u > Decimal::ZERO && !open {
                    gone.push((inst, pid, u));
                }
            }
        }
        gone
    };
    // The history is read only when something looks closed outside.
    if gone_with(&[]).is_empty() {
        return Ok(Vec::new());
    }
    let history = trade_history(api, now_ms - HISTORY_WINDOW_MS, now_ms).await?;
    let gone = gone_with(&super::audit::parse_history(&history)?);
    let mut out = Vec::new();
    for (inst, pid, held) in gone {
        let Some((rate, units, ts, side)) = parse_history_close_side(&history, pid)? else {
            continue;
        };
        let units = units.min(held);
        let client = format!("outside-{pid}");
        tracing::warn!(
            instrument = %inst.id,
            position = pid,
            "position closed outside the bot; booked from eToro's trade history, fee unknown (0)"
        );
        crate::metrics::mismatch(inst.id.venue(), "outside_close");
        let fill = Fill::new(FillSpec {
            order_id: OrderId::new(client.clone()).map_err(|e| decode(e.to_string()))?,
            instrument: inst.id.clone(),
            side,
            qty: Qty::new(units),
            price: Price::new(rate),
            fee: Fee::Quote(Notional::ZERO),
            liquidity: Liquidity::Taker,
            ts,
        })
        .map_err(|e| decode(e.to_string()))?;
        if books
            .record_venue_fill(&fill, inst, &format!("close-0-{pid}"), &client)
            .await?
            .is_some()
        {
            out.push(fill);
        }
    }
    Ok(out)
}

/// Errors unless the account's real units on `etoro_id` equal the books'
/// `held`. The bot needs its symbols to itself: a sell closes the
/// account's oldest positions, so a position it didn't open would be
/// sold as its own; and after a split eToro changes the units while the
/// books can't.
pub(crate) fn account_matches(
    id: &InstrumentId,
    held: Decimal,
    etoro_id: i64,
    positions: &[EtoroPosition],
    splits: &[Split],
    now: Timestamp,
) -> Result<(), ExchangeError> {
    let differs = account_differs(id, held, etoro_id, positions, splits, now);
    if differs.is_err() {
        crate::metrics::mismatch(id.venue(), "position");
    }
    differs
}

/// [`account_matches`]'s comparison, without the metric.
fn account_differs(
    id: &InstrumentId,
    held: Decimal,
    etoro_id: i64,
    positions: &[EtoroPosition],
    splits: &[Split],
    now: Timestamp,
) -> Result<(), ExchangeError> {
    // Signed: a CFD short counts negative, as in the books.
    let venue: Decimal = positions
        .iter()
        .filter(|p| p.etoro_id == etoro_id)
        .map(EtoroPosition::signed_units)
        .sum();
    if let Some(s) = split_in_flight(id, held, venue, splits, now) {
        tracing::debug!(
            instrument = %id,
            books = %held,
            account = %venue,
            ratio = %s.ratio,
            "books and account differ by a recent split: waiting for both to apply it"
        );
        return Ok(());
    }
    if held.is_sign_negative() != venue.is_sign_negative() && !held.is_zero() && !venue.is_zero() {
        return Err(decode(format!(
            "{id}: the books hold {held} but the eToro account {venue}: opposite sides"
        )));
    }
    // From here on both are on one side (or one is flat): compare sizes.
    let (held, venue) = (held.abs(), venue.abs());
    if held > venue {
        return Err(decode(format!(
            "{id}: the books hold {held} but the eToro account only {venue}: \
             positions were closed outside the bot"
        )));
    }
    if held < venue {
        return Err(decode(format!(
            "{id}: the eToro account holds {venue} but the books only {held}: \
             a stock split or other corporate action changed the units, or \
             positions were opened outside the bot (it needs its symbols to \
             itself); stopped rather than sell the wrong amount"
        )));
    }
    Ok(())
}

/// How long around a split's time the books and the account may differ
/// by exactly its ratio ([`account_matches`], the audit): 7 days.
pub(crate) const SPLIT_GRACE_MS: i64 = 7 * 24 * 3_600_000;

/// The split of `splits` on `id`, within [`SPLIT_GRACE_MS`] of `now`,
/// whose ratio is exactly what separates the books' `held` from the
/// account's `venue` units (`held` = `venue` × ratio or `venue` = `held`
/// × ratio; signed); `None` when they are equal or differ otherwise.
/// eToro adjusts the units at a moment of its own (overnight after the
/// last old-scale session, we expect; unmeasured), the books at the
/// split's time: within the grace either side may still be on the old
/// scale, which is a wait, not a mismatch. Shared by [`account_matches`]
/// and the audit (`super::audit`) so both accept the same window.
pub(crate) fn split_in_flight<'a>(
    id: &InstrumentId,
    held: Decimal,
    venue: Decimal,
    splits: &'a [Split],
    now: Timestamp,
) -> Option<&'a Split> {
    if held == venue {
        return None;
    }
    splits.iter().find(|s| {
        s.instrument == *id
            && (now.as_millis() - s.at.as_millis()).abs() <= SPLIT_GRACE_MS
            && (held == venue * s.ratio || held * s.ratio == venue)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_db::TempDb;
    use bot_core::{AssetClass, InstrumentSpec, OrderSpec};
    use rust_decimal_macros::dec;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Trade history pages: `rows[k]` answers page k + 1; paths recorded.
    struct History {
        pages: Vec<String>,
        asked: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl EtoroApi for History {
        fn account(&self) -> Account {
            Account::Demo
        }
        async fn get(&self, pool: Pool, path: &str) -> Result<String, ExchangeError> {
            assert_eq!(pool, Pool::Info);
            self.asked.lock().unwrap().push(path.to_owned());
            let page: usize = path.rsplit("page=").next().unwrap().parse().unwrap();
            Ok(self
                .pages
                .get(page - 1)
                .cloned()
                .unwrap_or_else(|| "[]".into()))
        }
        async fn post(
            &self,
            _: Pool,
            _: &str,
            _: serde_json::Value,
        ) -> Result<Reply, ExchangeError> {
            unreachable!()
        }
        async fn delete(&self, _: Pool, _: &str) -> Result<Reply, ExchangeError> {
            unreachable!()
        }
        async fn patch(
            &self,
            _: Pool,
            _: &str,
            _: serde_json::Value,
        ) -> Result<Reply, ExchangeError> {
            unreachable!()
        }
    }

    /// Live: the demo account's whole history since 2026-11-01 in one
    /// read, more than eToro's default page of 20 (`cargo test -p exchange
    /// live_trade_history -- --ignored`, keys from env).
    #[tokio::test]
    #[ignore = "needs eToro demo keys and network"]
    async fn live_trade_history() {
        let client = crate::etoro::EtoroClient::new(
            crate::etoro::REST_URL,
            crate::etoro::EtoroKeys::from_env().unwrap(),
            Account::Demo,
            std::time::Duration::from_secs(10),
        );
        let body = trade_history(&client, 1_793_491_200_000, now_millis())
            .await
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert!(rows.len() > 20, "{} rows", rows.len());
    }

    /// A full first page (500 rows) asks for the next; the short second
    /// one ends it: 503 rows, eToro's number text kept exactly. `minDate`
    /// older than a year is moved up to 364 days before now.
    #[tokio::test]
    async fn trade_history_reads_every_page_within_a_year() {
        let row = |i: usize| format!(r#"{{"positionId":{i},"closeRate":0.1000000001,"units":1}}"#);
        let page =
            |r: std::ops::Range<usize>| format!("[{}]", r.map(row).collect::<Vec<_>>().join(","));
        let api = History {
            pages: vec![page(0..500), page(500..503)],
            asked: Mutex::new(Vec::new()),
        };
        // now = 2026-12-07 00:00 UTC; asked from 2020-01-01 (ms 1_577_836_800_000).
        let now = 1_796_601_600_000;
        let body = trade_history(&api, 1_577_836_800_000, now).await.unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(rows.len(), 503);
        assert!(body.contains("0.1000000001"));
        let asked = api.asked.lock().unwrap();
        assert_eq!(
            *asked,
            [
                "/api/v1/trading/info/trade/demo/history?minDate=2025-12-08&pageSize=500&page=1",
                "/api/v1/trading/info/trade/demo/history?minDate=2025-12-08&pageSize=500&page=2",
            ]
        );
    }

    /// Replies from the demo account, 2026-11-18 (trimmed).
    const OPEN_ACK: &str = r#"{"token":"2510f263","orderId":394898072,"referenceId":"81516bcb"}"#;
    const LOOKUP_FILLED: &str = r#"{"accountId":17799278,"orderId":394898072,"action":"open","transaction":"buy","type":"mkt","status":{"id":3,"name":"Filled","errorCode":0},"asset":{"symbol":"BTC","instrumentId":100000,"settlementType":"REAL","leverage":1,"side":"long"},"requestedAmount":19.98,"positionExecutions":[{"positionId":3644945509,"state":"open","remainingUnits":0.000314,"openingData":{"openTime":"2026-11-17T18:18:57.227Z","orderId":394898072,"executionTime":"2026-11-17T18:18:57.373Z","units":0.000314,"avgPrice":63638.48,"fees":0.2,"taxes":0.0}}]}"#;
    const PNL: &str = r#"{"clientPortfolio":{"positions":[{"positionID":3644945509,"openDateTime":"2026-11-17T18:18:57.373Z","openRate":63638.48,"instrumentID":100000,"isBuy":true,"amount":19.98,"leverage":1,"units":0.000314,"settlementTypeID":1},{"positionID":7,"openDateTime":"2026-11-10T00:00:00Z","instrumentID":100000,"isBuy":true,"leverage":2,"units":1,"settlementTypeID":0}],"credit":99979.82}}"#;
    const CLOSE_ACK: &str = r#"{"orderForClose":{"positionID":3644945509,"instrumentID":100000,"orderID":394881160,"orderType":19,"statusID":1},"token":"b9c8"}"#;
    const CLOSE_FILLED: &str = r#"{"token":"b9c8","orderID":394881160,"statusID":3,"errorCode":0,"instrumentID":100000,"proceeds":19.79,"positions":[{"positionID":3644945509,"occurred":"2026-11-17T18:19:26.93Z","rate":63658.09,"units":0.000314,"conversionRate":1.0,"amount":19.98},{"positionID":3644945509}]}"#;
    const CLOSE_REJECTED: &str = r#"{"orderID":394881158,"statusID":4,"errorCode":776,"errorMessage":"Calculated deducted equity: 7.25 USD, is under the allowed MinPoisitionAmount","proceeds":0.0,"positions":[]}"#;

    #[derive(Default)]
    struct Fake {
        replies: Mutex<VecDeque<(u16, String)>>,
        sent: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl Fake {
        fn reply(&self, status: u16, body: &str) {
            self.replies
                .lock()
                .unwrap()
                .push_back((status, body.to_owned()));
        }
        fn next(&self, what: &str, path: &str) -> Reply {
            self.sent
                .lock()
                .unwrap()
                .push((path.to_owned(), what.to_owned()));
            let (status, body) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("canned reply");
            Reply { status, body }
        }
    }

    #[async_trait]
    impl EtoroApi for Fake {
        fn account(&self) -> Account {
            Account::Demo
        }
        async fn get(&self, _: Pool, path: &str) -> Result<String, ExchangeError> {
            ok(path, self.next("", path))
        }
        async fn post(
            &self,
            _: Pool,
            path: &str,
            body: serde_json::Value,
        ) -> Result<Reply, ExchangeError> {
            Ok(self.next(&body.to_string(), path))
        }
        async fn delete(&self, _: Pool, path: &str) -> Result<Reply, ExchangeError> {
            Ok(self.next("DELETE", path))
        }
        async fn patch(
            &self,
            _: Pool,
            path: &str,
            body: serde_json::Value,
        ) -> Result<Reply, ExchangeError> {
            Ok(self.next(&body.to_string(), path))
        }
    }

    fn btc() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "etoro:BTC".parse().unwrap(),
            class: AssetClass::Spot,
            base: bot_core::Asset::new("BTC").unwrap(),
            quote: bot_core::Asset::new("USD").unwrap(),
            tick_size: Price::new(dec!(0.00000001)),
            lot_size: Qty::new(dec!(0.00000001)),
            min_qty: Qty::new(dec!(0.00000001)),
            min_notional: Notional::new(dec!(10)),
            price_band: None,
            max_open_orders: None,
            max_open_stops: None,
        })
        .unwrap()
    }

    fn order(id: &str, side: Side, size: Size) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(id).unwrap(),
            instrument: btc().id.clone(),
            side,
            size,
            kind: OrderKind::Market,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap()
    }

    fn tick() -> MarketEvent {
        MarketEvent::SessionOpen {
            venue: "etoro".parse().unwrap(),
            ts: Timestamp::from_millis(0),
        }
    }

    /// A position closed in the eToro app while the bot was down: the
    /// books hold it (bought 0.000314 @ 63,638.48, fee 0.2), the account
    /// doesn't, the trade history has its close @ 63,700. Reconcile books
    /// the sell (fee 0) instead of refusing the start: flat, realized =
    /// 0.000314 × 63,700 − (19.98248272 + 0.2) = 20.0018 − 20.18248272 =
    /// −0.18068272. Not in the history → refused, as before.
    #[tokio::test]
    async fn reconcile_books_a_close_made_outside_the_bot() {
        use storage::{HoldingRepository, Ledger};
        let db = TempDb::new().await;
        let buy = Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btc().id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(0.000314)),
            price: Price::new(dec!(63638.48)),
            fee: Fee::Quote(Notional::new(dec!(0.2))),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1_000),
        })
        .unwrap();
        db.store
            .record_venue_fill(&buy, &btc(), "open-394898072-3644945509", "tbrun-o-1")
            .await
            .unwrap();
        // Only the leveraged position 7 left: not a real one.
        let flat = r#"{"clientPortfolio":{"positions":[{"positionID":7,"openDateTime":"2026-11-10T00:00:00Z","instrumentID":100000,"isBuy":true,"leverage":2,"units":1,"settlementTypeID":0}],"credit":1}}"#;
        let fake = Fake::default();
        fake.reply(200, flat);
        fake.reply(
            200,
            r#"[{"positionId":3644945509,"instrumentId":100000,"closeRate":63700,"units":0.000314,"closeTimestamp":"2026-12-07T09:00:00Z"}]"#,
        );
        let got = reconcile(
            &fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].side, got[0].qty.get(), got[0].price.get()),
            (Side::Sell, dec!(0.000314), dec!(63700))
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert!(h.qty().get().is_zero());
        assert_eq!(h.realized_pnl().get(), dec!(-0.18068272));
        // A second start finds nothing left to book.
        let again = Fake::default();
        again.reply(200, flat);
        assert!(
            reconcile(
                &again,
                &[(btc(), 100000)],
                db.store.as_ref(),
                std::time::Duration::ZERO,
                &[]
            )
            .await
            .unwrap()
            .is_empty()
        );

        let db2 = TempDb::new().await;
        db2.store
            .record_venue_fill(&buy, &btc(), "open-394898072-3644945509", "tbrun-o-1")
            .await
            .unwrap();
        let none = Fake::default();
        none.reply(200, flat);
        none.reply(200, "[]");
        let e = reconcile(
            &none,
            &[(btc(), 100000)],
            db2.store.as_ref(),
            std::time::Duration::ZERO,
            &[],
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("closed outside the bot"), "{e}");
    }

    /// A weekend restart: the demo buy (0.000314 @ 63,638.48, fee 0.2) is
    /// in the books, and its close (order 394881160, row `tbrun-o-2.c0`)
    /// waits for the market (status 11). Reconcile leaves the row open
    /// instead of refusing the start (books and account both still hold
    /// 0.000314); the broker takes it over as working order `tbrun-o-2`,
    /// and once eToro runs it settle books the sell: proceeds 19.79 −
    /// cost 20.18248272 = realized −0.39248272, flat, nothing left open.
    #[tokio::test]
    async fn a_close_queued_for_the_open_survives_a_restart() {
        use storage::{HoldingRepository, Ledger, OrderJournal};
        let db = TempDb::new().await;
        let buy = Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btc().id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(0.000314)),
            price: Price::new(dec!(63638.48)),
            fee: Fee::Quote(Notional::new(dec!(0.2))),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1_000),
        })
        .unwrap();
        db.store
            .record_venue_fill(&buy, &btc(), "open-394898072-3644945509", "tbrun-o-1")
            .await
            .unwrap();
        db.store
            .insert_pending(
                "tbrun-o-2.c0",
                &btc().id,
                Side::Sell,
                Timestamp::from_millis(2_000),
            )
            .await
            .unwrap();
        db.store.mark_open("tbrun-o-2.c0", 394881160).await.unwrap();
        let queued = r#"{"token":"b9c8","orderID":394881160,"statusID":11,"errorCode":0,"instrumentID":100000,"proceeds":0.0,"positions":[]}"#;
        let fake = Fake::default();
        fake.reply(200, queued);
        fake.reply(200, PNL);
        let got = reconcile(
            &fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            &[],
        )
        .await
        .unwrap();
        assert!(got.is_empty());
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);

        let fake = Fake::default();
        fake.reply(200, queued);
        fake.reply(200, CLOSE_FILLED);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        let working = b.open_orders();
        assert_eq!(working.len(), 1);
        assert_eq!(
            (working[0].id.as_str(), working[0].side),
            ("tbrun-o-2", Side::Sell)
        );
        assert!(b.settle(&tick()).await.unwrap().is_empty(), "still queued");
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(
            (f[0].qty.get(), f[0].price.get()),
            (dec!(0.000314), dec!(63658.09))
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert!(h.qty().get().is_zero());
        assert_eq!(h.realized_pnl().get(), dec!(-0.39248272));
        assert!(b.open_orders().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Position 3644945509 bought 0.000314 (cost 19.98248272 + fee 0.2),
    /// a 2-for-1 split (0.000628), the bot sells 0.000314 @ 32,000 under
    /// the same position (realized 10.048 − 10.09124136 = −0.04324136),
    /// then the rest is closed in the app @ 31,850. Per position:
    /// 0.000314 × 2 − 0.000314 = 0.000314 still ours, booked from the
    /// history: 10.0009 − 10.09124136 = −0.09034136, flat, realized
    /// −0.13358272. Unscaled the position read 0 and the start was
    /// refused ("closed outside the bot").
    #[tokio::test]
    async fn an_outside_close_after_a_split_books_the_split_units() {
        use storage::{HoldingRepository, Ledger};
        let db = TempDb::new().await;
        let fill = |side, qty, px, fee, ts| {
            Fill::new(FillSpec {
                order_id: OrderId::new("o-1").unwrap(),
                instrument: btc().id.clone(),
                side,
                qty: Qty::new(qty),
                price: Price::new(px),
                fee: Fee::Quote(Notional::new(fee)),
                liquidity: Liquidity::Taker,
                ts: Timestamp::from_millis(ts),
            })
            .unwrap()
        };
        db.store
            .record_venue_fill(
                &fill(Side::Buy, dec!(0.000314), dec!(63638.48), dec!(0.2), 1_000),
                &btc(),
                "open-394898072-3644945509",
                "tbrun-o-1",
            )
            .await
            .unwrap();
        let split = Split::new(bot_core::SplitSpec {
            instrument: btc().id.clone(),
            ratio: dec!(2),
            at: Timestamp::from_millis(2_000),
        })
        .unwrap();
        db.store.record_split(&split).await.unwrap().unwrap();
        db.store
            .record_venue_fill(
                &fill(Side::Sell, dec!(0.000314), dec!(32000), dec!(0), 3_000),
                &btc(),
                "close-394881160-3644945509",
                "tbrun-o-2.c0",
            )
            .await
            .unwrap();
        let flat = r#"{"clientPortfolio":{"positions":[],"credit":1}}"#;
        let fake = Fake::default();
        fake.reply(200, flat);
        fake.reply(
            200,
            r#"[{"positionId":3644945509,"instrumentId":100000,"closeRate":31850,"units":0.000314,"closeTimestamp":"2026-12-07T09:00:00Z"}]"#,
        );
        let got = reconcile(
            &fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            &[split],
        )
        .await
        .unwrap();
        assert_eq!(
            got.iter()
                .map(|f| (f.side, f.qty.get(), f.price.get()))
                .collect::<Vec<_>>(),
            vec![(Side::Sell, dec!(0.000314), dec!(31850))]
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert!(h.qty().get().is_zero());
        assert_eq!(h.realized_pnl().get(), dec!(-0.13358272));
    }

    /// Books, journal and split for the restart-across-a-split cases: the
    /// books hold 0.000314 bought @ 63,000 (fee 0.2, position 3644945500),
    /// and buy `tbrun-o-2` (eToro order 394898072) was sent but its fill
    /// not recorded before the bot went down; eToro filled it 2026-11-17
    /// 18:18:57 (0.000314 @ 63,638.48, fee 0.2), before a 2-for-1 split at
    /// 2026-11-18 21:00 UTC. The account now holds both positions on the
    /// new scale, 0.000628 each.
    async fn down_across_a_split() -> (TempDb, Split, &'static str) {
        use storage::{Ledger, OrderJournal};
        let db = TempDb::new().await;
        let buy = Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btc().id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(0.000314)),
            price: Price::new(dec!(63000)),
            fee: Fee::Quote(Notional::new(dec!(0.2))),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(1_000),
        })
        .unwrap();
        db.store
            .record_venue_fill(&buy, &btc(), "open-394898000-3644945500", "tbrun-o-1")
            .await
            .unwrap();
        db.store
            .insert_pending(
                "tbrun-o-2",
                &btc().id,
                Side::Buy,
                Timestamp::from_millis(2_000),
            )
            .await
            .unwrap();
        db.store.mark_open("tbrun-o-2", 394898072).await.unwrap();
        let split = Split::new(bot_core::SplitSpec {
            instrument: btc().id.clone(),
            ratio: dec!(2),
            at: Timestamp::from_millis(1_795_035_600_000),
        })
        .unwrap();
        let pnl = r#"{"clientPortfolio":{"positions":[{"positionID":3644945500,"openDateTime":"2026-11-10T00:00:00Z","openRate":31500,"instrumentID":100000,"isBuy":true,"amount":19.78,"leverage":1,"units":0.000628,"settlementTypeID":1},{"positionID":3644945509,"openDateTime":"2026-11-17T18:18:57.373Z","openRate":31819.24,"instrumentID":100000,"isBuy":true,"amount":19.98,"leverage":1,"units":0.000628,"settlementTypeID":1}],"credit":1}}"#;
        (db, split, pnl)
    }

    /// The fill of an order that executed before a split, found by the
    /// first start after it, is stored on the old scale BEFORE the split
    /// is booked: (0.000314 + 0.000314) × 2 = 0.001256 = the account,
    /// basis 19.782 + 0.2 + 19.98248272 + 0.2 = 40.16448272 (a split keeps
    /// it). Booking the split first (the provider did, before reconcile)
    /// gave 0.000314 × 2 + 0.000314 = 0.000942 and refused the start. A
    /// second start books nothing more.
    #[tokio::test]
    async fn a_fill_from_before_a_split_is_booked_before_it_at_restart() {
        use storage::{AuditLog, HoldingRepository, OrderJournal};
        let (db, split, pnl) = down_across_a_split().await;
        let fake = Fake::default();
        fake.reply(200, LOOKUP_FILLED); // still waiting for a trigger?
        fake.reply(200, LOOKUP_FILLED); // polled to its end
        fake.reply(200, pnl);
        let got = reconcile(
            &fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            std::slice::from_ref(&split),
        )
        .await
        .unwrap();
        assert_eq!(
            got.iter()
                .map(|f| (f.side, f.qty.get(), f.price.get()))
                .collect::<Vec<_>>(),
            vec![(Side::Buy, dec!(0.000314), dec!(63638.48))]
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert_eq!(h.qty().get(), dec!(0.001256));
        assert_eq!(h.cost_basis().get(), dec!(40.16448272));
        assert_eq!(db.store.all_splits().await.unwrap(), vec![split.clone()]);
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());

        let again = Fake::default();
        again.reply(200, pnl);
        assert!(
            reconcile(
                &again,
                &[(btc(), 100000)],
                db.store.as_ref(),
                std::time::Duration::ZERO,
                std::slice::from_ref(&split),
            )
            .await
            .unwrap()
            .is_empty()
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert_eq!(h.qty().get(), dec!(0.001256));
    }

    /// Same, but the split is already in the books (sorted by hand, or
    /// booked by an older version before reconcile): the old-scale fill
    /// can't be folded into the new-scale holding, so it is refused by
    /// name and nothing is written; the row stays for a person.
    #[tokio::test]
    async fn a_fill_from_before_a_booked_split_is_refused() {
        use storage::{HoldingRepository, Ledger, OrderJournal};
        let (db, split, _) = down_across_a_split().await;
        db.store.record_split(&split).await.unwrap().unwrap();
        let fake = Fake::default();
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, LOOKUP_FILLED);
        let e = reconcile(
            &fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            std::slice::from_ref(&split),
        )
        .await
        .unwrap_err();
        assert!(
            e.to_string().contains("tbrun-o-2") && e.to_string().contains("before the split"),
            "{e}"
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert_eq!(h.qty().get(), dec!(0.000628));
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);
    }

    /// Demo 2026-12-14: 0.000638 bought (position 3656727263), half sold
    /// by the bot (eToro books it as child 3656727277, history
    /// `parentPositionId` 0, same opening `orderId`), the rest sold whole.
    /// The account has none of it: everything is booked, nothing is
    /// "closed outside" (before the fix the parent's tally was 0.000319
    /// and that close was booked a second time).
    #[tokio::test]
    async fn reconcile_counts_a_partial_close_against_its_parent() {
        use storage::{AuditLog, HoldingRepository, Ledger};
        let db = TempDb::new().await;
        for (side, qty, venue) in [
            (Side::Buy, dec!(0.000638), "open-400198687-3656727263"),
            (Side::Sell, dec!(0.000319), "close-400202914-3656727277"),
            (Side::Sell, dec!(0.000319), "close-400206521-3656727263"),
        ] {
            let f = Fill::new(FillSpec {
                order_id: OrderId::new("o-1").unwrap(),
                instrument: btc().id.clone(),
                side,
                qty: Qty::new(qty),
                price: Price::new(dec!(47000)),
                fee: Fee::Quote(Notional::ZERO),
                liquidity: Liquidity::Taker,
                ts: Timestamp::from_millis(1_000),
            })
            .unwrap();
            db.store
                .record_venue_fill(&f, &btc(), venue, "tbrun-o-1")
                .await
                .unwrap();
        }
        let fake = Fake::default();
        fake.reply(200, r#"{"clientPortfolio":{"positions":[],"credit":1}}"#);
        fake.reply(
            200,
            r#"[{"positionId":3656727263,"parentPositionId":0,"orderId":400198687,"instrumentId":100000,"closeRate":46993.7,"units":0.000319,"closeTimestamp":"2026-12-14T08:36:23.69Z"},
                {"positionId":3656727277,"parentPositionId":0,"orderId":400198687,"instrumentId":100000,"closeRate":46982.28,"units":0.000319,"closeTimestamp":"2026-12-14T08:36:08.903Z"}]"#,
        );
        let got = reconcile(
            &fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            &[],
        )
        .await
        .unwrap();
        assert!(got.is_empty(), "{got:?}");
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert!(h.qty().get().is_zero());
        assert_eq!(db.store.all_trades().await.unwrap().len(), 3);
    }

    /// The demo round trip of 2026-11-18, replayed: $20 buys 0.000314 @
    /// 63,638.48, fee 0.2 → holding 0.000314, basis 19.98248272 + 0.2.
    /// Selling all closes the position whole (no UnitsToDeduct, demo
    /// casing `InstrumentID`): 0.000314 @ 63,658.09 = 19.98864026,
    /// proceeds 19.79 → fee 0.19864026.
    /// Realized = 19.79 − 20.18248272 = −0.39248272; flat.
    #[tokio::test]
    async fn the_demo_round_trip_lands_in_the_books() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        fake.reply(200, CLOSE_ACK);
        fake.reply(200, CLOSE_FILLED);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        let (path, body) = sent.lock().unwrap()[0].clone();
        assert_eq!(path, "/api/v2/trading/execution/demo/orders");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["amount"].to_string(), "20");
        assert_eq!(
            (body["settlementType"].as_str(), body["leverage"].as_i64()),
            (Some("real"), Some(1))
        );
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(
            (f[0].qty.get(), f[0].price.get()),
            (dec!(0.000314), dec!(63638.48))
        );
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(0.2))));
        let p = b.position(&btc().id);
        assert_eq!(
            (p.qty().get(), p.cost_basis().get()),
            (dec!(0.000314), dec!(20.18248272))
        );
        b.submit(order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(0.000314))),
        ))
        .await
        .unwrap();
        let (path, body) = sent.lock().unwrap()[3].clone();
        assert_eq!(
            path,
            "/api/v1/trading/execution/demo/market-close-orders/positions/3644945509"
        );
        assert_eq!(body, r#"{"InstrumentID":100000}"#);
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(0.19864026))));
        let p = b.position(&btc().id);
        assert!(p.is_flat());
        assert_eq!(p.realized_pnl().get(), dec!(-0.39248272));
        assert!(b.open_orders().is_empty());
    }

    /// Demo replies of 2026-12-17 (AAPL, CFD short 1x), trimmed.
    const SHORT_LOOKUP: &str = r#"{"accountId":17799278,"orderId":400810220,"action":"open","transaction":"sell","type":"mkt","status":{"id":3,"name":"Filled","errorCode":0},"asset":{"symbol":"AAPL","instrumentId":1001,"currency":"USD","settlementType":"CFD","leverage":1,"side":"short"},"requestedUnits":0.08,"openStopLossRate":476.76,"totalCosts":0.04,"positionExecutions":[{"positionId":3658099067,"state":"open","marginAccountCurrency":26.24,"remainingUnits":0.08,"stopLossRate":476.76,"openingData":{"openTime":"2026-12-17T03:45:43.067Z","orderId":400810220,"executionTime":"2026-12-17T03:45:43.217Z","units":0.08,"contracts":0.08,"avgPrice":328.0,"avgConversionRate":1.0,"marketSpread":0.06,"markup":0.24,"fees":0.04,"taxes":0.0}}]}"#;
    const SHORT_PNL: &str = r#"{"clientPortfolio":{"positions":[{"positionID":3658099067,"openDateTime":"2026-12-17T03:45:43.217Z","openRate":328.0,"instrumentID":1001,"isBuy":false,"takeProfitRate":0.0,"stopLossRate":476.76,"amount":26.24,"leverage":1,"orderID":400810220,"units":0.08,"settlementTypeID":0,"isNoTakeProfit":true},{"positionID":3658099999,"openDateTime":"2026-12-17T03:40:00.000Z","openRate":330.0,"instrumentID":1001,"isBuy":false,"amount":66.0,"leverage":2,"orderID":1,"units":0.4,"settlementTypeID":0}],"orders":[]}}"#;
    const SHORT_CLOSE_ACK: &str = r#"{"orderForClose":{"positionID":3658099067,"instrumentID":1001,"unitsToDeduct":0.04,"orderID":400799216,"orderType":19,"statusID":1},"token":"t"}"#;
    const SHORT_CLOSE_PARTIAL: &str = r#"{"orderID":400799216,"statusID":3,"orderType":19,"instrumentID":1001,"proceeds":13.07,"positions":[{"positionID":3658099072,"occurred":"2026-12-17T03:46:06.713Z","rate":328.8,"units":0.04,"conversionRate":1.0,"amount":13.12}]}"#;
    const SHORT_CLOSE_WHOLE: &str = r#"{"orderID":400799217,"statusID":3,"orderType":19,"instrumentID":1001,"proceeds":13.07,"positions":[{"positionID":3658099067,"occurred":"2026-12-17T03:46:14.533Z","rate":328.8,"units":0.04,"conversionRate":1.0,"amount":13.12},{"positionID":3658099067}]}"#;

    fn aapl_cfd() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "etoro:AAPL".parse().unwrap(),
            class: AssetClass::Cfd,
            base: bot_core::Asset::new("AAPL").unwrap(),
            quote: bot_core::Asset::new("USD").unwrap(),
            tick_size: Price::new(dec!(0.00000001)),
            lot_size: Qty::new(dec!(0.000001)),
            min_qty: Qty::new(dec!(0.000001)),
            min_notional: Notional::new(dec!(10)),
            price_band: None,
            max_open_orders: None,
            max_open_stops: None,
        })
        .unwrap()
    }

    fn aapl_bar(close: &str) -> MarketEvent {
        let p: Price = close.parse().unwrap();
        MarketEvent::Candle(
            bot_core::Candle::new(bot_core::CandleSpec {
                instrument: aapl_cfd().id.clone(),
                interval: bot_core::Interval::H1,
                open_time: Timestamp::from_millis(0),
                close_time: Timestamp::from_millis(3_599_999),
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Qty::new(dec!(0)),
                quote_volume: Notional::ZERO,
            })
            .unwrap(),
        )
    }

    /// Only a CFD run owns CFD shorts, and only 1x ones (the 2x short
    /// stays someone else's); units count negative against the books.
    #[test]
    fn a_cfd_run_owns_its_1x_shorts() {
        assert!(parse_positions(SHORT_PNL, false).unwrap().is_empty());
        let p = parse_positions(SHORT_PNL, true).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].position_id, p[0].short), (3658099067, true));
        assert_eq!(p[0].signed_units(), dec!(-0.08));
        let id = aapl_cfd().id.clone();
        let t = Timestamp::from_millis(0);
        assert!(account_matches(&id, dec!(-0.08), 1001, &p, &[], t).is_ok());
        let flip = account_matches(&id, dec!(0.08), 1001, &p, &[], t).unwrap_err();
        assert!(flip.to_string().contains("opposite sides"), "{flip}");
        let less = account_matches(&id, dec!(-0.04), 1001, &p, &[], t).unwrap_err();
        assert!(less.to_string().contains("opened outside"), "{less}");
        let more = account_matches(&id, dec!(-0.1), 1001, &p, &[], t).unwrap_err();
        assert!(more.to_string().contains("closed outside"), "{more}");
    }

    /// A short's close: fee = 2 × amount − units × rate − proceeds = 26.24
    /// − 13.152 − 13.07 = 0.018 (demo: 0.15% of 13.152 ≈ 0.0197, cents
    /// rounded); the whole close's placeholder entry is skipped.
    #[test]
    fn a_short_close_is_a_buy_with_its_fee_derived_from_the_margin() {
        let oid = OrderId::new("o-2").unwrap();
        for body in [SHORT_CLOSE_PARTIAL, SHORT_CLOSE_WHOLE] {
            let (status, _, fills) = parse_close(body, &oid, &aapl_cfd(), Side::Buy).unwrap();
            assert_eq!((status, fills.len()), (3, 1));
            let f = &fills[0].1;
            assert_eq!(
                (f.side, f.qty.get(), f.price.get()),
                (Side::Buy, dec!(0.04), dec!(328.8))
            );
            assert_eq!(f.fee, Fee::Quote(Notional::new(dec!(0.018))));
        }
        let no_amount = SHORT_CLOSE_PARTIAL.replace(r#","amount":13.12"#, "");
        assert!(parse_close(&no_amount, &oid, &aapl_cfd(), Side::Buy).is_err());
    }

    /// A CFD run, flat: a market sell opens a 1x `sellShort` by units with
    /// the stop asked at 2 × the last close (656; eToro clamps it to 1.5 ×
    /// entry), filled as a sell 0.08 @ 328.0, fee 0.04 → short −0.08, basis
    /// −26.24. A buy of 0.04 closes part of the (1x) short, demo casing,
    /// UnitsToDeduct 0.04 → buy 0.04 @ 328.8, fee 0.018: short −0.04,
    /// realized −0.04 − 0.04 × 0.8 − 0.018 = −0.09 (the account: 0.04
    /// fee, then 13.07 back on 13.12 of margin). Refused before anything is
    /// sent: a limit sell from flat, a buy past the short, a short with no
    /// price yet.
    #[tokio::test]
    async fn a_cfd_short_round_trip_lands_in_the_books() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, r#"{"token":"t","orderId":400810220}"#);
        fake.reply(200, SHORT_LOOKUP);
        fake.reply(200, SHORT_PNL);
        fake.reply(200, SHORT_CLOSE_ACK);
        fake.reply(200, SHORT_CLOSE_PARTIAL);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(aapl_cfd(), 1001)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        let id = aapl_cfd().id.clone();
        let mk = |n: &str, side, kind| {
            Order::new(OrderSpec {
                id: OrderId::new(n).unwrap(),
                instrument: id.clone(),
                side,
                size: Size::Base(Qty::new(dec!(0.08))),
                kind,
                created_at: Timestamp::from_millis(0),
            })
            .unwrap()
        };
        assert!(
            b.submit(mk("o-0", Side::Sell, OrderKind::Market))
                .await
                .is_err(),
            "no price yet"
        );
        b.settle(&aapl_bar("328")).await.unwrap();
        let limit = OrderKind::Limit {
            price: Price::new(dec!(330)),
            tif: bot_core::TimeInForce::Gtc,
        };
        assert!(b.submit(mk("o-9", Side::Sell, limit)).await.is_err());
        assert!(sent.lock().unwrap().is_empty());
        b.submit(mk("o-1", Side::Sell, OrderKind::Market))
            .await
            .unwrap();
        let (path, body) = sent.lock().unwrap()[0].clone();
        assert_eq!(path, "/api/v2/trading/execution/demo/orders");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (
                body["transaction"].as_str(),
                body["settlementType"].as_str(),
                body["leverage"].as_i64(),
                body["orderType"].as_str(),
            ),
            (Some("sellShort"), Some("cfd"), Some(1), Some("mkt"))
        );
        assert_eq!(
            (body["units"].to_string(), body["stopLossRate"].to_string()),
            ("0.08".to_owned(), "656".to_owned())
        );
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(
            (f[0].side, f[0].qty.get(), f[0].price.get()),
            (Side::Sell, dec!(0.08), dec!(328))
        );
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(0.04))));
        let p = b.position(&id);
        assert_eq!(
            (p.qty().get(), p.cost_basis().get()),
            (dec!(-0.08), dec!(-26.24))
        );
        let mut past = mk("o-8", Side::Buy, OrderKind::Market);
        past = Order::new(OrderSpec {
            size: Size::Base(Qty::new(dec!(0.09))),
            ..past.into()
        })
        .unwrap();
        assert!(b.submit(past).await.is_err(), "past the short");
        let half = Order::new(OrderSpec {
            size: Size::Base(Qty::new(dec!(0.04))),
            ..mk("o-2", Side::Buy, OrderKind::Market).into()
        })
        .unwrap();
        b.submit(half).await.unwrap();
        let (path, body) = sent.lock().unwrap()[3].clone();
        assert_eq!(
            path,
            "/api/v1/trading/execution/demo/market-close-orders/positions/3658099067"
        );
        assert_eq!(body, r#"{"InstrumentID":1001,"UnitsToDeduct":0.04}"#);
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(
            (f[0].side, f[0].qty.get(), f[0].price.get()),
            (Side::Buy, dec!(0.04), dec!(328.8))
        );
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(0.018))));
        let p = b.position(&id);
        assert_eq!(p.qty().get(), dec!(-0.04));
        assert_eq!(p.realized_pnl().get(), dec!(-0.09));
        assert!(b.open_orders().is_empty());
    }

    /// eToro's mandatory stop loss closes our CFD short between bars: the
    /// next account check finds it gone, books the close from the trade
    /// history (a buy 0.08 @ 476.76, fee 0 unknown, client
    /// `outside-3658099067`) and goes on, as the paper close-out does:
    /// realized −0.04 − 0.08 × 148.76 = −11.9408, flat, no error.
    #[tokio::test]
    async fn a_stopped_out_short_is_booked_not_a_mismatch() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let empty = r#"{"clientPortfolio":{"positions":[],"credit":1}}"#;
        fake.reply(200, empty); // first bar's check: flat = flat
        fake.reply(200, r#"{"token":"t","orderId":400810220}"#);
        fake.reply(200, SHORT_LOOKUP);
        fake.reply(200, empty);
        fake.reply(
            200,
            r#"[{"positionId":3658099067,"instrumentId":1001,"isBuy":false,"openRate":328.0,"closeRate":476.76,"units":0.08,"closeTimestamp":"2026-12-17T15:00:00Z"}]"#,
        );
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(aapl_cfd(), 1001)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap()
        .with_account_check();
        let id = aapl_cfd().id.clone();
        b.settle(&aapl_bar("328")).await.unwrap();
        b.submit(
            Order::new(OrderSpec {
                id: OrderId::new("o-1").unwrap(),
                instrument: id.clone(),
                side: Side::Sell,
                size: Size::Base(Qty::new(dec!(0.08))),
                kind: OrderKind::Market,
                created_at: Timestamp::from_millis(0),
            })
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(b.settle(&tick()).await.unwrap().len(), 1);
        let MarketEvent::Candle(c) = aapl_bar("480") else {
            unreachable!()
        };
        let later = MarketEvent::Candle(
            bot_core::Candle::new(bot_core::CandleSpec {
                open_time: Timestamp::from_millis(3_600_000),
                close_time: Timestamp::from_millis(7_199_999),
                ..c.into()
            })
            .unwrap(),
        );
        let f = b.settle(&later).await.unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].side, f[0].qty.get(), f[0].price.get()),
            (Side::Buy, dec!(0.08), dec!(476.76))
        );
        assert_eq!(f[0].order_id.as_str(), "outside-3658099067");
        let p = b.position(&id);
        assert!(p.is_flat());
        assert_eq!(p.realized_pnl().get(), dec!(-11.9408));
    }

    /// What an HTTP failure on submit leaves: a 4xx refusal is a
    /// rejection (row closed, run goes on), a refused key stops the run
    /// (row closed: nothing placed), a 5xx stops it with the row still
    /// pending (the order may exist; reconcile decides).
    #[tokio::test]
    async fn submit_failures_split_by_what_etoro_answered() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        let fake = Fake::default();
        fake.reply(400, r#"{"errorCode":720,"errorMessage":"amount too low"}"#);
        fake.reply(403, r#"{"errorCode":"InsufficientPermissions"}"#);
        fake.reply(503, "upstream unavailable");
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        let buy = |id: &str| order(id, Side::Buy, Size::Quote(Notional::new(dec!(20))));
        let e = b.submit(buy("o-1")).await.unwrap_err();
        assert!(e.is_order_rejection(), "{e}");
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        let e = b.submit(buy("o-2")).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Credentials(_)), "{e}");
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        let e = b.submit(buy("o-3")).await.unwrap_err();
        assert!(!e.is_order_rejection(), "{e}");
        let left = db.store.unfinished_orders().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].client_order_id, "tbrun-o-3");
        assert!(b.open_orders().is_empty());
    }

    /// A partial sell sends UnitsToDeduct; eToro's later refusal (minimum
    /// $10 deducted) ends the order unfilled: nothing recorded, no order
    /// left. Stops, and sells beyond the holding, are refused locally.
    #[tokio::test]
    async fn late_refusals_drop_the_order_and_local_checks_send_nothing() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        fake.reply(
            200,
            r#"{"orderForClose":{"orderID":394881158,"statusID":1}}"#,
        );
        fake.reply(200, CLOSE_REJECTED);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        b.settle(&tick()).await.unwrap();
        b.submit(order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(0.000114))),
        ))
        .await
        .unwrap();
        let body = sent.lock().unwrap()[3].1.clone();
        assert_eq!(body, r#"{"InstrumentID":100000,"UnitsToDeduct":0.000114}"#);
        assert!(b.settle(&tick()).await.unwrap().is_empty());
        assert!(b.open_orders().is_empty());
        assert_eq!(b.position(&btc().id).qty().get(), dec!(0.000314));
        let n = sent.lock().unwrap().len();
        let stop = Order::new(OrderSpec {
            kind: OrderKind::StopMarket {
                stop: Price::new(dec!(1)),
            },
            ..order("o-3", Side::Sell, Size::Base(Qty::new(dec!(0.0001)))).into()
        })
        .unwrap();
        assert!(b.submit(stop).await.is_err());
        assert!(
            b.submit(order("o-4", Side::Sell, Size::Base(Qty::new(dec!(1)))))
                .await
                .is_err()
        );
        assert_eq!(sent.lock().unwrap().len(), n);
    }

    /// Real positions only, oldest first; a leveraged CFD is skipped.
    #[test]
    fn positions_are_the_real_asset_ones() {
        let p = parse_positions(PNL, false).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].position_id, p[0].units), (3644945509, dec!(0.000314)));
    }

    /// The reference's own example spells the ids camelCase
    /// (`positionId`, `instrumentId`, `orderId`; its schema and the demo
    /// account say `positionID`): read the same either way.
    #[test]
    fn positions_read_in_either_casing() {
        let camel = PNL
            .replace("positionID", "positionId")
            .replace("instrumentID", "instrumentId")
            .replace("settlementTypeID", "settlementTypeId");
        let p = parse_positions(&camel, false).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(
            (p[0].position_id, p[0].etoro_id, p[0].units),
            (3644945509, 100000, dec!(0.000314))
        );
    }

    fn limit(id: &str, side: Side, size: Size, price: Decimal) -> Order {
        Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(price),
                tif: bot_core::TimeInForce::Gtc,
            },
            ..order(id, side, size).into()
        })
        .unwrap()
    }

    fn close_bar(close: &str) -> MarketEvent {
        let p: Price = close.parse().unwrap();
        MarketEvent::Candle(
            bot_core::Candle::new(bot_core::CandleSpec {
                instrument: btc().id.clone(),
                interval: bot_core::Interval::H1,
                open_time: Timestamp::from_millis(0),
                close_time: Timestamp::from_millis(3_599_999),
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Qty::new(dec!(0)),
                quote_volume: Notional::ZERO,
            })
            .unwrap(),
        )
    }

    /// A position as the demo pnl lists it, with or without a take-profit.
    fn pnl_with(tp: Option<&str>) -> String {
        let tp = match tp {
            Some(r) => format!(r#""takeProfitRate":{r},"isNoTakeProfit":false"#),
            None => r#""takeProfitRate":0.0,"isNoTakeProfit":true"#.to_owned(),
        };
        format!(
            r#"{{"clientPortfolio":{{"positions":[{{"positionID":3644945509,"openDateTime":"2026-11-17T18:18:57.373Z","instrumentID":100000,"leverage":1,"units":0.000314,"settlementTypeID":1,{tp}}}],"credit":1}}}}"#
        )
    }

    const PNL_EMPTY: &str = r#"{"clientPortfolio":{"positions":[],"credit":1}}"#;

    /// A resting buy limit goes out as `mit` at the limit (demo 2026-11-18:
    /// status 12 while waiting); cancelling sends DELETE; status 7 ends it
    /// with no fill.
    #[tokio::test]
    async fn a_resting_buy_is_market_if_touched_and_cancels() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        let waiting_pnl =
            r#"{"clientPortfolio":{"positions":[],"orders":[{"orderID":394815785}],"credit":1}}"#;
        fake.reply(200, r#"{"orderId":394815785}"#);
        fake.reply(200, waiting_pnl);
        fake.reply(200, r#"{"orderId":394815785,"status":{"id":12,"name":"PendingTriggeredRate"},"positionExecutions":[]}"#);
        fake.reply(200, r#"{"orderId":394815785,"referenceId":""}"#);
        fake.reply(200, waiting_pnl);
        fake.reply(
            200,
            r#"{"orderId":394815785,"status":{"id":7,"name":"Canceled"},"positionExecutions":[]}"#,
        );
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        b.submit(limit(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(0.000349))),
            dec!(57285.29),
        ))
        .await
        .unwrap();
        let body: serde_json::Value = serde_json::from_str(&sent.lock().unwrap()[0].1).unwrap();
        assert_eq!(
            (body["orderType"].as_str(), body["triggerRate"].to_string()),
            (Some("mit"), "57285.29".to_owned())
        );
        assert_eq!(body["units"].to_string(), "0.000349");
        assert!(b.settle(&tick()).await.unwrap().is_empty());
        assert_eq!(b.open_orders().len(), 1);
        b.cancel(OrderId::new("o-1").unwrap()).await.unwrap();
        assert_eq!(
            sent.lock().unwrap()[3],
            (
                "/api/v2/trading/execution/demo/orders/394815785".to_owned(),
                "DELETE".to_owned()
            )
        );
        assert_eq!(b.cancelling_orders().len(), 1);
        assert!(b.settle(&tick()).await.unwrap().is_empty());
        assert!(b.open_orders().is_empty() && b.cancelling_orders().is_empty());
        // An IOC limit is refused before any request.
        let n = sent.lock().unwrap().len();
        let ioc = Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(dec!(1)),
                tif: bot_core::TimeInForce::Ioc,
            },
            ..order("o-2", Side::Buy, Size::Base(Qty::new(dec!(1)))).into()
        })
        .unwrap();
        assert!(b.submit(ioc).await.is_err());
        assert_eq!(sent.lock().unwrap().len(), n);
    }

    /// Held: 0.000314 @ 63,638.48 + 0.2 fee (basis 20.18248272). A sell
    /// limit at 70,000 above the last close (63,000) becomes a take-profit
    /// on that position (PATCH, 202); the portfolio then shows it. The
    /// position later disappears and the private feed reports the close:
    /// 0.000314 @ 70,001, fee 0.2 (eToro's) → realized 0.000314 × 70,001 −
    /// 0.2 − 20.18248272 = 1.59783128; flat. A limit sell of 0.0001 (not a
    /// whole position) is refused with only the portfolio read.
    #[tokio::test]
    async fn a_resting_sell_is_a_take_profit_filled_with_the_feeds_fee() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, &pnl_with(None));
        fake.reply(200, &pnl_with(None));
        fake.reply(
            202,
            r#"{"operationId":"92f1","positionId":3644945509,"referenceId":"18e7"}"#,
        );
        fake.reply(200, &pnl_with(Some("70000")));
        fake.reply(200, PNL_EMPTY);
        let stream = EtoroStream::manual();
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap()
        .with_stream(stream.clone());
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        b.settle(&close_bar("63000")).await.unwrap();
        assert!(
            b.submit(limit(
                "o-2",
                Side::Sell,
                Size::Base(Qty::new(dec!(0.0001))),
                dec!(70000)
            ))
            .await
            .is_err()
        );
        b.submit(limit(
            "o-3",
            Side::Sell,
            Size::Base(Qty::new(dec!(0.000314))),
            dec!(70000),
        ))
        .await
        .unwrap();
        let (path, body) = sent.lock().unwrap()[4].clone();
        assert_eq!(path, "/api/v2/trading/demo/positions/3644945509");
        assert_eq!(body, r#"{"takeProfitRate":70000}"#);
        assert!(b.settle(&tick()).await.unwrap().is_empty());
        assert_eq!(b.open_orders().len(), 1);
        stream.absorb(vec![super::super::stream::Event::Closed(
            super::super::stream::Closed {
                order_id: 777,
                position_id: 3644945509,
                units: dec!(0.000314),
                price: dec!(70001),
                fee: dec!(0.2),
                time: Timestamp::from_millis(9),
            },
        )]);
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].side, f[0].price.get(), f[0].fee.clone()),
            (
                Side::Sell,
                dec!(70001),
                Fee::Quote(Notional::new(dec!(0.2)))
            )
        );
        let p = b.position(&btc().id);
        assert!(p.is_flat());
        assert_eq!(p.realized_pnl().get(), dec!(1.59783128));
        assert!(b.open_orders().is_empty());
    }

    /// A market close books eToro's fee from the private feed (0.2) rather
    /// than the one derived from rounded proceeds (0.19864026): realized
    /// 0.000314 × 63,658.09 − 0.2 − 20.18248272 = −0.39384246.
    #[tokio::test]
    async fn a_market_close_takes_the_feeds_fee() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        fake.reply(200, CLOSE_ACK);
        fake.reply(200, CLOSE_FILLED);
        let stream = EtoroStream::manual();
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap()
        .with_stream(stream.clone());
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        b.settle(&tick()).await.unwrap();
        b.submit(order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(0.000314))),
        ))
        .await
        .unwrap();
        stream.absorb(vec![super::super::stream::Event::Closed(
            super::super::stream::Closed {
                order_id: 394881160,
                position_id: 3644945509,
                units: dec!(0.000314),
                price: dec!(63658.09),
                fee: dec!(0.2),
                time: Timestamp::from_millis(9),
            },
        )]);
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(0.2))));
        assert_eq!(
            b.position(&btc().id).realized_pnl().get(),
            dec!(-0.39384246)
        );
    }

    /// After a close of 63,000: a buy limit at 63,500 (above) is
    /// marketable → `mkt`; at 62,000 (below) → `mit` at 62,000.
    #[tokio::test]
    async fn a_marketable_buy_limit_goes_at_market() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, r#"{"orderId":1}"#);
        fake.reply(200, r#"{"orderId":2}"#);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        b.settle(&close_bar("63000")).await.unwrap();
        let units = || Size::Base(Qty::new(dec!(0.0003)));
        b.submit(limit("o-1", Side::Buy, units(), dec!(63500)))
            .await
            .unwrap();
        b.submit(limit("o-2", Side::Buy, units(), dec!(62000)))
            .await
            .unwrap();
        let bodies: Vec<serde_json::Value> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| serde_json::from_str(b).unwrap())
            .collect();
        assert_eq!(bodies[0]["orderType"], "mkt");
        assert!(bodies[0].get("triggerRate").is_none());
        assert_eq!(
            (
                bodies[1]["orderType"].as_str(),
                bodies[1]["triggerRate"].to_string()
            ),
            (Some("mit"), "62000".to_owned())
        );
    }

    /// The demo case of 2026-11-18: mit 394898490 still answers status 12,
    /// has left the waiting list, and position 3644994131 was opened by
    /// execution order 394920309, whose lookup names 394898490: 0.011185
    /// ETH @ 1,787.34, fee 0.2 → one fill. An unrelated position's order
    /// is looked up once, not again next settle.
    #[tokio::test]
    async fn a_triggered_mit_is_found_through_its_execution() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        let pnl = |pending: bool| {
            let orders = if pending {
                r#"[{"orderID":394898490}]"#
            } else {
                "[]"
            };
            format!(
                r#"{{"clientPortfolio":{{"positions":[{{"positionID":7,"orderID":111,"openDateTime":"2026-11-17T19:00:00Z","instrumentID":100000,"leverage":1,"units":1,"settlementTypeID":1}},{{"positionID":3644994131,"orderID":394920309,"openDateTime":"2026-11-17T20:01:12.583Z","instrumentID":100000,"leverage":1,"units":0.011185,"settlementTypeID":1}}],"orders":{orders},"credit":1}}}}"#
            )
        };
        let waiting = r#"{"orderId":394898490,"type":"mit","status":{"id":12,"name":"PendingTriggeredRate"},"positionExecutions":[]}"#;
        fake.reply(200, r#"{"orderId":394898490}"#);
        fake.reply(200, &pnl(true));
        fake.reply(200, waiting);
        fake.reply(200, &pnl(false));
        fake.reply(200, waiting);
        fake.reply(
            200,
            r#"{"orderId":999,"status":{"id":3},"positionExecutions":[]}"#,
        );
        fake.reply(200, r#"{"orderId":394898490,"type":"mit","status":{"id":3,"name":"Filled"},"positionExecutions":[{"positionId":3644994131,"openingData":{"executionTime":"2026-11-17T20:01:12.583Z","units":0.011185,"avgPrice":1787.34,"fees":0.2}}]}"#);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        b.settle(&close_bar("1790")).await.unwrap();
        b.submit(limit(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(0.011185))),
            dec!(1788.135),
        ))
        .await
        .unwrap();
        assert!(b.settle(&tick()).await.unwrap().is_empty());
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].qty.get(), f[0].price.get()),
            (dec!(0.011185), dec!(1787.34))
        );
        assert_eq!(f[0].fee, Fee::Quote(Notional::new(dec!(0.2))));
        assert!(b.open_orders().is_empty());
        let looked: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .filter(|p| p.contains("lookup"))
            .collect();
        assert_eq!(looked.iter().filter(|p| p.ends_with("=111")).count(), 1);
        assert!(looked.iter().any(|p| p.ends_with("=394920309")));
    }

    fn eth() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "etoro:ETH".parse().unwrap(),
            lot_size: Qty::new(dec!(0.000001)),
            min_qty: Qty::new(dec!(0.000001)),
            ..(*btc()).clone()
        })
        .unwrap()
    }

    fn position(units: Decimal) -> EtoroPosition {
        EtoroPosition {
            position_id: 3644994131,
            order_id: 1,
            etoro_id: 100001,
            units,
            short: false,
            open_time: 0,
            take_profit: None,
        }
    }

    /// The demo case: position 0.011185 ETH, at 1,790:
    /// - selling 0.0111794 would leave 0.0000056 × 1,790 = $0.01 (< $1,
    ///   which eToro refused five times over) → the whole position closes;
    /// - selling 0.004 deducts 0.004 × 1,790 = $7.16 (< $10) → refused here;
    /// - selling 0.00600049 → 0.006 (step 1e-6) deducts $10.74, leaves
    ///   0.005185 × 1,790 = $9.28 → a partial close of 0.006;
    /// - with no close known yet, eToro decides: the partial goes out.
    #[test]
    fn close_plans_follow_etoros_partial_close_rules() {
        let free = [position(dec!(0.011185))];
        let px = Some(Price::new(dec!(1790)));
        let plan = close_plan(&free, dec!(0.0111794), &eth(), px).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].1, None);
        assert!(close_plan(&free, dec!(0.004), &eth(), px).is_err());
        let plan = close_plan(&free, dec!(0.00600049), &eth(), px).unwrap();
        assert_eq!(plan[0].1, Some(dec!(0.006)));
        let plan = close_plan(&free, dec!(0.004), &eth(), None).unwrap();
        assert_eq!(plan[0].1, Some(dec!(0.004)));
        // Two positions, sell the first and part of the second.
        let two = [position(dec!(0.01)), position(dec!(0.02))];
        let plan = close_plan(&two, dec!(0.018), &eth(), px).unwrap();
        assert_eq!((plan[0].1, plan[1].1), (None, Some(dec!(0.008))));
    }

    /// A BTC bar closing at the end of hour `h`.
    fn bar_at(h: i64) -> MarketEvent {
        let MarketEvent::Candle(c) = close_bar("63000") else {
            unreachable!()
        };
        MarketEvent::Candle(
            bot_core::Candle::new(bot_core::CandleSpec {
                open_time: Timestamp::from_millis(h * 3_600_000),
                close_time: Timestamp::from_millis(h * 3_600_000 + 3_599_999),
                ..c.into()
            })
            .unwrap(),
        )
    }

    /// The demo buy (0.000314 BTC) in the books, then one portfolio read
    /// per close time while idle: equal units pass (the leveraged CFD in
    /// `PNL` isn't ours and isn't counted), the same close time isn't read
    /// twice, and units ×10 (what a 10-for-1 split does to the position)
    /// stop the run.
    #[tokio::test]
    async fn the_account_check_stops_on_units_the_books_dont_have() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        fake.reply(200, &PNL.replace("\"units\":0.000314", "\"units\":0.00314"));
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap()
        .with_account_check();
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        // The fill's own bar: no read (an order was working).
        assert_eq!(b.settle(&bar_at(0)).await.unwrap().len(), 1);
        assert_eq!(sent.lock().unwrap().len(), 2);
        b.settle(&bar_at(1)).await.unwrap();
        b.settle(&bar_at(1)).await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 3, "one read per close time");
        let err = b.settle(&bar_at(2)).await.unwrap_err().to_string();
        assert!(
            err.contains("holds 0.00314 but the books only 0.000314") && err.contains("split"),
            "{err}"
        );
    }

    /// Cap $100, BTC close 63 000. The portfolio holds 0.000314 BTC
    /// (19.782) and a position on instrument 1001 outside the universe
    /// (unpriced: 0). A $80.218 buy reaches $100 exactly and is sent; a
    /// $0.01 buy after it is refused (19.782 + working 80.218 + 0.01),
    /// with only the portfolio read sent.
    #[tokio::test]
    async fn the_account_cap_reads_the_portfolio() {
        use crate::account_cap::{AccountCap, OVER_CAP, tests::refused};
        let db = TempDb::new().await;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        let pnl = r#"{"clientPortfolio":{"positions":[{"positionID":1,"openDateTime":"2026-11-17T18:18:57.373Z","instrumentID":100000,"isBuy":true,"leverage":1,"units":0.000314,"settlementTypeID":1},{"positionID":2,"openDateTime":"2026-11-17T18:18:57.373Z","instrumentID":1001,"isBuy":false,"leverage":5,"units":3,"settlementTypeID":0}],"credit":1}}"#;
        fake.reply(200, pnl);
        fake.reply(200, OPEN_ACK);
        fake.reply(200, pnl);
        let cap = AccountCap::new(Notional::new(dec!(100)), &[btc()])
            .unwrap()
            .with_max_age(std::time::Duration::ZERO);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap()
        .with_account_cap(cap);
        b.settle(&bar_at(0)).await.unwrap();
        let buy = |id: &str, q| order(id, Side::Buy, Size::Quote(Notional::new(q)));
        b.submit(buy("o-1", dec!(80.218))).await.unwrap();
        let before = sent.lock().unwrap().len();
        assert_eq!(
            refused(b.submit(buy("o-2", dec!(0.01))).await),
            Some(OVER_CAP)
        );
        let after: Vec<String> = sent.lock().unwrap()[before..]
            .iter()
            .map(|(p, _)| p.clone())
            .collect();
        assert_eq!(after.len(), 1);
        assert!(after[0].contains("pnl"), "{after:?}");
    }

    /// eToro's waiting orders, BTC close 50 000, the account long
    /// 0.000314 BTC (15.7). A mit buying 0.001 BTC by units = 50; one by
    /// amount 250 at 2x on another instrument = its notional 500 (field
    /// names in `orderID` casing too); one by units on another instrument
    /// is unpriced (0); ours (order 503) is skipped; a queued open by
    /// amount 40 = 40. 15.7 + 50 + 500 + 40 = 605.7: a 4.3 buy fits a 610
    /// cap exactly, 4.31 doesn't.
    #[tokio::test]
    async fn the_account_cap_counts_the_portfolios_waiting_orders() {
        use crate::account_cap::{AccountCap, AccountRead, OVER_CAP, tests::refused};
        let pnl = r#"{"clientPortfolio":{"positions":[{"positionID":1,"instrumentID":100000,"isBuy":true,"leverage":1,"units":0.000314,"settlementTypeID":1}],
            "orders":[{"orderId":500,"instrumentId":100000,"isBuy":true,"amount":0,"units":0.001,"leverage":1,"rate":60000},
                      {"orderID":501,"instrumentID":2000,"isBuy":true,"amount":250,"units":0,"leverage":2,"rate":10},
                      {"orderId":502,"instrumentId":3000,"isBuy":true,"amount":0,"units":5,"leverage":1,"rate":1},
                      {"orderId":503,"instrumentId":100000,"isBuy":true,"amount":1000,"units":0,"leverage":1,"rate":1}],
            "ordersForOpen":[{"orderId":600,"instrumentId":100000,"isBuy":true,"amount":40,"amountInUnits":0,"leverage":1}],
            "credit":1}}"#;
        let universe: HashMap<InstrumentId, (Instrument, i64)> =
            [(btc().id.clone(), (btc(), 100000))].into();
        let all: HashMap<InstrumentId, Instrument> = [(btc().id.clone(), btc())].into();
        let read = AccountRead {
            held: account_holdings(pnl, &universe).unwrap(),
            orders: account_orders(pnl, &universe).unwrap(),
        };
        assert_eq!(read.orders.len(), 5);
        let mut cap = AccountCap::new(Notional::new(dec!(610)), &[btc()])
            .unwrap()
            .with_max_age(std::time::Duration::ZERO);
        cap.observe(&crate::account_cap::tests::candle(&btc(), dec!(50000)));
        let own = ["503".to_owned()].into();
        cap.record(cap.begin_read(), Ok(read), &all, &own).unwrap();
        let buy = |id: &str, q| order(id, Side::Buy, Size::Quote(Notional::new(q)));
        let i = btc();
        assert_eq!(
            refused(
                cap.check(&i, Qty::ZERO, &buy("o-2", dec!(4.31)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        assert!(
            cap.check(&i, Qty::ZERO, &buy("o-1", dec!(4.3)), None, [])
                .await
                .is_ok()
        );
    }

    /// The demo buy (0.000314 BTC) in the books, then a 2-for-1 split
    /// after it is delivered (twice: booked once): books and broker hold
    /// 0.000628. The next bar's account check passes while eToro still
    /// shows 0.000314 (within the grace), and once it shows 0.000628.
    #[tokio::test]
    async fn a_delivered_split_is_booked_and_the_account_check_waits_for_etoro() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        fake.reply(
            200,
            &PNL.replace("\"units\":0.000314", "\"units\":0.000628"),
        );
        let split = |at| {
            Split::new(bot_core::SplitSpec {
                instrument: btc().id.clone(),
                ratio: dec!(2),
                at,
            })
            .unwrap()
        };
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap()
        .with_account_check();
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        let filled = b.settle(&bar_at(0)).await.unwrap();
        let at = Timestamp::from_millis(filled[0].ts.as_millis() + 1);
        b.splits = vec![split(at)];
        let event = MarketEvent::CorporateAction(bot_core::CorpAction::Split(split(at)));
        for _ in 0..2 {
            assert!(b.settle(&event).await.unwrap().is_empty());
            assert_eq!(b.position(&btc().id).qty().get(), dec!(0.000628));
        }
        let stored = storage::HoldingRepository::get_holding(db.store.as_ref(), &btc().id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.qty().get(), dec!(0.000628));
        let h = at.as_millis() / 3_600_000 + 1;
        b.settle(&bar_at(h)).await.unwrap();
        b.settle(&bar_at(h + 1)).await.unwrap();
    }

    /// The demo buy (0.000314 BTC @ 63,638.48, fee 0.2) in the books after
    /// a 63,000 close; a second buy is working when a 4-for-1 split at
    /// 21:00:00 is delivered: not booked yet (books 0.000314), the broker
    /// already shows 0.001256. The second buy then fills 0.000314 @
    /// 63,638.48 (old scale: past √(15,750² × 4) = 31,500, the reference
    /// being 63,000 ÷ 4), either stamped 21:00:05 (after the split: booked
    /// rescaled, 0.001256 @ 15,909.62) or 20:59:00 (before it: booked as
    /// is, then the split). Both end at 4 × 0.000314 × 2 = 0.002512 units,
    /// cost 2 × (19.98248272 + 0.2) = 40.36496544, which the account
    /// (0.000628 until eToro adjusts) matches within the grace.
    #[tokio::test]
    async fn a_fill_around_a_split_is_booked_on_the_split_scale() {
        for (exec, rescaled) in [
            ("2026-11-17T21:00:05Z", true),
            ("2026-11-17T20:59:00Z", false),
        ] {
            let db = TempDb::new().await;
            let fake = Fake::default();
            let second = |body: &str| {
                body.replace("394898072", "394898073")
                    .replace("3644945509", "3644945510")
            };
            fake.reply(200, OPEN_ACK);
            fake.reply(200, LOOKUP_FILLED);
            fake.reply(200, &second(OPEN_ACK));
            fake.reply(
                200,
                &second(LOOKUP_FILLED)
                    .replace(r#""id":3,"name":"Filled""#, r#""id":1,"name":"Pending""#),
            );
            fake.reply(
                200,
                &second(LOOKUP_FILLED).replace("2026-11-17T18:18:57.373Z", exec),
            );
            let split = Split::new(bot_core::SplitSpec {
                instrument: btc().id.clone(),
                ratio: dec!(4),
                at: Timestamp::from_millis(1_794_949_200_000),
            })
            .unwrap();
            let mut b = EtoroBroker::open(
                Box::new(fake),
                vec![(btc(), 100000)],
                "tbrun".into(),
                db.store.clone(),
            )
            .await
            .unwrap()
            .with_splits(vec![split.clone()]);
            b.settle(&close_bar("63000")).await.unwrap();
            b.submit(order(
                "o-1",
                Side::Buy,
                Size::Quote(Notional::new(dec!(20))),
            ))
            .await
            .unwrap();
            b.settle(&tick()).await.unwrap();
            b.submit(order(
                "o-2",
                Side::Buy,
                Size::Quote(Notional::new(dec!(20))),
            ))
            .await
            .unwrap();
            let event = MarketEvent::CorporateAction(bot_core::CorpAction::Split(split));
            assert!(b.settle(&event).await.unwrap().is_empty());
            let stored = |db: &TempDb| {
                let store = db.store.clone();
                async move {
                    storage::HoldingRepository::get_holding(store.as_ref(), &btc().id)
                        .await
                        .unwrap()
                        .unwrap()
                }
            };
            assert_eq!(stored(&db).await.qty().get(), dec!(0.000314), "deferred");
            assert_eq!(b.position(&btc().id).qty().get(), dec!(0.001256));
            let f = b.settle(&tick()).await.unwrap();
            let (qty, px) = if rescaled {
                (dec!(0.001256), dec!(15909.62))
            } else {
                (dec!(0.000314), dec!(63638.48))
            };
            assert_eq!((f[0].qty.get(), f[0].price.get()), (qty, px), "{exec}");
            let p = stored(&db).await;
            assert_eq!(p.qty().get(), dec!(0.002512), "{exec}");
            assert_eq!(p.cost_basis().get(), dec!(40.36496544), "{exec}");
            assert_eq!(b.position(&btc().id), p);
            let account = parse_positions(
                &PNL.replace(r#""units":0.000314"#, r#""units":0.000628"#),
                false,
            )
            .unwrap();
            let now = Timestamp::from_millis(1_794_949_260_000);
            assert!(
                account_matches(&btc().id, p.qty().get(), 100000, &account, &b.splits, now).is_ok()
            );
        }
    }

    #[test]
    fn the_account_must_match_the_books_both_ways() {
        let id = btc().id.clone();
        let pos = parse_positions(PNL, false).unwrap();
        let t = Timestamp::from_millis(0);
        assert!(account_matches(&id, dec!(0.000314), 100000, &pos, &[], t).is_ok());
        let more = account_matches(&id, dec!(0.0004), 100000, &pos, &[], t).unwrap_err();
        assert!(more.to_string().contains("closed outside the bot"));
        let less = account_matches(&id, dec!(0.0001), 100000, &pos, &[], t).unwrap_err();
        assert!(less.to_string().contains("opened outside the bot"));
        assert!(
            account_matches(&id, dec!(0), 999, &pos, &[], t).is_ok(),
            "other instrument"
        );
    }

    /// The account holds 0.000314 (`PNL`). A 2-for-1 split at day 10:
    /// books at 0.000628 (split booked, eToro not yet) or 0.000157
    /// (eToro adjusted first) pass from 7 days before to 7 days after it;
    /// 8 days after, or by another ratio, or for another instrument's
    /// split, they stop the run as before.
    #[test]
    fn a_recent_split_may_leave_the_account_on_the_old_scale() {
        let id = btc().id.clone();
        let pos = parse_positions(PNL, false).unwrap();
        let day = 86_400_000;
        let split = |inst: &InstrumentId| {
            Split::new(bot_core::SplitSpec {
                instrument: inst.clone(),
                ratio: dec!(2),
                at: Timestamp::from_millis(10 * day),
            })
            .unwrap()
        };
        let s = [split(&id)];
        let at = |d: i64| Timestamp::from_millis(d * day);
        for (held, d) in [
            (dec!(0.000628), 17),
            (dec!(0.000157), 3),
            (dec!(0.000628), 10),
        ] {
            assert!(
                account_matches(&id, held, 100000, &pos, &s, at(d)).is_ok(),
                "{held} {d}"
            );
        }
        assert!(account_matches(&id, dec!(0.000628), 100000, &pos, &s, at(18)).is_err());
        assert!(account_matches(&id, dec!(0.000942), 100000, &pos, &s, at(10)).is_err());
        let other = [split(&"etoro:ETH".parse().unwrap())];
        assert!(account_matches(&id, dec!(0.000628), 100000, &pos, &other, at(10)).is_err());
    }

    /// Reconcile over `db` with `fake`'s canned replies (BTC, no splits).
    async fn reconcile_btc(fake: &Fake, db: &TempDb) -> Result<Vec<Fill>, ExchangeError> {
        reconcile(
            fake,
            &[(btc(), 100000)],
            db.store.as_ref(),
            std::time::Duration::ZERO,
            &[],
        )
        .await
    }

    /// Only the leveraged position 7: no real units on the account.
    const PNL_NO_REAL: &str = r#"{"clientPortfolio":{"positions":[{"positionID":7,"openDateTime":"2026-11-10T00:00:00Z","instrumentID":100000,"isBuy":true,"leverage":2,"units":1,"settlementTypeID":0}],"credit":1}}"#;

    /// Fault matrix 1: a crash between journaling and sending leaves a
    /// row without eToro's order id. It can't be looked up (eToro's
    /// lookup by request id answers 404), so reconcile closes it; the
    /// account holds no real units, the books none: start allowed,
    /// nothing booked.
    #[tokio::test]
    async fn a_row_without_an_id_is_closed_and_an_untouched_account_starts() {
        use storage::{HoldingRepository, OrderJournal};
        let db = TempDb::new().await;
        db.store
            .insert_pending("tbrun-o-1", &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        let fake = Fake::default();
        fake.reply(200, PNL_NO_REAL);
        assert!(reconcile_btc(&fake, &db).await.unwrap().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        assert_eq!(db.store.get_holding(&btc().id).await.unwrap(), None);
        assert_eq!(
            fake.sent.lock().unwrap().len(),
            1,
            "only the portfolio read"
        );
    }

    /// Fault matrix 2: the submit timed out (5xx) after eToro opened the
    /// position. The row has no order id to look up and is closed; the
    /// account then holds 0.000314 BTC the books don't: the start is
    /// refused (never adopted, never sold blind) for a person to sort out.
    #[tokio::test]
    async fn an_accepted_submit_whose_reply_was_lost_refuses_the_start() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        db.store
            .insert_pending("tbrun-o-1", &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        let fake = Fake::default();
        fake.reply(200, PNL);
        let e = reconcile_btc(&fake, &db).await.unwrap_err();
        assert!(e.to_string().contains("opened outside the bot"), "{e}");
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Fault matrix 3: the open was booked (`open-<order>-<position>`)
    /// before a crash beat the row's close; reconcile reads the order
    /// again and books nothing twice: one trade, holding 0.000314 = the
    /// account's.
    #[tokio::test]
    async fn a_fill_already_in_the_books_is_not_recovered_again() {
        use storage::{AuditLog, HoldingRepository, Ledger, OrderJournal};
        let db = TempDb::new().await;
        db.store
            .insert_pending("tbrun-o-1", &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        db.store.mark_open("tbrun-o-1", 394898072).await.unwrap();
        let oid = OrderId::new("tbrun-o-1").unwrap();
        let (_, _, fills) = parse_open(LOOKUP_FILLED, &oid, &btc().id).unwrap();
        let (venue_id, fill) = &fills[0];
        assert_eq!(venue_id, "open-394898072-3644945509");
        db.store
            .record_venue_fill(fill, &btc(), venue_id, "tbrun-o-1")
            .await
            .unwrap()
            .unwrap();
        let fake = Fake::default();
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        assert!(reconcile_btc(&fake, &db).await.unwrap().is_empty());
        assert_eq!(db.store.all_trades().await.unwrap().len(), 1);
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert_eq!(h.qty().get(), dec!(0.000314));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Fault matrix 4, eToro's form: an order still waiting at restart
    /// (a `mit`, status 12, on the waiting list) is cancelled and read to
    /// its end (7): row closed, nothing booked. eToro executes an order
    /// whole into positions, so there is no partly filled rest to keep.
    #[tokio::test]
    async fn a_waiting_order_is_cancelled_at_restart_with_nothing_booked() {
        use storage::{HoldingRepository, OrderJournal};
        let db = TempDb::new().await;
        db.store
            .insert_pending("tbrun-o-1", &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        db.store.mark_open("tbrun-o-1", 394815785).await.unwrap();
        let waiting = r#"{"orderId":394815785,"status":{"id":12,"name":"PendingTriggeredRate"},"positionExecutions":[]}"#;
        let fake = Fake::default();
        let sent = fake.sent.clone();
        fake.reply(200, waiting);
        fake.reply(
            200,
            r#"{"clientPortfolio":{"positions":[],"orders":[{"orderID":394815785}],"credit":1}}"#,
        );
        fake.reply(200, waiting);
        fake.reply(200, r#"{"orderId":394815785,"referenceId":""}"#);
        fake.reply(
            200,
            r#"{"orderId":394815785,"status":{"id":7,"name":"Canceled"},"positionExecutions":[]}"#,
        );
        fake.reply(200, PNL_EMPTY);
        assert!(reconcile_btc(&fake, &db).await.unwrap().is_empty());
        assert_eq!(
            sent.lock().unwrap()[3],
            (
                "/api/v2/trading/execution/demo/orders/394815785".to_owned(),
                "DELETE".to_owned()
            )
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        assert_eq!(db.store.get_holding(&btc().id).await.unwrap(), None);
    }

    /// Fault matrix 5: a resting buy (`mit`) is cancelled, but it had
    /// already triggered: the next settle finds the position it opened
    /// (as `a_triggered_mit_is_found_through_its_execution`) and reports
    /// the fill once; nothing is left open or cancelling, the position is
    /// the executed 0.011185.
    #[tokio::test]
    async fn a_cancel_that_lost_the_race_to_a_trigger_reports_the_fill_once() {
        let db = TempDb::new().await;
        let fake = Fake::default();
        let pnl = |pending: bool| {
            let orders = if pending {
                r#"[{"orderID":394898490}]"#
            } else {
                "[]"
            };
            format!(
                r#"{{"clientPortfolio":{{"positions":[{{"positionID":3644994131,"orderID":394920309,"openDateTime":"2026-11-17T20:01:12.583Z","instrumentID":100000,"leverage":1,"units":0.011185,"settlementTypeID":1}}],"orders":{orders},"credit":1}}}}"#
            )
        };
        let waiting = r#"{"orderId":394898490,"type":"mit","status":{"id":12,"name":"PendingTriggeredRate"},"positionExecutions":[]}"#;
        fake.reply(200, r#"{"orderId":394898490}"#);
        fake.reply(200, &pnl(true));
        fake.reply(200, waiting);
        fake.reply(200, r#"{"orderId":394898490,"referenceId":""}"#); // DELETE accepted
        fake.reply(200, &pnl(false));
        fake.reply(200, waiting);
        fake.reply(200, r#"{"orderId":394898490,"type":"mit","status":{"id":3,"name":"Filled"},"positionExecutions":[{"positionId":3644994131,"openingData":{"executionTime":"2026-11-17T20:01:12.583Z","units":0.011185,"avgPrice":1787.34,"fees":0.2}}]}"#);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        b.settle(&close_bar("1790")).await.unwrap();
        b.submit(limit(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(0.011185))),
            dec!(1788.135),
        ))
        .await
        .unwrap();
        assert!(b.settle(&tick()).await.unwrap().is_empty());
        b.cancel(OrderId::new("o-1").unwrap()).await.unwrap();
        assert_eq!(b.cancelling_orders().len(), 1);
        let f = b.settle(&tick()).await.unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].qty.get(), dec!(0.011185));
        assert!(b.open_orders().is_empty() && b.cancelling_orders().is_empty());
        assert_eq!(b.position(&btc().id).qty().get(), dec!(0.011185));
    }

    /// Fault matrix 6: the database fails right after eToro filled the
    /// demo buy. Settle stops with the storage error, nothing booked, the
    /// row left open; the next start's reconcile books the open under the
    /// row (0.000314 @ 63,638.48, fee 0.2), closes it, hands the fill over
    /// (for `on_fill`), and the account then matches the books.
    #[tokio::test]
    async fn a_fill_the_books_failed_to_store_is_recovered_at_the_next_start() {
        use crate::test_db::FailingBooks;
        use storage::{HoldingRepository, OrderJournal};
        let db = TempDb::new().await;
        let books = FailingBooks::new(db.store.clone());
        let fake = Fake::default();
        fake.reply(200, OPEN_ACK);
        fake.reply(200, LOOKUP_FILLED);
        let mut b = EtoroBroker::open(
            Box::new(fake),
            vec![(btc(), 100000)],
            "tbrun".into(),
            books.clone(),
        )
        .await
        .unwrap();
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(20))),
        ))
        .await
        .unwrap();
        books.fail_writes(true);
        let e = b.settle(&tick()).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Storage(_)), "{e}");
        assert_eq!(db.store.get_holding(&btc().id).await.unwrap(), None);
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);
        drop(b);

        books.fail_writes(false);
        let fake = Fake::default();
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, LOOKUP_FILLED);
        fake.reply(200, PNL);
        let got = reconcile_btc(&fake, &db).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].order_id.as_str(), "tbrun-o-1");
        assert_eq!(
            (got[0].qty.get(), got[0].price.get()),
            (dec!(0.000314), dec!(63638.48))
        );
        let h = db.store.get_holding(&btc().id).await.unwrap().unwrap();
        assert_eq!(
            (h.qty().get(), h.cost_basis().get()),
            (dec!(0.000314), dec!(20.18248272))
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }
}
