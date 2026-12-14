//! Autonomous Shadow Evolution 2.0: Multi-Latency Counterfactual Evaluator,
//! Regime-Adaptive Auto-Tuning Proposal Engine, and Daily Evolution Report
//! (`《影子进化日报》`) Renderer.
//!
//! Pure, deterministic, side-effect-free kernel module (zero direct filesystem
//! writes, zero live capital access):
//! 1. Replays any evolvable strategy [`ShadowFactory`] across multiple network
//!    latency tiers (`[50ms, 150ms, 300ms, 500ms]`) over identical historical
//!    market trajectories to quantify real latency edge decay (`USD / 100ms`).
//! 2. Detects regime drawdown widening and evaluates bounded `±3%` parameter
//!    mutations across all latency tiers under [`guard`] physical locks before
//!    emitting a verified PR-ready [`RegimeTuningProposal`].
//! 3. Summarizes active/probation strategies, 48-hour Strategy Graveyard
//!    retirements, and multi-latency counterfactual benchmarks into a structured
//!    JSON + Markdown Daily Shadow Evolution Report.

use crate::exit_policy::ExitConfig;
use crate::kline::Kline;
use crate::lifecycle_gate::{ArchivedStrategyRecord, LifecycleState, StrategyLifecycleRegistry};
use crate::model::{CryptoMarket, OrderbookSnapshot};
use crate::shadow_evolution::{ImmutableConfig, guard};
use crate::spot_panic::SpotPanicLevel;
use crate::strategies::shadow_twin::{ShadowFactory, TwinReplay, tick_ctx};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use strategy_logic::params::{KnobSpec, StrategyParams};

pub const DEFAULT_LATENCY_TIERS_MS: [i64; 4] = [50, 150, 300, 500];

/// One deterministic event in a counterfactual replay trajectory.
#[derive(Debug, Clone)]
pub enum CounterfactualEvent {
    Round {
        markets: Vec<CryptoMarket>,
        seeds: Vec<(String, OrderbookSnapshot)>,
        now_ms: i64,
    },
    Book {
        markets: Vec<CryptoMarket>,
        token_id: String,
        book: OrderbookSnapshot,
        round_slot: i64,
        time_left_sec: i64,
        now_ms: i64,
    },
    Spot {
        asset: String,
        price: Decimal,
        now_ms: i64,
    },
    Kline(Kline),
}

/// Replay metrics for one strategy twin at a single injected execution latency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyTierResult {
    pub latency_ms: i64,
    pub trades: u32,
    pub wins: u32,
    #[serde(with = "crate::decimal")]
    pub win_rate_pct: Decimal,
    #[serde(with = "crate::decimal")]
    pub total_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub profit_factor: Decimal,
    #[serde(with = "crate::decimal")]
    pub max_drawdown_usd: Decimal,
}

/// Multi-latency counterfactual evaluation matrix for one strategy parameter set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiLatencyReport {
    pub strategy: String,
    pub tiers: Vec<LatencyTierResult>,
    /// Linear slope of PnL change per +100ms of added execution latency
    /// (`(pnl_high_lat - pnl_low_lat) / ((lat_high - lat_low) / 100)`).
    #[serde(with = "crate::decimal")]
    pub latency_decay_usd_per_100ms: Decimal,
    pub robust_under_high_latency: bool,
}

fn summarize_trades(latency_ms: i64, trades: &[(i64, Decimal)]) -> LatencyTierResult {
    let mut wins = 0u32;
    let mut gross_profit = Decimal::ZERO;
    let mut gross_loss = Decimal::ZERO;
    let mut total_pnl = Decimal::ZERO;
    let mut eq = Decimal::ZERO;
    let mut peak = Decimal::ZERO;
    let mut max_dd = Decimal::ZERO;

    for &(_, pnl) in trades {
        total_pnl += pnl;
        eq += pnl;
        if eq > peak {
            peak = eq;
        }
        let dd = peak - eq;
        if dd > max_dd {
            max_dd = dd;
        }
        if pnl > Decimal::ZERO {
            wins += 1;
            gross_profit += pnl;
        } else if pnl < Decimal::ZERO {
            gross_loss += -pnl;
        }
    }
    let count = trades.len() as u32;
    let win_rate_pct = if count > 0 {
        (Decimal::from(wins) * dec!(100) / Decimal::from(count)).round_dp(2)
    } else {
        Decimal::ZERO
    };
    let profit_factor = if gross_loss > Decimal::ZERO {
        (gross_profit / gross_loss).round_dp(3)
    } else if gross_profit > Decimal::ZERO {
        dec!(100)
    } else {
        Decimal::ZERO
    };

    LatencyTierResult {
        latency_ms,
        trades: count,
        wins,
        win_rate_pct,
        total_pnl_usd: total_pnl.round_dp(4),
        profit_factor,
        max_drawdown_usd: max_dd.round_dp(4),
    }
}

/// Replay `factory` with `params` across every latency tier in `latency_tiers_ms`
/// over the exact same historical trajectory.
pub fn run_multi_latency_counterfactual(
    factory: &dyn ShadowFactory,
    params: &StrategyParams,
    exit_cfg: &ExitConfig,
    events: &[CounterfactualEvent],
    latency_tiers_ms: &[i64],
) -> Option<MultiLatencyReport> {
    let mut tiers = Vec::with_capacity(latency_tiers_ms.len());
    let mut max_ts = 0i64;
    for ev in events {
        let t = match ev {
            CounterfactualEvent::Round { now_ms, .. } => *now_ms,
            CounterfactualEvent::Book { now_ms, .. } => *now_ms,
            CounterfactualEvent::Spot { now_ms, .. } => *now_ms,
            CounterfactualEvent::Kline(k) => k.close_time_ms,
        };
        if t > max_ts {
            max_ts = t;
        }
    }

    for &lat_ms in latency_tiers_ms {
        let twin = factory.make(params)?;
        let mut replay = TwinReplay::new(twin, exit_cfg);
        replay.set_exec_delay_ms(lat_ms);
        for ev in events {
            match ev {
                CounterfactualEvent::Round {
                    markets,
                    seeds,
                    now_ms,
                } => replay.on_round(markets, seeds, *now_ms),
                CounterfactualEvent::Book {
                    markets,
                    token_id,
                    book,
                    round_slot,
                    time_left_sec,
                    now_ms,
                } => {
                    let _ = replay.on_tick(&tick_ctx(
                        markets,
                        token_id,
                        book,
                        *round_slot,
                        *time_left_sec,
                        *now_ms,
                    ));
                }
                CounterfactualEvent::Spot {
                    asset,
                    price,
                    now_ms,
                } => replay.on_spot(asset, *price, *now_ms),
                CounterfactualEvent::Kline(k) => replay.on_kline(k),
            }
        }
        // Settle any remaining open virtual positions at trajectory end.
        replay.on_round(&[], &[], max_ts.saturating_add(1_000));
        let trades = replay.windowed_trades(365 * 86_400, max_ts.saturating_add(1_000));
        tiers.push(summarize_trades(lat_ms, &trades));
    }

    let latency_decay_usd_per_100ms = match (tiers.first(), tiers.last()) {
        (Some(first), Some(last)) if last.latency_ms > first.latency_ms => {
            let span_100ms = Decimal::from(last.latency_ms - first.latency_ms) / dec!(100);
            if span_100ms > Decimal::ZERO {
                ((last.total_pnl_usd - first.total_pnl_usd) / span_100ms).round_dp(4)
            } else {
                Decimal::ZERO
            }
        }
        _ => Decimal::ZERO,
    };

    let robust_under_high_latency = tiers.last().is_some_and(|t| {
        t.trades > 0 && t.total_pnl_usd > Decimal::ZERO && t.profit_factor >= dec!(1.15)
    });

    Some(MultiLatencyReport {
        strategy: factory.strategy(),
        tiers,
        latency_decay_usd_per_100ms,
        robust_under_high_latency,
    })
}

/// Verified parameter-tuning proposal ready for automated Gitea PR creation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegimeTuningProposal {
    pub strategy: String,
    pub regime: String,
    pub knob: String,
    #[serde(with = "crate::decimal")]
    pub old_value: Decimal,
    #[serde(with = "crate::decimal")]
    pub new_value: Decimal,
    #[serde(with = "crate::decimal")]
    pub baseline_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub candidate_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub baseline_max_dd_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub candidate_max_dd_usd: Decimal,
    pub pr_title: String,
    pub pr_body_markdown: String,
}

/// Convert live 24h shadow baseline views into structured multi-latency
/// report entries so `run_daily_evolution_report` surfaces real running shadow
/// performance instead of an empty list.
pub fn build_live_counterfactual_reports(
    views: &[crate::shadow_evolution::VariantView],
    effective_latency_ms: i64,
) -> Vec<MultiLatencyReport> {
    let mut out = Vec::new();
    for v in views.iter().filter(|v| v.is_baseline && v.sample_count > 0) {
        let wins = ((v.win_rate * Decimal::from(v.sample_count)).round())
            .to_string()
            .parse::<u32>()
            .unwrap_or(0)
            .min(v.sample_count);
        let tier = LatencyTierResult {
            latency_ms: effective_latency_ms.max(0),
            trades: v.sample_count,
            wins,
            win_rate_pct: (v.win_rate * dec!(100)).round_dp(2),
            total_pnl_usd: v.total_pnl_usd.round_dp(4),
            profit_factor: v.profit_factor.round_dp(3),
            max_drawdown_usd: Decimal::ZERO,
        };
        let robust = tier.trades >= 10
            && tier.total_pnl_usd > Decimal::ZERO
            && tier.profit_factor >= dec!(1.15);
        out.push(MultiLatencyReport {
            strategy: v.strategy.clone(),
            tiers: vec![tier],
            latency_decay_usd_per_100ms: Decimal::ZERO,
            robust_under_high_latency: robust,
        });
    }
    out.sort_by(|a, b| a.strategy.cmp(&b.strategy));
    out
}

/// Convert live held or recently adopted [`EvolutionProposal`] records into
/// structured [`RegimeTuningProposal`] entries for the daily evolution report.
pub fn regime_proposals_from_evolution(
    regime: SpotPanicLevel,
    proposals: &[crate::shadow_evolution::EvolutionProposal],
) -> Vec<RegimeTuningProposal> {
    use crate::shadow_evolution::ProposalState;
    let mut out = Vec::new();
    for p in proposals {
        if !matches!(p.state, ProposalState::Proposed | ProposalState::Accepted) {
            continue;
        }
        let Some((knob, new_value)) = p
            .to_params
            .iter()
            .find(|(k, nv)| p.from_params.get(k).is_some_and(|ov| ov != *nv))
        else {
            continue;
        };
        let old_value = p.from_params.get(knob).unwrap_or(Decimal::ZERO);
        let pr_title = format!(
            "chore(shadow): tune {}.{} {} -> {} ({:?})",
            p.strategy, knob, old_value, new_value, regime
        );
        let pr_body_markdown = format!(
            "- Strategy: `{}`\n- Knob: `{}` (`{}` -> `{}`)\n- Shadow Baseline PnL: `{}` vs Variant PnL: `{}` (samples={})\n",
            p.strategy,
            knob,
            old_value,
            new_value,
            p.baseline.net_pnl_usd,
            p.variant.net_pnl_usd,
            p.sample_count
        );
        out.push(RegimeTuningProposal {
            strategy: p.strategy.clone(),
            regime: format!("{regime:?}"),
            knob: knob.to_string(),
            old_value,
            new_value,
            baseline_pnl_usd: p.baseline.net_pnl_usd,
            candidate_pnl_usd: p.variant.net_pnl_usd,
            baseline_max_dd_usd: Decimal::ZERO,
            candidate_max_dd_usd: Decimal::ZERO,
            pr_title,
            pr_body_markdown,
        });
    }
    out
}

/// Evaluate single-knob `±3%` perturbations (clamped to declared `KnobSpec`
/// domain & `max_gradient` safety lock) across all latency tiers when a
/// strategy's drawdown widens in `regime`. Returns a verified proposal only
/// when the candidate strictly improves high-latency PnL and does not worsen
/// drawdown.
#[allow(clippy::too_many_arguments)]
pub fn propose_regime_knob_tuning(
    factory: &dyn ShadowFactory,
    regime: SpotPanicLevel,
    base_params: &StrategyParams,
    exit_cfg: &ExitConfig,
    events: &[CounterfactualEvent],
    latency_tiers_ms: &[i64],
    drawdown_trigger_usd: Decimal,
    max_gradient: Decimal,
    immutable: &ImmutableConfig,
) -> Option<RegimeTuningProposal> {
    guard::validate_immutable(immutable).ok()?;
    let baseline =
        run_multi_latency_counterfactual(factory, base_params, exit_cfg, events, latency_tiers_ms)?;
    let base_worst = baseline.tiers.last()?;
    if base_worst.max_drawdown_usd < drawdown_trigger_usd
        && base_worst.total_pnl_usd > Decimal::ZERO
    {
        return None;
    }

    let specs: Vec<KnobSpec> = factory.knobs();
    let step = dec!(0.03);
    let mut best: Option<RegimeTuningProposal> = None;

    for spec in specs.iter().filter(|k| k.min < k.max) {
        let cur_val = base_params.get(&spec.name).unwrap_or(spec.value);
        for dir in [Decimal::ONE + step, Decimal::ONE - step] {
            let mut want = base_params.clone();
            want.set(&spec.name, cur_val * dir);
            let candidate_params = guard::clamped_step(base_params, &want, max_gradient, &specs);
            let new_val = candidate_params.get(&spec.name).unwrap_or(cur_val);
            if new_val == cur_val {
                continue;
            }
            if guard::validate_declared(&candidate_params, &specs).is_err()
                || guard::validate_domain(&candidate_params, &specs).is_err()
                || guard::validate_gradient(base_params, &candidate_params, max_gradient).is_err()
            {
                continue;
            }
            let Some(cand_report) = run_multi_latency_counterfactual(
                factory,
                &candidate_params,
                exit_cfg,
                events,
                latency_tiers_ms,
            ) else {
                continue;
            };
            let Some(cand_worst) = cand_report.tiers.last() else {
                continue;
            };
            let improves_pnl = cand_worst.total_pnl_usd > base_worst.total_pnl_usd;
            let controls_dd = cand_worst.max_drawdown_usd <= base_worst.max_drawdown_usd;
            if improves_pnl && controls_dd {
                let better_than_best = best.as_ref().is_none_or(|b| {
                    cand_worst.total_pnl_usd > b.candidate_pnl_usd
                        || (cand_worst.total_pnl_usd == b.candidate_pnl_usd
                            && cand_worst.max_drawdown_usd < b.candidate_max_dd_usd)
                });
                if better_than_best {
                    let strat = factory.strategy();
                    let reg = regime.as_str().to_string();
                    let pr_title = format!(
                        "tune(shadow): adjust {strat}.{} ({cur_val} -> {new_val}) for {reg} regime",
                        spec.name
                    );
                    let pr_body_markdown = format!(
                        "## Shadow Evolution 2.0 自动调参提案\n\n\
                         - 策略：`{strat}`\n\
                         - 当前 Regime：`{reg}`\n\
                         - 调整旋钮：`{}` (`{cur_val}` → `{new_val}`，已通过 `KnobSpec` 域锁与 `±{}` 梯度锁校验)\n\
                         - 高延迟反事实 PnL：`${}` → `${}`\n\
                         - 高延迟最大回撤：`${}` → `${}`\n\
                         - 放行条件：待人工审阅与 Shadow 24h 复验后合并上线。\n",
                        spec.name,
                        (max_gradient * dec!(100)).round_dp(1),
                        base_worst.total_pnl_usd,
                        cand_worst.total_pnl_usd,
                        base_worst.max_drawdown_usd,
                        cand_worst.max_drawdown_usd,
                    );
                    best = Some(RegimeTuningProposal {
                        strategy: strat,
                        regime: reg,
                        knob: spec.name.clone(),
                        old_value: cur_val,
                        new_value: new_val,
                        baseline_pnl_usd: base_worst.total_pnl_usd,
                        candidate_pnl_usd: cand_worst.total_pnl_usd,
                        baseline_max_dd_usd: base_worst.max_drawdown_usd,
                        candidate_max_dd_usd: cand_worst.max_drawdown_usd,
                        pr_title,
                        pr_body_markdown,
                    });
                }
            }
        }
    }
    best
}

/// Live pairwise strategy return correlation entry surfaced over `quant.telemetry`
/// so the Strategy Miner avoids admitting collinear clones into Probation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrelatedStrategyPair {
    pub strategy_a: String,
    pub strategy_b: String,
    pub pearson_r: f64,
}

/// Consolidated quantitative feedback-loop telemetry captured in the daily
/// evolution report and live observability snapshots.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuantTelemetrySnapshot {
    pub fair_value_brier_score: f64,
    pub fair_value_samples: usize,
    pub fair_value_tail_overconfidence_bias: f64,
    pub fair_value_effective_tail_scale: f64,
    #[serde(with = "crate::decimal")]
    pub fair_value_size_scale: Decimal,
    pub ev_overpriced_tp_exits: u64,
    pub ev_fv_salvage_exits: u64,
    #[serde(default)]
    pub execution_friction: Vec<crate::sre::StrategyFrictionSummary>,
    #[serde(default)]
    pub dynamic_bulkhead_weights: Vec<crate::risk::bulkhead::DynamicWeightSnapshot>,
    #[serde(default)]
    pub lifecycle_active: Vec<String>,
    #[serde(default)]
    pub lifecycle_probation: Vec<String>,
    #[serde(default)]
    pub lifecycle_retired: Vec<String>,
    #[serde(default)]
    pub market_regime: String,
    #[serde(default)]
    pub market_pattern: String,
    #[serde(default)]
    pub kernel_killed: bool,
    #[serde(default)]
    pub correlated_strategy_pairs: Vec<CorrelatedStrategyPair>,
}

/// Complete daily audit artifact (`《影子进化日报》`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyEvolutionReport {
    pub report_date_utc: String,
    pub generated_at_ms: i64,
    pub regime: String,
    pub active_strategies: Vec<String>,
    pub probation_strategies: Vec<String>,
    pub newly_buried_graveyard: Vec<ArchivedStrategyRecord>,
    pub total_graveyard_count: usize,
    pub counterfactuals: Vec<MultiLatencyReport>,
    pub tuning_proposals: Vec<RegimeTuningProposal>,
    #[serde(default)]
    pub quant_telemetry: QuantTelemetrySnapshot,
}

impl DailyEvolutionReport {
    pub fn build(
        report_date_utc: impl Into<String>,
        generated_at_ms: i64,
        regime: SpotPanicLevel,
        lifecycle: &mut StrategyLifecycleRegistry,
        counterfactuals: Vec<MultiLatencyReport>,
        tuning_proposals: Vec<RegimeTuningProposal>,
    ) -> Self {
        let newly_buried_graveyard = lifecycle.sweep_graveyard(generated_at_ms);
        Self {
            report_date_utc: report_date_utc.into(),
            generated_at_ms,
            regime: regime.as_str().to_string(),
            active_strategies: lifecycle.strategies_in_state(LifecycleState::Active),
            probation_strategies: lifecycle.strategies_in_state(LifecycleState::Probation),
            newly_buried_graveyard,
            total_graveyard_count: lifecycle.archived_records().len(),
            counterfactuals,
            tuning_proposals,
            quant_telemetry: QuantTelemetrySnapshot::default(),
        }
    }

    /// Attach live quantitative feedback-loop telemetry (calibration, EV exits,
    /// execution friction, and dynamic bulkhead weights) to this report.
    pub fn with_quant_telemetry(mut self, telemetry: QuantTelemetrySnapshot) -> Self {
        self.quant_telemetry = telemetry;
        self
    }

    /// Format a Unix epoch timestamp (ms) into a `YYYY-MM-DD` UTC calendar date string
    /// using the proleptic Gregorian civil-from-days algorithm (zero external date crates).
    pub fn utc_date_string(ts_ms: i64) -> String {
        let z = ts_ms.div_euclid(86_400_000) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = if m <= 2 { y + 1 } else { y };
        format!("{year:04}-{m:02}-{d:02}")
    }

    /// Serialize the daily evolution report to pretty-printed JSON for `StoreApi`
    /// persistence and audit inspection.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Render the human-readable `《影子进化日报》` Markdown document.
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("# 影子进化日报（{}）\n\n", self.report_date_utc));
        out.push_str(&format!(
            "- 生成时间戳：`{}`\n- 当前市场 Regime：`{}`\n- Active 策略数：`{}` | Probation 策略数：`{}` | 策略墓地累计：`{}`（本日新增淘汰：`{}`）\n\n",
            self.generated_at_ms,
            self.regime,
            self.active_strategies.len(),
            self.probation_strategies.len(),
            self.total_graveyard_count,
            self.newly_buried_graveyard.len(),
        ));

        out.push_str("## 1. 多延迟反事实轨迹矩阵（Shadow Evolution 2.0）\n\n");
        if self.counterfactuals.is_empty() {
            out.push_str("本日无多延迟反事实回放记录。\n\n");
        } else {
            out.push_str("| 策略 | 延迟 (ms) | 成交笔数 | 胜率 | 净 PnL (USD) | PF | 最大回撤 (USD) | 延迟衰减 (USD/100ms) | 高延迟稳健 |\n");
            out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|:---:|\n");
            for cf in &self.counterfactuals {
                for tier in &cf.tiers {
                    out.push_str(&format!(
                        "| `{}` | {} | {} | {}% | {} | {} | {} | {} | {} |\n",
                        cf.strategy,
                        tier.latency_ms,
                        tier.trades,
                        tier.win_rate_pct,
                        tier.total_pnl_usd,
                        tier.profit_factor,
                        tier.max_drawdown_usd,
                        cf.latency_decay_usd_per_100ms,
                        if cf.robust_under_high_latency {
                            "PASS"
                        } else {
                            "WARN"
                        }
                    ));
                }
            }
            out.push('\n');
        }

        out.push_str("## 2. Regime 自适应自动调参提案\n\n");
        if self.tuning_proposals.is_empty() {
            out.push_str("当前 Regime 下无触发回撤自动调参的策略，保持现网参数不变。\n\n");
        } else {
            for p in &self.tuning_proposals {
                out.push_str(&format!(
                    "- **{}**：`{}` `{}` → `{}`（高延迟 PnL `{}` → `{}`，MaxDD `{}` → `{}`）\n",
                    p.strategy,
                    p.knob,
                    p.old_value,
                    p.new_value,
                    p.baseline_pnl_usd,
                    p.candidate_pnl_usd,
                    p.baseline_max_dd_usd,
                    p.candidate_max_dd_usd
                ));
            }
            out.push('\n');
        }

        out.push_str("## 3. 策略墓地（48h 持续失效自动淘汰）\n\n");
        if self.newly_buried_graveyard.is_empty() {
            out.push_str("本日无新增 48h 持续失效淘汰策略。\n\n");
        } else {
            for g in &self.newly_buried_graveyard {
                out.push_str(&format!(
                    "- `{}`（原状态 `{}`，淘汰原因：{}）\n",
                    g.strategy,
                    g.previous_state.as_str(),
                    g.reason
                ));
            }
            out.push('\n');
        }

        let qt = &self.quant_telemetry;
        out.push_str("## 4. 量化闭环与执行摩擦归因\n\n");
        out.push_str(&format!(
            "- Fair-Value 概率校准：样本 `{}` | Brier `{:.4}` | 高概率尾偏 `{:+.4}` | 有效尾分散系数 `{:.2}` | 杠杆缩放 `{}`\n",
            qt.fair_value_samples,
            qt.fair_value_brier_score,
            qt.fair_value_tail_overconfidence_bias,
            qt.fair_value_effective_tail_scale,
            qt.fair_value_size_scale,
        ));
        out.push_str(&format!(
            "- EV 最优平仓归因：过热锁利 `{}` 次 | 胜率塌陷残值止损 `{}` 次\n\n",
            qt.ev_overpriced_tp_exits, qt.ev_fv_salvage_exits,
        ));

        if !qt.execution_friction.is_empty() {
            out.push_str("| 策略 | Taker 样本 | 实盘滑点 | 抑制升级 | Maker 样本 | 5s 逆向成本 | 自适应 Fade (bps) |\n");
            out.push_str("|---|---:|---:|:---:|---:|---:|---:|\n");
            for f in &qt.execution_friction {
                out.push_str(&format!(
                    "| `{}` | {} | {} | {} | {} | {} | {:.1} |\n",
                    f.strategy,
                    f.taker_samples,
                    f.expected_taker_slippage,
                    if f.taker_upgrade_suppressed {
                        "YES"
                    } else {
                        "NO"
                    },
                    f.maker_samples,
                    f.expected_maker_adverse_cost,
                    f.effective_quote_fade_bps,
                ));
            }
            out.push('\n');
        }

        if !qt.dynamic_bulkhead_weights.is_empty() {
            out.push_str("| 风险舱壁分类 | 基准权重 | 动态有效权重 | 已验证笔数 | Sharpe 代理 |\n");
            out.push_str("|---|---:|---:|---:|---:|\n");
            for w in &qt.dynamic_bulkhead_weights {
                out.push_str(&format!(
                    "| `{}` | {}% | {}% | {} | {:.3} |\n",
                    w.category.as_str(),
                    (w.base_pct * dec!(100)).round_dp(2),
                    (w.effective_pct * dec!(100)).round_dp(2),
                    w.closed_trades,
                    w.sharpe_proxy,
                ));
            }
            out.push('\n');
        }

        out
    }
}

#[cfg(test)]
mod spot_and_report_wiring_tests {
    use super::*;
    use crate::shadow_evolution::VariantView;
    use crate::strategies::EngineStrategy;

    #[test]
    fn counterfactual_event_spot_reaches_twin_and_live_summaries_populate() {
        use std::sync::{Arc, Mutex};

        struct SpotCountingTwin {
            seen: Arc<Mutex<usize>>,
        }
        impl EngineStrategy for SpotCountingTwin {
            fn name(&self) -> &str {
                "spot_counter_test"
            }
            fn on_book(&mut self, _: &str, _: &OrderbookSnapshot, _: i64) {}
            fn on_round(&mut self, _: i64, _: i64, _: i64) {}
            fn on_spot(&mut self, _: &str, _: Decimal, _: i64) {
                *self.seen.lock().unwrap() += 1;
            }
            fn find_candidates(
                &mut self,
                _: &crate::strategies::StrategyCtx<'_>,
            ) -> Vec<crate::signal::TradeSignal> {
                Vec::new()
            }
        }
        struct SpotFactory {
            seen: Arc<Mutex<usize>>,
        }
        impl ShadowFactory for SpotFactory {
            fn strategy(&self) -> String {
                "spot_counter_test".into()
            }
            fn knobs(&self) -> Vec<KnobSpec> {
                Vec::new()
            }
            fn make(&self, _: &StrategyParams) -> Option<Box<dyn EngineStrategy>> {
                Some(Box::new(SpotCountingTwin {
                    seen: Arc::clone(&self.seen),
                }))
            }
        }

        let seen = Arc::new(Mutex::new(0usize));
        let factory = SpotFactory {
            seen: Arc::clone(&seen),
        };
        let events = vec![
            CounterfactualEvent::Spot {
                asset: "BTC".into(),
                price: dec!(65000),
                now_ms: 1_000,
            },
            CounterfactualEvent::Spot {
                asset: "BTC:RAW".into(),
                price: dec!(65020),
                now_ms: 2_000,
            },
        ];
        let report = run_multi_latency_counterfactual(
            &factory,
            &StrategyParams::new(),
            &ExitConfig::default(),
            &events,
            &[50, 250],
        )
        .expect("counterfactual report");
        assert_eq!(report.tiers.len(), 2);
        assert_eq!(
            *seen.lock().unwrap(),
            4,
            "2 spot events x 2 latency tiers must reach the twin"
        );

        let views = vec![VariantView {
            id: "baseline".into(),
            label: "live(baseline)".into(),
            strategy: "late_drift_5m_maker".into(),
            sample_count: 20,
            win_rate: dec!(0.80),
            profit_factor: dec!(1.85),
            total_pnl_usd: dec!(14.50),
            age_sec: 7200,
            is_baseline: true,
        }];
        let live_cf = build_live_counterfactual_reports(&views, 120);
        assert_eq!(live_cf.len(), 1);
        assert!(live_cf[0].robust_under_high_latency);
        assert_eq!(live_cf[0].tiers[0].trades, 20);
    }
}
