use super::*;
use crate::position::is_hedge_strategy;
use crate::service::Core;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const STANDARD_HEDGE_PROFILES: &[&str] = &[
    "pair_tight_5m_maker",
    "pair_mid_5m_maker",
    "pair_passive_5m_maker",
];

/// StoreApi `account_settings` key for persisting HedgeConfig across restarts.
pub const HEDGE_CONFIG_SETTING: &str = "quant.hedge_config.v1";

/// Whether `strategy` is one of the standalone hedge-cockpit profiles governed
/// by `HedgeConfig::enabled`. Other `pair_*` / `hedge_*` / `cross_venue_arb`
/// strategies are not controlled by the cockpit master switch.
pub fn is_hedge_cockpit_profile(strategy: &str) -> bool {
    STANDARD_HEDGE_PROFILES.contains(&strategy.trim())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HedgeProfileConfig {
    pub name: String,
    pub enabled: bool,
    pub assets: String,
}

fn default_regime_gate_enabled() -> bool {
    true
}

fn default_regime_cooldown_sec() -> i64 {
    90
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HedgeConfig {
    pub version: u32,
    pub enabled: bool,
    pub budget_usd: Decimal,
    pub max_positions: usize,
    pub max_positions_per_asset: u32,
    pub max_order_notional_usd: Decimal,
    pub min_leg_price: Decimal,
    pub force_hedge_leg_price: Decimal,
    pub force_hedge_sec: i64,
    pub max_pair_cost: Decimal,
    #[serde(default)]
    pub panic_taker_pair_cost: Decimal,
    #[serde(default = "default_regime_gate_enabled")]
    pub regime_gate_enabled: bool,
    #[serde(default = "default_regime_cooldown_sec")]
    pub regime_cooldown_sec: i64,
    pub profiles: Vec<HedgeProfileConfig>,
}

impl Default for HedgeConfig {
    fn default() -> Self {
        Self {
            version: 1,
            // Standalone hedge mode retired: directional strategies now use
            // synthetic hedge-exit & profit-hedge Maker insurance instead.
            enabled: false,
            budget_usd: Decimal::ZERO,
            max_positions: 0,
            max_positions_per_asset: 0,
            max_order_notional_usd: dec!(25),
            min_leg_price: dec!(0.40),
            force_hedge_leg_price: dec!(0.20),
            force_hedge_sec: 90,
            max_pair_cost: dec!(0.975),
            panic_taker_pair_cost: Decimal::ZERO,
            regime_gate_enabled: default_regime_gate_enabled(),
            regime_cooldown_sec: default_regime_cooldown_sec(),
            profiles: STANDARD_HEDGE_PROFILES
                .iter()
                .map(|name| HedgeProfileConfig {
                    name: (*name).to_string(),
                    enabled: false,
                    assets: "BTC,ETH,SOL,XRP".to_string(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HedgeUnpairedLegView {
    pub account_id: String,
    pub strategy: String,
    pub asset: String,
    pub condition_id: String,
    pub direction: String,
    pub shares: Decimal,
    pub entry_price: Decimal,
    pub current_price: Option<Decimal>,
    pub near_force_hedge: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HedgeStatusView {
    pub config: HedgeConfig,
    pub open_positions_count: usize,
    pub used_notional_usd: Decimal,
    pub resting_buy_notional_usd: Decimal,
    pub effective_budget_usd: Decimal,
    pub unpaired_legs: Vec<HedgeUnpairedLegView>,
    pub regime: HedgeRegimeView,
}

pub(crate) fn hedge_config_path_from_core_cfg(
    cfg: &crate::service::config::CoreConfig,
) -> Option<PathBuf> {
    cfg.risk_state_path
        .as_deref()
        .or(cfg.strategy_state_path.as_deref())
        .and_then(|p| Path::new(p).parent())
        .map(|dir| dir.join("hedge-config.json"))
}

pub(crate) fn load_hedge_config(path: Option<&Path>) -> HedgeConfig {
    crate::store::hedge_config::load_hedge_config(path)
}

pub(crate) fn save_hedge_config(path: &Path, cfg: &HedgeConfig) -> CoreResult<()> {
    crate::store::hedge_config::save_hedge_config(path, cfg)
}

fn validate_hedge_config(cfg: &HedgeConfig) -> CoreResult<()> {
    let err = |msg: String| CoreError::new(CoreErrorCode::InvalidParams, msg);
    if cfg.version != 1 {
        return Err(err(format!(
            "hedge.config.set: version must be 1 (got {})",
            cfg.version
        )));
    }
    if cfg.budget_usd < Decimal::ZERO {
        return Err(err("hedge.config.set: budgetUsd must be >= 0".to_string()));
    }
    if cfg.max_order_notional_usd < Decimal::ZERO {
        return Err(err(
            "hedge.config.set: maxOrderNotionalUsd must be >= 0".to_string()
        ));
    }
    if cfg.min_leg_price < dec!(0.01) || cfg.min_leg_price > dec!(0.49) {
        return Err(err(
            "hedge.config.set: minLegPrice must be in [0.01, 0.49]".to_string()
        ));
    }
    if cfg.force_hedge_leg_price < Decimal::ZERO || cfg.force_hedge_leg_price > dec!(0.50) {
        return Err(err(
            "hedge.config.set: forceHedgeLegPrice must be in [0.00, 0.50]".to_string(),
        ));
    }
    if cfg.force_hedge_sec < 0 || cfg.force_hedge_sec > 300 {
        return Err(err(
            "hedge.config.set: forceHedgeSec must be in [0, 300]".to_string()
        ));
    }
    if cfg.max_pair_cost < dec!(0.50) || cfg.max_pair_cost > dec!(0.999) {
        return Err(err(
            "hedge.config.set: maxPairCost must be in [0.50, 0.999]".to_string(),
        ));
    }
    if cfg.panic_taker_pair_cost < Decimal::ZERO || cfg.panic_taker_pair_cost > dec!(1.500) {
        return Err(err(
            "hedge.config.set: panicTakerPairCost must be in [0.000, 1.500]".to_string(),
        ));
    }
    if cfg.regime_cooldown_sec < 15 || cfg.regime_cooldown_sec > 600 {
        return Err(err(
            "hedge.config.set: regimeCooldownSec must be in [15, 600]".to_string(),
        ));
    }
    Ok(())
}

impl Core {
    pub fn hedge_config(&self) -> &HedgeConfig {
        &self.hedge_config
    }

    pub(crate) fn apply_hedge_params_to_engine(&mut self) {
        let cfg = self.hedge_config.clone();
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        engine.set_hedge_max_order_notional(cfg.max_order_notional_usd);
        let shared = [
            ("min_leg_price".to_string(), cfg.min_leg_price.to_string()),
            (
                "force_hedge_leg_price".to_string(),
                cfg.force_hedge_leg_price.to_string(),
            ),
            (
                "force_hedge_sec".to_string(),
                cfg.force_hedge_sec.to_string(),
            ),
            ("max_pair_cost".to_string(), cfg.max_pair_cost.to_string()),
            (
                "panic_taker_pair_cost".to_string(),
                cfg.panic_taker_pair_cost.to_string(),
            ),
        ];
        for prof in &cfg.profiles {
            let mut overrides = shared.to_vec();
            overrides.push(("assets".to_string(), prof.assets.clone()));
            let _ = engine.apply_string_params(&prof.name, &overrides);
        }
    }

    pub(crate) fn apply_hedge_config_to_engine(&mut self) {
        self.apply_hedge_params_to_engine();
        if let Some(engine) = self.engine.as_mut() {
            for prof in &self.hedge_config.profiles {
                engine.set_strategy_enabled(&prof.name, self.hedge_config.enabled && prof.enabled);
            }
        }
    }

    pub fn set_hedge_config(&mut self, cfg: HedgeConfig) -> CoreResult<()> {
        validate_hedge_config(&cfg)?;
        if let Some(store) = self.store.as_deref() {
            let json = serde_json::to_string(&cfg).map_err(|e| {
                CoreError::new(
                    CoreErrorCode::Internal,
                    format!("hedge.config.set serialize failed: {e}"),
                )
            })?;
            let default_acct = blitzkrieg_market_api::default_account_id();
            let scope = crate::store::AccountScope::new(&default_acct);
            match store.put_setting(scope, HEDGE_CONFIG_SETTING, Some(&json)) {
                Ok(crate::store::WriteOutcome::Persisted) => {}
                Ok(crate::store::WriteOutcome::MemoryOnly { reason }) => {
                    return Err(CoreError::new(
                        CoreErrorCode::Internal,
                        format!("hedge.config.set: store refused durable write ({reason:?})"),
                    ));
                }
                Err(e) => {
                    return Err(CoreError::new(
                        CoreErrorCode::Internal,
                        format!("hedge.config.set: SQLite write failed ({})", e.message),
                    ));
                }
            }
        } else if self.account_risk_db.is_some() {
            return Err(CoreError::new(
                CoreErrorCode::Internal,
                "hedge.config.set: StoreApi is not attached while account_risk_db is open"
                    .to_string(),
            ));
        } else if let Some(path) = hedge_config_path_from_core_cfg(&self.config) {
            save_hedge_config(&path, &cfg)?;
        }
        self.hedge_regime_guard
            .set_config(cfg.regime_gate_enabled, cfg.regime_cooldown_sec);
        self.hedge_config = cfg;
        self.apply_hedge_config_to_engine();
        Ok(())
    }

    pub fn hedge_status(&self) -> HedgeStatusView {
        let open = self.positions.open_positions();
        let hedge_open: Vec<_> = open
            .iter()
            .filter(|p| is_hedge_strategy(&p.strategy))
            .collect();
        let used_notional_usd: Decimal = hedge_open.iter().map(|p| p.cost_usd).sum();
        let resting_buy_notional_usd: Decimal = self
            .ome
            .live_orders()
            .iter()
            .filter(|o| o.side == crate::model::Side::Buy && is_hedge_strategy(&o.strategy))
            .map(|o| (o.price * (o.size - o.filled_size)).max(Decimal::ZERO))
            .sum();
        let effective_budget_usd = if self.hedge_config.budget_usd > Decimal::ZERO {
            self.hedge_config.budget_usd
        } else {
            self.risk.config().max_open_notional_usd
        };

        let mut unpaired_legs = Vec::new();
        for p in &hedge_open {
            let has_counterpart = hedge_open.iter().any(|other| {
                other.account_id == p.account_id
                    && other.condition_id == p.condition_id
                    && other.direction != p.direction
                    && other.shares > Decimal::ZERO
            });
            if !has_counterpart && p.shares > Decimal::ZERO {
                let current_price = self.books.get(&p.token_id).and_then(|b| b.best_bid());
                let near_force_hedge = current_price
                    .is_some_and(|px| px <= self.hedge_config.force_hedge_leg_price + dec!(0.05));
                unpaired_legs.push(HedgeUnpairedLegView {
                    account_id: p.account_id.to_string(),
                    strategy: p.strategy.clone(),
                    asset: p.asset.clone(),
                    condition_id: p.condition_id.clone(),
                    direction: p.direction.as_str().to_string(),
                    shares: p.shares,
                    entry_price: p.cost_usd / p.shares,
                    current_price,
                    near_force_hedge,
                });
            }
        }

        HedgeStatusView {
            config: self.hedge_config.clone(),
            open_positions_count: hedge_open.len(),
            used_notional_usd,
            resting_buy_notional_usd,
            effective_budget_usd,
            unpaired_legs,
            regime: self.hedge_regime_guard.status_view(now_ms()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CryptoMarket, OrderbookSnapshot};
    use crate::strategies::{EngineStrategy, StrategyCtx};
    use crate::strategy_engine::lua_loader::{LuaEngineAdapter, load_lua_package};
    use std::path::PathBuf;

    #[test]
    fn default_hedge_config_has_three_standard_profiles_and_ev_floors() {
        let cfg = HedgeConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.profiles.iter().all(|p| !p.enabled));
        assert_eq!(cfg.max_order_notional_usd, dec!(25));
        assert_eq!(cfg.min_leg_price, dec!(0.40));
        assert_eq!(cfg.force_hedge_leg_price, dec!(0.20));
        assert_eq!(cfg.force_hedge_sec, 90);
        assert_eq!(cfg.max_pair_cost, dec!(0.975));
        assert_eq!(cfg.panic_taker_pair_cost, Decimal::ZERO);
        assert_eq!(cfg.profiles.len(), 3);
        let names: Vec<&str> = cfg.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "pair_tight_5m_maker",
                "pair_mid_5m_maker",
                "pair_passive_5m_maker",
            ]
        );
    }

    #[test]
    fn validate_rejects_invalid_hedge_bounds() {
        let cfg = HedgeConfig {
            min_leg_price: dec!(0.60),
            ..Default::default()
        };
        assert!(validate_hedge_config(&cfg).is_err());

        let cfg = HedgeConfig {
            force_hedge_leg_price: dec!(0.80),
            ..Default::default()
        };
        assert!(validate_hedge_config(&cfg).is_err());

        let cfg = HedgeConfig {
            budget_usd: dec!(-1),
            ..Default::default()
        };
        assert!(validate_hedge_config(&cfg).is_err());

        let cfg = HedgeConfig {
            panic_taker_pair_cost: dec!(1.80),
            ..Default::default()
        };
        assert!(validate_hedge_config(&cfg).is_err());
    }

    #[test]
    fn unified_pair_mid_package_respects_assets_tunable() {
        let pkg_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../user_layer/strategies_lua/pair_mid_5m_maker");
        let loaded = load_lua_package(&pkg_dir).expect("pair_mid_5m_maker must load");
        let mut tunables = loaded.tunables;
        tunables.insert("assets".to_string(), "BTC".to_string());
        let mut adapter = LuaEngineAdapter::new(loaded.strategy, tunables);

        let now = 1_700_000_000_000i64;
        let slot = now / 300_000;
        let eth_market = CryptoMarket {
            asset: "ETH".into(),
            condition_id: "cond_eth".into(),
            question_id: "q_eth".into(),
            up_token_id: "eth_up".to_string(),
            down_token_id: "eth_down".to_string(),
            up_price: dec!(0.50),
            down_price: dec!(0.50),
            expires_at_ms: now + 250_000,
            round_slot: slot,
            round_duration_sec: 300,
            archive_verdict: false,
            venue: String::new(),
            neg_risk: false,
            question: "ETH 5m".into(),
        };
        let up_b = OrderbookSnapshot::from_levels(
            "eth_up",
            vec![(dec!(0.44), dec!(500))],
            vec![(dec!(0.45), dec!(500))],
            now,
        );
        let down_b = OrderbookSnapshot::from_levels(
            "eth_down",
            vec![(dec!(0.44), dec!(500))],
            vec![(dec!(0.45), dec!(500))],
            now,
        );
        let fresh = move |t: &str| match t {
            "eth_up" => Some(up_b.clone()),
            "eth_down" => Some(down_b.clone()),
            _ => None,
        };
        let markets = vec![eth_market];
        let ctx = StrategyCtx::new(&markets, slot, 250, now, &fresh);
        let cands = adapter.find_candidates(&ctx);
        assert!(
            cands.is_empty(),
            "ETH must be skipped when assets=BTC: {cands:?}"
        );
    }

    #[test]
    fn core_regime_gate_blocks_fresh_pair_entry_and_cancels_fresh_resting() {
        let mut core = Core::new(crate::service::CoreConfig {
            mode: crate::model::Mode::Dry,
            dry_seed_balance: dec!(1000),
            ..Default::default()
        });
        core.hedge_config.enabled = true;
        let t0 = 1_700_000_000_000i64;
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_up".to_string(),
                bids: vec![(dec!(0.47), dec!(100))],
                asks: vec![(dec!(0.49), dec!(100))],
                now_ms: t0,
            },
            t0,
        );
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_down".to_string(),
                bids: vec![(dec!(0.47), dec!(100))],
                asks: vec![(dec!(0.49), dec!(100))],
                now_ms: t0,
            },
            t0,
        );

        let fresh_req = crate::model::OrderRequest {
            token_id: "eth_up".to_string(),
            condition_id: "cond_eth_1".to_string(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(10),
            internal_key: "pair_mid_5m_maker:ETH:up:100".to_string(),
            strategy: "pair_mid_5m_maker".to_string(),
            asset: "ETH".to_string(),
            direction: "up".to_string(),
            round_slot: 100,
            account_id: crate::model::default_account_id(),
        };
        let (resting_id, _) = core
            .place(fresh_req, -1, t0)
            .expect("fresh pair entry in Chop must succeed");
        assert!(
            core.ome
                .get(&resting_id)
                .is_some_and(|o| o.status.is_live())
        );

        for i in 0..11 {
            let ts = t0 + i * 2_000;
            core.engine_on_data(
                crate::engine::DataEvent::Spot {
                    asset: "BTC".to_string(),
                    price: dec!(60000) + Decimal::from(i * 15),
                    trade_time: Some(ts),
                    now_ms: ts,
                },
                ts,
            );
        }
        assert_eq!(
            core.hedge_regime_guard.state(),
            crate::service::HedgeMarketRegime::TrendShock
        );

        core.tick(t0 + 21_000).expect("tick ok");
        assert!(
            core.ome
                .get(&resting_id)
                .is_some_and(|o| !o.status.is_live()),
            "fresh resting pair BUY must be cancelled on TrendShock"
        );
        assert_eq!(core.hedge_status().regime.cancelled_resting, 1);

        let blocked_req = crate::model::OrderRequest {
            token_id: "eth_down".to_string(),
            condition_id: "cond_eth_2".to_string(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(10),
            internal_key: "pair_mid_5m_maker:ETH:down:101".to_string(),
            strategy: "pair_mid_5m_maker".to_string(),
            asset: "ETH".to_string(),
            direction: "down".to_string(),
            round_slot: 101,
            account_id: crate::model::default_account_id(),
        };
        let err = core
            .place(blocked_req, -1, t0 + 22_000)
            .expect_err("fresh pair entry must be blocked during TrendShock");
        assert!(
            err.message.contains("hedge_regime_trend_shock"),
            "unexpected error: {}",
            err.message
        );
        assert!(core.hedge_status().regime.blocked_entries >= 1);
    }

    #[test]
    fn core_serial_pair_lock_allows_same_condition_and_blocks_second_coin() {
        let mut core = Core::new(crate::service::CoreConfig {
            mode: crate::model::Mode::Dry,
            dry_seed_balance: dec!(1000),
            positions: crate::position::PositionConfig {
                max_positions: 10,
                ..Default::default()
            },
            ..Default::default()
        });
        core.hedge_config.enabled = true;
        let t0 = 1_700_000_000_000i64;
        let slot = t0 / 300_000;
        for tok in ["eth_up", "eth_down", "xrp_down"] {
            core.engine_on_data(
                crate::engine::DataEvent::Book {
                    token_id: tok.to_string(),
                    bids: vec![(dec!(0.47), dec!(100))],
                    asks: vec![(dec!(0.49), dec!(100))],
                    now_ms: t0,
                },
                t0,
            );
        }

        // 1) ETH UP resting BUY succeeds
        let eth_up_req = crate::model::OrderRequest {
            token_id: "eth_up".to_string(),
            condition_id: "cond_eth_serial".to_string(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(10),
            internal_key: format!("pair_mid_5m_maker:ETH:up:{slot}"),
            strategy: "pair_mid_5m_maker".to_string(),
            asset: "ETH".to_string(),
            direction: "up".to_string(),
            round_slot: slot,
            account_id: crate::model::default_account_id(),
        };
        core.place(eth_up_req, -1, t0)
            .expect("first ETH UP leg must succeed");

        // 2) ETH DOWN on the SAME condition_id also succeeds
        let eth_down_req = crate::model::OrderRequest {
            token_id: "eth_down".to_string(),
            condition_id: "cond_eth_serial".to_string(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(10),
            internal_key: format!("pair_mid_5m_maker:ETH:down:{slot}"),
            strategy: "pair_mid_5m_maker".to_string(),
            asset: "ETH".to_string(),
            direction: "down".to_string(),
            round_slot: slot,
            account_id: crate::model::default_account_id(),
        };
        let (eth_down_id, _) = core
            .place(eth_down_req, -1, t0)
            .expect("second leg on same condition must succeed");

        // 3) Concurrent XRP fresh opening on a DIFFERENT condition is blocked
        let xrp_req = crate::model::OrderRequest {
            token_id: "xrp_down".to_string(),
            condition_id: "cond_xrp_serial".to_string(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(10),
            internal_key: format!("pair_mid_5m_maker:XRP:down:{slot}"),
            strategy: "pair_mid_5m_maker".to_string(),
            asset: "XRP".to_string(),
            direction: "down".to_string(),
            round_slot: slot,
            account_id: crate::model::default_account_id(),
        };
        let err = core
            .place(xrp_req.clone(), -1, t0 + 100)
            .expect_err("second coin must be blocked while ETH pair is resting");
        assert!(
            err.message.contains("hedge_serial_pair_lock"),
            "unexpected error: {}",
            err.message
        );

        // 4) ETH UP fills while ETH DOWN is cancelled -> unpaired ETH leg still blocks XRP
        let t1 = t0 + 1_000;
        core.cancel(&eth_down_id, t1).expect("cancel ETH DOWN");
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_up".to_string(),
                bids: vec![(dec!(0.46), dec!(100))],
                asks: vec![(dec!(0.47), dec!(100))],
                now_ms: t1,
            },
            t1,
        );
        let err2 = core
            .place(xrp_req.clone(), -1, t1 + 100)
            .expect_err("second coin must remain blocked while ETH has unpaired leg");
        assert!(
            err2.message.contains("hedge_serial_pair_lock"),
            "unexpected error: {}",
            err2.message
        );

        // 5) Once ETH DOWN completes (balanced pair), XRP is immediately allowed
        let t2 = t1 + 2_000;
        let eth_down_fill = crate::model::OrderRequest {
            token_id: "eth_down".to_string(),
            condition_id: "cond_eth_serial".to_string(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Taker,
            price: dec!(0.50),
            size: dec!(10),
            internal_key: format!("pair_mid_5m_maker:ETH:down:{slot}:complete"),
            strategy: "pair_mid_5m_maker".to_string(),
            asset: "ETH".to_string(),
            direction: "down".to_string(),
            round_slot: slot,
            account_id: crate::model::default_account_id(),
        };
        core.place(eth_down_fill, 0, t2)
            .expect("completing ETH DOWN must succeed");
        core.place(xrp_req, -1, t2 + 100)
            .expect("XRP must be allowed once ETH pair is balanced");
    }

    #[test]
    fn core_book_mid_jump_and_early_taker_rescue_cuts_loss_at_ten_seconds() {
        let cfg = crate::service::CoreConfig {
            mode: crate::model::Mode::Dry,
            dry_seed_balance: dec!(1000),
            auto_exits_enabled: false,
            engine_enabled: true,
            round_duration_sec: 300,
            ..Default::default()
        };
        let mut core = Core::new(cfg.clone());
        core.hedge_config.enabled = true;
        let engine = crate::engine::Engine::new(cfg.engine_config());
        core.enable_engine(engine);

        let slot = 5_666_700i64;
        let t0 = slot * 300_000 + 40_000;
        core.engine_on_data(
            crate::engine::DataEvent::RoundMarkets {
                markets: vec![CryptoMarket {
                    asset: "ETH".into(),
                    condition_id: "cond_eth_early_rescue".into(),
                    question_id: "q_eth_early_rescue".into(),
                    up_token_id: "eth_up_er".into(),
                    down_token_id: "eth_down_er".into(),
                    up_price: dec!(0.49),
                    down_price: dec!(0.49),
                    expires_at_ms: slot * 300_000 + 300_000,
                    round_slot: slot,
                    round_duration_sec: 300,
                    archive_verdict: false,
                    venue: "polymarket".into(),
                    neg_risk: false,
                    question: "ETH 5m early rescue".into(),
                }],
                now_ms: t0,
            },
            t0,
        );
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_down_er".into(),
                bids: vec![(dec!(0.47), dec!(100))],
                asks: vec![(dec!(0.49), dec!(100))],
                now_ms: t0,
            },
            t0,
        );
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_up_er".into(),
                bids: vec![(dec!(0.47), dec!(100))],
                asks: vec![(dec!(0.49), dec!(100))],
                now_ms: t0,
            },
            t0,
        );

        // Place both Maker legs @ 0.48
        let down_req = crate::model::OrderRequest {
            token_id: "eth_down_er".into(),
            condition_id: "cond_eth_early_rescue".into(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(50),
            internal_key: format!("pair_mid_5m_maker:ETH:down:{slot}"),
            strategy: "pair_mid_5m_maker".into(),
            asset: "ETH".into(),
            direction: "down".into(),
            round_slot: slot,
            account_id: crate::model::default_account_id(),
        };
        let up_req = crate::model::OrderRequest {
            token_id: "eth_up_er".into(),
            condition_id: "cond_eth_early_rescue".into(),
            side: crate::model::Side::Buy,
            mode: crate::model::FillPolicy::Maker,
            price: dec!(0.48),
            size: dec!(50),
            internal_key: format!("pair_mid_5m_maker:ETH:up:{slot}"),
            strategy: "pair_mid_5m_maker".into(),
            asset: "ETH".into(),
            direction: "up".into(),
            round_slot: slot,
            account_id: crate::model::default_account_id(),
        };
        core.place(down_req, -1, t0).expect("ETH DOWN rests");
        let (up_maker_id, _) = core.place(up_req, -1, t0).expect("ETH UP rests");

        // T+1s: ETH DOWN fills @ 0.48 (unpaired single leg)
        let t1 = t0 + 1_000;
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_down_er".into(),
                bids: vec![(dec!(0.47), dec!(200))],
                asks: vec![(dec!(0.48), dec!(200))],
                now_ms: t1,
            },
            t1,
        );
        assert_eq!(core.positions.open_positions().len(), 1);
        assert_eq!(
            core.positions.open_positions()[0].partner_token_id,
            "eth_up_er"
        );

        // T+12s (unpaired age = 11s >= 10s): sharp book mid jump >= 0.18 in 2s
        // isolates ETH in Transition AND moves ETH DOWN bid to 0.28 (0.48 - 0.28 = 0.20 >= 0.08)
        // with ETH UP ask at 0.61 (0.48 + 0.61 = 1.09 >= 1.08).
        let t2 = t1 + 9_000;
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_down_er".into(),
                bids: vec![(dec!(0.46), dec!(200))],
                asks: vec![(dec!(0.48), dec!(200))],
                now_ms: t2,
            },
            t2,
        );
        let t3 = t2 + 2_000;
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_down_er".into(),
                bids: vec![(dec!(0.28), dec!(200))],
                asks: vec![(dec!(0.30), dec!(200))],
                now_ms: t3,
            },
            t3,
        );
        core.engine_on_data(
            crate::engine::DataEvent::Book {
                token_id: "eth_up_er".into(),
                bids: vec![(dec!(0.59), dec!(200))],
                asks: vec![(dec!(0.61), dec!(200))],
                now_ms: t3,
            },
            t3,
        );
        assert_eq!(
            core.hedge_regime_guard.state(),
            crate::service::HedgeMarketRegime::Transition,
            "single-asset 5s book mid jump >= 0.18 must isolate ETH in Transition"
        );
        assert!(
            core.hedge_regime_guard
                .is_asset_adversely_stressed("ETH", false, t3),
            "ETH DOWN leg must be flagged adversely stressed by ETH book jump"
        );

        // tick() must retire resting ETH UP maker and fill Taker rescue @ 0.61
        core.tick(t3).expect("tick executes early taker rescue");
        assert_eq!(
            core.ome.get(&up_maker_id).unwrap().status,
            crate::model::OrderStatus::Cancelled,
            "resting opposite Maker must be cancelled before Taker rescue"
        );
        let up_pos = core
            .positions
            .open_positions()
            .iter()
            .find(|p| p.token_id == "eth_up_er")
            .expect("ETH UP early Taker rescue position must fill");
        assert_eq!(up_pos.shares, dec!(50));
        // Rescue filled at 0.61 (loss = 50 * (0.48 + 0.61 - 1.00) = $4.50 instead of $30+!)
        assert_eq!(up_pos.cost_usd / up_pos.shares, dec!(0.61));
    }
}
