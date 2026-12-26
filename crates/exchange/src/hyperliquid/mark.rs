//! Hyperliquid mark-price bars for paper runs, built from live samples.
//!
//! Hyperliquid liquidates on its mark price ("Liquidations use the mark
//! price, which combines external CEX prices with Hyperliquid's book
//! state", docs "Liquidations", read 2026-12-26): the median of oracle +
//! 150 s EMA of (mid − oracle), the median of best bid / ask / last trade,
//! and a weighted median of five CEX perp mids, "updated approximately once
//! every 3 seconds" with the oracle (docs "Robust price indices"). It
//! publishes no mark history and no mark candles, so a backtest can only
//! check liquidation on the trade bar. A live run can watch the mark:
//!
//! [`MarkSampler`] holds one WebSocket on [`WS_URL`] subscribed to
//! `activeAssetCtx` for every coin of the run and records each pushed
//! `markPx` with the local time it arrived. Asked for the mark bar of a
//! closed trade bar (by [`crate::binance::usdm_paper::MarkWatch`], which
//! delivers it as `MarketEvent::Mark` just before the trade bar, as on
//! Binance USDⓈ-M paper), it builds the bar of the mark as a step function
//! over [open, close]: open = the last sample at or before the bar's open
//! (the mark in force then), high / low = extremes of that and every
//! sample inside the bar, close = the last sample at or before the close;
//! volume 0.
//!
//! A bar is built only when the sampler watched all of it: the current
//! connection's first sample of the coin at or before the open, and no gap
//! longer than [`MAX_GAP`] between the sample in force at the open, those
//! inside, and the first after the close (or the time of asking, if none
//! came yet). A bar the sampler saw only part of (the run's first bar, a
//! reconnect or a quiet coin inside it) is `None`: `MarkWatch` warns and
//! the broker checks that bar on its trade range. A partial mark bar would
//! replace the trade range with fewer prices than either.
//!
//! Sampling period, measured 2026-12-26 (BTC and ETH, 60 s, keyless):
//! Hyperliquid pushes `activeAssetCtx` about once a second per coin
//! whether or not anything changed (gaps 0.36 / 1.03 / 1.31 s min / median
//! / max), and the mark changed on 15 and 13 of 59 pushes, about every 4 s
//! (docs: ~3 s). So each mark value normally lives across several pushes
//! and every one is seen; a value that lived shorter than a push gap would
//! be missed.
//!
//! Bias, stated: the broker sees only the mark values pushed to us. One
//! Hyperliquid published that never reached us (between two pushes,
//! coalesced, dropped) is missing from high / low, so the sampled range can
//! only be narrower than the venue's: paper may miss a liquidation the
//! venue makes on a mark that lasted under a push gap (optimistic), never
//! the other way. Samples are stamped by the local clock on arrival
//! (latency, clock skew: keep the clock synced), so a value pushed just
//! after a boundary can land in the neighbouring bar.
//!
//! Cost: no REST weight; one connection and one subscription per coin of
//! the 10 connections / 1000 subscriptions Hyperliquid allows per IP, plus
//! a `{"method":"ping"}` every [`PING_EVERY`] (the server closes a
//! connection it has sent nothing to for 60 s). A connection silent for
//! [`crate::binance::ws::SILENT_AFTER`] is presumed dead and replaced
//! (backoff 1 s doubling to 60 s); a drop is a warning once per streak.

use crate::ExchangeError;
use crate::binance::usdm_paper::MarkSource;
use crate::streak::FailureStreak;
use async_trait::async_trait;
use bot_core::{
    Candle, CandleSpec, InstrumentId, Interval, Notional, Price, Qty, Symbol, Timestamp,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

/// Hyperliquid's WebSocket (mainnet).
pub const WS_URL: &str = "wss://api.hyperliquid.xyz/ws";
/// How often the sampler pings, whatever the traffic (the server drops a
/// connection it has heard nothing from for 60 s).
pub const PING_EVERY: Duration = Duration::from_secs(30);
/// Most samples kept per coin between two bars asked for (a day of 1 s
/// pushes): older ones are dropped first. A coin's samples are trimmed to
/// the newest bar on every ask.
const MAX_SAMPLES: usize = 86_400;
/// Longest wait between two samples of a coin inside a bar for the bar to
/// count as watched: about ten push periods (pushes come every ~1 s).
pub const MAX_GAP: Duration = Duration::from_secs(10);

/// The marks seen per coin, and since when the current subscription has
/// been unbroken. Pure: the socket task feeds it, [`MarkSampler`] reads it.
#[derive(Debug, Default)]
pub struct Marks {
    coins: HashMap<Symbol, CoinMarks>,
}

#[derive(Debug, Default)]
struct CoinMarks {
    /// Arrival time of the first sample on the current connection; `None`
    /// while disconnected (and before the first sample).
    since: Option<i64>,
    /// (arrival ms, mark), oldest first.
    samples: VecDeque<(i64, Price)>,
}

impl Marks {
    /// Records `px` as `symbol`'s mark from `at_ms` (local arrival time).
    /// Samples arrive in time order; one older than the newest kept is
    /// dropped.
    pub fn record(&mut self, symbol: &Symbol, at_ms: i64, px: Price) {
        let c = self.coins.entry(symbol.clone()).or_default();
        if c.samples.back().is_some_and(|(t, _)| *t > at_ms) {
            return;
        }
        c.since.get_or_insert(at_ms);
        c.samples.push_back((at_ms, px));
        while c.samples.len() > MAX_SAMPLES {
            c.samples.pop_front();
        }
    }

    /// The connection dropped: no coin's coverage reaches back past the
    /// next sample any more.
    pub fn broken(&mut self) {
        for c in self.coins.values_mut() {
            c.since = None;
        }
    }

    /// `instrument`'s mark bar opening at `open` (closing at open +
    /// interval − 1 ms), asked at `now_ms`; `None` unless the sampler
    /// watched all of it (module docs). Trims samples older than the one
    /// in force at `open`.
    pub fn bar(
        &mut self,
        instrument: &InstrumentId,
        interval: Interval,
        open: Timestamp,
        now_ms: i64,
    ) -> Result<Option<Candle>, ExchangeError> {
        let Some(c) = self.coins.get_mut(instrument.symbol()) else {
            return Ok(None);
        };
        let (o, cl) = (
            open.as_millis(),
            open.as_millis() + interval.as_millis() - 1,
        );
        if c.since.is_none_or(|s| s > o) {
            return Ok(None);
        }
        // The sample in force at the open: the newest at or before it
        // (exists: the connection's first sample is at or before it).
        let Some(first) = c.samples.iter().rposition(|(t, _)| *t <= o) else {
            return Ok(None);
        };
        c.samples.drain(..first);
        let max_gap = i64::try_from(MAX_GAP.as_millis()).unwrap_or(i64::MAX);
        let after = c
            .samples
            .iter()
            .find(|(t, _)| *t > cl)
            .map_or(now_ms, |s| s.0);
        if after <= cl {
            return Ok(None); // not over yet
        }
        let times = c
            .samples
            .iter()
            .map(|(t, _)| *t)
            .take_while(|t| *t <= cl)
            .chain(std::iter::once(after));
        let mut prev = None;
        for t in times {
            if prev.is_some_and(|p| t - p > max_gap) {
                return Ok(None);
            }
            prev = Some(t);
        }
        let mut inside = c
            .samples
            .iter()
            .take_while(|(t, _)| *t <= cl)
            .map(|(_, p)| *p);
        let Some(start) = inside.next() else {
            return Ok(None);
        };
        let (mut high, mut low, mut close) = (start, start, start);
        for p in inside {
            high = high.max(p);
            low = low.min(p);
            close = p;
        }
        Candle::new(CandleSpec {
            instrument: instrument.clone(),
            interval,
            open_time: open,
            close_time: Timestamp::from_millis(cl),
            open: start,
            high,
            low,
            close,
            volume: Qty::new(rust_decimal::Decimal::ZERO),
            quote_volume: Notional::new(rust_decimal::Decimal::ZERO),
        })
        .map(Some)
        .map_err(|e| ExchangeError::Decode(e.to_string()))
    }
}

/// One frame of the socket, as far as the sampler cares.
#[derive(Debug, PartialEq)]
pub enum Frame {
    /// `activeAssetCtx`: `coin`'s mark now.
    Mark { coin: String, mark: Price },
    /// Hyperliquid refused something (`channel` `error`): the text.
    Error(String),
    /// Anything else (`subscriptionResponse`, `pong`, other channels).
    Other,
}

#[derive(Deserialize)]
struct Envelope {
    channel: String,
    #[serde(default)]
    data: serde_json::Value,
}

#[derive(Deserialize)]
struct ActiveAssetCtx {
    coin: String,
    ctx: Ctx,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ctx {
    mark_px: String,
}

/// Reads one text frame. A malformed `activeAssetCtx` (no coin, mark not
/// a positive decimal string) is an error: the shape changed.
pub fn parse_frame(text: &str) -> Result<Frame, ExchangeError> {
    let bad = |e: &dyn std::fmt::Display| ExchangeError::Decode(format!("Hyperliquid ws: {e}"));
    let env: Envelope = serde_json::from_str(text).map_err(|e| bad(&e))?;
    match env.channel.as_str() {
        "activeAssetCtx" => {
            let a: ActiveAssetCtx = serde_json::from_value(env.data).map_err(|e| bad(&e))?;
            let mark: Price = a.ctx.mark_px.parse().map_err(|e| bad(&e))?;
            if mark.get() <= rust_decimal::Decimal::ZERO {
                return Err(bad(&format!("{} markPx {}", a.coin, a.ctx.mark_px)));
            }
            Ok(Frame::Mark { coin: a.coin, mark })
        }
        "error" => Ok(Frame::Error(env.data.to_string())),
        _ => Ok(Frame::Other),
    }
}

/// Samples the mark of each coin over a WebSocket in a background task
/// (module docs) and answers [`MarkSource`] from the samples. Dropping it
/// stops the task.
pub struct MarkSampler {
    marks: Arc<Mutex<Marks>>,
    task: JoinHandle<()>,
}

impl MarkSampler {
    /// Connects to `url` (normally [`WS_URL`]) and subscribes to
    /// `activeAssetCtx` of each (our symbol, Hyperliquid's coin) pair.
    /// Returns at once; the connection is made (and remade) in the task.
    pub fn start(url: &str, coins: Vec<(Symbol, String)>) -> Self {
        let marks = Arc::new(Mutex::new(Marks::default()));
        let task = tokio::spawn(sample(url.to_owned(), coins, marks.clone()));
        Self { marks, task }
    }
}

impl Drop for MarkSampler {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait]
impl MarkSource for MarkSampler {
    async fn bar(
        &self,
        symbol: &Symbol,
        interval: Interval,
        open: Timestamp,
    ) -> Result<Option<Candle>, ExchangeError> {
        let id = InstrumentId::new(
            bot_core::VenueId::new(super::VENUE).unwrap_or_else(|_| unreachable!("valid venue id")),
            symbol.clone(),
        );
        self.marks
            .lock()
            .map_err(|_| ExchangeError::Feed("mark samples poisoned".into()))?
            .bar(&id, interval, open, super::public::now_ms())
    }
}

/// The socket loop: connect, subscribe, record; on any failure mark every
/// coin broken, wait (1 s doubling to 60 s) and start over.
async fn sample(url: String, coins: Vec<(Symbol, String)>, marks: Arc<Mutex<Marks>>) {
    let by_coin: HashMap<String, Symbol> =
        coins.iter().map(|(s, c)| (c.clone(), s.clone())).collect();
    let mut streak = FailureStreak::default();
    let mut backoff = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let err = session(&url, &coins, &by_coin, &marks, &mut streak).await;
        if let Ok(mut m) = marks.lock() {
            m.broken();
        }
        // A connection that lived a while resets the backoff.
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        if streak.fail() {
            tracing::warn!(error = %err, "Hyperliquid mark stream lost; reconnecting (liquidation on trade bars until a full bar is seen)");
        } else {
            tracing::debug!(error = %err, "Hyperliquid mark stream still down");
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// One connection, until it fails (the error says why).
async fn session(
    url: &str,
    coins: &[(Symbol, String)],
    by_coin: &HashMap<String, Symbol>,
    marks: &Arc<Mutex<Marks>>,
    streak: &mut FailureStreak,
) -> ExchangeError {
    let feed = |e: tokio_tungstenite::tungstenite::Error| ExchangeError::Feed(e.to_string());
    let (mut socket, _) = match tokio_tungstenite::connect_async(url).await {
        Ok(s) => s,
        Err(e) => return feed(e),
    };
    for (_, coin) in coins {
        let sub = json!({
            "method": "subscribe",
            "subscription": { "type": "activeAssetCtx", "coin": coin },
        });
        if let Err(e) = socket.send(Message::Text(sub.to_string().into())).await {
            return feed(e);
        }
    }
    let silent_after = crate::binance::ws::SILENT_AFTER;
    let mut heard = Instant::now();
    let mut pinged = Instant::now();
    let mut warned_error = false;
    loop {
        let wake = (heard + silent_after).min(pinged + PING_EVERY);
        let msg = match tokio::time::timeout_at(wake, socket.next()).await {
            Err(_) if Instant::now() >= heard + silent_after => {
                return ExchangeError::Feed(format!(
                    "silent for {}s; connection presumed dead",
                    silent_after.as_secs()
                ));
            }
            Err(_) => {
                let ping = json!({ "method": "ping" }).to_string();
                if let Err(e) = socket.send(Message::Text(ping.into())).await {
                    return feed(e);
                }
                pinged = Instant::now();
                continue;
            }
            Ok(None) => return ExchangeError::Feed("websocket closed".into()),
            Ok(Some(Err(e))) => return feed(e),
            Ok(Some(Ok(m))) => m,
        };
        heard = Instant::now();
        let Message::Text(text) = msg else {
            if let Message::Close(f) = msg {
                return ExchangeError::Feed(format!("closed by server: {f:?}"));
            }
            continue;
        };
        match parse_frame(&text) {
            Ok(Frame::Mark { coin, mark }) => {
                let Some(symbol) = by_coin.get(&coin) else {
                    continue;
                };
                if let Some(n) = streak.ok() {
                    tracing::info!(drops = n, "Hyperliquid mark stream back");
                }
                let now = super::public::now_ms();
                if let Ok(mut m) = marks.lock() {
                    m.record(symbol, now, mark);
                }
            }
            Ok(Frame::Error(e)) => {
                if !warned_error {
                    warned_error = true;
                    tracing::warn!(error = %e, "Hyperliquid refused a mark subscription");
                }
            }
            Ok(Frame::Other) => {}
            Err(e) => return e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MarketData;
    use crate::binance::usdm_paper::MarkWatch;
    use bot_core::MarketEvent;
    use rust_decimal_macros::dec;

    const M: i64 = 60_000;

    fn btc() -> InstrumentId {
        "hyperliquid:BTC".parse().unwrap()
    }

    fn px(p: &str) -> Price {
        p.parse().unwrap()
    }

    fn marks(samples: &[(i64, &str)]) -> Marks {
        let mut m = Marks::default();
        for (t, p) in samples {
            m.record(btc().symbol(), *t, px(p));
        }
        m
    }

    fn mark_bar(open: i64, o: &str, h: &str, l: &str, c: &str) -> Candle {
        Candle::new(CandleSpec {
            instrument: btc(),
            interval: Interval::M1,
            open_time: Timestamp::from_millis(open),
            close_time: Timestamp::from_millis(open + M - 1),
            open: px(o),
            high: px(h),
            low: px(l),
            close: px(c),
            volume: Qty::new(dec!(0)),
            quote_volume: Notional::new(dec!(0)),
        })
        .unwrap()
    }

    /// The bar 60,000..119,999: in force at the open is 101 (59,000; the
    /// 55,000 sample is older); inside 99, 104, 101, 102, 98, 103 and 100.5
    /// at 119,999 (the close itself counts); 200 at 120,500 belongs to the
    /// next bar. Open 101, high 104, low 98, close 100.5. The next bar then
    /// opens at 100.5 (in force at 120,000) and holds 200.
    #[test]
    fn builds_the_step_function_bar_of_the_samples() {
        let mut m = marks(&[
            (55_000, "100"),
            (59_000, "101"),
            (61_000, "99"),
            (70_000, "104"),
            (80_000, "101"),
            (90_000, "102"),
            (100_000, "98"),
            (110_000, "103"),
            (119_999, "100.5"),
            (120_500, "200"),
        ]);
        let got = m
            .bar(&btc(), Interval::M1, Timestamp::from_millis(M), 123_000)
            .unwrap();
        assert_eq!(got, Some(mark_bar(M, "101", "104", "98", "100.5")));
        for t in (130_000..=180_000).step_by(10_000) {
            m.record(btc().symbol(), t, px("150"));
        }
        let next = m
            .bar(&btc(), Interval::M1, Timestamp::from_millis(2 * M), 183_000)
            .unwrap();
        assert_eq!(next, Some(mark_bar(2 * M, "100.5", "200", "100.5", "150")));
    }

    /// Not watched whole → `None`: the first sample came after the open
    /// (the run's first bar); a gap of 14 s inside; nothing since the last
    /// sample 11 s before asking; asked before the close; another coin.
    #[test]
    fn a_bar_not_watched_whole_has_no_mark() {
        let open = Timestamp::from_millis(M);
        let late = marks(&[(65_000, "1"), (75_000, "1"), (85_000, "1")]);
        let mut late = late;
        assert_eq!(late.bar(&btc(), Interval::M1, open, 121_000).unwrap(), None);

        let mut gap = marks(&[(59_000, "1"), (61_000, "1"), (75_000, "1")]);
        assert_eq!(gap.bar(&btc(), Interval::M1, open, 121_000).unwrap(), None);

        let every = |to| {
            let s: Vec<(i64, &str)> = (50_000..=to).step_by(5_000).map(|t| (t, "1")).collect();
            marks(&s)
        };
        // Last sample 115,000; asked at 126,000: 11 s without a push.
        assert_eq!(
            every(115_000)
                .bar(&btc(), Interval::M1, open, 126_000)
                .unwrap(),
            None
        );
        // Same samples asked at 124,000: 9 s, watched.
        assert_eq!(
            every(115_000)
                .bar(&btc(), Interval::M1, open, 124_000)
                .unwrap(),
            Some(mark_bar(M, "1", "1", "1", "1"))
        );
        // Asked before the bar closed.
        assert_eq!(
            every(115_000)
                .bar(&btc(), Interval::M1, open, 116_000)
                .unwrap(),
            None
        );
        let eth: InstrumentId = "hyperliquid:ETH".parse().unwrap();
        assert_eq!(
            every(130_000)
                .bar(&eth, Interval::M1, open, 131_000)
                .unwrap(),
            None
        );
    }

    /// A drop at 85,000 and a reconnect at 87,000 (a 2 s gap, under
    /// `MAX_GAP`) still loses the bar it fell in; the next bar, watched
    /// from the reconnect, has its mark.
    #[test]
    fn a_reconnect_loses_the_bar_it_fell_in() {
        let mut m = marks(&[
            (50_000, "1"),
            (55_000, "1"),
            (60_000, "1"),
            (80_000 - 1, "1"),
        ]);
        m.broken();
        for t in (87_000..=185_000).step_by(2_000) {
            m.record(btc().symbol(), t, px("2"));
        }
        assert_eq!(
            m.bar(&btc(), Interval::M1, Timestamp::from_millis(M), 190_000)
                .unwrap(),
            None
        );
        assert_eq!(
            m.bar(&btc(), Interval::M1, Timestamp::from_millis(2 * M), 190_000)
                .unwrap(),
            Some(mark_bar(2 * M, "2", "2", "2", "2"))
        );
    }

    /// The frame captured 2026-12-26; the subscription ack, a pong, an
    /// error; a mark that isn't a positive number is a decode error.
    #[test]
    fn reads_active_asset_ctx_frames() {
        let live = r#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{"funding":"0.0000057649","openInterest":"48524.6516","prevDayPx":"49668.0","dayNtlVlm":"3132724623.0556316376","premium":"-0.0005104124","oraclePx":"48980.0","markPx":"48954.0","midPx":"48954.5","impactPxs":["48954.0","48955.0"],"dayBaseVlm":"63006.93835"}}}"#;
        assert_eq!(
            parse_frame(live).unwrap(),
            Frame::Mark {
                coin: "BTC".into(),
                mark: px("48954.0")
            }
        );
        let ack = r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":"BTC"}}}"#;
        assert_eq!(parse_frame(ack).unwrap(), Frame::Other);
        assert_eq!(parse_frame(r#"{"channel":"pong"}"#).unwrap(), Frame::Other);
        assert_eq!(
            parse_frame(r#"{"channel":"error","data":"Invalid subscription"}"#).unwrap(),
            Frame::Error("\"Invalid subscription\"".into())
        );
        let zero = r#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{"markPx":"0"}}}"#;
        assert!(parse_frame(zero).is_err());
        let missing = r#"{"channel":"activeAssetCtx","data":{"coin":"BTC","ctx":{}}}"#;
        assert!(parse_frame(missing).is_err());
    }

    /// Samples answered at a fixed "now", for `MarkWatch`.
    struct Fixed(Mutex<Marks>, i64);

    #[async_trait]
    impl MarkSource for Fixed {
        async fn bar(
            &self,
            _: &Symbol,
            interval: Interval,
            open: Timestamp,
        ) -> Result<Option<Candle>, ExchangeError> {
            self.0.lock().unwrap().bar(&btc(), interval, open, self.1)
        }
    }

    struct Feed(VecDeque<MarketEvent>);

    #[async_trait]
    impl MarketData for Feed {
        async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
            Ok(self.0.pop_front())
        }
    }

    fn trade(open: i64, p: &str) -> Candle {
        let mut c = (*mark_bar(open, p, p, p, p)).clone();
        c.volume = Qty::new(dec!(1));
        c.quote_volume = Notional::new(px(p).get());
        Candle::new(c).unwrap()
    }

    /// Sampling started at 65,000, inside bar 1 (60,000..): bar 1 passes
    /// alone (trade-bar fallback), bar 2 (120,000..) is preceded by its
    /// mark bar (open 50 in force at 120,000, high 51, low 49, close 50.5),
    /// a backfilled bar gets none.
    #[tokio::test]
    async fn mark_watch_puts_the_sampled_bar_before_its_trade_bar() {
        let mut m = Marks::default();
        let mut t = 65_000;
        while t <= 183_000 {
            let v = if t <= 120_000 {
                "50"
            } else if t <= 150_000 {
                "51"
            } else if t <= 170_000 {
                "49"
            } else {
                "50.5"
            };
            m.record(btc().symbol(), t, px(v));
            t += 3_000;
        }
        let feed = Feed(VecDeque::from([
            MarketEvent::Backfill(trade(0, "48")),
            MarketEvent::Candle(trade(M, "50")),
            MarketEvent::Candle(trade(2 * M, "50.2")),
        ]));
        let mut w = MarkWatch::new(Box::new(feed), Box::new(Fixed(Mutex::new(m), 183_000)));
        let mut out = Vec::new();
        while let Some(e) = w.next().await.unwrap() {
            out.push(e);
        }
        assert_eq!(
            out,
            vec![
                MarketEvent::Backfill(trade(0, "48")),
                MarketEvent::Candle(trade(M, "50")),
                MarketEvent::Mark(mark_bar(2 * M, "50", "51", "49", "50.5")),
                MarketEvent::Candle(trade(2 * M, "50.2")),
            ]
        );
    }

    /// Keyless probe: raw frames for 60 s, BTC and ETH, with the gap
    /// between pushes per coin. `cargo test -p exchange live_mark_pushes
    /// -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "network"]
    async fn live_mark_pushes() {
        let (mut socket, _) = tokio_tungstenite::connect_async(WS_URL).await.unwrap();
        for coin in ["BTC", "ETH"] {
            let sub =
                json!({"method":"subscribe","subscription":{"type":"activeAssetCtx","coin":coin}});
            socket
                .send(Message::Text(sub.to_string().into()))
                .await
                .unwrap();
        }
        let end = Instant::now() + Duration::from_secs(60);
        let mut last: HashMap<String, (i64, Price)> = HashMap::new();
        let mut gaps: HashMap<String, Vec<i64>> = HashMap::new();
        let mut same: HashMap<String, usize> = HashMap::new();
        let mut first = true;
        while let Ok(Some(Ok(m))) = tokio::time::timeout_at(end, socket.next()).await {
            let Message::Text(t) = m else { continue };
            if first || t.len() < 200 {
                println!("{t}");
            }
            if let Ok(Frame::Mark { coin, mark }) = parse_frame(&t) {
                if first {
                    first = false;
                }
                let now = super::super::public::now_ms();
                if let Some((p, px)) = last.insert(coin.clone(), (now, mark)) {
                    gaps.entry(coin.clone()).or_default().push(now - p);
                    if px == mark {
                        *same.entry(coin).or_default() += 1;
                    }
                }
            }
        }
        for (c, g) in &gaps {
            let mut s = g.clone();
            s.sort_unstable();
            println!(
                "{c}: {} pushes, gap min {} median {} max {} ms, unchanged mark {}",
                g.len() + 1,
                s[0],
                s[s.len() / 2],
                s[s.len() - 1],
                same.get(c).copied().unwrap_or(0)
            );
        }
    }
}
