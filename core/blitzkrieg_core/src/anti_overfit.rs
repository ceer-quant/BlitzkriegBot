//! Six-way anti-overfitting gate (IS / OOS / Rolling OOS / Cross-Month /
//! Cross-Asset / Cross-Market + DSR & Benjamini-Hochberg FDR) and Alpha
//! Half-Life decay & retirement engine.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Input performance slices for 6-way anti-overfitting validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SixWayValidationInput {
    pub strategy_id: String,
    pub in_sample_pf: f64,
    pub oos_pf: f64,
    pub oos_sharpe: f64,
    pub oos_trades: u64,
    /// Rolling OOS window profit factors (chronological).
    pub rolling_oos_pfs: Vec<f64>,
    /// Per-month profit factors (`YYYY-MM -> PF`).
    pub monthly_pfs: BTreeMap<String, f64>,
    /// Per-asset profit factors (`BTC/ETH/SOL/XRP -> PF`).
    pub asset_pfs: BTreeMap<String, f64>,
    /// Per-market-horizon profit factors (`5m/15m/1h -> PF`).
    pub market_pfs: BTreeMap<String, f64>,
    /// Return distribution skewness & excess kurtosis (0.0 for normal).
    pub skewness: f64,
    pub kurtosis: f64,
    /// Number of candidate strategies tested in the search batch.
    pub num_trials: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SixWayGateConfig {
    pub min_oos_pf: f64,
    pub min_oos_trades: u64,
    pub min_rolling_pass_ratio: f64,
    pub min_monthly_pass_ratio: f64,
    pub min_asset_pass_ratio: f64,
    pub min_market_pass_ratio: f64,
    pub min_dsr: f64,
}

impl Default for SixWayGateConfig {
    fn default() -> Self {
        Self {
            min_oos_pf: 1.20,
            min_oos_trades: 30,
            min_rolling_pass_ratio: 0.65,
            min_monthly_pass_ratio: 0.65,
            min_asset_pass_ratio: 0.50,
            min_market_pass_ratio: 0.50,
            min_dsr: 0.90,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SixWayGateVerdict {
    pub strategy_id: String,
    pub passed: bool,
    pub dsr: f64,
    pub rolling_pass_ratio: f64,
    pub monthly_pass_ratio: f64,
    pub asset_pass_ratio: f64,
    pub market_pass_ratio: f64,
    pub failures: Vec<String>,
}

/// Standard normal CDF approximation (Abramowitz-Stegun 7.1.26).
fn norm_cdf(x: f64) -> f64 {
    if !x.is_finite() {
        return if x.is_sign_positive() { 1.0 } else { 0.0 };
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * z);
    let poly = t
        * (0.254829592
            + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let erf = sign * (1.0 - poly * (-z * z).exp());
    (0.5 * (1.0 + erf)).clamp(0.0, 1.0)
}

/// Approximate inverse standard normal CDF (Acklam's rational approximation).
fn norm_inv(p: f64) -> f64 {
    let p = p.clamp(1e-12, 1.0 - 1e-12);
    let q = p - 0.5;
    if q.abs() <= 0.425 {
        let r = 0.180625 - q * q;
        return q
            * (((((((2.509_080_928_730_122_6e3 * r + 3.343_057_558_358_813e4) * r
                + 6.726_577_092_700_87e4)
                * r
                + 4.592_195_393_154_987e4)
                * r
                + 1.373_169_376_550_946e4)
                * r
                + 1.971_590_950_306_551e3)
                * r
                + 1.331_416_678_917_844e2)
                * r
                + 3.387_132_872_796_367)
            / (((((((5.226_495_278_852_854e3 * r + 2.872_908_573_572_194e4) * r
                + 3.930_789_580_009_271e4)
                * r
                + 2.121_379_430_158_66e4)
                * r
                + 5.394_196_021_424_751e3)
                * r
                + 6.871_870_074_920_579e2)
                * r
                + 4.231_333_070_160_091e1)
                * r
                + 1.0);
    }
    let r = if q < 0.0 { p } else { 1.0 - p };
    let r = (-r.ln()).sqrt();
    let val = if r <= 5.0 {
        let r = r - 1.6;
        (((((((7.745_450_142_783_414e-4 * r + 2.272_384_498_926_918_4e-2) * r
            + 2.417_807_251_774_506e-1)
            * r
            + 1.270_458_252_452_368_4)
            * r
            + 3.647_848_324_763_204_6)
            * r
            + 5.769_497_221_460_691)
            * r
            + 4.630_337_846_156_545)
            * r
            + 1.423_437_110_749_683_5)
            / (((((((1.050_750_071_644_416_8e-9 * r + 5.475_938_084_995_345e-4) * r
                + 1.519_866_656_361_645_7e-2)
                * r
                + 1.481_039_764_274_800_7e-1)
                * r
                + 6.897_673_349_851e-1)
                * r
                + 1.676_384_830_183_803_8)
                * r
                + 2.053_191_626_637_759)
                * r
                + 1.0)
    } else {
        let r = r - 5.0;
        (((((((2.010_334_399_292_288_1e-7 * r + 2.711_555_568_743_487_6e-5) * r
            + 1.242_660_947_388_078_4e-3)
            * r
            + 2.653_218_952_657_612_3e-2)
            * r
            + 2.965_605_718_285_048_6e-1)
            * r
            + 1.784_826_539_917_291_3)
            * r
            + 5.463_784_911_164_114)
            * r
            + 6.657_904_643_501_103)
            / (((((((2.044_263_103_389_939_7e-15 * r + 1.421_511_758_316_445_8e-7) * r
                + 1.846_318_317_510_054_6e-5)
                * r
                + 7.868_691_311_456_133e-4)
                * r
                + 1.487_536_129_085_061_4e-2)
                * r
                + 1.369_298_809_227_358e-1)
                * r
                + 5.998_322_065_558_879e-1)
                * r
                + 1.0)
    };
    if q < 0.0 { -val } else { val }
}

/// Deflated Sharpe Ratio (Bailey & Lopez de Prado): probability that the
/// observed Sharpe exceeds the expected maximum Sharpe across `num_trials`.
pub fn deflated_sharpe_ratio(
    observed_sharpe: f64,
    n_samples: u64,
    skewness: f64,
    kurtosis: f64,
    num_trials: usize,
) -> f64 {
    if n_samples < 3 || !observed_sharpe.is_finite() {
        return 0.0;
    }
    let m = (num_trials.max(1)) as f64;
    let sr_star = if m <= 1.0 {
        0.0
    } else {
        let euler = std::f64::consts::EULER_GAMMA;
        let z1 = norm_inv(1.0 - 1.0 / m);
        let z2 = norm_inv(1.0 - 1.0 / (m * std::f64::consts::E));
        ((1.0 - euler) * z1 + euler * z2).max(0.0)
    };
    let denom_inner = (1.0 - skewness * observed_sharpe
        + ((kurtosis - 1.0) / 4.0) * observed_sharpe.powi(2))
    .max(1e-6);
    let z = (observed_sharpe - sr_star) * ((n_samples - 1) as f64).sqrt() / denom_inner.sqrt();
    norm_cdf(z)
}

/// Benjamini-Hochberg False Discovery Rate (FDR) control.
///
/// Given `(strategy_id, p_value)` pairs and target `alpha` (e.g. `0.05`),
/// returns the list of strategy IDs that survive multiple-testing correction.
pub fn benjamini_hochberg_fdr(p_values: &[(String, f64)], alpha: f64) -> Vec<String> {
    let m = p_values.len();
    if m == 0 || alpha <= 0.0 {
        return Vec::new();
    }
    let mut ranked: Vec<(&str, f64)> = p_values
        .iter()
        .map(|(id, p)| (id.as_str(), p.clamp(0.0, 1.0)))
        .collect();
    ranked.sort_by(|a, b| a.1.total_cmp(&b.1));

    let mut max_k = 0usize;
    for (idx, (_, p)) in ranked.iter().enumerate() {
        let rank = idx + 1;
        let threshold = (rank as f64 / m as f64) * alpha;
        if *p <= threshold {
            max_k = rank;
        }
    }
    ranked
        .into_iter()
        .take(max_k)
        .map(|(id, _)| id.to_string())
        .collect()
}

/// Evaluate a strategy against all 6 anti-overfitting dimensions.
///
/// Any strategy with `in_sample_pf <= 1.0` or `oos_pf <= 1.0` is immediately
/// rejected regardless of other metrics.
pub fn evaluate_six_way_gate(
    input: &SixWayValidationInput,
    cfg: SixWayGateConfig,
) -> SixWayGateVerdict {
    let mut failures = Vec::new();
    if input.in_sample_pf <= 1.0 {
        failures.push(format!("in_sample_pf={:.3} <= 1.0", input.in_sample_pf));
    }
    if input.oos_pf <= 1.0 {
        failures.push(format!("oos_pf={:.3} <= 1.0 (hard kill)", input.oos_pf));
    } else if input.oos_pf < cfg.min_oos_pf {
        failures.push(format!(
            "oos_pf={:.3} < min_oos_pf={:.2}",
            input.oos_pf, cfg.min_oos_pf
        ));
    }
    if input.oos_trades < cfg.min_oos_trades {
        failures.push(format!(
            "oos_trades={} < {}",
            input.oos_trades, cfg.min_oos_trades
        ));
    }

    let rolling_ratio = pass_ratio(input.rolling_oos_pfs.iter().copied());
    if input.rolling_oos_pfs.is_empty() || rolling_ratio < cfg.min_rolling_pass_ratio {
        failures.push(format!(
            "rolling_oos_pass_ratio={:.2} < {:.2}",
            rolling_ratio, cfg.min_rolling_pass_ratio
        ));
    }

    let monthly_ratio = pass_ratio(input.monthly_pfs.values().copied());
    if input.monthly_pfs.is_empty() || monthly_ratio < cfg.min_monthly_pass_ratio {
        failures.push(format!(
            "monthly_pass_ratio={:.2} < {:.2}",
            monthly_ratio, cfg.min_monthly_pass_ratio
        ));
    }

    let asset_ratio = pass_ratio(input.asset_pfs.values().copied());
    if input.asset_pfs.is_empty() || asset_ratio < cfg.min_asset_pass_ratio {
        failures.push(format!(
            "asset_pass_ratio={:.2} < {:.2}",
            asset_ratio, cfg.min_asset_pass_ratio
        ));
    }

    let market_ratio = pass_ratio(input.market_pfs.values().copied());
    if input.market_pfs.is_empty() || market_ratio < cfg.min_market_pass_ratio {
        failures.push(format!(
            "market_pass_ratio={:.2} < {:.2}",
            market_ratio, cfg.min_market_pass_ratio
        ));
    }

    let dsr = deflated_sharpe_ratio(
        input.oos_sharpe,
        input.oos_trades,
        input.skewness,
        input.kurtosis,
        input.num_trials,
    );
    if dsr < cfg.min_dsr {
        failures.push(format!("dsr={:.3} < {:.2}", dsr, cfg.min_dsr));
    }

    SixWayGateVerdict {
        strategy_id: input.strategy_id.clone(),
        passed: failures.is_empty(),
        dsr: round4(dsr),
        rolling_pass_ratio: round4(rolling_ratio),
        monthly_pass_ratio: round4(monthly_ratio),
        asset_pass_ratio: round4(asset_ratio),
        market_pass_ratio: round4(market_ratio),
        failures,
    }
}

/// Lifecycle bucket for an Alpha based on its estimated decay half-life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlphaLifespanClass {
    SevenDay,
    ThirtyDay,
    NinetyDay,
    StructuralPermanent,
    DecayedRetired,
}

/// Single time-indexed observation on a strategy's PF / EV decay curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecayPoint {
    pub day_index: f64,
    pub profit_factor: f64,
    pub ev_per_trade_usd: f64,
}

/// Output of the Alpha Half-Life Engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HalfLifeReport {
    pub strategy_id: String,
    pub lifespan_class: AlphaLifespanClass,
    /// Estimated half-life in days (`None` when non-decaying / structural).
    pub half_life_days: Option<f64>,
    pub latest_pf: f64,
    pub latest_ev_usd: f64,
    /// Hard deployment gate: `false` prohibits live capital allocation.
    pub allow_live: bool,
    pub reason: String,
}

/// Fit exponential decay to a strategy's chronological excess-PF (`PF - 1`)
/// curve to estimate its half-life and enforce automatic retirement of decayed
/// Alphas (`PF <= 1.0` or `EV <= 0.0`).
pub fn analyze_alpha_halflife(strategy_id: &str, curve: &[DecayPoint]) -> HalfLifeReport {
    let Some(last) = curve.last() else {
        return HalfLifeReport {
            strategy_id: strategy_id.to_string(),
            lifespan_class: AlphaLifespanClass::DecayedRetired,
            half_life_days: Some(0.0),
            latest_pf: 0.0,
            latest_ev_usd: 0.0,
            allow_live: false,
            reason: "no decay observations".into(),
        };
    };

    if last.profit_factor <= 1.0 || last.ev_per_trade_usd <= 0.0 {
        return HalfLifeReport {
            strategy_id: strategy_id.to_string(),
            lifespan_class: AlphaLifespanClass::DecayedRetired,
            half_life_days: Some(0.0),
            latest_pf: round4(last.profit_factor),
            latest_ev_usd: round4(last.ev_per_trade_usd),
            allow_live: false,
            reason: format!(
                "retired: latest PF={:.3}, EV={:+.4}",
                last.profit_factor, last.ev_per_trade_usd
            ),
        };
    }

    // Fit log-linear OLS on positive excess PF: ln(PF - 1) = a + b * day
    let pts: Vec<(f64, f64)> = curve
        .iter()
        .filter(|p| p.profit_factor > 1.001 && p.day_index.is_finite())
        .map(|p| (p.day_index, (p.profit_factor - 1.0).ln()))
        .collect();

    let slope = linear_slope(&pts);
    if slope >= -1e-4 {
        return HalfLifeReport {
            strategy_id: strategy_id.to_string(),
            lifespan_class: AlphaLifespanClass::StructuralPermanent,
            half_life_days: None,
            latest_pf: round4(last.profit_factor),
            latest_ev_usd: round4(last.ev_per_trade_usd),
            allow_live: true,
            reason: "non-decaying structural alpha".into(),
        };
    }

    let half_life = (2.0_f64.ln() / (-slope)).clamp(0.1, 3_650.0);
    let lifespan_class = if half_life <= 10.0 {
        AlphaLifespanClass::SevenDay
    } else if half_life <= 45.0 {
        AlphaLifespanClass::ThirtyDay
    } else if half_life <= 120.0 {
        AlphaLifespanClass::NinetyDay
    } else {
        AlphaLifespanClass::StructuralPermanent
    };

    HalfLifeReport {
        strategy_id: strategy_id.to_string(),
        lifespan_class,
        half_life_days: Some(round4(half_life)),
        latest_pf: round4(last.profit_factor),
        latest_ev_usd: round4(last.ev_per_trade_usd),
        allow_live: true,
        reason: format!("estimated half-life {:.1}d", half_life),
    }
}

fn pass_ratio<I: Iterator<Item = f64>>(iter: I) -> f64 {
    let mut total = 0usize;
    let mut passed = 0usize;
    for pf in iter {
        total += 1;
        if pf > 1.0 {
            passed += 1;
        }
    }
    if total == 0 {
        0.0
    } else {
        passed as f64 / total as f64
    }
}

fn linear_slope(pts: &[(f64, f64)]) -> f64 {
    if pts.len() < 2 {
        return 0.0;
    }
    let n = pts.len() as f64;
    let mean_x = pts.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_y = pts.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in pts {
        let dx = x - mean_x;
        num += dx * (y - mean_y);
        den += dx * dx;
    }
    if den <= 1e-12 { 0.0 } else { num / den }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn robust_input() -> SixWayValidationInput {
        SixWayValidationInput {
            strategy_id: "obi_structural".into(),
            in_sample_pf: 1.55,
            oos_pf: 1.42,
            oos_sharpe: 2.2,
            oos_trades: 180,
            rolling_oos_pfs: vec![1.25, 1.38, 1.44, 1.31],
            monthly_pfs: BTreeMap::from([
                ("2026-09".into(), 1.30),
                ("2026-10".into(), 1.45),
                ("2026-11".into(), 1.22),
            ]),
            asset_pfs: BTreeMap::from([
                ("BTC".into(), 1.35),
                ("ETH".into(), 1.28),
                ("SOL".into(), 1.18),
                ("XRP".into(), 0.96),
            ]),
            market_pfs: BTreeMap::from([("5m".into(), 1.40), ("15m".into(), 1.22)]),
            skewness: 0.0,
            kurtosis: 3.0,
            num_trials: 20,
        }
    }

    #[test]
    fn six_way_gate_passes_robust_alpha_and_hard_kills_pf_le_one() {
        let cfg = SixWayGateConfig::default();
        let ok = evaluate_six_way_gate(&robust_input(), cfg);
        assert!(ok.passed, "expected pass, failures: {:?}", ok.failures);
        assert!(ok.dsr > 0.90);

        let mut dead = robust_input();
        dead.oos_pf = 0.98;
        let bad = evaluate_six_way_gate(&dead, cfg);
        assert!(!bad.passed);
        assert!(bad.failures.iter().any(|f| f.contains("hard kill")));
    }

    #[test]
    fn benjamini_hochberg_fdr_filters_spurious_p_values() {
        let pvals = vec![
            ("s1".into(), 0.002),
            ("s2".into(), 0.015),
            ("s3".into(), 0.20),
            ("s4".into(), 0.85),
        ];
        let kept = benjamini_hochberg_fdr(&pvals, 0.05);
        assert_eq!(kept, vec!["s1".to_string(), "s2".to_string()]);
    }

    #[test]
    fn alpha_halflife_engine_classifies_7d_structural_and_retires_decayed() {
        // 7-day decaying alpha: excess PF halves every 7 days
        let decay_7d = vec![
            DecayPoint {
                day_index: 0.0,
                profit_factor: 1.80,
                ev_per_trade_usd: 0.40,
            },
            DecayPoint {
                day_index: 7.0,
                profit_factor: 1.40,
                ev_per_trade_usd: 0.20,
            },
            DecayPoint {
                day_index: 14.0,
                profit_factor: 1.20,
                ev_per_trade_usd: 0.10,
            },
        ];
        let r7 = analyze_alpha_halflife("fast_decay", &decay_7d);
        assert_eq!(r7.lifespan_class, AlphaLifespanClass::SevenDay);
        assert!(r7.allow_live);
        assert!((r7.half_life_days.unwrap() - 7.0).abs() < 0.5);

        // Decayed alpha with PF <= 1.0 must be banned from live
        let decayed = vec![
            DecayPoint {
                day_index: 0.0,
                profit_factor: 1.40,
                ev_per_trade_usd: 0.25,
            },
            DecayPoint {
                day_index: 20.0,
                profit_factor: 0.95,
                ev_per_trade_usd: -0.04,
            },
        ];
        let r_dead = analyze_alpha_halflife("dead_alpha", &decayed);
        assert_eq!(r_dead.lifespan_class, AlphaLifespanClass::DecayedRetired);
        assert!(!r_dead.allow_live);
    }
}
