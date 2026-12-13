//! IPC session transport framing, per-client session spawn, and boot feed selection.

use super::*;

impl BroadcastFrame {
    pub(in crate::ipc::server) fn from_event(ev: Event) -> Option<Self> {
        let kline_key = match &ev {
            Event::KlineUpdate { kline } => {
                Some((Arc::from(kline.symbol.as_str()), kline.interval))
            }
            _ => None,
        };
        let mut json = serde_json::to_string(&Notification::new(ev)).ok()?;
        json.push('\n');
        Some(Self {
            payload: Arc::from(json),
            kline_key,
        })
    }
}

enum OutboundFrame {
    Owned(String),
    Shared(Arc<str>),
}

impl OutboundFrame {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Owned(s) => s.as_bytes(),
            Self::Shared(s) => s.as_bytes(),
        }
    }
}

/// `pub(super)` 仅为 tests/ 开放：背压语义（多行单 read、满队列丢通知）
/// 只有对真实 socketpair 打满整个会话任务才观察得到，handle_line 级
/// 的 rpc 助手够不着这些任务。
#[cfg(test)]
#[allow(clippy::too_many_arguments)] // session wiring — each param has one job
pub(in crate::ipc::server) fn spawn_session(
    stream: UnixStream,
    peer: PeerAuth,
    core: Arc<AsyncMutex<Core>>,
    events: broadcast::Receiver<BroadcastFrame>,
    registry: crate::market::registry::MarketPluginRegistry,
    update_state: Arc<crate::ipc::version::UpdateState>,
    jobs: Arc<crate::backtest_jobs::BacktestJobs>,
    host: std::sync::Arc<dyn blitzkrieg_market_api::MarketHost>,
    data_plane: DataPlaneRuntime,
    read_cache: Arc<ReadCache>,
    live_executors: LiveExecutorRuntime,
) {
    spawn_session_with_cap(
        stream,
        peer,
        core,
        events,
        registry,
        update_state,
        jobs,
        host,
        data_plane,
        read_cache,
        live_executors,
        OUTBOUND_QUEUE_CAP,
    );
}

#[allow(clippy::too_many_arguments)] // session wiring — each param has one job
pub(in crate::ipc::server) fn spawn_session_with_cap(
    stream: UnixStream,
    peer: PeerAuth,
    core: Arc<AsyncMutex<Core>>,
    events: broadcast::Receiver<BroadcastFrame>,
    registry: crate::market::registry::MarketPluginRegistry,
    update_state: Arc<crate::ipc::version::UpdateState>,
    jobs: Arc<crate::backtest_jobs::BacktestJobs>,
    host: std::sync::Arc<dyn blitzkrieg_market_api::MarketHost>,
    data_plane: DataPlaneRuntime,
    read_cache: Arc<ReadCache>,
    live_executors: LiveExecutorRuntime,
    outbound_queue_cap: usize,
) {
    let queue_cap = outbound_queue_cap.max(32);
    tokio::spawn(async move {
        let (mut read_half, write_half) = stream.into_split();
        let (out_tx, mut out_rx) = mpsc::channel::<OutboundFrame>(queue_cap);

        let writer = tokio::spawn(async move {
            let mut w = write_half;
            while let Some(frame) = out_rx.recv().await {
                match tokio::time::timeout(WRITE_STALL, w.write_all(frame.as_bytes())).await {
                    Ok(Ok(())) => {}
                    _ => break,
                }
            }
        });

        let mut session = SessionState {
            read_cache,
            live_executors,
            ..SessionState::default()
        };

        let notifier = {
            let out_tx = out_tx.clone();
            let session_subs = session.kline_subs.clone();
            tokio::spawn(async move {
                let mut events = events;
                let mut dropped: u64 = 0;
                loop {
                    match events.recv().await {
                        Ok(frame) => {
                            if let Some((sym, interval)) = &frame.kline_key {
                                let subscribed = session_subs
                                    .lock()
                                    .map(|subs| {
                                        subs.iter()
                                            .any(|(s, iv)| s == sym.as_ref() && iv == interval)
                                    })
                                    .unwrap_or(false);
                                if !subscribed {
                                    continue;
                                }
                            }
                            match out_tx.try_send(OutboundFrame::Shared(Arc::clone(&frame.payload)))
                            {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    dropped += 1;
                                    if dropped == 1 || dropped.is_multiple_of(NOTIFY_DROP_LOG_EVERY)
                                    {
                                        tracing::warn!(
                                            dropped,
                                            "lagged notifications dropped: outbound \
                                             queue full (slow IPC client)"
                                        );
                                    }
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        };

        let mut pending: Vec<u8> = Vec::with_capacity(8 * 1024);
        let mut chunk = [0u8; 8 * 1024];
        'session: loop {
            let n = match tokio::time::timeout(READ_IDLE_TIMEOUT, read_half.read(&mut chunk)).await
            {
                Ok(Ok(0)) | Err(_) => break 'session,
                Ok(Ok(n)) => n,
                Ok(Err(_)) => break 'session,
            };
            pending.extend_from_slice(&chunk[..n]);
            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                let mut line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                line_bytes.pop();
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                if line_bytes.len() > MAX_LINE_BYTES {
                    break 'session;
                }
                let line = match String::from_utf8(line_bytes) {
                    Ok(line) => line,
                    Err(_) => break 'session,
                };
                if line.trim().is_empty() {
                    break 'session;
                }
                let response = handle_line(
                    &core,
                    &registry,
                    line,
                    &peer,
                    &update_state,
                    &jobs,
                    &host,
                    &data_plane,
                    &mut session,
                )
                .await;
                let sent = tokio::time::timeout(
                    WRITE_STALL,
                    out_tx.send(OutboundFrame::Owned(format!("{response}\n"))),
                )
                .await;
                match sent {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::warn!(
                            error = %e,
                            "IPC session response channel closed — tearing down session (write fail-closed)"
                        );
                        break 'session;
                    }
                    Err(_) => {
                        tracing::warn!(
                            "IPC session write stalled past WRITE_STALL — client unreachable, tearing down session (write fail-closed)"
                        );
                        break 'session;
                    }
                }
            }
            // 无换行残留超限：截断（清空，不再喂给解析）并断开（契约 3）。
            if pending.len() > MAX_LINE_BYTES {
                pending.clear();
                break 'session;
            }
        }
        drop(out_tx);
        notifier.abort();
        let _ = writer.await;
    });
}

/// Select which market plugins' `data_feed()`s boot when `feed_ws_enabled` is true.
/// Preserves RFC-661 M2 reuse semantics (`actives` minus consumers whose `feed_source`
/// is compiled in, plus unmounted `reused_sources`), and mounts a single reference
/// `MarketType::Spot` feed when spot assets are configured (preventing basis jitter
/// from interleaving multiple spot sources like `binance_spot` and `chainlink` into
/// the same `DataEvent::Spot` stream).
pub(crate) fn select_boot_feeds(
    actives: &[std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>],
    reused_sources: &std::collections::BTreeSet<String>,
    registry: &crate::market::registry::MarketPluginRegistry,
    include_spot_feeds: bool,
) -> Vec<std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>> {
    let pref = std::env::var("BK_SPOT_FEED").ok();
    select_boot_feeds_with_spot_pref(
        actives,
        reused_sources,
        registry,
        include_spot_feeds,
        pref.as_deref(),
    )
}

pub(crate) fn select_boot_feeds_with_spot_pref(
    actives: &[std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>],
    reused_sources: &std::collections::BTreeSet<String>,
    registry: &crate::market::registry::MarketPluginRegistry,
    include_spot_feeds: bool,
    preferred_spot_feed: Option<&str>,
) -> Vec<std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>> {
    let mut feeds_to_start: Vec<std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>> =
        Vec::new();
    for p in actives {
        if p.feed_source()
            .filter(|src| registry.get(src).is_some())
            .is_some()
        {
            continue;
        }
        feeds_to_start.push(std::sync::Arc::clone(p));
    }
    for src in reused_sources
        .iter()
        .filter(|src| !actives.iter().any(|a| a.name() == src.as_str()))
    {
        let Some(sp) = registry.get(src) else {
            continue;
        };
        eprintln!("blitzkrieg-core: {src} consumers — mounting {src}'s data feed (no executor)");
        feeds_to_start.push(sp);
    }
    if include_spot_feeds {
        // If the operator already explicitly included a MarketType::Spot feed in
        // `actives` (e.g. `--market-plugin polymarket,chainlink`), honor that choice
        // instead of mounting a second competing spot source.
        let already_has_spot = feeds_to_start
            .iter()
            .any(|p| p.market_type() == blitzkrieg_market_api::MarketType::Spot);
        if !already_has_spot {
            let spot_candidates: Vec<std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>> =
                registry
                    .names()
                    .into_iter()
                    .filter_map(|name| registry.get(&name))
                    .filter(|sp| {
                        sp.market_type() == blitzkrieg_market_api::MarketType::Spot
                            && sp.data_feed().is_some()
                    })
                    .collect();

            let pref = preferred_spot_feed.map(str::trim).filter(|s| !s.is_empty());

            match pref {
                Some(raw)
                    if raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("off") =>
                {
                    eprintln!("blitzkrieg-core: BK_SPOT_FEED={raw} — spot reference feed disabled");
                }
                Some(raw) => {
                    let mut matched = false;
                    for want in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        if let Some(sp) = spot_candidates
                            .iter()
                            .find(|p| p.name().eq_ignore_ascii_case(want))
                        {
                            if !feeds_to_start.iter().any(|p| p.name() == sp.name()) {
                                feeds_to_start.push(std::sync::Arc::clone(sp));
                            }
                            matched = true;
                        } else {
                            eprintln!(
                                "blitzkrieg-core: WARNING BK_SPOT_FEED names unknown spot plugin '{want}' (available: {:?})",
                                spot_candidates.iter().map(|p| p.name()).collect::<Vec<_>>()
                            );
                        }
                    }
                    if !matched && let Some(default_spot) = pick_default_spot_feed(&spot_candidates)
                    {
                        eprintln!(
                            "blitzkrieg-core: BK_SPOT_FEED='{raw}' matched no spot plugin — falling back to '{}'",
                            default_spot.name()
                        );
                        feeds_to_start.push(default_spot);
                    }
                }
                None => {
                    if let Some(default_spot) = pick_default_spot_feed(&spot_candidates) {
                        if spot_candidates.len() > 1 {
                            eprintln!(
                                "blitzkrieg-core: multiple spot feeds registered ({:?}) — selected '{}' (override via BK_SPOT_FEED=binance_spot|chainlink|none)",
                                spot_candidates.iter().map(|p| p.name()).collect::<Vec<_>>(),
                                default_spot.name()
                            );
                        }
                        feeds_to_start.push(default_spot);
                    }
                }
            }
        }
    }
    feeds_to_start
}

/// Deterministic single-source selection when multiple `MarketType::Spot` plugins
/// are compiled in (`binance_spot` + `chainlink`). Prefer real-time `binance_spot`
/// (credential-free, low-latency leading indicator) when present, then `chainlink`,
/// then the first registered spot plugin.
fn pick_default_spot_feed(
    candidates: &[std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>],
) -> Option<std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin>> {
    for preferred in ["binance_spot", "chainlink"] {
        if let Some(found) = candidates.iter().find(|p| p.name() == preferred) {
            return Some(std::sync::Arc::clone(found));
        }
    }
    candidates.first().cloned()
}

#[cfg(test)]
mod spot_feed_boot_tests {
    use super::*;
    use blitzkrieg_market_api::{
        BoxFuture, CoreError, DataFeed, DataFeedConfig, MarketHost, MarketPlugin, MarketType,
        TokenId,
    };
    use std::sync::Arc;

    struct NoopFeed(&'static str);
    impl DataFeed for NoopFeed {
        fn name(&self) -> &str {
            self.0
        }
        fn start<'a>(
            &'a self,
            _host: Arc<dyn MarketHost>,
            _config: DataFeedConfig,
            _initial_tokens: Vec<TokenId>,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubPlugin {
        name: &'static str,
        market_type: MarketType,
        feed: NoopFeed,
    }
    impl MarketPlugin for StubPlugin {
        fn name(&self) -> &str {
            self.name
        }
        fn market_type(&self) -> MarketType {
            self.market_type
        }
        fn data_feed(&self) -> Option<&dyn DataFeed> {
            Some(&self.feed)
        }
    }

    #[test]
    fn select_boot_feeds_mounts_spot_reference_feed_when_actives_only_prediction() {
        let reg = crate::market::registry::MarketPluginRegistry::new();
        reg.register(Box::new(StubPlugin {
            name: "polymarket",
            market_type: MarketType::Prediction,
            feed: NoopFeed("polymarket"),
        }));
        reg.register(Box::new(StubPlugin {
            name: "chainlink",
            market_type: MarketType::Spot,
            feed: NoopFeed("chainlink"),
        }));
        let actives = crate::market::active_market_plugins(&reg, Some("polymarket"));
        let reused = std::collections::BTreeSet::new();
        let selected = select_boot_feeds_with_spot_pref(&actives, &reused, &reg, true, None);
        let names: Vec<&str> = selected.iter().map(|p| p.name()).collect();
        assert_eq!(
            names,
            vec!["polymarket", "chainlink"],
            "MarketType::Spot reference feed must start even when actives only names polymarket"
        );

        let selected_no_spot =
            select_boot_feeds_with_spot_pref(&actives, &reused, &reg, false, None);
        let names_no_spot: Vec<&str> = selected_no_spot.iter().map(|p| p.name()).collect();
        assert_eq!(names_no_spot, vec!["polymarket"]);

        let actives_with_spot =
            crate::market::active_market_plugins(&reg, Some("polymarket,chainlink"));
        let selected_dedup =
            select_boot_feeds_with_spot_pref(&actives_with_spot, &reused, &reg, true, None);
        let names_dedup: Vec<&str> = selected_dedup.iter().map(|p| p.name()).collect();
        assert_eq!(names_dedup, vec!["polymarket", "chainlink"]);
    }

    #[test]
    fn select_boot_feeds_picks_single_spot_source_when_binance_and_chainlink_coexist() {
        let reg = crate::market::registry::MarketPluginRegistry::new();
        reg.register(Box::new(StubPlugin {
            name: "polymarket",
            market_type: MarketType::Prediction,
            feed: NoopFeed("polymarket"),
        }));
        reg.register(Box::new(StubPlugin {
            name: "chainlink",
            market_type: MarketType::Spot,
            feed: NoopFeed("chainlink"),
        }));
        reg.register(Box::new(StubPlugin {
            name: "binance_spot",
            market_type: MarketType::Spot,
            feed: NoopFeed("binance-spot"),
        }));
        let actives = crate::market::active_market_plugins(&reg, Some("polymarket"));
        let reused = std::collections::BTreeSet::new();

        // Default: picks binance_spot only (no dual-source interleaving).
        let default_sel = select_boot_feeds_with_spot_pref(&actives, &reused, &reg, true, None);
        let default_names: Vec<&str> = default_sel.iter().map(|p| p.name()).collect();
        assert_eq!(default_names, vec!["polymarket", "binance_spot"]);

        // Explicit BK_SPOT_FEED=chainlink switches cleanly to chainlink.
        let cl_sel =
            select_boot_feeds_with_spot_pref(&actives, &reused, &reg, true, Some("chainlink"));
        let cl_names: Vec<&str> = cl_sel.iter().map(|p| p.name()).collect();
        assert_eq!(cl_names, vec!["polymarket", "chainlink"]);

        // Explicit BK_SPOT_FEED=none disables spot auto-mount.
        let none_sel =
            select_boot_feeds_with_spot_pref(&actives, &reused, &reg, true, Some("none"));
        let none_names: Vec<&str> = none_sel.iter().map(|p| p.name()).collect();
        assert_eq!(none_names, vec!["polymarket"]);

        // Explicit `--market-plugin polymarket,chainlink` does not auto-add binance_spot.
        let explicit_cl = crate::market::active_market_plugins(&reg, Some("polymarket,chainlink"));
        let explicit_sel =
            select_boot_feeds_with_spot_pref(&explicit_cl, &reused, &reg, true, None);
        let explicit_names: Vec<&str> = explicit_sel.iter().map(|p| p.name()).collect();
        assert_eq!(explicit_names, vec!["polymarket", "chainlink"]);
    }
}
