//! The console's chart: cached bars by range (`GET /api/bars`), for the
//! page's candlestick chart (TradingView Lightweight Charts, served by
//! [`api::vendor`]).
//!
//! Bars come from `fetch-data`'s cache (the series `/api/catalog` lists),
//! never the network; after a backtest on a source's bars (`--source`),
//! the page passes that source and gets them as the backtest read them. A page asks for a range and gets at most
//! [`MAX_BARS`] bars per request plus where the next page starts, so a
//! year of minute bars arrives in pages instead of one huge answer.
//! Prices and volumes stay decimal strings (invariant 1): the browser
//! turns them into numbers for drawing only.
//!
//! A backtest's answer carries what the chart draws over the bars: every
//! fill ([`Trade`], a marker: kind, realized P&L, the engine's exits and
//! the venue's forced closes told apart) and the equity and drawdown
//! curves ([`curves`]) for the pane under the price, and the lines the
//! strategy decides by ([`overlay_lines`]: its own `Strategy::overlay`,
//! the same indicator code and windows, each bar valued from bars up to
//! it only).
//!
//! `/chart` ([`TERMINAL`]) is the full-window view of the same routes: a
//! toolbar (symbol search over the cache, interval buttons for the cached
//! intervals, candles / bars / line, the strategy's lines as toggles,
//! fit / reset), a legend that follows the crosshair, volume in the price
//! pane, equity and drawdown in resizable panes, and a side panel with the
//! backtest form, the report and the fills (a click scrolls the chart to
//! one). Dark by default, light remembered per browser. Read only, like
//! the console page.

use super::{Console, Failure, bad};
use crate::config::Venue;
use crate::parse_interval;
use axum::Json;
use axum::extract::{Query, State};
use bot_core::{Candle, Decimal, InstrumentId, Interval, Symbol};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

/// The full-window chart page (`/chart`): plain HTML + JS, no build step;
/// its only other script is the vendored chart library.
pub(super) const TERMINAL: &str = include_str!("chart.html");

/// Most bars one `/api/bars` answer carries.
pub(super) const MAX_BARS: usize = 5000;

/// The last series read, kept while its file is unchanged: a page loads a
/// range in several requests and each would otherwise parse the whole file.
#[derive(Default)]
pub(super) struct SeriesCache {
    entry: Option<Cached>,
}

struct Cached {
    path: PathBuf,
    /// The series as named (a sourced read re-cuts the source's file to it).
    id: InstrumentId,
    modified: Option<SystemTime>,
    len: u64,
    candles: Arc<Vec<Candle>>,
}

#[derive(Deserialize)]
pub(super) struct BarsQuery {
    venue: Venue,
    symbol: String,
    interval: String,
    /// First open time wanted, UTC ms (inclusive); none: the oldest bar.
    #[serde(default)]
    from: Option<i64>,
    /// End, UTC ms: bars opening before it; none: the newest bar.
    #[serde(default)]
    to: Option<i64>,
    /// At most this many bars (≤ [`MAX_BARS`], the default).
    #[serde(default)]
    limit: Option<usize>,
    /// The last backtest's `--source`: the venue symbol's bars as that
    /// backtest read them (the source's series, re-cut); none: the venue's.
    #[serde(default)]
    source: Option<crate::sources::Source>,
    /// Its `--source-symbol` pairs, `SPY.RTH=SPY`, comma-separated.
    #[serde(default)]
    source_symbols: String,
}

/// One bar for the page: `[open ms, open, high, low, close, volume]`, the
/// money as decimal text without trailing zeros. The chart places a bar at its open time.
pub(super) type Bar = (i64, String, String, String, String, String);

#[derive(Serialize)]
pub(super) struct Bars {
    bars: Vec<Bar>,
    /// Open time of the first bar past this page within the range, if any:
    /// the next request's `from`.
    next: Option<i64>,
    /// Open times of the oldest and newest cached bars (the whole series).
    first: Option<i64>,
    last: Option<i64>,
}

/// The cached series of `id` (on `venue`) at `interval`, oldest first, read
/// through the one-entry cache. With a `source` set the bars are read as a
/// backtest with those flags reads them ([`crate::sources::SourceArgs::data_dir`]:
/// the source's series re-cut to `id`), so the chart draws what the
/// backtest traded on.
pub(super) fn series(
    c: &Console,
    venue: Venue,
    id: &InstrumentId,
    interval: Interval,
    source: &crate::sources::SourceArgs,
) -> Result<Arc<Vec<Candle>>, Failure> {
    let dir = source
        .data_dir(
            backtest::DataDir::new(c.data_dir.clone()),
            venue,
            std::slice::from_ref(id),
            interval,
            &mut Vec::new(),
        )
        .map_err(|e| bad(format!("{e:#}")))?;
    let path = dir.bars_path(id, interval);
    let meta = std::fs::metadata(&path).map_err(|_| {
        bad(format!(
            "{id} {} is not cached: fetch-data it first",
            interval.code()
        ))
    })?;
    let (modified, len) = (meta.modified().ok(), meta.len());
    let mut cache = c
        .series
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(e) = &cache.entry
        && e.path == path
        && e.id == *id
        && e.modified == modified
        && e.len == len
    {
        return Ok(e.candles.clone());
    }
    let candles = Arc::new(
        dir.read_klines(id, interval)
            .map_err(|e| bad(format!("{e:#}")))?,
    );
    cache.entry = Some(Cached {
        path,
        id: id.clone(),
        modified,
        len,
        candles: candles.clone(),
    });
    Ok(candles)
}

/// The instrument a request names on its venue.
pub(super) fn instrument(venue: Venue, symbol: &str) -> Result<InstrumentId, Failure> {
    Ok(InstrumentId::new(
        venue.id(),
        Symbol::new(symbol.trim()).map_err(bad)?,
    ))
}

/// `GET /api/bars`: cached bars of one series opening in `[from, to)`, at
/// most `limit` of them, oldest first.
pub(super) async fn bars(
    State(c): State<Console>,
    Query(q): Query<BarsQuery>,
) -> Result<Json<Bars>, Failure> {
    let id = instrument(q.venue, &q.symbol)?;
    let interval = parse_interval(&q.interval).map_err(|e| bad(format!("{e:#}")))?;
    let source = super::source_args(q.source, &q.source_symbols, None)?;
    let all = series(&c, q.venue, &id, interval, &source)?;
    Ok(Json(page(&all, q.from, q.to, q.limit)))
}

/// The page of `all` (sorted by open time) for a range; see [`bars`].
fn page(all: &[Candle], from: Option<i64>, to: Option<i64>, limit: Option<usize>) -> Bars {
    let limit = limit.unwrap_or(MAX_BARS).clamp(1, MAX_BARS);
    let start = from.map_or(0, |f| all.partition_point(|c| c.open_time.as_millis() < f));
    let end = to.map_or(all.len(), |t| {
        all.partition_point(|c| c.open_time.as_millis() < t)
    });
    let end_page = end.min(start.saturating_add(limit)).max(start);
    Bars {
        bars: all[start..end_page].iter().map(bar).collect(),
        next: (end_page < end).then(|| all[end_page].open_time.as_millis()),
        first: all.first().map(|c| c.open_time.as_millis()),
        last: all.last().map(|c| c.open_time.as_millis()),
    }
}

fn bar(c: &Candle) -> Bar {
    (
        c.open_time.as_millis(),
        c.open.get().normalize().to_string(),
        c.high.get().normalize().to_string(),
        c.low.get().normalize().to_string(),
        c.close.get().normalize().to_string(),
        c.volume.get().normalize().to_string(),
    )
}

/// `(UTC ms, decimal text)`: one point of a curve.
pub(super) type Point = (i64, String);

/// One fill for the page's markers and trade list; money as decimal text.
#[derive(Serialize, Debug, PartialEq)]
pub(super) struct Trade {
    /// Fill time, UTC ms (a market fill: the bar's open).
    pub(super) t: i64,
    pub(super) instrument: String,
    /// `buy` / `sell`.
    pub(super) side: &'static str,
    pub(super) qty: String,
    pub(super) price: String,
    /// The fee and the asset it was charged in (`base`, `quote`, or the
    /// third asset's code).
    pub(super) fee: String,
    pub(super) fee_asset: String,
    /// What a closing fill realized (fees in it); `None` when it opened or
    /// added.
    pub(super) realized: Option<String>,
    /// `market`, `limit`, `stop`, `stop_limit`; `exit` (the engine's own
    /// close: delisting, kill switch, a guard); `liquidation` (the venue's
    /// forced close: paper liquidation, CFD close-out).
    pub(super) kind: &'static str,
    /// Why the engine exited (`kind` `exit`).
    pub(super) reason: Option<String>,
    pub(super) reduce_only: bool,
    /// The run's order id (`o-N`; `liq-N` for a forced close).
    pub(super) order: String,
}

/// The page's view of one booked fill.
pub(super) fn trade(t: &backtest::TradeLine) -> Trade {
    use bot_core::{Fee, OrderKind, Side};
    let f = &t.fill;
    let (fee, fee_asset) = match &f.fee {
        Fee::Base(q) => (q.get().normalize().to_string(), "base".to_owned()),
        Fee::Quote(n) => (n.get().normalize().to_string(), "quote".to_owned()),
        Fee::Other { asset, amount, .. } => {
            (amount.get().normalize().to_string(), asset.to_string())
        }
    };
    let kind = match &t.order {
        None => "liquidation",
        Some(p) if p.exit.is_some() => "exit",
        Some(p) => match p.kind {
            OrderKind::Market => "market",
            OrderKind::Limit { .. } => "limit",
            OrderKind::StopMarket { .. } => "stop",
            OrderKind::StopLimit { .. } => "stop_limit",
        },
    };
    Trade {
        t: f.ts.as_millis(),
        instrument: f.instrument.to_string(),
        side: match f.side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        },
        qty: f.qty.get().normalize().to_string(),
        price: f.price.get().normalize().to_string(),
        fee,
        fee_asset,
        realized: t.realized.map(|r| r.get().normalize().to_string()),
        kind,
        reason: t.order.as_ref().and_then(|p| p.exit.clone()),
        reduce_only: t.order.as_ref().is_some_and(|p| p.reduce_only),
        order: f.order_id.to_string(),
    }
}

/// The report's equity curve and its drawdown, both thinned to at most
/// about `max` points (every k-th, plus the last): `(ms, equity)` rounded
/// to cents and `(ms, % below the running peak)` to 0.01% (half away from
/// zero, as the report's figures: [`cents`]). The peak starts
/// at the initial cash and sees every point, thinned out or not, so the
/// deepest drawdown shown never exceeds the report's and a fall between
/// kept points still counts at the next kept one's peak. Display only.
/// `d` to 2 decimals, half away from zero (999.125 → "999.13"; the default
/// `round_dp` rounds a tie to even: "999.12"), trailing zeros dropped.
fn cents(d: Decimal) -> String {
    d.round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
        .normalize()
        .to_string()
}

pub(super) fn curves(r: &backtest::Report, max: usize) -> (Vec<Point>, Vec<Point>) {
    let points = &r.equity_curve;
    let step = points.len().div_ceil(max.max(1)).max(1);
    let mut peak = r.initial_cash.get();
    let (mut curve, mut drawdown) = (Vec::new(), Vec::new());
    for (i, (t, e)) in points.iter().enumerate() {
        let e = e.get();
        peak = peak.max(e);
        if i % step == 0 || i + 1 == points.len() {
            let dd = if peak.is_sign_positive() && !peak.is_zero() {
                (peak - e) / peak * Decimal::ONE_HUNDRED
            } else {
                Decimal::ZERO
            };
            curve.push((t.as_millis(), cents(e)));
            drawdown.push((t.as_millis(), cents(dd)));
        }
    }
    (curve, drawdown)
}

/// Most bars per instrument the strategy's lines are computed over; a
/// longer range gets none (and a note): each bar costs a window's work.
pub(super) const MAX_OVERLAY_BARS: usize = 100_000;

/// One line the strategy draws over an instrument's candles, with the
/// pane it goes in ([`strategy::ChartLine`]).
pub(super) type Line = strategy::ChartLine;

/// `strategy`'s lines ([`strategy::Strategy::overlay`], panes from
/// `overlay_panes`) on `id` over the bars of `all` opening in `[from, to)`:
/// each bar valued with the bars up to and including it, at most
/// `history_len` of them (the history the strategy saw when deciding on
/// that bar; bars before `from` count, as the backtest's warm-up). Raw
/// cached bars: a split inside the range isn't rescaled here, as the
/// engine's history is. `None` past [`MAX_OVERLAY_BARS`].
pub(super) fn overlay_lines(
    strategy: &dyn strategy::Strategy,
    id: &InstrumentId,
    all: &[Candle],
    from: i64,
    to: i64,
    history_len: usize,
) -> Option<Vec<Line>> {
    let start = all.partition_point(|c| c.open_time.as_millis() < from);
    let end = all.partition_point(|c| c.open_time.as_millis() < to);
    if end.saturating_sub(start) > MAX_OVERLAY_BARS {
        return None;
    }
    let refs: Vec<&Candle> = all.iter().collect();
    Some(strategy::chart_lines(
        strategy,
        id,
        &refs,
        start..end,
        history_len,
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::console::tests::{console_at_data, temp};
    use bot_core::{CandleSpec, Notional, Price, Qty, Timestamp};
    use rust_decimal_macros::dec;

    pub(crate) const HOUR: i64 = 3_600_000;

    /// `n` hourly BTCUSDT bars from 0 with closes `closes[i]` (open = close,
    /// high = close + 1, low = close − 1, volume 2), written to `dir`'s
    /// cache with a spot instrument.
    pub(crate) fn write_series(dir: &std::path::Path, closes: &[rust_decimal::Decimal]) {
        use bot_core::{Asset, AssetClass, Instrument, InstrumentSpec};
        let data = backtest::DataDir::new(dir.to_owned());
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        data.write_instrument(
            &Instrument::new(InstrumentSpec {
                id: id.clone(),
                class: AssetClass::Spot,
                base: Asset::new("BTC").unwrap(),
                quote: Asset::new("USDT").unwrap(),
                tick_size: Price::new(dec!(0.01)),
                lot_size: Qty::new(dec!(0.00001)),
                min_qty: Qty::new(dec!(0.00001)),
                min_notional: Notional::new(dec!(5)),
                max_open_orders: None,
                max_open_stops: None,
                price_band: None,
            })
            .unwrap(),
        )
        .unwrap();
        let bars: Vec<Candle> = closes
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let i = i as i64;
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i * HOUR),
                    close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                    open: Price::new(*c),
                    high: Price::new(*c + dec!(1)),
                    low: Price::new(*c - dec!(1)),
                    close: Price::new(*c),
                    volume: Qty::new(dec!(2)),
                    quote_volume: Notional::new(*c * dec!(2)),
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::H1, &bars).unwrap();
    }

    async fn get(c: &Console, query: &str) -> Result<Bars, Failure> {
        let uri: axum::http::Uri = format!("/api/bars?{query}").parse().unwrap();
        let q = Query::<BarsQuery>::try_from_uri(&uri).map_err(bad)?;
        bars(State(c.clone()), q).await.map(|j| j.0)
    }

    /// After a backtest on `--source tiingo` bars, `/api/bars` with the same
    /// source reads Tiingo's days re-cut to eToro's (17:00 New York the day
    /// before → 17:00): Fri 2024-03-08 → Thu 17:00 EST (22:00 UTC), Mon
    /// 2024-03-11 → Sun 17:00 EDT (21:00 UTC: clocks went forward that
    /// morning). Without the source the venue's own (uncached) series is
    /// asked for; a mapped ticker reads that ticker's file.
    #[tokio::test]
    async fn bars_come_through_the_backtests_source() {
        let dir = temp("bars-sourced");
        let data = backtest::DataDir::new(dir.clone());
        for ticker in ["SPY", "VOO"] {
            let id: InstrumentId = format!("tiingo:{ticker}").parse().unwrap();
            let day = |open: i64, close: rust_decimal::Decimal| {
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::D1,
                    open_time: Timestamp::from_millis(open),
                    close_time: Timestamp::from_millis(open + 86_400_000 - 1),
                    open: Price::new(close),
                    high: Price::new(close + dec!(1)),
                    low: Price::new(close - dec!(1)),
                    close: Price::new(close),
                    volume: Qty::new(dec!(2)),
                    quote_volume: Notional::new(close * dec!(2)),
                })
                .unwrap()
            };
            let base = if ticker == "SPY" {
                dec!(500)
            } else {
                dec!(460)
            };
            // 2024-03-08 and 2024-03-11, 00:00 UTC (Tiingo's day stamps).
            let bars = vec![
                day(1_709_856_000_000, base),
                day(1_710_115_200_000, base + dec!(2.5)),
            ];
            data.write_klines(&id, Interval::D1, &bars).unwrap();
        }
        let c = console_at_data(&dir);
        let q = "venue=etoro&symbol=SPY.RTH&interval=1d&source=tiingo";
        let b = get(&c, q).await.unwrap();
        let s = |v: &str| v.to_owned();
        assert_eq!(
            b.bars,
            vec![
                (
                    1_709_848_800_000,
                    s("500"),
                    s("501"),
                    s("499"),
                    s("500"),
                    s("2")
                ),
                (
                    1_710_104_400_000,
                    s("502.5"),
                    s("503.5"),
                    s("501.5"),
                    s("502.5"),
                    s("2")
                ),
            ]
        );
        assert_eq!(
            (b.first, b.last),
            (Some(1_709_848_800_000), Some(1_710_104_400_000))
        );
        // Mapped to another ticker: its file, not the cached SPY entry.
        let mapped = get(&c, &format!("{q}&source_symbols=SPY.RTH%3DVOO"))
            .await
            .unwrap();
        assert_eq!(mapped.bars[0].4, "460");
        // The venue's own series: not cached.
        assert!(
            get(&c, "venue=etoro&symbol=SPY.RTH&interval=1d")
                .await
                .is_err()
        );
        // A mapping without a source is refused, as the backtest refuses it.
        assert!(
            get(
                &c,
                "venue=etoro&symbol=SPY.RTH&interval=1d&source_symbols=SPY.RTH%3DVOO"
            )
            .await
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ten bars at 0..9 h: a range is `[from, to)` on open times, a page
    /// holds `limit` bars and names where the next starts; prices are the
    /// cache's text.
    #[tokio::test]
    async fn bars_come_from_the_cache_by_range_and_page() {
        let dir = temp("bars");
        let closes: Vec<_> = (0..10)
            .map(|i| dec!(100) + rust_decimal::Decimal::from(i))
            .collect();
        write_series(&dir, &closes);
        let c = console_at_data(&dir);

        let all = get(&c, "venue=binance&symbol=BTCUSDT&interval=1h")
            .await
            .unwrap();
        assert_eq!(all.bars.len(), 10);
        assert_eq!(
            (all.first, all.last, all.next),
            (Some(0), Some(9 * HOUR), None)
        );
        assert_eq!(
            all.bars[3],
            (
                3 * HOUR,
                "103".into(),
                "104".into(),
                "102".into(),
                "103".into(),
                "2".into()
            )
        );

        // From 2 h (inclusive) to 7 h (exclusive), 3 per page: 2, 3, 4
        // then 5, 6.
        let q = |from: i64| {
            format!(
                "venue=binance&symbol=BTCUSDT&interval=1h&from={from}&to={}&limit=3",
                7 * HOUR
            )
        };
        let p1 = get(&c, &q(2 * HOUR)).await.unwrap();
        let t = |b: &Bars| b.bars.iter().map(|x| x.0 / HOUR).collect::<Vec<_>>();
        assert_eq!((t(&p1), p1.next), (vec![2, 3, 4], Some(5 * HOUR)));
        let p2 = get(&c, &q(p1.next.unwrap())).await.unwrap();
        assert_eq!((t(&p2), p2.next), (vec![5, 6], None));
        // A `from` between bars starts at the next one; a range past the
        // data is empty, still naming the series' ends.
        let mid = get(
            &c,
            "venue=binance&symbol=BTCUSDT&interval=1h&from=1&limit=1",
        )
        .await
        .unwrap();
        assert_eq!((t(&mid), mid.next), (vec![1], Some(2 * HOUR)));
        let past = get(
            &c,
            &format!(
                "venue=binance&symbol=BTCUSDT&interval=1h&from={}",
                20 * HOUR
            ),
        )
        .await
        .unwrap();
        assert!(past.bars.is_empty());
        assert_eq!(past.last, Some(9 * HOUR));
        // The limit is capped.
        assert_eq!(page(&[], None, None, Some(1_000_000)).bars.len(), 0);

        // Not cached / a bad symbol: refused with a reason.
        let e = get(&c, "venue=binance&symbol=ETHUSDT&interval=1h")
            .await
            .err()
            .unwrap();
        assert!(e.1.contains("not cached"), "{}", e.1);
        assert!(
            get(&c, "venue=binance&symbol=BTCUSDT&interval=7m")
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cached series is reread once its file changes.
    #[tokio::test]
    async fn a_refetched_series_is_read_again() {
        let dir = temp("bars-reread");
        write_series(&dir, &[dec!(10), dec!(20)]);
        let c = console_at_data(&dir);
        let q = "venue=binance&symbol=BTCUSDT&interval=1h";
        assert_eq!(get(&c, q).await.unwrap().bars.len(), 2);
        write_series(&dir, &[dec!(10), dec!(20), dec!(30)]);
        assert_eq!(get(&c, q).await.unwrap().bars.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chart's routes sit behind the console's guard like every other:
    /// another site's Host (DNS rebinding) or Origin is refused.
    #[tokio::test]
    async fn the_guard_covers_bars_and_the_library() {
        let dir = temp("bars-guard");
        write_series(&dir, &[dec!(10)]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut c = console_at_data(&dir);
        c.hosts = Arc::new(vec![format!("127.0.0.1:{}", addr.port())]);
        tokio::spawn(async move { axum::serve(listener, crate::console::router(c)).await });
        let http = reqwest::Client::new();
        let url = format!("http://{addr}/api/bars?venue=binance&symbol=BTCUSDT&interval=1h");
        let own = http.get(&url).send().await.unwrap();
        assert_eq!(own.status().as_u16(), 200);
        let rebound = http
            .get(&url)
            .header("host", "evil.example:80")
            .send()
            .await
            .unwrap();
        assert_eq!(rebound.status().as_u16(), 403);
        let foreign = http
            .get(&url)
            .header("origin", "http://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(foreign.status().as_u16(), 403);
        let lib = format!("http://{addr}{}", api::vendor::SCRIPT_PATH);
        assert_eq!(http.get(&lib).send().await.unwrap().status().as_u16(), 200);
        let lib_rebound = http
            .get(&lib)
            .header("host", "evil.example:80")
            .send()
            .await
            .unwrap();
        assert_eq!(lib_rebound.status().as_u16(), 403);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ties round away from zero: 999.125 → 999.13, -3.015 → -3.02;
    /// 3.017991 → 3.02; whole 10 → "10".
    #[test]
    fn curve_points_round_half_away_from_zero() {
        use rust_decimal_macros::dec;
        assert_eq!(cents(dec!(999.125)), "999.13");
        assert_eq!(cents(dec!(-3.015)), "-3.02");
        assert_eq!(cents(dec!(3.017991)), "3.02");
        assert_eq!(cents(dec!(10.00)), "10");
    }

    /// sma_trend's lines over cached bars, valued from bars up to each one
    /// (closes 100 102 104 106 108 110 at 0..5 h; SMA 3, band 1%,
    /// history 3, range from 2 h): SMA at 2 h = (100+102+104)/3 = 102,
    /// 3 h 104, 4 h 106, 5 h 108; upper ×1.01 = 103.02, 105.04, 107.06,
    /// 109.08; lower ×0.99 = 100.98, 102.96, 104.94, 106.92. The bars
    /// before `from` count as warm-up; a bar never sees a later one.
    #[test]
    fn strategy_lines_follow_the_decision_windows() {
        let dir = temp("overlay-sma");
        let closes: Vec<_> = [100, 102, 104, 106, 108, 110]
            .iter()
            .map(|c| rust_decimal::Decimal::from(*c))
            .collect();
        write_series(&dir, &closes);
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        let all = backtest::DataDir::new(dir.clone())
            .read_klines(&id, Interval::H1)
            .unwrap();
        let params = strategy::Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nsma_period = 3\nband_pct = \"0.01\"\nquote_amount = \"100\"\nfee = \"0\"\nslippage_bps = \"0\"\n",
        )
        .unwrap();
        let s = strategy::build("sma_trend", &params).unwrap();
        let lines = overlay_lines(s.as_ref(), &id, &all, 2 * HOUR, 6 * HOUR, 3).unwrap();
        let get = |name: &str| -> Vec<(i64, String)> {
            lines
                .iter()
                .find(|l| l.name == name)
                .unwrap()
                .points
                .iter()
                .map(|(t, v)| (t / HOUR, v.clone()))
                .collect()
        };
        let want = |xs: [&str; 4]| -> Vec<(i64, String)> {
            xs.iter()
                .enumerate()
                .map(|(i, x)| (i as i64 + 2, (*x).to_owned()))
                .collect()
        };
        assert_eq!(get("sma"), want(["102", "104", "106", "108"]));
        assert_eq!(get("upper"), want(["103.02", "105.04", "107.06", "109.08"]));
        assert_eq!(get("lower"), want(["100.98", "102.96", "104.94", "106.92"]));
        assert!(lines.iter().all(|l| l.instrument == "binance:BTCUSDT"));
        // From the first bar: no value until 3 closes exist.
        let from0 = overlay_lines(s.as_ref(), &id, &all, 0, 6 * HOUR, 3).unwrap();
        assert_eq!(from0[0].points.first().map(|p| p.0), Some(2 * HOUR));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// donchian_breakout's channel (2 bars before the current): highs are
    /// close + 1, lows close − 1 for closes 10 30 20 40 50 → at 2 h
    /// (bars 0, 1) high 31 low 9; 3 h (1, 2) 31 / 19; 4 h (2, 3) 41 / 19.
    #[test]
    fn the_channel_line_excludes_the_current_bar() {
        let dir = temp("overlay-donchian");
        let closes: Vec<_> = [10, 30, 20, 40, 50]
            .iter()
            .map(|c| rust_decimal::Decimal::from(*c))
            .collect();
        write_series(&dir, &closes);
        let id: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        let all = backtest::DataDir::new(dir.clone())
            .read_klines(&id, Interval::H1)
            .unwrap();
        let params = strategy::Params::from_toml(
            "coin = \"binance:BTCUSDT\"\nchannel_period = 2\nquote_amount = \"100\"\nfee = \"0\"\nslippage_bps = \"0\"\n",
        )
        .unwrap();
        let s = strategy::build("donchian_breakout", &params).unwrap();
        let lines = overlay_lines(s.as_ref(), &id, &all, 0, 5 * HOUR, 500).unwrap();
        let pts = |name: &str| -> Vec<(i64, String)> {
            lines
                .iter()
                .find(|l| l.name == name)
                .unwrap()
                .points
                .iter()
                .map(|(t, v)| (t / HOUR, v.clone()))
                .collect()
        };
        let p = |v: [(i64, &str); 3]| {
            v.iter()
                .map(|(t, x)| (*t, (*x).to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(pts("high"), p([(2, "31"), (3, "31"), (4, "41")]));
        assert_eq!(pts("low"), p([(2, "9"), (3, "19"), (4, "19")]));
        // A strategy without lines draws none.
        let dca = strategy::build(
            "dca",
            &strategy::Params::from_toml("coin = \"binance:BTCUSDT\"\nquote_amount = \"10\"\nevery = \"hour\"\nfee = \"0\"\nslippage_bps = \"0\"\n").unwrap(),
        )
        .unwrap();
        assert_eq!(
            overlay_lines(dca.as_ref(), &id, &all, 0, 5 * HOUR, 500),
            Some(vec![])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The page loads the library from this server at the vendored
    /// version's path, asks the chart's route, and shows TradingView's
    /// attribution notice with its link (the library's license).
    #[test]
    fn the_page_loads_the_vendored_chart_and_credits_it() {
        let page = crate::console::PAGE;
        assert!(page.contains(&format!(
            "<script src=\"{}\"></script>",
            api::vendor::SCRIPT_PATH
        )));
        assert!(
            !page.contains("<script src=\"http"),
            "no third-party script"
        );
        assert!(page.contains("/api/bars?"));
        assert!(page.contains("attributionLogo: true"));
        assert!(page.contains("Copyright (с) 2025 TradingView, Inc."));
        assert!(page.contains("https://www.tradingview.com/"));
        assert!(api::vendor::NOTICE.contains("Copyright (с) 2025 TradingView, Inc."));
    }

    /// The full-window chart: same library and notice, the console's
    /// read-only routes only (no other write than a backtest run), dark
    /// unless the browser chose light, and the console links to it.
    #[test]
    fn the_full_chart_page_uses_the_same_routes_and_credits_the_library() {
        let page = TERMINAL;
        assert!(page.contains(&format!(
            "<script src=\"{}\"></script>",
            api::vendor::SCRIPT_PATH
        )));
        assert!(
            !page.contains("<script src=\"http"),
            "no third-party script"
        );
        assert!(page.contains("attributionLogo: true"));
        assert!(page.contains("Copyright (с) 2025 TradingView, Inc."));
        for route in [
            "/api/catalog",
            "/api/bars?",
            "/api/backtest",
            "/api/examples/",
        ] {
            assert!(page.contains(route), "{route}");
        }
        let posts = page.matches("method: \"POST\"").count();
        assert_eq!(posts, 1, "only the backtest is posted");
        assert!(!page.contains("method: \"PUT\"") && !page.contains("DELETE"));
        assert!(page.contains("color-scheme: dark") && page.contains("\"trade-bot-theme\""));
        assert!(crate::console::PAGE.contains("href=\"/chart\""));
    }

    /// `/chart` is served, behind the same Host / Origin guard.
    #[tokio::test]
    async fn the_full_chart_is_served_behind_the_guard() {
        let dir = temp("chart-page");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut c = console_at_data(&dir);
        c.hosts = Arc::new(vec![format!("127.0.0.1:{}", addr.port())]);
        tokio::spawn(async move { axum::serve(listener, crate::console::router(c)).await });
        let http = reqwest::Client::new();
        let url = format!("http://{addr}/chart");
        let own = http.get(&url).send().await.unwrap();
        assert_eq!(own.status().as_u16(), 200);
        assert!(own.text().await.unwrap().contains("id=\"chart\""));
        let rebound = http
            .get(&url)
            .header("host", "evil.example:80")
            .send()
            .await
            .unwrap();
        assert_eq!(rebound.status().as_u16(), 403);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
