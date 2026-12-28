//! Tiingo end-of-day US stock and ETF prices (`tiingo:SPY` = Tiingo's
//! `SPY`): a bar source for backtests, never a venue (nothing trades
//! here). Reference: tiingo.com/documentation/end-of-day, /general/connecting,
//! /appendix/developers and /about/pricing, read 2026-12-28.
//!
//! - One request per symbol and range: `GET /tiingo/daily/<ticker>/prices
//!   ?startDate=YYYY-MM-DD&endDate=YYYY-MM-DD&resampleFreq=daily`, a JSON
//!   array of days (`date`, raw `open high low close volume`, CRSP-adjusted
//!   `adj*`, `divCash`, `splitFactor`). No paging on the daily endpoint.
//! - Only the raw fields are read: what traded, on that day's scale. The
//!   `adj*` fields are rewritten with every later split and dividend (a
//!   lookahead in scale), and the backtest replays splits and dividends
//!   itself (`config/splits/`, `config/dividends/`): adjusted bars would
//!   count each dividend twice (once in the price, once paid) and rescale
//!   a holding the split event rescales again.
//! - Numbers are bare JSON numbers (`"close":1037.29`): read from their
//!   text into `Decimal`, never through `f64` (invariant 1).
//! - A key is needed even for the free plan: env [`KEY_VAR`]
//!   (`TIINGO_API_KEY`), sent as `Authorization: Token <key>` (never in a
//!   URL, so it can't reach a log or an error). Without a key Tiingo
//!   answers 403 `{"detail":"Please supply a token"}`; a wrong one 403
//!   `{"detail":"Invalid token."}` (checked keyless 2026-12-28). Both are
//!   [`ExchangeError::Credentials`].
//! - Licence: the free (Starter) plan is "Internal Use Only ... for your own
//!   personal use" (pricing page); software may use each user's own token
//!   ("Each user must have their own API token", developers appendix).
//!   The bot reads the user's own key and caches for that user only;
//!   publishing the cached bars would need Tiingo's redistribution licence.
//! - Free plan limits: 50 requests an hour, 1,000 a day, 500 unique symbols
//!   a month (pricing page). Paced at the hourly limit, with the process's
//!   share ([`crate::rate_limit::headroom`]).
//! - Days are stamped `YYYY-MM-DDT00:00:00(.000Z|+00:00)`: the trading
//!   date, not a time. A day bar here opens at that date's 00:00 UTC and
//!   closes 24 h later; the backtest re-cuts it to the venue's day
//!   (`backtest::source`). Tiingo publishes most US closes around 17:30
//!   New York and corrects until 20:00 (docs): a day is kept only once
//!   [`FINAL_AFTER`] has passed since its stamped close.
//!
//! Never run with a real key here (none at hand): tests play Tiingo from
//! canned replies shaped as the docs' field list and the tiingo-python
//! fixture (`tests/fixtures/ticker_price.yaml`, read 2026-12-28).

use crate::ExchangeError;
use crate::etoro::market::{iso, parse_iso};
use crate::max::public::raw_decimal;
use crate::rate_limit::{Kind, Limit, RateLimiter};
use bot_core::{
    Candle, CandleSpec, Decimal, InstrumentId, Interval, Notional, Price, Qty, Symbol, Timestamp,
    VenueId,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Tiingo's REST host.
pub const REST_URL: &str = "https://api.tiingo.com";
/// Source id of Tiingo series (`tiingo:SPY`, cache `data/klines/tiingo/`).
pub const SOURCE: &str = "tiingo";
/// Environment variable holding the API token.
pub const KEY_VAR: &str = "TIINGO_API_KEY";
/// A day bar counts as final this long after its stamped close (next
/// 00:00 UTC): Tiingo corrects closes until 20:00 New York, 01:00 UTC in
/// winter.
pub const FINAL_AFTER: Duration = Duration::from_secs(2 * 3600);
/// Hold every request this long after a 429 (the tightest window is an hour).
const BACKOFF: Duration = Duration::from_secs(3600);

/// A Tiingo API token from the environment only (invariant 6). `Debug`
/// hides it; errors name the variable, never the value.
#[derive(Clone)]
pub struct TiingoKey(String);

impl std::fmt::Debug for TiingoKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TiingoKey(..)")
    }
}

impl TiingoKey {
    /// Goes into a header: visible ASCII without spaces.
    pub fn new(token: &str) -> Result<Self, ExchangeError> {
        let t = token.trim();
        if t.is_empty() || !t.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ExchangeError::Credentials(
                "a Tiingo token is visible ASCII without spaces".into(),
            ));
        }
        Ok(Self(t.to_owned()))
    }

    /// The token in variable `var` (default [`KEY_VAR`]); missing = named.
    pub fn from_env_named(var: &str) -> Result<Self, ExchangeError> {
        let v = std::env::var(var)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                ExchangeError::Credentials(format!(
                    "{var} is not set (Tiingo serves prices only to a token; a free account's \
                     will do: tiingo.com, Account → API → Token)"
                ))
            })?;
        Self::new(&v).map_err(|e| ExchangeError::Credentials(format!("{var}: {e}")))
    }

    /// [`from_env_named`](Self::from_env_named) with [`KEY_VAR`].
    pub fn from_env() -> Result<Self, ExchangeError> {
        Self::from_env_named(KEY_VAR)
    }
}

/// The free plan's hourly request limit (pricing page, 2026-12-28).
pub fn default_limits() -> Vec<Limit> {
    vec![Limit::with_headroom(
        Kind::Weight,
        Duration::from_secs(3600),
        50,
        crate::rate_limit::headroom(),
    )]
}

/// Client for Tiingo's end-of-day prices.
pub struct TiingoClient {
    http: reqwest::Client,
    base: String,
    key: TiingoKey,
    source: VenueId,
    limiter: Arc<RateLimiter>,
}

impl TiingoClient {
    /// `base` is the REST host ([`REST_URL`]). Requests time out after
    /// [`crate::binance::DEFAULT_HTTP_TIMEOUT`].
    pub fn new(base: impl Into<String>, key: TiingoKey) -> Self {
        let http = reqwest::Client::builder()
            .timeout(crate::binance::DEFAULT_HTTP_TIMEOUT)
            .build()
            // Fails only if TLS can't start; `Client::new` then panics too.
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            base: base.into().trim_end_matches('/').to_owned(),
            key,
            source: VenueId::new(SOURCE).unwrap_or_else(|_| unreachable!("valid source id")),
            limiter: Arc::new(RateLimiter::new(default_limits())),
        }
    }

    /// Closed day bars of `symbol` (Tiingo's ticker) with `start <=
    /// open_time < end`, oldest first, as `tiingo:<symbol>`: raw prices,
    /// open at the date's 00:00 UTC. Only [`Interval::D1`]: Tiingo's
    /// intraday prices are IEX-only and short. Unknown ticker (404) =
    /// [`ExchangeError::UnknownInstrument`].
    pub async fn day_bars(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        if interval != Interval::D1 {
            return Err(ExchangeError::Decode(format!(
                "Tiingo serves day bars only (asked {})",
                interval.code()
            )));
        }
        if start >= end {
            return Ok(Vec::new());
        }
        let id = InstrumentId::new(self.source.clone(), symbol.clone());
        self.limiter
            .acquire(1, 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let path = format!("/tiingo/daily/{}/prices", symbol.as_str());
        let res = self
            .http
            .get(format!("{}{path}", self.base))
            .query(&[
                ("startDate", iso(start.as_millis())[..10].to_owned()),
                ("endDate", iso(end.as_millis() - 1)[..10].to_owned()),
                ("resampleFreq", "daily".to_owned()),
                ("format", "json".to_owned()),
            ])
            .header("Authorization", format!("Token {}", self.key.0))
            .header("Content-Type", "application/json")
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status().as_u16();
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        match status {
            200..=299 => {}
            404 => return Err(ExchangeError::UnknownInstrument(id)),
            401 | 403 => {
                return Err(ExchangeError::Credentials(format!(
                    "{path}: Tiingo refused the token ({KEY_VAR}, HTTP {status}): {}",
                    detail(&body)
                )));
            }
            429 => {
                self.limiter.block_for(BACKOFF);
                metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
                return Err(ExchangeError::Http(format!(
                    "{path}: HTTP 429 (rate limited; free plan: 50 an hour): {}",
                    detail(&body)
                )));
            }
            _ => {
                return Err(ExchangeError::Http(format!(
                    "{path}: HTTP {status}: {}",
                    detail(&body)
                )));
            }
        }
        let final_before = now_millis() - FINAL_AFTER.as_millis() as i64;
        let mut out: Vec<Candle> = parse_prices(&body, &id)?
            .into_iter()
            .filter(|c| {
                c.open_time >= start && c.open_time < end && c.close_time.as_millis() < final_before
            })
            .collect();
        out.sort_by_key(|c| c.open_time);
        out.dedup_by_key(|c| c.open_time);
        Ok(out)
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

/// Tiingo's error body `{"detail": "..."}`, else the body (cut short).
fn detail(body: &str) -> String {
    #[derive(Deserialize)]
    struct E {
        detail: String,
    }
    serde_json::from_str::<E>(body)
        .map(|e| e.detail)
        .unwrap_or_else(|_| body.chars().take(200).collect())
}

#[derive(Deserialize)]
struct RawDay<'a> {
    date: String,
    #[serde(borrow)]
    open: &'a RawValue,
    #[serde(borrow)]
    high: &'a RawValue,
    #[serde(borrow)]
    low: &'a RawValue,
    #[serde(borrow)]
    close: &'a RawValue,
    #[serde(borrow)]
    volume: &'a RawValue,
}

/// Parses a `/tiingo/daily/<ticker>/prices` reply into day bars of `id`:
/// open = the date's 00:00 UTC, close 24 h later − 1 ms; raw prices and
/// volume from their text; quote volume estimated as volume × mean of
/// open, high, low, close (Tiingo publishes no traded value). A date with
/// a time other than midnight is refused (not a day stamp).
pub fn parse_prices(body: &str, id: &InstrumentId) -> Result<Vec<Candle>, ExchangeError> {
    let days: Vec<RawDay> =
        serde_json::from_str(body).map_err(|e| decode(format!("Tiingo prices: {e}")))?;
    days.iter()
        .map(|d| {
            let bad = || {
                decode(format!(
                    "Tiingo date {:?}: want YYYY-MM-DDT00:00:00",
                    d.date
                ))
            };
            let (day, time) = d.date.split_at_checked(10).ok_or_else(bad)?;
            if !time.starts_with("T00:00:00") {
                return Err(bad());
            }
            let open_time = parse_iso(&format!("{day}T00:00:00Z")).map_err(|_| bad())?;
            let (o, h, l, c) = (
                raw_decimal(d.open, "Tiingo open")?,
                raw_decimal(d.high, "Tiingo high")?,
                raw_decimal(d.low, "Tiingo low")?,
                raw_decimal(d.close, "Tiingo close")?,
            );
            let v = raw_decimal(d.volume, "Tiingo volume")?;
            Candle::new(CandleSpec {
                instrument: id.clone(),
                interval: Interval::D1,
                open_time: Timestamp::from_millis(open_time),
                close_time: Timestamp::from_millis(open_time + Interval::D1.as_millis() - 1),
                open: Price::new(o),
                high: Price::new(h),
                low: Price::new(l),
                close: Price::new(c),
                volume: Qty::new(v),
                quote_volume: Notional::new(v * (o + h + l + c) / Decimal::from(4)),
            })
            .map_err(|e| decode(format!("Tiingo bar {id} {}: {e}", d.date)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn spy() -> InstrumentId {
        "tiingo:SPY".parse().unwrap()
    }

    /// The tiingo-python fixture's GOOGL day (2018-04-12), and a second
    /// day in the newer `.000Z` form.
    const PRICES: &str = r#"[{"adjClose":1037.29,"adjHigh":1044.65,"adjLow":1026.05,"adjOpen":1031.47,"adjVolume":1644794,"close":1037.29,"date":"2018-04-12T00:00:00+00:00","divCash":0.0,"high":1044.65,"low":1026.05,"open":1031.47,"splitFactor":1.0,"volume":1644794},
      {"adjClose":500.1,"adjHigh":510.0,"adjLow":490.0,"adjOpen":495.0,"adjVolume":2000,"close":1000.2,"date":"2018-04-13T00:00:00.000Z","divCash":1.25,"high":1020.0,"low":980.0,"open":990.0,"splitFactor":2.0,"volume":1000}]"#;

    #[test]
    fn days_open_at_utc_midnight_raw_prices_exact() {
        let bars = parse_prices(PRICES, &spy()).unwrap();
        assert_eq!(bars.len(), 2);
        let b = &bars[0];
        // 2018-04-12 = day 17,633 since 1970-01-01 (48 years: 17,532 days
        // with 12 leap days, + 101 days of 2018 before April 12):
        // 17,633 × 86,400,000 = 1,523,491,200,000.
        assert_eq!(b.open_time, Timestamp::from_millis(1_523_491_200_000));
        assert_eq!(b.close_time, Timestamp::from_millis(1_523_577_599_999));
        assert_eq!(
            (b.open, b.high, b.low, b.close),
            (
                Price::new(dec!(1031.47)),
                Price::new(dec!(1044.65)),
                Price::new(dec!(1026.05)),
                Price::new(dec!(1037.29))
            )
        );
        assert_eq!(b.volume, Qty::new(dec!(1644794)));
        // (1031.47 + 1044.65 + 1026.05 + 1037.29) / 4 = 4139.46 / 4 =
        // 1034.865; × 1,644,794 = 1,644,794,000 + 34.865 × 1,644,794
        // (55,922,996 + 1,422,746.81) = 1,702,139,742.81.
        assert_eq!(b.quote_volume, Notional::new(dec!(1702139742.81)));
        // The raw fields, not the adjusted ones (adjClose 500.1 here).
        assert_eq!(bars[1].close, Price::new(dec!(1000.2)));
        assert_eq!(bars[1].open_time, Timestamp::from_millis(1_523_577_600_000));
        assert_eq!(bars[1].instrument, spy());
    }

    #[test]
    fn a_time_of_day_or_a_bad_bar_is_refused() {
        let timed = PRICES.replace("2018-04-12T00:00:00", "2018-04-12T16:00:00");
        assert!(parse_prices(&timed, &spy()).is_err());
        let inverted = PRICES.replace("\"low\":1026.05", "\"low\":1040");
        assert!(parse_prices(&inverted, &spy()).is_err());
        let string = PRICES.replace("\"close\":1037.29", "\"close\":\"x\"");
        assert!(parse_prices(&string, &spy()).is_err());
        assert!(parse_prices("[]", &spy()).unwrap().is_empty());
    }

    #[test]
    fn the_key_hides_itself_and_a_missing_one_is_named() {
        assert_eq!(
            format!("{:?}", TiingoKey::new("abc123").unwrap()),
            "TiingoKey(..)"
        );
        assert!(TiingoKey::new("a b").is_err());
        assert!(TiingoKey::new("").is_err());
        let e = TiingoKey::from_env_named("TB_TEST_UNSET_TIINGO")
            .unwrap_err()
            .to_string();
        assert!(e.contains("TB_TEST_UNSET_TIINGO is not set"), "{e}");
    }

    /// A local server answering one request with `status` and `body`,
    /// handing the request head back.
    async fn serve(
        status: u16,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0; 2048];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = tcp.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&req).into_owned());
            let res = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            tcp.write_all(res.as_bytes()).await.unwrap();
        });
        (format!("http://{addr}"), rx)
    }

    #[tokio::test]
    async fn the_request_carries_the_range_and_the_token_in_a_header() {
        let (url, req) = serve(200, PRICES).await;
        let c = TiingoClient::new(url, TiingoKey::new("tok123").unwrap());
        let sym = Symbol::new("SPY").unwrap();
        // [2018-04-13, 2018-04-14): only the second day.
        let bars = c
            .day_bars(
                &sym,
                Interval::D1,
                Timestamp::from_millis(1_523_577_600_000),
                Timestamp::from_millis(1_523_664_000_000),
            )
            .await
            .unwrap();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, Price::new(dec!(1000.2)));
        let head = req.await.unwrap();
        let line = head.lines().next().unwrap();
        assert!(
            line.starts_with(
                "GET /tiingo/daily/SPY/prices?startDate=2018-04-13&endDate=2018-04-13&resampleFreq=daily"
            ),
            "{line}"
        );
        assert!(!line.contains("tok123"), "token never in the URL");
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: token tok123"),
            "{head}"
        );
    }

    #[tokio::test]
    async fn refusals_map_to_credentials_unknown_and_interval() {
        let sym = Symbol::new("SPY").unwrap();
        let (t0, t1) = (
            Timestamp::from_millis(1_523_491_200_000),
            Timestamp::from_millis(1_523_664_000_000),
        );
        let (url, _) = serve(403, r#"{"detail":"Invalid token."}"#).await;
        let c = TiingoClient::new(url, TiingoKey::new("bad").unwrap());
        let e = c.day_bars(&sym, Interval::D1, t0, t1).await.unwrap_err();
        assert!(
            matches!(&e, ExchangeError::Credentials(m) if m.contains("Invalid token")),
            "{e}"
        );
        assert!(!e.to_string().contains("bad"), "{e}");
        let (url, _) = serve(404, r#"{"detail":"Error: Ticker 'NOPE' not found"}"#).await;
        let c = TiingoClient::new(url, TiingoKey::new("k").unwrap());
        assert!(matches!(
            c.day_bars(&sym, Interval::D1, t0, t1).await,
            Err(ExchangeError::UnknownInstrument(_))
        ));
        assert!(c.day_bars(&sym, Interval::H1, t0, t1).await.is_err());
    }
}
