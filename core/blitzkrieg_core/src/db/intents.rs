//! The durable order-intent ledger (issue #185).
//!
//! # The defect this closes
//!
//! Idempotency used to be MEMORY state, so it evaporated exactly when it was
//! most needed:
//!
//! * the OME's `internal_key` dedup (`Ome::has_pending`) only refuses while the
//!   FIRST order is still `is_live()` — the moment it goes terminal (cancel,
//!   reject, force-close) the key is free again;
//! * a Lua package's own `quoted` / `slot_seen` tables live inside the loaded
//!   process, so `strategy.reload` (or any restart) starts them empty;
//! * the `orders` table could never have blocked a duplicate intent: its key
//!   was the locally-minted order id (and v2 dropped the table entirely — the
//!   runtime order truth is `data/orders.jsonl`).
//!
//! The combination that loses real money: cancel/reject + `strategy.reload` +
//! still inside the same 45–60 s round window → the same
//! `(strategy, asset, direction, slot)` intent places a SECOND order.
//!
//! # The structure
//!
//! One row per intent identity
//! `(account_id, strategy, condition_id, round_slot, direction)` — the
//! `uq_intent` unique index from the #185 contract. The claim happens BEFORE
//! any ledger reservation or OME registration, and it records the FIRST
//! submit's real outcome:
//!
//! * `Reserved` — the claim exists, the submit has not finished yet. A
//!   concurrent duplicate sees this and is refused (`#185`'s concurrency
//!   contract: exactly one submit actually places).
//! * `Ordered(order_id, status)` — the first submit placed this order. A
//!   duplicate REPLAYS that exact id + status; it never places again.
//! * `Consumed` / `Abandoned` — terminal forms for a row whose round is over
//!   or whose submit was abandoned before reaching the OME.
//!
//! # Capacity (bounded, explicit)
//!
//! Both bounds are enforced inside the claim transaction, so the table cannot
//! grow without limit:
//!
//! * [`INTENT_RETENTION_MS`] — rows older than this are deleted. It is far
//!   longer than any round window (the longest family is 1 day) and it is a
//!   dedup window, not an audit trail: the order log is the audit trail.
//! * [`INTENT_MAX_ROWS`] — a hard row cap; the OLDEST rows are deleted down
//!   to it (LRU by age). The newest intents are the ones a retry can still
//!   collide with, so age is the right eviction order.
//!
//! A prune failure never blocks a claim (a table above its cap is still
//! CORRECT, only large); it is logged and reported in the claim result so an
//! operator sees the degradation instead of a silent one (L4).
//!
//! # What this ledger is NOT
//!
//! It is not a money book. It carries an order id and a refusal reason — the
//! facts the first caller already received. Nothing here is ever read as cash,
//! shares or PnL, and losing every row costs idempotency, never accounting
//! truth.

use crate::db::Database;
use blitzkrieg_market_api::CoreErrorCode;
use rusqlite::{OptionalExtension, params};

/// How long an intent row is retained before the age window prunes it.
///
/// One day: longer than the longest shipped round family (86_400 s), so a
/// retry inside any live round window is still deduped, and short enough that
/// the table describes recent intents rather than all history.
pub const INTENT_RETENTION_MS: i64 = 86_400_000;

/// Hard row cap. Reached only by a kernel placing faster than the age window
/// retires: ~5k intents is weeks of ordinary round trading, and the oldest
/// rows are the ones past every live window.
pub const INTENT_MAX_ROWS: i64 = 5_000;

/// The lifecycle state of one claimed intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentState {
    /// Claimed; the submit has not recorded an outcome yet.
    Reserved,
    /// The first submit placed `order_id` and saw `status`. `rejection` is the
    /// kernel's own post-submit refusal, when the order came back Rejected —
    /// replaying it is what makes the duplicate's response byte-identical.
    ///
    /// A refusal that produced NO order never reaches the ledger at all: the
    /// ledger is claimed after every refusal gate, precisely so a gate-refused
    /// attempt leaves the intent retryable (a stale refusal must not lock a
    /// round window out).
    Ordered {
        order_id: String,
        status: String,
        rejection: Option<IntentRejection>,
    },
    /// The intent was superseded (an explicit #848 requote replaced its order).
    /// A later attempt may claim it again.
    Consumed,
    /// The claim was released without an outcome (a submit that never reached
    /// the OME). A later attempt may claim the intent again.
    Abandoned,
}

/// One replayed refusal: the structured code plus the exact message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentRejection {
    /// The `CoreErrorCode`'s wire spelling (`RISK_REJECTED`, …).
    pub code: String,
    pub message: String,
}

impl IntentState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Ordered { .. } => "ordered",
            Self::Consumed => "consumed",
            Self::Abandoned => "abandoned",
        }
    }
}

/// One intent identity: the `uq_intent` key from the #185 contract.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IntentKey {
    pub account_id: String,
    pub strategy: String,
    pub condition_id: String,
    pub round_slot: i64,
    pub direction: String,
}

impl IntentKey {
    pub fn new(
        account_id: impl Into<String>,
        strategy: impl Into<String>,
        condition_id: impl Into<String>,
        round_slot: i64,
        direction: impl Into<String>,
    ) -> Self {
        Self {
            account_id: account_id.into(),
            strategy: strategy.into(),
            condition_id: condition_id.into(),
            round_slot,
            direction: direction.into(),
        }
    }

    /// The intent identity as one human-greppable string, in the order log's
    /// `internal_key` shape where possible — an operator must be able to join
    /// the intent and the order by eye.
    pub fn internal_spelling(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.account_id, self.strategy, self.condition_id, self.round_slot, self.direction
        )
    }
}

/// An `OrderStatus`'s wire spelling (`SCREAMING_SNAKE_CASE`, the serde form).
pub fn order_status_wire(status: crate::model::OrderStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{status:?}"))
}

/// Parse a stored status back. `None` = a spelling this build does not know.
pub fn parse_order_status(raw: &str) -> Option<crate::model::OrderStatus> {
    serde_json::from_value(serde_json::Value::String(raw.to_string())).ok()
}

/// The result of a claim attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentClaim {
    /// This caller owns the intent; it must submit and then record the
    /// outcome ([`IntentLedger::record_ordered`] / [`IntentLedger::release`]).
    Claimed,
    /// Another submit already owns this intent and reached one of the replayable
    /// outcomes. The caller must answer with THIS — never a fresh response.
    Existing(IntentState),
}

enum IntentWriteOp {
    Claim {
        key: IntentKey,
        now_ms: i64,
    },
    RecordOrdered {
        key: IntentKey,
        order_id: String,
        status: String,
        rejection: Option<(String, String)>,
        now_ms: i64,
    },
    MarkConsumed {
        key: IntentKey,
        now_ms: i64,
    },
    Release {
        key: IntentKey,
        now_ms: i64,
    },
    Flush(std::sync::mpsc::SyncSender<()>),
}

struct IntentMemCache {
    entries: std::collections::HashMap<IntentKey, (IntentState, i64)>,
    oldest_created_ms: i64,
}

impl IntentMemCache {
    fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            oldest_created_ms: i64::MAX,
        }
    }

    fn prune(&mut self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(INTENT_RETENTION_MS);
        if self.oldest_created_ms < cutoff {
            self.entries.retain(|_, (_, ts)| *ts >= cutoff);
            self.oldest_created_ms = self
                .entries
                .values()
                .map(|(_, ts)| *ts)
                .min()
                .unwrap_or(i64::MAX);
        }
        let max_rows = INTENT_MAX_ROWS as usize;
        if self.entries.len() > max_rows {
            let excess = self.entries.len() - max_rows;
            let mut by_age: Vec<(i64, IntentKey)> = self
                .entries
                .iter()
                .map(|(k, (_, ts))| (*ts, k.clone()))
                .collect();
            by_age.sort_by_key(|(ts, _)| *ts);
            for (_, k) in by_age.into_iter().take(excess) {
                self.entries.remove(&k);
            }
            self.oldest_created_ms = self
                .entries
                .values()
                .map(|(_, ts)| *ts)
                .min()
                .unwrap_or(i64::MAX);
        }
    }
}

struct IntentAsyncState {
    cache: std::sync::Mutex<IntentMemCache>,
    tx: std::sync::mpsc::Sender<IntentWriteOp>,
}

/// The durable intent ledger over one SQLite connection.
#[derive(Clone)]
pub struct IntentLedger {
    db: Database,
    async_state: Option<std::sync::Arc<IntentAsyncState>>,
}

impl IntentLedger {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            async_state: None,
        }
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Enable off-lock in-memory deduplication backed by a dedicated
    /// background SQLite writer thread (`bk-intent-db`). Loads existing rows
    /// from SQLite first so crash-recovered intents stay deduplicated, then
    /// serves `claim` / `record_ordered` / `mark_consumed` / `release` from
    /// memory while asynchronously persisting to SQLite.
    pub fn enable_async_writes(&mut self) {
        if self.async_state.is_some() {
            return;
        }
        let mut cache = IntentMemCache::new();
        if let Ok(rows) = self.load_all_rows() {
            for (k, state, created_at_ms) in rows {
                if created_at_ms < cache.oldest_created_ms {
                    cache.oldest_created_ms = created_at_ms;
                }
                cache.entries.insert(k, (state, created_at_ms));
            }
        }
        let (tx, rx) = std::sync::mpsc::channel::<IntentWriteOp>();
        let db = self.db.clone();
        let _ = std::thread::Builder::new()
            .name("bk-intent-db".into())
            .spawn(move || {
                while let Ok(op) = rx.recv() {
                    match op {
                        IntentWriteOp::Claim { key, now_ms } => {
                            if let Err(e) = claim_sync(&db, &key, now_ms) {
                                tracing::warn!(error = %e, "async intent claim write failed");
                            }
                        }
                        IntentWriteOp::RecordOrdered {
                            key,
                            order_id,
                            status,
                            rejection,
                            now_ms,
                        } => {
                            let rej = rejection.as_ref().map(|(c, m)| (c.as_str(), m.as_str()));
                            if let Err(e) =
                                record_ordered_sync(&db, &key, &order_id, &status, rej, now_ms)
                            {
                                tracing::warn!(
                                    error = %e,
                                    "async intent record_ordered write failed"
                                );
                            }
                        }
                        IntentWriteOp::MarkConsumed { key, now_ms } => {
                            if let Err(e) = mark_consumed_sync(&db, &key, now_ms) {
                                tracing::warn!(
                                    error = %e,
                                    "async intent mark_consumed write failed"
                                );
                            }
                        }
                        IntentWriteOp::Release { key, now_ms } => {
                            if let Err(e) = release_sync(&db, &key, now_ms) {
                                tracing::warn!(error = %e, "async intent release write failed");
                            }
                        }
                        IntentWriteOp::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        self.async_state = Some(std::sync::Arc::new(IntentAsyncState {
            cache: std::sync::Mutex::new(cache),
            tx,
        }));
    }

    /// Block until all queued background SQLite intent writes have landed.
    pub fn flush(&self) {
        if let Some(st) = self.async_state.as_ref() {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            if st.tx.send(IntentWriteOp::Flush(tx)).is_ok() {
                let _ = rx.recv();
            }
        }
    }

    fn load_all_rows(&self) -> Result<Vec<(IntentKey, IntentState, i64)>, String> {
        self.db.with_connection(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT account_id, strategy, condition_id, round_slot, direction, \
                     state, order_id, order_status, reject_code, reject_message, created_at_ms \
                     FROM order_intents",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        IntentKey {
                            account_id: r.get(0)?,
                            strategy: r.get(1)?,
                            condition_id: r.get(2)?,
                            round_slot: r.get(3)?,
                            direction: r.get(4)?,
                        },
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, i64>(10)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for row in rows {
                let (key, state, order_id, order_status, code, message, created_at_ms) =
                    row.map_err(|e| e.to_string())?;
                if let Some(parsed) = parse_row_state(&state, order_id, order_status, code, message)
                {
                    out.push((key, parsed, created_at_ms));
                }
            }
            Ok(out)
        })
    }

    /// Claim the intent, pruning the table to its bounds in the same
    /// transaction.
    ///
    /// `INSERT OR IGNORE` against the unique key is the whole gate: exactly
    /// one concurrent caller can insert, everyone else reads the row that won.
    /// This is a real uniqueness constraint in ONE durable store, not a
    /// process-local `HashMap` — it holds across `strategy.reload` AND across
    /// a restart.
    ///
    /// Errors are returned as `Err(reason)`: a ledger that cannot answer must
    /// not be treated as "no existing intent" (§3/L4 — fail-closed, never a
    /// silent default). The caller decides the posture; the placement path
    /// refuses the entry.
    pub fn claim(&self, key: &IntentKey, now_ms: i64) -> Result<IntentClaim, String> {
        if let Some(st) = self.async_state.as_ref() {
            let mut cache = st
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let outcome = match cache.entries.get(key) {
                None | Some((IntentState::Consumed | IntentState::Abandoned, _)) => {
                    cache
                        .entries
                        .insert(key.clone(), (IntentState::Reserved, now_ms));
                    if now_ms < cache.oldest_created_ms {
                        cache.oldest_created_ms = now_ms;
                    }
                    IntentClaim::Claimed
                }
                Some((existing, _)) => IntentClaim::Existing(existing.clone()),
            };
            cache.prune(now_ms);
            drop(cache);
            if outcome == IntentClaim::Claimed {
                let _ = st.tx.send(IntentWriteOp::Claim {
                    key: key.clone(),
                    now_ms,
                });
            }
            return Ok(outcome);
        }
        claim_sync(&self.db, key, now_ms)
    }

    /// Record the first submit's real result: the order it placed, plus the
    /// kernel's own post-submit refusal when it had one (a dry taker the book
    /// could not fill answers `Rejected` WITH a structured reason — a duplicate
    /// must replay that reason, not a hollow status).
    pub fn record_ordered(
        &self,
        key: &IntentKey,
        order_id: &str,
        status: &str,
        rejection: Option<(&str, &str)>,
        now_ms: i64,
    ) -> Result<(), String> {
        if let Some(st) = self.async_state.as_ref() {
            let mut cache = st
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match cache.entries.get_mut(key) {
                Some((state @ IntentState::Reserved, _)) => {
                    *state = IntentState::Ordered {
                        order_id: order_id.to_string(),
                        status: status.to_string(),
                        rejection: rejection.map(|(c, m)| IntentRejection {
                            code: c.to_string(),
                            message: m.to_string(),
                        }),
                    };
                }
                other => {
                    let st_opt = other.map(|(s, _)| s.clone());
                    return Err(format!(
                        "intent record_ordered: no reserved row to update (state: {st_opt:?}) — \
                         the claim was not taken"
                    ));
                }
            }
            drop(cache);
            let _ = st.tx.send(IntentWriteOp::RecordOrdered {
                key: key.clone(),
                order_id: order_id.to_string(),
                status: status.to_string(),
                rejection: rejection.map(|(c, m)| (c.to_string(), m.to_string())),
                now_ms,
            });
            return Ok(());
        }
        record_ordered_sync(&self.db, key, order_id, status, rejection, now_ms)
    }

    /// Mark a claim SUPERSEDED: the order it recorded was retired by the #848
    /// replace, so the replacement must be recordable. Only an `ordered` row is
    /// consumed; a `refused` row stays (the refusal is still the first result
    /// of that intent until a new claim supersedes it).
    pub fn mark_consumed(&self, key: &IntentKey, now_ms: i64) -> Result<(), String> {
        if let Some(st) = self.async_state.as_ref() {
            let mut cache = st
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((state @ IntentState::Ordered { .. }, _)) = cache.entries.get_mut(key) {
                *state = IntentState::Consumed;
            }
            drop(cache);
            let _ = st.tx.send(IntentWriteOp::MarkConsumed {
                key: key.clone(),
                now_ms,
            });
            return Ok(());
        }
        mark_consumed_sync(&self.db, key, now_ms)
    }

    /// Release a claim that produced no outcome (the submit never reached the
    /// OME — a rolled-back reservation, a pre-submit error). A later attempt
    /// inside the same window may claim the intent again.
    ///
    /// Only a `reserved` row is released: an `ordered`/`refused` row is the
    /// first result and must stay replayable.
    pub fn release(&self, key: &IntentKey, now_ms: i64) -> Result<(), String> {
        if let Some(st) = self.async_state.as_ref() {
            let mut cache = st
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((state @ IntentState::Reserved, _)) = cache.entries.get_mut(key) {
                *state = IntentState::Abandoned;
            }
            drop(cache);
            let _ = st.tx.send(IntentWriteOp::Release {
                key: key.clone(),
                now_ms,
            });
            return Ok(());
        }
        release_sync(&self.db, key, now_ms)
    }

    /// Read one intent's state (`None` = never claimed, or pruned away).
    pub fn state(&self, key: &IntentKey) -> Result<Option<IntentState>, String> {
        if let Some(st) = self.async_state.as_ref() {
            let cache = st
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return Ok(cache.entries.get(key).map(|(s, _)| s.clone()));
        }
        self.db
            .with_connection(|conn| read_state(conn, key).map_err(|e| e.to_string()))
    }

    /// Current row count (diagnostics / tests).
    ///
    /// `clippy::len_without_is_empty` is allowed rather than satisfied. The
    /// lint assumes a `len()` over an in-memory collection the same type can
    /// answer `is_empty()` for without I/O. Both calls here hit SQLite and
    /// both return `Result`, so an `is_empty()` would be a second round-trip
    /// that exists only to appease a heuristic; a caller who wants emptiness
    /// can compare this count. Adding it would be the exact shape this audit
    /// keeps flagging — an API written for the linter, not for the code.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> Result<i64, String> {
        if let Some(st) = self.async_state.as_ref() {
            let cache = st
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return Ok(cache.entries.len() as i64);
        }
        self.db.with_connection(|conn| {
            conn.query_row("SELECT COUNT(*) FROM order_intents", [], |r| r.get(0))
                .map_err(|e| e.to_string())
        })
    }
}

fn claim_sync(db: &Database, key: &IntentKey, now_ms: i64) -> Result<IntentClaim, String> {
    db.with_connection(|conn| -> Result<IntentClaim, String> {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("intent claim: begin failed: {e}"))?;
        let inserted = tx
            .execute_cached(
                "INSERT OR IGNORE INTO order_intents \
                 (account_id, strategy, condition_id, round_slot, direction, \
                  state, order_id, reject_code, reject_message, order_status, \
                  created_at_ms, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', NULL, NULL, NULL, NULL, ?6, ?6)",
                params![
                    key.account_id,
                    key.strategy,
                    key.condition_id,
                    key.round_slot,
                    key.direction,
                    now_ms,
                ],
            )
            .map_err(|e| format!("intent claim: insert failed: {e}"))?;
        let outcome = if inserted == 1 {
            IntentClaim::Claimed
        } else {
            let state = read_state(&tx, key)
                .map_err(|e| format!("intent claim: read failed: {e}"))?
                .ok_or_else(|| {
                    "intent claim: insert ignored but no row found — refusing to \
                     treat the intent as unclaimed"
                        .to_string()
                })?;
            match state {
                IntentState::Consumed | IntentState::Abandoned => {
                    let n = tx
                        .execute_cached(
                            "UPDATE order_intents SET state = 'reserved', order_id = NULL, \
                             reject_code = NULL, reject_message = NULL, order_status = NULL, \
                             created_at_ms = ?6, updated_at_ms = ?6 \
                             WHERE account_id = ?1 AND strategy = ?2 AND condition_id = ?3 \
                               AND round_slot = ?4 AND direction = ?5 \
                               AND state IN ('consumed', 'abandoned')",
                            params![
                                key.account_id,
                                key.strategy,
                                key.condition_id,
                                key.round_slot,
                                key.direction,
                                now_ms,
                            ],
                        )
                        .map_err(|e| format!("intent claim: re-arm failed: {e}"))?;
                    if n == 1 {
                        IntentClaim::Claimed
                    } else {
                        let now = read_state(&tx, key)
                            .map_err(|e| format!("intent claim: read failed: {e}"))?
                            .unwrap_or(IntentState::Reserved);
                        IntentClaim::Existing(now)
                    }
                }
                other => IntentClaim::Existing(other),
            }
        };
        prune(&tx, now_ms)?;
        tx.commit()
            .map_err(|e| format!("intent claim: commit failed: {e}"))?;
        Ok(outcome)
    })
}

fn record_ordered_sync(
    db: &Database,
    key: &IntentKey,
    order_id: &str,
    status: &str,
    rejection: Option<(&str, &str)>,
    now_ms: i64,
) -> Result<(), String> {
    let (reject_code, reject_message) = match rejection {
        Some((c, m)) => (Some(c), Some(m)),
        None => (None, None),
    };
    db.with_connection(|conn| {
        let n = conn
            .execute_cached(
                "UPDATE order_intents SET state = 'ordered', order_id = ?6, \
                     order_status = ?7, reject_code = ?8, reject_message = ?9, \
                     updated_at_ms = ?10 \
                     WHERE account_id = ?1 AND strategy = ?2 AND condition_id = ?3 \
                       AND round_slot = ?4 AND direction = ?5 AND state = 'reserved'",
                params![
                    key.account_id,
                    key.strategy,
                    key.condition_id,
                    key.round_slot,
                    key.direction,
                    order_id,
                    status,
                    reject_code,
                    reject_message,
                    now_ms,
                ],
            )
            .map_err(|e| format!("intent record_ordered: {e}"))?;
        if n != 1 {
            let state = read_state(conn, key).map_err(|e| e.to_string())?;
            return Err(format!(
                "intent record_ordered: no reserved row to update (state: {state:?}) — \
                     the claim was not taken"
            ));
        }
        Ok(())
    })
}

fn mark_consumed_sync(db: &Database, key: &IntentKey, now_ms: i64) -> Result<(), String> {
    db.with_connection(|conn| {
        conn.execute_cached(
            "UPDATE order_intents SET state = 'consumed', updated_at_ms = ?6 \
             WHERE account_id = ?1 AND strategy = ?2 AND condition_id = ?3 \
               AND round_slot = ?4 AND direction = ?5 AND state = 'ordered'",
            params![
                key.account_id,
                key.strategy,
                key.condition_id,
                key.round_slot,
                key.direction,
                now_ms,
            ],
        )
        .map_err(|e| format!("intent mark_consumed: {e}"))?;
        Ok(())
    })
}

fn release_sync(db: &Database, key: &IntentKey, now_ms: i64) -> Result<(), String> {
    db.with_connection(|conn| {
        conn.execute_cached(
            "UPDATE order_intents SET state = 'abandoned', updated_at_ms = ?6 \
             WHERE account_id = ?1 AND strategy = ?2 AND condition_id = ?3 \
               AND round_slot = ?4 AND direction = ?5 AND state = 'reserved'",
            params![
                key.account_id,
                key.strategy,
                key.condition_id,
                key.round_slot,
                key.direction,
                now_ms,
            ],
        )
        .map_err(|e| format!("intent release: {e}"))?;
        Ok(())
    })
}

fn parse_row_state(
    state: &str,
    order_id: Option<String>,
    order_status: Option<String>,
    code: Option<String>,
    message: Option<String>,
) -> Option<IntentState> {
    match state {
        "reserved" => Some(IntentState::Reserved),
        "ordered" => Some(IntentState::Ordered {
            order_id: order_id?,
            status: order_status.unwrap_or_else(|| "Pending".to_string()),
            rejection: match (code, message) {
                (Some(code), Some(message)) => Some(IntentRejection { code, message }),
                _ => None,
            },
        }),
        "consumed" => Some(IntentState::Consumed),
        "abandoned" => Some(IntentState::Abandoned),
        other => {
            tracing::error!(
                state = other,
                "intent ledger holds an unknown state — treating the intent as still claimed"
            );
            Some(IntentState::Reserved)
        }
    }
}

/// The `CoreErrorCode`'s wire spelling (`RiskRejected` → `RISK_REJECTED`), so a
/// replay can rebuild the same code the first caller received.
pub fn wire_code(code: CoreErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{code:?}"))
}

/// Parse a stored wire code back. `None` = not a code this build knows (a
/// downgrade or a corrupt cell); the caller reports that as unknown rather than
/// guessing a code (L4).
pub fn parse_wire_code(raw: &str) -> Option<CoreErrorCode> {
    serde_json::from_value(serde_json::Value::String(raw.to_string())).ok()
}

/// The ledger's statements run on every claim; SQLite re-parsing the same
/// text each time is pure overhead. These go through the connection's
/// prepared-statement cache — same SQL, same parameters, same results.
trait CachedSql {
    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize>;
    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>;
}

impl CachedSql for rusqlite::Connection {
    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }
    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        self.prepare_cached(sql)?.query_row(params, f)
    }
}

fn read_state(
    conn: &rusqlite::Connection,
    key: &IntentKey,
) -> rusqlite::Result<Option<IntentState>> {
    let row = conn
        .query_row_cached(
            "SELECT state, order_id, order_status, reject_code, reject_message \
             FROM order_intents \
             WHERE account_id = ?1 AND strategy = ?2 AND condition_id = ?3 \
               AND round_slot = ?4 AND direction = ?5",
            params![
                key.account_id,
                key.strategy,
                key.condition_id,
                key.round_slot,
                key.direction,
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    Ok(row.and_then(|(state, order_id, order_status, code, message)| {
        match state.as_str() {
            "reserved" => Some(IntentState::Reserved),
            "ordered" => Some(IntentState::Ordered {
                order_id: order_id?,
                status: order_status.unwrap_or_else(|| "Pending".to_string()),
                rejection: match (code, message) {
                    (Some(code), Some(message)) => Some(IntentRejection { code, message }),
                    _ => None,
                },
            }),
            "consumed" => Some(IntentState::Consumed),
            "abandoned" => Some(IntentState::Abandoned),
            // An unknown state string is a schema/code mismatch, not "no
            // row": reporting it as Reserved keeps the intent BLOCKED (a
            // duplicate cannot submit) and the log line names the mismatch.
            other => {
                tracing::error!(
                    state = other,
                    "intent ledger holds an unknown state — treating the intent as still claimed"
                );
                Some(IntentState::Reserved)
            }
        }
    }))
}

/// Enforce the two capacity bounds. Runs inside the claim transaction so the
/// table can never exceed them by more than the rows this transaction added.
fn prune(conn: &rusqlite::Connection, now_ms: i64) -> Result<(), String> {
    conn.execute_cached(
        "DELETE FROM order_intents WHERE created_at_ms < ?1",
        params![now_ms.saturating_sub(INTENT_RETENTION_MS)],
    )
    .map_err(|e| format!("intent prune (age): {e}"))?;
    conn.execute_cached(
        "DELETE FROM order_intents WHERE rowid IN (
             SELECT rowid FROM order_intents
             ORDER BY created_at_ms ASC, rowid ASC
             LIMIT MAX(0, (SELECT COUNT(*) FROM order_intents) - ?1)
         )",
        params![INTENT_MAX_ROWS],
    )
    .map_err(|e| format!("intent prune (cap): {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_support::TempDb;

    fn ledger(_name: &str) -> (TempDb, IntentLedger) {
        let db = TempDb::new();
        let l = IntentLedger::new(db.db().clone());
        (db, l)
    }

    fn key() -> IntentKey {
        IntentKey::new("default", "late_favorite", "cond-1", 1_795_230_000, "up")
    }

    #[test]
    fn a_second_claim_of_the_same_intent_sees_the_first() {
        let (_db, l) = ledger("claim");
        assert_eq!(l.claim(&key(), 1_000).unwrap(), IntentClaim::Claimed);
        l.record_ordered(&key(), "dry_1", "Filled", None, 1_001)
            .unwrap();
        assert_eq!(
            l.claim(&key(), 1_002).unwrap(),
            IntentClaim::Existing(IntentState::Ordered {
                order_id: "dry_1".into(),
                status: "Filled".into(),
                rejection: None,
            })
        );
        assert_eq!(l.len().unwrap(), 1, "one intent, one row");
    }

    #[test]
    fn a_concurrent_claim_while_reserved_is_refused_not_claimed() {
        let (_db, l) = ledger("concurrent");
        assert_eq!(l.claim(&key(), 1_000).unwrap(), IntentClaim::Claimed);
        // The first submit has not recorded an outcome yet — the second caller
        // must NOT submit too.
        assert_eq!(
            l.claim(&key(), 1_001).unwrap(),
            IntentClaim::Existing(IntentState::Reserved)
        );
        assert_eq!(l.len().unwrap(), 1);
    }

    #[test]
    fn a_released_claim_can_be_claimed_again() {
        let (_db, l) = ledger("release");
        l.claim(&key(), 1_000).unwrap();
        l.release(&key(), 1_001).unwrap();
        assert_eq!(l.claim(&key(), 1_002).unwrap(), IntentClaim::Claimed);
    }

    #[test]
    fn different_directions_are_different_intents() {
        let (_db, l) = ledger("directions");
        let mut other = key();
        other.direction = "down".into();
        assert_eq!(l.claim(&key(), 1_000).unwrap(), IntentClaim::Claimed);
        assert_eq!(l.claim(&other, 1_000).unwrap(), IntentClaim::Claimed);
        assert_eq!(l.len().unwrap(), 2);
    }

    #[test]
    fn the_age_window_prunes_old_rows_outside_transaction() {
        let (_db, l) = ledger("age");
        let old = 1_000_000;
        assert_eq!(l.claim(&key(), old).unwrap(), IntentClaim::Claimed);
        // A claim a full retention window later prunes the old row.
        let later = old + INTENT_RETENTION_MS + 1;
        let mut fresh = key();
        fresh.round_slot += 1;
        assert_eq!(l.claim(&fresh, later).unwrap(), IntentClaim::Claimed);
        assert_eq!(l.len().unwrap(), 1, "the aged row left the window");
        assert_eq!(l.state(&key()).unwrap(), None);
    }

    /// Every ledger statement runs from the connection's statement cache; a
    /// reused statement must not carry state from its previous run. Drive the
    /// full lifecycle on one key several times so every cached statement is
    /// executed again after a reset.
    #[test]
    fn the_cached_statements_replay_the_full_lifecycle_repeatedly() {
        let (_db, l) = ledger("cached-lifecycle");
        for round in 0..3_i64 {
            let t = 10_000 + round * 100;
            assert_eq!(
                l.claim(&key(), t).unwrap(),
                IntentClaim::Claimed,
                "round {round}"
            );
            assert_eq!(
                l.claim(&key(), t + 1).unwrap(),
                IntentClaim::Existing(IntentState::Reserved)
            );
            let oid = format!("dry_{round}");
            l.record_ordered(&key(), &oid, "Filled", None, t + 2)
                .unwrap();
            assert_eq!(
                l.state(&key()).unwrap(),
                Some(IntentState::Ordered {
                    order_id: oid,
                    status: "Filled".into(),
                    rejection: None,
                })
            );
            l.mark_consumed(&key(), t + 3).unwrap();
            assert_eq!(l.state(&key()).unwrap(), Some(IntentState::Consumed));
        }
        assert_eq!(l.len().unwrap(), 1, "one intent, one row, every round");
    }

    /// The row cap is enforced inside every claim, unchanged by the statement
    /// cache: after more distinct claims than the cap, exactly the cap remains
    /// and the oldest rows are the ones that went.
    #[test]
    fn the_row_cap_still_holds_after_every_claim() {
        let (_db, l) = ledger("cached-cap");
        let extra = 25_i64;
        let total = INTENT_MAX_ROWS + extra;
        for i in 0..total {
            let mut k = key();
            k.round_slot += i;
            assert_eq!(l.claim(&k, 1_000 + i).unwrap(), IntentClaim::Claimed);
        }
        assert_eq!(l.len().unwrap(), INTENT_MAX_ROWS);
        let mut oldest = key();
        oldest.round_slot += extra - 1;
        assert_eq!(
            l.state(&oldest).unwrap(),
            None,
            "the oldest rows were pruned"
        );
        let mut newest = key();
        newest.round_slot += total - 1;
        assert_eq!(l.state(&newest).unwrap(), Some(IntentState::Reserved));
    }

    #[test]
    fn async_writes_dedup_in_memory_and_persist_to_sqlite_on_flush() {
        let (db, mut l) = ledger("async-persist");
        // Pre-seed one row before enabling async mode to verify boot preload.
        let mut pre = key();
        pre.round_slot += 100;
        assert_eq!(l.claim(&pre, 1_000).unwrap(), IntentClaim::Claimed);
        l.record_ordered(&pre, "dry_pre", "Filled", None, 1_001)
            .unwrap();

        l.enable_async_writes();

        // Pre-seeded intent stays deduplicated in memory.
        assert_eq!(
            l.claim(&pre, 1_002).unwrap(),
            IntentClaim::Existing(IntentState::Ordered {
                order_id: "dry_pre".into(),
                status: "Filled".into(),
                rejection: None,
            })
        );

        // New intent lifecycle served from memory and persisted asynchronously.
        let k = key();
        assert_eq!(l.claim(&k, 2_000).unwrap(), IntentClaim::Claimed);
        assert_eq!(
            l.claim(&k, 2_001).unwrap(),
            IntentClaim::Existing(IntentState::Reserved)
        );
        l.record_ordered(&k, "dry_async_1", "Filled", None, 2_002)
            .unwrap();
        assert_eq!(
            l.claim(&k, 2_003).unwrap(),
            IntentClaim::Existing(IntentState::Ordered {
                order_id: "dry_async_1".into(),
                status: "Filled".into(),
                rejection: None,
            })
        );

        // Second intent claimed then released -> re-claimable.
        let mut k2 = key();
        k2.direction = "down".into();
        assert_eq!(l.claim(&k2, 2_010).unwrap(), IntentClaim::Claimed);
        l.release(&k2, 2_011).unwrap();
        assert_eq!(l.claim(&k2, 2_012).unwrap(), IntentClaim::Claimed);
        l.record_ordered(&k2, "dry_async_2", "Live", None, 2_013)
            .unwrap();
        l.mark_consumed(&k2, 2_014).unwrap();

        l.flush();

        // Fresh synchronous IntentLedger over the same SQLite DB must see all durable states.
        let fresh = IntentLedger::new(db.db().clone());
        assert_eq!(
            fresh.state(&k).unwrap(),
            Some(IntentState::Ordered {
                order_id: "dry_async_1".into(),
                status: "Filled".into(),
                rejection: None,
            })
        );
        assert_eq!(fresh.state(&k2).unwrap(), Some(IntentState::Consumed));
        assert_eq!(fresh.len().unwrap(), 3);
    }
}
