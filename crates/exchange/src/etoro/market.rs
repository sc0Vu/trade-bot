//! eToro instruments and candles.
//!
//! - [`EtoroClient::instruments`] (and `instrument` for one): `GET
//!   /api/v2/market-data/instruments?symbols=` (exact symbols, a list, one
//!   request per 50; case-insensitive), then the account's
//!   eligibility (`POST /api/v2/trading/info[/demo]/eligibility`) for the
//!   minimum exposure, unit type and whether the real asset can be bought
//!   (`leverageConfigs`: settlement `real`, direction `long`, leverage 1).
//! - [`EtoroClient::history`]: `GET /api/v1/data/instruments/{id}/candles`
//!   by date range (`from` inclusive, `to` exclusive, ≤ 2000 per page,
//!   newest first, cursor), bid side, prices as exact strings. Loaded once
//!   a day (newest bar ~a day old, checked 2026-11-18): history, not live.
//! - [`EtoroClient::recent`]: `GET /api/v1/market-data/instruments/{id}/
//!   history/candles/desc/{interval}/{n}` (≤ 1000), current to the minute,
//!   still-forming bar included (dropped here), prices JSON numbers read
//!   from the text. The live feed's source.
//!
//! Both endpoints serve the same bars, but stamp a daily one differently
//! (checked 2026-12-28 on SPY, AAPL, AAPL.RTH, BTC: 1000 bars each, every
//! one equal in all four prices): the date-range bar opens 17:00 New York
//! (21:00 UTC in summer, 22:00 in winter) and runs to 17:00 the next day;
//! the recent endpoint labels that same bar 00:00 UTC of the day it ends.
//! [`EtoroClient::recent`] restamps it as the date-range endpoint does
//! (`daily_open`), so a live run and a backtest on cached history see one
//! bar with one open time. The forming row is labelled the same way
//! (2026-12-28); were it not, `parse_recent` drops it rather than fail
//! the poll. Hourly bars agree as served (UTC hours); 4h bars
//! from the recent endpoint are UTC 4-hour aggregates of its hourly ones,
//! the date-range endpoint's 4h not compared (it answered 503).
//!
//! [`EtoroClient::history_or_recent`] (what `fetch-data` calls): the
//! date-range endpoint, or, when it answers 5xx (503 for every symbol on
//! 2026-12-27/28), the recent endpoint's newest 1000 daily or hourly bars.
//!
//! Volume is often null (crypto): candles carry volume 0, quote volume 0.

use super::VENUE;
use super::client::{EtoroClient, Pool, ok};
use crate::ExchangeError;
use crate::max::public::raw_decimal;
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, Qty, Symbol, Timestamp, VenueId,
};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::str::FromStr;

/// Rows per page of the date-range candles (eToro's maximum).
const PAGE: usize = 2000;
/// Price step assumed where eToro publishes none.
const FINE_STEP: &str = "0.00000001";
/// Unit step of a fractional instrument: eToro publishes none; every
/// position it opened on the demo account (BTC, ETH, AAPL; 2026-11-18)
/// carried 6 decimals.
const UNIT_STEP: &str = "0.000001";

/// An eToro instrument as the bot trades it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EtoroInstrument {
    pub instrument: Instrument,
    /// eToro's numeric id (every trading and data path uses it).
    pub etoro_id: i64,
    /// eToro's asset type (`Stocks`, `Crypto`, `ETF`, ...).
    pub kind: String,
    /// eToro's `requiresW8Ben`: a real account must have the US tax form
    /// (W-8BEN) on file to trade it (US stocks).
    pub requires_w8ben: bool,
}

fn decode(what: impl Into<String>) -> ExchangeError {
    ExchangeError::Decode(what.into())
}

fn interval_code(i: Interval) -> Result<&'static str, ExchangeError> {
    match i {
        Interval::S1 => Err(ExchangeError::Rejected("eToro serves no 1s candles")),
        other => Ok(other.code()),
    }
}

fn recent_code(i: Interval) -> Result<&'static str, ExchangeError> {
    Ok(match i {
        Interval::M1 => "OneMinute",
        Interval::M5 => "FiveMinutes",
        Interval::M15 => "FifteenMinutes",
        Interval::H1 => "OneHour",
        Interval::H4 => "FourHours",
        Interval::D1 => "OneDay",
        Interval::S1 => return Err(ExchangeError::Rejected("eToro serves no 1s candles")),
    })
}

impl EtoroClient {
    /// eToro's id and type for exact `symbol`.
    pub async fn lookup(&self, symbol: &Symbol) -> Result<(i64, String, String), ExchangeError> {
        let body = self
            .get(
                Pool::MarketData,
                "/api/v2/market-data/instruments",
                &[("symbols", symbol.to_string())],
            )
            .await
            .map_err(|_| unknown(symbol))?;
        let v: Value =
            serde_json::from_str(&body).map_err(|e| decode(format!("instruments: {e}")))?;
        let hit = v["results"]
            .as_array()
            .and_then(|rs| {
                rs.iter().find(|r| {
                    r["symbol"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(symbol.as_str()))
                })
            })
            .ok_or_else(|| unknown(symbol))?;
        let id = hit["instrumentId"]
            .as_i64()
            .ok_or_else(|| decode("instrumentId"))?;
        let kind = hit["type"].as_str().unwrap_or_default().to_owned();
        let display = hit["displayName"].as_str().unwrap_or_default().to_owned();
        Ok((id, kind, display))
    }

    /// Whether eToro instrument `id` can be traded right now
    /// (`isCurrentlyTradable` from the instrument search: false while its
    /// market is closed — a London stock in the US afternoon — checked on
    /// demo 2026-11-18; `isExchangeOpen` means something else and is false
    /// for BTC).
    pub async fn tradable_now(&self, id: i64) -> Result<bool, ExchangeError> {
        let body = self
            .get(
                Pool::MarketData,
                "/api/v1/market-data/search",
                &[
                    ("fields", "instrumentId,isCurrentlyTradable".to_owned()),
                    ("instrumentId", id.to_string()),
                ],
            )
            .await?;
        parse_tradable(&body, id)
    }

    /// Instrument `symbol`'s (eToro id `etoro_id`) cash dividends as eToro
    /// lists them (`historicDividends` of the instrument search, stocks
    /// from 2010; none for ETFs or `.RTH` twins; checked on demo
    /// 2026-12-17), newest first. Amounts are split-adjusted to today's
    /// scale, rounded to 4 places (NVDA's 0.15 of 2018 = 0.0038 after its
    /// 40-for-1): the caller scales them back to the unadjusted bars.
    pub async fn dividends(
        &self,
        symbol: &Symbol,
        etoro_id: i64,
    ) -> Result<Vec<EtoroDividend>, ExchangeError> {
        let body = self
            .get(
                Pool::MarketData,
                "/api/v1/market-data/search",
                &[
                    (
                        "fields",
                        "instrumentId,internalSymbolFull,historicDividends".to_owned(),
                    ),
                    ("instrumentId", etoro_id.to_string()),
                ],
            )
            .await?;
        parse_dividends(&body, symbol)
    }

    /// `symbol` as a tradable instrument for this account (module docs);
    /// [`instruments`](Self::instruments) for one.
    pub async fn instrument(&self, symbol: &Symbol) -> Result<EtoroInstrument, ExchangeError> {
        self.instruments(std::slice::from_ref(symbol))
            .await?
            .pop()
            .ok_or_else(|| unknown(symbol))
    }

    /// `symbols` as tradable instruments for this account, in order, in
    /// three requests per [`BATCH`] symbols (the lookup, the eligibility and
    /// the rates all take lists; checked on demo 2026-11-19), instead of
    /// three per symbol: a startup with many symbols otherwise bursts past
    /// eToro's rate limits.
    pub async fn instruments(
        &self,
        symbols: &[Symbol],
    ) -> Result<Vec<EtoroInstrument>, ExchangeError> {
        let mut out = Vec::with_capacity(symbols.len());
        for chunk in symbols.chunks(BATCH) {
            let list: Vec<String> = chunk.iter().map(Symbol::to_string).collect();
            let body = self
                .get(
                    Pool::MarketData,
                    "/api/v2/market-data/instruments",
                    &[("symbols", list.join(","))],
                )
                .await?;
            let found = parse_lookup(&body, chunk)?;
            let ids: Vec<i64> = found.iter().map(|(_, id, _)| *id).collect();
            let path = self.account().path(
                "/api/v2/trading/info/eligibility",
                "/api/v2/trading/info/demo/eligibility",
            );
            let reply = self
                .post(
                    Pool::Info,
                    &path,
                    &serde_json::json!({"instrumentIds": ids, "currency": "USD"}),
                    &uuid::Uuid::new_v4().to_string(),
                )
                .await?;
            let eligibility = ok(&path, reply)?;
            // Orders, fees and the books are in USD: an instrument priced in
            // another currency (BARC.L in pence, 7203.T in yen) would mix them.
            let ids_text: Vec<String> = ids.iter().map(i64::to_string).collect();
            let rates = self
                .get(
                    Pool::MarketData,
                    "/api/v1/market-data/instruments/rates",
                    &[("instrumentIds", ids_text.join(","))],
                )
                .await?;
            out.extend(assemble(&found, &eligibility, &rates)?);
        }
        Ok(out)
    }

    /// Closed candles of eToro instrument `id` (ours: `instrument`) with
    /// `start <= open_time < end`, oldest first (module docs).
    pub async fn history(
        &self,
        id: i64,
        instrument: &InstrumentId,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        match self
            .history_pages(id, instrument, interval, start, end)
            .await?
        {
            Pages::Served(bars) => Ok(bars),
            Pages::Unavailable(e) => Err(e.into_error()),
        }
    }

    /// [`history`](Self::history), or, when the date-range endpoint answers
    /// 5xx (503 `DEPENDENCY_UNAVAILABLE` for every symbol on 2026-12-27 and
    /// 2026-12-28), the newest [`RECENT_MAX`] bars of the recent endpoint
    /// cut to the range: daily (restamped onto the date-range open, values
    /// identical: checked 2026-12-28) and hourly (identical as served)
    /// only. Other intervals keep the error: the two endpoints' 4h bars
    /// were never compared. [`HistoryFetch::fallback`] says how far back
    /// the stand-in reached; older bars wait for the date-range endpoint.
    pub async fn history_or_recent(
        &self,
        id: i64,
        instrument: &InstrumentId,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<HistoryFetch, ExchangeError> {
        let failed = match self
            .history_pages(id, instrument, interval, start, end)
            .await?
        {
            Pages::Served(candles) => {
                return Ok(HistoryFetch {
                    candles,
                    fallback: None,
                });
            }
            Pages::Unavailable(e) => e,
        };
        if !matches!(interval, Interval::D1 | Interval::H1) {
            return Err(failed.into_error());
        }
        let (bars, served) = self
            .recent_closed(id, instrument, interval, RECENT_MAX)
            .await?;
        let fallback = RecentFallback {
            status: failed.status,
            oldest: bars.first().map(|c| c.open_time),
            exhausted: served < RECENT_MAX,
        };
        let candles = bars
            .into_iter()
            .filter(|c| start <= c.open_time && c.open_time < end)
            .collect();
        Ok(HistoryFetch {
            candles,
            fallback: Some(fallback),
        })
    }

    /// The date-range endpoint's bars for the range, or the 5xx it
    /// answered (any other non-2xx is an error).
    async fn history_pages(
        &self,
        id: i64,
        instrument: &InstrumentId,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Pages, ExchangeError> {
        let code = interval_code(interval)?;
        let bar = interval.as_millis();
        let now = now_millis();
        let path = format!("/api/v1/data/instruments/{id}/candles");
        let mut out = Vec::new();
        let mut from = start.as_millis();
        // One request per window of PAGE bars (eToro also caps a slice at
        // 10,080 periods): no cursor needed within it.
        while from < end.as_millis() {
            let to = (from + bar * PAGE as i64).min(end.as_millis());
            let reply = self
                .get_reply(
                    Pool::MarketData,
                    &path,
                    &[
                        ("interval", code.to_owned()),
                        ("from", iso(from)),
                        ("to", iso(to)),
                        ("limit", PAGE.to_string()),
                        ("side", "bid".to_owned()),
                    ],
                )
                .await?;
            if reply.status >= 500 {
                return Ok(Pages::Unavailable(Unavailable {
                    path,
                    status: reply.status,
                    body: reply.body,
                }));
            }
            let body = ok(&path, reply)?;
            let mut page = parse_history(&body, instrument, interval)?;
            page.retain(|c| c.close_time.as_millis() < now && c.open_time.as_millis() < to);
            out.extend(page);
            from = to;
        }
        out.sort_by_key(|c| c.open_time);
        out.dedup_by_key(|c| c.open_time);
        Ok(Pages::Served(out))
    }

    /// The newest `n` (≤ 1000) closed candles of eToro instrument `id`,
    /// oldest first: the still-forming bar is dropped.
    pub async fn recent(
        &self,
        id: i64,
        instrument: &InstrumentId,
        interval: Interval,
        n: usize,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let (mut bars, _) = self
            .recent_closed(id, instrument, interval, (n + 1).min(RECENT_MAX))
            .await?;
        let drop = bars.len().saturating_sub(n);
        bars.drain(..drop);
        Ok(bars)
    }

    /// The closed bars among the newest `ask` the recent endpoint serves,
    /// oldest first, and how many rows it served (forming bar included).
    async fn recent_closed(
        &self,
        id: i64,
        instrument: &InstrumentId,
        interval: Interval,
        ask: usize,
    ) -> Result<(Vec<Candle>, usize), ExchangeError> {
        let code = recent_code(interval)?;
        let body = self
            .get(
                Pool::MarketData,
                &format!("/api/v1/market-data/instruments/{id}/history/candles/desc/{code}/{ask}"),
                &[],
            )
            .await?;
        let now = now_millis();
        let (mut bars, served) = parse_recent(&body, instrument, interval, now)?;
        bars.retain(|c| closed_by(c, now));
        bars.sort_by_key(|c| c.open_time);
        Ok((bars, served))
    }
}

/// Most bars the recent endpoint serves in one request.
pub const RECENT_MAX: usize = 1000;

/// What [`EtoroClient::history_or_recent`] got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryFetch {
    /// Closed bars in the range asked, oldest first.
    pub candles: Vec<Candle>,
    /// Set when the recent endpoint stood in for the date-range one.
    pub fallback: Option<RecentFallback>,
}

/// How far the recent endpoint reached when it stood in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentFallback {
    /// The 5xx status the date-range endpoint answered.
    pub status: u16,
    /// Open time of the oldest closed bar served, before the cut to the
    /// range asked; `None`: none served.
    pub oldest: Option<Timestamp>,
    /// Fewer rows served than asked: the instrument has no older bars, so
    /// nothing before `oldest` is missing.
    pub exhausted: bool,
}

/// A date-range reply, or the server error that stopped it.
enum Pages {
    Served(Vec<Candle>),
    Unavailable(Unavailable),
}

struct Unavailable {
    path: String,
    status: u16,
    body: String,
}

impl Unavailable {
    /// The error [`ok`] gives any non-2xx reply.
    fn into_error(self) -> ExchangeError {
        ExchangeError::Http(format!(
            "{}: HTTP {}: {}",
            self.path, self.status, self.body
        ))
    }
}

/// eToro's live bid and ask for one instrument (`GET
/// /api/v2/market-data/rates`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EtoroQuote {
    pub etoro_id: i64,
    pub bid: Decimal,
    pub ask: Decimal,
    /// When eToro priced it (UTC ms); an old one = market closed.
    pub at: i64,
    /// `quoteType: realtime` (else `delayed`). Demo and real-account
    /// keys both got `realtime` for stocks and crypto, 2026-12-07.
    pub realtime: bool,
}

/// One line of eToro's what-if cost breakdown (`POST
/// /api/v2/trading/info[/demo]/costs`), in USD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EtoroCost {
    /// `markup`, `marketSpread`, `transactionFee`, `overnightFee`,
    /// `overWeekendFee`, `sdrt`. A line may be absent: BTC's had no
    /// `marketSpread`, only a 0.99% `transactionFee` (demo, 2026-12-07).
    pub kind: String,
    pub value: Decimal,
}

/// How eToro charges an order on one real asset, as [`EtoroClient::order_fee`]
/// measured it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EtoroFee {
    /// The same USD amount whatever the order's size (stocks, ETFs: $1).
    PerOrder(Decimal),
    /// A fraction of the amount (crypto: 0.0099).
    Rate(Decimal),
}

/// The two what-if amounts [`EtoroClient::order_fee`] prices (USD).
pub const FEE_PROBE_AMOUNTS: [i64; 2] = [1_000, 10_000];

impl EtoroClient {
    /// Bid and ask of `ids` now (at most 1000), in one request; an id eToro
    /// has no price for is left out (HTTP 206).
    pub async fn quotes(&self, ids: &[i64]) -> Result<Vec<EtoroQuote>, ExchangeError> {
        let list: Vec<String> = ids.iter().map(i64::to_string).collect();
        let body = self
            .get(
                Pool::MarketData,
                "/api/v2/market-data/rates",
                &[("instrumentIds", list.join(","))],
            )
            .await?;
        parse_quotes(&body)
    }

    /// What eToro would charge, in USD, to open a 1x real-asset market buy
    /// of `amount` USD of `etoro_id` now: the spread it pays
    /// (`marketSpread`), its fee, markup, overnight fees. Places nothing.
    /// Checked on demo 2026-12-07: `marketSpread` ≈ amount × quoted
    /// spread / ask ($1.21 on $1,000 of AAPL at 12 bps; $0.58–0.60 vs
    /// $0.61 from a fresh quote). Crypto has no `marketSpread` line.
    pub async fn buy_costs(
        &self,
        etoro_id: i64,
        amount: Decimal,
    ) -> Result<Vec<EtoroCost>, ExchangeError> {
        let amount = serde_json::Number::from_str(&amount.normalize().to_string())
            .map_err(|_| decode("costs: amount"))?;
        let body = serde_json::json!({
            "action": "open", "transaction": "buy", "instrumentId": etoro_id,
            "settlementType": "real", "leverage": 1, "orderType": "mkt",
            "amount": amount, "orderCurrency": "usd",
        });
        let path = self.account().path(
            "/api/v2/trading/info/costs",
            "/api/v2/trading/info/demo/costs",
        );
        let reply = self
            .post(Pool::Info, &path, &body, &uuid::Uuid::new_v4().to_string())
            .await?;
        parse_costs(&ok(&path, reply)?)
    }

    /// eToro's fee on an order of `etoro_id`'s real asset, from what-if
    /// buys of [`FEE_PROBE_AMOUNTS`] (places nothing): see [`fee_structure`].
    /// The endpoint prices openings only, so a close is assumed to pay the
    /// same (unverified; the demo's $1 stock closes agree). What the key's
    /// account pays: a demo key reads demo's schedule.
    pub async fn order_fee(&self, etoro_id: i64) -> Result<EtoroFee, ExchangeError> {
        let [small, large] = FEE_PROBE_AMOUNTS;
        let a = self.buy_costs(etoro_id, Decimal::from(small)).await?;
        let b = self.buy_costs(etoro_id, Decimal::from(large)).await?;
        fee_structure(&a, &b)
    }
}

/// The fee structure behind two what-if replies for [`FEE_PROBE_AMOUNTS`]:
/// the same `transactionFee` at both → [`EtoroFee::PerOrder`] (no line = 0);
/// ten times as much, to the cent → [`EtoroFee::Rate`] (from the larger,
/// more exact one). Anything else is refused, not guessed.
pub fn fee_structure(small: &[EtoroCost], large: &[EtoroCost]) -> Result<EtoroFee, ExchangeError> {
    let fee = |c: &[EtoroCost]| {
        c.iter()
            .filter(|l| l.kind == "transactionFee")
            .map(|l| l.value)
            .sum::<Decimal>()
    };
    let (a, b) = (fee(small), fee(large));
    let [lo, hi] = FEE_PROBE_AMOUNTS.map(Decimal::from);
    if a == b {
        return Ok(EtoroFee::PerOrder(a));
    }
    let rate = b / hi;
    if (rate * lo - a).abs() <= Decimal::new(1, 2) {
        return Ok(EtoroFee::Rate(rate));
    }
    Err(decode(format!(
        "costs: transactionFee {a} on {lo} and {b} on {hi} is neither flat nor a rate"
    )))
}

/// A v2 rates reply → quotes (numbers read exactly from the text).
pub(crate) fn parse_quotes(body: &str) -> Result<Vec<EtoroQuote>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        instrument_id: i64,
        #[serde(borrow)]
        bid: &'a RawValue,
        #[serde(borrow)]
        ask: &'a RawValue,
        date: String,
        #[serde(default)]
        quote_type: String,
    }
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow, default)]
        results: Vec<Row<'a>>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("rates: {e}")))?;
    r.results
        .into_iter()
        .map(|q| {
            Ok(EtoroQuote {
                etoro_id: q.instrument_id,
                bid: raw_decimal(q.bid, "bid")?,
                ask: raw_decimal(q.ask, "ask")?,
                at: parse_iso(&q.date)?,
                realtime: q.quote_type.eq_ignore_ascii_case("realtime"),
            })
        })
        .collect()
}

/// A what-if costs reply → its lines (`value`; eToro's older docs named
/// it `amount`).
pub(crate) fn parse_costs(body: &str) -> Result<Vec<EtoroCost>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Line<'a> {
        cost_type: String,
        #[serde(borrow, alias = "amount")]
        value: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow)]
        costs: Vec<Line<'a>>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("costs: {e}")))?;
    r.costs
        .into_iter()
        .map(|c| {
            Ok(EtoroCost {
                value: raw_decimal(c.value, &c.cost_type)?,
                kind: c.cost_type,
            })
        })
        .collect()
}

fn unknown(symbol: &Symbol) -> ExchangeError {
    ExchangeError::UnknownInstrument(InstrumentId::new(
        VenueId::new(VENUE).unwrap_or_else(|_| unreachable!("valid venue id")),
        symbol.clone(),
    ))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Symbols per batched instrument lookup.
pub const BATCH: usize = 50;

/// eToro's id and type for each of `symbols` from one instruments reply
/// (exact symbol, ignoring case), in order; one missing = unknown.
pub(crate) fn parse_lookup(
    body: &str,
    symbols: &[Symbol],
) -> Result<Vec<(Symbol, i64, String)>, ExchangeError> {
    let v: Value = serde_json::from_str(body).map_err(|e| decode(format!("instruments: {e}")))?;
    let results = v["results"]
        .as_array()
        .ok_or_else(|| decode("instruments: no results"))?;
    symbols
        .iter()
        .map(|symbol| {
            let hit = results
                .iter()
                .find(|r| {
                    r["symbol"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(symbol.as_str()))
                })
                .ok_or_else(|| unknown(symbol))?;
            let id = hit["instrumentId"]
                .as_i64()
                .ok_or_else(|| decode("instrumentId"))?;
            let kind = hit["type"].as_str().unwrap_or_default().to_owned();
            Ok((symbol.clone(), id, kind))
        })
        .collect()
}

/// The instruments of one batch from its eligibility and rates replies.
pub(crate) fn assemble(
    found: &[(Symbol, i64, String)],
    eligibility: &str,
    rates: &str,
) -> Result<Vec<EtoroInstrument>, ExchangeError> {
    found
        .iter()
        .map(|(symbol, id, kind)| {
            let inst = parse_instrument(eligibility, symbol, *id, kind.clone())?;
            if !usd_priced(rates, *id)? {
                return Err(ExchangeError::Rejected(
                    "this eToro instrument is priced in a currency other than USD (not supported yet)",
                ));
            }
            Ok(inst)
        })
        .collect()
}

/// An eligibility reply → the instrument (module docs).
pub(crate) fn parse_instrument(
    body: &str,
    symbol: &Symbol,
    id: i64,
    kind: String,
) -> Result<EtoroInstrument, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply<'a> {
        #[serde(borrow)]
        eligibilities: Vec<Elig<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Elig<'a> {
        instrument_id: i64,
        #[serde(borrow)]
        min_position_exposure: &'a RawValue,
        allow_open_position: bool,
        #[serde(default)]
        requires_w8_ben: Option<bool>,
        units_quantity_type: String,
        leverage_configs: Vec<Config>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Config {
        settlement_type: String,
        direction: String,
        leverage_values: Vec<i64>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("eligibility: {e}")))?;
    let e = r
        .eligibilities
        .into_iter()
        .find(|e| e.instrument_id == id)
        .ok_or_else(|| unknown(symbol))?;
    // Casing differs between docs and replies: compare ignoring it.
    let real_long = e.leverage_configs.iter().any(|c| {
        c.settlement_type.eq_ignore_ascii_case("real")
            && c.direction.eq_ignore_ascii_case("long")
            && c.leverage_values.contains(&1)
    });
    if !real_long || !e.allow_open_position {
        return Err(ExchangeError::Rejected(
            "this eToro instrument can't be bought as the real asset (only as a CFD)",
        ));
    }
    let fine = Decimal::from_str(FINE_STEP).map_err(|_| decode("step"))?;
    let lot = if e
        .units_quantity_type
        .to_ascii_lowercase()
        .starts_with("fraction")
    {
        Decimal::from_str(UNIT_STEP).map_err(|_| decode("step"))?
    } else {
        Decimal::ONE
    };
    let instrument = Instrument::new(InstrumentSpec {
        id: InstrumentId::new(
            VenueId::new(VENUE).map_err(|e| decode(e.to_string()))?,
            symbol.clone(),
        ),
        class: AssetClass::Spot,
        base: Asset::new(symbol.as_str()).map_err(|e| decode(e.to_string()))?,
        quote: Asset::new("USD").map_err(|e| decode(e.to_string()))?,
        tick_size: Price::new(fine),
        lot_size: Qty::new(lot),
        min_qty: Qty::new(lot),
        min_notional: Notional::new(raw_decimal(e.min_position_exposure, "minPositionExposure")?),
        price_band: None,
        max_open_orders: None,
        max_open_stops: None,
    })
    .map_err(|e| decode(e.to_string()))?;
    Ok(EtoroInstrument {
        instrument,
        etoro_id: id,
        kind,
        requires_w8ben: e.requires_w8_ben.unwrap_or(false),
    })
}

/// Whether a rates reply prices instrument `id` in USD: both conversion
/// rates exactly 1 (BARC.L: 0.013219, pence → USD; checked 2026-11-18).
pub(crate) fn usd_priced(body: &str, id: i64) -> Result<bool, ExchangeError> {
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow)]
        rates: Vec<Rate<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Rate<'a> {
        #[serde(rename = "instrumentID")]
        instrument_id: i64,
        #[serde(borrow)]
        conversion_rate_ask: &'a RawValue,
        #[serde(borrow)]
        conversion_rate_bid: &'a RawValue,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("rates: {e}")))?;
    let rate = r
        .rates
        .iter()
        .find(|x| x.instrument_id == id)
        .ok_or_else(|| decode(format!("rates: none for instrument {id}")))?;
    Ok(
        raw_decimal(rate.conversion_rate_ask, "conversionRateAsk")? == Decimal::ONE
            && raw_decimal(rate.conversion_rate_bid, "conversionRateBid")? == Decimal::ONE,
    )
}

/// One cash dividend as eToro lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EtoroDividend {
    /// Ex-dividend date, `YYYY-MM-DD`.
    pub ex_date: String,
    /// The entitlement cut: the ex-date's 00:00 UTC (whoever held
    /// through the day before is paid).
    pub at: Timestamp,
    /// Per share, split-adjusted to today's scale (see
    /// [`EtoroClient::dividends`]).
    pub amount: Decimal,
    /// `OrdinaryDividend`, `ExtraDividend`, …
    pub kind: String,
}

/// A search reply → `symbol`'s dividends (the item whose
/// `internalSymbolFull` is exactly `symbol`: the search also matches by
/// prefix; eToro repeats `instrumentId` in each item, so it isn't read).
/// No such item or no list: none. Amounts read from the raw text (never
/// through a float); a currency other than USD is refused.
pub(crate) fn parse_dividends(
    body: &str,
    symbol: &Symbol,
) -> Result<Vec<EtoroDividend>, ExchangeError> {
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow, default)]
        items: Vec<Item<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item<'a> {
        internal_symbol_full: Option<String>,
        #[serde(borrow, default)]
        historic_dividends: Vec<Row<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        #[serde(borrow)]
        dividend_amount: &'a RawValue,
        currency: Option<String>,
        ex_date: String,
        #[serde(rename = "type")]
        kind: Option<String>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("search: {e}")))?;
    let Some(item) = r
        .items
        .into_iter()
        .find(|i| i.internal_symbol_full.as_deref() == Some(symbol.as_str()))
    else {
        return Ok(Vec::new());
    };
    item.historic_dividends
        .into_iter()
        .map(|d| {
            if d.currency.as_deref().is_some_and(|c| c != "USD") {
                return Err(decode(format!(
                    "{symbol}: dividend of {} in {:?}",
                    d.ex_date, d.currency
                )));
            }
            let at = ex_date_cut(&d.ex_date)
                .ok_or_else(|| decode(format!("{symbol}: ex-date {:?}", d.ex_date)))?;
            Ok(EtoroDividend {
                at,
                amount: raw_decimal(d.dividend_amount, "dividendAmount")?,
                ex_date: d.ex_date,
                kind: d.kind.unwrap_or_default(),
            })
        })
        .collect()
}

/// `YYYY-MM-DD` → its 00:00 UTC (Hinnant's days_from_civil); `None` if
/// not a real date.
pub fn ex_date_cut(s: &str) -> Option<Timestamp> {
    let mut p = s.split('-');
    let (y, m, d): (i64, i64, i64) = (
        p.next()?.parse().ok()?,
        p.next()?.parse().ok()?,
        p.next()?.parse().ok()?,
    );
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days_in = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if p.next().is_some() || !(1..=12).contains(&m) || d < 1 || d > days_in[(m - 1) as usize] {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(Timestamp::from_millis(days * 86_400_000))
}

/// A search reply → instrument `id`'s `isCurrentlyTradable`.
pub(crate) fn parse_tradable(body: &str, id: i64) -> Result<bool, ExchangeError> {
    let v: Value = serde_json::from_str(body).map_err(|e| decode(format!("search: {e}")))?;
    v["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|i| i["instrumentId"].as_i64() == Some(id))
        })
        .and_then(|i| i["isCurrentlyTradable"].as_bool())
        .ok_or_else(|| decode(format!("search: no tradability for instrument {id}")))
}

fn candle(
    instrument: &InstrumentId,
    interval: Interval,
    open_ms: i64,
    [o, h, l, c]: [Decimal; 4],
    volume: Decimal,
) -> Result<Candle, ExchangeError> {
    Candle::new(CandleSpec {
        instrument: instrument.clone(),
        interval,
        open_time: Timestamp::from_millis(open_ms),
        close_time: Timestamp::from_millis(open_ms + interval.as_millis() - 1),
        open: Price::new(o),
        high: Price::new(h),
        low: Price::new(l),
        close: Price::new(c),
        volume: Qty::new(volume),
        quote_volume: Notional::ZERO,
    })
    .map_err(|e| decode(e.to_string()))
}

/// A date-range page (prices strings, newest first).
pub(crate) fn parse_history(
    body: &str,
    instrument: &InstrumentId,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    let v: Value = serde_json::from_str(body).map_err(|e| decode(format!("candles: {e}")))?;
    let rows = v["results"]
        .as_array()
        .ok_or_else(|| decode("candles: no results"))?;
    rows.iter()
        .map(|r| {
            let d = |k: &str| {
                r[k].as_str()
                    .and_then(|s| Decimal::from_str_exact(s).ok())
                    .ok_or_else(|| decode(format!("candle {k}")))
            };
            let t = r["time"].as_str().ok_or_else(|| decode("candle time"))?;
            let volume = r["volume"]
                .as_str()
                .and_then(|s| Decimal::from_str_exact(s).ok())
                .unwrap_or(Decimal::ZERO);
            candle(
                instrument,
                interval,
                parse_iso(t)?,
                [d("open")?, d("high")?, d("low")?, d("close")?],
                volume,
            )
        })
        .collect()
}

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// UTC ms of 17:00 New York on UTC day number `day` (days since
/// 1970-01-01): 21:00 UTC on daylight time, else 22:00. The clocks change
/// at 2:00 local, so 17:00 on a switch day is already on the new time.
fn new_york_five_pm(day: i64) -> i64 {
    let summer = day * DAY_MS + 21 * HOUR_MS;
    if crate::paper::us_daylight_saving(summer) {
        summer
    } else {
        summer + HOUR_MS
    }
}

/// Open time, as the date-range endpoint stamps it, of the daily bar the
/// recent endpoint labels `label` (00:00 UTC of the day the bar ends):
/// 17:00 New York the day before (module docs). A label not at midnight
/// is refused: eToro changed its stamping, and a guess would put live and
/// backtest bars apart again.
pub(crate) fn daily_open(label: i64) -> Result<i64, ExchangeError> {
    if label.rem_euclid(DAY_MS) != 0 {
        return Err(decode(format!(
            "daily candle at {} is not at 00:00 UTC",
            iso(label)
        )));
    }
    Ok(new_york_five_pm(label.div_euclid(DAY_MS) - 1))
}

/// Whether `c` is over at `now` (ms). A daily bar ends at 17:00 New York,
/// which across a clock change is 23 or 25 hours after it opened while
/// its `close_time` is open + 1 day − 1 ms, as the date-range endpoint's
/// bars are stamped: it must be past both, else a 25-hour bar (BTC, the
/// Sunday clocks go back) would be taken an hour before its last trade.
pub(crate) fn closed_by(c: &Candle, now: i64) -> bool {
    let stamped = c.close_time.as_millis() < now;
    if c.interval != Interval::D1 {
        return stamped;
    }
    stamped && new_york_five_pm(c.open_time.as_millis().div_euclid(DAY_MS) + 1) <= now
}

/// Start of the daily bar forming at `now`: the latest 17:00 New York at
/// or before it.
fn forming_daily_open(now: i64) -> i64 {
    let today = new_york_five_pm(now.div_euclid(DAY_MS));
    if today <= now {
        today
    } else {
        new_york_five_pm(now.div_euclid(DAY_MS) - 1)
    }
}

/// A recent-candles reply (prices JSON numbers, read from the text) as of
/// `now` (ms), and how many rows it served; a daily bar restamped by
/// [`daily_open`]. A daily row whose label is not at 00:00 UTC is refused
/// only if it could be a closed bar: one labelled inside the bar forming at
/// `now` (or later) is that forming bar, which the caller drops anyway, so
/// it is dropped here (debug log) rather than failing every poll over a bar
/// nobody reads. Rows served counts it.
pub(crate) fn parse_recent(
    body: &str,
    instrument: &InstrumentId,
    interval: Interval,
    now: i64,
) -> Result<(Vec<Candle>, usize), ExchangeError> {
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow)]
        candles: Vec<Group<'a>>,
    }
    #[derive(Deserialize)]
    struct Group<'a> {
        #[serde(borrow)]
        candles: Vec<Row<'a>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        from_date: String,
        #[serde(borrow)]
        open: &'a RawValue,
        #[serde(borrow)]
        high: &'a RawValue,
        #[serde(borrow)]
        low: &'a RawValue,
        #[serde(borrow)]
        close: &'a RawValue,
        #[serde(borrow, default)]
        volume: Option<&'a RawValue>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("candles: {e}")))?;
    let mut out = Vec::new();
    let mut served = 0;
    for g in r.candles {
        for row in g.candles {
            served += 1;
            let volume = match row.volume {
                Some(v) if v.get() != "null" => raw_decimal(v, "volume")?,
                _ => Decimal::ZERO,
            };
            let from = parse_iso(&row.from_date)?;
            let open = if interval == Interval::D1 {
                if from.rem_euclid(DAY_MS) != 0 && from >= forming_daily_open(now) {
                    tracing::debug!(
                        instrument = %instrument,
                        label = %iso(from),
                        "forming daily candle not labelled at 00:00 UTC: dropped"
                    );
                    continue;
                }
                daily_open(from)?
            } else {
                from
            };
            out.push(candle(
                instrument,
                interval,
                open,
                [
                    raw_decimal(row.open, "open")?,
                    raw_decimal(row.high, "high")?,
                    raw_decimal(row.low, "low")?,
                    raw_decimal(row.close, "close")?,
                ],
                volume,
            )?);
        }
    }
    Ok((out, served))
}

/// `YYYY-MM-DDTHH:MM:SSZ` of a UTC millisecond time.
pub fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// UTC milliseconds of `YYYY-MM-DDTHH:MM:SS[.fff…][Z]` (eToro's times).
pub(crate) fn parse_iso(s: &str) -> Result<i64, ExchangeError> {
    let bad = || decode(format!("time {s:?}"));
    let s = s.trim_end_matches('Z');
    let (date, time) = s.split_once('T').ok_or_else(bad)?;
    let mut d = date.split('-').map(|p| p.parse::<i64>());
    let (y, m, dd) = match (d.next(), d.next(), d.next()) {
        (Some(Ok(y)), Some(Ok(m)), Some(Ok(dd))) => (y, m, dd),
        _ => return Err(bad()),
    };
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.split(':').map(|p| p.parse::<i64>());
    let (h, mi, se) = match (t.next(), t.next(), t.next()) {
        (Some(Ok(h)), Some(Ok(mi)), Some(Ok(se))) => (h, mi, se),
        _ => return Err(bad()),
    };
    let ms = if frac.is_empty() {
        0
    } else {
        format!("{:0<3}", &frac[..frac.len().min(3)])
            .parse::<i64>()
            .map_err(|_| bad())?
    };
    Ok(((days_from_civil(y, m, dd) * 86_400 + h * 3600 + mi * 60 + se) * 1000) + ms)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day count since 1970-01-01 (Hinnant).
fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live: quotes and a what-if cost on the demo account agree: the
    /// spread eToro charges a $1,000 buy is about amount × (ask − bid) /
    /// ask (`cargo test -p exchange live_quotes_and_costs -- --ignored
    /// --nocapture`, keys from env). Places nothing.
    #[tokio::test]
    #[ignore = "needs eToro demo keys and network"]
    async fn live_quotes_and_costs() {
        let c = EtoroClient::new(
            super::super::REST_URL,
            super::super::EtoroKeys::from_env().unwrap(),
            super::super::Account::Demo,
            std::time::Duration::from_secs(10),
        );
        // AAPL (24/5): BTC's costs carry no spread line, only a 0.99% fee.
        let q = c.quotes(&[1001]).await.unwrap();
        let costs = c
            .buy_costs(1001, rust_decimal_macros::dec!(1000))
            .await
            .unwrap();
        let spread = costs
            .iter()
            .find(|c| c.kind == "marketSpread")
            .map_or(Decimal::ZERO, |c| c.value);
        let quoted = rust_decimal_macros::dec!(1000) * (q[0].ask - q[0].bid) / q[0].ask;
        println!("quote {q:?}\ncosts {costs:?}\nquoted spread on $1000 {quoted}");
        assert!(q[0].realtime);
        // Quotes can lag a minute or two overnight (2026-12-07: $0.58
        // charged vs $0.81 from a 2-min-old quote, $0.61 from a fresh one).
        assert!(spread > Decimal::ZERO);
        assert!(
            (spread - quoted).abs() <= quoted / Decimal::TWO,
            "{spread} vs {quoted}"
        );
    }

    /// The demo reply of 2026-12-07 10:40 UTC, trimmed: exact decimals,
    /// eToro's zone-less UTC time, the quote type.
    #[test]
    fn quotes_from_v2_rates() {
        let body = r#"{"results":[{"instrumentId":1001,"bid":346.75,"ask":346.89,"date":"2026-12-07T10:39:58.727","quoteType":"realtime"},{"instrumentId":3000,"bid":727.37,"ask":727.44,"date":"2026-12-07T10:40:00.043","quoteType":"delayed"}]}"#;
        let q = parse_quotes(body).unwrap();
        assert_eq!(
            q[0],
            EtoroQuote {
                etoro_id: 1001,
                bid: rust_decimal_macros::dec!(346.75),
                ask: rust_decimal_macros::dec!(346.89),
                // 2026-12-07T10:39:58.727Z (Python: 1796639998727).
                at: 1_796_639_998_727,
                realtime: true,
            }
        );
        assert!(!q[1].realtime);
    }

    fn fee_line(v: Decimal) -> Vec<EtoroCost> {
        vec![EtoroCost {
            kind: "transactionFee".into(),
            value: v,
        }]
    }

    /// AAPL on demo: $1 at any amount. BTC: 0.99% (9.90 on 1,000, 99.00 on
    /// 10,000). No fee line at all = free. 1 then 5 = neither: refused.
    #[test]
    fn fee_structure_tells_flat_from_rate() {
        use rust_decimal_macros::dec;
        assert_eq!(
            fee_structure(&fee_line(dec!(1.0)), &fee_line(dec!(1.0))).unwrap(),
            EtoroFee::PerOrder(dec!(1))
        );
        assert_eq!(
            fee_structure(&fee_line(dec!(9.90)), &fee_line(dec!(99.00))).unwrap(),
            EtoroFee::Rate(dec!(0.0099))
        );
        assert_eq!(
            fee_structure(&[], &[]).unwrap(),
            EtoroFee::PerOrder(dec!(0))
        );
        assert!(fee_structure(&fee_line(dec!(1)), &fee_line(dec!(5))).is_err());
    }

    /// The demo reply for a $1,000 AAPL buy (2026-12-07 08:55 UTC); a
    /// line under the older `amount` name reads the same.
    #[test]
    fn costs_from_what_if() {
        let body = r#"{"instrumentId":1001,"symbol":"AAPL","costs":[{"costType":"transactionFee","currency":"USD","value":1.0},{"costType":"markup","currency":"USD","value":0.0},{"costType":"marketSpread","currency":"USD","value":1.21},{"costType":"overnightFee","currency":"USD","amount":0.0}],"lastUpdated":"2026-12-07T08:54:59.7596864Z"}"#;
        let c = parse_costs(body).unwrap();
        let spread = c.iter().find(|c| c.kind == "marketSpread").unwrap();
        assert_eq!(spread.value, rust_decimal_macros::dec!(1.21));
        assert_eq!(c.len(), 4);
        assert_eq!(c[3].value, Decimal::ZERO);
    }
    use rust_decimal_macros::dec;

    fn aapl() -> InstrumentId {
        "etoro:AAPL".parse().unwrap()
    }

    #[test]
    fn iso_times_round_trip() {
        // 2026-11-17T04:00:00Z = 1,794,888,000,000 ms.
        assert_eq!(
            parse_iso("2026-11-17T04:00:00Z").unwrap(),
            1_794_888_000_000
        );
        assert_eq!(iso(1_794_888_000_000), "2026-11-17T04:00:00Z");
        assert_eq!(
            parse_iso("2026-11-17T18:03:30.297").unwrap(),
            1_794_938_610_297
        );
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            parse_iso("2024-02-29T00:00:00Z").unwrap(),
            1_709_164_800_000
        );
        assert!(parse_iso("yesterday").is_err());
    }

    /// AAPL's demo eligibility as returned 2026-11-18 (trimmed): real long
    /// at 1x, fractional units, $10 minimum → lot 1e-6 (observed), min notional 10.
    /// BTC.Fut-like: CFD only → refused.
    #[test]
    fn eligibility_makes_a_real_asset_instrument() {
        let body = r#"{"currency":"usd","eligibilities":[{"instrumentId":1001,"symbol":"AAPL","minPositionExposure":10.0,"maxUnitsPerOrder":5841.0,"allowOpenPosition":true,"unitsQuantityType":"fractional","leverageConfigs":[{"settlementType":"real","direction":"long","leverageValues":[1]},{"settlementType":"cfd","direction":"short","leverageValues":[1,2,5]}]}]}"#;
        let e = parse_instrument(body, &"AAPL".parse().unwrap(), 1001, "Stocks".into()).unwrap();
        let i = &e.instrument;
        assert_eq!(i.id, aapl());
        assert_eq!(i.class, AssetClass::Spot);
        assert_eq!(i.quote.as_str(), "USD");
        assert_eq!(
            (i.lot_size.get(), i.min_notional.get()),
            (dec!(0.000001), dec!(10))
        );
        assert_eq!(e.etoro_id, 1001);
        assert!(!e.requires_w8ben);
        let w8 = body.replace(
            r#""allowOpenPosition":true"#,
            r#""allowOpenPosition":true,"requiresW8Ben":true"#,
        );
        assert!(
            parse_instrument(&w8, &"AAPL".parse().unwrap(), 1001, "Stocks".into())
                .unwrap()
                .requires_w8ben
        );
        let cfd = r#"{"eligibilities":[{"instrumentId":315,"minPositionExposure":50,"allowOpenPosition":true,"unitsQuantityType":"Whole","leverageConfigs":[{"settlementType":"CFD","direction":"LONG","leverageValues":[2,5]}]}]}"#;
        assert!(parse_instrument(cfd, &"BTCFUT".parse().unwrap(), 315, "CFD".into()).is_err());
    }

    /// Real replies (2026-11-18): date-range bars carry strings, recent
    /// bars numbers; both exact; volume null → 0; close = open + 1h − 1ms.
    #[test]
    fn candles_are_read_exactly() {
        let hist = r#"{"instrumentId":100000,"interval":"1h","results":[{"time":"2026-11-17T04:00:00Z","open":"64995.87","high":"65034.96","low":"64852.25","close":"64981.57","volume":null}]}"#;
        let c = &parse_history(hist, &aapl(), Interval::H1).unwrap()[0];
        assert_eq!(c.open.get(), dec!(64995.87));
        assert_eq!(c.close_time.as_millis(), 1_794_888_000_000 + 3_600_000 - 1);
        assert_eq!(c.volume.get(), dec!(0));
        let recent = r#"{"interval":"OneMinute","candles":[{"instrumentId":1001,"candles":[{"instrumentID":1001,"fromDate":"2026-11-17T18:04:00Z","open":350.67,"high":350.82,"low":350.67,"close":350.82,"volume":15009.0},{"instrumentID":1001,"fromDate":"2026-11-17T18:03:00Z","open":350.74,"high":350.74,"low":350.61,"close":350.67,"volume":null}]}]}"#;
        let (bars, _) = parse_recent(recent, &aapl(), Interval::M1, LATER).unwrap();
        assert_eq!(bars[0].close.get(), dec!(350.82));
        assert_eq!(bars[0].volume.get(), dec!(15009.0));
        assert_eq!(bars[1].volume.get(), dec!(0));
    }

    /// Real recent-endpoint SPY daily rows (2026-12-28) restamp onto the
    /// date-range endpoint's bars, read from fetch-data's cache of it:
    /// same open time, same prices. Winter (22:00 UTC), summer (21:00),
    /// and the Sunday-evening bars right after both clock changes.
    #[test]
    fn recent_daily_bars_take_the_history_open_time() {
        let recent = r#"{"interval":"OneDay","candles":[{"instrumentId":3000,"candles":[
            {"instrumentID":3000,"fromDate":"2026-12-22T00:00:00Z","open":731.5,"high":732.99,"low":724.53,"close":728.89,"volume":31028209.0},
            {"instrumentID":3000,"fromDate":"2026-11-02T00:00:00Z","open":758.45,"high":763.85,"low":751.61,"close":753.2,"volume":29142288.0},
            {"instrumentID":3000,"fromDate":"2026-07-15T00:00:00Z","open":751.83,"high":755.57,"low":750.21,"close":754.18,"volume":24983366.0},
            {"instrumentID":3000,"fromDate":"2026-03-09T00:00:00Z","open":661.51,"high":679.8301,"low":656.8,"close":677.49,"volume":50574160.0}]}]}"#;
        let spy: InstrumentId = "etoro:SPY".parse().unwrap();
        let got: Vec<_> = parse_recent(recent, &spy, Interval::D1, LATER)
            .unwrap()
            .0
            .iter()
            .map(|c| {
                (
                    c.open_time.as_millis(),
                    c.close_time.as_millis(),
                    [c.open, c.high, c.low, c.close].map(|p| p.get()),
                )
            })
            .collect();
        // data/klines/etoro/SPY-1d.jsonl, written by fetch-data.
        assert_eq!(
            got,
            vec![
                // Mon 2026-12-21 17:00 EST.
                (
                    1_797_890_400_000,
                    1_797_976_799_999,
                    [dec!(731.5), dec!(732.99), dec!(724.53), dec!(728.89)]
                ),
                // Sun 2026-11-01 17:00 EST (clocks went back that morning).
                (
                    1_793_570_400_000,
                    1_793_656_799_999,
                    [dec!(758.45), dec!(763.85), dec!(751.61), dec!(753.2)]
                ),
                // Tue 2026-07-14 17:00 EDT.
                (
                    1_784_062_800_000,
                    1_784_149_199_999,
                    [dec!(751.83), dec!(755.57), dec!(750.21), dec!(754.18)]
                ),
                // Sun 2026-03-08 17:00 EDT (clocks went forward that morning).
                (
                    1_773_003_600_000,
                    1_773_089_999_999,
                    [dec!(661.51), dec!(679.8301), dec!(656.8), dec!(677.49)]
                ),
            ]
        );
        let off = recent.replace("2026-12-22T00:00:00Z", "2026-12-22T05:00:00Z");
        assert!(parse_recent(&off, &spy, Interval::D1, LATER).is_err());
        // Other intervals keep eToro's time as served.
        let hourly = recent.replace("OneDay", "OneHour");
        let (h, _) = parse_recent(&hourly, &spy, Interval::H1, LATER).unwrap();
        assert_eq!(h[0].open_time.as_millis(), 1_797_897_600_000);
    }

    /// A poll time after every bar of the canned replies (2030-03-17).
    const LATER: i64 = 1_900_000_000_000;

    /// Real SPY daily reply (2026-12-28 13:31 UTC, Monday): the forming
    /// bar is labelled 00:00 UTC of the day it ends, like closed ones. Had
    /// eToro stamped the forming row otherwise (now, or its 17:00 New York
    /// open), that row is dropped, not a decode error failing every poll;
    /// a closed row off midnight still is one.
    #[test]
    fn an_odd_forming_daily_label_is_dropped_not_fatal() {
        let now = 1_798_464_703_000; // 2026-12-28T13:31:43Z
        let reply = r#"{"interval":"OneDay","candles":[{"instrumentId":3000,"candles":[{"instrumentID":3000,"fromDate":"2026-12-28T00:00:00Z","open":738.6699,"high":738.6699,"low":734.9299,"close":735.98,"volume":318460.0},{"instrumentID":3000,"fromDate":"2026-12-24T00:00:00Z","open":735.11,"high":740.45,"low":734.27,"close":740.29,"volume":31028209.0},{"instrumentID":3000,"fromDate":"2026-12-23T00:00:00Z","open":728.89,"high":735.6,"low":725.3601,"close":735.12,"volume":31028209.0}],"rangeOpen":738.6699,"rangeClose":735.12,"rangeHigh":740.45,"rangeLow":725.3601,"volume":62374878.0}]}"#;
        let spy: InstrumentId = "etoro:SPY".parse().unwrap();
        let opens = |body: &str| -> (Vec<i64>, usize) {
            let (bars, served) = parse_recent(body, &spy, Interval::D1, now).unwrap();
            (
                bars.iter().map(|c| c.open_time.as_millis()).collect(),
                served,
            )
        };
        // As served: the forming bar opened Sun 12-27 17:00 EST (22:00 UTC),
        // the closed ones Wed 12-23 and Tue 12-22 at 22:00 UTC.
        let (all, served) = opens(reply);
        assert_eq!(served, 3);
        assert_eq!(
            all,
            vec![1_798_408_800_000, 1_798_063_200_000, 1_797_976_800_000]
        );
        let (bars, _) = parse_recent(reply, &spy, Interval::D1, now).unwrap();
        assert!(!closed_by(&bars[0], now));
        assert!(closed_by(&bars[1], now));
        // Forming row stamped with the poll time, or with its own open.
        for label in ["2026-12-28T13:31:43Z", "2026-12-27T22:00:00Z"] {
            let odd = reply.replace("2026-12-28T00:00:00Z", label);
            assert_eq!(
                opens(&odd),
                (vec![1_798_063_200_000, 1_797_976_800_000], 3),
                "{label}"
            );
        }
        // A closed bar's row off midnight: refused, as before.
        let closed_odd = reply.replace("2026-12-24T00:00:00Z", "2026-12-24T05:00:00Z");
        assert!(parse_recent(&closed_odd, &spy, Interval::D1, now).is_err());
    }

    /// A daily bar is over at 17:00 New York the day after it opened: 25
    /// hours after a Saturday 17:00 EDT open (BTC; clocks back on Sunday),
    /// so not at its stamped close; 23 hours after a Saturday 17:00 EST
    /// open, taken at its stamped close, an hour after its last trade.
    #[test]
    fn a_daily_bar_closes_at_five_pm_new_york() {
        let btc: InstrumentId = "etoro:BTC".parse().unwrap();
        let p = [dec!(1); 4];
        // Sat 2026-10-31 21:00 UTC = 17:00 EDT; ends Sun 22:00 UTC (17:00 EST).
        let long = candle(&btc, Interval::D1, 1_793_480_400_000, p, dec!(0)).unwrap();
        let stamped = long.close_time.as_millis() + 1;
        assert_eq!(stamped, 1_793_566_800_000); // Sun 21:00 UTC
        assert!(!closed_by(&long, stamped));
        assert!(!closed_by(&long, 1_793_570_399_999));
        assert!(closed_by(&long, 1_793_570_400_000));
        // Sat 2026-03-07 22:00 UTC = 17:00 EST; ends Sun 21:00 UTC (17:00 EDT).
        let short = candle(&btc, Interval::D1, 1_772_920_800_000, p, dec!(0)).unwrap();
        assert!(!closed_by(&short, 1_773_003_600_000));
        assert!(closed_by(&short, 1_773_007_200_000));
        // Hourly: the stamp alone.
        let h = candle(&btc, Interval::H1, 1_773_003_600_000, p, dec!(0)).unwrap();
        assert!(!closed_by(&h, 1_773_007_199_999));
        assert!(closed_by(&h, 1_773_007_200_000));
    }

    /// Real replies (2026-11-18, 18:39 UTC): BARC.L closed, AAPL open.
    #[test]
    fn tradability_comes_from_is_currently_tradable() {
        let closed = r#"{"page":1,"items":[{"internalSymbolFull":"BARC.L","instrumentId":2013,"isCurrentlyTradable":false,"isExchangeOpen":false}]}"#;
        assert!(!parse_tradable(closed, 2013).unwrap());
        let open = r#"{"items":[{"instrumentId":1001,"isCurrentlyTradable":true,"isExchangeOpen":false}]}"#;
        assert!(parse_tradable(open, 1001).unwrap());
        assert!(parse_tradable(open, 7).is_err());
    }

    /// Real rates (2026-11-18): AAPL converts at 1.0 (USD), BARC.L at
    /// 0.013219 (pence).
    #[test]
    fn only_usd_priced_instruments_pass() {
        let body = r#"{"rates":[{"instrumentID":1001,"ask":350.93,"bid":350.86,"conversionRateAsk":1.0,"conversionRateBid":1.0},{"instrumentID":2013,"ask":417.9,"conversionRateAsk":0.013219,"conversionRateBid":0.013218}]}"#;
        assert!(usd_priced(body, 1001).unwrap());
        assert!(!usd_priced(body, 2013).unwrap());
        assert!(usd_priced(body, 5).is_err());
    }

    /// One lookup, one eligibility and one rates reply for three symbols:
    /// each instrument comes out in the order asked, matched by id; a
    /// symbol missing from the lookup is unknown; a non-USD one refused.
    #[test]
    fn a_batch_resolves_every_symbol_from_three_replies() {
        let sym = |s: &str| -> Symbol { s.parse().unwrap() };
        let lookup = r#"{"results":[
            {"symbol":"MSFT","instrumentId":1004,"type":"Stocks"},
            {"symbol":"AAPL","instrumentId":1001,"type":"Stocks"},
            {"symbol":"QQQ","instrumentId":3006,"type":"ETF"}]}"#;
        let found = parse_lookup(lookup, &[sym("AAPL"), sym("qqq"), sym("MSFT")]).unwrap();
        let ids: Vec<i64> = found.iter().map(|(_, id, _)| *id).collect();
        assert_eq!(ids, vec![1001, 3006, 1004]);
        assert!(parse_lookup(lookup, &[sym("AAPL"), sym("NOPE")]).is_err());

        let elig = |id: i64, sym: &str| {
            format!(
                r#"{{"instrumentId":{id},"symbol":"{sym}","minPositionExposure":10.0,"allowOpenPosition":true,"unitsQuantityType":"fractional","leverageConfigs":[{{"settlementType":"real","direction":"long","leverageValues":[1]}}]}}"#
            )
        };
        let eligibility = format!(
            r#"{{"currency":"usd","eligibilities":[{},{},{}]}}"#,
            elig(1004, "MSFT"),
            elig(3006, "QQQ"),
            elig(1001, "AAPL")
        );
        let rate = |id: i64, c: &str| {
            format!(
                r#"{{"instrumentID":{id},"ask":1.0,"conversionRateAsk":{c},"conversionRateBid":{c}}}"#
            )
        };
        let usd = format!(
            r#"{{"rates":[{},{},{}]}}"#,
            rate(1001, "1.0"),
            rate(3006, "1.0"),
            rate(1004, "1.0")
        );
        let got = assemble(&found, &eligibility, &usd).unwrap();
        let names: Vec<String> = got.iter().map(|e| e.instrument.id.to_string()).collect();
        assert_eq!(names, vec!["etoro:AAPL", "etoro:QQQ", "etoro:MSFT"]);
        let pence = format!(
            r#"{{"rates":[{},{},{}]}}"#,
            rate(1001, "1.0"),
            rate(3006, "0.013"),
            rate(1004, "1.0")
        );
        assert!(assemble(&found, &eligibility, &pence).is_err());
    }

    /// The demo reply's shape (2026-12-17, trimmed): a prefix match
    /// (Korea200) comes first, `instrumentId` twice per item; KO's two
    /// rows read exactly (0.53, 0.485); an unknown symbol: none; a
    /// non-USD amount refused.
    #[test]
    fn dividends_are_read_from_the_exact_symbols_item() {
        let body = r#"{"page":1,"items":[{"internalSymbolFull":"Korea200.24-7","instrumentId":692,"instrumentId":692},{"internalSymbolFull":"KO","instrumentId":1024,"historicDividends":[{"dividendAmount":0.53,"currency":"USD","exDate":"2026-12-01","payDate":"2026-12-15","type":"OrdinaryDividend"},{"dividendAmount":0.485,"currency":"USD","exDate":"2024-03-14","type":"OrdinaryDividend"}],"instrumentId":1024}]}"#;
        let ko: Symbol = "KO".parse().unwrap();
        let d = parse_dividends(body, &ko).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].ex_date.as_str(), d[0].amount, d[0].kind.as_str()),
            (
                "2026-12-01",
                rust_decimal_macros::dec!(0.53),
                "OrdinaryDividend"
            )
        );
        assert_eq!(d[1].amount, rust_decimal_macros::dec!(0.485));
        assert_eq!(
            d[1].at,
            Timestamp::from_millis(1_710_374_400_000),
            "2024-03-14 00:00 UTC"
        );
        assert_eq!(
            ex_date_cut("2024-02-29"),
            Some(Timestamp::from_millis(1_709_164_800_000))
        );
        assert_eq!(ex_date_cut("2023-02-29"), None);
        assert!(
            parse_dividends(body, &"SPY".parse().unwrap())
                .unwrap()
                .is_empty()
        );
        let gbp = body.replace(
            r#""currency":"USD","exDate":"2024"#,
            r#""currency":"GBP","exDate":"2024"#,
        );
        assert!(parse_dividends(&gbp, &ko).is_err());
    }

    /// A local server: the date-range candles path answers `history`
    /// (status, body), anything else `recent`; counts the requests to each.
    fn candle_server(
        history: (u16, &'static str),
        recent: &'static str,
    ) -> (String, std::sync::Arc<[std::sync::atomic::AtomicUsize; 2]>) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let counts = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = conn.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&req)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let (status, body) = if line.contains("/api/v1/data/instruments/") {
                    counts[0].fetch_add(1, Ordering::SeqCst);
                    history
                } else {
                    counts[1].fetch_add(1, Ordering::SeqCst);
                    (200, recent)
                };
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                conn.write_all(reply.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn test_client(base: &str) -> EtoroClient {
        EtoroClient::new(
            base,
            super::super::EtoroKeys::new("k", "u"),
            super::super::Account::Demo,
            std::time::Duration::from_secs(5),
        )
    }

    const UNAVAILABLE: &str = r#"{"errorCode":"DEPENDENCY_UNAVAILABLE"}"#;

    /// Three daily rows labelled 2020-01-07, -08, -09 (00:00 UTC, newest
    /// first, as served).
    const RECENT_DAYS: &str = r#"{"interval":"OneDay","candles":[{"instrumentId":3000,"candles":[
        {"instrumentID":3000,"fromDate":"2020-01-09T00:00:00Z","open":3.5,"high":4,"low":3,"close":3.75,"volume":null},
        {"instrumentID":3000,"fromDate":"2020-01-08T00:00:00Z","open":2.5,"high":3,"low":2,"close":2.75,"volume":null},
        {"instrumentID":3000,"fromDate":"2020-01-07T00:00:00Z","open":1.5,"high":2,"low":1,"close":1.75,"volume":null}]}]}"#;

    /// The date-range endpoint's 503: the recent endpoint's daily bars
    /// stand in, restamped onto 17:00 New York the day before their label
    /// (winter: 22:00 UTC), cut to the range asked; the fallback reports
    /// the oldest bar served and that eToro had no more (3 < 1000).
    #[tokio::test]
    async fn a_503_from_history_falls_back_to_recent_daily_bars() {
        let (base, seen) = candle_server((503, UNAVAILABLE), RECENT_DAYS);
        let spy: InstrumentId = "etoro:SPY".parse().unwrap();
        // 2020-01-07T00:00Z: the bar opening 2020-01-06 22:00 UTC is before it.
        let start = Timestamp::from_millis(1_578_355_200_000);
        let end = Timestamp::from_millis(1_600_000_000_000);
        let got = test_client(&base)
            .history_or_recent(3000, &spy, Interval::D1, start, end)
            .await
            .unwrap();
        let bars: Vec<_> = got
            .candles
            .iter()
            .map(|c| (c.open_time.as_millis(), c.close.get()))
            .collect();
        // 2020-01-07 22:00 UTC and 2020-01-08 22:00 UTC.
        assert_eq!(
            bars,
            vec![
                (1_578_434_400_000, dec!(2.75)),
                (1_578_520_800_000, dec!(3.75))
            ]
        );
        assert_eq!(
            got.fallback,
            Some(RecentFallback {
                status: 503,
                // 2020-01-06 22:00 UTC.
                oldest: Some(Timestamp::from_millis(1_578_348_000_000)),
                exhausted: true,
            })
        );
        let n = |i: usize| seen[i].load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!((n(0), n(1)), (1, 1));
    }

    /// A full reply (1000 rows) is not exhausted: older bars may exist.
    /// Hourly bars stand in as served (no restamp).
    #[tokio::test]
    async fn a_full_recent_reply_may_have_older_bars() {
        let rows: Vec<String> = (0..1000)
            .map(|i| {
                format!(
                    r#"{{"instrumentID":1001,"fromDate":"{}","open":1,"high":1,"low":1,"close":1,"volume":null}}"#,
                    iso(1_578_355_200_000 + i * 3_600_000)
                )
            })
            .collect();
        let body: &'static str = Box::leak(
            format!(
                r#"{{"interval":"OneHour","candles":[{{"instrumentId":1001,"candles":[{}]}}]}}"#,
                rows.join(",")
            )
            .into_boxed_str(),
        );
        let (base, _) = candle_server((502, "bad gateway"), body);
        let got = test_client(&base)
            .history_or_recent(
                1001,
                &aapl(),
                Interval::H1,
                Timestamp::from_millis(0),
                Timestamp::from_millis(1_600_000_000_000),
            )
            .await
            .unwrap();
        assert_eq!(got.candles.len(), 1000);
        assert_eq!(got.candles[0].open_time.as_millis(), 1_578_355_200_000);
        let f = got.fallback.unwrap();
        assert_eq!(
            (f.status, f.oldest.map(|t| t.as_millis()), f.exhausted),
            (502, Some(1_578_355_200_000), false)
        );
    }

    /// 4h has no fallback (the two endpoints' 4h bars were never
    /// compared): the 503 is the error, the recent endpoint never asked.
    /// A 4xx is an error at any interval.
    #[tokio::test]
    async fn no_fallback_for_4h_or_a_4xx() {
        let (base, seen) = candle_server((503, UNAVAILABLE), RECENT_DAYS);
        let range = (
            Timestamp::from_millis(0),
            Timestamp::from_millis(86_400_000),
        );
        let err = test_client(&base)
            .history_or_recent(3000, &aapl(), Interval::H4, range.0, range.1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 503"), "{err}");
        assert_eq!(seen[1].load(std::sync::atomic::Ordering::SeqCst), 0);

        let (base, seen) = candle_server((404, "{}"), RECENT_DAYS);
        let err = test_client(&base)
            .history_or_recent(3000, &aapl(), Interval::D1, range.0, range.1)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 404"), "{err}");
        assert_eq!(seen[1].load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The date-range endpoint answering: its bars, no fallback.
    #[tokio::test]
    async fn a_served_history_needs_no_fallback() {
        let hist = r#"{"instrumentId":1001,"interval":"1h","results":[{"time":"2020-01-07T04:00:00Z","open":"1","high":"2","low":"1","close":"2","volume":null}]}"#;
        let (base, seen) = candle_server((200, hist), RECENT_DAYS);
        let got = test_client(&base)
            .history_or_recent(
                1001,
                &aapl(),
                Interval::H1,
                Timestamp::from_millis(1_578_355_200_000),
                Timestamp::from_millis(1_578_355_200_000 + 3_600_000 * 24),
            )
            .await
            .unwrap();
        assert_eq!(got.fallback, None);
        assert_eq!(got.candles.len(), 1);
        assert_eq!(seen[1].load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
