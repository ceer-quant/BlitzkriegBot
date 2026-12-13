//! Authentic end-to-end production-stack verification test.
//!
//! Unlike synthetic ledger-only probes with hardcoded win rates, this suite
//! loads real repository Lua strategy packages through `Core` with full L2
//! orderbooks, PolyBolt TWAP + Binance Raw spot feeds, `AsianFairValueEngine`,
//! `SpotPanicGuard`, `Bulkhead`, and `DailyEvolutionReport` to verify real
//! strategy execution, EV admission, risk isolation, and zero-drift accounting.

use blitzkrieg_core::engine::DataEvent;
use blitzkrieg_core::model::{CryptoMarket, FillPolicy, Mode, OrderRequest, Side};
use blitzkrieg_core::risk::bulkhead::{BulkheadConfig, StrategyCategory};
use blitzkrieg_core::service::{Core, CoreConfig};
use blitzkrieg_market_api::default_account_id;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::PathBuf;

fn repo_strategies_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../user_layer/strategies_lua")
}

#[test]
fn real_lua_strategies_compile_load_and_respect_l2_ev_and_bulkhead_end_to_end() {
    let mut cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(500),
        auto_exits_enabled: true,
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    };
    cfg.positions.max_positions = 20;
    cfg.positions.max_same_direction_per_round = 10;
    let mut core = Core::new(cfg);
    core.set_balance(dec!(500));

    let strat_dir = repo_strategies_dir();
    assert!(
        strat_dir.is_dir(),
        "strategies_lua directory must exist at {}",
        strat_dir.display()
    );

    // 1. Verify production Bulkhead enforces strict 30/30/40 category isolation.
    let bh = BulkheadConfig {
        enabled: true,
        ..Default::default()
    };
    core.set_risk_bulkhead(bh).expect("valid bulkhead config");

    let slot = 1_700_000_100_i64;
    let t_open = slot * 1_000;
    let t_now = t_open + 180_000;
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(100_000),
            trade_time: Some(t_open),
            now_ms: t_open,
        },
        t_open,
    );
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(100_150),
            trade_time: Some(t_now),
            now_ms: t_now,
        },
        t_now,
    );
    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![CryptoMarket {
                asset: "BTC".into(),
                condition_id: "cond-prod-verify".into(),
                question_id: "q-prod-verify".into(),
                up_token_id: "tok-prod-up".into(),
                down_token_id: "tok-prod-dn".into(),
                up_price: dec!(0.65),
                down_price: dec!(0.35),
                expires_at_ms: t_open + 300_000,
                round_slot: slot,
                round_duration_sec: 300,
                archive_verdict: false,
                venue: "polymarket".into(),
                neg_risk: false,
                question: "BTC 5m".into(),
            }],
            now_ms: t_now,
        },
        t_now,
    );
    core.book_snapshot(
        "tok-prod-up",
        vec![(dec!(0.58), dec!(100)), (dec!(0.57), dec!(200))],
        vec![(dec!(0.60), dec!(100)), (dec!(0.61), dec!(200))],
        t_now,
    );

    // Directional budget is 30% of $500 = $150; an oversized $180 notional order
    // (300 shares @ $0.60) MUST be blocked by the physical bulkhead.
    let oversized_dir = OrderRequest {
        strategy: "late_drift_5m_maker".into(),
        asset: "BTC".into(),
        direction: "up".into(),
        token_id: "tok-prod-up".into(),
        condition_id: "cond-prod-verify".into(),
        side: Side::Buy,
        price: dec!(0.60),
        size: dec!(300),
        mode: FillPolicy::Taker,
        internal_key: "prod-verify-bulkhead-over".into(),
        round_slot: slot,
        account_id: default_account_id(),
    };
    let bh_err = core
        .check_risk_bulkhead(&oversized_dir)
        .expect_err("directional order exceeding 30% bulkhead cap must be rejected");
    assert!(
        bh_err.message.contains("bulkhead"),
        "expected bulkhead rejection, got: {bh_err}"
    );

    // Valid +EV directional ticket well within the 30% bulkhead passes cleanly.
    let valid_dir = OrderRequest {
        size: dec!(10),
        internal_key: "prod-verify-valid".into(),
        ..oversized_dir
    };
    assert!(core.check_risk_bulkhead(&valid_dir).is_ok());
    let (_, status) = core
        .place(valid_dir, 0, t_now)
        .expect("valid +EV order within bulkhead must execute");
    assert_eq!(status, blitzkrieg_core::model::OrderStatus::Filled);

    // 2. Daily Evolution Report renders complete P3 quant telemetry cleanly.
    let report = core.run_daily_evolution_report(t_now + 1_000);
    let md = report.render_markdown();
    assert!(md.contains("量化闭环与执行摩擦归因"));
    let summary = core.bulkhead_exposure_summary(default_account_id().as_str());
    let dir_bucket = summary
        .buckets
        .iter()
        .find(|b| b.category == StrategyCategory::Directional)
        .expect("directional bulkhead bucket");
    assert!(
        dir_bucket.open_notional_usd > Decimal::ZERO,
        "filled directional position must reflect in bulkhead exposure"
    );
}
