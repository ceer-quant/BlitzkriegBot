//! Statistical strategy promotion & retirement pipeline (Stage 3 · Round 3 / P1-2).
//!
//! # Medallion discipline
//!
//! - **Automated promotion & retirement by statistical rule**:
//!   - **Promote** only when verified sample depth `>= min_sample_count`, the
//!     two-sided 95% Bootstrap CI lower bound of verified net-of-fee PnL is
//!     strictly `> 0`, profit factor meets `min_profit_factor`, and max drawdown
//!     stays within `max_drawdown_usd` (if configured).
//!   - **Retire** when verified sample depth `>= min_retire_sample_count` and the
//!     two-sided 95% Bootstrap CI **upper** bound is strictly `< 0` (statistically
//!     significant negative EV net of real fees).
//!   - **Hold** when the 95% CI straddles zero or secondary guards are unmet.
//!   - **InsufficientSample** ("unknown") when verified sample depth is below
//!     threshold — never coerced to Promote or Retire.
//! - **Cash truth & R7.1 alignment**: `source == "fallback"` and
//!   `source == "reconciled"` rows carry fallback-estimated exit prices; they are
//!   reported transparently in `unverified_trades` / `unverified_net_pnl_usd`
//!   (preserved inside `total_net_pnl_usd`, never subtracted) and excluded from
//!   bootstrap resampling and sample-size thresholds so unconfirmed estimates can
//!   never trigger promotion or retirement.
//! - **Deterministic**: fixed xorshift64 seed keyed by sample length so identical
//!   trade histories always produce bit-identical confidence intervals.

use crate::metrics::Tally;
use crate::trade::TradeRecord;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Default number of bootstrap resamples for 95% confidence intervals.
pub const DEFAULT_BOOTSTRAP_RESAMPLES: usize = 1_000;
/// Default round-cluster bucket width (5 minutes) for block bootstrap resampling.
pub const DEFAULT_CLUSTER_BUCKET_MS: i64 = 300_000;
/// Default minimum verified trades before promotion is eligible.
pub const DEFAULT_MIN_PROMOTE_SAMPLES: u64 = 30;
/// Default minimum verified trades before statistical retirement is eligible.
pub const DEFAULT_MIN_RETIRE_SAMPLES: u64 = 30;

/// Two-sided and one-sided 95% bootstrap confidence interval of the sample mean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapCi {
    pub sample_size: usize,
    pub resamples: usize,
    #[serde(with = "crate::decimal")]
    pub mean: Decimal,
    /// 2.5th percentile of resampled means (two-sided 95% CI lower bound).
    #[serde(with = "crate::decimal")]
    pub lower_95: Decimal,
    /// 5th percentile of resampled means (one-sided 95% lower confidence bound).
    #[serde(with = "crate::decimal")]
    pub lower_95_one_sided: Decimal,
    /// 97.5th percentile of resampled means (two-sided 95% CI upper bound).
    #[serde(with = "crate::decimal")]
    pub upper_95: Decimal,
}

/// Deterministic bootstrap confidence interval for the mean of `samples`.
///
/// Returns `None` ("unknown") when `samples.len() < 2` or `resamples < 40`,
/// because a 95% confidence interval is undefined on fewer than 2 observations
/// or too few resamples to resolve the 2.5% / 97.5% quantiles.
pub fn bootstrap_mean_ci(samples: &[Decimal], resamples: usize) -> Option<BootstrapCi> {
    let n = samples.len();
    if n < 2 || resamples < 40 {
        return None;
    }
    let n_dec = Decimal::from(n as u64);
    let sample_mean = samples.iter().copied().sum::<Decimal>() / n_dec;

    let mut means: Vec<Decimal> = Vec::with_capacity(resamples);
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15 ^ (n as u64) ^ ((resamples as u64) << 17);
    for _ in 0..resamples {
        let mut sum = Decimal::ZERO;
        for _ in 0..n {
            seed = xorshift64(seed);
            let idx = (seed as usize) % n;
            sum += samples[idx];
        }
        means.push(sum / n_dec);
    }
    means.sort();

    let idx_025 = (resamples * 25) / 1_000;
    let idx_050 = (resamples * 50) / 1_000;
    let idx_975 = ((resamples * 975) / 1_000).min(resamples - 1);

    Some(BootstrapCi {
        sample_size: n,
        resamples,
        mean: sample_mean,
        lower_95: means[idx_025],
        lower_95_one_sided: means[idx_050],
        upper_95: means[idx_975],
    })
}

/// Deterministic round-clustered (block) bootstrap 95% confidence interval for
/// the per-trade mean of `(timestamp_ms, net_pnl_usd)` observations.
///
/// Trades exiting within the same `cluster_bucket_ms` window (e.g. a 5-minute
/// binary contract round) share the same underlying spot shock and are
/// resampled together as a cluster using the standard ratio estimator
/// (`sum(cluster_pnl) / sum(cluster_count)`). This prevents multi-asset
/// same-round fills from artificially shrinking confidence intervals.
///
/// Returns `None` ("unknown") when `samples.len() < 2`, `resamples < 40`, or
/// fewer than 2 distinct time clusters exist (fail-closed: a single round
/// cannot establish cross-round statistical significance). When
/// `cluster_bucket_ms <= 0`, delegates to IID [`bootstrap_mean_ci`].
pub fn bootstrap_clustered_mean_ci(
    samples: &[(i64, Decimal)],
    cluster_bucket_ms: i64,
    resamples: usize,
) -> Option<BootstrapCi> {
    let n = samples.len();
    if n < 2 || resamples < 40 {
        return None;
    }
    if cluster_bucket_ms <= 0 {
        let pnls: Vec<Decimal> = samples.iter().map(|(_, p)| *p).collect();
        return bootstrap_mean_ci(&pnls, resamples);
    }

    let mut grouped: BTreeMap<i64, (Decimal, u64)> = BTreeMap::new();
    let mut total_pnl = Decimal::ZERO;
    for &(ts_ms, pnl) in samples {
        let bucket = ts_ms.div_euclid(cluster_bucket_ms);
        let entry = grouped.entry(bucket).or_insert((Decimal::ZERO, 0));
        entry.0 += pnl;
        entry.1 += 1;
        total_pnl += pnl;
    }
    let clusters: Vec<(Decimal, u64)> = grouped.into_values().collect();
    let c = clusters.len();
    if c < 2 {
        return None;
    }

    let sample_mean = total_pnl / Decimal::from(n as u64);
    let mut means: Vec<Decimal> = Vec::with_capacity(resamples);
    let mut seed: u64 =
        0x9e37_79b9_7f4a_7c15 ^ (n as u64) ^ ((c as u64) << 9) ^ ((resamples as u64) << 17);
    for _ in 0..resamples {
        let mut sum = Decimal::ZERO;
        let mut count = 0u64;
        for _ in 0..c {
            seed = xorshift64(seed);
            let (c_sum, c_cnt) = clusters[(seed as usize) % c];
            sum += c_sum;
            count += c_cnt;
        }
        means.push(sum / Decimal::from(count.max(1)));
    }
    means.sort();

    let idx_025 = (resamples * 25) / 1_000;
    let idx_050 = (resamples * 50) / 1_000;
    let idx_975 = ((resamples * 975) / 1_000).min(resamples - 1);

    Some(BootstrapCi {
        sample_size: n,
        resamples,
        mean: sample_mean,
        lower_95: means[idx_025],
        lower_95_one_sided: means[idx_050],
        upper_95: means[idx_975],
    })
}

/// Deterministic two-sample bootstrap one-sided 95% lower confidence bound of
/// `mean(variant) - mean(baseline)`.
///
/// Resamples `variant` and `baseline` independently with replacement so
/// asymmetric trade counts and non-aligned timestamps never manufacture fake
/// pairing. Returns `None` when either slice has `< 2` observations or
/// `resamples < 40`.
pub fn bootstrap_diff_lcb_95(
    variant: &[Decimal],
    baseline: &[Decimal],
    resamples: usize,
) -> Option<Decimal> {
    let nv = variant.len();
    let nb = baseline.len();
    if nv < 2 || nb < 2 || resamples < 40 {
        return None;
    }
    let nv_dec = Decimal::from(nv as u64);
    let nb_dec = Decimal::from(nb as u64);

    let mut diffs: Vec<Decimal> = Vec::with_capacity(resamples);
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15 ^ (nv as u64) ^ ((nb as u64) << 21);
    for _ in 0..resamples {
        let mut sum_v = Decimal::ZERO;
        for _ in 0..nv {
            seed = xorshift64(seed);
            sum_v += variant[(seed as usize) % nv];
        }
        let mut sum_b = Decimal::ZERO;
        for _ in 0..nb {
            seed = xorshift64(seed);
            sum_b += baseline[(seed as usize) % nb];
        }
        diffs.push(sum_v / nv_dec - sum_b / nb_dec);
    }
    diffs.sort();
    let idx_050 = (resamples * 50) / 1_000;
    Some(diffs[idx_050])
}

#[inline]
fn xorshift64(mut x: u64) -> u64 {
    if x == 0 {
        x = 0x9e37_79b9_7f4a_7c15;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

/// Configuration for [`evaluate_strategy_lifecycle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleConfig {
    /// Minimum verified closed trades required to promote a strategy.
    pub min_promote_samples: u64,
    /// Minimum verified closed trades required to retire a strategy.
    pub min_retire_samples: u64,
    /// Number of bootstrap resamples (`>= 40`, default `1000`).
    pub bootstrap_resamples: usize,
    /// Minimum profit factor (`gross_profit / gross_loss`) required for
    /// promotion (default `1.0`). When `gross_loss == 0 && gross_profit > 0`,
    /// profit factor is treated as exceeding any finite threshold.
    #[serde(with = "crate::decimal")]
    pub min_profit_factor: Decimal,
    /// Optional hard cap on verified max drawdown in USD for promotion.
    #[serde(default, with = "crate::decimal::opt")]
    pub max_drawdown_usd: Option<Decimal>,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            min_promote_samples: DEFAULT_MIN_PROMOTE_SAMPLES,
            min_retire_samples: DEFAULT_MIN_RETIRE_SAMPLES,
            bootstrap_resamples: DEFAULT_BOOTSTRAP_RESAMPLES,
            min_profit_factor: dec!(1.0),
            max_drawdown_usd: None,
        }
    }
}

impl LifecycleConfig {
    /// Validate invariants fail-closed instead of silently substituting defaults.
    pub fn validate(&self) -> Result<(), String> {
        if self.min_promote_samples < 2 {
            return Err(format!(
                "min_promote_samples must be >= 2, got {}",
                self.min_promote_samples
            ));
        }
        if self.min_retire_samples < 2 {
            return Err(format!(
                "min_retire_samples must be >= 2, got {}",
                self.min_retire_samples
            ));
        }
        if self.bootstrap_resamples < 40 {
            return Err(format!(
                "bootstrap_resamples must be >= 40, got {}",
                self.bootstrap_resamples
            ));
        }
        if self.min_profit_factor < Decimal::ZERO {
            return Err(format!(
                "min_profit_factor must be >= 0, got {}",
                self.min_profit_factor
            ));
        }
        if let Some(dd) = self.max_drawdown_usd
            && dd <= Decimal::ZERO
        {
            return Err(format!("max_drawdown_usd must be > 0 when set, got {dd}"));
        }
        Ok(())
    }
}

/// Automated statistical lifecycle decision for one strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleVerdict {
    /// Statistically significant positive EV (`lower_95 > 0`) and guards met.
    Promote,
    /// Statistically significant negative EV (`upper_95 < 0`) net of real fees.
    Retire,
    /// Sufficient sample to compute CI, but evidence is inconclusive (CI
    /// straddles zero or profit-factor / drawdown guard not satisfied).
    Hold,
    /// Verified sample size below required threshold ("unknown").
    InsufficientSample,
}

/// Full statistical lifecycle evaluation report for one strategy.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyLifecycleReport {
    pub strategy: String,
    pub total_trades: u64,
    pub verified_trades: u64,
    pub unverified_trades: u64,
    pub tally: Tally,
    pub win_rate: Option<f64>,
    #[serde(with = "crate::decimal")]
    pub total_net_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub verified_net_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub unverified_net_pnl_usd: Decimal,
    #[serde(with = "crate::decimal")]
    pub total_fees_usd: Decimal,
    /// `None` when `gross_loss == 0` (either all wins or no decided trades).
    #[serde(with = "crate::decimal::opt")]
    pub verified_profit_factor: Option<Decimal>,
    #[serde(with = "crate::decimal")]
    pub verified_max_drawdown_usd: Decimal,
    pub bootstrap_ci: Option<BootstrapCi>,
    pub verdict: LifecycleVerdict,
    pub reason: String,
}

fn is_unverified_trade(t: &TradeRecord) -> bool {
    let s = t.source.trim();
    s.eq_ignore_ascii_case("fallback") || s.eq_ignore_ascii_case("reconciled")
}

/// Evaluate every strategy present in `trades` against the statistical
/// promotion/retirement rules in `cfg`.
pub fn evaluate_strategy_lifecycle(
    trades: &[TradeRecord],
    cfg: &LifecycleConfig,
) -> Result<Vec<StrategyLifecycleReport>, String> {
    cfg.validate()?;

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

    let mut reports = Vec::with_capacity(grouped.len());
    for (strategy, mut rows) in grouped {
        // Chronological order by exit_time for deterministic drawdown computation.
        rows.sort_by_key(|r| (r.exit_time, r.id.as_str()));

        let mut total_trades = 0u64;
        let mut verified_trades = 0u64;
        let mut unverified_trades = 0u64;
        let mut total_net = Decimal::ZERO;
        let mut verified_net = Decimal::ZERO;
        let mut unverified_net = Decimal::ZERO;
        let mut total_fees = Decimal::ZERO;
        let mut gross_profit = Decimal::ZERO;
        let mut gross_loss = Decimal::ZERO;
        let mut wins = 0u64;
        let mut losses = 0u64;
        let mut flats = 0u64;

        let mut verified_timed_pnls: Vec<(i64, Decimal)> = Vec::new();
        let mut equity = Decimal::ZERO;
        let mut peak = Decimal::ZERO;
        let mut max_dd = Decimal::ZERO;

        for t in rows {
            total_trades += 1;
            total_net += t.net_pnl_usd;
            total_fees += t.fees_usd;

            match crate::metrics::Outcome::of_net(t.net_pnl_usd) {
                crate::metrics::Outcome::Win => wins += 1,
                crate::metrics::Outcome::Loss => losses += 1,
                crate::metrics::Outcome::Flat => flats += 1,
            }

            if is_unverified_trade(t) {
                unverified_trades += 1;
                unverified_net += t.net_pnl_usd;
            } else {
                verified_trades += 1;
                verified_net += t.net_pnl_usd;
                verified_timed_pnls.push((t.exit_time, t.net_pnl_usd));

                if t.net_pnl_usd > Decimal::ZERO {
                    gross_profit += t.net_pnl_usd;
                } else if t.net_pnl_usd < Decimal::ZERO {
                    gross_loss += -t.net_pnl_usd;
                }

                equity += t.net_pnl_usd;
                if equity > peak {
                    peak = equity;
                }
                let dd = peak - equity;
                if dd > max_dd {
                    max_dd = dd;
                }
            }
        }

        let win_rate = Tally::win_rate_of(wins, losses);
        let tally = Tally {
            wins: u32::try_from(wins).unwrap_or(u32::MAX),
            losses: u32::try_from(losses).unwrap_or(u32::MAX),
            flats: u32::try_from(flats).unwrap_or(u32::MAX),
        };
        let verified_profit_factor =
            (gross_loss > Decimal::ZERO).then(|| gross_profit / gross_loss);
        let pf_ok = if gross_loss > Decimal::ZERO {
            gross_profit / gross_loss >= cfg.min_profit_factor
        } else {
            gross_profit > Decimal::ZERO
        };
        let dd_ok = cfg.max_drawdown_usd.is_none_or(|cap| max_dd <= cap);

        let bootstrap_ci = bootstrap_clustered_mean_ci(
            &verified_timed_pnls,
            DEFAULT_CLUSTER_BUCKET_MS,
            cfg.bootstrap_resamples,
        );

        let (verdict, reason) = match &bootstrap_ci {
            None => (
                LifecycleVerdict::InsufficientSample,
                format!(
                    "only {verified_trades} verified trade(s); need >= 2 for CI (promote >= {}, retire >= {})",
                    cfg.min_promote_samples, cfg.min_retire_samples
                ),
            ),
            Some(ci) => {
                if verified_trades >= cfg.min_retire_samples && ci.upper_95 < Decimal::ZERO {
                    (
                        LifecycleVerdict::Retire,
                        format!(
                            "95% bootstrap CI upper bound {} < 0 over {verified_trades} verified trades",
                            ci.upper_95.round_dp(6)
                        ),
                    )
                } else if verified_trades >= cfg.min_promote_samples
                    && ci.lower_95 > Decimal::ZERO
                    && pf_ok
                    && dd_ok
                {
                    (
                        LifecycleVerdict::Promote,
                        format!(
                            "95% bootstrap CI lower bound {} > 0 over {verified_trades} verified trades",
                            ci.lower_95.round_dp(6)
                        ),
                    )
                } else if verified_trades < cfg.min_promote_samples
                    && verified_trades < cfg.min_retire_samples
                {
                    (
                        LifecycleVerdict::InsufficientSample,
                        format!(
                            "verified trades {verified_trades} below promote ({}) and retire ({}) thresholds",
                            cfg.min_promote_samples, cfg.min_retire_samples
                        ),
                    )
                } else if verified_trades >= cfg.min_promote_samples
                    && ci.lower_95 > Decimal::ZERO
                    && (!pf_ok || !dd_ok)
                {
                    (
                        LifecycleVerdict::Hold,
                        format!(
                            "CI lower bound {} > 0 but secondary guard unmet (pf_ok={pf_ok}, dd_ok={dd_ok}, max_dd={max_dd})",
                            ci.lower_95.round_dp(6)
                        ),
                    )
                } else {
                    (
                        LifecycleVerdict::Hold,
                        format!(
                            "95% bootstrap CI [{}, {}] straddles zero over {verified_trades} verified trades",
                            ci.lower_95.round_dp(6),
                            ci.upper_95.round_dp(6)
                        ),
                    )
                }
            }
        };

        reports.push(StrategyLifecycleReport {
            strategy,
            total_trades,
            verified_trades,
            unverified_trades,
            tally,
            win_rate,
            total_net_pnl_usd: total_net,
            verified_net_pnl_usd: verified_net,
            unverified_net_pnl_usd: unverified_net,
            total_fees_usd: total_fees,
            verified_profit_factor,
            verified_max_drawdown_usd: max_dd,
            bootstrap_ci,
            verdict,
            reason,
        });
    }

    Ok(reports)
}

/// Human-readable Markdown summary for operator review and audit trails.
pub fn render_markdown(reports: &[StrategyLifecycleReport]) -> String {
    let mut md = String::new();
    md.push_str("# Strategy Statistical Lifecycle (Promotion / Retirement)\n\n");
    if reports.is_empty() {
        md.push_str("No strategies in sample.\n");
        return md;
    }
    md.push_str("| strategy | verified / total | verified net PnL | fees | 95% CI [low, high] | max DD | verdict |\n");
    md.push_str("|---|---|---|---|---|---|---|\n");
    for r in reports {
        let ci_str = r
            .bootstrap_ci
            .as_ref()
            .map(|c| format!("[{}, {}]", c.lower_95.round_dp(4), c.upper_95.round_dp(4)))
            .unwrap_or_else(|| "unknown".to_string());
        md.push_str(&format!(
            "| `{}` | {} / {} | {} | {} | {} | {} | {:?} |\n",
            r.strategy,
            r.verified_trades,
            r.total_trades,
            r.verified_net_pnl_usd.round_dp(4),
            r.total_fees_usd.round_dp(4),
            ci_str,
            r.verified_max_drawdown_usd.round_dp(4),
            r.verdict,
        ));
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitzkrieg_market_api::default_account_id;

    fn trade(
        id: &str,
        strategy: &str,
        net_pnl: Decimal,
        exit_time: i64,
        source: &str,
    ) -> TradeRecord {
        let fees = dec!(0.05);
        TradeRecord {
            id: id.into(),
            strategy: strategy.into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: format!("tok-{id}"),
            condition_id: format!("cond-{id}"),
            account_id: default_account_id(),
            entry_price: dec!(0.45),
            exit_price: dec!(0.55),
            shares: dec!(10),
            cost_usd: dec!(4.5),
            gross_pnl_usd: net_pnl + fees,
            entry_fee_pct: dec!(1),
            exit_fee_pct: dec!(1),
            fees_usd: fees,
            net_pnl_usd: net_pnl,
            net_pnl_pct: net_pnl * dec!(20),
            hold_time_sec: 60,
            entry_time: exit_time - 60_000,
            exit_time,
            exit_reason: "take_profit".into(),
            was_maker_entry: false,
            was_maker_exit: false,
            market_price_at_entry: dec!(0.45),
            market_price_at_exit: dec!(0.55),
            high_pnl_pct: dec!(15),
            low_pnl_pct: dec!(-2),
            venue: "polymarket".into(),
            source: source.into(),
            original_fallback_price: None,
            price_source: String::new(),
        }
    }

    #[test]
    fn promotes_statistically_positive_retires_negative_and_holds_noisy() {
        let base_t = 1_700_000_000_000i64;
        let mut trades = Vec::new();
        // 1. Consistent +EV strategy -> Promote (lower_95 > 0)
        for i in 0..35 {
            let pnl = if i % 5 == 0 { dec!(-0.2) } else { dec!(1.5) };
            trades.push(trade(
                &format!("p-{i}"),
                "alpha_edge",
                pnl,
                base_t + i * 60_000,
                "venue",
            ));
        }
        // 2. Consistent -EV strategy -> Retire (upper_95 < 0)
        for i in 0..35 {
            let pnl = if i % 5 == 0 { dec!(0.2) } else { dec!(-1.4) };
            trades.push(trade(
                &format!("r-{i}"),
                "bleeding_strat",
                pnl,
                base_t + i * 60_000,
                "venue",
            ));
        }
        // 3. Noisy zero-mean strategy -> Hold (CI straddles 0)
        for i in 0..35 {
            let pnl = if i % 2 == 0 { dec!(2.0) } else { dec!(-1.9) };
            trades.push(trade(
                &format!("h-{i}"),
                "noisy_coin",
                pnl,
                base_t + i * 60_000,
                "venue",
            ));
        }
        // 4. Small sample strategy -> InsufficientSample
        for i in 0..5 {
            trades.push(trade(
                &format!("s-{i}"),
                "too_new",
                dec!(3.0),
                base_t + i * 60_000,
                "venue",
            ));
        }

        let cfg = LifecycleConfig::default();
        let reports = evaluate_strategy_lifecycle(&trades, &cfg).unwrap();
        let by_name = |name: &str| reports.iter().find(|r| r.strategy == name).unwrap();

        let alpha = by_name("alpha_edge");
        assert_eq!(alpha.verdict, LifecycleVerdict::Promote);
        assert!(alpha.bootstrap_ci.as_ref().unwrap().lower_95 > Decimal::ZERO);

        let bleed = by_name("bleeding_strat");
        assert_eq!(bleed.verdict, LifecycleVerdict::Retire);
        assert!(bleed.bootstrap_ci.as_ref().unwrap().upper_95 < Decimal::ZERO);

        let noisy = by_name("noisy_coin");
        assert_eq!(noisy.verdict, LifecycleVerdict::Hold);
        let ci = noisy.bootstrap_ci.as_ref().unwrap();
        assert!(ci.lower_95 <= Decimal::ZERO && ci.upper_95 >= Decimal::ZERO);

        let new_s = by_name("too_new");
        assert_eq!(new_s.verdict, LifecycleVerdict::InsufficientSample);

        let md = render_markdown(&reports);
        assert!(md.contains("Promote"));
        assert!(md.contains("Retire"));
    }

    #[test]
    fn unverified_fallback_and_reconciled_rows_cannot_trigger_promotion() {
        let base_t = 1_700_000_000_000i64;
        let mut trades = Vec::new();
        for i in 0..35 {
            let src = if i % 2 == 0 { "fallback" } else { "reconciled" };
            trades.push(trade(
                &format!("fb-{i}"),
                "phantom_edge",
                dec!(5.0),
                base_t + i * 60_000,
                src,
            ));
        }
        let reports = evaluate_strategy_lifecycle(&trades, &LifecycleConfig::default()).unwrap();
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert_eq!(r.verified_trades, 0);
        assert_eq!(r.unverified_trades, 35);
        assert_eq!(r.total_net_pnl_usd, dec!(175.0));
        assert_eq!(r.verified_net_pnl_usd, Decimal::ZERO);
        assert_eq!(r.unverified_net_pnl_usd, dec!(175.0));
        assert_eq!(r.bootstrap_ci, None);
        assert_eq!(r.verdict, LifecycleVerdict::InsufficientSample);
    }

    #[test]
    fn bootstrap_returns_none_on_insufficient_samples_and_invalid_cfg_errors() {
        assert_eq!(bootstrap_mean_ci(&[], 1_000), None);
        assert_eq!(bootstrap_mean_ci(&[dec!(1.0)], 1_000), None);
        assert_eq!(
            bootstrap_diff_lcb_95(&[dec!(1.0)], &[dec!(0.0)], 1_000),
            None
        );

        let bad_cfg = LifecycleConfig {
            bootstrap_resamples: 10,
            ..LifecycleConfig::default()
        };
        assert!(evaluate_strategy_lifecycle(&[], &bad_cfg).is_err());
    }

    #[test]
    fn clustered_bootstrap_fails_closed_on_single_round_and_widens_under_same_round_shocks() {
        let t0 = 1_700_000_100_000i64;
        // All 12 trades fall inside the same 5-minute cluster -> fail closed (None).
        let single_round: Vec<(i64, Decimal)> =
            (0..12).map(|i| (t0 + i * 1_000, dec!(1.00))).collect();
        assert_eq!(
            bootstrap_clustered_mean_ci(&single_round, DEFAULT_CLUSTER_BUCKET_MS, 1_000),
            None
        );

        // 10 rounds x 6 correlated trades per round (7 winning rounds +1.00, 3 losing rounds -1.80).
        // Mean per trade = +0.16, but round-level variance is much wider than IID.
        let mut correlated = Vec::new();
        let mut iid_pnls = Vec::new();
        for round in 0..10i64 {
            let pnl = if round < 7 { dec!(1.00) } else { dec!(-1.80) };
            for fill in 0..6i64 {
                let ts = t0 + round * DEFAULT_CLUSTER_BUCKET_MS + fill * 1_000;
                correlated.push((ts, pnl));
                iid_pnls.push(pnl);
            }
        }
        let iid_ci = bootstrap_mean_ci(&iid_pnls, 1_000).unwrap();
        let cl_ci =
            bootstrap_clustered_mean_ci(&correlated, DEFAULT_CLUSTER_BUCKET_MS, 1_000).unwrap();
        let cl_ci_repeat =
            bootstrap_clustered_mean_ci(&correlated, DEFAULT_CLUSTER_BUCKET_MS, 1_000).unwrap();
        assert_eq!(cl_ci, cl_ci_repeat);
        assert_eq!(cl_ci.mean, iid_ci.mean);
        assert!(
            (cl_ci.upper_95 - cl_ci.lower_95) > (iid_ci.upper_95 - iid_ci.lower_95),
            "clustered CI width {} must exceed IID CI width {} under same-round shocks",
            cl_ci.upper_95 - cl_ci.lower_95,
            iid_ci.upper_95 - iid_ci.lower_95
        );
    }
}
