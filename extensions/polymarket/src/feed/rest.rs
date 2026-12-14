//! Adaptive REST `POST /books` polling coordinated with WebSocket health.

use super::{
    BatchBook, CRITICAL_POLL_MS, DEFAULT_POLL_MS, ENGINE_MAX_ORDERBOOK_STALE_MS, FeedEvent,
    MAX_POLL_MS, MIN_POLL_MS, PLACEHOLDER_POLL_MS, RELAXED_POLL_MS, REQUEST_TIMEOUT_MS, cadence_ms,
    poll_ok_line, same_token_set, urgency_changed, urgency_name, ws_health_changed,
};
use blitzkrieg_bk_contract::PollUrgency;
use blitzkrieg_bk_contract::net::now_ms;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::mpsc;

/// Poll `POST /books` for the current token set.
///
/// Replaces the venue's WebSocket market channel; see [`DEFAULT_POLL_MS`] for
/// the measurements behind that. Two consequences are worth stating because they
/// are what make the trade acceptable:
///
/// * **Nothing is retained between rounds.** A REST fetch is stateless, so a
///   rollover is just a new token set — there is no subscription to release, no
///   refcount to keep balanced, and no socket that can outlive its round.
/// * **The engine's cadence assumptions still hold.** Trend confirmation
///   (`signal.rs`) gates on elapsed time (`spanned_ms >= window_ms * 0.9`) and
///   scores `above / total` over the samples inside that window. Polling at 1 s
///   yields a uniformly spaced sample series, so the ratio stays a faithful
///   time-weighted average of "is the mid above the threshold"; it is not a
///   sample-count gate that a lower rate could starve.
pub(super) async fn poly_rest_loop(
    tokens: Vec<String>,
    ev_tx: mpsc::Sender<FeedEvent>,
    ctl_rx: mpsc::Receiver<Vec<String>>,
    host: String,
    base_ms: u64,
) {
    poly_rest_loop_paced(tokens, ev_tx, ctl_rx, host, base_ms, None).await;
}

/// [`poly_rest_loop`] with the kernel's urgency: the interval follows
/// [`cadence_ms`] for the published tier. A faster tier cuts the current wait
/// at once; a slower one applies from the next poll. A 429 backoff is never
/// cut short by a tier change.
pub(super) async fn poly_rest_loop_paced(
    tokens: Vec<String>,
    ev_tx: mpsc::Sender<FeedEvent>,
    ctl_rx: mpsc::Receiver<Vec<String>>,
    host: String,
    base_ms: u64,
    urgency_rx: Option<tokio::sync::watch::Receiver<PollUrgency>>,
) {
    poly_rest_loop_with_ws(tokens, ev_tx, ctl_rx, host, base_ms, urgency_rx, None, None).await;
}

/// [`poly_rest_loop_paced`] coordinated with the WebSocket book stream: while
/// `ws_healthy_rx` reports `true`, REST relaxes to low-frequency reconciliation
/// (`WS_REST_RECONCILE_MS`); as soon as WS drops (`false`), REST immediately
/// cuts the current wait and resumes fast adaptive polling. When
/// `hot_tokens_tx` is provided (`WsMode::Auto`), each REST snapshot also
/// publishes the single hottest candidate market (<=2 tokens) for on-demand WS.
#[allow(clippy::too_many_arguments)]
pub(super) async fn poly_rest_loop_with_ws(
    mut tokens: Vec<String>,
    ev_tx: mpsc::Sender<FeedEvent>,
    mut ctl_rx: mpsc::Receiver<Vec<String>>,
    host: String,
    base_ms: u64,
    mut urgency_rx: Option<tokio::sync::watch::Receiver<PollUrgency>>,
    mut ws_healthy_rx: Option<tokio::sync::watch::Receiver<bool>>,
    hot_tokens_tx: Option<tokio::sync::watch::Sender<Vec<String>>>,
) {
    use crate::books_fetch::{BandwidthMeter, BooksClient, Fetched};
    use polymarket_client_sdk_v2::clob::types::request::OrderBookSummaryRequest;
    use polymarket_client_sdk_v2::types::U256;

    // A fresh client is a fresh connection pool. Kept as a closure so a
    // timed-out poll can drop a wedged keep-alive: after a stall, the same
    // pool kept timing out at 5s while a brand-new connection to POST /books
    // answered in ~200ms. Rebuilding is what lets the next poll through.
    let open_client = |host: &str| BooksClient::new(host);
    let mut client = match open_client(&host) {
        Ok(c) => c,
        Err(e) => {
            let _ = ev_tx
                .send(FeedEvent::Info(format!("poly rest client: {e}")))
                .await;
            return;
        }
    };

    let tier_ms = |rx: &Option<tokio::sync::watch::Receiver<PollUrgency>>,
                   ws_rx: &Option<tokio::sync::watch::Receiver<bool>>| {
        if ws_rx.as_ref().is_some_and(|w| *w.borrow()) {
            base_ms.max(crate::ws_book::WS_REST_RECONCILE_MS)
        } else {
            match rx {
                Some(rx) => cadence_ms(base_ms, *rx.borrow()),
                None => base_ms,
            }
        }
    };
    let mut interval_ms = tier_ms(&urgency_rx, &ws_healthy_rx);
    let mut rate_limited = false;
    let mut meter = BandwidthMeter::new(
        if base_ms >= PLACEHOLDER_POLL_MS {
            "placeholder"
        } else {
            "live"
        },
        now_ms(),
    );
    loop {
        // Parse the token set into ids. A set with nothing parseable in it is
        // treated exactly like an empty one: there is nothing to ask the venue
        // for, so the only correct move is to wait for a usable set instead of
        // spinning on requests that cannot be built.
        let ids: Vec<U256> = tokens
            .iter()
            .filter_map(|t| U256::from_str(t).ok())
            .collect();
        if ids.is_empty() {
            match ctl_rx.recv().await {
                Some(t) => tokens = t,
                None => return,
            }
            continue;
        }

        let requests: Vec<OrderBookSummaryRequest> = ids
            .iter()
            .map(|id| OrderBookSummaryRequest::builder().token_id(*id).build())
            .collect();

        let started = std::time::Instant::now();
        match tokio::time::timeout(
            Duration::from_millis(REQUEST_TIMEOUT_MS),
            client.order_books(&requests),
        )
        .await
        {
            Ok(Ok(Fetched {
                books,
                wire_bytes,
                decoded_bytes,
            })) => {
                let lat_ms = started.elapsed().as_millis();
                let bandwidth_line = meter.record(wire_bytes, decoded_bytes, now_ms());
                // Recovered: back to the cadence for the current tier.
                interval_ms = tier_ms(&urgency_rx, &ws_healthy_rx);
                rate_limited = false;
                // 盘口批次原子化：先收集整批，再一次 send —— 批内共享一个
                // 本地时钟时间戳，pump 侧一次 `on_books` 整批进核。逐 token
                // send 的旧路径会在两次持锁的间隙把撕裂快照暴露给策略评估
                // （up 是本批、down 还是上一批），这正是跨腿折价幻觉的来源。
                // 单次响应的解析仍是纯本地计算（无 await），收集不引入额外
                // 的批内时间漂移。
                if let Some(ref hot_tx) = hot_tokens_tx {
                    let quotes: Vec<_> = books
                        .iter()
                        .map(|b| {
                            let best_ask = b.asks.iter().map(|l| l.price).min();
                            (b.market, b.asset_id.to_string(), best_ask)
                        })
                        .collect();
                    let next_hot = {
                        let cur = hot_tx.borrow();
                        crate::ws_book::select_hot_market_tokens(&quotes, &cur)
                    };
                    hot_tx.send_if_modified(|cur| {
                        if same_token_set(cur, &next_hot) {
                            false
                        } else {
                            *cur = next_hot;
                            true
                        }
                    });
                }
                let now = now_ms();
                let mut batch: Vec<BatchBook> = Vec::with_capacity(books.len());
                let mut venue_ms: Vec<i64> = Vec::with_capacity(books.len());
                // Never drop REST `POST /books` snapshots on `book.timestamp` age:
                // Polymarket's `book.timestamp` is the last orderbook mutation
                // time, not server wall-clock time. On quiet books with no order
                // change for >5s, the freshly fetched HTTP snapshot is still the
                // authoritative live book; freshness is bounded by
                // `REQUEST_TIMEOUT_MS` and local-clock stamping below.
                for book in books {
                    let b_ts = book.timestamp.timestamp_millis();
                    venue_ms.push(b_ts);
                    let bids: Vec<(Decimal, Decimal)> =
                        book.bids.iter().map(|l| (l.price, l.size)).collect();
                    let asks: Vec<(Decimal, Decimal)> =
                        book.asks.iter().map(|l| (l.price, l.size)).collect();
                    // Stamped with the local clock, not the venue's `timestamp`.
                    // `fresh_book` compares a book's stamp against the engine's own
                    // clock, so stamping with the venue's would make this bot's
                    // ability to price anything depend on the venue's clock being
                    // aligned with ours. Staleness is already bounded by the poll
                    // cadence: if a poll fails or hangs, no event is emitted and the
                    // book correctly ages out on its own.
                    //
                    // The venue stamp is NOT dropped on the floor: it rides the
                    // poll log line (`venue_lag_ms`) so a capture can tell a slow
                    // path from a quiet book. It stays out of the archive line,
                    // which replays byte-for-byte on the local clock alone.
                    // #932: the venue's own minimum rides the batch — None
                    // only when the venue's answer lacks the field.
                    batch.push((
                        book.asset_id.to_string(),
                        Some(book.min_order_size),
                        bids,
                        asks,
                    ));
                }
                let n = batch.len();
                if !batch.is_empty()
                    && ev_tx
                        .send(FeedEvent::Books {
                            books: batch,
                            now_ms: now,
                        })
                        .await
                        .is_err()
                {
                    return; // host is gone
                }
                if n > 0 {
                    let _ =
                        ev_tx.try_send(FeedEvent::Info(poll_ok_line(lat_ms, now, &venue_ms, n)));
                }
                if let Some(line) = bandwidth_line
                    && ev_tx.send(FeedEvent::Info(line)).await.is_err()
                {
                    return;
                }
            }
            Ok(Err(e)) => {
                let lat_ms = started.elapsed().as_millis();
                let limited = e.is_rate_limited();
                let _ = ev_tx
                    .send(FeedEvent::Info(format!(
                        "poly rest poll lat_ms={lat_ms}: {e}"
                    )))
                    .await;
                if limited {
                    rate_limited = true;
                    interval_ms = interval_ms.saturating_mul(2).min(MAX_POLL_MS);
                } else {
                    // Not a 429: the socket, not the venue's limiter, failed.
                    // Drop it. A 429 keeps the client — the pool is fine, the
                    // cadence is what has to slow down.
                    match open_client(&host) {
                        Ok(c) => client = c,
                        Err(err) => {
                            let _ = ev_tx
                                .send(FeedEvent::Info(format!("poly rest client: {err}")))
                                .await;
                            return;
                        }
                    }
                }
            }
            Err(_) => {
                let lat_ms = started.elapsed().as_millis();
                let _ = ev_tx
                    .send(FeedEvent::Info(format!(
                        "poly rest poll timed out after {REQUEST_TIMEOUT_MS}ms lat_ms={lat_ms} ({} tokens); rebuilding client",
                        ids.len()
                    )))
                    .await;
                match open_client(&host) {
                    Ok(c) => client = c,
                    Err(err) => {
                        let _ = ev_tx
                            .send(FeedEvent::Info(format!("poly rest client: {err}")))
                            .await;
                        return;
                    }
                }
            }
        }

        // Wait out the interval. A *changed* token set (roll, promote,
        // demote, first subscribe) cuts the wait so the new round is fetched
        // immediately. An unchanged republish must not: the placeholder
        // poller is on a 300 s cadence, and the host re-publishes the same
        // set on every discovery tick.
        // Anchor cadence to request start so HTTP RTT does not stack on top of
        // `interval_ms`, while keeping a 50 ms floor against tight-loop bursts.
        let min_next = std::time::Instant::now() + Duration::from_millis(50);
        let mut deadline = (started + Duration::from_millis(interval_ms)).max(min_next);
        loop {
            let remain = deadline.saturating_duration_since(std::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(remain) => { break; }
                alive = urgency_changed(&mut urgency_rx) => {
                    if !alive {
                        // The kernel side is gone: keep the configured cadence.
                        urgency_rx = None;
                        continue;
                    }
                    let urgency = urgency_rx
                        .as_ref()
                        .map_or(PollUrgency::default(), |rx| *rx.borrow());
                    let next = tier_ms(&urgency_rx, &ws_healthy_rx);
                    let _ = ev_tx.try_send(FeedEvent::Info(format!(
                        "poly rest cadence urgency={} interval_ms={next}",
                        urgency_name(urgency)
                    )));
                    if !rate_limited && next < interval_ms {
                        interval_ms = next;
                        deadline = (started + Duration::from_millis(next)).max(min_next);
                    }
                }
                alive = ws_health_changed(&mut ws_healthy_rx) => {
                    if !alive {
                        ws_healthy_rx = None;
                    }
                    let ws_healthy = ws_healthy_rx.as_ref().is_some_and(|rx| *rx.borrow());
                    let next = tier_ms(&urgency_rx, &ws_healthy_rx);
                    let _ = ev_tx.try_send(FeedEvent::Info(format!(
                        "poly rest cadence ws_healthy={ws_healthy} interval_ms={next}"
                    )));
                    if !rate_limited && next < interval_ms {
                        interval_ms = next;
                        deadline = (started + Duration::from_millis(next)).max(min_next);
                    }
                }
                update = ctl_rx.recv() => match update {
                    Some(t) => {
                        if same_token_set(&tokens, &t) {
                            continue;
                        }
                        tokens = t;
                        break;
                    }
                    None => return,
                },
            }
        }
    }
}

// ── Compile-time cadence assertions ─────────────────────────────────────────

/// The engine's freshness budget has to stay well clear of the poll interval,
/// or a perfectly healthy poller reads to the engine as a dead feed. Checked at
/// compile time so an edit to either constant fails the build instead of waiting
/// to be noticed as "the bot stopped trading".
///
/// This pins the *shipped defaults* only: an operator who lowers
/// `--max-orderbook-stale-ms` below the poll interval can still starve the engine
/// (by design — that is their stated intent), and [`cadence_warning`] says so at
/// startup rather than letting the build forbid it.
const _: () = {
    assert!(
        DEFAULT_POLL_MS * 4 <= ENGINE_MAX_ORDERBOOK_STALE_MS,
        "the default poll interval must leave at least a 4x margin under the engine's \
         staleness budget"
    );
    assert!(
        MIN_POLL_MS < DEFAULT_POLL_MS,
        "the floor must not override the default"
    );
    assert!(
        MAX_POLL_MS > DEFAULT_POLL_MS,
        "the ceiling must not override the default"
    );
    assert!(MIN_POLL_MS > 0, "zero would be a busy loop, not a floor");
    assert!(
        RELAXED_POLL_MS * 4 <= ENGINE_MAX_ORDERBOOK_STALE_MS,
        "the relaxed cadence must stay well inside the engine's staleness budget"
    );
    assert!(
        CRITICAL_POLL_MS >= MIN_POLL_MS,
        "the critical cadence may not undercut the floor"
    );
};
