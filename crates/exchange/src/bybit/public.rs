//! Keyless Bybit REST: spot instruments (filters) and candles.
//!
//! Every reply is `{"retCode": 0, "retMsg": "OK", "result": {...},
//! "time": <server ms>}`; a `retCode` other than 0 is the venue refusing
//! ([`ExchangeError::Venue`]). Numbers are JSON strings, parsed exactly
//! (never through `f64`).
//!
//! Ids: `bybit:BTCUSDT` is Bybit's `BTCUSDT`. Bybit's spot symbol is always
//! `<baseCoin><quoteCoin>` (all 489 pairs, 2026-12-24); the client checks
//! it and skips a pair where it isn't.

use super::PublishedFee;
use crate::ExchangeError;
use crate::rate_limit::RateLimiter;
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, Qty, Symbol, Timestamp, VenueId,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::sync::Arc;
use std::time::Duration;

/// Largest candle page (docs: `limit` in [1, 1000]; `limit=2000` answered
/// 1,000 rows, checked 2026-12-24).
pub const CANDLE_LIMIT: usize = 1000;
/// After an HTTP 403 (Bybit's answer past its IP limit), hold every
/// request this long: the docs say the ban lasts at least 10 minutes.
const BACKOFF: Duration = Duration::from_secs(600);

/// Client for keyless Bybit endpoints. Instruments are read once per
/// client and kept.
pub struct BybitPublicClient {
    http: reqwest::Client,
    base: String,
    venue: VenueId,
    limiter: Arc<RateLimiter>,
    markets: tokio::sync::OnceCell<Vec<BybitMarket>>,
}

/// One Bybit spot pair.
#[derive(Clone, Debug)]
pub struct BybitMarket {
    /// Our instrument (`bybit:BTCUSDT`) with Bybit's filters.
    pub instrument: Instrument,
    /// `""` (ordinary), `"adventure"` (Adventure Zone) or `"xstocks"`
    /// (tokenized stocks); decides the fee table.
    pub symbol_type: String,
    /// `Trading` (the only spot status the docs name).
    pub status: String,
}

impl BybitMarket {
    /// The pair's published VIP 0 fee ([`super::published_fee`]).
    pub fn fee(&self) -> PublishedFee {
        super::published_fee(&self.symbol_type, self.instrument.quote.as_str())
    }
}

impl BybitPublicClient {
    /// `base` is the REST host, normally [`super::REST_URL`]. Requests time
    /// out after [`crate::binance::DEFAULT_HTTP_TIMEOUT`].
    pub fn new(base: impl Into<String>) -> Self {
        Self::with_timeout(base, crate::binance::DEFAULT_HTTP_TIMEOUT)
    }

    /// [`new`](Self::new) with a request timeout of `timeout`.
    pub fn with_timeout(base: impl Into<String>, timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            // Fails only if TLS can't start; `Client::new` then panics too.
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            base: base.into().trim_end_matches('/').to_owned(),
            venue: VenueId::new(super::VENUE).unwrap_or_else(|_| unreachable!("valid venue id")),
            limiter: Arc::new(RateLimiter::new(super::default_limits())),
            markets: tokio::sync::OnceCell::new(),
        }
    }

    /// Paces requests through `limiter` instead of a private one (share it
    /// with every client of the same host: Bybit limits per IP).
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// The `result` of a GET as raw JSON text, and the reply's server time
    /// (ms), once the envelope says `retCode` 0.
    async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<(String, i64), ExchangeError> {
        self.limiter
            .acquire(1, 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let res = self
            .http
            .get(format!("{}{path}", self.base))
            .query(query)
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status();
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        if status.as_u16() == 403 || status.as_u16() == 429 {
            // 403 = "access too frequent" (docs); it is also what a
            // geo-block answers, and holding back costs nothing then.
            self.limiter.block_for(BACKOFF);
            metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
        }
        if !status.is_success() {
            let body: String = body.chars().take(300).collect();
            return Err(ExchangeError::Http(format!(
                "{path}: HTTP {status}: {body}"
            )));
        }
        parse_envelope(&body).map_err(|e| match e {
            ExchangeError::Decode(m) => ExchangeError::Decode(format!("{path}: {m}")),
            other => other,
        })
    }

    /// Every Bybit spot pair with its filters, read once per client (spot
    /// has no pagination: one reply lists all).
    pub async fn markets(&self) -> Result<&[BybitMarket], ExchangeError> {
        self.markets
            .get_or_try_init(|| async {
                let (result, _) = self
                    .get(
                        "/v5/market/instruments-info",
                        &[("category", "spot".to_owned())],
                    )
                    .await?;
                parse_instruments(&result, &self.venue)
            })
            .await
            .map(Vec::as_slice)
    }

    /// `symbol`'s pair. An unknown symbol is
    /// [`ExchangeError::UnknownInstrument`].
    pub async fn market(&self, symbol: &Symbol) -> Result<&BybitMarket, ExchangeError> {
        self.markets()
            .await?
            .iter()
            .find(|m| m.instrument.id.symbol() == symbol)
            .ok_or_else(|| {
                ExchangeError::UnknownInstrument(InstrumentId::new(
                    self.venue.clone(),
                    symbol.clone(),
                ))
            })
    }

    /// `symbol`'s status now, read afresh (the list
    /// [`markets`](Self::markets) keeps is the start's); `None` when Bybit
    /// no longer lists the pair (an empty list: what an unknown symbol
    /// answers, checked 2026-12-24).
    pub async fn status(&self, symbol: &Symbol) -> Result<Option<String>, ExchangeError> {
        let (result, _) = self
            .get(
                "/v5/market/instruments-info",
                &[
                    ("category", "spot".to_owned()),
                    ("symbol", symbol.as_str().to_owned()),
                ],
            )
            .await?;
        #[derive(Deserialize)]
        struct Row {
            symbol: String,
            status: String,
        }
        #[derive(Deserialize)]
        struct List {
            list: Vec<Row>,
        }
        let rows: List =
            serde_json::from_str(&result).map_err(|e| decode(format!("instrument status: {e}")))?;
        Ok(rows
            .list
            .into_iter()
            .find(|r| r.symbol == symbol.as_str())
            .map(|r| r.status))
    }

    /// `symbol`'s filters.
    pub async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        Ok(self.market(symbol).await?.instrument.clone())
    }

    /// Closed candles for `symbol` with `start <= open_time < end`, oldest
    /// first. Bybit pages newest first, `start` and `end` both inclusive on
    /// the open time (checked 2026-12-24): each request asks for bars
    /// opening at or before the cursor (`end`), 1,000 at a time, until a
    /// page comes short or reaches `start`. REST rows carry no "closed"
    /// flag and the newest is the forming bar (close = last trade, docs):
    /// a bar is kept only if it closed before the reply's own server time
    /// (`time`), Bybit's clock, not ours (invariant 2). No 1s bars.
    pub async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let code = interval_code(interval)?;
        let id = self.market(symbol).await?.instrument.id.clone();
        let mut out: Vec<Candle> = Vec::new();
        let mut cursor = end.as_millis() - 1;
        while cursor >= start.as_millis() {
            let (result, server_ms) = self
                .get(
                    "/v5/market/kline",
                    &[
                        ("category", "spot".to_owned()),
                        ("symbol", symbol.as_str().to_owned()),
                        ("interval", code.to_owned()),
                        ("start", start.as_millis().to_string()),
                        ("end", cursor.to_string()),
                        ("limit", CANDLE_LIMIT.to_string()),
                    ],
                )
                .await?;
            let page = parse_candles(&result, &id, interval)?;
            let Some(oldest) = page.iter().map(|c| c.open_time.as_millis()).min() else {
                break;
            };
            if oldest > cursor {
                return Err(decode(format!(
                    "/v5/market/kline: a page for bars up to {cursor} began at {oldest}"
                )));
            }
            let full = page.len() >= CANDLE_LIMIT;
            out.extend(page.into_iter().filter(|c| {
                c.open_time >= start && c.open_time < end && c.close_time.as_millis() < server_ms
            }));
            if !full {
                break;
            }
            cursor = oldest - 1;
        }
        out.sort_by_key(|c| c.open_time);
        out.dedup_by_key(|c| c.open_time);
        Ok(out)
    }
}

/// Bybit's `interval` for `interval` (the WebSocket topic is
/// `kline.<it>.<symbol>`): minutes as numbers, the day `D`. Day bars open
/// at 00:00 UTC and 4h bars at multiples of 4 h UTC (checked 2026-12-24).
/// Bybit has no 1s bars (`interval=1s` answered 10001 "Invalid period!").
pub fn interval_code(interval: Interval) -> Result<&'static str, ExchangeError> {
    Ok(match interval {
        Interval::S1 => {
            return Err(decode("Bybit serves no 1s bars; use 1m or longer"));
        }
        Interval::M1 => "1",
        Interval::M5 => "5",
        Interval::M15 => "15",
        Interval::H1 => "60",
        Interval::H4 => "240",
        Interval::D1 => "D",
    })
}

fn decode(what: impl Into<String>) -> ExchangeError {
    ExchangeError::Decode(what.into())
}

/// Exact decimal from Bybit's number text (`"0.000001"`, `"1e-8"`).
pub(crate) fn dec(text: &str, what: &str) -> Result<Decimal, ExchangeError> {
    let parsed = if text.contains(['e', 'E']) {
        Decimal::from_scientific(text)
    } else {
        Decimal::from_str_exact(text)
    };
    parsed.map_err(|_| decode(format!("{what}: {text:?} is not a decimal")))
}

/// The `result` of a Bybit reply as raw JSON text and the reply's server
/// time (ms); a `retCode` other than 0 is [`ExchangeError::Venue`] with
/// Bybit's code and message.
pub(crate) fn parse_envelope(body: &str) -> Result<(String, i64), ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Envelope<'a> {
        ret_code: i64,
        #[serde(default)]
        ret_msg: String,
        #[serde(borrow, default)]
        result: Option<&'a RawValue>,
        time: i64,
    }
    let e: Envelope = serde_json::from_str(body).map_err(|e| decode(format!("reply: {e}")))?;
    if e.ret_code != 0 {
        return Err(ExchangeError::Venue {
            code: e.ret_code,
            msg: e.ret_msg,
        });
    }
    let result = e
        .result
        .map_or_else(|| "{}".to_owned(), |r| r.get().to_owned());
    Ok((result, e.time))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLot {
    base_precision: String,
    min_order_amt: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPrice {
    tick_size: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInstrument {
    symbol: String,
    base_coin: String,
    quote_coin: String,
    status: String,
    #[serde(default)]
    symbol_type: String,
    lot_size_filter: RawLot,
    price_filter: RawPrice,
}

/// Parses the `result` of `/v5/market/instruments-info?category=spot`.
/// Tick = `priceFilter.tickSize`; lot = `lotSizeFilter.basePrecision` (the
/// base step); minimum notional = `minOrderAmt` (in the quote). Minimum
/// quantity = the lot: the docs mark `minOrderQty` deprecated ("no longer
/// check minOrderQty, check minOrderAmt instead"). No band: the docs leave
/// `riskParameters` (`priceLimitRatioX`/`Y`) unexplained. A pair whose
/// symbol isn't base + quote, or whose names aren't valid ids, is skipped
/// (none on 2026-12-24).
pub fn parse_instruments(result: &str, venue: &VenueId) -> Result<Vec<BybitMarket>, ExchangeError> {
    #[derive(Deserialize)]
    struct List {
        list: Vec<RawInstrument>,
    }
    let raw: List =
        serde_json::from_str(result).map_err(|e| decode(format!("instruments: {e}")))?;
    let mut out: Vec<BybitMarket> = Vec::with_capacity(raw.list.len());
    for r in raw.list {
        if r.symbol != format!("{}{}", r.base_coin, r.quote_coin) {
            tracing::debug!(symbol = %r.symbol, "Bybit pair skipped: symbol isn't base + quote");
            continue;
        }
        let (Ok(base), Ok(quote), Ok(symbol)) = (
            Asset::new(&r.base_coin),
            Asset::new(&r.quote_coin),
            Symbol::new(&r.symbol),
        ) else {
            tracing::debug!(symbol = %r.symbol, "Bybit pair skipped: not a valid id");
            continue;
        };
        let lot = Qty::new(dec(&r.lot_size_filter.base_precision, "basePrecision")?);
        let instrument = Instrument::new(InstrumentSpec {
            id: InstrumentId::new(venue.clone(), symbol),
            class: AssetClass::Spot,
            base,
            quote,
            tick_size: Price::new(dec(&r.price_filter.tick_size, "tickSize")?),
            lot_size: lot,
            min_qty: lot,
            min_notional: Notional::new(dec(&r.lot_size_filter.min_order_amt, "minOrderAmt")?),
            price_band: None,
            max_open_orders: None,
            max_open_stops: None,
        })
        .map_err(|e| decode(format!("instrument {}: {e}", r.symbol)))?;
        out.push(BybitMarket {
            instrument,
            symbol_type: r.symbol_type,
            status: r.status,
        });
    }
    Ok(out)
}

/// Parses the `result` of a kline reply: `list` rows of `[startTime (ms),
/// open, high, low, close, volume (base), turnover (quote)]`, all strings,
/// newest first. Every row becomes a candle (the caller drops the forming
/// one by time); quote volume is `turnover`, exact.
pub(crate) fn parse_candles(
    result: &str,
    id: &InstrumentId,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    #[derive(Deserialize)]
    struct List {
        #[serde(default)]
        list: Vec<Vec<String>>,
    }
    let rows: List = serde_json::from_str(result).map_err(|e| decode(format!("candles: {e}")))?;
    rows.list
        .iter()
        .map(|r| {
            let [ts, o, h, l, c, vol, turnover] = r.as_slice() else {
                return Err(decode(format!(
                    "candle row: want 7 fields, got {}",
                    r.len()
                )));
            };
            let open_time: i64 = ts
                .parse()
                .map_err(|_| decode(format!("candle time {ts:?}")))?;
            candle(id, interval, open_time, [o, h, l, c, vol, turnover])
        })
        .collect()
}

/// A candle from Bybit's text fields (REST and WebSocket share them):
/// open, high, low, close, volume (base), turnover (quote).
pub(crate) fn candle(
    id: &InstrumentId,
    interval: Interval,
    open_time: i64,
    [o, h, l, c, vol, turnover]: [&String; 6],
) -> Result<Candle, ExchangeError> {
    Candle::new(CandleSpec {
        instrument: id.clone(),
        interval,
        open_time: Timestamp::from_millis(open_time),
        close_time: Timestamp::from_millis(open_time + interval.as_millis() - 1),
        open: Price::new(dec(o, "candle open")?),
        high: Price::new(dec(h, "candle high")?),
        low: Price::new(dec(l, "candle low")?),
        close: Price::new(dec(c, "candle close")?),
        volume: Qty::new(dec(vol, "candle volume")?),
        quote_volume: Notional::new(dec(turnover, "candle turnover")?),
    })
    .map_err(|e| decode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn bybit() -> VenueId {
        VenueId::new("bybit").unwrap()
    }

    /// Three pairs of `GET /v5/market/instruments-info?category=spot` on
    /// 2026-12-24 (BTCUSDT and ETHBTC as sent, PEPEUSDT's filters as sent),
    /// plus an xStocks-style pair.
    const INSTRUMENTS: &str = r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","list":[
      {"symbolId":9,"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","innovation":"0","status":"Trading","marginTrading":"utaOnly","stTag":"0","lotSizeFilter":{"basePrecision":"0.000001","quotePrecision":"0.0000001","minOrderQty":"0.000001","maxOrderQty":"210","minOrderAmt":"5","maxOrderAmt":"8000000","maxLimitOrderQty":"210","maxMarketOrderQty":"70","postOnlyMaxLimitOrderSize":"1050"},"priceFilter":{"tickSize":"0.1"},"riskParameters":{"priceLimitRatioX":"0.005","priceLimitRatioY":"0.01"},"symbolType":"","xstockMultiplier":"1"},
      {"symbol":"ETHBTC","baseCoin":"ETH","quoteCoin":"BTC","status":"Trading","lotSizeFilter":{"basePrecision":"0.00001","quotePrecision":"0.0000000001","minOrderQty":"0.00001","maxOrderQty":"120","minOrderAmt":"0.000065","maxOrderAmt":"10"},"priceFilter":{"tickSize":"0.00001"},"symbolType":""},
      {"symbol":"PEPEUSDT","baseCoin":"PEPE","quoteCoin":"USDT","status":"Trading","lotSizeFilter":{"basePrecision":"1","quotePrecision":"0.000000001","minOrderQty":"1","minOrderAmt":"5"},"priceFilter":{"tickSize":"0.000000001"},"symbolType":""},
      {"symbol":"AAPLXUSDT","baseCoin":"AAPLX","quoteCoin":"USDT","status":"Trading","lotSizeFilter":{"basePrecision":"0.001","quotePrecision":"0.0001","minOrderQty":"0.001","minOrderAmt":"1"},"priceFilter":{"tickSize":"0.01"},"symbolType":"xstocks"}
    ]},"retExtInfo":{},"time":1798102517076}"#;

    #[test]
    fn instruments_carry_bybit_filters_exactly() {
        let (result, time) = parse_envelope(INSTRUMENTS).unwrap();
        assert_eq!(time, 1_798_102_517_076);
        let ms = parse_instruments(&result, &bybit()).unwrap();
        assert_eq!(ms.len(), 4);
        let btc = &ms[0];
        assert_eq!(btc.status, "Trading");
        let i = &btc.instrument;
        assert_eq!(i.id.to_string(), "bybit:BTCUSDT");
        assert_eq!((i.base.as_str(), i.quote.as_str()), ("BTC", "USDT"));
        assert_eq!(i.tick_size, Price::new(dec!(0.1)));
        assert_eq!(i.lot_size, Qty::new(dec!(0.000001)));
        assert_eq!(i.min_qty, Qty::new(dec!(0.000001)));
        assert_eq!(i.min_notional, Notional::new(dec!(5)));
        assert!(i.price_band.is_none());
        assert_eq!(btc.fee().taker, dec!(0.001));
        // ETHBTC: the minimum is in BTC.
        let eth = &ms[1].instrument;
        assert_eq!(eth.min_notional, Notional::new(dec!(0.000065)));
        assert_eq!(eth.tick_size, Price::new(dec!(0.00001)));
        let pepe = &ms[2].instrument;
        assert_eq!(pepe.lot_size, Qty::new(dec!(1)));
        assert_eq!(
            pepe.round_qty(Qty::new(dec!(123456.7))),
            Qty::new(dec!(123456))
        );
        assert_eq!(ms[3].fee().taker, dec!(0.002));
    }

    #[test]
    fn a_symbol_that_isnt_base_plus_quote_is_skipped() {
        let odd = INSTRUMENTS.replace(r#""symbol":"ETHBTC""#, r#""symbol":"ETHBTC2""#);
        let (result, _) = parse_envelope(&odd).unwrap();
        let ms = parse_instruments(&result, &bybit()).unwrap();
        assert_eq!(ms.len(), 3);
        assert!(
            ms.iter()
                .all(|m| m.instrument.id.symbol().as_str() != "ETHBTC")
        );
    }

    #[test]
    fn a_refusal_is_a_venue_error() {
        // As Bybit answered klines for an unknown symbol on 2026-12-24.
        let body = r#"{"retCode":10001,"retMsg":"Not supported symbols","result":{},"retExtInfo":{},"time":1798102586030}"#;
        match parse_envelope(body) {
            Err(ExchangeError::Venue { code, msg }) => {
                assert_eq!(code, 10001);
                assert!(msg.contains("Not supported"));
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_envelope("not json").is_err());
    }

    /// `GET /v5/market/kline?category=spot&symbol=BTCUSDT&interval=60&limit=3`
    /// on 2026-12-24, as sent (the first row is the forming bar; the
    /// client drops it by time, not here).
    #[test]
    fn candle_rows_parse_exactly_turnover_is_quote_volume() {
        let body = r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","symbol":"BTCUSDT","list":[["1798099200000","47822.6","48294.2","47803.2","48052.2","1009.977413","48526243.91130843"],["1798095600000","47625.8","47890.9","47622","47822.6","663.339892","31703946.479624"],["1798092000000","47743.5","47982.1","47545.3","47625.8","883.842809","42225449.90420372"]]},"retExtInfo":{},"time":1798102517279}"#;
        let id: InstrumentId = "bybit:BTCUSDT".parse().unwrap();
        let (result, _) = parse_envelope(body).unwrap();
        let page = parse_candles(&result, &id, Interval::H1).unwrap();
        assert_eq!(page.len(), 3);
        let c = &page[1];
        assert_eq!(c.instrument, id);
        assert_eq!(c.open_time, Timestamp::from_millis(1_798_095_600_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_798_099_199_999));
        assert_eq!(
            (c.open, c.high, c.low, c.close),
            (
                Price::new(dec!(47625.8)),
                Price::new(dec!(47890.9)),
                Price::new(dec!(47622)),
                Price::new(dec!(47822.6))
            )
        );
        assert_eq!(c.volume, Qty::new(dec!(663.339892)));
        assert_eq!(c.quote_volume, Notional::new(dec!(31703946.479624)));
        let short = r#"{"list":[["1798095600000","1","1","1","1","0"]]}"#;
        assert!(parse_candles(short, &id, Interval::H1).is_err());
        assert!(
            parse_candles(r#"{"list":[]}"#, &id, Interval::H1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn intervals_are_bybit_codes_and_1s_is_refused() {
        assert_eq!(interval_code(Interval::M1).unwrap(), "1");
        assert_eq!(interval_code(Interval::M15).unwrap(), "15");
        assert_eq!(interval_code(Interval::H1).unwrap(), "60");
        assert_eq!(interval_code(Interval::H4).unwrap(), "240");
        assert_eq!(interval_code(Interval::D1).unwrap(), "D");
        assert!(interval_code(Interval::S1).is_err());
        assert_eq!(super::dec("1e-8", "x").unwrap(), dec!(0.00000001));
        assert!(super::dec("x", "x").is_err());
    }

    /// A local server playing Bybit with 2,500 1m bars (0..2500) and a
    /// server time inside bar 2499 (forming). `klines` asks pages back by
    /// `end` (inclusive) with `start` fixed, drops the forming bar by the
    /// reply's `time`, keeps `[start, end)`, returns oldest first, and
    /// stops after a short page.
    #[tokio::test]
    async fn klines_page_back_by_end_and_drop_the_forming_bar() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let m = 60_000_i64;
        let t0 = 1_704_067_200_000_i64; // 2024-01-01 00:00 UTC
        let n = 2_500_i64;
        let server_time = t0 + (n - 1) * m + 30_000;
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let k = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..k]).to_string();
                let line = req.lines().next().unwrap().to_owned();
                let body = if line.contains("instruments-info") {
                    INSTRUMENTS.to_owned()
                } else {
                    let arg = |name: &str| -> i64 {
                        line.split(&format!("{name}="))
                            .nth(1)
                            .unwrap()
                            .split(['&', ' '])
                            .next()
                            .unwrap()
                            .parse()
                            .unwrap()
                    };
                    assert!(line.contains("symbol=BTCUSDT") && line.contains("interval=1&"));
                    assert!(line.contains("category=spot"), "{line}");
                    let (start, end, limit) = (arg("start"), arg("end"), arg("limit"));
                    asked.push((start, end));
                    let rows: Vec<String> = (0..n)
                        .rev()
                        .filter(|i| (start..=end).contains(&(t0 + i * m)))
                        .take(limit as usize)
                        .map(|i| {
                            format!(
                                r#"["{}","{p}","{p}","{p}","{p}","1","{p}"]"#,
                                t0 + i * m,
                                p = i + 10
                            )
                        })
                        .collect();
                    format!(
                        r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"spot","symbol":"BTCUSDT","list":[{}]}},"retExtInfo":{{}},"time":{server_time}}}"#,
                        rows.join(",")
                    )
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
                assert!(asked.len() <= 3, "asked past the start: {asked:?}");
                if asked.len() == 3 {
                    return asked;
                }
            }
        });
        let c = BybitPublicClient::new(format!("http://{addr}"));
        let sym = Symbol::new("BTCUSDT").unwrap();
        // From bar 100 to past the end: bars 100..=2498 (2499 forming).
        let bars = c
            .klines(
                &sym,
                Interval::M1,
                Timestamp::from_millis(t0 + 100 * m),
                Timestamp::from_millis(t0 + 3_000 * m),
            )
            .await
            .unwrap();
        assert_eq!(bars.len(), 2_399);
        assert_eq!(bars[0].open_time, Timestamp::from_millis(t0 + 100 * m));
        assert_eq!(bars[0].close, Price::new(dec!(110)));
        assert_eq!(
            bars.last().unwrap().open_time,
            Timestamp::from_millis(t0 + 2_498 * m)
        );
        // Pages: bars 2499..1500, 1499..500, then 499..100 (short: done).
        let asked = server.await.unwrap();
        assert_eq!(
            asked,
            vec![
                (t0 + 100 * m, t0 + 3_000 * m - 1),
                (t0 + 100 * m, t0 + 1_500 * m - 1),
                (t0 + 100 * m, t0 + 500 * m - 1),
            ]
        );
        let unknown = c.instrument(&Symbol::new("NOPEUSDT").unwrap()).await;
        assert!(matches!(unknown, Err(ExchangeError::UnknownInstrument(_))));
    }

    /// Against Bybit itself (run with `--ignored`): BTCUSDT's filters, and
    /// 2024's first day of 1h bars, 24 of them, contiguous.
    #[tokio::test]
    #[ignore = "network: live Bybit"]
    async fn live_instruments_and_history() {
        let c = BybitPublicClient::new(super::super::REST_URL);
        let sym = Symbol::new("BTCUSDT").unwrap();
        let i = c.instrument(&sym).await.unwrap();
        assert_eq!(i.quote.as_str(), "USDT");
        let t0 = 1_704_067_200_000_i64;
        let bars = c
            .klines(
                &sym,
                Interval::H1,
                Timestamp::from_millis(t0),
                Timestamp::from_millis(t0 + 24 * 3_600_000),
            )
            .await
            .unwrap();
        assert_eq!(bars.len(), 24);
        assert!(
            bars.windows(2)
                .all(|w| w[1].open_time.as_millis() - w[0].open_time.as_millis() == 3_600_000)
        );
        assert_eq!(c.status(&sym).await.unwrap().as_deref(), Some("Trading"));
        assert_eq!(
            c.status(&Symbol::new("NOPEUSDT").unwrap()).await.unwrap(),
            None
        );
        eprintln!("{i:?}\nfirst {:?}", bars[0]);
    }
}
