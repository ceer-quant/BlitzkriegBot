//! Tick maintenance: pending-fill retry, maker-to-taker escalation, and exit sweeps.

use super::super::exit_jobs::ExitJob;
use super::super::*;

impl Core {
    // ── Maintenance: pending-fill retry + maker→taker escalation + exits ────
    pub fn tick(&mut self, now_ms: i64) -> CoreResult<()> {
        // Scheduled venue maintenance pre-drain: once per configured window,
        // actively cancel resting opening BUY orders before the venue drops.
        if !self.replay_sched()
            && let Some(win) = self.maintenance_guard.take_due_drain(now_ms)
        {
            let buy_ids: Vec<String> = self
                .ome
                .live_orders()
                .iter()
                .filter(|o| {
                    o.status.is_live()
                        && o.side == Side::Buy
                        && !crate::risk::is_close_intent(&o.internal_key)
                })
                .map(|o| o.order_id.clone())
                .collect();
            let mut cancelled = 0usize;
            for id in &buy_ids {
                if self.cancel(id, now_ms).is_ok() {
                    cancelled += 1;
                }
            }
            let msg = format!(
                "maintenance_window_pre_drain: cancelled {cancelled}/{} resting opening BUY order(s) ahead of window [{}, {}]",
                buy_ids.len(),
                win.start_ms,
                win.end_ms
            );
            tracing::warn!("{msg}");
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: msg.clone(),
            });
            self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                level: blitzkrieg_market_api::AlertLevel::Warn,
                event_type: blitzkrieg_market_api::AlertEventType::Custom(
                    "maintenance_window_pre_drain".to_string(),
                ),
                account_id: None,
                venue: None,
                message: msg,
                timestamp_ms: now_ms,
            });
        }
        // Spot Panic & Liquidity Vacuum Guard: advance cooldown clock, emit
        // state transitions, rebalance EV routing periodically, and one-shot
        // cancel resting opening BUY orders upon entering Panic / Unsure.
        // Runs identically across replay, dry, and live.
        {
            self.spot_panic_guard.tick(now_ms);
            let transitions = self.spot_panic_guard.take_transitions();
            let had_transition = !transitions.is_empty();
            for tr in transitions {
                let tag = match tr.to {
                    crate::spot_panic::SpotPanicLevel::Panic => "spot_panic_halt",
                    crate::spot_panic::SpotPanicLevel::Elevated => "spot_panic_elevated",
                    crate::spot_panic::SpotPanicLevel::Unsure => "spot_panic_unsure",
                    crate::spot_panic::SpotPanicLevel::Normal => "spot_panic_recovered",
                };
                let level = if tr.to == crate::spot_panic::SpotPanicLevel::Panic {
                    blitzkrieg_market_api::AlertLevel::Critical
                } else {
                    blitzkrieg_market_api::AlertLevel::Warn
                };
                tracing::warn!(
                    from = tr.from.as_str(),
                    to = tr.to.as_str(),
                    reason = %tr.reason,
                    "spot panic guard regime transition"
                );
                self.emit(Event::RiskAlert {
                    code: CoreErrorCode::RiskRejected,
                    message: format!("{tag}: {}", tr.reason),
                });
                self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                    level,
                    event_type: blitzkrieg_market_api::AlertEventType::Custom(tag.to_string()),
                    account_id: None,
                    venue: None,
                    message: tr.reason,
                    timestamp_ms: tr.at_ms,
                });
            }
            if had_transition && self.spot_panic_guard.auto_route_enabled() {
                self.spot_panic_guard.take_pattern_changed();
                self.spot_panic_guard.take_micro_vol_tier_changed();
                self.last_auto_route_rebalance_ms = now_ms;
                let _ = self.apply_auto_strategy_routing("regime_transition", now_ms);
            } else if self.spot_panic_guard.take_micro_vol_tier_changed()
                && self.spot_panic_guard.auto_route_enabled()
            {
                self.spot_panic_guard.take_pattern_changed();
                self.last_auto_route_rebalance_ms = now_ms;
                let _ = self.apply_auto_strategy_routing("micro_vol_transition", now_ms);
            } else if self.spot_panic_guard.take_pattern_changed()
                && self.spot_panic_guard.auto_route_enabled()
            {
                self.last_auto_route_rebalance_ms = now_ms;
                let _ = self.apply_auto_strategy_routing("pattern_transition", now_ms);
            } else if self.spot_panic_guard.auto_route_enabled()
                && now_ms > 0
                && now_ms.saturating_sub(self.last_auto_route_rebalance_ms) >= 30_000
            {
                self.last_auto_route_rebalance_ms = now_ms;
                let _ = self.apply_auto_strategy_routing("micro_vol_rebalance", now_ms);
            }
            if let Some(reason) = self.spot_panic_guard.take_due_drain() {
                let drain_all_non_close = self.spot_panic_guard.is_unsure();
                let buy_ids: Vec<String> = self
                    .ome
                    .live_orders()
                    .iter()
                    .filter(|o| {
                        o.status.is_live()
                            && o.side == Side::Buy
                            && !crate::risk::is_close_intent(&o.internal_key)
                            && (drain_all_non_close
                                || !self.spot_panic_guard.is_strategy_exempt(&o.strategy))
                    })
                    .map(|o| o.order_id.clone())
                    .collect();
                let mut cancelled = 0usize;
                for id in &buy_ids {
                    if self.cancel(id, now_ms).is_ok() {
                        cancelled += 1;
                    }
                }
                tracing::warn!(
                    cancelled,
                    total = buy_ids.len(),
                    %reason,
                    "spot_panic_halt: cancelled resting opening BUY orders"
                );
            }
        }
        self.run_post_fill_toxicity_watch(now_ms);
        if !self.replay_sched() {
            // Scheduled autonomous strategy graveyard sweep (hourly) and daily
            // UTC rollover Shadow Evolution report persistence & alerting.
            if now_ms > 0 {
                const GRAVEYARD_SWEEP_INTERVAL_MS: i64 = 3_600_000;
                if self.last_graveyard_sweep_ms == 0
                    || now_ms.saturating_sub(self.last_graveyard_sweep_ms)
                        >= GRAVEYARD_SWEEP_INTERVAL_MS
                {
                    self.last_graveyard_sweep_ms = now_ms;
                    let _ = self.run_graveyard_sweep(now_ms);
                }
                let utc_day = now_ms.div_euclid(86_400_000);
                if self.last_daily_report_utc_day == 0 {
                    self.last_daily_report_utc_day = utc_day;
                } else if utc_day > self.last_daily_report_utc_day {
                    self.last_daily_report_utc_day = utc_day;
                    let _ = self.run_daily_evolution_report(now_ms);
                }
            }
        }
        {
            // Hedge Market Regime Guard: couple macro SpotPanicGuard stress,
            // monitor unpaired-leg cascade stress, advance cooldown hysteresis,
            // emit regime transitions, and one-shot cancel resting FRESH
            // opening pair_* BUY orders upon entering TrendShock or macro stress
            // (never cancelling gap-fill completion legs).
            self.hedge_regime_guard.on_macro_stress(
                self.spot_panic_guard.level(),
                self.spot_panic_guard.last_reason(),
                now_ms,
            );
            let hedge_open: Vec<_> = self
                .positions
                .open_positions()
                .iter()
                .filter(|p| crate::position::is_hedge_strategy(&p.strategy))
                .collect();
            let mut aged_unpaired = 0usize;
            let mut near_force_hedge = 0usize;
            for p in &hedge_open {
                let has_counterpart = hedge_open.iter().any(|other| {
                    other.account_id == p.account_id
                        && other.condition_id == p.condition_id
                        && other.direction != p.direction
                        && other.shares > Decimal::ZERO
                });
                if !has_counterpart && p.shares > Decimal::ZERO {
                    if now_ms.saturating_sub(p.entered_at_ms) >= 15_000 {
                        aged_unpaired += 1;
                    }
                    let near = self
                        .books
                        .get(&p.token_id)
                        .and_then(|b| b.best_bid())
                        .is_some_and(|px| {
                            px <= self.hedge_config.force_hedge_leg_price
                                + rust_decimal_macros::dec!(0.08)
                        });
                    if near {
                        near_force_hedge += 1;
                    }
                }
            }
            self.hedge_regime_guard
                .on_unpaired_stress(aged_unpaired, near_force_hedge, now_ms);
            self.hedge_regime_guard.tick(now_ms);
            for tr in self.hedge_regime_guard.take_transitions() {
                let tag = match tr.to {
                    crate::service::HedgeMarketRegime::TrendShock => "hedge_regime_trend_shock",
                    crate::service::HedgeMarketRegime::Transition => "hedge_regime_transition",
                    crate::service::HedgeMarketRegime::Chop => "hedge_regime_recovered",
                };
                let level = if tr.to == crate::service::HedgeMarketRegime::TrendShock {
                    blitzkrieg_market_api::AlertLevel::Warn
                } else {
                    blitzkrieg_market_api::AlertLevel::Info
                };
                tracing::info!(
                    from = tr.from.as_str(),
                    to = tr.to.as_str(),
                    reason = %tr.reason,
                    "hedge market regime transition"
                );
                self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                    level,
                    event_type: blitzkrieg_market_api::AlertEventType::Custom(tag.to_string()),
                    account_id: None,
                    venue: None,
                    message: tr.reason,
                    timestamp_ms: tr.at_ms,
                });
            }
            if let Some(reason) = self.hedge_regime_guard.take_due_drain() {
                let open_pos = self.positions.open_positions();
                let fresh_pair_buys: Vec<String> = self
                    .ome
                    .live_orders()
                    .iter()
                    .filter(|o| {
                        o.status.is_live()
                            && !o.cancel_requested
                            && o.side == Side::Buy
                            && crate::position::is_hedge_strategy(&o.strategy)
                            && !crate::risk::is_close_intent(&o.internal_key)
                            && !open_pos.iter().any(|p| {
                                p.account_id == o.account_id
                                    && p.strategy == o.strategy
                                    && p.condition_id == o.condition_id
                                    && p.direction != parse_direction(&o.direction)
                                    && p.shares > Decimal::ZERO
                            })
                    })
                    .map(|o| o.order_id.clone())
                    .collect();
                let mut cancelled = 0usize;
                for id in &fresh_pair_buys {
                    if self.cancel(id, now_ms).is_ok() {
                        cancelled += 1;
                    }
                }
                self.hedge_regime_guard.note_cancelled_resting(cancelled);
                tracing::info!(
                    cancelled,
                    total = fresh_pair_buys.len(),
                    %reason,
                    "hedge_regime_trend_shock: cancelled fresh resting pair BUY orders"
                );
            }
            for (shock_asset, reason) in self.hedge_regime_guard.take_due_asset_drains() {
                let open_pos = self.positions.open_positions();
                let asset_fresh_buys: Vec<String> = self
                    .ome
                    .live_orders()
                    .iter()
                    .filter(|o| {
                        o.status.is_live()
                            && !o.cancel_requested
                            && o.side == Side::Buy
                            && o.asset.eq_ignore_ascii_case(&shock_asset)
                            && crate::position::is_hedge_strategy(&o.strategy)
                            && !crate::risk::is_close_intent(&o.internal_key)
                            && !open_pos.iter().any(|p| {
                                p.account_id == o.account_id
                                    && p.strategy == o.strategy
                                    && p.condition_id == o.condition_id
                                    && p.direction != parse_direction(&o.direction)
                                    && p.shares > Decimal::ZERO
                            })
                    })
                    .map(|o| o.order_id.clone())
                    .collect();
                if !asset_fresh_buys.is_empty() {
                    let mut cancelled = 0usize;
                    for id in &asset_fresh_buys {
                        if self.cancel(id, now_ms).is_ok() {
                            cancelled += 1;
                        }
                    }
                    self.hedge_regime_guard.note_cancelled_resting(cancelled);
                    tracing::info!(
                        asset = %shock_asset,
                        cancelled,
                        total = asset_fresh_buys.len(),
                        %reason,
                        "hedge_regime_asset_shock: cancelled fresh resting pair BUY orders for shocked asset"
                    );
                }
            }
            // Live Market-Making real-time safety pull: immediately cancel all
            // resting MarketMaking opening BUY quotes on TrendShock or Dead-Man's
            // Switch RTT breach (closing SELL exits are never touched).
            if self.has_live_market_making_opening_buys() {
                if self.hedge_regime_guard.state() == crate::service::HedgeMarketRegime::TrendShock
                {
                    self.pull_live_market_making_quotes("regime_trend_shock", now_ms);
                } else if self.slow_mm.dead_man_triggered() {
                    self.pull_live_market_making_quotes("dead_man_rtt_exceeded", now_ms);
                }
            }

            // Regime-linked early Taker rescue: when a single pair_* leg has
            // been unpaired for >= 10s AND moved adversely (both held bid drop
            // >= 0.08 and pair cost >= 1.08, OR severe pair cost >= 1.12 on a
            // fresh book) WHILE HedgeRegimeGuard confirms genuine directional
            // market stress AGAINST this leg (never triggered by unpaired-only
            // self-feedback or favorable moves), immediately retire any resting
            // opposite Maker and cross as Taker instead of dragging to 0.20/0.80.
            if self.hedge_config.enabled && self.hedge_config.regime_gate_enabled {
                const EARLY_RESCUE_MIN_AGE_MS: i64 = 10_000;
                const EARLY_RESCUE_MAX_BOOK_AGE_MS: i64 = 5_000;
                let adverse_threshold = rust_decimal_macros::dec!(0.08);
                let pair_cost_threshold = rust_decimal_macros::dec!(1.08);
                let severe_pair_cost_threshold = rust_decimal_macros::dec!(1.12);
                let taker_slippage = rust_decimal_macros::dec!(0.03);
                let max_taker_px = rust_decimal_macros::dec!(0.99);

                let open_pos = self.positions.open_positions();
                let live_orders = self.ome.live_orders();
                let mut rescues: Vec<(OrderRequest, Decimal, Decimal, i64)> = Vec::new();
                for p in open_pos {
                    if !crate::position::is_hedge_strategy(&p.strategy)
                        || p.strategy == crate::service::helpers::ARB_STRATEGY
                        || p.shares <= Decimal::ZERO
                        || p.partner_token_id.is_empty()
                        || (p.expires_at_ms > 0 && p.expires_at_ms <= now_ms)
                    {
                        continue;
                    }
                    let age_ms = now_ms.saturating_sub(p.entered_at_ms);
                    if age_ms < EARLY_RESCUE_MIN_AGE_MS {
                        continue;
                    }
                    let held_is_up = p.direction == SignalDirection::Up;
                    if !self
                        .hedge_regime_guard
                        .is_asset_adversely_stressed(&p.asset, held_is_up, now_ms)
                    {
                        continue;
                    }
                    let opp_shares: Decimal = open_pos
                        .iter()
                        .filter(|other| {
                            other.account_id == p.account_id
                                && other.condition_id == p.condition_id
                                && other.direction != p.direction
                        })
                        .map(|other| other.shares)
                        .sum();
                    let unpaired = (p.shares - opp_shares).max(Decimal::ZERO);
                    if unpaired <= Decimal::ZERO {
                        continue;
                    }
                    let has_live_taker = live_orders.iter().any(|o| {
                        o.status.is_live()
                            && !o.cancel_requested
                            && o.side == Side::Buy
                            && o.mode == FillPolicy::Taker
                            && o.account_id == p.account_id
                            && o.token_id == p.partner_token_id
                    });
                    if has_live_taker {
                        continue;
                    }
                    let entry_px = p.cost_usd / p.shares;
                    let current_bid = self.books.get(&p.token_id).and_then(|b| {
                        (b.received_ms <= 0
                            || now_ms.saturating_sub(b.received_ms) <= EARLY_RESCUE_MAX_BOOK_AGE_MS)
                            .then(|| b.best_bid())
                            .flatten()
                    });
                    let Some(opp_ask) = self.books.get(&p.partner_token_id).and_then(|b| {
                        (b.received_ms <= 0
                            || now_ms.saturating_sub(b.received_ms) <= EARLY_RESCUE_MAX_BOOK_AGE_MS)
                            .then(|| b.best_ask())
                            .flatten()
                    }) else {
                        continue;
                    };
                    if opp_ask <= Decimal::ZERO {
                        continue;
                    }
                    let adverse_bid =
                        current_bid.is_some_and(|bid| entry_px - bid >= adverse_threshold);
                    let pair_cost = entry_px + opp_ask;
                    let confirmed_adverse = (adverse_bid && pair_cost >= pair_cost_threshold)
                        || pair_cost >= severe_pair_cost_threshold;
                    if !confirmed_adverse {
                        continue;
                    }
                    let opp_dir = match p.direction {
                        SignalDirection::Up => "down",
                        SignalDirection::Down => "up",
                    };
                    let round_slot = self.books_round_slot(&p.partner_token_id).unwrap_or(0);
                    let limit_px = (opp_ask + taker_slippage).min(max_taker_px);
                    let req = OrderRequest {
                        token_id: p.partner_token_id.clone(),
                        condition_id: p.condition_id.clone(),
                        side: Side::Buy,
                        mode: FillPolicy::Taker,
                        price: limit_px,
                        size: unpaired,
                        internal_key: format!(
                            "{}:{}:{}:{}:regime_rescue",
                            p.strategy, p.asset, opp_dir, round_slot
                        ),
                        strategy: p.strategy.clone(),
                        asset: p.asset.clone(),
                        direction: opp_dir.to_string(),
                        round_slot,
                        account_id: p.account_id.clone(),
                    };
                    rescues.push((req, entry_px, opp_ask, age_ms));
                }

                for (req, entry_px, opp_ask, age_ms) in rescues {
                    self.retire_resting_maker_for_hedge_rescue(&req, now_ms);
                    match self.place(req.clone(), 0, now_ms) {
                        Ok((order_id, status)) => {
                            let msg = format!(
                                "状态机联动提前强对冲：{} 单腿滞留 {}s (开仓价 {:.3}，对侧卖一 {:.3})，已撤对侧挂单并提交 Taker 锁损 {} 股 (order {}, status {:?})",
                                req.asset,
                                age_ms / 1_000,
                                entry_px,
                                opp_ask,
                                req.size,
                                order_id,
                                status
                            );
                            tracing::warn!(
                                asset = %req.asset,
                                strategy = %req.strategy,
                                order_id = %order_id,
                                size = %req.size,
                                opp_ask = %opp_ask,
                                age_sec = age_ms / 1_000,
                                "hedge_regime_early_rescue: submitted early taker rescue"
                            );
                            self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                                level: blitzkrieg_market_api::AlertLevel::Warn,
                                event_type: blitzkrieg_market_api::AlertEventType::Custom(
                                    "hedge_regime_early_rescue".to_string(),
                                ),
                                account_id: Some(req.account_id.as_str().to_string()),
                                venue: None,
                                message: msg,
                                timestamp_ms: now_ms,
                            });
                        }
                        Err(err) => {
                            tracing::warn!(
                                asset = %req.asset,
                                strategy = %req.strategy,
                                token = %req.token_id,
                                error = %err.message,
                                "hedge_regime_early_rescue: taker rescue placement refused"
                            );
                        }
                    }
                }
            }
        }
        // A folded run of identical rejections lands once its window closes.
        self.intent_audit.flush_due(now_ms);
        // #351: advance in-flight taker legs — the tick path covers rounds
        // where the clock moves without data events (the replay tail keeps
        // reporting legs after the last event). A no-op when no leg waits.
        self.drain_inflight_takers(now_ms);
        // Evict stale expired-round orderbooks (> 2h idle, no open position or
        // live order) and closed-position wick warning stamps so 7x24 runs on
        // 2H2G hosts keep bounded RSS. O(1) fast-path when below threshold.
        if self.books.len() > 256 {
            const BOOK_EVICT_AGE_MS: i64 = 2 * 3_600 * 1_000;
            let cutoff = now_ms.saturating_sub(BOOK_EVICT_AGE_MS);
            let active_tokens: std::collections::HashSet<&str> = self
                .positions
                .open_positions()
                .iter()
                .map(|p| p.token_id.as_str())
                .chain(
                    self.ome
                        .live_orders()
                        .into_iter()
                        .map(|o| o.token_id.as_str()),
                )
                .collect();
            self.books.retain(|tok, book| {
                book.received_ms <= 0
                    || book.received_ms >= cutoff
                    || active_tokens.contains(tok.as_str())
            });
        }
        if self.thesis_wick_warned_at.len() > 64 || self.hedge_exit_maker_cooldown_ms.len() > 64 {
            let open_ids: std::collections::HashSet<&str> = self
                .positions
                .open_positions()
                .iter()
                .map(|p| p.id.as_str())
                .collect();
            self.thesis_wick_warned_at
                .retain(|pid, _| open_ids.contains(pid.as_str()));
            self.hedge_exit_maker_cooldown_ms
                .retain(|pid, _| open_ids.contains(pid.as_str()));
        }
        // Flush the market-data archive at most once a second, so a reader of the
        // live file stays close behind without paying a write syscall every tick
        // (P-1.3).
        if let Some(a) = self.event_archive.as_mut() {
            a.flush_if_due(now_ms, 1000);
            // Refresh cached volume free-space at the same 1s cadence. status()
            // and the panel banner read that cache; they must not `statvfs`
            // on the 10ms tick path (DRE-6).
            a.refresh_free_bytes_if_due(now_ms, 1000);
        }
        // Issue #669: the archive's stop (disk floor / lock / io / session cap)
        // is otherwise a single journal warn line — the external operator who
        // reported it found the silent corpus loss FIVE DAYS later with a manual
        // `df`. Fold the live recording state through the last-seen slot and
        // say it OUT LOUD on the `true → false` edge, exactly once: the risk
        // alert carries the stop reason and what is being lost (backtest
        // corpus). Staying stopped is silent; the panel banner reads
        // `stats.archive` continuously. `false → true` cannot happen (a stopped
        // archive never restarts) but resets the slot defensively.
        if let Some(a) = self.event_archive.as_ref() {
            // Read recording() — not status() — here. status() used to call
            // statvfs on every 10ms tick against the archive volume.
            let recording = a.recording();
            if self.archive_recording_last && !recording {
                let message = "事件归档停录——回测语料不再记录；请清理磁盘或调整归档上限后重启会话"
                    .to_string();
                eprintln!("core: {message}");
                tracing::error!("{}", message);
                self.note_error(
                    &CoreError::new(CoreErrorCode::Internal, message.clone()),
                    now_ms,
                );
                self.emit(Event::RiskAlert {
                    code: CoreErrorCode::Internal,
                    message,
                });
            }
            self.archive_recording_last = recording;
        }

        // E29 (§12.2): the still-growing bars push at most 1/s per
        // `(symbol, interval)` — the "正在长" preview a chart draws translucent.
        // CLOSED bars are pushed by `engine_on_data` the instant they close and
        // are NEVER subject to this throttle (a swallowed close would leave the
        // chart missing that bar forever). The throttle is per bucket on the
        // CORE's clock, shared by every subscribed session.
        // Replay gate (issue #409 P0, 39.5× measured): the pass is skipped
        // wholesale under `replay_sched()`. Its events are live-panel
        // decoration and NOTHING in a replay consumes them — the backtest
        // drain matches every event it cares about by name and drops
        // `KlineUpdate` in `_ => {}`; the `next_replay_wake_ms` probe has
        // never armed a wake for this pass (its only throttle state is the
        // local 1/s fold); and `engine_on_data` pushes CLOSED bars on its
        // own path, untouched by this gate. The per-bucket 1/s fold, the
        // "one bar one push" contract and the close-vs-preview split are all
        // live semantics; dropping them in replay changes no byte of the
        // report — the A/B in docs/perf/backtest-perf-plan.md measured the
        // output bit-identical with the pass off.
        // Low-spec VPS profile also skips the cosmetic 1s growing-bar preview
        // broadcast (closed bars still push immediately on `engine_on_data`).
        if !self.replay_sched()
            && !self.config.low_spec_mode
            && self.config.performance.enable_kline_preview
        {
            let mut due_bars: Vec<crate::kline::Kline> = Vec::new();
            if let Some(engine) = self.engine.as_ref() {
                for bar in engine.kline_current_bars_iter() {
                    let due = self
                        .kline_preview_last_ms
                        .get(bar.symbol.as_str())
                        .and_then(|by_iv| by_iv.iter().find(|(iv, _)| *iv == bar.interval))
                        .is_none_or(|(_, last)| now_ms - *last >= 1_000);
                    if due {
                        due_bars.push(bar.clone());
                    }
                }
            }
            for bar in due_bars {
                let by_iv = match self.kline_preview_last_ms.get_mut(bar.symbol.as_str()) {
                    Some(v) => v,
                    None => self
                        .kline_preview_last_ms
                        .entry(bar.symbol.clone())
                        .or_default(),
                };
                if let Some((_, last)) = by_iv.iter_mut().find(|(iv, _)| *iv == bar.interval) {
                    *last = now_ms;
                } else {
                    by_iv.push((bar.interval, now_ms));
                }
                self.emit(Event::KlineUpdate { kline: bar });
            }
        }

        // Retry buffered fills (orders registered since the event arrived).
        let pending = self.ome.drain_pending(now_ms)?;
        for outcome in pending {
            self.report_fill_outcome(outcome, now_ms);
        }

        // Settlement (issue #175): a position past its market's expiry has to
        // become cash, and only the news of the market's resolution can do it.
        // Runs before the audit so the money a settlement moves is accounted in
        // the same round it happens (the ordering is free: `drive_settlement` is
        // a no-op in live mode, where resolutions arrive from the venue).
        // Replay fast path: the whole pass is a pure function of the position
        // set and the two deadline clocks (query re-query, redemption retry) —
        // skipped until the position set changes, the earliest expiry passes,
        // or a deadline arrives. A skipped tick would have dispatched nothing
        // and stamped nothing, so every dispatch keeps its exact stamp.
        // A pending merge claim joins the deadlines: its dispatch clock must
        // keep ticking even when nothing else in the pass moves.
        let settlement_pass = !self.replay_sched()
            || self.fast_path.fast_positions_dirty
            || now_ms >= self.fast_path.fast_next_expiry_ms
            || now_ms >= self.settlement.next_query_deadline_ms()
            || now_ms >= self.settlement.next_redemption_ms()
            || now_ms >= self.settlement.next_merge_ms();
        if settlement_pass {
            self.drive_settlement(now_ms);
            // A market we are watching whose verdict never arrives strands the
            // position: say so once per episode (the panel carries
            // `blindSinceMs` continuously, this is the alert). The blind edge
            // only changes when queries/answers move, so riding the same gate
            // delays the alert at most to the next deadline tick.
            self.alert_if_settlement_blind(now_ms);
            // #684: same gate, one step further — a market the venue will
            // STRUCTURALLY never answer (expired rounds drop out of the updown
            // list) cannot be settled by waiting. The sweep only fires when
            // `unanswered_since` names it, so a healthy book pays one
            // hash-set build per settlement pass and nothing else.
            self.run_expiry_fallback_sweep(now_ms);
            // Issue #991 boundary 1: receivable aging — one edge warn when the
            // oldest fallback claim crosses BK_RECEIVABLE_MAX_AGE_MS. Rides
            // the same settlement-pass gate: the claim set only moves here.
            self.check_receivable_aging(now_ms);
        }

        // Accounting audit (issue #189): the kernel's own periodic three-way money
        // check, so drift is caught (and blocks new entries) even when nothing
        // external is polling. Cheap: sums over live orders and open positions.
        if self.config.audit_interval_sec > 0 {
            let due = self.audit.last_at_ms == 0
                || now_ms - self.audit.last_at_ms >= self.config.audit_interval_sec * 1000;
            if due {
                self.run_accounting_audit(now_ms);
            }
        }

        // Resume entries when a per-strategy breaker cooldown elapses (KI-10):
        // each strategy resumes independently and is reported by name.
        for strategy in self.breaker.maybe_resume_all(now_ms) {
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: format!(
                    "breaker cooldown elapsed — resuming new entries for strategy {strategy}"
                ),
            });
        }

        // 探针 10s 汇总（任务二 1-3，受控时钟）：tick 断流 / spot 失效的周期
        // 判定只由调用方传入的 `now_ms` 驱动——生产是墙钟，回放是虚拟时钟，
        // 同一函数、同一节奏，无墙钟窗口（memory: wallclock-test-flake 处方）。
        // 只观测：warn + 计数，不拦截任何东西。
        if self.probe_summary_due(now_ms) {
            self.probe_run_summary(now_ms);
        } else {
            // 非汇总 tick：汇总读过的窗口自此重新计数。
            self.probe_health.probe_ticks.clear_window_if_consumed();
        }

        // Persist finalized near-miss records (blocked signals + their paths).
        if let Some(path) = self.config.near_miss_path.clone() {
            let recs = self
                .engine
                .as_mut()
                .map(|e| e.take_near_misses(now_ms))
                .unwrap_or_default();
            if !recs.is_empty() {
                if let Some(worker) = self.async_persist.as_ref() {
                    worker.enqueue_near_misses(std::path::PathBuf::from(&path), recs);
                } else if let Err(e) =
                    crate::shadow::persist_near_misses(std::path::Path::new(&path), &recs)
                {
                    tracing::warn!(error = %e, path = %path, "near-miss persist failed");
                }
            }
        }

        // #173: roll the daily-loss budget at the UTC day boundary BEFORE the
        // exit checks, so a close that lands on the new day is counted in it
        // — and report the state that gates entries: the roll itself (audit
        // trail), a restored/just-tripped breaker, and #177's withheld stops.
        self.roll_daily_budget(now_ms);
        self.emit_daily_trip();

        // Evaluate exits for every open position and place a closing SELL.
        self.run_exit_checks(now_ms)?;
        // Replay fast path: the dirty-token set is consumed by this cycle's
        // valuation — clear it here (not inside run_exit_checks, whose early
        // returns would skip the clear) so it never becomes a permanent
        // over-approximation. Inserts landing between here and the next
        // tick's exit pass are events that arrive after this point by
        // construction, so nothing is lost. #390 (nofast): the same set wakes
        // the deadline-scheduled ladder, so it is cleared here on the nofast
        // path too — after `run_exit_checks` had its look.
        self.fast_path.fast_dirty_tokens.clear();
        if self.replay_sched() && !self.config.backtest_fast {
            // #390 (merged maintenance): re-arm the single maintenance
            // deadline — the merged pass's own 1 s beat (report stamps are
            // quantised here in the base) plus the earliest position expiry
            // (time-to-expiry rules). Between these, a quiet grid re-observes
            // the previous run's inputs; dirty tokens wake the pass early on
            // their own.
            self.fast_path.fast_next_exit_deadline_ms = self
                .positions
                .next_maintenance_deadline_ms(now_ms, EXIT_REPORT_BEAT_MS)
                .unwrap_or(i64::MAX);
        }

        // #177: a protective stop the wick guard withheld is an event, not a
        // silent no-op — review must be able to see "should have triggered".
        self.emit_suppressed_stops();

        // #457: an order resting on an EXPIRED round can never fill — close it
        // BEFORE the escalation sweep, so a dead round is never chased.
        // Live-clock only (see the sweep's own replay note).
        self.run_expiry_sweep(now_ms);
        // Cancel stale or runaway single-leg resting Maker opening BUY orders
        // before they get picked off by adverse selection on reversals.
        self.run_stale_maker_entry_sweep(now_ms);
        // E-VA companion: a pair leg whose partner is gone (filled one way,
        // cancelled the other) past the landing grace window is a naked leg —
        // alert once, flatten it. Governed atomic scopes only; live path
        // only (the nofast replay loop keeps its own shape).
        self.run_pair_orphan_sweep(now_ms);
        // Escalate due maker_then_taker orders: cancel maker, cross as taker.
        // Replay fast path: the sweep over every live order runs only when
        // the order set changed, or when the earliest armed escalation
        // deadline has arrived — between those, no `escalate_at_ms` can be
        // due (arming never moves a deadline earlier than the sweep that
        // would notice it recomputes the floor).
        if !self.replay_sched()
            || self.fast_path.fast_orders_dirty
            || now_ms >= self.fast_path.fast_next_escalation_ms
        {
            self.run_escalation_sweep(now_ms)?;
            if self.replay_sched() {
                self.fast_path.fast_orders_dirty = false;
                self.fast_path.fast_next_escalation_ms = self.ome.next_escalation_ms();
            }
        }
        Ok(())
    }

    /// #461 Fix 2/4: the COMPLETE risk verdict an escalated taker leg must
    /// pass before the maker is touched. Both escalation paths (the timer
    /// sweep and the post-only WouldCross reaction) share this ONE function —
    /// there is no third vocabulary.
    ///
    /// Layers, in order:
    ///   1. `check_with_equity` with the REAL account balance — the bare
    ///      `risk.check` the paths used before passed equity 0, which
    ///      silently disabled the #202 equity-relative cap at the exact
    ///      moment the order chases the worst price on the book;
    ///   2. `judge_entry` (the nine systemic limits) when any bound is armed
    ///      — the same verdict the arbitration pipeline hands strategy
    ///      entries, so chasing cannot outrun a cap the entry obeyed;
    ///   3. the PAIR-COST hard cap: for an entry whose condition already has
    ///      a counterpart position (a maker leg that filled or is filling),
    ///      `pair_paid + chase_cost <= $1.00` — a binary pair redeems exactly
    ///      $1, so a higher total is a GUARANTEED loss, not a risk. The
    ///      "entry gate forbids" comment in `PositionManager::merge_condition`
    ///      asserted this invariant; this is the code that makes it true.
    ///
    /// Returns Err with the reason; the caller keeps the maker resting (timer
    /// path) or books the rejection (WouldCross path) — the escalation intent
    /// survives either way via the normal re-arm/backoff machinery.
    pub(crate) fn escalation_guard(
        &self,
        req: &OrderRequest,
        chase_price: Decimal,
    ) -> Result<(), String> {
        // 1. The ordinary submission gate, with the account's real equity.
        let equity = self
            .accounts
            .ledger_of(&req.account_id)
            .map(|l| l.balance())
            .unwrap_or(Decimal::ZERO);
        if let Err(e) = self.risk.check_with_equity(req, equity) {
            return Err(e.message);
        }
        // 2. The systemic per-account limits (issue #983: no global caps).
        //    Armed bounds judge this entry exactly as the pipeline would judge
        //    a fresh strategy entry — ENTRIES only: a close-intent leg (the
        //    maker→taker escalation of a resting exit, #963) is the way OUT of
        //    a position, and the sizing caps bound NEW exposure, never the way
        //    out (#174 — the same doctrine `check_with_equity` applies to the
        //    kill switch above). A max_position_size < 1 or a single-loss cap
        //    smaller than one share's stop must never trap an exit.
        let account_limits = self.risk.account_limits(req.account_id.as_str());
        if account_limits.any_armed() && !is_close_intent(&req.internal_key) {
            // Same doctrine as the pipeline gate: a holder's bound stop is
            // the wide containment width the walker will actually enforce.
            // #963: the ordinary path sizes against the WIDEST stop the ramp
            // ever produces (the base — a fresh position's stop IS the base,
            // and the ramp only tightens with time held), not the tightest:
            // passing 0 sized against the 10% floor while the ladder
            // enforced the 12% base — a 1.2× hole in the single-loss cap.
            let holder = self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_holds_to_settlement(&req.strategy));
            let exit_cfg = self.exit_config_for(&req.account_id);
            let bound_stop_pct = if holder {
                crate::exit_policy::holder_effective_stop_pct(0, &exit_cfg)
            } else {
                crate::exit_policy::effective_stop_pct(exit_cfg.stop_loss_pct, i64::MAX, &exit_cfg)
            };
            if let crate::risk::limits::EntryJudgment::Reject { detail, .. } =
                crate::risk::limits::judge_entry_account(
                    account_limits,
                    chase_price,
                    req.size,
                    bound_stop_pct,
                )
            {
                return Err(detail);
            }
        }
        Ok(())
    }

    /// Escalate due maker_then_taker orders: cancel the resting maker, cross
    /// the remainder as a taker. Extracted from `tick` so the replay fast
    /// path can gate the sweep (order-set dirty OR earliest deadline due)
    /// without duplicating the submission rules.
    pub(crate) fn run_escalation_sweep(&mut self, now_ms: i64) -> CoreResult<()> {
        let due: Vec<EscalationTarget> = self
            .ome
            .live_orders()
            .into_iter()
            .filter(|o| o.escalate_at_ms.map(|t| t <= now_ms).unwrap_or(false))
            .map(|o| {
                (
                    o.order_id.clone(),
                    o.side,
                    o.size - o.filled_size,
                    o.token_id.clone(),
                    o.condition_id.clone(),
                    o.strategy.clone(),
                    o.asset.clone(),
                    o.direction.clone(),
                    o.round_slot,
                    // The maker's own timeout, rebuilt from when it was
                    // armed: a re-armed clock waits the same interval again.
                    o.escalate_at_ms.unwrap_or(now_ms) - o.submitted_at_ms,
                    // E28 (§9.2): the taker leg spends from the maker's account.
                    o.account_id.clone(),
                    // #963: whether the maker was a CLOSE — the escalated
                    // taker must keep the close-intent status (the kill
                    // switch, the family gate and the escalation guard all
                    // hatch closes), which the plain `{id}:escalated` key of
                    // an entry leg does not carry.
                    is_close_intent(&o.internal_key),
                )
            })
            .collect();
        // #774 test seam: a fill that lands exactly between the snapshot just
        // taken and the cancel below. Production has no mutation point there
        // (the sweep runs under the core lock), so the regression test stages
        // the fill and it is applied — through the ordinary fill path — here.
        #[cfg(test)]
        if let Some(fill) = self.test_escalation_snapshot_fill.take() {
            self.ingest_fill(fill, now_ms)?;
        }
        for (
            id,
            side,
            remaining,
            token,
            condition,
            strategy,
            asset,
            direction,
            slot,
            timeout,
            account_id,
            close_leg,
        ) in due
        {
            if remaining <= Decimal::ZERO {
                continue;
            }
            // Reprice the taker leg from the CURRENT book before touching the
            // maker: the resting limit is a passive price — a live FOK stated
            // there would be killed, so escalating to it just moves the
            // failure. If the book cannot cover the remaining size even at
            // the extreme of the grid, leave the maker resting and re-arm the
            // clock: no venue traffic, the entry intent stays alive.
            let cap = if side == Side::Buy {
                Decimal::new(99, 2)
            } else {
                Decimal::new(1, 2)
            };
            let Some((_, worst)) = self.marketable_walk(side, &token, remaining, cap, now_ms)
            else {
                self.ome.set_escalation(&id, now_ms + timeout)?;
                continue;
            };
            // issue 568 阶段一：定时 escalation 的追单是同一入腿事实链的
            // 续段 —— 成交/死亡事实寻址回声明腿（原腿 cancel 的死亡事实已
            // 落账；续段 key 在追单 place 前登记，其 Taker 成交照旧记账）。
            self.pair_book.bind_continuation(
                &strategy,
                account_id.as_str(),
                &token,
                &format!("{id}:escalated"),
            );
            // #963: a CLOSE leg's chase keeps the close-intent status under
            // the dedicated `exit-escalated:` prefix — the plain
            // `{id}:escalated` key of an entry leg would strip every close
            // hatch (kill switch, family gate, the guard's systemic
            // exemption) from the one order that must never be trapped.
            let escalated_key = if close_leg {
                format!("exit-escalated:{id}")
            } else {
                format!("{id}:escalated")
            };
            let mut req = OrderRequest {
                token_id: token,
                condition_id: condition,
                side,
                mode: FillPolicy::Taker,
                price: worst,
                size: remaining,
                internal_key: escalated_key,
                strategy,
                asset,
                direction,
                round_slot: slot,
                // E28 (§9.2): the escalated leg spends from the maker's own
                // account.
                account_id: account_id.clone(),
            };
            // The maker is about to be cancelled to make room for this leg, so
            // the FULL risk verdict gets the first word — the same verdict the
            // submission path will apply a moment later (#461: real equity +
            // systemic limits + the pair-cost cap, one function for both
            // escalation paths). `marketable_walk` only asks whether the
            // book HAS depth at the grid's extreme; it does not ask whether
            // this core may afford it. With a per-order notional cap, the
            // affordable price is `cap / size`, and a book that only offers
            // depth above it (a one-sided 0.99 ask is the everyday case) makes
            // a naive escalation cancel the maker and THEN get refused: the
            // entry is destroyed rather than deferred, and the propagated
            // error aborts the whole tick. Skipping instead keeps the resting
            // maker alive and re-arms the clock — the same semantics as the
            // no-depth branch above — while saying so once per order.
            if let Err(reason) = self.escalation_guard(&req, worst) {
                if self.escalation_skips.insert(id.clone()) {
                    tracing::info!(
                        order = %id,
                        strategy = %req.strategy,
                        price = %worst,
                        size = %remaining,
                        reason = %reason,
                        "escalation skipped: the chase is refused by the full risk guard; maker leg kept resting"
                    );
                }
                self.ome.set_escalation(&id, now_ms + timeout)?;
                continue;
            }
            self.escalation_skips.remove(&id);
            self.cancel(&id, now_ms)?;
            // Wait for venue cancel confirmation before placing the escalated
            // taker leg in live mode: `Core::cancel` leaves a venue-acked order
            // non-terminal (`CancelRequested`) until the exchange acknowledges
            // the cancel. Placing the replacement before that ACK can double-fill
            // if the maker fills while the cancel is in flight.
            if self.ome.get(&id).is_some_and(|o| !o.status.is_terminal()) {
                tracing::info!(
                    order = %id,
                    strategy = %req.strategy,
                    "escalation waiting for venue cancel ack before placing taker leg"
                );
                self.pending_escalations.insert(id.clone(), req);
                self.ome.set_escalation(&id, now_ms + timeout)?;
                continue;
            }
            let fresh = self.ome.remaining(&id);
            if fresh <= Decimal::ZERO {
                tracing::info!(
                    order = %id,
                    strategy = %req.strategy,
                    stale_size = %req.size,
                    "escalation finished as fully filled: the maker filled between the snapshot and the cancel; no replacement placed"
                );
                continue;
            }
            req.size = fresh;
            // Past the gate, a placement can still fail (a reservation, a
            // venue refusal). The maker is already gone, so that entry is
            // lost — but ONE dead escalation must not abort the maintenance
            // pass: the remaining due orders still have their turn.
            if let Err(e) = self.place_escalated(req, now_ms) {
                tracing::warn!(
                    order = %id,
                    error = %e,
                    "the escalated leg was refused after the maker was cancelled"
                );
            }
        }
        // Forget the skip marks of orders that are no longer live: the set is
        // keyed by order id, and a fresh id is minted for every order.
        let ome = &self.ome;
        self.escalation_skips
            .retain(|id| ome.get(id).is_some_and(|o| o.status.is_live()));
        self.pending_escalations
            .retain(|id, _| ome.get(id).is_some_and(|o| o.status.is_live()));
        Ok(())
    }

    /// Check exits and submit a closing SELL for each triggered position.
    ///
    /// Two sources converge on ONE submission loop so both are subject to the
    /// same rules (live-sell dedup, `sell_shares`, risk/ledger/sign in `place`):
    ///  - the kernel's automated exit policy (`check_exits`), suppressed by
    ///    `auto_exits_enabled = false`;
    ///  - explicit strategy close intents (`StrategySignal`), which like a
    ///    manual flatten are honoured even when automated exits are disabled,
    ///    but still cannot bypass the kill switch/risk/dedup/position checks.
    pub(crate) fn run_exit_checks(&mut self, now_ms: i64) -> CoreResult<()> {
        // Consume this cycle's intents up front: an intent on a token with no
        // open position is dropped, never left to fire on a later position.
        let intents = std::mem::take(&mut self.strategy_exits);
        if self.positions.open_positions().is_empty() {
            self.sync_hedge_exit_makers(now_ms);
            return Ok(());
        }

        // MERGE interception (task 2.2): a strategy close intent tagged "merge"
        // is a pair-COLLECTION request, not a market exit. Complete UP+DOWN
        // pairs of the intent's condition are burned into their on-chain
        // collateral ($1 per pair) immediately — no order is placed, no ladder
        // prices it, the on-chain merge IS the fill, exactly like settlement's
        // redemption. Unpaired remainders stay open for settlement; an intent
        // with no complete pair behind it is dropped like every intent.
        // Runs BEFORE any book borrow: a merge is priced by construction
        // ($0.50 per leg), never off a quote.
        // Read the live books through a shared immutable borrow instead of
        // cloning the whole map per tick: the valuate/check_exits closure only
        // needs the few tokens behind open positions, not every mirrored book.
        // (Scoped before the merge interception: the closure must drop before
        // the merge's `&mut self` calls.)
        // Issue #390 (replay scheduling, marks only): the base's every-tick
        // valuate advances `current_price`/`prev_price`/`last_book_ts` before
        // its ladder runs, and consumers priced off the mark between the two
        // passes (strategy-signal exits below) see the fresh quote. The merged
        // replay pass reproduces that ordering with a mark-only refresh —
        // dirty tokens on a skip tick (only their book changed), every
        // position on a run tick — and leaves the counter ratchet to the
        // interval backfill inside the ladder.
        if !self.config.backtest_fast {
            let marks_all = !self.config.replay_scheduling
                || !self.fast_path.fast_dirty_tokens.is_empty()
                || now_ms >= self.fast_path.fast_next_exit_deadline_ms;
            // Issue #390: the scalar projection (BookView) instead of the
            // full snapshot — the marks refresh reads best_bid/mid_price/
            // timestamp only, so the two owned level-vector clones and the
            // token String per position per tick are gone. `from_book` does
            // the five Decimal reductions ONCE per mirrored book (the
            // closure runs once per position; identical inputs, Copy output).
            // #462: the timestamp passed is the book's own RECEIVED time —
            // stamping `now_ms` here would make every book age zero and
            // blind the freshness gate to feed outages.
            let book_fn = |token: &str| {
                self.books
                    .get(token)
                    .map(|b| crate::exit_policy::BookView::from_book(b, b.received_ms))
            };
            self.positions.refresh_marks(
                &book_fn,
                now_ms,
                marks_all,
                &self.fast_path.fast_dirty_tokens,
            );
        }
        let (merge_intents, sell_intents): (Vec<_>, Vec<_>) =
            intents.into_iter().partition(|i| i.reason == "merge");
        for intent in merge_intents {
            // (account, token)-keyed: two scopes can hold the same token and a
            // merge intent must burn the pair the intending scope's account owns.
            let intent_account = AccountId::from(intent.account_id.as_str());
            let Some(condition_id) = self
                .positions
                .open_positions()
                .iter()
                .find(|p| p.token_id == intent.token_id && p.account_id == intent_account)
                .map(|p| p.condition_id.clone())
            else {
                continue;
            };
            let Some(outcome) =
                self.positions
                    .merge_condition_for_account(&intent_account, &condition_id, now_ms)
            else {
                tracing::info!(
                    account = %intent_account,
                    condition = %condition_id,
                    "merge intent: no complete pair to burn for account — legs stay open"
                );
                continue;
            };
            if outcome.pairs_merged > Decimal::ZERO {
                // #461: the burned pairs are a RECEIVABLE, not cash. On-chain
                // the CTF merge mints USDC only when the transaction mines;
                // crediting `balance` at intent time said the wallet held
                // money it did not hold — the audit's venue leg (live) or the
                // local cash identity (dry) goes red, correctly. The claim
                // rides the settlement book's journal, so a restart between
                // the burn and the receipt keeps the $1/pair.
                let neg_risk = self
                    .engine
                    .as_ref()
                    .and_then(|e| e.neg_risk_of(&intent.token_id))
                    .unwrap_or(false);
                let claim_id = self.settlement.note_merge_burned(
                    &outcome.condition_id,
                    outcome.account_id.as_str(),
                    // #647: the venue the burned pairs sit on — the legs' own
                    // execution-venue stamp, so the merge request drains to
                    // the executor that can run this CTF merge (and to no
                    // sibling's bridge).
                    &outcome.venue,
                    neg_risk,
                    outcome.pairs_merged,
                    now_ms,
                );
                tracing::info!(
                    condition = %outcome.condition_id,
                    pairs = %outcome.pairs_merged,
                    claim = %claim_id,
                    "merge burned complete pairs — collateral pending on-chain confirmation"
                );
            }
            self.persist_positions();
            // Record each merged leg in trade_log / accounting / events, but
            // defer breaker recording until all legs of the merge are summed so
            // the artificial $0.50 per-leg split never trips the consecutive-loss
            // breaker on a net-profitable pair merge.
            let mut merged_pnl_by_strategy: std::collections::BTreeMap<String, Decimal> =
                std::collections::BTreeMap::new();
            for closed in &outcome.closed {
                *merged_pnl_by_strategy
                    .entry(closed.strategy.clone())
                    .or_insert(Decimal::ZERO) += closed.net_pnl_usd;
                self.on_position_closed_with_breaker(closed, now_ms, false);
            }
            for (strategy, net_pair_pnl) in merged_pnl_by_strategy {
                self.record_breaker_outcome(&strategy, &outcome.account_id, net_pair_pnl, now_ms);
            }
            // Cancel stale leftover resting BUY opening orders for pair_* on
            // this condition after a merge so partial-fill remainders do not
            // linger on the book and get picked off by a later directional dump.
            // If unpaired shares remain on one token, only cancel resting orders
            // on that same token (never cancel a hedge order on the opposite leg).
            if outcome.pairs_merged > Decimal::ZERO {
                let open_tokens: HashSet<String> = self
                    .positions
                    .open_positions()
                    .iter()
                    .filter(|p| {
                        p.account_id == outcome.account_id && p.condition_id == outcome.condition_id
                    })
                    .map(|p| p.token_id.clone())
                    .collect();
                let stale_ids: Vec<String> = self
                    .ome
                    .live_orders()
                    .into_iter()
                    .filter(|o| {
                        o.status.is_live()
                            && !o.cancel_requested
                            && o.side == Side::Buy
                            && o.strategy.starts_with("pair_")
                            && o.account_id == outcome.account_id
                            && o.condition_id == outcome.condition_id
                            && !crate::risk::is_close_intent(&o.internal_key)
                            && (open_tokens.is_empty() || open_tokens.contains(&o.token_id))
                    })
                    .map(|o| o.order_id.clone())
                    .collect();
                for id in stale_ids {
                    if let Err(e) = self.cancel(&id, now_ms) {
                        tracing::warn!(
                            order = %id,
                            condition = %outcome.condition_id,
                            error = %e.message,
                            "post-merge cancel of leftover pair opening order failed"
                        );
                    } else {
                        tracing::info!(
                            order = %id,
                            condition = %outcome.condition_id,
                            "cancelled leftover pair opening order after merge"
                        );
                    }
                }
            }
            tracing::info!(
                condition = %outcome.condition_id,
                pairs = %outcome.pairs_merged,
                cash_usd = %outcome.cash_credited_usd,
                unpaired = %outcome.unpaired_shares,
                "merged complete pairs into collateral"
            );
        }

        // Always re-value open positions from the latest books so the dashboard's
        // unrealized PnL / HWM move even when automated exits are disabled.
        // Replay fast path (--backtest-fast): when EVERY registered strategy
        // holds to settlement and the kernel settles locally, every ladder
        // verdict against an open position is discarded by the settlement-
        // holders filter below — the ladder is pure per-tick waste. The fast
        // path re-values only dirty tokens and skips the ladder + the E31-b
        // scan entirely (a holder never places a working sell, so the
        // residual backstop has nothing to answer between events). A mixed
        // book (any non-holder registered) keeps the full historical pass.
        // Replay/dry/live parity: never bypass the holder exit ladder,
        // EV-overlay, or residual scan for hold-to-settlement strategies.
        let all_hold = false;
        // Issue #390: the scalar projection (BookView) instead of the full
        // snapshot — the ladder reads best_bid/best_ask/mid_price/depths/
        // timestamp and never the level vectors, so the two owned clones and
        // the token String per position per tick disappear; the reductions
        // run once per mirrored book and the Copy result is passed by value.
        // #462: the timestamp is the book's own RECEIVED time (see the marks
        // closure above) — the ladder must not re-arm a stale quote.
        let book_fn = |token: &str| {
            self.books
                .get(token)
                .map(|b| crate::exit_policy::BookView::from_book(b, b.received_ms))
        };
        if all_hold {
            self.positions.valuate_dirty_tokens(
                &book_fn,
                now_ms,
                &self.fast_path.fast_dirty_tokens,
            );
        } else if !self.config.replay_scheduling || self.config.backtest_fast {
            // Legacy spelling (live kernels and plain --backtest-fast without
            // all-hold): the base's every-tick valuate, unchanged.
            //
            // Issue #390 (replay scheduling): this pass is MERGED into the
            // gated ladder below — its state update there runs at the 2×
            // backfill rate (the base advances the counter ratchet twice per
            // tick: once here, once in the ladder), and the mark-only refresh
            // above carries `current_price`/`prev_price`/`last_book_ts`.
            // Running the full valuate too would double the ratchet again on
            // run ticks and is pure idempotent re-observation on skip ticks.
            self.positions.valuate(&book_fn, now_ms);
        }
        let intents = sell_intents;

        let mut jobs: Vec<ExitJob> = Vec::new();
        let mut has_job: HashSet<String> = HashSet::new();

        // Unified single-source-of-truth exit path for hold-to-settlement
        // strategies across BOTH dry and live modes (zero mode divergence):
        //   - Single-leg positions are governed directly by
        //     `PositionManager::check_exits_interval` using
        //     `ExitConfig::holder_view()` (`holder_stop_pct`,
        //     `ceiling_tp_price`, `simple_exit_enabled = true`,
        //     `trailing_enabled = false`, `min_time_left_sec = 0`).
        //   - Complete-set pair-arb positions (both UP and DOWN held on the
        //     same `(account_id, condition_id)`) are protected from ladder
        //     exits identically in dry and live so neither mode breaks a
        //     riskless $1 pair merge/redemption.
        //   - Offline replay (`replay_sched()`) keeps its legacy skip for
        //     byte-identical historical backtest baselines.
        let settlement_holders: HashSet<String> = if !all_hold {
            self.positions
                .open_positions()
                .iter()
                .map(|p| p.strategy.clone())
                .filter(|s| {
                    self.engine
                        .as_ref()
                        .is_some_and(|e| e.strategy_holds_to_settlement(s))
                })
                .collect()
        } else {
            HashSet::new()
        };
        let holds_settlement =
            |pos: &crate::position::OpenPosition| settlement_holders.contains(&pos.strategy);

        if self.config.auto_exits_enabled && !all_hold {
            // Issue #390 (replay nofast): the ladder runs on its deadline
            // schedule instead of every tick — dirty tokens (a book arrived
            // for a held position), the exit-deadline clock (expiry/
            // force-exit/throttle beats), or the 1 s report beat that keeps
            // every time-quantised alert stamp the every-tick pass produced.
            // The nofast replay observes every verdict, so the schedule below
            // is output-preserving by construction: a skipped tick's only
            // durable effect on the ladder is the counter ratchet, which the
            // interval-compensated state update backfills. Every timestamp
            // still stamps the tick that actually fires.
            // `interval_mode` is the #390 merged-maintenance spelling —
            // nofast replay ONLY. The fast path stays on the legacy
            // per-tick `valuate_one`: its all-holder filter discards every
            // ladder verdict anyway, so the merged pass buys it nothing,
            // while the per-position run ledger the merged pass maintains
            // showed up as a measurable regression (68s → 90s full corpus).
            let (ladder_run, interval_mode) = if self.config.backtest_fast {
                (true, false)
            } else if self.config.replay_scheduling {
                (
                    !self.fast_path.fast_dirty_tokens.is_empty()
                        || now_ms >= self.fast_path.fast_next_exit_deadline_ms,
                    true,
                )
            } else {
                (true, false)
            };
            let acct_ids: Vec<AccountId> = self
                .positions
                .open_positions()
                .iter()
                .map(|p| p.account_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            for acct_id in acct_ids {
                let eq = self.account_total_equity(&acct_id);
                self.positions.set_account_equity(&acct_id, eq);
            }
            for req in self.positions.check_exits_interval(
                &book_fn,
                now_ms,
                ladder_run,
                interval_mode,
                self.config.tick_schedule_ms,
                &self.fast_path.fast_dirty_tokens,
            ) {
                let Some(pos) = self
                    .positions
                    .open_positions()
                    .iter()
                    .find(|p| p.id == req.position_id)
                    .cloned()
                else {
                    continue;
                };
                if holds_settlement(&pos) {
                    if pos.strategy.starts_with("pair_") {
                        continue;
                    }
                    let is_pair_leg = self.positions.open_positions().iter().any(|other| {
                        other.id != pos.id
                            && other.account_id == pos.account_id
                            && other.condition_id == pos.condition_id
                    });
                    if is_pair_leg {
                        continue;
                    }
                }
                if req.reason == ExitReason::StopLoss {
                    let acct_exit = self
                        .config
                        .positions
                        .account_exit
                        .get(pos.account_id.as_str())
                        .unwrap_or(&self.config.positions.exit);
                    if acct_exit.stop_require_spot_flip {
                        let dur_sec = self.position_eff_round_sec(pos.account_id.as_str(), &pos);
                        let strike = self.fair_value_engine.strike_for_round(
                            &pos.asset,
                            dur_sec,
                            pos.round_slot,
                            now_ms,
                        );
                        let spot_confirmed = self.engine.as_ref().and_then(|e| {
                            let momentum = e.spot_moved_against(&pos.asset, pos.direction, now_ms);
                            let strike_crossed = strike.and_then(|k| {
                                e.spot_against_strike_sustained(
                                    &pos.asset,
                                    pos.direction,
                                    k,
                                    now_ms,
                                )
                            });
                            match (momentum, strike_crossed) {
                                (Some(true), _) | (_, Some(true)) => Some(true),
                                (Some(false), _) | (_, Some(false)) => Some(false),
                                (None, None) => None,
                            }
                        });
                        // Catastrophic-loss bypass: never let `stop_require_spot_flip`
                        // ride a genuine near-zero collapse to -100% when the book
                        // spread is healthy and the grace period has elapsed.
                        let catastrophic_bypass = self.is_catastrophic_stop_bypass(
                            &pos,
                            req.exit_price,
                            acct_exit,
                            now_ms,
                        );
                        let cc_mode = crate::exit_policy::CounterConsensusExitMode::active();
                        let cc_bypass = if cc_mode.stop_cap_pct().is_some() {
                            let (opp_bid_thresh, spot_bps) = cc_mode.sibling_decided_thresholds();
                            self.is_counter_consensus_against(
                                &pos,
                                now_ms,
                                opp_bid_thresh,
                                spot_bps,
                            )
                        } else {
                            false
                        };
                        if !catastrophic_bypass && !cc_bypass && spot_confirmed == Some(false) {
                            tracing::debug!(
                                position_id = %pos.id,
                                asset = %pos.asset,
                                direction = pos.direction.as_str(),
                                "conditional stop-loss withheld: spot has not flipped against position"
                            );
                            continue;
                        }
                    }
                }
                has_job.insert(pos.id.clone());
                jobs.push(ExitJob {
                    position_id: pos.id.clone(),
                    token: pos.token_id.clone(),
                    condition_id: pos.condition_id.clone(),
                    price: req.exit_price,
                    reason: req.reason,
                    use_maker: req.use_maker,
                    // The automated ladder's verdicts carry their own
                    // pricing — never a strategy-quoted limit.
                    exit_price: None,
                    internal_key: exit_intent_key("exit", &pos, &format!("{:?}", req.reason)),
                    strategy: pos.strategy.clone(),
                    asset: pos.asset.clone(),
                    direction: pos.direction.as_str().to_string(),
                    // E28 (§9.2): the automated exit spends from the position's
                    // own account.
                    account_id: pos.account_id.clone(),
                    // #464: a ladder step's tranche (None = the whole
                    // position, every no-ladder path unchanged).
                    close_shares: req.close_shares,
                });
            }

            // Counter-consensus tightened stop-loss overlay: when all 3 sibling
            // coins in the same round are decisively decided against an open
            // directional position, enforce the tightened stop-loss cap
            // (bypassing `stop_require_spot_flip`, while still respecting grace,
            // spread guard, and wick guard).
            let cc_mode = crate::exit_policy::CounterConsensusExitMode::active();
            if let Some(cc_stop_cap) = cc_mode.stop_cap_pct() {
                let (opp_bid_thresh, spot_bps) = cc_mode.sibling_decided_thresholds();
                let open_snapshot = self.positions.open_positions().to_vec();
                for pos in &open_snapshot {
                    if has_job.contains(&pos.id)
                        || pos.shares <= Decimal::ZERO
                        || pos.entry_price <= Decimal::ZERO
                        || crate::position::is_hedge_strategy(&pos.strategy)
                        || pos.strategy.starts_with("pair_")
                    {
                        continue;
                    }
                    let is_pair_leg = open_snapshot.iter().any(|other| {
                        other.id != pos.id
                            && other.account_id == pos.account_id
                            && other.condition_id == pos.condition_id
                    });
                    if is_pair_leg {
                        continue;
                    }
                    let acct_exit = self.exit_config_for(&pos.account_id);
                    let hold_sec = (now_ms.saturating_sub(pos.entered_at_ms)) / 1_000;
                    if hold_sec < acct_exit.exit_grace_sec {
                        continue;
                    }
                    if pos.expires_at_ms > 0 && now_ms >= pos.expires_at_ms {
                        continue;
                    }
                    let Some(book) = self.books.get(&pos.token_id) else {
                        continue;
                    };
                    let view = crate::exit_policy::BookView::from_book(book, book.received_ms);
                    if view.best_bid <= Decimal::ZERO
                        || !crate::exit_policy::book_is_fresh(&view, now_ms, &acct_exit)
                    {
                        continue;
                    }
                    if acct_exit.stop_max_spread > Decimal::ZERO
                        && view.has_asks
                        && (view.best_ask - view.best_bid) > acct_exit.stop_max_spread
                    {
                        continue;
                    }
                    let judge_px = if view.mid_price > Decimal::ZERO
                        && (view.mid_price - view.best_bid) / view.mid_price
                            > acct_exit.max_bid_wick_pct / Decimal::ONE_HUNDRED
                    {
                        view.mid_price
                    } else {
                        view.best_bid
                    };
                    let pnl_pct = crate::exit_policy::pnl_pct(judge_px, pos.entry_price);
                    if pnl_pct > -cc_stop_cap {
                        continue;
                    }
                    if !self.is_counter_consensus_against(pos, now_ms, opp_bid_thresh, spot_bps) {
                        continue;
                    }
                    has_job.insert(pos.id.clone());
                    jobs.push(ExitJob {
                        position_id: pos.id.clone(),
                        token: pos.token_id.clone(),
                        condition_id: pos.condition_id.clone(),
                        price: view.best_bid,
                        reason: ExitReason::StopLoss,
                        use_maker: false,
                        exit_price: None,
                        internal_key: exit_intent_key("exit", pos, "CounterConsensusStop"),
                        strategy: pos.strategy.clone(),
                        asset: pos.asset.clone(),
                        direction: pos.direction.as_str().to_string(),
                        account_id: pos.account_id.clone(),
                        close_shares: None,
                    });
                }
            }
        }

        // Strategy-signal exits: the SAME intent resolution the live engine
        // cycle uses for its same-cycle submission (#963
        // `exit_jobs_from_strategy_intents`), deduped against this cycle's
        // ladder jobs through `has_job`.
        jobs.extend(self.exit_jobs_from_strategy_intents(intents, &mut has_job, now_ms));

        // Fair-Value EV-Optimal Exit Overlay: closes directional positions when
        // net L2 bid-sweep liquidation (`sell_sweep_vwap - fee`) strictly
        // dominates analytical Asian TWAP Fair Value (`OverpricedTakeProfit` or
        // `FairValueSalvage`), while protecting pair-arb / atomic-batch / hedge
        // positions and preserving offline backtest baselines unless auto_route
        // is explicitly enabled.
        if self.config.auto_exits_enabled {
            let open_snapshot = self.positions.open_positions().to_vec();
            for pos in &open_snapshot {
                if has_job.contains(&pos.id)
                    || pos.shares <= Decimal::ZERO
                    || pos.entry_price <= Decimal::ZERO
                    || crate::position::is_hedge_strategy(&pos.strategy)
                    || pos.strategy.starts_with("pair_")
                    || self
                        .engine
                        .as_ref()
                        .is_some_and(|e| e.strategy_atomic_batch(&pos.strategy))
                {
                    continue;
                }
                let is_pair_leg = open_snapshot.iter().any(|other| {
                    other.id != pos.id
                        && other.account_id == pos.account_id
                        && other.condition_id == pos.condition_id
                });
                if is_pair_leg {
                    continue;
                }
                let has_live_sell = self
                    .ome
                    .live_for(&pos.token_id, Side::Sell)
                    .into_iter()
                    .any(|o| o.status.is_live() && o.account_id == pos.account_id);
                if has_live_sell {
                    continue;
                }
                let max_book_age_sec = self.exit_config_for(&pos.account_id).max_book_age_sec;
                let Some(book) = self.books.get(&pos.token_id) else {
                    continue;
                };
                if book.received_ms > 0
                    && now_ms.saturating_sub(book.received_ms)
                        > max_book_age_sec.saturating_mul(1_000)
                {
                    continue;
                }
                let Some((bid_vwap, worst_bid)) = book.sell_sweep_vwap(pos.shares) else {
                    continue;
                };
                let dur_sec = self.position_eff_round_sec(pos.account_id.as_str(), pos);
                let eff_dur = if dur_sec > 0 {
                    dur_sec
                } else {
                    crate::fair_value::DEFAULT_ROUND_SEC
                };
                let tl_sec = if pos.expires_at_ms > now_ms {
                    (pos.expires_at_ms - now_ms) / 1_000
                } else {
                    let dur_ms = eff_dur.saturating_mul(1_000);
                    let slot_idx = if pos.round_slot >= 1_000_000_000 {
                        pos.round_slot / eff_dur
                    } else if pos.round_slot > 0 {
                        pos.round_slot
                    } else {
                        now_ms / dur_ms
                    };
                    let end_ms = (slot_idx + 1).saturating_mul(dur_ms);
                    if end_ms > now_ms {
                        (end_ms - now_ms) / 1_000
                    } else {
                        0
                    }
                };
                let Some(est) = self.fair_value_engine.estimate_fair_prob_for_duration(
                    &pos.asset,
                    pos.direction == SignalDirection::Up,
                    pos.round_slot,
                    eff_dur,
                    tl_sec,
                    now_ms,
                ) else {
                    continue;
                };
                let fee_per_share = crate::exit_policy::fee_schedule().fee_per_share(bid_vwap);
                let Some(sig) = crate::fair_value::evaluate_ev_exit_signal(
                    pos.entry_price,
                    est.fair_prob,
                    est.strike_official,
                    bid_vwap,
                    fee_per_share,
                    tl_sec,
                ) else {
                    continue;
                };
                // Protect hold-to-settlement strategies from both
                // `OverpricedTakeProfit` taker crumb-cutting and mid-round
                // `FairValueSalvage` taker fire-sales (which insta-killed
                // low-price convexity entries within 50–100ms of fill).
                // Their `holder_view()` exit ladder governs `ceiling_tp_price`
                // and tail stop-loss identically in replay, dry, and live.
                if holds_settlement(pos)
                    && matches!(
                        sig.kind,
                        crate::fair_value::EvExitKind::OverpricedTakeProfit
                            | crate::fair_value::EvExitKind::FairValueSalvage
                    )
                {
                    continue;
                }
                let (reason, tag) = match sig.kind {
                    crate::fair_value::EvExitKind::OverpricedTakeProfit => {
                        self.ev_overpriced_tp_exits = self.ev_overpriced_tp_exits.saturating_add(1);
                        (ExitReason::TakeProfit, "ev_overpriced_tp")
                    }
                    crate::fair_value::EvExitKind::FairValueSalvage => {
                        self.ev_fv_salvage_exits = self.ev_fv_salvage_exits.saturating_add(1);
                        (ExitReason::ThesisDeathExit, "ev_fv_salvage")
                    }
                };
                tracing::info!(
                    position_id = %pos.id,
                    strategy = %pos.strategy,
                    asset = %pos.asset,
                    direction = pos.direction.as_str(),
                    tag,
                    entry_price = %pos.entry_price,
                    fair_prob = %est.fair_prob,
                    bid_vwap = %bid_vwap,
                    worst_bid = %worst_bid,
                    net_sell_px = %sig.net_sell_px,
                    ev_surplus = %sig.ev_surplus,
                    time_left_sec = tl_sec,
                    "fair-value EV-optimal exit triggered"
                );
                has_job.insert(pos.id.clone());
                jobs.push(ExitJob {
                    position_id: pos.id.clone(),
                    token: pos.token_id.clone(),
                    condition_id: pos.condition_id.clone(),
                    price: worst_bid,
                    reason,
                    use_maker: false,
                    exit_price: None,
                    internal_key: exit_intent_key("exit-ev", pos, tag),
                    strategy: pos.strategy.clone(),
                    asset: pos.asset.clone(),
                    direction: pos.direction.as_str().to_string(),
                    account_id: pos.account_id.clone(),
                    close_shares: None,
                });
            }
        }

        // E31-b residual backstop: a working exit can be outgrown by its
        // position (a late entry fill lands while the sell is resting), and
        // once the sell completes the residual has NO working sell and the
        // exit policy may stay silent (e.g. the profit target already passed).
        // Any position with a sell that filled after the position opened and
        // no live sell now gets an explicit re-close of the remainder.
        // Fast path: a holder never places a working sell on these tokens,
        // so between dirty cycles there is no residual to re-close — the
        // scan is skipped with the ladder (still runs on the non-fast path
        // and whenever any non-holder strategy is registered).
        // Issue #390 (replay scheduling): the scan's inputs move only when an
        // ORDER event lands (a sell fills, a late entry fills) or when the
        // ladder actually ran (its verdicts can place/complete sells) —
        // gating it to those ticks reproduces the every-tick scan: a quiet
        // tick re-reads the same (live sells, filled-since, open positions)
        // and would emit nothing. `fast_orders_dirty` is the #388 order-set
        // wake, maintained on both replay paths.
        let residual_scan = if self.config.backtest_fast {
            true
        } else if self.config.replay_scheduling {
            self.fast_path.fast_orders_dirty || now_ms >= self.fast_path.fast_next_exit_deadline_ms
        } else {
            true
        };
        if self.config.auto_exits_enabled && !all_hold && residual_scan {
            // Issue #464: a ladder tranche's SELL is a PARTIAL exit — while it
            // works, the position has shares left on purpose. The residual
            // backstop below re-closes exactly such remainders, so a ladder
            // book would be re-flattened wholesale one tick after every
            // step. A position whose token has a working or recently filled
            // ladder SELL stays out of this scan until the ladder's own next
            // step (or stop) takes it the rest of the way. No-ladder runs
            // never carry tranches, so their scan is untouched.
            let ladder_tranche_keys: HashSet<(AccountId, String)> = jobs
                .iter()
                .filter(|j| j.close_shares.is_some())
                .map(|j| (j.account_id.clone(), j.token.clone()))
                .collect();
            for pos in self.positions.open_positions().to_vec() {
                if !has_job.insert(pos.id.clone()) {
                    continue;
                }
                if ladder_tranche_keys.contains(&(pos.account_id.clone(), pos.token_id.clone())) {
                    continue;
                }
                let has_live_sell = self
                    .ome
                    .live_for(&pos.token_id, Side::Sell)
                    .into_iter()
                    .any(|o| o.status.is_live() && o.account_id == pos.account_id);
                if has_live_sell {
                    continue;
                }
                let closed_here = self.ome.has_filled_sell_since_for_account(
                    &pos.account_id,
                    &pos.token_id,
                    pos.entered_at_ms,
                );
                if !closed_here {
                    continue;
                }
                // #176: the residual-exit reference price needs a number. An
                // unobserved position keeps the legacy 0.01 floor so the
                // resting sell is priced somewhere sane; when a real quote
                // exists, the observed mark wins. (This is an ORDER price, not
                // a booked settlement number — no ledger value is derived.)
                let price = if pos.mark_or_zero() > Decimal::ZERO {
                    pos.mark_or_zero()
                } else {
                    Decimal::new(1, 2)
                };
                jobs.push(ExitJob {
                    position_id: pos.id.clone(),
                    token: pos.token_id.clone(),
                    condition_id: pos.condition_id.clone(),
                    price,
                    reason: ExitReason::ForceExit,
                    use_maker: false,
                    exit_price: None,
                    internal_key: exit_intent_key("exit-residual", &pos, ""),
                    strategy: pos.strategy.clone(),
                    asset: pos.asset.clone(),
                    direction: pos.direction.as_str().to_string(),
                    // E28 (§9.2): the residual re-close spends from the
                    // position's own account.
                    account_id: pos.account_id.clone(),
                    close_shares: None,
                });
            }
        }

        self.submit_exit_jobs(jobs, now_ms);
        if self.config.auto_exits_enabled {
            self.auto_merge_hedge_exit_pairs(now_ms);
            self.sync_hedge_exit_makers(now_ms);
        }
        Ok(())
    }

    /// Catastrophic-loss bypass for `ExitConfig::stop_require_spot_flip`:
    /// never withhold a `StopLoss` into a near-zero `-100%` settlement wipeout
    /// once the entry grace period has elapsed, the live orderbook spread is
    /// healthy (within `stop_max_spread` when armed), and the option price has
    /// genuinely collapsed (`<= 0.10` or `>= 70%` drawdown from `entry_price`).
    pub(crate) fn is_catastrophic_stop_bypass(
        &self,
        pos: &crate::position::OpenPosition,
        exit_price: Decimal,
        acct_exit: &crate::exit_policy::ExitConfig,
        now_ms: i64,
    ) -> bool {
        if exit_price <= Decimal::ZERO {
            return false;
        }
        let grace_ms = acct_exit.exit_grace_sec.max(0).saturating_mul(1_000);
        if now_ms.saturating_sub(pos.entered_at_ms) < grace_ms {
            return false;
        }
        if acct_exit.stop_max_spread > Decimal::ZERO {
            let spread_ok = self.books.get(&pos.token_id).is_some_and(|book| {
                match (book.best_bid(), book.best_ask()) {
                    (Some(bid), Some(ask)) if bid > Decimal::ZERO && ask >= bid => {
                        ask - bid <= acct_exit.stop_max_spread
                    }
                    _ => false,
                }
            });
            if !spread_ok {
                return false;
            }
        }
        exit_price <= rust_decimal_macros::dec!(0.10)
            || (pos.entry_price > Decimal::ZERO
                && exit_price <= pos.entry_price * rust_decimal_macros::dec!(0.30))
    }

    /// Sweep the 48-hour strategy graveyard for strategies persistently degraded
    /// beyond `DEFAULT_GRAVEYARD_STALE_MS`, emitting structured alerts and
    /// triggering Smart Routing rebalance if `auto_route` is active.
    pub fn run_graveyard_sweep(
        &mut self,
        now_ms: i64,
    ) -> Vec<crate::lifecycle_gate::ArchivedStrategyRecord> {
        let buried = self.lifecycle_registry.sweep_graveyard(now_ms);
        for rec in &buried {
            let msg = format!(
                "strategy_graveyard_buried [{}]: archived from {:?} ({})",
                rec.strategy, rec.previous_state, rec.reason
            );
            tracing::warn!("{msg}");
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: msg.clone(),
            });
            self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                level: blitzkrieg_market_api::AlertLevel::Warn,
                event_type: blitzkrieg_market_api::AlertEventType::Custom(
                    "strategy_graveyard_buried".to_string(),
                ),
                account_id: None,
                venue: None,
                message: msg,
                timestamp_ms: now_ms,
            });
        }
        if !buried.is_empty() {
            self.persist_lifecycle_state();
            if self.spot_panic_guard.auto_route_enabled() {
                let _ = self.apply_auto_strategy_routing("graveyard_sweep", now_ms);
            }
        }
        buried
    }

    /// Generate the daily Shadow Evolution report (`DailyEvolutionReport`),
    /// run the graveyard sweep, persist Markdown + JSON artifacts when
    /// `daily_report_dir` is configured, and emit an operational alert summary.
    pub fn run_daily_evolution_report(
        &mut self,
        now_ms: i64,
    ) -> crate::shadow_daily_report::DailyEvolutionReport {
        let date_utc = crate::shadow_daily_report::DailyEvolutionReport::utc_date_string(now_ms);
        let regime = self.spot_panic_guard.level();
        let telemetry = self.quant_telemetry_snapshot();
        let variant_views = self
            .shadow_evolution
            .variant_views_over_window(86_400, now_ms);
        let lat_snap = self.shadow_evolution.latency_snapshot();
        let live_counterfactuals = crate::shadow_daily_report::build_live_counterfactual_reports(
            &variant_views,
            lat_snap.order_rtt_p50_ms.max(0),
        );
        let raw_proposals = self.shadow_evolution.all_proposals(32);
        let live_proposals =
            crate::shadow_daily_report::regime_proposals_from_evolution(regime, &raw_proposals);
        let report = crate::shadow_daily_report::DailyEvolutionReport::build(
            date_utc,
            now_ms,
            regime,
            &mut self.lifecycle_registry,
            live_counterfactuals,
            live_proposals,
        )
        .with_quant_telemetry(telemetry);
        for rec in &report.newly_buried_graveyard {
            let msg = format!(
                "strategy_graveyard_buried [{}]: archived during daily report ({})",
                rec.strategy, rec.reason
            );
            tracing::warn!("{msg}");
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: msg,
            });
        }
        if !report.newly_buried_graveyard.is_empty() {
            self.persist_lifecycle_state();
            if self.spot_panic_guard.auto_route_enabled() {
                let _ = self.apply_auto_strategy_routing("daily_graveyard_sweep", now_ms);
            }
        }
        let persisted_store = if let Some(store) = self.store.as_deref() {
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            let md = report.render_markdown();
            let md_ok = store
                .put_setting(scope, "shadow.daily_report.latest_md", Some(&md))
                .is_ok();
            let json_ok = report
                .to_json_pretty()
                .ok()
                .map(|j| {
                    let key_dated = format!("shadow.daily_report.{}", report.report_date_utc);
                    let a = store
                        .put_setting(scope, "shadow.daily_report.latest_json", Some(&j))
                        .is_ok();
                    let b = store.put_setting(scope, &key_dated, Some(&j)).is_ok();
                    a && b
                })
                .unwrap_or(false);
            md_ok && json_ok
        } else {
            false
        };
        let calib = self.fair_value_engine.calibration_snapshot();
        let summary = format!(
            "shadow_daily_evolution_report [{}]: regime={} active={} probation={} graveyard={} (+{} buried) fv_brier={:.4} fv_tail_scale={:.2} persisted={}",
            report.report_date_utc,
            report.regime,
            report.active_strategies.len(),
            report.probation_strategies.len(),
            report.total_graveyard_count,
            report.newly_buried_graveyard.len(),
            calib.brier_score,
            calib.effective_tail_scale,
            persisted_store
        );
        tracing::info!("{summary}");
        self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
            level: blitzkrieg_market_api::AlertLevel::Info,
            event_type: blitzkrieg_market_api::AlertEventType::Custom(
                "shadow_daily_evolution_report".to_string(),
            ),
            account_id: None,
            venue: None,
            message: summary,
            timestamp_ms: now_ms,
        });
        self.last_daily_report = Some(report.clone());
        report
    }

    /// Latest generated daily Shadow Evolution report (if any has run this session).
    pub fn last_daily_evolution_report(
        &self,
    ) -> Option<&crate::shadow_daily_report::DailyEvolutionReport> {
        self.last_daily_report.as_ref()
    }

    /// Current online Fair-Value probability calibration snapshot (Brier Score, bins, tail scale).
    pub fn fair_value_calibration_snapshot(
        &self,
    ) -> crate::fair_value::FairValueCalibrationSnapshot {
        self.fair_value_engine.calibration_snapshot()
    }

    /// Cached live pairwise strategy return correlations (`r > 0.70`) used for Kelly discounting.
    pub fn strategy_correlation_pairs(&self) -> &HashMap<(String, String), f64> {
        &self.strategy_corr_pairs
    }

    /// Consolidated quantitative feedback-loop telemetry snapshot covering
    /// Fair-Value probability calibration, EV-optimal exit counts, per-strategy
    /// realized Taker/Maker execution friction, and dynamic bulkhead weights.
    pub fn quant_telemetry_snapshot(&self) -> crate::shadow_daily_report::QuantTelemetrySnapshot {
        let calib = self.fair_value_engine.calibration_snapshot();
        let (fv_size_scale, _) = self.fair_value_engine.calibration_size_scale();
        let base_fade_bps = self.fair_value_engine.quote_fade_bps();
        let execution_friction = crate::sre::execution_friction_summaries(
            &self.realized_slippage,
            &self.maker_markout,
            base_fade_bps,
        );
        let dynamic_bulkhead_weights = self.dynamic_bulkhead_weights();
        let lifecycle_active = self
            .lifecycle_registry
            .strategies_in_state(crate::lifecycle_gate::LifecycleState::Active);
        let lifecycle_probation = self
            .lifecycle_registry
            .strategies_in_state(crate::lifecycle_gate::LifecycleState::Probation);
        let mut lifecycle_retired = self
            .lifecycle_registry
            .strategies_in_state(crate::lifecycle_gate::LifecycleState::Retired);
        for rec in self.lifecycle_registry.archived_records() {
            if !lifecycle_retired.iter().any(|s| s == &rec.strategy) {
                lifecycle_retired.push(rec.strategy.clone());
            }
        }
        lifecycle_retired.sort();
        let mut correlated_strategy_pairs: Vec<crate::shadow_daily_report::CorrelatedStrategyPair> =
            self.strategy_corr_pairs
                .iter()
                .filter(|(_, r)| r.is_finite())
                .map(
                    |((a, b), r)| crate::shadow_daily_report::CorrelatedStrategyPair {
                        strategy_a: a.clone(),
                        strategy_b: b.clone(),
                        pearson_r: *r,
                    },
                )
                .collect();
        correlated_strategy_pairs
            .sort_by(|x, y| (&x.strategy_a, &x.strategy_b).cmp(&(&y.strategy_a, &y.strategy_b)));
        crate::shadow_daily_report::QuantTelemetrySnapshot {
            fair_value_brier_score: calib.brier_score,
            fair_value_samples: calib.total_samples,
            fair_value_tail_overconfidence_bias: calib.tail_overconfidence_bias,
            fair_value_effective_tail_scale: calib.effective_tail_scale,
            fair_value_size_scale: fv_size_scale,
            ev_overpriced_tp_exits: self.ev_overpriced_tp_exits,
            ev_fv_salvage_exits: self.ev_fv_salvage_exits,
            execution_friction,
            dynamic_bulkhead_weights,
            lifecycle_active,
            lifecycle_probation,
            lifecycle_retired,
            market_regime: self.spot_panic_guard.level().as_str().to_string(),
            market_pattern: self.spot_panic_guard.market_pattern().as_str().to_string(),
            kernel_killed: self.is_killed(),
            correlated_strategy_pairs,
        }
    }
}
