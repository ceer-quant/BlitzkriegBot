//! Restore / persist + venue-binding methods on `Core`. Pure code motion from
//! `service.rs` (no logic edits).

use super::{CloseCredential, CloseCredentialLine};
use crate::contracts::store::StoreError;
use crate::jsonl;
#[cfg(test)]
use crate::model::AccountId;
use crate::model::{CoreError, CoreErrorCode, Side};
use crate::schema::Event;
use crate::service::Core;
use rust_decimal::Decimal;
use std::collections::VecDeque;

impl Core {
    /// Restore the OME from the durable order log (crash recovery). Call once at
    /// startup, BEFORE trading begins. Live orders are re-adopted (with their
    /// venue ids) so the startup sweep can reconcile them; terminal orders are
    /// dropped and the log compacted to just the restored set.
    ///
    /// Also restores the applied-fill idempotency table (issue #178) — without it,
    /// the venue's own re-delivery of an already-booked trade id books the fill a
    /// second time after every restart — and re-establishes the BUY reservations
    /// those restored orders still commit (issue #181), which a fresh Ledger would
    /// otherwise start without.
    pub fn restore_orders(&mut self) -> usize {
        self.restore_close_credentials();
        let applied = self.restore_applied();
        if applied.0 > 0 {
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::Internal,
                message: format!(
                    "restored {} applied-fill key(s) from {} after restart (duplicate venue \
                     trades stay idempotent)",
                    applied.0, applied.1
                ),
            });
        }
        let Some(db) = self.order_db.as_ref() else {
            return 0;
        };
        let loaded = db.load();
        if loaded.is_empty() {
            return 0;
        }
        let live: Vec<crate::model::TrackedOrder> =
            loaded.into_iter().filter(|o| o.status.is_live()).collect();
        let n = live.len();
        self.ome.restore(live.clone());
        // The restored orders keep their ORIGINAL ids and stay in the OME
        // registry, while a fresh process's id counter starts at 1. Without
        // this, the first new placements walk straight into the restored ids
        // and the dedup guard refuses the collision — production saw
        // `order already registered: dry_6` right after a restart that
        // recovered one live order. Same rule the position recovery already
        // applies (advance `next_id` past the restored ids).
        let mut max_restored: Option<u64> = None;
        for o in &live {
            if let Some((_, n)) = o.order_id.rsplit_once('_')
                && let Ok(v) = n.parse::<u64>()
            {
                max_restored = Some(max_restored.unwrap_or(0).max(v));
            }
        }
        if let Some(max_id) = max_restored
            && max_id + 1 > self.next_id
        {
            self.next_id = max_id + 1;
        }
        db.compact(&live);
        if n > 0 {
            // A re-adopted order still commits its unfilled notional. The local
            // reservation table is empty on a fresh process, so without this the
            // reserve gate would believe the whole balance is free and the next
            // entries would over-commit against cash the venue has already
            // spoken for (issue #181).
            let mut restored_notional = Decimal::ZERO;
            for o in &live {
                if o.side != Side::Buy {
                    continue;
                }
                let remaining = (o.size - o.filled_size).max(Decimal::ZERO);
                let notional = o.price * remaining;
                // E28: the reservation re-commits cash in the ORDER'S OWN book —
                // a restored order must never spend from another account.
                if let Ok(l) = self.accounts.get_mut(&o.account_id) {
                    l.sync_buy_reservation(&o.order_id, notional);
                }
                restored_notional += notional;
            }
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::Internal,
                message: format!(
                    "recovered {n} live order(s) from the order log after restart \
                     ({restored_notional} of BUY notional re-reserved)"
                ),
            });
        }
        n
    }

    /// #463: replay the close-credential journal — pushes whose key carries no
    /// later `consumed` tombstone re-enter the FIFO in file order, so a FAILED
    /// arriving after the restart still finds its credential. Called from
    /// [`Core::restore_orders`], NOT the constructor: recovery here follows the
    /// same explicit pattern as the order and position books, and a constructor
    /// that reads the journal would make every in-process `Core::new` (whose
    /// default config points at the process cwd's `data/orders/`) silently
    /// adopt credentials from unrelated tests sharing that directory.
    fn restore_close_credentials(&mut self) {
        let Some(path) = self.close_credential_log.clone() else {
            return;
        };
        let mut q: VecDeque<(String, CloseCredential)> = VecDeque::new();
        for line in jsonl::load::<CloseCredentialLine>(
            &path,
            "close-credential journal: skipped unparseable lines",
        ) {
            match line {
                CloseCredentialLine::Push { trade_id, cred } => {
                    q.push_back((trade_id, *cred));
                }
                CloseCredentialLine::Consumed { trade_id } => {
                    if let Some(i) = q.iter().position(|(tid, _)| *tid == trade_id) {
                        q.remove(i);
                    }
                }
            }
        }
        if !q.is_empty() {
            tracing::warn!(
                path = %path.display(),
                restored = q.len(),
                "close-credential journal replayed — FAILED rollbacks survive the restart"
            );
            self.close_credentials = q;
        }
    }

    /// Fold the persisted applied-fill journal into the OME. Returns
    /// `(keys restored, path)`.
    fn restore_applied(&mut self) -> (usize, String) {
        let Some(log) = self.applied_log.as_ref() else {
            return (0, String::new());
        };
        let records = log.load();
        if records.is_empty() {
            return (0, log.path().display().to_string());
        }
        self.ome.restore_applied(records);
        let n = self.ome.applied_len();
        // The file was every mutation ever made; it is now the live table.
        self.ome.take_applied_journal();
        log.compact(&self.ome.applied_snapshot());
        (n, log.path().display().to_string())
    }

    /// Append whatever the OME journalled since the last drain. Returns `false`
    /// (and latches `AppliedFillLog::write_failed`) when the disk append fails,
    /// so `apply_delta_effects` can refuse booking the fill fail-closed (#277).
    pub(super) fn persist_applied_journal(&mut self) -> bool {
        let records = self.ome.take_applied_journal();
        if records.is_empty() {
            return true;
        }
        if let Some(log) = self.applied_log.as_ref() {
            let ok = log.append(&records);
            if !ok {
                self.sync_persistence_fault_gates(blitzkrieg_market_api::net::now_ms());
            }
            return ok;
        }
        true
    }

    /// #277: structured durability fault status for one account.
    pub fn persistence_fault_view(&self, account_id: &str) -> crate::schema::PersistenceFaultView {
        let journal_write_failed = self
            .accounts
            .ledger_of(&crate::account::AccountId::from(account_id))
            .ok()
            .is_some_and(|l| l.journal_write_failed());
        let order_log_write_failed = self.order_db.as_ref().is_some_and(|db| db.write_failed());
        let applied_fill_log_write_failed = self
            .applied_log
            .as_ref()
            .is_some_and(|log| log.write_failed());
        crate::schema::PersistenceFaultView {
            active: journal_write_failed || order_log_write_failed || applied_fill_log_write_failed,
            journal_write_failed,
            order_log_write_failed,
            applied_fill_log_write_failed,
        }
    }

    /// #277: human-readable fault list for `account_gate_permits`, or `None`
    /// when all persistence carriers for `account_id` are healthy.
    pub(crate) fn persistence_fault_reason(&self, account_id: &str) -> Option<String> {
        let v = self.persistence_fault_view(account_id);
        if !v.active {
            return None;
        }
        let mut parts: Vec<&'static str> = Vec::new();
        if v.journal_write_failed {
            parts.push("ledger journal");
        }
        if v.order_log_write_failed {
            parts.push("order log");
        }
        if v.applied_fill_log_write_failed {
            parts.push("applied-fill idempotency log");
        }
        Some(parts.join(", "))
    }

    /// 禁止幽灵冻结：把任何持久化落盘故障（账本/订单/成交幂等日志写入失败）
    /// 同步升格为账户冻结门（`GateReason::PersistenceFault`），确保面板清晰展示
    /// 冻结状态，而非账户表面正常却静默拒单。
    pub(crate) fn sync_persistence_fault_gates(&mut self, now_ms: i64) {
        let ids: Vec<String> = self
            .accounts
            .account_list()
            .iter()
            .map(|a| a.id.as_str().to_string())
            .collect();
        for acct in ids {
            if let Some(fault) = self.persistence_fault_reason(&acct) {
                let _ = self.set_account_gate(
                    &acct,
                    format!("{fault} write failed"),
                    crate::service::GateReason::PersistenceFault,
                    None,
                    "persistence",
                    now_ms,
                    None,
                );
            }
        }
    }

    /// #277: process-wide durability fault summary for `engine.stats`.
    pub(crate) fn persistence_fault_stats_json(&self) -> serde_json::Value {
        let faulted_accounts: Vec<String> = self
            .accounts
            .account_list()
            .iter()
            .filter(|a| {
                self.accounts
                    .ledger_of(&a.id)
                    .ok()
                    .is_some_and(|l| l.journal_write_failed())
            })
            .map(|a| a.id.as_str().to_string())
            .collect();
        let journal_write_failed = !faulted_accounts.is_empty();
        let order_log_write_failed = self.order_db.as_ref().is_some_and(|db| db.write_failed());
        let applied_fill_log_write_failed = self
            .applied_log
            .as_ref()
            .is_some_and(|log| log.write_failed());
        serde_json::json!({
            "active": journal_write_failed || order_log_write_failed || applied_fill_log_write_failed,
            "journalWriteFailed": journal_write_failed,
            "orderLogWriteFailed": order_log_write_failed,
            "appliedFillLogWriteFailed": applied_fill_log_write_failed,
            "faultedAccounts": faulted_accounts,
        })
    }

    /// Enable the off-lock background persistence worker for live/dry server
    /// runs so `OrderDb::append` and `PositionDb::save` / `StoreApi::save_positions`
    /// never block `Core`'s mutex on disk `fsync` or SQLite transactions.
    pub fn enable_async_persistence(&mut self) {
        if self.async_persist.is_none() {
            let worker = std::sync::Arc::new(crate::async_persist::AsyncPersistWorker::spawn());
            // The intent audit, cash ledger journals, and daily-loss state all
            // ride the same off-lock persistence writer.
            self.intent_audit.set_writer(std::sync::Arc::clone(&worker));
            self.accounts
                .set_async_persist(std::sync::Arc::clone(&worker));
            self.positions
                .set_async_persist(std::sync::Arc::clone(&worker));
            self.async_persist = Some(worker);
        }
        if let Some(ledger) = self.intent_ledger.as_mut() {
            ledger.enable_async_writes();
        }
    }

    /// Write the intent audit's pending repeat summary line, if any, so a
    /// shutdown does not lose a folded run. Call before
    /// [`Core::flush_persistence`], which drains the write.
    pub fn flush_intent_audit(&mut self) {
        self.intent_audit.flush_fold();
    }

    /// Block until all queued background persistence writes have landed on disk.
    pub fn flush_persistence(&self) {
        if let Some(worker) = self.async_persist.as_ref() {
            worker.flush();
        }
        if let Some(ledger) = self.intent_ledger.as_ref() {
            ledger.flush();
        }
    }

    /// Persist one order's current snapshot. When the background persistence
    /// worker is enabled, enqueue without blocking the `Core` lock on disk I/O.
    pub(super) fn persist_order(&self, id: &str) -> Result<(), CoreError> {
        if let (Some(db), Some(o)) = (self.order_db.as_ref(), self.ome.get(id)) {
            if let Some(worker) = self.async_persist.as_ref() {
                worker.enqueue_order(std::sync::Arc::clone(db), o.clone());
            } else {
                db.append(o);
            }
        }
        Ok(())
    }

    /// Restore the OPEN position book from durable storage (crash recovery). Call
    /// once at startup, BEFORE trading begins. Without this a restart forgets
    /// every open position: it is no longer valued or exit-managed, so the trade
    /// drifts to expiry unmanaged. Mirrors `restore_orders`.
    pub fn restore_positions(&mut self) -> Result<usize, StoreError> {
        let Some(db) = self.position_db.as_ref() else {
            return Ok(0);
        };
        // The watermark outlives the position set: a flat book must still
        // remember which external fills were already accounted for.
        self.recon_watermark_ms = db.load_watermark();
        let loaded = db.load();
        // issue #942: the counter also clears the closed-trade history's own
        // max tail — the open log goes flat while the history keeps every
        // id ever issued, so the history is the surviving full memory.
        //
        // An unreadable trade ledger must NOT read as "no history": that would
        // reset the id counter to 1 and re-issue ids that already belong to
        // closed trades (a duplicate identity in the book). Fail-closed: a boot
        // that cannot read the closed-trade id tail does not restore positions
        // and does not reset the counter, so the operator must reconcile before
        // new ids are issued.
        let history_max = match self.trade_log.as_ref() {
            Some(log) => {
                use crate::contracts::trades::TradeRead;
                log.max_trade_id_tail()?
            }
            None => None,
        };
        if loaded.is_empty() && history_max.unwrap_or(0) == 0 {
            return Ok(0);
        }
        let n = loaded.len();
        self.positions.restore_open(loaded, history_max);
        if n > 0 {
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::Internal,
                message: format!(
                    "recovered {n} open position(s) from the position log after restart"
                ),
            });
        }
        // A settlement whose close never landed is a position that looks open but
        // is already paid: finish it before anything trades (issue #175).
        self.recover_settlements();
        Ok(n)
    }

    /// #987 / P0-4: the unverified exposure report — backed by SQLite
    /// `trades` when a durable trade log is configured (so restarts and the
    /// 5,000-row in-memory cap never erase unverified exposure), falling back
    /// to the in-memory `PositionManager` closed book only when no store is
    /// wired (backtester / in-memory tests). Parked unattributed venue fills
    /// always ride along from `PositionManager`.
    pub fn unverified_exposure_report(&self) -> crate::position::UnverifiedExposureReport {
        use crate::contracts::trades::{TradeRead, TradeScope};
        let mut mem = self.positions.unverified_exposure_report();
        let Some(log) = self.trade_log.as_ref() else {
            return mem;
        };
        match log.load_trades(TradeScope::AllAccounts, 0, std::num::NonZeroU32::MAX) {
            Ok(all_rows) => {
                let total_closed_cost: Decimal = all_rows.iter().map(|r| r.cost_usd).sum();
                let mut entries: Vec<crate::position::UnverifiedExposureEntry> = Vec::new();
                let mut total_fallback_cost = Decimal::ZERO;
                for r in all_rows {
                    if r.source != "fallback" && r.source != "reconciled" {
                        continue;
                    }
                    total_fallback_cost += r.cost_usd;
                    entries.push(crate::position::UnverifiedExposureEntry {
                        position_id: r.id,
                        condition_id: r.condition_id,
                        token_id: r.token_id,
                        account_id: r.account_id,
                        strategy: r.strategy,
                        shares: r.shares,
                        cost_usd: r.cost_usd,
                        fallback_price: r.exit_price,
                        original_fallback_price: r.original_fallback_price,
                        net_pnl_usd: r.net_pnl_usd,
                        source: r.source,
                        exited_at_ms: r.exit_time,
                        percentage_of_total_cost: if total_closed_cost > Decimal::ZERO {
                            (r.cost_usd / total_closed_cost) * Decimal::ONE_HUNDRED
                        } else {
                            Decimal::ZERO
                        },
                    });
                }
                entries.sort_by_key(|b| std::cmp::Reverse(b.cost_usd));
                let total_positions = entries.len();
                let total_shares = entries.iter().map(|e| e.shares).sum();
                let total_percentage_of_closed_cost = if total_closed_cost > Decimal::ZERO {
                    (total_fallback_cost / total_closed_cost) * Decimal::ONE_HUNDRED
                } else {
                    Decimal::ZERO
                };
                mem.entries = entries;
                mem.total_positions = total_positions;
                mem.total_shares = total_shares;
                mem.total_cost_usd = total_fallback_cost;
                mem.total_percentage_of_closed_cost = total_percentage_of_closed_cost;
                mem
            }
            Err(e) => {
                tracing::error!(
                    error = ?e,
                    "unverified_exposure_report could not read SQLite trades — falling back to in-memory closed book"
                );
                mem
            }
        }
    }

    /// Test-only: rebind an account's venue. Market host/set tests keep
    /// `default` unbound so they are not affected by issue #1127's production
    /// binding (default -> polymarket); that business behaviour is exercised
    /// by account/mod.rs tests instead.
    #[cfg(test)]
    pub fn set_account_venue_for_test(&mut self, id: &AccountId, venue: &str) {
        let _ = self.accounts.set_venue(id, venue, 0);
    }

    /// #987, issue 991: reconcile backfill — mark fallback-closed positions on
    /// `condition_id` `source == "reconciled"` when venue cash truth arrives,
    /// keeping the fallback exit price (issue 991: a price that was estimated
    /// is never re-labeled `venue`). Updates BOTH the in-memory closed list
    /// and the durable SQLite `trades` table so the marker survives restarts.
    /// Returns the number of rows marked.
    pub fn backfill_fallback_to_venue(&mut self, condition_id: &str) -> usize {
        let mem = self.positions.backfill_fallback_to_venue(condition_id);
        let db = self
            .trade_log
            .as_ref()
            .map(|log| {
                match log.mark_fallback_reconciled_by_condition(
                    condition_id,
                    blitzkrieg_market_api::net::now_ms(),
                ) {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::warn!(
                            condition_id,
                            error = ?e,
                            "fallback->reconciled SQLite backfill failed"
                        );
                        0
                    }
                }
            })
            .unwrap_or(0);
        mem.max(db)
    }

    /// Persist the current OPEN position set (best effort). Positions are few and
    /// short-lived, so the whole set is rewritten on every change rather than
    /// appended (a close needs no tombstone).
    ///
    /// The byte-identical JSONL write stays (`position_db` owns the crash-recovery
    /// format); the same set is additionally mirrored through `Core.store` so the
    /// StoreApi carrier lands it too (issue #77). The store outcome is logged
    /// honestly — refused or failed is a log line, never a silent success — and it
    /// never aborts the round: the in-memory book stays the source of truth either
    /// way.
    pub(super) fn persist_positions(&self) {
        let positions = self.positions.open_positions();
        if let Some(worker) = self.async_persist.as_ref() {
            // The background writer owns the save, so its verdict cannot come
            // back on this call. It shares the failure streak: a degraded
            // store is raised here, on the next persist, with the same
            // message prefix the inline path uses — never swallowed.
            let streak = self
                .persist_positions_failures
                .load(std::sync::atomic::Ordering::Acquire);
            if streak >= 2 {
                self.emit_risk_alert(
                    CoreErrorCode::Internal,
                    format!(
                        "persist_positions_failed_repeatedly: StoreApi::save_positions failed \
                         {streak} times in a row (background writer) — disk/SQLite persistence degraded"
                    ),
                );
            }
            worker.enqueue_positions(
                self.position_db.clone(),
                self.store.clone(),
                positions.to_vec(),
                std::sync::Arc::clone(&self.persist_positions_failures),
            );
            return;
        }
        if let Some((_streak, msg)) = crate::async_persist::write_positions_sync(
            self.position_db.as_deref(),
            self.store.as_deref(),
            positions,
            &self.persist_positions_failures,
        ) {
            self.emit_risk_alert(CoreErrorCode::Internal, msg);
        }
    }
}

#[cfg(test)]
mod async_persist_tests {
    use crate::model::CoreErrorCode;
    use crate::schema::Event;
    use crate::service::{Core, CoreConfig};
    use tokio::sync::mpsc;

    fn risk_alerts(rx: &mut mpsc::UnboundedReceiver<Event>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::RiskAlert { code, message } = ev {
                assert_eq!(code, CoreErrorCode::Internal);
                out.push(message);
            }
        }
        out
    }

    #[test]
    fn a_degraded_store_is_alerted_with_the_background_writer_on() {
        let mut c = Core::new(CoreConfig::default());
        c.enable_async_persistence();
        let (tx, mut rx) = mpsc::unbounded_channel();
        c.set_event_sink(tx);

        // Healthy streak: nothing to say.
        c.persist_positions();
        c.flush_persistence();
        assert!(risk_alerts(&mut rx).is_empty());

        // The writer recorded two failed saves in a row.
        c.persist_positions_failures
            .store(2, std::sync::atomic::Ordering::Release);
        c.persist_positions();
        c.flush_persistence();
        let alerts = risk_alerts(&mut rx);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert!(alerts[0].starts_with("persist_positions_failed_repeatedly"));
    }

    /// P0-4: `Core::unverified_exposure_report` reads durable SQLite `trades`
    /// across restarts (empty in-memory `PositionManager::closed`) and retains
    /// both `fallback` and `reconciled` rows.
    #[test]
    fn unverified_exposure_report_survives_restart_via_sqlite() {
        use crate::model::{ExitReason, OrderRole, SignalDirection};
        use crate::position::ClosedPosition;
        use rust_decimal::Decimal;
        use rust_decimal_macros::dec;

        let dir = std::env::temp_dir().join(format!(
            "bk-r1-unverified-{}-{}",
            std::process::id(),
            blitzkrieg_market_api::net::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("store.sqlite");
        let mk_cfg = || CoreConfig {
            db_path: Some(db_path.clone()),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        };

        // Session 1: persist one fallback close + one venue close, then mark reconciled.
        {
            let mut c = Core::new(mk_cfg());
            let mk_closed = |id: &str, exit_ms: i64, source: &str| ClosedPosition {
                id: id.into(),
                strategy: "spread_arb".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Up,
                token_id: "tok".into(),
                condition_id: "cond-r1".into(),
                entry_price: dec!(0.40),
                exit_price: dec!(0),
                shares: dec!(10),
                cost_usd: dec!(4),
                was_maker_entry: true,
                was_maker_exit: true,
                entry_fee_pct: Decimal::ZERO,
                exit_fee_pct: Decimal::ZERO,
                maker_rebate_usd: Decimal::ZERO,
                pnl_usd: dec!(-4),
                pnl_pct: dec!(-100),
                net_pnl_usd: dec!(-4),
                net_pnl_pct: dec!(-100),
                high_pnl_pct: Decimal::ZERO,
                low_pnl_pct: dec!(-100),
                hold_time_sec: 10,
                exit_reason: ExitReason::UnverifiableExpiry,
                entered_at_ms: exit_ms - 10_000,
                exited_at_ms: exit_ms,
                entry_role: OrderRole::Maker,
                exit_role: OrderRole::Maker,
                dust_shares: dec!(10),
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                source: source.into(),
                original_fallback_price: (source == "fallback").then_some(dec!(0)),
                price_source: if source == "fallback" {
                    "unobserved".into()
                } else {
                    String::new()
                },
            };
            let fb = mk_closed("hft-1", 10_000, "fallback");
            let vn = mk_closed("hft-2", 20_000, "venue");
            c.on_position_closed(&fb, 10_000);
            c.on_position_closed(&vn, 20_000);
            assert_eq!(c.backfill_fallback_to_venue("cond-r1"), 1);
        }

        // Session 2 (fresh Core = restart, in-memory PositionManager::closed is empty):
        let restarted = Core::new(mk_cfg());
        assert!(restarted.positions.closed_positions().is_empty());
        let report = restarted.unverified_exposure_report();
        assert_eq!(report.total_positions, 1);
        assert_eq!(report.entries[0].position_id, "hft-1");
        assert_eq!(report.entries[0].source, "reconciled");
        assert_eq!(report.total_cost_usd, dec!(4));
        assert_eq!(report.total_percentage_of_closed_cost, dec!(50));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
