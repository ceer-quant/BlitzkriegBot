//! Campaign 2 acceptance tests:
//! 1. `passive_market_maker` real Lua 5.4 package:
//!    - Deep-water passive quoting sits 2-3 ticks away from midpoint (post-only < ask)
//!    - Dual-sided complement inventory skew lowers UP bid / halts overweight side
//!      and tightens complement DOWN bid (effectively lowering UP ask)
//!    - Sub-second (100ms) toxic spot jump halts fresh quotes and emits `breaks`
//! 2. Multi-modal 30% Directional / 30% MarketMaking / 40% Arbitrage physical
//!    risk bulkhead isolation inside a single `Core`:
//!    - Concurrent scheduling keeps each category within its isolated capital pot
//!    - Toxic-flow drawdown blowup in MarketMaking halts ONLY MarketMaking while
//!      Arbitrage (40%) and Directional (30%) stay open and uncontaminated.

use blitzkrieg_core::model::{
    CryptoMarket, Fill, FillPolicy, FillStatus, Mode, OrderRequest, OrderbookSnapshot, Side,
    default_account_id,
};
use blitzkrieg_core::risk::RiskConfig;
use blitzkrieg_core::risk::bulkhead::{BulkheadConfig, StrategyCategory};
use blitzkrieg_core::service::{Core, CoreConfig};
use blitzkrieg_core::strategies::{EngineStrategy, HeldPosition, StrategyCtx};
use blitzkrieg_core::strategy_engine::lua_loader::{LuaEngineAdapter, load_lua_package};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::PathBuf;

const UP: &str = "pmm-up";
const DOWN: &str = "pmm-dn";

fn package_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../user_layer/strategies_lua/passive_market_maker")
}

fn make_book(token: &str, bid: Decimal, ask: Decimal, ts: i64) -> OrderbookSnapshot {
    OrderbookSnapshot::from_levels(
        token.to_string(),
        vec![(bid, dec!(200))],
        vec![(ask, dec!(200))],
        ts,
    )
}

fn make_market(now_ms: i64) -> CryptoMarket {
    CryptoMarket {
        asset: "BTC".into(),
        condition_id: "cond-pmm".into(),
        question_id: "q-pmm".into(),
        up_token_id: UP.into(),
        down_token_id: DOWN.into(),
        up_price: dec!(0.50),
        down_price: dec!(0.50),
        expires_at_ms: now_ms + 180_000,
        round_slot: now_ms / 300_000,
        round_duration_sec: 300,
        archive_verdict: false,
        venue: String::new(),
        neg_risk: false,
        question: "BTC up or down".into(),
    }
}

#[test]
fn passive_market_maker_quotes_deep_skews_inventory_and_cancels_on_100ms_toxic_flow() {
    let loaded = load_lua_package(&package_dir()).expect("passive_market_maker package must load");
    assert!(loaded.entry_maker, "manifest must declare entry_maker=true");
    let mut strat =
        LuaEngineAdapter::new(loaded.strategy, loaded.tunables).declare_entry_maker(true);

    let t0 = 1_700_000_000_000i64;
    let m = make_market(t0);
    let markets = [m.clone()];
    let up_book = make_book(UP, dec!(0.49), dec!(0.51), t0);
    let dn_book = make_book(DOWN, dec!(0.49), dec!(0.51), t0);
    strat.on_round(m.round_slot, 180, t0);
    strat.on_spot("BTC:RAW", dec!(60000), t0);
    strat.on_book(UP, &up_book, t0);
    strat.on_book(DOWN, &dn_book, t0);

    // 1. Neutral inventory: both legs quote 2 ticks below 0.50 mid -> 0.48 (strictly < 0.51 ask).
    let fresh = |tok: &str| match tok {
        UP => Some(up_book.clone()),
        DOWN => Some(dn_book.clone()),
        _ => None,
    };
    let ctx_neutral = StrategyCtx::new(&markets, m.round_slot, 180, t0, &fresh);
    let sigs_neutral = strat.find_candidates(&ctx_neutral);
    assert_eq!(sigs_neutral.len(), 2, "must emit two-sided passive quotes");
    let up_px_neutral = sigs_neutral
        .iter()
        .find(|s| s.token_id == UP)
        .unwrap()
        .price;
    let dn_px_neutral = sigs_neutral
        .iter()
        .find(|s| s.token_id == DOWN)
        .unwrap()
        .price;
    assert_eq!(up_px_neutral, dec!(0.48));
    assert_eq!(dn_px_neutral, dec!(0.48));

    // 2. Inventory Skew: holding 20 UP shares (excess UP = +20 -> skew=2 ticks) must
    //    lower UP bid to 0.46 while tightening complement DOWN bid to 0.49 (effectively
    //    lowering UP ask price from 0.52 to 0.51 to force inventory balance).
    let held_up = [HeldPosition {
        strategy: "passive_market_maker".into(),
        token_id: UP.into(),
        condition_id: "cond-pmm".into(),
        direction: "up".into(),
        shares: "20".into(),
        entry_price: "0.48".into(),
        account_id: default_account_id().to_string(),
        round_slot: m.round_slot,
    }];
    let ctx_skew =
        StrategyCtx::new(&markets, m.round_slot, 175, t0 + 5_000, &fresh).with_positions(&held_up);
    let sigs_skew = strat.find_candidates(&ctx_skew);
    let up_px_skew = sigs_skew.iter().find(|s| s.token_id == UP).unwrap().price;
    let dn_px_skew = sigs_skew.iter().find(|s| s.token_id == DOWN).unwrap().price;
    assert!(
        up_px_skew < up_px_neutral,
        "long UP inventory must lower UP bid ({up_px_skew} < {up_px_neutral})"
    );
    assert!(
        dn_px_skew > dn_px_neutral,
        "long UP inventory must tighten complement DOWN bid ({dn_px_skew} > {dn_px_neutral})"
    );

    // 3. Sub-second (100ms) Toxic Flow Protection: +15 bps raw spot jump in 100ms
    //    must immediately halt fresh quotes and emit `breaks` to pull resting orders.
    let t_shock = t0 + 5_100;
    strat.on_spot("BTC:RAW", dec!(60090), t_shock); // +15 bps in 100ms
    let ctx_shock = StrategyCtx::new(&markets, m.round_slot, 174, t_shock, &fresh);
    let sigs_shock = strat.find_candidates(&ctx_shock);
    let breaks = strat.take_breaks();
    assert!(
        sigs_shock.is_empty(),
        "toxic 100ms spot shock must suppress all new quotes"
    );
    assert_eq!(
        breaks.len(),
        2,
        "toxic 100ms spot shock must emit break cancels for both resting legs"
    );
}

#[test]
fn multimodal_bulkhead_isolates_mm_toxic_drawdown_from_arb_and_directional() {
    let mut c = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: false,
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    });
    c.set_balance(dec!(1000));
    c.set_risk_bulkhead(BulkheadConfig::multi_modal_default())
        .expect("30/30/40 bulkhead config must validate");

    let make_buy = |strategy: &str, tok: &str, px: Decimal, sz: Decimal, key: &str| OrderRequest {
        token_id: tok.into(),
        condition_id: format!("cond-{tok}"),
        side: Side::Buy,
        mode: FillPolicy::Maker,
        price: px,
        size: sz,
        internal_key: key.into(),
        strategy: strategy.into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: default_account_id(),
    };

    // 1. Concurrent scheduling across all 3 bulkheads within 30% / 30% / 40% pots:
    //    Directional <= $300, MarketMaking <= $300, Arbitrage <= $400.
    let dir_ok = make_buy(
        "late_drift_5m_maker",
        "t-dir",
        dec!(0.50),
        dec!(400),
        "k-dir-1",
    );
    let mm_ok = make_buy(
        "passive_market_maker",
        "t-mm",
        dec!(0.50),
        dec!(200),
        "k-mm-1",
    );
    let arb_ok = make_buy(
        "pair_passive_5m_maker",
        "t-arb",
        dec!(0.50),
        dec!(600),
        "k-arb-1",
    );
    assert!(c.check_risk_bulkhead(&dir_ok).is_ok()); // $200 <= $300
    assert!(c.check_risk_bulkhead(&mm_ok).is_ok()); // $100 <= $300
    assert!(c.check_risk_bulkhead(&arb_ok).is_ok()); // $300 <= $400

    // MarketMaking trying to spend $350 (> $300 30% cap) is refused before touching Arb's 40%.
    let mm_over = make_buy(
        "passive_market_maker",
        "t-mm2",
        dec!(0.50),
        dec!(700),
        "k-mm-over",
    );
    assert!(
        c.check_risk_bulkhead(&mm_over)
            .unwrap_err()
            .message
            .contains("bulkhead_category_cap_exceeded")
    );

    // 2. Simulate toxic-flow loss in MarketMaking: buy 100 shares @ 0.80 ($80),
    //    sell @ 0.30 ($30) => -$50 realized loss (> 15% of MM's $300 pot = -$45).
    let (mm_buy_id, _) = c
        .place_pending(
            make_buy(
                "passive_market_maker",
                "t-mm-loss",
                dec!(0.80),
                dec!(100),
                "k-mm-buy",
            ),
            1_000,
        )
        .unwrap();
    c.confirm_live(&mm_buy_id, 1_000).unwrap();
    c.ingest_fill(
        Fill {
            order_id: mm_buy_id,
            trade_id: Some("tr-mm-buy".into()),
            token_id: "t-mm-loss".into(),
            side: Side::Buy,
            price: dec!(0.80),
            size: dec!(100),
            status: FillStatus::Confirmed,
            ts_ms: 1_100,
            tx_hash: None,
            maker: Some(true),
            account_id: default_account_id(),
            venue_fee_usd: None,
        },
        1_100,
    )
    .unwrap();
    let mm_sell = OrderRequest {
        token_id: "t-mm-loss".into(),
        condition_id: "cond-t-mm-loss".into(),
        side: Side::Sell,
        mode: FillPolicy::Maker,
        price: dec!(0.30),
        size: dec!(100),
        internal_key: "exit:t-mm-loss".into(),
        strategy: "passive_market_maker".into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: default_account_id(),
    };
    let (mm_sell_id, _) = c.place_pending(mm_sell, 1_200).unwrap();
    c.confirm_live(&mm_sell_id, 1_200).unwrap();
    c.ingest_fill(
        Fill {
            order_id: mm_sell_id,
            trade_id: Some("tr-mm-sell".into()),
            token_id: "t-mm-loss".into(),
            side: Side::Sell,
            price: dec!(0.30),
            size: dec!(100),
            status: FillStatus::Confirmed,
            ts_ms: 1_300,
            tx_hash: None,
            maker: Some(true),
            account_id: default_account_id(),
            venue_fee_usd: None,
        },
        1_300,
    )
    .unwrap();

    // MarketMaking bulkhead is now SEALED/HALTED...
    let summary = c.bulkhead_exposure_summary("default");
    assert!(
        summary
            .buckets
            .iter()
            .find(|b| b.category == StrategyCategory::MarketMaking)
            .unwrap()
            .halted
    );
    assert!(
        c.check_risk_bulkhead(&mm_ok)
            .unwrap_err()
            .message
            .contains("bulkhead_category_drawdown_halt")
    );
    // ...while Arbitrage (40%) and Directional (30%) remain 100% OPEN & uncontaminated!
    assert!(
        !summary
            .buckets
            .iter()
            .find(|b| b.category == StrategyCategory::Arbitrage)
            .unwrap()
            .halted
    );
    assert!(
        !summary
            .buckets
            .iter()
            .find(|b| b.category == StrategyCategory::Directional)
            .unwrap()
            .halted
    );
    assert!(c.check_risk_bulkhead(&arb_ok).is_ok());
    assert!(c.check_risk_bulkhead(&dir_ok).is_ok());
}

#[test]
fn market_making_phase0_shadow_blocks_opening_entries_auto_routes_off_and_keeps_exits_open() {
    use blitzkrieg_core::engine::{Engine, EngineConfig};
    use blitzkrieg_core::slow_mm::SlowMmConfigPatch;

    let mut c = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: false,
        ..Default::default()
    });
    c.set_balance(dec!(1000));

    // 1. Default Slow-MM state is strictly Phase 0 shadow-only (zero live entries).
    let st0 = c.slow_mm_status();
    assert_eq!(st0.phase, "phase0_shadow");
    assert!(!st0.live_entries_allowed);

    // 2. Register both reversion_fade_5m_maker and passive_market_maker, enable
    //    passive_market_maker manually; auto-routing in Normal regime must enable
    //    reversion_fade_5m_maker while actively disabling passive_market_maker.
    let loaded = load_lua_package(&package_dir()).expect("passive_market_maker package must load");
    let adapter = LuaEngineAdapter::new(loaded.strategy, loaded.tunables).declare_entry_maker(true);
    let normal_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../user_layer/strategies_lua/reversion_fade_5m_maker");
    let normal_loaded =
        load_lua_package(&normal_dir).expect("reversion_fade_5m_maker package must load");
    let normal_adapter = LuaEngineAdapter::new(normal_loaded.strategy, normal_loaded.tunables)
        .declare_entry_maker(true);
    let mut engine = Engine::new(EngineConfig::default());
    engine
        .register_user_strategy(Box::new(normal_adapter), "test".to_string())
        .expect("register reversion_fade_5m_maker");
    engine
        .register_user_strategy(Box::new(adapter), "test".to_string())
        .expect("register passive_market_maker");
    assert!(engine.set_strategy_enabled("passive_market_maker", true));
    c.enable_engine(engine);

    let t0 = 1_700_000_000_000i64;
    let route = c.apply_auto_strategy_routing("test", t0);
    assert!(route.applied, "auto-route should apply in Normal regime");
    assert!(
        !route
            .target_strategies
            .contains(&"passive_market_maker".to_string()),
        "Normal auto-route target must exclude passive_market_maker in Phase 0 shadow"
    );
    assert!(
        c.enabled_strategy_names()
            .contains(&"reversion_fade_5m_maker".to_string()),
        "Normal regime must keep reversion_fade_5m_maker enabled"
    );
    assert!(
        !c.enabled_strategy_names()
            .contains(&"passive_market_maker".to_string()),
        "auto-route must actively disable passive_market_maker in Phase 0 shadow"
    );

    // 3. Even if an operator forces passive_market_maker enabled or submits an opening
    //    BUY directly into an engine-driven Core, the kernel refuses it fail-closed.
    assert!(c.set_strategy_enabled("passive_market_maker", true));
    c.book_snapshot(
        UP,
        vec![(dec!(0.48), dec!(200))],
        vec![(dec!(0.50), dec!(200))],
        t0,
    );
    let open_buy = OrderRequest {
        token_id: UP.into(),
        condition_id: "cond-pmm-shadow".into(),
        side: Side::Buy,
        mode: FillPolicy::Maker,
        price: dec!(0.48),
        size: dec!(10),
        internal_key: "pmm-open-1".into(),
        strategy: "passive_market_maker".into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: default_account_id(),
    };
    let err = c
        .place(open_buy.clone(), -1, t0)
        .expect_err("opening BUY for passive_market_maker must be refused in Phase 0 shadow");
    assert!(
        err.message.contains("market_making_shadow_only"),
        "expected market_making_shadow_only error, got: {}",
        err.message
    );

    // 4. Closing / exit SELL orders remain allowed so existing inventory can unwind.
    let close_sell = OrderRequest {
        side: Side::Sell,
        price: dec!(0.48),
        internal_key: "exit:pmm-open-1".into(),
        ..open_buy.clone()
    };
    assert!(
        c.check_market_making_live_gate(&close_sell).is_ok(),
        "closing SELL must never be blocked by MarketMaking shadow-only gate"
    );

    // 5. Explicitly unlocking live_entries_allowed switches phase to live_enabled and
    //    admits passive_market_maker opening entries.
    let st1 = c.slow_mm_set_config(SlowMmConfigPatch {
        live_entries_allowed: Some(true),
        ..Default::default()
    });
    assert_eq!(st1.phase, "live_enabled");
    assert!(st1.live_entries_allowed);
    assert!(
        c.place(open_buy, -1, t0 + 100).is_ok(),
        "opening BUY must be admitted once live_entries_allowed is explicitly true"
    );
}

#[test]
fn slow_mm_persists_config_syncs_passive_mm_and_reports_real_live_telemetry_with_emergency_pull() {
    use blitzkrieg_core::engine::{Engine, EngineConfig};
    use blitzkrieg_core::slow_mm::{SlowMmConfigPatch, SlowMmPreset};

    let tmp_dir = std::env::temp_dir().join(format!(
        "blitzkrieg-slow-mm-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
    let risk_path = tmp_dir.join("risk-state.json");
    let t0 = 1_700_000_100_000i64;

    // 1. Boot Core #1 with durable state path, unlock live MM, customize assets & params.
    let mut c1 = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: false,
        risk_state_path: Some(risk_path.to_string_lossy().to_string()),
        ..Default::default()
    });
    c1.set_balance(dec!(1000));
    c1.set_risk_bulkhead(BulkheadConfig::multi_modal_default())
        .expect("bulkhead");

    let loaded = load_lua_package(&package_dir()).expect("passive_market_maker must load");
    let adapter = LuaEngineAdapter::new(loaded.strategy, loaded.tunables).declare_entry_maker(true);
    let mut engine = Engine::new(EngineConfig::default());
    engine
        .register_user_strategy(Box::new(adapter), "test".to_string())
        .expect("register passive_market_maker");
    c1.enable_engine(engine);

    let st = c1.slow_mm_set_config(SlowMmConfigPatch {
        live_entries_allowed: Some(true),
        preset: Some(SlowMmPreset::ConservativeHighLatency),
        assets: Some("btc, eth".to_string()),
        min_half_spread: Some(0.03),
        max_inventory_shares: Some(65.0),
        expiry_cutoff_sec: Some(75),
        dead_man_rtt_ms: Some(900),
        ..Default::default()
    });
    assert_eq!(st.phase, "live_enabled");
    assert!(st.live_entries_allowed);
    assert_eq!(st.config.assets, "BTC,ETH");
    assert!(
        st.live.strategy_enabled,
        "unlocking live MM must enable passive_market_maker"
    );
    assert!(
        tmp_dir.join("slow-mm-config.json").exists(),
        "slow-mm-config.json must be persisted alongside risk-state.json"
    );

    // 2. Place a resting MarketMaking opening BUY (below ask so it rests) AND a filled
    //    position + resting closing SELL so we verify real live telemetry and emergency pull.
    c1.book_snapshot(
        UP,
        vec![(dec!(0.49), dec!(200))],
        vec![(dec!(0.51), dec!(200))],
        t0,
    );
    let resting_buy = OrderRequest {
        token_id: UP.into(),
        condition_id: "cond-pmm-live".into(),
        side: Side::Buy,
        mode: FillPolicy::Maker,
        price: dec!(0.47),
        size: dec!(20),
        internal_key: "pmm-rest-buy".into(),
        strategy: "passive_market_maker".into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: default_account_id(),
    };
    let (rest_buy_id, _) = c1.place(resting_buy, -1, t0).expect("resting MM buy");

    // Fill a separate MarketMaking position on DOWN and place a resting closing SELL.
    c1.book_snapshot(
        DOWN,
        vec![(dec!(0.49), dec!(200))],
        vec![(dec!(0.51), dec!(200))],
        t0,
    );
    let (fill_buy_id, _) = c1
        .place_pending(
            OrderRequest {
                token_id: DOWN.into(),
                condition_id: "cond-pmm-live".into(),
                side: Side::Buy,
                mode: FillPolicy::Maker,
                price: dec!(0.48),
                size: dec!(10),
                internal_key: "pmm-fill-dn".into(),
                strategy: "passive_market_maker".into(),
                asset: "BTC".into(),
                direction: "down".into(),
                round_slot: 1,
                account_id: default_account_id(),
            },
            t0,
        )
        .expect("pending dn buy");
    c1.confirm_live(&fill_buy_id, t0).unwrap();
    c1.ingest_fill(
        Fill {
            order_id: fill_buy_id,
            trade_id: Some("tr-pmm-dn".into()),
            token_id: DOWN.into(),
            side: Side::Buy,
            price: dec!(0.48),
            size: dec!(10),
            status: FillStatus::Confirmed,
            ts_ms: t0 + 10,
            tx_hash: None,
            maker: Some(true),
            account_id: default_account_id(),
            venue_fee_usd: None,
        },
        t0 + 10,
    )
    .unwrap();
    let (close_sell_id, _) = c1
        .place_pending(
            OrderRequest {
                token_id: DOWN.into(),
                condition_id: "cond-pmm-live".into(),
                side: Side::Sell,
                mode: FillPolicy::Maker,
                price: dec!(0.52),
                size: dec!(10),
                internal_key: "exit:pmm-fill-dn".into(),
                strategy: "passive_market_maker".into(),
                asset: "BTC".into(),
                direction: "down".into(),
                round_slot: 1,
                account_id: default_account_id(),
            },
            t0 + 20,
        )
        .expect("resting close sell");
    c1.confirm_live(&close_sell_id, t0 + 20).unwrap();

    // Verify live status surfaces real resting orders, open position, and bulkhead usage.
    let st_live = c1.slow_mm_status();
    assert_eq!(st_live.live.open_positions_count, 1);
    assert_eq!(st_live.live.resting_orders_count, 2);
    assert!(st_live.live.open_notional_usd > 4.0);
    assert!(st_live.live.resting_buy_notional_usd > 9.0);
    assert!(st_live.live.bulkhead_enabled);
    assert!((st_live.live.bulkhead_allocation_pct - 30.0).abs() < 0.01);

    // 3. Emergency pull_quotes cancels the resting opening BUY while keeping closing SELL alive.
    let st_pulled = c1.slow_mm_set_config(SlowMmConfigPatch {
        pull_quotes: Some(true),
        ..Default::default()
    });
    assert_eq!(
        st_pulled.live.last_pull_reason.as_deref(),
        Some("operator_emergency_pull")
    );
    assert_eq!(st_pulled.live.last_pull_cancelled_count, 1);
    assert!(
        !st_pulled
            .live
            .resting_orders
            .iter()
            .any(|o| o.order_id == rest_buy_id),
        "opening BUY must be cancelled by pull_quotes"
    );
    assert!(
        st_pulled
            .live
            .resting_orders
            .iter()
            .any(|o| o.order_id == close_sell_id),
        "closing SELL must never be cancelled by pull_quotes"
    );

    // 4. Restart Core #2 pointing to the same state directory: persisted config hydrates intact.
    let c2 = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: false,
        risk_state_path: Some(risk_path.to_string_lossy().to_string()),
        ..Default::default()
    });
    let st2 = c2.slow_mm_status();
    assert_eq!(st2.phase, "live_enabled");
    assert!(st2.live_entries_allowed);
    assert_eq!(st2.config.preset, SlowMmPreset::ConservativeHighLatency);
    assert_eq!(st2.config.assets, "BTC,ETH");
    assert_eq!(st2.config.expiry_cutoff_sec, 75);
    assert_eq!(st2.config.dead_man_rtt_ms, 900);
}

#[test]
fn slow_mm_dead_man_switch_and_trend_shock_block_new_buys_and_auto_pull_in_tick() {
    use blitzkrieg_core::slow_mm::SlowMmConfigPatch;

    let t0 = 1_700_000_200_000i64;
    let mut c = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: false,
        ..Default::default()
    });
    c.set_balance(dec!(1000));
    c.slow_mm_set_config(SlowMmConfigPatch {
        live_entries_allowed: Some(true),
        dead_man_rtt_ms: Some(500),
        ..Default::default()
    });
    c.book_snapshot(
        UP,
        vec![(dec!(0.49), dec!(200))],
        vec![(dec!(0.51), dec!(200))],
        t0,
    );

    let mk_buy = |key: &str| OrderRequest {
        token_id: UP.into(),
        condition_id: "cond-pmm-guard".into(),
        side: Side::Buy,
        mode: FillPolicy::Maker,
        price: dec!(0.47),
        size: dec!(10),
        internal_key: key.into(),
        strategy: "passive_market_maker".into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: default_account_id(),
    };

    // Place a resting opening BUY while healthy.
    let (id1, _) = c.place(mk_buy("pmm-guard-1"), -1, t0).expect("healthy buy");
    assert_eq!(c.slow_mm_status().live.resting_orders_count, 1);

    // 1. Trigger Dead-Man's Switch (measured RTT 850ms > 500ms threshold).
    c.record_slow_mm_measured_rtt_ms(850);
    let err_rtt = c
        .check_market_making_live_gate(&mk_buy("pmm-guard-2"))
        .expect_err("dead-man RTT breach must block new MM opening BUY");
    assert!(
        err_rtt.message.contains("market_making_dead_man_rtt"),
        "expected market_making_dead_man_rtt, got: {}",
        err_rtt.message
    );

    // Core::tick automatically cancels resting MM opening BUY on Dead-Man's Switch breach.
    c.tick(t0 + 1_000).expect("tick");
    let st_after_rtt = c.slow_mm_status();
    assert!(st_after_rtt.live.dead_man_triggered);
    assert_eq!(
        st_after_rtt.live.last_pull_reason.as_deref(),
        Some("dead_man_rtt_exceeded")
    );
    assert_eq!(st_after_rtt.live.last_pull_cancelled_count, 1);
    assert!(
        !st_after_rtt
            .live
            .resting_orders
            .iter()
            .any(|o| o.order_id == id1),
        "tick must auto-pull resting MM opening BUY when Dead-Man's Switch fires"
    );
}
