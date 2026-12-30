//! Orders on Binance USDⓈ-M perpetuals (one-way mode): [`UsdmBroker`],
//! its startup and exit [`reconcile`], and [`UsdmProvider`].
//!
//! The venue is the source of truth for the position. The books (journal,
//! trade log, holdings, same tables as spot: a signed holding needs no
//! schema change) record which orders and fills are this bot's.
//!
//! - **Account setup** ([`prepare`], at startup): one-way position mode is
//!   required (hedge mode refused), and so is single-asset margin
//!   (Multi-Assets mode refused: the paper model and the liquidation
//!   price assume a wallet in the quote asset alone; with other assets as
//!   collateral the venue would liquidate elsewhere); each symbol's margin type and leverage
//!   are set to the run's (`-4046` "no need to change" is fine; Binance
//!   refuses a margin-type change while a position or order is open).
//! - **Orders**: `POST /fapi/v1/order`, `newClientOrderId` = run tag + our
//!   id (as spot), journaled `pending` first. Stops go to the algo-order
//!   service (`POST /fapi/v1/algoOrder`, `CONDITIONAL`, `triggerPrice`,
//!   last-price trigger as the backtest's; `/fapi/v1/order` refuses them
//!   with `-4120` since 2025-12-09): journaled with the `algoId`, polled as
//!   an algo order until its `actualOrderId` appears, then as that order.
//!   Reconcile looks every journal row up as an algo order first (by
//!   client id; `-2013` = not one). A trade of a stop that triggered
//!   between its poll and the bar's alignment is matched to it (its algo
//!   order re-read for `actualOrderId`) and polled as ours, not adopted:
//!   the strategy gets `on_fill` for its stop. A quote budget (`Size::Quote`) has no futures
//!   equivalent: it is converted to base at the last close, lot-rounded
//!   (the paper broker converts at the fill price, a small difference).
//! - **Fills**: each settle polls every working order's status and
//!   `userTrades?orderId=`; a trade becomes a fill once, recorded by its
//!   trade id. Fees are in the margin asset; a fee charged in BNB is an
//!   error (turn off BNB fee burn): its value can't be known exactly.
//! - **Venue's own trades** ([`align`]): every candle, `positionRisk` is
//!   compared with the books. A difference is first looked for in the
//!   account's trades: any not from an order of ours still working
//!   (liquidation, auto-deleverage, a trade placed by hand) is adopted
//!   into the books and reported as a fill (order id `venue-<orderId>`),
//!   so the books follow the venue. One-way mode has one position per
//!   symbol, so the bot needs its symbols to itself. A difference left
//!   with no order of ours working stops the run.
//! - **Funding**: at each `MarketEvent::Funding` the venue's own records
//!   (`/fapi/v1/income`, `FUNDING_FEE`; `tranId` unique within that type
//!   only) since the last read are booked once each into the books
//!   (`Ledger::record_funding`: realized P&L, survives a restart). The
//!   first read reaches 7 days back for a symbol the books held (funding
//!   paid while the bot was down), else starts at the run's start.
//! - **Exit**: working orders are cancelled and their last fills recorded
//!   ([`reconcile`] with [`Phase::Exit`]); the position stays open on
//!   Binance, where it can still be liquidated while the bot is down.

use super::broker::{CLIENT_ID_PREFIX, executed_qty, is_terminal, trade_id};
use super::feed::{ReconnectingFeed, RestKlines, WsConnector};
use super::reconcile::{Orphans, Phase, Reconciled};
use super::signed::{Credentials, Method, ReqwestTransport, SignedClient, SystemClock};
use super::usdm::{self, DEMO_URL, LIVE_URL, TESTNET_URL};
use super::usdm_paper::FundingWatch;
use super::{Network, PublicClient};
use crate::rate_limit::RateLimiter;
use crate::{Books, Broker, ExchangeError, InstrumentQuery, MarketData, Provider};
use async_trait::async_trait;
use bot_core::margin::MarginMode;
use bot_core::{
    AssetClass, Fee, Fill, FillSpec, Instrument, InstrumentId, Liquidity, MarketEvent, Notional,
    Order, OrderId, OrderKind, Position, Price, Qty, Side, Size, TimeInForce, Timestamp,
};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// Binance's limit on `newClientOrderId`.
const CLIENT_ID_MAX: usize = 36;
/// Futures: margin type already as asked.
const NO_NEED_TO_CHANGE_MARGIN: i64 = -4046;
/// The order doesn't exist (never placed, or unknown id).
const NO_SUCH_ORDER: i64 = -2013;
/// Cancel refused, typically because the order just closed.
const CANCEL_REJECTED: i64 = -2011;
/// How far back startup looks for trades the books lack (`userTrades`
/// serves at most 7 days per request).
const STARTUP_LOOKBACK_MS: i64 = 7 * 86_400_000;

/// Futures kline stream of `network` (the `/market` path).
pub fn ws_url(network: Network) -> &'static str {
    match network {
        Network::Live => super::usdm_paper::WS_URL,
        Network::Demo => "wss://demo-fstream.binance.com/market",
        Network::Testnet => "wss://fstream.binancefuture.com/market",
    }
}

/// Futures REST host of `network`.
pub fn rest_url(network: Network) -> &'static str {
    match network {
        Network::Live => LIVE_URL,
        Network::Demo => DEMO_URL,
        Network::Testnet => TESTNET_URL,
    }
}

/// One symbol's leverage and margin mode, as the run sets them on Binance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolMargin {
    pub leverage: u32,
    pub mode: MarginMode,
}

/// Sets the account up for this run: one-way mode and single-asset margin
/// (checked, never switched: that would touch positions of other
/// software), then each symbol's margin mode and leverage (`terms`).
pub async fn prepare(
    client: &SignedClient,
    instruments: &[Instrument],
    terms: &(dyn Fn(&InstrumentId) -> SymbolMargin + Sync),
) -> Result<(), ExchangeError> {
    let dual = client
        .signed(Method::Get, "/fapi/v1/positionSide/dual", &[])
        .await?;
    if dual["dualSidePosition"].as_bool() != Some(false) {
        return Err(ExchangeError::Credentials(
            "the futures account is in hedge mode; switch it to one-way mode".into(),
        ));
    }
    let multi = client
        .signed(Method::Get, "/fapi/v1/multiAssetsMargin", &[])
        .await?;
    if multi["multiAssetsMargin"].as_bool() != Some(false) {
        return Err(ExchangeError::Credentials(
            "the futures account is in Multi-Assets margin mode; switch it to \
             single-asset mode (the bot models a wallet in the quote asset only)"
                .into(),
        ));
    }
    for i in instruments {
        let SymbolMargin { leverage, mode } = terms(&i.id);
        let margin_type = match mode {
            MarginMode::Isolated => "ISOLATED",
            MarginMode::Cross => "CROSSED",
        };
        let symbol = i.id.symbol().to_string();
        match client
            .signed(
                Method::Post,
                "/fapi/v1/marginType",
                &[
                    ("symbol", symbol.clone()),
                    ("marginType", margin_type.to_owned()),
                ],
            )
            .await
        {
            Ok(_) => {}
            Err(ExchangeError::Venue { code, .. }) if code == NO_NEED_TO_CHANGE_MARGIN => {}
            Err(e) => return Err(e),
        }
        let set = client
            .signed(
                Method::Post,
                "/fapi/v1/leverage",
                &[("symbol", symbol), ("leverage", leverage.to_string())],
            )
            .await?;
        if set["leverage"].as_u64() != Some(u64::from(leverage)) {
            return Err(ExchangeError::Decode(format!(
                "{}: leverage not set to {leverage}",
                i.id
            )));
        }
    }
    Ok(())
}

/// One `userTrades` entry as a fill of `order_id` on `inst`.
pub(crate) fn trade_to_fill(
    inst: &Instrument,
    order_id: &OrderId,
    t: &Value,
) -> Result<Fill, ExchangeError> {
    let dec = |name: &str| -> Result<Decimal, ExchangeError> {
        t[name]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            .ok_or_else(|| ExchangeError::Decode(format!("futures trade {name}")))
    };
    let asset = t["commissionAsset"].as_str().unwrap_or_default();
    if asset != inst.quote.as_str() {
        return Err(ExchangeError::Decode(format!(
            "futures fee paid in {asset}: turn off BNB fee burn (its value isn't known exactly)"
        )));
    }
    let side = match t["side"].as_str() {
        Some("BUY") => Side::Buy,
        Some("SELL") => Side::Sell,
        _ => return Err(ExchangeError::Decode("futures trade side".into())),
    };
    Fill::new(FillSpec {
        order_id: order_id.clone(),
        instrument: inst.id.clone(),
        side,
        qty: Qty::new(dec("qty")?),
        price: Price::new(dec("price")?),
        fee: Fee::Quote(Notional::new(dec("commission")?)),
        liquidity: if t["maker"].as_bool() == Some(true) {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        },
        ts: Timestamp::from_millis(
            t["time"]
                .as_i64()
                .ok_or_else(|| ExchangeError::Decode("futures trade time".into()))?,
        ),
    })
    .map_err(|e| ExchangeError::Decode(e.to_string()))
}

fn order_id_of(t: &Value) -> Result<i64, ExchangeError> {
    t["orderId"]
        .as_i64()
        .ok_or_else(|| ExchangeError::Decode("futures trade orderId".into()))
}

/// The venue's signed position (`positionAmt`) on `inst`; flat when it
/// lists none.
pub(crate) async fn venue_qty(
    client: &SignedClient,
    inst: &Instrument,
) -> Result<Decimal, ExchangeError> {
    let v = client
        .signed(
            Method::Get,
            "/fapi/v3/positionRisk",
            &[("symbol", inst.id.symbol().to_string())],
        )
        .await?;
    let rows = v
        .as_array()
        .ok_or_else(|| ExchangeError::Decode("positionRisk".into()))?;
    let mut total = Decimal::ZERO;
    for r in rows {
        total += r["positionAmt"]
            .as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            .ok_or_else(|| ExchangeError::Decode("positionRisk positionAmt".into()))?;
    }
    Ok(total)
}

/// `userTrades` answers at most this span per call (Binance docs, read
/// 2026-12-14: "The time between startTime and endTime cannot be longer
/// than 7 days").
const TRADES_WINDOW_MS: i64 = 7 * 86_400_000;
/// …and only "querying trade in the past 3 months".
const TRADES_HORIZON_MS: i64 = 90 * 86_400_000;

/// Every trade on `symbol` from `since` (clamped to the venue's 3-month
/// horizon) up to `now`, by id: 7-day windows in turn; a full answer
/// (1000) is continued from its newest trade's time within the window
/// (repeats dropped by id).
async fn trades_since(
    client: &SignedClient,
    symbol: &str,
    since: Timestamp,
    now: i64,
) -> Result<Vec<Value>, ExchangeError> {
    const PAGE: usize = 1000;
    let mut start = since.as_millis().max(now - TRADES_HORIZON_MS);
    let mut out = std::collections::BTreeMap::new();
    while start <= now {
        let end = (start + TRADES_WINDOW_MS - 1).min(now);
        let got = client
            .signed(
                Method::Get,
                "/fapi/v1/userTrades",
                &[
                    ("symbol", symbol.to_owned()),
                    ("startTime", start.to_string()),
                    ("endTime", end.to_string()),
                    ("limit", PAGE.to_string()),
                ],
            )
            .await?;
        let got = got
            .as_array()
            .ok_or_else(|| ExchangeError::Decode("userTrades".into()))?;
        let mut newest = start;
        for t in got {
            newest = newest.max(
                t["time"]
                    .as_i64()
                    .ok_or_else(|| ExchangeError::Decode("userTrades time".into()))?,
            );
            out.insert(trade_id(t)?, t.clone());
        }
        start = if got.len() < PAGE {
            end + 1
        } else if newest > start {
            newest
        } else {
            return Err(ExchangeError::Decode(format!(
                "userTrades: over {PAGE} trades of {symbol} in one millisecond"
            )));
        };
    }
    Ok(out.into_values().collect())
}

/// Brings the books' position on `inst` in line with the venue's (module
/// docs): adopts trades since `since` that aren't from an order in
/// `working` and aren't recorded yet. Returns the adopted fills, the
/// position, and the stops resolved on the way (see below). Errors when
/// the two still differ and nothing of ours is working that could
/// explain it.
///
/// `stops` = algo ids of our stops on `inst` not yet known to have
/// triggered (no matching-engine order id, so not in `working`). A stop
/// can trigger and fill between its algo poll and this read: before a
/// trade of an unknown order is adopted as foreign, each of those algo
/// orders is read again, and a trade of one's `actualOrderId` is left to
/// that order (returned as `(algo id, actual order id)` so the caller
/// polls it as its own: the strategy gets `on_fill` for its stop).
pub async fn align(
    client: &SignedClient,
    books: &dyn Books,
    inst: &Instrument,
    held: Position,
    working: &HashSet<i64>,
    stops: &[i64],
    since: Timestamp,
) -> Result<(Vec<Fill>, Position, Vec<(i64, i64)>), ExchangeError> {
    let venue = venue_qty(client, inst).await?;
    if venue == held.qty().get() {
        return Ok((Vec::new(), held, Vec::new()));
    }
    let trades = trades_since(
        client,
        inst.id.symbol().as_str(),
        since,
        client.now_millis(),
    )
    .await?;
    let mut position = held;
    let mut adopted = Vec::new();
    // actual order id → algo id, read once, on the first unknown order.
    let mut triggered: Option<HashMap<i64, i64>> = None;
    let mut resolved: Vec<(i64, i64)> = Vec::new();
    for t in &trades {
        let order = order_id_of(t)?;
        if working.contains(&order) {
            continue; // ours: its poll reports it
        }
        if !stops.is_empty() {
            if triggered.is_none() {
                let mut map = HashMap::new();
                for &algo_id in stops {
                    let algo = client
                        .signed(
                            Method::Get,
                            "/fapi/v1/algoOrder",
                            &[("algoId", algo_id.to_string())],
                        )
                        .await?;
                    if let Some(actual) = actual_order_id(&algo)? {
                        map.insert(actual, algo_id);
                    }
                }
                triggered = Some(map);
            }
            if let Some(&algo_id) = triggered.as_ref().and_then(|m| m.get(&order)) {
                if !resolved.contains(&(algo_id, order)) {
                    resolved.push((algo_id, order));
                }
                continue; // our stop, triggered since its poll
            }
        }
        let oid = OrderId::new(format!("venue-{order}"))
            .map_err(|e| ExchangeError::Decode(e.to_string()))?;
        let fill = trade_to_fill(inst, &oid, t)?;
        if let Some((_, p)) = books
            .record_venue_fill(&fill, inst, &trade_id(t)?.to_string(), oid.as_str())
            .await?
        {
            tracing::warn!(instrument = %inst.id, venue_order = order, side = ?fill.side, "adopted a trade the bot didn't place (liquidation, deleverage or manual)");
            crate::metrics::mismatch(inst.id.venue(), "adopted");
            position = p;
            adopted.push(fill);
        }
    }
    if venue != position.qty().get() && working.is_empty() && resolved.is_empty() {
        crate::metrics::mismatch(inst.id.venue(), "position");
        return Err(ExchangeError::Decode(format!(
            "{}: Binance holds a different position than the books, and no trade explains it; \
             does other software trade this symbol?",
            inst.id
        )));
    }
    Ok((adopted, position, resolved))
}

struct LiveOrder {
    order: Order,
    client_id: String,
    /// The matching engine's order: from the ack, or for a stop once its
    /// algo order triggered (`actualOrderId`).
    venue_id: Option<i64>,
    /// A stop's algo order (`algoId`).
    algo_id: Option<i64>,
    cancelling: bool,
    seen_trades: HashSet<i64>,
    seen_qty: Qty,
}

/// The `/fapi/v1/income` types that are funding, each with the prefix its
/// `tranId` is stored under (Binance keeps a `tranId` unique within its
/// type only). `SPECIAL_FUNDING_FEE` (changelog 2026-09-10): a funding
/// settlement outside the regular schedule (`fundingRate` `rateType`
/// `Special`); a bot reading only `FUNDING_FEE` would miss it.
pub(crate) const FUNDING_INCOME: [(&str, &str); 2] =
    [("FUNDING_FEE", ""), ("SPECIAL_FUNDING_FEE", "special-")];

/// The funding types to read from the host `base`. Demo and testnet time
/// out on `SPECIAL_FUNDING_FEE` (`-1007`, every try, 2026-12-15) while
/// answering `FUNDING_FEE`: asking there would stop every fake-money run
/// at its first funding, so they get the regular type only.
pub(crate) fn funding_income(base: &str) -> &'static [(&'static str, &'static str)] {
    if base == DEMO_URL || base == TESTNET_URL {
        &FUNDING_INCOME[..1]
    } else {
        &FUNDING_INCOME
    }
}

/// See the module docs.
pub struct UsdmBroker {
    client: SignedClient,
    instruments: HashMap<InstrumentId, Instrument>,
    positions: HashMap<InstrumentId, Position>,
    open: Vec<LiveOrder>,
    run_tag: String,
    books: Arc<dyn Books>,
    recovered: Vec<Fill>,
    last_close: HashMap<InstrumentId, Price>,
    /// Trades older than this were checked at startup.
    since: Timestamp,
    /// Where the next funding read starts, per instrument.
    funding_from: HashMap<InstrumentId, Timestamp>,
    /// The venue's cancel-after timer, renewed while the engine settles.
    heartbeat: Option<crate::cancel_after::Heartbeat>,
    /// `[limits] account_max` ([`crate::account_cap`]).
    cap: Option<crate::account_cap::AccountCap>,
}

/// Every open position of the futures account (`GET /fapi/v3/positionRisk`
/// without a symbol, weight 5) as [`Held`](crate::account_cap::Held): a
/// whitelisted symbol by its `positionAmt` (valued at our last close),
/// another by the venue's own `notional` when its `marginAsset` is
/// `quote` (another bot's symbol: the venue values it, mark price), else
/// unpriced. For `[limits] account_max`.
pub(crate) async fn account_positions(
    client: &SignedClient,
    instruments: &HashMap<InstrumentId, Instrument>,
    quote: &str,
) -> Result<Vec<crate::account_cap::Held>, ExchangeError> {
    use crate::account_cap::Held;
    let v = client
        .signed(Method::Get, "/fapi/v3/positionRisk", &[])
        .await?;
    let rows = v
        .as_array()
        .ok_or_else(|| ExchangeError::Decode("positionRisk".into()))?;
    let dec = |r: &Value, k: &str| {
        r[k].as_str()
            .and_then(|s| Decimal::from_str(s).ok())
            .ok_or_else(|| ExchangeError::Decode(format!("positionRisk {k}")))
    };
    let mut out = Vec::new();
    for r in rows {
        let amt = dec(r, "positionAmt")?;
        if amt.is_zero() {
            continue;
        }
        let symbol = r["symbol"]
            .as_str()
            .ok_or_else(|| ExchangeError::Decode("positionRisk symbol".into()))?;
        let ours = instruments
            .values()
            .find(|i| i.id.symbol().as_str() == symbol);
        out.push(match ours {
            Some(i) => Held::Priced {
                instrument: i.id.clone(),
                qty: amt,
            },
            None if r["marginAsset"].as_str() == Some(quote) => {
                Held::Valued(Notional::new(dec(r, "notional")?))
            }
            None => Held::Unpriced(symbol.to_owned()),
        });
    }
    Ok(out)
}

/// Every order open on the futures account (`GET /fapi/v1/openOrders` and
/// `/fapi/v1/openAlgoOrders` without a symbol: untriggered stops live in
/// the algo service) as [`VenueOrder`](crate::account_cap::VenueOrder)s,
/// for `[limits] account_max`.
pub(crate) async fn account_orders(
    client: &SignedClient,
    instruments: &HashMap<InstrumentId, Instrument>,
    quote: &str,
) -> Result<Vec<crate::account_cap::VenueOrder>, ExchangeError> {
    let regular = client
        .signed(Method::Get, "/fapi/v1/openOrders", &[])
        .await?;
    let algos = client
        .signed(Method::Get, "/fapi/v1/openAlgoOrders", &[])
        .await?;
    parse_account_orders(&regular, &algos, instruments, quote)
}

/// The orders of an `openOrders` and an `openAlgoOrders` reply (module
/// docs of [`crate::account_cap`], Other orders on the account): a
/// reduce-only or close-position order adds nothing; on a whitelisted
/// symbol the signed quantity left (`origQty` − `executedQty`; an algo
/// order's `quantity`) is judged against the account's position; on
/// another symbol quoted in `quote` (`BTCUSDT`, a dated `BTCUSDT_261225`)
/// it is valued at its own price (limit, else trigger) × quantity; else
/// unpriced.
pub(crate) fn parse_account_orders(
    regular: &Value,
    algos: &Value,
    instruments: &HashMap<InstrumentId, Instrument>,
    quote: &str,
) -> Result<Vec<crate::account_cap::VenueOrder>, ExchangeError> {
    use crate::account_cap::{Adds, Held, VenueOrder};
    let num = |r: &Value, k: &str| -> Result<Decimal, ExchangeError> {
        match &r[k] {
            Value::Null => Ok(Decimal::ZERO),
            x => x
                .as_str()
                .and_then(|s| Decimal::from_str(s).ok())
                .ok_or_else(|| ExchangeError::Decode(format!("open orders {k}"))),
        }
    };
    let id = |v: &Value| match v {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let list = |v: &'_ Value, what: &str| {
        v.as_array()
            .cloned()
            .ok_or_else(|| ExchangeError::Decode(what.into()))
    };
    let rows = list(regular, "openOrders")?
        .into_iter()
        .map(|r| (r, false))
        .chain(
            list(algos, "openAlgoOrders")?
                .into_iter()
                .map(|r| (r, true)),
        );
    let mut out = Vec::new();
    for (r, algo) in rows {
        let (id_key, client_key, qty, price, trigger) = if algo {
            (
                "algoId",
                "clientAlgoId",
                num(&r, "quantity")?,
                num(&r, "price")?,
                num(&r, "triggerPrice")?,
            )
        } else {
            (
                "orderId",
                "clientOrderId",
                num(&r, "origQty")? - num(&r, "executedQty")?,
                num(&r, "price")?,
                num(&r, "stopPrice")?,
            )
        };
        let venue_id =
            id(&r[id_key]).ok_or_else(|| ExchangeError::Decode(format!("open orders {id_key}")))?;
        let client_id = r[client_key].as_str().map(str::to_owned);
        let symbol = r["symbol"]
            .as_str()
            .ok_or_else(|| ExchangeError::Decode("open orders symbol".into()))?;
        let sign = match r["side"].as_str() {
            Some("BUY") => Decimal::ONE,
            Some("SELL") => -Decimal::ONE,
            _ => return Err(ExchangeError::Decode("open orders side".into())),
        };
        let reduces =
            r["reduceOnly"].as_bool() == Some(true) || r["closePosition"].as_bool() == Some(true);
        let qty = qty.max(Decimal::ZERO);
        let adds = if reduces || qty.is_zero() {
            Adds::Nothing
        } else if let Some(i) = instruments
            .values()
            .find(|i| i.id.symbol().as_str() == symbol)
        {
            Adds::Position {
                instrument: i.id.clone(),
                qty: qty * sign,
            }
        } else {
            let pair = symbol.split('_').next().unwrap_or(symbol);
            let px = if price > Decimal::ZERO {
                price
            } else {
                trigger
            };
            if pair.ends_with(quote) && px > Decimal::ZERO {
                Adds::Holding(Held::Valued(Notional::new(
                    qty.checked_mul(px).unwrap_or(Decimal::MAX),
                )))
            } else {
                Adds::Holding(Held::Unpriced(symbol.to_owned()))
            }
        };
        out.push(VenueOrder {
            venue_id,
            client_id,
            adds,
        });
    }
    Ok(out)
}

impl UsdmBroker {
    /// Starts from the books' holdings for `instruments` (already
    /// reconciled and aligned).
    pub async fn open(
        client: SignedClient,
        instruments: Vec<Instrument>,
        run_tag: String,
        books: Arc<dyn Books>,
        since: Timestamp,
    ) -> Result<Self, ExchangeError> {
        let mut positions = HashMap::new();
        let mut funding_from = HashMap::new();
        for i in &instruments {
            // Held before: funding paid while the bot was down is ours,
            // as far back as the venue serves (7 days). Never held: only
            // from now (earlier funding was someone else's position).
            let from = if let Some(p) = books.get_holding(&i.id).await? {
                p.check_against(i)
                    .map_err(|e| ExchangeError::Decode(format!("stored holding: {e}")))?;
                positions.insert(i.id.clone(), p);
                Timestamp::from_millis(since.as_millis() - STARTUP_LOOKBACK_MS)
            } else {
                since
            };
            funding_from.insert(i.id.clone(), from);
        }
        Ok(Self {
            client,
            instruments: instruments.into_iter().map(|i| (i.id.clone(), i)).collect(),
            positions,
            open: Vec::new(),
            run_tag,
            books,
            recovered: Vec::new(),
            last_close: HashMap::new(),
            since,
            funding_from,
            heartbeat: None,
            cap: None,
        })
    }

    /// Keeps `heartbeat` (already armed) alive with the broker: each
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

    /// Refuses an order that would take the futures account past `cap`
    /// (`[limits] account_max`): before each order that could open or
    /// grow a position, every position's |notional| (whoever opened it:
    /// `account_positions`) + what every other open order could add
    /// (`account_orders`; both read again when older than the cap's max
    /// age) + what our working orders could add + this one. See
    /// [`crate::account_cap`].
    pub fn with_account_cap(mut self, cap: crate::account_cap::AccountCap) -> Self {
        self.cap = Some(cap);
        self
    }

    /// `[limits] account_max` on one order.
    async fn check_cap(&mut self, inst: &Instrument, order: &Order) -> Result<(), ExchangeError> {
        let held = self.position(&order.instrument).qty();
        let Some(quote) = self.cap.as_ref().map(|c| c.quote().as_str().to_owned()) else {
            return Ok(());
        };
        if !crate::exposure::opens(inst, held, order) {
            return Ok(());
        }
        let due = self.cap.as_ref().filter(|c| c.due());
        if let Some(started) = due.map(crate::account_cap::AccountCap::begin_read) {
            let read = match account_positions(&self.client, &self.instruments, &quote).await {
                Ok(held) => account_orders(&self.client, &self.instruments, &quote)
                    .await
                    .map(|orders| crate::account_cap::AccountRead { held, orders }),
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

    /// Books the venue's funding payments on `id` since the last read
    /// (`/fapi/v1/income`, each of [`funding_income`], weight 30 each),
    /// each once by its stored id, into the position's realized P&L.
    async fn sync_funding(&mut self, id: &InstrumentId) -> Result<(), ExchangeError> {
        let inst = self.inst(id)?.clone();
        let from = self.funding_from.get(id).copied().unwrap_or(self.since);
        let mut newest = from;
        for (kind, prefix) in funding_income(self.client.base()) {
            let rows = self
                .client
                .signed(
                    Method::Get,
                    "/fapi/v1/income",
                    &[
                        ("symbol", id.symbol().to_string()),
                        ("incomeType", (*kind).to_owned()),
                        ("startTime", from.as_millis().to_string()),
                        ("limit", "1000".to_owned()),
                    ],
                )
                .await?;
            newest = newest.max(self.book_funding(&inst, &rows, prefix).await?);
        }
        self.funding_from.insert(id.clone(), newest);
        Ok(())
    }

    /// Books one `/fapi/v1/income` answer; the newest payment time.
    async fn book_funding(
        &mut self,
        inst: &Instrument,
        rows: &serde_json::Value,
        prefix: &str,
    ) -> Result<Timestamp, ExchangeError> {
        let id = &inst.id;
        let mut newest = Timestamp::from_millis(i64::MIN);
        for r in rows
            .as_array()
            .ok_or_else(|| ExchangeError::Decode("income".into()))?
        {
            if r["asset"].as_str() != Some(inst.quote.as_str()) {
                return Err(ExchangeError::Decode(format!(
                    "{id}: funding paid in {}, not the quote",
                    r["asset"]
                )));
            }
            let amount = r["income"]
                .as_str()
                .and_then(|s| Decimal::from_str(s).ok())
                .ok_or_else(|| ExchangeError::Decode("income amount".into()))?;
            let tran = r["tranId"]
                .as_i64()
                .ok_or_else(|| ExchangeError::Decode("income tranId".into()))?;
            let ts = Timestamp::from_millis(
                r["time"]
                    .as_i64()
                    .ok_or_else(|| ExchangeError::Decode("income time".into()))?,
            );
            newest = newest.max(ts);
            if let Some(p) = self
                .books
                .record_funding(id, &format!("{prefix}{tran}"), Notional::new(amount), ts)
                .await?
            {
                self.positions.insert(id.clone(), p);
            }
        }
        Ok(newest)
    }

    /// Fills the startup reconcile recovered or adopted.
    pub fn with_recovered(mut self, fills: Vec<Fill>) -> Self {
        self.recovered = fills;
        self
    }

    fn inst(&self, id: &InstrumentId) -> Result<&Instrument, ExchangeError> {
        self.instruments
            .get(id)
            .ok_or_else(|| ExchangeError::UnknownInstrument(id.clone()))
    }

    /// New trades of order `idx`; whether it is finished.
    /// A stop not yet triggered: reads its algo order. Returns `Some(done)`
    /// while there is no matching-engine order to poll (`done`: it ended
    /// untriggered: cancelled, expired, rejected); `None` once it has one.
    async fn poll_algo(&mut self, idx: usize) -> Result<Option<bool>, ExchangeError> {
        let Some(algo_id) = self.open[idx]
            .algo_id
            .filter(|_| self.open[idx].venue_id.is_none())
        else {
            return Ok(None);
        };
        let algo = self
            .client
            .signed(
                Method::Get,
                "/fapi/v1/algoOrder",
                &[("algoId", algo_id.to_string())],
            )
            .await?;
        match actual_order_id(&algo)? {
            Some(id) => {
                self.open[idx].venue_id = Some(id);
                Ok(None)
            }
            None => {
                let ended = algo_ended(&algo);
                if ended {
                    self.books.mark_closed(&self.open[idx].client_id).await?;
                }
                Ok(Some(ended))
            }
        }
    }

    async fn poll(&mut self, idx: usize) -> Result<(Vec<Fill>, bool), ExchangeError> {
        if let Some(done) = self.poll_algo(idx).await? {
            return Ok((Vec::new(), done));
        }
        let (symbol, venue_id) = {
            let o = &self.open[idx];
            let id = o
                .venue_id
                .ok_or_else(|| ExchangeError::Decode("order without a venue id".into()))?;
            (o.order.instrument.symbol().to_string(), id)
        };
        let status = self
            .client
            .signed(
                Method::Get,
                "/fapi/v1/order",
                &[
                    ("symbol", symbol.clone()),
                    ("orderId", venue_id.to_string()),
                ],
            )
            .await?;
        let trades =
            super::broker::order_trades(&self.client, "/fapi/v1/userTrades", &symbol, venue_id)
                .await?;
        let mut fills = Vec::new();
        for t in &trades {
            let id = trade_id(t)?;
            if self.open[idx].seen_trades.contains(&id) {
                continue;
            }
            let inst = self.inst(&self.open[idx].order.instrument)?.clone();
            let fill = trade_to_fill(&inst, &self.open[idx].order.id, t)?;
            let recorded = self
                .books
                .record_venue_fill(&fill, &inst, &id.to_string(), &self.open[idx].client_id)
                .await?;
            self.open[idx].seen_trades.insert(id);
            self.open[idx].seen_qty += fill.qty;
            if let Some((_, position)) = recorded {
                self.positions.insert(fill.instrument.clone(), position);
                fills.push(fill);
            }
        }
        let done = is_terminal(&status) && self.open[idx].seen_qty.get() == executed_qty(&status)?;
        if done {
            self.books.mark_closed(&self.open[idx].client_id).await?;
        }
        Ok((fills, done))
    }
}

fn text(d: Decimal) -> String {
    d.normalize().to_string()
}

/// A triggered algo order's matching-engine order (`actualOrderId`, a
/// string, empty until triggered).
pub(crate) fn actual_order_id(algo: &Value) -> Result<Option<i64>, ExchangeError> {
    match &algo["actualOrderId"] {
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => s
            .parse()
            .map(Some)
            .map_err(|_| ExchangeError::Decode("algo actualOrderId".into())),
        Value::Number(n) => Ok(n.as_i64()),
        Value::Null => Ok(None),
        _ => Err(ExchangeError::Decode("algo actualOrderId".into())),
    }
}

/// An algo order that ended without triggering.
fn algo_ended(algo: &Value) -> bool {
    matches!(
        algo["algoStatus"].as_str(),
        Some("CANCELED" | "EXPIRED" | "REJECTED" | "FINISHED")
    )
}

/// Parameters for `POST /fapi/v1/algoOrder`: a stop as a conditional
/// order triggered by the last price (`CONTRACT_PRICE`, as the backtest's
/// fill model triggers on the bar's last-price range).
fn algo_params(o: &Order, qty: Qty, client_id: String) -> Vec<(&'static str, String)> {
    let side = match o.side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    };
    let mut p = vec![
        ("algoType", "CONDITIONAL".to_owned()),
        ("symbol", o.instrument.symbol().to_string()),
        ("side", side.to_owned()),
    ];
    match o.kind {
        OrderKind::StopMarket { stop } => {
            p.push(("type", "STOP_MARKET".to_owned()));
            p.push(("triggerPrice", text(stop.get())));
        }
        OrderKind::StopLimit { stop, limit, tif } => {
            p.push(("type", "STOP".to_owned()));
            p.push(("triggerPrice", text(stop.get())));
            p.push(("price", text(limit.get())));
            p.push(("timeInForce", tif_code(tif).to_owned()));
        }
        OrderKind::Market | OrderKind::Limit { .. } => {}
    }
    p.push(("quantity", text(qty.get())));
    if o.reduce_only() {
        p.push(("reduceOnly", "true".to_owned()));
    }
    p.push(("workingType", "CONTRACT_PRICE".to_owned()));
    p.push(("clientAlgoId", client_id));
    p.push(("newOrderRespType", "ACK".to_owned()));
    p
}

fn tif_code(t: TimeInForce) -> &'static str {
    match t {
        TimeInForce::Gtc => "GTC",
        TimeInForce::Ioc => "IOC",
        TimeInForce::Fok => "FOK",
    }
}

/// Parameters for `POST /fapi/v1/order` with base quantity `qty`.
fn order_params(
    o: &Order,
    qty: Qty,
    client_id: String,
) -> Result<Vec<(&'static str, String)>, ExchangeError> {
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
    match o.kind {
        OrderKind::Market => p.push(("type", "MARKET".to_owned())),
        OrderKind::Limit { price, tif } => {
            p.push(("type", "LIMIT".to_owned()));
            p.push(("timeInForce", tif_code(tif).to_owned()));
            p.push(("price", text(price.get())));
        }
        OrderKind::StopMarket { .. } | OrderKind::StopLimit { .. } => {
            return Err(ExchangeError::Rejected("stops go through algo_params"));
        }
    }
    p.push(("quantity", text(qty.get())));
    if o.reduce_only() {
        p.push(("reduceOnly", "true".to_owned()));
    }
    p.push(("newClientOrderId", client_id));
    p.push(("newOrderRespType", "ACK".to_owned()));
    Ok(p)
}

#[async_trait]
impl Broker for UsdmBroker {
    async fn submit(&mut self, order: Order) -> Result<OrderId, ExchangeError> {
        self.beat();
        let inst = self.inst(&order.instrument)?.clone();
        if self.open.iter().any(|o| o.order.id == order.id) {
            return Err(ExchangeError::DuplicateOrder(order.id.clone()));
        }
        crate::check_reduce_only(self.position(&order.instrument).qty().get(), &order)?;
        crate::check_open_count(
            &inst,
            self.open.iter().filter(|o| !o.cancelling).map(|o| &o.order),
            &order,
        )?;
        self.check_cap(&inst, &order).await?;
        let qty = match order.size {
            Size::Base(q) => q,
            Size::Quote(n) => {
                let close =
                    self.last_close
                        .get(&order.instrument)
                        .ok_or(ExchangeError::Rejected(
                            "no price yet to size a quote budget",
                        ))?;
                let q = inst.round_qty(
                    inst.qty_for(n, *close)
                        .map_err(|_| ExchangeError::Rejected("quote budget too small"))?,
                );
                if !q.is_positive() {
                    return Err(ExchangeError::Rejected("quote budget too small"));
                }
                q
            }
        };
        let client_id = self.client_order_id(&order.id);
        if client_id.len() > CLIENT_ID_MAX {
            return Err(ExchangeError::Rejected(
                "client order id longer than 36 chars",
            ));
        }
        let stop = matches!(
            order.kind,
            OrderKind::StopMarket { .. } | OrderKind::StopLimit { .. }
        );
        let (path, params) = if stop {
            (
                "/fapi/v1/algoOrder",
                algo_params(&order, qty, client_id.clone()),
            )
        } else {
            (
                "/fapi/v1/order",
                order_params(&order, qty, client_id.clone())?,
            )
        };
        self.books
            .insert_pending(&client_id, &order.instrument, order.side, order.created_at)
            .await?;
        let ack = match self.client.signed(Method::Post, path, &params).await {
            Ok(ack) => ack,
            Err(e) => {
                if e.is_order_rejection() {
                    self.books.mark_closed(&client_id).await?;
                }
                return Err(e);
            }
        };
        // A stop's journal id is its algoId: reconcile looks an order up
        // as an algo order (by client id) before as a regular one.
        let key = if stop { "algoId" } else { "orderId" };
        let ack_id = ack[key]
            .as_i64()
            .ok_or_else(|| ExchangeError::Decode(format!("futures order ack {key}")))?;
        self.books.mark_open(&client_id, ack_id).await?;
        let id = order.id.clone();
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

    /// `POST /fapi/v1/positionMargin` (type 1 add, 2 reduce; one-way
    /// `BOTH`; weight 1). Flat or zero → refused
    /// here, as paper; the rest is Binance's call: not isolated `-4049`,
    /// short of wallet `-4050` / `-4051`, no position `-4054`, … are
    /// rejections (codes and the `{"code":200,"amount":5,"type":1}` reply
    /// checked on demo ETHUSDT 2026-12-17: +5 moved the liquidation price
    /// 1,331.31 → 1,080.06). Nothing booked: the position's qty, basis and
    /// realized P&L don't change, and the books hold no margin.
    async fn adjust_margin(
        &mut self,
        instrument: &InstrumentId,
        delta: Notional,
    ) -> Result<(), ExchangeError> {
        let symbol = self.inst(instrument)?.id.symbol().to_string();
        if self.position(instrument).is_flat() {
            return Err(ExchangeError::Rejected("no position to adjust margin on"));
        }
        // Binance refuses more places than the asset has (-1111, which
        // would stop the run): truncated, as the paper broker does.
        let delta = bot_core::margin::transfer_amount(delta);
        if delta.is_zero() {
            return Err(ExchangeError::Rejected("margin change of zero"));
        }
        let kind = if delta.is_positive() { "1" } else { "2" };
        let reply = self
            .client
            .signed(
                Method::Post,
                "/fapi/v1/positionMargin",
                &[
                    ("symbol", symbol),
                    ("amount", delta.get().abs().normalize().to_string()),
                    ("type", kind.to_owned()),
                ],
            )
            .await?;
        if reply["code"].as_i64() != Some(200) {
            return Err(ExchangeError::Decode(format!(
                "{instrument}: margin change not confirmed: {reply}"
            )));
        }
        Ok(())
    }

    async fn cancel(&mut self, id: OrderId) -> Result<(), ExchangeError> {
        let idx = self
            .open
            .iter()
            .position(|o| o.order.id == id && !o.cancelling)
            .ok_or_else(|| ExchangeError::UnknownOrder(id.clone()))?;
        if let (None, Some(algo_id)) = (self.open[idx].venue_id, self.open[idx].algo_id) {
            let cancelled = self
                .client
                .signed(
                    Method::Delete,
                    "/fapi/v1/algoOrder",
                    &[("algoId", algo_id.to_string())],
                )
                .await;
            match cancelled {
                Ok(_) => {
                    self.open[idx].cancelling = true;
                    return Ok(());
                }
                // It may have triggered meanwhile: then cancel the order
                // it became; if it hasn't, the refusal stands.
                Err(e @ ExchangeError::Venue { .. }) => {
                    if self.poll_algo(idx).await?.is_some() {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let o = &self.open[idx];
        let venue_id = o
            .venue_id
            .ok_or_else(|| ExchangeError::Decode("order without a venue id".into()))?;
        self.client
            .signed(
                Method::Delete,
                "/fapi/v1/order",
                &[
                    ("symbol", o.order.instrument.symbol().to_string()),
                    ("orderId", venue_id.to_string()),
                ],
            )
            .await?;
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
            let (new, done) = self.poll(idx).await?;
            fills.extend(new);
            if done {
                self.open.remove(idx);
            } else {
                idx += 1;
            }
        }
        match event {
            MarketEvent::Funding { instrument, .. } => {
                if self.instruments.contains_key(instrument) {
                    self.sync_funding(instrument).await?;
                }
            }
            MarketEvent::Candle(c) => {
                self.last_close.insert(c.instrument.clone(), c.close);
                let inst = self.inst(&c.instrument)?.clone();
                let working: HashSet<i64> = self
                    .open
                    .iter()
                    .filter(|o| o.order.instrument == c.instrument)
                    .filter_map(|o| o.venue_id)
                    .collect();
                let stops: Vec<i64> = self
                    .open
                    .iter()
                    .filter(|o| o.order.instrument == c.instrument && o.venue_id.is_none())
                    .filter_map(|o| o.algo_id)
                    .collect();
                let (adopted, position, resolved) = align(
                    &self.client,
                    &*self.books,
                    &inst,
                    self.position(&c.instrument),
                    &working,
                    &stops,
                    self.since,
                )
                .await?;
                if !adopted.is_empty() {
                    self.positions.insert(c.instrument.clone(), position);
                    fills.extend(adopted);
                }
                // Stops that triggered and filled since their poll: polled
                // now as the orders they became, so their fills are ours.
                for (algo_id, actual) in resolved {
                    let Some(idx) = self.open.iter().position(|o| o.algo_id == Some(algo_id))
                    else {
                        continue;
                    };
                    self.open[idx].venue_id = Some(actual);
                    let (new, done) = self.poll(idx).await?;
                    fills.extend(new);
                    if done {
                        self.open.remove(idx);
                    }
                }
            }
            _ => {}
        }
        if let Some(cap) = self.cap.as_mut() {
            cap.sync(self.open.iter().map(|o| &o.order.id)).await;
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

/// Settles every unfinished journal order on `instruments` (find it,
/// cancel if working, wait until closed with its trades in, record them,
/// close it). Startup also refuses (or cancels, `Orphans::Cancel`) open
/// orders carrying our prefix the books don't know, and aligns each
/// position with the venue over the last 7 days of trades.
pub async fn reconcile(
    client: &SignedClient,
    instruments: &[Instrument],
    books: &dyn Books,
    phase: Phase,
    retry_delay: Duration,
) -> Result<Reconciled, ExchangeError> {
    let by_id: HashMap<&InstrumentId, &Instrument> =
        instruments.iter().map(|i| (&i.id, i)).collect();
    let mut done = Reconciled::default();
    for order in books.unfinished_orders().await? {
        let Some(inst) = by_id.get(&order.instrument) else {
            continue; // not a perpetual of this run (another venue's books)
        };
        let symbol = inst.id.symbol().to_string();
        // A stop is an algo order first: cancel it while untriggered (it
        // then ends with nothing filled); once triggered, settle the
        // order it became.
        let mut lookup = match order.venue_order_id {
            Some(id) => ("orderId", id.to_string()),
            None => ("origClientOrderId", order.client_order_id.clone()),
        };
        if let Some(algo) = find_algo(client, &order.client_order_id).await? {
            match settle_algo(client, &algo, retry_delay).await? {
                Some(actual) => lookup = ("orderId", actual.to_string()),
                None => {
                    books.mark_closed(&order.client_order_id).await?;
                    done.orders_closed += 1;
                    continue;
                }
            }
        }
        let mut first = client
            .signed(
                Method::Get,
                "/fapi/v1/order",
                &[("symbol", symbol.clone()), lookup.clone()],
            )
            .await;
        // Not an order: the journaled id may be a stop's algoId its
        // client-id lookup didn't find. Read it by algoId; a triggered
        // one is settled as the order it became.
        if let (Err(ExchangeError::Venue { code, .. }), Some(id)) = (&first, order.venue_order_id)
            && *code == NO_SUCH_ORDER
            && lookup == ("orderId", id.to_string())
            && let Some(algo) = algo_by_id(client, id, &order.client_order_id).await?
        {
            match settle_algo(client, &algo, retry_delay).await? {
                Some(actual) => {
                    lookup = ("orderId", actual.to_string());
                    first = client
                        .signed(
                            Method::Get,
                            "/fapi/v1/order",
                            &[("symbol", symbol.clone()), lookup.clone()],
                        )
                        .await;
                }
                None => {
                    books.mark_closed(&order.client_order_id).await?;
                    done.orders_closed += 1;
                    continue;
                }
            }
        }
        let mut status = match first {
            Ok(s) => s,
            Err(ExchangeError::Venue { code, .. })
                if code == NO_SUCH_ORDER
                    && order.venue_order_id.is_none()
                    && !super::reconcile::never_placed_closes(phase) =>
            {
                // Unanswered submit at exit: may still land.
                tracing::warn!(
                    client_order_id = %order.client_order_id,
                    "submit unanswered and not on Binance yet; left for the next startup"
                );
                continue;
            }
            Err(ExchangeError::Venue { code, .. }) if code == NO_SUCH_ORDER => {
                books.mark_closed(&order.client_order_id).await?;
                done.orders_closed += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let venue_id = status["orderId"]
            .as_i64()
            .ok_or_else(|| ExchangeError::Decode("futures order orderId".into()))?;
        if !is_terminal(&status) {
            match client
                .signed(
                    Method::Delete,
                    "/fapi/v1/order",
                    &[
                        ("symbol", symbol.clone()),
                        ("orderId", venue_id.to_string()),
                    ],
                )
                .await
            {
                Ok(_) => {}
                Err(ExchangeError::Venue { code, .. }) if code == CANCEL_REJECTED => {}
                Err(e) => return Err(e),
            }
        }
        let oid = OrderId::new(order.client_order_id.clone())
            .map_err(|e| ExchangeError::Decode(e.to_string()))?;
        let mut settled = false;
        for _ in 0..10 {
            let trades =
                super::broker::order_trades(client, "/fapi/v1/userTrades", &symbol, venue_id)
                    .await?;
            let qty: Decimal = trades
                .iter()
                .filter_map(|t| t["qty"].as_str().and_then(|q| Decimal::from_str(q).ok()))
                .sum();
            if is_terminal(&status) && qty == executed_qty(&status)? {
                for t in &trades {
                    let fill = trade_to_fill(inst, &oid, t)?;
                    if books
                        .record_venue_fill(
                            &fill,
                            inst,
                            &trade_id(t)?.to_string(),
                            &order.client_order_id,
                        )
                        .await?
                        .is_some()
                    {
                        done.fills_recovered += 1;
                        done.fills.push(fill);
                    }
                }
                books.mark_closed(&order.client_order_id).await?;
                done.orders_closed += 1;
                settled = true;
                break;
            }
            tokio::time::sleep(retry_delay).await;
            status = client
                .signed(
                    Method::Get,
                    "/fapi/v1/order",
                    &[
                        ("symbol", symbol.clone()),
                        ("orderId", venue_id.to_string()),
                    ],
                )
                .await?;
        }
        if !settled {
            return Err(ExchangeError::Decode(format!(
                "{}: order {} didn't settle on Binance; retry later",
                inst.id, order.client_order_id
            )));
        }
    }
    if let Phase::Startup(orphans) = phase {
        let known: HashSet<String> = books
            .unfinished_orders()
            .await?
            .into_iter()
            .map(|o| o.client_order_id)
            .collect();
        for inst in instruments {
            let symbol = inst.id.symbol().to_string();
            let open = client
                .signed(
                    Method::Get,
                    "/fapi/v1/openOrders",
                    &[("symbol", symbol.clone())],
                )
                .await?;
            let algos = client
                .signed(
                    Method::Get,
                    "/fapi/v1/openAlgoOrders",
                    &[("symbol", symbol.clone())],
                )
                .await?;
            // Regular orders by clientOrderId, untriggered stops by
            // clientAlgoId; both carry our prefix when they are ours.
            let regular = open
                .as_array()
                .ok_or_else(|| ExchangeError::Decode("openOrders".into()))?
                .iter()
                .map(|o| (o["clientOrderId"].as_str().unwrap_or_default(), false));
            let stops = algos
                .as_array()
                .ok_or_else(|| ExchangeError::Decode("openAlgoOrders".into()))?
                .iter()
                .map(|o| (o["clientAlgoId"].as_str().unwrap_or_default(), true));
            for (cid, algo) in regular.chain(stops).collect::<Vec<_>>() {
                if !cid.starts_with(CLIENT_ID_PREFIX) || known.contains(cid) {
                    continue;
                }
                match orphans {
                    Orphans::Refuse => {
                        crate::metrics::mismatch(inst.id.venue(), "orphan");
                        return Err(ExchangeError::Decode(format!(
                            "{}: open order {cid} is this bot's but not in these books \
                             (another database or instance?); cancel it or run with --cancel-orphans",
                            inst.id
                        )));
                    }
                    Orphans::Cancel => {
                        let (path, params) = if algo {
                            ("/fapi/v1/algoOrder", vec![("clientAlgoId", cid.to_owned())])
                        } else {
                            (
                                "/fapi/v1/order",
                                vec![
                                    ("symbol", symbol.clone()),
                                    ("origClientOrderId", cid.to_owned()),
                                ],
                            )
                        };
                        client.signed(Method::Delete, path, &params).await?;
                        tracing::warn!(instrument = %inst.id, order = cid, "cancelled an orphan order");
                    }
                }
            }
            let held = books
                .get_holding(&inst.id)
                .await?
                .unwrap_or_else(|| Position::flat(inst.id.clone()));
            let since = Timestamp::from_millis(now_millis() - STARTUP_LOOKBACK_MS);
            let (adopted, _, _) =
                align(client, books, inst, held, &HashSet::new(), &[], since).await?;
            done.fills_recovered += adopted.len();
            done.fills.extend(adopted);
        }
    }
    Ok(done)
}

/// The algo order with client id `cid`, if there is one (Binance answers
/// an unknown client id with `-2013`, checked on demo 2026-11-18).
async fn find_algo(client: &SignedClient, cid: &str) -> Result<Option<Value>, ExchangeError> {
    match client
        .signed(
            Method::Get,
            "/fapi/v1/algoOrder",
            &[("clientAlgoId", cid.to_owned())],
        )
        .await
    {
        Ok(v) if v["algoId"].is_i64() => Ok(Some(v)),
        Ok(_) => Err(ExchangeError::Decode(
            "algoOrder reply without algoId".into(),
        )),
        Err(ExchangeError::Venue { code, .. }) if code == NO_SUCH_ORDER => Ok(None),
        Err(e) => Err(e),
    }
}

/// The algo order `algo_id` journaled under client id `cid`, if it is one:
/// a stop's journal row holds its `algoId`, while its trades carry the
/// `actualOrderId` it triggered into. `None` when Binance knows no such
/// algo order (`-2013`) or its `clientAlgoId` is another order's (the id
/// is then a regular order's `orderId`).
pub(crate) async fn algo_by_id(
    client: &SignedClient,
    algo_id: i64,
    cid: &str,
) -> Result<Option<Value>, ExchangeError> {
    match client
        .signed(
            Method::Get,
            "/fapi/v1/algoOrder",
            &[("algoId", algo_id.to_string())],
        )
        .await
    {
        Ok(v) if v["algoId"].as_i64() == Some(algo_id) => match v["clientAlgoId"].as_str() {
            Some(other) if other != cid => Ok(None),
            _ => Ok(Some(v)),
        },
        Ok(_) => Err(ExchangeError::Decode(
            "algoOrder reply without its algoId".into(),
        )),
        Err(ExchangeError::Venue { code, .. }) if code == NO_SUCH_ORDER => Ok(None),
        Err(e) => Err(e),
    }
}

/// Cancels an untriggered algo order and waits for it to end. Returns
/// the order it triggered into, if it did (before or during the cancel).
async fn settle_algo(
    client: &SignedClient,
    algo: &Value,
    retry_delay: Duration,
) -> Result<Option<i64>, ExchangeError> {
    let algo_id = algo["algoId"]
        .as_i64()
        .ok_or_else(|| ExchangeError::Decode("algoId".into()))?;
    let mut algo = algo.clone();
    for attempt in 0..10 {
        if let Some(id) = actual_order_id(&algo)? {
            return Ok(Some(id));
        }
        if algo_ended(&algo) {
            return Ok(None);
        }
        if attempt == 0 {
            match client
                .signed(
                    Method::Delete,
                    "/fapi/v1/algoOrder",
                    &[("algoId", algo_id.to_string())],
                )
                .await
            {
                Ok(_) | Err(ExchangeError::Venue { .. }) => {}
                Err(e) => return Err(e),
            }
        } else {
            tokio::time::sleep(retry_delay).await;
        }
        algo = client
            .signed(
                Method::Get,
                "/fapi/v1/algoOrder",
                &[("algoId", algo_id.to_string())],
            )
            .await?;
    }
    Err(ExchangeError::Decode(format!(
        "algo order {algo_id} didn't end on Binance; retry later"
    )))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Binance USDⓈ-M's dead-man's switch ([`crate::cancel_after`]):
/// `POST /fapi/v1/countdownCancelAll` per symbol (`countdownTime` in ms,
/// each call replaces the symbol's timer, `0` turns it off; IP weight 10;
/// docs "Auto-Cancel All Open Orders", read 2026-12-27; no minimum
/// published, 500 ms accepted on demo).
///
/// **It cancels stops too.** The docs say "all open orders of the
/// specified symbol" and are silent on algo orders; on demo (DOGEUSDT,
/// 2026-12-27) a 10 s countdown cancelled a resting LIMIT and, at the same
/// millisecond, every `CONDITIONAL` algo order beside it (a STOP_MARKET,
/// a reduce-only STOP_MARKET and a TAKE_PROFIT_MARKET). Our stops are such
/// algo orders, so a run with the switch on loses its venue-side stops
/// when the bot dies: off unless configured (`exchange.cancel_after_secs`).
/// It also cancels orders on the symbol that aren't the bot's (the bot
/// needs its symbols to itself in one-way mode anyway).
pub struct UsdmCountdown {
    client: SignedClient,
    symbols: Vec<String>,
}

impl UsdmCountdown {
    /// The timer of each of `instruments`' symbols.
    pub fn new(client: SignedClient, instruments: &[InstrumentId]) -> Self {
        Self {
            client,
            symbols: instruments.iter().map(|i| i.symbol().to_string()).collect(),
        }
    }

    /// Sets every symbol's countdown to `ms`; each is tried even when an
    /// earlier one failed (the first failure is returned).
    async fn set(&self, ms: u128) -> Result<(), ExchangeError> {
        let mut first_err = None;
        for symbol in &self.symbols {
            let r = self
                .client
                .signed(
                    Method::Post,
                    "/fapi/v1/countdownCancelAll",
                    &[
                        ("symbol", symbol.clone()),
                        ("countdownTime", ms.to_string()),
                    ],
                )
                .await
                .and_then(|reply| {
                    // Echoed as a string ("10000" on demo); a number is
                    // read the same.
                    let echoed = match &reply["countdownTime"] {
                        Value::String(s) => s.clone(),
                        v => v.to_string(),
                    };
                    if echoed == ms.to_string() {
                        Ok(())
                    } else {
                        Err(ExchangeError::Decode(format!(
                            "{symbol}: countdownCancelAll answered {reply}"
                        )))
                    }
                });
            if let Err(e) = r {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl crate::cancel_after::Countdown for UsdmCountdown {
    async fn arm(&self, timeout: Duration) -> Result<(), ExchangeError> {
        self.set(timeout.as_millis()).await
    }

    async fn disarm(&self) -> Result<(), ExchangeError> {
        self.set(0).await
    }
}

/// How a USDⓈ-M order run connects and margins.
#[derive(Clone, Debug)]
pub struct UsdmConfig {
    pub network: Network,
    pub interval: bot_core::Interval,
    pub warmup: usize,
    pub max_outage: Duration,
    pub http_timeout: Duration,
    /// Leverage of a symbol without an entry in `per_symbol`.
    pub leverage: u32,
    /// Margin mode of a symbol without an entry in `per_symbol`.
    pub mode: MarginMode,
    /// Symbols whose leverage or margin mode differs from the defaults.
    pub per_symbol: HashMap<InstrumentId, SymbolMargin>,
    /// The venue's dead-man's switch ([`UsdmCountdown`]): `Some(timeout)`
    /// arms it at start and renews it while the engine runs. Cancels the
    /// run's stops too when it fires.
    pub cancel_after: Option<Duration>,
    /// `[limits] account_max` ([`crate::account_cap`]); `None`: unchecked.
    pub account_max: Option<crate::account_cap::AccountMax>,
}

impl UsdmConfig {
    /// The terms `id` trades at.
    pub fn margin_for(&self, id: &InstrumentId) -> SymbolMargin {
        self.per_symbol.get(id).copied().unwrap_or(SymbolMargin {
            leverage: self.leverage,
            mode: self.mode,
        })
    }
}

/// Binance USDⓈ-M with real (or testnet/demo) orders: futures klines and
/// funding of `config.network` as the feed, [`UsdmBroker`] as the broker.
pub struct UsdmProvider {
    config: UsdmConfig,
    creds: Credentials,
    universe: Vec<InstrumentId>,
    books: Arc<dyn Books>,
    run_tag: String,
    orphans: Orphans,
    limiter: Arc<RateLimiter>,
}

impl UsdmProvider {
    pub fn new(
        config: UsdmConfig,
        creds: Credentials,
        universe: Vec<InstrumentId>,
        books: Arc<dyn Books>,
    ) -> Self {
        Self {
            limiter: Arc::new(super::limits::shared_limiter(
                rest_url(config.network),
                &creds.key,
            )),
            config,
            creds,
            universe,
            books,
            run_tag: super::run_tag(now_millis()),
            orphans: Orphans::Refuse,
        }
    }

    pub fn with_orphans(mut self, orphans: Orphans) -> Self {
        self.orphans = orphans;
        self
    }

    pub fn run_tag(&self) -> &str {
        &self.run_tag
    }

    fn public(&self) -> PublicClient {
        let mut c =
            PublicClient::usdm(rest_url(self.config.network)).with_limiter(self.limiter.clone());
        c.set_timeout(self.config.http_timeout);
        c
    }

    async fn client(&self) -> Result<SignedClient, ExchangeError> {
        let mut c = SignedClient::new(
            rest_url(self.config.network),
            Box::new(ReqwestTransport::new(self.config.http_timeout)?),
            self.creds.clone(),
            Box::new(SystemClock),
        )
        .with_limiter(self.limiter.clone());
        c.sync_time_at("/fapi/v1/time").await?;
        Ok(c)
    }

    async fn instruments(&self) -> Result<Vec<Instrument>, ExchangeError> {
        let public = self.public();
        let mut out = Vec::with_capacity(self.universe.len());
        for id in &self.universe {
            out.push(public.perp_instrument(id.symbol()).await?.instrument);
        }
        Ok(out)
    }

    /// Cancels every working order of ours and records its last fills;
    /// positions stay open. Call it however a run ends. With the
    /// cancel-after switch on, its timers are turned off once nothing of
    /// ours is left working, so they can't cancel orders placed by hand
    /// after the bot stopped (failure = warning: they run out on their
    /// own). If close-out fails they are left running: the venue then
    /// cancels what close-out couldn't.
    pub async fn close_out(&self) -> Result<Reconciled, ExchangeError> {
        let client = self.client().await?;
        let instruments = self.instruments().await?;
        let r = reconcile(
            &client,
            &instruments,
            &*self.books,
            Phase::Exit,
            Duration::from_millis(500),
        )
        .await?;
        if self.config.cancel_after.is_some() {
            let countdown = UsdmCountdown::new(client, &self.universe);
            if let Err(e) = crate::cancel_after::Countdown::disarm(&countdown).await {
                tracing::warn!(error = %e, "could not turn off countdownCancelAll; it runs out by itself");
            }
        }
        Ok(r)
    }
}

#[async_trait]
impl Provider for UsdmProvider {
    fn id(&self) -> &str {
        "binance-usdm"
    }

    fn asset_classes(&self) -> &[AssetClass] {
        &[AssetClass::Perpetual]
    }

    async fn market_data(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let feed = ReconnectingFeed::new(
            Box::new(WsConnector {
                url: ws_url(self.config.network).to_owned(),
                ids: self.universe.clone(),
                interval: self.config.interval,
            }),
            Box::new(RestKlines {
                client: self.public(),
                interval: self.config.interval,
            }),
            self.universe.clone(),
            self.config.warmup,
            self.config.max_outage,
        );
        Ok(Box::new(FundingWatch::new(
            Box::new(feed),
            Box::new(self.public()),
            self.universe.clone(),
            Timestamp::from_millis(now_millis()),
            super::usdm_paper::FUNDING_POLL,
        )))
    }

    /// Sets the account up ([`prepare`]), reconciles, aligns, then opens
    /// the broker on the books.
    async fn broker(&self) -> Result<Box<dyn Broker>, ExchangeError> {
        let client = self.client().await?;
        let instruments = self.instruments().await?;
        prepare(&client, &instruments, &|id| self.config.margin_for(id)).await?;
        let r = reconcile(
            &client,
            &instruments,
            &*self.books,
            Phase::Startup(self.orphans),
            Duration::from_millis(500),
        )
        .await?;
        tracing::info!(
            orders_closed = r.orders_closed,
            fills_recovered = r.fills_recovered,
            "reconciled with Binance futures"
        );
        let since = Timestamp::from_millis(now_millis());
        let cap = match &self.config.account_max {
            Some(cfg) => Some(crate::account_cap::AccountCap::configured(cfg, &instruments).await?),
            None => None,
        };
        let mut broker = UsdmBroker::open(
            client,
            instruments,
            self.run_tag.clone(),
            self.books.clone(),
            since,
        )
        .await?
        .with_recovered(r.fills);
        if let Some(cap) = cap {
            broker = broker.with_account_cap(cap);
        }
        if let Some(timeout) = self.config.cancel_after {
            let countdown = UsdmCountdown::new(self.client().await?, &self.universe);
            let switch = crate::cancel_after::Switch::for_feed(
                timeout,
                self.config.interval,
                self.config.max_outage,
            );
            broker = broker.with_heartbeat(
                crate::cancel_after::Heartbeat::start(Arc::new(countdown), switch).await?,
            );
            tracing::info!(
                timeout_secs = timeout.as_secs(),
                "countdownCancelAll on: Binance cancels every open order on these symbols, \
                 stops included, if the bot stops renewing it"
            );
        }
        Ok(Box::new(broker))
    }

    async fn resolve(&self, query: &InstrumentQuery) -> Result<Vec<Instrument>, ExchangeError> {
        let InstrumentQuery::Ids(ids) = query;
        let public = self.public();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if id.venue().as_str() != usdm::VENUE {
                return Err(ExchangeError::UnknownInstrument(id.clone()));
            }
            out.push(public.perp_instrument(id.symbol()).await?.instrument);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::signed::fake::{FakeTransport, FixedClock, param};
    use crate::test_db::TempDb;
    use bot_core::{Asset, CandleSpec, InstrumentSpec, Interval, OrderSpec};
    use rust_decimal_macros::dec;

    fn btc() -> Instrument {
        Instrument::new(InstrumentSpec {
            id: "binance-usdm:BTCUSDT".parse().unwrap(),
            class: AssetClass::Perpetual,
            base: Asset::new("BTC").unwrap(),
            quote: Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.1)),
            lot_size: Qty::new(dec!(0.001)),
            min_qty: Qty::new(dec!(0.001)),
            min_notional: Notional::new(dec!(50)),
            price_band: None,
            max_open_orders: None,
            max_open_stops: None,
        })
        .unwrap()
    }

    /// Special funding is asked of the live host only: demo and testnet
    /// time out on it (checked 2026-12-15), which would stop their runs.
    #[test]
    fn special_funding_is_read_on_the_live_host_only() {
        let kinds = |base| -> Vec<&str> { funding_income(base).iter().map(|k| k.0).collect() };
        assert_eq!(kinds(LIVE_URL), ["FUNDING_FEE", "SPECIAL_FUNDING_FEE"]);
        assert_eq!(kinds(DEMO_URL), ["FUNDING_FEE"]);
        assert_eq!(kinds(TESTNET_URL), ["FUNDING_FEE"]);
    }

    /// An hour before the test clock (1_700_000_000_000).
    const RUN_START: i64 = 1_699_996_400_000;

    /// On the live host: the one that serves every funding income type.
    fn client(t: &FakeTransport) -> SignedClient {
        SignedClient::new(
            LIVE_URL,
            Box::new(t.clone()),
            Credentials::new("k", "s"),
            Box::new(FixedClock(1_700_000_000_000)),
        )
    }

    async fn broker(t: &FakeTransport, db: &TempDb) -> UsdmBroker {
        UsdmBroker::open(
            client(t),
            vec![btc()],
            "tbrun".into(),
            db.store.clone(),
            Timestamp::from_millis(RUN_START),
        )
        .await
        .unwrap()
    }

    fn order(id: &str, side: Side, size: Size, kind: OrderKind) -> Order {
        Order::new(OrderSpec {
            id: OrderId::new(id).unwrap(),
            instrument: btc().id.clone(),
            side,
            size,
            kind,
            created_at: Timestamp::from_millis(0),
        })
        .unwrap()
    }

    fn candle(close: &str) -> MarketEvent {
        let p: Price = close.parse().unwrap();
        MarketEvent::Candle(
            bot_core::Candle::new(CandleSpec {
                instrument: btc().id.clone(),
                interval: Interval::H1,
                open_time: Timestamp::from_millis(0),
                close_time: Timestamp::from_millis(3_599_999),
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Qty::new(dec!(1)),
                quote_volume: Notional::new(p.get()),
            })
            .unwrap(),
        )
    }

    fn trade(id: i64, order: i64, side: &str, price: &str, qty: &str, fee: &str) -> String {
        format!(
            r#"{{"symbol":"BTCUSDT","id":{id},"orderId":{order},"side":"{side}","price":"{price}","qty":"{qty}",
            "realizedPnl":"0","quoteQty":"0","commission":"{fee}","commissionAsset":"USDT","time":5000,
            "positionSide":"BOTH","buyer":{},"maker":false}}"#,
            side == "BUY"
        )
    }

    /// Market sell 2 from flat (fee 24 USDT): short 2 @ 30,000, entry
    /// notional −60,000, realized −24. At the funding event Binance's
    /// income history lists +6.1 (tranId 501, from the run's start: the
    /// symbol was never held) and a special settlement −1 (also tranId
    /// 501, another type) → −18.9. A candle with Binance agreeing (−2)
    /// asks nothing more. A restart keeps both the short and the funding;
    /// re-reading the same income (7-day look-back, now that it is held)
    /// books nothing twice.
    #[tokio::test]
    async fn a_short_round_trip_lands_in_the_books() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        t.reply(200, r#"{"orderId":77}"#);
        let sell = order(
            "o-1",
            Side::Sell,
            Size::Base(Qty::new(dec!(2))),
            OrderKind::Market,
        );
        b.submit(sell).await.unwrap();
        let req = &t.sent()[0];
        assert_eq!(
            (req.method, req.path.as_str()),
            (Method::Post, "/fapi/v1/order")
        );
        let (unsigned, _) = req.query.rsplit_once("&signature=").unwrap();
        assert!(unsigned.starts_with(
            "symbol=BTCUSDT&side=SELL&type=MARKET&quantity=2&newClientOrderId=tbrun-o-1&newOrderRespType=ACK"
        ));
        t.reply(
            200,
            r#"{"orderId":77,"status":"FILLED","executedQty":"2.000"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "SELL", "30000", "2.000", "24")),
        );
        let funding = MarketEvent::Funding {
            instrument: btc().id.clone(),
            rate: dec!(0.0001),
            mark: Price::new(dec!(30500)),
            ts: Timestamp::from_millis(6000),
        };
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","incomeType":"FUNDING_FEE","income":"6.10000000","asset":"USDT","time":6000,"info":"FUNDING_FEE","tranId":501,"tradeId":""}]"#,
        );
        // An off-schedule settlement with the same tranId number: its own
        // id space, booked apart.
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","incomeType":"SPECIAL_FUNDING_FEE","income":"-1","asset":"USDT","time":6001,"tranId":501}]"#,
        );
        let fills = b.settle(&funding).await.unwrap();
        assert_eq!(fills.len(), 1);
        let income = t.sent().last().unwrap().clone();
        assert_eq!(income.path, "/fapi/v1/income");
        assert_eq!(
            param(&income.query, "incomeType"),
            Some("SPECIAL_FUNDING_FEE")
        );
        assert_eq!(
            param(&income.query, "startTime"),
            Some(RUN_START.to_string().as_str())
        );
        let p = b.position(&btc().id);
        assert_eq!(
            (p.qty().get(), p.cost_basis().get(), p.realized_pnl().get()),
            (dec!(-2), dec!(-60000), dec!(-18.9))
        );
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"-2.000"}]"#);
        assert!(b.settle(&candle("30100")).await.unwrap().is_empty());
        assert_eq!(t.sent().last().unwrap().path, "/fapi/v3/positionRisk");
        let mut again = broker(&t, &db).await;
        let p = again.position(&btc().id);
        assert_eq!(
            (p.qty().get(), p.realized_pnl().get()),
            (dec!(-2), dec!(-18.9))
        );
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","incomeType":"FUNDING_FEE","income":"6.10000000","asset":"USDT","time":6000,"tranId":501}]"#,
        );
        t.reply(
            200,
            r#"[{"symbol":"BTCUSDT","incomeType":"SPECIAL_FUNDING_FEE","income":"-1","asset":"USDT","time":6001,"tranId":501}]"#,
        );
        again.settle(&funding).await.unwrap();
        assert_eq!(
            param(&t.sent().last().unwrap().query, "startTime"),
            Some(&*(RUN_START - 7 * 86_400_000_i64).to_string())
        );
        assert_eq!(again.position(&btc().id).realized_pnl().get(), dec!(-18.9));
    }

    /// Short 2 @ 30,000 in the books; Binance now says flat and lists a
    /// BUY 2 @ 31,000 (fee 31) from order 999, not ours: the liquidation
    /// is adopted as fill `venue-999`; realized −24 − 2,000 − 31 = −2,055.
    /// A difference no trade explains, with nothing of ours working,
    /// stops the run.
    #[tokio::test]
    async fn the_venues_own_trades_are_adopted_and_unexplained_drift_stops() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        t.reply(200, r#"{"orderId":77}"#);
        b.submit(order(
            "o-1",
            Side::Sell,
            Size::Base(Qty::new(dec!(2))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
        t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"2"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "SELL", "30000", "2", "24")),
        );
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"-2"}]"#);
        b.settle(&candle("30000")).await.unwrap();
        t.reply(200, r#"[]"#);
        t.reply(
            200,
            &format!("[{}]", trade(10, 999, "BUY", "31000", "2", "31")),
        );
        let fills = b.settle(&candle("31000")).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].order_id.as_str(), "venue-999");
        let user_trades = t.sent().last().unwrap().clone();
        assert_eq!(
            param(&user_trades.query, "startTime"),
            Some(RUN_START.to_string().as_str())
        );
        let p = b.position(&btc().id);
        assert!(p.is_flat());
        assert_eq!(p.realized_pnl().get(), dec!(-2055));
        let venue = btc().id.venue().to_string();
        assert_eq!(
            crate::metrics::mismatches(&snapshotter, &venue, "adopted"),
            1
        );
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"0.5"}]"#);
        t.reply(200, r#"[]"#);
        assert!(b.settle(&candle("31000")).await.is_err());
        assert_eq!(
            crate::metrics::mismatches(&snapshotter, &venue, "position"),
            1
        );
    }

    /// A run 20 days old: trades are read in 7-day windows from its start
    /// (the venue answers no wider span), the last window ending now; a
    /// full window (1000) goes on from its newest trade's time, a repeat
    /// counted once. A start past the 3-month horizon is clamped to it.
    #[tokio::test]
    async fn trades_since_walks_seven_day_windows_up_to_now() {
        let t = FakeTransport::default();
        let c = client(&t);
        let now = 1_700_000_000_000;
        let day = 86_400_000;
        let since = now - 20 * day;
        let row = |id: i64, time: i64| {
            format!(
                r#"{{"id":{id},"orderId":1,"time":{time},"side":"BUY","price":"1","qty":"1","commission":"0","commissionAsset":"USDT"}}"#
            )
        };
        let full: Vec<String> = (0..1000).map(|i| row(i, since + i)).collect();
        t.reply(200, &format!("[{}]", full.join(",")));
        t.reply(
            200,
            &format!("[{},{}]", row(999, since + 999), row(1000, since + day)),
        );
        t.reply(200, "[]");
        t.reply(200, &format!("[{}]", row(5000, now - day)));
        let got = trades_since(&c, "BTCUSDT", Timestamp::from_millis(since), now)
            .await
            .unwrap();
        assert_eq!(got.len(), 1002);
        let span: Vec<(i64, i64)> = t
            .sent()
            .iter()
            .map(|r| {
                let p = |k| param(&r.query, k).unwrap().parse::<i64>().unwrap();
                (p("startTime"), p("endTime"))
            })
            .collect();
        let w = 7 * day;
        assert_eq!(
            span,
            [
                (since, since + w - 1),
                (since + 999, since + 999 + w - 1),
                (since + 999 + w, since + 999 + 2 * w - 1),
                (since + 999 + 2 * w, now),
            ]
        );
        let t2 = FakeTransport::default();
        // 90 days = 13 windows of 7.
        for _ in 0..13 {
            t2.reply(200, "[]");
        }
        trades_since(&client(&t2), "BTCUSDT", Timestamp::from_millis(0), now)
            .await
            .unwrap();
        assert_eq!(
            param(&t2.sent()[0].query, "startTime"),
            Some((now - 90 * day).to_string().as_str())
        );
        assert_eq!(t2.sent().len(), 13);
    }

    /// A quote budget before any close is refused without a request.
    /// After a close of 30,000, 1,000 USDT is sent as 0.033 BTC (lot
    /// 0.001, rounded down).
    #[tokio::test]
    async fn quote_budgets_are_sized_at_the_last_close() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        let budget = Size::Quote(Notional::new(dec!(1000)));
        assert!(
            b.submit(order("o-2", Side::Buy, budget, OrderKind::Market))
                .await
                .is_err()
        );
        assert!(t.sent().is_empty());
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"0"}]"#);
        b.settle(&candle("30000")).await.unwrap();
        t.reply(200, r#"{"orderId":5}"#);
        b.submit(order("o-3", Side::Buy, budget, OrderKind::Market))
            .await
            .unwrap();
        assert_eq!(
            param(&t.sent().last().unwrap().query, "quantity"),
            Some("0.033")
        );
    }

    /// A stop goes to the algo service (`STOP_MARKET`, `triggerPrice`,
    /// last-price trigger, `clientAlgoId` = our client id). While `NEW`
    /// nothing else is asked; once triggered, its `actualOrderId` (a
    /// string) is polled as a normal order: FILLED 1 @ 31,005 → one fill.
    /// Cancelling an untriggered stop deletes the algo order.
    #[tokio::test]
    async fn stops_live_as_algo_orders_until_they_trigger() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        let stop = OrderKind::StopMarket {
            stop: Price::new(dec!(31000)),
        };
        t.reply(200, r#"{"algoId":1000000291115025,"algoStatus":"NEW"}"#);
        b.submit(order("o-1", Side::Buy, Size::Base(Qty::new(dec!(1))), stop))
            .await
            .unwrap();
        let req = t.sent()[0].clone();
        assert_eq!(req.path, "/fapi/v1/algoOrder");
        for (k, v) in [
            ("algoType", "CONDITIONAL"),
            ("type", "STOP_MARKET"),
            ("triggerPrice", "31000"),
            ("quantity", "1"),
            ("workingType", "CONTRACT_PRICE"),
            ("clientAlgoId", "tbrun-o-1"),
        ] {
            assert_eq!(param(&req.query, k), Some(v), "{k}");
        }
        t.reply(
            200,
            r#"{"algoId":1000000291115025,"algoStatus":"NEW","actualOrderId":""}"#,
        );
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"0"}]"#);
        assert!(b.settle(&candle("30500")).await.unwrap().is_empty());
        t.reply(
            200,
            r#"{"algoId":1000000291115025,"algoStatus":"TRIGGERED","actualOrderId":"555"}"#,
        );
        t.reply(
            200,
            r#"{"orderId":555,"status":"FILLED","executedQty":"1"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(9, 555, "BUY", "31005", "1", "12.402")),
        );
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"1"}]"#);
        let fills = b.settle(&candle("31200")).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(param(&t.sent()[4].query, "orderId"), Some("555"));
        assert_eq!(b.position(&btc().id).qty().get(), dec!(1));
        assert!(b.open_orders().is_empty());
        t.reply(200, r#"{"algoId":7,"algoStatus":"NEW"}"#);
        b.submit(order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopMarket {
                stop: Price::new(dec!(29000)),
            },
        ))
        .await
        .unwrap();
        t.reply(200, r#"{"algoId":7,"code":"200","msg":"success"}"#);
        b.cancel(OrderId::new("o-2").unwrap()).await.unwrap();
        let del = t.sent().last().unwrap().clone();
        assert_eq!(
            (del.method, del.path.as_str()),
            (Method::Delete, "/fapi/v1/algoOrder")
        );
        assert_eq!(param(&del.query, "algoId"), Some("7"));
    }

    /// Long 1 with a stop to sell 1 (algo 7). The stop's poll says NEW;
    /// it then triggers and fills (order 555) before the position read,
    /// which answers 0. The unknown order 555 is resolved against algo 7
    /// (re-read: `actualOrderId` 555) and polled as our order: one fill
    /// under `o-2`, not an adopted `venue-555`, the stop gone, flat.
    #[tokio::test]
    async fn a_stop_filling_before_the_position_read_stays_ours() {
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        t.reply(200, r#"{"orderId":77}"#);
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
        t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "BUY", "30000", "1", "12")),
        );
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"1"}]"#);
        b.settle(&candle("30000")).await.unwrap();
        t.reply(200, r#"{"algoId":7,"algoStatus":"NEW"}"#);
        b.submit(order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::StopMarket {
                stop: Price::new(dec!(29000)),
            },
        ))
        .await
        .unwrap();
        // Poll: untriggered.
        t.reply(200, r#"{"algoId":7,"algoStatus":"NEW","actualOrderId":""}"#);
        // Align: flat on Binance, a trade of an unknown order 555.
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"0"}]"#);
        t.reply(
            200,
            &format!("[{}]", trade(10, 555, "SELL", "28990", "1", "11.596")),
        );
        // Algo 7 re-read: it became 555.
        t.reply(
            200,
            r#"{"algoId":7,"algoStatus":"TRIGGERED","actualOrderId":"555"}"#,
        );
        // Polled as our order.
        t.reply(
            200,
            r#"{"orderId":555,"status":"FILLED","executedQty":"1"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(10, 555, "SELL", "28990", "1", "11.596")),
        );
        let fills = b.settle(&candle("28900")).await.unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].order_id.as_str(), "o-2");
        assert_eq!(fills[0].qty, Qty::new(dec!(1)));
        assert!(b.position(&btc().id).is_flat());
        assert!(b.open_orders().is_empty());
        // (28,990 − 30,000)·1 − 12 − 11.596 = −1,033.596.
        assert_eq!(b.position(&btc().id).realized_pnl().get(), dec!(-1033.596));
    }

    /// The same leverage and margin mode for every symbol.
    fn all(leverage: u32, mode: MarginMode) -> impl Fn(&InstrumentId) -> SymbolMargin + Sync {
        move |_| SymbolMargin { leverage, mode }
    }

    /// Each symbol is set to its own terms: BTC isolated 3x, ETH cross 5x
    /// (`UsdmConfig::margin_for`: an entry in `per_symbol` wins, the rest
    /// take the defaults).
    #[tokio::test]
    async fn prepare_sets_each_symbol_to_its_own_terms() {
        let mut eth = (*btc()).clone();
        eth.id = "binance-usdm:ETHUSDT".parse().unwrap();
        let eth = Instrument::new(eth).unwrap();
        let config = UsdmConfig {
            network: Network::Demo,
            interval: Interval::H1,
            warmup: 0,
            max_outage: Duration::from_secs(1),
            http_timeout: Duration::from_secs(1),
            leverage: 3,
            mode: MarginMode::Isolated,
            cancel_after: None,
            per_symbol: HashMap::from([(
                eth.id.clone(),
                SymbolMargin {
                    leverage: 5,
                    mode: MarginMode::Cross,
                },
            )]),
            account_max: None,
        };
        let t = FakeTransport::default();
        t.reply(200, r#"{"dualSidePosition":false}"#);
        t.reply(200, r#"{"multiAssetsMargin":false}"#);
        t.reply(200, r#"{"code":200,"msg":"success"}"#);
        t.reply(200, r#"{"leverage":3}"#);
        t.reply(200, r#"{"code":200,"msg":"success"}"#);
        t.reply(200, r#"{"leverage":5}"#);
        prepare(&client(&t), &[btc(), eth], &|id| config.margin_for(id))
            .await
            .unwrap();
        let sent = t.sent();
        let set = |i: usize| {
            (
                param(&sent[i].query, "symbol").map(str::to_owned),
                param(&sent[i].query, "marginType").map(str::to_owned),
                param(&sent[i + 1].query, "leverage").map(str::to_owned),
            )
        };
        let s = |x: &str| Some(x.to_owned());
        assert_eq!(set(2), (s("BTCUSDT"), s("ISOLATED"), s("3")));
        assert_eq!(set(4), (s("ETHUSDT"), s("CROSSED"), s("5")));
    }

    /// Hedge mode and Multi-Assets mode are refused (demo replies,
    /// 2026-12-14: `{"multiAssetsMargin":false }`); "no need to change"
    /// margin type is fine; the leverage Binance confirms must be the one
    /// asked.
    #[tokio::test]
    async fn prepare_checks_one_way_mode_and_sets_margin_and_leverage() {
        let t = FakeTransport::default();
        t.reply(200, r#"{"dualSidePosition":true}"#);
        assert!(
            prepare(&client(&t), &[btc()], &all(3, MarginMode::Isolated))
                .await
                .is_err()
        );
        let t = FakeTransport::default();
        t.reply(200, r#"{"dualSidePosition":false }"#);
        t.reply(200, r#"{"multiAssetsMargin":true }"#);
        let err = prepare(&client(&t), &[btc()], &all(3, MarginMode::Isolated))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Multi-Assets"), "{err}");
        assert_eq!(t.sent().len(), 2, "nothing set before the refusal");
        let t = FakeTransport::default();
        t.reply(200, r#"{"dualSidePosition":false}"#);
        t.reply(200, r#"{"multiAssetsMargin":false }"#);
        t.reply(
            400,
            r#"{"code":-4046,"msg":"No need to change margin type."}"#,
        );
        t.reply(
            200,
            r#"{"leverage":3,"maxNotionalValue":"100000000","symbol":"BTCUSDT"}"#,
        );
        prepare(&client(&t), &[btc()], &all(3, MarginMode::Cross))
            .await
            .unwrap();
        let sent = t.sent();
        assert_eq!(sent[1].path, "/fapi/v1/multiAssetsMargin");
        assert_eq!(param(&sent[2].query, "marginType"), Some("CROSSED"));
        assert_eq!(param(&sent[3].query, "leverage"), Some("3"));
        let t = FakeTransport::default();
        t.reply(200, r#"{"dualSidePosition":false}"#);
        t.reply(200, r#"{"multiAssetsMargin":false}"#);
        t.reply(200, r#"{"code":200,"msg":"success"}"#);
        t.reply(200, r#"{"leverage":20}"#);
        assert!(
            prepare(&client(&t), &[btc()], &all(3, MarginMode::Isolated))
                .await
                .is_err()
        );
    }

    /// A pending journal row (submit reply lost) is found by client id:
    /// FILLED 1 @ 30,000 → its trade is recorded, the row closed, the fill
    /// recovered. Then an open `tb…` order the books don't know refuses
    /// startup; with `Orphans::Cancel` it is cancelled and the position
    /// (long 1, as Binance agrees) is aligned.
    #[tokio::test]
    async fn startup_recovers_lost_orders_and_refuses_orphans() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        db.store
            .insert_pending("tbold-o-1", &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        let script = |t: &FakeTransport| {
            t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
            t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"1"}"#);
            t.reply(
                200,
                &format!("[{}]", trade(9, 77, "BUY", "30000", "1", "12")),
            );
            t.reply(200, r#"[{"clientOrderId":"tbelse-o-4","orderId":80}]"#);
            t.reply(200, "[]");
        };
        let t = FakeTransport::default();
        script(&t);
        let err = reconcile(
            &client(&t),
            &[btc()],
            &*db.store,
            Phase::Startup(Orphans::Refuse),
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--cancel-orphans"), "{err}");
        assert_eq!(
            param(&t.sent()[1].query, "origClientOrderId"),
            Some("tbold-o-1")
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        let t = FakeTransport::default();
        t.reply(200, r#"[{"clientOrderId":"tbelse-o-4","orderId":80}]"#);
        t.reply(200, "[]");
        t.reply(200, r#"{"orderId":80}"#);
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"1"}]"#);
        let r = reconcile(
            &client(&t),
            &[btc()],
            &*db.store,
            Phase::Startup(Orphans::Cancel),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(r.fills_recovered, 0);
        assert_eq!(t.sent()[2].method, Method::Delete);
        let b = broker(&t, &db).await;
        assert_eq!(b.position(&btc().id).qty().get(), dec!(1));
    }

    /// A stop journaled before a crash, still untriggered: found as an
    /// algo order by client id, cancelled, re-read until it ended
    /// (CANCELED, no `actualOrderId`), and its row closed with no fill.
    #[tokio::test]
    async fn exit_cancels_an_untriggered_stop() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        db.store
            .insert_pending(
                "tbold-o-2",
                &btc().id,
                Side::Sell,
                Timestamp::from_millis(0),
            )
            .await
            .unwrap();
        db.store.mark_open("tbold-o-2", 7).await.unwrap();
        let t = FakeTransport::default();
        t.reply(200, r#"{"algoId":7,"algoStatus":"NEW","actualOrderId":""}"#);
        t.reply(200, r#"{"algoId":7,"code":"200","msg":"success"}"#);
        t.reply(
            200,
            r#"{"algoId":7,"algoStatus":"CANCELED","actualOrderId":""}"#,
        );
        let r = reconcile(
            &client(&t),
            &[btc()],
            &*db.store,
            Phase::Exit,
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 0));
        let sent = t.sent();
        assert_eq!(param(&sent[0].query, "clientAlgoId"), Some("tbold-o-2"));
        assert_eq!(
            (sent[1].method, sent[1].path.as_str()),
            (Method::Delete, "/fapi/v1/algoOrder")
        );
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// At exit a pending row (submit unanswered) neither an algo order
    /// nor an order yet (`-2013` twice) may still land: it stays pending
    /// for the next startup, nothing closed.
    #[tokio::test]
    async fn exit_leaves_an_unanswered_submit_for_the_next_startup() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        db.store
            .insert_pending("tbold-o-5", &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        let t = FakeTransport::default();
        t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
        t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
        let r = reconcile(
            &client(&t),
            &[btc()],
            &*db.store,
            Phase::Exit,
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (0, 0));
        assert_eq!(t.sent().len(), 2);
        let left = db.store.unfinished_orders().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].client_order_id, "tbold-o-5");
    }

    /// A stop's row (venue id = algoId 7) its client-id lookup misses
    /// (`-2013`), and `orderId` 7 is no order either: read by algoId, it
    /// triggered into order 555, which filled (sell 1 @ 29,000, fee 11.6)
    /// → recorded under the row, row closed, short 1 in the books.
    #[tokio::test]
    async fn reconcile_resolves_a_stop_row_by_its_algo_id() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        db.store
            .insert_pending(
                "tbold-o-6",
                &btc().id,
                Side::Sell,
                Timestamp::from_millis(0),
            )
            .await
            .unwrap();
        db.store.mark_open("tbold-o-6", 7).await.unwrap();
        let t = FakeTransport::default();
        t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
        t.reply(400, r#"{"code":-2013,"msg":"Order does not exist."}"#);
        t.reply(
            200,
            r#"{"algoId":7,"clientAlgoId":"tbold-o-6","algoStatus":"FINISHED","actualOrderId":"555"}"#,
        );
        t.reply(
            200,
            r#"{"orderId":555,"status":"FILLED","executedQty":"1"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(9, 555, "SELL", "29000", "1", "11.6")),
        );
        let r = reconcile(
            &client(&t),
            &[btc()],
            &*db.store,
            Phase::Exit,
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        let sent = t.sent();
        assert_eq!(param(&sent[0].query, "clientAlgoId"), Some("tbold-o-6"));
        assert_eq!(
            (sent[1].path.as_str(), param(&sent[1].query, "orderId")),
            ("/fapi/v1/order", Some("7"))
        );
        assert_eq!(
            (sent[2].path.as_str(), param(&sent[2].query, "algoId")),
            ("/fapi/v1/algoOrder", Some("7"))
        );
        assert_eq!(param(&sent[3].query, "orderId"), Some("555"));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        let b = broker(&t, &db).await;
        assert_eq!(b.position(&btc().id).qty().get(), dec!(-1));
    }

    /// A margin change is `POST /fapi/v1/positionMargin`: +12.5 → amount
    /// 12.5 type 1, −3 → amount 3 type 2. Flat or zero → refused before any
    /// request; `-4051` (isolated balance insufficient) is a rejection.
    #[tokio::test]
    async fn margin_changes_are_sent_as_position_margin() {
        use storage::Ledger;
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut flat = broker(&t, &db).await;
        let id = btc().id.clone();
        let n = |x| Notional::new(x);
        assert!(flat.adjust_margin(&id, n(dec!(10))).await.is_err(), "flat");
        assert!(t.sent().is_empty(), "flat: nothing sent");
        let fill = Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: id.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(1)),
            price: Price::new(dec!(30000)),
            fee: Fee::Quote(Notional::ZERO),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(RUN_START),
        })
        .unwrap();
        db.store.record_fill(&fill, &btc()).await.unwrap();
        let mut b = broker(&t, &db).await;
        assert!(b.adjust_margin(&id, Notional::ZERO).await.is_err());
        t.reply(
            200,
            r#"{"amount":12.5,"code":200,"msg":"Successfully modify position margin.","type":1}"#,
        );
        b.adjust_margin(&id, n(dec!(12.50))).await.unwrap();
        t.reply(
            200,
            r#"{"amount":3,"code":200,"msg":"Successfully modify position margin.","type":2}"#,
        );
        b.adjust_margin(&id, n(dec!(-3))).await.unwrap();
        // A computed delta (100 / 3) goes as 8 places, toward zero; one
        // under a step is refused before any request.
        t.reply(
            200,
            r#"{"amount":33.33333333,"code":200,"msg":"Successfully modify position margin.","type":1}"#,
        );
        b.adjust_margin(&id, n(dec!(100) / dec!(3))).await.unwrap();
        assert!(b.adjust_margin(&id, n(dec!(0.000000009))).await.is_err());
        let sent = t.sent();
        let got: Vec<_> = sent
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.clone(),
                    param(&r.query, "symbol").map(str::to_owned),
                    param(&r.query, "amount").map(str::to_owned),
                    param(&r.query, "type").map(str::to_owned),
                )
            })
            .collect();
        let row = |a: &str, k: &str| {
            (
                Method::Post,
                "/fapi/v1/positionMargin".to_owned(),
                Some("BTCUSDT".to_owned()),
                Some(a.to_owned()),
                Some(k.to_owned()),
            )
        };
        assert_eq!(
            got,
            vec![row("12.5", "1"), row("3", "2"), row("33.33333333", "1")]
        );
        t.reply(
            400,
            r#"{"code":-4051,"msg":"Isolated balance insufficient."}"#,
        );
        let err = b.adjust_margin(&id, n(dec!(-500))).await.unwrap_err();
        assert!(err.is_order_rejection(), "{err}");
    }

    /// A reduce-only order says so to Binance, regular or stop; a plain
    /// one doesn't. Locally, a reduce-only buy with nothing short is
    /// refused before any request.
    #[tokio::test]
    async fn reduce_only_is_sent_and_checked() {
        let ro = order(
            "o-1",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        )
        .with_reduce_only()
        .unwrap();
        let p = order_params(&ro, Qty::new(dec!(1)), "c".into()).unwrap();
        assert!(p.contains(&("reduceOnly", "true".to_owned())));
        let stop = Order::new(OrderSpec {
            kind: OrderKind::StopMarket {
                stop: Price::new(dec!(29000)),
            },
            ..ro.clone().into()
        })
        .unwrap()
        .with_reduce_only()
        .unwrap();
        assert!(
            algo_params(&stop, Qty::new(dec!(1)), "c".into())
                .contains(&("reduceOnly", "true".to_owned()))
        );
        let plain = order(
            "o-2",
            Side::Sell,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        );
        assert!(
            !order_params(&plain, Qty::new(dec!(1)), "c".into())
                .unwrap()
                .iter()
                .any(|(k, _)| *k == "reduceOnly")
        );
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        let buy = order(
            "o-3",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        )
        .with_reduce_only()
        .unwrap();
        assert!(b.submit(buy).await.is_err());
        assert!(t.sent().is_empty());
    }

    /// Arm = one `countdownCancelAll` per symbol in ms (60 s → "60000"),
    /// disarm = "0". A symbol Binance refuses doesn't stop the next one
    /// being armed; the refusal is returned. An echo that isn't what was
    /// asked is an error, not a silent success.
    #[tokio::test]
    async fn countdown_sets_each_symbols_timer() {
        use crate::cancel_after::Countdown;
        let t = FakeTransport::default();
        let ids: Vec<InstrumentId> = vec![
            "binance-usdm:BTCUSDT".parse().unwrap(),
            "binance-usdm:ETHUSDT".parse().unwrap(),
        ];
        let c = UsdmCountdown::new(client(&t), &ids);
        t.reply(200, r#"{"symbol":"BTCUSDT","countdownTime":"60000"}"#);
        t.reply(200, r#"{"symbol":"ETHUSDT","countdownTime":"60000"}"#);
        c.arm(Duration::from_secs(60)).await.unwrap();
        t.reply(200, r#"{"symbol":"BTCUSDT","countdownTime":"0"}"#);
        t.reply(200, r#"{"symbol":"ETHUSDT","countdownTime":"0"}"#);
        c.disarm().await.unwrap();
        let sent = t.sent();
        let got: Vec<(Method, &str, Option<&str>, Option<&str>)> = sent
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    param(&r.query, "symbol"),
                    param(&r.query, "countdownTime"),
                )
            })
            .collect();
        let p = "/fapi/v1/countdownCancelAll";
        assert_eq!(
            got,
            [
                (Method::Post, p, Some("BTCUSDT"), Some("60000")),
                (Method::Post, p, Some("ETHUSDT"), Some("60000")),
                (Method::Post, p, Some("BTCUSDT"), Some("0")),
                (Method::Post, p, Some("ETHUSDT"), Some("0")),
            ]
        );
        assert!(sent.iter().all(|r| param(&r.query, "signature").is_some()));

        t.reply(400, r#"{"code":-1121,"msg":"Invalid symbol."}"#);
        t.reply(200, r#"{"symbol":"ETHUSDT","countdownTime":"60000"}"#);
        let e = c.arm(Duration::from_secs(60)).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Venue { code: -1121, .. }), "{e}");
        assert_eq!(t.sent().len(), 6, "ETHUSDT still armed");

        t.reply(200, r#"{"symbol":"BTCUSDT","countdownTime":"120000"}"#);
        t.reply(200, r#"{"symbol":"ETHUSDT","countdownTime":"60000"}"#);
        assert!(matches!(
            c.arm(Duration::from_secs(60)).await,
            Err(ExchangeError::Decode(_))
        ));
    }

    /// An order the venue cancelled (the cancel-after timer, or anything
    /// else not asked by us) settles as an ordinary end: no fill, gone
    /// from `open_orders`, journal row closed. Partly filled first, its
    /// fill is kept.
    #[tokio::test]
    async fn an_order_the_venue_cancelled_ends_like_an_expiry() {
        use storage::OrderJournal;
        let (t, db) = (FakeTransport::default(), TempDb::new().await);
        let mut b = broker(&t, &db).await;
        let limit = OrderKind::Limit {
            price: Price::new(dec!(29000)),
            tif: TimeInForce::Gtc,
        };
        t.reply(200, r#"{"orderId":77}"#);
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(2))),
            limit,
        ))
        .await
        .unwrap();
        assert_eq!(b.open_orders().len(), 1);
        // Bought 0.5 of 2 at 29,000 (fee 2.9), then cancelled by Binance.
        t.reply(
            200,
            r#"{"orderId":77,"status":"CANCELED","executedQty":"0.5"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(3, 77, "BUY", "29000", "0.5", "2.9")),
        );
        let fills = b
            .settle(&MarketEvent::Backfill(match candle("29100") {
                MarketEvent::Candle(c) => c,
                _ => unreachable!(),
            }))
            .await
            .unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].qty.get(), dec!(0.5));
        assert!(b.open_orders().is_empty() && b.cancelling_orders().is_empty());
        assert_eq!(b.position(&btc().id).qty().get(), dec!(0.5));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// On Binance's demo futures host with the env keys
    /// (`BINANCE_API_KEY` / `_SECRET`, demo keys): a resting DOGEUSDT buy
    /// 4% under the mark and a sell stop 10% under it, a 10 s
    /// [`UsdmCountdown`], no renewal → both cancelled (the stop too: why
    /// the switch is off by default here). Places and cleans up its own
    /// orders only. `cargo test -p exchange live_countdown -- --ignored`
    #[tokio::test]
    #[ignore = "network: Binance demo futures, needs demo keys"]
    async fn live_countdown_cancels_orders_and_stops_on_demo() {
        use crate::cancel_after::Countdown;
        let mut c = SignedClient::new(
            DEMO_URL,
            Box::new(ReqwestTransport::new(Duration::from_secs(10)).unwrap()),
            Credentials::from_env().unwrap(),
            Box::new(SystemClock),
        );
        c.sync_time_at("/fapi/v1/time").await.unwrap();
        let mark: Decimal = c
            .public(
                Method::Get,
                "/fapi/v1/premiumIndex",
                &[("symbol", "DOGEUSDT".into())],
            )
            .await
            .unwrap()["markPrice"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let px = |f: Decimal| (mark * f).round_dp(5).to_string();
        let order = c
            .signed(
                Method::Post,
                "/fapi/v1/order",
                &[
                    ("symbol", "DOGEUSDT".into()),
                    ("side", "BUY".into()),
                    ("type", "LIMIT".into()),
                    ("timeInForce", "GTC".into()),
                    ("quantity", "200".into()),
                    ("price", px(dec!(0.96))),
                ],
            )
            .await
            .unwrap()["orderId"]
            .as_i64()
            .unwrap();
        let algo = c
            .signed(
                Method::Post,
                "/fapi/v1/algoOrder",
                &[
                    ("algoType", "CONDITIONAL".into()),
                    ("symbol", "DOGEUSDT".into()),
                    ("side", "SELL".into()),
                    ("type", "STOP_MARKET".into()),
                    ("quantity", "200".into()),
                    ("triggerPrice", px(dec!(0.9))),
                    ("workingType", "CONTRACT_PRICE".into()),
                ],
            )
            .await
            .unwrap()["algoId"]
            .as_i64()
            .unwrap();
        let ids: Vec<InstrumentId> = vec!["binance-usdm:DOGEUSDT".parse().unwrap()];
        let countdown = UsdmCountdown::new(c, &ids);
        countdown.arm(Duration::from_secs(10)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(16)).await;
        let c = &countdown.client;
        let o = c
            .signed(
                Method::Get,
                "/fapi/v1/order",
                &[
                    ("symbol", "DOGEUSDT".into()),
                    ("orderId", order.to_string()),
                ],
            )
            .await
            .unwrap();
        let a = c
            .signed(
                Method::Get,
                "/fapi/v1/algoOrder",
                &[("algoId", algo.to_string())],
            )
            .await
            .unwrap();
        // Clean up whatever is left before asserting.
        let _ = c
            .signed(
                Method::Delete,
                "/fapi/v1/order",
                &[
                    ("symbol", "DOGEUSDT".into()),
                    ("orderId", order.to_string()),
                ],
            )
            .await;
        let _ = c
            .signed(
                Method::Delete,
                "/fapi/v1/algoOrder",
                &[("algoId", algo.to_string())],
            )
            .await;
        countdown.disarm().await.unwrap();
        assert_eq!(o["status"], "CANCELED", "{o}");
        assert_eq!(a["algoStatus"], "CANCELED", "{a}");
    }

    /// Cap 30 000 USDT, BTC close 40 000. The futures account holds BTC
    /// −0.5 (ours or not: 0.5 · 40 000 = 20 000), ETHUSDT 2 (another
    /// bot's: the venue's notional 6 000.5) and XYZUSDC (USDC-margined:
    /// unpriced, 0) = 26 000.5. A short of 0.09 adds 3 600 (29 600.5:
    /// sent); a short of 0.01 more after it is refused (26 000.5 + working
    /// 3 600 + 400 > 30 000).
    #[tokio::test]
    async fn the_account_cap_counts_every_position_by_notional() {
        use crate::account_cap::{AccountCap, OVER_CAP, tests::refused};
        let t = FakeTransport::default();
        let db = TempDb::new().await;
        let cap = AccountCap::new(Notional::new(dec!(30000)), &[btc()])
            .unwrap()
            .with_max_age(Duration::ZERO);
        let mut b = broker(&t, &db).await.with_account_cap(cap);
        // The candle's own align read: books and venue both flat on BTC.
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"0"}]"#);
        b.settle(&candle("40000")).await.unwrap();
        let risk = r#"[{"symbol":"BTCUSDT","positionAmt":"-0.500","notional":"-20010","marginAsset":"USDT"},{"symbol":"ETHUSDT","positionAmt":"2","notional":"6000.5","marginAsset":"USDT"},{"symbol":"XYZUSDC","positionAmt":"1","notional":"99","marginAsset":"USDC"},{"symbol":"SOLUSDT","positionAmt":"0.000","notional":"0","marginAsset":"USDT"}]"#;
        let short = |id: &str, q| order(id, Side::Sell, Size::Base(Qty::new(q)), OrderKind::Market);
        t.reply(200, risk);
        t.reply(200, "[]");
        t.reply(200, "[]");
        t.reply(200, r#"{"orderId":77}"#);
        b.submit(short("o-1", dec!(0.09))).await.unwrap();
        let before = t.sent().len();
        t.reply(200, risk);
        t.reply(200, r#"[{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"tbx-o-1","side":"SELL","origQty":"0.09","executedQty":"0","price":"0","stopPrice":"0","reduceOnly":false,"closePosition":false}]"#);
        t.reply(200, "[]");
        assert_eq!(
            refused(b.submit(short("o-2", dec!(0.01))).await),
            Some(OVER_CAP)
        );
        let paths: Vec<String> = t.sent()[before..].iter().map(|r| r.path.clone()).collect();
        assert_eq!(
            paths,
            [
                "/fapi/v3/positionRisk",
                "/fapi/v1/openOrders",
                "/fapi/v1/openAlgoOrders"
            ]
        );
    }

    /// Futures open orders, BTC close 40 000, the account short 0.5 BTC
    /// (20 000). A foreign buy of 1.5 BTC turns it 1 long: |1| − |−0.5| =
    /// 0.5 more = 20 000; a reduce-only sell and a close-position stop add
    /// nothing; an ETHUSDT buy of 1 at 3 000 (not whitelisted, quoted in
    /// USDT) = 3 000; an untriggered algo sell of 0.1 would grow the short
    /// to 0.6 alone, but not with the buy: the BTC orders together grow
    /// |position| by at most max(|−0.5 + 1.5|, |−0.5 − 0.1|) − 0.5 = 0.5
    /// (20 000, not 24 000: both can't add at once); an XYZUSDC buy
    /// (another quote) is unpriced (0); our own order (venue id 77) is
    /// skipped. 20 000 + 20 000 + 3 000 = 43 000: a 0.05 short (2 000)
    /// fits a 45 000 cap exactly, 0.051 doesn't.
    #[tokio::test]
    async fn every_open_futures_order_counts_by_what_it_grows() {
        use crate::account_cap::{AccountCap, AccountRead, Held, OVER_CAP, tests::refused};
        let regular: Value = serde_json::from_str(r#"[
            {"symbol":"BTCUSDT","orderId":77,"clientOrderId":"tbx-o-1","side":"SELL","origQty":"9","executedQty":"0","price":"0","stopPrice":"0","reduceOnly":false,"closePosition":false},
            {"symbol":"BTCUSDT","orderId":80,"clientOrderId":"web1","side":"BUY","origQty":"2","executedQty":"0.5","price":"39000","stopPrice":"0","reduceOnly":false,"closePosition":false},
            {"symbol":"BTCUSDT","orderId":81,"clientOrderId":"web2","side":"SELL","origQty":"0.2","executedQty":"0","price":"41000","stopPrice":"0","reduceOnly":true,"closePosition":false},
            {"symbol":"ETHUSDT","orderId":82,"clientOrderId":"web3","side":"BUY","origQty":"1","executedQty":"0","price":"3000","stopPrice":"0","reduceOnly":false,"closePosition":false},
            {"symbol":"XYZUSDC","orderId":83,"clientOrderId":"web4","side":"BUY","origQty":"2","executedQty":"0","price":"5","stopPrice":"0","reduceOnly":false,"closePosition":false}
        ]"#).unwrap();
        let algos: Value = serde_json::from_str(r#"[
            {"symbol":"BTCUSDT","algoId":9001,"clientAlgoId":"web5","side":"SELL","quantity":"0.1","price":"0","triggerPrice":"39000","reduceOnly":false,"closePosition":false},
            {"symbol":"BTCUSDT","algoId":9002,"clientAlgoId":"web6","side":"BUY","quantity":"0","price":"0","triggerPrice":"45000","reduceOnly":false,"closePosition":true}
        ]"#).unwrap();
        let i = btc();
        let all: HashMap<InstrumentId, Instrument> = [(i.id.clone(), i.clone())].into();
        let orders = parse_account_orders(&regular, &algos, &all, "USDT").unwrap();
        assert_eq!(orders.len(), 7);
        assert_eq!(orders[5].venue_id, "9001");
        assert_eq!(orders[5].client_id.as_deref(), Some("web5"));
        let mut cap = AccountCap::new(Notional::new(dec!(45000)), std::slice::from_ref(&i))
            .unwrap()
            .with_max_age(Duration::ZERO);
        cap.observe(&candle("40000"));
        let read = AccountRead {
            held: vec![Held::Priced {
                instrument: i.id.clone(),
                qty: dec!(-0.5),
            }],
            orders,
        };
        let own = ["77".to_owned()].into();
        cap.record(cap.begin_read(), Ok(read), &all, &own).unwrap();
        let short = |id: &str, q| order(id, Side::Sell, Size::Base(Qty::new(q)), OrderKind::Market);
        let held = Qty::ZERO;
        assert_eq!(
            refused(
                cap.check(&i, held, &short("o-3", dec!(0.051)), None, [])
                    .await
            ),
            Some(OVER_CAP)
        );
        assert!(
            cap.check(&i, held, &short("o-2", dec!(0.05)), None, [])
                .await
                .is_ok()
        );
    }

    /// Journals `cid` (a buy) with Binance's order id when it has one.
    async fn journal_buy(db: &TempDb, cid: &str, venue_id: Option<i64>) {
        use storage::OrderJournal;
        db.store
            .insert_pending(cid, &btc().id, Side::Buy, Timestamp::from_millis(0))
            .await
            .unwrap();
        if let Some(id) = venue_id {
            db.store.mark_open(cid, id).await.unwrap();
        }
    }

    async fn reconcile_at(
        t: &FakeTransport,
        db: &TempDb,
        phase: Phase,
    ) -> Result<Reconciled, ExchangeError> {
        reconcile(&client(t), &[btc()], &*db.store, phase, Duration::ZERO).await
    }

    async fn held_qty(db: &TempDb) -> Option<Decimal> {
        use storage::HoldingRepository;
        db.store
            .get_holding(&btc().id)
            .await
            .unwrap()
            .map(|p| p.qty().get())
    }

    const NO_ORDER: &str = r#"{"code":-2013,"msg":"Order does not exist."}"#;

    /// Fault matrix 1: a crash between journaling and sending. At the
    /// next start the pending row is neither an algo order nor an order
    /// (`-2013` twice): closed, nothing recovered, no position; the
    /// orphan scan and the position check (flat = flat) find nothing.
    #[tokio::test]
    async fn startup_closes_a_submit_that_never_reached_binance() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        journal_buy(&db, "tbold-o-1", None).await;
        let t = FakeTransport::default();
        t.reply(400, NO_ORDER); // algo lookup by clientAlgoId
        t.reply(400, NO_ORDER); // order lookup by origClientOrderId
        t.reply(200, "[]"); // openOrders
        t.reply(200, "[]"); // openAlgoOrders
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"0"}]"#);
        let r = reconcile_at(&t, &db, Phase::Startup(Orphans::Refuse))
            .await
            .unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 0));
        assert_eq!(
            param(&t.sent()[1].query, "origClientOrderId"),
            Some("tbold-o-1")
        );
        assert_eq!(t.sent().len(), 5);
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
        assert_eq!(held_qty(&db).await, None);
    }

    /// Fault matrix 3: the trade was already booked (a crash beat the
    /// row's close): reconcile reads it again, books nothing twice, and
    /// closes the row; the holding stays 1.
    #[tokio::test]
    async fn a_trade_already_in_the_books_is_not_recovered_again() {
        use storage::{Ledger, OrderJournal};
        let db = TempDb::new().await;
        journal_buy(&db, "tbold-o-8", Some(77)).await;
        let row = trade(9, 77, "BUY", "30000", "1", "12");
        let fill = trade_to_fill(
            &btc(),
            &OrderId::new("tbold-o-8").unwrap(),
            &serde_json::from_str(&row).unwrap(),
        )
        .unwrap();
        db.store
            .record_venue_fill(&fill, &btc(), "9", "tbold-o-8")
            .await
            .unwrap()
            .unwrap();
        let t = FakeTransport::default();
        t.reply(400, NO_ORDER); // not an algo order
        t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"1"}"#);
        t.reply(200, &format!("[{row}]"));
        let r = reconcile_at(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 0));
        assert!(r.fills.is_empty());
        assert_eq!(held_qty(&db).await, Some(dec!(1)));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Fault matrix 4: a limit buy left working with 0.4 of it filled.
    /// Reconcile cancels the rest, waits for the trades to match
    /// `executedQty` (an empty first read), books the 0.4 and closes the
    /// row: the position is what executed, nothing more.
    #[tokio::test]
    async fn a_working_order_is_cancelled_and_its_partial_fill_kept() {
        use storage::OrderJournal;
        let db = TempDb::new().await;
        journal_buy(&db, "tbold-o-7", Some(77)).await;
        let t = FakeTransport::default();
        t.reply(400, NO_ORDER);
        t.reply(
            200,
            r#"{"orderId":77,"status":"PARTIALLY_FILLED","executedQty":"0.4"}"#,
        );
        t.reply(200, r#"{"orderId":77,"status":"CANCELED"}"#); // DELETE
        t.reply(200, "[]"); // trades not caught up yet
        t.reply(
            200,
            r#"{"orderId":77,"status":"CANCELED","executedQty":"0.4"}"#,
        );
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "BUY", "30000", "0.4", "4.8")),
        );
        let r = reconcile_at(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        let del = &t.sent()[2];
        assert_eq!(
            (del.method, del.path.as_str(), param(&del.query, "orderId")),
            (Method::Delete, "/fapi/v1/order", Some("77"))
        );
        assert_eq!(held_qty(&db).await, Some(dec!(0.4)));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }

    /// Fault matrix 5: the order filled as the cancel went out (`-2011`):
    /// not an error; its whole fill (1) is booked once.
    #[tokio::test]
    async fn an_order_that_filled_as_the_cancel_went_out_is_booked_whole() {
        let db = TempDb::new().await;
        journal_buy(&db, "tbold-o-9", Some(77)).await;
        let t = FakeTransport::default();
        t.reply(400, NO_ORDER);
        t.reply(200, r#"{"orderId":77,"status":"NEW","executedQty":"0"}"#);
        t.reply(400, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
        t.reply(200, "[]");
        t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "BUY", "30000", "1", "12")),
        );
        let r = reconcile_at(&t, &db, Phase::Exit).await.unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(held_qty(&db).await, Some(dec!(1)));
    }

    /// Fault matrix 6: the database fails right after Binance filled a
    /// market buy. Settle stops with the storage error, nothing booked,
    /// the row left open; the next start's reconcile books the trade
    /// under the row, closes it, and hands the fill over (for `on_fill`);
    /// the venue's long 1 then equals the books.
    #[tokio::test]
    async fn a_fill_the_books_failed_to_store_is_recovered_at_the_next_start() {
        use crate::test_db::FailingBooks;
        use storage::OrderJournal;
        let db = TempDb::new().await;
        let books = FailingBooks::new(db.store.clone());
        let t = FakeTransport::default();
        let mut b = UsdmBroker::open(
            client(&t),
            vec![btc()],
            "tbrun".into(),
            books.clone(),
            Timestamp::from_millis(RUN_START),
        )
        .await
        .unwrap();
        t.reply(200, r#"{"orderId":77}"#);
        b.submit(order(
            "o-1",
            Side::Buy,
            Size::Base(Qty::new(dec!(1))),
            OrderKind::Market,
        ))
        .await
        .unwrap();
        books.fail_writes(true);
        t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "BUY", "30000", "1", "12")),
        );
        let tick = MarketEvent::SessionOpen {
            venue: bot_core::VenueId::new("binance-usdm").unwrap(),
            ts: Timestamp::from_millis(0),
        };
        let e = b.settle(&tick).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Storage(_)), "{e}");
        assert_eq!(held_qty(&db).await, None);
        assert_eq!(db.store.unfinished_orders().await.unwrap().len(), 1);
        drop(b);

        books.fail_writes(false);
        let t = FakeTransport::default();
        t.reply(400, NO_ORDER); // not an algo order
        t.reply(200, r#"{"orderId":77,"status":"FILLED","executedQty":"1"}"#);
        t.reply(
            200,
            &format!("[{}]", trade(9, 77, "BUY", "30000", "1", "12")),
        );
        t.reply(200, "[]"); // openOrders
        t.reply(200, "[]"); // openAlgoOrders
        t.reply(200, r#"[{"symbol":"BTCUSDT","positionAmt":"1"}]"#);
        let r = reconcile_at(&t, &db, Phase::Startup(Orphans::Refuse))
            .await
            .unwrap();
        assert_eq!((r.orders_closed, r.fills_recovered), (1, 1));
        assert_eq!(r.fills[0].order_id.as_str(), "tbrun-o-1");
        assert_eq!(held_qty(&db).await, Some(dec!(1)));
        assert!(db.store.unfinished_orders().await.unwrap().is_empty());
    }
}
