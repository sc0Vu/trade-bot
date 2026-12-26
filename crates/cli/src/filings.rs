//! SEC 8-K filings of US stock issuers, as `MarketEvent::Filing`s: the
//! source behind `backtest --filings` and a run's `[filings]`.
//!
//! Source: SEC EDGAR, keyless. SEC asks every automated client for a
//! `User-Agent` naming it and a contact (fair-access policy, sec.gov/os/
//! accessing-edgar-data), and allows at most 10 requests a second; this
//! module sends the value of env `SEC_USER_AGENT` (never stored or logged;
//! absent → nothing downloaded, one warning) and waits [`PAUSE`] between
//! requests (≤ 5 a second). Ticker → CIK from `company_tickers.json`
//! (cached a day); filings from `data.sec.gov/submissions/CIK##########.json`
//! (`filings.recent`: columnar `accessionNumber`, `form`, `items`,
//! `acceptanceDateTime`; older filings in the `files` it lists, fetched on
//! a first download back to [`HISTORY_FROM`]). Only `8-K` and `8-K/A` are
//! kept. Field names and times checked on real answers 2026-12-26 (AAPL,
//! Bed Bath & Beyond): `acceptanceDateTime` is UTC (Apple's 4:30 pm ET
//! results 8-Ks read 20:30Z in October, 21:30Z in January).
//!
//! Lookahead (invariant 2): a filing counts as known [`MARGIN_MS`] after
//! EDGAR accepted it, never at acceptance: EDGAR disseminates at once, but
//! a run learns it only at its next poll (every ≤ 10 minutes, checked at
//! load), so the backtest may not act on it sooner than a run could.
//!
//! Limits: the ticker map is today's. A delisted issuer's ticker is
//! dropped from it (Bed Bath & Beyond's was), so history of companies no
//! longer listed can't be found by ticker; an instrument is mapped by its
//! symbol before any `.` (eToro's `AAPL.RTH` → `AAPL`; a class share like
//! `BRK.B` is not found: SEC writes `BRK-B`).

use crate::date;
use anyhow::{Context, bail};
use async_trait::async_trait;
use bot_core::{Filing, FilingSpec, InstrumentId, MarketEvent, Timestamp};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Env var holding the `User-Agent` SEC requires (shared with `research`).
pub const UA_VAR: &str = crate::research::SEC_UA_VAR;
/// A filing counts as known this long after acceptance (module docs).
pub const MARGIN_MS: i64 = 15 * 60_000;
/// A run polls at most this many minutes apart (≤ the margin, less a
/// download's time).
pub const MAX_POLL_MINUTES: u64 = 10;
/// Oldest filing a first download keeps (eToro's cached bars start 2019).
pub const HISTORY_FROM: &str = "2019-01-01";
/// Wait between two SEC requests: at most 5 a second, half SEC's limit.
const PAUSE: Duration = Duration::from_millis(200);
/// The ticker map is re-read after a day.
const MAP_FRESH: Duration = Duration::from_secs(86_400);
const SEC_WWW: &str = "https://www.sec.gov";
const SEC_DATA: &str = "https://data.sec.gov";

/// Where SEC is asked (tests point it elsewhere).
#[derive(Clone, Debug)]
pub struct Hosts {
    pub www: String,
    pub data: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Self {
            www: SEC_WWW.into(),
            data: SEC_DATA.into(),
        }
    }
}

/// One cached filing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub accession: String,
    pub form: String,
    pub items: Vec<String>,
    /// EDGAR acceptance, ms since the epoch (UTC).
    pub accepted_at: i64,
}

/// A ticker's cache file: `<data_dir>/filings/sec/<TICKER>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cache {
    pub ticker: String,
    pub cik: u64,
    /// Oldest acceptance first.
    pub filings: Vec<Row>,
}

/// SEC's ticker for an instrument: its symbol up to the first `.`.
pub fn ticker_of(id: &InstrumentId) -> String {
    let s = id.symbol().to_string();
    s.split('.').next().unwrap_or(&s).to_ascii_uppercase()
}

fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("filings").join("sec")
}

fn cache_path(data_dir: &Path, ticker: &str) -> PathBuf {
    dir(data_dir).join(format!("{ticker}.json"))
}

/// The cached filings of `ticker`, `None` if never downloaded.
pub fn read_cache(data_dir: &Path, ticker: &str) -> anyhow::Result<Option<Cache>> {
    let path = cache_path(data_dir, ticker);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_cache(data_dir: &Path, cache: &Cache) -> anyhow::Result<()> {
    let path = cache_path(data_dir, &cache.ticker);
    std::fs::create_dir_all(dir(data_dir))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(cache)?)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
}

/// `YYYY-MM-DDTHH:MM:SS[.fff]Z` → ms (EDGAR's `acceptanceDateTime`).
pub fn parse_accepted(s: &str) -> anyhow::Result<i64> {
    let bad = || format!("acceptance time {s:?}: want YYYY-MM-DDTHH:MM:SS.fffZ");
    let (day, rest) = s.split_once('T').with_context(bad)?;
    let rest = rest.strip_suffix('Z').with_context(bad)?;
    let (hms, frac) = rest.split_once('.').unwrap_or((rest, "0"));
    let parts: Vec<&str> = hms.split(':').collect();
    let [h, m, sec] = parts.as_slice() else {
        bail!(bad());
    };
    let num = |p: &str, max: i64| -> anyhow::Result<i64> {
        let n: i64 = p.parse().with_context(bad)?;
        anyhow::ensure!((0..=max).contains(&n), bad());
        Ok(n)
    };
    let ms: i64 = format!("{frac:0<3}")[..3].parse().with_context(bad)?;
    Ok(date::parse(day)?.as_millis()
        + num(h, 23)? * 3_600_000
        + num(m, 59)? * 60_000
        + num(sec, 60)? * 1000
        + ms)
}

/// The columnar block of a submissions document (`filings.recent`, or a
/// whole `files` document).
#[derive(Deserialize)]
struct Columns {
    #[serde(rename = "accessionNumber")]
    accession: Vec<String>,
    form: Vec<String>,
    items: Vec<String>,
    #[serde(rename = "acceptanceDateTime")]
    accepted: Vec<String>,
}

#[derive(Deserialize)]
struct Submissions {
    filings: SubmissionFilings,
}

#[derive(Deserialize)]
struct SubmissionFilings {
    recent: Columns,
    #[serde(default)]
    files: Vec<OlderFile>,
}

/// A further page of a company's filings.
#[derive(Clone, Debug, Deserialize)]
pub struct OlderFile {
    pub name: String,
    /// Newest filing date in it (`YYYY-MM-DD`).
    #[serde(rename = "filingTo")]
    pub filing_to: String,
}

/// The 8-K rows of a columnar block accepted at or after `from` (ms). A
/// row whose items or time don't read is skipped and counted.
fn rows(c: &Columns, from: i64) -> anyhow::Result<(Vec<Row>, usize)> {
    let n = c.accession.len();
    anyhow::ensure!(
        c.form.len() == n && c.items.len() == n && c.accepted.len() == n,
        "SEC submissions: columns of unequal length"
    );
    let mut out = Vec::new();
    let mut skipped = 0;
    for i in 0..n {
        if c.form[i] != "8-K" && c.form[i] != "8-K/A" {
            continue;
        }
        let Ok(accepted_at) = parse_accepted(&c.accepted[i]) else {
            skipped += 1;
            continue;
        };
        if accepted_at < from {
            continue;
        }
        let items: Vec<String> = c.items[i]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let row = Row {
            accession: c.accession[i].clone(),
            form: c.form[i].clone(),
            items,
            accepted_at,
        };
        // Same check the event will get: a row that can't become one is
        // dropped here, not at replay.
        if filing(&"sec:CHECK".parse()?, &row).is_err() {
            skipped += 1;
            continue;
        }
        out.push(row);
    }
    Ok((out, skipped))
}

/// The recent 8-Ks and the older pages listed in a submissions document.
pub fn parse_submissions(json: &str, from: i64) -> anyhow::Result<(Vec<Row>, Vec<OlderFile>)> {
    let s: Submissions = serde_json::from_str(json).context("reading SEC submissions")?;
    let (rows, skipped) = rows(&s.filings.recent, from)?;
    if skipped > 0 {
        tracing::debug!(skipped, "SEC filings that don't read skipped");
    }
    Ok((rows, s.filings.files))
}

/// The 8-Ks of an older submissions page (the same columns at top level).
pub fn parse_older(json: &str, from: i64) -> anyhow::Result<Vec<Row>> {
    let c: Columns = serde_json::from_str(json).context("reading SEC submissions page")?;
    Ok(rows(&c, from)?.0)
}

/// The event for a cached row of `instrument`.
pub fn filing(instrument: &InstrumentId, r: &Row) -> Result<Filing, bot_core::Error> {
    Filing::new(FilingSpec {
        instrument: instrument.clone(),
        form: r.form.clone(),
        items: r.items.clone(),
        accession: r.accession.clone(),
        accepted_at: Timestamp::from_millis(r.accepted_at),
        known_at: Timestamp::from_millis(r.accepted_at.saturating_add(MARGIN_MS)),
    })
}

/// Every cached filing of `symbols` as events, oldest known first, with
/// notes (a symbol not downloaded yet).
pub fn events(
    data_dir: &Path,
    symbols: &[InstrumentId],
) -> anyhow::Result<(Vec<MarketEvent>, Vec<String>)> {
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for id in symbols {
        let ticker = ticker_of(id);
        let Some(cache) = read_cache(data_dir, &ticker)? else {
            notes.push(format!(
                "warning: {id}: no SEC filings cached (set {UA_VAR} to download them)"
            ));
            continue;
        };
        let mut gated = 0;
        for r in &cache.filings {
            let f = filing(id, r).with_context(|| format!("cached filing {}", r.accession))?;
            gated += usize::from(
                f.has_item(bot_core::ITEM_BANKRUPTCY) || f.has_item(bot_core::ITEM_LISTING_NOTICE),
            );
            out.push(MarketEvent::Filing(f));
        }
        notes.push(format!(
            "note: {id}: {} SEC 8-Ks replayed ({gated} bankruptcy or listing notice), each known {} min after EDGAR accepted it",
            cache.filings.len(),
            MARGIN_MS / 60_000
        ));
    }
    out.sort_by_key(MarketEvent::ts);
    Ok((out, notes))
}

/// Talks to SEC with the operator's `User-Agent`.
pub struct SecClient {
    http: reqwest::Client,
    ua: String,
    hosts: Hosts,
}

impl SecClient {
    /// From env [`UA_VAR`]; `None` when unset or empty.
    pub fn from_env(hosts: Hosts) -> anyhow::Result<Option<Self>> {
        let Ok(ua) = std::env::var(UA_VAR) else {
            return Ok(None);
        };
        if ua.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::new(ua, hosts)?))
    }

    pub fn new(ua: String, hosts: Hosts) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()?,
            ua,
            hosts,
        })
    }

    async fn get(&self, url: &str) -> anyhow::Result<String> {
        tokio::time::sleep(PAUSE).await;
        let resp = self
            .http
            .get(url)
            .header(reqwest::header::USER_AGENT, &self.ua)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("asking SEC for {url}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(reqwest::Error::without_url)?;
        if !status.is_success() {
            bail!("SEC answered {status} for {url}");
        }
        Ok(text)
    }

    /// The ticker map, from the cache when written less than a day ago.
    async fn ticker_map(&self, data_dir: &Path) -> anyhow::Result<String> {
        let path = dir(data_dir).join("company_tickers.json");
        let fresh = path
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < MAP_FRESH);
        if fresh && let Ok(t) = std::fs::read_to_string(&path) {
            return Ok(t);
        }
        let text = self
            .get(&format!("{}/files/company_tickers.json", self.hosts.www))
            .await?;
        std::fs::create_dir_all(dir(data_dir))?;
        std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
        Ok(text)
    }

    /// Downloads `ticker`'s 8-Ks into its cache, merged by accession. A
    /// first download also reads the older pages back to
    /// [`HISTORY_FROM`]; later ones only the recent block (a year or more).
    pub async fn refresh(&self, data_dir: &Path, ticker: &str) -> anyhow::Result<()> {
        let old = read_cache(data_dir, ticker)?;
        let cik = match &old {
            Some(c) => c.cik,
            None => {
                let map = self.ticker_map(data_dir).await?;
                crate::research::cik_of(&map, ticker)?
                    .with_context(|| format!("SEC lists no company with ticker {ticker}"))?
                    .0
            }
        };
        let from = date::parse(HISTORY_FROM)?.as_millis();
        let doc = self
            .get(&format!(
                "{}/submissions/CIK{cik:010}.json",
                self.hosts.data
            ))
            .await?;
        let (mut got, older) = parse_submissions(&doc, from)?;
        if old.is_none() {
            for f in older
                .iter()
                .filter(|f| f.filing_to.as_str() >= HISTORY_FROM)
            {
                let page = self
                    .get(&format!("{}/submissions/{}", self.hosts.data, f.name))
                    .await?;
                got.extend(parse_older(&page, from)?);
            }
        }
        let mut filings = old.map(|c| c.filings).unwrap_or_default();
        for r in got {
            match filings.iter_mut().find(|x| x.accession == r.accession) {
                Some(x) => *x = r,
                None => filings.push(r),
            }
        }
        filings.sort_by(|a, b| (a.accepted_at, &a.accession).cmp(&(b.accepted_at, &b.accession)));
        write_cache(
            data_dir,
            &Cache {
                ticker: ticker.to_owned(),
                cik,
                filings,
            },
        )
    }
}

/// Before a backtest: downloads each symbol never cached, or cached
/// before `to` (its window may hold filings the cache lacks); notes what
/// it did. Without [`UA_VAR`] it downloads nothing and warns once.
pub async fn fetch_missing(
    hosts: &Hosts,
    data_dir: &Path,
    symbols: &[InstrumentId],
    to: Timestamp,
) -> anyhow::Result<Vec<String>> {
    let stale = |ticker: &str| {
        let written = cache_path(data_dir, ticker)
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_millis()).ok());
        written.is_none_or(|w| w < to.as_millis())
    };
    let wanted: Vec<String> = symbols.iter().map(ticker_of).filter(|t| stale(t)).collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let Some(sec) = SecClient::from_env(hosts.clone())? else {
        return Ok(vec![format!(
            "warning: {UA_VAR} not set: SEC filings not downloaded ({}); replaying the cache only",
            wanted.join(", ")
        )]);
    };
    let mut notes = Vec::new();
    for t in wanted {
        match sec.refresh(data_dir, &t).await {
            Ok(()) => notes.push(format!("note: {t}: SEC 8-Ks downloaded")),
            Err(e) => notes.push(format!("warning: {t}: SEC filings not downloaded: {e:#}")),
        }
    }
    Ok(notes)
}

/// A run's filings source (`crate::guard_live`).
pub struct Source {
    pub symbols: Vec<InstrumentId>,
    pub data_dir: PathBuf,
    pub every: Duration,
    /// `None`: no `User-Agent`, cache only.
    pub sec: Option<SecClient>,
}

#[async_trait]
impl crate::guard_live::GuardSource for Source {
    fn name(&self) -> &'static str {
        "filings"
    }

    fn cached(&self) -> anyhow::Result<Vec<MarketEvent>> {
        Ok(events(&self.data_dir, &self.symbols)?.0)
    }

    async fn refresh(&self) -> anyhow::Result<()> {
        let Some(sec) = &self.sec else {
            return Ok(());
        };
        let mut failed = Vec::new();
        for id in &self.symbols {
            let t = ticker_of(id);
            if let Err(e) = sec.refresh(&self.data_dir, &t).await {
                failed.push(format!("{t}: {e:#}"));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            bail!("{}", failed.join("; "))
        }
    }

    fn every(&self) -> Duration {
        self.every
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A submissions document in EDGAR's shape, cut to three rows of the
    /// real Bed Bath & Beyond answer (2026-12-26) plus a 10-Q and an
    /// unreadable row; `files` lists one older page before 2019 and one
    /// after.
    pub(crate) const SUBMISSIONS: &str = r#"{"cik":"0000886158","name":"20230930-DK-Butterfly-1, Inc.","tickers":[],
      "filings":{"recent":{
        "accessionNumber":["0001193125-23-115523","0001193125-23-111754","0000886158-23-000010","0001193125-23-099999","0001193125-18-000001"],
        "filingDate":["2023-04-25","2023-04-24","2023-04-20","2023-04-01","2018-06-01"],
        "acceptanceDateTime":["2023-04-25T21:16:59.000Z","2023-04-24T11:34:00.000Z","2023-04-20T16:00:00.000Z","bad","2018-06-01T12:00:00.000Z"],
        "form":["8-K","8-K","10-Q","8-K","8-K"],
        "items":["3.01,7.01,8.01,9.01","1.01,1.03,2.03,2.04,5.02,7.01,8.01,9.01","","2.02","8.01"]},
      "files":[{"name":"CIK0000886158-submissions-001.json","filingCount":2,"filingFrom":"1995-02-03","filingTo":"2010-06-29"},
               {"name":"CIK0000886158-submissions-002.json","filingCount":2,"filingFrom":"2019-01-02","filingTo":"2020-01-03"}]}}"#;

    pub(crate) const OLDER: &str = r#"{"accessionNumber":["0000886158-19-000001","0000886158-19-000002"],
      "filingDate":["2019-01-02","2019-03-01"],
      "acceptanceDateTime":["2019-01-02T13:00:00.000Z","2019-03-01T13:00:00.000Z"],
      "form":["8-K/A","S-8"],"items":["5.02",""]}"#;

    fn from() -> i64 {
        date::parse(HISTORY_FROM).unwrap().as_millis()
    }

    #[test]
    fn acceptance_times_read_as_utc() {
        // 2023-04-24 00:00 UTC = 1_682_294_400_000; + 11:34.
        assert_eq!(
            parse_accepted("2023-04-24T11:34:00.000Z").unwrap(),
            1_682_336_040_000
        );
        assert_eq!(
            parse_accepted("2023-04-24T11:34:00Z").unwrap(),
            1_682_336_040_000
        );
        assert_eq!(
            parse_accepted("2023-04-24T11:34:00.5Z").unwrap(),
            1_682_336_040_500
        );
        for bad in [
            "2023-04-24 11:34:00Z",
            "2023-04-24T11:34:00",
            "2023-04-24T25:00:00Z",
        ] {
            assert!(parse_accepted(bad).is_err(), "{bad}");
        }
    }

    /// The two 8-Ks after 2019 are kept, items split; the 10-Q, the 2018
    /// 8-K and the unreadable row are not. Both older pages listed.
    #[test]
    fn submissions_yield_their_eight_ks() {
        let (rows, older) = parse_submissions(SUBMISSIONS, from()).unwrap();
        assert_eq!(
            rows,
            vec![
                Row {
                    accession: "0001193125-23-115523".into(),
                    form: "8-K".into(),
                    items: ["3.01", "7.01", "8.01", "9.01"].map(String::from).to_vec(),
                    accepted_at: 1_682_457_419_000,
                },
                Row {
                    accession: "0001193125-23-111754".into(),
                    form: "8-K".into(),
                    items: [
                        "1.01", "1.03", "2.03", "2.04", "5.02", "7.01", "8.01", "9.01"
                    ]
                    .map(String::from)
                    .to_vec(),
                    accepted_at: 1_682_336_040_000,
                },
            ]
        );
        assert_eq!(older.len(), 2);
        assert_eq!(older[1].filing_to, "2020-01-03");
        let old = parse_older(OLDER, from()).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].form, "8-K/A");
    }

    #[test]
    fn etoro_and_alpaca_symbols_map_to_tickers() {
        assert_eq!(ticker_of(&"etoro:AAPL.RTH".parse().unwrap()), "AAPL");
        assert_eq!(ticker_of(&"alpaca:MSFT".parse().unwrap()), "MSFT");
    }

    pub(crate) fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("filings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The cache replays as events known 15 minutes after acceptance,
    /// oldest first, for the instrument asked (eToro's `.RTH` twin reads
    /// the stock's file); a symbol never cached is a warning, not an error.
    #[test]
    fn cached_filings_replay_fifteen_minutes_after_acceptance() {
        let dir = temp("events");
        let (rows, _) = parse_submissions(SUBMISSIONS, from()).unwrap();
        write_cache(
            &dir,
            &Cache {
                ticker: "BBBY".into(),
                cik: 886_158,
                filings: rows,
            },
        )
        .unwrap();
        let id: InstrumentId = "etoro:BBBY.RTH".parse().unwrap();
        let other: InstrumentId = "etoro:AAPL".parse().unwrap();
        let (events, notes) = events(&dir, &[id.clone(), other]).unwrap();
        let got: Vec<(i64, bool)> = events
            .iter()
            .map(|e| match e {
                MarketEvent::Filing(f) => {
                    assert_eq!(f.instrument, id);
                    (f.known_at.as_millis(), f.has_item("1.03"))
                }
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (1_682_336_040_000 + 900_000, true),
                (1_682_457_419_000 + 900_000, false)
            ]
        );
        assert!(notes[0].contains("2 SEC 8-Ks replayed (2 bankruptcy or listing notice)"));
        assert!(notes[1].starts_with("warning: etoro:AAPL"), "{notes:?}");
    }

    /// An SEC stand-in: the ticker map, BBBY's submissions and its older
    /// pages; counts requests per path and refuses any without the
    /// `User-Agent` asked for.
    async fn sec_standin(hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Hosts {
        use axum::http::{HeaderMap, StatusCode, Uri};
        let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let hits = hits.clone();
            async move {
                let ua = headers
                    .get("user-agent")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                if ua != "Test Bot test@example.com" {
                    return (StatusCode::FORBIDDEN, String::new());
                }
                let path = uri.path().to_owned();
                hits.lock().unwrap().push(path.clone());
                let body = match path.as_str() {
                    "/files/company_tickers.json" => {
                        r#"{"0":{"cik_str":886158,"ticker":"BBBY","title":"BED BATH"}}"#.to_owned()
                    }
                    "/submissions/CIK0000886158.json" => SUBMISSIONS.to_owned(),
                    "/submissions/CIK0000886158-submissions-002.json" => OLDER.to_owned(),
                    _ => return (StatusCode::NOT_FOUND, String::new()),
                };
                (StatusCode::OK, body)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Hosts {
            www: format!("http://{addr}"),
            data: format!("http://{addr}"),
        }
    }

    /// First download: map, submissions, and only the older page that
    /// reaches 2019 (the 1995–2010 one is never asked): 3 filings cached.
    /// Second: the submissions only (CIK from the cache), nothing doubled.
    /// Without the agent header SEC refuses: the error says so.
    #[tokio::test]
    async fn refresh_reads_history_once_then_only_recent_filings() {
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hosts = sec_standin(hits.clone()).await;
        let dir = temp("refresh");
        let sec = SecClient::new("Test Bot test@example.com".into(), hosts.clone()).unwrap();
        sec.refresh(&dir, "BBBY").await.unwrap();
        assert_eq!(
            *hits.lock().unwrap(),
            vec![
                "/files/company_tickers.json",
                "/submissions/CIK0000886158.json",
                "/submissions/CIK0000886158-submissions-002.json"
            ]
        );
        let cache = read_cache(&dir, "BBBY").unwrap().unwrap();
        assert_eq!(cache.cik, 886_158);
        let accessions: Vec<&str> = cache.filings.iter().map(|r| r.accession.as_str()).collect();
        assert_eq!(
            accessions,
            vec![
                "0000886158-19-000001",
                "0001193125-23-111754",
                "0001193125-23-115523"
            ]
        );
        hits.lock().unwrap().clear();
        sec.refresh(&dir, "BBBY").await.unwrap();
        assert_eq!(
            *hits.lock().unwrap(),
            vec!["/submissions/CIK0000886158.json"]
        );
        assert_eq!(read_cache(&dir, "BBBY").unwrap().unwrap(), cache);

        let anon = SecClient::new("someone".into(), hosts).unwrap();
        let err = anon.refresh(&temp("anon"), "BBBY").await.unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    /// Against SEC itself (needs env `SEC_USER_AGENT`; never in CI):
    /// `cargo test -p cli live_sec -- --ignored --nocapture`. Apple's
    /// results 8-Ks (item 2.02) since 2019 are found, all accepted after
    /// 20:00 UTC: after its 4:30 pm New York release (20:30 / 21:30 UTC);
    /// were the times New York's labelled `Z`, they would read 16:30.
    /// Run 2026-12-26: 70 8-Ks, 33 with item 2.02.
    #[tokio::test]
    #[ignore = "network: asks SEC EDGAR"]
    async fn live_sec_finds_apples_results_filings() {
        let sec = SecClient::from_env(Hosts::default())
            .unwrap()
            .expect("set SEC_USER_AGENT");
        let dir = temp("live");
        sec.refresh(&dir, "AAPL").await.unwrap();
        let cache = read_cache(&dir, "AAPL").unwrap().unwrap();
        assert_eq!(cache.cik, 320_193);
        let results: Vec<&Row> = cache
            .filings
            .iter()
            .filter(|r| r.items.iter().any(|i| i == "2.02"))
            .collect();
        println!(
            "{} 8-Ks, {} with item 2.02",
            cache.filings.len(),
            results.len()
        );
        assert!(results.len() >= 20, "{}", results.len());
        for r in results {
            let minute = r.accepted_at.rem_euclid(86_400_000) / 60_000;
            assert!(minute >= 1200, "{r:?}");
        }
    }
}
