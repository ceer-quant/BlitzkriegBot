//! SRE guardrails: entry-only slippage tolerances, live-only reconciliation
//! drift detection, and an OS-thread main-loop heartbeat watchdog.

use crate::notify::NotifyDispatcher;
use blitzkrieg_market_api::{AlertEventType, AlertLevel, SystemAlertEvent};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

/// Default entry-only slippage tolerance (absolute price difference, e.g. 2 cents).
pub const DEFAULT_MAX_SLIPPAGE_TOLERANCE: Decimal = dec!(0.02);
/// Minimum realized Taker BUY fills before applying a slippage penalty.
pub const MIN_SLIPPAGE_SAMPLES: usize = 5;
/// Rolling window size of realized slippage samples retained per strategy.
pub const MAX_SLIPPAGE_SAMPLES_PER_STRATEGY: usize = 32;
/// Upper bound on distinct strategy keys tracked for realized slippage.
pub const MAX_SLIPPAGE_STRATEGIES: usize = 64;
/// Cap on per-fill realized slippage penalty (5c) so a single outlier cannot brick a strategy.
pub const MAX_SLIPPAGE_PENALTY: Decimal = dec!(0.05);
/// Realized taker slippage threshold above which Smart-Route Maker->Taker upgrades are suppressed.
pub const TAKER_UPGRADE_SUPPRESS_THRESHOLD: Decimal = dec!(0.02);
/// StoreApi `account_settings` key for persisting rolling realized taker slippage.
pub const REALIZED_SLIPPAGE_SETTING: &str = "quant.realized_slippage.v1";
/// StoreApi `account_settings` key for persisting rolling 5s Maker markout adverse cost.
pub const MAKER_MARKOUT_SETTING: &str = "quant.maker_markout.v1";
/// Minimum 5s post-fill Maker markout observations before applying an adverse-selection penalty.
pub const MIN_MAKER_MARKOUT_SAMPLES: usize = 5;
/// Rolling window size of 5s Maker markout samples retained per strategy.
pub const MAX_MAKER_MARKOUT_SAMPLES_PER_STRATEGY: usize = 32;
/// Upper bound on distinct strategy keys tracked for Maker markout.
pub const MAX_MAKER_MARKOUT_STRATEGIES: usize = 64;
/// Cap on per-fill 5s Maker markout adverse cost (5c) so a single outlier cannot brick a strategy.
pub const MAX_MAKER_MARKOUT_PENALTY: Decimal = dec!(0.05);
/// Rolling Maker markout threshold (1.5c) at which Quote Fade tightens to 70% of base bps.
pub const MAKER_MARKOUT_QUOTE_FADE_TRIGGER: Decimal = dec!(0.015);
/// Rolling Maker markout threshold (3.0c) at which Quote Fade tightens to 50% of base bps.
pub const MAKER_MARKOUT_QUOTE_FADE_SEVERE: Decimal = dec!(0.03);
/// Hard floor (bps) below which adaptive Quote Fade never tightens.
pub const QUOTE_FADE_MIN_FLOOR_BPS: f64 = 4.0;
/// Default live reconciliation check interval in seconds (5 minutes).
pub const DEFAULT_RECONCILE_INTERVAL_SECS: u64 = 300;
/// Default live balance drift ratio threshold (1%).
pub const DEFAULT_RECONCILE_DRIFT_PCT: Decimal = dec!(0.01);
/// Default live balance drift absolute threshold (5 USD).
pub const DEFAULT_RECONCILE_DRIFT_USD: Decimal = dec!(5);
/// Default production main-loop watchdog timeout in seconds (10s).
pub const DEFAULT_WATCHDOG_TIMEOUT_SECS: u64 = 10;

/// Threshold configuration for live-only balance reconciliation auto-freeze.
#[derive(Debug, Clone)]
pub struct ReconcileDriftConfig {
    pub interval_secs: u64,
    pub max_drift_pct: Decimal,
    pub max_drift_usd: Decimal,
}

impl Default for ReconcileDriftConfig {
    fn default() -> Self {
        Self {
            interval_secs: DEFAULT_RECONCILE_INTERVAL_SECS,
            max_drift_pct: DEFAULT_RECONCILE_DRIFT_PCT,
            max_drift_usd: DEFAULT_RECONCILE_DRIFT_USD,
        }
    }
}

/// Recorded balance divergence that breached either the absolute or relative bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftViolation {
    pub local_usd: Decimal,
    pub venue_usd: Decimal,
    pub abs_diff_usd: Decimal,
    pub pct_diff: Option<Decimal>,
}

/// Compare local ledger balance against venue balance.
/// Returns `Some(DriftViolation)` when `abs_diff > max_drift_usd` OR
/// `(local_usd > 0 && abs_diff / local_usd > max_drift_pct)`.
pub fn evaluate_balance_drift(
    local_usd: Decimal,
    venue_usd: Decimal,
    cfg: &ReconcileDriftConfig,
) -> Option<DriftViolation> {
    let abs_diff_usd = (local_usd - venue_usd).abs();
    let pct_diff = if local_usd > Decimal::ZERO {
        Some(abs_diff_usd / local_usd)
    } else {
        None
    };
    let usd_breach = cfg.max_drift_usd > Decimal::ZERO && abs_diff_usd > cfg.max_drift_usd;
    let pct_breach =
        cfg.max_drift_pct > Decimal::ZERO && pct_diff.is_some_and(|pct| pct > cfg.max_drift_pct);
    if usd_breach || pct_breach {
        Some(DriftViolation {
            local_usd,
            venue_usd,
            abs_diff_usd,
            pct_diff,
        })
    } else {
        None
    }
}

/// Atomic heartbeat watchdog monitored by a dedicated OS thread so even a
/// stalled Tokio runtime triggers recovery (`exit(1)` under systemd).
#[derive(Clone)]
pub struct MainLoopWatchdog {
    last_beat_ms: Arc<AtomicI64>,
    stopped: Arc<AtomicBool>,
    timeout_ms: i64,
}

impl MainLoopWatchdog {
    /// Create a disabled watchdog (`timeout_secs == 0`) that spawns no thread.
    pub fn disabled() -> Self {
        Self {
            last_beat_ms: Arc::new(AtomicI64::new(0)),
            stopped: Arc::new(AtomicBool::new(true)),
            timeout_ms: 0,
        }
    }

    /// Spawn the production OS-thread watchdog that calls `std::process::exit(1)`
    /// if the main loop fails to beat within `timeout_secs`.
    pub fn spawn_production(timeout_secs: u64, notify: Arc<NotifyDispatcher>, now_ms: i64) -> Self {
        Self::spawn_with_callback(timeout_secs, Duration::from_secs(1), notify, now_ms, || {
            std::process::exit(1)
        })
    }

    /// Spawn a watchdog with a custom check interval and stall callback (used by tests).
    pub fn spawn_with_callback<F>(
        timeout_secs: u64,
        poll_interval: Duration,
        notify: Arc<NotifyDispatcher>,
        initial_now_ms: i64,
        on_stall: F,
    ) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        if timeout_secs == 0 {
            return Self::disabled();
        }
        let timeout_ms = (timeout_secs as i64).saturating_mul(1_000);
        let last_beat_ms = Arc::new(AtomicI64::new(initial_now_ms));
        let stopped = Arc::new(AtomicBool::new(false));

        let beat_ref = Arc::clone(&last_beat_ms);
        let stop_ref = Arc::clone(&stopped);
        let _ = std::thread::Builder::new()
            .name("bk-sre-watchdog".to_string())
            .spawn(move || {
                while !stop_ref.load(Ordering::Relaxed) {
                    std::thread::sleep(poll_interval);
                    if stop_ref.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = blitzkrieg_market_api::net::now_ms();
                    let last = beat_ref.load(Ordering::Relaxed);
                    let elapsed = now.saturating_sub(last);
                    if elapsed > timeout_ms {
                        tracing::error!(
                            elapsed_ms = elapsed,
                            timeout_ms,
                            "SRE watchdog tripped: main loop heartbeat stalled"
                        );
                        let _ = notify.emit(SystemAlertEvent {
                            level: AlertLevel::Critical,
                            event_type: AlertEventType::WatchdogTripped,
                            account_id: None,
                            venue: None,
                            message: format!(
                                "main loop heartbeat stalled for {elapsed}ms (limit {timeout_ms}ms); exiting for supervisor restart"
                            ),
                            timestamp_ms: now,
                        });
                        std::thread::sleep(Duration::from_millis(200));
                        on_stall();
                        return;
                    }
                }
            });

        Self {
            last_beat_ms,
            stopped,
            timeout_ms,
        }
    }

    /// Record a fresh main-loop heartbeat timestamp (epoch ms).
    pub fn beat(&self, now_ms: i64) {
        if self.timeout_ms > 0 {
            self.last_beat_ms.store(now_ms, Ordering::Relaxed);
        }
    }

    /// Stop the watchdog thread cleanly on graceful shutdown.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    pub fn is_armed(&self) -> bool {
        self.timeout_ms > 0
    }
}

/// Serializable rolling per-strategy execution-friction samples persisted via `StoreApi`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionFrictionState {
    pub samples: HashMap<String, Vec<Decimal>>,
}

/// Bounded per-strategy tracker of signed realized BUY implementation shortfall
/// (`fill_price - arrival_ask`, symmetrically bounded to `[-MAX_SLIPPAGE_PENALTY, +MAX_SLIPPAGE_PENALTY]`
/// inside the rolling window and floored at 0 only at output to avoid Jensen's
/// inequality upward bias on zero-mean quote jitter).
///
/// Feeds realized execution friction back into:
/// 1. Pre-trade EV admission (`fair_value_negative_ev` in `admission/mod.rs`),
/// 2. EV-ranked signal arbitration and Fractional Kelly sizing (`evaluate.rs`), and
/// 3. Smart-Route Maker->Taker upgrade suppression when rolling realized slippage
///    exceeds [`TAKER_UPGRADE_SUPPRESS_THRESHOLD`].
#[derive(Debug, Default, Clone)]
pub struct RealizedSlippageTracker {
    samples: HashMap<String, VecDeque<Decimal>>,
}

impl RealizedSlippageTracker {
    /// Record one realized Taker BUY fill's signed implementation shortfall against
    /// the arrival-time `best_ask` (or order limit price fallback).
    pub fn record_buy_fill(&mut self, strategy: &str, arrival_price: Decimal, fill_price: Decimal) {
        if strategy.is_empty() || arrival_price <= Decimal::ZERO || fill_price <= Decimal::ZERO {
            return;
        }
        if !self.samples.contains_key(strategy) && self.samples.len() >= MAX_SLIPPAGE_STRATEGIES {
            return;
        }
        let slip = (fill_price - arrival_price)
            .max(-MAX_SLIPPAGE_PENALTY)
            .min(MAX_SLIPPAGE_PENALTY);
        let q = self
            .samples
            .entry(strategy.to_string())
            .or_insert_with(|| VecDeque::with_capacity(MAX_SLIPPAGE_SAMPLES_PER_STRATEGY));
        if q.len() >= MAX_SLIPPAGE_SAMPLES_PER_STRATEGY {
            q.pop_front();
        }
        q.push_back(slip);
    }

    /// Rolling mean realized taker slippage (in price units, floored at 0 on
    /// output and rounded to 4dp). Returns `0` during cold start
    /// (`samples < MIN_SLIPPAGE_SAMPLES`).
    pub fn expected_taker_slippage(&self, strategy: &str) -> Decimal {
        let Some(q) = self.samples.get(strategy) else {
            return Decimal::ZERO;
        };
        if q.len() < MIN_SLIPPAGE_SAMPLES {
            return Decimal::ZERO;
        }
        let sum: Decimal = q.iter().copied().sum();
        (sum / Decimal::from(q.len() as u64))
            .max(Decimal::ZERO)
            .round_dp(4)
    }

    /// Whether Smart-Route Maker->Taker crossing should be suppressed for `strategy`
    /// because rolling realized taker slippage exceeds [`TAKER_UPGRADE_SUPPRESS_THRESHOLD`].
    pub fn should_suppress_taker_upgrade(&self, strategy: &str) -> bool {
        self.expected_taker_slippage(strategy) > TAKER_UPGRADE_SUPPRESS_THRESHOLD
    }

    /// Number of realized slippage samples currently retained for `strategy`.
    pub fn sample_count(&self, strategy: &str) -> usize {
        self.samples.get(strategy).map_or(0, VecDeque::len)
    }

    /// Export rolling realized slippage samples for durable persistence across restarts.
    pub fn export_state(&self) -> ExecutionFrictionState {
        ExecutionFrictionState {
            samples: self
                .samples
                .iter()
                .map(|(k, q)| (k.clone(), q.iter().copied().collect()))
                .collect(),
        }
    }

    /// Sorted list of all strategies currently tracked by this slippage window.
    pub fn tracked_strategies(&self) -> Vec<String> {
        let mut names: Vec<String> = self.samples.keys().cloned().collect();
        names.sort();
        names
    }

    /// Restore rolling realized slippage samples persisted in `StoreApi`,
    /// re-enforcing strategy count, window length, and per-sample penalty bounds.
    pub fn import_state(&mut self, state: ExecutionFrictionState) {
        self.samples.clear();
        let mut entries: Vec<(String, Vec<Decimal>)> = state.samples.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (strategy, vals) in entries {
            if strategy.is_empty() || self.samples.len() >= MAX_SLIPPAGE_STRATEGIES {
                continue;
            }
            let mut q = VecDeque::with_capacity(MAX_SLIPPAGE_SAMPLES_PER_STRATEGY);
            for v in vals {
                let clamped = v.max(-MAX_SLIPPAGE_PENALTY).min(MAX_SLIPPAGE_PENALTY);
                if q.len() >= MAX_SLIPPAGE_SAMPLES_PER_STRATEGY {
                    q.pop_front();
                }
                q.push_back(clamped);
            }
            if !q.is_empty() {
                self.samples.insert(strategy, q);
            }
        }
    }
}

/// Bounded per-strategy tracker of signed 5-second post-fill Maker adverse selection
/// (`(ref_price - markout_price)` clamped symmetrically to
/// `[-MAX_MAKER_MARKOUT_PENALTY, +MAX_MAKER_MARKOUT_PENALTY]` in the rolling window
/// and floored at 0 only at output, eliminating Jensen's inequality upward bias on
/// zero-drift random walks).
///
/// Closes the passive-Maker pricing gap by feeding realized adverse markout into:
/// 1. Pre-trade EV admission (`fair_value_negative_ev` in `admission/mod.rs`),
/// 2. EV-ranked signal arbitration and Fractional Kelly sizing (`evaluate.rs`), and
/// 3. Adaptive Quote Fade threshold tightening (`cancel_adverse_spot_makers`).
#[derive(Debug, Default, Clone)]
pub struct MakerMarkoutTracker {
    samples: HashMap<String, VecDeque<Decimal>>,
}

impl MakerMarkoutTracker {
    /// Record one signed 5s post-fill Maker BUY markout observation
    /// (positive = adverse drop after fill; negative = favorable move after fill).
    pub fn record_maker_markout(
        &mut self,
        strategy: &str,
        ref_price: Decimal,
        markout_price: Decimal,
    ) {
        if strategy.is_empty() || ref_price <= Decimal::ZERO || markout_price < Decimal::ZERO {
            return;
        }
        if !self.samples.contains_key(strategy)
            && self.samples.len() >= MAX_MAKER_MARKOUT_STRATEGIES
        {
            return;
        }
        let signed_markout = (ref_price - markout_price)
            .max(-MAX_MAKER_MARKOUT_PENALTY)
            .min(MAX_MAKER_MARKOUT_PENALTY);
        let q = self
            .samples
            .entry(strategy.to_string())
            .or_insert_with(|| VecDeque::with_capacity(MAX_MAKER_MARKOUT_SAMPLES_PER_STRATEGY));
        if q.len() >= MAX_MAKER_MARKOUT_SAMPLES_PER_STRATEGY {
            q.pop_front();
        }
        q.push_back(signed_markout);
    }

    /// Rolling mean 5s Maker adverse markout cost (in price units, floored at 0
    /// on output and rounded to 4dp). Returns `0` during cold start
    /// (`samples < MIN_MAKER_MARKOUT_SAMPLES`).
    pub fn expected_maker_adverse_cost(&self, strategy: &str) -> Decimal {
        let Some(q) = self.samples.get(strategy) else {
            return Decimal::ZERO;
        };
        if q.len() < MIN_MAKER_MARKOUT_SAMPLES {
            return Decimal::ZERO;
        }
        let sum: Decimal = q.iter().copied().sum();
        (sum / Decimal::from(q.len() as u64))
            .max(Decimal::ZERO)
            .round_dp(4)
    }

    /// Adaptive Quote Fade threshold (bps) for `strategy` given the engine's
    /// baseline `base_bps`. Strategies experiencing elevated 5s adverse markout
    /// automatically cancel resting passive quotes on smaller adverse spot moves.
    pub fn quote_fade_threshold_bps(&self, strategy: &str, base_bps: f64) -> f64 {
        if !base_bps.is_finite() || base_bps <= 0.0 {
            return 0.0;
        }
        let cost = self.expected_maker_adverse_cost(strategy);
        if cost >= MAKER_MARKOUT_QUOTE_FADE_SEVERE {
            (base_bps * 0.50)
                .max(QUOTE_FADE_MIN_FLOOR_BPS)
                .min(base_bps)
        } else if cost >= MAKER_MARKOUT_QUOTE_FADE_TRIGGER {
            (base_bps * 0.70).max(5.0).min(base_bps)
        } else {
            base_bps
        }
    }

    /// Number of 5s Maker markout samples currently retained for `strategy`.
    pub fn sample_count(&self, strategy: &str) -> usize {
        self.samples.get(strategy).map_or(0, VecDeque::len)
    }

    /// Sorted list of all strategies currently tracked by this markout window.
    pub fn tracked_strategies(&self) -> Vec<String> {
        let mut names: Vec<String> = self.samples.keys().cloned().collect();
        names.sort();
        names
    }

    /// Export rolling Maker markout samples for durable persistence across restarts.
    pub fn export_state(&self) -> ExecutionFrictionState {
        ExecutionFrictionState {
            samples: self
                .samples
                .iter()
                .map(|(k, q)| (k.clone(), q.iter().copied().collect()))
                .collect(),
        }
    }

    /// Restore rolling Maker markout samples persisted in `StoreApi`,
    /// re-enforcing strategy count, window length, and per-sample penalty bounds.
    pub fn import_state(&mut self, state: ExecutionFrictionState) {
        self.samples.clear();
        let mut entries: Vec<(String, Vec<Decimal>)> = state.samples.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (strategy, vals) in entries {
            if strategy.is_empty() || self.samples.len() >= MAX_MAKER_MARKOUT_STRATEGIES {
                continue;
            }
            let mut q = VecDeque::with_capacity(MAX_MAKER_MARKOUT_SAMPLES_PER_STRATEGY);
            for v in vals {
                let clamped = v
                    .max(-MAX_MAKER_MARKOUT_PENALTY)
                    .min(MAX_MAKER_MARKOUT_PENALTY);
                if q.len() >= MAX_MAKER_MARKOUT_SAMPLES_PER_STRATEGY {
                    q.pop_front();
                }
                q.push_back(clamped);
            }
            if !q.is_empty() {
                self.samples.insert(strategy, q);
            }
        }
    }
}

/// Unified per-strategy execution friction snapshot combining realized Taker
/// slippage and 5s passive Maker adverse markout for observability and reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StrategyFrictionSummary {
    pub strategy: String,
    pub taker_samples: usize,
    #[serde(with = "crate::decimal")]
    pub expected_taker_slippage: Decimal,
    pub taker_upgrade_suppressed: bool,
    pub maker_samples: usize,
    #[serde(with = "crate::decimal")]
    pub expected_maker_adverse_cost: Decimal,
    pub effective_quote_fade_bps: f64,
}

/// Build deterministic per-strategy execution friction summaries across both
/// Taker implementation shortfall and Maker 5s adverse markout trackers.
pub fn execution_friction_summaries(
    slip: &RealizedSlippageTracker,
    markout: &MakerMarkoutTracker,
    base_fade_bps: f64,
) -> Vec<StrategyFrictionSummary> {
    let mut keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    keys.extend(slip.tracked_strategies());
    keys.extend(markout.tracked_strategies());
    keys.into_iter()
        .map(|strategy| StrategyFrictionSummary {
            taker_samples: slip.sample_count(&strategy),
            expected_taker_slippage: slip.expected_taker_slippage(&strategy),
            taker_upgrade_suppressed: slip.should_suppress_taker_upgrade(&strategy),
            maker_samples: markout.sample_count(&strategy),
            expected_maker_adverse_cost: markout.expected_maker_adverse_cost(&strategy),
            effective_quote_fade_bps: markout.quote_fade_threshold_bps(&strategy, base_fade_bps),
            strategy,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FillPolicy, Mode, OrderRequest, Side};
    use crate::service::{Core, CoreConfig};
    use blitzkrieg_market_api::{BoxFuture, NotifyPlugin};
    use std::sync::Mutex;

    struct CapturePlugin {
        seen: Arc<Mutex<Vec<SystemAlertEvent>>>,
    }

    impl NotifyPlugin for CapturePlugin {
        fn name(&self) -> &str {
            "capture"
        }

        fn min_level(&self) -> AlertLevel {
            AlertLevel::Info
        }

        fn send_alert<'a>(
            &'a self,
            event: &'a SystemAlertEvent,
        ) -> BoxFuture<'a, Result<(), String>> {
            let seen = Arc::clone(&self.seen);
            let ev = event.clone();
            Box::pin(async move {
                seen.lock().unwrap().push(ev);
                Ok(())
            })
        }
    }

    #[test]
    fn balance_drift_flags_over_one_percent_or_five_usd() {
        let cfg = ReconcileDriftConfig::default();
        assert!(evaluate_balance_drift(dec!(100), dec!(100.5), &cfg).is_none());
        assert!(evaluate_balance_drift(dec!(100), dec!(102), &cfg).is_some());
        assert!(evaluate_balance_drift(dec!(1000), dec!(1006), &cfg).is_some());
    }

    #[tokio::test]
    async fn slippage_guard_blocks_only_entries_and_never_blocks_exits() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let plugin: Arc<dyn NotifyPlugin> = Arc::new(CapturePlugin {
            seen: Arc::clone(&seen),
        });
        let dispatcher = Arc::new(NotifyDispatcher::spawn(vec![plugin]));

        let cfg = CoreConfig {
            max_slippage_tolerance: dec!(0.02),
            notify_dispatcher: Some(dispatcher),
            ..Default::default()
        };
        let mut core = Core::new(cfg);
        let now = 1_796_000_000_000i64;

        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "tok-1".into(),
                bids: vec![(dec!(0.50), dec!(100))],
                asks: vec![(dec!(0.52), dec!(100))],
                now_ms: now,
            },
            now,
        );

        let wide_entry = OrderRequest {
            internal_key: "entry-wide".into(),
            token_id: "tok-1".into(),
            condition_id: "cond-1".into(),
            side: Side::Buy,
            price: dec!(0.60),
            size: dec!(10),
            mode: FillPolicy::Taker,
            strategy: "strat-a".into(),
            asset: "BTC".into(),
            direction: "UP".into(),
            round_slot: 100,
            account_id: blitzkrieg_market_api::default_account_id(),
        };
        let err = core
            .place_gated(wide_entry, 5_000, now, true)
            .expect_err("entry with 0.08 slippage must be refused");
        assert!(err.message.contains("slippage"));

        // Even with huge slippage (0.40 below bid), an exit order must NEVER be blocked by slippage guard.
        let panic_exit = OrderRequest {
            internal_key: "close:pos-1".into(),
            token_id: "tok-1".into(),
            condition_id: "cond-1".into(),
            side: Side::Sell,
            price: dec!(0.10),
            size: dec!(10),
            mode: FillPolicy::Taker,
            strategy: "exit:thesis_death".into(),
            asset: "BTC".into(),
            direction: "UP".into(),
            round_slot: 100,
            account_id: blitzkrieg_market_api::default_account_id(),
        };
        let exit_res = core.place_gated(panic_exit, 5_000, now, false);
        if let Err(e) = &exit_res {
            assert!(
                !e.message.contains("slippage"),
                "exits must never be refused by slippage guard: {}",
                e.message
            );
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
        let alerts = seen.lock().unwrap();
        assert!(
            alerts
                .iter()
                .any(|a| a.event_type == AlertEventType::SlippageRejected),
            "expected SlippageRejected alert, got: {alerts:?}"
        );
    }

    #[tokio::test]
    async fn live_reconcile_drift_alerts_without_freezing_while_dry_mode_stays_off() {
        let now = 1_796_000_000_000i64;

        // Dry mode must ignore live reconciliation drift.
        let dry_core = Core::new(CoreConfig::default());
        assert!(!dry_core.report_live_reconcile_drift(
            "default",
            "polymarket",
            dec!(100),
            dec!(50),
            now
        ));

        // Live mode must alert with WARN DbMismatch and NEVER freeze trading.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let plugin: Arc<dyn NotifyPlugin> = Arc::new(CapturePlugin {
            seen: Arc::clone(&seen),
        });
        let dispatcher = Arc::new(NotifyDispatcher::spawn(vec![plugin]));
        let live_cfg = CoreConfig {
            mode: Mode::Live,
            notify_dispatcher: Some(dispatcher),
            ..Default::default()
        };
        let live_core = Core::new(live_cfg);

        assert!(live_core.report_live_reconcile_drift(
            "default",
            "polymarket",
            dec!(100),
            dec!(90),
            now
        ));
        assert!(
            live_core.account_freeze_reason("default", now).is_none(),
            "balance drift must never force-freeze trading"
        );

        tokio::time::sleep(Duration::from_millis(30)).await;
        let alerts = seen.lock().unwrap();
        assert!(
            alerts
                .iter()
                .any(|a| a.event_type == AlertEventType::DbMismatch && a.level == AlertLevel::Warn),
            "expected WARN DbMismatch alert, got: {alerts:?}"
        );
    }

    #[tokio::test]
    async fn watchdog_triggers_critical_alert_and_callback_on_stall() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let plugin: Arc<dyn NotifyPlugin> = Arc::new(CapturePlugin {
            seen: Arc::clone(&seen),
        });
        let dispatcher = Arc::new(NotifyDispatcher::spawn(vec![plugin]));
        let tripped = Arc::new(AtomicBool::new(false));
        let tripped_cb = Arc::clone(&tripped);

        let stale_start = blitzkrieg_market_api::net::now_ms() - 5_000;
        let wd = MainLoopWatchdog::spawn_with_callback(
            1,
            Duration::from_millis(20),
            dispatcher,
            stale_start,
            move || {
                tripped_cb.store(true, Ordering::SeqCst);
            },
        );
        assert!(wd.is_armed());

        // The watchdog trips on its own OS thread and only calls the callback
        // after a deliberate 200ms pause, so a fixed 350ms sleep raced the
        // scheduler under a loaded test binary. Wait on the observable state
        // with a bounded deadline instead of guessing a wall-clock duration;
        // the assertions (must trip, must emit a CRITICAL alert) are unchanged.
        let trip_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !tripped.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < trip_deadline,
                "watchdog never tripped within 10s"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // `NotifyDispatcher` delivers asynchronously, so the alert can trail the
        // callback by a few milliseconds; give it the same bounded window.
        let alert_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            // Keep the guard out of the loop body that awaits: clippy's
            // `await_holding_lock` (denied under `-D warnings`) treats any
            // guard live in the body as held across the `.await`.
            let saw_critical = {
                let alerts = seen.lock().unwrap();
                alerts.iter().any(|a| {
                    a.event_type == AlertEventType::WatchdogTripped
                        && a.level == AlertLevel::Critical
                })
            };
            if saw_critical {
                break;
            }
            assert!(
                tokio::time::Instant::now() < alert_deadline,
                "expected CRITICAL WatchdogTripped alert, got: {:?}",
                seen.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let off = MainLoopWatchdog::disabled();
        assert!(!off.is_armed());
    }

    #[test]
    fn realized_slippage_tracker_respects_cold_start_floor_cap_and_recovery() {
        let mut tracker = RealizedSlippageTracker::default();
        // Cold start (< MIN_SLIPPAGE_SAMPLES): returns 0 and never suppresses upgrades.
        for _ in 0..(MIN_SLIPPAGE_SAMPLES - 1) {
            tracker.record_buy_fill("mom_maker", dec!(0.80), dec!(0.84));
        }
        assert_eq!(tracker.sample_count("mom_maker"), MIN_SLIPPAGE_SAMPLES - 1);
        assert_eq!(tracker.expected_taker_slippage("mom_maker"), Decimal::ZERO);
        assert!(!tracker.should_suppress_taker_upgrade("mom_maker"));

        // 5th sample activates penalty: 4x 0.04 + 1x 0.05 (capped from 0.12 outlier) => mean 0.042.
        tracker.record_buy_fill("mom_maker", dec!(0.80), dec!(0.92));
        assert_eq!(tracker.expected_taker_slippage("mom_maker"), dec!(0.0420));
        assert!(tracker.should_suppress_taker_upgrade("mom_maker"));

        // Favorable fills (fill < arrival) floor at 0 and roll the window back below threshold.
        for _ in 0..MAX_SLIPPAGE_SAMPLES_PER_STRATEGY {
            tracker.record_buy_fill("mom_maker", dec!(0.80), dec!(0.78));
        }
        assert_eq!(
            tracker.sample_count("mom_maker"),
            MAX_SLIPPAGE_SAMPLES_PER_STRATEGY
        );
        assert_eq!(tracker.expected_taker_slippage("mom_maker"), Decimal::ZERO);
        assert!(!tracker.should_suppress_taker_upgrade("mom_maker"));
    }

    #[test]
    fn realized_slippage_feedback_suppresses_taker_upgrade_and_penalizes_taker_ev() {
        use crate::model::{Fill, FillStatus};

        let mut cfg = CoreConfig {
            mode: Mode::Live,
            max_slippage_tolerance: dec!(0.05),
            ..Default::default()
        };
        cfg.positions.max_positions = 10;
        cfg.positions.max_same_direction_per_round = 10;
        let mut core = Core::new(cfg);
        core.accounts.seed_all(dec!(1_000));
        let now = 1_796_000_000_000i64;
        let slot = now / 300_000;

        // Seed book with best_ask = 0.50 and execute 5 live Taker BUY fills at 0.53 (+3c shortfall).
        for i in 0..MIN_SLIPPAGE_SAMPLES {
            let tok = format!("tok-slip-{i}");
            core.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: tok.clone(),
                    bids: vec![(dec!(0.49), dec!(100))],
                    asks: vec![(dec!(0.50), dec!(100))],
                    now_ms: now + i as i64,
                },
                now + i as i64,
            );
            let req = OrderRequest {
                internal_key: format!("slip-entry-{i}"),
                token_id: tok.clone(),
                condition_id: format!("cond-slip-{i}"),
                side: Side::Buy,
                price: dec!(0.53),
                size: dec!(5),
                mode: FillPolicy::Taker,
                strategy: "mom_maker".into(),
                asset: "BTC".into(),
                direction: "UP".into(),
                round_slot: slot,
                account_id: blitzkrieg_market_api::default_account_id(),
            };
            let outcome = core
                .place_gated(req, 5_000, now + i as i64, false)
                .expect("place_gated");
            core.ingest_fill(
                Fill {
                    order_id: outcome.order_id,
                    trade_id: Some(format!("tr-slip-{i}")),
                    token_id: tok,
                    side: Side::Buy,
                    price: dec!(0.53),
                    size: dec!(5),
                    status: FillStatus::Matched,
                    ts_ms: now + i as i64 + 1,
                    tx_hash: None,
                    maker: Some(false),
                    account_id: blitzkrieg_market_api::default_account_id(),
                    venue_fee_usd: None,
                },
                now + i as i64 + 1,
            )
            .expect("ingest_fill");
        }

        assert_eq!(
            core.realized_slippage.expected_taker_slippage("mom_maker"),
            dec!(0.0300)
        );
        assert!(
            core.realized_slippage
                .should_suppress_taker_upgrade("mom_maker")
        );

        // On a tight high-prob book (0.84 / 0.85), Smart-Route suppresses Maker->Taker
        // upgrade for `mom_maker` while still upgrading a clean sibling strategy.
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "tok-hi".into(),
                bids: vec![(dec!(0.84), dec!(100))],
                asks: vec![(dec!(0.85), dec!(100))],
                now_ms: now + 100,
            },
            now + 100,
        );
        let mut degraded_req = OrderRequest {
            internal_key: "sr-degraded".into(),
            token_id: "tok-hi".into(),
            condition_id: "cond-hi".into(),
            side: Side::Buy,
            price: dec!(0.84),
            size: dec!(5),
            mode: FillPolicy::Maker,
            strategy: "mom_maker".into(),
            asset: "ETH".into(),
            direction: "UP".into(),
            round_slot: slot,
            account_id: blitzkrieg_market_api::default_account_id(),
        };
        core.apply_smart_route_execution_upgrade(&mut degraded_req, 60);
        assert_eq!(
            degraded_req.mode,
            FillPolicy::Maker,
            "elevated realized slippage must suppress Maker->Taker upgrade"
        );

        let mut clean_req = degraded_req.clone();
        clean_req.internal_key = "sr-clean".into();
        clean_req.strategy = "clean_maker".into();
        core.apply_smart_route_execution_upgrade(&mut clean_req, 60);
        assert_eq!(
            clean_req.mode,
            FillPolicy::Taker,
            "clean strategy without elevated slippage should still upgrade to Taker"
        );
        assert_eq!(clean_req.price, dec!(0.85));

        // Seed official round-open spot on ETH slightly below strike so UP fair_prob < 0.50.
        let round_start_ms = slot * 300_000;
        let eval_now = round_start_ms + 150_000;
        core.fair_value_engine
            .seed_official_strike("ETH", 300, slot, dec!(3_000));
        core.fair_value_engine
            .on_raw_spot("ETH", dec!(2_990), eval_now);
        let est = core
            .fair_value_engine
            .estimate_fair_prob_for_duration("ETH", true, slot, 300, 150, eval_now)
            .expect("fair prob estimate available");
        assert!(est.fair_prob < dec!(0.50));
        let border_px = (est.fair_prob + dec!(0.34)).round_dp(2);

        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "tok-ev".into(),
                bids: vec![(border_px - dec!(0.01), dec!(100))],
                asks: vec![(border_px, dec!(100))],
                now_ms: eval_now,
            },
            eval_now,
        );

        // At border_px (fair_prob + 0.34), Taker BUY for `mom_maker` carries +0.03 realized
        // slippage penalty => eff_px - fair_prob > 0.35 => rejected by fair_value_negative_ev.
        let taker_ev_req = OrderRequest {
            internal_key: "ev-taker-penalized".into(),
            token_id: "tok-ev".into(),
            condition_id: "cond-ev".into(),
            side: Side::Buy,
            price: border_px,
            size: dec!(5),
            mode: FillPolicy::Taker,
            strategy: "mom_maker".into(),
            asset: "ETH".into(),
            direction: "UP".into(),
            round_slot: slot,
            account_id: blitzkrieg_market_api::default_account_id(),
        };
        let err = core
            .place_gated(taker_ev_req, 5_000, eval_now, true)
            .expect_err("taker entry with +3c realized slippage must fail fair_value_negative_ev");
        assert!(
            err.message.contains("fair_value_negative_ev"),
            "expected fair_value_negative_ev, got: {}",
            err.message
        );

        // Passive Maker BUY at border_px - 0.01 does NOT incur taker slippage penalty.
        let maker_ev_req = OrderRequest {
            internal_key: "ev-maker-exempt".into(),
            token_id: "tok-ev".into(),
            condition_id: "cond-ev".into(),
            side: Side::Buy,
            price: border_px - dec!(0.01),
            size: dec!(5),
            mode: FillPolicy::Maker,
            strategy: "mom_maker".into(),
            asset: "ETH".into(),
            direction: "UP".into(),
            round_slot: slot,
            account_id: blitzkrieg_market_api::default_account_id(),
        };
        let maker_res = core.place_gated(maker_ev_req, 5_000, eval_now, true);
        if let Err(e) = &maker_res {
            assert!(
                !e.message.contains("fair_value_negative_ev"),
                "passive Maker entry must not be penalized by taker slippage: {}",
                e.message
            );
        }
    }

    #[test]
    fn maker_markout_tracker_respects_cold_start_cap_adaptive_fade_and_serde() {
        let mut tracker = MakerMarkoutTracker::default();
        // Cold start (< MIN_MAKER_MARKOUT_SAMPLES): returns 0 and keeps baseline 12 bps Quote Fade.
        for _ in 0..(MIN_MAKER_MARKOUT_SAMPLES - 1) {
            tracker.record_maker_markout("toxic_maker", dec!(0.60), dec!(0.56));
        }
        assert_eq!(
            tracker.sample_count("toxic_maker"),
            MIN_MAKER_MARKOUT_SAMPLES - 1
        );
        assert_eq!(
            tracker.expected_maker_adverse_cost("toxic_maker"),
            Decimal::ZERO
        );
        assert!((tracker.quote_fade_threshold_bps("toxic_maker", 12.0) - 12.0).abs() < 1e-9);

        // 5th sample activates penalty: 4x 0.04 + 1x 0.05 (capped from 0.20 outlier) => mean 0.0420.
        // Severe (>= 3c) tightens 12 bps Quote Fade to 6.0 bps (50%).
        tracker.record_maker_markout("toxic_maker", dec!(0.60), dec!(0.40));
        assert_eq!(
            tracker.expected_maker_adverse_cost("toxic_maker"),
            dec!(0.0420)
        );
        assert!((tracker.quote_fade_threshold_bps("toxic_maker", 12.0) - 6.0).abs() < 1e-9);

        // Moderate tier (1.5c..3.0c) tightens 12 bps Quote Fade to 8.4 bps (70%).
        let mut mod_tracker = MakerMarkoutTracker::default();
        for _ in 0..MIN_MAKER_MARKOUT_SAMPLES {
            mod_tracker.record_maker_markout("mod_maker", dec!(0.60), dec!(0.58));
        }
        assert_eq!(
            mod_tracker.expected_maker_adverse_cost("mod_maker"),
            dec!(0.0200)
        );
        assert!((mod_tracker.quote_fade_threshold_bps("mod_maker", 12.0) - 8.4).abs() < 1e-9);

        // Export/import JSON round-trip preserves values and clamps signed out-of-range
        // persisted samples symmetrically to [-0.05, +0.05]:
        // [-0.05, +0.05, +0.05, +0.05, +0.05, +0.05] => mean 0.20 / 6 = 0.0333.
        let mut exported = tracker.export_state();
        exported.samples.insert(
            "clamped_strat".into(),
            vec![
                dec!(-0.10),
                dec!(0.99),
                dec!(0.99),
                dec!(0.99),
                dec!(0.99),
                dec!(0.99),
            ],
        );
        let json = serde_json::to_string(&exported).expect("serialize execution friction state");
        let parsed: ExecutionFrictionState =
            serde_json::from_str(&json).expect("deserialize execution friction state");

        let mut restored_maker = MakerMarkoutTracker::default();
        restored_maker.import_state(parsed.clone());
        assert_eq!(
            restored_maker.expected_maker_adverse_cost("toxic_maker"),
            dec!(0.0420)
        );
        assert_eq!(
            restored_maker.expected_maker_adverse_cost("clamped_strat"),
            dec!(0.0333)
        );

        let mut restored_slip = RealizedSlippageTracker::default();
        restored_slip.import_state(parsed);
        assert_eq!(
            restored_slip.expected_taker_slippage("toxic_maker"),
            dec!(0.0420)
        );
        assert_eq!(
            restored_slip.expected_taker_slippage("clamped_strat"),
            dec!(0.0333)
        );

        // Favorable 5s markouts (bid >= fill) roll the window back to 0 and restore 12 bps Quote Fade.
        for _ in 0..MAX_MAKER_MARKOUT_SAMPLES_PER_STRATEGY {
            tracker.record_maker_markout("toxic_maker", dec!(0.60), dec!(0.63));
        }
        assert_eq!(
            tracker.expected_maker_adverse_cost("toxic_maker"),
            Decimal::ZERO
        );
        assert!((tracker.quote_fade_threshold_bps("toxic_maker", 12.0) - 12.0).abs() < 1e-9);
    }

    #[test]
    fn maker_markout_feedback_penalizes_maker_ev_kelly_and_tightens_quote_fade() {
        use crate::model::{Fill, FillStatus};

        let mut cfg = CoreConfig {
            mode: Mode::Live,
            max_slippage_tolerance: dec!(0.05),
            ..Default::default()
        };
        cfg.positions.max_positions = 10;
        cfg.positions.max_same_direction_per_round = 10;
        let mut core = Core::new(cfg);
        core.accounts.seed_all(dec!(1_000));
        let now = 1_796_000_000_000i64;
        let slot = now / 300_000;

        // Execute 5 passive Maker BUY fills for `toxic_maker` at 0.50, then drop live bid
        // to 0.47 (-3c adverse markout) and trigger the 5s post-fill toxicity watch.
        for i in 0..MIN_MAKER_MARKOUT_SAMPLES {
            let tok = format!("tok-mk-{i}");
            let t_fill = now + i as i64 * 100;
            core.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: tok.clone(),
                    bids: vec![(dec!(0.50), dec!(100))],
                    asks: vec![(dec!(0.52), dec!(100))],
                    now_ms: t_fill,
                },
                t_fill,
            );
            let req = OrderRequest {
                internal_key: format!("mk-entry-{i}"),
                token_id: tok.clone(),
                condition_id: format!("cond-mk-{i}"),
                side: Side::Buy,
                price: dec!(0.50),
                size: dec!(5),
                mode: FillPolicy::Maker,
                strategy: "toxic_maker".into(),
                asset: "BTC".into(),
                direction: "UP".into(),
                round_slot: slot,
                account_id: blitzkrieg_market_api::default_account_id(),
            };
            let outcome = core
                .place_gated(req, -1, t_fill, false)
                .expect("place_gated maker");
            core.ingest_fill(
                Fill {
                    order_id: outcome.order_id,
                    trade_id: Some(format!("tr-mk-{i}")),
                    token_id: tok.clone(),
                    side: Side::Buy,
                    price: dec!(0.50),
                    size: dec!(5),
                    status: FillStatus::Matched,
                    ts_ms: t_fill + 1,
                    tx_hash: None,
                    maker: Some(true),
                    account_id: blitzkrieg_market_api::default_account_id(),
                    venue_fee_usd: None,
                },
                t_fill + 1,
            )
            .expect("ingest_fill maker");
            // 5s later the bid has dropped by 3c to 0.47 (below the 5c hard toxic-pause cliff,
            // yet continuous 3c adverse markout must still be priced into EV, Kelly & Quote Fade).
            core.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: tok,
                    bids: vec![(dec!(0.47), dec!(100))],
                    asks: vec![(dec!(0.49), dec!(100))],
                    now_ms: t_fill + 6_000,
                },
                t_fill + 6_000,
            );
        }
        core.run_post_fill_toxicity_watch(now + 10_000);
        assert_eq!(
            core.expected_maker_adverse_cost("toxic_maker"),
            dec!(0.0300)
        );

        // Seed official round-open spot on ETH slightly below strike so UP fair_prob < 0.50.
        let round_start_ms = slot * 300_000;
        let eval_now = round_start_ms + 150_000;
        core.fair_value_engine
            .seed_official_strike("ETH", 300, slot, dec!(3_000));
        core.fair_value_engine
            .on_raw_spot("ETH", dec!(2_990), eval_now);
        let est = core
            .fair_value_engine
            .estimate_fair_prob_for_duration("ETH", true, slot, 300, 150, eval_now)
            .expect("fair prob estimate available");
        assert!(est.fair_prob < dec!(0.50));
        let border_px = (est.fair_prob + dec!(0.34)).round_dp(2);
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "tok-mk-ev".into(),
                bids: vec![(border_px, dec!(100))],
                asks: vec![(border_px + dec!(0.02), dec!(100))],
                now_ms: eval_now,
            },
            eval_now,
        );

        // 1. Pre-trade EV admission: passive Maker BUY at border_px (fair_prob + 0.34) carries
        // +0.03 adverse markout => eff_px - fair_prob = 0.37 > 0.35 => rejected by fair_value_negative_ev.
        let toxic_req = OrderRequest {
            internal_key: "ev-toxic-maker".into(),
            token_id: "tok-mk-ev".into(),
            condition_id: "cond-mk-ev".into(),
            side: Side::Buy,
            price: border_px,
            size: dec!(10),
            mode: FillPolicy::Maker,
            strategy: "toxic_maker".into(),
            asset: "ETH".into(),
            direction: "UP".into(),
            round_slot: slot,
            account_id: blitzkrieg_market_api::default_account_id(),
        };
        let err = core
            .place_gated(toxic_req.clone(), -1, eval_now, true)
            .expect_err("passive Maker with +3c adverse markout must fail fair_value_negative_ev");
        assert!(
            err.message.contains("fair_value_negative_ev"),
            "expected fair_value_negative_ev, got: {}",
            err.message
        );

        // Clean sibling Maker at the exact same price passes EV admission.
        let mut clean_req = toxic_req.clone();
        clean_req.internal_key = "ev-clean-maker".into();
        clean_req.strategy = "clean_maker".into();
        let clean_res = core.place_gated(clean_req.clone(), -1, eval_now, true);
        if let Err(e) = &clean_res {
            assert!(
                !e.message.contains("fair_value_negative_ev"),
                "clean Maker should not be rejected by fair_value_negative_ev: {}",
                e.message
            );
        }

        // 2. Kelly sizing: on a +EV setup (price 0.45 vs fair_prob 0.50), `toxic_maker`
        // gets strictly smaller Kelly size than `clean_maker` due to its 3c markout cost.
        // Use 100 base shares so neither leg clips on the 5-share Live Polymarket venue floor.
        core.fair_value_engine
            .on_raw_spot("ETH", dec!(3_000), eval_now);
        let mut toxic_sz = toxic_req.clone();
        toxic_sz.price = dec!(0.45);
        toxic_sz.size = dec!(100);
        let mut clean_sz = clean_req.clone();
        clean_sz.price = dec!(0.45);
        clean_sz.size = dec!(100);
        assert!(core.apply_tiered_quant_sizing(&mut toxic_sz, "toxic_maker", 150, true, eval_now));
        assert!(core.apply_tiered_quant_sizing(&mut clean_sz, "clean_maker", 150, true, eval_now));
        assert!(
            toxic_sz.size < clean_sz.size,
            "toxic_maker Kelly size ({}) must be strictly smaller than clean_maker ({})",
            toxic_sz.size,
            clean_sz.size
        );

        // 3. Adaptive Quote Fade: rest a Maker UP BUY for both `toxic_maker` (threshold 6 bps)
        // and `clean_maker` (threshold 12 bps) on SOL, then inject a -7 bps raw spot drop.
        let fade_t0 = eval_now + 10_000;
        core.fair_value_engine
            .on_raw_spot("SOL", dec!(100.00), fade_t0);
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "tok-sol-fade".into(),
                bids: vec![(dec!(0.48), dec!(100))],
                asks: vec![(dec!(0.50), dec!(100))],
                now_ms: fade_t0,
            },
            fade_t0,
        );
        let toxic_rest = core
            .place_gated(
                OrderRequest {
                    internal_key: "fade-toxic-sol".into(),
                    token_id: "tok-sol-fade".into(),
                    condition_id: "cond-sol-fade".into(),
                    side: Side::Buy,
                    price: dec!(0.48),
                    size: dec!(5),
                    mode: FillPolicy::Maker,
                    strategy: "toxic_maker".into(),
                    asset: "SOL".into(),
                    direction: "UP".into(),
                    round_slot: slot,
                    account_id: blitzkrieg_market_api::default_account_id(),
                },
                -1,
                fade_t0,
                false,
            )
            .expect("rest toxic maker");
        let clean_rest = core
            .place_gated(
                OrderRequest {
                    internal_key: "fade-clean-sol".into(),
                    token_id: "tok-sol-fade".into(),
                    condition_id: "cond-sol-fade".into(),
                    side: Side::Buy,
                    price: dec!(0.48),
                    size: dec!(5),
                    mode: FillPolicy::Maker,
                    strategy: "clean_maker".into(),
                    asset: "SOL".into(),
                    direction: "UP".into(),
                    round_slot: slot,
                    account_id: blitzkrieg_market_api::default_account_id(),
                },
                -1,
                fade_t0,
                false,
            )
            .expect("rest clean maker");

        // -7 bps drop (100.00 -> 99.93) in 500ms: exceeds toxic_maker's 6 bps threshold,
        // stays below clean_maker's 12 bps baseline.
        let fade_t1 = fade_t0 + 500;
        core.fair_value_engine
            .on_raw_spot("SOL", dec!(99.93), fade_t1);
        core.cancel_adverse_spot_makers("SOL", fade_t1);

        let toxic_order = core.ome.get(&toxic_rest.order_id).expect("toxic order");
        let clean_order = core.ome.get(&clean_rest.order_id).expect("clean order");
        assert!(
            toxic_order.cancel_requested || !toxic_order.status.is_live(),
            "7bps adverse move must cancel toxic_maker resting order (status={:?})",
            toxic_order.status
        );
        assert!(
            clean_order.status.is_live() && !clean_order.cancel_requested,
            "7bps adverse move must leave clean_maker resting order untouched (status={:?})",
            clean_order.status
        );
    }

    #[test]
    fn signed_friction_trackers_eliminate_jensen_bias_and_spread_double_count() {
        use crate::model::{Fill, FillStatus};

        // 1. Zero-drift symmetric noise (+/- 2c) must yield 0 expected adverse cost
        // rather than +1c Jensen's inequality phantom penalty.
        let mut mk = MakerMarkoutTracker::default();
        let mut slip = RealizedSlippageTracker::default();
        for i in 0..10 {
            let delta = if i % 2 == 0 { dec!(0.02) } else { dec!(-0.02) };
            mk.record_maker_markout("sym_maker", dec!(0.50), dec!(0.50) - delta);
            slip.record_buy_fill("sym_taker", dec!(0.50), dec!(0.50) + delta);
        }
        assert_eq!(
            mk.expected_maker_adverse_cost("sym_maker"),
            Decimal::ZERO,
            "symmetric zero-drift markout noise must produce zero expected adverse cost"
        );
        assert_eq!(
            slip.expected_taker_slippage("sym_taker"),
            Decimal::ZERO,
            "symmetric zero-drift quote jitter must produce zero expected taker slippage"
        );
        assert!(
            (mk.quote_fade_threshold_bps("sym_maker", 12.0) - 12.0).abs() < 1e-9,
            "zero-drift noise must not falsely tighten Quote Fade"
        );

        // 2. Symmetric spread widening with unchanged mid (0.50/0.52 -> 0.47/0.55, mid = 0.51)
        // must NOT manufacture phantom Maker adverse markout cost.
        let mut cfg = CoreConfig {
            mode: Mode::Live,
            max_slippage_tolerance: dec!(0.05),
            ..Default::default()
        };
        cfg.positions.max_positions = 10;
        cfg.positions.max_same_direction_per_round = 10;
        let mut core = Core::new(cfg);
        core.accounts.seed_all(dec!(1_000));
        let now = 1_796_000_000_000i64;
        let slot = now / 300_000;

        for i in 0..MIN_MAKER_MARKOUT_SAMPLES {
            let tok = format!("tok-spread-widen-{i}");
            let t_fill = now + i as i64 * 100;
            core.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: tok.clone(),
                    bids: vec![(dec!(0.50), dec!(100))],
                    asks: vec![(dec!(0.52), dec!(100))],
                    now_ms: t_fill,
                },
                t_fill,
            );
            let req = OrderRequest {
                internal_key: format!("sw-entry-{i}"),
                token_id: tok.clone(),
                condition_id: format!("cond-sw-{i}"),
                side: Side::Buy,
                price: dec!(0.50),
                size: dec!(5),
                mode: FillPolicy::Maker,
                strategy: "spread_wide_maker".into(),
                asset: "BTC".into(),
                direction: "UP".into(),
                round_slot: slot,
                account_id: blitzkrieg_market_api::default_account_id(),
            };
            let outcome = core
                .place_gated(req, -1, t_fill, false)
                .expect("place_gated maker");
            core.ingest_fill(
                Fill {
                    order_id: outcome.order_id,
                    trade_id: Some(format!("tr-sw-{i}")),
                    token_id: tok.clone(),
                    side: Side::Buy,
                    price: dec!(0.50),
                    size: dec!(5),
                    status: FillStatus::Matched,
                    ts_ms: t_fill + 1,
                    tx_hash: None,
                    maker: Some(true),
                    account_id: blitzkrieg_market_api::default_account_id(),
                    venue_fee_usd: None,
                },
                t_fill + 1,
            )
            .expect("ingest_fill");
            // 5s later spread widens symmetrically to 0.47/0.55 while mid stays 0.51.
            core.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: tok,
                    bids: vec![(dec!(0.47), dec!(100))],
                    asks: vec![(dec!(0.55), dec!(100))],
                    now_ms: t_fill + 6_000,
                },
                t_fill + 6_000,
            );
        }
        core.run_post_fill_toxicity_watch(now + 10_000);
        assert_eq!(
            core.expected_maker_adverse_cost("spread_wide_maker"),
            Decimal::ZERO,
            "symmetric spread widening with flat mid must not fabricate adverse markout"
        );

        // 3. TopOfBook update must preserve cached L2 depth tiers for OBI and sweep VWAP.
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "tok-l2-keep".into(),
                bids: vec![(dec!(0.50), dec!(80)), (dec!(0.49), dec!(120))],
                asks: vec![(dec!(0.51), dec!(40)), (dec!(0.52), dec!(60))],
                now_ms: now + 20_000,
            },
            now + 20_000,
        );
        core.engine_on_data(
            crate::engine::DataEvent::TopOfBook {
                token_id: "tok-l2-keep".into(),
                best_bid: Some(dec!(0.49)),
                best_ask: Some(dec!(0.51)),
                now_ms: now + 20_100,
            },
            now + 20_100,
        );
        let book = core.cached_book("tok-l2-keep").expect("cached book");
        assert_eq!(book.best_bid(), Some(dec!(0.49)));
        assert_eq!(book.best_ask(), Some(dec!(0.51)));
        assert!(
            book.sell_sweep_vwap(dec!(50)).is_some(),
            "TopOfBook must preserve real 120-share depth at 0.49 instead of clobbering to 1 share"
        );
        assert!(
            book.buy_sweep_vwap(dec!(50)).is_some(),
            "TopOfBook must preserve real L2 ask depth (40 @ 0.51 + 60 @ 0.52)"
        );
        let obi = book.top_n_imbalance(3).expect("obi available");
        assert!(
            obi > Decimal::ZERO,
            "preserved asymmetric depth (120 bid vs 100 ask) must keep positive OBI, got {obi}"
        );
    }
}
