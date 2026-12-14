//! Microstructure Market Pattern Recognition for Smart Routing.
//!
//! Operates as an orthogonal second-layer classifier underneath macro
//! `SpotPanicLevel` (`Normal` / `Elevated` only; `Panic` and `Unsure` keep
//! their fail-closed macro safety invariants untouched). Uses only the
//! in-memory 1s spot rings, round anchors, and bid-depth tracker already
//! maintained by `SpotPanicGuard` (zero extra feeds, zero hot-path allocations).

use super::{BID_DRAIN_WINDOW_MS, SpotPanicGuard, SpotPanicLevel, WINDOW_1M_MS, WINDOW_3M_MS};

const WINDOW_SQUEEZE_FAST_MS: i64 = 45_000;
const PATTERN_DWELL_MS: i64 = 30_000;
const MIN_ER_SAMPLES: usize = 4;

/// Microstructure price-action & liquidity pattern detected in real time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarketPattern {
    #[default]
    Balanced,
    Trending,
    ChopWhipsaw,
    VolSqueeze,
    Divergence,
    ThinBookStress,
}

impl MarketPattern {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Trending => "trending",
            Self::ChopWhipsaw => "chop_whipsaw",
            Self::VolSqueeze => "vol_squeeze",
            Self::Divergence => "divergence",
            Self::ThinBookStress => "thin_book_stress",
        }
    }

    /// Defensive patterns preempt dwell hysteresis immediately so protective
    /// routing reacts to washouts or localized depth vacuums without delay.
    pub fn is_defensive(self) -> bool {
        matches!(self, Self::ChopWhipsaw | Self::ThinBookStress)
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketPatternMetrics {
    pub efficiency_ratio: f64,
    pub whipsaw_flips: u32,
    pub vol_45s_bps: f64,
    pub vol_180s_bps: f64,
    pub vol_compression: f64,
    pub cross_asset_dispersion_bps: f64,
    pub consensus_aligned: usize,
    pub consensus_tracked: usize,
    pub drained_tokens: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketPatternSnapshot {
    pub pattern: String,
    pub confidence_pct: u8,
    pub reason: String,
    pub hold_remaining_secs: i64,
    pub metrics: MarketPatternMetrics,
}

#[derive(Debug, Clone, Default)]
pub(super) struct PatternState {
    pub(super) active: MarketPattern,
    pub(super) confidence_pct: u8,
    pub(super) reason: String,
    pub(super) hold_until_ms: i64,
    pub(super) changed: bool,
}

impl PatternState {
    pub(super) fn new() -> Self {
        Self {
            active: MarketPattern::Balanced,
            confidence_pct: 80,
            reason: "balanced_default".to_string(),
            hold_until_ms: 0,
            changed: false,
        }
    }
}

impl SpotPanicGuard {
    /// Current hysteresis-stabilized microstructure pattern.
    pub fn market_pattern(&self) -> MarketPattern {
        if !self.cfg.enabled
            || matches!(self.level(), SpotPanicLevel::Panic | SpotPanicLevel::Unsure)
        {
            return MarketPattern::Balanced;
        }
        self.pattern_state.active
    }

    /// Edge-triggered flag indicating the active `MarketPattern` changed on
    /// the last `tick()`, allowing `Core::tick` to rebalance immediately.
    pub fn take_pattern_changed(&mut self) -> bool {
        let changed = self.pattern_state.changed;
        self.pattern_state.changed = false;
        changed
    }

    /// Computes live microstructure metrics and returns the current pattern snapshot
    /// for IPC / WebUI observability.
    pub fn market_pattern_snapshot(&self, now_ms: i64) -> MarketPatternSnapshot {
        let metrics = self.compute_pattern_metrics(now_ms);
        let level = self.level();
        if !self.cfg.enabled {
            return MarketPatternSnapshot {
                pattern: MarketPattern::Balanced.as_str().to_string(),
                confidence_pct: 100,
                reason: "guard_disabled".to_string(),
                hold_remaining_secs: 0,
                metrics,
            };
        }
        if matches!(level, SpotPanicLevel::Panic | SpotPanicLevel::Unsure) {
            return MarketPatternSnapshot {
                pattern: MarketPattern::Balanced.as_str().to_string(),
                confidence_pct: self.confidence_index(now_ms),
                reason: format!("macro_regime_override({})", level.as_str()),
                hold_remaining_secs: 0,
                metrics,
            };
        }
        let hold_rem = if self.pattern_state.hold_until_ms > now_ms {
            (self.pattern_state.hold_until_ms - now_ms + 999) / 1_000
        } else {
            0
        };
        MarketPatternSnapshot {
            pattern: self.pattern_state.active.as_str().to_string(),
            confidence_pct: self.pattern_state.confidence_pct,
            reason: self.pattern_state.reason.clone(),
            hold_remaining_secs: hold_rem,
            metrics,
        }
    }

    /// Advances the microstructure pattern state machine with 30s dwell
    /// hysteresis (defensive patterns preempt immediately).
    pub(super) fn refresh_market_pattern(&mut self, now_ms: i64) {
        if !self.cfg.enabled || now_ms <= 0 {
            return;
        }
        if matches!(self.level(), SpotPanicLevel::Panic | SpotPanicLevel::Unsure) {
            self.pattern_state.active = MarketPattern::Balanced;
            self.pattern_state.hold_until_ms = 0;
            return;
        }
        let metrics = self.compute_pattern_metrics(now_ms);
        let (candidate, conf, reason) = self.classify_raw_pattern(&metrics);
        let prev = self.pattern_state.active;
        if candidate == prev {
            self.pattern_state.confidence_pct = conf;
            self.pattern_state.reason = reason;
            return;
        }
        let can_switch = now_ms >= self.pattern_state.hold_until_ms
            || (candidate.is_defensive() && !prev.is_defensive());
        if can_switch {
            self.pattern_state.active = candidate;
            self.pattern_state.confidence_pct = conf;
            self.pattern_state.reason = reason;
            self.pattern_state.hold_until_ms = now_ms.saturating_add(PATTERN_DWELL_MS);
            self.pattern_state.changed = true;
        }
    }

    /// Filters a `Normal` or `Elevated` regime pool according to the active
    /// microstructure pattern. Always keeps `pair_*` merge collectors intact.
    pub(super) fn filter_pool_by_pattern(&self, pool: Vec<&'static str>) -> Vec<&'static str> {
        // ponytail: fixed pattern->strategy allow/suppress table; move to config only if live tuning demands it.
        match self.market_pattern() {
            MarketPattern::Balanced => pool,
            MarketPattern::Trending => pool
                .into_iter()
                .filter(|&s| {
                    !matches!(
                        s,
                        "reversion_fade_5m_maker"
                            | "flush_bounce_5m_maker"
                            | "squeeze_fade_5m_maker"
                            | "consensus_fade_5m_maker"
                    )
                })
                .collect(),
            MarketPattern::ChopWhipsaw => pool
                .into_iter()
                .filter(|&s| {
                    s.starts_with("pair_")
                        || matches!(
                            s,
                            "reversion_fade_5m_maker"
                                | "flush_bounce_5m_maker"
                                | "mid_snapback_5m_maker"
                                | "squeeze_fade_5m_maker"
                                | "consensus_fade_5m_maker"
                                | "obi_pressure_5m_maker"
                        )
                })
                .collect(),
            MarketPattern::VolSqueeze => pool
                .into_iter()
                .filter(|&s| {
                    s.starts_with("pair_")
                        || matches!(
                            s,
                            "vol_squeeze_5m_maker"
                                | "squeeze_fade_5m_maker"
                                | "mid_snapback_5m_maker"
                                | "obi_pressure_5m_maker"
                        )
                })
                .collect(),
            MarketPattern::Divergence => pool
                .into_iter()
                .filter(|&s| {
                    !matches!(
                        s,
                        "elevated_agree_5m_maker" | "late_drift_5m_maker" | "strike_drift_5m_maker"
                    )
                })
                .collect(),
            MarketPattern::ThinBookStress => pool
                .into_iter()
                .filter(|&s| {
                    s.starts_with("pair_")
                        || matches!(
                            s,
                            "thin_book_anchor_5m_maker"
                                | "flush_bounce_5m_maker"
                                | "obi_pressure_5m_maker"
                        )
                })
                .collect(),
        }
    }

    fn compute_pattern_metrics(&self, now_ms: i64) -> MarketPatternMetrics {
        let efficiency_ratio = self.anchor_efficiency_ratio_60s(now_ms);
        let whipsaw_flips = self.max_round_whipsaw_flips(now_ms);
        let vol_45s_bps = self.cross_asset_range_bps(WINDOW_SQUEEZE_FAST_MS, now_ms);
        let vol_180s_bps = self.cross_asset_range_bps(WINDOW_3M_MS, now_ms);
        let vol_compression = if vol_180s_bps >= 8.0 {
            (vol_45s_bps / vol_180s_bps).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let cross_asset_dispersion_bps = self.cross_asset_dispersion_60s_bps(now_ms);
        let (up_aligned, tracked) = self.cross_asset_consensus(true, 0, 300, now_ms);
        let (dn_aligned, _) = self.cross_asset_consensus(false, 0, 300, now_ms);
        let consensus_aligned = up_aligned.max(dn_aligned);
        let drained_tokens = self.recent_drained_token_count(now_ms);

        MarketPatternMetrics {
            efficiency_ratio: round3(efficiency_ratio),
            whipsaw_flips,
            vol_45s_bps: round2(vol_45s_bps),
            vol_180s_bps: round2(vol_180s_bps),
            vol_compression: round3(vol_compression),
            cross_asset_dispersion_bps: round2(cross_asset_dispersion_bps),
            consensus_aligned,
            consensus_tracked: tracked,
            drained_tokens,
        }
    }

    fn classify_raw_pattern(&self, m: &MarketPatternMetrics) -> (MarketPattern, u8, String) {
        if m.drained_tokens >= 1 && m.drained_tokens < self.cfg.drain_tokens_trigger {
            let conf = 75u8.saturating_add((m.drained_tokens as u8).saturating_mul(8).min(20));
            return (
                MarketPattern::ThinBookStress,
                conf,
                format!(
                    "thin_book_stress: {} token(s) drained (< {} panic threshold)",
                    m.drained_tokens, self.cfg.drain_tokens_trigger
                ),
            );
        }
        if m.whipsaw_flips >= 2 && m.efficiency_ratio < 0.30 {
            let conf = 70u8.saturating_add((m.whipsaw_flips.min(5) as u8).saturating_mul(5));
            return (
                MarketPattern::ChopWhipsaw,
                conf,
                format!(
                    "chop_whipsaw: {} round-open flips, ER={:.2}",
                    m.whipsaw_flips, m.efficiency_ratio
                ),
            );
        }
        if m.consensus_tracked >= 2
            && m.cross_asset_dispersion_bps >= 18.0
            && m.consensus_aligned.saturating_mul(2) <= m.consensus_tracked
        {
            let bonus = ((m.cross_asset_dispersion_bps - 18.0).max(0.0) as u8).min(25);
            return (
                MarketPattern::Divergence,
                68u8.saturating_add(bonus),
                format!(
                    "divergence: dispersion={:.1}bps, consensus={}/{}",
                    m.cross_asset_dispersion_bps, m.consensus_aligned, m.consensus_tracked
                ),
            );
        }
        if m.vol_180s_bps >= 8.0 && m.vol_45s_bps <= 6.0 && m.vol_compression <= 0.35 {
            let bonus = (((0.35 - m.vol_compression).max(0.0) * 70.0) as u8).min(22);
            return (
                MarketPattern::VolSqueeze,
                70u8.saturating_add(bonus),
                format!(
                    "vol_squeeze: vol45={:.1}bps / vol180={:.1}bps (ratio {:.2})",
                    m.vol_45s_bps, m.vol_180s_bps, m.vol_compression
                ),
            );
        }
        let consensus_ok = if m.consensus_tracked >= 3 {
            m.consensus_aligned >= 3
        } else if m.consensus_tracked > 0 {
            m.consensus_aligned == m.consensus_tracked && m.vol_180s_bps >= 8.0
        } else {
            m.vol_180s_bps >= 8.0
        };
        if m.efficiency_ratio >= 0.55 && consensus_ok {
            let bonus = (((m.efficiency_ratio - 0.55).max(0.0) * 70.0) as u8).min(30);
            return (
                MarketPattern::Trending,
                65u8.saturating_add(bonus),
                format!(
                    "trending: ER={:.2}, consensus={}/{}",
                    m.efficiency_ratio, m.consensus_aligned, m.consensus_tracked
                ),
            );
        }
        (
            MarketPattern::Balanced,
            80,
            format!(
                "balanced: ER={:.2}, flips={}, vol45={:.1}bps",
                m.efficiency_ratio, m.whipsaw_flips, m.vol_45s_bps
            ),
        )
    }

    fn anchor_efficiency_ratio_60s(&self, now_ms: i64) -> f64 {
        let anchor_key = self.cfg.anchor_asset.trim().to_ascii_uppercase();
        let ring = self
            .asset_micro_samples
            .get(&anchor_key)
            .filter(|r| r.len() >= MIN_ER_SAMPLES)
            .or_else(|| {
                self.asset_micro_samples
                    .values()
                    .max_by_key(|r| r.len())
                    .filter(|r| r.len() >= MIN_ER_SAMPLES)
            });
        let Some(ring) = ring else {
            return 0.0;
        };
        let cutoff = now_ms.saturating_sub(WINDOW_1M_MS);
        let mut first_px: Option<f64> = None;
        let mut prev_px: Option<f64> = None;
        let mut last_px: Option<f64> = None;
        let mut path = 0.0f64;
        let mut count = 0usize;
        for &(ts, px) in ring {
            if ts >= cutoff && px > 0.0 {
                if first_px.is_none() {
                    first_px = Some(px);
                }
                if let Some(p) = prev_px {
                    path += (px - p).abs();
                }
                prev_px = Some(px);
                last_px = Some(px);
                count += 1;
            }
        }
        if count < MIN_ER_SAMPLES || path <= 1e-9 {
            return 0.0;
        }
        let (Some(a), Some(b)) = (first_px, last_px) else {
            return 0.0;
        };
        ((b - a).abs() / path).clamp(0.0, 1.0)
    }

    fn max_round_whipsaw_flips(&self, now_ms: i64) -> u32 {
        let slot_idx = now_ms / 300_000;
        self.round_spot_anchors
            .iter()
            .filter(|((_, dur, slot), _)| *dur == 300 && *slot == slot_idx)
            .map(|(_, a)| a.flips)
            .max()
            .unwrap_or(0)
    }

    fn cross_asset_range_bps(&self, window_ms: i64, now_ms: i64) -> f64 {
        let cutoff = now_ms.saturating_sub(window_ms);
        let mut max_range = 0.0f64;
        for ring in self.asset_micro_samples.values() {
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
            if count >= 2 && lo > 0.0 && hi >= lo {
                let r = ((hi - lo) / lo) * 10_000.0;
                if r > max_range {
                    max_range = r;
                }
            }
        }
        max_range
    }

    fn cross_asset_dispersion_60s_bps(&self, now_ms: i64) -> f64 {
        let mut min_ret = f64::INFINITY;
        let mut max_ret = f64::NEG_INFINITY;
        let mut count = 0usize;
        for asset in self.asset_micro_samples.keys() {
            if let Some(r) = self.spot_return_bps(asset, WINDOW_1M_MS, now_ms) {
                min_ret = min_ret.min(r);
                max_ret = max_ret.max(r);
                count += 1;
            }
        }
        if count >= 2 && max_ret >= min_ret {
            max_ret - min_ret
        } else {
            0.0
        }
    }

    fn recent_drained_token_count(&self, now_ms: i64) -> usize {
        self.bid_depths
            .iter()
            .filter(|(tok, st)| {
                !self.is_token_expiring_soon(tok, now_ms)
                    && now_ms.saturating_sub(st.first_seen_at_ms) >= super::BID_DRAIN_OPEN_WARMUP_MS
                    && st
                        .drained_at_ms
                        .is_some_and(|t| now_ms.saturating_sub(t) <= BID_DRAIN_WINDOW_MS)
            })
            .count()
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
