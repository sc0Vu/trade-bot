//! Keyless Binance REST: klines and instrument filters.
//!
//! Every price and quantity arrives as a JSON string and is parsed exactly
//! into the money newtypes (invariant 1); a number where a string is
//! expected is a decode error, never a float.

use super::signed::{HttpResponse, Method, admit, observe};
use crate::ExchangeError;
use crate::rate_limit::RateLimiter;
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, PriceBand, Qty, Symbol, Timestamp, VenueId,
};
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Binance's maximum klines per request.
const KLINE_LIMIT: usize = 1000;

/// How long after its close (server time) a REST bar is taken as final,
/// on top of the round trip of the server-time read. The kline stream's
/// own `"x": true` bar arrives about this long after a close; a REST read
/// at the instant of the close could still miss the last trades.
/// Unmeasured: chosen to exceed that lag, short enough that a reconnect
/// waits it out once.
pub const REST_SETTLE_MS: i64 = 2_000;

/// A kline read's clock: server minus local time, the cut and the
/// settle margin (see [`PublicClient::klines`]), from a server-time read
/// sent at local `before`, answered `server`, received at local `after`.
#[derive(Debug, PartialEq, Eq)]
struct ReadWindow {
    offset: i64,
    cut: i64,
    margin: i64,
}

impl ReadWindow {
    fn new(before: i64, server: i64, after: i64) -> Self {
        let rtt = (after - before).max(0);
        let offset = server - (before + after) / 2;
        Self {
            offset,
            cut: after + offset + rtt,
            margin: REST_SETTLE_MS + 2 * rtt,
        }
    }
}

/// Which REST bars a read may return: those that closed before `cut`
/// (the read's estimate of now). A bar closing at or after `cut` was
/// still forming when read, or closed since; either way the live stream,
/// subscribed before the read, delivers it, so it is dropped here.
/// Returns the index of the first kept bar that closed within `margin`
/// of `cut`: it may still be missing trades, and is read again once
/// `margin` has passed (dropping it would lose a bar that closed just
/// before the subscription, which the stream never sends).
pub fn cut_closed(bars: &mut Vec<Candle>, cut: i64, margin: i64) -> Option<usize> {
    bars.retain(|c| c.close_time.as_millis() < cut);
    bars.iter()
        .position(|c| c.close_time.as_millis() >= cut - margin)
}

/// Client for keyless Binance spot endpoints.
pub struct PublicClient {
    http: reqwest::Client,
    base: String,
    venue: VenueId,
    limiter: Arc<RateLimiter>,
    /// `/api/v3` (spot) or `/fapi/v1` (USDⓈ-M futures): same kline shape.
    prefix: &'static str,
}

impl PublicClient {
    /// `base` is the REST host, e.g. [`super::PUBLIC_DATA_URL`]. Instruments
    /// are tagged with venue `binance`. Requests time out after
    /// [`super::DEFAULT_HTTP_TIMEOUT`].
    pub fn new(base: impl Into<String>) -> Self {
        Self::with_timeout(base, super::DEFAULT_HTTP_TIMEOUT)
    }

    /// [`new`](Self::new) with a request timeout of `timeout`.
    pub fn with_timeout(base: impl Into<String>, timeout: std::time::Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            // Fails only if TLS can't start; `Client::new` then panics too.
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            base: base.into().trim_end_matches('/').to_owned(),
            venue: VenueId::new("binance").unwrap_or_else(|_| unreachable!("valid venue id")),
            limiter: Arc::new(RateLimiter::new(super::limits::default_limits())),
            prefix: "/api/v3",
        }
    }

    /// A client of Binance USDⓈ-M futures' keyless REST at `base` (e.g.
    /// [`super::usdm::LIVE_URL`]): instruments tagged venue
    /// [`super::usdm::VENUE`], klines from `/fapi/v1/klines`. See
    /// [`super::usdm`] for its instruments and funding history.
    pub fn usdm(base: impl Into<String>) -> Self {
        let mut c = Self::new(base);
        c.venue =
            VenueId::new(super::usdm::VENUE).unwrap_or_else(|_| unreachable!("valid venue id"));
        c.prefix = "/fapi/v1";
        c
    }

    /// A client of Binance.US's keyless REST at `base` (normally
    /// [`super::US_REST_URL`]): the spot API, instruments tagged venue
    /// [`super::US_VENUE`]. Binance.US returns a bar for every interval,
    /// empty ones included (SOLUSD 1m: 327 of 1000 had no trade, 2026-12-21).
    pub fn binance_us(base: impl Into<String>) -> Self {
        let mut c = Self::new(base);
        c.set_venue(super::US_VENUE);
        c
    }

    /// Tags this client's instruments with `venue` (a valid venue id
    /// constant): Binance's API served by another exchange.
    pub(crate) fn set_venue(&mut self, venue: &'static str) {
        self.venue = VenueId::new(venue).unwrap_or_else(|_| unreachable!("valid venue id"));
    }

    pub(crate) fn venue(&self) -> &VenueId {
        &self.venue
    }

    pub(crate) fn limiter(&self) -> &Arc<RateLimiter> {
        &self.limiter
    }

    /// Replaces the request timeout.
    pub fn set_timeout(&mut self, timeout: std::time::Duration) {
        self.http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
    }

    /// Paces requests through `limiter` instead of a private one (share it
    /// with every client of the same host).
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    pub(crate) async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value, ExchangeError> {
        let keys: Vec<String> = query.iter().map(|(k, _)| format!("{k}=")).collect();
        admit(&self.limiter, Method::Get, path, &keys.join("&")).await?;
        let res = self
            .http
            .get(format!("{}{path}", self.base))
            .query(query)
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.to_string()))?;
        let status = res.status();
        let header = |name: &str| -> Option<u64> {
            res.headers().get(name)?.to_str().ok()?.trim().parse().ok()
        };
        let seen = HttpResponse {
            status: status.as_u16(),
            used_weight_1m: header("x-mbx-used-weight-1m"),
            order_count_10s: None,
            retry_after: header("retry-after"),
            body: String::new(),
        };
        observe(&self.limiter, &seen);
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.to_string()))?;
        if !status.is_success() {
            // 429/418 are rate-limit bans; surface them rather than retry blindly.
            return Err(ExchangeError::Http(format!(
                "{path}: HTTP {status}: {body}"
            )));
        }
        serde_json::from_str(&body).map_err(|e| ExchangeError::Decode(format!("{path}: {e}")))
    }

    /// Closed candles for `symbol` with `start <= open_time < end`, oldest
    /// first. Paginates by 1000. The still-forming candle (close time not
    /// yet passed on Binance's clock) is never returned: a backtest must not see a bar the
    /// live engine wouldn't have (invariant 2).
    pub async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let path = format!("{}/klines", self.prefix);
        self.klines_at(&path, symbol, interval, start, end).await
    }

    /// A perpetual's mark-price bars (`/fapi/v1/markPriceKlines`, same row
    /// shape as klines; volumes are "0"), closed only, as
    /// [`klines`](Self::klines). Futures clients only.
    pub async fn mark_klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        if self.prefix != "/fapi/v1" {
            return Err(ExchangeError::Decode(
                "mark price bars are futures only".into(),
            ));
        }
        self.klines_at("/fapi/v1/markPriceKlines", symbol, interval, start, end)
            .await
    }

    /// Closed bars of `path`, judged by Binance's clock, not ours: a
    /// local clock running ahead would take the forming bar (partial
    /// OHLC) as closed, and the stream's final copy would then be dropped
    /// as a duplicate. Reads `{prefix}/time` first: its estimate of
    /// server now is off by at most half the round trip `rtt`. Cut = that
    /// estimate + `rtt` (a bar that closed before the subscription is
    /// before it whatever the error); margin = [`REST_SETTLE_MS`] + 2·`rtt`
    /// (every bar that may still be forming or missing trades falls in
    /// it); those are read again once the margin has passed
    /// ([`cut_closed`]), when each has been closed ≥ `REST_SETTLE_MS`.
    async fn klines_at(
        &self,
        path: &str,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let before = now_millis();
        let time = self.get(&format!("{}/time", self.prefix), &[]).await?;
        let server = time["serverTime"]
            .as_i64()
            .ok_or_else(|| ExchangeError::Decode("serverTime".into()))?;
        let after = now_millis();
        let ReadWindow {
            offset,
            cut,
            margin,
        } = ReadWindow::new(before, server, after);
        let mut out = self
            .klines_page_walk(path, symbol, interval, start.as_millis(), end, cut)
            .await?;
        if let Some(i) = cut_closed(&mut out, cut, margin) {
            let settled_at = cut + margin - offset; // local clock
            let wait = settled_at - now_millis();
            if wait > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
            }
            let from = out[i].open_time.as_millis();
            out.truncate(i);
            let mut again = self
                .klines_page_walk(path, symbol, interval, from, end, cut)
                .await?;
            cut_closed(&mut again, cut, margin);
            out.extend(again);
        }
        Ok(out)
    }

    /// Every bar with `from <= open_time < end` and close before `cut`,
    /// page by page.
    async fn klines_page_walk(
        &self,
        path: &str,
        symbol: &Symbol,
        interval: Interval,
        from: i64,
        end: Timestamp,
        cut: i64,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let id = InstrumentId::new(self.venue.clone(), symbol.clone());
        let mut out = Vec::new();
        let mut cursor = from;
        while cursor < end.as_millis() {
            let page = self
                .get(
                    path,
                    &[
                        ("symbol", symbol.to_string()),
                        ("interval", interval.code().to_owned()),
                        ("startTime", cursor.to_string()),
                        ("endTime", (end.as_millis() - 1).to_string()),
                        ("limit", KLINE_LIMIT.to_string()),
                    ],
                )
                .await?;
            let candles = parse_klines(&page, &id, interval)?;
            let n = candles.len();
            for c in candles {
                if c.open_time.as_millis() < cursor {
                    return Err(ExchangeError::Decode("klines went backwards".into()));
                }
                cursor = c.open_time.as_millis() + 1;
                if c.close_time.as_millis() < cut && c.open_time < end {
                    out.push(c);
                }
            }
            if n < KLINE_LIMIT {
                break;
            }
        }
        Ok(out)
    }

    /// Current reference data (tick, lot, minimums) for one spot symbol.
    /// Filters are today's: Binance has changed tick sizes over time, so an
    /// old backtest uses current filters, an approximation.
    pub async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        if self.prefix == "/fapi/v1" {
            return self.perp_instrument(symbol).await.map(|p| p.instrument);
        }
        let info = self
            .get("/api/v3/exchangeInfo", &[("symbol", symbol.to_string())])
            .await?;
        super::limits::apply_published(&self.limiter, &info);
        parse_exchange_info(&info, &self.venue)
    }
}

impl PublicClient {
    /// Whether each of `symbols` is trading now (`exchangeInfo` status
    /// `TRADING`; `HALT`, `BREAK` or any other status: not). One request
    /// for all; if Binance refuses it for an unknown symbol (`-1121`,
    /// e.g. one delisted since), each is asked on its own and an unknown
    /// one counts as not trading.
    pub async fn trading_status(
        &self,
        symbols: &[Symbol],
    ) -> Result<HashMap<Symbol, bool>, ExchangeError> {
        let list = |s: &[Symbol]| {
            let names: Vec<String> = s.iter().map(|s| format!("\"{s}\"")).collect();
            format!("[{}]", names.join(","))
        };
        match self
            .get("/api/v3/exchangeInfo", &[("symbols", list(symbols))])
            .await
        {
            Ok(info) => parse_status(&info),
            Err(e) if invalid_symbol(&e) => {
                let mut out = HashMap::new();
                for s in symbols {
                    match self
                        .get("/api/v3/exchangeInfo", &[("symbol", s.to_string())])
                        .await
                    {
                        Ok(info) => out.extend(parse_status(&info)?),
                        Err(e) if invalid_symbol(&e) => {
                            out.insert(s.clone(), false);
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(out)
            }
            Err(e) => Err(e),
        }
    }
}

/// Binance's "Invalid symbol" (`-1121`). The public client reports venue
/// errors as HTTP errors with the body (so the feed retries a 429 as
/// before); this looks for the code in that body.
fn invalid_symbol(e: &ExchangeError) -> bool {
    matches!(e, ExchangeError::Http(m) if m.contains("\"code\":-1121"))
}

/// `exchangeInfo`'s symbols → trading or not.
pub(crate) fn parse_status(info: &Value) -> Result<HashMap<Symbol, bool>, ExchangeError> {
    info["symbols"]
        .as_array()
        .ok_or_else(|| decode("exchangeInfo: no symbols"))?
        .iter()
        .map(|s| {
            let symbol: Symbol = str_field(&s["symbol"], "symbol")?;
            let status = s["status"].as_str().ok_or_else(|| decode("status"))?;
            Ok((symbol, status == "TRADING"))
        })
        .collect()
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn decode(what: &str) -> ExchangeError {
    ExchangeError::Decode(what.to_owned())
}

pub(crate) fn str_field<T: FromStr>(v: &Value, what: &str) -> Result<T, ExchangeError> {
    v.as_str()
        .ok_or_else(|| decode(what))?
        .parse()
        .map_err(|_| decode(what))
}

fn int_field(v: &Value, what: &str) -> Result<i64, ExchangeError> {
    v.as_i64().ok_or_else(|| decode(what))
}

/// Parses a `/api/v3/klines` page: rows of
/// `[openTime, open, high, low, close, volume, closeTime, quoteVolume, ...]`.
pub(crate) fn parse_klines(
    page: &Value,
    id: &InstrumentId,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    page.as_array()
        .ok_or_else(|| decode("klines: not an array"))?
        .iter()
        .map(|row| {
            let r = row
                .as_array()
                .filter(|r| r.len() >= 8)
                .ok_or_else(|| decode("kline row"))?;
            Candle::new(CandleSpec {
                instrument: id.clone(),
                interval,
                open_time: Timestamp::from_millis(int_field(&r[0], "kline open time")?),
                close_time: Timestamp::from_millis(int_field(&r[6], "kline close time")?),
                open: str_field::<Price>(&r[1], "kline open")?,
                high: str_field::<Price>(&r[2], "kline high")?,
                low: str_field::<Price>(&r[3], "kline low")?,
                close: str_field::<Price>(&r[4], "kline close")?,
                volume: str_field::<Qty>(&r[5], "kline volume")?,
                quote_volume: str_field::<Notional>(&r[7], "kline quote volume")?,
            })
            .map_err(|e| ExchangeError::Decode(e.to_string()))
        })
        .collect()
}

/// Parses `/api/v3/exchangeInfo?symbol=X` into an instrument.
pub(crate) fn parse_exchange_info(
    info: &Value,
    venue: &VenueId,
) -> Result<Instrument, ExchangeError> {
    let s = info["symbols"]
        .as_array()
        .and_then(|a| a.first())
        .ok_or_else(|| decode("exchangeInfo: no symbol"))?;
    let filter = |kind: &str| {
        s["filters"]
            .as_array()
            .and_then(|fs| fs.iter().find(|f| f["filterType"] == kind))
    };
    let price = filter("PRICE_FILTER").ok_or_else(|| decode("PRICE_FILTER"))?;
    let lot = filter("LOT_SIZE").ok_or_else(|| decode("LOT_SIZE"))?;
    // Newer symbols use NOTIONAL, older ones MIN_NOTIONAL.
    let notional = filter("NOTIONAL")
        .or_else(|| filter("MIN_NOTIONAL"))
        .ok_or_else(|| decode("NOTIONAL"))?;
    let symbol: Symbol = str_field(&s["symbol"], "symbol")?;
    let price_band = parse_price_band(filter("PERCENT_PRICE_BY_SIDE"), filter("PERCENT_PRICE"))?;
    Instrument::new(InstrumentSpec {
        id: InstrumentId::new(venue.clone(), symbol),
        class: AssetClass::Spot,
        base: Asset::new(s["baseAsset"].as_str().ok_or_else(|| decode("baseAsset"))?)
            .map_err(|e| ExchangeError::Decode(e.to_string()))?,
        quote: Asset::new(
            s["quoteAsset"]
                .as_str()
                .ok_or_else(|| decode("quoteAsset"))?,
        )
        .map_err(|e| ExchangeError::Decode(e.to_string()))?,
        tick_size: str_field(&price["tickSize"], "tickSize")?,
        lot_size: str_field(&lot["stepSize"], "stepSize")?,
        min_qty: str_field(&lot["minQty"], "minQty")?,
        min_notional: str_field(&notional["minNotional"], "minNotional")?,
        price_band,
        max_open_orders: cap(filter("MAX_NUM_ORDERS"), "maxNumOrders")?,
        max_open_stops: cap(filter("MAX_NUM_ALGO_ORDERS"), "maxNumAlgoOrders")?,
    })
    .map_err(|e| ExchangeError::Decode(e.to_string()))
}

/// An open-order cap from its filter (`MAX_NUM_ORDERS`,
/// `MAX_NUM_ALGO_ORDERS`). No filter: no cap. Present but malformed: an
/// error.
pub(crate) fn cap(filter: Option<&Value>, key: &str) -> Result<Option<u32>, ExchangeError> {
    filter
        .map(|f| {
            f[key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| decode(key))
        })
        .transpose()
}

/// The price band from `PERCENT_PRICE_BY_SIDE`, or from the older
/// `PERCENT_PRICE` (one pair of multipliers for both sides). Neither: no
/// band. Present but malformed: an error, never a guess.
fn parse_price_band(
    by_side: Option<&Value>,
    legacy: Option<&Value>,
) -> Result<Option<PriceBand>, ExchangeError> {
    let mult = |f: &Value, key: &str| {
        f[key]
            .as_str()
            .and_then(|s| Decimal::from_str_exact(s).ok())
            .ok_or_else(|| decode(key))
    };
    let minutes = |f: &Value| {
        f["avgPriceMins"]
            .as_u64()
            .and_then(|m| u32::try_from(m).ok())
            .ok_or_else(|| decode("avgPriceMins"))
    };
    Ok(match (by_side, legacy) {
        (Some(f), _) => Some(PriceBand {
            bid_up: mult(f, "bidMultiplierUp")?,
            bid_down: mult(f, "bidMultiplierDown")?,
            ask_up: mult(f, "askMultiplierUp")?,
            ask_down: mult(f, "askMultiplierDown")?,
            avg_minutes: minutes(f)?,
        }),
        (None, Some(f)) => {
            let (up, down) = (mult(f, "multiplierUp")?, mult(f, "multiplierDown")?);
            Some(PriceBand {
                bid_up: up,
                bid_down: down,
                ask_up: up,
                ask_down: down,
                avg_minutes: minutes(f)?,
            })
        }
        (None, None) => None,
    })
}

#[cfg(test)]
mod tests {

    /// Binance.US's BTCUSD exchangeInfo (2026-12-21, filters as sent):
    /// legacy `MIN_NOTIONAL` read as the minimum, the venue id is
    /// `binance-us`, the quote USD.
    #[test]
    fn binance_us_instruments_carry_their_own_venue() {
        let body = r#"{"symbols": [{"symbol": "BTCUSD", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USD", "filters": [{"filterType": "PRICE_FILTER", "minPrice": "0.01000000", "maxPrice": "1000000.00000000", "tickSize": "0.01000000"}, {"filterType": "PERCENT_PRICE", "multiplierUp": "5", "multiplierDown": "0.2", "avgPriceMins": 5}, {"filterType": "LOT_SIZE", "minQty": "0.00001000", "maxQty": "9000.00000000", "stepSize": "0.00001000"}, {"filterType": "MIN_NOTIONAL", "minNotional": "1.00000000", "applyToMarket": true, "avgPriceMins": 5}, {"filterType": "MAX_NUM_ORDERS", "maxNumOrders": 200}, {"filterType": "MAX_NUM_ALGO_ORDERS", "maxNumAlgoOrders": 5}]}]}"#;
        let c = PublicClient::binance_us(super::super::US_REST_URL);
        let info: Value = serde_json::from_str(body).unwrap();
        let i = parse_exchange_info(&info, c.venue()).unwrap();
        assert_eq!(i.id.to_string(), "binance-us:BTCUSD");
        assert_eq!(i.quote.as_str(), "USD");
        assert_eq!(i.min_notional, Notional::new(rust_decimal_macros::dec!(1)));
        assert_eq!(i.max_open_orders, Some(200));
    }

    use super::*;
    use rust_decimal_macros::dec;

    fn btc() -> InstrumentId {
        "binance:BTCUSDT".parse().unwrap()
    }

    /// 1m bars opening at minute 0..n (close = open + 59,999 ms).
    fn minutes(n: i64) -> Vec<Candle> {
        let row = |m: i64| {
            let o = m * 60_000;
            format!(
                r#"[{o},"1","1","1","1","1",{},"1",1,"0","0","0"]"#,
                o + 59_999
            )
        };
        let body = format!("[{}]", (0..n).map(row).collect::<Vec<_>>().join(","));
        parse_klines(&serde_json::from_str(&body).unwrap(), &btc(), Interval::M1).unwrap()
    }

    /// Read at server time 180,500 (cut) with a 2,000 ms margin: bars 0
    /// and 1 (closes 59,999, 119,999) are settled, bar 2 (close 179,999)
    /// closed 501 ms ago, inside the margin → kept but read again (index
    /// 2), bar 3 (close 239,999) still forming → dropped.
    #[test]
    fn a_bar_closed_inside_the_margin_is_read_again_the_forming_one_dropped() {
        let mut bars = minutes(4);
        assert_eq!(cut_closed(&mut bars, 180_500, 2_000), Some(2));
        assert_eq!(bars.len(), 3);
        // Past the margin: nothing to read again.
        let mut bars = minutes(4);
        assert_eq!(cut_closed(&mut bars, 182_000, 2_000), None);
        assert_eq!(bars.len(), 3);
        // Exactly at a close: that bar is not closed yet.
        let mut bars = minutes(4);
        assert_eq!(cut_closed(&mut bars, 179_999, 2_000), None);
        assert_eq!(bars.len(), 2);
    }

    /// Sent at local 1,000, answered 10,000,500, back at 1,200: rtt 200,
    /// offset 10,000,500 − 1,100 = 9,999,400; cut = 1,200 + offset + 200
    /// = 10,000,800 (server time); margin 2,000 + 400.
    #[test]
    fn the_read_window_follows_the_server_clock() {
        assert_eq!(
            ReadWindow::new(1_000, 10_000_500, 1_200),
            ReadWindow {
                offset: 9_999_400,
                cut: 10_000_800,
                margin: 2_400,
            }
        );
    }

    /// Shape copied from Binance's API docs.
    const KLINES: &str = r#"[
      [1704067200000, "42283.58000000", "42554.57000000", "42261.02000000", "42475.23000000",
       "1271.68108000", 1704070799999, "53957248.97378930", 47134, "682.57581000",
       "28957416.81909260", "0"]
    ]"#;

    #[test]
    fn parses_klines_exactly() {
        let page: Value = serde_json::from_str(KLINES).unwrap();
        let c = &parse_klines(&page, &btc(), Interval::H1).unwrap()[0];
        assert_eq!(c.open_time, Timestamp::from_millis(1_704_067_200_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_704_070_799_999));
        assert_eq!(c.close, Price::new(dec!(42475.23)));
        assert_eq!(c.quote_volume, Notional::new(dec!(53957248.97378930)));
    }

    #[test]
    fn numeric_price_is_a_decode_error() {
        let page: Value =
            serde_json::from_str(&KLINES.replace("\"42475.23000000\"", "42475.23")).unwrap();
        assert!(matches!(
            parse_klines(&page, &btc(), Interval::H1),
            Err(ExchangeError::Decode(_))
        ));
    }

    #[test]
    fn inconsistent_bar_is_a_decode_error() {
        // high below close
        let page: Value =
            serde_json::from_str(&KLINES.replace("42554.57000000", "1.00000000")).unwrap();
        assert!(parse_klines(&page, &btc(), Interval::H1).is_err());
    }

    const EXCHANGE_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING",
      "baseAsset":"BTC","quoteAsset":"USDT","filters":[
        {"filterType":"PRICE_FILTER","minPrice":"0.01000000","maxPrice":"1000000.00000000","tickSize":"0.01000000"},
        {"filterType":"LOT_SIZE","minQty":"0.00001000","maxQty":"9000.00000000","stepSize":"0.00001000"},
        {"filterType":"NOTIONAL","minNotional":"5.00000000","applyMinToMarket":true}]}]}"#;

    /// BTCUSDT's band as Binance publishes it (mainnet and demo, Oct 2026).
    #[test]
    fn parses_price_band() {
        let with = EXCHANGE_INFO.replace(
            r#""applyMinToMarket":true}"#,
            r#""applyMinToMarket":true},
            {"filterType":"PERCENT_PRICE_BY_SIDE","bidMultiplierUp":"1.2","bidMultiplierDown":"0.5",
             "askMultiplierUp":"2","askMultiplierDown":"0.8","avgPriceMins":5}"#,
        );
        let venue = VenueId::new("binance").unwrap();
        let i = parse_exchange_info(&serde_json::from_str(&with).unwrap(), &venue).unwrap();
        assert_eq!(
            i.price_band,
            Some(PriceBand {
                bid_up: dec!(1.2),
                bid_down: dec!(0.5),
                ask_up: dec!(2),
                ask_down: dec!(0.8),
                avg_minutes: 5,
            })
        );
        let legacy = EXCHANGE_INFO.replace(
            r#""applyMinToMarket":true}"#,
            r#""applyMinToMarket":true},
            {"filterType":"PERCENT_PRICE","multiplierUp":"5","multiplierDown":"0.2","avgPriceMins":5}"#,
        );
        let i = parse_exchange_info(&serde_json::from_str(&legacy).unwrap(), &venue).unwrap();
        let b = i.price_band.unwrap();
        assert_eq!(
            (b.bid_up, b.ask_up, b.bid_down, b.ask_down),
            (dec!(5), dec!(5), dec!(0.2), dec!(0.2))
        );
        let none = parse_exchange_info(&serde_json::from_str(EXCHANGE_INFO).unwrap(), &venue);
        assert_eq!(none.unwrap().price_band, None);
        let float = with.replace(r#""bidMultiplierUp":"1.2""#, r#""bidMultiplierUp":1.2"#);
        assert!(parse_exchange_info(&serde_json::from_str(&float).unwrap(), &venue).is_err());
    }

    /// BTCUSDT's caps as Binance publishes them (demo, Oct 2026).
    #[test]
    fn parses_open_order_caps() {
        let venue = VenueId::new("binance").unwrap();
        let with = EXCHANGE_INFO.replace(
            r#""applyMinToMarket":true}"#,
            r#""applyMinToMarket":true},
            {"filterType":"MAX_NUM_ORDERS","maxNumOrders":200},
            {"filterType":"MAX_NUM_ALGO_ORDERS","maxNumAlgoOrders":5}"#,
        );
        let i = parse_exchange_info(&serde_json::from_str(&with).unwrap(), &venue).unwrap();
        assert_eq!((i.max_open_orders, i.max_open_stops), (Some(200), Some(5)));
        let none = parse_exchange_info(&serde_json::from_str(EXCHANGE_INFO).unwrap(), &venue);
        let none = none.unwrap();
        assert_eq!((none.max_open_orders, none.max_open_stops), (None, None));
        let text = with.replace(r#""maxNumOrders":200"#, r#""maxNumOrders":"200""#);
        assert!(parse_exchange_info(&serde_json::from_str(&text).unwrap(), &venue).is_err());
    }

    #[test]
    fn parses_instrument_filters() {
        let info: Value = serde_json::from_str(EXCHANGE_INFO).unwrap();
        let i = parse_exchange_info(&info, &VenueId::new("binance").unwrap()).unwrap();
        assert_eq!(i.id, btc());
        assert_eq!(i.tick_size, Price::new(dec!(0.01)));
        assert_eq!(i.lot_size, Qty::new(dec!(0.00001)));
        assert_eq!(i.min_notional, Notional::new(dec!(5)));
    }

    #[test]
    fn status_is_trading_only_when_binance_says_so() {
        let info: Value = serde_json::from_str(
            r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING"},
                           {"symbol":"FTTUSDT","status":"BREAK"},
                           {"symbol":"XYZUSDT","status":"HALT"}]}"#,
        )
        .unwrap();
        let s = parse_status(&info).unwrap();
        assert!(s[&Symbol::new("BTCUSDT").unwrap()]);
        assert!(!s[&Symbol::new("FTTUSDT").unwrap()]);
        assert!(!s[&Symbol::new("XYZUSDT").unwrap()]);
        assert!(parse_status(&serde_json::json!({})).is_err());
    }

    /// Against Binance demo (network, no key): two real pairs trading, and
    /// an unknown one counted as not trading through the per-symbol
    /// fallback. `cargo test -p exchange live_trading_status -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn live_trading_status() {
        let c = PublicClient::new(super::super::DEMO_REST_URL);
        let syms: Vec<Symbol> = ["BTCUSDT", "ETHUSDT", "NOPEUSDT"]
            .iter()
            .map(|s| Symbol::new(s).unwrap())
            .collect();
        let got = c.trading_status(&syms).await.unwrap();
        assert!(got[&syms[0]]);
        assert!(got[&syms[1]]);
        assert!(!got[&syms[2]]);
    }
}
