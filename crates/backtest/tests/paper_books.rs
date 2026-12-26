//! Restart parity for persisted paper books (`[paper] persist`): a paper
//! run stopped after N bars and started again from its database must make
//! exactly the fills, and end with exactly the account, of a run that was
//! never stopped.
//!
//! Each run is a fresh provider and a fresh paper broker (a new process),
//! wrapped as `run` wraps a persisted local paper run: `WithPaperBooks`
//! (restores the broker from the books, writes each event) inside
//! `WithFillsMark` (hands a strategy state saved behind the books the
//! fills it missed). The second half gets the first half's bars as
//! warm-up backfill (as a live feed does) and the strategy's last saved
//! state. The oracle is the uninterrupted run, itself checked equal to a
//! plain backtest without books: the books change nothing a strategy sees.
//!
//! Only idle cuts (no working order) are compared: a restart starts with
//! no working order, as a venue run's reconcile cancels them, which
//! genuinely changes what follows.

use backtest::{BacktestProvider, PaperConfig, PerpSetup};
use bot_core::margin::{Bracket, Brackets, MarginMode};
use bot_core::{
    AssetClass, Candle, Fill, Instrument, InstrumentSpec, MarketEvent, Notional, Price, Qty,
    Timestamp,
};
use engine::{EngineConfig, Observer, Snapshot};
use exchange::fills_mark::WithFillsMark;
use exchange::paper::{BpsSlippage, FeeAsset, PerpTerms, RateFee};
use exchange::paper_books::{SavedAccount, WithPaperBooks};
use rust_decimal_macros::dec;
use std::collections::HashMap;
use std::sync::Arc;
use storage::{AuditLog, HoldingRepository, PaperAccountRepository, SqlStore};
use strategy::Params;

const HOUR: i64 = 3_600_000;

fn spot() -> Instrument {
    Instrument::new(InstrumentSpec {
        id: "binance:BTCUSDT".parse().unwrap(),
        class: AssetClass::Spot,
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

fn perp() -> Instrument {
    Instrument::new(InstrumentSpec {
        id: "binance-usdm:BTCUSDT".parse().unwrap(),
        class: AssetClass::Perpetual,
        lot_size: Qty::new(dec!(0.001)),
        min_qty: Qty::new(dec!(0.001)),
        ..(*spot()).clone()
    })
    .unwrap()
}

/// A triangle wave, 12 bars up by 2, 12 down by 2, from 100: an SMA(5)
/// crossing every half period, so the strategies trade both ways many
/// times. Each bar opens at the previous close; high/low one beyond.
fn candles(i: &Instrument, n: i64) -> Vec<Candle> {
    let close = |k: i64| {
        let phase = k.rem_euclid(24);
        let step = if phase < 12 { phase } else { 24 - phase };
        rust_decimal::Decimal::from(100 + 2 * step)
    };
    (0..n)
        .map(|k| {
            let (o, c) = (close(k - 1), close(k));
            Candle::new(bot_core::CandleSpec {
                instrument: i.id.clone(),
                interval: bot_core::Interval::H1,
                open_time: Timestamp::from_millis(k * HOUR),
                close_time: Timestamp::from_millis(k * HOUR + HOUR - 1),
                open: Price::new(o),
                high: Price::new(o.max(c) + dec!(1)),
                low: Price::new(o.min(c) - dec!(1)),
                close: Price::new(c),
                volume: Qty::new(dec!(1000)),
                quote_volume: Notional::new(c * dec!(1000)),
            })
            .unwrap()
        })
        .collect()
}

/// Funding every 8 bars, a few ms into the bar (Binance stamps funding
/// just after the hour): +0.01% while the price rises, −0.01% after.
fn funding(i: &Instrument, bars: &[Candle]) -> Vec<MarketEvent> {
    bars.iter()
        .enumerate()
        .filter(|(k, _)| k % 8 == 4)
        .map(|(k, c)| MarketEvent::Funding {
            instrument: i.id.clone(),
            rate: if k % 24 < 12 {
                dec!(0.0001)
            } else {
                dec!(-0.0001)
            },
            mark: c.open,
            ts: Timestamp::from_millis(c.open_time.as_millis() + 5),
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Kind {
    Spot,
    Perp(MarginMode),
}

impl Kind {
    fn instrument(self) -> Instrument {
        match self {
            Self::Spot => spot(),
            Self::Perp(_) => perp(),
        }
    }

    fn params(self) -> Params {
        let id = self.instrument().id.to_string();
        Params::from_toml(&match self {
            Self::Spot => format!(
                r#"coin = "{id}"
                   sma_period = 5
                   quote_amount = "300"
                   fee = "0.001"
                   slippage_bps = "5""#
            ),
            Self::Perp(_) => format!(
                r#"coin = "{id}"
                   sma_period = 5
                   notional = "300"
                   fee = "0.0005"
                   slippage_bps = "5""#
            ),
        })
        .unwrap()
    }

    fn strategy(self) -> &'static str {
        match self {
            Self::Spot => "sma_trend",
            Self::Perp(_) => "sma_long_short",
        }
    }

    /// A provider over `bars` (after `warmup`), the funding events in that
    /// window, a fresh broker each `broker()` call.
    fn provider(self, warmup: &[Candle], bars: &[Candle], all: &[Candle]) -> BacktestProvider {
        let i = self.instrument();
        let (fees, terms) = match self {
            Self::Spot => (
                RateFee::new(dec!(0.001), dec!(0.001), FeeAsset::Received).unwrap(),
                None,
            ),
            Self::Perp(mode) => (
                RateFee::new(dec!(0.0002), dec!(0.0005), FeeAsset::Quote).unwrap(),
                Some(PerpTerms {
                    leverage: 2,
                    mode,
                    brackets: Brackets::new(vec![Bracket {
                        floor: Notional::ZERO,
                        cap: Notional::new(dec!(1000000)),
                        max_leverage: 20,
                        rate: dec!(0.005),
                        cum: dec!(0),
                    }])
                    .unwrap(),
                    close_out: None,
                }),
            ),
        };
        let p = BacktestProvider::new(
            vec![i.clone()],
            bars.to_vec(),
            PaperConfig {
                fees,
                slippage: BpsSlippage::new(dec!(5)).unwrap(),
                initial_cash: Notional::new(dec!(1000)),
            },
        )
        .with_warmup(warmup.to_vec());
        let Some(t) = terms else {
            return p;
        };
        let (from, to) = (
            warmup.last().map_or(i64::MIN, |c| c.close_time.as_millis()),
            bars.last().map_or(i64::MIN, |c| c.close_time.as_millis()),
        );
        let window: Vec<MarketEvent> = funding(&i, all)
            .into_iter()
            .filter(|e| (from + 1..=to).contains(&e.ts().as_millis()))
            .collect();
        p.with_perp(PerpSetup {
            terms: HashMap::from([(i.id.clone(), t)]),
            clearance: dec!(0.0125),
        })
        .with_events(window)
    }
}

/// Keeps what a persisted run saves after each event.
#[derive(Default)]
struct Saved {
    state: Option<serde_json::Value>,
    mark: Option<i64>,
    idle: bool,
    holding: bool,
}

impl Observer for Saved {
    fn on_snapshot(&mut self, s: &Snapshot) {
        self.state = s.strategy_state.clone();
        self.mark = s.fills_mark;
        self.idle = s.open_orders.is_empty();
        self.holding = s.positions.iter().any(|p| !p.is_flat());
    }
}

fn config(kind: Kind) -> EngineConfig {
    EngineConfig {
        whitelist: vec![kind.instrument().id.clone()],
        history_len: 20,
        ..Default::default()
    }
}

async fn temp_books(name: &str) -> (Arc<SqlStore>, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "trade-bot-paper-books-{}-{name}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let store = SqlStore::open(&url).await.unwrap();
    store.bind_network("paper").await.unwrap();
    (Arc::new(store), path)
}

/// One persisted run over `bars` after `warmup`, resuming `resume`.
async fn run(
    kind: Kind,
    books: &Arc<SqlStore>,
    warmup: &[Candle],
    bars: &[Candle],
    all: &[Candle],
    resume: (Option<serde_json::Value>, Option<i64>),
) -> (Vec<Fill>, Saved) {
    let inner = kind.provider(warmup, bars, all);
    let id = kind.instrument().id.clone();
    let paper = WithPaperBooks::new(&inner, books.clone(), [id.clone()]);
    let fed = WithFillsMark::new(&paper, books.clone(), resume.1, [id]);
    let params = kind.params();
    let mut s = strategy::build(kind.strategy(), &params).unwrap();
    let mut saved = Saved::default();
    let r = engine::run_observed(
        &fed,
        s.as_mut(),
        params,
        &config(kind),
        &mut saved,
        resume.0,
    )
    .await
    .unwrap();
    (r.fills, saved)
}

/// A fill as it matters for P&L: everything but the order id (engine ids
/// restart at o-1 each run, as live).
fn essence(f: &Fill) -> String {
    format!(
        "{} {:?} {} @ {} fee {:?} {:?} t{}",
        f.instrument,
        f.side,
        f.qty,
        f.price,
        f.fee,
        f.liquidity,
        f.ts.as_millis()
    )
}

async fn account(books: &SqlStore) -> SavedAccount {
    SavedAccount::decode(&books.load_paper_account().await.unwrap().unwrap()).unwrap()
}

/// The property, for one kind of account: every idle cut of 96 bars
/// (after bar 10, every 5th) restarts into the uninterrupted run's fills
/// and final account. Returns (cuts compared, of which holding).
async fn parity(kind: Kind, name: &str) -> (usize, usize) {
    let all = candles(&kind.instrument(), 96);
    let (whole_books, whole_path) = temp_books(&format!("{name}-whole")).await;
    let (whole, _) = run(kind, &whole_books, &[], &all, &all, (None, None)).await;
    let plain = {
        let p = kind.provider(&[], &all, &all);
        let params = kind.params();
        let mut s = strategy::build(kind.strategy(), &params).unwrap();
        engine::run(&p, s.as_mut(), params, &config(kind))
            .await
            .unwrap()
            .fills
    };
    assert_eq!(whole, plain, "{name}: the books changed the run");
    assert!(whole.len() >= 8, "{name}: too few fills to prove much");
    let expected: Vec<String> = whole.iter().map(essence).collect();
    let end = account(&whole_books).await;
    // What `trade-bot audit` checks on paper books: the trade log and the
    // credits replay to the holdings, with the instruments saved.
    let trades = whole_books.all_trades().await.unwrap();
    let credits = whole_books.all_funding().await.unwrap();
    assert_eq!(trades.len(), whole.len());
    if matches!(kind, Kind::Perp(_)) {
        assert!(!credits.is_empty(), "{name}: funding never booked");
    }
    let findings = exchange::audit::check_books(
        &trades,
        &credits,
        &whole_books.all_splits().await.unwrap(),
        &whole_books.list_holdings().await.unwrap(),
        &[],
        &end.instruments_by_id(),
    );
    assert!(
        findings
            .iter()
            .all(|f| f.level != exchange::audit::Level::Error),
        "{name}: {findings:?}"
    );

    let (mut compared, mut holding) = (0, 0);
    for cut in (10..all.len() - 1).step_by(5) {
        let (books, path) = temp_books(&format!("{name}-{cut}")).await;
        let (first, saved) = run(kind, &books, &[], &all[..cut], &all, (None, None)).await;
        if !saved.idle {
            let _ = std::fs::remove_file(path);
            continue;
        }
        let (second, _) = run(
            kind,
            &books,
            &all[..cut],
            &all[cut..],
            &all,
            (saved.state, saved.mark),
        )
        .await;
        let got: Vec<String> = first.iter().chain(&second).map(essence).collect();
        assert_eq!(
            got, expected,
            "{name}: restart after bar {cut} changed the fills"
        );
        assert_eq!(
            account(&books).await,
            end,
            "{name}: restart after bar {cut} changed the account"
        );
        compared += 1;
        holding += usize::from(saved.holding);
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_file(whole_path);
    (compared, holding)
}

#[tokio::test]
async fn a_restarted_spot_paper_run_trades_on_as_if_never_stopped() {
    let (compared, holding) = parity(Kind::Spot, "spot").await;
    assert!(
        compared >= 5 && holding >= 2,
        "{compared} cuts, {holding} holding"
    );
}

#[tokio::test]
async fn a_restarted_isolated_perp_paper_run_trades_on_as_if_never_stopped() {
    let (compared, holding) = parity(Kind::Perp(MarginMode::Isolated), "isolated").await;
    assert!(
        compared >= 5 && holding >= 2,
        "{compared} cuts, {holding} holding"
    );
}

#[tokio::test]
async fn a_restarted_cross_perp_paper_run_trades_on_as_if_never_stopped() {
    let (compared, holding) = parity(Kind::Perp(MarginMode::Cross), "cross").await;
    assert!(
        compared >= 5 && holding >= 2,
        "{compared} cuts, {holding} holding"
    );
}
