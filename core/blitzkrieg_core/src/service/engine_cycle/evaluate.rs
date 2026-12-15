//! The Lua evaluation cycle and its replay fast path (#780): pure
//! move from `service/engine_cycle`.

use super::*;

impl Core {
    /// Shared wakeup handle notified whenever fresh market data lands.
    pub fn eval_notify(&self) -> std::sync::Arc<tokio::sync::Notify> {
        std::sync::Arc::clone(&self.eval_notify)
    }

    /// Wake the event-driven evaluation loop immediately.
    pub fn notify_eval(&self) {
        self.eval_notify.notify_one();
    }

    /// Run one evaluation cycle: engine produces entry orders, core places them.
    /// Entries go through the usual risk/capacity gates; rejections are skipped.
    /// A configured per-strategy cap (P-1.1) is checked before the order layer.
    /// Replay fast path: whether THIS cycle must run a real Lua evaluation —
    /// an engine input arrived since the last one (`fast_eval_wake`), a
    /// round-timing boundary the gates read is due (`fast_next_timing_ms`),
    /// or the fallback window elapsed. Between those, the same inputs
    /// reproduce the same output, so the call is skipped.
    /// Whether the core is still inside its cold-start entry warmup window.
    /// During warmup, market data, strategy state, and exits run normally,
    /// while new entry placements are suppressed.
    pub(super) fn in_startup_warmup(&self, now_ms: i64) -> bool {
        let warmup = self.config.startup_entry_warmup_ms;
        warmup > 0 && now_ms.saturating_sub(self.started_at_ms) < warmup
    }

    /// Whether this opening BUY falls inside the partial round already in
    /// progress when the process booted (`round_slot <= boot_slot`).
    pub(super) fn in_boot_partial_round(&self, req: &crate::model::OrderRequest) -> bool {
        if self.config.startup_entry_warmup_ms <= 0 || req.round_slot <= 0 {
            return false;
        }
        let dur = self
            .round_family_of_token(req.account_id.as_str(), &req.token_id)
            .max(1);
        let boot_slot = (self.started_at_ms.div_euclid(1_000) / dur) * dur;
        req.round_slot <= boot_slot
    }

    /// Whether the session is in cold-start probe mode (active only when
    /// `startup_entry_warmup_ms > 0`, before the first win and within the
    /// first `COLD_START_PROBE_TRADES` closed trades).
    pub(crate) fn in_cold_start_probe(&self) -> bool {
        self.config.startup_entry_warmup_ms > 0
            && self.cold_start_wins == 0
            && self.cold_start_closed_trades < crate::service::COLD_START_PROBE_TRADES
    }

    /// Strategies allowed to open new positions during cold-start probe mode:
    /// steady mid-band makers plus pair-arb and hedge strategies.
    pub(super) fn is_cold_start_probe_allowed(strategy: &str) -> bool {
        crate::position::is_hedge_strategy(strategy)
            || strategy.starts_with("pair_")
            || matches!(
                strategy,
                "steady_consensus_5m_maker" | "calm_favorite_5m_maker" | "steady_anchor_5m_maker"
            )
    }

    /// Cold-start shield gate for non-close opening BUY entries (exempting
    /// `is_hedge_taker_rescue`). Returns the rejection bucket name if blocked.
    pub(super) fn cold_start_entry_block_reason(
        &mut self,
        req: &crate::model::OrderRequest,
        now_ms: i64,
    ) -> Option<&'static str> {
        if self.config.startup_entry_warmup_ms <= 0
            || req.side != crate::model::Side::Buy
            || crate::risk::is_close_intent(&req.internal_key)
        {
            return None;
        }
        if let Some(&until) = self
            .cold_start_cooldown_until_ms
            .get(req.account_id.as_str())
        {
            if now_ms < until {
                return Some("cold_start.early_loss_cooldown");
            }
            self.cold_start_cooldown_until_ms
                .remove(req.account_id.as_str());
        }
        if self.in_boot_partial_round(req) {
            return Some("cold_start.partial_boot_round");
        }
        // When Smart Routing (`auto_route`) is active, it already selects the
        // regime-appropriate strategy pool (and may disable `steady_*`/`calm_*`
        // in defensive/divergence regimes); blocking all other strategies here
        // causes a 100% entry deadlock. Keep the 0.50x probe size scale active.
        if self.in_cold_start_probe()
            && !self.spot_panic_guard.auto_route_enabled()
            && !Self::is_cold_start_probe_allowed(&req.strategy)
        {
            return Some("cold_start.probe_strategy_filter");
        }
        None
    }

    pub(super) fn fast_eval_due(&self, now_ms: i64) -> bool {
        self.fast_path.fast_eval_wake
            || now_ms >= self.fast_path.fast_next_timing_ms
            || now_ms - self.fast_path.fast_last_eval_ms >= FAST_EVAL_FALLBACK_MS
    }

    /// Event-driven live evaluation: whether this live/dry kernel may skip
    /// the Lua call on a quiet tick at all — the switch is on, no replay
    /// scheduling owns the cycle, shadow evolution is off (its cadence rides
    /// real evaluations), and an engine is installed. Strategies that read
    /// `now_ms` still wake on every input change and every whole-second edge
    /// via `live_eval_due`, so they do not need sub-second busy-polling.
    pub(crate) fn live_event_eval_engaged(&self) -> bool {
        self.config.event_driven_eval
            && !self.replay_sched()
            && !self.shadow_evolution.is_enabled()
            && self.engine.is_some()
    }

    /// Event-driven live evaluation: whether THIS cycle must call Lua. Must
    /// be asked after the cycle's host pushes (equity, accounts, positions,
    /// pair views) landed in the engine. True when an engine input changed
    /// since the last real evaluation, the unix second moved on (every
    /// integer-second round-clock field a strategy reads — `time_left_sec`,
    /// the slot, the age — can only change at a second boundary: round
    /// starts and expiries are whole seconds), a book crossed the freshness
    /// limit, or the last real evaluation emitted exits / pair declarations.
    fn live_eval_due(&self, now_ms: i64) -> bool {
        let fp = self
            .engine
            .as_ref()
            .map(|e| e.inputs_fingerprint())
            .unwrap_or(u64::MAX);
        let second = |t: i64| t.saturating_sub(1).div_euclid(1000);
        self.fast_path.live_force_eval
            || fp != self.fast_path.live_eval_fingerprint
            || second(now_ms) != second(self.fast_path.fast_last_eval_ms)
            || now_ms >= self.fast_path.live_next_stale_ms
    }

    /// The per-cycle host pushes every evaluation (real or replayed) makes
    /// before the engine judges anything: the account books, trading and
    /// freeze switches, venue bindings, the held-position view and the pair
    /// views. Shared by the event-driven gate so its fingerprint sees THIS
    /// cycle's values.
    fn push_engine_cycle_inputs(&mut self, now_ms: i64) {
        let held_view = self.held_position_view();
        let pair_views = self.cycle_pair_views();
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        engine.set_equity_usd(self.accounts.active_ledger().balance());
        engine.set_hedge_max_order_notional(self.hedge_config.max_order_notional_usd);
        for a in self.accounts.account_list() {
            let id = a.id.as_str();
            let (equity, available) = self
                .accounts
                .ledger_of(&a.id)
                .map(|l| (l.balance(), l.available()))
                .unwrap_or_default();
            engine.set_account_equity(id, equity);
            engine.set_account_available(id, available);
            engine.set_account_max_order_notional(id, self.risk.per_order_cap(id));
            engine.set_account_max_position_size(
                id,
                self.risk.account_limits(id).max_position_size.value(),
            );
            engine.set_account_trading(id, a.trading_enabled);
            engine.set_account_venue(id, &a.venue);
            let blocked = self.account_gates.get(id).is_some_and(|g| {
                g.blocked
                    && g.reason_kind != crate::service::GateReason::AccountBreaker
                    && g.expires_at_ms.is_none_or(|expires| now_ms < expires)
            });
            engine.set_account_frozen(id, blocked);
        }
        engine.set_positions_view(held_view);
        engine.set_pair_views_snapshot(pair_views);
    }

    /// RFC 568 阶段一：本周期每策略的配对簿视图快照（owner 过滤在 Core 侧做完
    /// —— 实例主账户 + arb 腿账户白名单）。
    fn cycle_pair_views(&self) -> Vec<crate::pair::PairView> {
        if self.pair_book.is_empty() {
            return Vec::new();
        }
        self.engine
            .as_ref()
            .map(|e| {
                e.hosted()
                    .iter()
                    .filter(|s| s.enabled)
                    .map(|s| {
                        let mut accounts: HashSet<String> = HashSet::new();
                        accounts.insert(s.account_id.clone());
                        if let Some(ls) = s.strategy.arb_leg_accounts() {
                            accounts.extend(ls.iter().cloned());
                        }
                        (s.strategy.name().to_string(), accounts)
                    })
                    .collect::<Vec<(String, HashSet<String>)>>()
            })
            .unwrap_or_default()
            .into_iter()
            .flat_map(|(name, accounts)| self.pair_views_for(&name, &accounts))
            .collect()
    }

    pub fn engine_evaluate(&mut self, now_ms: i64) -> usize {
        if self.engine.is_none() {
            return 0;
        }
        // issue #848: a naked pair leg's completion re-entry is re-signallable —
        // the release must land BEFORE either submission path reads the gate
        // (the quiet-tick replay below re-submits the standing candidates
        // through the same engine gate), so the gap-fill cycle that follows
        // the first leg's fill sees the token open.
        self.release_pair_completion_counterparts();
        self.stats.evaluations += 1;
        // Replay fast path: a quiet tick skips the Lua call entirely. Between
        // engine inputs (book/top/spot/rollover — the dirty wake) the only
        // strategy inputs that move are the round clock's integer-second
        // fields, and their gate verdicts cannot flip inside the open
        // interval the boundary wake (`fast_next_timing_ms`) covers; the
        // fallback bounds anything the boundary does not model to 2 s.
        // The evaluations COUNTER still advances every cycle: the sparse-
        // cadence contract (`sparse_stream_evaluates_every_due_cycle`) pins
        // the scheduled cycle count, not the wall cost of one cycle.
        // #390: the nofast replay runs the same gates through
        // `replay_scheduling` — the strategy surface it observes (signals,
        // fills, trades) is identical, and the eval-call health counter is
        // host diagnostic, not replay semantics.
        if self.replay_sched() && !self.shadow_evolution.is_enabled() && !self.fast_eval_due(now_ms)
        {
            // Issue #390 (replay nofast): a QUIET cycle. The base walk ran a
            // full Lua collection here and re-submitted its suggestions into
            // the kernel-side gates; this cycle re-runs the STANDING
            // suggestions of the last real evaluation through the SAME
            // kernel-side pipeline instead — the gate/counter/log/placement
            // stream is reproduced cycle for cycle without the Lua call
            // (see `engine_replay_cycle`). A stable-phase cache answers with
            // orders; an unstable one (a phase transition the last real
            // evaluation introduced — a latch fired, an emission consumed)
            // refuses, and THIS cycle runs a real evaluation: the base's
            // next collection would collect the post-transition output.
            // The wake flags stay armed either way: a quiet cycle consumes
            // neither the input wake nor the timing boundary — both belong
            // to the next REAL evaluation.
            if let Some(orders) = self.engine_replay_cycle(now_ms) {
                return orders;
            }
        }
        // Event-driven live evaluation: the same quiet-cycle replay on the
        // live/dry kernel, gated by the input fingerprint + whole-second
        // clock instead of the replay scheduler's virtual deadlines.
        let live_gated = self.live_event_eval_engaged();
        if live_gated {
            self.push_engine_cycle_inputs(now_ms);
            if !self.live_eval_due(now_ms)
                && let Some(orders) = self.engine_replay_cycle_with(now_ms, true)
            {
                return orders;
            }
        }
        if self.replay_sched() {
            // A real evaluation consumes the wake; the timing boundary is
            // recomputed after the engine borrow ends (below).
            self.fast_path.fast_eval_wake = false;
            self.fast_path.fast_last_eval_ms = now_ms;
            self.fast_path.fast_next_timing_ms = i64::MAX;
        }
        // Shadow Evolution: evaluate FIRST so any applied hot-swap is in force
        // for this very cycle's order decision (next-tick semantics, no restart).
        self.shadow_evolution_evaluate(now_ms);
        // E13: the 72h DEEP round rides the same cadence, so a long-running
        // process re-anchors its variant sets (compound mutants) without an
        // operator. The check itself is one comparison per cycle.
        self.shadow_evolution_maybe_cycle(now_ms);
        // #390: read before the engine borrow opens (the re-arm below uses it
        // while `engine` is still mutably borrowed).
        let replay_sched = self.replay_sched();
        // The position snapshot strategies see via `bk.holdings()` — built
        // before the engine borrow opens (same once-per-cycle cadence as the
        // equity push below).
        let held_view = self.held_position_view();
        // RFC 568 阶段一：本周期每策略的配对簿视图快照（owner 过滤在 Core
        // 侧做完 —— 实例主账户 + arb 腿账户白名单，与 holdings 视图拓宽同
        // 形）。也在引擎借用打开前构建；策略层经 `bk.arb.pairs()` 只读
        // （最终一致，附注 2）。
        let pair_views = self.cycle_pair_views();
        let engine = self.engine.as_mut().expect("engine present");
        // #202: the equity-relative sizing is a percentage of the account, and
        // the account is the ledger — pushed here, once per cycle, so a ticket
        // can never be sized against a balance the process no longer has.
        // E28: the legacy scalar mirrors the ACTIVE account's book; the
        // per-scope pushes below carry every configured account's own book,
        // trading switch, and venue binding, so each scope sizes/gates
        // against ITS account. (§9.4: the kernel drives strategies; per-
        // account routing happens when each order passes through the gates.)
        engine.set_equity_usd(self.accounts.active_ledger().balance());
        engine.set_hedge_max_order_notional(self.hedge_config.max_order_notional_usd);
        for a in self.accounts.account_list() {
            let id = a.id.as_str();
            let (equity, available) = self
                .accounts
                .ledger_of(&a.id)
                .map(|l| (l.balance(), l.available()))
                .unwrap_or_default();
            engine.set_account_equity(id, equity);
            engine.set_account_available(id, available);
            engine.set_account_max_order_notional(id, self.risk.per_order_cap(id));
            engine.set_account_max_position_size(
                id,
                self.risk.account_limits(id).max_position_size.value(),
            );
            engine.set_account_trading(id, a.trading_enabled);
            engine.set_account_venue(id, &a.venue);
            // #1045: the engine mirror is fed by the single in-memory gate,
            // borrowed at field level (disjoint from `engine`'s mutable borrow
            // of self.engine).
            let blocked = self.account_gates.get(id).is_some_and(|g| {
                g.blocked
                    && g.reason_kind != crate::service::GateReason::AccountBreaker
                    && g.expires_at_ms.is_none_or(|expires| now_ms < expires)
            });
            engine.set_account_frozen(id, blocked);
        }
        engine.set_positions_view(held_view);
        // 视图落引擎的 per-cycle 快照（evaluate 的 ctx 构造从这取）。
        engine.set_pair_views_snapshot(pair_views);
        // Event-driven live evaluation: the inputs this real evaluation sees
        // (read after the pushes, before Lua — placements this cycle makes
        // bump the epoch and so force one more real evaluation).
        self.fast_path.live_eval_fingerprint = engine.inputs_fingerprint();
        self.fast_path.live_next_stale_ms = engine.next_book_stale_ms(now_ms).unwrap_or(i64::MAX);
        if !replay_sched {
            self.fast_path.fast_last_eval_ms = now_ms;
        }
        self.stats.lua_evaluations += 1;
        let orders = engine.evaluate(now_ms);
        // Replay fast path: recompute when the round-timing verdict can next
        // flip — quiet ticks skip the Lua call until then (or the fallback
        // beat, or a new engine input). #390: nofast replay re-arms the same
        // boundary. (`replay_sched` was read before the engine borrow opened.)
        if replay_sched {
            self.fast_path.fast_next_timing_ms =
                engine.next_timing_boundary_ms(now_ms).unwrap_or(i64::MAX);
        }
        // E30 (§6.3): drain the sandbox poison alerts now; each is raised as
        // ONE RISK_ALERT after the engine borrow ends below — the message
        // names the strategy, the sandbox itself refuses every later call
        // from it, and the kernel keeps running (a poisoned strategy is
        // quarantined, not a crash).
        // #363: the round timing this cycle was judged against, copied out
        // while the engine borrow is alive so the policy facts below do not
        // extend it (the engine reference must end before `self.emit`).
        let policy_time_left_sec = engine.last_time_left_sec();
        let poison_alerts = engine.drain_poison_alerts();
        for (name, alert) in &poison_alerts {
            tracing::error!(strategy = %name, %alert, "lua strategy poisoned; all further calls refused");
        }
        // Close intents produced by strategies this cycle join the SAME exit
        // submission path as policy exits (handled in run_exit_checks).
        //
        // issue #963: on a LIVE kernel those intents submit THIS cycle,
        // before the entry loop below places anything — an exit signal must
        // not wait a full maintenance interval behind the very entries it
        // races for liquidity (the maintenance pass's exit checks run before
        // the engine cycle, so the deferred path always lost the same-cycle
        // race). The submission itself happens right after the engine borrow
        // ends, ahead of `arb_precheck_filter` and the placement loop.
        // Replays keep the deferred path: the #390 scheduling shape pins the
        // exit pass to the tick, and the merged pass's output must stay
        // byte-identical.
        let drained_exits = engine.drain_strategy_exits();
        let pending_breaks = if replay_sched {
            Vec::new()
        } else {
            engine.drain_pending_breaks()
        };
        engine.tally_blocked();
        // E2-b: an honoured gate exemption is always logged (and counted), so an
        // opt-out is auditable rather than a silent hole in the entry gates.
        for rec in engine.take_exemptions() {
            tracing::info!(target: "strategy", "{}", rec.audit_line());
        }
        // RFC 568 阶段一：A≠B 拒绝回执与配对声明都在引擎借用内先收下来
        // （回执 → APPLICATION 事件、声明 → precheck 过闸后 declare，都在
        // 借用结束后 —— 与 poison_alerts 的先收后发同一模式）。
        let pair_refusals = engine.take_pair_refusals();
        let pair_declarations = engine.take_pair_declarations();
        self.fast_path.live_force_eval = !drained_exits.is_empty()
            || !pending_breaks.is_empty()
            || !pair_refusals.is_empty()
            || !pair_declarations.is_empty();
        for (name, alert) in poison_alerts {
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::Internal,
                message: format!("lua strategy '{name}' poisoned: {alert}"),
            });
        }
        for o in &orders {
            self.stats.note_signal(o.account_id.as_str());
        }
        let mut tokens: Vec<(String, crate::model::OrderRequest)> = orders
            .into_iter()
            .map(|o| (o.token_id.clone(), o))
            .collect();
        // Cancel toxic-flow / regime-break resting BUY quotes emitted during
        // strategy evaluation on the SAME tick — ahead of exits and new entries.
        if !replay_sched {
            for (token, _price) in pending_breaks {
                let ids: Vec<String> = self
                    .ome
                    .live_for(&token, Side::Buy)
                    .into_iter()
                    .map(|o| o.order_id.clone())
                    .collect();
                for id in ids {
                    let _ = self.cancel(&id, now_ms);
                }
            }
        }
        // issue #963 (see the drain above): the live kernel submits this
        // cycle's strategy close intents HERE — ahead of every entry this
        // loop is about to place. The engine borrow ended above, so the exit
        // submission can take the core lock; ordering is the whole point.
        if replay_sched {
            self.strategy_exits.extend(drained_exits);
        } else {
            self.submit_strategy_exits_now(drained_exits, now_ms);
        }
        if self.in_startup_warmup(now_ms) {
            tokens.clear();
        }
        // ── RFC 568 阶段一（补钉 5 的消费侧）：A≠B 校验的拒绝回执 →
        // APPLICATION 错误事件（点名字段 pair.key）。订单路径照旧 —— 校验
        // 拒的是「声明」，不是腿（裸腿由 arb_precheck 的整组语义与内核去重
        // 兜底）；声明被拒 ⇒ 该腿不进 PairBook。
        for reason in pair_refusals {
            self.emit(Event::Error {
                error: CoreError::new(CoreErrorCode::InvalidParams, reason),
            });
        }
        // ── E-VA: the atomic-batch pre-reservation, judged BEFORE the first
        // leg's gate runs — the whole-cycle dimensions (credentials/scope,
        // RFC #541 hook B) plus the per-account pot dimension. Strategies
        // that declared `atomic_batch` (and sit in `virtual_limits`) reserve
        // their WHOLE batch against the virtual pot: an over-cap batch is
        // cancelled wholesale — zero legs placed, zero real reservations
        // taken — with the refusal bucketed through the existing
        // StrategyLimit accounting. Everything else (every shipped strategy,
        // every undeclared batch) finds no governed scope and skips
        // untouched.
        self.arb_precheck_filter(&mut tokens);
        // ── RFC 568 阶段一（补钉 3 的落点）：声明受理在 arb_precheck 过闸
        // 之后 —— 预检拒整批 ⇒ 不入账（凭证维度由预检管，声明不重复校验）；
        // 过闸 ⇒ 逐腿 declare 进 PairBook。存活判定直接用 precheck 后的
        // 幸存单集（strategy, 落账账户, token）三元组唯一对应一条腿：scope
        // 整组丢、策略丢、去重吞掉的声明都不入账（配对簿只记将要发生的事
        // 实的配对骨架）；经济身份 (asset, slot) 在 pair_declare_leg 里从腿
        // token 经 scanner 派生。
        if !pair_declarations.is_empty() {
            let survived: HashSet<(&str, &str, &str)> = tokens
                .iter()
                .map(|(_, req)| {
                    (
                        req.strategy.as_str(),
                        req.account_id.as_str(),
                        req.token_id.as_str(),
                    )
                })
                .collect();
            for d in &pair_declarations {
                if !survived.contains(&(
                    d.owner_strategy.as_str(),
                    d.leg_account.as_str(),
                    d.token_id.as_str(),
                )) {
                    continue;
                }
                self.pair_declare_leg(d, now_ms);
            }
        }
        if tokens.is_empty() {
            return 0;
        }
        // EV-ranked signal arbitration (live/dry): partition hedge legs first
        // (preserving exact relative order), then sort non-hedge opening BUY
        // candidates by descending fee-adjusted Asian Fair Value edge using a
        // strict-weak-ordering total key so scarce correlation slots go to the
        // highest-EV setup without violating sort transitivity.
        if !replay_sched && tokens.len() > 1 {
            let tl_sort = self
                .engine
                .as_ref()
                .map(|e| e.last_time_left_sec())
                .unwrap_or(0);
            let mut hedge_tokens = Vec::new();
            let mut ranked_non_hedge: Vec<(Decimal, usize, (String, crate::model::OrderRequest))> =
                Vec::new();
            for (idx, item) in tokens.into_iter().enumerate() {
                if crate::position::is_hedge_strategy(&item.1.strategy) {
                    hedge_tokens.push(item);
                } else {
                    let req = &item.1;
                    let edge = if req.side != crate::model::Side::Buy
                        || crate::risk::is_close_intent(&req.internal_key)
                    {
                        Decimal::ZERO
                    } else {
                        let is_up = matches!(
                            crate::service::parse_direction(&req.direction),
                            crate::model::SignalDirection::Up
                        );
                        let dur_sec =
                            self.round_family_of_token(req.account_id.as_str(), &req.token_id);
                        let l2_buy_px = if req.mode == crate::model::FillPolicy::Taker {
                            self.books
                                .get(&req.token_id)
                                .and_then(|b| b.buy_sweep_vwap(req.size))
                                .map_or(req.price, |(vwap, _)| req.price.max(vwap))
                        } else {
                            req.price
                        };
                        let fee_per_share = if req.mode == crate::model::FillPolicy::Maker {
                            Decimal::ZERO
                        } else {
                            crate::exit_policy::fee_schedule().fee_per_share(l2_buy_px)
                        };
                        let slip_per_share = if req.mode == crate::model::FillPolicy::Maker {
                            self.maker_markout
                                .expected_maker_adverse_cost(&req.strategy)
                        } else {
                            self.realized_slippage
                                .expected_taker_slippage(&req.strategy)
                        };
                        self.fair_value_engine
                            .estimate_fair_prob_for_duration(
                                &req.asset,
                                is_up,
                                req.round_slot,
                                dur_sec,
                                tl_sort,
                                now_ms,
                            )
                            .map_or(Decimal::ZERO, |est| {
                                est.fair_prob - (l2_buy_px + fee_per_share + slip_per_share)
                            })
                    };
                    ranked_non_hedge.push((edge, idx, item));
                }
            }
            ranked_non_hedge.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            tokens = hedge_tokens;
            tokens.extend(ranked_non_hedge.into_iter().map(|(_, _, item)| item));
        }
        let mut placed = 0;
        // Precompute per-intent execution policy verdicts indexed by token slot
        // (avoids per-intent HashMap String key formatting and hashing).
        let mut policy_verdicts: Vec<
            Option<
                Result<
                    crate::execution_policy::PolicyOutput,
                    crate::execution_policy::PolicyRefusal,
                >,
            >,
        > = if let Some(policy) = self.execution_policy.as_ref() {
            let open = self.positions.open_positions();
            tokens
                .iter()
                .map(|(_, req)| {
                    let account_id = req.account_id.as_str();
                    let req_is_hedge = crate::position::is_hedge_strategy(&req.strategy);
                    let live = open
                        .iter()
                        .filter(|p| p.account_id.as_str() == account_id)
                        .filter(|p| crate::position::is_hedge_strategy(&p.strategy) == req_is_hedge)
                        .filter(|p| p.expires_at_ms > now_ms)
                        .count() as u32;
                    let bal = self
                        .accounts
                        .ledger_of(&req.account_id)
                        .map(|l| l.balance())
                        .unwrap_or_default();
                    let facts = crate::execution_policy::PolicyInput {
                        available_balance: bal,
                        total_equity: bal,
                        open_positions: live,
                        current_price: req.price,
                        time_left_sec: policy_time_left_sec,
                        symbol: req.asset.clone(),
                        recent_pnl_1h: self
                            .positions
                            .recent_pnl_1h_for(req.account_id.as_str(), now_ms),
                        consecutive_losses: self.breaker.consecutive_losses(&req.strategy),
                    };
                    Some(crate::execution_policy::evaluate(
                        policy,
                        req.account_id.as_str(),
                        &facts,
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut cycle_placed: HashMap<(String, bool), u32> = HashMap::new();
        // Hoist invariant per-cycle round token list and clock outside the intent loop.
        let round_tokens = self
            .engine
            .as_ref()
            .map(|e| e.round_token_ids())
            .unwrap_or_default();
        let time_left_sec = self
            .engine
            .as_ref()
            .map(|e| e.last_time_left_sec())
            .unwrap_or(0);
        for (intent_idx, (token, mut req)) in tokens.into_iter().enumerate() {
            let name = req.strategy.clone();
            // ── #406: the zero/negative-price fail-closed guard — the FIRST
            // placement gate, before the policy arm. A strategy that names a
            // price <= 0 on an entry is a malformed intent (a prediction
            // market has no legal quote at or below zero), and every price
            // the ticket touches downstream DIVIDES by it: the policy's
            // budget shrink (`budget_usd / req.price`, service.rs Place arm)
            // is the earliest such division, and a zero price PANICKED the
            // process there (rust_decimal Division by zero) before the
            // arbitration Gate 1 price-band check — which would have refused
            // this intent — ever ran. Fail closed instead: the entry is
            // refused with its own counter and cause bucket, the process
            // keeps running, and the audit trail names the strategy.
            // Closing intents are exempt: an exit prices off the book and
            // position state, never off the strategy's entry quote, and a
            // held position must always be closable.
            if req.side == crate::model::Side::Buy && req.price <= Decimal::ZERO {
                tracing::error!(target: "strategy",
                    "entry rejected: strategy={name} cause=illegal.price token={} price={} — \
                     non-positive entry price is refused fail-closed (#406): it would divide \
                     by zero in sizing/policy/physics",
                    req.token_id, req.price);
                self.stats
                    .note_illegal_price_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                *acc.rejection_causes
                    .entry("illegal.price".to_string())
                    .or_default() += 1;
                continue;
            }
            // ── #363: account-level cooldown gate. A rule that returned
            // `Cooldown` last cycle parked the ACCOUNT here for N seconds:
            // every entry this account names is refused until the clock runs
            // out (the clock is the caller's — the rule states a duration,
            // the kernel owns the time). Expired entries are dropped on
            // sight, and nothing about exits is slowed: only entries.
            let is_hedge_taker_rescue = self.is_hedge_taker_rescue(&req);
            if is_hedge_taker_rescue {
                self.retire_resting_maker_for_hedge_rescue(&req, now_ms);
            }
            if !is_hedge_taker_rescue
                && let Some(cause) = self.cold_start_entry_block_reason(&req, now_ms)
            {
                let reject_key = format!("{name}|{cause}|{}", req.account_id);
                if self.entry_reject_logged.insert(reject_key) {
                    tracing::info!(
                        target: "strategy",
                        strategy = %name,
                        account = %req.account_id,
                        cause = %cause,
                        "entry rejected by cold-start shield"
                    );
                    if self.entry_reject_logged.len() > 512 {
                        self.entry_reject_logged.clear();
                    }
                }
                self.stats.note_place_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                *acc.rejection_causes.entry(cause.to_string()).or_default() += 1;
                continue;
            }
            if !is_hedge_taker_rescue
                && let Some(&until) = self.policy_cooldowns.get(req.account_id.as_str())
            {
                if until > now_ms {
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause=policy.cooldown account={} \
                         {}s left", req.account_id, (until - now_ms + 999) / 1000);
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                self.policy_cooldowns.remove(req.account_id.as_str());
            }
            // ── #363: the policy verdict for THIS intent (judged above, before
            // any gate). A Skip refuses here — the intent never reaches the
            // RiskGate, which is the only way a policy may touch an order: it
            // removes, never relaxes. A Place caps the ticket size.
            // Issue #966: when THIS cycle has already placed buys for the
            // account, the verdict is re-judged with the cycle-honest count
            // (live positions + already-placed buys) — the precomputed map
            // judged against the cycle-begin book alone, which is how
            // N same-millisecond intents all cleared a 2-cap backstop.
            let req_is_hedge = crate::position::is_hedge_strategy(&req.strategy);
            let already_placed = cycle_placed
                .get(&(req.account_id.as_str().to_string(), req_is_hedge))
                .copied()
                .unwrap_or(0);
            let verdict: Option<
                Result<
                    crate::execution_policy::PolicyOutput,
                    crate::execution_policy::PolicyRefusal,
                >,
            > = if is_hedge_taker_rescue {
                None
            } else if already_placed > 0 {
                match &self.execution_policy {
                    Some(policy) => {
                        let account_id = req.account_id.as_str();
                        let open = self.positions.open_positions();
                        let live = open
                            .iter()
                            .filter(|p| p.account_id.as_str() == account_id)
                            .filter(|p| {
                                crate::position::is_hedge_strategy(&p.strategy) == req_is_hedge
                            })
                            .filter(|p| p.expires_at_ms > now_ms)
                            .count() as u32;
                        let facts = crate::execution_policy::PolicyInput {
                            available_balance: self
                                .accounts
                                .ledger_of(&req.account_id)
                                .map(|l| l.balance())
                                .unwrap_or_default(),
                            total_equity: self
                                .accounts
                                .ledger_of(&req.account_id)
                                .map(|l| l.balance())
                                .unwrap_or_default(),
                            open_positions: live + already_placed,
                            current_price: req.price,
                            time_left_sec: policy_time_left_sec,
                            symbol: req.asset.clone(),
                            recent_pnl_1h: self
                                .positions
                                .recent_pnl_1h_for(req.account_id.as_str(), now_ms),
                            consecutive_losses: self.breaker.consecutive_losses(&req.strategy),
                        };
                        Some(crate::execution_policy::evaluate(
                            policy,
                            req.account_id.as_str(),
                            &facts,
                        ))
                    }
                    None => policy_verdicts.get_mut(intent_idx).and_then(Option::take),
                }
            } else {
                policy_verdicts.get_mut(intent_idx).and_then(Option::take)
            };
            match verdict {
                Some(Ok(crate::execution_policy::PolicyOutput::Skip { reason })) => {
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause=policy.skip reason={reason}");
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                Some(Ok(crate::execution_policy::PolicyOutput::Cooldown { seconds })) => {
                    let until = now_ms + seconds * 1000;
                    self.policy_cooldowns
                        .insert(req.account_id.to_string(), until);
                    // 禁止幽灵冻结：执行策略冷却同步写入带到期点的账户冻结门。
                    let _ = self.set_account_gate(
                        req.account_id.as_str(),
                        format!("execution policy cooldown ({seconds}s)"),
                        crate::service::GateReason::PolicyCooldown,
                        Some(until),
                        "policy",
                        now_ms,
                        None,
                    );
                    tracing::info!(target: "strategy",
                        "policy cooldown: account={} {}s (entries resume at {})",
                        req.account_id, seconds, until);
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                Some(Ok(crate::execution_policy::PolicyOutput::Place { budget_usd, .. })) => {
                    // The budget is an UPPER BOUND on the ticket, not a
                    // replacement for the sizing path: the engine's share band
                    // already decided `req.size`, and the policy only shrinks it
                    // when the shares cost more than the account's budget allows.
                    // With the shipped defaults the bound never bites (see the
                    // comment at the verdict map), so no existing order changes.
                    // #779: a tiny positive price passes the illegal-price
                    // guard but overflows `Decimal::div` (a panic that kills
                    // the trading task). Refuse the entry instead — the
                    // `shares < ONE` arm below emits no order.
                    let shares = match budget_to_shares(budget_usd, req.price) {
                        Some(shares) => shares,
                        None => {
                            tracing::warn!(target: "strategy",
                                "policy budget sizing overflow: strategy={name} account={} \
                                 internal_key={} budget={budget_usd} price={} — entry refused",
                                req.account_id, req.internal_key, req.price);
                            Decimal::ZERO
                        }
                    };
                    if shares >= Decimal::ONE && req.size > shares {
                        tracing::info!(target: "strategy",
                            "policy budget shrink: strategy={} account={} {} -> {shares} shares \
                             (budget {budget_usd} USD)",
                            name, req.account_id, req.size);
                        req.size = shares;
                    }
                    // A budget that cannot buy one whole share emits nothing:
                    // a 0-size order would only turn the refusal into a venue
                    // rejection (the #202 lesson, applied to the policy path).
                    if shares < Decimal::ONE {
                        tracing::info!(target: "strategy",
                            "entry rejected: strategy={name} cause=policy.skip reason=\
                             budget {budget_usd} USD cannot buy one share at {}",
                            req.price);
                        self.stats.note_place_rejected(req.account_id.as_str());
                        let acc = self
                            .strategy_accounting
                            .entry(strategy_acc_key(&name, req.account_id.as_str()))
                            .or_default();
                        acc.rejected += 1;
                        *acc.rejection_causes
                            .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                            .or_default() += 1;
                        continue;
                    }
                }
                Some(Err(refusal)) => {
                    // "account_id 缺失 → 拒绝下单": the policy could not judge
                    // this intent at all. Refuse loudly, never fall through to
                    // defaults.
                    tracing::warn!(target: "strategy",
                        "entry refused: strategy={name} account={} policy refusal: {}",
                        req.account_id, refusal.reason);
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                None => {}
            }
            // ── E25 (#331): arbitration BEFORE the E16 portfolio cap — this is
            // the seam Wave 0 planted. Every strategy intent is arbitrated
            // exactly once through the four gates; a Rejected suggestion never
            // reaches place()/OME, an Approved one is handed to the SAME path
            // as before. The gates reuse the existing implementations
            // (OrderIntent::validate / RiskGate / breakers / Ledger::reserve /
            // effective_stop_pct), so no threshold has two truths (§3.3).
            // E28 (§9.2): the intent is arbitrated in the account its own
            // request names — the pipeline's reserve lands in THAT book, not
            // the active one. The posture is judged before the request moves
            // into the intent.
            let account_id = req.account_id.clone();
            // Gate 2: runtime account gate (single verb). `permits_order` is
            // retired; config posture is derived into AccountGates at boot and
            // on every config write (`reconcile_config_gate_for`), so
            // `account_gate_permits` is the sole entry enforcement.
            let is_account_breaker_only =
                self.account_gate(req.account_id.as_str()).is_some_and(|g| {
                    g.blocked
                        && g.reason_kind == crate::service::GateReason::AccountBreaker
                        && g.expires_at_ms.is_none_or(|expires| now_ms < expires)
                });
            if !is_hedge_taker_rescue
                && !is_account_breaker_only
                && self.account_gate_permits(&req, now_ms).is_err()
            {
                self.stats.note_place_rejected(req.account_id.as_str());
                continue;
            }
            // Passive maker repricing guard: clamp opening passive BUY limits
            // strictly below live best_ask when the strategy opts into
            // passive_reprice so a 1-tick downward move does not fire tick-0
            // WouldCross Taker escalation.
            if req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req_is_hedge
            {
                self.apply_passive_reprice(&mut req);
            }
            // Smart Routing anti-adverse-selection execution upgrade:
            // on high-probability (>= 0.80) tight-spread (<= 0.02) directional
            // favorites, Polymarket taker fee is 0.08-0.40c while passive Maker
            // adverse selection costs 4-8c (-4.6% WR) and misses the strongest
            // winners. Cross immediately at live best_ask (bounded by spread & tail cap).
            if self.spot_panic_guard.auto_route_enabled()
                && req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req_is_hedge
            {
                self.apply_smart_route_execution_upgrade(&mut req, time_left_sec);
            }
            // Tiered early-entry, payoff-asymmetry, regime, total-equity drawdown,
            // lifecycle probation, and Fractional Kelly edge sizing.
            if (!replay_sched || self.spot_panic_guard.auto_route_enabled())
                && req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req_is_hedge
                && !self.apply_tiered_quant_sizing(
                    &mut req,
                    &name,
                    time_left_sec,
                    !replay_sched || self.spot_panic_guard.auto_route_enabled(),
                    now_ms,
                )
            {
                self.stats.note_place_rejected(req.account_id.as_str());
                continue;
            }
            // #1199: silent clamp to the account's per-order notional cap —
            // an over-cap ticket is SIZED DOWN to the cap instead of refused.
            // Rationale: a strategy that wants 8.60 on a 6.00 cap still
            // trades at 6.00; refusing outright throws the opportunity away.
            // This runs BEFORE `from_request`, so Gate 2's per-order cap arm
            // (`check_with_equity` inside `process_intent`) sees the already
            // clamped request and never fires on it (#1258 — the clamp used
            // to sit after the Rejected `continue`, where Gate 2's own
            // refusal made it unreachable dead code).
            if !is_hedge_taker_rescue
                && let Some(cap) = self.risk.per_order_cap(req.account_id.as_str())
            {
                let notional = req.price * req.size;
                if notional > cap {
                    // Floor to the venue's 2-dp share grid: truncation past
                    // the 2nd decimal costs at most 0.01 share and can never
                    // round UP past the cap.
                    let scaled = (cap / req.price) * rust_decimal::Decimal::from(100);
                    let capped = scaled.trunc() / rust_decimal::Decimal::from(100);
                    if capped > rust_decimal::Decimal::ZERO && capped < req.size {
                        tracing::warn!(target: "strategy",
                            strategy = %name,
                            account = %req.account_id,
                            "order notional {notional} clamped to per-order cap {cap} (size {} → {capped})",
                            req.size);
                        req.size = capped;
                    }
                }
            }
            // Market-Making Phase 0 shadow-only fail-closed gate: block opening
            // BUY entries for MarketMaking strategies while Slow-MM is in
            // learning/shadow mode (`!self.slow_mm.live_entries_allowed()`).
            if !replay_sched
                && !is_hedge_taker_rescue
                && let Err(e) = self.check_market_making_live_gate(&req)
            {
                let reject_key = format!("{name}|market_making_shadow_only|{}", req.account_id);
                if self.entry_reject_logged.insert(reject_key) {
                    tracing::warn!(target: "strategy",
                        strategy = %name,
                        account = %req.account_id,
                        reason = %e.message,
                        "entry refused: market making is in Phase 0 shadow-only mode");
                    if self.entry_reject_logged.len() > 512 {
                        self.entry_reject_logged.clear();
                    }
                }
                self.stats.note_place_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                *acc.rejection_causes
                    .entry("market_making.shadow_only".to_string())
                    .or_default() += 1;
                continue;
            }
            // Multi-modal capital & drawdown bulkhead isolation (30% Directional /
            // 30% MarketMaking / 40% Arbitrage): prevents one category's toxic-flow
            // blowout from spilling into sibling categories' principal.
            if !is_hedge_taker_rescue
                && req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && let Err(e) = self.check_risk_bulkhead(&req)
            {
                tracing::warn!(target: "strategy",
                    strategy = %name,
                    account = %req.account_id,
                    reason = %e.message,
                    "entry refused by risk bulkhead isolation");
                self.stats.note_place_rejected(req.account_id.as_str());
                continue;
            }
            let intent = crate::arbitration::StrategyIntent::from_request(req);
            let outcome = {
                // issue #983: systemic limits are per-account only — no
                // process-wide aggregates needed.
                // The PHYSICS projection needs the strategy's own doctrine:
                // a hold-to-settlement declaration widens the bound stop
                // (the wide containment width, not the 12% ladder).
                let strategy_holds_to_settlement = self
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.strategy_holds_to_settlement(&intent.request.strategy));
                // E28 (§9.3): the pipeline's reserve happens in THIS account's
                // book. An unknown account is refused — no implicit empty book,
                // ever (reverse acceptance C) — with the same Gate-2 accounting
                // as an arbitration rejection.
                let mut exit_cfg = self
                    .config
                    .positions
                    .account_exit
                    .get(account_id.as_str())
                    .cloned()
                    .unwrap_or_else(|| self.config.positions.exit.clone());
                self.config
                    .positions
                    .apply_cli_exit_overrides(&mut exit_cfg);
                match self.accounts.get_mut(&account_id) {
                    Err(e) => crate::arbitration::Outcome {
                        decision: crate::arbitration::Decision::Rejected {
                            reason: crate::arbitration::RejectReason::AccountLimit,
                            gate: crate::arbitration::GateId::Risk,
                            detail: e.message,
                        },
                        gates: Vec::new(),
                        latency_us: 0,
                    },
                    Ok(ledger) => {
                        // E28: the #202 equity is a percentage of THIS
                        // account's live balance, same rule as the submission
                        // path.
                        let equity = ledger.balance();
                        let mut ctx = crate::arbitration::IntentCtx {
                            round_tokens: &round_tokens,
                            risk: &self.risk,
                            breaker: &self.breaker,
                            ledger,
                            exit_cfg: &exit_cfg,
                            time_left_sec,
                            now_ms,
                            equity,
                            strategy_holds_to_settlement,
                            is_hedge_taker_rescue,
                        };
                        crate::arbitration::process_intent(&intent, &mut ctx)
                    }
                }
            };
            self.record_intent_decision(&intent, &outcome, now_ms);
            if let crate::arbitration::Decision::Rejected {
                reason,
                gate,
                detail,
                ..
            } = &outcome.decision
            {
                self.stats
                    .note_place_rejected(intent.request.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, intent.request.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                // Bucket through the EXISTING classifier over the gate's own
                // message, so the attribution vocabulary is the one place()
                // would have written — the rejection happened earlier, the
                // story an operator reads does not change (E9-c buckets).
                let cause = classify_rejection(&crate::model::CoreError::new(
                    crate::arbitration::reason_code(*reason),
                    detail.clone(),
                ));
                *acc.rejection_causes.entry(cause).or_default() += 1;
                // 2026-11-08 pre-release find: while a gate holds (loss
                // breaker, capacity, …) the strategy re-emits candidates every
                // tick and this identical INFO line ran at ~34-100 lines/s for
                // the whole episode. Log the EPISODE, not every tick: one line
                // per distinct (strategy, gate, reason, detail); the set is
                // bounded — past the cap it drains, degrading to the old
                // per-tick logging instead of unbounded memory.
                let reject_key = format!("{name}|{gate:?}|{reason:?}|{detail}");
                if self.entry_reject_logged.insert(reject_key) {
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause=arbitration gate={gate:?} reason={reason:?} detail={detail}");
                    if self.entry_reject_logged.len() > 512 {
                        self.entry_reject_logged.clear();
                    }
                }
                continue;
            }
            let mut req = intent.request;
            // E26 (§4.2): a systemic shrink rides the decision as MODIFIED —
            // the audit names the bound that bit; here the reduced size is
            // what gets placed. The pipeline never rewrote the request (the
            // suggestion's provenance stays exactly what the engine emitted),
            // so the shrink is applied at the one point that spends money.
            if let crate::arbitration::Decision::Modified {
                modification: crate::arbitration::Modification::SizeReduced { approved, .. },
                ..
            } = &outcome.decision
            {
                tracing::info!(target: "strategy",
                    "entry modified: strategy={name} systemic shrinks {} -> {approved} shares",
                    req.size);
                req.size = *approved;
            }
            // E16/#98 portfolio-level exposure cap (0 = off): the account's
            // total open commitment across ALL strategies is bounded too —
            // per-strategy caps partition it, but their sum needs its own
            // ceiling. The check ADDS a constraint; the RiskGate hard bounds
            // (kill switch, price band, per-order cap) are untouched.
            if !is_hedge_taker_rescue && let Err(reason) = self.portfolio_limit_ok(&req) {
                self.stats
                    .note_strategy_limit_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.limit_rejected += 1;
                *acc.rejection_causes
                    .entry("limit.portfolioNotionalCap".into())
                    .or_default() += 1;
                tracing::info!(target: "strategy", "entry rejected: strategy={name} cause=limit.portfolioNotionalCap reason={reason}");
                continue;
            }
            if !is_hedge_taker_rescue
                && let Some(limit) = self.config.strategy_limits.get(&name).cloned()
                && let Err(reason) = self.strategy_limit_ok(&req, &limit, now_ms)
            {
                // E9-c: the reason existed before but was discarded — bucket
                // it so operator tooling can answer "why did this strategy
                // stop placing?".
                let bucket = if reason.contains("position cap") {
                    "limit.positionCap"
                } else if reason.contains("notional cap") {
                    "limit.notionalCap"
                } else {
                    "limit.other"
                };
                self.stats
                    .note_strategy_limit_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.limit_rejected += 1;
                *acc.rejection_causes.entry(bucket.into()).or_default() += 1;
                continue;
            }
            // E-VA: the batch pre-check passed — HOLD this leg's virtual
            // quota before it spends anything real. A later per-order gate
            // may still refuse the leg: the Err arm below releases its keyed
            // reservation, and a placed leg keeps its hold until the order
            // state machine's terminal transition releases it.
            {
                let account_id = req.account_id.to_string();
                let strategy = req.strategy.clone();
                self.virtual_batch_commit(
                    &account_id,
                    &strategy,
                    &[(req.internal_key.clone(), req.price * req.size)],
                );
            }
            let placed_account = req.account_id.clone();
            let virtual_leg = if self
                .virtual_accounts
                .governed(placed_account.as_str(), &name)
            {
                Some((req.internal_key.clone(), req.price * req.size, req.side))
            } else {
                None
            };
            // RFC 568 阶段一：place 前回填 internal_key —— 声明腿与 OME 订单
            // 的事实钥匙挂钩（成交/死亡事件经它寻址回这条腿）。只对 BUY 入腿
            // 有意义（SELL 是退出，不入配对簿）；未声明的 token 是空操作。
            if req.side == Side::Buy {
                self.pair_bind_key(&name, placed_account.as_str(), &token, &req.internal_key);
            }
            // `entry_maker` doctrine: a pure-maker package's leg carries the
            // OME's never-escalate clock (`maker_timeout_ms < 0` — see
            // `escalation_delay_ms`); an unfilled quote rests to the round's
            // own end-of-life. An explicit Taker request (e.g. gap-fill-taker
            // stop-loss hedge) executes immediately with `maker_timeout = 0`.
            let maker_timeout = self.resolve_entry_maker_timeout(&req);
            match self.place(req, maker_timeout, now_ms) {
                Ok((_id, status)) => {
                    if status != OrderStatus::Rejected {
                        self.strategy_accounting
                            .entry(strategy_acc_key(&name, placed_account.as_str()))
                            .or_default()
                            .placed += 1;
                    }
                    if let Some(engine) = self.engine.as_mut() {
                        engine.note_scoped_strategy_order_placed(
                            placed_account.as_str(),
                            &name,
                            &token,
                        );
                    }
                    *cycle_placed
                        .entry((
                            placed_account.as_str().to_string(),
                            crate::position::is_hedge_strategy(&name),
                        ))
                        .or_default() += 1;
                    placed += 1;
                }
                Err(err) => {
                    // E-VA: a refused leg never rests — release the keyed
                    // virtual hold its batch took, so the pot reflects only
                    // commitments that actually exist.
                    if let Some((key, _notional, side)) = &virtual_leg
                        && *side == Side::Buy
                    {
                        self.virtual_accounts.release(
                            placed_account.as_str(),
                            &name,
                            key,
                            *_notional,
                        );
                    }
                    self.stats.note_place_rejected(placed_account.as_str());
                    let bucket = classify_rejection(&err);
                    // E9-c: attach the live reason text verbatim to the receipt
                    // log line so per-strategy accounting and logs tell the
                    // same story.
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause={bucket} reason={}",
                        err.message);
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, placed_account.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes.entry(bucket).or_default() += 1;
                }
            }
        }
        placed
    }

    /// Issue #390 (replay nofast): one QUIET evaluation cycle — the base
    /// walk's every-tick Lua collection replaced by a re-submission of the
    /// standing candidates through the SAME kernel-side pipeline
    /// (`engine.replay_candidates` → the shared submit half). Everything the
    /// base cycle produced from the re-collected suggestions — the
    /// `signals`/`place_rejected` counters, the per-strategy accounting and
    /// rejection buckets, the entry-rejected log lines, the gate verdicts and
    /// their placement instants — is reproduced cycle for cycle without the
    /// Lua call; the counters are the schedule's, not the wall cost's
    /// (mirroring `replay_credit_cycles`). Deliberately NOT touched: the eval
    /// wake flags (a quiet cycle consumes neither the input wake nor the
    /// timing boundary — both belong to the next REAL evaluation, whose
    /// Lua collection refreshes the staged set), the shadow-evolution cadence
    /// (a jumping driver is refused while it is enabled), and the eval-call
    /// health counters (host diagnostic, exempt host fields).
    /// Issue #390 (replay nofast): one QUIET evaluation cycle — the base
    /// walk's every-tick Lua collection replaced by a re-submission of the
    /// standing candidates through the SAME kernel-side pipeline
    /// (`engine.replay_candidates` → the shared submit half). Everything the
    /// base cycle produced from the re-collected suggestions — the
    /// `signals`/`place_rejected` counters, the per-strategy accounting and
    /// rejection buckets, the entry-rejected log lines, the gate verdicts and
    /// their placement instants — is reproduced cycle for cycle without the
    /// Lua call; the counters are the schedule's, not the wall cost's
    /// (mirroring `replay_credit_cycles`). Returns `None` when the staged
    /// set is not in a stable phase (the caller falls back to a real
    /// evaluation). Deliberately NOT touched: the eval wake flags (a quiet
    /// cycle consumes neither the input wake nor the timing boundary — both
    /// belong to the next REAL evaluation, whose Lua collection refreshes the
    /// staged set), the shadow-evolution cadence (a jumping driver is refused
    /// while it is enabled), and the eval-call health counters (host
    /// diagnostic, exempt host fields).
    pub(super) fn engine_replay_cycle(&mut self, now_ms: i64) -> Option<usize> {
        self.engine_replay_cycle_with(now_ms, false)
    }

    /// [`Self::engine_replay_cycle`] with the event-driven live variant:
    /// `live` additionally folds the replayed cycle's blocked verdicts into
    /// the gate tallies and logs its honoured exemptions — the two per-cycle
    /// side effects the every-tick live path produces after its Lua call
    /// (`tally_blocked` / `take_exemptions`), which the replay report never
    /// carried and so the replay variant keeps leaving alone.
    pub(super) fn engine_replay_cycle_with(&mut self, now_ms: i64, live: bool) -> Option<usize> {
        let held_view = self.held_position_view();
        let staged = self
            .engine
            .as_mut()
            .map(|e| {
                // #202: the same per-cycle equity push the real cycle makes,
                // so a replayed ticket is sized against the balance the
                // process has NOW. The per-scope mirrors ride along (the
                // replay book is single-default — the loop is one iteration,
                // byte-identical outcomes with the pre-scope shape).
                e.set_equity_usd(self.accounts.active_ledger().balance());
                e.set_hedge_max_order_notional(self.hedge_config.max_order_notional_usd);
                for a in self.accounts.account_list() {
                    let id = a.id.as_str();
                    let (equity, available) = self
                        .accounts
                        .ledger_of(&a.id)
                        .map(|l| (l.balance(), l.available()))
                        .unwrap_or_default();
                    e.set_account_equity(id, equity);
                    e.set_account_available(id, available);
                    e.set_account_max_order_notional(id, self.risk.per_order_cap(id));
                    e.set_account_max_position_size(
                        id,
                        self.risk.account_limits(id).max_position_size.value(),
                    );
                    e.set_account_trading(id, a.trading_enabled);
                    e.set_account_venue(id, &a.venue);
                    // #1045: the engine mirror is fed by the single in-memory gate,
                    // borrowed at field level (disjoint from `e`'s mutable borrow
                    // of self.engine).
                    let blocked = self.account_gates.get(id).is_some_and(|g| {
                        g.blocked
                            && g.reason_kind != crate::service::GateReason::AccountBreaker
                            && g.expires_at_ms.is_none_or(|expires| now_ms < expires)
                    });
                    e.set_account_frozen(id, blocked);
                }
                e.set_positions_view(held_view);
                let staged = e.replay_candidates(now_ms);
                if live && staged.is_some() {
                    e.tally_blocked();
                    for rec in e.take_exemptions() {
                        tracing::info!(target: "strategy", "{}", rec.audit_line());
                    }
                }
                staged
            })
            .unwrap_or_else(|| Some(Vec::new()))?;
        let orders = staged;
        if self.in_startup_warmup(now_ms) {
            return Some(0);
        }
        for o in &orders {
            self.stats.note_signal(o.account_id.as_str());
        }
        let mut tokens: Vec<(String, crate::model::OrderRequest)> = orders
            .into_iter()
            .map(|o| (o.token_id.clone(), o))
            .collect();
        // ── E-VA: the SAME whole-cycle pre-check the real cycle runs (issue
        // #390's parity rule: the nofast twin reproduces the base cycle's
        // kernel-side pipeline cycle for cycle). Ungoverned scopes
        // short-circuit before touching anything.
        self.arb_precheck_filter(&mut tokens);
        // The physics projection the base cycle judged (E25): refreshed for
        // THIS cycle's round clock by `replay_candidates`.
        let policy_time_left_sec = self
            .engine
            .as_ref()
            .map(|e| e.last_time_left_sec())
            .unwrap_or(0);
        let mut placed = 0;
        // #966 seam: per-account cycle-local placement tally so N same-millisecond
        // intents from one account see each other's placements in `open_positions`
        // (same-millisecond three-leg bypass root cause).
        let mut cycle_placed: HashMap<(String, bool), u32> = HashMap::new();
        for (token, mut req) in tokens {
            let name = req.strategy.clone();
            let is_hedge_taker_rescue = self.is_hedge_taker_rescue(&req);
            if is_hedge_taker_rescue {
                self.retire_resting_maker_for_hedge_rescue(&req, now_ms);
            }
            if !is_hedge_taker_rescue
                && let Some(cause) = self.cold_start_entry_block_reason(&req, now_ms)
            {
                let reject_key = format!("{name}|{cause}|{}", req.account_id);
                if self.entry_reject_logged.insert(reject_key) {
                    tracing::info!(
                        target: "strategy",
                        strategy = %name,
                        account = %req.account_id,
                        cause = %cause,
                        "entry rejected by cold-start shield"
                    );
                    if self.entry_reject_logged.len() > 512 {
                        self.entry_reject_logged.clear();
                    }
                }
                self.stats.note_place_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                *acc.rejection_causes.entry(cause.to_string()).or_default() += 1;
                continue;
            }
            let req_is_hedge = crate::position::is_hedge_strategy(&req.strategy);
            let already_placed = cycle_placed
                .get(&(req.account_id.as_str().to_string(), req_is_hedge))
                .copied()
                .unwrap_or(0);
            let policy = if is_hedge_taker_rescue {
                None
            } else {
                self.execution_policy.clone()
            };
            let policy_verdict = policy.map(|policy| {
                let account_id = req.account_id.as_str();
                let open = self.positions.open_positions();
                let live = open
                    .iter()
                    .filter(|p| p.account_id.as_str() == account_id)
                    .filter(|p| crate::position::is_hedge_strategy(&p.strategy) == req_is_hedge)
                    .filter(|p| p.expires_at_ms > now_ms)
                    .count() as u32;
                let facts = crate::execution_policy::PolicyInput {
                    available_balance: self
                        .accounts
                        .ledger_of(&req.account_id)
                        .map(|l| l.balance())
                        .unwrap_or_default(),
                    total_equity: self
                        .accounts
                        .ledger_of(&req.account_id)
                        .map(|l| l.balance())
                        .unwrap_or_default(),
                    open_positions: live + already_placed,
                    current_price: req.price,
                    time_left_sec: policy_time_left_sec,
                    symbol: req.asset.clone(),
                    recent_pnl_1h: self
                        .positions
                        .recent_pnl_1h_for(req.account_id.as_str(), now_ms),
                    consecutive_losses: self.breaker.consecutive_losses(&req.strategy),
                };
                crate::execution_policy::evaluate(&policy, req.account_id.as_str(), &facts)
            });
            match policy_verdict {
                Some(Ok(crate::execution_policy::PolicyOutput::Skip { reason })) => {
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause=policy.skip reason={reason}");
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                Some(Ok(crate::execution_policy::PolicyOutput::Cooldown { seconds })) => {
                    let until = now_ms + seconds * 1000;
                    self.policy_cooldowns
                        .insert(req.account_id.to_string(), until);
                    // 禁止幽灵冻结：执行策略冷却同步写入带到期点的账户冻结门。
                    let _ = self.set_account_gate(
                        req.account_id.as_str(),
                        format!("execution policy cooldown ({seconds}s)"),
                        crate::service::GateReason::PolicyCooldown,
                        Some(until),
                        "policy",
                        now_ms,
                        None,
                    );
                    tracing::info!(target: "strategy",
                        "policy cooldown: account={} {}s (entries resume at {})",
                        req.account_id, seconds, until);
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                Some(Ok(crate::execution_policy::PolicyOutput::Place { budget_usd, .. })) => {
                    // #779: a tiny positive price passes the illegal-price
                    // guard but overflows `Decimal::div` (a panic that kills
                    // the trading task). Refuse the entry instead — the
                    // `shares < ONE` arm below emits no order.
                    let shares = match budget_to_shares(budget_usd, req.price) {
                        Some(shares) => shares,
                        None => {
                            tracing::warn!(target: "strategy",
                                "policy budget sizing overflow: strategy={name} account={} \
                                 internal_key={} budget={budget_usd} price={} — entry refused",
                                req.account_id, req.internal_key, req.price);
                            Decimal::ZERO
                        }
                    };
                    if shares >= Decimal::ONE && req.size > shares {
                        tracing::info!(target: "strategy",
                            "policy budget shrink: strategy={} account={} {} -> {shares} shares \
                             (budget {budget_usd} USD)",
                            name, req.account_id, req.size);
                        req.size = shares;
                    }
                    if shares < Decimal::ONE {
                        tracing::info!(target: "strategy",
                            "entry rejected: strategy={name} cause=policy.skip reason=\
                             budget {budget_usd} USD cannot buy one share at {}",
                            req.price);
                        self.stats.note_place_rejected(req.account_id.as_str());
                        let acc = self
                            .strategy_accounting
                            .entry(strategy_acc_key(&name, req.account_id.as_str()))
                            .or_default();
                        acc.rejected += 1;
                        *acc.rejection_causes
                            .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                            .or_default() += 1;
                        continue;
                    }
                }
                Some(Err(refusal)) => {
                    tracing::warn!(target: "strategy",
                        "entry refused: strategy={name} account={} policy refusal: {}",
                        req.account_id, refusal.reason);
                    self.stats.note_place_rejected(req.account_id.as_str());
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, req.account_id.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes
                        .entry(crate::execution_policy::PolicyOutput::SKIP_BUCKET.into())
                        .or_default() += 1;
                    continue;
                }
                None => {}
            }
            // ── E25 (#331): the arbitration seam, identical to the real
            // cycle's (the gates reuse the existing implementations, so no
            // threshold has two truths).
            let account_id = req.account_id.clone();
            // Gate 2: runtime account gate (single verb). `permits_order` is
            // retired; config posture is derived into AccountGates at boot and
            // on every config write (`reconcile_config_gate_for`), so
            // `account_gate_permits` is the sole entry enforcement.
            let is_account_breaker_only =
                self.account_gate(req.account_id.as_str()).is_some_and(|g| {
                    g.blocked
                        && g.reason_kind == crate::service::GateReason::AccountBreaker
                        && g.expires_at_ms.is_none_or(|expires| now_ms < expires)
                });
            if !is_hedge_taker_rescue
                && !is_account_breaker_only
                && let Err(e) = self.account_gate_permits(&req, now_ms)
            {
                tracing::warn!(target: "strategy",
                    "entry refused: account={} gate refusal: {}",
                    account_id, e.message);
                self.stats.note_place_rejected(req.account_id.as_str());
                continue;
            }
            // Tiered early-entry, payoff-asymmetry, regime, total-equity drawdown,
            // lifecycle probation, and Fractional Kelly edge sizing (event-driven parity).
            if req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req_is_hedge
            {
                self.apply_passive_reprice(&mut req);
            }
            if self.spot_panic_guard.auto_route_enabled()
                && req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req_is_hedge
            {
                self.apply_smart_route_execution_upgrade(&mut req, policy_time_left_sec);
            }
            if (live || self.spot_panic_guard.auto_route_enabled())
                && req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req_is_hedge
                && !self.apply_tiered_quant_sizing(
                    &mut req,
                    &name,
                    policy_time_left_sec,
                    live || self.spot_panic_guard.auto_route_enabled(),
                    now_ms,
                )
            {
                self.stats.note_place_rejected(req.account_id.as_str());
                continue;
            }
            // #1199: silent clamp to the per-order notional cap — the SAME
            // seam as the real cycle above, for the same reason: it must run
            // BEFORE `from_request` so Gate 2 sees the clamped request
            // (#1258 — dead code where it sat after the Rejected `continue`).
            if !is_hedge_taker_rescue
                && let Some(cap) = self.risk.per_order_cap(req.account_id.as_str())
            {
                let notional = req.price * req.size;
                if notional > cap {
                    // Floor to the venue's 2-dp share grid: truncation past
                    // the 2nd decimal costs at most 0.01 share and can never
                    // round UP past the cap.
                    let scaled = (cap / req.price) * rust_decimal::Decimal::from(100);
                    let capped = scaled.trunc() / rust_decimal::Decimal::from(100);
                    if capped > rust_decimal::Decimal::ZERO && capped < req.size {
                        tracing::warn!(target: "strategy",
                            strategy = %name,
                            account = %req.account_id,
                            "order notional {notional} clamped to per-order cap {cap} (size {} → {capped})",
                            req.size);
                        req.size = capped;
                    }
                }
            }
            if live
                && !is_hedge_taker_rescue
                && let Err(e) = self.check_market_making_live_gate(&req)
            {
                let reject_key = format!("{name}|market_making_shadow_only|{}", req.account_id);
                if self.entry_reject_logged.insert(reject_key) {
                    tracing::warn!(target: "strategy",
                        strategy = %name,
                        account = %req.account_id,
                        reason = %e.message,
                        "replay entry refused: market making is in Phase 0 shadow-only mode");
                    if self.entry_reject_logged.len() > 512 {
                        self.entry_reject_logged.clear();
                    }
                }
                self.stats.note_place_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                *acc.rejection_causes
                    .entry("market_making.shadow_only".to_string())
                    .or_default() += 1;
                continue;
            }
            if !is_hedge_taker_rescue
                && req.side == crate::model::Side::Buy
                && !crate::risk::is_close_intent(&req.internal_key)
                && let Err(e) = self.check_risk_bulkhead(&req)
            {
                tracing::warn!(target: "strategy",
                    strategy = %name,
                    account = %req.account_id,
                    reason = %e.message,
                    "replay entry refused by risk bulkhead isolation");
                self.stats.note_place_rejected(req.account_id.as_str());
                continue;
            }
            let intent = crate::arbitration::StrategyIntent::from_request(req);
            let outcome = {
                let round_tokens = self
                    .engine
                    .as_ref()
                    .map(|e| e.round_token_ids())
                    .unwrap_or_default();
                // issue #983: systemic limits are per-account only — no
                // process-wide aggregates needed.
                // Same PHYSICS doctrine read as the real cycle: a
                // hold-to-settlement declaration widens the bound stop.
                let strategy_holds_to_settlement = self
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.strategy_holds_to_settlement(&intent.request.strategy));
                // E28 (§9.3): the reserve happens in THIS account's book.
                let mut exit_cfg = self
                    .config
                    .positions
                    .account_exit
                    .get(account_id.as_str())
                    .cloned()
                    .unwrap_or_else(|| self.config.positions.exit.clone());
                self.config
                    .positions
                    .apply_cli_exit_overrides(&mut exit_cfg);
                match self.accounts.get_mut(&account_id) {
                    Err(e) => crate::arbitration::Outcome {
                        decision: crate::arbitration::Decision::Rejected {
                            reason: crate::arbitration::RejectReason::AccountLimit,
                            gate: crate::arbitration::GateId::Risk,
                            detail: e.message,
                        },
                        gates: Vec::new(),
                        latency_us: 0,
                    },
                    Ok(ledger) => {
                        let equity = ledger.balance();
                        let mut ctx = crate::arbitration::IntentCtx {
                            round_tokens: &round_tokens,
                            risk: &self.risk,
                            breaker: &self.breaker,
                            ledger,
                            exit_cfg: &exit_cfg,
                            time_left_sec: policy_time_left_sec,
                            now_ms,
                            equity,
                            strategy_holds_to_settlement,
                            is_hedge_taker_rescue,
                        };
                        crate::arbitration::process_intent(&intent, &mut ctx)
                    }
                }
            };
            self.record_intent_decision(&intent, &outcome, now_ms);
            if let crate::arbitration::Decision::Rejected {
                reason,
                gate,
                detail,
                ..
            } = &outcome.decision
            {
                self.stats
                    .note_place_rejected(intent.request.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, intent.request.account_id.as_str()))
                    .or_default();
                acc.rejected += 1;
                let cause = classify_rejection(&crate::model::CoreError::new(
                    crate::arbitration::reason_code(*reason),
                    detail.clone(),
                ));
                *acc.rejection_causes.entry(cause).or_default() += 1;
                // 2026-11-08 pre-release find: while a gate holds (loss
                // breaker, capacity, …) the strategy re-emits candidates every
                // tick and this identical INFO line ran at ~34-100 lines/s for
                // the whole episode. Log the EPISODE, not every tick: one line
                // per distinct (strategy, gate, reason, detail); the set is
                // bounded — past the cap it drains, degrading to the old
                // per-tick logging instead of unbounded memory.
                let reject_key = format!("{name}|{gate:?}|{reason:?}|{detail}");
                if self.entry_reject_logged.insert(reject_key) {
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause=arbitration gate={gate:?} reason={reason:?} detail={detail}");
                    if self.entry_reject_logged.len() > 512 {
                        self.entry_reject_logged.clear();
                    }
                }
                continue;
            }
            let mut req = intent.request;
            if let crate::arbitration::Decision::Modified {
                modification: crate::arbitration::Modification::SizeReduced { approved, .. },
                ..
            } = &outcome.decision
            {
                tracing::info!(target: "strategy",
                    "entry modified: strategy={name} systemic shrinks {} -> {approved} shares",
                    req.size);
                req.size = *approved;
            }
            // E16/#98 portfolio-level exposure cap (0 = off).
            if !is_hedge_taker_rescue && let Err(reason) = self.portfolio_limit_ok(&req) {
                self.stats
                    .note_strategy_limit_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.limit_rejected += 1;
                *acc.rejection_causes
                    .entry("limit.portfolioNotionalCap".into())
                    .or_default() += 1;
                tracing::info!(target: "strategy", "entry rejected: strategy={name} cause=limit.portfolioNotionalCap reason={reason}");
                continue;
            }
            if !is_hedge_taker_rescue
                && let Some(limit) = self.config.strategy_limits.get(&name).cloned()
                && let Err(reason) = self.strategy_limit_ok(&req, &limit, now_ms)
            {
                let bucket = if reason.contains("position cap") {
                    "limit.positionCap"
                } else if reason.contains("notional cap") {
                    "limit.notionalCap"
                } else {
                    "limit.other"
                };
                self.stats
                    .note_strategy_limit_rejected(req.account_id.as_str());
                let acc = self
                    .strategy_accounting
                    .entry(strategy_acc_key(&name, req.account_id.as_str()))
                    .or_default();
                acc.limit_rejected += 1;
                *acc.rejection_causes.entry(bucket.into()).or_default() += 1;
                continue;
            }
            // E-VA: the batch pre-check passed — HOLD this leg's virtual
            // quota before it spends anything real. A later per-order gate
            // may still refuse the leg: the Err arm below releases its keyed
            // reservation, and a placed leg keeps its hold until the order
            // state machine's terminal transition releases it.
            {
                let account_id = req.account_id.to_string();
                let strategy = req.strategy.clone();
                self.virtual_batch_commit(
                    &account_id,
                    &strategy,
                    &[(req.internal_key.clone(), req.price * req.size)],
                );
            }
            let placed_account = req.account_id.clone();
            let virtual_leg = if self
                .virtual_accounts
                .governed(placed_account.as_str(), &name)
            {
                Some((req.internal_key.clone(), req.price * req.size, req.side))
            } else {
                None
            };
            // RFC 568 阶段一：place 前回填 internal_key —— 声明腿与 OME 订单
            // 的事实钥匙挂钩（成交/死亡事件经它寻址回这条腿）。只对 BUY 入腿
            // 有意义（SELL 是退出，不入配对簿）；未声明的 token 是空操作。
            if req.side == Side::Buy {
                self.pair_bind_key(&name, placed_account.as_str(), &token, &req.internal_key);
            }
            // `entry_maker` doctrine: a pure-maker package's leg carries the
            // OME's never-escalate clock (`maker_timeout_ms < 0` — see
            // `escalation_delay_ms`); an unfilled quote rests to the round's
            // own end-of-life. An explicit Taker request (e.g. gap-fill-taker
            // stop-loss hedge) executes immediately with `maker_timeout = 0`.
            let maker_timeout = self.resolve_entry_maker_timeout(&req);
            match self.place(req, maker_timeout, now_ms) {
                Ok((_id, status)) => {
                    if status != OrderStatus::Rejected {
                        self.strategy_accounting
                            .entry(strategy_acc_key(&name, placed_account.as_str()))
                            .or_default()
                            .placed += 1;
                    }
                    if let Some(engine) = self.engine.as_mut() {
                        engine.note_scoped_strategy_order_placed(
                            placed_account.as_str(),
                            &name,
                            &token,
                        );
                    }
                    *cycle_placed
                        .entry((
                            placed_account.as_str().to_string(),
                            crate::position::is_hedge_strategy(&name),
                        ))
                        .or_default() += 1;
                    placed += 1;
                }
                Err(err) => {
                    // E-VA: a refused leg never rests — release the keyed
                    // virtual hold its batch took, so the pot reflects only
                    // commitments that actually exist.
                    if let Some((key, _notional, side)) = &virtual_leg
                        && *side == Side::Buy
                    {
                        self.virtual_accounts.release(
                            placed_account.as_str(),
                            &name,
                            key,
                            *_notional,
                        );
                    }
                    self.stats.note_place_rejected(placed_account.as_str());
                    let bucket = classify_rejection(&err);
                    tracing::info!(target: "strategy",
                        "entry rejected: strategy={name} cause={bucket} reason={}",
                        err.message);
                    let acc = self
                        .strategy_accounting
                        .entry(strategy_acc_key(&name, placed_account.as_str()))
                        .or_default();
                    acc.rejected += 1;
                    *acc.rejection_causes.entry(bucket).or_default() += 1;
                }
            }
        }
        Some(placed)
    }

    /// Clamp an opening passive BUY (`Maker` / `MakerThenTaker`) strictly below
    /// the live `best_ask` (`best_ask - 0.01`) when the strategy declared
    /// `passive_reprice: true`, preventing a 1-tick downward move between Lua
    /// evaluation and OME admission from triggering tick-0 `WouldCross` Taker
    /// escalation.
    pub(crate) fn apply_passive_reprice(&self, req: &mut crate::model::OrderRequest) {
        if req.side != crate::model::Side::Buy
            || req.mode == crate::model::FillPolicy::Taker
            || !self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_passive_reprice(&req.strategy))
        {
            return;
        }
        let Some(ask) = self.books.get(&req.token_id).and_then(|b| b.best_ask()) else {
            return;
        };
        let tick = rust_decimal_macros::dec!(0.01);
        if ask > tick && req.price >= ask {
            let passive = (ask - tick).max(tick);
            if passive < req.price {
                tracing::debug!(
                    target: "strategy",
                    strategy = %req.strategy,
                    token = %req.token_id,
                    orig_price = %req.price,
                    best_ask = %ask,
                    repriced = %passive,
                    "passive_reprice clamped crossing buy limit strictly below live best_ask"
                );
                req.price = passive;
            }
        }
    }

    /// Resolve the MakerThenTaker escalation timeout (ms) for an entry order:
    /// - Explicit `Taker`: `0` (immediate cross)
    /// - Pure `Maker` (or `entry_maker: true`): `-1` (never escalate)
    /// - Strategy-declared `entry_maker_timeout_ms` (e.g. `500` ms buffer for
    ///   momentum strategies): uses the declared positive override
    /// - Default: `self.config.entry_maker_timeout_ms`
    pub(crate) fn resolve_entry_maker_timeout(&self, req: &crate::model::OrderRequest) -> i64 {
        if req.mode == crate::model::FillPolicy::Taker {
            0
        } else if req.mode == crate::model::FillPolicy::Maker
            || self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_entry_maker(&req.strategy))
        {
            -1
        } else if let Some(ms) = self
            .engine
            .as_ref()
            .and_then(|e| e.strategy_entry_maker_timeout_ms(&req.strategy))
        {
            ms
        } else {
            self.config.entry_maker_timeout_ms
        }
    }

    /// Upgrade Smart-Routed high-probability (`>= 0.80`) directional Maker
    /// favorites on tight books (`spread <= 0.02`) to immediate Taker execution
    /// at live `best_ask` (capped at `req.price + 0.02`, max `0.97`).
    ///
    /// Eliminates passive-Maker adverse selection (where winners run away
    /// unfilled and 100% of reversing losers sweep through the resting bid),
    /// boosting both fill frequency and realized win rate at `0.08-0.40c` fee.
    pub(crate) fn apply_smart_route_execution_upgrade(
        &self,
        req: &mut crate::model::OrderRequest,
        time_left_sec: i64,
    ) {
        if req.mode != crate::model::FillPolicy::Maker
            || req.price < crate::spot_panic::SMART_ROUTE_HIGH_PROB_FLOOR
            || !req.strategy.ends_with("_maker")
            || req.strategy.starts_with("pair_")
            || req.strategy.contains("market_maker")
        {
            return;
        }
        if self
            .realized_slippage
            .should_suppress_taker_upgrade(&req.strategy)
        {
            tracing::debug!(
                target: "strategy",
                strategy = %req.strategy,
                expected_slip = %self.realized_slippage.expected_taker_slippage(&req.strategy),
                "smart-route maker->taker upgrade suppressed due to elevated realized slippage"
            );
            return;
        }
        let Some(book) = self.books.get(&req.token_id) else {
            return;
        };
        let (Some(bid), Some(ask)) = (book.best_bid(), book.best_ask()) else {
            return;
        };
        if bid <= Decimal::ZERO || ask <= Decimal::ZERO {
            return;
        }
        let spread = ask - bid;
        let price_cap = if time_left_sec > crate::spot_panic::SMART_ROUTE_LATE_LOCKIN_SEC {
            crate::spot_panic::SMART_ROUTE_EARLY_HIGH_PRICE_CAP
        } else {
            rust_decimal_macros::dec!(0.97)
        };
        let max_cross = (req.price + crate::spot_panic::SMART_ROUTE_MAX_SPREAD).min(price_cap);
        if spread > crate::spot_panic::SMART_ROUTE_MAX_SPREAD || ask > max_cross {
            return;
        }
        // Refuse to pay spread into a heavy ask-dominated sell wall (OBI <= -0.60).
        if book
            .top_n_imbalance(crate::spot_panic::L2_OBI_TOP_LEVELS)
            .is_some_and(|obi| obi <= crate::spot_panic::SMART_ROUTE_ADVERSE_OBI_FLOOR)
        {
            return;
        }
        // Require L2 ask depth within `max_cross` to cover `req.size` with bounded
        // VWAP market impact (`<= SMART_ROUTE_MAX_IMPACT`), preventing FOK kills or
        // multi-tick sweeps on thin top-of-book asks.
        let Some((walk_vwap, worst)) = book.walk_marketable(Side::Buy, max_cross, req.size) else {
            return;
        };
        let impact = (walk_vwap - ask).max(Decimal::ZERO);
        if impact > crate::spot_panic::SMART_ROUTE_MAX_IMPACT {
            return;
        }
        req.mode = crate::model::FillPolicy::Taker;
        req.price = worst;
    }

    /// Multiplicative risk & Fractional-Kelly sizing pipeline shared by both
    /// synchronous and event-driven evaluation cycles:
    /// - Uses total account equity (`cash + open_cost`) for drawdown scaling so
    ///   deploying cash into open positions never triggers false drawdown throttling.
    /// - Multiplies `early_scale * payoff_scale * regime_scale * dd_scale * probation_scale * kelly_scale`
    ///   (clamped to `[0.15, 1.35]`), allowing strong positive Kelly edge (`> 1.0x`)
    ///   to tilt size upward within downstream notional caps.
    /// - Floors downsizing at the venue minimum (`5` shares on Live Polymarket,
    ///   `1` share otherwise) rather than global `config.min_shares` (which
    ///   previously clobbered all light sizing when `min_shares == req.size`).
    pub(crate) fn apply_tiered_quant_sizing(
        &mut self,
        req: &mut crate::model::OrderRequest,
        strategy_name: &str,
        time_left_sec: i64,
        live_quant: bool,
        now_ms: i64,
    ) -> bool {
        let regime_scale = self.spot_panic_guard.size_scale_for(strategy_name);
        if regime_scale <= Decimal::ZERO {
            return false;
        }
        let probation_scale = if live_quant {
            self.lifecycle_registry.active_size_scale(strategy_name)
        } else {
            Decimal::ONE
        };
        if probation_scale <= Decimal::ZERO {
            return false;
        }
        let early_scale = self
            .spot_panic_guard
            .early_entry_size_scale(strategy_name, time_left_sec);
        let mut payoff_scale = self
            .spot_panic_guard
            .payoff_size_scale(strategy_name, req.price);
        let group_scale = self
            .spot_panic_guard
            .strategy_group_size_scale(strategy_name);
        let mut dd_scale = Decimal::ONE;
        let mut kelly_scale = Decimal::ONE;
        let mut corr_scale = Decimal::ONE;
        let mut calib_scale = Decimal::ONE;
        let mut obi_scale = Decimal::ONE;
        let mut cap_kelly_upside = false;
        if live_quant {
            let cur_eq = self.account_total_equity(&req.account_id);
            if cur_eq > Decimal::ZERO {
                let peak = self
                    .account_peak_equity
                    .entry(req.account_id.as_str().to_string())
                    .and_modify(|p| {
                        if cur_eq > *p {
                            *p = cur_eq;
                        }
                    })
                    .or_insert(cur_eq);
                dd_scale = crate::fair_value::drawdown_size_scale(*peak, cur_eq);
            }
            let req_dir = crate::service::parse_direction(&req.direction);
            let is_up = matches!(req_dir, crate::model::SignalDirection::Up);
            let round_dur_sec = self.round_family_of_token(req.account_id.as_str(), &req.token_id);
            let book_ref = self.books.get(&req.token_id);
            if let Some(obi) =
                book_ref.and_then(|b| b.top_n_imbalance(crate::spot_panic::L2_OBI_TOP_LEVELS))
            {
                if obi <= crate::spot_panic::SMART_ROUTE_ADVERSE_OBI_FLOOR {
                    cap_kelly_upside = true;
                }
                if obi <= crate::spot_panic::SMART_ROUTE_SEVERE_OBI_FLOOR {
                    obi_scale = rust_decimal_macros::dec!(0.75);
                }
            }
            if let Some(est) = self.fair_value_engine.estimate_fair_prob_for_duration(
                &req.asset,
                is_up,
                req.round_slot,
                round_dur_sec,
                time_left_sec,
                now_ms,
            ) {
                let l2_buy_px = if req.mode == crate::model::FillPolicy::Taker {
                    book_ref
                        .and_then(|b| b.buy_sweep_vwap(req.size))
                        .map_or(req.price, |(vwap, _)| req.price.max(vwap))
                } else {
                    req.price
                };
                let fee_per_share = if req.mode == crate::model::FillPolicy::Maker {
                    Decimal::ZERO
                } else {
                    crate::exit_policy::fee_schedule().fee_per_share(l2_buy_px)
                };
                let slip_per_share = if req.mode == crate::model::FillPolicy::Maker {
                    self.maker_markout
                        .expected_maker_adverse_cost(strategy_name)
                } else {
                    self.realized_slippage
                        .expected_taker_slippage(strategy_name)
                };
                let raw_kelly = crate::fair_value::kelly_edge_size_scale(
                    est.fair_prob,
                    l2_buy_px,
                    fee_per_share + slip_per_share,
                );
                // When edge is non-positive, throttle to 0.40x here and let
                // `admission::place` emit the explicit `fair_value_negative_ev`
                // rejection when outside tick tolerance.
                kelly_scale = if raw_kelly <= Decimal::ZERO {
                    rust_decimal_macros::dec!(0.40)
                } else {
                    raw_kelly
                };
            }
            // Portfolio correlation Kelly discount: inspect sibling strategies
            // currently holding same-direction open positions or resting opening
            // BUY orders on this account. Correlated peers (`r > 0.70`) shrink
            // effective bet size by `1 / sqrt(N_eff)` and cap upward Kelly tilt
            // at `<= 1.0x` so pseudo-diversified strategies never double-lever.
            if !self.strategy_corr_pairs.is_empty() {
                let mut same_dir_peers: Vec<String> = self
                    .positions
                    .open_positions()
                    .iter()
                    .filter(|p| {
                        p.account_id == req.account_id
                            && p.direction == req_dir
                            && p.shares > Decimal::ZERO
                            && (p.expires_at_ms == 0 || p.expires_at_ms > now_ms)
                            && p.strategy != strategy_name
                    })
                    .map(|p| p.strategy.clone())
                    .collect();
                for o in self.ome.live_orders() {
                    if o.account_id == req.account_id
                        && o.side == Side::Buy
                        && o.status.is_live()
                        && !o.cancel_requested
                        && !crate::risk::is_close_intent(&o.internal_key)
                        && (req.round_slot == 0
                            || o.round_slot == 0
                            || o.round_slot == req.round_slot)
                        && crate::service::parse_direction(&o.direction) == req_dir
                        && o.strategy != strategy_name
                    {
                        same_dir_peers.push(o.strategy.clone());
                    }
                }
                let (c_scale, has_corr_peers) = crate::attribution::portfolio_correlation_scale(
                    strategy_name,
                    &same_dir_peers,
                    &self.strategy_corr_pairs,
                );
                corr_scale = c_scale;
                if has_corr_peers {
                    cap_kelly_upside = true;
                }
            }
            // Unified directional concentration discount under Smart Routing
            // (covers `*_maker`, `*_taker`, and `mined_*` Directional strategies):
            // penalizes both same-asset multi-strategy stacking (beta = 1.0)
            // and cross-asset same-direction crypto stacking (beta = 0.75)
            // even on cold start before `strategy_corr_pairs` warms up,
            // taking the tighter of empirical and structural discounts.
            let is_smart_routed_directional = self.spot_panic_guard.auto_route_enabled()
                && (strategy_name.ends_with("_maker")
                    || strategy_name.ends_with("_taker")
                    || strategy_name.starts_with("mined_"))
                && crate::risk::bulkhead::StrategyCategory::classify(strategy_name)
                    == crate::risk::bulkhead::StrategyCategory::Directional;
            if is_smart_routed_directional {
                let mut same_asset_other_strategies: HashSet<String> = HashSet::new();
                let mut same_dir_other_assets: Vec<String> = Vec::new();
                for p in self.positions.open_positions() {
                    if p.account_id == req.account_id
                        && p.direction == req_dir
                        && p.shares > Decimal::ZERO
                        && (p.expires_at_ms == 0 || p.expires_at_ms > now_ms)
                        && crate::risk::bulkhead::StrategyCategory::classify(&p.strategy)
                            == crate::risk::bulkhead::StrategyCategory::Directional
                    {
                        if p.asset.eq_ignore_ascii_case(&req.asset) {
                            if p.strategy != strategy_name {
                                same_asset_other_strategies.insert(p.strategy.clone());
                            }
                        } else {
                            same_dir_other_assets.push(p.asset.clone());
                        }
                    }
                }
                for o in self.ome.live_orders() {
                    if o.account_id == req.account_id
                        && o.side == Side::Buy
                        && o.status.is_live()
                        && !o.cancel_requested
                        && !crate::risk::is_close_intent(&o.internal_key)
                        && (req.round_slot == 0
                            || o.round_slot == 0
                            || o.round_slot == req.round_slot)
                        && crate::risk::bulkhead::StrategyCategory::classify(&o.strategy)
                            == crate::risk::bulkhead::StrategyCategory::Directional
                        && crate::service::parse_direction(&o.direction) == req_dir
                    {
                        if o.asset.eq_ignore_ascii_case(&req.asset) {
                            if o.strategy != strategy_name {
                                same_asset_other_strategies.insert(o.strategy.clone());
                            }
                        } else {
                            same_dir_other_assets.push(o.asset.clone());
                        }
                    }
                }
                let (conc_scale, has_conc) = crate::attribution::directional_concentration_scale(
                    &req.asset,
                    same_asset_other_strategies.len(),
                    &same_dir_other_assets,
                );
                if has_conc {
                    corr_scale = corr_scale.min(conc_scale);
                    cap_kelly_upside = true;
                }
            }
            // Online Fair-Value probability calibration guard: throttle leverage
            // automatically when high-probability tail (`p >= 0.80`) predictions
            // systematically overestimate realized settlement win rates.
            let (fv_c_scale, fv_cap_upside) = self.fair_value_engine.calibration_size_scale();
            calib_scale = fv_c_scale;
            if fv_cap_upside {
                cap_kelly_upside = true;
            }
            if cap_kelly_upside {
                kelly_scale = kelly_scale.min(Decimal::ONE);
            }
            // Preserve per-trade profit on Smart-Routed trades with confirmed
            // positive Kelly edge (`kelly_scale >= 1.0`): do not crush a healthy
            // +EV ticket by 70% (`payoff_scale = 0.30`) down to dust shares.
            if self.spot_panic_guard.auto_route_enabled() && kelly_scale >= Decimal::ONE {
                let floor = if req.price <= crate::spot_panic::SMART_ROUTE_EARLY_HIGH_PRICE_CAP {
                    rust_decimal_macros::dec!(0.85)
                } else {
                    rust_decimal_macros::dec!(0.65)
                };
                payoff_scale = payoff_scale.max(floor);
            }
        }
        let cold_start_scale = if self.in_cold_start_probe() {
            kelly_scale = kelly_scale.min(Decimal::ONE);
            crate::service::COLD_START_PROBE_SIZE_SCALE
        } else {
            Decimal::ONE
        };
        let downside_scale = early_scale
            * payoff_scale
            * group_scale
            * regime_scale
            * dd_scale
            * probation_scale
            * corr_scale
            * calib_scale
            * obi_scale
            * cold_start_scale;
        let combined_scale = (downside_scale * kelly_scale)
            .clamp(
                rust_decimal_macros::dec!(0.15),
                rust_decimal_macros::dec!(1.35),
            )
            .round_dp(4);
        if combined_scale != Decimal::ONE {
            let scaled =
                ((req.size * combined_scale) * Decimal::from(100)).trunc() / Decimal::from(100);
            let is_live_poly = self.config.mode == crate::model::Mode::Live
                && self
                    .accounts
                    .account(&req.account_id)
                    .is_some_and(|a| a.venue.eq_ignore_ascii_case("polymarket"));
            let venue_floor = if is_live_poly {
                Decimal::from(5).min(req.size)
            } else {
                Decimal::ONE.min(req.size)
            };
            // Small-bankroll integrity: on Live Polymarket (5-share minimum lot),
            // if quantitative risk throttles cut the target to <= 50% of the
            // minimum lot (or below half the floor under active drawdown /
            // probation / overconfidence scaling), SKIP the trade rather than
            // rounding back up to 5 full shares and violating risk budgets.
            // Exclude cold-start probe scaling alone so minimum-lot accounts
            // can still complete probe trades at the 5-share venue floor.
            let severe_risk_throttle = dd_scale < Decimal::ONE
                || probation_scale < Decimal::ONE
                || calib_scale < Decimal::ONE
                || corr_scale < Decimal::ONE;
            let non_cold_start_scale = if cold_start_scale < Decimal::ONE {
                (combined_scale / cold_start_scale).round_dp(4)
            } else {
                combined_scale
            };
            if is_live_poly
                && combined_scale < Decimal::ONE
                && scaled < venue_floor
                && (non_cold_start_scale <= rust_decimal_macros::dec!(0.50)
                    || (severe_risk_throttle && scaled < venue_floor / Decimal::TWO))
            {
                tracing::info!(
                    target: "strategy",
                    strategy = %strategy_name,
                    req_size = %req.size,
                    scaled = %scaled,
                    venue_floor = %venue_floor,
                    group_scale = %group_scale,
                    dd_scale = %dd_scale,
                    probation_scale = %probation_scale,
                    calib_scale = %calib_scale,
                    scale = %combined_scale,
                    "tiered_quant_sizing_below_venue_floor: skipping order instead of overriding risk throttle back to 5-share floor"
                );
                return false;
            }
            let adjusted = if combined_scale < Decimal::ONE {
                scaled.max(venue_floor).min(req.size)
            } else {
                let upside_cap =
                    ((req.size * rust_decimal_macros::dec!(1.35)) * Decimal::from(100)).trunc()
                        / Decimal::from(100);
                scaled.max(req.size).min(upside_cap)
            };
            if adjusted > Decimal::ZERO && adjusted != req.size {
                tracing::info!(
                    target: "strategy",
                    strategy = %strategy_name,
                    time_left_sec,
                    price = %req.price,
                    early_scale = %early_scale,
                    payoff_scale = %payoff_scale,
                    group_scale = %group_scale,
                    regime_scale = %regime_scale,
                    dd_scale = %dd_scale,
                    probation_scale = %probation_scale,
                    corr_scale = %corr_scale,
                    calib_scale = %calib_scale,
                    kelly_scale = %kelly_scale,
                    scale = %combined_scale,
                    "tiered quant entry sizing: {} -> {} shares",
                    req.size,
                    adjusted
                );
                req.size = adjusted;
            }
        }
        true
    }

    /// Enable or configure the multi-modal risk bulkhead (default 30% Directional /
    /// 30% MarketMaking / 40% Arbitrage).
    pub fn set_risk_bulkhead(
        &mut self,
        cfg: crate::risk::bulkhead::BulkheadConfig,
    ) -> Result<(), String> {
        cfg.validate()?;
        self.risk.config_mut().bulkhead = cfg;
        Ok(())
    }

    /// Compute total account equity (available + reserved + open position cost basis)
    /// along with per-category open notional and realized PnL for `account_id`.
    fn bulkhead_category_metrics(
        &self,
        account_id: &crate::model::AccountId,
        cat: crate::risk::bulkhead::StrategyCategory,
    ) -> (Decimal, Decimal, Decimal) {
        let open_pos_total: Decimal = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| p.account_id == *account_id)
            .map(|p| p.entry_price * p.shares)
            .sum();
        let total_equity = self
            .accounts
            .ledger_of(account_id)
            .map(|l| (l.available() + l.reserved() + open_pos_total).max(Decimal::ZERO))
            .unwrap_or(Decimal::ZERO);
        let cat_open_positions: Decimal = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| {
                p.account_id == *account_id
                    && crate::risk::bulkhead::StrategyCategory::classify(&p.strategy) == cat
            })
            .map(|p| p.entry_price * p.shares)
            .sum();
        let cat_open_orders: Decimal = self
            .ome
            .live_orders()
            .into_iter()
            .filter(|o| {
                o.account_id == *account_id
                    && o.side == Side::Buy
                    && o.status.is_live()
                    && !crate::risk::is_close_intent(&o.internal_key)
                    && crate::risk::bulkhead::StrategyCategory::classify(&o.strategy) == cat
            })
            .map(|o| o.price * (o.size - o.filled_size).max(Decimal::ZERO))
            .sum();
        let active_day = self
            .positions
            .daily_state_for(account_id.as_str())
            .day_index
            .or_else(|| {
                self.recent_verified_trades
                    .values()
                    .flat_map(|trades| trades.iter())
                    .filter(|t| t.account_id == *account_id && t.exit_time > 0)
                    .map(|t| crate::position::utc_day_index(t.exit_time))
                    .max()
            });
        let cat_realized_pnl: Decimal = match active_day {
            Some(day) => self
                .recent_verified_trades
                .iter()
                .filter(|(strat, _)| {
                    crate::risk::bulkhead::StrategyCategory::classify(strat) == cat
                })
                .flat_map(|(_, trades)| trades.iter())
                .filter(|t| {
                    t.account_id == *account_id
                        && crate::position::utc_day_index(t.exit_time) == day
                })
                .map(|t| t.net_pnl_usd)
                .sum(),
            None => Decimal::ZERO,
        };
        (
            total_equity,
            cat_open_positions + cat_open_orders,
            cat_realized_pnl,
        )
    }

    /// Compute bounded dynamic bulkhead allocation weights across the three
    /// orthogonal categories (`Directional` / `MarketMaking` / `Arbitrage`)
    /// driven by verified trade credibility-weighted Sharpe proxy with strict
    /// principal conservation.
    pub fn dynamic_bulkhead_weights(&self) -> Vec<crate::risk::bulkhead::DynamicWeightSnapshot> {
        self.dynamic_bulkhead_weights_filtered(None)
    }

    /// Account-isolated dynamic bulkhead allocation weights so one account's
    /// verified trade history never distorts another account's capital budgets.
    pub fn dynamic_bulkhead_weights_for_account(
        &self,
        account_id: &crate::model::AccountId,
    ) -> Vec<crate::risk::bulkhead::DynamicWeightSnapshot> {
        self.dynamic_bulkhead_weights_filtered(Some(account_id.as_str()))
    }

    fn dynamic_bulkhead_weights_filtered(
        &self,
        account_filter: Option<&str>,
    ) -> Vec<crate::risk::bulkhead::DynamicWeightSnapshot> {
        use crate::risk::bulkhead::{
            CategoryPerformance, StrategyCategory, compute_dynamic_bulkhead_weights,
        };
        use rust_decimal::prelude::ToPrimitive;

        let mut pnls_by_cat: [Vec<f64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        let mut net_pnl_by_cat: [Decimal; 3] = [Decimal::ZERO; 3];
        for (strategy, trades) in &self.recent_verified_trades {
            let idx = match StrategyCategory::classify(strategy) {
                StrategyCategory::Directional => 0,
                StrategyCategory::MarketMaking => 1,
                StrategyCategory::Arbitrage => 2,
            };
            for t in trades {
                if let Some(acct) = account_filter
                    && !t.account_id.as_str().is_empty()
                    && t.account_id.as_str() != acct
                {
                    continue;
                }
                net_pnl_by_cat[idx] += t.net_pnl_usd;
                if let Some(v) = t.net_pnl_usd.to_f64()
                    && v.is_finite()
                {
                    pnls_by_cat[idx].push(v);
                }
            }
        }
        let perf: Vec<CategoryPerformance> = StrategyCategory::ALL
            .iter()
            .enumerate()
            .map(|(idx, &category)| {
                let samples = &pnls_by_cat[idx];
                let n = samples.len();
                let sharpe_proxy = if n >= 2 {
                    let mean = samples.iter().sum::<f64>() / (n as f64);
                    let var = samples
                        .iter()
                        .map(|x| {
                            let d = x - mean;
                            d * d
                        })
                        .sum::<f64>()
                        / ((n - 1) as f64);
                    let std = var.sqrt();
                    let raw = if std > 1e-9 {
                        mean / std
                    } else if mean > 0.0 {
                        1.0
                    } else if mean < 0.0 {
                        -1.0
                    } else {
                        0.0
                    };
                    // Credibility shrinkage toward zero for small sample counts
                    // (`sqrt(n / 30)`) so a tiny streak never hijacks capital.
                    let credibility = ((n.min(30) as f64) / 30.0).sqrt();
                    raw * credibility
                } else {
                    0.0
                };
                CategoryPerformance {
                    category,
                    closed_trades: n as u32,
                    net_pnl_usd: net_pnl_by_cat[idx],
                    sharpe_proxy,
                }
            })
            .collect();
        compute_dynamic_bulkhead_weights(&self.risk.config().bulkhead, &perf)
    }

    /// Fail-closed Market-Making governance gate:
    /// 1. While Slow-MM is in Phase 0 shadow/learning mode (`!live_entries_allowed`),
    ///    refuse all opening BUY entries from `StrategyCategory::MarketMaking`.
    /// 2. When live entries ARE unlocked, also refuse opening BUYs fail-closed
    ///    during `HedgeMarketRegime::TrendShock` or Dead-Man's Switch RTT breach.
    ///
    /// Closing / exit SELL intents are never blocked so existing inventory can unwind cleanly.
    pub fn check_market_making_live_gate(&self, req: &OrderRequest) -> CoreResult<()> {
        if req.side != Side::Buy || crate::risk::is_close_intent(&req.internal_key) {
            return Ok(());
        }
        if crate::risk::bulkhead::StrategyCategory::classify(&req.strategy)
            != crate::risk::bulkhead::StrategyCategory::MarketMaking
        {
            return Ok(());
        }
        if !self.slow_mm.live_entries_allowed() {
            return Err(CoreError::new(
                CoreErrorCode::RiskRejected,
                format!(
                    "market_making_shadow_only: Slow-MM is in Phase 0 shadow learning mode — opening BUY refused for strategy `{}`",
                    req.strategy
                ),
            ));
        }
        if self.hedge_regime_guard.state() == crate::service::HedgeMarketRegime::TrendShock {
            return Err(CoreError::new(
                CoreErrorCode::RiskRejected,
                format!(
                    "market_making_trend_shock: HedgeRegimeGuard is in TrendShock — opening BUY refused for strategy `{}`",
                    req.strategy
                ),
            ));
        }
        if self.slow_mm.dead_man_triggered() {
            let (_, _, p95) = self.slow_mm.measured_rtt_summary();
            return Err(CoreError::new(
                CoreErrorCode::RiskRejected,
                format!(
                    "market_making_dead_man_rtt: measured RTT p95 ({p95}ms) exceeds dead_man_rtt_ms ({}ms) — opening BUY refused for strategy `{}`",
                    self.slow_mm.config().dead_man_rtt_ms,
                    req.strategy
                ),
            ));
        }
        Ok(())
    }

    /// Enforce category bulkhead capital & drawdown isolation for a candidate opening BUY.
    pub fn check_risk_bulkhead(&self, req: &OrderRequest) -> CoreResult<()> {
        let cfg = &self.risk.config().bulkhead;
        if !cfg.enabled || req.side != Side::Buy || crate::risk::is_close_intent(&req.internal_key)
        {
            return Ok(());
        }
        let cat = crate::risk::bulkhead::StrategyCategory::classify(&req.strategy);
        let (total_equity, cat_open_notional, cat_realized_pnl) =
            self.bulkhead_category_metrics(&req.account_id, cat);
        let effective_pct = self
            .dynamic_bulkhead_weights_for_account(&req.account_id)
            .into_iter()
            .find(|w| w.category == cat)
            .map_or_else(|| cfg.pct_for(cat), |w| w.effective_pct);
        crate::risk::bulkhead::check_bulkhead_admission_with_pct(
            cfg,
            req.account_id.as_str(),
            &req.strategy,
            effective_pct,
            req.price * req.size,
            cat_open_notional,
            cat_realized_pnl,
            total_equity,
        )
    }

    /// Structured per-category bulkhead status snapshot for observability & audits.
    pub fn bulkhead_exposure_summary(
        &self,
        account_id: &str,
    ) -> crate::risk::bulkhead::BulkheadSummary {
        let cfg = &self.risk.config().bulkhead;
        let acct = crate::model::AccountId::from(account_id);
        let weights = self.dynamic_bulkhead_weights_for_account(&acct);
        let mut total_equity = Decimal::ZERO;
        let mut buckets = Vec::with_capacity(3);
        for cat in crate::risk::bulkhead::StrategyCategory::ALL {
            let (eq, open_notional, realized_pnl) = self.bulkhead_category_metrics(&acct, cat);
            total_equity = eq;
            let pct = weights
                .iter()
                .find(|w| w.category == cat)
                .map_or_else(|| cfg.pct_for(cat), |w| w.effective_pct);
            let cap_usd = (eq * pct).max(Decimal::ZERO);
            let max_loss_usd = cap_usd * cfg.category_max_drawdown_pct;
            let halted =
                cfg.enabled && max_loss_usd > Decimal::ZERO && realized_pnl <= -max_loss_usd;
            buckets.push(crate::risk::bulkhead::BulkheadBucketStatus {
                category: cat,
                allocation_pct: pct,
                cap_usd,
                open_notional_usd: open_notional,
                realized_pnl_usd: realized_pnl,
                max_loss_usd,
                halted,
            });
        }
        crate::risk::bulkhead::BulkheadSummary {
            account_id: account_id.to_string(),
            enabled: cfg.enabled,
            total_equity_usd: total_equity,
            buckets,
        }
    }
}

#[cfg(test)]
mod startup_warmup_tests {
    use super::*;
    use crate::service::CoreConfig;

    #[test]
    fn startup_warmup_blocks_entries_until_window_elapses() {
        let core = Core::new(CoreConfig {
            startup_entry_warmup_ms: 15_000,
            ..Default::default()
        });
        let t0 = core.started_at_ms();
        assert!(core.in_startup_warmup(t0));
        assert!(core.in_startup_warmup(t0 + 14_999));
        assert!(!core.in_startup_warmup(t0 + 15_000));
        assert!(!core.in_startup_warmup(t0 + 30_000));
    }

    #[test]
    fn startup_warmup_disabled_when_zero() {
        let mut core = Core::new(CoreConfig::default());
        let t0 = core.started_at_ms();
        assert!(!core.in_startup_warmup(t0));
        assert!(!core.in_cold_start_probe());
        let req = crate::model::OrderRequest {
            strategy: "late_drift_5m_maker".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-btc-up".into(),
            condition_id: "cond-btc".into(),
            side: crate::model::Side::Buy,
            price: rust_decimal_macros::dec!(0.55),
            size: rust_decimal_macros::dec!(10),
            mode: crate::model::FillPolicy::Maker,
            internal_key: "k-neutral".into(),
            round_slot: (t0.div_euclid(1_000) / 300) * 300,
            account_id: crate::model::default_account_id(),
        };
        assert_eq!(core.cold_start_entry_block_reason(&req, t0), None);
    }

    #[test]
    fn cold_start_shield_blocks_boot_partial_round_and_filters_probe_strategies() {
        use crate::model::{FillPolicy, OrderRequest, Side, default_account_id};
        use rust_decimal_macros::dec;

        assert_eq!(crate::service::STARTUP_ENTRY_WARMUP_MS_DEFAULT, 60_000);
        let mut core = Core::new(CoreConfig {
            startup_entry_warmup_ms: crate::service::STARTUP_ENTRY_WARMUP_MS_DEFAULT,
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        let t0 = core.started_at_ms();
        let boot_slot = (t0.div_euclid(1_000) / 300) * 300;
        let next_slot = boot_slot + 300;
        let after_warmup = t0 + 60_000;

        let mk_req = |strategy: &str, round_slot: i64| OrderRequest {
            strategy: strategy.into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-btc-up".into(),
            condition_id: "cond-btc".into(),
            side: Side::Buy,
            price: dec!(0.55),
            size: dec!(10),
            mode: FillPolicy::Maker,
            internal_key: format!("k-{strategy}-{round_slot}"),
            round_slot,
            account_id: default_account_id(),
        };

        // Partial round in progress at boot is skipped even for probe-allowed strategies.
        assert_eq!(
            core.cold_start_entry_block_reason(
                &mk_req("steady_consensus_5m_maker", boot_slot),
                after_warmup
            ),
            Some("cold_start.partial_boot_round")
        );

        // With Smart Routing enabled, probe strategy filter does NOT deadlock non-steady
        // strategies (pool selection belongs to Smart Routing; 0.50x probe sizing still applies).
        assert_eq!(
            core.cold_start_entry_block_reason(
                &mk_req("obi_pressure_5m_maker", next_slot),
                after_warmup
            ),
            None
        );

        // With manual strategy selection (auto_route off), non-probe directional strategies
        // are blocked while steady/pair/hedge are allowed.
        core.spot_panic_guard.set_auto_route(false);
        assert_eq!(
            core.cold_start_entry_block_reason(
                &mk_req("late_drift_5m_maker", next_slot),
                after_warmup
            ),
            Some("cold_start.probe_strategy_filter")
        );
        assert_eq!(
            core.cold_start_entry_block_reason(
                &mk_req("steady_consensus_5m_maker", next_slot),
                after_warmup
            ),
            None
        );
        assert_eq!(
            core.cold_start_entry_block_reason(
                &mk_req("pair_discount_arb", next_slot),
                after_warmup
            ),
            None
        );

        // Probe mode scales directional size to 0.50x (10 -> 5 shares).
        let mut probe_req = mk_req("steady_consensus_5m_maker", next_slot);
        assert!(core.apply_tiered_quant_sizing(
            &mut probe_req,
            "steady_consensus_5m_maker",
            120,
            true,
            after_warmup
        ));
        assert_eq!(probe_req.size, dec!(5));

        // First winning trade exits probe mode immediately.
        core.record_breaker_outcome(
            "steady_consensus_5m_maker",
            &default_account_id(),
            dec!(1.20),
            after_warmup + 1_000,
        );
        assert!(!core.in_cold_start_probe());
        assert_eq!(
            core.cold_start_entry_block_reason(
                &mk_req("late_drift_5m_maker", next_slot),
                after_warmup + 2_000
            ),
            None
        );
    }

    #[test]
    fn cold_start_early_loss_arms_one_round_cooldown_within_15m_only() {
        use crate::model::{FillPolicy, OrderRequest, Side, default_account_id};
        use rust_decimal_macros::dec;

        let mut core = Core::new(CoreConfig {
            startup_entry_warmup_ms: crate::service::STARTUP_ENTRY_WARMUP_MS_DEFAULT,
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        let t0 = core.started_at_ms();
        let next_slot = ((t0.div_euclid(1_000) / 300) + 1) * 300;
        let req = OrderRequest {
            strategy: "steady_consensus_5m_maker".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-btc-up".into(),
            condition_id: "cond-btc".into(),
            side: Side::Buy,
            price: dec!(0.55),
            size: dec!(10),
            mode: FillPolicy::Maker,
            internal_key: "k-probe".into(),
            round_slot: next_slot,
            account_id: default_account_id(),
        };

        // Loss at +5m (inside 15m window) arms 5m (300s) cooldown.
        let loss_at = t0 + 300_000;
        core.record_breaker_outcome(
            "steady_consensus_5m_maker",
            &default_account_id(),
            dec!(-0.80),
            loss_at,
        );
        assert_eq!(
            core.cold_start_entry_block_reason(&req, loss_at + 10_000),
            Some("cold_start.early_loss_cooldown")
        );
        assert_eq!(
            core.cold_start_entry_block_reason(&req, loss_at + 299_999),
            Some("cold_start.early_loss_cooldown")
        );
        // Cooldown expires cleanly at +300s.
        assert_eq!(
            core.cold_start_entry_block_reason(&req, loss_at + 300_000),
            None
        );

        // Loss at +16m (past 15m window) does NOT arm cold-start cooldown, and 2nd closed trade exits probe.
        let late_loss_at = t0 + 960_000;
        core.record_breaker_outcome(
            "steady_consensus_5m_maker",
            &default_account_id(),
            dec!(-0.50),
            late_loss_at,
        );
        assert!(!core.in_cold_start_probe());
        assert_eq!(
            core.cold_start_entry_block_reason(&req, late_loss_at + 1_000),
            None
        );
    }

    #[test]
    fn cold_start_view_and_set_systemic_startup_warmup_sec() {
        use crate::model::default_account_id;
        use crate::schema::SetSystemicLimitsParams;
        use rust_decimal_macros::dec;

        let mut core = Core::new(CoreConfig {
            startup_entry_warmup_ms: 60_000,
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        let acct = default_account_id().to_string();
        let t0 = core.started_at_ms();

        let v0 = core.cold_start_view(&acct, t0 + 15_000);
        assert_eq!(v0.warmup_sec, 60);
        assert!(v0.in_warmup);
        assert_eq!(v0.warmup_remaining_sec, 45);
        assert!(v0.in_probe);
        assert_eq!(v0.probe_trades_target, 2);
        assert_eq!(v0.probe_size_scale, dec!(0.50));
        assert_eq!(v0.cooldown_remaining_sec, 0);

        // Hot-update to 0 disables cold-start shield immediately.
        let update = core
            .apply_systemic_limits(
                &SetSystemicLimitsParams {
                    account_id: Some(acct.clone()),
                    startup_warmup_sec: Some(0),
                    ..Default::default()
                },
                "uid:test",
                t0 + 15_000,
            )
            .expect("set startupWarmupSec=0");
        assert_eq!(update.applied.len(), 1);
        assert_eq!(update.applied[0].field, "startupWarmupSec");
        assert_eq!(update.applied[0].from, "60");
        assert_eq!(update.applied[0].to, "0");
        let v1 = core.cold_start_view(&acct, t0 + 15_000);
        assert_eq!(v1.warmup_sec, 0);
        assert!(!v1.in_warmup);
        assert!(!v1.in_probe);

        // Out-of-range (> 600) is refused fail-closed.
        let err = core
            .apply_systemic_limits(
                &SetSystemicLimitsParams {
                    account_id: Some(acct),
                    startup_warmup_sec: Some(601),
                    ..Default::default()
                },
                "uid:test",
                t0 + 15_000,
            )
            .unwrap_err();
        assert!(err.message.contains("startupWarmupSec"));
    }

    struct WallClockStub;

    impl crate::strategies::EngineStrategy for WallClockStub {
        fn name(&self) -> &str {
            "wall_clock_stub"
        }
        fn on_book(
            &mut self,
            _token_id: &str,
            _snap: &crate::model::OrderbookSnapshot,
            _now_ms: i64,
        ) {
        }
        fn on_round(&mut self, _slot: i64, _time_left_sec: i64, _now_ms: i64) {}
        fn find_candidates(
            &mut self,
            _ctx: &crate::strategies::StrategyCtx<'_>,
        ) -> Vec<crate::signal::TradeSignal> {
            Vec::new()
        }
    }

    #[test]
    fn wall_clock_strategy_still_engages_quiet_eval_and_skips_subsecond_ticks() {
        let mut core = Core::new(CoreConfig::default());
        let mut engine = crate::engine::Engine::new(crate::engine::EngineConfig::default());
        engine
            .register_user_strategy(Box::new(WallClockStub), "test".into())
            .expect("register strategy");
        assert!(engine.set_strategy_enabled("wall_clock_stub", true));
        assert!(!engine.clock_safe_for_event_eval());
        core.enable_engine(engine);

        assert!(core.live_event_eval_engaged());

        let base = 1_700_000_001_100;
        assert_eq!(core.engine_evaluate(base), 0);
        let after_first = core.stats.lua_evaluations;
        assert_eq!(after_first, 1);
        assert!(core.live_maintenance_quiet());
        assert!(core.next_live_maintenance_ms(base).is_some());

        // Same whole second, no input changes: Lua evaluation is skipped.
        assert_eq!(core.engine_evaluate(base + 50), 0);
        assert_eq!(core.engine_evaluate(base + 200), 0);
        assert_eq!(core.stats.lua_evaluations, after_first);

        // Next whole second boundary wakes a real Lua evaluation.
        assert_eq!(core.engine_evaluate(base + 1_000), 0);
        assert_eq!(core.stats.lua_evaluations, after_first + 1);
    }

    #[test]
    fn cross_asset_concentration_discounts_second_asset_under_auto_route() {
        use crate::model::{FillPolicy, Mode, OrderRequest, Side, default_account_id};
        use rust_decimal_macros::dec;

        let mut core = Core::new(CoreConfig {
            mode: Mode::Dry,
            dry_seed_balance: dec!(500),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        core.set_balance(dec!(500));
        core.hedge_config.enabled = true;
        core.spot_panic_guard.set_auto_route(true);
        let now_ms = 1_700_000_200_000_i64;
        let active_slot = (now_ms / 300_000) * 300;
        let expired_slot = active_slot - 300;

        // Open an active directional BTC UP position in the current round.
        core.book_snapshot(
            "tok-btc-up",
            vec![(dec!(0.50), dec!(100))],
            vec![(dec!(0.52), dec!(100))],
            now_ms,
        );
        core.place(
            OrderRequest {
                strategy: "late_drift_5m_maker".into(),
                asset: "BTC".into(),
                direction: "up".into(),
                token_id: "tok-btc-up".into(),
                condition_id: "cond-btc".into(),
                side: Side::Buy,
                price: dec!(0.52),
                size: dec!(20),
                mode: FillPolicy::Taker,
                internal_key: "calm-btc-up".into(),
                round_slot: active_slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("btc up fill");

        // Open an expired prior-round directional DOGE UP position — must NOT penalize current round.
        core.book_snapshot(
            "tok-doge-up",
            vec![(dec!(0.50), dec!(100))],
            vec![(dec!(0.52), dec!(100))],
            now_ms,
        );
        core.place(
            OrderRequest {
                strategy: "late_drift_5m_maker".into(),
                asset: "DOGE".into(),
                direction: "up".into(),
                token_id: "tok-doge-up".into(),
                condition_id: "cond-doge".into(),
                side: Side::Buy,
                price: dec!(0.52),
                size: dec!(10),
                mode: FillPolicy::Taker,
                internal_key: "calm-doge-up-old".into(),
                round_slot: expired_slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("doge expired fill");

        // Also open neutral Arbitrage positions (pair_* and spread_arb) — must NOT penalize directional ETH UP.
        core.book_snapshot(
            "tok-sol-up",
            vec![(dec!(0.48), dec!(100))],
            vec![(dec!(0.50), dec!(100))],
            now_ms,
        );
        core.place(
            OrderRequest {
                strategy: "pair_discount_arb".into(),
                asset: "SOL".into(),
                direction: "up".into(),
                token_id: "tok-sol-up".into(),
                condition_id: "cond-sol".into(),
                side: Side::Buy,
                price: dec!(0.50),
                size: dec!(10),
                mode: FillPolicy::Taker,
                internal_key: "pair-sol-up".into(),
                round_slot: active_slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("pair sol up fill");

        core.book_snapshot(
            "tok-xrp-up",
            vec![(dec!(0.48), dec!(100))],
            vec![(dec!(0.50), dec!(100))],
            now_ms,
        );
        core.place(
            OrderRequest {
                strategy: "spread_arb".into(),
                asset: "XRP".into(),
                direction: "up".into(),
                token_id: "tok-xrp-up".into(),
                condition_id: "cond-xrp".into(),
                side: Side::Buy,
                price: dec!(0.50),
                size: dec!(10),
                mode: FillPolicy::Taker,
                internal_key: "arb-xrp-up".into(),
                round_slot: active_slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("spread arb xrp up fill");

        // 1. Same-direction ETH UP (2nd active directional asset alongside BTC UP):
        // should be discounted by ~0.7559x (20 -> 15.11 shares), ignoring pair_*, spread_arb, and expired rounds.
        let mut eth_up = OrderRequest {
            strategy: "late_drift_5m_maker".into(),
            asset: "ETH".into(),
            direction: "up".into(),
            token_id: "tok-eth-up".into(),
            condition_id: "cond-eth".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(20),
            mode: FillPolicy::Taker,
            internal_key: "calm-eth-up".into(),
            round_slot: active_slot,
            account_id: default_account_id(),
        };
        assert!(core.apply_tiered_quant_sizing(
            &mut eth_up,
            "late_drift_5m_maker",
            100,
            true,
            now_ms
        ));
        assert!(
            eth_up.size > dec!(15.0) && eth_up.size < dec!(15.2),
            "expected ~0.7559x single-peer cross-asset discount (ignoring pair_*, spread_arb & expired), got {}",
            eth_up.size
        );

        // 2. Opposite-direction ETH DOWN while BTC UP is open: zero cross-asset discount.
        let mut eth_dn = OrderRequest {
            strategy: "late_drift_5m_maker".into(),
            asset: "ETH".into(),
            direction: "down".into(),
            token_id: "tok-eth-dn".into(),
            condition_id: "cond-eth".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(20),
            mode: FillPolicy::Taker,
            internal_key: "calm-eth-dn".into(),
            round_slot: active_slot,
            account_id: default_account_id(),
        };
        assert!(core.apply_tiered_quant_sizing(
            &mut eth_dn,
            "late_drift_5m_maker",
            100,
            true,
            now_ms
        ));
        assert_eq!(
            eth_dn.size,
            dec!(20),
            "opposite-direction ETH DOWN must not be discounted by BTC UP"
        );
    }

    #[test]
    fn same_asset_multi_strategy_and_taker_directional_stacking_are_discounted() {
        use crate::model::{FillPolicy, Mode, OrderRequest, Side, default_account_id};
        use rust_decimal_macros::dec;

        let mut core = Core::new(CoreConfig {
            mode: Mode::Dry,
            dry_seed_balance: dec!(500),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        core.set_balance(dec!(500));
        core.spot_panic_guard.set_auto_route(true);
        let now_ms = 1_700_000_200_000_i64;
        let active_slot = (now_ms / 300_000) * 300;
        let expired_slot = active_slot - 300;

        // Active directional BTC UP position held by strategy A.
        core.book_snapshot(
            "tok-btc-up",
            vec![(dec!(0.50), dec!(100))],
            vec![(dec!(0.52), dec!(100))],
            now_ms,
        );
        core.place(
            OrderRequest {
                strategy: "late_drift_5m_maker".into(),
                asset: "BTC".into(),
                direction: "up".into(),
                token_id: "tok-btc-up".into(),
                condition_id: "cond-btc".into(),
                side: Side::Buy,
                price: dec!(0.52),
                size: dec!(20),
                mode: FillPolicy::Taker,
                internal_key: "strat-a-btc-up".into(),
                round_slot: active_slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("btc up fill");

        // 1. Non-maker directional taker strategy stacking BTC UP on cold start
        // (empty strategy_corr_pairs, auto_route on): 1/sqrt(2) ~= 0.7071.
        let mut taker_btc_up = OrderRequest {
            strategy: "btc_impulse_taker".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-btc-up".into(),
            condition_id: "cond-btc".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(20),
            mode: FillPolicy::Taker,
            internal_key: "strat-b-btc-up".into(),
            round_slot: active_slot,
            account_id: default_account_id(),
        };
        assert!(core.apply_tiered_quant_sizing(
            &mut taker_btc_up,
            "btc_impulse_taker",
            100,
            true,
            now_ms
        ));
        assert!(
            taker_btc_up.size > dec!(14.0) && taker_btc_up.size < dec!(14.2),
            "expected ~0.7071x same-asset multi-strategy discount, got {}",
            taker_btc_up.size
        );

        // 2. Non-maker directional strategy entering ETH UP alongside BTC UP: 1/sqrt(1.75) ~= 0.7559.
        let mut taker_eth_up = OrderRequest {
            strategy: "eth_impulse_taker".into(),
            asset: "ETH".into(),
            direction: "up".into(),
            token_id: "tok-eth-up".into(),
            condition_id: "cond-eth".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(20),
            mode: FillPolicy::Taker,
            internal_key: "strat-b-eth-up".into(),
            round_slot: active_slot,
            account_id: default_account_id(),
        };
        assert!(core.apply_tiered_quant_sizing(
            &mut taker_eth_up,
            "eth_impulse_taker",
            100,
            true,
            now_ms
        ));
        assert!(
            taker_eth_up.size > dec!(15.0) && taker_eth_up.size < dec!(15.2),
            "expected ~0.7559x cross-asset discount for non-maker directional strategy, got {}",
            taker_eth_up.size
        );

        // 3. Unpromoted mined_* directional strategy stacks BOTH the 0.7071x
        // same-asset discount AND the 0.25x fail-closed Probation scale (~3.53).
        let mut mined_btc_up = OrderRequest {
            strategy: "mined_btc_impulse_taker".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-btc-up".into(),
            condition_id: "cond-btc".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(20),
            mode: FillPolicy::Taker,
            internal_key: "strat-mined-btc-up".into(),
            round_slot: active_slot,
            account_id: default_account_id(),
        };
        assert!(core.apply_tiered_quant_sizing(
            &mut mined_btc_up,
            "mined_btc_impulse_taker",
            100,
            true,
            now_ms
        ));
        assert!(
            mined_btc_up.size > dec!(3.5) && mined_btc_up.size < dec!(3.6),
            "expected ~0.7071x * 0.25x combined correlation + probation discount for mined_* strategy, got {}",
            mined_btc_up.size
        );

        // 4. Expired prior-round position on a correlated peer must NOT discount next round.
        core.strategy_corr_pairs.insert(
            crate::attribution::canonical_strategy_pair("late_drift_5m_maker", "sol_impulse_taker"),
            0.95,
        );
        let mut next_round_sol = OrderRequest {
            strategy: "sol_impulse_taker".into(),
            asset: "SOL".into(),
            direction: "up".into(),
            token_id: "tok-sol-up".into(),
            condition_id: "cond-sol".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(20),
            mode: FillPolicy::Taker,
            internal_key: "strat-c-sol-up".into(),
            round_slot: expired_slot + 600,
            account_id: default_account_id(),
        };
        // Advance now_ms past the active_slot's expiry so BTC position is expired.
        let after_expiry_ms = (active_slot + 301) * 1_000;
        assert!(core.apply_tiered_quant_sizing(
            &mut next_round_sol,
            "sol_impulse_taker",
            250,
            true,
            after_expiry_ms
        ));
        assert_eq!(
            next_round_sol.size,
            dec!(20),
            "expired prior-round correlated peer must not discount the next round"
        );
    }

    struct PolicyStub {
        name: &'static str,
        timeout_ms: Option<i64>,
        passive_reprice: bool,
    }

    impl crate::strategies::EngineStrategy for PolicyStub {
        fn name(&self) -> &str {
            self.name
        }
        fn on_book(
            &mut self,
            _token_id: &str,
            _snap: &crate::model::OrderbookSnapshot,
            _now_ms: i64,
        ) {
        }
        fn on_round(&mut self, _slot: i64, _time_left_sec: i64, _now_ms: i64) {}
        fn find_candidates(
            &mut self,
            _ctx: &crate::strategies::StrategyCtx<'_>,
        ) -> Vec<crate::signal::TradeSignal> {
            Vec::new()
        }
        fn entry_maker_timeout_ms(&self) -> Option<i64> {
            self.timeout_ms
        }
        fn passive_reprice(&self) -> bool {
            self.passive_reprice
        }
    }

    #[test]
    fn passive_reprice_clamps_crossing_buy_strictly_below_best_ask() {
        use crate::model::{FillPolicy, Mode, OrderRequest, Side, default_account_id};
        use rust_decimal_macros::dec;

        let mut core = Core::new(CoreConfig {
            mode: Mode::Dry,
            dry_seed_balance: dec!(500),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        let mut engine = crate::engine::Engine::new(crate::engine::EngineConfig::default());
        engine
            .register_user_strategy(
                Box::new(PolicyStub {
                    name: "reprice_stub",
                    timeout_ms: None,
                    passive_reprice: true,
                }),
                "test".into(),
            )
            .expect("register reprice_stub");
        engine
            .register_user_strategy(
                Box::new(PolicyStub {
                    name: "plain_stub",
                    timeout_ms: None,
                    passive_reprice: false,
                }),
                "test".into(),
            )
            .expect("register plain_stub");
        core.enable_engine(engine);

        let now_ms = 1_700_000_200_000_i64;
        core.book_snapshot(
            "tok-up",
            vec![(dec!(0.50), dec!(100))],
            vec![(dec!(0.52), dec!(100))],
            now_ms,
        );

        // 1. passive_reprice = true clamps crossing MakerThenTaker BUY to best_ask - 0.01.
        let mut crossing = OrderRequest {
            strategy: "reprice_stub".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-up".into(),
            condition_id: "cond-btc".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(10),
            mode: FillPolicy::MakerThenTaker,
            internal_key: "k-cross".into(),
            round_slot: 0,
            account_id: default_account_id(),
        };
        core.apply_passive_reprice(&mut crossing);
        assert_eq!(crossing.price, dec!(0.51));

        // 2. Already passive price stays untouched.
        let mut already_passive = crossing.clone();
        already_passive.price = dec!(0.50);
        core.apply_passive_reprice(&mut already_passive);
        assert_eq!(already_passive.price, dec!(0.50));

        // 3. Explicit Taker order is never clamped even if passive_reprice = true.
        let mut taker = crossing.clone();
        taker.mode = FillPolicy::Taker;
        taker.price = dec!(0.52);
        core.apply_passive_reprice(&mut taker);
        assert_eq!(taker.price, dec!(0.52));

        // 4. Undeclared strategy (passive_reprice = false) is untouched.
        let mut plain = crossing;
        plain.strategy = "plain_stub".into();
        plain.price = dec!(0.52);
        core.apply_passive_reprice(&mut plain);
        assert_eq!(plain.price, dec!(0.52));
    }

    #[test]
    fn momentum_500ms_maker_buffer_arms_500ms_escalation_clock() {
        use crate::model::{FillPolicy, Mode, OrderRequest, OrderStatus, Side, default_account_id};
        use rust_decimal_macros::dec;

        let mut core = Core::new(CoreConfig {
            mode: Mode::Dry,
            dry_seed_balance: dec!(500),
            entry_maker_timeout_ms: 5_000,
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        });
        core.set_balance(dec!(500));
        let mut engine = crate::engine::Engine::new(crate::engine::EngineConfig::default());
        engine
            .register_user_strategy(
                Box::new(PolicyStub {
                    name: "momentum_buffer_stub",
                    timeout_ms: Some(500),
                    passive_reprice: true,
                }),
                "test".into(),
            )
            .expect("register momentum_buffer_stub");
        engine
            .register_user_strategy(
                Box::new(PolicyStub {
                    name: "default_timeout_stub",
                    timeout_ms: None,
                    passive_reprice: true,
                }),
                "test".into(),
            )
            .expect("register default_timeout_stub");
        core.enable_engine(engine);

        let now_ms = 1_700_000_200_000_i64;
        core.book_snapshot(
            "tok-mom",
            vec![(dec!(0.50), dec!(100))],
            vec![(dec!(0.52), dec!(100))],
            now_ms,
        );

        let mut req = OrderRequest {
            strategy: "momentum_buffer_stub".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok-mom".into(),
            condition_id: "cond-btc".into(),
            side: Side::Buy,
            price: dec!(0.52),
            size: dec!(10),
            mode: FillPolicy::MakerThenTaker,
            internal_key: "mom-buf-1".into(),
            round_slot: 0,
            account_id: default_account_id(),
        };
        assert_eq!(core.resolve_entry_maker_timeout(&req), 500);

        // Undeclared strategy keeps kernel default (5000ms).
        let mut default_req = req.clone();
        default_req.strategy = "default_timeout_stub".into();
        assert_eq!(core.resolve_entry_maker_timeout(&default_req), 5_000);

        // Explicit Maker returns -1; explicit Taker returns 0.
        let mut pure_maker = req.clone();
        pure_maker.mode = FillPolicy::Maker;
        assert_eq!(core.resolve_entry_maker_timeout(&pure_maker), -1);
        let mut pure_taker = req.clone();
        pure_taker.mode = FillPolicy::Taker;
        assert_eq!(core.resolve_entry_maker_timeout(&pure_taker), 0);

        // Repriced passive buy rests on tick 0 (zero WouldCross Taker escalation).
        core.apply_passive_reprice(&mut req);
        assert_eq!(req.price, dec!(0.51));
        let timeout = core.resolve_entry_maker_timeout(&req);
        let (order_id, status) = core.place(req, timeout, now_ms).expect("place passive");
        assert_eq!(status, OrderStatus::Live);
        let live = core.ome.get(&order_id).expect("resting order");
        assert_eq!(live.escalate_at_ms, Some(now_ms + 500));
    }

    #[test]
    fn shipped_maker_and_momentum_lua_packages_load_with_declared_policies() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../user_layer/strategies_lua");

        let mean_reversion = [
            "reversion_fade_5m_maker",
            "squeeze_fade_5m_maker",
            "mid_snapback_5m_maker",
            "consensus_fade_5m_maker",
            "thin_book_anchor_5m_maker",
            "panic_rebound_5m_maker",
        ];
        for name in mean_reversion {
            let loaded = crate::strategy_engine::lua_loader::load_lua_package(&base.join(name))
                .unwrap_or_else(|e| panic!("failed to load {name}: {e}"));
            assert!(
                loaded.passive_reprice,
                "{name} must declare passive_reprice: true"
            );
            assert_eq!(
                loaded.entry_maker_timeout_ms, None,
                "{name} must keep default entry_maker_timeout_ms"
            );
        }

        let momentum = [
            "obi_pressure_5m_maker",
            "trend_pullback_5m_maker",
            "vol_squeeze_5m_maker",
            "late_drift_5m_maker",
            "beta_diverge_5m_maker",
            "panic_lockin_5m_maker",
        ];
        for name in momentum {
            let loaded = crate::strategy_engine::lua_loader::load_lua_package(&base.join(name))
                .unwrap_or_else(|e| panic!("failed to load {name}: {e}"));
            assert!(
                loaded.entry_maker,
                "{name} must declare entry_maker: true (pure 0%-fee Maker)"
            );
            assert!(
                loaded.passive_reprice,
                "{name} must declare passive_reprice: true"
            );
            assert_eq!(
                loaded.entry_maker_timeout_ms, None,
                "{name} must not escalate to Taker"
            );
        }

        let taker = crate::strategy_engine::lua_loader::load_lua_package(
            &base.join("btc_lead_lag_5m_taker"),
        )
        .expect("load btc_lead_lag_5m_taker");
        assert!(!taker.passive_reprice);
        assert_eq!(taker.entry_maker_timeout_ms, None);
    }
}
