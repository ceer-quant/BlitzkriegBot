//! Fast in-memory empirical pre-screener for StrategyGenomes over ParsedCorpus.
//! Screens hundreds of candidate genomes in milliseconds before expensive
//! Stone backtest verification.

use crate::corpus::{MicroSnapshot, ParsedCorpus};
use crate::genome::{AssetFilter, ExecutionMode, MarketRegime, StrategyGenome};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Minimum live/shadow observations before a strategy's friction enters
/// portfolio-wide calibration (matches kernel tracker cold-start guard).
pub const MIN_CALIBRATION_SAMPLES: usize = 5;

/// Defensive upper bound (price units per share) on calibrated execution friction.
pub const MAX_CALIBRATION_FRICTION_PX: f64 = 0.15;

/// Per-strategy live execution friction point parsed from kernel `quant.telemetry`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StrategyFrictionPoint {
    pub taker_samples: usize,
    pub expected_taker_slippage_px: f64,
    pub maker_samples: usize,
    pub expected_maker_adverse_cost_px: f64,
}

/// Live/shadow-calibrated execution friction fed back from `blitzkrieg-core`
/// (`RealizedSlippageTracker` & `MakerMarkoutTracker`) into strategy pre-screening
/// and Stone OOS verification.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecutionFrictionCalibration {
    pub taker_slippage_px: f64,
    pub maker_adverse_cost_px: f64,
    pub taker_total_samples: usize,
    pub maker_total_samples: usize,
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_strategy: BTreeMap<String, StrategyFrictionPoint>,
}

fn parse_nonneg_f64(v: Option<&Value>) -> f64 {
    let raw = v
        .and_then(|x| {
            x.as_f64()
                .or_else(|| x.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .unwrap_or(0.0);
    if raw.is_finite() {
        raw.clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
    } else {
        0.0
    }
}

impl ExecutionFrictionCalibration {
    /// Parse live realized taker slippage and 5s maker adverse-selection markout
    /// from a `quant.telemetry` IPC payload (or nested `quantTelemetry` report).
    pub fn from_quant_telemetry_json(v: &Value) -> Self {
        let rows = v
            .get("executionFriction")
            .and_then(Value::as_array)
            .or_else(|| {
                v.get("quantTelemetry")
                    .and_then(|q| q.get("executionFriction"))
                    .and_then(Value::as_array)
            });

        let Some(rows) = rows else {
            return Self::default();
        };

        let mut taker_num = 0.0f64;
        let mut taker_den = 0usize;
        let mut maker_num = 0.0f64;
        let mut maker_den = 0usize;
        let mut by_strategy = BTreeMap::new();

        for row in rows {
            let Some(strategy) = row.get("strategy").and_then(Value::as_str) else {
                continue;
            };
            if strategy.is_empty() {
                continue;
            }
            let taker_samples =
                row.get("takerSamples").and_then(Value::as_u64).unwrap_or(0) as usize;
            let maker_samples =
                row.get("makerSamples").and_then(Value::as_u64).unwrap_or(0) as usize;
            let taker_px = parse_nonneg_f64(row.get("expectedTakerSlippage"));
            let maker_px = parse_nonneg_f64(row.get("expectedMakerAdverseCost"));

            if taker_samples >= MIN_CALIBRATION_SAMPLES {
                taker_num += taker_px * taker_samples as f64;
                taker_den = taker_den.saturating_add(taker_samples);
            }
            if maker_samples >= MIN_CALIBRATION_SAMPLES {
                maker_num += maker_px * maker_samples as f64;
                maker_den = maker_den.saturating_add(maker_samples);
            }
            if taker_samples >= MIN_CALIBRATION_SAMPLES || maker_samples >= MIN_CALIBRATION_SAMPLES
            {
                by_strategy.insert(
                    strategy.to_string(),
                    StrategyFrictionPoint {
                        taker_samples,
                        expected_taker_slippage_px: taker_px,
                        maker_samples,
                        expected_maker_adverse_cost_px: maker_px,
                    },
                );
            }
        }

        let taker_slippage_px = if taker_den > 0 {
            (taker_num / taker_den as f64).clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
        } else {
            0.0
        };
        let maker_adverse_cost_px = if maker_den > 0 {
            (maker_num / maker_den as f64).clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
        } else {
            0.0
        };

        let source = if taker_den > 0 || maker_den > 0 {
            "kernel_ipc".to_string()
        } else {
            "none".to_string()
        };

        Self {
            taker_slippage_px,
            maker_adverse_cost_px,
            taker_total_samples: taker_den,
            maker_total_samples: maker_den,
            source,
            by_strategy,
        }
    }

    /// Apply conservative operator-configured friction floors (in price units/share).
    pub fn with_floors(
        mut self,
        min_taker_slippage_px: f64,
        min_maker_adverse_cost_px: f64,
    ) -> Self {
        let taker_floor = if min_taker_slippage_px.is_finite() {
            min_taker_slippage_px.clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
        } else {
            0.0
        };
        let maker_floor = if min_maker_adverse_cost_px.is_finite() {
            min_maker_adverse_cost_px.clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
        } else {
            0.0
        };
        let raised_taker = taker_floor > self.taker_slippage_px;
        let raised_maker = maker_floor > self.maker_adverse_cost_px;
        self.taker_slippage_px = self.taker_slippage_px.max(taker_floor);
        self.maker_adverse_cost_px = self.maker_adverse_cost_px.max(maker_floor);

        if raised_taker || raised_maker {
            self.source = if self.source == "kernel_ipc" {
                "kernel_ipc+floor".to_string()
            } else {
                "config_floor".to_string()
            };
        } else if self.source.is_empty() {
            self.source = "none".to_string();
        }
        self
    }

    /// Conservative per-share execution friction for `(strategy, mode)`.
    /// Uses `max(portfolio_weighted, strategy_specific)` when the strategy has
    /// reached `MIN_CALIBRATION_SAMPLES`, so adverse strategies cannot hide
    /// behind portfolio averages and new strategies inherit live venue friction.
    pub fn friction_for(&self, strategy: &str, mode: ExecutionMode) -> f64 {
        match mode {
            ExecutionMode::TakerImpulseHold => {
                let strat_px = self
                    .by_strategy
                    .get(strategy)
                    .filter(|p| p.taker_samples >= MIN_CALIBRATION_SAMPLES)
                    .map(|p| p.expected_taker_slippage_px)
                    .unwrap_or(0.0);
                self.taker_slippage_px
                    .max(strat_px)
                    .clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
            }
            ExecutionMode::MakerHoldToSettlement | ExecutionMode::MakerStepDownPassive => {
                let strat_px = self
                    .by_strategy
                    .get(strategy)
                    .filter(|p| p.maker_samples >= MIN_CALIBRATION_SAMPLES)
                    .map(|p| p.expected_maker_adverse_cost_px)
                    .unwrap_or(0.0);
                self.maker_adverse_cost_px
                    .max(strat_px)
                    .clamp(0.0, MAX_CALIBRATION_FRICTION_PX)
            }
        }
    }

    /// Whether any non-zero execution friction is active.
    pub fn is_active(&self) -> bool {
        self.taker_slippage_px > 0.0
            || self.maker_adverse_cost_px > 0.0
            || !self.by_strategy.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenMetrics {
    pub genome_id: String,
    pub regime: MarketRegime,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    pub trades: usize,
    pub wins: usize,
    pub win_rate_pct: f64,
    pub net_pnl_usd: f64,
    pub ev_per_trade_usd: f64,
    pub profit_factor: f64,
    pub max_drawdown_usd: f64,
    #[serde(default)]
    pub applied_friction_per_share: f64,
}

/// Conservative Polymarket crypto taker fee per share (`0.25 * (p * (1 - p))^2`).
pub fn taker_fee_per_share(price: f64) -> f64 {
    let p = price.clamp(0.01, 0.99);
    let pq = p * (1.0 - p);
    (0.25 * pq * pq).clamp(0.0, 0.05)
}

/// Evaluate whether a single microstructure snapshot triggers a genome's entry.
pub fn matches_genome(g: &StrategyGenome, s: &MicroSnapshot) -> bool {
    if s.time_left_sec < g.min_time_left as f64 || s.time_left_sec > g.max_time_left as f64 {
        return false;
    }
    let ref_px = match g.execution_mode {
        ExecutionMode::TakerImpulseHold => s.best_ask,
        ExecutionMode::MakerHoldToSettlement | ExecutionMode::MakerStepDownPassive => s.best_bid,
    };
    if ref_px < g.min_px || ref_px > g.max_px {
        return false;
    }
    if g.execution_mode == ExecutionMode::MakerStepDownPassive {
        let offset = g.maker_offset_ticks.unwrap_or(1).clamp(1, 3) as f64 * 0.01;
        if (s.best_bid - offset) < 0.02 || s.drop25 < offset {
            return false;
        }
    }
    let spread = s.best_ask - s.best_bid;
    if spread < 0.0 || spread > g.max_spread {
        return false;
    }
    match g.asset_filter {
        AssetFilter::Any => {}
        AssetFilter::BtcOnly => {
            if s.asset != "BTC" {
                return false;
            }
        }
        AssetFilter::EthOnly => {
            if s.asset != "ETH" {
                return false;
            }
        }
        AssetFilter::SolOnly => {
            if s.asset != "SOL" {
                return false;
            }
        }
        AssetFilter::BtcOrEth => {
            if s.asset != "BTC" && s.asset != "ETH" {
                return false;
            }
        }
        AssetFilter::AltsOnly => {
            if s.asset == "BTC" {
                return false;
            }
        }
    }
    if let Some(v) = g.min_vol60_bps
        && s.vol60_bps < v
    {
        return false;
    }
    if let Some(v) = g.max_vol60_bps
        && s.vol60_bps > v
    {
        return false;
    }
    if let Some(v) = g.min_sr5_bps
        && s.sr5_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_sr15_bps
        && s.sr15_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_sr30_bps
        && s.sr30_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_s_open_bps
        && s.s_open_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_drop25
        && s.drop25 < v
    {
        return false;
    }
    if let Some(v) = g.max_range25
        && (s.range25 <= 0.0 || s.range25 > v)
    {
        return false;
    }
    if let Some(v) = g.min_above_mean25
        && s.mid < s.avg25 + v
    {
        return false;
    }
    if let Some(v) = g.min_obi
        && s.obi < v
    {
        return false;
    }
    if let Some(v) = g.min_obi_delta15
        && s.obi_delta15 < v
    {
        return false;
    }
    if let Some(v) = g.min_mom_div_bps
        && s.mom_div_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_btc_sr15_bps
        && s.btc_sr15_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_eth_sr15_bps
        && s.eth_sr15_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_sol_sr15_bps
        && s.sol_sr15_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_btc_open_bps
        && s.btc_open_bps < v
    {
        return false;
    }
    if let Some(v) = g.min_alt_outperform_bps
        && (s.sr15_bps - s.btc_sr15_bps) < v
    {
        return false;
    }
    if let Some(v) = g.min_aligned_fav_cnt
        && s.aligned_fav_cnt < v
    {
        return false;
    }
    true
}

/// Score one genome over the parsed corpus with execution-mode-aware entry price
/// and honest taker fee deduction (zero extra live execution friction).
pub fn screen_genome(g: &StrategyGenome, corpus: &ParsedCorpus, shares: f64) -> ScreenMetrics {
    screen_genome_with_friction(g, corpus, shares, &ExecutionFrictionCalibration::default())
}

/// Score one genome over the parsed corpus with execution-mode-aware entry price,
/// honest taker fee deduction, and live-calibrated realized slippage / 5s maker
/// adverse-selection markout friction.
pub fn screen_genome_with_friction(
    g: &StrategyGenome,
    corpus: &ParsedCorpus,
    shares: f64,
    friction: &ExecutionFrictionCalibration,
) -> ScreenMetrics {
    let mut seen_cond: HashSet<&str> = HashSet::new();
    let mut trades = 0usize;
    let mut wins = 0usize;
    let mut gross_profit = 0.0f64;
    let mut gross_loss = 0.0f64;
    let mut equity = 0.0f64;
    let mut peak = 0.0f64;
    let mut max_dd = 0.0f64;
    let friction_px = friction.friction_for(&g.id, g.execution_mode);

    for snap in &corpus.snapshots {
        if seen_cond.contains(snap.condition_id.as_str()) {
            continue;
        }
        let Some(&outcome) = corpus.outcomes.get(&snap.token_id) else {
            continue;
        };
        if matches_genome(g, snap) {
            seen_cond.insert(snap.condition_id.as_str());
            trades += 1;
            let (entry_px, fee_per_share) = match g.execution_mode {
                ExecutionMode::MakerHoldToSettlement => (snap.best_bid, 0.0),
                ExecutionMode::MakerStepDownPassive => {
                    let offset = g.maker_offset_ticks.unwrap_or(1).clamp(1, 3) as f64 * 0.01;
                    ((snap.best_bid - offset).clamp(0.01, 0.99), 0.0)
                }
                ExecutionMode::TakerImpulseHold => {
                    (snap.best_ask, taker_fee_per_share(snap.best_ask))
                }
            };
            let pnl = shares * (outcome - entry_px - fee_per_share - friction_px);
            if pnl > 0.0 {
                wins += 1;
            }
            if pnl >= 0.0 {
                gross_profit += pnl;
            } else {
                gross_loss += pnl.abs();
            }
            equity += pnl;
            if equity > peak {
                peak = equity;
            }
            if peak - equity > max_dd {
                max_dd = peak - equity;
            }
        }
    }

    let net_pnl = gross_profit - gross_loss;
    let ev = if trades > 0 {
        net_pnl / trades as f64
    } else {
        0.0
    };
    let wr = if trades > 0 {
        wins as f64 / trades as f64 * 100.0
    } else {
        0.0
    };
    let pf = if gross_loss > 0.0 {
        gross_profit / gross_loss
    } else if gross_profit > 0.0 {
        99.0
    } else {
        0.0
    };

    ScreenMetrics {
        genome_id: g.id.clone(),
        regime: g.regime,
        execution_mode: g.execution_mode,
        trades,
        wins,
        win_rate_pct: wr,
        net_pnl_usd: net_pnl,
        ev_per_trade_usd: ev,
        profit_factor: pf,
        max_drawdown_usd: max_dd,
        applied_friction_per_share: friction_px,
    }
}

/// Select a regime-diverse top-N subset of `+EV` screened genomes for Stone verification.
pub fn select_diverse_candidates(
    genomes: &[StrategyGenome],
    corpus: &ParsedCorpus,
    min_trades: usize,
    min_ev: f64,
    max_per_regime: usize,
    max_total: usize,
) -> Vec<(StrategyGenome, ScreenMetrics)> {
    select_diverse_candidates_with_friction(
        genomes,
        corpus,
        min_trades,
        min_ev,
        max_per_regime,
        max_total,
        &ExecutionFrictionCalibration::default(),
    )
}

/// Select a regime-diverse top-N subset of `+EV` screened genomes after deducting
/// live-calibrated taker slippage and maker adverse-selection markout.
pub fn select_diverse_candidates_with_friction(
    genomes: &[StrategyGenome],
    corpus: &ParsedCorpus,
    min_trades: usize,
    min_ev: f64,
    max_per_regime: usize,
    max_total: usize,
    friction: &ExecutionFrictionCalibration,
) -> Vec<(StrategyGenome, ScreenMetrics)> {
    select_diverse_candidates_with_regime_gaps(
        genomes,
        corpus,
        min_trades,
        min_ev,
        max_per_regime,
        max_total,
        friction,
        &HashSet::new(),
    )
}

/// Select a regime-diverse top-N subset of `+EV` screened genomes with live
/// regime-gap priority:
/// - Pass 1 reserves up to 1 top `+EV` candidate for each regime in
///   `priority_regimes` so uncovered or live-stressed regimes are never
///   crowded out of `max_total` by high-frequency calm-market strategies.
/// - Pass 2 fills remaining slots by descending net PnL, granting priority
///   regimes `max_per_regime + 1` cap and other regimes `max_per_regime`.
#[allow(clippy::too_many_arguments)]
pub fn select_diverse_candidates_with_regime_gaps(
    genomes: &[StrategyGenome],
    corpus: &ParsedCorpus,
    min_trades: usize,
    min_ev: f64,
    max_per_regime: usize,
    max_total: usize,
    friction: &ExecutionFrictionCalibration,
    priority_regimes: &HashSet<MarketRegime>,
) -> Vec<(StrategyGenome, ScreenMetrics)> {
    let mut scored: Vec<(StrategyGenome, ScreenMetrics)> = genomes
        .iter()
        .map(|g| {
            (
                g.clone(),
                screen_genome_with_friction(g, corpus, 10.0, friction),
            )
        })
        .filter(|(_, m)| {
            m.trades >= min_trades && m.net_pnl_usd > 0.0 && m.ev_per_trade_usd >= min_ev
        })
        .collect();

    scored.sort_by(|a, b| {
        b.1.net_pnl_usd
            .partial_cmp(&a.1.net_pnl_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut per_regime: BTreeMap<MarketRegime, usize> = BTreeMap::new();
    let mut picked = Vec::new();
    let mut used = vec![false; scored.len()];

    if !priority_regimes.is_empty() && max_per_regime > 0 {
        for (idx, item) in scored.iter().enumerate() {
            if picked.len() >= max_total {
                break;
            }
            if !priority_regimes.contains(&item.0.regime) {
                continue;
            }
            let count = per_regime.entry(item.0.regime).or_insert(0);
            if *count == 0 {
                *count += 1;
                used[idx] = true;
                picked.push(item.clone());
            }
        }
    }

    for (idx, item) in scored.into_iter().enumerate() {
        if picked.len() >= max_total {
            break;
        }
        if used[idx] {
            continue;
        }
        let cap = if priority_regimes.contains(&item.0.regime) {
            max_per_regime.saturating_add(1)
        } else {
            max_per_regime
        };
        let count = per_regime.entry(item.0.regime).or_insert(0);
        if *count < cap {
            *count += 1;
            picked.push(item);
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::CorpusProfile;
    use crate::genome::seed_genomes;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn calibration_parses_weighted_live_friction_and_ignores_cold_start() {
        let payload = json!({
            "executionFriction": [
                {
                    "strategy": "cold_start",
                    "takerSamples": 2,
                    "expectedTakerSlippage": "0.09",
                    "makerSamples": 3,
                    "expectedMakerAdverseCost": "0.08"
                },
                {
                    "strategy": "taker_a",
                    "takerSamples": 10,
                    "expectedTakerSlippage": "0.01",
                    "makerSamples": 0,
                    "expectedMakerAdverseCost": "0"
                },
                {
                    "strategy": "taker_b",
                    "takerSamples": 20,
                    "expectedTakerSlippage": "0.04",
                    "makerSamples": 10,
                    "expectedMakerAdverseCost": "0.02"
                }
            ]
        });

        let cal = ExecutionFrictionCalibration::from_quant_telemetry_json(&payload);
        assert_eq!(cal.source, "kernel_ipc");
        assert_eq!(cal.taker_total_samples, 30);
        assert_eq!(cal.maker_total_samples, 10);
        // Weighted taker mean: (10*0.01 + 20*0.04) / 30 = 0.03
        assert!((cal.taker_slippage_px - 0.03).abs() < 1e-9);
        assert!((cal.maker_adverse_cost_px - 0.02).abs() < 1e-9);
        // New strategy inherits portfolio weighted friction; toxic strategy uses its higher own value.
        assert!(
            (cal.friction_for("brand_new", ExecutionMode::TakerImpulseHold) - 0.03).abs() < 1e-9
        );
        assert!((cal.friction_for("taker_b", ExecutionMode::TakerImpulseHold) - 0.04).abs() < 1e-9);
        assert!(
            (cal.friction_for("brand_new", ExecutionMode::MakerHoldToSettlement) - 0.02).abs()
                < 1e-9
        );

        let floored = cal.with_floors(0.05, 0.01);
        assert_eq!(floored.source, "kernel_ipc+floor");
        assert!((floored.taker_slippage_px - 0.05).abs() < 1e-9);
        assert!((floored.maker_adverse_cost_px - 0.02).abs() < 1e-9);
    }

    #[test]
    fn screen_genome_with_friction_deducts_mode_specific_costs() {
        let mut maker = seed_genomes()
            .into_iter()
            .find(|g| g.execution_mode == ExecutionMode::MakerHoldToSettlement)
            .expect("maker seed");
        maker.min_time_left = 10;
        maker.max_time_left = 290;
        maker.min_px = 0.40;
        maker.max_px = 0.80;
        maker.max_spread = 0.10;
        maker.asset_filter = AssetFilter::Any;
        maker.min_vol60_bps = None;
        maker.max_vol60_bps = None;
        maker.min_sr5_bps = None;
        maker.min_sr15_bps = None;
        maker.min_sr30_bps = None;
        maker.min_s_open_bps = None;
        maker.min_drop25 = None;
        maker.max_range25 = None;
        maker.min_above_mean25 = None;
        maker.min_obi = None;
        maker.min_btc_sr15_bps = None;
        maker.min_eth_sr15_bps = None;
        maker.min_sol_sr15_bps = None;
        maker.min_btc_open_bps = None;
        maker.min_alt_outperform_bps = None;
        maker.min_aligned_fav_cnt = None;

        let mut taker = maker.clone();
        taker.id = "taker_probe".to_string();
        taker.execution_mode = ExecutionMode::TakerImpulseHold;

        let mut outcomes = HashMap::new();
        outcomes.insert("tok_win".to_string(), 1.0);
        outcomes.insert("tok_lose".to_string(), 0.0);

        let mk_snap = |cid: &str, tid: &str| MicroSnapshot {
            slot: 1_000,
            token_id: tid.to_string(),
            condition_id: cid.to_string(),
            asset: "BTC".to_string(),
            is_up: true,
            time_left_sec: 120.0,
            best_bid: 0.50,
            best_ask: 0.51,
            mid: 0.505,
            obi: 0.1,
            obi_delta15: 0.0,
            mom_div_bps: 0.0,
            vol60_bps: 10.0,
            sr5_bps: 0.0,
            sr15_bps: 0.0,
            sr30_bps: 0.0,
            s_open_bps: 0.0,
            drop25: 0.0,
            range25: 0.02,
            avg25: 0.50,
            btc_sr15_bps: 0.0,
            eth_sr15_bps: 0.0,
            sol_sr15_bps: 0.0,
            btc_open_bps: 0.0,
            aligned_fav_cnt: 0,
        };
        let corpus = ParsedCorpus {
            snapshots: vec![
                mk_snap("c1", "tok_win"),
                mk_snap("c2", "tok_win"),
                mk_snap("c3", "tok_lose"),
            ],
            outcomes,
            profile: CorpusProfile {
                corpus_path: "synthetic".to_string(),
                total_events: 3,
                rounds: 3,
                tokens: 2,
                settled_tokens: 2,
                snapshots: 3,
                regime_ticks: BTreeMap::new(),
            },
        };

        let cal = ExecutionFrictionCalibration {
            taker_slippage_px: 0.05,
            maker_adverse_cost_px: 0.03,
            taker_total_samples: 10,
            maker_total_samples: 10,
            source: "kernel_ipc".to_string(),
            by_strategy: BTreeMap::new(),
        };

        let m_raw = screen_genome(&maker, &corpus, 10.0);
        let m_cal = screen_genome_with_friction(&maker, &corpus, 10.0, &cal);
        // 3 trades * 10 shares * 0.03 maker adverse cost = $0.90 reduction
        assert!((m_raw.net_pnl_usd - m_cal.net_pnl_usd - 0.90).abs() < 1e-9);
        assert!((m_cal.applied_friction_per_share - 0.03).abs() < 1e-9);

        let t_raw = screen_genome(&taker, &corpus, 10.0);
        let t_cal = screen_genome_with_friction(&taker, &corpus, 10.0, &cal);
        // 3 trades * 10 shares * 0.05 taker slippage = $1.50 reduction
        assert!((t_raw.net_pnl_usd - t_cal.net_pnl_usd - 1.50).abs() < 1e-9);
        assert!((t_cal.applied_friction_per_share - 0.05).abs() < 1e-9);
    }

    #[test]
    fn regime_gap_priority_reserves_slot_for_uncovered_regime_under_tight_budget() {
        use crate::genome::PriceTimeWindow;

        let win = PriceTimeWindow {
            min_px: 0.40,
            max_px: 0.80,
            min_time_left: 10,
            max_time_left: 290,
            max_spread: 0.10,
        };
        let calm_a = StrategyGenome::base("calm_a", "Calm A", MarketRegime::CalmLowVol, win);
        let calm_b = StrategyGenome::base("calm_b", "Calm B", MarketRegime::CalmLowVol, win);
        let mut panic_g =
            StrategyGenome::base("panic_gap", "Panic Gap", MarketRegime::PanicExtremeVol, win);
        panic_g.min_vol60_bps = Some(25.0);

        let mut outcomes = HashMap::new();
        outcomes.insert("tok_win".to_string(), 1.0);
        let mk_snap = |cid: &str, vol60: f64| MicroSnapshot {
            slot: 1_000,
            token_id: "tok_win".to_string(),
            condition_id: cid.to_string(),
            asset: "BTC".to_string(),
            is_up: true,
            time_left_sec: 120.0,
            best_bid: 0.50,
            best_ask: 0.51,
            mid: 0.505,
            obi: 0.1,
            obi_delta15: 0.0,
            mom_div_bps: 0.0,
            vol60_bps: vol60,
            sr5_bps: 0.0,
            sr15_bps: 0.0,
            sr30_bps: 0.0,
            s_open_bps: 0.0,
            drop25: 0.0,
            range25: 0.02,
            avg25: 0.50,
            btc_sr15_bps: 0.0,
            eth_sr15_bps: 0.0,
            sol_sr15_bps: 0.0,
            btc_open_bps: 0.0,
            aligned_fav_cnt: 0,
        };
        // 3 calm rounds + 1 panic round: calm_a and calm_b have 4x higher net PnL than panic_gap.
        let corpus = ParsedCorpus {
            snapshots: vec![
                mk_snap("c1", 10.0),
                mk_snap("c2", 10.0),
                mk_snap("c3", 10.0),
                mk_snap("c4", 30.0),
            ],
            outcomes,
            profile: CorpusProfile {
                corpus_path: "synthetic".to_string(),
                total_events: 4,
                rounds: 4,
                tokens: 1,
                settled_tokens: 1,
                snapshots: 4,
                regime_ticks: BTreeMap::new(),
            },
        };

        let genomes = vec![calm_a, calm_b, panic_g];
        let cal = ExecutionFrictionCalibration::default();
        // Without priority, tight max_total=2 picks calm_a and calm_b (max_per_regime=2).
        let baseline =
            select_diverse_candidates_with_friction(&genomes, &corpus, 1, 0.0, 2, 2, &cal);
        assert_eq!(baseline.len(), 2);
        assert!(
            baseline
                .iter()
                .all(|(g, _)| g.regime == MarketRegime::CalmLowVol)
        );

        // With PanicExtremeVol in priority_regimes, panic_gap is guaranteed a slot.
        let mut priority = HashSet::new();
        priority.insert(MarketRegime::PanicExtremeVol);
        let targeted = select_diverse_candidates_with_regime_gaps(
            &genomes, &corpus, 1, 0.0, 2, 2, &cal, &priority,
        );
        assert_eq!(targeted.len(), 2);
        assert!(targeted.iter().any(|(g, _)| g.id == "panic_gap"));
    }
}
