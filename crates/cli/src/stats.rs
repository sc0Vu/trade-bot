//! Statistics about one backtest's result, printed after its report: how
//! much of it could be luck of the path.
//!
//! - [`Bootstrap`]: confidence ranges for total return, Sharpe and max
//!   drawdown by resampling the run's own per-step returns in blocks
//!   (stationary bootstrap, Politis & Romano, "The Stationary Bootstrap",
//!   JASA 89(428), 1994), and for the strategy-minus-benchmark difference
//!   when both ran on the same close times.
//! - [`SharpeConfidence`]: the probabilistic Sharpe ratio against zero
//!   and the minimum track record length at 95% ([`crate::dsr`]).
//! - [`Regimes`]: the run's returns split by the market it met: bull,
//!   bear or sideways by an asset's trailing return, against holding that
//!   asset over the same steps.
//!
//! **f64 on purpose**, as [`crate::dsr`]: these are statistics printed for
//! a person, never money and never an input to an order, a position or the
//! books (invariant 1 covers money). They need square roots and random
//! draws `Decimal` has no use for.

use bot_core::{Notional, Timestamp};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;
use std::fmt;

/// 365 days in ms: the report's year for annualizing Sharpe.
const YEAR_MS: f64 = 365.0 * 86_400_000.0;

/// Seed of every bootstrap: the same run prints the same ranges.
pub const SEED: u64 = 1;

/// Per-step simple returns of an equity curve, each with the time its step
/// starts; a step from equity at or below zero is skipped (no return
/// defined), as the report's Sharpe skips it.
pub fn step_returns(curve: &[(Timestamp, Notional)]) -> Vec<(Timestamp, f64)> {
    curve
        .windows(2)
        .filter(|w| w[0].1.is_positive())
        .filter_map(|w| {
            Some((
                w[0].0,
                (w[1].1.get() / w[0].1.get() - Decimal::ONE).to_f64()?,
            ))
        })
        .collect()
}

/// Steps per 365-day year of a curve over `times` (the report's Sharpe
/// annualization: steps over span). `None` without a span.
fn steps_per_year(times: &[Timestamp]) -> Option<f64> {
    let (first, last) = (times.first()?, times.last()?);
    let span = (last.as_millis() - first.as_millis()) as f64;
    (span > 0.0).then(|| (times.len() - 1) as f64 * YEAR_MS / span)
}

/// The two curves at the close times both have, and the paired step
/// returns between consecutive shared times (both equities positive at the
/// step's start), as [`backtest::Report::versus`] pairs them.
fn paired(
    a: &[(Timestamp, Notional)],
    b: &[(Timestamp, Notional)],
) -> (Vec<Timestamp>, Vec<(f64, f64)>) {
    let theirs: HashMap<Timestamp, Notional> = b.iter().copied().collect();
    let both: Vec<(Timestamp, Notional, Notional)> = a
        .iter()
        .filter_map(|(t, e)| theirs.get(t).map(|x| (*t, *e, *x)))
        .collect();
    let times = both.iter().map(|x| x.0).collect();
    let pairs = both
        .windows(2)
        .filter(|w| w[0].1.is_positive() && w[0].2.is_positive())
        .filter_map(|w| {
            Some((
                (w[1].1.get() / w[0].1.get() - Decimal::ONE).to_f64()?,
                (w[1].2.get() / w[0].2.get() - Decimal::ONE).to_f64()?,
            ))
        })
        .collect();
    (times, pairs)
}

/// SplitMix64 (Steele, Lea & Flood, "Fast Splittable Pseudorandom Number
/// Generators", OOPSLA 2014; Vigna's reference C): small, fast, and
/// statistically fine for resampling. Not for anything secret.
#[derive(Clone, Debug)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n` ≥ 1) by multiply-shift (Lemire): bias under
    /// n / 2⁶⁴, nothing at these sizes.
    fn below(&mut self, n: usize) -> usize {
        ((u128::from(self.next_u64()) * n as u128) >> 64) as usize
    }

    /// Uniform in [0, 1), 53 bits.
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Mean block length for `n` returns: ⌈√n⌉. Blocks keep runs of
/// neighbouring returns together, so volatility clusters and trends (what
/// a strategy's path is made of) survive resampling; √n is a common rule
/// of thumb (Politis & White 2004 estimate an optimal length from the
/// data, not done here). Longer blocks keep more dependence and give
/// wider ranges.
pub fn mean_block(n: usize) -> usize {
    ((n as f64).sqrt().ceil() as usize).max(1)
}

/// One stationary-bootstrap path of `n` indices: the first uniform; each
/// next one, with probability `p` = 1 / mean block, a new uniform start,
/// else the index after the last (wrapping to 0 at the end: circular).
/// Block lengths are geometric with mean 1/p.
fn resample(n: usize, p: f64, rng: &mut SplitMix64, out: &mut Vec<usize>) {
    out.clear();
    let mut i = rng.below(n);
    out.push(i);
    for _ in 1..n {
        i = if rng.unit() < p {
            rng.below(n)
        } else {
            (i + 1) % n
        };
        out.push(i);
    }
}

/// What a path of returns shows: compounded total return, annualized
/// Sharpe (`None` without dispersion or a year length) and max drawdown
/// (fraction below the running peak, which starts at the path's start, as
/// the report's starts at the initial cash).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Path {
    total: f64,
    sharpe: Option<f64>,
    drawdown: f64,
}

fn path(returns: impl Iterator<Item = f64>, per_year: Option<f64>) -> Path {
    let (mut equity, mut peak, mut drawdown) = (1.0_f64, 1.0_f64, 0.0_f64);
    // Welford's running mean and squared deviations: a constant path
    // gives exactly 0 (no rounding dust posing as dispersion).
    let (mut n, mut mean, mut m2) = (0usize, 0.0_f64, 0.0_f64);
    for r in returns {
        equity *= 1.0 + r;
        peak = peak.max(equity);
        drawdown = drawdown.max(1.0 - equity / peak);
        n += 1;
        let delta = r - mean;
        mean += delta / n as f64;
        m2 += delta * (r - mean);
    }
    let sharpe = if n >= 2 && m2 > 0.0 {
        per_year.map(|y| mean / (m2 / (n - 1) as f64).sqrt() * y.sqrt())
    } else {
        None
    };
    Path {
        total: equity - 1.0,
        sharpe,
        drawdown,
    }
}

/// A 5%–95% range of a statistic over the resamples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    pub lo: f64,
    pub hi: f64,
}

/// One statistic: its value on the run's own path and its bootstrap range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    /// On the run's own returns.
    pub point: Option<f64>,
    /// Over the resamples where it is defined; `None` if none is.
    pub range: Option<Range>,
    /// Resamples where it wasn't defined (a Sharpe of a resample without
    /// dispersion): left out of the range.
    pub undefined: usize,
}

/// The `pct`-th percentile (integer percent) of `xs` by nearest rank: the
/// ⌈pct·m/100⌉-th smallest of the m values. No interpolation: every bound
/// is a value some resample really showed.
fn percentile(sorted: &[f64], pct: usize) -> f64 {
    let k = (sorted.len() * pct).div_ceil(100).max(1);
    sorted[k - 1]
}

fn estimate(point: Option<f64>, draws: impl Iterator<Item = Option<f64>>) -> Estimate {
    let mut undefined = 0;
    let mut xs: Vec<f64> = draws
        .filter_map(|x| {
            if x.is_none() {
                undefined += 1;
            }
            x
        })
        .collect();
    xs.sort_by(f64::total_cmp);
    Estimate {
        point,
        range: (!xs.is_empty()).then(|| Range {
            lo: percentile(&xs, 5),
            hi: percentile(&xs, 95),
        }),
        undefined,
    }
}

/// Stationary block bootstrap of a run's per-step returns (module docs):
/// `resamples` paths as long as the run, each statistic recomputed per
/// path, its 5th and 95th percentiles reported. A range, not a forecast:
/// it says how much the result leans on the order its returns came in,
/// given those returns; returns the run never saw (a regime it never met)
/// are outside it.
#[derive(Clone, Debug, PartialEq)]
pub struct Bootstrap {
    pub resamples: usize,
    /// Mean block length, steps.
    pub block: usize,
    pub seed: u64,
    /// Returns resampled.
    pub steps: usize,
    pub total_return: Estimate,
    pub sharpe: Estimate,
    pub max_drawdown: Estimate,
}

impl Bootstrap {
    /// Of one equity curve. `None` under 2 returns.
    pub fn of(curve: &[(Timestamp, Notional)], resamples: usize, seed: u64) -> Option<Self> {
        let returns: Vec<f64> = step_returns(curve).into_iter().map(|r| r.1).collect();
        let times: Vec<Timestamp> = curve.iter().map(|c| c.0).collect();
        let per_year = steps_per_year(&times);
        Self::run(returns.len(), resamples, seed, |idx| match idx {
            None => path(returns.iter().copied(), per_year),
            Some(idx) => path(idx.iter().map(|&i| returns[i]), per_year),
        })
    }

    /// Of the difference strategy − benchmark (`curve` − `bench`) on the
    /// steps between close times both curves have, resampled as pairs (the
    /// same steps for both), so a common market move cancels. Max drawdown
    /// difference < 0 = the strategy's was shallower. `None` under 2
    /// paired returns.
    pub fn versus(
        curve: &[(Timestamp, Notional)],
        bench: &[(Timestamp, Notional)],
        resamples: usize,
        seed: u64,
    ) -> Option<Self> {
        let (times, pairs) = paired(curve, bench);
        let per_year = steps_per_year(&times);
        let diff = |s: Path, b: Path| Path {
            total: s.total - b.total,
            sharpe: s.sharpe.zip(b.sharpe).map(|(s, b)| s - b),
            drawdown: s.drawdown - b.drawdown,
        };
        Self::run(pairs.len(), resamples, seed, |idx| match idx {
            None => diff(
                path(pairs.iter().map(|p| p.0), per_year),
                path(pairs.iter().map(|p| p.1), per_year),
            ),
            Some(idx) => diff(
                path(idx.iter().map(|&i| pairs[i].0), per_year),
                path(idx.iter().map(|&i| pairs[i].1), per_year),
            ),
        })
    }

    /// `stat(None)` = the run's own path, `stat(Some(indices))` = a
    /// resample's.
    fn run(
        n: usize,
        resamples: usize,
        seed: u64,
        stat: impl Fn(Option<&[usize]>) -> Path,
    ) -> Option<Self> {
        if n < 2 || resamples == 0 {
            return None;
        }
        let block = mean_block(n);
        let p = 1.0 / block as f64;
        let mut rng = SplitMix64::new(seed);
        let mut idx = Vec::with_capacity(n);
        let draws: Vec<Path> = (0..resamples)
            .map(|_| {
                resample(n, p, &mut rng, &mut idx);
                stat(Some(&idx))
            })
            .collect();
        let own = stat(None);
        Some(Self {
            resamples,
            block,
            seed,
            steps: n,
            total_return: estimate(Some(own.total), draws.iter().map(|d| Some(d.total))),
            sharpe: estimate(own.sharpe, draws.iter().map(|d| d.sharpe)),
            max_drawdown: estimate(Some(own.drawdown), draws.iter().map(|d| Some(d.drawdown))),
        })
    }

    /// The method, for a label: what was resampled, how.
    pub fn method(&self) -> String {
        format!(
            "stationary block bootstrap (Politis & Romano 1994) of {} step returns, mean block {} \
             steps, {} resamples, seed {}; 5–95% = the 5th and 95th percentile resample",
            self.steps, self.block, self.resamples, self.seed
        )
    }
}

/// `+12.34%`.
pub fn signed_pct(x: f64) -> String {
    format!("{:+.2}%", x * 100.0)
}

/// `12.34%`.
pub fn pct(x: f64) -> String {
    format!("{:.2}%", x * 100.0)
}

pub fn ratio(x: f64) -> String {
    format!("{x:.2}")
}

impl Estimate {
    /// `lo to hi`, or `None` without a range.
    pub fn range_text(&self, show: fn(f64) -> String) -> Option<String> {
        self.range
            .map(|r| format!("{} to {}", show(r.lo), show(r.hi)))
    }
}

/// `value (5–95%: lo to hi)`, `n/a` parts where undefined, and how many
/// resamples were left out when some were.
pub fn interval(e: &Estimate, show: fn(f64) -> String) -> String {
    let point = e.point.map_or("n/a".into(), show);
    let range = e.range.map_or("n/a".into(), |r| {
        format!("{} to {}", show(r.lo), show(r.hi))
    });
    let left = if e.undefined > 0 && e.range.is_some() {
        format!(", {} resamples without dispersion left out", e.undefined)
    } else {
        String::new()
    };
    format!("{point} (5–95%: {range}{left})")
}

/// The interval of a return estimate (`+x%`), a Sharpe (`x.xx`), a
/// drawdown (`x%`; a difference of drawdowns signed).
impl Bootstrap {
    pub fn return_text(&self) -> String {
        interval(&self.total_return, signed_pct)
    }
    pub fn sharpe_text(&self) -> String {
        interval(&self.sharpe, ratio)
    }
    pub fn drawdown_text(&self, signed: bool) -> String {
        interval(&self.max_drawdown, if signed { signed_pct } else { pct })
    }
}

/// The bootstrap lines `backtest --bootstrap` prints: the run's, and the
/// difference to the benchmark's if one ran.
pub struct BootstrapLines<'a> {
    pub run: Option<&'a Bootstrap>,
    pub versus: Option<&'a Bootstrap>,
}

impl fmt::Display for BootstrapLines<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.run {
            None => write!(f, "bootstrap        n/a (under 2 returns)")?,
            Some(b) => {
                writeln!(f, "bootstrap        {}", b.method())?;
                writeln!(f, "  return         {}", b.return_text())?;
                writeln!(f, "  sharpe (ann.)  {}", b.sharpe_text())?;
                write!(f, "  max drawdown   {}", b.drawdown_text(false))?;
            }
        }
        if let Some(v) = self.versus {
            writeln!(
                f,
                "\nminus benchmark  paired on {} shared steps (same resampled steps for both)",
                v.steps
            )?;
            writeln!(f, "  return         {}", v.return_text())?;
            writeln!(f, "  sharpe (ann.)  {}", v.sharpe_text())?;
            write!(f, "  max drawdown   {}", v.drawdown_text(true))?;
        }
        Ok(())
    }
}

/// Confidence the MinTRL is stated at.
pub const TRL_CONFIDENCE: f64 = 0.95;

/// How sure a run's Sharpe is above zero, from its length and the shape
/// of its returns (Bailey & López de Prado 2012; per-step Sharpe, never
/// annualized: annualizing scales SR and √T alike). Assumes the returns
/// are independent draws: autocorrelated returns (a trend follower's)
/// overstate it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SharpeConfidence {
    pub moments: crate::dsr::Moments,
    /// PSR(0): probability the true per-step Sharpe is above 0.
    pub psr: Option<f64>,
    /// Returns needed for PSR(0) ≥ 95% at this Sharpe, skew and kurtosis;
    /// `None` at a Sharpe ≤ 0 (no length suffices).
    pub min_steps: Option<f64>,
    /// The same in calendar days at the run's mean step length.
    pub min_days: Option<f64>,
}

impl SharpeConfidence {
    /// Of an equity curve's per-step returns; `None` under 2 returns or
    /// without dispersion.
    pub fn of(curve: &[(Timestamp, Notional)]) -> Option<Self> {
        let returns: Vec<f64> = step_returns(curve).into_iter().map(|r| r.1).collect();
        let moments = crate::dsr::Moments::of(&returns)?;
        let min_steps = crate::dsr::min_track_record(&moments, 0.0, TRL_CONFIDENCE);
        let day_per_step = match (curve.first(), curve.last()) {
            (Some(a), Some(b)) if curve.len() > 1 => Some(
                (b.0.as_millis() - a.0.as_millis()) as f64
                    / 86_400_000.0
                    / (curve.len() - 1) as f64,
            ),
            _ => None,
        };
        Some(Self {
            moments,
            psr: crate::dsr::probabilistic_sharpe(&moments, 0.0),
            min_steps,
            min_days: min_steps.zip(day_per_step).map(|(n, d)| n * d),
        })
    }

    /// `0.9731`.
    pub fn psr_text(&self) -> String {
        self.psr.map_or("n/a".into(), |p| format!("{p:.4}"))
    }

    /// `412 steps (~412 days)`, or why there is none.
    pub fn min_track_text(&self) -> String {
        match (self.min_steps, self.min_days) {
            (Some(n), Some(d)) => format!("{:.0} steps (~{:.0} days)", n.ceil(), d.ceil()),
            (Some(n), None) => format!("{:.0} steps", n.ceil()),
            _ => "never: Sharpe not above 0".into(),
        }
    }
}

impl fmt::Display for SharpeConfidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = &self.moments;
        writeln!(
            f,
            "PSR (Sharpe > 0) {} (Bailey & López de Prado 2012: probability the true Sharpe is \
             above 0, from {} returns, skew {:.2}, kurtosis {:.2}; assumes independent returns)",
            self.psr_text(),
            m.observations,
            m.skew,
            m.kurtosis
        )?;
        write!(
            f,
            "min track record {} for {:.0}% confidence the Sharpe is above 0; the run has {}",
            self.min_track_text(),
            TRL_CONFIDENCE * 100.0,
            m.observations
        )
    }
}

/// Trailing window a regime is judged over, days.
pub const REGIME_DAYS: i64 = 200;
/// Trailing return beyond which the market is bull (above +10%) or bear
/// (below −10%); sideways between, inclusive.
pub const REGIME_BAND: Decimal = Decimal::from_parts(1, 0, 0, false, 1);

const DAY_MS: i64 = 86_400_000;

/// The market a step started in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Regime {
    Bull,
    Bear,
    Sideways,
    /// The asset has no close a whole window before the step.
    Unknown,
}

impl Regime {
    pub fn name(self) -> &'static str {
        match self {
            Regime::Bull => "bull",
            Regime::Bear => "bear",
            Regime::Sideways => "sideways",
            Regime::Unknown => "unknown",
        }
    }
}

/// One regime's share of the run and what the strategy and holding the
/// asset made in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegimeRow {
    pub regime: Regime,
    pub steps: usize,
    /// Of the run's time (step durations), in [0, 1].
    pub share: f64,
    /// The strategy's step returns in this regime, compounded (spells
    /// chained: as if only these steps had been traded).
    pub strategy: f64,
    /// The asset's price return over the same steps, compounded: holding
    /// it, no costs, no cash.
    pub hold: f64,
}

/// A run's returns by market regime ([`Regimes::of`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Regimes {
    pub asset: String,
    pub days: i64,
    pub band: Decimal,
    /// Bull, bear, sideways, unknown: those with steps.
    pub rows: Vec<RegimeRow>,
}

impl Regimes {
    /// Splits `curve`'s steps by the regime of `asset` (`closes`: its
    /// (close time, close), oldest first, history before the run
    /// included) at each step's start t₀: the newest close at or before
    /// t₀ over the newest at or before t₀ − `days` days, − 1; above `band`
    /// bull, below −`band` bear, else sideways; no close that far back →
    /// unknown. Only closes known at t₀: no lookahead. Holding's return
    /// per step = close at or before t₁ over close at or before t₀.
    pub fn of(
        curve: &[(Timestamp, Notional)],
        asset: &str,
        closes: &[(Timestamp, Decimal)],
        days: i64,
        band: Decimal,
    ) -> Self {
        let at = |t: i64| -> Option<Decimal> {
            let i = closes.partition_point(|(c, _)| c.as_millis() <= t);
            i.checked_sub(1).map(|i| closes[i].1)
        };
        let order = [
            Regime::Bull,
            Regime::Bear,
            Regime::Sideways,
            Regime::Unknown,
        ];
        // (steps, duration ms, strategy growth, hold growth) per regime.
        let mut acc = [(0usize, 0i64, 1.0f64, 1.0f64); 4];
        let mut total_ms = 0i64;
        for w in curve.windows(2) {
            let ((t0, e0), (t1, e1)) = (w[0], w[1]);
            if !e0.is_positive() {
                continue;
            }
            let (t0, t1) = (t0.as_millis(), t1.as_millis());
            let now = at(t0);
            let regime = match (now, at(t0 - days * DAY_MS)) {
                (Some(c), Some(past)) if past.is_sign_positive() && !past.is_zero() => {
                    let r = c / past - Decimal::ONE;
                    if r > band {
                        Regime::Bull
                    } else if r < -band {
                        Regime::Bear
                    } else {
                        Regime::Sideways
                    }
                }
                _ => Regime::Unknown,
            };
            let hold = match (now, at(t1)) {
                (Some(a), Some(b)) if !a.is_zero() => (b / a - Decimal::ONE).to_f64(),
                _ => Some(0.0),
            };
            let strategy = (e1.get() / e0.get() - Decimal::ONE).to_f64();
            let k = order.iter().position(|r| *r == regime).unwrap_or(3);
            let a = &mut acc[k];
            a.0 += 1;
            a.1 += t1 - t0;
            a.2 *= 1.0 + strategy.unwrap_or(0.0);
            a.3 *= 1.0 + hold.unwrap_or(0.0);
            total_ms += t1 - t0;
        }
        let rows = order
            .iter()
            .zip(acc)
            .filter(|(_, a)| a.0 > 0)
            .map(|(r, (steps, ms, s, h))| RegimeRow {
                regime: *r,
                steps,
                share: if total_ms > 0 {
                    ms as f64 / total_ms as f64
                } else {
                    0.0
                },
                strategy: s - 1.0,
                hold: h - 1.0,
            })
            .collect();
        Self {
            asset: asset.to_owned(),
            days,
            band,
            rows,
        }
    }
}

impl RegimeRow {
    /// `+80.20% vs holding +150.30%, 45.1% of the time`.
    pub fn text(&self) -> String {
        format!(
            "{} vs holding {}, {:.1}% of the time",
            signed_pct(self.strategy),
            signed_pct(self.hold),
            self.share * 100.0
        )
    }
}

impl fmt::Display for Regimes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let band = (self.band * Decimal::ONE_HUNDRED).normalize();
        write!(
            f,
            "regimes          by {}'s trailing {}-day return at each step's start (past closes \
             only): bull > +{band}%, bear < -{band}%, else sideways; returns compounded over \
             each regime's steps",
            self.asset, self.days
        )?;
        for r in &self.rows {
            write!(f, "\n  {:<9} {}", r.regime.name(), r.text())?;
            if r.regime == Regime::Unknown {
                write!(f, " (under {} days of history)", self.days)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn curve(equity: &[Decimal]) -> Vec<(Timestamp, Notional)> {
        equity
            .iter()
            .enumerate()
            .map(|(i, e)| {
                (
                    Timestamp::from_millis(i as i64 * 86_400_000),
                    Notional::new(*e),
                )
            })
            .collect()
    }

    /// The generator's published sequence from seed 0 (Vigna's
    /// splitmix64.c): 0xe220a8397b1dcdaf, 0x6e789e6aa1b965f4,
    /// 0x06c45d188009454f.
    #[test]
    fn splitmix_matches_its_reference() {
        let mut r = SplitMix64::new(0);
        assert_eq!(r.next_u64(), 0xe220_a839_7b1d_cdaf);
        assert_eq!(r.next_u64(), 0x6e78_9e6a_a1b9_65f4);
        assert_eq!(r.next_u64(), 0x06c4_5d18_8009_454f);
    }

    /// Every step +1%: every resample is the same path, so each range has
    /// zero width at the run's own value: return 1.01³⁰ − 1, drawdown 0;
    /// Sharpe undefined (no dispersion) on the run and every resample.
    #[test]
    fn constant_returns_give_zero_width_ranges() {
        let mut e = vec![dec!(100)];
        for _ in 0..30 {
            let last = *e.last().unwrap();
            e.push(last * dec!(1.01));
        }
        let b = Bootstrap::of(&curve(&e), 500, SEED).unwrap();
        let total = 1.01f64.powi(30) - 1.0;
        let r = b.total_return.range.unwrap();
        assert!((r.lo - total).abs() < 1e-12 && (r.hi - total).abs() < 1e-12);
        assert!((b.total_return.point.unwrap() - total).abs() < 1e-12);
        assert_eq!(b.max_drawdown.range, Some(Range { lo: 0.0, hi: 0.0 }));
        assert_eq!(b.sharpe.point, None);
        assert_eq!(b.sharpe.range, None);
        assert_eq!(b.sharpe.undefined, 500);
        assert_eq!(b.block, 6); // ⌈√30⌉
    }

    /// Returns +10%, −10% (equity 100 → 110 → 99). Mean block ⌈√2⌉ = 2,
    /// so p = 1/2: the first index uniform, the second a fresh uniform
    /// half the time, else the other one (wrap). Paths: (+,+) and (−,−)
    /// each 1/2·1/2·1/2 = 1/8, mixed 3/4. Totals: 1.21 − 1 = +21%,
    /// 0.81 − 1 = −19%, mixed 0.99 − 1 = −1%. Drawdowns: (+,+) 0, mixed
    /// 10% (110 → 99, or 100 → 90), (−,−) 19%. With 12.5% of the mass at
    /// each extreme the 5th / 95th percentiles are the extremes, whatever
    /// the seed. Sharpe: a mixed path has mean 0 → 0; same-sign paths
    /// have no dispersion → left out.
    #[test]
    fn a_two_point_series_has_reasoned_bounds() {
        let c = curve(&[dec!(100), dec!(110), dec!(99)]);
        for seed in [1, 2, 99] {
            let b = Bootstrap::of(&c, 2000, seed).unwrap();
            let r = b.total_return.range.unwrap();
            assert!((r.lo - -0.19).abs() < 1e-12, "{seed}: {r:?}");
            assert!((r.hi - 0.21).abs() < 1e-12, "{seed}: {r:?}");
            assert!((b.total_return.point.unwrap() - -0.01).abs() < 1e-12);
            let d = b.max_drawdown.range.unwrap();
            assert_eq!(d.lo, 0.0);
            assert!((d.hi - 0.19).abs() < 1e-12);
            assert_eq!(b.sharpe.range, Some(Range { lo: 0.0, hi: 0.0 }));
            assert_eq!(b.sharpe.point, Some(0.0));
            // Same-sign paths are 1/4 of 2000: binomial sd ≈ 19, so 500 ± 100
            // is over 5 sd — a wrong switching probability lands outside.
            assert!(
                (400..=600).contains(&b.sharpe.undefined),
                "{}",
                b.sharpe.undefined
            );
        }
        // Same seed, same ranges.
        assert_eq!(Bootstrap::of(&c, 300, 5), Bootstrap::of(&c, 300, 5));
        assert_eq!(Bootstrap::of(&curve(&[dec!(100), dec!(110)]), 10, 1), None);
    }

    /// A run against itself: every paired difference is 0 on every
    /// resample. Against a benchmark flat at 100 (shared times only: the
    /// benchmark's extra point is ignored), the difference is the run's
    /// own (benchmark total 0, drawdown 0, Sharpe undefined → the
    /// difference of Sharpes is left out).
    #[test]
    fn the_difference_to_a_benchmark_is_paired() {
        let c = curve(&[dec!(100), dec!(110), dec!(99), dec!(105)]);
        let same = Bootstrap::versus(&c, &c, 400, SEED).unwrap();
        assert_eq!(same.total_return.range, Some(Range { lo: 0.0, hi: 0.0 }));
        assert_eq!(same.max_drawdown.range, Some(Range { lo: 0.0, hi: 0.0 }));
        assert_eq!(same.steps, 3);
        let mut flat = curve(&[dec!(100); 5]);
        flat.remove(2); // time 2 missing: the run's step 1 → 3 pairs with it
        let v = Bootstrap::versus(&c, &flat, 400, SEED).unwrap();
        assert_eq!(v.steps, 2);
        // Paired steps: 100 → 110 (+10%), 110 → 105 (−4.5454…%).
        let own = 1.1 * (105.0 / 110.0) - 1.0;
        assert!((v.total_return.point.unwrap() - own).abs() < 1e-12);
        assert_eq!(v.sharpe.range, None);
        assert_eq!(v.sharpe.undefined, 400);
    }

    /// Equity 100, 101, 99.99, 101.9898, 101.9898 a day apart: returns
    /// exactly 0.01, −0.01, 0.02, 0, the `dsr::tests` hand example
    /// (PSR(0) 0.7463067, MinTRL 19.469843 returns); 4 steps over 4 days =
    /// 1 day a step, so 19.47 days, shown rounded up (20). A falling run
    /// has no MinTRL and PSR under ½.
    #[test]
    fn sharpe_confidence_from_a_curve() {
        let c = curve(&[
            dec!(100),
            dec!(101),
            dec!(99.99),
            dec!(101.9898),
            dec!(101.9898),
        ]);
        let s = SharpeConfidence::of(&c).unwrap();
        assert!((s.min_steps.unwrap() - 19.469_843_3).abs() < 1e-6);
        assert!((s.min_days.unwrap() - 19.469_843_3).abs() < 1e-6);
        assert!((s.psr.unwrap() - 0.746_306_7).abs() < 5e-8);
        assert_eq!(s.min_track_text(), "20 steps (~20 days)");
        assert_eq!(s.psr_text(), "0.7463");
        let down =
            SharpeConfidence::of(&curve(&[dec!(100), dec!(99), dec!(97), dec!(96)])).unwrap();
        assert_eq!(down.min_steps, None);
        assert!(down.psr.unwrap() < 0.5);
        assert_eq!(down.min_track_text(), "never: Sharpe not above 0");
        assert_eq!(SharpeConfidence::of(&curve(&[dec!(100), dec!(101)])), None);
    }

    /// Daily closes 100, 100, 100, 120, 130, 110, 90, 90 (days 0–7),
    /// window 2 days, band 10%. Regime at step i's start = close i / close
    /// i−2 − 1: days 0, 1 unknown; 2: 0% sideways; 3: +20% bull; 4: +30%
    /// bull; 5: 110/120 − 1 = −8.3% sideways; 6: 90/130 − 1 = −30.8% bear.
    /// Strategy equity 1000, 1000, 1010, 1010, 1111, 1111, 999.9, 1099.89:
    /// step returns 0, +1%, 0, +10%, 0, −10%, +10%. Per regime:
    /// unknown (steps 0, 1) +1% vs holding 0; sideways (2, 5) −10% vs
    /// 1.2·(90/110) − 1 = −1.8182%; bull (3, 4) +10% vs (130/120)·(110/130)
    /// − 1 = −8.3333%; bear (6) +10% vs 0. Shares 2/7, 2/7, 2/7, 1/7.
    #[test]
    fn regimes_split_a_hand_built_path() {
        let day = |i: i64| Timestamp::from_millis(i * DAY_MS);
        let closes: Vec<(Timestamp, Decimal)> = [100, 100, 100, 120, 130, 110, 90, 90]
            .iter()
            .enumerate()
            .map(|(i, c)| (day(i as i64), Decimal::from(*c)))
            .collect();
        let c = curve(&[
            dec!(1000),
            dec!(1000),
            dec!(1010),
            dec!(1010),
            dec!(1111),
            dec!(1111),
            dec!(999.9),
            dec!(1099.89),
        ]);
        let r = Regimes::of(&c, "BTCUSDT", &closes, 2, dec!(0.1));
        let got: Vec<(Regime, usize, f64, f64, f64)> = r
            .rows
            .iter()
            .map(|x| (x.regime, x.steps, x.share, x.strategy, x.hold))
            .collect();
        let want = [
            (Regime::Bull, 2, 2.0 / 7.0, 0.1, 110.0 / 120.0 - 1.0),
            (Regime::Bear, 1, 1.0 / 7.0, 0.1, 0.0),
            (
                Regime::Sideways,
                2,
                2.0 / 7.0,
                -0.1,
                1.2 * 90.0 / 110.0 - 1.0,
            ),
            (Regime::Unknown, 2, 2.0 / 7.0, 0.01, 0.0),
        ];
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            assert_eq!((g.0, g.1), (w.0, w.1));
            for (a, b) in [(g.2, w.2), (g.3, w.3), (g.4, w.4)] {
                assert!((a - b).abs() < 1e-12, "{g:?} vs {w:?}");
            }
        }
        assert_eq!(
            r.rows[0].text(),
            "+10.00% vs holding -8.33%, 28.6% of the time"
        );
        // A close at exactly t₀ − window counts (day 2 sees day 0): with a
        // 3-day window day 2 is unknown, day 3 is 120/100 → bull.
        let r3 = Regimes::of(&c, "BTCUSDT", &closes, 3, dec!(0.1));
        let unknown = r3
            .rows
            .iter()
            .find(|x| x.regime == Regime::Unknown)
            .unwrap();
        assert_eq!(unknown.steps, 3);
        // Day 5: 110/100 − 1 = exactly +10%, not above the band: sideways.
        let side = r3
            .rows
            .iter()
            .find(|x| x.regime == Regime::Sideways)
            .unwrap();
        assert_eq!(side.steps, 1);
        assert!((side.hold - (90.0 / 110.0 - 1.0)).abs() < 1e-12);
    }

    #[test]
    fn nearest_rank_percentiles() {
        let xs: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(percentile(&xs, 5), 1.0); // ⌈1⌉
        assert_eq!(percentile(&xs, 95), 19.0); // ⌈19⌉
        assert_eq!(percentile(&[7.0], 5), 7.0);
        assert_eq!(percentile(&[7.0], 95), 7.0);
        let e = Estimate {
            point: Some(0.1),
            range: Some(Range { lo: -0.05, hi: 0.2 }),
            undefined: 0,
        };
        assert_eq!(
            interval(&e, signed_pct),
            "+10.00% (5–95%: -5.00% to +20.00%)"
        );
    }
}
