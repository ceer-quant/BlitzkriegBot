//! `CoreHost` — the core's implementation of `MarketHost`.
//!
//! A market plugin can only reach the core through this object. Every method is
//! a thin, logic-free forward onto the corresponding `Core` method, so the
//! plugin boundary carries no trading behaviour of its own.

// ── Lock-poison policy: heal, never wedge (issue #1275, step 1) ──────────────
//
// Every `std::sync::RwLock`/`Mutex` cell in this file guards a short,
// independent critical section over routing bookkeeping (which plugin owns
// untagged orders, which venues reuse whose feed, which poll batches are
// admitted). None of them guards the engine, the OME, the ledger or an order
// state machine. If a holder panics mid-write the lock is poisoned; the
// historical panic-on-poison accessor made EVERY later access panic too, so one
// transient panic inside one plugin callback permanently wedged the whole venue
// (every round registration, every order drain, every reconcile on this host)
// while the process kept running and emitted no exit — a silent, unrecoverable
// outage. `PoisonError::into_inner()` instead takes the same guard back and
// keeps the venue live.
//
// Note `into_inner()` recovers the guard but does NOT clear the poison flag:
// every later access takes this same cheap healing branch. That is deliberate —
// uniform behaviour with no "sometimes poisoned" state to reason about.
//
// The trade-off is explicit and accepted: healing may observe the half-written
// state the panicking holder left behind (for example one edge appended without
// its sibling bookkeeping). That is strictly preferable to a permanent wedge
// here because (a) this is advisory routing metadata, not balances, positions
// or orders — a stale/partial entry can misroute one decision, it cannot
// corrupt money; (b) the alternative is a hard wedge of the entire venue with
// no error surfaced to anyone, which is worse in both availability and
// diagnosability; and (c) each cell's operations are independently
// idempotent/mergeable (`add_edge` dedupes, `consumers_of` filters), so a
// partial entry is either harmless or overwritten by the next write. A panic in
// one plugin's callback must cost at most that callback, never the venue.

use crate::model as m;
use crate::service::Core;
use blitzkrieg_market_api as api;
use blitzkrieg_market_api::net::now_ms;
use blitzkrieg_market_api::{BoxFuture, MarketHost};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

// ── RFC-661 M2: the feed_source reuse fan-out ────────────────────────────────

/// One declared data-topology edge: CONSUMER's market data eats SOURCE's
/// upstream feed/discovery stream (`MarketPlugin::feed_source`). A list of
/// these — not a flat venue list — is the fan-out's fact shape: two
/// independent consumer→source pairs must never re-register each other's
/// batches (a flat list keyed only on "is the upstream in the set" would
/// fan source A's batch out to consumer B, a venue whose token space A
/// shares nothing with).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedReuseEdge {
    pub consumer: String,
    pub source: String,
}

/// The multiplexed data plane's shared bookkeeping (RFC-661 M2). The host's
/// `on_round_markets` consults it to re-register an upstream round batch under
/// every CONSUMING venue's own identity, so a parasitic plugin gains its own
/// scanner rows / books / position venue stamps without the OME ever seeing a
/// mirror fact. `edges` is the declared consumer→source list (boot actives +
/// runtime binds); `mounts` counts UPSTREAM connection mounts the assembly
/// attempted for reused streams — one mount serves every consumer of that
/// stream (the reuse pipeline's falsifiable claim: the count stays 1 per
/// source stream, not 1-per-venue).
///
/// Field lock discipline: each cell is an independent short critical section,
/// never held across an await — the same shape as `active_plugin`/`poll_admission`.
#[derive(Clone, Default)]
pub struct FeedReuse {
    /// Who eats whose stream, from the plugins' own declarations (the session
    /// assembly resolves them once; runtime binds append through
    /// [`FeedReuse::add_edge`]). Order = registration order.
    pub edges: std::sync::Arc<std::sync::RwLock<Vec<FeedReuseEdge>>>,
    /// Every attempt to mount a SOURCE's upstream components (feed and
    /// discovery separately) through the REUSE pipeline. A consumer-only
    /// enablement mounts the source's data plane through this path too
    /// (data-plane self-sufficiency), so this counter is the reuse pipeline's
    /// observable: N venues enabled ⇒ still 1 per source stream.
    pub mounts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FeedReuse {
    /// Append a declared edge (idempotent — the same declaration re-bound is
    /// a no-op). Returns true when the edge was newly added.
    pub fn add_edge(&self, consumer: &str, source: &str) -> bool {
        // Heal a poisoned edge list instead of wedging the fan-out (see the
        // top-of-file policy).
        let mut edges = self
            .edges
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if edges
            .iter()
            .any(|e| e.consumer == consumer && e.source == source)
        {
            return false;
        }
        edges.push(FeedReuseEdge {
            consumer: consumer.to_string(),
            source: source.to_string(),
        });
        true
    }

    /// The consumers whose declaration names `source` (registration order).
    /// Empty when none — the caller forwards once, the historical shape.
    pub fn consumers_of(&self, source: &str) -> Vec<String> {
        self.edges
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|e| e.source == source)
            .map(|e| e.consumer.clone())
            .collect()
    }

    /// Whether `consumer`'s declaration names `source`.
    pub fn consumes(&self, consumer: &str, source: &str) -> bool {
        self.edges
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|e| e.consumer == consumer && e.source == source)
    }
}

// ── DTO ↔ core-model conversions ─────────────────────────────────────────────

pub fn market_from_api(d: &api::MarketDescriptor) -> m::CryptoMarket {
    m::CryptoMarket {
        asset: d.asset.clone(),
        condition_id: d.condition_id.clone(),
        question_id: d.question_id.clone(),
        up_token_id: d.up_token_id.clone(),
        down_token_id: d.down_token_id.clone(),
        up_price: d.up_price,
        down_price: d.down_price,
        expires_at_ms: d.expires_at_ms,
        round_slot: d.round_slot,
        // The descriptor carries the duration discovery built the slug from.
        // `0` (a producer that does not know) still means undeclared, so the
        // #354 gate stays silent and the configured grid applies — the same
        // live behaviour as before the field existed. A non-zero value is
        // what a later replay needs in order to refuse the wrong grid
        // instead of ageing a 5m round on a 900s clock.
        round_duration_sec: d.round_duration_sec,
        // #377 (治 #2): a live market has no archive verdict — the venue
        // answers settlement queries itself.
        archive_verdict: false,
        // #427: the plugin's own identity rides through as data.
        venue: d.venue.clone(),
        neg_risk: d.neg_risk,
        question: d.question.clone(),
    }
}

pub fn error_from_api(e: &api::CoreError) -> m::CoreError {
    let mut out = m::CoreError::new(error_code_from_api(e.code), e.message.clone());
    out.raw = e.raw.clone();
    out
}

fn error_code_from_api(c: api::CoreErrorCode) -> m::CoreErrorCode {
    use api::CoreErrorCode as A;
    use m::CoreErrorCode as C;
    match c {
        A::InvalidParams => C::InvalidParams,
        A::UnknownOrder => C::UnknownOrder,
        A::InvalidOrderState => C::InvalidOrderState,
        A::WouldCross => C::WouldCross,
        A::InvalidTickSize => C::InvalidTickSize,
        A::InvalidSize => C::InvalidSize,
        A::InsufficientFunds => C::InsufficientFunds,
        A::RiskRejected => C::RiskRejected,
        A::AccountLimit => C::AccountLimit,
        A::KillSwitchActive => C::KillSwitchActive,
        A::MarketHalted => C::MarketHalted,
        A::NotAuthenticated => C::NotAuthenticated,
        A::VenueError | A::RateLimited => C::VenueError,
        A::Timeout => C::Timeout,
        A::Internal => C::Internal,
        // #177: a kernel-side mode refusal crossing the plugin seam keeps its
        // identity — a caller must be able to tell "read-only refused" apart
        // from a generic venue or risk failure.
        A::ReadOnlyNoExecution => C::ReadOnlyNoExecution,
    }
}

fn pending_to_api(o: &m::TrackedOrder) -> api::PendingOrder {
    api::PendingOrder {
        core_order_id: o.order_id.clone(),
        token_id: o.token_id.clone(),
        condition_id: o.condition_id.clone(),
        side: o.side,
        fill_policy: o.mode,
        price: o.price,
        size: o.size,
        internal_key: o.internal_key.clone(),
        strategy: o.strategy.clone(),
        asset: o.asset.clone(),
        direction: o.direction.clone(),
        round_slot: o.round_slot,
    }
}

/// #175: whose book a venue-routed fill moves, resolved from OME FACTS, not a
/// default constant.
///
/// `api::MarketFill` carries no account (the market-plugin ABI predates E28's
/// per-account grain), so the host must prove one before it can build a core
/// `Fill` — whose `account_id` is required. Two proofs, in order:
///
/// 1. the external order id names a tracked order → that order's account;
/// 2. otherwise exactly ONE live order on (token, side) → its account.
///
/// Zero or 2+ candidates = `None`, and the caller REFUSES the fill loudly. It
/// used to be stamped `default_account_id()`, which is how a non-default
/// account's execution landed in the default book (the #175 cross-account
/// defect on the live channel; the reconcile channel had its own copy).
fn account_for_market_fill(
    core: &mut Core,
    venue: &str,
    f: &api::MarketFill,
    now_ms: i64,
) -> Option<m::AccountId> {
    if let Some(acct) = core.account_for_market_fill(&f.order_id, &f.token_id, f.side) {
        return Some(acct);
    }
    // No provable owner: record it as an unattributed fill (report + RiskAlert
    // + audit row) instead of booking it somewhere.
    core.park_unattributed_venue_fill(
        crate::reconcile::UnattributedFill {
            venue: venue.to_string(),
            venue_order_id: f.order_id.clone(),
            trade_id: f.trade_id.clone().unwrap_or_default(),
            token_id: f.token_id.clone(),
            account: None,
            side: f.side,
            size: f.size,
            price: f.price,
            ts_ms: f.ts_ms,
            reason: crate::reconcile::UnattributedReason::MissingAccount,
        },
        now_ms,
    );
    None
}

fn fill_from_api(f: &api::MarketFill, account: m::AccountId) -> m::Fill {
    m::Fill {
        order_id: f.order_id.clone(),
        trade_id: f.trade_id.clone(),
        token_id: f.token_id.clone(),
        side: f.side,
        price: f.price,
        size: f.size,
        status: f.status,
        ts_ms: f.ts_ms,
        tx_hash: f.tx_hash.clone(),
        // The venue's own maker/taker report rides straight through to the OME.
        maker: f.maker,
        // #175: proven above (`account_for_market_fill`), never defaulted. The
        // pre-fix `m::default_account_id()` here is the live-channel half of
        // the cross-account defect: a venue fill belonging to a non-default
        // account was booked into the default book, and the two books' cash
        // never met again.
        account_id: account,
        venue_fee_usd: f.venue_fee_usd,
    }
}

fn snapshot_from_api(
    s: &api::ReconcileSnapshot,
    cash_owner: Option<&m::AccountId>,
) -> crate::reconcile::VenueSnapshot {
    crate::reconcile::VenueSnapshot {
        open_order_ids: s.open_order_ids.clone(),
        trades: s
            .trades
            .iter()
            .map(|t| crate::reconcile::VenueTrade {
                venue_order_id: t.venue_order_id.clone(),
                trade_id: t.trade_id.clone(),
                token_id: t.token_id.clone(),
                side: t.side,
                size: t.size,
                price: t.price,
                ts_ms: t.ts_ms,
                tx_hash: t.tx_hash.clone(),
                // The venue's role report rides through to the gap-fill synthesis.
                maker: t.maker,
                // #175: the plugin's own claim wins. Only when it says nothing
                // may the kernel contribute the one fact it owns: which account
                // this venue's CASH belongs to (the binding venue-cash reports
                // are folded into, #646). That is attribution by cash
                // custody, not a default book — and `cash_owner` is `None`
                // whenever the venue has no unique owner, in which case the
                // trade stays unattributed and the fold parks it.
                account: t.account.clone().or_else(|| cash_owner.cloned()),
                venue_fee_usd: t.venue_fee_usd,
            })
            .collect(),
        now_ms: s.now_ms,
    }
}

// ── Host ─────────────────────────────────────────────────────────────────────

/// The poll-admission gate's type: a sync predicate over one discovery-poll
/// batch, verdict = keep/drop. Shared as `Arc` so the host stays `Clone`
/// without cloning the cell.
pub type PollAdmissionGate =
    std::sync::Arc<dyn Fn(Vec<api::MarketDescriptor>) -> BoxFuture<'static, bool> + Send + Sync>;

type BookLevels = Vec<(rust_decimal::Decimal, rust_decimal::Decimal)>;

struct CoalescedBook {
    bids: BookLevels,
    asks: BookLevels,
    min_order_size: Option<rust_decimal::Decimal>,
    ts_ms: i64,
}

struct CoalescedTop {
    best_bid: Option<rust_decimal::Decimal>,
    best_ask: Option<rust_decimal::Decimal>,
    ts_ms: i64,
}

#[derive(Default)]
struct CoalesceMailbox {
    books: std::collections::HashMap<String, CoalescedBook>,
    tops: std::collections::HashMap<String, CoalescedTop>,
}

struct BookCoalescer {
    mailbox: std::sync::Mutex<CoalesceMailbox>,
    notify: tokio::sync::Notify,
    max_tick_lag_ms: i64,
}

impl BookCoalescer {
    fn new(max_tick_lag_ms: i64) -> Self {
        Self {
            mailbox: std::sync::Mutex::new(CoalesceMailbox::default()),
            notify: tokio::sync::Notify::new(),
            max_tick_lag_ms,
        }
    }

    fn push_book(&self, update: api::BookUpdate) {
        let mut mb = self
            .mailbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev_min = mb
            .books
            .get(&update.token_id)
            .and_then(|existing| existing.min_order_size);
        mb.books.insert(
            update.token_id,
            CoalescedBook {
                bids: update.bids,
                asks: update.asks,
                min_order_size: update.min_order_size.or(prev_min),
                ts_ms: update.ts_ms,
            },
        );
        drop(mb);
        self.notify.notify_one();
    }

    fn push_books(&self, updates: Vec<api::BookUpdate>, ts_ms: i64) {
        if updates.is_empty() {
            return;
        }
        let mut mb = self
            .mailbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for u in updates {
            let eff_ts = if u.ts_ms > 0 { u.ts_ms } else { ts_ms };
            let prev_min = mb
                .books
                .get(&u.token_id)
                .and_then(|existing| existing.min_order_size);
            mb.books.insert(
                u.token_id,
                CoalescedBook {
                    bids: u.bids,
                    asks: u.asks,
                    min_order_size: u.min_order_size.or(prev_min),
                    ts_ms: eff_ts,
                },
            );
        }
        drop(mb);
        self.notify.notify_one();
    }

    fn push_top(&self, update: api::TopOfBookUpdate) {
        let mut mb = self
            .mailbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        mb.tops.insert(
            update.token_id,
            CoalescedTop {
                best_bid: update.best_bid,
                best_ask: update.best_ask,
                ts_ms: update.ts_ms,
            },
        );
        drop(mb);
        self.notify.notify_one();
    }

    async fn flush(&self, core: &Arc<AsyncMutex<Core>>) {
        let (books, tops) = {
            let mut mb = self
                .mailbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if mb.books.is_empty() && mb.tops.is_empty() {
                return;
            }
            (std::mem::take(&mut mb.books), std::mem::take(&mut mb.tops))
        };
        let mut c = core.lock().await;
        let now = now_ms();
        let mut fresh_books: Vec<(String, BookLevels, BookLevels)> =
            Vec::with_capacity(books.len());
        let mut max_book_ts: i64 = 0;
        for (token_id, b) in books {
            if is_host_tick_stale(b.ts_ms, now, self.max_tick_lag_ms) {
                continue;
            }
            if let Some(min) = b.min_order_size {
                c.note_venue_min_shares(&token_id, Some(min));
            }
            if b.ts_ms > max_book_ts {
                max_book_ts = b.ts_ms;
            }
            fresh_books.push((token_id, b.bids, b.asks));
        }
        let mut applied = false;
        if !fresh_books.is_empty() {
            let batch_ts = if max_book_ts > 0 { max_book_ts } else { now };
            c.engine_on_books(fresh_books, batch_ts);
            applied = true;
        }
        for (token_id, t) in tops {
            if is_host_tick_stale(t.ts_ms, now, self.max_tick_lag_ms) {
                continue;
            }
            c.engine_on_data(
                crate::engine::DataEvent::TopOfBook {
                    token_id,
                    best_bid: t.best_bid,
                    best_ask: t.best_ask,
                    now_ms: t.ts_ms,
                },
                now,
            );
            applied = true;
        }
        if applied {
            c.notify_eval();
        }
    }
}

/// Implements [`MarketHost`] over the shared `Core`. Cloneable so each plugin
/// component can hold its own handle (hand-written `Clone`: the poll-admission
/// cell is a `Mutex<Option<Arc<_>>>`, and `Arc` already shares the gate — a
/// clone re-sees the installed one).
#[derive(Clone)]
pub struct CoreHost {
    core: Arc<AsyncMutex<Core>>,
    /// This handle's OWN plugin identity (set only by [`CoreHost::for_plugin`];
    /// the shared data-plane handle carries `""`). Scoped drains may compare
    /// against it — the settlement queues are venue-bucketed and carry no
    /// caller name across the frozen [`MarketHost`] ABI, so they need the
    /// handle to know itself.
    own_plugin: String,
    /// The SHARED "who owns untagged orders" cell, resolved once at assembly
    /// ([`CoreHost::set_active_plugin`]). Untagged round lists (legacy corpora,
    /// hosts that do not label markets) route their subscription here, and an
    /// order whose execution venue resolves to nothing drains to this plugin's
    /// executor — the single-plugin fallback. Crucially a per-plugin handle
    /// does NOT overwrite this: every executor registering itself into the
    /// shared cell would make every executor believe it owns every untagged
    /// order (issue #775).
    active_plugin: std::sync::Arc<std::sync::RwLock<String>>,
    /// B2 (轮次多族 软卸): an optional gate the session assembly installs —
    /// `None` keeps `on_round_markets` byte-identical with the historical
    /// forward (every in-process test, backtest replay and legacy host path).
    /// When present, every discovery-poll batch passes through it BEFORE the
    /// engine sees anything: a batch whose (venue, duration) family has been
    /// soft-unloaded (removed from every account's active family set) is
    /// dropped here — the instance keeps polling, its output never lands.
    /// The closure carries the session's `DataPlaneRuntime` (the active-family
    /// computation and the gauge live there); the host stays data-plane-blind.
    /// `Arc` inside the Mutex makes the whole cell trivially shareable.
    poll_admission: std::sync::Arc<std::sync::Mutex<Option<PollAdmissionGate>>>,
    /// RFC-661 M2: the `feed_source` reuse fan-out. `None` (the never-called
    /// default) keeps every host path byte-identical with the historical
    /// single-registration shape — in-process tests, replays and backtests.
    /// When the session assembly installs it (an active or bound plugin
    /// declares a `feed_source`), each upstream round batch is re-registered
    /// under every consuming venue's own identity, and each upstream book /
    /// top-of-book update is applied once per venue token copy (the re-arm
    /// `on_round_markets` ran the venue re-tags through the engine's same-slot
    /// merge, so the consumer's token copies are engine-resident and each
    /// application lands on its own row).
    feed_reuse: std::sync::Arc<std::sync::Mutex<Option<FeedReuse>>>,
    pending_cancels_len:
        std::sync::Arc<std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicUsize>>>,
    max_tick_lag_ms: i64,
    book_coalescer: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<BookCoalescer>>>>,
}

/// Default maximum queue/lock lag (ms) before `CoreHost` drops a stale market
/// event. Configured via `BK_MAX_TICK_LAG_MS` (`0` disables).
pub const DEFAULT_MAX_TICK_LAG_MS: i64 = 2_000;

const MIN_EPOCH_MS: i64 = 1_000_000_000_000;

fn resolve_max_tick_lag_ms() -> i64 {
    std::env::var("BK_MAX_TICK_LAG_MS")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&ms| ms >= 0)
        .unwrap_or(DEFAULT_MAX_TICK_LAG_MS)
}

pub(crate) fn is_host_tick_stale(tick_ts_ms: i64, now: i64, budget_ms: i64) -> bool {
    budget_ms > 0 && tick_ts_ms >= MIN_EPOCH_MS && now.saturating_sub(tick_ts_ms) > budget_ms
}

impl CoreHost {
    pub fn new(core: Arc<AsyncMutex<Core>>) -> Self {
        let cell = std::sync::Arc::new(std::sync::OnceLock::new());
        if let Ok(c) = core.try_lock() {
            let _ = cell.set(c.pending_cancels_len());
        }
        Self {
            core,
            own_plugin: String::new(),
            active_plugin: std::sync::Arc::new(std::sync::RwLock::new(String::new())),
            poll_admission: std::sync::Arc::new(std::sync::Mutex::new(None)),
            feed_reuse: std::sync::Arc::new(std::sync::Mutex::new(None)),
            pending_cancels_len: cell,
            max_tick_lag_ms: resolve_max_tick_lag_ms(),
            book_coalescer: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn with_max_tick_lag_ms(mut self, ms: i64) -> Self {
        self.max_tick_lag_ms = ms.max(0);
        self
    }

    /// Enable tick-level orderbook coalescing across all clones of this host.
    /// High-frequency WebSocket bursts overwrite the latest book per `token_id`
    /// in an in-memory mailbox without taking `core.lock()`, and a background
    /// flusher drains the deduplicated batch every `interval_ms` under a single
    /// `core.lock()` + single `notify_eval()`.
    ///
    /// Disabled (`0`) by default in `CoreHost::new` so unit tests stay
    /// synchronous.
    pub fn enable_book_coalescing(&self, interval_ms: u64) {
        if interval_ms == 0 {
            return;
        }
        let coalescer = std::sync::Arc::new(BookCoalescer::new(self.max_tick_lag_ms));
        {
            let mut slot = self
                .book_coalescer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.is_some() {
                return;
            }
            *slot = Some(std::sync::Arc::clone(&coalescer));
        }
        let core = Arc::clone(&self.core);
        tokio::spawn(async move {
            let window = std::time::Duration::from_millis(interval_ms);
            loop {
                coalescer.notify.notified().await;
                // hft-allow-sleep: bounded coalescing flush window on dedicated background task
                tokio::time::sleep(window).await;
                coalescer.flush(&core).await;
            }
        });
    }

    /// Immediately flush any coalesced orderbook updates into `Core`.
    pub async fn flush_coalesced_books(&self) {
        let coalescer = self
            .book_coalescer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(c) = coalescer {
            c.flush(&self.core).await;
        }
    }

    /// Assembly sets the active plugin name after selection (empty string =
    /// unknown: callers keep the historical fallback).
    pub fn set_active_plugin(&self, name: &str) {
        *self
            .active_plugin
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = name.to_string();
    }

    /// RFC-661 M2: install the `feed_source` fan-out. Called once by the
    /// session assembly AFTER it resolved the enablement graph (boot actives
    /// seed the declared edges; any later runtime bind appends consumers
    /// through [`FeedReuse::add_edge`] on the SAME shared cell). The default
    /// (never called) is None — every path stays the historical
    /// single-registration shape.
    pub fn set_feed_reuse(&self, reuse: FeedReuse) {
        *self
            .feed_reuse
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reuse);
    }

    /// The fan-out cell for callers that must append a runtime-declared edge
    /// (`enable_venue_at_runtime`'s consumer arm). `None` when the assembly
    /// never installed one — a session with no reuse plane keeps the
    /// historical mounts and registers nothing.
    pub fn feed_reuse(&self) -> Option<FeedReuse> {
        self.feed_reuse
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The consumer venues whose declaration names `source`'s stream — the
    /// list one upstream round batch re-registers under. Empty when the reuse
    /// cell is absent or nothing consumes `source`: the caller forwards once,
    /// the historical shape.
    fn feed_fanout_for(&self, source: &str) -> Vec<String> {
        self.feed_reuse()
            .map(|r| r.consumers_of(source))
            .unwrap_or_default()
    }

    /// #647 / #775: a handle naming ONE plugin for the executor's drains.
    ///
    /// - `own_plugin` is set to `name`: the settlement queues are
    ///   venue-bucketed inside the host and the trait's
    ///   `take_pending_redemptions`/`take_pending_merges` carry no caller name
    ///   (frozen ABI), so the handle must know itself to pull only its own
    ///   venue's claims.
    /// - `active_plugin` is SHARED (`Arc`) and deliberately NOT touched: that
    ///   cell answers "who owns untagged orders" for the whole host. A
    ///   per-handle overwrite made every executor compare itself equal to the
    ///   active owner, so every executor drained every untagged order and the
    ///   same order was submitted to multiple venues (issue #775).
    ///
    /// Data-plane handles (`clone`) keep `own_plugin == ""` and the shared
    /// active-plugin answer, exactly as before.
    pub fn for_plugin(&self, name: &str) -> Self {
        Self {
            core: Arc::clone(&self.core),
            own_plugin: name.to_string(),
            active_plugin: Arc::clone(&self.active_plugin),
            poll_admission: std::sync::Arc::clone(&self.poll_admission),
            feed_reuse: std::sync::Arc::clone(&self.feed_reuse),
            pending_cancels_len: std::sync::Arc::clone(&self.pending_cancels_len),
            max_tick_lag_ms: self.max_tick_lag_ms,
            book_coalescer: std::sync::Arc::clone(&self.book_coalescer),
        }
    }

    /// B2 (轮次多族 软卸): install the discovery poll-output gate. Called once
    /// by the session assembly AFTER the data plane exists; the default
    /// (never called) is admit-everything — the historical shape.
    pub fn set_poll_admission(&self, gate: PollAdmissionGate) {
        *self
            .poll_admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate);
    }
}

impl MarketHost for CoreHost {
    fn on_book(&self, update: api::BookUpdate) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let pre_now = now_ms();
            if is_host_tick_stale(update.ts_ms, pre_now, self.max_tick_lag_ms) {
                tracing::warn!(
                    token_id = %update.token_id,
                    tick_ts_ms = update.ts_ms,
                    lag_ms = pre_now.saturating_sub(update.ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale book dropped before core lock"
                );
                return;
            }
            let coalescer = self
                .book_coalescer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(coalescer) = coalescer {
                coalescer.push_book(update);
                return;
            }
            let mut c = self.core.lock().await;
            let now = now_ms();
            if is_host_tick_stale(update.ts_ms, now, self.max_tick_lag_ms) {
                tracing::warn!(
                    token_id = %update.token_id,
                    tick_ts_ms = update.ts_ms,
                    lag_ms = now.saturating_sub(update.ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale book dropped after waiting for core lock"
                );
                return;
            }
            c.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: update.token_id,
                    bids: update.bids,
                    asks: update.asks,
                    now_ms: update.ts_ms,
                },
                now,
            );
            c.notify_eval();
        })
    }

    /// 盘口批次原子化：整批 book 在同一次 `core.lock()` 区间里应用完。
    /// 撕裂的机理正是旧路径的「每本一把锁」—— 两次锁的间隙里维护 tick
    /// （`engine_evaluate`）可以插进来，读到 up 腿是本批、down 腿还是上一批。
    /// 批内共享一个批次时间戳（`ts_ms`），feed 层保证它来自同一次拉取。
    fn on_books<'a>(&'a self, updates: Vec<api::BookUpdate>, ts_ms: i64) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let pre_now = now_ms();
            if is_host_tick_stale(ts_ms, pre_now, self.max_tick_lag_ms) {
                tracing::warn!(
                    batch_len = updates.len(),
                    tick_ts_ms = ts_ms,
                    lag_ms = pre_now.saturating_sub(ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale book batch dropped before core lock"
                );
                return;
            }
            let coalescer = self
                .book_coalescer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(coalescer) = coalescer {
                coalescer.push_books(updates, ts_ms);
                return;
            }
            let mut c = self.core.lock().await;
            let post_now = now_ms();
            if is_host_tick_stale(ts_ms, post_now, self.max_tick_lag_ms) {
                tracing::warn!(
                    batch_len = updates.len(),
                    tick_ts_ms = ts_ms,
                    lag_ms = post_now.saturating_sub(ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale book batch dropped after waiting for core lock"
                );
                return;
            }
            for u in &updates {
                // Only apply explicit declarations: WebSocket book updates omit
                // `min_order_size` (`None`), which means "metadata absent on
                // this delta", NOT "the venue repealed its minimum order size".
                if let Some(min) = u.min_order_size {
                    c.note_venue_min_shares(&u.token_id, Some(min));
                }
            }
            c.engine_on_books(
                updates
                    .into_iter()
                    .map(|u| (u.token_id, u.bids, u.asks))
                    .collect(),
                ts_ms,
            );
            c.notify_eval();
        })
    }

    fn on_top_of_book(&self, update: api::TopOfBookUpdate) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let pre_now = now_ms();
            if is_host_tick_stale(update.ts_ms, pre_now, self.max_tick_lag_ms) {
                tracing::warn!(
                    token_id = %update.token_id,
                    tick_ts_ms = update.ts_ms,
                    lag_ms = pre_now.saturating_sub(update.ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale top-of-book dropped before core lock"
                );
                return;
            }
            let coalescer = self
                .book_coalescer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(coalescer) = coalescer {
                coalescer.push_top(update);
                return;
            }
            let mut c = self.core.lock().await;
            let now = now_ms();
            if is_host_tick_stale(update.ts_ms, now, self.max_tick_lag_ms) {
                tracing::warn!(
                    token_id = %update.token_id,
                    tick_ts_ms = update.ts_ms,
                    lag_ms = now.saturating_sub(update.ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale top-of-book dropped after waiting for core lock"
                );
                return;
            }
            c.engine_on_data(
                crate::engine::DataEvent::TopOfBook {
                    token_id: update.token_id,
                    best_bid: update.best_bid,
                    best_ask: update.best_ask,
                    now_ms: update.ts_ms,
                },
                now,
            );
            c.notify_eval();
        })
    }

    fn on_spot(&self, update: api::SpotUpdate) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let pre_now = now_ms();
            if is_host_tick_stale(update.ts_ms, pre_now, self.max_tick_lag_ms) {
                tracing::warn!(
                    asset = %update.asset,
                    tick_ts_ms = update.ts_ms,
                    lag_ms = pre_now.saturating_sub(update.ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale spot tick dropped before core lock"
                );
                return;
            }
            let mut c = self.core.lock().await;
            let now = now_ms();
            if is_host_tick_stale(update.ts_ms, now, self.max_tick_lag_ms) {
                tracing::warn!(
                    asset = %update.asset,
                    tick_ts_ms = update.ts_ms,
                    lag_ms = now.saturating_sub(update.ts_ms),
                    budget_ms = self.max_tick_lag_ms,
                    "stale spot tick dropped after waiting for core lock"
                );
                return;
            }
            let before_fp = c.engine().as_ref().map(|e| e.inputs_fingerprint());
            c.engine_on_data(
                crate::engine::DataEvent::Spot {
                    asset: update.asset,
                    price: update.price,
                    now_ms: update.ts_ms,
                    trade_time: update.trade_time,
                },
                now,
            );
            let after_fp = c.engine().as_ref().map(|e| e.inputs_fingerprint());
            if before_fp != after_fp || before_fp.is_none() {
                c.notify_eval();
            }
        })
    }

    #[allow(clippy::collapsible_if)]
    fn on_round_markets(&self, markets: Vec<api::MarketDescriptor>) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            // B2 (轮次多族 软卸): the poll-output gate, when the assembly
            // installed one. A soft-unloaded family's batch is dropped
            // BEFORE any state moves — no engine event, no subscription.
            // Default (no gate): admit-everything, the historical shape.
            // Take the gate out of the std::Mutex BEFORE invoking it: the gate
            // blocks waiting for the Core lock, and holding the std Mutex
            // across that block makes every concurrent poll task line up behind
            // one worker-bound guard instead of each waiting on its own worker
            // (#24).
            let gate = self
                .poll_admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .cloned();
            if let Some(gate) = gate {
                if !gate(markets.clone()).await {
                    return false;
                }
            }
            let now = now_ms();
            let models: Vec<m::CryptoMarket> = markets.iter().map(market_from_api).collect();
            // The plugin's own name: multi-plugin data planes key feeds (and
            // the #498 top-up predicate) on the venue, so the subscription for
            // this batch lands on the CALLING plugin's control — never on a
            // sibling venue's. Untagged lists (legacy corpora, hosts that do
            // not label markets) fall back to the registry's active plugin —
            // the single-plugin behaviour; an empty fallback keeps "" (the
            // legacy feed bucket) rather than guessing a venue.
            let fallback = self
                .active_plugin
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let plugin = markets
                .first()
                .map(|m| m.venue.as_str())
                .filter(|v| !v.is_empty())
                .unwrap_or(fallback.as_str());
            // Single lock: register the round (engine_on_data opens the family
            // clock). Subscription is NO LONGER done here: every discovery
            // loop owns its feed and subscribes the per-venue UNION of all its
            // families' tokens once per tick (see the plugin's discovery
            // module). `on_round_markets` used to `subscribe_tokens(REPLACE)`
            // per batch, so Polymarket's five round families (300/900/1h/4h/daily)
            // kept evicting each other's subscription slot — each family's book
            // was only re-polled once every poll_sec × family_count, which read
            // to strategies as a stalled price feed. Registration and
            // subscription are now separate concerns: registration stays here
            // (per-family, clock-correct), subscription moves to discovery
            // (per-venue union, one set_tokens per tick).
            let mut c = self.core.lock().await;
            c.engine_on_data(
                crate::engine::DataEvent::RoundMarkets {
                    markets: models,
                    now_ms: now,
                },
                now,
            );
            c.notify_eval();
            drop(c);
            // RFC-661 M2 (feed_source 复用管道): one upstream round batch feeds
            // every consumer venue. Each consumer re-registers the SAME batch
            // under ITS OWN venue tag so the engine's scanner holds the
            // consumer's own `(venue, token)` rows (M1's dual-key table). The
            // consumer registration lands AFTER the source's — the engine's
            // same-slot merge then admits the consumer's batch as fresh rows
            // (its venue tag differs, its tokens as byte strings are already
            // known but its venue identity is its own). Consumer-side
            // subscription is the consumer discovery's own concern (parasitic
            // consumers that mount nothing ride the source's upstream, as
            // before); the source's control is deliberately NOT re-poked here:
            // its set_tokens is REPLACE semantics, and a consumer's token copy
            // would evict the source's own set (one upstream connection serving
            // one union — the source re-subscribes on its own rollovers).
            let fanout = self.feed_fanout_for(plugin);
            for consumer in fanout {
                let mut re_tagged: Vec<api::MarketDescriptor> = markets.clone();
                for d in re_tagged.iter_mut() {
                    d.venue = consumer.clone();
                }
                self.core.lock().await.engine_on_data(
                    crate::engine::DataEvent::RoundMarkets {
                        markets: re_tagged.iter().map(market_from_api).collect(),
                        now_ms: now,
                    },
                    now,
                );
            }
            true
        })
    }

    fn subscribe_tokens<'a>(&'a self, plugin: &str, tokens: Vec<String>) -> BoxFuture<'a, ()> {
        let plugin = plugin.to_string();
        Box::pin(async move {
            let c = self.core.lock().await;
            // #182: every publish the entry makes is a SYNCHRONOUS `try_send`
            // control. Nothing in this guard scope may suspend — a suspend
            // point here would hold the process-wide Core lock across a
            // feed's channel write, serialising every account's reads behind
            // it.
            //
            // #183: the three-state routing (configured → union, other venue
            // has an account → empty, no accounts anywhere → pass through) is
            // `Core::republish_venue_subscription`'s — the ONE spelling. This
            // host facade only adds the guard and the plugin-name ownership.
            c.republish_venue_subscription(&plugin, tokens);
        })
    }

    fn data_family_plan<'a>(
        &'a self,
        venue: &str,
    ) -> BoxFuture<'a, blitzkrieg_market_api::DataFamilyPlan> {
        let venue = venue.to_string();
        Box::pin(async move {
            let c = self.core.lock().await;
            let plane = c.family_feed();
            if !plane.venue_is_configured(&venue) {
                if plane.inspect().venues_with_accounts.is_empty() {
                    return blitzkrieg_market_api::DataFamilyPlan::Unspecified;
                }
                return blitzkrieg_market_api::DataFamilyPlan::Silent;
            }
            blitzkrieg_market_api::DataFamilyPlan::Active {
                live: plane.live_families(&venue),
                placeholder: plane.placeholder_families(&venue),
            }
        })
    }

    fn install_subscription_control<'a>(
        &'a self,
        plugin: &str,
        control: Arc<dyn api::SubscriptionControl>,
    ) -> BoxFuture<'a, ()> {
        let plugin = plugin.to_string();
        Box::pin(async move {
            self.core.lock().await.set_subscription(&plugin, control);
        })
    }

    fn take_pending_orders<'a>(&'a self, plugin: &str) -> BoxFuture<'a, Vec<api::PendingOrder>> {
        let plugin = plugin.to_string();
        Box::pin(async move {
            let c = self.core.lock().await;
            // Per-venue executor drain (multi-plugin): each executor pulls only
            // the orders whose EXECUTION venue names ITS plugin — the placing
            // account's binding resolves its OWN (venue, token) dual-key row
            // (RFC-661 M1: a shared token carries one row per venue, so the
            // account dimension is what keeps the poly account's order off
            // the REAL venue's executor, and the reverse). An order whose
            // execution venue resolves to nothing is UNTAGGED and routes to
            // the ACTIVE plugin's drain — the single-plugin fallback the
            // task pins. `active` is the SHARED assembly cell (issue #775):
            // a per-handle copy would make every executor believe it is the
            // active owner, and every untagged order would be submitted by
            // every executor. When no active plugin was ever set (hosts that
            // skipped `set_active_plugin`, most in-process tests), the
            // legacy "" bucket takes ALL orders: the exact pre-routing
            // behaviour. Single pass over `live_orders()` order, so the
            // drain order the historical bridge saw is untouched.
            let active = self
                .active_plugin
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let legacy_all = active.is_empty();
            c.pending_unbound()
                .iter()
                .filter(|o| {
                    let venue = c.execution_venue_of(o.account_id.as_str(), &o.token_id);
                    legacy_all || venue == plugin || (venue.is_empty() && plugin == active)
                })
                .map(pending_to_api)
                .collect()
        })
    }

    fn take_pending_cancels<'a>(&'a self, plugin: &str) -> BoxFuture<'a, Vec<String>> {
        if let Some(len) = self.pending_cancels_len.get()
            && len.load(std::sync::atomic::Ordering::Acquire) == 0
        {
            return Box::pin(std::future::ready(Vec::new()));
        }
        let plugin = plugin.to_string();
        Box::pin(async move {
            let mut c = self.core.lock().await;
            let _ = self.pending_cancels_len.set(c.pending_cancels_len());
            // Per-venue cancel drain: the queue is take-once, so with multiple
            // executors each must pull only ITS venue's ids — a sibling
            // swallowing them first would strand the cancel forever (the
            // resting orphan). Untagged ids (order placed before the round
            // list carried a venue label) fall back to the ACTIVE plugin's
            // drain, matching the orders-drain fallback; hosts that never set
            // an active plugin get the whole queue under the legacy "" bucket
            // — the pre-routing behaviour.
            let active = self
                .active_plugin
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let untagged_fallback = plugin == active && !active.is_empty();
            let legacy_all = active.is_empty();
            if legacy_all {
                c.take_pending_venue_cancels()
            } else {
                c.take_pending_venue_cancels_for_venue(&plugin, untagged_fallback)
            }
        })
    }

    fn wait_order_activity(&self) -> Option<BoxFuture<'_, ()>> {
        Some(Box::pin(async move {
            let notified = {
                let c = self.core.lock().await;
                let mut fut = Box::pin(c.order_activity_notify().notified_owned());
                fut.as_mut().enable();
                fut
            };
            notified.await;
        }))
    }

    fn wait_order_activity_for<'a>(&'a self, plugin: &str) -> Option<BoxFuture<'a, ()>> {
        let plugin = plugin.to_string();
        Some(Box::pin(async move {
            let active = self
                .active_plugin
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let untagged_fallback = plugin == active && !active.is_empty();
            let legacy_all = active.is_empty();
            let notified = {
                let c = self.core.lock().await;
                let has_orders = c.pending_unbound().iter().any(|o| {
                    let venue = c.execution_venue_of(o.account_id.as_str(), &o.token_id);
                    legacy_all || venue == plugin || (venue.is_empty() && plugin == active)
                });
                if has_orders
                    || c.has_pending_venue_cancels_for_venue(&plugin, untagged_fallback, legacy_all)
                {
                    return;
                }
                let mut fut = Box::pin(c.order_activity_notify().notified_owned());
                fut.as_mut().enable();
                fut
            };
            notified.await;
        }))
    }

    fn on_order_accepted(&self, core_order_id: &str, venue_order_id: &str) -> BoxFuture<'_, ()> {
        let (core_id, venue_id) = (core_order_id.to_string(), venue_order_id.to_string());
        Box::pin(async move {
            let mut c = self.core.lock().await;
            if let Err(e) = c.bind_venue(&core_id, venue_id, now_ms()) {
                c.emit_error(e);
            }
        })
    }

    fn on_order_rejected(
        &self,
        core_order_id: &str,
        error: Option<api::CoreError>,
    ) -> BoxFuture<'_, ()> {
        let core_id = core_order_id.to_string();
        Box::pin(async move {
            let err = error.map(|e| error_from_api(&e));
            let mut c = self.core.lock().await;
            if let Err(e) = c.reject_live_result(&core_id, err, now_ms()) {
                c.emit_error(e);
            }
        })
    }

    fn on_place_timeout(&self, core_order_id: &str) -> BoxFuture<'_, ()> {
        let core_id = core_order_id.to_string();
        Box::pin(async move {
            let mut c = self.core.lock().await;
            c.note_place_timeout(&core_id);
        })
    }

    fn on_fill(&self, fill: api::MarketFill) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            eprintln!(
                "core: ws fill: order={} size={} price={} maker={:?}",
                fill.order_id, fill.size, fill.price, fill.maker
            );
            let mut c = self.core.lock().await;
            let now = now_ms();
            // #175: the venue fill must name whose cash it moved. Proven from
            // the OME's own order book; unprovable = refused and reported
            // (never stamped `default`). The handle's own plugin names the
            // venue for the record ("" on a shared data-plane handle).
            let venue = self.own_plugin.clone();
            let Some(account) = account_for_market_fill(&mut c, &venue, &fill, now) else {
                return;
            };
            if let Err(e) = c.ingest_fill(fill_from_api(&fill, account), now) {
                c.emit_error(e);
            }
        })
    }

    fn on_order_live(&self, venue_order_id: &str) -> BoxFuture<'_, ()> {
        let venue_id = venue_order_id.to_string();
        Box::pin(async move {
            let mut c = self.core.lock().await;
            if let Some(core_id) = c.core_id_for_venue(&venue_id) {
                let _ = c.confirm_live(&core_id, now_ms());
            }
        })
    }

    fn on_order_cancelled(&self, venue_order_id: &str) -> BoxFuture<'_, ()> {
        let venue_id = venue_order_id.to_string();
        Box::pin(async move {
            let mut c = self.core.lock().await;
            if let Some(core_id) = c.core_id_for_venue(&venue_id) {
                // #184: this callback IS the venue's cancel acknowledgement —
                // the only honest proof that the order is off the book. It
                // terminalises and releases; `cancel` (the withdrawal REQUEST)
                // deliberately does neither.
                if let Err(e) = c.confirm_venue_cancel(&core_id, &venue_id, now_ms()) {
                    c.emit_error(e);
                }
            }
        })
    }

    fn on_reconcile(&self, snapshot: api::ReconcileSnapshot) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // This handle is the executor's own bucket (`for_plugin`), so the
            // name it carries IS the venue that fetched this snapshot — the
            // sweep is authoritative for that venue only. The shared data-plane
            // handle carries "" (legacy single-venue all-take), and falls back
            // to the assembly's `active_plugin` exactly as before.
            let own = self.own_plugin.clone();
            let venue = if own.is_empty() {
                self.active_plugin
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            } else {
                own
            };
            let mut c = self.core.lock().await;
            // #175: attribution source of last resort — the account this
            // venue's CASH belongs to (the same binding the venue balance
            // reports fold into, #646). `None` = the venue has no unique owner,
            // and then a trade the plugin did not attribute itself stays
            // unattributed: the fold parks it instead of picking a book.
            let cash_owner = c.account_owning_venue_cash(&venue);
            // Trades for KNOWN orders go through the OME reconcile; trades for
            // orders the core never issued (manual closes on the venue) ride
            // through as well — the core folds them into the position book, by
            // (account, token), instead of dropping them (the ghost-position
            // bug).
            let snap = snapshot_from_api(&snapshot, cash_owner.as_ref());
            let tracked = snap
                .trades
                .iter()
                .filter(|t| c.core_id_for_venue(&t.venue_order_id).is_some())
                .count();
            eprintln!(
                "core: reconcile: trades={} tracked={} untracked/manual={}",
                snap.trades.len(),
                tracked,
                snap.trades.len() - tracked
            );
            match c.reconcile_for_venue(snap, &venue) {
                Ok(report) => {
                    for a in &report.actions {
                        eprintln!("core: reconcile action: {a:?}");
                    }
                    if !report.suspect_ghost_ids.is_empty() {
                        eprintln!("core: reconcile ghosts: {:?}", report.suspect_ghost_ids);
                    }
                }
                Err(e) => c.emit_error(e),
            }
        })
    }

    fn on_reconcile_failed<'a>(
        &'a self,
        venue: &'a str,
        error: api::CoreError,
    ) -> BoxFuture<'a, ()> {
        let e = error_from_api(&error);
        Box::pin(async move {
            let mut c = self.core.lock().await;
            c.on_venue_reconcile_failed(venue, e, now_ms());
        })
    }

    fn on_self_check<'a>(
        &'a self,
        venue: &'a str,
        report: api::SelfCheckReport,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.core.lock().await.on_venue_self_check(venue, report);
        })
    }

    fn seed_balance(&self, venue: &str, balance: rust_decimal::Decimal) -> BoxFuture<'_, ()> {
        let venue = venue.to_string();
        Box::pin(async move {
            self.core.lock().await.realign_venue_cash(&venue, balance);
        })
    }

    fn venue_free_balance(&self, venue: &str, free: rust_decimal::Decimal) -> BoxFuture<'_, ()> {
        let venue = venue.to_string();
        Box::pin(async move {
            // The reserved-aware fold (drift killer / drift surface) lives on
            // Core and routes by the venue's own bound account (#532).
            self.core.lock().await.fold_venue_free(&venue, free);
        })
    }

    fn known_venue_order_ids(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            self.core
                .lock()
                .await
                .known_venue_ids()
                .into_iter()
                .collect()
        })
    }

    fn note_orphan_cancelled(&self, venue_order_id: &str) -> BoxFuture<'_, ()> {
        let id = venue_order_id.to_string();
        Box::pin(async move {
            self.core.lock().await.note_orphan_cancelled(&id);
        })
    }

    fn report_error(&self, error: api::CoreError) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.core.lock().await.emit_error(error_from_api(&error));
        })
    }

    // ── Settlement & redemption (issue #175) ─────────────────────────────────

    fn take_settlement_queries(&self) -> BoxFuture<'_, Vec<api::SettlementQuery>> {
        Box::pin(async move {
            let now = now_ms();
            let mut c = self.core.lock().await;
            c.take_settlement_queries(now)
        })
    }

    fn on_market_resolution(&self, resolution: api::MarketResolution) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let now = now_ms();
            let mut c = self.core.lock().await;
            c.on_market_resolution(resolution, now);
        })
    }

    fn take_pending_redemptions(&self) -> BoxFuture<'_, Vec<api::RedemptionRequest>> {
        // #647: the request now carries its own venue, and this drain hands
        // out only ITS bucket — the handle's OWN plugin name (`for_plugin`
        // sets it at assembly; the shared data-plane handle carries ""). It
        // is deliberately NOT the shared `active_plugin` cell (issue #775):
        // that cell is host-wide, and every executor reading it would drain
        // the same requests. Legacy hosts that never set a bucket name take
        // ALL claims: the pre-routing single-consumer behaviour,
        // byte-identical. A sibling executor can therefore never redeem a
        // foreign venue's claim (the old global-queue cross-post burned only
        // a retry — the bytes32 parse or zero-payout audit refused it — but
        // the retry-and-alert churn is exactly what this split ends).
        Box::pin(async move {
            let now = now_ms();
            let bucket = self.own_plugin.clone();
            let mut c = self.core.lock().await;
            if bucket.is_empty() {
                c.take_pending_redemptions(now)
            } else {
                // The handle's own bucket is also the untagged fallback: a
                // claim stamped before the venue labels existed (legacy
                // journal) drains to the single active plugin, as before.
                c.take_pending_redemptions_for_venue(&bucket, true, now)
            }
        })
    }

    fn on_redemption_result(&self, result: api::RedemptionResult) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let now = now_ms();
            let mut c = self.core.lock().await;
            c.on_redemption_result(result, now);
        })
    }

    fn take_pending_merges(&self) -> BoxFuture<'_, Vec<api::MergeRequest>> {
        // #647: same verdict as `take_pending_redemptions` — the request
        // carries its own venue, this drain hands out only its bucket (the
        // handle's OWN plugin name from `for_plugin`, never the shared
        // assembly-wide `active_plugin` cell; empty = legacy all-take), and a
        // foreign condition_id merge (burned nothing, reverts no-op) can no
        // longer be handed to a sibling venue's bridge at all.
        Box::pin(async move {
            let now = now_ms();
            let bucket = self.own_plugin.clone();
            let mut c = self.core.lock().await;
            if bucket.is_empty() {
                c.take_pending_merges(now)
            } else {
                c.take_pending_merges_for_venue(&bucket, true, now)
            }
        })
    }

    fn on_merge_result(&self, result: api::MergeResult) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let now = now_ms();
            let mut c = self.core.lock().await;
            c.on_merge_result(result, now);
        })
    }
}

#[cfg(test)]
mod tests;

/// Regression coverage for the poison-heal policy above (issue #1275, step 1).
///
/// Kept inline in `host.rs` (rather than in `host/tests.rs`) because the
/// change's blast radius is this one file, and it lets the source-scan assert
/// the exact file that ships.
#[cfg(test)]
mod poison_heal_tests {
    use super::*;

    /// A panic while holding one of the host's locks must NOT wedge every later
    /// access: the poisoned cell is recovered with `into_inner()` and stays
    /// readable/writable. Also pins the accepted trade-off — the half-written
    /// state left by the panicking holder is what the healed reads then see.
    #[test]
    fn poison_is_healed_and_the_cell_stays_usable() {
        let reuse = FeedReuse::default();
        assert!(reuse.add_edge("consumer", "source"));

        let edges = std::sync::Arc::clone(&reuse.edges);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = edges.write().unwrap();
            // A partial write followed by a panic is exactly the state a
            // poisoned lock exposes after healing.
            guard.push(FeedReuseEdge {
                consumer: "half".to_string(),
                source: "written".to_string(),
            });
            panic!("holder panicked while holding the edges lock");
        }));
        assert!(panicked.is_err(), "the holder must have panicked");
        assert!(
            edges.read().is_err(),
            "a panic inside the write section must poison the lock, otherwise \
             this test proves nothing"
        );

        // The host's accessors heal instead of panicking...
        assert!(reuse.add_edge("consumer2", "source"));
        let mut consumers = reuse.consumers_of("source");
        consumers.sort();
        assert_eq!(
            consumers,
            vec!["consumer".to_string(), "consumer2".to_string()],
            "reads after healing must see the pre-panic edge and the new one"
        );
        assert!(reuse.consumes("consumer2", "source"));

        // ...which means the half-write is visible. That is the documented
        // trade-off (advisory routing metadata, not money), asserted so any
        // future change to the policy has to be deliberate.
        assert!(
            reuse.consumes("half", "written"),
            "healing exposes the panicking holder's partial write by design"
        );
    }

    /// The regression itself: no lock-poisoning `expect` may return to the
    /// production region of this file. Scans the shipped source text rather
    /// than a hand-maintained list, so a future edit that reintroduces one
    /// fails here.
    #[test]
    fn production_source_has_no_poison_expect() {
        let src = include_str!("host.rs");
        // Everything from the first `#[cfg(test)]` onward is test code (both
        // this module and `mod tests;`); the host lives before it.
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            production.len() > 10_000 && production.contains("fn add_edge"),
            "source scan looked at the wrong region: {} bytes",
            production.len()
        );
        let offenders: Vec<(usize, &str)> = production
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains(".expect(") && line.contains("poisoned"))
            .collect();
        assert!(
            offenders.is_empty(),
            "lock-poisoning expects are back in production code (heal instead, \
             see the top-of-file policy): {:?}",
            offenders
        );
    }

    #[tokio::test]
    async fn book_coalescer_merges_burst_and_preserves_min_order_size() {
        use rust_decimal_macros::dec;
        let mut core_val = Core::new(crate::service::CoreConfig::default());
        core_val.enable_engine(crate::engine::Engine::new(
            crate::engine::EngineConfig::default(),
        ));
        let core = Arc::new(AsyncMutex::new(core_val));
        let host = CoreHost::new(core.clone()).with_max_tick_lag_ms(0);
        // Use a large window so flush_coalesced_books deterministically drains the burst.
        host.enable_book_coalescing(60_000);

        // First update carries min_order_size = 5; subsequent 20 WS deltas omit it.
        host.on_books(
            vec![api::BookUpdate {
                token_id: "tok-up".into(),
                bids: vec![(dec!(0.40), dec!(10))],
                asks: vec![(dec!(0.42), dec!(10))],
                ts_ms: 1_000,
                min_order_size: Some(dec!(5)),
            }],
            1_000,
        )
        .await;
        for i in 1..=20_i64 {
            let bid = dec!(0.40) + rust_decimal::Decimal::new(i, 3);
            let ask = bid + dec!(0.02);
            host.on_book(api::BookUpdate {
                token_id: "tok-up".into(),
                bids: vec![(bid, dec!(12))],
                asks: vec![(ask, dec!(12))],
                ts_ms: 1_000 + i,
                min_order_size: None,
            })
            .await;
        }
        host.flush_coalesced_books().await;

        let c = core.lock().await;
        let eng = c.engine().expect("engine installed");
        assert_eq!(
            eng.venue_min_shares("tok-up"),
            Some(dec!(5)),
            "coalesced WS deltas without min_order_size must preserve prior min_order_size"
        );
        let snap = eng.book_snapshot("tok-up").expect("coalesced book applied");
        assert_eq!(
            snap.best_bid,
            dec!(0.420),
            "coalesced book must carry the latest burst bid"
        );
    }
}
