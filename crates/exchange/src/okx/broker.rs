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
//! `fok`) sized in base. Reduce-only is checked locally (spot mode refuses
//! the flag, 51139).
//!
//! Stops (docs, Algo Trading, read 2026-12-24) are algo orders: `POST
//! /api/v5/trade/order-algo`, `ordType` `conditional` (OKX's one-way stop
//! order) with only the stop-loss leg: `slTriggerPx` = the stop,
//! `slTriggerPxType` `last` (the only type spot takes, 51415; the backtest
//! triggers on the bar's trade range too), `slOrdPx` `-1` (market) for a
//! stop-market or the limit for a stop-limit (a GTC limit: IOC/FOK
//! stop-limits are refused locally, the conditional order has no time in
//! force). Sized in base; a stop-market buy says `tgtCcy` `base_ccy`
//! (OKX's default for a market buy is the quote). Not `ordType` `trigger`:
//! it refuses `tgtCcy` (51281), which would leave a market buy's `sz`
//! unit undocumented. A stop's `algoClOrdId` is [`stop_client_id`] (an
//! `S` after the run tag), so the journal row says it is an algo order;
//! the row holds the `algoId`. `settle` reads the algo order (`GET
//! /trade/order-algo?algoId=`) until it triggers (`effective`: the order
//! it placed, `ordIdList` / `ordId`) and from then on polls that order as
//! any other; `canceled` or `order_failed` (`failCode`, e.g. 51008) ends
//! it unfilled. Cancel: `POST /trade/cancel-algos` while untriggered; once
//! triggered, the order it placed.
//!
//! Known differences from the paper broker, all from the docs: OKX refuses
//! a stop already through the last price (a buy's trigger below it, 51278;
//! a sell's above it, 51280: a rejection) where paper triggers it on the
//! next bar; a triggered order the balance can't cover may be placed
//! smaller (docs, trigger orders; no `banAmend` on algo orders), where
//! paper drops it (the books follow the fills either way); OKX freezes
//! nothing for an untriggered stop (paper reserves a stop buy's cost; a
//! stop sell is held back from later sells here as in paper).
//!
//! Cancel-after ([`OkxCountdown`], `exchange.cancel_after_secs`): a run
//! with the switch on tags each regular order with its run tag (`tag`)
//! and keeps a tag-level timer on it; stops carry no tag, so the timer
//! never touches them, nor the order a triggered stop places.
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
/// OKX's limit on `clOrdId` and `algoClOrdId`: letters and digits, at most
/// 32.
pub const CLIENT_ID_MAX: usize = 32;
/// Marks a stop's client id ([`stop_client_id`]): run tags are lowercase
/// base 36, so an uppercase letter right after one can't be part of it.
pub const STOP_MARK: char = 'S';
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

/// The `algoClOrdId` sent for stop `id` this run: [`client_id`] with
/// [`STOP_MARK`] between the run tag and the id (`o-12` → `tb<tag>So12`),
/// so the journal row alone tells reconcile and audit to read it as an
/// algo order. A recovered id is returned as it is.
pub fn stop_client_id(run_tag: &str, id: &OrderId) -> String {
    let plain = client_id(run_tag, id);
    match plain.strip_prefix(run_tag) {
        Some(own) if !id.as_str().starts_with(crate::binance::CLIENT_ID_PREFIX) => {
            format!("{run_tag}{STOP_MARK}{own}")
        }
        _ => plain,
    }
}

/// True for a client id [`stop_client_id`] made: the bot's prefix, a run
/// tag (lowercase letters and digits), then [`STOP_MARK`].
pub fn is_stop_client_id(cid: &str) -> bool {
    cid.strip_prefix(crate::binance::CLIENT_ID_PREFIX)
        .and_then(|rest| {
            rest.chars()
                .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        })
        == Some(STOP_MARK)
}

fn is_stop(o: &Order) -> bool {
    matches!(
        o.kind,
        OrderKind::StopMarket { .. } | OrderKind::StopLimit { .. }
    )
}

struct LiveOrder {
    order: Order,
    /// `clOrdId` as sent; the journal's key.
    client_id: String,
    /// OKX's `ordId`: from the ack, or for a stop once its algo order
    /// triggered. Status and cancel go by it, never by client id.
    venue_id: Option<i64>,
    /// A stop's `algoId`.
    algo_id: Option<i64>,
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
    /// `[limits] account_max` ([`crate::account_cap`]).
    cap: Option<crate::account_cap::AccountCap>,
    /// Ids of the stops submitted this run: their client id is
    /// [`stop_client_id`].
    stop_ids: HashSet<OrderId>,
    /// The tag-level cancel-after timer on this run's regular orders.
    heartbeat: Option<crate::cancel_after::Heartbeat>,
}

/// Most pages of open orders one account read follows (100 per page): an
/// account with more refuses opening orders rather than counting part.
const OPEN_ORDER_PAGES: usize = 10;

/// Every list of `path` (`query` + `limit` 100, paged back by `after` =
/// the last row's `id_key`), for `[limits] account_max`.
async fn pending_pages(
    client: &OkxSignedClient,
    path: &str,
    query: &[(&str, String)],
    id_key: &str,
) -> Result<Vec<Value>, ExchangeError> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..OPEN_ORDER_PAGES {
        let mut q = query.to_vec();
        q.push(("limit", "100".to_owned()));
        if let Some(a) = &after {
            q.push(("after", a.clone()));
        }
        let page = client.get(path, &q).await?;
        let rows = page
            .as_array()
            .ok_or_else(|| ExchangeError::Decode(format!("{path}: not a list")))?;
        out.extend(rows.iter().cloned());
        if rows.len() < 100 {
            return Ok(out);
        }
        after = rows
            .last()
            .and_then(|r| r[id_key].as_str())
            .map(str::to_owned);
    }
    Err(ExchangeError::Decode(format!(
        "{path}: more than {} open orders",
        100 * OPEN_ORDER_PAGES
    )))
}

/// Every spot order open on the account, regular (`orders-pending`) and
/// algo (`orders-algo-pending`, `conditional,oco` and `trigger`), as
/// `instId` (`BASE-QUOTE`), its ids and a [`SpotOrder`](crate::account_cap::SpotOrder)'s
/// numbers, for `[limits] account_max`.
pub(crate) async fn account_orders(
    client: &OkxSignedClient,
) -> Result<Vec<OpenOkxOrder>, ExchangeError> {
    let spot = ("instType", "SPOT".to_owned());
    let mut out = parse_open_orders(
        &pending_pages(
            client,
            "/api/v5/trade/orders-pending",
            std::slice::from_ref(&spot),
            "ordId",
        )
        .await?,
        false,
    )?;
    for kind in ["conditional,oco", "trigger"] {
        let rows = pending_pages(
            client,
            "/api/v5/trade/orders-algo-pending",
            &[("ordType", kind.to_owned()), spot.clone()],
            "algoId",
        )
        .await?;
        out.extend(parse_open_orders(&rows, true)?);
    }
    Ok(out)
}

/// One open OKX spot order (regular or algo) as `[limits] account_max`
/// values it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenOkxOrder {
    pub base: String,
    pub quote: String,
    /// `ordId`, or an algo order's `algoId`.
    pub venue_id: String,
    /// `clOrdId` / `algoClOrdId`, when set.
    pub client_id: Option<String>,
    pub side: Side,
    /// Base units still to fill (`sz` − `accFillSz`); 0 when sized in the
    /// quote (`tgtCcy` `quote_ccy`, or no `tgtCcy` on a market-priced buy:
    /// OKX's default).
    pub qty: Decimal,
    /// Its own price: `px`, or an algo order's first set order price, else
    /// trigger price (`-1` = market: none).
    pub price: Option<Decimal>,
    /// Quote still to spend when sized in the quote.
    pub budget: Option<Decimal>,
}

/// Rows of `orders-pending` (`algo` false) or `orders-algo-pending`.
pub(crate) fn parse_open_orders(
    rows: &[Value],
    algo: bool,
) -> Result<Vec<OpenOkxOrder>, ExchangeError> {
    let num = |r: &Value, k: &str| -> Result<Option<Decimal>, ExchangeError> {
        match r[k].as_str() {
            None | Some("") => Ok(None),
            Some(t) => super::public::dec(t, k).map(Some),
        }
    };
    rows.iter()
        .map(|r| {
            let inst = r["instId"]
                .as_str()
                .ok_or_else(|| ExchangeError::Decode("open order instId".into()))?;
            let (base, quote) = inst
                .split_once('-')
                .ok_or_else(|| ExchangeError::Decode(format!("open order instId {inst}")))?;
            let side = match r["side"].as_str() {
                Some("buy") => Side::Buy,
                Some("sell") => Side::Sell,
                _ => return Err(ExchangeError::Decode("open order side".into())),
            };
            let (id_key, client_key) = if algo {
                ("algoId", "algoClOrdId")
            } else {
                ("ordId", "clOrdId")
            };
            let venue_id = r[id_key]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ExchangeError::Decode(format!("open order {id_key}")))?
                .to_owned();
            let client_id = r[client_key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let left = (num(r, "sz")?.unwrap_or_default()
                - num(r, "accFillSz")?.unwrap_or_default())
            .max(Decimal::ZERO);
            let keys: &[&str] = if algo {
                &[
                    "slOrdPx",
                    "tpOrdPx",
                    "orderPx",
                    "slTriggerPx",
                    "tpTriggerPx",
                    "triggerPx",
                ]
            } else {
                &["px"]
            };
            // Order prices (not triggers): none positive = market priced
            // (`-1` on an algo leg, `px` empty on a regular order).
            let order_keys = if algo { &keys[..3] } else { keys };
            let mut market = true;
            for k in order_keys {
                if num(r, k)?.is_some_and(|p| p > Decimal::ZERO) {
                    market = false;
                    break;
                }
            }
            // OKX sizes a spot market buy in the quote unless `tgtCcy` says
            // `base_ccy` (docs, Place order: "default is quote_ccy for buy,
            // base_ccy for sell"); our own say it, a foreign order may not.
            let in_quote = match r["tgtCcy"].as_str() {
                Some("quote_ccy") => true,
                Some("base_ccy") => false,
                _ => market && side == Side::Buy,
            };
            let (qty, budget) = if in_quote {
                (Decimal::ZERO, Some(left))
            } else {
                (left, None)
            };
            let mut price = None;
            for k in keys {
                if let Some(p) = num(r, k)?.filter(|p| *p > Decimal::ZERO) {
                    price = Some(p);
                    break;
                }
            }
            Ok(OpenOkxOrder {
                base: base.to_owned(),
                quote: quote.to_owned(),
                venue_id,
                client_id,
                side,
                qty,
                price,
                budget,
            })
        })
        .collect()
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
            cap: None,
            stop_ids: HashSet::new(),
            heartbeat: None,
        })
    }

    /// Tags regular orders with the run tag (the [`OkxCountdown`]'s) and
    /// keeps `heartbeat` (already armed) alive with the broker: each
    /// submit and settle tells it the engine is making progress.
    pub fn with_heartbeat(mut self, heartbeat: crate::cancel_after::Heartbeat) -> Self {
        self.heartbeat = Some(heartbeat);
        self
    }

    fn beat(&self) {
        if let Some(h) = &self.heartbeat {
            h.beat();
        }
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

    /// Refuses an order that would take the account's holdings past `cap`
    /// (`[limits] account_max`): before each buy, every currency's
    /// `cashBal` (`/api/v5/account/balance`) + what every other open order
    /// could bring in (`account_orders`; both read again when older than
    /// the cap's max age) valued at last close + our working buys + this
    /// one.
    /// See [`crate::account_cap`].
    pub fn with_account_cap(mut self, cap: crate::account_cap::AccountCap) -> Self {
        self.cap = Some(cap);
        self
    }

    /// `[limits] account_max` on one order: only an order that could open
    /// or grow a position is checked.
    async fn check_cap(&mut self, inst: &Instrument, order: &Order) -> Result<(), ExchangeError> {
        let held = self.position(&order.instrument).qty();
        if self.cap.is_none() || !crate::exposure::opens(inst, held, order) {
            return Ok(());
        }
        let due = self.cap.as_ref().filter(|c| c.due());
        if let Some(started) = due.map(crate::account_cap::AccountCap::begin_read) {
            let read = match super::reconcile::all_cash_balances(&self.client).await {
                Ok(b) => account_orders(&self.client).await.map(|o| (b, o)),
                Err(e) => Err(e),
            };
            let own: HashSet<String> = self
                .open
                .iter()
                .flat_map(|o| {
                    let ids = [o.venue_id, o.algo_id].into_iter().flatten();
                    ids.map(|i| i.to_string())
                        .chain([o.client_id.clone()])
                        .collect::<Vec<_>>()
                })
                .collect();
            if let Some(cap) = self.cap.as_mut() {
                let read = read.map(|(b, orders)| crate::account_cap::AccountRead {
                    held: cap
                        .spot_holdings(b.iter().map(|(a, q)| (a.as_str(), *q)), &self.instruments),
                    orders: orders
                        .into_iter()
                        .map(|o| crate::account_cap::VenueOrder {
                            adds: cap.spot_order(
                                crate::account_cap::SpotOrder {
                                    base: &o.base,
                                    quote: &o.quote,
                                    side: o.side,
                                    qty: o.qty,
                                    price: o.price,
                                    budget: o.budget,
                                },
                                &self.instruments,
                            ),
                            venue_id: o.venue_id,
                            client_id: o.client_id,
                        })
                        .collect(),
                });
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
        let client_id = if is_stop(order) {
            stop_client_id(&self.run_tag, &order.id)
        } else {
            client_id(&self.run_tag, &order.id)
        };
        match self.cap.as_mut() {
            Some(cap) => {
                cap.check(inst, held, order, Some(&client_id), working)
                    .await
            }
            None => Ok(()),
        }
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

    /// A stop not yet triggered: reads its algo order. `Some(done)` while
    /// there is no order to poll (`done`: it ended untriggered, row
    /// closed); `None` once there is one (`venue_id` set).
    async fn poll_algo(&mut self, idx: usize) -> Result<Option<bool>, ExchangeError> {
        let Some(algo_id) = self.open[idx]
            .algo_id
            .filter(|_| self.open[idx].venue_id.is_none())
        else {
            return Ok(None);
        };
        match algo_state(&self.client, ("algoId", algo_id.to_string())).await? {
            AlgoState::Working => Ok(Some(false)),
            AlgoState::Triggered(id) => {
                self.open[idx].venue_id = Some(id);
                Ok(None)
            }
            AlgoState::Ended { fail_code } => {
                if let Some(code) = fail_code {
                    tracing::warn!(
                        client_order_id = %self.open[idx].client_id,
                        fail_code = %code,
                        "OKX stop triggered but its order failed; ended unfilled"
                    );
                }
                self.books.mark_closed(&self.open[idx].client_id).await?;
                Ok(Some(true))
            }
        }
    }

    async fn poll(&mut self, idx: usize) -> Result<(Vec<Fill>, Polled), ExchangeError> {
        if let Some(done) = self.poll_algo(idx).await? {
            return Ok((
                Vec::new(),
                if done { Polled::Done } else { Polled::Working },
            ));
        }
        let (inst, venue_id) = {
            let o = &self.open[idx];
            let inst = self
                .instruments
                .get(&o.order.instrument)
                .ok_or_else(|| ExchangeError::UnknownInstrument(o.order.instrument.clone()))?
                .clone();
            let id = o
                .venue_id
                .ok_or_else(|| ExchangeError::Decode("order without an OKX id".into()))?;
            (inst, id)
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

/// What `GET /api/v5/trade/order-algo` says about a stop.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AlgoState {
    /// `live` or `pause`: not triggered.
    Working,
    /// `effective` (or `partially_effective`): triggered; the `ordId` of
    /// the order it placed.
    Triggered(i64),
    /// `canceled`, or `order_failed` / `partially_failed` with OKX's
    /// `failCode`: nothing was or will be placed.
    Ended { fail_code: Option<String> },
}

/// Reads an algo order by `algoId` or `algoClOrdId` (`by`).
pub(super) async fn algo_state(
    client: &OkxSignedClient,
    by: (&str, String),
) -> Result<AlgoState, ExchangeError> {
    let data = client.get("/api/v5/trade/order-algo", &[by]).await?;
    parse_algo(&data)
}

/// Parses an algo order details `data` (module docs). The placed order is
/// the first of `ordIdList`, else `ordId` (which the docs mark for
/// deprecation).
pub(super) fn parse_algo(data: &Value) -> Result<AlgoState, ExchangeError> {
    let o = data
        .as_array()
        .and_then(|a| a.first())
        .ok_or_else(|| ExchangeError::Decode("algo order details: no order".into()))?;
    match o["state"].as_str() {
        Some("live" | "pause") => Ok(AlgoState::Working),
        Some("effective" | "partially_effective") => {
            let listed = o["ordIdList"]
                .as_array()
                .and_then(|l| l.iter().filter_map(Value::as_str).find(|s| !s.is_empty()));
            let id = listed
                .or_else(|| o["ordId"].as_str().filter(|s| !s.is_empty()))
                .ok_or_else(|| {
                    ExchangeError::Decode("triggered algo order without ordId".into())
                })?;
            id.parse()
                .map(AlgoState::Triggered)
                .map_err(|_| ExchangeError::Decode("algo order ordId".into()))
        }
        Some("canceled") => Ok(AlgoState::Ended { fail_code: None }),
        Some("order_failed" | "partially_failed") => Ok(AlgoState::Ended {
            fail_code: o["failCode"]
                .as_str()
                .filter(|c| !c.is_empty() && *c != "0")
                .map(str::to_owned),
        }),
        other => Err(ExchangeError::Decode(format!(
            "algo order details: state {other:?}"
        ))),
    }
}

/// `algoId` of an algo order entry, as the journal's integer.
pub(super) fn algo_id(o: &Value) -> Result<i64, ExchangeError> {
    o["algoId"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ExchangeError::Decode("algoId".into()))
}

/// Cancels algo order `algo_id` on `inst` (`POST /trade/cancel-algos`
/// takes a list; one entry here).
pub(super) async fn cancel_algo(
    client: &OkxSignedClient,
    inst: &Instrument,
    algo_id: i64,
) -> Result<(), ExchangeError> {
    client
        .post_one(
            "/api/v5/trade/cancel-algos",
            &json!([{ "instId": inst_id(inst), "algoId": algo_id.to_string() }]),
        )
        .await
        .map(|_| ())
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
            return Err(ExchangeError::Rejected("stops go through algo_body"));
        }
    }
    Ok(b)
}

/// The `POST /api/v5/trade/order-algo` body for stop `o` (module docs), or
/// a local refusal of what OKX's conditional order can't carry.
pub(super) fn algo_body(
    o: &Order,
    inst: &Instrument,
    client_id: &str,
) -> Result<Value, ExchangeError> {
    let Size::Base(q) = o.size else {
        return Err(ExchangeError::Rejected(
            "an OKX stop order is sized in base units",
        ));
    };
    let mut b = json!({
        "instId": inst_id(inst),
        "tdMode": "cash",
        "side": match o.side { Side::Buy => "buy", Side::Sell => "sell" },
        "ordType": "conditional",
        "sz": text(q.get()),
        "algoClOrdId": client_id,
        "slTriggerPxType": "last",
    });
    match o.kind {
        OrderKind::StopMarket { stop } => {
            b["slTriggerPx"] = json!(text(stop.get()));
            b["slOrdPx"] = json!("-1");
            if o.side == Side::Buy {
                b["tgtCcy"] = json!("base_ccy");
            }
        }
        OrderKind::StopLimit { stop, limit, tif } => {
            if tif != TimeInForce::Gtc {
                return Err(ExchangeError::Rejected(
                    "an OKX stop-limit rests as a GTC limit (no IOC/FOK)",
                ));
            }
            b["slTriggerPx"] = json!(text(stop.get()));
            b["slOrdPx"] = json!(text(limit.get()));
        }
        OrderKind::Market | OrderKind::Limit { .. } => {
            return Err(ExchangeError::Rejected("only stops go through algo_body"));
        }
    }
    Ok(b)
}

/// OKX's dead-man's switch ([`crate::cancel_after`]): `POST
/// /api/v5/trade/cancel-all-after` with `timeOut` in seconds (0 or 10–120;
/// 0 turns it off) and `tag` (docs, Trade, "Cancel All After", read
/// 2026-12-27; 1 request per second per user ID + tag; the reply's
/// `triggerTime` is 0 when off).
///
/// Tag level, never account level: without `tag` the timer would cancel
/// every pending order of the (sub-)account, other bots' and the owner's
/// included, and one timer per account would let a second bot keep a dead
/// one's orders alive (or turn its timer off). With `tag` only orders
/// placed with that tag are cancelled; OKX runs at most 20 live tag
/// timers per sub-account (51071 past that; fired or turned-off ones
/// don't count). The docs don't say whether the account-level timer
/// cancels algo orders; ours carry no tag, so this one can't reach them.
/// Not checked against OKX (no usable demo account): canned replies only.
pub struct OkxCountdown {
    client: OkxSignedClient,
    tag: String,
}

impl OkxCountdown {
    /// The timer on orders tagged `tag` (the run tag: lowercase letters
    /// and digits, ≤ 16 as OKX's tag allows).
    pub fn new(client: OkxSignedClient, tag: String) -> Self {
        Self { client, tag }
    }

    async fn set(&self, secs: u64) -> Result<(), ExchangeError> {
        let reply = self
            .client
            .post_one(
                "/api/v5/trade/cancel-all-after",
                &json!({ "timeOut": secs.to_string(), "tag": self.tag }),
            )
            .await?;
        let armed = reply["triggerTime"].as_str().is_some_and(|t| t != "0");
        if armed == (secs > 0) && reply["tag"].as_str() == Some(self.tag.as_str()) {
            Ok(())
        } else {
            Err(ExchangeError::Decode(format!(
                "cancel-all-after answered {reply}"
            )))
        }
    }
}

#[async_trait]
impl crate::cancel_after::Countdown for OkxCountdown {
    async fn arm(&self, timeout: Duration) -> Result<(), ExchangeError> {
        self.set(timeout.as_secs()).await
    }

    async fn disarm(&self) -> Result<(), ExchangeError> {
        self.set(0).await
    }
}

#[async_trait]
impl Broker for OkxBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        self.beat();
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
        self.check_cap(&inst, &order).await?;
        let stop = is_stop(&order);
        let client_id = if stop {
            stop_client_id(&self.run_tag, &order.id)
        } else {
            client_id(&self.run_tag, &order.id)
        };
        if client_id.len() > CLIENT_ID_MAX {
            return Err(ExchangeError::Rejected(
                "client order id longer than 32 chars",
            ));
        }
        let (path, body) = if stop {
            (
                "/api/v5/trade/order-algo",
                algo_body(&order, &inst, &client_id)?,
            )
        } else {
            let mut body = order_body(&order, &inst, &client_id)?;
            // Covered by this run's cancel-after timer; stops never are.
            if self.heartbeat.is_some() {
                body["tag"] = json!(self.run_tag);
            }
            ("/api/v5/trade/order", body)
        };
        // Journal first: if the request reaches OKX and the reply is lost,
        // the pending row is how a restart finds the order.
        self.books
            .insert_pending(&client_id, &order.instrument, order.side, order.created_at)
            .await?;
        let ack = match self.client.post_one(path, &body).await {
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
        // A stop's row holds its algoId; its client id says so.
        let ack_id = if stop {
            algo_id(&ack)?
        } else {
            venue_id(&ack)?
        };
        self.books.mark_open(&client_id, ack_id).await?;
        let id = order.id.clone();
        if stop {
            self.stop_ids.insert(id.clone());
        }
        self.open.push(LiveOrder {
            order,
            client_id,
            venue_id: (!stop).then_some(ack_id),
            algo_id: stop.then_some(ack_id),
            cancelling: false,
            seen_trades: HashSet::new(),
            seen_qty: Qty::ZERO,
        });
        Ok(id)
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        let idx = self
            .open
            .iter()
            .position(|o| o.order.id == id && !o.cancelling)
            .ok_or_else(|| ExchangeError::UnknownOrder(id.clone()))?;
        let inst = self
            .instruments
            .get(&self.open[idx].order.instrument)
            .ok_or_else(|| {
                ExchangeError::UnknownInstrument(self.open[idx].order.instrument.clone())
            })?
            .clone();
        if let (None, Some(algo_id)) = (self.open[idx].venue_id, self.open[idx].algo_id) {
            match cancel_algo(&self.client, &inst, algo_id).await {
                Ok(()) => {
                    self.open[idx].cancelling = true;
                    return Ok(());
                }
                // It may have triggered meanwhile (51416): then cancel the
                // order it placed; if it hasn't, the refusal stands.
                Err(e @ ExchangeError::Venue { .. }) => {
                    if self.poll_algo(idx).await?.is_some() {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let venue_id = self.open[idx]
            .venue_id
            .ok_or_else(|| ExchangeError::Decode("order without an OKX id".into()))?;
        self.client
            .post_one(
                "/api/v5/trade/cancel-order",
                &json!({ "instId": inst_id(&inst), "ordId": venue_id.to_string() }),
            )
            .await?;
        // Accepted is not cancelled (docs): polled until OKX says ended.
        self.open[idx].cancelling = true;
        Ok(())
    }

    async fn settle(&mut self, event: &MarketEvent) -> Result<Vec<Fill>, ExchangeError> {
        self.beat();
        if let Some(cap) = self.cap.as_mut() {
            cap.observe(event);
        }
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
        if let Some(cap) = self.cap.as_mut() {
            cap.sync(self.open.iter().map(|o| &o.order.id)).await;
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

    /// The `clOrdId` sent ([`client_id`]), or a stop's `algoClOrdId`
    /// ([`stop_client_id`]).
    fn client_order_id(&self, id: &OrderId) -> String {
        if self.stop_ids.contains(id) {
            stop_client_id(&self.run_tag, id)
        } else {
            client_id(&self.run_tag, id)
        }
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
        // A stop sell is a sell too: beyond the holding, refused.
        let stop_sell = order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopMarket {
                stop: Price::new(dec!(1)),
            },
        );
        assert!(b.submit(stop_sell).await.unwrap_err().is_order_rejection());
        // OKX's conditional order has no IOC: refused before sending.
        let ioc = order(
            "o-3",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopLimit {
                stop: Price::new(dec!(2)),
                limit: Price::new(dec!(3)),
                tif: TimeInForce::Ioc,
            },
        );
        assert!(b.submit(ioc).await.unwrap_err().is_order_rejection());
        assert!(t.sent().is_empty());
    }

    fn stop_market(id: &str, side: Side, qty: Decimal, stop: Decimal) -> Order {
        order(
            id,
            side,
            Size::Base(Qty::new(qty)),
            OrderKind::StopMarket {
                stop: Price::new(stop),
            },
        )
    }

    /// One algo order details entry as OKX writes it (the docs' example,
    /// cut to the fields read).
    pub(crate) fn algo_row(algo: &str, state: &str, ord_ids: &[&str], fail: &str) -> String {
        let list: Vec<String> = ord_ids.iter().map(|o| format!("\"{o}\"")).collect();
        format!(
            r#"[{{"algoId":"{algo}","algoClOrdId":"tbrunSo1","instId":"BTC-USDT","instType":"SPOT","ordType":"conditional","state":"{state}","ordIdList":[{}],"ordId":"{}","failCode":"{fail}","sz":"0.5","side":"buy"}}]"#,
            list.join(","),
            ord_ids.first().copied().unwrap_or("")
        )
    }

    /// A stop's client id carries `S` after the run tag; ids without it,
    /// other prefixes, and recovered ids aren't stops.
    #[test]
    fn stop_client_ids_are_marked() {
        let tag = crate::binance::run_tag(1_700_000_000_000);
        let id = OrderId::new("o-12").unwrap();
        let s = stop_client_id(&tag, &id);
        assert_eq!(s, format!("{tag}So12"));
        assert!(s.len() <= CLIENT_ID_MAX && s.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(is_stop_client_id(&s));
        assert!(!is_stop_client_id(&client_id(&tag, &id)));
        assert!(!is_stop_client_id("manualSo1"));
        assert!(!is_stop_client_id("tbold-o-3"));
        let recovered = OrderId::new("tbabcSo3").unwrap();
        assert_eq!(stop_client_id(&tag, &recovered), "tbabcSo3");
    }

    /// Stop bodies (docs, Place algo order): conditional, stop-loss leg
    /// only, last price; a market buy says base_ccy (OKX's market-buy
    /// default is the quote); a stop-limit carries its limit as slOrdPx.
    #[test]
    fn algo_bodies_follow_the_docs() {
        let i = btcusdt();
        let buy = stop_market("o-1", Side::Buy, dec!(0.50), dec!(101.50));
        assert_eq!(
            algo_body(&buy, &i, "tbrunSo1").unwrap(),
            json!({"instId":"BTC-USDT","tdMode":"cash","side":"buy","ordType":"conditional",
                   "sz":"0.5","algoClOrdId":"tbrunSo1","slTriggerPxType":"last",
                   "slTriggerPx":"101.5","slOrdPx":"-1","tgtCcy":"base_ccy"})
        );
        let sell = stop_market("o-2", Side::Sell, dec!(1), dec!(90));
        let b = algo_body(&sell, &i, "x").unwrap();
        assert_eq!(
            (b["side"].as_str(), b["slOrdPx"].as_str()),
            (Some("sell"), Some("-1"))
        );
        assert!(b.get("tgtCcy").is_none(), "base is a sell's default");
        let limit = order(
            "o-3",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopLimit {
                stop: Price::new(dec!(90)),
                limit: Price::new(dec!(89.9)),
                tif: TimeInForce::Gtc,
            },
        );
        let b = algo_body(&limit, &i, "x").unwrap();
        assert_eq!(
            (b["slTriggerPx"].as_str(), b["slOrdPx"].as_str()),
            (Some("90"), Some("89.9"))
        );
        assert!(
            algo_body(
                &order(
                    "o-4",
                    Side::Buy,
                    Size::Base(Qty::new(dec!(1))),
                    OrderKind::Market
                ),
                &i,
                "x"
            )
            .is_err()
        );
    }

    /// Algo states: live/pause working, effective → the placed order
    /// (ordIdList first, else ordId), canceled / order_failed ended.
    #[test]
    fn algo_states_parse() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(
            parse_algo(&v(&algo_row("9", "live", &[], "0"))).unwrap(),
            AlgoState::Working
        );
        assert_eq!(
            parse_algo(&v(&algo_row("9", "pause", &[], ""))).unwrap(),
            AlgoState::Working
        );
        assert_eq!(
            parse_algo(&v(&algo_row("9", "effective", &["77"], ""))).unwrap(),
            AlgoState::Triggered(77)
        );
        let only_ord_id = r#"[{"algoId":"9","state":"effective","ordIdList":[],"ordId":"78"}]"#;
        assert_eq!(
            parse_algo(&v(only_ord_id)).unwrap(),
            AlgoState::Triggered(78)
        );
        assert_eq!(
            parse_algo(&v(&algo_row("9", "canceled", &[], ""))).unwrap(),
            AlgoState::Ended { fail_code: None }
        );
        assert_eq!(
            parse_algo(&v(&algo_row("9", "order_failed", &[], "51008"))).unwrap(),
            AlgoState::Ended {
                fail_code: Some("51008".into())
            }
        );
        assert!(parse_algo(&v(&algo_row("9", "effective", &[], ""))).is_err());
        assert!(parse_algo(&v(&algo_row("9", "mystery", &[], ""))).is_err());
    }

    /// Stop buy round trip: placed as an algo order, journaled under its
    /// `S` client id with the algoId; untriggered → one algo read, no
    /// fill; triggered → the order it placed (77) polled like any other,
    /// its fill booked (0.5 − 0.0005 fee = 0.4995 BTC), row closed.
    #[tokio::test]
    async fn stop_buy_round_trip() {
        let (mut b, t, db) = broker().await;
        t.ok(r#"[{"algoId":"9","algoClOrdId":"tbrunSo1","sCode":"0","sMsg":""}]"#);
        let id = b
            .submit(stop_market("o-1", Side::Buy, dec!(0.5), dec!(101)))
            .await
            .unwrap();
        assert_eq!(t.sent()[0].path, "/api/v5/trade/order-algo");
        assert_eq!(body(&t, 0)["algoClOrdId"], "tbrunSo1");
        assert_eq!(b.client_order_id(&id), "tbrunSo1");
        let row = &db.store.unfinished_orders().await.unwrap()[0];
        assert_eq!(
            (row.client_order_id.as_str(), row.venue_order_id),
            ("tbrunSo1", Some(9))
        );

        t.ok(&algo_row("9", "live", &[], "0"));
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert_eq!(t.paths()[1], "/api/v5/trade/order-algo?algoId=9");
        assert_eq!(t.sent().len(), 2, "untriggered: the algo read only");
        assert_eq!(b.open_orders().len(), 1);

        t.ok(&algo_row("9", "effective", &["77"], ""));
        t.ok(&order_row("77", "filled", "0.5"));
        t.ok(&format!(
            "[{}]",
            fill_row("31", "77", "buy", "101.2", "0.5", "-0.0005", "BTC")
        ));
        let fills = b.settle(&any_event()).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].order_id, id);
        assert_eq!(fills[0].price, Price::new(dec!(101.2)));
        assert_eq!(t.paths()[3], "/api/v5/trade/order?instId=BTC-USDT&ordId=77");
        assert_eq!(b.position(&btcusdt().id).qty(), Qty::new(dec!(0.4995)));
        assert!(b.open_orders().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        let n = t.sent().len();
        b.settle(&any_event()).await.unwrap();
        assert_eq!(t.sent().len(), n, "nothing working, nothing asked");
    }

    /// An untriggered stop is cancelled through cancel-algos (a list) and
    /// read until OKX says canceled; a failed trigger (51008) ends it too.
    #[tokio::test]
    async fn untriggered_stop_cancel_and_failure() {
        let (mut b, t, db) = broker().await;
        t.ok(r#"[{"algoId":"9","sCode":"0"}]"#);
        let id = b
            .submit(stop_market("o-1", Side::Buy, dec!(0.5), dec!(101)))
            .await
            .unwrap();
        t.ok(r#"[{"algoId":"9","sCode":"0"}]"#);
        b.cancel(id.clone()).await.unwrap();
        assert_eq!(t.sent()[1].path, "/api/v5/trade/cancel-algos");
        assert_eq!(body(&t, 1), json!([{"instId":"BTC-USDT","algoId":"9"}]));
        assert_eq!(b.cancelling_orders().len(), 1);
        assert!(b.cancel(id).await.is_err(), "never cancelled twice");
        t.ok(&algo_row("9", "canceled", &[], ""));
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert!(b.cancelling_orders().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());

        t.ok(r#"[{"algoId":"10","sCode":"0"}]"#);
        b.submit(stop_market("o-2", Side::Buy, dec!(0.5), dec!(101)))
            .await
            .unwrap();
        t.ok(&algo_row("10", "order_failed", &[], "51008"));
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert!(b.open_orders().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// A cancel racing the trigger: cancel-algos refused (51416), the algo
    /// read shows the order it placed, and that order is cancelled.
    #[tokio::test]
    async fn cancel_after_the_trigger_cancels_the_placed_order() {
        let (mut b, t, _db) = broker().await;
        t.ok(r#"[{"algoId":"9","sCode":"0"}]"#);
        let id = b
            .submit(stop_market("o-1", Side::Buy, dec!(0.5), dec!(101)))
            .await
            .unwrap();
        t.reply(
            200,
            r#"{"code":"1","msg":"","data":[{"algoId":"9","sCode":"51416","sMsg":"Order has been triggered and can't be canceled"}]}"#,
        );
        t.ok(&algo_row("9", "effective", &["77"], ""));
        t.ok(r#"[{"ordId":"77","sCode":"0"}]"#);
        b.cancel(id).await.unwrap();
        assert_eq!(t.sent()[3].path, "/api/v5/trade/cancel-order");
        assert_eq!(body(&t, 3), json!({"instId":"BTC-USDT","ordId":"77"}));
        assert_eq!(b.cancelling_orders().len(), 1);
        // Polled as the placed order from here on.
        t.ok(&order_row("77", "canceled", "0"));
        t.ok("[]");
        b.settle(&any_event()).await.unwrap();
        assert_eq!(t.paths()[4], "/api/v5/trade/order?instId=BTC-USDT&ordId=77");
        assert!(b.cancelling_orders().is_empty());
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

    /// Arm: `{"timeOut":"60","tag":"tbrun"}`, OKX answers a trigger time;
    /// disarm: `"0"`, trigger time 0. A reply saying the opposite of what
    /// was asked, or another tag, is an error; 51071 (20 tag timers live)
    /// is OKX's refusal, passed on.
    #[tokio::test]
    async fn countdown_arms_a_tag_level_timer() {
        use crate::cancel_after::Countdown;
        let t = FakeOkx::default();
        let c = OkxCountdown::new(client(&t), "tbrun".into());
        t.ok(r#"[{"triggerTime":"1607418597","tag":"tbrun","ts":"1607418537"}]"#);
        c.arm(Duration::from_secs(60)).await.unwrap();
        t.ok(r#"[{"triggerTime":"0","tag":"tbrun","ts":"1607418540"}]"#);
        c.disarm().await.unwrap();
        let sent = t.sent();
        assert!(
            sent.iter()
                .all(|r| r.method == crate::binance::signed::Method::Post
                    && r.path == "/api/v5/trade/cancel-all-after")
        );
        assert_eq!(body(&t, 0), json!({"timeOut": "60", "tag": "tbrun"}));
        assert_eq!(body(&t, 1), json!({"timeOut": "0", "tag": "tbrun"}));

        t.ok(r#"[{"triggerTime":"0","tag":"tbrun","ts":"1607418540"}]"#);
        assert!(matches!(
            c.arm(Duration::from_secs(60)).await,
            Err(ExchangeError::Decode(_))
        ));
        t.ok(r#"[{"triggerTime":"1607418597","tag":"","ts":"1607418537"}]"#);
        assert!(matches!(
            c.arm(Duration::from_secs(60)).await,
            Err(ExchangeError::Decode(_))
        ));
        t.reply(
            200,
            r#"{"code":"51071","msg":"The maximum limit of tag-level cancel all after timers has been reached.","data":[]}"#,
        );
        assert!(matches!(
            c.arm(Duration::from_secs(60)).await,
            Err(ExchangeError::Venue { code: 51071, .. })
        ));
    }

    /// With the switch on, regular orders carry the run tag (the timer's)
    /// and stops don't, so OKX's timer can't cancel a stop; without it,
    /// no tag at all.
    #[tokio::test]
    async fn only_regular_orders_are_tagged_for_the_timer() {
        let (b, t, _db) = broker().await;
        let rec = Arc::new(crate::cancel_after::tests::Recorder::default());
        let hb = crate::cancel_after::Heartbeat::start(
            rec,
            crate::cancel_after::Switch {
                timeout: Duration::from_secs(60),
                quiet_limit: Duration::from_secs(600),
            },
        )
        .await
        .unwrap();
        let mut b = b.with_heartbeat(hb);
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        let limit = OrderKind::Limit {
            price: Price::new(dec!(100)),
            tif: TimeInForce::Gtc,
        };
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            limit,
        ))
        .await
        .unwrap();
        t.ok(r#"[{"algoId":"9","sCode":"0"}]"#);
        b.submit(stop_market("o-2", Side::Buy, dec!(0.5), dec!(101)))
            .await
            .unwrap();
        assert_eq!(body(&t, 0)["tag"], "tbrun");
        assert_eq!(t.sent()[1].path, "/api/v5/trade/order-algo");
        assert!(body(&t, 1).get("tag").is_none());

        let (mut plain, t, _db) = broker().await;
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        plain
            .submit(order(
                "o-1",
                Side::Buy,
                Size::Base(Qty::new(dec!(1))),
                limit,
            ))
            .await
            .unwrap();
        assert!(body(&t, 0).get("tag").is_none());
    }

    /// An order OKX cancelled on its own (the cancel-after timer) ends as
    /// an expiry: no fill, out of `open_orders`, journal row closed.
    #[tokio::test]
    async fn an_order_okx_cancelled_ends_like_an_expiry() {
        let (mut b, t, db) = broker().await;
        t.ok(r#"[{"ordId":"5","sCode":"0"}]"#);
        let limit = OrderKind::Limit {
            price: Price::new(dec!(100)),
            tif: TimeInForce::Gtc,
        };
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            limit,
        ))
        .await
        .unwrap();
        t.ok(&order_row("5", "canceled", "0"));
        t.ok("[]");
        assert!(b.settle(&any_event()).await.unwrap().is_empty());
        assert!(b.open_orders().is_empty() && b.cancelling_orders().is_empty());
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Cap 1 000 USDT, close 100. OKX holds 4 BTC (400), 7 OKB (no pair:
    /// 0) and 9 000 USDT: a 600 buy reaches 1 000 exactly and is sent; a
    /// 1 USDT buy after it is refused (400 + working 600 + 1 > 1 000) with
    /// only the balance read sent. A failed read refuses.
    #[tokio::test]
    async fn the_account_cap_refuses_past_it_and_fails_closed() {
        use crate::account_cap::{AccountCap, OVER_CAP, READ_FAILED, tests::refused};
        let (b, t, _db) = broker().await;
        let cap = AccountCap::new(Notional::new(dec!(1000)), &[btcusdt()])
            .unwrap()
            .with_max_age(Duration::ZERO);
        let mut b = b.with_account_cap(cap);
        b.settle(&crate::account_cap::tests::candle(&btcusdt(), dec!(100)))
            .await
            .unwrap();
        let balance = r#"[{"details":[{"ccy":"BTC","cashBal":"4"},{"ccy":"OKB","cashBal":"7"},{"ccy":"USDT","cashBal":"9000"}]}]"#;
        let buy = |id: &str, q| {
            order(
                id,
                Side::Buy,
                Size::Quote(Notional::new(q)),
                OrderKind::Market,
            )
        };
        t.ok(balance);
        t.ok("[]");
        t.ok("[]");
        t.ok("[]");
        t.ok(r#"[{"ordId":"5","clOrdId":"tbruno1","sCode":"0","sMsg":""}]"#);
        b.submit(buy("o-1", dec!(600))).await.unwrap();
        let before = t.paths().len();
        t.ok(balance);
        t.ok("[]");
        t.ok("[]");
        t.ok("[]");
        assert_eq!(refused(b.submit(buy("o-2", dec!(1))).await), Some(OVER_CAP));
        assert_eq!(
            t.paths()[before..],
            [
                "/api/v5/account/balance",
                "/api/v5/trade/orders-pending?instType=SPOT&limit=100",
                "/api/v5/trade/orders-algo-pending?ordType=conditional,oco&instType=SPOT&limit=100",
                "/api/v5/trade/orders-algo-pending?ordType=trigger&instType=SPOT&limit=100",
            ]
            .map(str::to_owned)
        );
        t.reply(503, "unavailable");
        assert_eq!(
            refused(b.submit(buy("o-3", dec!(1))).await),
            Some(READ_FAILED)
        );
    }

    /// Cap 1 400 USDT, close 100, OKX holds 4 BTC (400); our 600 buy
    /// (ordId 5) works. Open on the account then: ours (skipped), an
    /// ETH-BTC buy of 10 with 4 filled (6 ETH: no ETH pair, 0), a BTC-USDT
    /// buy of 2 with 0.5 filled (1.5 BTC = 150), an ETH-BTC sell of 3 at
    /// 0.05 (0.15 BTC = 15), a stop buying 1 BTC at market (100), a
    /// stop buying 50 USDT worth (quote-sized: 50). 400 + 150 + 15 + 100 +
    /// 50 + our 600 = 1 315: an 85 buy fits exactly, 0.01 more doesn't.
    #[tokio::test]
    async fn the_account_cap_counts_every_open_order_on_the_account() {
        use crate::account_cap::{AccountCap, OVER_CAP, tests::refused};
        let (b, t, _db) = broker().await;
        let cap = AccountCap::new(Notional::new(dec!(1400)), &[btcusdt()])
            .unwrap()
            .with_max_age(Duration::ZERO);
        let mut b = b.with_account_cap(cap);
        b.settle(&crate::account_cap::tests::candle(&btcusdt(), dec!(100)))
            .await
            .unwrap();
        let balance =
            r#"[{"details":[{"ccy":"BTC","cashBal":"4"},{"ccy":"USDT","cashBal":"9000"}]}]"#;
        let buy = |id: &str, q| {
            order(
                id,
                Side::Buy,
                Size::Quote(Notional::new(q)),
                OrderKind::Market,
            )
        };
        t.ok(balance);
        t.ok("[]");
        t.ok("[]");
        t.ok("[]");
        t.ok(r#"[{"ordId":"5","clOrdId":"tbruno1","sCode":"0","sMsg":""}]"#);
        b.submit(buy("o-1", dec!(600))).await.unwrap();
        let pending = r#"[
            {"instId":"BTC-USDT","ordId":"5","clOrdId":"tbruno1","side":"buy","sz":"600","accFillSz":"0","px":"","tgtCcy":"quote_ccy"},
            {"instId":"ETH-BTC","ordId":"60","clOrdId":"","side":"buy","sz":"10","accFillSz":"4","px":"0.03","tgtCcy":""},
            {"instId":"BTC-USDT","ordId":"61","clOrdId":"app1","side":"buy","sz":"2","accFillSz":"0.5","px":"95","tgtCcy":""},
            {"instId":"ETH-BTC","ordId":"62","clOrdId":"","side":"sell","sz":"3","accFillSz":"0","px":"0.05","tgtCcy":""}
        ]"#;
        let algos = r#"[
            {"instId":"BTC-USDT","algoId":"70","algoClOrdId":"","side":"buy","sz":"1","slTriggerPx":"90","slOrdPx":"-1","tgtCcy":"base_ccy"},
            {"instId":"BTC-USDT","algoId":"71","algoClOrdId":"","side":"buy","sz":"50","slTriggerPx":"110","slOrdPx":"-1","tgtCcy":"quote_ccy"}
        ]"#;
        t.ok(balance);
        t.ok(pending);
        t.ok(algos);
        t.ok("[]");
        t.ok(r#"[{"ordId":"6","clOrdId":"tbruno2","sCode":"0","sMsg":""}]"#);
        b.submit(buy("o-2", dec!(85))).await.unwrap();
        t.ok(balance);
        t.ok(pending);
        t.ok(algos);
        t.ok("[]");
        assert_eq!(
            refused(b.submit(buy("o-3", dec!(0.01))).await),
            Some(OVER_CAP)
        );
    }

    /// Foreign buys without `tgtCcy`: a market buy (`px` empty) of `sz`
    /// 600 and a stop-market buy algo (`slOrdPx` −1) of `sz` 50 are quote
    /// budgets (OKX's default for a market buy), 600 and 50 USDT, not 600
    /// and 50 BTC; a limit buy and a market sell stay in base.
    #[test]
    fn a_market_buy_without_tgt_ccy_is_a_quote_budget() {
        let rows: Vec<Value> = serde_json::from_str(
            r#"[
            {"instId":"BTC-USDT","ordId":"1","clOrdId":"","side":"buy","ordType":"market","sz":"600","accFillSz":"0","px":""},
            {"instId":"BTC-USDT","ordId":"2","clOrdId":"","side":"buy","ordType":"limit","sz":"2","accFillSz":"0","px":"95","tgtCcy":""},
            {"instId":"BTC-USDT","ordId":"3","clOrdId":"","side":"sell","ordType":"market","sz":"1.5","accFillSz":"0","px":"","tgtCcy":""}
        ]"#,
        )
        .unwrap();
        let got: Vec<(Decimal, Option<Decimal>)> = parse_open_orders(&rows, false)
            .unwrap()
            .iter()
            .map(|o| (o.qty, o.budget))
            .collect();
        assert_eq!(
            got,
            [
                (dec!(0), Some(dec!(600))),
                (dec!(2), None),
                (dec!(1.5), None)
            ]
        );
        let algos: Vec<Value> = serde_json::from_str(
            r#"[{"instId":"BTC-USDT","algoId":"7","algoClOrdId":"","side":"buy","sz":"50","slTriggerPx":"110","slOrdPx":"-1","tgtCcy":""}]"#,
        )
        .unwrap();
        let a = &parse_open_orders(&algos, true).unwrap()[0];
        assert_eq!(
            (a.qty, a.budget, a.price),
            (dec!(0), Some(dec!(50)), Some(dec!(110)))
        );
    }

    #[test]
    fn open_orders_read_what_is_left_and_the_first_set_price() {
        let rows: Vec<Value> = serde_json::from_str(
            r#"[{"instId":"ETH-BTC","algoId":"7","algoClOrdId":"x","side":"sell","sz":"3","slTriggerPx":"0.04","slOrdPx":"0.039","tgtCcy":""}]"#,
        )
        .unwrap();
        assert_eq!(
            parse_open_orders(&rows, true).unwrap(),
            [OpenOkxOrder {
                base: "ETH".into(),
                quote: "BTC".into(),
                venue_id: "7".into(),
                client_id: Some("x".into()),
                side: Side::Sell,
                qty: dec!(3),
                price: Some(dec!(0.039)),
                budget: None,
            }]
        );
    }
}
