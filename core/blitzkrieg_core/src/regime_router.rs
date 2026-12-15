//! Bayesian HMM Regime Classifier, Strategy Portfolio Optimizer (up to 64x64
//! correlation matrix), and Real-Time Strategy Router.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Five data-driven market regimes replacing coarse 3-tier heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketRegimeState {
    QuietRange = 0,
    NormalFlow = 1,
    ElevatedVol = 2,
    TrendShock = 3,
    LiquidityStress = 4,
}

impl MarketRegimeState {
    pub const ALL: [MarketRegimeState; 5] = [
        Self::QuietRange,
        Self::NormalFlow,
        Self::ElevatedVol,
        Self::TrendShock,
        Self::LiquidityStress,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuietRange => "quiet_range",
            Self::NormalFlow => "normal_flow",
            Self::ElevatedVol => "elevated_vol",
            Self::TrendShock => "trend_shock",
            Self::LiquidityStress => "liquidity_stress",
        }
    }
}

/// Real-time microstructure feature vector fed into the HMM regime detector.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegimeObservation {
    /// Realized 1m volatility in basis points.
    pub vol_bps: f64,
    /// Absolute directional drift over 1m in basis points.
    pub abs_drift_bps: f64,
    /// Top-of-book bid-ask spread in cents.
    pub spread_cents: f64,
}

/// Online 5-state Gaussian-emission HMM forward filter with Bayesian posterior
/// tracking and empirical transition-matrix / stability estimation.
#[derive(Debug, Clone)]
pub struct HmmRegimeDetector {
    posteriors: [f64; 5],
    transition: [[f64; 5]; 5],
    /// State emission means `(vol_bps, abs_drift_bps, spread_cents)`.
    means: [[f64; 3]; 5],
    /// State emission standard deviations.
    stds: [[f64; 3]; 5],
    prev_state: Option<MarketRegimeState>,
    transition_counts: [[u64; 5]; 5],
    total_updates: u64,
    state_switches: u64,
}

impl Default for HmmRegimeDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl HmmRegimeDetector {
    pub fn new() -> Self {
        // Sticky Markov prior (0.84 self-transition, 0.04 to each other state).
        let mut transition = [[0.04; 5]; 5];
        for (i, row) in transition.iter_mut().enumerate() {
            row[i] = 0.84;
        }
        Self {
            posteriors: [0.20; 5],
            transition,
            means: [
                [4.0, 2.0, 1.0],   // QuietRange
                [12.0, 6.0, 2.0],  // NormalFlow
                [28.0, 14.0, 3.5], // ElevatedVol
                [55.0, 45.0, 5.0], // TrendShock
                [35.0, 18.0, 9.0], // LiquidityStress
            ],
            stds: [
                [4.0, 3.0, 0.8],
                [8.0, 6.0, 1.2],
                [14.0, 10.0, 1.8],
                [25.0, 20.0, 2.5],
                [20.0, 15.0, 3.0],
            ],
            prev_state: None,
            transition_counts: [[0; 5]; 5],
            total_updates: 0,
            state_switches: 0,
        }
    }

    /// Perform one Bayesian HMM forward update and return the MAP regime state.
    pub fn update(&mut self, obs: RegimeObservation) -> MarketRegimeState {
        let x = [obs.vol_bps, obs.abs_drift_bps, obs.spread_cents];
        let mut next = [0.0f64; 5];

        for (j, slot) in next.iter_mut().enumerate() {
            let mut prior_j = 0.0;
            for (i, &p_i) in self.posteriors.iter().enumerate() {
                prior_j += p_i * self.transition[i][j];
            }
            let log_lik = gaussian_log_likelihood(&x, &self.means[j], &self.stds[j]);
            *slot = prior_j.max(1e-12).ln() + log_lik;
        }

        // Log-sum-exp normalization for numerical stability.
        let max_log = next.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let mut sum = 0.0;
        for v in &mut next {
            *v = (*v - max_log).exp();
            sum += *v;
        }
        if sum > 0.0 {
            for v in &mut next {
                *v /= sum;
            }
        } else {
            next = [0.20; 5];
        }
        self.posteriors = next;

        let map_state = self.current_state();
        if let Some(prev) = self.prev_state {
            self.transition_counts[prev.index()][map_state.index()] += 1;
            if prev != map_state {
                self.state_switches += 1;
            }
        }
        self.prev_state = Some(map_state);
        self.total_updates += 1;
        map_state
    }

    pub fn current_state(&self) -> MarketRegimeState {
        let mut best_idx = 0usize;
        let mut best_p = self.posteriors[0];
        for (i, &p) in self.posteriors.iter().enumerate().skip(1) {
            if p > best_p {
                best_p = p;
                best_idx = i;
            }
        }
        MarketRegimeState::ALL[best_idx]
    }

    pub fn posteriors(&self) -> [f64; 5] {
        self.posteriors
    }

    /// Stability in `[0, 1]`: fraction of transitions that stayed in the same regime.
    pub fn stability(&self) -> f64 {
        if self.total_updates <= 1 {
            return 1.0;
        }
        let transitions = (self.total_updates - 1) as f64;
        (1.0 - self.state_switches as f64 / transitions).clamp(0.0, 1.0)
    }

    /// Empirical row-normalized 5x5 transition matrix.
    pub fn empirical_transition_matrix(&self) -> [[f64; 5]; 5] {
        let mut mat = [[0.0f64; 5]; 5];
        for (i, row) in self.transition_counts.iter().enumerate() {
            let total: u64 = row.iter().sum();
            if total > 0 {
                for (j, &c) in row.iter().enumerate() {
                    mat[i][j] = round4(c as f64 / total as f64);
                }
            }
        }
        mat
    }
}

fn gaussian_log_likelihood(x: &[f64; 3], mu: &[f64; 3], sigma: &[f64; 3]) -> f64 {
    let mut ll = 0.0;
    for k in 0..3 {
        let s = sigma[k].max(1e-3);
        let z = (x[k] - mu[k]) / s;
        ll += -0.5 * z * z - s.ln();
    }
    ll
}

/// Strategy return series input for portfolio optimization (supports 64x64+).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyReturnSeries {
    pub strategy_id: String,
    pub alpha_family: String,
    pub returns: Vec<f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioConfig {
    pub max_strategy_weight: f64,
    pub max_pairwise_corr: f64,
}

impl Default for PortfolioConfig {
    fn default() -> Self {
        Self {
            max_strategy_weight: 0.35,
            max_pairwise_corr: 0.70,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortfolioOptimizationResult {
    pub strategy_ids: Vec<String>,
    /// Full `N x N` Pearson correlation matrix.
    pub correlation_matrix: Vec<Vec<f64>>,
    /// Normalized portfolio weights summing to `1.0` (or `0.0` if no positive-EV strategies).
    pub weights: BTreeMap<String, f64>,
    pub family_exposure: BTreeMap<String, f64>,
    pub portfolio_sharpe: f64,
    pub portfolio_sortino: f64,
    pub portfolio_max_dd: f64,
    pub tail_cvar_95: f64,
}

/// Optimize strategy portfolio weights using correlation-penalized Sharpe /
/// inverse-volatility allocation while outputting the full `N x N` correlation
/// matrix and Alpha-family exposure breakdown.
pub fn optimize_strategy_portfolio(
    series: &[StrategyReturnSeries],
    cfg: PortfolioConfig,
) -> PortfolioOptimizationResult {
    let n = series.len();
    let strategy_ids: Vec<String> = series.iter().map(|s| s.strategy_id.clone()).collect();
    let mut corr = vec![vec![0.0f64; n]; n];

    for i in 0..n {
        corr[i][i] = 1.0;
        for j in (i + 1)..n {
            let c = pearson_corr(&series[i].returns, &series[j].returns);
            corr[i][j] = round4(c);
            corr[j][i] = round4(c);
        }
    }

    let mut raw_scores = vec![0.0f64; n];
    for (i, s) in series.iter().enumerate() {
        let (mu, sd) = mean_std(&s.returns);
        if mu <= 0.0 || sd <= 1e-12 {
            raw_scores[i] = 0.0;
            continue;
        }
        let sharpe = mu / sd;
        // Penalize strategies with high average positive correlation to peers.
        let mut avg_pos_corr = 0.0;
        let mut peers = 0usize;
        for (j, &c) in corr[i].iter().enumerate() {
            if i != j {
                avg_pos_corr += c.max(0.0);
                peers += 1;
            }
        }
        let corr_factor = if peers > 0 {
            let mean_c = avg_pos_corr / peers as f64;
            if mean_c > cfg.max_pairwise_corr {
                0.25
            } else {
                (1.0 - 0.5 * mean_c).max(0.25)
            }
        } else {
            1.0
        };
        raw_scores[i] = (sharpe / sd.max(1e-4)) * corr_factor;
    }

    let score_sum: f64 = raw_scores.iter().sum();
    let mut w_vec = vec![0.0f64; n];
    if score_sum > 0.0 {
        for (i, &sc) in raw_scores.iter().enumerate() {
            w_vec[i] = (sc / score_sum).min(cfg.max_strategy_weight);
        }
        let w_sum: f64 = w_vec.iter().sum();
        if w_sum > 0.0 {
            for w in &mut w_vec {
                *w /= w_sum;
            }
        }
    }

    let mut weights = BTreeMap::new();
    let mut family_exposure: BTreeMap<String, f64> = BTreeMap::new();
    for (i, s) in series.iter().enumerate() {
        let w = round4(w_vec[i]);
        weights.insert(s.strategy_id.clone(), w);
        *family_exposure.entry(s.alpha_family.clone()).or_insert(0.0) += w;
    }
    for v in family_exposure.values_mut() {
        *v = round4(*v);
    }

    // Compute aggregate portfolio return curve.
    let min_len = series.iter().map(|s| s.returns.len()).min().unwrap_or(0);
    let mut port_rets = Vec::with_capacity(min_len);
    for t in 0..min_len {
        let mut r = 0.0;
        for (i, s) in series.iter().enumerate() {
            r += w_vec[i] * s.returns[t];
        }
        port_rets.push(r);
    }

    let (p_mu, p_sd) = mean_std(&port_rets);
    let port_sharpe = if p_sd > 1e-12 { p_mu / p_sd } else { 0.0 };
    let down_sd = downside_std(&port_rets);
    let port_sortino = if down_sd > 1e-12 {
        p_mu / down_sd
    } else if p_mu > 0.0 {
        99.9
    } else {
        0.0
    };
    let port_dd = max_drawdown(&port_rets);
    let tail_cvar_95 = cvar_95(&port_rets);

    PortfolioOptimizationResult {
        strategy_ids,
        correlation_matrix: corr,
        weights,
        family_exposure,
        portfolio_sharpe: round4(port_sharpe),
        portfolio_sortino: round4(port_sortino),
        portfolio_max_dd: round4(port_dd),
        tail_cvar_95: round4(tail_cvar_95),
    }
}

/// Real-time routing action applied to a strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyRouteAction {
    EnableUpweight,
    EnableBase,
    Downweight,
    Disable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyRouteSpec {
    pub strategy_id: String,
    pub base_weight: f64,
    pub preferred_regimes: Vec<MarketRegimeState>,
    pub blocked_regimes: Vec<MarketRegimeState>,
    pub rolling_pf: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteDecision {
    pub strategy_id: String,
    pub action: StrategyRouteAction,
    pub effective_weight: f64,
    pub reason: String,
}

/// Dynamic Real-Time Strategy Router: enables, disables, upweights, or
/// downweights strategies based on the active HMM regime and live PF health.
pub fn route_strategies_for_regime(
    regime: MarketRegimeState,
    specs: &[StrategyRouteSpec],
) -> Vec<RouteDecision> {
    let mut raw: Vec<(String, StrategyRouteAction, f64, String)> = Vec::with_capacity(specs.len());

    for s in specs {
        if s.rolling_pf <= 1.0 {
            raw.push((
                s.strategy_id.clone(),
                StrategyRouteAction::Disable,
                0.0,
                format!("rolling PF {:.2} <= 1.0", s.rolling_pf),
            ));
        } else if s.blocked_regimes.contains(&regime) {
            raw.push((
                s.strategy_id.clone(),
                StrategyRouteAction::Disable,
                0.0,
                format!("blocked in regime {}", regime.as_str()),
            ));
        } else if s.preferred_regimes.contains(&regime) {
            raw.push((
                s.strategy_id.clone(),
                StrategyRouteAction::EnableUpweight,
                (s.base_weight * 1.35).max(0.0),
                format!("upweighted in preferred regime {}", regime.as_str()),
            ));
        } else if matches!(
            regime,
            MarketRegimeState::ElevatedVol | MarketRegimeState::LiquidityStress
        ) {
            raw.push((
                s.strategy_id.clone(),
                StrategyRouteAction::Downweight,
                (s.base_weight * 0.50).max(0.0),
                format!("downweighted in stressed regime {}", regime.as_str()),
            ));
        } else {
            raw.push((
                s.strategy_id.clone(),
                StrategyRouteAction::EnableBase,
                s.base_weight.max(0.0),
                format!("active base weight in {}", regime.as_str()),
            ));
        }
    }

    let total_w: f64 = raw.iter().map(|r| r.2).sum();
    raw.into_iter()
        .map(|(strategy_id, action, w, reason)| RouteDecision {
            strategy_id,
            action,
            effective_weight: if total_w > 0.0 {
                round4(w / total_w)
            } else {
                0.0
            },
            reason,
        })
        .collect()
}

fn mean_std(xs: &[f64]) -> (f64, f64) {
    if xs.is_empty() {
        return (0.0, 0.0);
    }
    let n = xs.len() as f64;
    let mu = xs.iter().sum::<f64>() / n;
    let var = xs.iter().map(|x| (x - mu).powi(2)).sum::<f64>() / n;
    (mu, var.sqrt())
}

fn downside_std(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let var = xs
        .iter()
        .map(|&x| if x < 0.0 { x * x } else { 0.0 })
        .sum::<f64>()
        / xs.len() as f64;
    var.sqrt()
}

fn pearson_corr(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    if n < 2 {
        return 0.0;
    }
    let (ma, sa) = mean_std(&a[..n]);
    let (mb, sb) = mean_std(&b[..n]);
    if sa <= 1e-12 || sb <= 1e-12 {
        return 0.0;
    }
    let cov: f64 = a[..n]
        .iter()
        .zip(&b[..n])
        .map(|(&x, &y)| (x - ma) * (y - mb))
        .sum::<f64>()
        / n as f64;
    (cov / (sa * sb)).clamp(-1.0, 1.0)
}

fn max_drawdown(xs: &[f64]) -> f64 {
    let mut eq = 0.0;
    let mut peak = 0.0;
    let mut dd = 0.0;
    for &r in xs {
        eq += r;
        if eq > peak {
            peak = eq;
        }
        let cur = peak - eq;
        if cur > dd {
            dd = cur;
        }
    }
    dd
}

fn cvar_95(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let mut sorted = xs.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let tail_n = ((sorted.len() as f64) * 0.05).ceil().max(1.0) as usize;
    sorted.iter().take(tail_n).sum::<f64>() / tail_n as f64
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmm_regime_detector_transitions_from_quiet_to_trend_shock_and_tracks_stability() {
        let mut hmm = HmmRegimeDetector::new();
        for _ in 0..5 {
            hmm.update(RegimeObservation {
                vol_bps: 3.5,
                abs_drift_bps: 1.5,
                spread_cents: 1.0,
            });
        }
        assert_eq!(hmm.current_state(), MarketRegimeState::QuietRange);

        for _ in 0..5 {
            hmm.update(RegimeObservation {
                vol_bps: 60.0,
                abs_drift_bps: 50.0,
                spread_cents: 5.0,
            });
        }
        assert_eq!(hmm.current_state(), MarketRegimeState::TrendShock);
        assert!(hmm.stability() > 0.70);
    }

    #[test]
    fn portfolio_optimizer_computes_correlation_matrix_and_penalizes_redundant_strategies() {
        let series = vec![
            StrategyReturnSeries {
                strategy_id: "alpha_a".into(),
                alpha_family: "obi".into(),
                returns: vec![0.02, -0.005, 0.015, 0.01, -0.004, 0.018],
            },
            StrategyReturnSeries {
                strategy_id: "alpha_b".into(),
                alpha_family: "mean_reversion".into(),
                returns: vec![-0.003, 0.022, 0.004, 0.016, 0.012, -0.002],
            },
            StrategyReturnSeries {
                strategy_id: "loser".into(),
                alpha_family: "momentum".into(),
                returns: vec![-0.02, -0.01, -0.015, 0.002, -0.01, -0.005],
            },
        ];

        let res = optimize_strategy_portfolio(&series, PortfolioConfig::default());
        assert_eq!(res.correlation_matrix.len(), 3);
        assert_eq!(res.weights["loser"], 0.0);
        assert!(res.weights["alpha_a"] > 0.0 && res.weights["alpha_b"] > 0.0);
        assert!(res.portfolio_sharpe > 0.0);
    }

    #[test]
    fn realtime_router_disables_blocked_and_decayed_strategies_and_upweights_preferred() {
        let specs = vec![
            StrategyRouteSpec {
                strategy_id: "mm_passive".into(),
                base_weight: 0.5,
                preferred_regimes: vec![MarketRegimeState::QuietRange],
                blocked_regimes: vec![MarketRegimeState::TrendShock],
                rolling_pf: 1.35,
            },
            StrategyRouteSpec {
                strategy_id: "trend_taker".into(),
                base_weight: 0.5,
                preferred_regimes: vec![MarketRegimeState::TrendShock],
                blocked_regimes: vec![MarketRegimeState::QuietRange],
                rolling_pf: 1.40,
            },
            StrategyRouteSpec {
                strategy_id: "decayed".into(),
                base_weight: 0.5,
                preferred_regimes: vec![MarketRegimeState::TrendShock],
                blocked_regimes: vec![],
                rolling_pf: 0.92,
            },
        ];

        let decisions = route_strategies_for_regime(MarketRegimeState::TrendShock, &specs);
        assert_eq!(decisions[0].action, StrategyRouteAction::Disable);
        assert_eq!(decisions[1].action, StrategyRouteAction::EnableUpweight);
        assert!((decisions[1].effective_weight - 1.0).abs() < 1e-6);
        assert_eq!(decisions[2].action, StrategyRouteAction::Disable);
    }
}
