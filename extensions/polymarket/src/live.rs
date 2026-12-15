//! Live bridge — connects a market plugin's `OrderExecutor` to the host.
//!
//! Runs only in live mode. It submits locally-accepted orders, drains the venue's
//! user-WS events into the host, and runs the periodic REST reconciliation sweep.
//! Everything goes through the `MarketHost` seam, so this module needs no core
//! types and lives entirely inside the Polymarket extension.
//!
//! If credentials are absent it stays inert, so a live binary without keys still
//! serves the socket.

use crate::cancel_guard::{CANCEL_LATENCY_WARN_MS, CancelIsolationGate, CancelLatencyTracker};
use crate::redeem::{self, RedeemConfig, RedeemOutcome};
use crate::venue::{VenueEvent, spawn_from_env};
use alloy::primitives::Address;
use blitzkrieg_bk_contract::net::now_ms;
use blitzkrieg_bk_contract::{
    CoreError, CoreErrorCode, MarketHost, ReconcileSnapshot, RedemptionFailure, RedemptionRequest,
};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Minimum spacing between failure-triggered capability probes, so a
/// persistently broken venue cannot turn the probe itself into a storm.
const PROBE_COOLDOWN_MS: i64 = 60_000;

/// Consecutive reconciliation sweeps that may fail before the bridge reports
/// the sweep channel itself as broken: the host freezes trading on it (E31-b).
const SWEEP_FAILURE_FREEZE: u32 = 3;

/// Redemptions and merges signed and broadcast at once. Each on-chain call
/// consumes the wallet's EOA nonce (and, for 1-of-1 Gnosis Safe proxies, the
/// Safe's on-chain `nonce()`). Strictly serializing (`1`) guarantees two
/// spawned tasks can never race the same nonce on Polygon.
const REDEEM_MAX_IN_FLIGHT: usize = 1;

/// Spawn the live bridge if credentials are present. `markets` only gates the
/// spawn (live with no markets = REST-only reconciliation); the user-WS
/// subscribes to the account-wide user stream so fills for later rounds are
/// never missed.
pub async fn spawn_if_configured(
    host: Arc<dyn MarketHost>,
    markets: Vec<String>,
) -> anyhow::Result<Option<tokio::task::JoinHandle<()>>> {
    if std::env::var("POLYMARKET_PRIVATE_KEY").is_err()
        || std::env::var("POLYMARKET_FUNDER_ADDRESS").is_err()
    {
        eprintln!(
            "polymarket-extension: live mode but POLYMARKET_* credentials absent — venue bridge disabled"
        );
        return Ok(None);
    }

    let (evt_tx, mut evt_rx) = mpsc::channel::<VenueEvent>(256);
    let venue = Arc::new(spawn_from_env(markets, evt_tx).await?);
    let (signer, funder) = (venue.signer.clone(), venue.funder.clone());

    // Redemption config, read once: a settled claim is redeemed on-chain by the
    // bridge itself when an endpoint is available, and reported as MANUAL
    // (loudly, and only once per claim) when it is not — never left silently
    // un-redeemed while the ledger waits for cash.
    let redeem_cfg = match (Address::from_str(&signer), Address::from_str(&funder)) {
        (Ok(s), Ok(h)) => RedeemConfig::from_env(s, h),
        (s, h) => Err(RedemptionFailure {
            message: format!("signer/funder address unreadable: {s:?} / {h:?}"),
            manual: true,
        }),
    };
    match &redeem_cfg {
        // Never echo the endpoint: it is operator config and may carry a key.
        Ok(c) => eprintln!(
            "polymarket-extension: on-chain redemption enabled (endpoint set, holder {})",
            c.holder
        ),
        Err(f) => eprintln!(
            "polymarket-extension: on-chain redemption NOT configured ({}); settled claims will \
             be reported as requiring manual redemption",
            f.message
        ),
    }

    // Seed the ledger from the venue so the reserve gate reflects real cash.
    match venue.balance().await {
        Ok(b) => {
            host.seed_balance("polymarket", b).await;
            eprintln!(
                "polymarket-extension: live bridge ready signer={signer} funder={funder} balance={b}"
            );
        }
        Err(e) => eprintln!("polymarket-extension: live balance fetch failed: {e}"),
    }

    // Startup capability self-check: if the venue paths trading needs are
    // broken (bad credentials, geoblock, venue down) the host freezes trading
    // BEFORE any order can go out — the same freeze an in-run probe triggers.
    match venue.self_check().await {
        Ok(report) => {
            if !report.ok {
                eprintln!("polymarket-extension: startup self-check FAILED");
            }
            host.on_self_check("polymarket", report).await;
        }
        Err(e) => eprintln!("polymarket-extension: startup self-check failed to run: {e}"),
    }

    // Startup orphan sweep: any order the venue still holds that the core does
    // NOT know about is an orphan (left by a crash or a previous process). Cancel
    // it before trading resumes so the bot can never walk away from a resting
    // order it does not track. Runs exactly once, at start.
    match venue.snapshot().await {
        Ok((venue_open, _trades)) => {
            let known: std::collections::HashSet<String> =
                host.known_venue_order_ids().await.into_iter().collect();
            let orphans: Vec<String> = venue_open
                .into_iter()
                .filter(|id| !known.contains(id))
                .collect();
            let mut cancelled = 0usize;
            if orphans.len() >= 2 {
                match venue.cancel_batch(orphans.clone()).await {
                    Ok(()) => {
                        for id in &orphans {
                            cancelled += 1;
                            host.note_orphan_cancelled(id).await;
                            eprintln!("polymarket-extension: batch-cancelled orphan order {id}");
                        }
                    }
                    Err(batch_err) => {
                        eprintln!(
                            "polymarket-extension: batch orphan cancel failed ({batch_err}), falling back to per-order cancel"
                        );
                        for id in orphans {
                            match venue.cancel(id.clone()).await {
                                Ok(()) => {
                                    cancelled += 1;
                                    host.note_orphan_cancelled(&id).await;
                                    eprintln!("polymarket-extension: cancelled orphan order {id}");
                                }
                                Err(e) => {
                                    eprintln!(
                                        "polymarket-extension: failed to cancel orphan {id}: {e}"
                                    );
                                    host.report_error(CoreError::new(
                                        CoreErrorCode::VenueError,
                                        format!("orphan cancel failed for {id}: {e}"),
                                    ))
                                    .await;
                                }
                            }
                        }
                    }
                }
            } else {
                for id in orphans {
                    match venue.cancel(id.clone()).await {
                        Ok(()) => {
                            cancelled += 1;
                            host.note_orphan_cancelled(&id).await;
                            eprintln!("polymarket-extension: cancelled orphan order {id}");
                        }
                        Err(e) => {
                            eprintln!("polymarket-extension: failed to cancel orphan {id}: {e}");
                            host.report_error(CoreError::new(
                                CoreErrorCode::VenueError,
                                format!("orphan cancel failed for {id}: {e}"),
                            ))
                            .await;
                        }
                    }
                }
            }
            if cancelled > 0 {
                eprintln!(
                    "polymarket-extension: startup sweep cancelled {cancelled} orphan order(s)"
                );
            }
        }
        Err(e) => eprintln!(
            "polymarket-extension: startup orphan sweep skipped (snapshot failed: {e}; raw={:?})",
            e.raw
        ),
    }

    let recent_placements: Arc<std::sync::Mutex<Vec<(String, i64)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    // Decouple periodic REST reconciliation, settlements, redemptions, and merges
    // onto a dedicated background task so order egress never stalls behind slow GETs.
    tokio::spawn(polymarket_reconcile_loop(
        Arc::clone(&host),
        Arc::clone(&venue),
        Arc::clone(&recent_placements),
        redeem_cfg,
    ));

    // Coalescing background balance sync: fills notify this task instead of
    // blocking user-WS ingestion behind slow REST queries.
    let balance_sync_notify = Arc::new(tokio::sync::Notify::new());
    tokio::spawn({
        let host = Arc::clone(&host);
        let venue = Arc::clone(&venue);
        let notify = Arc::clone(&balance_sync_notify);
        async move {
            loop {
                notify.notified().await;
                sync_venue_balance(&host, &venue).await;
            }
        }
    });

    // Venue events (fills, order live/cancelled) get their own task: a fill is
    // applied the moment the user stream delivers it instead of waiting for an
    // in-flight `venue.place().await` on the egress loop. A fill that beats its
    // order's acceptance is held by the OME's unknown-order buffer.
    tokio::spawn({
        let host = Arc::clone(&host);
        let notify = Arc::clone(&balance_sync_notify);
        async move {
            while let Some(ev) = evt_rx.recv().await {
                dispatch_venue_event(&host, &notify, ev).await;
            }
        }
    });

    let handle = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut place_failures: u32 = 0;
        let mut next_probe_ok_ms: i64 = 0;
        let mut rate_limit_until_ms: i64 = 0;
        let mut cancel_gate = CancelIsolationGate::default();
        let mut cancel_latency = CancelLatencyTracker::default();

        loop {
            if let Some(wake) = host.wait_order_activity_for("polymarket") {
                tokio::select! {
                    _ = wake => {}
                    _ = tick.tick() => {}
                }
            } else {
                tick.tick().await;
            }

            cancel_gate.begin_tick(now_ms());

            // 1) Cancels always run immediately (never throttled by 429 entry backoff).
            //    When 2+ cancels arrive together (e.g. SpotPanic / QuoteFade flush),
            //    issue one atomic batch `DELETE /orders` in a single HTTP RTT, falling
            //    back to concurrent per-order cancels if the batch rejects.
            let mut cancel_strikes = 0u32;
            let cancel_ids = host.take_pending_cancels("polymarket").await;
            if !cancel_ids.is_empty() {
                let cancel_started = Instant::now();
                let cancel_count = cancel_ids.len();
                if cancel_count == 1 {
                    let id = cancel_ids.into_iter().next().unwrap_or_default();
                    match venue.cancel(id.clone()).await {
                        Ok(()) => {
                            cancel_gate.record_cancel_ok(&id);
                            host.note_orphan_cancelled(&id).await;
                        }
                        Err(e) => {
                            cancel_strikes += 1;
                            cancel_gate.record_cancel_failed(&id, now_ms());
                            eprintln!("polymarket-extension: venue cancel failed for {id}: {e}");
                            host.report_error(e).await;
                        }
                    }
                } else {
                    match venue.cancel_batch(cancel_ids.clone()).await {
                        Ok(()) => {
                            for id in &cancel_ids {
                                cancel_gate.record_cancel_ok(id);
                                host.note_orphan_cancelled(id).await;
                            }
                        }
                        Err(batch_err) => {
                            eprintln!(
                                "polymarket-extension: batch cancel of {cancel_count} orders failed ({batch_err}), falling back to concurrent single cancels"
                            );
                            let mut cancel_set = tokio::task::JoinSet::new();
                            for id in cancel_ids {
                                let venue = Arc::clone(&venue);
                                cancel_set.spawn(async move {
                                    let res = venue.cancel(id.clone()).await;
                                    (id, res)
                                });
                            }
                            while let Some(joined) = cancel_set.join_next().await {
                                match joined {
                                    Ok((id, Ok(()))) => {
                                        cancel_gate.record_cancel_ok(&id);
                                        host.note_orphan_cancelled(&id).await;
                                    }
                                    Ok((id, Err(e))) => {
                                        cancel_strikes += 1;
                                        cancel_gate.record_cancel_failed(&id, now_ms());
                                        eprintln!(
                                            "polymarket-extension: venue cancel failed for {id}: {e}"
                                        );
                                        host.report_error(e).await;
                                    }
                                    Err(e) => {
                                        cancel_strikes += 1;
                                        cancel_gate.record_cancel_failed("", now_ms());
                                        eprintln!(
                                            "polymarket-extension: cancel task join error: {e}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                let elapsed_ms = cancel_started.elapsed().as_millis() as u64;
                cancel_latency.record(elapsed_ms);
                let p95 = cancel_latency.p95_ms();
                if elapsed_ms >= CANCEL_LATENCY_WARN_MS || p95 >= CANCEL_LATENCY_WARN_MS {
                    eprintln!(
                        "polymarket-extension: cancel latency high count={cancel_count} rtt_ms={elapsed_ms} p50_ms={} p95_ms={p95}",
                        cancel_latency.p50_ms()
                    );
                }
            }

            // 1b) Submit locally-accepted orders (non-blocking 429 cooldown).
            //     Failed cancels on known tokens isolate ONLY those tokens instead
            //     of freezing sibling markets across the entire tick.
            let place_now = now_ms();
            if !cancel_gate.is_globally_held() && place_now >= rate_limit_until_ms {
                let pending = host.take_pending_orders("polymarket").await;
                let mut allowed = Vec::with_capacity(pending.len());
                for order in pending {
                    if cancel_gate.is_token_blocked(&order.token_id, place_now) {
                        let err = CoreError::new(
                            CoreErrorCode::VenueError,
                            format!(
                                "per-token cancel isolation active for token {} — holding replacement order",
                                order.token_id
                            ),
                        );
                        host.on_order_rejected(&order.core_order_id, Some(err))
                            .await;
                    } else {
                        allowed.push(order);
                    }
                }
                let mut outcomes = Vec::with_capacity(allowed.len());
                if allowed.len() <= 1 {
                    for order in allowed {
                        let core_order_id = order.core_order_id.clone();
                        let token_id = order.token_id.clone();
                        let res = venue.place(order).await;
                        outcomes.push((core_order_id, token_id, res));
                    }
                } else {
                    let mut place_set = tokio::task::JoinSet::new();
                    for order in allowed {
                        let venue = Arc::clone(&venue);
                        let core_order_id = order.core_order_id.clone();
                        let token_id = order.token_id.clone();
                        place_set.spawn(async move {
                            let res = venue.place(order).await;
                            (core_order_id, token_id, res)
                        });
                    }
                    while let Some(joined) = place_set.join_next().await {
                        match joined {
                            Ok(triple) => outcomes.push(triple),
                            Err(e) => {
                                eprintln!("polymarket-extension: place task join error: {e}");
                            }
                        }
                    }
                }

                for (core_order_id, token_id, res) in outcomes {
                    match res {
                        Ok(p) => {
                            place_failures = 0;
                            cancel_gate.register_placed(&p.venue_order_id, &token_id);
                            if let Ok(mut guard) = recent_placements.lock() {
                                guard.push((p.venue_order_id.clone(), now_ms()));
                            }
                            host.on_order_accepted(&core_order_id, &p.venue_order_id)
                                .await
                        }
                        Err(e) if e.code == CoreErrorCode::Timeout => {
                            place_failures = place_failures.saturating_add(1);
                            host.on_place_timeout(&core_order_id).await;
                            host.report_error(e).await;
                        }
                        Err(e) if e.code == CoreErrorCode::RateLimited => {
                            host.on_order_rejected(&core_order_id, Some(e.clone()))
                                .await;
                            host.report_error(e).await;
                            rate_limit_until_ms = now_ms() + 250;
                        }
                        Err(e) => {
                            place_failures = place_failures.saturating_add(1);
                            host.on_order_rejected(&core_order_id, Some(e.clone()))
                                .await;
                            host.report_error(e).await;
                            if place_failures >= 3 && now_ms() >= next_probe_ok_ms {
                                next_probe_ok_ms = now_ms() + PROBE_COOLDOWN_MS;
                                match venue.self_check().await {
                                    Ok(report) => host.on_self_check("polymarket", report).await,
                                    Err(e) => host.report_error(e).await,
                                }
                            }
                        }
                    }
                }
            } else if cancel_gate.is_globally_held() {
                eprintln!(
                    "polymarket-extension: {cancel_strikes} untracked venue cancel(s) failed — order placement held globally this tick"
                );
            }
        }
    });

    Ok(Some(handle))
}

async fn sync_venue_balance(host: &Arc<dyn MarketHost>, venue: &Arc<crate::venue::LiveVenue>) {
    match venue.balance().await {
        Ok(free) => host.venue_free_balance("polymarket", free).await,
        Err(e) => host.report_error(e).await,
    }
}

async fn dispatch_venue_event(
    host: &Arc<dyn MarketHost>,
    balance_sync_notify: &Arc<tokio::sync::Notify>,
    ev: VenueEvent,
) {
    match ev {
        VenueEvent::Fill(fill) => {
            host.on_fill(fill).await;
            // Coalesce balance sync onto a background task so rapid fills never
            // stall user-WS ingestion behind slow REST queries.
            balance_sync_notify.notify_one();
        }
        VenueEvent::OrderLive { venue_order_id } => host.on_order_live(&venue_order_id).await,
        VenueEvent::OrderCancelled { venue_order_id } => {
            host.on_order_cancelled(&venue_order_id).await
        }
        VenueEvent::ReconcileReport(_) => {}
        VenueEvent::Fatal(msg) => {
            eprintln!("polymarket-extension: venue fatal: {msg}");
            host.report_error(CoreError::new(CoreErrorCode::VenueError, msg))
                .await;
        }
    }
}

async fn polymarket_reconcile_loop(
    host: Arc<dyn MarketHost>,
    venue: Arc<crate::venue::LiveVenue>,
    recent_placements: Arc<std::sync::Mutex<Vec<(String, i64)>>>,
    redeem_cfg: Result<RedeemConfig, RedemptionFailure>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut since_reconcile = 0u32;
    let mut sweep_failures: u32 = 0;
    let mut redeems: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let mut redeem_queue: std::collections::VecDeque<RedemptionRequest> =
        std::collections::VecDeque::new();
    let mut merge_queue: std::collections::VecDeque<blitzkrieg_bk_contract::MergeRequest> =
        std::collections::VecDeque::new();

    loop {
        tick.tick().await;

        let mut sync_balance_now = false;
        let queries = host.take_settlement_queries().await;
        if !queries.is_empty() {
            match venue.resolutions(queries).await {
                Ok(resolutions) => {
                    if !resolutions.is_empty() {
                        sync_balance_now = true;
                    }
                    for resolution in resolutions {
                        host.on_market_resolution(resolution).await;
                    }
                }
                Err(e) => eprintln!(
                    "polymarket-extension: settlement query failed: {e} (raw={:?})",
                    e.raw
                ),
            }
        }

        while redeems.len() < REDEEM_MAX_IN_FLIGHT && redeem_queue.is_empty() {
            let due = host.take_pending_redemptions().await;
            if due.is_empty() {
                break;
            }
            redeem_queue.extend(due);
        }
        while redeems.len() < REDEEM_MAX_IN_FLIGHT {
            let Some(request) = redeem_queue.pop_front() else {
                break;
            };
            let host = Arc::clone(&host);
            let redeem_cfg = redeem_cfg.clone();
            redeems.spawn(async move {
                let outcome = match &redeem_cfg {
                    Ok(config) => redeem::redeem_claim(config, &request).await,
                    Err(failure) => RedeemOutcome::Failed {
                        message: failure.message.clone(),
                        manual: failure.manual,
                    },
                };
                let result = redeem::to_result(&request, outcome, now_ms());
                host.on_redemption_result(result).await;
            });
        }
        while redeems.try_join_next().is_some() {
            sync_balance_now = true;
        }

        while redeems.len() < REDEEM_MAX_IN_FLIGHT && merge_queue.is_empty() {
            let due = host.take_pending_merges().await;
            if due.is_empty() {
                break;
            }
            merge_queue.extend(due);
        }
        while redeems.len() < REDEEM_MAX_IN_FLIGHT {
            let Some(request) = merge_queue.pop_front() else {
                break;
            };
            let host = Arc::clone(&host);
            let redeem_cfg = redeem_cfg.clone();
            redeems.spawn(async move {
                let result = match &redeem_cfg {
                    Ok(config) => match redeem::merge_pairs(config, &request).await {
                        Ok(receipt) => blitzkrieg_bk_contract::MergeResult::success(
                            &request,
                            &receipt.tx_hash,
                            receipt.block_number,
                            now_ms(),
                        ),
                        Err(failure) => blitzkrieg_bk_contract::MergeResult::failure(
                            &request,
                            &failure.message,
                            failure.manual,
                            now_ms(),
                        ),
                    },
                    Err(failure) => blitzkrieg_bk_contract::MergeResult::failure(
                        &request,
                        &failure.message,
                        failure.manual,
                        now_ms(),
                    ),
                };
                host.on_merge_result(result).await;
            });
        }
        while redeems.try_join_next().is_some() {
            sync_balance_now = true;
        }

        if sync_balance_now {
            sync_venue_balance(&host, &venue).await;
        }

        since_reconcile += 1;
        if since_reconcile >= 10 {
            since_reconcile = 0;
            let (snap_res, bal_res) = tokio::join!(venue.snapshot(), venue.balance());
            match snap_res {
                Ok((open_order_ids, trades)) => {
                    sweep_failures = 0;
                    let known: std::collections::HashSet<String> =
                        host.known_venue_order_ids().await.into_iter().collect();
                    let now = now_ms();
                    let orphans: Vec<String> = {
                        let mut guard = recent_placements
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.retain(|(_, at)| now - *at < host.orphan_grace_ms());
                        open_order_ids
                            .iter()
                            .filter(|id| {
                                !known.contains(*id) && !guard.iter().any(|(rid, _)| rid == *id)
                            })
                            .cloned()
                            .collect()
                    };
                    if orphans.len() >= 2 {
                        match venue.cancel_batch(orphans.clone()).await {
                            Ok(()) => {
                                for id in &orphans {
                                    eprintln!(
                                        "polymarket-extension: batch-cancelled orphan order {id}"
                                    );
                                    host.note_orphan_cancelled(id).await;
                                }
                            }
                            Err(batch_err) => {
                                eprintln!(
                                    "polymarket-extension: periodic batch orphan cancel failed ({batch_err}), falling back to per-order cancel"
                                );
                                for id in orphans {
                                    match venue.cancel(id.clone()).await {
                                        Ok(()) => {
                                            eprintln!(
                                                "polymarket-extension: cancelled orphan order {id}"
                                            );
                                            host.note_orphan_cancelled(&id).await;
                                        }
                                        Err(e) => {
                                            eprintln!(
                                                "polymarket-extension: failed to cancel orphan {id}: {e}"
                                            );
                                            host.report_error(CoreError::new(
                                                CoreErrorCode::VenueError,
                                                format!("orphan cancel failed for {id}: {e}"),
                                            ))
                                            .await;
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        for id in orphans {
                            match venue.cancel(id.clone()).await {
                                Ok(()) => {
                                    eprintln!("polymarket-extension: cancelled orphan order {id}");
                                    host.note_orphan_cancelled(&id).await;
                                }
                                Err(e) => {
                                    eprintln!(
                                        "polymarket-extension: failed to cancel orphan {id}: {e}"
                                    );
                                    host.report_error(CoreError::new(
                                        CoreErrorCode::VenueError,
                                        format!("orphan cancel failed for {id}: {e}"),
                                    ))
                                    .await;
                                }
                            }
                        }
                    }
                    host.on_reconcile(ReconcileSnapshot {
                        open_order_ids,
                        trades,
                        now_ms: now_ms(),
                    })
                    .await;
                }
                Err(e) => {
                    sweep_failures = sweep_failures.saturating_add(1);
                    eprintln!("polymarket-extension: sweep failed ({sweep_failures}): {e}");
                    if sweep_failures >= SWEEP_FAILURE_FREEZE {
                        host.on_reconcile_failed("polymarket", e.clone()).await;
                    } else {
                        host.report_error(e).await;
                    }
                }
            }
            match bal_res {
                Ok(free) => host.venue_free_balance("polymarket", free).await,
                Err(e) => host.report_error(e).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::REDEEM_MAX_IN_FLIGHT;

    #[test]
    fn onchain_redeem_and_merge_are_strictly_serialized_per_wallet() {
        assert_eq!(
            REDEEM_MAX_IN_FLIGHT, 1,
            "concurrent redeem/merge tasks would race EOA and Gnosis Safe nonces on Polygon"
        );
    }
}
