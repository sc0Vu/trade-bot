//! The console's "My bots" view: every running bot of the user on one
//! page, read from each bot's own read-only API (`[api]`: `/status`,
//! `/positions`, `/quotes`), plus the kill switches tripped on this
//! machine (`<data_dir>/kill-switch/*.txt`).
//!
//! The list of bots is the console's own file, `<data_dir>/bots.json`
//! (name, API address, optional name of the env var holding its token),
//! written only from the console's page. The console asks only the bots
//! on that list, server side (a page can't read another origin), with GETs
//! only: it never becomes a way to reach an arbitrary address. A token
//! itself is never stored: the console reads it from the named env var
//! when it asks (invariant 6's rule for keys, applied to tokens).
//!
//! Figures are for display. A bot's books know its fills, not its cash, so
//! the view adds up P&L, not equity: unrealized = qty × mark − cost basis
//! (signed positions alike), the mark being the live bid (long) / ask
//! (short) when the bot has a quote newer than its last bar, else the last
//! close. Totals are per quote currency (USDT, USD, TWD don't add without
//! a rate the console doesn't have).
//!
//! Venues ([`venue_shares`]): the value held per venue (the venue part of
//! each instrument id: `binance`, `binance-usdm`, `okx`, `etoro`, …) and
//! its share of everything held in that currency, so the page can warn
//! when one venue holds more than the user's threshold (kept in the
//! browser, like the market panel's: a warning, never an action). Built
//! from the bots' own books only (no venue connection, no key): a bot that
//! didn't answer is listed as missing from the totals, not guessed.

use super::{Console, Failure, bad};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bot_core::{Candle, Decimal, InstrumentId, Position, Price, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one bot may take to answer one request.
const TIMEOUT: Duration = Duration::from_secs(3);
/// Most bots the list holds.
const MAX_BOTS: usize = 50;

/// One entry of the bot list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BotEntry {
    /// Shown on the page: `[a-z0-9_-]{1,32}`, unique.
    pub name: String,
    /// The bot's API base, `http(s)://host:port` (its `[api] listen`).
    pub url: String,
    /// Env var holding the bot's API token (`TRADEBOT_API_TOKEN` on the
    /// bot's side), when it needs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

fn list_path(data_dir: &Path) -> PathBuf {
    data_dir.join("bots.json")
}

/// The saved list; none saved yet = empty.
pub(crate) fn read_list(data_dir: &Path) -> anyhow::Result<Vec<BotEntry>> {
    let path = list_path(data_dir);
    match std::fs::read(&path) {
        Ok(b) => {
            Ok(serde_json::from_slice(&b)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
    }
}

/// Refuses a list the page shouldn't be able to save: bad names, a URL
/// that isn't a plain http(s) base, an env var name that isn't one.
pub(crate) fn check_list(list: &[BotEntry]) -> Result<(), String> {
    if list.len() > MAX_BOTS {
        return Err(format!("at most {MAX_BOTS} bots"));
    }
    for (i, b) in list.iter().enumerate() {
        let name_ok = !b.name.is_empty()
            && b.name.len() <= 32
            && b.name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-');
        if !name_ok {
            return Err(format!(
                "bot name {:?}: lowercase letters, digits, - and _, at most 32",
                b.name
            ));
        }
        if list[..i].iter().any(|o| o.name == b.name) {
            return Err(format!("bot name {:?} twice", b.name));
        }
        let url = reqwest::Url::parse(&b.url).map_err(|e| format!("{}: {e}", b.name))?;
        let base_only = matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none();
        if !base_only {
            return Err(format!(
                "{}: the URL must be the API's base, like http://127.0.0.1:8080",
                b.name
            ));
        }
        if let Some(env) = &b.token_env {
            let ok = !env.is_empty()
                && env.len() <= 64
                && env
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_');
            if !ok {
                return Err(format!(
                    "{}: token env var {env:?}: A-Z, 0-9 and _ only",
                    b.name
                ));
            }
        }
    }
    Ok(())
}

/// What the page shows: every bot, totals per currency, tripped kill
/// switches.
#[derive(Debug, Serialize)]
pub(crate) struct Overview {
    pub bots: Vec<BotView>,
    pub totals: Vec<Total>,
    /// Value held per venue and its share of its currency's total.
    pub venues: Vec<VenueShare>,
    /// Bots that didn't answer: left out of `totals` and `venues`.
    pub missing: Vec<String>,
    pub kill_switches: Vec<KillMarker>,
}

/// What the bots hold on one venue in one currency.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct VenueShare {
    pub venue: String,
    pub currency: String,
    /// Σ |qty| × mark of the venue's marked positions.
    pub value: Decimal,
    /// `value` ÷ everything held in `currency` (all venues), 4 dp;
    /// `None` when that total is 0.
    pub share: Option<Decimal>,
    /// Bots with a position there, in list order.
    pub bots: Vec<String>,
    /// Positions there without a price yet (left out of `value`).
    pub unmarked: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct BotView {
    pub name: String,
    pub url: String,
    /// Why the bot couldn't be read (stopped, wrong token, …); the other
    /// fields are then empty.
    pub error: Option<String>,
    pub network: Option<String>,
    pub strategy: Option<String>,
    pub started_at: Option<Timestamp>,
    /// Time of the bot's latest event; `None` before its first.
    pub at: Option<Timestamp>,
    pub fills: usize,
    pub rejections: usize,
    pub open_orders: usize,
    /// Held or with realized P&L.
    pub positions: Vec<PositionView>,
    pub totals: Vec<Total>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct PositionView {
    pub instrument: InstrumentId,
    pub currency: String,
    pub qty: Decimal,
    /// `None`: no bar or quote seen yet (unrealized unknown).
    pub mark: Option<Price>,
    /// From a live quote (else the last close).
    pub quoted: bool,
    /// |qty| × mark.
    pub value: Option<Decimal>,
    pub unrealized: Option<Decimal>,
    pub realized: Decimal,
}

/// Sums in one quote currency.
#[derive(Debug, Serialize, PartialEq, Eq, Clone)]
pub(crate) struct Total {
    pub currency: String,
    /// Σ |qty| × mark of positions with a mark.
    pub value: Decimal,
    pub unrealized: Decimal,
    pub realized: Decimal,
    /// Positions without a mark (their unrealized is left out).
    pub unmarked: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct KillMarker {
    /// The marker's file name: `<venue>-<network>-<name or strategy>`.
    pub bot: String,
    /// What the bot wrote: when and why.
    pub text: String,
}

/// The quote currency of `id`, for grouping only: eToro prices in USD;
/// elsewhere the symbol's quote suffix (longest known first), else `?`.
pub(crate) fn currency(id: &InstrumentId) -> String {
    if id.venue().as_str() == "etoro" {
        return "USD".into();
    }
    const QUOTES: [&str; 12] = [
        "FDUSD", "USDT", "USDC", "TUSD", "BUSD", "TWD", "USD", "EUR", "TRY", "BTC", "ETH", "BNB",
    ];
    let sym = id.symbol().as_str().to_ascii_uppercase();
    QUOTES
        .iter()
        .find(|q| sym.len() > q.len() && sym.ends_with(*q))
        .map_or_else(|| "?".into(), |q| (*q).into())
}

#[derive(Deserialize)]
struct StatusBody {
    network: String,
    strategy: String,
    started_at: Timestamp,
    live: Option<LiveBody>,
}

#[derive(Deserialize)]
struct LiveBody {
    at: Option<Timestamp>,
    fills: usize,
    rejections: usize,
    open_orders: Vec<serde_json::Value>,
    last_candles: Vec<Candle>,
}

#[derive(Deserialize)]
struct QuoteBody {
    instrument: InstrumentId,
    bid: Price,
    ask: Price,
    at: Timestamp,
}

/// `GET /api/bots`: every listed bot, asked at once.
pub(crate) async fn overview(State(c): State<Console>) -> Result<Json<Overview>, Failure> {
    let list = read_list(&c.data_dir).map_err(|e| bad(format!("{e:#}")))?;
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let bots = futures_util::future::join_all(list.iter().map(|b| read_bot(&client, b))).await;
    Ok(Json(Overview {
        totals: sum(bots.iter().flat_map(|b| b.totals.iter().cloned())),
        venues: venue_shares(&bots),
        missing: bots
            .iter()
            .filter(|b| b.error.is_some())
            .map(|b| b.name.clone())
            .collect(),
        bots,
        kill_switches: kill_markers(&c.data_dir),
    }))
}

/// `GET /api/bots/list`.
pub(crate) async fn get_list(State(c): State<Console>) -> Result<Json<Vec<BotEntry>>, Failure> {
    read_list(&c.data_dir)
        .map(Json)
        .map_err(|e| bad(format!("{e:#}")))
}

/// `PUT /api/bots/list`: replaces the list (checked first).
pub(crate) async fn put_list(
    State(c): State<Console>,
    Json(list): Json<Vec<BotEntry>>,
) -> Result<Json<Vec<BotEntry>>, Failure> {
    check_list(&list).map_err(bad)?;
    let path = list_path(&c.data_dir);
    let text = serde_json::to_vec_pretty(&list)
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    std::fs::create_dir_all(&c.data_dir)
        .and_then(|()| std::fs::write(&path, text))
        .map_err(|e| {
            Failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{}: {e}", path.display()),
            )
        })?;
    Ok(Json(list))
}

async fn read_bot(client: &reqwest::Client, b: &BotEntry) -> BotView {
    let mut view = BotView {
        name: b.name.clone(),
        url: b.url.clone(),
        error: None,
        network: None,
        strategy: None,
        started_at: None,
        at: None,
        fills: 0,
        rejections: 0,
        open_orders: 0,
        positions: Vec::new(),
        totals: Vec::new(),
    };
    match ask(client, b).await {
        Err(e) => view.error = Some(e),
        Ok((status, holdings, quotes)) => {
            view.network = Some(status.network);
            view.strategy = Some(status.strategy);
            view.started_at = Some(status.started_at);
            let candles = status
                .live
                .as_ref()
                .map_or(&[][..], |l| &l.last_candles[..]);
            if let Some(l) = &status.live {
                view.at = l.at;
                view.fills = l.fills;
                view.rejections = l.rejections;
                view.open_orders = l.open_orders.len();
            }
            view.positions = holdings
                .iter()
                .filter(|p| !p.is_flat() || !p.realized_pnl().get().is_zero())
                .map(|p| position_view(p, candles, &quotes))
                .collect();
            view.totals = sum(view.positions.iter().map(|p| Total {
                currency: p.currency.clone(),
                value: p.value.unwrap_or_default(),
                unrealized: p.unrealized.unwrap_or_default(),
                realized: p.realized,
                unmarked: usize::from(p.mark.is_none() && !p.qty.is_zero()),
            }));
        }
    }
    view
}

/// The bot's three answers. `/quotes` is optional (older bots lack it).
async fn ask(
    client: &reqwest::Client,
    b: &BotEntry,
) -> Result<(StatusBody, Vec<Position>, Vec<QuoteBody>), String> {
    let token = match &b.token_env {
        None => None,
        Some(env) => {
            Some(std::env::var(env).map_err(|_| format!("token env var {env} is not set here"))?)
        }
    };
    let base = b.url.trim_end_matches('/');
    let get = |path: &str| {
        let mut r = client.get(format!("{base}{path}"));
        if let Some(t) = &token {
            r = r.bearer_auth(t);
        }
        r.send()
    };
    let status = get("/status").await.map_err(unreachable)?;
    match status.status() {
        s if s.is_success() => {}
        StatusCode::UNAUTHORIZED => {
            return Err("the bot wants a token (set token env var)".into());
        }
        s => return Err(format!("/status answered {s}")),
    }
    let status: StatusBody = json(status)
        .await
        .map_err(|e| format!("/status: not a trade-bot answer ({e})"))?;
    let holdings = get("/positions").await.map_err(unreachable)?;
    if !holdings.status().is_success() {
        return Err(format!("/positions answered {}", holdings.status()));
    }
    let holdings: Vec<Position> = json(holdings)
        .await
        .map_err(|e| format!("/positions: {e}"))?;
    let quotes = match get("/quotes").await {
        Ok(r) if r.status().is_success() => json(r).await.unwrap_or_default(),
        _ => Vec::new(),
    };
    Ok((status, holdings, quotes))
}

/// A response's body as JSON (money fields as strings: never via f64).
async fn json<T: serde::de::DeserializeOwned>(r: reqwest::Response) -> Result<T, String> {
    let body = r.bytes().await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

fn unreachable(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "no answer within 3 s".into()
    } else if e.is_connect() {
        "not reachable (stopped?)".into()
    } else {
        e.to_string()
    }
}

fn position_view(p: &Position, candles: &[Candle], quotes: &[QuoteBody]) -> PositionView {
    let id = p.instrument();
    let qty = p.qty().get();
    let bar = candles.iter().find(|c| &c.instrument == id);
    let quote = quotes
        .iter()
        .find(|q| &q.instrument == id && bar.is_none_or(|c| q.at > c.close_time));
    let (mark, quoted) = match (quote, bar) {
        (Some(q), _) if !qty.is_zero() => {
            (Some(if qty > Decimal::ZERO { q.bid } else { q.ask }), true)
        }
        (_, Some(c)) => (Some(c.close), false),
        _ => (None, false),
    };
    // Flat: nothing to mark (only realized P&L left).
    let (value, unrealized) = if qty.is_zero() {
        (Some(Decimal::ZERO), Some(Decimal::ZERO))
    } else {
        (
            mark.map(|m| qty.abs() * m.get()),
            mark.map(|m| qty * m.get() - p.cost_basis().get()),
        )
    };
    PositionView {
        instrument: id.clone(),
        currency: currency(id),
        qty,
        mark,
        quoted,
        value,
        unrealized,
        realized: p.realized_pnl().get(),
    }
}

/// Value per (venue, currency) over the bots that answered, each venue's
/// share of its currency's total. Ordered by currency, then value
/// (largest first), then venue name. Flat positions are left out.
pub(crate) fn venue_shares(bots: &[BotView]) -> Vec<VenueShare> {
    let mut by: BTreeMap<(String, String), VenueShare> = BTreeMap::new();
    for b in bots.iter().filter(|b| b.error.is_none()) {
        for p in b.positions.iter().filter(|p| !p.qty.is_zero()) {
            let venue = p.instrument.venue().as_str().to_owned();
            let e = by
                .entry((p.currency.clone(), venue.clone()))
                .or_insert_with(|| VenueShare {
                    venue,
                    currency: p.currency.clone(),
                    value: Decimal::ZERO,
                    share: None,
                    bots: Vec::new(),
                    unmarked: 0,
                });
            match p.value {
                Some(v) => e.value += v,
                None => e.unmarked += 1,
            }
            if !e.bots.contains(&b.name) {
                e.bots.push(b.name.clone());
            }
        }
    }
    let mut totals: BTreeMap<String, Decimal> = BTreeMap::new();
    for v in by.values() {
        *totals.entry(v.currency.clone()).or_default() += v.value;
    }
    let mut out: Vec<VenueShare> = by
        .into_values()
        .map(|mut v| {
            let total = totals.get(&v.currency).copied().unwrap_or_default();
            v.share = (!total.is_zero()).then(|| (v.value / total).round_dp(4));
            v
        })
        .collect();
    out.sort_by(|a, b| {
        a.currency
            .cmp(&b.currency)
            .then(b.value.cmp(&a.value))
            .then(a.venue.cmp(&b.venue))
    });
    out
}

/// Adds totals up per currency, currencies in name order.
fn sum(totals: impl Iterator<Item = Total>) -> Vec<Total> {
    let mut by: BTreeMap<String, Total> = BTreeMap::new();
    for t in totals {
        let e = by.entry(t.currency.clone()).or_insert_with(|| Total {
            currency: t.currency.clone(),
            value: Decimal::ZERO,
            unrealized: Decimal::ZERO,
            realized: Decimal::ZERO,
            unmarked: 0,
        });
        e.value += t.value;
        e.unrealized += t.unrealized;
        e.realized += t.realized;
        e.unmarked += t.unmarked;
    }
    by.into_values().collect()
}

/// Tripped kill switches on this machine: `run` writes one file per bot
/// under `<data_dir>/kill-switch/` and refuses to start while it's there.
fn kill_markers(data_dir: &Path) -> Vec<KillMarker> {
    let Ok(dir) = std::fs::read_dir(data_dir.join("kill-switch")) else {
        return Vec::new();
    };
    let mut out: Vec<KillMarker> = dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let bot = name.strip_suffix(".txt")?.to_owned();
            let text = std::fs::read_to_string(e.path()).ok()?;
            Some(KillMarker {
                bot,
                text: text.trim().to_owned(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.bot.cmp(&b.bot));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use rust_decimal_macros::dec;

    fn id(s: &str) -> InstrumentId {
        s.parse().unwrap()
    }

    #[test]
    fn currencies_come_from_the_venue_or_the_symbol() {
        assert_eq!(currency(&id("binance:BTCUSDT")), "USDT");
        assert_eq!(currency(&id("binance:ETHFDUSD")), "FDUSD");
        assert_eq!(currency(&id("binance-usdm:BTCUSDC")), "USDC");
        assert_eq!(currency(&id("max:BTCTWD")), "TWD");
        assert_eq!(currency(&id("etoro:AAPL")), "USD");
        assert_eq!(currency(&id("etoro:BTC")), "USD");
        assert_eq!(currency(&id("binance:ETHBTC")), "BTC");
        assert_eq!(currency(&id("binance:USDT")), "?");
    }

    #[test]
    fn the_list_is_checked_before_it_is_saved() {
        let ok = |url: &str| BotEntry {
            name: "trend".into(),
            url: url.into(),
            token_env: None,
        };
        assert_eq!(check_list(&[ok("http://127.0.0.1:8080")]), Ok(()));
        assert_eq!(check_list(&[ok("https://vps.example:8443/")]), Ok(()));
        for bad in [
            "file:///etc/passwd",
            "http://127.0.0.1:8080/status",
            "http://user:pw@127.0.0.1:8080",
            "http://127.0.0.1:8080/?x=1",
            "127.0.0.1:8080",
        ] {
            assert!(check_list(&[ok(bad)]).is_err(), "{bad}");
        }
        let twice = [ok("http://127.0.0.1:1"), ok("http://127.0.0.1:2")];
        assert!(check_list(&twice).unwrap_err().contains("twice"));
        let mut b = ok("http://127.0.0.1:1");
        b.name = "Trend".into();
        assert!(check_list(&[b]).is_err());
        let mut b = ok("http://127.0.0.1:1");
        b.token_env = Some("TOKEN; rm".into());
        assert!(check_list(&[b]).is_err());
    }

    /// A bot API serving canned answers, optionally behind a token.
    async fn fake_bot(
        status: String,
        positions: String,
        quotes: String,
        token: Option<&str>,
    ) -> String {
        let token = token.map(str::to_owned);
        let ok = move |body: String, token: Option<String>| {
            move |h: axum::http::HeaderMap| {
                let body = body.clone();
                let token = token.clone();
                async move {
                    let given = h.get("authorization").and_then(|v| v.to_str().ok());
                    if let Some(t) = token
                        && given != Some(&format!("Bearer {t}"))
                    {
                        return (StatusCode::UNAUTHORIZED, String::new());
                    }
                    (StatusCode::OK, body)
                }
            }
        };
        let app = Router::new()
            .route("/status", get(ok(status, token.clone())))
            .route("/positions", get(ok(positions, token.clone())))
            .route("/quotes", get(ok(quotes, token)));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await });
        format!("http://{addr}")
    }

    fn candle(inst: &str, close_time: i64, close: &str) -> String {
        format!(
            r#"{{"instrument":"{inst}","interval":"1h","open_time":{},"close_time":{close_time},
               "open":"{close}","high":"{close}","low":"{close}","close":"{close}",
               "volume":"1","quote_volume":"1"}}"#,
            close_time - 3_599_999
        )
    }

    fn status(candles: &[String]) -> String {
        format!(
            r#"{{"network":"demo","strategy":"sma_trend","started_at":1000,
               "live":{{"at":7199999,"events":2,"fills":3,"rejections":1,"positions":[],
               "open_orders":[{{}}],"last_candles":[{}],"strategy_state":null,"indicators":[]}}}}"#,
            candles.join(",")
        )
    }

    fn holding(inst: &str, qty: &str, basis: &str, realized: &str) -> String {
        format!(
            r#"{{"instrument":"{inst}","qty":"{qty}","cost_basis":"{basis}","realized_pnl":"{realized}"}}"#
        )
    }

    /// Spot bot: 0.5 BTC bought for 30,000 (basis 30,000 incl. fees), last
    /// close 62,000 → value 31,000, unrealized +1,000; ETH flat with
    /// realized −12.5; a flat, never-traded SOL is left out. eToro bot:
    /// short 2 AAPL at basis −400 (entry 200); last daily close 190 but a
    /// newer quote bid 191 / ask 192 → marked at the ask (a short buys
    /// back): value 384, unrealized −384 − (−400) = +16. A stopped bot is
    /// an error row; the totals are per currency.
    #[tokio::test]
    async fn bots_are_read_and_summed_per_currency() {
        let spot = fake_bot(
            status(&[candle("binance:BTCUSDT", 7_199_999, "62000")]),
            format!(
                "[{},{},{}]",
                holding("binance:BTCUSDT", "0.5", "30000", "0"),
                holding("binance:ETHUSDT", "0", "0", "-12.5"),
                holding("binance:SOLUSDT", "0", "0", "0"),
            ),
            "[]".into(),
            None,
        )
        .await;
        let etoro = fake_bot(
            status(&[candle("etoro:AAPL", 3_599_999, "190")]),
            format!("[{}]", holding("etoro:AAPL", "-2", "-400", "3")),
            r#"[{"instrument":"etoro:AAPL","bid":"191","ask":"192","at":5000000}]"#.into(),
            Some(&std::env::var("PATH").unwrap()),
        )
        .await;
        // The token is read from a named env var; PATH stands in for one
        // (always set, and setting a var would need `unsafe`).
        let env = "PATH".to_owned();
        let dir = std::env::temp_dir().join(format!("bots-view-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("kill-switch")).unwrap();
        std::fs::write(
            dir.join("kill-switch/binance-demo-grid.txt"),
            "2026-12-15 01:00: drawdown 20% reached\n",
        )
        .unwrap();
        let list = vec![
            BotEntry {
                name: "spot".into(),
                url: spot,
                token_env: None,
            },
            BotEntry {
                name: "stocks".into(),
                url: etoro.clone(),
                token_env: Some(env),
            },
            BotEntry {
                name: "nokey".into(),
                url: etoro,
                token_env: None,
            },
            BotEntry {
                name: "gone".into(),
                url: "http://127.0.0.1:9".into(),
                token_env: None,
            },
        ];
        std::fs::write(dir.join("bots.json"), serde_json::to_vec(&list).unwrap()).unwrap();
        let c = super::super::tests::console_at_data(&dir);
        let Json(o) = overview(State(c)).await.unwrap();

        let spot = &o.bots[0];
        assert_eq!(spot.error, None);
        assert_eq!(
            (
                spot.network.as_deref(),
                spot.fills,
                spot.rejections,
                spot.open_orders
            ),
            (Some("demo"), 3, 1, 1)
        );
        assert_eq!(spot.positions.len(), 2);
        assert_eq!(spot.positions[0].value, Some(dec!(31000)));
        assert_eq!(spot.positions[0].unrealized, Some(dec!(1000)));
        assert!(!spot.positions[0].quoted);
        assert_eq!(spot.positions[1].unrealized, Some(dec!(0)));
        assert_eq!(spot.positions[1].realized, dec!(-12.5));

        let stocks = &o.bots[1];
        assert_eq!(stocks.error, None);
        let aapl = &stocks.positions[0];
        assert_eq!(
            (aapl.mark.map(Price::get), aapl.quoted),
            (Some(dec!(192)), true)
        );
        assert_eq!(
            (aapl.value, aapl.unrealized),
            (Some(dec!(384)), Some(dec!(16)))
        );

        assert!(
            o.bots[2].error.as_deref().unwrap().contains("token"),
            "{:?}",
            o.bots[2].error
        );
        assert!(o.bots[3].error.is_some());

        let usd = Total {
            currency: "USD".into(),
            value: dec!(384),
            unrealized: dec!(16),
            realized: dec!(3),
            unmarked: 0,
        };
        let usdt = Total {
            currency: "USDT".into(),
            value: dec!(31000),
            unrealized: dec!(1000),
            realized: dec!(-12.5),
            unmarked: 0,
        };
        assert_eq!(o.totals, vec![usd, usdt]);
        // Unanswered bots are named, not counted; each venue holds all of
        // its currency here.
        assert_eq!(o.missing, ["nokey", "gone"]);
        let shares: Vec<(&str, &str, Decimal, Option<Decimal>)> = o
            .venues
            .iter()
            .map(|v| (v.venue.as_str(), v.currency.as_str(), v.value, v.share))
            .collect();
        assert_eq!(
            shares,
            [
                ("etoro", "USD", dec!(384), Some(dec!(1))),
                ("binance", "USDT", dec!(31000), Some(dec!(1)))
            ]
        );
        assert_eq!(
            o.kill_switches,
            vec![KillMarker {
                bot: "binance-demo-grid".into(),
                text: "2026-12-15 01:00: drawdown 20% reached".into()
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A held position before any bar: no mark, counted as unmarked, its
    /// unrealized left out of the total rather than guessed.
    #[test]
    fn no_mark_no_unrealized() {
        let p: Position =
            serde_json::from_str(&holding("binance:BTCUSDT", "1", "50000", "0")).unwrap();
        let v = position_view(&p, &[], &[]);
        assert_eq!((v.mark, v.value, v.unrealized), (None, None, None));
    }

    fn view(name: &str, error: Option<&str>, positions: Vec<PositionView>) -> BotView {
        BotView {
            name: name.into(),
            url: String::new(),
            error: error.map(str::to_owned),
            network: None,
            strategy: None,
            started_at: None,
            at: None,
            fills: 0,
            rejections: 0,
            open_orders: 0,
            positions,
            totals: Vec::new(),
        }
    }

    fn held(inst: &str, qty: Decimal, value: Option<Decimal>) -> PositionView {
        let instrument = id(inst);
        PositionView {
            currency: currency(&instrument),
            instrument,
            qty,
            mark: None,
            quoted: false,
            value,
            unrealized: None,
            realized: Decimal::ZERO,
        }
    }

    /// USDT held: binance 6 000 (bot a) + 1 000 (bot b) = 7 000, okx 3 000
    /// (+ one unpriced position), binance-usdm short 2 000 by |notional|:
    /// total 12 000 → shares 0.5833, 0.25, 0.1667 (rounded to 4 dp). A
    /// flat position and a bot that didn't answer count nothing.
    #[test]
    fn venue_shares_split_each_currency() {
        let bots = [
            view(
                "a",
                None,
                vec![
                    held("binance:BTCUSDT", dec!(0.1), Some(dec!(6000))),
                    held("okx:ETHUSDT", dec!(1), Some(dec!(3000))),
                    held("binance:ETHUSDT", dec!(0), Some(dec!(0))),
                ],
            ),
            view(
                "b",
                None,
                vec![
                    held("binance:SOLUSDT", dec!(10), Some(dec!(1000))),
                    held("binance-usdm:BTCUSDT", dec!(-0.05), Some(dec!(2000))),
                    held("okx:SOLUSDT", dec!(1), None),
                ],
            ),
            view(
                "down",
                Some("not reachable"),
                vec![held("binance:BTCUSDT", dec!(9), Some(dec!(540000)))],
            ),
        ];
        let shares = venue_shares(&bots);
        // (venue, value, share, bots, unmarked)
        type Row<'a> = (&'a str, Decimal, Option<Decimal>, Vec<&'a str>, usize);
        let got: Vec<Row> = shares
            .iter()
            .map(|v| {
                let bots = v.bots.iter().map(String::as_str).collect();
                (v.venue.as_str(), v.value, v.share, bots, v.unmarked)
            })
            .collect();
        assert_eq!(
            got,
            [
                ("binance", dec!(7000), Some(dec!(0.5833)), vec!["a", "b"], 0),
                ("okx", dec!(3000), Some(dec!(0.25)), vec!["a", "b"], 1),
                ("binance-usdm", dec!(2000), Some(dec!(0.1667)), vec!["b"], 0),
            ]
        );
    }
}
