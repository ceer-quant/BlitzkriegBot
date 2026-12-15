use super::super::{PeerAuth, core_err};
use super::prelude::*;
use crate::schema::*;

// The `risk` family verbs, moved verbatim out of `handle_line`'s dispatch match (issue 699).
//
// Pure code motion: arm bodies, error codes, audit lines and reply bytes are exactly
// the pre-split ones; the shared skeleton (READONLY gate, version gate, reply
// encoding) stays in `server.rs`.

/// Persist a set of field→value changes to the kernel's store (issue #966;
/// #1199: the durable half runs through the store seam). Skipped silently
/// when the core has no store (backtester, tests that don't wire one) — the
/// hot edit still lives in memory for this process. A write failure is
/// logged but does NOT fail the RPC: the in-memory apply already succeeded;
/// the operator sees the change immediately and the log tells them
/// persistence failed.
fn persist_changes_to_store(
    c: &Core,
    account_id: Option<&str>,
    changes: &[(&str, String)],
) -> bool {
    let store = match c.store.as_deref() {
        Some(s) => s,
        None => return false,
    };
    match store.save_risk_bounds(account_id, &field_changes(changes)) {
        Ok(true) => true,
        Ok(false) => false,
        Err(e) => {
            tracing::warn!(
                "risk.setSystemic: persistence to the store failed ({e}); the in-memory \
                 change is live for this process but will NOT survive a restart"
            );
            false
        }
    }
}

/// Same as [`persist_changes_to_store`] but for exit-discipline field names.
fn persist_exit_changes_to_store(
    c: &Core,
    account_id: Option<&str>,
    changes: &[(&str, String)],
) -> bool {
    let store = match c.store.as_deref() {
        Some(s) => s,
        None => return false,
    };
    match store.save_exit(account_id, &field_changes(changes)) {
        Ok(true) => true,
        Ok(false) => false,
        Err(e) => {
            tracing::warn!(
                "risk.setExit: persistence to the store failed ({e}); the in-memory \
                 change is live for this process but will NOT survive a restart"
            );
            false
        }
    }
}

/// The wire audit's `(&'static str, String)` pairs to the store's owned
/// `(String, String)` field list.
fn field_changes(changes: &[(&str, String)]) -> Vec<(String, String)> {
    changes
        .iter()
        .map(|(f, v)| (f.to_string(), v.clone()))
        .collect()
}

/// Serialize an apply reply with `persisted` + `persistence` on top (issue
/// #966, receipt contract completed in #965). The panel shows "已持久化" only
/// when `persisted` is true; an unwired carrier (a backtester, or a test that
/// does not wire one) leaves the in-memory edit live for this process only,
/// and saying so is the honest answer. `persistence` spells the carrier in
/// words — `"store"` when a durable carrier took the write (the DB when it is
/// open — the default since #1199 PR-2; the `.env` backend otherwise — the
/// assembly decides, so the receipt stays carrier-neutral), `"none"` when it
/// did not — so a receipt never just says "已保存" without WHERE it went, and
/// never names `.env` when the DB is the carrier.
fn with_persisted(update: serde_json::Value, persisted: bool) -> Value {
    let mut reply = update;
    if let Value::Object(map) = &mut reply {
        map.insert("persisted".into(), Value::Bool(persisted));
        map.insert(
            "persistence".into(),
            Value::String(if persisted { "store" } else { "none" }.to_string()),
        );
    }
    reply
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_risk(
    method: &str,
    core: &Arc<AsyncMutex<Core>>,
    peer: &PeerAuth,
    params: Value,
) -> Result<Value, (i32, String, Option<ErrorData>)> {
    match method {
        method::RISK_LIMITS => {
            let c = core.lock().await;
            // The readout's carrier is decided by assembly, not by the file's
            // existence (operator ruling 2026-11-08, restated for the #1199
            // store seam).
            //
            // issue #1199 (the readout asymmetry): with the SQLite store open
            // (the default since PR-2) the DB is the cockpit carrier — the
            // working copies already carry the DB rows (boot overlay + the
            // default-face mirror in `open_account_risk_db`), and an env
            // overlay here would resurrect the file's STALE `BK_*` /
            // `BK_EXIT_*` keys over them on every query. The overlay is the
            // env-carrier backend's readout face only — with the DB open the
            // snapshot IS the answer; the env backend is deleted, so no `.env`
            // overlay is consulted while the DB is open. Only when no carrier is
            // open (backtester, in-process tests) does the readout fall back to
            // reading the `.env` file directly, which is read-only for the kernel.
            let file = if c.account_risk_db_open() {
                None
            } else {
                c.cockpit_env_path()
                    .and_then(|p| crate::env_file::read_env_vars(p).ok())
            };
            let requested_account = params
                .get("accountId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let target_account = requested_account.map(str::to_string).unwrap_or_else(|| {
                crate::model::default_account_id()
                    .to_string()
                    .as_str()
                    .to_owned()
            });
            let exit_cfg = c
                .config()
                .positions
                .account_exit
                .get(&target_account)
                .unwrap_or(&c.config().positions.exit);
            let mut doc = crate::schema::RiskLimitsResult::snapshot_for(
                &target_account,
                &c.risk_config().systemic,
                exit_cfg,
            );
            doc.size_pct = Some(
                c.config()
                    .account_size_pct
                    .get(&target_account)
                    .copied()
                    .unwrap_or(c.config().size_pct),
            );
            doc.max_positions = Some(
                c.config()
                    .account_max_positions
                    .get(&target_account)
                    .copied()
                    .unwrap_or(c.config().positions.max_positions),
            );
            doc.min_shares = Some(
                c.config()
                    .account_min_shares
                    .get(&target_account)
                    .copied()
                    .unwrap_or(c.config().min_shares),
            );
            doc.max_shares = Some(
                c.config()
                    .account_max_shares
                    .get(&target_account)
                    .copied()
                    .unwrap_or(c.config().max_shares),
            );
            doc.persistence_fault = Some(c.persistence_fault_view(&target_account));
            doc.cold_start = Some(c.cold_start_view(&target_account, now_ms()));
            if let Some(vars) = &file {
                crate::cockpit::overlay_risk_limits(vars, &mut doc.exit, &mut doc.account);
            }
            Ok(serde_json::to_value(doc).unwrap_or(Value::Null))
        }
        method::RISK_KILL => {
            let reason = params
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("manual")
                .to_string();
            core.lock().await.kill(reason);
            Ok(serde_json::json!({ "killed": true }))
        }
        method::RISK_RESUME => {
            core.lock().await.resume();
            Ok(serde_json::json!({ "killed": false }))
        }
        method::RISK_SET_LIMITS => {
            if let Some((key, why)) = params.as_object().and_then(|obj| {
                obj.keys()
                    .find_map(|k| crate::risk::hot_reload_refusal(k).map(|why| (k.as_str(), why)))
            }) {
                Err((
                    Failure::INVALID_PARAMS,
                    format!(
                        "{key} is not hot-reloadable: {why}; a restart applies it. \
                         hot-reloadable: {}",
                        crate::risk::HOT_RELOADABLE.join(", ")
                    ),
                    None,
                ))
            } else {
                match serde_json::from_value::<SetRiskLimitsParams>(params.clone()) {
                    Err(e) => Err((
                        Failure::INVALID_PARAMS,
                        format!(
                            "{e} — nothing was applied; hot-reloadable: {}",
                            crate::risk::HOT_RELOADABLE.join(", ")
                        ),
                        None,
                    )),
                    Ok(p) => {
                        // The actor is the peer's KERNEL-recorded uid, not a claim
                        // by the caller: the audit's "who" has to survive a client
                        // that would say anything it liked.
                        let actor = match peer {
                            PeerAuth::SameUid { uid } => format!("uid:{uid}"),
                            _ => "uid:unknown".to_string(),
                        };
                        match core.lock().await.apply_risk_limits(&p, &actor, now_ms()) {
                            Ok(update) => Ok(serde_json::to_value(update).unwrap_or(Value::Null)),
                            Err(e) => Err(core_err(e)),
                        }
                    }
                }
            }
        }
        method::RISK_SET_SYSTEMIC => {
            match serde_json::from_value::<SetSystemicLimitsParams>(params.clone()) {
                Err(e) => Err((
                    Failure::INVALID_PARAMS,
                    format!(
                        "{e} — nothing was applied; the six systemic fields are \
                         maxSingleLossUsd, maxDailyDrawdownUsd, maxPositionSize, \
                         maxConsecutiveLosses, cooldownMinutes, maxOrderNotionalUsd"
                    ),
                    None,
                )),
                Ok(p) => {
                    let actor = match peer {
                        PeerAuth::SameUid { uid } => format!("uid:{uid}"),
                        _ => "uid:unknown".to_string(),
                    };
                    // The apply's own lock is scoped to the call (no
                    // `core.lock()` inside a `match` scrutinee — that would
                    // re-lock the same mutex while the guard is alive).
                    let applied = core
                        .lock()
                        .await
                        .apply_systemic_limits(&p, &actor, now_ms());
                    match applied {
                        Ok(update) => {
                            // #966: persist every changed bound so a restart
                            // re-arms the same values. The in-memory apply
                            // already succeeded; a persistence failure is
                            // logged but does not fail the RPC. #1199: the
                            // durable half goes through the store seam.
                            let changes: Vec<(&str, String)> = update
                                .applied
                                .iter()
                                .filter(|c| {
                                    !matches!(
                                        c.field,
                                        "sizePct"
                                            | "maxPositions"
                                            | "minShares"
                                            | "maxShares"
                                            | "startupWarmupSec"
                                    )
                                })
                                .map(|c| (c.field, c.to.clone()))
                                .collect();
                            let persisted = if update.persisted {
                                true
                            } else if changes.is_empty() {
                                false
                            } else {
                                let c = core.lock().await;
                                persist_changes_to_store(&c, p.account_id.as_deref(), &changes)
                            };
                            Ok(with_persisted(
                                serde_json::to_value(update).unwrap_or(Value::Null),
                                persisted,
                            ))
                        }
                        Err(e) => Err(core_err(e)),
                    }
                }
            }
        }
        method::RISK_SET_EXIT => match serde_json::from_value::<SetExitParams>(params.clone()) {
            Err(e) => Err((
                Failure::INVALID_PARAMS,
                format!(
                    "{e} — nothing was applied; the exit fields are \
                         stopLossPct (percent of entry price, > 0), takeProfitPct \
                         (percent of entry price, > 0), forceExitSec (seconds, \
                         0 = the guillotine is OFF), trailingEnabled (bool), \
                         strategyExitMakerFirst (bool)"
                ),
                None,
            )),
            Ok(p) => {
                let actor = match peer {
                    PeerAuth::SameUid { uid } => format!("uid:{uid}"),
                    _ => "uid:unknown".to_string(),
                };
                // The apply's own lock is scoped to the call (no
                // `core.lock()` inside a `match` scrutinee — that would
                // re-lock the same mutex while the guard is alive).
                let applied = core.lock().await.apply_exit_set(&p, &actor, now_ms());
                match applied {
                    Ok(update) => {
                        // #966: persist the exit-discipline changes. #1199:
                        // the durable half goes through the store seam.
                        let changes: Vec<(&str, String)> = update
                            .applied
                            .iter()
                            .map(|c| (c.field, c.to.clone()))
                            .collect();
                        let persisted = if update.persisted {
                            true
                        } else {
                            let c = core.lock().await;
                            persist_exit_changes_to_store(&c, p.account_id.as_deref(), &changes)
                        };
                        Ok(with_persisted(
                            serde_json::to_value(update).unwrap_or(Value::Null),
                            persisted,
                        ))
                    }
                    Err(e) => Err(core_err(e)),
                }
            }
        },
        // Routed here only from `handle_line`'s dispatch, which sends exactly
        // this family's verbs; `&str` matching needs the exhaustive arm.
        method::RISK_TRADING_WINDOWS_GET => {
            let account = params
                .get("account")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let c = core.lock().await;
            let acct = account.unwrap_or_else(|| crate::model::default_account_id().to_string());
            let windows = c.trading_windows_get(&acct);
            Ok(build_trading_windows_doc(&acct, windows, now_ms()))
        }
        method::RISK_TRADING_WINDOWS_SET => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct SetTradingWindowsParams {
                #[serde(default)]
                account: Option<String>,
                windows: crate::risk::trading_window::AccountTradingWindows,
            }
            let req: SetTradingWindowsParams = serde_json::from_value(params).map_err(|e| {
                (
                    Failure::INVALID_PARAMS,
                    format!("invalid risk.tradingWindows.set params: {e}"),
                    None,
                )
            })?;
            let mut c = core.lock().await;
            let acct = req
                .account
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| crate::model::default_account_id().to_string());
            match c.trading_windows_set_persisting(&acct, req.windows) {
                Ok(saved) => Ok(build_trading_windows_doc(&acct, saved, now_ms())),
                Err(e) => Err((Failure::INVALID_PARAMS, e.to_string(), None)),
            }
        }
        _ => unreachable!("family handler called with a verb of another family"),
    }
}

fn build_trading_windows_doc(
    acct: &str,
    windows: crate::risk::trading_window::AccountTradingWindows,
    now: i64,
) -> Value {
    let acct_check = windows
        .account
        .as_ref()
        .map(|p| p.check_entry("account", now))
        .unwrap_or(Ok(()));

    let mut group_status = serde_json::Map::new();
    let mut strat_names = std::collections::BTreeSet::new();
    for g in &windows.groups {
        let g_res = g
            .policy
            .check_entry(&format!("group:{}", g.display_label()), now);
        group_status.insert(
            g.id.clone(),
            serde_json::json!({
                "allowed": g_res.is_ok(),
                "reason": g_res.err(),
                "enabled": g.policy.enabled,
                "name": g.display_label(),
            }),
        );
        for s in &g.strategies {
            strat_names.insert(s.clone());
        }
    }
    for name in windows.strategies.keys() {
        strat_names.insert(name.clone());
    }

    let mut strat_status = serde_json::Map::new();
    for name in strat_names {
        let res = windows.check_entry(&name, now);
        let direct_enabled = windows
            .strategies
            .get(&name)
            .map(|p| p.enabled)
            .unwrap_or(false);
        let group_enabled = windows
            .groups
            .iter()
            .any(|g| g.policy.enabled && g.strategies.iter().any(|s| s == &name));
        strat_status.insert(
            name,
            serde_json::json!({
                "allowed": res.is_ok(),
                "reason": res.err(),
                "enabled": direct_enabled || group_enabled,
            }),
        );
    }

    serde_json::json!({
        "version": crate::schema::PROTOCOL_VERSION,
        "accountId": acct,
        "windows": windows,
        "activeNow": {
            "nowMs": now,
            "accountAllowed": acct_check.is_ok(),
            "accountReason": acct_check.err(),
            "groups": group_status,
            "strategies": strat_status,
        },
    })
}
