//! Statistical Promotion & Retirement Governance Gate (v0.4.5 Step 3).
//!
//! Builds directly on:
//! - [`crate::attribution::compute_strategy_ev`] (single canonical EV source of truth)
//! - [`crate::strategy_lifecycle::bootstrap_mean_ci`] (existing deterministic 95% Bootstrap CI)
//!
//! Enforces three non-negotiable invariants:
//! 1. **Probation default**: every newly admitted strategy starts in
//!    [`LifecycleState::Probation`] with a reduced position-size multiplier
//!    (`probation_size_scale = 0.25`) until statistical promotion passes.
//! 2. **Automatic promotion & retirement + archival**:
//!    - Promotion (`Probation -> Active`): `verified_trades >= min_promotion_trades`,
//!      `unverified_trades == 0`, real-cost 95% Bootstrap CI `lower_95 > 0`,
//!      `verified_max_drawdown_usd <= max_promotion_drawdown_usd`, and
//!      drawdown-penalized EV score `> 0`.
//!    - Retirement (`Probation | Active -> Retired`): `verified_max_drawdown_usd >
//!      max_retirement_drawdown_usd`, OR rolling window (`>= min_retirement_trades`)
//!      has 95% Bootstrap CI `upper_95 < 0` or `lower_95 < retirement_ev_floor_usd`,
//!      OR operator `force_retire = true`. Auto-disables and archives an immutable
//!      [`ArchivedStrategyRecord`].
//! 3. **No-bypass monotonic override**: [`OperatorGateOverride`] can ONLY tighten
//!    thresholds or force retirement (`apply_tighten_only`), never loosen or bypass
//!    the statistical gate.

use crate::attribution::{StrategyEvReport, compute_strategy_ev};
use crate::strategy_lifecycle::{
    BootstrapCi, DEFAULT_BOOTSTRAP_RESAMPLES, DEFAULT_CLUSTER_BUCKET_MS,
    bootstrap_clustered_mean_ci,
};
use crate::trade::TradeRecord;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// First-class lifecycle state of a strategy. New strategies always start in `Probation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    #[default]
    Probation,
    Active,
    Retired,
}

impl LifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probation => "probation",
            Self::Active => "active",
            Self::Retired => "retired",
        }
    }

    pub fn is_entry_allowed(self) -> bool {
        !matches!(self, Self::Retired)
    }
}

pub const DEFAULT_GRAVEYARD_STALE_HOURS: i64 = 48;

fn default_graveyard_stale_hours() -> i64 {
    DEFAULT_GRAVEYARD_STALE_HOURS
}

fn default_cluster_bucket_ms() -> i64 {
    DEFAULT_CLUSTER_BUCKET_MS
}

/// Baseline statistical promotion & retirement gate parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleGateConfig {
    pub min_promotion_trades: usize,
    pub min_retirement_trades: usize,
    pub rolling_window_trades: usize,
    pub bootstrap_resamples: usize,
    /// Round-cluster window width in ms for block bootstrap resampling (default 5m).
    #[serde(default = "default_cluster_bucket_ms")]
    pub cluster_bucket_ms: i64,
    #[serde(with = "crate::decimal")]
    pub max_promotion_drawdown_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub max_retirement_drawdown_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub retirement_ev_floor_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub drawdown_penalty_lambda: Decimal,
    #[serde(with = "crate::decimal")]
    pub probation_size_scale: Decimal,
    /// Continuous hours a strategy may remain degraded (negative net EV) before
    /// automatic burial into the Strategy Graveyard (default 48h).
    #[serde(default = "default_graveyard_stale_hours")]
    pub graveyard_stale_hours: i64,
}

impl Default for LifecycleGateConfig {
    fn default() -> Self {
        Self {
            min_promotion_trades: 50,
            min_retirement_trades: 30,
            rolling_window_trades: 100,
            bootstrap_resamples: DEFAULT_BOOTSTRAP_RESAMPLES,
            cluster_bucket_ms: DEFAULT_CLUSTER_BUCKET_MS,
            max_promotion_drawdown_usd: dec!(50),
            max_retirement_drawdown_usd: dec!(100),
            retirement_ev_floor_usd: dec!(-0.50),
            drawdown_penalty_lambda: dec!(0.10),
            probation_size_scale: dec!(0.25),
            graveyard_stale_hours: DEFAULT_GRAVEYARD_STALE_HOURS,
        }
    }
}

/// Tighten-only operator override (v0.4.5 Step 3.3).
/// Structurally cannot bypass or loosen the statistical baseline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperatorGateOverride {
    pub min_promotion_trades: Option<usize>,
    #[serde(default, with = "crate::decimal::opt")]
    pub max_promotion_drawdown_usd: Option<Decimal>,
    #[serde(default, with = "crate::decimal::opt")]
    pub max_retirement_drawdown_usd: Option<Decimal>,
    #[serde(default, with = "crate::decimal::opt")]
    pub retirement_ev_floor_usd: Option<Decimal>,
    #[serde(default, with = "crate::decimal::opt")]
    pub probation_size_scale: Option<Decimal>,
    #[serde(default)]
    pub force_retire: bool,
    pub reason: Option<String>,
}

impl OperatorGateOverride {
    /// Monotonically tightens `base`; any looser value is clamped to `base`.
    pub fn apply_tighten_only(&self, base: &LifecycleGateConfig) -> LifecycleGateConfig {
        let mut eff = base.clone();
        if let Some(n) = self.min_promotion_trades {
            eff.min_promotion_trades = eff.min_promotion_trades.max(n);
        }
        if let Some(dd) = self.max_promotion_drawdown_usd
            && dd >= Decimal::ZERO
        {
            eff.max_promotion_drawdown_usd = eff.max_promotion_drawdown_usd.min(dd);
        }
        if let Some(dd) = self.max_retirement_drawdown_usd
            && dd >= Decimal::ZERO
        {
            eff.max_retirement_drawdown_usd = eff.max_retirement_drawdown_usd.min(dd);
        }
        if let Some(floor) = self.retirement_ev_floor_usd {
            eff.retirement_ev_floor_usd = eff.retirement_ev_floor_usd.max(floor);
        }
        if let Some(scale) = self.probation_size_scale
            && scale > Decimal::ZERO
        {
            eff.probation_size_scale = eff.probation_size_scale.min(scale);
        }
        eff
    }
}

/// Immutable archive record created upon automatic or operator-forced retirement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedStrategyRecord {
    pub strategy: String,
    pub retired_at_ms: i64,
    pub previous_state: LifecycleState,
    pub reason: String,
    pub ev_report: StrategyEvReport,
    pub rolling_bootstrap_ci: Option<BootstrapCi>,
}

/// Auditable verdict returned by [`evaluate_lifecycle_gate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleDecision {
    pub strategy: String,
    pub previous_state: LifecycleState,
    pub next_state: LifecycleState,
    pub transitioned: bool,
    #[serde(with = "crate::decimal")]
    pub size_scale: Decimal,
    pub reason: String,
    pub ev_report: StrategyEvReport,
    pub full_bootstrap_ci: Option<BootstrapCi>,
    pub rolling_bootstrap_ci: Option<BootstrapCi>,
    #[serde(default, with = "crate::decimal::opt")]
    pub penalized_ev_score_usd: Option<Decimal>,
    pub archived_record: Option<ArchivedStrategyRecord>,
}

fn empty_ev_report(strategy: &str) -> StrategyEvReport {
    StrategyEvReport {
        strategy: strategy.to_string(),
        source_table: "trades".to_string(),
        total_trades: 0,
        verified_trades: 0,
        unverified_trades: 0,
        gross_pnl_usd: Decimal::ZERO,
        fees_usd: Decimal::ZERO,
        known_slippage_usd: Decimal::ZERO,
        unknown_slippage_trades: 0,
        settlement_pnl_usd: Decimal::ZERO,
        mid_round_exit_pnl_usd: Decimal::ZERO,
        total_net_pnl_usd: Decimal::ZERO,
        verified_net_pnl_usd: Decimal::ZERO,
        unverified_net_pnl_usd: Decimal::ZERO,
        net_ev_per_trade_usd: None,
        p99_single_loss_usd: None,
        verified_max_drawdown_usd: Decimal::ZERO,
        traces: Vec::new(),
    }
}

/// Evaluates a strategy's lifecycle transition using the single canonical EV
/// report from [`compute_strategy_ev`] and the deterministic 95% Bootstrap CI
/// from [`bootstrap_mean_ci`].
pub fn evaluate_lifecycle_gate(
    strategy: &str,
    current_state: LifecycleState,
    trades: &[TradeRecord],
    base_cfg: &LifecycleGateConfig,
    operator_override: Option<&OperatorGateOverride>,
    now_ms: i64,
) -> LifecycleDecision {
    let eff_cfg = match operator_override {
        Some(ov) => ov.apply_tighten_only(base_cfg),
        None => base_cfg.clone(),
    };
    let force_retire = operator_override.is_some_and(|ov| ov.force_retire);

    let strat_trades: Vec<TradeRecord> = trades
        .iter()
        .filter(|t| t.strategy == strategy)
        .cloned()
        .collect();

    let ev_report = compute_strategy_ev(&strat_trades)
        .into_iter()
        .find(|r| r.strategy == strategy)
        .unwrap_or_else(|| empty_ev_report(strategy));

    let verified_timed_pnls: Vec<(i64, Decimal)> = ev_report
        .traces
        .iter()
        .filter(|t| t.verified)
        .map(|t| (t.exited_at_ms, t.net_pnl_usd))
        .collect();
    let max_dd = ev_report.verified_max_drawdown_usd;

    let full_ci = bootstrap_clustered_mean_ci(
        &verified_timed_pnls,
        eff_cfg.cluster_bucket_ms,
        eff_cfg.bootstrap_resamples,
    );
    let rolling_start = verified_timed_pnls
        .len()
        .saturating_sub(eff_cfg.rolling_window_trades);
    let rolling_slice = &verified_timed_pnls[rolling_start..];
    let rolling_ci = bootstrap_clustered_mean_ci(
        rolling_slice,
        eff_cfg.cluster_bucket_ms,
        eff_cfg.bootstrap_resamples,
    );

    let penalized_ev_score_usd = full_ci.as_ref().map(|ci| {
        let n_dec = Decimal::from(ci.sample_size.max(1) as u64);
        let penalty = eff_cfg.drawdown_penalty_lambda * (max_dd / n_dec);
        (ci.lower_95 - penalty).round_dp(4)
    });

    if current_state == LifecycleState::Retired {
        return LifecycleDecision {
            strategy: strategy.to_string(),
            previous_state: current_state,
            next_state: LifecycleState::Retired,
            transitioned: false,
            size_scale: Decimal::ZERO,
            reason: "already_retired".to_string(),
            ev_report,
            full_bootstrap_ci: full_ci,
            rolling_bootstrap_ci: rolling_ci,
            penalized_ev_score_usd,
            archived_record: None,
        };
    }

    // 1) Retirement triggers (fail-closed priority).
    let retire_reason: Option<String> = if force_retire {
        Some(
            operator_override
                .and_then(|ov| ov.reason.clone())
                .unwrap_or_else(|| "operator_force_retire".to_string()),
        )
    } else if max_dd > eff_cfg.max_retirement_drawdown_usd {
        Some(format!(
            "drawdown_breach: max_dd=${max_dd} > limit=${}",
            eff_cfg.max_retirement_drawdown_usd
        ))
    } else if rolling_slice.len() >= eff_cfg.min_retirement_trades {
        if let Some(ref rci) = rolling_ci {
            if rci.upper_95 < Decimal::ZERO {
                Some(format!(
                    "rolling_ev_negative_ci: rolling_n={} upper_95=${} < 0",
                    rci.sample_size, rci.upper_95
                ))
            } else if rci.mean < Decimal::ZERO && rci.lower_95 < eff_cfg.retirement_ev_floor_usd {
                Some(format!(
                    "rolling_ev_floor_breach: rolling_n={} mean=${} < 0 and lower_95=${} < floor=${}",
                    rci.sample_size, rci.mean, rci.lower_95, eff_cfg.retirement_ev_floor_usd
                ))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if let Some(reason) = retire_reason {
        let archived = ArchivedStrategyRecord {
            strategy: strategy.to_string(),
            retired_at_ms: now_ms,
            previous_state: current_state,
            reason: reason.clone(),
            ev_report: ev_report.clone(),
            rolling_bootstrap_ci: rolling_ci.clone(),
        };
        return LifecycleDecision {
            strategy: strategy.to_string(),
            previous_state: current_state,
            next_state: LifecycleState::Retired,
            transitioned: true,
            size_scale: Decimal::ZERO,
            reason,
            ev_report,
            full_bootstrap_ci: full_ci,
            rolling_bootstrap_ci: rolling_ci,
            penalized_ev_score_usd,
            archived_record: Some(archived),
        };
    }

    // 2) Promotion gate for Probation strategies.
    if current_state == LifecycleState::Probation {
        if ev_report.verified_trades < eff_cfg.min_promotion_trades as u64 {
            return LifecycleDecision {
                strategy: strategy.to_string(),
                previous_state: current_state,
                next_state: LifecycleState::Probation,
                transitioned: false,
                size_scale: eff_cfg.probation_size_scale,
                reason: format!(
                    "probation_insufficient_samples: verified_n={} < min={}",
                    ev_report.verified_trades, eff_cfg.min_promotion_trades
                ),
                ev_report,
                full_bootstrap_ci: full_ci,
                rolling_bootstrap_ci: rolling_ci,
                penalized_ev_score_usd,
                archived_record: None,
            };
        }
        if ev_report.unverified_trades > 0 {
            return LifecycleDecision {
                strategy: strategy.to_string(),
                previous_state: current_state,
                next_state: LifecycleState::Probation,
                transitioned: false,
                size_scale: eff_cfg.probation_size_scale,
                reason: format!(
                    "probation_unverified_fallback_trades: unverified_n={} must reconcile first",
                    ev_report.unverified_trades
                ),
                ev_report,
                full_bootstrap_ci: full_ci,
                rolling_bootstrap_ci: rolling_ci,
                penalized_ev_score_usd,
                archived_record: None,
            };
        }
        if max_dd > eff_cfg.max_promotion_drawdown_usd {
            return LifecycleDecision {
                strategy: strategy.to_string(),
                previous_state: current_state,
                next_state: LifecycleState::Probation,
                transitioned: false,
                size_scale: eff_cfg.probation_size_scale,
                reason: format!(
                    "probation_drawdown_above_gate: max_dd=${max_dd} > promo_limit=${}",
                    eff_cfg.max_promotion_drawdown_usd
                ),
                ev_report,
                full_bootstrap_ci: full_ci,
                rolling_bootstrap_ci: rolling_ci,
                penalized_ev_score_usd,
                archived_record: None,
            };
        }
        if let Some(ref ci) = full_ci {
            let penalized_ok = penalized_ev_score_usd.is_some_and(|s| s > Decimal::ZERO);
            if ci.lower_95 > Decimal::ZERO && penalized_ok {
                return LifecycleDecision {
                    strategy: strategy.to_string(),
                    previous_state: current_state,
                    next_state: LifecycleState::Active,
                    transitioned: true,
                    size_scale: Decimal::ONE,
                    reason: format!(
                        "promoted: verified_n={} lower_95=${} > 0 max_dd=${}",
                        ci.sample_size, ci.lower_95, max_dd
                    ),
                    ev_report,
                    full_bootstrap_ci: full_ci,
                    rolling_bootstrap_ci: rolling_ci,
                    penalized_ev_score_usd,
                    archived_record: None,
                };
            }
            return LifecycleDecision {
                strategy: strategy.to_string(),
                previous_state: current_state,
                next_state: LifecycleState::Probation,
                transitioned: false,
                size_scale: eff_cfg.probation_size_scale,
                reason: format!(
                    "probation_ci_not_positive: verified_n={} lower_95=${} penalized={:?}",
                    ci.sample_size, ci.lower_95, penalized_ev_score_usd
                ),
                ev_report,
                full_bootstrap_ci: full_ci,
                rolling_bootstrap_ci: rolling_ci,
                penalized_ev_score_usd,
                archived_record: None,
            };
        }
        return LifecycleDecision {
            strategy: strategy.to_string(),
            previous_state: current_state,
            next_state: LifecycleState::Probation,
            transitioned: false,
            size_scale: eff_cfg.probation_size_scale,
            reason: format!(
                "probation_insufficient_round_clusters: verified_n={} needs >= 2 distinct round buckets",
                ev_report.verified_trades
            ),
            ev_report,
            full_bootstrap_ci: full_ci,
            rolling_bootstrap_ci: rolling_ci,
            penalized_ev_score_usd,
            archived_record: None,
        };
    }

    LifecycleDecision {
        strategy: strategy.to_string(),
        previous_state: current_state,
        next_state: LifecycleState::Active,
        transitioned: false,
        size_scale: Decimal::ONE,
        reason: "active_within_statistical_bounds".to_string(),
        ev_report,
        full_bootstrap_ci: full_ci,
        rolling_bootstrap_ci: rolling_ci,
        penalized_ev_score_usd,
        archived_record: None,
    }
}

/// Returns true for autonomous strategies emitted by `strategy_miner` (`mined_*`),
/// which must always fail-closed into `Probation` sizing until statistically promoted.
pub fn is_mined_strategy(strategy: &str) -> bool {
    strategy.starts_with("mined_")
}

/// StoreApi `account_settings` key for persisting 48h graveyard timers and archived records.
pub const LIFECYCLE_PERSISTENCE_SETTING: &str = "quant.lifecycle_graveyard.v1";

fn default_graveyard_enabled() -> bool {
    true
}

/// Serializable lifecycle graveyard switch, degradation timers, revival watermarks,
/// and blacklist archive records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecyclePersistenceState {
    #[serde(default = "default_graveyard_enabled")]
    pub graveyard_enabled: bool,
    #[serde(default)]
    pub degraded_since_ms: BTreeMap<String, i64>,
    #[serde(default)]
    pub archived: Vec<ArchivedStrategyRecord>,
    /// Per-strategy operator revival/reset watermarks (ms). Trades older than
    /// this watermark are ignored by automatic graveyard/degradation checks.
    #[serde(default)]
    pub revived_since_ms: BTreeMap<String, i64>,
    /// Global operator clear/reset watermark (ms). Trades older than this
    /// watermark never re-bury or re-degrade strategies after a clear/reset.
    #[serde(default)]
    pub cleared_before_ms: i64,
}

impl Default for LifecyclePersistenceState {
    fn default() -> Self {
        Self {
            graveyard_enabled: true,
            degraded_since_ms: BTreeMap::new(),
            archived: Vec::new(),
            revived_since_ms: BTreeMap::new(),
            cleared_before_ms: 0,
        }
    }
}

/// In-memory lifecycle registry managing probation admission, statistical
/// promotion/retirement, and user-manageable graveyard blacklist records.
#[derive(Debug, Clone)]
pub struct StrategyLifecycleRegistry {
    pub config: LifecycleGateConfig,
    graveyard_enabled: bool,
    states: BTreeMap<String, LifecycleState>,
    overrides: BTreeMap<String, OperatorGateOverride>,
    archived: Vec<ArchivedStrategyRecord>,
    /// First timestamp (ms) at which each non-retired strategy entered sustained
    /// negative-EV degradation; cleared on recovery, triggers 48h Graveyard burial.
    degraded_since_ms: BTreeMap<String, i64>,
    /// Per-strategy revival watermarks (ms) set when an operator removes a
    /// strategy from the graveyard or resets its degradation timer.
    revived_since_ms: BTreeMap<String, i64>,
    /// Global clear/reset watermark (ms) set when an operator clears the
    /// graveyard or resets trading.
    cleared_before_ms: i64,
}

impl Default for StrategyLifecycleRegistry {
    fn default() -> Self {
        Self::new(LifecycleGateConfig::default())
    }
}

impl StrategyLifecycleRegistry {
    pub fn new(config: LifecycleGateConfig) -> Self {
        Self {
            config,
            graveyard_enabled: true,
            states: BTreeMap::new(),
            overrides: BTreeMap::new(),
            archived: Vec::new(),
            degraded_since_ms: BTreeMap::new(),
            revived_since_ms: BTreeMap::new(),
            cleared_before_ms: 0,
        }
    }

    pub fn is_graveyard_enabled(&self) -> bool {
        self.graveyard_enabled
    }

    pub fn set_graveyard_enabled(&mut self, enabled: bool) -> bool {
        self.graveyard_enabled = enabled;
        self.graveyard_enabled
    }

    /// Returns true when the graveyard blacklist mechanism is enabled AND
    /// `strategy` is currently retired/blacklisted.
    pub fn is_blocked_by_graveyard(&self, strategy: &str) -> bool {
        self.graveyard_enabled && self.state_of(strategy) == LifecycleState::Retired
    }

    /// Effective timestamp floor (ms) below which historical trades are ignored
    /// for automatic graveyard/degradation evaluation of `strategy`.
    pub fn revival_floor_ms(&self, strategy: &str) -> i64 {
        self.revived_since_ms
            .get(strategy)
            .copied()
            .unwrap_or(0)
            .max(self.cleared_before_ms)
    }

    pub fn export_persistence_state(&self) -> LifecyclePersistenceState {
        LifecyclePersistenceState {
            graveyard_enabled: self.graveyard_enabled,
            degraded_since_ms: self.degraded_since_ms.clone(),
            archived: self.archived.clone(),
            revived_since_ms: self.revived_since_ms.clone(),
            cleared_before_ms: self.cleared_before_ms,
        }
    }

    /// Authoritatively restore persisted graveyard switch, degradation timers,
    /// revival watermarks, and archived blacklist records from SQLite across
    /// process restarts. Replaces any pre-existing retired/archived/degraded
    /// entries so stale boot trade replays can never resurrect cleared records.
    pub fn import_persistence_state(&mut self, state: LifecyclePersistenceState) {
        self.graveyard_enabled = state.graveyard_enabled;
        self.states.retain(|_, st| *st != LifecycleState::Retired);
        self.archived.clear();
        self.degraded_since_ms.clear();
        self.revived_since_ms.clear();
        self.cleared_before_ms = state.cleared_before_ms.max(0);
        for (strat, ts) in state.revived_since_ms {
            if ts > self.cleared_before_ms {
                self.revived_since_ms.insert(strat, ts);
            }
        }
        for rec in state.archived {
            self.states
                .insert(rec.strategy.clone(), LifecycleState::Retired);
            self.degraded_since_ms.remove(&rec.strategy);
            let dup = self.archived.iter().any(|a| a.strategy == rec.strategy);
            if !dup {
                self.archived.push(rec);
            }
        }
        for (strat, ts) in state.degraded_since_ms {
            if ts <= 0 || self.states.get(&strat).copied() == Some(LifecycleState::Retired) {
                continue;
            }
            self.degraded_since_ms
                .entry(strat)
                .and_modify(|existing| {
                    if ts < *existing {
                        *existing = ts;
                    }
                })
                .or_insert(ts);
        }
    }

    /// Clear all tracked lifecycle states, operator overrides, 48h degradation
    /// timers, and archived graveyard records while preserving the operator's
    /// graveyard enabled/disabled toggle.
    pub fn reset_all(&mut self) {
        self.reset_all_at(0);
    }

    /// Same as [`Self::reset_all`], additionally advancing `cleared_before_ms`
    /// when `now_ms > 0` so stale historical trades never re-bury strategies.
    pub fn reset_all_at(&mut self, now_ms: i64) {
        self.states.clear();
        self.overrides.clear();
        self.archived.clear();
        self.degraded_since_ms.clear();
        self.revived_since_ms.clear();
        if now_ms > 0 {
            self.cleared_before_ms = self.cleared_before_ms.max(now_ms);
        }
    }

    /// Manually add a strategy into the graveyard blacklist. Uses an operator
    /// reason so canonical built-in strategies manually blacklisted by the user
    /// remain blacklisted across restarts until explicitly revived.
    pub fn blacklist_strategy(
        &mut self,
        strategy: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> ArchivedStrategyRecord {
        let trimmed = strategy.trim();
        let prev = self.state_of(trimmed);
        let reason_text = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| "operator_manual_blacklist".to_string());
        let rec = ArchivedStrategyRecord {
            strategy: trimmed.to_string(),
            retired_at_ms: now_ms,
            previous_state: prev,
            reason: reason_text,
            ev_report: empty_ev_report(trimmed),
            rolling_bootstrap_ci: None,
        };
        self.states
            .insert(trimmed.to_string(), LifecycleState::Retired);
        self.degraded_since_ms.remove(trimmed);
        self.revived_since_ms.remove(trimmed);
        self.archived.retain(|a| a.strategy != trimmed);
        self.archived.push(rec.clone());
        rec
    }

    /// Remove a strategy from the graveyard blacklist and clear its degradation
    /// timer / force-retire override so it can resume normal routing and trading.
    pub fn revive_strategy(&mut self, strategy: &str) -> bool {
        self.revive_strategy_at(strategy, 0)
    }

    /// Remove a strategy from the graveyard blacklist and record a revival
    /// watermark (`now_ms`) so pre-revival historical trades never re-bury it.
    pub fn revive_strategy_at(&mut self, strategy: &str, now_ms: i64) -> bool {
        let trimmed = strategy.trim();
        let before_archived = self.archived.len();
        self.archived.retain(|a| a.strategy != trimmed);
        let removed_archive = self.archived.len() < before_archived;
        let was_retired = self.states.get(trimmed).copied() == Some(LifecycleState::Retired);
        if was_retired {
            self.states.remove(trimmed);
        }
        let removed_timer = self.degraded_since_ms.remove(trimmed).is_some();
        let removed_force = self
            .overrides
            .get(trimmed)
            .is_some_and(|ov| ov.force_retire);
        if removed_force {
            self.overrides.remove(trimmed);
        }
        if now_ms > 0 && !trimmed.is_empty() {
            let entry = self
                .revived_since_ms
                .entry(trimmed.to_string())
                .or_insert(now_ms);
            if now_ms > *entry {
                *entry = now_ms;
            }
        }
        removed_archive || was_retired || removed_timer || removed_force
    }

    /// Clear all blacklisted/retired strategies and degradation timers while
    /// keeping the graveyard toggle setting intact.
    pub fn clear_graveyard(&mut self) -> usize {
        self.clear_graveyard_at(0)
    }

    /// Clear all blacklisted/retired strategies and degradation timers and
    /// advance `cleared_before_ms` so pre-clear historical trades never re-bury them.
    pub fn clear_graveyard_at(&mut self, now_ms: i64) -> usize {
        let mut cleared: std::collections::BTreeSet<String> =
            self.archived.iter().map(|r| r.strategy.clone()).collect();
        for (strat, &st) in &self.states {
            if st == LifecycleState::Retired {
                cleared.insert(strat.clone());
            }
        }
        let timer_count = self.degraded_since_ms.len();
        self.archived.clear();
        self.degraded_since_ms.clear();
        self.states.retain(|_, st| *st != LifecycleState::Retired);
        self.overrides.retain(|_, ov| !ov.force_retire);
        if now_ms > 0 {
            self.cleared_before_ms = self.cleared_before_ms.max(now_ms);
            self.revived_since_ms
                .retain(|_, ts| *ts > self.cleared_before_ms);
        }
        cleared.len().max(timer_count)
    }

    pub fn degraded_timers(&self) -> &BTreeMap<String, i64> {
        &self.degraded_since_ms
    }

    pub fn is_auto_retirement_reason(reason: &str) -> bool {
        reason.starts_with("drawdown_breach:")
            || reason.starts_with("rolling_ev_negative_ci:")
            || reason.starts_with("rolling_ev_floor_breach:")
            || reason.starts_with("graveyard_48h_sustained_failure:")
    }

    /// Remove legacy automatic graveyard retirements and degradation timers for
    /// canonical Smart-Routing built-in strategies loaded from persisted state
    /// so built-in strategies are never permanently deadlocked across restarts.
    /// Preserves all `mined_*` / custom graveyard records and any explicit
    /// operator force-retire archives.
    pub fn purge_canonical_auto_retirements(&mut self) -> usize {
        let mut purged_strategies: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        self.archived.retain(|rec| {
            let drop_it =
                crate::spot_panic::SpotPanicGuard::is_canonical_managed_strategy(&rec.strategy)
                    && Self::is_auto_retirement_reason(&rec.reason);
            if drop_it {
                purged_strategies.insert(rec.strategy.clone());
            }
            !drop_it
        });
        for strat in &purged_strategies {
            let still_archived = self.archived.iter().any(|r| r.strategy == *strat);
            if !still_archived && self.states.get(strat).copied() == Some(LifecycleState::Retired) {
                self.states.remove(strat);
            }
        }
        let before_degraded = self.degraded_since_ms.len();
        self.degraded_since_ms.retain(|strat, _| {
            !crate::spot_panic::SpotPanicGuard::is_canonical_managed_strategy(strat)
                || self.overrides.contains_key(strat)
        });
        let purged_degraded = before_degraded.saturating_sub(self.degraded_since_ms.len());
        purged_strategies.len() + purged_degraded
    }

    /// Returns true if `strategy` has been explicitly admitted or pinned with an
    /// operator override in this registry.
    pub fn is_tracked(&self, strategy: &str) -> bool {
        self.states.contains_key(strategy) || self.overrides.contains_key(strategy)
    }

    /// Returns true if `strategy` should be automatically evaluated by the
    /// Probation -> Active -> permanent Graveyard lifecycle gate on trade close:
    /// - Autonomous `strategy_miner` packages (`mined_*`) and custom strategies
    ///   outside the canonical Smart-Routing universe are governed.
    /// - Explicitly admitted or operator-overridden strategies stay governed.
    /// - Canonical built-in Smart-Routing strategies rely on reversible 24h EV
    ///   demotion and toxic-fill pauses instead of one-way permanent burial.
    pub fn should_auto_govern(&self, strategy: &str) -> bool {
        !crate::spot_panic::SpotPanicGuard::is_canonical_managed_strategy(strategy)
            || self.is_tracked(strategy)
    }

    /// Admits a strategy if unseen; new strategies always enter in `Probation`.
    pub fn admit(&mut self, strategy: &str) -> LifecycleState {
        *self
            .states
            .entry(strategy.to_string())
            .or_insert(LifecycleState::Probation)
    }

    pub fn state_of(&self, strategy: &str) -> LifecycleState {
        self.states
            .get(strategy)
            .copied()
            .unwrap_or(LifecycleState::Probation)
    }

    fn effective_probation_size_scale(&self, strategy: &str) -> Decimal {
        self.overrides
            .get(strategy)
            .map_or_else(
                || self.config.probation_size_scale,
                |ov| ov.apply_tighten_only(&self.config).probation_size_scale,
            )
            .clamp(Decimal::ZERO, Decimal::ONE)
    }

    /// Position-size multiplier for an explicitly tracked strategy:
    /// - `Active` -> `1.0`
    /// - `Probation` -> effective `probation_size_scale` (default `0.25`, respecting tighten-only override)
    /// - `Retired` -> `0.0`
    /// - Unregistered `mined_*` strategy -> fail-closed `probation_size_scale` so newly
    ///   mined strategies never bypass Probation before their first closed trade.
    /// - Other unregistered strategies -> `1.0` so synthetic/legacy fixtures outside
    ///   lifecycle admission remain unaffected until admitted.
    pub fn active_size_scale(&self, strategy: &str) -> Decimal {
        match self.states.get(strategy).copied() {
            Some(LifecycleState::Active) => Decimal::ONE,
            Some(LifecycleState::Retired) => {
                if self.graveyard_enabled {
                    Decimal::ZERO
                } else if is_mined_strategy(strategy) {
                    self.effective_probation_size_scale(strategy)
                } else {
                    Decimal::ONE
                }
            }
            Some(LifecycleState::Probation) => self.effective_probation_size_scale(strategy),
            None if is_mined_strategy(strategy) => self.effective_probation_size_scale(strategy),
            None => Decimal::ONE,
        }
    }

    pub fn set_operator_override(&mut self, strategy: &str, ov: OperatorGateOverride) {
        self.overrides.insert(strategy.to_string(), ov);
    }

    pub fn archived_records(&self) -> &[ArchivedStrategyRecord] {
        &self.archived
    }

    pub fn strategies_in_state(&self, state: LifecycleState) -> Vec<String> {
        self.states
            .iter()
            .filter(|&(_, &v)| v == state)
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn degraded_since(&self, strategy: &str) -> Option<i64> {
        self.degraded_since_ms.get(strategy).copied()
    }

    /// Sweep all degraded strategies that have remained failing past
    /// `graveyard_stale_hours` (default 48h) into the Strategy Graveyard,
    /// even if the strategy stopped emitting fresh trades.
    pub fn sweep_graveyard(&mut self, now_ms: i64) -> Vec<ArchivedStrategyRecord> {
        if !self.graveyard_enabled {
            return Vec::new();
        }
        let stale_ms = self
            .config
            .graveyard_stale_hours
            .max(1)
            .saturating_mul(3_600_000);
        let due: Vec<(String, i64)> = self
            .degraded_since_ms
            .iter()
            .filter_map(|(strat, &since_ms)| {
                let not_retired = self.state_of(strat) != LifecycleState::Retired;
                (not_retired && now_ms.saturating_sub(since_ms) >= stale_ms)
                    .then(|| (strat.clone(), since_ms))
            })
            .collect();
        let mut newly_buried = Vec::new();
        for (strat, since_ms) in due {
            let prev = self.state_of(&strat);
            let hours = now_ms.saturating_sub(since_ms) / 3_600_000;
            let rec = ArchivedStrategyRecord {
                strategy: strat.clone(),
                retired_at_ms: now_ms,
                previous_state: prev,
                reason: format!(
                    "graveyard_48h_sustained_failure: degraded continuously for {hours}h >= {}h",
                    self.config.graveyard_stale_hours
                ),
                ev_report: empty_ev_report(&strat),
                rolling_bootstrap_ci: None,
            };
            self.states.insert(strat.clone(), LifecycleState::Retired);
            self.degraded_since_ms.remove(&strat);
            if !self.archived.iter().any(|a| a.strategy == rec.strategy) {
                self.archived.push(rec.clone());
            }
            newly_buried.push(rec);
        }
        newly_buried
    }

    /// Hydrate lifecycle state from historical closed trades at boot.
    /// When `allow_auto_retire` is `false` (an authoritative persisted graveyard
    /// row already exists in SQLite) or the graveyard switch is disabled, boot
    /// hydration only restores `Probation -> Active` promotion state and never
    /// synthesizes graveyard retirements or 48h degradation timers.
    pub fn hydrate_boot_trades(
        &mut self,
        strategy: &str,
        trades: &[TradeRecord],
        now_ms: i64,
        allow_auto_retire: bool,
    ) {
        if allow_auto_retire && self.graveyard_enabled {
            let _ = self.evaluate_and_apply(strategy, trades, now_ms);
            return;
        }
        if self.state_of(strategy) == LifecycleState::Retired {
            return;
        }
        let floor = self.revival_floor_ms(strategy);
        let filtered: Vec<TradeRecord>;
        let effective_trades: &[TradeRecord] = if floor > 0 {
            filtered = trades
                .iter()
                .filter(|t| t.exit_time >= floor)
                .cloned()
                .collect();
            &filtered
        } else {
            trades
        };
        let cur = self.admit(strategy);
        let ov = self.overrides.get(strategy);
        let dec =
            evaluate_lifecycle_gate(strategy, cur, effective_trades, &self.config, ov, now_ms);
        if dec.next_state == LifecycleState::Active {
            self.states
                .insert(strategy.to_string(), LifecycleState::Active);
        }
    }

    pub fn evaluate_and_apply(
        &mut self,
        strategy: &str,
        trades: &[TradeRecord],
        now_ms: i64,
    ) -> LifecycleDecision {
        let floor = self.revival_floor_ms(strategy);
        let filtered: Vec<TradeRecord>;
        let effective_trades: &[TradeRecord] = if floor > 0 {
            filtered = trades
                .iter()
                .filter(|t| t.exit_time >= floor)
                .cloned()
                .collect();
            &filtered
        } else {
            trades
        };
        let cur = self.admit(strategy);
        let ov = self.overrides.get(strategy);
        let mut dec =
            evaluate_lifecycle_gate(strategy, cur, effective_trades, &self.config, ov, now_ms);
        if !self.graveyard_enabled {
            if dec.next_state == LifecycleState::Retired && cur != LifecycleState::Retired {
                dec.next_state = cur;
                dec.transitioned = false;
                dec.size_scale = self.active_size_scale(strategy);
                dec.reason = "graveyard_disabled".to_string();
                dec.archived_record = None;
            }
            self.states.insert(strategy.to_string(), dec.next_state);
            return dec;
        }
        if dec.next_state == LifecycleState::Retired {
            self.degraded_since_ms.remove(strategy);
        } else if dec.ev_report.verified_trades >= 3
            && dec.ev_report.verified_net_pnl_usd < Decimal::ZERO
        {
            let since_ms = *self
                .degraded_since_ms
                .entry(strategy.to_string())
                .or_insert(now_ms);
            let stale_ms = self
                .config
                .graveyard_stale_hours
                .max(1)
                .saturating_mul(3_600_000);
            if now_ms.saturating_sub(since_ms) >= stale_ms {
                let hours = now_ms.saturating_sub(since_ms) / 3_600_000;
                let reason = format!(
                    "graveyard_48h_sustained_failure: negative verified PnL ${} sustained for {hours}h >= {}h",
                    dec.ev_report.verified_net_pnl_usd, self.config.graveyard_stale_hours
                );
                let archived = ArchivedStrategyRecord {
                    strategy: strategy.to_string(),
                    retired_at_ms: now_ms,
                    previous_state: cur,
                    reason: reason.clone(),
                    ev_report: dec.ev_report.clone(),
                    rolling_bootstrap_ci: dec.rolling_bootstrap_ci.clone(),
                };
                dec.next_state = LifecycleState::Retired;
                dec.transitioned = true;
                dec.size_scale = Decimal::ZERO;
                dec.reason = reason;
                dec.archived_record = Some(archived);
                self.degraded_since_ms.remove(strategy);
            }
        } else if dec.ev_report.verified_net_pnl_usd > Decimal::ZERO {
            self.degraded_since_ms.remove(strategy);
        }
        self.states.insert(strategy.to_string(), dec.next_state);
        if let Some(ref rec) = dec.archived_record
            && !self.archived.iter().any(|a| a.strategy == rec.strategy)
        {
            self.archived.push(rec.clone());
        }
        dec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_trade(strategy: &str, idx: i64, net_usd: Decimal, fallback: bool) -> TradeRecord {
        let exit_time = 1_700_000_000_000 + idx * 60_000;
        TradeRecord {
            id: format!("t-{strategy}-{idx}"),
            strategy: strategy.to_string(),
            asset: "BTC".to_string(),
            direction: "UP".to_string(),
            token_id: format!("tok-{idx}"),
            condition_id: format!("cond-{idx}"),
            account_id: crate::account::default_account_id(),
            entry_price: dec!(0.50),
            exit_price: dec!(0.50) + (net_usd / dec!(10)),
            shares: dec!(10),
            cost_usd: dec!(5),
            gross_pnl_usd: net_usd,
            entry_fee_pct: Decimal::ZERO,
            exit_fee_pct: Decimal::ZERO,
            fees_usd: Decimal::ZERO,
            net_pnl_usd: net_usd,
            net_pnl_pct: net_usd * dec!(20),
            hold_time_sec: 30,
            entry_time: exit_time - 30_000,
            exit_time,
            exit_reason: "settlement".to_string(),
            was_maker_entry: true,
            was_maker_exit: true,
            market_price_at_entry: dec!(0.50),
            market_price_at_exit: Decimal::ZERO,
            high_pnl_pct: dec!(20),
            low_pnl_pct: dec!(-5),
            venue: "polymarket".to_string(),
            source: if fallback {
                "fallback".to_string()
            } else {
                "live".to_string()
            },
            original_fallback_price: None,
            price_source: if fallback {
                "fallback".to_string()
            } else {
                "gamma".to_string()
            },
        }
    }

    #[test]
    fn new_strategy_defaults_to_probation_with_small_size_scale() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        assert_eq!(reg.admit("new_strat"), LifecycleState::Probation);
        let trades: Vec<_> = (0..10)
            .map(|i| make_trade("new_strat", i, dec!(1.0), false))
            .collect();
        let d = reg.evaluate_and_apply("new_strat", &trades, 1_700_001_000_000);
        assert_eq!(d.next_state, LifecycleState::Probation);
        assert_eq!(d.size_scale, dec!(0.25));
        assert!(d.reason.contains("probation_insufficient_samples"));
    }

    #[test]
    fn strategy_promotes_when_samples_ci_and_drawdown_pass() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let trades: Vec<_> = (0..60)
            .map(|i| {
                let pnl = if i % 5 == 0 { dec!(-0.50) } else { dec!(1.20) };
                make_trade("good_maker", i, pnl, false)
            })
            .collect();
        let d = reg.evaluate_and_apply("good_maker", &trades, 1_700_010_000_000);
        assert_eq!(d.next_state, LifecycleState::Active);
        assert!(d.transitioned);
        assert_eq!(d.size_scale, Decimal::ONE);
        assert!(d.full_bootstrap_ci.as_ref().unwrap().lower_95 > Decimal::ZERO);
    }

    #[test]
    fn fallback_unverified_trades_block_promotion() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let mut trades: Vec<_> = (0..60)
            .map(|i| make_trade("fb_maker", i, dec!(1.00), false))
            .collect();
        trades[10].source = "fallback".to_string();
        let d = reg.evaluate_and_apply("fb_maker", &trades, 1_700_010_000_000);
        assert_eq!(d.next_state, LifecycleState::Probation);
        assert!(d.reason.contains("probation_unverified_fallback_trades"));
    }

    #[test]
    fn losing_strategy_auto_retires_and_archives_record() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let trades: Vec<_> = (0..40)
            .map(|i| make_trade("bad_maker", i, dec!(-1.50), false))
            .collect();
        let d = reg.evaluate_and_apply("bad_maker", &trades, 1_700_020_000_000);
        assert_eq!(d.next_state, LifecycleState::Retired);
        assert!(d.transitioned);
        assert_eq!(d.size_scale, Decimal::ZERO);
        assert!(d.archived_record.is_some());
        assert_eq!(reg.archived_records().len(), 1);
    }

    #[test]
    fn operator_override_is_strictly_tighten_only_and_cannot_loosen_gate() {
        let base = LifecycleGateConfig::default();
        let loose_attempt = OperatorGateOverride {
            min_promotion_trades: Some(5),
            max_promotion_drawdown_usd: Some(dec!(9999)),
            max_retirement_drawdown_usd: Some(dec!(9999)),
            retirement_ev_floor_usd: Some(dec!(-999)),
            probation_size_scale: Some(dec!(1.0)),
            force_retire: false,
            reason: None,
        };
        let eff = loose_attempt.apply_tighten_only(&base);
        assert_eq!(eff.min_promotion_trades, base.min_promotion_trades);
        assert_eq!(
            eff.max_promotion_drawdown_usd,
            base.max_promotion_drawdown_usd
        );
        assert_eq!(
            eff.max_retirement_drawdown_usd,
            base.max_retirement_drawdown_usd
        );
        assert_eq!(eff.retirement_ev_floor_usd, base.retirement_ev_floor_usd);
        assert_eq!(eff.probation_size_scale, base.probation_size_scale);

        let tighter = OperatorGateOverride {
            min_promotion_trades: Some(100),
            max_promotion_drawdown_usd: Some(dec!(20)),
            max_retirement_drawdown_usd: Some(dec!(40)),
            retirement_ev_floor_usd: Some(dec!(-0.10)),
            probation_size_scale: Some(dec!(0.10)),
            force_retire: false,
            reason: Some("extra strict".into()),
        };
        let eff2 = tighter.apply_tighten_only(&base);
        assert_eq!(eff2.min_promotion_trades, 100);
        assert_eq!(eff2.max_promotion_drawdown_usd, dec!(20));
        assert_eq!(eff2.max_retirement_drawdown_usd, dec!(40));
        assert_eq!(eff2.retirement_ev_floor_usd, dec!(-0.10));
        assert_eq!(eff2.probation_size_scale, dec!(0.10));
    }

    #[test]
    fn strategy_degraded_over_48h_is_automatically_buried_in_graveyard() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let t0 = 1_700_000_000_000i64;
        // 5 small losing trades: not enough to trip 30-trade CI retirement yet,
        // but marks the strategy degraded starting at t0.
        let losing: Vec<_> = (0..5)
            .map(|i| make_trade("stale_loser", i, dec!(-0.40), false))
            .collect();
        let d0 = reg.evaluate_and_apply("stale_loser", &losing, t0);
        assert_eq!(d0.next_state, LifecycleState::Probation);
        assert_eq!(reg.degraded_since("stale_loser"), Some(t0));

        // At +24h: still degraded, not yet buried.
        assert!(reg.sweep_graveyard(t0 + 24 * 3_600_000).is_empty());
        assert_eq!(reg.state_of("stale_loser"), LifecycleState::Probation);

        // At +48h: automatically swept into the Strategy Graveyard and disabled.
        let buried = reg.sweep_graveyard(t0 + 48 * 3_600_000);
        assert_eq!(buried.len(), 1);
        assert_eq!(buried[0].strategy, "stale_loser");
        assert!(buried[0].reason.contains("graveyard_48h_sustained_failure"));
        assert_eq!(reg.state_of("stale_loser"), LifecycleState::Retired);
        assert_eq!(reg.active_size_scale("stale_loser"), Decimal::ZERO);
    }

    #[test]
    fn persistence_state_preserves_graveyard_timer_and_retired_archive_across_restart() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let t0 = 1_700_000_000_000i64;
        let losing: Vec<_> = (0..5)
            .map(|i| make_trade("persist_zombie", i, dec!(-0.40), false))
            .collect();
        reg.evaluate_and_apply("persist_zombie", &losing, t0);
        assert_eq!(reg.degraded_since("persist_zombie"), Some(t0));

        // Simulate restart at +30h before 48h burial completes.
        let json = serde_json::to_string(&reg.export_persistence_state())
            .expect("serialize lifecycle persistence state");
        let restored: LifecyclePersistenceState =
            serde_json::from_str(&json).expect("deserialize lifecycle persistence state");

        let mut rebooted = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        rebooted.import_persistence_state(restored);
        assert_eq!(rebooted.degraded_since("persist_zombie"), Some(t0));

        // Sweeping at +48h from original t0 buries the strategy despite the restart.
        let buried = rebooted.sweep_graveyard(t0 + 48 * 3_600_000);
        assert_eq!(buried.len(), 1);
        assert_eq!(rebooted.state_of("persist_zombie"), LifecycleState::Retired);

        // Simulate a second restart after burial: retired state and archive remain intact.
        let json2 = serde_json::to_string(&rebooted.export_persistence_state())
            .expect("serialize post-burial state");
        let restored2: LifecyclePersistenceState =
            serde_json::from_str(&json2).expect("deserialize post-burial state");
        let mut rebooted2 = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        rebooted2.import_persistence_state(restored2);
        assert_eq!(
            rebooted2.state_of("persist_zombie"),
            LifecycleState::Retired
        );
        assert_eq!(rebooted2.active_size_scale("persist_zombie"), Decimal::ZERO);
        assert_eq!(rebooted2.archived_records().len(), 1);
    }

    #[test]
    fn single_round_burst_fails_closed_and_cannot_promote_from_probation() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        // 60 winning trades all closing within 60 seconds (1 single 5-minute cluster).
        let t0 = 1_700_000_100_000i64;
        let trades: Vec<_> = (0..60)
            .map(|i| {
                let mut t = make_trade("burst_maker", i, dec!(1.20), false);
                t.exit_time = t0 + i * 1_000;
                t.entry_time = t.exit_time - 5_000;
                t
            })
            .collect();
        let d = reg.evaluate_and_apply("burst_maker", &trades, t0 + 120_000);
        assert_eq!(d.next_state, LifecycleState::Probation);
        assert!(!d.transitioned);
        assert_eq!(d.size_scale, dec!(0.25));
        assert!(d.full_bootstrap_ci.is_none());
        assert!(d.reason.contains("probation_insufficient_round_clusters"));
    }

    #[test]
    fn mined_strategy_fails_closed_to_probation_scale_before_first_trade() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        // Even before explicit admit() or first closed trade, mined_* strategies
        // must fail-closed to probation_size_scale (0.25x), never 1.0x full size.
        assert_eq!(reg.active_size_scale("mined_calm_late_lockin"), dec!(0.25));
        // Tighten-only operator override applies immediately on unseen mined_* strategies.
        reg.set_operator_override(
            "mined_calm_late_lockin",
            OperatorGateOverride {
                probation_size_scale: Some(dec!(0.10)),
                ..Default::default()
            },
        );
        assert_eq!(reg.active_size_scale("mined_calm_late_lockin"), dec!(0.10));
        // Once statistically promoted across multiple 5m clusters, scale unlocks to 1.0x.
        let trades: Vec<_> = (0..60)
            .map(|i| {
                let pnl = if i % 5 == 0 { dec!(-0.50) } else { dec!(1.20) };
                make_trade("mined_calm_late_lockin", i, pnl, false)
            })
            .collect();
        let promoted = reg.evaluate_and_apply("mined_calm_late_lockin", &trades, 1_700_010_000_000);
        assert_eq!(promoted.next_state, LifecycleState::Active);
        assert_eq!(
            reg.active_size_scale("mined_calm_late_lockin"),
            Decimal::ONE
        );
    }

    #[test]
    fn profitable_high_variance_strategy_is_not_falsely_retired_by_ev_floor() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        // 32 trades across 32 distinct 5m buckets: alternating +12 / -9 -> mean = +1.50 > 0,
        // high variance pushes bootstrap lower_95 below -0.50 floor, yet positive mean
        // must NOT trigger rolling_ev_floor_breach false retirement.
        let trades: Vec<_> = (0..32)
            .map(|i| {
                let pnl = if i % 2 == 0 { dec!(12.0) } else { dec!(-9.0) };
                let mut t = make_trade("reversion_fade_5m_maker", i, pnl, false);
                t.exit_time = 1_700_000_000_000 + i * 300_000;
                t.entry_time = t.exit_time - 30_000;
                t
            })
            .collect();
        let d = reg.evaluate_and_apply("reversion_fade_5m_maker", &trades, 1_700_020_000_000);
        let rci = d.rolling_bootstrap_ci.as_ref().expect("rolling CI present");
        assert!(
            rci.mean > Decimal::ZERO,
            "expected positive mean, got {}",
            rci.mean
        );
        assert!(
            rci.lower_95 < dec!(-0.50),
            "test fixture should exercise lower_95 < -0.50, got {}",
            rci.lower_95
        );
        assert_ne!(
            d.next_state,
            LifecycleState::Retired,
            "profitable high-variance strategy must not be falsely retired: {}",
            d.reason
        );
    }

    #[test]
    fn should_auto_govern_exempts_canonical_builtins_until_tracked_and_reset_clears_all() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        assert!(!reg.should_auto_govern("ask_exhaustion_5m_maker"));
        assert!(!reg.should_auto_govern("obi_pressure_5m_maker"));
        assert!(!reg.should_auto_govern("vol_squeeze_5m_maker"));
        assert!(reg.should_auto_govern("mined_calm_late_lockin"));
        assert!(reg.should_auto_govern("custom_experimental_strat"));

        reg.admit("ask_exhaustion_5m_maker");
        assert!(reg.should_auto_govern("ask_exhaustion_5m_maker"));

        reg.set_operator_override(
            "obi_pressure_5m_maker",
            OperatorGateOverride {
                force_retire: true,
                reason: Some("manual_halt".into()),
                ..Default::default()
            },
        );
        assert!(reg.should_auto_govern("obi_pressure_5m_maker"));
        reg.evaluate_and_apply("obi_pressure_5m_maker", &[], 1_700_000_000_000);
        assert_eq!(
            reg.state_of("obi_pressure_5m_maker"),
            LifecycleState::Retired
        );
        assert_eq!(reg.archived_records().len(), 1);

        reg.reset_all();
        assert!(!reg.is_tracked("ask_exhaustion_5m_maker"));
        assert!(!reg.is_tracked("obi_pressure_5m_maker"));
        assert!(reg.archived_records().is_empty());
        assert_eq!(reg.active_size_scale("obi_pressure_5m_maker"), Decimal::ONE);
    }

    #[test]
    fn purge_canonical_auto_retirements_revives_builtins_and_dedups_archives() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let mk_archive = |strategy: &str, ts: i64, reason: &str| ArchivedStrategyRecord {
            strategy: strategy.to_string(),
            retired_at_ms: ts,
            previous_state: LifecycleState::Probation,
            reason: reason.to_string(),
            ev_report: empty_ev_report(strategy),
            rolling_bootstrap_ci: None,
        };
        let mut degraded = BTreeMap::new();
        degraded.insert("vol_squeeze_5m_maker".to_string(), 1_700_000_000_000);
        degraded.insert("mined_stale_candidate".to_string(), 1_700_000_000_000);
        degraded.insert("custom_zombie".to_string(), 1_700_000_000_000);
        let state = LifecyclePersistenceState {
            graveyard_enabled: true,
            degraded_since_ms: degraded,
            archived: vec![
                mk_archive(
                    "ask_exhaustion_5m_maker",
                    1_700_000_001_000,
                    "rolling_ev_floor_breach: rolling_n=33 mean=$-0.30 < 0 and lower_95=$-5.76 < floor=$-0.50",
                ),
                mk_archive(
                    "ask_exhaustion_5m_maker",
                    1_700_000_099_000,
                    "rolling_ev_floor_breach: duplicate restart row",
                ),
                mk_archive(
                    "obi_pressure_5m_maker",
                    1_700_000_002_000,
                    "drawdown_breach: max_dd=$114.12 > limit=$100",
                ),
                mk_archive(
                    "mined_bad_candidate",
                    1_700_000_003_000,
                    "rolling_ev_negative_ci: rolling_n=40 upper_95=$-0.40 < 0",
                ),
                mk_archive(
                    "elevated_vol_breakout_maker",
                    1_700_000_004_000,
                    "operator_force_retire",
                ),
            ],
            ..Default::default()
        };
        reg.import_persistence_state(state);
        // Duplicate rows for the same strategy are deduplicated on import.
        assert_eq!(reg.archived_records().len(), 4);

        let purged = reg.purge_canonical_auto_retirements();
        assert_eq!(purged, 3);
        assert_ne!(
            reg.state_of("ask_exhaustion_5m_maker"),
            LifecycleState::Retired
        );
        assert_eq!(
            reg.active_size_scale("ask_exhaustion_5m_maker"),
            Decimal::ONE
        );
        assert_ne!(
            reg.state_of("obi_pressure_5m_maker"),
            LifecycleState::Retired
        );
        assert_eq!(reg.degraded_since("vol_squeeze_5m_maker"), None);
        assert_eq!(reg.state_of("mined_bad_candidate"), LifecycleState::Retired);
        assert_eq!(
            reg.state_of("elevated_vol_breakout_maker"),
            LifecycleState::Retired
        );
        assert_eq!(
            reg.degraded_since("mined_stale_candidate"),
            Some(1_700_000_000_000)
        );
        assert_eq!(reg.degraded_since("custom_zombie"), Some(1_700_000_000_000));
        assert_eq!(reg.archived_records().len(), 2);
    }

    #[test]
    fn graveyard_toggle_manual_blacklist_revive_and_clear_roundtrip() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        assert!(reg.is_graveyard_enabled());

        // Manually blacklisting a canonical strategy blocks it and survives auto-purge.
        let rec = reg.blacklist_strategy(
            "reversion_fade_5m_maker",
            Some("operator_pause"),
            1_700_000_000_000,
        );
        assert_eq!(rec.reason, "operator_pause");
        assert!(reg.is_blocked_by_graveyard("reversion_fade_5m_maker"));
        assert_eq!(
            reg.active_size_scale("reversion_fade_5m_maker"),
            Decimal::ZERO
        );
        assert_eq!(reg.purge_canonical_auto_retirements(), 0);
        assert!(reg.is_blocked_by_graveyard("reversion_fade_5m_maker"));

        // Turning off the graveyard pauses blocking and prevents new automatic burials.
        reg.set_graveyard_enabled(false);
        assert!(!reg.is_blocked_by_graveyard("reversion_fade_5m_maker"));
        assert_eq!(
            reg.active_size_scale("reversion_fade_5m_maker"),
            Decimal::ONE
        );
        let losses: Vec<_> = (0..40)
            .map(|i| make_trade("mined_disabled_loser", i, dec!(-1.50), false))
            .collect();
        let d = reg.evaluate_and_apply("mined_disabled_loser", &losses, 1_700_020_000_000);
        assert_ne!(d.next_state, LifecycleState::Retired);
        assert_eq!(d.reason, "graveyard_disabled");
        assert!(reg.sweep_graveyard(1_700_999_000_000).is_empty());

        // Persistence round-trip preserves graveyard_enabled=false and blacklist entries.
        let persisted = reg.export_persistence_state();
        assert!(!persisted.graveyard_enabled);
        let mut restored = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        restored.import_persistence_state(persisted);
        assert!(!restored.is_graveyard_enabled());
        assert!(!restored.is_blocked_by_graveyard("reversion_fade_5m_maker"));

        // Re-enabling graveyard restores enforcement; reviving unblocks individual strategy.
        restored.set_graveyard_enabled(true);
        assert!(restored.is_blocked_by_graveyard("reversion_fade_5m_maker"));
        assert!(restored.revive_strategy("reversion_fade_5m_maker"));
        assert!(!restored.is_blocked_by_graveyard("reversion_fade_5m_maker"));
        assert!(restored.archived_records().is_empty());

        // Clear removes all blacklisted entries while keeping enabled preference.
        restored.blacklist_strategy("obi_pressure_5m_maker", None, 1_700_000_010_000);
        restored.blacklist_strategy("mined_a", None, 1_700_000_020_000);
        assert_eq!(restored.clear_graveyard(), 2);
        assert!(restored.is_graveyard_enabled());
        assert!(restored.archived_records().is_empty());
        assert!(!restored.is_blocked_by_graveyard("obi_pressure_5m_maker"));
    }

    #[test]
    fn revival_and_clear_watermarks_prevent_stale_trades_from_reburying() {
        let mut reg = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        let old_losses: Vec<_> = (0..20)
            .map(|i| make_trade("legacy_bleeder", i, dec!(-7.00), false))
            .collect();
        let t_bury = old_losses.last().unwrap().exit_time + 10_000;
        let d = reg.evaluate_and_apply("legacy_bleeder", &old_losses, t_bury);
        assert_eq!(d.next_state, LifecycleState::Retired);

        // Operator revives the strategy at t_revive > all old exit_times.
        let t_revive = t_bury + 60_000;
        assert!(reg.revive_strategy_at("legacy_bleeder", t_revive));
        assert_ne!(reg.state_of("legacy_bleeder"), LifecycleState::Retired);
        assert_eq!(reg.revival_floor_ms("legacy_bleeder"), t_revive);

        // Even if the next live trade closes as a small loss, pre-revival trades are ignored.
        let mut combined = old_losses.clone();
        let mut post_trade = make_trade("legacy_bleeder", 100, dec!(-1.00), false);
        post_trade.exit_time = t_revive + 30_000;
        post_trade.entry_time = t_revive + 5_000;
        combined.push(post_trade);
        let d2 = reg.evaluate_and_apply("legacy_bleeder", &combined, t_revive + 35_000);
        assert_ne!(d2.next_state, LifecycleState::Retired);
        assert!(reg.archived_records().is_empty());

        // Persisting and authoritatively importing into a dirty registry wipes phantom boot burials.
        let persisted = reg.export_persistence_state();
        let mut dirty_boot = StrategyLifecycleRegistry::new(LifecycleGateConfig::default());
        dirty_boot.evaluate_and_apply("legacy_bleeder", &old_losses, t_revive + 90_000);
        assert_eq!(dirty_boot.archived_records().len(), 1);
        dirty_boot.import_persistence_state(persisted);
        assert!(dirty_boot.archived_records().is_empty());
        assert_ne!(
            dirty_boot.state_of("legacy_bleeder"),
            LifecycleState::Retired
        );
        assert_eq!(dirty_boot.revival_floor_ms("legacy_bleeder"), t_revive);
    }
}
