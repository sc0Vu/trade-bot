//! Checks for `site/results.json`, the measured results the project page's
//! Results tab shows (`site/results.html`). A published number must say how
//! to get it again, so for every result:
//! - it compares at least one strategy row with at least one benchmark row;
//! - each row's return agrees with its own final and starting equity;
//! - each command parses with this binary's own command line, each `make`
//!   target exists, and each `python3` / `bash` script is in `research/`;
//! - each row's strategy builds with its params (inline or a committed
//!   file), symbols qualified as `backtest --params` does;
//! - files it points to exist;
//! - a row's statistics (bootstrap ranges against holding, PSR, MinTRL,
//!   cost sweep, regimes) are well formed and name the flags behind them.
//! - a result whose commands take bars from a data source (`--source`)
//!   names it in `bars`, and only such a result has `bars`: a reader must
//!   see the bars weren't the venue's.
//!
//! Test-only: the page itself is static and reads the JSON in the browser.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use bot_core::VenueId;
use clap::Parser;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    updated: String,
    about: String,
    results: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    title: String,
    question: String,
    measured: String,
    market: String,
    window: [String; 2],
    method: String,
    costs: String,
    sizing: String,
    rows: Vec<Row>,
    verdict: String,
    finding: String,
    #[serde(default)]
    how: Option<String>,
    #[serde(default)]
    setup: Vec<String>,
    source: String,
    /// The data source of the bars when not the venue's own (`backtest
    /// --source`), with how it was mapped.
    #[serde(default)]
    bars: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    name: String,
    role: String,
    #[serde(default, rename = "final")]
    final_equity: Option<String>,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    return_pct: Option<String>,
    #[serde(default)]
    max_drawdown_pct: Option<String>,
    #[serde(default)]
    sharpe: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    params: Option<String>,
    #[serde(default)]
    params_file: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    stats: Option<Stats>,
}

/// What `backtest --benchmark SYM --bootstrap N --cost-sweep --regimes`
/// printed for a strategy row, copied by hand (the page shows it beside
/// the row; `site/results.html` explains how to read it).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stats {
    /// When the statistics were run (may be after the entry's `measured`).
    measured: String,
    /// The `--benchmark` run, in words: what the ranges are against.
    benchmark: String,
    /// The extra flags, appended to the row's own command.
    flags: String,
    /// The whole command instead, when the row's is not one `trade-bot
    /// backtest` (a `make` target running several); it ends with `flags`.
    #[serde(default)]
    command: Option<String>,
    /// 5–95% of the strategy's total return minus the benchmark's, and of
    /// its annualized Sharpe minus the benchmark's: `[low, high]`.
    vs_benchmark: Versus,
    /// PSR(0), `0.9731`.
    psr: String,
    /// MinTRL in days; `None` at a Sharpe ≤ 0.
    #[serde(default)]
    min_track_days: Option<String>,
    /// The cost sweep's verdict line.
    cost_sweep: String,
    regimes: Vec<RegimeRow>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Versus {
    return_pct: [String; 2],
    sharpe: [String; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegimeRow {
    regime: String,
    share_pct: String,
    strategy_pct: String,
    hold_pct: String,
}

/// A row's statistics are well formed: ranges ordered, PSR a probability,
/// regime shares summing to 100% (each printed to 0.1), the flags those
/// the statistics come from, the cost verdict one `cost_sweep` prints.
fn check_stats(s: &Stats, r: &Row, page_updated: &str, what: &str) {
    assert_eq!(r.role, "strategy", "{what}: stats belong on a strategy row");
    let command = r.command.as_deref().expect("stats need the row's command");
    assert!(
        is_date(&s.measured) && s.measured.len() == 10 && s.measured.as_str() <= page_updated,
        "{what}: stats measured"
    );
    assert!(!s.benchmark.trim().is_empty(), "{what}: stats benchmark");
    for flag in ["--benchmark", "--bootstrap", "--cost-sweep", "--regimes"] {
        assert!(s.flags.contains(flag), "{what}: stats flags lack {flag}");
    }
    let full = match &s.command {
        Some(c) => {
            assert!(
                c.ends_with(&s.flags),
                "{what}: stats command ends with its flags"
            );
            c.clone()
        }
        None => format!("{command} {}", s.flags),
    };
    assert!(
        full.starts_with("trade-bot backtest "),
        "{what}: stats come from one backtest: {full}"
    );
    check_command(&full, what);
    for (pair, name) in [
        (&s.vs_benchmark.return_pct, "return"),
        (&s.vs_benchmark.sharpe, "sharpe"),
    ] {
        for v in pair {
            assert!(
                v.starts_with(['+', '-']),
                "{what}: {name} range carries its sign"
            );
        }
        assert!(
            decimal(&pair[0], name) <= decimal(&pair[1], name),
            "{what}: {name} range runs backwards"
        );
    }
    let psr = decimal(&s.psr, "psr");
    assert!(psr >= Decimal::ZERO && psr <= Decimal::ONE, "{what}: psr");
    if let Some(d) = &s.min_track_days {
        assert!(decimal(d, "min track") > Decimal::ZERO, "{what}: min track");
    }
    assert!(
        s.cost_sweep.starts_with("edge gone at ×")
            || s.cost_sweep == "behind holding even at 0 cost"
            || s.cost_sweep == "still ahead at ×2",
        "{what}: cost sweep {}",
        s.cost_sweep
    );
    assert!(!s.regimes.is_empty(), "{what}: regimes");
    let mut share = Decimal::ZERO;
    let mut seen = HashSet::new();
    for g in &s.regimes {
        assert!(
            ["bull", "sideways", "bear", "unknown"].contains(&g.regime.as_str()),
            "{what}: regime {}",
            g.regime
        );
        assert!(seen.insert(g.regime.as_str()), "{what}: regime twice");
        share += decimal(&g.share_pct, "share");
        for v in [&g.strategy_pct, &g.hold_pct] {
            assert!(
                v.starts_with(['+', '-']),
                "{what}: regime return carries its sign"
            );
            decimal(v, "regime return");
        }
    }
    let n = Decimal::from(s.regimes.len()) * Decimal::new(5, 2);
    assert!(
        (share - Decimal::ONE_HUNDRED).abs() <= n,
        "{what}: regime shares sum to {share}"
    );
    if let Some(n) = &s.note {
        assert!(!n.trim().is_empty());
    }
}

/// Every `--source <name>` of an entry's commands.
fn bar_sources(e: &Entry) -> Vec<String> {
    let mut out = Vec::new();
    let commands = e
        .rows
        .iter()
        .filter_map(|r| r.command.as_deref())
        .chain(e.setup.iter().map(String::as_str));
    for c in commands {
        let words: Vec<&str> = c.split_whitespace().collect();
        for (i, w) in words.iter().enumerate() {
            let name = match w.strip_prefix("--source=") {
                Some(n) => Some(n),
                None if *w == "--source" => words.get(i + 1).copied(),
                None => None,
            };
            if let Some(n) = name
                && !out.iter().any(|o| o == n)
            {
                out.push(n.to_owned());
            }
        }
    }
    out
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn page() -> Page {
    let text = std::fs::read_to_string(root().join("site/results.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// `YYYY`, `YYYY-MM` or `YYYY-MM-DD` with plausible fields.
fn is_date(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let num = |p: &str, len: usize, lo: u32, hi: u32| {
        p.len() == len && p.parse::<u32>().is_ok_and(|n| (lo..=hi).contains(&n))
    };
    match parts.as_slice() {
        [y] => num(y, 4, 1970, 2100),
        [y, m] => num(y, 4, 1970, 2100) && num(m, 2, 1, 12),
        [y, m, d] => num(y, 4, 1970, 2100) && num(m, 2, 1, 12) && num(d, 2, 1, 31),
        _ => false,
    }
}

fn decimal(s: &str, what: &str) -> Decimal {
    Decimal::from_str(s.trim_start_matches('+')).unwrap_or_else(|e| panic!("{what} {s:?}: {e}"))
}

/// The venue a command trades on, as `backtest` reads `--venue`.
fn venue_of(command: &str) -> VenueId {
    let words: Vec<&str> = command.split_whitespace().collect();
    let venue = words
        .iter()
        .position(|w| *w == "--venue")
        .map_or("binance", |i| words[i + 1]);
    venue.parse().unwrap()
}

/// Bare symbols a params table names, as `backtest --params` collects them.
fn bare_symbols(v: &toml::Value, out: &mut Vec<String>) {
    let symbol = |s: &str| {
        !s.is_empty()
            && s.chars().any(|c| c.is_ascii_uppercase())
            && s.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.')
    };
    match v {
        toml::Value::String(s) if symbol(s) => out.push(s.clone()),
        toml::Value::Array(a) => a.iter().for_each(|x| bare_symbols(x, out)),
        toml::Value::Table(t) => t.iter().for_each(|(k, x)| {
            if symbol(k) {
                out.push(k.clone());
            }
            bare_symbols(x, out);
        }),
        _ => {}
    }
}

/// Builds `strategy` with `table` as a backtest on `venue` would: a sweep
/// grid's first combination, the script path from the repo root, bare
/// symbols qualified on the venue.
fn build(strategy: &str, mut table: toml::Table, venue: &VenueId, what: &str) {
    if let Some(toml::Value::Table(grid)) = table.remove("sweep") {
        for (k, v) in grid {
            let toml::Value::Array(values) = v else {
                panic!("{what}: sweep key {k} is not a list");
            };
            table.insert(k, values.into_iter().next().unwrap());
        }
    }
    if let Some(toml::Value::String(script)) = table.get_mut("script") {
        let path = root().join(&*script);
        assert!(path.is_file(), "{what}: script {script} missing");
        *script = path.display().to_string();
    }
    let mut bare = Vec::new();
    for (k, v) in &table {
        if k != "script" {
            bare_symbols(v, &mut bare);
        }
    }
    let universe = crate::symbols::qualify(&bare, venue).unwrap();
    crate::symbols::qualify_params(&mut table, &universe)
        .unwrap_or_else(|e| panic!("{what}: {e:#}"));
    strategy::build(strategy, &strategy::Params::new(table))
        .unwrap_or_else(|e| panic!("{what}: {e}"));
}

/// A `trade-bot …` command parses as this binary would read it; a
/// `make …` command names a target the Makefile has.
fn check_command(command: &str, what: &str) {
    if let Some(rest) = command.strip_prefix("make ") {
        let target = rest.split_whitespace().next().unwrap();
        let makefile = std::fs::read_to_string(root().join("Makefile")).unwrap();
        assert!(
            makefile
                .lines()
                .any(|l| l.starts_with(&format!("{target}:"))),
            "{what}: no make target {target}"
        );
    } else if command.starts_with("trade-bot ") {
        crate::Cli::try_parse_from(command.split_whitespace())
            .unwrap_or_else(|e| panic!("{what}: {command}\n{e}"));
    } else if let Some(script) = command
        .strip_prefix("python3 ")
        .or_else(|| command.strip_prefix("bash "))
    {
        let file = script.split_whitespace().next().unwrap();
        assert!(
            file.starts_with("research/") && root().join(file).is_file(),
            "{what}: {file} is not a committed research script"
        );
    } else {
        panic!("{what}: a command starts with trade-bot, make, python3 or bash: {command}");
    }
}

#[test]
fn every_published_result_is_complete_and_reproducible() {
    let page = page();
    assert!(is_date(&page.updated) && page.updated.len() == 10);
    assert!(!page.about.is_empty());
    assert!(page.results.len() >= 10, "{} results", page.results.len());
    let mut ids = HashSet::new();
    let mut built = 0;
    let mut with_stats = 0;
    for e in &page.results {
        let what = e.id.as_str();
        assert!(ids.insert(e.id.clone()), "{what}: id used twice");
        assert!(
            e.id.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{what}: id is lowercase-kebab"
        );
        for text in [
            &e.title,
            &e.question,
            &e.market,
            &e.costs,
            &e.sizing,
            &e.finding,
        ] {
            assert!(!text.trim().is_empty(), "{what}: empty field");
        }
        assert!(
            is_date(&e.measured) && e.measured.len() == 10,
            "{what}: measured"
        );
        assert!(e.measured <= page.updated, "{what}: measured after update");
        let [from, to] = &e.window;
        assert!(is_date(from) && is_date(to), "{what}: window");
        assert!(from < to, "{what}: window runs backwards");
        assert!(
            to.as_str() <= e.measured.as_str(),
            "{what}: window ends after it was measured"
        );
        assert!(
            ["backtest", "walk-forward", "outside-engine"].contains(&e.method.as_str()),
            "{what}: method {}",
            e.method
        );
        assert!(
            ["no-edge", "risk-only", "inconclusive", "edge"].contains(&e.verdict.as_str()),
            "{what}: verdict {}",
            e.verdict
        );
        assert!(
            root().join(&e.source).is_file(),
            "{what}: source {}",
            e.source
        );
        for c in &e.setup {
            check_command(c, what);
        }
        let sources = bar_sources(e);
        match &e.bars {
            Some(b) => {
                assert!(
                    !sources.is_empty(),
                    "{what}: bars without a --source command"
                );
                for s in &sources {
                    assert!(b.contains(s.as_str()), "{what}: bars must name {s}");
                }
            }
            None => assert!(
                sources.is_empty(),
                "{what}: commands use --source {sources:?}: say so in bars"
            ),
        }

        let roles: HashSet<&str> = e.rows.iter().map(|r| r.role.as_str()).collect();
        assert!(
            roles.contains("strategy") && roles.contains("benchmark"),
            "{what}: needs a strategy and a benchmark row"
        );
        let mut reproducible = false;
        for r in &e.rows {
            let what = format!("{what} / {}", r.name);
            assert!(
                ["strategy", "benchmark"].contains(&r.role.as_str()),
                "{what}: role {}",
                r.role
            );
            let ret = decimal(r.return_pct.as_deref().expect("return_pct"), "return");
            assert!(
                r.return_pct.as_deref().unwrap().starts_with(['+', '-']),
                "{what}: return carries its sign"
            );
            match (&r.final_equity, &r.start) {
                (Some(f), Some(s)) => {
                    let derived = ((decimal(f, "final") / decimal(s, "start") - Decimal::ONE)
                        * Decimal::ONE_HUNDRED)
                        .round_dp_with_strategy(1, RoundingStrategy::MidpointNearestEven);
                    assert_eq!(derived, ret, "{what}: return vs final / start");
                }
                (None, None) => {}
                _ => panic!("{what}: final and start go together"),
            }
            if let Some(dd) = &r.max_drawdown_pct {
                let dd = decimal(dd, "drawdown");
                assert!(
                    dd >= Decimal::ZERO && dd <= Decimal::ONE_HUNDRED,
                    "{what}: drawdown"
                );
            }
            if let Some(s) = &r.sharpe {
                decimal(s, "sharpe");
            }
            if let Some(n) = &r.note {
                assert!(!n.trim().is_empty());
            }
            if let Some(stats) = &r.stats {
                check_stats(stats, r, &page.updated, &what);
                with_stats += 1;
            }
            if let Some(command) = &r.command {
                check_command(command, &what);
                reproducible = true;
            }
            let table: Option<toml::Table> = match (&r.params, &r.params_file) {
                (Some(_), Some(_)) => panic!("{what}: params or params_file, not both"),
                (Some(p), None) => Some(p.parse().unwrap_or_else(|e| panic!("{what}: {e}"))),
                (None, Some(f)) => Some(
                    std::fs::read_to_string(root().join(f))
                        .unwrap_or_else(|e| panic!("{what}: {f}: {e}"))
                        .parse()
                        .unwrap_or_else(|e| panic!("{what}: {f}: {e}")),
                ),
                (None, None) => None,
            };
            match (&r.strategy, table) {
                (Some(s), Some(table)) => {
                    assert!(r.command.is_some(), "{what}: params without a command");
                    // Script strategies exist only in builds with their feature.
                    if strategy::names().contains(&s.as_str()) {
                        let venue = venue_of(r.command.as_deref().unwrap());
                        build(s, table, &venue, &what);
                        built += 1;
                    } else {
                        assert!(
                            ["rhai", "lua"].contains(&s.as_str()),
                            "{what}: no strategy {s}"
                        );
                    }
                }
                (None, None) => {}
                _ => panic!("{what}: strategy and params go together"),
            }
        }
        if e.method == "outside-engine" || !reproducible {
            assert!(
                e.how.as_deref().is_some_and(|h| !h.trim().is_empty()),
                "{what}: say how it was measured"
            );
        }
    }
    assert!(built >= 10, "only {built} rows built");
    assert!(with_stats >= 8, "only {with_stats} rows with statistics");
}

/// The Results page and the main page link to each other.
#[test]
fn the_results_page_is_linked_both_ways() {
    let index = std::fs::read_to_string(root().join("site/index.html")).unwrap();
    let results = std::fs::read_to_string(root().join("site/results.html")).unwrap();
    assert!(index.contains("href=\"results.html\""));
    assert!(results.contains("href=\"./\"") || results.contains("href=\"index.html\""));
    assert!(results.contains("results.json"));
}

#[test]
fn bar_sources_are_read_from_every_command() {
    let e: Entry = serde_json::from_value(serde_json::json!({
        "id": "x", "title": "t", "question": "q", "measured": "2026-12-28",
        "market": "m", "window": ["2020-01-01", "2021-01-01"], "method": "backtest",
        "costs": "c", "sizing": "s", "verdict": "no-edge", "finding": "f",
        "source": "README.md", "bars": "tiingo",
        "setup": ["trade-bot fetch-data --venue etoro --source=tiingo --symbol SPY"],
        "rows": [
            {"name": "a", "role": "strategy", "return_pct": "+1",
             "command": "trade-bot backtest --venue etoro --source alpaca --symbol SPY"},
            {"name": "b", "role": "benchmark", "return_pct": "+1",
             "command": "trade-bot backtest --venue etoro --symbol SPY"}
        ]
    }))
    .unwrap();
    assert_eq!(bar_sources(&e), vec!["alpaca", "tiingo"]);
    assert_eq!(e.bars.as_deref(), Some("tiingo"));
}
