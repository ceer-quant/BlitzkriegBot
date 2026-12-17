//! E13 promotion workflow for [`ShadowEvolution`].

use super::*;

impl ShadowEvolution {
    // ── E13 (#95): the promotion workflow ────────────────────────────────────

    /// The operator's verdict on ONE held proposal. The acceptance re-runs the
    /// FULL guard chain against the parameters in force at decision time — a
    /// proposal is an observation, never a bypass of the locks.
    pub fn decide(
        &mut self,
        id: &str,
        decision: Decision,
        now_ms: i64,
    ) -> Result<DecisionResult, String> {
        self.decide_as(id, decision, now_ms, DecidedBy::User)
    }

    /// `decide` with the actor named in the record. The auto switch drains its
    /// own backlog through here (#249) so that an unattended adoption travels
    /// the same code path as a hand-clicked one — same guards, same audit, same
    /// promotion log — and differs only in who is on record.
    pub fn decide_as(
        &mut self,
        id: &str,
        decision: Decision,
        now_ms: i64,
        by: DecidedBy,
    ) -> Result<DecisionResult, String> {
        let cfg = self.cfg.clone();
        let mut proposal = self
            .proposal_store
            .get(id)
            .cloned()
            .ok_or_else(|| format!("proposal {id} is unknown"))?;
        if !proposal.is_decidable() {
            return Err(format!(
                "proposal {id} is already {} — a decided proposal cannot be re-decided",
                proposal.state
            ));
        }
        match decision {
            Decision::Accept => {
                let u = self
                    .units
                    .iter_mut()
                    .find(|u| u.strategy == proposal.strategy)
                    .ok_or_else(|| {
                        format!("strategy {} is no longer evolvable", proposal.strategy)
                    })?;
                let old: StrategyParams = (**u.cell.load()).clone();
                // Which lock refused is part of what an operator reads, so the
                // chain names it instead of collapsing four locks into one
                // "guards failed" (#251).
                let checked = guard::validate_declared(&proposal.to_params, &u.specs)
                    .map_err(|e| ("declared", e))
                    .and_then(|_| {
                        guard::validate_domain(&proposal.to_params, &u.specs)
                            .map_err(|e| ("domain", e))
                    })
                    .and_then(|_| {
                        guard::validate_gradient(&old, &proposal.to_params, cfg.max_gradient)
                            .map_err(|e| ("gradient", e))
                    })
                    .and_then(|_| {
                        guard::validate_immutable(&cfg.risk).map_err(|e| ("immutable", e))
                    });
                if let Err((lock, e)) = checked {
                    // The world moved while the proposal was held (the strategy
                    // evolved again, or the operator edited knobs): the stale
                    // proposal is refused explicitly and closed out — and the lock
                    // that refused it is recorded on the record and in the audit
                    // log, because this path used to leave no reason anywhere and
                    // an auto-refusal then read as a glitch (#251).
                    let detail = e.to_string();
                    proposal.state = ProposalState::Rejected;
                    proposal.decided_by = Some(by);
                    proposal.decided_at_ms = Some(now_ms);
                    proposal.decided_reason = Some(proposal::DecisionReason::GuardFailed {
                        guard: lock.to_string(),
                        detail: detail.clone(),
                    });
                    // The ledger row this writes says 已拒绝, so the counter has to
                    // say the same thing (#251).
                    u.rejected_count += 1;
                    self.audit.record_rejection(
                        &adoption_signal(&proposal, now_ms),
                        format!("{lock} lock no longer holds: {detail}"),
                        if lock == "gradient" { "failed" } else { "n/a" },
                        if lock == "immutable" { "failed" } else { "n/a" },
                    );
                    self.proposal_store.put(proposal.clone());
                    return Err(format!(
                        "proposal {id} no longer passes the {lock} lock: {detail}"
                    ));
                }
                let exec_delay_ms = self.latency.effective_exec_delay_ms();
                let regime = self.latency.regime();
                let moved_arms: Vec<(String, bool)> = proposal
                    .to_params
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
                u.previous = Some(old);
                u.cell.store(Arc::new(proposal.to_params.clone()));
                u.last_evolution_ms = now_ms;
                u.evolution_count += 1;
                u.scaffold(&cfg, exec_delay_ms, now_ms);
                proposal.state = ProposalState::Accepted;
                proposal.decided_by = Some(by);
                proposal.decided_at_ms = Some(now_ms);
                let from_params = proposal.from_params.clone();
                let to_params = proposal.to_params.clone();
                let strategy = proposal.strategy.clone();
                let signal = adoption_signal(&proposal, now_ms);
                self.audit.record_applied(&signal);
                self.proposal_store.put(proposal.clone());
                self.proposal_store.record_promotion(
                    id,
                    &strategy,
                    &from_params,
                    &to_params,
                    by,
                    now_ms,
                    &exit_caliber(&self.cfg.exit_cfg),
                );
                Ok(DecisionResult::Accepted { proposal })
            }
            Decision::Reject => {
                proposal.state = ProposalState::Rejected;
                proposal.decided_by = Some(by);
                proposal.decided_at_ms = Some(now_ms);
                proposal.decided_reason = Some(proposal::DecisionReason::Rejected);
                if let Some(u) = self
                    .units
                    .iter_mut()
                    .find(|u| u.strategy == proposal.strategy)
                {
                    u.rejected_count += 1;
                }
                self.audit.record_rejection(
                    &adoption_signal(&proposal, now_ms),
                    "rejected by operator".into(),
                    "n/a",
                    "n/a",
                );
                self.proposal_store.put(proposal.clone());
                Ok(DecisionResult::Rejected { proposal })
            }
            Decision::Defer => {
                proposal.state = ProposalState::Deferred;
                proposal.decided_at_ms = Some(now_ms);
                self.proposal_store.put(proposal.clone());
                Ok(DecisionResult::Deferred { proposal })
            }
        }
    }

    /// Every known proposal's latest state, newest first (IPC surface).
    pub fn all_proposals(&self, limit: usize) -> Vec<EvolutionProposal> {
        self.proposal_store.latest(limit)
    }

    pub fn pending_proposal_count(&self) -> usize {
        self.proposal_store.pending_count()
    }

    /// The unattended switch (the UIs' auto-evolve checkbox). Persisted into
    /// SQLite `kernel_meta` before mutating in-memory state so a store failure
    /// refuses the switch loudly instead of lying.
    pub fn set_auto_evolve_persisting(&mut self, on: bool) -> Result<bool, String> {
        let persisted =
            self.persist_switch(crate::risk::account_store::SHADOW_AUTO_EVOLVE_META, on)?;
        if self.auto_evolve != on {
            self.auto_evolve = on;
            self.cfg.auto_evolve = on;
            tracing::info!(auto_evolve = on, "shadow evolution auto-evolve switched");
            self.persist_state();
        }
        Ok(persisted)
    }

    /// Runtime convenience wrapper for in-process callers/tests that do not
    /// surface a persistence receipt.
    pub fn set_auto_evolve(&mut self, on: bool) {
        if let Err(e) = self.set_auto_evolve_persisting(on) {
            tracing::error!(
                auto_evolve = on,
                error = %e,
                "shadow evolution auto-evolve switch persistence failed"
            );
        }
    }

    pub fn auto_evolve(&self) -> bool {
        self.auto_evolve
    }

    /// `(last_cycle_ms, cycle_seq)` for the status surface.
    pub fn cycle_info(&self) -> (i64, u64) {
        (self.last_cycle_ms, self.cycle_seq)
    }

    /// Seconds between DEEP rounds (the status surface's period display). Sent
    /// with the status because a UI that hard-codes "72 hours" lies the moment
    /// the resolved configuration says otherwise.
    pub fn cycle_secs(&self) -> i64 {
        self.cfg.evolution_cycle_secs
    }

    /// When the next DEEP round fires (`None` before the first observation
    /// starts the clock, or while disabled).
    pub fn next_cycle_at_ms(&self, now_ms: i64) -> Option<i64> {
        if !self.enabled {
            return None;
        }
        if self.last_cycle_ms == 0 {
            return None;
        }
        Some(self.last_cycle_ms + self.cfg.evolution_cycle_secs * 1000).filter(|t| *t > now_ms)
    }

    /// Write ONE switch flip into SQLite `kernel_meta`. Returns `Ok(true)` when
    /// durably persisted, `Ok(false)` when no SQLite store is attached
    /// (backtester / memory-only tests), and `Err` when the store write fails.
    pub(super) fn persist_switch(
        &self,
        meta_key: &'static str,
        value: bool,
    ) -> Result<bool, String> {
        let Some(db) = self.settings_db.as_ref() else {
            tracing::debug!(
                switch = meta_key,
                "no SQLite store on this core — the switch is runtime-only"
            );
            return Ok(false);
        };
        db.save_kernel_meta(meta_key, if value { "true" } else { "false" })
            .map(|()| true)
            .map_err(|e| {
                tracing::error!(
                    switch = meta_key,
                    value,
                    "{e} — refusing switch flip because persistence failed"
                );
                format!("shadow evolution switch `{meta_key}` not persisted: {e}")
            })
    }

    /// Attach the SQLite store the switch verbs persist into (the boot's
    /// `open_account_risk_db` does this once the file is open).
    pub fn attach_settings_db(&mut self, db: crate::risk::account_store::AccountRiskDb) {
        self.settings_db = Some(db);
    }

    /// Persist the pure bookkeeping (the deep-round clock). The switch keys
    /// are NO LONGER written here either: their home is the SQLite
    /// `kernel_meta` cells (see [`Self::persist_switch`]; issue 751's store
    /// seam, `.env` read-only since 操作者裁决 2026-11-14), and a state.json
    /// that carries them at all is legacy read-past.
    pub(super) fn persist_state(&self) {
        self.proposal_store.save_state(proposal::PersistedState {
            // The legacy switch keys stay `None`: the SQLite `kernel_meta`
            // cells are their home (see `persist_switch`), and writing them
            // here would resurrect this file as a second source.
            enabled: None,
            auto_evolve: None,
            last_cycle_ms: self.last_cycle_ms,
            cycle_seq: self.cycle_seq,
            epoch: self.epoch.clone(),
        });
    }

    /// E13: the 72h DEEP round. First call only starts the clock (a restart
    /// must not fire a round immediately if the persisted clock says
    /// otherwise); every round re-anchors every unit's variant set with
    /// compound multi-knob mutants, so a cycle explores knob COMBINATIONS
    /// between the single-knob re-anchors.
    pub fn maybe_evolution_cycle(&mut self, now_ms: i64) -> Option<EvolutionCycleEvent> {
        if !self.enabled {
            return None;
        }
        if self.last_cycle_ms == 0 {
            self.last_cycle_ms = now_ms;
            self.persist_state();
            return None;
        }
        if now_ms - self.last_cycle_ms < self.cfg.evolution_cycle_secs * 1000 {
            return None;
        }
        let exec_delay_ms = self.latency.effective_exec_delay_ms();
        for i in 0..self.units.len() {
            self.units[i].scaffold_deep(&self.cfg, exec_delay_ms, now_ms);
        }
        self.last_cycle_ms = now_ms;
        self.cycle_seq += 1;
        self.persist_state();
        let event = EvolutionCycleEvent {
            cycle_seq: self.cycle_seq,
            dims: self.cfg.deep_dims,
            strategies: self.strategy_names(),
            at_ms: now_ms,
        };
        tracing::info!(
            cycle = event.cycle_seq,
            dims = event.dims,
            "deep evolution round re-anchored variant sets"
        );
        Some(event)
    }

    /// The exit-ladder identity this manager's twins replay (#269). Stamped on
    /// every promotion record, so a comparison can always be traced back to the
    /// policy it was measured under.
    pub fn exit_caliber(&self) -> String {
        exit_caliber(&self.cfg.exit_cfg)
    }

    /// Status of one strategy. `None` = this strategy is **not evolvable** (it
    /// declares no knobs) — an explicit answer, not a generic "disabled", so an
    /// operator can tell "no knobs declared" from "evolution switched off" and
    /// from "this strategy just changed something".
    pub fn status(&self, strategy: &str, now_ms: i64) -> Option<EvolutionStatus> {
        let u = self.units.iter().find(|u| u.strategy == strategy)?;
        if !self.enabled {
            return Some(EvolutionStatus::Disabled);
        }
        if u.last_evolution_ms > 0 && now_ms - u.last_evolution_ms < self.cfg.cooldown_secs * 1000 {
            return Some(EvolutionStatus::Cooling);
        }
        Some(EvolutionStatus::Evaluating)
    }

    /// Aggregate status: `Disabled` when off; otherwise `Cooling` when ANY unit is
    /// cooling (the conservative aggregate — something just changed), else
    /// `Evaluating`. Kept for callers that predate per-strategy status.
    pub fn aggregate_status(&self, now_ms: i64) -> EvolutionStatus {
        if !self.enabled {
            return EvolutionStatus::Disabled;
        }
        if self.units.iter().any(|u| {
            u.last_evolution_ms > 0 && now_ms - u.last_evolution_ms < self.cfg.cooldown_secs * 1000
        }) {
            return EvolutionStatus::Cooling;
        }
        EvolutionStatus::Evaluating
    }

    /// Per-variant snapshots, each tagged with the strategy it belongs to.
    pub fn variant_views(&mut self, now_ms: i64) -> Vec<VariantView> {
        let window = self.cfg.evaluation_window_secs;
        self.variant_views_over_window(window, now_ms)
    }

    pub fn variant_views_over_window(&mut self, window_secs: i64, now_ms: i64) -> Vec<VariantView> {
        let mut out = Vec::new();
        for u in self.units.iter_mut() {
            for v in u.set.variants.iter_mut() {
                let m = v.metrics(window_secs, now_ms);
                out.push(VariantView {
                    id: v.id.clone(),
                    label: v.label.clone(),
                    strategy: u.strategy.clone(),
                    sample_count: m.sample_count,
                    win_rate: m.win_rate(),
                    profit_factor: m.profit_factor(),
                    total_pnl_usd: m.total_pnl,
                    age_sec: v.age_sec(now_ms),
                    is_baseline: v.is_baseline,
                });
            }
        }
        out
    }

    /// Recent audit records. `None` = every strategy's records concatenated;
    /// `Some(name)` = that strategy's file only, never another's.
    pub fn history(&self, strategy: Option<&str>, limit: usize) -> Vec<audit::AuditRecord> {
        match strategy {
            Some(s) => self.audit.recent(s, limit),
            None => {
                let mut out = Vec::new();
                for name in self.audit.strategies() {
                    out.extend(self.audit.recent(&name, limit));
                }
                out
            }
        }
    }

    /// Strategies that have at least one audit record.
    pub fn audited_strategies(&self) -> Vec<String> {
        self.audit.strategies()
    }

    pub fn evolution_count(&self, strategy: &str) -> u64 {
        self.units
            .iter()
            .find(|u| u.strategy == strategy)
            .map(|u| u.evolution_count)
            .unwrap_or(0)
    }
    pub fn rejected_count(&self, strategy: &str) -> u64 {
        self.units
            .iter()
            .find(|u| u.strategy == strategy)
            .map(|u| u.rejected_count)
            .unwrap_or(0)
    }
    /// Total variants across every strategy (0 when disabled).
    pub fn variant_count(&self) -> usize {
        self.units.iter().map(|u| u.set.len()).sum()
    }
    pub fn seconds_since_last_evolution(&self, strategy: &str, now_ms: i64) -> i64 {
        match self.units.iter().find(|u| u.strategy == strategy) {
            Some(u) if u.last_evolution_ms > 0 => (now_ms - u.last_evolution_ms) / 1000,
            _ => -1,
        }
    }
}
