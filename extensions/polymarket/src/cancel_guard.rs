//! Per-token cancel-failure isolation gate and cancel latency telemetry.
//!
//! When a venue cancel fails on a known token, only replacement placements for
//! that same token are held (preventing the double-buy race without stalling
//! sibling markets). When a failed `venue_order_id` is unknown (e.g. an order
//! placed before process restart), the gate fails closed and holds all
//! placements for the current tick.

use std::collections::{HashMap, VecDeque};

/// Maximum tracked `venue_order_id -> token_id` mappings. Bounded so long-lived
/// processes never accumulate unbounded state.
const MAX_TRACKED_ORDER_TOKENS: usize = 2_048;

/// How long a single token's new placements are held after a failed cancel on
/// that token (unless cleared earlier by a successful cancel on that token).
pub(crate) const CANCEL_ISOLATION_COOLDOWN_MS: i64 = 2_000;

/// Rolling window size for venue cancel round-trip latency telemetry.
const CANCEL_LATENCY_WINDOW: usize = 128;

/// Emit a diagnostic warning when a single cancel or rolling P95 exceeds this
/// threshold (ms).
pub(crate) const CANCEL_LATENCY_WARN_MS: u64 = 100;

#[derive(Debug, Default)]
pub(crate) struct CancelIsolationGate {
    order_to_token: HashMap<String, String>,
    order_fifo: VecDeque<String>,
    blocked_tokens: HashMap<String, i64>,
    global_hold_this_tick: bool,
}

impl CancelIsolationGate {
    pub(crate) fn begin_tick(&mut self, now_ms: i64) {
        self.global_hold_this_tick = false;
        self.blocked_tokens.retain(|_, until| *until > now_ms);
    }

    pub(crate) fn register_placed(&mut self, venue_order_id: &str, token_id: &str) {
        if venue_order_id.is_empty() || token_id.is_empty() {
            return;
        }
        if !self.order_to_token.contains_key(venue_order_id) {
            self.order_fifo.push_back(venue_order_id.to_string());
        }
        self.order_to_token
            .insert(venue_order_id.to_string(), token_id.to_string());
        while self.order_to_token.len() > MAX_TRACKED_ORDER_TOKENS {
            if let Some(oldest) = self.order_fifo.pop_front() {
                self.order_to_token.remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub(crate) fn record_cancel_ok(&mut self, venue_order_id: &str) {
        if let Some(token_id) = self.order_to_token.remove(venue_order_id) {
            self.blocked_tokens.remove(&token_id);
        }
    }

    pub(crate) fn record_cancel_failed(&mut self, venue_order_id: &str, now_ms: i64) {
        if let Some(token_id) = self.order_to_token.get(venue_order_id).cloned() {
            self.blocked_tokens.insert(
                token_id,
                now_ms.saturating_add(CANCEL_ISOLATION_COOLDOWN_MS),
            );
        } else {
            self.global_hold_this_tick = true;
        }
    }

    pub(crate) fn is_globally_held(&self) -> bool {
        self.global_hold_this_tick
    }

    pub(crate) fn is_token_blocked(&self, token_id: &str, now_ms: i64) -> bool {
        if self.global_hold_this_tick {
            return true;
        }
        self.blocked_tokens
            .get(token_id)
            .is_some_and(|until| *until > now_ms)
    }
}

/// Rolling P50/P95 cancel round-trip latency tracker (ms).
#[derive(Debug, Default)]
pub(crate) struct CancelLatencyTracker {
    samples: VecDeque<u64>,
}

impl CancelLatencyTracker {
    pub(crate) fn record(&mut self, ms: u64) {
        if self.samples.len() >= CANCEL_LATENCY_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(ms);
    }

    pub(crate) fn p50_ms(&self) -> u64 {
        self.percentile(0.50)
    }

    pub(crate) fn p95_ms(&self) -> u64 {
        self.percentile(0.95)
    }

    fn percentile(&self, q: f64) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len() as f64 * q).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        sorted[idx]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_isolation_blocks_only_failed_token_and_preserves_siblings() {
        let mut gate = CancelIsolationGate::default();
        gate.register_placed("ord-a", "tok-a");
        gate.register_placed("ord-b", "tok-b");

        gate.begin_tick(1_000);
        gate.record_cancel_failed("ord-a", 1_000);

        assert!(!gate.is_globally_held());
        assert!(gate.is_token_blocked("tok-a", 1_000));
        assert!(!gate.is_token_blocked("tok-b", 1_000));

        // Successful cancel immediately clears the token block.
        gate.record_cancel_ok("ord-a");
        assert!(!gate.is_token_blocked("tok-a", 1_000));
    }

    #[test]
    fn cancel_isolation_fails_closed_for_unknown_order_and_expires_after_cooldown() {
        let mut gate = CancelIsolationGate::default();
        gate.register_placed("ord-a", "tok-a");

        // Unknown order id (e.g. pre-restart) holds globally for that tick only.
        gate.begin_tick(2_000);
        gate.record_cancel_failed("ord-unknown", 2_000);
        assert!(gate.is_globally_held());
        assert!(gate.is_token_blocked("tok-a", 2_000));

        // Next tick resets global hold.
        gate.begin_tick(2_500);
        assert!(!gate.is_globally_held());

        // Token block expires automatically after cooldown.
        gate.record_cancel_failed("ord-a", 3_000);
        assert!(gate.is_token_blocked("tok-a", 3_000 + CANCEL_ISOLATION_COOLDOWN_MS - 1));
        gate.begin_tick(3_000 + CANCEL_ISOLATION_COOLDOWN_MS);
        assert!(!gate.is_token_blocked("tok-a", 3_000 + CANCEL_ISOLATION_COOLDOWN_MS));
    }

    #[test]
    fn cancel_latency_tracker_computes_p50_and_p95() {
        let mut tracker = CancelLatencyTracker::default();
        for ms in 1..=100 {
            tracker.record(ms);
        }
        assert_eq!(tracker.p50_ms(), 50);
        assert_eq!(tracker.p95_ms(), 95);
    }
}
