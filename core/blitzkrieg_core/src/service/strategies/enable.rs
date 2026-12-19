//! Strategy enable/scope/compat handshake (E27): global toggle, per-account
//! scoped enablement, plugin-mode handshake. Moved verbatim from
//! `service/strategies.rs` (pure code motion).

use crate::model::{CoreError, CoreErrorCode, CoreResult};
use crate::risk::account_store::{AUTO_ROUTE_SETTING, STRATEGIES_SETTING};
use blitzkrieg_market_api::net::now_ms;

use super::Core;

impl Core {
    pub fn strategy_names(&self) -> Vec<String> {
        let mut names = self
            .engine
            .as_ref()
            .map(|e| e.supported_strategies())
            .unwrap_or_default();
        if let Some(e) = self.engine.as_ref() {
            for (name, _) in e.scope_sources() {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names.sort();
        names.dedup();
        names
    }

    /// Enabled strategy names.
    pub fn enabled_strategy_names(&self) -> Vec<String> {
        self.engine
            .as_ref()
            .map(|e| e.enabled_strategies())
            .unwrap_or_default()
    }

    /// Toggle a strategy on the driving engine. Returns false when the engine
    /// is not attached or the name is unknown.
    ///
    /// A toggle changes which strategies Shadow Evolution watches (it registers
    /// around the enabled set), so the manager is rewired immediately: switching a
    /// strategy on brings its parameters and variants in, switching it off drops
    /// them. No restart, and nothing is traded by a strategy that is off.
    ///
    /// 账户↔venue 解耦语义: this is the GLOBAL strategy switch (the master
    /// power). The per-account 启用按钮 rides
    /// [`Self::set_scoped_strategy_enabled`] below.
    ///
    /// PERSISTENCE ASYMMETRY (issue 552 audit, honest wording): this toggle is
    /// a SESSION-level fact on the default scope's enabled flag — it does not
    /// persist. The durable per-account truth is only the store's
    /// enablement set (SQLite `strategy_assignments`): a kernel restart replays it, so a scope named in an
    /// account's set boots ENABLED even if the session toggled the global
    /// switch off. To keep a strategy off across restarts, remove it from
    /// every account's set (the panel's 启用按钮 / `account.strategies.set`).
    pub fn set_strategy_enabled(&mut self, name: &str, enabled: bool) -> bool {
        if enabled && self.lifecycle_registry.is_blocked_by_graveyard(name) {
            tracing::warn!(
                target: "risk",
                strategy = %name,
                "lifecycle_strategy_retired: refusing to re-enable retired strategy"
            );
            return false;
        }
        let ok = self
            .engine
            .as_mut()
            .map(|e| e.set_strategy_enabled(name, enabled))
            .unwrap_or(false);
        if ok {
            if enabled && crate::lifecycle_gate::is_mined_strategy(name) {
                self.lifecycle_registry.admit(name);
            }
            self.rewire_hot_params(now_ms());
            // Record the operator's intent: the next boot replays this set.
            // `None` (backtests, most tests) writes nothing.
            //
            // #188 (R7.1 L4): the mirror's failure is surfaced, never
            // swallowed. The toggle itself already took effect on the live
            // engine, so this is not an error the caller can undo — it is a
            // divergence between the running core and what the next boot
            // replays, reported at ERROR because silence is precisely how the
            // two carriers drifted apart before.
            if let Some(path) = &self.config.strategy_state_path
                && let Err(e) = crate::strategy_state::save(
                    std::path::Path::new(path),
                    &self.enabled_strategy_names(),
                )
            {
                tracing::error!(
                    path = %path,
                    error = %e,
                    "strategy state mirror NOT written after a global toggle — the \
                     running enabled-set and the next boot's replay have diverged; \
                     SQLite account_settings.strategies remains the authority"
                );
            }
        }
        ok
    }

    /// The per-account half of `strategy.enable {name, accountId?, reason?}`:
    /// set ONE (strategy, account) scope's enablement — persist to the
    /// account book's `strategies` set (memory first, disk after, one
    /// transaction) and drive the engine's scope state from it.
    ///
    /// Enable: the strategy joins the account's enablement set; a scope that
    /// does not exist yet is instantiated (Lua sources only — the same
    /// rebuild the boot uses) and arrives enabled; an existing
    /// exits-only-demoted scope returns to normal. Disable: the scope leaves
    /// the set; a flat scope is torn down, a scope holding positions is
    /// demoted EXITS-ONLY (no new entries, exits keep flowing to flat) —
    /// `kept_exits_only` names what was demoted, for the reply.
    ///
    /// `id` MUST be a configured account (the standard unknown-account
    /// refusal otherwise). `default` is a legal target: its scopes are the
    /// historical global-toggle shape, and its enablement set rides the same
    /// file. The GLOBAL toggle (`set_strategy_enabled`) is NOT touched —
    /// this is per-account state only.
    ///
    /// Returns `(kept_exits_only, set_now)` — the demoted names, and the
    /// account's enablement set as it now stands (the reply's echo).
    pub fn set_scoped_strategy_enabled(
        &mut self,
        id: &crate::account::AccountId,
        name: &str,
        enabled: bool,
        actor: &str,
        reason: &str,
        now_ms: i64,
    ) -> CoreResult<(Vec<String>, Vec<String>)> {
        use crate::schema::ACCOUNT_STRATEGIES_SET_NOTE;
        // Existence first, with the standard unknown-account refusal, before
        // anything touches disk.
        self.accounts.require(id)?;
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "strategy.enable: an empty strategy name cannot be addressed".to_string(),
            ));
        }
        // The assignable set is what `strategy.list` reports: every package
        // LOADED this session. Enabling an uninstalled strategy is refused —
        // a silent never-trading scope is the exact production accident the
        // rebuilt-scopes-start-ENABLED rule exists against.
        if self
            .engine
            .as_ref()
            .is_none_or(|e| !e.strategy_registered(trimmed))
        {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "strategy.enable: strategy `{trimmed}` is not registered — \
                     the assignable set is what `strategy.list` reports"
                ),
            ));
        }
        if enabled && self.lifecycle_registry.is_blocked_by_graveyard(trimmed) {
            return Err(CoreError::new(
                CoreErrorCode::RiskRejected,
                format!(
                    "lifecycle_strategy_retired: strategy `{trimmed}` is retired in the lifecycle graveyard and cannot be re-enabled"
                ),
            ));
        }
        // The account's current enablement set (the book is the truth), then
        // the toggle.
        let mut set: Vec<String> = self
            .accounts
            .account(id)
            .map(|a| a.strategies.clone())
            .unwrap_or_default();
        let present = set.iter().any(|s| s == trimmed);
        if enabled && !present {
            set.push(trimmed.to_string());
        } else if !enabled {
            set.retain(|s| s != trimmed);
        }
        // 持久优先：先落 SQLite（`account_settings.strategies`），失败则两侧都不动。
        // 操作者裁决 2026-11-14：策略集合不再写 `.env`。
        let Some(db) = self.account_risk_db.clone() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "strategy.enable: no SQLite store on this core — persistence is \
                 disabled (backtests and in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        let rendered = serde_json::to_string(&set).map_err(|e| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!("strategy.enable: the set does not render as JSON: {e}"),
            )
        })?;
        db.save_setting(id.as_str(), STRATEGIES_SETTING, Some(&rendered))
            .map_err(|e| {
                CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!("strategy.enable: SQLite 落盘失败，未做任何变更（{e}）"),
                )
            })?;
        self.accounts.set_strategies(id, set.clone(), now_ms)?;
        // #537: the default account's scoped write keeps the persisted
        // enabled-set in lockstep (the same mirror `set_account_strategies_
        // persisting` runs): the boot migrates the state file ONLY while the
        // default account has no `strategies` key, so a stale state file
        // would otherwise re-import a set the operator already emptied.
        //
        // #188 (R7.1 L4): the SQLite row above is the authority and it has
        // already committed — this mirror failing does NOT roll it back, so
        // the honest report is an ERROR naming the divergence, not a warn
        // that scrolls away. The scoped write itself still succeeded.
        if *id == crate::account::default_account_id()
            && let Some(state_path) = self.config.strategy_state_path.as_deref()
            && let Err(e) = crate::strategy_state::save(std::path::Path::new(state_path), &set)
        {
            tracing::error!(
                path = %state_path,
                account = %id,
                error = %e,
                "strategy state mirror NOT written after a scoped toggle — the SQLite \
                 account_settings.strategies row IS committed and authoritative; the \
                 legacy mirror is now stale and a boot with no strategies row would \
                 replay the old set"
            );
        }
        // Engine rebuild over the new set: removed-and-flat scopes drop,
        // removed-and-held scopes demote exits-only, added scopes
        // instantiate enabled.
        let held: Vec<String> = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| p.account_id == *id)
            .map(|p| p.strategy.clone())
            .collect();
        let kept_exits_only = self.rebuild_account_scopes(id, &set, &held);
        if enabled && crate::lifecycle_gate::is_mined_strategy(trimmed) {
            self.lifecycle_registry.admit(trimmed);
        }
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            strategy = %trimmed,
            enabled,
            set = ?set,
            exits_only = ?kept_exits_only,
            reason = %reason,
            "per-account strategy enablement written — scope rebuilt from the \
             account's enablement set, re-read at next boot ({ACCOUNT_STRATEGIES_SET_NOTE})",
        );
        Ok((kept_exits_only, set))
    }

    /// The per-account enablement readout: the accounts whose enablement set
    /// names this strategy, sorted, plus the default scope when the global
    /// toggle is ON and default carries no key of its own (the zero-config
    /// shape has no enablement-set row to point at). This is the WRITE-path
    /// truth ("which accounts does this strategy trade on"), kept for the
    /// boot-replay teeth and any caller that wants enablement, not hosting.
    ///
    /// NOTE the deliberate difference from `Engine::strategy_scopes` — what
    /// `strategy.list`'s per-row `accounts` field serves (the coordination
    /// contract, wired in server.rs): the HOSTED scope list, exits-only
    /// demotions included. A scope pulled out of the enablement set while
    /// holding positions must keep showing on the matrix — the panel needs
    /// to see "this account still manages its exits here" — while this
    /// function answers the narrower "whose enablement button names it".
    pub fn strategy_enabled_accounts(&self, name: &str) -> Vec<String> {
        let mut accounts: Vec<String> = self
            .accounts
            .account_list()
            .into_iter()
            .filter(|a| a.strategies.iter().any(|s| s == name))
            .map(|a| a.id.as_str().to_string())
            .collect();
        // The zero-config shape: a `default` with no enablement key whose
        // global toggle is ON still runs the strategy — its row says so.
        let default_id = crate::account::default_account_id();
        let default_has_key = self
            .accounts
            .account(&default_id)
            .is_some_and(|a| !a.strategies.is_empty());
        if !default_has_key
            && self
                .engine
                .as_ref()
                .is_some_and(|e| e.enabled_strategies().iter().any(|n| n == name))
        {
            accounts.push(default_id.as_str().to_string());
        }
        accounts.sort();
        accounts.dedup();
        accounts
    }

    /// The handshake verdict for one declaration, as an associated function so
    /// the load path can run it while the engine borrow is live (only
    /// field-disjoint access is legal there). `None` = compatible: an
    /// undeclared strategy participates not (§8.1 — every 0.2 library's
    /// state), and no active plugin (backtester, tests) leaves nothing to
    /// refuse against.
    ///
    /// Multi-plugin: the declaration is judged against EVERY snapshot and the
    /// strategy loads when ANY ONE plugin can serve it; the refusal names each
    /// plugin's own mismatch so the diagnostic stays complete. Single-plugin
    /// books render exactly the historical message (no per-plugin prefix).
    pub(super) fn modes_refusal(
        plugins: &[crate::compat::PluginModes],
        name: &str,
        modes: &[blitzkrieg_strategy_api::StrategyMode],
    ) -> Option<String> {
        if modes.is_empty() {
            return None;
        }
        if plugins.is_empty() {
            return None;
        }
        let refusals: Vec<String> = plugins
            .iter()
            .filter_map(|p| crate::compat::check_compatibility(name, modes, p).err())
            .collect();
        if refusals.len() < plugins.len() {
            // At least one plugin passed (its refusal is absent): ANY one
            // satisfiable venue loads the strategy — a venue the strategy
            // cannot serve must not block the venues it can.
            return None;
        }
        // Every plugin refused: the diagnostic names each mismatch. ONE plugin
        // → the bare historical message, byte-identical; several → prefixed
        // and joined so the full mismatch surface is visible.
        if plugins.len() == 1 {
            return refusals.into_iter().next();
        }
        Some(format!(
            "incompatible modes: strategy '{name}' is not served by any active plugin — {}",
            refusals.join(" | ")
        ))
    }

    /// The handshake verdict for a strategy already in the dispatch, by name.
    pub(crate) fn compatibility_refusal(&self, name: &str) -> Option<String> {
        match self.strategy_declarations.get(name) {
            Some(modes) => Self::modes_refusal(&self.plugin_modes, name, modes),
            None => None,
        }
    }

    /// Inject every active plugin's declaration snapshot (server assembly,
    /// BEFORE any strategy is loaded or enabled, so all three §8.2 handshake
    /// sites judge against the same view). Empty leaves the handshake inert
    /// (backtester, tests).
    pub fn set_plugin_modes(&mut self, modes: Vec<crate::compat::PluginModes>) {
        self.plugin_modes = modes;
    }

    /// Test-only: record a declaration for a strategy the loader would have
    /// registered (the test adapters carry no C ABI declaration of their
    /// own). Same map the real load path fills.
    #[cfg(test)]
    pub(crate) fn set_strategy_declarations_for_test(
        &mut self,
        name: &str,
        modes: Vec<blitzkrieg_strategy_api::StrategyMode>,
    ) {
        self.strategy_declarations.insert(name.to_string(), modes);
    }

    /// The enable path with the handshake. Returns `(found, applied, reason)`:
    /// `found` says the name exists in the dispatch, `applied` says the toggle
    /// took effect, and `reason` carries the §8.2 diagnostic when the
    /// handshake refused an enable. Disabling is never gated — standing down
    /// is always allowed.
    pub fn set_strategy_enabled_checked(
        &mut self,
        name: &str,
        enabled: bool,
    ) -> (bool, bool, Option<String>) {
        let found = self.strategy_names().iter().any(|n| n == name);
        if enabled
            && found
            && let Some(reason) = self.compatibility_refusal(name)
        {
            return (true, false, Some(reason));
        }
        let applied = self.set_strategy_enabled(name, enabled);
        (found, applied, None)
    }

    /// E27 (§8.3): the `strategy.list` view for one strategy — the declared
    /// modes as the §2.3 wire objects (`null` = undeclared), the compatible
    /// flag and the refusal reason when incompatible. Declarations describe
    /// live dispatch members only (recorded at load, cleared at unload).
    pub fn strategy_compat_view(&self, name: &str) -> (serde_json::Value, bool, Option<String>) {
        match self.strategy_declarations.get(name) {
            None => (serde_json::Value::Null, true, None),
            Some(modes) => {
                let wire: Vec<serde_json::Value> = modes
                    .iter()
                    .map(blitzkrieg_strategy_api::modes::mode_wire_json)
                    .collect();
                let refusal = Self::modes_refusal(&self.plugin_modes, name, modes);
                (serde_json::Value::Array(wire), refusal.is_none(), refusal)
            }
        }
    }

    /// Read whether automatic regime-based strategy routing is enabled for one
    /// account (persisted in SQLite `account_settings` via `StoreApi` under key
    /// `strategy.auto_route`). When SQLite is attached, absence defaults to
    /// `true` so new/unconfigured accounts automatically route suitable
    /// strategies unless explicitly disabled (`false`); when no DB is attached
    /// (in-memory tests), falls back to the guard flag.
    pub fn account_auto_route_enabled(&self, account_id: Option<&str>) -> bool {
        let acct = account_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.accounts.active_id().as_str());
        if let Some(db) = self.account_risk_db.as_ref() {
            if let Ok(all) = db.load_settings() {
                return all
                    .get(acct)
                    .and_then(|m| m.get(AUTO_ROUTE_SETTING))
                    .map(|v| {
                        matches!(
                            v.trim().to_ascii_lowercase().as_str(),
                            "1" | "true" | "on" | "yes"
                        )
                    })
                    .unwrap_or(true);
            }
            return self.spot_panic_guard.auto_route_enabled();
        }
        self.spot_panic_guard.auto_route_enabled()
    }

    /// Persist per-account automatic strategy routing (`account_settings` key
    /// `strategy.auto_route`) through `StoreApi` and keep the guard's summary
    /// flag aligned.
    pub fn set_account_auto_route(
        &mut self,
        account_id: Option<&str>,
        enabled: bool,
    ) -> CoreResult<(String, bool)> {
        let target = account_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.accounts.active_id().as_str())
            .to_string();
        let acct_id = crate::account::AccountId::from(target.as_str());
        self.accounts.require(&acct_id)?;
        if let Some(store) = self.store.as_deref() {
            let scope = crate::store::AccountScope::new(&acct_id);
            match store.put_setting(
                scope,
                AUTO_ROUTE_SETTING,
                Some(if enabled { "true" } else { "false" }),
            ) {
                Ok(crate::store::WriteOutcome::Persisted) => {}
                Ok(crate::store::WriteOutcome::MemoryOnly { reason }) => {
                    return Err(CoreError::new(
                        CoreErrorCode::Internal,
                        format!("strategy.auto_route.set: 存储拒绝落盘（{reason:?}）"),
                    ));
                }
                Err(e) => {
                    return Err(CoreError::new(
                        CoreErrorCode::Internal,
                        format!("strategy.auto_route.set: SQLite 落盘失败（{}）", e.message),
                    ));
                }
            }
            let any_on = self
                .accounts
                .account_list()
                .into_iter()
                .any(|a| self.account_auto_route_enabled(Some(a.id.as_str())));
            self.spot_panic_guard.set_auto_route(any_on);
        } else if self.account_risk_db.is_some() {
            return Err(CoreError::new(
                CoreErrorCode::Internal,
                "strategy.auto_route.set: StoreApi 未挂载，拒绝绕过持久化".to_string(),
            ));
        } else {
            self.spot_panic_guard.set_auto_route(enabled);
        }
        Ok((target, enabled))
    }

    /// Actively enable/disable regime-managed strategies according to the
    /// current Market Regime (SpotPanicGuard) and Shadow Evolution 2.0 `+EV`
    /// telemetry.
    ///
    /// Safety guarantees:
    /// - Only touches strategies inside `spot_panic_guard.managed_strategies()`
    ///   that are actually installed and venue-compatible; unrelated strategies
    ///   (arbitrage, operator custom labs, test fixtures) are left untouched.
    /// - When disabling a strategy that currently holds an open position,
    ///   `set_account_strategies_persisting` demotes it to EXITS-ONLY so
    ///   stop-loss and closing exits continue uninterrupted.
    /// - Never runs in backtest/replay mode (`self.replay_sched()`).
    pub fn apply_auto_strategy_routing(&mut self, actor: &str, now_ms: i64) -> AutoRouteSyncReport {
        self.apply_auto_strategy_routing_for(None, actor, now_ms)
    }

    /// Read-only preview of the exact target strategy list that Smart Routing
    /// would activate right now (single source of truth shared between
    /// `strategy.auto_route.status` UI display and `apply_auto_strategy_routing_for`).
    pub fn preview_auto_route_targets(&mut self, now_ms: i64) -> Vec<String> {
        self.compute_auto_route_preview(now_ms).target_strategies
    }

    /// Read-only preview of both active target strategies and the strategies
    /// suppressed by risk/EV/lifecycle filters for operator diagnostics.
    pub fn preview_auto_route(&mut self, now_ms: i64) -> AutoRoutePreview {
        self.compute_auto_route_preview(now_ms)
    }

    fn compute_auto_route_preview(&mut self, now_ms: i64) -> AutoRoutePreview {
        let all_installed: Vec<String> = self.strategy_names();
        let installed: std::collections::HashSet<String> = all_installed.iter().cloned().collect();
        let is_market_making = |name: &str| {
            crate::risk::bulkhead::StrategyCategory::classify(name)
                == crate::risk::bulkhead::StrategyCategory::MarketMaking
        };

        // Base target set from current Regime, filtered to installed + compatible.
        // When an instantaneous >=50% liquidity cliff puts routing into its 10s
        // sleep window, hold the entire managed pool flat until liquidity stabilizes.
        let cliff_sleeping = self
            .spot_panic_guard
            .is_liquidity_cliff_sleeping(now_ms)
            .is_some();
        let base_pool: Vec<String> = self
            .spot_panic_guard
            .smart_route_target_pool(now_ms)
            .into_iter()
            .filter(|s| {
                installed.contains(*s)
                    && self.compatibility_refusal(s).is_none()
                    && !is_market_making(s)
            })
            .map(|s| s.to_string())
            .collect();
        let mut filtered_strategies: Vec<AutoRouteFilteredStrategy> = Vec::new();
        let mut target: Vec<String> = if cliff_sleeping {
            for strat in &base_pool {
                filtered_strategies.push(AutoRouteFilteredStrategy {
                    strategy: strat.clone(),
                    reason: "liquidity_cliff".to_string(),
                    detail: "liquidity_cliff_sleep".to_string(),
                });
            }
            Vec::new()
        } else {
            base_pool
        };

        // Dynamic `mined_*` auto-routing: any installed, venue-compatible,
        // non-MarketMaking `mined_*` Lua package (excluding empirically pruned
        // `mined_mid_spot_accel`) joins the active Normal/Elevated target pool
        // automatically (entering Probation at 0.25x via `lifecycle_registry`
        // and still subject to the graveyard & toxic-pause filters below).
        let is_unsure = self.spot_panic_guard.is_unsure();
        if !is_unsure && !cliff_sleeping && !self.spot_panic_guard.is_panic() {
            for strat in &all_installed {
                if crate::lifecycle_gate::is_mined_strategy(strat)
                    && strat != "mined_mid_spot_accel"
                    && !is_market_making(strat)
                    && self.compatibility_refusal(strat).is_none()
                    && !target.iter().any(|t| t == strat)
                {
                    target.push(strat.clone());
                }
            }
        }

        // Statistical +EV promotion (24h window):
        // - Prefers `is_baseline` shadow evolution variants when Shadow Evolution
        //   is enabled and has active samples; automatically falls back to live
        //   verified closed trades (SQLite `trade_log` / in-memory closed book)
        //   so low-spec VPS hosts with `shadow_engine=false` retain +EV promotion.
        // - Uses payoff-aware expectancy confidence (`pf >= 1.25`, `pnl > 0`, and
        //   either 90% one-sided mean-PnL LCB > 0 from trade variance or `pf >= 1.35`
        //   from shadow aggregates) instead of a payoff-blind win-rate floor that
        //   would block profitable <55% WR long-gamma strategies.
        // - Negative-EV strategy retirement/blocking is owned exclusively by the
        //   Strategy Graveyard (`lifecycle_registry`), so Auto-Route never applies
        //   a duplicate 24h `-EV` demotion filter.
        let mut all_filtered_out = false;
        if !is_unsure && !cliff_sleeping {
            const ROUTING_EV_WINDOW_SECS: i64 = 86_400;
            let variants = self.shadow_evolution_variants_window(ROUTING_EV_WINDOW_SECS, now_ms);
            let eligible_pool: std::collections::HashSet<&str> = self
                .spot_panic_guard
                .smart_route_target_pool(now_ms)
                .into_iter()
                .collect();
            // `(samples, pf, total_pnl_usd, expectancy_lcb_positive)`
            let mut baseline_by_strategy: std::collections::HashMap<
                String,
                (u32, rust_decimal::Decimal, rust_decimal::Decimal, bool),
            > = std::collections::HashMap::new();
            for v in variants
                .iter()
                .filter(|v| v.is_baseline && v.sample_count > 0)
            {
                let ev_confident = v.total_pnl_usd > rust_decimal::Decimal::ZERO
                    && v.profit_factor >= rust_decimal_macros::dec!(1.35);
                baseline_by_strategy.insert(
                    v.strategy.clone(),
                    (
                        v.sample_count,
                        v.profit_factor,
                        v.total_pnl_usd,
                        ev_confident,
                    ),
                );
            }
            // Fallback to live verified trades over trailing 24h whenever shadow
            // baseline has no data for a strategy (e.g. LowSpec VPS or shadow off).
            let cutoff_ms = now_ms.saturating_sub(ROUTING_EV_WINDOW_SECS * 1_000);
            let live_trades: Vec<crate::trade::TradeRecord> = if let Some(log) =
                self.trade_log.as_ref()
            {
                use crate::contracts::trades::TradeRead;
                std::num::NonZeroU32::new(1_000)
                    .and_then(|lim| {
                        log.load_trades(crate::contracts::trades::TradeScope::AllAccounts, 0, lim)
                            .ok()
                    })
                    .unwrap_or_default()
            } else {
                self.positions
                    .closed_positions()
                    .iter()
                    .map(crate::trade::TradeRecord::from_closed)
                    .collect()
            };
            let mut live_pnls: std::collections::HashMap<String, Vec<f64>> =
                std::collections::HashMap::new();
            for tr in live_trades {
                if tr.exit_time < cutoff_ms
                    || tr.source.eq_ignore_ascii_case("fallback")
                    || tr.price_source.eq_ignore_ascii_case("fallback")
                {
                    continue;
                }
                if let Some(pnl_f) = rust_decimal::prelude::ToPrimitive::to_f64(&tr.net_pnl_usd)
                    && pnl_f.is_finite()
                {
                    live_pnls.entry(tr.strategy).or_default().push(pnl_f);
                }
            }
            for (strat, pnls) in live_pnls {
                if baseline_by_strategy.contains_key(&strat) || pnls.is_empty() {
                    continue;
                }
                let n = pnls.len() as u32;
                let n_f = f64::from(n);
                let total: f64 = pnls.iter().sum();
                let gross_win: f64 = pnls.iter().copied().filter(|&x| x > 0.0).sum();
                let gross_loss: f64 = pnls
                    .iter()
                    .copied()
                    .filter(|&x| x < 0.0)
                    .map(f64::abs)
                    .sum();
                let pf_f = if gross_loss > 1e-9 {
                    (gross_win / gross_loss).min(999.0)
                } else if gross_win > 0.0 {
                    999.0
                } else {
                    0.0
                };
                let mean = total / n_f;
                let var = if n > 1 {
                    pnls.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n_f - 1.0)
                } else {
                    0.0
                };
                let se = (var / n_f).sqrt();
                // 90% one-sided positive expectancy lower confidence bound (`z = 1.2816`).
                let ev_lcb_pos = mean - 1.2816 * se > 0.0;
                let pf_dec = rust_decimal::prelude::FromPrimitive::from_f64(pf_f)
                    .unwrap_or(rust_decimal::Decimal::ZERO);
                let pnl_dec = rust_decimal::prelude::FromPrimitive::from_f64(total)
                    .unwrap_or(rust_decimal::Decimal::ZERO);
                baseline_by_strategy.insert(strat, (n, pf_dec, pnl_dec, ev_lcb_pos));
            }
            let in_panic = self.spot_panic_guard.is_panic();
            for (strat, &(samples, pf, pnl, ev_confident)) in &baseline_by_strategy {
                let regime_allowed = if in_panic {
                    self.spot_panic_guard.is_strategy_exempt(strat)
                        || eligible_pool.contains(strat.as_str())
                } else {
                    !strat.starts_with("panic_") || eligible_pool.contains(strat.as_str())
                };
                if samples >= 20
                    && pnl > rust_decimal::Decimal::ZERO
                    && pf >= rust_decimal_macros::dec!(1.25)
                    && ev_confident
                    && regime_allowed
                    && !is_market_making(strat)
                    && installed.contains(strat)
                    && self.compatibility_refusal(strat).is_none()
                    && !target.iter().any(|t| t == strat)
                {
                    target.push(strat.clone());
                }
            }
            if !target.is_empty() {
                let pre_count = target.len();
                let mut filtered: Vec<String> = Vec::with_capacity(target.len());
                for strat in &target {
                    if self.lifecycle_registry.is_blocked_by_graveyard(strat) {
                        filtered_strategies.push(AutoRouteFilteredStrategy {
                            strategy: strat.clone(),
                            reason: "lifecycle_retired".to_string(),
                            detail: "retired_in_lifecycle_graveyard".to_string(),
                        });
                        continue;
                    }
                    if let Some(&until) = self.toxic_paused_until_ms.get(strat.as_str())
                        && now_ms < until
                    {
                        let rem_secs = (until - now_ms + 999) / 1_000;
                        filtered_strategies.push(AutoRouteFilteredStrategy {
                            strategy: strat.clone(),
                            reason: "toxic_paused".to_string(),
                            detail: format!("remaining={rem_secs}s"),
                        });
                        continue;
                    }
                    filtered.push(strat.clone());
                }
                if filtered.is_empty() && pre_count > 0 {
                    all_filtered_out = true;
                }
                target = filtered;
            }
        }
        AutoRoutePreview {
            target_strategies: target,
            filtered_strategies,
            all_filtered_out,
            all_installed,
        }
    }

    pub fn apply_auto_strategy_routing_for(
        &mut self,
        only_account: Option<&str>,
        actor: &str,
        now_ms: i64,
    ) -> AutoRouteSyncReport {
        let regime = self.spot_panic_guard.regime_wire_name().to_string();
        if self.account_risk_db.is_none() && !self.spot_panic_guard.auto_route_enabled() {
            return AutoRouteSyncReport {
                regime,
                applied: false,
                target_strategies: Vec::new(),
                enabled: Vec::new(),
                disabled: Vec::new(),
                kept_exits_only: Vec::new(),
            };
        }

        // Dedicated mode-owned strategies:
        // - `cross_venue_arb` (Arbitrage mode) is always exempt from ordinary auto-routing.
        // - MarketMaking strategies (`passive_market_maker`, `slow_mm*`, etc.) are owned
        //   by Market-Making mode: ordinary auto-routing NEVER adds them to `target`.
        //   While Phase 0 shadow is active (`!mm_live_allowed`), auto-routing actively
        //   disables any leaked MarketMaking strategy on accounts; once live entries
        //   are explicitly unlocked in Market-Making mode (`mm_live_allowed`), ordinary
        //   auto-routing leaves MarketMaking strategies untouched.
        const AUTO_ROUTE_EXEMPT: &[&str] = &["cross_venue_arb"];
        let mm_live_allowed = self.slow_mm.live_entries_allowed();
        let is_market_making = |name: &str| {
            crate::risk::bulkhead::StrategyCategory::classify(name)
                == crate::risk::bulkhead::StrategyCategory::MarketMaking
        };
        let is_exempt = |name: &str| {
            AUTO_ROUTE_EXEMPT.contains(&name) || (mm_live_allowed && is_market_making(name))
        };

        let is_fail_closed = self.spot_panic_guard.is_unsure() || self.spot_panic_guard.is_panic();
        let preview = self.compute_auto_route_preview(now_ms);
        let target = preview.target_strategies;
        let all_filtered_out = preview.all_filtered_out;
        let all_installed = preview.all_installed;

        if target.is_empty() && !is_fail_closed && !all_filtered_out {
            return AutoRouteSyncReport {
                regime,
                applied: false,
                target_strategies: Vec::new(),
                enabled: Vec::new(),
                disabled: Vec::new(),
                kept_exits_only: Vec::new(),
            };
        }

        let target_set: std::collections::HashSet<&str> =
            target.iter().map(|s| s.as_str()).collect();
        let reason = format!("auto_route({regime})");

        // 1. Sync ONLY accounts whose per-account `strategy.auto_route` setting
        // in SQLite (`StoreApi`) is explicitly enabled. Accounts with auto_route
        // off or unset are NEVER overwritten.
        let mut kept_exits_only = Vec::new();
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        if self.account_risk_db.is_some() {
            let only_trimmed = only_account.map(str::trim).filter(|s| !s.is_empty());
            let active_accounts: Vec<(crate::account::AccountId, Vec<String>)> = self
                .accounts
                .account_list()
                .into_iter()
                .filter(|a| matches!(a.status, crate::account::AccountStatus::Active))
                .filter(|a| only_trimmed.is_none_or(|t| a.id.as_str() == t))
                .filter(|a| self.account_auto_route_enabled(Some(a.id.as_str())))
                .map(|a| (a.id.clone(), a.strategies.clone()))
                .collect();
            if active_accounts.is_empty() {
                return AutoRouteSyncReport {
                    regime,
                    applied: false,
                    target_strategies: target,
                    enabled,
                    disabled,
                    kept_exits_only,
                };
            }
            for (acct_id, current) in active_accounts {
                let mut next: Vec<String> = current
                    .iter()
                    .filter(|s| is_exempt(s.as_str()))
                    .cloned()
                    .collect();
                for s in &target {
                    if !next.iter().any(|x| x == s) {
                        next.push(s.clone());
                    }
                }
                if next != current {
                    for s in &next {
                        if !current.contains(s) && !enabled.contains(s) {
                            enabled.push(s.clone());
                        }
                    }
                    for s in &current {
                        if !next.contains(s) && !disabled.contains(s) {
                            disabled.push(s.clone());
                        }
                    }
                    match self
                        .set_account_strategies_persisting(&acct_id, next, actor, &reason, now_ms)
                    {
                        Ok(kept) => {
                            for k in kept {
                                if !kept_exits_only.contains(&k) {
                                    kept_exits_only.push(k);
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                account = %acct_id,
                                error = %e,
                                "auto strategy routing failed to update account strategies"
                            );
                        }
                    }
                }
            }
            return AutoRouteSyncReport {
                regime,
                applied: true,
                target_strategies: target,
                enabled,
                disabled,
                kept_exits_only,
            };
        }

        // 2. Fallback for DB-less in-memory unit tests: sync engine toggles.
        let before_enabled: std::collections::HashSet<String> =
            self.enabled_strategy_names().into_iter().collect();
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        for name in &all_installed {
            if is_exempt(name.as_str()) {
                continue;
            }
            let want = target_set.contains(name.as_str());
            let was = before_enabled.contains(name);
            if want != was && self.set_strategy_enabled(name, want) {
                if want {
                    enabled.push(name.clone());
                } else {
                    disabled.push(name.clone());
                }
            }
        }

        if !enabled.is_empty() || !disabled.is_empty() || !kept_exits_only.is_empty() {
            tracing::info!(
                target: "risk",
                actor = %actor,
                regime = %regime,
                target = ?target,
                enabled = ?enabled,
                disabled = ?disabled,
                exits_only = ?kept_exits_only,
                "auto strategy routing applied to engine & accounts"
            );
        }

        AutoRouteSyncReport {
            regime,
            applied: true,
            target_strategies: target,
            enabled,
            disabled,
            kept_exits_only,
        }
    }
}

/// Summary of an automatic regime-based strategy routing pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRouteSyncReport {
    pub regime: String,
    pub applied: bool,
    pub target_strategies: Vec<String>,
    pub enabled: Vec<String>,
    pub disabled: Vec<String>,
    pub kept_exits_only: Vec<String>,
}

/// Diagnostic record for one regime-eligible strategy filtered out by Smart Routing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRouteFilteredStrategy {
    pub strategy: String,
    pub reason: String,
    pub detail: String,
}

/// Read-only Smart Routing preview including both selected targets and suppressed strategies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoRoutePreview {
    pub target_strategies: Vec<String>,
    pub filtered_strategies: Vec<AutoRouteFilteredStrategy>,
    pub all_filtered_out: bool,
    pub all_installed: Vec<String>,
}

#[cfg(test)]
pub(crate) fn wilson_lower_bound_90(
    win_rate: rust_decimal::Decimal,
    samples: u32,
) -> rust_decimal::Decimal {
    use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
    if samples == 0 {
        return rust_decimal::Decimal::ZERO;
    }
    let p = win_rate.to_f64().unwrap_or(0.0).clamp(0.0, 1.0);
    let n = f64::from(samples);
    let z = 1.645_f64;
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = p + z2 / (2.0 * n);
    let margin = z * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).sqrt();
    let lcb = ((center - margin) / denom).clamp(0.0, 1.0);
    rust_decimal::Decimal::from_f64(lcb).unwrap_or(rust_decimal::Decimal::ZERO)
}

#[cfg(test)]
mod auto_route_tests {
    use super::*;
    use crate::service::CoreConfig;
    use crate::strategies::{EngineStrategy, StrategyCtx};
    use rust_decimal_macros::dec;
    use strategy_logic::{OrderbookSnapshot, TradeSignal};

    struct DummyStrategy {
        name: &'static str,
    }

    impl EngineStrategy for DummyStrategy {
        fn name(&self) -> &str {
            self.name
        }
        fn on_book(&mut self, _token_id: &str, _snap: &OrderbookSnapshot, _now_ms: i64) {}
        fn on_round(&mut self, _slot: i64, _time_left_sec: i64, _now_ms: i64) {}
        fn find_candidates(&mut self, _ctx: &StrategyCtx<'_>) -> Vec<TradeSignal> {
            Vec::new()
        }
    }

    #[test]
    fn auto_route_enables_and_disables_strategies_across_regime_transitions() {
        let cfg = CoreConfig {
            dry_seed_balance: dec!(1000),
            engine_enabled: true,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        cfg.install_engine(&mut core).expect("engine install");
        {
            let engine = core.engine.as_mut().expect("engine installed");
            for name in [
                "ask_exhaustion_5m_maker",
                "elevated_vol_breakout_maker",
                "vol_squeeze_5m_maker",
                "obi_pressure_5m_maker",
                "mid_snapback_5m_maker",
                "beta_diverge_5m_maker",
                "mined_mid_spot_accel",
                "mined_custom_test_maker",
                "reversion_fade_5m_maker",
                "elevated_mom_5m_maker",
                "pair_tight_5m_maker",
                "panic_dual_5m_maker",
                "panic_crush_5m_maker",
                "twap_sniper",
                "cross_venue_arb",
            ] {
                engine
                    .register_user_strategy(Box::new(DummyStrategy { name }), "test".to_string())
                    .expect("register strategy");
            }
            engine.set_strategy_enabled("twap_sniper", true);
            engine.set_strategy_enabled("cross_venue_arb", true);
            engine.set_strategy_enabled("reversion_fade_5m_maker", true);
            engine.set_strategy_enabled("panic_dual_5m_maker", true);
            engine.set_strategy_enabled("panic_crush_5m_maker", true);
        }

        let t0 = 1_700_000_000_000i64;
        // Normal regime: enables verified +EV Maker survivors + dynamically routed mined_*,
        // disables pruned losers & twap_sniper, and leaves cross_venue_arb untouched.
        let r1 = core.apply_auto_strategy_routing("test", t0);
        assert!(r1.applied);
        assert_eq!(r1.regime, "normal_confidence");
        let en1 = core.enabled_strategy_names();
        assert!(en1.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(en1.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(en1.contains(&"vol_squeeze_5m_maker".to_string()));
        assert!(en1.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(en1.contains(&"mined_custom_test_maker".to_string()));
        assert!(!en1.contains(&"mid_snapback_5m_maker".to_string()));
        assert!(!en1.contains(&"beta_diverge_5m_maker".to_string()));
        assert!(!en1.contains(&"mined_mid_spot_accel".to_string()));
        assert!(!en1.contains(&"reversion_fade_5m_maker".to_string()));
        assert!(!en1.contains(&"pair_tight_5m_maker".to_string()));
        assert!(!en1.contains(&"elevated_mom_5m_maker".to_string()));
        assert!(!en1.contains(&"panic_dual_5m_maker".to_string()));
        assert!(!en1.contains(&"panic_crush_5m_maker".to_string()));
        assert!(!en1.contains(&"twap_sniper".to_string()));
        assert!(en1.contains(&"cross_venue_arb".to_string()));

        // Trigger Extreme_Panic (-2.5% BTC drop in 1m) and advance tick -> fail-closed empty pool!
        core.spot_panic_guard.on_spot("BTC", dec!(60000), t0);
        core.spot_panic_guard
            .on_spot("BTC", dec!(58500), t0 + 1_000);
        core.tick(t0 + 1_000).expect("tick");
        let en2 = core.enabled_strategy_names();
        assert!(!en2.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(!en2.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(!en2.contains(&"vol_squeeze_5m_maker".to_string()));
        assert!(!en2.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(!en2.contains(&"mined_custom_test_maker".to_string()));
        assert!(!en2.contains(&"panic_dual_5m_maker".to_string()));
        assert!(!en2.contains(&"pair_tight_5m_maker".to_string()));
        assert!(!en2.contains(&"twap_sniper".to_string()));
        assert!(en2.contains(&"cross_venue_arb".to_string()));

        // At +1800s (30m), feed a fresh flat spot tick so the anchor feed is live:
        // Panic steps down to Elevated while the -2.5% 1h drawdown is still inside the 1h window.
        core.spot_panic_guard
            .on_spot("BTC", dec!(58500), t0 + 1_802_000);
        core.tick(t0 + 1_802_000).expect("tick");
        assert_eq!(
            core.spot_panic_guard.regime_wire_name(),
            "low_liquidity",
            "should hold Elevated while 1h drawdown remains >= 2%"
        );
        let en_elev = core.enabled_strategy_names();
        assert!(en_elev.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(en_elev.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(en_elev.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(en_elev.contains(&"mined_custom_test_maker".to_string()));
        assert!(!en_elev.contains(&"vol_squeeze_5m_maker".to_string()));

        // Once the 1h window cools (>3600s), feed a fresh flat spot tick and tick -> recovers back to Normal!
        core.spot_panic_guard
            .on_spot("BTC", dec!(58500), t0 + 3_662_000);
        core.tick(t0 + 3_662_000).expect("tick");
        let en3 = core.enabled_strategy_names();
        assert!(en3.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(en3.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(en3.contains(&"vol_squeeze_5m_maker".to_string()));
        assert!(en3.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(en3.contains(&"mined_custom_test_maker".to_string()));
        assert!(!en3.contains(&"reversion_fade_5m_maker".to_string()));
        assert!(!en3.contains(&"panic_dual_5m_maker".to_string()));
        assert!(!en3.contains(&"twap_sniper".to_string()));
        assert!(en3.contains(&"cross_venue_arb".to_string()));

        // Stale anchor spot (>60s silence) -> enters Unsure and disables all non-exempt strategies fail-closed!
        core.tick(t0 + 3_730_000).expect("tick stale -> unsure");
        assert_eq!(core.spot_panic_guard.regime_wire_name(), "unsure");
        let en4 = core.enabled_strategy_names();
        assert!(!en4.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(!en4.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(!en4.contains(&"vol_squeeze_5m_maker".to_string()));
        assert!(!en4.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(!en4.contains(&"mined_custom_test_maker".to_string()));
        assert!(en4.contains(&"cross_venue_arb".to_string()));
    }

    #[test]
    fn preview_auto_route_targets_matches_applied_targets_across_regimes() {
        let cfg = CoreConfig {
            dry_seed_balance: dec!(1000),
            engine_enabled: true,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        cfg.install_engine(&mut core).expect("engine install");
        {
            let engine = core.engine.as_mut().expect("engine installed");
            for name in [
                "ask_exhaustion_5m_maker",
                "elevated_vol_breakout_maker",
                "vol_squeeze_5m_maker",
                "obi_pressure_5m_maker",
                "mid_snapback_5m_maker",
                "beta_diverge_5m_maker",
                "mined_mid_spot_accel",
                "mined_custom_test_maker",
                "trend_pullback_5m_maker",
                "late_drift_5m_maker",
                "elevated_agree_5m_maker",
                "elevated_dual_5m_maker",
                "elevated_snr_5m_maker",
                "elevated_mom_5m_maker",
                "reversion_fade_5m_maker",
                "btc_lead_lag_5m_taker",
                "pair_tight_5m_maker",
                "passive_market_maker",
                "unmanaged_custom_lab",
            ] {
                engine
                    .register_user_strategy(Box::new(DummyStrategy { name }), "test".to_string())
                    .expect("register strategy");
            }
        }

        let t0 = 1_700_000_000_000i64;
        let preview_normal = core.preview_auto_route_targets(t0);
        let applied_normal = core.apply_auto_strategy_routing("test", t0);
        assert_eq!(preview_normal, applied_normal.target_strategies);
        assert!(preview_normal.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(preview_normal.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(preview_normal.contains(&"vol_squeeze_5m_maker".to_string()));
        assert!(preview_normal.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(preview_normal.contains(&"mined_custom_test_maker".to_string()));
        assert!(!preview_normal.contains(&"mid_snapback_5m_maker".to_string()));
        assert!(!preview_normal.contains(&"beta_diverge_5m_maker".to_string()));
        assert!(!preview_normal.contains(&"mined_mid_spot_accel".to_string()));
        assert!(!preview_normal.contains(&"reversion_fade_5m_maker".to_string()));
        assert!(!preview_normal.contains(&"pair_tight_5m_maker".to_string()));
        assert!(!preview_normal.contains(&"passive_market_maker".to_string()));
        assert!(!preview_normal.contains(&"unmanaged_custom_lab".to_string()));
        assert!(!preview_normal.contains(&"trend_pullback_5m_maker".to_string()));
        assert!(!preview_normal.contains(&"late_drift_5m_maker".to_string()));
        assert!(!preview_normal.contains(&"btc_lead_lag_5m_taker".to_string()));

        // Elevated regime (+1.2% 1m surge): preview must still match applied targets.
        core.spot_panic_guard.on_spot("BTC", dec!(60000), t0);
        core.spot_panic_guard
            .on_spot("BTC", dec!(60720), t0 + 5_000);
        assert_eq!(core.spot_panic_guard.regime_wire_name(), "low_liquidity");
        let preview_elev = core.preview_auto_route_targets(t0 + 5_000);
        let applied_elev = core.apply_auto_strategy_routing("test", t0 + 5_000);
        assert_eq!(preview_elev, applied_elev.target_strategies);
        assert!(preview_elev.contains(&"ask_exhaustion_5m_maker".to_string()));
        assert!(preview_elev.contains(&"elevated_vol_breakout_maker".to_string()));
        assert!(preview_elev.contains(&"obi_pressure_5m_maker".to_string()));
        assert!(preview_elev.contains(&"mined_custom_test_maker".to_string()));
        assert!(!preview_elev.contains(&"vol_squeeze_5m_maker".to_string()));
        assert!(!preview_elev.contains(&"passive_market_maker".to_string()));
        assert!(!preview_elev.contains(&"elevated_dual_5m_maker".to_string()));
        assert!(!preview_elev.contains(&"elevated_snr_5m_maker".to_string()));
        assert!(!preview_elev.contains(&"reversion_fade_5m_maker".to_string()));
        assert!(!preview_elev.contains(&"elevated_mom_5m_maker".to_string()));
    }

    #[test]
    fn wilson_lower_bound_filters_small_sample_noise() {
        // 5/5 (100% WR on tiny sample) has LCB ~0.65; 4/5 (80% WR) has LCB ~0.43 < 0.55.
        assert!(wilson_lower_bound_90(dec!(0.80), 5) < dec!(0.55));
        // 18/20 (90% WR on 20 trades) has LCB > 0.72 >= 0.55.
        assert!(wilson_lower_bound_90(dec!(0.90), 20) > dec!(0.70));
        assert_eq!(wilson_lower_bound_90(dec!(0.90), 0), dec!(0));
    }

    #[test]
    fn rebuild_account_scopes_resyncs_holder_stop_overrides_after_drop_and_reload() {
        use crate::exit_policy::BookView;
        use crate::model::{AccountId, ExitReason, SignalDirection};
        use crate::position::OpenParams;

        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let strategies_root = manifest_dir.join("../../user_layer/strategies_lua");
        let normal_dir = strategies_root.join("ask_exhaustion_5m_maker");
        let alt_dir = strategies_root.join("obi_pressure_5m_maker");
        assert!(
            normal_dir.is_dir() && alt_dir.is_dir(),
            "expected strategy packages under {}",
            strategies_root.display()
        );

        let mut positions = crate::position::PositionConfig::default();
        positions.exit.holder_stop_pct = dec!(40);
        let cfg = CoreConfig {
            dry_seed_balance: dec!(1000),
            engine_enabled: true,
            positions,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        cfg.install_engine(&mut core).expect("engine install");

        let r_norm = core.load_lua_package_inner(&normal_dir, false);
        let r_alt = core.load_lua_package_inner(&alt_dir, false);
        assert!(
            r_norm.contains("registered into the engine dispatch"),
            "normal load failed: {r_norm}"
        );
        assert!(
            r_alt.contains("registered into the engine dispatch"),
            "alt load failed: {r_alt}"
        );

        let default_id = AccountId::from("default");
        // 1. Switch to alt-only: drops `ask_exhaustion_5m_maker` and rewires overrides.
        core.rebuild_account_scopes(&default_id, &["obi_pressure_5m_maker".to_string()], &[]);
        // 2. Recover to `ask_exhaustion_5m_maker`: re-instantiates from disk;
        //    `rebuild_account_scopes` MUST rewire `holder_stop_overrides`.
        core.rebuild_account_scopes(&default_id, &["ask_exhaustion_5m_maker".to_string()], &[]);

        let t0 = 1_796_467_600_000i64;
        let pos = core.positions.open(
            OpenParams {
                strategy: "ask_exhaustion_5m_maker".to_string(),
                asset: "ETH".to_string(),
                direction: SignalDirection::Up,
                token_id: "tok-eth-up".to_string(),
                condition_id: "cond-eth".to_string(),
                account_id: default_id.clone(),
                venue: "polymarket".to_string(),
                partner_token_id: "tok-eth-down".to_string(),
                entry_price: dec!(0.76),
                expires_at_ms: t0 + 180_000,
                was_maker: true,
                target_exit_price: None,
                round_duration_sec: 300,
                round_slot: 5_988_225,
            },
            t0,
        );
        assert!(!pos.id.is_empty());

        let mk_book = |bid: rust_decimal::Decimal, ask: rust_decimal::Decimal, ts: i64| BookView {
            bid_depth: dec!(500),
            ask_depth: dec!(500),
            best_bid: bid,
            best_ask: ask,
            mid_price: (bid + ask) / dec!(2),
            timestamp: ts,
            has_bids: true,
            has_asks: true,
        };

        // First push price up +4% (0.79) for 4 ticks so ratchet/breakeven would arm on a non-holder.
        for i in 1..=4 {
            let ts = t0 + i * 1_000;
            let b = mk_book(dec!(0.79), dec!(0.80), ts);
            let exits = core.positions.check_exits(&|_| Some(b), ts);
            assert!(exits.is_empty(), "holder must not exit at +4%: {exits:?}");
        }

        // Pull back to +1.3% (0.77): a non-holder fires RatchetFloor/BreakevenLock; holder must HOLD.
        let ts_pb = t0 + 10_000;
        let b_pb = mk_book(dec!(0.77), dec!(0.78), ts_pb);
        let exits_pb = core.positions.check_exits(&|_| Some(b_pb), ts_pb);
        assert!(
            exits_pb.is_empty(),
            "holder must not fire RatchetFloor/BreakevenLock on +4%->+1.3% pullback: {exits_pb:?}"
        );

        // Drop to -14.47% (0.65): a non-holder fires 12% StopLoss; holder (explicit 40% stop) must HOLD.
        let ts_dip = t0 + 15_000;
        let b_dip = mk_book(dec!(0.65), dec!(0.66), ts_dip);
        let exits_dip = core.positions.check_exits(&|_| Some(b_dip), ts_dip);
        assert!(
            exits_dip.is_empty(),
            "holder must not fire 12% StopLoss at -14.47% drawdown: {exits_dip:?}"
        );

        // Drop to -40.79% (0.45): breaches explicit 40% holder stop -> MUST fire StopLoss.
        let ts_stop = t0 + 20_000;
        let b_stop = mk_book(dec!(0.45), dec!(0.46), ts_stop);
        let exits_stop = core.positions.check_exits(&|_| Some(b_stop), ts_stop);
        assert_eq!(exits_stop.len(), 1);
        assert_eq!(exits_stop[0].reason, ExitReason::StopLoss);
    }

    #[test]
    fn auto_route_does_not_demote_for_24h_negative_ev_delegating_to_graveyard() {
        use rust_decimal::Decimal;
        let cfg = CoreConfig {
            dry_seed_balance: dec!(1000),
            engine_enabled: true,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        cfg.install_engine(&mut core).expect("engine install");
        {
            let engine = core.engine.as_mut().expect("engine installed");
            for name in ["ask_exhaustion_5m_maker", "obi_pressure_5m_maker"] {
                engine
                    .register_user_strategy(Box::new(DummyStrategy { name }), "test".to_string())
                    .expect("register strategy");
            }
        }
        let t0 = 1_700_000_000_000i64;
        for i in 0..7i64 {
            let pnl = if i < 2 { dec!(1) } else { dec!(-6) };
            core.positions
                .push_closed_for_test(crate::position::ClosedPosition {
                    id: format!("hft-bleed-{i}"),
                    strategy: "obi_pressure_5m_maker".to_string(),
                    asset: "XRP".to_string(),
                    direction: crate::model::SignalDirection::Up,
                    token_id: format!("tok-{i}"),
                    condition_id: format!("cond-{i}"),
                    entry_price: dec!(0.86),
                    exit_price: if pnl > Decimal::ZERO {
                        dec!(0.96)
                    } else {
                        dec!(0.26)
                    },
                    shares: dec!(10),
                    cost_usd: dec!(8.6),
                    was_maker_entry: true,
                    was_maker_exit: false,
                    entry_fee_pct: Decimal::ZERO,
                    exit_fee_pct: Decimal::ZERO,
                    maker_rebate_usd: Decimal::ZERO,
                    pnl_usd: pnl,
                    pnl_pct: Decimal::ZERO,
                    net_pnl_usd: pnl,
                    net_pnl_pct: Decimal::ZERO,
                    high_pnl_pct: Decimal::ZERO,
                    low_pnl_pct: Decimal::ZERO,
                    hold_time_sec: 20,
                    exit_reason: crate::model::ExitReason::StopLoss,
                    entered_at_ms: t0 - 60_000 + i * 1_000,
                    exited_at_ms: t0 - 30_000 + i * 1_000,
                    entry_role: crate::model::OrderRole::Maker,
                    exit_role: crate::model::OrderRole::Taker,
                    dust_shares: Decimal::ZERO,
                    account_id: crate::model::default_account_id(),
                    venue: "polymarket".to_string(),
                    source: "venue".to_string(),
                    original_fallback_price: None,
                    price_source: String::new(),
                });
        }
        let preview = core.preview_auto_route(t0);
        assert!(
            preview
                .target_strategies
                .contains(&"ask_exhaustion_5m_maker".to_string())
        );
        assert!(
            preview
                .target_strategies
                .contains(&"obi_pressure_5m_maker".to_string())
        );
        assert!(preview.filtered_strategies.is_empty());
    }

    #[test]
    fn mined_strategy_auto_admits_to_probation_and_retired_cannot_be_reenabled() {
        let cfg = CoreConfig {
            dry_seed_balance: dec!(1000),
            engine_enabled: true,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        cfg.install_engine(&mut core).expect("engine install");
        {
            let engine = core.engine.as_mut().expect("engine installed");
            engine
                .register_user_strategy(
                    Box::new(DummyStrategy {
                        name: "mined_probe_candidate",
                    }),
                    "test".to_string(),
                )
                .expect("register mined strategy");
        }

        assert!(core.set_strategy_enabled("mined_probe_candidate", true));
        assert_eq!(
            core.lifecycle_registry.state_of("mined_probe_candidate"),
            crate::lifecycle_gate::LifecycleState::Probation
        );
        assert_eq!(
            core.lifecycle_registry
                .active_size_scale("mined_probe_candidate"),
            dec!(0.25)
        );
        assert!(
            core.lifecycle_registry
                .strategies_in_state(crate::lifecycle_gate::LifecycleState::Probation)
                .contains(&"mined_probe_candidate".to_string())
        );

        // Force-retire via tighten-only override and verify re-enabling is refused fail-closed.
        core.lifecycle_registry.set_operator_override(
            "mined_probe_candidate",
            crate::lifecycle_gate::OperatorGateOverride {
                force_retire: true,
                reason: Some("graveyard_test".to_string()),
                ..Default::default()
            },
        );
        core.lifecycle_registry
            .evaluate_and_apply("mined_probe_candidate", &[], 1_700_000_000_000);
        assert_eq!(
            core.lifecycle_registry.state_of("mined_probe_candidate"),
            crate::lifecycle_gate::LifecycleState::Retired
        );
        assert!(core.set_strategy_enabled("mined_probe_candidate", false));
        assert!(
            !core.set_strategy_enabled("mined_probe_candidate", true),
            "retired strategy must not be re-enabled"
        );
    }

    #[test]
    fn preview_auto_route_reports_filtered_reasons_for_retired_and_toxic_without_24h_neg_ev_demotion()
     {
        let cfg = CoreConfig {
            dry_seed_balance: dec!(1000),
            engine_enabled: true,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        cfg.install_engine(&mut core).expect("engine install");
        {
            let engine = core.engine.as_mut().expect("engine installed");
            for name in ["ask_exhaustion_5m_maker", "obi_pressure_5m_maker"] {
                engine
                    .register_user_strategy(Box::new(DummyStrategy { name }), "test".to_string())
                    .expect("register strategy");
            }
        }
        let t0 = 1_700_000_000_000_i64;
        core.lifecycle_registry.set_operator_override(
            "ask_exhaustion_5m_maker",
            crate::lifecycle_gate::OperatorGateOverride {
                force_retire: true,
                reason: Some("test_retired".to_string()),
                ..Default::default()
            },
        );
        core.lifecycle_registry
            .evaluate_and_apply("ask_exhaustion_5m_maker", &[], t0);
        core.toxic_paused_until_ms
            .insert("obi_pressure_5m_maker".to_string(), t0 + 45_000);

        let preview = core.preview_auto_route(t0);
        assert!(preview.target_strategies.is_empty());
        assert!(preview.all_filtered_out);
        assert!(preview.filtered_strategies.iter().any(|f| {
            f.strategy == "ask_exhaustion_5m_maker" && f.reason == "lifecycle_retired"
        }));
        assert!(
            preview
                .filtered_strategies
                .iter()
                .any(|f| { f.strategy == "obi_pressure_5m_maker" && f.reason == "toxic_paused" })
        );

        // Clear retired + toxic states: 24h losing trades alone must NOT trigger
        // negative_ev_demoted in Auto-Route (lifecycle/graveyard owns strategy retirement).
        use rust_decimal::Decimal;
        core.lifecycle_registry.reset_all();
        core.toxic_paused_until_ms.clear();
        for i in 0..8_i64 {
            let pnl = dec!(-4.0);
            core.positions
                .push_closed_for_test(crate::position::ClosedPosition {
                    id: format!("c-diag-{i}"),
                    strategy: "obi_pressure_5m_maker".to_string(),
                    asset: "BTC".to_string(),
                    direction: crate::model::SignalDirection::Up,
                    token_id: format!("tok-d-{i}"),
                    condition_id: format!("cond-d-{i}"),
                    entry_price: dec!(0.50),
                    exit_price: dec!(0.10),
                    shares: dec!(10),
                    cost_usd: dec!(5),
                    was_maker_entry: true,
                    was_maker_exit: false,
                    entry_fee_pct: Decimal::ZERO,
                    exit_fee_pct: Decimal::ZERO,
                    maker_rebate_usd: Decimal::ZERO,
                    pnl_usd: pnl,
                    pnl_pct: Decimal::ZERO,
                    net_pnl_usd: pnl,
                    net_pnl_pct: Decimal::ZERO,
                    high_pnl_pct: Decimal::ZERO,
                    low_pnl_pct: Decimal::ZERO,
                    hold_time_sec: 20,
                    exit_reason: crate::model::ExitReason::StopLoss,
                    entered_at_ms: t0 - 60_000 + i * 1_000,
                    exited_at_ms: t0 - 30_000 + i * 1_000,
                    entry_role: crate::model::OrderRole::Maker,
                    exit_role: crate::model::OrderRole::Taker,
                    dust_shares: Decimal::ZERO,
                    account_id: crate::model::default_account_id(),
                    venue: "polymarket".to_string(),
                    source: "venue".to_string(),
                    original_fallback_price: None,
                    price_source: String::new(),
                });
        }
        let preview2 = core.preview_auto_route(t0);
        assert!(
            preview2
                .target_strategies
                .contains(&"ask_exhaustion_5m_maker".to_string())
        );
        assert!(
            preview2
                .target_strategies
                .contains(&"obi_pressure_5m_maker".to_string())
        );
        assert!(preview2.filtered_strategies.is_empty());
    }
}
