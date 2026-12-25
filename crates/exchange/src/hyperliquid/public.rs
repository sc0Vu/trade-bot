//! Keyless Hyperliquid info endpoint: perpetuals, margin tables, candles,
//! funding history.
//!
//! Every request is `POST /info` with a JSON body naming its `type`; the
//! reply is the bare JSON (no envelope). An unknown coin is answered HTTP
//! 500 with body `null`, a malformed request 422 (both checked
//! 2026-12-25): this client resolves coins against `metaAndAssetCtxs`
//! first, so neither is sent.

use crate::ExchangeError;
use crate::binance::usdm::FundingRate;
use crate::rate_limit::RateLimiter;
use bot_core::margin::{Bracket, Brackets};
use bot_core::{
    Asset, AssetClass, Candle, CandleSpec, Decimal, Instrument, InstrumentId, InstrumentSpec,
    Interval, Notional, Price, Qty, Symbol, Timestamp, VenueId,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Most candles one `candleSnapshot` returns, and all Hyperliquid keeps
/// per coin and interval ("Only the most recent 5000 candles are
/// available"; a request from time 0 for 1h bars answered 5,000 on
/// 2026-12-25): 1m ≈ 3.5 days, 1h ≈ 208 days, 1d whole history.
pub const CANDLE_LIMIT: usize = 5000;
/// Most settlements one `fundingHistory` returns (500 on 2026-12-25; the
/// docs give no number).
pub const FUNDING_LIMIT: usize = 500;
/// How far the local clock may be off: a bar counts as closed only once
/// its close time is this far in the past (Hyperliquid sends no server
/// time; REST includes the forming bar, checked 2026-12-25).
pub const CLOCK_SKEW_MS: i64 = 2_000;
/// After an HTTP 429, hold every request this long (the docs name no
/// wait; the limit is per minute).
const BACKOFF: Duration = Duration::from_secs(10);

/// Client for Hyperliquid's keyless info endpoint. The perpetuals list is
/// read once per client and kept ([`coins`](Self::coins)).
pub struct HyperliquidClient {
    http: reqwest::Client,
    base: String,
    venue: VenueId,
    limiter: Arc<RateLimiter>,
    coins: tokio::sync::OnceCell<Vec<PerpCoin>>,
}

/// One first-dex perpetual with what only Hyperliquid publishes.
#[derive(Clone, Debug)]
pub struct PerpCoin {
    /// Our instrument (`hyperliquid:BTC`): tick from today's mark price
    /// ([`super::tick_for`]), lot `10^−szDecimals`, min notional 10 USDC.
    pub instrument: Instrument,
    /// Hyperliquid's coin name, case as sent (`kPEPE`).
    pub coin: String,
    /// `szDecimals`.
    pub sz_decimals: u32,
    /// The coin's maximum leverage (`maxLeverage`; = its table's first tier).
    pub max_leverage: u32,
    /// Margin tiers as brackets (maintenance = half the initial margin at
    /// the tier's max leverage; deduction = Binance's cum).
    pub brackets: Brackets,
    /// `onlyIsolated`: cross margin refused.
    pub only_isolated: bool,
    /// `isDelisted`: no longer trading.
    pub delisted: bool,
    /// Oracle price now (`oraclePx`), what funding is paid on; `None` when
    /// absent.
    pub oracle: Option<Price>,
}

impl HyperliquidClient {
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
            coins: tokio::sync::OnceCell::new(),
        }
    }

    /// Paces requests through `limiter` instead of a private one (share it
    /// with every client of the same host: Hyperliquid limits per IP).
    pub fn with_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// One info request of `weight`; the reply's text.
    async fn info(&self, body: serde_json::Value, weight: u64) -> Result<String, ExchangeError> {
        self.limiter
            .acquire(weight, 0)
            .await
            .map_err(|e| ExchangeError::RateLimited(e.to_string()))?;
        let what = body["type"].as_str().unwrap_or("info").to_owned();
        let res = self
            .http
            .post(format!("{}/info", self.base))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        let status = res.status();
        let text = res
            .text()
            .await
            .map_err(|e| ExchangeError::Http(e.without_url().to_string()))?;
        if status.as_u16() == 429 {
            self.limiter.block_for(BACKOFF);
            metrics::counter!(crate::metrics::RATE_LIMITED).increment(1);
        }
        if !status.is_success() {
            let text: String = text.chars().take(300).collect();
            return Err(ExchangeError::Http(format!(
                "info {what}: HTTP {status}: {text}"
            )));
        }
        Ok(text)
    }

    /// Every first-dex perpetual as Hyperliquid lists it now (one
    /// `metaAndAssetCtxs`, weight 20), uncached: delisting and the oracle
    /// price as of this call.
    pub async fn read_coins(&self) -> Result<Vec<PerpCoin>, ExchangeError> {
        let text = self
            .info(json!({ "type": "metaAndAssetCtxs" }), super::INFO_WEIGHT)
            .await?;
        parse_meta(&text, &self.venue)
    }

    /// The perpetuals list, read once per client
    /// ([`read_coins`](Self::read_coins)): filters and margin tiers as of
    /// the start.
    pub async fn coins(&self) -> Result<&[PerpCoin], ExchangeError> {
        self.coins
            .get_or_try_init(|| self.read_coins())
            .await
            .map(Vec::as_slice)
    }

    /// `symbol`'s perpetual (matched to the coin name without case). An
    /// unknown symbol is [`ExchangeError::UnknownInstrument`].
    pub async fn coin(&self, symbol: &Symbol) -> Result<&PerpCoin, ExchangeError> {
        find(self.coins().await?, symbol, &self.venue)
    }

    /// `symbol`'s filters (today's).
    pub async fn instrument(&self, symbol: &Symbol) -> Result<Instrument, ExchangeError> {
        Ok(self.coin(symbol).await?.instrument.clone())
    }

    /// Closed candles of `symbol` with `start <= open_time < end`, oldest
    /// first. Hyperliquid answers bars from `startTime` on, at most
    /// [`CANDLE_LIMIT`] (all it keeps), `startTime` and `endTime` both
    /// inclusive on the open time; a full page is followed from just after
    /// its newest bar. The newest row may be forming: a bar is kept only
    /// once it closed [`CLOCK_SKEW_MS`] before the local clock. Bars with
    /// no trade between two traded ones come filled (open = high = low =
    /// close = previous close, volume 0); those after the coin's last trade
    /// are missing until it trades again (checked 2026-12-25). No 1s bars.
    pub async fn klines(
        &self,
        symbol: &Symbol,
        interval: Interval,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let code = interval_code(interval)?;
        let (coin, id) = {
            let c = self.coin(symbol).await?;
            (c.coin.clone(), c.instrument.id.clone())
        };
        let bar = interval.as_millis();
        let now = now_ms();
        let mut out: Vec<Candle> = Vec::new();
        let mut cursor = start.as_millis();
        while cursor < end.as_millis() {
            let expected =
                ((end.as_millis() - cursor + bar - 1) / bar).clamp(1, CANDLE_LIMIT as i64);
            let weight = super::INFO_WEIGHT + (expected as u64).div_ceil(60);
            let text = self
                .info(
                    json!({ "type": "candleSnapshot", "req": {
                        "coin": coin, "interval": code,
                        "startTime": cursor, "endTime": end.as_millis() - 1 } }),
                    weight,
                )
                .await?;
            let page = parse_candles(&text, &coin, &id, interval)?;
            let Some(newest) = page.iter().map(|c| c.open_time.as_millis()).max() else {
                break;
            };
            let full = page.len() >= CANDLE_LIMIT;
            out.extend(page.into_iter().filter(|c| {
                c.open_time >= start
                    && c.open_time < end
                    && c.close_time.as_millis() + 1 + CLOCK_SKEW_MS <= now
            }));
            if !full || newest + bar <= cursor {
                break;
            }
            cursor = newest + bar;
        }
        out.sort_by_key(|c| c.open_time);
        out.dedup_by_key(|c| c.open_time);
        Ok(out)
    }

    /// Funding settlements of `symbol` with `start <= ts < end`, oldest
    /// first, [`FUNDING_LIMIT`] per request, followed from just after each
    /// page's newest. Hyperliquid's records carry no price: `mark` is
    /// `None` (a backtest values each at the bar around it; see the
    /// module docs).
    pub async fn funding_rates(
        &self,
        symbol: &Symbol,
        start: Timestamp,
        end: Timestamp,
    ) -> Result<Vec<FundingRate>, ExchangeError> {
        let coin = self.coin(symbol).await?.coin.clone();
        let mut out = Vec::new();
        let mut cursor = start.as_millis();
        while cursor < end.as_millis() {
            let weight = super::INFO_WEIGHT + (FUNDING_LIMIT as u64).div_ceil(20);
            let text = self
                .info(
                    json!({ "type": "fundingHistory", "coin": coin,
                        "startTime": cursor, "endTime": end.as_millis() - 1 }),
                    weight,
                )
                .await?;
            let page = parse_funding(&text, &coin)?;
            let n = page.len();
            for r in page {
                if r.ts.as_millis() < cursor {
                    return Err(decode("fundingHistory went backwards"));
                }
                cursor = r.ts.as_millis() + 1;
                if r.ts < end {
                    out.push(r);
                }
            }
            if n < FUNDING_LIMIT {
                break;
            }
        }
        Ok(out)
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `symbol`'s coin in `coins`, matched without case; two coins matching
/// (none on 2026-12-25) → refused.
pub(crate) fn find<'a>(
    coins: &'a [PerpCoin],
    symbol: &Symbol,
    venue: &VenueId,
) -> Result<&'a PerpCoin, ExchangeError> {
    let mut hits = coins
        .iter()
        .filter(|c| c.coin.eq_ignore_ascii_case(symbol.as_str()));
    let unknown =
        || ExchangeError::UnknownInstrument(InstrumentId::new(venue.clone(), symbol.clone()));
    let first = hits.next().ok_or_else(unknown)?;
    if let Some(other) = hits.next() {
        return Err(decode(format!(
            "{symbol}: Hyperliquid lists both {} and {}",
            first.coin, other.coin
        )));
    }
    Ok(first)
}

/// Hyperliquid's interval name. Day bars open at 00:00 UTC, 4h bars at
/// multiples of 4 h UTC (checked 2026-12-25). No 1s bars.
pub fn interval_code(interval: Interval) -> Result<&'static str, ExchangeError> {
    Ok(match interval {
        Interval::S1 => return Err(decode("Hyperliquid serves no 1s bars; use 1m or longer")),
        Interval::M1 => "1m",
        Interval::M5 => "5m",
        Interval::M15 => "15m",
        Interval::H1 => "1h",
        Interval::H4 => "4h",
        Interval::D1 => "1d",
    })
}

fn decode(what: impl Into<String>) -> ExchangeError {
    ExchangeError::Decode(what.into())
}

/// Exact decimal from Hyperliquid's number text (`"49440.0"`).
fn dec(text: &str, what: &str) -> Result<Decimal, ExchangeError> {
    let parsed = if text.contains(['e', 'E']) {
        Decimal::from_scientific(text)
    } else {
        Decimal::from_str_exact(text)
    };
    parsed.map_err(|_| decode(format!("{what}: {text:?} is not a decimal")))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCoin {
    name: String,
    sz_decimals: u32,
    max_leverage: u32,
    margin_table_id: u32,
    #[serde(default)]
    only_isolated: bool,
    #[serde(default)]
    is_delisted: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTier {
    lower_bound: String,
    max_leverage: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTable {
    margin_tiers: Vec<RawTier>,
}

#[derive(Deserialize)]
struct RawMeta {
    universe: Vec<RawCoin>,
    #[serde(rename = "marginTables", default)]
    margin_tables: Vec<(u32, RawTable)>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawCtx {
    mark_px: Option<String>,
    oracle_px: Option<String>,
}

/// Parses a `metaAndAssetCtxs` reply (`[meta, contexts]`, contexts in the
/// universe's order) into the perpetuals (see [`PerpCoin`] and the module
/// docs of [`super`]). A coin whose name isn't a valid id, or whose margin
/// table is missing or disagrees with its `maxLeverage`, is skipped (debug
/// log; none on 2026-12-25).
pub fn parse_meta(text: &str, venue: &VenueId) -> Result<Vec<PerpCoin>, ExchangeError> {
    let (meta, ctxs): (RawMeta, Vec<RawCtx>) =
        serde_json::from_str(text).map_err(|e| decode(format!("metaAndAssetCtxs: {e}")))?;
    let quote = Asset::new(super::QUOTE).map_err(|e| decode(e.to_string()))?;
    let mut out = Vec::with_capacity(meta.universe.len());
    for (i, c) in meta.universe.iter().enumerate() {
        let ctx = ctxs.get(i);
        match coin(c, ctx, &meta.margin_tables, &quote, venue) {
            Ok(p) => out.push(p),
            Err(e) => tracing::debug!(coin = %c.name, error = %e, "Hyperliquid coin skipped"),
        }
    }
    Ok(out)
}

fn coin(
    c: &RawCoin,
    ctx: Option<&RawCtx>,
    tables: &[(u32, RawTable)],
    quote: &Asset,
    venue: &VenueId,
) -> Result<PerpCoin, ExchangeError> {
    let symbol = Symbol::new(&c.name).map_err(|e| decode(e.to_string()))?;
    let base = Asset::new(&c.name).map_err(|e| decode(e.to_string()))?;
    let brackets = brackets(c, tables)?;
    let px = |v: Option<&String>, what| -> Result<Option<Price>, ExchangeError> {
        match v {
            Some(t) => Ok(Some(Price::new(dec(t, what)?)).filter(|p| p.get() > Decimal::ZERO)),
            None => Ok(None),
        }
    };
    let mark = px(ctx.and_then(|x| x.mark_px.as_ref()), "markPx")?;
    let oracle = px(ctx.and_then(|x| x.oracle_px.as_ref()), "oraclePx")?;
    // No positive mark (a delisted coin may have none): the finest step
    // the decimals cap allows.
    let cap = super::MAX_DECIMALS.saturating_sub(c.sz_decimals).min(28);
    let tick = mark.map_or(Price::new(Decimal::new(1, cap)), |m| {
        super::tick_for(m, c.sz_decimals)
    });
    let lot = Qty::new(Decimal::new(1, c.sz_decimals.min(28)));
    let instrument = Instrument::new(InstrumentSpec {
        id: InstrumentId::new(venue.clone(), symbol),
        class: AssetClass::Perpetual,
        base,
        quote: quote.clone(),
        tick_size: tick,
        lot_size: lot,
        min_qty: lot,
        min_notional: super::MIN_NOTIONAL,
        price_band: None,
        max_open_orders: None,
        max_open_stops: None,
    })
    .map_err(|e| decode(format!("{}: {e}", c.name)))?;
    Ok(PerpCoin {
        instrument,
        coin: c.name.clone(),
        sz_decimals: c.sz_decimals,
        max_leverage: c.max_leverage,
        brackets,
        only_isolated: c.only_isolated,
        delisted: c.is_delisted,
        oracle,
    })
}

/// A coin's margin table as brackets: tier i of max leverage Lᵢ from
/// `lowerBound`ᵢ → rate 1/(2Lᵢ), cum = cum₍ᵢ₋₁₎ + lowerBoundᵢ·(rateᵢ −
/// rate₍ᵢ₋₁₎) (docs "Margin tiers"); the last tier unbounded. A table id
/// under 50 is one tier of max leverage = the id (docs). Refused: a
/// missing table, or a first tier whose leverage isn't the coin's
/// `maxLeverage` (which would leave the maintenance rate ambiguous).
fn brackets(c: &RawCoin, tables: &[(u32, RawTable)]) -> Result<Brackets, ExchangeError> {
    let tiers: Vec<(Decimal, u32)> = if c.margin_table_id < 50 {
        vec![(Decimal::ZERO, c.margin_table_id)]
    } else {
        let (_, t) = tables
            .iter()
            .find(|(id, _)| *id == c.margin_table_id)
            .ok_or_else(|| decode(format!("margin table {} not listed", c.margin_table_id)))?;
        t.margin_tiers
            .iter()
            .map(|t| Ok((dec(&t.lower_bound, "lowerBound")?, t.max_leverage)))
            .collect::<Result<_, ExchangeError>>()?
    };
    if tiers.first().map(|t| t.1) != Some(c.max_leverage) {
        return Err(decode(format!(
            "margin table {} doesn't start at maxLeverage {}",
            c.margin_table_id, c.max_leverage
        )));
    }
    let mut out = Vec::with_capacity(tiers.len());
    let (mut prev_rate, mut cum) = (Decimal::ZERO, Decimal::ZERO);
    for (i, (floor, lev)) in tiers.iter().enumerate() {
        if *lev == 0 {
            return Err(decode("tier of leverage 0"));
        }
        let rate = Decimal::ONE / Decimal::from(2 * u64::from(*lev));
        if i > 0 {
            cum += *floor * (rate - prev_rate);
        }
        let cap = tiers.get(i + 1).map_or(Decimal::MAX, |n| n.0);
        out.push(Bracket {
            floor: Notional::new(*floor),
            cap: Notional::new(cap),
            max_leverage: *lev,
            rate,
            cum,
        });
        prev_rate = rate;
    }
    Brackets::new(out).map_err(|e| decode(e.to_string()))
}

/// Parses a `candleSnapshot` reply (`[{t, T, s, i, o, c, h, l, v, n}]`,
/// prices and volume as strings) into candles of `id`. Refuses a row for
/// another coin or interval, or whose close time isn't one interval past
/// its open, less 1 ms. Hyperliquid sends no quote volume: estimated as
/// volume × (open + high + low + close) / 4, as on MAX (exact when the
/// price didn't move).
pub(crate) fn parse_candles(
    text: &str,
    coin: &str,
    id: &InstrumentId,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    #[derive(Deserialize)]
    struct Row {
        t: i64,
        #[serde(rename = "T")]
        close: i64,
        s: String,
        i: String,
        o: String,
        h: String,
        l: String,
        c: String,
        v: String,
    }
    let rows: Vec<Row> =
        serde_json::from_str(text).map_err(|e| decode(format!("candleSnapshot: {e}")))?;
    let code = interval_code(interval)?;
    rows.iter()
        .map(|r| {
            if r.s != coin || r.i != code {
                return Err(decode(format!(
                    "candleSnapshot: asked {coin} {code}, got {} {}",
                    r.s, r.i
                )));
            }
            if r.close != r.t + interval.as_millis() - 1 {
                return Err(decode(format!(
                    "candleSnapshot: bar {} closes at {}",
                    r.t, r.close
                )));
            }
            let [o, h, l, c] = [&r.o, &r.h, &r.l, &r.c].map(|x| dec(x, "candle price"));
            let (o, h, l, c) = (o?, h?, l?, c?);
            let volume = dec(&r.v, "candle volume")?;
            Candle::new(CandleSpec {
                instrument: id.clone(),
                interval,
                open_time: Timestamp::from_millis(r.t),
                close_time: Timestamp::from_millis(r.close),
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

/// Parses a `fundingHistory` reply (`[{coin, fundingRate, premium,
/// time}]`); a row for another coin is refused. No mark: see
/// [`HyperliquidClient::funding_rates`].
pub(crate) fn parse_funding(text: &str, coin: &str) -> Result<Vec<FundingRate>, ExchangeError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        coin: String,
        funding_rate: String,
        time: i64,
    }
    let rows: Vec<Row> =
        serde_json::from_str(text).map_err(|e| decode(format!("fundingHistory: {e}")))?;
    rows.iter()
        .map(|r| {
            if r.coin != coin {
                return Err(decode(format!(
                    "fundingHistory: asked {coin}, got {}",
                    r.coin
                )));
            }
            Ok(FundingRate {
                ts: Timestamp::from_millis(r.time),
                rate: dec(&r.funding_rate, "fundingRate")?,
                mark: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn venue() -> VenueId {
        VenueId::new("hyperliquid").unwrap()
    }

    /// `metaAndAssetCtxs` as Hyperliquid sent it on 2026-12-25, trimmed to
    /// BTC (table 56, tiered 40x), ETH (55), kNEIRO (table id 3: one tier),
    /// a delisted isolated-only coin without contexts, and a coin whose
    /// table doesn't start at its maxLeverage (skipped).
    const META: &str = r#"[{"universe":[
        {"szDecimals":5,"name":"BTC","maxLeverage":40,"marginTableId":56},
        {"szDecimals":4,"name":"ETH","maxLeverage":25,"marginTableId":55},
        {"szDecimals":1,"name":"kNEIRO","maxLeverage":3,"marginTableId":3},
        {"szDecimals":0,"name":"HPOS","maxLeverage":3,"marginTableId":3,"onlyIsolated":true,"isDelisted":true,"marginMode":"strictIsolated"},
        {"szDecimals":2,"name":"ODD","maxLeverage":20,"marginTableId":10}],
      "marginTables":[
        [55,{"description":"tiered 25x","marginTiers":[{"lowerBound":"0.0","maxLeverage":25},{"lowerBound":"100000000.0","maxLeverage":15}]}],
        [56,{"description":"tiered 40x","marginTiers":[{"lowerBound":"0.0","maxLeverage":40},{"lowerBound":"150000000.0","maxLeverage":20}]}]],
      "collateralToken":0},
     [{"funding":"0.0000125","openInterest":"49714.41338","prevDayPx":"48466.0","dayNtlVlm":"3492017674.199131012","premium":"-0.0002104326","oraclePx":"49422.0","markPx":"49405.0","midPx":"49409.5","impactPxs":["49409.0","49411.6"],"dayBaseVlm":"70607.4245199998"},
      {"funding":"0.0000125","oraclePx":"1580.1","markPx":"1579.3"},
      {"funding":"0.0000125","oraclePx":"0.0404","markPx":"0.04035"}]]"#;

    #[test]
    fn meta_gives_filters_and_brackets_without_a_key() {
        let coins = parse_meta(META, &venue()).unwrap();
        let names: Vec<&str> = coins.iter().map(|c| c.coin.as_str()).collect();
        assert_eq!(names, ["BTC", "ETH", "kNEIRO", "HPOS"]);
        let btc = &coins[0];
        let i = &btc.instrument;
        assert_eq!(i.id.to_string(), "hyperliquid:BTC");
        assert_eq!(i.class, AssetClass::Perpetual);
        assert_eq!((i.base.as_str(), i.quote.as_str()), ("BTC", "USDC"));
        // Mark 49405 (5 digits) → tick 1; szDecimals 5 → lot 0.00001.
        assert_eq!(i.tick_size.get(), dec!(1));
        assert_eq!(
            (i.lot_size.get(), i.min_qty.get()),
            (dec!(0.00001), dec!(0.00001))
        );
        assert_eq!(i.min_notional.get(), dec!(10));
        assert_eq!(btc.oracle, Some(Price::new(dec!(49422.0))));
        // Tiers: 40x from 0 → rate 1/80 = 0.0125, cum 0; 20x from 150M →
        // 1/40 = 0.025, cum 150,000,000 × (0.025 − 0.0125) = 1,875,000.
        let b: Vec<&Bracket> = btc.brackets.iter().collect();
        assert_eq!(b.len(), 2);
        assert_eq!(
            (b[0].max_leverage, b[0].rate, b[0].cum),
            (40, dec!(0.0125), dec!(0))
        );
        assert_eq!(b[0].cap.get(), dec!(150000000));
        assert_eq!(
            (b[1].max_leverage, b[1].rate, b[1].cum),
            (20, dec!(0.025), dec!(1875000))
        );
        // Continuous at the boundary: 150M × 0.0125 = 1,875,000 both ways;
        // 200M: 200M × 0.025 − 1,875,000 = 3,125,000.
        assert_eq!(
            btc.brackets.maintenance(Notional::new(dec!(150000000))),
            Notional::new(dec!(1875000))
        );
        assert_eq!(
            btc.brackets.maintenance(Notional::new(dec!(200000000))),
            Notional::new(dec!(3125000))
        );
        assert_eq!(
            btc.brackets.max_leverage(Notional::new(dec!(200000000))),
            20
        );
        // ETH at 1579.3: tick 0.1, lot 0.0001.
        assert_eq!(coins[1].instrument.tick_size.get(), dec!(0.1));
        assert_eq!(coins[1].instrument.lot_size.get(), dec!(0.0001));
        // kNEIRO: symbol uppercase, coin name kept; one tier at 3x, rate
        // 1/6 to 28 places; tick 0.00001 (capped at 6 − 1 decimals).
        let k = &coins[2];
        assert_eq!(k.instrument.id.to_string(), "hyperliquid:KNEIRO");
        assert_eq!(k.instrument.tick_size.get(), dec!(0.00001));
        let kb: Vec<&Bracket> = k.brackets.iter().collect();
        assert_eq!((kb.len(), kb[0].max_leverage), (1, 3));
        assert_eq!(kb[0].rate, dec!(0.1666666666666666666666666667));
        // HPOS: no context → finest step the cap allows (6 − 0 decimals).
        let h = &coins[3];
        assert!(h.delisted && h.only_isolated);
        assert_eq!(h.instrument.tick_size.get(), dec!(0.000001));
        assert_eq!(h.oracle, None);
    }

    #[test]
    fn symbols_match_coins_without_case() {
        let coins = parse_meta(META, &venue()).unwrap();
        let find = |s: &str| find(&coins, &s.parse().unwrap(), &venue()).map(|c| c.coin.clone());
        assert_eq!(find("KNEIRO").unwrap(), "kNEIRO");
        assert_eq!(find("btc").unwrap(), "BTC");
        assert!(matches!(
            find("NOPE"),
            Err(ExchangeError::UnknownInstrument(_))
        ));
        let mut two = coins.clone();
        two[0].coin = "eth".into();
        assert!(super::find(&two, &"ETH".parse().unwrap(), &venue()).is_err());
    }

    fn btc_id() -> InstrumentId {
        "hyperliquid:BTC".parse().unwrap()
    }

    /// Two 1m BTC rows as sent on 2026-12-25 (the second one a no-trade
    /// bar). Quote volume = v × (o + h + l + c) / 4: 26.06516 ×
    /// (49527 + 49549 + 49506 + 49521) / 4 = 26.06516 × 49525.75 =
    /// 1290896.59787.
    #[test]
    fn candles_are_exact_with_estimated_quote_volume() {
        let text = r#"[{"t":1798209840000,"T":1798209899999,"s":"BTC","i":"1m","o":"49527.0","c":"49521.0","h":"49549.0","l":"49506.0","v":"26.06516","n":318},
            {"t":1798209900000,"T":1798209959999,"s":"BTC","i":"1m","o":"49521.0","c":"49521.0","h":"49521.0","l":"49521.0","v":"0.0","n":0}]"#;
        let cs = parse_candles(text, "BTC", &btc_id(), Interval::M1).unwrap();
        let c = &cs[0];
        assert_eq!(c.open_time, Timestamp::from_millis(1_798_209_840_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_798_209_899_999));
        assert_eq!(
            (c.open, c.high, c.low, c.close),
            (
                Price::new(dec!(49527)),
                Price::new(dec!(49549)),
                Price::new(dec!(49506)),
                Price::new(dec!(49521))
            )
        );
        assert_eq!(c.volume, Qty::new(dec!(26.06516)));
        assert_eq!(c.quote_volume.get(), dec!(1290896.59787));
        assert_eq!(cs[1].quote_volume.get(), dec!(0));
        // Another coin, interval, or a close time off the grid: refused.
        assert!(parse_candles(text, "ETH", &btc_id(), Interval::M1).is_err());
        assert!(parse_candles(text, "BTC", &btc_id(), Interval::M5).is_err());
        let off = r#"[{"t":1,"T":59999,"s":"BTC","i":"1m","o":"1","c":"1","h":"1","l":"1","v":"0","n":0}]"#;
        assert!(parse_candles(off, "BTC", &btc_id(), Interval::M1).is_err());
    }

    /// Rows as sent on 2026-12-25 (2023's 8-hourly ones): rates exact,
    /// no mark; another coin's row refused.
    #[test]
    fn funding_rows_carry_no_price() {
        let text = r#"[{"coin":"BTC","fundingRate":"-0.0006133368","premium":"-0.0009133368","time":1683849600048},
            {"coin":"BTC","fundingRate":"0.0000125","premium":"-0.0003817063","time":1797955200005}]"#;
        let r = parse_funding(text, "BTC").unwrap();
        assert_eq!(
            r[0],
            FundingRate {
                ts: Timestamp::from_millis(1_683_849_600_048),
                rate: dec!(-0.0006133368),
                mark: None
            }
        );
        assert_eq!(r[1].rate, dec!(0.0000125));
        assert!(parse_funding(text, "ETH").is_err());
    }

    /// A local server playing Hyperliquid: the meta request, then one
    /// candle request whose body names the coin as Hyperliquid spells it,
    /// the interval and the inclusive end. Its reply holds a bar closed
    /// long ago and one closing far in the future (forming): only the
    /// first is kept.
    #[tokio::test]
    async fn klines_post_the_coin_and_drop_the_forming_bar() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let far = 4_102_444_800_000i64; // 2100-01-01
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for reply in [
                META.to_owned(),
                format!(
                    r#"[{{"t":60000,"T":119999,"s":"kNEIRO","i":"1m","o":"1","c":"1","h":"1","l":"1","v":"2","n":1}},
                       {{"t":{far},"T":{},"s":"kNEIRO","i":"1m","o":"1","c":"1","h":"1","l":"1","v":"2","n":1}}]"#,
                    far + 59_999
                ),
            ] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let mut req = String::new();
                loop {
                    let n = s.read(&mut buf).await.unwrap();
                    req.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if let Some((head, body)) = req.split_once("\r\n\r\n") {
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if body.len() >= len {
                            assert!(head.starts_with("POST /info "), "{head}");
                            bodies.push(body.to_owned());
                            break;
                        }
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
            bodies
        });
        let client = HyperliquidClient::new(format!("http://{addr}"));
        let cs = client
            .klines(
                &"KNEIRO".parse().unwrap(),
                Interval::M1,
                Timestamp::from_millis(0),
                Timestamp::from_millis(far + 60_000),
            )
            .await
            .unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].open_time, Timestamp::from_millis(60_000));
        assert_eq!(cs[0].instrument.to_string(), "hyperliquid:KNEIRO");
        let bodies = server.await.unwrap();
        assert_eq!(bodies[0], r#"{"type":"metaAndAssetCtxs"}"#);
        let req: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(req["type"], "candleSnapshot");
        assert_eq!(req["req"]["coin"], "kNEIRO");
        assert_eq!(req["req"]["interval"], "1m");
        assert_eq!(req["req"]["startTime"], 0);
        assert_eq!(req["req"]["endTime"], far + 59_999);
    }
}
