//! Signed Revolut X REST: currency pairs (instrument filters), candles and
//! the account's fee tier. Money arrives as JSON strings and is parsed
//! exactly into `Decimal` (invariant 1).

use super::sign::{RevxKeys, message};
use crate::ExchangeError;
use crate::rate_limit::RateLimiter;
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, Qty, Symbol, Timestamp, VenueId,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Candles asked per request. The reference caps `(until - since) /
/// interval` at 100 in the endpoint's section and at 50,000 in its
/// appendix; the smaller is taken until a key shows which holds.
pub const CANDLES_PER_REQUEST: i64 = 100;
/// After a 429, hold every request this long.
const BACKOFF: Duration = Duration::from_secs(60);
/// API version prefix of every path.
const API: &str = "/api/1.0";

/// Client for Revolut X's signed endpoints.
pub struct RevxClient {
    http: reqwest::Client,
    base: String,
    venue: VenueId,
    keys: RevxKeys,
    limiter: Arc<RateLimiter>,
}

impl RevxClient {
    /// `base` is the host, normally [`super::REST_URL`]; requests time out
    /// after [`crate::binance::DEFAULT_HTTP_TIMEOUT`].
    pub fn new(base: impl Into<String>, keys: RevxKeys) -> Self {
        let http = reqwest::Client::builder()
            .timeout(crate::binance::DEFAULT_HTTP_TIMEOUT)
            .build()
            // Fails only if TLS can't start; `Client::new` then panics too.
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            base: base.into().trim_end_matches('/').to_owned(),
            venue: VenueId::new(super::VENUE).unwrap_or_else(|_| unreachable!("valid venue id")),
            keys,
            limiter: Arc::new(RateLimiter::new(super::default_limits())),
        }
    }

    /// A signed GET of `API + path`; the body as text. The query string is
    /// built here, once, so the signed text and the sent URL are the same
    /// bytes (values are digits and symbols: nothing to escape).
    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<String, ExchangeError> {
        self.limiter
            .acquire(1, 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let path = format!("{API}{path}");
        let qs = query_string(query);
        let ts = now_millis();
        let sig = self.keys.sign(&message(ts, "GET", &path, &qs, ""));
        let url = if qs.is_empty() {
            format!("{}{path}", self.base)
        } else {
            format!("{}{path}?{qs}", self.base)
        };
        let res = self
            .http
            .get(url)
            .header("X-Revx-API-Key", self.keys.api_key())
            .header("X-Revx-Timestamp", ts.to_string())
            .header("X-Revx-Signature", sig)
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status();
        let body = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        match status.as_u16() {
            200..=299 => Ok(body),
            401 | 403 => Err(ExchangeError::Credentials(format!(
                "Revolut X refused the key on {path} (HTTP {status}: {body}); check the API key, \
                 its private key and the key's IP whitelist"
            ))),
            429 => {
                self.limiter.block_for(BACKOFF);
                metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
                Err(ExchangeError::Http(format!("{path}: HTTP 429: {body}")))
            }
            _ => Err(ExchangeError::Http(format!(
                "{path}: HTTP {status}: {body}"
            ))),
        }
    }

    /// Every pair Revolut X lists, with its filters and status.
    pub async fn pairs(&self) -> Result<Vec<Pair>, ExchangeError> {
        parse_pairs(&self.get("/configuration/pairs", &[]).await?, &self.venue)
    }

    /// `symbol`'s pair (`BTCUSD` = `BTC/USD`); unknown =
    /// [`ExchangeError::UnknownInstrument`].
    pub async fn pair(&self, symbol: &Symbol) -> Result<Pair, ExchangeError> {
        find_pair(self.pairs().await?, symbol, &self.venue)
    }

    /// `symbol`'s filters.
    pub async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        Ok(self.pair(symbol).await?.instrument)
    }

    /// Closed candles of `symbol` with `start <= open_time < end`, oldest
    /// first, asked [`CANDLES_PER_REQUEST`] at a time. A candle still
    /// forming is never returned (invariant 2). Quote volume is estimated
    /// (see [`parse_candles`]).
    pub async fn candles(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let pair = self.pair(symbol).await?;
        let minutes = interval_minutes(interval)?;
        let path = format!("/candles/{}-{}", pair.base, pair.quote);
        let now = now_millis();
        let mut out: Vec<Candle> = Vec::new();
        for (since, until) in windows(start, end.as_millis().min(now), interval) {
            let body = self
                .get(
                    &path,
                    &[
                        ("interval", minutes.to_string()),
                        ("since", since.to_string()),
                        ("until", until.to_string()),
                    ],
                )
                .await?;
            for c in parse_candles(&body, &pair.instrument.id, interval)? {
                let newer = out.last().is_none_or(|l| c.open_time > l.open_time);
                if newer
                    && c.open_time >= start
                    && c.open_time < end
                    && c.close_time.as_millis() < now
                {
                    out.push(c);
                }
            }
        }
        Ok(out)
    }

    /// The account's spot `(maker, taker)` fee and its tier number: the
    /// tier its 30-day volume reaches, or the lowest when Revolut X has no
    /// volume on record (`current_tier` null).
    pub async fn spot_fee(&self) -> Result<(Decimal, Decimal, i64), ExchangeError> {
        parse_fee_tiers(&self.get("/configuration/fees/tiers", &[]).await?)
    }
}

/// One Revolut X pair: its instrument and status (`active` | `inactive`).
#[derive(Clone, Debug)]
pub struct Pair {
    pub instrument: Instrument,
    pub base: String,
    pub quote: String,
    pub status: String,
}

#[derive(Deserialize)]
struct RawPair {
    base: String,
    quote: String,
    base_step: String,
    quote_step: String,
    min_order_size: String,
    min_order_size_quote: String,
    status: String,
}

fn decode(what: impl Into<String>) -> ExchangeError {
    ExchangeError::Decode(what.into())
}

fn dec(text: &str, what: &str) -> Result<Decimal, ExchangeError> {
    Decimal::from_str_exact(text).map_err(|_| decode(format!("{what}: {text:?} is not a decimal")))
}

/// Parses `/configuration/pairs`: a map `"BTC/USD" → pair`. The symbol is
/// base + quote (`BTCUSD`). Filters: lot = `base_step`, min qty =
/// `min_order_size`, min notional = `min_order_size_quote`, tick =
/// `quote_step` (the reference calls it the "amount step in quote
/// currency"; read as the price step, which its order books' 2-dp USD
/// prices agree with: unverified on a real account). No band, no
/// open-order cap published.
pub fn parse_pairs(body: &str, venue: &VenueId) -> Result<Vec<Pair>, ExchangeError> {
    let raw: BTreeMap<String, RawPair> =
        serde_json::from_str(body).map_err(|e| decode(format!("pairs: {e}")))?;
    raw.into_iter()
        .map(|(name, p)| {
            let err = |e: &dyn std::fmt::Display| decode(format!("pair {name}: {e}"));
            let asset = |a: &str| Asset::new(a.to_uppercase()).map_err(|e| err(&e));
            let symbol = Symbol::new(format!("{}{}", p.base, p.quote).to_uppercase())
                .map_err(|e| err(&e))?;
            let instrument = Instrument::new(InstrumentSpec {
                id: InstrumentId::new(venue.clone(), symbol),
                class: AssetClass::Spot,
                base: asset(&p.base)?,
                quote: asset(&p.quote)?,
                tick_size: Price::new(dec(&p.quote_step, "quote_step")?),
                lot_size: Qty::new(dec(&p.base_step, "base_step")?),
                min_qty: Qty::new(dec(&p.min_order_size, "min_order_size")?),
                min_notional: Notional::new(dec(&p.min_order_size_quote, "min_order_size_quote")?),
                price_band: None,
                max_open_orders: None,
                max_open_stops: None,
            })
            .map_err(|e| err(&e))?;
            Ok(Pair {
                instrument,
                base: p.base,
                quote: p.quote,
                status: p.status,
            })
        })
        .collect()
}

/// The pair whose symbol is `symbol`. Two pairs spelling the same
/// concatenation (`AB`+`CUSD`, `ABC`+`USD`) can't be told apart by a bare
/// symbol: refused rather than guessed.
fn find_pair(pairs: Vec<Pair>, symbol: &Symbol, venue: &VenueId) -> Result<Pair, ExchangeError> {
    let mut hits = pairs
        .into_iter()
        .filter(|p| p.instrument.id.symbol() == symbol);
    match (hits.next(), hits.next()) {
        (Some(p), None) => Ok(p),
        (Some(a), Some(b)) => Err(decode(format!(
            "{symbol} names two Revolut X pairs ({}/{}, {}/{})",
            a.base, a.quote, b.base, b.quote
        ))),
        (None, _) => Err(ExchangeError::UnknownInstrument(InstrumentId::new(
            venue.clone(),
            symbol.clone(),
        ))),
    }
}

/// Revolut X's `interval` for ours, in minutes (it serves 1, 5, 15, 30,
/// 60, 240, 1440 and longer; no 1s).
fn interval_minutes(interval: Interval) -> Result<i64, ExchangeError> {
    match interval {
        Interval::S1 => Err(decode("Revolut X serves no 1s candles; use 1m or longer")),
        i => Ok(i.as_millis() / 60_000),
    }
}

/// `(since, until)` request windows covering `[start, end)`, each at most
/// [`CANDLES_PER_REQUEST`] intervals long.
pub fn windows(start: Timestamp, end_ms: i64, interval: Interval) -> Vec<(i64, i64)> {
    let span = CANDLES_PER_REQUEST * interval.as_millis();
    let mut out = Vec::new();
    let mut since = start.as_millis();
    while since < end_ms {
        let until = (since + span).min(end_ms);
        out.push((since, until));
        since = until;
    }
    out
}

/// Parses `/candles/{symbol}`: `{data: [{start (ms), open, high, low,
/// close, volume}]}`, prices and volume as strings, sorted oldest first.
/// Close time = start + interval − 1 ms. No quote volume is sent, so it is
/// estimated as volume × (open + high + low + close) / 4, as on MAX (only
/// strategies reading it, `avwap`, care). A bar with no trades is built
/// from the mid price with volume 0 (reference).
pub fn parse_candles(
    body: &str,
    id: &InstrumentId,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    #[derive(Deserialize)]
    struct Raw {
        start: i64,
        open: String,
        high: String,
        low: String,
        close: String,
        volume: String,
    }
    #[derive(Deserialize)]
    struct Page {
        data: Vec<Raw>,
    }
    let mut page: Page = serde_json::from_str(body).map_err(|e| decode(format!("candles: {e}")))?;
    page.data.sort_by_key(|r| r.start);
    page.data
        .into_iter()
        .map(|r| {
            let (o, h, l, c) = (
                dec(&r.open, "open")?,
                dec(&r.high, "high")?,
                dec(&r.low, "low")?,
                dec(&r.close, "close")?,
            );
            let volume = dec(&r.volume, "volume")?;
            Candle::new(CandleSpec {
                instrument: id.clone(),
                interval,
                open_time: Timestamp::from_millis(r.start),
                close_time: Timestamp::from_millis(r.start + interval.as_millis() - 1),
                open: Price::new(o),
                high: Price::new(h),
                low: Price::new(l),
                close: Price::new(c),
                volume: Qty::new(volume),
                quote_volume: Notional::new(volume * (o + h + l + c) / Decimal::from(4)),
            })
            .map_err(|e| decode(e.to_string()))
        })
        .collect()
}

/// Parses `/configuration/fees/tiers` → the spot group's `(maker, taker,
/// tier)`: `current_tier`, else (null: no volume on record) the tier
/// starting at volume 0. Rates outside [0, 1) are refused.
pub fn parse_fee_tiers(body: &str) -> Result<(Decimal, Decimal, i64), ExchangeError> {
    #[derive(Deserialize)]
    struct Tier {
        tier: i64,
        volume_from: String,
        maker_fee: String,
        taker_fee: String,
    }
    #[derive(Deserialize)]
    struct Group {
        #[serde(rename = "type")]
        kind: String,
        current_tier: Option<i64>,
        tiers: Vec<Tier>,
    }
    #[derive(Deserialize)]
    struct Reply {
        data: Vec<Group>,
    }
    let r: Reply = serde_json::from_str(body).map_err(|e| decode(format!("fee tiers: {e}")))?;
    let g = r
        .data
        .into_iter()
        .find(|g| g.kind == "spot")
        .ok_or_else(|| decode("fee tiers: no spot group"))?;
    let tier = match g.current_tier {
        Some(n) => g.tiers.into_iter().find(|t| t.tier == n),
        None => g
            .tiers
            .into_iter()
            .find(|t| dec(&t.volume_from, "volume_from").is_ok_and(|v| v.is_zero())),
    }
    .ok_or_else(|| decode("fee tiers: the account's tier is not in the ladder"))?;
    let maker = dec(&tier.maker_fee, "maker_fee")?;
    let taker = dec(&tier.taker_fee, "taker_fee")?;
    let ok = |r: Decimal| r >= Decimal::ZERO && r < Decimal::ONE;
    if !(ok(maker) && ok(taker)) {
        return Err(decode(format!(
            "fee tiers: fee {maker} / {taker} out of [0, 1)"
        )));
    }
    Ok((maker, taker, tier.tier))
}

fn query_string(query: &[(&str, String)]) -> String {
    query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn venue() -> VenueId {
        VenueId::new("revolut-x").unwrap()
    }

    /// The reference's example reply.
    const PAIRS: &str = r#"{
      "BTC/USD": {
        "base": "BTC", "quote": "USD", "base_step": "0.0000001", "quote_step": "0.01",
        "min_order_size": "0.0000001", "max_order_size": "1000", "min_order_size_quote": "0.01", "status": "active"
      },
      "ETH/EUR": {
        "base": "ETH", "quote": "EUR", "base_step": "0.0000001", "quote_step": "0.01",
        "min_order_size": "0.00001", "max_order_size": "9000", "min_order_size_quote": "0.01", "status": "active"
      }
    }"#;

    #[test]
    fn pairs_become_instruments() {
        let ps = parse_pairs(PAIRS, &venue()).unwrap();
        let btc = find_pair(ps.clone(), &Symbol::new("BTCUSD").unwrap(), &venue()).unwrap();
        let i = &btc.instrument;
        assert_eq!(i.id.to_string(), "revolut-x:BTCUSD");
        assert_eq!((i.base.as_str(), i.quote.as_str()), ("BTC", "USD"));
        assert_eq!(i.lot_size, Qty::new(dec!(0.0000001)));
        assert_eq!(i.tick_size, Price::new(dec!(0.01)));
        assert_eq!(i.min_qty, Qty::new(dec!(0.0000001)));
        assert_eq!(i.min_notional, Notional::new(dec!(0.01)));
        assert_eq!((btc.base.as_str(), btc.quote.as_str()), ("BTC", "USD"));
        let eth = find_pair(ps.clone(), &Symbol::new("ETHEUR").unwrap(), &venue()).unwrap();
        assert_eq!(eth.instrument.min_qty, Qty::new(dec!(0.00001)));
        assert!(matches!(
            find_pair(ps, &Symbol::new("SOLUSD").unwrap(), &venue()),
            Err(ExchangeError::UnknownInstrument(_))
        ));
        assert!(
            parse_pairs(
                &PAIRS.replace(r#""0.01", "status""#, r#"0.01, "status""#),
                &venue()
            )
            .is_err()
        );
    }

    /// `AB/CUSD` and `ABC/USD` both spell `ABCUSD`: refused, not guessed.
    #[test]
    fn an_ambiguous_symbol_is_refused() {
        let pair = |b: &str, q: &str| {
            format!(
                r#""{b}/{q}": {{"base": "{b}", "quote": "{q}", "base_step": "1", "quote_step": "0.01",
                "min_order_size": "1", "max_order_size": "10", "min_order_size_quote": "1", "status": "active"}}"#
            )
        };
        let body = format!("{{{}, {}}}", pair("AB", "CUSD"), pair("ABC", "USD"));
        let ps = parse_pairs(&body, &venue()).unwrap();
        let err = find_pair(ps, &Symbol::new("ABCUSD").unwrap(), &venue()).unwrap_err();
        assert!(err.to_string().contains("two Revolut X pairs"), "{err}");
    }

    /// The reference's example rows, sent newest first here: sorted, close
    /// = start + 1 h − 1 ms, quote volume estimated.
    #[test]
    fn candles_parse_exactly() {
        let body = r#"{"data": [
          {"start": 3600000, "open": "90390.46", "high": "90395", "low": "90358.84", "close": "90395", "volume": "0.00230816"},
          {"start": 0, "open": "92087.81", "high": "92133.89", "low": "92052.39", "close": "92067.31", "volume": "0.00067964"}
        ]}"#;
        let id: InstrumentId = "revolut-x:BTCUSD".parse().unwrap();
        let cs = parse_candles(body, &id, Interval::H1).unwrap();
        assert_eq!(cs.len(), 2);
        let c = &cs[0];
        assert_eq!(c.open_time, Timestamp::from_millis(0));
        assert_eq!(c.close_time, Timestamp::from_millis(3_599_999));
        assert_eq!(c.open, Price::new(dec!(92087.81)));
        assert_eq!(c.high, Price::new(dec!(92133.89)));
        assert_eq!(c.low, Price::new(dec!(92052.39)));
        assert_eq!(c.close, Price::new(dec!(92067.31)));
        assert_eq!(c.volume, Qty::new(dec!(0.00067964)));
        // (92087.81 + 92133.89 + 92052.39 + 92067.31) / 4 = 92085.35;
        // × 0.00067964 = 62.618038 − 0.033150726 = 62.584887274.
        assert_eq!(c.quote_volume, Notional::new(dec!(62.584887274)));
        assert_eq!(cs[1].open_time, Timestamp::from_millis(3_600_000));
        assert!(parse_candles(r#"{"data":[{"start":0,"open":"x","high":"1","low":"1","close":"1","volume":"0"}]}"#, &id, Interval::H1).is_err());
        assert!(interval_minutes(Interval::S1).is_err());
        assert_eq!(interval_minutes(Interval::D1).unwrap(), 1440);
        assert_eq!(interval_minutes(Interval::H4).unwrap(), 240);
    }

    /// 250 hours ask in windows of 100, the last one short; nothing past
    /// the end.
    #[test]
    fn candle_requests_stay_within_a_hundred() {
        let h = 3_600_000;
        let w = windows(Timestamp::from_millis(0), 250 * h, Interval::H1);
        assert_eq!(
            w,
            vec![(0, 100 * h), (100 * h, 200 * h), (200 * h, 250 * h)]
        );
        assert!(windows(Timestamp::from_millis(5), 5, Interval::H1).is_empty());
    }

    /// The reference's example: tier 1 current; null → the tier from 0.
    #[test]
    fn fee_is_the_accounts_spot_tier() {
        let body = r#"{"data": [
          {"type": "spot", "current_tier": 1, "currency": "USD", "tiers": [
            {"tier": 0, "volume_from": "0", "volume_to": "10000000", "maker_fee": "0", "taker_fee": "0.0009"},
            {"tier": 1, "volume_from": "10000000", "volume_to": "50000000", "maker_fee": "0", "taker_fee": "0.0004"},
            {"tier": 2, "volume_from": "50000000", "maker_fee": "0", "taker_fee": "0.0002"}]},
          {"type": "futures", "current_tier": null, "currency": "USD", "tiers": [
            {"tier": 0, "volume_from": "0", "volume_to": "10000000", "maker_fee": "0", "taker_fee": "0.0009"}]}
        ], "metadata": {"timestamp": 3318215482991}}"#;
        assert_eq!(parse_fee_tiers(body).unwrap(), (dec!(0), dec!(0.0004), 1));
        let fresh = body.replacen(r#""current_tier": 1"#, r#""current_tier": null"#, 1);
        assert_eq!(parse_fee_tiers(&fresh).unwrap(), (dec!(0), dec!(0.0009), 0));
        assert!(parse_fee_tiers(r#"{"data": [], "metadata": {"timestamp": 1}}"#).is_err());
        let rebate = body.replacen(
            r#""maker_fee": "0", "taker_fee": "0.0004""#,
            r#""maker_fee": "-0.0001", "taker_fee": "0.0004""#,
            1,
        );
        assert!(parse_fee_tiers(&rebate).is_err());
    }

    #[test]
    fn query_is_signed_as_sent() {
        let q = [("interval", "60".to_owned()), ("since", "1".to_owned())];
        assert_eq!(query_string(&q), "interval=60&since=1");
        assert_eq!(query_string(&[]), "");
    }

    /// Against the real host with a real key (env `REVOLUT_X_API_KEY` +
    /// `REVOLUT_X_PRIVATE_KEY`): `cargo test -p exchange live_revolut_x --
    /// --ignored --nocapture`. Prints what the reference leaves open: the
    /// fee tier, BTC/USD filters, whether candle starts sit on the
    /// interval, and how many candles one 100-hour window returns.
    #[tokio::test]
    #[ignore = "needs a Revolut X key and the network"]
    async fn live_revolut_x() {
        let c = RevxClient::new(super::super::REST_URL, RevxKeys::from_env().unwrap());
        println!("fee {:?}", c.spot_fee().await.unwrap());
        let sym = Symbol::new("BTCUSD").unwrap();
        let pair = c.pair(&sym).await.unwrap();
        println!("pair {pair:?}");
        let end = now_millis();
        let start = Timestamp::from_millis(end - 100 * 3_600_000);
        let cs = c
            .candles(&sym, Interval::H1, start, Timestamp::from_millis(end))
            .await
            .unwrap();
        let aligned = cs.iter().all(|c| c.open_time.as_millis() % 3_600_000 == 0);
        println!(
            "{} candles, aligned {aligned}, last {:?}",
            cs.len(),
            cs.last()
        );
        assert!(!cs.is_empty());
    }
}
