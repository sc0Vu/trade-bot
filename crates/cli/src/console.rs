//! `trade-bot console`: a local web page for writing script strategies,
//! backtesting any strategy against buy-and-hold, and writing a run config
//! by `config init`'s questions (`/api/config/step`, [`crate::wizard::step`]:
//! nothing written, no key asked). It also shows the market indicators of
//! [`crate::macro_data`] (`/api/macro`, refreshed from their public sources
//! by `/api/macro/refresh`); thresholds and colours live in the browser.
//! *My bots* ([`bots`]) reads the user's running bots' own APIs and adds
//! up their P&L, and ([`services`]) shows the bots installed with
//! `trade-bot service` as their service manager sees them, with Start /
//! Stop / Restart through that manager.
//!
//! Self-hosted and single-user: it listens on loopback only (reach it from
//! elsewhere through an SSH tunnel), reads no secret and places no order
//! itself. What it can change is `strategies/*.rhai`, its bot list
//! (`<data_dir>/bots.json`: which addresses it asks) and whether an
//! installed service runs (a live one only after its name is typed), so it
//! guards against other web pages in the same browser: a request must
//! name this server as its `Host` (a DNS-rebinding page can't), an
//! `Origin`, when sent, must be this server, and every write is
//! `application/json` (a cross-site form can't send that without a CORS
//! preflight, which is never granted).
//!
//! It installs as an app like the dashboard ([`api::app`]: manifest and
//! icons; loopback is a secure origin). `--app` opens it in its own window
//! ([`window`]: a Chromium browser's app mode, else the default browser)
//! and stops serving once no page has been open for [`GRACE`]: each open
//! page holds `/api/alive` (a server-sent event stream that never sends),
//! so closing the last window ends the process. That is what the macOS
//! `TradeBot.app` runs (`deploy/app/`).
//!
//! The chart ([`chart`]) draws cached bars (`/api/bars`, paged by range)
//! with TradingView Lightweight Charts ([`api::vendor`], served from here).
//!
//! Backtests run through the same code as `trade-bot backtest`
//! ([`crate::backtest_report`]), on the cache `fetch-data` fills, one at a
//! time. Results are model output, labelled as such on the page.

use crate::config::Venue;
use crate::{BacktestArgs, MarginArg, backtest_report, date, parse_decimal, parse_interval, stats};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bot_core::{Decimal, Symbol};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use strategy::Params;
use tokio::sync::{Mutex, watch};

mod bots;
mod chart;
mod services;
mod window;

/// The page: one static file; its only other script is the chart library,
/// served from here too ([`api::vendor`]), never a CDN.
const PAGE: &str = include_str!("console.html");
/// Largest script the console saves.
const MAX_SCRIPT: usize = 256 * 1024;
/// Most points of an equity curve sent to the page (display only).
const MAX_POINTS: usize = 2000;
/// Most fills listed in a backtest answer (the chart's markers); a run
/// with more lists its first ones and says so in a note.
const MAX_TRADES: usize = 20_000;
/// With `--app`: how long the first window may take to open (a cold
/// browser start) before the console gives up and stops.
const FIRST_WINDOW: Duration = Duration::from_secs(120);
/// With `--app`: how long the console keeps serving after its last page
/// closed. Covers a reload and EventSource's reconnect after a dropped
/// connection (a few seconds).
const GRACE: Duration = Duration::from_secs(30);
/// What the console's manifest names it: `--app` recognises an already
/// running console by it.
const APP_NAME: &str = "trade-bot console";

#[derive(clap::Args)]
pub(crate) struct ConsoleArgs {
    /// Address to serve on; must be loopback.
    #[arg(long, default_value = "127.0.0.1:9186")]
    listen: SocketAddr,
    /// Cached market data (`fetch-data`'s cache).
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
    /// Where script strategies are read and saved.
    #[arg(long, default_value = "strategies")]
    scripts_dir: PathBuf,
    /// Example configs, for each strategy's starting params.
    #[arg(long, default_value = "config/examples")]
    examples_dir: PathBuf,
    /// Open the console in its own window (Chrome, Edge, Brave or Chromium
    /// in app mode, else the default browser) and stop once no window has
    /// had it open for 30 s. A console already serving on `--listen` just
    /// gets a new window.
    #[arg(long)]
    app: bool,
}

/// Shared by every request.
#[derive(Clone)]
pub(crate) struct Console {
    data_dir: PathBuf,
    scripts_dir: PathBuf,
    examples_dir: PathBuf,
    /// Hosts a request may name (`127.0.0.1:<port>`, `localhost:<port>`).
    hosts: Arc<Vec<String>>,
    /// One backtest at a time: they are CPU-bound.
    busy: Arc<Mutex<()>>,
    /// Where market indicators are downloaded from.
    macro_sources: Arc<crate::macro_data::Sources>,
    /// One indicator refresh at a time (a second waits, then reads the
    /// cache the first wrote).
    refreshing: Arc<Mutex<()>>,
    /// How many pages hold `/api/alive` now.
    open_pages: Arc<watch::Sender<usize>>,
    /// The services `trade-bot service` installed, and how to drive them.
    services: Arc<services::Services>,
    /// The last cached series the chart read ([`chart::series`]).
    series: Arc<std::sync::Mutex<chart::SeriesCache>>,
}

/// Serves the console until the process ends (with `--app`: until its
/// last window closed).
pub(crate) async fn run(a: ConsoleArgs) -> anyhow::Result<()> {
    anyhow::ensure!(
        a.listen.ip().is_loopback(),
        "the console serves loopback only ({} is not); use an SSH tunnel to reach it",
        a.listen
    );
    let listener = match tokio::net::TcpListener::bind(a.listen).await {
        Ok(l) => l,
        Err(e) if a.app && e.kind() == std::io::ErrorKind::AddrInUse => {
            if console_at(a.listen).await {
                let url = format!("http://{}/", a.listen);
                println!("console already serving: opening a window on {url}");
                window::open(&url);
                return Ok(());
            }
            return Err(
                anyhow::Error::new(e).context(format!("{} is taken by something else", a.listen))
            );
        }
        Err(e) => return Err(e.into()),
    };
    let addr = listener.local_addr()?;
    let console = Console::new(&a, addr.port());
    let url = format!("http://{addr}/");
    if a.app {
        println!("console: {url}  (local only; places no orders; stops when its window closes)");
        let pages = console.open_pages.subscribe();
        window::open(&url);
        axum::serve(listener, router(console))
            .with_graceful_shutdown(until_closed(pages, FIRST_WINDOW, GRACE))
            .await?;
        println!("console: no window open, stopped");
    } else {
        println!("console: {url}  (local only; places no orders; Ctrl-C stops)");
        axum::serve(listener, router(console)).await?;
    }
    Ok(())
}

/// Whether a trade-bot console serves on `addr` (its manifest answers with
/// the console's name).
async fn console_at(addr: SocketAddr) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return false;
    };
    let url = format!("http://{addr}/app.webmanifest");
    let Ok(r) = client.get(url).send().await else {
        return false;
    };
    let Ok(body) = r.bytes().await else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&body).is_ok_and(|m| m["name"] == APP_NAME)
}

/// Resolves once the console should stop: no page opened within `first`,
/// or `grace` passed with none open after the last one closed. `pages` =
/// how many pages hold `/api/alive`.
async fn until_closed(mut pages: watch::Receiver<usize>, first: Duration, grace: Duration) {
    if !matches!(
        tokio::time::timeout(first, pages.wait_for(|n| *n > 0)).await,
        Ok(Ok(_))
    ) {
        return;
    }
    loop {
        if pages.wait_for(|n| *n == 0).await.is_err() {
            return;
        }
        if !matches!(
            tokio::time::timeout(grace, pages.wait_for(|n| *n > 0)).await,
            Ok(Ok(_))
        ) {
            return;
        }
    }
}

/// One page holding `/api/alive`; counted down when its stream is dropped
/// (the page closed or the connection broke).
struct OpenPage(Arc<watch::Sender<usize>>);

impl OpenPage {
    fn new(count: Arc<watch::Sender<usize>>) -> Self {
        count.send_modify(|n| *n += 1);
        Self(count)
    }
}

impl Drop for OpenPage {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// `/api/alive`: a stream that sends nothing but keep-alive comments and
/// never ends, so the page holding it counts as open while it is.
async fn alive(
    State(c): State<Console>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let page = OpenPage::new(c.open_pages.clone());
    let stream = futures_util::stream::once(async move {
        let _page = page;
        std::future::pending::<Result<Event, std::convert::Infallible>>().await
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

impl Console {
    fn new(a: &ConsoleArgs, port: u16) -> Self {
        Self {
            data_dir: a.data_dir.clone(),
            scripts_dir: a.scripts_dir.clone(),
            examples_dir: a.examples_dir.clone(),
            hosts: Arc::new(vec![
                format!("127.0.0.1:{port}"),
                format!("localhost:{port}"),
                format!("[::1]:{port}"),
            ]),
            busy: Arc::new(Mutex::new(())),
            macro_sources: Arc::new(crate::macro_data::Sources::default()),
            refreshing: Arc::new(Mutex::new(())),
            open_pages: Arc::new(watch::Sender::new(0)),
            services: Arc::new(services::Services::system()),
            series: Arc::default(),
        }
    }
}

fn router(console: Console) -> Router {
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/chart", get(|| async { Html(chart::TERMINAL) }))
        .route("/api/catalog", get(catalog))
        .route("/api/bars", get(chart::bars))
        .route("/api/scripts/{name}", get(read_script).put(save_script))
        .route("/api/examples/{strategy}", get(example_params))
        .route("/api/check", post(check))
        .route("/api/backtest", post(run_backtest))
        .route("/api/lookahead", post(lookahead))
        .route("/api/restart", post(restart))
        .route("/api/config/step", post(config_step))
        .route("/api/macro", get(macro_readings))
        .route("/api/macro/refresh", post(macro_refresh))
        .route("/api/alive", get(alive))
        .route("/api/bots", get(bots::overview))
        .route("/api/bots/list", get(bots::get_list).put(bots::put_list))
        .route("/api/services", get(services::overview))
        .route("/api/services/{name}", post(services::act))
        .merge(api::app::routes(APP_NAME, "console"))
        .merge(api::vendor::routes())
        .layer(middleware::from_fn_with_state(console.clone(), guard))
        .with_state(console)
}

/// An error the page shows as is.
#[derive(Debug)]
struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

fn bad(msg: impl ToString) -> Failure {
    Failure(StatusCode::BAD_REQUEST, msg.to_string())
}

/// The form's fee: blank = `None` (the backtest takes the venue's own fee,
/// as `backtest` without `--fee`), else an exact decimal.
fn optional_fee(text: &str) -> Result<Option<Decimal>, Failure> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(None);
    }
    parse_decimal(t)
        .map(Some)
        .map_err(|e| bad(format!("fee: {e:#}")))
}

/// Refuses requests that didn't come from this console's own page: wrong
/// `Host` (DNS rebinding), foreign `Origin`, or a write that isn't JSON.
async fn guard(State(c): State<Console>, req: Request, next: Next) -> Response {
    match allowed(&c, req.method(), req.headers()) {
        Ok(()) => next.run(req).await,
        Err(f) => f.into_response(),
    }
}

fn allowed(c: &Console, method: &Method, h: &HeaderMap) -> Result<(), Failure> {
    let text = |name| h.get(name).and_then(|v| v.to_str().ok());
    let host = text(header::HOST).unwrap_or_default();
    if !c.hosts.iter().any(|ok| ok == host) {
        return Err(Failure(StatusCode::FORBIDDEN, "unexpected Host".into()));
    }
    if let Some(origin) = text(header::ORIGIN)
        && origin != format!("http://{host}")
    {
        return Err(Failure(StatusCode::FORBIDDEN, "foreign Origin".into()));
    }
    if (method == Method::POST || method == Method::PUT)
        && !text(header::CONTENT_TYPE).is_some_and(|t| t.starts_with("application/json"))
    {
        return Err(Failure(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "writes must be application/json".into(),
        ));
    }
    Ok(())
}

/// A script name: lowercase letters, digits, `_`, at most 64; the file is
/// `<scripts_dir>/<name>.rhai`. Nothing else can be read or written.
fn script_path(c: &Console, name: &str) -> Result<PathBuf, Failure> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !ok {
        return Err(bad(
            "a script name is lowercase letters, digits and _ (at most 64)",
        ));
    }
    Ok(c.scripts_dir.join(format!("{name}.rhai")))
}

#[derive(Serialize)]
struct Catalog {
    /// Built-in strategies (registered names, the script runtimes `rhai`
    /// and `lua` excluded: the console edits and runs Rhai scripts only).
    strategies: Vec<String>,
    /// Script names in the scripts directory.
    scripts: Vec<String>,
    /// Whether this build runs scripts (cargo feature `rhai`).
    rhai: bool,
    /// Cached series a backtest can use (venues' own bars).
    data: Vec<Series>,
    /// Cached series of data sources (`backtest --source`; `venue` = the
    /// source's id).
    sources: Vec<Series>,
    /// Cached venue instruments (filters), by venue: what a backtest on a
    /// source's bars can trade.
    instruments: Vec<CachedInstrument>,
}

#[derive(Serialize, PartialEq, Debug)]
struct CachedInstrument {
    venue: String,
    symbol: String,
}

#[derive(Serialize, PartialEq, Debug)]
struct Series {
    venue: String,
    symbol: String,
    interval: String,
}

async fn catalog(State(c): State<Console>) -> Json<Catalog> {
    let names = strategy::names();
    let mut scripts: Vec<String> = files(&c.scripts_dir)
        .into_iter()
        .filter_map(|f| f.strip_suffix(".rhai").map(str::to_owned))
        .collect();
    scripts.sort();
    Json(Catalog {
        strategies: names
            .iter()
            .filter(|n| !matches!(**n, "rhai" | "lua"))
            .map(|n| (*n).to_owned())
            .collect(),
        scripts,
        rhai: names.contains(&"rhai"),
        data: cached_series(&c.data_dir),
        sources: source_series(&c.data_dir),
        instruments: cached_instruments(&c.data_dir),
    })
}

/// Whether a cache directory name is a venue (`klines/tiingo` is a data
/// source's, not a venue's).
fn is_venue(name: &str) -> bool {
    serde_json::from_value::<Venue>(serde_json::Value::String(name.to_owned())).is_ok()
}

/// Every `instruments/<venue>/<SYMBOL>.json` under `data_dir`.
fn cached_instruments(data_dir: &Path) -> Vec<CachedInstrument> {
    let root = data_dir.join("instruments");
    let mut out = Vec::new();
    for venue in files(&root).into_iter().filter(|v| is_venue(v)) {
        for f in files(&root.join(&venue)) {
            if let Some(symbol) = f.strip_suffix(".json") {
                out.push(CachedInstrument {
                    venue: venue.clone(),
                    symbol: symbol.to_owned(),
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.venue, &a.symbol).cmp(&(&b.venue, &b.symbol)));
    out
}

/// The cached series of every data source ([`crate::sources::Source`]).
fn source_series(data_dir: &Path) -> Vec<Series> {
    let names: Vec<String> = [
        crate::sources::Source::Tiingo,
        crate::sources::Source::Alpaca,
    ]
    .iter()
    .map(|s| s.id().to_string())
    .collect();
    all_series(data_dir)
        .into_iter()
        .filter(|s| names.contains(&s.venue))
        .collect()
}

/// File names in `dir` (none if it can't be read).
fn files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Every `klines/<venue>/<SYMBOL>-<interval>.jsonl` under `data_dir`,
/// venues only.
fn cached_series(data_dir: &Path) -> Vec<Series> {
    all_series(data_dir)
        .into_iter()
        .filter(|s| is_venue(&s.venue))
        .collect()
}

/// Every `klines/<dir>/<SYMBOL>-<interval>.jsonl` under `data_dir`.
fn all_series(data_dir: &Path) -> Vec<Series> {
    let root = data_dir.join("klines");
    let mut out = Vec::new();
    for venue in files(&root) {
        for f in files(&root.join(&venue)) {
            let Some(stem) = f.strip_suffix(".jsonl") else {
                continue;
            };
            if let Some((symbol, interval)) = stem.rsplit_once('-') {
                out.push(Series {
                    venue: venue.clone(),
                    symbol: symbol.to_owned(),
                    interval: interval.to_owned(),
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.venue, &a.symbol, &a.interval).cmp(&(&b.venue, &b.symbol, &b.interval)));
    out
}

#[derive(Serialize, Deserialize)]
struct ScriptText {
    text: String,
}

async fn read_script(
    State(c): State<Console>,
    UrlPath(name): UrlPath<String>,
) -> Result<Json<ScriptText>, Failure> {
    let path = script_path(&c, &name)?;
    let text = std::fs::read_to_string(&path)
        .map_err(|_| Failure(StatusCode::NOT_FOUND, format!("no script {name}")))?;
    Ok(Json(ScriptText { text }))
}

async fn save_script(
    State(c): State<Console>,
    UrlPath(name): UrlPath<String>,
    Json(body): Json<ScriptText>,
) -> Result<StatusCode, Failure> {
    let path = script_path(&c, &name)?;
    if body.text.len() > MAX_SCRIPT {
        return Err(bad("script larger than 256 KiB"));
    }
    std::fs::create_dir_all(&c.scripts_dir)
        .and_then(|()| std::fs::write(&path, body.text))
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, format!("saving: {e}")))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct ExampleParams {
    /// The example's `[strategy.params]` as TOML; empty without one.
    params: String,
}

/// A built-in's params from `config/examples/<strategy>.toml`, as a
/// starting point the page edits.
async fn example_params(
    State(c): State<Console>,
    UrlPath(name): UrlPath<String>,
) -> Result<Json<ExampleParams>, Failure> {
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        return Err(bad("not a strategy name"));
    }
    let path = c.examples_dir.join(format!("{name}.toml"));
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(Json(ExampleParams {
            params: String::new(),
        }));
    };
    let table: toml::Table = text.parse().map_err(|e| bad(format!("{name}.toml: {e}")))?;
    let params = table
        .get("strategy")
        .and_then(|s| s.get("params"))
        .and_then(toml::Value::as_table)
        .map(|t| toml::to_string(t).unwrap_or_default())
        .unwrap_or_default();
    Ok(Json(ExampleParams { params }))
}

/// Which strategy a request means: a built-in by name, or a script by
/// name (run as `rhai` with `script` set to its file).
#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    script: Option<String>,
    /// The strategy's params as TOML (money as strings).
    #[serde(default)]
    params: String,
}

fn resolve(c: &Console, choice: &Choice) -> Result<(String, Params), Failure> {
    resolve_in(c, choice, &[])
}

/// [`resolve`], with bare symbols in the params naming instruments of
/// `universe` (`crate::symbols`).
fn resolve_in(
    c: &Console,
    choice: &Choice,
    universe: &[bot_core::InstrumentId],
) -> Result<(String, Params), Failure> {
    let (name, text) = match (&choice.strategy, &choice.script) {
        (Some(s), None) => (s.clone(), choice.params.clone()),
        (None, Some(script)) => {
            let path = script_path(c, script)?;
            let path = toml::Value::String(path.display().to_string());
            (
                "rhai".to_owned(),
                format!("script = {path}\n{}", choice.params),
            )
        }
        _ => return Err(bad("name a strategy or a script")),
    };
    let mut table: toml::Table = text.parse().map_err(bad)?;
    crate::symbols::qualify_params(&mut table, universe).map_err(|e| bad(format!("{e:#}")))?;
    Ok((name, Params::new(table)))
}

#[derive(Serialize)]
struct Checked {
    ok: bool,
    error: Option<String>,
}

#[derive(Deserialize)]
struct CheckRequest {
    #[serde(flatten)]
    choice: Choice,
    /// The venue and symbols picked on the page, so bare symbols in the
    /// params resolve as a backtest would.
    #[serde(default)]
    venue: Option<Venue>,
    #[serde(default)]
    symbols: Vec<String>,
}

/// Builds the strategy from its params (a script: compiles it and runs
/// its `check_params`), as a run would at start.
async fn check(
    State(c): State<Console>,
    Json(r): Json<CheckRequest>,
) -> Result<Json<Checked>, Failure> {
    let universe = match r.venue {
        Some(v) => {
            crate::symbols::qualify(&r.symbols, &v.id()).map_err(|e| bad(format!("{e:#}")))?
        }
        None => Vec::new(),
    };
    let (name, params) = resolve_in(&c, &r.choice, &universe)?;
    Ok(Json(match strategy::build(&name, &params) {
        Ok(_) => Checked {
            ok: true,
            error: None,
        },
        Err(e) => Checked {
            ok: false,
            error: Some(e.to_string()),
        },
    }))
}

#[derive(Deserialize)]
struct BacktestRequest {
    #[serde(flatten)]
    choice: Choice,
    venue: Venue,
    symbols: Vec<String>,
    interval: String,
    /// `YYYY-MM-DD` (UTC), as the CLI.
    from: String,
    to: String,
    /// Money and rates as strings (invariant 1).
    initial_cash: String,
    /// Blank: the venue's own fee (see `backtest --fee`).
    #[serde(default)]
    fee: String,
    slippage_bps: String,
    #[serde(default)]
    history_len: Option<usize>,
    /// Buy-and-hold this symbol with the same cash and costs, as the
    /// yardstick; `None`: no benchmark.
    #[serde(default)]
    benchmark: Option<String>,
    /// Quote the benchmark buys with (`backtest --benchmark-amount`,
    /// decimal text); `None` or empty: 99% of the cash.
    #[serde(default)]
    benchmark_amount: Option<String>,
    /// The benchmark's leverage on a perpetual venue
    /// (`--benchmark-leverage`); `None`: the run's.
    #[serde(default)]
    benchmark_leverage: Option<u32>,
    /// `binance-usdm` only.
    #[serde(default)]
    leverage: Option<u32>,
    /// Market-wide series to replay (`backtest --indicators`).
    #[serde(default)]
    indicators: Vec<String>,
    /// Rate series for Sharpe over it (`backtest --risk-free`), applied to
    /// the benchmark too; `None`: over zero only.
    #[serde(default)]
    risk_free: Option<String>,
    /// Rate idle cash earns (`backtest --cash-interest`), applied to the
    /// benchmark too; `None` or empty: none.
    #[serde(default)]
    cash_interest: Option<String>,
    /// Share of that rate (`--cash-share`, decimal text); `None`: 1.
    #[serde(default)]
    cash_share: Option<String>,
    /// Stocks whose SEC 8-Ks to replay (`backtest --filings`); empty: none.
    #[serde(default)]
    filings: Vec<String>,
    /// `--filing-window-days`; `None`: 365.
    #[serde(default)]
    filing_window_days: Option<u64>,
    /// `--listing-gate`: item 3.01 gates too.
    #[serde(default)]
    listing_gate: bool,
    /// `--exit-on-bankruptcy`.
    #[serde(default)]
    exit_on_bankruptcy: bool,
    /// Quote stablecoins to watch (`--depeg`); empty: none.
    #[serde(default)]
    depeg: Vec<String>,
    /// `--depeg-threshold` (decimal text); `None` or empty: 0.02.
    #[serde(default)]
    depeg_threshold: Option<String>,
    /// `--depeg-bars`; `None`: 2.
    #[serde(default)]
    depeg_bars: Option<usize>,
    /// `--depeg-exit`.
    #[serde(default)]
    depeg_exit: bool,
    /// `--depeg-exit-to` (a whitelisted symbol); `None` or empty: none.
    #[serde(default)]
    depeg_exit_to: Option<String>,
    /// `backtest --bootstrap`: resamples (100..=100,000); `None`: none.
    #[serde(default)]
    bootstrap: Option<u32>,
    /// `backtest --cost-sweep` (needs `benchmark`).
    #[serde(default)]
    cost_sweep: bool,
    /// `backtest --regimes`: by the benchmark symbol, else the first.
    #[serde(default)]
    regimes: bool,
    /// `backtest --source`: the bars' data source; `None`: the venue's.
    #[serde(default)]
    source: Option<crate::sources::Source>,
    /// `--source-symbol` pairs, `SPY.RTH=SPY`, comma-separated; empty:
    /// the default tickers.
    #[serde(default)]
    source_symbols: String,
}

/// `--source` + `--source-symbol` as `backtest` parses them, from a page's
/// source and comma-separated `V=T` pairs; `only` keeps the mapping of that
/// one symbol. Shared by the backtest and the chart's bars, so both read
/// the same series.
fn source_args(
    source: Option<crate::sources::Source>,
    pairs_text: &str,
    only: Option<&str>,
) -> Result<crate::sources::SourceArgs, Failure> {
    let mut pairs = Vec::new();
    for p in pairs_text
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        pairs.push(crate::sources::parse_pair(p).map_err(|e| bad(format!("{e:#}")))?);
    }
    if let Some(o) = only {
        pairs.retain(|(v, _)| v.as_str().eq_ignore_ascii_case(o));
    }
    if source.is_none() && !pairs.is_empty() {
        return Err(bad("source symbols need a source"));
    }
    Ok(crate::sources::SourceArgs {
        source,
        source_symbol: pairs,
    })
}

impl BacktestRequest {
    /// The source flags as `backtest` parses them; `only` keeps the
    /// mapping of that one symbol (the benchmark's universe).
    fn source(&self, only: Option<&str>) -> Result<crate::sources::SourceArgs, Failure> {
        source_args(self.source, &self.source_symbols, only)
    }

    /// The guard flags as `backtest` parses them. `only` keeps the filings
    /// of that one symbol (the benchmark's universe), else all, and drops
    /// the depeg exit (`crate::benchmark_args`: a hold is never exited, and
    /// the exit pair isn't in its universe).
    fn guards(&self, only: Option<&str>) -> Result<crate::GuardArgs, Failure> {
        let words = |v: &[String]| -> Vec<String> {
            v.iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        };
        let filings = words(&self.filings)
            .into_iter()
            .filter(|k| {
                only.is_none_or(|sym| {
                    k.rsplit(':')
                        .next()
                        .is_some_and(|s| s.eq_ignore_ascii_case(sym))
                })
            })
            .collect();
        Ok(crate::GuardArgs {
            filings,
            filing_window_days: self.filing_window_days,
            listing_gate: self.listing_gate,
            exit_on_bankruptcy: self.exit_on_bankruptcy,
            depeg: words(&self.depeg),
            depeg_threshold: self
                .depeg_threshold
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| parse_decimal(s).map_err(|e| bad(format!("depeg threshold: {e:#}"))))
                .transpose()?,
            depeg_bars: self.depeg_bars,
            depeg_exit: self.depeg_exit && only.is_none(),
            depeg_exit_to: self
                .depeg_exit_to
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && only.is_none())
                .map(str::to_owned),
        })
    }
}

/// One run's figures for the page; money and ratios as exact strings.
#[derive(Serialize)]
struct Outcome {
    final_equity: String,
    return_pct: String,
    max_drawdown_pct: String,
    sharpe: Option<String>,
    /// Sharpe over the requested risk-free rate, if one was.
    excess_sharpe: Option<String>,
    sortino: Option<String>,
    /// Share of the run spent holding a position, %.
    exposure_pct: Option<String>,
    /// Compound annual growth, % (none under the report's minimum span).
    cagr_pct: Option<String>,
    calmar: Option<String>,
    /// Longest time under water, days.
    longest_drawdown_days: String,
    profit_factor: Option<String>,
    /// Mean realized P&L per closed trade, quote.
    expectancy: Option<String>,
    /// Traded notional / mean equity per year (×).
    turnover: Option<String>,
    /// One-day historical VaR / CVaR at 95%, % of equity (loss positive).
    var_95_pct: Option<String>,
    cvar_95_pct: Option<String>,
    fees: String,
    /// Interest credited on idle cash, if a rate was asked for.
    cash_interest: Option<String>,
    /// Against the benchmark run (strategy column only).
    beta: Option<String>,
    correlation: Option<String>,
    /// Probabilistic Sharpe ratio against 0 ([`stats::SharpeConfidence`]).
    psr: Option<String>,
    /// Minimum track record at 95%: `N steps (~D days)`, or why none.
    min_track_record: Option<String>,
    /// Block-bootstrap 5–95% ranges (`lo to hi`), if asked for
    /// ([`stats::Bootstrap`]).
    return_range: Option<String>,
    sharpe_range: Option<String>,
    max_drawdown_range: Option<String>,
    /// Strategy minus benchmark, paired steps: `value (5–95%: lo to hi)`
    /// (strategy column only).
    minus_benchmark_return: Option<String>,
    minus_benchmark_sharpe: Option<String>,
    minus_benchmark_max_drawdown: Option<String>,
    /// Total return with fees and slippage × 0, × 0.5, × 2 (`--cost-sweep`;
    /// × 1 is `return_pct`).
    return_cost_0: Option<String>,
    return_cost_half: Option<String>,
    return_cost_2: Option<String>,
    /// Where the edge over the benchmark ends (strategy column only).
    cost_break_even: Option<String>,
    /// Return per market regime vs holding, share of time
    /// ([`stats::RegimeRow::text`]; strategy column only).
    regime_bull: Option<String>,
    regime_bear: Option<String>,
    regime_sideways: Option<String>,
    regime_unknown: Option<String>,
    fills: usize,
    closed_trades: usize,
    win_rate_pct: Option<String>,
    rejected_signals: usize,
    /// (close time ms, equity), thinned to at most `MAX_POINTS`.
    curve: Vec<(i64, String)>,
    /// (close time ms, drawdown % below the running peak), at the same
    /// points as `curve`; the peak starts at the initial cash and runs over
    /// every point, kept or thinned out (as `max_drawdown_pct`).
    drawdown: Vec<(i64, String)>,
    /// Every fill, in ledger order (at most `MAX_TRADES`).
    trades: Vec<chart::Trade>,
    notes: Vec<String>,
}

#[derive(Serialize)]
struct BacktestReply {
    strategy: Outcome,
    /// The lines the strategy decides by, per instrument of the universe
    /// ([`chart::overlay_lines`]); empty for a strategy without any.
    overlays: Vec<chart::Line>,
    benchmark: Option<Outcome>,
    /// Why the benchmark couldn't run (the strategy's result stands).
    benchmark_error: Option<String>,
}

async fn run_backtest(
    State(c): State<Console>,
    Json(r): Json<BacktestRequest>,
) -> Result<Json<BacktestReply>, Failure> {
    let Ok(_one) = c.busy.try_lock() else {
        return Err(Failure(
            StatusCode::CONFLICT,
            "a backtest is already running".into(),
        ));
    };
    let (name, params) = resolve(&c, &r.choice)?;
    // `bench`: the benchmark run, whose universe is its one symbol: only
    // that symbol's filings apply to it (the same gates, the same data).
    let args =
        |strategy: String, symbols: &[String], bench: bool| -> Result<BacktestArgs, Failure> {
            let only = bench.then(|| symbols.first().map(String::as_str)).flatten();
            Ok(BacktestArgs {
                strategy,
                venue: r.venue,
                params: None,
                symbol: symbols
                    .iter()
                    .map(|s| Symbol::new(s).map_err(bad))
                    .collect::<Result<_, _>>()?,
                interval: parse_interval(&r.interval).map_err(bad)?,
                from: date::parse(&r.from).map_err(bad)?,
                to: date::parse(&r.to).map_err(bad)?,
                initial_cash: parse_decimal(&r.initial_cash).map_err(|e| bad(format!("{e:#}")))?,
                fee: optional_fee(&r.fee)?,
                slippage_bps: parse_decimal(&r.slippage_bps).map_err(|e| bad(format!("{e:#}")))?,
                slippage_extended_bps: None,
                slippage_overnight_bps: None,
                delistings: None,
                splits: None,
                dividends: None,
                dividend_tax: Decimal::new(3, 1),
                max_volume_share: None,
                max_gap_hours: None,
                earn_ratio: None,
                earn_apr: None,
                delist_exit_hours: 24,
                kill_drawdown: None,
                daily_loss: None,
                daily_loss_flatten: false,
                stale_after_bars: None,
                max_exposure: None,
                group: Vec::new(),
                perp_symbol: Vec::new(),
                perp_cash: None,
                perp_fee: Decimal::new(5, 4),
                history_len: r.history_len.unwrap_or(500),
                data_dir: c.data_dir.clone(),
                leverage: r.leverage,
                margin: MarginArg::Isolated,
                cfd: false,
                clearance: None,
                guards: r.guards(only)?,
                stats: Default::default(),
                cost_scale: Decimal::ONE,
                source: r.source(only)?,
                indicators: r.indicators.clone(),
                risk_free: r.risk_free.clone().filter(|k| !k.trim().is_empty()),
                cash_interest: r.cash_interest.clone().filter(|k| !k.trim().is_empty()),
                cash_share: r
                    .cash_share
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| parse_decimal(s).map_err(|e| bad(format!("cash share: {e:#}"))))
                    .transpose()?,
            })
        };
    if r.symbols.is_empty() {
        return Err(bad("pick at least one symbol"));
    }
    let resamples = match r.bootstrap {
        None => None,
        Some(n @ 100..=100_000) => Some(n as usize),
        Some(_) => return Err(bad("bootstrap resamples must be in 100..=100000")),
    };
    if r.cost_sweep && r.benchmark.is_none() {
        return Err(bad("the cost sweep compares with the benchmark: pick one"));
    }
    let amount = r
        .benchmark_amount
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| parse_decimal(s).map_err(|e| bad(format!("benchmark amount: {e:#}"))))
        .transpose()?;
    let main = args(name, &r.symbols, false)?;
    let (report, notes) = backtest_report(&main, params.clone())
        .await
        .map_err(|e| bad(format!("{e:#}")))?;
    let mut strategy = outcome(&report, notes);
    if r.regimes {
        let mut by = main.clone();
        if let Some(b) = &r.benchmark {
            by.stats.benchmark = Some(Symbol::new(b).map_err(bad)?);
        }
        let split = crate::regimes(&by, &report).map_err(|e| bad(format!("regimes: {e:#}")))?;
        for row in &split.rows {
            let text = Some(row.text());
            match row.regime {
                stats::Regime::Bull => strategy.regime_bull = text,
                stats::Regime::Bear => strategy.regime_bear = text,
                stats::Regime::Sideways => strategy.regime_sideways = text,
                stats::Regime::Unknown => strategy.regime_unknown = text,
            }
        }
        strategy.notes.push(format!(
            "regimes: {}'s trailing {}-day return at each step's start, bull above +{}%, bear \
             below the negative, else sideways; unknown = under {} days of its history",
            split.asset,
            split.days,
            (split.band * Decimal::ONE_HUNDRED).normalize(),
            split.days
        ));
    }
    if let Some(n) = resamples {
        let b = stats::Bootstrap::of(&report.equity_curve, n, stats::SEED);
        if let Some(b) = &b {
            strategy.notes.push(format!("5–95% ranges: {}", b.method()));
        }
        with_ranges(&mut strategy, b.as_ref());
    }
    let overlays = overlays(&c, &r, &mut strategy.notes)?;
    let (benchmark, benchmark_error) = match &r.benchmark {
        None => (None, None),
        Some(sym) => {
            let mut b = args("buy_and_hold".into(), std::slice::from_ref(sym), true)?;
            crate::with_benchmark_leverage(&mut b, r.benchmark_leverage)
                .map_err(|e| bad(format!("{e:#}")))?;
            match crate::benchmark_params(&b, amount) {
                Err(e) => (None, Some(format!("{e:#}"))),
                Ok(p) => match backtest_report(&b, p).await {
                    Ok((rep, notes)) => {
                        if let Some(rel) = report.versus(&rep) {
                            strategy.beta = Some(fixed(rel.beta, 2));
                            strategy.correlation = Some(fixed(rel.correlation, 2));
                        }
                        let mut bench = outcome(&rep, notes);
                        if let Some(n) = resamples {
                            let b = stats::Bootstrap::of(&rep.equity_curve, n, stats::SEED);
                            with_ranges(&mut bench, b.as_ref());
                            if let Some(v) = stats::Bootstrap::versus(
                                &report.equity_curve,
                                &rep.equity_curve,
                                n,
                                stats::SEED,
                            ) {
                                strategy.minus_benchmark_return = Some(v.return_text());
                                strategy.minus_benchmark_sharpe = Some(v.sharpe_text());
                                strategy.minus_benchmark_max_drawdown = Some(v.drawdown_text(true));
                            }
                        }
                        (Some(bench), None)
                    }
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
            }
        }
    };
    let mut benchmark = benchmark;
    if let (true, Some(sym), Some(bench)) = (r.cost_sweep, &r.benchmark, benchmark.as_mut()) {
        let sym = Symbol::new(sym).map_err(bad)?;
        // The sweep's benchmark is sized as the one above.
        let mut swept = main.clone();
        swept.stats.benchmark = Some(sym.clone());
        swept.stats.benchmark_amount = amount;
        swept.stats.benchmark_leverage = r.benchmark_leverage;
        let sweep = crate::cost_sweep::run(&swept, &params, &sym)
            .await
            .map_err(|e| bad(format!("cost sweep: {e:#}")))?;
        for (k, s, b) in [
            (
                Decimal::ZERO,
                &mut strategy.return_cost_0,
                &mut bench.return_cost_0,
            ),
            (
                Decimal::new(5, 1),
                &mut strategy.return_cost_half,
                &mut bench.return_cost_half,
            ),
            (
                Decimal::TWO,
                &mut strategy.return_cost_2,
                &mut bench.return_cost_2,
            ),
        ] {
            if let Some((sr, br)) = sweep.at(k) {
                (*s, *b) = (Some(sr), Some(br));
            }
        }
        strategy.cost_break_even = Some(sweep.verdict_text());
    }
    Ok(Json(BacktestReply {
        strategy,
        overlays,
        benchmark,
        benchmark_error,
    }))
}

/// The strategy's chart lines on each symbol of the request, over the
/// backtest's range (see [`chart::overlay_lines`]). A symbol whose range
/// is too long gets none and a note.
fn overlays(
    c: &Console,
    r: &BacktestRequest,
    notes: &mut Vec<String>,
) -> Result<Vec<chart::Line>, Failure> {
    let ids =
        crate::symbols::qualify(&r.symbols, &r.venue.id()).map_err(|e| bad(format!("{e:#}")))?;
    let (name, params) = resolve_in(c, &r.choice, &ids)?;
    let Ok(s) = strategy::build(&name, &params) else {
        return Ok(Vec::new()); // the backtest itself said why
    };
    let interval = parse_interval(&r.interval).map_err(bad)?;
    let (from, to) = (
        date::parse(&r.from).map_err(bad)?.as_millis(),
        date::parse(&r.to).map_err(bad)?.as_millis(),
    );
    // The bars the backtest read: a source's, re-cut, when it had one.
    let source = r.source(None)?;
    let mut out = Vec::new();
    for id in &ids {
        let all = chart::series(c, r.venue, id, interval, &source)?;
        match chart::overlay_lines(s.as_ref(), id, &all, from, to, r.history_len.unwrap_or(500)) {
            Some(lines) => out.extend(lines),
            None => notes.push(format!(
                "chart: {id} has more than {} bars in range: no strategy lines drawn",
                chart::MAX_OVERLAY_BARS
            )),
        }
    }
    Ok(out)
}

/// Cut points the console's property checks try (a backtest or two each).
const CHECK_CUTS: usize = 10;

/// The outcome of a property check (lookahead or restart).
#[derive(Serialize)]
struct CheckReply {
    passed: bool,
    /// Cut points compared.
    cuts: usize,
    /// Whether the pass tested anything: lookahead, the rewrite changed a
    /// later fill; restart, a cut was taken while holding a position.
    meaningful: bool,
    /// What failed.
    error: Option<String>,
}

/// What both property checks run on: the request's strategy, its cached
/// decision bars (no warm-up), costs and engine settings.
struct CheckInput {
    name: String,
    params: strategy::Params,
    instruments: Vec<bot_core::Instrument>,
    candles: Vec<bot_core::Candle>,
    /// Market-wide series replayed beside the candles (`indicators`).
    events: Vec<bot_core::MarketEvent>,
    paper: backtest::PaperConfig,
    config: engine::EngineConfig,
}

fn check_input(c: &Console, r: &BacktestRequest) -> Result<CheckInput, Failure> {
    let venue = r.venue.id();
    let ids: Vec<bot_core::InstrumentId> = r
        .symbols
        .iter()
        .map(|s| {
            Ok(bot_core::InstrumentId::new(
                venue.clone(),
                Symbol::new(s).map_err(bad)?,
            ))
        })
        .collect::<Result<_, Failure>>()?;
    if ids.is_empty() {
        return Err(bad("pick at least one symbol"));
    }
    let (name, params) = resolve_in(c, &r.choice, &ids)?;
    // Blank: no fee. These checks compare a run with itself (cut and
    // uninterrupted, or future rewritten), so the fee doesn't decide them.
    let fee = optional_fee(&r.fee)?.unwrap_or_default();
    let quote_fee = matches!(
        r.venue,
        Venue::Etoro | Venue::BinanceUsdm | Venue::Hyperliquid
    );
    let fees = exchange::paper::RateFee::new(
        fee,
        fee,
        if quote_fee {
            exchange::paper::FeeAsset::Quote
        } else {
            exchange::paper::FeeAsset::Received
        },
    )
    .ok_or_else(|| bad("fee must be in [0, 1)"))?;
    let paper = backtest::PaperConfig {
        fees,
        slippage: exchange::paper::BpsSlippage::new(
            parse_decimal(&r.slippage_bps).map_err(|e| bad(format!("{e:#}")))?,
        )
        .ok_or_else(|| bad("slippage must be >= 0"))?,
        initial_cash: bot_core::Notional::new(
            parse_decimal(&r.initial_cash).map_err(|e| bad(format!("{e:#}")))?,
        ),
    };
    let dir = r
        .source(None)?
        .data_dir(
            backtest::DataDir::new(c.data_dir.clone()),
            r.venue,
            &ids,
            parse_interval(&r.interval).map_err(bad)?,
            &mut Vec::new(),
        )
        .map_err(|e| bad(format!("{e:#}")))?;
    let cached = backtest::BacktestProvider::from_cache(
        &dir,
        &ids,
        parse_interval(&r.interval).map_err(bad)?,
        date::parse(&r.from).map_err(bad)?,
        date::parse(&r.to).map_err(bad)?,
        paper,
    )
    .map_err(bad)?;
    let mut events = if r.indicators.is_empty() {
        Vec::new()
    } else {
        let to = date::parse(&r.to).map_err(bad)?;
        crate::macro_data::events(&c.data_dir, &r.indicators, to)
            .map_err(|e| bad(format!("{e:#}")))?
            .0
    };
    // Filings and depegs as `backtest_report` replays them, so the check
    // sees the gates the backtest ran with.
    let guards = r.guards(None)?;
    events.extend(
        guards
            .events(&c.data_dir, &ids)
            .map_err(|e| bad(format!("{e:#}")))?
            .0,
    );
    events.sort_by_key(bot_core::MarketEvent::ts);
    let depeg = guards.depeg_gate(&ids).map_err(|e| bad(format!("{e:#}")))?;
    Ok(CheckInput {
        name,
        params,
        instruments: cached.instruments().to_vec(),
        candles: cached.candles().to_vec(),
        events,
        paper,
        config: engine::EngineConfig {
            whitelist: ids,
            history_len: r.history_len.unwrap_or(500),
            filings: guards.filing_gate(),
            depeg,
            ..Default::default()
        },
    })
}

/// `backtest::check_lookahead` on the request (see [`check_input`]) at
/// `CHECK_CUTS` cut points.
async fn lookahead(
    State(c): State<Console>,
    Json(r): Json<BacktestRequest>,
) -> Result<Json<CheckReply>, Failure> {
    let Ok(_one) = c.busy.try_lock() else {
        return Err(Failure(
            StatusCode::CONFLICT,
            "a backtest is already running".into(),
        ));
    };
    crate::macro_data::fetch_missing(
        &crate::macro_data::Sources::default(),
        &c.data_dir,
        &r.indicators,
    )
    .await
    .map_err(|e| bad(format!("{e:#}")))?;
    let ids =
        crate::symbols::qualify(&r.symbols, &r.venue.id()).map_err(|e| bad(format!("{e:#}")))?;
    r.guards(None)?
        .fetch_missing(&c.data_dir, &ids, date::parse(&r.to).map_err(bad)?)
        .await
        .map_err(|e| bad(format!("{e:#}")))?;
    let i = check_input(&c, &r)?;
    let checked = backtest::check_lookahead_with_events(
        &i.instruments,
        &i.candles,
        &i.events,
        i.paper,
        &|_| strategy::build(&i.name, &i.params),
        &i.params,
        &i.config,
        CHECK_CUTS,
    )
    .await;
    Ok(Json(match checked {
        Ok(rep) => CheckReply {
            passed: true,
            cuts: rep.cuts,
            meaningful: rep.future_mattered,
            error: None,
        },
        Err(backtest::LookaheadError::Changed { cut, what }) => CheckReply {
            passed: false,
            cuts: 0,
            meaningful: true,
            error: Some(format!(
                "{what} up to {} changed when only later candles did: the strategy reads ahead",
                date::format(cut)
            )),
        },
        Err(e) => return Err(bad(e)),
    }))
}

/// `backtest::check_restart` on the request (see [`check_input`]) at up to
/// `CHECK_CUTS` cut points.
async fn restart(
    State(c): State<Console>,
    Json(r): Json<BacktestRequest>,
) -> Result<Json<CheckReply>, Failure> {
    let Ok(_one) = c.busy.try_lock() else {
        return Err(Failure(
            StatusCode::CONFLICT,
            "a backtest is already running".into(),
        ));
    };
    let i = check_input(&c, &r)?;
    let checked = backtest::check_restart(
        &i.instruments,
        &i.candles,
        i.paper,
        &|_| strategy::build(&i.name, &i.params),
        &i.params,
        &i.config,
        CHECK_CUTS,
    )
    .await;
    Ok(Json(match checked {
        Ok(rep) => CheckReply {
            passed: true,
            cuts: rep.cuts,
            meaningful: rep.while_holding > 0,
            error: None,
        },
        Err(backtest::RestartError::Changed { cut, .. }) => CheckReply {
            passed: false,
            cuts: 0,
            meaningful: true,
            error: Some(format!(
                "restarting after {} from saved state changed the fills: save_state / restore \
                 loses something the decisions depend on",
                date::format(cut)
            )),
        },
        Err(backtest::RestartError::NoIdleCut) => CheckReply {
            passed: false,
            cuts: 0,
            meaningful: false,
            error: Some("no cut point without a working order: nothing comparable".into()),
        },
        Err(e) => return Err(bad(e)),
    }))
}

/// `d` with exactly `dp` decimals, rounded half away from zero (3.017991
/// → "3.02", -0.125 → "-0.13"). `Decimal`'s own `{:.2}` cuts the digits
/// off instead (3.017991 → "3.01"), which reads a drawdown or return as
/// smaller than it was.
fn fixed(d: Decimal, dp: u32) -> String {
    let mut r = d.round_dp_with_strategy(dp, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
    if r.is_zero() {
        r.set_sign_positive(true); // -0.001 → "0.00", not "-0.00"
    }
    format!("{r:.prec$}", prec = dp as usize)
}

/// Sets `o`'s bootstrap ranges from `b` (none: under 2 returns).
fn with_ranges(o: &mut Outcome, b: Option<&stats::Bootstrap>) {
    let Some(b) = b else { return };
    o.return_range = b.total_return.range_text(stats::signed_pct);
    o.sharpe_range = b.sharpe.range_text(stats::ratio);
    o.max_drawdown_range = b.max_drawdown.range_text(stats::pct);
}

fn outcome(r: &backtest::Report, notes: Vec<String>) -> Outcome {
    let hundred = Decimal::ONE_HUNDRED;
    let initial = r.initial_cash.get();
    let ret = if initial.is_zero() {
        Decimal::ZERO
    } else {
        (r.final_equity.get() / initial - Decimal::ONE) * hundred
    };
    let (curve, drawdown) = chart::curves(r, MAX_POINTS);
    let mut notes = notes;
    if r.trades.len() > MAX_TRADES {
        notes.push(format!(
            "chart: the first {MAX_TRADES} of {} fills are marked",
            r.trades.len()
        ));
    }
    let trades = r.trades.iter().take(MAX_TRADES).map(chart::trade).collect();
    let confidence = stats::SharpeConfidence::of(&r.equity_curve);
    Outcome {
        final_equity: fixed(r.final_equity.get(), 2),
        return_pct: fixed(ret, 2),
        max_drawdown_pct: fixed(r.max_drawdown * hundred, 2),
        sharpe: r.sharpe.map(|s| fixed(s, 2)),
        excess_sharpe: r.excess_sharpe.map(|s| fixed(s, 2)),
        sortino: r.sortino.map(|s| fixed(s, 2)),
        exposure_pct: r.exposure.map(|x| fixed(x * hundred, 1)),
        cagr_pct: r.cagr.map(|c| fixed(c * hundred, 2)),
        calmar: r.calmar.map(|c| fixed(c, 2)),
        longest_drawdown_days: fixed(r.longest_drawdown_days, 1),
        profit_factor: r.profit_factor.map(|p| fixed(p, 2)),
        expectancy: r.expectancy.map(|e| fixed(e.get(), 2)),
        turnover: r.turnover.map(|t| fixed(t, 2)),
        var_95_pct: r.var_95.map(|v| fixed(v * hundred, 2)),
        cvar_95_pct: r.cvar_95.map(|v| fixed(v * hundred, 2)),
        fees: fixed(r.fees.get(), 2),
        cash_interest: r
            .cash_rate
            .is_some()
            .then(|| fixed(r.cash_interest.get(), 2)),
        beta: None,
        correlation: None,
        psr: confidence.as_ref().map(stats::SharpeConfidence::psr_text),
        min_track_record: confidence
            .as_ref()
            .map(stats::SharpeConfidence::min_track_text),
        return_range: None,
        sharpe_range: None,
        max_drawdown_range: None,
        minus_benchmark_return: None,
        minus_benchmark_sharpe: None,
        minus_benchmark_max_drawdown: None,
        return_cost_0: None,
        return_cost_half: None,
        return_cost_2: None,
        cost_break_even: None,
        regime_bull: None,
        regime_bear: None,
        regime_sideways: None,
        regime_unknown: None,
        fills: r.fills,
        closed_trades: r.closed_trades,
        win_rate_pct: r.win_rate.map(|w| fixed(w * hundred, 1)),
        rejected_signals: r.rejected_signals,
        curve,
        drawdown,
        trades,
        notes,
    }
}

#[derive(Deserialize)]
struct StepRequest {
    /// Every answer so far, in order; the questions are replayed.
    answers: Vec<String>,
}

/// One step of the run-config questions (`config init`'s, [`crate::wizard`]):
/// the next question, or the finished config with its check. Nothing is
/// written: the page offers the text to copy or download. Keys are never
/// asked for here; the check reports which ones the server will need,
/// without looking at this process's environment.
async fn config_step(Json(r): Json<StepRequest>) -> Result<Json<crate::wizard::Step>, Failure> {
    let no_keys = |_: &str| None;
    let exists = |p: &Path| p.exists();
    let mut step = crate::wizard::step(
        &r.answers,
        Path::new("config/config.toml"),
        &no_keys,
        &exists,
    )
    .map_err(|e| bad(format!("{e:#}")))?;
    if let crate::wizard::Step::Done { findings, .. } = &mut step {
        for (level, text) in findings.iter_mut() {
            if let Some(rest) = text.strip_prefix("keys: ")
                && level == "fail"
            {
                *level = "note".into();
                let names = rest.split(" not set").next().unwrap_or(rest);
                *text =
                    format!("keys: the server needs {names} in its env file (never entered here)");
            }
        }
    }
    Ok(Json(step))
}

/// The market indicators as cached (no network).
async fn macro_readings(State(c): State<Console>) -> Json<Vec<crate::macro_data::Reading>> {
    Json(crate::macro_data::readings(&c.data_dir))
}

/// Downloads every indicator, then answers like `/api/macro`; a source
/// that failed keeps its cached values and carries the error.
async fn macro_refresh(State(c): State<Console>) -> Json<Vec<crate::macro_data::Reading>> {
    let _one = c.refreshing.lock().await;
    let fetched = crate::macro_data::fetch_all(&c.macro_sources, &c.data_dir).await;
    let mut out = crate::macro_data::readings(&c.data_dir);
    for ((_, res), r) in fetched.into_iter().zip(out.iter_mut()) {
        if let Err(e) = res {
            r.error = Some(format!("refresh failed: {e:#}"));
        }
    }
    Json(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use bot_core::{Notional, Timestamp};
    use rust_decimal_macros::dec;

    /// A console whose data dir is `data_dir` itself.
    pub(super) fn console_at_data(data_dir: &Path) -> Console {
        let mut c = console(data_dir);
        c.data_dir = data_dir.to_owned();
        c
    }

    fn console(dir: &Path) -> Console {
        Console::new(
            &ConsoleArgs {
                listen: "127.0.0.1:9186".parse().unwrap(),
                data_dir: dir.join("data"),
                scripts_dir: dir.join("strategies"),
                examples_dir: dir.join("examples"),
                app: false,
            },
            9186,
        )
    }

    /// `--app` stops 120 s after start when no window ever opened, and 30 s
    /// after the last one closed; a reload inside those 30 s keeps it.
    #[tokio::test(start_paused = true)]
    async fn app_stops_once_its_windows_are_closed() {
        use tokio::time::{Instant, sleep};
        let (_tx, rx) = watch::channel(0);
        let t0 = Instant::now();
        until_closed(rx, FIRST_WINDOW, GRACE).await;
        assert_eq!(t0.elapsed(), Duration::from_secs(120));

        let (tx, rx) = watch::channel(0);
        let t0 = Instant::now();
        tokio::spawn(async move {
            for (at, open) in [(10, 1), (50, 0), (70, 1), (100, 0)] {
                sleep(Duration::from_secs(at) - t0.elapsed()).await;
                tx.send_replace(open);
            }
            std::future::pending::<()>().await;
        });
        until_closed(rx, FIRST_WINDOW, GRACE).await;
        assert_eq!(t0.elapsed(), Duration::from_secs(130));
    }

    /// The served console: its manifest names it (how `--app` recognises a
    /// running one) and a page holding `/api/alive` counts as open until
    /// its connection goes.
    #[tokio::test]
    async fn open_pages_are_counted_and_the_console_recognised() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let d = temp("alive");
        let mut c = console(&d);
        c.hosts = Arc::new(vec![format!("127.0.0.1:{}", addr.port())]);
        let pages = c.open_pages.subscribe();
        tokio::spawn(async move { axum::serve(listener, router(c)).await });

        assert!(console_at(addr).await);
        let page = reqwest::get(format!("http://{addr}/api/alive"))
            .await
            .unwrap();
        assert_eq!(page.status().as_u16(), 200);
        assert_eq!(page.headers()["content-type"], "text/event-stream");
        let wait = |n: usize| {
            let mut p = pages.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(20), p.wait_for(|c| *c == n))
                    .await
                    .is_ok()
            }
        };
        assert!(wait(1).await);
        drop(page);
        assert!(wait(0).await, "a closed page stops counting");
    }

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k.clone(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    pub(super) fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("console-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The backtest form's guard fields reach `backtest_report` as the
    /// CLI's flags do (same fixture and expectations as main's
    /// `backtests_gate_on_cached_filings_and_depegs`): dca buys hourly from
    /// flat 100 bars; plain, equity first moves at 2h − 1; USDT off its peg
    /// until known back at 5h10 → first at 7h − 1; an 8-K with item 1.03
    /// known at 0:15 → no fill, the buy-and-hold benchmark gated too (its
    /// symbol's filings apply to it). The lookahead check runs with them.
    /// The benchmark's guards (`only` = its symbol) keep the depeg watch
    /// but not the exit nor `depeg_exit_to` (not in its universe); the
    /// strategy's keep both.
    #[test]
    fn the_benchmark_guards_drop_the_depeg_exit() {
        let r: BacktestRequest = serde_json::from_value(serde_json::json!({
            "strategy": "dca", "params": "", "venue": "binance",
            "symbols": ["BTCUSDT", "USDCUSDT"], "interval": "1h",
            "from": "1970-01-01", "to": "1970-01-03", "initial_cash": "1000",
            "fee": "0.001", "slippage_bps": "0",
            "depeg": ["USDT", "USDC"], "depeg_exit": true, "depeg_exit_to": "USDCUSDT",
        }))
        .unwrap();
        let g = r.guards(None).unwrap();
        assert!(g.depeg_exit);
        assert_eq!(g.depeg_exit_to.as_deref(), Some("USDCUSDT"));
        let b = r.guards(Some("BTCUSDT")).unwrap();
        assert_eq!(b.depeg, vec!["USDT".to_owned(), "USDC".to_owned()]);
        assert!(!b.depeg_exit);
        assert_eq!(b.depeg_exit_to, None);
    }

    #[tokio::test]
    async fn the_backtest_form_replays_filings_and_depegs() {
        use bot_core::{Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentSpec};
        use bot_core::{Interval, Price, Qty};
        const HOUR: i64 = 3_600_000;
        let dir = temp("guards");
        let data = backtest::DataDir::new(dir.clone());
        let id: bot_core::InstrumentId = "binance:BTCUSDT".parse().unwrap();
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
        let bars: Vec<Candle> = (0..49)
            .map(|i: i64| {
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::H1,
                    open_time: Timestamp::from_millis(i * HOUR),
                    close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
                    open: Price::new(dec!(100)),
                    high: Price::new(dec!(100)),
                    low: Price::new(dec!(100)),
                    close: Price::new(dec!(100)),
                    volume: Qty::new(dec!(1)),
                    quote_volume: Notional::new(dec!(100)),
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::H1, &bars).unwrap();
        let mut csv = String::from("open_ms,close\n");
        for h in -3..60i64 {
            let c = if h < 3 { "0.95" } else { "1.0" };
            csv.push_str(&format!("{},{c}\n", h * HOUR));
        }
        let p_dir = dir.join("depeg").join("bitstamp");
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::write(p_dir.join("USDTUSD-1h.csv"), csv).unwrap();
        let f_dir = dir.join("filings").join("sec");
        std::fs::create_dir_all(&f_dir).unwrap();
        std::fs::write(
            f_dir.join("BTCUSDT.json"),
            r#"{"ticker":"BTCUSDT","cik":1,"filings":[{"accession":"0000000001-70-000001","form":"8-K","items":["1.03"],"accepted_at":0}]}"#,
        )
        .unwrap();
        let c = console_at_data(&dir);
        let request = |extra: serde_json::Value| -> BacktestRequest {
            let mut v = serde_json::json!({
                "strategy": "dca",
                "params": "coin = \"binance:BTCUSDT\"\nquote_amount = \"10\"\nevery = \"hour\"\nfee = \"0.001\"\nslippage_bps = \"0\"\n",
                "venue": "binance", "symbols": ["BTCUSDT"], "interval": "1h",
                "from": "1970-01-01", "to": "1970-01-03", "initial_cash": "1000",
                "fee": "0.001", "slippage_bps": "0", "history_len": 1,
            });
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            serde_json::from_value(v).unwrap()
        };
        let first_move = |o: &Outcome| {
            o.curve
                .iter()
                .find(|(_, e)| e.parse::<Decimal>().unwrap() != dec!(1000))
                .map(|(t, _)| *t)
        };
        let run = |extra| {
            let c = c.clone();
            let r = request(extra);
            async move {
                match run_backtest(State(c), Json(r)).await {
                    Ok(j) => j.0,
                    Err(f) => panic!("{}", f.1),
                }
            }
        };

        let plain = run(serde_json::json!({})).await;
        assert_eq!(first_move(&plain.strategy), Some(2 * HOUR - 1));
        let depeg = run(serde_json::json!({"depeg": ["USDT"]})).await;
        assert_eq!(
            first_move(&depeg.strategy),
            Some(7 * HOUR - 1),
            "{:?}",
            depeg.strategy.notes
        );
        let filed = run(serde_json::json!({
            "filings": ["BTCUSDT"], "listing_gate": true, "benchmark": "BTCUSDT",
        }))
        .await;
        assert_eq!(filed.strategy.fills, 0, "{:?}", filed.strategy.notes);
        assert!(
            filed
                .strategy
                .notes
                .iter()
                .any(|n| n.contains("1 SEC 8-Ks replayed")),
            "{:?}",
            filed.strategy.notes
        );
        assert_eq!(filed.benchmark.as_ref().map(|b| b.fills), Some(0));
        // Another universe's stock is refused, as by the CLI.
        let other = request(serde_json::json!({"filings": ["ETHUSDT"]}));
        let err = run_backtest(State(c.clone()), Json(other))
            .await
            .err()
            .unwrap();
        assert!(err.1.contains("not in the whitelist"), "{}", err.1);
        let bad = request(serde_json::json!({"depeg": ["USDT"], "depeg_threshold": "x"}));
        assert!(run_backtest(State(c.clone()), Json(bad)).await.is_err());

        let checked = match lookahead(
            State(c.clone()),
            Json(request(
                serde_json::json!({"depeg": ["USDT"], "filings": ["BTCUSDT"]}),
            )),
        )
        .await
        {
            Ok(j) => j.0,
            Err(f) => panic!("{}", f.1),
        };
        assert!(checked.passed, "{:?}", checked.error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Own page: allowed. Another site's Host (DNS rebinding) or Origin,
    /// or a write that isn't JSON (a cross-site form): refused.
    #[test]
    fn only_the_consoles_own_page_gets_through() {
        let c = console(Path::new("."));
        let json = (header::CONTENT_TYPE, "application/json");
        let host = (header::HOST, "127.0.0.1:9186");
        assert!(allowed(&c, &Method::GET, &headers(std::slice::from_ref(&host))).is_ok());
        assert!(
            allowed(
                &c,
                &Method::GET,
                &headers(&[(header::HOST, "localhost:9186")])
            )
            .is_ok()
        );
        assert!(
            allowed(
                &c,
                &Method::PUT,
                &headers(&[
                    host.clone(),
                    json.clone(),
                    (header::ORIGIN, "http://127.0.0.1:9186")
                ])
            )
            .is_ok()
        );
        let refused = |h: HeaderMap, m: Method| allowed(&c, &m, &h).unwrap_err().0;
        assert_eq!(
            refused(headers(&[(header::HOST, "evil.example:9186")]), Method::GET),
            StatusCode::FORBIDDEN
        );
        assert_eq!(refused(headers(&[]), Method::GET), StatusCode::FORBIDDEN);
        assert_eq!(
            refused(
                headers(&[host.clone(), json, (header::ORIGIN, "http://evil.example")]),
                Method::POST
            ),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            refused(
                headers(&[host, (header::CONTENT_TYPE, "text/plain")]),
                Method::PUT
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[test]
    fn scripts_stay_in_their_directory() {
        let c = console(Path::new("/tmp/x"));
        assert_eq!(
            script_path(&c, "my_trend2").unwrap(),
            PathBuf::from("/tmp/x/strategies/my_trend2.rhai")
        );
        for bad in ["", "../evil", "a/b", "A", "x.rhai", "a b", &"a".repeat(65)] {
            assert!(script_path(&c, bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn cached_series_are_listed_from_the_kline_cache() {
        let d = temp("series");
        let k = d.join("data/klines");
        std::fs::create_dir_all(k.join("etoro")).unwrap();
        std::fs::create_dir_all(k.join("binance")).unwrap();
        std::fs::create_dir_all(k.join("tiingo")).unwrap();
        for f in [
            "etoro/AAPL.RTH-1d.jsonl",
            "binance/BTCUSDT-1h.jsonl",
            "binance/README",
            "tiingo/AAPL-1d.jsonl",
        ] {
            std::fs::write(k.join(f), "").unwrap();
        }
        let i = d.join("data/instruments");
        std::fs::create_dir_all(i.join("etoro")).unwrap();
        std::fs::write(i.join("etoro/SPY.RTH.json"), "").unwrap();
        let s = |v: &str, sym: &str, iv: &str| Series {
            venue: v.into(),
            symbol: sym.into(),
            interval: iv.into(),
        };
        // A source's series is not a venue's.
        assert_eq!(
            cached_series(&d.join("data")),
            vec![s("binance", "BTCUSDT", "1h"), s("etoro", "AAPL.RTH", "1d")]
        );
        assert_eq!(
            source_series(&d.join("data")),
            vec![s("tiingo", "AAPL", "1d")]
        );
        assert_eq!(
            cached_instruments(&d.join("data")),
            vec![CachedInstrument {
                venue: "etoro".into(),
                symbol: "SPY.RTH".into()
            }]
        );
    }

    /// A script runs as `rhai` with `script` pointing at its file, before
    /// the user's own params; naming both or neither is refused.
    #[test]
    fn a_script_choice_runs_as_rhai_with_its_file() {
        let c = console(Path::new("/tmp/x"));
        let (name, params) = resolve(
            &c,
            &Choice {
                strategy: None,
                script: Some("mine".into()),
                params: "coin = \"binance:BTCUSDT\"".into(),
            },
        )
        .unwrap();
        assert_eq!(name, "rhai");
        let table: toml::Table = params.parse("test").unwrap();
        assert_eq!(
            table.get("script").and_then(toml::Value::as_str),
            Some("/tmp/x/strategies/mine.rhai")
        );
        assert_eq!(
            table.get("coin").and_then(toml::Value::as_str),
            Some("binance:BTCUSDT")
        );
        let both = Choice {
            strategy: Some("sma_trend".into()),
            script: Some("mine".into()),
            params: String::new(),
        };
        assert!(resolve(&c, &both).is_err());
    }

    /// Half away from zero at the shown decimals, zeros padded: 3.017991 →
    /// 3.02 (cut off: 3.01); the tie 3.025 → 3.03 (tie to even: 3.02);
    /// -0.125 → -0.13; one decimal 2.04 → 2.0, 2.05 → 2.1; 7 → 7.00;
    /// -0.001 → 0.00 (no negative zero).
    #[test]
    fn figures_round_half_away_from_zero() {
        assert_eq!(fixed(dec!(3.017991), 2), "3.02");
        assert_eq!(fixed(dec!(3.025), 2), "3.03");
        assert_eq!(fixed(dec!(-0.125), 2), "-0.13");
        assert_eq!(fixed(dec!(2.04), 1), "2.0");
        assert_eq!(fixed(dec!(2.05), 1), "2.1");
        assert_eq!(fixed(dec!(7), 2), "7.00");
        assert_eq!(fixed(dec!(-0.001), 2), "0.00");
    }

    /// 10,000 → 12,500 is +25.00%; drawdown 0.1 is 10.00% (fixed decimals, so
    /// the page's columns line up); a 5,000-point curve is
    /// thinned to every 3rd point (⌈5000 / 2000⌉) plus the last.
    #[test]
    fn outcomes_are_percentages_and_a_thinned_curve() {
        let curve: Vec<(Timestamp, Notional)> = (0..5000)
            .map(|i| (Timestamp::from_millis(i), Notional::new(dec!(10000))))
            .collect();
        let r = backtest::Report {
            initial_cash: Notional::new(dec!(10000)),
            final_equity: Notional::new(dec!(12500)),
            realized_pnl: Notional::ZERO,
            min_cash: Notional::ZERO,
            max_drawdown: dec!(0.1),
            fills: 4,
            closed_trades: 2,
            win_rate: Some(dec!(0.5)),
            sharpe: None,
            excess_sharpe: None,
            risk_free: None,
            sortino: None,
            exposure: None,
            cagr: Some(dec!(0.1234)),
            calmar: None,
            longest_drawdown_days: dec!(547.5),
            profit_factor: Some(dec!(6.25)),
            expectancy: Some(Notional::new(dec!(105))),
            turnover: None,
            var_95: Some(dec!(0.0312)),
            cvar_95: None,
            fees: Notional::ZERO,
            rejected_signals: 0,
            earn: None,
            earn_interest: Notional::ZERO,
            cash_rate: None,
            cash_interest: Notional::ZERO,
            funding: Notional::ZERO,
            dividends: Notional::ZERO,
            forgiven: Notional::ZERO,
            equity_curve: curve,
            killed: None,
            depegs: Vec::new(),
            trades: vec![],
        };
        let o = outcome(&r, vec![]);
        assert_eq!(
            (o.return_pct.as_str(), o.max_drawdown_pct.as_str()),
            ("25.00", "10.00")
        );
        assert_eq!(o.win_rate_pct.as_deref(), Some("50.0"));
        assert_eq!(o.fees, "0.00");
        assert_eq!(
            (o.sortino, o.excess_sharpe, o.exposure_pct),
            (None, None, None)
        );
        // 0.1234 → 12.34%; 547.5 days → "547.5"; 105 → "105.00".
        assert_eq!(
            (
                o.cagr_pct.as_deref(),
                o.calmar.as_deref(),
                o.turnover.as_deref()
            ),
            (Some("12.34"), None, None)
        );
        assert_eq!(o.longest_drawdown_days, "547.5");
        // 0.0312 → "3.12"%.
        assert_eq!(
            (o.var_95_pct.as_deref(), o.cvar_95_pct.as_deref()),
            (Some("3.12"), None)
        );
        assert_eq!(
            (o.profit_factor.as_deref(), o.expectancy.as_deref()),
            (Some("6.25"), Some("105.00"))
        );
        assert_eq!(o.curve.len(), 1668);
        assert_eq!(o.curve.first().unwrap().0, 0);
        assert_eq!(o.curve.last().unwrap().0, 4999);
        // No rate asked: no cash interest row value; asked: to the cent.
        assert_eq!(o.cash_interest, None);
        let paid = backtest::Report {
            cash_rate: Some("tbill_3m × 1".into()),
            cash_interest: Notional::new(dec!(389.731)),
            ..r
        };
        assert_eq!(
            outcome(&paid, vec![]).cash_interest.as_deref(),
            Some("389.73")
        );
    }

    /// The backtest answer lists every fill and the equity and drawdown
    /// curves the chart draws, as the report booked them. sma_trend, SMA 2,
    /// band 0, 120 a buy, fee 0.1% (Binance: buy fee in base, sell in
    /// quote), no slippage, closes 100 100 110 120 90 90 (open = close):
    /// c2 110 > SMA 105 → buy at c3's open 120: 1 BTC, fee 0.001 BTC,
    /// 0.999 held, basis 120; c4 90 < 105 → sell 0.999 at c5's open 90:
    /// 89.91 less 0.08991 fee = 89.82009, realized −30.17991.
    /// Equity: 1000, 1000, 1000, 880 + 0.999·120 = 999.88,
    /// 880 + 0.999·90 = 969.91, 969.82009; drawdown from 1000: 0, 0, 0,
    /// 0.012% → 0.01, 3.009% → 3.01, 3.017991% → 3.02.
    /// `bootstrap` on the form: ranges in both columns, and the paired
    /// difference in the strategy's. The strategy here is the benchmark
    /// itself (buy-and-hold, 99% of the cash), so every resampled
    /// difference is exactly 0; out-of-range counts are refused.
    #[tokio::test]
    async fn the_backtest_form_bootstraps_ranges() {
        use chart::tests::write_series;
        let dir = temp("bootstrap-backtest");
        write_series(
            &dir,
            &[
                dec!(100),
                dec!(100),
                dec!(110),
                dec!(120),
                dec!(90),
                dec!(95),
            ],
        );
        let req = |n: u32| -> BacktestRequest {
            serde_json::from_value(serde_json::json!({
                "strategy": "buy_and_hold",
                "params": "coin = \"BTCUSDT\"\nquote_amount = \"990.00\"\nfee = \"0.001\"\nslippage_bps = \"0\"\n",
                "venue": "binance", "symbols": ["BTCUSDT"], "interval": "1h",
                "from": "1970-01-01", "to": "1970-01-02", "initial_cash": "1000",
                "fee": "0.001", "slippage_bps": "0", "history_len": 2,
                "benchmark": "BTCUSDT", "bootstrap": n,
            }))
            .unwrap()
        };
        let reply = match run_backtest(State(console_at_data(&dir)), Json(req(100))).await {
            Ok(j) => j.0,
            Err(f) => panic!("{}", f.1),
        };
        let s = &reply.strategy;
        let b = reply.benchmark.as_ref().unwrap();
        assert!(
            s.return_range
                .as_deref()
                .is_some_and(|r| r.contains(" to "))
        );
        assert_eq!(s.return_range, b.return_range);
        assert!(s.max_drawdown_range.is_some());
        // Same curve, same PSR and track record in both columns.
        assert!(s.psr.is_some());
        assert_eq!((&s.psr, &s.min_track_record), (&b.psr, &b.min_track_record));
        assert_eq!(
            s.minus_benchmark_return.as_deref(),
            Some("+0.00% (5–95%: +0.00% to +0.00%)")
        );
        assert!(
            s.notes
                .iter()
                .any(|n| n.contains("stationary block bootstrap"))
        );
        assert_eq!(b.minus_benchmark_return, None);
        let err = run_backtest(State(console_at_data(&dir)), Json(req(99)))
            .await
            .err()
            .unwrap();
        assert!(err.1.contains("100..=100000"), "{}", err.1);
    }

    /// `cost_sweep` on the form: returns at × 0, ½, 2 in both columns
    /// and the verdict. The strategy is the benchmark itself: no edge at
    /// any cost, "behind holding even at 0 cost"; without a benchmark,
    /// refused.
    #[tokio::test]
    async fn the_backtest_form_sweeps_costs() {
        use chart::tests::write_series;
        let dir = temp("cost-sweep-backtest");
        write_series(
            &dir,
            &[
                dec!(100),
                dec!(100),
                dec!(110),
                dec!(120),
                dec!(90),
                dec!(95),
            ],
        );
        let req = |bench: Option<&str>| -> BacktestRequest {
            serde_json::from_value(serde_json::json!({
                "strategy": "buy_and_hold",
                "params": "coin = \"BTCUSDT\"\nquote_amount = \"990.00\"\nfee = \"0.001\"\nslippage_bps = \"0\"\n",
                "venue": "binance", "symbols": ["BTCUSDT"], "interval": "1h",
                "from": "1970-01-01", "to": "1970-01-02", "initial_cash": "1000",
                "fee": "0.001", "slippage_bps": "5", "history_len": 2,
                "benchmark": bench, "cost_sweep": true,
            }))
            .unwrap()
        };
        let reply =
            match run_backtest(State(console_at_data(&dir)), Json(req(Some("BTCUSDT")))).await {
                Ok(j) => j.0,
                Err(f) => panic!("{}", f.1),
            };
        let (s, b) = (&reply.strategy, reply.benchmark.as_ref().unwrap());
        assert_eq!(
            s.cost_break_even.as_deref(),
            Some("behind holding even at 0 cost")
        );
        assert!(s.return_cost_0.is_some() && s.return_cost_half.is_some());
        assert_eq!(s.return_cost_2, b.return_cost_2);
        assert_eq!(b.cost_break_even, None);
        let err = run_backtest(State(console_at_data(&dir)), Json(req(None)))
            .await
            .err()
            .unwrap();
        assert!(err.1.contains("benchmark"), "{}", err.1);
    }

    /// `regimes` on the form: a 6-hour fixture has no 200 days of history,
    /// so every step is "unknown"; the strategy (buy-and-hold) and holding
    /// the asset then differ only by the 1% cash it keeps and the fee.
    #[tokio::test]
    async fn the_backtest_form_splits_by_regime() {
        use chart::tests::write_series;
        let dir = temp("regimes-backtest");
        write_series(
            &dir,
            &[
                dec!(100),
                dec!(100),
                dec!(110),
                dec!(120),
                dec!(90),
                dec!(95),
            ],
        );
        let r: BacktestRequest = serde_json::from_value(serde_json::json!({
            "strategy": "buy_and_hold",
            "params": "coin = \"BTCUSDT\"\nquote_amount = \"990.00\"\nfee = \"0.001\"\nslippage_bps = \"0\"\n",
            "venue": "binance", "symbols": ["BTCUSDT"], "interval": "1h",
            "from": "1970-01-01", "to": "1970-01-02", "initial_cash": "1000",
            "fee": "0.001", "slippage_bps": "0", "history_len": 2, "regimes": true,
        }))
        .unwrap();
        let reply = match run_backtest(State(console_at_data(&dir)), Json(r)).await {
            Ok(j) => j.0,
            Err(f) => panic!("{}", f.1),
        };
        let s = &reply.strategy;
        assert_eq!(
            (&s.regime_bull, &s.regime_bear, &s.regime_sideways),
            (&None, &None, &None)
        );
        let unknown = s.regime_unknown.as_deref().unwrap();
        assert!(unknown.ends_with("100.0% of the time"), "{unknown}");
        assert!(
            s.notes
                .iter()
                .any(|n| n.starts_with("regimes: BTCUSDT's trailing 200-day"))
        );
    }

    #[tokio::test]
    async fn the_backtest_answer_carries_fills_and_curves_for_the_chart() {
        use chart::tests::{HOUR, write_series};
        let dir = temp("chart-backtest");
        write_series(
            &dir,
            &[
                dec!(100),
                dec!(100),
                dec!(110),
                dec!(120),
                dec!(90),
                dec!(90),
            ],
        );
        let c = console_at_data(&dir);
        let r: BacktestRequest = serde_json::from_value(serde_json::json!({
            "strategy": "sma_trend",
            "params": "coin = \"BTCUSDT\"\nsma_period = 2\nband_pct = \"0\"\nquote_amount = \"120\"\nfee = \"0.001\"\nslippage_bps = \"0\"\n",
            "venue": "binance", "symbols": ["BTCUSDT"], "interval": "1h",
            "from": "1970-01-01", "to": "1970-01-02", "initial_cash": "1000",
            "fee": "0.001", "slippage_bps": "0", "history_len": 2,
        }))
        .unwrap();
        let reply = match run_backtest(State(c), Json(r)).await {
            Ok(j) => j.0,
            Err(f) => panic!("{}", f.1),
        };
        // The SMA it decided by: (c[i-1] + c[i]) / 2 from bar 1 on.
        let sma: Vec<(i64, &str)> = reply.overlays[0]
            .points
            .iter()
            .map(|(t, v)| (t / HOUR, v.as_str()))
            .collect();
        assert_eq!(reply.overlays.len(), 1);
        assert_eq!(reply.overlays[0].name, "sma");
        assert_eq!(
            sma,
            vec![(1, "100"), (2, "105"), (3, "115"), (4, "105"), (5, "90")]
        );
        let o = reply.strategy;
        let trades: Vec<_> = o
            .trades
            .iter()
            .map(|t| {
                (
                    t.t / HOUR,
                    t.side,
                    t.qty.as_str(),
                    t.price.as_str(),
                    t.fee.as_str(),
                    t.fee_asset.as_str(),
                    t.realized.as_deref(),
                    t.kind,
                )
            })
            .collect();
        assert_eq!(
            trades,
            vec![
                (3, "buy", "1", "120", "0.001", "base", None, "market"),
                (
                    5,
                    "sell",
                    "0.999",
                    "90",
                    "0.08991",
                    "quote",
                    Some("-30.17991"),
                    "market"
                ),
            ]
        );
        assert_eq!(o.trades[0].instrument, "binance:BTCUSDT");
        let at = |v: &[(i64, String)]| -> Vec<(i64, String)> {
            v.iter()
                .map(|(t, x)| {
                    (
                        (t + 1) / HOUR,
                        x.parse::<Decimal>().unwrap().normalize().to_string(),
                    )
                })
                .collect()
        };
        let want = |xs: [&str; 6]| -> Vec<(i64, String)> {
            xs.iter()
                .enumerate()
                .map(|(i, x)| (i as i64 + 1, (*x).to_owned()))
                .collect()
        };
        assert_eq!(
            at(&o.curve),
            want(["1000", "1000", "1000", "999.88", "969.91", "969.82"])
        );
        assert_eq!(
            at(&o.drawdown),
            want(["0", "0", "0", "0.01", "3.01", "3.02"])
        );
        // The report's deepest fall, 3.017991%, rounds up (cut off it
        // read 3.01).
        assert_eq!(o.max_drawdown_pct, "3.02");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Thinning keeps every k-th point and the last, and the drawdown's
    /// peak still sees the points thinned out: 1000, 1200 (dropped), 900,
    /// 950 every 2nd → kept 1000, 900, 950 with drawdowns 0, 25, 20.83
    /// (from 1200, not 1000).
    #[test]
    fn thinned_curves_keep_the_peak_of_dropped_points() {
        let r = backtest::Report {
            initial_cash: Notional::new(dec!(1000)),
            equity_curve: [dec!(1000), dec!(1200), dec!(900), dec!(950)]
                .iter()
                .enumerate()
                .map(|(i, e)| (Timestamp::from_millis(i as i64), Notional::new(*e)))
                .collect(),
            ..backtest::Report::compute(
                &engine::RunReport::default(),
                &[],
                &[],
                Notional::new(dec!(1000)),
            )
        };
        let (curve, dd) = chart::curves(&r, 2);
        assert_eq!(
            curve,
            vec![(0, "1000".into()), (2, "900".into()), (3, "950".into())]
        );
        assert_eq!(
            dd,
            vec![(0, "0".into()), (2, "25".into()), (3, "20.83".into())]
        );
    }

    /// The page's two indicator routes: the cache as is, and a refresh
    /// that fills it (here from a stand-in that serves only VIX: the other
    /// two carry their error, VIX its value).
    #[tokio::test]
    async fn the_page_reads_and_refreshes_market_indicators() {
        use crate::macro_data::tests::CBOE;
        let app = Router::new().route(
            "/api/global/us_indices/daily_prices/VIX_History.csv",
            get(|| async { CBOE }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let d = temp("macro");
        let mut c = console(&d);
        let base = format!("http://{addr}");
        c.macro_sources = Arc::new(crate::macro_data::Sources::at(&base));

        let Json(before) = macro_readings(State(c.clone())).await;
        assert!(
            before
                .iter()
                .all(|r| r.value.is_none() && r.error.is_none())
        );
        let Json(after) = macro_refresh(State(c.clone())).await;
        assert_eq!(after[0].value.as_deref(), Some("21.67"));
        assert!(after[0].error.is_none());
        assert!(after[1].error.as_deref().unwrap().contains("404"));
        assert!(after[2].error.as_deref().unwrap().contains("404"));
        let Json(cached) = macro_readings(State(c)).await;
        assert_eq!(cached[0].date.as_deref(), Some("2026-12-04"));
    }

    async fn step(answers: &[&str]) -> serde_json::Value {
        let r = StepRequest {
            answers: answers.iter().map(|a| (*a).to_owned()).collect(),
        };
        let Json(step) = config_step(Json(r)).await.unwrap();
        serde_json::to_value(step).unwrap()
    }

    /// The page walks the same questions as `config init`: first the
    /// strategy (a choice with summaries), then one at a time; a refused
    /// answer comes back as an error with the same question and is dropped
    /// from the answers; enough answers give the config, its backtest
    /// form, and a check that names the keys without asking for them.
    #[tokio::test]
    async fn the_config_page_walks_the_wizard() {
        let first = step(&[]).await;
        assert_eq!(first["kind"], "ask");
        assert_eq!(first["question"]["default"], "sma_trend");
        let options = first["question"]["options"].as_array().unwrap();
        assert!(options.iter().any(|o| o == "grid"));
        assert!(!options.iter().any(|o| o == "funding_carry"));
        assert_eq!(
            options.len(),
            first["question"]["labels"].as_array().unwrap().len()
        );
        let labels = first["question"]["labels"].as_array().unwrap();
        assert!(
            labels.iter().any(|l| l
                == "buy_and_hold — the benchmark. Buys one coin once on its first candle and holds"),
            "{labels:?}"
        );

        let refused = step(&["sma_trend", "kraken"]).await;
        assert_eq!(refused["kind"], "ask");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("one of binance")
        );
        assert_eq!(refused["answers"], serde_json::json!(["sma_trend"]));
        assert!(
            refused["question"]["text"]
                .as_str()
                .unwrap()
                .starts_with("Venue")
        );

        // strategy, venue … history, 6 params, bot name
        let mut all = vec!["sma_trend", "", "ETHUSDT", "1h", "", ""];
        all.extend([""; 7]);
        let done = step(&all).await;
        assert_eq!(done["kind"], "done", "{done}");
        assert!(
            done["toml"]
                .as_str()
                .unwrap()
                .contains("whitelist = [\"ETHUSDT\"]")
        );
        // Params name the coin bare too: `exchange.venue` gives the venue.
        assert!(
            done["toml"]
                .as_str()
                .unwrap()
                .contains("coin = \"ETHUSDT\"")
        );
        let hint = &done["backtest"];
        assert_eq!(hint["strategy"], "sma_trend");
        assert_eq!(hint["symbols"], serde_json::json!(["ETHUSDT"]));
        assert_eq!(hint["interval"], "1h");
        assert_eq!(hint["fee"], "0.001");
        assert!(
            hint["params"]
                .as_str()
                .unwrap()
                .contains("sma_period = 200")
        );
        let findings = done["findings"].as_array().unwrap();
        assert!(!findings.iter().any(|f| f[0] == "fail"), "{findings:?}");
        assert!(findings.iter().any(|f| {
            f[1].as_str()
                .unwrap()
                .contains("BINANCE_API_KEY, BINANCE_API_SECRET in its env file")
        }));

        // A section header said before a question travels with it.
        let mut max = vec!["buy_and_hold", "max", "", ""];
        max.truncate(4);
        let at_paper = step(&max).await;
        assert_eq!(
            at_paper["question"]["notes"][0],
            "Paper broker (local fills, money as exact decimals):"
        );

        assert!(
            config_step(Json(StepRequest {
                answers: vec!["a\nb".into()]
            }))
            .await
            .is_err()
        );
    }
}
