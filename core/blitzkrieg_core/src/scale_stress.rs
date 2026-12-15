//! Staged 1,000-trades/day capacity and live-shadow stress validator.
//!
//! Validates frequency scaling (`100 -> 300 -> 600 -> 1000` trades/day) against
//! strict Renaissance-level degradation thresholds: positive EV, `PF > 1.20`,
//! bounded Sharpe decay, bounded MaxDD growth, and controlled fee-to-gross ratio.

use serde::{Deserialize, Serialize};

/// Standard frequency ramp stages (trades per day).
pub const STANDARD_DAILY_TRADE_TIERS: [u64; 4] = [100, 300, 600, 1000];

/// Observed performance snapshot at a given daily trade-rate tier.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScaleTierInput {
    pub daily_trades: u64,
    pub gross_profit_usd: f64,
    pub gross_loss_usd: f64,
    pub total_fees_usd: f64,
    pub sharpe: f64,
    pub max_drawdown_usd: f64,
    pub avg_slippage_bps: f64,
}

/// Hard acceptance thresholds for scaling to 1,000 trades/day.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScaleStressConfig {
    pub min_profit_factor: f64,
    /// Maximum allowed Sharpe drop relative to the baseline (lowest) tier, e.g. `0.35` = 35%.
    pub max_sharpe_drop_ratio: f64,
    /// Maximum allowed MaxDD multiplier relative to baseline tier (scaled linearly by sqrt(freq)).
    pub max_dd_growth_multiplier: f64,
    /// Maximum allowed fee share of gross profit (`total_fees / gross_profit`).
    pub max_fee_to_gross_ratio: f64,
}

impl Default for ScaleStressConfig {
    fn default() -> Self {
        Self {
            min_profit_factor: 1.20,
            max_sharpe_drop_ratio: 0.35,
            max_dd_growth_multiplier: 1.50,
            max_fee_to_gross_ratio: 0.30,
        }
    }
}

/// Evaluated metrics and gate verdict for a single daily-frequency tier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScaleTierVerdict {
    pub daily_trades: u64,
    pub net_ev_usd: f64,
    pub ev_per_trade_usd: f64,
    pub profit_factor: f64,
    pub sharpe: f64,
    pub sharpe_drop_ratio: f64,
    pub max_drawdown_usd: f64,
    pub fee_to_gross_ratio: f64,
    pub avg_slippage_bps: f64,
    pub passed: bool,
    pub failures: Vec<String>,
}

/// Full frequency-scaling stress report (`100 -> 300 -> 600 -> 1000` trades/day).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScaleStressReport {
    pub tiers: Vec<ScaleTierVerdict>,
    pub max_approved_daily_trades: u64,
    pub ready_for_1000_trades_per_day: bool,
}

/// Validate frequency scaling across ordered daily-trade tiers.
pub fn validate_scale_progression(
    inputs: &[ScaleTierInput],
    cfg: ScaleStressConfig,
) -> ScaleStressReport {
    let mut ordered = inputs.to_vec();
    ordered.sort_by_key(|t| t.daily_trades);

    let baseline = ordered.first().copied();
    let mut verdicts = Vec::with_capacity(ordered.len());
    let mut max_approved = 0u64;

    for tier in ordered {
        let net_ev = tier.gross_profit_usd - tier.gross_loss_usd - tier.total_fees_usd;
        let denom_loss = tier.gross_loss_usd + tier.total_fees_usd;
        let pf = if denom_loss > 0.0 {
            tier.gross_profit_usd / denom_loss
        } else if tier.gross_profit_usd > 0.0 {
            99.9
        } else {
            0.0
        };
        let fee_ratio = if tier.gross_profit_usd > 0.0 {
            tier.total_fees_usd / tier.gross_profit_usd
        } else if tier.total_fees_usd > 0.0 {
            1.0
        } else {
            0.0
        };
        let ev_per_trade = if tier.daily_trades > 0 {
            net_ev / tier.daily_trades as f64
        } else {
            0.0
        };

        let mut failures = Vec::new();
        if net_ev <= 0.0 {
            failures.push(format!("net_ev_usd={:+.2} <= 0", net_ev));
        }
        if pf <= cfg.min_profit_factor {
            failures.push(format!("pf={:.3} <= {:.2}", pf, cfg.min_profit_factor));
        }
        if fee_ratio > cfg.max_fee_to_gross_ratio {
            failures.push(format!(
                "fee_to_gross_ratio={:.3} > {:.2}",
                fee_ratio, cfg.max_fee_to_gross_ratio
            ));
        }

        let mut sharpe_drop_ratio = 0.0;
        if let Some(base) = baseline {
            if base.sharpe > 1e-6 {
                sharpe_drop_ratio = ((base.sharpe - tier.sharpe) / base.sharpe).max(0.0);
                if sharpe_drop_ratio > cfg.max_sharpe_drop_ratio {
                    failures.push(format!(
                        "sharpe_drop_ratio={:.3} > {:.2}",
                        sharpe_drop_ratio, cfg.max_sharpe_drop_ratio
                    ));
                }
            }
            if base.max_drawdown_usd > 1e-6 && base.daily_trades > 0 {
                let expected_scale = (tier.daily_trades as f64 / base.daily_trades as f64).sqrt();
                let dd_limit =
                    base.max_drawdown_usd * expected_scale * cfg.max_dd_growth_multiplier;
                if tier.max_drawdown_usd > dd_limit {
                    failures.push(format!(
                        "max_dd={:.2} > scaled_limit={:.2}",
                        tier.max_drawdown_usd, dd_limit
                    ));
                }
            }
        }

        let passed = failures.is_empty();
        if passed && tier.daily_trades > max_approved {
            max_approved = tier.daily_trades;
        }

        verdicts.push(ScaleTierVerdict {
            daily_trades: tier.daily_trades,
            net_ev_usd: round4(net_ev),
            ev_per_trade_usd: round4(ev_per_trade),
            profit_factor: round4(pf),
            sharpe: round4(tier.sharpe),
            sharpe_drop_ratio: round4(sharpe_drop_ratio),
            max_drawdown_usd: round4(tier.max_drawdown_usd),
            fee_to_gross_ratio: round4(fee_ratio),
            avg_slippage_bps: round4(tier.avg_slippage_bps),
            passed,
            failures,
        });
    }

    let ready_1k = verdicts.iter().any(|v| v.daily_trades >= 1000 && v.passed);

    ScaleStressReport {
        tiers: verdicts,
        max_approved_daily_trades: max_approved,
        ready_for_1000_trades_per_day: ready_1k,
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_validator_approves_healthy_1000_trades_per_day_ramp() {
        let tiers = vec![
            ScaleTierInput {
                daily_trades: 100,
                gross_profit_usd: 220.0,
                gross_loss_usd: 140.0,
                total_fees_usd: 12.0,
                sharpe: 2.1,
                max_drawdown_usd: 60.0,
                avg_slippage_bps: 8.0,
            },
            ScaleTierInput {
                daily_trades: 300,
                gross_profit_usd: 630.0,
                gross_loss_usd: 410.0,
                total_fees_usd: 40.0,
                sharpe: 1.9,
                max_drawdown_usd: 110.0,
                avg_slippage_bps: 12.0,
            },
            ScaleTierInput {
                daily_trades: 600,
                gross_profit_usd: 1_220.0,
                gross_loss_usd: 810.0,
                total_fees_usd: 85.0,
                sharpe: 1.75,
                max_drawdown_usd: 165.0,
                avg_slippage_bps: 16.0,
            },
            ScaleTierInput {
                daily_trades: 1000,
                gross_profit_usd: 1_980.0,
                gross_loss_usd: 1_320.0,
                total_fees_usd: 150.0,
                sharpe: 1.60,
                max_drawdown_usd: 220.0,
                avg_slippage_bps: 22.0,
            },
        ];

        let rep = validate_scale_progression(&tiers, ScaleStressConfig::default());
        assert!(rep.ready_for_1000_trades_per_day);
        assert_eq!(rep.max_approved_daily_trades, 1000);
        assert!(rep.tiers.iter().all(|t| t.passed));
    }

    #[test]
    fn scale_validator_blocks_1000_tier_when_fee_ratio_and_pf_deteriorate() {
        let tiers = vec![
            ScaleTierInput {
                daily_trades: 100,
                gross_profit_usd: 220.0,
                gross_loss_usd: 140.0,
                total_fees_usd: 12.0,
                sharpe: 2.0,
                max_drawdown_usd: 60.0,
                avg_slippage_bps: 8.0,
            },
            ScaleTierInput {
                daily_trades: 1000,
                gross_profit_usd: 1_400.0,
                gross_loss_usd: 1_100.0,
                total_fees_usd: 520.0,
                sharpe: 0.7,
                max_drawdown_usd: 500.0,
                avg_slippage_bps: 85.0,
            },
        ];

        let rep = validate_scale_progression(&tiers, ScaleStressConfig::default());
        assert!(!rep.ready_for_1000_trades_per_day);
        assert_eq!(rep.max_approved_daily_trades, 100);
        assert!(!rep.tiers[1].passed);
        assert!(rep.tiers[1].failures.len() >= 3);
    }
}
