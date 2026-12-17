use super::*;

impl Core {
    /// Breaker + event emission when a position closes.
    pub(crate) fn on_position_closed(
        &mut self,
        closed: &crate::position::ClosedPosition,
        now_ms: i64,
    ) {
        self.on_position_closed_with_breaker(closed, now_ms, true);
    }

    /// Close accounting with optional breaker recording. Pair `merge` closes
    /// pass `record_breaker = false` per leg and record the combined net pair
    /// PnL once per merged condition so the artificial $0.50 per-leg split
    /// never triggers false consecutive-loss breaker halts on profitable pairs.
    pub(crate) fn on_position_closed_with_breaker(
        &mut self,
        closed: &crate::position::ClosedPosition,
        now_ms: i64,
        record_breaker: bool,
    ) {
        // Replay fast path: the position set changed (merge/settlement/exit
        // close all funnel here) — the settlement watch and audit input must
        // resync on the next tick.
        if self.replay_sched() {
            self.fast_path.fast_positions_dirty = true;
        }
        // The pending-close reason for this token died with the position it
        // belonged to (issue #190). Every close path funnels through here, and
        // an entry left behind would be inherited by the NEXT position on the
        // same token — the ghost reason that mis-attributed exits.
        self.clear_exit_reason(&closed.token_id);
        // Persist first so the panel/analysis have the record even if a later
        // step fails (matches the Node behaviour of saving on close).
        //
        // The outcome is REPORTED, never swallowed (R7.1 L4). The JSONL carrier
        // returned `()` from `record()`, so a failed append dropped the trade out
        // of the ledger with nothing anywhere saying so. `Refused` here means the
        // same (mode, account, id, exit_time) is already booked — a real
        // collision an operator must see, not something to retry past.
        if let Some(log) = self.trade_log.as_ref() {
            let rec = crate::trade::TradeRecord::from_closed(closed);
            let account = closed.account_id.to_string();
            let pos_id = closed.id.clone();
            let exit_time = closed.exited_at_ms;
            if let Some(worker) = self.async_persist.as_ref() {
                let log = log.clone();
                worker.enqueue_io(move || {
                    append_closed_trade_record(&log, &rec, &account, &pos_id, exit_time)
                });
            } else {
                append_closed_trade_record(log, &rec, &account, &pos_id, exit_time);
            }
            // Keep line alignment for store-layer-check baseline below.
            //
            //
            //
        }
        // Per-strategy accounting (P-1.1): session realized PnL + fee totals,
        // keyed (strategy, account) so the panel's per-account slice sums ONLY
        // the active account's closes (PR H).
        {
            let entry_fee =
                (closed.entry_fee_pct / Decimal::ONE_HUNDRED) * closed.entry_price * closed.shares;
            let exit_fee =
                (closed.exit_fee_pct / Decimal::ONE_HUNDRED) * closed.exit_price * closed.shares;
            let acc = self
                .strategy_accounting
                .entry(strategy_acc_key(
                    &closed.strategy,
                    closed.account_id.as_str(),
                ))
                .or_default();
            acc.closed_trades += 1;
            if closed.net_pnl_usd >= Decimal::ZERO {
                acc.wins += 1;
            } else {
                acc.losses += 1;
            }
            acc.fees_usd += entry_fee + exit_fee;
            acc.net_pnl_usd += closed.net_pnl_usd;
        }
        self.emit(Event::PositionClosed {
            id: closed.id.clone(),
            asset: closed.asset.clone(),
            direction: closed.direction.as_str().to_string(),
            reason: format!("{:?}", closed.exit_reason),
            strategy: closed.strategy.clone(),
            token_id: closed.token_id.clone(),
            condition_id: closed.condition_id.clone(),
            entry_price: closed.entry_price,
            account_id: closed.account_id.clone(),
            net_pnl_usd: closed.net_pnl_usd,
            net_pnl_pct: closed.net_pnl_pct,
            daily_pnl_usd: self.positions.daily_pnl_for(closed.account_id.as_str()),
        });
        if record_breaker {
            self.record_breaker_outcome(
                &closed.strategy,
                &closed.account_id,
                closed.net_pnl_usd,
                now_ms,
            );
        }
        // #173: the daily budget freezes entries the moment its cap is reached —
        // reported here (not only on the next tick) so the freeze and the loss
        // land in the same audit window.
        self.emit_daily_trip();
        self.record_shadow_live_close(closed, now_ms);
    }

    /// Record a realized trade outcome into both the per-strategy and optional
    /// per-account consecutive-loss breakers, emitting alerts/gates on trip.
    pub(crate) fn record_breaker_outcome(
        &mut self,
        strategy: &str,
        account_id: &AccountId,
        net_pnl_usd: Decimal,
        now_ms: i64,
    ) {
        // KI-10 / D-18 A: the streak is attributed to the position's own
        // strategy, so only that leg freezes.
        let tripped = self.breaker.record(strategy, net_pnl_usd, now_ms);
        if tripped {
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: format!(
                    "consecutive-loss breaker tripped for strategy {}: {} losses, halting its new entries {}s",
                    strategy,
                    self.breaker.consecutive_losses(strategy),
                    self.config.breaker_cooldown_sec
                ),
            });
        }
        // E26 (§4.2): the ACCOUNT-level streak lives in the SAME breaker map
        // under the reserved `__account__:` key, with the account matrix's
        // own pair (`max_consecutive_losses`, `cooldown_minutes` → secs; a
        // cooldown the matrix does not name falls back to the shipped
        // `breaker_cooldown_sec`). Off at the factory: nothing is recorded
        // unless the operator armed the bound.
        let account_limits = self.risk.account_limits(account_id.as_str());
        let max_losses =
            u32::try_from(account_limits.max_consecutive_losses.value().floor()).unwrap_or(0);
        if max_losses >= 1 {
            let cooldown_sec = if account_limits.cooldown_minutes.is_enabled() {
                i64::try_from(account_limits.cooldown_minutes.value() * Decimal::from(60))
                    .unwrap_or(self.config.breaker_cooldown_sec)
            } else {
                self.config.breaker_cooldown_sec
            };
            let account_key = crate::risk::limits::account_breaker_key(account_id.as_str());
            let account_tripped = self.breaker.record_with(
                &account_key,
                max_losses,
                cooldown_sec,
                net_pnl_usd,
                now_ms,
            );
            if account_tripped {
                let losses = self.breaker.consecutive_losses(&account_key);
                let until = self.breaker.halted_until_ms(&account_key);
                // 禁止幽灵冻结：账户级连亏熔断必须挂入账户冻结门并附带自动过期时间。
                let _ = self.set_account_gate(
                    account_id.as_str(),
                    format!("consecutive-loss breaker: {losses} losses ({cooldown_sec}s cooldown)"),
                    crate::service::GateReason::AccountBreaker,
                    Some(until),
                    "breaker",
                    now_ms,
                    None,
                );
                self.emit(Event::RiskAlert {
                    code: CoreErrorCode::RiskRejected,
                    message: format!(
                        "consecutive-loss breaker tripped for account {}: {} losses, halting its new entries {}s",
                        account_id.as_str(),
                        losses,
                        cooldown_sec
                    ),
                });
                self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                    level: blitzkrieg_market_api::AlertLevel::Critical,
                    event_type: blitzkrieg_market_api::AlertEventType::LossBreaker,
                    account_id: Some(account_id.as_str().to_string()),
                    venue: None,
                    message: format!(
                        "consecutive-loss breaker tripped: {losses} losses, halting new entries {cooldown_sec}s"
                    ),
                    timestamp_ms: now_ms,
                });
            }
        }
    }

    /// Record the reason an in-flight close of `token` was submitted with.
    pub(crate) fn note_exit_reason(&mut self, token: &str, reason: ExitReason) {
        if self
            .exit_reason_ledger
            .exit_reasons
            .insert(token.to_string(), reason)
            .is_none()
        {
            self.exit_reason_ledger
                .exit_reason_order
                .push_back(token.to_string());
        }
        self.enforce_exit_reason_bound();
    }

    /// Consume the pending reason for `token`: the close that fills uses it, and
    /// it must not outlive that close.
    pub(crate) fn take_exit_reason(&mut self, token: &str) -> Option<ExitReason> {
        let reason = self.exit_reason_ledger.exit_reasons.remove(token);
        if reason.is_some() {
            self.exit_reason_ledger
                .exit_reason_order
                .retain(|t| t != token);
        }
        reason
    }

    /// Forget the pending reason for `token` without consuming it — the close
    /// that landed carried its own reason (a settlement, a reconciled venue
    /// close), so the in-flight one is stale either way.
    pub(crate) fn clear_exit_reason(&mut self, token: &str) {
        if self.exit_reason_ledger.exit_reasons.remove(token).is_some() {
            self.exit_reason_ledger
                .exit_reason_order
                .retain(|t| t != token);
        }
    }

    /// Drop every entry whose token no longer has an open position.
    ///
    /// Run when the round rolls over (`engine.markets` replaces the whole round)
    /// and after a close: that is the point at which a leftover entry can no
    /// longer belong to anything live, and an entry whose position is gone would
    /// otherwise be inherited by the next position on that token.
    pub(crate) fn sweep_exit_reasons(&mut self) {
        if self.exit_reason_ledger.exit_reasons.is_empty() {
            return;
        }
        let open: HashSet<String> = self
            .positions
            .open_positions()
            .iter()
            .map(|p| p.token_id.clone())
            .collect();
        let stale: Vec<String> = self
            .exit_reason_ledger
            .exit_reasons
            .keys()
            .filter(|t| !open.contains(*t))
            .cloned()
            .collect();
        for token in stale {
            self.exit_reason_ledger.exit_reasons.remove(&token);
            self.exit_reason_ledger.exit_reasons_swept += 1;
        }
        self.repair_exit_reason_order();
    }

    /// Keep the table within [`EXIT_REASON_TABLE_MAX`], evicting what is least
    /// likely to still be needed: first the entries whose token has no open
    /// position (stale by construction), then the oldest.
    pub(crate) fn enforce_exit_reason_bound(&mut self) {
        if self.exit_reason_ledger.exit_reasons.len() <= EXIT_REASON_TABLE_MAX {
            return;
        }
        let open: HashSet<String> = self
            .positions
            .open_positions()
            .iter()
            .map(|p| p.token_id.clone())
            .collect();
        let ghosts: Vec<String> = self
            .exit_reason_ledger
            .exit_reason_order
            .iter()
            .filter(|t| !open.contains(*t))
            .cloned()
            .collect();
        for token in ghosts {
            if self.exit_reason_ledger.exit_reasons.len() <= EXIT_REASON_TABLE_MAX {
                break;
            }
            self.exit_reason_ledger.exit_reasons.remove(&token);
            self.exit_reason_ledger.exit_reasons_evicted += 1;
        }
        while self.exit_reason_ledger.exit_reasons.len() > EXIT_REASON_TABLE_MAX {
            let Some(oldest) = self.exit_reason_ledger.exit_reason_order.pop_front() else {
                break;
            };
            if self
                .exit_reason_ledger
                .exit_reasons
                .remove(&oldest)
                .is_some()
            {
                self.exit_reason_ledger.exit_reasons_evicted += 1;
            }
        }
        self.repair_exit_reason_order();
    }

    /// Drop order entries whose reason is no longer in the map, so the deque
    /// always describes exactly the map's key set (the invariant the eviction
    /// path relies on to name the oldest entry).
    pub(crate) fn repair_exit_reason_order(&mut self) {
        self.exit_reason_ledger
            .exit_reason_order
            .retain(|t| self.exit_reason_ledger.exit_reasons.contains_key(t));
        debug_assert_eq!(
            self.exit_reason_ledger.exit_reason_order.len(),
            self.exit_reason_ledger.exit_reasons.len(),
            "exit_reason_order must mirror exit_reasons"
        );
    }

    /// The pending-close table as the panel reads it (issue #190): how many
    /// reasons are held, the bound, and what the two clean-up paths removed.
    /// `orphaned` counts entries whose position is gone — the ghost this table
    /// used to accumulate; it is 0 at rest.
    pub(crate) fn exit_reasons_view(&self) -> serde_json::Value {
        let open: HashSet<&str> = self
            .positions
            .open_positions()
            .iter()
            .map(|p| p.token_id.as_str())
            .collect();
        let orphaned = self
            .exit_reason_ledger
            .exit_reasons
            .keys()
            .filter(|t| !open.contains(t.as_str()))
            .count();
        serde_json::json!({
            "tracked": self.exit_reason_ledger.exit_reasons.len(),
            "capacity": EXIT_REASON_TABLE_MAX,
            "orphaned": orphaned,
            "evictedTotal": self.exit_reason_ledger.exit_reasons_evicted,
            "sweptTotal": self.exit_reason_ledger.exit_reasons_swept,
        })
    }

    /// The orderbook freshness budget as the panel reads it (issue #205). The
    /// engine's own value wins when an engine is installed (a backtest or a
    /// replay configures its own); without one the configured value is reported,
    /// which is what the next `install_engine` will apply.
    pub(crate) fn orderbook_freshness_view(&self) -> serde_json::Value {
        let max_stale_ms = self
            .engine
            .as_ref()
            .map(|e| e.max_orderbook_stale_ms())
            .unwrap_or(self.config.max_orderbook_stale_ms);
        serde_json::json!({
            "maxStaleMs": max_stale_ms,
            // `maxStaleMs: 0` is not "a zero budget" (which would refuse every
            // book the instant it is stamped): it is the explicit "freshness
            // check OFF". Named here so the panel never renders the two alike.
            "checkEnabled": max_stale_ms > 0,
        })
    }

    /// F4: file a close-accounting credential under a trade key. FIFO-capped —
    /// the FAILED that consumes a credential normally arrives seconds after the
    /// fill that created it, so a small window is all the pairing needs.
    /// #463: the push is journalled so the window survives a restart.
    pub(in crate::service) fn push_close_credential(
        &mut self,
        trade_id: String,
        cred: CloseCredential,
    ) {
        if trade_id.is_empty() {
            return;
        }
        while self.close_credentials.len() >= 512 {
            let (evicted, _) = self
                .close_credentials
                .pop_front()
                .expect("len checked above");
            // The journal records the eviction as consumed, so a replay after a
            // restart does not resurrect a credential the cap already dropped.
            if let Some(path) = &self.close_credential_log
                && !crate::jsonl::append(path, &CloseCredentialLine::Consumed { trade_id: evicted })
            {
                tracing::warn!(
                    path = %path.display(),
                    "close credential journal append failed (eviction) — credential kept in memory, not durable; trading continues"
                );
            }
        }
        if let Some(path) = &self.close_credential_log
            && !crate::jsonl::append(
                path,
                &CloseCredentialLine::Push {
                    trade_id: trade_id.clone(),
                    cred: Box::new(cred.clone()),
                },
            )
        {
            tracing::warn!(
                path = %path.display(),
                "close credential journal append failed (push) — credential kept in memory, not durable; trading continues"
            );
        }
        self.close_credentials.push_back((trade_id, cred));
    }

    /// F4: a FAILED status arrived for a trade whose sell fill had already
    /// fully closed a position and booked the close. Reverse every ledger that
    /// close touched, in the order the close applied them:
    ///   1. position inventory — restore the exact open row (shares, basis,
    ///      flows) and hand back the daily PnL the close added;
    ///   2. TradeDb — retract the record (JSONL line dropped, summary rebuilt);
    ///   3. per-strategy accounting — counts, fees and net PnL back out;
    ///   4. consecutive-loss breaker — remove the loss / restore the streak
    ///      the win had reset, lifting a halt this close caused.
    ///
    /// Cash needs nothing here: `apply_delta_effects` already refunded it
    /// before projecting this rollback.
    pub(in crate::service) fn unwind_closed_trade(
        &mut self,
        cred: CloseCredential,
        d: &FillDelta,
        now_ms: i64,
    ) {
        let closed = &cred.closed;
        let restored = self.positions.restore_closed(cred.restored, closed);
        if restored {
            self.persist_positions();
        }
        // The close is being withdrawn because its venue execution failed: a
        // trade that never happened must not live in the books (not even as a
        // compensating entry the win-rate maths would count).
        //
        // `NotFound` is NOT an error here — it means the append never landed (no
        // store wired) or this close was already withdrawn. The JSONL carrier
        // spelled that as a silent no-op; naming it is the only change.
        if let Some(log) = self.trade_log.as_ref() {
            let rec = crate::trade::TradeRecord::from_closed(closed);
            match log.retract(&rec, now_ms) {
                Ok(crate::contracts::store::WriteOutcome::Persisted { .. }) => {}
                Ok(other) => tracing::warn!(
                    account = %closed.account_id,
                    id = %closed.id,
                    outcome = ?other,
                    "closed trade withdrawal did not persist — the ledger may still carry this close"
                ),
                Err(crate::contracts::store::StoreError::NotFound) => tracing::debug!(
                    account = %closed.account_id,
                    id = %closed.id,
                    "closed trade to withdraw was never recorded (or is already withdrawn)"
                ),
                Err(e) => tracing::error!(
                    account = %closed.account_id,
                    id = %closed.id,
                    error = ?e,
                    "closed trade withdrawal FAILED — the ledger still carries a close that never happened"
                ),
            }
        }
        {
            let entry_fee =
                (closed.entry_fee_pct / Decimal::ONE_HUNDRED) * closed.entry_price * closed.shares;
            let exit_fee =
                (closed.exit_fee_pct / Decimal::ONE_HUNDRED) * closed.exit_price * closed.shares;
            let acc = self
                .strategy_accounting
                .entry(strategy_acc_key(
                    &closed.strategy,
                    closed.account_id.as_str(),
                ))
                .or_default();
            acc.closed_trades = acc.closed_trades.saturating_sub(1);
            if closed.net_pnl_usd >= Decimal::ZERO {
                acc.wins = acc.wins.saturating_sub(1);
            } else {
                acc.losses = acc.losses.saturating_sub(1);
            }
            acc.fees_usd -= entry_fee + exit_fee;
            acc.net_pnl_usd -= closed.net_pnl_usd;
        }
        self.breaker
            .retract(&closed.strategy, closed.net_pnl_usd, cred.streak_before);
        // E26 (§4.2): the ACCOUNT-level streak unwinds symmetrically — the
        // same retract, against the reserved `__account__:` key with the
        // count captured before the close. A reversed loss drops the account
        // streak (lifting a halt its own threshold caused); a reversed win
        // restores the streak the win had reset.
        let acct_key = crate::risk::limits::account_breaker_key(closed.account_id.as_str());
        self.breaker
            .retract(&acct_key, closed.net_pnl_usd, cred.account_streak_before);
        if !self.breaker.is_halted(&acct_key, now_ms)
            && self
                .account_gate(closed.account_id.as_str())
                .is_some_and(|g| g.reason_kind == crate::service::GateReason::AccountBreaker)
        {
            self.clear_account_gate(closed.account_id.as_str());
        }
        tracing::warn!(
            order_id = %d.order_id,
            token = %d.token_id,
            trade = %d.trade_id,
            position = %closed.id,
            inventory_restored = restored,
            net_pnl_reversed = %closed.net_pnl_usd,
            "FAILED trade reversed a full close: position inventory restored, close ledgers unwound"
        );
    }
}

impl Core {
    /// Feed realized close into Shadow Evolution 2.0 calibration & canary watch,
    /// surfacing Sim-to-Real / toxic-fill drift alerts loudly.
    pub(crate) fn record_shadow_live_close(
        &mut self,
        closed: &crate::position::ClosedPosition,
        now_ms: i64,
    ) {
        if let Some(outcome) =
            self.shadow_evolution
                .record_live_trade(&closed.strategy, closed.net_pnl_usd, now_ms)
        {
            self.emit_shadow_outcome(outcome);
        }
        if let Some(alert_reason) = self
            .shadow_evolution
            .calibration_alert_for(&closed.strategy)
        {
            let msg = format!(
                "shadow_calibration_drift [{}]: {alert_reason} — evolution paused",
                closed.strategy
            );
            tracing::warn!("{msg}");
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: msg.clone(),
            });
            self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                level: blitzkrieg_market_api::AlertLevel::Warn,
                event_type: blitzkrieg_market_api::AlertEventType::Custom(
                    "shadow_calibration_drift".to_string(),
                ),
                account_id: Some(closed.account_id.as_str().to_string()),
                venue: None,
                message: msg,
                timestamp_ms: now_ms,
            });
        }
        // Autonomous statistical lifecycle gate (Probation -> Active -> Retired
        // via 95% Bootstrap CI over verified closed trades).
        let rec = crate::trade::TradeRecord::from_closed(closed);
        let hist = self
            .recent_verified_trades
            .entry(closed.strategy.clone())
            .or_default();
        if hist.len() >= 200 {
            hist.pop_front();
        }
        hist.push_back(rec);
        let slice: Vec<crate::trade::TradeRecord> = hist.iter().cloned().collect();
        self.strategy_corr_pairs = crate::attribution::compute_strategy_live_correlation_pairs(
            &self.recent_verified_trades,
        );
        // Online Fair-Value probability calibration feedback loop: when a binary
        // position settles to expiry, feed `(predicted_fair_prob, actual_won)`
        // back into `AsianFairValueEngine` so rolling Brier Score & high-prob
        // tail overconfidence auto-tighten Student-t dispersion and leverage.
        if closed.exit_reason == ExitReason::Settlement {
            let calib_key = (
                closed.account_id.as_str().to_string(),
                closed.token_id.clone(),
            );
            if let Some(pred_prob) = self.pending_fv_predictions.remove(&calib_key) {
                let actual_won = closed.exit_price >= rust_decimal_macros::dec!(0.50);
                let snap = self
                    .fair_value_engine
                    .record_calibration_outcome(pred_prob, actual_won);
                self.persist_fair_value_calibration();
                if snap.tail_samples >= 15 && snap.tail_overconfidence_bias > 0.03 {
                    let msg = format!(
                        "fair_value_tail_overconfidence: pred={:.3} actual={:.3} bias={:+.3} brier={:.4} tail_scale={:.2} size_scale={}",
                        snap.tail_mean_predicted,
                        snap.tail_realized_win_rate,
                        snap.tail_overconfidence_bias,
                        snap.brier_score,
                        snap.effective_tail_scale,
                        snap.size_scale
                    );
                    tracing::warn!("{msg}");
                    self.emit(Event::RiskAlert {
                        code: CoreErrorCode::RiskRejected,
                        message: msg,
                    });
                }
            }
        }
        if self.lifecycle_registry.is_graveyard_enabled()
            && self.lifecycle_registry.should_auto_govern(&closed.strategy)
        {
            let prev_state = self.lifecycle_registry.state_of(&closed.strategy);
            let prev_degraded = self.lifecycle_registry.degraded_since(&closed.strategy);
            let prev_archived_len = self.lifecycle_registry.archived_records().len();
            let decision =
                self.lifecycle_registry
                    .evaluate_and_apply(&closed.strategy, &slice, now_ms);
            if self.lifecycle_registry.degraded_since(&closed.strategy) != prev_degraded
                || self.lifecycle_registry.archived_records().len() != prev_archived_len
            {
                self.persist_lifecycle_state();
            }
            if decision.next_state != prev_state {
                let msg = format!(
                    "lifecycle_gate [{}]: {:?} -> {:?} ({})",
                    closed.strategy, prev_state, decision.next_state, decision.reason
                );
                tracing::warn!("{msg}");
                if decision.next_state == crate::lifecycle_gate::LifecycleState::Retired {
                    self.emit(Event::RiskAlert {
                        code: CoreErrorCode::RiskRejected,
                        message: msg.clone(),
                    });
                    self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                        level: blitzkrieg_market_api::AlertLevel::Warn,
                        event_type: blitzkrieg_market_api::AlertEventType::Custom(
                            "lifecycle_strategy_retired".to_string(),
                        ),
                        account_id: Some(closed.account_id.as_str().to_string()),
                        venue: None,
                        message: msg,
                        timestamp_ms: now_ms,
                    });
                }
            }
        }
        // Persist updated per-account high-water equity to SQLite kernel_meta
        // via StoreApi so drawdown-adaptive sizing survives process restarts.
        let acct = closed.account_id.as_str().to_string();
        if let Ok(ledger) = self.accounts.ledger_of(&closed.account_id) {
            let open_basis: Decimal = self
                .positions
                .open_positions()
                .iter()
                .filter(|p| p.account_id == closed.account_id)
                .map(|p| p.entry_price * p.shares)
                .sum();
            let total_equity =
                (ledger.available() + ledger.reserved() + open_basis).max(Decimal::ZERO);
            let prev_peak = self
                .account_peak_equity
                .get(&acct)
                .copied()
                .unwrap_or(Decimal::ZERO);
            if total_equity > prev_peak {
                self.account_peak_equity.insert(acct, total_equity);
                if let Some(store) = self.store.as_deref() {
                    let scope = crate::store::AccountScope::new(&closed.account_id);
                    if let Err(e) = store.put_setting(
                        scope,
                        "quant.peak_equity_usd",
                        Some(&total_equity.to_string()),
                    ) {
                        tracing::warn!(
                            account = %closed.account_id,
                            error = ?e,
                            "quant.peak_equity_usd persistence failed"
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn persist_fair_value_calibration(&self) {
        let Some(store) = self.store.as_deref() else {
            return;
        };
        let state = self.fair_value_engine.export_calibration_state();
        if let Ok(json) = serde_json::to_string(&state) {
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            if let Err(e) = store.put_setting(
                scope,
                crate::fair_value::FAIR_VALUE_CALIBRATION_SETTING,
                Some(&json),
            ) {
                tracing::warn!(
                    error = ?e,
                    "fair_value calibration persistence failed"
                );
            }
        }
    }

    pub(crate) fn hydrate_lifecycle_from_boot_trades(
        &mut self,
        now_ms: i64,
        allow_auto_retire: bool,
    ) {
        let mut strategies: Vec<String> = self.recent_verified_trades.keys().cloned().collect();
        strategies.sort();
        for strategy in strategies {
            if crate::spot_panic::SpotPanicGuard::is_canonical_managed_strategy(&strategy) {
                continue;
            }
            if let Some(hist) = self.recent_verified_trades.get(&strategy) {
                let slice: Vec<crate::trade::TradeRecord> = hist.iter().cloned().collect();
                self.lifecycle_registry.hydrate_boot_trades(
                    &strategy,
                    &slice,
                    now_ms,
                    allow_auto_retire,
                );
            }
        }
    }

    /// Persist a lifecycle registry snapshot strictly through `StoreApi::put_setting`.
    /// Returns `Ok(true)` when durably persisted to SQLite, `Ok(false)` on a pure
    /// in-memory test core (no store and no account risk DB), and `Err(...)` when
    /// a durable write fails or `StoreApi` is unexpectedly detached while a DB is open.
    pub(crate) fn persist_lifecycle_registry_strict(
        &self,
        registry: &crate::lifecycle_gate::StrategyLifecycleRegistry,
    ) -> Result<bool, String> {
        let state = registry.export_persistence_state();
        let json = serde_json::to_string(&state)
            .map_err(|e| format!("lifecycle graveyard serialize failed: {e}"))?;
        if let Some(store) = self.store.as_deref() {
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            match store.put_setting(
                scope,
                crate::lifecycle_gate::LIFECYCLE_PERSISTENCE_SETTING,
                Some(&json),
            ) {
                Ok(crate::store::WriteOutcome::Persisted) => Ok(true),
                Ok(crate::store::WriteOutcome::MemoryOnly { reason }) => Err(format!(
                    "lifecycle graveyard store refused durable write ({reason:?})"
                )),
                Err(e) => Err(format!(
                    "lifecycle graveyard SQLite write failed: {}",
                    e.message
                )),
            }
        } else if self.account_risk_db.is_some() {
            Err(
                "lifecycle graveyard persistence fault: StoreApi is not attached while account_risk_db is open"
                    .to_string(),
            )
        } else {
            Ok(false)
        }
    }

    pub(crate) fn persist_lifecycle_state(&self) {
        if let Err(e) = self.persist_lifecycle_registry_strict(&self.lifecycle_registry) {
            tracing::warn!(
                error = %e,
                "lifecycle graveyard persistence failed"
            );
        }
    }

    pub(crate) fn persist_realized_slippage(&self) {
        let Some(store) = self.store.as_deref() else {
            return;
        };
        let state = self.realized_slippage.export_state();
        if let Ok(json) = serde_json::to_string(&state) {
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            if let Err(e) =
                store.put_setting(scope, crate::sre::REALIZED_SLIPPAGE_SETTING, Some(&json))
            {
                tracing::warn!(
                    error = ?e,
                    "realized slippage persistence failed"
                );
            }
        }
    }

    pub(crate) fn persist_maker_markout(&self) {
        let Some(store) = self.store.as_deref() else {
            return;
        };
        let state = self.maker_markout.export_state();
        if let Ok(json) = serde_json::to_string(&state) {
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            if let Err(e) = store.put_setting(scope, crate::sre::MAKER_MARKOUT_SETTING, Some(&json))
            {
                tracing::warn!(
                    error = ?e,
                    "maker markout persistence failed"
                );
            }
        }
    }
}

fn append_closed_trade_record(
    log: &crate::db::trades::TradeLog,
    rec: &crate::trade::TradeRecord,
    account: &str,
    pos_id: &str,
    exit_time: i64,
) {
    match log.append(rec) {
        Ok(crate::contracts::store::WriteOutcome::Persisted { .. }) => {}
        Ok(other) => tracing::error!(
            account = %account,
            id = %pos_id,
            outcome = ?other,
            "closed trade was NOT durably recorded — the ledger is missing this close"
        ),
        Err(e) => tracing::error!(
            account = %account,
            id = %pos_id,
            exit_time,
            error = ?e,
            "closed trade append failed — the ledger is missing this close"
        ),
    }
}
