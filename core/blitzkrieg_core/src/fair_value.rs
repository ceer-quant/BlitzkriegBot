//! Fast-Slow Dual Spot Plane, Analytical Asian TWAP Binary Option Fair Value,
//! Fractional Kelly Sizing, and Drawdown-Adaptive Risk Scaling.
//!
//! Polymarket crypto Up/Down markets settle on the Chainlink 60-second TWAP
//! (`TWAP_60`). Separating the zero-lag raw CEX spot plane (`{ASSET}:RAW`)
//! from the 60-second settlement TWAP plane enables three institutional alpha
//! and execution advantages simultaneously:
//!
//! 1. **Zero-Lag Quote Fade (Cancel-on-Adverse-Spot)**: cancels resting passive
//!    Maker quotes within milliseconds when raw spot moves adversely
//!    (`>= quote_fade_bps` in `2s`), before slower binary orderbooks reprice.
//! 2. **Fat-Tailed Analytical Asian Binary Fair Value**: computes the closed-form
//!    Student-t (`df = 4`) probability `P(TWAP_T > K | elapsed_integral, S_t, sigma_t, tau)`
//!    using the time-weighted elapsed integral inside the final 60s TWAP lock-in
//!    window (`w = tau / 60`, `SD = w * S_t * sigma * sqrt(tau / 3)`), CEX-to-TWAP
//!    basis correction, continuous-time EWMA volatility, and multi-horizon strike
//!    provenance tracking.
//! 3. **Fractional Kelly & Drawdown Scaling**: scales order sizes proportionally
//!    to true expected edge `p_fair - (price + fee)` (returning `0` on non-positive
//!    edge) and smoothly throttles exposure during total-equity drawdowns before
//!    hard daily-loss breakers trip.

use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Suffix identifying zero-lag raw CEX spot ticks emitted by the feed layer.
pub const RAW_SPOT_SUFFIX: &str = ":RAW";

/// Default adverse raw-spot move (bps over 2s) that triggers immediate Quote Fade
/// cancellation of resting passive Maker quotes.
pub const DEFAULT_QUOTE_FADE_BPS: f64 = 12.0;
const QUOTE_FADE_WINDOW_MS: i64 = 2_000;
const RAW_SPOT_FRESH_MS: i64 = 5_000;
const TWAP_BASIS_FRESH_MS: i64 = 15_000;
const FAST_BUCKET_MS: i64 = 100;
const MAX_FAST_BUCKETS: usize = 60;
const TWAP_WINDOW_SECS: f64 = 60.0;
/// Default Polymarket short-horizon binary round duration (seconds).
pub const DEFAULT_ROUND_SEC: i64 = 300;
/// Supported multi-horizon round durations tracked concurrently for strikes.
const TRACKED_ROUND_DURATIONS_SEC: [i64; 3] = [300, 900, 3_600];
/// Maximum elapsed time past a round open boundary during which a locally
/// observed tick may seed that round's strike price `K`. Booting mid-round
/// past this grace fails closed (`None`) instead of fabricating a wrong strike.
const MAX_STRIKE_CAPTURE_GRACE_MS: i64 = 15_000;
const MAX_STRIKES_PER_ASSET: usize = 16;

/// Volatility bounds (per sqrt-second; `sqrt(31_536_000) ~= 5615.69`):
/// - Floor `2.5e-5` (~14.0% annualized) prevents over-confident 0/1 probabilities.
/// - Default `1.0e-4` (~56.2% annualized crypto baseline) before warmup completes.
/// - Ceiling `2.5e-3` (~1404% annualized) caps outlier feed glitches.
const MIN_SIGMA_PER_SQRT_SEC: f64 = 2.5e-5;
const MAX_SIGMA_PER_SQRT_SEC: f64 = 2.5e-3;
const DEFAULT_SIGMA_PER_SQRT_SEC: f64 = 1.0e-4;
/// Continuous-time EWMA variance half-life (seconds).
const VOL_HALF_LIFE_SECS: f64 = 90.0;
const MIN_SIGMA_SAMPLES: u32 = 8;
/// Maximum smoothed CEX-vs-Chainlink basis adjustment (+/- 25 bps).
const MAX_BASIS_RATIO: f64 = 0.0025;
const BASIS_EWMA_ALPHA: f64 = 0.15;
/// Jump/kurtosis dispersion multiplier applied before Student-t (`df = 4`) CDF
/// so high-probability tails `[0.80, 0.99]` reflect leptokurtic crypto moves.
const STUDENT_T4_TAIL_SCALE: f64 = 1.15;
/// Online probability calibration rolling window (verified binary settlements).
const CALIBRATION_WINDOW_SAMPLES: usize = 200;
/// Minimum high-probability (`p >= 0.80`) settled samples before dynamic tail
/// recalibration or leverage throttling engages.
const CALIBRATION_MIN_TAIL_SAMPLES: usize = 15;
/// Deadband (`1.5%`) for high-probability overconfidence (`mean_pred - realized_wr`).
const CALIBRATION_BIAS_DEADBAND: f64 = 0.015;
/// Upper ceiling for dynamic Student-t tail dispersion multiplier.
const MAX_DYNAMIC_TAIL_SCALE: f64 = 1.65;
/// High-probability tail cutoff for asymmetric-payoff calibration tracking.
const CALIBRATION_TAIL_PROB_CUTOFF: f64 = 0.80;

/// Parse an incoming spot asset symbol into `(base_asset, is_raw_cex)`.
pub fn split_raw_spot_asset(asset: &str) -> (&str, bool) {
    if let Some(base) = asset.strip_suffix(RAW_SPOT_SUFFIX)
        && !base.is_empty()
    {
        return (base, true);
    }
    (asset, false)
}

/// Provenance of a round's opening strike `K`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrikeProvenance {
    /// Captured from the authoritative Chainlink 60s TWAP stream near round open.
    OfficialTwap,
    /// Provisional fallback captured from raw CEX spot before the boundary TWAP arrived.
    FallbackRaw,
}

#[derive(Debug, Clone, Copy)]
struct StrikeRecord {
    price: f64,
    provenance: StrikeProvenance,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FairValueEstimate {
    /// Analytical fat-tailed fair win probability in `[0.005, 0.995]`.
    pub fair_prob: Decimal,
    /// Expected terminal 60s TWAP at round settlement.
    pub expected_twap: f64,
    /// Round-open strike price `K`.
    pub strike: f64,
    /// Online realized volatility per sqrt-second.
    pub sigma_sec: f64,
    /// Fraction of the terminal 60s settlement TWAP already locked in `[0.0, 1.0]`.
    pub locked_fraction: f64,
    /// True when the strike `K` came from the authoritative TWAP boundary feed.
    pub strike_official: bool,
}

#[derive(Debug, Clone)]
struct AssetFairState {
    /// 100ms-bucketed `(ts_ms, lo, hi, last)` raw spot ring for Quote Fade.
    fast_ring: VecDeque<(i64, f64, f64, f64)>,
    last_raw_price: Option<f64>,
    last_raw_ts_ms: i64,
    /// Latest 60s settlement TWAP reading.
    last_twap_price: Option<f64>,
    last_twap_ts_ms: i64,
    /// Smoothed relative basis `(twap - raw) / raw` clamped to `[-25bp, +25bp]`.
    basis_ewma: f64,
    /// Captured strikes keyed by `(round_duration_sec, slot_index)`.
    strikes: BTreeMap<(i64, i64), StrikeRecord>,
    /// Time-stamped `(ts_ms, price)` points over the last 65s for time-weighted integral.
    integral_ring: VecDeque<(i64, f64)>,
    /// Continuous-time EWMA variance per second (`sigma_sec^2`).
    ewma_var_per_sec: f64,
    vol_samples: u32,
    last_vol_ts_ms: i64,
    last_vol_price: f64,
}

impl Default for AssetFairState {
    fn default() -> Self {
        Self {
            fast_ring: VecDeque::with_capacity(MAX_FAST_BUCKETS),
            last_raw_price: None,
            last_raw_ts_ms: 0,
            last_twap_price: None,
            last_twap_ts_ms: 0,
            basis_ewma: 0.0,
            strikes: BTreeMap::new(),
            integral_ring: VecDeque::with_capacity(70),
            ewma_var_per_sec: DEFAULT_SIGMA_PER_SQRT_SEC * DEFAULT_SIGMA_PER_SQRT_SEC,
            vol_samples: 0,
            last_vol_ts_ms: 0,
            last_vol_price: 0.0,
        }
    }
}

impl AssetFairState {
    fn update_ewma_vol(&mut self, price: f64, now_ms: i64) {
        if price <= 0.0 || now_ms <= 0 {
            return;
        }
        if self.last_vol_ts_ms > 0 && self.last_vol_price > 0.0 {
            let dt_ms = now_ms.saturating_sub(self.last_vol_ts_ms);
            if (1_000..=30_000).contains(&dt_ms) {
                let dt_sec = (dt_ms as f64) / 1_000.0;
                let log_ret = (price / self.last_vol_price).ln();
                // Do not floor zero-return ticks upward before EWMA accumulation;
                // winsorize single-tick variance spikes at 4-sigma (16x current
                // variance) so isolated raw-feed prints cannot blow up sigma_sec
                // for minutes, while genuine volatility regimes ramp smoothly.
                let max_v = MAX_SIGMA_PER_SQRT_SEC * MAX_SIGMA_PER_SQRT_SEC;
                let default_v = DEFAULT_SIGMA_PER_SQRT_SEC * DEFAULT_SIGMA_PER_SQRT_SEC;
                let winsor_cap = (self.ewma_var_per_sec.max(default_v) * 16.0).min(max_v);
                let inst_var_per_sec = ((log_ret * log_ret) / dt_sec).min(winsor_cap);
                let decay = (-dt_sec * std::f64::consts::LN_2 / VOL_HALF_LIFE_SECS).exp();
                self.ewma_var_per_sec =
                    decay * self.ewma_var_per_sec + (1.0 - decay) * inst_var_per_sec;
                self.vol_samples = self.vol_samples.saturating_add(1);
                self.last_vol_ts_ms = now_ms;
                self.last_vol_price = price;
            } else if dt_ms > 30_000 {
                self.last_vol_ts_ms = now_ms;
                self.last_vol_price = price;
            }
        } else {
            self.last_vol_ts_ms = now_ms;
            self.last_vol_price = price;
        }
    }

    fn update_basis(&mut self, now_ms: i64) {
        if let (Some(raw), Some(twap)) = (self.last_raw_price, self.last_twap_price)
            && raw > 0.0
            && twap > 0.0
            && now_ms.saturating_sub(self.last_raw_ts_ms) <= RAW_SPOT_FRESH_MS
            && now_ms.saturating_sub(self.last_twap_ts_ms) <= TWAP_BASIS_FRESH_MS
        {
            let raw_basis = ((twap - raw) / raw).clamp(-MAX_BASIS_RATIO, MAX_BASIS_RATIO);
            self.basis_ewma =
                (1.0 - BASIS_EWMA_ALPHA) * self.basis_ewma + BASIS_EWMA_ALPHA * raw_basis;
        }
    }

    fn record_strike_if_near_open(
        &mut self,
        price: f64,
        now_ms: i64,
        provenance: StrikeProvenance,
    ) {
        if price <= 0.0 || now_ms <= 0 {
            return;
        }
        for dur_sec in TRACKED_ROUND_DURATIONS_SEC {
            let dur_ms = dur_sec * 1_000;
            let slot = now_ms / dur_ms;
            let slot_open_ms = slot * dur_ms;
            let elapsed_ms = now_ms.saturating_sub(slot_open_ms);
            if elapsed_ms > MAX_STRIKE_CAPTURE_GRACE_MS {
                continue;
            }
            let key = (dur_sec, slot);
            match self.strikes.get(&key).copied() {
                None => {
                    self.strikes.insert(key, StrikeRecord { price, provenance });
                }
                Some(existing)
                    if existing.provenance == StrikeProvenance::FallbackRaw
                        && provenance == StrikeProvenance::OfficialTwap =>
                {
                    // Authoritative boundary TWAP overwrites provisional raw fallback.
                    self.strikes.insert(key, StrikeRecord { price, provenance });
                }
                Some(_) => {}
            }
        }
        while self.strikes.len() > MAX_STRIKES_PER_ASSET {
            if let Some(oldest_key) = self
                .strikes
                .keys()
                .min_by_key(|(dur, slot)| dur.saturating_mul(*slot))
                .copied()
            {
                self.strikes.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    fn lookup_strike(
        &self,
        round_duration_sec: i64,
        round_slot: i64,
        now_ms: i64,
    ) -> Option<StrikeRecord> {
        let dur_sec = if round_duration_sec > 0 {
            round_duration_sec
        } else {
            DEFAULT_ROUND_SEC
        };
        let dur_ms = dur_sec.saturating_mul(1_000);
        let slot_idx = if round_slot <= 0 {
            now_ms / dur_ms
        } else if round_slot >= 1_000_000_000 {
            // Unix-seconds start timestamp -> convert to integer slot index.
            round_slot / dur_sec
        } else {
            round_slot
        };
        self.strikes.get(&(dur_sec, slot_idx)).copied()
    }

    fn push_integral_sample(&mut self, price: f64, now_ms: i64) {
        if price <= 0.0 || now_ms <= 0 {
            return;
        }
        if self
            .integral_ring
            .back()
            .is_none_or(|(t, _)| now_ms.saturating_sub(*t) >= 1_000)
        {
            self.integral_ring.push_back((now_ms, price));
        } else if let Some(last) = self.integral_ring.back_mut() {
            last.1 = price;
        }
        let cutoff = now_ms.saturating_sub(65_000);
        while self.integral_ring.front().is_some_and(|(t, _)| *t < cutoff) {
            self.integral_ring.pop_front();
        }
    }

    /// Time-weighted trapezoidal mean over `[since_ms, now_ms]` so irregular tick
    /// spacing or brief WS pauses cannot skew the elapsed 60s TWAP integral.
    fn time_weighted_mean(&self, since_ms: i64, now_ms: i64) -> Option<f64> {
        if now_ms <= since_ms {
            return None;
        }
        let mut pts: Vec<(i64, f64)> = Vec::new();
        let mut prior: Option<(i64, f64)> = None;
        for &(t, p) in &self.integral_ring {
            if p <= 0.0 {
                continue;
            }
            if t < since_ms {
                prior = Some((t, p));
            } else if t <= now_ms {
                pts.push((t, p));
            }
        }
        if pts.is_empty() {
            return prior.map(|(_, p)| p);
        }
        let mut weighted_sum = 0.0;
        let mut total_dt = 0.0;
        // Anchor left edge at `since_ms` using prior sample (or first in-window sample).
        let (mut prev_t, mut prev_p) = match prior {
            Some((_, p)) => (since_ms, p),
            None => (since_ms, pts[0].1),
        };
        for (t, p) in pts {
            let dt = (t - prev_t).max(0) as f64;
            if dt > 0.0 {
                weighted_sum += 0.5 * (prev_p + p) * dt;
                total_dt += dt;
            }
            prev_t = t;
            prev_p = p;
        }
        let tail_dt = (now_ms - prev_t).max(0) as f64;
        if tail_dt > 0.0 {
            weighted_sum += prev_p * tail_dt;
            total_dt += tail_dt;
        }
        if total_dt > 0.0 {
            Some(weighted_sum / total_dt)
        } else {
            Some(prev_p)
        }
    }

    fn sigma_sec(&self) -> f64 {
        if self.vol_samples < MIN_SIGMA_SAMPLES {
            return DEFAULT_SIGMA_PER_SQRT_SEC;
        }
        self.ewma_var_per_sec
            .sqrt()
            .clamp(MIN_SIGMA_PER_SQRT_SEC, MAX_SIGMA_PER_SQRT_SEC)
    }
}

/// Per-probability-bucket calibration summary comparing predicted vs realized win rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationBinSummary {
    pub label: String,
    pub count: usize,
    pub mean_predicted: f64,
    pub realized_win_rate: f64,
    /// `mean_predicted - realized_win_rate` (`> 0` indicates overconfidence).
    pub bias: f64,
}

/// Rolling online probability calibration diagnostics for `AsianFairValueEngine`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FairValueCalibrationSnapshot {
    pub total_samples: usize,
    pub brier_score: f64,
    pub tail_samples: usize,
    pub tail_mean_predicted: f64,
    pub tail_realized_win_rate: f64,
    /// `tail_mean_predicted - tail_realized_win_rate` over `p >= 0.80`.
    pub tail_overconfidence_bias: f64,
    pub effective_tail_scale: f64,
    pub size_scale: Decimal,
    pub cap_kelly_upside: bool,
    pub bins: Vec<CalibrationBinSummary>,
}

/// StoreApi `account_settings` key for persisting rolling Fair-Value calibration samples.
pub const FAIR_VALUE_CALIBRATION_SETTING: &str = "quant.fair_value_calibration.v1";

/// Serializable rolling calibration window persisted via `StoreApi`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FairValueCalibrationState {
    pub samples: Vec<(f64, bool)>,
}

#[derive(Debug, Clone, Default)]
struct FairValueCalibrator {
    samples: VecDeque<(f64, bool)>,
}

impl FairValueCalibrator {
    fn export_state(&self) -> FairValueCalibrationState {
        FairValueCalibrationState {
            samples: self.samples.iter().copied().collect(),
        }
    }

    fn import_state(&mut self, state: FairValueCalibrationState) {
        self.samples.clear();
        for (p, won) in state.samples {
            self.record(p, won);
        }
    }

    fn record(&mut self, predicted_prob: f64, actual_won: bool) {
        if !predicted_prob.is_finite() {
            return;
        }
        let p = predicted_prob.clamp(0.005, 0.995);
        if self.samples.len() >= CALIBRATION_WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((p, actual_won));
    }

    fn tail_stats(&self) -> (usize, f64, f64, f64) {
        let mut count = 0usize;
        let mut pred_sum = 0.0_f64;
        let mut win_sum = 0.0_f64;
        for &(p, won) in &self.samples {
            if p >= CALIBRATION_TAIL_PROB_CUTOFF {
                count += 1;
                pred_sum += p;
                if won {
                    win_sum += 1.0;
                }
            }
        }
        if count == 0 {
            return (0, 0.0, 0.0, 0.0);
        }
        let mean_p = pred_sum / count as f64;
        let wr = win_sum / count as f64;
        (count, mean_p, wr, mean_p - wr)
    }

    fn effective_tail_scale(&self) -> f64 {
        let (tail_count, _, _, bias) = self.tail_stats();
        if tail_count < CALIBRATION_MIN_TAIL_SAMPLES || bias <= CALIBRATION_BIAS_DEADBAND {
            return STUDENT_T4_TAIL_SCALE;
        }
        let excess = bias - CALIBRATION_BIAS_DEADBAND;
        (STUDENT_T4_TAIL_SCALE + excess * 10.0).clamp(STUDENT_T4_TAIL_SCALE, MAX_DYNAMIC_TAIL_SCALE)
    }

    fn size_scale(&self) -> (Decimal, bool) {
        let (tail_count, _, _, bias) = self.tail_stats();
        if tail_count < CALIBRATION_MIN_TAIL_SAMPLES || bias <= CALIBRATION_BIAS_DEADBAND {
            return (Decimal::ONE, false);
        }
        if bias > 0.04 {
            (dec!(0.50), true)
        } else if bias > 0.02 {
            (dec!(0.75), true)
        } else {
            (Decimal::ONE, true)
        }
    }

    fn snapshot(&self) -> FairValueCalibrationSnapshot {
        let total = self.samples.len();
        let brier = if total == 0 {
            0.0
        } else {
            self.samples
                .iter()
                .map(|&(p, won)| {
                    let y = if won { 1.0 } else { 0.0 };
                    (p - y) * (p - y)
                })
                .sum::<f64>()
                / total as f64
        };
        let (tail_samples, tail_mean_predicted, tail_realized_win_rate, tail_overconfidence_bias) =
            self.tail_stats();
        let effective_tail_scale = self.effective_tail_scale();
        let (size_scale, cap_kelly_upside) = self.size_scale();

        let bin_defs = [
            ("[0.50, 0.70)", 0.50_f64, 0.70_f64),
            ("[0.70, 0.85)", 0.70_f64, 0.85_f64),
            ("[0.85, 1.00]", 0.85_f64, 1.01_f64),
        ];
        let bins = bin_defs
            .iter()
            .map(|&(label, lo, hi)| {
                let mut n = 0usize;
                let mut sp = 0.0_f64;
                let mut sw = 0.0_f64;
                for &(p, won) in &self.samples {
                    if p >= lo && p < hi {
                        n += 1;
                        sp += p;
                        if won {
                            sw += 1.0;
                        }
                    }
                }
                let mp = if n > 0 { sp / n as f64 } else { 0.0 };
                let wr = if n > 0 { sw / n as f64 } else { 0.0 };
                CalibrationBinSummary {
                    label: label.to_string(),
                    count: n,
                    mean_predicted: (mp * 10_000.0).round() / 10_000.0,
                    realized_win_rate: (wr * 10_000.0).round() / 10_000.0,
                    bias: ((mp - wr) * 10_000.0).round() / 10_000.0,
                }
            })
            .collect();

        FairValueCalibrationSnapshot {
            total_samples: total,
            brier_score: (brier * 100_000.0).round() / 100_000.0,
            tail_samples,
            tail_mean_predicted: (tail_mean_predicted * 10_000.0).round() / 10_000.0,
            tail_realized_win_rate: (tail_realized_win_rate * 10_000.0).round() / 10_000.0,
            tail_overconfidence_bias: (tail_overconfidence_bias * 10_000.0).round() / 10_000.0,
            effective_tail_scale: (effective_tail_scale * 10_000.0).round() / 10_000.0,
            size_scale,
            cap_kelly_upside,
            bins,
        }
    }
}

/// Online Fast-Slow Spot Plane & Fat-Tailed Asian TWAP Binary Fair Value Engine.
#[derive(Debug, Clone)]
pub struct AsianFairValueEngine {
    quote_fade_bps: f64,
    assets: HashMap<String, AssetFairState>,
    calibrator: FairValueCalibrator,
}

impl Default for AsianFairValueEngine {
    fn default() -> Self {
        Self::new(DEFAULT_QUOTE_FADE_BPS)
    }
}

impl AsianFairValueEngine {
    pub fn new(quote_fade_bps: f64) -> Self {
        Self {
            quote_fade_bps: quote_fade_bps.max(0.0),
            assets: HashMap::new(),
            calibrator: FairValueCalibrator::default(),
        }
    }

    pub fn quote_fade_bps(&self) -> f64 {
        self.quote_fade_bps
    }

    /// Record a verified binary settlement outcome (`actual_won`) against the
    /// predicted `fair_prob` recorded when the position was opened. Updates rolling
    /// Brier Score and dynamically tightens `effective_tail_scale` if the high-prob
    /// tail (`p >= 0.80`) systematically overestimates realized win rate.
    pub fn record_calibration_outcome(
        &mut self,
        predicted_prob: Decimal,
        actual_won: bool,
    ) -> FairValueCalibrationSnapshot {
        if let Some(p) = predicted_prob.to_f64() {
            self.calibrator.record(p, actual_won);
        }
        self.calibrator.snapshot()
    }

    /// Current rolling Brier Score, binned calibration diagnostics, and effective tail scale.
    pub fn calibration_snapshot(&self) -> FairValueCalibrationSnapshot {
        self.calibrator.snapshot()
    }

    /// Export rolling calibration samples for durable storage across restarts.
    pub fn export_calibration_state(&self) -> FairValueCalibrationState {
        self.calibrator.export_state()
    }

    /// Restore rolling calibration samples persisted in `StoreApi`.
    pub fn import_calibration_state(&mut self, state: FairValueCalibrationState) {
        self.calibrator.import_state(state);
    }

    /// Effective Student-t (`df = 4`) tail dispersion multiplier (baseline `1.15`,
    /// auto-tightening up to `1.65` under observed high-probability overconfidence).
    pub fn effective_tail_scale(&self) -> f64 {
        self.calibrator.effective_tail_scale()
    }

    /// Calibration-aware sizing throttle `(size_scale, cap_kelly_upside)` applied in
    /// the tiered Kelly sizing pipeline whenever high-probability bias exceeds deadband.
    pub fn calibration_size_scale(&self) -> (Decimal, bool) {
        self.calibrator.size_scale()
    }

    /// Explicitly seed an authoritative round-open strike `K` (e.g. fetched from
    /// Chainlink / PolyBolt round history on boot).
    pub fn seed_official_strike(
        &mut self,
        asset: &str,
        round_duration_sec: i64,
        round_slot: i64,
        strike: Decimal,
    ) {
        let Some(px) = strike.to_f64() else {
            return;
        };
        if !px.is_finite() || px <= 0.0 || round_duration_sec <= 0 || round_slot <= 0 {
            return;
        }
        let key = asset.trim().to_ascii_uppercase();
        if key.is_empty() {
            return;
        }
        let slot_idx = if round_slot >= 1_000_000_000 {
            round_slot / round_duration_sec
        } else {
            round_slot
        };
        let st = self.assets.entry(key).or_default();
        st.strikes.insert(
            (round_duration_sec, slot_idx),
            StrikeRecord {
                price: px,
                provenance: StrikeProvenance::OfficialTwap,
            },
        );
    }

    /// Ingest a zero-lag raw CEX spot tick (`{ASSET}:RAW`).
    /// Returns `(drop_2s_bps, rise_2s_bps)` over the trailing 2-second window so
    /// the host can immediately trigger Quote Fade cancellation on resting Makers.
    pub fn on_raw_spot(&mut self, asset: &str, price: Decimal, now_ms: i64) -> (f64, f64) {
        let Some(px) = price.to_f64() else {
            return (0.0, 0.0);
        };
        if !px.is_finite() || px <= 0.0 || now_ms <= 0 {
            return (0.0, 0.0);
        }
        let key = asset.trim().to_ascii_uppercase();
        if key.is_empty() {
            return (0.0, 0.0);
        }
        let st = self.assets.entry(key).or_default();
        st.last_raw_price = Some(px);
        st.last_raw_ts_ms = now_ms;
        st.update_ewma_vol(px, now_ms);
        let adj_px = px * (1.0 + st.basis_ewma);
        st.push_integral_sample(adj_px, now_ms);

        // Provisional fallback strike near round open; overwritten once boundary TWAP arrives.
        st.record_strike_if_near_open(adj_px, now_ms, StrikeProvenance::FallbackRaw);

        let push_new = st
            .fast_ring
            .back()
            .is_none_or(|(t, _, _, _)| now_ms.saturating_sub(*t) >= FAST_BUCKET_MS);
        if push_new {
            st.fast_ring.push_back((now_ms, px, px, px));
        } else if let Some(last) = st.fast_ring.back_mut() {
            last.1 = last.1.min(px);
            last.2 = last.2.max(px);
            last.3 = px;
        }
        let retain_cutoff = now_ms.saturating_sub(RAW_SPOT_FRESH_MS);
        while st
            .fast_ring
            .front()
            .is_some_and(|(t, _, _, _)| *t < retain_cutoff)
        {
            st.fast_ring.pop_front();
        }
        while st.fast_ring.len() > MAX_FAST_BUCKETS {
            st.fast_ring.pop_front();
        }

        let fade_cutoff = now_ms.saturating_sub(QUOTE_FADE_WINDOW_MS);
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &(t, b_lo, b_hi, _) in &st.fast_ring {
            if t >= fade_cutoff {
                lo = lo.min(b_lo);
                hi = hi.max(b_hi);
            }
        }
        let drop_bps = if hi.is_finite() && hi > px {
            ((hi - px) / hi) * 10_000.0
        } else {
            0.0
        };
        let rise_bps = if lo.is_finite() && lo > 0.0 && px > lo {
            ((px - lo) / lo) * 10_000.0
        } else {
            0.0
        };
        (drop_bps, rise_bps)
    }

    /// Ingest a 60-second settlement TWAP spot tick (`{ASSET}`).
    pub fn on_twap_spot(&mut self, asset: &str, price: Decimal, now_ms: i64) {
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
        let st = self.assets.entry(key).or_default();
        st.last_twap_price = Some(px);
        st.last_twap_ts_ms = now_ms;
        st.update_basis(now_ms);
        if st.last_raw_ts_ms == 0 || now_ms.saturating_sub(st.last_raw_ts_ms) > RAW_SPOT_FRESH_MS {
            st.update_ewma_vol(px, now_ms);
            st.push_integral_sample(px, now_ms);
        }
        st.record_strike_if_near_open(px, now_ms, StrikeProvenance::OfficialTwap);
    }

    /// True if a zero-lag raw CEX tick arrived for `asset` within `5s`.
    pub fn has_fresh_raw_spot(&self, asset: &str, now_ms: i64) -> bool {
        let key = asset.trim().to_ascii_uppercase();
        self.assets.get(&key).is_some_and(|st| {
            st.last_raw_ts_ms > 0 && now_ms.saturating_sub(st.last_raw_ts_ms) <= RAW_SPOT_FRESH_MS
        })
    }

    /// True if the zero-lag raw CEX spot plane has ever streamed quotes for
    /// `asset`, distinguishing a live deployment whose raw spot feed went
    /// stale/dropped from synthetic unit fixtures that run without raw spot.
    pub fn has_raw_spot_for(&self, asset: &str) -> bool {
        let key = asset.trim().to_ascii_uppercase();
        self.assets
            .get(&key)
            .is_some_and(|st| st.last_raw_ts_ms > 0)
    }

    /// Returns whether Quote Fade should immediately cancel a resting passive
    /// Maker quote on `(asset, is_up)` given trailing 2s adverse raw spot move.
    pub fn quote_fade_adverse_bps(&self, asset: &str, is_up: bool, now_ms: i64) -> Option<f64> {
        self.quote_fade_adverse_bps_with_threshold(asset, is_up, self.quote_fade_bps, now_ms)
    }

    /// Evaluates 2-second adverse raw-spot move against a custom threshold (bps).
    /// Allows tighter adverse-selection cancellation on high-price favorite makers
    /// and fresh unpaired pair bids without changing the default `12 bps` threshold.
    pub fn quote_fade_adverse_bps_with_threshold(
        &self,
        asset: &str,
        is_up: bool,
        threshold_bps: f64,
        now_ms: i64,
    ) -> Option<f64> {
        if threshold_bps <= 0.0 {
            return None;
        }
        let key = asset.trim().to_ascii_uppercase();
        let st = self.assets.get(&key)?;
        let cur = st.last_raw_price?;
        if now_ms.saturating_sub(st.last_raw_ts_ms) > QUOTE_FADE_WINDOW_MS {
            return None;
        }
        let fade_cutoff = now_ms.saturating_sub(QUOTE_FADE_WINDOW_MS);
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &(t, b_lo, b_hi, _) in &st.fast_ring {
            if t >= fade_cutoff {
                lo = lo.min(b_lo);
                hi = hi.max(b_hi);
            }
        }
        let adverse = if is_up {
            if hi.is_finite() && hi > cur {
                ((hi - cur) / hi) * 10_000.0
            } else {
                0.0
            }
        } else if lo.is_finite() && lo > 0.0 && cur > lo {
            ((cur - lo) / lo) * 10_000.0
        } else {
            0.0
        };
        (adverse >= threshold_bps).then_some(adverse)
    }

    /// Round-open strike price `K` captured for `(asset, round_duration_sec, round_slot)`,
    /// if observed near round open or explicitly seeded.
    pub fn strike_for_round(
        &self,
        asset: &str,
        round_duration_sec: i64,
        round_slot: i64,
        now_ms: i64,
    ) -> Option<Decimal> {
        let key = asset.trim().to_ascii_uppercase();
        let st = self.assets.get(&key)?;
        let rec = st.lookup_strike(round_duration_sec, round_slot, now_ms)?;
        if !rec.price.is_finite() || rec.price <= 0.0 {
            return None;
        }
        Decimal::from_f64(rec.price)
    }

    /// Analytical fat-tailed fair win probability for a default 5m binary Up/Down
    /// contract settling on the terminal 60-second TWAP.
    pub fn estimate_fair_prob(
        &self,
        asset: &str,
        is_up: bool,
        round_slot: i64,
        time_left_sec: i64,
        now_ms: i64,
    ) -> Option<FairValueEstimate> {
        self.estimate_fair_prob_for_duration(
            asset,
            is_up,
            round_slot,
            DEFAULT_ROUND_SEC,
            time_left_sec,
            now_ms,
        )
    }

    /// Analytical fat-tailed fair win probability parameterized by `round_duration_sec`
    /// (`300` for 5m, `900` for 15m, `3600` for 1h). Fails closed (`None`) if no
    /// valid round-open strike was observed for that `(asset, duration, slot)`.
    pub fn estimate_fair_prob_for_duration(
        &self,
        asset: &str,
        is_up: bool,
        round_slot: i64,
        round_duration_sec: i64,
        time_left_sec: i64,
        now_ms: i64,
    ) -> Option<FairValueEstimate> {
        let dur_sec = if round_duration_sec > 0 {
            round_duration_sec
        } else {
            DEFAULT_ROUND_SEC
        };
        if time_left_sec <= 0 || time_left_sec > dur_sec {
            return None;
        }
        let key = asset.trim().to_ascii_uppercase();
        let st = self.assets.get(&key)?;
        let strike_rec = st.lookup_strike(dur_sec, round_slot, now_ms)?;
        let strike = strike_rec.price;
        if strike <= 0.0 {
            return None;
        }
        let spot_now = if st.last_raw_ts_ms > 0
            && now_ms.saturating_sub(st.last_raw_ts_ms) <= RAW_SPOT_FRESH_MS
        {
            st.last_raw_price? * (1.0 + st.basis_ewma)
        } else {
            st.last_twap_price?
        };
        if spot_now <= 0.0 {
            return None;
        }
        let sigma = st.sigma_sec();
        let tau = (time_left_sec as f64).max(1.0);

        let (expected_twap, sd_twap, locked_fraction) = if tau > TWAP_WINDOW_SECS {
            // Terminal 60s average starts at T - 60: variance of integral over
            // [T-60, T] starting from t is sigma^2 * ((tau - 60) + 60 / 3).
            let eff_var_time = (tau - TWAP_WINDOW_SECS) + (TWAP_WINDOW_SECS / 3.0);
            let sd = spot_now * sigma * eff_var_time.sqrt();
            (spot_now, sd, 0.0)
        } else {
            // Inside the final 60s TWAP lock-in window:
            // elapsed fraction (1 - w) is already realized; remaining fraction w
            // has expected mean `spot_now` and Brownian integral SD `w * S * sigma * sqrt(tau / 3)`.
            let w = (tau / TWAP_WINDOW_SECS).clamp(0.0, 1.0);
            let locked = 1.0 - w;
            let elapsed_ms = ((TWAP_WINDOW_SECS - tau) * 1_000.0) as i64;
            let since_ms = now_ms.saturating_sub(elapsed_ms.max(1_000));
            let past_mean = st
                .time_weighted_mean(since_ms, now_ms)
                .or(st.last_twap_price)
                .unwrap_or(spot_now);
            let mu = locked * past_mean + w * spot_now;
            let sd = w * spot_now * sigma * (tau / 3.0).sqrt();
            (mu, sd, locked)
        };

        let p_up = if sd_twap <= 1e-12 {
            if expected_twap > strike { 0.995 } else { 0.005 }
        } else {
            let z = (expected_twap - strike) / sd_twap;
            let tail_scale = self.calibrator.effective_tail_scale();
            student_t4_cdf(z / tail_scale).clamp(0.005, 0.995)
        };
        let p_dir = if is_up { p_up } else { 1.0 - p_up };
        let fair_prob = Decimal::from_f64(p_dir)?.round_dp(4);
        Some(FairValueEstimate {
            fair_prob,
            expected_twap,
            strike,
            sigma_sec: sigma,
            locked_fraction,
            strike_official: strike_rec.provenance == StrikeProvenance::OfficialTwap,
        })
    }
}

/// Binary-option fractional Kelly fraction:
/// `f* = kelly_fraction * (p_fair - eff_px) / (1 - eff_px)` clamped to `[0, max_fraction]`.
pub fn binary_fractional_kelly(
    fair_prob: Decimal,
    entry_price: Decimal,
    fee_usd_per_share: Decimal,
    kelly_fraction: Decimal,
    max_fraction: Decimal,
) -> Decimal {
    let eff_px = entry_price + fee_usd_per_share.max(Decimal::ZERO);
    if eff_px <= Decimal::ZERO || eff_px >= Decimal::ONE || kelly_fraction <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let edge = fair_prob - eff_px;
    if edge <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let denom = Decimal::ONE - eff_px;
    if denom <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let raw = (edge / denom) * kelly_fraction;
    raw.min(max_fraction.max(Decimal::ZERO)).max(Decimal::ZERO)
}

/// Convert true binary edge (`p_fair - eff_px`) into a bounded position-size
/// multiplier in `[0.40, 1.35]` when edge is positive, or `0.00` when edge is
/// non-positive (`edge <= 0`), eliminating negative-EV sizing leakage.
pub fn kelly_edge_size_scale(
    fair_prob: Decimal,
    entry_price: Decimal,
    fee_usd_per_share: Decimal,
) -> Decimal {
    let eff_px = entry_price + fee_usd_per_share.max(Decimal::ZERO);
    if eff_px <= Decimal::ZERO || eff_px >= Decimal::ONE {
        return Decimal::ONE;
    }
    let edge = fair_prob - eff_px;
    if edge <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let denom = Decimal::ONE - eff_px;
    let q_kelly = (edge / denom) * dec!(0.25);
    // Anchor 1.0x at a 4% Quarter-Kelly fraction (~1.6% edge at 0.90, ~8% edge at 0.50).
    let ratio = q_kelly / dec!(0.04);
    ratio.clamp(dec!(0.40), dec!(1.35)).round_dp(2)
}

/// Continuous drawdown-adaptive risk throttle: smoothly scales down new entry
/// sizing as total account equity draws down from its session high-water mark,
/// softening tail variance before hard daily-loss breakers trip.
pub fn drawdown_size_scale(peak_equity: Decimal, current_equity: Decimal) -> Decimal {
    if peak_equity <= Decimal::ZERO || current_equity >= peak_equity {
        return Decimal::ONE;
    }
    let dd_pct = ((peak_equity - current_equity) * dec!(100)) / peak_equity;
    if dd_pct >= dec!(10) {
        dec!(0.25)
    } else if dd_pct >= dec!(6) {
        dec!(0.40)
    } else if dd_pct >= dec!(3) {
        dec!(0.70)
    } else {
        Decimal::ONE
    }
}

/// Minimum remaining round duration (seconds) before expiry required to trigger
/// an EV-optimal exit; inside the final 15s, settlement is imminent and paying
/// taker spread + fee destroys EV.
pub const EV_EXIT_MIN_TIME_LEFT_SEC: i64 = 15;
/// Minimum net EV surplus (`net_sell_px - fair_prob`) to lock in an overpriced
/// profitable bid (`4c` per share).
pub const EV_EXIT_OVERPRICED_MIN_SURPLUS: Decimal = dec!(0.04);
/// Minimum net profit above entry (`net_sell_px - entry_price`) required for
/// the overpriced take-profit arm (`2c` per share).
pub const EV_EXIT_OVERPRICED_MIN_PROFIT: Decimal = dec!(0.02);
/// Maximum fair win probability for the fair-value salvage arm (`<= 0.35`).
pub const EV_EXIT_SALVAGE_MAX_FAIR_PROB: Decimal = dec!(0.35);
/// Minimum net EV surplus (`net_sell_px - fair_prob`) required to salvage a
/// broken thesis into a lagging bid (`8c` per share).
pub const EV_EXIT_SALVAGE_MIN_EDGE: Decimal = dec!(0.08);
/// Dust bid floor below which EV-optimal liquidation is skipped (`5c`).
pub const EV_EXIT_MIN_BID_FLOOR: Decimal = dec!(0.05);

/// Classification of an analytical Fair-Value EV-optimal exit signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvExitKind {
    /// Market bid is strictly overpriced relative to analytical Fair Value and
    /// locks in net profit above entry.
    OverpricedTakeProfit,
    /// Analytical Fair Value collapsed (`<= 0.35`) while a lagging bid still
    /// offers a large positive liquidation surplus over holding to settlement.
    FairValueSalvage,
}

/// Resolved Fair-Value EV-optimal exit recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvExitSignal {
    pub kind: EvExitKind,
    pub net_sell_px: Decimal,
    pub ev_surplus: Decimal,
}

/// Evaluate whether liquidating a directional binary position at `bid_sweep_vwap`
/// strictly dominates holding to settlement under analytical Asian TWAP Fair Value:
/// `EV(sell now) = bid_sweep_vwap - fee_per_share` vs `EV(hold) = fair_prob`.
///
/// Fails closed (`None`) whenever the round-open strike is not official,
/// `time_left_sec < 15`, `bid_sweep_vwap < 0.05`, or the fee-adjusted surplus
/// does not clear the regime deadband.
pub fn evaluate_ev_exit_signal(
    entry_price: Decimal,
    fair_prob: Decimal,
    strike_official: bool,
    bid_sweep_vwap: Decimal,
    fee_per_share: Decimal,
    time_left_sec: i64,
) -> Option<EvExitSignal> {
    if !strike_official
        || entry_price <= Decimal::ZERO
        || time_left_sec < EV_EXIT_MIN_TIME_LEFT_SEC
        || bid_sweep_vwap < EV_EXIT_MIN_BID_FLOOR
    {
        return None;
    }
    let net_sell_px = (bid_sweep_vwap - fee_per_share.max(Decimal::ZERO)).max(Decimal::ZERO);
    let ev_surplus = net_sell_px - fair_prob;
    if net_sell_px >= entry_price + EV_EXIT_OVERPRICED_MIN_PROFIT
        && ev_surplus >= EV_EXIT_OVERPRICED_MIN_SURPLUS
    {
        return Some(EvExitSignal {
            kind: EvExitKind::OverpricedTakeProfit,
            net_sell_px,
            ev_surplus,
        });
    }
    if fair_prob <= EV_EXIT_SALVAGE_MAX_FAIR_PROB && ev_surplus >= EV_EXIT_SALVAGE_MIN_EDGE {
        return Some(EvExitSignal {
            kind: EvExitKind::FairValueSalvage,
            net_sell_px,
            ev_surplus,
        });
    }
    None
}

/// Closed-form Student-t CDF with `df = 4` degrees of freedom:
/// `F_4(x) = 0.5 + (x / (2 * sqrt(x^2 + 4))) * (1 + 2 / (x^2 + 4))`.
/// Exact to machine precision, strictly symmetric (`F(-x) = 1 - F(x)`), and
/// properly captures leptokurtic tail risk in short-horizon crypto returns.
fn student_t4_cdf(x: f64) -> f64 {
    let denom = x * x + 4.0;
    let term = (x / (2.0 * denom.sqrt())) * (1.0 + 2.0 / denom);
    (0.5 + term).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_raw_spot_asset_parses_suffix_cleanly() {
        assert_eq!(split_raw_spot_asset("BTC:RAW"), ("BTC", true));
        assert_eq!(split_raw_spot_asset("BTC"), ("BTC", false));
        assert_eq!(split_raw_spot_asset(":RAW"), (":RAW", false));
    }

    #[test]
    fn quote_fade_triggers_only_on_adverse_raw_spot_move() {
        let mut fv = AsianFairValueEngine::new(12.0);
        let t0 = 1_700_000_000_000i64;
        fv.on_raw_spot("BTC", dec!(60000), t0);
        // -15bps drop in 1s -> adverse for UP bid, NOT adverse for DOWN bid.
        let (drop_bps, rise_bps) = fv.on_raw_spot("BTC", dec!(59910), t0 + 1_000);
        assert!(drop_bps >= 14.9);
        assert!(rise_bps < 0.1);
        assert!(fv.quote_fade_adverse_bps("BTC", true, t0 + 1_000).is_some());
        assert!(
            fv.quote_fade_adverse_bps("BTC", false, t0 + 1_000)
                .is_none()
        );
    }

    #[test]
    fn asian_twap_fair_value_locks_in_during_final_60s() {
        let mut fv = AsianFairValueEngine::default();
        let slot = 5_700_000i64;
        let t_open = slot * 300_000;
        // Strike K = 60000 at round open
        fv.on_twap_spot("BTC", dec!(60000), t_open + 1_000);
        // During the final 60s (240s..280s), BTC trades steadily at 60090 (+15bps above strike)
        for sec in 240..=280 {
            fv.on_raw_spot("BTC", dec!(60090), t_open + sec * 1_000);
        }
        // At 20s left (67% of 60s TWAP locked above strike), UP fair prob should be very high (> 0.90)
        let est = fv
            .estimate_fair_prob("BTC", true, slot, 20, t_open + 280_000)
            .expect("fair value available");
        assert!(est.strike_official);
        assert!(est.locked_fraction > 0.65);
        assert!(
            est.fair_prob > dec!(0.90),
            "expected high locked-in UP prob, got {}",
            est.fair_prob
        );
        let est_dn = fv
            .estimate_fair_prob("BTC", false, slot, 20, t_open + 280_000)
            .expect("down fair value");
        assert!((est.fair_prob + est_dn.fair_prob - Decimal::ONE).abs() <= dec!(0.001));
    }

    #[test]
    fn official_twap_overwrites_raw_fallback_strike_and_midround_boot_fails_closed() {
        let mut fv = AsianFairValueEngine::default();
        let slot = 5_700_000i64;
        let t_open = slot * 300_000;
        // 10Hz raw spot arrives first at +100ms with a displaced price.
        fv.on_raw_spot("BTC", dec!(60050), t_open + 100);
        let prov = fv
            .estimate_fair_prob("BTC", true, slot, 298, t_open + 2_000)
            .expect("provisional strike available");
        assert!(!prov.strike_official);
        assert!((prov.strike - 60_050.0).abs() < 1e-6);

        // Authoritative boundary TWAP arrives at +2s -> overwrites provisional strike.
        fv.on_twap_spot("BTC", dec!(60000), t_open + 2_000);
        let official = fv
            .estimate_fair_prob("BTC", true, slot, 297, t_open + 3_000)
            .expect("official strike available");
        assert!(official.strike_official);
        assert!((official.strike - 60_000.0).abs() < 1e-6);
        assert_eq!(
            fv.strike_for_round("BTC", 300, slot, t_open + 3_000),
            Some(dec!(60000))
        );

        // Booting mid-round (+90s past open) for an unseen asset fails closed (`None`).
        fv.on_twap_spot("ETH", dec!(3000), t_open + 90_000);
        assert!(
            fv.estimate_fair_prob("ETH", true, slot, 210, t_open + 90_000)
                .is_none(),
            "mid-round boot must not fabricate an open strike"
        );
        assert_eq!(fv.strike_for_round("ETH", 300, slot, t_open + 90_000), None);
    }

    #[test]
    fn multi_horizon_15m_round_pricing_works_and_student_t4_has_fatter_tails() {
        let mut fv = AsianFairValueEngine::default();
        let slot_15m = 1_900_000i64;
        let t_open = slot_15m * 900_000;
        fv.on_twap_spot("BTC", dec!(60000), t_open + 1_000);
        fv.on_raw_spot("BTC", dec!(60120), t_open + 300_000);
        let est = fv
            .estimate_fair_prob_for_duration("BTC", true, slot_15m, 900, 600, t_open + 300_000)
            .expect("15m fair value should be priced");
        assert!(est.strike_official);
        assert!(est.fair_prob > dec!(0.50) && est.fair_prob < dec!(0.99));

        // Verify Student-t4 fat-tail discipline: at z=2.5, Gaussian would be ~0.9938,
        // whereas scaled Student-t4 stays conservatively below 0.975.
        let p_t4 = student_t4_cdf(2.5 / STUDENT_T4_TAIL_SCALE);
        assert!(
            p_t4 < 0.975 && p_t4 > 0.93,
            "expected fat-tailed probability in (0.93, 0.975), got {p_t4}"
        );
        assert!((student_t4_cdf(0.0) - 0.5).abs() < 1e-12);
        assert!((student_t4_cdf(2.0) + student_t4_cdf(-2.0) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn fractional_kelly_and_drawdown_scaling_behave_monotonically() {
        // Negative or zero edge -> 0 Kelly and 0 Kelly size scale (no negative-EV leakage)
        assert_eq!(
            binary_fractional_kelly(
                dec!(0.80),
                dec!(0.85),
                Decimal::ZERO,
                dec!(0.25),
                dec!(0.05)
            ),
            Decimal::ZERO
        );
        assert_eq!(
            kelly_edge_size_scale(dec!(0.84), dec!(0.85), Decimal::ZERO),
            Decimal::ZERO
        );
        assert_eq!(
            kelly_edge_size_scale(dec!(0.85), dec!(0.85), Decimal::ZERO),
            Decimal::ZERO
        );
        // Positive edge: fair 0.94 vs price 0.85 -> edge 0.09 / 0.15 = 0.60 * 0.25 = 0.15 -> capped 0.05
        assert_eq!(
            binary_fractional_kelly(
                dec!(0.94),
                dec!(0.85),
                Decimal::ZERO,
                dec!(0.25),
                dec!(0.05)
            ),
            dec!(0.05)
        );
        // Stronger edge gets higher size multiplier than thin edge, and exceeds 1.0x up to 1.35x
        let thin = kelly_edge_size_scale(dec!(0.86), dec!(0.85), Decimal::ZERO);
        let strong = kelly_edge_size_scale(dec!(0.93), dec!(0.85), Decimal::ZERO);
        assert!(thin >= dec!(0.40));
        assert!(strong > Decimal::ONE && strong <= dec!(1.35));
        assert!(strong > thin);

        assert_eq!(drawdown_size_scale(dec!(1000), dec!(1000)), Decimal::ONE);
        assert_eq!(drawdown_size_scale(dec!(1000), dec!(960)), dec!(0.70));
        assert_eq!(drawdown_size_scale(dec!(1000), dec!(930)), dec!(0.40));
        assert_eq!(drawdown_size_scale(dec!(1000), dec!(880)), dec!(0.25));
    }

    #[test]
    fn online_calibration_tracks_brier_and_tightens_overconfident_tail_scale() {
        let mut eng = AsianFairValueEngine::default();
        let slot = 6_000_000_i64;
        let open_ms = slot * 300_000;
        eng.seed_official_strike("BTC", 300, slot, dec!(100_000));
        eng.on_twap_spot("BTC", dec!(100_180), open_ms + 240_000);
        eng.on_raw_spot("BTC", dec!(100_180), open_ms + 240_000);

        let before = eng
            .estimate_fair_prob("BTC", true, slot, 60, open_ms + 240_000)
            .expect("baseline fair prob");
        assert!((eng.effective_tail_scale() - STUDENT_T4_TAIL_SCALE).abs() < 1e-9);

        // Feed 20 high-probability predictions at 0.92 where realized win rate is only 75% (15/20):
        // systematic +17% overconfidence must widen tail scale and throttle leverage.
        for i in 0..20 {
            let won = i < 15;
            eng.record_calibration_outcome(dec!(0.92), won);
        }
        let snap = eng.calibration_snapshot();
        assert_eq!(snap.total_samples, 20);
        assert_eq!(snap.tail_samples, 20);
        assert!(snap.brier_score > 0.20);
        assert!(snap.tail_overconfidence_bias > 0.15);
        assert!(
            snap.effective_tail_scale > STUDENT_T4_TAIL_SCALE + 0.40,
            "expected dynamic tail scale to tighten, got {}",
            snap.effective_tail_scale
        );
        assert_eq!(snap.size_scale, dec!(0.50));
        assert!(snap.cap_kelly_upside);

        let after = eng
            .estimate_fair_prob("BTC", true, slot, 60, open_ms + 240_000)
            .expect("recalibrated fair prob");
        assert!(
            after.fair_prob < before.fair_prob,
            "tightened tail scale must produce a strictly more conservative high-prob estimate ({} vs {})",
            after.fair_prob,
            before.fair_prob
        );
    }

    #[test]
    fn raw_outlier_tick_is_winsorized_and_basis_tracks_at_twap_cadence() {
        let mut fv = AsianFairValueEngine::default();
        let slot = 5_700_000i64;
        let t_open = slot * 300_000;

        // Seed calm 1 Hz official TWAP and matching raw spot (zero basis).
        for sec in 0..=30 {
            let t = t_open + sec * 1_000;
            let px = dec!(60000) + Decimal::from(sec % 2);
            fv.on_twap_spot("BTC", px, t);
            fv.on_raw_spot("BTC", px, t);
        }
        let calm_est = fv
            .estimate_fair_prob("BTC", true, slot, 120, t_open + 30_000)
            .expect("calm estimate available");

        // Inject a single isolated +50 bps raw outlier print and immediate revert.
        fv.on_raw_spot("BTC", dec!(60300), t_open + 31_000);
        fv.on_raw_spot("BTC", dec!(60000), t_open + 32_000);
        let after_est = fv
            .estimate_fair_prob("BTC", true, slot, 120, t_open + 32_000)
            .expect("post-outlier estimate available");
        assert!(
            after_est.sigma_sec < calm_est.sigma_sec * 2.0,
            "single raw outlier must be winsorized instead of exploding sigma: before={} after={}",
            calm_est.sigma_sec,
            after_est.sigma_sec
        );

        // Rapid 20 Hz raw ticks ahead of lagging TWAP must not collapse basis_ewma.
        let mut fv2 = AsianFairValueEngine::default();
        fv2.on_twap_spot("ETH", dec!(3000), t_open + 1_000);
        fv2.on_raw_spot("ETH", dec!(3000), t_open + 1_000);
        for k in 1..=20 {
            fv2.on_raw_spot("ETH", dec!(3006), t_open + 1_000 + k * 50); // +20 bps live move
        }
        let lead_est = fv2
            .estimate_fair_prob("ETH", true, slot, 120, t_open + 2_000)
            .expect("lead estimate available");
        assert!(
            lead_est.expected_twap > 3005.0,
            "20Hz raw move must preserve full live lead without basis overshooting, got {}",
            lead_est.expected_twap
        );
    }

    #[test]
    fn calibration_state_export_import_round_trips_brier_and_tail_scale() {
        let mut eng = AsianFairValueEngine::default();
        for i in 0..20 {
            eng.record_calibration_outcome(dec!(0.92), i < 15);
        }
        let before = eng.calibration_snapshot();
        let exported = eng.export_calibration_state();
        let json = serde_json::to_string(&exported).expect("serialize calibration state");

        let restored_state: FairValueCalibrationState =
            serde_json::from_str(&json).expect("deserialize calibration state");
        let mut rebooted = AsianFairValueEngine::default();
        rebooted.import_calibration_state(restored_state);

        assert_eq!(rebooted.calibration_snapshot(), before);
        assert_eq!(rebooted.calibration_size_scale(), (dec!(0.50), true));
    }

    #[test]
    fn ev_exit_signal_triggers_overpriced_tp_and_salvage_with_fail_closed_guards() {
        // Arm 1: OverpricedTakeProfit (entry 0.72, fair 0.78, bid_vwap 0.85, fee 0.01 -> net 0.84, surplus +0.06)
        let tp = evaluate_ev_exit_signal(dec!(0.72), dec!(0.78), true, dec!(0.85), dec!(0.01), 60)
            .expect("overpriced bid should trigger OverpricedTakeProfit");
        assert_eq!(tp.kind, EvExitKind::OverpricedTakeProfit);
        assert_eq!(tp.net_sell_px, dec!(0.84));
        assert_eq!(tp.ev_surplus, dec!(0.06));

        // Fee-adjusted deadband: surplus 0.03 < 0.04 -> hold
        assert_eq!(
            evaluate_ev_exit_signal(dec!(0.72), dec!(0.81), true, dec!(0.85), dec!(0.01), 60),
            None
        );

        // Arm 2: FairValueSalvage (entry 0.65, fair 0.22, bid_vwap 0.35, fee 0.01 -> net 0.34, surplus +0.12)
        let salvage =
            evaluate_ev_exit_signal(dec!(0.65), dec!(0.22), true, dec!(0.35), dec!(0.01), 45)
                .expect("collapsed fair value with lagging bid should trigger salvage");
        assert_eq!(salvage.kind, EvExitKind::FairValueSalvage);
        assert_eq!(salvage.net_sell_px, dec!(0.34));
        assert_eq!(salvage.ev_surplus, dec!(0.12));

        // Fail-closed guards: non-official strike, < 15s left, dust bid < 0.05
        assert_eq!(
            evaluate_ev_exit_signal(dec!(0.72), dec!(0.78), false, dec!(0.85), dec!(0.01), 60),
            None
        );
        assert_eq!(
            evaluate_ev_exit_signal(dec!(0.72), dec!(0.78), true, dec!(0.85), dec!(0.01), 14),
            None
        );
        assert_eq!(
            evaluate_ev_exit_signal(dec!(0.50), dec!(0.01), true, dec!(0.04), dec!(0.00), 60),
            None
        );
    }
}
