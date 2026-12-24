//! Keyless OKX REST: spot instruments (filters) and candles.
//!
//! Every reply is `{"code": "0", "msg": "", "data": [...]}`; a code other
//! than `"0"` is the venue refusing ([`ExchangeError::Venue`]). Numbers are
//! JSON strings, parsed exactly (never through `f64`).
//!
//! Ids: `okx:BTCUSDT` is OKX's `BTC-USDT`. OKX's instId is always
//! `<baseCcy>-<quoteCcy>` (all 1,261 spot pairs, 2026-12-23), so the
//! client reads the instrument list once and finds the pair whose base and
//! quote spell the symbol; two pairs spelling one symbol would be refused
//! (none did on 2026-12-23).

use super::weight;
use crate::ExchangeError;
use crate::rate_limit::RateLimiter;
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, Qty, Symbol, Timestamp, VenueId,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Largest candle page on both candle endpoints (docs: "The maximum is
/// 300", read 2026-12-23; `limit=1000` answered 300 rows, checked).
pub const CANDLE_LIMIT: usize = 300;
/// `/market/candles` serves only the newest 1,440 bars (docs); a range
/// starting within this many bars of now is read there, older ones from
/// `/market/history-candles` (a margin under 1,440 for the bars that close
/// while paging).
const RECENT_BARS: i64 = 1_400;
/// After a 429 from OKX, hold every request this long (its windows are
/// 2 s long).
const BACKOFF: Duration = Duration::from_secs(5);

/// Client for keyless OKX endpoints. Instruments are read once per client
/// and kept (one 1.3 MB reply lists every spot pair).
pub struct OkxPublicClient {
    http: reqwest::Client,
    base: String,
    venue: VenueId,
    limiter: Arc<RateLimiter>,
    markets: tokio::sync::OnceCell<Vec<OkxMarket>>,
    /// Ask for demo trading's data (`x-simulated-trading: 1`): its own
    /// pair list, filters and candles (its book trades apart from
    /// production's: other volumes, prices close but not equal; checked
    /// 2026-12-24, BTC-USDT 1m volume 199 demo vs 2.2 production).
    demo: bool,
}

/// One OKX spot pair.
#[derive(Clone, Debug)]
pub struct OkxMarket {
    /// Our instrument (`okx:BTCUSDT`) with OKX's filters.
    pub instrument: Instrument,
    /// OKX's instrument id (`BTC-USDT`).
    pub inst_id: String,
    /// `live`, `suspend`, `preopen` (listing soon) or `test`.
    pub state: String,
}

impl OkxPublicClient {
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
            demo: false,
        }
    }

    /// Reads demo trading's data instead of production's (see the field):
    /// a demo run decides on the book its orders fill in.
    pub fn demo(mut self) -> Self {
        self.demo = true;
        self
    }

    /// Paces requests through `limiter` instead of a private one (share it
    /// with every client of the same host: OKX limits per IP).
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// The `data` of a GET, as raw JSON text, once the envelope says
    /// `code` `"0"`.
    async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        weight: u64,
    ) -> Result<String, ExchangeError> {
        self.limiter
            .acquire(weight, 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let mut req = self.http.get(format!("{}{path}", self.base)).query(query);
        if self.demo {
            req = req.header("x-simulated-trading", "1");
        }
        let res = req
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status();
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        if status.as_u16() == 429 {
            self.limiter.block_for(BACKOFF);
            metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
        }
        if !status.is_success() {
            return Err(ExchangeError::Http(format!(
                "{path}: HTTP {status}: {body}"
            )));
        }
        parse_envelope(&body).map_err(|e| match e {
            ExchangeError::Decode(m) => ExchangeError::Decode(format!("{path}: {m}")),
            other => other,
        })
    }

    /// Every OKX spot pair with its filters, read once per client.
    pub async fn markets(&self) -> Result<&[OkxMarket], ExchangeError> {
        self.markets
            .get_or_try_init(|| async {
                let data = self
                    .get(
                        "/api/v5/public/instruments",
                        &[("instType", "SPOT".to_owned())],
                        weight::INSTRUMENTS,
                    )
                    .await?;
                parse_instruments(&data, &self.venue)
            })
            .await
            .map(Vec::as_slice)
    }

    /// `symbol`'s pair (`BTCUSDT` = `BTC-USDT`). An unknown symbol is
    /// [`ExchangeError::UnknownInstrument`].
    pub async fn market(&self, symbol: &Symbol) -> Result<&OkxMarket, ExchangeError> {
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

    /// `inst_id`'s state now (`live`, `suspend`, `preopen`, `test`, …),
    /// read afresh (the list [`markets`](Self::markets) keeps is the
    /// start's); `None` when OKX no longer lists the pair (51001 or an
    /// empty answer).
    pub async fn state(&self, inst_id: &str) -> Result<Option<String>, ExchangeError> {
        let data = match self
            .get(
                "/api/v5/public/instruments",
                &[
                    ("instType", "SPOT".to_owned()),
                    ("instId", inst_id.to_owned()),
                ],
                weight::INSTRUMENTS,
            )
            .await
        {
            Ok(d) => d,
            Err(ExchangeError::Venue { code: 51001, .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct State {
            inst_id: String,
            state: String,
        }
        let rows: Vec<State> =
            serde_json::from_str(&data).map_err(|e| decode(format!("instrument state: {e}")))?;
        Ok(rows
            .into_iter()
            .find(|r| r.inst_id == inst_id)
            .map(|r| r.state))
    }

    /// `symbol`'s filters.
    pub async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        Ok(self.market(symbol).await?.instrument.clone())
    }

    /// Closed candles for `symbol` with `start <= open_time < end`, oldest
    /// first. OKX pages newest first: each request asks for bars opening
    /// before (`after`) the oldest one seen, 300 at a time, until `start`
    /// is passed or nothing older comes. A range starting within the last
    /// 1,400 bars is read from `/market/candles`, otherwise from
    /// `/market/history-candles` (which also serves the newest bars,
    /// checked 2026-12-23, at half the rate). The forming bar (`confirm`
    /// `"0"`) is never returned (invariant 2). 1s bars go back 3 months
    /// only (docs).
    pub async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let market = self.market(symbol).await?;
        let (inst_id, id) = (market.inst_id.clone(), market.instrument.id.clone());
        let bar = bar(interval);
        let iv = interval.as_millis();
        let now = now_millis();
        let (path, w) = if start.as_millis() >= now - RECENT_BARS * iv {
            ("/api/v5/market/candles", weight::CANDLES)
        } else {
            ("/api/v5/market/history-candles", weight::HISTORY_CANDLES)
        };
        let mut out: Vec<Candle> = Vec::new();
        let mut cursor = end.as_millis().min(now + iv);
        loop {
            let data = self
                .get(
                    path,
                    &[
                        ("instId", inst_id.clone()),
                        ("bar", bar.to_owned()),
                        ("after", cursor.to_string()),
                        ("limit", CANDLE_LIMIT.to_string()),
                    ],
                    w,
                )
                .await?;
            let page = parse_candles(&data, &id, interval)?;
            let Some(oldest) = page.oldest else { break };
            if oldest >= cursor {
                return Err(ExchangeError::Decode(format!(
                    "{path}: a page for bars before {cursor} began at {oldest}"
                )));
            }
            out.extend(page.closed.into_iter().filter(|c| {
                c.open_time >= start && c.open_time < end && c.close_time.as_millis() < now
            }));
            if oldest <= start.as_millis() {
                break;
            }
            cursor = oldest;
        }
        out.sort_by_key(|c| c.open_time);
        out.dedup_by_key(|c| c.open_time);
        Ok(out)
    }
}

/// OKX's `bar` for `interval` (the WebSocket channel is `candle` + it).
/// The day bar is `1Dutc`: OKX's plain `1D` opens at midnight UTC+8, our
/// days (and every other venue's) at midnight UTC. Hours up to 4H have no
/// time zone (4 divides 8: `4H` bars open at 00:00 UTC, checked
/// 2026-12-23).
pub fn bar(interval: Interval) -> &'static str {
    match interval {
        Interval::S1 => "1s",
        Interval::M1 => "1m",
        Interval::M5 => "5m",
        Interval::M15 => "15m",
        Interval::H1 => "1H",
        Interval::H4 => "4H",
        Interval::D1 => "1Dutc",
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

/// Exact decimal from OKX's number text (`"0.00000001"`, `"1e-8"`).
pub(crate) fn dec(text: &str, what: &str) -> Result<Decimal, ExchangeError> {
    let parsed = if text.contains(['e', 'E']) {
        Decimal::from_scientific(text)
    } else {
        Decimal::from_str_exact(text)
    };
    parsed.map_err(|_| decode(format!("{what}: {text:?} is not a decimal")))
}

/// The `data` of an OKX reply as raw JSON text; a `code` other than `"0"`
/// is [`ExchangeError::Venue`] with OKX's code and message.
pub(crate) fn parse_envelope(body: &str) -> Result<String, ExchangeError> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        code: String,
        #[serde(default)]
        msg: String,
        #[serde(borrow, default)]
        data: Option<&'a RawValue>,
    }
    let e: Envelope = serde_json::from_str(body).map_err(|e| decode(format!("reply: {e}")))?;
    if e.code != "0" {
        return Err(ExchangeError::Venue {
            code: e.code.parse().unwrap_or(-1),
            msg: e.msg,
        });
    }
    Ok(e.data
        .map_or_else(|| "[]".to_owned(), |d| d.get().to_owned()))
}

/// OKX's pending-order cap per pair (limit, market, post-only: docs, General
/// Info). OKX keeps algo orders outside it; `Instrument::check_open_count`
/// counts stops in `max_open_orders` too (Binance's rule), so a stop takes
/// one of these 500 locally: stricter than OKX, never looser.
pub const MAX_OPEN_ORDERS: u32 = 500;
/// OKX's cap on pending TP/SL algo orders per pair (docs, General Info:
/// "TP/SL order: 100 per instrument"); stops are placed as those.
pub const MAX_OPEN_STOPS: u32 = 100;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInstrument {
    inst_id: String,
    base_ccy: String,
    quote_ccy: String,
    tick_sz: String,
    lot_sz: String,
    min_sz: String,
    state: String,
}

/// Parses the `data` of `/api/v5/public/instruments?instType=SPOT`. Tick =
/// `tickSz`, lot = `lotSz`, minimum quantity = `minSz`. OKX publishes no
/// minimum notional for spot (only `minSz`, in base), so it is 0 here: an
/// order below what OKX would take passes locally and would be refused by
/// the venue. Its price limits (`maxPxLmtPct`, `floatPxLmtPct`) are
/// undocumented against which reference, so no band is checked. Caps
/// (docs, General Info, read 2026-12-24): [`MAX_OPEN_ORDERS`] pending
/// orders per pair and [`MAX_OPEN_STOPS`] TP/SL algo orders per pair (the
/// kind [`super::broker::OkxBroker`] places stops as), so paper refuses the
/// order OKX would. A pair
/// whose currency names aren't valid ids is skipped (none on 2026-12-23);
/// two pairs spelling one symbol are an error.
pub fn parse_instruments(data: &str, venue: &VenueId) -> Result<Vec<OkxMarket>, ExchangeError> {
    let raw: Vec<RawInstrument> =
        serde_json::from_str(data).map_err(|e| decode(format!("instruments: {e}")))?;
    let mut out: Vec<OkxMarket> = Vec::with_capacity(raw.len());
    for r in raw {
        let inst = |e: &dyn std::fmt::Display| decode(format!("instrument {}: {e}", r.inst_id));
        let (Ok(base), Ok(quote)) = (Asset::new(&r.base_ccy), Asset::new(&r.quote_ccy)) else {
            tracing::debug!(inst_id = %r.inst_id, "OKX pair skipped: currency not a valid id");
            continue;
        };
        let Ok(symbol) = Symbol::new(format!("{}{}", r.base_ccy, r.quote_ccy)) else {
            tracing::debug!(inst_id = %r.inst_id, "OKX pair skipped: symbol not a valid id");
            continue;
        };
        let instrument = Instrument::new(InstrumentSpec {
            id: InstrumentId::new(venue.clone(), symbol),
            class: AssetClass::Spot,
            base,
            quote,
            tick_size: Price::new(dec(&r.tick_sz, "tickSz")?),
            lot_size: Qty::new(dec(&r.lot_sz, "lotSz")?),
            min_qty: Qty::new(dec(&r.min_sz, "minSz")?),
            min_notional: Notional::ZERO,
            price_band: None,
            max_open_orders: Some(MAX_OPEN_ORDERS),
            max_open_stops: Some(MAX_OPEN_STOPS),
        })
        .map_err(|e| inst(&e))?;
        if let Some(twin) = out.iter().find(|m| m.instrument.id == instrument.id) {
            return Err(decode(format!(
                "{} and {} both spell {}",
                twin.inst_id, r.inst_id, instrument.id
            )));
        }
        out.push(OkxMarket {
            instrument,
            inst_id: r.inst_id,
            state: r.state,
        });
    }
    Ok(out)
}

/// One page of candles: the closed ones, and the oldest open time on the
/// page (forming bar included), the cursor for the next page.
pub(crate) struct CandlePage {
    pub closed: Vec<Candle>,
    pub oldest: Option<i64>,
}

/// Parses the `data` of a candle reply: rows of `[ts (open, ms), o, h, l,
/// c, vol (base), volCcy, volCcyQuote (quote), confirm]`, all strings,
/// newest first. `confirm` `"0"` = the forming bar, dropped. Quote volume
/// is `volCcyQuote`, exact. A bar without trades carries the previous
/// close and volume 0 (docs; seen on 1s bars, 2026-12-23).
pub(crate) fn parse_candles(
    data: &str,
    id: &InstrumentId,
    interval: Interval,
) -> Result<CandlePage, ExchangeError> {
    let rows: Vec<Vec<String>> =
        serde_json::from_str(data).map_err(|e| decode(format!("candles: {e}")))?;
    let mut closed = Vec::with_capacity(rows.len());
    let mut oldest: Option<i64> = None;
    for r in &rows {
        let (open_time, candle) = parse_row(r, id, interval)?;
        oldest = Some(oldest.map_or(open_time, |o| o.min(open_time)));
        closed.extend(candle);
    }
    Ok(CandlePage { closed, oldest })
}

/// One candle row (REST and WebSocket share the layout): its open time,
/// and the candle if closed.
pub(crate) fn parse_row(
    r: &[String],
    id: &InstrumentId,
    interval: Interval,
) -> Result<(i64, Option<Candle>), ExchangeError> {
    let [ts, o, h, l, c, vol, _vol_ccy, vol_quote, confirm] = r else {
        return Err(decode(format!(
            "candle row: want 9 fields, got {}",
            r.len()
        )));
    };
    let open_time: i64 = ts
        .parse()
        .map_err(|_| decode(format!("candle time {ts:?}")))?;
    match confirm.as_str() {
        "1" => {}
        "0" => return Ok((open_time, None)),
        other => return Err(decode(format!("candle confirm {other:?}"))),
    }
    let candle = Candle::new(CandleSpec {
        instrument: id.clone(),
        interval,
        open_time: Timestamp::from_millis(open_time),
        close_time: Timestamp::from_millis(open_time + interval.as_millis() - 1),
        open: Price::new(dec(o, "candle open")?),
        high: Price::new(dec(h, "candle high")?),
        low: Price::new(dec(l, "candle low")?),
        close: Price::new(dec(c, "candle close")?),
        volume: Qty::new(dec(vol, "candle volume")?),
        quote_volume: Notional::new(dec(vol_quote, "candle quote volume")?),
    })
    .map_err(|e| decode(e.to_string()))?;
    Ok((open_time, Some(candle)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn okx() -> VenueId {
        VenueId::new("okx").unwrap()
    }

    /// Three pairs of `GET /api/v5/public/instruments?instType=SPOT` on
    /// 2026-12-23, fields cut to the ones read plus a few others.
    const INSTRUMENTS: &str = r#"{"code":"0","data":[
      {"baseCcy":"BTC","instId":"BTC-USDT","instType":"SPOT","lotSz":"0.00000001","maxMktAmt":"1000000","minSz":"0.00001","quoteCcy":"USDT","state":"live","tickSz":"0.1"},
      {"baseCcy":"DOGE","instId":"DOGE-USDT","instType":"SPOT","lotSz":"0.000001","minSz":"10","quoteCcy":"USDT","state":"live","tickSz":"0.00001"},
      {"baseCcy":"PEPE","instId":"PEPE-USDT","instType":"SPOT","lotSz":"1","minSz":"100000","quoteCcy":"USDT","state":"live","tickSz":"0.0000000001"}
    ],"msg":""}"#;

    #[test]
    fn instruments_carry_okx_filters_exactly() {
        let data = parse_envelope(INSTRUMENTS).unwrap();
        let ms = parse_instruments(&data, &okx()).unwrap();
        assert_eq!(ms.len(), 3);
        let btc = &ms[0];
        assert_eq!(btc.inst_id, "BTC-USDT");
        assert_eq!(btc.state, "live");
        let i = &btc.instrument;
        assert_eq!(i.id.to_string(), "okx:BTCUSDT");
        assert_eq!((i.base.as_str(), i.quote.as_str()), ("BTC", "USDT"));
        assert_eq!(i.tick_size, Price::new(dec!(0.1)));
        assert_eq!(i.lot_size, Qty::new(dec!(0.00000001)));
        assert_eq!(i.min_qty, Qty::new(dec!(0.00001)));
        // OKX publishes no spot minimum notional.
        assert_eq!(i.min_notional, Notional::ZERO);
        assert!(i.price_band.is_none());
        // The docs' caps: 500 pending orders, 100 TP/SL algo orders a pair.
        assert_eq!(
            (i.max_open_orders, i.max_open_stops),
            (Some(500), Some(100))
        );
        let pepe = &ms[2].instrument;
        assert_eq!(pepe.tick_size, Price::new(dec!(0.0000000001)));
        assert_eq!(pepe.lot_size, Qty::new(dec!(1)));
        assert_eq!(
            pepe.round_qty(Qty::new(dec!(123456.7))),
            Qty::new(dec!(123456))
        );
    }

    #[test]
    fn a_symbol_two_pairs_spell_is_refused() {
        let twin = INSTRUMENTS.replace(
            "\n    ],",
            r#",{"baseCcy":"BTCU","instId":"BTCU-SDT","lotSz":"1","minSz":"1","quoteCcy":"SDT","state":"live","tickSz":"1"}
    ],"#,
        );
        let e = parse_instruments(&parse_envelope(&twin).unwrap(), &okx())
            .unwrap_err()
            .to_string();
        assert!(e.contains("both spell okx:BTCUSDT"), "{e}");
    }

    #[test]
    fn a_refusal_is_a_venue_error() {
        let body = r#"{"code":"51001","data":[],"msg":"Instrument ID doesn't exist."}"#;
        match parse_envelope(body) {
            Err(ExchangeError::Venue { code, msg }) => {
                assert_eq!(code, 51001);
                assert!(msg.contains("doesn't exist"));
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_envelope("not json").is_err());
    }

    /// `GET /api/v5/market/candles?instId=BTC-USDT&bar=1H&limit=3` on
    /// 2026-12-23: the forming bar first (`confirm` "0"), dropped.
    #[test]
    fn closed_candles_only_quote_volume_exact() {
        let body = r#"{"code":"0","data":[["1798020000000","47167.6","47372.4","47033.8","47280.5","104.8136732","4950559.278210733","4950559.278210733","0"],["1798016400000","47287.7","47432","47141","47166.9","158.27265115","7477766.090295542","7477766.090295542","1"],["1798012800000","47436.7","47475","47210.1","47289.8","197.18116152","9331503.657598811","9331503.657598811","1"]],"msg":""}"#;
        let id: InstrumentId = "okx:BTCUSDT".parse().unwrap();
        let page = parse_candles(&parse_envelope(body).unwrap(), &id, Interval::H1).unwrap();
        assert_eq!(page.oldest, Some(1_798_012_800_000));
        assert_eq!(page.closed.len(), 2);
        let c = &page.closed[0];
        assert_eq!(c.instrument, id);
        assert_eq!(c.open_time, Timestamp::from_millis(1_798_016_400_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_798_019_999_999));
        assert_eq!(
            (c.open, c.high, c.low, c.close),
            (
                Price::new(dec!(47287.7)),
                Price::new(dec!(47432)),
                Price::new(dec!(47141)),
                Price::new(dec!(47166.9))
            )
        );
        assert_eq!(c.volume, Qty::new(dec!(158.27265115)));
        assert_eq!(c.quote_volume, Notional::new(dec!(7477766.090295542)));
        let short = r#"[["1798016400000","1","1","1","1","0","0","0"]]"#;
        assert!(parse_candles(short, &id, Interval::H1).is_err());
        let odd = r#"[["1798016400000","1","1","1","1","0","0","0","2"]]"#;
        assert!(parse_candles(odd, &id, Interval::H1).is_err());
        let empty = parse_candles("[]", &id, Interval::H1).unwrap();
        assert_eq!((empty.closed.len(), empty.oldest), (0, None));
    }

    #[test]
    fn bars_are_okx_codes_days_in_utc() {
        assert_eq!(bar(Interval::S1), "1s");
        assert_eq!(bar(Interval::M15), "15m");
        assert_eq!(bar(Interval::H1), "1H");
        assert_eq!(bar(Interval::H4), "4H");
        assert_eq!(bar(Interval::D1), "1Dutc");
        assert_eq!(super::dec("1e-8", "x").unwrap(), dec!(0.00000001));
        assert!(super::dec("x", "x").is_err());
    }

    /// A local server playing OKX: two history pages of three 1h bars,
    /// newest first, then an empty page. `klines` walks `after` back, keeps
    /// `[start, end)`, and returns oldest first.
    #[tokio::test]
    async fn klines_page_back_with_after() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let h = 3_600_000_i64;
        let t0 = 1_704_067_200_000_i64; // 2024-01-01 00:00 UTC
        let row = move |i: i64| {
            format!(
                r#"["{}","{p}","{p}","{p}","{p}","1","{p}","{p}","1"]"#,
                t0 + i * h,
                p = i + 10
            )
        };
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = req.lines().next().unwrap().to_owned();
                let data = if line.contains("/instruments") {
                    parse_envelope(INSTRUMENTS).unwrap()
                } else {
                    asked.push(line.clone());
                    let after: i64 = line
                        .split("after=")
                        .nth(1)
                        .unwrap()
                        .split(['&', ' '])
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    assert!(line.contains("instId=BTC-USDT") && line.contains("bar=1H"));
                    assert!(line.contains("history-candles"), "{line}");
                    let rows: Vec<String> = (0..6)
                        .rev()
                        .filter(|i| t0 + i * h < after)
                        .take(3)
                        .map(row)
                        .collect();
                    format!("[{}]", rows.join(","))
                };
                let body = format!(r#"{{"code":"0","msg":"","data":{data}}}"#);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
                assert!(asked.len() <= 2, "asked past the start: {asked:?}");
            }
        });
        let c = OkxPublicClient::new(format!("http://{addr}"));
        let sym = Symbol::new("BTCUSDT").unwrap();
        // Bars 1..=4: start at bar 1, end before bar 5.
        let bars = c
            .klines(
                &sym,
                Interval::H1,
                Timestamp::from_millis(t0 + h),
                Timestamp::from_millis(t0 + 5 * h),
            )
            .await
            .unwrap();
        let opens: Vec<i64> = bars
            .iter()
            .map(|b| (b.open_time.as_millis() - t0) / h)
            .collect();
        assert_eq!(opens, vec![1, 2, 3, 4]);
        assert_eq!(bars[0].close, Price::new(dec!(11)));
        // Pages asked back from the end: bars 4, 3, 2, then 1, 0, which
        // reach the start, so no third request (the server asserts it).
        server.abort();
        let unknown = c.instrument(&Symbol::new("NOPEUSDT").unwrap()).await;
        assert!(matches!(unknown, Err(ExchangeError::UnknownInstrument(_))));
    }

    /// Against OKX itself (run with `--ignored`): BTCUSDT's filters, and
    /// 2024's first day of 1h bars, 24 of them, contiguous.
    #[tokio::test]
    #[ignore = "network: live OKX"]
    async fn live_instruments_and_history() {
        let c = OkxPublicClient::new(super::super::REST_URL);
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
        eprintln!("{i:?}\nfirst {:?}", bars[0]);
    }
}
