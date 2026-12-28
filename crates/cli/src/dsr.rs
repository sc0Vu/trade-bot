//! Deflated Sharpe ratio (Bailey & López de Prado, "The Deflated Sharpe
//! Ratio: Correcting for Selection Bias, Backtest Overfitting and
//! Non-Normality", Journal of Portfolio Management 40(5), 2014,
//! <https://papers.ssrn.com/abstract=2460551>).
//!
//! The best of N backtests has a positive Sharpe even when every one of
//! them is noise. The DSR is the probability that the chosen run's true
//! Sharpe beats the Sharpe the best of N skill-less trials would show by
//! luck alone:
//!
//! - expected maximum (paper eq. 1): SR₀ = √V · ((1 − γ) Φ⁻¹(1 − 1/N) +
//!   γ Φ⁻¹(1 − 1/(N·e))), γ = Euler–Mascheroni, V = variance of the
//!   trials' Sharpe estimates;
//! - DSR (eq. 2): Φ((SR − SR₀) √(T − 1) / √(1 − γ₃ SR + (γ₄ − 1)/4 · SR²)),
//!   T = return observations, γ₃ skewness, γ₄ kurtosis (Pearson: 3 for a
//!   normal distribution, not excess) of the chosen run's returns.
//!
//! The same root gives the probabilistic Sharpe ratio PSR(SR*) against a
//! fixed threshold and the minimum track record length (Bailey & López de
//! Prado, "The Sharpe Ratio Efficient Frontier", Journal of Risk 15(2),
//! 2012), which `backtest` prints for every run ([`crate::stats`]).
//!
//! Every Sharpe here is per observation (per bar), never annualized.
//!
//! **f64 on purpose.** This is a statistic about a sweep, not money: it is
//! printed for a person and never feeds an order, a position or the books
//! (invariant 1 covers money). It needs Φ, Φ⁻¹, ln and exp, which
//! `Decimal` would only approximate anyway. Keep it out of any order path.

/// Euler–Mascheroni constant.
const EULER_GAMMA: f64 = std::f64::consts::EULER_GAMMA;

/// Standard normal cumulative distribution Φ(x). Hart's double-precision
/// algorithm as given by G. West, "Better approximations to cumulative
/// normal functions" (Wilmott, 2005), figure 2: absolute error ~1e-15.
pub fn normal_cdf(x: f64) -> f64 {
    let z = x.abs();
    let tail = if z > 37.0 {
        0.0
    } else {
        let e = (-z * z / 2.0).exp();
        if z < 7.071_067_811_865_47 {
            let num = [
                3.526_249_659_989_11e-2,
                0.700_383_064_443_688,
                6.373_962_203_531_65,
                33.912_866_078_383,
                112.079_291_497_871,
                221.213_596_169_931,
                220.206_867_912_376,
            ]
            .iter()
            .fold(0.0, |b, c| b * z + c);
            let den = [
                8.838_834_764_831_84e-2,
                1.755_667_163_182_64,
                16.064_177_579_207,
                86.780_732_202_946_1,
                296.564_248_779_674,
                637.333_633_378_831,
                793.826_512_519_948,
                440.413_735_824_752,
            ]
            .iter()
            .fold(0.0, |b, c| b * z + c);
            e * num / den
        } else {
            let b = z + 0.65;
            let b = z + 4.0 / b;
            let b = z + 3.0 / b;
            let b = z + 2.0 / b;
            let b = z + 1.0 / b;
            e / b / 2.506_628_274_631
        }
    };
    if x > 0.0 { 1.0 - tail } else { tail }
}

/// Inverse standard normal Φ⁻¹(p) for p in (0, 1): P. J. Acklam's rational
/// approximation (relative error 1.15e-9), then one Halley step against
/// [`normal_cdf`], which brings it to near machine precision. `None`
/// outside (0, 1).
pub fn normal_inv(p: f64) -> Option<f64> {
    if !(p > 0.0 && p < 1.0) {
        return None;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    const LOW: f64 = 0.02425;
    let poly = |cs: &[f64], x: f64| cs.iter().fold(0.0, |acc, c| acc * x + c);
    let tail = |q: f64| poly(&C, q) / (poly(&D, q) * q + 1.0);
    let x = if p < LOW {
        tail((-2.0 * p.ln()).sqrt())
    } else if p <= 1.0 - LOW {
        let q = p - 0.5;
        let r = q * q;
        poly(&A, r) * q / (poly(&B, r) * r + 1.0)
    } else {
        -tail((-2.0 * (1.0 - p).ln()).sqrt())
    };
    // Halley refinement.
    let e = normal_cdf(x) - p;
    let u = e * (2.0 * std::f64::consts::PI).sqrt() * (x * x / 2.0).exp();
    Some(x - u / (1.0 + x * u / 2.0))
}

/// Shape of one run's per-bar returns, what the DSR needs of the chosen
/// run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moments {
    /// Mean over the sample standard deviation (n − 1): the report's
    /// Sharpe before annualizing.
    pub sharpe: f64,
    /// Third central moment over σ³ (population moments, divided by n).
    pub skew: f64,
    /// Fourth central moment over σ⁴ (population, Pearson: normal = 3).
    pub kurtosis: f64,
    /// Returns observed (T).
    pub observations: usize,
}

impl Moments {
    /// `None` with fewer than two returns or no dispersion.
    pub fn of(returns: &[f64]) -> Option<Self> {
        let n = returns.len();
        if n < 2 {
            return None;
        }
        let nf = n as f64;
        let mean = returns.iter().sum::<f64>() / nf;
        let central = |k: i32| returns.iter().map(|r| (r - mean).powi(k)).sum::<f64>() / nf;
        let (m2, m3, m4) = (central(2), central(3), central(4));
        if m2 <= 0.0 {
            return None;
        }
        let sample_sd = (m2 * nf / (nf - 1.0)).sqrt();
        Some(Self {
            sharpe: mean / sample_sd,
            skew: m3 / m2.powf(1.5),
            kurtosis: m4 / (m2 * m2),
            observations: n,
        })
    }
}

/// Expected maximum Sharpe of `trials` independent skill-less trials whose
/// Sharpe estimates have variance `variance` (paper eq. 1). `None` under 2
/// trials (Φ⁻¹(0) is −∞: one trial has no selection to correct for) or a
/// negative variance.
pub fn expected_max_sharpe(variance: f64, trials: usize) -> Option<f64> {
    if trials < 2 || variance < 0.0 {
        return None;
    }
    let n = trials as f64;
    let a = normal_inv(1.0 - 1.0 / n)?;
    let b = normal_inv(1.0 - 1.0 / (n * std::f64::consts::E))?;
    Some(variance.sqrt() * ((1.0 - EULER_GAMMA) * a + EULER_GAMMA * b))
}

/// Probability the chosen run's true Sharpe exceeds `threshold` (paper's
/// PSR, eq. 2 with SR₀ = threshold). `None` with under 2 observations or
/// a non-positive variance term (only reachable with impossible moments:
/// kurtosis ≥ 1 + skew² keeps it ≥ 0).
pub fn probabilistic_sharpe(m: &Moments, threshold: f64) -> Option<f64> {
    if m.observations < 2 {
        return None;
    }
    let sr = m.sharpe;
    let var = 1.0 - m.skew * sr + (m.kurtosis - 1.0) / 4.0 * sr * sr;
    if var <= 0.0 {
        return None;
    }
    let t = m.observations as f64;
    Some(normal_cdf((sr - threshold) * (t - 1.0).sqrt() / var.sqrt()))
}

/// Minimum track record length (Bailey & López de Prado, "The Sharpe Ratio
/// Efficient Frontier", Journal of Risk 15(2), 2012): the number of
/// returns, at `m`'s Sharpe, skew and kurtosis, needed before PSR(`threshold`)
/// reaches `confidence`: 1 + (1 − γ₃·SR + (γ₄ − 1)/4·SR²)·(Φ⁻¹(confidence) /
/// (SR − threshold))². PSR is increasing in T, so a run longer than this
/// has PSR above `confidence`. `None` when SR ≤ `threshold` (no length
/// suffices), `confidence` is outside (0, 1), or the variance term isn't
/// positive.
pub fn min_track_record(m: &Moments, threshold: f64, confidence: f64) -> Option<f64> {
    let sr = m.sharpe;
    if sr <= threshold {
        return None;
    }
    let var = 1.0 - m.skew * sr + (m.kurtosis - 1.0) / 4.0 * sr * sr;
    if var <= 0.0 {
        return None;
    }
    let z = normal_inv(confidence)?;
    Some(1.0 + var * (z / (sr - threshold)).powi(2))
}

/// Deflated Sharpe ratio of the chosen run `m` after `trials` trials whose
/// per-bar Sharpe estimates had variance `variance`.
pub fn deflated_sharpe(m: &Moments, variance: f64, trials: usize) -> Option<f64> {
    probabilistic_sharpe(m, expected_max_sharpe(variance, trials)?)
}

/// Sample variance (n − 1) of `xs`; `None` under 2 values.
pub fn sample_variance(xs: &[f64]) -> Option<f64> {
    let n = xs.len();
    if n < 2 {
        return None;
    }
    let mean = xs.iter().sum::<f64>() / n as f64;
    Some(xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n as f64 - 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    /// Published table values: Φ(0) = 0.5, Φ(1.96) = 0.9750021048517795,
    /// Φ(−1) = 0.15865525393145705, Φ(3) = 0.9986501019683699,
    /// Φ(−8) = 6.22096057427182e-16 (far tail, second branch: relative
    /// error ~1e-8 there, absolute ~1e-23).
    #[test]
    fn normal_cdf_matches_tables() {
        assert_eq!(normal_cdf(0.0), 0.5);
        assert!(close(normal_cdf(1.96), 0.975_002_104_851_779_5, 1e-14));
        assert!(close(normal_cdf(-1.0), 0.158_655_253_931_457_05, 1e-14));
        assert!(close(normal_cdf(3.0), 0.998_650_101_968_369_9, 1e-14));
        assert!(close(
            normal_cdf(-8.0) / 6.220_960_574_271_82e-16,
            1.0,
            1e-7
        ));
        assert_eq!(normal_cdf(40.0), 1.0);
    }

    /// Φ⁻¹(0.975) = 1.959963984540054, Φ⁻¹(0.5) = 0, Φ⁻¹(0.01) =
    /// −2.326347874040841 (lower branch), Φ⁻¹(0.999) = 3.090232306167813
    /// (upper branch); and it inverts Φ.
    #[test]
    fn normal_inv_matches_tables() {
        assert!(close(
            normal_inv(0.975).unwrap(),
            1.959_963_984_540_054,
            1e-12
        ));
        assert!(close(normal_inv(0.5).unwrap(), 0.0, 1e-15));
        assert!(close(
            normal_inv(0.01).unwrap(),
            -2.326_347_874_040_841,
            1e-12
        ));
        assert!(close(
            normal_inv(0.999).unwrap(),
            3.090_232_306_167_813,
            1e-11
        ));
        for p in [1e-10, 0.001, 0.2, 0.7, 0.99, 1.0 - 1e-9] {
            let x = normal_inv(p).unwrap();
            assert!(close(normal_cdf(x) / p, 1.0, 1e-9), "{p}");
        }
        assert_eq!(normal_inv(0.0), None);
        assert_eq!(normal_inv(1.0), None);
        assert_eq!(normal_inv(f64::NAN), None);
    }

    /// The paper's numerical example: N = 100 trials, V = 1/2 annualized,
    /// T = 1250 daily returns (250 a year), skew −3, kurtosis 10, chosen
    /// SR 2.5 annualized. Per day: SR = 2.5/√250, V = 0.5/250. The paper
    /// gives SR₀ ≈ 0.1132 per day and DSR ≈ 0.9004; with N = 46,
    /// DSR ≈ 0.9505; with normal returns (0, 3) the 0.95 line is crossed
    /// at N = 88.
    #[test]
    fn the_papers_example() {
        let m = Moments {
            sharpe: 2.5 / 250f64.sqrt(),
            skew: -3.0,
            kurtosis: 10.0,
            observations: 1250,
        };
        let v = 0.5 / 250.0;
        assert!(close(expected_max_sharpe(v, 100).unwrap(), 0.1132, 5e-5));
        assert!(close(deflated_sharpe(&m, v, 100).unwrap(), 0.9004, 5e-5));
        assert!(close(deflated_sharpe(&m, v, 46).unwrap(), 0.9505, 5e-5));
        let normal = Moments {
            skew: 0.0,
            kurtosis: 3.0,
            ..m
        };
        assert!(deflated_sharpe(&normal, v, 88).unwrap() > 0.95);
        assert!(deflated_sharpe(&normal, v, 89).unwrap() < 0.95);
        assert_eq!(deflated_sharpe(&m, v, 1), None);
    }

    /// Returns 0.01, −0.01, 0.02, 0: mean 0.005, deviations ±0.005,
    /// ±0.015. Σd² = 0.0005 → sample sd √(0.0005/3), Sharpe 0.005 /
    /// 0.0129099… = √0.15 = 0.3872983…; Σd³ = 0 → skew 0; m₂ = 0.000125,
    /// m₄ = (2·0.005⁴ + 2·0.015⁴)/4 = 2.5625e-8 → kurtosis 1.64.
    /// With 3 trials of variance 0.01: Φ⁻¹(2/3) = 0.4307273,
    /// Φ⁻¹(1 − 1/(3e)) = Φ⁻¹(0.8773703) = 1.1619569 (tables; Python
    /// statistics.NormalDist), SR₀ = 0.1·(0.4227843·0.4307273 +
    /// 0.5772157·1.1619569) = 0.08528045; PSR term √(1 + 0.64/4·0.15) =
    /// √1.024; DSR = Φ((0.3872983 − 0.0852804)·√3 / √1.024) = Φ(0.5169438)
    /// = 0.69740 (5 dp).
    /// PSR and MinTRL on the hand example below (SR = √0.15, skew 0,
    /// kurtosis 1.64, T = 4; variance term 1 + 0.64/4·0.15 = 1.024):
    /// PSR(0) = Φ(√0.15·√3/√1.024) = Φ(0.6629…) = 0.7463067 and
    /// PSR(0.1) = Φ((√0.15 − 0.1)·√3/√1.024) = 0.6885517 (Python
    /// statistics.NormalDist); MinTRL(0, 95%) = 1 + 1.024·(1.6448536 /
    /// 0.3872983)² = 19.469843, MinTRL(0.1) = 34.565124. At exactly that
    /// many returns PSR is the confidence (the formula is PSR solved for T).
    #[test]
    fn psr_and_min_track_record_by_hand() {
        let m = Moments::of(&[0.01, -0.01, 0.02, 0.0]).unwrap();
        assert!(close(
            probabilistic_sharpe(&m, 0.0).unwrap(),
            0.746_306_7,
            5e-8
        ));
        assert!(close(
            probabilistic_sharpe(&m, 0.1).unwrap(),
            0.688_551_7,
            5e-8
        ));
        let n = min_track_record(&m, 0.0, 0.95).unwrap();
        assert!(close(n, 19.469_843_3, 1e-6));
        assert!(close(
            min_track_record(&m, 0.1, 0.95).unwrap(),
            34.565_123_8,
            1e-6
        ));
        // T is a count, but PSR is smooth in it: at T = MinTRL it is 95%.
        let psr = normal_cdf(m.sharpe * (n - 1.0).sqrt() / 1.024f64.sqrt());
        assert!(close(psr, 0.95, 1e-12));
        assert_eq!(min_track_record(&m, 0.4, 0.95), None); // SR ≤ threshold
        assert_eq!(min_track_record(&m, 0.0, 1.0), None);
    }

    #[test]
    fn a_worked_example_by_hand() {
        let m = Moments::of(&[0.01, -0.01, 0.02, 0.0]).unwrap();
        assert!(close(m.sharpe, 0.15f64.sqrt(), 1e-12));
        assert!(close(m.skew, 0.0, 1e-9));
        assert!(close(m.kurtosis, 1.64, 1e-9));
        assert_eq!(m.observations, 4);
        assert!(close(
            expected_max_sharpe(0.01, 3).unwrap(),
            0.085_280_45,
            1e-7
        ));
        assert!(close(deflated_sharpe(&m, 0.01, 3).unwrap(), 0.697_40, 5e-6));
        assert_eq!(Moments::of(&[0.01]), None);
        assert_eq!(Moments::of(&[0.01, 0.01]), None);
        assert_eq!(sample_variance(&[1.0, 2.0, 3.0]), Some(1.0));
        assert_eq!(sample_variance(&[1.0]), None);
    }
}
