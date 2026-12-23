//! Alpaca REST with a key: assets (filters) from the trading host,
//! historical bars from the market data host.
//!
//! Errors: 401 is [`ExchangeError::Credentials`]; another refusal with
//! Alpaca's body (`{"code":42210000,"message":"..."}`) is
//! [`ExchangeError::Venue`] (403 "subscription does not permit querying
//! recent SIP data" among them); 429 holds every request for
//! `Retry-After` (else 60 s) and is an [`ExchangeError::Http`].

use super::{Account, FEED};
use crate::ExchangeError;
use crate::etoro::market::{iso, parse_iso};
use crate::max::public::raw_decimal;
use crate::rate_limit::RateLimiter;
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, Qty, Symbol, Timestamp, VenueId,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Largest bar page (docs: `limit` at most 10,000, counted over all
/// symbols of the request; Alpaca "may return less", so paging follows
/// `next_page_token`, never the count).
pub const BAR_LIMIT: usize = 10_000;
/// Earliest bar asked for when reading the newest bars of a symbol: the
/// free plan's history starts in 2016 (docs: "Since 2016").
const HISTORY_START: &str = "2016-01-01T00:00:00Z";
/// After a 429 without `Retry-After`, hold every request this long (the
/// limit's window is a minute).
const BACKOFF: Duration = Duration::from_secs(60);
/// Price increment used for every stock: one cent. Alpaca (SEC Rule 612)
/// takes limit and stop prices to 2 decimals at $1.00 and above, 4 below
/// (docs, fractional trading / orders, 2026-12-24). An instrument has one
/// tick, so a stock under $1 gets the cent too: coarser than Alpaca allows,
/// never finer (a paper or backtest price Alpaca would refuse can't come
/// out of it); a market fill there is rounded up to a whole cent against
/// the trader, a real cost on a 50-cent stock.
pub const TICK: Decimal = Decimal::from_parts(1, 0, 0, false, 2);
/// Lot of a fractionable stock: Alpaca takes `qty` "up to 9 decimal
/// places" (docs, 2026-12-24).
pub const FRACTIONAL_LOT: Decimal = Decimal::from_parts(1, 0, 0, false, 9);
/// Smallest fractional order: "as little as $1 worth of shares" (docs).
pub const FRACTIONAL_MIN_NOTIONAL: Decimal = Decimal::ONE;

/// An Alpaca key id and its secret, read from the environment only
/// (invariant 6). `Debug` shows neither; errors name variables, never
/// values.
#[derive(Clone)]
pub struct AlpacaKeys {
    key_id: String,
    secret: String,
}

impl std::fmt::Debug for AlpacaKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AlpacaKeys(..)")
    }
}

impl AlpacaKeys {
    /// Both go into request headers, so each must be visible ASCII
    /// without spaces (anything else would be refused there or split the
    /// request).
    pub fn new(key_id: &str, secret: &str) -> Result<Self, ExchangeError> {
        let ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic());
        let (key_id, secret) = (key_id.trim(), secret.trim());
        if !ok(key_id) || !ok(secret) {
            return Err(ExchangeError::Credentials(
                "an Alpaca key id and secret are visible ASCII without spaces".into(),
            ));
        }
        Ok(Self {
            key_id: key_id.to_owned(),
            secret: secret.to_owned(),
        })
    }

    /// Keys from the variables `key_var` and `secret_var` (defaults
    /// [`super::KEY_ID_VAR`], [`super::SECRET_KEY_VAR`]). A missing one is
    /// named: Alpaca serves even its free bars only to a key.
    pub fn from_env_named(key_var: &str, secret_var: &str) -> Result<Self, ExchangeError> {
        let need = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    ExchangeError::Credentials(format!(
                        "{name} is not set (Alpaca serves market data only to a key; a free \
                         paper account's key will do)"
                    ))
                })
        };
        Self::new(&need(key_var)?, &need(secret_var)?)
            .map_err(|e| ExchangeError::Credentials(format!("{key_var} / {secret_var}: {e}")))
    }

    /// [`from_env_named`](Self::from_env_named) with the default names.
    pub fn from_env() -> Result<Self, ExchangeError> {
        Self::from_env_named(super::KEY_ID_VAR, super::SECRET_KEY_VAR)
    }
}

/// One Alpaca asset as this client uses it.
#[derive(Clone, Debug)]
pub struct AlpacaAsset {
    /// Our instrument (`alpaca:AAPL`, [`AssetClass::UsEquity`]).
    pub instrument: Instrument,
    /// `active` or `inactive`.
    pub status: String,
    /// Alpaca takes orders on it.
    pub tradable: bool,
    /// Listing exchange (`NASDAQ`, `NYSE`, `ARCA`, ...).
    pub exchange: String,
}

impl AlpacaAsset {
    /// Active and tradable: an order would be accepted.
    pub fn is_tradable(&self) -> bool {
        self.status == "active" && self.tradable
    }
}

/// Client for Alpaca's keyed REST: one key, one market data host, the key's
/// account's trading host. Assets are read once per symbol and kept.
pub struct AlpacaClient {
    http: reqwest::Client,
    data: String,
    trading: String,
    keys: AlpacaKeys,
    venue: VenueId,
    limiter: Arc<RateLimiter>,
    assets: tokio::sync::Mutex<HashMap<Symbol, AlpacaAsset>>,
}

impl AlpacaClient {
    /// `data` is the market data host ([`super::DATA_URL`]); assets are
    /// read from `account`'s trading host. Requests time out after
    /// [`crate::binance::DEFAULT_HTTP_TIMEOUT`].
    pub fn new(data: impl Into<String>, account: Account, keys: AlpacaKeys) -> Self {
        Self::with_hosts(data, account.trading_url(), keys)
    }

    /// [`new`](Self::new) with any trading host (tests).
    pub fn with_hosts(
        data: impl Into<String>,
        trading: impl Into<String>,
        keys: AlpacaKeys,
    ) -> Self {
        Self::build(data, trading, keys, crate::binance::DEFAULT_HTTP_TIMEOUT)
    }

    /// [`new`](Self::new) with a request timeout of `timeout`.
    pub fn with_timeout(
        data: impl Into<String>,
        account: Account,
        keys: AlpacaKeys,
        timeout: Duration,
    ) -> Self {
        Self::build(data, account.trading_url(), keys, timeout)
    }

    fn build(
        data: impl Into<String>,
        trading: impl Into<String>,
        keys: AlpacaKeys,
        timeout: Duration,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            // Fails only if TLS can't start; `Client::new` then panics too.
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            data: data.into().trim_end_matches('/').to_owned(),
            trading: trading.into().trim_end_matches('/').to_owned(),
            keys,
            venue: VenueId::new(super::VENUE).unwrap_or_else(|_| unreachable!("valid venue id")),
            limiter: Arc::new(RateLimiter::new(super::default_limits())),
            assets: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Paces requests through `limiter` instead of a private one (share it
    /// with every client of the same key).
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// The body of a keyed GET; `None` on 404.
    async fn get(
        &self,
        base: &str,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Option<String>, ExchangeError> {
        self.limiter
            .acquire(1, 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let res = self
            .http
            .get(format!("{base}{path}"))
            .query(query)
            .header("APCA-API-KEY-ID", &self.keys.key_id)
            .header("APCA-API-SECRET-KEY", &self.keys.secret)
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status().as_u16();
        let retry_after = res
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        match status {
            200..=299 => Ok(Some(body)),
            404 => Ok(None),
            401 => Err(ExchangeError::Credentials(format!(
                "{path}: Alpaca refused the key (HTTP 401): {}",
                message(&body)
            ))),
            429 => {
                self.limiter
                    .block_for(retry_after.map_or(BACKOFF, Duration::from_secs));
                metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
                Err(ExchangeError::Http(format!(
                    "{path}: HTTP 429 (rate limited): {}",
                    message(&body)
                )))
            }
            _ => Err(refusal(path, status, &body)),
        }
    }

    /// `symbol`'s asset (`GET /v2/assets/{symbol}` on the trading host),
    /// read once per client. Unknown to Alpaca (404) is
    /// [`ExchangeError::UnknownInstrument`]; a class other than
    /// `us_equity` (Alpaca's crypto) is refused.
    pub async fn asset(&self, symbol: &Symbol) -> Result<AlpacaAsset, ExchangeError> {
        if let Some(a) = self.assets.lock().await.get(symbol) {
            return Ok(a.clone());
        }
        let id = InstrumentId::new(self.venue.clone(), symbol.clone());
        let path = format!("/v2/assets/{}", symbol.as_str());
        let body = self
            .get(&self.trading, &path, &[])
            .await?
            .ok_or_else(|| ExchangeError::UnknownInstrument(id.clone()))?;
        let asset = parse_asset(&body, &id)?;
        self.assets
            .lock()
            .await
            .insert(symbol.clone(), asset.clone());
        Ok(asset)
    }

    /// `symbol`'s filters.
    pub async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        Ok(self.asset(symbol).await?.instrument)
    }

    /// Closed bars of `symbols` with `start <= open_time < end`, ordered
    /// by (open time, symbol): `GET /v2/stocks/bars`, raw, IEX, ascending,
    /// every page (`next_page_token`). A bar not yet closed by the local
    /// clock (today's daily bar, the minute in progress) is never returned
    /// (invariant 2). Alpaca omits a bar without trades.
    pub async fn bars(
        &self,
        symbols: &[Symbol],
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        if symbols.is_empty() || start >= end {
            return Ok(Vec::new());
        }
        let ids = self.ids(symbols);
        let timeframe = timeframe(interval)?;
        let joined: Vec<&str> = symbols.iter().map(Symbol::as_str).collect();
        let base_query = vec![
            ("symbols", joined.join(",")),
            ("timeframe", timeframe.to_owned()),
            ("start", iso(start.as_millis())),
            // Alpaca's `end` is inclusive; bars open on whole minutes, so
            // the second before `end` keeps a bar opening at `end` out.
            ("end", iso(end.as_millis() - 1)),
            ("limit", BAR_LIMIT.to_string()),
            ("adjustment", "raw".to_owned()),
            ("feed", FEED.to_owned()),
            ("sort", "asc".to_owned()),
        ];
        let now = now_millis();
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = base_query.clone();
            if let Some(t) = &token {
                query.push(("page_token", t.clone()));
            }
            let page = self.bars_page(&query, &ids, interval).await?;
            out.extend(page.bars.into_iter().filter(|c| {
                c.open_time >= start && c.open_time < end && c.close_time.as_millis() < now
            }));
            match page.next {
                Some(t) if Some(&t) != token.as_ref() => token = Some(t),
                Some(_) => {
                    return Err(decode("bars: Alpaca repeated a page token"));
                }
                None => break,
            }
        }
        out.sort_by(|a, b| (a.open_time, &a.instrument).cmp(&(b.open_time, &b.instrument)));
        out.dedup_by(|a, b| a.open_time == b.open_time && a.instrument == b.instrument);
        Ok(out)
    }

    /// The newest `n` closed bars of `symbol`, oldest first (fewer if
    /// Alpaca has fewer since 2016): descending pages from now back, the
    /// bar in progress dropped. A warm-up: bars are omitted when nothing
    /// traded, so "the last n bars" can't be a fixed time window.
    pub async fn recent(
        &self,
        symbol: &Symbol,
        interval: Interval,
        n: usize,
    ) -> Result<Vec<Candle>, ExchangeError> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let ids = self.ids(std::slice::from_ref(symbol));
        let now = now_millis();
        let base_query = vec![
            ("symbols", symbol.as_str().to_owned()),
            ("timeframe", timeframe(interval)?.to_owned()),
            ("start", HISTORY_START.to_owned()),
            ("end", iso(now)),
            ("limit", (n + 1).min(BAR_LIMIT).to_string()),
            ("adjustment", "raw".to_owned()),
            ("feed", FEED.to_owned()),
            ("sort", "desc".to_owned()),
        ];
        let mut out: Vec<Candle> = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = base_query.clone();
            if let Some(t) = &token {
                query.push(("page_token", t.clone()));
            }
            let page = self.bars_page(&query, &ids, interval).await?;
            out.extend(
                page.bars
                    .into_iter()
                    .filter(|c| c.close_time.as_millis() < now),
            );
            if out.len() >= n {
                break;
            }
            match page.next {
                Some(t) if Some(&t) != token.as_ref() => token = Some(t),
                Some(_) => return Err(decode("bars: Alpaca repeated a page token")),
                None => break,
            }
        }
        out.sort_by_key(|c| c.open_time);
        out.dedup_by_key(|c| c.open_time);
        let drop = out.len().saturating_sub(n);
        out.drain(..drop);
        Ok(out)
    }

    /// Alpaca symbol → our id, for the symbols of one request.
    fn ids(&self, symbols: &[Symbol]) -> HashMap<String, InstrumentId> {
        symbols
            .iter()
            .map(|s| {
                (
                    s.as_str().to_owned(),
                    InstrumentId::new(self.venue.clone(), s.clone()),
                )
            })
            .collect()
    }

    async fn bars_page(
        &self,
        query: &[(&str, String)],
        ids: &HashMap<String, InstrumentId>,
        interval: Interval,
    ) -> Result<BarsPage, ExchangeError> {
        let body = self
            .get(&self.data, "/v2/stocks/bars", query)
            .await?
            .ok_or_else(|| ExchangeError::Http("/v2/stocks/bars: HTTP 404".into()))?;
        parse_bars(&body, ids, interval)
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn decode(what: impl Into<String>) -> ExchangeError {
    ExchangeError::Decode(what.into())
}

/// Alpaca's error body: `{"code": 40010001, "message": "..."}` (code
/// optional on some answers, `{"message": "unauthorized."}`).
#[derive(Deserialize)]
struct ErrorBody {
    code: Option<i64>,
    message: Option<String>,
}

/// The message of an error body, else the body itself (cut short).
fn message(body: &str) -> String {
    serde_json::from_str::<ErrorBody>(body)
        .ok()
        .and_then(|e| e.message)
        .unwrap_or_else(|| body.chars().take(200).collect())
}

/// A refusal other than 401/404/429: Alpaca's code and message as
/// [`ExchangeError::Venue`] when its body has a code, else
/// [`ExchangeError::Http`].
fn refusal(path: &str, status: u16, body: &str) -> ExchangeError {
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(ErrorBody {
            code: Some(code),
            message,
        }) => ExchangeError::Venue {
            code,
            msg: format!("{path}: HTTP {status}: {}", message.unwrap_or_default()),
        },
        _ => ExchangeError::Http(format!("{path}: HTTP {status}: {}", message(body))),
    }
}

/// Alpaca's timeframe for `interval`: `1Min`, `5Min`, `15Min`, `1Hour`,
/// `4Hour`, `1Day`. Alpaca serves no 1s bars. A bar's `t` is the start of
/// its interval; a day bar runs from midnight New York time (04:00Z in
/// summer), so its close here is the next New York midnight less 1 ms (a
/// trading day has no DST switch: those fall on Sundays).
pub fn timeframe(interval: Interval) -> Result<&'static str, ExchangeError> {
    Ok(match interval {
        Interval::S1 => {
            return Err(ExchangeError::Decode(
                "Alpaca serves no 1s bars; use 1m or longer".into(),
            ));
        }
        Interval::M1 => "1Min",
        Interval::M5 => "5Min",
        Interval::M15 => "15Min",
        Interval::H1 => "1Hour",
        Interval::H4 => "4Hour",
        Interval::D1 => "1Day",
    })
}

#[derive(Deserialize)]
struct RawAsset {
    class: String,
    symbol: String,
    status: String,
    tradable: bool,
    fractionable: bool,
    #[serde(default)]
    exchange: String,
}

/// Parses `GET /v2/assets/{symbol}` into `id`'s instrument: class
/// [`AssetClass::UsEquity`], base the ticker, quote USD, tick [`TICK`].
/// Fractionable: lot and minimum quantity [`FRACTIONAL_LOT`], minimum
/// notional [`FRACTIONAL_MIN_NOTIONAL`]; else whole shares (lot 1, minimum
/// 1, no minimum notional). Alpaca publishes `min_order_size`,
/// `min_trade_increment` and `price_increment` for crypto only (docs), so
/// these are its documented rules, not per-asset fields. Another class
/// (crypto) or another symbol than asked is refused.
pub fn parse_asset(body: &str, id: &InstrumentId) -> Result<AlpacaAsset, ExchangeError> {
    let r: RawAsset = serde_json::from_str(body).map_err(|e| decode(format!("asset {id}: {e}")))?;
    if r.class != "us_equity" {
        return Err(decode(format!(
            "asset {id}: class {:?}, only us_equity is supported",
            r.class
        )));
    }
    if !r.symbol.eq_ignore_ascii_case(id.symbol().as_str()) {
        return Err(decode(format!("asset {id}: Alpaca answered {}", r.symbol)));
    }
    let (lot, min_notional) = if r.fractionable {
        (FRACTIONAL_LOT, FRACTIONAL_MIN_NOTIONAL)
    } else {
        (Decimal::ONE, Decimal::ZERO)
    };
    let base = Asset::new(id.symbol().as_str()).map_err(|e| decode(format!("asset {id}: {e}")))?;
    let quote = Asset::new("USD").map_err(|e| decode(e.to_string()))?;
    let instrument = Instrument::new(InstrumentSpec {
        id: id.clone(),
        class: AssetClass::UsEquity,
        base,
        quote,
        tick_size: Price::new(TICK),
        lot_size: Qty::new(lot),
        min_qty: Qty::new(lot),
        min_notional: Notional::new(min_notional),
        price_band: None,
        max_open_orders: None,
        max_open_stops: None,
    })
    .map_err(|e| decode(format!("asset {id}: {e}")))?;
    Ok(AlpacaAsset {
        instrument,
        status: r.status,
        tradable: r.tradable,
        exchange: r.exchange,
    })
}

/// One page of bars and the token of the next (none: the last page).
pub(crate) struct BarsPage {
    pub bars: Vec<Candle>,
    pub next: Option<String>,
}

#[derive(Deserialize)]
struct RawBar<'a> {
    t: String,
    #[serde(borrow)]
    o: &'a RawValue,
    #[serde(borrow)]
    h: &'a RawValue,
    #[serde(borrow)]
    l: &'a RawValue,
    #[serde(borrow)]
    c: &'a RawValue,
    #[serde(borrow)]
    v: &'a RawValue,
    #[serde(borrow, default)]
    vw: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawPage<'a> {
    #[serde(borrow, default)]
    bars: Option<HashMap<String, Vec<RawBar<'a>>>>,
    #[serde(default)]
    next_page_token: Option<String>,
}

/// Parses a `/v2/stocks/bars` reply: `{"bars": {SYMBOL: [{t, o, h, l, c,
/// v, n, vw}]}, "next_page_token": ...}`. Numbers from their text; `t`
/// (RFC 3339, UTC) is the bar's open, its close `t` + interval − 1 ms.
/// Quote volume = `vw` × `v` (Alpaca's volume-weighted price, 6
/// decimals, times the shares), so an anchored VWAP over these bars is
/// Alpaca's own; without `vw`, the mean of o, h, l, c × `v`. A symbol the
/// request didn't name is an error.
pub(crate) fn parse_bars(
    body: &str,
    ids: &HashMap<String, InstrumentId>,
    interval: Interval,
) -> Result<BarsPage, ExchangeError> {
    let page: RawPage = serde_json::from_str(body).map_err(|e| decode(format!("bars: {e}")))?;
    let mut bars = Vec::new();
    for (symbol, rows) in page.bars.unwrap_or_default() {
        let id = ids
            .get(&symbol)
            .ok_or_else(|| decode(format!("bars for unrequested {symbol}")))?;
        for r in rows {
            bars.push(bar(&r, id, interval)?);
        }
    }
    Ok(BarsPage {
        bars,
        next: page.next_page_token.filter(|t| !t.is_empty()),
    })
}

fn bar(r: &RawBar, id: &InstrumentId, interval: Interval) -> Result<Candle, ExchangeError> {
    if !r.t.ends_with('Z') {
        return Err(decode(format!("bar time {:?}: want UTC (Z)", r.t)));
    }
    let open_time = parse_iso(&r.t)?;
    let (o, h, l, c) = (
        raw_decimal(r.o, "bar open")?,
        raw_decimal(r.h, "bar high")?,
        raw_decimal(r.l, "bar low")?,
        raw_decimal(r.c, "bar close")?,
    );
    let v = raw_decimal(r.v, "bar volume")?;
    let price = match r.vw {
        Some(vw) => raw_decimal(vw, "bar vw")?,
        None => (o + h + l + c) / Decimal::from(4),
    };
    Candle::new(CandleSpec {
        instrument: id.clone(),
        interval,
        open_time: Timestamp::from_millis(open_time),
        close_time: Timestamp::from_millis(open_time + interval.as_millis() - 1),
        open: Price::new(o),
        high: Price::new(h),
        low: Price::new(l),
        close: Price::new(c),
        volume: Qty::new(v),
        quote_volume: Notional::new(price * v),
    })
    .map_err(|e| decode(format!("bar {id} {}: {e}", r.t)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn id(s: &str) -> InstrumentId {
        format!("alpaca:{s}").parse().unwrap()
    }

    fn keys() -> AlpacaKeys {
        AlpacaKeys::new("PKTEST123", "secretABC/+=").unwrap()
    }

    #[test]
    fn keys_hide_themselves_and_refuse_header_breakers() {
        assert_eq!(format!("{:?}", keys()), "AlpacaKeys(..)");
        for (k, s) in [
            ("", "x"),
            ("x", ""),
            ("a b", "x"),
            ("x", "a\nb"),
            ("ké", "x"),
        ] {
            assert!(AlpacaKeys::new(k, s).is_err(), "{k:?} {s:?}");
        }
        let e = AlpacaKeys::from_env_named("TB_TEST_UNSET_ALPACA_KEY", "TB_TEST_UNSET_SECRET")
            .unwrap_err()
            .to_string();
        assert!(e.contains("TB_TEST_UNSET_ALPACA_KEY is not set"), "{e}");
    }

    /// The docs' example of `GET /v2/assets/AAPL` (2026-12-24).
    const AAPL: &str = r#"{"borrow_status":"easy_to_borrow","class":"us_equity","exchange":"NASDAQ","fractionable":true,"id":"b0b6dd9d-8b9b-48a9-ba46-b9d54906e415","marginable":true,"name":"Apple Inc. Common Stock","shortable":true,"status":"active","symbol":"AAPL","tradable":true}"#;

    #[test]
    fn a_fractionable_stock_trades_to_nine_decimals_from_one_dollar() {
        let a = parse_asset(AAPL, &id("AAPL")).unwrap();
        assert!(a.is_tradable());
        assert_eq!(a.exchange, "NASDAQ");
        let i = &a.instrument;
        assert_eq!(i.id.to_string(), "alpaca:AAPL");
        assert_eq!(i.class, AssetClass::UsEquity);
        assert_eq!((i.base.as_str(), i.quote.as_str()), ("AAPL", "USD"));
        assert_eq!(i.tick_size, Price::new(dec!(0.01)));
        assert_eq!(i.lot_size, Qty::new(dec!(0.000000001)));
        assert_eq!(i.min_qty, Qty::new(dec!(0.000000001)));
        assert_eq!(i.min_notional, Notional::new(dec!(1)));
        // $10 at 172.02: 10 / 172.02 = 0.058132775... → 0.058132775.
        assert_eq!(
            i.round_qty(Qty::new(dec!(10) / dec!(172.02))),
            Qty::new(dec!(0.058132775))
        );
    }

    /// The docs' FAQ asset (an OTC stock Alpaca won't trade), made
    /// whole-share only.
    #[test]
    fn a_whole_share_stock_and_what_is_refused() {
        let body = r#"{"id":"dc2d8be9","class":"us_equity","exchange":"OTC","symbol":"CGRNQ","name":"CAPSTONE","status":"active","tradable":false,"marginable":false,"maintenance_margin_requirement":100,"shortable":true,"easy_to_borrow":true,"fractionable":false,"attributes":[]}"#;
        let a = parse_asset(body, &id("CGRNQ")).unwrap();
        assert!(!a.is_tradable());
        let i = &a.instrument;
        assert_eq!(
            (i.lot_size, i.min_qty, i.min_notional),
            (Qty::new(dec!(1)), Qty::new(dec!(1)), Notional::ZERO)
        );
        assert_eq!(i.round_qty(Qty::new(dec!(2.7))), Qty::new(dec!(2)));
        let crypto = AAPL.replace("us_equity", "crypto");
        assert!(parse_asset(&crypto, &id("AAPL")).is_err());
        assert!(parse_asset(AAPL, &id("MSFT")).is_err());
        let inactive = AAPL.replace("\"active\"", "\"inactive\"");
        assert!(!parse_asset(&inactive, &id("AAPL")).unwrap().is_tradable());
    }

    #[test]
    fn timeframes_are_alpacas_and_1s_is_refused() {
        assert_eq!(timeframe(Interval::M1).unwrap(), "1Min");
        assert_eq!(timeframe(Interval::M15).unwrap(), "15Min");
        assert_eq!(timeframe(Interval::H1).unwrap(), "1Hour");
        assert_eq!(timeframe(Interval::H4).unwrap(), "4Hour");
        assert_eq!(timeframe(Interval::D1).unwrap(), "1Day");
        assert!(timeframe(Interval::S1).is_err());
    }

    fn ids(syms: &[&str]) -> HashMap<String, InstrumentId> {
        syms.iter().map(|s| ((*s).to_owned(), id(s))).collect()
    }

    /// The docs' FAQ day bar of AAPL (2023-09-29), numbers as Alpaca
    /// writes them.
    #[test]
    fn a_day_bar_runs_new_york_midnight_to_midnight_numbers_exact() {
        let body = r#"{"bars":{"AAPL":[{"t":"2023-09-29T04:00:00Z","o":172.02,"h":173.07,"l":170.341,"c":171.21,"v":51861083,"n":535134,"vw":171.599691}]},"next_page_token":null}"#;
        let p = parse_bars(body, &ids(&["AAPL"]), Interval::D1).unwrap();
        assert!(p.next.is_none());
        let c = &p.bars[0];
        // 2023-09-29 is day 19,629 since 1970-01-01: 19,629 × 86,400 s
        // + 4 h = 1,695,960,000 s.
        assert_eq!(c.open_time, Timestamp::from_millis(1_695_960_000_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_696_046_399_999));
        assert_eq!(
            (c.open, c.high, c.low, c.close),
            (
                Price::new(dec!(172.02)),
                Price::new(dec!(173.07)),
                Price::new(dec!(170.341)),
                Price::new(dec!(171.21))
            )
        );
        assert_eq!(c.volume, Qty::new(dec!(51861083)));
        // 171.599691 × 51,861,083 = 8,899,345,817.725353 (by hand:
        // 171 × 51,861,083 = 8,868,245,193; 0.599691 × 51,861,083 =
        // 31,100,624.725353).
        assert_eq!(c.quote_volume, Notional::new(dec!(8899345817.725353)));
    }

    #[test]
    fn without_vw_the_quote_volume_is_the_mean_price_and_bad_bars_fail() {
        let body = r#"{"bars":{"SPY":[{"t":"2021-02-22T19:15:00Z","o":388.985,"h":389.13,"l":388.975,"c":389.12,"v":100}]},"next_page_token":"abc"}"#;
        let p = parse_bars(body, &ids(&["SPY"]), Interval::M1).unwrap();
        assert_eq!(p.next.as_deref(), Some("abc"));
        // (388.985 + 389.13 + 388.975 + 389.12) / 4 = 1556.21 / 4 = 389.0525.
        assert_eq!(p.bars[0].quote_volume, Notional::new(dec!(38905.25)));
        assert_eq!(
            p.bars[0].close_time,
            Timestamp::from_millis(p.bars[0].open_time.as_millis() + 59_999)
        );
        assert!(parse_bars(body, &ids(&["AAPL"]), Interval::M1).is_err());
        let local = body.replace("19:15:00Z", "19:15:00-05:00");
        assert!(parse_bars(&local, &ids(&["SPY"]), Interval::M1).is_err());
        let inverted = body.replace("\"l\":388.975", "\"l\":390");
        assert!(parse_bars(&inverted, &ids(&["SPY"]), Interval::M1).is_err());
        let empty = parse_bars(
            r#"{"bars":{},"next_page_token":null}"#,
            &ids(&[]),
            Interval::M1,
        )
        .unwrap();
        assert!(empty.bars.is_empty());
        let null = parse_bars(
            r#"{"bars":null,"next_page_token":null}"#,
            &ids(&[]),
            Interval::M1,
        )
        .unwrap();
        assert!(null.bars.is_empty());
    }

    #[test]
    fn refusals_keep_alpacas_code() {
        let e = refusal(
            "/v2/stocks/bars",
            403,
            r#"{"code":42210000,"message":"subscription does not permit querying recent SIP data"}"#,
        );
        match e {
            ExchangeError::Venue { code, msg } => {
                assert_eq!(code, 42_210_000);
                assert!(msg.contains("recent SIP"), "{msg}");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(refusal("/x", 500, "oops"), ExchangeError::Http(_)));
    }

    /// A local server playing Alpaca, answering each request with
    /// `reply(request line, headers) -> (status, body)`; returns its URL.
    async fn serve(reply: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = req.lines().next().unwrap_or_default().to_owned();
                let (status, body) = reply(&line, &req.to_ascii_lowercase());
                let out = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(out.as_bytes()).await.unwrap();
            }
        });
        format!("http://{addr}")
    }

    fn query<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        line.split([' ', '?', '&'])
            .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
    }

    fn minute(i: i64, p: i64) -> String {
        // 2024-01-02 14:30 UTC + i minutes.
        let t = iso(1_704_205_800_000 + i * 60_000);
        format!(r#"{{"t":"{t}","o":{p},"h":{p},"l":{p},"c":{p},"v":10,"vw":{p}}}"#)
    }

    /// Two pages joined by `next_page_token`, keyed headers and the raw
    /// IEX query sent, bars of two symbols ordered by time then symbol,
    /// `[start, end)` kept.
    #[tokio::test]
    async fn bars_follow_page_tokens_with_the_key() {
        let url = serve(|line, req| {
            assert!(req.contains("apca-api-key-id: pktest123"), "{req}");
            assert!(req.contains("apca-api-secret-key: secretabc/+="), "{req}");
            assert_eq!(query(line, "adjustment"), Some("raw"));
            assert_eq!(query(line, "feed"), Some("iex"));
            assert_eq!(query(line, "timeframe"), Some("1Min"));
            assert_eq!(query(line, "symbols"), Some("AAPL%2CMSFT"));
            assert_eq!(query(line, "start"), Some("2024-01-02T14%3A30%3A00Z"));
            assert_eq!(query(line, "end"), Some("2024-01-02T14%3A32%3A59Z"));
            let body = match query(line, "page_token") {
                None => format!(
                    r#"{{"bars":{{"AAPL":[{},{}]}},"next_page_token":"p2"}}"#,
                    minute(0, 10),
                    minute(1, 11)
                ),
                Some("p2") => format!(
                    r#"{{"bars":{{"AAPL":[{}],"MSFT":[{},{}]}},"next_page_token":null}}"#,
                    minute(2, 12),
                    minute(0, 20),
                    minute(3, 23)
                ),
                Some(other) => panic!("token {other}"),
            };
            (200, body)
        })
        .await;
        let c = AlpacaClient::with_hosts(url.clone(), url, keys());
        let syms = [Symbol::new("AAPL").unwrap(), Symbol::new("MSFT").unwrap()];
        let t0 = 1_704_205_800_000_i64;
        let bars = c
            .bars(
                &syms,
                Interval::M1,
                Timestamp::from_millis(t0),
                Timestamp::from_millis(t0 + 3 * 60_000),
            )
            .await
            .unwrap();
        let got: Vec<(i64, &str, Decimal)> = bars
            .iter()
            .map(|b| {
                (
                    (b.open_time.as_millis() - t0) / 60_000,
                    b.instrument.symbol().as_str(),
                    b.close.get(),
                )
            })
            .collect();
        // MSFT's minute 3 opens at `end`: out.
        assert_eq!(
            got,
            vec![
                (0, "AAPL", dec!(10)),
                (0, "MSFT", dec!(20)),
                (1, "AAPL", dec!(11)),
                (2, "AAPL", dec!(12)),
            ]
        );
    }

    /// The newest bars, descending pages: the bar still forming (closing
    /// after now) dropped, the rest returned oldest first, `n` of them.
    #[tokio::test]
    async fn recent_reads_back_from_now_and_drops_the_forming_bar() {
        let now = now_millis();
        let m = 60_000;
        let open = now - now.rem_euclid(m); // the minute in progress
        let row = move |k: i64| {
            let t = iso(open - k * m);
            format!(
                r#"{{"t":"{t}","o":{p},"h":{p},"l":{p},"c":{p},"v":1}}"#,
                p = 100 + k
            )
        };
        let url = serve(move |line, _| {
            assert_eq!(query(line, "sort"), Some("desc"));
            assert_eq!(query(line, "start"), Some("2016-01-01T00%3A00%3A00Z"));
            assert_eq!(query(line, "limit"), Some("4"));
            let body = match query(line, "page_token") {
                None => format!(
                    r#"{{"bars":{{"AAPL":[{},{}]}},"next_page_token":"more"}}"#,
                    row(0),
                    row(1)
                ),
                Some(_) => format!(
                    r#"{{"bars":{{"AAPL":[{},{},{}]}},"next_page_token":"again"}}"#,
                    row(2),
                    row(3),
                    row(4)
                ),
            };
            (200, body)
        })
        .await;
        let c = AlpacaClient::with_hosts(url.clone(), url, keys());
        let bars = c
            .recent(&Symbol::new("AAPL").unwrap(), Interval::M1, 3)
            .await
            .unwrap();
        let closes: Vec<Decimal> = bars.iter().map(|b| b.close.get()).collect();
        // Bars 1..4 are closed; the newest three, oldest first.
        assert_eq!(closes, vec![dec!(103), dec!(102), dec!(101)]);
    }

    /// Assets read once; 404 = unknown; 401 = the key; 429 = held.
    #[tokio::test]
    async fn assets_cached_and_errors_typed() {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = asked.clone();
        let url = serve(move |line, _| {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if line.contains("/v2/assets/AAPL ") {
                (200, AAPL.to_owned())
            } else if line.contains("/v2/assets/NOPE") {
                (
                    404,
                    r#"{"code":40410000,"message":"asset not found"}"#.into(),
                )
            } else if line.contains("/v2/assets/KEY") {
                (401, r#"{"message":"unauthorized."}"#.into())
            } else {
                (429, r#"{"message":"too many requests."}"#.into())
            }
        })
        .await;
        let c = AlpacaClient::with_hosts(url.clone(), url, keys());
        let aapl = Symbol::new("AAPL").unwrap();
        c.instrument(&aapl).await.unwrap();
        c.instrument(&aapl).await.unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            c.asset(&Symbol::new("NOPE").unwrap()).await,
            Err(ExchangeError::UnknownInstrument(_))
        ));
        let e = c.asset(&Symbol::new("KEY").unwrap()).await.unwrap_err();
        assert!(matches!(e, ExchangeError::Credentials(_)), "{e}");
        assert!(!e.to_string().contains("secretABC"), "{e}");
        let e = c.asset(&Symbol::new("SLOW").unwrap()).await.unwrap_err();
        assert!(e.to_string().contains("429"), "{e}");
    }

    /// Against Alpaca itself (run with `--ignored`; keys from
    /// `ALPACA_API_KEY_ID` / `ALPACA_API_SECRET_KEY`, a paper account's):
    /// AAPL's asset, and 2024-01-02's day bar. Never run by this project
    /// (no key at hand).
    #[tokio::test]
    #[ignore = "network: live Alpaca, needs keys"]
    async fn live_alpaca_asset_and_bars() {
        let c = AlpacaClient::new(
            super::super::DATA_URL,
            Account::Paper,
            AlpacaKeys::from_env().unwrap(),
        );
        let sym = Symbol::new("AAPL").unwrap();
        let i = c.instrument(&sym).await.unwrap();
        assert_eq!(i.quote.as_str(), "USD");
        let day = 1_704_153_600_000_i64; // 2024-01-02 00:00 UTC
        let bars = c
            .bars(
                std::slice::from_ref(&sym),
                Interval::D1,
                Timestamp::from_millis(day),
                Timestamp::from_millis(day + 86_400_000),
            )
            .await
            .unwrap();
        eprintln!("{i:?}\n{bars:?}");
        assert_eq!(bars.len(), 1);
    }
}
