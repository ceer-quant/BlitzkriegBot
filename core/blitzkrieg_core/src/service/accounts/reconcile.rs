//! Venue self-check and reconcile bookkeeping (#780).

use crate::model::*;
use crate::schema::Event;
use crate::service::config::UnverifiedExpiryPolicy;
use rust_decimal::Decimal;
use std::collections::HashSet;

use crate::service::{PLACE_TIMEOUT_VERDICT_MS, SWEEP_FAILURE_FREEZE};

use super::Core;

impl Core {
    /// Trading-capability self-check result from the live venue bridge. A
    /// failed report freezes trading — the probe exercised the venue paths a
    /// live order shares (authenticated balance, reconciliation sweep), so
    /// failing them means order egress cannot work either.
    ///
    /// 2026-10-25 多场馆雪崩定谳：the freeze is VENUE-SCOPED — the failing
    /// probes are one venue's transport, so only the accounts bound to that
    /// venue stop entering. A global freeze here let polymarket's network
    /// blip veto a healthy polysimulator account's entries for the rest of
    /// the session (the two venues "took turns" being alive — each one's
    /// failure froze the other's survivors). The legacy global
    /// `freeze_trading` stays for causes with no venue dimension (audit
    /// halt, or a venue with no bound account); the `engine.stats.selfCheck`
    /// readout carries the last report regardless of which venue filed it.
    pub fn on_venue_self_check(
        &mut self,
        venue: &str,
        report: blitzkrieg_market_api::SelfCheckReport,
    ) {
        let ok = report.ok;
        let ts = report.ts_ms;
        for item in &report.items {
            eprintln!(
                "core: self-check [{}] {}: {} ({})",
                venue,
                item.name,
                if item.ok { "ok" } else { "FAIL" },
                item.detail
            );
        }
        self.last_self_check = Some(report);
        if !ok {
            // #184: name the failing probe(s) in the message, not just "failed".
            // The items are already in `engine.stats.selfCheck`, but an operator
            // reading the log needs the reason on the line itself.
            let failed = self
                .last_self_check
                .as_ref()
                .map(|r| {
                    r.items
                        .iter()
                        .filter(|i| !i.ok)
                        .map(|i| format!("{}: {}", i.name, i.detail))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let message = if failed.is_empty() {
                format!(
                    "trading self-check failed on {venue} (venue unreachable or credentials rejected)"
                )
            } else {
                format!(
                    "trading self-check failed on {venue}: {}",
                    failed.join("; ")
                )
            };
            tracing::error!(detail = %message, venue = %venue, "trading self-check failed");
            // Root cause into the one slot (code VENUE_ERROR, not the freeze's
            // own wording) — this path has no other carrier of its own.
            self.note_error(
                &crate::model::CoreError::new(
                    blitzkrieg_market_api::CoreErrorCode::VenueError,
                    message.clone(),
                ),
                ts,
            );
            // The freeze lands on the venue's bound accounts (multi-account
            // #532 routing): same contract as `freeze_account` — new entries
            // refused, closes keep flowing.
            let bound = self.accounts.account_ids_bound_to_venue(venue);
            if bound.is_empty() {
                // #187: NO account carries this venue's failure. The old code
                // escalated to `freeze_trading` → `risk.kill` +
                // `GLOBAL_KILL_ACCOUNT`, so one venue's network blip stopped
                // every account on every venue (the audit's P1-7). A venue
                // failure may only ever produce a VENUE-scoped halt, so it
                // lands on the venue axis and stays unattributed — the alert
                // names the venue and says no account is bound, instead of
                // quietly pretending the whole kernel is broken.
                self.halt_venue_unattributed(venue, message, ts);
                return;
            }
            for account in bound {
                self.freeze_account_auto(&account, message.clone(), Some(venue), ts);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn venue_sweep_failure_streak(&self, venue: &str) -> u32 {
        self.freeze_book
            .consecutive_sweep_failures_by_venue
            .get(venue)
            .copied()
            .unwrap_or(0)
    }

    /// E31-b: the executor's reconciliation sweep failed three times in a row.
    /// The sweep is the safety net that repairs missed fills, retires ghosts
    /// and cancels orphans; a blind sweep lets the book drift silently, so
    /// trading freezes until the operator or a restart re-probes the channel.
    ///
    /// VENUE-SCOPED (2026-10-25 多场馆雪崩定谳): `venue` names the reporting
    /// plugin; the freeze lands on the accounts bound to it. The per-venue
    /// streak lives in `consecutive_sweep_failures_by_venue` — a healthy
    /// sibling venue's sweeps keep resetting nothing here, and their accounts
    /// keep trading. The legacy global counter/`freeze_trading` path survives
    /// only for callers with no venue attribution (the in-kernel dry sweep).
    pub fn on_venue_reconcile_failed(
        &mut self,
        venue: &str,
        err: crate::model::CoreError,
        now_ms: i64,
    ) {
        let streak = self
            .freeze_book
            .consecutive_sweep_failures_by_venue
            .entry(venue.to_string())
            .or_default();
        *streak = streak.saturating_add(1);
        let streak = *streak;
        let message = format!("reconciliation sweep failed ({streak}): {}", err.message);
        // #184: the safety net reporting on itself is an ops-critical line, and it
        // belongs at error level from the FIRST failure — not only when the third
        // one finally freezes trading. The streak and the threshold ride along so
        // one line answers "how bad is this and what happens next".
        tracing::error!(
            venue = %venue,
            streak,
            threshold = SWEEP_FAILURE_FREEZE,
            code = ?err.code,
            "{}",
            message
        );
        self.note_error(
            &crate::model::CoreError::new(err.code, message.clone()),
            now_ms,
        );
        if streak >= SWEEP_FAILURE_FREEZE {
            let message = format!(
                "reconciliation sweep failed {streak} times in a row on {venue}: {}",
                err.message
            );
            let accounts = self.accounts.account_ids_bound_to_venue(venue);
            if accounts.is_empty() {
                // #187: same narrowing as the self-check path above — a venue
                // with nobody bound to it gets a VENUE halt and an unattributed
                // alert, never a process-level kill switch.
                self.halt_venue_unattributed(venue, message, now_ms);
                return;
            }
            for account in accounts {
                self.freeze_account_auto(&account, message.clone(), Some(venue), now_ms);
            }
        }
    }

    /// #187: a venue health failure with **no account bound to it**. The venue
    /// axis takes the halt; the operator gets an unattributed alert that says so
    /// in words. It does NOT touch `risk.kill` / `GLOBAL_KILL_ACCOUNT` — that
    /// is the operator's lever alone (`HaltScope::GlobalOperator`).
    ///
    /// Returns `true` when this transitioned the venue from healthy to halted
    /// (the 0 → 1 edge) — the alert fires once per outage, not once per probe.
    fn halt_venue_unattributed(&mut self, venue: &str, message: String, now_ms: i64) -> bool {
        let is_new = self.venue_halts.halt(venue, message.clone(), now_ms);
        if !is_new {
            return false;
        }
        tracing::error!(
            venue = %venue,
            "{}",
            format!(
                "venue `{venue}` halted (venue scope, NO account bound): {message}"
            )
        );
        // An unattributed alert, not a silent drop and not an escalation: the
        // panel's risk-alert lane shows the venue and the fact that nobody is
        // bound to it, so the operator can bind an account or fix the venue.
        self.emit(Event::RiskAlert {
            code: blitzkrieg_market_api::CoreErrorCode::VenueError,
            message: format!(
                "场馆 {venue} 已停止新入场（venue 作用域）：没有任何账户绑定该 venue，\
                 因此无法落到账户闸门；未升级为全局熔断。原因：{message}"
            ),
        });
        true
    }

    /// Legacy global form kept for callers with no venue attribution. The
    /// in-kernel dry sweep and any pre-plugin path land here.
    pub fn on_reconcile_failed(&mut self, err: crate::model::CoreError, now_ms: i64) {
        self.freeze_book.consecutive_sweep_failures = self
            .freeze_book
            .consecutive_sweep_failures
            .saturating_add(1);
        let streak = self.freeze_book.consecutive_sweep_failures;
        let message = format!("reconciliation sweep failed ({streak}): {}", err.message);
        // #184: the safety net reporting on itself is an ops-critical line, and it
        // belongs at error level from the FIRST failure — not only when the third
        // one finally freezes trading. The streak and the threshold ride along so
        // one line answers "how bad is this and what happens next".
        tracing::error!(
            streak,
            threshold = SWEEP_FAILURE_FREEZE,
            code = ?err.code,
            "{}",
            message
        );
        self.note_error(
            &crate::model::CoreError::new(err.code, message.clone()),
            now_ms,
        );
        if streak >= SWEEP_FAILURE_FREEZE {
            self.freeze_trading(
                format!(
                    "reconciliation sweep failed {streak} times in a row: {}",
                    err.message
                ),
                now_ms,
            );
        }
    }

    /// Map a venue order id to a core order (for user-WS events). Returns the
    /// core id when known.
    pub fn core_id_for_venue(&self, venue_or_core: &str) -> Option<String> {
        self.ome
            .by_venue_or_id(venue_or_core)
            .map(|o| o.order_id.clone())
    }

    /// Live orders accepted locally but not yet submitted to the venue (no
    /// venue id bound). The live bridge submits these each tick.
    ///
    /// `place_uncertain` orders are excluded: their POST already timed out, so
    /// the venue's answer is unknown and a re-submit would be a SECOND real
    /// order at any venue without a client-id dedupe. The #462 retirement sweep
    /// (`resolve_place_timeouts`) still sees them and decides their fate.
    pub fn pending_unbound(&self) -> Vec<TrackedOrder> {
        self.ome
            .live_orders()
            .into_iter()
            .filter(|o| o.venue_order_id.is_none() && !o.place_uncertain)
            .cloned()
            .collect()
    }

    /// `pending_unbound` filtered to ONE venue: the multi-plugin executor
    /// drain. The routing truth is the ORDER'S OWN execution venue
    /// (`execution_venue_for`: RFC-661 M1 — the placing account's binding
    /// resolves its OWN (venue, token) dual-key row first, so a shared
    /// token's two accounts each route to their own executor; the account
    /// dimension is the AMBIGUITY DISCRIMINATOR, not an override — a
    /// token-only read refuses on two candidate rows and could not pick)
    /// — an order whose execution venue
    /// resolves to nothing, or to a market with no venue label, is UNTAGGED
    /// and routes to the requested plugin only when it is the host's active
    /// plugin — the single-plugin behaviour, unchanged. With the lookup empty
    /// (engine down, replay corpora) every order is untagged, so each executor
    /// sees all of them exactly as the pre-routing bridge did.
    pub fn pending_unbound_for_venue(&self, venue: &str) -> Vec<TrackedOrder> {
        self.pending_unbound()
            .into_iter()
            .filter(|o| self.execution_venue_of(o.account_id.as_str(), &o.token_id) == venue)
            .collect()
    }

    /// Live orders whose execution venue resolves to a DIFFERENT venue than
    /// `venue`. `reconcile_scoped` treats this set as "not my snapshot's
    /// business" — a Kalshi sweep must never judge a Polymarket order.
    fn other_venue_orders(&self, venue: &str) -> std::collections::HashSet<crate::model::OrderId> {
        self.ome
            .live_orders()
            .into_iter()
            .filter(|o| {
                let own = self.execution_venue_of(o.account_id.as_str(), &o.token_id);
                !own.is_empty() && own != venue
            })
            .map(|o| o.order_id.clone())
            .collect()
    }

    /// The venue that should execute this order: the placing account's
    /// binding rides through [`Engine::execution_venue_for`] — RFC-661 M1:
    /// the (venue, token) dual-key table holds each venue's OWN row for a
    /// byte-identical token, so the binding's own row names the executor.
    /// The account parameter is the AMBIGUITY DISCRIMINATOR (a shared token
    /// carries one row per venue; a token-only read refuses on two
    /// candidates), not a mirror-era leftover — it stays. `""` when the
    /// engine is down or the token belongs to no market: UNTAGGED, never
    /// "venue empty-string" — callers route
    /// untagged work to the active plugin instead of guessing. Fallbacks to
    /// the plain table lookup when the engine is down (same empty answer,
    /// kept total for the host's drain seam, which cannot go through the
    /// engine handle).
    pub fn execution_venue_of(&self, account: &str, token_id: &str) -> String {
        self.engine
            .as_ref()
            .and_then(|e| e.execution_venue_for(account, token_id))
            .unwrap_or_default()
    }

    /// The venue a token belongs to under the live round list, `""` when the
    /// engine is down or the token belongs to no labelled market. Empty means
    /// UNTAGGED, never "venue empty-string": callers route untagged work to
    /// the active plugin instead of guessing.
    pub fn venue_of_token(&self, token_id: &str) -> String {
        self.engine
            .as_ref()
            .and_then(|e| e.venue_of(token_id))
            .unwrap_or_default()
    }

    /// Attach the venue id returned by a successful LIVE POST and mark it live.
    pub fn bind_venue(
        &mut self,
        core_id: &str,
        venue_order_id: String,
        now_ms: i64,
    ) -> CoreResult<()> {
        self.ome.bind_venue(core_id, venue_order_id, now_ms)?;
        self.ome.mark_live(core_id, now_ms)?;
        self.emit_order(core_id);
        Ok(())
    }

    /// Run a reconciliation sweep against a venue snapshot. Applies missed fills
    /// and repairs ghost/partial orders, emitting a report event.
    pub fn reconcile(
        &mut self,
        snap: crate::reconcile::VenueSnapshot,
    ) -> CoreResult<crate::reconcile::ReconcileReport> {
        self.reconcile_for_venue(snap, "")
    }

    /// [`Self::reconcile`] scoped to the REPORTING venue.
    ///
    /// With several plugins live every executor runs its own sweep carrying
    /// only ITS venue's open order ids. Unscoped, each sweep judged every
    /// venue's live orders and force-closed the other venues' resting orders as
    /// ghosts — they kept resting at their own venue, unmanaged, and the orphan
    /// sweep skipped them because `known_venue_ids` still listed them. `""`
    /// keeps the unscoped behaviour (single-venue hosts, in-process tests,
    /// replay).
    pub fn reconcile_for_venue(
        &mut self,
        snap: crate::reconcile::VenueSnapshot,
        venue: &str,
    ) -> CoreResult<crate::reconcile::ReconcileReport> {
        // Which orders actually rested at sweep time. The OME mutation below
        // stamps them terminal in one pass, so this is the only place the
        // `was_live` guard `cancel` uses can still be read (#776). Taken over
        // ALL live orders: the scoped sweep below only touches its own venue's
        // rows, so a sibling's id here is simply never consulted.
        let live_before: HashSet<OrderId> = self
            .ome
            .live_orders()
            .into_iter()
            .map(|o| o.order_id.clone())
            .collect();
        let report = if venue.is_empty() {
            crate::reconcile::reconcile(self, &snap)?
        } else {
            // Orders whose execution venue is a DIFFERENT one are not this
            // sweep's business. An order whose venue cannot be resolved today
            // (engine down, token delisted) stays in scope: no other sweep can
            // prove anything about it either.
            let skip = self.other_venue_orders(venue);
            crate::reconcile::reconcile_scoped(self, &snap, &skip)?
        };
        // The sweep channel for this venue just proved itself alive — reset only
        // this venue's failure streak so a healthy sibling venue cannot mask an
        // unhealthy venue's consecutive sweep failures.
        self.freeze_book.consecutive_sweep_failures = 0;
        if venue.is_empty() {
            self.freeze_book.consecutive_sweep_failures_by_venue.clear();
        } else {
            self.freeze_book
                .consecutive_sweep_failures_by_venue
                .remove(venue);
        }
        // #1045: 冻结自愈只解 `VenueRejection` 闸门（带 FREEZE_AUTO_LIFT_MIN_MS
        // debounce），`Manual`/`DailyLoss` 闸门对此无感。auto_lift_if_venue_healthy
        // 内部已按 reason_kind 过滤，这里只需遍历全部闸门。
        for account in self.account_gates().keys().cloned().collect::<Vec<_>>() {
            self.auto_lift_if_venue_healthy(account.as_str(), Some(venue), snap.now_ms);
        }
        // #187: the venue axis lifts on the SAME evidence — a sweep that just
        // ran is proof the venue's transport works. Same debounce discipline as
        // the account axis (a flapping venue must not open/close every cycle).
        if !venue.is_empty() {
            self.auto_lift_venue_halt(venue, snap.now_ms);
        }
        // Gap fills were already applied atomically inside `reconcile_scoped`
        // before ghost detection so reservations match `ome.filled_size`.
        // Fills the sweep absorbed into an order that had already ended:
        // the size is booked, the terminal status kept, and the operator told.
        for late in report.late_fills.clone() {
            self.emit_late_fill(&late, snap.now_ms);
        }
        // Trades on orders the OME never issued (manual closes made directly
        // on the venue): fold them into the position book so the position
        // cannot haunt the exit rules forever. Every trade gets a VERDICT
        // (#175) — an attributed row folds into exactly its own account's
        // position, an unattributed or ambiguous one is PARKED and reported
        // rather than guessed into some book.
        let fold_verdicts = self.apply_external_fills(&report.unknown_fills, venue, snap.now_ms);
        self.report_parked_fills(&fold_verdicts, snap.now_ms);
        // #987, issue 991: reconcile backfill — venue cash truth has caught up for any
        // token showing a venue fill. Mark fallback-closed positions on those
        // tokens `source == "reconciled"`, keeping the fallback exit price
        // unchanged: the venue's real fill prices stay in this report
        // (`VenueTrade.price` / `FilledGap` deltas) and are NOT copied onto the
        // closed row — the fill's price, size and account need not match the
        // row's unsold remainder, and the close's cash ledgers (expiry-fallback
        // credit, day budget, per-strategy accounting, breaker) cannot be
        // replayed here. A reconciled row stays on the unverified exposure
        // report, flagged.
        let venue_tokens: HashSet<&str> = report
            .unknown_fills
            .iter()
            .filter(|t| t.side == Side::Sell)
            .map(|t| t.token_id.as_str())
            .chain(report.actions.iter().filter_map(|a| match a {
                crate::reconcile::ReconcileAction::FilledGap { delta, .. } => {
                    Some(delta.token_id.as_str())
                }
                _ => None,
            }))
            .collect();
        if !venue_tokens.is_empty() {
            let mem_flipped = self
                .positions
                .backfill_fallback_to_venue_tokens(&venue_tokens);
            let db_flipped = self
                .trade_log
                .as_ref()
                .map(|log| {
                    match log.mark_fallback_reconciled_by_tokens(&venue_tokens, snap.now_ms) {
                        Ok(n) => n,
                        Err(e) => {
                            tracing::warn!(
                                error = ?e,
                                "reconcile backfill: SQLite fallback->reconciled update failed"
                            );
                            0
                        }
                    }
                })
                .unwrap_or(0);
            let flipped = mem_flipped.max(db_flipped);
            if flipped > 0 {
                tracing::info!(
                    flipped,
                    mem_flipped,
                    db_flipped,
                    "reconcile backfill: venue cash truth confirmed {} fallback-closed position(s); source marked reconciled, fallback exit price kept (issue 991: estimated prices are never re-labeled venue)",
                    flipped
                );
            }
        }
        // Issue #991 (receivable policy): a venue SELL fill on a token is venue
        // CASH TRUTH at a real price — exactly what a fallback receivable
        // claim is waiting for. Redeem the claims whose token the sweep saw
        // traded: receivable → cash, #998 correction rows for the
        // venue-vs-estimate delta, the trade record amended by the same delta.
        // (The venue fill itself books nothing extra here: it moved on a
        // position we already wrote off — the fill's notional belongs to
        // whoever bought our old inventory, not to this book; the claim's
        // redemption is this book's money fact.)
        if self.config.unverified_expiry_policy == UnverifiedExpiryPolicy::Receivable {
            let truth: std::collections::HashMap<String, Decimal> = self
                .settlement
                .fallback_claims()
                .filter_map(|c| {
                    let t = c.token_id.as_str();
                    if !venue_tokens.contains(t) {
                        return None;
                    }
                    // A real venue SELL price on this token. FilledGap deltas
                    // carry the venue's fill price too — both are the venue's
                    // word on what the token traded at.
                    let price = report
                        .unknown_fills
                        .iter()
                        .filter(|f| f.side == Side::Sell && f.token_id.as_str() == t)
                        .map(|f| f.price)
                        .chain(report.actions.iter().filter_map(|a| match a {
                            crate::reconcile::ReconcileAction::FilledGap { delta, .. }
                                if delta.token_id.as_str() == t && delta.side == Side::Sell =>
                            {
                                Some(delta.price)
                            }
                            _ => None,
                        }))
                        .next_back();
                    price.map(|p| (c.position_id.clone(), p))
                })
                .collect();
            if !truth.is_empty() {
                let redeemed =
                    self.redeem_fallback_claims_at(&move |id| truth.get(id).copied(), snap.now_ms);
                if redeemed > 0 {
                    tracing::info!(
                        redeemed,
                        "reconcile sweep redeemed fallback receivable(s) at venue fill prices (issue 991)"
                    );
                }
            }
        }
        // #184 backstop: an order whose withdrawal was requested but whose
        // venue ack never arrived. If THIS venue's authoritative snapshot no
        // longer lists it, the absence is proof the order is off the book —
        // the confirm we were waiting for was simply dropped (queue cap, bridge
        // death, WS gap). Terminalise on that proof and release; an order the
        // snapshot still lists is left live with its money held, because it can
        // still fill.
        //
        // Scoped to the reporting venue on purpose: another venue's snapshot
        // cannot speak for this order (`skip` already encodes that), and an
        // EMPTY venue name means the sweep is unscoped (in-process tests,
        // replay) where the snapshot IS the whole world.
        let cancel_waiting: Vec<(OrderId, String)> = self
            .ome
            .live_orders()
            .into_iter()
            .filter(|o| o.cancel_requested)
            .filter(|o| {
                venue.is_empty()
                    || self.execution_venue_of(o.account_id.as_str(), &o.token_id) == venue
            })
            .filter_map(|o| {
                let vid = o.venue_order_id.clone()?;
                Some((o.order_id.clone(), vid))
            })
            .filter(|(_, vid)| !snap.open_order_ids.iter().any(|open| open == vid))
            .collect();
        for (id, vid) in cancel_waiting {
            let Some(order) = self.ome.get(&id).cloned() else {
                continue;
            };
            let was_live = live_before.contains(order.order_id.as_str());
            tracing::warn!(
                order = %id,
                venue_order_id = %vid,
                "cancel-requested order is absent from the venue snapshot — \
                 terminalising on the venue's own absence (#184)"
            );
            self.ome.mark_terminal_with_evidence(
                &id,
                OrderStatus::Cancelled,
                crate::model::TerminalEvidenceSource::VenueCancelAck {
                    venue_order_id: vid,
                },
                snap.now_ms,
            )?;
            self.release_order_bookkeeping(&order, was_live, "reconcile cancel backstop")?;
            self.emit_order(&id);
        }
        // A terminal status the sweep just stamped (filled-without-gap,
        // vanished→cancelled, ghost→force-closed) must reach orders.jsonl the
        // same way every other status change does — otherwise a restart
        // re-adopts terminal orders as LIVE and force-closes them all over
        // again. emit_order already persists; these mutations bypass it.
        //
        // #776: a CANCELLED/FORCE-CLOSED order also owes the money bookkeeping
        // every other terminal transition runs — its BUY reservation released,
        // the strategy's virtual hold returned, the pair slot marked dead and
        // (for a hold-to-settlement strategy) the pending token lifted. The
        // sweep used to stamp the status alone, so a reconciled-away BUY kept
        // its reservation forever: the audit called it a stray hold, halted,
        // and every later entry was refused. One implementation
        // (`release_order_bookkeeping`), two callers — the explicit cancel and
        // this sweep. `was_live` comes from the pre-sweep snapshot, so the
        // operation is idempotent exactly like the cancel path.
        for action in &report.actions {
            match action {
                crate::reconcile::ReconcileAction::MarkedFilled { core_order_id } => {
                    self.persist_order(core_order_id)?;
                }
                crate::reconcile::ReconcileAction::MarkedCancelled { core_order_id } => {
                    // detect_ghosts stamped Cancelled + released the reservation
                    // itself (#184: stamp first, release second, both fail-closed).
                    // Re-releasing here would observe an emptied reservation and
                    // abort a clean sweep — bookkeeping happened exactly once.
                    self.persist_order(core_order_id)?;
                }
                crate::reconcile::ReconcileAction::MarkedForceClosed { core_order_id } => {
                    // Ghost the venue never knew: detect_ghosts stamped ForceClosed
                    // but left the money bookkeeping to the sweep — release exactly
                    // once, fail-closed (a mismatch aborts, no silent stray holds).
                    if let Some(order) = self.ome.get(core_order_id).cloned() {
                        let was_live = live_before.contains(order.order_id.as_str());
                        self.release_order_bookkeeping(&order, was_live, "reconcile")?;
                    }
                    self.persist_order(core_order_id)?;
                }
                crate::reconcile::ReconcileAction::FilledGap { .. } => {}
            }
        }
        // #462: retire place-timeout orders the venue never gave evidence for
        // (see `resolve_place_timeouts`).
        self.resolve_place_timeouts(&snap);
        if !report.actions.is_empty()
            || !report.suspect_ghost_ids.is_empty()
            || !report.unknown_fills.is_empty()
        {
            let filled = report
                .actions
                .iter()
                .filter(|a| matches!(a, crate::reconcile::ReconcileAction::FilledGap { .. }))
                .count();
            let marked_filled = report
                .actions
                .iter()
                .filter(|a| matches!(a, crate::reconcile::ReconcileAction::MarkedFilled { .. }))
                .count();
            let marked_cancelled = report
                .actions
                .iter()
                .filter(|a| matches!(a, crate::reconcile::ReconcileAction::MarkedCancelled { .. }))
                .count();
            let marked_force_closed = report
                .actions
                .iter()
                .filter(|a| {
                    matches!(
                        a,
                        crate::reconcile::ReconcileAction::MarkedForceClosed { .. }
                    )
                })
                .count();
            // #184: a sweep that had to REPAIR something is a drift report — the
            // local book disagreed with the venue and the safety net caught it.
            // The net working is good news; the divergence is not, and an
            // operator has to be able to see it in the run log without reading
            // the panel. Only repairs and ghost suspicions are errors: external
            // fills alone are a manual close made on the venue (informational).
            if !report.actions.is_empty() || !report.suspect_ghost_ids.is_empty() {
                tracing::error!(
                    filled_gaps = filled,
                    marked_filled,
                    marked_cancelled,
                    marked_force_closed,
                    ghosts = ?report.suspect_ghost_ids,
                    "reconciliation drift repaired: the venue disagreed with the core's book"
                );
            } else {
                tracing::info!(
                    external_fills = report.unknown_fills.len(),
                    "reconciliation: external (manual) fills folded into the position book"
                );
            }
            self.emit(Event::ReconcileReport {
                filled,
                marked_filled,
                marked_cancelled,
                marked_force_closed,
                ghost_ids: report.suspect_ghost_ids.clone(),
            });
        }
        Ok(report)
    }

    /// #175: the account that OWNS a venue's cash — the attribution source for
    /// market plugins that cannot name an account themselves (their credential
    /// is process-wide, so they know the venue, not the account).
    ///
    /// This is not a default and not a guess: it is the same binding venue cash
    /// reports are folded into (`venue_cash_account`, #646). `None` means the
    /// venue has no unique owner (unbound with several books on file, or
    /// several accounts sharing it) — the caller must then leave the trade
    /// unattributed rather than pick one, and the fold parks it.
    pub fn account_owning_venue_cash(&self, venue: &str) -> Option<AccountId> {
        self.venue_cash_account(venue)
    }

    /// #175: which account a venue-routed fill provably moves — the live-WS
    /// hop's attribution, using the SAME two proofs as the reconcile fold and
    /// no default constant.
    ///
    /// The market-plugin contract (`MarketFill`) carries no account, so the
    /// owner comes from the kernel's own order book: the order the fill names,
    /// else the single live order on (token, side). Zero or 2+ candidates is
    /// `None` and the caller refuses the fill — after parking it via
    /// [`Self::park_unattributed_venue_fill`].
    pub fn account_for_market_fill(
        &self,
        external_order_id: &str,
        token_id: &str,
        side: crate::model::Side,
    ) -> Option<AccountId> {
        self.ome
            .resolve_account_for(external_order_id, token_id, side)
    }

    /// #175: record one unattributed venue fill — report row, `RiskAlert` and
    /// audit row — for callers that never reach `apply_external_fills` (the
    /// live user-WS hop, where the fill arrives as a `MarketFill` and the core
    /// refuses to construct a `Fill` without a proven account).
    ///
    /// Deduped by (venue, trade id) like the reconcile fold, so a stream that
    /// re-delivers the same execution does not page the operator twice.
    pub fn park_unattributed_venue_fill(
        &mut self,
        fill: crate::reconcile::UnattributedFill,
        now_ms: i64,
    ) {
        if !self.positions.park_unattributed_fill(fill.clone()) {
            return;
        }
        let message = format!(
            "unattributed_fill reason={} count=1 venue={} token={} account={} first_trade={} size={} price={} — parked on the unverified-exposure report, nothing booked",
            fill.reason.as_str(),
            fill.venue,
            fill.token_id,
            fill.account.as_ref().map(|a| a.as_str()).unwrap_or("-"),
            if fill.trade_id.is_empty() {
                "-"
            } else {
                &fill.trade_id
            },
            fill.size,
            fill.price,
        );
        tracing::error!(
            reason = fill.reason.as_str(),
            venue = %fill.venue,
            token = %fill.token_id,
            order = %fill.venue_order_id,
            "venue fill could not be attributed — parked, nothing booked (#175)"
        );
        self.emit(Event::RiskAlert {
            code: CoreErrorCode::Internal,
            message,
        });
        self.persist_audit_value(serde_json::json!({
            "atMs": now_ms,
            "event": "unattributed_fill",
            "reason": fill.reason.as_str(),
            "count": 1,
            "fills": [{
                "venue": fill.venue,
                "venueOrderId": fill.venue_order_id,
                "tradeId": fill.trade_id,
                "tokenId": fill.token_id,
                "account": fill.account.as_ref().map(|a| a.as_str()),
                "side": fill.side.as_str(),
                "size": fill.size.to_string(),
                "price": fill.price.to_string(),
                "tsMs": fill.ts_ms,
            }],
        }));
    }

    /// Fold external fills (venue trades on orders the OME does not track) into
    /// the position book, one ATTRIBUTION VERDICT per trade (issue #175).
    ///
    /// A manual SELL reduces a position and settles its account's ledger for
    /// the cash that actually moved; a manual BUY rebuilds a position a
    /// place-timeout order really filled (#462). Both need the SAME fact the
    /// venue row used to omit: WHICH ACCOUNT. A token can be held by several
    /// accounts at once (`pending_tokens` is keyed `(account, token)`), so
    /// token-only matching is not a heuristic, it is a cross-account bank
    /// transfer: account B's manual sell closed account A's position, booked A
    /// the realized gain, and left B's cash gone with B's shares still on the
    /// book.
    ///
    /// Rules, in order:
    /// 1. no account on the trade → [`FoldVerdict::Parked`] with
    ///    `MissingAccount`. Never `default_account_id()`.
    /// 2. account named, exactly one open position for (account, token) → fold
    ///    into THAT row.
    /// 3. account named, two or more positions match → `Parked` with
    ///    `AmbiguousPosition`: the book cannot say which row the sell reduces,
    ///    so it touches neither.
    /// 4. account named, no open position of ours on that token → `Parked` with
    ///    `UnknownPosition` (inventory this kernel never opened).
    ///
    /// Parked verdicts go to the caller, which reports them on
    /// `positions.unverified_exposure` and raises a `RiskAlert` — an unknown
    /// owner is a first-class state, never a default (L4).
    ///
    /// Dedup is persisted per `(venue, account)` scope using stable fill
    /// identities (primary `trade_id`, falling back to a deterministic fill
    /// fingerprint when `trade_id` is empty), so cross-venue, multi-account,
    /// same-millisecond, and late out-of-order external fills are never dropped
    /// by another scope's newer timestamp while replays remain strictly
    /// idempotent across restarts. Parked rows are recorded too so an
    /// unattributed fill is reported once rather than turning into an alert
    /// storm.
    ///
    /// F2 still truncates an attributed SELL to the inventory it can actually
    /// prove (size AND proceeds), so a mis-sized venue row cannot mint cash.
    pub(crate) fn apply_external_fills(
        &mut self,
        fills: &[crate::reconcile::VenueTrade],
        venue: &str,
        now_ms: i64,
    ) -> Vec<crate::reconcile::FoldVerdict> {
        use crate::position_db::ReconDedupState;
        use crate::reconcile::{FoldVerdict, UnattributedFill, UnattributedReason};

        if fills.is_empty() {
            return Vec::new();
        }
        let mut verdicts: Vec<FoldVerdict> = Vec::with_capacity(fills.len());
        let mut mutated = false;
        for t in fills {
            let acct_str = t.account.as_ref().map(|a| a.as_str());
            let fill_key = ReconDedupState::fill_key(
                &t.trade_id,
                &t.venue_order_id,
                t.token_id.as_str(),
                t.side,
                t.ts_ms,
                t.size,
                t.price,
            );
            if self
                .recon_dedup
                .is_seen(venue, acct_str, &fill_key, t.ts_ms)
            {
                continue;
            }
            self.recon_dedup
                .mark_seen(venue, acct_str, fill_key, t.ts_ms);
            mutated = true;

            // A venue row with no account cannot be attributed at all. This
            // check runs BEFORE the side split: an unattributed BUY used to be
            // force-landed on `default`, and an unattributed SELL used to be
            // matched by token alone. Both are the same defect.
            let Some(account) = t.account.clone() else {
                verdicts.push(FoldVerdict::Parked(UnattributedFill {
                    venue: venue.to_string(),
                    venue_order_id: t.venue_order_id.clone(),
                    trade_id: t.trade_id.clone(),
                    token_id: t.token_id.clone(),
                    account: None,
                    side: t.side,
                    size: t.size,
                    price: t.price,
                    ts_ms: t.ts_ms,
                    reason: UnattributedReason::MissingAccount,
                }));
                continue;
            };
            match t.side {
                Side::Sell => {
                    verdicts.push(self.fold_external_sell(t, &account, venue, now_ms));
                }
                Side::Buy => {
                    verdicts.push(self.fold_external_buy(t, &account, venue, now_ms));
                }
            }
        }
        if mutated && let Some(db) = self.position_db.as_ref() {
            db.save_recon_state(&self.recon_dedup);
        }
        verdicts
    }

    /// #175: the (account, token) → position resolution used by the SELL fold.
    /// Returns the ONE position the trade is proven to belong to, or the REASON
    /// it cannot be resolved. The reason is deliberately the small enum rather
    /// than a built `UnattributedFill`: a fill-shaped (168-byte) error variant
    /// is a `result_large_err` clippy failure, and the caller owns the fill's
    /// other fields anyway.
    fn resolve_external_target(
        &self,
        t: &crate::reconcile::VenueTrade,
        account: &AccountId,
    ) -> Result<(String, Decimal), crate::reconcile::UnattributedReason> {
        use crate::reconcile::UnattributedReason;

        let mut matches = self
            .positions
            .open_positions()
            .iter()
            .filter(|p| p.token_id == t.token_id && p.account_id == *account);
        let first = matches.next().map(|p| (p.id.clone(), p.shares));
        let second = matches.next();
        match (first, second) {
            (Some(found), None) => Ok(found),
            (Some(_), Some(_)) => Err(UnattributedReason::AmbiguousPosition),
            (None, _) => Err(UnattributedReason::UnknownPosition),
        }
    }

    /// #175: one attributed external SELL. Size is clamped to the matched
    /// position's inventory and the cash is priced on the CLAMPED size; a
    /// manual full close takes the same close ledger an engine fill does (F10).
    fn fold_external_sell(
        &mut self,
        t: &crate::reconcile::VenueTrade,
        account: &AccountId,
        venue: &str,
        now_ms: i64,
    ) -> crate::reconcile::FoldVerdict {
        use crate::reconcile::FoldVerdict;

        let (position_id, held) = match self.resolve_external_target(t, account) {
            Ok(target) => target,
            Err(reason) => {
                // The one place a buildable `UnattributedFill` is made from a
                // resolution failure: the caller knows venue and the named
                // account, which `resolve_external_target` deliberately does not
                // carry (see its doc comment).
                return FoldVerdict::Parked(crate::reconcile::UnattributedFill {
                    venue: venue.to_string(),
                    venue_order_id: t.venue_order_id.clone(),
                    trade_id: t.trade_id.clone(),
                    token_id: t.token_id.clone(),
                    account: Some(account.clone()),
                    side: t.side,
                    size: t.size,
                    price: t.price,
                    ts_ms: t.ts_ms,
                    reason,
                });
            }
        };
        // F2: clamp the size to attributable inventory and price the cash on
        // the CLAMPED size — truncating the size while keeping the full
        // notional would still book the counterparty's money.
        let size = t.size.min(held);
        if size <= Decimal::ZERO {
            // Nothing left to reduce: the venue sold inventory this book no
            // longer holds. That is not a fold (no cash may be attributed), and
            // it is not "the trade has no owner" either — the owner IS known,
            // the inventory is not. Parked keeps it visible either way.
            return FoldVerdict::Parked(crate::reconcile::UnattributedFill {
                venue: venue.to_string(),
                venue_order_id: t.venue_order_id.clone(),
                trade_id: t.trade_id.clone(),
                token_id: t.token_id.clone(),
                account: Some(account.clone()),
                side: t.side,
                size: t.size,
                price: t.price,
                ts_ms: t.ts_ms,
                reason: crate::reconcile::UnattributedReason::UnknownPosition,
            });
        }
        let notional = t.price * size;
        let model_fee_usd = if t.maker == Some(true) {
            Decimal::ZERO
        } else {
            (self.live_taker_fee_pct(t.price) / Decimal::ONE_HUNDRED) * notional
        };
        let receipt_fee_usd = t.venue_fee_usd.filter(|v| *v >= Decimal::ZERO).map(|vf| {
            if t.size > Decimal::ZERO && size < t.size {
                vf * (size / t.size)
            } else {
                vf
            }
        });
        let fee_usd = receipt_fee_usd.unwrap_or(model_fee_usd);
        // E28: a manual (external) close settles into the POSITION'S OWN book —
        // the proceeds belong to the account that paid for the shares. The
        // account here came from the venue row and was proven to own the
        // position above, so this settle cannot land in a sibling's book.
        if let Ok(l) = self.accounts.get_mut(account) {
            if let Some(vf) = receipt_fee_usd {
                l.settle_sell_fill_from_receipt(notional, vf, model_fee_usd);
            } else {
                l.settle_sell_fill(notional, fee_usd);
            }
        } else {
            tracing::error!(
                token = %t.token_id,
                account = %account.as_str(),
                "external sell for an unknown account dropped — proceeds not booked"
            );
            return FoldVerdict::Parked(crate::reconcile::UnattributedFill {
                venue: venue.to_string(),
                venue_order_id: t.venue_order_id.clone(),
                trade_id: t.trade_id.clone(),
                token_id: t.token_id.clone(),
                account: Some(account.clone()),
                side: t.side,
                size: t.size,
                price: t.price,
                ts_ms: t.ts_ms,
                reason: crate::reconcile::UnattributedReason::UnknownPosition,
            });
        }
        let role = if t.maker == Some(true) {
            crate::model::OrderRole::Maker
        } else {
            crate::model::OrderRole::Taker
        };
        let remaining = self
            .positions
            .apply_exit_fill(&position_id, size, t.price, fee_usd, role, Decimal::ZERO)
            .unwrap_or(Decimal::ZERO);
        if remaining == Decimal::ZERO {
            // F10: a manual full close must hit the SAME close ledger the
            // engine's own fills do — TradeDb, strategy PnL, win/loss and
            // the consecutive-loss breaker. `close()` removes the position
            // from the book, so re-reporting the same trade cannot close
            // it twice: that removal IS the idempotence guard.
            if let Some(closed) = self.positions.close(
                &position_id,
                t.price,
                ExitReason::Manual,
                t.maker == Some(true),
                now_ms,
                "venue",
            ) {
                self.persist_positions();
                self.on_position_closed(&closed, now_ms);
            }
            // Belt and braces: this path can close without the OME ever
            // issuing an order, and the pending-close reason must not
            // outlive the position it belonged to (issue #190) — the
            // reason is retired here even if no closed record came back.
            self.clear_exit_reason(&t.token_id);
        }
        self.persist_positions();
        tracing::info!(
            token = %t.token_id,
            account = %account.as_str(),
            position = %position_id,
            requested_size = %t.size,
            applied_size = %size,
            price = %t.price,
            remaining = %remaining,
            "external close reconciled (manual venue sell folded into the position book)"
        );
        FoldVerdict::Folded {
            position: position_id,
            account: account.clone(),
        }
    }

    /// #175: one attributed external BUY — a place-timeout order the venue
    /// really filled (#462), rebuilt through the ONE ledger+position+event path
    /// every other fill takes so the reconstructed position feeds exits and
    /// settlement exactly like an engine-placed one. The account comes from the
    /// venue row and is REQUIRED: the old hard-coded `default_account_id()` is
    /// what put a non-default account's fill into the default book.
    fn fold_external_buy(
        &mut self,
        t: &crate::reconcile::VenueTrade,
        account: &AccountId,
        venue: &str,
        now_ms: i64,
    ) -> crate::reconcile::FoldVerdict {
        use crate::reconcile::FoldVerdict;

        // A token no live market names has no inventable metadata
        // (strategy/condition/slot/direction). Parked, not silently skipped:
        // the shares and the cash behind them moved at the venue.
        let Some(market) = self.engine.as_ref().and_then(|e| {
            e.scanner()
                .markets()
                .iter()
                .find(|m| m.up_token_id == t.token_id || m.down_token_id == t.token_id)
        }) else {
            return FoldVerdict::Parked(crate::reconcile::UnattributedFill {
                venue: venue.to_string(),
                venue_order_id: t.venue_order_id.clone(),
                trade_id: t.trade_id.clone(),
                token_id: t.token_id.clone(),
                account: Some(account.clone()),
                side: t.side,
                size: t.size,
                price: t.price,
                ts_ms: t.ts_ms,
                reason: crate::reconcile::UnattributedReason::UnknownPosition,
            });
        };
        let direction = if market.up_token_id == t.token_id {
            "up"
        } else {
            "down"
        };
        let role = if t.maker == Some(true) {
            crate::model::OrderRole::Maker
        } else {
            crate::model::OrderRole::Taker
        };
        let d = crate::ome::FillDelta {
            order_id: format!("recon:{}", t.venue_order_id),
            token_id: t.token_id.clone(),
            account_id: account.clone(),
            side: Side::Buy,
            delta: t.size,
            price: t.price,
            cumulative: t.size,
            strategy: "reconciled".to_string(),
            asset: market.asset.clone(),
            direction: direction.to_string(),
            condition_id: market.condition_id.clone(),
            round_slot: market.round_slot,
            mode: crate::model::FillPolicy::Taker,
            role,
            venue_fee_usd: t.venue_fee_usd,
            limit_price: t.price,
            trade_id: t.trade_id.clone(),
        };
        tracing::warn!(
            token = %t.token_id,
            account = %account.as_str(),
            venue_order = %t.venue_order_id,
            size = %t.size,
            price = %t.price,
            "external BUY reconciled — position rebuilt in the trade's OWN account (a timed-out place the venue really filled, #462)"
        );
        self.apply_delta_effects(d, now_ms);
        FoldVerdict::Folded {
            position: String::new(),
            account: account.clone(),
        }
    }

    /// #175: surface parked external fills — unknown-owner money is a
    /// first-class state (L4), so every parked row becomes a `RiskAlert`, an
    /// audit row AND a row on `positions.unverified_exposure`.
    ///
    /// The report row is the durable-ish state an operator reads; the audit
    /// row is the file record; the alert is the page. Grouped by reason so a
    /// sweep with ten unattributed rows says so in one alert per reason
    /// instead of ten identical lines. A trade already parked is not re-parked
    /// nor re-alerted (the fold's watermark already stops the sweep from
    /// re-delivering it; the dedupe here covers a plugin that re-reports the
    /// same trade id with a newer `ts_ms`).
    pub(crate) fn report_parked_fills(
        &mut self,
        verdicts: &[crate::reconcile::FoldVerdict],
        now_ms: i64,
    ) {
        use crate::reconcile::{FoldVerdict, UnattributedReason};
        use std::collections::BTreeMap;

        let mut by_reason: BTreeMap<&'static str, Vec<&crate::reconcile::UnattributedFill>> =
            BTreeMap::new();
        let mut fresh: Vec<&crate::reconcile::UnattributedFill> = Vec::new();
        for v in verdicts {
            if let FoldVerdict::Parked(p) = v {
                // The report keeps a set: a duplicate trade id adds neither a
                // report row nor an alert (it is the same unknown money).
                if self.positions.park_unattributed_fill(p.clone()) {
                    by_reason.entry(p.reason.as_str()).or_default().push(p);
                    fresh.push(p);
                }
            }
        }
        if fresh.is_empty() {
            return;
        }
        for (reason, parked) in by_reason {
            let first = parked[0];
            let message = format!(
                "unattributed_fill reason={reason} count={} venue={} token={} account={} first_trade={} size={} price={} — parked on the unverified-exposure report, nothing booked",
                parked.len(),
                first.venue,
                first.token_id,
                first.account.as_ref().map(|a| a.as_str()).unwrap_or("-"),
                if first.trade_id.is_empty() {
                    "-"
                } else {
                    &first.trade_id
                },
                first.size,
                first.price,
            );
            tracing::error!(
                reason,
                count = parked.len(),
                venue = %first.venue,
                token = %first.token_id,
                "external fill could not be attributed — parked, nothing booked (#175)"
            );
            self.emit(Event::RiskAlert {
                code: match first.reason {
                    // Ambiguous/unknown position means the venue moved cash we
                    // cannot place: a money-truth fault, not a parsing gap.
                    UnattributedReason::AmbiguousPosition | UnattributedReason::UnknownPosition => {
                        CoreErrorCode::Internal
                    }
                    // Missing attribution is a plugin contract violation — the
                    // venue side failed to supply whose money this was.
                    UnattributedReason::MissingAccount => CoreErrorCode::Internal,
                },
                message,
            });
            self.persist_audit_value(serde_json::json!({
                "atMs": now_ms,
                "event": "unattributed_fill",
                "reason": reason,
                "count": parked.len(),
                "fills": parked
                    .iter()
                    .map(|p| serde_json::json!({
                        "venue": p.venue,
                        "venueOrderId": p.venue_order_id,
                        "tradeId": p.trade_id,
                        "tokenId": p.token_id,
                        "account": p.account.as_ref().map(|a| a.as_str()),
                        "side": p.side.as_str(),
                        "size": p.size.to_string(),
                        "price": p.price.to_string(),
                        "tsMs": p.ts_ms,
                    }))
                    .collect::<Vec<_>>(),
            }));
        }
    }

    /// Re-examine every order a place TIMEOUT left pending (#462, rewritten by
    /// #184).
    ///
    /// The old shape called `self.cancel(...)` here, on the assumption that
    /// "the venue never acked ⇒ the venue has no order". A POST timeout proves
    /// nothing of the sort: the venue may have accepted the order and the ack
    /// may simply be lost. `Cancel` also put the money back immediately, so a
    /// fill landing in the window became a ghost position paid for by cash the
    /// ledger had already re-spent.
    ///
    /// What this does now, per order: it NEVER invents a local verdict.
    ///
    /// - It counts the probe attempt on the order (`probe_attempts`, the
    ///   transport's `Found` / `Absent` / `Unknown` surface is what a real
    ///   probe would answer, but this sweep cannot issue one — see below).
    /// - It reads the ONE probe answer the snapshot actually carries: the
    ///   venue's own trade history. A trade on this token, from a venue order id
    ///   the core cannot name, is evidence the place DID land. That is reported
    ///   loudly and the order stays live with its money held.
    /// - Everything else is `Unknown`. The order stays live, keeps its
    ///   reservation and is reported as UNVERIFIED — never converted into a
    ///   cancellation. Resolving it needs a real probe or an operator.
    ///
    /// A probe that answers `Absent` WOULD be evidence (`PlaceNeverAccepted
    /// {Absent}` is a legal terminal proof, and the OME accepts it). This sweep
    /// has no probe transport, so it never claims that answer: the absence a
    /// venue snapshot shows for an order with NO venue id proves nothing,
    /// because the core never learned an id to look for.
    ///
    /// The reservation deliberately survives the whole window: holding cash for
    /// an order that might exist is the conservative, traceable error; reusing
    /// it while a real order may fill is how exposure doubles.
    pub(super) fn resolve_place_timeouts(&mut self, snap: &crate::reconcile::VenueSnapshot) {
        let candidates: Vec<(String, i64)> = self
            .ome
            .live_orders()
            .into_iter()
            // #12: `confirm_live` can mark an order Live before the venue
            // answers with a venue id; such an order has no place-verdict
            // source other than the place-timeout sweep, so it must be
            // examined here too.
            .filter(|o| o.venue_order_id.is_none() && o.status.is_live())
            .map(|o| (o.order_id.clone(), o.submitted_at_ms))
            .collect();
        for (id, submitted_at) in candidates {
            if snap.now_ms - submitted_at < PLACE_TIMEOUT_VERDICT_MS {
                continue;
            }
            let probes = match self.ome.note_probe_attempt(&id, snap.now_ms) {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!(order = %id, error = %e, "place-timeout probe stamp failed");
                    continue;
                }
            };
            // The venue's own trade history is the only probe answer this sweep
            // can actually read: a trade matching this order's token+side while
            // the order has no venue id is evidence the place DID reach the
            // venue. Everything else is an unanswered probe, and an unanswered
            // probe is reported — never converted into a cancellation.
            let venue_filled = snap.trades.iter().any(|t| {
                t.token_id
                    == self
                        .ome
                        .get(&id)
                        .map(|o| o.token_id.clone())
                        .unwrap_or_default()
                    && !t.venue_order_id.is_empty()
                    && self.core_id_for_venue(&t.venue_order_id).is_none()
            });
            if venue_filled {
                tracing::error!(
                    order = %id,
                    probes,
                    "place-timeout order: the venue traded a token this order targeted — \
                     the place DID reach the venue; keeping the order live and the reservation held (#184)"
                );
                self.emit(Event::RiskAlert {
                    code: blitzkrieg_market_api::CoreErrorCode::Internal,
                    message: format!(
                        "place-timeout order {id}: venue evidence says the place landed — \
                         reservation kept, do not treat it as cancelled (#184)"
                    ),
                });
                continue;
            }
            tracing::error!(
                order = %id,
                probes,
                waited_ms = snap.now_ms - submitted_at,
                "place-timeout order has NO venue evidence either way — UNVERIFIED, \
                 kept live with its reservation; reporting instead of cancelling (#184)"
            );
            self.emit(Event::RiskAlert {
                code: blitzkrieg_market_api::CoreErrorCode::Timeout,
                message: format!(
                    "order {id}: place timed out and no probe could prove the venue lacks it \
                     (probe {probes} = Unknown) — order stays UNVERIFIED and keeps its \
                     reservation; reconcile or an operator must resolve it (#184)"
                ),
            });
        }
    }
}
