//! Read-only HTTP API over a running bot: its live state and its books.
//!
//! Routes, all `GET`, all JSON (money as decimal strings, invariant 1):
//!
//! | Route | Returns |
//! |---|---|
//! | `/status` | network, strategy, start time, and the latest engine [`Snapshot`] (`null` before the first event) |
//! | `/positions` | the books' holdings |
//! | `/open-orders` | the broker's working orders, as of the latest snapshot |
//! | `/orders?limit=N` | the latest journaled orders, newest first |
//! | `/trades?limit=N` | the latest fills, newest first |
//! | `/candles` | the run's recent closed bars per instrument ([`CandleHistory`]: up to `history_len` each, oldest first) |
//! | `/overlays?instrument=ID` | the strategy's chart lines over those bars ([`ChartOverlay`]; all instruments without `instrument`; empty when the run registered none) |
//! | `/quotes` | the venue's latest bid and ask per instrument ([`LiveQuote`]; empty when the run has no quote poller) |
//! | `/events` | server-sent events: the `/status` body now, then again after every engine snapshot (event `status`); the quotes now and after each change (event `quotes`, only when the run polls quotes); a slow reader skips to the latest; ends with the run |
//!
//! With [`ApiState::dashboard`], `/` serves a page (the run, positions with
//! value and P&L, open orders, latest bars, a candlestick chart of the
//! run's bars with its fills, working orders and average entry, the newest
//! market indicators the strategy has, recent trades and orders). The
//! chart starts from `/candles` and then appends each snapshot's latest
//! bars from `/events`; its library is [`vendor`]'s, served here. The page itself holds no
//! data, so it loads without the token; it asks for the token when the API
//! answers 401 and keeps it for that browser tab only. The page follows
//! `/events` (read with `fetch`, so the token travels in the header, never
//! the URL) and re-reads `/trades` and `/orders` only when fills or the
//! working orders change. It values a position at the live quote (bid for
//! a long, ask for a short) when one newer than the last bar is in, else
//! at the last close.
//!
//! `/chart` (with the dashboard) is the same live view in a full window,
//! laid out like a trading terminal: the run's bars with fills, working
//! orders, average entry and the strategy's lines (oscillators in panes
//! under the price), and a side panel with positions, P&L, working orders
//! and fills (click one to scroll to it). Same token flow as `/`; it holds
//! no data either. Both pages draw the strategy's lines with one script,
//! `/strategy-lines.js` (no data, no token): `/` in a compact chart, the
//! oscillator panes added below it.
//!
//! The page is installable as an app ([`app`]: `/app.webmanifest` and its
//! icons, outside the token check like the page). Browsers install only
//! from a secure origin: loopback, or HTTPS in front of a public listen.
//!
//! Quotes are display only: the strategy never sees them (they are not a
//! `MarketEvent`), so they can't open a lookahead or a backtest/live gap.
//!
//! There is deliberately no route that places, cancels or changes
//! anything: orders come only from the strategy through risk, and nothing
//! here can loosen the live gate. Live state arrives over a `watch`
//! channel, so the engine never waits for a reader. When a token is
//! configured, every request needs `Authorization: Bearer <token>`.

use axum::extract::{Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bot_core::{Fill, InstrumentId, Price, Side, Timestamp};
use engine::Snapshot;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use storage::{HoldingRepository, JournalOrder, OrderJournal, OrderStatus, TradeRepository};
use tokio::sync::watch;

pub mod app;
pub mod vendor;

/// Most rows one `/orders` or `/trades` request may ask for.
pub const MAX_LIMIT: u64 = 500;
const DEFAULT_LIMIT: u64 = 50;

/// The books the API reads. Any type with all three (`storage::SqlStore`)
/// qualifies.
pub trait ApiBooks: HoldingRepository + TradeRepository + OrderJournal {}
impl<T: HoldingRepository + TradeRepository + OrderJournal + ?Sized> ApiBooks for T {}

/// Facts about the run that don't change while it lasts.
#[derive(Clone, Debug, Serialize)]
pub struct RunInfo {
    /// `testnet`, `demo` or `live`.
    pub network: String,
    pub strategy: String,
    pub started_at: Timestamp,
}

/// Everything the handlers read.
#[derive(Clone)]
pub struct ApiState {
    pub info: RunInfo,
    /// Latest engine snapshot; `None` until the first event.
    pub live: watch::Receiver<Option<Snapshot>>,
    pub books: Arc<dyn ApiBooks>,
    /// Required bearer token, if any.
    pub token: Option<String>,
    /// Serve the dashboard page at `/` (`[api] dashboard`).
    pub dashboard: bool,
    /// The venue's latest quotes, from a poller beside the engine; `None`
    /// when the run has none (`/quotes` empty, no `quotes` events). A
    /// dropped sender just stops the updates.
    pub quotes: Option<watch::Receiver<Vec<LiveQuote>>>,
    /// The run's recent bars, for the dashboard's chart (`/candles`).
    pub candles: CandleHistory,
    /// The strategy's chart lines over those bars (`/overlays`); `None`
    /// = none drawn.
    pub overlay: Option<ChartOverlay>,
}

/// Values a strategy's chart lines over one instrument's kept bars
/// (oldest first), for `/overlays`. The run registers a pure function of
/// the bars: a strategy built afresh from the run's name and params, whose
/// `overlay` reads only the bars it is given (`strategy::chart_lines`),
/// never the engine's own strategy object or its state, so drawing can't
/// touch a decision. Each bar is valued from the kept bars up to it: a
/// line needing more bars than are kept before a bar has no point there.
pub type ChartOverlay =
    Arc<dyn Fn(&InstrumentId, &[&bot_core::Candle]) -> Vec<strategy::ChartLine> + Send + Sync>;

/// The last closed bars of each instrument a run has seen, up to `cap`
/// each, oldest first: what the dashboard's chart starts from. Fed from
/// every engine snapshot's `last_candles` (warm-up and gap backfills
/// included: each event's snapshot carries the bar it added), so it needs
/// no read of the books or the venue. Display only. A split rewrites the
/// engine's history but not the bars kept here: the chart shows the old
/// scale before it until the run restarts.
#[derive(Clone, Debug)]
pub struct CandleHistory {
    cap: usize,
    bars: Arc<Mutex<HashMap<InstrumentId, VecDeque<bot_core::Candle>>>>,
}

impl CandleHistory {
    /// Keeps up to `cap` bars per instrument (at least 1).
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            bars: Arc::default(),
        }
    }

    /// Takes in the snapshot's latest bars: each one newer than the last
    /// kept for its instrument is appended (the oldest dropped past the
    /// cap); one already kept is ignored.
    pub fn record(&self, s: &Snapshot) {
        let mut bars = self
            .bars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for c in &s.last_candles {
            let kept = bars.entry(c.instrument.clone()).or_default();
            if kept
                .back()
                .is_some_and(|last| last.open_time >= c.open_time)
            {
                continue;
            }
            kept.push_back(c.clone());
            while kept.len() > self.cap {
                kept.pop_front();
            }
        }
    }

    /// Every instrument's kept bars, by instrument id.
    pub fn all(&self) -> Vec<InstrumentBars> {
        let bars = self
            .bars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<InstrumentBars> = bars
            .iter()
            .map(|(id, v)| InstrumentBars {
                instrument: id.clone(),
                candles: v.iter().cloned().collect(),
            })
            .collect();
        out.sort_by(|a, b| a.instrument.cmp(&b.instrument));
        out
    }
}

/// One instrument's bars in `/candles`.
#[derive(Clone, Debug, Serialize)]
pub struct InstrumentBars {
    pub instrument: InstrumentId,
    pub candles: Vec<bot_core::Candle>,
}

/// What a run publishes to the API after each event: the live snapshot
/// (`/status`, `/events`) and the bars it adds to [`CandleHistory`].
pub struct LiveFeed {
    pub snapshot: watch::Sender<Option<Snapshot>>,
    pub candles: CandleHistory,
}

impl LiveFeed {
    /// Records the snapshot's bars, then makes it the live view.
    pub fn publish(&self, s: &Snapshot) {
        self.candles.record(s);
        self.snapshot.send_replace(Some(s.clone()));
    }
}

/// The venue's bid and ask for one instrument, for display only (valuing
/// a position between bars): never read back into a decision or the books.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveQuote {
    pub instrument: InstrumentId,
    pub bid: Price,
    pub ask: Price,
    /// When the venue priced it, else when it was fetched (UTC ms). An old
    /// one on eToro = market closed.
    pub at: Timestamp,
}

/// The dashboard page: one static file; its only other script is the chart
/// library, served from here too ([`vendor`]), never a CDN.
const DASHBOARD: &str = include_str!("dashboard.html");

/// The full-window chart page (`/chart`): static, like the dashboard.
const CHART: &str = include_str!("chart.html");

/// Draws the strategy's `/overlays` lines on a chart: one script both pages
/// load (`/strategy-lines.js`), so `/` and `/chart` draw them alike.
const STRATEGY_LINES: &str = include_str!("strategy-lines.js");

/// Binds `listen` and serves the API in the background. Returns the bound
/// address (useful with port 0) once listening.
pub async fn serve(listen: SocketAddr, state: ApiState) -> std::io::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let app = router(state);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::warn!(error = %e, "API server stopped; trading continues");
        }
    });
    Ok(addr)
}

fn router(state: ApiState) -> Router {
    let data = Router::new()
        .route("/status", get(status))
        .route("/positions", get(positions))
        .route("/open-orders", get(open_orders))
        .route("/orders", get(orders))
        .route("/trades", get(trades))
        .route("/quotes", get(quotes))
        .route("/candles", get(candles))
        .route("/overlays", get(overlays))
        .route("/events", get(events))
        .layer(middleware::from_fn_with_state(state.clone(), require_token));
    // The page carries no data (it fetches the routes above, with the
    // token), so it is served outside the token check.
    let page = if state.dashboard {
        Router::new()
            .route("/", get(|| async { Html(DASHBOARD) }))
            .route("/chart", get(|| async { Html(CHART) }))
            .route(
                "/strategy-lines.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        STRATEGY_LINES,
                    )
                }),
            )
            .merge(app::routes("trade-bot dashboard", "dashboard"))
            .merge(vendor::routes())
    } else {
        Router::new()
    };
    data.merge(page).with_state(state)
}

async fn require_token(State(s): State<ApiState>, req: Request, next: Next) -> Response {
    if let Some(token) = &s.token {
        let given = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !given.is_some_and(|g| constant_time_eq(g.as_bytes(), token.as_bytes())) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody::new("missing or wrong token")),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Compares without stopping at the first difference, so response time
/// doesn't reveal how much of a guessed token was right.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

impl ErrorBody {
    fn new(e: impl ToString) -> Self {
        Self {
            error: e.to_string(),
        }
    }
}

/// A storage failure as a 500. Storage errors name tables and rules, never
/// credentials.
fn internal(e: storage::StorageError) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorBody::new(e))).into_response()
}

#[derive(Serialize)]
struct StatusBody {
    #[serde(flatten)]
    info: RunInfo,
    live: Option<Snapshot>,
}

/// `/events`: the status body at once, then after each change of the live
/// view (event `status`); with a quote poller, the quotes at once and after
/// each change (event `quotes`, kept apart so a quote tick doesn't resend
/// the whole snapshot). Built on `watch` channels, so a reader slower than
/// the engine sees only the newest value and the engine never waits; the
/// stream ends when the run drops the snapshot sender (a dropped quote
/// sender only stops quotes). A keep-alive comment every 15 s keeps idle
/// connections (and proxies) open between updates.
async fn events(
    State(s): State<ApiState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let feed = Feed {
        info: s.info.clone(),
        live: s.live.clone(),
        quotes: s.quotes.clone(),
        sent_status: false,
        sent_quotes: false,
    };
    let stream = futures_util::stream::unfold(feed, |mut f| async move {
        let next = if !f.sent_status {
            f.sent_status = true;
            Due::Status
        } else if !f.sent_quotes && f.quotes.is_some() {
            f.sent_quotes = true;
            Due::Quotes
        } else {
            tokio::select! {
                r = f.live.changed() => match r {
                    Ok(()) => Due::Status,
                    Err(_) => return None,
                },
                () = quotes_changed(&mut f.quotes) => Due::Quotes,
            }
        };
        let event = match next {
            Due::Status => {
                let body = StatusBody {
                    info: f.info.clone(),
                    live: f.live.borrow_and_update().clone(),
                };
                Event::default().event("status").json_data(&body)
            }
            Due::Quotes => {
                let q = f
                    .quotes
                    .as_mut()
                    .map(|rx| rx.borrow_and_update().clone())
                    .unwrap_or_default();
                Event::default().event("quotes").json_data(&q)
            }
        };
        let event = event.unwrap_or_else(|e| Event::default().event("error").data(e.to_string()));
        Some((Ok(event), f))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// One `/events` reader's position in the two channels.
struct Feed {
    info: RunInfo,
    live: watch::Receiver<Option<Snapshot>>,
    quotes: Option<watch::Receiver<Vec<LiveQuote>>>,
    sent_status: bool,
    sent_quotes: bool,
}

/// What an `/events` reader is due next.
enum Due {
    Status,
    Quotes,
}

/// Resolves when the quotes change; never, when there are none or their
/// sender is gone (the snapshot channel alone then ends the stream).
async fn quotes_changed(quotes: &mut Option<watch::Receiver<Vec<LiveQuote>>>) {
    if let Some(rx) = quotes
        && rx.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await
}

async fn candles(State(s): State<ApiState>) -> Json<Vec<InstrumentBars>> {
    Json(s.candles.all())
}

#[derive(Deserialize)]
struct OverlayQuery {
    /// One instrument's lines (`venue:SYMBOL`, any case); all without.
    instrument: Option<String>,
}

/// `/overlays`: the registered [`ChartOverlay`] over each instrument's
/// kept bars. Work grows with the bars kept (`history_len`) times the
/// strategy's window, per request; the page asks once per new bar.
async fn overlays(
    State(s): State<ApiState>,
    Query(q): Query<OverlayQuery>,
) -> Json<Vec<strategy::ChartLine>> {
    let Some(f) = &s.overlay else {
        return Json(Vec::new());
    };
    let mut out = Vec::new();
    for b in s.candles.all() {
        if q.instrument
            .as_deref()
            .is_some_and(|i| !b.instrument.to_string().eq_ignore_ascii_case(i))
        {
            continue;
        }
        let refs: Vec<&bot_core::Candle> = b.candles.iter().collect();
        out.extend(f(&b.instrument, &refs));
    }
    Json(out)
}

async fn quotes(State(s): State<ApiState>) -> Json<Vec<LiveQuote>> {
    Json(
        s.quotes
            .as_ref()
            .map(|rx| rx.borrow().clone())
            .unwrap_or_default(),
    )
}

async fn status(State(s): State<ApiState>) -> Json<StatusBody> {
    Json(StatusBody {
        info: s.info.clone(),
        live: s.live.borrow().clone(),
    })
}

async fn positions(State(s): State<ApiState>) -> Response {
    match s.books.list_holdings().await {
        Ok(p) => Json(p).into_response(),
        Err(e) => internal(e),
    }
}

async fn open_orders(State(s): State<ApiState>) -> Json<Vec<bot_core::Order>> {
    Json(
        s.live
            .borrow()
            .as_ref()
            .map(|snap| snap.open_orders.clone())
            .unwrap_or_default(),
    )
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<u64>,
}

impl Limit {
    fn get(&self) -> u64 {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
    }
}

/// A journaled order as the API shows it.
#[derive(Serialize)]
struct OrderBody {
    client_order_id: String,
    instrument: InstrumentId,
    side: Side,
    status: &'static str,
    venue_order_id: Option<i64>,
    created_at: Timestamp,
}

impl From<JournalOrder> for OrderBody {
    fn from(o: JournalOrder) -> Self {
        Self {
            client_order_id: o.client_order_id,
            instrument: o.instrument,
            side: o.side,
            status: match o.status {
                OrderStatus::Pending => "pending",
                OrderStatus::Open => "open",
                OrderStatus::Closed => "closed",
            },
            venue_order_id: o.venue_order_id,
            created_at: o.created_at,
        }
    }
}

async fn orders(State(s): State<ApiState>, Query(q): Query<Limit>) -> Response {
    match s.books.recent_orders(q.get()).await {
        Ok(v) => Json(v.into_iter().map(OrderBody::from).collect::<Vec<_>>()).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Serialize)]
struct TradeBody {
    id: i64,
    #[serde(flatten)]
    fill: Fill,
    /// The journal's run-tagged order id, matching `/orders`; `null` for
    /// paper fills and fills recorded before it was kept. `order_id` (from
    /// the fill) restarts at `o-1` every run.
    client_order_id: Option<String>,
}

async fn trades(State(s): State<ApiState>, Query(q): Query<Limit>) -> Response {
    match s.books.recent_trades(q.get()).await {
        Ok(v) => Json(
            v.into_iter()
                .map(|t| TradeBody {
                    id: t.id.get(),
                    fill: t.fill,
                    client_order_id: t.client_order_id,
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{Fee, FillSpec, Liquidity, Notional, OrderId, Price, Qty};
    use rust_decimal_macros::dec;
    use serde_json::Value;
    use storage::{Ledger, SqlStore};

    struct Db {
        store: Arc<SqlStore>,
        path: std::path::PathBuf,
    }

    impl Drop for Db {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    async fn db() -> Db {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("trade-bot-api-{}-{n}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = SqlStore::open(&format!("sqlite://{}?mode=rwc", path.display()))
            .await
            .unwrap();
        Db {
            store: Arc::new(store),
            path,
        }
    }

    fn btcusdt() -> bot_core::Instrument {
        bot_core::Instrument::new(bot_core::InstrumentSpec {
            id: "binance:BTCUSDT".parse().unwrap(),
            class: bot_core::AssetClass::Spot,
            base: bot_core::Asset::new("BTC").unwrap(),
            quote: bot_core::Asset::new("USDT").unwrap(),
            tick_size: Price::new(dec!(0.01)),
            lot_size: Qty::new(dec!(0.00001)),
            min_qty: Qty::new(dec!(0.00001)),
            min_notional: Notional::new(dec!(5)),
            max_open_orders: None,
            max_open_stops: None,
            price_band: None,
        })
        .unwrap()
    }

    /// Serves the API over `db` on a free loopback port; returns its base
    /// URL and the sender for live snapshots.
    async fn start(db: &Db, token: Option<&str>) -> (String, watch::Sender<Option<Snapshot>>) {
        start_with(db, token, None).await
    }

    async fn start_with(
        db: &Db,
        token: Option<&str>,
        quotes: Option<watch::Receiver<Vec<LiveQuote>>>,
    ) -> (String, watch::Sender<Option<Snapshot>>) {
        let (tx, rx) = watch::channel(None);
        let state = ApiState {
            info: RunInfo {
                network: "demo".into(),
                strategy: "sma_trend".into(),
                started_at: Timestamp::from_millis(1_000),
            },
            live: rx,
            books: db.store.clone(),
            token: token.map(str::to_owned),
            dashboard: true,
            quotes,
            candles: CandleHistory::new(3),
            overlay: None,
        };
        let addr = serve("127.0.0.1:0".parse().unwrap(), state).await.unwrap();
        (format!("http://{addr}"), tx)
    }

    async fn get(url: &str) -> (u16, Value) {
        let r = reqwest::get(url).await.unwrap();
        let code = r.status().as_u16();
        (code, r.json().await.unwrap())
    }

    #[tokio::test]
    async fn status_shows_run_info_then_live_state() {
        let db = db().await;
        let (base, tx) = start(&db, None).await;
        let (code, body) = get(&format!("{base}/status")).await;
        assert_eq!(code, 200);
        assert_eq!(body["network"], "demo");
        assert_eq!(body["strategy"], "sma_trend");
        assert!(body["live"].is_null(), "no event yet");

        tx.send_replace(Some(Snapshot {
            at: Some(Timestamp::from_millis(7_200_000)),
            events: 2,
            ..Snapshot::default()
        }));
        let (_, body) = get(&format!("{base}/status")).await;
        assert_eq!(body["live"]["events"], 2);
        assert_eq!(body["live"]["indicators"], serde_json::json!([]));

        // The dashboard's indicator panel reads these: value an exact
        // decimal string, times in ms.
        tx.send_replace(Some(Snapshot {
            indicators: vec![
                bot_core::IndicatorValue::new(bot_core::IndicatorSpec {
                    series: "vix".parse().unwrap(),
                    day: Timestamp::from_millis(0),
                    value: dec!(21.67),
                    known_at: Timestamp::from_millis(172_800_000),
                })
                .unwrap(),
            ],
            ..Snapshot::default()
        }));
        let (_, body) = get(&format!("{base}/status")).await;
        assert_eq!(
            body["live"]["indicators"],
            serde_json::json!([{ "series": "vix", "day": 0, "value": "21.67", "known_at": 172_800_000 }])
        );

        // The dashboard's depeg panel: cash an exact string, null when the
        // broker doesn't track it.
        tx.send_replace(Some(Snapshot {
            quote_exposure: vec![engine::QuoteExposure {
                asset: bot_core::Asset::new("USDT").unwrap(),
                depegged: true,
                cash: None,
                quoted_positions: bot_core::Notional::new(dec!(1010)),
            }],
            ..Snapshot::default()
        }));
        let (_, body) = get(&format!("{base}/status")).await;
        assert_eq!(
            body["live"]["quote_exposure"],
            serde_json::json!([{ "asset": "USDT", "depegged": true, "cash": null, "quoted_positions": "1010" }])
        );
    }

    /// Money comes back as exact decimal strings, never JSON numbers.
    #[tokio::test]
    async fn positions_and_trades_come_from_the_books() {
        let db = db().await;
        let fill = bot_core::Fill::new(FillSpec {
            order_id: OrderId::new("o-1").unwrap(),
            instrument: btcusdt().id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(9)),
            price: Price::new(dec!(110.11)),
            fee: Fee::Base(Qty::new(dec!(0.009))),
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(10_800_000),
        })
        .unwrap();
        db.store
            .record_venue_fill(&fill, &btcusdt(), "7", "tbx-o-1")
            .await
            .unwrap();
        let (base, _tx) = start(&db, None).await;

        let (code, positions) = get(&format!("{base}/positions")).await;
        assert_eq!(code, 200);
        assert_eq!(positions[0]["instrument"], "binance:BTCUSDT");
        assert_eq!(positions[0]["qty"], "8.991");
        assert_eq!(positions[0]["cost_basis"], "990.99");

        let (_, trades) = get(&format!("{base}/trades?limit=10")).await;
        assert_eq!(trades.as_array().unwrap().len(), 1);
        assert_eq!(trades[0]["price"], "110.11");
        assert_eq!(trades[0]["client_order_id"], "tbx-o-1");
        assert!(trades[0]["id"].is_number());
    }

    #[tokio::test]
    async fn orders_and_open_orders() {
        let db = db().await;
        db.store
            .insert_pending(
                "tbx-o-1",
                &btcusdt().id,
                Side::Buy,
                Timestamp::from_millis(5),
            )
            .await
            .unwrap();
        db.store.mark_open("tbx-o-1", 28).await.unwrap();
        let (base, _tx) = start(&db, None).await;
        let (_, orders) = get(&format!("{base}/orders")).await;
        assert_eq!(orders[0]["client_order_id"], "tbx-o-1");
        assert_eq!(orders[0]["status"], "open");
        assert_eq!(orders[0]["venue_order_id"], 28);
        let (_, open) = get(&format!("{base}/open-orders")).await;
        assert_eq!(open, serde_json::json!([]), "no snapshot yet");
    }

    #[tokio::test]
    async fn token_is_enforced_when_set() {
        let db = db().await;
        let (base, _tx) = start(&db, Some("s3cret")).await;
        let client = reqwest::Client::new();
        let status = |auth: Option<&'static str>| {
            let mut r = client.get(format!("{base}/status"));
            if let Some(a) = auth {
                r = r.header("Authorization", a);
            }
            async move { r.send().await.unwrap().status().as_u16() }
        };
        assert_eq!(status(None).await, 401);
        assert_eq!(status(Some("Bearer wrong")).await, 401);
        assert_eq!(status(Some("Bearer s3cret")).await, 200);
    }

    /// Read-only: anything but GET is refused, and there is no route that
    /// could place or cancel an order.
    #[tokio::test]
    async fn nothing_can_be_changed() {
        let db = db().await;
        let (base, _tx) = start(&db, None).await;
        let client = reqwest::Client::new();
        for path in ["/orders", "/positions", "/open-orders", "/quotes"] {
            let code = client
                .post(format!("{base}{path}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16();
            assert_eq!(code, 405, "{path}");
        }
        let code = client
            .post(format!("{base}/order"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
        assert_eq!(code, 404);
    }

    #[test]
    fn limit_is_clamped() {
        assert_eq!(Limit { limit: None }.get(), DEFAULT_LIMIT);
        assert_eq!(Limit { limit: Some(0) }.get(), 1);
        assert_eq!(
            Limit {
                limit: Some(10_000)
            }
            .get(),
            MAX_LIMIT
        );
    }

    /// With the dashboard on, `/` is the page (HTML naming the routes it
    /// reads), served without the token even when one is set, while the
    /// data routes still need it.
    #[tokio::test]
    async fn the_dashboard_page_needs_no_token_but_its_data_does() {
        let db = db().await;
        let (base, _tx) = start(&db, Some("s3cret")).await;
        let page = reqwest::get(format!("{base}/")).await.unwrap();
        assert_eq!(page.status().as_u16(), 200);
        assert!(
            page.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        let html = page.text().await.unwrap();
        assert!(html.contains("/events") && html.contains("/trades?limit="));
        // The chart: its library from this server, its bars from /candles,
        // TradingView's notice with its link (the library's license).
        assert!(html.contains(&format!(
            "<script src=\"{}\"></script>",
            vendor::SCRIPT_PATH
        )));
        assert!(
            !html.contains("<script src=\"http"),
            "no third-party script"
        );
        assert!(html.contains("get(\"/candles\")") && html.contains("attributionLogo: true"));
        assert!(
            html.contains("Copyright (с) 2025") && html.contains("https://www.tradingview.com/")
        );
        let data = reqwest::get(format!("{base}/status")).await.unwrap();
        assert_eq!(data.status().as_u16(), 401);
        assert!(html.contains(r#"<link rel="manifest" href="/app.webmanifest">"#));
        let (code, manifest) = get(&format!("{base}/app.webmanifest")).await;
        assert_eq!(code, 200);
        assert_eq!(manifest["name"], "trade-bot dashboard");
        let icon = reqwest::get(format!("{base}/icon-512.png")).await.unwrap();
        assert_eq!(icon.status().as_u16(), 200);
        assert_eq!(icon.headers()["content-type"], "image/png");
    }

    /// Without it, `/` doesn't exist.
    #[tokio::test]
    async fn no_dashboard_unless_asked_for() {
        let db = db().await;
        let (tx_unused, rx) = watch::channel(None);
        drop(tx_unused);
        let state = ApiState {
            info: RunInfo {
                network: "demo".into(),
                strategy: "sma_trend".into(),
                started_at: Timestamp::from_millis(1_000),
            },
            live: rx,
            books: db.store.clone(),
            token: None,
            dashboard: false,
            quotes: None,
            candles: CandleHistory::new(3),
            overlay: None,
        };
        let addr = serve("127.0.0.1:0".parse().unwrap(), state).await.unwrap();
        let r = reqwest::get(format!("http://{addr}/")).await.unwrap();
        assert_eq!(r.status().as_u16(), 404);
    }

    /// Reads SSE chunks until one holds a whole `data:` line; its JSON.
    async fn next_event(r: &mut reqwest::Response) -> Option<Value> {
        let mut buf = String::new();
        loop {
            let chunk = r.chunk().await.unwrap()?;
            buf.push_str(std::str::from_utf8(&chunk).unwrap());
            if let Some(line) = buf
                .split('\n')
                .find(|l| l.starts_with("data:") && buf.contains("\n\n"))
            {
                return Some(serde_json::from_str(line["data:".len()..].trim()).unwrap());
            }
        }
    }

    /// `/events`: the current status at once (no event yet: `live` null),
    /// then one message per new snapshot; it needs the token like the
    /// other data routes; it ends when the run drops the sender.
    #[tokio::test]
    async fn events_stream_each_snapshot_and_end_with_the_run() {
        let db = db().await;
        let (base, tx) = start(&db, Some("s3cret")).await;
        let refused = reqwest::get(format!("{base}/events")).await.unwrap();
        assert_eq!(refused.status().as_u16(), 401);

        let client = reqwest::Client::new();
        let mut r = client
            .get(format!("{base}/events"))
            .bearer_auth("s3cret")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert!(
            r.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let first = next_event(&mut r).await.unwrap();
        assert_eq!(first["strategy"], "sma_trend");
        assert!(first["live"].is_null());

        tx.send_replace(Some(Snapshot {
            events: 5,
            fills: 1,
            ..Snapshot::default()
        }));
        let second = next_event(&mut r).await.unwrap();
        assert_eq!(second["live"]["events"], 5);
        assert_eq!(second["live"]["fills"], 1);
        // `new_fills` is for observers, not the wire.
        assert!(second["live"].get("new_fills").is_none());

        drop(tx);
        assert!(
            next_event(&mut r).await.is_none(),
            "stream ends with the run"
        );
    }

    /// Reads SSE chunks until a whole message is in; its event name and
    /// JSON. Keep-alive comments are skipped.
    async fn next_named(r: &mut reqwest::Response, buf: &mut String) -> Option<(String, Value)> {
        loop {
            while let Some(cut) = buf.find("\n\n") {
                let block: String = buf.drain(..cut + 2).collect();
                let name = block.lines().find_map(|l| l.strip_prefix("event:"));
                let data = block.lines().find_map(|l| l.strip_prefix("data:"));
                if let (Some(name), Some(data)) = (name, data) {
                    return Some((
                        name.trim().to_owned(),
                        serde_json::from_str(data.trim()).unwrap(),
                    ));
                }
            }
            let chunk = r.chunk().await.unwrap()?;
            buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    fn quote(bid: rust_decimal::Decimal, ask: rust_decimal::Decimal, at: i64) -> LiveQuote {
        LiveQuote {
            instrument: btcusdt().id.clone(),
            bid: Price::new(bid),
            ask: Price::new(ask),
            at: Timestamp::from_millis(at),
        }
    }

    /// With a quote poller: `/events` sends the status, then the quotes, then
    /// a `quotes` event per change (not a whole status); prices are exact
    /// strings; `/quotes` answers the latest. A dropped quote sender stops
    /// quotes but not the stream; snapshots still arrive.
    #[tokio::test]
    async fn quotes_stream_apart_from_snapshots() {
        let db = db().await;
        let (qtx, qrx) = watch::channel(vec![quote(dec!(100.5), dec!(100.7), 5_000)]);
        let (base, tx) = start_with(&db, None, Some(qrx)).await;
        let mut r = reqwest::get(format!("{base}/events")).await.unwrap();
        let mut buf = String::new();
        let (name, _) = next_named(&mut r, &mut buf).await.unwrap();
        assert_eq!(name, "status");
        let (name, body) = next_named(&mut r, &mut buf).await.unwrap();
        assert_eq!(name, "quotes");
        assert_eq!(
            body,
            serde_json::json!([{ "instrument": "binance:BTCUSDT", "bid": "100.5", "ask": "100.7", "at": 5_000 }])
        );

        qtx.send_replace(vec![quote(dec!(99.1), dec!(99.2), 6_000)]);
        let (name, body) = next_named(&mut r, &mut buf).await.unwrap();
        assert_eq!(name, "quotes");
        assert_eq!(body[0]["bid"], "99.1");
        let (_, latest) = get(&format!("{base}/quotes")).await;
        assert_eq!(latest[0]["ask"], "99.2");

        drop(qtx);
        tx.send_replace(Some(Snapshot {
            events: 3,
            ..Snapshot::default()
        }));
        let (name, body) = next_named(&mut r, &mut buf).await.unwrap();
        assert_eq!(name, "status");
        assert_eq!(body["live"]["events"], 3);
        drop(tx);
        assert!(
            next_named(&mut r, &mut buf).await.is_none(),
            "stream ends with the run"
        );
    }

    /// Without a poller: no `quotes` event, `/quotes` empty.
    #[tokio::test]
    async fn no_quotes_without_a_poller() {
        let db = db().await;
        let (base, tx) = start(&db, None).await;
        let (_, latest) = get(&format!("{base}/quotes")).await;
        assert_eq!(latest, serde_json::json!([]));
        let mut r = reqwest::get(format!("{base}/events")).await.unwrap();
        let mut buf = String::new();
        let (name, _) = next_named(&mut r, &mut buf).await.unwrap();
        assert_eq!(name, "status");
        tx.send_replace(Some(Snapshot::default()));
        let (name, _) = next_named(&mut r, &mut buf).await.unwrap();
        assert_eq!(name, "status", "no quotes event in between");
    }

    /// The 1h BTCUSDT bar `i`, flat at `px`.
    fn bar(i: i64, px: &str) -> bot_core::Candle {
        let p: Price = px.parse().unwrap();
        bot_core::Candle::new(bot_core::CandleSpec {
            instrument: "binance:BTCUSDT".parse().unwrap(),
            interval: bot_core::Interval::H1,
            open_time: Timestamp::from_millis(i * 3_600_000),
            close_time: Timestamp::from_millis(i * 3_600_000 + 3_599_999),
            open: p,
            high: p,
            low: p,
            close: p,
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(p.get()),
        })
        .unwrap()
    }

    fn with_bars(bars: &[bot_core::Candle]) -> Snapshot {
        Snapshot {
            last_candles: bars.to_vec(),
            ..Snapshot::default()
        }
    }

    /// Each snapshot's newest bar is kept once, in order, up to the cap
    /// (3): bars 0..4 seen (bar 2 twice, then an older one) → 2, 3, 4.
    #[test]
    fn candle_history_keeps_the_newest_bars_once() {
        let h = CandleHistory::new(3);
        for i in [0, 1, 2, 2, 1, 3, 4] {
            h.record(&with_bars(&[bar(i, "100")]));
        }
        let all = h.all();
        assert_eq!(all.len(), 1);
        let opens: Vec<i64> = all[0]
            .candles
            .iter()
            .map(|c| c.open_time.as_millis() / 3_600_000)
            .collect();
        assert_eq!(opens, vec![2, 3, 4]);
        // A live feed records before it publishes.
        let (tx, rx) = watch::channel(None);
        let feed = LiveFeed {
            snapshot: tx,
            candles: CandleHistory::new(10),
        };
        feed.publish(&with_bars(&[bar(7, "101")]));
        assert_eq!(feed.candles.all()[0].candles.len(), 1);
        assert_eq!(
            rx.borrow().as_ref().unwrap().last_candles[0]
                .open_time
                .as_millis(),
            7 * 3_600_000
        );
    }

    /// `/candles` serves the kept bars (prices as decimal strings) behind
    /// the token, like every data route.
    #[tokio::test]
    async fn candles_route_serves_the_kept_bars_behind_the_token() {
        let db = db().await;
        let (_tx, rx) = watch::channel(None);
        let candles = CandleHistory::new(5);
        candles.record(&with_bars(&[bar(0, "100.5")]));
        candles.record(&with_bars(&[bar(1, "101")]));
        let state = ApiState {
            info: RunInfo {
                network: "demo".into(),
                strategy: "sma_trend".into(),
                started_at: Timestamp::from_millis(1_000),
            },
            live: rx,
            books: db.store.clone(),
            token: Some("t0k".into()),
            dashboard: true,
            quotes: None,
            candles,
            overlay: None,
        };
        let addr = serve("127.0.0.1:0".parse().unwrap(), state).await.unwrap();
        let url = format!("http://{addr}/candles");
        assert_eq!(reqwest::get(&url).await.unwrap().status().as_u16(), 401);
        let body: Value = reqwest::Client::new()
            .get(&url)
            .bearer_auth("t0k")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body[0]["instrument"], "binance:BTCUSDT");
        assert_eq!(body[0]["candles"][0]["close"], "100.5");
        assert_eq!(body[0]["candles"][1]["open_time"], 3_600_000);
        // The chart library is served beside the page, without the token.
        let lib = reqwest::get(format!("http://{addr}{}", vendor::SCRIPT_PATH))
            .await
            .unwrap();
        assert_eq!(lib.status().as_u16(), 200);
    }

    /// `/overlays` runs the registered function over each instrument's
    /// kept bars, behind the token: sma_trend SMA 2 over closes 100, 110,
    /// 130 → 105 at bar 1, 120 at bar 2 (bar 0 has one close: no point).
    /// `?instrument=` picks one (any case); another instrument → nothing;
    /// no function registered → `[]`. `/chart` is served like `/`; both
    /// draw the lines with `/strategy-lines.js`.
    #[tokio::test]
    async fn overlays_route_draws_the_registered_lines_behind_the_token() {
        let db = db().await;
        let (_tx, rx) = watch::channel(None);
        let candles = CandleHistory::new(5);
        for (i, px) in [(0, "100"), (1, "110"), (2, "130")] {
            candles.record(&with_bars(&[bar(i, px)]));
        }
        let s = strategy::build(
            "sma_trend",
            &strategy::Params::from_toml(
                "coin = \"binance:BTCUSDT\"\nsma_period = 2\nquote_amount = \"10\"\nfee = \"0\"\nslippage_bps = \"0\"\n",
            )
            .unwrap(),
        )
        .unwrap();
        let s = Mutex::new(s);
        let overlay: ChartOverlay = Arc::new(move |id, bars| {
            let s = s.lock().unwrap();
            strategy::chart_lines(s.as_ref(), id, bars, 0..bars.len(), 5)
        });
        let state = ApiState {
            info: RunInfo {
                network: "demo".into(),
                strategy: "sma_trend".into(),
                started_at: Timestamp::from_millis(1_000),
            },
            live: rx,
            books: db.store.clone(),
            token: Some("t0k".into()),
            dashboard: true,
            quotes: None,
            candles,
            overlay: Some(overlay),
        };
        let addr = serve("127.0.0.1:0".parse().unwrap(), state).await.unwrap();
        let ask = |q: &str| {
            let url = format!("http://{addr}/overlays{q}");
            async move {
                let r = reqwest::Client::new()
                    .get(&url)
                    .bearer_auth("t0k")
                    .send()
                    .await
                    .unwrap();
                r.json::<Value>().await.unwrap()
            }
        };
        assert_eq!(
            reqwest::get(format!("http://{addr}/overlays"))
                .await
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        let all = ask("").await;
        assert_eq!(all[0]["name"], "sma");
        assert_eq!(all[0]["instrument"], "binance:BTCUSDT");
        assert!(all[0]["pane"].is_null());
        assert_eq!(
            all[0]["points"],
            serde_json::json!([[3_600_000, "105"], [7_200_000, "120"]])
        );
        assert_eq!(ask("?instrument=BINANCE:btcusdt").await, all);
        assert_eq!(
            ask("?instrument=binance:ETHUSDT").await,
            serde_json::json!([])
        );
        // Both pages ask /overlays and draw the lines with the one shared
        // script, served (no token: it holds no data) as JavaScript.
        for path in ["/chart", "/"] {
            let page = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
            assert_eq!(page.status().as_u16(), 200);
            let html = page.text().await.unwrap();
            assert!(html.contains("/overlays?instrument="), "{path}");
            assert!(
                html.contains(r#"<script src="/strategy-lines.js">"#),
                "{path}"
            );
            assert!(html.contains("StrategyLines.draw("), "{path}");
        }
        let js = reqwest::get(format!("http://{addr}/strategy-lines.js"))
            .await
            .unwrap();
        assert_eq!(js.status().as_u16(), 200);
        assert!(
            js.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/javascript")
        );
        assert!(js.text().await.unwrap().contains("const StrategyLines"));
        // Nothing registered: no lines.
        let (base, _tx) = start(&db, None).await;
        let (_, none) = get(&format!("{base}/overlays")).await;
        assert_eq!(none, serde_json::json!([]));
    }
}
