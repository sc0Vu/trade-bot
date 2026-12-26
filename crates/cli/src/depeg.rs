//! Stablecoin peg guard: whether a quote coin (USDT, USDC) still trades at
//! a US dollar, as `MarketEvent::Depeg` transitions. The source behind
//! `backtest --depeg` and a run's `[depeg]`.
//!
//! Reference: Bitstamp's public hourly OHLC of the coin against USD
//! (`/api/v2/ohlc/{usdcusd,usdtusd}/?step=3600`), keyless, numbers as
//! text, continuous history (USDC from 2021-01-01, USDT from 2022; no
//! missing hour, checked 2026-12-26). Chosen over Kraken (720 bars of
//! history only), Coinbase (no USDC-USD book: it treats USDC as dollars)
//! and Binance.US (USD pairs halted 2023-07 → 2025-02). A coin quoted
//! against USDT on Binance can't judge USDT itself: the reference must be
//! priced in dollars.
//!
//! Rule ([`Rule`]): depegged once `bars` consecutive hourly closes are more
//! than `threshold` from 1 (either side); pegged again once `bars`
//! consecutive closes are within it. Defaults 2% and 2 bars: on Bitstamp
//! 2021-01 → 2026-12 that trips only in March 2023 (USDC after SVB: from
//! the 07:00 UTC close on the 11th, 0.882, for 20 h, and again from 08:00
//! on the 12th for 16 h); 1 bar would also trip on single prints (USDC
//! 1.03 in April 2021, 0.955 in June 2021, USDT 0.97 in May 2022), 1% on
//! USDT's 1.01 bid in March 2023.
//!
//! Lookahead (invariant 2): a bar is known at its close plus [`MARGIN_MS`],
//! the longest a run polling every ≤ [`MAX_POLL_MINUTES`] takes to see it;
//! a transition carries that time.

use anyhow::{Context, bail};
use async_trait::async_trait;
use bot_core::{Asset, Decimal, MarketEvent, Price, Timestamp};
use std::path::{Path, PathBuf};
use std::time::Duration;

const HOUR_MS: i64 = 3_600_000;
/// A bar counts as known this long after its close (module docs).
pub const MARGIN_MS: i64 = 10 * 60_000;
/// A run polls at most this many minutes apart (the margin, less a
/// download's time).
pub const MAX_POLL_MINUTES: u64 = 8;
/// Oldest bar a first download asks for.
pub const HISTORY_FROM: &str = "2021-01-01";
/// Bitstamp's page size.
const PAGE: i64 = 1000;
/// Wait between two Bitstamp requests.
const PAUSE: Duration = Duration::from_millis(300);
pub const BITSTAMP: &str = "https://www.bitstamp.net";

/// Coins with a USD reference, and Bitstamp's pair for each.
pub const REFERENCES: &[(&str, &str)] = &[("USDT", "usdtusd"), ("USDC", "usdcusd")];

/// Bitstamp's pair for `asset`, or why there is none.
pub fn pair_of(asset: &Asset) -> anyhow::Result<&'static str> {
    REFERENCES
        .iter()
        .find(|(a, _)| *a == asset.as_str())
        .map(|(_, p)| *p)
        .with_context(|| {
            let known: Vec<&str> = REFERENCES.iter().map(|(a, _)| *a).collect();
            format!(
                "no USD reference for {asset}: the depeg guard knows {}",
                known.join(", ")
            )
        })
}

/// When a peg counts as broken (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Largest distance from 1 that still counts as pegged (`0.02`).
    pub threshold: Decimal,
    /// Consecutive closes needed to change state (≥ 1).
    pub bars: usize,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            threshold: Decimal::new(2, 2),
            bars: 2,
        }
    }
}

impl Rule {
    pub fn checked(self) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.threshold > Decimal::ZERO && self.threshold < Decimal::ONE,
            "depeg threshold must be in (0, 1)"
        );
        anyhow::ensure!(
            (1..=48).contains(&self.bars),
            "depeg bars must be in 1..=48"
        );
        Ok(self)
    }
}

/// The state changes `rule` reads in hourly `closes` ((open ms, close),
/// oldest first; pegged before the first), as events stamped with the
/// deciding bar's close + [`MARGIN_MS`].
pub fn detect(asset: &Asset, closes: &[(i64, Decimal)], rule: Rule) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    let (mut depegged, mut off, mut on) = (false, 0usize, 0usize);
    for &(open, close) in closes {
        if (close - Decimal::ONE).abs() > rule.threshold {
            off += 1;
            on = 0;
        } else {
            on += 1;
            off = 0;
        }
        let flip = if depegged {
            on >= rule.bars
        } else {
            off >= rule.bars
        };
        if flip {
            depegged = !depegged;
            out.push(MarketEvent::Depeg {
                asset: asset.clone(),
                depegged,
                price: Price::new(close),
                ts: Timestamp::from_millis(open + HOUR_MS + MARGIN_MS),
            });
        }
    }
    out
}

fn cache_path(data_dir: &Path, asset: &Asset) -> PathBuf {
    data_dir
        .join("depeg")
        .join("bitstamp")
        .join(format!("{asset}USD-1h.csv"))
}

/// Cached closes of `asset` ((open ms, close), oldest first); empty when
/// never downloaded.
pub fn read_cache(data_dir: &Path, asset: &Asset) -> anyhow::Result<Vec<(i64, Decimal)>> {
    let path = cache_path(data_dir, asset);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut lines = text.lines();
    anyhow::ensure!(
        lines.next() == Some("open_ms,close"),
        "{}: unexpected header",
        path.display()
    );
    let mut out: Vec<(i64, Decimal)> = Vec::new();
    for (n, line) in lines.enumerate() {
        let bad = || format!("{} line {}: {line:?}", path.display(), n + 2);
        let (t, c) = line.split_once(',').with_context(bad)?;
        let t: i64 = t.parse().with_context(bad)?;
        let c = Decimal::from_str_exact(c).with_context(bad)?;
        anyhow::ensure!(c > Decimal::ZERO, bad());
        anyhow::ensure!(out.last().is_none_or(|(p, _)| *p < t), bad());
        out.push((t, c));
    }
    Ok(out)
}

fn write_cache(data_dir: &Path, asset: &Asset, rows: &[(i64, Decimal)]) -> anyhow::Result<()> {
    let path = cache_path(data_dir, asset);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut text = String::from("open_ms,close\n");
    for (t, c) in rows {
        text.push_str(&format!("{t},{c}\n"));
    }
    let tmp = path.with_extension("csv.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
}

/// The bars of one Bitstamp OHLC answer: (open ms, close), as given.
pub fn parse_ohlc(json: &str) -> anyhow::Result<Vec<(i64, Decimal)>> {
    #[derive(serde::Deserialize)]
    struct Answer {
        data: Data,
    }
    #[derive(serde::Deserialize)]
    struct Data {
        ohlc: Vec<Bar>,
    }
    #[derive(serde::Deserialize)]
    struct Bar {
        timestamp: String,
        close: String,
    }
    let a: Answer = serde_json::from_str(json).context("reading Bitstamp OHLC")?;
    a.data
        .ohlc
        .into_iter()
        .map(|b| {
            let t: i64 = b
                .timestamp
                .parse()
                .with_context(|| format!("Bitstamp bar time {:?}", b.timestamp))?;
            let c = Decimal::from_str_exact(&b.close)
                .with_context(|| format!("Bitstamp close {:?}", b.close))?;
            Ok((t.saturating_mul(1000), c))
        })
        .collect()
}

/// Downloads `asset`'s closed hourly bars after the cache's newest (from
/// [`HISTORY_FROM`] when empty) up to `now`, appended to the cache.
pub async fn refresh(
    http: &reqwest::Client,
    base: &str,
    data_dir: &Path,
    asset: &Asset,
    now: i64,
) -> anyhow::Result<usize> {
    let pair = pair_of(asset)?;
    let mut rows = read_cache(data_dir, asset)?;
    let mut start = match rows.last() {
        Some((t, _)) => t + HOUR_MS,
        None => crate::date::parse(HISTORY_FROM)?.as_millis(),
    };
    let before = rows.len();
    while start + HOUR_MS <= now {
        tokio::time::sleep(PAUSE).await;
        let url = format!(
            "{base}/api/v2/ohlc/{pair}/?step=3600&limit={PAGE}&start={}",
            start / 1000
        );
        let resp = http
            .get(&url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("asking Bitstamp for {pair}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(reqwest::Error::without_url)?;
        if !status.is_success() {
            bail!("Bitstamp answered {status} for {pair}");
        }
        let page = parse_ohlc(&text)?;
        if page.is_empty() {
            // Before the pair's listing Bitstamp answers nothing: skip ahead.
            start += PAGE * HOUR_MS;
            continue;
        }
        // Only new, closed bars: at the end Bitstamp repeats its newest
        // bars and includes the one still forming.
        let fresh: Vec<(i64, Decimal)> = page
            .into_iter()
            .filter(|(t, _)| *t >= start && t + HOUR_MS <= now)
            .collect();
        let Some(&(last, _)) = fresh.last() else {
            break;
        };
        rows.extend(fresh);
        start = last + HOUR_MS;
    }
    if rows.len() > before {
        write_cache(data_dir, asset, &rows)?;
    }
    Ok(rows.len() - before)
}

/// Every transition of `assets` in their caches, oldest first, with notes.
pub fn events(
    data_dir: &Path,
    assets: &[Asset],
    rule: Rule,
) -> anyhow::Result<(Vec<MarketEvent>, Vec<String>)> {
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for a in assets {
        let rows = read_cache(data_dir, a)?;
        if rows.is_empty() {
            notes.push(format!(
                "warning: {a}: no USD reference cached: the depeg guard sees nothing"
            ));
            continue;
        }
        let found = detect(a, &rows, rule);
        let episodes = found
            .iter()
            .filter(|e| matches!(e, MarketEvent::Depeg { depegged: true, .. }))
            .count();
        notes.push(format!(
            "note: {a}: {episodes} depeg episode(s) in Bitstamp {a}/USD from {} (|close − 1| > {} for {} hourly closes; known {} min after the close)",
            crate::date::format(Timestamp::from_millis(rows[0].0)),
            rule.threshold.normalize(),
            rule.bars,
            MARGIN_MS / 60_000
        ));
        out.extend(found);
    }
    out.sort_by_key(MarketEvent::ts);
    Ok((out, notes))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Before a backtest: brings each asset's cache up to `to` (or now, if
/// earlier) when it ends before; notes what it did.
pub async fn fetch_missing(
    base: &str,
    data_dir: &Path,
    assets: &[Asset],
    to: Timestamp,
) -> anyhow::Result<Vec<String>> {
    let until = to.as_millis().min(now_ms());
    let mut notes = Vec::new();
    let http = crate::macro_data::client()?;
    for a in assets {
        let ends = read_cache(data_dir, a)?.last().map(|(t, _)| t + HOUR_MS);
        if ends.is_some_and(|e| e + HOUR_MS > until) {
            continue;
        }
        match refresh(&http, base, data_dir, a, now_ms()).await {
            Ok(n) => notes.push(format!(
                "note: {a}: {n} hourly USD bars downloaded from Bitstamp"
            )),
            Err(e) => notes.push(format!("warning: {a}: Bitstamp download failed: {e:#}")),
        }
    }
    Ok(notes)
}

/// A run's depeg source (`crate::guard_live`).
pub struct Source {
    pub assets: Vec<Asset>,
    pub rule: Rule,
    pub data_dir: PathBuf,
    pub every: Duration,
    pub base: String,
}

#[async_trait]
impl crate::guard_live::GuardSource for Source {
    fn name(&self) -> &'static str {
        "depeg"
    }

    fn cached(&self) -> anyhow::Result<Vec<MarketEvent>> {
        Ok(events(&self.data_dir, &self.assets, self.rule)?.0)
    }

    async fn refresh(&self) -> anyhow::Result<()> {
        let http = crate::macro_data::client()?;
        for a in &self.assets {
            refresh(&http, &self.base, &self.data_dir, a, now_ms()).await?;
        }
        Ok(())
    }

    fn every(&self) -> Duration {
        self.every
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn usdc() -> Asset {
        Asset::new("USDC").unwrap()
    }

    fn hours(closes: &[Decimal]) -> Vec<(i64, Decimal)> {
        closes
            .iter()
            .enumerate()
            .map(|(i, c)| (i as i64 * HOUR_MS, *c))
            .collect()
    }

    /// (depegged, price, ts) of each transition.
    fn seen(events: &[MarketEvent]) -> Vec<(bool, Decimal, i64)> {
        events
            .iter()
            .map(|e| match e {
                MarketEvent::Depeg {
                    depegged,
                    price,
                    ts,
                    ..
                } => (*depegged, price.get(), ts.as_millis()),
                _ => unreachable!(),
            })
            .collect()
    }

    /// 2%, 2 bars. Closes: 0.99 (in), 0.975 (out 1), 0.99 (in: resets),
    /// 0.97 (out 1), 0.95 (out 2 → depegged at bar 4, known 5h + 10 min),
    /// 0.985 (in 1), 1.025 (out: resets), 0.99 (in 1), 1.0 (in 2 →
    /// pegged at bar 8, known 9h + 10 min). Exactly 2% off (0.98) counts
    /// as pegged.
    #[test]
    fn the_rule_needs_consecutive_closes_both_ways() {
        let closes = hours(&[
            dec!(0.99),
            dec!(0.975),
            dec!(0.99),
            dec!(0.97),
            dec!(0.95),
            dec!(0.985),
            dec!(1.025),
            dec!(0.99),
            dec!(1.0),
            dec!(0.98),
        ]);
        assert_eq!(
            seen(&detect(&usdc(), &closes, Rule::default())),
            vec![
                (true, dec!(0.95), 5 * HOUR_MS + MARGIN_MS),
                (false, dec!(1.0), 9 * HOUR_MS + MARGIN_MS),
            ]
        );
        let one = Rule {
            threshold: dec!(0.02),
            bars: 1,
        };
        assert_eq!(seen(&detect(&usdc(), &closes, one)).len(), 6);
    }

    /// The real Bitstamp USDC/USD hourly closes of 2023-03-11 00:00–09:00
    /// UTC (read 2026-12-26): 0.99666 0.99792 0.99930 0.99700 0.98622
    /// 0.93300 0.88194 0.86267 0.92000 0.90205. Off by > 2% from the 05:00
    /// bar; the second such close is the 06:00 bar's (0.88194): depegged,
    /// known at its close 07:00 + 10 min.
    #[test]
    fn march_2023_usdc_trips_the_default_rule() {
        let t0 = 1_678_492_800_000; // 2023-03-11 00:00 UTC
        let closes: Vec<(i64, Decimal)> = [
            dec!(0.99666),
            dec!(0.99792),
            dec!(0.99930),
            dec!(0.99700),
            dec!(0.98622),
            dec!(0.93300),
            dec!(0.88194),
            dec!(0.86267),
            dec!(0.92000),
            dec!(0.90205),
        ]
        .iter()
        .enumerate()
        .map(|(i, c)| (t0 + i as i64 * HOUR_MS, *c))
        .collect();
        assert_eq!(
            seen(&detect(&usdc(), &closes, Rule::default())),
            vec![(true, dec!(0.88194), t0 + 7 * HOUR_MS + MARGIN_MS)]
        );
    }

    #[test]
    fn only_known_coins_have_a_reference_and_rules_are_checked() {
        assert_eq!(pair_of(&usdc()).unwrap(), "usdcusd");
        assert!(pair_of(&Asset::new("FDUSD").unwrap()).is_err());
        assert!(Rule::default().checked().is_ok());
        for bad in [
            Rule {
                threshold: dec!(0),
                bars: 2,
            },
            Rule {
                threshold: dec!(0.02),
                bars: 0,
            },
        ] {
            assert!(bad.checked().is_err());
        }
    }

    pub(crate) fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("depeg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A Bitstamp stand-in holding bars from `first` (s) to `last`
    /// (inclusive, hourly, closes from `close_of`). Like Bitstamp (checked
    /// 2026-12-26: start 2021-05-03 on usdtusd → 76 bars from the 06-10
    /// listing to the window's end) it answers the bars in [start, start +
    /// 1000 h); past its newest bar, the newest 3 again.
    async fn bitstamp_standin(first: i64, last: i64) -> String {
        use axum::extract::Query;
        use std::collections::HashMap;
        let app = axum::Router::new().route(
            "/api/v2/ohlc/usdcusd/",
            axum::routing::get(move |Query(q): Query<HashMap<String, String>>| async move {
                let start: i64 = q["start"].parse().unwrap();
                let (from, n) = if start > last { (last - 2 * 3600, 3) } else { (start, PAGE) };
                let bars: Vec<String> = (0..n)
                    .map(|k| from + k * 3600)
                    .filter(|t| *t >= first && *t <= last)
                    .map(|t| {
                        format!(r#"{{"timestamp": "{t}", "open": "1", "high": "1", "low": "1", "close": "{}", "volume": "1"}}"#,
                            close_of(t))
                    })
                    .collect();
                format!(r#"{{"data": {{"pair": "USDC/USD", "ohlc": [{}]}}}}"#, bars.join(","))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}")
    }

    fn close_of(t: i64) -> String {
        format!("0.99{}", t / 3600 % 10)
    }

    /// History starts 2021-01-01 + 2500 h (the first 2 pages answer
    /// nothing: skipped ahead); bars up to now − 30 min, so the newest
    /// (still forming) is left out. A second refresh finds nothing new.
    #[tokio::test]
    async fn refresh_skips_to_the_listing_and_keeps_closed_bars_only() {
        let start = crate::date::parse(HISTORY_FROM).unwrap().as_millis() / 1000;
        let first = start + 2500 * 3600;
        let last = first + 7 * 3600;
        let base = bitstamp_standin(first, last).await;
        let dir = temp("refresh");
        let now = (last + 1800) * 1000;
        let http = reqwest::Client::new();
        let n = refresh(&http, &base, &dir, &usdc(), now).await.unwrap();
        assert_eq!(n, 7);
        let rows = read_cache(&dir, &usdc()).unwrap();
        assert_eq!(rows.first().unwrap().0, first * 1000);
        assert_eq!(rows.last().unwrap().0, (last - 3600) * 1000);
        assert_eq!(rows[0].1.to_string(), close_of(first));
        assert_eq!(refresh(&http, &base, &dir, &usdc(), now).await.unwrap(), 0);
    }
}
