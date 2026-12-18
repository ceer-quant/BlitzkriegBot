//! Polymarket CLOB Market WebSocket orderbook stream.
//!
//! Thin wrapper over `polymarket_client_sdk_v2::clob::ws::Client`: delegates
//! WebSocket transport, subscribe/unsubscribe framing, heartbeat ping/pong,
//! reconnection, and wire deserialization to the official SDK, while keeping a
//! local deduplicating L2 orderbook cache and health watch for REST fallback.

mod store;

pub use store::LocalBookStore;

use crate::feed::{BatchBook, FeedEvent, same_token_set};
use crate::sdk_ws;
use blitzkrieg_bk_contract::net::now_ms;
use futures_util::StreamExt;
use polymarket_client_sdk_v2::clob::ws::{ChannelType, Client as SdkWsClient};
use polymarket_client_sdk_v2::types::{B256, U256};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};
use store::{
    CoalescedBatch, MAX_WS_VENUE_LAG_MS, STALE_WARN_LOG_INTERVAL, StaleAction, StaleLagTracker,
    WS_STALE_RECONNECT_AFTER, is_ws_venue_stale,
};
use tokio::sync::{mpsc, watch};

/// Default Polymarket CLOB market WebSocket endpoint.
pub const DEFAULT_MARKET_WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";

/// REST reconciliation interval (ms) while WebSocket is connected and healthy.
pub const WS_REST_RECONCILE_MS: u64 = 3_000;

/// Default micro-batch coalescing window (ms) for WS orderbook updates.
pub const DEFAULT_WS_COALESCE_MS: u64 = 15;
const MAX_WS_COALESCE_MS: u64 = 250;

/// Maximum silence before treating the WebSocket stream as wedged and
/// restarting the session.
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum tokens subscribed concurrently in [`WsMode::Auto`] (one binary
/// market: Up + Down). Caps peak WS bandwidth to ~1/4 of an 8-token flood.
pub const AUTO_MAX_TOKENS: usize = 2;

/// Cooldown duration after the auto circuit breaker trips (10 minutes).
pub const WS_AUTO_COOLDOWN_MS: i64 = 10 * 60 * 1_000;

/// Periodic check interval while connected in `Auto` so an external circuit
/// breaker trip (e.g. Gamma discovery timeout) stands down WS within 2s.
const AUTO_CIRCUIT_POLL: Duration = Duration::from_secs(2);

/// Process-wide cooldown deadline (epoch ms) for [`WsMode::Auto`]. Tripped by
/// sustained WS stale lag, WS idle timeout, or consecutive Gamma query
/// failures so WS never starves a bandwidth-capped VPS.
static AUTO_COOLDOWN_UNTIL_MS: AtomicI64 = AtomicI64::new(0);

/// Trip the [`WsMode::Auto`] circuit breaker for [`WS_AUTO_COOLDOWN_MS`].
pub fn trip_auto_circuit_breaker(now_ms: i64) {
    let until = now_ms.saturating_add(WS_AUTO_COOLDOWN_MS);
    AUTO_COOLDOWN_UNTIL_MS.fetch_max(until, Ordering::Relaxed);
}

/// Remaining cooldown in milliseconds (`0` when the breaker is closed).
pub fn auto_cooldown_remaining_ms(now_ms: i64) -> i64 {
    AUTO_COOLDOWN_UNTIL_MS
        .load(Ordering::Relaxed)
        .saturating_sub(now_ms)
        .max(0)
}

/// Pick at most one candidate market (<= 2 tokens) whose best ask is inside
/// the tail-maker entry band `[0.75, 0.96]`, with hysteresis `[0.72, 0.97]`
/// for the already-selected market to avoid WS reconnect thrashing.
pub fn select_hot_market_tokens(
    books: &[(B256, String, Option<Decimal>)],
    current_hot: &[String],
) -> Vec<String> {
    let enter_lo = rust_decimal_macros::dec!(0.75);
    let enter_hi = rust_decimal_macros::dec!(0.96);
    let keep_lo = rust_decimal_macros::dec!(0.72);
    let keep_hi = rust_decimal_macros::dec!(0.97);

    let mut by_market: BTreeMap<B256, Vec<(String, Option<Decimal>)>> = BTreeMap::new();
    for (market, tok, ask) in books {
        by_market
            .entry(*market)
            .or_default()
            .push((tok.clone(), *ask));
    }

    let cur_set: HashSet<&str> = current_hot.iter().map(String::as_str).collect();
    if !cur_set.is_empty() {
        for entries in by_market.values() {
            let matches_current = entries.iter().any(|(t, _)| cur_set.contains(t.as_str()));
            if matches_current
                && entries
                    .iter()
                    .any(|(_, a)| a.is_some_and(|p| p >= keep_lo && p <= keep_hi))
            {
                let mut toks: Vec<String> = entries.iter().map(|(t, _)| t.clone()).collect();
                toks.sort();
                toks.dedup();
                toks.truncate(AUTO_MAX_TOKENS);
                return toks;
            }
        }
    }

    let mut best: Option<(Decimal, B256, Vec<String>)> = None;
    for (market, entries) in by_market {
        let Some(score) = entries
            .iter()
            .filter_map(|(_, a)| *a)
            .filter(|p| *p >= enter_lo && *p <= enter_hi)
            .max()
        else {
            continue;
        };
        let mut toks: Vec<String> = entries.iter().map(|(t, _)| t.clone()).collect();
        toks.sort();
        toks.dedup();
        toks.truncate(AUTO_MAX_TOKENS);
        if best.as_ref().is_none_or(|(b_score, _, _)| score > *b_score) {
            best = Some((score, market, toks));
        }
    }
    best.map(|(_, _, toks)| toks).unwrap_or_default()
}

/// Initial and maximum reconnect backoff durations.
const WS_BACKOFF_INIT: Duration = Duration::from_millis(500);
const WS_BACKOFF_MAX: Duration = Duration::from_secs(15);

/// Operating mode for the Polymarket market-channel WebSocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsMode {
    Off,
    Auto,
    Always,
}

impl WsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto(single-asset+breaker)",
            Self::Always => "always",
        }
    }

    pub fn should_connect(self, urgency: blitzkrieg_bk_contract::PollUrgency) -> bool {
        match self {
            Self::Off => false,
            Self::Auto => urgency == blitzkrieg_bk_contract::PollUrgency::Critical,
            Self::Always => true,
        }
    }
}

/// Resolve `POLYMARKET_BOOK_WS`. Defaults to [`WsMode::Auto`] (single-asset
/// critical-window WS with automatic 10-minute circuit breaker back to gzipped
/// REST) instead of `Always`, avoiding the 33-40 GB/day uncompressed WS flood.
pub fn parse_book_ws_mode(raw: Option<&str>) -> WsMode {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("auto") | Some("critical") | Some("ondemand") => WsMode::Auto,
        Some("always") | Some("1") | Some("true") | Some("on") | Some("yes") => WsMode::Always,
        Some("0") | Some("false") | Some("off") | Some("no") => WsMode::Off,
        _ => WsMode::Auto,
    }
}

pub fn parse_ws_coalesce_ms(raw: Option<&str>) -> u64 {
    match raw.map(str::trim) {
        None | Some("") => DEFAULT_WS_COALESCE_MS,
        Some(s) => s
            .parse::<u64>()
            .map(|v| v.min(MAX_WS_COALESCE_MS))
            .unwrap_or(DEFAULT_WS_COALESCE_MS),
    }
}

fn set_health(tx: &watch::Sender<bool>, healthy: bool) {
    tx.send_if_modified(|cur| {
        if *cur == healthy {
            false
        } else {
            *cur = healthy;
            true
        }
    });
}

fn emit_info(ev_tx: &mpsc::Sender<FeedEvent>, msg: String) {
    let _ = ev_tx.try_send(FeedEvent::Info(msg));
}

fn parse_asset_ids(tokens: &[String]) -> Vec<U256> {
    tokens
        .iter()
        .filter_map(|t| U256::from_str(t.trim()).ok())
        .collect()
}

fn format_ws_stats(
    events_in: u64,
    batches_emitted: u64,
    elapsed: Duration,
    tokens: usize,
) -> String {
    let secs = elapsed.as_secs_f64().max(0.1);
    let rate = events_in as f64 / secs;
    format!(
        "poly ws stats (sdk) events_in={events_in} batches_emitted={batches_emitted} rate_hz={rate:.1} tokens={tokens}"
    )
}

enum FrameOutcome {
    Continue,
    Reconnect,
    Shutdown,
}

struct WsSessionState {
    last_rx: Instant,
    promoted_healthy: bool,
    events_in: u64,
    batches_emitted: u64,
    last_stats_log: Instant,
    stale_dropped: u64,
    last_stale_warn: Option<Instant>,
    stale_tracker: StaleLagTracker,
    pending_batch: CoalescedBatch,
    flush_deadline: Option<tokio::time::Instant>,
    coalesce_window: Duration,
}

impl WsSessionState {
    fn new(coalesce_window: Duration) -> Self {
        let now = Instant::now();
        Self {
            last_rx: now,
            promoted_healthy: false,
            events_in: 0,
            batches_emitted: 0,
            last_stats_log: now,
            stale_dropped: 0,
            last_stale_warn: None,
            stale_tracker: StaleLagTracker::default(),
            pending_batch: CoalescedBatch::new(),
            flush_deadline: None,
            coalesce_window,
        }
    }

    fn check_stale(
        &mut self,
        venue_ts_ms: i64,
        local_ts_ms: i64,
        kind: &'static str,
        token: Option<&str>,
        ev_tx: &mpsc::Sender<FeedEvent>,
        ws_healthy_tx: &watch::Sender<bool>,
    ) -> Option<FrameOutcome> {
        self.events_in += 1;
        if !is_ws_venue_stale(venue_ts_ms, local_ts_ms) {
            self.last_rx = Instant::now();
            self.stale_tracker.on_fresh();
            return None;
        }
        let now_inst = Instant::now();
        self.stale_dropped += 1;
        if self
            .last_stale_warn
            .map(|t| t.elapsed() >= STALE_WARN_LOG_INTERVAL)
            .unwrap_or(true)
        {
            tracing::warn!(
                kind,
                token = token.unwrap_or("-"),
                venue_ts_ms,
                local_now_ms = local_ts_ms,
                max_lag_ms = MAX_WS_VENUE_LAG_MS,
                stale_dropped = self.stale_dropped,
                "dropping stale ws frame (venue_ts lag exceeded budget)"
            );
            self.last_stale_warn = Some(now_inst);
            self.stale_dropped = 0;
        }
        match self.stale_tracker.on_stale(now_inst) {
            StaleAction::Continue => Some(FrameOutcome::Continue),
            StaleAction::DemoteHealth => {
                if self.promoted_healthy {
                    self.promoted_healthy = false;
                    set_health(ws_healthy_tx, false);
                }
                Some(FrameOutcome::Continue)
            }
            StaleAction::Reconnect => {
                set_health(ws_healthy_tx, false);
                emit_info(
                    ev_tx,
                    format!(
                        "poly ws sdk stale lag persisted >= {}s (dropped={}); reconnecting to flush backlog",
                        WS_STALE_RECONNECT_AFTER.as_secs(),
                        self.stale_tracker.dropped_since_fresh()
                    ),
                );
                Some(FrameOutcome::Reconnect)
            }
        }
    }

    async fn emit_books(
        &mut self,
        books: Vec<BatchBook>,
        saw_market: bool,
        ts: i64,
        ev_tx: &mpsc::Sender<FeedEvent>,
        ws_healthy_tx: &watch::Sender<bool>,
    ) -> FrameOutcome {
        if saw_market && !self.promoted_healthy {
            self.promoted_healthy = true;
            set_health(ws_healthy_tx, true);
        }
        if books.is_empty() {
            return FrameOutcome::Continue;
        }
        if self.coalesce_window.is_zero() {
            self.batches_emitted += 1;
            if ev_tx
                .send(FeedEvent::Books { books, now_ms: ts })
                .await
                .is_err()
            {
                set_health(ws_healthy_tx, false);
                return FrameOutcome::Shutdown;
            }
        } else {
            self.pending_batch.push_many(books, ts);
            if self.flush_deadline.is_none() {
                self.flush_deadline = Some(tokio::time::Instant::now() + self.coalesce_window);
            }
        }
        FrameOutcome::Continue
    }

    async fn flush_pending(
        &mut self,
        ev_tx: &mpsc::Sender<FeedEvent>,
        ws_healthy_tx: &watch::Sender<bool>,
    ) -> bool {
        self.flush_deadline = None;
        if let Some((books, ts)) = self.pending_batch.drain() {
            self.batches_emitted += 1;
            if ev_tx
                .send(FeedEvent::Books { books, now_ms: ts })
                .await
                .is_err()
            {
                set_health(ws_healthy_tx, false);
                return false;
            }
        }
        true
    }

    fn maybe_log_stats(&mut self, ev_tx: &mpsc::Sender<FeedEvent>, tokens: usize) {
        if self.last_stats_log.elapsed() >= Duration::from_secs(60) {
            emit_info(
                ev_tx,
                format_ws_stats(
                    self.events_in,
                    self.batches_emitted,
                    self.last_stats_log.elapsed(),
                    tokens,
                ),
            );
            self.events_in = 0;
            self.batches_emitted = 0;
            self.last_stats_log = Instant::now();
        }
    }
}

async fn hot_tokens_changed(rx: &mut Option<watch::Receiver<Vec<String>>>) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Persistent Polymarket CLOB market WebSocket loop backed by
/// `polymarket_client_sdk_v2::clob::ws::Client`.
#[allow(clippy::too_many_arguments)]
pub async fn poly_ws_loop(
    mut tokens: Vec<String>,
    ev_tx: mpsc::Sender<FeedEvent>,
    mut ctl_rx: mpsc::Receiver<Vec<String>>,
    ws_url: String,
    mode: WsMode,
    mut urgency_rx: watch::Receiver<blitzkrieg_bk_contract::PollUrgency>,
    ws_healthy_tx: watch::Sender<bool>,
    mut hot_tokens_rx: Option<watch::Receiver<Vec<String>>>,
) {
    let mut backoff = WS_BACKOFF_INIT;
    let mut store = LocalBookStore::new();
    // One SDK client for the life of this loop. Dropping a client does not stop
    // its connection task (see `crate::sdk_ws`), so building one per reconnect
    // would leave every previous client retrying DNS forever on the blocking
    // thread pool the trading main loop also needs. Replace it only when the
    // SDK reports the connection is gone for good.
    let mut sdk_client: Option<SdkWsClient> = None;
    let coalesce_ms = parse_ws_coalesce_ms(
        std::env::var("POLYMARKET_BOOK_WS_COALESCE_MS")
            .ok()
            .as_deref(),
    );
    let coalesce_window = Duration::from_millis(coalesce_ms);

    loop {
        let cooldown_ms = if mode == WsMode::Auto {
            auto_cooldown_remaining_ms(now_ms())
        } else {
            0
        };
        let active_tokens: Vec<String> = if mode == WsMode::Auto {
            match &hot_tokens_rx {
                Some(rx) => rx.borrow().iter().take(AUTO_MAX_TOKENS).cloned().collect(),
                None => tokens.iter().take(AUTO_MAX_TOKENS).cloned().collect(),
            }
        } else {
            tokens.clone()
        };
        let asset_ids = parse_asset_ids(&active_tokens);
        if cooldown_ms > 0 || asset_ids.is_empty() || !mode.should_connect(*urgency_rx.borrow()) {
            set_health(&ws_healthy_tx, false);
            store.clear();
            backoff = WS_BACKOFF_INIT;
            let cooldown_wait = async {
                if cooldown_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(cooldown_ms as u64)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = cooldown_wait => continue,
                update = ctl_rx.recv() => match update {
                    Some(next) => {
                        tokens = next;
                        continue;
                    }
                    None => return,
                },
                res = urgency_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                    continue;
                },
                alive = hot_tokens_changed(&mut hot_tokens_rx) => {
                    if !alive {
                        hot_tokens_rx = None;
                    }
                    continue;
                }
            }
        }

        let subscribed: HashSet<String> = asset_ids.iter().map(ToString::to_string).collect();
        store.retain_tokens(&subscribed);

        let ws_client = match sdk_client
            .take()
            .filter(|c| !sdk_ws::is_exhausted(c.connection_state(ChannelType::Market)))
        {
            Some(reused) => reused,
            None => match SdkWsClient::new(&ws_url, sdk_ws::bounded_config()) {
                Ok(c) => c,
                Err(e) => {
                    set_health(&ws_healthy_tx, false);
                    emit_info(
                        &ev_tx,
                        format!(
                            "poly ws sdk client init failed (retry in {}ms): {e}",
                            backoff.as_millis()
                        ),
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(WS_BACKOFF_MAX);
                    continue;
                }
            },
        };

        let book_stream = match ws_client.subscribe_orderbook(asset_ids.clone()) {
            Ok(s) => s,
            Err(e) => {
                set_health(&ws_healthy_tx, false);
                emit_info(
                    &ev_tx,
                    format!(
                        "poly ws sdk subscribe_orderbook failed (retry in {}ms): {e}",
                        backoff.as_millis()
                    ),
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(WS_BACKOFF_MAX);
                continue;
            }
        };
        let price_stream = match ws_client.subscribe_prices(asset_ids.clone()) {
            Ok(s) => s,
            Err(e) => {
                set_health(&ws_healthy_tx, false);
                emit_info(
                    &ev_tx,
                    format!(
                        "poly ws sdk subscribe_prices failed (retry in {}ms): {e}",
                        backoff.as_millis()
                    ),
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(WS_BACKOFF_MAX);
                continue;
            }
        };

        backoff = WS_BACKOFF_INIT;
        emit_info(
            &ev_tx,
            format!(
                "poly ws sdk subscribed ({} tokens, coalesce={}ms)",
                asset_ids.len(),
                coalesce_ms
            ),
        );

        let mut book_stream = Box::pin(book_stream);
        let mut price_stream = Box::pin(price_stream);
        let mut sess = WsSessionState::new(coalesce_window);

        let reconnect_immediately = loop {
            let idle_deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(
                sess.last_rx + WS_IDLE_TIMEOUT,
            ));
            let flush_wait = async {
                match sess.flush_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let breaker_check = async {
                if mode == WsMode::Auto {
                    tokio::time::sleep(AUTO_CIRCUIT_POLL).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                _ = flush_wait => {
                    if !sess.flush_pending(&ev_tx, &ws_healthy_tx).await {
                        return;
                    }
                }
                _ = breaker_check => {
                    if auto_cooldown_remaining_ms(now_ms()) > 0 {
                        emit_info(
                            &ev_tx,
                            format!(
                                "poly ws auto standing down (circuit breaker tripped for {}s); falling back to gzip rest",
                                WS_AUTO_COOLDOWN_MS / 1_000
                            ),
                        );
                        let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                        break true;
                    }
                }
                _ = idle_deadline => {
                    if mode == WsMode::Auto {
                        trip_auto_circuit_breaker(now_ms());
                        emit_info(
                            &ev_tx,
                            format!(
                                "poly ws auto idle timeout after {}s — circuit breaker tripped for {}s; falling back to gzip rest",
                                WS_IDLE_TIMEOUT.as_secs(),
                                WS_AUTO_COOLDOWN_MS / 1_000
                            ),
                        );
                        let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                        break true;
                    }
                    emit_info(
                        &ev_tx,
                        format!(
                            "poly ws sdk idle timeout after {}s; reconnecting",
                            WS_IDLE_TIMEOUT.as_secs()
                        ),
                    );
                    break false;
                }
                res = urgency_rx.changed() => {
                    if res.is_err() {
                        set_health(&ws_healthy_tx, false);
                        return;
                    }
                    if !mode.should_connect(*urgency_rx.borrow()) {
                        if sess.events_in > 0 {
                            emit_info(
                                &ev_tx,
                                format_ws_stats(
                                    sess.events_in,
                                    sess.batches_emitted,
                                    sess.last_stats_log.elapsed(),
                                    asset_ids.len(),
                                ),
                            );
                        }
                        emit_info(
                            &ev_tx,
                            "poly ws sdk standing down (urgency left critical); returning to gzip rest".into(),
                        );
                        let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                        break true;
                    }
                }
                alive = hot_tokens_changed(&mut hot_tokens_rx) => {
                    if !alive {
                        hot_tokens_rx = None;
                    } else if mode == WsMode::Auto
                        && let Some(rx) = &hot_tokens_rx
                    {
                        let next_hot: Vec<String> = rx
                            .borrow()
                            .iter()
                            .take(AUTO_MAX_TOKENS)
                            .cloned()
                            .collect();
                        if !same_token_set(&active_tokens, &next_hot) {
                            let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                            break true;
                        }
                    }
                }
                update = ctl_rx.recv() => match update {
                    Some(next) => {
                        if same_token_set(&tokens, &next) {
                            continue;
                        }
                        tokens = next;
                        let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                        break true;
                    }
                    None => {
                        set_health(&ws_healthy_tx, false);
                        return;
                    }
                },
                item = book_stream.next() => match item {
                    Some(Ok(book)) => {
                        let ts = now_ms();
                        let tok = book.asset_id.to_string();
                        if let Some(outcome) = sess.check_stale(
                            book.timestamp,
                            ts,
                            "book_snapshot",
                            Some(&tok),
                            &ev_tx,
                            &ws_healthy_tx,
                        ) {
                            match outcome {
                                FrameOutcome::Continue => continue,
                                FrameOutcome::Reconnect => {
                                    if mode == WsMode::Auto {
                                        trip_auto_circuit_breaker(ts);
                                    }
                                    let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                                    break mode == WsMode::Auto;
                                }
                                FrameOutcome::Shutdown => return,
                            }
                        }
                        let (maybe_book, saw_market) = store.apply_book_update(&book, &subscribed);
                        let books = maybe_book.into_iter().collect();
                        if matches!(
                            sess.emit_books(books, saw_market, ts, &ev_tx, &ws_healthy_tx).await,
                            FrameOutcome::Shutdown
                        ) {
                            return;
                        }
                    }
                    Some(Err(e)) => {
                        emit_info(&ev_tx, format!("poly ws sdk book stream error: {e}"));
                        break false;
                    }
                    None => {
                        emit_info(&ev_tx, "poly ws sdk book stream closed; reconnecting".into());
                        break false;
                    }
                },
                item = price_stream.next() => match item {
                    Some(Ok(pc)) => {
                        let ts = now_ms();
                        if let Some(outcome) = sess.check_stale(
                            pc.timestamp,
                            ts,
                            "price_change",
                            None,
                            &ev_tx,
                            &ws_healthy_tx,
                        ) {
                            match outcome {
                                FrameOutcome::Continue => continue,
                                FrameOutcome::Reconnect => {
                                    if mode == WsMode::Auto {
                                        trip_auto_circuit_breaker(ts);
                                    }
                                    let _ = ws_client.unsubscribe_orderbook(&asset_ids);
                                    break mode == WsMode::Auto;
                                }
                                FrameOutcome::Shutdown => return,
                            }
                        }
                        let (batch, saw_market) = store.apply_price_change(&pc, &subscribed);
                        if matches!(
                            sess.emit_books(batch, saw_market, ts, &ev_tx, &ws_healthy_tx).await,
                            FrameOutcome::Shutdown
                        ) {
                            return;
                        }
                    }
                    Some(Err(e)) => {
                        emit_info(&ev_tx, format!("poly ws sdk price stream error: {e}"));
                        break false;
                    }
                    None => {
                        emit_info(&ev_tx, "poly ws sdk price stream closed; reconnecting".into());
                        break false;
                    }
                },
            }
            sess.maybe_log_stats(&ev_tx, asset_ids.len());
        };

        // The two streams above subscribe the same assets (orderbook + prices)
        // and the SDK reference-counts per asset, so both are released here:
        // a reused client then re-arms them on the next pass instead of
        // stacking counts that never reach zero. The exit paths above already
        // unsubscribe orderbook; repeating it is a no-op.
        let _ = ws_client.unsubscribe_orderbook(&asset_ids);
        let _ = ws_client.unsubscribe_prices(&asset_ids);
        if !sdk_ws::is_exhausted(ws_client.connection_state(ChannelType::Market)) {
            sdk_client = Some(ws_client);
        }
        set_health(&ws_healthy_tx, false);
        if !reconnect_immediately {
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                update = ctl_rx.recv() => match update {
                    Some(next) => {
                        if !same_token_set(&tokens, &next) {
                            tokens = next;
                            backoff = WS_BACKOFF_INIT;
                        }
                    }
                    None => return,
                }
            }
            backoff = (backoff * 2).min(WS_BACKOFF_MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_ws_mode_defaults_to_auto_single_asset_with_breaker() {
        use blitzkrieg_bk_contract::PollUrgency;
        assert_eq!(parse_book_ws_mode(None), WsMode::Auto);
        assert_eq!(parse_book_ws_mode(Some("")), WsMode::Auto);
        assert_eq!(parse_book_ws_mode(Some("invalid")), WsMode::Auto);
        assert_eq!(parse_book_ws_mode(Some("auto")), WsMode::Auto);
        assert_eq!(parse_book_ws_mode(Some("critical")), WsMode::Auto);
        assert_eq!(parse_book_ws_mode(Some("ondemand")), WsMode::Auto);
        assert_eq!(parse_book_ws_mode(Some("always")), WsMode::Always);
        assert_eq!(parse_book_ws_mode(Some("1")), WsMode::Always);
        assert_eq!(parse_book_ws_mode(Some("true")), WsMode::Always);
        assert_eq!(parse_book_ws_mode(Some("0")), WsMode::Off);
        assert_eq!(parse_book_ws_mode(Some("false")), WsMode::Off);
        assert_eq!(parse_book_ws_mode(Some("OFF")), WsMode::Off);
        assert!(!WsMode::Auto.should_connect(PollUrgency::Relaxed));
        assert!(!WsMode::Auto.should_connect(PollUrgency::Active));
        assert!(WsMode::Auto.should_connect(PollUrgency::Critical));
        assert!(WsMode::Always.should_connect(PollUrgency::Relaxed));
        assert!(!WsMode::Off.should_connect(PollUrgency::Critical));
    }

    #[test]
    fn select_hot_market_tokens_picks_single_asset_with_hysteresis() {
        let m_btc = B256::with_last_byte(1);
        let m_eth = B256::with_last_byte(2);
        // No market in [0.75, 0.96] -> empty (WS stays disconnected).
        let quiet = vec![
            (
                m_btc,
                "btc-up".into(),
                Some(rust_decimal_macros::dec!(0.52)),
            ),
            (
                m_btc,
                "btc-dn".into(),
                Some(rust_decimal_macros::dec!(0.49)),
            ),
            (
                m_eth,
                "eth-up".into(),
                Some(rust_decimal_macros::dec!(0.60)),
            ),
        ];
        assert!(select_hot_market_tokens(&quiet, &[]).is_empty());

        // Both in band -> picks single highest-ask market (ETH, 2 tokens max).
        let hot = vec![
            (
                m_btc,
                "btc-up".into(),
                Some(rust_decimal_macros::dec!(0.82)),
            ),
            (
                m_btc,
                "btc-dn".into(),
                Some(rust_decimal_macros::dec!(0.19)),
            ),
            (
                m_eth,
                "eth-up".into(),
                Some(rust_decimal_macros::dec!(0.91)),
            ),
            (
                m_eth,
                "eth-dn".into(),
                Some(rust_decimal_macros::dec!(0.10)),
            ),
        ];
        let picked = select_hot_market_tokens(&hot, &[]);
        assert_eq!(picked, vec!["eth-dn".to_string(), "eth-up".to_string()]);

        // Hysteresis keeps current BTC while still inside [0.72, 0.97].
        let kept = select_hot_market_tokens(&hot, &["btc-up".into(), "btc-dn".into()]);
        assert_eq!(kept, vec!["btc-dn".to_string(), "btc-up".to_string()]);
    }

    #[test]
    fn auto_circuit_breaker_enforces_cooldown_window() {
        let t0 = 1_800_000_000_000i64;
        trip_auto_circuit_breaker(t0);
        assert_eq!(auto_cooldown_remaining_ms(t0), WS_AUTO_COOLDOWN_MS);
        assert!(auto_cooldown_remaining_ms(t0 + WS_AUTO_COOLDOWN_MS - 1) > 0);
        assert_eq!(auto_cooldown_remaining_ms(t0 + WS_AUTO_COOLDOWN_MS), 0);
    }

    #[test]
    fn ws_coalesce_ms_defaults_to_15_and_clamps_bounds() {
        assert_eq!(parse_ws_coalesce_ms(None), 15);
        assert_eq!(parse_ws_coalesce_ms(Some("")), 15);
        assert_eq!(parse_ws_coalesce_ms(Some("0")), 0);
        assert_eq!(parse_ws_coalesce_ms(Some("25")), 25);
        assert_eq!(parse_ws_coalesce_ms(Some("999")), MAX_WS_COALESCE_MS);
        assert_eq!(parse_ws_coalesce_ms(Some("invalid")), 15);
    }
}
