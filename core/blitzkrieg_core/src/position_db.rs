//! Position database — durable storage for the core's OPEN positions.
//!
//! Companion to `order_db`: the OME learned to persist resting orders, but the
//! position book (`PositionManager`) was still memory-only. A restart/crash
//! therefore forgot every open position — the bot would no longer value it,
//! run its exit rules, or know it held the token, so the trade could drift to
//! expiry unmanaged (same failure class as the orphan-order bug, §29).
//!
//! Positions are few (bounded by `max_positions`) and short-lived, so unlike the
//! append-only order log we simply REWRITE the current open set on every change:
//! that is O(few) and needs no tombstones to express a close. `load` reads the
//! snapshot back; unparseable lines are skipped, not fatal.

use crate::model::Mode;
use crate::model::Side;
use crate::position::OpenPosition;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const RECON_STATE_VERSION: u32 = 1;
const MAX_SEEN_PER_SCOPE: usize = 2_048;
const PRUNE_TARGET_PER_SCOPE: usize = 1_792;

fn default_recon_state_version() -> u32 {
    RECON_STATE_VERSION
}

/// Per-`(venue, account)` external-fill deduplication state.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReconScopeState {
    /// Newest external-fill timestamp observed in this scope.
    #[serde(default)]
    pub watermark_ms: i64,
    /// Highest evicted fill timestamp once `seen` exceeds `MAX_SEEN_PER_SCOPE`.
    /// Stays `0` until bounded pruning occurs, so out-of-order late fills inside
    /// the retained window are never dropped.
    #[serde(default)]
    pub pruned_floor_ms: i64,
    /// Stable fill identities already folded or parked in this scope -> `ts_ms`.
    #[serde(default)]
    pub seen: BTreeMap<String, i64>,
}

/// Persistent deduplication state for external (untracked) venue fills.
///
/// Isolates reconcile progress per `(venue, account)` scope and deduplicates
/// by stable fill identity so cross-venue, multi-account, same-millisecond,
/// and out-of-order late external fills are never dropped by another scope's
/// newer timestamp.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReconDedupState {
    #[serde(default = "default_recon_state_version")]
    pub version: u32,
    /// Non-zero only when loaded from a legacy single-integer `.recon` file;
    /// prevents re-applying pre-upgrade fills on first boot after upgrade.
    #[serde(default)]
    pub legacy_watermark_ms: i64,
    /// Isolated per-`(venue, account)` dedup tables keyed by `scope_key`.
    #[serde(default)]
    pub scopes: BTreeMap<String, ReconScopeState>,
}

impl Default for ReconDedupState {
    fn default() -> Self {
        Self {
            version: RECON_STATE_VERSION,
            legacy_watermark_ms: 0,
            scopes: BTreeMap::new(),
        }
    }
}

impl ReconDedupState {
    pub fn scope_key(venue: &str, account: Option<&str>) -> String {
        let v = venue.trim().to_ascii_lowercase();
        let a = account.map(str::trim).unwrap_or("");
        format!("{v}|{a}")
    }

    pub fn fill_key(
        trade_id: &str,
        venue_order_id: &str,
        token_id: &str,
        side: Side,
        ts_ms: i64,
        size: Decimal,
        price: Decimal,
    ) -> String {
        let tid = trade_id.trim();
        if !tid.is_empty() {
            format!("id:{tid}|{token_id}|{side:?}")
        } else {
            format!(
                "fp:{}|{}|{:?}|{}|{}|{}",
                venue_order_id.trim(),
                token_id,
                side,
                ts_ms,
                size.normalize(),
                price.normalize()
            )
        }
    }

    pub fn is_seen(&self, venue: &str, account: Option<&str>, fill_key: &str, ts_ms: i64) -> bool {
        if self.legacy_watermark_ms > 0 && ts_ms <= self.legacy_watermark_ms {
            return true;
        }
        let sk = Self::scope_key(venue, account);
        let Some(scope) = self.scopes.get(&sk) else {
            return false;
        };
        if scope.pruned_floor_ms > 0 && ts_ms <= scope.pruned_floor_ms {
            return true;
        }
        scope.seen.contains_key(fill_key)
    }

    pub fn mark_seen(&mut self, venue: &str, account: Option<&str>, fill_key: String, ts_ms: i64) {
        let sk = Self::scope_key(venue, account);
        let scope = self.scopes.entry(sk).or_default();
        if ts_ms > scope.watermark_ms {
            scope.watermark_ms = ts_ms;
        }
        scope.seen.insert(fill_key, ts_ms);
        if scope.seen.len() > MAX_SEEN_PER_SCOPE {
            let excess = scope.seen.len().saturating_sub(PRUNE_TARGET_PER_SCOPE);
            let mut by_ts: Vec<(i64, String)> =
                scope.seen.iter().map(|(k, &ts)| (ts, k.clone())).collect();
            by_ts.sort_unstable();
            for (evicted_ts, evicted_key) in by_ts.into_iter().take(excess) {
                scope.seen.remove(&evicted_key);
                if evicted_ts > scope.pruned_floor_ms {
                    scope.pruned_floor_ms = evicted_ts;
                }
            }
        }
    }

    pub fn max_watermark_ms(&self) -> i64 {
        self.scopes
            .values()
            .map(|s| s.watermark_ms)
            .max()
            .unwrap_or(0)
            .max(self.legacy_watermark_ms)
    }

    pub fn scope_watermark_ms(&self, venue: &str, account: Option<&str>) -> i64 {
        let sk = Self::scope_key(venue, account);
        self.scopes.get(&sk).map(|s| s.watermark_ms).unwrap_or(0)
    }

    pub fn clear_account(&mut self, account: &str, clear_legacy: bool) {
        let target_suffix = format!("|{}", account.trim());
        self.scopes.retain(|k, _| !k.ends_with(&target_suffix));
        if clear_legacy {
            self.legacy_watermark_ms = 0;
        }
    }
}

/// issue #953 (the snapshot follows the book): the DEFAULT open-position
/// snapshot is per-run-mode, closing the same gap the trade log's split
/// closed (`default_trade_log_path`) and #941 closed for the risk side
/// files — live KEEPS the historical `data/positions/positions.jsonl`
/// spelling byte for byte (upgrade = zero migration, acceptance C), and
/// the dry book derives `data/positions/positions.dry.jsonl` so a
/// same-directory live→dry sequence switch boots into the dry book's OWN
/// snapshot (empty on first boot) instead of inheriting live's held
/// positions and id baseline. An explicit `--position-log` outranks the
/// derivation; no existing file is moved, renamed or deleted (acceptance
/// E) — the bare name BELONGS to live from this split on.
pub fn default_position_log_for(mode: Mode) -> &'static str {
    if mode.may_trade() {
        "data/positions/positions.jsonl"
    } else {
        "data/positions/positions.dry.jsonl"
    }
}

/// A position snapshot file bound to a path.
pub struct PositionDb {
    path: PathBuf,
    /// Side file holding the reconciliation watermark (the newest external
    /// fill already folded into the position book). Kept out of the JSONL so
    /// the typed position file stays pure.
    recon_path: PathBuf,
    /// #14: the last serialized snapshot we actually wrote. `save` is
    /// invoked by `persist_positions` from every settlement path (often
    /// several times for a single trade) while the Core lock is held, and
    /// each invocation used to rewrite the whole book, fsync it, and copy
    /// it to `.bak`. If the book did not change since the last save we skip
    /// all of that — coalescing the per-trade persist storm into one write.
    last_saved: Mutex<Option<String>>,
}

impl PositionDb {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let recon_path = path.with_extension("recon");
        Self {
            path,
            recon_path,
            last_saved: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Rewrite the file with exactly the current open positions. Best effort: a
    /// write failure must never interrupt trading (memory stays authoritative).
    ///
    /// #463: the write is atomic (temp + fsync + rename) AND keeps one previous
    /// generation as `positions.bak` — the snapshot the loader falls back to
    /// when the canonical file is unreadable. The position book is the one file
    /// whose silent loss means unmanaged inventory, so it carries a backup.
    pub fn save(&self, positions: &[OpenPosition]) {
        let mut buf = String::new();
        for p in positions {
            if let Ok(line) = serde_json::to_string(p) {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        // #14: coalesce identical re-saves — persist_positions runs once per
        // settlement path and a single trade can walk several of them, so the
        // same snapshot was rewritten + fsynced + copied to .bak under the
        // Core lock on every call. An unchanged book costs no IO at all.
        if self
            .last_saved
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|last| last == buf.as_str())
        {
            return;
        }
        // #463: the write is atomic (temp + fsync + rename) AND mirrors the
        // last GOOD generation into `positions.bak` — the snapshot the loader
        // falls back to when the canonical file is unreadable. The position
        // book is the one file whose silent loss means unmanaged inventory, so
        // it carries a backup.
        if crate::jsonl::rewrite_atomic(&self.path, buf.as_bytes()) {
            let _ = std::fs::copy(&self.path, self.path.with_extension("bak"));
            *self.last_saved.lock().unwrap() = Some(buf);
        } else {
            tracing::warn!(
                path = %self.path.display(),
                "position book persist failed — memory stays authoritative for the run"
            );
        }
    }

    /// Persist structured per-scope external-fill deduplication state next to
    /// the position book. Best effort.
    pub fn save_recon_state(&self, state: &ReconDedupState) {
        let Ok(bytes) = serde_json::to_vec(state) else {
            tracing::warn!(
                path = %self.recon_path.display(),
                "recon dedup state serialize failed"
            );
            return;
        };
        if !crate::jsonl::rewrite_atomic(&self.recon_path, &bytes) {
            tracing::warn!(
                path = %self.recon_path.display(),
                "recon dedup state persist failed"
            );
        }
    }

    /// Load structured per-scope external-fill deduplication state. Missing or
    /// corrupt file returns an empty default; a legacy plain-integer `.recon`
    /// file migrates cleanly into `legacy_watermark_ms` so pre-upgrade fills
    /// are not replayed after restart.
    pub fn load_recon_state(&self) -> ReconDedupState {
        let Ok(raw) = std::fs::read_to_string(&self.recon_path) else {
            return ReconDedupState::default();
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return ReconDedupState::default();
        }
        if let Ok(state) = serde_json::from_str::<ReconDedupState>(trimmed) {
            return state;
        }
        if let Ok(ms) = trimmed.parse::<i64>() {
            return ReconDedupState {
                version: RECON_STATE_VERSION,
                legacy_watermark_ms: ms.max(0),
                scopes: BTreeMap::new(),
            };
        }
        tracing::warn!(
            path = %self.recon_path.display(),
            "recon dedup state file corrupt — starting with empty dedup state"
        );
        ReconDedupState::default()
    }

    /// Persist a legacy single-integer watermark (kept for backward compatibility).
    pub fn save_watermark(&self, ms: i64) {
        if !crate::jsonl::rewrite_atomic(&self.recon_path, ms.to_string().as_bytes()) {
            tracing::warn!(
                path = %self.recon_path.display(),
                "recon watermark persist failed"
            );
        }
    }

    /// Load the highest recorded reconciliation watermark across all scopes.
    pub fn load_watermark(&self) -> i64 {
        self.load_recon_state().max_watermark_ms()
    }

    /// Load the persisted open positions. Missing file = none. Unparseable lines
    /// are skipped (a foreign/legacy file must not brick startup).
    ///
    /// #463: an unreadable canonical file (truncated by a crash, empty, or every
    /// line corrupt) is NOT silently an empty book — the loader first falls back
    /// to the `.bak` generation `save` keeps, and if that too is unusable it
    /// errors loudly. A position book that quietly loads empty is a core that
    /// restarts into unmanaged inventory; that must be visible, never a warn.
    pub fn load(&self) -> Vec<OpenPosition> {
        let canonical = std::fs::read_to_string(&self.path).ok();
        let parsed = |text: &str| -> Vec<OpenPosition> {
            let mut out = Vec::new();
            let mut skipped = 0usize;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<OpenPosition>(line) {
                    Ok(v) => out.push(v),
                    Err(_) => skipped += 1,
                }
            }
            if skipped > 0 {
                tracing::warn!(
                    skipped,
                    path = %self.path.display(),
                    "position log: skipped unparseable lines"
                );
            }
            out
        };
        if let Some(text) = canonical {
            let rows = parsed(&text);
            if !text.trim().is_empty() && rows.is_empty() {
                // The file EXISTS but nothing in it parsed — corrupt, not empty.
                tracing::error!(
                    path = %self.path.display(),
                    "position book unreadable (crash-truncated or corrupt) — trying the .bak generation"
                );
            } else {
                return rows;
            }
        } else {
            // No canonical file at all: either a fresh data dir, or a crash
            // before the first save. A .bak without a canonical file means the
            // crash hit DURING the rename's sibling operations — take it, but
            // loudly.
            if let Some(rows) = self.load_backup() {
                return rows;
            }
            return Vec::new();
        }
        if let Some(rows) = self.load_backup() {
            return rows;
        }
        tracing::error!(
            path = %self.path.display(),
            "POSITION BOOK UNREADABLE and no .bak — starting with ZERO open positions; \
             any open inventory from the previous run is now UNMANAGED (exits, expiry, \
             settlement). Inspect the file before trusting this core with new entries."
        );
        Vec::new()
    }

    /// The `.bak` generation, used only when the canonical file cannot serve.
    /// Returns None when there is no backup or it parses to nothing.
    fn load_backup(&self) -> Option<Vec<OpenPosition>> {
        let bak = self.path.with_extension("bak");
        let rows = crate::jsonl::load::<OpenPosition>(
            &bak,
            "position log .bak: skipped unparseable lines",
        );
        if rows.is_empty() {
            tracing::error!(
                path = %bak.display(),
                "position book .bak is empty or unparseable"
            );
            return None;
        }
        tracing::warn!(
            path = %bak.display(),
            count = rows.len(),
            "position book recovered from the .bak generation"
        );
        Some(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit_policy::ExitState;
    use crate::model::SignalDirection;
    use rust_decimal_macros::dec;

    fn pos(id: &str, shares: rust_decimal::Decimal) -> OpenPosition {
        OpenPosition {
            id: id.into(),
            strategy: "spread_arb".into(),
            asset: "BTC".into(),
            direction: SignalDirection::Up,
            token_id: "tok".into(),
            condition_id: "cond".into(),
            entry_price: dec!(0.43),
            // #176: typed observation state (was `current_price`/`prev_price`).
            price_state: crate::price_state::PriceState::observed_bid(dec!(0.45), 2_000),
            shares,
            cost_usd: dec!(4.3),
            was_maker_entry: true,
            entry_fee_pct: rust_decimal::Decimal::ZERO,
            entry_role: crate::model::OrderRole::Maker,
            exit_role: crate::model::OrderRole::Pending,
            target_exit_price: None,
            entered_at_ms: 1000,
            expires_at_ms: 900_000,
            account_id: crate::model::default_account_id(),
            venue: String::new(),
            partner_token_id: String::new(),
            last_book_ts: 0,
            round_duration_sec: 0,
            round_slot: 0,
            state: ExitState::new(dec!(0.43), 1000),
            flows: crate::position::CashFlows {
                entry_cost_usd: dec!(4.3),
                opened_shares: shares,
                ..Default::default()
            },
        }
    }

    #[test]
    fn save_then_load_roundtrips_open_positions() {
        let dir = std::env::temp_dir().join(format!("positiondb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = PositionDb::new(dir.join("positions.jsonl"));

        db.save(&[pos("hft-1", dec!(10)), pos("hft-2", dec!(4))]);
        let loaded = db.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "hft-1");
        assert_eq!(loaded[1].shares, dec!(4));
        assert_eq!(loaded[0].entry_price, dec!(0.43));

        // A subsequent save reflects a close (one position gone) with no tombstone.
        db.save(&[pos("hft-2", dec!(4))]);
        let after = db.load();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, "hft-2");

        // Watermark round-trips in its side file.
        db.save_watermark(123_456);
        assert_eq!(db.load_watermark(), 123_456);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_corrupt_file_loads_empty_not_fatal() {
        let dir = std::env::temp_dir().join(format!("positiondb-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = PositionDb::new(dir.join("positions.jsonl"));
        assert!(db.load().is_empty(), "missing file = no positions");

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(db.path(), "not json\n{\"id\":\"x\"}\n").unwrap();
        assert!(db.load().is_empty(), "corrupt/foreign lines are skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #463: a truncated canonical file falls back to the .bak generation —
    /// the crash that used to yield a silent empty book now recovers the
    /// previous snapshot, so inventory stays managed.
    #[test]
    fn a_truncated_book_recovers_from_the_bak_generation() {
        let dir = std::env::temp_dir().join(format!("positiondb-bak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = PositionDb::new(dir.join("positions.jsonl"));

        // Two saves: the first writes two positions (and seeds .bak on the
        // second), the second leaves one.
        db.save(&[pos("hft-1", dec!(10)), pos("hft-2", dec!(4))]);
        db.save(&[pos("hft-1", dec!(10))]);
        assert_eq!(db.load().len(), 1);

        // Simulate the crash window: the canonical file is truncated to garbage.
        std::fs::write(db.path(), "{\"id\":\"hft-1\"").unwrap();
        let recovered = db.load();
        assert_eq!(recovered.len(), 1, "the .bak generation serves");
        assert_eq!(recovered[0].id, "hft-1");
        // And the recovered generation is exactly the last healthy one — the
        // close of hft-2 is not undone by the recovery.
        assert_eq!(recovered[0].shares, dec!(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #463: a canonical file that exists but parses to NOTHING, with no .bak,
    /// is the one case where zero positions must be loud — the empty set is
    /// returned (trading continues) but the contract is the error line, so the
    /// test pins it via the tracing capture being the loader's job: here we pin
    /// the DATA side — an empty-but-real file must not be mistaken for a
    /// corrupt one (no .bak consultation, no error path), because a book that
    /// legitimately closed every position writes exactly that shape.
    #[test]
    fn an_empty_but_present_file_is_not_a_corruption() {
        let dir = std::env::temp_dir().join(format!("positiondb-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = PositionDb::new(dir.join("positions.jsonl"));

        // An all-positions-closed book: the file exists, is newline-terminated,
        // and carries zero rows. This is the NORMAL post-flatten shape.
        std::fs::write(db.path(), "").unwrap();
        assert!(db.load().is_empty());
        // No .bak was consulted or created.
        assert!(!dir.join("positions.bak").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// issue #953: the DEFAULT snapshot is per-mode — live keeps the
    /// historical spelling byte for byte (upgrade = zero migration,
    /// acceptance C), dry derives `.dry.jsonl` beside it so a
    /// same-directory live→dry switch boots into the dry book's OWN file.
    /// Mirrors the trade-log split's contract test.
    /// #14: re-saving an identical snapshot performs no IO — the second
    /// save leaves the canonical file and `.bak` untouched (no rewrite, no
    /// fsync, no copy), while a changed snapshot is still written and the
    /// book loads correctly either way.
    #[test]
    fn an_unchanged_snapshot_is_not_rewritten() {
        use std::fs::metadata;
        let dir = std::env::temp_dir().join(format!("positiondb-coalesce-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = PositionDb::new(dir.join("positions.jsonl"));

        db.save(&[pos("hft-1", dec!(10))]);
        let first = metadata(db.path()).unwrap().modified().unwrap();
        let bak_first = metadata(db.path().with_extension("bak"))
            .unwrap()
            .modified()
            .unwrap();

        // Same content again: no rewrite must happen.
        db.save(&[pos("hft-1", dec!(10))]);
        let second = metadata(db.path()).unwrap().modified().unwrap();
        let bak_second = metadata(db.path().with_extension("bak"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            first, second,
            "an identical re-save must not rewrite the canonical file"
        );
        assert_eq!(
            bak_first, bak_second,
            "an identical re-save must not rewrite .bak"
        );

        // A changed snapshot IS written, and loads correctly.
        db.save(&[pos("hft-1", dec!(10)), pos("hft-2", dec!(4))]);
        let changed = metadata(db.path()).unwrap().modified().unwrap();
        assert_ne!(first, changed, "a changed snapshot must be rewritten");
        assert_eq!(db.load().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_position_log_path_splits_by_mode() {
        assert_eq!(
            default_position_log_for(crate::model::Mode::Live),
            "data/positions/positions.jsonl"
        );
        assert_eq!(
            default_position_log_for(crate::model::Mode::Dry),
            "data/positions/positions.dry.jsonl"
        );
        assert_eq!(
            default_position_log_for(crate::model::Mode::ReadOnly),
            "data/positions/positions.dry.jsonl"
        );
    }

    #[test]
    fn recon_dedup_state_roundtrips_migrates_legacy_and_bounds_seen() {
        let dir = std::env::temp_dir().join(format!("positiondb-recon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = PositionDb::new(dir.join("positions.jsonl"));

        // 1. Legacy plain-integer `.recon` file migrates into legacy_watermark_ms.
        db.save_watermark(50_000);
        let migrated = db.load_recon_state();
        assert_eq!(migrated.legacy_watermark_ms, 50_000);
        assert_eq!(migrated.max_watermark_ms(), 50_000);
        assert!(migrated.is_seen("polymarket", Some("default"), "id:old", 50_000));
        assert!(!migrated.is_seen("polymarket", Some("default"), "id:new", 50_001));

        // 2. Structured JSON state isolates scopes, round-trips, and clears per account.
        let mut state = ReconDedupState::default();
        state.mark_seen("polymarket", Some("default"), "id:pm-1".into(), 1_100);
        state.mark_seen("kalshi", Some("paper"), "id:ka-1".into(), 1_099);
        db.save_recon_state(&state);
        let reloaded = db.load_recon_state();
        assert_eq!(reloaded, state);
        assert!(reloaded.is_seen("polymarket", Some("default"), "id:pm-1", 1_100));
        assert!(reloaded.is_seen("kalshi", Some("paper"), "id:ka-1", 1_099));
        assert!(!reloaded.is_seen("kalshi", Some("paper"), "id:ka-2", 1_099));

        let mut cleared = reloaded.clone();
        cleared.clear_account("default", false);
        assert!(!cleared.is_seen("polymarket", Some("default"), "id:pm-1", 1_100));
        assert!(
            cleared.is_seen("kalshi", Some("paper"), "id:ka-1", 1_099),
            "resetting default must not clear paper account recon dedup state"
        );

        // 3. Bounded pruning evicts oldest entries and advances pruned_floor_ms.
        let mut bounded = ReconDedupState::default();
        for i in 1..=(MAX_SEEN_PER_SCOPE as i64 + 10) {
            bounded.mark_seen("polymarket", Some("default"), format!("id:t-{i}"), i * 10);
        }
        let sk = ReconDedupState::scope_key("polymarket", Some("default"));
        let scope = &bounded.scopes[&sk];
        assert!(scope.seen.len() <= MAX_SEEN_PER_SCOPE);
        assert!(scope.pruned_floor_ms > 0);
        assert!(bounded.is_seen("polymarket", Some("default"), "id:t-1", 10));
        assert!(bounded.is_seen(
            "polymarket",
            Some("default"),
            &format!("id:t-{}", MAX_SEEN_PER_SCOPE + 10),
            (MAX_SEEN_PER_SCOPE as i64 + 10) * 10
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
