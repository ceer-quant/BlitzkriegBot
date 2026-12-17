//! Slow-MM live control plane, durable config sync, `passive_market_maker`
//! parameter bridge, emergency quote-pulling, and real live telemetry.

use super::*;
use crate::risk::bulkhead::StrategyCategory;
use crate::slow_mm::{
    SlowMmConfigPatch, SlowMmLiveOrderView, SlowMmLivePositionView, SlowMmStatusView,
};
use rust_decimal::prelude::ToPrimitive;
use std::path::{Path, PathBuf};

pub const PASSIVE_MM_STRATEGY: &str = "passive_market_maker";
/// StoreApi `account_settings` key for persisting Slow-MM config across restarts.
pub const SLOW_MM_CONFIG_SETTING: &str = "quant.slow_mm_config.v1";

pub(crate) fn slow_mm_config_path_from_core_cfg(
    cfg: &crate::service::config::CoreConfig,
) -> Option<PathBuf> {
    cfg.risk_state_path
        .as_deref()
        .or(cfg.strategy_state_path.as_deref())
        .and_then(|p| Path::new(p).parent())
        .map(|dir| dir.join("slow-mm-config.json"))
}

fn dec_to_f64_round4(d: Decimal) -> f64 {
    let v = d.to_f64().unwrap_or(0.0);
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10_000.0).round() / 10_000.0
}

impl Core {
    /// Push Slow-MM configuration parameters into `passive_market_maker`.
    /// When `sync_enable` is true, also enable/disable `passive_market_maker`
    /// in the driving engine to match `self.slow_mm.live_entries_allowed()`.
    pub(crate) fn apply_slow_mm_config_to_engine(&mut self, sync_enable: bool) {
        let cfg = self.slow_mm.config().clone();
        let live_allowed = self.slow_mm.live_entries_allowed();
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        let offset_ticks = ((cfg.min_half_spread / 0.01).round() as i64).clamp(2, 4);
        let max_net_inv = cfg.max_inventory_shares.clamp(10.0, 200.0);
        let min_time_left = cfg.expiry_cutoff_sec.clamp(30, 150);
        let overrides = [
            ("assets".to_string(), cfg.assets),
            ("offset_ticks".to_string(), offset_ticks.to_string()),
            ("max_net_inventory".to_string(), format!("{max_net_inv:.2}")),
            ("min_time_left".to_string(), min_time_left.to_string()),
        ];
        let _ = engine.apply_string_params(PASSIVE_MM_STRATEGY, &overrides);
        if sync_enable {
            let _ = engine.set_strategy_enabled(PASSIVE_MM_STRATEGY, live_allowed);
        }
    }

    /// True when at least one live, non-cancel-requested MarketMaking opening
    /// BUY order is currently resting in the OME.
    pub(crate) fn has_live_market_making_opening_buys(&self) -> bool {
        self.ome.live_orders().iter().any(|o| {
            o.status.is_live()
                && !o.cancel_requested
                && o.side == Side::Buy
                && !crate::risk::is_close_intent(&o.internal_key)
                && StrategyCategory::classify(&o.strategy) == StrategyCategory::MarketMaking
        })
    }

    /// Immediately cancel all resting live MarketMaking opening BUY quotes
    /// (never touching closing SELL exits). Records the pull reason and count
    /// for live UI observability and emits a structured alert when orders were pulled.
    pub fn pull_live_market_making_quotes(&mut self, reason: &str, now_ms: i64) -> usize {
        let mm_buy_ids: Vec<String> = self
            .ome
            .live_orders()
            .iter()
            .filter(|o| {
                o.status.is_live()
                    && !o.cancel_requested
                    && o.side == Side::Buy
                    && !crate::risk::is_close_intent(&o.internal_key)
                    && StrategyCategory::classify(&o.strategy) == StrategyCategory::MarketMaking
            })
            .map(|o| o.order_id.clone())
            .collect();
        let mut cancelled = 0usize;
        for id in &mm_buy_ids {
            if self.cancel(id, now_ms).is_ok() {
                cancelled += 1;
            }
        }
        self.slow_mm
            .note_live_pull(reason.to_string(), cancelled, now_ms);
        if cancelled > 0 {
            let msg = format!(
                "market_making_pull_quotes [{reason}]: cancelled {cancelled}/{} resting MarketMaking opening BUY order(s)",
                mm_buy_ids.len()
            );
            tracing::warn!(reason, cancelled, total = mm_buy_ids.len(), "{msg}");
            self.emit(Event::RiskAlert {
                code: CoreErrorCode::RiskRejected,
                message: msg.clone(),
            });
            self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                level: blitzkrieg_market_api::AlertLevel::Warn,
                event_type: blitzkrieg_market_api::AlertEventType::Custom(
                    "market_making_pull_quotes".to_string(),
                ),
                account_id: None,
                venue: None,
                message: msg,
                timestamp_ms: now_ms,
            });
        }
        cancelled
    }

    /// Record real live venue order round-trip latency (ms) into Slow-MM's
    /// Dead-Man's Switch and shadow RTT tracker.
    pub fn record_slow_mm_measured_rtt_ms(&mut self, rtt_ms: u64) {
        self.slow_mm.record_measured_rtt_ms(rtt_ms);
    }

    pub fn slow_mm_status(&self) -> SlowMmStatusView {
        let ts = now_ms();
        let regime = self.hedge_regime_guard.state();
        let mut view = self.slow_mm.status_view(regime, ts);

        let strategy_enabled = self
            .enabled_strategy_names()
            .iter()
            .any(|s| s == PASSIVE_MM_STRATEGY);

        let mut open_notional_usd = Decimal::ZERO;
        let mut open_positions = Vec::new();
        for p in self.positions.open_positions() {
            if StrategyCategory::classify(&p.strategy) != StrategyCategory::MarketMaking {
                continue;
            }
            let cur_px = self
                .books
                .get(&p.token_id)
                .and_then(|b| b.best_bid())
                .filter(|px| *px > Decimal::ZERO)
                .unwrap_or(p.entry_price);
            let cost = p.cost_usd;
            let unreal = (cur_px * p.shares) - cost;
            open_notional_usd += cost;
            open_positions.push(SlowMmLivePositionView {
                account_id: p.account_id.to_string(),
                strategy: p.strategy.clone(),
                asset: p.asset.clone(),
                token_id: p.token_id.clone(),
                direction: p.direction.as_str().to_string(),
                shares: dec_to_f64_round4(p.shares),
                entry_price: dec_to_f64_round4(p.entry_price),
                current_price: dec_to_f64_round4(cur_px),
                cost_usd: dec_to_f64_round4(cost),
                unrealized_pnl_usd: dec_to_f64_round4(unreal),
                entered_at_ms: p.entered_at_ms,
            });
        }

        let mut resting_buy_notional_usd = Decimal::ZERO;
        let mut resting_orders = Vec::new();
        for o in self.ome.live_orders() {
            if !o.status.is_live()
                || StrategyCategory::classify(&o.strategy) != StrategyCategory::MarketMaking
            {
                continue;
            }
            let rem = (o.size - o.filled_size).max(Decimal::ZERO);
            if o.side == Side::Buy && !crate::risk::is_close_intent(&o.internal_key) {
                resting_buy_notional_usd += o.price * rem;
            }
            resting_orders.push(SlowMmLiveOrderView {
                order_id: o.order_id.clone(),
                account_id: o.account_id.to_string(),
                strategy: o.strategy.clone(),
                asset: o.asset.clone(),
                token_id: o.token_id.clone(),
                side: match o.side {
                    Side::Buy => "BUY".to_string(),
                    Side::Sell => "SELL".to_string(),
                },
                direction: o.direction.clone(),
                price: dec_to_f64_round4(o.price),
                size: dec_to_f64_round4(o.size),
                filled_size: dec_to_f64_round4(o.filled_size),
                status: format!("{:?}", o.status),
                submitted_at_ms: o.submitted_at_ms,
            });
        }
        resting_orders.sort_by_key(|o| std::cmp::Reverse(o.submitted_at_ms));

        let mut live_realized_pnl_usd = Decimal::ZERO;
        let mut live_closed_trades = 0u64;
        let mut live_wins = 0u64;
        let mut live_losses = 0u64;
        for (key, acc) in &self.strategy_accounting {
            let strat = key.split('\u{1}').next().unwrap_or(key.as_str());
            if StrategyCategory::classify(strat) == StrategyCategory::MarketMaking {
                live_realized_pnl_usd += acc.net_pnl_usd;
                live_closed_trades = live_closed_trades.saturating_add(acc.closed_trades);
                live_wins = live_wins.saturating_add(acc.wins);
                live_losses = live_losses.saturating_add(acc.losses);
            }
        }

        let active_acct = self.accounts.active_id().as_str();
        let bh = self.bulkhead_exposure_summary(active_acct);
        let mm_bucket = bh
            .buckets
            .iter()
            .find(|b| b.category == StrategyCategory::MarketMaking);

        view.live.strategy_enabled = strategy_enabled;
        view.live.open_positions_count = open_positions.len();
        view.live.resting_orders_count = resting_orders.len();
        view.live.open_notional_usd = dec_to_f64_round4(open_notional_usd);
        view.live.resting_buy_notional_usd = dec_to_f64_round4(resting_buy_notional_usd);
        view.live.live_realized_pnl_usd = dec_to_f64_round4(live_realized_pnl_usd);
        view.live.live_closed_trades = live_closed_trades;
        view.live.live_wins = live_wins;
        view.live.live_losses = live_losses;
        view.live.bulkhead_enabled = bh.enabled;
        if let Some(b) = mm_bucket {
            view.live.bulkhead_allocation_pct =
                dec_to_f64_round4(b.allocation_pct * Decimal::from(100));
            view.live.bulkhead_cap_usd = dec_to_f64_round4(b.cap_usd);
            view.live.bulkhead_used_usd = dec_to_f64_round4(b.open_notional_usd);
            view.live.bulkhead_realized_pnl_usd = dec_to_f64_round4(b.realized_pnl_usd);
            view.live.bulkhead_max_loss_usd = dec_to_f64_round4(b.max_loss_usd);
            view.live.bulkhead_halted = b.halted;
        }
        view.live.open_positions = open_positions;
        view.live.resting_orders = resting_orders;

        view
    }

    fn persist_slow_mm_config_strict(
        &self,
        cfg: &crate::slow_mm::SlowMmPersistedConfig,
    ) -> CoreResult<bool> {
        if let Some(store) = self.store.as_deref() {
            let json = serde_json::to_string(cfg).map_err(|e| {
                CoreError::new(
                    CoreErrorCode::Internal,
                    format!("slow_mm config serialize failed: {e}"),
                )
            })?;
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            return match store.put_setting(scope, SLOW_MM_CONFIG_SETTING, Some(&json)) {
                Ok(crate::store::WriteOutcome::Persisted) => Ok(true),
                Ok(crate::store::WriteOutcome::MemoryOnly { reason }) => Err(CoreError::new(
                    CoreErrorCode::Internal,
                    format!("slow_mm config store refused durable write ({reason:?})"),
                )),
                Err(e) => Err(CoreError::new(
                    CoreErrorCode::Internal,
                    format!("slow_mm config SQLite write failed: {}", e.message),
                )),
            };
        }
        if self.account_risk_db.is_some() {
            return Err(CoreError::new(
                CoreErrorCode::Internal,
                "slow_mm config persistence fault: StoreApi is not attached while account_risk_db is open"
                    .to_string(),
            ));
        }
        if let Some(path) = slow_mm_config_path_from_core_cfg(&self.config) {
            crate::store::slow_mm_config::save_slow_mm_config(&path, cfg)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn slow_mm_set_config_persisting(
        &mut self,
        patch: SlowMmConfigPatch,
    ) -> CoreResult<SlowMmStatusView> {
        let ts = now_ms();
        let pull_requested = patch.pull_quotes == Some(true);
        let live_toggled = patch.live_entries_allowed;
        let prev_cfg = self.slow_mm.persisted_config();
        let mut preview = crate::slow_mm::SlowMmShadowManager::from_persisted(prev_cfg, ts);
        preview.set_config(patch.clone(), ts);
        let next_persisted = preview.persisted_config();
        self.persist_slow_mm_config_strict(&next_persisted)?;

        self.slow_mm.set_config(patch, ts);
        self.apply_slow_mm_config_to_engine(live_toggled.is_some());
        if pull_requested {
            self.pull_live_market_making_quotes("operator_emergency_pull", ts);
        } else if live_toggled == Some(false) {
            self.pull_live_market_making_quotes("live_mode_locked", ts);
        }
        Ok(self.slow_mm_status())
    }

    pub fn slow_mm_set_config(&mut self, patch: SlowMmConfigPatch) -> SlowMmStatusView {
        match self.slow_mm_set_config_persisting(patch) {
            Ok(view) => view,
            Err(e) => {
                tracing::warn!(
                    error = %e.message,
                    "slow_mm_set_config persistence failed"
                );
                self.slow_mm_status()
            }
        }
    }

    pub fn slow_mm_reset_persisting(&mut self) -> CoreResult<SlowMmStatusView> {
        let ts = now_ms();
        let prev_cfg = self.slow_mm.persisted_config();
        let mut preview = crate::slow_mm::SlowMmShadowManager::from_persisted(prev_cfg, ts);
        preview.reset(ts);
        let next_persisted = preview.persisted_config();
        self.persist_slow_mm_config_strict(&next_persisted)?;

        self.slow_mm.reset(ts);
        self.apply_slow_mm_config_to_engine(true);
        Ok(self.slow_mm_status())
    }

    pub fn slow_mm_reset(&mut self) -> SlowMmStatusView {
        match self.slow_mm_reset_persisting() {
            Ok(view) => view,
            Err(e) => {
                tracing::warn!(
                    error = %e.message,
                    "slow_mm_reset persistence failed"
                );
                self.slow_mm_status()
            }
        }
    }

    pub(crate) fn feed_slow_mm_book(
        &mut self,
        asset: &str,
        token_id: &str,
        best_bid: Decimal,
        best_ask: Decimal,
        event_ms: i64,
    ) {
        if !self.slow_mm.is_enabled() {
            return;
        }
        let market_info = self
            .engine
            .as_ref()
            .and_then(|e| e.market_for_token(token_id))
            .map(|m| {
                let is_up = m.up_token_id == token_id;
                let dur = if m.round_duration_sec > 0 {
                    m.round_duration_sec
                } else {
                    self.config.default_round_duration_sec
                };
                let tl = if m.expires_at_ms > 0 {
                    m.expires_at_ms.saturating_sub(event_ms).max(0) / 1_000
                } else {
                    dur.max(300)
                };
                (is_up, m.round_slot, dur, tl)
            });
        let (is_up, round_slot, round_duration_sec, time_left_sec) =
            market_info.unwrap_or((true, 0, 300, 300));
        // Slow-MM RFC market-selection discipline: skip ultra-tight 1c spread 5m
        // markets where non-colocated makers suffer structural adverse selection.
        if round_duration_sec <= 300 && best_ask - best_bid <= rust_decimal_macros::dec!(0.01) {
            return;
        }
        let fair_prob = self
            .fair_value_engine
            .estimate_fair_prob(asset, is_up, round_slot, time_left_sec, event_ms)
            .and_then(|fv| fv.fair_prob.to_f64());
        let regime = self.hedge_regime_guard.state();
        self.slow_mm.on_book_with_fair_prob(
            asset,
            token_id,
            best_bid,
            best_ask,
            time_left_sec,
            regime,
            event_ms,
            fair_prob,
        );
    }
}
