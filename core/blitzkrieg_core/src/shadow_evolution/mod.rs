//! Shadow Evolution — module entry and manager.
//!
//! E2-c (#28): the manager owns **one evolution unit per strategy**. A unit
//! holds that strategy's own declared knob domains, its shadow twin set, its own
//! parameter cell (`Arc<ArcSwap<StrategyParams>>`) and its own cooldown /
//! rollback memory. Nothing is shared between units, so two strategies evolving
//! in parallel cannot observe or overwrite each other — isolation is structural,
//! not a convention.
//!
//! ```text
//! ShadowEvolution
//!   └─ ParamRegistry                       (strategy → Arc<ArcSwap<StrategyParams>>)
//!   └─ Unit { strategy, specs, set, cell, last_evolution_ms, evolution_count, previous }
//!        └─ VariantSet { baseline twin + N directed single-knob twins }
//!   └─ ProposalStore                       (E13: held proposals + promotions + runtime state)
//! ```
//!
//! E13 (#95) promotion workflow: by default a qualifying variant becomes an
//! **EvolutionProposal** (full side-by-side comparison, persisted to
//! `proposals.jsonl`) that the operator accepts / rejects / defers over IPC;
//! the `auto_evolve` switch restores unattended application, and every
//! adoption — auto or accepted — is written to `promotions.jsonl` so the
//! one-click rollback survives a restart. Every 72h (configurable) a DEEP
//! round re-anchors each unit with compound multi-knob variants.
//!
//! Isolation: every variant tick runs under `catch_unwind`; a panicking variant
//! is marked crashed and excluded, and NEVER propagates into the main strategy
//! path (spec: "影子引擎崩溃不影响主策略").
//!
//! A strategy that declares no knobs is **not evolvable** and gets no unit at
//! all — an explicit declaration (D6), not a silent no-op.

/// The knob names a proposal would move — the E13 comparison's dimension list.
fn moved_dims(from: &StrategyParams, to: &StrategyParams) -> Vec<String> {
    to.iter()
        .filter(|(n, v)| from.get(n) != Some(*v))
        .map(|(n, _)| n.to_string())
        .collect()
}

/// Wrap ONE strategy's parameters in the aggregate type the signal/audit
/// surfaces carry (same shape as the evaluator's `params_for`).
fn wrap_params(strategy: &str, params: StrategyParams) -> MutableParams {
    let mut m = MutableParams::new();
    m.set_strategy(strategy, params);
    m
}

/// The signal a proposal is audited with, whether it was accepted or rejected.
/// Shared by the operator path, the auto switch's drain (#249) and the two
/// rejection paths, so an evolution looks the same in the audit log however it
/// was decided.
fn adoption_signal(proposal: &EvolutionProposal, now_ms: i64) -> EvolveSignal {
    let strategy = proposal.strategy.clone();
    EvolveSignal::new(
        proposal.id.clone(),
        now_ms,
        strategy.clone(),
        wrap_params(&strategy, proposal.from_params.clone()),
        wrap_params(&strategy, proposal.to_params.clone()),
        proposal.reason,
        proposal.confidence,
        proposal.sample_count,
        proposal.variant.win_rate - proposal.baseline.win_rate,
        "proposal".into(),
    )
}

pub mod audit;
pub mod bandit;
pub mod config;
pub mod episode;
pub mod evaluator;
pub mod guard;
pub mod knobs;
pub mod latency;
pub mod price_model;
pub mod proposal;
pub mod signal;
pub mod variants;

pub use config::{
    EvolutionStatus, ImmutableConfig, MutableParams, ShadowEvolutionConfig, VariantView,
    exit_caliber,
};
pub use latency::{LatencyRegime, LatencySnapshot};
pub use proposal::{DecidedBy, EvolutionProposal, ProposalState, TradeMetrics};
pub use signal::{EvolutionReason, EvolveSignal};

use crate::model::{CryptoMarket, OrderbookSnapshot};
use crate::registry::ParamRegistry;
use crate::strategies::EngineStrategy;
use crate::strategies::shadow_twin::ShadowTickCtx;
use audit::AuditLog;
use blitzkrieg_market_api::net::now_ms;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use strategy_logic::params::{KnobSpec, StrategyParams};
use variants::{VariantSet, build_bandit_variants, build_deep_variants, build_variants};

/// Result of one evaluation/action, mapped to events by the caller.
///
/// `Proposed` carries a whole proposal record (#251 added the decision reason to
/// it), which is what clippy's `large_enum_variant` points at. Left inline on
/// purpose: one of these is built per strategy per pass and consumed
/// immediately, never held in a large collection, and `EvolutionProposal` is
/// also carried inline by `DecisionResult` and the proposal store — boxing it
/// here alone would make the same record's API inconsistent to save a copy that
/// nothing measures.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum EvolutionOutcome {
    Signal(EvolveSignal),
    Applied(EvolveSignal),
    /// E13: a qualifying variant was HELD as a proposal for a human decision
    /// (the manual mode — `auto_evolve` off).
    Proposed(EvolutionProposal),
    Rejected {
        signal: EvolveSignal,
        reason: String,
    },
    RolledBack {
        strategy: String,
        from: MutableParams,
        to: MutableParams,
    },
}

/// What the operator decided about one proposal (E13 / #95).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Accept,
    Reject,
    Defer,
}

/// Result of one operator decision, mapped to events by the caller.
#[derive(Debug)]
pub enum DecisionResult {
    Accepted { proposal: EvolutionProposal },
    Rejected { proposal: EvolutionProposal },
    Deferred { proposal: EvolutionProposal },
}

/// One DEEP evolution round (E13): the variant sets were re-anchored with
/// compound multi-knob mutants.
#[derive(Debug, Clone)]
pub struct EvolutionCycleEvent {
    pub cycle_seq: u64,
    pub dims: usize,
    pub strategies: Vec<String>,
    pub at_ms: i64,
}

/// One strategy's evolution state. Every field is private to that strategy.
struct Unit {
    strategy: String,
    specs: Vec<KnobSpec>,
    factory: Box<dyn crate::strategies::ShadowFactory>,
    set: VariantSet,
    cell: Arc<arc_swap::ArcSwap<StrategyParams>>,
    last_evolution_ms: i64,
    evolution_count: u64,
    rejected_count: u64,
    previous: Option<StrategyParams>,
    bandit: bandit::KnobBandit,
    calibration: latency::CalibrationTracker,
    canary: Option<bandit::CanaryWatch>,
    last_scaffold_ms: i64,
    taker_slippage_penalty: Decimal,
    maker_adverse_markout_penalty: Decimal,
}

impl Unit {
    fn scaffold(&mut self, cfg: &ShadowEvolutionConfig, exec_delay_ms: i64, now_ms: i64) {
        self.set = build_variants(
            &self.strategy,
            &self.specs,
            &self.cell.load(),
            self.factory.as_ref(),
            cfg.variant_count.max(2),
            cfg.max_gradient,
            &cfg.exit_cfg,
            now_ms,
            self.evolution_count,
        );
        self.set.set_exec_delay_ms(exec_delay_ms);
        self.set.set_execution_friction(
            self.taker_slippage_penalty,
            self.maker_adverse_markout_penalty,
        );
        self.set.set_smart_route_taker_upgrade(true);
        self.last_scaffold_ms = now_ms;
    }

    fn scaffold_bandit(
        &mut self,
        cfg: &ShadowEvolutionConfig,
        regime: LatencyRegime,
        exec_delay_ms: i64,
        now_ms: i64,
    ) {
        let count = cfg.variant_count.max(2).saturating_sub(1);
        let arms = self.bandit.select_arms(regime, &self.specs, count, now_ms);
        if arms.is_empty() {
            self.scaffold(cfg, exec_delay_ms, now_ms);
            return;
        }
        self.set = build_bandit_variants(
            &self.strategy,
            &self.specs,
            &self.cell.load(),
            self.factory.as_ref(),
            &arms,
            cfg.max_gradient,
            &cfg.exit_cfg,
            now_ms,
        );
        self.set.set_exec_delay_ms(exec_delay_ms);
        self.set.set_execution_friction(
            self.taker_slippage_penalty,
            self.maker_adverse_markout_penalty,
        );
        self.set.set_smart_route_taker_upgrade(true);
        self.last_scaffold_ms = now_ms;
    }

    fn scaffold_deep(&mut self, cfg: &ShadowEvolutionConfig, exec_delay_ms: i64, now_ms: i64) {
        self.set = build_deep_variants(
            &self.strategy,
            &self.specs,
            &self.cell.load(),
            self.factory.as_ref(),
            cfg.variant_count.max(2),
            cfg.max_gradient,
            &cfg.exit_cfg,
            now_ms,
            self.evolution_count,
            cfg.deep_dims,
        );
        self.set.set_exec_delay_ms(exec_delay_ms);
        self.set.set_execution_friction(
            self.taker_slippage_penalty,
            self.maker_adverse_markout_penalty,
        );
        self.set.set_smart_route_taker_upgrade(true);
        self.last_scaffold_ms = now_ms;
    }
}

pub struct ShadowEvolution {
    cfg: ShadowEvolutionConfig,
    enabled: bool,
    registry: Arc<ParamRegistry>,
    units: Vec<Unit>,
    token_expiry: HashMap<String, i64>,
    round_markets: Vec<CryptoMarket>,
    audit: AuditLog,
    proposal_store: proposal::ProposalStore,
    auto_evolve: bool,
    last_cycle_ms: i64,
    cycle_seq: u64,
    settings_db: Option<crate::risk::account_store::AccountRiskDb>,
    latency: latency::LatencyProfile,
    episodes: episode::EpisodeRecorder,
    price_model: price_model::OnlinePriceModel,
    last_spot: HashMap<String, Decimal>,
    prev_spot: HashMap<String, Decimal>,
    strategy_friction: HashMap<String, (Decimal, Decimal)>,
    epoch: Option<String>,
}

impl ShadowEvolution {
    /// Build the manager from the config and the strategies the engine hosts.
    ///
    /// A strategy joins only when it declares knobs AND can build a twin; the
    /// rest are recorded as not evolvable. When evolution is disabled nothing is
    /// scaffolded and no file is ever created (D7) — but the cells are still
    /// published with the declared values, so the overlay is a no-op rather than
    /// an invented parameter.
    ///
    /// The switches (`enabled` / `auto_evolve`) come from the resolved boot
    /// config — the SQLite `kernel_meta` cells (`shadow_enabled` /
    /// `shadow_auto_evolve`) are the home, and the `.env`'s
    /// `SHADOW_ENABLED` / `SHADOW_AUTO_EVOLVE` (or `BK_SE_*`) spelling is only
    /// the legacy fallback for rows that do not exist yet (they also outrank
    /// the legacy `shadow_evolution.toml` section) — and the runtime verbs
    /// write their flips through [`Self::persist_switch`] into the same
    /// `kernel_meta` cells. A
    /// legacy `state.json` may still carry `enabled` / `autoEvolve` keys
    /// written by an older kernel; they are IGNORED — logged once, never
    /// honored — so a production config that says OFF stays off, and the
    /// "配置文件与运行期开关不一致" state can never exist again. The
    /// bookkeeping keys (`lastCycleMs` / `cycleSeq`) keep their old meaning.
    pub fn new(cfg: ShadowEvolutionConfig, strategies: &[&dyn EngineStrategy]) -> Self {
        Self::new_with_env_path(cfg, strategies, None)
    }

    /// [`Self::new`] with the legacy env-path argument kept for call-site
    /// compatibility only: the switch verbs persist through
    /// [`Self::attach_settings_db`]'s SQLite `kernel_meta` cells (issue 751's
    /// store seam; since 操作者裁决 2026-11-14 the `.env` is read-only for the
    /// kernel and the legacy `shadow_evolution.toml` write-back is retired),
    /// so the path is never written. The backtester and most in-process tests
    /// pass `None` and never attach a store, getting runtime-only switches.
    pub fn new_with_env_path(
        cfg: ShadowEvolutionConfig,
        strategies: &[&dyn EngineStrategy],
        _env_path: Option<String>,
    ) -> Self {
        let store = proposal::ProposalStore::new(&cfg.audit_dir);
        // The deep-round clock is the only thing the persisted state still
        // decides: a restart must not fire a round immediately if the persisted
        // clock says otherwise. The switch keys, if a legacy file carries them,
        // are read past and ignored — one INFO line says so, because an
        // operator who just deleted a panel flip by hand-editing state.json
        // deserves to know that file no longer rules the switches.
        let st = store.load_state().unwrap_or_default();
        if st.enabled.is_some() || st.auto_evolve.is_some() {
            tracing::info!(
                "state.json carries legacy switch keys (enabled/autoEvolve); they are \
                 ignored — the switches live in the `.env` single source now (and the \
                 runtime verbs write back into it)"
            );
        }
        let enabled = cfg.enabled;
        // The audit log's own gate is read from this config.
        let audit = AuditLog::new(&cfg);
        let epoch_changed = cfg.epoch.is_some() && cfg.epoch != st.epoch;
        let (last_cycle_ms, cycle_seq) = if epoch_changed {
            tracing::info!(
                prev_epoch = ?st.epoch,
                new_epoch = ?cfg.epoch,
                "shadow evolution microstructure epoch changed — resetting cycle clock & model state"
            );
            (0, 0)
        } else {
            (st.last_cycle_ms, st.cycle_seq)
        };
        let epoch = cfg.epoch.clone().or(st.epoch);
        let auto_evolve = cfg.auto_evolve;
        let episodes = episode::EpisodeRecorder::new(&cfg.audit_dir, enabled);
        let mut me = Self {
            enabled,
            cfg,
            registry: Arc::new(ParamRegistry::new()),
            units: Vec::new(),
            token_expiry: HashMap::new(),
            round_markets: Vec::new(),
            audit,
            auto_evolve,
            last_cycle_ms,
            cycle_seq,
            settings_db: None,
            proposal_store: store,
            latency: latency::LatencyProfile::new(),
            episodes,
            price_model: price_model::OnlinePriceModel::new(),
            last_spot: HashMap::new(),
            prev_spot: HashMap::new(),
            strategy_friction: HashMap::new(),
            epoch,
        };
        me.proposal_store.load();
        if epoch_changed {
            me.persist_state();
        }
        // A real wall clock, never a placeholder: this is an entry point no
        // engine clock reaches (every other lifecycle timestamp arrives with a
        // tick or an IPC call), and a variant's age is measured against this
        // stamp (#250).
        me.register_strategies(strategies, now_ms());
        me
    }

    /// (Re)build one unit per evolvable strategy. Called at construction and again
    /// whenever the engine installs its host set — the manager exists before any
    /// engine does (the engine is installed from config later), and the declared
    /// knobs live on the strategies themselves.
    ///
    /// Re-registering is safe and keeps state: `ParamRegistry::publish` returns the
    /// strategy's existing cell, so the parameters in force survive a rebuild.
    /// "In force" is honored literally: the cell's current values are carried
    /// over (clamped to the new declaration — a value the fresh declaration no
    /// longer admits falls back to that knob's declared default), so an
    /// operator's `strategy.params.set` write survives the rewires a sibling
    /// toggle or a later package load triggers. For the in-tree adapters the
    /// declaration is derived from the effective config, so the carried value
    /// equals the declared one and this is a no-op; for a Lua package whose
    /// declaration is the static manifest default, it is the difference between
    /// keeping and silently discarding the operator's edit (issue #481).
    ///
    /// `now_ms` is the birth stamp of every variant this rebuild creates, and it
    /// must be a real clock: `created_at_ms` is what the evaluator's observation
    /// floor measures against, so a placeholder here does not merely mislabel a
    /// timestamp — it retires the floor (#250). A rebuild re-anchors each variant
    /// around the parameters in force, so all of them start observing at this
    /// instant by construction.
    pub fn register_strategies(&mut self, strategies: &[&dyn EngineStrategy], now_ms: i64) {
        // Rebuilding must not forget what each strategy already did: installing
        // an engine (or re-reading declarations) is not a reset, so the cooldown
        // clock, the evolution counters and the rollback anchor carry over.
        let mut carried: HashMap<String, (i64, u64, u64, Option<StrategyParams>)> = self
            .units
            .drain(..)
            .map(|u| {
                (
                    u.strategy.clone(),
                    (
                        u.last_evolution_ms,
                        u.evolution_count,
                        u.rejected_count,
                        u.previous,
                    ),
                )
            })
            .collect();
        for s in strategies {
            let specs = s.evolvable_knobs();
            if specs.is_empty() {
                continue; // explicit "not evolvable"
            }
            let Some(factory) = s.shadow_factory() else {
                tracing::debug!(
                    strategy = s.name(),
                    "declared knobs but no shadow_factory — inert"
                );
                continue;
            };
            if self.units.len() >= self.cfg.max_strategies {
                tracing::warn!(strategy = s.name(), "strategy cap reached; not evolved");
                break;
            }
            // The value in force wins over the declaration's default: start
            // from the declared set, then keep every knob the existing cell
            // already answers for, clamped to the fresh declaration. A knob the
            // cell does not know (first registration, or a knob the package
            // just added) keeps the declared value.
            let mut params = StrategyParams::from_knobs(&specs);
            if let Some(cell) = self.registry.handle_for(s.name()) {
                for (knob, value) in (**cell.load()).iter() {
                    if let Some(spec) = specs.iter().find(|k| k.name == knob)
                        && spec.contains(value)
                    {
                        params.set(knob, value);
                    }
                }
            }
            let cell = self.registry.publish(s.name(), params);
            let carried_unit = carried.remove(s.name());
            let (last_evolution_ms, evolution_count, rejected_count, previous) = match carried_unit
            {
                Some(c) => c,
                // #251: a unit born now (process start, or a strategy that joined
                // later) takes its counters from the folded ledger instead of
                // zero. The counters used to be memory-only, so every restart
                // showed "已采纳 0 / 已拒绝 0" next to a ledger listing adoptions
                // and refusals — two readings of the same history that could not
                // both be right. Seeding from the ledger also keeps the sweep
                // offset continuous across a restart.
                None => {
                    let (adopted, refused) = self.proposal_store.terminal_counts(s.name());
                    if adopted > 0 || refused > 0 {
                        tracing::debug!(
                            strategy = s.name(),
                            adopted,
                            refused,
                            "seeded the evolution counters from the proposal ledger"
                        );
                    }
                    (0, adopted, refused, None)
                }
            };
            self.units.push(Unit {
                strategy: s.name().to_string(),
                specs,
                factory,
                set: VariantSet::empty(s.name()),
                cell,
                last_evolution_ms,
                evolution_count,
                rejected_count,
                previous,
                bandit: bandit::KnobBandit::new(),
                calibration: latency::CalibrationTracker::new(),
                canary: None,
                last_scaffold_ms: now_ms,
                taker_slippage_penalty: self
                    .strategy_friction
                    .get(s.name())
                    .map_or(Decimal::ZERO, |p| p.0),
                maker_adverse_markout_penalty: self
                    .strategy_friction
                    .get(s.name())
                    .map_or(Decimal::ZERO, |p| p.1),
            });
        }
        for (name, _) in carried {
            self.registry.remove(&name);
        }
        self.restore_adopted_params();
        if self.enabled {
            let delay_ms = self.latency.effective_exec_delay_ms();
            for i in 0..self.units.len() {
                self.units[i].scaffold(&self.cfg, delay_ms, now_ms);
            }
        }
    }

    /// Re-apply the last un-rolled-back promotion of every strategy whose cell
    /// holds nothing but its declared defaults — the exact shape a restart leaves
    /// behind (#245).
    ///
    /// Deliberately narrow: a cell that differs from its declaration was put
    /// there by something else (an operator override, or a promotion restored
    /// earlier), and that is not this function's to overwrite. The restore
    /// re-checks the declaration/domain/immutable locks but NOT the gradient —
    /// the same rule the E13 rollback uses, because it restores a value that was
    /// already in force once, which is not a step in an unbounded direction.
    /// `previous` is left empty on purpose: the E13 rollback then re-derives its
    /// target from the promotion log with the full re-validation, instead of
    /// trusting an anchor read back from disk.
    fn restore_adopted_params(&mut self) {
        for u in self.units.iter_mut() {
            let declared = StrategyParams::from_knobs(&u.specs);
            if **u.cell.load() != declared {
                continue; // something else owns this cell; not ours to overwrite
            }
            let Some(rec) = self.proposal_store.last_active_promotion(&u.strategy) else {
                continue;
            };
            if rec.to_params == declared {
                continue; // the promotion moved nothing this strategy still lacks
            }
            let checked = guard::validate_declared(&rec.to_params, &u.specs)
                .and_then(|_| guard::validate_domain(&rec.to_params, &u.specs))
                .and_then(|_| guard::validate_immutable(&self.cfg.risk));
            match checked {
                Ok(()) => {
                    tracing::info!(
                        strategy = %u.strategy,
                        proposal = %rec.proposal_id,
                        "restored the parameters of the last promotion"
                    );
                    u.cell.store(Arc::new(rec.to_params));
                }
                Err(e) => tracing::warn!(
                    strategy = %u.strategy,
                    proposal = %rec.proposal_id,
                    reason = %e,
                    "the adopted parameters no longer pass the guards — not restored"
                ),
            }
        }
    }

    /// The per-strategy parameter registry the engine attaches to its strategies
    /// (D1). Attached even when evolution is disabled: the cells then hold the
    /// declared values, so it is a no-op overlay (D7).
    pub fn registry(&self) -> Arc<ParamRegistry> {
        self.registry.clone()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Aggregate parameters of every evolved strategy (IPC/observability).
    pub fn current_params(&self) -> MutableParams {
        self.registry.snapshot()
    }

    /// One strategy's parameters (`None` when it is not evolvable).
    pub fn params_for(&self, strategy: &str) -> Option<StrategyParams> {
        self.registry
            .handle_for(strategy)
            .map(|c| (**c.load()).clone())
    }

    /// The knobs a strategy declared (empty ⇒ not evolvable).
    pub fn declared_knobs(&self, strategy: &str) -> Vec<KnobSpec> {
        self.units
            .iter()
            .find(|u| u.strategy == strategy)
            .map(|u| u.specs.clone())
            .unwrap_or_default()
    }

    /// Issue #481: record an OPERATOR tunables edit (the
    /// `strategy.params.set` path) in the evolution audit log — the same
    /// `record_manual` shape `apply_params` uses, so an operator edit is
    /// inspectable next to every adopted promotion. The audit log is this
    /// manager's private state; the kernel-side write path forwards through
    /// here rather than reaching into the field.
    pub fn audit_manual_override(
        &mut self,
        strategy: &str,
        timestamp: i64,
        from: &MutableParams,
        to: &MutableParams,
        note: &str,
    ) {
        self.audit
            .record_manual(strategy, timestamp, from, to, note);
    }

    /// Evolvable strategy names, in registration order.
    pub fn strategy_names(&self) -> Vec<String> {
        self.units.iter().map(|u| u.strategy.clone()).collect()
    }

    /// Enable evolution with store-first persistence: persist the switch flip
    /// into SQLite `kernel_meta` BEFORE mutating in-memory state or scaffolding
    /// twins. Returns `Ok(true)` when durably persisted, `Ok(false)` when no
    /// SQLite store is attached, and `Err` on write failure.
    pub fn enable_persisting(&mut self, now_ms: i64) -> Result<bool, String> {
        let persisted =
            self.persist_switch(crate::risk::account_store::SHADOW_ENABLED_META, true)?;
        self.enabled = true;
        self.cfg.enabled = true;
        self.audit.set_enabled(true);
        self.episodes.set_enabled(true);
        let delay_ms = self.latency.effective_exec_delay_ms();
        for i in 0..self.units.len() {
            self.units[i].scaffold(&self.cfg, delay_ms, now_ms);
        }
        self.persist_state();
        Ok(persisted)
    }

    /// Disable evolution with store-first persistence.
    pub fn disable_persisting(&mut self) -> Result<bool, String> {
        let persisted =
            self.persist_switch(crate::risk::account_store::SHADOW_ENABLED_META, false)?;
        self.enabled = false;
        self.cfg.enabled = false;
        self.audit.set_enabled(false);
        self.episodes.set_enabled(false);
        for u in self.units.iter_mut() {
            u.set = VariantSet::empty(&u.strategy);
        }
        self.persist_state();
        Ok(persisted)
    }

    /// Runtime convenience wrapper for in-process callers/tests.
    pub fn enable(&mut self, now_ms: i64) {
        if let Err(e) = self.enable_persisting(now_ms) {
            tracing::error!(error = %e, "shadow evolution enable persistence failed");
        }
    }

    pub fn disable(&mut self) {
        if let Err(e) = self.disable_persisting() {
            tracing::error!(error = %e, "shadow evolution disable persistence failed");
        }
    }

    /// Record host WS feed lag (ms) and update twin execution delay.
    pub fn record_ws_lag(&mut self, lag_ms: i64) {
        self.latency.record_ws_lag(lag_ms);
        let delay_ms = self.latency.effective_exec_delay_ms();
        for u in self.units.iter_mut() {
            u.set.set_exec_delay_ms(delay_ms);
        }
    }

    /// Record host order RTT (ms) and update twin execution delay.
    pub fn record_order_rtt(&mut self, rtt_ms: i64) {
        self.latency.record_order_rtt(rtt_ms);
        let delay_ms = self.latency.effective_exec_delay_ms();
        for u in self.units.iter_mut() {
            u.set.set_exec_delay_ms(delay_ms);
        }
    }

    pub fn record_cancel_rtt(&mut self, rtt_ms: i64) {
        self.latency.record_cancel_rtt(rtt_ms);
    }

    /// Propagate live-calibrated Taker implementation shortfall and Maker 5s
    /// adverse-selection markout into a strategy's shadow twins (Sim-to-Real
    /// microstructure fidelity). Stored per strategy so pre-registration SQLite
    /// hydration and subsequent re-scaffolds preserve the calibrated friction.
    pub fn set_strategy_execution_friction(
        &mut self,
        strategy: &str,
        taker_slippage: Decimal,
        maker_adverse_cost: Decimal,
    ) {
        let taker = taker_slippage.max(Decimal::ZERO);
        let maker = maker_adverse_cost.max(Decimal::ZERO);
        self.strategy_friction
            .insert(strategy.to_string(), (taker, maker));
        if let Some(u) = self.units.iter_mut().find(|u| u.strategy == strategy) {
            u.taker_slippage_penalty = taker;
            u.maker_adverse_markout_penalty = maker;
            u.set.set_execution_friction(taker, maker);
        }
    }

    pub fn on_spot(&mut self, asset: &str, price: Decimal) {
        self.on_spot_at(asset, price, 0);
    }

    pub fn on_spot_at(&mut self, asset: &str, price: Decimal, now_ms: i64) {
        if let Some(prev) = self.last_spot.insert(asset.to_string(), price) {
            self.prev_spot.insert(asset.to_string(), prev);
        }
        if !self.enabled {
            return;
        }
        for u in self.units.iter_mut() {
            u.set.on_spot(asset, price, now_ms);
        }
    }

    pub fn on_kline(&mut self, kline: &crate::kline::Kline) {
        if !self.enabled {
            return;
        }
        for u in self.units.iter_mut() {
            u.set.on_kline(kline);
        }
    }

    pub fn latency_snapshot(&self) -> LatencySnapshot {
        self.latency.snapshot()
    }

    pub fn latency_regime(&self) -> LatencyRegime {
        self.latency.regime()
    }

    pub fn latency_edge_buffer_bps(&self) -> Decimal {
        self.price_model
            .latency_edge_buffer_bps(self.latency.p90_total_delay_ms())
    }

    pub fn price_model(&self) -> &price_model::OnlinePriceModel {
        &self.price_model
    }

    pub fn epoch(&self) -> Option<&str> {
        self.epoch.as_deref()
    }

    /// Reset EW-RLS drift weights, bandit memory, canary watches, calibration
    /// windows and shadow twins for a new market microstructure epoch (e.g.
    /// `2026-12-14-clob-v2`). Lock 0–3 immutable risk config is untouched.
    pub fn reset_for_epoch(&mut self, epoch: &str, now_ms: i64) {
        self.price_model = price_model::OnlinePriceModel::new();
        self.epoch = Some(epoch.to_string());
        self.cfg.epoch = Some(epoch.to_string());
        self.last_cycle_ms = 0;
        self.cycle_seq = 0;
        let delay_ms = self.latency.effective_exec_delay_ms();
        for u in self.units.iter_mut() {
            u.bandit = bandit::KnobBandit::new();
            u.calibration.reset();
            u.canary = None;
            if self.enabled {
                u.scaffold(&self.cfg, delay_ms, now_ms);
            }
        }
        self.persist_state();
        tracing::info!(epoch, "shadow evolution reset for new microstructure epoch");
    }

    /// Record live entry fill/toxic-fill outcome for adverse-selection monitoring.
    pub fn record_live_fill_outcome(&mut self, strategy: &str, filled: bool, toxic: bool) {
        if let Some(u) = self.units.iter_mut().find(|u| u.strategy == strategy) {
            u.calibration.record_live_fill_outcome(filled, toxic);
        }
    }

    /// Returns an alert message if this strategy breached Sim-to-Real drift,
    /// toxic-fill rate (>40%), or fill-rate collapse (<20%).
    pub fn calibration_alert_for(&self, strategy: &str) -> Option<String> {
        let u = self.units.iter().find(|u| u.strategy == strategy)?;
        u.calibration.drift_alert_reason(
            10,
            rust_decimal_macros::dec!(0.25),
            rust_decimal_macros::dec!(0.40),
            rust_decimal_macros::dec!(0.20),
        )
    }

    /// Independent toxic-fill alert query that cannot be masked by win-rate drift.
    pub fn toxic_fill_alert_for(&self, strategy: &str) -> Option<String> {
        let u = self.units.iter().find(|u| u.strategy == strategy)?;
        u.calibration
            .toxic_fill_alert(10, rust_decimal_macros::dec!(0.40))
    }

    /// Record a realized live trade for Sim-to-Real calibration & canary watch.
    pub fn record_live_trade(
        &mut self,
        strategy: &str,
        net_pnl: Decimal,
        now_ms: i64,
    ) -> Option<EvolutionOutcome> {
        /// A canary's auto-rollback trigger: (human reason, latency regime, moved arms).
        type CanaryRollback = (String, LatencyRegime, Vec<(String, bool)>);
        let mut rollback_reason: Option<CanaryRollback> = None;
        if let Some(u) = self.units.iter_mut().find(|u| u.strategy == strategy) {
            u.calibration.record_live(net_pnl);
            if let Some(canary) = u.canary.as_mut() {
                match canary.on_trade(net_pnl, now_ms) {
                    bandit::CanaryVerdict::Watching => {}
                    bandit::CanaryVerdict::Passed => {
                        u.canary = None;
                    }
                    bandit::CanaryVerdict::RollbackRequired(reason) => {
                        rollback_reason = Some((reason, canary.regime, canary.moved_arms.clone()));
                        u.canary = None;
                    }
                }
            }
        }
        if let Some((reason, regime, arms)) = rollback_reason {
            tracing::warn!(strategy, %reason, "canary watch triggered auto-rollback");
            if let Some(u) = self.units.iter_mut().find(|u| u.strategy == strategy) {
                let taboo_until = now_ms + 6 * 3600 * 1000;
                for (knob, up) in arms {
                    u.bandit.mark_taboo(regime, &knob, up, taboo_until);
                    u.bandit.record_outcome(regime, &knob, up, -1.0);
                }
            }
            return self.rollback(strategy, now_ms).ok();
        }
        None
    }

    /// Record the current round: token expiries for the tick context, and the
    /// markets each twin needs to evaluate candidates. Twins are re-seeded with
    /// the round's opening mids (what the live engine does) so their confirmation
    /// clocks start on the same tick as the live strategy's.
    ///
    /// D-3: this does NOT rebuild the variant set. Rebuilding every round reset
    /// every variant's sample counter, so across a 900s production round it could
    /// never reach `min_sample_count`. Closed-trade history is retained so
    /// metrics accumulate across round boundaries.
    pub fn on_round(
        &mut self,
        markets: &[CryptoMarket],
        seeds: &[(String, OrderbookSnapshot)],
        now_ms: i64,
    ) {
        self.token_expiry.clear();
        for m in markets {
            self.token_expiry
                .insert(m.up_token_id.clone(), m.expires_at_ms);
            self.token_expiry
                .insert(m.down_token_id.clone(), m.expires_at_ms);
        }
        self.round_markets = markets.to_vec();
        if !self.enabled {
            return;
        }
        for u in self.units.iter_mut() {
            u.set.on_round(markets, seeds, now_ms);
        }
    }

    /// Feed a market tick to every twin (baseline + mutated) of every strategy.
    /// Observation only: this never touches the real ledger, positions or orders.
    pub fn on_tick(&mut self, token_id: &str, book: &OrderbookSnapshot, now_ms: i64) {
        if !self.enabled || self.round_markets.is_empty() {
            return;
        }
        let round_slot = self
            .round_markets
            .first()
            .map(|m| m.round_slot)
            .unwrap_or(0);
        let expires_at = self
            .token_expiry
            .get(token_id)
            .copied()
            .unwrap_or(now_ms + 900_000);
        let time_left_sec = (expires_at - now_ms) / 1000;
        let ctx = ShadowTickCtx {
            markets: &self.round_markets,
            token_id,
            book,
            round_slot,
            time_left_sec,
            now_ms,
        };
        let asset_name = self
            .round_markets
            .iter()
            .find(|m| m.up_token_id == token_id || m.down_token_id == token_id)
            .map(|m| m.asset.as_str());
        let spot_price = asset_name.and_then(|a| self.last_spot.get(a).copied());
        let spot_momentum = asset_name
            .and_then(|a| {
                let cur = self.last_spot.get(a)?.to_f64()?;
                let prev = self.prev_spot.get(a)?.to_f64()?;
                (prev > 0.0).then_some((cur - prev) / prev)
            })
            .unwrap_or(0.0);
        for done_ep in self.episodes.on_book(token_id, book, now_ms) {
            self.price_model.ingest_episode(&done_ep, spot_momentum);
        }
        let lat_snap = self.latency.snapshot();
        let lat_regime = self.latency.regime();
        for u in self.units.iter_mut() {
            for v in u.set.variants.iter_mut() {
                if v.crashed {
                    continue;
                }
                let panicked = catch_unwind(AssertUnwindSafe(|| v.on_tick(&ctx))).unwrap_or(true);
                if panicked {
                    v.crashed = true;
                    tracing::warn!(
                        strategy = %u.strategy,
                        variant = %v.id,
                        "shadow variant panicked — quarantined"
                    );
                    continue;
                }
                for detail in v.take_closed_details() {
                    if v.is_baseline {
                        u.calibration.record_baseline(detail.net_pnl);
                    }
                    let ep = episode::build_episode(
                        detail.exit_ms,
                        episode::EpisodeKind::Shadow,
                        &u.strategy,
                        &v.id,
                        &detail.token_id,
                        detail.entry_price,
                        detail.exit_price,
                        detail.net_pnl,
                        detail.hold_sec,
                        Some(book),
                        spot_price,
                        time_left_sec,
                        lat_snap,
                        lat_regime,
                        detail.mfe,
                        detail.mae,
                    );
                    self.episodes.start_episode(ep);
                }
            }
        }
    }

    /// Run one evaluation pass for EVERY strategy. Each unit is decided
    /// independently (its own baseline metrics, its own cooldown), so at most one
    /// result per strategy and never one strategy's outcome gating another's.
    pub fn evaluate(&mut self, now_ms: i64) -> Vec<EvolutionOutcome> {
        // E13: undecided proposals past their TTL expire here, so the pending
        // list never shows a stale decision opportunity. Runs even while the
        // engine is switched off — a held proposal is bookkeeping, and quietly
        // letting its TTL lapse is exactly the staleness the operator cannot see.
        let expired = self.proposal_store.expire_stale(now_ms);
        if expired > 0 {
            tracing::info!(count = expired, "shadow evolution proposals expired");
        }
        // The engine switch is the master switch: while it is off nothing moves,
        // not even a backlog the auto switch would otherwise drain. An operator
        // who switches the engine off to stop the machinery must not find that it
        // applied a held proposal anyway.
        if !self.enabled {
            return Vec::new();
        }
        // #249: in unattended mode a held proposal is a contradiction — nobody is
        // going to answer it — so the backlog is decided (as `auto`) before this
        // pass looks for anything new. Done HERE rather than in `set_auto_evolve`
        // so that flipping the switch does not itself apply a parameter: the next
        // pass applies it, with the guards re-checked against the parameters in
        // force at that moment.
        let mut out = if self.auto_evolve {
            self.adopt_pending(now_ms)
        } else {
            Vec::new()
        };
        for i in 0..self.units.len() {
            if let Some(o) = self.evaluate_unit(i, now_ms) {
                out.push(o);
            }
        }
        out
    }

    /// Decide every held proposal the way the auto switch implies a human would,
    /// under the very same guards and audit trail (`decide_as` with
    /// `DecidedBy::Auto`), so an unattended adoption stays as inspectable as a
    /// hand-clicked one.
    ///
    /// A proposal whose premises moved while it was held (the strategy evolved
    /// again, or an operator edited knobs in between) fails the re-check and is
    /// closed out as rejected WITH the guard's reason — a stale proposal is
    /// recorded, never silently dropped. Returns the adoptions, for the event
    /// stream the UIs follow.
    fn adopt_pending(&mut self, now_ms: i64) -> Vec<EvolutionOutcome> {
        let mut out = Vec::new();
        for p in self.proposal_store.pending() {
            match self.decide_as(&p.id, Decision::Accept, now_ms, DecidedBy::Auto) {
                Ok(DecisionResult::Accepted { proposal }) => {
                    tracing::info!(
                        strategy = %proposal.strategy,
                        proposal = %proposal.id,
                        "auto-evolve adopted a held proposal"
                    );
                    out.push(EvolutionOutcome::Applied(adoption_signal(
                        &proposal, now_ms,
                    )));
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    proposal = %p.id,
                    reason = %e,
                    "auto-evolve could not adopt a held proposal"
                ),
            }
        }
        out
    }

    /// Evaluate one unit by index (a borrow of one unit, never of the registry).
    fn evaluate_unit(&mut self, i: usize, now_ms: i64) -> Option<EvolutionOutcome> {
        let cfg = self.cfg.clone();
        let exec_delay_ms = self.latency.effective_exec_delay_ms();
        let regime = self.latency.regime();
        let outcome;
        let mut rejection: Option<(EvolveSignal, String)> = None;
        let mut applied: Option<EvolveSignal> = None;
        let mut held: Option<EvolutionProposal> = None;
        let mut adopted: Option<EvolutionProposal> = None;
        {
            let u = &mut self.units[i];
            // Sim-to-Real calibration + toxic-fill gate: freeze evolution if
            // baseline shadow diverges sharply from realized live performance or
            // adverse selection / fill-rate collapse breaches safety bounds.
            if let Some(reason) = u.calibration.drift_alert_reason(
                10,
                rust_decimal_macros::dec!(0.25),
                rust_decimal_macros::dec!(0.40),
                rust_decimal_macros::dec!(0.20),
            ) {
                tracing::warn!(
                    strategy = %u.strategy,
                    %reason,
                    "sim-to-real / adverse-selection threshold breached — pausing evolution"
                );
                return None;
            }
            let baseline;
            let (signal, variant_index) = {
                baseline = u.set.baseline_metrics(cfg.evaluation_window_secs, now_ms);
                let Some(sel) = evaluator::evaluate(
                    &cfg,
                    &u.strategy,
                    &mut u.set,
                    &baseline,
                    now_ms,
                    u.last_evolution_ms,
                ) else {
                    // Stagnation auto-rotation via UCB1 bandit so search never
                    // stalls indefinitely on an unproductive knob. Record a small
                    // negative outcome for each evaluated non-winning arm so
                    // untried arms take precedence instead of re-selecting the
                    // same +inf arms forever.
                    let stagnate_secs = (cfg.evaluation_window_secs * 2).max(3600);
                    if u.last_scaffold_ms > 0
                        && (now_ms - u.last_scaffold_ms) / 1000 >= stagnate_secs
                        && u.specs.len() > 1
                    {
                        let base_params: StrategyParams = (**u.cell.load()).clone();
                        let mut stagnated_arms: Vec<(String, bool)> = Vec::new();
                        for v in &u.set.variants {
                            if v.is_baseline {
                                continue;
                            }
                            for (k, nv) in v.params.iter() {
                                if let Some(ov) = base_params.get(k)
                                    && nv != ov
                                {
                                    let arm = (k.to_string(), nv > ov);
                                    if !stagnated_arms.contains(&arm) {
                                        stagnated_arms.push(arm);
                                    }
                                }
                            }
                        }
                        for (knob, up) in stagnated_arms {
                            u.bandit.record_outcome(regime, &knob, up, -0.1);
                        }
                        u.scaffold_bandit(&cfg, regime, exec_delay_ms, now_ms);
                    }
                    return None;
                };
                (sel.signal, sel.variant_index)
            };
            // Safety locks. Lock 0 (declaration) and Lock 1 (domain) are checked
            // against THIS strategy's own declaration; Lock 2 (gradient) against
            // the parameters in force; Lock 3 against the immutable laws.
            let old: StrategyParams = (**u.cell.load()).clone();
            let Some(new_params) = signal.to_params.for_strategy(&u.strategy).cloned() else {
                return None; // a signal that does not name this strategy is dropped
            };
            let checked = guard::validate_declared(&new_params, &u.specs)
                .and_then(|_| guard::validate_domain(&new_params, &u.specs))
                .and_then(|_| guard::validate_gradient(&old, &new_params, cfg.max_gradient))
                .and_then(|_| guard::validate_immutable(&cfg.risk));

            match checked {
                Err(e) => {
                    u.rejected_count += 1;
                    // Respect the cooldown even on rejection: a rejected proposal
                    // must not become a hot rejection loop.
                    u.last_evolution_ms = now_ms;
                    rejection = Some((signal, e.to_string()));
                }
                Ok(()) if cfg.auto_evolve => {
                    // Unattended mode (E13): publish atomically and re-anchor
                    // THIS strategy, exactly as before the proposal workflow.
                    u.previous = Some(old.clone());
                    u.cell.store(Arc::new(new_params.clone()));
                    u.last_evolution_ms = now_ms;
                    u.evolution_count += 1;
                    // The comparison block is measured BEFORE the re-anchor
                    // clears the twin's history, and the adoption is recorded as
                    // a decided proposal (#251): an unattended adoption is the
                    // one thing an operator most needs to see, and it used to
                    // leave no ledger row at all — the panel showed an empty
                    // 台账 while the parameters had in fact moved.
                    let variant_metrics =
                        u.set.variants[variant_index].metrics(cfg.evaluation_window_secs, now_ms);
                    let moved_arms: Vec<(String, bool)> = new_params
                        .iter()
                        .filter_map(|(k, nv)| {
                            let ov = old.get(k)?;
                            (nv != ov).then_some((k.to_string(), nv > ov))
                        })
                        .collect();
                    for (k, up) in &moved_arms {
                        u.bandit.record_outcome(regime, k, *up, 1.0);
                    }
                    u.canary = Some(bandit::CanaryWatch::new(
                        regime,
                        moved_arms,
                        now_ms,
                        Decimal::ZERO,
                    ));
                    u.scaffold(&cfg, exec_delay_ms, now_ms);
                    // The adoption is durable: a rollback must be able to undo
                    // it after a restart, so the promotion log gets the record —
                    // stamped with the ladder it was measured under (#269).
                    let caliber = exit_caliber(&cfg.exit_cfg);
                    self.proposal_store.record_promotion(
                        &signal.signal_id,
                        &u.strategy,
                        &old,
                        &new_params,
                        DecidedBy::Auto,
                        now_ms,
                        &caliber,
                    );
                    adopted = Some(EvolutionProposal {
                        // A distinct prefix: this row is not a held proposal that
                        // was decided, and it must never fold into one that is
                        // (a same-millisecond id would silently replace a row).
                        id: format!("auto-{now_ms}-{}", u.strategy),
                        strategy: u.strategy.clone(),
                        dims: moved_dims(&old, &new_params),
                        from_params: old,
                        to_params: new_params,
                        baseline: proposal::TradeMetrics::from_window(&baseline),
                        variant: proposal::TradeMetrics::from_window(&variant_metrics),
                        reason: signal.reason,
                        confidence: signal.confidence,
                        sample_count: signal.sample_count,
                        created_at_ms: now_ms,
                        expires_at_ms: now_ms,
                        state: proposal::ProposalState::Accepted,
                        decided_by: Some(DecidedBy::Auto),
                        decided_at_ms: Some(now_ms),
                        // An adoption's reason is the comparison block itself.
                        decided_reason: None,
                        cycle_seq: self.cycle_seq,
                    });
                    applied = Some(signal);
                }
                Ok(()) => {
                    // Manual mode (E13): HOLD. The cell does not move and the
                    // twin keeps running; the operator decides over IPC. The
                    // variant's metrics were just measured for the guard pass —
                    // reuse them as the proposal's comparison block.
                    let variant_metrics =
                        u.set.variants[variant_index].metrics(cfg.evaluation_window_secs, now_ms);
                    let dims = moved_dims(&old, &new_params);
                    held = Some(EvolutionProposal {
                        id: format!("prop-{now_ms}-{}", u.strategy),
                        strategy: u.strategy.clone(),
                        dims,
                        from_params: old,
                        to_params: new_params,
                        baseline: proposal::TradeMetrics::from_window(&baseline),
                        variant: proposal::TradeMetrics::from_window(&variant_metrics),
                        reason: signal.reason,
                        confidence: signal.confidence,
                        sample_count: signal.sample_count,
                        created_at_ms: now_ms,
                        expires_at_ms: now_ms + cfg.proposal_ttl_secs * 1000,
                        state: proposal::ProposalState::Proposed,
                        decided_by: None,
                        decided_at_ms: None,
                        decided_reason: None,
                        cycle_seq: self.cycle_seq,
                    });
                }
            }
        }
        // Audit outside the unit borrow. Re-anchoring just cleared the trade
        // history the proposal was measured on, so this record is the only trace
        // of what was decided and why.
        if let Some((signal, reason)) = rejection {
            tracing::warn!(strategy = %signal.strategy, reason = %reason, "shadow evolution rejected");
            self.audit
                .record_rejection(&signal, reason.clone(), "failed", "n/a");
            outcome = Some(EvolutionOutcome::Rejected { signal, reason });
        } else if let Some(signal) = applied {
            self.audit.record_applied(&signal);
            // #251: the ledger row for the unattended adoption, written outside
            // the unit borrow like every other store write here.
            if let Some(p) = adopted {
                self.proposal_store.put(p);
            }
            outcome = Some(EvolutionOutcome::Applied(signal));
        } else if let Some(proposal) = held {
            // One pending proposal per strategy: a fresher qualifying signal
            // replaces a pending one with different targets (the older
            // comparison is stale), and an identical re-proposal is a no-op.
            let existing = self.proposal_store.pending_for(&proposal.strategy).cloned();
            match existing {
                Some(prev) if prev.to_params == proposal.to_params => {
                    outcome = None; // already held, nothing new to show
                }
                Some(mut prev) => {
                    prev.state = proposal::ProposalState::Superseded;
                    prev.decided_at_ms = Some(now_ms);
                    prev.decided_reason = Some(proposal::DecisionReason::Superseded {
                        by_id: proposal.id.clone(),
                    });
                    self.proposal_store.put(prev);
                    self.proposal_store.put(proposal.clone());
                    outcome = Some(EvolutionOutcome::Proposed(proposal));
                }
                None => {
                    self.proposal_store.put(proposal.clone());
                    outcome = Some(EvolutionOutcome::Proposed(proposal));
                }
            }
        } else {
            outcome = None;
        }
        outcome
    }

    /// Apply a parameter set for ONE strategy directly (internal/tests). The same
    /// locks as an evolved proposal are enforced.
    pub fn set_params(
        &mut self,
        strategy: &str,
        params: StrategyParams,
        now_ms: i64,
    ) -> Result<(), String> {
        let cfg = self.cfg.clone();
        let u = self
            .units
            .iter_mut()
            .find(|u| u.strategy == strategy)
            .ok_or_else(|| format!("strategy {strategy} is not evolvable"))?;
        let old: StrategyParams = (**u.cell.load()).clone();
        guard::validate_declared(&params, &u.specs).map_err(|e| e.to_string())?;
        guard::validate_domain(&params, &u.specs).map_err(|e| e.to_string())?;
        guard::validate_gradient(&old, &params, cfg.max_gradient).map_err(|e| e.to_string())?;
        guard::validate_immutable(&cfg.risk).map_err(|e| e.to_string())?;
        u.previous = Some(old);
        u.cell.store(Arc::new(params));
        u.last_evolution_ms = now_ms;
        Ok(())
    }

    /// Operator override for ONE strategy: validate, hot-swap and audit — manual
    /// parameter changes used to leave no trace at all.
    pub fn apply_params(&mut self, params: MutableParams, now_ms: i64) -> Result<(), String> {
        if params.len() != 1 {
            return Err("apply takes exactly one strategy's parameters".into());
        }
        let strategy = params.strategies()[0].to_string();
        let newp = params.for_strategy(&strategy).cloned().unwrap_or_default();
        let old = {
            let mut m = MutableParams::new();
            if let Some(p) = self.params_for(&strategy) {
                m.set_strategy(&strategy, p);
            }
            m
        };
        self.set_params(&strategy, newp.clone(), now_ms)?;
        let new_full = {
            let mut m = MutableParams::new();
            m.set_strategy(&strategy, newp);
            m
        };
        self.audit
            .record_manual(&strategy, now_ms, &old, &new_full, "operator override");
        Ok(())
    }

    /// Roll back ONE strategy to the parameters in force before its last change.
    /// A strategy that never changed anything is an explicit error, never a
    /// silent no-op that another strategy's rollback could be mistaken for.
    ///
    /// E13: when the in-memory anchor is gone (a restart dropped `previous`)
    /// the promotion log takes over — the last un-rolled-back promotion for
    /// this strategy is restored, so the one-click rollback survives a
    /// restart. The restore re-checks the declaration/domain/immutable locks
    /// but NOT the gradient: it restores a value that was already in force
    /// once, which is not a step in an unbounded direction.
    pub fn rollback(&mut self, strategy: &str, now_ms: i64) -> Result<EvolutionOutcome, String> {
        let cfg = self.cfg.clone();
        let u = self
            .units
            .iter_mut()
            .find(|u| u.strategy == strategy)
            .ok_or_else(|| format!("strategy {strategy} is not evolvable"))?;
        let restore = match u.previous.clone() {
            Some(prev) => prev,
            None => {
                let cfg_restored = self
                    .proposal_store
                    .last_active_promotion(strategy)
                    .ok_or_else(|| {
                        format!("strategy {strategy} has no previous parameters to roll back to")
                    })?;
                guard::validate_declared(&cfg_restored.from_params, &u.specs)
                    .map_err(|e| e.to_string())?;
                guard::validate_domain(&cfg_restored.from_params, &u.specs)
                    .map_err(|e| e.to_string())?;
                guard::validate_immutable(&cfg.risk).map_err(|e| e.to_string())?;
                cfg_restored.from_params
            }
        };
        let from: StrategyParams = (**u.cell.load()).clone();
        u.cell.store(Arc::new(restore.clone()));
        u.previous = Some(from.clone());
        u.last_evolution_ms = now_ms;
        // E13: the rollback must also clear the cross-restart restore target —
        // otherwise a second rollback after a restart would re-apply exactly
        // what the operator just undid.
        let undone = self
            .proposal_store
            .last_active_promotion(strategy)
            .map(|r| r.proposal_id)
            .unwrap_or_else(|| "memory".into());
        self.proposal_store.record_rollback(
            &undone,
            strategy,
            &from,
            &restore,
            now_ms,
            &exit_caliber(&self.cfg.exit_cfg),
        );
        let (mut fm, mut tm) = (MutableParams::new(), MutableParams::new());
        fm.set_strategy(strategy, from);
        tm.set_strategy(strategy, restore);
        self.audit.record_rollback(strategy, now_ms, &fm, &tm);
        Ok(EvolutionOutcome::RolledBack {
            strategy: strategy.to_string(),
            from: fm,
            to: tm,
        })
    }
}

mod promotion;

#[cfg(test)]
mod tests;
