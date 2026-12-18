//! SDK WebSocket client lifecycle guardrails.
//!
//! The SDK spawns one connection task per client, plus a reconnection handler
//! that keeps the same `ConnectionManager` alive. The connection task only
//! re-checks whether its owner is gone at the top of an iteration, so a client
//! dropped while a dial is in flight wakes up, backs off, and dials again —
//! and with the default `ReconnectConfig` (`max_attempts: None`) it never stops.
//! Dropping a client is therefore not a way to stop it.
//!
//! Both bot WebSocket loops used to build a fresh client per reconnect attempt.
//! On a host where the endpoint does not resolve, every rebuild left one more
//! orphaned task retrying DNS forever on the shared blocking thread pool the
//! trading main loop also runs on.
//!
//! Two rules keep that bounded:
//!
//! * every client the bot builds carries [`bounded_config`], so its own retry
//!   budget ends after a short burst instead of never;
//! * each loop keeps one client and replaces it only once the SDK reports the
//!   connection is gone ([`is_exhausted`]), so the client count — and the task
//!   count it drags along — cannot grow with the number of reconnects.

use polymarket_client_sdk_v2::ws::config::Config;
use polymarket_client_sdk_v2::ws::connection::ConnectionState;
use std::time::Duration;

/// Dial attempts one client makes on its own before it gives up.
///
/// Enough to ride out a short blip (1 s + 2 s + 4 s + 8 s ≈ 15 s of retries).
/// Giving up is not going dark: the owning loop still rebuilds under its own
/// exponential backoff.
pub const MAX_ATTEMPTS: u32 = 4;

/// First retry step, pinned to the SDK default so the budget above stays
/// predictable.
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);

/// Retry ceiling. Lower than the SDK default of 60 s so an abandoned client
/// finishes its budget quickly instead of hibernating a minute between dials.
pub const MAX_BACKOFF: Duration = Duration::from_secs(8);

/// SDK client config with a finite reconnect budget and nothing else changed.
pub fn bounded_config() -> Config {
    let mut config = Config::default();
    config.reconnect.max_attempts = Some(MAX_ATTEMPTS);
    config.reconnect.initial_backoff = INITIAL_BACKOFF;
    config.reconnect.max_backoff = MAX_BACKOFF;
    config
}

/// Whether the SDK has stopped tracking a channel, which is the only state in
/// which a client is worth replacing. Everything else is still inside its own
/// retry budget and must be reused rather than duplicated.
pub fn is_exhausted(state: ConnectionState) -> bool {
    matches!(state, ConnectionState::Disconnected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clients_carry_a_finite_reconnect_budget() {
        let config = bounded_config();
        assert_eq!(config.reconnect.max_attempts, Some(MAX_ATTEMPTS));
        assert_eq!(config.reconnect.initial_backoff, INITIAL_BACKOFF);
        assert_eq!(config.reconnect.max_backoff, MAX_BACKOFF);
        assert!(
            config.reconnect.max_backoff < Duration::from_secs(60),
            "an abandoned client must finish its budget well before the SDK default"
        );
    }

    #[test]
    fn unrelated_sdk_settings_stay_at_their_defaults() {
        let config = bounded_config();
        let default = Config::default();
        assert_eq!(config.heartbeat_interval, default.heartbeat_interval);
        assert_eq!(config.heartbeat_timeout, default.heartbeat_timeout);
        assert_eq!(
            config.reconnect.backoff_multiplier,
            default.reconnect.backoff_multiplier
        );
    }

    #[test]
    fn only_a_disconnected_channel_justifies_a_new_client() {
        assert!(is_exhausted(ConnectionState::Disconnected));
        assert!(!is_exhausted(ConnectionState::Connecting));
        assert!(!is_exhausted(ConnectionState::Reconnecting { attempt: 1 }));
        assert!(!is_exhausted(ConnectionState::Connected {
            since: std::time::Instant::now()
        }));
    }
}
