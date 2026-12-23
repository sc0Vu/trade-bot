//! Live OKX candle feed over its public business WebSocket, and the REST
//! backfill source, for [`crate::binance::feed::ReconnectingFeed`].
//!
//! OKX pushes the forming bar about once a second on `candle<bar>`
//! channels; a push whose row ends in `confirm` `"1"` is the closed bar,
//! and only those become `MarketEvent::Candle` (invariants 2 and 3). OKX
//! drops a connection with nothing pushed for 30 s and asks the client to
//! send the text `ping` (answered `pong`) whenever it has heard nothing for
//! under 30 s (docs, read 2026-12-23), so the stream pings after
//! [`PING_AFTER`] of silence.

use super::public::{OkxPublicClient, bar, parse_row};
use crate::binance::feed::{Connector, KlineSource};
use crate::binance::ws::stale_after;
use crate::{ExchangeError, MarketData};
use async_trait::async_trait;
use bot_core::{Candle, InstrumentId, Interval, MarketEvent, Timestamp};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Silence after which the stream sends `ping` (OKX: under 30 s).
pub const PING_AFTER: Duration = Duration::from_secs(20);

/// Closed-candle feed for a set of OKX pairs at one interval. A dropped
/// or stalled socket is an error ([`stale_after`], as on Binance), for the
/// reconnecting wrapper to handle.
pub struct OkxKlineStream {
    socket: Socket,
    /// OKX instId (`BTC-USDT`) → our id.
    by_inst: HashMap<String, InstrumentId>,
    channel: String,
    interval: Interval,
    stale_after: Duration,
    deadline: Instant,
    ping_after: Duration,
    /// When the last frame (of any kind, a `pong` included) arrived;
    /// nothing for [`crate::binance::ws::SILENT_AFTER`] = a dead
    /// connection (OKX answers each ping).
    heard: Instant,
    /// When the last ping went out (pings follow silence, one per
    /// `ping_after`).
    pinged: Instant,
    silent_after: Duration,
}

impl OkxKlineStream {
    /// Connects to `url` (normally [`super::WS_URL`]) and subscribes to
    /// the candles of `pairs` (our id, OKX instId) at `interval`; a refused
    /// subscription arrives as an error from [`MarketData::next`].
    pub async fn connect(
        url: &str,
        pairs: &[(InstrumentId, String)],
        interval: Interval,
    ) -> Result<Self, ExchangeError> {
        Self::connect_with(url, pairs, interval, PING_AFTER).await
    }

    async fn connect_with(
        url: &str,
        pairs: &[(InstrumentId, String)],
        interval: Interval,
        ping_after: Duration,
    ) -> Result<Self, ExchangeError> {
        let feed = |e: tokio_tungstenite::tungstenite::Error| ExchangeError::Feed(e.to_string());
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.map_err(feed)?;
        let channel = format!("candle{}", bar(interval));
        let args: Vec<Value> = pairs
            .iter()
            .map(|(_, inst)| json!({ "channel": channel, "instId": inst }))
            .collect();
        let sub = json!({ "id": "candles", "op": "subscribe", "args": args });
        socket
            .send(Message::Text(sub.to_string().into()))
            .await
            .map_err(feed)?;
        let stale = stale_after(interval);
        let now = Instant::now();
        Ok(Self {
            socket,
            by_inst: pairs
                .iter()
                .map(|(id, inst)| (inst.clone(), id.clone()))
                .collect(),
            channel,
            interval,
            stale_after: stale,
            deadline: now + stale,
            ping_after,
            heard: now,
            pinged: now,
            silent_after: crate::binance::ws::SILENT_AFTER,
        })
    }
}

#[async_trait]
impl MarketData for OkxKlineStream {
    async fn next(&mut self) -> Result<Option<MarketEvent>, ExchangeError> {
        loop {
            let silent_at = self.heard + self.silent_after;
            let ping_at = self.heard.max(self.pinged) + self.ping_after;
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
                        .send(Message::Text("ping".into()))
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
                    if text.as_str() == "pong" {
                        continue;
                    }
                    let closed =
                        parse_candle_message(&text, &self.by_inst, &self.channel, self.interval)?;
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

/// Parses one OKX WebSocket message into the closed candles it carries
/// (none for forming-bar pushes and the subscription ack). Errors on an
/// `error` event (a refused subscription), another channel, an
/// unsubscribed pair, or a malformed row. Rows share REST's layout
/// ([`parse_row`]): quote volume is `volCcyQuote`, exact.
pub(crate) fn parse_candle_message(
    text: &str,
    by_inst: &HashMap<String, InstrumentId>,
    channel: &str,
    interval: Interval,
) -> Result<Vec<Candle>, ExchangeError> {
    #[derive(serde::Deserialize)]
    struct Arg {
        channel: String,
        #[serde(rename = "instId")]
        inst_id: String,
    }
    #[derive(serde::Deserialize)]
    struct Msg {
        event: Option<String>,
        code: Option<String>,
        msg: Option<String>,
        arg: Option<Arg>,
        data: Option<Vec<Vec<String>>>,
    }
    let m: Msg = serde_json::from_str(text)
        .map_err(|e| ExchangeError::Decode(format!("OKX message: {e}: {text}")))?;
    if m.event.as_deref() == Some("error") {
        return Err(ExchangeError::Feed(format!(
            "OKX refused: {} {}",
            m.code.unwrap_or_default(),
            m.msg.unwrap_or_default()
        )));
    }
    let (Some(arg), Some(rows)) = (m.arg, m.data) else {
        // Acks (`subscribe`), notices: nothing to emit.
        return Ok(Vec::new());
    };
    if arg.channel != channel {
        return Err(ExchangeError::Decode(format!(
            "OKX pushed {}, subscribed {channel}",
            arg.channel
        )));
    }
    let id = by_inst
        .get(&arg.inst_id)
        .ok_or_else(|| ExchangeError::Decode(format!("candle for unsubscribed {}", arg.inst_id)))?;
    let mut out = Vec::new();
    for r in &rows {
        out.extend(parse_row(r, id, interval)?.1);
    }
    out.sort_by_key(|c| c.open_time);
    Ok(out)
}

/// [`Connector`] for OKX's candle WebSocket: resolves each id's instId
/// through `client` (cached), then subscribes.
pub struct OkxWsConnector {
    pub url: String,
    pub ids: Vec<InstrumentId>,
    pub interval: Interval,
    pub client: std::sync::Arc<OkxPublicClient>,
}

#[async_trait]
impl Connector for OkxWsConnector {
    async fn connect(&self) -> Result<Box<dyn MarketData>, ExchangeError> {
        let mut pairs = Vec::with_capacity(self.ids.len());
        for id in &self.ids {
            let m = self.client.market(id.symbol()).await?;
            pairs.push((id.clone(), m.inst_id.clone()));
        }
        Ok(Box::new(
            OkxKlineStream::connect(&self.url, &pairs, self.interval).await?,
        ))
    }
}

/// [`KlineSource`] over OKX's REST candles (warm-up and gap backfill).
pub struct OkxRestKlines {
    pub client: std::sync::Arc<OkxPublicClient>,
    pub interval: Interval,
}

#[async_trait]
impl KlineSource for OkxRestKlines {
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
        let mut bars = self
            .client
            .klines(
                id.symbol(),
                self.interval,
                Timestamp::from_millis(start),
                Timestamp::from_millis(now),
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
    use tokio::net::TcpListener;

    fn pairs() -> HashMap<String, InstrumentId> {
        [("BTC-USDT".to_owned(), "okx:BTCUSDT".parse().unwrap())].into()
    }

    /// A `candle1m` push in the shape OKX sent on 2026-12-23 (`candle1s`
    /// checked live: each bar pushed about once a second, then once with
    /// `confirm` "1", empty bars included), `confirm` as given.
    fn push(confirm: &str) -> String {
        format!(
            r#"{{"arg":{{"channel":"candle1m","instId":"BTC-USDT"}},"data":[["1798022460000","47280.5","47300","47270.1","47295.2","3.1234","147700.12","147700.12","{confirm}"]]}}"#
        )
    }

    #[test]
    fn only_confirmed_rows_become_candles() {
        let none = parse_candle_message(&push("0"), &pairs(), "candle1m", Interval::M1).unwrap();
        assert!(none.is_empty());
        let cs = parse_candle_message(&push("1"), &pairs(), "candle1m", Interval::M1).unwrap();
        let c = &cs[0];
        assert_eq!(c.instrument.to_string(), "okx:BTCUSDT");
        assert_eq!(c.open_time, Timestamp::from_millis(1_798_022_460_000));
        assert_eq!(c.close_time, Timestamp::from_millis(1_798_022_519_999));
        assert_eq!(
            (c.open, c.close),
            (Price::new(dec!(47280.5)), Price::new(dec!(47295.2)))
        );
        assert_eq!(c.volume, Qty::new(dec!(3.1234)));
        assert_eq!(c.quote_volume, Notional::new(dec!(147700.12)));
        let ack = r#"{"id":"candles","event":"subscribe","arg":{"channel":"candle1m","instId":"BTC-USDT"},"connId":"a4d3ae55"}"#;
        assert!(
            parse_candle_message(ack, &pairs(), "candle1m", Interval::M1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn refuses_what_it_did_not_ask_for() {
        assert!(parse_candle_message(&push("1"), &pairs(), "candle1H", Interval::H1).is_err());
        let eth = push("1").replace("BTC-USDT", "ETH-USDT");
        assert!(parse_candle_message(&eth, &pairs(), "candle1m", Interval::M1).is_err());
        // As OKX answered an unknown pair on 2026-12-23.
        let refused = r#"{"id":"candles","event":"error","msg":"Subscribe failed, wrong URL or id:candles,channel:candle1s,instId:NOPE-USDT doesn't exist. Please use the correct URL, channel and parameters referring to API document.","code":"60018","connId":"bd82c517"}"#;
        let e = parse_candle_message(refused, &pairs(), "candle1m", Interval::M1).unwrap_err();
        assert!(e.to_string().contains("60018"), "{e}");
    }

    /// A local server playing OKX: checks the subscription, answers the
    /// client's text pings, then sends a forming and a closed bar.
    #[tokio::test]
    async fn subscribes_pings_on_silence_and_emits_closed_bars() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (open, closed) = (push("0"), push("1"));
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let Some(Ok(Message::Text(sub))) = ws.next().await else {
                panic!("no subscription");
            };
            let sub: Value = serde_json::from_str(&sub).unwrap();
            assert_eq!(sub["op"], "subscribe");
            assert_eq!(
                sub["args"][0],
                json!({"channel": "candle1m", "instId": "BTC-USDT"})
            );
            let mut pings = 0;
            while pings < 2 {
                if let Some(Ok(Message::Text(t))) = ws.next().await {
                    assert_eq!(t.as_str(), "ping");
                    ws.send(Message::Text("pong".into())).await.unwrap();
                    pings += 1;
                }
            }
            ws.send(Message::Text(open.into())).await.unwrap();
            ws.send(Message::Text(closed.into())).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let pairs = vec![("okx:BTCUSDT".parse().unwrap(), "BTC-USDT".to_owned())];
        let mut feed = OkxKlineStream::connect_with(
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
        assert_eq!(c.close, Price::new(dec!(47295.2)));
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
        let pairs = vec![("okx:BTCUSDT".parse().unwrap(), "BTC-USDT".to_owned())];
        let mut feed = OkxKlineStream::connect_with(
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

    /// Against OKX itself (run with `--ignored`): five warm-up bars over
    /// REST, then the next closed 1m bar over the WebSocket, in order.
    #[tokio::test]
    #[ignore = "network: live OKX"]
    async fn live_feed_warms_up_then_streams() {
        use crate::binance::feed::ReconnectingFeed;
        let client = std::sync::Arc::new(OkxPublicClient::new(super::super::REST_URL));
        let ids: Vec<InstrumentId> = vec!["okx:BTCUSDT".parse().unwrap()];
        let mut feed = ReconnectingFeed::new(
            Box::new(OkxWsConnector {
                url: super::super::WS_URL.into(),
                ids: ids.clone(),
                interval: Interval::M1,
                client: client.clone(),
            }),
            Box::new(OkxRestKlines {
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
}
