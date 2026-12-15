//! Orthogonal Alpha taxonomy, Jaccard clone deduplication, and Binance N(d2)
//! binary fair-value pricer with Avellaneda-Stoikov inventory skew and 45s
//! expiry gamma cutoff.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Canonical orthogonal Alpha source families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlphaFamily {
    Momentum,
    MeanReversion,
    OrderBookImbalance,
    QueuePosition,
    LiquidityVacuum,
    Settlement,
    CrossAsset,
}

impl AlphaFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Momentum => "momentum",
            Self::MeanReversion => "mean_reversion",
            Self::OrderBookImbalance => "order_book_imbalance",
            Self::QueuePosition => "queue_position",
            Self::LiquidityVacuum => "liquidity_vacuum",
            Self::Settlement => "settlement",
            Self::CrossAsset => "cross_asset",
        }
    }
}

/// Strategy performance and trade-signature record used for clone clustering.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlphaCandidateRecord {
    pub strategy_id: String,
    pub family: AlphaFamily,
    pub oos_profit_factor: f64,
    pub oos_sharpe: f64,
    pub oos_trades: u64,
    /// Canonical set of `(slot, asset, is_up)` trade keys executed out-of-sample.
    pub trade_keys: BTreeSet<String>,
}

/// Result of deduplicating parameter variants into orthogonal Alpha baselines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlphaCluster {
    pub representative_id: String,
    pub family: AlphaFamily,
    pub members: Vec<String>,
    pub max_internal_jaccard: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeduplicationReport {
    pub total_strategies: usize,
    pub independent_alpha_count: usize,
    pub family_counts: BTreeMap<String, usize>,
    pub clusters: Vec<AlphaCluster>,
    pub dropped_clones: Vec<String>,
}

/// Compute exact Jaccard similarity `|A ∩ B| / |A ∪ B|` between two trade key sets.
pub fn jaccard_similarity(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Deduplicate strategies into orthogonal baseline clusters.
///
/// Strategies are ranked by `(oos_profit_factor, oos_sharpe, oos_trades)`.
/// Any candidate with Jaccard overlap `>= clone_threshold` against an already
/// selected representative is folded into that cluster as a parameter variant
/// rather than counted as an independent Alpha.
pub fn deduplicate_alphas(
    candidates: &[AlphaCandidateRecord],
    clone_threshold: f64,
) -> DeduplicationReport {
    let threshold = clone_threshold.clamp(0.05, 1.0);
    let mut ordered: Vec<&AlphaCandidateRecord> = candidates.iter().collect();
    ordered.sort_by(|a, b| {
        b.oos_profit_factor
            .total_cmp(&a.oos_profit_factor)
            .then_with(|| b.oos_sharpe.total_cmp(&a.oos_sharpe))
            .then_with(|| b.oos_trades.cmp(&a.oos_trades))
            .then_with(|| a.strategy_id.cmp(&b.strategy_id))
    });

    let mut clusters: Vec<(AlphaCluster, &BTreeSet<String>)> = Vec::new();
    let mut dropped_clones = Vec::new();

    for cand in ordered {
        let mut best_match: Option<(usize, f64)> = None;
        for (idx, (_, rep_keys)) in clusters.iter().enumerate() {
            let jac = jaccard_similarity(&cand.trade_keys, rep_keys);
            if jac >= threshold && best_match.is_none_or(|(_, best_j)| jac > best_j) {
                best_match = Some((idx, jac));
            }
        }
        if let Some((idx, jac)) = best_match {
            let entry = &mut clusters[idx].0;
            entry.members.push(cand.strategy_id.clone());
            if jac > entry.max_internal_jaccard {
                entry.max_internal_jaccard = round4(jac);
            }
            dropped_clones.push(cand.strategy_id.clone());
        } else {
            clusters.push((
                AlphaCluster {
                    representative_id: cand.strategy_id.clone(),
                    family: cand.family,
                    members: vec![cand.strategy_id.clone()],
                    max_internal_jaccard: 0.0,
                },
                &cand.trade_keys,
            ));
        }
    }

    let mut family_counts: BTreeMap<String, usize> = BTreeMap::new();
    let final_clusters: Vec<AlphaCluster> = clusters
        .into_iter()
        .map(|(c, _)| {
            *family_counts
                .entry(c.family.as_str().to_string())
                .or_insert(0) += 1;
            c
        })
        .collect();

    DeduplicationReport {
        total_strategies: candidates.len(),
        independent_alpha_count: final_clusters.len(),
        family_counts,
        clusters: final_clusters,
        dropped_clones,
    }
}

/// Standard normal CDF `Phi(x)` via Abramowitz-Stegun 7.1.26 approximation
/// (max absolute error `< 1.5e-7`).
pub fn normal_cdf(x: f64) -> f64 {
    if !x.is_finite() {
        return if x.is_sign_positive() { 1.0 } else { 0.0 };
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.3275911 * z);
    let poly = t
        * (0.254829592
            + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429))));
    let erf = sign * (1.0 - poly * (-z * z).exp());
    (0.5 * (1.0 + erf)).clamp(0.0, 1.0)
}

/// Digital binary option fair probability `P(S_T > K) = N(d2)` anchored to
/// Binance spot `spot`, round-open strike `strike`, per-sqrt-second volatility
/// `sigma_per_sqrt_sec`, and remaining time `tau_sec`.
pub fn binance_nd2_fair_value(
    spot: f64,
    strike: f64,
    sigma_per_sqrt_sec: f64,
    tau_sec: f64,
) -> Option<f64> {
    if !spot.is_finite()
        || !strike.is_finite()
        || !sigma_per_sqrt_sec.is_finite()
        || !tau_sec.is_finite()
        || spot <= 0.0
        || strike <= 0.0
        || sigma_per_sqrt_sec <= 0.0
        || tau_sec <= 0.0
    {
        return None;
    }
    let vol_t = sigma_per_sqrt_sec * tau_sec.sqrt();
    if vol_t < 1e-9 {
        return Some(if spot > strike { 0.99 } else { 0.01 });
    }
    let d2 = ((spot / strike).ln() - 0.5 * vol_t * vol_t) / vol_t;
    Some(normal_cdf(d2).clamp(0.01, 0.99))
}

/// Configuration for Binance-anchored inventory-skewed binary quoting.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventorySkewConfig {
    /// Hard expiry gamma shield cutoff (seconds). Default `45.0`.
    pub expiry_gamma_cutoff_sec: f64,
    /// Risk aversion coefficient `gamma` scaling inventory skew.
    pub gamma: f64,
    /// Minimum half-spread in probability points (e.g. `0.02` = 2c).
    pub min_half_spread: f64,
    /// Hard absolute inventory cap in shares.
    pub max_inventory_shares: f64,
}

impl Default for InventorySkewConfig {
    fn default() -> Self {
        Self {
            expiry_gamma_cutoff_sec: 45.0,
            gamma: 0.30,
            min_half_spread: 0.02,
            max_inventory_shares: 80.0,
        }
    }
}

/// Two-sided skewed quote anchored to Binance `N(d2)` fair value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkewedFairQuote {
    pub fair_prob: f64,
    pub reservation_price: f64,
    pub bid_price: Option<f64>,
    pub ask_price: Option<f64>,
    pub gamma_cutoff_active: bool,
}

/// Compute inventory-skewed bid/ask quotes around Binance `N(d2)` fair value,
/// enforcing the hard `expiry_gamma_cutoff_sec` (default 45s) shield.
pub fn compute_binance_skewed_quote(
    spot: f64,
    strike: f64,
    sigma_per_sqrt_sec: f64,
    tau_sec: f64,
    inventory_shares: f64,
    cfg: InventorySkewConfig,
) -> Option<SkewedFairQuote> {
    let fair = binance_nd2_fair_value(spot, strike, sigma_per_sqrt_sec, tau_sec)?;
    if tau_sec < cfg.expiry_gamma_cutoff_sec {
        return Some(SkewedFairQuote {
            fair_prob: round4(fair),
            reservation_price: round4(fair),
            bid_price: None,
            ask_price: None,
            gamma_cutoff_active: true,
        });
    }

    let max_inv = cfg.max_inventory_shares.max(1.0);
    let inv_ratio = (inventory_shares / max_inv).clamp(-1.5, 1.5);
    let binary_var = (4.0 * fair * (1.0 - fair)).clamp(0.05, 1.0);
    let skew = inv_ratio * cfg.gamma * binary_var * 0.05;
    let reservation = (fair - skew).clamp(0.01, 0.99);

    let half_spread = (cfg.min_half_spread + 0.5 * cfg.gamma * binary_var * 0.02).clamp(0.01, 0.25);
    let bid = if inv_ratio >= 0.80 {
        None
    } else {
        Some(round2((reservation - half_spread).clamp(0.01, 0.98)))
    };
    let ask = if inv_ratio <= -0.80 {
        None
    } else {
        Some(round2((reservation + half_spread).clamp(0.02, 0.99)))
    };

    Some(SkewedFairQuote {
        fair_prob: round4(fair),
        reservation_price: round4(reservation),
        bid_price: bid,
        ask_price: ask,
        gamma_cutoff_active: false,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn deduplicate_alphas_collapses_parameter_clones_and_keeps_orthogonal_families() {
        let candidates = vec![
            AlphaCandidateRecord {
                strategy_id: "mom_tight".into(),
                family: AlphaFamily::Momentum,
                oos_profit_factor: 1.45,
                oos_sharpe: 1.8,
                oos_trades: 120,
                trade_keys: keys(&["1:BTC:U", "2:BTC:U", "3:ETH:D", "4:SOL:U"]),
            },
            AlphaCandidateRecord {
                strategy_id: "mom_loose_clone".into(),
                family: AlphaFamily::Momentum,
                oos_profit_factor: 1.25,
                oos_sharpe: 1.1,
                oos_trades: 115,
                trade_keys: keys(&["1:BTC:U", "2:BTC:U", "3:ETH:D"]),
            },
            AlphaCandidateRecord {
                strategy_id: "obi_micro".into(),
                family: AlphaFamily::OrderBookImbalance,
                oos_profit_factor: 1.32,
                oos_sharpe: 1.4,
                oos_trades: 200,
                trade_keys: keys(&["10:XRP:D", "11:SOL:U", "12:ETH:U"]),
            },
        ];

        let report = deduplicate_alphas(&candidates, 0.55);
        assert_eq!(report.total_strategies, 3);
        assert_eq!(report.independent_alpha_count, 2);
        assert_eq!(report.dropped_clones, vec!["mom_loose_clone".to_string()]);
        assert_eq!(report.clusters[0].representative_id, "mom_tight");
        assert_eq!(report.clusters[0].members.len(), 2);
    }

    #[test]
    fn binance_nd2_fair_value_is_monotonic_in_spot_and_fifty_at_money() {
        let atm = binance_nd2_fair_value(100_000.0, 100_000.0, 1e-4, 180.0).unwrap();
        let itm = binance_nd2_fair_value(100_300.0, 100_000.0, 1e-4, 180.0).unwrap();
        let otm = binance_nd2_fair_value(99_700.0, 100_000.0, 1e-4, 180.0).unwrap();

        assert!((atm - 0.50).abs() < 0.02);
        assert!(itm > 0.70);
        assert!(otm < 0.30);
        assert!(itm > atm && atm > otm);
    }

    #[test]
    fn skewed_quote_applies_inventory_skew_and_enforces_45s_gamma_cutoff() {
        let cfg = InventorySkewConfig::default();
        let flat =
            compute_binance_skewed_quote(100_000.0, 100_000.0, 1e-4, 180.0, 0.0, cfg).unwrap();
        let long =
            compute_binance_skewed_quote(100_000.0, 100_000.0, 1e-4, 180.0, 40.0, cfg).unwrap();
        let capped =
            compute_binance_skewed_quote(100_000.0, 100_000.0, 1e-4, 180.0, 70.0, cfg).unwrap();
        let cutoff =
            compute_binance_skewed_quote(100_000.0, 100_000.0, 1e-4, 30.0, 0.0, cfg).unwrap();

        assert!(long.reservation_price < flat.reservation_price);
        assert!(capped.bid_price.is_none());
        assert!(capped.ask_price.is_some());
        assert!(cutoff.gamma_cutoff_active);
        assert!(cutoff.bid_price.is_none() && cutoff.ask_price.is_none());
    }
}
