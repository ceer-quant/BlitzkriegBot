//! Expiry, pair-orphan and force-close sweeps (#780).

use crate::model::*;
use crate::schema::Event;
use rust_decimal::Decimal;

use super::Core;

impl Core {
    // Replay sched is excluded wholesale: the sweep mutates the order set (a
    // tradesSha256 input) and replayed archives have no ghost-relevant clock —
    // the historical per-order flows own every transition there.
    pub(crate) fn run_expiry_sweep(&mut self, now_ms: i64) {
        if self.replay_sched() {
            return;
        }
        let dur_ms = self.config.default_round_duration_sec * 1000;
        if dur_ms <= 0 {
            return;
        }
        // B1b: EVERY live order is judged on ITS OWN family clock — the
        // three-state effective duration (own stamp > market declaration >
        // global grid; a `0` family folds to the global grid, exactly the
        // pre-B1b value). Single-family equivalence: a deployment where every
        // market declares the configured grid (or nothing) and every stamp
        // rides the grid resolves eff == cfg here, byte-for-byte the old
        // filter. The expired ids are collected BEFORE the mutation pass (the
        // market lookup reads the engine).
        let mut expired: Vec<(String, i64, bool)> = Vec::new();
        for o in self.ome.live_orders() {
            if o.round_slot <= 0 {
                continue;
            }
            let eff = self.order_eff_round_sec(o.account_id.as_str(), o);
            if eff > 0 && now_ms >= crate::round_id::round_end_ms(o.round_slot, eff) {
                expired.push((o.order_id.clone(), eff, o.venue_order_id.is_some()));
            }
        }
        let live_mode = !self.config.mode.settles_locally();
        for (id, eff, has_venue_id) in expired {
            // Segment 2 of the wiring template: the lazy idempotent stamp —
            // a `0` family is written once from the resolution the expiry
            // judgment just made; a non-0 stamp is never touched.
            self.ome.backfill_round_duration(&id, eff);
            if live_mode && has_venue_id {
                // In live mode, keep cash/virtual reservations locked until
                // venue cancel confirmation (or reconcile) proves the order is
                // off the exchange book, preventing premature capital reuse.
                let already_cancelling = self.ome.get(&id).is_some_and(|o| o.cancel_requested);
                if !already_cancelling && let Err(e) = self.cancel(&id, now_ms) {
                    tracing::warn!(
                        order = %id,
                        error = %e.message,
                        "expiry sweep live cancel failed (reservations kept locked)"
                    );
                }
            } else {
                self.force_close_order(&id, now_ms, "round expired").ok();
            }
        }
        // B1b lazy backfill: positions opened before the family stamp existed
        // (restored legacy snapshots) get their family written the first time
        // the expiry consumer touches them — idempotent
        // (`backfill_round_duration` never overwrites a non-0 stamp), so
        // running this every sweep is free. The families are resolved BEFORE
        // the mutable borrow (the market lookup reads the engine).
        let families: std::collections::HashMap<String, i64> = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| p.round_duration_sec == 0)
            .map(|p| {
                (
                    p.token_id.clone(),
                    self.round_family_of_token(p.account_id.as_str(), &p.token_id),
                )
            })
            .collect();
        self.positions
            .backfill_round_families(|tok| families.get(tok).copied().unwrap_or(0));
    }

    /// Adverse-selection guard for single-leg non-escalating `FillPolicy::Maker`
    /// opening BUY orders (`maker_timeout_ms < 0`, `escalate_at_ms == None`).
    ///
    /// Cancels a resting passive BUY when either:
    ///   1. it has rested unfilled for at least `maker_entry_stale_ttl_ms`, OR
    ///   2. the live fresh book's `best_bid` has rallied at least
    ///      `maker_entry_max_drift` above `order.price` (meaning the market ran
    ///      away without us, so any later fill would be an adverse reversal).
    ///
    /// Pair-arb legs (`pair_*` / `atomic_batch` strategies, or orders whose
    /// `(account_id, condition_id)` has a counterpart live BUY order or open
    /// position on another token) are exempt so pair strategies keep their
    /// full-round resting semantics.
    ///
    /// Replay scheduling is excluded so historical backtest baselines remain
    /// byte-identical.
    pub(crate) fn run_stale_maker_entry_sweep(&mut self, now_ms: i64) {
        const MAKER_ENTRY_ADVERSE_5S_SPOT_BPS: f64 = -15.0;
        const CONTRARIAN_ADVERSE_5S_SHOCK_BPS: f64 = -25.0;
        if self.replay_sched() && !self.spot_panic_guard.auto_route_enabled() {
            return;
        }
        let ttl_ms = self.config.maker_entry_stale_ttl_ms;
        let max_drift = self.config.maker_entry_max_drift;
        let auto_route = self.spot_panic_guard.auto_route_enabled();
        if ttl_ms <= 0 && max_drift <= Decimal::ZERO && !auto_route {
            return;
        }
        let max_book_age_ms = self
            .config
            .positions
            .exit
            .max_book_age_sec
            .max(1)
            .saturating_mul(1_000);
        let live_orders = self.ome.live_orders();
        let mut to_cancel: Vec<(String, &'static str, i64, Option<Decimal>)> = Vec::new();
        for o in &live_orders {
            let is_pair_strategy = o.strategy.starts_with("pair_");
            let status_eligible = if is_pair_strategy {
                // Unfilled `Live` pair_* passive bids keep their full-round
                // resting semantics; only orphaned `PartiallyFilled` remainders
                // (with no counterpart order or open position) are swept.
                o.status == OrderStatus::PartiallyFilled
            } else {
                o.status == OrderStatus::Live
            };
            if !status_eligible
                || o.cancel_requested
                || o.side != Side::Buy
                || o.mode != FillPolicy::Maker
                || o.maker_timeout_ms >= 0
                || o.escalate_at_ms.is_some()
                || crate::risk::is_close_intent(&o.internal_key)
            {
                continue;
            }
            if self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_atomic_batch(&o.strategy))
            {
                continue;
            }
            // Exempt pair-arb legs that have a counterpart resting BUY or open
            // position on the same condition. Orphaned single-sided pair_*
            // orders (e.g. a partial-fill remainder after merge, or a lone
            // resting leg whose partner never placed/cancelled) fall through
            // to the stale TTL / adverse-drift guard.
            if !o.condition_id.is_empty() {
                let has_counterpart_order = live_orders.iter().any(|other| {
                    other.order_id != o.order_id
                        && other.side == Side::Buy
                        && other.account_id == o.account_id
                        && other.condition_id == o.condition_id
                        && other.token_id != o.token_id
                });
                let has_counterpart_pos = !has_counterpart_order
                    && self.positions.open_positions().iter().any(|p| {
                        p.account_id == o.account_id
                            && p.condition_id == o.condition_id
                            && p.token_id != o.token_id
                    });
                if has_counterpart_order || has_counterpart_pos {
                    continue;
                }
            }
            let age_ms = now_ms.saturating_sub(o.submitted_at_ms);
            let live_bid = self.books.get(&o.token_id).and_then(|b| {
                if b.received_ms > 0 && now_ms.saturating_sub(b.received_ms) > max_book_age_ms {
                    return None;
                }
                b.best_bid().filter(|px| *px > Decimal::ZERO)
            });
            let adverse_5s_thresh =
                if crate::spot_panic::SpotPanicGuard::is_contrarian_fade_strategy(&o.strategy) {
                    CONTRARIAN_ADVERSE_5S_SHOCK_BPS
                } else {
                    MAKER_ENTRY_ADVERSE_5S_SPOT_BPS
                };
            let adverse_spot_5s = auto_route
                && !is_pair_strategy
                && self
                    .spot_panic_guard
                    .spot_return_bps(&o.asset, 5_000, now_ms)
                    .is_some_and(|r5| {
                        let dir_sign = if matches!(
                            crate::service::parse_direction(&o.direction),
                            crate::model::SignalDirection::Up
                        ) {
                            1.0
                        } else {
                            -1.0
                        };
                        r5 * dir_sign <= adverse_5s_thresh
                    });
            let reason = if adverse_spot_5s {
                Some("adverse_spot_5s")
            } else if max_drift > Decimal::ZERO
                && live_bid.is_some_and(|bid| bid >= o.price + max_drift)
            {
                Some("adverse_drift")
            } else if ttl_ms > 0 && age_ms >= ttl_ms {
                Some("stale_ttl")
            } else {
                None
            };
            if let Some(why) = reason {
                to_cancel.push((o.order_id.clone(), why, age_ms, live_bid));
            }
        }
        for (id, why, age_ms, live_bid) in to_cancel {
            let meta = self
                .ome
                .get(&id)
                .map(|o| (o.strategy.clone(), o.token_id.clone(), o.price));
            match self.cancel(&id, now_ms) {
                Ok(()) => {
                    if let Some((strategy, token_id, price)) = meta {
                        if !strategy.starts_with("pair_") {
                            self.live_toxicity_trackers
                                .entry(strategy.clone())
                                .or_default()
                                .record_live_fill_outcome(false, false);
                            self.shadow_evolution
                                .record_live_fill_outcome(&strategy, false, false);
                        }
                        tracing::info!(
                            order = %id,
                            strategy = %strategy,
                            token = %token_id,
                            price = %price,
                            best_bid = ?live_bid,
                            age_ms,
                            reason = why,
                            "stale/runaway single-leg maker entry cancelled (adverse-selection guard)"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        order = %id,
                        reason = why,
                        error = %e.message,
                        "stale/runaway single-leg maker entry cancel failed"
                    );
                }
            }
        }
    }

    /// Zero-lag Quote Fade (Cancel-on-Adverse-Spot): whenever raw CEX spot for
    /// `asset` moves adversely past `quote_fade_bps` within 2s, immediately
    /// cancel resting passive Maker orders (both opening BUYs and resting passive
    /// SELLs with opposite directional polarity) for that asset before slower
    /// binary orderbooks get run over by toxic flow.
    pub(crate) fn cancel_adverse_spot_makers(&mut self, asset: &str, now_ms: i64) {
        if self.replay_sched() && !self.spot_panic_guard.auto_route_enabled() {
            return;
        }
        let base_bps = self.fair_value_engine.quote_fade_bps();
        if !base_bps.is_finite() || base_bps <= 0.0 {
            return;
        }
        // Fast-path guard at the tightest possible adaptive floor so calm ticks
        // skip scanning live orders while toxic strategies with tightened
        // thresholds still cancel on sub-12bps adverse moves.
        let min_check_bps = base_bps.min(crate::sre::QUOTE_FADE_MIN_FLOOR_BPS);
        let any_up = self
            .fair_value_engine
            .quote_fade_adverse_bps_with_threshold(asset, true, min_check_bps, now_ms)
            .is_some();
        let any_dn = self
            .fair_value_engine
            .quote_fade_adverse_bps_with_threshold(asset, false, min_check_bps, now_ms)
            .is_some();
        if !any_up && !any_dn {
            return;
        }
        let open_pos = self.positions.open_positions();
        let to_cancel: Vec<(String, String, Side, f64, f64)> = self
            .ome
            .live_orders()
            .into_iter()
            .filter_map(|o| {
                if !o.status.is_live()
                    || o.cancel_requested
                    || o.mode != FillPolicy::Maker
                    || !o.asset.eq_ignore_ascii_case(asset)
                    || (o.side == Side::Buy && crate::risk::is_close_intent(&o.internal_key))
                {
                    return None;
                }
                let is_pair = o.strategy.starts_with("pair_");
                // For pair_* strategies, cancel ONLY fresh unpaired resting BUY
                // bids (no opposite-direction open position on this condition);
                // NEVER cancel gap-fill completion legs.
                if is_pair {
                    if o.side != Side::Buy {
                        return None;
                    }
                    let has_opposite_leg = open_pos.iter().any(|p| {
                        p.account_id == o.account_id
                            && p.strategy == o.strategy
                            && p.condition_id == o.condition_id
                            && p.direction != crate::service::parse_direction(&o.direction)
                            && p.shares > Decimal::ZERO
                    });
                    if has_opposite_leg {
                        return None;
                    }
                }
                let is_up = matches!(
                    crate::service::parse_direction(&o.direction),
                    crate::model::SignalDirection::Up
                );
                // UP Buy / DOWN Sell suffer adverse selection when spot dumps;
                // DOWN Buy / UP Sell suffer adverse selection when spot pumps.
                let long_spot_exposure =
                    (is_up && o.side == Side::Buy) || (!is_up && o.side == Side::Sell);
                let thresh_bps = self
                    .maker_markout
                    .quote_fade_threshold_bps(&o.strategy, base_bps);
                let bps = self
                    .fair_value_engine
                    .quote_fade_adverse_bps_with_threshold(
                        asset,
                        long_spot_exposure,
                        thresh_bps,
                        now_ms,
                    )?;
                Some((
                    o.order_id.clone(),
                    o.strategy.clone(),
                    o.side,
                    bps,
                    thresh_bps,
                ))
            })
            .collect();
        for (id, strategy, side, bps, thresh_bps) in to_cancel {
            if self.cancel(&id, now_ms).is_ok() {
                tracing::info!(
                    order = %id,
                    strategy = %strategy,
                    side = ?side,
                    asset = %asset,
                    adverse_bps = bps,
                    threshold_bps = thresh_bps,
                    "quote_fade_adverse_spot: cancelled resting maker order ahead of toxic flow"
                );
            }
        }
    }

    /// Enqueue a filled opening Maker BUY for 5s post-fill adverse-selection monitoring,
    /// and record realized Taker BUY implementation shortfall (`fill_price - arrival_ask`).
    pub(crate) fn note_buy_fill_for_toxicity(&mut self, d: &crate::ome::FillDelta, now_ms: i64) {
        if self.replay_sched() || d.side != Side::Buy || d.delta <= Decimal::ZERO {
            return;
        }
        let Some((is_close, still_live, is_maker_fill, strategy, token_id, account_id)) =
            self.ome.get(&d.order_id).map(|order| {
                let is_close = crate::risk::is_close_intent(&order.internal_key);
                let still_live = order.status.is_live();
                // Restrict adverse-selection toxicity accounting strictly to passive
                // Maker fills so intentional Taker entries never contaminate Maker stats.
                let is_maker_fill = match d.role {
                    crate::model::OrderRole::Maker => true,
                    crate::model::OrderRole::Taker | crate::model::OrderRole::MakerThenTaker => {
                        false
                    }
                    crate::model::OrderRole::Pending => order.mode == FillPolicy::Maker,
                };
                (
                    is_close,
                    still_live,
                    is_maker_fill,
                    order.strategy.clone(),
                    order.token_id.clone(),
                    order.account_id.as_str().to_string(),
                )
            })
        else {
            return;
        };
        let arrival_ask = if still_live {
            self.pending_arrival_ask.get(&d.order_id).copied()
        } else {
            self.pending_arrival_ask.remove(&d.order_id)
        };
        if !is_maker_fill && !is_close && !crate::position::is_hedge_strategy(&strategy) {
            let arrival = arrival_ask.unwrap_or(d.limit_price);
            self.realized_slippage
                .record_buy_fill(&strategy, arrival, d.price);
            self.persist_realized_slippage();
            self.sync_shadow_execution_friction(&strategy);
        }
        if !is_maker_fill || strategy.starts_with("pair_") || is_close {
            return;
        }
        if self.pending_toxicity_checks.len() >= 256 {
            self.pending_toxicity_checks.pop_front();
        }
        let fill_mid = self.books.get(&token_id).and_then(|b| b.mid());
        self.pending_toxicity_checks
            .push_back(crate::service::PendingToxicityCheck {
                strategy,
                token_id,
                account_id,
                fill_price: d.price,
                fill_mid,
                filled_at_ms: now_ms,
            });
    }

    /// Post-fill 5s adverse-selection (toxic fill) monitor: checks whether
    /// recently filled Maker opening BUYs immediately dropped >= 0.05 in bid
    /// within 5s on a fresh book, feeds both always-on live trackers and
    /// `shadow_evolution`, and pauses strategies whose live toxic-fill rate
    /// breaches the safety ceiling.
    pub(crate) fn run_post_fill_toxicity_watch(&mut self, now_ms: i64) {
        const TOXIC_WATCH_DELAY_MS: i64 = 5_000;
        const TOXIC_BOOK_FRESH_MS: i64 = 15_000;
        const TOXIC_PAUSE_MS: i64 = 1_800_000;
        let toxic_drop = rust_decimal_macros::dec!(0.05);

        self.toxic_paused_until_ms
            .retain(|_, until| now_ms < *until);
        while let Some(front) = self.pending_toxicity_checks.front() {
            if now_ms.saturating_sub(front.filled_at_ms) < TOXIC_WATCH_DELAY_MS {
                break;
            }
            let Some(item) = self.pending_toxicity_checks.pop_front() else {
                break;
            };
            let Some((bid, mid_5s)) = self.books.get(&item.token_id).and_then(|b| {
                let fresh = b.received_ms <= 0
                    || now_ms.saturating_sub(b.received_ms) <= TOXIC_BOOK_FRESH_MS;
                fresh
                    .then(|| b.best_bid().map(|best_bid| (best_bid, b.mid())))
                    .flatten()
            }) else {
                continue;
            };
            // Prefer spread-neutral mid-to-mid markout (`mid_at_fill - mid_5s`)
            // whenever both two-sided mids are available so normal bid-ask
            // spread or symmetric spread widening is never misclassified as
            // adverse selection; fall back to `(fill_price, best_bid)` only on
            // one-sided books.
            let (markout_ref, markout_now) = match (item.fill_mid, mid_5s) {
                (Some(m0), Some(m5)) if m0 > Decimal::ZERO && m5 > Decimal::ZERO => (m0, m5),
                _ => (item.fill_price, bid),
            };
            self.maker_markout
                .record_maker_markout(&item.strategy, markout_ref, markout_now);
            self.persist_maker_markout();
            self.sync_shadow_execution_friction(&item.strategy);
            let toxic = item.fill_price - bid >= toxic_drop;
            let live_alert = {
                let tracker = self
                    .live_toxicity_trackers
                    .entry(item.strategy.clone())
                    .or_default();
                tracker.record_live_fill_outcome(true, toxic);
                tracker.toxic_fill_alert(10, rust_decimal_macros::dec!(0.40))
            };
            self.shadow_evolution
                .record_live_fill_outcome(&item.strategy, true, toxic);
            if toxic
                && let Some(alert_reason) = live_alert
                    .or_else(|| self.shadow_evolution.toxic_fill_alert_for(&item.strategy))
            {
                let until = now_ms.saturating_add(TOXIC_PAUSE_MS);
                let prev = self
                    .toxic_paused_until_ms
                    .insert(item.strategy.clone(), until);
                if prev.is_none_or(|p| p <= now_ms) {
                    let msg = format!(
                        "toxic_fill_rate_pause [{}]: {alert_reason} — pausing new entries for 30m",
                        item.strategy
                    );
                    tracing::warn!("{msg}");
                    self.emit(crate::schema::Event::RiskAlert {
                        code: CoreErrorCode::RiskRejected,
                        message: msg.clone(),
                    });
                    self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                        level: blitzkrieg_market_api::AlertLevel::Warn,
                        event_type: blitzkrieg_market_api::AlertEventType::Custom(
                            "toxic_fill_rate_pause".to_string(),
                        ),
                        account_id: Some(item.account_id),
                        venue: None,
                        message: msg,
                        timestamp_ms: now_ms,
                    });
                }
            }
        }
    }

    /// E-VA companion: the single-leg orphan sweep for ATOMIC pair strategies.
    ///
    /// The atomic batch (E-VA) guarantees pair legs leave the book together —
    /// but only at SUBMISSION. Afterwards the legs live and die on their own:
    /// one leg fills, the partner's resting order is cancelled (manual, the
    /// #457 expiry sweep, a venue reject) and the strategy is left holding a
    /// NAKED leg — exposure the pair economics never priced, earning nothing
    /// and settling at the coin flip. This sweep is the compensation watch:
    /// for every (account, strategy) scope that BOTH declared `atomic_batch`
    /// AND has a governed virtual pot, a position whose partner token has no
    /// sibling position, no live partner BUY order and no in-flight partner
    /// taker past the grace window is the orphan — the sweep first tries to
    /// CHASE the missing cross-venue leg inside the pair's budget (below),
    /// and only when that is refused — the book too dear, a guard or a
    /// placement refusal — alerts once (the existing `RiskAlert` event, no
    /// new wire type) and flattens through the manual exit path (`flatten`,
    /// Taker walk out of the position's own account).
    ///
    /// Scope discipline:
    ///   - zero-config = zero behaviour: a scope with no cap in
    ///     `virtual_limits` is ungoverned and never touched — the replay
    ///     baseline stays byte-identical;
    ///   - live path only (`replay_sched()` skips — the sweep is live-panel
    ///     semantics, the nofast replay loop keeps its own shape);
    ///   - the 5 s grace window covers the serial same-tick leg landing (both
    ///     legs of one batch fill inside one evaluate cycle, and the partner's
    ///     position row can lag the first leg's by that whole pass); a
    ///     constant, not a tunable — the window is a bookkeeping race bound,
    ///     not a policy dial;
    ///   - debounce is structural: a flattened leg leaves the book, so the
    ///     next tick's condition is simply false; a flatten that failed
    ///     because a live SELL already rests for the token is skipped by
    ///     `flatten` itself (no retry storm, no extra ledger).
    ///
    /// Chase compensation (#531, the feasible arm): the missing leg is the
    /// strategy's most recent BUY order on this account for a token that is
    /// NEITHER the naked leg NOR its same-market partner (the cross-venue
    /// counterpart — `partner_token_id` names only the same-market completion
    /// token, and OME history is the only place the dead leg's token, venue
    /// provenance and round identity survive). The budget is the pair's own:
    /// the naked leg's per-share basis (`cost_usd / shares`) plus the chase
    /// price must stay within the $1.00 a UP+DOWN share pair redeems — this
    /// is the same arithmetic `escalation_guard`'s pair-cost cap applies,
    /// but that cap is keyed by `condition_id` and cannot see a cross-venue
    /// counterpart whose legs carry different condition ids, so the sweep
    /// prices the budget ITSELF into the chase limit and hands the guard a
    /// request that cannot trip the cap. A stale or empty book (`None`
    /// walk) and any guard/placement refusal are the INFEASIBLE arm: the
    /// existing alert+flatten fallback below fires unchanged.
    pub(crate) fn run_pair_orphan_sweep(&mut self, now_ms: i64) {
        if self.replay_sched() {
            return;
        }
        /// Same-tick serial landing window for a pair's two legs (see the
        /// scope discipline above). Not a tunable.
        const PAIR_LAND_GRACE_MS: i64 = 5_000;
        /// How long a placed chase has to land before the sweep stops giving
        /// it the benefit of the doubt and falls back to alert+flatten. A
        /// dry taker fills inside the same `place` call (zero latency dials)
        /// so the window is really only a LIVE-path patience bound and a
        /// debounce: while it runs, the orphan condition below keeps being
        /// true (the partner still has no position/order) and without the
        /// window the sweep would flatten the leg out from under its own
        /// chase on the very next tick. A constant, not a tunable — the
        /// flatten fallback stays the final answer either way.
        const PAIR_CHASE_WINDOW_MS: i64 = 2_000;
        // The governed atomic scopes: every (account, strategy) pair the pot
        // book has a cap for — the strategy's `atomic_batch` declaration is
        // implied by the pot existing (`virtual_limits` is only wired to
        // atomic strategies in practice; a governed scope for a non-atomic
        // strategy is a config decision we honor the same way, since the
        // orphan condition below is strategy-shape agnostic).
        let governed: Vec<(String, String)> = self.virtual_accounts.scopes();
        for (account_id, strategy) in governed {
            // The live BUY orders this strategy rests on this account, keyed
            // by token: a partner with a still-breathing entry order is not
            // orphaned (its leg is arriving), and the position side of the
            // SAME order set covers the inverse asymmetry (first leg still
            // resting + second leg already held).
            let live_partner_buys: std::collections::HashSet<String> = self
                .ome
                .live_orders()
                .into_iter()
                .filter(|o| {
                    o.side == Side::Buy
                        && o.strategy == strategy
                        && o.account_id.as_str() == account_id.as_str()
                })
                .map(|o| o.token_id.clone())
                .collect();
            let inflight_tokens: std::collections::HashSet<String> = self
                .inflight_takers
                .iter()
                .filter_map(|leg| self.ome.get(&leg.order_id))
                .filter(|o| {
                    o.side == Side::Buy
                        && o.strategy == strategy
                        && o.account_id.as_str() == account_id.as_str()
                })
                .map(|o| o.token_id.clone())
                .collect();
            let orphans: Vec<(String, String, String, String, Decimal, Decimal)> = self
                .positions
                .open_positions()
                .iter()
                .filter(|p| {
                    p.strategy == strategy
                        && p.account_id.as_str() == account_id
                        && !p.partner_token_id.is_empty()
                        // #779: the chase budget prices the per-share basis as
                        // `cost_usd / shares`. A zero-share row (an entry
                        // rolled back to zero, or a shell `drop_if_empty` has
                        // not removed yet) is not a naked leg — dividing by it
                        // PANICS. Never a candidate.
                        && p.shares > Decimal::ZERO
                        // Settlement-dead positions belong to the settlement
                        // ladder, not the unwind desk: a hold-to-settlement
                        // pair rides PAST its round end by design (the same
                        // live-only rule `can_open` and the systemic facts
                        // count by). A naked leg is only unwound at market
                        // prices while its market is still live.
                        && p.expires_at_ms > now_ms
                        && now_ms - p.entered_at_ms >= PAIR_LAND_GRACE_MS
                        && !self.positions.open_positions().iter().any(|sib| {
                            sib.token_id == p.partner_token_id
                                && sib.strategy == strategy
                                && sib.account_id.as_str() == account_id
                        })
                        // The #427 cross-venue completion set: the package's
                        // pair lands as OPPOSITE directions on the same asset
                        // in the same round (one leg per venue), while
                        // `partner_token_id` only ever names the SAME-market
                        // completion token — without this clause a fully
                        // landed pair would read as two orphans and be
                        // flattened whole, destroying the locked profit the
                        // watch exists to protect. An opposite-direction
                        // sibling in the same scope and round window (the
                        // shared `expires_at_ms` is the round identity the
                        // position carries) is the market-neutral set the
                        // strategy built; it is not naked.
                        && !self.positions.open_positions().iter().any(|sib| {
                            sib.strategy == strategy
                                && sib.account_id.as_str() == account_id
                                && sib.asset == p.asset
                                && sib.expires_at_ms == p.expires_at_ms
                                && sib.direction != p.direction
                        })
                        && !live_partner_buys.contains(&p.partner_token_id)
                        && !inflight_tokens.contains(&p.partner_token_id)
                })
                .map(|p| {
                    (
                        p.id.clone(),
                        p.token_id.clone(),
                        p.venue.clone(),
                        p.partner_token_id.clone(),
                        // The chase budget's paid half: the naked leg's
                        // per-share basis. The entry notional spent per
                        // share is what the missing leg's price must fit
                        // under ($1.00 a pair redeems).
                        p.cost_usd / p.shares,
                        p.shares,
                    )
                })
                .collect();
            for (id, token, venue, partner, basis, shares) in orphans {
                // ── Chase arm (#531 feasible): find the dead cross-venue leg
                // in OME history and re-offer it within the pair budget. The
                // infeasible arm keeps the historical alert+flatten shape
                // byte-for-byte.
                let account = AccountId::from(account_id.as_str());
                let chase = self.pair_chase_target(&account, &strategy, &token, &partner);
                let chased = match chase
                    .map(|t| {
                        // The budget cap the chase may state: the naked leg's
                        // basis is the paid half; the missing leg buys at the
                        // counterparty and the PAIR must stay inside $1.00.
                        (t, Decimal::ONE - basis)
                    })
                    .filter(|(_, cap)| *cap > Decimal::ZERO)
                {
                    Some((target, cap)) => self.pair_chase_missing_leg(
                        &target,
                        (&token, &account, &strategy),
                        shares,
                        cap,
                        now_ms,
                    ),
                    None => false,
                };
                if chased {
                    // The chase is out (a filled position or a resting BUY).
                    // The naked leg is not orphaned any more — the next tick's
                    // condition either reads the partner side (filled) or the
                    // live-BUY clause (resting), and the chase window above
                    // keeps this tick's re-judgment off the leg entirely.
                    continue;
                }
                // Chase window debounce: a chase this scope placed within the
                // window is still adjudicating (a live taker, a resting leg).
                // Skip WITHOUT alerting or flattening — the window is the
                // chase's benefit of the doubt; after it, the fallback below
                // fires.
                if let Some((_, at)) = self
                    .pair_chase_attempts
                    .get(&(account_id.clone(), strategy.clone(), token.clone()))
                    .cloned()
                    && now_ms - at < PAIR_CHASE_WINDOW_MS
                {
                    continue;
                }
                let message = format!(
                    "pair leg orphaned: strategy={strategy} account={account_id} \
                     held={token}@{venue} partner_missing={partner} — \
                     flattening the naked leg"
                );
                tracing::warn!(position = %id, token = %token, partner = %partner,
                    "pair leg orphaned — flattening the naked leg");
                self.emit(Event::RiskAlert {
                    code: CoreErrorCode::RiskRejected,
                    message,
                });
                // The manual exit path: SELL Taker walk out of the position's
                // own account (E28 §9.2), ExitReason::Manual — no new enum
                // value, the audit line above carries the real cause. A
                // refusal (a live SELL already resting, a halted breaker) is
                // the sweep's own skip posture: the position stays in the
                // book and the next tick re-judges it, so the result is
                // honestly dropped rather than swallowed.
                let _ = self.flatten(Some(&id), ExitReason::Manual, now_ms);
                // RFC 568 阶段一（观察者写点）：flatten 已处置 ⇒ 配对落
                // Closed 终态（判定链零改动 —— sweep 的 orphan 判定照旧直读
                // OME 与持仓，这里只落账）。寻址按 token 形（close_by_token）：
                // 经济键第二元是实例主账户，sweep 手里只有腿的落账账户
                // （v2 A≠B 时两者不同），token 唯一对应本轮一个市场，绕开
                // 这层不对称；幂等（同 token 跨轮旧键也一并闭账）。
                self.pair_book.close_by_token(&strategy, &token);
                // The chase did not save the leg: retire its attempt record so
                // the next tick can offer a fresh chase (a repriced book may
                // have made the pair feasible again) instead of waiting out a
                // stale window.
                self.pair_chase_attempts.remove(&(
                    account_id.clone(),
                    strategy.clone(),
                    token.clone(),
                ));
            }
        }
    }

    /// The chase arm's TARGET: the missing cross-venue leg's token, read out
    /// of the OME's order history. It is this (account, strategy) scope's
    /// most recent BUY for a token that is neither the naked leg nor the
    /// naked leg's same-market partner (`partner_token_id` names only the
    /// same-market completion token; the cross-venue counterpart's token is
    /// nowhere on the position row — the dead ORDER is the only evidence of
    /// which token the pair attempt was completing with). `None` = no
    /// missing-leg order ever existed (the entry died before resting — the
    /// starved-ledger shape) → the sweep goes straight to alert+flatten.
    pub(super) fn pair_chase_target(
        &self,
        account_id: &AccountId,
        strategy: &str,
        naked_token: &str,
        partner: &str,
    ) -> Option<String> {
        // The most recent attempt is the leg the strategy was completing:
        // `by_submitted` is the insertion order, so `.all()` is oldest first
        // — `.rfind()` reads the newest.
        self.ome
            .all()
            .into_iter()
            .filter(|o| {
                o.side == Side::Buy
                    && o.token_id != naked_token
                    && o.token_id != partner
                    && o.strategy == strategy
                    && o.account_id == *account_id
            })
            .rfind(|_| true)
            .map(|o| o.token_id.clone())
    }

    /// Re-offer the missing leg: price it off the CURRENT book (worst fill
    /// price the walk needs, `cap` = the pair budget's chase half), state the
    /// full naked size as a dry-FOK Taker, run the same guard every
    /// escalation runs, and place through `place_escalated` (entry gates off —
    /// this COMPLETES the naked position's pair, exactly the gap-fill case
    /// the one-per-asset gate would otherwise refuse). `Ok(true)` = the leg
    /// is out (filled into a position or resting live); `Ok(false)` or any
    /// error = infeasible, the caller's alert+flatten fallback proceeds.
    ///
    /// The internal key carries the slot so a NEXT round's orphan gets a
    /// fresh key (the OME refuses a duplicate live intent key): the round
    /// identity comes from the historical order, the natural fingerprint of
    /// "this pair attempt".
    /// The naked leg's identity, borrowed: (token, account, strategy) — the
    /// one tuple every chase bookkeeping (request provenance, attempt key,
    /// tracing) reads.
    pub(super) fn pair_chase_missing_leg(
        &mut self,
        missing_token: &str,
        naked: (&str, &AccountId, &str),
        size: Decimal,
        cap: Decimal,
        now_ms: i64,
    ) -> bool {
        let (naked_token, account_id, strategy) = naked;
        let Some((vwap, worst)) = self.marketable_walk(Side::Buy, missing_token, size, cap, now_ms)
        else {
            // The book cannot cover the naked size within the pair budget (or
            // is stale/absent) — the infeasible arm.
            return false;
        };
        // B1b: the chase completes the NAKED leg's pair attempt, so it runs on
        // the naked leg's family clock, not the configured grid — the missing
        // leg is sized/timed against the same round the pair was admitted
        // under. The naked POSITION carries the family (stamped at open,
        // backfilled at the expiry consumer); a `0` stamp folds to the global
        // grid, the pre-B1b slot fallback byte-for-byte.
        let naked_family = self
            .positions
            .open_positions()
            .iter()
            .find(|p| {
                p.token_id == naked_token
                    && p.account_id.as_str() == account_id.as_str()
                    && p.strategy == strategy
            })
            .map(|p| self.position_eff_round_sec(p.account_id.as_str(), p))
            .filter(|eff| *eff > 0);
        let slot = self.books_round_slot(missing_token).unwrap_or_else(|| {
            let fam = naked_family
                .unwrap_or(self.account_round_duration(account_id.as_str()))
                .max(1);
            now_ms / (fam * 1000).max(1)
        });
        let internal_key = format!("pair-chase:{naked_token}:{missing_token}:{slot}");
        let req = OrderRequest {
            token_id: missing_token.to_string(),
            // The guard's pair-cost cap keys on condition_id and the
            // counterpart legs carry DIFFERENT condition ids (that is why the
            // sweep prices the budget itself); the request carries the naked
            // leg's identity so the accounting and events name the pair
            // attempt, not a fresh condition.
            condition_id: naked_token.to_string(),
            side: Side::Buy,
            mode: FillPolicy::Taker,
            price: worst,
            size,
            internal_key: internal_key.clone(),
            strategy: strategy.to_string(),
            asset: self
                .books_asset(missing_token)
                .unwrap_or_else(|| "BTC".to_string()),
            direction: self
                .books_direction(missing_token)
                .unwrap_or_else(|| "up".to_string()),
            round_slot: slot,
            account_id: account_id.clone(),
        };
        // One attempt per window: stamp BEFORE placing — if the place dies,
        // the stamp is what keeps this tick's fallback and the window's
        // re-judgment from double-firing.
        self.pair_chase_attempts.insert(
            (
                account_id.as_str().to_string(),
                strategy.to_string(),
                naked_token.to_string(),
            ),
            (missing_token.to_string(), now_ms),
        );
        if let Err(reason) = self.escalation_guard(&req, vwap) {
            tracing::info!(
                strategy = %strategy,
                account = %account_id.as_str(),
                token = %missing_token,
                naked = %naked_token,
                price = %worst,
                cap = %cap,
                reason = %reason,
                "pair chase refused by the guard — falling back to alert+flatten"
            );
            return false;
        }
        match self.place_escalated(req, now_ms) {
            Ok((order_id, status)) => {
                // B1b: the chase order inherits the naked leg's family — the
                // same lazy idempotent stamp the placement path's market
                // lookup would have resolved, but the PAIR attempt's family
                // is authoritative (the missing leg's own market may declare
                // a different family than the round the pair was priced
                // under). A non-0 stamp is never overwritten.
                if let Some(fam) = naked_family {
                    self.ome.backfill_round_duration(&order_id, fam);
                }
                tracing::info!(
                    order = %order_id,
                    ?status,
                    strategy = %strategy,
                    account = %account_id.as_str(),
                    token = %missing_token,
                    naked = %naked_token,
                    price = %worst,
                    size = %size,
                    "pair chase placed — the missing leg is re-offered past the counterparty"
                );
                // RFC 568 阶段一（观察者写点）：chase 成功 ⇒ 把 chase 订单的
                // internal_key 绑到配对簿的缺失腿（naked token 的配对腿）——
                // chase 的成交/死亡事实经同一 on_order_event 通道更新配对状
                // 态（Partial → Complete 或 Orphan）。判定链零改动：绑回是
                // 落账，不是输入。
                let key = self
                    .ome
                    .get(&order_id)
                    .map(|o| o.internal_key.clone())
                    .unwrap_or_else(|| format!("pair-chase:{naked_token}:{missing_token}:{slot}"));
                self.pair_book
                    .bind_by_leg(strategy, account_id.as_str(), missing_token, &key);
                true
            }
            Err(e) => {
                tracing::info!(
                    strategy = %strategy,
                    account = %account_id.as_str(),
                    token = %missing_token,
                    naked = %naked_token,
                    reason = %e.message,
                    "pair chase placement failed — falling back to alert+flatten"
                );
                false
            }
        }
    }

    /// #457: close a STILL-LIVE order the kernel judges settlement-dead —
    /// mark `ForceClosed`, release its reservation, and (live mode) queue a
    /// venue cancel so the real venue state converges with the book. Refuses
    /// an order that could still fill: the manual verb is for ghosts, and a
    /// caller that wants to withdraw a live order has `cancel`.
    pub fn force_close_order(&mut self, id: &str, now_ms: i64, reason: &str) -> CoreResult<()> {
        let order = self
            .ome
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::new(CoreErrorCode::UnknownOrder, id.to_string()))?;
        if !order.status.is_live() {
            return Err(CoreError::new(
                CoreErrorCode::InvalidOrderState,
                format!("order {id} is already terminal ({:?})", order.status),
            ));
        }
        if order.round_slot > 0 {
            // B1b: the round's liveness is judged on the ORDER'S OWN family
            // clock — the three-state eff (own stamp > market declaration >
            // global grid), not the configured grid: a 3600s order must stay
            // live for its full hour even while the core runs 900s rounds.
            // A `0` family folds to the global grid — the pre-B1b value —
            // and the resolution just made is the lazy idempotent stamp.
            let eff = self.order_eff_round_sec(order.account_id.as_str(), &order);
            let expires_at = crate::round_id::round_end_ms(order.round_slot, eff);
            self.ome.backfill_round_duration(id, eff);
            if now_ms < expires_at {
                return Err(CoreError::new(
                    CoreErrorCode::InvalidOrderState,
                    format!(
                        "order {id}'s round is still live until {expires_at} — use cancel, not force-close"
                    ),
                ));
            }
        }
        let was_live = order.status.is_live();
        // Queue the venue cancel FIRST and fail closed if the cancel queue is
        // full so we never release cash/virtual reservations while a live venue
        // order has no cancel in flight.
        if was_live && let Some(vid) = order.venue_order_id.as_ref() {
            let venue = self.execution_venue_of(order.account_id.as_str(), &order.token_id);
            if let Err(e) = self.queue_venue_cancel(venue, vid.clone()) {
                let msg = format!(
                    "force_close_cancel_queue_full: refusing to release reservations for order {id} (venue {vid}) because venue cancel could not be queued ({})",
                    e.message
                );
                tracing::error!(order = %id, venue_order_id = %vid, error = %e.message, "{msg}");
                self.emit_risk_alert(CoreErrorCode::Internal, msg);
                return Err(e);
            }
        }
        if order.side == Side::Buy
            && let Ok(l) = self.accounts.get_mut(&order.account_id)
        {
            let released = l.release(id);
            // The released notional must equal the order's outstanding
            // commitment; over-release creates cash, under-release leaves a
            // stray hold the audit halts on.
            let remaining = (order.size - order.filled_size).max(Decimal::ZERO);
            let expected = order.price.checked_mul(remaining).ok_or_else(|| {
                CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!("order {id} reservation notional overflow"),
                )
            })?;
            if released != expected {
                return Err(CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!(
                        "order {id} release mismatch: ledger released {released}, outstanding commitment {expected}"
                    ),
                ));
            }
        }
        // E-VA: expiry/force-close releases the virtual hold too.
        self.virtual_release_order(&order);
        // Evidence is written together with the terminal status transition.
        self.ome.mark_terminal_with_evidence(
            id,
            OrderStatus::ForceClosed,
            crate::model::TerminalEvidenceSource::KernelForcedClose,
            now_ms,
        )?;
        // RFC 568 阶段一：死亡事实（过期强平）喂配对簿。
        self.pair_on_order_event(&order.internal_key, Decimal::ZERO, true);
        if let Some(engine) = self.engine.as_mut() {
            engine.release_pending_token_for_strategy(
                order.account_id.as_str(),
                &order.strategy,
                &order.token_id,
            );
        }
        if self.replay_sched() {
            self.fast_path.fast_orders_dirty = true;
        }
        tracing::warn!(
            order = %id,
            strategy = %order.strategy,
            token = %order.token_id,
            reason = %reason,
            "order force-closed by the kernel — round expired and no honest terminal receipt arrived (#457)"
        );
        // The audit trail's whole point: "we withdrew" (Cancelled) and "we gave
        // up waiting" (ForceClosed) must stay readable apart on disk.
        self.persist_audit_value(serde_json::json!({
            "kind": "force_close",
            "ts_ms": now_ms,
            "order_id": id,
            "strategy": order.strategy,
            "token_id": order.token_id,
            "round_slot": order.round_slot,
            "reason": reason,
        }));
        self.emit_order(id);
        Ok(())
    }
}
