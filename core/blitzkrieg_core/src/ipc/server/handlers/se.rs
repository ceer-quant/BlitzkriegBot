use super::prelude::*;
use crate::schema::*;

// The `se` family verbs, moved verbatim out of `handle_line`'s dispatch match (issue 699).
//
// Pure code motion: arm bodies, error codes, audit lines and reply bytes are exactly
// the pre-split ones; the shared skeleton (READONLY gate, version gate, reply
// encoding) stays in `server.rs`.

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_se(
    method: &str,
    core: &Arc<AsyncMutex<Core>>,
    params: Value,
) -> Result<Value, (i32, String, Option<ErrorData>)> {
    match method {
        method::SE_ENABLE => {
            let now = now_ms();
            match core.lock().await.shadow_evolution_enable_persisting(now) {
                Ok(persisted) => Ok(serde_json::json!({
                    "enabled": true,
                    "persisted": persisted,
                })),
                Err(e) => Err((Failure::APPLICATION, e, None)),
            }
        }
        method::SE_DISABLE => match core.lock().await.shadow_evolution_disable_persisting() {
            Ok(persisted) => Ok(serde_json::json!({
                "enabled": false,
                "persisted": persisted,
            })),
            Err(e) => Err((Failure::APPLICATION, e, None)),
        },
        method::SE_STATUS => {
            let now = now_ms();
            let mut c = core.lock().await;
            let status = c.shadow_evolution_status(now);
            let params = c.shadow_evolution().current_params();
            let variants = c.shadow_evolution_variants(now);
            let variant_count = c.shadow_evolution().variant_count();
            // Per-strategy blocks. Isolation is only observable if the caller can
            // see each strategy's own counters and knob values side by side.
            let strategies: Vec<serde_json::Value> = c
                .shadow_evolution()
                .strategy_names()
                .into_iter()
                .map(|name| {
                    let st = c.shadow_evolution_status_for(&name, now);
                    serde_json::json!({
                        "strategy": name,
                        "status": st,
                        "params": c.shadow_evolution().params_for(&name),
                        "knobs": c.shadow_evolution().declared_knobs(&name),
                        "evolutionsApplied": c.shadow_evolution().evolution_count(&name),
                        "evolutionsRejected": c.shadow_evolution().rejected_count(&name),
                        "secondsSinceLastEvolution": c
                            .shadow_evolution()
                            .seconds_since_last_evolution(&name, now),
                    })
                })
                .collect();
            let evolved: u64 = c
                .shadow_evolution()
                .strategy_names()
                .iter()
                .map(|n| c.shadow_evolution().evolution_count(n))
                .sum();
            let rejected: u64 = c
                .shadow_evolution()
                .strategy_names()
                .iter()
                .map(|n| c.shadow_evolution().rejected_count(n))
                .sum();
            let since = c
                .shadow_evolution()
                .strategy_names()
                .iter()
                .map(|n| c.shadow_evolution().seconds_since_last_evolution(n, now))
                .filter(|s| *s >= 0)
                .min()
                .unwrap_or(-1);
            Ok(serde_json::json!({
                "version": crate::schema::PROTOCOL_VERSION,
                // Aggregate keys kept unchanged so an existing Node consumer keeps
                // working; `strategies` carries the per-strategy detail.
                "status": status,
                "currentParams": params,
                "variantCount": variant_count,
                "variants": variants,
                "evolutionsApplied": evolved,
                "evolutionsRejected": rejected,
                "secondsSinceLastEvolution": since,
                "strategies": strategies,
                // E13: the unattended switch + the 72h deep clock, so a UI can
                // render the checkbox and the next-round time from one call.
                "autoEvolve": c.shadow_evolution().auto_evolve(),
                "lastCycleMs": c.shadow_evolution().cycle_info().0,
                "nextCycleAtMs": c.shadow_evolution().next_cycle_at_ms(now),
                "pendingProposals": c.shadow_evolution().pending_proposal_count(),
                // #249: the ENGINE switch is a different thing from the auto
                // switch, and without it on the wire a UI cannot tell "nothing
                // qualified yet" from "nothing is even running" — the confusion
                // that made an auto-evolve label look like a lie.
                "enabled": c.shadow_evolution().is_enabled(),
                "cycleSeq": c.shadow_evolution().cycle_info().1,
                "cycleSecs": c.shadow_evolution().cycle_secs(),
                // The config FILE is the single source of truth for the
                // switches and the switch verbs write back into it, so a
                // file/runtime disagreement cannot exist anymore. The key
                // stays on the wire as an always-empty list: an older WebUI
                // that still renders the (removed) conflict banner reads `[]`
                // and shows nothing, instead of failing to parse a missing key.
                "switchConflicts": [],
            }))
        }
        method::SE_HISTORY => {
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
            let strategy = params
                .get("strategy")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let records = core
                .lock()
                .await
                .shadow_evolution_history(strategy.as_deref(), limit);
            Ok(serde_json::json!({
                "version": crate::schema::PROTOCOL_VERSION,
                "strategy": strategy,
                "history": records,
            }))
        }
        method::SE_ROLLBACK => {
            let now = now_ms();
            match params
                .get("strategy")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                None => Err((Failure::INVALID_PARAMS, "strategy required".into(), None)),
                Some(strategy) => {
                    match core.lock().await.shadow_evolution_rollback(strategy, now) {
                        Ok(_) => {
                            Ok(serde_json::json!({ "rolledBack": true, "strategy": strategy }))
                        }
                        Err(e) => Err((Failure::APPLICATION, e, None)),
                    }
                }
            }
        }
        method::SE_APPLY => {
            match params
                .get("strategy")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                // Manual override for ONE strategy. Shape: {strategy, params:{knob:value}},
                // validated against that strategy's own declaration + domain + gradient.
                None => Err((Failure::INVALID_PARAMS, "strategy required".into(), None)),
                Some(strategy) => {
                    let bag = params
                        .get("params")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    match serde_json::from_value::<strategy_logic::params::StrategyParams>(bag) {
                        Err(e) => Err((Failure::INVALID_PARAMS, format!("params: {e}"), None)),
                        Ok(typed) => {
                            let mut bag = crate::shadow_evolution::MutableParams::new();
                            bag.set_strategy(strategy, typed);
                            match core.lock().await.shadow_evolution_apply(bag, now_ms()) {
                                Ok(()) => {
                                    Ok(serde_json::json!({ "applied": true, "strategy": strategy }))
                                }
                                Err(e) => Err((Failure::APPLICATION, e, None)),
                            }
                        }
                    }
                }
            }
        }
        method::SE_PROPOSALS => {
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let proposals = core.lock().await.shadow_evolution_proposals(limit);
            Ok(serde_json::json!({
                "version": crate::schema::PROTOCOL_VERSION,
                "proposals": proposals,
            }))
        }
        method::SE_DECIDE => {
            match (
                params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty()),
                params
                    .get("decision")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty()),
            ) {
                (None, _) => Err((Failure::INVALID_PARAMS, "id required".into(), None)),
                (_, None) => Err((
                    Failure::INVALID_PARAMS,
                    "decision required (accept|reject|defer)".into(),
                    None,
                )),
                (Some(id), Some(decision)) => {
                    let now = now_ms();
                    match core.lock().await.shadow_evolution_decide(id, decision, now) {
                        Ok(result) => Ok(match result {
                            crate::shadow_evolution::DecisionResult::Accepted { proposal } => {
                                serde_json::json!({ "decision": "accepted", "proposal": proposal })
                            }
                            crate::shadow_evolution::DecisionResult::Rejected { proposal } => {
                                serde_json::json!({ "decision": "rejected", "proposal": proposal })
                            }
                            crate::shadow_evolution::DecisionResult::Deferred { proposal } => {
                                serde_json::json!({ "decision": "deferred", "proposal": proposal })
                            }
                        }),
                        Err(e) => Err((Failure::APPLICATION, e, None)),
                    }
                }
            }
        }
        method::SE_SET_AUTO => match params.get("enabled").and_then(|v| v.as_bool()) {
            None => Err((
                Failure::INVALID_PARAMS,
                "enabled (bool) required".into(),
                None,
            )),
            Some(on) => match core.lock().await.shadow_evolution_set_auto_persisting(on) {
                Ok((auto, persisted)) => Ok(serde_json::json!({
                    "autoEvolve": auto,
                    "persisted": persisted,
                })),
                Err(e) => Err((Failure::APPLICATION, e, None)),
            },
        },
        method::STRATEGY_AUTO_ROUTE_STATUS => {
            let now = now_ms();
            let account_id = params
                .get("accountId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let mut c = core.lock().await;
            let resolved_acct = account_id
                .clone()
                .unwrap_or_else(|| c.accounts.active_id().to_string());
            let acct_enabled = c.account_auto_route_enabled(Some(&resolved_acct));
            let mut variants = c.shadow_evolution_variants(now);
            variants.sort_by(|a, b| {
                b.profit_factor
                    .cmp(&a.profit_factor)
                    .then_with(|| b.win_rate.cmp(&a.win_rate))
                    .then_with(|| b.sample_count.cmp(&a.sample_count))
            });
            variants.truncate(6);
            let active_strategies = c
                .accounts
                .account(&crate::account::AccountId::from(resolved_acct.as_str()))
                .map(|a| a.strategies.clone())
                .unwrap_or_else(|| c.enabled_strategy_names());
            let preview = c.preview_auto_route(now);
            let g = &c.spot_panic_guard;
            let pat = g.market_pattern_snapshot(now);
            Ok(serde_json::json!({
                "accountId": resolved_acct,
                "enabled": acct_enabled,
                "guardEnabled": g.is_enabled(),
                "regime": g.regime_wire_name(),
                "marketPattern": pat.pattern,
                "patternConfidence": pat.confidence_pct,
                "patternReason": pat.reason,
                "patternHoldRemainingSecs": pat.hold_remaining_secs,
                "patternMetrics": pat.metrics,
                "confidenceIndex": g.confidence_index(now),
                "reason": g.last_reason(),
                "cooldownRemainingSecs": g.cooldown_remaining_secs(now),
                "elevatedSizeScale": g.elevated_size_scale().to_string(),
                "exemptStrategies": g.exempt_strategies_sorted(),
                "recommendedStrategies": preview.target_strategies,
                "filteredStrategies": preview.filtered_strategies,
                "graveyardEnabled": c.lifecycle_registry.is_graveyard_enabled(),
                "activeStrategies": active_strategies,
                "shadowEnabled": c.shadow_evolution().is_enabled(),
                "shadowAutoEvolve": c.shadow_evolution().auto_evolve(),
                "shadowFrozenByPanic": g.is_panic(),
                "topVariants": variants,
            }))
        }
        method::STRATEGY_AUTO_ROUTE_SET => match params.get("enabled").and_then(|v| v.as_bool()) {
            None => Err((
                Failure::INVALID_PARAMS,
                "enabled (bool) required".into(),
                None,
            )),
            Some(on) => {
                let now = now_ms();
                let account_id = params
                    .get("accountId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let mut c = core.lock().await;
                let (resolved_acct, saved_on) = c
                    .set_account_auto_route(account_id.as_deref(), on)
                    .map_err(|e| (Failure::APPLICATION, e.to_string(), None))?;
                let sync = if saved_on {
                    Some(c.apply_auto_strategy_routing_for(
                        Some(&resolved_acct),
                        "auto_route_toggle",
                        now,
                    ))
                } else {
                    None
                };
                let g = &c.spot_panic_guard;
                let pat = g.market_pattern_snapshot(now);
                Ok(serde_json::json!({
                    "accountId": resolved_acct,
                    "enabled": saved_on,
                    "guardEnabled": g.is_enabled(),
                    "regime": g.regime_wire_name(),
                    "marketPattern": pat.pattern,
                    "patternConfidence": pat.confidence_pct,
                    "patternReason": pat.reason,
                    "patternHoldRemainingSecs": pat.hold_remaining_secs,
                    "patternMetrics": pat.metrics,
                    "confidenceIndex": g.confidence_index(now),
                    "reason": g.last_reason(),
                    "cooldownRemainingSecs": g.cooldown_remaining_secs(now),
                    "appliedStrategies": sync.as_ref().map(|s| &s.target_strategies),
                    "enabledStrategies": sync.as_ref().map(|s| &s.enabled),
                    "disabledStrategies": sync.as_ref().map(|s| &s.disabled),
                    "keptExitsOnly": sync.as_ref().map(|s| &s.kept_exits_only),
                }))
            }
        },
        method::STRATEGY_GRAVEYARD_STATUS => {
            let now = now_ms();
            let c = core.lock().await;
            Ok(graveyard_status_json(&c, now, c.store.is_some()))
        }
        method::STRATEGY_GRAVEYARD_SET => {
            let now = now_ms();
            let enabled_opt = params.get("enabled").and_then(|v| v.as_bool());
            let action_opt = params
                .get("action")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if enabled_opt.is_none() && action_opt.is_none() {
                return Err((
                    Failure::INVALID_PARAMS,
                    "strategy.graveyard.set requires `enabled` (bool) or `action` (add|remove|clear)"
                        .into(),
                    None,
                ));
            }
            let mut c = core.lock().await;
            let mut next_registry = c.lifecycle_registry.clone();
            if let Some(enabled) = enabled_opt {
                next_registry.set_graveyard_enabled(enabled);
            }
            let mut target_strategy: Option<&str> = None;
            if let Some(action) = action_opt {
                match action {
                    "add" => {
                        let strat = params
                            .get("strategy")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                (
                                    Failure::INVALID_PARAMS,
                                    "strategy.graveyard.set(add): `strategy` (non-empty string) required"
                                        .into(),
                                    None,
                                )
                            })?;
                        let reason = params
                            .get("reason")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        target_strategy = Some(strat);
                        next_registry.blacklist_strategy(strat, reason, now);
                    }
                    "remove" => {
                        let strat = params
                            .get("strategy")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                (
                                    Failure::INVALID_PARAMS,
                                    "strategy.graveyard.set(remove): `strategy` (non-empty string) required"
                                        .into(),
                                    None,
                                )
                            })?;
                        target_strategy = Some(strat);
                        next_registry.revive_strategy_at(strat, now);
                    }
                    "clear" => {
                        next_registry.clear_graveyard_at(now);
                    }
                    other => {
                        return Err((
                            Failure::INVALID_PARAMS,
                            format!(
                                "strategy.graveyard.set: unknown action `{other}` (expected add|remove|clear)"
                            ),
                            None,
                        ));
                    }
                }
            }
            // Plan-before-write: persist via StoreApi::put_setting BEFORE
            // mutating live memory so SQLite failure never leaves memory
            // silently ahead of disk.
            let persisted = c
                .persist_lifecycle_registry_strict(&next_registry)
                .map_err(|e| {
                    (
                        Failure::APPLICATION,
                        format!("strategy.graveyard.set: {e}"),
                        None,
                    )
                })?;
            c.lifecycle_registry = next_registry;
            tracing::info!(
                target: "risk",
                enabled = c.lifecycle_registry.is_graveyard_enabled(),
                action = action_opt.unwrap_or("toggle"),
                strategy = target_strategy.unwrap_or(""),
                entries = c.lifecycle_registry.archived_records().len(),
                degraded = c.lifecycle_registry.degraded_timers().len(),
                persisted,
                "strategy.graveyard.set applied"
            );
            if c.spot_panic_guard.auto_route_enabled() {
                let _ = c.apply_auto_strategy_routing("graveyard_manage", now);
            }
            Ok(graveyard_status_json(&c, now, persisted))
        }
        method::QUANT_TELEMETRY => {
            let snap = core.lock().await.quant_telemetry_snapshot();
            serde_json::to_value(snap).map_err(|e| {
                (
                    Failure::APPLICATION,
                    format!("encode quant telemetry: {e}"),
                    None,
                )
            })
        }
        // Routed here only from `handle_line`'s dispatch, which sends exactly
        // this family's verbs; `&str` matching needs the exhaustive arm.
        _ => unreachable!("family handler called with a verb of another family"),
    }
}

fn graveyard_status_json(c: &Core, now: i64, persisted: bool) -> serde_json::Value {
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for rec in c.lifecycle_registry.archived_records() {
        seen.insert(rec.strategy.clone());
        let manual = !crate::lifecycle_gate::StrategyLifecycleRegistry::is_auto_retirement_reason(
            &rec.reason,
        );
        entries.push(serde_json::json!({
            "strategy": rec.strategy,
            "retiredAtMs": rec.retired_at_ms,
            "previousState": rec.previous_state.as_str(),
            "reason": rec.reason,
            "manual": manual,
            "verifiedTrades": rec.ev_report.verified_trades,
            "verifiedNetPnlUsd": rec.ev_report.verified_net_pnl_usd.to_string(),
        }));
    }
    for strat in c
        .lifecycle_registry
        .strategies_in_state(crate::lifecycle_gate::LifecycleState::Retired)
    {
        if seen.insert(strat.clone()) {
            entries.push(serde_json::json!({
                "strategy": strat,
                "retiredAtMs": now,
                "previousState": "probation",
                "reason": "operator_manual_blacklist",
                "manual": true,
                "verifiedTrades": 0,
                "verifiedNetPnlUsd": "0",
            }));
        }
    }
    entries.sort_by(|a, b| {
        let ta = a["retiredAtMs"].as_i64().unwrap_or(0);
        let tb = b["retiredAtMs"].as_i64().unwrap_or(0);
        tb.cmp(&ta)
            .then_with(|| a["strategy"].as_str().cmp(&b["strategy"].as_str()))
    });
    let degraded: Vec<serde_json::Value> = c
        .lifecycle_registry
        .degraded_timers()
        .iter()
        .map(|(strategy, &since_ms)| {
            let elapsed_hours = now.saturating_sub(since_ms).max(0) / 3_600_000;
            serde_json::json!({
                "strategy": strategy,
                "degradedSinceMs": since_ms,
                "elapsedHours": elapsed_hours,
            })
        })
        .collect();
    serde_json::json!({
        "enabled": c.lifecycle_registry.is_graveyard_enabled(),
        "persisted": persisted,
        "entries": entries,
        "degraded": degraded,
        "installedStrategies": c.strategy_names(),
    })
}
