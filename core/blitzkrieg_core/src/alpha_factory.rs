//! Feature Store and Automated 100-Candidate/Day Alpha Factory Funnel.
//!
//! Continuously ingests candidate Alpha evaluations, enforces strict PF / OOS /
//! correlation-redundancy filters, partitions survivors into Top 1% / Top 5% /
//! Top 10% tiers, and issues deterministic Promote / Stage / Watch / Retire /
//! Archive lifecycle decisions.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Standardized microstructure feature snapshot stored per asset.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureSnapshot {
    pub ts_ms: i64,
    pub orderbook_imbalance: f64,
    pub spread_bps: f64,
    pub spot_ret_1m_bps: f64,
    pub vol_3m_bps: f64,
    pub queue_imbalance: f64,
    pub fair_edge_bps: f64,
    pub time_left_sec: i64,
}

/// Bounded in-memory Feature Store keyed by asset symbol.
#[derive(Debug, Clone)]
pub struct FeatureStore {
    max_per_asset: usize,
    series: BTreeMap<String, VecDeque<FeatureSnapshot>>,
}

impl FeatureStore {
    pub fn new(max_per_asset: usize) -> Self {
        Self {
            max_per_asset: max_per_asset.max(16),
            series: BTreeMap::new(),
        }
    }

    pub fn push(&mut self, asset: &str, snap: FeatureSnapshot) {
        let key = asset.trim().to_ascii_uppercase();
        if key.is_empty() {
            return;
        }
        let ring = self
            .series
            .entry(key)
            .or_insert_with(|| VecDeque::with_capacity(self.max_per_asset));
        if ring.len() >= self.max_per_asset {
            ring.pop_front();
        }
        ring.push_back(snap);
    }

    pub fn latest(&self, asset: &str) -> Option<&FeatureSnapshot> {
        let key = asset.trim().to_ascii_uppercase();
        self.series.get(&key)?.back()
    }

    pub fn len_for(&self, asset: &str) -> usize {
        let key = asset.trim().to_ascii_uppercase();
        self.series.get(&key).map_or(0, VecDeque::len)
    }
}

/// Candidate Alpha evaluated during a daily Alpha Factory batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactoryCandidate {
    pub strategy_id: String,
    pub alpha_family: String,
    pub oos_pf: f64,
    pub oos_sharpe: f64,
    pub oos_ev_usd: f64,
    pub oos_trades: u64,
    pub dsr: f64,
    /// Maximum pairwise correlation / Jaccard overlap against active live pool.
    pub max_pool_overlap: f64,
    pub low_capacity_trap: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlphaFactoryConfig {
    pub min_oos_pf: f64,
    pub min_oos_trades: u64,
    pub min_dsr: f64,
    pub max_pool_overlap: f64,
}

impl Default for AlphaFactoryConfig {
    fn default() -> Self {
        Self {
            min_oos_pf: 1.20,
            min_oos_trades: 30,
            min_dsr: 0.85,
            max_pool_overlap: 0.65,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FunnelTier {
    Top1Pct,
    Top5Pct,
    Top10Pct,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleAction {
    AutoPromote,
    StageShadow,
    Watchlist,
    AutoRetire,
    AutoArchive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactoryDecision {
    pub strategy_id: String,
    pub composite_score: f64,
    pub tier: FunnelTier,
    pub action: LifecycleAction,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlphaFactoryReport {
    pub total_candidates: usize,
    pub qualified_count: usize,
    pub top_1_pct: Vec<String>,
    pub top_5_pct: Vec<String>,
    pub top_10_pct: Vec<String>,
    pub retired: Vec<String>,
    pub archived: Vec<String>,
    pub decisions: Vec<FactoryDecision>,
}

/// Run one automated Alpha Factory screening cycle over a batch of candidates.
pub fn run_alpha_factory_cycle(
    candidates: &[FactoryCandidate],
    cfg: AlphaFactoryConfig,
) -> AlphaFactoryReport {
    let total = candidates.len();
    let mut qualified: Vec<(&FactoryCandidate, f64)> = Vec::new();
    let mut decisions: Vec<FactoryDecision> = Vec::with_capacity(total);
    let mut retired = Vec::new();
    let mut archived = Vec::new();

    for c in candidates {
        if c.oos_pf <= 1.0 || c.oos_ev_usd <= 0.0 {
            retired.push(c.strategy_id.clone());
            decisions.push(FactoryDecision {
                strategy_id: c.strategy_id.clone(),
                composite_score: 0.0,
                tier: FunnelTier::Rejected,
                action: LifecycleAction::AutoRetire,
                reason: format!("hard kill: PF={:.2}, EV={:+.2}", c.oos_pf, c.oos_ev_usd),
            });
            continue;
        }
        if c.low_capacity_trap
            || c.max_pool_overlap > cfg.max_pool_overlap
            || c.oos_pf < cfg.min_oos_pf
            || c.oos_trades < cfg.min_oos_trades
            || c.dsr < cfg.min_dsr
        {
            archived.push(c.strategy_id.clone());
            decisions.push(FactoryDecision {
                strategy_id: c.strategy_id.clone(),
                composite_score: 0.0,
                tier: FunnelTier::Rejected,
                action: LifecycleAction::AutoArchive,
                reason: "failed capacity, overlap, DSR, or min PF gate".into(),
            });
            continue;
        }

        // Composite OOS score rewarding PF, Sharpe, DSR, and low pool overlap.
        let score = (c.oos_pf - 1.0) * 2.0
            + c.oos_sharpe.max(0.0) * 1.2
            + c.dsr * 1.5
            + (1.0 - c.max_pool_overlap).max(0.0);
        qualified.push((c, score));
    }

    qualified.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.strategy_id.cmp(&b.0.strategy_id))
    });

    let top1_cut = ((total as f64) * 0.01).ceil().max(1.0) as usize;
    let top5_cut = ((total as f64) * 0.05).ceil().max(top1_cut as f64) as usize;
    let top10_cut = ((total as f64) * 0.10).ceil().max(top5_cut as f64) as usize;

    let mut top_1_pct = Vec::new();
    let mut top_5_pct = Vec::new();
    let mut top_10_pct = Vec::new();

    for (rank, (c, score)) in qualified.iter().enumerate() {
        let pos = rank + 1;
        let (tier, action, reason) = if pos <= top1_cut {
            top_1_pct.push(c.strategy_id.clone());
            (
                FunnelTier::Top1Pct,
                LifecycleAction::AutoPromote,
                "Top 1% orthogonal OOS survivor -> auto-promote".into(),
            )
        } else if pos <= top5_cut {
            top_5_pct.push(c.strategy_id.clone());
            (
                FunnelTier::Top5Pct,
                LifecycleAction::StageShadow,
                "Top 5% survivor -> staging shadow".into(),
            )
        } else if pos <= top10_cut {
            top_10_pct.push(c.strategy_id.clone());
            (
                FunnelTier::Top10Pct,
                LifecycleAction::Watchlist,
                "Top 10% survivor -> watchlist".into(),
            )
        } else {
            archived.push(c.strategy_id.clone());
            (
                FunnelTier::Rejected,
                LifecycleAction::AutoArchive,
                "outside Top 10% daily cutoff -> archive".into(),
            )
        };

        decisions.push(FactoryDecision {
            strategy_id: c.strategy_id.clone(),
            composite_score: round4(*score),
            tier,
            action,
            reason,
        });
    }

    AlphaFactoryReport {
        total_candidates: total,
        qualified_count: qualified.len(),
        top_1_pct,
        top_5_pct,
        top_10_pct,
        retired,
        archived,
        decisions,
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_store_caps_ring_buffer_and_returns_latest_snapshot() {
        let mut store = FeatureStore::new(16);
        for i in 0..25 {
            store.push(
                "btc",
                FeatureSnapshot {
                    ts_ms: i * 1_000,
                    orderbook_imbalance: 0.25,
                    spread_bps: 100.0,
                    spot_ret_1m_bps: 5.0,
                    vol_3m_bps: 12.0,
                    queue_imbalance: 0.10,
                    fair_edge_bps: 40.0,
                    time_left_sec: 200,
                },
            );
        }
        assert_eq!(store.len_for("BTC"), 16);
        assert_eq!(store.latest("BTC").unwrap().ts_ms, 24_000);
    }

    #[test]
    fn alpha_factory_screens_100_candidates_into_top_1_5_10_and_retires_losers() {
        let mut batch = Vec::with_capacity(100);
        for i in 0..100 {
            let (pf, ev, trap) = if i < 20 {
                // 20 strong orthogonal survivors
                (1.25 + (20 - i) as f64 * 0.03, 50.0 + i as f64, false)
            } else if i < 50 {
                // 30 low-capacity traps or over-correlated clones
                (1.35, 30.0, true)
            } else {
                // 50 PF <= 1.0 losers -> auto-retire
                (0.92, -15.0, false)
            };
            batch.push(FactoryCandidate {
                strategy_id: format!("cand_{i:03}"),
                alpha_family: "obi".into(),
                oos_pf: pf,
                oos_sharpe: if pf > 1.0 { 1.5 + pf * 0.4 } else { -0.5 },
                oos_ev_usd: ev,
                oos_trades: 80,
                dsr: 0.92,
                max_pool_overlap: 0.20,
                low_capacity_trap: trap,
            });
        }

        let report = run_alpha_factory_cycle(&batch, AlphaFactoryConfig::default());
        assert_eq!(report.total_candidates, 100);
        assert_eq!(report.qualified_count, 20);
        assert_eq!(report.top_1_pct.len(), 1);
        assert_eq!(report.top_1_pct[0], "cand_000");
        assert_eq!(report.top_5_pct.len(), 4);
        assert_eq!(report.top_10_pct.len(), 5);
        assert_eq!(report.retired.len(), 50);
        assert_eq!(report.archived.len(), 40);
    }
}
