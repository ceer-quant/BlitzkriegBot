//! Authoritative Stone backtest verifier (`blitzkrieg-core --engine --backtest`).
//!
//! Runs candidate strategies in parallel batches against the real historical corpus,
//! parses Stone's JSON report, enforces strict `+EV` acceptance thresholds, and
//! prunes any candidate that fails verification.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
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
    pub fees_usd: f64,
    pub orders_rejected: usize,
    pub passed_gate: bool,
    pub reject_reason: Option<String>,
}

/// Parse one Stone `--backtest-report` JSON file into per-strategy `StoneMetrics`.
pub fn parse_stone_report(report_path: &Path, gate: &AcceptanceGate) -> Result<Vec<StoneMetrics>> {
    let raw = fs::read_to_string(report_path)
        .with_context(|| format!("read stone report {}", report_path.display()))?;
    let v: Value = serde_json::from_str(&raw)?;

    let mut tl_by_s: HashMap<String, Vec<f64>> = HashMap::new();
    if let Some(lines) = v.get("tradeLines").and_then(|x| x.as_array()) {
        for t in lines {
            if let (Some(s), Some(pnl)) = (
                t.get("strategy").and_then(|x| x.as_str()),
                t.get("netPnlUsd").and_then(|x| x.as_f64()),
            ) {
                tl_by_s.entry(s.to_string()).or_default().push(pnl);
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
                fees_usd: fees,
                orders_rejected: rej,
                passed_gate: reject_reason.is_none(),
                reject_reason,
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
            cmd.arg("--engine")
                .arg("--auto-route")
                .arg("--round-sec")
                .arg(round_sec.to_string())
                .arg("--backtest")
                .arg(&corpus)
                .arg("--backtest-fast")
                .arg("--backtest-tick-ms")
                .arg(tick_ms.to_string())
                .arg("--fill-model")
                .arg("l2-strict")
                .arg("--max-positions")
                .arg("40")
                .arg("--max-positions-per-asset")
                .arg("15")
                .arg("--max-daily-loss")
                .arg("10000")
                .arg("--max-daily-loss-pct")
                .arg("100")
                .arg("--lua-strategy-dir")
                .arg(&ldir);
            for s in &names {
                cmd.arg("--enable-strategy").arg(s);
            }
            cmd.arg("--backtest-report").arg(&report_path);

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
            Ok::<PathBuf, anyhow::Error>(report_path)
        }));
    }

    let mut all_metrics = Vec::new();
    for h in handles {
        let report_path = h.await??;
        let mut batch_metrics = parse_stone_report(&report_path, job.gate)?;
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

/// Remove emitted candidate directories that failed Stone `+EV` verification.
pub fn prune_failed_candidates(
    lua_strategy_dir: &Path,
    metrics: &[StoneMetrics],
) -> Result<Vec<String>> {
    let mut pruned = Vec::new();
    for m in metrics {
        if !m.passed_gate {
            let p = lua_strategy_dir.join(&m.strategy);
            if p.is_dir() {
                fs::remove_dir_all(&p)?;
                pruned.push(m.strategy.clone());
            }
        }
    }
    Ok(pruned)
}
