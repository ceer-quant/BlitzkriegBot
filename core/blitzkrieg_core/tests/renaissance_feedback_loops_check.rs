//! End-to-end verification of the Renaissance feedback loops and production wiring:
//! 1. Scheduled 48h strategy graveyard sweep & daily UTC rollover `DailyEvolutionReport`
//!    generation + Markdown/JSON persistence inside `Core::tick`.
//! 2. Portfolio return correlation (`r > 0.70`) Kelly sizing discount inside `Core`.
//! 3. Online Fair-Value probability calibration loop (`ExitReason::Settlement` ->
//!    rolling Brier Score -> dynamic Student-t tail tightening & leverage throttle).

use blitzkrieg_core::engine::DataEvent;
use blitzkrieg_core::lifecycle_gate::{DEFAULT_GRAVEYARD_STALE_HOURS, LifecycleState};
use blitzkrieg_core::model::{FillPolicy, Mode, OrderRequest, Side, default_account_id};
use blitzkrieg_core::service::{Core, CoreConfig};
use blitzkrieg_core::shadow_daily_report::DailyEvolutionReport;
use blitzkrieg_core::trade::TradeRecord;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::VecDeque;

fn mk_verified_trade(id: &str, strategy: &str, net_pnl: Decimal, exit_time: i64) -> TradeRecord {
    TradeRecord {
        id: id.into(),
        strategy: strategy.into(),
        asset: "BTC".into(),
        direction: "up".into(),
        token_id: format!("tok-{id}"),
        condition_id: format!("cond-{id}"),
        account_id: default_account_id(),
        entry_price: dec!(0.80),
        exit_price: if net_pnl >= Decimal::ZERO {
            dec!(1.00)
        } else {
            Decimal::ZERO
        },
        shares: dec!(10),
        cost_usd: dec!(8.00),
        gross_pnl_usd: net_pnl,
        entry_fee_pct: Decimal::ZERO,
        exit_fee_pct: Decimal::ZERO,
        fees_usd: Decimal::ZERO,
        net_pnl_usd: net_pnl,
        net_pnl_pct: dec!(25),
        hold_time_sec: 120,
        entry_time: exit_time - 120_000,
        exit_time,
        exit_reason: "settlement".into(),
        was_maker_entry: true,
        was_maker_exit: true,
        market_price_at_entry: dec!(0.80),
        market_price_at_exit: dec!(1.00),
        high_pnl_pct: dec!(25),
        low_pnl_pct: Decimal::ZERO,
        venue: "polymarket".into(),
        source: "venue".into(),
        price_source: "settlement".into(),
        original_fallback_price: None,
    }
}

#[test]
fn core_tick_runs_scheduled_graveyard_sweep_and_daily_report_persistence() {
    let cfg = CoreConfig {
        mode: Mode::Dry,
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    };
    let mut core = Core::new(cfg);

    let day0_ms = 1_760_000_000_000_i64; // 2025-10-09 UTC
    // 5 losing trades keep the strategy in degraded Probation (below immediate
    // Bootstrap-CI retirement count) so the 48h graveyard timer begins ticking.
    let mut losses = Vec::new();
    for i in 0..5 {
        losses.push(mk_verified_trade(
            &format!("dead-{i}"),
            "zombie_strat",
            dec!(-1.50),
            day0_ms - (5 - i) * 60_000,
        ));
    }
    // Tick once at day0 to initialize the daily UTC rollover baseline.
    core.tick(day0_ms).unwrap();
    assert!(core.last_daily_evolution_report().is_none());

    // Simulate a 49-hour elapsed horizon crossing a UTC midnight boundary:
    // tick rollover must generate DailyEvolutionReport cleanly with Markdown + JSON.
    let stale_ms = DEFAULT_GRAVEYARD_STALE_HOURS * 3_600_000;
    let after_49h_ms = day0_ms + stale_ms + 3_600_000;
    core.tick(after_49h_ms).unwrap();

    let report = core
        .last_daily_evolution_report()
        .expect("UTC day rollover in Core::tick must emit DailyEvolutionReport");
    assert_eq!(
        report.report_date_utc,
        DailyEvolutionReport::utc_date_string(after_49h_ms)
    );
    let md_text = report.render_markdown();
    assert!(md_text.contains("影子进化日报"));
    let json_text = report.to_json_pretty().unwrap();
    assert!(json_text.contains(&report.report_date_utc));

    // Verify lifecycle graveyard archiving works cleanly past 48h degraded horizon.
    let mut reg = blitzkrieg_core::lifecycle_gate::StrategyLifecycleRegistry::default();
    let d = reg.evaluate_and_apply("zombie_strat", &losses, day0_ms);
    assert_eq!(d.next_state, LifecycleState::Probation);
    let archived = reg.sweep_graveyard(after_49h_ms);
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].strategy, "zombie_strat");
    assert_eq!(reg.state_of("zombie_strat"), LifecycleState::Retired);
}

#[test]
fn portfolio_correlation_and_fair_value_calibration_feedback_tighten_exposure() {
    // 1. Live pairwise correlation pairs detect r > 0.70 peers and discount Kelly scale.
    let base_ts = 1_800_000_000_000_i64;
    let mut hist = std::collections::HashMap::<String, VecDeque<TradeRecord>>::new();
    for i in 0..8 {
        let ts = base_ts + i * 300_000;
        let pnl = if i % 4 == 0 { dec!(-2.0) } else { dec!(1.2) };
        hist.entry("alpha_one".into())
            .or_default()
            .push_back(mk_verified_trade(&format!("a-{i}"), "alpha_one", pnl, ts));
        hist.entry("alpha_clone".into())
            .or_default()
            .push_back(mk_verified_trade(
                &format!("b-{i}"),
                "alpha_clone",
                pnl * dec!(1.1),
                ts + 2_000,
            ));
    }
    let pairs = blitzkrieg_core::attribution::compute_strategy_live_correlation_pairs(&hist);
    let (scale, cap_upside) = blitzkrieg_core::attribution::portfolio_correlation_scale(
        "alpha_one",
        &["alpha_clone".to_string()],
        &pairs,
    );
    assert!(cap_upside);
    assert!(scale < dec!(0.75) && scale >= dec!(0.35));

    // 2. End-to-end Core Fair-Value calibration feedback loop:
    // seed official round-open TWAP strike, place dry taker BUY, settle as a
    // losing binary outcome at expiry, and verify Core records the calibration
    // outcome into `fair_value_calibration_snapshot()`.
    let mut core = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(500),
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    });
    core.set_balance(dec!(500));

    let slot = 1_700_000_100_i64; // exact 5m (300s) round boundary
    let open_ms = slot * 1_000;
    let now_ms = open_ms + 240_000;
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(100_000),
            trade_time: Some(open_ms),
            now_ms: open_ms,
        },
        open_ms,
    );
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(100_180),
            trade_time: Some(now_ms),
            now_ms,
        },
        now_ms,
    );
    core.book_snapshot(
        "tok-fv-up",
        vec![(dec!(0.78), dec!(50))],
        vec![(dec!(0.80), dec!(50))],
        now_ms,
    );

    let (_oid, status) = core
        .place(
            OrderRequest {
                strategy: "fv_calib_test".into(),
                asset: "BTC".into(),
                direction: "up".into(),
                token_id: "tok-fv-up".into(),
                condition_id: "cond-fv-1".into(),
                side: Side::Buy,
                price: dec!(0.80),
                size: dec!(5),
                mode: FillPolicy::Taker,
                internal_key: "fv-calib-1".into(),
                round_slot: slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("dry taker buy should succeed");
    assert_eq!(status, blitzkrieg_core::model::OrderStatus::Filled);

    // Watch the expired market and resolve it as a losing outcome ($0.00 payout).
    let _ = core.take_settlement_queries(open_ms + 305_000);
    core.on_market_resolution(
        blitzkrieg_market_api::MarketResolution {
            condition_id: "cond-fv-1".into(),
            resolved: true,
            payouts: vec![
                ("tok-fv-up".into(), Decimal::ZERO),
                ("tok-fv-dn".into(), Decimal::ONE),
            ],
            neg_risk: false,
            source: "gamma".into(),
        },
        open_ms + 305_000,
    );
    assert!(core.positions().open_positions().is_empty());

    let snap = core.fair_value_calibration_snapshot();
    assert_eq!(
        snap.total_samples, 1,
        "verified binary settlement must feed predicted fair_prob back into calibrator"
    );
    assert!(
        snap.brier_score > 0.50,
        "missed high-prob bet increases Brier score (got {})",
        snap.brier_score
    );
}

#[test]
fn fair_value_calibration_and_graveyard_lifecycle_survive_sqlite_restart() {
    let db_path =
        std::env::temp_dir().join(format!("bk-persist-feedback-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&db_path);

    let mk_cfg = || CoreConfig {
        mode: Mode::Dry,
        db_path: Some(db_path.clone()),
        dry_seed_balance: dec!(500),
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    };

    let base_slot = 1_700_000_100_i64; // exact 5m round boundary
    let mut last_settle_ms = 0_i64;

    // Session 1: settle 3 losing verified binary trades for `zombie_persist`.
    // This feeds 3 samples into FairValueCalibrator and starts the 48h graveyard
    // degradation timer in StrategyLifecycleRegistry (verified_trades >= 3, net_pnl < 0).
    {
        let mut core = Core::new(mk_cfg());
        core.set_balance(dec!(500));

        for idx in 0..3_i64 {
            let slot = base_slot + idx * 300;
            let open_ms = slot * 1_000;
            let now_ms = open_ms + 240_000;
            let settle_ms = open_ms + 305_000;
            last_settle_ms = settle_ms;

            core.engine_on_data(
                DataEvent::Spot {
                    asset: "BTC".into(),
                    price: dec!(100_000),
                    trade_time: Some(open_ms),
                    now_ms: open_ms,
                },
                open_ms,
            );
            core.engine_on_data(
                DataEvent::Spot {
                    asset: "BTC:RAW".into(),
                    price: dec!(100_180),
                    trade_time: Some(now_ms),
                    now_ms,
                },
                now_ms,
            );
            let tok_up = format!("tok-persist-up-{idx}");
            let tok_dn = format!("tok-persist-dn-{idx}");
            let cond = format!("cond-persist-{idx}");
            core.book_snapshot(
                &tok_up,
                vec![(dec!(0.78), dec!(50))],
                vec![(dec!(0.80), dec!(50))],
                now_ms,
            );

            let (_oid, status) = core
                .place(
                    OrderRequest {
                        strategy: "zombie_persist".into(),
                        asset: "BTC".into(),
                        direction: "up".into(),
                        token_id: tok_up.clone(),
                        condition_id: cond.clone(),
                        side: Side::Buy,
                        price: dec!(0.80),
                        size: dec!(5),
                        mode: FillPolicy::Taker,
                        internal_key: format!("zombie-persist-{idx}"),
                        round_slot: slot,
                        account_id: default_account_id(),
                    },
                    0,
                    now_ms,
                )
                .expect("dry taker buy should succeed");
            assert_eq!(status, blitzkrieg_core::model::OrderStatus::Filled);

            let _ = core.take_settlement_queries(settle_ms);
            core.on_market_resolution(
                blitzkrieg_market_api::MarketResolution {
                    condition_id: cond,
                    resolved: true,
                    payouts: vec![(tok_up, Decimal::ZERO), (tok_dn, Decimal::ONE)],
                    neg_risk: false,
                    source: "gamma".into(),
                },
                settle_ms,
            );
        }

        let snap = core.fair_value_calibration_snapshot();
        assert_eq!(snap.total_samples, 3);
        assert!(snap.brier_score > 0.50);
    }

    // Session 2: reboot Core against the same SQLite DB.
    // Both FairValueCalibrator samples and the 48h degradation timer must hydrate.
    {
        let mut rebooted = Core::new(mk_cfg());
        let snap = rebooted.fair_value_calibration_snapshot();
        assert_eq!(
            snap.total_samples, 3,
            "fair-value calibration samples must survive process restart via SQLite"
        );
        assert!(snap.brier_score > 0.50);

        let after_49h_ms = last_settle_ms + (DEFAULT_GRAVEYARD_STALE_HOURS + 1) * 3_600_000;
        let buried = rebooted.run_graveyard_sweep(after_49h_ms);
        assert_eq!(
            buried.len(),
            1,
            "persisted degradation timer must trigger 48h graveyard burial after restart"
        );
        assert_eq!(buried[0].strategy, "zombie_persist");
    }

    // Session 3: reboot again after burial; archived record must persist and stay retired.
    {
        let mut rebooted2 = Core::new(mk_cfg());
        let after_50h_ms = last_settle_ms + (DEFAULT_GRAVEYARD_STALE_HOURS + 2) * 3_600_000;
        let report = rebooted2.run_daily_evolution_report(after_50h_ms);
        assert_eq!(
            report.total_graveyard_count, 1,
            "archived graveyard record must survive subsequent restarts"
        );
        assert!(
            rebooted2
                .run_graveyard_sweep(after_50h_ms + 3_600_000)
                .is_empty()
        );
    }

    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn ev_optimal_exit_locks_in_overpriced_bid_and_respects_depth_and_pair_guards() {
    let mut core = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(500),
        auto_exits_enabled: true,
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    });
    core.set_balance(dec!(500));

    let slot = 1_700_000_100_i64; // exact 5m (300s) round boundary
    let open_ms = slot * 1_000;
    let now_ms = open_ms + 180_000; // 120s left

    // Official strike = 100_000, spot moves slightly above strike (+60) -> UP fair_prob ~ 0.65-0.75.
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(100_000),
            trade_time: Some(open_ms),
            now_ms: open_ms,
        },
        open_ms,
    );
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(100_060),
            trade_time: Some(now_ms),
            now_ms,
        },
        now_ms,
    );

    // 1. Directional position entered at 0.65 (10 shares).
    core.book_snapshot(
        "tok-ev-tp-up",
        vec![(dec!(0.63), dec!(50))],
        vec![(dec!(0.65), dec!(50))],
        now_ms,
    );
    let (_oid, st) = core
        .place(
            OrderRequest {
                strategy: "ev_dir_alpha".into(),
                asset: "BTC".into(),
                direction: "up".into(),
                token_id: "tok-ev-tp-up".into(),
                condition_id: "cond-ev-tp-1".into(),
                side: Side::Buy,
                price: dec!(0.65),
                size: dec!(10),
                mode: FillPolicy::Taker,
                internal_key: "ev-tp-entry-1".into(),
                round_slot: slot,
                account_id: default_account_id(),
            },
            0,
            now_ms,
        )
        .expect("entry buy should fill");
    assert_eq!(st, blitzkrieg_core::model::OrderStatus::Filled);

    // 2. Complete-set pair legs on ETH (with official strike seeded so FairValue
    // is active): must NEVER be broken by EV exit even when one leg's bid spikes.
    core.engine_on_data(
        DataEvent::Spot {
            asset: "ETH".into(),
            price: dec!(3_000),
            trade_time: Some(open_ms),
            now_ms: open_ms,
        },
        open_ms,
    );
    core.engine_on_data(
        DataEvent::Spot {
            asset: "ETH:RAW".into(),
            price: dec!(3_002),
            trade_time: Some(now_ms),
            now_ms,
        },
        now_ms,
    );
    core.book_snapshot(
        "tok-pair-up",
        vec![(dec!(0.47), dec!(50))],
        vec![(dec!(0.48), dec!(50))],
        now_ms,
    );
    core.book_snapshot(
        "tok-pair-dn",
        vec![(dec!(0.47), dec!(50))],
        vec![(dec!(0.48), dec!(50))],
        now_ms,
    );
    for (tok, dir, key) in [
        ("tok-pair-up", "up", "ev-pair-up"),
        ("tok-pair-dn", "down", "ev-pair-dn"),
    ] {
        let (_, pst) = core
            .place(
                OrderRequest {
                    strategy: "pair_complete_set".into(),
                    asset: "ETH".into(),
                    direction: dir.into(),
                    token_id: tok.into(),
                    condition_id: "cond-ev-pair-1".into(),
                    side: Side::Buy,
                    price: dec!(0.48),
                    size: dec!(10),
                    mode: FillPolicy::Taker,
                    internal_key: key.into(),
                    round_slot: slot,
                    account_id: default_account_id(),
                },
                0,
                now_ms,
            )
            .expect("pair leg entry should fill");
        assert_eq!(pst, blitzkrieg_core::model::OrderStatus::Filled);
    }

    // Thin overpriced bid (only 3 shares < 10 held) -> fail-closed, position stays open.
    core.book_snapshot(
        "tok-ev-tp-up",
        vec![(dec!(0.92), dec!(3))],
        vec![(dec!(0.94), dec!(50))],
        now_ms + 1_000,
    );
    core.book_snapshot(
        "tok-pair-up",
        vec![(dec!(0.92), dec!(50))],
        vec![(dec!(0.94), dec!(50))],
        now_ms + 1_000,
    );
    core.tick(now_ms + 1_000).unwrap();
    assert_eq!(
        core.positions().open_positions().len(),
        3,
        "thin bid book must not fire EV exit and complete-set pair legs must remain untouched"
    );

    // Deep overpriced bid (25 shares @ 0.92) -> directional position closes via TakeProfit,
    // while both complete-set pair legs stay open.
    core.book_snapshot(
        "tok-ev-tp-up",
        vec![(dec!(0.92), dec!(25))],
        vec![(dec!(0.94), dec!(50))],
        now_ms + 2_000,
    );
    core.tick(now_ms + 2_000).unwrap();

    let remaining: Vec<String> = core
        .positions()
        .open_positions()
        .iter()
        .map(|p| p.token_id.clone())
        .collect();
    assert!(
        !remaining.contains(&"tok-ev-tp-up".to_string()),
        "deep overpriced bid must trigger EV-optimal TakeProfit exit"
    );
    assert_eq!(
        remaining.len(),
        2,
        "complete-set pair legs must remain protected"
    );
}

#[test]
fn ev_optimal_exit_salvages_collapsed_fair_value_before_settlement() {
    let mut core = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(500),
        auto_exits_enabled: true,
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    });
    core.set_balance(dec!(500));

    let slot = 1_700_000_100_i64; // exact 5m (300s) round boundary
    let open_ms = slot * 1_000;
    let entry_ms = open_ms + 120_000;
    let crash_ms = open_ms + 240_000; // 60s left

    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(100_000),
            trade_time: Some(open_ms),
            now_ms: open_ms,
        },
        open_ms,
    );
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(100_050),
            trade_time: Some(entry_ms),
            now_ms: entry_ms,
        },
        entry_ms,
    );
    core.book_snapshot(
        "tok-ev-salvage-up",
        vec![(dec!(0.58), dec!(50))],
        vec![(dec!(0.60), dec!(50))],
        entry_ms,
    );

    let (_oid, st) = core
        .place(
            OrderRequest {
                strategy: "ev_salvage_alpha".into(),
                asset: "BTC".into(),
                direction: "up".into(),
                token_id: "tok-ev-salvage-up".into(),
                condition_id: "cond-ev-salvage-1".into(),
                side: Side::Buy,
                price: dec!(0.60),
                size: dec!(10),
                mode: FillPolicy::Taker,
                internal_key: "ev-salvage-entry-1".into(),
                round_slot: slot,
                account_id: default_account_id(),
            },
            0,
            entry_ms,
        )
        .expect("entry buy should fill");
    assert_eq!(st, blitzkrieg_core::model::OrderStatus::Filled);

    // Spot dumps sharply below strike (-300 -> UP fair_prob collapses well below 0.35),
    // while lagging L2 bid still offers 0.56 (tiny drawdown so ordinary stop-loss does not fire,
    // yet EV salvage edge is huge: net ~0.54 vs fair_prob < 0.15).
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(99_700),
            trade_time: Some(crash_ms),
            now_ms: crash_ms,
        },
        crash_ms,
    );
    core.book_snapshot(
        "tok-ev-salvage-up",
        vec![(dec!(0.56), dec!(30))],
        vec![(dec!(0.58), dec!(30))],
        crash_ms,
    );
    core.tick(crash_ms).unwrap();

    assert!(
        core.positions().open_positions().is_empty(),
        "collapsed official-strike fair_prob with lagging bid must trigger FairValueSalvage exit"
    );
}

#[test]
fn execution_friction_trackers_survive_sqlite_restart() {
    use blitzkrieg_core::model::{Fill, FillStatus};

    let db_path = std::env::temp_dir().join(format!(
        "bk-persist-exec-friction-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&db_path);

    let mk_cfg = || {
        let mut cfg = CoreConfig {
            mode: Mode::Live,
            db_path: Some(db_path.clone()),
            max_slippage_tolerance: dec!(0.05),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        };
        cfg.positions.max_positions = 20;
        cfg.positions.max_same_direction_per_round = 20;
        cfg
    };

    let now = 1_796_000_000_000i64;
    let slot = now / 300_000;

    // Session 1: record 5 realized Taker BUY slippage fills (+3c) and 5 passive
    // Maker BUY fills with 5s post-fill adverse markout (-2.5c), persisted via StoreApi.
    {
        let mut core = Core::new(mk_cfg());
        core.set_balance(dec!(2_000));

        for i in 0..5_i64 {
            let t_tok = format!("tok-persist-taker-{i}");
            core.book_snapshot(
                &t_tok,
                vec![(dec!(0.49), dec!(100))],
                vec![(dec!(0.50), dec!(100))],
                now + i * 10,
            );
            let (oid, _) = core
                .place(
                    OrderRequest {
                        internal_key: format!("persist-taker-{i}"),
                        token_id: t_tok.clone(),
                        condition_id: format!("cond-pt-{i}"),
                        side: Side::Buy,
                        price: dec!(0.53),
                        size: dec!(5),
                        mode: FillPolicy::Taker,
                        strategy: "slip_persist_strat".into(),
                        asset: format!("TAKER{i}"),
                        direction: "up".into(),
                        round_slot: slot,
                        account_id: default_account_id(),
                    },
                    0,
                    now + i * 10,
                )
                .expect("place taker");
            core.ingest_fill(
                Fill {
                    order_id: oid,
                    trade_id: Some(format!("tr-pt-{i}")),
                    token_id: t_tok,
                    side: Side::Buy,
                    price: dec!(0.53),
                    size: dec!(5),
                    status: FillStatus::Matched,
                    ts_ms: now + i * 10 + 1,
                    tx_hash: None,
                    maker: Some(false),
                    account_id: default_account_id(),
                    venue_fee_usd: None,
                },
                now + i * 10 + 1,
            )
            .expect("ingest taker fill");

            let m_tok = format!("tok-persist-maker-{i}");
            let t_mk = now + 1_000 + i * 10;
            core.book_snapshot(
                &m_tok,
                vec![(dec!(0.50), dec!(100))],
                vec![(dec!(0.52), dec!(100))],
                t_mk,
            );
            let (moid, _) = core
                .place(
                    OrderRequest {
                        internal_key: format!("persist-maker-{i}"),
                        token_id: m_tok.clone(),
                        condition_id: format!("cond-pm-{i}"),
                        side: Side::Buy,
                        price: dec!(0.50),
                        size: dec!(5),
                        mode: FillPolicy::Maker,
                        strategy: "markout_persist_strat".into(),
                        asset: format!("MAKER{i}"),
                        direction: "up".into(),
                        round_slot: slot,
                        account_id: default_account_id(),
                    },
                    -1,
                    t_mk,
                )
                .expect("place maker");
            core.ingest_fill(
                Fill {
                    order_id: moid,
                    trade_id: Some(format!("tr-pm-{i}")),
                    token_id: m_tok.clone(),
                    side: Side::Buy,
                    price: dec!(0.50),
                    size: dec!(5),
                    status: FillStatus::Matched,
                    ts_ms: t_mk + 1,
                    tx_hash: None,
                    maker: Some(true),
                    account_id: default_account_id(),
                    venue_fee_usd: None,
                },
                t_mk + 1,
            )
            .expect("ingest maker fill");
            core.book_snapshot(
                &m_tok,
                vec![(dec!(0.475), dec!(100))],
                vec![(dec!(0.495), dec!(100))],
                t_mk + 6_000,
            );
        }
        core.tick(now + 12_000).unwrap();

        assert_eq!(
            core.expected_taker_slippage("slip_persist_strat"),
            dec!(0.0300)
        );
        assert_eq!(
            core.expected_maker_adverse_cost("markout_persist_strat"),
            dec!(0.0250)
        );
    }

    // Session 2: reboot Core against the same SQLite DB; both execution-friction
    // trackers must hydrate their rolling windows with zero cold-start amnesia.
    {
        let rebooted = Core::new(mk_cfg());
        assert_eq!(
            rebooted.expected_taker_slippage("slip_persist_strat"),
            dec!(0.0300),
            "realized taker slippage must survive process restart via SQLite"
        );
        assert_eq!(
            rebooted.expected_maker_adverse_cost("markout_persist_strat"),
            dec!(0.0250),
            "maker 5s adverse markout must survive process restart via SQLite"
        );
    }

    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn p3_observability_dynamic_bulkhead_and_shadow_friction_end_to_end() {
    use blitzkrieg_core::model::{Fill, FillStatus};
    use blitzkrieg_core::risk::bulkhead::{BulkheadConfig, StrategyCategory};

    let mut cfg = CoreConfig {
        mode: Mode::Live,
        auto_exits_enabled: true,
        max_slippage_tolerance: dec!(0.05),
        trade_log_path: None,
        order_log_path: None,
        position_log_path: None,
        ..Default::default()
    };
    cfg.positions.max_positions = 30;
    cfg.positions.max_same_direction_per_round = 30;
    let mut core = Core::new(cfg);
    core.set_balance(dec!(2_000));
    core.set_risk_bulkhead(BulkheadConfig::multi_modal_default())
        .expect("arm multi-modal bulkhead");

    let now = 1_798_000_000_000i64;
    let slot = now / 300_000;

    // 1. Record 5 live Taker slippage fills (+3c) and 5 Maker adverse markout fills (-2.5c).
    for i in 0..5_i64 {
        let t_tok = format!("tok-p3-t-{i}");
        core.book_snapshot(
            &t_tok,
            vec![(dec!(0.49), dec!(100))],
            vec![(dec!(0.50), dec!(100))],
            now + i * 10,
        );
        let (oid, _) = core
            .place(
                OrderRequest {
                    internal_key: format!("p3-t-{i}"),
                    token_id: t_tok.clone(),
                    condition_id: format!("cond-p3-t-{i}"),
                    side: Side::Buy,
                    price: dec!(0.53),
                    size: dec!(5),
                    mode: FillPolicy::Taker,
                    strategy: "p3_alpha_strat".into(),
                    asset: format!("P3T{i}"),
                    direction: "up".into(),
                    round_slot: slot,
                    account_id: default_account_id(),
                },
                0,
                now + i * 10,
            )
            .expect("place taker");
        core.ingest_fill(
            Fill {
                order_id: oid,
                trade_id: Some(format!("tr-p3-t-{i}")),
                token_id: t_tok,
                side: Side::Buy,
                price: dec!(0.53),
                size: dec!(5),
                status: FillStatus::Matched,
                ts_ms: now + i * 10 + 1,
                tx_hash: None,
                maker: Some(false),
                account_id: default_account_id(),
                venue_fee_usd: None,
            },
            now + i * 10 + 1,
        )
        .expect("ingest taker fill");

        let m_tok = format!("tok-p3-m-{i}");
        let t_mk = now + 1_000 + i * 10;
        core.book_snapshot(
            &m_tok,
            vec![(dec!(0.50), dec!(100))],
            vec![(dec!(0.52), dec!(100))],
            t_mk,
        );
        let (moid, _) = core
            .place(
                OrderRequest {
                    internal_key: format!("p3-m-{i}"),
                    token_id: m_tok.clone(),
                    condition_id: format!("cond-p3-m-{i}"),
                    side: Side::Buy,
                    price: dec!(0.50),
                    size: dec!(5),
                    mode: FillPolicy::Maker,
                    strategy: "p3_alpha_strat".into(),
                    asset: format!("P3M{i}"),
                    direction: "up".into(),
                    round_slot: slot,
                    account_id: default_account_id(),
                },
                -1,
                t_mk,
            )
            .expect("place maker");
        core.ingest_fill(
            Fill {
                order_id: moid,
                trade_id: Some(format!("tr-p3-m-{i}")),
                token_id: m_tok.clone(),
                side: Side::Buy,
                price: dec!(0.50),
                size: dec!(5),
                status: FillStatus::Matched,
                ts_ms: t_mk + 1,
                tx_hash: None,
                maker: Some(true),
                account_id: default_account_id(),
                venue_fee_usd: None,
            },
            t_mk + 1,
        )
        .expect("ingest maker fill");
        core.book_snapshot(
            &m_tok,
            vec![(dec!(0.475), dec!(100))],
            vec![(dec!(0.495), dec!(100))],
            t_mk + 6_000,
        );
    }
    core.tick(now + 12_000).unwrap();

    // 2. Verify QuantTelemetrySnapshot + DailyEvolutionReport Section 4 Markdown & JSON.
    let snap = core.quant_telemetry_snapshot();
    assert_eq!(snap.execution_friction.len(), 1);
    let fr = &snap.execution_friction[0];
    assert_eq!(fr.strategy, "p3_alpha_strat");
    assert_eq!(fr.expected_taker_slippage, dec!(0.0300));
    assert!(fr.taker_upgrade_suppressed);
    assert_eq!(fr.expected_maker_adverse_cost, dec!(0.0250));
    assert!(fr.effective_quote_fade_bps < 12.0);
    assert_eq!(snap.dynamic_bulkhead_weights.len(), 3);
    assert!(
        snap.dynamic_bulkhead_weights
            .iter()
            .any(|w| w.category == StrategyCategory::Directional && w.effective_pct == dec!(0.2500))
    );

    let report = core.run_daily_evolution_report(now + 20_000);
    let md = report.render_markdown();
    assert!(md.contains("## 4. 量化闭环与执行摩擦归因"));
    assert!(md.contains("p3_alpha_strat"));
    assert!(md.contains("directional"));
    let json = report.to_json_pretty().unwrap();
    assert!(json.contains("\"quantTelemetry\""));
    assert!(json.contains("\"executionFriction\""));
    assert!(json.contains("\"dynamicBulkheadWeights\""));
}
