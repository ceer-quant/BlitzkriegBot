//! Market scanner — round timing, clock offset and tradeable-window gates.
//!
//! Venue-agnostic round math: slot derivation, expiry countdown, the clock
//! offset against the venue's reported end time, and the timing gates. The
//! Polymarket-specific slug construction and Gamma JSON parsing now live in the
//! Polymarket extension's `gamma` module.

use crate::model::CryptoMarket;
use std::collections::{HashMap, HashSet};

/// The clock bucket for markets (and corpora) that carry no venue tag — the
/// pre-multi-plugin behaviour. Empty string == this bucket everywhere the
/// scanner keys by venue.
const DEFAULT_VENUE: &str = "";

/// Duration labels live with the plugins that name their own round families
/// (issue 648): a plugin declares `MarketPlugin::round_labels`, the registry
/// aggregates them (`MarketPluginRegistry::round_labels`) and boot threads
/// the map into `CoreConfig::round_labels` — the `round_duration.get`
/// readout renders exactly what the plugins claimed. The kernel keeps no
/// label table of its own; the Polymarket extension's `gamma::duration_label`
/// is that plugin's own copy of its own vocabulary. What stays here is the
/// venue-agnostic slot-grid math, which never needed a label.
#[derive(Debug, Clone)]
pub struct ScannerConfig {
    pub assets: Vec<String>,
    pub round_duration_sec: i64,
    pub min_round_age_sec: i64,
    pub min_time_left_sec: i64,
}

impl Default for ScannerConfig {
    fn default() -> Self {
        Self {
            assets: vec!["BTC".into(), "ETH".into(), "SOL".into(), "XRP".into()],
            round_duration_sec: 900,
            min_round_age_sec: 30,
            min_time_left_sec: 180,
        }
    }
}

/// Why the tradeable window is closed, as data rather than a prose string.
///
/// The distinction matters for E2-b (#27): a strategy may declare an exemption
/// for the two *window* gates, but NOT for [`TimingBlock::NoMarkets`] — a round
/// with no discovered market has no priceable token, so nothing can be exempted
/// into existing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingBlock {
    /// No markets discovered for the current round.
    NoMarkets,
    /// Round younger than `min_round_age_sec`.
    TooYoung { age_sec: i64, min_age_sec: i64 },
    /// Fewer than `min_time_left_sec` seconds remain in the round.
    TooCloseToExpiry {
        time_left_sec: i64,
        min_time_left_sec: i64,
    },
}

impl TimingBlock {
    /// Whether a per-strategy declaration may waive this block. A structural
    /// precondition (no market at all) is never waivable.
    pub fn exemptible(&self) -> bool {
        !matches!(self, TimingBlock::NoMarkets)
    }
}

impl std::fmt::Display for TimingBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TimingBlock::NoMarkets => write!(f, "No active markets"),
            TimingBlock::TooYoung {
                age_sec,
                min_age_sec,
            } => {
                write!(f, "Round too young ({age_sec}s < {min_age_sec}s)")
            }
            TimingBlock::TooCloseToExpiry {
                time_left_sec,
                min_time_left_sec,
            } => {
                write!(
                    f,
                    "Too close to expiry ({time_left_sec}s < {min_time_left_sec}s)"
                )
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct RoundState {
    pub slot: i64,
    pub expires_at_ms: i64,
    pub age_sec: i64,
    pub time_left_sec: i64,
    pub markets: Vec<CryptoMarket>,
}

/// [`RoundState`] without the owned markets snapshot — the slot/window clock
/// alone. Hot-path callers (engine evaluation, timing gates) read only these
/// fields; the copy this variant avoids is a heap allocation per market per
/// call (E14).
#[derive(Debug, Clone, Copy)]
pub struct RoundTiming {
    pub slot: i64,
    pub expires_at_ms: i64,
    pub age_sec: i64,
    pub time_left_sec: i64,
}

/// One anchored round grid — a `(venue, duration)` family this deployment
/// runs. The pool of these is the scanner's answer to "which grids exist",
/// replacing a single global round length as the admission authority: an
/// account's grid write adds ITS family to the pool and nothing else, so a
/// sibling account's family keeps its grid instead of being closed off by a
/// deployment-wide switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    /// Slot length of this family's rounds, in seconds — the divisor every
    /// slot derivation for the family floors to.
    pub duration_sec: i64,
}

impl Grid {
    fn new(duration_sec: i64) -> Self {
        Self { duration_sec }
    }
}

pub struct Scanner {
    cfg: ScannerConfig,
    markets: Vec<CryptoMarket>,
    /// The round-grid pool: every `(venue, duration)` family this deployment
    /// may enter a round in, keyed by the family itself. Empty = nothing has
    /// been anchored yet, and the historic posture applies (each market rides
    /// its own declared family clock, no family is refused).
    ///
    /// The venue dimension is NOT decoration: the same 15m on two venues is
    /// two grids — each floors to its own wall clock (`clock_offset_ms` is a
    /// venue property) and each carries its own expiry declaration in
    /// `actual_end_time_ms`. The pool records WHO anchored a family so a
    /// per-account write can never speak for a sibling account or venue.
    grids: HashMap<(String, i64), Grid>,
    /// #1157: true once `set_scanner_round_duration` has been called at runtime,
    /// i.e. the operator overrode the boot grid. Once overridden, the active
    /// grid (`cfg.round_duration_sec`) is the SELECTION authority: a market is
    /// only tradable in the round its family matches the active grid, and
    /// `market_decl` keeps governing settlement timing only. Before any
    /// override (boot default grid) the historic per-market declared clock is
    /// preserved — "无写入场景维持现行为", so a dry/default boot with declared
    /// markets behaves exactly as before.
    grid_override: bool,
    /// RFC-661 M1: the `(venue, token)` dual-key index over `markets` —
    /// every row lands under its OWN venue's token keys, so the same
    /// byte-identical token under two venues is TWO independent instruments
    /// (each with its own market row, book, clock, positions and trade
    /// attribution). Rebuilt wholesale by `set_markets` (the table is small —
    /// a round's listings — so a rebuild per feed beats an incremental
    /// cache-invalidation contract). Insertion-order independent: the index
    /// maps (venue, token) → row position, nothing else.
    ///
    /// #627's "one row per token globally" invariant is SUPERSEDED here.
    token_index: HashMap<(String, String), usize>,
    /// The reverse index of `token_index`: token → the venues whose rows
    /// hold it. The token-only legacy lookups (`market_for_token`) consult
    /// this to tell "unique candidate" (resolve) from "ambiguous" (≥2 venues
    /// hold the token — refuse, never first-hit by insertion order).
    token_venues: HashMap<String, Vec<String>>,
    /// Venue-reported actual round end (ms), keyed by **(venue, round duration
    /// sec)** — the multi-family clock key (B1a). A venue can run SEVERAL
    /// round-length families at once (PM 15m matches alongside PM 1h markets);
    /// each family's expiry declaration lands in its own (venue, duration)
    /// slot, so a 15m close must never freeze a 1h sibling's countdown.
    /// Multi-plugin data planes keep one clock per venue on top of that: a
    /// Kalshi declaration must not move the Polymarket expiry and vice versa.
    /// The empty-string venue is the legacy bucket — markets (or corpora)
    /// without a venue tag — and the legacy single-duration key is
    /// `(DEFAULT_VENUE, cfg.round_duration_sec)`, so old replays behave
    /// exactly as the per-venue-only clock did.
    actual_end_time_ms: HashMap<(String, i64), i64>,
    /// Venue time − local time (ms), keyed by VENUE only — the offset is the
    /// venue's clock property, not a family's: the same venue's wall clock
    /// serves every round duration it lists.
    clock_offset_ms: HashMap<String, i64>,
    /// #1157: `(token, active grid)` pairs already logged at INFO. The guard is
    /// `&self` (every tick), so the set is interior mutability. Repeats are
    /// debug; the refusal does not read this set.
    off_grid_refusal_logged: std::sync::Mutex<HashSet<(String, i64)>>,
}

impl Scanner {
    pub fn new(cfg: ScannerConfig) -> Self {
        Self {
            cfg,
            markets: Vec::new(),
            grids: HashMap::new(),
            token_index: HashMap::new(),
            token_venues: HashMap::new(),
            actual_end_time_ms: HashMap::new(),
            clock_offset_ms: HashMap::new(),
            grid_override: false,
            off_grid_refusal_logged: std::sync::Mutex::new(HashSet::new()),
        }
    }

    pub fn set_config(&mut self, cfg: ScannerConfig) {
        self.cfg = cfg;
    }

    /// Anchor ONE grid: the family a single account (or the boot) runs. The
    /// write is additive by design — anchoring 300s for account A must not
    /// evict account B's 900s grid, which is exactly the cross-account bleed
    /// a single global round length caused.
    ///
    /// An empty `venue` anchors the venue-agnostic bucket (the legacy
    /// `DEFAULT_VENUE`), the same bucket `actual_end_time_ms` uses for markets
    /// without a venue tag.
    pub fn anchor_grid(&mut self, venue: &str, duration_sec: i64) {
        if duration_sec <= 0 {
            return;
        }
        self.grids
            .insert((venue.to_string(), duration_sec), Grid::new(duration_sec));
    }

    /// Replace the whole pool with `families` — the boot path, where the
    /// complete truth (global family + every account's anchored families) is
    /// known at once. Non-positive durations are skipped, never anchored.
    pub fn set_grids(&mut self, families: impl IntoIterator<Item = (String, i64)>) {
        self.grids.clear();
        for (venue, duration_sec) in families {
            self.anchor_grid(&venue, duration_sec);
        }
    }

    /// The anchored grids, sorted for a deterministic readout (the legacy
    /// bucket first, then venue, then duration).
    pub fn grid_keys(&self) -> Vec<(String, i64)> {
        let mut keys: Vec<(String, i64)> = self.grids.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Whether `(venue, duration_sec)` is a grid this deployment runs.
    ///
    /// An empty pool anchors nothing, so nothing is refused — the historic
    /// no-write posture, where every market rides its own declared family
    /// clock. Once anything is anchored the pool is the admission table: a
    /// family is enterable iff some anchored grid runs that DURATION. The
    /// venue dimension of the pool says who anchored the family, not who may
    /// trade it — the account dimension of entry (this account's anchor vs
    /// the market's declared family) belongs to the risk gate, which knows
    /// the account, and the scanner does not.
    pub fn admits_family(&self, venue: &str, duration_sec: i64) -> bool {
        if self.grids.is_empty() {
            return true;
        }
        if self
            .grids
            .contains_key(&(venue.to_string(), duration_sec))
        {
            return true;
        }
        self.grids.values().any(|g| g.duration_sec == duration_sec)
    }

    /// The slot of `duration_sec`'s grid on `venue`'s wall clock. Every slot
    /// derivation in the scanner goes through here: a grid is a
    /// `(venue, duration)` pair, never a deployment-wide constant.
    pub fn slot_at(&self, venue: &str, duration_sec: i64, local_now_ms: i64) -> i64 {
        let offset = self.clock_offset_ms.get(venue).copied().unwrap_or(0);
        let venue_now = local_now_ms + offset;
        venue_now / 1000 / duration_sec
    }

    /// #1157: mark the runtime grid as overridden by `set_scanner_round_duration`.
    /// From this point on the active grid is the selection authority (see
    /// `can_trade_reason_for` / `is_live_round_row`).
    pub fn set_grid_override(&mut self, overridden: bool) {
        self.grid_override = overridden;
    }

    pub fn markets(&self) -> &[CryptoMarket] {
        &self.markets
    }

    pub fn market(&self, asset: &str) -> Option<&CryptoMarket> {
        let up = asset.to_uppercase();
        self.markets.iter().find(|m| m.asset == up)
    }
    /// The market a token belongs to (either side) on ONE venue — the
    /// RFC-661 M1 venue-qualified lookup. Same-byte token under two venues
    /// resolves to the venue's OWN row; a venue that holds no row for the
    /// token returns `None` even when a sibling venue lists it.
    pub fn market_for_token_on_venue(&self, venue: &str, token: &str) -> Option<&CryptoMarket> {
        let idx = *self
            .token_index
            .get(&(venue.to_string(), token.to_string()))?;
        self.markets
            .get(idx)
            .filter(|m| m.venue == venue && (m.up_token_id == token || m.down_token_id == token))
    }

    /// The token-only legacy lookup (RFC-661 §4.3 compatible entry): resolves
    /// ONLY on a unique candidate — the whole table holds exactly one row
    /// carrying this token. Ambiguity (≥2 venues each hold a row) refuses
    /// with `None` — NEVER a first-hit by insertion order (that would revive
    /// #638's "first venue to arrive owns the row"). Single-venue
    /// deployments and old corpora (one row per token by construction)
    /// resolve exactly as before, byte-identical.
    pub fn market_for_token(&self, token: &str) -> Option<&CryptoMarket> {
        let venues = self.token_venues.get(token)?;
        if venues.len() != 1 {
            return None;
        }
        self.market_for_token_on_venue(&venues[0], token)
    }

    /// The venues whose rows carry `token` (sorted, deterministic). The
    /// ambiguity diagnostic: callers that must distinguish "unique candidate"
    /// from "refused as ambiguous" read this to NAME the candidate venues.
    pub fn venues_holding_token(&self, token: &str) -> Vec<String> {
        let mut v = self.token_venues.get(token).cloned().unwrap_or_default();
        v.sort();
        v
    }

    /// Rebuild both indexes from the row list. `set_markets` is the only
    /// write path, so the indexes are always the exact projection of
    /// `markets`.
    fn rebuild_token_index(&mut self) {
        self.token_index.clear();
        self.token_venues.clear();
        for (i, m) in self.markets.iter().enumerate() {
            for t in [&m.up_token_id, &m.down_token_id] {
                self.token_index.insert((m.venue.clone(), t.clone()), i);
                let venues = self.token_venues.entry(t.clone()).or_default();
                if !venues.contains(&m.venue) {
                    venues.push(m.venue.clone());
                }
            }
        }
    }

    pub fn set_markets(&mut self, markets: Vec<CryptoMarket>) {
        self.markets = markets;
        self.rebuild_token_index();
    }

    pub fn clock_offset_ms(&self) -> i64 {
        self.clock_offset_ms
            .get(DEFAULT_VENUE)
            .copied()
            .or_else(|| self.clock_offset_ms.values().copied().min())
            .unwrap_or(0)
    }

    /// Current round slot, floored to the round boundary using venue time.
    /// The slot grid is global this deployment (every plugin runs the same
    /// round length); only the expiry refinements are per-venue.
    pub fn current_slot(&self, local_now_ms: i64) -> i64 {
        let offset = self.clock_offset_ms();
        let venue_now = local_now_ms + offset;
        venue_now / 1000 / self.cfg.round_duration_sec
    }

    /// The round clock without a markets copy: slot, expiry and the two window
    /// gates. This is the shape the evaluation hot path consumes — it walks the
    /// scanner's live market list by reference, so cloning the owned snapshot
    /// per call (two heap-allocated strings per market, twice per evaluate)
    /// is pure waste there. `round_state` remains for callers that want the
    /// owned markets snapshot.
    ///
    /// With several venues live the global clock is the EARLIEST observed
    /// expiry (grid default when none): a round is tradeable only while every
    /// venue's market is still open, so the most conservative expiry gates the
    /// shared window. With one venue this is exactly the old single-value
    /// behaviour (the observed end replaces the grid, never min'ed with it).
    pub fn round_timing(&self, local_now_ms: i64) -> RoundTiming {
        self.round_timing_for_venue(DEFAULT_VENUE, local_now_ms)
    }

    /// The same clock, refined to ONE venue's observed expiry (empty venue =
    /// the legacy bucket). Callers that already know the venue of the market
    /// they judge (per-candidate gates, per-token exits) use this so one
    /// venue's observed drift never freezes a sibling venue's trading.
    ///
    /// 单族兼容（B1a 回放逐字节不变的关键）：这里 = `round_timing_for` 于
    /// `(venue, cfg.round_duration_sec)` 的同族折叠。经旧入口写路径
    /// （`observe_end_time_for_venue`）落表的所有观察都带 cfg 的 duration，
    /// 单族语料下同族 min ≡ 旧的全表 min —— 断言钉在
    /// `legacy_venue_entry_equals_pre_b1a_semantics`。
    pub fn round_timing_for_venue(&self, venue: &str, local_now_ms: i64) -> RoundTiming {
        self.round_timing_for(venue, self.cfg.round_duration_sec, local_now_ms)
    }

    /// E3 (轮次多族收尾): the legacy VENUE bucket's clock at an EXPLICIT
    /// duration — `round_timing()` with only the duration refined. The
    /// strategy-context sites (`evaluate`/`replay_candidates`/
    /// `confirmed_diagnostics`) have no single candidate to name a venue,
    /// so the venue dimension stays the historical legacy bucket (the same
    /// fold `round_timing()` read) while the duration grid follows the
    /// market rows' own declared family. A single-family table resolves the
    /// duration to the configured grid, making this verbatim
    /// `round_timing()`.
    pub fn round_timing_legacy_at(&self, duration_sec: i64, local_now_ms: i64) -> RoundTiming {
        self.round_timing_for(DEFAULT_VENUE, duration_sec, local_now_ms)
    }

    /// The multi-family clock (B1a): the round timing of ONE (venue, duration)
    /// family. The slot grid comes from the FAMILY's duration
    /// (`duration` sec per slot, venue-offset adjusted), the family's own
    /// declaration is authoritative, and the conservative fallback folds ONLY
    /// same-duration observations — a PM 1h market's time_left must never be
    /// pinned to 0 by a kalshi 15m sibling's expiry (cross-family decay is
    /// not contagion).
    pub fn round_timing_for(
        &self,
        venue: &str,
        duration_sec: i64,
        local_now_ms: i64,
    ) -> RoundTiming {
        let offset = self.clock_offset_ms.get(venue).copied().unwrap_or(0);
        let venue_now = local_now_ms + offset;
        let slot = venue_now / 1000 / duration_sec;
        let grid = (slot + 1) * duration_sec * 1000;
        // Same-family fold only: the family key carries the duration, so a
        // sibling family's (much nearer) expiry never gates this clock. A
        // venue with no own declaration reads the earliest same-duration
        // expiry — the conservative shared window (a round is tradeable only
        // while every same-duration venue's market is still open); with no
        // declaration at all in the family, the family's own grid. Single-
        // family deployments fold the whole table, byte-identical with the
        // pre-B1a `round_timing_for_venue` behaviour.
        let earliest_in_family = self
            .actual_end_time_ms
            .iter()
            .filter(|((_, d), t)| *d == duration_sec && **t > 0)
            .map(|(_, t)| *t)
            .min();
        let effective = match self
            .actual_end_time_ms
            .get(&(venue.to_string(), duration_sec))
        {
            // The venue's own declaration (in this family) is authoritative
            // for its markets.
            Some(t) if *t > 0 => *t,
            // No own declaration: the conservative family clock — the earliest
            // observed expiry across same-duration venues, or the family grid
            // when none has spoken.
            _ => earliest_in_family.unwrap_or(grid),
        };
        let time_left = ((effective - local_now_ms) / 1000).max(0);
        RoundTiming {
            slot,
            expires_at_ms: effective,
            age_sec: duration_sec - time_left,
            time_left_sec: time_left,
        }
    }

    /// The (venue, duration) clocks that have SPOKEN (an in-band expiry
    /// declaration landed in their slot), as ordered unique pairs — the key
    /// set of `round_timing_for`. The per-venue rows the panel renders walk
    /// this in B1a's wire assembly: one row per family, `durationSec` carried.
    ///
    /// 排序确定（插入序不稳定）：legacy venue（空串）恒排最前，其余按
    /// venue 名字典序、同 venue 内按 duration 升序 —— 门禁可逐字节断言
    /// 行序。`observed_venue_keys`（旧口径）从这里派生 unique venues。
    pub fn observed_clock_keys(&self) -> Vec<(String, i64)> {
        let mut keys: Vec<(String, i64)> = self
            .actual_end_time_ms
            .iter()
            .filter(|(_, t)| **t > 0)
            .map(|((v, d), _)| (v.clone(), *d))
            .collect();
        keys.sort_by(|a, b| {
            if a.0.is_empty() {
                if b.0.is_empty() {
                    a.1.cmp(&b.1)
                } else {
                    std::cmp::Ordering::Less
                }
            } else if b.0.is_empty() {
                std::cmp::Ordering::Greater
            } else {
                a.cmp(b)
            }
        });
        keys
    }

    /// The venues that have SPOKEN (an in-band expiry declaration landed in
    /// their clock slot) plus the legacy bucket when it holds a value — the
    /// key set of `round_timing_for_venue`. Read-only views (`engine.round`
    /// 的 per-venue 轮次行) walk this instead of guessing: a venue without a
    /// declaration has no authoritative clock of its own, and inventing one
    /// for the panel would contradict the conservative window the trading
    /// side actually consumes.
    ///
    /// 排序确定（插入序不稳定，BTreeMap 没用上）：legacy bucket（空串）
    /// 恒排最前，其余按 venue 名字典序 —— 门禁可逐字节断言行序。
    pub fn observed_venue_keys(&self) -> Vec<String> {
        let mut venues: Vec<String> = Vec::new();
        for (v, _) in self.observed_clock_keys() {
            if !venues.contains(&v) {
                venues.push(v);
            }
        }
        venues
    }

    pub fn round_state(&self, local_now_ms: i64) -> RoundState {
        let t = self.round_timing(local_now_ms);
        RoundState {
            slot: t.slot,
            expires_at_ms: t.expires_at_ms,
            age_sec: t.age_sec,
            time_left_sec: t.time_left_sec,
            markets: self.markets.clone(),
        }
    }

    /// Tradeable window: markets present, round old enough, not too close to expiry.
    pub fn can_trade(&self, local_now_ms: i64) -> Result<(), String> {
        self.can_trade_reason(local_now_ms)
            .map_err(|b| b.to_string())
    }

    /// The same check as [`Self::can_trade`], as a structured reason so the
    /// engine can tell a waivable window gate from the structural precondition
    /// (E2-b / #27). The expiry gate reads the EARLIEST expiry across venues
    /// (a round whose any-venue market is about to close is not tradeable),
    /// while presence/age stay global — this is the whole-table verdict the
    /// replay wake math relies on.
    pub fn can_trade_reason(&self, local_now_ms: i64) -> Result<(), TimingBlock> {
        let t = self.round_timing(local_now_ms);
        if self.markets.is_empty() {
            return Err(TimingBlock::NoMarkets);
        }
        if t.age_sec < self.cfg.min_round_age_sec {
            return Err(TimingBlock::TooYoung {
                age_sec: t.age_sec,
                min_age_sec: self.cfg.min_round_age_sec,
            });
        }
        if t.time_left_sec < self.cfg.min_time_left_sec {
            return Err(TimingBlock::TooCloseToExpiry {
                time_left_sec: t.time_left_sec,
                min_time_left_sec: self.cfg.min_time_left_sec,
            });
        }
        Ok(())
    }

    /// Per-market form of [`Self::can_trade_reason`]: the expiry gate reads
    /// THE MARKET'S OWN venue clock, so one venue running hot-to-expiry no
    /// longer freezes a sibling venue's candidates (multi-plugin data plane).
    /// Presence and age remain global (they describe the shared round).
    ///
    /// B1c-family refinement (E2): the clock is the market's OWN (venue,
    /// duration) family — `round_timing_for` on the row's declared
    /// `round_duration_sec` (`0` = legacy/undeclared → the configured global
    /// grid, exactly the pre-E2 read). The previous shape folded to
    /// `(venue, cfg.round_duration_sec)`, a grid the row's family key never
    /// speaks under: an 86400s declaration lands in `(venue, 86400)`
    /// (engine writes per feed duration), so the global-900s read could never
    /// see it and every gate verdict was computed off a stale grid instead of
    /// the family's own. Single-family tables resolve every row to
    /// `cfg.round_duration_sec` — the projection is identical, byte for byte.
    pub fn can_trade_reason_for(
        &self,
        market: &CryptoMarket,
        local_now_ms: i64,
    ) -> Result<(), TimingBlock> {
        if self.markets.is_empty() {
            return Err(TimingBlock::NoMarkets);
        }
        let family_duration = if market.round_duration_sec > 0 {
            market.round_duration_sec
        } else {
            self.cfg.round_duration_sec
        };
        // #1157: once the runtime grid has been overridden, the active grid is
        // the selection authority — a market whose family does not match the
        // active grid is not in this round and cannot be entered. This is a
        // structural precondition (NoMarkets is never waivable), so a strategy
        // exemption cannot force an off-grid entry. market_decl keeps governing
        // settlement timing (`family_duration` above feeds `round_timing_for`),
        // but it no longer governs which round a market may be traded in.
        if self.grid_override && family_duration != self.cfg.round_duration_sec {
            // #1157: INFO once per (token, active grid); repeats are debug.
            // Drop the lock before logging so a subscriber cannot re-enter.
            let grid = self.cfg.round_duration_sec;
            let first = {
                let mut seen = self
                    .off_grid_refusal_logged
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                seen.insert((market.up_token_id.clone(), grid))
            };
            if first {
                tracing::info!(
                    target: "engine",
                    market = %market.asset,
                    token = %market.up_token_id,
                    declared = market.round_duration_sec,
                    grid,
                    family = family_duration,
                    "round grid override: market family does not match the active grid — entry refused (market_decl keeps governing settlement timing only)"
                );
            } else {
                tracing::debug!(
                    target: "engine",
                    market = %market.asset,
                    token = %market.up_token_id,
                    declared = market.round_duration_sec,
                    grid,
                    family = family_duration,
                    "round grid override: market family does not match the active grid — entry refused (market_decl keeps governing settlement timing only)"
                );
            }
            return Err(TimingBlock::NoMarkets);
        }
        let t = self.round_timing_for(&market.venue, family_duration, local_now_ms);
        if t.age_sec < self.cfg.min_round_age_sec {
            return Err(TimingBlock::TooYoung {
                age_sec: t.age_sec,
                min_age_sec: self.cfg.min_round_age_sec,
            });
        }
        if t.time_left_sec < self.cfg.min_time_left_sec {
            return Err(TimingBlock::TooCloseToExpiry {
                time_left_sec: t.time_left_sec,
                min_time_left_sec: self.cfg.min_time_left_sec,
            });
        }
        Ok(())
    }

    /// E2 (multi-family read views): whether `market` is a row of the round
    /// CURRENTLY BEING TRADED — the shared filter predicate of the two
    /// per-market read views (`books_view`, the `marketPrices` rows of
    /// `engine.round`). The #560 contract ("expiry slot = the clock's current
    /// slot + 1, `round_slot == 0` legacy rows always pass") judged every row
    /// on the GLOBAL grid (`current_slot(now) + 1`): a row whose family runs
    /// its own round length (a PM daily discovery stamps `(slot, 86400)`)
    /// never equals the 900s grid's `+1`, so BOTH views silently dropped every
    /// foreign-family row — B1d's multi-family discovery instances fed rows
    /// the panel could never show. The predicate therefore judges each row on
    /// ITS OWN (venue, duration) family clock: the row's declared
    /// `round_duration_sec` (0 = legacy/undeclared → the configured global
    /// grid) picks the family, `round_timing_for` derives that family's
    /// current slot, and the row is live iff its slot is that family's +1.
    ///
    /// `round_slot == 0` stays an unconditional pass (old corpora, the #560
    /// bridge). Single-family deployments (every row declares or defaults to
    /// the configured grid, offsets 0) resolve the family clock to exactly the
    /// global grid — the verdict is bit-identical with the pre-E2
    /// `current_slot(now) + 1` comparison.
    ///
    /// #1165 L4 (读视图真相): the grid override is a SELECTION authority only
    /// (`can_trade_reason_for`) — it never filters the read views. An in-flight
    /// off-grid round stays visible until its natural settlement (#1129
    /// semantics): the override write must not blank the round a position is
    /// currently held in, and the engine clock must never be synthesized into
    /// a fake countdown for a family whose rows have not landed yet.
    pub fn is_live_round_row(&self, market: &CryptoMarket, local_now_ms: i64) -> bool {
        if market.round_slot == 0 {
            return true;
        }
        let family_duration = if market.round_duration_sec > 0 {
            market.round_duration_sec
        } else {
            self.cfg.round_duration_sec
        };
        let t = self.round_timing_for(&market.venue, family_duration, local_now_ms);
        market.round_slot == t.slot + 1
    }

    /// Record the venue-reported end time and derive the clock offset — in the
    /// reporting market's OWN venue slot.
    ///
    /// A declaration more than two rounds out (in either direction) is
    /// REFUSED rather than adopted: a discovery bug feeding a strike-ladder
    /// expiry (years ahead) or a long-stale timestamp would otherwise hijack
    /// the round clock, and every timing decision (`time_left_sec`, the exit
    /// policy's clock, the D-31 floor) drifts with it. The slot grid keeps
    /// running on its own cadence until an in-band declaration arrives.
    pub fn observe_end_time(&mut self, end_ms: i64, local_now_ms: i64) {
        self.observe_end_time_for_venue(DEFAULT_VENUE, end_ms, local_now_ms);
    }

    /// The same observation, stamped into `venue`'s clock slot. An empty
    /// venue lands in the legacy bucket, keeping #498-era corpora identical.
    ///
    /// B1a 兼容委托：duration 取 cfg 的全局轮长 —— 旧调用方（engine.rs
    /// 的 merge/rollover 观察点）零改动可编译，写入的键落在
    /// `(venue, cfg.round_duration_sec)`，即旧单族语义的精确化身。多族
    /// 写入走 [`Self::observe_end_time_for`]。
    pub fn observe_end_time_for_venue(&mut self, venue: &str, end_ms: i64, local_now_ms: i64) {
        self.observe_end_time_for(venue, self.cfg.round_duration_sec, end_ms, local_now_ms);
    }

    /// Record the venue-reported end time into the (venue, duration) family
    /// slot — the multi-family write path (B1a). The guard semantics are the
    /// per-venue path's, verbatim: non-positive declarations ignored, and a
    /// declaration more than two rounds (of THIS family's duration) out in
    /// either direction REFUSED rather than adopted, so a discovery bug or a
    /// long-stale timestamp cannot hijack the family clock. The clock offset
    /// stays keyed by venue alone — it is the venue's wall-clock property,
    /// shared by every family the venue runs.
    pub fn observe_end_time_for(
        &mut self,
        venue: &str,
        duration_sec: i64,
        end_ms: i64,
        local_now_ms: i64,
    ) {
        if end_ms <= 0 || duration_sec <= 0 {
            return;
        }
        let round_ms = duration_sec * 1000;
        if (end_ms - local_now_ms).abs() > 2 * round_ms {
            return;
        }
        self.actual_end_time_ms
            .insert((venue.to_string(), duration_sec), end_ms);
        let local_slot = (local_now_ms / 1000) / duration_sec;
        let local_expected_end = (local_slot + 1) * duration_sec * 1000;
        self.clock_offset_ms
            .insert(venue.to_string(), end_ms - local_expected_end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::sync::{Arc, Mutex};

    /// 网格池的准入语义：锚定一个账户的族，绝不关闭同部署里别的族。
    /// 这是 #1272 的根因所在 —— 单张全局网格下，账户 A 写 300s 会让账户 B
    /// 的 900s 市场全部 NoMarkets；池化后 A 的写入只 ADD 自己的族。
    #[test]
    fn anchoring_a_sibling_grid_never_evicts_another_family() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        // 没有任何锚定：历史姿态，不拒绝任何族（每行按自己声明的族走）。
        assert!(s.admits_family("polymarket", 900));
        assert!(s.admits_family("polymarket", 300));

        s.anchor_grid("polymarket", 900);
        s.anchor_grid("polymarket", 300);
        assert!(
            s.admits_family("polymarket", 900),
            "the sibling account's 900s family keeps its grid"
        );
        assert!(s.admits_family("polymarket", 300));
        assert!(
            !s.admits_family("polymarket", 60),
            "a family nobody anchored is not enterable"
        );

        // 池以 (venue, duration) 为键：同族在别的 venue 上锚定同样有效
        // （venue 维度记录的是谁锚定的，不是谁可以交易）。
        s.set_grids(vec![("kalshi".to_string(), 3600)]);
        assert_eq!(
            s.grid_keys(),
            vec![("kalshi".to_string(), 3600)],
            "set_grids replaces the pool wholesale (the boot path)"
        );
        assert!(s.admits_family("polymarket", 3600));
        assert!(
            !s.admits_family("polymarket", 900),
            "a wholesale boot pool speaks only for what it lists"
        );

        // 非正值不是网格，绝不入池。
        s.anchor_grid("polymarket", 0);
        s.anchor_grid("polymarket", -300);
        assert_eq!(s.grid_keys().len(), 1);
    }

    /// slot 计算一律带键：同一个 venue 上，不同族的 slot 各自按自己的网格取整，
    /// 共用该 venue 的墙钟偏移（偏移是 venue 的属性，不是族的）。
    #[test]
    fn slot_at_floors_each_family_on_its_own_grid() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        // 无偏移：1_000_000 ms = 1000 s。
        assert_eq!(s.slot_at("polymarket", 900, now), 1);
        assert_eq!(s.slot_at("polymarket", 300, now), 3);
        assert_eq!(s.slot_at("polymarket", 3600, now), 0);

        // venue 偏移对该 venue 的每个族一致生效（这里 +500 ms 不跨边界）。
        s.observe_end_time_for_venue("polymarket", 1_800_500, now);
        assert_eq!(s.clock_offset_ms.get("polymarket").copied(), Some(500));
        assert_eq!(s.slot_at("polymarket", 900, now), 1);
        assert_eq!(s.slot_at("polymarket", 300, now), 3);
        // 一个从未开口的 venue 没有偏移，按本地钟走。
        assert_eq!(s.slot_at("kalshi", 300, now), 3);
    }

    #[test]
    fn slot_and_round_state_math() {
        let s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        // 900_000 ms boundary: slot 1, expiry 1_800_000.
        let now = 1_000_000i64;
        assert_eq!(s.current_slot(now), 1);
        let r = s.round_state(now);
        assert_eq!(r.expires_at_ms, 1_800_000);
        assert_eq!(r.time_left_sec, 800);
        assert_eq!(r.age_sec, 100);
    }

    #[test]
    fn clock_offset_from_reported_end_time() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        // Local expected end for slot 1 = 1_800_000; the venue says 1_800_500.
        s.observe_end_time(1_800_500, now);
        assert_eq!(s.clock_offset_ms(), 500);
    }

    #[test]
    fn observed_venue_keys_lists_who_spoke_legacy_first_and_deterministically() {
        // #550（症状②）的口径来源：per-venue 轮次行只列「已经开口」的
        // venue —— legacy bucket（空串）恒排最前，其余字典序；未开口的
        // venue（没有 in-band 声明）绝不出现，显示链不发明 trading 侧
        // 不消费的钟。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        assert!(
            s.observed_venue_keys().is_empty(),
            "no declaration → no venue spoke → no rows"
        );
        s.observe_end_time_for_venue("kalshi", 1_800_500, now);
        s.observe_end_time_for_venue("polymarket", 1_799_800, now);
        assert_eq!(
            s.observed_venue_keys(),
            vec!["kalshi".to_string(), "polymarket".to_string()],
            "non-legacy keys are lexicographic"
        );
        // The legacy bucket (empty venue) sorts FIRST when it holds a value.
        s.observe_end_time_for_venue("", 1_800_200, now);
        assert_eq!(
            s.observed_venue_keys(),
            vec![
                String::new(),
                "kalshi".to_string(),
                "polymarket".to_string()
            ],
            "the legacy bucket leads the list"
        );
        // An out-of-band (refused) declaration does not make a venue "speak".
        s.observe_end_time_for_venue("ghost", now + 10 * 365 * 86_400_000, now);
        assert!(
            !s.observed_venue_keys().contains(&"ghost".to_string()),
            "a refused declaration must not open a clock slot"
        );
    }

    #[test]
    fn out_of_band_end_time_declarations_are_refused() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        let observed = |s: &Scanner| {
            s.actual_end_time_ms
                .get(&(DEFAULT_VENUE.to_string(), 900))
                .copied()
                .unwrap_or(0)
        };
        // A strike-ladder expiry years ahead (the kalshi discovery bug fed a
        // 2045 close into this path) must not hijack the round clock.
        s.observe_end_time(now + 10 * 365 * 86_400_000, now);
        assert_eq!(observed(&s), 0, "out-of-band declaration refused");
        assert_eq!(s.clock_offset_ms(), 0);
        // Same for a stale timestamp far in the past.
        s.observe_end_time(now - 3 * 900_000, now);
        assert_eq!(observed(&s), 0);
        // In-band (≤ 2 rounds out) still lands.
        s.observe_end_time(now + 1_800_000, now);
        assert_eq!(observed(&s), now + 1_800_000);
    }

    #[test]
    fn can_trade_enforces_age_and_time_left() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            min_round_age_sec: 30,
            min_time_left_sec: 180,
            ..Default::default()
        });
        // No markets → blocked.
        assert!(s.can_trade(1_000_000).is_err());
        s.set_markets(vec![CryptoMarket {
            asset: "BTC".into(),
            condition_id: "c".into(),
            question_id: "q".into(),
            up_token_id: "u".into(),
            down_token_id: "d".into(),
            up_price: dec!(0.5),
            down_price: dec!(0.5),
            expires_at_ms: 1_800_000,
            round_slot: 1,
            round_duration_sec: 900,
            archive_verdict: false,
            venue: String::new(),
            neg_risk: true,
            question: "".into(),
        }]);
        // age 100s, time_left 800s → ok
        assert!(s.can_trade(1_000_000).is_ok());
        // Very close to expiry → blocked.
        assert!(s.can_trade(1_799_900).is_err());
    }

    #[test]
    fn the_timing_block_is_structured_and_keeps_the_prose_form() {
        // E2-b (#27): the engine needs the reason as data (to decide whether a
        // strategy may waive it) while every existing caller keeps the string.
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            min_round_age_sec: 30,
            min_time_left_sec: 180,
            ..Default::default()
        });
        assert_eq!(s.can_trade_reason(1_000_000), Err(TimingBlock::NoMarkets));
        assert_eq!(s.can_trade(1_000_000).unwrap_err(), "No active markets");

        s.set_markets(vec![CryptoMarket {
            asset: "BTC".into(),
            condition_id: "c".into(),
            question_id: "q".into(),
            up_token_id: "u".into(),
            down_token_id: "d".into(),
            up_price: dec!(0.5),
            down_price: dec!(0.5),
            expires_at_ms: 1_800_000,
            round_slot: 1,
            round_duration_sec: 900,
            archive_verdict: false,
            venue: String::new(),
            neg_risk: true,
            question: "".into(),
        }]);
        // Round is 10s old at t=1_000_000 + ... → age 10s < 30s.
        assert_eq!(
            s.can_trade_reason(900_000),
            Err(TimingBlock::TooYoung {
                age_sec: 0,
                min_age_sec: 30
            })
        );
        assert_eq!(
            s.can_trade_reason(1_799_900),
            Err(TimingBlock::TooCloseToExpiry {
                time_left_sec: 0,
                min_time_left_sec: 180
            })
        );
        assert!(s.can_trade_reason(1_000_000).is_ok());
    }

    #[test]
    fn only_the_window_gates_are_exemptible() {
        // A per-strategy declaration may waive the window gates; a round with no
        // market at all is a structural precondition and never waivable.
        assert!(!TimingBlock::NoMarkets.exemptible());
        assert!(
            TimingBlock::TooYoung {
                age_sec: 0,
                min_age_sec: 30
            }
            .exemptible()
        );
        assert!(
            TimingBlock::TooCloseToExpiry {
                time_left_sec: 0,
                min_time_left_sec: 180
            }
            .exemptible()
        );
        assert!(
            TimingBlock::TooCloseToExpiry {
                time_left_sec: 120,
                min_time_left_sec: 180
            }
            .to_string()
            .contains("Too close to expiry (120s < 180s)")
        );
    }

    // ── B1a：多族 (venue, duration) 时钟键 ──────────────────────────────

    #[test]
    fn cross_family_clocks_get_their_own_slot_and_expiry() {
        // 同一时刻（无任何观察、无偏移）两个族各推各的 slot/expiry：
        // 900s 族与 3600s 族在 now = 1_000_000（slot 边界 900_000 与
        // 3_600_000 的整倍数相差甚远）必须得出不同的 slot 与到期，证明
        // slot 网格跟族走，不再全局一根尺。
        let s = Scanner::new(ScannerConfig {
            round_duration_sec: 3600,
            ..Default::default()
        });
        let now = 1_000_000i64;
        let f15 = s.round_timing_for("polymarket", 900, now);
        let f1h = s.round_timing_for("polymarket", 3600, now);
        // 900s grid: slot 1, expiry 1_800_000。3600s grid: slot 0, expiry 3_600_000。
        assert_eq!(f15.slot, 1);
        assert_eq!(f15.expires_at_ms, 1_800_000);
        assert_eq!(f15.time_left_sec, 800);
        assert_eq!(f15.age_sec, 100);
        assert_eq!(f1h.slot, 0);
        assert_eq!(f1h.expires_at_ms, 3_600_000);
        assert_eq!(f1h.time_left_sec, 2_600);
        assert_eq!(f1h.age_sec, 1_000);
        assert_ne!(f15.slot, f1h.slot);
        assert_ne!(f15.expires_at_ms, f1h.expires_at_ms);
    }

    #[test]
    fn a_15m_observation_never_pollutes_a_1h_clock() {
        // 族内折叠隔离证明：kalshi@900 的到期声明落表后，polymarket@3600
        // 在「自己没有声明」时的兜底折叠只扫同 duration 键 —— 15m 的
        // observed expiry（近得多）不得把 1h 的 time_left 钉死。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        // A kalshi 15m declaration, in-band for the 900s family.
        s.observe_end_time_for("kalshi", 900, 1_800_500, now);
        // A polymarket 1h declaration too — the 1h family has its OWN voice.
        s.observe_end_time_for("polymarket", 3600, 3_600_200, now);

        // PM@3600 reads its OWN declaration (authoritative per family).
        let pm_1h = s.round_timing_for("polymarket", 3600, now);
        assert_eq!(
            pm_1h.expires_at_ms, 3_600_200,
            "own family declaration wins"
        );
        assert_eq!(pm_1h.time_left_sec, 2_600);

        // A 1h venue that has NOT spoken folds ONLY same-duration clocks:
        // the 15m expiry (1_800_500) must not appear in its fold.
        let other_1h = s.round_timing_for("kalshi", 3600, now);
        assert_eq!(
            other_1h.expires_at_ms, 3_600_200,
            "the 1h fold sees the only 1h declaration, never the 15m one"
        );

        // And the 15m family keeps its own clock despite the 1h presence.
        let k15 = s.round_timing_for("kalshi", 900, now);
        assert_eq!(k15.expires_at_ms, 1_800_500);
        assert_eq!(k15.time_left_sec, 800);
    }
    #[test]
    fn family_fallback_folds_within_the_same_duration_only() {
        // 兜底 earliest_observed 折叠的同族性：唯一声明在 15m 族，1h 族
        // 无任何声明 → 1h 兜底走自己的网格（不是 15m 的 observed）。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        s.observe_end_time_for("kalshi", 900, 1_800_300, now);
        let silent_1h = s.round_timing_for("polymarket", 3600, now);
        assert_eq!(
            silent_1h.expires_at_ms, 3_600_000,
            "a family with no declarations falls back to ITS OWN grid, never a sibling family's expiry"
        );
        assert_eq!(
            silent_1h.slot, 0,
            "the 1h slot grid runs on the family duration"
        );
        // The 15m family's own fold still sees the declaration.
        let fold_15 = s.round_timing_for("polymarket", 900, now);
        assert_eq!(
            fold_15.expires_at_ms, 1_800_300,
            "same-family fold reaches the sibling's declaration"
        );
    }

    #[test]
    fn legacy_venue_entry_equals_pre_b1a_semantics() {
        // 回放逐字节不变的关键证明：多 venue 单族观察表下，旧入口
        // `round_timing_for_venue` 的结果与升级前语义一致。升级前：
        // slot = current_slot（cfg 网格 + venue 偏移），折叠 = 全表
        // `>0` min（升级前全表 = 单族表，同族折叠 ≡ 全表 min），own
        // declaration 权威。这些期望值是升级前语义的手工演算（同一
        // 公式），不是改动后的输出。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 900_000i64;
        s.observe_end_time_for_venue("polymarket", 1_800_500, now);
        s.observe_end_time_for_venue("kalshi", 1_799_800, now);
        s.observe_end_time_for_venue("", 1_800_200, now);

        // Own declaration authoritative; offset-derived slot grid unchanged.
        let pm = s.round_timing_for_venue("polymarket", now);
        assert_eq!(pm.slot, 1, "offset-adjusted slot: (900_000 + 500ms) / 900s");
        assert_eq!(pm.expires_at_ms, 1_800_500);
        assert_eq!(
            pm.time_left_sec, 900,
            "(1_800_500 − 900_000)ms / 1000, floored"
        );
        assert_eq!(pm.age_sec, 0, "age = duration − time_left");

        let k = s.round_timing_for_venue("kalshi", now);
        assert_eq!(k.expires_at_ms, 1_799_800);
        assert_eq!(k.time_left_sec, 899);

        // A venue with no voice folds the whole single-family table's min.
        let ghost = s.round_timing_for_venue("ghost", now);
        assert_eq!(
            ghost.expires_at_ms, 1_799_800,
            "single-family fold ≡ the pre-B1a whole-table min"
        );

        // The same values through the new keyed entry — the legacy entry IS
        // the (venue, cfg.duration) projection.
        let pm2 = s.round_timing_for("polymarket", 900, now);
        assert_eq!(pm.slot, pm2.slot);
        assert_eq!(pm.expires_at_ms, pm2.expires_at_ms);
        assert_eq!(pm.time_left_sec, pm2.time_left_sec);

        // The global entry (`round_timing`, legacy bucket) is byte-untouched:
        // the empty-venue clock folds the same single-family table.
        let global = s.round_timing(now);
        assert_eq!(global.slot, 1);
        assert_eq!(global.expires_at_ms, 1_800_200);
        assert_eq!(global.time_left_sec, 900);
    }

    #[test]
    fn observe_end_time_for_writes_family_keys_and_keeps_offset_per_venue() {
        // 写路径：多族声明各落各族键；偏移仍按 venue 一份（后来族的声明
        // 刷新同一 venue 的偏移，不另立族表）。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        s.observe_end_time_for("polymarket", 900, 1_800_500, now);
        s.observe_end_time_for("polymarket", 3600, 3_600_900, now);

        // The 900s family stores its value under the family key (visible
        // through the read path; the map is private, so assert by clock).
        assert_eq!(
            s.round_timing_for("polymarket", 900, now).expires_at_ms,
            1_800_500
        );
        assert_eq!(
            s.round_timing_for("polymarket", 3600, now).expires_at_ms,
            3_600_900
        );

        // Offset stays per venue: the LAST in-band declaration refreshed the
        // same (single) offset entry — 3_600_900 − local expected 1h end.
        // Local expected end for the 3600s family at now = (1_000_000/1000/
        // 3600 + 1) * 3600 * 1000 = 3_600_000 → offset 900.
        assert_eq!(s.clock_offset_ms(), 900);

        // Guard semantics copied verbatim: non-positive refused.
        s.observe_end_time_for("polymarket", 900, 0, now);
        assert_eq!(
            s.round_timing_for("polymarket", 900, now).expires_at_ms,
            1_800_500,
            "0 refused"
        );
        // Out-of-band (this family's own 2-round band) refused: the ghost's
        // own key stays absent, and its read falls back to the conservative
        // same-family clock — the polymarket declaration that IS in band.
        s.observe_end_time_for("ghost", 900, now + 10 * 365 * 86_400_000, now);
        assert_eq!(
            s.round_timing_for("ghost", 900, now).expires_at_ms,
            1_800_500,
            "the refused declaration leaves no ghost key; the family fold reads the in-band sibling"
        );
        // A non-positive duration is a malformed call — ignored wholesale.
        s.observe_end_time_for("polymarket", 0, 1_800_500, now);
        assert!(
            !s.observed_clock_keys()
                .iter()
                .any(|(v, d)| v == "polymarket" && *d == 0),
            "duration ≤ 0 never opens a family key"
        );
    }

    #[test]
    fn observed_clock_keys_dedupe_and_order_deterministically() {
        // 去重保序：legacy venue 恒最前；其余按 (venue, duration) 字典序；
        // 同 (venue,duration) 只一行（去重）；未开口的 venue/族绝不出现。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        assert!(
            s.observed_clock_keys().is_empty(),
            "no declaration → no rows"
        );
        let now = 1_000_000i64;
        s.observe_end_time_for("polymarket", 3600, 3_600_500, now);
        s.observe_end_time_for("kalshi", 900, 1_800_500, now);
        s.observe_end_time_for("kalshi", 3600, 3_600_200, now);
        s.observe_end_time_for("kalshi", 900, 1_800_600, now); // refresh, not a new key
        s.observe_end_time_for("", 900, 1_800_200, now);
        assert_eq!(
            s.observed_clock_keys(),
            vec![
                (String::new(), 900),
                ("kalshi".to_string(), 900),
                ("kalshi".to_string(), 3600),
                ("polymarket".to_string(), 3600),
            ],
            "legacy first, then (venue, duration) lexicographic, deduped"
        );
        // A refused declaration never opens a key.
        s.observe_end_time_for("ghost", 900, now + 10 * 365 * 86_400_000, now);
        assert!(!s.observed_clock_keys().iter().any(|(v, _)| v == "ghost"));
        // The legacy venue list derives from the clock keys, order intact.
        assert_eq!(
            s.observed_venue_keys(),
            vec![
                String::new(),
                "kalshi".to_string(),
                "polymarket".to_string()
            ],
            "unique venues in the clock-key order"
        );
    }

    #[test]
    fn out_of_band_family_declarations_are_refused_per_family_band() {
        // 守卫带按族轮长算：3600s 族的 ±2 轮 = ±7200s，900s 族拒收的
        // 30 分钟外声明在 1h 族 in-band。
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            ..Default::default()
        });
        let now = 1_000_000i64;
        // 3_600_000ms out: refused by the 900s family (band ±1_800_000)…
        s.observe_end_time_for("kalshi", 900, now + 3_600_000, now);
        assert!(
            !s.observed_clock_keys()
                .contains(&("kalshi".to_string(), 900)),
            "outside the 15m family's ±2-round band"
        );
        // …but in-band for the 3600s family (band ±7_200_000).
        s.observe_end_time_for("kalshi", 3600, now + 3_600_000, now);
        assert_eq!(
            s.round_timing_for("kalshi", 3600, now).expires_at_ms,
            now + 3_600_000,
            "the same declaration is inside the 1h family's band"
        );
    }

    // ── E2：入场 timing 门按行自身族钟（多族漏网 ①）────────────────────

    /// Local row fixture (the engine test module's `venue_market` shape):
    /// a 900s-declared BTC row expiring at `end_ms` on `venue`.
    fn gate_market(end_ms: i64, venue: &str) -> CryptoMarket {
        CryptoMarket {
            asset: "BTC".into(),
            condition_id: format!("cond-{venue}"),
            question_id: format!("q-{venue}"),
            up_token_id: format!("{venue}-up"),
            down_token_id: format!("{venue}-down"),
            up_price: rust_decimal_macros::dec!(0.6),
            down_price: rust_decimal_macros::dec!(0.4),
            expires_at_ms: end_ms,
            round_slot: end_ms / 1000 / 900,
            round_duration_sec: 900,
            archive_verdict: false,
            venue: venue.into(),
            neg_risk: true,
            question: "BTC up or down".into(),
        }
    }

    /// A daily (86400s) market's declaration lands in its (venue, 86400)
    /// family clock — a key the pre-E2 read (`round_timing_for_venue` =
    /// (venue, cfg 900s)) could never consult, so `can_trade_reason_for`
    /// judged the row on the global grid and mis-timed every verdict. The
    /// gate must read the row's OWN family: inside the daily family's active
    /// window the market trades even while the global 900s grid sits in a
    /// different phase; a same-venue 900s row still answers to the 900s
    /// family, unchanged.
    #[test]
    fn entry_timing_gate_judges_a_daily_market_on_its_own_family_clock() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            min_round_age_sec: 0,
            min_time_left_sec: 180,
            ..Default::default()
        });
        // now = 1_000_000ms: the 900s grid is 100s into slot 1 (800s left).
        let now = 1_000_000i64;
        // The daily market's declaration, in-band for the 86400s family:
        // the round ends one day after the grid slot now sits in.
        let daily_end = (now / 1000 / 86_400 + 1) * 86_400 * 1000;
        s.observe_end_time_for("polymarket", 86_400, daily_end, now);
        let mut daily = gate_market(daily_end, "polymarket");
        daily.round_duration_sec = 86_400;
        daily.round_slot = daily_end / 1000 / 86_400;
        s.set_markets(vec![daily.clone()]);

        // Pre-E2 the gate read (polymarket, 900): the earliest 900s-grid
        // fallback — nothing had spoken there — pinned time_left to the 900s
        // grid's phase (800s), while the OWN family shows ~86_300s. The
        // family clock is what trades.
        let t = s.can_trade_reason_for(&daily, now);
        assert!(
            t.is_ok(),
            "a daily market inside its own family's active window trades: {t:?}"
        );
        assert_eq!(
            s.round_timing_for("polymarket", 86_400, now).time_left_sec,
            (daily_end - now) / 1000,
            "the family clock carries the daily declaration, not the 900s grid"
        );

        // The gate stays honest WITHIN the family: pull the daily close into
        // the force-exit window (an in-band refusal would be the guard, so
        // instead judge at a `now` where the family clock itself runs low —
        // shift the declaration to end 100s out; 100s < 100_000ms band) and
        // the same row is refused.
        let mut s2 = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            min_round_age_sec: 0,
            min_time_left_sec: 180,
            ..Default::default()
        });
        let near_end = now + 100_000;
        s2.observe_end_time_for("polymarket", 86_400, near_end, now);
        let mut hot = gate_market(near_end, "polymarket");
        hot.round_duration_sec = 86_400;
        hot.round_slot = near_end / 1000 / 86_400;
        s2.set_markets(vec![hot.clone()]);
        assert_eq!(
            s2.can_trade_reason_for(&hot, now),
            Err(TimingBlock::TooCloseToExpiry {
                time_left_sec: 100,
                min_time_left_sec: 180
            }),
            "inside the family's force-exit window the gate still blocks"
        );
    }

    /// The single-family legacy path is byte-identical: a row declaring 0
    /// (or the configured 900s) answers to the (venue, cfg) family — the
    /// exact clock `round_timing_for_venue` folded to before E2 — so every
    /// pre-E2 verdict (including the sibling-venue per-market refinement)
    /// reproduces bit for bit.
    #[test]
    fn entry_timing_gate_legacy_rows_still_answer_to_the_global_family() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            min_round_age_sec: 0,
            min_time_left_sec: 180,
            ..Default::default()
        });
        let poly_end = 1_800_000i64;
        let kalshi_end = 1_950_000i64;
        s.observe_end_time_for_venue("polymarket", poly_end, 900_000);
        s.observe_end_time_for_venue("kalshi", kalshi_end, 900_000);
        let poly = gate_market(poly_end, "polymarket");
        let kalshi = gate_market(kalshi_end, "kalshi");
        s.set_markets(vec![poly.clone(), kalshi.clone()]);

        // The pre-E2 per-venue verdict, verbatim: at 1_630_000 the polymarket
        // close sits 170s out (< 180 → blocked) and kalshi's 320s out (ok) —
        // the exact numbers the pre-E2 test pinned.
        let now = 1_630_000i64;
        assert_eq!(
            s.can_trade_reason_for(&poly, now),
            Err(TimingBlock::TooCloseToExpiry {
                time_left_sec: 170,
                min_time_left_sec: 180
            }),
            "the polymarket row keeps its own-window refusal"
        );
        assert!(
            s.can_trade_reason_for(&kalshi, now).is_ok(),
            "the kalshi row keeps its own-window admission"
        );

        // A zero-declared row (legacy archive) folds to the cfg grid — the
        // same verdict the pre-E2 read produced.
        let mut ghost = gate_market(poly_end, "ghost");
        ghost.round_duration_sec = 0;
        assert_eq!(
            s.can_trade_reason_for(&ghost, now),
            Err(TimingBlock::TooCloseToExpiry {
                time_left_sec: 170,
                min_time_left_sec: 180
            }),
            "undeclared rows ride the configured grid, exactly as before"
        );
    }

    /// #1157: once `set_scanner_round_duration` has been called at runtime, the
    /// active grid is the selection authority — a market whose declared family
    /// does not match the active grid is not tradable in this round
    /// (`NoMarkets`, not waivable), while `market_decl` still governs settlement
    /// timing only. Before any override the historic per-market declared clock
    /// is preserved.
    #[test]
    fn runtime_grid_override_makes_active_grid_the_selection_authority() {
        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 900,
            min_round_age_sec: 0,
            min_time_left_sec: 0,
            ..Default::default()
        });
        let now = 1_000_000i64;
        s.set_markets(vec![gate_market(1_800_000, "polymarket")]);

        // Before any override: a 5m-declared market trades on its own declared
        // clock even though the boot grid is 900s — historic behavior preserved
        // ("无写入场景维持现行为").
        let mut m5 = gate_market(1_800_000, "polymarket");
        m5.round_duration_sec = 300;
        assert!(
            s.can_trade_reason_for(&m5, now).is_ok(),
            "no override: declared market trades its own clock"
        );

        // Runtime override to 1h: mirror Engine::set_scanner_round_duration.
        s.cfg.round_duration_sec = 3600;
        s.set_grid_override(true);

        // A 5m-declared market is no longer in the active 1h round → blocked,
        // and the block is structural (NoMarkets, never waivable).
        assert_eq!(
            s.can_trade_reason_for(&m5, now),
            Err(TimingBlock::NoMarkets),
            "override: 5m market not in the 1h round"
        );

        // A 1h-declared market IS in the active round (slot 1 of the 3600s grid).
        let mut m1h = gate_market(3_600_000, "polymarket");
        m1h.round_duration_sec = 3600;
        m1h.round_slot = 1;
        assert!(
            s.can_trade_reason_for(&m1h, now).is_ok(),
            "override: 1h market in the 1h round"
        );

        // An undeclared market falls back to the active grid → in the active round.
        let mut m0 = gate_market(3_600_000, "polymarket");
        m0.round_duration_sec = 0;
        assert!(
            s.can_trade_reason_for(&m0, now).is_ok(),
            "override: undeclared market rides the active grid"
        );

        // #1165 L4: the override is a SELECTION authority only — the read views
        // keep every row's own family clock. The in-flight 5m round (the round
        // a position is held in when the grid was overridden: its expiry slot
        // is the 5m family's current slot + 1, expiry 1350 s → slot 4 at
        // now=1000 s) stays a live read row until natural settlement, even
        // though entries into its family are refused.
        let mut m5_inflight = gate_market(1_350_000, "polymarket");
        m5_inflight.round_duration_sec = 300;
        m5_inflight.round_slot = 4;
        assert!(
            !s.is_live_round_row(&m5, now),
            "override: a 5m row whose family round already settled is not live"
        );
        assert!(
            s.is_live_round_row(&m5_inflight, now),
            "override: the in-flight 5m round stays visible until natural settlement"
        );
        assert!(
            s.is_live_round_row(&m1h, now),
            "override: 1h row live on 1h grid"
        );
    }

    /// #1157: repeated evaluations of one `(token, grid)` emit INFO once
    /// (further hits are DEBUG). A new token or grid logs again.
    #[test]
    fn off_grid_refusal_info_is_once_per_token_and_grid() {
        use tracing::Level;
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::registry;

        let mut s = Scanner::new(ScannerConfig {
            round_duration_sec: 300,
            min_round_age_sec: 0,
            min_time_left_sec: 0,
            ..Default::default()
        });
        s.set_grid_override(true);
        let now = 1_000_000i64;
        let mut sol = gate_market(1_800_000, "polymarket");
        sol.asset = "SOL".into();
        sol.up_token_id = "sol-up".into();
        sol.down_token_id = "sol-down".into();
        sol.round_duration_sec = 900;
        s.set_markets(vec![sol.clone()]);

        let (capture, got) = OffGridLogCapture::new();
        tracing::subscriber::with_default(registry().with(capture), || {
            for _ in 0..3 {
                assert_eq!(
                    s.can_trade_reason_for(&sol, now),
                    Err(TimingBlock::NoMarkets),
                    "off-grid entry stays refused on every tick"
                );
            }
        });
        let levels = got.lock().expect("capture").clone();
        assert_eq!(
            levels.iter().filter(|l| **l == Level::INFO).count(),
            1,
            "INFO once for the repeated (token, grid): {levels:?}"
        );
        assert_eq!(
            levels.iter().filter(|l| **l == Level::DEBUG).count(),
            2,
            "the two repeats are debug, not info: {levels:?}"
        );
        assert_eq!(
            s.off_grid_refusal_logged.lock().expect("set").len(),
            1,
            "the dedupe set grows once for the repeated market"
        );

        let mut eth = sol.clone();
        eth.asset = "ETH".into();
        eth.up_token_id = "eth-up".into();
        let (capture, got) = OffGridLogCapture::new();
        tracing::subscriber::with_default(registry().with(capture), || {
            assert_eq!(
                s.can_trade_reason_for(&eth, now),
                Err(TimingBlock::NoMarkets)
            );
            assert_eq!(
                s.can_trade_reason_for(&eth, now),
                Err(TimingBlock::NoMarkets)
            );
        });
        let levels = got.lock().expect("capture").clone();
        assert_eq!(
            levels.iter().filter(|l| **l == Level::INFO).count(),
            1,
            "a different token on the same grid logs INFO once: {levels:?}"
        );
        assert_eq!(s.off_grid_refusal_logged.lock().expect("set").len(), 2);

        s.cfg.round_duration_sec = 3600;
        let (capture, got) = OffGridLogCapture::new();
        tracing::subscriber::with_default(registry().with(capture), || {
            assert_eq!(
                s.can_trade_reason_for(&sol, now),
                Err(TimingBlock::NoMarkets)
            );
            assert_eq!(
                s.can_trade_reason_for(&sol, now),
                Err(TimingBlock::NoMarkets)
            );
        });
        let levels = got.lock().expect("capture").clone();
        assert_eq!(
            levels.iter().filter(|l| **l == Level::INFO).count(),
            1,
            "the same token on a new active grid logs INFO once more: {levels:?}"
        );
        assert_eq!(s.off_grid_refusal_logged.lock().expect("set").len(), 3);

        let mut on_grid = sol.clone();
        on_grid.round_duration_sec = 3600;
        assert!(
            s.can_trade_reason_for(&on_grid, now).is_ok(),
            "a family that matches the active grid is not an off-grid refusal"
        );
        assert_eq!(
            s.off_grid_refusal_logged.lock().expect("set").len(),
            3,
            "an on-grid row does not join the dedupe set"
        );
    }

    /// `target = "engine"` events for the #1157 line. Thread-local subscriber.
    #[derive(Clone)]
    struct OffGridLogCapture(Arc<Mutex<Vec<tracing::Level>>>);

    impl OffGridLogCapture {
        fn new() -> (Self, Arc<Mutex<Vec<tracing::Level>>>) {
            let buf = Arc::new(Mutex::new(Vec::new()));
            (Self(buf.clone()), buf)
        }
    }

    struct OffGridMessage<'a>(&'a mut String);

    impl tracing::field::Visit for OffGridMessage<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0.push_str(&format!("{value:?}"));
            }
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0.push_str(value);
            }
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for OffGridLogCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() != "engine" {
                return;
            }
            let mut msg = String::new();
            event.record(&mut OffGridMessage(&mut msg));
            if !msg.contains("round grid override") {
                return;
            }
            self.0
                .lock()
                .expect("capture")
                .push(*event.metadata().level());
        }
    }
}
