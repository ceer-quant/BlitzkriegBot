//! Multi-Modal Capital & Risk Bulkhead Isolation (25% Directional / 25% MarketMaking / 35% Arbitrage / 15% Hedge Reserve).
//!
//! Enforces physical capital and drawdown containment across strategy categories
//! inside a single account (#784):
//! - **Directional** (default 25%): directional/conviction strategies
//! - **MarketMaking** (default 25%): passive two-sided market makers (`passive_market_maker`, `slow_mm*`)
//! - **Arbitrage** (default 35%): delta-neutral pair/merge/cross-venue arbitrage
//! - **Hedge Insurance Reserve** (default 15%): ring-fenced cash reserve that
//!   opening entries and dynamic weight reallocation can never encroach upon,
//!   ensuring opposite-leg stop-loss / profit-lock Maker hedges stay funded.
//!
//! If MarketMaking suffers toxic-flow adverse selection and hits its isolated
//! drawdown cap, ONLY the MarketMaking bulkhead halts — Arbitrage's 35%
//! principal, Directional's 25% principal, and the 15% hedge reserve remain
//! strictly sealed and active.

use crate::model::{CoreError, CoreErrorCode, CoreResult};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

pub const DEFAULT_DIRECTIONAL_PCT: Decimal = dec!(0.25);
pub const DEFAULT_MARKET_MAKING_PCT: Decimal = dec!(0.25);
pub const DEFAULT_ARBITRAGE_PCT: Decimal = dec!(0.35);
pub const DEFAULT_HEDGE_RESERVE_PCT: Decimal = dec!(0.15);
pub const DEFAULT_CATEGORY_MAX_DRAWDOWN_PCT: Decimal = dec!(0.15);

fn default_hedge_reserve_pct() -> Decimal {
    DEFAULT_HEDGE_RESERVE_PCT
}

/// Capital bulkhead partition for concurrent multi-modal scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyCategory {
    Directional,
    MarketMaking,
    Arbitrage,
}

impl StrategyCategory {
    pub const ALL: [StrategyCategory; 3] = [
        StrategyCategory::Directional,
        StrategyCategory::MarketMaking,
        StrategyCategory::Arbitrage,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directional => "directional",
            Self::MarketMaking => "market_making",
            Self::Arbitrage => "arbitrage",
        }
    }

    /// Deterministically classify any strategy name into its capital bulkhead.
    pub fn classify(strategy: &str) -> Self {
        let s = strategy.trim().to_ascii_lowercase();
        if s.starts_with("pair_")
            || s.starts_with("hedge_")
            || s.contains("_arb")
            || matches!(
                s.as_str(),
                "flash_arb"
                    | "spread_arb"
                    | "cross_venue_arb"
                    | "pair_discount_arb"
                    | "single_leg_pair"
                    | "postonly_pair"
                    | "maker_pair"
            )
        {
            Self::Arbitrage
        } else if s.contains("market_maker")
            || s.starts_with("slow_mm")
            || s.contains("_mm_")
            || s.ends_with("_mm")
        {
            Self::MarketMaking
        } else {
            Self::Directional
        }
    }
}

/// Physical allocation & isolated drawdown ceiling per strategy category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkheadConfig {
    /// Default `false` (opt-in via `BK_RISK_BULKHEAD_ENABLED=true` or
    /// [`Self::multi_modal_default`]) so `pair_*` merge collectors are not starved
    /// by 25% stranded in shadow-only `MarketMaking` (#797).
    pub enabled: bool,
    pub directional_pct: Decimal,
    pub market_making_pct: Decimal,
    pub arbitrage_pct: Decimal,
    /// Ring-fenced hedge insurance reserve fraction (default `0.15` = 15% of equity)
    /// that opening orders and dynamic weight tilts can never encroach upon.
    #[serde(default = "default_hedge_reserve_pct")]
    pub hedge_reserve_pct: Decimal,
    /// Maximum realized loss allowed as a fraction of THAT category's own
    /// isolated capital pot (e.g. `0.15` = 15% of the category's pot) before
    /// that single bulkhead halts independently of sibling categories.
    pub category_max_drawdown_pct: Decimal,
}

impl Default for BulkheadConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directional_pct: DEFAULT_DIRECTIONAL_PCT,
            market_making_pct: DEFAULT_MARKET_MAKING_PCT,
            arbitrage_pct: DEFAULT_ARBITRAGE_PCT,
            hedge_reserve_pct: DEFAULT_HEDGE_RESERVE_PCT,
            category_max_drawdown_pct: DEFAULT_CATEGORY_MAX_DRAWDOWN_PCT,
        }
    }
}

impl BulkheadConfig {
    /// Canonical 4-compartment multi-modal partition (#784):
    /// Directional 25%, MarketMaking 25%, Arbitrage 35%, Hedge Reserve 15%,
    /// 15% per-category drawdown seal.
    pub fn multi_modal_default() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Parse multi-modal bulkhead posture from process env / `.env` lookup.
    ///
    /// Supported keys:
    /// - `BK_RISK_BULKHEAD_ENABLED` (`1`/`true`/`on`/`yes` to enable; default `false` #797)
    /// - `BK_RISK_BULKHEAD_DIRECTIONAL_PCT` (decimal fraction in `[0, 1]`, default `0.25`)
    /// - `BK_RISK_BULKHEAD_MARKET_MAKING_PCT` (decimal fraction in `[0, 1]`, default `0.25`)
    /// - `BK_RISK_BULKHEAD_ARBITRAGE_PCT` (decimal fraction in `[0, 1]`, default `0.35`)
    /// - `BK_RISK_BULKHEAD_HEDGE_RESERVE_PCT` (decimal fraction in `[0, 1]`, default `0.15`)
    /// - `BK_RISK_BULKHEAD_CATEGORY_MAX_DD_PCT` (decimal fraction in `(0, 1]`, default `0.15`)
    ///
    /// If custom percentages fail `validate()` (e.g., sum > 1.00), falls back to the
    /// safe 25/25/35/15% split while preserving the parsed `enabled` toggle.
    pub fn from_env_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut cfg = Self::default();
        if let Some(raw) = lookup("BK_RISK_BULKHEAD_ENABLED") {
            let v = raw.trim().to_ascii_lowercase();
            cfg.enabled = matches!(v.as_str(), "1" | "true" | "on" | "yes");
        }
        let parse_frac = |key: &str| -> Option<Decimal> {
            lookup(key)
                .and_then(|s| s.trim().parse::<Decimal>().ok())
                .filter(|d| *d >= Decimal::ZERO && *d <= Decimal::ONE)
        };
        if let Some(v) = parse_frac("BK_RISK_BULKHEAD_DIRECTIONAL_PCT") {
            cfg.directional_pct = v;
        }
        if let Some(v) = parse_frac("BK_RISK_BULKHEAD_MARKET_MAKING_PCT") {
            cfg.market_making_pct = v;
        }
        if let Some(v) = parse_frac("BK_RISK_BULKHEAD_ARBITRAGE_PCT") {
            cfg.arbitrage_pct = v;
        }
        if let Some(v) = parse_frac("BK_RISK_BULKHEAD_HEDGE_RESERVE_PCT") {
            cfg.hedge_reserve_pct = v;
        }
        if let Some(v) = parse_frac("BK_RISK_BULKHEAD_CATEGORY_MAX_DD_PCT")
            && v > Decimal::ZERO
        {
            cfg.category_max_drawdown_pct = v;
        }
        if let Err(reason) = cfg.validate() {
            tracing::warn!(
                reason = %reason,
                "invalid BK_RISK_BULKHEAD_* split — falling back to canonical 25/25/35/15% bulkhead"
            );
            let enabled = cfg.enabled;
            cfg = Self::multi_modal_default();
            cfg.enabled = enabled;
        }
        cfg
    }

    pub fn pct_for(&self, cat: StrategyCategory) -> Decimal {
        match cat {
            StrategyCategory::Directional => self.directional_pct,
            StrategyCategory::MarketMaking => self.market_making_pct,
            StrategyCategory::Arbitrage => self.arbitrage_pct,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        for (label, pct) in [
            ("directional_pct", self.directional_pct),
            ("market_making_pct", self.market_making_pct),
            ("arbitrage_pct", self.arbitrage_pct),
            ("hedge_reserve_pct", self.hedge_reserve_pct),
        ] {
            if pct < Decimal::ZERO || pct > Decimal::ONE {
                return Err(format!("{label} ({pct}) must be in [0, 1]"));
            }
        }
        let sum = self.directional_pct
            + self.market_making_pct
            + self.arbitrage_pct
            + self.hedge_reserve_pct;
        if sum > Decimal::ONE {
            return Err(format!(
                "bulkhead allocation sum ({sum}) exceeds 1.00 — categories and hedge reserve cannot overlap principal"
            ));
        }
        if self.category_max_drawdown_pct <= Decimal::ZERO
            || self.category_max_drawdown_pct > Decimal::ONE
        {
            return Err(format!(
                "category_max_drawdown_pct ({}) must be in (0, 1]",
                self.category_max_drawdown_pct
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkheadBucketStatus {
    pub category: StrategyCategory,
    pub allocation_pct: Decimal,
    pub cap_usd: Decimal,
    pub open_notional_usd: Decimal,
    pub realized_pnl_usd: Decimal,
    pub max_loss_usd: Decimal,
    pub halted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkheadSummary {
    pub account_id: String,
    pub enabled: bool,
    pub total_equity_usd: Decimal,
    #[serde(default)]
    pub hedge_reserve_pct: Decimal,
    #[serde(default)]
    pub hedge_reserve_usd: Decimal,
    pub buckets: Vec<BulkheadBucketStatus>,
}

pub const MIN_DYNAMIC_REALLOC_TRADES: u32 = 10;
pub const DYNAMIC_CATEGORY_MIN_PCT: Decimal = dec!(0.15);
pub const DYNAMIC_CATEGORY_MAX_PCT: Decimal = dec!(0.55);

/// Per-category verified trade performance feeding bounded dynamic reallocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryPerformance {
    pub category: StrategyCategory,
    pub closed_trades: u32,
    #[serde(with = "crate::decimal")]
    pub net_pnl_usd: Decimal,
    pub sharpe_proxy: f64,
}

/// Snapshot of a category's baseline vs. performance-adjusted capital weight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicWeightSnapshot {
    pub category: StrategyCategory,
    #[serde(with = "crate::decimal")]
    pub base_pct: Decimal,
    #[serde(with = "crate::decimal")]
    pub effective_pct: Decimal,
    pub closed_trades: u32,
    pub sharpe_proxy: f64,
}

/// Compute bounded performance-weighted capital allocations across the three
/// orthogonal bulkheads while strictly conserving total principal (`sum <= base_sum <= 1.00`).
///
/// Rules:
/// - Cold start (`closed_trades < MIN_DYNAMIC_REALLOC_TRADES`): multiplier = `1.00`.
/// - Warmed category: smooth Sharpe-proxy multiplier in `[0.65, 1.35]`
///   (`1.0 + 0.15 * sharpe_proxy.clamp(-2.33, 2.33)`).
/// - Every active category stays bounded within `[min(base_pct, 0.15), max(base_pct, 0.55)]`
///   and the normalized total never exceeds `base_sum` (zero leverage creep).
pub fn compute_dynamic_bulkhead_weights(
    cfg: &BulkheadConfig,
    perf: &[CategoryPerformance],
) -> Vec<DynamicWeightSnapshot> {
    // Cap active-category total at `1.0 - hedge_reserve_pct` so dynamic
    // performance tilting can never encroach on the ring-fenced hedge reserve.
    let max_active_sum = (Decimal::ONE - cfg.hedge_reserve_pct).max(Decimal::ZERO);
    let base_sum = (cfg.directional_pct + cfg.market_making_pct + cfg.arbitrage_pct)
        .min(max_active_sum)
        .max(Decimal::ZERO);
    let mut raw: Vec<(StrategyCategory, Decimal, Decimal, u32, f64)> =
        Vec::with_capacity(StrategyCategory::ALL.len());
    let mut raw_sum = Decimal::ZERO;

    for cat in StrategyCategory::ALL {
        let base_pct = cfg.pct_for(cat);
        let p = perf.iter().find(|x| x.category == cat);
        let closed_trades = p.map_or(0, |x| x.closed_trades);
        let sharpe = p
            .map(|x| {
                if x.sharpe_proxy.is_finite() {
                    x.sharpe_proxy.clamp(-3.0, 4.0)
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        let mult_f = if closed_trades < MIN_DYNAMIC_REALLOC_TRADES || base_pct <= Decimal::ZERO {
            1.0
        } else {
            (1.0 + 0.15 * sharpe).clamp(0.65, 1.35)
        };
        let mult = Decimal::try_from(mult_f).unwrap_or(Decimal::ONE);
        let floor_pct = base_pct.min(DYNAMIC_CATEGORY_MIN_PCT);
        let ceil_pct = base_pct.max(DYNAMIC_CATEGORY_MAX_PCT).min(base_sum);
        let tilted = if base_pct <= Decimal::ZERO {
            Decimal::ZERO
        } else {
            (base_pct * mult).clamp(floor_pct, ceil_pct)
        };
        raw_sum += tilted;
        raw.push((cat, base_pct, tilted, closed_trades, sharpe));
    }

    let mut out = Vec::with_capacity(raw.len());
    let mut running = Decimal::ZERO;
    for (idx, (cat, base_pct, tilted, closed_trades, sharpe)) in raw.into_iter().enumerate() {
        let eff = if raw_sum <= Decimal::ZERO || base_sum <= Decimal::ZERO {
            Decimal::ZERO
        } else if idx + 1 == StrategyCategory::ALL.len() {
            ((tilted * base_sum) / raw_sum)
                .round_dp(4)
                .min((base_sum - running).max(Decimal::ZERO))
        } else {
            ((tilted * base_sum) / raw_sum).round_dp(4)
        };
        running += eff;
        out.push(DynamicWeightSnapshot {
            category: cat,
            base_pct,
            effective_pct: eff,
            closed_trades,
            sharpe_proxy: (sharpe * 1000.0).round() / 1000.0,
        });
    }
    out
}

/// Check whether a candidate opening BUY for `strategy` stays strictly inside
/// its category's isolated capital pot and drawdown budget using the configured
/// static bulkhead percentage.
pub fn check_bulkhead_admission(
    cfg: &BulkheadConfig,
    account_id: &str,
    strategy: &str,
    order_notional: Decimal,
    category_open_notional: Decimal,
    category_realized_pnl: Decimal,
    total_account_equity: Decimal,
) -> CoreResult<()> {
    let cat = StrategyCategory::classify(strategy);
    check_bulkhead_admission_with_pct(
        cfg,
        account_id,
        strategy,
        cfg.pct_for(cat),
        order_notional,
        category_open_notional,
        category_realized_pnl,
        total_account_equity,
    )
}

/// Check whether a candidate opening BUY for `strategy` stays strictly inside
/// its category's isolated capital pot and drawdown budget using an explicit
/// (static or dynamically rebalanced) `effective_pct`.
#[allow(clippy::too_many_arguments)]
pub fn check_bulkhead_admission_with_pct(
    cfg: &BulkheadConfig,
    account_id: &str,
    strategy: &str,
    effective_pct: Decimal,
    order_notional: Decimal,
    category_open_notional: Decimal,
    category_realized_pnl: Decimal,
    total_account_equity: Decimal,
) -> CoreResult<()> {
    if !cfg.enabled || order_notional <= Decimal::ZERO {
        return Ok(());
    }
    let cat = StrategyCategory::classify(strategy);
    let pct = effective_pct.clamp(Decimal::ZERO, Decimal::ONE);
    let pot_cap = (total_account_equity.max(Decimal::ZERO) * pct).max(Decimal::ZERO);
    let max_loss = pot_cap * cfg.category_max_drawdown_pct;

    if max_loss > Decimal::ZERO && category_realized_pnl <= -max_loss {
        return Err(CoreError::new(
            CoreErrorCode::RiskRejected,
            format!(
                "bulkhead_category_drawdown_halt: account `{account_id}` category `{}` realized PnL {} breached isolated drawdown cap -{max_loss:.2} (strategy `{strategy}`; sibling categories unaffected)",
                cat.as_str(),
                category_realized_pnl
            ),
        ));
    }

    let projected = category_open_notional + order_notional;
    if projected > pot_cap {
        return Err(CoreError::new(
            CoreErrorCode::RiskRejected,
            format!(
                "bulkhead_category_cap_exceeded: account `{account_id}` category `{}` projected exposure {projected:.2} > isolated pot {pot_cap:.2} ({}% of equity {total_account_equity:.2}; strategy `{strategy}`)",
                cat.as_str(),
                (pct * dec!(100)).round_dp(0)
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_routes_strategies_into_three_orthogonal_bulkheads() {
        assert_eq!(
            StrategyCategory::classify("late_drift_5m_maker"),
            StrategyCategory::Directional
        );
        assert_eq!(
            StrategyCategory::classify("reversion_fade_5m_maker"),
            StrategyCategory::Directional
        );
        assert_eq!(
            StrategyCategory::classify("passive_market_maker"),
            StrategyCategory::MarketMaking
        );
        assert_eq!(
            StrategyCategory::classify("slow_mm_btc"),
            StrategyCategory::MarketMaking
        );
        assert_eq!(
            StrategyCategory::classify("pair_passive_5m_maker"),
            StrategyCategory::Arbitrage
        );
        assert_eq!(
            StrategyCategory::classify("cross_venue_arb"),
            StrategyCategory::Arbitrage
        );
    }

    #[test]
    fn bulkhead_isolates_toxic_mm_loss_without_contaminating_arb_or_directional() {
        let cfg = BulkheadConfig::multi_modal_default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.directional_pct, dec!(0.25));
        assert_eq!(cfg.market_making_pct, dec!(0.25));
        assert_eq!(cfg.arbitrage_pct, dec!(0.35));
        assert_eq!(cfg.hedge_reserve_pct, dec!(0.15));
        let equity = dec!(1000); // Dir=$250, MM=$250 (max loss -$37.50), Arb=$350, HedgeReserve=$150

        // MarketMaking breaches its own -$37.50 drawdown cap -> HALTED.
        let mm_err = check_bulkhead_admission(
            &cfg,
            "default",
            "passive_market_maker",
            dec!(10),
            dec!(0),
            dec!(-38),
            equity,
        )
        .unwrap_err();
        assert!(mm_err.message.contains("bulkhead_category_drawdown_halt"));

        // Arbitrage's 35% ($350) principal stays 100% open & uncontaminated.
        assert!(
            check_bulkhead_admission(
                &cfg,
                "default",
                "pair_passive_5m_maker",
                dec!(300),
                dec!(0),
                dec!(0),
                equity,
            )
            .is_ok()
        );
        // Arbitrage cannot spill past its own 35% ($350) pot into the 15% hedge reserve.
        let arb_cap_err = check_bulkhead_admission(
            &cfg,
            "default",
            "pair_passive_5m_maker",
            dec!(60),
            dec!(300),
            dec!(0),
            equity,
        )
        .unwrap_err();
        assert!(
            arb_cap_err
                .message
                .contains("bulkhead_category_cap_exceeded")
        );

        // Directional's 25% ($250) principal stays 100% open & uncontaminated.
        assert!(
            check_bulkhead_admission(
                &cfg,
                "default",
                "late_drift_5m_maker",
                dec!(200),
                dec!(0),
                dec!(0),
                equity,
            )
            .is_ok()
        );
    }

    #[test]
    fn bulkhead_from_env_lookup_defaults_opt_in_parses_custom_split_and_guards_invalid_sum() {
        // Default env lookup keeps bulkhead opt-in (#797) so pair_* is not
        // starved by 25% stranded in shadow-only MarketMaking.
        let default_env = BulkheadConfig::from_env_lookup(|_| None);
        assert!(!default_env.enabled);
        assert_eq!(default_env.directional_pct, dec!(0.25));
        assert_eq!(default_env.market_making_pct, dec!(0.25));
        assert_eq!(default_env.arbitrage_pct, dec!(0.35));
        assert_eq!(default_env.hedge_reserve_pct, dec!(0.15));
        assert!(default_env.validate().is_ok());

        // Explicit opt-in enables 4-compartment bulkhead cleanly.
        let opt_in = BulkheadConfig::from_env_lookup(|k| match k {
            "BK_RISK_BULKHEAD_ENABLED" => Some("true".into()),
            _ => None,
        });
        assert!(opt_in.enabled);

        let custom = BulkheadConfig::from_env_lookup(|k| match k {
            "BK_RISK_BULKHEAD_ENABLED" => Some("true".into()),
            "BK_RISK_BULKHEAD_DIRECTIONAL_PCT" => Some("0.20".into()),
            "BK_RISK_BULKHEAD_MARKET_MAKING_PCT" => Some("0.30".into()),
            "BK_RISK_BULKHEAD_ARBITRAGE_PCT" => Some("0.30".into()),
            "BK_RISK_BULKHEAD_HEDGE_RESERVE_PCT" => Some("0.20".into()),
            "BK_RISK_BULKHEAD_CATEGORY_MAX_DD_PCT" => Some("0.10".into()),
            _ => None,
        });
        assert!(custom.enabled);
        assert_eq!(custom.directional_pct, dec!(0.20));
        assert_eq!(custom.market_making_pct, dec!(0.30));
        assert_eq!(custom.arbitrage_pct, dec!(0.30));
        assert_eq!(custom.hedge_reserve_pct, dec!(0.20));
        assert_eq!(custom.category_max_drawdown_pct, dec!(0.10));

        // Sum > 1.00 (including hedge reserve) falls back safely to canonical 25/25/35/15% while keeping enabled=true.
        let bad = BulkheadConfig::from_env_lookup(|k| match k {
            "BK_RISK_BULKHEAD_ENABLED" => Some("1".into()),
            "BK_RISK_BULKHEAD_DIRECTIONAL_PCT" => Some("0.40".into()),
            "BK_RISK_BULKHEAD_MARKET_MAKING_PCT" => Some("0.30".into()),
            "BK_RISK_BULKHEAD_ARBITRAGE_PCT" => Some("0.25".into()),
            "BK_RISK_BULKHEAD_HEDGE_RESERVE_PCT" => Some("0.15".into()),
            _ => None,
        });
        assert!(bad.enabled);
        assert_eq!(bad.directional_pct, DEFAULT_DIRECTIONAL_PCT);
        assert_eq!(bad.market_making_pct, DEFAULT_MARKET_MAKING_PCT);
        assert_eq!(bad.arbitrage_pct, DEFAULT_ARBITRAGE_PCT);
        assert_eq!(bad.hedge_reserve_pct, DEFAULT_HEDGE_RESERVE_PCT);
        assert!(bad.validate().is_ok());
    }

    #[test]
    fn dynamic_bulkhead_weights_respect_cold_start_tilt_bounds_and_preserve_hedge_reserve() {
        let cfg = BulkheadConfig::multi_modal_default();
        // 1. Cold start (< 10 verified trades): exact base weights preserved (sum = 0.85, leaving 0.15 hedge reserve).
        let cold = compute_dynamic_bulkhead_weights(
            &cfg,
            &[
                CategoryPerformance {
                    category: StrategyCategory::Directional,
                    closed_trades: 9,
                    net_pnl_usd: dec!(50),
                    sharpe_proxy: 2.5,
                },
                CategoryPerformance {
                    category: StrategyCategory::MarketMaking,
                    closed_trades: 5,
                    net_pnl_usd: dec!(-20),
                    sharpe_proxy: -2.0,
                },
            ],
        );
        assert_eq!(cold[0].effective_pct, dec!(0.2500));
        assert_eq!(cold[1].effective_pct, dec!(0.2500));
        assert_eq!(cold[2].effective_pct, dec!(0.3500));

        // 2. Warmed categories: high-Sharpe Directional grows, negative-Sharpe
        // MarketMaking shrinks, all stay bounded, and total active weight NEVER
        // encroaches on the 15% hedge reserve (`sum <= 0.85`).
        let warm = compute_dynamic_bulkhead_weights(
            &cfg,
            &[
                CategoryPerformance {
                    category: StrategyCategory::Directional,
                    closed_trades: 25,
                    net_pnl_usd: dec!(120),
                    sharpe_proxy: 2.2,
                },
                CategoryPerformance {
                    category: StrategyCategory::MarketMaking,
                    closed_trades: 25,
                    net_pnl_usd: dec!(-40),
                    sharpe_proxy: -2.0,
                },
                CategoryPerformance {
                    category: StrategyCategory::Arbitrage,
                    closed_trades: 25,
                    net_pnl_usd: dec!(30),
                    sharpe_proxy: 0.4,
                },
            ],
        );
        let dir = warm
            .iter()
            .find(|w| w.category == StrategyCategory::Directional)
            .unwrap();
        let mm = warm
            .iter()
            .find(|w| w.category == StrategyCategory::MarketMaking)
            .unwrap();
        let sum: Decimal = warm.iter().map(|w| w.effective_pct).sum();
        assert!(
            dir.effective_pct > dir.base_pct,
            "high-Sharpe Directional should tilt up"
        );
        assert!(
            mm.effective_pct < mm.base_pct,
            "negative-Sharpe MarketMaking should tilt down"
        );
        for w in &warm {
            assert!(w.effective_pct >= DYNAMIC_CATEGORY_MIN_PCT);
            assert!(w.effective_pct <= DYNAMIC_CATEGORY_MAX_PCT);
        }
        assert!(
            sum <= dec!(0.8500) && sum >= dec!(0.8490),
            "active compartments must strictly conserve 85% budget and preserve 15% hedge reserve (sum={sum})"
        );
    }
}
