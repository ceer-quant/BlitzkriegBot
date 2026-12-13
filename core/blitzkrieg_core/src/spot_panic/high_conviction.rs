//! High-Conviction Routing Gate & Instantaneous Liquidity-Cliff Route Sleep.
//!
//! Enforces strict positive-expectancy selectivity under non-colocated RTT
//! (~200ms) where chasing marginal or thin-book signals is negative-EV:
//! 1. **High-Conviction Gate** (when enabled): admits directional entries only
//!    when resting L2 bid notional depth exceeds `min_l2_bid_depth_usd`, short-
//!    window underlying spot volatility stays calm (`<= max_short_spot_move_bps`),
//!    and model/verified predicted win probability strictly exceeds `min_predicted_win_prob`
//!    (default `0.90`).
//! 2. **Liquidity-Cliff 10s Route Sleep**: tracks rolling 3-second top-3 bid
//!    depth per active non-expiring token. If >= `50%` of resting depth vanishes
//!    instantaneously from a liquid baseline (`>= 50` shares), puts full-network
//!    opening routing into a 10-second fail-closed sleep and signals resting
//!    opening BUY drain. Closing/exit SELL orders are never blocked.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::HashMap;

pub const DEFAULT_MIN_L2_BID_DEPTH_USD: Decimal = dec!(25);
pub const DEFAULT_MAX_SHORT_SPOT_MOVE_BPS: Decimal = dec!(25);
pub const DEFAULT_MIN_PREDICTED_WIN_PROB: Decimal = dec!(0.90);
pub const DEFAULT_LIQUIDITY_CLIFF_DROP_PCT: Decimal = dec!(50);
pub const DEFAULT_LIQUIDITY_CLIFF_WINDOW_MS: i64 = 3_000;
pub const DEFAULT_LIQUIDITY_CLIFF_MIN_BASELINE_SHARES: Decimal = dec!(50);
/// Post-cliff remaining depth ceiling (shares): a routine MM quote refresh that
/// still leaves hundreds or thousands of shares resting on top-3 bids is NOT a
/// liquidity vacuum and must not sleep the entire routing network.
pub const DEFAULT_LIQUIDITY_CLIFF_MAX_POST_SHARES: Decimal = dec!(150);
pub const DEFAULT_LIQUIDITY_CLIFF_SLEEP_MS: i64 = 10_000;
const MAX_CLIFF_TRACKED_TOKENS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighConvictionConfig {
    /// Strict directional High-Conviction Gate (thick L2 + calm spot + >90% win prob).
    pub enabled: bool,
    /// Minimum resting L2 bid notional (USD) required on the target token book.
    pub min_l2_bid_depth_usd: Decimal,
    /// Maximum allowed 5-second underlying spot move (bps) before refusing directional chase.
    pub max_short_spot_move_bps: Decimal,
    /// Strict lower bound for predicted win probability (`win_prob > min_predicted_win_prob`).
    pub min_predicted_win_prob: Decimal,
    /// Enables automatic 10-second full-network route sleep on sudden >=50% depth cliff.
    pub liquidity_cliff_sleep_enabled: bool,
    /// Percentage drop in top-3 bid depth within `liquidity_cliff_window_ms` triggering sleep.
    pub liquidity_cliff_drop_pct: Decimal,
    /// Rolling peak lookback window (ms) for instantaneous liquidity cliff detection.
    pub liquidity_cliff_window_ms: i64,
    /// Minimum peak top-3 bid share baseline required before cliff detection fires.
    pub liquidity_cliff_min_baseline_shares: Decimal,
    /// Maximum post-cliff top-3 bid shares allowed to classify a withdrawal as an
    /// actual liquidity vacuum (`0` disables the post-cliff thinness check).
    pub liquidity_cliff_max_post_shares: Decimal,
    /// Full-network route sleep duration (ms) upon liquidity cliff detection.
    pub liquidity_cliff_sleep_ms: i64,
}

impl Default for HighConvictionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_l2_bid_depth_usd: DEFAULT_MIN_L2_BID_DEPTH_USD,
            max_short_spot_move_bps: DEFAULT_MAX_SHORT_SPOT_MOVE_BPS,
            min_predicted_win_prob: DEFAULT_MIN_PREDICTED_WIN_PROB,
            // Single-token 50% top-3 bid drops happen routinely on normal MM quote
            // refreshes when High-Conviction strict mode is off; market-wide
            // liquidity vacuums are handled by SpotPanicGuard's multi-token
            // `bid_depth_vacuum` detector. Strict High-Conviction mode enables this.
            liquidity_cliff_sleep_enabled: false,
            liquidity_cliff_drop_pct: DEFAULT_LIQUIDITY_CLIFF_DROP_PCT,
            liquidity_cliff_window_ms: DEFAULT_LIQUIDITY_CLIFF_WINDOW_MS,
            liquidity_cliff_min_baseline_shares: DEFAULT_LIQUIDITY_CLIFF_MIN_BASELINE_SHARES,
            liquidity_cliff_max_post_shares: DEFAULT_LIQUIDITY_CLIFF_MAX_POST_SHARES,
            liquidity_cliff_sleep_ms: DEFAULT_LIQUIDITY_CLIFF_SLEEP_MS,
        }
    }
}

impl HighConvictionConfig {
    /// Strict production "High-Conviction" profile: requires thick L2 depth,
    /// calm 5s spot, >90% predicted win probability, and 10s liquidity-cliff sleep.
    pub fn strict() -> Self {
        Self {
            enabled: true,
            liquidity_cliff_sleep_enabled: true,
            ..Self::default()
        }
    }

    /// Parse High-Conviction Gate and Liquidity-Cliff Sleep knobs from env / `.env`.
    ///
    /// Supported keys:
    /// - `BK_HIGH_CONVICTION_ENABLED` (`1`/`true`/`on`/`yes` to enable; default `false`)
    /// - `BK_HIGH_CONVICTION_MIN_L2_DEPTH_USD` (positive USD notional, default `25`)
    /// - `BK_HIGH_CONVICTION_MAX_5S_SPOT_BPS` (positive bps ceiling, default `25`)
    /// - `BK_HIGH_CONVICTION_MIN_WIN_PROB` (probability in `(0, 1)`, default `0.90`)
    /// - `BK_LIQUIDITY_CLIFF_SLEEP_ENABLED` (bool, default `true`)
    /// - `BK_LIQUIDITY_CLIFF_DROP_PCT` (percentage in `(0, 100)`, default `50`)
    /// - `BK_LIQUIDITY_CLIFF_SLEEP_SECS` (positive seconds, default `10`)
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut cfg = Self::default();
        if let Some(raw) = lookup("BK_HIGH_CONVICTION_ENABLED") {
            let v = raw.trim().to_ascii_lowercase();
            cfg.enabled = matches!(v.as_str(), "1" | "true" | "on" | "yes");
        }
        if let Some(v) = lookup("BK_HIGH_CONVICTION_MIN_L2_DEPTH_USD")
            .and_then(|s| s.trim().parse::<Decimal>().ok())
            .filter(|d| *d > Decimal::ZERO)
        {
            cfg.min_l2_bid_depth_usd = v;
        }
        if let Some(v) = lookup("BK_HIGH_CONVICTION_MAX_5S_SPOT_BPS")
            .and_then(|s| s.trim().parse::<Decimal>().ok())
            .filter(|d| *d > Decimal::ZERO)
        {
            cfg.max_short_spot_move_bps = v;
        }
        if let Some(v) = lookup("BK_HIGH_CONVICTION_MIN_WIN_PROB")
            .and_then(|s| s.trim().parse::<Decimal>().ok())
            .filter(|d| *d > Decimal::ZERO && *d < Decimal::ONE)
        {
            cfg.min_predicted_win_prob = v;
        }
        if let Some(raw) = lookup("BK_LIQUIDITY_CLIFF_SLEEP_ENABLED") {
            let v = raw.trim().to_ascii_lowercase();
            cfg.liquidity_cliff_sleep_enabled = !matches!(v.as_str(), "0" | "false" | "off" | "no");
        }
        if let Some(v) = lookup("BK_LIQUIDITY_CLIFF_DROP_PCT")
            .and_then(|s| s.trim().parse::<Decimal>().ok())
            .filter(|d| *d > Decimal::ZERO && *d < dec!(100))
        {
            cfg.liquidity_cliff_drop_pct = v;
        }
        if let Some(secs) = lookup("BK_LIQUIDITY_CLIFF_SLEEP_SECS")
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|&s| s > 0)
        {
            cfg.liquidity_cliff_sleep_ms = secs.saturating_mul(1_000);
        }
        cfg
    }
}

#[derive(Debug, Clone)]
struct CliffTokenState {
    peak_depth: Decimal,
    peak_at_ms: i64,
    last_at_ms: i64,
}

/// Instantaneous liquidity-cliff detector & 10-second global route sleep latch.
#[derive(Debug, Clone, Default)]
pub struct LiquidityCliffGuard {
    tokens: HashMap<String, CliffTokenState>,
    sleep_until_ms: i64,
    last_reason: String,
    trigger_count: u64,
}

impl LiquidityCliffGuard {
    /// Feed a token's current top-3 bid share depth. Returns `Some(reason)` when
    /// an instantaneous `>= drop_pct` withdrawal trips the 10-second route sleep.
    pub fn on_depth(
        &mut self,
        cfg: &HighConvictionConfig,
        token_id: &str,
        top3_bid_shares: Decimal,
        now_ms: i64,
        exempt: bool,
    ) -> Option<String> {
        if !cfg.liquidity_cliff_sleep_enabled || now_ms <= 0 || token_id.is_empty() {
            return None;
        }
        if exempt {
            return None;
        }
        if !self.tokens.contains_key(token_id)
            && self.tokens.len() >= MAX_CLIFF_TRACKED_TOKENS
            && let Some(oldest) = self
                .tokens
                .iter()
                .min_by_key(|(_, st)| st.last_at_ms)
                .map(|(k, _)| k.clone())
        {
            self.tokens.remove(&oldest);
        }
        let window_ms = cfg.liquidity_cliff_window_ms.max(500);
        let st = self
            .tokens
            .entry(token_id.to_string())
            .or_insert(CliffTokenState {
                peak_depth: top3_bid_shares,
                peak_at_ms: now_ms,
                last_at_ms: now_ms,
            });
        if now_ms.saturating_sub(st.peak_at_ms) > window_ms || top3_bid_shares >= st.peak_depth {
            st.peak_depth = top3_bid_shares;
            st.peak_at_ms = now_ms;
            st.last_at_ms = now_ms;
            return None;
        }
        st.last_at_ms = now_ms;

        let baseline = st.peak_depth;
        if baseline < cfg.liquidity_cliff_min_baseline_shares || baseline <= Decimal::ZERO {
            return None;
        }
        let drop_pct = ((baseline - top3_bid_shares) / baseline) * dec!(100);
        let post_book_actually_thin = cfg.liquidity_cliff_max_post_shares <= Decimal::ZERO
            || top3_bid_shares <= cfg.liquidity_cliff_max_post_shares;
        if drop_pct >= cfg.liquidity_cliff_drop_pct && post_book_actually_thin {
            let sleep_ms = cfg.liquidity_cliff_sleep_ms.max(1_000);
            let until = now_ms.saturating_add(sleep_ms);
            self.sleep_until_ms = self.sleep_until_ms.max(until);
            self.trigger_count = self.trigger_count.saturating_add(1);
            // Reset peak to post-cliff depth so the same cliff does not re-extend
            // indefinitely on subsequent quiet ticks.
            st.peak_depth = top3_bid_shares;
            st.peak_at_ms = now_ms;
            let reason = format!(
                "liquidity_cliff_route_sleep: token `{token_id}` lost {drop_pct:.1}% top-3 bid depth ({baseline:.1} -> {top3_bid_shares:.1} shares within {}ms) — sleeping all routes for {}s",
                window_ms,
                sleep_ms / 1_000
            );
            self.last_reason = reason.clone();
            return Some(reason);
        }
        None
    }

    /// Returns `Some(reason)` while full-network route sleep is active.
    pub fn sleeping_reason(&self, now_ms: i64) -> Option<String> {
        if now_ms < self.sleep_until_ms {
            let rem_ms = self.sleep_until_ms.saturating_sub(now_ms);
            Some(format!(
                "liquidity_cliff_route_sleep: {} ({rem_ms}ms remaining)",
                self.last_reason
            ))
        } else {
            None
        }
    }

    pub fn trigger_count(&self) -> u64 {
        self.trigger_count
    }
}

#[derive(Debug, Clone)]
pub struct HighConvictionInput<'a> {
    pub strategy: &'a str,
    pub l2_bid_depth_usd: Decimal,
    pub spot_move_5s_bps: Decimal,
    pub predicted_win_prob: Option<Decimal>,
    pub liquidity_cliff_reason: Option<String>,
    /// Delta-neutral pair/merge and passive market-making strategies are exempt
    /// from the directional >90% win-probability check, though never from the
    /// global liquidity-cliff route sleep.
    pub is_exempt_delta_neutral: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HighConvictionVerdict {
    Allow,
    Reject(String),
}

impl HighConvictionVerdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }

    pub fn reject_reason(&self) -> Option<&str> {
        match self {
            Self::Allow => None,
            Self::Reject(r) => Some(r.as_str()),
        }
    }
}

/// Evaluate the High-Conviction Gate in strict fail-closed priority.
pub fn evaluate_high_conviction(
    cfg: &HighConvictionConfig,
    input: &HighConvictionInput<'_>,
) -> HighConvictionVerdict {
    if let Some(ref reason) = input.liquidity_cliff_reason {
        return HighConvictionVerdict::Reject(reason.clone());
    }
    if !cfg.enabled || input.is_exempt_delta_neutral {
        return HighConvictionVerdict::Allow;
    }
    if input.l2_bid_depth_usd < cfg.min_l2_bid_depth_usd {
        return HighConvictionVerdict::Reject(format!(
            "high_conviction_thin_l2_book: bid depth ${:.2} < min ${:.2} (strategy `{}`)",
            input.l2_bid_depth_usd, cfg.min_l2_bid_depth_usd, input.strategy
        ));
    }
    if input.spot_move_5s_bps > cfg.max_short_spot_move_bps {
        return HighConvictionVerdict::Reject(format!(
            "high_conviction_spot_turbulence: 5s spot move {:.1} bps > max {:.1} bps (strategy `{}`)",
            input.spot_move_5s_bps, cfg.max_short_spot_move_bps, input.strategy
        ));
    }
    match input.predicted_win_prob {
        None => HighConvictionVerdict::Reject(format!(
            "high_conviction_missing_win_prob: no calibrated win probability available (strategy `{}`)",
            input.strategy
        )),
        Some(prob) if prob <= cfg.min_predicted_win_prob => HighConvictionVerdict::Reject(format!(
            "high_conviction_win_prob_below_floor: predicted win_prob {:.4} <= {:.4} (strategy `{}`)",
            prob, cfg.min_predicted_win_prob, input.strategy
        )),
        Some(_) => HighConvictionVerdict::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquidity_cliff_50pct_withdrawal_triggers_10s_sleep_and_recovers() {
        let cfg = HighConvictionConfig::strict();
        let mut guard = LiquidityCliffGuard::default();
        let t0 = 1_700_000_000_000i64;
        assert!(
            guard
                .on_depth(&cfg, "tok-a", dec!(120), t0, false)
                .is_none()
        );
        // 40% withdrawal (120 -> 72) does NOT trip the 50% cliff.
        assert!(
            guard
                .on_depth(&cfg, "tok-a", dec!(72), t0 + 1_000, false)
                .is_none()
        );
        assert!(guard.sleeping_reason(t0 + 1_000).is_none());

        // Instant >= 50% withdrawal (120 -> 55 = 54.2% drop within 3s) trips 10s route sleep.
        let reason = guard.on_depth(&cfg, "tok-a", dec!(55), t0 + 1_500, false);
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.starts_with("liquidity_cliff_route_sleep"))
        );
        assert_eq!(guard.trigger_count(), 1);
        assert!(guard.sleeping_reason(t0 + 11_499).is_some());
        // Exactly 10s later, route sleep automatically clears.
        assert!(guard.sleeping_reason(t0 + 11_500).is_none());
    }

    #[test]
    fn high_conviction_gate_requires_thick_l2_calm_spot_and_over_90pct_win_prob() {
        let cfg = HighConvictionConfig::strict();
        // Passes when L2 >= $25, 5s spot move <= 25 bps, and predicted win prob > 90%.
        assert!(
            evaluate_high_conviction(
                &cfg,
                &HighConvictionInput {
                    strategy: "late_drift_5m_maker",
                    l2_bid_depth_usd: dec!(80),
                    spot_move_5s_bps: dec!(10),
                    predicted_win_prob: Some(dec!(0.93)),
                    liquidity_cliff_reason: None,
                    is_exempt_delta_neutral: false,
                }
            )
            .is_allowed()
        );
        // Rejects borderline 88% win probability.
        assert!(
            evaluate_high_conviction(
                &cfg,
                &HighConvictionInput {
                    strategy: "late_drift_5m_maker",
                    l2_bid_depth_usd: dec!(80),
                    spot_move_5s_bps: dec!(10),
                    predicted_win_prob: Some(dec!(0.88)),
                    liquidity_cliff_reason: None,
                    is_exempt_delta_neutral: false,
                }
            )
            .reject_reason()
            .is_some_and(|r| r.contains("win_prob_below_floor"))
        );
        // Rejects thin L2 book ($12 < $25).
        assert!(
            evaluate_high_conviction(
                &cfg,
                &HighConvictionInput {
                    strategy: "late_drift_5m_maker",
                    l2_bid_depth_usd: dec!(12),
                    spot_move_5s_bps: dec!(10),
                    predicted_win_prob: Some(dec!(0.95)),
                    liquidity_cliff_reason: None,
                    is_exempt_delta_neutral: false,
                }
            )
            .reject_reason()
            .is_some_and(|r| r.contains("thin_l2_book"))
        );
        // Rejects violent 5s spot turbulence (40 bps > 25 bps).
        assert!(
            evaluate_high_conviction(
                &cfg,
                &HighConvictionInput {
                    strategy: "late_drift_5m_maker",
                    l2_bid_depth_usd: dec!(80),
                    spot_move_5s_bps: dec!(40),
                    predicted_win_prob: Some(dec!(0.95)),
                    liquidity_cliff_reason: None,
                    is_exempt_delta_neutral: false,
                }
            )
            .reject_reason()
            .is_some_and(|r| r.contains("spot_turbulence"))
        );
        // Delta-neutral pair strategy is exempt from directional 90% win-prob floor,
        // but STILL halted by a liquidity cliff sleep.
        assert!(
            evaluate_high_conviction(
                &cfg,
                &HighConvictionInput {
                    strategy: "pair_passive_5m_maker",
                    l2_bid_depth_usd: dec!(10),
                    spot_move_5s_bps: dec!(50),
                    predicted_win_prob: None,
                    liquidity_cliff_reason: None,
                    is_exempt_delta_neutral: true,
                }
            )
            .is_allowed()
        );
        assert!(
            !evaluate_high_conviction(
                &cfg,
                &HighConvictionInput {
                    strategy: "pair_passive_5m_maker",
                    l2_bid_depth_usd: dec!(100),
                    spot_move_5s_bps: dec!(0),
                    predicted_win_prob: Some(dec!(0.99)),
                    liquidity_cliff_reason: Some("liquidity_cliff_route_sleep: 55%".into()),
                    is_exempt_delta_neutral: true,
                }
            )
            .is_allowed()
        );
    }

    #[test]
    fn high_conviction_from_env_lookup_parses_all_knobs() {
        let cfg = HighConvictionConfig::from_env_lookup(|k| match k {
            "BK_HIGH_CONVICTION_ENABLED" => Some("true".into()),
            "BK_HIGH_CONVICTION_MIN_L2_DEPTH_USD" => Some("45".into()),
            "BK_HIGH_CONVICTION_MAX_5S_SPOT_BPS" => Some("18".into()),
            "BK_HIGH_CONVICTION_MIN_WIN_PROB" => Some("0.92".into()),
            "BK_LIQUIDITY_CLIFF_SLEEP_ENABLED" => Some("true".into()),
            "BK_LIQUIDITY_CLIFF_DROP_PCT" => Some("40".into()),
            "BK_LIQUIDITY_CLIFF_SLEEP_SECS" => Some("15".into()),
            _ => None,
        });
        assert!(cfg.enabled);
        assert_eq!(cfg.min_l2_bid_depth_usd, dec!(45));
        assert_eq!(cfg.max_short_spot_move_bps, dec!(18));
        assert_eq!(cfg.min_predicted_win_prob, dec!(0.92));
        assert!(cfg.liquidity_cliff_sleep_enabled);
        assert_eq!(cfg.liquidity_cliff_drop_pct, dec!(40));
        assert_eq!(cfg.liquidity_cliff_sleep_ms, 15_000);
    }

    #[test]
    fn liquidity_cliff_ignores_routine_deep_book_mm_refresh() {
        let cfg = HighConvictionConfig::strict();
        let mut guard = LiquidityCliffGuard::default();
        let t0 = 1_700_000_000_000i64;
        assert!(
            guard
                .on_depth(&cfg, "tok-deep", dec!(12877), t0, false)
                .is_none()
        );
        // Routine 52% quote refresh leaving 6,211 shares on top-3 bids is NOT a cliff.
        assert!(
            guard
                .on_depth(&cfg, "tok-deep", dec!(6211), t0 + 1_000, false)
                .is_none()
        );
        assert!(guard.sleeping_reason(t0 + 1_000).is_none());
        assert_eq!(guard.trigger_count(), 0);
    }
}
