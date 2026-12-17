//! Acceptance checks for pair strategy low-price forced hedge (< 0.20)
//! and minimum leg price floor (>= 0.40) on the live pair_mid_5m_maker package.

use std::path::PathBuf;

use blitzkrieg_core::model::{CryptoMarket, OrderbookSnapshot};
use blitzkrieg_core::strategies::{EngineStrategy, HeldPosition, StrategyCtx};
use blitzkrieg_core::strategy_engine::lua_loader::{LuaEngineAdapter, load_lua_package};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const NOW: i64 = 1_700_000_000_000;
const ROUND_SEC: i64 = 300;
const UP: &str = "btc_up_tok";
const DOWN: &str = "btc_down_tok";

fn package_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../user_layer/strategies_lua/pair_mid_5m_maker")
}

fn adapter() -> LuaEngineAdapter {
    let loaded = load_lua_package(&package_dir()).expect("pair_mid_5m_maker must load");
    LuaEngineAdapter::new(loaded.strategy, loaded.tunables)
}

fn market() -> CryptoMarket {
    CryptoMarket {
        asset: "BTC".into(),
        condition_id: "cond_btc_5m".into(),
        question_id: "q_btc_5m".into(),
        up_token_id: UP.into(),
        down_token_id: DOWN.into(),
        up_price: dec!(0.50),
        down_price: dec!(0.50),
        expires_at_ms: NOW + 200_000,
        round_slot: NOW / (ROUND_SEC * 1000),
        round_duration_sec: ROUND_SEC,
        archive_verdict: false,
        venue: String::new(),
        neg_risk: false,
        question: "BTC 5m up or down".into(),
    }
}

fn token_book(token: &str, bid: Decimal, ask: Decimal, ts: i64) -> OrderbookSnapshot {
    OrderbookSnapshot::from_levels(
        token.to_string(),
        vec![(bid, dec!(600))],
        vec![(ask, dec!(600))],
        ts,
    )
}

fn held_up(entry: &str, shares: &str) -> Vec<HeldPosition> {
    vec![HeldPosition {
        strategy: "pair_mid_5m_maker".into(),
        account_id: blitzkrieg_core::model::default_account_id().to_string(),
        condition_id: "cond_btc_5m".into(),
        token_id: UP.into(),
        direction: "up".into(),
        shares: shares.into(),
        entry_price: entry.into(),
        round_slot: NOW / (ROUND_SEC * 1000),
    }]
}

#[test]
fn low_price_single_leg_triggers_force_hedge_outside_final_window() {
    let mut a = adapter();
    let markets = vec![market()];
    let up_book = token_book(UP, dec!(0.19), dec!(0.20), NOW);
    let down_book = token_book(DOWN, dec!(0.80), dec!(0.82), NOW);
    let fresh = move |t: &str| match t {
        UP => Some(up_book.clone()),
        DOWN => Some(down_book.clone()),
        _ => None,
    };
    let held = held_up("0.45", "10.00");
    // 200s remaining is well outside the final 90s force_hedge_sec window.
    let ctx = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 200, NOW, &fresh)
        .with_positions(&held);
    let cands = a.find_candidates(&ctx);
    assert_eq!(
        cands.len(),
        1,
        "expected forced hedge on DOWN leg: {cands:?}"
    );
    assert_eq!(cands[0].token_id, DOWN);
    // Best ask 0.82 + default taker_slippage_buffer 0.03 = 0.85.
    assert_eq!(cands[0].price, dec!(0.85));
    assert!(
        cands[0].reason.starts_with("gap-fill-taker"),
        "expected gap-fill-taker reason, got: {}",
        cands[0].reason
    );
}

#[test]
fn single_leg_above_threshold_does_not_force_hedge_outside_final_window() {
    let mut a = adapter();
    let markets = vec![market()];
    // Reproduces normal 5m spread right after fill: UP filled @ 0.54, DOWN bid=0.49 ask=0.51
    // (pair_ask = 1.05 < 1.20 panic_taker_pair_cost, held leg > 0.20).
    // Must NOT panic-taker, and passive Maker gap-fill MUST clamp at floor2(0.975 - 0.54) = 0.43
    // rather than chasing to 0.49 (which would lock in a > 1.00 losing pair).
    let up_book = token_book(UP, dec!(0.49), dec!(0.50), NOW);
    let down_book = token_book(DOWN, dec!(0.49), dec!(0.51), NOW);
    let fresh = move |t: &str| match t {
        UP => Some(up_book.clone()),
        DOWN => Some(down_book.clone()),
        _ => None,
    };
    let held = held_up("0.54", "10.00");
    let ctx = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 280, NOW, &fresh)
        .with_positions(&held);
    let cands = a.find_candidates(&ctx);
    assert_eq!(
        cands.len(),
        1,
        "expected passive profitable gap-fill on normal 1.05 spread: {cands:?}"
    );
    assert_eq!(cands[0].token_id, DOWN);
    assert_eq!(
        cands[0].price,
        dec!(0.43),
        "passive Maker gap-fill must clamp at max_pair_cost - held_entry (0.975 - 0.54 -> 0.43)"
    );
    assert!(
        cands[0].reason.starts_with("gap-fill") && !cands[0].reason.starts_with("gap-fill-taker"),
        "must stay passive gap-fill on normal 1.05 spread (< 1.20): {cands:?}"
    );
}

#[test]
fn panic_pair_cost_disabled_by_default_and_triggers_when_configured() {
    let markets = vec![market()];
    let up_book = token_book(UP, dec!(0.32), dec!(0.33), NOW);
    let down_book = token_book(DOWN, dec!(0.65), dec!(0.67), NOW);
    let fresh = move |t: &str| match t {
        UP => Some(up_book.clone()),
        DOWN => Some(down_book.clone()),
        _ => None,
    };
    let held = held_up("0.54", "10.00");
    let ctx = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 200, NOW, &fresh)
        .with_positions(&held);

    // Default panic_taker_pair_cost = 0.000 (disabled): 0.54 + 0.67 = 1.21 with UP @ 0.32 (> 0.20)
    // must NOT trigger gap-fill-taker, staying passive Maker capped at 0.43.
    let mut default_adapter = adapter();
    let default_cands = default_adapter.find_candidates(&ctx);
    assert_eq!(default_cands.len(), 1);
    assert_eq!(default_cands[0].token_id, DOWN);
    assert_eq!(default_cands[0].price, dec!(0.43));
    assert!(
        default_cands[0].reason.starts_with("gap-fill")
            && !default_cands[0].reason.starts_with("gap-fill-taker"),
        "default panic_taker_pair_cost=0 must not trigger taker stop-loss: {default_cands:?}"
    );

    // When user enables panic_taker_pair_cost = 1.200 (e.g. via HedgePage UI):
    // 0.54 + 0.67 = 1.21 >= 1.200 triggers immediate gap-fill-taker with +0.03 buffer (0.70).
    let loaded = load_lua_package(&package_dir()).expect("pair_mid_5m_maker must load");
    let mut tunables = loaded.tunables;
    tunables.insert("panic_taker_pair_cost".into(), "1.200".into());
    let mut configured = LuaEngineAdapter::new(loaded.strategy, tunables);
    let cands = configured.find_candidates(&ctx);
    assert_eq!(cands.len(), 1, "expected panic taker rescue: {cands:?}");
    assert_eq!(cands[0].token_id, DOWN);
    assert_eq!(cands[0].price, dec!(0.70));
    assert!(
        cands[0].reason.starts_with("gap-fill-taker"),
        "expected gap-fill-taker on configured panic pair cost >= 1.20, got: {}",
        cands[0].reason
    );
}

#[test]
fn fresh_pair_entry_skips_leg_priced_below_0_40() {
    let mut a = adapter();
    let markets = vec![market()];

    // Case 1: UP ask 0.39 < 0.40 -> must skip fresh entry.
    let up_cheap = token_book(UP, dec!(0.38), dec!(0.39), NOW);
    let down_exp = token_book(DOWN, dec!(0.57), dec!(0.58), NOW);
    let fresh_cheap = move |t: &str| match t {
        UP => Some(up_cheap.clone()),
        DOWN => Some(down_exp.clone()),
        _ => None,
    };
    let ctx_cheap = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 250, NOW, &fresh_cheap);
    let cands_cheap = a.find_candidates(&ctx_cheap);
    assert!(
        cands_cheap.is_empty(),
        "must not buy legs priced below 0.40: {cands_cheap:?}"
    );

    // Case 2: Both legs >= 0.40 and sum <= max_pair_cost (0.975) -> emits both legs.
    let up_ok = token_book(UP, dec!(0.44), dec!(0.45), NOW + 1_000);
    let down_ok = token_book(DOWN, dec!(0.44), dec!(0.45), NOW + 1_000);
    let fresh_ok = move |t: &str| match t {
        UP => Some(up_ok.clone()),
        DOWN => Some(down_ok.clone()),
        _ => None,
    };
    let ctx_ok = StrategyCtx::new(
        &markets,
        NOW / (ROUND_SEC * 1000),
        249,
        NOW + 1_000,
        &fresh_ok,
    );
    let cands_ok = a.find_candidates(&ctx_ok);
    assert_eq!(
        cands_ok.len(),
        2,
        "balanced pair with both legs >= 0.40 must emit both legs: {cands_ok:?}"
    );
}

fn mid_package_dir() -> PathBuf {
    package_dir()
}

fn mid_adapter() -> LuaEngineAdapter {
    let loaded = load_lua_package(&mid_package_dir()).expect("pair_mid_5m_maker must load");
    LuaEngineAdapter::new(loaded.strategy, loaded.tunables)
        .declare(loaded.holds_to_settlement, loaded.gate_exemptions)
        .declare_atomic_batch(loaded.atomic_batch)
        .declare_trailing_exit(loaded.trailing_exit)
        .declare_entry_maker(loaded.entry_maker)
}

fn enable_hedge_cockpit(core: &mut blitzkrieg_core::service::Core) {
    let mut hcfg = core.hedge_config().clone();
    hcfg.enabled = true;
    for p in &mut hcfg.profiles {
        p.enabled = true;
    }
    core.set_hedge_config(hcfg)
        .expect("enable hedge cockpit for test");
}

#[test]
fn end_to_end_low_price_force_hedge_after_cancelled_opposite_leg_with_sqlite_intent_ledger() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::{Mode, OrderStatus};
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("bk-pair-hedge-e2e-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");

    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(10000),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["ETH".into()],
        db_path: Some(dir.join("store.sqlite")),
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(10000));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.set_event_sink(tx);

    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_666i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 70_000; // 250s left in 300s round
    let eth_up = "eth_up_tok";
    let eth_down = "eth_down_tok";

    let eth_market = CryptoMarket {
        asset: "ETH".into(),
        condition_id: "cond_eth_5m".into(),
        question_id: "q_eth_5m".into(),
        up_token_id: eth_up.into(),
        down_token_id: eth_down.into(),
        up_price: dec!(0.47),
        down_price: dec!(0.46),
        expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
        round_slot: slot,
        round_duration_sec: ROUND_SEC,
        archive_verdict: false,
        venue: "polymarket".into(),
        neg_risk: false,
        question: "ETH 5m up or down".into(),
    };

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![eth_market],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.46), dec!(50))],
            asks: vec![(dec!(0.47), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.45), dec!(50))],
            asks: vec![(dec!(0.46), dec!(50))],
            now_ms: t0,
        },
        t0,
    );

    // Initial pair entry places both maker legs (UP @ 0.46, DOWN @ 0.45),
    // recording both in SQLite intent_ledger.
    let placed = core.engine_evaluate(t0);
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(format!("{ev:?}"));
    }
    assert_eq!(
        placed, 2,
        "expected both UP and DOWN maker entries, events={events:?}"
    );

    let down_order_id = core
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.token_id == eth_down)
        .expect("resting DOWN order")
        .order_id
        .clone();

    // UP fills 50 shares @ 0.46 when UP ask drops to 0.45; DOWN is cancelled
    // (leaving 0 live orders, matching screenshot state).
    let t1 = t0 + 5_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.44), dec!(200))],
            asks: vec![(dec!(0.45), dec!(200))],
            now_ms: t1,
        },
        t1,
    );
    core.cancel(&down_order_id, t1).expect("cancel DOWN maker");
    assert_eq!(
        core.ome().get(&down_order_id).unwrap().status,
        OrderStatus::Cancelled
    );
    assert!(core.ome().live_orders().is_empty());
    assert_eq!(core.positions().open_positions().len(), 1);
    assert_eq!(core.positions().open_positions()[0].shares, dec!(50));

    // UP collapses to 0.010 (< 0.20) outside the final 90s window (150s left),
    // and UP book even stops updating (becomes stale 30s later), while DOWN is fresh @ 0.99.
    let t_up_drop = t1 + 10_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.01), dec!(500))],
            asks: vec![(dec!(0.02), dec!(500))],
            now_ms: t_up_drop,
        },
        t_up_drop,
    );

    let t2 = slot_start_ms + 150_000; // 150s left (> 90s), UP book is now stale
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.98), dec!(500))],
            asks: vec![(dec!(0.99), dec!(500))],
            now_ms: t2,
        },
        t2,
    );

    // Evaluation must trigger gap-fill-taker on DOWN, supersede the dead
    // DOWN intent in SQLite intent_ledger, and fill all 50 shares.
    let rescue_placed = core.engine_evaluate(t2);
    assert!(
        rescue_placed >= 1,
        "expected gap-fill-taker rescue order to place, got {rescue_placed}"
    );
    let down_pos = core
        .positions()
        .open_positions()
        .iter()
        .find(|p| p.token_id == eth_down)
        .expect("DOWN rescue position must be filled");
    assert_eq!(
        down_pos.shares,
        dec!(50),
        "all 50 shares must be hedged without early-entry or payoff shrink"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn end_to_end_partial_fill_opposite_leg_completes_remaining_shares() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::Mode;
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bk-pair-partial-hedge-e2e-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");

    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(10000),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["ETH".into()],
        db_path: Some(dir.join("store.sqlite")),
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(10000));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.set_event_sink(tx);

    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_667i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 70_000;
    let eth_up = "eth_up_partial";
    let eth_down = "eth_down_partial";

    let eth_market = CryptoMarket {
        asset: "ETH".into(),
        condition_id: "cond_eth_partial_5m".into(),
        question_id: "q_eth_partial_5m".into(),
        up_token_id: eth_up.into(),
        down_token_id: eth_down.into(),
        up_price: dec!(0.47),
        down_price: dec!(0.46),
        expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
        round_slot: slot,
        round_duration_sec: ROUND_SEC,
        archive_verdict: false,
        venue: "polymarket".into(),
        neg_risk: false,
        question: "ETH 5m partial up or down".into(),
    };

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![eth_market],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.46), dec!(50))],
            asks: vec![(dec!(0.47), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.45), dec!(50))],
            asks: vec![(dec!(0.46), dec!(50))],
            now_ms: t0,
        },
        t0,
    );

    assert_eq!(core.engine_evaluate(t0), 2);
    let down_order_id = core
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.token_id == eth_down)
        .expect("resting DOWN order")
        .order_id
        .clone();

    // UP fills 50; DOWN partially fills only 10 shares, then cancels.
    let t1 = t0 + 5_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.44), dec!(200))],
            asks: vec![(dec!(0.45), dec!(200))],
            now_ms: t1,
        },
        t1,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.43), dec!(10))],
            asks: vec![(dec!(0.44), dec!(10))],
            now_ms: t1,
        },
        t1,
    );
    core.cancel(&down_order_id, t1).expect("cancel remainder");

    // UP drops to 0.010, DOWN ask is 0.99 with deep liquidity.
    let t2 = slot_start_ms + 160_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.01), dec!(500))],
            asks: vec![(dec!(0.02), dec!(500))],
            now_ms: t2,
        },
        t2,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.98), dec!(500))],
            asks: vec![(dec!(0.99), dec!(500))],
            now_ms: t2,
        },
        t2,
    );

    while rx.try_recv().is_ok() {}
    let rescue_placed = core.engine_evaluate(t2);
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(format!("{ev:?}"));
    }
    assert!(
        rescue_placed >= 1,
        "expected remainder gap-fill-taker, positions={:?}, live_orders={:?}, events={events:?}",
        core.positions().open_positions(),
        core.ome().live_orders()
    );
    let down_total: Decimal = core
        .positions()
        .open_positions()
        .iter()
        .filter(|p| p.token_id == eth_down)
        .map(|p| p.shares)
        .sum();
    assert_eq!(
        down_total,
        dec!(50),
        "partial fill (10) + rescue (40) must equal 50"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_leg_at_exact_0_20_triggers_immediate_taker_force_hedge() {
    let mut a = adapter();
    let markets = vec![market()];
    let up_book = token_book(UP, dec!(0.20), dec!(0.21), NOW);
    let down_book = token_book(DOWN, dec!(0.79), dec!(0.81), NOW);
    let fresh = move |t: &str| match t {
        UP => Some(up_book.clone()),
        DOWN => Some(down_book.clone()),
        _ => None,
    };
    let held = held_up("0.45", "10.00");
    let ctx = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 200, NOW, &fresh)
        .with_positions(&held);
    let cands = a.find_candidates(&ctx);
    assert_eq!(cands.len(), 1, "expected forced hedge at 0.20: {cands:?}");
    assert_eq!(cands[0].token_id, DOWN);
    // Best ask 0.81 + default taker_slippage_buffer 0.03 = 0.84.
    assert_eq!(cands[0].price, dec!(0.84));
    assert!(
        cands[0].reason.starts_with("gap-fill-taker"),
        "exact 0.20 threshold must trigger gap-fill-taker immediately, got: {}",
        cands[0].reason
    );
}

#[test]
fn end_to_end_low_price_immediately_cancels_resting_maker_and_fills_taker() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::{FillPolicy, Mode, OrderStatus};
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bk-pair-immediate-taker-e2e-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");

    // Tight cash budget ($75): UP fills 50 @ 0.46 ($23.00), DOWN rests 50 @ 0.45 ($22.50).
    // Free cash while DOWN maker is resting = $29.50, which is LESS than DOWN taker cost
    // ($40.50 @ 0.81). The kernel MUST cancel the resting DOWN maker BEFORE arbitration's
    // Ledger::reserve check so the freed $22.50 allows immediate Taker execution ($52.00 free).
    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(75),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["ETH".into()],
        db_path: Some(dir.join("store.sqlite")),
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(75));
    core.set_risk_bulkhead(blitzkrieg_core::risk::bulkhead::BulkheadConfig {
        enabled: false,
        ..Default::default()
    })
    .expect("disable bulkhead for $75 ledger-reserve fixture");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.set_event_sink(tx);

    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_668i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 70_000;
    let eth_up = "eth_up_immediate_taker";
    let eth_down = "eth_down_immediate_taker";

    let eth_market = CryptoMarket {
        asset: "ETH".into(),
        condition_id: "cond_eth_imm_5m".into(),
        question_id: "q_eth_imm_5m".into(),
        up_token_id: eth_up.into(),
        down_token_id: eth_down.into(),
        up_price: dec!(0.47),
        down_price: dec!(0.46),
        expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
        round_slot: slot,
        round_duration_sec: ROUND_SEC,
        archive_verdict: false,
        venue: "polymarket".into(),
        neg_risk: false,
        question: "ETH 5m immediate taker up or down".into(),
    };

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![eth_market],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.46), dec!(50))],
            asks: vec![(dec!(0.47), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.45), dec!(50))],
            asks: vec![(dec!(0.46), dec!(50))],
            now_ms: t0,
        },
        t0,
    );

    assert_eq!(core.engine_evaluate(t0), 2);
    let resting_down_id = core
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.token_id == eth_down)
        .expect("resting DOWN maker")
        .order_id
        .clone();

    // UP fills 50 @ 0.46; DOWN Maker remains LIVE and resting on the book!
    let t1 = t0 + 5_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.44), dec!(200))],
            asks: vec![(dec!(0.45), dec!(200))],
            now_ms: t1,
        },
        t1,
    );
    assert_eq!(
        core.ome().get(&resting_down_id).unwrap().status,
        OrderStatus::Live,
        "DOWN maker must still be resting before 0.20 trigger"
    );

    // UP hits 0.20 (<= 0.20) outside final 90s; DOWN ask jumps to 0.81.
    let t2 = slot_start_ms + 130_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.20), dec!(500))],
            asks: vec![(dec!(0.21), dec!(500))],
            now_ms: t2,
        },
        t2,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.79), dec!(500))],
            asks: vec![(dec!(0.81), dec!(500))],
            now_ms: t2,
        },
        t2,
    );

    while rx.try_recv().is_ok() {}
    let rescue_placed = core.engine_evaluate(t2);
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(format!("{ev:?}"));
    }

    assert!(
        rescue_placed >= 1,
        "expected immediate taker stop-loss hedge, events={events:?}"
    );
    assert_eq!(
        core.ome().get(&resting_down_id).unwrap().status,
        OrderStatus::Cancelled,
        "resting DOWN maker must be cancelled immediately"
    );
    let taker_order = core
        .ome()
        .all()
        .into_iter()
        .find(|o| o.token_id == eth_down && o.order_id != resting_down_id)
        .expect("new DOWN taker order must exist");
    assert_eq!(taker_order.mode, FillPolicy::Taker);
    assert_eq!(taker_order.maker_timeout_ms, 0);
    assert_eq!(taker_order.status, OrderStatus::Filled);

    let down_pos = core
        .positions()
        .open_positions()
        .iter()
        .find(|p| p.token_id == eth_down)
        .expect("DOWN rescue position must be filled immediately");
    assert_eq!(down_pos.shares, dec!(50));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fresh_pair_entry_honors_max_pair_cost_in_early_round_without_090_starvation() {
    let mut a = adapter();
    let markets = vec![market()];
    // 280s left (< 20% elapsed in a 300s round): previously time_decay_ceiling
    // capped fresh_pair_cap at 0.90, starving realistic 0.96 Polymarket pairs.
    let up_book = token_book(UP, dec!(0.48), dec!(0.49), NOW);
    let down_book = token_book(DOWN, dec!(0.48), dec!(0.49), NOW);
    let fresh = move |t: &str| match t {
        UP => Some(up_book.clone()),
        DOWN => Some(down_book.clone()),
        _ => None,
    };
    let ctx = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 280, NOW, &fresh);
    let cands = a.find_candidates(&ctx);
    assert_eq!(
        cands.len(),
        2,
        "early-round 0.96 maker pair (<= 0.975 max_pair_cost) must emit both legs: {cands:?}"
    );
}

#[test]
fn end_to_end_hedge_max_order_notional_shrinks_both_legs_symmetrically_instead_of_rejecting() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::Mode;
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bk-pair-notional-cap-e2e-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");

    // $1000 equity * 10% size_pct = $100 pair budget, while default HedgeConfig
    // caps each leg at $25 (RiskGate max_order_notional is $1000).
    // Both legs must shrink symmetrically to floor(25 / 0.49) = 51 shares
    // instead of hitting place_gated hard-rejects.
    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(1000),
        size_pct: dec!(10),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["BTC".into()],
        db_path: Some(dir.join("store.sqlite")),
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(1000));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.set_event_sink(tx);

    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_669i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 20_000; // 280s left in 300s round
    let btc_up = "btc_up_cap";
    let btc_down = "btc_down_cap";

    let btc_market = CryptoMarket {
        asset: "BTC".into(),
        condition_id: "cond_btc_cap_5m".into(),
        question_id: "q_btc_cap_5m".into(),
        up_token_id: btc_up.into(),
        down_token_id: btc_down.into(),
        up_price: dec!(0.50),
        down_price: dec!(0.48),
        expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
        round_slot: slot,
        round_duration_sec: ROUND_SEC,
        archive_verdict: false,
        venue: "polymarket".into(),
        neg_risk: false,
        question: "BTC 5m cap up or down".into(),
    };

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![btc_market],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: btc_up.into(),
            bids: vec![(dec!(0.49), dec!(500))],
            asks: vec![(dec!(0.50), dec!(500))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: btc_down.into(),
            bids: vec![(dec!(0.47), dec!(500))],
            asks: vec![(dec!(0.48), dec!(500))],
            now_ms: t0,
        },
        t0,
    );

    let placed = core.engine_evaluate(t0);
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(format!("{ev:?}"));
    }
    assert_eq!(
        placed, 2,
        "expected both maker legs shrunk symmetrically under $25 hedge cap, events={events:?}"
    );
    let live = core.ome().live_orders();
    assert_eq!(live.len(), 2, "both legs must rest live: {live:?}");
    for o in &live {
        assert_eq!(
            o.size,
            dec!(51),
            "expected floor(25 / 0.49) = 51 shares on both legs, got {o:?}"
        );
        assert!(
            o.price * o.size <= dec!(25),
            "leg notional must respect $25 hedge cap: {o:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pair_passive_quotes_at_best_bid_and_emits_in_early_round() {
    let passive_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../user_layer/strategies_lua/pair_passive_5m_maker");
    let loaded = load_lua_package(&passive_dir).expect("pair_passive_5m_maker must load");
    let mut a = LuaEngineAdapter::new(loaded.strategy, loaded.tunables)
        .declare(loaded.holds_to_settlement, loaded.gate_exemptions)
        .declare_atomic_batch(loaded.atomic_batch)
        .declare_trailing_exit(loaded.trailing_exit)
        .declare_entry_maker(loaded.entry_maker);

    let markets = vec![market()];
    // 2c-spread book where ask sum = 1.01, mid sum = 0.99, but best_bid sum = 0.97 <= 0.975.
    let up_book = token_book(UP, dec!(0.49), dec!(0.51), NOW);
    let down_book = token_book(DOWN, dec!(0.48), dec!(0.50), NOW);
    let fresh = move |t: &str| match t {
        UP => Some(up_book.clone()),
        DOWN => Some(down_book.clone()),
        _ => None,
    };
    // Early round (280s left): must NOT be starved by the removed 0.90 decay cap.
    let ctx = StrategyCtx::new(&markets, NOW / (ROUND_SEC * 1000), 280, NOW, &fresh);
    let cands = a.find_candidates(&ctx);
    assert_eq!(
        cands.len(),
        2,
        "pair_passive_5m_maker must emit both legs at best_bid in early round: {cands:?}"
    );
    let up_px = cands.iter().find(|c| c.token_id == UP).unwrap().price;
    let down_px = cands.iter().find(|c| c.token_id == DOWN).unwrap().price;
    assert_eq!(up_px, dec!(0.49));
    assert_eq!(down_px, dec!(0.48));
}

#[test]
fn end_to_end_crisis_taker_rescue_bypasses_per_order_cap_and_missing_crash_book() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::{FillPolicy, Mode, OrderStatus};
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bk-pair-crisis-exempt-e2e-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");

    // Tight per-order cap ($25): fresh entry of 27 shares @ 0.46+0.45 = $24.57 fits,
    // but crisis taker rescue of 27 shares @ 0.97 (0.94 ask + 0.03 buffer) = $26.19 > $25.
    // Because gap-fill-taker is exposure-reducing, it MUST bypass per_order_cap
    // (neither clamped nor rejected) and fill all 27 shares even when the crashing
    // UP book is stale/missing (triggered via 1 - opposite_ask = 0.06 <= 0.20).
    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(10000),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["ETH".into()],
        db_path: Some(dir.join("store.sqlite")),
        risk: RiskConfig {
            max_order_notional: dec!(25),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(10000));
    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_670i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 70_000;
    let eth_up = "eth_up_crisis";
    let eth_down = "eth_down_crisis";

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![CryptoMarket {
                asset: "ETH".into(),
                condition_id: "cond_eth_crisis_5m".into(),
                question_id: "q_eth_crisis_5m".into(),
                up_token_id: eth_up.into(),
                down_token_id: eth_down.into(),
                up_price: dec!(0.47),
                down_price: dec!(0.46),
                expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
                round_slot: slot,
                round_duration_sec: ROUND_SEC,
                archive_verdict: false,
                venue: "polymarket".into(),
                neg_risk: false,
                question: "ETH 5m crisis up or down".into(),
            }],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.46), dec!(50))],
            asks: vec![(dec!(0.47), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.45), dec!(50))],
            asks: vec![(dec!(0.46), dec!(50))],
            now_ms: t0,
        },
        t0,
    );

    assert_eq!(core.engine_evaluate(t0), 2);

    // UP fills 50 @ 0.46; DOWN remains resting.
    let t1 = t0 + 5_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.44), dec!(200))],
            asks: vec![(dec!(0.45), dec!(200))],
            now_ms: t1,
        },
        t1,
    );
    assert_eq!(core.positions().open_positions().len(), 1);
    let initial_shares = core.positions().open_positions()[0].shares;
    assert!(
        initial_shares >= dec!(26),
        "expected initial leg >= 26 shares, got {initial_shares}"
    );
    assert!(
        initial_shares * dec!(0.97) > dec!(25),
        "rescue notional must exceed $25 per_order_cap"
    );

    // 60s later (165s left, outside final 90s): UP book is completely stale (never updated),
    // while DOWN ask jumps to 0.94 (1 - 0.94 = 0.06 <= 0.20) with rescue notional > $25 cap.
    let t2 = t1 + 60_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.92), dec!(500))],
            asks: vec![(dec!(0.94), dec!(500))],
            now_ms: t2,
        },
        t2,
    );

    let rescue_placed = core.engine_evaluate(t2);
    assert!(rescue_placed >= 1, "expected crisis taker rescue to place");

    let down_pos = core
        .positions()
        .open_positions()
        .iter()
        .find(|p| p.token_id == eth_down)
        .expect("DOWN rescue position must fill");
    assert_eq!(
        down_pos.shares, initial_shares,
        "all {initial_shares} shares must be hedged despite rescue notional > $25 per_order_cap"
    );
    let taker_order = core
        .ome()
        .all()
        .into_iter()
        .find(|o| o.token_id == eth_down && o.mode == FillPolicy::Taker)
        .expect("DOWN taker order must exist");
    assert_eq!(
        taker_order.price,
        dec!(0.97),
        "expected 0.94 + 0.03 slippage buffer"
    );
    assert_eq!(taker_order.status, OrderStatus::Filled);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn post_merge_cancels_leftover_partial_fill_pair_opening_order() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::{Mode, OrderStatus};
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};

    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(10000),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["SOL".into()],
        order_log_path: None,
        trade_log_path: None,
        position_log_path: None,
        execution_policy_path: None,
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(10000));
    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_671i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 70_000;
    let sol_up = "sol_up_partial_merge";
    let sol_down = "sol_down_partial_merge";

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![CryptoMarket {
                asset: "SOL".into(),
                condition_id: "cond_sol_partial_merge".into(),
                question_id: "q_sol_partial_merge".into(),
                up_token_id: sol_up.into(),
                down_token_id: sol_down.into(),
                up_price: dec!(0.47),
                down_price: dec!(0.46),
                expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
                round_slot: slot,
                round_duration_sec: ROUND_SEC,
                archive_verdict: false,
                venue: "polymarket".into(),
                neg_risk: false,
                question: "SOL 5m partial merge".into(),
            }],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: sol_up.into(),
            bids: vec![(dec!(0.46), dec!(50))],
            asks: vec![(dec!(0.47), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: sol_down.into(),
            bids: vec![(dec!(0.45), dec!(50))],
            asks: vec![(dec!(0.46), dec!(50))],
            now_ms: t0,
        },
        t0,
    );

    assert_eq!(core.engine_evaluate(t0), 2);
    let up_order_id = core
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.token_id == sol_up)
        .expect("resting UP order")
        .order_id
        .clone();

    // Partial fill: 10 shares of UP fill, 40 remain resting; 10 shares of DOWN fill.
    let t1 = t0 + 1_000;
    core.engine_on_data(
        DataEvent::Book {
            token_id: sol_up.into(),
            bids: vec![(dec!(0.44), dec!(10))],
            asks: vec![(dec!(0.45), dec!(10))],
            now_ms: t1,
        },
        t1,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: sol_down.into(),
            bids: vec![(dec!(0.43), dec!(10))],
            asks: vec![(dec!(0.44), dec!(10))],
            now_ms: t1,
        },
        t1,
    );
    assert_eq!(
        core.ome().get(&up_order_id).unwrap().status,
        OrderStatus::PartiallyFilled
    );
    assert_eq!(core.positions().open_positions().len(), 2);

    // Strategy emits "merge" intent; tick() merges the 10 pairs AND must cancel
    // the leftover 40-share resting UP/DOWN opening orders immediately.
    let t2 = t1 + 500;
    core.engine_evaluate(t2);
    core.tick(t2).expect("tick processes merge");

    assert!(
        core.positions().open_positions().is_empty(),
        "10 pairs must be merged"
    );
    assert_eq!(
        core.ome().get(&up_order_id).unwrap().status,
        OrderStatus::Cancelled,
        "leftover partially-filled pair opening order must be cancelled immediately after merge"
    );
    assert!(
        core.ome().live_orders().is_empty(),
        "no stale resting pair opening orders should remain after merge: {:?}",
        core.ome().live_orders()
    );
}

#[test]
fn profitable_merge_with_over_50c_leg_does_not_trip_consecutive_loss_breaker() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::Mode;
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};

    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(10000),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        max_consecutive_losses: 2,
        breaker_cooldown_sec: 300,
        assets: vec!["BTC".into()],
        order_log_path: None,
        trade_log_path: None,
        position_log_path: None,
        execution_policy_path: None,
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(10000));
    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    // Run 3 consecutive profitable merges where UP = 0.55 (> 0.50, artificial -$2.50 leg)
    // and DOWN = 0.42 (artificial +$4.00 leg), net pair PnL = +$1.50 > 0.
    // Even with breaker_max_losses = 2, the breaker must NEVER trip.
    for i in 0..3i64 {
        let slot = 5_666_680 + i;
        let slot_start_ms = slot * ROUND_SEC * 1_000;
        let t0 = slot_start_ms + 70_000;
        let up_tok = format!("btc_up_brk_{i}");
        let down_tok = format!("btc_down_brk_{i}");
        core.engine_on_data(
            DataEvent::RoundMarkets {
                markets: vec![CryptoMarket {
                    asset: "BTC".into(),
                    condition_id: format!("cond_btc_brk_{i}"),
                    question_id: format!("q_btc_brk_{i}"),
                    up_token_id: up_tok.clone(),
                    down_token_id: down_tok.clone(),
                    up_price: dec!(0.56),
                    down_price: dec!(0.43),
                    expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
                    round_slot: slot,
                    round_duration_sec: ROUND_SEC,
                    archive_verdict: false,
                    venue: "polymarket".into(),
                    neg_risk: false,
                    question: "BTC 5m breaker test".into(),
                }],
                now_ms: t0,
            },
            t0,
        );
        core.engine_on_data(
            DataEvent::Book {
                token_id: up_tok.clone(),
                bids: vec![(dec!(0.55), dec!(100))],
                asks: vec![(dec!(0.56), dec!(100))],
                now_ms: t0,
            },
            t0,
        );
        core.engine_on_data(
            DataEvent::Book {
                token_id: down_tok.clone(),
                bids: vec![(dec!(0.42), dec!(100))],
                asks: vec![(dec!(0.43), dec!(100))],
                now_ms: t0,
            },
            t0,
        );
        let placed = core.engine_evaluate(t0);
        assert_eq!(
            placed, 2,
            "round {i}: profitable merges must never trip consecutive-loss breaker"
        );
        let t1 = t0 + 1_000;
        core.engine_on_data(
            DataEvent::Book {
                token_id: up_tok,
                bids: vec![(dec!(0.54), dec!(200))],
                asks: vec![(dec!(0.55), dec!(200))],
                now_ms: t1,
            },
            t1,
        );
        core.engine_on_data(
            DataEvent::Book {
                token_id: down_tok,
                bids: vec![(dec!(0.41), dec!(200))],
                asks: vec![(dec!(0.42), dec!(200))],
                now_ms: t1,
            },
            t1,
        );
        let t2 = t1 + 500;
        core.engine_evaluate(t2);
        core.tick(t2).expect("merge tick");
        assert!(core.positions().open_positions().is_empty());
    }
}

#[test]
fn passive_maker_gap_fill_debounces_jitter_within_2s_while_taker_rescue_replaces_immediately() {
    use blitzkrieg_core::engine::{DataEvent, Engine};
    use blitzkrieg_core::model::{FillPolicy, Mode, OrderStatus};
    use blitzkrieg_core::risk::RiskConfig;
    use blitzkrieg_core::service::{Core, CoreConfig};

    let cfg = CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(10000),
        auto_exits_enabled: false,
        engine_enabled: true,
        round_duration_sec: 300,
        min_shares: dec!(1),
        max_shares: dec!(10000),
        assets: vec!["ETH".into()],
        order_log_path: None,
        trade_log_path: None,
        position_log_path: None,
        execution_policy_path: None,
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut core = Core::new(cfg.clone());
    enable_hedge_cockpit(&mut core);
    core.set_balance(dec!(10000));
    let mut engine = Engine::new(cfg.engine_config());
    engine
        .register_user_strategy(
            Box::new(mid_adapter()),
            format!("lua:{}", mid_package_dir().display()),
        )
        .expect("register pair_mid_5m_maker");
    assert!(engine.set_strategy_enabled("pair_mid_5m_maker", true));
    core.enable_engine(engine);

    let slot = 5_666_690i64;
    let slot_start_ms = slot * ROUND_SEC * 1_000;
    let t0 = slot_start_ms + 70_000;
    let eth_up = "eth_up_debounce";
    let eth_down = "eth_down_debounce";

    core.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![CryptoMarket {
                asset: "ETH".into(),
                condition_id: "cond_eth_debounce".into(),
                question_id: "q_eth_debounce".into(),
                up_token_id: eth_up.into(),
                down_token_id: eth_down.into(),
                up_price: dec!(0.47),
                down_price: dec!(0.46),
                expires_at_ms: slot_start_ms + ROUND_SEC * 1_000,
                round_slot: slot,
                round_duration_sec: ROUND_SEC,
                archive_verdict: false,
                venue: "polymarket".into(),
                neg_risk: false,
                question: "ETH 5m debounce test".into(),
            }],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.46), dec!(50))],
            asks: vec![(dec!(0.47), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.45), dec!(50))],
            asks: vec![(dec!(0.46), dec!(50))],
            now_ms: t0,
        },
        t0,
    );
    assert_eq!(core.engine_evaluate(t0), 2);
    let initial_down_id = core
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.token_id == eth_down)
        .expect("resting DOWN maker")
        .order_id
        .clone();

    // UP fills @ 0.46; DOWN remains resting @ 0.45.
    let t1 = t0 + 300;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.44), dec!(200))],
            asks: vec![(dec!(0.45), dec!(200))],
            now_ms: t1,
        },
        t1,
    );
    // 500ms after initial submit (< 2000ms debounce): DOWN book jitters up by 1 tick
    // (bid 0.46 / ask 0.47). Passive Maker gap-fill MUST debounce and keep the resting order.
    let t_jitter = t0 + 500;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.46), dec!(200))],
            asks: vec![(dec!(0.47), dec!(200))],
            now_ms: t_jitter,
        },
        t_jitter,
    );
    core.engine_evaluate(t_jitter);
    assert_eq!(
        core.ome().get(&initial_down_id).unwrap().status,
        OrderStatus::Live,
        "passive Maker gap-fill must not cancel/replace within 2s debounce window"
    );

    // 800ms after initial submit (still < 2000ms debounce): UP crashes to 0.19 (<= 0.20),
    // triggering crisis gap-fill-taker. Taker rescue MUST bypass debounce and fill immediately!
    let t_crisis = t0 + 800;
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_up.into(),
            bids: vec![(dec!(0.19), dec!(500))],
            asks: vec![(dec!(0.20), dec!(500))],
            now_ms: t_crisis,
        },
        t_crisis,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: eth_down.into(),
            bids: vec![(dec!(0.80), dec!(500))],
            asks: vec![(dec!(0.81), dec!(500))],
            now_ms: t_crisis,
        },
        t_crisis,
    );
    core.engine_evaluate(t_crisis);
    assert_eq!(
        core.ome().get(&initial_down_id).unwrap().status,
        OrderStatus::Cancelled,
        "crisis Taker rescue must bypass 2s debounce and cancel resting Maker immediately"
    );
    assert!(
        core.ome().all().into_iter().any(|o| o.token_id == eth_down
            && o.mode == FillPolicy::Taker
            && o.status == OrderStatus::Filled),
        "crisis Taker rescue must fill immediately"
    );
}
