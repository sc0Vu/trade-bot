//! Cost sensitivity (`backtest --cost-sweep`): the strategy and its
//! benchmark rerun with every cost × k, and the k where the strategy's
//! edge over holding is gone.
//!
//! Costs are the constraint most backtests get wrong: a fee or a spread
//! estimate off by half decides whether a high-turnover rule beats
//! holding. Instead of one number at the stated costs, this says how much
//! worse they could be before the edge disappears. Both runs pay the
//! scaled costs (holding pays them once, on its buy), so the comparison
//! stays like for like.
//!
//! Edge(k) = strategy total return − benchmark total return, both at
//! costs × k, exact decimals (the runs' own reports). Grid
//! [`GRID`] = ×0, ×0.5, ×1, ×2; between the first grid neighbours where
//! the edge goes from positive to ≤ 0, [`BISECTIONS`] halvings (the edge
//! is assumed to fall as costs rise; with more than one crossing the
//! first is reported).

use crate::{BacktestArgs, backtest_report, benchmark_args, benchmark_params};
use anyhow::Context;
use bot_core::{Decimal, Symbol};
use std::fmt;
use std::future::Future;
use strategy::Params;

/// Multipliers always run.
pub const GRID: [Decimal; 4] = [
    Decimal::ZERO,
    Decimal::from_parts(5, 0, 0, false, 1),
    Decimal::ONE,
    Decimal::TWO,
];

/// Halvings of the bracket: 1/64 of its width (×1 → ×2: 0.016).
pub const BISECTIONS: usize = 6;

/// Both runs' total return at one multiplier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub scale: Decimal,
    pub strategy: Decimal,
    pub benchmark: Decimal,
}

impl Point {
    pub fn edge(&self) -> Decimal {
        self.strategy - self.benchmark
    }
}

/// Where the edge ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Edge ≤ 0 even at zero cost: the rule itself trails holding.
    BehindAtZero,
    /// Edge > 0 at `ahead`, ≤ 0 at `gone`: the break-even lies between.
    GoneAt { ahead: Decimal, gone: Decimal },
    /// Edge > 0 at every multiplier tried, up to this one.
    Survives(Decimal),
}

/// Every multiplier run, ascending, and the verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CostSweep {
    pub benchmark: String,
    pub points: Vec<Point>,
    pub verdict: Verdict,
}

/// Runs `at(k)` = (strategy, benchmark) total return at costs × k over
/// [`GRID`], then bisects the first bracket where the edge turns ≤ 0.
pub async fn search<F, Fut>(benchmark: String, mut at: F) -> anyhow::Result<CostSweep>
where
    F: FnMut(Decimal) -> Fut,
    Fut: Future<Output = anyhow::Result<(Decimal, Decimal)>>,
{
    let mut points = Vec::new();
    for k in GRID {
        let (strategy, bench) = at(k).await?;
        points.push(Point {
            scale: k,
            strategy,
            benchmark: bench,
        });
    }
    let verdict = if points[0].edge() <= Decimal::ZERO {
        Verdict::BehindAtZero
    } else {
        match points
            .windows(2)
            .find(|w| w[0].edge() > Decimal::ZERO && w[1].edge() <= Decimal::ZERO)
        {
            None => Verdict::Survives(GRID[GRID.len() - 1]),
            Some(w) => {
                let (mut ahead, mut gone) = (w[0].scale, w[1].scale);
                for _ in 0..BISECTIONS {
                    let mid = (ahead + gone) / Decimal::TWO;
                    let (strategy, bench) = at(mid).await?;
                    let p = Point {
                        scale: mid,
                        strategy,
                        benchmark: bench,
                    };
                    if p.edge() > Decimal::ZERO {
                        ahead = mid;
                    } else {
                        gone = mid;
                    }
                    points.push(p);
                }
                Verdict::GoneAt { ahead, gone }
            }
        }
    };
    points.sort_by_key(|p| p.scale);
    Ok(CostSweep {
        benchmark,
        points,
        verdict,
    })
}

/// The cost sweep of the backtest `a` against buy-and-hold of `sym`:
/// both through [`backtest_report`] at each multiplier (their notes were
/// printed with the main run and are dropped here).
pub async fn run(a: &BacktestArgs, params: &Params, sym: &Symbol) -> anyhow::Result<CostSweep> {
    let total = |r: &backtest::Report| {
        let initial = r.initial_cash.get();
        if initial.is_zero() {
            Decimal::ZERO
        } else {
            r.final_equity.get() / initial - Decimal::ONE
        }
    };
    search(format!("buy_and_hold {sym}"), |k| {
        let mut s = a.clone();
        s.cost_scale = k;
        s.stats = Default::default();
        let b = benchmark_args(a, sym);
        let amount = a.stats.benchmark_amount;
        let params = params.clone();
        async move {
            let mut b = b?;
            b.cost_scale = k;
            let (rs, _) = backtest_report(&s, params)
                .await
                .with_context(|| format!("costs × {}", k.normalize()))?;
            let (rb, _) = backtest_report(&b, benchmark_params(&b, amount)?)
                .await
                .with_context(|| format!("benchmark at costs × {}", k.normalize()))?;
            Ok((total(&rs), total(&rb)))
        }
    })
    .await
}

/// `×1.97`: the multiplier to 4 places, trailing zeros dropped.
pub fn times(k: Decimal) -> String {
    format!("×{}", k.round_dp(4).normalize())
}

/// `+1.23%`.
fn pct(d: Decimal) -> String {
    let p = (d * Decimal::ONE_HUNDRED).round_dp(2);
    if p.is_sign_negative() {
        format!("{p}%")
    } else {
        format!("+{p}%")
    }
}

impl CostSweep {
    /// One line: where the edge ends.
    pub fn verdict_text(&self) -> String {
        match self.verdict {
            Verdict::BehindAtZero => "behind holding even at 0 cost".into(),
            Verdict::GoneAt { ahead, gone } => format!(
                "edge gone at {} (still ahead at {})",
                times(gone),
                times(ahead)
            ),
            Verdict::Survives(k) => format!("still ahead at {} (the most tried)", times(k)),
        }
    }

    /// The total return at multiplier `k`, if it ran: (strategy,
    /// benchmark), as `+1.23%`.
    pub fn at(&self, k: Decimal) -> Option<(String, String)> {
        self.points
            .iter()
            .find(|p| p.scale == k)
            .map(|p| (pct(p.strategy), pct(p.benchmark)))
    }
}

impl fmt::Display for CostSweep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "cost sweep       fees and slippage × k, strategy vs {} (total return, both at the \
             same costs)",
            self.benchmark
        )?;
        for p in &self.points {
            writeln!(
                f,
                "  {:<8} strategy {:>10}  holding {:>10}  edge {} points",
                times(p.scale),
                pct(p.strategy),
                pct(p.benchmark),
                pct(p.edge()).trim_end_matches('%')
            )?;
        }
        write!(f, "  {}", self.verdict_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command};
    use backtest::DataDir;
    use bot_core::{
        Asset, AssetClass, Candle, CandleSpec, Instrument, InstrumentId, InstrumentSpec, Interval,
        Notional, Price, Qty, Timestamp,
    };
    use clap::Parser;
    use rust_decimal_macros::dec;

    /// An edge falling linearly: strategy 0.1 − 0.08k, holding −0.01k →
    /// edge 0.1 − 0.07k, zero at k = 1.428571…. Grid: positive at ×0, ×0.5,
    /// ×1, negative at ×2 → bisect [1, 2]: 1.5 (−0.005: gone), 1.25
    /// (+0.0125: ahead), 1.375 (+), 1.4375 (−0.000625: gone), 1.40625 (+),
    /// 1.421875 (+0.00046875) → ahead 1.421875, gone 1.4375.
    #[tokio::test]
    async fn bisection_brackets_the_break_even() {
        let s = search("x".into(), |k| async move {
            Ok((dec!(0.1) - dec!(0.08) * k, dec!(-0.01) * k))
        })
        .await
        .unwrap();
        assert_eq!(
            s.verdict,
            Verdict::GoneAt {
                ahead: dec!(1.421875),
                gone: dec!(1.4375)
            }
        );
        assert_eq!(s.points.len(), GRID.len() + BISECTIONS);
        assert!(s.points.windows(2).all(|w| w[0].scale < w[1].scale));
        assert_eq!(
            s.verdict_text(),
            "edge gone at ×1.4375 (still ahead at ×1.4219)"
        );

        let behind = search("x".into(), |_| async { Ok((dec!(0.05), dec!(0.05))) })
            .await
            .unwrap();
        assert_eq!(behind.verdict, Verdict::BehindAtZero);
        assert_eq!(behind.points.len(), GRID.len());
        let ahead = search("x".into(), |k| async move {
            Ok((dec!(0.5) - k / dec!(10), dec!(0)))
        })
        .await
        .unwrap();
        assert_eq!(ahead.verdict, Verdict::Survives(dec!(2)));
        assert_eq!(ahead.verdict_text(), "still ahead at ×2 (the most tried)");
    }

    fn bar(id: &InstrumentId, i: i64, open: Decimal, close: Decimal) -> Candle {
        const HOUR: i64 = 3_600_000;
        Candle::new(CandleSpec {
            instrument: id.clone(),
            interval: Interval::H1,
            open_time: Timestamp::from_millis(i * HOUR),
            close_time: Timestamp::from_millis(i * HOUR + HOUR - 1),
            open: Price::new(open),
            high: Price::new(open.max(close)),
            low: Price::new(open.min(close)),
            close: Price::new(close),
            volume: Qty::new(dec!(100)),
            quote_volume: Notional::new(dec!(10000)),
        })
        .unwrap()
    }

    fn instrument(id: &InstrumentId, base: &str) -> Instrument {
        Instrument::new(InstrumentSpec {
            id: id.clone(),
            class: AssetClass::Spot,
            base: Asset::new(base).unwrap(),
            quote: Asset::new("USDT").unwrap(),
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

    /// Known fills, fee 1% in the received asset, no slippage, cash 1000:
    /// sma_trend (SMA 2, band 0, 990 a buy) on BTC, bars (open, close)
    /// (100, 100) (100, 100) (100, 101) (100, 100) (102, 100) (100, 100):
    /// bar 2 closes above its SMA 100.5 → buys 9.9 at bar 3's open 100;
    /// bar 3 closes below → sells at bar 4's open 102: one round trip.
    /// Holding ETH, flat at 100: buys 9.9 at 100, worth 100 at the end.
    /// With fee F = 0.01·k: strategy 1000 + 990·(1.02·(1 − F)² − 1),
    /// holding 1000 + 990·((1 − F) − 1) (both buys' fee in base, valued
    /// at the price), so edge ∝ (1 − F)·(1.02·(1 − F) − 1): > 0 below
    /// F = 1 − 1/1.02, i.e. k < 1.960784. Bisection of [1, 2] at the halves
    /// 1.5, 1.75, 1.875, 1.9375 (ahead), 1.96875 (gone), 1.953125 (ahead)
    /// → ahead 1.953125, gone 1.96875. At ×0: strategy +1.98%
    /// (990·0.02 = 19.8), holding 0. The ×2 run: slippage 5 bps × 2 →
    /// BTC bought at 100.10, fee 2% of the units.
    #[tokio::test]
    async fn the_sweep_reruns_both_at_scaled_costs() {
        let root = std::env::temp_dir().join(format!("cost-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = DataDir::new(root.clone());
        let btc: InstrumentId = "binance:BTCUSDT".parse().unwrap();
        let eth: InstrumentId = "binance:ETHUSDT".parse().unwrap();
        data.write_instrument(&instrument(&btc, "BTC")).unwrap();
        data.write_instrument(&instrument(&eth, "ETH")).unwrap();
        let path = [
            (dec!(100), dec!(100)),
            (dec!(100), dec!(100)),
            (dec!(100), dec!(101)),
            (dec!(100), dec!(100)),
            (dec!(102), dec!(100)),
            (dec!(100), dec!(100)),
        ];
        let bars: Vec<Candle> = path
            .iter()
            .enumerate()
            .map(|(i, (o, c))| bar(&btc, i as i64, *o, *c))
            .collect();
        data.write_klines(&btc, Interval::H1, &bars).unwrap();
        let flat: Vec<Candle> = (0..6).map(|i| bar(&eth, i, dec!(100), dec!(100))).collect();
        data.write_klines(&eth, Interval::H1, &flat).unwrap();
        let params = Params::from_toml(
            "coin = \"BTCUSDT\"\nsma_period = 2\nband_pct = \"0\"\nquote_amount = \"990\"\n\
             fee = \"0.01\"\nslippage_bps = \"0\"\n",
        )
        .unwrap();
        let args = |slip: &str| -> BacktestArgs {
            let v = [
                "cli",
                "backtest",
                "--strategy",
                "sma_trend",
                "--symbol",
                "BTCUSDT",
                "--interval",
                "1h",
                "--from",
                "1970-01-01",
                "--to",
                "1970-01-02",
                "--initial-cash",
                "1000",
                "--fee",
                "0.01",
                "--slippage-bps",
                slip,
                "--history-len",
                "2",
                "--benchmark",
                "ETHUSDT",
                "--cost-sweep",
                "--data-dir",
                root.to_str().unwrap(),
            ];
            let Command::Backtest(a) = Cli::parse_from(v).command else {
                panic!("not backtest");
            };
            *a
        };
        let a = args("0");
        let sym = Symbol::new("ETHUSDT").unwrap();
        let s = run(&a, &params, &sym).await.unwrap();
        assert_eq!(
            s.verdict,
            Verdict::GoneAt {
                ahead: dec!(1.953125),
                gone: dec!(1.96875)
            },
            "{s}"
        );
        assert_eq!(s.points[0].strategy, dec!(0.0198));
        assert_eq!(s.points[0].benchmark, dec!(0));
        // ×1: strategy 990·(1.02·0.99² − 1) = −0.29502 (9.801 units sold at
        // 102 less 1%: 989.70498, plus the 10 never spent), holding −9.9.
        let one = s.points.iter().find(|p| p.scale == Decimal::ONE).unwrap();
        assert_eq!(one.strategy * dec!(1000), dec!(-0.29502));
        assert_eq!(one.benchmark * dec!(1000), dec!(-9.9));

        let mut two = args("5");
        two.cost_scale = dec!(2);
        let (r, _) = backtest_report(&two, params.clone()).await.unwrap();
        let buy = &r.trades[0].fill;
        assert_eq!(buy.price.get(), dec!(100.10));
        let units = buy.qty.get();
        assert_eq!(buy.fee, bot_core::Fee::Base(Qty::new(units * dec!(0.02))));
        let _ = std::fs::remove_dir_all(&root);
    }
}
