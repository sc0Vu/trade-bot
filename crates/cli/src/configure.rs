//! `trade-bot config list | init | check`: help writing a run config.
//!
//! `list` names every strategy with a one-line summary; `init` writes a
//! new config from that strategy's example (embedded in the binary, so it
//! works away from the repo); `check` runs every refusal `run` makes
//! before it connects ([`crate::preflight`], the config loader, the key
//! and token lookups, the strategy build, the kill-switch marker) without
//! connecting, so a config is known good before anything is started.
//! Nothing here reads or prints a secret's value: keys are only looked up
//! by name (invariant 6).

use crate::config::{self, Config};
use crate::preflight;
use anyhow::{Context, bail};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use strategy::Params;

/// The per-strategy examples of `config/examples/`, embedded. A test
/// keeps this list equal to the directory, which another keeps equal to
/// the strategy registry.
macro_rules! examples {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"), "/../../config/examples/", $name, ".toml"
        )))),*]
    };
}

/// `(strategy, example config text)`, sorted by name.
pub const EXAMPLES: &[(&str, &str)] = examples![
    "atr_breakout",
    "avwap",
    "bollinger_reversion",
    "buy_and_hold",
    "dca",
    "donchian_breakout",
    "dual_ma_cross",
    "funding_carry",
    "funding_spread",
    "grid",
    "ichimoku",
    "long_short_momentum",
    "lua",
    "macd_cross",
    "momentum_rotation",
    "pair_reversion",
    "ratio_hop",
    "rebalance",
    "rhai",
    "risk_parity",
    "rsi_reversion",
    "sma_long_short",
    "sma_trend",
    "stochastic",
    "supertrend",
    "top_k_momentum",
    "trailing_stop",
    "tsmom",
    "tsmom_long_short",
    "turn_of_month",
    "vol_target",
    "volatility_breakout",
];

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// List the strategies a config can name, each with a one-line summary.
    List,
    /// Write a new paper config, then check it. Without `--strategy`, asks
    /// for everything (venue, coins, interval, costs, each strategy param,
    /// defaults from the example); with it, copies that example as is.
    Init {
        /// Strategy to start from (see `config list`). Omitted: asked.
        #[arg(long)]
        strategy: Option<String>,
        /// Ask the questions even with `--strategy` (which then skips only
        /// the strategy question).
        #[arg(long, short)]
        interactive: bool,
        /// Where to write it. Gitignored by default: keep real configs out
        /// of the repository.
        #[arg(long, default_value = config::DEFAULT_PATH)]
        out: PathBuf,
        /// Replace the file if it exists.
        #[arg(long)]
        force: bool,
    },
    /// Check a config as `run` would before connecting: loads, passes the
    /// live gate, has its keys in the environment, builds its strategy, no
    /// kill switch set. Connects to nothing; prints no secret.
    Check {
        /// Config file (default `BOT_CONFIG`, else config/config.toml).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Check it as `run --live` (the config's two locks); the third,
        /// `--i-understand`, is typed at each run, never here.
        #[arg(long)]
        live: bool,
        /// Read the keys from this file (`KEY=value` lines, chmod 600; the
        /// one `service install --env-file` gets) instead of the shell's
        /// environment. Only key names are reported, never values.
        #[arg(long)]
        env_file: Option<PathBuf>,
    },
}

/// Runs a `config` subcommand.
pub fn run(cmd: ConfigCommand) -> anyhow::Result<()> {
    let env = |name: &str| std::env::var(name).ok();
    let exists = |p: &Path| p.exists();
    match cmd {
        ConfigCommand::List => {
            print!("{}", list());
            Ok(())
        }
        ConfigCommand::Init {
            strategy,
            interactive,
            out,
            force,
        } => {
            let strategy = match strategy {
                Some(s) if !interactive => s,
                other => return ask(other.as_deref(), &out, force, &env, &exists),
            };
            init(&strategy, &out, force)?;
            println!(
                "wrote {} from the {strategy} example; edit it, then `trade-bot config check --config {}`",
                out.display(),
                out.display()
            );
            let found = check(Some(&out), false, &env, &exists);
            // Written either way: what's left to fix is the report's to say.
            if let Err(e) = report(&found, &out, false) {
                println!("{e}");
            }
            Ok(())
        }
        ConfigCommand::Check {
            config,
            live,
            env_file,
        } => {
            let shown = config
                .clone()
                .or_else(|| std::env::var_os("BOT_CONFIG").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from(config::DEFAULT_PATH));
            let found = match &env_file {
                Some(path) => {
                    crate::service::check_env_file(path)?;
                    let text = std::fs::read_to_string(path)
                        .with_context(|| format!("reading {}", path.display()))?;
                    let vars = read_env_file(&text)
                        .with_context(|| format!("env file {}", path.display()))?;
                    let from_file = |name: &str| vars.get(name).cloned();
                    check(config.as_deref(), live, &from_file, &exists)
                }
                None => check(config.as_deref(), live, &env, &exists),
            };
            report(&found, &shown, live)
        }
    }
}

/// An env file's variables: `KEY=value` per line, blank lines and `#`
/// comments skipped, one pair of matching quotes around a value removed.
/// The subset both service runners read alike (systemd `EnvironmentFile`,
/// and `sh`'s `.` under launchd); anything else is refused rather than
/// read differently from how the service will.
pub(crate) fn read_env_file(
    text: &str,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let mut vars = std::collections::HashMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw)) = line.split_once('=') else {
            bail!("line {}: not KEY=value", n + 1);
        };
        let ok_key = !key.is_empty()
            && !key.starts_with(|c: char| c.is_ascii_digit())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok_key {
            bail!(
                "line {}: {key:?} is not a variable name (no `export`, no spaces)",
                n + 1
            );
        }
        let value = ['"', '\'']
            .iter()
            .find_map(|q| raw.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)))
            .unwrap_or(raw);
        if value.contains(['$', '`', '\\', '"', '\'']) {
            // `sh` expands or unquotes these, systemd doesn't: the two
            // services would start with different keys.
            bail!(
                "line {}: {key}'s value has $, `, \\ or a quote inside",
                n + 1
            );
        }
        vars.insert(key.to_owned(), value.to_owned());
    }
    Ok(vars)
}

/// `config init` by questions ([`crate::wizard`]) on the terminal.
fn ask(
    strategy: Option<&str>,
    out: &Path,
    force: bool,
    env: &dyn Fn(&str) -> Option<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut stdout = std::io::stdout();
    let mut prompt = crate::wizard::Prompt::new(&mut input, &mut stdout);
    if let Some(found) = crate::wizard::run(&mut prompt, strategy, out, force, env, exists)? {
        // Written; what's left to fix (keys, usually) is the report's to say.
        if let Err(e) = report(&found, out, false) {
            println!("{e}");
        }
    }
    Ok(())
}

/// Every strategy with its example's summary, one per line.
pub(crate) fn list() -> String {
    let width = EXAMPLES.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let built = strategy::names();
    let mut out = String::new();
    for (name, text) in EXAMPLES {
        let note = if built.contains(name) {
            ""
        } else {
            " (not in this build: needs a cargo feature)"
        };
        out.push_str(&format!("{name:width$}  {}{note}\n", summary(text)));
    }
    out
}

/// An example's opening comment, without the `name:` it starts with: its
/// first sentences up to [`SUMMARY_MIN`] characters (`one coin.` alone
/// says little), cut at a word to at most [`SUMMARY_MAX`].
fn summary(text: &str) -> String {
    let para: Vec<&str> = text
        .lines()
        .map_while(|l| l.strip_prefix('#'))
        .map(str::trim)
        .take_while(|l| !l.is_empty())
        .collect();
    let joined = para.join(" ");
    let body = joined
        .split_once(": ")
        .map_or(joined.as_str(), |(_, rest)| rest);
    let mut out = String::new();
    for sentence in body.split_inclusive(". ") {
        out.push_str(sentence);
        if out.chars().count() >= SUMMARY_MIN {
            break;
        }
    }
    let out = out.trim_end().trim_end_matches('.');
    if out.chars().count() <= SUMMARY_MAX {
        return out.to_owned();
    }
    let head: String = out.chars().take(SUMMARY_MAX - 1).collect();
    let cut = head.rfind(' ').map_or(head.as_str(), |i| &head[..i]);
    format!("{}…", cut.trim_end_matches([',', ';', ':']))
}

/// Shortest summary [`summary`] settles for.
const SUMMARY_MIN: usize = 30;
/// Longest summary, in characters, ellipsis included.
const SUMMARY_MAX: usize = 100;

/// Writes `strategy`'s example to `out` (its directory created), never
/// over an existing file unless `force`.
fn init(strategy: &str, out: &Path, force: bool) -> anyhow::Result<()> {
    let Some((_, text)) = EXAMPLES.iter().find(|(n, _)| *n == strategy) else {
        bail!("no strategy {strategy:?}; `trade-bot config list` shows them");
    };
    if out.exists() && !force {
        bail!(
            "{} exists; pick another --out, or --force to replace it",
            out.display()
        );
    }
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(out, text).with_context(|| format!("writing {}", out.display()))
}

/// One line of a check.
#[derive(Debug, PartialEq, Eq)]
pub enum Finding {
    /// Passed.
    Ok(String),
    /// `run` would refuse to start.
    Fail(String),
    /// Worth knowing; not a refusal.
    Note(String),
}

/// Loads the config at `path` (as `run`: else `BOT_CONFIG`, else the
/// default, then `BOT_*` env) and checks it ([`check_loaded`]).
pub fn check(
    path: Option<&Path>,
    live: bool,
    env: &dyn Fn(&str) -> Option<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<Finding> {
    match Config::load(path) {
        Ok(cfg) => check_loaded(&cfg, live, env, exists),
        Err(e) => vec![Finding::Fail(format!("{e:#}"))],
    }
}

/// What the venue's cancel-after timer does on `route` (`exchange.
/// cancel_after_secs`), for the venues that have one.
fn cancel_after_note(cfg: &Config, route: preflight::Route) -> Option<String> {
    use preflight::Route;
    let secs = preflight::cancel_after(cfg, route)
        .ok()?
        .map(|d| d.as_secs());
    Some(match (route, secs) {
        (Route::OkxOrders(_), Some(s)) => format!(
            "cancel-after: OKX cancels this run's orders {s} s after the bot stops renewing \
             (stops excluded)"
        ),
        (Route::OkxOrders(_), None) => {
            "cancel-after: off (orders stay working on OKX if the bot dies)".into()
        }
        (Route::UsdmOrders(_), Some(s)) => format!(
            "cancel-after: Binance cancels every open order on these symbols, STOPS INCLUDED, \
             {s} s after the bot stops renewing"
        ),
        (Route::UsdmOrders(_), None) => "cancel-after: off (default on Binance USDⓈ-M: its \
             timer would cancel stops too; exchange.cancel_after_secs turns it on)"
            .into(),
        _ => return None,
    })
}

/// The checks `run` makes before connecting, each reported (not stopping
/// at the first), on a loaded config. `env` looks up an environment
/// variable (only whether it is set is reported); `exists` a file.
pub fn check_loaded(
    cfg: &Config,
    live: bool,
    env: &dyn Fn(&str) -> Option<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<Finding> {
    let mut found = vec![Finding::Ok(format!(
        "loads: {} on {} ({} bars), {} instrument(s)",
        cfg.strategy.name,
        cfg.exchange.venue.id().as_str(),
        cfg.exchange.interval.code(),
        cfg.whitelist.len()
    ))];
    // `run` passes --i-understand itself; here the config's locks only.
    let route = preflight::route(cfg, live, live);
    match &route {
        Ok(r) => {
            found.push(Finding::Ok(format!("run: {}", r.describe())));
            if r.is_live() {
                found.push(Finding::Note(
                    "REAL MONEY: `run --live` also needs --i-understand, typed at each start"
                        .into(),
                ));
            }
            match preflight::books_url(cfg, *r) {
                Some(url) if r.is_local_paper() => found.push(Finding::Note(format!(
                    "books: {url} (paper, kept between runs: a restart resumes them)"
                ))),
                Some(url) => found.push(Finding::Note(format!("books: {url}"))),
                None => found.push(Finding::Note(
                    "books: in memory (a local paper run starts flat every time; \
                     [paper] persist = true keeps them)"
                        .into(),
                )),
            }
            if let Some(note) = cancel_after_note(cfg, *r) {
                found.push(Finding::Note(note));
            }
        }
        Err(e) => found.push(Finding::Fail(format!("{e:#}"))),
    }
    let set = |name: &str| env(name).is_some_and(|v| !v.trim().is_empty());
    // A local paper run that reads no key needs none set.
    let keys: Vec<String> = if route.as_ref().is_ok_and(|r| !r.reads_keys()) {
        Vec::new()
    } else {
        cfg.exchange.all_key_vars()
    };
    let missing: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|k| !set(k))
        .collect();
    if keys.is_empty() {
        found.push(Finding::Ok("keys: none needed".into()));
    } else if missing.is_empty() {
        found.push(Finding::Ok(format!("keys: {} set", keys.join(", "))));
    } else {
        found.push(Finding::Fail(format!(
            "keys: {} not set (keys come from the environment only, e.g. an --env-file)",
            missing.join(", ")
        )));
    }
    // The Redis for shared account_max reservations and rate limits: its
    // password's variable by name only (never the value).
    if let Some(var) = cfg.limits.share_password_var() {
        let url = cfg.limits.share_url.as_deref().unwrap_or_default();
        let what = match (
            cfg.limits.account_max.is_some(),
            cfg.exchange.rate_limit_share,
        ) {
            (true, true) => "account_max reservations and rate limits",
            (false, true) => "rate limits",
            _ => "account_max reservations",
        };
        if set(&var) {
            found.push(Finding::Ok(format!(
                "{what} shared via {url} (password: {var} set)"
            )));
        } else if cfg.limits.share_is_loopback() {
            found.push(Finding::Note(format!(
                "{what} shared via {url} (loopback; {var} not set: no password)"
            )));
        } else {
            found.push(Finding::Fail(format!(
                "[limits] share_url: {var} not set (the Redis password comes from the environment only)"
            )));
        }
    }
    // Which limits the Redis shares, and under which scope (nothing is
    // connected here: an unreachable Redis is found at `run`).
    if let (true, Some(scope)) = (
        cfg.exchange.rate_limit_share,
        cfg.exchange.rate_scope.as_deref(),
    ) {
        let shared = match cfg.exchange.venue {
            config::Venue::Binance | config::Venue::BinanceUs | config::Venue::BinanceUsdm => {
                Some(format!(
                    "rate limits shared on orders routes: request weight per IP scope \
                     {scope:?} and host, orders per key (local paper runs keep their own)"
                ))
            }
            config::Venue::Etoro => Some("rate limits shared per eToro key (hashed)".to_owned()),
            _ => None,
        };
        found.push(match shared {
            Some(s) => Finding::Ok(s),
            None => Finding::Note(format!(
                "exchange.rate_limit_share: {:?} limits are not shared (Binance and eToro \
                 only); each run keeps its own",
                cfg.exchange.venue
            )),
        });
    }
    // `run` asks for the token when it serves the API or keeps books.
    let with_books = route
        .as_ref()
        .is_ok_and(|r| preflight::books_url(cfg, *r).is_some());
    if cfg.api.enabled || with_books {
        match config::api_token(&cfg.api, env(config::API_TOKEN_VAR)) {
            Ok(_) if cfg.api.enabled => {
                found.push(Finding::Ok(format!("api: on {}", cfg.api.listen)))
            }
            Ok(_) => {}
            Err(e) => found.push(Finding::Fail(format!("{e:#}"))),
        }
    }
    match strategy::build(
        &cfg.strategy.name,
        &Params::new(cfg.strategy.params.clone()),
    ) {
        Ok(_) => found.push(Finding::Ok(format!(
            "strategy: {} builds from its params",
            cfg.strategy.name
        ))),
        Err(e) => found.push(Finding::Fail(format!(
            "strategy {}: {e}",
            cfg.strategy.name
        ))),
    }
    let marker = preflight::kill_marker(cfg);
    if exists(&marker) {
        found.push(Finding::Fail(format!(
            "kill switch: tripped earlier ({}); review, then `run --clear-kill-switch`",
            marker.display()
        )));
    }
    found.push(Finding::Note(
        "not checked (needs the network): key validity, symbols listed, filters, balance".into(),
    ));
    found
}

/// Prints the findings; `Err` if any would refuse the run, else how to
/// start it.
fn report(found: &[Finding], path: &Path, live: bool) -> anyhow::Result<()> {
    let mut failed = 0;
    for f in found {
        match f {
            Finding::Ok(t) => println!("ok    {t}"),
            Finding::Note(t) => println!("note  {t}"),
            Finding::Fail(t) => {
                failed += 1;
                println!("FAIL  {t}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} problem(s): `run` would refuse this config");
    }
    let flags = if live {
        "--live --i-understand"
    } else {
        "--paper"
    };
    println!("start: trade-bot run {flags} --config {}", path.display());
    Ok(())
}

#[cfg(test)]
// figment's Jail API returns its own large error type; not ours to shrink.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use figment::Jail;

    fn parsed(text: &str) -> Config {
        let mut out = None;
        Jail::expect_with(|_| {
            out = Some(Config::parse_str(text).unwrap_or_else(|e| panic!("{e:#}")));
            Ok(())
        });
        out.unwrap()
    }

    fn fails(found: &[Finding]) -> Vec<&str> {
        found
            .iter()
            .filter_map(|f| match f {
                Finding::Fail(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    const KEY: &str = "k-SECRET-VALUE";

    fn binance_keys(name: &str) -> Option<String> {
        (name.starts_with("BINANCE_")).then(|| KEY.to_owned())
    }
    fn no_env(_: &str) -> Option<String> {
        None
    }
    fn nothing(_: &Path) -> bool {
        false
    }

    /// The embedded list is exactly `config/examples/*.toml`, sorted
    /// (a new example needs an entry; the registry test covers the rest).
    #[test]
    fn embedded_examples_match_the_directory() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/examples");
        let mut on_disk: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "toml"))
            .map(|p| p.file_stem().unwrap().to_str().unwrap().to_owned())
            .collect();
        on_disk.sort();
        let embedded: Vec<&str> = EXAMPLES.iter().map(|(n, _)| *n).collect();
        assert_eq!(embedded, on_disk);
        for name in strategy::names() {
            assert!(embedded.contains(&name), "{name} has no embedded example");
        }
    }

    /// Sentences until the summary says something, cut at a word when long.
    #[test]
    fn summary_reads_on_from_a_short_first_sentence() {
        let text =
            "# grid: one coin. Splits [lower,\n# upper] into levels. More.\n#\n# later\nmode = 1\n";
        assert_eq!(summary(text), "one coin. Splits [lower, upper] into levels");
        let wrapped = "# rhai: a script, loaded at startup, no\n# recompile. More.\n";
        assert_eq!(
            summary(wrapped),
            "a script, loaded at startup, no recompile"
        );
        assert_eq!(
            summary("# x: no period at all\n\nmode = 1"),
            "no period at all"
        );
        let long = format!("# x: {}.\n", "word, ".repeat(40));
        let s = summary(&long);
        assert!(
            s.ends_with("word…") && s.chars().count() <= SUMMARY_MAX,
            "{s}"
        );
        let listed = list();
        assert_eq!(listed.lines().count(), EXAMPLES.len());
        assert!(
            listed.lines().any(|l| l.starts_with("buy_and_hold ")
                && l.ends_with("the benchmark. Buys one coin once on its first candle and holds")),
            "{listed}"
        );
    }

    /// Every embedded example passes the check with keys set (except the
    /// backtest-only one, refused as `run` refuses it), and none prints
    /// a key's value.
    #[test]
    fn every_example_checks_clean_with_keys_set() {
        for (name, text) in EXAMPLES {
            if !strategy::names().contains(name) {
                continue; // behind a cargo feature this build lacks
            }
            let mut cfg = parsed(text);
            // A script path is relative to the repo root, where `run` starts.
            if let Some(toml::Value::String(s)) = cfg.strategy.params.get_mut("script") {
                *s = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../..")
                    .join(&*s)
                    .display()
                    .to_string();
            }
            let found = check_loaded(&cfg, false, &binance_keys, &nothing);
            let shown = format!("{found:?}");
            assert!(!shown.contains(KEY), "{name}: a key value was printed");
            let f = fails(&found);
            if *name == "funding_carry" {
                assert_eq!(f.len(), 1, "{name}: {f:?}");
                assert!(f[0].contains("backtest only"), "{f:?}");
            } else {
                assert!(f.is_empty(), "{name}: {f:?}");
            }
        }
    }

    const SPOT: &str = r#"
        whitelist = ["BTCUSDT"]
        [exchange]
        network = "demo"
        [strategy]
        name = "sma_trend"
        params = { coin = "BTCUSDT", sma_period = 10, band_pct = "0.01", quote_amount = "100", fee = "0.001", slippage_bps = "5" }
    "#;

    /// Every problem is reported, not only the first: missing keys by
    /// name, a strategy that won't build, a set kill switch.
    #[test]
    fn reports_every_refusal_at_once() {
        let bad = SPOT.replace("sma_period = 10", "sma_period = 0");
        let cfg = parsed(&bad);
        let marker = |p: &Path| p.ends_with("binance-demo-sma_trend.txt");
        let found = check_loaded(&cfg, false, &no_env, &marker);
        let f = fails(&found);
        assert_eq!(f.len(), 3, "{f:?}");
        assert!(
            f[0].contains("BINANCE_API_KEY, BINANCE_API_SECRET not set"),
            "{f:?}"
        );
        assert!(f[1].starts_with("strategy sma_trend:"), "{f:?}");
        assert!(f[2].contains("--clear-kill-switch"), "{f:?}");
        assert!(found.contains(&Finding::Note(
            "books: sqlite://data/demo.db?mode=rwc".into()
        )));
        // A blank key counts as missing, as `run` reads it.
        let blank = |n: &str| n.starts_with("BINANCE_").then(|| " ".to_owned());
        assert_eq!(
            fails(&check_loaded(&parsed(SPOT), false, &blank, &nothing)).len(),
            1
        );
    }

    /// `[limits] share_url`: the password variable is named, its value
    /// never shown; unset off loopback fails, on loopback is a note.
    #[test]
    fn the_shared_reservations_password_is_named_never_shown() {
        let with = |url: &str| {
            parsed(&format!(
                "{SPOT}\n[limits]\naccount_max = \"5000\"\nshare_url = \"{url}\""
            ))
        };
        let remote = with("rediss://cache.example.net:6380/0");
        let pw = |n: &str| match n {
            "TRADEBOT_SHARE_PASSWORD" => Some("s3cret-value".to_owned()),
            _ => binance_keys(n),
        };
        let found = check_loaded(&remote, false, &pw, &nothing);
        assert!(fails(&found).is_empty(), "{found:?}");
        assert!(!format!("{found:?}").contains("s3cret-value"));
        assert!(
            found.contains(&Finding::Ok(
                "account_max reservations shared via rediss://cache.example.net:6380/0 \
             (password: TRADEBOT_SHARE_PASSWORD set)"
                    .into()
            ))
        );
        let f = check_loaded(&remote, false, &binance_keys, &nothing);
        let f = fails(&f);
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].contains("TRADEBOT_SHARE_PASSWORD not set"), "{f:?}");
        let local = check_loaded(
            &with("redis://127.0.0.1:6379/0"),
            false,
            &binance_keys,
            &nothing,
        );
        assert!(fails(&local).is_empty(), "{local:?}");
    }

    /// `[exchange] rate_limit_share`: the report names what the Redis
    /// shares (rate limits only here: no account_max) and the IP scope.
    #[test]
    fn shared_rate_limits_are_reported() {
        let text = SPOT.replace(
            "[exchange]",
            "[exchange]\nrate_limit_share = true\nrate_scope = \"vps-1\"",
        ) + "\n[limits]\nshare_url = \"redis://127.0.0.1:6379/0\"";
        let found = check_loaded(&parsed(&text), false, &binance_keys, &nothing);
        assert!(fails(&found).is_empty(), "{found:?}");
        let shown = format!("{found:?}");
        assert!(
            shown.contains("rate limits shared via redis://127.0.0.1:6379/0 (loopback"),
            "{shown}"
        );
        assert!(shown.contains("IP scope \\\"vps-1\\\""), "{shown}");
    }

    /// `--live` checks the config's two locks; a live config passes with
    /// the real-money note, and a paper config is told what's missing.
    #[test]
    fn live_checks_the_config_locks() {
        let live_cfg = format!(
            "mode = \"live\"\n{}",
            SPOT.replace("network = \"demo\"", "network = \"live\"")
        );
        let found = check_loaded(&parsed(&live_cfg), true, &binance_keys, &nothing);
        assert!(fails(&found).is_empty(), "{found:?}");
        assert!(found.contains(&Finding::Ok("run: orders on Binance spot live".into())));
        assert!(
            found
                .iter()
                .any(|f| matches!(f, Finding::Note(t) if t.starts_with("REAL MONEY")))
        );
        let f = check_loaded(&parsed(SPOT), true, &binance_keys, &nothing);
        let f = fails(&f);
        assert_eq!(f.len(), 1);
        assert!(f[0].contains("mode = \"live\" in config") && !f[0].contains("--i-understand"));
        // And without --live, a live config is refused, not downgraded.
        let f = check_loaded(&parsed(&live_cfg), false, &binance_keys, &nothing);
        assert!(fails(&f)[0].contains("--live was not given"), "{f:?}");
    }

    /// The env file subset both service runners agree on; values kept
    /// exactly, quotes unwrapped; `export` and spaces refused.
    #[test]
    fn env_files_read_as_the_service_reads_them() {
        let v = read_env_file(
            "# keys\n\nBINANCE_API_KEY=abc=def\nBINANCE_API_SECRET=\"s 1\"\nX_2='q'\nEMPTY=\n",
        )
        .unwrap();
        assert_eq!(v["BINANCE_API_KEY"], "abc=def");
        assert_eq!(v["BINANCE_API_SECRET"], "s 1");
        assert_eq!(v["X_2"], "q");
        assert_eq!(v["EMPTY"], "");
        for bad in [
            "export K=v",
            "K = v",
            "just text",
            "1K=v",
            "K=a$b",
            "K=\"a\"b\"",
        ] {
            assert!(read_env_file(bad).is_err(), "{bad}");
        }
        // An empty key value counts as unset in the check, as `run` reads it.
        let lookup = |n: &str| v.get(n).cloned();
        let cfg = parsed(SPOT);
        assert!(fails(&check_loaded(&cfg, false, &lookup, &nothing)).is_empty());
        let empty = read_env_file("BINANCE_API_KEY=\nBINANCE_API_SECRET=x").unwrap();
        let lookup = |n: &str| empty.get(n).cloned();
        let f = check_loaded(&cfg, false, &lookup, &nothing);
        assert!(fails(&f)[0].contains("BINANCE_API_KEY not set"), "{f:?}");
    }

    /// `init` writes the example byte for byte, refuses to overwrite
    /// without --force, and refuses an unknown strategy.
    #[test]
    fn init_writes_the_example_and_never_overwrites_by_accident() {
        let dir = std::env::temp_dir().join(format!("cfg-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.join("nested/config.toml");
        init("dca", &out, false).unwrap();
        let want = EXAMPLES.iter().find(|(n, _)| *n == "dca").unwrap().1;
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want);
        std::fs::write(&out, "mine").unwrap();
        let err = init("dca", &out, false).unwrap_err().to_string();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        init("dca", &out, true).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want);
        let err = init("nope", &out, true).unwrap_err().to_string();
        assert!(err.contains("config list"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
