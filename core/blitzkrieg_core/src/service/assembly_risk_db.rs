//! Risk DB overlay: `open_account_risk_db`, `install_risk_db`,
//! `overlay_account_settings_from_db`, and the `account_risk_db_*` queries,
//! plus the cockpit re-derive gate and the budget-ratio conflict warn.
//! Extracted from `assembly.rs` — no logic edits.

use super::*;

impl Core {
    /// Open the per-account risk/exit store (issue #1189) and overlay its
    /// rows onto the working copies. The env-derived rows loaded at boot stay
    /// in place; the store is the stronger source, so its rows win. A missing
    /// file is an empty store (the env fallback stays). Idempotent: a second
    /// open replaces the first store and re-reads it.
    pub fn open_account_risk_db(
        &mut self,
        path: impl Into<std::path::PathBuf>,
    ) -> Result<(), String> {
        // 装配已经打开过库（生产路径，`config.db_path`）→ 不再二次打开：
        // 同一个句柄已经在位，重复 open 只会制造第二个连接。
        if self.account_risk_db.is_some() {
            return Ok(());
        }
        let path_buf = path.into();
        if self.store.is_none() {
            let sqlite = crate::store::SqliteStore::open(&path_buf)
                .map_err(|e| format!("account risk store open failed: {e}"))?;
            let db = sqlite.risk_db().clone();
            self.store = Some(std::sync::Arc::new(sqlite));
            self.install_risk_db(db)?;
            return Ok(());
        }
        let db = crate::risk::account_store::AccountRiskDb::open(path_buf)
            .map_err(|e| format!("account risk store open failed: {e}"))?;
        self.install_risk_db(db)
    }

    /// Seed the embedded canonical deployment baseline once per version on
    /// production server boot, then overlay the freshly seeded rows into memory.
    pub fn apply_canonical_baseline_on_boot(&mut self) {
        if self.replay_sched() {
            return;
        }
        let (Some(store), Some(db)) = (self.store.as_deref(), self.account_risk_db.clone()) else {
            return;
        };
        let default_id = crate::model::default_account_id();
        let existing = match db.load_settings() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    target: "risk",
                    account = %default_id,
                    error = %e,
                    "canonical deployment baseline skipped: failed to read account_settings"
                );
                return;
            }
        };
        match crate::canonical_baseline::seed_canonical_baseline_into_store(
            store,
            existing.get(default_id.as_str()),
            default_id.as_str(),
        ) {
            Ok(true) => {
                tracing::info!(
                    target: "risk",
                    account = %default_id,
                    "seeded canonical deployment baseline into account_settings"
                );
                if let Err(e) = self.overlay_account_settings_from_db(&db) {
                    tracing::warn!(
                        target: "risk",
                        account = %default_id,
                        error = %e,
                        "canonical deployment baseline reload failed"
                    );
                }
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(
                target: "risk",
                account = %default_id,
                error = %e,
                "canonical deployment baseline seed failed — continuing with existing db settings"
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn detach_store_for_test(&mut self) {
        self.store = None;
    }

    /// 把一个已打开的 `AccountRiskDb` 安装进核心：风控行、退出纪律、账户
    /// 设置（策略集合 / 轮次锚点）与进化开关句柄，全部来自同一连接。
    /// 生产装配（`with_account_book`）与测试入口（`open_account_risk_db`）
    /// 共用这一段——overlay 语义只有一份。
    pub(super) fn install_risk_db(
        &mut self,
        db: crate::risk::account_store::AccountRiskDb,
    ) -> Result<(), String> {
        // issue #1199 P1-1: a risk read failure is never silent-grown into an
        // empty map (the boot chain would read that as "use the env global"
        // and keep trading with widened limits). Fail-closed: refuse boot.
        let risks = db.load_risk()?;
        let exits = db.load_exits()?;
        let default_id = crate::model::default_account_id();
        if let Some(row) = risks.get(default_id.as_str()) {
            self.risk.config_mut().systemic.account = row.clone();
            // issue #1199 P1-6: 矩阵 max_daily_drawdown_usd 即日亏熔断预算（risk/limits.rs §4.2：
            // "THE SAME BUDGET … no second daily-loss counter exists"）。库里的行到位后同步进
            // PositionConfig，使日亏熔断器（daily_loss_gate.rs）读到持久化后的真实值；0 = off，
            // 语义与熔断器一致。
            self.config.positions.max_daily_loss_usd = row.max_daily_drawdown_usd.value();
        }
        if let Some(exit) = exits.get(default_id.as_str()) {
            self.config.positions.exit = exit.clone();
        }
        self.risk.config_mut().systemic.accounts.extend(risks);
        self.config.positions.account_exit.extend(exits);
        self.positions.set_config(self.config.positions.clone());
        // 操作者裁决 2026-11-14：轮次锚点的家是数据库，不是 `.env`。库里有行
        // 就以行为准（`.env` 的 `ACCOUNT_*_ROUND_DURATION_SEC` 只是旧部署的
        // 兼容回退）；写入面见 `round_duration.set`。这一层不读 env：env 已由
        // `with_account_book` 先铺好，行覆盖它。
        self.overlay_account_settings_from_db(&db)?;
        // 进化引擎的两个开关也是「库里的行才是真相」：把句柄交给引擎，
        // 运行时翻转直接落 `kernel_meta`，不再写 `.env`。
        self.shadow_evolution.attach_settings_db(db.clone());
        self.account_risk_db = Some(db);
        Ok(())
    }

    /// Overlay the `account_settings` rows onto the in-memory book:
    /// per-account round anchors (and, for the default account, the process
    /// default grid) plus the strategy enablement sets.
    ///
    /// Fail-closed on a value that would change the trading grid into
    /// something no plugin declared or the account did not subscribe to:
    /// the same refusal the env grammar applies, so a stale row can never
    /// arm a grid the operator did not choose. A merely unparseable row is a
    /// warn-and-skip (the env value stands) — one bad cell must not brick a
    /// boot, and it cannot widen anything.
    fn overlay_account_settings_from_db(
        &mut self,
        db: &crate::risk::account_store::AccountRiskDb,
    ) -> Result<(), String> {
        use crate::risk::account_store::{
            MAX_POSITIONS_SETTING, MAX_SHARES_SETTING, MIN_SHARES_SETTING, ROUND_DURATION_SETTING,
            SIZE_PCT_SETTING, STRATEGIES_SETTING, TRADING_WINDOWS_SETTING,
        };
        let settings = db
            .load_settings()
            .map_err(|e| format!("account_settings read failed: {e}"))?;
        let default_id = crate::model::default_account_id();
        for (account_id, keys) in &settings {
            let account_id_owned = account_id.clone();
            let id = blitzkrieg_market_api::AccountId::from(account_id.as_str());
            if let Some(raw) = keys.get("quant.peak_equity_usd")
                && let Ok(peak) = raw.trim().parse::<Decimal>()
                && peak > Decimal::ZERO
            {
                let entry = self
                    .account_peak_equity
                    .entry(account_id_owned.clone())
                    .or_insert(Decimal::ZERO);
                if peak > *entry {
                    *entry = peak;
                }
            }
            if account_id.as_str() == default_id.as_str() {
                if let Some(raw) = keys.get(crate::fair_value::FAIR_VALUE_CALIBRATION_SETTING) {
                    match serde_json::from_str::<crate::fair_value::FairValueCalibrationState>(raw)
                    {
                        Ok(state) => self.fair_value_engine.import_calibration_state(state),
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings fair_value calibration JSON is invalid — starting empty"
                        ),
                    }
                }
                if let Some(raw) = keys.get(crate::lifecycle_gate::LIFECYCLE_PERSISTENCE_SETTING) {
                    match serde_json::from_str::<crate::lifecycle_gate::LifecyclePersistenceState>(
                        raw,
                    ) {
                        Ok(state) => {
                            let raw_archived_len = state.archived.len();
                            let raw_degraded_len = state.degraded_since_ms.len();
                            self.lifecycle_registry.import_persistence_state(state);
                            let purged = self.lifecycle_registry.purge_canonical_auto_retirements();
                            let cleaned = self.lifecycle_registry.export_persistence_state();
                            let shrunk = cleaned.archived.len() < raw_archived_len
                                || cleaned.degraded_since_ms.len() < raw_degraded_len;
                            if purged > 0 || shrunk {
                                tracing::info!(
                                    target: "risk",
                                    purged,
                                    remaining_archived = cleaned.archived.len(),
                                    "lifecycle_graveyard: cleaned legacy canonical auto-retirements and duplicate records on boot"
                                );
                                self.persist_lifecycle_state();
                            }
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings lifecycle graveyard JSON is invalid — starting empty"
                        ),
                    }
                }
                if let Some(raw) = keys.get(crate::sre::REALIZED_SLIPPAGE_SETTING) {
                    match serde_json::from_str::<crate::sre::ExecutionFrictionState>(raw) {
                        Ok(state) => self.realized_slippage.import_state(state),
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings realized slippage JSON is invalid — starting empty"
                        ),
                    }
                }
                if let Some(raw) = keys.get(crate::sre::MAKER_MARKOUT_SETTING) {
                    match serde_json::from_str::<crate::sre::ExecutionFrictionState>(raw) {
                        Ok(state) => self.maker_markout.import_state(state),
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings maker markout JSON is invalid — starting empty"
                        ),
                    }
                }
                if let Some(raw) = keys.get(crate::service::slow_mm_control::SLOW_MM_CONFIG_SETTING)
                {
                    match serde_json::from_str::<crate::slow_mm::SlowMmPersistedConfig>(raw) {
                        Ok(persisted) => {
                            let clean = persisted.sanitized();
                            self.slow_mm = crate::slow_mm::SlowMmShadowManager::from_persisted(
                                clean,
                                now_ms(),
                            );
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings slow_mm config JSON is invalid — keeping boot fallback"
                        ),
                    }
                }
                if let Some(raw) = keys.get(crate::service::hedge_config::HEDGE_CONFIG_SETTING) {
                    match serde_json::from_str::<crate::service::HedgeConfig>(raw) {
                        Ok(cfg) => {
                            self.hedge_regime_guard
                                .set_config(cfg.regime_gate_enabled, cfg.regime_cooldown_sec);
                            self.hedge_config = cfg;
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings hedge config JSON is invalid — keeping boot fallback"
                        ),
                    }
                }
                if let Some(raw) = keys.get(crate::service::extensions::ENABLED_EXTENSIONS_SETTING)
                {
                    match serde_json::from_str::<Vec<String>>(raw) {
                        Ok(list) => {
                            self.persisted_enabled_extensions = list;
                        }
                        Err(e) => tracing::warn!(
                            error = %e,
                            "account_settings enabled extensions JSON is invalid — starting empty"
                        ),
                    }
                }
                self.sync_all_shadow_execution_friction();
            }
            if let Some(raw) = keys.get(TRADING_WINDOWS_SETTING) {
                match serde_json::from_str::<crate::risk::trading_window::AccountTradingWindows>(
                    raw,
                ) {
                    Ok(tw) if tw.validate().is_ok() => {
                        self.config
                            .account_trading_windows
                            .insert(account_id_owned.clone(), tw.clone());
                        if let Some(engine) = self.engine.as_mut() {
                            engine.set_account_trading_windows(&account_id_owned, tw);
                        }
                    }
                    _ => tracing::warn!(
                        account = %account_id,
                        "account_settings risk.trading_windows is invalid JSON or out of bounds — ignored"
                    ),
                }
            }
            if let Some(raw) = keys.get(SIZE_PCT_SETTING) {
                match raw.trim().parse::<Decimal>() {
                    Ok(v) if v >= Decimal::ZERO && v <= Decimal::ONE_HUNDRED => {
                        self.config
                            .account_size_pct
                            .insert(account_id_owned.clone(), v);
                        if let Some(engine) = self.engine.as_mut() {
                            engine.set_account_size_pct(&account_id_owned, v);
                        }
                        if account_id.as_str() == default_id.as_str() {
                            self.config.size_pct = v;
                            if let Some(engine) = self.engine.as_mut() {
                                engine.set_size_pct(v);
                            }
                        }
                    }
                    _ => tracing::warn!(
                        account = %account_id,
                        value = %raw,
                        "account_settings BK_SIZE_PCT is out of [0, 100] or unparseable — boot value stands"
                    ),
                }
            }
            if let Some(raw) = keys.get(MAX_POSITIONS_SETTING) {
                match raw.trim().parse::<usize>() {
                    Ok(n) => {
                        self.config
                            .account_max_positions
                            .insert(account_id_owned.clone(), n);
                        self.config
                            .positions
                            .account_max_positions
                            .insert(account_id_owned.clone(), n);
                        if account_id.as_str() == default_id.as_str() {
                            self.config.positions.max_positions = n;
                        }
                        self.positions.set_config(self.config.positions.clone());
                    }
                    Err(_) => tracing::warn!(
                        account = %account_id,
                        value = %raw,
                        "account_settings positions.max_positions is unparseable — boot value stands"
                    ),
                }
            }
            {
                let mut band_changed = false;
                let mut acct_band_changed = false;
                if let Some(raw) = keys.get(MIN_SHARES_SETTING) {
                    match raw.trim().parse::<Decimal>() {
                        Ok(v) if v >= Decimal::ZERO => {
                            self.config
                                .account_min_shares
                                .insert(account_id_owned.clone(), v);
                            acct_band_changed = true;
                            if account_id.as_str() == default_id.as_str() {
                                self.config.min_shares = v;
                                band_changed = true;
                            }
                        }
                        _ => tracing::warn!(
                            account = %account_id,
                            value = %raw,
                            "account_settings engine.min_shares is unparseable — boot value stands"
                        ),
                    }
                }
                if let Some(raw) = keys.get(MAX_SHARES_SETTING) {
                    match raw.trim().parse::<Decimal>() {
                        Ok(v) if v >= Decimal::ZERO => {
                            self.config
                                .account_max_shares
                                .insert(account_id_owned.clone(), v);
                            acct_band_changed = true;
                            if account_id.as_str() == default_id.as_str() {
                                self.config.max_shares = v;
                                band_changed = true;
                            }
                        }
                        _ => tracing::warn!(
                            account = %account_id,
                            value = %raw,
                            "account_settings engine.max_shares is unparseable — boot value stands"
                        ),
                    }
                }
                if acct_band_changed {
                    let (mut acct_min, acct_max) = self.config.share_band_for(&account_id_owned);
                    if acct_max > Decimal::ZERO && acct_min > acct_max {
                        acct_min = acct_max;
                        self.config
                            .account_min_shares
                            .insert(account_id_owned.clone(), acct_min);
                    }
                    if let Some(engine) = self.engine.as_mut() {
                        engine.set_account_share_band(&account_id_owned, acct_min, acct_max);
                    }
                }
                if band_changed {
                    if self.config.max_shares > Decimal::ZERO
                        && self.config.min_shares > self.config.max_shares
                    {
                        self.config.min_shares = self.config.max_shares;
                    }
                    if let Some(engine) = self.engine.as_mut() {
                        engine.set_share_band(self.config.min_shares, self.config.max_shares);
                    }
                }
            }
            if account_id.as_str() == default_id.as_str() {
                // #243 Fail-Closed migration: when both legacy BK_SIZE_PCT and
                // POLICY_BUDGET_RATIO are present, take the tighter percentage
                // (never silently widen) and emit a clear WARN.
                if self.config.size_pct > Decimal::ZERO {
                    let policy_ratio = keys
                        .get("POLICY_BUDGET_RATIO")
                        .and_then(|raw| raw.trim().parse::<Decimal>().ok())
                        .or_else(|| {
                            self.execution_policy
                                .as_ref()
                                .map(|p| p.section_for(default_id.as_str()).budget_ratio)
                        });
                    if let Some(ratio) = policy_ratio
                        && ratio > Decimal::ZERO
                        && ratio <= Decimal::ONE
                    {
                        let policy_pct = ratio * Decimal::ONE_HUNDRED;
                        if policy_pct < self.config.size_pct {
                            tracing::warn!(
                                target: "risk",
                                account = %account_id,
                                bk_size_pct = %self.config.size_pct,
                                policy_budget_ratio = %ratio,
                                effective_pct = %policy_pct,
                                "both legacy BK_SIZE_PCT and POLICY_BUDGET_RATIO are set; \
                                 taking tighter bound fail-closed"
                            );
                            self.config.size_pct = policy_pct;
                            if let Some(engine) = self.engine.as_mut() {
                                engine.set_size_pct(policy_pct);
                            }
                        } else if policy_pct > self.config.size_pct {
                            tracing::warn!(
                                target: "risk",
                                account = %account_id,
                                bk_size_pct = %self.config.size_pct,
                                policy_budget_ratio = %ratio,
                                effective_pct = %self.config.size_pct,
                                "both legacy BK_SIZE_PCT and POLICY_BUDGET_RATIO are set; \
                                 keeping tighter BK_SIZE_PCT fail-closed"
                            );
                        }
                    }
                }
            }
            // Round anchor: only applied to accounts that exist in the book.
            if let Some(raw) = keys.get(ROUND_DURATION_SETTING) {
                let sec: i64 = match raw.trim().parse() {
                    Ok(sec) => sec,
                    Err(_) => {
                        tracing::warn!(
                            account = %account_id,
                            value = %raw,
                            "account_settings round anchor is not an integer — the boot-time                              env value stands for this account"
                        );
                        continue;
                    }
                };
                if !self.config.allowed_round_secs.contains(&sec) {
                    return Err(format!(
                        "refusing to boot: account `{account_id}`'s stored round anchor {sec}s is                          not declared by any market plugin (declared union: {:?}) — fix the                          account_settings row or add the duration to a plugin",
                        self.config.allowed_round_secs
                    ));
                }
                if let Some(acc) = self.accounts.account_mut(&id) {
                    let subscribed = acc.rounds.clone();
                    if !subscribed.is_empty() && !subscribed.contains(&sec) {
                        return Err(format!(
                            "refusing to boot: account `{account_id}`'s stored round anchor {sec}s is                              not in its subscribed round families ({subscribed:?}) — fix the                              account_settings row or the account's ROUNDS"
                        ));
                    }
                }
                // 操作者裁决：per-account 覆盖与进程默认网格分离。default 账户的
                // 覆盖只进 account_round_durations，不改 default_round_duration_sec
                // （gate 合同：effectiveSec 恒为出厂默认 900，perAccount.default=300）。
                self.config
                    .account_round_durations
                    .insert(account_id_owned.clone(), sec);
            }
            // 策略集合：行存在即为真相（显式空数组 = 本账户什么都不跑）。
            if let Some(raw) = keys.get(STRATEGIES_SETTING) {
                match serde_json::from_str::<Vec<String>>(raw) {
                    Ok(set) => {
                        if let Err(e) = self.accounts.set_strategies(&id, set, crate::db::now_ms())
                        {
                            tracing::warn!(
                                account = %account_id,
                                error = %e.message,
                                "account_settings strategies row could not be applied — \
                                 the boot-time env spelling stands for this account"
                            );
                        }
                    }
                    Err(e) => tracing::warn!(
                        account = %account_id,
                        error = %e,
                        "account_settings strategies row is not a JSON array — the boot-time \
                         env spelling stands for this account"
                    ),
                }
            }
        }
        // Align SpotPanicGuard's process-level auto-route flag with persisted
        // per-account `strategy.auto_route` rows so disabling auto-route
        // survives process restarts without stale `true` defaults.
        let any_auto_route_on = self.accounts.account_list().into_iter().any(|acc| {
            settings
                .get(acc.id.as_str())
                .and_then(|m| m.get(crate::risk::account_store::AUTO_ROUTE_SETTING))
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "on" | "yes"
                    )
                })
                .unwrap_or(true)
        });
        self.spot_panic_guard.set_auto_route(any_auto_route_on);
        Ok(())
    }

    /// True when a durable per-account store is open. `false` = env fallback.
    pub fn account_risk_db_open(&self) -> bool {
        self.account_risk_db.is_some()
    }

    /// The open durable store handle (`None` = no store on this core). The
    /// session boot uses it for the credential-row injection.
    pub fn account_risk_db_handle(&self) -> Option<crate::risk::account_store::AccountRiskDb> {
        self.account_risk_db.clone()
    }

    /// issue #1199 R2: whether the OPEN database carries no data at all —
    /// zero `account_risk` rows AND no `import_v1` marker. Only meaningful
    /// with a store open (an env-fallback core answers `false`: there is no
    /// database to be empty). A read error answers `false` as well — the
    /// probe must never turn a diagnostic into a boot failure, and the WARN
    /// it feeds is a diagnostic.
    pub fn account_risk_db_is_empty(&self) -> bool {
        self.account_risk_db
            .as_ref()
            .and_then(|db| db.db().is_empty().ok())
            .unwrap_or(false)
    }

    /// issue #1199 (the env watcher asymmetry): whether the env-file watcher
    /// may re-derive the cockpit working copies from `.env`. The DB is the
    /// cockpit carrier when one is open — a file re-derive would clobber the
    /// DB-sourced working copies with the file's stale `BK_*` / `BK_EXIT_*`
    /// keys on ANY unrelated `.env` write (an account toggle, a credential
    /// save). The re-derive is the env-carrier backend's freshness mechanism
    /// only; with the DB open the panel write path (the store seam) is the
    /// way in, and env is read-only at runtime (issue #1199 ruling).
    pub(crate) fn cockpit_env_rederive_allowed(&self) -> bool {
        self.account_risk_db.is_none()
    }

    /// issue #1189: `budget_ratio = 1` lets the execution policy size an order
    /// at 100% of the account's available balance, while
    /// `BK_MAX_ORDER_NOTIONAL_PCT < 100` refuses any single order above that
    /// share of equity. The two are individually legal and jointly a guaranteed
    /// per-order refusal at the exact size the policy asked for, so the save
    /// path names the conflict instead of letting the operator discover it as
    /// a rejected order.
    pub(crate) fn warn_if_budget_ratio_conflicts(&self, account_id: &str) {
        let Some(policy) = self.execution_policy.as_ref() else {
            return;
        };
        let ratio = policy.section_for(account_id).budget_ratio;
        let pct = self.risk.config().max_order_notional_pct;
        if ratio == Decimal::ONE && pct < Decimal::from(100) {
            tracing::warn!(
                target: "risk",
                account = %account_id,
                budget_ratio = %ratio,
                max_order_notional_pct = %pct,
                "budget_ratio=1.0 conflicts with max_order_notional_pct<100: the policy will size an \
                 order at 100% of available balance, then the per-order equity cap will refuse it. \
                 Raise BK_MAX_ORDER_NOTIONAL_PCT to 100 or lower the account's budget_ratio."
            );
        }
    }
}
