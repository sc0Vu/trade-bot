use super::fees::FeeValuer;
use super::signed::{Method, SignedClient};
use super::user_stream::{Changes, FULL_POLL_EVERY, UserStream};
use crate::account_cap::AccountCap;
use crate::{Books, Broker, ExchangeError};
use async_trait::async_trait;
use bot_core::{
    Asset, Fee, Fill, FillSpec, Instrument, InstrumentId, Liquidity, MarketEvent, Notional, Order,
    OrderId, OrderKind, Position, Price, Qty, Side, Size, TimeInForce, Timestamp,
};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

/// Decimal places Binance accepts for a USDT `quoteOrderQty`.
const QUOTE_DP: u32 = 8;
/// Binance's limit on `newClientOrderId` (`^[a-zA-Z0-9-_]{1,36}$`).
const CLIENT_ID_MAX: usize = 36;
/// Start of every client order id this bot sends, so its orders can be
/// told apart from ones placed by hand or by other software.
pub const CLIENT_ID_PREFIX: &str = "tb";

/// A per-run tag for client order ids: [`CLIENT_ID_PREFIX`] plus the run's
/// start time in base 36 (8 digits until 2059). Engine order ids restart at
/// `o-1` every run; the tag keeps `newClientOrderId` unique across runs.
pub fn run_tag(start_millis: i64) -> String {
    let mut n = start_millis.unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.reverse();
    format!(
        "{CLIENT_ID_PREFIX}{}",
        digits.into_iter().collect::<String>()
    )
}

struct LiveOrder {
    order: Order,
    /// `newClientOrderId` as sent; the journal's key.
    client_id: String,
    /// Binance's own id, from the submit reply. Status and cancel go by
    /// this, never by client id: a client id is unique only among open
    /// orders, so an old closed order can share it.
    venue_id: i64,
    /// Cancel sent; still polled until Binance reports it closed, so a fill
    /// that raced the cancel isn't lost.
    cancelling: bool,
    seen_trades: HashSet<i64>,
    /// Base units across `seen_trades`.
    seen_qty: Qty,
}

/// Binance spot broker over signed REST.
///
/// `submit` places the order with `newClientOrderId` = run tag + our
/// `OrderId` ([`run_tag`]) and keeps Binance's `orderId` from the reply;
/// `settle` polls open orders' trades (`myTrades?orderId=`) and status,
/// turning new trades into fills (partial fills included) and dropping
/// orders Binance reports closed. Polling at settle keeps the `Broker`
/// contract identical to the paper broker's: fills surface at the next
/// event, never mid-strategy.
///
/// Which orders `settle` polls: all of them, unless a [`UserStream`] is
/// attached ([`with_user_stream`](Self::with_user_stream)) and vouches
/// for the time since the last settle. Then only the orders it saw change,
/// plus ones submitted or cancelled since, plus ones whose trades lagged
/// their status at the last poll; and all of them again every
/// [`FULL_POLL_EVERY`]. The stream decides only *when* an order is read,
/// never what its fills are.
///
/// Every order and fill goes through [`Books`]: an order is journaled
/// `pending` before the request is sent and `open` on the ack, each trade
/// is recorded by its Binance trade id (idempotently), and the order is
/// journaled `closed` only after its last trade is recorded. Positions are
/// the books' holdings, so they survive a restart; balances the account
/// holds outside this bot's fills are ignored. Pre-submit checks match
/// `PaperBroker` (unknown instrument, reused id, sell beyond holding minus
/// pending sells), so a strategy sees the same refusals in paper and live
/// (invariant 3). A fee charged in a third asset (BNB) is valued in the
/// quote asset at the trade's minute (see the `fees` module), unless the
/// whitelist trades that coin (BNBUSDT): then it is an error, as the
/// books' BNB would overstate the account
/// (`reconcile::check_fee_asset`).
pub struct BinanceBroker {
    client: SignedClient,
    instruments: HashMap<InstrumentId, Instrument>,
    positions: HashMap<InstrumentId, Position>,
    open: Vec<LiveOrder>,
    run_tag: String,
    books: Arc<dyn Books>,
    fees: FeeValuer,
    /// Fills the startup reconcile recovered, until the engine takes them.
    recovered: Vec<Fill>,
    stream: Option<UserStream>,
    /// Binance ids to poll at the next settle whatever the stream says.
    repoll: HashSet<i64>,
    last_full_poll: Option<std::time::Instant>,
    full_poll_every: std::time::Duration,
    /// Keeps a share of the quote cash in Simple Earn (`[earn]`).
    earn: Option<super::earn::EarnSweep>,
    /// Compare holdings with the account while idle, at most this often
    /// (`with_account_check`), and when it was last done.
    account_check: Option<(std::time::Duration, Option<std::time::Instant>)>,
    /// `[limits] account_max`, checked before opening orders
    /// ([`crate::account_cap`]).
    cap: Option<AccountCap>,
    /// Base and quote asset of pairs outside the whitelist that the
    /// account had open orders on (`exchangeInfo`, read once per pair).
    pair_assets: HashMap<String, (String, String)>,
}

/// How often a run compares its holdings with the account
/// ([`BinanceBroker::with_account_check`]): `/api/v3/account` is weight
/// 20, so once a minute is 20 of the 4800 a minute budgeted.
pub const ACCOUNT_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What one poll found.
enum Polled {
    /// Closed, every trade recorded: drop it.
    Done,
    /// Working, every executed unit seen as a trade: nothing to do until
    /// it changes.
    Quiet,
    /// Status ahead of trades (or unreadable), or closed with trades
    /// still to come: poll again next settle, change or not.
    Lagging,
}

impl BinanceBroker {
    /// Starts from the holdings `books` has for `instruments`. `run_tag`
    /// prefixes every client order id sent this run; see [`run_tag`].
    pub async fn open(
        client: SignedClient,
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
            run_tag,
            instruments: instruments.into_iter().map(|i| (i.id.clone(), i)).collect(),
            positions,
            open: Vec::new(),
            books,
            fees: FeeValuer::default(),
            recovered: Vec::new(),
            stream: None,
            repoll: HashSet::new(),
            last_full_poll: None,
            full_poll_every: FULL_POLL_EVERY,
            earn: None,
            account_check: None,
            cap: None,
            pair_assets: HashMap::new(),
        })
    }

    /// At a candle with nothing of ours working and no fill this settle,
    /// at most every `every`, reads the account and stops the run (error)
    /// when the books hold more of a coin than the account (free +
    /// locked) does: coins sold or withdrawn outside the bot, which the
    /// next sell would otherwise discover as a `-2010`. Less is fine (coins
    /// the bot didn't buy). Startup applies the same rule.
    pub fn with_account_check(mut self, every: std::time::Duration) -> Self {
        self.account_check = Some((every, None));
        self
    }

    /// Refuses an order that would take the account's holdings past `cap`
    /// (`[limits] account_max`): before each buy, the account's coins
    /// (`/api/v3/account`) + what every other open order on the account
    /// could bring in (`/api/v3/openOrders`, every pair: weight 80; both
    /// read again when the last read is older than the cap's max age),
    /// valued at last close, + our working buys + this one. See
    /// [`crate::account_cap`].
    pub fn with_account_cap(mut self, cap: AccountCap) -> Self {
        self.cap = Some(cap);
        self
    }

    /// Polls only the orders `stream` reports changed, between full polls
    /// every [`FULL_POLL_EVERY`] (see the type's docs).
    pub fn with_user_stream(mut self, stream: UserStream) -> Self {
        self.stream = Some(stream);
        self
    }

    /// Sweeps a share of the quote cash into Simple Earn from `settle`
    /// (see [`super::earn`]).
    pub fn with_earn(mut self, sweep: super::earn::EarnSweep) -> Self {
        self.earn = Some(sweep);
        self
    }

    /// Fills a startup reconcile recovered (made while the bot was down),
    /// to be handed to the strategy once through `take_recovered_fills`.
    pub fn with_recovered(mut self, fills: Vec<Fill>) -> Self {
        self.recovered = fills;
        self
    }

    /// Base units our working sells on `id` may still sell: each one's
    /// size less what has already filled. The filled part has left the
    /// holding (books fold every recorded trade), so counting it again
    /// would refuse a sell the account can cover.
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

    /// `[limits] account_max` on one order (see [`Self::with_account_cap`]):
    /// only an order that could open or grow a position is checked.
    async fn check_cap(&mut self, order: &Order) -> Result<(), ExchangeError> {
        let Some(inst) = self.instruments.get(&order.instrument).cloned() else {
            return Err(ExchangeError::UnknownInstrument(order.instrument.clone()));
        };
        let inst = &inst;
        let held = self.position(&order.instrument).qty();
        if self.cap.is_none() || !crate::exposure::opens(inst, held, order) {
            return Ok(());
        }
        let due = self.cap.as_ref().filter(|c| c.due());
        if let Some(started) = due.map(AccountCap::begin_read) {
            let read = self.account_read().await;
            let own: HashSet<String> = self
                .open
                .iter()
                .flat_map(|o| [o.venue_id.to_string(), o.client_id.clone()])
                .collect();
            if let Some(cap) = self.cap.as_mut() {
                cap.record(started, read, &self.instruments, &own)?;
            }
        }
        // Not `self.position`: the closure would borrow all of `self`,
        // and the cap is borrowed mutably below.
        let positions = &self.positions;
        let working: Vec<_> = self
            .open
            .iter()
            .filter_map(|o| {
                let i = self.instruments.get(&o.order.instrument)?;
                let held = positions
                    .get(&o.order.instrument)
                    .map_or(Qty::ZERO, |p| p.qty());
                Some((i, held, &o.order))
            })
            .collect();
        let client_id = self.client_order_id(&order.id);
        match self.cap.as_mut() {
            Some(cap) => {
                cap.check(inst, held, order, Some(&client_id), working)
                    .await
            }
            None => Ok(()),
        }
    }

    /// The account read `[limits] account_max` checks against: balances
    /// and every open order on the account (module docs of
    /// [`crate::account_cap`]).
    async fn account_read(&mut self) -> Result<crate::account_cap::AccountRead, ExchangeError> {
        let Some(cap) = self.cap.as_ref() else {
            return Ok(Default::default());
        };
        let balances = super::reconcile::account_balances(&self.client).await?;
        let held = cap.spot_holdings(
            balances.iter().map(|(a, q)| (a.as_str(), *q)),
            &self.instruments,
        );
        let listed = self
            .client
            .signed(Method::Get, "/api/v3/openOrders", &[])
            .await?;
        let raw = parse_open_orders(&listed)?;
        for o in &raw {
            let known = self
                .instruments
                .values()
                .any(|i| i.id.symbol().as_str() == o.symbol)
                || self.pair_assets.contains_key(&o.symbol);
            if !known {
                let info = self
                    .client
                    .public(
                        Method::Get,
                        "/api/v3/exchangeInfo",
                        &[("symbol", o.symbol.clone())],
                    )
                    .await?;
                let pair = &info["symbols"][0];
                let (Some(base), Some(quote)) =
                    (pair["baseAsset"].as_str(), pair["quoteAsset"].as_str())
                else {
                    return Err(ExchangeError::Decode(format!(
                        "exchangeInfo {}: no base/quote asset",
                        o.symbol
                    )));
                };
                self.pair_assets
                    .insert(o.symbol.clone(), (base.to_owned(), quote.to_owned()));
            }
        }
        let Some(cap) = self.cap.as_ref() else {
            return Ok(Default::default());
        };
        let orders = raw
            .into_iter()
            .map(|o| {
                let (base, quote) = match self
                    .instruments
                    .values()
                    .find(|i| i.id.symbol().as_str() == o.symbol)
                {
                    Some(i) => (i.base.as_str().to_owned(), i.quote.as_str().to_owned()),
                    None => self.pair_assets[&o.symbol].clone(),
                };
                let adds = cap.spot_order(
                    crate::account_cap::SpotOrder {
                        base: &base,
                        quote: &quote,
                        side: o.side,
                        qty: o.qty,
                        price: o.price,
                        budget: o.budget,
                    },
                    &self.instruments,
                );
                crate::account_cap::VenueOrder {
                    venue_id: o.venue_id,
                    client_id: Some(o.client_id),
                    adds,
                }
            })
            .collect();
        Ok(crate::account_cap::AccountRead { held, orders })
    }

    async fn poll(&mut self, idx: usize) -> Result<(Vec<Fill>, Polled), ExchangeError> {
        let (symbol, exchange_id) = {
            let o = &self.open[idx];
            (o.order.instrument.symbol().to_string(), o.venue_id)
        };
        let status = self
            .client
            .signed(
                Method::Get,
                "/api/v3/order",
                &[
                    ("symbol", symbol.clone()),
                    ("orderId", exchange_id.to_string()),
                ],
            )
            .await?;
        let trades = order_trades(&self.client, "/api/v3/myTrades", &symbol, exchange_id).await?;
        let mut fills = Vec::new();
        for t in &trades {
            let id = trade_id(t)?;
            if self.open[idx].seen_trades.contains(&id) {
                continue;
            }
            let order = &self.open[idx].order;
            let inst = self
                .instruments
                .get(&order.instrument)
                .ok_or_else(|| ExchangeError::UnknownInstrument(order.instrument.clone()))?;
            let fill = trade_to_fill(inst, &order.id, order.side, t)?;
            super::reconcile::check_fee_asset(self.instruments.values(), &fill)?;
            let fill = self.fees.complete(&self.client, inst, fill).await?;
            // Storage folds the fill into the stored holding; that holding
            // is the position. `None`: already recorded (by a reconcile),
            // so it was reported then and must not be reported twice.
            let recorded = self
                .books
                .record_venue_fill(&fill, inst, &id.to_string(), &self.open[idx].client_id)
                .await?;
            self.open[idx].seen_trades.insert(id);
            self.open[idx].seen_qty += fill.qty;
            if let Some((_, position)) = recorded {
                self.positions.insert(fill.instrument.clone(), position);
                fills.push(fill);
            }
        }
        // Closed only when Binance says nothing more will fill AND every
        // executed unit has shown up as a trade: the two endpoints can lag
        // each other, and dropping the order early would lose a fill.
        let seen = self.open[idx].seen_qty.get();
        let state = if is_terminal(&status) {
            if seen == executed_qty(&status)? {
                self.books.mark_closed(&self.open[idx].client_id).await?;
                Polled::Done
            } else {
                Polled::Lagging
            }
        } else if executed_qty(&status).is_ok_and(|e| e == seen) {
            Polled::Quiet
        } else {
            Polled::Lagging
        };
        Ok((fills, state))
    }

    /// Binance ids to poll this settle; `None` = every order.
    fn take_poll_set(&mut self) -> Option<HashSet<i64>> {
        let changes = self
            .stream
            .as_mut()
            .map_or(Changes::Unknown, UserStream::take);
        let repoll = std::mem::take(&mut self.repoll);
        let full_due = self
            .last_full_poll
            .is_none_or(|t| t.elapsed() >= self.full_poll_every);
        match changes {
            Changes::Orders(ids) if !full_due => Some(ids.into_iter().chain(repoll).collect()),
            _ => {
                self.last_full_poll = Some(std::time::Instant::now());
                None
            }
        }
    }
}

/// True once Binance says nothing more will fill.
pub(super) fn is_terminal(status: &Value) -> bool {
    matches!(
        status["status"].as_str(),
        Some("FILLED" | "CANCELED" | "EXPIRED" | "REJECTED" | "EXPIRED_IN_MATCH")
    )
}

/// One spot order of an `/api/v3/openOrders` reply, as `[limits]
/// account_max` values it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenSpotOrder {
    pub symbol: String,
    pub venue_id: String,
    pub client_id: String,
    pub side: Side,
    /// Base units still to fill (`origQty` − `executedQty`); 0 for an
    /// order sized in the quote.
    pub qty: Decimal,
    /// Its limit price, else its stop price; `None` when neither is set.
    pub price: Option<Decimal>,
    /// Quote still to spend (`origQuoteOrderQty` − `cummulativeQuoteQty`)
    /// for an order sized in the quote.
    pub budget: Option<Decimal>,
}

/// The orders of an `/api/v3/openOrders` reply (numbers read from text).
pub(crate) fn parse_open_orders(v: &Value) -> Result<Vec<OpenSpotOrder>, ExchangeError> {
    let rows = v
        .as_array()
        .ok_or_else(|| ExchangeError::Decode("openOrders".into()))?;
    let num = |r: &Value, k: &str| -> Result<Decimal, ExchangeError> {
        match &r[k] {
            Value::Null => Ok(Decimal::ZERO),
            x => x
                .as_str()
                .and_then(|s| Decimal::from_str(s).ok())
                .ok_or_else(|| ExchangeError::Decode(format!("openOrders {k}"))),
        }
    };
    rows.iter()
        .map(|r| {
            let text = |k: &str| {
                r[k].as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| ExchangeError::Decode(format!("openOrders {k}")))
            };
            let side = match r["side"].as_str() {
                Some("BUY") => Side::Buy,
                Some("SELL") => Side::Sell,
                _ => return Err(ExchangeError::Decode("openOrders side".into())),
            };
            let venue_id = r["orderId"]
                .as_i64()
                .ok_or_else(|| ExchangeError::Decode("openOrders orderId".into()))?;
            let quote_size = num(r, "origQuoteOrderQty")?;
            let (qty, budget) = if quote_size.is_sign_positive() && !quote_size.is_zero() {
                (
                    Decimal::ZERO,
                    Some((quote_size - num(r, "cummulativeQuoteQty")?).max(Decimal::ZERO)),
                )
            } else {
                (
                    (num(r, "origQty")? - num(r, "executedQty")?).max(Decimal::ZERO),
                    None,
                )
            };
            let positive = |d: Decimal| (d > Decimal::ZERO).then_some(d);
            let price = positive(num(r, "price")?).or(positive(num(r, "stopPrice")?));
            Ok(OpenSpotOrder {
                symbol: text("symbol")?,
                venue_id: venue_id.to_string(),
                client_id: text("clientOrderId")?,
                side,
                qty,
                price,
                budget,
            })
        })
        .collect()
}

/// Base units executed so far, from an order status reply.
pub(super) fn executed_qty(status: &Value) -> Result<Decimal, ExchangeError> {
    status["executedQty"]
        .as_str()
        .and_then(|s| Decimal::from_str(s).ok())
        .ok_or_else(|| ExchangeError::Decode("order executedQty".into()))
}

/// Binance's id of a `myTrades` entry; unique per symbol.
/// Most trades one `myTrades` / `userTrades` call returns (`limit` max).
const TRADES_PAGE: usize = 1000;
/// Pages read for one order before giving up (50,000 trades).
const MAX_TRADE_PAGES: usize = 50;

/// Every trade of order `order_id` on `symbol` from the trades endpoint
/// `path` (`/api/v3/myTrades`, `/fapi/v1/userTrades`). One call answers
/// at most [`TRADES_PAGE`] trades; a full answer may hide more. Spot then
/// reads the order again from its oldest trade (`orderId` + `fromId`,
/// ascending) page by page until a short page. Futures ignore `fromId`
/// next to `orderId` (demo, 2026-12-14: asked from past an order's last
/// trade, both its trades came back; spot answered none), so there the
/// order's times are read (`/fapi/v1/order`) and the account's trades on
/// the symbol walked from its creation (`startTime`, then `fromId` alone),
/// keeping this order's, until past its last update or a short page.
pub(super) async fn order_trades(
    client: &SignedClient,
    path: &str,
    symbol: &str,
    order_id: i64,
) -> Result<Vec<Value>, ExchangeError> {
    let page = |from: Option<i64>| {
        let mut q = vec![
            ("symbol", symbol.to_owned()),
            ("orderId", order_id.to_string()),
            ("limit", TRADES_PAGE.to_string()),
        ];
        if let Some(f) = from {
            q.push(("fromId", f.to_string()));
        }
        async move {
            match client.signed(Method::Get, path, &q).await? {
                Value::Array(a) => Ok(a),
                _ => Err(ExchangeError::Decode(format!("{path}: not a list"))),
            }
        }
    };
    let first = page(None).await?;
    if first.len() < TRADES_PAGE {
        return Ok(first);
    }
    if path.starts_with("/fapi/") {
        return futures_order_trades(client, symbol, order_id).await;
    }
    let mut all = Vec::new();
    let mut from = 0;
    for _ in 0..MAX_TRADE_PAGES {
        let got = page(Some(from)).await?;
        let full = got.len() >= TRADES_PAGE;
        for t in got {
            from = from.max(trade_id(&t)? + 1);
            all.push(t);
        }
        if !full {
            return Ok(all);
        }
    }
    Err(ExchangeError::Decode(format!(
        "{path}: order {order_id} has more than {} trades",
        TRADES_PAGE * MAX_TRADE_PAGES
    )))
}

/// [`order_trades`] on futures past one answer: the symbol's trades from
/// the order's creation, by id, this order's kept.
async fn futures_order_trades(
    client: &SignedClient,
    symbol: &str,
    order_id: i64,
) -> Result<Vec<Value>, ExchangeError> {
    let order = client
        .signed(
            Method::Get,
            "/fapi/v1/order",
            &[
                ("symbol", symbol.to_owned()),
                ("orderId", order_id.to_string()),
            ],
        )
        .await?;
    let time = |k: &str| {
        order[k]
            .as_i64()
            .ok_or_else(|| ExchangeError::Decode(format!("futures order {k}")))
    };
    let (created, updated) = (time("time")?, time("updateTime")?);
    let mut q = vec![("startTime", created.to_string())];
    let mut mine = Vec::new();
    for _ in 0..MAX_TRADE_PAGES {
        let mut params = vec![
            ("symbol", symbol.to_owned()),
            ("limit", TRADES_PAGE.to_string()),
        ];
        params.extend(q.iter().cloned());
        let got = match client
            .signed(Method::Get, "/fapi/v1/userTrades", &params)
            .await?
        {
            Value::Array(a) => a,
            _ => return Err(ExchangeError::Decode("userTrades: not a list".into())),
        };
        let full = got.len() >= TRADES_PAGE;
        let mut last = None;
        let mut past = false;
        for t in got {
            last = Some(trade_id(&t)?);
            past |= t["time"].as_i64().is_some_and(|ms| ms > updated);
            if t["orderId"].as_i64() == Some(order_id) {
                mine.push(t);
            }
        }
        match last {
            Some(id) if full && !past => q = vec![("fromId", (id + 1).to_string())],
            _ => return Ok(mine),
        }
    }
    Err(ExchangeError::Decode(format!(
        "/fapi/v1/userTrades: order {order_id}'s trades not found within {} trades",
        TRADES_PAGE * MAX_TRADE_PAGES
    )))
}

pub(super) fn trade_id(t: &Value) -> Result<i64, ExchangeError> {
    t["id"]
        .as_i64()
        .ok_or_else(|| ExchangeError::Decode("trade id".into()))
}

/// One `myTrades` entry as a fill of order `order_id` on `inst`.
pub(super) fn trade_to_fill(
    inst: &Instrument,
    order_id: &OrderId,
    order_side: Side,
    t: &Value,
) -> Result<Fill, ExchangeError> {
    let dec = |name: &str| -> Result<Decimal, ExchangeError> {
        t[name]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            .ok_or_else(|| ExchangeError::Decode(format!("trade {name}")))
    };
    let commission = dec("commission")?;
    let asset = t["commissionAsset"].as_str().unwrap_or_default();
    let fee = if asset == inst.base.as_str() {
        Fee::Base(Qty::new(commission))
    } else if asset == inst.quote.as_str() {
        Fee::Quote(Notional::new(commission))
    } else {
        // Valued later by `FeeValuer`, which needs the network.
        Fee::Other {
            asset: Asset::new(asset)
                .map_err(|e| ExchangeError::Decode(format!("commissionAsset: {e}")))?,
            amount: Qty::new(commission),
            value: None,
        }
    };
    let side = if t["isBuyer"].as_bool() == Some(true) {
        Side::Buy
    } else {
        Side::Sell
    };
    if side != order_side {
        return Err(ExchangeError::Decode(
            "trade side differs from order side".into(),
        ));
    }
    Fill::new(FillSpec {
        order_id: order_id.clone(),
        instrument: inst.id.clone(),
        side,
        qty: Qty::new(dec("qty")?),
        price: Price::new(dec("price")?),
        fee,
        liquidity: if t["isMaker"].as_bool() == Some(true) {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        },
        ts: Timestamp::from_millis(
            t["time"]
                .as_i64()
                .ok_or_else(|| ExchangeError::Decode("trade time".into()))?,
        ),
    })
    .map_err(|e| ExchangeError::Decode(e.to_string()))
}

/// Plain decimal text Binance accepts: no exponent, no trailing zeros.
fn text(d: Decimal) -> String {
    d.normalize().to_string()
}

fn tif(t: TimeInForce) -> String {
    match t {
        TimeInForce::Gtc => "GTC",
        TimeInForce::Ioc => "IOC",
        TimeInForce::Fok => "FOK",
    }
    .to_owned()
}

/// Order parameters for `POST /api/v3/order`.
fn order_params(o: &Order, client_id: String) -> Vec<(&'static str, String)> {
    let mut p = vec![
        ("symbol", o.instrument.symbol().to_string()),
        (
            "side",
            match o.side {
                Side::Buy => "BUY",
                Side::Sell => "SELL",
            }
            .to_owned(),
        ),
    ];
    let (kind, extra): (&str, Vec<(&'static str, String)>) = match o.kind {
        OrderKind::Market => ("MARKET", vec![]),
        OrderKind::Limit { price, tif: t } => (
            "LIMIT",
            vec![("timeInForce", tif(t)), ("price", text(price.get()))],
        ),
        OrderKind::StopMarket { stop } => ("STOP_LOSS", vec![("stopPrice", text(stop.get()))]),
        OrderKind::StopLimit {
            stop,
            limit,
            tif: t,
        } => (
            "STOP_LOSS_LIMIT",
            vec![
                ("timeInForce", tif(t)),
                ("price", text(limit.get())),
                ("stopPrice", text(stop.get())),
            ],
        ),
    };
    p.push(("type", kind.to_owned()));
    match o.size {
        Size::Base(q) => p.push(("quantity", text(q.get()))),
        // Round toward zero to the quote asset's precision: never above budget.
        Size::Quote(n) => p.push((
            "quoteOrderQty",
            text(
                n.get()
                    .round_dp_with_strategy(QUOTE_DP, RoundingStrategy::ToZero),
            ),
        )),
    }
    p.extend(extra);
    p.push(("newClientOrderId", client_id));
    p.push(("newOrderRespType", "ACK".to_owned()));
    p
}

#[async_trait]
impl Broker for BinanceBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        if !self.instruments.contains_key(&order.instrument) {
            return Err(ExchangeError::UnknownInstrument(order.instrument.clone()));
        }
        if self.open.iter().any(|o| o.order.id == order.id) {
            return Err(ExchangeError::DuplicateOrder(order.id.clone()));
        }
        crate::check_reduce_only(self.position(&order.instrument).qty().get(), &order)?;
        crate::check_open_count(
            self.instruments
                .get(&order.instrument)
                .ok_or_else(|| ExchangeError::UnknownInstrument(order.instrument.clone()))?,
            self.open.iter().filter(|o| !o.cancelling).map(|o| &o.order),
            &order,
        )?;
        if let (Side::Sell, Size::Base(q)) = (order.side, order.size) {
            let held = self.position(&order.instrument).qty();
            if self.pending_sell_qty(&order.instrument) + q > held {
                return Err(ExchangeError::Rejected("sell exceeds holding"));
            }
        }
        self.check_cap(&order).await?;
        let client_id = self.client_order_id(&order.id);
        if client_id.len() > CLIENT_ID_MAX {
            return Err(ExchangeError::Rejected(
                "client order id longer than 36 chars",
            ));
        }
        // Journal first: if the request reaches Binance and the reply is
        // lost, the pending row is how a restart finds the order.
        self.books
            .insert_pending(&client_id, &order.instrument, order.side, order.created_at)
            .await?;
        let ack = match self
            .client
            .signed(
                Method::Post,
                "/api/v3/order",
                &order_params(&order, client_id.clone()),
            )
            .await
        {
            Ok(ack) => ack,
            Err(e) => {
                // A refusal means no order exists. Anything else (timeout,
                // garbled reply) leaves it pending for a reconcile.
                if e.is_order_rejection() {
                    self.books.mark_closed(&client_id).await?;
                }
                return Err(e);
            }
        };
        let venue_id = ack["orderId"]
            .as_i64()
            .ok_or_else(|| ExchangeError::Decode("order ack orderId".into()))?;
        self.books.mark_open(&client_id, venue_id).await?;
        // A marketable order fills at once; read it at the next settle
        // even if its stream event comes late.
        self.repoll.insert(venue_id);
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
        self.client
            .signed(
                Method::Delete,
                "/api/v3/order",
                &[
                    ("symbol", o.order.instrument.symbol().to_string()),
                    ("orderId", o.venue_id.to_string()),
                ],
            )
            .await?;
        o.cancelling = true;
        self.repoll.insert(o.venue_id);
        Ok(())
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        if let Some(cap) = self.cap.as_mut() {
            cap.observe(event);
        }
        let wanted = self.take_poll_set();
        let mut fills = Vec::new();
        let mut idx = 0;
        while idx < self.open.len() {
            let venue_id = self.open[idx].venue_id;
            if wanted.as_ref().is_some_and(|w| !w.contains(&venue_id)) {
                idx += 1;
                continue;
            }
            let (new, state) = self.poll(idx).await?;
            fills.extend(new);
            match state {
                Polled::Done => {
                    self.open.remove(idx);
                }
                Polled::Quiet => idx += 1,
                Polled::Lagging => {
                    self.repoll.insert(venue_id);
                    idx += 1;
                }
            }
        }
        fills.sort_by_key(|f| f.ts);
        if let Some(cap) = self.cap.as_mut() {
            cap.sync(self.open.iter().map(|o| &o.order.id)).await;
        }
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
        // The Earn sweep moves quote cash: never while a buy of ours could
        // be spending it. A failure is a warning: the cash is safe either
        // way, and the next sweep reads everything afresh.
        let buying = self.open.iter().any(|o| o.order.side == Side::Buy);
        if let Some(earn) = self.earn.as_mut().filter(|e| e.due() && !buying)
            && let Err(e) = earn.sweep(&self.client).await
        {
            tracing::warn!(error = %e, "simple earn sweep failed; retrying at the next");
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

    /// `<run tag>-<id>`, as sent in `newClientOrderId`. Reconcile hands
    /// recovered fills over with the client id already in `order_id`, so
    /// an id carrying [`CLIENT_ID_PREFIX`] is returned as it is.
    fn client_order_id(&self, id: &OrderId) -> String {
        if id.as_str().starts_with(CLIENT_ID_PREFIX) {
            id.to_string()
        } else {
            format!("{}-{}", self.run_tag, id)
        }
    }

    fn take_recovered_fills(&mut self) -> Vec<Fill> {
        std::mem::take(&mut self.recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::fees::tests::{BNBUSDT_INFO, bnb_kline};
    use crate::binance::signed::fake::{FakeTransport, FixedClock, param};
    use crate::binance::signed::{Credentials, sign};
    use crate::binance::user_stream::ManualStream;
    use crate::test_db::TempDb;
    use bot_core::{Asset, AssetClass, InstrumentSpec, OrderSpec};
    use rust_decimal_macros::dec;
    use storage::{HoldingRepository, Ledger, OrderJournal, OrderStatus};

    const SECRET: &str = "test-secret";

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

    async fn broker_with(t: &FakeTransport, db: &TempDb) -> BinanceBroker {
        let client = SignedClient::new(
            "https://testnet.binance.vision",
            Box::new(t.clone()),
            Credentials::new("test-key", SECRET),
            Box::new(FixedClock(1_700_000_000_000)),
        );
        BinanceBroker::open(client, vec![btcusdt()], "tbrun".into(), db.store.clone())
            .await
            .unwrap()
    }

    async fn broker() -> (BinanceBroker, FakeTransport, TempDb) {
        let t = FakeTransport::default();
        let db = TempDb::new().await;
        (broker_with(&t, &db).await, t, db)
    }

    fn order(id: &str, side: Side, size: Size, kind: OrderKind) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(id).unwrap(),
            instrument: btcusdt().id.clone(),
            side,
            size,
            kind,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap()
    }

    fn any_event() -> MarketEvent {
        MarketEvent::SessionOpen {
            venue: bot_core::VenueId::new("binance").unwrap(),
            ts: Timestamp::from_millis(0),
        }
    }

    fn trade(
        id: i64,
        price: &str,
        qty: &str,
        commission: &str,
        asset: &str,
        buyer: bool,
    ) -> String {
        format!(
            r#"{{"symbol":"BTCUSDT","id":{id},"orderId":28,"orderListId":-1,"price":"{price}","qty":"{qty}",
            "quoteQty":"0","commission":"{commission}","commissionAsset":"{asset}","time":3600000,
            "isBuyer":{buyer},"isMaker":false,"isBestMatch":true}}"#
        )
    }

    /// An order with more trades than one call answers: the full first
    /// answer is read again from the oldest trade, page by page (fromId
    /// = last id + 1) until a short page; every trade comes back once.
    #[tokio::test]
    async fn an_order_with_over_a_page_of_trades_is_read_whole() {
        let t = FakeTransport::default();
        let client = SignedClient::new(
            "https://testnet.binance.vision",
            Box::new(t.clone()),
            Credentials::new("test-key", SECRET),
            Box::new(FixedClock(1_700_000_000_000)),
        );
        let page = |ids: std::ops::Range<i64>| {
            format!(
                "[{}]",
                ids.map(|i| trade(i, "100", "0.001", "0", "USDT", false))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        };
        // Most recent 1000 first (ids 1500..2500), then from the oldest.
        t.reply(200, &page(1500..2500));
        t.reply(200, &page(10..1010));
        t.reply(200, &page(1010..2010));
        t.reply(200, &page(2010..2500));
        let got = order_trades(&client, "/api/v3/myTrades", "BTCUSDT", 28)
            .await
            .unwrap();
        let ids: Vec<i64> = got.iter().map(|t| trade_id(t).unwrap()).collect();
        assert_eq!(ids, (10..2500).collect::<Vec<_>>());
        let sent = t.sent();
        let from: Vec<Option<&str>> = sent.iter().map(|r| param(&r.query, "fromId")).collect();
        assert_eq!(from, [None, Some("0"), Some("1010"), Some("2010")]);
        assert!(sent.iter().all(|r| param(&r.query, "orderId") == Some("28")
            && param(&r.query, "limit") == Some("1000")));
    }

    /// Futures past one answer: the order's times, then the symbol's
    /// trades from its creation (startTime, then fromId alone: futures
    /// ignore fromId next to orderId), other orders' trades dropped,
    /// stopping at a trade after the order's last update.
    #[tokio::test]
    async fn a_futures_order_over_a_page_is_walked_by_symbol() {
        let t = FakeTransport::default();
        let client = SignedClient::new(
            "https://testnet.binancefuture.com",
            Box::new(t.clone()),
            Credentials::new("test-key", SECRET),
            Box::new(FixedClock(1_700_000_000_000)),
        );
        let row = |id: i64, order: i64, time: i64| {
            format!(r#"{{"id":{id},"orderId":{order},"time":{time}}}"#)
        };
        let page = |rows: Vec<String>| format!("[{}]", rows.join(","));
        // The orderId answer: full (its content is not used further).
        t.reply(200, &page((0..1000).map(|i| row(i, 28, 5_000)).collect()));
        t.reply(200, r#"{"orderId":28,"time":1000,"updateTime":9000}"#);
        // From creation: 1000 rows, every other one ours.
        t.reply(
            200,
            &page(
                (0..1000)
                    .map(|i| row(10 + i, if i % 2 == 0 { 28 } else { 7 }, 2_000))
                    .collect(),
            ),
        );
        // Next: 1000 more; the last one is after the order's update.
        let mut next: Vec<String> = (0..999).map(|i| row(1010 + i, 28, 3_000)).collect();
        next.push(row(2009, 7, 9_001));
        t.reply(200, &page(next));
        let got = order_trades(&client, "/fapi/v1/userTrades", "BTCUSDT", 28)
            .await
            .unwrap();
        assert_eq!(got.len(), 500 + 999);
        assert!(got.iter().all(|x| x["orderId"] == 28));
        let sent = t.sent();
        assert_eq!(sent[1].path, "/fapi/v1/order");
        assert_eq!(param(&sent[2].query, "startTime"), Some("1000"));
        assert_eq!(param(&sent[2].query, "orderId"), None);
        assert_eq!(param(&sent[3].query, "fromId"), Some("1010"));
        assert_eq!(param(&sent[3].query, "orderId"), None);
        assert_eq!(sent.len(), 4);
    }

    /// The owner-confirmed paper scenario, replayed as a Binance round
    /// trip: market buy with a 1000 USDT budget fills 9.90099 BTC @ 101,
    /// fee 0.00990099 BTC -> hold 9.89108901 BTC at cost 999.99999.
    #[tokio::test]
    async fn market_quote_buy_round_trip() {
        let (mut b, t, _db) = broker().await;
        t.reply(200, r#"{"symbol":"BTCUSDT","orderId":28,"orderListId":-1,"clientOrderId":"o-1","transactTime":1700000000000}"#);
        let buy = order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(1000))),
            OrderKind::Market,
        );
        assert_eq!(b.submit(buy).await.unwrap().as_str(), "o-1");

        let req = &t.sent()[0];
        assert_eq!(
            (req.method, req.path.as_str()),
            (Method::Post, "/api/v3/order")
        );
        assert_eq!(req.api_key.as_deref(), Some("test-key"));
        let (unsigned, sig) = req.query.rsplit_once("&signature=").unwrap();
        assert_eq!(
            unsigned,
            "symbol=BTCUSDT&side=BUY&type=MARKET&quoteOrderQty=1000&newClientOrderId=tbrun-o-1\
             &newOrderRespType=ACK&recvWindow=5000&timestamp=1700000000000"
        );
        assert_eq!(sig, sign(SECRET, unsigned));
        assert_eq!(b.open_orders().len(), 1);

        t.reply(
            200,
            r#"{"symbol":"BTCUSDT","orderId":28,"clientOrderId":"o-1","status":"FILLED","executedQty":"9.90099000"}"#,
        );
        t.reply(
            200,
            &format!(
                "[{}]",
                trade(5, "101.00", "9.90099", "0.00990099", "BTC", true)
            ),
        );
        let fills = b.settle(&any_event()).await.unwrap();

        let sent = t.sent();
        // Looked up by Binance's id from the ack, not by client id.
        assert_eq!(param(&sent[1].query, "orderId"), Some("28"));
        assert_eq!(param(&sent[1].query, "origClientOrderId"), None);
        assert_eq!(
            (sent[2].path.as_str(), param(&sent[2].query, "orderId")),
            ("/api/v3/myTrades", Some("28"))
        );
        assert_eq!(fills.len(), 1);
        let f = &fills[0];
        assert_eq!(
            (f.price, f.qty),
            (Price::new(dec!(101)), Qty::new(dec!(9.90099)))
        );
        assert_eq!(f.fee, Fee::Base(Qty::new(dec!(0.00990099))));
        assert_eq!(f.liquidity, Liquidity::Taker);
        let pos = b.position(&btcusdt().id);
        assert_eq!(pos.qty(), Qty::new(dec!(9.89108901)));
        assert_eq!(pos.cost_basis(), Notional::new(dec!(999.99999)));
        assert!(b.open_orders().is_empty());

        // Order closed: nothing polled, nothing re-reported.
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert_eq!(t.sent().len(), 3);
    }

    #[tokio::test]
    async fn partial_fills_are_reported_once_each() {
        let (mut b, t, _db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        let limit = Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(dec!(100)),
                tif: TimeInForce::Gtc,
            },
            ..order(
                "o-1",
                Side::Buy,
                Size::Base(Qty::new(dec!(2))),
                OrderKind::Market,
            )
            .into()
        })
        .unwrap();
        b.submit(limit).await.unwrap();
        assert!(
            t.sent()[0]
                .query
                .contains("type=LIMIT&quantity=2&timeInForce=GTC&price=100")
        );

        t.reply(
            200,
            r#"{"orderId":28,"status":"PARTIALLY_FILLED","executedQty":"0.5"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(1, "100", "0.5", "0.05", "USDT", true)),
        );
        assert_eq!(b.settle(&any_event()).await.unwrap().len(), 1);
        assert_eq!(b.open_orders().len(), 1);

        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"2"}"#);
        t.reply(
            200,
            &format!(
                "[{},{}]",
                trade(1, "100", "0.5", "0.05", "USDT", true),
                trade(2, "100", "1.5", "0.15", "USDT", true)
            ),
        );
        let second = b.settle(&any_event()).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].qty, Qty::new(dec!(1.5)));
        // 2 BTC @ 100 + 0.2 USDT fees.
        assert_eq!(
            b.position(&btcusdt().id).cost_basis(),
            Notional::new(dec!(200.2))
        );
        assert!(b.open_orders().is_empty());
    }

    /// Hold 3 BTC, a resting sell of 2 fills 0.5: 2.5 held, 1.5 still to
    /// sell, so a further sell of 1 fits exactly (1.5 + 1 = 2.5) and one
    /// of 1.00001 does not. Counting the resting sell at its full 2 would
    /// refuse the sell of 1 (2 + 1 > 2.5).
    #[tokio::test]
    async fn a_partly_filled_sell_counts_only_its_unfilled_rest() {
        let (mut b, t, _db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(3))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"3"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(1, "100", "3", "0.3", "USDT", true)),
        );
        assert_eq!(b.settle(&any_event()).await.unwrap().len(), 1);
        assert_eq!(b.position(&btcusdt().id).qty(), Qty::new(dec!(3)));

        t.reply(200, r#"{"orderId":29}"#);
        let limit = Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(dec!(110)),
                tif: TimeInForce::Gtc,
            },
            ..order(
                "o-2",
                Side::Sell,
                Size::Base(Qty::new(dec!(2))),
                OrderKind::Market,
            )
            .into()
        })
        .unwrap();
        b.submit(limit).await.unwrap();
        t.reply(
            200,
            r#"{"orderId":29,"status":"PARTIALLY_FILLED","executedQty":"0.5"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(2, "110", "0.5", "0.055", "USDT", false)),
        );
        assert_eq!(b.settle(&any_event()).await.unwrap().len(), 1);
        assert_eq!(b.position(&btcusdt().id).qty(), Qty::new(dec!(2.5)));

        let too_much = b
            .submit(order(
                "o-3",
                Side::Sell,
                Size::Base(Qty::new(dec!(1.00001))),
                OrderKind::Market,
            ))
            .await;
        assert!(matches!(
            too_much,
            Err(ExchangeError::Rejected("sell exceeds holding"))
        ));
        t.reply(200, r#"{"orderId":30}"#);
        b.submit(order(
            "o-4",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancel_is_polled_until_closed() {
        let (mut b, t, _db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        let limit = Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(dec!(50)),
                tif: TimeInForce::Gtc,
            },
            ..order(
                "o-1",
                Side::Buy,
                Size::Base(Qty::new(dec!(1))),
                OrderKind::Market,
            )
            .into()
        })
        .unwrap();
        b.submit(limit).await.unwrap();
        t.reply(200, r#"{"orderId":28,"status":"CANCELED"}"#);
        b.cancel(OrderId::new("o-1").unwrap()).await.unwrap();
        let del = &t.sent()[1];
        assert_eq!(
            (del.method, param(&del.query, "orderId")),
            (Method::Delete, Some("28"))
        );
        assert!(
            b.open_orders().is_empty(),
            "cancelling orders are hidden from strategies"
        );
        let cancelling: Vec<_> = b.cancelling_orders().iter().map(|o| o.id.clone()).collect();
        assert_eq!(cancelling, vec![OrderId::new("o-1").unwrap()]);

        t.reply(
            200,
            r#"{"orderId":28,"status":"CANCELED","executedQty":"0"}"#,
        );
        t.reply(200, "[]");
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert!(b.cancelling_orders().is_empty(), "closed: can't fill now");
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert_eq!(t.sent().len(), 4, "closed order is no longer polled");
    }

    /// Fault matrix 5 during a run: a limit buy of 1 is cancelled, but
    /// 0.4 filled before the cancel landed. The cancelling order is polled
    /// to its end: the 0.4 is reported once, the cancelled 0.6 never; the
    /// position is the executed 0.4 (fee 0.0004 BTC → 0.3996).
    #[tokio::test]
    async fn a_fill_that_beat_the_cancel_is_kept_and_the_rest_dropped() {
        let (mut b, t, db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        let limit = Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(dec!(100)),
                tif: TimeInForce::Gtc,
            },
            ..market_buy("o-1").into()
        })
        .unwrap();
        b.submit(limit).await.unwrap();
        t.reply(200, r#"{"orderId":28,"status":"CANCELED"}"#);
        b.cancel(OrderId::new("o-1").unwrap()).await.unwrap();
        t.reply(
            200,
            r#"{"orderId":28,"status":"CANCELED","executedQty":"0.4"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(7, "100", "0.4", "0.0004", "BTC", true)),
        );
        let fills = b.settle(&any_event()).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].qty, Qty::new(dec!(0.4)));
        assert!(b.open_orders().is_empty() && b.cancelling_orders().is_empty());
        assert_eq!(b.position(&btcusdt().id).qty(), Qty::new(dec!(0.3996)));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
    }

    /// Status says FILLED but myTrades hasn't caught up: the order must stay
    /// open until the trade shows, or the fill would be lost.
    #[tokio::test]
    async fn filled_status_ahead_of_trades_keeps_polling() {
        let (mut b, t, _db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, "[]");
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert_eq!(b.open_orders().len(), 1);
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(7, "100", "1", "0.001", "BTC", true)),
        );
        assert_eq!(b.settle(&any_event()).await.unwrap().len(), 1);
        assert!(b.open_orders().is_empty());
    }

    #[tokio::test]
    async fn bnb_fee_is_valued_and_counted() {
        let (mut b, t, db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(market_buy("o-1")).await.unwrap();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(1, "100", "1", "0.0001", "BNB", true)),
        );
        // The trade is at 3_600_000 ms: BNBUSDT's 1m candle from then.
        t.reply(200, BNBUSDT_INFO);
        t.reply(200, &bnb_kline(3_600_000, "600.00"));
        let fills = b.settle(&any_event()).await.unwrap();
        assert_eq!(fills.len(), 1);
        // 0.0001 BNB * 600 = 0.06 USDT: hold the full 1 BTC at cost 100.06.
        let pos = b.position(&btcusdt().id);
        assert_eq!(pos.qty(), Qty::new(dec!(1)));
        assert_eq!(pos.cost_basis(), Notional::new(dec!(100.06)));
        assert_eq!(
            db.store.get_holding(&btcusdt().id).await.unwrap(),
            Some(pos)
        );
    }

    /// BNBUSDT whitelisted beside BTCUSDT: a BTCUSDT trade whose fee
    /// burned BNB is an error before it is valued or recorded.
    #[tokio::test]
    async fn bnb_fee_with_bnb_whitelisted_is_an_error() {
        let t = FakeTransport::default();
        let db = TempDb::new().await;
        let client = SignedClient::new(
            "https://testnet.binance.vision",
            Box::new(t.clone()),
            Credentials::new("test-key", SECRET),
            Box::new(FixedClock(1_700_000_000_000)),
        );
        let bnbusdt = Instrument::new(InstrumentSpec {
            id: "binance:BNBUSDT".parse().unwrap(),
            base: Asset::new("BNB").unwrap(),
            ..btcusdt().into()
        })
        .unwrap();
        let mut b = BinanceBroker::open(
            client,
            vec![btcusdt(), bnbusdt],
            "tbrun".into(),
            db.store.clone(),
        )
        .await
        .unwrap();
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(market_buy("o-1")).await.unwrap();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(1, "100", "1", "0.0001", "BNB", true)),
        );
        let err = b.settle(&any_event()).await.unwrap_err().to_string();
        assert!(err.contains("fee burn"), "{err}");
        assert_eq!(t.sent().len(), 3, "no exchangeInfo / kline asked");
        assert_eq!(db.store.get_holding(&btcusdt().id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn refuses_like_the_paper_broker_without_calling_binance() {
        let (mut b, t, _db) = broker().await;
        let sell = order(
            "o-1",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        );
        assert!(matches!(
            b.submit(sell).await,
            Err(ExchangeError::Rejected(_))
        ));
        assert!(t.sent().is_empty());
    }

    #[tokio::test]
    async fn venue_rejection_leaves_no_open_order() {
        let (mut b, t, _db) = broker().await;
        t.reply(400, r#"{"code":-1013,"msg":"Filter failure: NOTIONAL"}"#);
        let buy = order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(1))),
            OrderKind::Market,
        );
        assert!(matches!(
            b.submit(buy).await,
            Err(ExchangeError::Venue { code: -1013, .. })
        ));
        assert!(b.open_orders().is_empty());
    }

    fn market_buy(id: &str) -> Order {
        order(
            id,
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        )
    }

    #[tokio::test]
    async fn submit_journals_pending_then_open() {
        let (mut b, t, db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(market_buy("o-1")).await.unwrap();
        let rows = db.store.unfinished_orders().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].client_order_id, "tbrun-o-1");
        assert_eq!(
            (rows[0].status, rows[0].venue_order_id),
            (OrderStatus::Open, Some(28))
        );
    }

    #[tokio::test]
    async fn refused_submit_closes_its_journal_row() {
        let (mut b, t, db) = broker().await;
        t.reply(400, r#"{"code":-2010,"msg":"insufficient balance"}"#);
        assert!(b.submit(market_buy("o-1")).await.is_err());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// No reply: Binance may or may not have the order. The row must stay
    /// pending so a restart checks it.
    #[tokio::test]
    async fn lost_submit_reply_leaves_order_pending() {
        let (mut b, _t, db) = broker().await;
        // FakeTransport with no canned reply fails like a dropped connection.
        let err = b.submit(market_buy("o-1")).await.unwrap_err();
        assert!(matches!(err, ExchangeError::Http(_)));
        let rows = db.store.unfinished_orders().await.unwrap();
        assert_eq!(rows[0].status, OrderStatus::Pending);
        assert!(b.open_orders().is_empty());
    }

    #[tokio::test]
    async fn fills_land_in_the_books_and_survive_a_restart() {
        let (mut b, t, db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(market_buy("o-1")).await.unwrap();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(7, "100", "1", "0.001", "BTC", true)),
        );
        assert_eq!(b.settle(&any_event()).await.unwrap().len(), 1);
        // 1 BTC @ 100, fee 0.001 BTC: hold 0.999 at cost 100.
        let expected = Position::from_parts(
            btcusdt().id.clone(),
            Qty::new(dec!(0.999)),
            Notional::new(dec!(100)),
            Notional::ZERO,
        )
        .unwrap();
        assert_eq!(
            db.store.get_holding(&btcusdt().id).await.unwrap(),
            Some(expected.clone())
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        // The trade names the journal's run-tagged order, not just `o-1`.
        let trades = storage::TradeRepository::recent_trades(db.store.as_ref(), 10)
            .await
            .unwrap();
        assert_eq!(trades[0].client_order_id.as_deref(), Some("tbrun-o-1"));

        // A new broker over the same books starts from that holding, so it
        // may sell what the last run bought.
        let restarted = broker_with(&t, &db).await;
        assert_eq!(restarted.position(&btcusdt().id), expected);
    }

    /// A trade already in the books (recorded by a reconcile) still counts
    /// toward the order being complete but is not reported again.
    #[tokio::test]
    async fn trade_already_in_books_is_not_reported_twice() {
        let (mut b, t, db) = broker().await;
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(market_buy("o-1")).await.unwrap();
        let earlier = trade_to_fill(
            &btcusdt(),
            &OrderId::new("o-1").unwrap(),
            Side::Buy,
            &serde_json::from_str(&trade(7, "100", "1", "0.001", "BTC", true)).unwrap(),
        )
        .unwrap();
        db.store
            .record_venue_fill(&earlier, &btcusdt(), "7", "tbrun-o-1")
            .await
            .unwrap()
            .unwrap();
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(7, "100", "1", "0.001", "BTC", true)),
        );
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert!(b.open_orders().is_empty(), "order complete");
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn recovered_fills_are_handed_over_once() {
        let (b, _t, _db) = broker().await;
        let fill = trade_to_fill(
            &btcusdt(),
            &OrderId::new("tbold-o-3").unwrap(),
            Side::Buy,
            &serde_json::from_str(&trade(7, "100", "1", "0.001", "BTC", true)).unwrap(),
        )
        .unwrap();
        let mut b = b.with_recovered(vec![fill.clone()]);
        assert_eq!(b.take_recovered_fills(), vec![fill]);
        assert!(b.take_recovered_fills().is_empty());
    }

    /// Log ids are what Binance and the journal hold: this run's orders
    /// get the run tag, a fill recovered from an earlier run keeps its own.
    #[tokio::test]
    async fn client_order_id_is_the_one_sent() {
        let (b, _t, _db) = broker().await;
        let id = |s: &str| OrderId::new(s).unwrap();
        assert_eq!(b.client_order_id(&id("o-2")), "tbrun-o-2");
        assert_eq!(b.client_order_id(&id("tbold-o-3")), "tbold-o-3");
    }

    #[test]
    fn run_tag_is_base36_start_time() {
        assert_eq!(run_tag(0), "tb0");
        assert_eq!(run_tag(35), "tbz");
        assert_eq!(run_tag(36), "tb10");
        // 2026-10-22T00:00:00Z.
        assert_eq!(run_tag(1_792_627_200_000), "tbmviry800");
        // Any start time with a 9-digit tag (until about year 5100) fits
        // Binance's 36-char limit with the largest engine id.
        let longest = format!("{}-o-{}", run_tag(36_i64.pow(9) - 1), u64::MAX);
        assert!(longest.len() <= CLIENT_ID_MAX, "{longest}");
    }

    #[tokio::test]
    async fn ack_without_order_id_is_an_error() {
        let (mut b, t, _db) = broker().await;
        t.reply(200, "{}");
        let buy = order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        );
        assert!(matches!(b.submit(buy).await, Err(ExchangeError::Decode(_))));
    }

    #[test]
    fn quote_budget_rounds_toward_zero_to_8dp() {
        let o = order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(1239.7264230096))),
            OrderKind::Market,
        );
        let p = order_params(&o, "tbrun-o-1".into());
        assert!(p.contains(&(
            "quoteOrderQty",
            "1239.72642300".trim_end_matches('0').to_owned()
        )));
    }

    fn limit_buy(id: &str) -> Order {
        Order::new(OrderSpec {
            kind: OrderKind::Limit {
                price: Price::new(dec!(100)),
                tif: TimeInForce::Gtc,
            },
            ..order(
                id,
                Side::Buy,
                Size::Base(Qty::new(dec!(1))),
                OrderKind::Market,
            )
            .into()
        })
        .unwrap()
    }

    /// Status + trades replies for a working order nothing has filled.
    fn reply_untouched(t: &FakeTransport, venue_id: i64) {
        t.reply(
            200,
            &format!(r#"{{"orderId":{venue_id},"status":"NEW","executedQty":"0"}}"#),
        );
        t.reply(200, "[]");
    }

    /// Requests settle sent, as the venue ids they asked about.
    async fn settle_polls(b: &mut BinanceBroker, t: &FakeTransport) -> (Vec<Fill>, Vec<String>) {
        let before = t.sent().len();
        let fills = b.settle(&any_event()).await.unwrap();
        let ids = t.sent()[before..]
            .iter()
            .map(|r| param(&r.query, "orderId").unwrap_or_default().to_owned())
            .collect();
        (fills, ids)
    }

    /// Two working orders, the stream subscribed and one full poll behind
    /// them: venue ids 28 and 29.
    async fn streamed_broker() -> (BinanceBroker, FakeTransport, TempDb, ManualStream) {
        let (b, t, db) = broker().await;
        let (stream, binance) = UserStream::manual();
        let mut b = b.with_user_stream(stream);
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(limit_buy("o-1")).await.unwrap();
        t.reply(200, r#"{"orderId":29}"#);
        b.submit(limit_buy("o-2")).await.unwrap();
        binance.subscribed();
        // New subscription: the stream vouches for nothing yet.
        reply_untouched(&t, 28);
        reply_untouched(&t, 29);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["28", "28", "29", "29"]);
        (b, t, db, binance)
    }

    #[tokio::test]
    async fn stream_limits_polling_to_orders_that_changed() {
        let (mut b, t, _db, binance) = streamed_broker().await;
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert!(polled.is_empty(), "nothing changed: {polled:?}");

        binance.order_event(29);
        t.reply(200, r#"{"orderId":29,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(7, "100", "1", "0.001", "BTC", true)),
        );
        let (fills, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["29", "29"]);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].order_id.as_str(), "o-2");
        assert_eq!(b.open_orders().len(), 1);

        // An event for an order that isn't ours polls nothing.
        binance.order_event(99);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert!(polled.is_empty(), "{polled:?}");
    }

    #[tokio::test]
    async fn new_and_cancelled_orders_are_polled_without_an_event() {
        let (mut b, t, _db, _binance) = streamed_broker().await;
        t.reply(200, r#"{"orderId":30}"#);
        b.submit(limit_buy("o-3")).await.unwrap();
        reply_untouched(&t, 30);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["30", "30"]);

        t.reply(200, r#"{"orderId":28,"status":"CANCELED"}"#);
        b.cancel(OrderId::new("o-1").unwrap()).await.unwrap();
        t.reply(
            200,
            r#"{"orderId":28,"status":"CANCELED","executedQty":"0"}"#,
        );
        t.reply(200, "[]");
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["28", "28"]);
        assert!(b.cancelling_orders().is_empty());
    }

    /// Status says filled before the trade shows up: polled again next
    /// settle though the stream says nothing more, so the fill isn't lost.
    #[tokio::test]
    async fn trades_lagging_status_are_polled_again() {
        let (mut b, t, _db, binance) = streamed_broker().await;
        binance.order_event(28);
        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, "[]");
        let (fills, polled) = settle_polls(&mut b, &t).await;
        assert!(fills.is_empty());
        assert_eq!(polled, ["28", "28"]);

        t.reply(200, r#"{"orderId":28,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(7, "100", "1", "0.001", "BTC", true)),
        );
        let (fills, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["28", "28"]);
        assert_eq!(fills.len(), 1);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert!(polled.is_empty(), "{polled:?}");
    }

    #[tokio::test]
    async fn stream_outage_polls_every_order() {
        let (mut b, t, _db, binance) = streamed_broker().await;
        binance.down();
        reply_untouched(&t, 28);
        reply_untouched(&t, 29);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["28", "28", "29", "29"], "down");

        // Back up: events during the gap are lost, so one more full poll.
        binance.subscribed();
        reply_untouched(&t, 28);
        reply_untouched(&t, 29);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["28", "28", "29", "29"], "resubscribed");
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert!(polled.is_empty(), "{polled:?}");
    }

    #[tokio::test]
    async fn every_order_is_polled_once_the_full_poll_is_due() {
        let (b, t, _db, _binance) = streamed_broker().await;
        let mut b = BinanceBroker {
            full_poll_every: std::time::Duration::ZERO,
            earn: None,
            ..b
        };
        reply_untouched(&t, 28);
        reply_untouched(&t, 29);
        let (_, polled) = settle_polls(&mut b, &t).await;
        assert_eq!(polled, ["28", "28", "29", "29"]);
    }

    #[track_caller]
    fn assert_rejected(r: Result<OrderId, ExchangeError>, why: &str) {
        match r {
            Err(ExchangeError::Rejected(m)) => assert_eq!(m, why),
            other => panic!("expected refusal {why:?}, got {other:?}"),
        }
    }

    /// Refused without calling Binance, like the paper broker; an order
    /// being cancelled no longer counts (Binance acknowledged the cancel).
    #[tokio::test]
    async fn refuses_past_the_open_order_cap_without_calling_binance() {
        let t = FakeTransport::default();
        let db = TempDb::new().await;
        let client = SignedClient::new(
            "https://testnet.binance.vision",
            Box::new(t.clone()),
            Credentials::new("test-key", SECRET),
            Box::new(FixedClock(1_700_000_000_000)),
        );
        let capped = Instrument::new(InstrumentSpec {
            max_open_orders: Some(1),
            ..btcusdt().into()
        })
        .unwrap();
        let mut b = BinanceBroker::open(client, vec![capped], "tbrun".into(), db.store.clone())
            .await
            .unwrap();
        t.reply(200, r#"{"orderId":28}"#);
        b.submit(limit_buy("o-1")).await.unwrap();
        assert_rejected(
            b.submit(limit_buy("o-2")).await,
            "too many open orders on the instrument",
        );
        assert_eq!(t.sent().len(), 1, "refused before any request");

        t.reply(200, r#"{"orderId":28,"status":"CANCELED"}"#);
        b.cancel(OrderId::new("o-1").unwrap()).await.unwrap();
        t.reply(200, r#"{"orderId":29}"#);
        b.submit(limit_buy("o-2")).await.unwrap();
    }

    fn earn_sweep() -> crate::binance::earn::EarnSweep {
        crate::binance::earn::EarnSweep::new(
            crate::binance::earn::EarnConfig {
                ratio: dec!(0.1),
                band: dec!(0.01),
                product: crate::binance::earn::EarnProduct::Flexible,
                every: std::time::Duration::ZERO,
            },
            bot_core::Asset::new("USDT").unwrap(),
        )
    }

    /// No order working: settle sweeps (product list, account, position;
    /// 1000 free and 100 in Earn is on target, nothing moved). With a buy
    /// working it doesn't sweep at all: the buy may be spending the cash.
    #[tokio::test]
    async fn settle_sweeps_into_earn_only_while_no_buy_works() {
        let (b, t, _db) = broker().await;
        let mut b = b.with_earn(earn_sweep());
        t.reply(200, r#"{"rows":[{"productId":"USDT001","canPurchase":true,"minPurchaseAmount":"0.1"}],"total":1}"#);
        t.reply(
            200,
            r#"{"balances":[{"asset":"USDT","free":"900","locked":"0"}],"canTrade":true}"#,
        );
        t.reply(
            200,
            r#"{"rows":[{"totalAmount":"100","productId":"USDT001"}],"total":1}"#,
        );
        b.settle(&any_event()).await.unwrap();
        let paths: Vec<String> = t.sent().iter().map(|r| r.path.clone()).collect();
        assert_eq!(
            paths,
            [
                "/sapi/v1/simple-earn/flexible/list",
                "/api/v3/account",
                "/sapi/v1/simple-earn/flexible/position"
            ]
        );

        let (b, t, _db) = broker().await;
        let mut b = b.with_earn(earn_sweep());
        t.reply(200, r#"{"symbol":"BTCUSDT","orderId":28,"orderListId":-1,"clientOrderId":"o-1","transactTime":1700000000000}"#);
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Quote(Notional::new(dec!(100))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
        // The settle polls the working buy (status, trades) but sends no
        // Earn request.
        t.reply(200, r#"{"symbol":"BTCUSDT","orderId":28,"status":"NEW","executedQty":"0","cummulativeQuoteQty":"0","origQty":"0","type":"MARKET","side":"BUY"}"#);
        t.reply(200, "[]");
        let _ = b.settle(&any_event()).await;
        assert!(
            t.sent()
                .iter()
                .all(|r| !r.path.contains("simple-earn") && r.path != "/api/v3/account")
        );
    }

    /// A closed BTCUSDT bar (only its kind matters to the account check).
    fn closed_bar() -> MarketEvent {
        MarketEvent::Candle(
            bot_core::Candle::new(bot_core::CandleSpec {
                instrument: btcusdt().id.clone(),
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

    /// Books hold 1 BTC. Idle at a candle: the account is read (0.5 free +
    /// 0.5 locked = 1 → fine). Not at a non-candle event, not again before
    /// `every` has passed. Then the account holds 0.4: the run stops.
    #[tokio::test]
    async fn the_account_check_stops_when_coins_left_outside_the_bot() {
        let t = FakeTransport::default();
        let db = TempDb::new().await;
        let btc = btcusdt();
        db.store
            .record_venue_fill(
                &Fill::new(FillSpec {
                    order_id: OrderId::new("o-1").unwrap(),
                    instrument: btc.id.clone(),
                    side: Side::Buy,
                    qty: Qty::new(dec!(1)),
                    price: Price::new(dec!(100)),
                    fee: Fee::Quote(Notional::ZERO),
                    liquidity: Liquidity::Taker,
                    ts: Timestamp::from_millis(0),
                })
                .unwrap(),
                &btc,
                "1",
                "tbold-o-1",
            )
            .await
            .unwrap();
        let mut b = broker_with(&t, &db)
            .await
            .with_account_check(std::time::Duration::ZERO);
        let account = |free: &str| {
            format!(r#"{{"balances":[{{"asset":"BTC","free":"{free}","locked":"0.5"}}]}}"#)
        };
        t.reply(200, &account("0.5"));
        b.settle(&closed_bar()).await.unwrap();
        b.settle(&any_event()).await.unwrap();
        let reads = |t: &FakeTransport| {
            t.sent()
                .iter()
                .filter(|r| r.path == "/api/v3/account")
                .count()
        };
        assert_eq!(reads(&t), 1, "a non-candle event doesn't read");
        t.reply(200, &account("0"));
        let err = b.settle(&closed_bar()).await.unwrap_err().to_string();
        assert!(
            err.contains("coins left the account outside the bot"),
            "{err}"
        );
        assert_eq!(reads(&t), 2);

        let mut b = broker_with(&t, &db)
            .await
            .with_account_check(std::time::Duration::from_secs(3600));
        t.reply(200, &account("0.5"));
        b.settle(&closed_bar()).await.unwrap();
        b.settle(&closed_bar()).await.unwrap();
        assert_eq!(reads(&t), 3, "once per interval");
    }

    /// Cap 1 000 USDT, close 100. The account holds 5 + 1 locked BTC
    /// (6 · 100 = 600), 2 BNB (no pair: 0) and 10 000 USDT (cash): a
    /// 400 buy reaches 1 000 exactly and is sent; a 1 USDT buy next is
    /// refused before any request but the account read (600 + our working
    /// 400 + 1 > 1 000). A failed read refuses (fail closed), nothing sent.
    #[tokio::test]
    async fn the_account_cap_refuses_buys_past_it_and_fails_closed() {
        let (b, t, _db) = broker().await;
        let cap = AccountCap::new(Notional::new(dec!(1000)), &[btcusdt()])
            .unwrap()
            .with_max_age(std::time::Duration::ZERO);
        let mut b = b.with_account_cap(cap);
        b.settle(&closed_bar()).await.unwrap();
        let account = r#"{"balances":[{"asset":"BTC","free":"5","locked":"1"},{"asset":"BNB","free":"2","locked":"0"},{"asset":"USDT","free":"10000","locked":"0"}]}"#;
        let buy = |id: &str, q| {
            order(
                id,
                Side::Buy,
                Size::Quote(Notional::new(q)),
                OrderKind::Market,
            )
        };
        t.reply(200, account);
        t.reply(200, "[]");
        t.reply(200, r#"{"symbol":"BTCUSDT","orderId":28,"orderListId":-1,"clientOrderId":"x","transactTime":1700000000000}"#);
        b.submit(buy("o-1", dec!(400))).await.unwrap();
        let sent = t.sent().len();
        t.reply(200, account);
        t.reply(200, "[]");
        assert_eq!(
            crate::account_cap::tests::refused(b.submit(buy("o-2", dec!(1))).await),
            Some(crate::account_cap::OVER_CAP)
        );
        let paths: Vec<String> = t.sent()[sent..].iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, ["/api/v3/account", "/api/v3/openOrders"]);
        t.reply(500, r#"{"code":-1001,"msg":"down"}"#);
        assert_eq!(
            crate::account_cap::tests::refused(b.submit(buy("o-3", dec!(1))).await),
            Some(crate::account_cap::READ_FAILED)
        );
        assert!(
            t.sent()
                .iter()
                .filter(|r| r.path == "/api/v3/order")
                .count()
                == 1
        );
    }

    /// Cap 1 100 USDT, close 100, account 6 BTC (600). Our 400 buy works
    /// (orderId 28). The account's open orders at the next read: ours
    /// (skipped: its venue id), a foreign BTCUSDT buy of 1 with 0.5 filled
    /// (0.5 BTC more = 50), a foreign ETHBTC sell of 2 at 0.05 (brings
    /// 0.1 BTC = 10), a SOLUSDT buy (SOL has no whitelisted pair: 0), a
    /// BTCUSDT sell (brings cash: 0). 600 + 50 + 10 + our 400 + 40 = 1 100:
    /// a 40 buy fits exactly; then 0.01 more is refused. The two foreign
    /// pairs' assets are read once (exchangeInfo), not at the next read.
    #[tokio::test]
    async fn the_account_cap_counts_every_open_order_on_the_account() {
        let (b, t, _db) = broker().await;
        let cap = AccountCap::new(Notional::new(dec!(1100)), &[btcusdt()])
            .unwrap()
            .with_max_age(std::time::Duration::ZERO);
        let mut b = b.with_account_cap(cap);
        b.settle(&closed_bar()).await.unwrap();
        let account = r#"{"balances":[{"asset":"BTC","free":"6","locked":"0"},{"asset":"USDT","free":"10000","locked":"0"}]}"#;
        let buy = |id: &str, q| {
            order(
                id,
                Side::Buy,
                Size::Quote(Notional::new(q)),
                OrderKind::Market,
            )
        };
        let ack = |id: u32| {
            format!(
                r#"{{"symbol":"BTCUSDT","orderId":{id},"orderListId":-1,"clientOrderId":"x","transactTime":1700000000000}}"#
            )
        };
        t.reply(200, account);
        t.reply(200, "[]");
        t.reply(200, &ack(28));
        b.submit(buy("o-1", dec!(400))).await.unwrap();
        let open = r#"[
            {"symbol":"BTCUSDT","orderId":28,"clientOrderId":"tbours-o-1","side":"BUY","type":"MARKET","price":"0","stopPrice":"0","origQty":"0","executedQty":"0","origQuoteOrderQty":"400","cummulativeQuoteQty":"0"},
            {"symbol":"BTCUSDT","orderId":40,"clientOrderId":"web_a","side":"BUY","type":"LIMIT","price":"90","stopPrice":"0","origQty":"1","executedQty":"0.5","origQuoteOrderQty":"0","cummulativeQuoteQty":"45"},
            {"symbol":"ETHBTC","orderId":41,"clientOrderId":"web_b","side":"SELL","type":"LIMIT","price":"0.05","stopPrice":"0","origQty":"2","executedQty":"0","origQuoteOrderQty":"0","cummulativeQuoteQty":"0"},
            {"symbol":"SOLUSDT","orderId":42,"clientOrderId":"web_c","side":"BUY","type":"LIMIT","price":"150","stopPrice":"0","origQty":"3","executedQty":"0","origQuoteOrderQty":"0","cummulativeQuoteQty":"0"},
            {"symbol":"BTCUSDT","orderId":43,"clientOrderId":"web_d","side":"SELL","type":"LIMIT","price":"120","stopPrice":"0","origQty":"1","executedQty":"0","origQuoteOrderQty":"0","cummulativeQuoteQty":"0"}
        ]"#;
        t.reply(200, account);
        t.reply(200, open);
        t.reply(
            200,
            r#"{"symbols":[{"symbol":"ETHBTC","baseAsset":"ETH","quoteAsset":"BTC"}]}"#,
        );
        t.reply(
            200,
            r#"{"symbols":[{"symbol":"SOLUSDT","baseAsset":"SOL","quoteAsset":"USDT"}]}"#,
        );
        t.reply(200, &ack(29));
        b.submit(buy("o-2", dec!(40))).await.unwrap();
        let sent = t.sent().len();
        t.reply(200, account);
        t.reply(200, open);
        assert_eq!(
            crate::account_cap::tests::refused(b.submit(buy("o-3", dec!(0.01))).await),
            Some(crate::account_cap::OVER_CAP)
        );
        let paths: Vec<String> = t.sent()[sent..].iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, ["/api/v3/account", "/api/v3/openOrders"]);
    }

    #[test]
    fn open_orders_parse_what_is_left_to_fill() {
        let v: Value = serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","orderId":7,"clientOrderId":"c","side":"BUY","type":"STOP_LOSS","price":"0.00000000","stopPrice":"95.5","origQty":"2","executedQty":"0.25","origQuoteOrderQty":"0.00000000","cummulativeQuoteQty":"0"}]"#,
        )
        .unwrap();
        assert_eq!(
            parse_open_orders(&v).unwrap(),
            [OpenSpotOrder {
                symbol: "BTCUSDT".into(),
                venue_id: "7".into(),
                client_id: "c".into(),
                side: Side::Buy,
                qty: dec!(1.75),
                price: Some(dec!(95.5)),
                budget: None,
            }]
        );
    }
}
