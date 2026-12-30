//! `trade-bot replay`: why a run placed or refused an order.
//!
//! A run's books say what it did (orders journal, trades), not why. Replay
//! rebuilds the why from what is kept: the config (strategy, params,
//! whitelist, interval), the cached bars (`data/klines`, as `fetch-data`
//! stores them) and the books. It replays the run's market stream over a
//! window of bars before the asked time through the shared engine loop
//! (invariant 3) with the backtest provider, the strategy wrapped in a
//! recorder (`backtest::explain`), and prints a decision trace per event:
//! the bar, the fills delivered before the strategy ran, its position, the
//! lines it decides by (`Strategy::overlay`), its signals, what risk made
//! of each (the order and how it was sized, or the refusal and why) and
//! the model's fill. Then it holds the replay against the books: same
//! order at the same event = reproduced; anything else is reported where
//! it parts, never hidden.
//!
//! The replay starts from the books: positions folded from every trade
//! (and split, and funding payment) before the window's first decision, as
//! the live strategy would see them after a restart. Limits, printed with
//! every trace:
//!
//! - fills are the paper fill model's (next open plus slippage), not the
//!   venue's: a live fill's price, parts and time differ, so decisions and
//!   fills are judged apart;
//! - strategy state is fresh at the window's start (the books keep only
//!   the latest saved state): a stateful strategy may decide differently
//!   until its state rebuilds; widen `--window-bars`;
//! - the cash at the start is assumed (`--cash`; a paper run's from its
//!   books), so a refusal for funds may differ;
//! - the cache is not the live feed: a bar the live run missed (outage,
//!   late backfill) or saw differently is replayed as cached;
//! - an order working at the window's start isn't carried in (reconcile
//!   parity); one that fills inside the window is reported;
//! - guards (`[filings]`, `[depeg]`), the kill switch, the daily loss
//!   limit and Simple Earn are not replayed.
//! - the engine's own exits (delisting close-out, kill switch) aren't
//!   matched to journal rows: their orders show as only in books.
//!
//! `replay backtest` explains a backtest's decision instead: the backtest's
//! own flags, `--at`, the same trace; nothing to compare with. It stops a
//! few bars after `--at`: by invariant 2 nothing later changes a decision
//! up to then.

use crate::config::Config;
use crate::preflight;
use crate::{BacktestArgs, MarginArg, PreparedBacktest, audit, date, parse_decimal};
use anyhow::{Context, bail};
use backtest::explain::{
    self, Decided, Finding, RecordedFill, RecordedOrder, Step, Trace, Verdict, fee_text, size_text,
};
use bot_core::{
    Decimal, Instrument, InstrumentId, MarketEvent, Notional, OrderKind, Position, Side, Signal,
    Timestamp,
};
use clap::{Args, Subcommand};
use std::fmt::Write as _;
use std::path::PathBuf;
use storage::{AuditLog, FundingEntry, JournalOrder, LoggedTrade, SqlStore};
use strategy::Params;

/// Bars replayed after the asked time: the decision's fill lands on the
/// next one; a couple more show what followed.
const AFTER_BARS: i64 = 3;

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct ReplayArgs {
    #[command(subcommand)]
    pub sub: Option<ReplaySub>,
    /// What to explain: a UTC time (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS]`)
    /// or an order's client id from the books (`tb…-o-3`). A time picks
    /// the last decision at or before it: "bought at 03:00" (the fill at
    /// the 03:00 open) is the decision on the bar closing just before.
    #[arg(long, required = true)]
    pub at: Option<String>,
    /// The run's config (as `run`): strategy, params, whitelist, interval.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Books to read (default: the config's, as `run` and `audit` find
    /// them). Opened read-only.
    #[arg(long)]
    pub db: Option<String>,
    /// Bars replayed with decisions before `--at`, from the books'
    /// positions then (history before them is warm-up, as `run` warms up).
    #[arg(long, default_value_t = 24)]
    pub window_bars: u32,
    /// Quote cash at the window's start. Required for a run with orders
    /// (the venue balance isn't in the books); a paper run's books give
    /// it (initial cash plus what its trades moved).
    #[arg(long, value_parser = parse_decimal)]
    pub cash: Option<Decimal>,
    /// Fee for the model's fills (default `[paper] fee`, else the venue's
    /// cached fee as `backtest`).
    #[arg(long, value_parser = parse_decimal)]
    pub fee: Option<Decimal>,
    /// Slippage for the model's fills, in bps (default `[paper]
    /// slippage_bps`; required without it: no silent 0).
    #[arg(long, value_parser = parse_decimal)]
    pub slippage_bps: Option<Decimal>,
    #[arg(long, default_value = "data")]
    pub data_dir: PathBuf,
    #[command(flatten)]
    pub show: ShowArgs,
}

#[derive(Subcommand)]
pub enum ReplaySub {
    /// Explain a backtest's decision: the backtest's flags plus `--at`.
    Backtest(Box<ReplayBacktestArgs>),
}

#[derive(Args)]
pub struct ReplayBacktestArgs {
    #[command(flatten)]
    pub backtest: BacktestArgs,
    /// The UTC time to explain (as `replay --at`).
    #[arg(long)]
    pub at: String,
    /// Bars shown before `--at` (the backtest itself runs from `--from`).
    #[arg(long, default_value_t = 3)]
    pub window_bars: u32,
    #[command(flatten)]
    pub show: ShowArgs,
}

#[derive(Args, Clone, Copy)]
pub struct ShowArgs {
    /// Print every step of the window, not only those where something
    /// happened (and the asked one).
    #[arg(long)]
    pub all: bool,
    /// Machine-readable output (every step, the comparison, the notes).
    #[arg(long)]
    pub json: bool,
}

pub async fn run(a: ReplayArgs) -> anyhow::Result<()> {
    if let Some(ReplaySub::Backtest(b)) = a.sub {
        return run_backtest(*b).await;
    }
    let at = a.at.clone().context("--at is required")?;
    let cfg = Config::load(a.config.as_deref())?;
    let route = preflight::books_route(&cfg)?;
    let url = match &a.db {
        Some(u) => u.clone(),
        None => preflight::books_url(&cfg, route).context("no books on disk")?,
    };
    let ro = audit::read_only(&url);
    let store = SqlStore::connect(&ro)
        .await
        .with_context(|| format!("opening {ro}"))?;
    let pending = store.pending_migrations().await?;
    anyhow::ensure!(
        pending.is_empty(),
        "the database is from an older version ({} migration(s) pending): run `audit \
         --migrate` once, or `run`",
        pending.len()
    );
    let want = audit::books_network(route);
    if let Some(n) = store.network().await? {
        anyhow::ensure!(
            n == want,
            "the database belongs to network {n}, the config to {want}: wrong db or config"
        );
    }
    let books = Books {
        orders: store.all_orders().await?,
        trades: store.all_trades().await?,
        splits: store.all_splits().await?,
        funding: store.all_funding().await?,
    };
    let paper_cash = route
        .is_local_paper()
        .then(|| cfg.paper.as_ref().map(|p| p.initial_cash))
        .flatten();
    let replay = replay_books(&cfg, &books, &at, &a, paper_cash).await?;
    let header = format!(
        "replay {} on {} {}, books {url}",
        cfg.strategy.name,
        list(&cfg.whitelist),
        interval_text(cfg.exchange.interval)
    );
    print(&header, &replay, a.show)
}

/// What the replay reads from the books.
pub struct Books {
    pub orders: Vec<JournalOrder>,
    pub trades: Vec<LoggedTrade>,
    pub splits: Vec<bot_core::Split>,
    pub funding: Vec<FundingEntry>,
}

/// A replay's result: the trace, the asked time, the comparison and the
/// notes (assumptions, limits, warnings).
pub struct Replay {
    pub trace: Trace,
    pub target: Timestamp,
    pub findings: Option<Vec<Finding>>,
    pub notes: Vec<String>,
}

/// Replays `cfg`'s run from its `books` around `at` (module docs).
pub async fn replay_books(
    cfg: &Config,
    books: &Books,
    at: &str,
    a: &ReplayArgs,
    paper_cash: Option<Notional>,
) -> anyhow::Result<Replay> {
    let target = resolve_at(at, books)?;
    let iv = cfg.exchange.interval.as_millis();
    let window = i64::from(a.window_bars.max(1));
    let from = Timestamp::from_millis((target.as_millis() - window * iv).div_euclid(iv) * iv);
    let to = Timestamp::from_millis(target.as_millis() + AFTER_BARS * iv);
    let mut notes = Vec::new();
    let slippage = a
        .slippage_bps
        .or(cfg.paper.as_ref().map(|p| p.slippage_bps))
        .context(
            "--slippage-bps is required: the model fills orders with a slippage, and this \
             config has no [paper] slippage_bps (no silent 0)",
        )?;
    let mut b = backtest_args(cfg, a, from, to, slippage)?;
    if let Some(p) = &cfg.paper {
        b.slippage_extended_bps = p.slippage_extended_bps;
        b.slippage_overnight_bps = p.slippage_overnight_bps;
    }
    let params = Params::new(cfg.strategy.params.clone());
    let PreparedBacktest {
        provider,
        params,
        config,
        notes: data_notes,
    } = crate::prepare_backtest(&b, params).await.context(
        "building the replay from the cache (fetch-data the run's symbols and interval first)",
    )?;
    notes.extend(data_notes);
    // The first decision: the earliest bar's close in the window.
    let first = provider
        .candles()
        .iter()
        .map(|c| c.close_time)
        .min()
        .with_context(|| {
            format!(
                "no cached bars from {}: fetch-data the run's symbols at {} first",
                date::format(from),
                interval_text(cfg.exchange.interval)
            )
        })?;
    let opening = fold_books(books, provider.instruments(), first, &mut notes)?;
    let flows: Notional = opening
        .iter()
        .map(|p| p.realized_pnl() - p.cost_basis())
        .sum();
    let cash = match (a.cash, paper_cash) {
        (Some(c), _) => Notional::new(c),
        (None, Some(initial)) => initial + flows,
        (None, None) => bail!(
            "--cash is required: the quote cash at {} isn't in a venue run's books \
             (a quote-budget buy past it is refused)",
            date::format(first)
        ),
    };
    notes.push(format!(
        "assumed: cash {} quote at the window's start; fee {}; slippage {} bps (the model's \
         fills, not the venue's)",
        cash.get().normalize(),
        b.fee.map_or_else(
            || "the venue's cached".to_owned(),
            |f| f.normalize().to_string()
        ),
        slippage.normalize()
    ));
    notes.push(format!(
        "started at {} from the books: {}",
        date::format_ms(first),
        positions_text(&opening, provider.instruments())
    ));
    let provider = provider.with_opening(backtest::Opening {
        positions: opening,
        cash,
    });
    let strategy = strategy::build(&cfg.strategy.name, &params)?;
    let trace = explain::explain(&provider, strategy, params, &config, first).await?;
    let orders: Vec<RecordedOrder> = books
        .orders
        .iter()
        .map(|o| RecordedOrder {
            client_id: o.client_order_id.clone(),
            instrument: o.instrument.clone(),
            side: o.side,
            created_at: o.created_at,
        })
        .collect();
    let fills: Vec<RecordedFill> = books
        .trades
        .iter()
        .map(|t| RecordedFill {
            client_id: t.client_order_id.clone(),
            fill: t.fill.clone(),
        })
        .collect();
    for t in &books.trades {
        let early = t.client_order_id.as_ref().and_then(|c| {
            books
                .orders
                .iter()
                .find(|o| &o.client_order_id == c && o.created_at < first)
        });
        if let Some(o) = early
            && t.fill.ts >= first
            && trace.steps.last().is_some_and(|s| t.fill.ts <= s.at)
        {
            notes.push(format!(
                "warning: {} was decided at {}, before the window, and filled at {} inside \
                 it: the replay starts without it (an order working at the start isn't \
                 carried in); widen --window-bars",
                o.client_order_id,
                date::format_ms(o.created_at),
                date::format_ms(t.fill.ts)
            ));
        }
    }
    let findings = explain::compare(&trace, &orders, &fills);
    notes.extend(limits());
    Ok(Replay {
        trace,
        target,
        findings: Some(findings),
        notes,
    })
}

/// `--at` as a time, else as a journaled order's client id (its decision
/// time).
fn resolve_at(at: &str, books: &Books) -> anyhow::Result<Timestamp> {
    if let Ok(t) = date::parse_time(at) {
        return Ok(t);
    }
    if let Some(o) = books.orders.iter().find(|o| o.client_order_id == at) {
        return Ok(o.created_at);
    }
    bail!(
        "--at {at:?} is neither a time (YYYY-MM-DD[THH:MM[:SS]], UTC) nor an order's client \
         id in the books' journal"
    )
}

/// The `backtest` arguments replaying `cfg`'s run over `[from, to)`.
fn backtest_args(
    cfg: &Config,
    a: &ReplayArgs,
    from: Timestamp,
    to: Timestamp,
    slippage: Decimal,
) -> anyhow::Result<BacktestArgs> {
    use clap::Parser;
    let venue = cfg.exchange.venue.id();
    let symbols: Vec<bot_core::Symbol> = cfg
        .whitelist
        .iter()
        .map(|id| {
            anyhow::ensure!(
                *id.venue() == venue,
                "{id} is not on the config's venue {venue}: replay trades one venue"
            );
            Ok(id.symbol().clone())
        })
        .collect::<anyhow::Result<_>>()?;
    let first = symbols.first().context("the whitelist is empty")?;
    let argv = [
        "trade-bot",
        "backtest",
        "--strategy",
        &cfg.strategy.name,
        "--symbol",
        first.as_str(),
        "--from",
        "1970-01-01",
        "--to",
        "1970-01-02",
        "--slippage-bps",
        "0",
    ];
    let mut b = match crate::Cli::try_parse_from(argv)
        .context("building the replay")?
        .command
    {
        crate::Command::Backtest(b) => *b,
        _ => bail!("not a backtest command"),
    };
    b.venue = cfg.exchange.venue;
    b.symbol = symbols;
    b.interval = cfg.exchange.interval;
    b.from = from;
    b.to = to;
    b.slippage_bps = slippage;
    b.fee = a.fee.or(cfg.paper.as_ref().and_then(|p| p.fee));
    b.initial_cash = cfg
        .paper
        .as_ref()
        .map_or(Decimal::ZERO, |p| p.initial_cash.get());
    b.history_len = cfg.engine.history_len;
    b.delist_exit_hours = cfg.engine.delist_exit_hours;
    b.max_exposure = cfg.limits.max_exposure.map(|n| n.get());
    b.group = cfg
        .limits
        .groups()
        .iter()
        .map(|g| crate::GroupArg {
            name: g.name.clone(),
            symbols: g.instruments.iter().map(ToString::to_string).collect(),
            max_exposure: g.max_exposure.get(),
        })
        .collect();
    // Judged by event time from the bars alone: replayed as live.
    b.stale_after_bars = cfg.engine.stale_after_bars;
    b.indicators = cfg.indicators.series.clone();
    b.data_dir = a.data_dir.clone();
    if let Some(p) = &cfg.perp {
        b.leverage = Some(p.leverage);
        b.margin = match p.margin {
            bot_core::margin::MarginMode::Isolated => MarginArg::Isolated,
            bot_core::margin::MarginMode::Cross => MarginArg::Cross,
        };
        b.clearance = p.clearance;
    }
    b.cfd = cfg.etoro.as_ref().is_some_and(|e| e.cfd);
    Ok(b)
}

/// Positions as the books held them before `first` (the window's first
/// decision): every trade before it in the order recorded (average cost
/// depends on it), each split before the first trade at or after it, and
/// funding before it. Instruments outside the universe are skipped with a
/// note.
fn fold_books(
    books: &Books,
    instruments: &[Instrument],
    first: Timestamp,
    notes: &mut Vec<String>,
) -> anyhow::Result<Vec<Position>> {
    let mut held: Vec<Position> = instruments
        .iter()
        .map(|i| Position::flat(i.id.clone()))
        .collect();
    let index = |id: &InstrumentId| instruments.iter().position(|i| i.id == *id);
    let mut splits: Vec<&bot_core::Split> = books.splits.iter().filter(|s| s.at < first).collect();
    splits.sort_by_key(|s| s.at);
    let mut next_split = 0;
    let mut outside = std::collections::BTreeSet::new();
    for t in books.trades.iter().filter(|t| t.fill.ts < first) {
        while let Some(s) = splits.get(next_split).filter(|s| s.at <= t.fill.ts) {
            if let Some(k) = index(&s.instrument) {
                held[k].apply_split(s.ratio);
            }
            next_split += 1;
        }
        let Some(k) = index(&t.fill.instrument) else {
            outside.insert(t.fill.instrument.to_string());
            continue;
        };
        held[k]
            .apply(&t.fill, &instruments[k])
            .with_context(|| format!("replaying trade {} of the books", t.id))?;
    }
    for s in &splits[next_split..] {
        if let Some(k) = index(&s.instrument) {
            held[k].apply_split(s.ratio);
        }
    }
    for f in books.funding.iter().filter(|f| f.ts < first) {
        if let Some(k) = index(&f.instrument) {
            held[k].credit(f.amount);
        }
    }
    if !outside.is_empty() {
        notes.push(format!(
            "note: the books hold trades on {} outside the whitelist: left out",
            outside.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(held)
}

/// What every replay says about itself (module docs).
fn limits() -> Vec<String> {
    [
        "limit: fills are the paper model's (next open plus slippage), not the venue's",
        "limit: strategy state starts fresh at the window (the books keep only the latest); \
         a stateful strategy may differ until it rebuilds: widen --window-bars",
        "limit: bars come from the cache, not the live feed: a bar the run missed (outage) \
         or saw late is replayed as cached",
        "limit: orders working at the window's start aren't carried in; guards, the kill \
         switch, the daily loss limit and Simple Earn aren't replayed",
        "limit: the engine's own exits (delisting close-out, kill switch) aren't matched \
         to the journal: their orders show as only in books",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// `replay backtest`: explains a backtest's decision (module docs).
async fn run_backtest(r: ReplayBacktestArgs) -> anyhow::Result<()> {
    let mut b = r.backtest;
    let target = date::parse_time(&r.at)?;
    let iv = b.interval.as_millis();
    anyhow::ensure!(
        target >= b.from && target < b.to,
        "--at must fall within --from and --to"
    );
    // Nothing after a few bars past --at changes a decision up to it
    // (invariant 2): stop there.
    b.to =
        b.to.min(Timestamp::from_millis(target.as_millis() + AFTER_BARS * iv));
    let params = match &b.params {
        Some(path) => Params::from_toml(
            &std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?,
        None => Params::default(),
    };
    let PreparedBacktest {
        provider,
        params,
        config,
        mut notes,
    } = crate::prepare_backtest(&b, params).await?;
    let shown = Timestamp::from_millis(target.as_millis() - i64::from(r.window_bars) * iv);
    let strategy = strategy::build(&b.strategy, &params)?;
    let trace = explain::explain(&provider, strategy, params, &config, shown).await?;
    notes.push(
        "limit: fills are the backtest's model (next open plus slippage); the run started at \
         --from, so its state is the backtest's own"
            .to_owned(),
    );
    let header = format!(
        "replay of a backtest: {} on {} {}",
        b.strategy,
        list(&config.whitelist),
        interval_text(b.interval)
    );
    let replay = Replay {
        trace,
        target,
        findings: None,
        notes,
    };
    print(&header, &replay, r.show)
}

/// An interval as configs write it (`1h`).
fn interval_text(i: bot_core::Interval) -> String {
    serde_json::to_value(i)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{i:?}"))
}

fn list(ids: &[InstrumentId]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn print(header: &str, r: &Replay, show: ShowArgs) -> anyhow::Result<()> {
    if show.json {
        let target = r.trace.step_at(r.target).map(|s| s.at);
        let out = serde_json::json!({
            "asked": r.target,
            "decision": target,
            "steps": r.trace.steps,
            "findings": r.findings,
            "notes": r.notes,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    print!("{}", render(header, r, show.all));
    Ok(())
}

/// The trace as text: a header, the notes, each shown step, the
/// comparison, and a verdict on the asked decision.
pub fn render(header: &str, r: &Replay, all: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{header}");
    for n in r.notes.iter().filter(|n| !n.starts_with("limit:")) {
        let _ = writeln!(out, "  {n}");
    }
    let t = &r.trace;
    let target = t.step_at(r.target).map(|s| s.at);
    let after = target.and_then(|at| t.steps.iter().find(|s| s.at > at).map(|s| s.at));
    let _ = writeln!(out);
    let mut shown = 0;
    for s in &t.steps {
        let marked = Some(s.at) == target;
        if all || marked || Some(s.at) == after || s.eventful() {
            out.push_str(&render_step(s, &t.instruments, marked));
            shown += 1;
        }
    }
    if shown == 0 {
        let _ = writeln!(
            out,
            "no events in the window: is the cache missing these bars?"
        );
    }
    if let Some(found) = &r.findings {
        let _ = writeln!(out, "\nagainst the books:");
        if found.is_empty() {
            let _ = writeln!(
                out,
                "  nothing to compare: neither the replay nor the books hold an order or fill \
                 in the window"
            );
        }
        for f in found {
            let _ = writeln!(
                out,
                "  {:<14} {} {}: {}",
                verdict_text(f.verdict),
                date::format_ms(f.at),
                f.subject,
                f.detail
            );
        }
        let _ = writeln!(out, "  {}", verdict_line(r, target));
    }
    for n in r.notes.iter().filter(|n| n.starts_with("limit:")) {
        let _ = writeln!(out, "{n}");
    }
    out
}

/// One line on the asked decision: reproduced, or where it parts.
fn verdict_line(r: &Replay, target: Option<Timestamp>) -> String {
    let Some(at) = target else {
        return "no decision at or before the asked time in the window".to_owned();
    };
    let found = r.findings.as_deref().unwrap_or_default();
    let here: Vec<&Finding> = found
        .iter()
        .filter(|f| f.at == at && f.subject.starts_with("order"))
        .collect();
    if here.is_empty() {
        return format!(
            "at {}: neither the replay nor the books placed an order",
            date::format_ms(at)
        );
    }
    if here.iter().all(|f| f.verdict == Verdict::Reproduced) {
        format!(
            "at {}: the decision is reproduced (fills judged apart above)",
            date::format_ms(at)
        )
    } else {
        format!(
            "at {}: the replay and the books DIFFER (see above)",
            date::format_ms(at)
        )
    }
}

fn verdict_text(v: Verdict) -> &'static str {
    match v {
        Verdict::Reproduced => "reproduced",
        Verdict::Differs => "DIFFERS",
        Verdict::OnlyInReplay => "ONLY IN REPLAY",
        Verdict::OnlyInBooks => "ONLY IN BOOKS",
    }
}

fn side(s: Side) -> &'static str {
    match s {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

fn kind_text(k: &OrderKind) -> String {
    match k {
        OrderKind::Market => "market".to_owned(),
        OrderKind::Limit { price, tif } => format!("limit {} {tif:?}", price.get().normalize()),
        OrderKind::StopMarket { stop } => format!("stop {}", stop.get().normalize()),
        OrderKind::StopLimit { stop, limit, tif } => format!(
            "stop {} limit {} {tif:?}",
            stop.get().normalize(),
            limit.get().normalize()
        ),
    }
}

/// A signal as text.
pub fn signal_text(s: &Signal) -> String {
    match s {
        Signal::Submit {
            instrument,
            side: sd,
            size,
            kind,
        } => format!(
            "submit {} {instrument} {} {}",
            side(*sd),
            size_text(size),
            kind_text(kind)
        ),
        Signal::Reduce {
            instrument,
            side: sd,
            qty,
            kind,
        } => format!(
            "reduce-only {} {instrument} {} units {}",
            side(*sd),
            qty.get().normalize(),
            kind_text(kind)
        ),
        Signal::Cancel(id) => format!("cancel {id}"),
        Signal::AdjustMargin { instrument, delta } => {
            format!("adjust margin {instrument} by {}", delta.get().normalize())
        }
        Signal::Transfer { from, to, amount } => {
            format!("transfer {} from {from} to {to}", amount.get().normalize())
        }
    }
}

fn event_text(e: &MarketEvent) -> String {
    match e {
        MarketEvent::Candle(c) => format!(
            "bar {} {} opened {}: O {} H {} L {} C {} volume {}",
            c.instrument,
            interval_text(c.interval),
            date::format(c.open_time),
            c.open.get().normalize(),
            c.high.get().normalize(),
            c.low.get().normalize(),
            c.close.get().normalize(),
            c.volume.get().normalize()
        ),
        MarketEvent::Funding {
            instrument, rate, ..
        } => format!("funding {instrument} rate {}", rate.normalize()),
        MarketEvent::Mark(c) => format!("mark {} C {}", c.instrument, c.close.get().normalize()),
        MarketEvent::Indicator(v) => format!("indicator {} = {}", v.series, v.value.normalize()),
        MarketEvent::Delisting { instrument, at, .. } => match at {
            Some(at) => format!("delisting {instrument} at {}", date::format(*at)),
            None => format!("delisting of {instrument} withdrawn"),
        },
        MarketEvent::TradingStatus {
            instrument,
            trading,
            ..
        } => format!(
            "{instrument} {}",
            if *trading { "trading" } else { "halted" }
        ),
        other => {
            let d = format!("{other:?}");
            d.split(['(', ' ', '{'])
                .next()
                .unwrap_or("event")
                .to_owned()
        }
    }
}

fn positions_text(ps: &[Position], instruments: &[Instrument]) -> String {
    ps.iter()
        .map(|p| {
            let id = p.instrument();
            if p.is_flat() {
                return format!("{id} flat");
            }
            let avg = instruments
                .iter()
                .find(|i| i.id == *id)
                .and_then(|i| p.avg_cost(i))
                .map_or_else(
                    || "?".to_owned(),
                    |a| a.get().round_dp(8).normalize().to_string(),
                );
            format!(
                "{id} {} at avg {avg} (realized {})",
                p.qty().get().normalize(),
                p.realized_pnl().get().round_dp(8).normalize()
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn decided_text(d: &Decided, instruments: &[Instrument]) -> String {
    let o = &d.order;
    let mut s = format!(
        "{} accepted: {} {} {} {}",
        o.id,
        side(o.side),
        o.instrument,
        size_text(&o.size),
        kind_text(&o.kind)
    );
    if o.reduce_only() {
        s.push_str(" reduce-only");
    }
    if let Some(c) = d.last_close {
        let _ = write!(s, "; last close {}", c.get().normalize());
    }
    if let Some(r) = d.reference {
        let _ = write!(
            s,
            ", reference {} (close on tick against the trader)",
            r.get().normalize()
        );
    }
    if let Some(u) = d.units_at_reference {
        let _ = write!(
            s,
            ", ≈ {} units there; the broker sizes the budget again at the fill price",
            u.get().normalize()
        );
    }
    if let Some(i) = instruments.iter().find(|i| i.id == o.instrument) {
        let _ = write!(
            s,
            "; filters passed: lot {}, tick {}, min qty {}, min notional {}",
            i.lot_size.get().normalize(),
            i.tick_size.get().normalize(),
            i.min_qty.get().normalize(),
            i.min_notional.get().normalize()
        );
    }
    s
}

fn render_step(s: &Step, instruments: &[Instrument], marked: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}{}",
        date::format_ms(s.at),
        if marked { "  <== asked" } else { "" }
    );
    for e in &s.events {
        let _ = writeln!(out, "  event     {}", event_text(e));
    }
    for f in &s.fills {
        let _ = writeln!(
            out,
            "  fill      {} {} {} {} @ {} fee {} ({}) at {}",
            f.order_id,
            side(f.side),
            f.instrument,
            f.qty.get().normalize(),
            f.price.get().normalize(),
            fee_text(&f.fee),
            match f.liquidity {
                bot_core::Liquidity::Maker => "maker",
                bot_core::Liquidity::Taker => "taker",
            },
            date::format_ms(f.ts)
        );
    }
    let _ = writeln!(
        out,
        "  position  {}",
        positions_text(&s.positions, instruments)
    );
    if !s.lines.is_empty() {
        let lines: Vec<String> = s
            .lines
            .iter()
            .map(|l| format!("{} {}", l.name, l.value.round_dp(8).normalize()))
            .collect();
        let _ = writeln!(out, "  lines     {}", lines.join(", "));
    }
    if !s.levels.is_empty() {
        let levels: Vec<String> = s
            .levels
            .iter()
            .map(|(p, l)| format!("{p} {}", l.normalize()))
            .collect();
        let _ = writeln!(out, "  levels    {}", levels.join(", "));
    }
    for v in &s.indicators {
        let _ = writeln!(
            out,
            "  indicator {} {} (day {})",
            v.series,
            v.value.normalize(),
            date::format(v.day)
        );
    }
    for o in &s.open_orders {
        let _ = writeln!(
            out,
            "  working   {} {} {} {} {}",
            o.id,
            side(o.side),
            o.instrument,
            size_text(&o.size),
            kind_text(&o.kind)
        );
    }
    if s.signals.is_empty() {
        let _ = writeln!(out, "  signal    none");
    }
    for sig in &s.signals {
        let _ = writeln!(out, "  signal    {}", signal_text(sig));
    }
    for d in &s.orders {
        let _ = writeln!(out, "  order     {}", decided_text(d, instruments));
    }
    for r in &s.refused {
        let _ = writeln!(out, "  refused   {}: {}", signal_text(&r.signal), r.reason);
    }
    out
}

#[cfg(test)]
// figment's Jail closures return its large error type.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use bot_core::{Fee, Fill, FillSpec, Liquidity, OrderId, Price, Qty};
    use figment::Jail;
    use rust_decimal_macros::dec;
    use storage::{Ledger, OrderJournal};

    const HOUR: i64 = 3_600_000;

    fn close_of(hour: i64) -> Timestamp {
        Timestamp::from_millis(hour * HOUR + HOUR - 1)
    }

    /// sma_trend on the backtest crate's fixture (flat 1h BTC candles at
    /// 100, 100, 100, 110, 112, 105, 104; period 3, no band), worked by
    /// hand in `backtest/tests/sma_trend.rs`: buy decided at t3's close
    /// (budget 1009.08), filled at t4's open 9 @ 112.12 (fee 0.009 BTC);
    /// sell decided at t5's close, filled at t6's open 8.991 @ 103.89 (fee
    /// 0.93407499 USDT).
    fn config() -> Config {
        let text = r#"whitelist = ["binance:BTCUSDT"]
            [exchange]
            interval = "1h"
            [engine]
            history_len = 10
            [strategy]
            name = "sma_trend"
            params = { coin = "binance:BTCUSDT", sma_period = 3, quote_amount = "1009.08", fee = "0.001", slippage_bps = "10" }
            "#;
        let mut out = None;
        Jail::expect_with(|_| {
            out = Some(Config::parse_str(text).unwrap_or_else(|e| panic!("{e:#}")));
            Ok(())
        });
        out.unwrap()
    }

    fn args(at: &str, window_bars: u32) -> ReplayArgs {
        ReplayArgs {
            sub: None,
            at: Some(at.into()),
            config: None,
            db: None,
            window_bars,
            cash: Some(dec!(1009.08)),
            fee: Some(dec!(0.001)),
            slippage_bps: Some(dec!(10)),
            data_dir: PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../backtest/tests/fixtures/sma_trend"
            )),
            show: ShowArgs {
                all: false,
                json: false,
            },
        }
    }

    fn btc() -> InstrumentId {
        "binance:BTCUSDT".parse().unwrap()
    }

    fn instrument() -> Instrument {
        let dir = backtest::DataDir::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../backtest/tests/fixtures/sma_trend"
        ));
        dir.read_instrument(&btc()).unwrap()
    }

    fn fill(id: &str, side: Side, hour: i64, qty: Decimal, price: Decimal, fee: Fee) -> Fill {
        Fill::new(FillSpec {
            order_id: OrderId::new(id).unwrap(),
            instrument: btc(),
            side,
            qty: Qty::new(qty),
            price: Price::new(price),
            fee,
            liquidity: Liquidity::Taker,
            ts: Timestamp::from_millis(hour * HOUR),
        })
        .unwrap()
    }

    /// Books of a venue run: the buy journaled at t3's close and filled at
    /// `buy_price`; the sell journaled at t5's close and filled, when
    /// `with_sell`.
    async fn books(buy_price: Decimal, with_sell: bool) -> Books {
        let store = SqlStore::in_memory().await.unwrap();
        let i = instrument();
        store
            .insert_pending("tb1-o-1", &btc(), Side::Buy, close_of(3))
            .await
            .unwrap();
        store
            .record_venue_fill(
                &fill(
                    "tb1-o-1",
                    Side::Buy,
                    4,
                    dec!(9),
                    buy_price,
                    Fee::Base(Qty::new(dec!(0.009))),
                ),
                &i,
                "1",
                "tb1-o-1",
            )
            .await
            .unwrap();
        if with_sell {
            store
                .insert_pending("tb1-o-2", &btc(), Side::Sell, close_of(5))
                .await
                .unwrap();
            store
                .record_venue_fill(
                    &fill(
                        "tb1-o-2",
                        Side::Sell,
                        6,
                        dec!(8.991),
                        dec!(103.89),
                        Fee::Quote(Notional::new(dec!(0.93407499))),
                    ),
                    &i,
                    "2",
                    "tb1-o-2",
                )
                .await
                .unwrap();
        }
        Books {
            orders: store.all_orders().await.unwrap(),
            trades: store.all_trades().await.unwrap(),
            splits: store.all_splits().await.unwrap(),
            funding: store.all_funding().await.unwrap(),
        }
    }

    fn verdicts(r: &Replay) -> Vec<(Verdict, String)> {
        r.findings
            .as_ref()
            .unwrap()
            .iter()
            .map(|f| (f.verdict, f.subject.clone()))
            .collect()
    }

    /// "Bought at 04:00, why?": the asked time picks t3's close, the buy
    /// decision (close 110 over SMA 103.33…), its sizing and next-open
    /// fill; books that hold the model's very fills reproduce everything.
    #[tokio::test]
    async fn matching_books_are_reproduced() {
        let b = books(dec!(112.12), true).await;
        let r = replay_books(&config(), &b, "1970-01-01T04:00", &args("", 2), None)
            .await
            .unwrap();
        let step = r.trace.step_at(r.target).unwrap();
        assert_eq!(step.at, close_of(3));
        assert_eq!(step.orders.len(), 1);
        assert_eq!(
            verdicts(&r),
            vec![
                (Verdict::Reproduced, "order o-1 = tb1-o-1".to_owned()),
                (Verdict::Reproduced, "fill of tb1-o-1".to_owned()),
                (Verdict::Reproduced, "order o-2 = tb1-o-2".to_owned()),
                (Verdict::Reproduced, "fill of tb1-o-2".to_owned()),
            ]
        );
        let text = render("replay", &r, false);
        assert!(
            text.contains("1970-01-01 03:59:59.999 UTC  <== asked"),
            "{text}"
        );
        assert!(text.contains("lines     sma 103.33333333"), "{text}");
        assert!(
            text.contains("signal    submit buy binance:BTCUSDT budget 1009.08 quote market"),
            "{text}"
        );
        assert!(
            text.contains(
                "last close 110, reference 110 (close on tick against the trader), ≈ 9.17345 units"
            ),
            "{text}"
        );
        assert!(
            text.contains("fill      o-1 buy binance:BTCUSDT 9 @ 112.12 fee 0.009 base (taker)"),
            "{text}"
        );
        assert!(text.contains("the decision is reproduced"), "{text}");
    }

    /// The venue filled the buy at 112.30 and the books hold no sell: the
    /// decision is reproduced, the fill differs, the replay's sell is
    /// reported as only in the replay.
    #[tokio::test]
    async fn an_altered_trade_is_reported() {
        let b = books(dec!(112.3), false).await;
        let r = replay_books(&config(), &b, "1970-01-01T04:00", &args("", 2), None)
            .await
            .unwrap();
        assert_eq!(
            verdicts(&r),
            vec![
                (Verdict::Reproduced, "order o-1 = tb1-o-1".to_owned()),
                (Verdict::Differs, "fill of tb1-o-1".to_owned()),
                (Verdict::OnlyInReplay, "order o-2".to_owned()),
                (Verdict::OnlyInReplay, "fill of o-2".to_owned()),
            ]
        );
        let text = render("replay", &r, false);
        assert!(text.contains("DIFFERS"), "{text}");
        assert!(text.contains("books 9 @ 112.3"), "{text}");
    }

    /// `--at` a client id: the sell's decision time (t5's close). One bar
    /// of window starts at t4, so the books' buy (filled at t4's open,
    /// before t4's close) is folded into the opening: 8.991 BTC at cost
    /// 1009.08, and the replay sells exactly that.
    #[tokio::test]
    async fn a_client_id_starts_from_the_books_position() {
        let b = books(dec!(112.12), true).await;
        let r = replay_books(&config(), &b, "tb1-o-2", &args("", 1), None)
            .await
            .unwrap();
        assert_eq!(r.target, close_of(5));
        let first = &r.trace.steps[0];
        assert_eq!(first.at, close_of(4));
        assert_eq!(first.positions[0].qty(), Qty::new(dec!(8.991)));
        assert_eq!(
            first.positions[0].cost_basis(),
            Notional::new(dec!(1009.08))
        );
        assert_eq!(
            verdicts(&r),
            vec![
                (Verdict::Reproduced, "order o-1 = tb1-o-2".to_owned()),
                (Verdict::Reproduced, "fill of tb1-o-2".to_owned()),
            ]
        );
    }

    /// A venue run's cash isn't in its books: no silent default.
    #[tokio::test]
    async fn cash_is_required_for_a_venue_run() {
        let b = books(dec!(112.12), true).await;
        let mut a = args("", 2);
        a.cash = None;
        let err = replay_books(&config(), &b, "1970-01-01T04:00", &a, None)
            .await
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("--cash is required"), "{err:#}");
    }

    #[test]
    fn at_is_a_time_or_a_journaled_id() {
        let b = Books {
            orders: vec![JournalOrder {
                client_order_id: "tb1-o-7".into(),
                instrument: btc(),
                side: Side::Buy,
                status: storage::OrderStatus::Closed,
                venue_order_id: None,
                created_at: close_of(3),
            }],
            trades: vec![],
            splits: vec![],
            funding: vec![],
        };
        assert_eq!(resolve_at("tb1-o-7", &b).unwrap(), close_of(3));
        assert_eq!(
            resolve_at("1970-01-01T04:00", &b).unwrap(),
            Timestamp::from_millis(4 * HOUR)
        );
        assert!(resolve_at("tb1-o-8", &b).is_err());
    }
}
