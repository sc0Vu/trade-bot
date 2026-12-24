//! Live Bybit candle feed over its public spot WebSocket, and the REST
//! backfill source, for [`crate::binance::feed::ReconnectingFeed`].
//!
//! Bybit pushes the forming bar every 1–60 s on `kline.<interval>.<symbol>`
//! topics; a push whose bar has `confirm` true is the closed bar, and only
//! those become `MarketEvent::Candle` (invariants 2 and 3). Bybit asks the
//! client to send `{"op":"ping"}` every 20 s (answered with a `pong`
//! acknowledgement) and cuts a connection after 10 minutes without ping or
//! data (docs, "Connect", read 2026-12-24), so the stream pings every
//! [`PING_EVERY`].

use super::public::{BybitPublicClient, candle, interval_code};
use crate::binance::feed::{Connector, KlineSource};
use crate::binance::ws::stale_after;
use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{Candle, InstrumentId, Interval, MarketEvent, Timestamp};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// How often the stream sends `{"op":"ping"}` (Bybit recommends 20 s).
pub const PING_EVERY: Duration = Duration::from_secs(20);
/// Topics per subscribe request: spot takes at most 10 args in one
/// (docs).
const ARGS_PER_SUBSCRIBE: usize = 10;

/// Closed-candle feed for a set of Bybit pairs at one interval. A dropped
/// or stalled socket is an error ([`stale_after`], as on Binance), for the
/// reconnecting wrapper to handle.
pub struct BybitKlineStream {
    socket: Socket,
    /// Topic (`kline.1.BTCUSDT`) → our id.
    by_topic: HashMap<String, InstrumentId>,
    interval: Interval,
    stale_after: Duration,
    deadline: Instant,
    ping_every: Duration,
    /// When the last frame (of any kind, a pong included) arrived;
    /// nothing for [`crate::binance::ws::SILENT_AFTER`] = a dead
    /// connection (Bybit answers each ping).
    heard: Instant,
    /// When the last ping went out.
    pinged: Instant,
    silent_after: Duration,
}

impl BybitKlineStream {
    /// Connects to `url` (normally [`super::WS_URL`]) and subscribes to
    /// the candles of `pairs` (our id, Bybit symbol) at `interval`, ten
    /// topics per request; a refused subscription arrives as an error from
    /// [`MarketData::next`].
    pub async fn connect(
        url: &str,
        pairs: &[(InstrumentId, String)],
        interval: Interval,
    ) -> Result<Self, ExchangeError> {
        Self::connect_with(url, pairs, interval, PING_EVERY).await
    }

    async fn connect_with(
        url: &str,
        pairs: &[(InstrumentId, String)],
        interval: Interval,
        ping_every: Duration,
    ) -> Result<Self, ExchangeError> {
        let code = interval_code(interval)?;
        let feed = |e: tokio_tungstenite::tungstenite::Error| ExchangeError::Feed(e.to_string());
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.map_err(feed)?;
        let topics: Vec<String> = pairs
            .iter()
            .map(|(_, sym)| format!("kline.{code}.{sym}"))
            .collect();
        let by_topic: HashMap<String, InstrumentId> = topics
            .iter()
            .cloned()
            .zip(pairs.iter().map(|(id, _)| id.clone()))
            .collect();
        for (n, chunk) in topics.chunks(ARGS_PER_SUBSCRIBE).enumerate() {
            let sub = json!({ "req_id": format!("candles-{n}"), "op": "subscribe", "args": chunk });
            socket
                .send(Message::Text(sub.to_string().into()))
                .await
                .map_err(feed)?;
        }
        let stale = stale_after(interval);
        let now = Instant::now();
        Ok(Self {
            socket,
            by_topic,
            interval,
            stale_after: stale,
            deadline: now + stale,
            ping_every,
            heard: now,
            pinged: now,
            silent_after: crate::binance::ws::SILENT_AFTER,
        })
    }
}

#[async_trait]
impl MarketData for BybitKlineStream {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        loop {
            let silent_at = self.heard + self.silent_after;
            let ping_at = self.pinged + self.ping_every;
            let wake = self.deadline.min(ping_at).min(silent_at);
            let msg = match tokio::time::timeout_at(wake, self.socket.next()).await {
                Err(_) if Instant::now() >= self.deadline => {
                    return Err(ExchangeError::Feed(format!(
                        "no closed candle for {}s; feed stalled",
                        self.stale_after.as_secs()
                    )));
                }
                Err(_) if Instant::now() >= silent_at => {
                    return Err(ExchangeError::Feed(format!(
                        "websocket silent for {}s (no pong either); connection presumed dead",
                        self.silent_after.as_secs()
                    )));
                }
                Err(_) => {
                    self.socket
                        .send(Message::Text(r#"{"op":"ping"}"#.into()))
                        .await
                        .map_err(|e| ExchangeError::Feed(e.to_string()))?;
                    self.pinged = Instant::now();
                    continue;
                }
                Ok(None) => return Err(ExchangeError::Feed("websocket closed".into())),
                Ok(Some(m)) => m.map_err(|e| ExchangeError::Feed(e.to_string()))?,
            };
            self.heard = Instant::now();
            match msg {
                Message::Text(text) => {
                    let closed = parse_candle_message(&text, &self.by_topic, self.interval)?;
                    if let Some(c) = closed.into_iter().last() {
                        self.deadline = Instant::now() + self.stale_after;
                        return Ok(Some(MarketEvent::Candle(c)));
                    }
                }
                Message::Close(frame) => {
                    return Err(ExchangeError::Feed(format!(
                        "websocket closed by server: {frame:?}"
                    )));
                }
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }
    }
}

/// Parses one Bybit WebSocket message into the closed candles it carries
/// (none for forming-bar pushes, pongs and subscription acks). Errors on a
/// refused operation (`success` false), a topic not subscribed, or a
/// malformed bar. Quote volume is `turnover`, exact.
pub(crate) fn parse_candle_message(
    text: &str,
    by_topic: &HashMap<String, InstrumentId>,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    #[derive(serde::Deserialize)]
    struct Bar {
        start: i64,
        open: String,
        high: String,
        low: String,
        close: String,
        volume: String,
        turnover: String,
        confirm: bool,
    }
    #[derive(serde::Deserialize)]
    struct Msg {
        success: Option<bool>,
        ret_msg: Option<String>,
        op: Option<String>,
        topic: Option<String>,
        data: Option<Vec<Bar>>,
    }
    let m: Msg = serde_json::from_str(text)
        .map_err(|e| ExchangeError::Decode(format!("Bybit message: {e}: {text}")))?;
    if m.success == Some(false) {
        return Err(ExchangeError::Feed(format!(
            "Bybit refused {}: {}",
            m.op.unwrap_or_default(),
            m.ret_msg.unwrap_or_default()
        )));
    }
    let (Some(topic), Some(bars)) = (m.topic, m.data) else {
        // Acks (`subscribe`), pongs: nothing to emit.
        return Ok(Vec::new());
    };
    let id = by_topic
        .get(&topic)
        .ok_or_else(|| ExchangeError::Decode(format!("Bybit pushed {topic}, not subscribed")))?;
    let mut out = Vec::new();
    for b in bars.iter().filter(|b| b.confirm) {
        out.push(candle(
            id,
            interval,
            b.start,
            [&b.open, &b.high, &b.low, &b.close, &b.volume, &b.turnover],
        )?);
    }
    out.sort_by_key(|c| c.open_time);
    Ok(out)
}

/// [`Connector`] for Bybit's candle WebSocket: checks each id is a listed
/// pair through `client` (cached), then subscribes.
pub struct BybitWsConnector {
    pub url: String,
    pub ids: Vec<InstrumentId>,
    pub interval: Interval,
    pub client: std::sync::Arc<BybitPublicClient>,
}

#[async_trait]
impl Connector for BybitWsConnector {
    async fn connect(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let mut pairs = Vec::with_capacity(self.ids.len());
        for id in &self.ids {
            let m = self.client.market(id.symbol()).await?;
            pairs.push((id.clone(), m.instrument.id.symbol().as_str().to_owned()));
        }
        Ok(Box::new(
            BybitKlineStream::connect(&self.url, &pairs, self.interval).await?,
        ))
    }
}

/// [`KlineSource`] over Bybit's REST candles (warm-up and gap backfill).
pub struct BybitRestKlines {
    pub client: std::sync::Arc<BybitPublicClient>,
    pub interval: Interval,
}

#[async_trait]
impl KlineSource for BybitRestKlines {
    async fn recent(
        &self,
        id: &InstrumentId,
        since: Option<Timestamp>,
        max: usize,
    ) -> Result<Vec<Candle>, ExchangeError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let bar = self.interval.as_millis();
        let start = match since {
            Some(t) => t.as_millis() + 1,
            None => now - (max as i64 + 1) * bar,
        };
        // Up to a bar past our clock: the client keeps only bars closed by
        // Bybit's own (reply `time`), so a slow local clock loses none.
        let mut bars = self
            .client
            .klines(
                id.symbol(),
                self.interval,
                Timestamp::from_millis(start),
                Timestamp::from_millis(now + bar),
            )
            .await?;
        bars.retain(|c| since.is_none_or(|s| c.close_time > s));
        let drop = bars.len().saturating_sub(max);
        bars.drain(..drop);
        Ok(bars)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Notional, Price, Qty};
    use rust_decimal_macros::dec;
    use serde_json::Value;
    use tokio::net::TcpListener;

    fn topics() -> HashMap<String, InstrumentId> {
        [(
            "kline.1.BTCUSDT".to_owned(),
            "bybit:BTCUSDT".parse().unwrap(),
        )]
        .into()
    }

    /// A `kline.1.BTCUSDT` push in the shape Bybit sent on 2026-12-24,
    /// `confirm` as given.
    fn push(confirm: bool) -> String {
        format!(
            r#"{{"topic":"kline.1.BTCUSDT","data":[{{"start":1798102500000,"end":1798102559999,"interval":"1","open":"48050.1","close":"48061.3","high":"48070","low":"48044.2","volume":"3.123456","turnover":"150099.87654321","confirm":{confirm},"timestamp":1798102559998}}],"ts":1798102559998,"type":"snapshot"}}"#
        )
    }

    #[test]
    fn only_confirmed_bars_become_candles() {
        let none = parse_candle_message(&push(false), &topics(), Interval::M1).unwrap();
        assert!(none.is_empty());
        let cs = parse_candle_message(&push(true), &topics(), Interval::M1).unwrap();
        let c = &cs[0];
        assert_eq!(c.instrument.to_string(), "bybit:BTCUSDT");
        assert_eq!(c.open_time, Timestamp::from_millis(1_798_102_500_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_798_102_559_999));
        assert_eq!(
            (c.open, c.high, c.low, c.close),
            (
                Price::new(dec!(48050.1)),
                Price::new(dec!(48070)),
                Price::new(dec!(48044.2)),
                Price::new(dec!(48061.3))
            )
        );
        assert_eq!(c.volume, Qty::new(dec!(3.123456)));
        assert_eq!(c.quote_volume, Notional::new(dec!(150099.87654321)));
        for quiet in [
            r#"{"success":true,"ret_msg":"subscribe","conn_id":"d2a1","req_id":"candles-0","op":"subscribe"}"#,
            r#"{"success":true,"ret_msg":"pong","conn_id":"d2a1","op":"ping"}"#,
        ] {
            assert!(
                parse_candle_message(quiet, &topics(), Interval::M1)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn refuses_what_it_did_not_ask_for() {
        let eth = push(true).replace("BTCUSDT", "ETHUSDT");
        assert!(parse_candle_message(&eth, &topics(), Interval::M1).is_err());
        let refused = r#"{"success":false,"ret_msg":"Invalid symbol :[kline.1.NOPEUSDT]","conn_id":"d2a1","req_id":"candles-0","op":"subscribe"}"#;
        let e = parse_candle_message(refused, &topics(), Interval::M1).unwrap_err();
        assert!(e.to_string().contains("NOPEUSDT"), "{e}");
    }

    /// A local server playing Bybit: 12 pairs arrive as two subscribe
    /// requests (10 + 2), the client pings on schedule, then a forming and
    /// a closed bar come.
    #[tokio::test]
    async fn subscribes_in_tens_pings_and_emits_closed_bars() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (open, closed) = (push(false), push(true));
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut args = Vec::new();
            for want in [10, 2] {
                let Some(Ok(Message::Text(sub))) = ws.next().await else {
                    panic!("no subscription");
                };
                let sub: Value = serde_json::from_str(&sub).unwrap();
                assert_eq!(sub["op"], "subscribe");
                let a = sub["args"].as_array().unwrap();
                assert_eq!(a.len(), want);
                args.extend(a.iter().map(|v| v.as_str().unwrap().to_owned()));
            }
            assert_eq!(args[0], "kline.1.BTCUSDT");
            assert_eq!(args[11], "kline.1.C11USDT");
            let mut pings = 0;
            while pings < 2 {
                if let Some(Ok(Message::Text(t))) = ws.next().await {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    assert_eq!(v["op"], "ping");
                    ws.send(Message::Text(
                        r#"{"success":true,"ret_msg":"pong","conn_id":"x","op":"ping"}"#.into(),
                    ))
                    .await
                    .unwrap();
                    pings += 1;
                }
            }
            ws.send(Message::Text(open.into())).await.unwrap();
            ws.send(Message::Text(closed.into())).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut pairs = vec![("bybit:BTCUSDT".parse().unwrap(), "BTCUSDT".to_owned())];
        for i in 1..12 {
            pairs.push((
                format!("bybit:C{i}USDT").parse().unwrap(),
                format!("C{i}USDT"),
            ));
        }
        let mut feed = BybitKlineStream::connect_with(
            &format!("ws://{addr}"),
            &pairs,
            Interval::M1,
            Duration::from_millis(20),
        )
        .await
        .unwrap();
        let Some(MarketEvent::Candle(c)) = feed.next().await.unwrap() else {
            panic!("no candle");
        };
        assert_eq!(c.close, Price::new(dec!(48061.3)));
        server.abort();
    }

    /// A server that takes the subscription, then neither pushes nor
    /// answers pings: `next` fails at the silence limit, not the stall one.
    #[tokio::test]
    async fn a_connection_that_stops_answering_pings_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _sub = ws.next().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let pairs = vec![("bybit:BTCUSDT".parse().unwrap(), "BTCUSDT".to_owned())];
        let mut feed = BybitKlineStream::connect_with(
            &format!("ws://{addr}"),
            &pairs,
            Interval::M1,
            Duration::from_millis(20),
        )
        .await
        .unwrap();
        feed.silent_after = Duration::from_millis(200);
        let started = std::time::Instant::now();
        let err = feed.next().await.unwrap_err();
        assert!(err.to_string().contains("silent"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.abort();
    }

    /// Against Bybit itself (run with `--ignored`): five warm-up bars over
    /// REST, then the next closed 1m bar over the WebSocket, in order.
    #[tokio::test]
    #[ignore = "network: live Bybit"]
    async fn live_feed_warms_up_then_streams() {
        use crate::binance::feed::ReconnectingFeed;
        let client = std::sync::Arc::new(BybitPublicClient::new(super::super::REST_URL));
        let ids: Vec<InstrumentId> = vec!["bybit:BTCUSDT".parse().unwrap()];
        let mut feed = ReconnectingFeed::new(
            Box::new(BybitWsConnector {
                url: super::super::WS_URL.into(),
                ids: ids.clone(),
                interval: Interval::M1,
                client: client.clone(),
            }),
            Box::new(BybitRestKlines {
                client,
                interval: Interval::M1,
            }),
            ids,
            5,
            Duration::from_secs(60),
        );
        let mut backfill = Vec::new();
        let live = loop {
            match tokio::time::timeout(Duration::from_secs(120), feed.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                MarketEvent::Backfill(c) => backfill.push(c),
                MarketEvent::Candle(c) => break c,
                other => panic!("{other:?}"),
            }
        };
        assert!(backfill.len() >= 4, "{}", backfill.len());
        assert!(
            backfill
                .windows(2)
                .all(|w| w[0].close_time < w[1].close_time)
        );
        assert!(live.close_time > backfill.last().unwrap().close_time);
        eprintln!("backfill {} bars, then live {:?}", backfill.len(), live);
    }

    /// Against Bybit itself (run with `--ignored --nocapture`): prints the
    /// raw frames of one subscription (ack, pong, pushes) until a closed
    /// bar, to check the shapes the parser expects.
    #[tokio::test]
    #[ignore = "network: live Bybit"]
    async fn live_raw_frames() {
        let (mut ws, _) = tokio_tungstenite::connect_async(super::super::WS_URL)
            .await
            .unwrap();
        // An unknown topic refuses its whole request (seen 2026-12-24), so
        // it goes in a request of its own.
        for sub in [
            r#"{"req_id":"candles-0","op":"subscribe","args":["kline.1.BTCUSDT"]}"#,
            r#"{"req_id":"candles-1","op":"subscribe","args":["kline.1.NOPEUSDT"]}"#,
        ] {
            ws.send(Message::Text(sub.into())).await.unwrap();
        }
        ws.send(Message::Text(r#"{"op":"ping"}"#.into()))
            .await
            .unwrap();
        let until = Instant::now() + Duration::from_secs(90);
        while let Ok(Some(Ok(m))) = tokio::time::timeout_at(until, ws.next()).await {
            let t = m.to_text().unwrap_or_default().to_owned();
            eprintln!("{t}");
            if t.contains(r#""confirm":true"#) {
                break;
            }
        }
    }
}
