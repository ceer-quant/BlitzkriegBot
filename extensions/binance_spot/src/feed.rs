//! Binance spot feed — raw `tokio-tungstenite` connection to the combined
//! `@trade` stream, parsed into per-asset spot ticks for the momentum filter.
//!
//! This is the loop that used to live inside `extensions/polymarket/src/feed.rs`
//! (`binance_spot_loop`). It has moved here so that Binance spot and Polymarket
//! are **two independent data sources** with independent feed tasks, independent
//! reconnect policies, and no shared channel.

use blitzkrieg_bk_contract::{MarketHost, SpotUpdate};
use futures_util::StreamExt;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// How long to wait before dialing Binance again after a transport blip.
const RECONNECT_PAUSE_SEC: u64 = 5;

/// Read-side idle timeout. If `read.next()` yields nothing (no frame, not even
/// a Ping/Pong) for this long, the socket is half-dead (proxy tunnel silent,
/// or the peer stopped forwarding). We break out and reconnect rather than
/// hanging forever — this is the fix for the 283 s / 39 s spot freezes.
const READ_IDLE_TIMEOUT_SEC: u64 = 20;

/// Silence longer than this is logged as a gap. Same shape as the old
/// `WS_SILENCE_LOG_MS` (3500 ms) — observation only, no behaviour change.
const WS_SILENCE_LOG_MS: u128 = 3_500;

/// Default endpoints, tried in order. `stream.binance.com` is geo-blocked
/// (HTTP 451) from several regions including Hong Kong cloud ranges, while the
/// market-data-only `data-stream.binance.vision` host serves the same public
/// `@trade` stream without that restriction.
const DEFAULT_WS_BASES: [&str; 2] = [
    "wss://stream.binance.com:9443/ws",
    "wss://data-stream.binance.vision/ws",
];

/// Comma-separated override of the endpoint list (`BK_BINANCE_WS_BASES`).
const ENV_WS_BASES: &str = "BK_BINANCE_WS_BASES";

/// Endpoint list from the override string, or the defaults when it is absent
/// or holds no usable entry. Entries are trimmed and lose any trailing `/`.
pub fn parse_ws_bases(raw: Option<&str>) -> Vec<String> {
    let parsed: Vec<String> = raw
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| s.starts_with("wss://") || s.starts_with("ws://"))
        .collect();
    if parsed.is_empty() {
        DEFAULT_WS_BASES.iter().map(|s| s.to_string()).collect()
    } else {
        parsed
    }
}

/// Full combined-stream URL for one endpoint base.
pub fn build_ws_url(base: &str, streams: &[String]) -> String {
    format!("{}/{}", base.trim_end_matches('/'), streams.join("/"))
}

/// Run the Binance spot feed loop forever. Each trade tick is forwarded to the
/// host via `MarketHost::on_spot` carrying the upstream trade stamp `T` as
/// `trade_time`, so downstream can measure `now_ms - trade_time` for staleness.
///
/// Endpoints are rotated: a failed dial (e.g. HTTP 451 geo-block) or a session
/// that ended without a single trade moves to the next endpoint at once, and the
/// reconnect pause is only taken after every endpoint has failed in a row.
pub async fn binance_spot_loop(host: std::sync::Arc<dyn MarketHost>, assets: Vec<String>) -> ! {
    let streams: Vec<String> = assets
        .iter()
        .map(|a| format!("{}@trade", a.to_lowercase() + "usdt"))
        .collect();
    let bases = parse_ws_bases(std::env::var(ENV_WS_BASES).ok().as_deref());

    let mut last_rx = std::time::Instant::now();
    let mut saw_trade = false;
    let mut idx: usize = 0;
    let mut dial_failures: usize = 0;
    loop {
        let url = build_ws_url(&bases[idx], &streams);
        let mut session_trades: u64 = 0;
        let mut connected = false;
        match crate::proxy::connect(&url).await {
            Ok((ws, _)) => {
                connected = true;
                dial_failures = 0;
                host.on_spot(SpotUpdate {
                    asset: "__connect__".into(),
                    price: Decimal::ZERO,
                    ts_ms: blitzkrieg_bk_contract::net::now_ms(),
                    trade_time: None,
                })
                .await;
                // Marker event so the host knows the socket (re)connected. The
                // engine ignores unknown assets in the spot buffer.
                tracing::info!(target: "binance_spot", endpoint = %bases[idx], "connected");
                let (_write, mut read) = ws.split();
                loop {
                    // READ-SIDE IDLE TIMEOUT: if no frame arrives within the
                    // budget, the socket is half-dead. Reconnect instead of
                    // hanging until the TCP stack times out (minutes).
                    let next = tokio::time::timeout(
                        Duration::from_secs(READ_IDLE_TIMEOUT_SEC),
                        read.next(),
                    );
                    match next.await {
                        Ok(Some(Ok(Message::Text(txt)))) => {
                            if let Some((symbol, price, trade_time)) = parse_binance_trade(&txt) {
                                let silence_ms = last_rx.elapsed().as_millis();
                                if saw_trade && silence_ms >= WS_SILENCE_LOG_MS {
                                    tracing::warn!(
                                        target: "binance_spot",
                                        "ws gap silence_ms={silence_ms} asset={symbol}"
                                    );
                                }
                                saw_trade = true;
                                session_trades += 1;
                                last_rx = std::time::Instant::now();
                                let asset = symbol
                                    .trim_end_matches("USDT")
                                    .trim_end_matches("USD")
                                    .to_string();
                                let now = blitzkrieg_bk_contract::net::now_ms();
                                host.on_spot(SpotUpdate {
                                    asset,
                                    price,
                                    ts_ms: now,
                                    trade_time: Some(trade_time),
                                })
                                .await;
                            }
                        }
                        Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => {}
                        Ok(Some(Ok(Message::Close(_)))) => {
                            tracing::warn!(
                                target: "binance_spot",
                                "ws close after {}ms silence",
                                last_rx.elapsed().as_millis()
                            );
                            break;
                        }
                        Ok(Some(Err(e))) => {
                            tracing::warn!(
                                target: "binance_spot",
                                "ws error: {e}"
                            );
                            break;
                        }
                        Ok(None) => {
                            // Stream ended cleanly.
                            break;
                        }
                        Err(_elapsed) => {
                            // Read idle timeout fired — socket half-dead.
                            tracing::warn!(
                                target: "binance_spot",
                                "read idle timeout after {READ_IDLE_TIMEOUT_SEC}s — reconnecting"
                            );
                            break;
                        }
                        Ok(Some(Ok(_))) => {}
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "binance_spot",
                    endpoint = %bases[idx],
                    "connect: {e}"
                );
                dial_failures += 1;
                idx = (idx + 1) % bases.len();
                if !dial_failures.is_multiple_of(bases.len()) {
                    // Another endpoint is still untried this round.
                    continue;
                }
            }
        }
        if connected && session_trades == 0 && bases.len() > 1 {
            // Connected but silent: do not stay pinned to a dead endpoint.
            idx = (idx + 1) % bases.len();
        }
        tokio::time::sleep(Duration::from_secs(RECONNECT_PAUSE_SEC)).await;
    }
}

/// Parse a Binance combined `@trade` payload into (symbol, price, trade_time).
/// Format: {"e":"trade","s":"BTCUSDT","p":"60000.00","T":1234567890,...}
pub fn parse_binance_trade(text: &str) -> Option<(String, Decimal, i64)> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("e").and_then(|e| e.as_str()) != Some("trade") {
        return None;
    }
    let symbol = v.get("s")?.as_str()?.to_string();
    let price = Decimal::from_str(v.get("p")?.as_str()?).ok()?;
    let trade_time = v.get("T")?.as_i64()?;
    Some((symbol, price, trade_time))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binance_trade_with_trade_time() {
        let msg = r#"{"e":"trade","s":"BTCUSDT","p":"60000.50","q":"0.01","T":1700000000000}"#;
        let (sym, px, t) = parse_binance_trade(msg).unwrap();
        assert_eq!(sym, "BTCUSDT");
        assert_eq!(px, Decimal::from_str("60000.50").unwrap());
        assert_eq!(t, 1_700_000_000_000);
    }

    #[test]
    fn ignores_non_trade_messages() {
        assert!(parse_binance_trade(r#"{"e":"24hrTicker","s":"BTCUSDT"}"#).is_none());
        assert!(parse_binance_trade("not json").is_none());
    }

    #[test]
    fn default_bases_put_geo_unrestricted_vision_host_second() {
        let b = parse_ws_bases(None);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], "wss://stream.binance.com:9443/ws");
        assert_eq!(b[1], "wss://data-stream.binance.vision/ws");
    }

    #[test]
    fn override_bases_are_trimmed_and_validated() {
        let b = parse_ws_bases(Some(" wss://a.example/ws/ , bogus,ws://b.example/ws "));
        assert_eq!(b, vec!["wss://a.example/ws", "ws://b.example/ws"]);
        // Nothing usable falls back to the defaults rather than an empty list.
        assert_eq!(parse_ws_bases(Some("bogus, ")), parse_ws_bases(None));
        assert_eq!(parse_ws_bases(Some("")), parse_ws_bases(None));
    }

    #[test]
    fn ws_url_joins_combined_streams() {
        let s = vec!["btcusdt@trade".to_string(), "ethusdt@trade".to_string()];
        assert_eq!(
            build_ws_url("wss://data-stream.binance.vision/ws/", &s),
            "wss://data-stream.binance.vision/ws/btcusdt@trade/ethusdt@trade"
        );
    }

    #[test]
    fn missing_trade_time_is_rejected() {
        // Binance trade frames always carry T; a frame without it is malformed.
        assert!(parse_binance_trade(r#"{"e":"trade","s":"BTCUSDT","p":"60000.50"}"#).is_none());
    }
}
