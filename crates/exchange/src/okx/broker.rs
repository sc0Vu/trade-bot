//! OKX spot broker over signed REST (`tdMode` `cash`), modelled on
//! [`crate::binance::BinanceBroker`].
//!
//! `submit` journals the order `pending`, places it with `clOrdId` = run
//! tag + our id without its dash (OKX takes letters and digits only, at
//! most 32: `tb<tag>o12`), and journals OKX's `ordId` from the reply;
//! `settle` polls every working order (`GET /api/v5/trade/order`) and its
//! fills (`GET /api/v5/trade/fills?ordId=`, the last 3 days; older orders
//! from `fills-history`, 3 months), turning new fills into `Fill`s keyed
//! by OKX's `tradeId`, and drops an order only once OKX reports it ended
//! AND its fills add up to `accFillSz`. Fills surface at the next event,
//! never mid-strategy, as with the paper broker (invariant 3).
//!
//! Orders (docs, Place order, read 2026-12-24): market by base
//! (`tgtCcy` `base_ccy`) or by quote budget (`quote_ccy`, rounded toward
//! zero to 8 dp: never above the budget), always with `banAmend` true (OKX
//! would otherwise shrink a market order the balance can't cover and fill
//! the rest silently); limit GTC / IOC / FOK (`ordType` `limit`, `ioc`,
//! `fok`) sized in base. Stops are refused locally: OKX places them as
//! algo orders (`/trade/order-algo`), not built. Reduce-only is checked
//! locally (spot mode refuses the flag, 51139).
//!
//! Fees (fills: `fee` negative = charged, in `feeCcy`): the base on a buy,
//! the quote on a sell (OKX's default `feeType` 0, the received
//! currency), or the quote always (`feeType` 1); both map exactly. A
//! positive fee (a maker rebate) or a fee in a third currency is an error:
//! the books can't hold either.

use super::signed::OkxSignedClient;
use crate::{Books, Broker, ExchangeError};
use async_trait::async_trait;
use bot_core::{
    Fee, Fill, FillSpec, Instrument, InstrumentId, Liquidity, MarketEvent, Notional, Order,
    OrderId, OrderKind, Position, Price, Qty, Side, Size, TimeInForce, Timestamp,
};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// Decimal places sent for a quote budget (`sz` with `tgtCcy`
/// `quote_ccy`).
const QUOTE_DP: u32 = 8;
/// OKX's limit on `clOrdId`: letters and digits, at most 32.
pub const CLIENT_ID_MAX: usize = 32;
/// Most fills one fills request answers (`limit` max, docs).
const FILLS_PAGE: usize = 100;
/// Pages read for one order before giving up (5,000 fills).
const MAX_FILL_PAGES: usize = 50;
/// `/trade/fills` serves the last 3 days; an order created longer ago than
/// this (a margin under 3 days) is read from `/trade/fills-history`.
const RECENT_FILLS_MS: i64 = 2 * 86_400_000;
/// OKX: the order doesn't exist (never placed, or a cancelled order
/// without fills, which OKX keeps only 2 hours).
pub(super) const NO_SUCH_ORDER: i64 = 51603;
/// How often a run compares its holdings with the account
/// ([`OkxBroker::with_account_check`]): the balance endpoint allows 10
/// per 2 s.
pub const ACCOUNT_CHECK_EVERY: Duration = Duration::from_secs(60);

/// OKX's instrument id of `inst`: always `<base>-<quote>` for spot (see
/// [`super::public`]).
pub fn inst_id(inst: &Instrument) -> String {
    format!("{}-{}", inst.base, inst.quote)
}

/// The `clOrdId` sent for our `id` this run: [`crate::binance::run_tag`]
/// plus the id's letters and digits (`o-12` → `tb<tag>o12`). An id that
/// already carries the run-tag prefix (a reconciled fill's) is returned as
/// it is.
pub fn client_id(run_tag: &str, id: &OrderId) -> String {
    if id.as_str().starts_with(crate::binance::CLIENT_ID_PREFIX) {
        return id.to_string();
    }
    let own: String = id
        .as_str()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    format!("{run_tag}{own}")
}

struct LiveOrder {
    order: Order,
    /// `clOrdId` as sent; the journal's key.
    client_id: String,
    /// OKX's `ordId`. Status and cancel go by it, never by client id.
    venue_id: i64,
    /// Cancel sent; still polled until OKX reports it ended, so a fill
    /// that raced the cancel isn't lost.
    cancelling: bool,
    seen_trades: HashSet<String>,
    /// Base units across `seen_trades`.
    seen_qty: Qty,
}

/// What one poll found.
enum Polled {
    /// Ended, every fill recorded: drop it.
    Done,
    /// Working (or ended with fills still to come): poll again.
    Working,
}

/// See the module docs. Every order and fill goes through [`Books`]
/// exactly as on Binance: journaled `pending` before the request, `open`
/// on the reply, each fill recorded by OKX's trade id (idempotently),
/// `closed` after the last one. Positions are the books' holdings.
/// Pre-submit checks match `PaperBroker`'s (unknown instrument, reused id,
/// sell beyond holding minus pending sells, open-order caps), so a
/// strategy sees the same refusals in paper and live.
pub struct OkxBroker {
    client: OkxSignedClient,
    instruments: HashMap<InstrumentId, Instrument>,
    positions: HashMap<InstrumentId, Position>,
    open: Vec<LiveOrder>,
    run_tag: String,
    books: Arc<dyn Books>,
    recovered: Vec<Fill>,
    account_check: Option<(Duration, Option<std::time::Instant>)>,
}

impl OkxBroker {
    /// Starts from the holdings `books` has for `instruments`.
    pub async fn open(
        client: OkxSignedClient,
        instruments: Vec<Instrument>,
        run_tag: String,
        books: Arc<dyn Books>,
    ) -> Result<Self, ExchangeError> {
        let mut positions = HashMap::new();
        for i in &instruments {
            if let Some(p) = books.get_holding(&i.id).await? {
                p.check_against(i)
                    .map_err(|e| ExchangeError::Decode(format!("stored holding: {e}")))?;
                positions.insert(i.id.clone(), p);
            }
        }
        Ok(Self {
            client,
            instruments: instruments.into_iter().map(|i| (i.id.clone(), i)).collect(),
            positions,
            open: Vec::new(),
            run_tag,
            books,
            recovered: Vec::new(),
            account_check: None,
        })
    }

    /// Fills a startup reconcile recovered, handed to the strategy once
    /// through `take_recovered_fills`.
    pub fn with_recovered(mut self, fills: Vec<Fill>) -> Self {
        self.recovered = fills;
        self
    }

    /// At a candle with nothing of ours working and no fill this settle,
    /// at most every `every`, reads the account and stops the run when the
    /// books hold more of a coin than the account does
    /// ([`super::reconcile::check_balances`]).
    pub fn with_account_check(mut self, every: Duration) -> Self {
        self.account_check = Some((every, None));
        self
    }

    fn pending_sell_qty(&self, id: &InstrumentId) -> Qty {
        self.open
            .iter()
            .filter(|o| o.order.instrument == *id && o.order.side == Side::Sell)
            .map(|o| match o.order.size {
                Size::Base(q) => Qty::new((q.get() - o.seen_qty.get()).max(Decimal::ZERO)),
                Size::Quote(_) => Qty::ZERO,
            })
            .sum()
    }

    async fn poll(&mut self, idx: usize) -> Result<(Vec<Fill>, Polled), ExchangeError> {
        let (inst, venue_id) = {
            let o = &self.open[idx];
            let inst = self
                .instruments
                .get(&o.order.instrument)
                .ok_or_else(|| ExchangeError::UnknownInstrument(o.order.instrument.clone()))?
                .clone();
            (inst, o.venue_id)
        };
        let status = match order_status(&self.client, &inst, venue_id).await {
            Ok(s) => Some(s),
            // A cancelled order without fills is kept 2 hours only: gone
            // means ended; its fills (if any) still come from the fills.
            Err(ExchangeError::Venue {
                code: NO_SUCH_ORDER,
                ..
            }) => None,
            Err(e) => return Err(e),
        };
        let created = self.open[idx].order.created_at;
        let rows = order_fills(&self.client, &inst, venue_id, created).await?;
        let mut fills = Vec::new();
        for f in &rows {
            let tid = trade_id(f)?;
            if self.open[idx].seen_trades.contains(&tid) {
                continue;
            }
            let order = &self.open[idx].order;
            let fill = to_fill(&inst, &order.id, order.side, f)?;
            let recorded = self
                .books
                .record_venue_fill(&fill, &inst, &tid, &self.open[idx].client_id)
                .await?;
            self.open[idx].seen_trades.insert(tid);
            self.open[idx].seen_qty += fill.qty;
            if let Some((_, position)) = recorded {
                self.positions.insert(fill.instrument.clone(), position);
                fills.push(fill);
            }
        }
        let seen = self.open[idx].seen_qty.get();
        let done = match &status {
            Some(s) => s.ended && s.filled == seen,
            None => {
                tracing::warn!(
                    client_order_id = %self.open[idx].client_id,
                    "OKX no longer knows the order (cancelled unfilled over 2 h ago); closed \
                     with the fills OKX lists"
                );
                true
            }
        };
        if done {
            self.books.mark_closed(&self.open[idx].client_id).await?;
            return Ok((fills, Polled::Done));
        }
        Ok((fills, Polled::Working))
    }
}

/// What `GET /api/v5/trade/order` says about an order.
pub(super) struct Status {
    /// `filled`, `canceled` or `mmp_canceled`: nothing more will fill.
    pub ended: bool,
    /// `accFillSz`: base units filled so far.
    pub filled: Decimal,
    /// `ordId`.
    pub venue_id: i64,
}

/// Reads an order by OKX id.
pub(super) async fn order_status(
    client: &OkxSignedClient,
    inst: &Instrument,
    venue_id: i64,
) -> Result<Status, ExchangeError> {
    let data = client
        .get(
            "/api/v5/trade/order",
            &[("instId", inst_id(inst)), ("ordId", venue_id.to_string())],
        )
        .await?;
    parse_status(&data)
}

/// Parses an order details `data`.
pub(super) fn parse_status(data: &Value) -> Result<Status, ExchangeError> {
    let o = data
        .as_array()
        .and_then(|a| a.first())
        .ok_or_else(|| ExchangeError::Decode("order details: no order".into()))?;
    let ended = match o["state"].as_str() {
        Some("filled" | "canceled" | "mmp_canceled") => true,
        Some("live" | "partially_filled") => false,
        other => {
            return Err(ExchangeError::Decode(format!(
                "order details: state {other:?}"
            )));
        }
    };
    let filled = match o["accFillSz"].as_str() {
        Some("") => Decimal::ZERO,
        Some(t) => super::public::dec(t, "accFillSz")?,
        None => return Err(ExchangeError::Decode("order details: accFillSz".into())),
    };
    Ok(Status {
        ended,
        filled,
        venue_id: venue_id(o)?,
    })
}

/// `ordId` of an order entry, as the journal's integer.
pub(super) fn venue_id(o: &Value) -> Result<i64, ExchangeError> {
    o["ordId"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ExchangeError::Decode("ordId".into()))
}

/// Every fill of order `venue_id` on `inst`, newest first as OKX pages
/// them (`after` = the oldest `billId` seen, 100 a page, until a short
/// page). An order created within [`RECENT_FILLS_MS`] of now is read from
/// `/trade/fills` (3 days), an older one from `/trade/fills-history` (3
/// months).
pub(super) async fn order_fills(
    client: &OkxSignedClient,
    inst: &Instrument,
    venue_id: i64,
    created: Timestamp,
) -> Result<Vec<Value>, ExchangeError> {
    let path = if client.now_millis() - created.as_millis() < RECENT_FILLS_MS {
        "/api/v5/trade/fills"
    } else {
        "/api/v5/trade/fills-history"
    };
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_FILL_PAGES {
        let mut q = vec![
            ("instType", "SPOT".to_owned()),
            ("instId", inst_id(inst)),
            ("ordId", venue_id.to_string()),
            ("limit", FILLS_PAGE.to_string()),
        ];
        if let Some(a) = &after {
            q.push(("after", a.clone()));
        }
        let page = client.get(path, &q).await?;
        let rows = page
            .as_array()
            .ok_or_else(|| ExchangeError::Decode(format!("{path}: not a list")))?;
        for r in rows {
            after = Some(
                r["billId"]
                    .as_str()
                    .ok_or_else(|| ExchangeError::Decode("fill billId".into()))?
                    .to_owned(),
            );
            all.push(r.clone());
        }
        if rows.len() < FILLS_PAGE {
            return Ok(all);
        }
    }
    Err(ExchangeError::Decode(format!(
        "{path}: order {venue_id} has more than {} fills",
        FILLS_PAGE * MAX_FILL_PAGES
    )))
}

/// OKX's `tradeId` of a fill (unique per instrument).
pub(super) fn trade_id(f: &Value) -> Result<String, ExchangeError> {
    f["tradeId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ExchangeError::Decode("fill tradeId".into()))
}

/// One fills entry as a fill of order `order_id` on `inst` (module docs
/// for the fee).
pub(super) fn to_fill(
    inst: &Instrument,
    order_id: &OrderId,
    order_side: Side,
    f: &Value,
) -> Result<Fill, ExchangeError> {
    let text = |k: &str| {
        f[k].as_str()
            .ok_or_else(|| ExchangeError::Decode(format!("fill {k}")))
    };
    let dec = |k: &str| -> Result<Decimal, ExchangeError> {
        super::public::dec(text(k)?, &format!("fill {k}"))
    };
    let side = match text("side")? {
        "buy" => Side::Buy,
        "sell" => Side::Sell,
        other => return Err(ExchangeError::Decode(format!("fill side {other:?}"))),
    };
    if side != order_side {
        return Err(ExchangeError::Decode(
            "fill side differs from order side".into(),
        ));
    }
    // OKX: charged is negative; our fee is what was paid.
    let paid = -dec("fee")?;
    if paid < Decimal::ZERO {
        return Err(ExchangeError::Decode(format!(
            "OKX paid a rebate on trade {}: the books record fees, not rebates",
            text("tradeId")?
        )));
    }
    let ccy = text("feeCcy")?;
    let fee = if ccy == inst.base.as_str() {
        Fee::Base(Qty::new(paid))
    } else if ccy == inst.quote.as_str() || paid.is_zero() {
        Fee::Quote(Notional::new(paid))
    } else {
        return Err(ExchangeError::Decode(format!(
            "OKX charged a fee in {ccy} on {}: only its base or quote can be booked",
            inst.id
        )));
    };
    let ts: i64 = text("fillTime")?
        .parse()
        .map_err(|_| ExchangeError::Decode("fill fillTime".into()))?;
    Fill::new(FillSpec {
        order_id: order_id.clone(),
        instrument: inst.id.clone(),
        side,
        qty: Qty::new(dec("fillSz")?),
        price: Price::new(dec("fillPx")?),
        fee,
        liquidity: if text("execType")? == "M" {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        },
        ts: Timestamp::from_millis(ts),
    })
    .map_err(|e| ExchangeError::Decode(e.to_string()))
}

/// Plain decimal text: no exponent, no trailing zeros.
fn text(d: Decimal) -> String {
    d.normalize().to_string()
}

/// The `POST /api/v5/trade/order` body for `o`, or a local refusal of
/// what this broker doesn't place (module docs).
pub(super) fn order_body(
    o: &Order,
    inst: &Instrument,
    client_id: &str,
) -> Result<Value, ExchangeError> {
    let mut b = json!({
        "instId": inst_id(inst),
        "tdMode": "cash",
        "side": match o.side { Side::Buy => "buy", Side::Sell => "sell" },
        "clOrdId": client_id,
    });
    let base = |size: Size| match size {
        Size::Base(q) => Ok(text(q.get())),
        Size::Quote(_) => Err(ExchangeError::Rejected(
            "an OKX limit order is sized in base units",
        )),
    };
    match o.kind {
        OrderKind::Market => {
            b["ordType"] = json!("market");
            b["banAmend"] = json!(true);
            match o.size {
                Size::Base(q) => {
                    b["sz"] = json!(text(q.get()));
                    b["tgtCcy"] = json!("base_ccy");
                }
                Size::Quote(n) => {
                    let sz = n
                        .get()
                        .round_dp_with_strategy(QUOTE_DP, RoundingStrategy::ToZero);
                    b["sz"] = json!(text(sz));
                    b["tgtCcy"] = json!("quote_ccy");
                }
            }
        }
        OrderKind::Limit { price, tif } => {
            b["ordType"] = json!(match tif {
                TimeInForce::Gtc => "limit",
                TimeInForce::Ioc => "ioc",
                TimeInForce::Fok => "fok",
            });
            b["px"] = json!(text(price.get()));
            b["sz"] = json!(base(o.size)?);
        }
        OrderKind::StopMarket { .. } | OrderKind::StopLimit { .. } => {
            return Err(ExchangeError::Rejected(
                "stop orders on OKX are not supported yet (algo orders)",
            ));
        }
    }
    Ok(b)
}

#[async_trait]
impl Broker for OkxBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        let inst = self
            .instruments
            .get(&order.instrument)
            .ok_or_else(|| ExchangeError::UnknownInstrument(order.instrument.clone()))?
            .clone();
        if self.open.iter().any(|o| o.order.id == order.id) {
            return Err(ExchangeError::DuplicateOrder(order.id.clone()));
        }
        crate::check_reduce_only(self.position(&order.instrument).qty().get(), &order)?;
        crate::check_open_count(
            &inst,
            self.open.iter().filter(|o| !o.cancelling).map(|o| &o.order),
            &order,
        )?;
        if let (Side::Sell, Size::Base(q)) = (order.side, order.size) {
            let held = self.position(&order.instrument).qty();
            if self.pending_sell_qty(&order.instrument) + q > held {
                return Err(ExchangeError::Rejected("sell exceeds holding"));
            }
        }
        let client_id = self.client_order_id(&order.id);
        if client_id.len() > CLIENT_ID_MAX {
            return Err(ExchangeError::Rejected(
                "client order id longer than 32 chars",
            ));
        }
        let body = order_body(&order, &inst, &client_id)?;
        // Journal first: if the request reaches OKX and the reply is lost,
        // the pending row is how a restart finds the order.
        self.books
            .insert_pending(&client_id, &order.instrument, order.side, order.created_at)
            .await?;
        let ack = match self.client.post_one("/api/v5/trade/order", &body).await {
            Ok(a) => a,
            Err(e) => {
                // A refusal means no order exists. Anything else (timeout,
                // 51149 "timed out", garbled reply) leaves it pending.
                if e.is_order_rejection() {
                    self.books.mark_closed(&client_id).await?;
                }
                return Err(e);
            }
        };
        let venue_id = venue_id(&ack)?;
        self.books.mark_open(&client_id, venue_id).await?;
        let id = order.id.clone();
        self.open.push(LiveOrder {
            order,
            client_id,
            venue_id,
            cancelling: false,
            seen_trades: HashSet::new(),
            seen_qty: Qty::ZERO,
        });
        Ok(id)
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        let o = self
            .open
            .iter_mut()
            .find(|o| o.order.id == id && !o.cancelling)
            .ok_or_else(|| ExchangeError::UnknownOrder(id.clone()))?;
        let inst = self
            .instruments
            .get(&o.order.instrument)
            .ok_or_else(|| ExchangeError::UnknownInstrument(o.order.instrument.clone()))?;
        self.client
            .post_one(
                "/api/v5/trade/cancel-order",
                &json!({ "instId": inst_id(inst), "ordId": o.venue_id.to_string() }),
            )
            .await?;
        // Accepted is not cancelled (docs): polled until OKX says ended.
        o.cancelling = true;
        Ok(())
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        let mut fills = Vec::new();
        let mut idx = 0;
        while idx < self.open.len() {
            let (new, state) = self.poll(idx).await?;
            fills.extend(new);
            match state {
                Polled::Done => {
                    self.open.remove(idx);
                }
                Polled::Working => idx += 1,
            }
        }
        fills.sort_by_key(|f| f.ts);
        if let Some((every, last)) = self.account_check.as_mut()
            && matches!(event, MarketEvent::Candle(_))
            && self.open.is_empty()
            && fills.is_empty()
            && last.is_none_or(|t| t.elapsed() >= *every)
        {
            *last = Some(std::time::Instant::now());
            let instruments: Vec<Instrument> = self.instruments.values().cloned().collect();
            super::reconcile::check_balances(&self.client, &instruments, self.books.as_ref())
                .await?;
        }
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

    /// The `clOrdId` sent ([`client_id`]).
    fn client_order_id(&self, id: &OrderId) -> String {
        client_id(&self.run_tag, id)
    }

    fn take_recovered_fills(&mut self) -> Vec<Fill> {
        std::mem::take(&mut self.recovered)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::okx::signed::fake::{FakeOkx, client};
    use crate::test_db::TempDb;
    use bot_core::{Asset, AssetClass, InstrumentSpec, OrderSpec};
    use rust_decimal_macros::dec;
    use storage::{HoldingRepository, OrderJournal, OrderStatus};

    pub(crate) fn btcusdt() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "okx:BTCUSDT".parse().unwrap(),
            class: AssetClass::Spot,
            base: Asset::new("BTC").unwrap(),
            quote: Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.1)),
            lot_size: Qty::new(dec!(0.00000001)),
            min_qty: Qty::new(dec!(0.00001)),
            min_notional: Notional::ZERO,
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap()
    }

    /// One fills entry as OKX writes it (the docs' example shape).
    pub(crate) fn fill_row(
        trade: &str,
        ord: &str,
        side: &str,
        px: &str,
        sz: &str,
        fee: &str,
        ccy: &str,
    ) -> String {
        format!(
            r#"{{"instType":"SPOT","instId":"BTC-USDT","tradeId":"{trade}","ordId":"{ord}","clOrdId":"","billId":"9{trade}","side":"{side}","fillPx":"{px}","fillSz":"{sz}","fee":"{fee}","feeCcy":"{ccy}","execType":"T","fillTime":"1708587373361","ts":"1708587373362"}}"#
        )
    }

    pub(crate) fn order_row(ord: &str, state: &str, acc: &str) -> String {
        format!(
            r#"[{{"instId":"BTC-USDT","ordId":"{ord}","clOrdId":"","state":"{state}","accFillSz":"{acc}","side":"buy"}}]"#
        )
    }

    async fn broker() -> (OkxBroker, FakeOkx, TempDb) {
        let t = FakeOkx::default();
        let db = TempDb::new().await;
        let b = OkxBroker::open(
            client(&t),
            vec![btcusdt()],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        (b, t, db)
    }

    fn order(id: &str, side: Side, size: Size, kind: OrderKind) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(id).unwrap(),
            instrument: btcusdt().id.clone(),
            side,
            size,
            kind,
            // The fake client's clock: a fresh order (fills, not history).
            created_at: Timestamp::from_millis(1_607_418_537_715),
        })
        .unwrap()
    }

    fn any_event() -> MarketEvent {
        MarketEvent::SessionOpen {
            venue: bot_core::VenueId::new("okx").unwrap(),
            ts: Timestamp::from_millis(0),
        }
    }

    fn body(t: &FakeOkx, i: usize) -> Value {
        serde_json::from_str(&t.sent()[i].body).unwrap()
    }

    #[test]
    fn client_ids_are_alphanumeric_and_run_tagged() {
        let tag = crate::binance::run_tag(1_700_000_000_000);
        let id = client_id(&tag, &OrderId::new("o-12").unwrap());
        assert_eq!(id, format!("{tag}o12"));
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()) && id.len() <= 32);
        let recovered = OrderId::new("tbabc-o-3").unwrap();
        assert_eq!(client_id(&tag, &recovered), "tbabc-o-3");
    }

    /// Bodies per kind: market by base and by quote (8 dp toward zero,
    /// never above the budget), always banAmend; limit GTC/IOC; stops refused
    /// before anything is sent (a quote-sized limit is refused by core).
    #[test]
    fn order_bodies_follow_the_docs() {
        let i = btcusdt();
        let m = order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(10.123456789))),
            OrderKind::Market,
        );
        assert_eq!(
            order_body(&m, &i, "tbruno1").unwrap(),
            json!({"instId":"BTC-USDT","tdMode":"cash","side":"buy","clOrdId":"tbruno1",
                   "ordType":"market","banAmend":true,"sz":"10.12345678","tgtCcy":"quote_ccy"})
        );
        let s = order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(0.00100))),
            OrderKind::Market,
        );
        let b = order_body(&s, &i, "x").unwrap();
        assert_eq!(
            (b["sz"].as_str(), b["tgtCcy"].as_str()),
            (Some("0.001"), Some("base_ccy"))
        );
        let l = order(
            "o-3",
            Side::Buy,
            Size::Base(Qty::new(dec!(0.5))),
            OrderKind::Limit {
                price: Price::new(dec!(40000.0)),
                tif: TimeInForce::Ioc,
            },
        );
        let b = order_body(&l, &i, "x").unwrap();
        assert_eq!(
            (b["ordType"].as_str(), b["px"].as_str(), b["sz"].as_str()),
            (Some("ioc"), Some("40000"), Some("0.5"))
        );
        assert!(b.get("banAmend").is_none());
        let stop = order(
            "o-4",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopMarket {
                stop: Price::new(dec!(1)),
            },
        );
        assert!(order_body(&stop, &i, "x").unwrap_err().is_order_rejection());
    }

    /// A fill's fee: charged negative, booked positive, in base on a buy
    /// and quote on a sell; a rebate or a third currency is refused.
    #[test]
    fn fills_map_fee_side_and_liquidity() {
        let i = btcusdt();
        let id = OrderId::new("o-1").unwrap();
        let v: Value = serde_json::from_str(&fill_row(
            "7",
            "1",
            "buy",
            "51858",
            "0.00192834",
            "-0.00000192834",
            "BTC",
        ))
        .unwrap();
        let f = to_fill(&i, &id, Side::Buy, &v).unwrap();
        assert_eq!(f.qty, Qty::new(dec!(0.00192834)));
        assert_eq!(f.price, Price::new(dec!(51858)));
        assert_eq!(f.fee, Fee::Base(Qty::new(dec!(0.00000192834))));
        assert_eq!(f.liquidity, Liquidity::Taker);
        assert_eq!(f.ts, Timestamp::from_millis(1_708_587_373_361));
        let v: Value = serde_json::from_str(&fill_row(
            "8", "1", "sell", "50000", "0.001", "-0.05", "USDT",
        ))
        .unwrap();
        assert_eq!(
            to_fill(&i, &id, Side::Sell, &v).unwrap().fee,
            Fee::Quote(Notional::new(dec!(0.05)))
        );
        assert!(to_fill(&i, &id, Side::Buy, &v).is_err(), "side differs");
        let rebate: Value =
            serde_json::from_str(&fill_row("9", "1", "sell", "1", "1", "0.01", "USDT")).unwrap();
        assert!(to_fill(&i, &id, Side::Sell, &rebate).is_err());
        let okb: Value =
            serde_json::from_str(&fill_row("9", "1", "sell", "1", "1", "-0.01", "OKB")).unwrap();
        assert!(to_fill(&i, &id, Side::Sell, &okb).is_err());
    }

    /// Market quote buy round trip: journaled pending, then open with
    /// OKX's ordId; settle reads the order and its fills, books the fill
    /// (holding = 0.00192834 − 0.00000192834 fee = 0.00192641166 BTC),
    /// closes the row, and a second settle sends nothing.
    #[tokio::test]
    async fn market_buy_round_trip() {
        let (mut b, t, db) = broker().await;
        t.ok(r#"[{"ordId":"680800019749904384","clOrdId":"tbruno1","sCode":"0","sMsg":""}]"#);
        let o = order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(100))),
            OrderKind::Market,
        );
        b.submit(o).await.unwrap();
        assert_eq!(body(&t, 0)["clOrdId"], "tbruno1");
        let row = &db.store.unfinished_orders().await.unwrap()[0];
        assert_eq!(
            (row.status, row.venue_order_id),
            (OrderStatus::Open, Some(680_800_019_749_904_384))
        );

        t.ok(&order_row("680800019749904384", "filled", "0.00192834"));
        t.ok(&format!(
            "[{}]",
            fill_row(
                "744876980",
                "680800019749904384",
                "buy",
                "51858",
                "0.00192834",
                "-0.00000192834",
                "BTC"
            )
        ));
        let fills = b.settle(&any_event()).await.unwrap();
        assert_eq!(fills.len(), 1);
        let paths = t.paths();
        assert_eq!(
            paths[1],
            "/api/v5/trade/order?instId=BTC-USDT&ordId=680800019749904384"
        );
        assert_eq!(
            paths[2],
            "/api/v5/trade/fills?instType=SPOT&instId=BTC-USDT&ordId=680800019749904384&limit=100"
        );
        assert_eq!(
            b.position(&btcusdt().id).qty(),
            Qty::new(dec!(0.00192641166))
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        assert!(b.open_orders().is_empty());
        let held = db.store.get_holding(&btcusdt().id).await.unwrap().unwrap();
        assert_eq!(held.qty(), Qty::new(dec!(0.00192641166)));
        let n = t.sent().len();
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert_eq!(t.sent().len(), n, "nothing working, nothing asked");
    }

    /// Partial fills come once each; the order stays until accFillSz is
    /// covered and OKX says it ended.
    #[tokio::test]
    async fn partial_fills_are_reported_once_each() {
        let (mut b, t, _db) = broker().await;
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        let lim = OrderKind::Limit {
            price: Price::new(dec!(100)),
            tif: TimeInForce::Gtc,
        };
        b.submit(order("o-1", Side::Buy, Size::Base(Qty::new(dec!(2))), lim))
            .await
            .unwrap();
        t.ok(&order_row("5", "partially_filled", "1"));
        t.ok(&format!(
            "[{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        assert_eq!(b.settle(&any_event()).await.unwrap().len(), 1);
        assert_eq!(b.open_orders().len(), 1);
        // Status ahead of fills: ended, but the second fill isn't listed yet.
        t.ok(&order_row("5", "filled", "2"));
        t.ok(&format!(
            "[{}]",
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert_eq!(b.open_orders().len(), 1, "kept until its fills add up");
        t.ok(&order_row("5", "filled", "2"));
        t.ok(&format!(
            "[{},{}]",
            fill_row("2", "5", "buy", "100", "1", "-0.001", "BTC"),
            fill_row("1", "5", "buy", "100", "1", "-0.001", "BTC")
        ));
        let f = b.settle(&any_event()).await.unwrap();
        assert_eq!(f.len(), 1);
        assert!(b.open_orders().is_empty());
        assert_eq!(b.position(&btcusdt().id).qty(), Qty::new(dec!(1.998)));
    }

    /// A refusal (51008) closes the journal row and leaves no order; a
    /// transport failure leaves the row pending for the next reconcile.
    #[tokio::test]
    async fn refused_submit_closes_lost_reply_stays_pending() {
        let (mut b, t, db) = broker().await;
        t.reply(
            200,
            r#"{"code":"1","msg":"","data":[{"ordId":"","clOrdId":"tbruno1","sCode":"51008","sMsg":"Order failed. Insufficient USDT balance in account"}]}"#,
        );
        let e = b
            .submit(order(
                "o-1",
                Side::Buy,
                Size::Quote(Notional::new(dec!(100))),
                OrderKind::Market,
            ))
            .await
            .unwrap_err();
        assert!(e.is_order_rejection(), "{e}");
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        assert!(b.open_orders().is_empty());
        // No canned reply: the fake fails like a lost connection.
        let e = b
            .submit(order(
                "o-2",
                Side::Buy,
                Size::Quote(Notional::new(dec!(100))),
                OrderKind::Market,
            ))
            .await
            .unwrap_err();
        assert!(!e.is_order_rejection());
        let rows = db.store.unfinished_orders().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].status, rows[0].client_order_id.as_str()),
            (OrderStatus::Pending, "tbruno2")
        );
    }

    /// Refusals the paper broker makes, made here too, before any request.
    #[tokio::test]
    async fn refuses_like_the_paper_broker_without_calling_okx() {
        let (mut b, t, _db) = broker().await;
        let sell = order(
            "o-1",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        );
        assert!(b.submit(sell).await.unwrap_err().is_order_rejection());
        let stop = order(
            "o-2",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopMarket {
                stop: Price::new(dec!(1)),
            },
        );
        assert!(b.submit(stop).await.unwrap_err().is_order_rejection());
        assert!(t.sent().is_empty());
    }

    /// Cancel goes by ordId; the order stays (cancelling) until OKX says
    /// it ended. One OKX no longer knows (cancelled unfilled over 2 h ago)
    /// is closed with the fills OKX lists (none).
    #[tokio::test]
    async fn cancel_is_polled_until_ended() {
        let (mut b, t, db) = broker().await;
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        let lim = OrderKind::Limit {
            price: Price::new(dec!(100)),
            tif: TimeInForce::Gtc,
        };
        let id = b
            .submit(order("o-1", Side::Buy, Size::Base(Qty::new(dec!(2))), lim))
            .await
            .unwrap();
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        b.cancel(id.clone()).await.unwrap();
        assert_eq!(body(&t, 1), json!({"instId":"BTC-USDT","ordId":"5"}));
        assert_eq!(b.cancelling_orders().len(), 1);
        assert!(b.open_orders().is_empty());
        assert!(b.cancel(id).await.is_err(), "never cancelled twice");
        t.reply(
            200,
            r#"{"code":"51603","msg":"Order does not exist.","data":[]}"#,
        );
        t.ok("[]");
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert!(b.cancelling_orders().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// An order older than two days reads its fills from fills-history.
    #[tokio::test]
    async fn an_old_order_reads_fills_history() {
        let (mut b, t, _db) = broker().await;
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        let mut o = order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        );
        o = Order::new(OrderSpec {
            id: o.id.clone(),
            instrument: o.instrument.clone(),
            side: o.side,
            size: o.size,
            kind: o.kind,
            created_at: Timestamp::from_millis(1_607_418_537_715 - 3 * 86_400_000),
        })
        .unwrap();
        b.submit(o).await.unwrap();
        t.ok(&order_row("5", "live", "0"));
        t.ok("[]");
        b.settle(&any_event()).await.unwrap();
        assert!(t.paths()[2].starts_with("/api/v5/trade/fills-history?instType=SPOT"));
    }
}
