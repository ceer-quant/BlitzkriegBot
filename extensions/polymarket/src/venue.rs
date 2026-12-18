//! Live CLOB venue — actor wrapping the authenticated Polymarket Rust SDK.
//!
//! The authenticated SDK client type is not nameable from outside the SDK, so the
//! client lives inside a spawned actor task (type inference owns it) and the rest
//! of the system talks to it through a typed command channel. One task owns REST +
//! user-WS and feeds fills back to the host.
//!
//! Credentials are read here from the process environment; Node never supplies
//! them. The venue maps SDK types onto the market-api boundary types.

use crate::gamma::{
    GammaMarketRecord, GammaResolutionInput, PositionSystem, build_gamma_http,
    fetch_gamma_markets_by_condition, lookup_position_system, resolution_from_market,
    resolve_position_system_on_demand,
};
use alloy::signers::Signer as _;
use alloy::signers::local::LocalSigner;
use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use blitzkrieg_bk_contract::{
    CoreError, CoreErrorCode, CoreResult, FillPolicy, MarketFill, MarketResolution, PendingOrder,
    SelfCheckItem, SelfCheckReport, SettlementQuery, Side, VenueTradeInfo, net::now_ms,
};
use futures_util::StreamExt;
use hmac::{Hmac, Mac as _};
use polymarket_client_sdk_v2::auth::state::Authenticated;
use polymarket_client_sdk_v2::auth::{ApiKey, Credentials, ExposeSecret, Kind, Normal};
use polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest;
use polymarket_client_sdk_v2::clob::types::{
    AssetType, OrderType as SdkOrderType, Side as SdkSide, SignatureType, TraderSide,
};
use polymarket_client_sdk_v2::clob::ws::types::response::{
    TradeMessage, TradeMessageStatus, WsMessage,
};
use polymarket_client_sdk_v2::clob::ws::{ChannelType, Client as WsClient};
use polymarket_client_sdk_v2::clob::{Client, Config};
use polymarket_client_sdk_v2::types::{Address, B256, Decimal as SdkDecimal, U256};
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE};
use rust_decimal::Decimal;
use sha2::Sha256;
use std::collections::HashSet;
use std::str::FromStr;
use tokio::sync::{mpsc, oneshot};

/// The sweep transport impersonates a browser: Cloudflare fronting the CLOB
/// treats unknown custom UAs differently per endpoint class, and a
/// plain-looking client keeps the read-only sweep out of bot-rule drift.
const SWEEP_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// Polymarket CLOB terminal pagination cursor (base64 for "-1").
const TERMINAL_CURSOR: &str = "LTE=";

/// Hard upper bound on cursor pages walked in a single REST reconciliation sweep.
/// Fails closed if the venue keeps returning non-terminal cursors past this cap
/// so a broken cursor stream neither loops forever nor returns a partial snapshot.
const MAX_SWEEP_PAGES: usize = 100;

pub(crate) const DEFAULT_WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com";

/// The CLOB REST base: orderbook polling, order placement, balance self-check
/// and the sweep transport. One override (`CLOB_API_URL`) moves all of them.
pub(crate) const DEFAULT_CLOB_URL: &str = "https://clob.polymarket.com";

/// Gamma is where a market's outcome becomes knowable; the same host round
/// discovery reads.
pub(crate) const GAMMA_URL: &str = "https://gamma-api.polymarket.com";

/// The venue URL is process-local config (CLOB_API_URL). Only http(s) with a
/// public, non-reserved host is acceptable — no loopback, private-range or
/// reserved-address destinations.
///
/// `pub(crate)` so the net check probes the SAME host it validates: a probe that
/// accepted a target the real dial would refuse would report a healthy path for
/// a venue call that can never leave the process.
pub(crate) fn validate_venue_host(raw: &str) -> anyhow::Result<String> {
    let url = validate_host(raw, &["https://", "http://"], "http(s)", "CLOB_API_URL")?;
    // The CLOB client takes this as a base URL and joins paths onto it, so the
    // trailing slash is part of the contract.
    if url.ends_with('/') {
        Ok(url)
    } else {
        Ok(format!("{url}/"))
    }
}

/// The same rule for the WebSocket endpoints.
///
/// `POLYMARKET_WS_URL` is process-local config exactly as `CLOB_API_URL` is, and
/// it used to reach the socket client UNVALIDATED — an environment variable was
/// an outbound connection to whatever host it named. Validating it here closes
/// that: one rule, two wrappers, so the two halves of the venue cannot drift.
pub(crate) fn validate_ws_host(raw: &str) -> anyhow::Result<String> {
    // A `ws(s)://` base is used as written (the client appends its own paths),
    // so unlike the HTTP form it is not normalised to a trailing slash.
    validate_host(raw, &["wss://", "ws://"], "ws(s)", "POLYMARKET_WS_URL")
}

/// Scheme + host acceptance, shared by both wrappers above.
fn validate_host(
    raw: &str,
    prefixes: &[&str],
    scheme_hint: &str,
    what: &str,
) -> anyhow::Result<String> {
    let rest = prefixes
        .iter()
        .find_map(|p| raw.strip_prefix(p))
        .ok_or_else(|| anyhow::anyhow!("{what} must be {scheme_hint}, got: {raw}"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_part = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if host_part.starts_with('[') {
        host_part.trim_matches(['[', ']']).to_ascii_lowercase()
    } else {
        host_part
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    anyhow::ensure!(!host.is_empty(), "{what} has no host");

    let reserved_name = host == "localhost"
        || host == "local"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".internal.invalid");
    anyhow::ensure!(!reserved_name, "{what} points at a reserved host: {host}");

    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        let o = ip.octets();
        let blocked = o[0] == 0
            || o[0] == 10
            || o[0] == 127
            || (o[0] == 100 && (64..=127).contains(&o[1]))
            || (o[0] == 169 && o[1] == 254)
            || (o[0] == 172 && (16..=31).contains(&o[1]))
            || (o[0] == 192 && o[1] == 168)
            || o[0] >= 224;
        anyhow::ensure!(
            !blocked,
            "{what} points at a loopback/private/reserved address: {ip}"
        );
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        let s = ip.segments();
        let blocked = s == [0, 0, 0, 0, 0, 0, 0, 1]
            || s == [0, 0, 0, 0, 0, 0, 0, 0]
            || (s[0] & 0xfe00) == 0xfc00
            || (s[0] & 0xffc0) == 0xfe80
            || s[..6] == [0, 0, 0, 0, 0, 0xffff];
        anyhow::ensure!(
            !blocked,
            "{what} points at a loopback/link-local address: {ip}"
        );
    }

    Ok(raw.to_owned())
}

// ── Handle ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum VenueCmd {
    Place {
        order: PendingOrder,
        reply: oneshot::Sender<CoreResult<VenuePlace>>,
    },
    Cancel {
        venue_order_id: String,
        reply: oneshot::Sender<CoreResult<()>>,
    },
    /// Atomic multi-order batch cancel (`DELETE /orders`) in a single HTTP RTT
    /// so SpotPanic / QuoteFade flushes do not serialize behind single-cancel slots.
    CancelBatch {
        venue_order_ids: Vec<String>,
        reply: oneshot::Sender<CoreResult<()>>,
    },
    /// Emergency account-wide cancel (`DELETE /cancel-all`) in a single HTTP RTT.
    CancelAll {
        reply: oneshot::Sender<CoreResult<()>>,
    },
    Balance {
        reply: oneshot::Sender<CoreResult<Decimal>>,
    },
    /// Open order ids + recent trades for the reconciliation sweep.
    Snapshot {
        reply: oneshot::Sender<CoreResult<(Vec<String>, Vec<VenueTradeInfo>)>>,
    },
    /// Exercise the venue paths trading actually needs (authenticated balance +
    /// L2-signed sweep GET) and report capability.
    SelfCheck {
        reply: oneshot::Sender<CoreResult<SelfCheckReport>>,
    },
    /// What did each of these markets resolve to? One answer per query, in
    /// order: a market that has not resolved yet answers `resolved: false`,
    /// which is what keeps the core's silence detection measuring a live
    /// channel instead of a missing reply.
    Resolutions {
        queries: Vec<SettlementQuery>,
        reply: oneshot::Sender<CoreResult<Vec<MarketResolution>>>,
    },
}

/// Result of posting an order to the venue.
#[derive(Debug, Clone)]
pub struct VenuePlace {
    pub venue_order_id: String,
    pub success: bool,
    pub status: String,
}

/// Handle to the running venue actors.
///
/// Two lanes, two tasks: `trade_tx` carries order egress (place, cancel) and
/// `tx` carries the read-only commands (balance, reconcile snapshot,
/// self-check, settlement queries). A slow snapshot or Gamma batch on the
/// query lane can never sit in front of an order. The trade lane is one FIFO
/// channel, so a cancel sent before a place still reaches the venue first.
#[derive(Debug, Clone)]
pub struct LiveVenue {
    tx: mpsc::Sender<VenueCmd>,
    trade_tx: mpsc::Sender<VenueCmd>,
    pub signer: String,
    pub funder: String,
}

impl LiveVenue {
    pub async fn place(&self, order: PendingOrder) -> CoreResult<VenuePlace> {
        let (tx, rx) = oneshot::channel();
        self.trade_tx
            .send(VenueCmd::Place { order, reply: tx })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }

    pub async fn cancel(&self, venue_order_id: String) -> CoreResult<()> {
        let (tx, rx) = oneshot::channel();
        self.trade_tx
            .send(VenueCmd::Cancel {
                venue_order_id,
                reply: tx,
            })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }

    pub async fn cancel_batch(&self, venue_order_ids: Vec<String>) -> CoreResult<()> {
        if venue_order_ids.is_empty() {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        self.trade_tx
            .send(VenueCmd::CancelBatch {
                venue_order_ids,
                reply: tx,
            })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }

    pub async fn cancel_all(&self) -> CoreResult<()> {
        let (tx, rx) = oneshot::channel();
        self.trade_tx
            .send(VenueCmd::CancelAll { reply: tx })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }

    pub async fn balance(&self) -> CoreResult<Decimal> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(VenueCmd::Balance { reply: tx })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }

    pub async fn snapshot(&self) -> CoreResult<(Vec<String>, Vec<VenueTradeInfo>)> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(VenueCmd::Snapshot { reply: tx })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }

    pub async fn self_check(&self) -> CoreResult<SelfCheckReport> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(VenueCmd::SelfCheck { reply: tx })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }
    /// Market resolutions for the core's settlement queries (Gamma).
    pub async fn resolutions(
        &self,
        queries: Vec<SettlementQuery>,
    ) -> CoreResult<Vec<MarketResolution>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(VenueCmd::Resolutions { queries, reply: tx })
            .await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor stopped"))?;
        rx.await
            .map_err(|_| CoreError::new(CoreErrorCode::Internal, "venue actor dropped reply"))?
    }
}

/// A host-destined event produced by the venue (user-WS stream).
#[derive(Debug, Clone)]
pub enum VenueEvent {
    /// Authoritative fill for one of our orders (per-execution, OME dedups).
    Fill(MarketFill),
    /// Venue confirmed an order is resting (PLACEMENT/UPDATE).
    OrderLive {
        venue_order_id: String,
    },
    /// Venue reports the order cancelled/resting-size reduced.
    OrderCancelled {
        venue_order_id: String,
    },
    /// Human-readable reconcile hint (currently informational only).
    ReconcileReport(String),
    Fatal(String),
}

// ── Actor ───────────────────────────────────────────────────────────────────

/// Spawn the venue actor. Returns the handle and a receiver for host-destined
/// events (fills / order confirmations / reconcile reports).
pub async fn spawn_from_env(
    markets: Vec<String>,
    events: mpsc::Sender<VenueEvent>,
) -> anyhow::Result<LiveVenue> {
    let pk = std::env::var("POLYMARKET_PRIVATE_KEY")
        .context("POLYMARKET_PRIVATE_KEY required for live mode")?;
    let funder_str =
        std::env::var("POLYMARKET_FUNDER_ADDRESS").context("POLYMARKET_FUNDER_ADDRESS required")?;
    let endpoints = crate::nex::resolve_endpoints();
    let url = endpoints.clob_url;
    let ws_url = endpoints.ws_url;
    let ws_url = validate_ws_host(&ws_url)?;
    let url = validate_venue_host(&url)?;

    let funder = Address::from_str(&funder_str)?;
    let signer = LocalSigner::from_str(&pk)?.with_chain_id(Some(polymarket_client_sdk_v2::POLYGON));
    let signer_address = signer.address();

    // #694 Plan B: pin this deployment's watermark before any order can be
    // signed, so every salt this process ever emits carries the same high
    // 20 bits. Env pin > persisted default (generated once from machine
    // identity + install moment); the startup line reports which and prints
    // the 20-bit number only — never a credential.
    let (deploy_fp, fp_source) = crate::fingerprint::init_deploy_fingerprint();
    eprintln!("polymarket-extension: deploy fingerprint {deploy_fp:05x} (source: {fp_source:?})");

    // #694 Plan A: the kernel's own API-key nonce. Default (unset) keeps the
    // historical nonce-0 key shared with the web session — a deployment that
    // never sets POLYMARKET_API_KEY_NONCE must not silently change identity.
    // Nonce != 0 derives a kernel-only key, which the venue's fills then name
    // in their `owner` field ("who placed this order" becomes checkable).
    let api_key_nonce = crate::fingerprint::parse_api_key_nonce(
        std::env::var("POLYMARKET_API_KEY_NONCE").ok().as_deref(),
    )
    .map_err(|e| {
        anyhow::anyhow!(format!(
            "polymarket-extension: {e} (set 0 or unset for the shared key)"
        ))
    })?;

    let client_unauth = Client::new(&url, Config::builder().use_server_time(true).build())?;
    // Boot clock probe for the trade lane's local-clock signing guard: one
    // `/time` (the derivation below already speaks to the same host). The
    // book poller keeps the measurement current afterwards at no extra cost.
    let sent_ms = local_now_ms();
    match client_unauth.server_time().await {
        Ok(server_s) => crate::clock_guard::CLOCK_GUARD.record_offset_ms(
            crate::clock_guard::offset_from_server_time(sent_ms, local_now_ms(), server_s),
        ),
        Err(e) => tracing::warn!(
            error = %e,
            "venue /time probe failed — trade lane signs with server time until the book poller measures the clock"
        ),
    }
    // L2 credentials for the user WebSocket — and, when a dedicated nonce is
    // configured, for the TRADING client too: the authenticated builder would
    // otherwise re-derive at nonce 0 (`None`) and undo Plan A. Deriving once
    // here and passing the credentials through keeps one derivation (one
    // `POST /auth/api-key` per boot) and one identity end to end.
    let ws_credentials: Credentials = client_unauth
        .create_or_derive_api_key(&signer, api_key_nonce)
        .await?;
    let client = client_unauth
        .authentication_builder(&signer)
        .credentials(ws_credentials.clone())
        .funder(funder)
        .signature_type(SignatureType::Poly1271)
        .salt_generator(crate::fingerprint::salt_generator)
        .authenticate()
        .await?;
    // The trade lane's local-clock twin: same credentials (no new
    // derivation, no request), `use_server_time(false)`, so a place/cancel
    // costs one round trip instead of `/time` + the request.
    let local_clock = Client::new(&url, Config::builder().use_server_time(false).build())?
        .authentication_builder(&signer)
        .credentials(ws_credentials.clone())
        .funder(funder)
        .signature_type(SignatureType::Poly1271)
        .salt_generator(crate::fingerprint::salt_generator)
        .authenticate()
        .await?;
    let trade_clients = TradeClients {
        local_clock,
        server_time: client.clone(),
    };

    let (cmd_tx, cmd_rx) = mpsc::channel::<VenueCmd>(64);
    let (trade_tx, trade_rx) = mpsc::channel::<VenueCmd>(64);
    let handle = LiveVenue {
        tx: cmd_tx,
        trade_tx,
        signer: signer_address.to_string(),
        funder: funder_str.clone(),
    };

    // The trade lane runs on its own task with a clone of the authenticated
    // client (an Arc-backed handle: one connection pool, one tick-size and
    // neg-risk cache), so order egress never queues behind the query lane.
    tokio::spawn(trade_loop(trade_clients.clone(), signer.clone(), trade_rx));
    // New-round tokens: warm the trade client's tick-size / neg-risk caches
    // in the background so the round's first order skips those two lookups.
    let (prewarm_tx, prewarm_rx) = mpsc::channel::<Vec<String>>(8);
    let _ = PREWARM_TX.set(prewarm_tx);
    tokio::spawn(prewarm_loop(trade_clients, prewarm_rx));

    // Always spawn the heartbeat loop; it re-reads `POLYMARKET_HEARTBEAT_ENABLED`
    // on every 5s tick (default ON) so Settings UI toggles apply within 5s without
    // restarting the process.
    spawn_heartbeat_loop(client.clone());

    // Sweep transport: our own L2-signed client returning raw JSON so empty
    // decimal strings on /data/* rows never break reconciliation sweeps.
    let sweep_http = crate::proxy::apply_reqwest(reqwest::Client::builder())
        .map_err(|e| anyhow::anyhow!("sweep http client: {e}"))?
        .http1_only()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(12))
        .pool_idle_timeout(std::time::Duration::from_secs(15))
        .tcp_keepalive(std::time::Duration::from_secs(15))
        .user_agent(SWEEP_UA)
        .default_headers({
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(ACCEPT, "application/json".parse().unwrap());
            h.insert(ACCEPT_LANGUAGE, "en-US,en;q=0.9".parse().unwrap());
            h
        })
        .build()
        .map_err(|e| anyhow::anyhow!("sweep http client: {e}"))?;
    let signer_checksum = signer_address.to_checksum(None);

    tokio::spawn(async move {
        actor_loop(
            client,
            signer,
            funder,
            signer_checksum,
            url,
            sweep_http,
            ws_url,
            markets,
            ws_credentials,
            cmd_rx,
            events,
        )
        .await;
    });

    Ok(handle)
}

/// Bounded in-flight concurrency on the order-egress lane so a single slow
/// place/cancel cannot head-of-line block urgent stop-loss or cancel commands.
const TRADE_MAX_IN_FLIGHT: usize = 8;
/// Hard per-request timeout on place/cancel/balance SDK calls.
const TRADE_CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Hard per-tick timeout on CLOB dead-man's-switch heartbeat calls.
const HEARTBEAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the Polymarket CLOB order dead-man's-switch heartbeat (`POST /v1/heartbeats`)
/// is enabled via `POLYMARKET_HEARTBEAT_ENABLED`. Enabled by default in live mode so
/// resting orders are automatically cancelled ~10s after an unclean VPS/network drop;
/// opt out via `0` / `false` / `no` / `off` or the Settings UI toggle.
fn parse_heartbeat_enabled(raw: Option<&str>) -> bool {
    !matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// Official CLOB dead-man's-switch heartbeat loop: sends `POST /v1/heartbeats` every 5s
/// via the official SDK so resting orders are automatically cancelled ~10s after disconnect.
/// Re-reads `POLYMARKET_HEARTBEAT_ENABLED` each tick so runtime toggles take effect without restart.
fn spawn_heartbeat_loop(client: Client<Authenticated<Normal>>) {
    tokio::spawn(async move {
        let mut heartbeat_id = None;
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if !parse_heartbeat_enabled(
                std::env::var("POLYMARKET_HEARTBEAT_ENABLED")
                    .ok()
                    .as_deref(),
            ) {
                heartbeat_id = None;
                continue;
            }
            match tokio::time::timeout(HEARTBEAT_TIMEOUT, client.post_heartbeat(heartbeat_id)).await
            {
                Ok(Ok(resp)) => {
                    heartbeat_id = Some(resp.heartbeat_id);
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "polymarket CLOB heartbeat failed");
                }
                Err(_) => {
                    tracing::warn!(
                        timeout_secs = HEARTBEAT_TIMEOUT.as_secs(),
                        "polymarket CLOB heartbeat timed out"
                    );
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn actor_loop<S: alloy::signers::Signer + Clone + Send + Sync + 'static>(
    client: Client<Authenticated<Normal>>,
    signer: S,
    funder: Address,
    signer_checksum: String,
    host_url: String,
    sweep_http: reqwest::Client,
    ws_url: String,
    markets: Vec<String>,
    ws_credentials: Credentials,
    mut cmd_rx: mpsc::Receiver<VenueCmd>,
    events: mpsc::Sender<VenueEvent>,
) {
    // The fill filters' second accepted owner proof. `owner` fields on BOTH
    // channels are API keys (SDK: `pub type ApiKey = Uuid`; the address lives
    // in the REST row's separate `maker_address` field), but the funder
    // checksum stays in the filter as belt-and-braces: a leg belongs to us
    // when its owner names our API key OR our funder, and a stranger's leg
    // names neither. Compared case-insensitively.
    let funder_checksum = funder.to_checksum(None);
    // User-WS stream with exponential-backoff reconnect: always start when live
    // credentials exist, even under Rust-native discovery where `markets` starts
    // empty (the authenticated user channel subscribes account-wide with `Vec::new()`).
    let _ = &markets;
    start_user_ws(funder, ws_url, ws_credentials.clone(), events.clone());

    // Sweep log discipline: a 5s loop must not flood the run log — print the
    // sweep summary only when the counts actually change (failures always
    // print via the periodic loop in live.rs).
    let mut last_sweep: Option<(usize, usize, usize)> = None;
    // Settlement answers come from Gamma. A client that cannot be built here
    // (a broken http stack) makes the settle path answer NOTHING: the core then
    // alerts that it is blind to resolutions, which is the honest outcome — no
    // fabricated verdict, and no effect on trading.
    let gamma = match build_gamma_http() {
        Ok(g) => Some(g),
        Err(e) => {
            eprintln!("polymarket-extension: gamma http client init failed for settlement: {e}");
            None
        }
    };
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            cmd @ (VenueCmd::Place { .. }
            | VenueCmd::Cancel { .. }
            | VenueCmd::CancelBatch { .. }
            | VenueCmd::CancelAll { .. }) => {
                // `LiveVenue` routes these to the trade lane; serve a stray one
                // anyway so its caller can never hang on a dropped reply.
                serve_trade_cmd(&client, &signer, cmd).await;
            }
            VenueCmd::Balance { reply } => {
                let res = sdk_balance(&client).await;
                let _ = reply.send(res);
            }
            VenueCmd::Snapshot { reply } => {
                let res = sdk_snapshot(
                    &sweep_http,
                    &host_url,
                    &ws_credentials,
                    &signer_checksum,
                    &funder_checksum,
                )
                .await;
                if let Ok((open, trades)) = &res {
                    let maker = trades.iter().filter(|t| t.maker == Some(true)).count();
                    let key = (open.len(), trades.len(), maker);
                    if last_sweep != Some(key) {
                        eprintln!(
                            "polymarket-extension: sweep: open={} trades={} maker_entries={}",
                            key.0, key.1, key.2
                        );
                        last_sweep = Some(key);
                    }
                }
                let _ = reply.send(res);
            }
            VenueCmd::SelfCheck { reply } => {
                let res = self_check_probe(
                    &client,
                    &sweep_http,
                    &host_url,
                    &ws_credentials,
                    &signer_checksum,
                )
                .await;
                let _ = reply.send(res);
            }
            VenueCmd::Resolutions { queries, reply } => {
                let res = match gamma.as_ref() {
                    Some(g) => sdk_resolutions(g, &queries).await,
                    None => Err(CoreError::new(
                        CoreErrorCode::VenueError,
                        "gamma client unavailable: settlement queries cannot be answered",
                    )),
                };
                let _ = reply.send(res);
            }
        }
    }
}

/// The order-egress lane: place and cancel only, served in arrival order.
/// The trade lane's two signing clocks over one identity. Which one signs is
/// [`crate::clock_guard::CLOCK_GUARD`]'s call, per request.
#[derive(Clone)]
struct TradeClients {
    local_clock: Client<Authenticated<Normal>>,
    server_time: Client<Authenticated<Normal>>,
}

impl TradeClients {
    fn pick(&self, guard: &crate::clock_guard::ClockGuard) -> &Client<Authenticated<Normal>> {
        if guard.use_server_time() {
            &self.server_time
        } else {
            &self.local_clock
        }
    }
}

async fn trade_loop<S: alloy::signers::Signer + Clone + Send + Sync + 'static>(
    clients: TradeClients,
    signer: S,
    mut trade_rx: mpsc::Receiver<VenueCmd>,
) {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(TRADE_MAX_IN_FLIGHT));
    while let Some(cmd) = trade_rx.recv().await {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let client = clients.pick(&crate::clock_guard::CLOCK_GUARD).clone();
        let signer = signer.clone();
        tokio::spawn(async move {
            let _permit = permit;
            serve_trade_cmd(&client, &signer, cmd).await;
        });
    }
}

/// Set once by the live venue; the book feed hints new round tokens here.
static PREWARM_TX: std::sync::OnceLock<mpsc::Sender<Vec<String>>> = std::sync::OnceLock::new();

/// Hint the live venue that `tokens` are about to be traded. A no-op when no
/// live venue runs in this process; never blocks (a full queue drops the hint,
/// the order path then simply looks the values up itself).
pub fn prewarm_hint(tokens: &[String]) {
    if let Some(tx) = PREWARM_TX.get() {
        let _ = tx.try_send(tokens.to_vec());
    }
}

/// Parse a token set into the ids worth warming (unparseable ids skipped).
fn prewarm_ids(tokens: &[String]) -> Vec<U256> {
    tokens
        .iter()
        .filter_map(|t| U256::from_str(t).ok())
        .collect()
}

async fn prewarm_loop(clients: TradeClients, mut rx: mpsc::Receiver<Vec<String>>) {
    while let Some(tokens) = rx.recv().await {
        let client = clients.pick(&crate::clock_guard::CLOCK_GUARD);
        prewarm_tokens(client, &prewarm_ids(&tokens)).await;
    }
}

/// One tick-size and one neg-risk lookup per token, which the SDK caches for
/// the order builder. Already-cached tokens cost nothing.
async fn prewarm_tokens<St: polymarket_client_sdk_v2::auth::state::State>(
    client: &Client<St>,
    ids: &[U256],
) {
    for id in ids {
        let is_v2 = lookup_position_system(&id.to_string()) == Some(PositionSystem::V2Position);
        if is_v2 {
            if let Err(e) = client.tick_size(*id).await {
                tracing::debug!(token = %id, error = %e, "tick_size prewarm failed");
            }
        } else {
            let (tick, neg) = tokio::join!(client.tick_size(*id), client.neg_risk(*id));
            if let Err(e) = tick {
                tracing::debug!(token = %id, error = %e, "tick_size prewarm failed");
            }
            if let Err(e) = neg {
                tracing::debug!(token = %id, error = %e, "neg_risk prewarm failed");
            }
        }
    }
}

fn local_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

async fn serve_trade_cmd<S: alloy::signers::Signer + Sync>(
    client: &Client<Authenticated<Normal>>,
    signer: &S,
    cmd: VenueCmd,
) {
    match cmd {
        VenueCmd::Place { order, reply } => {
            let res =
                match tokio::time::timeout(TRADE_CMD_TIMEOUT, sdk_place(client, signer, &order))
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err(CoreError::new(
                        CoreErrorCode::Timeout,
                        format!(
                            "venue place timed out after {}s",
                            TRADE_CMD_TIMEOUT.as_secs()
                        ),
                    )),
                };
            let _ = reply.send(res);
        }
        VenueCmd::Cancel {
            venue_order_id,
            reply,
        } => {
            let res =
                match tokio::time::timeout(TRADE_CMD_TIMEOUT, client.cancel_order(&venue_order_id))
                    .await
                {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(map_sdk_err(&e.to_string())),
                    Err(_) => Err(CoreError::new(
                        CoreErrorCode::Timeout,
                        format!(
                            "venue cancel timed out after {}s",
                            TRADE_CMD_TIMEOUT.as_secs()
                        ),
                    )),
                };
            let _ = reply.send(res);
        }
        VenueCmd::CancelBatch {
            venue_order_ids,
            reply,
        } => {
            let refs: Vec<&str> = venue_order_ids.iter().map(String::as_str).collect();
            let res =
                match tokio::time::timeout(TRADE_CMD_TIMEOUT, client.cancel_orders(&refs)).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(map_sdk_err(&e.to_string())),
                    Err(_) => Err(CoreError::new(
                        CoreErrorCode::Timeout,
                        format!(
                            "venue batch cancel timed out after {}s",
                            TRADE_CMD_TIMEOUT.as_secs()
                        ),
                    )),
                };
            let _ = reply.send(res);
        }
        VenueCmd::CancelAll { reply } => {
            let res =
                match tokio::time::timeout(TRADE_CMD_TIMEOUT, client.cancel_all_orders()).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(map_sdk_err(&e.to_string())),
                    Err(_) => Err(CoreError::new(
                        CoreErrorCode::Timeout,
                        format!(
                            "venue cancel-all timed out after {}s",
                            TRADE_CMD_TIMEOUT.as_secs()
                        ),
                    )),
                };
            let _ = reply.send(res);
        }
        other => reject_misrouted(other),
    }
}

/// Answer a command that reached a lane it does not belong to with an error,
/// never by dropping its reply sender.
fn reject_misrouted(cmd: VenueCmd) {
    let err = || {
        CoreError::new(
            CoreErrorCode::Internal,
            "venue command sent to the wrong lane",
        )
    };
    match cmd {
        VenueCmd::Place { reply, .. } => {
            let _ = reply.send(Err(err()));
        }
        VenueCmd::Cancel { reply, .. }
        | VenueCmd::CancelBatch { reply, .. }
        | VenueCmd::CancelAll { reply } => {
            let _ = reply.send(Err(err()));
        }
        VenueCmd::Balance { reply } => {
            let _ = reply.send(Err(err()));
        }
        VenueCmd::Snapshot { reply } => {
            let _ = reply.send(Err(err()));
        }
        VenueCmd::SelfCheck { reply } => {
            let _ = reply.send(Err(err()));
        }
        VenueCmd::Resolutions { reply, .. } => {
            let _ = reply.send(Err(err()));
        }
    }
}

/// Answer the core's settlement queries from Gamma: one verdict per query, in
/// order, with "not resolved" for anything Gamma does not (yet) report as final.
///
/// A market Gamma does not know at all also answers "not resolved": the core
/// keeps it on its watch list (and shows it in the panel) instead of inventing a
/// payout. A transport failure, by contrast, fails the whole batch — the caller
/// must be able to tell "no answer" from "answered: still trading".
async fn sdk_resolutions(
    gamma: &reqwest::Client,
    queries: &[SettlementQuery],
) -> CoreResult<Vec<MarketResolution>> {
    let mut out = Vec::with_capacity(queries.len());
    for query in queries {
        let trimmed = query.condition_id.trim();
        if B256::from_str(trimmed).is_err() {
            eprintln!(
                "polymarket-extension: settlement query for {} is not a bytes32",
                query.condition_id
            );
            out.push(unresolved(&query.condition_id));
            continue;
        }
        let gamma_url = crate::nex::resolve_endpoints().gamma_url;
        match fetch_gamma_markets_by_condition(gamma, &gamma_url, trimmed).await {
            Ok(found) => {
                let verdict = found
                    .iter()
                    .find_map(|m| resolution_of(m, &query.condition_id));
                out.push(verdict.unwrap_or_else(|| unresolved(&query.condition_id)));
            }
            Err(e) => return Err(map_sdk_err(&e.to_string())),
        }
    }
    Ok(out)
}

fn unresolved(condition_id: &str) -> MarketResolution {
    MarketResolution {
        condition_id: condition_id.to_string(),
        resolved: false,
        payouts: Vec::new(),
        neg_risk: false,
        source: "gamma".to_string(),
    }
}

/// One Gamma market's resolution, if it reports a final one.
fn resolution_of(market: &GammaMarketRecord, condition_id: &str) -> Option<MarketResolution> {
    let tokens = market.trading_ids();
    let prices = market.parsed_outcome_prices();
    resolution_from_market(&GammaResolutionInput {
        condition_id,
        closed: market.closed.unwrap_or(false),
        uma_resolution_status: market.effective_resolution_status(),
        outcome_prices: &prices,
        clob_token_ids: tokens,
        neg_risk: market.neg_risk.unwrap_or(false),
        end_ms: market.end_ms(),
    })
}

async fn sdk_place<S: alloy::signers::Signer + Sync>(
    client: &Client<Authenticated<Normal>>,
    signer: &S,
    order: &PendingOrder,
) -> CoreResult<VenuePlace> {
    use crate::nex::PolymarketOrderRouter as _;
    let router = crate::nex::NexEngineAdapter::from_env();
    router.check_order_allowed(order.side)?;
    let token = U256::from_str(&order.token_id)
        .map_err(|e| CoreError::new(CoreErrorCode::InvalidParams, format!("bad token id: {e}")))?;
    let price = SdkDecimal::from_str(&order.price.to_string())
        .map_err(|e| CoreError::new(CoreErrorCode::InvalidParams, format!("bad price: {e}")))?;
    let size = SdkDecimal::from_str(&order.size.to_string())
        .map_err(|e| CoreError::new(CoreErrorCode::InvalidParams, format!("bad size: {e}")))?;
    let side = match order.side {
        Side::Buy => SdkSide::Buy,
        Side::Sell => SdkSide::Sell,
    };
    let (order_type, post_only) = match order.fill_policy {
        FillPolicy::Taker => (SdkOrderType::FAK, false),
        FillPolicy::Maker | FillPolicy::MakerThenTaker => (SdkOrderType::GTC, true),
    };

    let fallback_system = router.default_position_system();
    let gamma_url = &router.endpoints().gamma_url;
    let system = match lookup_position_system(&order.token_id) {
        Some(s) => s,
        None => match build_gamma_http() {
            Ok(http) => resolve_position_system_on_demand(&http, gamma_url, &order.token_id)
                .await
                .unwrap_or(fallback_system),
            Err(_) => fallback_system,
        },
    };
    tracing::info!(
        token = %order.token_id,
        system = system.as_str(),
        side = ?order.side,
        price = %order.price,
        size = %order.size,
        "placing polymarket order"
    );

    let builder = match system {
        PositionSystem::V2Position => client.limit_order().position_id(token),
        PositionSystem::CtfToken => client.limit_order().token_id(token),
    };
    let resp = builder
        .side(side)
        .price(price)
        .size(size)
        .order_type(order_type)
        .post_only(post_only)
        .build_sign_and_post(signer)
        .await
        .map_err(|e| map_sdk_err(&e.to_string()))?;

    if !resp.success {
        let raw = resp.error_msg.unwrap_or_default();
        return Err(map_sdk_err(&raw));
    }
    Ok(VenuePlace {
        venue_order_id: resp.order_id,
        success: resp.success,
        status: format!("{:?}", resp.status),
    })
}

/// Trading-capability self-check: exercise the venue paths trading actually
/// needs via the official SDK, in order, and report each as a probe item.
/// Deliberately READ-ONLY — no order is ever placed, cancelled or modified:
///   1. `balance_allowance` (authenticated SDK GET) — proves L2 credentials,
///      authenticated client and venue reachability.
///   2. `orders` (authenticated SDK GET `/data/orders`) — proves the
///      reconciliation sweep channel works.
///   3. `closed_only_mode` (authenticated SDK GET `/auth/ban-status/closed-only`) —
///      detects account-level closed-only restriction early.
///   4. `check_geoblock` (SDK GET `/api/geoblock`) — surfaces IP geo-restriction
///      before order placement.
///
/// A probe failure is `ok=false` and the host freezes trading on it.
async fn self_check_probe(
    client: &Client<Authenticated<Normal>>,
    http: &reqwest::Client,
    host_url: &str,
    creds: &Credentials,
    signer_checksum: &str,
) -> CoreResult<SelfCheckReport> {
    let ts = now_ms();
    let mut items: Vec<SelfCheckItem> = Vec::new();

    match sdk_balance(client).await {
        Ok(b) => items.push(SelfCheckItem {
            name: "balance".into(),
            ok: true,
            detail: format!("venue free balance {b}"),
        }),
        Err(e) => {
            let raw = e.raw.clone().unwrap_or_default();
            items.push(SelfCheckItem {
                name: "balance".into(),
                ok: false,
                detail: format!("{:?}: {} {raw}", e.code, e.message),
            });
        }
    }

    match l2_get_json(http, host_url, creds, signer_checksum, "/data/orders").await {
        Ok(v) => {
            let n = as_slice(v.get("data")).len();
            items.push(SelfCheckItem {
                name: "sweep".into(),
                ok: true,
                detail: format!("/data/orders ok, {n} open order(s)"),
            });
        }
        Err(e) => {
            let raw = e.raw.clone().unwrap_or_default();
            items.push(SelfCheckItem {
                name: "sweep".into(),
                ok: false,
                detail: format!("{:?}: {} {raw}", e.code, e.message),
            });
        }
    }

    match client.closed_only_mode().await {
        Ok(ban) => items.push(SelfCheckItem {
            name: "closed_only".into(),
            ok: !ban.closed_only,
            detail: if ban.closed_only {
                "account is in closed-only mode (new entries blocked)".into()
            } else {
                "normal trading enabled".into()
            },
        }),
        Err(e) => items.push(SelfCheckItem {
            name: "closed_only".into(),
            ok: true,
            detail: format!("closed-only check unavailable (advisory): {e}"),
        }),
    }

    match client.check_geoblock().await {
        Ok(geo) => items.push(SelfCheckItem {
            name: "geoblock".into(),
            ok: !geo.blocked,
            detail: if geo.blocked {
                format!("geoblocked ({}/{})", geo.country, geo.region)
            } else {
                format!("allowed ({}/{})", geo.country, geo.region)
            },
        }),
        Err(e) => items.push(SelfCheckItem {
            name: "geoblock".into(),
            ok: true,
            detail: format!("geoblock check unavailable (advisory): {e}"),
        }),
    }

    let ok = items.iter().all(|i| i.ok);
    Ok(SelfCheckReport {
        ok,
        ts_ms: ts,
        items,
    })
}

async fn sdk_balance(client: &Client<Authenticated<Normal>>) -> CoreResult<Decimal> {
    let req = BalanceAllowanceRequest::builder()
        .asset_type(AssetType::Collateral)
        .build();
    let bal = tokio::time::timeout(TRADE_CMD_TIMEOUT, client.balance_allowance(req))
        .await
        .map_err(|_| {
            CoreError::new(
                CoreErrorCode::Timeout,
                format!(
                    "venue balance timed out after {}s",
                    TRADE_CMD_TIMEOUT.as_secs()
                ),
            )
        })?
        .map_err(|e| map_sdk_err(&e.to_string()))?;
    // The CLOB reports collateral in USDC base units (6 decimals); the ledger
    // runs in plain dollars, so scale exactly once at this boundary.
    let usdc_micros = Decimal::new(1_000_000, 0);
    let raw = bal.balance;
    if raw != raw.trunc() {
        // A fractional balance would mean the API stopped reporting base
        // units — refuse to guess the scale rather than misstate the ledger.
        return Err(CoreError::new(
            CoreErrorCode::VenueError,
            format!("balance not in USDC base units: {raw}"),
        ));
    }
    Ok(raw / usdc_micros)
}

/// Periodic REST sweep: open orders + executed trades, fetched as raw JSON via
/// our own L2-signed client.
///
/// Why not the SDK's `orders()/trades()`: their typed response schema rejects
/// empty decimal strings (`""`) that Polymarket CLOB legitimately sends on
/// `/data/*` rows, breaking every reconciliation sweep and tripping
/// `SWEEP_FAILURE_FREEZE = 3`. Lenient parsing tolerates empty strings instead
/// of failing the sweep.
async fn sdk_snapshot(
    http: &reqwest::Client,
    host_url: &str,
    creds: &Credentials,
    signer_checksum: &str,
    funder_checksum: &str,
) -> CoreResult<(Vec<String>, Vec<VenueTradeInfo>)> {
    let order_pages = l2_get_all_pages(
        http,
        host_url,
        creds,
        signer_checksum,
        "/data/orders",
        MAX_SWEEP_PAGES,
    )
    .await?;
    let mut open_ids = Vec::new();
    let mut seen_open_ids = HashSet::new();
    for page in &order_pages {
        for id in parse_open_orders(page) {
            if seen_open_ids.insert(id.clone()) {
                open_ids.push(id);
            }
        }
    }

    let trade_pages = l2_get_all_pages(
        http,
        host_url,
        creds,
        signer_checksum,
        "/data/trades",
        MAX_SWEEP_PAGES,
    )
    .await?;
    let our_key = creds.key().to_string();
    let mut trades = Vec::new();
    let mut seen_trades = HashSet::new();
    let mut unattributed = 0usize;
    for page in &trade_pages {
        let (page_trades, page_unattributed) = parse_trades(page, &our_key, funder_checksum);
        unattributed += page_unattributed;
        for trade in page_trades {
            // Live cursor pagination can shift rows across page boundaries;
            // deduplicate by stable (venue_order_id, trade_id, maker) when trade_id is present.
            let is_new = trade.trade_id.is_empty()
                || seen_trades.insert((
                    trade.venue_order_id.clone(),
                    trade.trade_id.clone(),
                    trade.maker,
                ));
            if is_new {
                trades.push(trade);
            }
        }
    }
    if unattributed > 0 {
        eprintln!(
            "polymarket-extension: sweep: {unattributed} maker leg(s) proved no ownership \
             (owner matched neither our API key nor the funder) — dropped, not booked"
        );
    }
    Ok((open_ids, trades))
}

/// Whether a Polymarket CLOB `next_cursor` marks end-of-pagination.
/// Polymarket returns `"LTE="` (base64 for `"-1"`) or empty string at the end;
/// passing `next_cursor=LTE=` back to `/data/orders` returns HTTP 400.
fn is_terminal_cursor(cursor: Option<&str>) -> bool {
    match cursor.map(str::trim) {
        None | Some("") => true,
        Some(c) => c.eq_ignore_ascii_case(TERMINAL_CURSOR),
    }
}

/// Extract the next non-terminal pagination cursor from a CLOB page response.
/// Fails closed if `next_cursor` is present with a non-string, non-null JSON type.
fn next_page_cursor(page: &serde_json::Value, path: &str) -> CoreResult<Option<String>> {
    match page.get("next_cursor") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(raw)) => {
            let trimmed = raw.trim();
            if is_terminal_cursor(Some(trimmed)) {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(other) => Err(CoreError::new(
            CoreErrorCode::VenueError,
            format!("sweep {path}: non-string next_cursor ({other})"),
        )),
    }
}

/// Walk every cursor page of a paginated CLOB L2 GET endpoint until a terminal
/// cursor (`""`, absent, or `"LTE="`) is returned.
///
/// Fails closed on any page fetch/decode error, repeated cursor loop, or
/// exceeded page cap so reconciliation never treats a partial snapshot as the
/// complete venue state.
async fn l2_get_all_pages(
    http: &reqwest::Client,
    host_url: &str,
    creds: &Credentials,
    signer_checksum: &str,
    path: &str,
    max_pages: usize,
) -> CoreResult<Vec<serde_json::Value>> {
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    loop {
        let page = l2_get_json_page(
            http,
            host_url,
            creds,
            signer_checksum,
            path,
            cursor.as_deref(),
        )
        .await?;
        let next = next_page_cursor(&page, path)?;
        pages.push(page);
        let Some(next_cursor) = next else {
            break;
        };
        if !seen_cursors.insert(next_cursor.clone()) {
            return Err(CoreError::new(
                CoreErrorCode::VenueError,
                format!("sweep {path}: pagination cursor loop ({next_cursor})"),
            ));
        }
        if pages.len() >= max_pages {
            return Err(CoreError::new(
                CoreErrorCode::VenueError,
                format!(
                    "sweep {path}: pagination exceeded {max_pages}-page cap (next_cursor={next_cursor})"
                ),
            ));
        }
        cursor = Some(next_cursor);
    }
    Ok(pages)
}

/// Extract LIVE order ids from a raw `/data/orders` JSON page without failing
/// on empty-string decimal fields.
fn parse_open_orders(page: &serde_json::Value) -> Vec<String> {
    as_slice(page.get("data"))
        .iter()
        .filter_map(|o| {
            let id = str_field(o, "id")?;
            if id.is_empty() {
                return None;
            }
            let live = str_field(o, "status")
                .unwrap_or("LIVE")
                .eq_ignore_ascii_case("LIVE");
            live.then(|| id.to_string())
        })
        .collect()
}

/// A leg proves ownership by naming our API key or our funder address in its
/// `owner` field. Both channels' `owner` values are API keys (SDK
/// `pub type ApiKey = Uuid`); the funder stays accepted as a second proof so
/// the filter survives either venue spelling. Case-insensitive.
fn leg_is_ours(owner: Option<&str>, our_key: &str, funder_checksum: &str) -> bool {
    owner
        .is_some_and(|o| o.eq_ignore_ascii_case(our_key) || o.eq_ignore_ascii_case(funder_checksum))
}

/// Parse one raw `/data/trades` JSON page into per-order fill records.
/// Tolerates empty-string decimal fields (`""`) by skipping unparseable legs
/// rather than failing the entire reconciliation sweep.
fn parse_trades(
    page: &serde_json::Value,
    our_key: &str,
    funder_checksum: &str,
) -> (Vec<VenueTradeInfo>, usize) {
    let mut trades = Vec::new();
    let mut unattributed = 0usize;
    for t in as_slice(page.get("data")) {
        if str_field(t, "status").is_some_and(|s| s.eq_ignore_ascii_case("FAILED")) {
            continue;
        }
        let Some(side) = side_field(t) else { continue };
        let ts_ms = match t.get("match_time") {
            Some(serde_json::Value::String(s)) => s.trim().parse::<i64>().ok(),
            Some(serde_json::Value::Number(n)) => n.as_i64(),
            _ => None,
        };
        let Some(ts_ms) = ts_ms else { continue };
        let ts_ms = ts_ms.saturating_mul(1000);
        let trade_id = str_field(t, "id").unwrap_or_default().to_string();
        let tx_hash = str_field(t, "transaction_hash")
            .map(str::trim)
            .filter(|h| !h.is_empty() && !h.trim_start_matches("0x").chars().all(|c| c == '0'))
            .map(str::to_string);

        let explicit_fee_usd = dec_field(t, "fee_usd")
            .or_else(|| dec_field(t, "fee"))
            .filter(|v| *v >= Decimal::ZERO);
        let taker_ours =
            str_field(t, "trader_side").is_some_and(|s| s.eq_ignore_ascii_case("TAKER"));
        if taker_ours
            && let (Some(taker_id), Some(size), Some(price)) = (
                str_field(t, "taker_order_id").filter(|id| !id.is_empty()),
                dec_field(t, "size").filter(|s| *s > Decimal::ZERO),
                dec_field(t, "price"),
            )
        {
            trades.push(VenueTradeInfo {
                venue_order_id: taker_id.to_string(),
                trade_id: trade_id.clone(),
                token_id: str_field(t, "asset_id").unwrap_or_default().to_string(),
                side,
                size,
                price,
                ts_ms,
                tx_hash: tx_hash.clone(),
                maker: Some(false),
                account: None,
                venue_fee_usd: explicit_fee_usd,
            });
        }
        for m in as_slice(t.get("maker_orders")) {
            if !leg_is_ours(str_field(m, "owner"), our_key, funder_checksum)
                && !leg_is_ours(str_field(m, "maker_address"), our_key, funder_checksum)
            {
                unattributed += 1;
                continue;
            }
            let Some(order_id) = str_field(m, "order_id").filter(|id| !id.is_empty()) else {
                continue;
            };
            let Some(matched) = dec_field(m, "matched_amount").filter(|s| *s > Decimal::ZERO)
            else {
                continue;
            };
            let Some(price) = dec_field(m, "price") else {
                continue;
            };
            trades.push(VenueTradeInfo {
                venue_order_id: order_id.to_string(),
                trade_id: format!("{trade_id}:{order_id}"),
                token_id: str_field(m, "asset_id").unwrap_or_default().to_string(),
                side: side.invert(),
                size: matched,
                price,
                ts_ms,
                tx_hash: tx_hash.clone(),
                maker: Some(true),
                account: None,
                venue_fee_usd: dec_field(m, "fee_usd")
                    .or_else(|| dec_field(m, "fee"))
                    .filter(|v| *v >= Decimal::ZERO),
            });
        }
    }
    (trades, unattributed)
}

fn sweep_url(host_url: &str, path: &str) -> String {
    format!("{}{path}", host_url.trim_end_matches('/'))
}

/// One L2-signed GET against the CLOB (first page, no cursor), returning raw JSON.
async fn l2_get_json(
    http: &reqwest::Client,
    host_url: &str,
    creds: &Credentials,
    signer_checksum: &str,
    path: &str,
) -> CoreResult<serde_json::Value> {
    l2_get_json_page(http, host_url, creds, signer_checksum, path, None).await
}

/// One L2-signed GET against the CLOB with an optional `next_cursor` query param.
///
/// Uses the calibrated local clock via `CLOCK_GUARD` when within skew bounds,
/// falling back to `GET /time` only when server-time signing is required.
/// Per Polymarket L2 auth spec, `POLY_SIGNATURE` signs ONLY the bare request
/// `path` (e.g. `/data/orders`), never the `?next_cursor=...` query string.
async fn l2_get_json_page(
    http: &reqwest::Client,
    host_url: &str,
    creds: &Credentials,
    signer_checksum: &str,
    path: &str,
    cursor: Option<&str>,
) -> CoreResult<serde_json::Value> {
    let ts = if !crate::clock_guard::CLOCK_GUARD.use_server_time()
        && let Some(offset_ms) = crate::clock_guard::CLOCK_GUARD.last_offset_ms()
    {
        local_now_ms().saturating_sub(offset_ms) / 1_000
    } else {
        http.get(sweep_url(host_url, "/time"))
            .send()
            .await
            .map_err(|e| CoreError::new(CoreErrorCode::VenueError, format!("/time fetch: {e}")))?
            .json::<serde_json::Value>()
            .await
            .map_err(|e| CoreError::new(CoreErrorCode::VenueError, format!("/time body: {e}")))?
            .as_i64()
            .ok_or_else(|| CoreError::new(CoreErrorCode::VenueError, "/time: not a number"))?
    };

    let decoded_secret = URL_SAFE
        .decode(creds.secret().expose_secret())
        .map_err(|e| CoreError::new(CoreErrorCode::NotAuthenticated, format!("api secret: {e}")))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&decoded_secret)
        .map_err(|e| CoreError::new(CoreErrorCode::NotAuthenticated, format!("hmac key: {e}")))?;
    mac.update(format!("{ts}GET{path}").as_bytes());
    let sig = URL_SAFE.encode(mac.finalize().into_bytes());

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "POLY_ADDRESS",
        signer_checksum.parse().expect("POLY_ADDRESS"),
    );
    headers.insert(
        "POLY_API_KEY",
        creds.key().to_string().parse().expect("POLY_API_KEY"),
    );
    headers.insert(
        "POLY_PASSPHRASE",
        creds
            .passphrase()
            .expose_secret()
            .parse()
            .expect("POLY_PASSPHRASE"),
    );
    headers.insert("POLY_SIGNATURE", sig.parse().expect("POLY_SIGNATURE"));
    headers.insert(
        "POLY_TIMESTAMP",
        ts.to_string().parse().expect("POLY_TIMESTAMP"),
    );

    let mut req = http.get(sweep_url(host_url, path)).headers(headers);
    if let Some(c) = cursor {
        req = req.query(&[("next_cursor", c)]);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| CoreError::new(CoreErrorCode::VenueError, format!("sweep {path}: {e}")))?;
    let status = resp.status();
    let body = resp.bytes().await.map_err(|e| {
        CoreError::new(CoreErrorCode::VenueError, format!("sweep {path} body: {e}"))
    })?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&body);
        let head = &text[..text.len().min(300)];
        return Err(CoreError::new(
            CoreErrorCode::VenueError,
            format!("sweep {path} -> status {status}: {head}"),
        ));
    }
    serde_json::from_slice(&body).map_err(|e| {
        CoreError::new(
            CoreErrorCode::VenueError,
            format!("sweep {path} decode: {e}"),
        )
    })
}

fn as_slice(v: Option<&serde_json::Value>) -> &[serde_json::Value] {
    v.and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn str_field<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

fn side_field(v: &serde_json::Value) -> Option<Side> {
    match v.get("side")?.as_str()? {
        "BUY" => Some(Side::Buy),
        "SELL" => Some(Side::Sell),
        _ => None,
    }
}

/// Lenient decimal: numbers via their shortest string form (no float noise),
/// empty strings — which Polymarket CLOB sends on some `/data/*` rows — yield
/// `None` so the row is skipped instead of failing the sweep.
fn dec_field(v: &serde_json::Value, key: &str) -> Option<rust_decimal::Decimal> {
    match v.get(key) {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            rust_decimal::Decimal::from_str(s.trim()).ok()
        }
        Some(serde_json::Value::Number(n)) => rust_decimal::Decimal::from_str(&n.to_string()).ok(),
        _ => None,
    }
}

const USER_WS_BACKOFF_INIT: std::time::Duration = std::time::Duration::from_millis(500);
const USER_WS_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(15);

fn user_ws_next_backoff(current: std::time::Duration) -> std::time::Duration {
    (current * 2).min(USER_WS_BACKOFF_MAX)
}

/// Subscribe the authenticated user channel with exponential-backoff reconnect.
/// Translates SDK `WsMessage::Trade` / `WsMessage::Order` into `VenueEvent` and
/// keeps reconnecting on transient disconnects until the host drops `events`.
fn start_user_ws(
    funder: Address,
    ws_url: String,
    ws_credentials: Credentials,
    events: mpsc::Sender<VenueEvent>,
) {
    // F2: the owner identity the trade-leg filter compares `owner` fields
    // against. The user stream is scoped to this account, but each trade
    // message still carries the WHOLE trade — every leg must prove itself.
    let our_key: ApiKey = ws_credentials.key();
    tokio::spawn(async move {
        let mut backoff = USER_WS_BACKOFF_INIT;
        // One client for the life of this task: a dropped SDK client keeps its
        // own connection task dialling (see `crate::sdk_ws`), so rebuilding per
        // retry would stack orphaned DNS lookups onto the blocking pool the
        // trading loop runs on.
        let mut client: Option<WsClient<Authenticated<Normal>>> = None;
        loop {
            if events.is_closed() {
                return;
            }
            let ws = match client.take() {
                Some(c) if !crate::sdk_ws::is_exhausted(c.connection_state(ChannelType::User)) => c,
                _ => match WsClient::new(&ws_url, crate::sdk_ws::bounded_config())
                    .and_then(|c| c.authenticate(ws_credentials.clone(), funder))
                {
                    Ok(fresh) => fresh,
                    Err(e) => {
                        let _ = events
                            .send(VenueEvent::ReconcileReport(format!(
                                "user ws setup failed (retry in {}ms): {e}",
                                backoff.as_millis()
                            )))
                            .await;
                        tokio::time::sleep(backoff).await;
                        backoff = user_ws_next_backoff(backoff);
                        continue;
                    }
                },
            };
            // Subscribe to the account-wide user stream (empty market filter = all
            // user events). Rounds roll every few minutes and each is a NEW market
            // with fresh condition ids.
            let stream = match ws.subscribe_user_events(Vec::new()) {
                Ok(s) => s,
                Err(e) => {
                    let _ = events
                        .send(VenueEvent::ReconcileReport(format!(
                            "user ws subscribe failed (retry in {}ms): {e}",
                            backoff.as_millis()
                        )))
                        .await;
                    tokio::time::sleep(backoff).await;
                    backoff = user_ws_next_backoff(backoff);
                    continue;
                }
            };

            const USER_WS_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
            let mut stream = Box::pin(stream);
            loop {
                let item = match tokio::time::timeout(USER_WS_IDLE_TIMEOUT, stream.next()).await {
                    Ok(Some(item)) => item,
                    Ok(None) => break,
                    Err(_) => {
                        let _ = events
                            .send(VenueEvent::ReconcileReport(format!(
                                "user ws idle timeout after {}s; reconnecting to guard against half-open TCP",
                                USER_WS_IDLE_TIMEOUT.as_secs()
                            )))
                            .await;
                        break;
                    }
                };
                match item {
                    Ok(WsMessage::Trade(t)) => {
                        backoff = USER_WS_BACKOFF_INIT;
                        for fill in trade_fills(&t, &our_key) {
                            if events.send(VenueEvent::Fill(fill)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Ok(WsMessage::Order(o)) => {
                        backoff = USER_WS_BACKOFF_INIT;
                        let ev = match o.msg_type {
                            Some(polymarket_client_sdk_v2::clob::ws::types::response::OrderMessageType::Cancellation) => {
                                VenueEvent::OrderCancelled { venue_order_id: o.id.clone() }
                            }
                            _ => VenueEvent::OrderLive { venue_order_id: o.id.clone() },
                        };
                        if events.send(ev).await.is_err() {
                            return;
                        }
                    }
                    Ok(_) => {
                        backoff = USER_WS_BACKOFF_INIT;
                    }
                    Err(e) => {
                        let _ = events
                            .send(VenueEvent::ReconcileReport(format!(
                                "user ws error (reconnecting in {}ms): {e}",
                                backoff.as_millis()
                            )))
                            .await;
                        break;
                    }
                }
            }

            if events.is_closed() {
                return;
            }
            // Keep the client unless the SDK gave up on the connection; a dead
            // one is dropped so the next pass authenticates a fresh client.
            if !crate::sdk_ws::is_exhausted(ws.connection_state(ChannelType::User)) {
                client = Some(ws);
            }
            tokio::time::sleep(backoff).await;
            backoff = user_ws_next_backoff(backoff);
        }
    });
}

/// Map a user trade message onto per-order fills. Our orders may appear as the
/// taker (`taker_order_id`) or as makers (`maker_orders[]`).
///
/// F2: the message arrives on OUR authenticated user stream, but the venue
/// sends the WHOLE trade — the taker leg and every maker leg, each owned by
/// whoever placed that order. Booking a stranger's leg books the
/// counterparty's flow against our account (the audit's counterexample turns
/// a 10-share buy into 100 shares of phantom sell proceeds), so every leg
/// must prove its owner: maker legs carry their own `owner` API key; the
/// taker leg is ours when `trader_side`/`trade_owner` says so, or — since the
/// stream only ever carries trades this account participates in — when none
/// of the maker legs is. Legs that cannot prove ownership are DROPPED.
fn trade_fills(t: &TradeMessage, our_key: &ApiKey) -> Vec<MarketFill> {
    let status = match t.status {
        TradeMessageStatus::Confirmed => blitzkrieg_bk_contract::FillStatus::Confirmed,
        TradeMessageStatus::Failed => blitzkrieg_bk_contract::FillStatus::Failed,
        _ => blitzkrieg_bk_contract::FillStatus::Matched,
    };
    let ts = t.timestamp.unwrap_or(0);
    let tx = t.transaction_hash.as_ref().map(|h| format!("{h}"));
    let mut fills = Vec::new();

    let maker_ours: Vec<bool> = t.maker_orders.iter().map(|m| m.owner == *our_key).collect();
    let any_maker_ours = maker_ours.iter().any(|&ours| ours);
    let taker_ours = match t.trader_side {
        Some(TraderSide::Taker) => true,
        Some(TraderSide::Maker) => false,
        _ => t
            .trade_owner
            .map(|o| o == *our_key)
            .unwrap_or(!any_maker_ours),
    };

    if taker_ours && let Some(taker_id) = &t.taker_order_id {
        fills.push(MarketFill {
            order_id: taker_id.clone(),
            trade_id: Some(t.id.clone()),
            token_id: format!("{}", t.asset_id),
            side: map_side(t.side),
            price: t.price,
            size: t.size,
            status,
            ts_ms: ts,
            tx_hash: tx.clone(),
            // We crossed: our order is the one the venue names as the taker.
            maker: Some(false),
            venue_fee_usd: None,
        });
    }
    for (ours, m) in maker_ours.into_iter().zip(&t.maker_orders) {
        if !ours {
            continue;
        }
        fills.push(MarketFill {
            order_id: m.order_id.clone(),
            trade_id: Some(format!("{}:{}", t.id, m.order_id)),
            token_id: format!("{}", m.asset_id),
            side: map_side(t.side).invert(),
            price: m.price,
            size: m.matched_amount,
            status,
            ts_ms: ts,
            tx_hash: tx.clone(),
            // We rested and were hit, so no taker fee was charged.
            maker: Some(true),
            venue_fee_usd: None,
        });
    }
    fills
}

fn map_side(s: SdkSide) -> Side {
    match s {
        SdkSide::Buy => Side::Buy,
        _ => Side::Sell,
    }
}

/// Map venue/SDK error text to a structured code without losing the raw text.
pub fn map_sdk_err(raw: &str) -> CoreError {
    let lower = raw.to_lowercase();
    let code = if lower.contains("insufficient")
        || lower.contains("allowance")
        || lower.contains("balance")
    {
        CoreErrorCode::InsufficientFunds
    } else if lower.contains("tick") {
        CoreErrorCode::InvalidTickSize
    } else if lower.contains("match")
        || lower.contains("fak")
        || lower.contains("fok")
        || lower.contains("no orders found")
        || lower.contains("couldn't be fully filled")
        || lower.contains("cross")
        || lower.contains("post-only")
    {
        CoreErrorCode::WouldCross
    } else if lower.contains("halt") || lower.contains("closed") {
        CoreErrorCode::MarketHalted
    } else if lower.contains("auth") {
        CoreErrorCode::NotAuthenticated
    } else if lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
    {
        CoreErrorCode::RateLimited
    } else if lower.contains("timeout") {
        CoreErrorCode::Timeout
    } else {
        CoreErrorCode::VenueError
    };
    CoreError::new(code, "venue request failed").with_raw(raw)
}

// Keep Kind referenced so the generic bound stays documented for live wiring.
#[allow(dead_code)]
fn _kind_is_used<K: Kind>(_: &K) {}

#[cfg(test)]
mod tests {

    /// A fake CLOB answering only `/tick-size` and `/neg-risk`, counting hits.
    async fn lookup_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let srv_hits = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let hits = srv_hits.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = tcp.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = if head.contains("/tick-size") {
                        r#"{"minimum_tick_size":0.01}"#
                    } else {
                        r#"{"neg_risk":false}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/"), hits)
    }

    #[tokio::test]
    async fn prewarmed_token_needs_no_lookup_on_the_order_path() {
        let (url, hits) = lookup_server().await;
        let client = Client::new(&url, Config::default()).unwrap();
        let ids = super::prewarm_ids(&["12345".to_string(), "not-a-token".to_string()]);
        assert_eq!(ids.len(), 1, "unparseable ids are skipped");
        super::prewarm_tokens(&client, &ids).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        // What the order builder asks for at placement: served from cache.
        client.tick_size(ids[0]).await.unwrap();
        client.neg_risk(ids[0]).await.unwrap();
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a warmed token must not cost the first order a round trip"
        );
    }
    #[tokio::test]
    async fn cancel_takes_the_trade_lane_past_a_stuck_query() {
        use super::{LiveVenue, VenueCmd};
        let (q_tx, mut q_rx) = tokio::sync::mpsc::channel::<VenueCmd>(4);
        let (t_tx, mut t_rx) = tokio::sync::mpsc::channel::<VenueCmd>(4);
        let venue = LiveVenue {
            tx: q_tx,
            trade_tx: t_tx,
            signer: String::new(),
            funder: String::new(),
        };
        // A query nobody answers yet. On one shared channel it sat in front of
        // every order; on its own lane it must not.
        let v = venue.clone();
        let stuck = tokio::spawn(async move { v.balance().await });
        let v = venue.clone();
        let cancel = tokio::spawn(async move { v.cancel("o-1".into()).await });
        match tokio::time::timeout(std::time::Duration::from_secs(1), t_rx.recv()).await {
            Ok(Some(VenueCmd::Cancel {
                venue_order_id,
                reply,
            })) => {
                assert_eq!(venue_order_id, "o-1");
                let _ = reply.send(Ok(()));
            }
            other => panic!("cancel must arrive on the trade lane, got {other:?}"),
        }
        assert!(cancel.await.unwrap().is_ok());
        // The query lane only ever saw the query.
        match tokio::time::timeout(std::time::Duration::from_secs(1), q_rx.recv()).await {
            Ok(Some(VenueCmd::Balance { reply })) => {
                let _ = reply.send(Ok(rust_decimal::Decimal::ZERO));
            }
            other => panic!("only the balance query belongs on the query lane: {other:?}"),
        }
        assert!(q_rx.try_recv().is_err());
        assert!(t_rx.try_recv().is_err());
        assert!(stuck.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_misrouted_command_is_answered_not_dropped() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        super::reject_misrouted(super::VenueCmd::Balance { reply: tx });
        assert!(rx.await.unwrap().is_err());
    }

    use super::*;
    use rust_decimal_macros::dec;

    const OUR_KEY: &str = "0e3c0e5b-1a2b-3c4d-8e9f-aabbccddeeff";
    const FUNDER: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const STRANGER: &str = "99d1d1d1-2222-3333-4444-555566667777";

    #[test]
    fn leg_is_ours_accepts_key_or_funder_only() {
        assert!(leg_is_ours(Some(OUR_KEY), OUR_KEY, FUNDER));
        assert!(leg_is_ours(
            Some("0E3C0E5B-1A2B-3C4D-8E9F-AABBCCDDEEFF"),
            OUR_KEY,
            FUNDER
        ));
        assert!(leg_is_ours(Some(FUNDER), OUR_KEY, FUNDER));
        assert!(!leg_is_ours(Some(STRANGER), OUR_KEY, FUNDER));
        assert!(!leg_is_ours(None, OUR_KEY, FUNDER));
    }

    #[test]
    fn sweep_url_never_doubles_the_slash() {
        assert_eq!(
            sweep_url("https://clob.polymarket.com/", "/data/orders"),
            "https://clob.polymarket.com/data/orders"
        );
        assert_eq!(
            sweep_url("https://clob.polymarket.com", "/data/orders"),
            "https://clob.polymarket.com/data/orders"
        );
    }

    #[test]
    fn terminal_cursor_stops_on_lte_and_empty() {
        assert!(is_terminal_cursor(None));
        assert!(is_terminal_cursor(Some("")));
        assert!(is_terminal_cursor(Some("  ")));
        assert!(is_terminal_cursor(Some("LTE=")));
        assert!(is_terminal_cursor(Some("lte=")));
        assert!(!is_terminal_cursor(Some("MTI=")));
    }

    #[test]
    fn parse_open_orders_tolerates_empty_decimal_strings() {
        let page = serde_json::json!({
            "data": [
                {
                    "id": "ord-live-empty-dec",
                    "status": "LIVE",
                    "price": "",
                    "original_size": "",
                    "size_matched": "",
                    "expiration": ""
                },
                {
                    "id": "ord-cancelled",
                    "status": "CANCELLED",
                    "price": "0.55",
                    "original_size": "10",
                    "size_matched": "0"
                },
                {
                    "id": "ord-live-ok",
                    "status": "live",
                    "price": "0.48",
                    "original_size": "10",
                    "size_matched": "2.5"
                }
            ],
            "next_cursor": "LTE="
        });
        assert!(is_terminal_cursor(str_field(&page, "next_cursor")));
        assert_eq!(
            parse_open_orders(&page),
            vec!["ord-live-empty-dec".to_string(), "ord-live-ok".to_string()]
        );
    }

    #[test]
    fn parse_trades_tolerates_empty_decimals_and_attributes_legs() {
        let page = serde_json::json!({
            "data": [
                { "id": "t0", "status": "FAILED", "side": "BUY", "match_time": "1" },
                {
                    "id": "t-empty",
                    "status": "MATCHED",
                    "side": "BUY",
                    "match_time": "99",
                    "trader_side": "TAKER",
                    "taker_order_id": "ord-empty-taker",
                    "size": "",
                    "price": "",
                    "fee_rate_bps": "",
                    "fee_usd": "",
                    "asset_id": "999",
                    "maker_orders": [
                        {
                            "order_id": "ord-empty-maker",
                            "owner": OUR_KEY,
                            "matched_amount": "",
                            "price": "",
                            "fee_rate_bps": "",
                            "asset_id": "999"
                        }
                    ]
                },
                {
                    "id": "t1",
                    "status": "MATCHED",
                    "side": "SELL",
                    "match_time": "100",
                    "trader_side": "TAKER",
                    "owner": STRANGER,
                    "taker_order_id": "ord-taker",
                    "size": "10",
                    "price": "0.5",
                    "fee_rate_bps": "",
                    "asset_id": "111",
                    "transaction_hash": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "maker_orders": [
                        {
                            "order_id": "ord-ours",
                            "owner": OUR_KEY,
                            "maker_address": "0x0000000000000000000000000000000000000000",
                            "matched_amount": "4",
                            "price": "0.5",
                            "asset_id": "111"
                        },
                        {
                            "order_id": "ord-funder",
                            "owner": STRANGER,
                            "maker_address": FUNDER,
                            "matched_amount": "2",
                            "price": "0.5",
                            "asset_id": "111"
                        },
                        {
                            "order_id": "ord-stranger",
                            "owner": STRANGER,
                            "maker_address": "0x0000000000000000000000000000000000000000",
                            "matched_amount": "94",
                            "price": "0.5",
                            "asset_id": "111"
                        }
                    ]
                },
                {
                    "id": "t2",
                    "status": "CONFIRMED",
                    "side": "BUY",
                    "match_time": 200,
                    "trader_side": "MAKER",
                    "owner": STRANGER,
                    "taker_order_id": "ord-taker2",
                    "size": "7",
                    "price": "0.3",
                    "asset_id": "222",
                    "transaction_hash": "0xabababababababababababababababababababababababababababababababab",
                    "maker_orders": [
                        {
                            "order_id": "ord-ours2",
                            "owner": OUR_KEY,
                            "maker_address": FUNDER,
                            "matched_amount": "7",
                            "price": "0.3",
                            "asset_id": "222"
                        }
                    ]
                }
            ],
            "next_cursor": "LTE="
        });

        let (trades, unattributed) = parse_trades(&page, OUR_KEY, FUNDER);
        assert_eq!(unattributed, 1, "stranger maker leg is dropped and counted");
        assert_eq!(
            trades.len(),
            4,
            "taker(t1) + 2 maker legs(t1) + 1 maker leg(t2); empty-decimal rows skipped cleanly"
        );

        let taker = trades.iter().find(|t| t.maker == Some(false)).unwrap();
        assert_eq!(taker.venue_order_id, "ord-taker");
        assert_eq!(taker.trade_id, "t1");
        assert_eq!(taker.side, Side::Sell);
        assert_eq!(taker.ts_ms, 100_000);
        assert_eq!(taker.tx_hash, None);

        let ours = trades
            .iter()
            .find(|t| t.venue_order_id == "ord-ours")
            .unwrap();
        assert_eq!(ours.maker, Some(true));
        assert_eq!(ours.side, Side::Buy, "our maker leg is the trade's inverse");
        assert_eq!(ours.size, dec!(4));
        assert_eq!(ours.trade_id, "t1:ord-ours");

        let by_funder = trades
            .iter()
            .find(|t| t.venue_order_id == "ord-funder")
            .expect("funder-address proof still books the leg");
        assert_eq!(by_funder.size, dec!(2));

        assert!(
            !trades.iter().any(|t| t.venue_order_id == "ord-taker2"),
            "trader_side=MAKER: the taker leg must not book"
        );
        let t2_ours = trades
            .iter()
            .find(|t| t.trade_id == "t2:ord-ours2")
            .unwrap();
        assert_eq!(t2_ours.ts_ms, 200_000);
        assert!(t2_ours.tx_hash.as_deref().unwrap().starts_with("0xabab"));
    }

    #[test]
    fn heartbeat_flag_and_user_ws_backoff_behave_as_expected() {
        assert!(parse_heartbeat_enabled(None));
        assert!(parse_heartbeat_enabled(Some("")));
        assert!(!parse_heartbeat_enabled(Some("0")));
        assert!(!parse_heartbeat_enabled(Some("false")));
        assert!(!parse_heartbeat_enabled(Some("NO")));
        assert!(!parse_heartbeat_enabled(Some("off")));
        assert!(parse_heartbeat_enabled(Some("1")));
        assert!(parse_heartbeat_enabled(Some("true")));
        assert!(parse_heartbeat_enabled(Some("YES")));

        let mut b = USER_WS_BACKOFF_INIT;
        for _ in 0..10 {
            b = user_ws_next_backoff(b);
        }
        assert_eq!(b, USER_WS_BACKOFF_MAX);
    }

    #[test]
    fn map_sdk_err_classifies_fak_and_fok_no_match_as_would_cross() {
        let fak = map_sdk_err(
            "no orders found to match with FAK order. FAK orders are partially filled or killed if no match is found.",
        );
        assert_eq!(fak.code, CoreErrorCode::WouldCross);

        let fok =
            map_sdk_err("order couldn't be fully filled. FOK orders are fully filled or killed.");
        assert_eq!(fok.code, CoreErrorCode::WouldCross);
    }

    #[derive(Clone, Debug)]
    struct RecordedReq {
        path: String,
        cursor: Option<String>,
        signature: Option<String>,
        timestamp: Option<String>,
    }

    fn percent_decode(raw: &str) -> String {
        let bytes = raw.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn parse_next_cursor(query: Option<&str>) -> Option<String> {
        query?.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "next_cursor").then(|| percent_decode(v))
        })
    }

    fn expected_l2_sig(secret_b64: &str, ts: &str, bare_path: &str) -> String {
        let decoded = URL_SAFE.decode(secret_b64).expect("decode test secret");
        let mut mac = Hmac::<Sha256>::new_from_slice(&decoded).expect("hmac key");
        mac.update(format!("{ts}GET{bare_path}").as_bytes());
        URL_SAFE.encode(mac.finalize().into_bytes())
    }

    fn test_credentials() -> (Credentials, String) {
        let secret = URL_SAFE.encode(b"polymarket-test-hmac-secret-32b!");
        let creds = Credentials::new(
            ApiKey::from_str(OUR_KEY).expect("uuid"),
            secret.clone(),
            "test-passphrase".to_string(),
        );
        (creds, secret)
    }

    async fn spawn_mock_clob<F>(
        handler: F,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<RecordedReq>>>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: Fn(&str, Option<&str>) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<RecordedReq>::new()));
        let recorded_bg = recorded.clone();
        let handler = std::sync::Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded_req = recorded_bg.clone();
                let handler_req = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req_text = String::from_utf8_lossy(&buf);
                    let mut lines = req_text.split("\r\n");
                    let first = lines.next().unwrap_or_default();
                    let target = first.split_whitespace().nth(1).unwrap_or("/");
                    let (path, query) = match target.split_once('?') {
                        Some((p, q)) => (p.to_string(), Some(q)),
                        None => (target.to_string(), None),
                    };
                    let cursor = parse_next_cursor(query);
                    let mut signature = None;
                    let mut timestamp = None;
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((name, val)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("poly_signature") {
                                signature = Some(val.trim().to_string());
                            } else if name.eq_ignore_ascii_case("poly_timestamp") {
                                timestamp = Some(val.trim().to_string());
                            }
                        }
                    }
                    recorded_req.lock().unwrap().push(RecordedReq {
                        path: path.clone(),
                        cursor: cursor.clone(),
                        signature,
                        timestamp,
                    });
                    let (status, body) = if path == "/time" {
                        (200, "1700000000".to_string())
                    } else {
                        handler_req(&path, cursor.as_deref())
                    };
                    let reason = if status == 200 { "OK" } else { "ERROR" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}/"), recorded, task)
    }

    #[tokio::test]
    async fn sdk_snapshot_paginates_orders_and_trades_deduplicates_and_signs_bare_path() {
        let (creds, secret) = test_credentials();
        let (host_url, recorded, server) = spawn_mock_clob(|path, cursor| match (path, cursor) {
            ("/data/orders", None) => (
                200,
                serde_json::json!({
                    "data": [
                        { "id": "ord-1", "status": "LIVE", "price": "0.51" },
                        { "id": "ord-cancelled", "status": "CANCELLED" },
                        { "id": "ord-2", "status": "LIVE", "price": "0.49" }
                    ],
                    "next_cursor": "Mg=="
                })
                .to_string(),
            ),
            // Intermediate empty/short page with a valid non-terminal cursor must keep paging.
            ("/data/orders", Some("Mg==")) => (
                200,
                serde_json::json!({
                    "data": [],
                    "next_cursor": "NA=="
                })
                .to_string(),
            ),
            ("/data/orders", Some("NA==")) => (
                200,
                serde_json::json!({
                    "data": [
                        { "id": "ord-2", "status": "LIVE", "price": "0.49" },
                        { "id": "ord-3", "status": "LIVE", "price": "", "original_size": "" },
                        { "id": "ord-4", "status": "live", "price": "0.42" }
                    ],
                    "next_cursor": "LTE="
                })
                .to_string(),
            ),
            ("/data/trades", None) => (
                200,
                serde_json::json!({
                    "data": [
                        {
                            "id": "tr-1",
                            "status": "MATCHED",
                            "side": "BUY",
                            "match_time": "100",
                            "trader_side": "TAKER",
                            "taker_order_id": "ord-taker-1",
                            "size": "10",
                            "price": "0.55",
                            "asset_id": "111",
                            "maker_orders": [
                                {
                                    "order_id": "ord-stranger",
                                    "owner": STRANGER,
                                    "matched_amount": "10",
                                    "price": "0.55",
                                    "asset_id": "111"
                                }
                            ]
                        }
                    ],
                    "next_cursor": "dDI="
                })
                .to_string(),
            ),
            ("/data/trades", Some("dDI=")) => (
                200,
                serde_json::json!({
                    "data": [
                        // Duplicate of page-1 fill shifted across cursor boundary
                        {
                            "id": "tr-1",
                            "status": "MATCHED",
                            "side": "BUY",
                            "match_time": "100",
                            "trader_side": "TAKER",
                            "taker_order_id": "ord-taker-1",
                            "size": "10",
                            "price": "0.55",
                            "asset_id": "111"
                        },
                        // Empty decimals tolerated and skipped cleanly
                        {
                            "id": "tr-empty",
                            "status": "MATCHED",
                            "side": "SELL",
                            "match_time": "101",
                            "trader_side": "TAKER",
                            "taker_order_id": "ord-empty",
                            "size": "",
                            "price": "",
                            "asset_id": "111"
                        }
                    ],
                    "next_cursor": "dDM="
                })
                .to_string(),
            ),
            ("/data/trades", Some("dDM=")) => (
                200,
                serde_json::json!({
                    "data": [
                        {
                            "id": "tr-2",
                            "status": "CONFIRMED",
                            "side": "SELL",
                            "match_time": "200",
                            "trader_side": "MAKER",
                            "asset_id": "222",
                            "maker_orders": [
                                {
                                    "order_id": "ord-maker-2",
                                    "owner": OUR_KEY,
                                    "matched_amount": "8",
                                    "price": "0.40",
                                    "asset_id": "222"
                                }
                            ]
                        }
                    ],
                    "next_cursor": ""
                })
                .to_string(),
            ),
            other => (400, format!(r#"{{"error":"unexpected {other:?}"}}"#)),
        })
        .await;

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let (open_ids, trades) = sdk_snapshot(&http, &host_url, &creds, FUNDER, FUNDER)
            .await
            .expect("multi-page snapshot succeeds");
        server.abort();

        assert_eq!(open_ids, vec!["ord-1", "ord-2", "ord-3", "ord-4"]);
        assert_eq!(trades.len(), 2, "cross-page duplicate trade deduplicated");
        assert_eq!(trades[0].trade_id, "tr-1");
        assert_eq!(trades[0].venue_order_id, "ord-taker-1");
        assert_eq!(trades[1].trade_id, "tr-2:ord-maker-2");
        assert_eq!(trades[1].venue_order_id, "ord-maker-2");
        assert_eq!(trades[1].side, Side::Buy);

        let reqs = recorded.lock().unwrap();
        let data_reqs: Vec<&RecordedReq> = reqs
            .iter()
            .filter(|r| r.path == "/data/orders" || r.path == "/data/trades")
            .collect();
        assert_eq!(data_reqs.len(), 6, "3 order pages + 3 trade pages");
        for req in &data_reqs {
            assert_ne!(
                req.cursor.as_deref(),
                Some("LTE="),
                "terminal cursor LTE= must never be sent back to CLOB"
            );
            let ts = req.timestamp.as_deref().expect("POLY_TIMESTAMP");
            let sig = req.signature.as_deref().expect("POLY_SIGNATURE");
            assert_eq!(
                sig,
                expected_l2_sig(&secret, ts, &req.path),
                "L2 HMAC must sign bare path {} without next_cursor query",
                req.path
            );
        }
    }

    #[tokio::test]
    async fn sdk_snapshot_fails_closed_on_later_page_http_error() {
        let (creds, _secret) = test_credentials();
        let (host_url, _recorded, server) = spawn_mock_clob(|path, cursor| match (path, cursor) {
            ("/data/orders", None) => (
                200,
                serde_json::json!({
                    "data": [{ "id": "ord-1", "status": "LIVE" }],
                    "next_cursor": "c2"
                })
                .to_string(),
            ),
            ("/data/orders", Some("c2")) => (500, r#"{"error":"upstream timeout"}"#.to_string()),
            _ => (200, r#"{"data":[],"next_cursor":"LTE="}"#.to_string()),
        })
        .await;

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = sdk_snapshot(&http, &host_url, &creds, FUNDER, FUNDER)
            .await
            .expect_err("page-2 failure must fail closed rather than returning partial page 1");
        server.abort();
        assert_eq!(err.code, CoreErrorCode::VenueError);
        assert!(err.message.contains("500"), "unexpected error: {err:?}");
    }

    #[tokio::test]
    async fn sdk_snapshot_fails_closed_on_cursor_loop() {
        let (creds, _secret) = test_credentials();
        let (host_url, _recorded, server) = spawn_mock_clob(|path, cursor| match (path, cursor) {
            ("/data/orders", None) => (
                200,
                serde_json::json!({
                    "data": [{ "id": "ord-1", "status": "LIVE" }],
                    "next_cursor": "loop-cur"
                })
                .to_string(),
            ),
            ("/data/orders", Some("loop-cur")) => (
                200,
                serde_json::json!({
                    "data": [{ "id": "ord-2", "status": "LIVE" }],
                    "next_cursor": "loop-cur"
                })
                .to_string(),
            ),
            _ => (200, r#"{"data":[],"next_cursor":"LTE="}"#.to_string()),
        })
        .await;

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = sdk_snapshot(&http, &host_url, &creds, FUNDER, FUNDER)
            .await
            .expect_err("repeated cursor must fail closed");
        server.abort();
        assert_eq!(err.code, CoreErrorCode::VenueError);
        assert!(
            err.message.contains("cursor loop"),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn l2_get_all_pages_enforces_page_cap_and_allows_terminal_on_last_page() {
        let (creds, _secret) = test_credentials();
        let (host_url, _recorded, server) = spawn_mock_clob(|path, cursor| match (path, cursor) {
            ("/data/orders", None) => (
                200,
                serde_json::json!({ "data": [], "next_cursor": "p2" }).to_string(),
            ),
            ("/data/orders", Some("p2")) => (
                200,
                serde_json::json!({ "data": [], "next_cursor": "p3" }).to_string(),
            ),
            ("/data/orders", Some("p3")) => (
                200,
                serde_json::json!({ "data": [], "next_cursor": "LTE=" }).to_string(),
            ),
            _ => (404, "{}".to_string()),
        })
        .await;

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = l2_get_all_pages(&http, &host_url, &creds, FUNDER, "/data/orders", 2)
            .await
            .expect_err("non-terminal cursor on page 2 with max_pages=2 must fail closed");
        assert_eq!(err.code, CoreErrorCode::VenueError);
        assert!(
            err.message.contains("2-page cap"),
            "unexpected error: {err:?}"
        );

        let pages = l2_get_all_pages(&http, &host_url, &creds, FUNDER, "/data/orders", 3)
            .await
            .expect("terminal cursor on page 3 with max_pages=3 must succeed");
        server.abort();
        assert_eq!(pages.len(), 3);
    }
}
