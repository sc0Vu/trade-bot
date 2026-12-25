//! `trade-bot research`: a dated research note on one stock, written by
//! Claude from facts this program computed.
//!
//! The constraint is trust in the figures. A language model asked to "write
//! a research paper on NVDA" writes plausible numbers from memory, and some
//! will be wrong in a way no reader can see. So the work is split:
//!
//! 1. **Facts** ([`Fact`]) are computed here, never by the model: returns,
//!    drawdown, volatility and dividends from the cached venue bars (split
//!    adjusted with the committed splits list), the benchmark's returns over
//!    the same windows, annual and quarterly figures from SEC EDGAR
//!    filings, two
//!    backtests (buy_and_hold, sma_trend) run through the `backtest`
//!    command's code (model output, labelled so), and the newest cached
//!    macro readings. Each has an id (`F1`, `F2`, …), a source and a
//!    date.
//! 2. **Prose** comes from Claude, given only that table, told to cite the
//!    fact id after every figure.
//! 3. **A checker** ([`check`]) refuses the draft if any number in a sentence
//!    is not in a fact that sentence cites, or a citation names no fact.
//!    One retry with the list of violations; still failing → nothing written
//!    as the report (the draft is kept beside it, marked rejected).
//!
//! The note ends with the fact table itself, so a reader checks every figure
//! against its source. The model's reading of the facts is opinion and the
//! prompt makes it say so; the note gives no price target or trade advice.
//!
//! Tests never call the API (canned replies through the SDK's mock).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anthropic::Client;
use anthropic::types::beta::messages::{
    BetaContentBlock, BetaEffortLevel, BetaFallbacksParam, BetaMessageParam, BetaOutputConfig,
    BetaStopReason, BetaThinkingConfigAdaptive, MessageCreateParams,
};
use anyhow::{Context, bail};
use bot_core::{Candle, InstrumentId, Interval, Split, Symbol, Timestamp, VenueId};
use clap::Args;
use rust_decimal::{Decimal, MathematicalOps, RoundingStrategy};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::{date, dividends, macro_data};

/// The model that writes the prose. Opus 5.6 needs the organization's
/// 30-day data retention (not zero-retention): `--model` picks another.
pub const DEFAULT_MODEL: &str = "claude-opus-5-6";

/// Output budget for one draft (thinking included). A note is a few
/// thousand words; this leaves room for adaptive thinking.
const MAX_TOKENS: i64 = 16_000;

/// Env var holding the `User-Agent` SEC requires of automated clients:
/// a name and a contact email ("Jane Doe jane@example.com"). Never
/// written to disk or logs. Unset → fundamentals skipped, noted.
pub const SEC_UA_VAR: &str = "SEC_USER_AGENT";

/// Fundamentals re-read from SEC after this long.
const SEC_FRESH_MS: i64 = 24 * 3_600_000;

const DAY_MS: i64 = 86_400_000;

/// Trading days per year for annualizing daily volatility.
const TRADING_DAYS: u32 = 252;

#[derive(Args)]
pub struct ResearchArgs {
    /// Stock symbol as the venue spells it (`NVDA`; `.RTH` twins allowed).
    #[arg(long)]
    pub symbol: Symbol,
    /// Venue whose cached daily bars are read (`fetch-data` first).
    #[arg(long, default_value = "etoro")]
    pub venue: String,
    /// Benchmark symbol on the same venue, for relative returns. Skipped
    /// (noted) when not cached.
    #[arg(long, default_value = "SPY")]
    pub benchmark: Symbol,
    #[arg(long, default_value = "data")]
    pub data_dir: PathBuf,
    /// Claude model id.
    #[arg(long, default_value = DEFAULT_MODEL)]
    pub model: String,
    /// Where to write the note (default
    /// `<data_dir>/research/<SYMBOL>-<YYYY-MM-DD>.md`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Print the fact table and stop: no API call, no cost.
    #[arg(long)]
    pub facts_only: bool,
    /// Leave out the two backtests (buy_and_hold, sma_trend) from the
    /// facts.
    #[arg(long)]
    pub no_backtests: bool,
}

/// One figure the note may use, computed by this program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact {
    /// `F1`, `F2`, …: what the prose cites.
    pub id: String,
    pub label: String,
    /// Displayed exactly as the prose must copy it.
    pub value: String,
    /// The day the figure describes (`YYYY-MM-DD`, or a range).
    pub as_of: String,
    pub source: String,
}

/// Collects facts, numbering them in insertion order.
#[derive(Default)]
pub struct Facts {
    pub list: Vec<Fact>,
    /// What was skipped or looks wrong in the data, printed with the note.
    pub notes: Vec<String>,
}

impl Facts {
    fn add(&mut self, label: impl Into<String>, value: String, as_of: String, source: &str) {
        let id = format!("F{}", self.list.len() + 1);
        self.list.push(Fact {
            id,
            label: label.into(),
            value,
            as_of,
            source: source.to_owned(),
        });
    }

    /// The table given to the model and printed at the end of the note.
    pub fn table(&self) -> String {
        let mut s = String::from("| id | fact | value | as of | source |\n|---|---|---|---|---|\n");
        for f in &self.list {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                f.id, f.label, f.value, f.as_of, f.source
            ));
        }
        s
    }
}

/// `YYYY-MM-DD` of a timestamp (UTC).
fn day(t: Timestamp) -> String {
    date::format(t)[..10].to_owned()
}

/// `d` rounded half away from zero to `dp` places, trailing zeros kept to
/// `dp` (so "12.30", never "12.3"): the text the prose must copy.
fn fixed(d: Decimal, dp: u32) -> String {
    let r = d.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    format!("{r:.prec$}", prec = dp as usize)
}

/// A ratio as a signed percentage with one decimal: 0.2534 → "+25.3%".
fn pct(ratio: Decimal) -> String {
    let p = fixed(ratio * Decimal::ONE_HUNDRED, 1);
    if ratio >= Decimal::ZERO {
        format!("+{p}%")
    } else {
        format!("{p}%")
    }
}

/// `candles` on today's scale: each split's older bars divided by its
/// ratio (newest split first, so a bar before two splits is divided by
/// both). The bar straddling a split is judged price by price
/// ([`Split::adjust`]) against the first bar fully after it.
pub fn split_adjusted(candles: &[Candle], splits: &[Split]) -> Vec<Candle> {
    let mut out = candles.to_vec();
    let mut sorted: Vec<&Split> = splits.iter().collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.at));
    for s in sorted {
        let reference = out.iter().find(|c| c.open_time >= s.at).map(|c| c.close);
        out = out.iter().map(|c| s.adjust(c, reference)).collect();
    }
    out
}

/// Ratio beyond which a close-to-close jump is implausible for a stock
/// (as `backtest::suspect_moves`, 30%).
const SPIKE: Decimal = Decimal::from_parts(13, 0, 0, false, 1);

/// `candles` without isolated spikes: a bar whose close is more than 30%
/// (by ratio) away from both neighbours' closes while the neighbours are
/// within 30% of each other. A real crash doesn't jump back the next day;
/// eToro's history has such bars at another scale near splits (NVDA
/// 2019-03-21 at a quarter of its neighbours, 2024-05-30 closing at a
/// tenth). Returns the kept bars and the open times of the dropped ones.
pub fn drop_spikes(candles: &[Candle]) -> (Vec<Candle>, Vec<Timestamp>) {
    let far = |a: Decimal, b: Decimal| {
        let (hi, lo) = if a > b { (a, b) } else { (b, a) };
        lo <= Decimal::ZERO || hi / lo > SPIKE
    };
    let mut kept = Vec::with_capacity(candles.len());
    let mut dropped = Vec::new();
    for (i, c) in candles.iter().enumerate() {
        let spike = i > 0 && i + 1 < candles.len() && {
            let (p, n, x) = (
                candles[i - 1].close.get(),
                candles[i + 1].close.get(),
                c.close.get(),
            );
            far(x, p) && far(x, n) && !far(p, n)
        };
        if spike {
            dropped.push(c.open_time);
        } else {
            kept.push(c.clone());
        }
    }
    (kept, dropped)
}

/// The last bar opening at or before `t`.
fn bar_at(candles: &[Candle], t: Timestamp) -> Option<&Candle> {
    candles.iter().rev().find(|c| c.open_time <= t)
}

/// Return of the close over `years` × 365 days ending at the last bar:
/// (last close / close then) − 1, with the start bar. `None` when the
/// series doesn't reach back that far.
pub fn window_return(candles: &[Candle], years: i64) -> Option<(Decimal, &Candle)> {
    let last = candles.last()?;
    let start_t = Timestamp::from_millis(last.open_time.as_millis() - years * 365 * DAY_MS);
    if candles.first()?.open_time > start_t {
        return None;
    }
    let start = bar_at(candles, start_t)?;
    let r = last.close.get().checked_div(start.close.get())? - Decimal::ONE;
    Some((r, start))
}

/// Largest fall of the close from its running peak: (fraction, peak bar,
/// trough bar). Zero when the closes never fall.
pub fn max_drawdown(candles: &[Candle]) -> Option<(Decimal, &Candle, &Candle)> {
    let mut peak = candles.first()?;
    let mut best = (Decimal::ZERO, peak, peak);
    for c in candles {
        if c.close > peak.close {
            peak = c;
        }
        let dd = Decimal::ONE - c.close.get().checked_div(peak.close.get())?;
        if dd > best.0 {
            best = (dd, peak, c);
        }
    }
    Some(best)
}

/// Annualized volatility of daily close-to-close returns over the last
/// [`TRADING_DAYS`] returns: sample sd × √252. Display only: the square
/// root is an approximation.
pub fn annual_volatility(candles: &[Candle]) -> Option<Decimal> {
    let n = TRADING_DAYS as usize;
    let tail = &candles[candles.len().saturating_sub(n + 1)..];
    let sd = strategy::indicator::return_sd(tail.iter(), n)?;
    Some(sd * Decimal::from(TRADING_DAYS).sqrt()?)
}

/// Price facts of `label` (the stock or the benchmark) from its daily bars.
fn price_facts(facts: &mut Facts, label: &str, candles: &[Candle], source: &str, full: bool) {
    let Some(last) = candles.last() else {
        return;
    };
    let last_day = day(last.open_time);
    if full {
        facts.add(
            format!("{label} last daily close"),
            format!("{} USD", last.close.get().normalize()),
            last_day.clone(),
            source,
        );
    }
    for years in [1, 3, 5] {
        if let Some((r, start)) = window_return(candles, years) {
            let span = if years == 1 {
                "1 year".into()
            } else {
                format!("{years} years")
            };
            facts.add(
                format!("{label} price return over {span}"),
                pct(r),
                format!("{} to {last_day}", day(start.open_time)),
                source,
            );
        }
    }
    if !full {
        return;
    }
    let year_ago = Timestamp::from_millis(last.open_time.as_millis() - 365 * DAY_MS);
    let year: Vec<&Candle> = candles.iter().filter(|c| c.open_time > year_ago).collect();
    if let (Some(hi), Some(lo)) = (
        year.iter().max_by_key(|c| c.high),
        year.iter().min_by_key(|c| c.low),
    ) {
        facts.add(
            format!("{label} 52-week high"),
            format!("{} USD", hi.high.get().normalize()),
            day(hi.open_time),
            source,
        );
        facts.add(
            format!("{label} 52-week low"),
            format!("{} USD", lo.low.get().normalize()),
            day(lo.open_time),
            source,
        );
    }
    if let Some((dd, peak, trough)) = max_drawdown(candles) {
        facts.add(
            format!("{label} largest fall from a peak (daily closes, whole cache)"),
            pct(-dd),
            format!("{} to {}", day(peak.open_time), day(trough.open_time)),
            source,
        );
    }
    if let Some(v) = annual_volatility(candles) {
        facts.add(
            format!("{label} annualized volatility of daily returns, last {TRADING_DAYS} days"),
            format!("{}%", fixed(v * Decimal::ONE_HUNDRED, 1)),
            last_day,
            source,
        );
    }
}

/// `id`'s dividends with a cut in the 365 days to `last`, each per share
/// on today's scale (÷ the ratio of every later split): (count, total).
/// A list covers a stock and its `.RTH` twin, one row per symbol: only
/// `id`'s count.
pub fn trailing_dividends(
    divs: &[bot_core::Dividend],
    id: &InstrumentId,
    splits: &[Split],
    last: Timestamp,
) -> (usize, Decimal) {
    let from = last.as_millis() - 365 * DAY_MS;
    let mut n = 0;
    let mut sum = Decimal::ZERO;
    for d in divs
        .iter()
        .filter(|d| d.instrument == *id && d.at.as_millis() > from && d.at <= last)
    {
        let later: Decimal = splits
            .iter()
            .filter(|s| s.at > d.at)
            .map(|s| s.ratio)
            .product();
        sum += d.per_unit / later;
        n += 1;
    }
    (n, sum)
}

// ---- SEC EDGAR ----

/// SEC's ticker → CIK map (`company_tickers.json`).
#[derive(Deserialize)]
struct TickerRow {
    cik_str: u64,
    ticker: String,
    title: String,
}

#[derive(Deserialize)]
struct CompanyFacts<'a> {
    #[serde(rename = "entityName")]
    entity_name: String,
    #[serde(borrow)]
    facts: std::collections::BTreeMap<String, std::collections::BTreeMap<String, Concept<'a>>>,
}

#[derive(Deserialize)]
struct Concept<'a> {
    #[serde(borrow)]
    units: std::collections::BTreeMap<String, Vec<Entry<'a>>>,
}

/// One reported value. `val` stays raw JSON text → exact `Decimal`.
#[derive(Deserialize)]
struct Entry<'a> {
    end: String,
    #[serde(borrow)]
    val: &'a RawValue,
    form: String,
    #[serde(default)]
    frame: Option<String>,
}

/// One reported figure for a period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Period {
    /// Period end (`YYYY-MM-DD`): the fiscal year's or quarter's.
    pub end: String,
    /// SEC's calendar frame (`CY2024`, `CY2024Q3`).
    pub frame: String,
    pub value: Decimal,
}

/// `f` is a whole calendar year frame (`CY2024`).
fn year_frame(f: &str) -> bool {
    f.len() == 6 && f.starts_with("CY") && f[2..].bytes().all(|b| b.is_ascii_digit())
}

/// `f` is a quarter duration frame (`CY2024Q3`; `CY2024Q3I`, an
/// instant, is not): (year, quarter).
fn quarter_frame(f: &str) -> Option<(u32, u32)> {
    if f.len() != 8 || !f.starts_with("CY") || f.as_bytes()[6] != b'Q' {
        return None;
    }
    let year = f[2..6].parse().ok()?;
    let q = f[7..].parse().ok().filter(|q| (1..=4).contains(q))?;
    Some((year, q))
}

/// Values of the first `concepts` entry with any (US GAAP), newest first:
/// rows `keep` accepts (form and frame), one per period end and per
/// frame. The frame is SEC's own pick among duplicate filings of a
/// period (a 10-Q repeats last year's quarter; only one row carries it).
fn periods(
    cf: &CompanyFacts,
    concepts: &[&str],
    unit: &str,
    keep: impl Fn(&str, &str) -> bool,
) -> anyhow::Result<Vec<Period>> {
    let Some(gaap) = cf.facts.get("us-gaap") else {
        return Ok(Vec::new());
    };
    let mut best: Vec<Period> = Vec::new();
    for name in concepts {
        let Some(rows) = gaap.get(*name).and_then(|c| c.units.get(unit)) else {
            continue;
        };
        let mut out: Vec<Period> = Vec::new();
        for e in rows {
            let Some(frame) = e.frame.as_deref() else {
                continue;
            };
            if !keep(&e.form, frame) || out.iter().any(|a| a.end == e.end || a.frame == frame) {
                continue;
            }
            let value = Decimal::from_str(e.val.get())
                .or_else(|_| Decimal::from_scientific(e.val.get()))
                .with_context(|| format!("SEC {name}: value {} isn't a number", e.val.get()))?;
            out.push(Period {
                end: e.end.clone(),
                frame: frame.to_owned(),
                value,
            });
        }
        out.sort_by(|a, b| b.end.cmp(&a.end));
        // Companies switch tags (NVDA: Revenues → RevenueFromContract…):
        // keep the concept with the newest period.
        if out.first().map(|a| &a.end) > best.first().map(|a| &a.end) {
            best = out;
        }
    }
    Ok(best)
}

/// Annual values: 10-K rows whose frame is a whole calendar year (not a
/// quarter or an instant), newest first.
fn annuals(cf: &CompanyFacts, concepts: &[&str], unit: &str) -> anyhow::Result<Vec<Period>> {
    periods(cf, concepts, unit, |form, frame| {
        form == "10-K" && year_frame(frame)
    })
}

/// Quarterly values: 10-Q or 10-K rows whose frame is a calendar quarter,
/// newest first. Only the quarters SEC frames publish: a fiscal fourth
/// quarter appears only where a filing reports those three months
/// itself; it is never derived as the year less three quarters.
fn quarters(cf: &CompanyFacts, concepts: &[&str], unit: &str) -> anyhow::Result<Vec<Period>> {
    periods(cf, concepts, unit, |form, frame| {
        (form == "10-Q" || form == "10-K") && quarter_frame(frame).is_some()
    })
}

/// Revenue tags, old and new (the newest-reporting one is read).
const REVENUE: &[&str] = &[
    "Revenues",
    "RevenueFromContractWithCustomerExcludingAssessedTax",
];

/// Billions with two decimals: 60922000000 → "60.92".
fn billions(d: Decimal) -> String {
    fixed(d / Decimal::from(1_000_000_000u64), 2)
}

/// Fundamental facts from a companyfacts document (at most the last three
/// fiscal years per line, newest first).
pub fn sec_facts(facts: &mut Facts, json: &str) -> anyhow::Result<()> {
    let cf: CompanyFacts = serde_json::from_str(json).context("reading SEC companyfacts")?;
    let src = "SEC EDGAR 10-K (companyfacts)";
    let name = cf.entity_name.clone();
    let revenue = annuals(&cf, REVENUE, "USD")?;
    let income = annuals(&cf, &["NetIncomeLoss"], "USD")?;
    let eps = annuals(&cf, &["EarningsPerShareDiluted"], "USD/shares")?;
    let cash = annuals(&cf, &["NetCashProvidedByUsedInOperatingActivities"], "USD")?;
    for (label, rows) in [
        ("revenue", &revenue),
        ("net income", &income),
        ("operating cash flow", &cash),
    ] {
        for a in rows.iter().take(3) {
            facts.add(
                format!("{name} {label}, fiscal year ending {}", a.end),
                format!("{} bn USD", billions(a.value)),
                a.end.clone(),
                src,
            );
        }
    }
    for a in eps.iter().take(3) {
        facts.add(
            format!("{name} diluted EPS, fiscal year ending {}", a.end),
            format!("{} USD", a.value.normalize()),
            a.end.clone(),
            src,
        );
    }
    if let [now, before, ..] = revenue.as_slice()
        && let Some(g) = now.value.checked_div(before.value)
    {
        facts.add(
            format!(
                "{name} revenue growth, fiscal year ending {} vs prior year",
                now.end
            ),
            pct(g - Decimal::ONE),
            format!("{} vs {}", now.end, before.end),
            src,
        );
    }
    if let (Some(r), Some(i)) = (revenue.first(), income.first())
        && r.end == i.end
        && let Some(m) = i.value.checked_div(r.value)
    {
        facts.add(
            format!("{name} net margin, fiscal year ending {}", r.end),
            format!("{}%", fixed(m * Decimal::ONE_HUNDRED, 1)),
            r.end.clone(),
            src,
        );
    }
    if revenue.is_empty() && income.is_empty() {
        facts
            .notes
            .push(format!("SEC lists no annual revenue or income for {name}"));
    }
    quarter_facts(facts, &cf, &name)
}

/// Revenue and net income of the last four quarters SEC frames publish
/// (newest first), and each of those revenues' growth over the same
/// calendar quarter a year earlier, where SEC frames that one too.
fn quarter_facts(facts: &mut Facts, cf: &CompanyFacts, name: &str) -> anyhow::Result<()> {
    let src = "SEC EDGAR 10-Q/10-K quarters (companyfacts frames)";
    let revenue = quarters(cf, REVENUE, "USD")?;
    let income = quarters(cf, &["NetIncomeLoss"], "USD")?;
    for (label, rows) in [("revenue", &revenue), ("net income", &income)] {
        for q in rows.iter().take(4) {
            facts.add(
                format!(
                    "{name} {label}, quarter ending {} (SEC frame {})",
                    q.end, q.frame
                ),
                format!("{} bn USD", billions(q.value)),
                q.end.clone(),
                src,
            );
        }
    }
    for q in revenue.iter().take(4) {
        let Some((year, n)) = quarter_frame(&q.frame) else {
            continue;
        };
        let before = format!("CY{}Q{n}", year - 1);
        if let Some(p) = revenue.iter().find(|p| p.frame == before)
            && let Some(g) = q.value.checked_div(p.value)
        {
            facts.add(
                format!(
                    "{name} revenue growth, quarter ending {} vs quarter ending {} (SEC frames {} vs {})",
                    q.end, p.end, q.frame, p.frame
                ),
                pct(g - Decimal::ONE),
                format!("{} vs {}", q.end, p.end),
                src,
            );
        }
    }
    if revenue.is_empty() && income.is_empty() {
        facts.notes.push(format!(
            "SEC frames no quarterly revenue or income for {name}"
        ));
    }
    Ok(())
}

/// The CIK of `ticker` in SEC's map, with the company's name.
pub fn cik_of(map_json: &str, ticker: &str) -> anyhow::Result<Option<(u64, String)>> {
    let rows: std::collections::BTreeMap<String, TickerRow> =
        serde_json::from_str(map_json).context("reading SEC company_tickers.json")?;
    Ok(rows
        .into_values()
        .find(|r| r.ticker.eq_ignore_ascii_case(ticker))
        .map(|r| (r.cik_str, r.title)))
}

/// `path`'s text if written less than [`SEC_FRESH_MS`] ago.
fn fresh(path: &Path) -> Option<String> {
    let age = path.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    (age.as_millis() < SEC_FRESH_MS as u128)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

async fn sec_get(
    client: &reqwest::Client,
    ua: &str,
    url: &str,
    cache: &Path,
) -> anyhow::Result<String> {
    if let Some(t) = fresh(cache) {
        return Ok(t);
    }
    let resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, ua)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("asking SEC for {url}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(reqwest::Error::without_url)?;
    if !status.is_success() {
        bail!("SEC answered {status} for {url}");
    }
    if let Some(dir) = cache.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(cache, &text).with_context(|| format!("writing {}", cache.display()))?;
    Ok(text)
}

/// Fundamentals for `ticker`, or a note saying why there are none.
async fn add_sec(facts: &mut Facts, data_dir: &Path, ticker: &str) {
    let Ok(ua) = std::env::var(SEC_UA_VAR) else {
        facts.notes.push(format!(
            "fundamentals skipped: set {SEC_UA_VAR} to a name and contact email (SEC asks automated clients for one)"
        ));
        return;
    };
    let dir = data_dir.join("research").join("sec");
    let run = async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        let map = sec_get(
            &client,
            &ua,
            "https://www.sec.gov/files/company_tickers.json",
            &dir.join("company_tickers.json"),
        )
        .await?;
        let Some((cik, _)) = cik_of(&map, ticker)? else {
            bail!("SEC lists no company with ticker {ticker}");
        };
        let doc = sec_get(
            &client,
            &ua,
            &format!("https://data.sec.gov/api/xbrl/companyfacts/CIK{cik:010}.json"),
            &dir.join(format!("CIK{cik:010}.json")),
        )
        .await?;
        sec_facts(facts, &doc)
    };
    if let Err(e) = run.await {
        facts.notes.push(format!("fundamentals skipped: {e:#}"));
    }
}

/// Newest cached value of a few macro series (no download).
fn add_macro(facts: &mut Facts, data_dir: &Path) {
    use macro_data::Indicator;
    for ind in [Indicator::Vix, Indicator::Tbill3m, Indicator::Ust10y] {
        match macro_data::read_cache(data_dir, ind) {
            Ok(rows) => {
                if let Some((d, v)) = rows.iter().next_back() {
                    facts.add(
                        ind.name(),
                        match ind.unit() {
                            "%" => format!("{}%", v.normalize()),
                            u => format!("{} {u}", v.normalize()).trim().to_owned(),
                        },
                        d.clone(),
                        ind.source(),
                    );
                }
            }
            Err(e) => facts.notes.push(format!("{}: {e:#}", ind.key())),
        }
    }
}

// ---- backtests ----

/// Starting cash of the research backtests, in the quote (USD).
const BT_CASH: &str = "10000";
/// What each entry spends: 10% of the cash left for fees and slippage.
const BT_ENTRY: &str = "9000";
/// Taker slippage assumed, basis points.
const BT_SLIPPAGE_BPS: &str = "5";
/// Longest window backtested, ending at the last cached bar.
const BT_YEARS: i64 = 5;
/// sma_trend's average; history kept a little longer than it.
const BT_SMA: usize = 50;
const BT_HISTORY: usize = 60;

/// The window the research backtests run over, `YYYY-MM-DD` each: from
/// the later of the first cached bar's day and [`BT_YEARS`] × 365 days
/// before the last bar, to the day after the last bar (`--to` is
/// exclusive). `bars` are the kept bars, `dropped` the bars
/// [`drop_spikes`] left out: the backtest reads the raw cache and would
/// trade such a bar as real (NVDA 2024-05-30 at a tenth of its price), so
/// the window starts [`BT_HISTORY`] kept bars after the last of them,
/// warm-up included. Also returns whether that moved the start; `None`
/// when no bars are left after it.
pub fn backtest_window(bars: &[Candle], dropped: &[Timestamp]) -> Option<(String, String, bool)> {
    let first = bars.first()?.open_time;
    let last = bars.last()?.open_time;
    let back = Timestamp::from_millis(last.as_millis() - BT_YEARS * 365 * DAY_MS);
    let mut from = if back > first { back } else { first };
    let mut moved = false;
    if let Some(spike) = dropped.iter().max() {
        let after = bars.iter().position(|c| c.open_time > *spike)?;
        let clean = bars.get(after + BT_HISTORY)?.open_time;
        if clean > from {
            from = clean;
            moved = true;
        }
    }
    Some((
        day(from),
        day(Timestamp::from_millis(last.as_millis() + DAY_MS)),
        moved,
    ))
}

/// The `backtest` command's arguments for one research backtest, parsed
/// by the command's own parser: the run is exactly what typing it would
/// give (venue's cached fee, splits and dividends replayed, gap cuts).
fn backtest_args(
    a: &ResearchArgs,
    strategy: &str,
    from: &str,
    to: &str,
) -> anyhow::Result<crate::BacktestArgs> {
    use clap::Parser;
    let history = BT_HISTORY.to_string();
    let argv: Vec<std::ffi::OsString> = [
        "trade-bot",
        "backtest",
        "--strategy",
        strategy,
        "--venue",
        &a.venue,
        "--symbol",
        a.symbol.as_str(),
        "--interval",
        "1d",
        "--from",
        from,
        "--to",
        to,
        "--initial-cash",
        BT_CASH,
        "--slippage-bps",
        BT_SLIPPAGE_BPS,
        "--history-len",
        &history,
    ]
    .iter()
    .map(Into::into)
    .chain(["--data-dir".into(), a.data_dir.clone().into_os_string()])
    .collect();
    match crate::Cli::try_parse_from(argv)
        .context("building the backtest")?
        .command
    {
        crate::Command::Backtest(b) => Ok(*b),
        _ => bail!("not a backtest command"),
    }
}

/// buy_and_hold and sma_trend (SMA 50, band 0) on `a.symbol` over
/// [`backtest_window`], through `backtest_report` (the `backtest`
/// command's path; cached data only), as facts: total return, max
/// drawdown, Sharpe and time in market each, and how many orders the
/// paper broker refused (a fixed entry after losses). Labelled model output: the
/// fill model's numbers, not a measurement. A failure (no cached fee,
/// say) is a note, not an error: the rest of the note stands.
async fn add_backtests(
    facts: &mut Facts,
    a: &ResearchArgs,
    bars: &[Candle],
    dropped: &[Timestamp],
) {
    let Some(last) = bars.last().map(|c| c.open_time) else {
        return;
    };
    let Some((from, to, moved)) = backtest_window(bars, dropped) else {
        facts.notes.push(format!(
            "backtests skipped: fewer than {BT_HISTORY} clean bars after the last left-out bar"
        ));
        return;
    };
    if moved {
        facts.notes.push(format!(
            "backtests start {from}: {BT_HISTORY} bars after the last left-out bar, which they \
             would trade as real"
        ));
    }
    let coin = toml::Value::String(format!("{}:{}", a.venue, a.symbol));
    let costs = format!(
        "quote_amount = \"{BT_ENTRY}\"\nfee = \"0\"\nslippage_bps = \"{BT_SLIPPAGE_BPS}\"\n"
    );
    let runs = [
        (
            "buy_and_hold",
            "buy_and_hold".to_owned(),
            format!("coin = {coin}\n{costs}"),
        ),
        (
            "sma_trend",
            format!("sma_trend (SMA {BT_SMA}, band 0, entries reinvest realized P&L)"),
            format!(
                "coin = {coin}\nsma_period = {BT_SMA}\nband_pct = \"0\"\nreinvest = true\n{costs}"
            ),
        ),
    ];
    let src = format!(
        "trade-bot backtest, model output: {} cached fee, {BT_SLIPPAGE_BPS} bps slippage, \
         dividends replayed, {BT_CASH} USD cash, {BT_ENTRY} USD per entry (sma_trend: plus its realized P&L)",
        a.venue
    );
    let last_day = day(last);
    for (strategy, name, params) in runs {
        let run = async {
            let b = backtest_args(a, strategy, &from, &to)?;
            let p = strategy::Params::from_toml(&params).context("backtest params")?;
            crate::backtest_report(&b, p).await
        };
        let (r, notes) = match run.await {
            Ok(x) => x,
            Err(e) => {
                facts
                    .notes
                    .push(format!("backtest {strategy} skipped: {e:#}"));
                continue;
            }
        };
        // The backtest's own 30% check reads the raw bars, so it flags every
        // listed split too; the facts' notes carry the check on adjusted bars.
        let raw_moves =
            |n: &str| n.contains("a split, or a bad bar") || n.contains("moved over 30%");
        for n in notes
            .iter()
            .filter(|n| n.starts_with("warning") && !raw_moves(n))
        {
            facts.notes.push(format!("backtest {strategy}: {n}"));
        }
        let sym = a.symbol.as_str();
        let as_of = format!("{from} to {last_day}");
        let mut add = |metric: &str, value: String| {
            facts.add(
                format!("{sym} backtest (model output), {name}: {metric}"),
                value,
                as_of.clone(),
                &src,
            );
        };
        if let Some(ret) = r.final_equity.get().checked_div(r.initial_cash.get()) {
            add("total return", pct(ret - Decimal::ONE));
        }
        add("largest fall of equity from a peak", pct(-r.max_drawdown));
        if let Some(s) = r.sharpe {
            add(
                "Sharpe ratio (daily equity returns, annualized, risk-free rate zero)",
                fixed(s, 2),
            );
        }
        if let Some(x) = r.exposure {
            add(
                "time in market (share of daily closes holding the stock)",
                format!("{}%", fixed(x * Decimal::ONE_HUNDRED, 1)),
            );
        }
        // sma_trend reinvests (entry = 9000 + realized P&L), so losses shrink
        // its entries instead of pricing it out; a refusal left is worth a fact.
        if r.rejected_signals > 0 {
            add(
                &format!("orders refused (entry {BT_ENTRY} USD, sma_trend plus its realized P&L)"),
                r.rejected_signals.to_string(),
            );
        }
    }
}

/// Every fact for `a.symbol`, from the cache (+ SEC when its env var is set).
pub async fn gather(a: &ResearchArgs) -> anyhow::Result<Facts> {
    let venue = VenueId::new(&a.venue).context("venue")?;
    let dir = backtest::DataDir::new(&a.data_dir);
    let splits_path = PathBuf::from(format!("config/splits/{}.toml", venue.as_str()));
    let splits: Vec<Split> = if splits_path.exists() {
        backtest::read_splits(&splits_path, &venue)?
    } else {
        Vec::new()
    };
    let read = |s: &Symbol| -> anyhow::Result<Vec<Candle>> {
        let id = InstrumentId::new(venue.clone(), s.clone());
        let raw = dir.read_klines(&id, Interval::D1)?;
        let mine: Vec<Split> = splits
            .iter()
            .filter(|x| x.instrument == id)
            .cloned()
            .collect();
        Ok(split_adjusted(&raw, &mine))
    };
    let mut facts = Facts::default();
    let (bars, dropped) = drop_spikes(&read(&a.symbol)?);
    if !dropped.is_empty() {
        let days: Vec<String> = dropped.iter().map(|t| day(*t)).collect();
        facts.notes.push(format!(
            "{} {} bar(s) left out: close jumped more than 30% and back the next bar (data errors): {}",
            a.symbol,
            dropped.len(),
            days.join(", ")
        ));
    }
    if bars.is_empty() {
        bail!(
            "no daily bars cached for {}:{}: run `trade-bot fetch-data --venue {} --symbol {} --interval 1d --from 2019-01-01`",
            venue.as_str(),
            a.symbol,
            venue.as_str(),
            a.symbol
        );
    }
    let src = format!("{} daily bars (split adjusted)", venue.as_str());
    let sym = a.symbol.as_str().to_owned();
    price_facts(&mut facts, &sym, &bars, &src, true);
    for m in backtest::suspect_moves(&bars, crate::SUSPECT_MOVE)
        .iter()
        .take(3)
    {
        facts.notes.push(format!(
            "data check: {} moved {} to {} on {} (split not listed, or a real crash?)",
            m.instrument,
            m.from.get().normalize(),
            m.to.get().normalize(),
            day(m.at)
        ));
    }
    let last_t = bars
        .last()
        .map(|c| c.open_time)
        .unwrap_or(Timestamp::from_millis(0));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    let stale_days = (now - last_t.as_millis()) / DAY_MS;
    if stale_days > 7 {
        facts.notes.push(format!(
            "{} bars end {} ({stale_days} days ago): run fetch-data for current figures",
            a.symbol,
            day(last_t)
        ));
    }
    // Benchmark over the same windows: cut at the stock's last bar.
    let (bench, _) = drop_spikes(&read(&a.benchmark)?);
    let bench: Vec<Candle> = bench
        .into_iter()
        .filter(|c| c.open_time <= last_t)
        .collect();
    if bench.is_empty() {
        facts.notes.push(format!(
            "benchmark {} not cached: no relative returns",
            a.benchmark
        ));
    } else {
        price_facts(&mut facts, a.benchmark.as_str(), &bench, &src, false);
    }
    // Dividends: the stock's list (a `.RTH` twin shares its stock's).
    let id = InstrumentId::new(venue.clone(), a.symbol.clone());
    let last = bars
        .last()
        .map(|c| c.open_time)
        .unwrap_or(Timestamp::from_millis(0));
    let (lists, _) = dividends::load(&a.data_dir, &venue, None)?;
    match lists.iter().find(|l| l.symbols.contains(&a.symbol)) {
        Some(l) => {
            let mine: Vec<Split> = splits
                .iter()
                .filter(|x| x.instrument == id)
                .cloned()
                .collect();
            let (n, total) = trailing_dividends(&l.dividends, &id, &mine, last);
            let close = bars.last().map(|c| c.close.get()).unwrap_or(Decimal::ONE);
            facts.add(
                format!(
                    "{sym} dividends per share with an ex-date in the last year ({n} payments)"
                ),
                format!("{} USD", total.normalize()),
                day(last),
                "eToro dividend list",
            );
            if let Some(y) = total.checked_div(close) {
                facts.add(
                    format!("{sym} trailing dividend yield"),
                    format!("{}%", fixed(y * Decimal::ONE_HUNDRED, 2)),
                    day(last),
                    "eToro dividend list / last close",
                );
            }
        }
        None => facts.notes.push(format!(
            "no dividend list for {sym} (`fetch-data --venue etoro` writes one for stocks)"
        )),
    }
    if a.no_backtests {
        facts
            .notes
            .push("backtests skipped (--no-backtests)".to_owned());
    } else {
        add_backtests(&mut facts, a, &bars, &dropped).await;
    }
    let ticker = sym.trim_end_matches(".RTH").to_owned();
    add_sec(&mut facts, &a.data_dir, &ticker).await;
    add_macro(&mut facts, &a.data_dir);
    Ok(facts)
}

// ---- the checker ----

/// The sign written right before a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sign {
    None,
    Plus,
    Minus,
}

/// Numbers in prose: digits, with `,` or `.` between digits (thousands
/// separators dropped), each with the sign written right before it: `-`
/// (hyphen-minus) or `−` (U+2212) is minus, `+` plus, when nothing
/// alphanumeric precedes the sign (`2023-2026` and `10-K` carry none). An
/// en dash is never a sign (`2023–2026` is a range), and parentheses are
/// plain (not an accounting negative).
fn numbers(s: &str) -> Vec<(Sign, String)> {
    let b: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len()
                && (b[i].is_ascii_digit()
                    || ((b[i] == ',' || b[i] == '.')
                        && i + 1 < b.len()
                        && b[i + 1].is_ascii_digit()
                        && i > start))
            {
                i += 1;
            }
            let sign = match start.checked_sub(1).map(|j| (b[j], j)) {
                Some((c, j)) if j == 0 || !b[j - 1].is_alphanumeric() => match c {
                    '-' | '\u{2212}' => Sign::Minus,
                    '+' => Sign::Plus,
                    _ => Sign::None,
                },
                _ => Sign::None,
            };
            out.push((sign, b[start..i].iter().filter(|c| **c != ',').collect()));
        } else {
            i += 1;
        }
    }
    out
}

/// Citations `[F3]` / `[F3, F7]` in `s`, and `s` with them removed.
fn citations(s: &str) -> (Vec<String>, String) {
    let mut ids = Vec::new();
    let mut rest = String::new();
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < s.len() {
        if bytes[i] == b'['
            && let Some(len) = s[i..].find(']')
        {
            let inner = &s[i + 1..i + len];
            let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
            let all_ids = !parts.is_empty()
                && parts.iter().all(|p| {
                    p.len() > 1 && p.starts_with('F') && p[1..].bytes().all(|b| b.is_ascii_digit())
                });
            if all_ids {
                ids.extend(parts.iter().map(|p| (*p).to_owned()));
                rest.push(' ');
                i += len + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        rest.push(ch);
        i += ch.len_utf8();
    }
    (ids, rest)
}

/// Sentences: split at `.`/`!`/`?` followed by whitespace, and at line
/// ends, after an ordered-list marker is stripped from each line. A
/// decimal point is followed by a digit, so it never splits. A Markdown
/// table row (a line starting with `|`) is one sentence, never split.
fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        // A Markdown table row is one sentence: its cells read together.
        if line.trim_start().starts_with('|') {
            out.push(line.to_owned());
            continue;
        }
        let mut cur = String::new();
        let mut chars = strip_list_marker(line).chars().peekable();
        while let Some(c) = chars.next() {
            cur.push(c);
            if matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|n| n.is_whitespace()) {
                out.push(std::mem::take(&mut cur));
            }
        }
        if !cur.trim().is_empty() {
            out.push(cur);
        }
    }
    out
}

/// A Markdown ordered-list marker (`3. `) at the start of `s`, stripped.
fn strip_list_marker(s: &str) -> &str {
    let t = s.trim_start();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && t[digits..].starts_with(". ") {
        &t[digits + 2..]
    } else {
        s
    }
}

/// What is wrong with `text` against `facts`: every number in a sentence
/// must appear in the label, value or date of a fact that sentence cites
/// (`[F3]`), and every citation must name a fact. Empty = accepted.
///
/// Signs: a number written without one matches the cited number of
/// either sign ("fell 25.0%" for a fact of `-25.0%`); one written with a
/// minus (`-` or `−`) needs a cited negative, one with a plus a cited
/// number that isn't negative. So a sign flipped in writing is refused;
/// one flipped in words ("rose 25.0%" for `-25.0%`) is not caught.
///
/// This proves each figure was copied from a cited fact. It can't prove
/// the sentence around it reads the fact right: that is what the table at
/// the end of the note is for.
pub fn check(text: &str, facts: &[Fact]) -> Vec<String> {
    let mut problems = Vec::new();
    for sentence in sentences(text) {
        let (ids, rest) = citations(&sentence);
        let mut allowed: BTreeSet<(Sign, String)> = BTreeSet::new();
        for id in &ids {
            match facts.iter().find(|f| &f.id == id) {
                Some(f) => {
                    for field in [&f.label, &f.value, &f.as_of] {
                        allowed.extend(numbers(field));
                    }
                }
                None => problems.push(format!("[{id}] names no fact: \"{}\"", sentence.trim())),
            }
        }
        for (sign, n) in numbers(&rest) {
            let cited = |s: Sign| allowed.contains(&(s, n.clone()));
            let ok = match sign {
                Sign::None => cited(Sign::None) || cited(Sign::Plus) || cited(Sign::Minus),
                Sign::Plus => cited(Sign::Plus) || cited(Sign::None),
                Sign::Minus => cited(Sign::Minus),
            };
            if ok {
                continue;
            }
            let shown = match sign {
                Sign::None => n.clone(),
                Sign::Plus => format!("+{n}"),
                Sign::Minus => format!("-{n}"),
            };
            let flipped = cited(Sign::None) || cited(Sign::Plus) || cited(Sign::Minus);
            problems.push(if flipped {
                format!(
                    "{shown} has the opposite sign of the fact this sentence cites: \"{}\"",
                    sentence.trim()
                )
            } else {
                format!(
                    "{shown} is in no fact this sentence cites: \"{}\"",
                    sentence.trim()
                )
            });
        }
    }
    problems
}

// ---- the writer ----

const SYSTEM: &str = "You write short equity research notes for a private investor. \
You are given a table of facts computed from market data and company filings; it is the only \
source of figures you may use. Rules:\n\
- Every sentence that contains a number must cite, in square brackets right after it, the fact \
id(s) the number comes from, like [F3] or [F3, F7]. Copy each number exactly as the table writes \
it (same digits and decimals). Do not round, convert, add, subtract or compute new figures; do not \
write numbers from memory, not even years or counts, unless they appear in a fact you cite.\n\
- Do not number headings or lists; use '-' bullets.\n\
- Structure: '## Summary', '## Price and risk', '## Business and fundamentals', '## Risks', \
'## Interpretation'. In Interpretation, say plainly that it is your reading of the facts, not a \
measurement.\n\
- You may describe what the company does in general words, without figures.\n\
- No price targets, no buy, sell or hold advice, no predictions stated as fact.\n\
- Where a fact the reader would expect is missing (for example no fundamentals), say so.\n\
- Write in plain English, 400 to 900 words, Markdown only, no preamble.";

/// The text blocks Claude answered with. A server-side fallback replies
/// after a `fallback` block: only what follows the last one is the
/// answering model's.
fn reply_text(content: &[BetaContentBlock]) -> String {
    let start = content
        .iter()
        .rposition(|b| b.kind() == "fallback")
        .map_or(0, |i| i + 1);
    content[start..]
        .iter()
        .filter_map(|b| match b {
            BetaContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Tokens one reply used, and the model that answered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    pub model: String,
    pub input: u64,
    pub output: u64,
}

/// List price in USD per million (input, output) tokens, standard tier,
/// global routing: platform.claude.com/docs/en/about-claude/pricing, read
/// 2026-12-24. Unknown model → `None`.
fn price_per_million(model: &str) -> Option<(Decimal, Decimal)> {
    match model {
        "claude-opus-5-6" | "claude-opus-5-5" => Some((Decimal::from(4), Decimal::from(20))),
        "claude-sonnet-5-6" | "claude-sonnet-5-5" => Some((Decimal::from(2), Decimal::from(10))),
        _ => None,
    }
}

/// One line on what the replies cost: tokens, and USD at list price when
/// every answering model's price is known (an estimate: cache, batch and
/// priority pricing aren't modelled; thinking is in the output tokens).
pub fn cost_line(usage: &[Usage]) -> String {
    let input: u64 = usage.iter().map(|u| u.input).sum();
    let output: u64 = usage.iter().map(|u| u.output).sum();
    let mut usd = Decimal::ZERO;
    let mut unknown: Vec<&str> = Vec::new();
    for u in usage {
        match price_per_million(&u.model) {
            Some((i, o)) => {
                usd += (Decimal::from(u.input) * i + Decimal::from(u.output) * o)
                    / Decimal::from(1_000_000u32)
            }
            None if !unknown.contains(&u.model.as_str()) => unknown.push(&u.model),
            None => {}
        }
    }
    let tokens = format!(
        "{input} input + {output} output tokens over {} request(s)",
        usage.len()
    );
    if unknown.is_empty() {
        format!("cost: {tokens}, about {} USD at list price", fixed(usd, 2))
    } else {
        format!("cost: {tokens} (no price known for {})", unknown.join(", "))
    }
}

/// Asks `model` for the prose and checks it: one retry with the problems
/// listed. Returns the accepted text, or the last draft and its problems.
/// Each reply's tokens go to `usage`, also when a later step fails: a
/// reply is billed whatever happens next.
pub async fn write(
    client: &Client,
    model: &str,
    symbol: &str,
    facts: &Facts,
    usage: &mut Vec<Usage>,
) -> anyhow::Result<Result<String, (String, Vec<String>)>> {
    let mut prompt = format!(
        "Write a research note on {symbol} from these facts.\n\n{}",
        facts.table()
    );
    if !facts.notes.is_empty() {
        prompt.push_str("\nData notes (not facts; no figures from here):\n");
        for n in &facts.notes {
            prompt.push_str(&format!("- {n}\n"));
        }
    }
    let mut params = MessageCreateParams::new(model, [BetaMessageParam::user(prompt)], MAX_TOKENS)
        .system(SYSTEM)
        .thinking(BetaThinkingConfigAdaptive::new())
        .output_config(BetaOutputConfig::new().effort(BetaEffortLevel::High))
        .add_beta("server-side-fallback-2026-07-01")
        .fallbacks(BetaFallbacksParam::Default);
    let mut last = (String::new(), Vec::new());
    for attempt in 0..2 {
        let mut message = client
            .beta()
            .messages()
            .create(params.clone())
            .await
            .context("asking Claude for the note")?;
        usage.push(Usage {
            model: message.model.as_str().to_owned(),
            input: u64::try_from(message.usage.input_tokens).unwrap_or(0),
            output: u64::try_from(message.usage.output_tokens).unwrap_or(0),
        });
        match message.stop_reason {
            Some(BetaStopReason::Refusal) => bail!("Claude declined to write the note"),
            Some(BetaStopReason::MaxTokens) => bail!("the note ran past {MAX_TOKENS} tokens"),
            _ => {}
        }
        let text = reply_text(&message.content);
        let problems = check(&text, &facts.list);
        if problems.is_empty() {
            return Ok(Ok(text));
        }
        last = (text, problems);
        if attempt == 0 {
            // Keep the conversation append-only: the reply goes back as
            // answered (from the last fallback block on), then the problems.
            if let Some(i) = message.content.iter().rposition(|b| b.kind() == "fallback") {
                message.content.drain(..i);
            }
            let list: String = last.1.iter().map(|p| format!("- {p}\n")).collect();
            params = params
                .add_message(message)
                .add_message(BetaMessageParam::user(format!(
                    "The checker refused the note: each number must appear in a fact its sentence \
                 cites. Problems:\n{list}\nRewrite the whole note following the rules."
                )));
        }
    }
    Ok(Err(last))
}

/// The note as written to disk: header, prose, data notes, fact table.
pub fn render(symbol: &str, model: &str, today: &str, prose: &str, facts: &Facts) -> String {
    let mut s = format!(
        "# {symbol}: research note, {today}\n\n\
         _Written by {model} from the fact table at the end, which this program computed. \
         Every figure in the text cites its fact; a checker refused any that didn't. \
         The interpretation is the model's opinion. Not investment advice._\n\n"
    );
    s.push_str(prose.trim());
    s.push_str("\n\n## Facts\n\n");
    s.push_str(&facts.table());
    if !facts.notes.is_empty() {
        s.push_str("\n## Data notes\n\n");
        for n in &facts.notes {
            s.push_str(&format!("- {n}\n"));
        }
    }
    s
}

pub async fn run(a: ResearchArgs) -> anyhow::Result<()> {
    let facts = gather(&a).await?;
    if a.facts_only {
        print!("{}", facts.table());
        for n in &facts.notes {
            eprintln!("note: {n}");
        }
        return Ok(());
    }
    let client = Client::from_env()
        .context("no Claude credentials: run `ant auth login`, or set ANTHROPIC_API_KEY")?;
    let today = day(Timestamp::from_millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as i64,
    ));
    let out = a.out.clone().unwrap_or_else(|| {
        a.data_dir
            .join("research")
            .join(format!("{}-{today}.md", a.symbol))
    });
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut usage = Vec::new();
    let written = write(&client, &a.model, a.symbol.as_str(), &facts, &mut usage).await;
    if !usage.is_empty() {
        eprintln!("{}", cost_line(&usage));
    }
    match written? {
        Ok(prose) => {
            std::fs::write(
                &out,
                render(a.symbol.as_str(), &a.model, &today, &prose, &facts),
            )
            .with_context(|| format!("writing {}", out.display()))?;
            println!("{}", out.display());
            Ok(())
        }
        Err((draft, problems)) => {
            let rejected = out.with_extension("rejected.md");
            std::fs::write(
                &rejected,
                render(a.symbol.as_str(), &a.model, &today, &draft, &facts),
            )?;
            for p in &problems {
                eprintln!("checker: {p}");
            }
            bail!(
                "the note cited figures that aren't in its facts twice; draft kept at {}",
                rejected.display()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anthropic::transport::mock::MockHttpClient;
    use bot_core::{CandleSpec, DividendSpec, Notional, Price, Qty, SplitSpec};
    use rust_decimal_macros::dec;

    fn nvda() -> InstrumentId {
        InstrumentId::new(VenueId::new("etoro").unwrap(), Symbol::new("NVDA").unwrap())
    }

    /// A daily bar opening `day` days after the epoch, every price `close`.
    fn bar(day: i64, close: Decimal) -> Candle {
        Candle::new(CandleSpec {
            instrument: nvda(),
            interval: Interval::D1,
            open_time: Timestamp::from_millis(day * DAY_MS),
            close_time: Timestamp::from_millis((day + 1) * DAY_MS - 1),
            open: Price::new(close),
            high: Price::new(close),
            low: Price::new(close),
            close: Price::new(close),
            volume: Qty::new(dec!(1)),
            quote_volume: Notional::new(close),
        })
        .unwrap()
    }

    fn closes(c: &[Candle]) -> Vec<Decimal> {
        c.iter().map(|c| c.close.get()).collect()
    }

    #[test]
    fn returns_and_drawdown_read_the_closes() {
        let bars = [
            bar(0, dec!(50)),
            bar(200, dec!(80)),
            bar(400, dec!(40)),
            bar(730, dec!(60)),
        ];
        // One year back from day 730 is day 365: the last bar opening by
        // then is day 200 (80). 60 / 80 − 1 = −25%.
        let (r, start) = window_return(&bars, 1).unwrap();
        assert_eq!(pct(r), "-25.0%");
        assert_eq!(start.close.get(), dec!(80));
        // Three years reach before the first bar.
        assert!(window_return(&bars, 3).is_none());
        // Peak 80, trough 40 after it: −50%.
        let (dd, peak, trough) = max_drawdown(&bars).unwrap();
        assert_eq!(pct(-dd), "-50.0%");
        assert_eq!((peak.close.get(), trough.close.get()), (dec!(80), dec!(40)));
    }

    #[test]
    fn a_bar_that_jumps_and_comes_back_is_dropped_a_crash_is_not() {
        let spiky = [
            bar(0, dec!(100)),
            bar(1, dec!(101)),
            bar(2, dec!(25)),
            bar(3, dec!(102)),
            bar(4, dec!(103)),
        ];
        let (kept, dropped) = drop_spikes(&spiky);
        assert_eq!(closes(&kept), [dec!(100), dec!(101), dec!(102), dec!(103)]);
        assert_eq!(dropped, [Timestamp::from_millis(2 * DAY_MS)]);
        // 100 → 60 and it stays there: real, kept.
        let crash = [bar(0, dec!(100)), bar(1, dec!(60)), bar(2, dec!(61))];
        let (kept, dropped) = drop_spikes(&crash);
        assert_eq!(kept.len(), 3);
        assert!(dropped.is_empty());
    }

    fn split(at_day_ms: i64, ratio: Decimal) -> Split {
        Split::new(SplitSpec {
            instrument: nvda(),
            ratio,
            at: Timestamp::from_millis(at_day_ms),
        })
        .unwrap()
    }

    #[test]
    fn bars_before_a_split_are_put_on_todays_scale() {
        let bars = [bar(0, dec!(400)), bar(1, dec!(404)), bar(2, dec!(101))];
        // The venue switched scale right after bar 1 closed: 400 / 4 = 100,
        // 404 / 4 = 101, bar 2 already new.
        let s = split(2 * DAY_MS, dec!(4));
        assert_eq!(
            closes(&split_adjusted(&bars, &[s])),
            [dec!(100), dec!(101), dec!(101)]
        );
    }

    fn dividend(id: &InstrumentId, day: i64, per_unit: Decimal) -> bot_core::Dividend {
        bot_core::Dividend::new(DividendSpec {
            instrument: id.clone(),
            per_unit,
            at: Timestamp::from_millis(day * DAY_MS),
        })
        .unwrap()
    }

    #[test]
    fn trailing_dividends_count_one_symbol_on_todays_scale() {
        let rth = InstrumentId::new(
            VenueId::new("etoro").unwrap(),
            Symbol::new("NVDA.RTH").unwrap(),
        );
        let divs = [
            dividend(&nvda(), 10, dec!(0.04)),
            dividend(&rth, 10, dec!(0.04)),
            dividend(&nvda(), 300, dec!(0.25)),
            dividend(&nvda(), 400, dec!(0.25)),
        ];
        // Window: days 5 to 370. Day 10's 0.04 came before the 4:1 split on
        // day 20 → 0.01; day 300 0.25; day 400 after the window; the twin's
        // row is not NVDA's. 0.01 + 0.25 = 0.26 over 2 payments.
        let s = split(20 * DAY_MS, dec!(4));
        let (n, total) =
            trailing_dividends(&divs, &nvda(), &[s], Timestamp::from_millis(370 * DAY_MS));
        assert_eq!((n, total), (2, dec!(0.26)));
    }

    /// Days from the epoch to 2020-01-01.
    const Y2020: i64 = 18_262;

    /// A cache holding `etoro:ACME` daily bars from 2020-01-01 (every
    /// price of a bar its close) and eToro's $1-per-order fee.
    fn acme_cache(name: &str, closes: &[Decimal]) -> PathBuf {
        use bot_core::{Asset, AssetClass, Instrument, InstrumentSpec};
        let dir = std::env::temp_dir().join(format!("research-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = backtest::DataDir::new(dir.clone());
        let id: InstrumentId = "etoro:ACME".parse().unwrap();
        data.write_instrument(
            &Instrument::new(InstrumentSpec {
                id: id.clone(),
                class: AssetClass::Spot,
                base: Asset::new("ACME").unwrap(),
                quote: Asset::new("USD").unwrap(),
                tick_size: Price::new(dec!(0.00000001)),
                lot_size: Qty::new(dec!(0.000001)),
                min_qty: Qty::new(dec!(0.000001)),
                min_notional: Notional::new(dec!(10)),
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
                let b = bar(Y2020 + i as i64, *c);
                Candle::new(CandleSpec {
                    instrument: id.clone(),
                    interval: Interval::D1,
                    open_time: b.open_time,
                    close_time: b.close_time,
                    open: b.open,
                    high: b.high,
                    low: b.low,
                    close: b.close,
                    volume: b.volume,
                    quote_volume: b.quote_volume,
                })
                .unwrap()
            })
            .collect();
        data.write_klines(&id, Interval::D1, &bars).unwrap();
        data.write_fee(
            &id,
            &backtest::VenueFee {
                kind: backtest::FeeKind::PerOrder { amount: dec!(1) },
                source: "test".into(),
            },
        )
        .unwrap();
        dir
    }

    fn acme_args(dir: &Path) -> ResearchArgs {
        ResearchArgs {
            symbol: Symbol::new("ACME").unwrap(),
            venue: "etoro".into(),
            benchmark: Symbol::new("SPY").unwrap(),
            data_dir: dir.to_owned(),
            model: DEFAULT_MODEL.into(),
            out: None,
            facts_only: true,
            no_backtests: false,
        }
    }

    #[test]
    fn the_backtest_window_is_five_years_or_the_cache_after_bad_bars() {
        let t = |d: i64| Timestamp::from_millis(d * DAY_MS);
        let days =
            |from: i64, to: i64| -> Vec<Candle> { (from..=to).map(|d| bar(d, dec!(1))).collect() };
        // 6 years cached: 5 × 365 days back from 2025-12-30 (day 20452).
        let six = days(Y2020 - 365, 20_452);
        assert_eq!(
            backtest_window(&six, &[]),
            Some(("2020-12-31".into(), "2025-12-31".into(), false))
        );
        // 1 year cached: from its first bar.
        let one = days(Y2020, Y2020 + 365);
        assert_eq!(
            backtest_window(&one, &[]),
            Some(("2020-01-01".into(), "2021-01-01".into(), false))
        );
        // A bar left out on day 10 of it: 60 kept bars after it (days
        // 11..70) are warm-up, day 71 (2020-03-12) starts.
        let gap: Vec<Candle> = one
            .iter()
            .filter(|c| c.open_time != t(Y2020 + 10))
            .cloned()
            .collect();
        assert_eq!(
            backtest_window(&gap, &[t(Y2020 + 10)]),
            Some(("2020-03-12".into(), "2021-01-01".into(), true))
        );
        // One long before the 5 years moves nothing; one with fewer than
        // 60 bars after it leaves no window.
        assert_eq!(
            backtest_window(&six, &[t(Y2020 - 300)]),
            Some(("2020-12-31".into(), "2025-12-31".into(), false))
        );
        assert_eq!(backtest_window(&one, &[t(Y2020 + 320)]), None);
    }

    #[tokio::test]
    async fn backtests_become_facts_labelled_model_output() {
        // 60 days at 100, 10 at 110, 10 at 90 (days 0..79 from 2020-01-01).
        let closes: Vec<Decimal> = (0..80)
            .map(|i| match i {
                0..60 => dec!(100),
                60..70 => dec!(110),
                _ => dec!(90),
            })
            .collect();
        let dir = acme_cache("bt", &closes);
        let mut f = Facts::default();
        let bars: Vec<Candle> = closes
            .iter()
            .enumerate()
            .map(|(i, c)| bar(Y2020 + i as i64, *c))
            .collect();
        add_backtests(&mut f, &acme_args(&dir), &bars, &[]).await;
        let value = |label: &str| {
            f.list
                .iter()
                .find(|x| x.label == format!("ACME backtest (model output), {label}"))
                .unwrap_or_else(|| panic!("{label}: {:#?} {:?}", f.list, f.notes))
                .value
                .clone()
        };
        // buy_and_hold buys on day 0's close at day 1's open: 100 + 5 bps =
        // 100.05, units ⌊(9000 − 1 fee) / 100.05⌋ = 89.945027, cash left
        // 10000 − 8998.99995135 − 1 = 1000.00004865. Last close 90: equity
        // 9095.05247865, −9.05%; peak at 110: 10893.95301865, fall 16.51%.
        // Held at the closes of days 1..79: 79 / 80 = 98.75%.
        assert_eq!(value("buy_and_hold: total return"), "-9.0%");
        assert_eq!(
            value("buy_and_hold: largest fall of equity from a peak"),
            "-16.5%"
        );
        assert_eq!(
            value("buy_and_hold: time in market (share of daily closes holding the stock)"),
            "98.8%"
        );
        // sma_trend: day 60's close 110 > SMA(50) 100.2 → buy at day 61's
        // open 110.055: 81.768206 units. Day 70: 90 < (39·100 + 10·110 +
        // 90) / 50 = 101.8 → sell at day 71's open 90 − 5 bps = 89.955.
        // Equity 10000 − 81.768206 · (110.055 − 89.955) − 2 = 8354.4590594:
        // −16.46%, the low too (peak = the starting 10000). Held days
        // 61..70: 10 / 80.
        let sma = "sma_trend (SMA 50, band 0, entries reinvest realized P&L)";
        assert_eq!(value(&format!("{sma}: total return")), "-16.5%");
        assert_eq!(
            value(&format!("{sma}: largest fall of equity from a peak")),
            "-16.5%"
        );
        assert_eq!(
            value(&format!(
                "{sma}: time in market (share of daily closes holding the stock)"
            )),
            "12.5%"
        );
        // Both lost: a negative Sharpe each, two decimals.
        let sharpe = value(
            "buy_and_hold: Sharpe ratio (daily equity returns, annualized, risk-free rate zero)",
        );
        assert!(sharpe.starts_with('-') && sharpe.split('.').nth(1).unwrap().len() == 2);
        assert!(f.list.iter().all(|x| x.as_of == "2020-01-01 to 2020-03-20"));
        assert_eq!(f.list.len(), 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sma_trend_reenters_with_what_its_losses_left() {
        // As above, then 3 days at 130. Realized after the first round trip:
        // 81.768206 · (89.955 − 110.055) − 2 fees = −1645.5409406, so the
        // entry is 9000 − 1645.5409406 = 7354.4590594 (cash 8354.4590594
        // covers it; a fixed 9000 would be refused). Day 80's close 130 >
        // SMA(50) (29·100 + 10·110 + 10·90 + 130) / 50 = 100.6 → buy at
        // day 81's open 130.065: ⌊(7354.4590594 − 1) / 130.065⌋ = 56.536801
        // units, cash 1000.000037335. Equity at 130: 8349.784167335,
        // −16.50% (the low, under the 8354.46 before). Held days 61..70 and
        // 81..82: 12 / 83 = 14.5%. Nothing refused.
        let closes: Vec<Decimal> = (0..83)
            .map(|i| match i {
                0..60 => dec!(100),
                60..70 => dec!(110),
                70..80 => dec!(90),
                _ => dec!(130),
            })
            .collect();
        let dir = acme_cache("refused", &closes);
        let bars: Vec<Candle> = closes
            .iter()
            .enumerate()
            .map(|(i, c)| bar(Y2020 + i as i64, *c))
            .collect();
        let mut f = Facts::default();
        add_backtests(&mut f, &acme_args(&dir), &bars, &[]).await;
        let value = |metric: &str| {
            f.list
                .iter()
                .find(|x| {
                    x.label
                        == format!(
                            "ACME backtest (model output), sma_trend (SMA 50, band 0, entries reinvest realized P&L): {metric}"
                        )
                })
                .unwrap_or_else(|| panic!("{metric}: {:#?}", f.list))
                .value
                .clone()
        };
        assert_eq!(value("total return"), "-16.5%");
        assert_eq!(value("largest fall of equity from a peak"), "-16.5%");
        assert_eq!(
            value("time in market (share of daily closes holding the stock)"),
            "14.5%"
        );
        assert!(!f.list.iter().any(|x| x.label.contains("orders refused")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const COMPANY_FACTS: &str = r#"{"cik":1,"entityName":"ACME CORP","facts":{"us-gaap":{
      "Revenues":{"label":"Revenues","units":{"USD":[
        {"end":"2022-12-31","val":50000000000,"form":"10-K","fy":2022,"fp":"FY","frame":"CY2022"}]}},
      "RevenueFromContractWithCustomerExcludingAssessedTax":{"units":{"USD":[
        {"end":"2023-12-31","val":60000000000,"form":"10-K","frame":"CY2023"},
        {"end":"2024-12-31","val":90000000000,"form":"10-K","frame":"CY2024"},
        {"end":"2024-12-31","val":90000000000,"form":"10-K"},
        {"end":"2024-09-29","val":25000000000,"form":"10-Q","frame":"CY2024Q3"}]}},
      "NetIncomeLoss":{"units":{"USD":[
        {"end":"2024-12-31","val":22500000000,"form":"10-K","frame":"CY2024"},
        {"end":"2023-12-31","val":12000000000,"form":"10-K","frame":"CY2023"}]}},
      "EarningsPerShareDiluted":{"units":{"USD/shares":[
        {"end":"2024-12-31","val":2.94,"form":"10-K","frame":"CY2024"}]}}}}}"#;

    #[test]
    fn sec_facts_take_whole_year_10k_rows_of_the_newest_tag() {
        let mut f = Facts::default();
        sec_facts(&mut f, COMPANY_FACTS).unwrap();
        let got: Vec<(&str, &str)> = f
            .list
            .iter()
            .map(|f| (f.label.as_str(), f.value.as_str()))
            .collect();
        // Revenue tag with the newest year wins (2024, 2023; the 10-Q, the
        // frameless duplicate and the old tag's 2022 are not used). Growth
        // 90 / 60 − 1 = +50.0%; margin 22.5 / 90 = 25.0%.
        assert_eq!(
            got,
            [
                (
                    "ACME CORP revenue, fiscal year ending 2024-12-31",
                    "90.00 bn USD"
                ),
                (
                    "ACME CORP revenue, fiscal year ending 2023-12-31",
                    "60.00 bn USD"
                ),
                (
                    "ACME CORP net income, fiscal year ending 2024-12-31",
                    "22.50 bn USD"
                ),
                (
                    "ACME CORP net income, fiscal year ending 2023-12-31",
                    "12.00 bn USD"
                ),
                (
                    "ACME CORP diluted EPS, fiscal year ending 2024-12-31",
                    "2.94 USD"
                ),
                (
                    "ACME CORP revenue growth, fiscal year ending 2024-12-31 vs prior year",
                    "+50.0%"
                ),
                (
                    "ACME CORP net margin, fiscal year ending 2024-12-31",
                    "25.0%"
                ),
                // The one quarter SEC frames: no year-earlier one to grow from.
                (
                    "ACME CORP revenue, quarter ending 2024-09-29 (SEC frame CY2024Q3)",
                    "25.00 bn USD"
                ),
            ]
        );
        assert_eq!(f.list[0].id, "F1");
        assert_eq!(f.list[6].id, "F7");
    }

    const QUARTERS: &str = r#"{"cik":2,"entityName":"QCO","facts":{"us-gaap":{
      "RevenueFromContractWithCustomerExcludingAssessedTax":{"units":{"USD":[
        {"end":"2023-10-29","val":18120000000,"form":"10-Q","frame":"CY2023Q3"},
        {"end":"2024-04-28","val":26044000000,"form":"10-Q","frame":"CY2024Q1"},
        {"end":"2024-07-28","val":30040000000,"form":"10-Q","frame":"CY2024Q2"},
        {"end":"2024-07-28","val":1,"form":"10-Q","frame":"CY2024Q2I"},
        {"end":"2024-10-27","val":35082000000,"form":"10-Q","frame":"CY2024Q3"},
        {"end":"2024-10-27","val":35082000000,"form":"10-Q"},
        {"end":"2024-10-27","val":91166000000,"form":"10-Q"},
        {"end":"2025-01-26","val":39331000000,"form":"10-K","frame":"CY2024Q4"},
        {"end":"2025-01-26","val":130497000000,"form":"8-K","frame":"CY2024Q4"}]}},
      "NetIncomeLoss":{"units":{"USD":[
        {"end":"2024-01-28","val":12285000000,"form":"10-K","frame":"CY2023Q4"},
        {"end":"2024-04-28","val":14881000000,"form":"10-Q","frame":"CY2024Q1"},
        {"end":"2024-07-28","val":16599000000,"form":"10-Q","frame":"CY2024Q2"},
        {"end":"2024-10-27","val":19309000000,"form":"10-Q","frame":"CY2024Q3"},
        {"end":"2025-01-26","val":22091000000,"form":"10-K","frame":"CY2024Q4"}]}}}}}"#;

    #[test]
    fn quarters_are_the_ones_sec_frames_and_grow_over_the_same_quarter() {
        let mut f = Facts::default();
        sec_facts(&mut f, QUARTERS).unwrap();
        let got: Vec<(&str, &str)> = f
            .list
            .iter()
            .map(|f| (f.label.as_str(), f.value.as_str()))
            .collect();
        // No whole-year frame: no annual facts. Revenue: the newest four
        // framed quarters (the 10-K's Q4 included; the instant, the
        // frameless duplicate and year-to-date rows, and the 8-K not).
        // Net income: CY2023Q4 is the fifth. Growth only for CY2024Q3,
        // the one with its CY2023Q3: 35.082 / 18.12 − 1 = +93.6%.
        assert_eq!(
            got,
            [
                (
                    "QCO revenue, quarter ending 2025-01-26 (SEC frame CY2024Q4)",
                    "39.33 bn USD"
                ),
                (
                    "QCO revenue, quarter ending 2024-10-27 (SEC frame CY2024Q3)",
                    "35.08 bn USD"
                ),
                (
                    "QCO revenue, quarter ending 2024-07-28 (SEC frame CY2024Q2)",
                    "30.04 bn USD"
                ),
                (
                    "QCO revenue, quarter ending 2024-04-28 (SEC frame CY2024Q1)",
                    "26.04 bn USD"
                ),
                (
                    "QCO net income, quarter ending 2025-01-26 (SEC frame CY2024Q4)",
                    "22.09 bn USD"
                ),
                (
                    "QCO net income, quarter ending 2024-10-27 (SEC frame CY2024Q3)",
                    "19.31 bn USD"
                ),
                (
                    "QCO net income, quarter ending 2024-07-28 (SEC frame CY2024Q2)",
                    "16.60 bn USD"
                ),
                (
                    "QCO net income, quarter ending 2024-04-28 (SEC frame CY2024Q1)",
                    "14.88 bn USD"
                ),
                (
                    "QCO revenue growth, quarter ending 2024-10-27 vs quarter ending 2023-10-29 \
                     (SEC frames CY2024Q3 vs CY2023Q3)",
                    "+93.6%"
                ),
            ]
        );
        assert_eq!(f.list[8].as_of, "2024-10-27 vs 2023-10-29");
        assert!(
            f.notes.iter().any(|n| n.contains("no annual revenue")),
            "{:?}",
            f.notes
        );
    }

    #[test]
    fn only_duration_quarters_are_quarter_frames() {
        assert_eq!(quarter_frame("CY2024Q3"), Some((2024, 3)));
        assert_eq!(quarter_frame("CY2024Q3I"), None);
        assert_eq!(quarter_frame("CY2024"), None);
        assert_eq!(quarter_frame("CY2024Q5"), None);
        assert!(year_frame("CY2024") && !year_frame("CY2024Q1"));
    }

    #[test]
    fn the_ticker_map_gives_the_cik() {
        let map = r#"{"0":{"cik_str":1045810,"ticker":"NVDA","title":"NVIDIA CORP"},
                      "1":{"cik_str":320193,"ticker":"AAPL","title":"Apple Inc."}}"#;
        assert_eq!(
            cik_of(map, "nvda").unwrap(),
            Some((1045810, "NVIDIA CORP".to_owned()))
        );
        assert_eq!(cik_of(map, "MSFT").unwrap(), None);
    }

    fn table() -> Facts {
        let mut f = Facts::default();
        f.add(
            "NVDA price return over 1 year",
            "-25.0%".into(),
            "2025-12-21 to 2026-12-21".into(),
            "bars",
        );
        f.add(
            "NVDA 52-week high",
            "243.31 USD".into(),
            "2026-10-05".into(),
            "bars",
        );
        f
    }

    #[test]
    fn the_checker_accepts_only_numbers_its_sentence_cites() {
        let f = table();
        let ok = "## Summary\n\nNVDA fell 25.0% over the year [F1]. Its high was 243.31 USD [F2].\n\
                  - Both figures together: 25.0% and 243.31 [F1, F2].\n\
                  1. A numbered line, 243.31 [F2].\n\
                  The stock is volatile.";
        assert_eq!(check(ok, &f.list), Vec::<String>::new());

        // A number from memory, a rounded copy, an unknown id, and a
        // citation that sits in the next sentence.
        let bad = "It rose 12% in a year. It fell 25% [F1]. See [F9]. It fell 25.0%. [F1]";
        let problems = check(bad, &f.list);
        assert_eq!(problems.len(), 4, "{problems:#?}");
        assert!(problems[0].starts_with("12 is in no fact"));
        assert!(problems[1].starts_with("25 is in no fact"));
        assert!(problems[2].starts_with("[F9] names no fact"));
        assert!(problems[3].starts_with("25.0 is in no fact"));
    }

    #[test]
    fn numbers_read_the_sign_written_before_them() {
        use Sign::*;
        let n = |s: &str| numbers(s);
        let v = |x: &[(Sign, &str)]| -> Vec<(Sign, String)> {
            x.iter().map(|(s, d)| (*s, (*d).to_owned())).collect()
        };
        assert_eq!(
            n("-25.0% and \u{2212}3 and +1.5"),
            v(&[(Minus, "25.0"), (Minus, "3"), (Plus, "1.5")])
        );
        // Ranges, dates, form names, en dashes, parentheses, currency.
        assert_eq!(
            n("2023-2026, 2025-12-21, 10-K, 2023\u{2013}2026, (25.0%), $243.31"),
            v(&[
                (None, "2023"),
                (None, "2026"),
                (None, "2025"),
                (None, "12"),
                (None, "21"),
                (None, "10"),
                (None, "2023"),
                (None, "2026"),
                (None, "25.0"),
                (None, "243.31"),
            ])
        );
        // A bullet's dash is followed by a space, not a digit.
        assert_eq!(n("- 25.0%"), v(&[(None, "25.0")]));
    }

    #[test]
    fn the_checker_reads_the_forms_prose_writes_numbers_in() {
        let mut f = table();
        f.add(
            "NVDA revenue growth, 2023 to 2026",
            "+12.5%".into(),
            "2023-01-29 to 2026-01-25".into(),
            "SEC",
        );
        let ok = "NVDA fell \u{2212}25.0% over the year [F1]. \
                  It fell -25.0% [F1]. It fell 25.0 percent [F1]. \
                  The high was $243.31 [F2]. The high was 243.31 USD [F2]. \
                  The high (243.31 USD) came on 2026-10-05 [F2]. \
                  Revenue grew +12.5% from 2023\u{2013}2026 [F3]. Revenue grew 12.5% in 2023-2026 [F3].\n\
                  | measure | value | source |\n\
                  |---|---|---|\n\
                  | 1-year return | -25.0%. A fall. | [F1] |\n\
                  | 52-week high | $243.31 | [F2] |";
        assert_eq!(check(ok, &f.list), Vec::<String>::new());

        // A sign flipped in writing is refused, either way; a table row
        // citing another fact is refused like a sentence.
        let bad = "It rose +25.0% [F1]. Revenue fell -12.5% [F3].\n\
                   | 52-week high | 243.31 | [F1] |";
        let problems = check(bad, &f.list);
        assert_eq!(problems.len(), 4, "{problems:#?}");
        assert!(
            problems[0].starts_with("+25.0 has the opposite sign"),
            "{problems:#?}"
        );
        assert!(
            problems[1].starts_with("-12.5 has the opposite sign"),
            "{problems:#?}"
        );
        // "52" (in F2's label) and 243.31 (F2's value), not F1's.
        assert!(problems[2].starts_with("52 is in no fact"), "{problems:#?}");
        assert!(
            problems[3].starts_with("243.31 is in no fact"),
            "{problems:#?}"
        );
    }

    #[test]
    fn numbers_keep_decimals_and_drop_thousands_separators() {
        let plain = |v: Vec<(Sign, String)>| -> Vec<String> {
            v.into_iter()
                .map(|(s, n)| {
                    assert_eq!(s, Sign::None);
                    n
                })
                .collect()
        };
        assert_eq!(
            plain(numbers("Revenue was 1,234.5 bn, up 12% in 2024. End.")),
            ["1234.5", "12", "2024"]
        );
    }

    /// A Messages API reply carrying `content`.
    fn reply(content: serde_json::Value) -> String {
        serde_json::json!({
            "id": "msg_1", "type": "message", "role": "assistant",
            "model": DEFAULT_MODEL, "content": content,
            "stop_reason": "end_turn", "stop_sequence": null, "stop_details": null,
            "container": null, "context_management": null, "diagnostics": null,
            "usage": {"input_tokens": 10, "output_tokens": 20}
        })
        .to_string()
    }

    fn text(t: &str) -> serde_json::Value {
        serde_json::json!([{"type": "text", "text": t}])
    }

    fn client(mock: &MockHttpClient) -> Client {
        Client::builder()
            .api_key("test-key")
            .max_retries(0)
            .http_client(mock.clone())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn an_accepted_draft_is_written_from_one_request() {
        let mock = MockHttpClient::new();
        mock.push_json(200, reply(text("NVDA fell 25.0% [F1].")));
        let got = write(
            &client(&mock),
            DEFAULT_MODEL,
            "NVDA",
            &table(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(got, Ok("NVDA fell 25.0% [F1].".to_owned()));
        let req = mock.last_request();
        let body = req.json();
        assert_eq!(body["model"], DEFAULT_MODEL);
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(
            req.header("anthropic-beta")
                .is_some_and(|b| b.contains("server-side-fallback-2026-07-01"))
        );
        let prompt = body["messages"][0]["content"].to_string();
        assert!(
            prompt.contains("| F2 | NVDA 52-week high | 243.31 USD |"),
            "{prompt}"
        );
    }

    #[tokio::test]
    async fn a_refused_draft_is_retried_once_with_its_problems() {
        let mock = MockHttpClient::new();
        mock.push_json(200, reply(text("NVDA fell 26% [F1].")))
            .push_json(200, reply(text("NVDA fell 25.0% [F1].")));
        let got = write(
            &client(&mock),
            DEFAULT_MODEL,
            "NVDA",
            &table(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(got, Ok("NVDA fell 25.0% [F1].".to_owned()));
        let second = mock.requests()[1].json();
        let msgs = second["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "prompt, first draft, problems");
        assert_eq!(msgs[1]["role"], "assistant");
        assert!(msgs[2]["content"].to_string().contains("26 is in no fact"));
    }

    #[tokio::test]
    async fn two_refused_drafts_give_the_last_and_its_problems() {
        let mock = MockHttpClient::new();
        mock.push_json(200, reply(text("Up 3% [F1].")))
            .push_json(200, reply(text("Up 4% [F1].")));
        let got = write(
            &client(&mock),
            DEFAULT_MODEL,
            "NVDA",
            &table(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let (draft, problems) = got.unwrap_err();
        assert_eq!(draft, "Up 4% [F1].");
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("4 is in no fact"));
    }

    #[tokio::test]
    async fn only_text_after_a_fallback_block_is_the_answer() {
        let mock = MockHttpClient::new();
        mock.push_json(
            200,
            reply(serde_json::json!([
                {"type": "text", "text": "partial 99"},
                {"type": "fallback",
                 "from": {"model": DEFAULT_MODEL}, "to": {"model": "claude-opus-4-8"},
                 "trigger": {"type": "refusal", "category": null}},
                {"type": "text", "text": "NVDA fell 25.0% [F1]."}
            ])),
        );
        let got = write(
            &client(&mock),
            DEFAULT_MODEL,
            "NVDA",
            &table(),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(got, Ok("NVDA fell 25.0% [F1].".to_owned()));
    }

    #[test]
    fn the_cost_line_prices_tokens_at_list_price() {
        let u = |model: &str, input: u64, output: u64| Usage {
            model: model.into(),
            input,
            output,
        };
        // Opus 5.6: 12,000 · 4 / 1e6 = 0.048, 6,000 · 20 / 1e6 = 0.12;
        // Sonnet 5.6: 10,000 · 2 / 1e6 = 0.02, 2,000 · 10 / 1e6 = 0.02.
        // Total 0.208 → 0.21.
        assert_eq!(
            cost_line(&[
                u("claude-opus-5-6", 12_000, 6_000),
                u("claude-sonnet-5-6", 10_000, 2_000)
            ]),
            "cost: 22000 input + 8000 output tokens over 2 request(s), about 0.21 USD at list price"
        );
        // A model with no price: tokens only, the model named once.
        assert_eq!(
            cost_line(&[
                u("claude-x-1", 100, 50),
                u("claude-x-1", 1, 1),
                u("claude-opus-5-5", 1, 1)
            ]),
            "cost: 102 input + 52 output tokens over 3 request(s) (no price known for claude-x-1)"
        );
    }

    #[tokio::test]
    async fn every_reply_is_counted_also_a_refused_one() {
        let mock = MockHttpClient::new();
        mock.push_json(200, reply(text("Up 3% [F1].")))
            .push_json(200, reply(text("Up 4% [F1].")));
        let mut usage = Vec::new();
        write(&client(&mock), DEFAULT_MODEL, "NVDA", &table(), &mut usage)
            .await
            .unwrap()
            .unwrap_err();
        // Each canned reply used 10 input, 20 output tokens.
        let one = Usage {
            model: DEFAULT_MODEL.into(),
            input: 10,
            output: 20,
        };
        assert_eq!(usage, [one.clone(), one]);
    }

    #[test]
    fn the_note_ends_with_its_facts_and_notes() {
        let mut f = table();
        f.notes.push("fundamentals skipped".into());
        let note = render("NVDA", DEFAULT_MODEL, "2026-12-24", "Body [F1].", &f);
        assert!(note.starts_with("# NVDA: research note, 2026-12-24\n"));
        assert!(note.contains("Not investment advice"));
        let body = note.find("Body [F1].").unwrap();
        let facts = note.find("## Facts").unwrap();
        let notes = note
            .find("## Data notes\n\n- fundamentals skipped")
            .unwrap();
        assert!(body < facts && facts < notes);
    }
}
