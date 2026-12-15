//! Hedge Market Regime Guard — short-horizon microstructure & cross-asset trend
//! modeling for market-neutral `pair_*` strategies (paralleling `SpotPanicGuard`
//! for Smart Routing).
//!
//! Market-neutral pair makers thrive in range-bound/choppy markets (`Chop`) and
//! suffer correlated single-leg blowups during fast directional breakouts or
//! cross-asset macro-beta waves (`TrendShock`). This guard observes live spot
//! ticks across all monitored assets (`BTC`, `ETH`, `SOL`, `XRP`) plus live
//! unpaired-leg stress and gates ONLY fresh opening `pair_*` entries — never
//! blocking gap-fill completions, taker rescues, merges, or exits.

use crate::spot_panic::SpotPanicLevel;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, VecDeque};

const WINDOW_RETENTION_MS: i64 = 320_000;
const FAST_WINDOW_MS: i64 = 6_000;
const SHORT_WINDOW_MS: i64 = 30_000;
const MEDIUM_WINDOW_MS: i64 = 60_000;
const SLOW_WINDOW_MS: i64 = 180_000;
const MACRO_WINDOW_MS: i64 = 300_000;
const SAMPLE_BUCKET_MS: i64 = 1_000;

// Slow-bleed 3m/5m directional & realized-volatility ceilings for fresh pair_* entries
const ASSET_180S_BPS_TREND: f64 = 25.0;
const ASSET_180S_ER_TREND: f64 = 0.55;
const ASSET_180S_VOL_RANGE_BPS: f64 = 35.0;
const ASSET_300S_VOL_RANGE_BPS: f64 = 45.0;
/// Maximum simultaneous dual-ask sum (`ask_up + ask_dn`) considered a true
/// pair-discount arbitrage opportunity (`<= 0.995`). Above 1.00, static
/// two-sided 5m passive quoting is structurally negative-EV short-gamma.
pub const HEDGE_PAIR_TRUE_ASK_DISCOUNT_CAP: Decimal = dec!(0.995);
/// Maximum opening leg price allowed on a fresh `pair_*` quote without a true
/// simultaneous ask discount (refuses extreme wing legs `> 0.80`, symmetric
/// with `min_leg_price = 0.20`, while allowing normal pairs like `0.42 / 0.55`).
pub const HEDGE_PAIR_MAX_FRESH_LEG_PX: Decimal = dec!(0.80);

use serde::{Deserialize, Serialize};

// Fast micro-impulse thresholds (5s-6s spot spike; filtered out of 1-tick chop noise)
const ASSET_6S_BPS_IMPULSE: f64 = 14.0;
const BTC_6S_BPS_LEAD: f64 = 12.0;
const FAST_SYNC_6S_BPS: f64 = 10.0;
const FAST_6S_ER_MIN: f64 = 0.70;
const FAST_SYNC_SHOCK_MIN_ASSETS: usize = 2;

// Polymarket orderbook mid-price jump shock thresholds (5s window)
const BOOK_WINDOW_MS: i64 = 5_000;
const BOOK_MID_JUMP_SHOCK: f64 = 0.18;
const BOOK_MID_ACTIVE_MIN: f64 = 0.18;
const BOOK_MID_ACTIVE_MAX: f64 = 0.82;
const ASSET_BOOK_SHOCK_COOLDOWN_MS: i64 = 30_000;
const MAX_TRACKED_BOOK_TOKENS: usize = 64;

// State-machine hysteresis and fail-closed spot freshness
const MIN_TRANSITION_DWELL_MS: i64 = 15_000;
const SPOT_STALE_BLOCK_MS: i64 = 30_000;

// Single-asset directional breakout thresholds
const ASSET_30S_BPS_TREND: f64 = 18.0;
const ASSET_30S_ER_TREND: f64 = 0.65;
const ASSET_60S_BPS_TREND: f64 = 28.0;
const ASSET_60S_ER_TREND: f64 = 0.60;
const ASSET_30S_BPS_IMPULSE: f64 = 35.0;

// Single-asset caution thresholds
const ASSET_30S_BPS_CAUTION: f64 = 12.0;
const ASSET_30S_ER_CAUTION: f64 = 0.55;
const ASSET_60S_BPS_CAUTION: f64 = 18.0;
const ASSET_60S_ER_CAUTION: f64 = 0.50;

// Cross-asset macro-beta sync thresholds
const SYNC_30S_BPS: f64 = 10.0;
const SYNC_60S_BPS: f64 = 15.0;
const SYNC_SHOCK_MIN_ASSETS: usize = 3;

// BTC macro-beta leader breakout thresholds
const BTC_30S_BPS_LEAD: f64 = 20.0;
const BTC_30S_ER_LEAD: f64 = 0.62;
const BTC_60S_BPS_LEAD: f64 = 30.0;
const BTC_60S_ER_LEAD: f64 = 0.58;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HedgeMarketRegime {
    Chop,
    Transition,
    TrendShock,
}

impl HedgeMarketRegime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chop => "chop",
            Self::Transition => "transition",
            Self::TrendShock => "trend_shock",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HedgeRegimeTransition {
    pub from: HedgeMarketRegime,
    pub to: HedgeMarketRegime,
    pub reason: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HedgeAssetRegimeView {
    pub asset: String,
    pub ret30s_bps: f64,
    pub ret60s_bps: f64,
    pub er30s: f64,
    pub er60s: f64,
    pub trending: bool,
    pub caution: bool,
    pub blocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HedgeRegimeView {
    pub enabled: bool,
    pub state: String,
    pub reason: String,
    pub cooldown_remaining_sec: i64,
    pub sync_direction: String,
    pub sync_count: usize,
    pub tracked_assets: usize,
    pub blocked_entries: u64,
    pub cancelled_resting: u64,
    pub assets: Vec<HedgeAssetRegimeView>,
}

#[derive(Debug, Clone, Default)]
struct AssetWindowMetrics {
    ret_6s_bps: f64,
    er_6s: f64,
    ret_30s_bps: f64,
    ret_60s_bps: f64,
    er_30s: f64,
    er_60s: f64,
    ret_180s_bps: f64,
    er_180s: f64,
    vol_180s_bps: f64,
    vol_300s_bps: f64,
    trending: bool,
    caution: bool,
    sync_dir: i8,
    fast_sync_dir: i8,
}

#[derive(Debug, Clone)]
pub struct HedgeRegimeGuard {
    enabled: bool,
    cooldown_sec: i64,
    state: HedgeMarketRegime,
    reason: String,
    cooldown_until_ms: i64,
    transition_until_ms: i64,
    market_shock_until_ms: i64,
    last_spot_ms: i64,
    last_eval_ms: i64,
    sync_direction: &'static str,
    sync_count: usize,
    blocked_entries: u64,
    cancelled_resting: u64,
    samples: BTreeMap<String, VecDeque<(i64, f64)>>,
    book_mids: BTreeMap<String, VecDeque<(i64, f64)>>,
    asset_book_shock_until_ms: BTreeMap<String, i64>,
    metrics: BTreeMap<String, AssetWindowMetrics>,
    transitions: Vec<HedgeRegimeTransition>,
    pending_drain_reason: Option<String>,
    pending_asset_drains: Vec<(String, String)>,
    macro_stress_reason: Option<String>,
}

impl Default for HedgeRegimeGuard {
    fn default() -> Self {
        Self::new(true, 90)
    }
}

impl HedgeRegimeGuard {
    pub fn new(enabled: bool, cooldown_sec: i64) -> Self {
        Self {
            enabled,
            cooldown_sec: cooldown_sec.clamp(15, 600),
            state: HedgeMarketRegime::Chop,
            reason: "震荡区间，允许双腿挂单".to_string(),
            cooldown_until_ms: 0,
            transition_until_ms: 0,
            market_shock_until_ms: 0,
            last_spot_ms: 0,
            last_eval_ms: 0,
            sync_direction: "neutral",
            sync_count: 0,
            blocked_entries: 0,
            cancelled_resting: 0,
            samples: BTreeMap::new(),
            book_mids: BTreeMap::new(),
            asset_book_shock_until_ms: BTreeMap::new(),
            metrics: BTreeMap::new(),
            transitions: Vec::new(),
            pending_drain_reason: None,
            pending_asset_drains: Vec::new(),
            macro_stress_reason: None,
        }
    }

    pub fn set_config(&mut self, enabled: bool, cooldown_sec: i64) {
        self.enabled = enabled;
        self.cooldown_sec = cooldown_sec.clamp(15, 600);
        if !enabled {
            self.pending_drain_reason = None;
            self.pending_asset_drains.clear();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn state(&self) -> HedgeMarketRegime {
        self.state
    }

    pub fn on_spot(&mut self, asset: &str, price: Decimal, now_ms: i64) {
        let Some(px) = price.to_f64() else {
            return;
        };
        if !px.is_finite() || px <= 0.0 || now_ms <= 0 {
            return;
        }
        let key = asset.trim().to_ascii_uppercase();
        if key.is_empty() {
            return;
        }
        self.last_spot_ms = self.last_spot_ms.max(now_ms);
        let ring = self.samples.entry(key.clone()).or_default();
        if let Some(last) = ring.back_mut() {
            if now_ms < last.0 {
                return;
            }
            if now_ms - last.0 < SAMPLE_BUCKET_MS {
                last.1 = px;
            } else {
                ring.push_back((now_ms, px));
            }
        } else {
            ring.push_back((now_ms, px));
        }
        let cutoff = now_ms.saturating_sub(WINDOW_RETENTION_MS);
        while ring.front().is_some_and(|(ts, _)| *ts < cutoff) {
            ring.pop_front();
        }
        let was_trending = self.metrics.get(&key).is_some_and(|m| m.trending);
        let m = compute_asset_metrics(ring, now_ms);
        let now_trending = m.trending;
        let reason_if_new = now_trending.then(|| {
            format!(
                "单币趋势突破：{key} (6s {:+.1}bps, 30s {:+.1}bps ER {:.2})",
                m.ret_6s_bps, m.ret_30s_bps, m.er_30s
            )
        });
        self.metrics.insert(key.clone(), m);
        if self.enabled
            && !was_trending
            && let Some(reason) = reason_if_new
            && !self.pending_asset_drains.iter().any(|(a, _)| a == &key)
        {
            self.pending_asset_drains.push((key, reason));
        }
        self.recompute_global(now_ms, None);
    }

    /// Observe a Polymarket orderbook mid-price update. A sudden >= 0.08 jump
    /// within 5s inside the active trading band [0.18, 0.82] sets a per-asset
    /// book-shock cooldown (draining fresh orders on that asset without
    /// polluting unrelated coins); >= 2 assets jumping simultaneously escalate
    /// to global `TrendShock`.
    pub fn on_book_mid(&mut self, asset: &str, token_id: &str, mid: Decimal, now_ms: i64) {
        if !self.enabled || now_ms <= 0 || token_id.is_empty() {
            return;
        }
        let Some(px) = mid.to_f64() else {
            return;
        };
        if !px.is_finite() || !(BOOK_MID_ACTIVE_MIN..=BOOK_MID_ACTIVE_MAX).contains(&px) {
            return;
        }
        if !self.book_mids.contains_key(token_id)
            && self.book_mids.len() >= MAX_TRACKED_BOOK_TOKENS
            && let Some(oldest_key) = self
                .book_mids
                .iter()
                .min_by_key(|(_, q)| q.back().map(|(ts, _)| *ts).unwrap_or(0))
                .map(|(k, _)| k.clone())
        {
            self.book_mids.remove(&oldest_key);
        }
        let ring = self.book_mids.entry(token_id.to_string()).or_default();
        if let Some(last) = ring.back_mut() {
            if now_ms < last.0 {
                return;
            }
            if now_ms - last.0 < 500 {
                last.1 = px;
            } else {
                ring.push_back((now_ms, px));
            }
        } else {
            ring.push_back((now_ms, px));
        }
        let cutoff = now_ms.saturating_sub(BOOK_WINDOW_MS);
        while ring.front().is_some_and(|(ts, _)| *ts < cutoff) {
            ring.pop_front();
        }
        if ring.len() < 2 {
            return;
        }
        let mut min_px = f64::INFINITY;
        let mut max_px = f64::NEG_INFINITY;
        for &(_, v) in ring.iter() {
            min_px = min_px.min(v);
            max_px = max_px.max(v);
        }
        let jump = max_px - min_px;
        if jump + 1e-9 >= BOOK_MID_JUMP_SHOCK {
            let asset_key = asset.trim().to_ascii_uppercase();
            let label = if asset_key.is_empty() {
                token_id.to_string()
            } else {
                asset_key.clone()
            };
            let reason = format!(
                "盘口瞬时跳变：{label} 5s 内盘口中价波动 {jump:.2} (>= {BOOK_MID_JUMP_SHOCK:.2})"
            );
            let until = now_ms.saturating_add(ASSET_BOOK_SHOCK_COOLDOWN_MS);
            let was_shocked = self
                .asset_book_shock_until_ms
                .get(&label)
                .is_some_and(|&u| now_ms < u);
            self.asset_book_shock_until_ms
                .entry(label.clone())
                .and_modify(|u| *u = (*u).max(until))
                .or_insert(until);
            if !was_shocked
                && !asset_key.is_empty()
                && !self
                    .pending_asset_drains
                    .iter()
                    .any(|(a, _)| a == &asset_key)
            {
                self.pending_asset_drains.push((asset_key, reason.clone()));
            }
            let active_book_shock_assets = self
                .asset_book_shock_until_ms
                .values()
                .filter(|&&u| now_ms < u)
                .count();
            if active_book_shock_assets >= 2 {
                let global_reason = format!(
                    "多币种盘口跳变：{active_book_shock_assets} 个币种 5s 内盘口剧烈波动（最新 {label} {jump:.2}），暂停新开对冲"
                );
                let cd_ms = self.cooldown_sec.min(60) * 1_000;
                self.recompute_global(now_ms, Some((global_reason, cd_ms, true)));
            } else {
                self.transition_until_ms = self
                    .transition_until_ms
                    .max(now_ms.saturating_add(MIN_TRANSITION_DWELL_MS));
                self.recompute_global(now_ms, None);
            }
        }
    }

    pub fn is_asset_trending(&self, asset: &str) -> bool {
        let key = asset.trim().to_ascii_uppercase();
        self.metrics.get(&key).is_some_and(|m| m.trending)
    }

    fn is_asset_book_shocked_at(&self, asset: &str, now_ms: i64) -> bool {
        let key = asset.trim().to_ascii_uppercase();
        self.asset_book_shock_until_ms
            .get(&key)
            .is_some_and(|&u| now_ms < u)
    }

    /// True when real market stress (not merely unpaired-leg self-feedback)
    /// affects `asset` at `self.last_eval_ms`.
    pub fn is_regime_stressed(&self, asset: &str) -> bool {
        let ref_ms = self.last_eval_ms;
        self.enabled
            && (self.market_shock_until_ms > ref_ms
                || self.is_asset_trending(asset)
                || self.is_asset_book_shocked_at(asset, ref_ms))
    }

    /// Direction-aware stress check for early Taker rescue: returns `true` only
    /// when a genuine market shock (spot breakout or book jump — never purely
    /// `on_unpaired_stress` circular feedback) is moving AGAINST the held leg's
    /// direction. Prevents panic-dumping a leg when the market is moving in its
    /// favor or when an unrelated coin wobbled.
    pub fn is_asset_adversely_stressed(&self, asset: &str, held_is_up: bool, now_ms: i64) -> bool {
        if !self.enabled {
            return false;
        }
        // Direct orderbook mid jump on this asset is immediate evidence of local repricing.
        if self.is_asset_book_shocked_at(asset, now_ms) {
            return true;
        }
        let adverse_sign = if held_is_up { -1.0 } else { 1.0 };
        let key = asset.trim().to_ascii_uppercase();
        if let Some(m) = self.metrics.get(&key)
            && m.trending
        {
            let dir_ret = if m.ret_6s_bps.abs() >= ASSET_6S_BPS_IMPULSE {
                m.ret_6s_bps
            } else if m.ret_30s_bps.abs() >= ASSET_30S_BPS_TREND {
                m.ret_30s_bps
            } else {
                m.ret_60s_bps
            };
            if dir_ret * adverse_sign > 0.0 {
                return true;
            }
        }
        if self.market_shock_until_ms > now_ms {
            let sync_adverse = (held_is_up && self.sync_direction == "down")
                || (!held_is_up && self.sync_direction == "up");
            let btc_adverse = self.metrics.get("BTC").is_some_and(|btc| {
                let r = if btc.ret_6s_bps.abs() >= BTC_6S_BPS_LEAD {
                    btc.ret_6s_bps
                } else {
                    btc.ret_30s_bps
                };
                r * adverse_sign > 0.0
            });
            return sync_adverse || btc_adverse;
        }
        false
    }

    /// Live feedback from `Core`'s open hedge positions: if an active single-leg
    /// exposure is near force-hedge or multiple legs are simultaneously unpaired
    /// past grace, escalate to `TrendShock` so no additional fresh pairs open
    /// into the same wave — without marking `market_shock_until_ms`, so this
    /// pause cannot self-trigger `early_rescue` on other open legs.
    pub fn on_unpaired_stress(
        &mut self,
        aged_unpaired_count: usize,
        near_force_hedge_count: usize,
        now_ms: i64,
    ) {
        if !self.enabled || now_ms <= 0 {
            return;
        }
        let stress_reason = if near_force_hedge_count > 0 {
            Some(format!(
                "单腿风险反馈：{near_force_hedge_count} 笔未配对单腿逼近强对冲线，暂停新开对冲"
            ))
        } else if aged_unpaired_count >= 2 {
            Some(format!(
                "单腿级联保护：{aged_unpaired_count} 笔未配对单腿同时滞留，暂停新开对冲"
            ))
        } else {
            None
        };
        if let Some(reason) = stress_reason {
            // Shorter 45s cooldown for live unpaired stress so recovery is brisk once hedged.
            let stress_cd_ms = (self.cooldown_sec.min(45)) * 1_000;
            self.recompute_global(now_ms, Some((reason, stress_cd_ms, false)));
        }
    }

    pub fn tick(&mut self, now_ms: i64) {
        if now_ms <= 0 {
            return;
        }
        let cutoff = now_ms.saturating_sub(WINDOW_RETENTION_MS);
        for (asset, ring) in &mut self.samples {
            while ring.front().is_some_and(|(ts, _)| *ts < cutoff) {
                ring.pop_front();
            }
            let m = compute_asset_metrics(ring, now_ms);
            self.metrics.insert(asset.clone(), m);
        }
        let book_cutoff = now_ms.saturating_sub(BOOK_WINDOW_MS * 2);
        self.book_mids.retain(|_, ring| {
            while ring.front().is_some_and(|(ts, _)| *ts < book_cutoff) {
                ring.pop_front();
            }
            !ring.is_empty()
        });
        self.recompute_global(now_ms, None);
    }

    pub fn take_transitions(&mut self) -> Vec<HedgeRegimeTransition> {
        std::mem::take(&mut self.transitions)
    }

    pub fn take_due_drain(&mut self) -> Option<String> {
        if !self.enabled {
            self.pending_drain_reason = None;
            return None;
        }
        self.pending_drain_reason.take()
    }

    pub fn take_due_asset_drains(&mut self) -> Vec<(String, String)> {
        if !self.enabled {
            self.pending_asset_drains.clear();
            return Vec::new();
        }
        std::mem::take(&mut self.pending_asset_drains)
    }

    pub fn note_cancelled_resting(&mut self, count: usize) {
        self.cancelled_resting = self.cancelled_resting.saturating_add(count as u64);
    }

    /// Couple macro `SpotPanicGuard` regime stress into `HedgeRegimeGuard`:
    /// only `Panic` or fail-closed `Unsure` pauses fresh `pair_*` openings
    /// (market-neutral pairs continue quoting during `Elevated` drift).
    pub fn on_macro_stress(&mut self, level: SpotPanicLevel, reason: &str, now_ms: i64) {
        if !self.enabled {
            return;
        }
        let stressed = matches!(level, SpotPanicLevel::Panic | SpotPanicLevel::Unsure);
        if stressed {
            let msg = if reason.is_empty() {
                format!("macro_spot_regime_{}", level.as_str())
            } else {
                format!("macro_spot_regime_{}: {reason}", level.as_str())
            };
            let newly_stressed = self.macro_stress_reason.is_none();
            self.macro_stress_reason = Some(msg.clone());
            if newly_stressed {
                self.pending_drain_reason = Some(msg);
                if now_ms > 0 {
                    self.last_eval_ms = self.last_eval_ms.max(now_ms);
                }
            }
        } else {
            self.macro_stress_reason = None;
        }
    }

    /// Gate for FRESH opening `pair_*` BUY entries only.
    /// Callers MUST exempt exits, merges, `is_hedge_taker_rescue`, and
    /// `is_naked_leg_requote`.
    pub fn blocks_fresh_entry(&mut self, asset: &str, now_ms: i64) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if now_ms > self.last_eval_ms {
            self.recompute_global(now_ms, None);
        }
        if let Some(ref macro_reason) = self.macro_stress_reason {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "hedge_regime_macro_stress: {macro_reason} — pausing fresh pair openings"
            ));
        }
        // Fail-closed: if the live spot feed was active and has gone silent past
        // `SPOT_STALE_BLOCK_MS`, refuse fresh pair openings until data resumes.
        if self.last_spot_ms > 0 && now_ms.saturating_sub(self.last_spot_ms) > SPOT_STALE_BLOCK_MS {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            let age_s = now_ms.saturating_sub(self.last_spot_ms) / 1_000;
            return Some(format!(
                "hedge_regime_spot_stale: 现货源静默 {age_s}s (> {}s)，暂停新开对冲",
                SPOT_STALE_BLOCK_MS / 1_000
            ));
        }
        if self.state == HedgeMarketRegime::TrendShock {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            let cd = self.cooldown_remaining_sec(now_ms);
            return Some(format!(
                "hedge_regime_trend_shock: {} (cooldown {}s)",
                self.reason, cd
            ));
        }
        let key = asset.trim().to_ascii_uppercase();
        if self.is_asset_book_shocked_at(&key, now_ms) {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "hedge_regime_asset_book_shock: {key} 盘口瞬时剧烈波动冷却中，暂缓开仓"
            ));
        }
        if let Some(m) = self.metrics.get(&key)
            && m.trending
        {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "hedge_regime_asset_trend: {key} 单币趋势突破 (6s {:+.1}bps, 30s {:+.1}bps ER {:.2}, 60s {:+.1}bps ER {:.2}, 180s {:+.1}bps ER {:.2} vol {:.1}bps, 300s vol {:.1}bps)",
                m.ret_6s_bps,
                m.ret_30s_bps,
                m.er_30s,
                m.ret_60s_bps,
                m.er_60s,
                m.ret_180s_bps,
                m.er_180s,
                m.vol_180s_bps,
                m.vol_300s_bps
            ));
        }
        // Pre-emptive 2-coin sync protection in Transition: block syncing coins
        // (and block globally if BTC is one of the syncing coins) before a 3rd
        // coin turns it into a full TrendShock.
        if self.state == HedgeMarketRegime::Transition && self.sync_count >= 2 {
            let asset_syncing = self.metrics.get(&key).is_some_and(|m| m.sync_dir != 0);
            let btc_syncing = self.metrics.get("BTC").is_some_and(|m| m.sync_dir != 0);
            if asset_syncing || btc_syncing {
                self.blocked_entries = self.blocked_entries.saturating_add(1);
                return Some(format!(
                    "hedge_regime_sync_transition: {} 个币种同向联动（{}），暂缓新开 {key}",
                    self.sync_count, self.sync_direction
                ));
            }
        }
        None
    }

    /// Gate for FRESH opening non-hedge single-leg `*_maker` BUY entries.
    /// Blocks all single-leg Maker opening BUYs during 3-coin `TrendShock`
    /// resonance or single-asset instant book shock, and blocks contrarian/fade
    /// Makers during a single-asset trend breakout. Callers MUST exempt exits.
    pub fn blocks_single_leg_maker_entry(
        &mut self,
        asset: &str,
        strategy: &str,
        now_ms: i64,
    ) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if now_ms > self.last_eval_ms {
            self.recompute_global(now_ms, None);
        }
        if self.state == HedgeMarketRegime::TrendShock {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            let cd = self.cooldown_remaining_sec(now_ms);
            return Some(format!(
                "maker_trend_shock: {} (cooldown {}s)",
                self.reason, cd
            ));
        }
        let key = asset.trim().to_ascii_uppercase();
        if self.is_asset_book_shocked_at(&key, now_ms) {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "maker_asset_book_shock: {key} 盘口瞬时剧烈波动冷却中，暂缓单腿 Maker 开仓"
            ));
        }
        if crate::spot_panic::SpotPanicGuard::is_contrarian_fade_strategy(strategy)
            && self.metrics.get(&key).is_some_and(|m| m.trending)
        {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "maker_contrarian_asset_trend: {key} 单币趋势突破中，禁止逆势 Maker `{strategy}` 接飞刀"
            ));
        }
        None
    }

    /// Mathematical positive-expectancy gate for FRESH opening `pair_*` BUY legs:
    /// 1. Refuses skewed opening legs priced `> 0.50` (which blow up into `> 1.50`
    ///    rescue pairs when spot reverses).
    /// 2. When `require_ask_discount` is enabled and both sides of the condition
    ///    have live fresh asks, admits fresh pair attempts ONLY when simultaneous
    ///    `live_ask + opp_ask <= 0.995` (true book-level pair discount) — refusing
    ///    speculative negative-EV passive strangle shorting when `ask_up + ask_dn >= 1.00`.
    ///
    /// Callers MUST exempt gap-fill completions (`is_naked_leg_requote`),
    /// taker rescues (`is_hedge_taker_rescue`), merges, and exits.
    pub fn blocks_fresh_pair_ev(
        &mut self,
        asset: &str,
        leg_price: Decimal,
        live_ask: Option<Decimal>,
        opp_ask: Option<Decimal>,
        require_ask_discount: bool,
    ) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let ask_sum = match (live_ask, opp_ask) {
            (Some(a1), Some(a2)) if a1 > Decimal::ZERO && a2 > Decimal::ZERO => Some(a1 + a2),
            _ => None,
        };
        // True simultaneous dual-ask book arbitrage (`ask_up + ask_dn <= 0.995`):
        // strictly positive-EV regardless of asymmetric leg prices (e.g. 0.55 + 0.42).
        if ask_sum.is_some_and(|sum| sum <= HEDGE_PAIR_TRUE_ASK_DISCOUNT_CAP) {
            return None;
        }
        if leg_price > HEDGE_PAIR_MAX_FRESH_LEG_PX {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "hedge_pair_skewed_leg: {asset} fresh pair opening leg {leg_price} > {HEDGE_PAIR_MAX_FRESH_LEG_PX} (skewed adverse-selection risk)"
            ));
        }
        if require_ask_discount
            && let (Some(a1), Some(a2), Some(sum)) = (live_ask, opp_ask, ask_sum)
            && sum > HEDGE_PAIR_TRUE_ASK_DISCOUNT_CAP
        {
            self.blocked_entries = self.blocked_entries.saturating_add(1);
            return Some(format!(
                "hedge_pair_negative_ev: {asset} simultaneous ask sum {sum:.3} ({a1}+{a2}) > {HEDGE_PAIR_TRUE_ASK_DISCOUNT_CAP} — refusing negative-EV speculative passive strangle"
            ));
        }
        None
    }

    pub fn cooldown_remaining_sec(&self, now_ms: i64) -> i64 {
        if self.state != HedgeMarketRegime::TrendShock || now_ms <= 0 {
            return 0;
        }
        self.cooldown_until_ms.saturating_sub(now_ms).max(0) / 1_000
    }

    pub fn status_view(&self, now_ms: i64) -> HedgeRegimeView {
        let ref_ms = if now_ms > 0 {
            now_ms
        } else {
            self.last_eval_ms
        };
        let global_blocked = self.enabled && self.state == HedgeMarketRegime::TrendShock;
        let assets = self
            .metrics
            .iter()
            .map(|(asset, m)| HedgeAssetRegimeView {
                asset: asset.clone(),
                ret30s_bps: round1(m.ret_30s_bps),
                ret60s_bps: round1(m.ret_60s_bps),
                er30s: round2(m.er_30s),
                er60s: round2(m.er_60s),
                trending: m.trending,
                caution: m.caution,
                blocked: global_blocked
                    || (self.enabled
                        && (m.trending || self.is_asset_book_shocked_at(asset, ref_ms))),
            })
            .collect();
        HedgeRegimeView {
            enabled: self.enabled,
            state: self.state.as_str().to_string(),
            reason: self.reason.clone(),
            cooldown_remaining_sec: self.cooldown_remaining_sec(ref_ms),
            sync_direction: self.sync_direction.to_string(),
            sync_count: self.sync_count,
            tracked_assets: self.metrics.len(),
            blocked_entries: self.blocked_entries,
            cancelled_resting: self.cancelled_resting,
            assets,
        }
    }

    fn recompute_global(&mut self, now_ms: i64, stress_trigger: Option<(String, i64, bool)>) {
        self.last_eval_ms = now_ms;
        self.asset_book_shock_until_ms.retain(|_, u| now_ms < *u);
        let mut sync_up = 0usize;
        let mut sync_down = 0usize;
        let mut fast_sync_up = 0usize;
        let mut fast_sync_down = 0usize;
        let mut any_trending = false;
        let mut any_caution = false;
        let mut trending_names: Vec<String> = Vec::new();

        for (asset, m) in &self.metrics {
            if m.sync_dir > 0 {
                sync_up += 1;
            } else if m.sync_dir < 0 {
                sync_down += 1;
            }
            if m.fast_sync_dir > 0 {
                fast_sync_up += 1;
            } else if m.fast_sync_dir < 0 {
                fast_sync_down += 1;
            }
            if m.trending {
                any_trending = true;
                trending_names.push(asset.clone());
            }
            if m.caution {
                any_caution = true;
            }
        }
        let any_book_shock = !self.asset_book_shock_until_ms.is_empty();

        if sync_up > sync_down && sync_up > 0 {
            self.sync_direction = "up";
            self.sync_count = sync_up;
        } else if sync_down > sync_up && sync_down > 0 {
            self.sync_direction = "down";
            self.sync_count = sync_down;
        } else if sync_up > 0 {
            self.sync_direction = "neutral";
            self.sync_count = sync_up;
        } else {
            self.sync_direction = "neutral";
            self.sync_count = 0;
        }

        let mut shock_trigger: Option<(String, i64, bool)> = stress_trigger;
        let full_cd_ms = self.cooldown_sec * 1_000;

        let fast_sync_count = fast_sync_up.max(fast_sync_down);
        if shock_trigger.is_none() && fast_sync_count >= FAST_SYNC_SHOCK_MIN_ASSETS {
            let dir_cn = if fast_sync_up >= fast_sync_down {
                "同向急拉"
            } else {
                "同向急砸"
            };
            shock_trigger = Some((
                format!(
                    "极速跨币共振：{fast_sync_count} 个币种 6s 内{dir_cn} (>={FAST_SYNC_6S_BPS:.0}bps)，立即暂停新开对冲"
                ),
                full_cd_ms,
                true,
            ));
        }

        if shock_trigger.is_none() && self.sync_count >= SYNC_SHOCK_MIN_ASSETS {
            let dir_cn = if self.sync_direction == "up" {
                "同向上冲"
            } else {
                "同向下杀"
            };
            shock_trigger = Some((
                format!(
                    "跨币种共振：{} 个主流币 30s–60s {dir_cn}，暂停新开对冲",
                    self.sync_count
                ),
                full_cd_ms,
                true,
            ));
        }

        if shock_trigger.is_none()
            && let Some(btc) = self.metrics.get("BTC")
        {
            let btc_6s_impulse = btc.ret_6s_bps.abs() >= BTC_6S_BPS_LEAD
                && (btc.er_6s == 0.0 || btc.er_6s >= FAST_6S_ER_MIN);
            let btc_lead = btc_6s_impulse
                || (btc.ret_30s_bps.abs() >= BTC_30S_BPS_LEAD && btc.er_30s >= BTC_30S_ER_LEAD)
                || (btc.ret_60s_bps.abs() >= BTC_60S_BPS_LEAD && btc.er_60s >= BTC_60S_ER_LEAD)
                || btc.ret_30s_bps.abs() >= ASSET_30S_BPS_IMPULSE;
            if btc_lead {
                shock_trigger = Some((
                    format!(
                        "BTC 领涨/领跌突破 (6s {:+.1}bps, 30s {:+.1}bps ER {:.2}, 60s {:+.1}bps ER {:.2})",
                        btc.ret_6s_bps, btc.ret_30s_bps, btc.er_30s, btc.ret_60s_bps, btc.er_60s
                    ),
                    full_cd_ms,
                    true,
                ));
            }
        }

        let prev = self.state;
        let (next_state, next_reason) =
            if let Some((reason, cd_ms, is_market_shock)) = shock_trigger {
                self.cooldown_until_ms = self.cooldown_until_ms.max(now_ms.saturating_add(cd_ms));
                if is_market_shock {
                    self.market_shock_until_ms =
                        self.market_shock_until_ms.max(now_ms.saturating_add(cd_ms));
                }
                self.transition_until_ms = self.transition_until_ms.max(
                    self.cooldown_until_ms
                        .saturating_add(MIN_TRANSITION_DWELL_MS),
                );
                (HedgeMarketRegime::TrendShock, reason)
            } else if prev == HedgeMarketRegime::TrendShock && now_ms < self.cooldown_until_ms {
                (HedgeMarketRegime::TrendShock, self.reason.clone())
            } else if self.sync_count >= 2 {
                self.transition_until_ms = self
                    .transition_until_ms
                    .max(now_ms.saturating_add(MIN_TRANSITION_DWELL_MS));
                let dir_cn = if self.sync_direction == "up" {
                    "偏多"
                } else if self.sync_direction == "down" {
                    "偏空"
                } else {
                    "分化"
                };
                (
                    HedgeMarketRegime::Transition,
                    format!("趋势预警：{} 个币种{dir_cn}联动，保持警惕", self.sync_count),
                )
            } else if any_trending {
                self.transition_until_ms = self
                    .transition_until_ms
                    .max(now_ms.saturating_add(MIN_TRANSITION_DWELL_MS));
                (
                    HedgeMarketRegime::Transition,
                    format!(
                        "单币趋势过滤：{} 出现单边突破（仅暂停对应币种开仓）",
                        trending_names.join("/")
                    ),
                )
            } else if any_book_shock {
                let names: Vec<String> = self.asset_book_shock_until_ms.keys().cloned().collect();
                (
                    HedgeMarketRegime::Transition,
                    format!(
                        "单币盘口跳变过滤：{} 盘口瞬时波动（仅暂停对应币种开仓）",
                        names.join("/")
                    ),
                )
            } else if any_caution {
                self.transition_until_ms = self
                    .transition_until_ms
                    .max(now_ms.saturating_add(MIN_TRANSITION_DWELL_MS));
                (
                    HedgeMarketRegime::Transition,
                    "短时斜率抬升，观察是否演化为趋势突破".to_string(),
                )
            } else if matches!(
                prev,
                HedgeMarketRegime::TrendShock | HedgeMarketRegime::Transition
            ) && now_ms < self.transition_until_ms
            {
                (
                    HedgeMarketRegime::Transition,
                    "趋势冷却确认中，平稳后恢复震荡区间".to_string(),
                )
            } else {
                (
                    HedgeMarketRegime::Chop,
                    "震荡区间，允许双腿挂单".to_string(),
                )
            };

        self.state = next_state;
        self.reason = next_reason.clone();

        if next_state != prev {
            if next_state == HedgeMarketRegime::TrendShock && self.enabled {
                self.pending_drain_reason = Some(next_reason.clone());
            }
            self.transitions.push(HedgeRegimeTransition {
                from: prev,
                to: next_state,
                reason: next_reason,
                at_ms: now_ms,
            });
        }
    }
}

fn compute_asset_metrics(ring: &VecDeque<(i64, f64)>, now_ms: i64) -> AssetWindowMetrics {
    if ring.len() < 2 {
        return AssetWindowMetrics::default();
    }
    let (ret_6s_bps, er_6s) = window_ret_and_er(ring, now_ms, FAST_WINDOW_MS, 2);
    let (ret_30s_bps, er_30s) = window_ret_and_er(ring, now_ms, SHORT_WINDOW_MS, 3);
    let (ret_60s_bps, er_60s) = window_ret_and_er(ring, now_ms, MEDIUM_WINDOW_MS, 3);
    let vol_60s_bps = window_range_bps(ring, now_ms, MEDIUM_WINDOW_MS, 3);
    let (ret_180s_bps, er_180s) = window_ret_and_er(ring, now_ms, SLOW_WINDOW_MS, 10);
    let vol_180s_bps = window_range_bps(ring, now_ms, SLOW_WINDOW_MS, 10);
    let vol_300s_bps = window_range_bps(ring, now_ms, MACRO_WINDOW_MS, 15);

    let er_6s_ok = er_6s == 0.0 || er_6s >= FAST_6S_ER_MIN;
    // Slow-bleed 3m/5m trend/volatility requires recent 60s activity so an old
    // cooled impulse followed by >60s of flat chop recovers cleanly to Chop.
    let recent_60s_active = vol_60s_bps >= 4.0 || ret_60s_bps.abs() >= 3.0;
    let slow_bleed = recent_60s_active
        && ((ret_180s_bps.abs() >= ASSET_180S_BPS_TREND && er_180s >= ASSET_180S_ER_TREND)
            || vol_180s_bps >= ASSET_180S_VOL_RANGE_BPS
            || vol_300s_bps >= ASSET_300S_VOL_RANGE_BPS);
    let trending = (ret_6s_bps.abs() >= ASSET_6S_BPS_IMPULSE && er_6s_ok)
        || (ret_30s_bps.abs() >= ASSET_30S_BPS_TREND && er_30s >= ASSET_30S_ER_TREND)
        || (ret_60s_bps.abs() >= ASSET_60S_BPS_TREND && er_60s >= ASSET_60S_ER_TREND)
        || ret_30s_bps.abs() >= ASSET_30S_BPS_IMPULSE
        || slow_bleed;

    let caution = !trending
        && ((ret_30s_bps.abs() >= ASSET_30S_BPS_CAUTION && er_30s >= ASSET_30S_ER_CAUTION)
            || (ret_60s_bps.abs() >= ASSET_60S_BPS_CAUTION && er_60s >= ASSET_60S_ER_CAUTION));

    let sync_dir = if ret_30s_bps >= SYNC_30S_BPS || ret_60s_bps >= SYNC_60S_BPS {
        1
    } else if ret_30s_bps <= -SYNC_30S_BPS || ret_60s_bps <= -SYNC_60S_BPS {
        -1
    } else {
        0
    };

    let fast_sync_dir = if ret_6s_bps >= FAST_SYNC_6S_BPS && er_6s_ok {
        1
    } else if ret_6s_bps <= -FAST_SYNC_6S_BPS && er_6s_ok {
        -1
    } else {
        0
    };

    AssetWindowMetrics {
        ret_6s_bps,
        er_6s,
        ret_30s_bps,
        ret_60s_bps,
        er_30s,
        er_60s,
        ret_180s_bps,
        er_180s,
        vol_180s_bps,
        vol_300s_bps,
        trending,
        caution,
        sync_dir,
        fast_sync_dir,
    }
}

fn window_range_bps(
    ring: &VecDeque<(i64, f64)>,
    now_ms: i64,
    window_ms: i64,
    min_samples: usize,
) -> f64 {
    let cutoff = now_ms.saturating_sub(window_ms);
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    let mut count = 0usize;
    for &(ts, px) in ring {
        if ts >= cutoff && px > 0.0 {
            lo = lo.min(px);
            hi = hi.max(px);
            count += 1;
        }
    }
    if count >= min_samples && lo > 0.0 && hi >= lo {
        ((hi - lo) / lo) * 10_000.0
    } else {
        0.0
    }
}

fn window_ret_and_er(
    ring: &VecDeque<(i64, f64)>,
    now_ms: i64,
    window_ms: i64,
    min_samples: usize,
) -> (f64, f64) {
    let Some(&(_, latest)) = ring.back() else {
        return (0.0, 0.0);
    };
    let cutoff = now_ms.saturating_sub(window_ms);
    let mut start_idx: Option<usize> = None;
    for (idx, &(ts, _)) in ring.iter().enumerate() {
        if ts >= cutoff {
            start_idx = Some(idx);
            break;
        }
    }
    let Some(i0) = start_idx else {
        return (0.0, 0.0);
    };
    let count = ring.len().saturating_sub(i0);
    if count < min_samples.max(2) {
        return (0.0, 0.0);
    }
    let first = ring[i0].1;
    if first <= 0.0 {
        return (0.0, 0.0);
    }
    let net = latest - first;
    let ret_bps = (net / first) * 10_000.0;
    let mut path = 0.0;
    for i in (i0 + 1)..ring.len() {
        path += (ring[i].1 - ring[i - 1].1).abs();
    }
    let er = if path > 1e-12 {
        (net.abs() / path).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (ret_bps, er)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn choppy_oscillation_stays_in_chop_and_allows_entries() {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        // Oscillate BTC around 60000 +/- 0.05% every 2 seconds (low ER, small net)
        for i in 0..20 {
            let px = if i % 2 == 0 { dec!(60000) } else { dec!(60030) };
            guard.on_spot("BTC", px, t0 + i * 2_000);
        }
        assert_eq!(guard.state(), HedgeMarketRegime::Chop);
        assert!(guard.blocks_fresh_entry("BTC", t0 + 40_000).is_none());
        assert!(guard.blocks_fresh_entry("ETH", t0 + 40_000).is_none());
    }

    #[test]
    fn btc_monotonic_breakout_triggers_global_trend_shock_and_cooldown() {
        let mut guard = HedgeRegimeGuard::new(true, 60);
        let t0 = 1_700_000_000_000i64;
        // Monotonic +0.25% move over 20s (high ER ~ 1.0, ret_30s ~ +25bps)
        for i in 0..11 {
            let px = dec!(60000) + Decimal::from(i * 15);
            guard.on_spot("BTC", px, t0 + i * 2_000);
        }
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        assert!(guard.take_due_drain().is_some());
        // Blocks not only BTC but also ETH/SOL/XRP due to BTC macro-beta lead
        assert!(guard.blocks_fresh_entry("BTC", t0 + 21_000).is_some());
        assert!(guard.blocks_fresh_entry("ETH", t0 + 21_000).is_some());

        // Still blocked during cooldown even if price goes flat
        for i in 1..15 {
            guard.on_spot("BTC", dec!(60150), t0 + 20_000 + i * 2_000);
        }
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        assert!(guard.blocks_fresh_entry("ETH", t0 + 50_000).is_some());

        // Recovers to Chop after cooldown expires and 60s window is calm
        let t_calm = t0 + 160_000;
        guard.on_spot("BTC", dec!(60150), t_calm);
        guard.tick(t_calm);
        assert_eq!(guard.state(), HedgeMarketRegime::Chop);
        assert!(guard.blocks_fresh_entry("ETH", t_calm).is_none());
    }

    #[test]
    fn cross_asset_three_coin_sync_triggers_trend_shock() {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        // 3 alts (ETH, SOL, XRP) each drop ~12 bps in 20s (below single-asset 18bps
        // threshold, but 3-coin cross-asset sync >= 3 triggers global TrendShock!)
        for i in 0..11 {
            let ts = t0 + i * 2_000;
            let f = Decimal::from(i);
            guard.on_spot("ETH", dec!(3000) - f * dec!(0.38), ts);
            guard.on_spot("SOL", dec!(150) - f * dec!(0.019), ts);
            guard.on_spot("XRP", dec!(2.000) - f * dec!(0.00026), ts);
        }
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        let view = guard.status_view(t0 + 20_000);
        assert_eq!(view.state, "trend_shock");
        assert_eq!(view.sync_direction, "down");
        assert!(view.sync_count >= 3);
        assert!(guard.blocks_fresh_entry("BTC", t0 + 21_000).is_some());
    }

    #[test]
    fn single_alt_breakout_blocks_only_that_asset() {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        // BTC & ETH are flat, only XRP rips +22bps monotonically
        for i in 0..11 {
            let ts = t0 + i * 2_000;
            guard.on_spot("BTC", dec!(60000), ts);
            guard.on_spot("ETH", dec!(3000), ts);
            guard.on_spot("XRP", dec!(2.000) + Decimal::from(i) * dec!(0.00045), ts);
        }
        assert_eq!(guard.state(), HedgeMarketRegime::Transition);
        assert!(guard.blocks_fresh_entry("XRP", t0 + 21_000).is_some());
        assert!(guard.blocks_fresh_entry("BTC", t0 + 21_000).is_none());
        assert!(guard.blocks_fresh_entry("ETH", t0 + 21_000).is_none());
    }

    #[test]
    fn unpaired_stress_escalates_to_trend_shock_and_disabled_gate_passes_all() {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        guard.on_unpaired_stress(1, 1, t0);
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        assert!(guard.blocks_fresh_entry("BTC", t0 + 1_000).is_some());

        guard.set_config(false, 90);
        assert!(guard.blocks_fresh_entry("BTC", t0 + 2_000).is_none());
    }

    #[test]
    fn fast_6s_spot_impulse_and_two_coin_sync_trigger_immediately() {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        // Small 6s chop wiggle (+7bps) stays in Chop instead of starving maker fills.
        guard.on_spot("ETH", dec!(3000), t0);
        guard.on_spot("XRP", dec!(2.000), t0);
        guard.on_spot("ETH", dec!(3002.1), t0 + 2_000);
        guard.on_spot("XRP", dec!(2.0014), t0 + 2_000);
        assert_eq!(guard.state(), HedgeMarketRegime::Chop);

        // 2-coin 6s sync >= 10bps (ETH +11bps, XRP +11bps in 3s) -> global TrendShock.
        guard.on_spot("ETH", dec!(3003.3), t0 + 3_000);
        guard.on_spot("XRP", dec!(2.0022), t0 + 3_000);
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        assert!(guard.is_regime_stressed("ETH"));
        assert!(guard.blocks_fresh_entry("SOL", t0 + 3_500).is_some());

        // BTC 6s lead >= 12bps triggers global TrendShock immediately.
        let mut btc_guard = HedgeRegimeGuard::new(true, 90);
        btc_guard.on_spot("BTC", dec!(60000), t0);
        btc_guard.on_spot("BTC", dec!(60078), t0 + 4_000);
        assert_eq!(btc_guard.state(), HedgeMarketRegime::TrendShock);
        assert!(btc_guard.blocks_fresh_entry("ETH", t0 + 4_500).is_some());
    }

    #[test]
    fn book_mid_jump_in_5s_isolates_single_asset_and_escalates_on_two_assets() {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        // Extreme wing prices outside [0.18, 0.82] are ignored.
        guard.on_book_mid("ETH", "tok_wing", dec!(0.05), t0);
        guard.on_book_mid("ETH", "tok_wing", dec!(0.15), t0 + 2_000);
        assert_eq!(guard.state(), HedgeMarketRegime::Chop);

        // Single-asset active band mid jump >= 0.18 isolates ETH (Transition) without
        // blocking unrelated XRP, and queues a per-asset drain for ETH.
        guard.on_book_mid("ETH", "eth_down", dec!(0.48), t0);
        guard.on_book_mid("ETH", "eth_down", dec!(0.28), t0 + 2_000);
        assert_eq!(guard.state(), HedgeMarketRegime::Transition);
        assert!(guard.is_regime_stressed("ETH"));
        assert!(guard.blocks_fresh_entry("ETH", t0 + 2_500).is_some());
        assert!(guard.blocks_fresh_entry("XRP", t0 + 2_500).is_none());
        let asset_drains = guard.take_due_asset_drains();
        assert_eq!(asset_drains.len(), 1);
        assert_eq!(asset_drains[0].0, "ETH");

        // Second asset jumping >= 0.18 within the same window escalates to global TrendShock.
        guard.on_book_mid("SOL", "sol_down", dec!(0.50), t0);
        guard.on_book_mid("SOL", "sol_down", dec!(0.30), t0 + 2_500);
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        assert!(guard.blocks_fresh_entry("XRP", t0 + 3_000).is_some());
    }

    #[test]
    fn unpaired_stress_does_not_self_trigger_early_rescue_and_directional_stress_filters_favorable_moves()
     {
        let mut guard = HedgeRegimeGuard::new(true, 90);
        let t0 = 1_700_000_000_000i64;
        // Unpaired stress pauses fresh entries (TrendShock) but MUST NOT arm early rescue.
        guard.on_unpaired_stress(2, 1, t0);
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);
        assert!(guard.blocks_fresh_entry("ETH", t0 + 1_000).is_some());
        assert!(!guard.is_asset_adversely_stressed("ETH", true, t0 + 1_000));
        assert!(!guard.is_asset_adversely_stressed("ETH", false, t0 + 1_000));

        // Real BTC upward breakout (+13bps in 4s): adversely stresses DOWN legs, NOT UP legs.
        guard.on_spot("BTC", dec!(60000), t0 + 2_000);
        guard.on_spot("BTC", dec!(60078), t0 + 6_000);
        assert!(guard.is_asset_adversely_stressed("ETH", false, t0 + 6_500));
        assert!(!guard.is_asset_adversely_stressed("ETH", true, t0 + 6_500));
    }

    #[test]
    fn stepped_hysteresis_and_stale_spot_fail_closed() {
        let mut guard = HedgeRegimeGuard::new(true, 30);
        let t0 = 1_700_000_000_000i64;
        guard.on_spot("BTC", dec!(60000), t0);
        guard.on_spot("BTC", dec!(60078), t0 + 3_000);
        assert_eq!(guard.state(), HedgeMarketRegime::TrendShock);

        // Keep spot flat past 30s cooldown: must step down to Transition first (15s dwell).
        for step in 1..=18 {
            let ts = t0 + 3_000 + step * 2_000;
            guard.on_spot("BTC", dec!(60078), ts);
        }
        // At t0 + 39s (6s after 30s cooldown ended, inside 15s transition dwell): Transition!
        assert_eq!(guard.state(), HedgeMarketRegime::Transition);

        // Stale spot > 30s silence blocks fresh entries fail-closed.
        let t_stale = t0 + 39_000 + 35_000;
        let err = guard
            .blocks_fresh_entry("ETH", t_stale)
            .expect("stale spot must block fresh entries");
        assert!(err.contains("hedge_regime_spot_stale"), "got: {err}");
    }

    #[test]
    fn slow_bleed_180s_macro_stress_and_pair_ev_gate_block_negative_ev_entries() {
        let mut guard = HedgeRegimeGuard::new(true, 60);
        let t0 = 1_700_000_000_000i64;

        // 1. Slow-bleed 180s trend (+30 bps stretched over 160s: stays below 30s/60s impulse
        //    thresholds, yet is caught by 180s slow-bleed trend + realized range!).
        for i in 0..=160 {
            let px = dec!(60000) + Decimal::from(i) * dec!(1.15); // +184 USD = +30.7 bps over 160s
            guard.on_spot("SOL", px, t0 + i * 1_000);
        }
        let err_bleed = guard
            .blocks_fresh_entry("SOL", t0 + 160_000)
            .expect("180s slow-bleed must block fresh SOL pair entry");
        assert!(
            err_bleed.contains("hedge_regime_asset_trend"),
            "got: {err_bleed}"
        );

        // 2. Macro SpotPanicGuard coupling: Elevated continues quoting; Panic / Unsure blocks
        //    fresh pair entries and queues a fresh-resting-bid drain; Normal clears it.
        let mut guard2 = HedgeRegimeGuard::new(true, 60);
        guard2.on_macro_stress(SpotPanicLevel::Elevated, "1h_vol_elevated", t0);
        assert!(guard2.take_due_drain().is_none());
        assert!(guard2.blocks_fresh_entry("ETH", t0 + 500).is_none());
        guard2.on_macro_stress(SpotPanicLevel::Panic, "1m_crash", t0 + 800);
        assert!(guard2.take_due_drain().is_some());
        let err_macro = guard2
            .blocks_fresh_entry("ETH", t0 + 1_000)
            .expect("macro Panic stress must block fresh pair entries");
        assert!(
            err_macro.contains("hedge_regime_macro_stress"),
            "got: {err_macro}"
        );
        guard2.on_macro_stress(SpotPanicLevel::Normal, "", t0 + 2_000);
        assert!(guard2.blocks_fresh_entry("ETH", t0 + 2_000).is_none());

        // 3. Mathematical Pair-EV Gate: blocks extreme wing >0.80 opening legs without
        //    true arb and speculative Taker ask_up + ask_dn >= 1.00 entries, while admitting
        //    normal symmetric Maker legs (e.g. 0.42 / 0.55 on a 1.01 ask-sum book) and
        //    true <= 0.995 simultaneous book discounts!
        let err_skew = guard2
            .blocks_fresh_pair_ev("XRP", dec!(0.84), Some(dec!(0.85)), Some(dec!(0.16)), false)
            .expect("extreme >0.80 opening leg without true arb must be rejected");
        assert!(
            err_skew.contains("hedge_pair_skewed_leg"),
            "got: {err_skew}"
        );

        assert!(
            guard2
                .blocks_fresh_pair_ev("ETH", dec!(0.55), Some(dec!(0.56)), Some(dec!(0.45)), false)
                .is_none(),
            "normal Maker pair leg 0.55 on 1.01 ask-sum book must be admitted"
        );

        let err_neg_ev = guard2
            .blocks_fresh_pair_ev("XRP", dec!(0.48), Some(dec!(0.50)), Some(dec!(0.51)), true)
            .expect("Taker ask sum 1.01 > 0.995 must be rejected as negative-EV");
        assert!(
            err_neg_ev.contains("hedge_pair_negative_ev"),
            "got: {err_neg_ev}"
        );

        assert!(
            guard2
                .blocks_fresh_pair_ev("XRP", dec!(0.48), Some(dec!(0.49)), Some(dec!(0.49)), true)
                .is_none(),
            "true simultaneous ask discount 0.98 <= 0.995 must be admitted"
        );
        assert!(
            guard2
                .blocks_fresh_pair_ev("BTC", dec!(0.82), Some(dec!(0.83)), Some(dec!(0.16)), true)
                .is_none(),
            "asymmetric true simultaneous ask discount 0.99 <= 0.995 must be admitted"
        );
    }

    #[test]
    fn high_frequency_spot_and_book_streams_bucket_without_freezing() {
        let mut guard = HedgeRegimeGuard::new(true, 60);
        let t0 = 1_700_000_000_000i64;

        // 20 Hz (50ms) BTC spot rising +15 bps over 6s must bucket and detect trend shock.
        for step in 0..=120 {
            let px = dec!(60000) + Decimal::from(step) * dec!(0.75); // +90 USD = +15 bps
            guard.on_spot("BTC", px, t0 + step * 50);
        }
        let err_spot = guard
            .blocks_fresh_entry("BTC", t0 + 6_000)
            .expect("20Hz spot trend must not freeze sample buckets");
        assert!(
            err_spot.contains("hedge_regime_trend_shock")
                || err_spot.contains("hedge_regime_asset_trend"),
            "got: {err_spot}"
        );

        // Fresh guard: 10 Hz (100ms) book-mid jump of 0.24 over 2s must detect book shock.
        let mut book_guard = HedgeRegimeGuard::new(true, 60);
        book_guard.on_spot("ETH", dec!(3000), t0);
        for step in 0..=20 {
            let mid = dec!(0.45) + Decimal::from(step) * dec!(0.012); // 0.45 -> 0.69
            book_guard.on_book_mid("ETH", "tok-eth-hf", mid, t0 + step * 100);
        }
        let err_book = book_guard
            .blocks_fresh_entry("ETH", t0 + 2_500)
            .expect("10Hz book-mid shock must not freeze book_mids ring");
        assert!(
            err_book.contains("hedge_regime_asset_book_shock"),
            "got: {err_book}"
        );
    }
}
