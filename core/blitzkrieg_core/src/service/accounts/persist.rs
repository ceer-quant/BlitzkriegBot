//! account persisting writers (SQLite durable face), scope rebuild and account lifecycle (#780).

use crate::account::AccountLedgers;
use crate::model::*;
use rust_decimal::Decimal;
use std::collections::HashSet;

use crate::service::build_lua_scope;

use super::Core;

impl Core {
    /// The account↔venue binding write (`account.venue.set`): the in-memory
    /// write through [`crate::account::AccountLedgers::set_venue`] and the
    /// durable write into the store seam (`StoreApi::save_account_venue` →
    /// the SQLite `accounts.venue` column) are ONE transaction —
    /// the persist happens FIRST (plan-and-persist before apply: a persist
    /// failure leaves both the store and the memory exactly as they were, so
    /// the two can never disagree), the in-memory record moves only
    /// after the store accepted. A core without a wired store
    /// (backtester, most in-process tests) refuses instead of writing into
    /// whatever checkout it happens to run from — the standard
    /// "persistence is disabled" posture every write face shares.
    ///
    /// Validation of the venue NAME (a registered plugin, or empty = unbind)
    /// is the caller's job — it needs the compiled-in registry, which the
    /// market-agnostic core deliberately cannot see.
    pub fn set_account_venue_persisting(
        &mut self,
        id: &crate::account::AccountId,
        venue: &str,
        actor: &str,
        reason: &str,
        now_ms: i64,
    ) -> CoreResult<()> {
        use crate::schema::ACCOUNT_VENUE_SET_NOTE;
        // Existence first, with the standard unknown-account refusal, before
        // anything touches disk.
        self.accounts.require(id)?;
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.venue.set: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store.save_account_venue(id.as_str(), venue).map_err(|e| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "account.venue.set: persist failed, nothing changed: {}",
                    e.message
                ),
            )
        })?;
        self.accounts.set_venue(id, venue, now_ms)?;
        // The feed plane is derived state of the account book, so it is
        // rebuilt HERE — at the same commit point as the book — instead of
        // waiting for the next boot. A re-bind that leaves the plane stale
        // makes `data_family_plan` answer `Silent` for a venue that NOW has
        // an account (discovery never asks the venue again) and `Active` for
        // a venue that no longer does (phantom `live_refs` keep a
        // subscription nobody reads).
        self.sync_family_feed_from_accounts();
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            venue = %venue,
            reason = %reason,
            "account venue binding written — orders.place is gated by it \
             immediately{}; the binding re-reads at next boot \
             ({ACCOUNT_VENUE_SET_NOTE})",
            if venue.is_empty() { " (empty venue = unbound)" } else { "" },
        );
        Ok(())
    }

    /// The account round-FAMILY write (`account.rounds.set`, 轮次多族 B2):
    /// validate → persist FIRST (a failure leaves both stores untouched) →
    /// the in-memory book. The venue.set transaction posture, kept: the
    /// persist happens FIRST (plan-and-persist before apply — the two stores
    /// can never disagree), and a core without a wired store
    /// (backtester, most in-process tests) refuses instead of writing into
    /// whatever checkout it happens to run from.
    ///
    /// Validation reuses [`crate::account::config::validate_rounds`] (the
    /// SAME whitelist + dedup the parser runs — one spelling of the rule,
    /// never two) over `Some(rounds)`; an empty list passes through as the
    /// legal unrestricted set and REMOVES the file key (missing == `[]` at
    /// the next boot; the deleted key is the cleaner spelling). The
    /// open-exposure refusal for a shrinking set is the IPC arm's job — it
    /// needs the position book AND the removed-family arithmetic, and its
    /// refusal must move NOTHING (memory and disk exactly as they were).
    pub fn set_account_rounds_persisting(
        &mut self,
        id: &crate::account::AccountId,
        rounds: Vec<i64>,
        actor: &str,
        reason: &str,
        _now_ms: i64,
    ) -> CoreResult<()> {
        use crate::schema::ACCOUNT_ROUNDS_SET_NOTE;
        // Existence first, with the standard unknown-account refusal, before
        // anything touches disk.
        self.accounts.require(id)?;
        // One validation, the parser's own: the plugins' declared union +
        // dedup, first-seen order kept. `Some(..)` (not `None`) — the wire
        // asked for a set.
        let rounds =
            crate::account::config::validate_rounds(Some(rounds), &self.config.allowed_round_secs)?;
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.rounds.set: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store
            .save_account_rounds(id.as_str(), &rounds)
            .map_err(|e| {
                CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!(
                        "account.rounds.set: persist failed, nothing changed: {}",
                        e.message
                    ),
                )
            })?;
        // The write-side re-check inside `set_rounds` runs again (same
        // fail-closed posture at every door) — it cannot refuse what
        // `validate_rounds` passed, but the door stays.
        self.accounts
            .set_rounds(id, rounds.clone(), &self.config.allowed_round_secs)?;
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            rounds = ?rounds,
            reason = %reason,
            "account round families written — the (venue, duration) admission \
             gate reads the new set immediately{}; the declaration re-reads at \
             next boot ({ACCOUNT_ROUNDS_SET_NOTE})",
            if rounds.is_empty() {
                " (empty set = unrestricted, ACCOUNT_*_STRATEGIES key removed)"
            } else {
                ""
            },
        );
        Ok(())
    }

    /// The arb leg configuration in force (`arb.config.get`'s data source).
    /// `None` = unconfigured.
    pub fn arb_leg_config(&self) -> Option<&crate::account::CrossVenueArbConfig> {
        self.arb_leg_config.as_ref()
    }

    /// The arb leg configuration write (`arb.config.set`): validate → persist
    /// FIRST (a failure leaves both stores untouched) → memory → hot-push the
    /// engine. The hot-push is the whole runtime effect: the adapter stamps
    /// entry/exit accounts per token venue, and the strategy reads its
    /// legs/pairs from the `bk.params()` bag merged on the next evaluate.
    ///
    /// Validations (fail-closed, every refusal names its field):
    ///   * both venues non-empty AND distinct;
    ///   * both accounts exist in the book (the `accounts` table rows / the boot book);
    ///   * when an account carries a venue binding, that binding must admit
    ///     its own leg's venue (an account pinned to venue V cannot trade
    ///     leg venue W — the scope gate would refuse every leg);
    ///   * pairs non-empty.
    pub fn arb_config_set_persisting(
        &mut self,
        cfg: &crate::account::CrossVenueArbConfig,
        actor: &str,
        reason: &str,
        _now_ms: i64,
    ) -> CoreResult<()> {
        let err = |msg: String| CoreError::new(CoreErrorCode::InvalidParams, msg);
        self.arb_config_validate(cfg)?;
        // Persist first: the file's parse layer re-validates coherence (the
        // same rules the boot runs), so a write that would produce a
        // next-boot-refusing file is refused HERE, before memory moved.
        let Some(store) = self.store.as_deref() else {
            return Err(err(
                "arb.config.set: no accounts config path configured — persistence is \
                 disabled for this core (backtests and in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store.save_arb_config(cfg).map_err(|e| {
            err(format!(
                "arb.config.set: persist failed, nothing changed: {}",
                e.message
            ))
        })?;
        // Memory half, then the hot-push: the engine's adapters read the
        // stamp source, and the strategy reads the params bag — both on the
        // next evaluate, no restart.
        self.arb_config_apply(cfg);
        let (leg_a_venue, leg_a_account, leg_b_venue, leg_b_account) = (
            cfg.leg_a_venue.trim(),
            cfg.leg_a_account.trim(),
            cfg.leg_b_venue.trim(),
            cfg.leg_b_account.trim(),
        );
        tracing::info!(
            target: "risk",
            actor = %actor,
            leg_a = %format!("{leg_a_venue}/{leg_a_account}"),
            leg_b = %format!("{leg_b_venue}/{leg_b_account}"),
            pairs = ?self.arb_leg_config.as_ref().expect("just set").pairs,
            reason = %reason,
            "cross-venue arb legs written — the account stamp and the pairing params are \
             in force on the next evaluation; the section re-reads at next boot"
        );
        Ok(())
    }

    /// The fail-closed validations `arb.config.set` runs BEFORE anything
    /// moves (shared by the persisting write and the memory-only write —
    /// every refusal names its field).
    pub(super) fn arb_config_validate(
        &self,
        cfg: &crate::account::CrossVenueArbConfig,
    ) -> CoreResult<()> {
        let err = |msg: String| CoreError::new(CoreErrorCode::InvalidParams, msg);
        let leg_a_venue = cfg.leg_a_venue.trim();
        let leg_b_venue = cfg.leg_b_venue.trim();
        if leg_a_venue.is_empty() {
            return Err(err(
                "arb.config.set: legAVenue must be a non-empty venue name".into(),
            ));
        }
        if leg_b_venue.is_empty() {
            return Err(err(
                "arb.config.set: legBVenue must be a non-empty venue name".into(),
            ));
        }
        if leg_a_venue == leg_b_venue {
            return Err(err(format!(
                "arb.config.set: legBVenue `{leg_b_venue}` is the same venue as legAVenue — \
                 the two legs must sit on DIFFERENT venues"
            )));
        }
        let leg_a_account = cfg.leg_a_account.trim();
        let leg_b_account = cfg.leg_b_account.trim();
        for (field, id) in [
            ("legAAccount", leg_a_account),
            ("legBAccount", leg_b_account),
        ] {
            let account = self
                .accounts
                .account(&crate::account::AccountId::from(id))
                .ok_or_else(|| {
                    err(format!(
                        "arb.config.set: {field} `{id}` names no configured account — \
                         configured accounts are: {}",
                        self.accounts
                            .account_list()
                            .iter()
                            .map(|a| a.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?;
            let bound = account.venue.trim();
            let leg_venue = if field == "legAAccount" {
                leg_a_venue
            } else {
                leg_b_venue
            };
            if !bound.is_empty() && bound != leg_venue {
                return Err(err(format!(
                    "arb.config.set: {field} `{id}` is bound to venue `{bound}` — it cannot \
                     trade leg venue `{leg_venue}` (rebind it via arb.config or pick another \
                     account)"
                )));
            }
        }
        if cfg.pairs.is_empty() {
            return Err(err(
                "arb.config.set: pairs must name at least one asset — an empty list pairs \
                 nothing"
                    .into(),
            ));
        }
        // The pair list is a SET: a duplicate entry would double-push the
        // same asset's pairing (and a next boot would refuse the same file —
        // keep the set semantics identical to `validate_cross_venue_arb_section`).
        let mut seen_pairs = std::collections::HashSet::new();
        for p in &cfg.pairs {
            let up = p.trim().to_uppercase();
            if up.is_empty() {
                return Err(err(
                    "arb.config.set: pairs must not contain a blank asset name".into(),
                ));
            }
            if !seen_pairs.insert(up) {
                return Err(err(format!(
                    "arb.config.set: pairs `{}` appears twice — the list is a set",
                    p.trim()
                )));
            }
        }
        Ok(())
    }

    /// The memory half of a validated set: the normalized config into the
    /// Core cell, hot-pushed to the engine's adapters (the stamp source and
    /// the `bk.params()` entries both read it on the next evaluate).
    pub(super) fn arb_config_apply(&mut self, cfg: &crate::account::CrossVenueArbConfig) {
        self.arb_leg_config = Some(crate::account::CrossVenueArbConfig {
            leg_a_venue: cfg.leg_a_venue.trim().to_string(),
            leg_a_account: cfg.leg_a_account.trim().to_string(),
            leg_b_venue: cfg.leg_b_venue.trim().to_string(),
            leg_b_account: cfg.leg_b_account.trim().to_string(),
            pairs: cfg
                .pairs
                .iter()
                .map(|p| p.trim().to_uppercase())
                .collect::<Vec<_>>(),
            round_duration_sec: cfg.round_duration_sec.filter(|d| *d > 0),
        });
        if let Some(e) = self.engine.as_mut() {
            e.set_arb_leg_config(self.arb_leg_config.clone());
        }
        let cfg_snapshot = self.config.clone();
        self.seed_scanner_grids(&cfg_snapshot);
        self.sync_family_feed_from_accounts();
    }

    /// The MEMORY-ONLY leg-configuration write: the same validations and the
    /// same hot-push as [`Self::arb_config_set_persisting`], without the file.
    /// The shape a core without an account-store path takes (backtests and
    /// in-process tests) — a restart forgets it, exactly like every other
    /// in-memory knob those cores run.
    pub fn arb_config_set(&mut self, cfg: &crate::account::CrossVenueArbConfig) -> CoreResult<()> {
        self.arb_config_validate(cfg)?;
        self.arb_config_apply(cfg);
        Ok(())
    }

    /// 配对声明受理（engine 提交管线在 arb_precheck 过闸后逐腿调用）。
    /// 经济身份 (asset, slot) 从腿 token 经 engine scanner 的 token→market
    /// 表派生（不是策略自报的）；token 不在本轮任何市场 ⇒ slot 派生不出
    /// ⇒ 拒收（fail-closed）。owner_account 是实例主账户（实例隔离维度），
    /// 策略自报 key 只作可读标签。声明载荷整体从 engine 的 [`crate::engine::PairDeclaration`]
    /// 传入（owner/腿账户/token/shares 一个结构 —— 受理面不再逐参重抄）。
    pub(crate) fn pair_declare_leg(&mut self, d: &crate::engine::PairDeclaration, now_ms: i64) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        // token→market 表：slot/asset 的派生权威（engine scanner 本轮市场）。
        let (asset, slot) = match engine.round_slot_of(&d.token_id) {
            Some(slot) if slot > 0 => (engine.asset_of(&d.token_id).unwrap_or_default(), slot),
            _ => return, // 不在本轮任何市场：无轮次身份，不配进簿
        };
        let facts = crate::pair::TokenMarketFacts { asset, slot };
        let decl = crate::pair::PairLegDecl {
            token_id: d.token_id.clone(),
            shares: d.shares.unwrap_or(Decimal::ZERO),
            leg: d.decl.leg.clone(),
            // 盖章结果（v2 可 A≠B）——PairBook 的腿账户与投影都以它为准。
            leg_account: d.leg_account.clone(),
        };
        let _ = self.pair_book.declare(
            &d.owner_strategy,
            &d.owner_account,
            &d.decl.key,
            &decl,
            &facts,
            now_ms,
        );
    }

    /// place 成功后的 internal_key 回填（OME 事实事件经它寻址回声明腿）。
    pub(crate) fn pair_bind_key(
        &mut self,
        strategy: &str,
        owner_account: &str,
        token_id: &str,
        internal_key: &str,
    ) {
        self.pair_book
            .bind_by_leg(strategy, owner_account, token_id, internal_key);
    }

    /// OME 事实事件喂入（成交/死亡）——幂等，未命中声明腿的事件是空操作。
    pub(crate) fn pair_on_order_event(
        &mut self,
        internal_key: &str,
        filled_delta: Decimal,
        dead: bool,
    ) {
        self.pair_book
            .on_order_event(internal_key, filled_delta, dead);
    }

    /// issue #848：每个提交周期把「配对未完成」的对手腿 token 的
    /// repeat-suppression 放开。事实源是持仓（不是 PairBook —— 配对包
    /// 未必向配对簿声明，如 pair_discount_arb 的 Lua 不发 `pair` 字段）：
    /// hold-to-settlement 策略在某个 condition 上持有单侧腿，对手腿就是
    /// 未补齐的那一侧 —— 它的补腿 gap-fill 重报是合法再入。引擎的每轮
    /// 一单抑制（`pending_tokens`）本意是防重复挂单，不是封死裸腿的补齐
    /// 重报；持仓不消失（配对未平）就每周期都放（幂等），gap-fill 循环
    /// 的逐周期重报逐周期都能到 place 面（重试在 place 层按「替换」受理，
    /// 见 `place_gated` 的补腿重试路径）。放开只作用于持有配对包的策略
    /// （hold-to-settlement），配对已两腿齐持仓（两侧都有仓位）时不放
    /// —— 已无补齐缺口。`release_pending_token_for_strategy` 的
    /// hold-to-settlement 门是第二道闸。
    pub(crate) fn release_pair_completion_counterparts(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        // (账户, 策略, 对手 token)：账户优先取对手腿自己挂单的落账账户
        // （抑制键就是按它插进去的），无挂单时退回持仓账户（A≠B 的
        // 退化位；此时对手腿无抑制，release 本就是空操作）。
        let mut releases: Vec<(String, String, String)> = Vec::new();
        for p in self.positions.open_positions() {
            if !engine.strategy_holds_to_settlement(&p.strategy) {
                continue;
            }
            let Some(other) = engine.counterpart_token_of(&p.token_id) else {
                continue;
            };
            let my_shares: Decimal = self
                .positions
                .open_positions()
                .iter()
                .filter(|q| {
                    q.strategy == p.strategy
                        && q.condition_id == p.condition_id
                        && q.token_id == p.token_id
                })
                .map(|q| q.shares)
                .sum();
            let other_shares: Decimal = self
                .positions
                .open_positions()
                .iter()
                .filter(|q| {
                    q.strategy == p.strategy
                        && q.condition_id == p.condition_id
                        && q.token_id == other
                })
                .map(|q| q.shares)
                .sum();
            // 配对已两腿齐（对手方向持仓份额 >= 本腿）⇒ 无补齐缺口，不放。
            if other_shares >= my_shares {
                continue;
            }
            let account = self
                .ome
                .live_orders()
                .iter()
                .find(|o| o.token_id == other && o.strategy == p.strategy)
                .map(|o| o.account_id.to_string())
                .unwrap_or_else(|| p.account_id.to_string());
            releases.push((account, p.strategy.clone(), other));
        }
        if releases.is_empty() {
            return;
        }
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        for (account, strategy, token) in releases {
            engine.release_pending_token_for_strategy(&account, &strategy, &token);
        }
    }

    /// 轮次推进清退：换轮臂（engine_on_data 的 RoundMarkets 非 top-up）调用。
    pub(crate) fn pair_retire_before(&mut self, before: i64) {
        self.pair_book.retire_before(before);
    }

    /// `bk.arb.pairs()` 投影的数据源：owner 过滤的配对视图（跨策略/跨账户
    /// 不可见）。`accounts` 是该实例可见的账户白名单（实例主账户 + arb 腿
    /// 账户，与 holdings 视图的拓宽同形）。
    pub(crate) fn pair_views_for(
        &self,
        strategy: &str,
        accounts: &HashSet<String>,
    ) -> Vec<crate::pair::PairView> {
        self.pair_book.views_for(strategy, accounts)
    }

    /// 配对簿的测试/审计只读快照（无过滤）——`pair_book_check.rs` 经它断言
    /// 受理链的落账结果；生产路径一律走 `pair_views_for`（owner 过滤投影）。
    pub fn pair_book_all(&self) -> Vec<crate::pair::PairState> {
        self.pair_book.all().into_iter().cloned().collect()
    }

    /// Unset the arb leg configuration (the panel's 「解除配置」): remove the
    /// file section and the memory mirror, engine hot-pushed. `arb.config.set`
    /// is the only writer in the v2 flow; this is the delete arm the wire
    /// spells with `configured: false` after a successful call.
    pub fn arb_config_clear_persisting(&mut self, actor: &str) -> CoreResult<()> {
        let err = |msg: String| CoreError::new(CoreErrorCode::InvalidParams, msg);
        let Some(store) = self.store.as_deref() else {
            return Err(err(
                "arb.config.clear: no accounts config path configured — persistence is \
                 disabled for this core (backtests and in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store.clear_arb_config().map_err(|e| {
            err(format!(
                "arb.config.clear: persist failed, nothing changed: {}",
                e.message
            ))
        })?;
        self.arb_leg_config = None;
        if let Some(e) = self.engine.as_mut() {
            e.set_arb_leg_config(None);
        }
        self.sync_family_feed_from_accounts();
        tracing::info!(
            target: "risk",
            actor = %actor,
            "cross-venue arb legs cleared — pairing falls back to the unified-confirm chain"
        );
        Ok(())
    }

    /// The trading-switch write (`account.trading.set`): memory AND the
    /// SQLite store in one persist-FIRST step (a failure leaves both untouched),
    /// memory after. The engine mirror needs no
    /// separate push here: the next evaluation cycle re-pushes every
    /// account's trading fact, so the gate is in force within one cycle.
    /// `default` is settable like any account (a single-book deployment may
    /// want its one account's entries off too).
    pub fn set_account_trading_persisting(
        &mut self,
        id: &crate::account::AccountId,
        enabled: bool,
        actor: &str,
        reason: &str,
        now_ms: i64,
    ) -> CoreResult<()> {
        use crate::schema::ACCOUNT_TRADING_SET_NOTE;
        self.accounts.require(id)?;
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.trading.set: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store
            .save_account_trading(id.as_str(), enabled)
            .map_err(|e| {
                CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!(
                        "account.trading.set: persist failed, nothing changed: {}",
                        e.message
                    ),
                )
            })?;
        self.accounts.set_trading(id, enabled, now_ms)?;
        // 配置态 → gate 的推导不再是「仅启动」：set_trading 写回后立即重算，
        // 保证任何时刻 gate.blocked ⟺ 配置姿态非 Active（0.4.2 门禁验收规则）。
        crate::service::reconcile_config_gate_for(self, id, now_ms);
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            enabled = %enabled,
            reason = %reason,
            "account trading switch written — {} re-reads at next boot \
             ({ACCOUNT_TRADING_SET_NOTE})",
            if enabled { "entries re-open; " } else { "new entries refused (exits flow); " },
        );
        Ok(())
    }

    /// The lifecycle-status write (`account.unfreeze` writes back `status =
    /// Active`): memory AND the SQLite store in one persist-FIRST step (a
    /// failure leaves both untouched), memory after. `default` is settable
    /// like any account.
    ///
    /// 操作者裁决 2026-11-14（#1199 第六轮）：`.env` 对内核只读——本写的
    /// 持久化半边走 SQLite（`SqliteStore::save_account_status` /
    /// `save_account_trading` / `save_account_active`，同一连接同一事务面）。
    /// 运行时状态照旧先落内存再持久，失败不留半边天。
    pub fn set_account_status_persisting(
        &mut self,
        id: &crate::account::AccountId,
        status: crate::account::AccountStatus,
        actor: &str,
        reason: &str,
        now_ms: i64,
    ) -> CoreResult<()> {
        use crate::schema::ACCOUNT_TRADING_SET_NOTE;
        self.accounts.require(id)?;
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.status.set: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        let persist_err = |e: CoreError| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "account.status.set: persist failed, nothing changed: {}",
                    e.message
                ),
            )
        };
        match &status {
            crate::account::AccountStatus::Active => {
                store
                    .save_account_active(id.as_str())
                    .map_err(persist_err)?;
            }
            other => {
                store
                    .save_account_status(id.as_str(), other)
                    .map_err(persist_err)?;
            }
        }
        // Memory last — only after the disk write succeeded.
        let status_for_log = status.clone();
        self.accounts.set_status(id, status, now_ms)?;
        if matches!(status_for_log, crate::account::AccountStatus::Active) {
            self.accounts.set_trading(id, true, now_ms)?;
        }
        // 配置态 → gate 的推断不再是「仅启动」：set_status 写回后立即重算，
        // 保证任何时刻 gate.blocked ⟺ 配置姿态非 Active（0.4.2 门禁验收规则）。
        crate::service::reconcile_config_gate_for(self, id, now_ms);
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            status = %status_for_log,
            reason = %reason,
            "account status written back — {} re-reads at next boot \
             ({ACCOUNT_TRADING_SET_NOTE})",
            match status_for_log {
                crate::account::AccountStatus::Active => "entries re-open; ",
                _ => "new entries refused (exits flow); ",
            },
        );
        Ok(())
    }

    /// The display-pointer write (显示账户配置化 / `display.account.set`):
    /// memory AND the SQLite store in one persist-FIRST step (a failure leaves
    /// both untouched), memory after. The refusals are ALL
    /// plan-first: the id must name a CONFIGURED account.
    ///
    /// 2026-10-20 操作者裁决（issue 561）：display 是面板的唯一可信账户
    /// 事实源，切户动作 = 写 display。校验据此放宽为「账户存在即可」，
    /// 不再要求 `status = Active`。display 是显示焦点而非交易授权面：
    /// 把指针指向 frozen / read_only 账户去看它的账本与流水是合法操作
    /// （与 `account.switch` 的 existence-only 姿态同一逻辑 —— posture
    /// 管下单，不管看）。消费侧（行情过滤、策略归属、风控、下单）各自
    /// 按账户自身 posture 做门禁，display 指针不放行任何交易语义。
    ///
    /// 语义边界：this pointer never touches the process-level active
    /// account, no ledger, and no strategy enablement — the snapshot's
    /// `displayAccount`/`displayVenue` (and the issue-561 default chain)
    /// are the only readers.
    pub fn set_display_account_persisting(
        &mut self,
        id: &crate::account::AccountId,
        actor: &str,
        reason: &str,
    ) -> CoreResult<()> {
        use crate::schema::DISPLAY_ACCOUNT_SET_NOTE;
        self.accounts.require(id)?;
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "display.account.set: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store.save_display_account(id.as_str()).map_err(|e| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "display.account.set: persist failed, nothing changed: {}",
                    e.message
                ),
            )
        })?;
        self.accounts.set_display(id)?;
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            reason = %reason,
            "display pointer written — the snapshot's displayAccount/ \
             displayVenue follow this account; re-reads at next boot \
             ({DISPLAY_ACCOUNT_SET_NOTE})",
        );
        Ok(())
    }

    /// The strategy-assignment write (`account.strategies.set`): memory AND
    /// the SQLite store in one persist-FIRST step, plus the engine scope rebuild.
    ///
    /// Names are validated against the engine's REGISTERED set (plan-first —
    /// a typo fails here, never as a silently inert assignment). The rebuild:
    /// every (account, strategy) scope NOT in the new assignment and holding
    /// NO open position for this account is torn down (Drop); one with open
    /// positions is kept as an EXITS-ONLY instance (enabled stays whatever it
    /// was, but the engine drops its entry candidates for this account from
    /// the next cycle on — see `Engine::scope_rebuild`) until the account is
    /// flat in it, then a later call (or boot) drops it. New names in the
    /// assignment are instantiated from the SAME lua package the default
    /// scope loaded (own Lua state, own book).
    ///
    /// 账户↔venue 解耦语义: `requested` is the account's strategy
    /// ENABLEMENT set (the 启用按钮's persistence), not an assignment or a
    /// visibility filter — strategies are global. The write is a whole-set
    /// decision: memory AND the SQLite store in one persist-FIRST step,
    /// then the engine scopes rebuilt from it (removed-and-flat
    /// drop; removed-and-held demote exits-only; added instantiate enabled).
    ///
    /// Returns the exits-only keep-list for the reply.
    pub fn set_account_strategies_persisting(
        &mut self,
        id: &crate::account::AccountId,
        strategies: Vec<String>,
        actor: &str,
        reason: &str,
        now_ms: i64,
    ) -> CoreResult<Vec<String>> {
        use crate::schema::ACCOUNT_STRATEGIES_SET_NOTE;
        self.accounts.require(id)?;
        // Dedupe + order-stable: an assignment that names a strategy twice
        // is a caller bug, but the honest handling is collapse, not refusal.
        let mut requested: Vec<String> = Vec::new();
        for s in &strategies {
            let name = s.trim();
            if name.is_empty() {
                return Err(CoreError::new(
                    CoreErrorCode::InvalidParams,
                    "account.strategies.set: an empty strategy name in the \
                     list cannot be addressed"
                        .to_string(),
                ));
            }
            if !requested.iter().any(|r| r == name) {
                requested.push(name.to_string());
            }
        }
        // Plan-first validation: every NEW name in this request
        // (`requested − persisted`) must be REGISTERED in the engine (any
        // scope). A new unregistered name is a typo and must fail — never
        // silently inert (the doc contract: "a typo fails here").
        // Already-persisted-but-unregistered names are warn-skipped: they sit
        // in .env from an earlier boot, can't be loaded, and the operator must
        // still be able to remove them without the whole write being refused.
        if self.engine.is_none() {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.strategies.set: no strategy engine attached".to_string(),
            ));
        }
        let persisted: Vec<String> = self
            .accounts
            .account(id)
            .map(|a| a.strategies.clone())
            .unwrap_or_default();
        let new_names: Vec<&str> = requested
            .iter()
            .filter(|name| !persisted.iter().any(|p| p == *name))
            .map(|s| s.as_str())
            .collect();
        for name in &new_names {
            if !self
                .engine
                .as_ref()
                .expect("engine presence checked above")
                .strategy_registered(name)
            {
                return Err(CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!(
                        "account.strategies.set: strategy `{name}` is not \
                         registered — the assignable set is what \
                         `strategy.list` reports"
                    ),
                ));
            }
        }
        // Warn-skip stale names already persisted but no longer registered:
        // they can't load, but the operator must still be able to drop them.
        for name in &persisted {
            if !requested.iter().any(|r| r == name)
                && !self
                    .engine
                    .as_ref()
                    .expect("engine presence checked above")
                    .strategy_registered(name)
            {
                tracing::warn!(
                    strategy = name,
                    account = %id,
                    "account.strategies.set: strategy `{name}` is persisted \
                     but not registered — warn-skipping, it can be removed \
                     but will not run until re-registered",
                );
            }
        }
        // Positions THIS account holds, by strategy — the exits-only safety
        // net's input.
        let held: Vec<String> = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| p.account_id == *id)
            .map(|p| p.strategy.clone())
            .collect();
        // 操作者裁决 2026-11-14：策略集合和账户其它数据同源 —— 落 SQLite
        // （`account_settings.strategies`，JSON 数组），不再写 `.env`。空数组
        // 是显式的「本账户什么都不跑」，与启动回读一致（存在行即为真相）。
        let Some(db) = self.account_risk_db.clone() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.strategies.set: no SQLite store on this core — persistence \
                 is disabled (backtests and in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        let rendered = serde_json::to_string(&requested).map_err(|e| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!("account.strategies.set: the set does not render as JSON: {e}"),
            )
        })?;
        db.save_setting(
            id.as_str(),
            crate::risk::account_store::STRATEGIES_SETTING,
            Some(&rendered),
        )
        .map_err(|e| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!("account.strategies.set: SQLite 落盘失败，未做任何变更（{e}）"),
            )
        })?;
        self.accounts
            .set_strategies(id, requested.clone(), now_ms)?;
        // #537: the default account's writes keep the persisted enabled-set
        // in lockstep. The boot migrates the state file's set into the file
        // ONLY while the default account has no `strategies` key; without
        // this mirror, a set the operator emptied (key removed from
        // the .env) would be re-imported from a stale state file at the
        // next boot — the exact resurrection the default-toggle mirror above
        // closes. Non-default accounts never migrate, so their state file is
        // untouched (the global toggle's file stays theirs alone).
        // #188 (R7.1 L4): the SQLite row above is committed and authoritative;
        // a failed mirror is reported at ERROR (a warn would scroll away and
        // leave the divergence invisible) and does not roll the row back.
        if *id == crate::account::default_account_id()
            && let Some(state_path) = self.config.strategy_state_path.as_deref()
            && let Err(e) =
                crate::strategy_state::save(std::path::Path::new(state_path), &requested)
        {
            tracing::error!(
                path = %state_path,
                account = %id,
                error = %e,
                "strategy state mirror NOT written after account.strategies.set — the \
                 SQLite account_settings.strategies row IS committed and authoritative; \
                 the legacy mirror is now stale and a boot with no strategies row would \
                 replay the old set"
            );
        }
        // Engine rebuild. Removed-and-flat scopes drop; removed-and-held
        // scopes are marked exits-only; added scopes instantiate. An EMPTY
        // assignment is explicit "this account runs no strategies" — the
        // rebuild then drops every flat scope of the account (the INHERIT
        // reading this used to carry was retired: per-account assignments
        // are the only truth, the default account included).
        let kept_exits_only = self.rebuild_account_scopes(id, &requested, &held);
        for name in &new_names {
            self.lifecycle_registry.admit(name);
        }
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            strategies = ?requested,
            exits_only = ?kept_exits_only,
            reason = %reason,
            "account strategy assignment written — engine scopes rebuilt, \
             re-read at next boot ({ACCOUNT_STRATEGIES_SET_NOTE})",
        );
        Ok(kept_exits_only)
    }

    /// The engine half of an enablement-set write: delegate to the engine's
    /// own scope rebuild, handing it a closure that re-instantiates Lua
    /// packages (the only rebuildable source) from their dir. Returns the
    /// names kept EXITS-ONLY for this account.
    pub(crate) fn rebuild_account_scopes(
        &mut self,
        id: &crate::account::AccountId,
        requested: &[String],
        held: &[String],
    ) -> Vec<String> {
        let account = id.as_str().to_string();
        let kept = {
            let Some(engine) = self.engine.as_mut() else {
                return Vec::new();
            };
            // NOTE: `build` borrows `self` mutably while `engine` is borrowed —
            // impossible directly, so the lua re-loader is a FREE function over
            // captured state (name + source dir come from the DEFAULT scope's
            // registration, read before the engine borrow opens).
            let sources: std::collections::HashMap<String, String> =
                engine.scope_sources().into_iter().collect();
            let mut build = |name: &str, account: &str| build_lua_scope(&sources, name, account);
            engine.rebuild_account_scopes(&account, requested, held, &mut build)
        };
        // Keep PositionManager's `holder_stop_overrides` and `trailing_overrides`
        // (and Shadow Evolution's strategy registry) in lockstep with the rebuilt
        // scopes: without this, any hold-to-settlement strategy dynamically
        // re-instantiated by auto_route / account.strategies.set would be absent
        // from `holder_stop_overrides` and fall back to the 12% scalper/ratchet
        // exit ladder.
        self.rewire_hot_params(blitzkrieg_market_api::net::now_ms());
        kept
    }

    /// Boot application of the account book's strategy ENABLEMENT sets
    /// (账户↔venue 解耦语义) — the production `run()` calls this ONCE after
    /// `install_engine`. For every account with a NON-EMPTY `strategies` set
    /// (loaded from the SQLite book — the `.env` ACCOUNT_* grammar is only
    /// the read-side seed at first import) the named scopes are instantiated
    /// and ENABLED. The default account's old enabled-set migration is
    /// RETIRED: the book's set is the only truth from this boot on (a default
    /// with zero strategies stays at zero — it is never re-inflated from the
    /// legacy `strategy-state.json` file).
    ///
    /// NOT part of `install_engine`: the replay/backtest boot goes through
    /// that path too and its single-default book must keep byte-identical
    /// outcomes (the exit-economics baseline). Production assembly is the
    /// only caller.
    ///
    /// Returns the migrated default enablement set — always empty since the
    /// migration was retired; the return type stays so the caller's stderr
    /// report path does not change.
    ///
    /// Fail-closed: a SQLite `account_settings` read failure (table gone,
    /// file unreadable, lock contention) is an `Err` — it must not be
    /// silently grown into "no row" and then into "use the .env default",
    /// which would silently widen any grid.
    pub fn apply_account_strategy_assignments_at_boot(&mut self) -> Result<Vec<String>, String> {
        let Some(db) = self.account_risk_db.clone() else {
            return Ok(Vec::new());
        };
        // Default 账户的策略集不再从 strategy_state.json 迁移（default 的
        // 启用策略只认 SQLite `strategy_assignments` 行 / 运行时
        // `account.strategies.set`），避免旧 persisted set 把默认账户强塞
        // 成若干策略（issue：default 0 启用策略却账本说 7 个）。
        // 这里只保留 per-account round duration  overlay 和各账户 enablement
        // set 进 scope 的应用。
        // Overlay per-account round durations from SQLite (issue #1230):
        // the account_settings row wins over the .env default read at book
        // load. A row that fails to parse is warn-skipped; one bad cell must
        // not brick a boot or widen any grid.
        for account in self.accounts.account_list() {
            let id = account.id.as_str();
            let rd: Option<i64> = db
                .db()
                .with_connection(|conn| {
                    crate::db::account_setting_get(
                        conn,
                        id,
                        crate::risk::account_store::ROUND_DURATION_SETTING,
                    )
                    .map(|opt| opt.and_then(|raw| raw.trim().parse::<i64>().ok()))
                })
                .map_err(|e| format!("account_setting_get for account {id}: {e}"))?;
            if let Some(sec) = rd {
                if self.config.allowed_round_secs.contains(&sec) {
                    self.config
                        .account_round_durations
                        .insert(id.to_string(), sec);
                } else {
                    tracing::warn!(
                        account = %id,
                        value = sec,
                        "stored round anchor not in declared union — the .env default stands"
                    );
                }
            }
        }
        // Default 账户的策略集不再从旧的 persisted enabled set 迁移：默认账户
        // 显式为 0 个启用策略时，账本就如实说 0，不会被旧 state 文件强塞
        // 成若干策略。各账户的 enablement set 进 scope 的应用（下方）
        // 保持不变：default 账户 strategies 为空时不会进入，scope 保持静默。
        // Apply every account's enablement set (the default's included —
        // after migration it spells the old behaviour). An empty key is the
        // EXPLICIT "run nothing on this account" set — it never follows the
        // global toggle (INHERIT is retired), so nothing is fanned out here
        // and the account's scopes stay silent until the operator enables
        // strategies for it on the strategies page.
        let all_accounts: Vec<(String, Vec<String>)> = self
            .accounts
            .account_list()
            .iter()
            .map(|a| (a.id.as_str().to_string(), a.strategies.clone()))
            .collect();
        let default_id = crate::account::default_account_id();
        let assignments: Vec<(String, Vec<String>)> = all_accounts
            .iter()
            .filter(|(_, s)| !s.is_empty())
            .cloned()
            .collect();
        for (account, strategies) in &all_accounts {
            if strategies.is_empty() {
                // SQLite says this account runs ZERO strategies. Strip any
                // zombie enabled scopes that `install_engine` may have armed
                // from a stale legacy `strategy-state*.json` (keeping explicit
                // CLI `--enable-strategy` requests on `default` only).
                let allowed: &[String] = if account == default_id.as_str() {
                    &self.config.requested_strategies
                } else {
                    &[]
                };
                if let Some(engine) = self.engine.as_mut() {
                    engine.enforce_account_enabled_set(account, allowed);
                }
            } else {
                // A set member's scope is built ENABLED — being in the
                // account's enablement set IS the operator's intent to run it
                // there. Unknown names are skipped with a warning by the
                // rebuild (the registered set is what the strategy dir loaded
                // this boot).
                self.set_account_scopes_at_boot(account, strategies);
            }
        }
        let armed = self.enabled_strategy_names();
        // Refresh the legacy strategy-state mirror with ONLY the `default`
        // account's own authoritative set — NEVER the cross-account union
        // `armed`. Writing non-default accounts' strategies (e.g.
        // `polysimulator`) into `strategy-state*.json` would resurrect them on
        // `default` on the next boot when `install_engine` replays the file.
        let default_mirror: Vec<String> = self
            .accounts
            .account(&default_id)
            .map(|a| a.strategies.clone())
            .unwrap_or_default();
        if let Some(state_path) = self.config.strategy_state_path.as_deref()
            && let Err(e) =
                crate::strategy_state::save(std::path::Path::new(state_path), &default_mirror)
        {
            tracing::error!(
                path = %state_path,
                error = %e,
                "strategy state mirror NOT synced after boot account assignments"
            );
        }
        if !assignments.is_empty() {
            eprintln!(
                "blitzkrieg-core: account strategy assignments armed: enabled=[{}]",
                armed.join(", ")
            );
            for (account, strategies) in &assignments {
                for name in strategies {
                    if !armed.iter().any(|a| a == name) {
                        tracing::error!(
                            account = %account,
                            strategy = %name,
                            "account_settings.strategies requests strategy that is NOT armed in engine after boot"
                        );
                        eprintln!(
                            "blitzkrieg-core: ERROR account `{account}` expects strategy `{name}` (SQLite), but it is NOT armed in engine"
                        );
                    }
                }
            }
        }
        if self.spot_panic_guard.auto_route_enabled() && !self.replay_sched() {
            // The router owns the strategy set, so a boot pass can add AND
            // remove strategies. Discarding this report made the removal
            // invisible: an operator whose own package dropped out of the set
            // had nothing to read. Both halves are reported.
            let report = self.apply_auto_strategy_routing(
                "auto_route_boot",
                blitzkrieg_market_api::net::now_ms(),
            );
            if report.applied {
                if !report.enabled.is_empty() {
                    eprintln!(
                        "blitzkrieg-core: auto-route ({}): enabled {:?}",
                        report.regime, report.enabled
                    );
                }
                if !report.disabled.is_empty() {
                    eprintln!(
                        "blitzkrieg-core: auto-route ({}): disabled {:?}",
                        report.regime, report.disabled
                    );
                }
                if !report.kept_exits_only.is_empty() {
                    eprintln!(
                        "blitzkrieg-core: auto-route ({}): kept exits-only {:?}",
                        report.regime, report.kept_exits_only
                    );
                }
            } else {
                eprintln!(
                    "blitzkrieg-core: auto-route ({}): no change (empty target or nothing enabled)",
                    report.regime
                );
            }
        }
        Ok(Vec::new())
    }

    /// The boot-flavoured scope application: instantiate `strategies` for
    /// `account` and enable every one that landed. No exits-only handling —
    /// at boot the position book is restored AFTER this runs, so nothing is
    /// held yet (the restored positions reattach to the rebuilt scopes by
    /// name; a position whose strategy is not in the account's assignment
    /// keeps getting exit-managed because the position book drives exits, not
    /// the scope set).
    pub(super) fn set_account_scopes_at_boot(&mut self, account: &str, strategies: &[String]) {
        // Preserve exits-only scopes for any open positions already restored at
        // boot (session.rs restores positions before install_engine) so their
        // hold-to-settlement / trailing declarations survive into `rewire_hot_params`.
        let held: Vec<String> = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| p.account_id.as_str() == account)
            .map(|p| p.strategy.clone())
            .collect();
        // The engine borrow and the Lua re-loader cannot overlap: read the
        // source map first (same shape as `rebuild_account_scopes`).
        let sources: std::collections::HashMap<String, String> = self
            .engine
            .as_ref()
            .map(|e| e.scope_sources().into_iter().collect())
            .unwrap_or_default();
        let mut build = |name: &str, acct: &str| build_lua_scope(&sources, name, acct);
        if let Some(engine) = self.engine.as_mut() {
            engine.rebuild_account_scopes(account, strategies, &held, &mut build);
        }
        self.rewire_hot_params(blitzkrieg_market_api::net::now_ms());
    }

    /// `account.create`（账户簿运行时增删的建半）：新账户落内存 AND
    /// SQLite store，一个事务 —— persist 先行（失败则两个存储都不动），落盘
    /// 收下后才动内存，与 [`Self::set_account_venue_persisting`] 同一姿态。
    /// 身份合同在这里钉死：id 非空 / trim 后非空 / 不允许保留名 `default` /
    /// 不允许与簿内现有 id 重复；status 恒 `Active`（运行时铸造一个受限账户
    /// 等于变相放宽，收紧是 `account.status` 的事）；market_type 恒
    /// `Prediction`（0.3 唯一有插件的市场类型，与文件缺省一致）。调用方从
    /// 插件声明传入凭据变量名并与身份一起落盘；值仍由
    /// `market.credentials.set` 写入，永不进入账户请求或响应。
    /// 无 wired store 的内核（回测、多数进程内测试）
    /// 拒绝 —— 同 venue.set 的 "persistence is disabled" 文案形状。
    ///
    /// venue 名的注册校验（plan-first）是调用方的职责 —— 编译进来的插件注册
    /// 表在 IPC 层，市场无关的 core 看不见（同 [`Self::set_account_venue_persisting`]）。
    pub fn create_account_persisting(
        &mut self,
        id: &crate::account::AccountId,
        name: Option<&str>,
        venue: Option<&str>,
        credential_keys: crate::account::CredentialKeys,
        audit: (&str, &str),
        now_ms: i64,
    ) -> CoreResult<()> {
        use crate::schema::ACCOUNT_CREATE_NOTE;
        let (actor, reason) = audit;
        // Reserved name first — BEFORE the empty-id check, so the refusal
        // names the contract, not the spelling (`"default"` trimmed and
        // whitespace-padded variants land on the same reserved refusal).
        let trimmed = id.as_str().trim();
        if trimmed == crate::account::DEFAULT_ACCOUNT_ID {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.create: id `default` is reserved — the zero-config \
                 deployment and the active-cell fallback both own it; add your \
                 accounts under their own ids"
                    .to_string(),
            ));
        }
        if trimmed.is_empty() {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.create: id is empty — an account without an identity \
                 cannot be addressed or audited"
                    .to_string(),
            ));
        }
        let id = crate::account::AccountId::from(trimmed);
        // Existence (duplicate) with an honest refusal, before disk.
        if self.accounts.account(&id).is_some() {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                format!("account.create: account `{id}` already exists"),
            ));
        }
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.create: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store
            .save_account_create(id.as_str(), name, venue, &credential_keys)
            .map_err(|e| {
                CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!(
                        "account.create: persist failed, nothing changed: {}",
                        e.message
                    ),
                )
            })?;
        self.accounts.insert(crate::account::Account {
            id: id.clone(),
            name: name.unwrap_or(id.as_str()).to_string(),
            market_type: blitzkrieg_market_api::MarketType::Prediction,
            status: crate::account::AccountStatus::Active,
            credential_keys,
            venue: venue.filter(|v| !v.is_empty()).unwrap_or("").to_string(),
            trading_enabled: true,
            strategies: Vec::new(),
            rounds: Vec::new(),
            opening_equity: None,
            updated_at_ms: now_ms,
        })?;
        // A runtime mint on a locally-settling core gets the same seed a boot
        // account would have woken up with. Without this the strategy sizing
        // reads equity 0 and the scope never trades (`policy.skip: equity 0
        // below min_equity_usd`) — and no boot will ever repair it: the boot
        // seed (`seed_all`) is skipped wholesale once ANY account has a
        // journal, which an established deployment always does. LIVE is not
        // seeded: the venue's real cash is the balance, realigned from the
        // venue report. The journal row (kind Seed, ref `account.create`)
        // makes the funding a replayable boot fact for the NEXT boot.
        //
        // The journal only lands if the minted ledger has a journal PATH —
        // boot's `attach_journals` never sees accounts that did not exist at
        // boot, so the path is attached HERE. Without it the funding row stays
        // in the in-memory trail only and a restart wakes the account at zero
        // (生产 probe2 实锤: balance 1000 → restart → 0).
        let ledger = self.accounts.get_mut(&id)?;
        if let Some(worker) = self.async_persist.as_ref() {
            ledger.set_async_persist(std::sync::Arc::clone(worker));
        }
        if let Some(dir) = self.config.ledger_journal_dir.as_deref() {
            // issue #941: the journal file name carries the mode — a live
            // mint writes the live book, a dry mint writes the dry book; the
            // two never share a file.
            ledger.set_journal_path(std::path::Path::new(dir).join(
                AccountLedgers::journal_file_name(self.config.mode.may_trade(), id.as_str()),
            ));
        }
        if self.config.mode.settles_locally()
            && self.config.dry_seed_balance > rust_decimal::Decimal::ZERO
        {
            ledger.fund(self.config.dry_seed_balance, "account.create");
        }
        // The plane is derived state of the account book: a runtime mint must
        // extend it NOW, or the new tenant's discovery reads `Silent`
        // (`market/host.rs` — the venue is not "configured" until an account
        // names it) for the whole session and never pulls a round market.
        self.sync_family_feed_from_accounts();
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            name = %name.unwrap_or(id.as_str()),
            venue = %venue.unwrap_or(""),
            reason = %reason,
            "account created — ACTIVE prediction account minted and persisted; \
             plugin credential names attached (values ride market.credentials.set) \
             ({ACCOUNT_CREATE_NOTE})",
        );
        Ok(())
    }

    /// `account.remove`（账户簿运行时增删的删半）：账户离开内存 AND
    /// SQLite store，同一事务姿态。拒绝面：账簿的最后一个账户（空簿会让
    /// 下一次 boot 拒载，删掉它是删库式脚枪）；仍有 open position 的账户
    /// （钱不能变成不可寻址的）；未知 id 标准拒绝。`default` 只是普通账户
    /// —— 所有账户都可删（用户裁决：绑定只在建户时绑定、编辑面已收，
    /// 删户重建是绑定变更的唯一出口；零配置的 default 由下一次 boot 的
    /// 缺文件/缺行路径重新派生）。被删的是进程级 active 账户时自动回切
    /// 剩余账户的第一个（会话级切换器在下次读时照簿解析）。
    pub fn remove_account_persisting(
        &mut self,
        id: &crate::account::AccountId,
        actor: &str,
        reason: &str,
    ) -> CoreResult<()> {
        use crate::schema::ACCOUNT_REMOVE_NOTE;
        // The LAST account stays: an empty book fails the next boot's parse,
        // so retiring it would be a delete-the-deployment footgun. Every id
        // is otherwise fair game — `default` included (the zero-config
        // fallback re-derives on the next boot when the rows lack a
        // `default` account). Existence refuses first, with the standard
        // unknown-account error.
        self.accounts.require(id)?;
        if self.accounts.account_list().len() <= 1 {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "account.remove：`{id}` 是账户簿里最后一个账户——至少要保留一个账户 \
                     （下一次启动会拒绝空账户簿；确要清空部署请先用 blitzkrieg backup 存档，\
                     再移除 data/blitzkrieg.sqlite）"
                ),
            ));
        }
        // Open positions pin the account: retiring it would leave inventory
        // with no book, no ledger and no close path — money must not become
        // unaddressable.
        let open = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| &p.account_id == id)
            .count();
        if open > 0 {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "account.remove：`{id}` 还有 {open} 笔未平持仓——请先平仓 \
                     （删掉的账户不带走任何库存，钱必须始终有簿可归）"
                ),
            ));
        }
        let Some(store) = self.store.as_deref() else {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                "account.remove: no accounts config path configured — \
                 persistence is disabled for this core (backtests and \
                 in-process tests); nothing was applied"
                    .to_string(),
            ));
        };
        store.remove_account(id.as_str()).map_err(|e| {
            CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "account.remove：账户簿落盘失败，两个存储都没有改动：{}",
                    e.message
                ),
            )
        })?;
        // Journal 收尾（现金流水卡与任何账户对不上的根因修复）：把该账户的
        // 磁盘流水文件删掉，内存 trail 同步清空。同名 id 的下一次
        // `account.create` 是新账本，不是老账户续弦 —— 留着旧文件，下一次
        // boot 的 attach_journals 会把上一世的成交流水整表回放进来（生产
        // kalshi 实锤：6 轮建/删叠出 6 笔幽灵 seed@account.create，Σamount
        // 比真实余额多 5000）。删文件失败则整体拒绝 —— 此时 SQLite store
        // 已收下了删除（persist 先行的代价），但内存未动、旧 journal 还在，
        // 重试一次即可收敛；拒绝的消息如实告知。
        //
        // issue #941：dual-ledger 起一个账户有两份按 mode 命名的流水 +
        // 升级期可能还挂着旧单文件 —— remove 一次清全部三个名字（缺席是
        // 合法 no-op），否则「删了 dry 留着 live」在下次 boot 复活半本账。
        // legacy 文件的删除失败不拒绝（它本就不在当前交易路径上，只是
        // 考古遗留——下次 boot 的退役步兜底），由 warn 交代。
        for name in [
            crate::account::AccountLedgers::journal_file_name(true, id.as_str()),
            crate::account::AccountLedgers::journal_file_name(false, id.as_str()),
            format!("{}.journal.jsonl", id.as_str()),
        ] {
            if let Some(dir) = self.config.ledger_journal_dir.as_deref() {
                let path = std::path::Path::new(dir).join(&name);
                let archaeology = name.ends_with(".journal.jsonl");
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) if archaeology => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %e,
                            "issue 941: legacy journal cleanup failed at account.remove — non-trading-path archaeology remains"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %e,
                            "account.remove: journal file delete failed"
                        );
                        if !self.accounts.get_mut(id)?.retire_journal_file() {
                            return Err(CoreError::new(
                                CoreErrorCode::InvalidParams,
                                format!(
                                    "account.remove：`{id}` 的流水文件删除失败 —— 账户行已从 \
                                     SQLite 删除，但内存未动，旧流水文件还在；请重试一次，\
                                     问题持续请检查 data/ledger/ 的写权限"
                                ),
                            ));
                        }
                        return Err(CoreError::new(
                            CoreErrorCode::InvalidParams,
                            format!(
                                "account.remove：`{id}` 的流水文件 {name} 删除失败（{e}）—— 账户行已从 SQLite 删除，但内存未动，旧流水文件还在；请重试一次"
                            ),
                        ));
                    }
                }
            }
        }
        if !self.accounts.get_mut(id)?.retire_journal_file() {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "account.remove：`{id}` 的流水文件删除失败 —— 账户行已从 SQLite \
                     删除，但内存未动，旧流水文件还在；请重试一次，问题持续 \
                     请检查 data/ledger/ 的写权限"
                ),
            ));
        }
        // issue 723: the bound venues' evidence cursors die with the ledger —
        // a same-name re-create is a NEW journal generation with its own seq
        // space, and the previous generation's row numbers must never judge
        // it (a cursor past every seq the new ledger will ever issue reads
        // booked as 0 forever). Collected BEFORE the book shrinks: the
        // venue→account resolution reads the very binding this remove ends.
        let orphaned_venues: Vec<String> = self
            .venue_fact_cursor
            .keys()
            .filter(|v| self.venue_cash_account(v.as_str()).as_ref() == Some(id))
            .cloned()
            .collect();
        self.accounts.remove(id)?;
        for v in orphaned_venues {
            self.venue_fact_cursor.remove(&v);
        }
        // #1045: 入场闸门纯内存、按账户一份——账户撤销时同步摘除其闸门，
        // 不留同名 id 重建后继承的悬空闸门。不碰账本任何数字。
        self.clear_account_gate(id.as_str());
        self.accounts.repair_active_after_removal(id);
        // 显示账户配置化: the removal must not orphan the display pointer —
        // the delete above removes the `accounts` row; a `kernel_meta`
        // `display_account` cell that still names it is filtered by the
        // next boot's loader (dangling → active), and the memory cell
        // re-derives through the SAME fallback now
        // (`repair_display_after_removal`) so the live snapshot never names
        // a removed account.
        self.accounts.repair_display_after_removal(id);
        // The plane is derived state of the account book: dropping the
        // account from memory/disk while its `account:{id}` ref survives
        // leaves the venue "configured" with a live family nobody owns — the
        // refcount can never reach zero because the owner no longer exists to
        // release it.
        self.sync_family_feed_from_accounts();
        tracing::info!(
            target: "risk",
            actor = %actor,
            account = %id,
            reason = %reason,
            "account removed — identity and ledger retired, the active cell \
             re-activates the first surviving account when it named the \
             removed account; the display pointer re-derives the same way \
             when the displayed account left ({ACCOUNT_REMOVE_NOTE})",
        );
        Ok(())
    }
}
