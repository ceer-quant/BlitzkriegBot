//! The SQLite-backed store (issue #1199 PR-2): the DB backend behind
//! [`StoreApi`](super::StoreApi).
//!
//! One connection: this store owns the same [`AccountRiskDb`] handle the
//! risk/exit DB-first branch uses — one file, one connection, the `db`
//! module's single-writer discipline (every statement serialised through the
//! connection's mutex). Opening the store opens (creating/migrating if
//! needed) the database; a failure is the caller's fail-closed boot refusal.
//!
//! Domain coverage (the DB-carried domains vs the pending ones):
//!
//!   * **risk / exit** — the DB-carried pair. The boot overlay
//!     (`Core::open_account_risk_db`) reads their rows onto the working
//!     copies, so a write here IS the restart-durable value: the merge
//!     (fields onto the stored row) mirrors the write path's in-memory merge.
//!     The production write port (`risk.setSystemic` / `risk.setExit`) keeps
//!     the whole-row `AccountRiskDb::save_risk` / `save_exit` write; SQLite
//!     is the default assembly's durable backend — the ExitConfig carries
//!     calibration fields the wire audit never names, so the full-row write
//!     is the exact pre-seam semantics (parity-proven against the raw pair:
//!     the `account_risk` six-field row, the `account_settings`
//!     order-notional key, `source = 'panel'`, and the exit `policy_json`).
//!   * **settings family** (execution-policy sections, per-account round
//!     duration, the account-book knobs, the arb legs) — the rows land in
//!     the tables the importer fills (`account_settings`, `accounts`,
//!     `strategy_assignments`, `arb_pairs`, `kernel_meta`), which is the
//!     right durable shape.
//!   * **credentials** — per-account credential ENV VAR NAMES plus the
//!     AES-256-GCM sealed payload, durably landed in `kernel_meta`
//!     (`credential.<VAR>`); the boot injects the plaintext into the process
//!     env only (never to disk). Values never land in plaintext anywhere.
//!
//! Install state (issue #1199 r2, the honest ledger): this backend has passed
//! the two-backend parity proof
//! (`tests/store_backend_parity.rs`: one business path — account
//! create/venue/rounds/status/trading/strategies/remove, the settings cell,
//! the risk/exit round-trip — asserted fact-for-fact identical across
//! MemoryStore / SqliteStore, with the legitimate differences
//! enumerated, not silenced).
//!
//! Fail-closed posture (issue #1199 acceptance): the store exists only with
//! a live database — construction IS the open, and an open failure is an
//! error. There is no store-without-a-database state, so no write can
//! silently fall back to a second carrier from inside this backend.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rust_decimal::Decimal;

use crate::account::config::CrossVenueArbConfig;
use crate::account::{AccountStatus, CredentialKeys};
use crate::db::{META_RUNTIME_CONFIG_JSON, account_setting_remove, account_setting_set};
use crate::model::{CoreError, CoreErrorCode};
use crate::position::OpenPosition;
use crate::risk::account_store::AccountRiskDb;
use crate::risk::limits::{AccountRiskLimits, Bound, LimitSource};
use crate::store::{AccountScope, FieldChanges, WriteOutcome};

/// The `account_settings` key carrying the per-account round-length grid
/// (the account-level form of the env's `ACCOUNT_<ID>_ROUND_DURATION_SEC`;
/// the table is already account-keyed, so the key carries no id).
pub const ROUND_DURATION_SETTING: &str = "round.duration_sec";

/// The reserved `defaults` account selector (env_state.rs): its row exists
/// only so the globals `POLICY_*` rows satisfy the `account_settings` FK —
/// scaffolding, never an account. Marked with [`DEFAULTS_STATUS_REASON`] so
/// no reader mistakes the empty venue for an unbound account (#1253).
pub const DEFAULTS_ACCOUNT_ID: &str = "defaults";
/// `status_reason` written on the `defaults` row (and healed on pre-existing
/// rows) in [`SqliteStore::ensure_account`] — the FK scaffold's own label,
/// store-layer internal convention.
pub const DEFAULTS_STATUS_REASON: &str =
    "reserved-policy-selector (FK scaffold for the globals policy section)";

/// The SQLite-backed [`StoreApi`](super::StoreApi) implementation.
///
/// See the module doc for the domain coverage and the install gate.
#[derive(Clone)]
pub struct SqliteStore {
    risk: AccountRiskDb,
    /// The AES-256-GCM manager built from `BLITZKRIEG_DB_KEY` at open.
    /// `None` = the key is missing/malformed on this boot: the credential
    /// write face refuses (the honest error — the operator must set the key),
    /// and the boot injection keeps the env spelling (see
    /// `credentials::inject_credentials_into_process_env`).
    ///
    /// Debug deliberately does NOT print the manager (it holds the master key
    /// material); only its presence is observable.
    credentials: Option<std::sync::Arc<crate::db::credentials::CredentialsManager>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("risk", &self.risk)
            .field("credentials", &self.credentials.is_some())
            .finish()
    }
}

impl SqliteStore {
    /// Open (creating/migrating if needed) the store at `path`.
    ///
    /// The open is the only constructor: a failure is an error (fail-closed
    /// — the caller refuses to boot rather than run without a store).
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        // The credential master key is read ONCE, here (the same posture as
        // `CredentialsManager::new`: missing/malformed refuses the credential
        // domain but never the whole store — the rest of the rows are plain).
        let credentials = match std::env::var(crate::db::credentials::MASTER_KEY_ENV) {
            Ok(key) if !key.trim().is_empty() => {
                match crate::db::credentials::CredentialsManager::new(&key) {
                    Ok(m) => Some(std::sync::Arc::new(m)),
                    Err(e) => {
                        tracing::warn!(
                            error = %e.message,
                            "credential encryption unavailable — market.credentials.set \
                             will refuse until the master key is fixed"
                        );
                        None
                    }
                }
            }
            _ => {
                tracing::warn!(
                    "BLITZKRIEG_DB_KEY is not set — the credential store is unavailable; \
                     UI-submitted credentials refuse and boot injection falls back to env"
                );
                None
            }
        };
        let store = Self {
            risk: AccountRiskDb::open(path)?,
            credentials,
        };
        Ok(store)
    }

    /// The risk/exit store behind this backend (the same connection — the
    /// boot overlay and the DB-first write branch use it without opening a
    /// second handle on the file).
    pub fn risk_db(&self) -> &AccountRiskDb {
        &self.risk
    }

    /// The path this store's database was opened from.
    pub fn path(&self) -> &std::path::Path {
        self.risk.path()
    }

    /// The closed-trade log for `mode`, over THIS store's connection.
    ///
    /// The shared connection is load-bearing: a second handle on the same file
    /// would be a second writer, and a transaction spanning a trade write and a
    /// risk write would become two transactions — the half-landed unit
    /// [`crate::contracts::StoreTx`] exists to prevent.
    ///
    /// `mode` comes from the boot configuration rather than the trade record,
    /// because `TradeRecord` has no mode field to check it against, and the
    /// kernel's own mode is the only authority on which book it is writing.
    pub fn trade_log(&self, mode: crate::model::Mode) -> crate::db::trades::TradeLog {
        crate::db::trades::TradeLog::new(self.risk.db().clone(), mode)
    }
}

/// Clear an account's persisted `opening_equity` so the next venue balance
/// report re-anchors the live principal after a manual account reset.
/// Lives inside `store/` to respect the raw-SQL storage boundary.
pub(crate) fn clear_account_opening_equity(
    db: &crate::db::Database,
    account_id: &str,
) -> Result<(), String> {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE accounts SET opening_equity = NULL, updated_at_ms = ?2 WHERE id = ?1",
            rusqlite::params![account_id, crate::db::now_ms()],
        )
        .map(|_| ())
        .map_err(|e| format!("account opening_equity clear ({account_id}) failed: {e}"))
    })
}

/// Persist `source = "reconciled"` for fallback-closed trade rows matching
/// `predicate` in SQLite (living inside `store/` per #280 raw-SQL boundary).
/// Keeps `exit_price` and `original_fallback_price` unchanged (issue #991).
pub(crate) fn mark_fallback_trades_reconciled(
    db: &crate::db::Database,
    mode: crate::model::Mode,
    predicate: impl Fn(&crate::contracts::trades::TradeRecord) -> bool,
    now_ms: i64,
) -> Result<usize, crate::contracts::store::StoreError> {
    use crate::contracts::store::StoreError;
    use crate::contracts::trades::TradeRecord;
    use crate::db::trades::mode_key;
    use rusqlite::params;

    const SELECT_FALLBACK_ROWS: &str = "\
SELECT account_id, id, exit_time, payload_json FROM trades
WHERE mode = ?1 AND source = 'fallback'";
    const UPDATE_SOURCE_RECONCILED: &str = "\
UPDATE trades SET source = 'reconciled', payload_json = ?5, written_at_ms = ?6
WHERE mode = ?1 AND account_id = ?2 AND id = ?3 AND exit_time = ?4 AND source = 'fallback'";

    db.with_connection(|conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| StoreError::Backend(format!("trades transaction failed: {e}")))?;
        let candidates: Vec<(String, String, i64, String)> = {
            let mut stmt = tx.prepare(SELECT_FALLBACK_ROWS).map_err(|e| {
                StoreError::Backend(format!("trades fallback scan prepare failed: {e}"))
            })?;
            let mapped = stmt
                .query_map(params![mode_key(mode)], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .map_err(|e| {
                    StoreError::Backend(format!("trades fallback scan query failed: {e}"))
                })?;
            let mut rows = Vec::new();
            for row in mapped {
                rows.push(row.map_err(|e| {
                    StoreError::Backend(format!("trades fallback scan row failed: {e}"))
                })?);
            }
            rows
        };
        let mut flipped = 0usize;
        for (account_id, id, exit_time, payload) in candidates {
            let Ok(mut record) = serde_json::from_str::<TradeRecord>(&payload) else {
                continue;
            };
            if record.source != "fallback" || !predicate(&record) {
                continue;
            }
            record.source = "reconciled".to_string();
            let rewritten = serde_json::to_string(&record).map_err(|e| {
                StoreError::Backend(format!(
                    "reconciled trade payload could not be serialized: {e}"
                ))
            })?;
            let updated = tx
                .execute(
                    UPDATE_SOURCE_RECONCILED,
                    params![mode_key(mode), account_id, id, exit_time, rewritten, now_ms,],
                )
                .map_err(|e| {
                    StoreError::Backend(format!("trades fallback reconcile update failed: {e}"))
                })?;
            flipped += updated;
        }
        tx.commit()
            .map_err(|e| StoreError::Backend(format!("trades commit failed: {e}")))?;
        Ok(flipped)
    })
}

impl SqliteStore {
    /// Merge wire field changes onto an existing risk row (the stored row,
    /// or the factory posture when the account has none) — the DB-side twin
    /// of the service layer's in-memory merge (`install_account_risk_row`).
    /// An unknown field is skipped (a future wire field without a DB column
    /// must not crash the write — the pre-seam rule, kept).
    /// Read-modify-write base row for a risk patch. A store read failure is
    /// propagated (fail-closed): merging onto a silently-empty base could wipe
    /// a stored row the operator can't see.
    fn merge_risk_fields(
        &self,
        account_id: &str,
        fields: &FieldChanges,
    ) -> Result<AccountRiskLimits, String> {
        let mut row = self
            .risk
            .load_risk()
            .map_err(|e| format!("account_risk read failed: {e}"))?
            .get(account_id)
            .cloned()
            .unwrap_or_default();
        for (field, value) in fields {
            let Ok(v) = value.trim().parse::<Decimal>() else {
                tracing::warn!(
                    account = %account_id,
                    field = %field,
                    raw = %value,
                    "risk bound value unparseable — field stays"
                );
                continue;
            };
            let bound = Bound::new(v, LimitSource::Flag);
            match field.as_str() {
                "maxSingleLossUsd" => row.max_single_loss_usd = bound,
                "maxDailyDrawdownUsd" => row.max_daily_drawdown_usd = bound,
                "maxPositionSize" => row.max_position_size = bound,
                "maxConsecutiveLosses" => row.max_consecutive_losses = bound,
                "cooldownMinutes" => row.cooldown_minutes = bound,
                "maxOrderNotionalUsd" => row.max_order_notional_usd = bound,
                other => {
                    tracing::warn!(
                        account = %account_id,
                        field = %other,
                        "unknown risk field — skipped (no DB column)"
                    );
                }
            }
        }
        Ok(row)
    }

    /// Merge wire field changes onto an existing exit-policy row (the stored
    /// JSON row, or the factory posture when the account has none) — the
    /// DB-side twin of `install_account_exit_row`'s merge. A store read
    /// failure is propagated (fail-closed): merging onto a silently-empty
    /// base could wipe a stored row the operator can't see (mirrors
    /// `merge_risk_fields`, issue #1199 fourth audit P0).
    fn merge_exit_fields(
        &self,
        account_id: &str,
        fields: &FieldChanges,
    ) -> Result<crate::exit_policy::ExitConfig, String> {
        let mut exit = self
            .risk
            .load_exits()
            .map_err(|e| format!("account_exit_policy read failed: {e}"))?
            .get(account_id)
            .cloned()
            .unwrap_or_default();
        for (field, value) in fields {
            let raw = value.trim();
            match field.as_str() {
                "stopLossPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.stop_loss_pct = v;
                    }
                }
                "takeProfitPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.take_profit_pct = v;
                    }
                }
                "ceilingTpPrice" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.ceiling_tp_price = v;
                    }
                }
                "floorStopPrice" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.floor_stop_price = v;
                    }
                }
                "holderStopPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.holder_stop_pct = v;
                    }
                }
                "holderBreakevenTriggerPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.holder_breakeven_trigger_pct = v;
                    }
                }
                "forceExitSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.force_exit_sec = v;
                    }
                }
                "minTimeLeftSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.min_time_left_sec = v;
                    }
                }
                "simpleExitEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.simple_exit_enabled = v;
                    }
                }
                "dynamicStopEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.dynamic_stop_enabled = v;
                    }
                }
                "stopTightenStartSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.stop_tighten_start_sec = v;
                    }
                }
                "stopMinPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.stop_min_pct = v;
                    }
                }
                "trailingEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.trailing_enabled = v;
                    }
                }
                "trailingMinHighPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.trailing_min_high_pct = v;
                    }
                }
                "minTrailPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.min_trail_pct = v;
                    }
                }
                "proportionalTrailEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.proportional_trail_enabled = v;
                    }
                }
                "proportionalTrailPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.proportional_trail_pct = v;
                    }
                }
                "proportionalTrailMinPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.proportional_trail_min_pct = v;
                    }
                }
                "proportionalTrailMinGivebackPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.proportional_trail_min_giveback_pct = v;
                    }
                }
                "tightStopEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.tight_stop_enabled = v;
                    }
                }
                "tightStopPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.tight_stop_pct = v;
                    }
                }
                "ratchetEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.ratchet_enabled = v;
                    }
                }
                "ratchetConfirmTicks" => {
                    if let Ok(v) = raw.parse::<u32>() {
                        exit.ratchet_confirm_ticks = v;
                    }
                }
                "ratchetConfirmTolerancePct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.ratchet_confirm_tolerance_pct = v;
                    }
                }
                "maxBidWickPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.max_bid_wick_pct = v;
                    }
                }
                "maxLastPriceAgeSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.max_last_price_age_sec = v;
                    }
                }
                "staleProfitPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.stale_profit_pct = v;
                    }
                }
                "staleProfitBidUnchangedSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.stale_profit_bid_unchanged_sec = v;
                    }
                }
                "stagnantProfitPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.stagnant_profit_pct = v;
                    }
                }
                "stagnantDurationSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.stagnant_duration_sec = v;
                    }
                }
                "depthCollapseThresholdPct" => {
                    if let Ok(v) = raw.parse::<Decimal>() {
                        exit.depth_collapse_threshold_pct = v;
                    }
                }
                "exitGraceSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.exit_grace_sec = v;
                    }
                }
                "makerExitsForTpOnly" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.maker_exits_for_tp_only = v;
                    }
                }
                "makerFirstExitEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.maker_first_exit_enabled = v;
                    }
                }
                "strategyExitMakerFirst" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.strategy_exit_maker_first = v;
                    }
                }
                "exitMakerTimeoutMs" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.exit_maker_timeout_ms = v;
                    }
                }
                "maxBookAgeSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.max_book_age_sec = v;
                    }
                }
                "stopMinTimeLeftSec" => {
                    if let Ok(v) = raw.parse::<i64>() {
                        exit.stop_min_time_left_sec = v;
                    }
                }
                "stopMaxSpread" => {
                    if let Ok(v) = raw.parse::<rust_decimal::Decimal>() {
                        exit.stop_max_spread = v;
                    }
                }
                "stopRequireSpotFlip" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.stop_require_spot_flip = v;
                    }
                }
                "hedgeExitEnabled" => {
                    if let Ok(v) = raw.parse::<bool>() {
                        exit.hedge_exit_enabled = v;
                    }
                }
                other => {
                    tracing::warn!(
                        account = %account_id,
                        field = %other,
                        "unknown exit field — skipped (no DB column)"
                    );
                }
            }
        }
        Ok(exit)
    }

    /// The settings family's write tail shared by the policy-section and
    /// round-duration methods: each `(key, value)` lands as an
    /// `account_settings` row (a `None` value is the sweep — key gone =
    /// inherit the globals, the env grammar's spelling).
    fn write_settings(
        &self,
        account_id: &str,
        rows: &[(&str, Option<&str>)],
    ) -> Result<(), CoreError> {
        self.risk
            .db()
            .with_connection(|conn| -> anyhow::Result<()> {
                for (key, value) in rows {
                    match value {
                        Some(value) => account_setting_set(conn, account_id, key, value)?,
                        None => account_setting_remove(conn, account_id, key)?,
                    }
                }
                Ok(())
            })
            .map_err(|e| {
                CoreError::new(
                    CoreErrorCode::Internal,
                    format!("account settings write failed: {e}"),
                )
            })
    }

    /// Ensure the account row exists (the FK precondition the settings and
    /// account-book writes share; INSERT OR IGNORE — a real row is never
    /// overwritten).
    fn ensure_account(&self, account_id: &str, name: Option<&str>) -> Result<(), CoreError> {
        // `defaults` is the reserved policy-section selector (env_state.rs):
        // its row exists only so the globals POLICY_* rows satisfy the
        // account_settings FK — scaffolding, never an account. It is marked
        // here (and healed on pre-existing rows) so no reader mistakes the
        // empty venue for an unbound account (#1253); boot's
        // ledger_book_from_rows already refuses to materialize it.
        let reserved = account_id.eq_ignore_ascii_case(DEFAULTS_ACCOUNT_ID);
        let marker = DEFAULTS_STATUS_REASON;
        self.risk
            .db()
            .with_connection(|conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO accounts
                            (id, name, market_type, status, status_reason, trading_enabled, updated_at_ms)
                         VALUES (?1, ?2, 'prediction', 'active', ?3, 1, ?4)",
                    rusqlite::params![
                        account_id,
                        name.unwrap_or(account_id),
                        reserved.then_some(marker),
                        crate::db::now_ms(),
                    ],
                )?;
                if reserved {
                    conn.execute(
                        "UPDATE accounts SET status_reason = ?2 WHERE id = ?1 AND status_reason IS NULL",
                        rusqlite::params![account_id, marker],
                    )?;
                }
                Ok::<(), rusqlite::Error>(())
            })
            .map_err(|e| {
                CoreError::new(
                    CoreErrorCode::Internal,
                    format!("account ensure failed: {e}"),
                )
            })
    }
}

mod api;

#[cfg(test)]
mod tests;
