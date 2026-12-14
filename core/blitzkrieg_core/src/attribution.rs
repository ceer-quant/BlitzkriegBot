//! Unified strategy EV attribution & return correlation matrix (v0.4.5 Step 1).
//!
//! # Single Source of Truth
//! Every per-strategy EV figure across the kernel, statistical lifecycle gate,
//! and IPC/reporting surfaces MUST flow through [`compute_strategy_ev`].
//! No UI, report, or lifecycle module may re-implement EV arithmetic.
//!
//! # Provenance & Honesty
//! - Source table: SQLite `trades` (`TradeRecord`).
//! - Unverified fallback/reconciled rows (`source == "fallback"` or `"reconciled"`)
//!   are tracked separately in `unverified_trades` / `unverified_net_pnl_usd` and
//!   never mixed into verified EV or correlation calculations.
//! - Slippage is computed ONLY when `market_price_at_entry > 0` (or
//!   `market_price_at_exit > 0`); missing reference prices are reported as
//!   `None` ("unknown") and counted in `unknown_slippage_trades` rather than
//!   faked as zero.
//! - Pairwise daily-return correlation requires at least `min_window_trades`
//!   verified trades per strategy (default `200`) and at least 3 overlapping
//!   UTC days with non-zero variance; otherwise `pearson_r` is `None` ("unknown").

use crate::position::utc_day_index;
use crate::trade::TradeRecord;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Default minimum verified trades per strategy for the rolling correlation window.
pub const DEFAULT_CORRELATION_WINDOW_TRADES: usize = 200;

/// Pairwise Pearson correlation threshold above which two strategies are flagged
/// as pseudo-diversified ("伪分散").
pub const PSEUDO_DIVERSIFIED_THRESHOLD: f64 = 0.70;

/// Minimum overlapping UTC trading days required to compute Pearson correlation.
pub const MIN_CORRELATION_OVERLAP_DAYS: usize = 3;

/// Returns true when a trade's exit price was not confirmed by a venue verdict.
pub fn is_unverified_trade(t: &TradeRecord) -> bool {
    let s = t.source.trim();
    s.eq_ignore_ascii_case("fallback") || s.eq_ignore_ascii_case("reconciled")
}

/// Traceable per-trade evidence row pointing back to `trades.id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyTradeTrace {
    pub trade_id: String,
    pub condition_id: String,
    pub account_id: String,
    pub venue: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub price_source: String,
    pub exit_reason: String,
    #[serde(with = "crate::decimal")]
    pub gross_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub fees_usd: Decimal,
    /// Realized execution slippage in USD (`entry_slip + exit_slip`, positive = cost).
    /// `None` when market reference price was not recorded ("unknown").
    #[serde(with = "crate::decimal::opt")]
    pub slippage_usd: Option<Decimal>,
    #[serde(with = "crate::decimal")]
    pub net_pnl_usd: Decimal,
    pub exited_at_ms: i64,
    pub verified: bool,
}

/// Unified per-strategy EV attribution report (unique truth source).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyEvReport {
    pub strategy: String,
    /// Provenance table/stream name ("trades").
    pub source_table: String,
    pub total_trades: u64,
    pub verified_trades: u64,
    pub unverified_trades: u64,
    #[serde(with = "crate::decimal")]
    pub gross_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub fees_usd: Decimal,
    /// Sum of traceable execution slippage across verified trades where reference
    /// market prices were recorded.
    #[serde(with = "crate::decimal")]
    pub known_slippage_usd: Decimal,
    /// Count of verified trades missing a market reference price for slippage.
    pub unknown_slippage_trades: u64,
    /// Verified net PnL attributable to binary settlement / merge exits.
    #[serde(with = "crate::decimal")]
    pub settlement_pnl_usd: Decimal,
    /// Verified net PnL attributable to mid-round exits (TP/SL/trailing/etc.).
    #[serde(with = "crate::decimal")]
    pub mid_round_exit_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub total_net_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub verified_net_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub unverified_net_pnl_usd: Decimal,
    /// Mean verified net PnL per trade (`verified_net_pnl_usd / verified_trades`).
    /// `None` ("unknown") when `verified_trades == 0`.
    #[serde(with = "crate::decimal::opt")]
    pub net_ev_per_trade_usd: Option<Decimal>,
    /// Empirical 99th-percentile single-trade loss in USD (positive magnitude,
    /// e.g. `4.50` means 99% of trades lost <= `$4.50`, `0` when all trades won).
    /// `None` ("unknown") when `verified_trades == 0`.
    #[serde(with = "crate::decimal::opt")]
    pub p99_single_loss_usd: Option<Decimal>,
    #[serde(with = "crate::decimal")]
    pub verified_max_drawdown_usd: Decimal,
    /// Exact trade-level ledger traces for drill-down auditability.
    pub traces: Vec<StrategyTradeTrace>,
}

/// Compute traceable slippage in USD for a single trade.
/// Returns `None` ("unknown") if neither entry nor exit carries a positive
/// market reference price.
fn trade_slippage_usd(t: &TradeRecord) -> Option<Decimal> {
    let mut known = false;
    let mut slip = Decimal::ZERO;
    if t.market_price_at_entry > Decimal::ZERO && t.shares > Decimal::ZERO {
        // Buying above reference market price is positive slippage cost.
        slip += (t.entry_price - t.market_price_at_entry) * t.shares;
        known = true;
    }
    let is_settlement = t.exit_reason.eq_ignore_ascii_case("settlement")
        || t.exit_reason.eq_ignore_ascii_case("merge");
    if !is_settlement && t.market_price_at_exit > Decimal::ZERO && t.shares > Decimal::ZERO {
        // Selling below reference market price is positive slippage cost.
        slip += (t.market_price_at_exit - t.exit_price) * t.shares;
        known = true;
    }
    known.then_some(slip)
}

/// Empirical P99 single-trade loss magnitude (USD >= 0) over `verified_pnls`.
/// Returns `None` when `verified_pnls` is empty.
pub fn empirical_p99_single_loss(verified_pnls: &[Decimal]) -> Option<Decimal> {
    if verified_pnls.is_empty() {
        return None;
    }
    let mut losses: Vec<Decimal> = verified_pnls
        .iter()
        .map(|&p| if p < Decimal::ZERO { -p } else { Decimal::ZERO })
        .collect();
    losses.sort();
    // Nearest-rank 99th percentile: ceil(0.99 * n) - 1, clamped to [0, n - 1].
    let n = losses.len();
    let idx = ((99 * n).div_ceil(100)).saturating_sub(1).min(n - 1);
    Some(losses[idx])
}

/// Single-source-of-truth per-strategy EV attribution over `trades`.
pub fn compute_strategy_ev(trades: &[TradeRecord]) -> Vec<StrategyEvReport> {
    let mut grouped: BTreeMap<String, Vec<&TradeRecord>> = BTreeMap::new();
    for t in trades {
        let name = t.strategy.trim();
        let key = if name.is_empty() {
            "undeclared".to_string()
        } else {
            name.to_string()
        };
        grouped.entry(key).or_default().push(t);
    }

    let mut out = Vec::with_capacity(grouped.len());
    for (strategy, mut rows) in grouped {
        rows.sort_by_key(|r| (r.exit_time, r.id.as_str()));

        let mut total_trades = 0u64;
        let mut verified_trades = 0u64;
        let mut unverified_trades = 0u64;
        let mut gross_pnl = Decimal::ZERO;
        let mut fees = Decimal::ZERO;
        let mut known_slippage = Decimal::ZERO;
        let mut unknown_slippage_trades = 0u64;
        let mut settlement_pnl = Decimal::ZERO;
        let mut mid_round_pnl = Decimal::ZERO;
        let mut total_net = Decimal::ZERO;
        let mut verified_net = Decimal::ZERO;
        let mut unverified_net = Decimal::ZERO;

        let mut verified_pnls = Vec::new();
        let mut equity = Decimal::ZERO;
        let mut peak = Decimal::ZERO;
        let mut max_dd = Decimal::ZERO;
        let mut traces = Vec::with_capacity(rows.len());

        for t in rows {
            let verified = !is_unverified_trade(t);
            let slip = trade_slippage_usd(t);
            total_trades += 1;
            gross_pnl += t.gross_pnl_usd;
            fees += t.fees_usd;
            total_net += t.net_pnl_usd;

            if verified {
                verified_trades += 1;
                verified_net += t.net_pnl_usd;
                verified_pnls.push(t.net_pnl_usd);

                match slip {
                    Some(s) => known_slippage += s,
                    None => unknown_slippage_trades += 1,
                }
                if t.exit_reason.eq_ignore_ascii_case("settlement")
                    || t.exit_reason.eq_ignore_ascii_case("merge")
                {
                    settlement_pnl += t.net_pnl_usd;
                } else {
                    mid_round_pnl += t.net_pnl_usd;
                }

                equity += t.net_pnl_usd;
                if equity > peak {
                    peak = equity;
                }
                let dd = peak - equity;
                if dd > max_dd {
                    max_dd = dd;
                }
            } else {
                unverified_trades += 1;
                unverified_net += t.net_pnl_usd;
            }

            traces.push(StrategyTradeTrace {
                trade_id: t.id.clone(),
                condition_id: t.condition_id.clone(),
                account_id: t.account_id.as_str().to_string(),
                venue: t.venue.clone(),
                source: t.source.clone(),
                price_source: t.price_source.clone(),
                exit_reason: t.exit_reason.clone(),
                gross_pnl_usd: t.gross_pnl_usd,
                fees_usd: t.fees_usd,
                slippage_usd: slip,
                net_pnl_usd: t.net_pnl_usd,
                exited_at_ms: t.exit_time,
                verified,
            });
        }

        let net_ev_per_trade_usd = if verified_trades > 0 {
            Some(verified_net / Decimal::from(verified_trades))
        } else {
            None
        };
        let p99_single_loss_usd = empirical_p99_single_loss(&verified_pnls);

        out.push(StrategyEvReport {
            strategy,
            source_table: "trades".to_string(),
            total_trades,
            verified_trades,
            unverified_trades,
            gross_pnl_usd: gross_pnl,
            fees_usd: fees,
            known_slippage_usd: known_slippage,
            unknown_slippage_trades,
            settlement_pnl_usd: settlement_pnl,
            mid_round_exit_pnl_usd: mid_round_pnl,
            total_net_pnl_usd: total_net,
            verified_net_pnl_usd: verified_net,
            unverified_net_pnl_usd: unverified_net,
            net_ev_per_trade_usd,
            p99_single_loss_usd,
            verified_max_drawdown_usd: max_dd,
            traces,
        });
    }

    out
}

/// Pairwise daily-return correlation entry between two strategies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrelationPair {
    pub strategy_a: String,
    pub strategy_b: String,
    pub sample_trades_a: usize,
    pub sample_trades_b: usize,
    pub overlapping_days: usize,
    /// Pearson r in `[-1.0, 1.0]`, or `None` ("unknown") when insufficient
    /// sample depth / overlap or zero variance.
    pub pearson_r: Option<f64>,
    /// True when `pearson_r > 0.70` ("伪分散").
    pub pseudo_diversified: bool,
    /// `"ok"` | `"insufficient_sample"` | `"insufficient_overlap"` | `"zero_variance"`.
    pub status: String,
}

/// Full rolling strategy daily-return correlation matrix report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrelationMatrixReport {
    pub source_table: String,
    pub window_trades: usize,
    pub pseudo_diversified_threshold: f64,
    pub strategies: Vec<String>,
    pub pairs: Vec<CorrelationPair>,
    pub pseudo_diversified_count: usize,
}

fn pearson_correlation(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let n = xs.len();
    if n < MIN_CORRELATION_OVERLAP_DAYS || n != ys.len() {
        return None;
    }
    let nf = n as f64;
    let mean_x = xs.iter().sum::<f64>() / nf;
    let mean_y = ys.iter().sum::<f64>() / nf;
    let mut cov = 0.0;
    let mut var_x = 0.0;
    let mut var_y = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mean_x;
        let dy = y - mean_y;
        cov += dx * dy;
        var_x += dx * dx;
        var_y += dy * dy;
    }
    let denom = (var_x * var_y).sqrt();
    if denom <= 1e-12 {
        return None;
    }
    Some((cov / denom).clamp(-1.0, 1.0))
}

/// Compute pairwise rolling daily-return Pearson correlation across strategies
/// using only verified trades from the `trades` table.
///
/// Each strategy uses its most recent `min_window_trades` verified trades. Any
/// strategy with fewer than `min_window_trades` verified trades yields
/// `pearson_r = None` (`status = "insufficient_sample"`), never fabricated `0.0`.
pub fn compute_strategy_correlation_matrix(
    trades: &[TradeRecord],
    min_window_trades: usize,
) -> CorrelationMatrixReport {
    let window = min_window_trades.max(1);
    let mut by_strategy: BTreeMap<String, Vec<&TradeRecord>> = BTreeMap::new();
    for t in trades {
        if is_unverified_trade(t) {
            continue;
        }
        let name = t.strategy.trim();
        let key = if name.is_empty() {
            "undeclared".to_string()
        } else {
            name.to_string()
        };
        by_strategy.entry(key).or_default().push(t);
    }

    let strategies: Vec<String> = by_strategy.keys().cloned().collect();
    let mut daily_by_strategy: BTreeMap<String, (usize, BTreeMap<i64, f64>)> = BTreeMap::new();
    for (strat, mut rows) in by_strategy {
        rows.sort_by_key(|r| (r.exit_time, r.id.as_str()));
        let total_verified = rows.len();
        let slice = if total_verified > window {
            &rows[total_verified - window..]
        } else {
            &rows[..]
        };
        let mut daily: BTreeMap<i64, f64> = BTreeMap::new();
        for t in slice {
            let day = utc_day_index(t.exit_time);
            let v = t.net_pnl_usd.to_f64().unwrap_or(0.0);
            *daily.entry(day).or_insert(0.0) += v;
        }
        daily_by_strategy.insert(strat, (total_verified, daily));
    }

    let mut pairs = Vec::new();
    let mut pseudo_diversified_count = 0usize;
    for i in 0..strategies.len() {
        for j in (i + 1)..strategies.len() {
            let sa = &strategies[i];
            let sb = &strategies[j];
            let (na, da) = &daily_by_strategy[sa];
            let (nb, db) = &daily_by_strategy[sb];

            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for (&day, &va) in da {
                if let Some(&vb) = db.get(&day) {
                    xs.push(va);
                    ys.push(vb);
                }
            }
            let overlap = xs.len();

            let (pearson_r, status) = if *na < window || *nb < window {
                (None, "insufficient_sample".to_string())
            } else if overlap < MIN_CORRELATION_OVERLAP_DAYS {
                (None, "insufficient_overlap".to_string())
            } else {
                match pearson_correlation(&xs, &ys) {
                    Some(r) => (Some((r * 10_000.0).round() / 10_000.0), "ok".to_string()),
                    None => (None, "zero_variance".to_string()),
                }
            };

            let pseudo_diversified = pearson_r.is_some_and(|r| r > PSEUDO_DIVERSIFIED_THRESHOLD);
            if pseudo_diversified {
                pseudo_diversified_count += 1;
            }
            pairs.push(CorrelationPair {
                strategy_a: sa.clone(),
                strategy_b: sb.clone(),
                sample_trades_a: *na,
                sample_trades_b: *nb,
                overlapping_days: overlap,
                pearson_r,
                pseudo_diversified,
                status,
            });
        }
    }

    CorrelationMatrixReport {
        source_table: "trades".to_string(),
        window_trades: window,
        pseudo_diversified_threshold: PSEUDO_DIVERSIFIED_THRESHOLD,
        strategies,
        pairs,
        pseudo_diversified_count,
    }
}

/// Canonical order-independent lookup key for a pair of strategies.
pub fn canonical_strategy_pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Minimum overlapping intraday buckets (hourly or 5m round slots) required before
/// a live intraday correlation estimate can engage Kelly correlation discounting.
pub const MIN_LIVE_CORRELATION_OVERLAP_BUCKETS: usize = 6;
/// Minimum floor for the portfolio correlation sizing discount (`1 / sqrt(N_eff)`).
pub const MIN_PORTFOLIO_CORRELATION_SCALE: Decimal = rust_decimal_macros::dec!(0.35);

/// Compute live pairwise positive return correlations (`r > PSEUDO_DIVERSIFIED_THRESHOLD`)
/// from each strategy's rolling verified closed trades.
///
/// Resolution hierarchy per pair:
/// 1. UTC daily PnL buckets when both strategies have `>= 10` verified trades and
///    at least `MIN_CORRELATION_OVERLAP_DAYS` (3) overlapping days.
/// 2. UTC hourly PnL buckets when at least `MIN_LIVE_CORRELATION_OVERLAP_BUCKETS` (6)
///    overlapping hours exist.
/// 3. 5-minute round-slot PnL buckets when at least `MIN_LIVE_CORRELATION_OVERLAP_BUCKETS`
///    overlapping 5m windows exist.
///
/// Only pairs exceeding `PSEUDO_DIVERSIFIED_THRESHOLD` (`0.70`) are returned so
/// `apply_tiered_quant_sizing` performs an O(k) lookup over active same-direction peers.
pub fn compute_strategy_live_correlation_pairs(
    trades_by_strategy: &std::collections::HashMap<String, std::collections::VecDeque<TradeRecord>>,
) -> std::collections::HashMap<(String, String), f64> {
    struct StrategyBuckets {
        verified_count: usize,
        daily: BTreeMap<i64, f64>,
        hourly: BTreeMap<i64, f64>,
        slot5m: BTreeMap<i64, f64>,
    }

    let mut per_strat: BTreeMap<String, StrategyBuckets> = BTreeMap::new();
    for (strat, hist) in trades_by_strategy {
        let name = strat.trim();
        if name.is_empty() {
            continue;
        }
        let mut sb = StrategyBuckets {
            verified_count: 0,
            daily: BTreeMap::new(),
            hourly: BTreeMap::new(),
            slot5m: BTreeMap::new(),
        };
        for t in hist {
            if is_unverified_trade(t) {
                continue;
            }
            let pnl = t.net_pnl_usd.to_f64().unwrap_or(0.0);
            sb.verified_count += 1;
            *sb.daily.entry(utc_day_index(t.exit_time)).or_insert(0.0) += pnl;
            *sb.hourly
                .entry(t.exit_time.div_euclid(3_600_000))
                .or_insert(0.0) += pnl;
            *sb.slot5m
                .entry(t.exit_time.div_euclid(300_000))
                .or_insert(0.0) += pnl;
        }
        if sb.verified_count >= MIN_LIVE_CORRELATION_OVERLAP_BUCKETS {
            per_strat.insert(name.to_string(), sb);
        }
    }

    let overlap_corr =
        |a: &BTreeMap<i64, f64>, b: &BTreeMap<i64, f64>, min_overlap: usize| -> Option<f64> {
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for (&bucket, &va) in a {
                if let Some(&vb) = b.get(&bucket) {
                    xs.push(va);
                    ys.push(vb);
                }
            }
            if xs.len() < min_overlap {
                return None;
            }
            pearson_correlation(&xs, &ys)
        };

    let names: Vec<String> = per_strat.keys().cloned().collect();
    let mut out = std::collections::HashMap::new();
    for i in 0..names.len() {
        for j in (i + 1)..names.len() {
            let sa = &names[i];
            let sb = &names[j];
            let ba = &per_strat[sa];
            let bb = &per_strat[sb];

            let corr = if ba.verified_count >= 10 && bb.verified_count >= 10 {
                overlap_corr(&ba.daily, &bb.daily, MIN_CORRELATION_OVERLAP_DAYS)
            } else {
                None
            }
            .or_else(|| overlap_corr(&ba.hourly, &bb.hourly, MIN_LIVE_CORRELATION_OVERLAP_BUCKETS))
            .or_else(|| overlap_corr(&ba.slot5m, &bb.slot5m, MIN_LIVE_CORRELATION_OVERLAP_BUCKETS));

            if let Some(r) = corr
                && r > PSEUDO_DIVERSIFIED_THRESHOLD
            {
                let rounded = (r.clamp(0.0, 1.0) * 10_000.0).round() / 10_000.0;
                out.insert(canonical_strategy_pair(sa, sb), rounded);
            }
        }
    }
    out
}

/// Compute the portfolio correlation Kelly discount `(scale, has_correlated_peers)` for
/// `candidate_strategy` given sibling strategies currently holding same-direction open
/// exposure or resting opening BUY orders.
///
/// Using effective independent bet count `N_eff = 1 + sum_{j: r_{ij} > 0.70} r_{ij}`,
/// scales size by `1 / sqrt(N_eff)` floored at `MIN_PORTFOLIO_CORRELATION_SCALE` (`0.35`)
/// and signals callers to cap upward Kelly tilt at `<= 1.0x` so correlated strategies
/// never stack duplicate leverage onto the same underlying directional risk.
pub fn portfolio_correlation_scale(
    candidate_strategy: &str,
    active_same_dir_peers: &[String],
    corr_pairs: &std::collections::HashMap<(String, String), f64>,
) -> (Decimal, bool) {
    if active_same_dir_peers.is_empty() || corr_pairs.is_empty() {
        return (Decimal::ONE, false);
    }
    let mut seen = std::collections::HashSet::new();
    let mut sum_r = 0.0_f64;
    for peer in active_same_dir_peers {
        if peer == candidate_strategy || !seen.insert(peer.as_str()) {
            continue;
        }
        let key = canonical_strategy_pair(candidate_strategy, peer);
        if let Some(&r) = corr_pairs.get(&key)
            && r > PSEUDO_DIVERSIFIED_THRESHOLD
        {
            sum_r += r.clamp(0.0, 1.0);
        }
    }
    if sum_r <= 0.0 {
        return (Decimal::ONE, false);
    }
    let n_eff = 1.0 + sum_r;
    let raw = (1.0 / n_eff.sqrt()).clamp(0.35, 1.0);
    let dec_scale = rust_decimal::prelude::FromPrimitive::from_f64(raw)
        .map(|d: Decimal| d.round_dp(4))
        .unwrap_or(MIN_PORTFOLIO_CORRELATION_SCALE)
        .clamp(MIN_PORTFOLIO_CORRELATION_SCALE, Decimal::ONE);
    (dec_scale, true)
}

/// Conservative intraday spot-beta prior across correlated crypto up/down markets
/// (BTC, ETH, SOL, XRP) used when stacking same-direction directional exposure
/// across distinct assets on the same account.
pub const CRYPTO_CROSS_ASSET_BETA: f64 = 0.75;
/// Floor for the cross-asset same-direction concentration sizing discount.
pub const MIN_CROSS_ASSET_DIRECTIONAL_SCALE: Decimal = rust_decimal_macros::dec!(0.45);

/// Compute the cross-asset same-direction concentration Kelly discount
/// `(scale, has_correlated_assets)` for `candidate_asset` given other assets
/// currently holding same-direction directional open positions or resting
/// opening BUY orders on the same account.
///
/// Using effective independent bet count `N_eff = 1 + CRYPTO_CROSS_ASSET_BETA * k`
/// where `k` is the number of distinct other same-direction assets (case-insensitive),
/// scales size by `1 / sqrt(N_eff)` floored at `MIN_CROSS_ASSET_DIRECTIONAL_SCALE` (`0.45`)
/// and signals callers to cap upward Kelly tilt at `<= 1.0x`. Single-asset entries
/// (`k == 0`) receive `(1.0, false)` with zero penalty.
pub fn cross_asset_directional_scale(
    candidate_asset: &str,
    active_same_dir_assets: &[String],
) -> (Decimal, bool) {
    if active_same_dir_assets.is_empty() {
        return (Decimal::ONE, false);
    }
    let cand = candidate_asset.trim().to_ascii_uppercase();
    let mut distinct = std::collections::HashSet::new();
    for asset in active_same_dir_assets {
        let norm = asset.trim().to_ascii_uppercase();
        if norm.is_empty() || norm == cand {
            continue;
        }
        distinct.insert(norm);
    }
    if distinct.is_empty() {
        return (Decimal::ONE, false);
    }
    let n_eff = 1.0 + CRYPTO_CROSS_ASSET_BETA * (distinct.len() as f64);
    let raw = (1.0 / n_eff.sqrt()).clamp(0.45, 1.0);
    let dec_scale = rust_decimal::prelude::FromPrimitive::from_f64(raw)
        .map(|d: Decimal| d.round_dp(4))
        .unwrap_or(MIN_CROSS_ASSET_DIRECTIONAL_SCALE)
        .clamp(MIN_CROSS_ASSET_DIRECTIONAL_SCALE, Decimal::ONE);
    (dec_scale, true)
}

/// Compute the unified directional concentration Kelly discount
/// `(scale, has_concentrated_peers)` combining:
/// - `same_asset_peers`: number of distinct *other* directional strategies already
///   holding active same-direction exposure on `candidate_asset` (`beta = 1.00`), and
/// - `active_same_dir_assets`: distinct *other* assets holding active same-direction
///   directional exposure (`beta = CRYPTO_CROSS_ASSET_BETA = 0.75`).
///
/// Using `N_eff = 1 + 1.0 * same_asset_peers + 0.75 * k_other_assets`, scales size
/// by `1 / sqrt(N_eff)` floored at `MIN_PORTFOLIO_CORRELATION_SCALE` (`0.35`) when
/// same-asset stacking is present (or `MIN_CROSS_ASSET_DIRECTIONAL_SCALE` = `0.45`
/// for cross-asset-only stacking) and signals callers to cap upward Kelly tilt at
/// `<= 1.0x`. Single-asset, single-strategy entries receive `(1.0, false)`.
pub fn directional_concentration_scale(
    candidate_asset: &str,
    same_asset_peers: usize,
    active_same_dir_assets: &[String],
) -> (Decimal, bool) {
    let cand = candidate_asset.trim().to_ascii_uppercase();
    let mut distinct_other = std::collections::HashSet::new();
    for asset in active_same_dir_assets {
        let norm = asset.trim().to_ascii_uppercase();
        if norm.is_empty() || norm == cand {
            continue;
        }
        distinct_other.insert(norm);
    }
    if same_asset_peers == 0 && distinct_other.is_empty() {
        return (Decimal::ONE, false);
    }
    let floor = if same_asset_peers > 0 {
        MIN_PORTFOLIO_CORRELATION_SCALE
    } else {
        MIN_CROSS_ASSET_DIRECTIONAL_SCALE
    };
    let floor_f = floor.to_f64().unwrap_or(0.35);
    let n_eff =
        1.0 + (same_asset_peers as f64) + CRYPTO_CROSS_ASSET_BETA * (distinct_other.len() as f64);
    let raw = (1.0 / n_eff.sqrt()).clamp(floor_f, 1.0);
    let dec_scale = rust_decimal::prelude::FromPrimitive::from_f64(raw)
        .map(|d: Decimal| d.round_dp(4))
        .unwrap_or(floor)
        .clamp(floor, Decimal::ONE);
    (dec_scale, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::position::DAY_MS;
    use blitzkrieg_market_api::default_account_id;
    use rust_decimal_macros::dec;

    fn mk_trade(
        id: &str,
        strategy: &str,
        net_pnl: Decimal,
        fees: Decimal,
        exit_time: i64,
        exit_reason: &str,
        source: &str,
    ) -> TradeRecord {
        TradeRecord {
            id: id.into(),
            strategy: strategy.into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: format!("tok-{id}"),
            condition_id: format!("cond-{id}"),
            account_id: default_account_id(),
            entry_price: dec!(0.52),
            exit_price: dec!(1.00),
            shares: dec!(10),
            cost_usd: dec!(5.20),
            gross_pnl_usd: net_pnl + fees,
            entry_fee_pct: dec!(0),
            exit_fee_pct: dec!(0),
            fees_usd: fees,
            net_pnl_usd: net_pnl,
            net_pnl_pct: dec!(10),
            hold_time_sec: 120,
            entry_time: exit_time - 120_000,
            exit_time,
            exit_reason: exit_reason.into(),
            was_maker_entry: true,
            was_maker_exit: true,
            market_price_at_entry: dec!(0.50),
            market_price_at_exit: dec!(1.00),
            high_pnl_pct: dec!(20),
            low_pnl_pct: dec!(-5),
            venue: "polymarket".into(),
            source: source.into(),
            original_fallback_price: None,
            price_source: String::new(),
        }
    }

    #[test]
    fn ev_ledger_splits_settlement_fees_slippage_p99_and_excludes_unverified() {
        let t0 = 1_700_000_000_000i64;
        let mut trades = Vec::new();
        for i in 0..100 {
            let pnl = if i == 99 {
                dec!(-8.50)
            } else if i % 10 == 0 {
                dec!(-2.00)
            } else {
                dec!(1.20)
            };
            trades.push(mk_trade(
                &format!("t-{i}"),
                "alpha_maker",
                pnl,
                dec!(0.05),
                t0 + i * 60_000,
                if i % 2 == 0 {
                    "settlement"
                } else {
                    "take_profit"
                },
                "venue",
            ));
        }
        // Unverified fallback trade must NOT pollute verified EV or P99.
        trades.push(mk_trade(
            "fb-1",
            "alpha_maker",
            dec!(-99.0),
            dec!(0),
            t0 + 200 * 60_000,
            "unverifiable_expiry",
            "fallback",
        ));

        let reports = compute_strategy_ev(&trades);
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert_eq!(r.source_table, "trades");
        assert_eq!(r.total_trades, 101);
        assert_eq!(r.verified_trades, 100);
        assert_eq!(r.unverified_trades, 1);
        assert_eq!(r.unverified_net_pnl_usd, dec!(-99.0));
        // P99 of 100 verified trades: sorted losses has index 98 (2.00) vs index 99 (8.50);
        // ceil(0.99 * 100) - 1 = 98 -> 2.00; verify non-zero & excludes -99 fallback!
        assert_eq!(r.p99_single_loss_usd, Some(dec!(2.00)));
        assert_eq!(r.known_slippage_usd, dec!(20.00)); // 100 * (0.52 - 0.50) * 10
        assert_eq!(r.unknown_slippage_trades, 0);
        assert_eq!(r.traces.len(), 101);
        assert!(r.net_ev_per_trade_usd.is_some());
    }

    #[test]
    fn correlation_matrix_flags_pseudo_diversified_above_070_and_marks_short_samples_unknown() {
        let day0 = 20_000 * DAY_MS + 10_000;
        let mut trades = Vec::new();
        // Two strongly correlated strategies (r ~ 1.0) with 200 verified trades across 10 days
        // and one uncorrelated/inverse strategy + one short-sample strategy (< 200 trades).
        for i in 0..200 {
            let d = i % 10;
            let ts = day0 + (d as i64) * DAY_MS + (i as i64) * 1_000;
            let sign = if d % 2 == 0 { dec!(1.0) } else { dec!(-0.8) };
            let mag = Decimal::from((d + 1) as i64);
            trades.push(mk_trade(
                &format!("a-{i}"),
                "strat_a",
                sign * mag,
                dec!(0),
                ts,
                "settlement",
                "venue",
            ));
            trades.push(mk_trade(
                &format!("b-{i}"),
                "strat_b",
                sign * mag * dec!(1.1),
                dec!(0),
                ts,
                "settlement",
                "venue",
            ));
            trades.push(mk_trade(
                &format!("c-{i}"),
                "strat_c",
                -sign * mag,
                dec!(0),
                ts,
                "settlement",
                "venue",
            ));
        }
        for i in 0..15 {
            let ts = day0 + (i as i64) * DAY_MS;
            trades.push(mk_trade(
                &format!("short-{i}"),
                "strat_short",
                dec!(1.0),
                dec!(0),
                ts,
                "settlement",
                "venue",
            ));
        }

        let mat = compute_strategy_correlation_matrix(&trades, DEFAULT_CORRELATION_WINDOW_TRADES);
        assert_eq!(mat.source_table, "trades");
        assert_eq!(mat.window_trades, 200);
        assert_eq!(mat.pseudo_diversified_count, 1);

        let find = |a: &str, b: &str| {
            mat.pairs
                .iter()
                .find(|p| p.strategy_a == a && p.strategy_b == b)
                .unwrap()
        };
        let ab = find("strat_a", "strat_b");
        assert!(ab.pseudo_diversified);
        assert!(ab.pearson_r.unwrap() > 0.99);
        assert_eq!(ab.status, "ok");

        let ac = find("strat_a", "strat_c");
        assert!(!ac.pseudo_diversified);
        assert!(ac.pearson_r.unwrap() < -0.99);

        let a_short = find("strat_a", "strat_short");
        assert_eq!(a_short.pearson_r, None);
        assert_eq!(a_short.status, "insufficient_sample");
        assert!(!a_short.pseudo_diversified);
    }

    #[test]
    fn live_correlation_pairs_and_portfolio_kelly_discount() {
        let mut by_strat: std::collections::HashMap<
            String,
            std::collections::VecDeque<TradeRecord>,
        > = std::collections::HashMap::new();
        let base_ts = 1_800_000_000_000_i64;
        for i in 0..8 {
            let ts = base_ts + i * 300_000;
            let pnl = if i % 3 == 0 { dec!(-2.0) } else { dec!(1.0) };
            by_strat
                .entry("strat_a".into())
                .or_default()
                .push_back(mk_trade(
                    &format!("la-{i}"),
                    "strat_a",
                    pnl,
                    dec!(0),
                    ts,
                    "settlement",
                    "venue",
                ));
            by_strat
                .entry("strat_b".into())
                .or_default()
                .push_back(mk_trade(
                    &format!("lb-{i}"),
                    "strat_b",
                    pnl * dec!(1.2),
                    dec!(0),
                    ts + 5_000,
                    "settlement",
                    "venue",
                ));
            by_strat
                .entry("strat_c".into())
                .or_default()
                .push_back(mk_trade(
                    &format!("lc-{i}"),
                    "strat_c",
                    -pnl,
                    dec!(0),
                    ts + 10_000,
                    "settlement",
                    "venue",
                ));
        }

        let pairs = compute_strategy_live_correlation_pairs(&by_strat);
        let r_ab = pairs
            .get(&canonical_strategy_pair("strat_a", "strat_b"))
            .copied()
            .expect("highly correlated 5m peers must be detected");
        assert!(r_ab > 0.99);
        assert!(
            !pairs.contains_key(&canonical_strategy_pair("strat_a", "strat_c")),
            "negatively correlated peer must not be penalized"
        );

        let (scale_corr, has_corr) =
            portfolio_correlation_scale("strat_a", &["strat_b".into(), "strat_b".into()], &pairs);
        assert!(has_corr);
        // 1 / sqrt(1 + 1.0) = 0.7071
        assert!(scale_corr > dec!(0.70) && scale_corr < dec!(0.72));

        let (scale_uncorr, has_uncorr) =
            portfolio_correlation_scale("strat_a", &["strat_c".into()], &pairs);
        assert!(!has_uncorr);
        assert_eq!(scale_uncorr, Decimal::ONE);
    }

    #[test]
    fn cross_asset_directional_scale_discounts_stacked_same_dir_assets_and_deduplicates() {
        // Single-asset entry (or same-asset duplicate) incurs zero discount.
        assert_eq!(
            cross_asset_directional_scale("BTC", &[]),
            (Decimal::ONE, false)
        );
        assert_eq!(
            cross_asset_directional_scale("BTC", &["btc".into(), "BTC".into()]),
            (Decimal::ONE, false)
        );

        // 1 distinct other same-direction asset (BTC open, entering ETH):
        // 1 / sqrt(1 + 0.75 * 1) = 1 / sqrt(1.75) ~= 0.7559
        let (s1, active1) = cross_asset_directional_scale("ETH", &["BTC".into(), "btc".into()]);
        assert!(active1);
        assert!(s1 > dec!(0.75) && s1 < dec!(0.76));

        // 3 distinct other same-direction assets (BTC + ETH + SOL open, entering XRP):
        // 1 / sqrt(1 + 0.75 * 3) = 1 / sqrt(3.25) ~= 0.5547
        let (s3, active3) =
            cross_asset_directional_scale("XRP", &["BTC".into(), "ETH".into(), "SOL".into()]);
        assert!(active3);
        assert!(s3 > dec!(0.55) && s3 < dec!(0.56));
        assert!(s3 < s1);

        // Extreme stacking floors cleanly at MIN_CROSS_ASSET_DIRECTIONAL_SCALE (0.45).
        let many: Vec<String> = (0..12).map(|i| format!("ASSET{i}")).collect();
        let (s_many, active_many) = cross_asset_directional_scale("BTC", &many);
        assert!(active_many);
        assert_eq!(s_many, MIN_CROSS_ASSET_DIRECTIONAL_SCALE);
    }

    #[test]
    fn directional_concentration_scale_penalizes_same_asset_and_cross_asset_stacking() {
        assert_eq!(
            directional_concentration_scale("BTC", 0, &[]),
            (Decimal::ONE, false)
        );
        // 1 other strategy already long BTC UP -> beta=1.0 -> 1/sqrt(2) ~= 0.7071
        let (s_same, active_same) = directional_concentration_scale("BTC", 1, &[]);
        assert!(active_same);
        assert!(s_same > dec!(0.70) && s_same < dec!(0.72));

        // Combined: 1 same-asset peer (BTC) + 1 cross-asset peer (ETH)
        // N_eff = 1 + 1.0 + 0.75 = 2.75 -> 1/sqrt(2.75) ~= 0.6030
        let (s_both, active_both) = directional_concentration_scale("BTC", 1, &["ETH".into()]);
        assert!(active_both);
        assert!(s_both > dec!(0.60) && s_both < dec!(0.61));
        assert!(s_both < s_same);

        // Heavy same-asset stacking floors cleanly at MIN_PORTFOLIO_CORRELATION_SCALE (0.35).
        let (s_floor, active_floor) = directional_concentration_scale("BTC", 10, &["ETH".into()]);
        assert!(active_floor);
        assert_eq!(s_floor, MIN_PORTFOLIO_CORRELATION_SCALE);
    }
}
