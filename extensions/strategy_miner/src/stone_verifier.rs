//! Authoritative Stone backtest verifier (`blitzkrieg-core --engine --backtest`).
//!
//! Runs candidate strategies in parallel batches against the real historical corpus,
//! parses Stone's JSON report, enforces strict `+EV` acceptance thresholds, and
//! prunes any candidate that fails verification.

use crate::genome::ExecutionMode;
use crate::screener::ExecutionFrictionCalibration;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use tokio::process::Command;

fn default_min_t_stat() -> f64 {
    1.96
}

fn default_fdr_q() -> f64 {
    0.05
}

fn default_min_dsr() -> f64 {
    0.95
}

fn default_max_oos_corr() -> f64 {
    0.75
}

fn default_max_condition_overlap() -> f64 {
    0.85
}

/// Acceptance criteria for promoting a mined strategy from candidate to verified `+EV`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptanceGate {
    pub min_trades: usize,
    pub min_net_pnl_usd: f64,
    pub min_ev_per_trade_usd: f64,
    pub min_profit_factor: f64,
    pub max_drawdown_usd: f64,
    /// Minimum per-trade PnL t-statistic (`mean / (std / sqrt(N))`); 1.96 = 95% two-sided CI.
    #[serde(default = "default_min_t_stat")]
    pub min_t_stat: f64,
    /// Maximum Benjamini-Hochberg False Discovery Rate (`q <= 0.05`) and Holm-Bonferroni
    /// family-wise error level across cumulative search trials.
    #[serde(default = "default_fdr_q")]
    pub fdr_q: f64,
    /// Minimum Deflated Sharpe Ratio probability (Bailey & Lopez de Prado, 2014)
    /// accounting for cumulative trials `M` and return skewness/kurtosis (`0.95`).
    #[serde(default = "default_min_dsr")]
    pub min_dsr: f64,
    /// Maximum Pearson correlation of condition-aligned OOS PnL against a higher-ranked
    /// surviving winner (`<= 0.0` disables correlation deduplication).
    #[serde(default = "default_max_oos_corr")]
    pub max_oos_corr: f64,
    /// Maximum Jaccard overlap of traded `conditionId`s with same-sign agreement
    /// against a higher-ranked winner (catches zero-variance clones; `<= 0.0` disables).
    #[serde(default = "default_max_condition_overlap")]
    pub max_condition_overlap: f64,
}

impl Default for AcceptanceGate {
    fn default() -> Self {
        Self {
            min_trades: 30,
            min_net_pnl_usd: 0.01,
            min_ev_per_trade_usd: 0.005,
            min_profit_factor: 1.05,
            max_drawdown_usd: 50.0,
            min_t_stat: default_min_t_stat(),
            fdr_q: default_fdr_q(),
            min_dsr: default_min_dsr(),
            max_oos_corr: default_max_oos_corr(),
            max_condition_overlap: default_max_condition_overlap(),
        }
    }
}

/// Verified per-strategy metrics parsed verbatim from Stone's `--backtest-report` JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoneMetrics {
    pub strategy: String,
    pub closed_trades: usize,
    pub wins: usize,
    pub losses: usize,
    pub win_rate_pct: f64,
    pub net_pnl_usd: f64,
    pub ev_per_trade_usd: f64,
    pub profit_factor: f64,
    pub max_drawdown_usd: f64,
    #[serde(default)]
    pub t_stat: f64,
    /// Per-trade Sharpe ratio (`mean / std`) computed from Stone trade PnLs.
    #[serde(default)]
    pub sharpe_per_trade: f64,
    /// Sample skewness of per-trade PnLs (used by Deflated Sharpe Ratio).
    #[serde(default)]
    pub pnl_skewness: f64,
    /// Sample kurtosis of per-trade PnLs (normal = 3.0; used by Deflated Sharpe Ratio).
    #[serde(default)]
    pub pnl_kurtosis: f64,
    /// Deflated Sharpe Ratio probability in `[0, 1]` after correcting for cumulative trials.
    #[serde(default)]
    pub dsr_prob: f64,
    /// Benjamini-Hochberg FDR-adjusted q-value across evaluated hypotheses.
    #[serde(default)]
    pub bh_fdr_q: f64,
    /// Maximum condition-aligned OOS PnL correlation against higher-ranked accepted winners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_peer_corr: Option<f64>,
    /// Maximum traded-condition Jaccard overlap against higher-ranked accepted winners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_peer_overlap: Option<f64>,
    /// Unadjusted Stone OOS net PnL before live execution-friction calibration.
    #[serde(default)]
    pub raw_net_pnl_usd: f64,
    /// Live-calibrated execution friction (price units/share) deducted per trade.
    #[serde(default)]
    pub applied_friction_per_share: f64,
    pub fees_usd: f64,
    pub orders_rejected: usize,
    pub passed_gate: bool,
    pub reject_reason: Option<String>,
    /// In-memory per-`conditionId` realized OOS PnL map for cross-candidate deduplication.
    #[serde(skip)]
    pub oos_condition_pnl: BTreeMap<String, f64>,
    /// In-memory per-trade Stone OOS lines for live execution-friction stress testing.
    #[serde(skip)]
    pub oos_trade_lines: Vec<StoneTradeLine>,
}

/// Minimal per-trade Stone OOS record retained in memory for friction calibration.
#[derive(Debug, Clone)]
pub struct StoneTradeLine {
    pub condition_id: String,
    pub net_pnl_usd: f64,
    pub shares: f64,
}

fn parse_json_f64(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

/// Parse one Stone `--backtest-report` JSON file into per-strategy `StoneMetrics`.
pub fn parse_stone_report(report_path: &Path, gate: &AcceptanceGate) -> Result<Vec<StoneMetrics>> {
    let raw = fs::read_to_string(report_path)
        .with_context(|| format!("read stone report {}", report_path.display()))?;
    let v: Value = serde_json::from_str(&raw)?;

    let mut tl_by_s: HashMap<String, Vec<f64>> = HashMap::new();
    let mut trade_lines_by_s: HashMap<String, Vec<StoneTradeLine>> = HashMap::new();
    let mut cond_pnl_by_s: HashMap<String, BTreeMap<String, f64>> = HashMap::new();
    if let Some(lines) = v.get("tradeLines").and_then(|x| x.as_array()) {
        for t in lines {
            if let (Some(s), Some(pnl)) = (
                t.get("strategy").and_then(|x| x.as_str()),
                parse_json_f64(t.get("netPnlUsd")),
            ) {
                let entry_px = parse_json_f64(t.get("entryPrice")).unwrap_or(0.0);
                let pnl_pct = parse_json_f64(t.get("netPnlPct")).unwrap_or(0.0);
                let est_shares = if entry_px > 1e-6 && pnl_pct.abs() > 1e-6 {
                    let cost_basis = (pnl / (pnl_pct / 100.0)).abs();
                    (cost_basis / entry_px).clamp(1.0, 10_000.0)
                } else {
                    10.0
                };
                let cid = t
                    .get("conditionId")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                tl_by_s.entry(s.to_string()).or_default().push(pnl);
                trade_lines_by_s
                    .entry(s.to_string())
                    .or_default()
                    .push(StoneTradeLine {
                        condition_id: cid.clone(),
                        net_pnl_usd: pnl,
                        shares: est_shares,
                    });
                if !cid.is_empty() {
                    *cond_pnl_by_s
                        .entry(s.to_string())
                        .or_default()
                        .entry(cid)
                        .or_insert(0.0) += pnl;
                }
            }
        }
    }

    let mut out = Vec::new();
    if let Some(strats) = v.get("strategies").and_then(|x| x.as_array()) {
        for s in strats {
            if !s.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false) {
                continue;
            }
            let name = s
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let closed = s.get("closedTrades").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let wins = s.get("wins").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let losses = s.get("losses").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            let net = s.get("netPnlUsd").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let fees = s.get("feesUsd").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let rej = s
                .get("ordersRejected")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize;
            let wr = if closed > 0 {
                wins as f64 / closed as f64 * 100.0
            } else {
                0.0
            };
            let ev = if closed > 0 { net / closed as f64 } else { 0.0 };

            let pnls = tl_by_s.get(&name).map(|v| v.as_slice()).unwrap_or(&[]);
            let gp: f64 = pnls.iter().copied().filter(|x| *x > 0.0).sum();
            let gl: f64 = pnls
                .iter()
                .copied()
                .filter(|x| *x < 0.0)
                .map(f64::abs)
                .sum();
            let pf = if gl > 0.0 {
                gp / gl
            } else if gp > 0.0 {
                99.0
            } else {
                0.0
            };
            let mut eq = 0.0f64;
            let mut peak = 0.0f64;
            let mut dd = 0.0f64;
            for &x in pnls {
                eq += x;
                if eq > peak {
                    peak = eq;
                }
                if peak - eq > dd {
                    dd = peak - eq;
                }
            }

            let (t_stat, sharpe_per_trade, pnl_skewness, pnl_kurtosis) = if pnls.len() >= 2 {
                let n = pnls.len() as f64;
                let mean = pnls.iter().sum::<f64>() / n;
                let var = pnls.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
                let std = var.sqrt();
                if std > 1e-12 {
                    let sr = mean / std;
                    let m3 = pnls.iter().map(|x| ((x - mean) / std).powi(3)).sum::<f64>() / n;
                    let m4 = pnls.iter().map(|x| ((x - mean) / std).powi(4)).sum::<f64>() / n;
                    (sr * n.sqrt(), sr, m3, m4)
                } else if mean > 0.0 {
                    (99.0, 99.0 / n.sqrt(), 0.0, 3.0)
                } else {
                    (0.0, 0.0, 0.0, 3.0)
                }
            } else {
                (0.0, 0.0, 0.0, 3.0)
            };

            let reject_reason = if closed < gate.min_trades {
                Some(format!("trades {closed} < min {}", gate.min_trades))
            } else if net < gate.min_net_pnl_usd {
                Some(format!(
                    "net_pnl {net:+.3} < min {:.3}",
                    gate.min_net_pnl_usd
                ))
            } else if ev < gate.min_ev_per_trade_usd {
                Some(format!(
                    "ev {ev:+.4} < min {:.4}",
                    gate.min_ev_per_trade_usd
                ))
            } else if pf < gate.min_profit_factor {
                Some(format!("pf {pf:.2} < min {:.2}", gate.min_profit_factor))
            } else if dd > gate.max_drawdown_usd {
                Some(format!("max_dd {dd:.3} > max {:.3}", gate.max_drawdown_usd))
            } else if gate.min_t_stat > 0.0 && t_stat < gate.min_t_stat {
                Some(format!("t_stat {t_stat:.2} < min {:.2}", gate.min_t_stat))
            } else {
                None
            };

            let oos_condition_pnl = cond_pnl_by_s.remove(&name).unwrap_or_default();
            let oos_trade_lines = trade_lines_by_s.remove(&name).unwrap_or_default();
            out.push(StoneMetrics {
                strategy: name,
                closed_trades: closed,
                wins,
                losses,
                win_rate_pct: wr,
                net_pnl_usd: net,
                ev_per_trade_usd: ev,
                profit_factor: pf,
                max_drawdown_usd: dd,
                t_stat,
                sharpe_per_trade,
                pnl_skewness,
                pnl_kurtosis,
                dsr_prob: deflated_sharpe_probability(
                    sharpe_per_trade,
                    closed,
                    pnl_skewness,
                    pnl_kurtosis,
                    1,
                    0.0,
                ),
                bh_fdr_q: if t_stat > 0.0 {
                    two_sided_p_value_from_t(t_stat)
                } else {
                    1.0
                },
                max_peer_corr: None,
                max_peer_overlap: None,
                raw_net_pnl_usd: net,
                applied_friction_per_share: 0.0,
                fees_usd: fees,
                orders_rejected: rej,
                passed_gate: reject_reason.is_none(),
                reject_reason,
                oos_condition_pnl,
                oos_trade_lines,
            });
        }
    }
    Ok(out)
}

/// Parameters for a batched Stone backtest verification run.
pub struct StoneVerifyJob<'a> {
    pub blitzkrieg_bin: &'a Path,
    pub corpus_path: &'a Path,
    pub lua_strategy_dir: &'a Path,
    pub candidate_names: &'a [String],
    pub round_sec: i64,
    pub tick_ms: u64,
    pub batch_size: usize,
    pub report_dir: &'a Path,
    pub gate: &'a AcceptanceGate,
}

/// Build CLI arguments for invoking `blitzkrieg-core` Stone backtest verification
/// on an exact batch of candidate strategies.
///
/// Explicitly omits `--auto-route` (which overwrites `--enable-strategy` with the
/// smart-routing managed pool) and passes `--no-strategy-state` so persisted host
/// strategy toggles in `data/strategy-state.json` never leak into candidate batches.
pub fn build_stone_verify_args(
    corpus: &Path,
    lua_strategy_dir: &Path,
    candidate_names: &[String],
    round_sec: i64,
    tick_ms: u64,
    report_path: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--engine".into(),
        "--no-strategy-state".into(),
        "--round-sec".into(),
        round_sec.to_string().into(),
        "--backtest".into(),
        corpus.as_os_str().to_os_string(),
        "--backtest-fast".into(),
        "--backtest-tick-ms".into(),
        tick_ms.to_string().into(),
        "--fill-model".into(),
        "l2-strict".into(),
        "--max-positions".into(),
        "40".into(),
        "--max-positions-per-asset".into(),
        "15".into(),
        "--max-daily-loss".into(),
        "10000".into(),
        "--max-daily-loss-pct".into(),
        "100".into(),
        "--lua-strategy-dir".into(),
        lua_strategy_dir.as_os_str().to_os_string(),
    ];
    for s in candidate_names {
        args.push("--enable-strategy".into());
        args.push(s.into());
    }
    args.push("--backtest-report".into());
    args.push(report_path.as_os_str().to_os_string());
    args
}

/// Verify that Stone evaluated the exact set of submitted candidate strategies:
/// no missing candidates, no unexpected strategies, and no duplicate rows.
pub fn validate_stone_batch_identities(
    expected_candidates: &[String],
    metrics: &[StoneMetrics],
) -> Result<()> {
    let expected: BTreeSet<&str> = expected_candidates.iter().map(String::as_str).collect();
    let mut returned: BTreeSet<&str> = BTreeSet::new();
    let mut duplicates: BTreeSet<&str> = BTreeSet::new();
    for m in metrics {
        if !returned.insert(m.strategy.as_str()) {
            duplicates.insert(m.strategy.as_str());
        }
    }
    let unexpected: Vec<&str> = returned.difference(&expected).copied().collect();
    let missing: Vec<&str> = expected.difference(&returned).copied().collect();
    if !unexpected.is_empty() || !missing.is_empty() || !duplicates.is_empty() {
        anyhow::bail!(
            "Stone backtest strategy identity mismatch: expected={:?}, missing={:?}, unexpected={:?}, duplicates={:?}",
            expected.into_iter().collect::<Vec<_>>(),
            missing,
            unexpected,
            duplicates.into_iter().collect::<Vec<_>>(),
        );
    }
    Ok(())
}

/// Run real Stone backtests in parallel batches for the given candidate strategy names.
pub async fn verify_candidates_with_stone(job: &StoneVerifyJob<'_>) -> Result<Vec<StoneMetrics>> {
    fs::create_dir_all(job.report_dir)?;
    let bsize = job.batch_size.max(1);
    let mut handles = Vec::new();

    for (bi, chunk) in job.candidate_names.chunks(bsize).enumerate() {
        let bin = job.blitzkrieg_bin.to_path_buf();
        let corpus = job.corpus_path.to_path_buf();
        let ldir = job.lua_strategy_dir.to_path_buf();
        let report_path: PathBuf = job.report_dir.join(format!("stone-batch-{bi}.json"));
        let names: Vec<String> = chunk.to_vec();
        let round_sec = job.round_sec;
        let tick_ms = job.tick_ms;

        handles.push(tokio::spawn(async move {
            let mut cmd = Command::new(&bin);
            let args =
                build_stone_verify_args(&corpus, &ldir, &names, round_sec, tick_ms, &report_path);
            cmd.args(&args);

            let output = cmd
                .output()
                .await
                .with_context(|| format!("spawn blitzkrieg-core batch {bi}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!(
                    "Stone batch {bi} exited with {}: {}",
                    output.status,
                    stderr.chars().take(400).collect::<String>()
                );
            }
            Ok::<(Vec<String>, PathBuf), anyhow::Error>((names, report_path))
        }));
    }

    let mut all_metrics = Vec::new();
    for h in handles {
        let (expected_names, report_path) = h.await??;
        let mut batch_metrics = parse_stone_report(&report_path, job.gate)?;
        validate_stone_batch_identities(&expected_names, &batch_metrics)?;
        all_metrics.append(&mut batch_metrics);
    }
    all_metrics.sort_by(|a, b| {
        b.net_pnl_usd
            .partial_cmp(&a.net_pnl_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(all_metrics)
}

/// Standard normal CDF `Phi(z)` via Abramowitz & Stegun 7.1.26 (error < 1.5e-7).
pub fn normal_cdf(z: f64) -> f64 {
    if !z.is_finite() {
        return if z.is_sign_positive() { 1.0 } else { 0.0 };
    }
    let sign = if z < 0.0 { -1.0 } else { 1.0 };
    let x = z.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0
        - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t
            + 0.254829592)
            * t
            * (-x * x).exp();
    0.5 * (1.0 + sign * y)
}

/// Inverse standard normal CDF `Phi^{-1}(p)` via Peter Acklam's rational approximation.
pub fn normal_inv_cdf(p: f64) -> f64 {
    let p = p.clamp(1e-12, 1.0 - 1e-12);
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239e0,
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
        -2.400_758_277_161_838e0,
        -2.549_732_539_343_734e0,
        4.374_664_141_464_968e0,
        2.938_163_982_698_783e0,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996e0,
        3.754_408_661_907_416e0,
    ];
    let plow = 0.02425;
    let phigh = 1.0 - plow;
    if p < plow {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= phigh {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}

/// Two-sided asymptotic normal p-value from a per-trade PnL t-statistic.
pub fn two_sided_p_value_from_t(t_stat: f64) -> f64 {
    if !t_stat.is_finite() {
        return 1.0;
    }
    (2.0 * (1.0 - normal_cdf(t_stat.abs()))).clamp(0.0, 1.0)
}

/// Deflated Sharpe Ratio probability (`DSR`, Bailey & Lopez de Prado, 2014).
///
/// Corrects an observed per-trade Sharpe ratio `sr` for:
/// 1. Multiple testing across `total_trials` independent strategy evaluations
///    (expected maximum null Sharpe under Euler-Mascheroni extreme value theory), and
/// 2. Non-normal return moments (`skew`, `kurt`) in binary payoff distributions.
pub fn deflated_sharpe_probability(
    sr: f64,
    n_trades: usize,
    skew: f64,
    kurt: f64,
    total_trials: usize,
    cross_sectional_sr_std: f64,
) -> f64 {
    if n_trades < 2 || !sr.is_finite() {
        return 0.0;
    }
    let n_minus_1 = (n_trades - 1) as f64;
    let null_sr_std = 1.0 / n_minus_1.sqrt();
    // Under H0 (zero true alpha across M trials), sample SR has SD = 1/sqrt(N-1).
    // When a large empirical cross-section (K >= 10) is passed, bound it within
    // [null_sr_std, 1.5 * null_sr_std] so one genuine high-SR outlier cannot
    // inflate the null benchmark and reject itself.
    let trial_sr_std = if cross_sectional_sr_std > 0.0 {
        cross_sectional_sr_std.clamp(null_sr_std, 1.5 * null_sr_std)
    } else {
        null_sr_std
    };
    let sr_0 = if total_trials <= 1 {
        0.0
    } else {
        let m = total_trials as f64;
        let z1 = normal_inv_cdf(1.0 - 1.0 / m);
        let z2 = normal_inv_cdf(1.0 - 1.0 / (m * std::f64::consts::E));
        let e_max_z =
            (1.0 - std::f64::consts::EULER_GAMMA) * z1 + std::f64::consts::EULER_GAMMA * z2;
        trial_sr_std * e_max_z.max(0.0)
    };
    let numer_var = (1.0 - skew * sr + ((kurt - 1.0) / 4.0) * sr * sr).max(0.05);
    let sigma_sr = (numer_var / n_minus_1).sqrt();
    if sigma_sr <= 1e-12 {
        return if sr > sr_0 { 1.0 } else { 0.0 };
    }
    normal_cdf((sr - sr_0) / sigma_sr)
}

/// Apply institutional multiple-testing controls across a batch of Stone-verified
/// candidates using the cumulative historical trial count `total_trials`:
/// 1. **Deflated Sharpe Ratio (`DSR >= gate.min_dsr`)** penalizing `total_trials` and
///    non-normal binary skewness/kurtosis;
/// 2. **Benjamini-Hochberg FDR (`bh_fdr_q <= gate.fdr_q`)** step-up adjustment;
/// 3. **Holm-Bonferroni step-down t-statistic floor** controlling family-wise false positives.
///
/// Mutates `metrics` in place so failing candidates have `passed_gate = false` and an
/// explicit `reject_reason` before pruning and genealogy promotion.
pub fn apply_multiple_testing_correction(
    metrics: &mut [StoneMetrics],
    total_trials: usize,
    gate: &AcceptanceGate,
) {
    if metrics.is_empty() {
        return;
    }
    let m_eff = total_trials.max(metrics.len()).max(1);

    // Cross-sectional dispersion of candidate Sharpe ratios (only meaningful for K >= 10).
    let srs: Vec<f64> = metrics
        .iter()
        .filter(|m| m.closed_trades >= 2 && m.sharpe_per_trade.is_finite())
        .map(|m| m.sharpe_per_trade)
        .collect();
    let cross_sr_std = if srs.len() >= 10 {
        let mean = srs.iter().sum::<f64>() / srs.len() as f64;
        let var = srs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (srs.len() - 1) as f64;
        var.sqrt()
    } else {
        0.0
    };

    // 1. Compute DSR and raw directional p-values for every candidate.
    let mut ranked: Vec<(usize, f64)> = Vec::with_capacity(metrics.len());
    for (idx, m) in metrics.iter_mut().enumerate() {
        m.dsr_prob = deflated_sharpe_probability(
            m.sharpe_per_trade,
            m.closed_trades,
            m.pnl_skewness,
            m.pnl_kurtosis,
            m_eff,
            cross_sr_std,
        );
        let p_raw = if m.t_stat > 0.0 && m.closed_trades >= 2 {
            two_sided_p_value_from_t(m.t_stat)
        } else {
            1.0
        };
        ranked.push((idx, p_raw));
    }

    // 2. Benjamini-Hochberg step-up adjusted q-values across `m_eff` hypotheses.
    ranked.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut bh_q = vec![1.0_f64; ranked.len()];
    let mut running_min = 1.0_f64;
    for rev_i in (0..ranked.len()).rev() {
        let rank = (rev_i + 1) as f64;
        let q = (ranked[rev_i].1 * (m_eff as f64) / rank).min(1.0);
        running_min = running_min.min(q);
        bh_q[rev_i] = running_min;
    }

    // 3. Enforce DSR, BH-FDR, and Holm-Bonferroni step-down thresholds when `m_eff > 1`.
    let alpha = gate.fdr_q.clamp(1e-4, 0.50);
    for (pos, &(idx, _p_raw)) in ranked.iter().enumerate() {
        let m = &mut metrics[idx];
        m.bh_fdr_q = (bh_q[pos] * 100_000.0).round() / 100_000.0;
        if !m.passed_gate || m_eff <= 1 {
            continue;
        }
        let holm_denom = m_eff.saturating_sub(pos).max(1) as f64;
        let holm_alpha_two_sided = (alpha / (2.0 * holm_denom)).clamp(1e-12, 0.25);
        let holm_min_t = normal_inv_cdf(1.0 - holm_alpha_two_sided).max(gate.min_t_stat);

        if m.dsr_prob < gate.min_dsr {
            m.passed_gate = false;
            m.reject_reason = Some(format!(
                "multiple_testing_dsr: dsr {:.4} < min {:.4} (trials={m_eff})",
                m.dsr_prob, gate.min_dsr
            ));
        } else if m.bh_fdr_q > alpha {
            m.passed_gate = false;
            m.reject_reason = Some(format!(
                "multiple_testing_bh_fdr: q {:.4} > max {:.4} (trials={m_eff})",
                m.bh_fdr_q, alpha
            ));
        } else if m.t_stat < holm_min_t {
            m.passed_gate = false;
            m.reject_reason = Some(format!(
                "multiple_testing_holm: t_stat {:.2} < holm_min {:.2} (trials={m_eff})",
                m.t_stat, holm_min_t
            ));
        }
    }
}

/// Pairwise condition-aligned OOS PnL similarity between two verified candidates.
///
/// Returns `(pearson_corr, jaccard_overlap, shared_conditions, signed_agreement)`:
/// - `pearson_corr`: Pearson `r` over the union of traded `conditionId`s (missing
///   conditions filled with `0.0`, capturing both co-timing and co-directionality),
///   `None` when fewer than 5 union conditions exist or either series has zero variance.
/// - `jaccard_overlap`: `|A ∩ B| / |A ∪ B|` in `[0, 1]`.
/// - `shared_conditions`: `|A ∩ B|`.
/// - `signed_agreement`: fraction of shared conditions where both PnLs have the same sign.
pub fn condition_pnl_similarity(
    a: &BTreeMap<String, f64>,
    b: &BTreeMap<String, f64>,
) -> (Option<f64>, f64, usize, f64) {
    if a.is_empty() || b.is_empty() {
        return (None, 0.0, 0, 0.0);
    }
    let mut union_keys: BTreeSet<&str> = BTreeSet::new();
    for k in a.keys() {
        union_keys.insert(k.as_str());
    }
    for k in b.keys() {
        union_keys.insert(k.as_str());
    }
    let union_n = union_keys.len();
    if union_n == 0 {
        return (None, 0.0, 0, 0.0);
    }

    let mut shared = 0usize;
    let mut same_sign = 0usize;
    let mut xs = Vec::with_capacity(union_n);
    let mut ys = Vec::with_capacity(union_n);
    for k in &union_keys {
        let va = a.get(*k).copied();
        let vb = b.get(*k).copied();
        if let (Some(xa), Some(xb)) = (va, vb) {
            shared += 1;
            if (xa >= 0.0 && xb >= 0.0) || (xa < 0.0 && xb < 0.0) {
                same_sign += 1;
            }
        }
        xs.push(va.unwrap_or(0.0));
        ys.push(vb.unwrap_or(0.0));
    }
    let jaccard = shared as f64 / union_n as f64;
    let signed_agreement = if shared > 0 {
        same_sign as f64 / shared as f64
    } else {
        0.0
    };

    let corr = if union_n >= 5 && shared >= 3 {
        let n = union_n as f64;
        let mean_x = xs.iter().sum::<f64>() / n;
        let mean_y = ys.iter().sum::<f64>() / n;
        let mut cov = 0.0f64;
        let mut var_x = 0.0f64;
        let mut var_y = 0.0f64;
        for (x, y) in xs.iter().zip(ys.iter()) {
            let dx = x - mean_x;
            let dy = y - mean_y;
            cov += dx * dy;
            var_x += dx * dx;
            var_y += dy * dy;
        }
        let denom = (var_x * var_y).sqrt();
        if denom > 1e-12 {
            Some((cov / denom).clamp(-1.0, 1.0))
        } else {
            None
        }
    } else {
        None
    };

    (corr, jaccard, shared, signed_agreement)
}

/// Deduplicate correlated OOS winners so mutated clones of the same underlying
/// signal cannot occupy multiple live/genealogy slots.
///
/// Ranks currently passing candidates by `(sharpe_per_trade, net_pnl_usd)` descending
/// and greedily accepts orthogonal winners. A lower-ranked candidate is rejected when:
/// 1. Its condition-aligned OOS PnL Pearson correlation with an accepted winner exceeds
///    `gate.max_oos_corr` (with at least 3 shared conditions), or
/// 2. Its condition Jaccard overlap exceeds `gate.max_condition_overlap` across at least
///    5 shared conditions with >= 75% same-sign PnL agreement (catching constant-PnL clones).
///
/// Negatively correlated strategies (`r < 0`, e.g., opposite-side hedges) are never rejected.
pub fn deduplicate_correlated_winners(metrics: &mut [StoneMetrics], gate: &AcceptanceGate) {
    if metrics.len() < 2 || (gate.max_oos_corr <= 0.0 && gate.max_condition_overlap <= 0.0) {
        return;
    }
    let mut order: Vec<usize> = metrics
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| m.passed_gate.then_some(idx))
        .collect();
    order.sort_by(|&a, &b| {
        metrics[b]
            .sharpe_per_trade
            .partial_cmp(&metrics[a].sharpe_per_trade)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                metrics[b]
                    .net_pnl_usd
                    .partial_cmp(&metrics[a].net_pnl_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| metrics[a].strategy.cmp(&metrics[b].strategy))
    });

    let mut accepted: Vec<usize> = Vec::with_capacity(order.len());
    for idx in order {
        let mut best_corr: Option<f64> = None;
        let mut best_corr_peer: Option<String> = None;
        let mut best_overlap: Option<f64> = None;
        let mut overlap_reject_peer: Option<(String, f64, f64)> = None;

        for &peer_idx in &accepted {
            let (corr, jaccard, shared, signed_agree) = condition_pnl_similarity(
                &metrics[idx].oos_condition_pnl,
                &metrics[peer_idx].oos_condition_pnl,
            );
            if jaccard > 0.0 && best_overlap.map(|prev| jaccard > prev).unwrap_or(true) {
                best_overlap = Some(jaccard);
            }
            if let Some(r) = corr
                && best_corr.map(|prev| r > prev).unwrap_or(true)
            {
                best_corr = Some(r);
                best_corr_peer = Some(metrics[peer_idx].strategy.clone());
            }
            if gate.max_condition_overlap > 0.0
                && shared >= 5
                && jaccard > gate.max_condition_overlap
                && signed_agree >= 0.75
                && overlap_reject_peer
                    .as_ref()
                    .map(|(_, prev_j, _)| jaccard > *prev_j)
                    .unwrap_or(true)
            {
                overlap_reject_peer =
                    Some((metrics[peer_idx].strategy.clone(), jaccard, signed_agree));
            }
        }

        metrics[idx].max_peer_corr = best_corr.map(|r| (r * 10_000.0).round() / 10_000.0);
        metrics[idx].max_peer_overlap = best_overlap.map(|j| (j * 10_000.0).round() / 10_000.0);

        if gate.max_oos_corr > 0.0
            && let (Some(r), Some(peer)) = (best_corr, best_corr_peer)
            && r > gate.max_oos_corr
        {
            metrics[idx].passed_gate = false;
            metrics[idx].reject_reason = Some(format!(
                "oos_correlation_duplicate: corr {r:.3} > max {:.2} with '{peer}'",
                gate.max_oos_corr
            ));
            continue;
        }
        if let Some((peer, jaccard, signed_agree)) = overlap_reject_peer {
            metrics[idx].passed_gate = false;
            metrics[idx].reject_reason = Some(format!(
                "oos_overlap_duplicate: overlap {jaccard:.2} > max {:.2} (sign_agree {:.0}%) with '{peer}'",
                gate.max_condition_overlap,
                signed_agree * 100.0
            ));
            continue;
        }
        accepted.push(idx);
    }
}

/// Apply live/shadow-calibrated realized taker slippage and 5s maker adverse-selection
/// markout friction to Stone OOS trade lines BEFORE multiple-testing and deduplication.
///
/// Any candidate whose OOS edge collapses below `AcceptanceGate` after paying real-world
/// venue friction is rejected fail-closed before promotion.
pub fn apply_execution_friction_calibration(
    metrics: &mut [StoneMetrics],
    mode_by_strategy: &HashMap<String, ExecutionMode>,
    calibration: &ExecutionFrictionCalibration,
    gate: &AcceptanceGate,
) {
    for m in metrics.iter_mut() {
        m.raw_net_pnl_usd = m.net_pnl_usd;
        let mode = mode_by_strategy
            .get(&m.strategy)
            .copied()
            .unwrap_or(ExecutionMode::MakerHoldToSettlement);
        let friction_px = calibration.friction_for(&m.strategy, mode);
        m.applied_friction_per_share = friction_px;
        if friction_px <= 0.0 {
            continue;
        }

        if !m.oos_trade_lines.is_empty() {
            let mut adj_pnls = Vec::with_capacity(m.oos_trade_lines.len());
            let mut new_cond_pnl: BTreeMap<String, f64> = BTreeMap::new();
            let mut wins = 0usize;
            let mut losses = 0usize;
            let mut gp = 0.0f64;
            let mut gl = 0.0f64;
            let mut eq = 0.0f64;
            let mut peak = 0.0f64;
            let mut dd = 0.0f64;

            for line in &m.oos_trade_lines {
                let adj = line.net_pnl_usd - line.shares * friction_px;
                adj_pnls.push(adj);
                if !line.condition_id.is_empty() {
                    *new_cond_pnl.entry(line.condition_id.clone()).or_insert(0.0) += adj;
                }
                if adj > 0.0 {
                    wins += 1;
                    gp += adj;
                } else if adj < 0.0 {
                    losses += 1;
                    gl += adj.abs();
                }
                eq += adj;
                if eq > peak {
                    peak = eq;
                }
                if peak - eq > dd {
                    dd = peak - eq;
                }
            }

            let closed = adj_pnls.len();
            let net = gp - gl;
            let ev = if closed > 0 { net / closed as f64 } else { 0.0 };
            let wr = if closed > 0 {
                wins as f64 / closed as f64 * 100.0
            } else {
                0.0
            };
            let pf = if gl > 0.0 {
                gp / gl
            } else if gp > 0.0 {
                99.0
            } else {
                0.0
            };
            let (t_stat, sharpe_per_trade, pnl_skewness, pnl_kurtosis) = if adj_pnls.len() >= 2 {
                let n = adj_pnls.len() as f64;
                let mean = adj_pnls.iter().sum::<f64>() / n;
                let var = adj_pnls.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
                let std = var.sqrt();
                if std > 1e-12 {
                    let sr = mean / std;
                    let m3 = adj_pnls
                        .iter()
                        .map(|x| ((x - mean) / std).powi(3))
                        .sum::<f64>()
                        / n;
                    let m4 = adj_pnls
                        .iter()
                        .map(|x| ((x - mean) / std).powi(4))
                        .sum::<f64>()
                        / n;
                    (sr * n.sqrt(), sr, m3, m4)
                } else if mean > 0.0 {
                    (99.0, 99.0 / n.sqrt(), 0.0, 3.0)
                } else {
                    (0.0, 0.0, 0.0, 3.0)
                }
            } else {
                (0.0, 0.0, 0.0, 3.0)
            };

            m.closed_trades = closed;
            m.wins = wins;
            m.losses = losses;
            m.win_rate_pct = wr;
            m.net_pnl_usd = net;
            m.ev_per_trade_usd = ev;
            m.profit_factor = pf;
            m.max_drawdown_usd = dd;
            m.t_stat = t_stat;
            m.sharpe_per_trade = sharpe_per_trade;
            m.pnl_skewness = pnl_skewness;
            m.pnl_kurtosis = pnl_kurtosis;
            m.dsr_prob = deflated_sharpe_probability(
                sharpe_per_trade,
                closed,
                pnl_skewness,
                pnl_kurtosis,
                1,
                0.0,
            );
            m.bh_fdr_q = if t_stat > 0.0 {
                two_sided_p_value_from_t(t_stat)
            } else {
                1.0
            };
            m.oos_condition_pnl = new_cond_pnl;
        } else if m.closed_trades > 0 {
            let drag = m.closed_trades as f64 * 10.0 * friction_px;
            m.net_pnl_usd -= drag;
            m.ev_per_trade_usd = m.net_pnl_usd / m.closed_trades as f64;
        }

        if m.passed_gate {
            let fail_reason = if m.closed_trades < gate.min_trades {
                Some(format!(
                    "trades {} < min {}",
                    m.closed_trades, gate.min_trades
                ))
            } else if m.net_pnl_usd < gate.min_net_pnl_usd {
                Some(format!(
                    "live_friction_calibration: net_pnl {:+.3} < min {:.3} (raw {:+.3}, friction {:.4}/sh)",
                    m.net_pnl_usd, gate.min_net_pnl_usd, m.raw_net_pnl_usd, friction_px
                ))
            } else if m.ev_per_trade_usd < gate.min_ev_per_trade_usd {
                Some(format!(
                    "live_friction_calibration: ev {:+.4} < min {:.4} (raw_net {:+.3}, friction {:.4}/sh)",
                    m.ev_per_trade_usd, gate.min_ev_per_trade_usd, m.raw_net_pnl_usd, friction_px
                ))
            } else if m.profit_factor < gate.min_profit_factor {
                Some(format!(
                    "live_friction_calibration: pf {:.2} < min {:.2} (friction {:.4}/sh)",
                    m.profit_factor, gate.min_profit_factor, friction_px
                ))
            } else if m.max_drawdown_usd > gate.max_drawdown_usd {
                Some(format!(
                    "live_friction_calibration: max_dd {:.3} > max {:.3} (friction {:.4}/sh)",
                    m.max_drawdown_usd, gate.max_drawdown_usd, friction_px
                ))
            } else if gate.min_t_stat > 0.0 && m.t_stat < gate.min_t_stat {
                Some(format!(
                    "live_friction_calibration: t_stat {:.2} < min {:.2} (friction {:.4}/sh)",
                    m.t_stat, gate.min_t_stat, friction_px
                ))
            } else {
                None
            };
            if let Some(reason) = fail_reason {
                m.passed_gate = false;
                m.reject_reason = Some(reason);
            }
        }
    }
}

fn is_safe_single_dir_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Remove ONLY newly created candidate directories from this mining batch that
/// failed Stone `+EV` verification.
///
/// Any strategy not listed in `prunable_candidates` (such as pre-existing
/// production strategies or previously promoted strategies) is never deleted.
pub fn prune_failed_candidates(
    lua_strategy_dir: &Path,
    metrics: &[StoneMetrics],
    prunable_candidates: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let mut pruned = Vec::new();
    for m in metrics {
        if m.passed_gate {
            continue;
        }
        if !prunable_candidates.contains(&m.strategy) {
            tracing::warn!(
                strategy = %m.strategy,
                "refusing to prune strategy directory not created by this mining batch"
            );
            continue;
        }
        if !is_safe_single_dir_name(&m.strategy) {
            anyhow::bail!(
                "refusing to prune unsafe strategy directory name: {:?}",
                m.strategy
            );
        }
        let p = lua_strategy_dir.join(&m.strategy);
        if p.is_dir() {
            fs::remove_dir_all(&p)?;
            pruned.push(m.strategy.clone());
        }
    }
    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_winner(
        name: &str,
        sharpe: f64,
        net_pnl: f64,
        cond_pnl: &[(&str, f64)],
    ) -> StoneMetrics {
        StoneMetrics {
            strategy: name.to_string(),
            closed_trades: cond_pnl.len(),
            wins: cond_pnl.iter().filter(|(_, p)| *p > 0.0).count(),
            losses: cond_pnl.iter().filter(|(_, p)| *p <= 0.0).count(),
            win_rate_pct: 60.0,
            net_pnl_usd: net_pnl,
            ev_per_trade_usd: net_pnl / cond_pnl.len().max(1) as f64,
            profit_factor: 2.0,
            max_drawdown_usd: 1.0,
            t_stat: 3.5,
            sharpe_per_trade: sharpe,
            pnl_skewness: 0.0,
            pnl_kurtosis: 3.0,
            dsr_prob: 0.99,
            bh_fdr_q: 0.001,
            max_peer_corr: None,
            max_peer_overlap: None,
            raw_net_pnl_usd: net_pnl,
            applied_friction_per_share: 0.0,
            fees_usd: 0.0,
            orders_rejected: 0,
            passed_gate: true,
            reject_reason: None,
            oos_condition_pnl: cond_pnl
                .iter()
                .map(|(k, v)| ((*k).to_string(), *v))
                .collect(),
            oos_trade_lines: cond_pnl
                .iter()
                .map(|(k, v)| StoneTradeLine {
                    condition_id: (*k).to_string(),
                    net_pnl_usd: *v,
                    shares: 10.0,
                })
                .collect(),
        }
    }

    #[test]
    fn deduplicates_correlated_clone_while_preserving_orthogonal_and_hedging_winners() {
        let alpha_a = dummy_winner(
            "alpha_primary",
            0.85,
            12.0,
            &[
                ("c1", 2.0),
                ("c2", -1.0),
                ("c3", 3.0),
                ("c4", 1.5),
                ("c5", -0.5),
                ("c6", 2.5),
            ],
        );
        // Near-identical mutated clone of alpha_primary (slightly lower Sharpe).
        let alpha_clone = dummy_winner(
            "alpha_clone",
            0.80,
            11.0,
            &[
                ("c1", 1.9),
                ("c2", -1.1),
                ("c3", 2.9),
                ("c4", 1.4),
                ("c5", -0.4),
                ("c6", 2.4),
            ],
        );
        // Orthogonal strategy trading disjoint conditions.
        let alpha_ortho = dummy_winner(
            "alpha_ortho",
            0.70,
            9.0,
            &[
                ("c10", 2.0),
                ("c11", -0.5),
                ("c12", 2.5),
                ("c13", 1.0),
                ("c14", 2.0),
                ("c15", 2.0),
            ],
        );
        // Opposite-direction hedge on the same conditions (r ≈ -1.0) must NOT be pruned.
        let alpha_hedge = dummy_winner(
            "alpha_hedge",
            0.65,
            8.0,
            &[
                ("c1", -1.5),
                ("c2", 2.0),
                ("c3", -2.0),
                ("c4", -1.0),
                ("c5", 2.5),
                ("c6", -1.5),
            ],
        );

        let mut metrics = vec![alpha_clone, alpha_ortho, alpha_hedge, alpha_a];
        let gate = AcceptanceGate::default();
        deduplicate_correlated_winners(&mut metrics, &gate);

        let by_name: HashMap<&str, &StoneMetrics> =
            metrics.iter().map(|m| (m.strategy.as_str(), m)).collect();
        assert!(by_name["alpha_primary"].passed_gate);
        assert!(!by_name["alpha_clone"].passed_gate);
        assert!(
            by_name["alpha_clone"]
                .reject_reason
                .as_deref()
                .unwrap_or("")
                .contains("oos_correlation_duplicate")
        );
        assert!(by_name["alpha_clone"].max_peer_corr.unwrap_or(0.0) > 0.95);
        assert!(by_name["alpha_ortho"].passed_gate);
        assert!(by_name["alpha_hedge"].passed_gate);
    }

    #[test]
    fn deduplicates_zero_variance_clone_via_jaccard_overlap_and_parses_string_decimals() {
        let tmp =
            std::env::temp_dir().join(format!("bk_stone_dedup_test_{}.json", std::process::id()));
        let report = serde_json::json!({
            "strategies": [
                {"name": "const_a", "enabled": true, "closedTrades": 6, "wins": 6, "losses": 0, "netPnlUsd": 6.0, "feesUsd": 0.0, "ordersRejected": 0},
                {"name": "const_b", "enabled": true, "closedTrades": 6, "wins": 6, "losses": 0, "netPnlUsd": 6.0, "feesUsd": 0.0, "ordersRejected": 0}
            ],
            "tradeLines": [
                {"strategy": "const_a", "conditionId": "m1", "netPnlUsd": "1.0"},
                {"strategy": "const_a", "conditionId": "m2", "netPnlUsd": "1.0"},
                {"strategy": "const_a", "conditionId": "m3", "netPnlUsd": "1.0"},
                {"strategy": "const_a", "conditionId": "m4", "netPnlUsd": "1.0"},
                {"strategy": "const_a", "conditionId": "m5", "netPnlUsd": "1.0"},
                {"strategy": "const_a", "conditionId": "m6", "netPnlUsd": "1.0"},
                {"strategy": "const_b", "conditionId": "m1", "netPnlUsd": "1.0"},
                {"strategy": "const_b", "conditionId": "m2", "netPnlUsd": "1.0"},
                {"strategy": "const_b", "conditionId": "m3", "netPnlUsd": "1.0"},
                {"strategy": "const_b", "conditionId": "m4", "netPnlUsd": "1.0"},
                {"strategy": "const_b", "conditionId": "m5", "netPnlUsd": "1.0"},
                {"strategy": "const_b", "conditionId": "m6", "netPnlUsd": "1.0"}
            ]
        });
        fs::write(&tmp, serde_json::to_string(&report).unwrap()).unwrap();
        let gate = AcceptanceGate {
            min_trades: 5,
            ..AcceptanceGate::default()
        };
        let mut metrics = parse_stone_report(&tmp, &gate).unwrap();
        let _ = fs::remove_file(&tmp);
        assert_eq!(metrics.len(), 2);
        assert!(metrics.iter().all(|m| m.passed_gate));

        deduplicate_correlated_winners(&mut metrics, &gate);
        let passed: Vec<&str> = metrics
            .iter()
            .filter(|m| m.passed_gate)
            .map(|m| m.strategy.as_str())
            .collect();
        let rejected: Vec<&StoneMetrics> = metrics.iter().filter(|m| !m.passed_gate).collect();
        assert_eq!(passed, vec!["const_a"]);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].strategy, "const_b");
        assert!(
            rejected[0]
                .reject_reason
                .as_deref()
                .unwrap_or("")
                .contains("oos_overlap_duplicate")
        );
    }

    #[test]
    fn execution_friction_calibration_rejects_fragile_paper_alpha_and_preserves_resilient_winner() {
        let fragile_maker = dummy_winner(
            "fragile_maker",
            0.70,
            1.20,
            &[
                ("c1", 0.25),
                ("c2", 0.20),
                ("c3", 0.15),
                ("c4", 0.25),
                ("c5", 0.20),
                ("c6", 0.15),
            ],
        );
        let resilient_taker = dummy_winner(
            "resilient_taker",
            0.90,
            12.0,
            &[
                ("c1", 2.5),
                ("c2", 1.8),
                ("c3", 2.2),
                ("c4", 1.9),
                ("c5", 2.1),
                ("c6", 1.5),
            ],
        );

        let mut metrics = vec![fragile_maker, resilient_taker];
        let mut modes = HashMap::new();
        modes.insert(
            "fragile_maker".to_string(),
            ExecutionMode::MakerHoldToSettlement,
        );
        modes.insert(
            "resilient_taker".to_string(),
            ExecutionMode::TakerImpulseHold,
        );

        let cal = ExecutionFrictionCalibration {
            taker_slippage_px: 0.02,
            maker_adverse_cost_px: 0.03,
            taker_total_samples: 20,
            maker_total_samples: 20,
            source: "kernel_ipc".to_string(),
            by_strategy: BTreeMap::new(),
        };
        let gate = AcceptanceGate {
            min_trades: 6,
            ..AcceptanceGate::default()
        };

        apply_execution_friction_calibration(&mut metrics, &modes, &cal, &gate);

        let by_name: HashMap<&str, &StoneMetrics> =
            metrics.iter().map(|m| (m.strategy.as_str(), m)).collect();

        // fragile_maker: 6 trades * 10 shares * 0.03 = $1.80 drag -> net drops from +$1.20 to -$0.60
        let fm = by_name["fragile_maker"];
        assert!(!fm.passed_gate);
        assert!((fm.raw_net_pnl_usd - 1.20).abs() < 1e-9);
        assert!((fm.net_pnl_usd - (-0.60)).abs() < 1e-9);
        assert!(
            fm.reject_reason
                .as_deref()
                .unwrap_or("")
                .contains("live_friction_calibration")
        );

        // resilient_taker: 6 trades * 10 shares * 0.02 = $1.20 drag -> net drops from +$12.00 to +$10.80
        let rt = by_name["resilient_taker"];
        assert!(rt.passed_gate);
        assert!((rt.raw_net_pnl_usd - 12.0).abs() < 1e-9);
        assert!((rt.net_pnl_usd - 10.80).abs() < 1e-9);
        assert!((rt.applied_friction_per_share - 0.02).abs() < 1e-9);
    }

    #[test]
    fn stone_verify_args_omit_auto_route_and_isolate_strategy_state() {
        let candidates = vec![
            "mined_calm_late_lockin".to_string(),
            "mined_open_spot_jump".to_string(),
        ];
        let args = build_stone_verify_args(
            Path::new("/tmp/corpus.jsonl"),
            Path::new("/tmp/strategies_lua"),
            &candidates,
            300,
            1000,
            Path::new("/tmp/stone-batch-0.json"),
        );
        let strings: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            !strings.iter().any(|a| a == "--auto-route"),
            "Stone verification must never pass --auto-route"
        );
        assert!(
            strings.iter().any(|a| a == "--no-strategy-state"),
            "Stone verification must isolate from persisted strategy-state.json"
        );
        let enabled: Vec<&str> = strings
            .windows(2)
            .filter(|w| w[0] == "--enable-strategy")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(
            enabled,
            vec!["mined_calm_late_lockin", "mined_open_spot_jump"]
        );
    }

    #[test]
    fn validate_stone_batch_identities_detects_missing_unexpected_and_duplicate_rows() {
        let expected = vec!["mined_calm_late_lockin".to_string()];
        let ok_row = dummy_winner("mined_calm_late_lockin", 1.0, 5.0, &[("c1", 5.0)]);
        validate_stone_batch_identities(&expected, std::slice::from_ref(&ok_row))
            .expect("exact match must succeed");

        let unexpected_builtin = dummy_winner("obi_pressure_5m_maker", 0.0, 0.0, &[]);
        let err =
            validate_stone_batch_identities(&expected, std::slice::from_ref(&unexpected_builtin))
                .expect_err("auto-route substitution must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("mined_calm_late_lockin"),
            "missing listed: {msg}"
        );
        assert!(
            msg.contains("obi_pressure_5m_maker"),
            "unexpected listed: {msg}"
        );

        let err_extra =
            validate_stone_batch_identities(&expected, &[ok_row.clone(), unexpected_builtin])
                .expect_err("extra unexpected strategy must fail closed");
        assert!(err_extra.to_string().contains("obi_pressure_5m_maker"));

        let err_dup = validate_stone_batch_identities(&expected, &[ok_row.clone(), ok_row])
            .expect_err("duplicate strategy row must fail closed");
        assert!(err_dup.to_string().contains("duplicates"));
    }

    #[test]
    fn prune_failed_candidates_preserves_existing_pool_and_prunes_only_batch_new_dirs() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "bk_stone_prune_guard_{}_{}",
            std::process::id(),
            nanos
        ));
        let lua_dir = root.join("strategies_lua");
        fs::create_dir_all(lua_dir.join("obi_pressure_5m_maker")).unwrap();
        fs::create_dir_all(lua_dir.join("pair_tight_5m_maker")).unwrap();
        fs::create_dir_all(lua_dir.join("mined_existing_champion")).unwrap();
        fs::create_dir_all(lua_dir.join("mined_new_failed")).unwrap();
        fs::create_dir_all(lua_dir.join("mined_new_passed")).unwrap();

        let mut failed_builtin = dummy_winner("obi_pressure_5m_maker", 0.0, 0.0, &[]);
        failed_builtin.passed_gate = false;
        let mut failed_existing_mined = dummy_winner("mined_existing_champion", 0.0, 0.0, &[]);
        failed_existing_mined.passed_gate = false;
        let mut failed_new = dummy_winner("mined_new_failed", 0.0, 0.0, &[]);
        failed_new.passed_gate = false;
        let passed_new = dummy_winner("mined_new_passed", 1.5, 10.0, &[("c1", 10.0)]);

        let prunable: BTreeSet<String> = [
            "mined_new_failed".to_string(),
            "mined_new_passed".to_string(),
        ]
        .into_iter()
        .collect();

        let pruned = prune_failed_candidates(
            &lua_dir,
            &[
                failed_builtin,
                failed_existing_mined,
                failed_new,
                passed_new,
            ],
            &prunable,
        )
        .unwrap();

        assert_eq!(pruned, vec!["mined_new_failed".to_string()]);
        assert!(lua_dir.join("obi_pressure_5m_maker").is_dir());
        assert!(lua_dir.join("pair_tight_5m_maker").is_dir());
        assert!(lua_dir.join("mined_existing_champion").is_dir());
        assert!(lua_dir.join("mined_new_passed").is_dir());
        assert!(!lua_dir.join("mined_new_failed").exists());

        let mut traversal = dummy_winner("../escape", 0.0, 0.0, &[]);
        traversal.passed_gate = false;
        let bad_allowlist: BTreeSet<String> = ["../escape".to_string()].into_iter().collect();
        assert!(prune_failed_candidates(&lua_dir, &[traversal], &bad_allowlist).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
