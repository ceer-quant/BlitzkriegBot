//! Campaign 4 — Extreme Stress Testing & Disaster Recovery Suite:
//! 1. "0.90 -> 0.01" Flash-Crash `< 1ms` risk trigger verification:
//!    - Proves LossBreaker, ExitPolicy floor-price forced exit, SpotPanicGuard
//!      crash lockdown, and AsianFairValueEngine Quote Fade all trigger
//!      deterministically in under 1 millisecond on a vertical 0.90 -> 0.01 crash.
//! 2. Simulated VPS Power-Loss (`drop(core)`) & Network Flash-Disconnect:
//!    - Verifies SQLite ledger, reservations, positions, and fill idempotency
//!      remain 100% consistent with zero drift across repeated hard crashes and
//!      network-flap reconciliation sweeps.

use blitzkrieg_core::engine::DataEvent;
use blitzkrieg_core::exit_policy::{ExitConfig, ExitState, ExitTickInput, decide_exit};
use blitzkrieg_core::fair_value::AsianFairValueEngine;
use blitzkrieg_core::model::{
    CoreError, CoreErrorCode, Fill, FillPolicy, FillStatus, Mode, OrderRequest, OrderStatus,
    OrderbookSnapshot, Side, default_account_id,
};
use blitzkrieg_core::reconcile::{VenueSnapshot, VenueTrade};
use blitzkrieg_core::risk::{LossBreaker, RiskConfig};
use blitzkrieg_core::service::{Core, CoreConfig};
use blitzkrieg_core::spot_panic::{SpotPanicGuard, SpotPanicLevel};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("bk-c4-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn join(dir: &Path, name: &str) -> String {
    dir.join(name).to_string_lossy().to_string()
}

fn make_order(
    strategy: &str,
    tok: &str,
    side: Side,
    mode: FillPolicy,
    px: Decimal,
    sz: Decimal,
    key: &str,
) -> OrderRequest {
    OrderRequest {
        token_id: tok.into(),
        condition_id: format!("cond-{tok}"),
        side,
        mode,
        price: px,
        size: sz,
        internal_key: key.into(),
        strategy: strategy.into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: default_account_id(),
    }
}

fn make_fill(
    order_id: &str,
    trade_id: &str,
    tok: &str,
    side: Side,
    px: Decimal,
    sz: Decimal,
) -> Fill {
    Fill {
        order_id: order_id.into(),
        trade_id: Some(trade_id.into()),
        token_id: tok.into(),
        side,
        price: px,
        size: sz,
        status: FillStatus::Confirmed,
        ts_ms: 0,
        tx_hash: None,
        maker: Some(true),
        account_id: default_account_id(),
        venue_fee_usd: None,
    }
}

#[test]
fn flash_crash_0_90_to_0_01_triggers_loss_breaker_floor_exit_and_panic_under_1ms() {
    let t0 = 1_700_000_000_000i64;

    // ── Part A: Sub-millisecond hot-path risk kernel benchmark (< 1ms) ────────
    let mut panic_guard = SpotPanicGuard::default();
    let mut fv_engine = AsianFairValueEngine::default();
    let mut loss_breaker = LossBreaker::new(3, 300);

    // Pre-crash warm state: BTC @ 60,000, position entered @ 0.90.
    panic_guard.on_spot("BTC", dec!(60000), t0);
    fv_engine.on_raw_spot("BTC", dec!(60000), t0);
    let exit_cfg = ExitConfig {
        floor_stop_price: dec!(0.15),
        stop_loss_pct: dec!(50),
        ..Default::default()
    };
    let exit_state = ExitState::new(dec!(0.90), t0);

    // Pre-build the 0.90 -> 0.01 flash-crash book snapshot.
    let crash_book = OrderbookSnapshot::from_levels(
        "tok-crash",
        vec![(dec!(0.01), dec!(500))],
        vec![(dec!(0.02), dec!(500))],
        t0 + 100,
    );

    // Prime LossBreaker with 2 prior losses so the flash-crash loss is the 3rd.
    assert!(!loss_breaker.record(dec!(-2.0), t0 - 2_000));
    assert!(!loss_breaker.record(dec!(-2.0), t0 - 1_000));

    // Prime OnceLock / tracing / instruction cache on scratch instances (mirrors a warm live daemon).
    {
        let mut warm_pg = SpotPanicGuard::default();
        let mut warm_fv = AsianFairValueEngine::default();
        let mut warm_lb = LossBreaker::new(3, 300);
        warm_pg.on_spot("BTC", dec!(60000), t0);
        warm_pg.on_spot("BTC", dec!(57600), t0 + 100);
        warm_fv.on_raw_spot("BTC", dec!(60000), t0);
        warm_fv.on_raw_spot("BTC", dec!(57600), t0 + 100);
        let _ = warm_fv.quote_fade_adverse_bps("BTC", true, t0 + 100);
        let _ = decide_exit(ExitTickInput {
            entry_price: dec!(0.90),
            book: Some(&crash_book),
            fallback_price: Some(dec!(0.01)),
            time_left_sec: 120,
            hold_sec: 1,
            state: &exit_state,
            now_ms: t0 + 100,
            cfg: &exit_cfg,
        });
        warm_lb.record(dec!(-2.0), t0);
    }

    // Measure exact wall-clock latency of ALL four risk defenses reacting to the
    // "0.90 -> 0.01" flash crash.
    let started = Instant::now();
    // 1. SpotPanicGuard detects -4% vertical BTC crash -> Panic + drain
    panic_guard.on_spot("BTC", dec!(57600), t0 + 100);
    // 2. AsianFairValueEngine Quote Fade detects immediate adverse raw-spot jump
    fv_engine.on_raw_spot("BTC", dec!(57600), t0 + 100);
    let fade_bps = fv_engine.quote_fade_adverse_bps("BTC", true, t0 + 100);
    // 3. ExitPolicy triggers immediate floor / hard-stop forced liquidation on 0.90 -> 0.01
    let exit_decision = decide_exit(ExitTickInput {
        entry_price: dec!(0.90),
        book: Some(&crash_book),
        fallback_price: Some(dec!(0.01)),
        time_left_sec: 120,
        hold_sec: 1,
        state: &exit_state,
        now_ms: t0 + 100,
        cfg: &exit_cfg,
    });
    // 4. LossBreaker trips immediately on the 3rd consecutive loss
    let breaker_tripped = loss_breaker.record(dec!(-8.90), t0 + 100);
    let elapsed = started.elapsed();

    assert_eq!(panic_guard.level(), SpotPanicLevel::Panic);
    assert!(
        fade_bps.is_some_and(|b| b >= 100.0),
        "quote fade must fire on -4% vertical crash, got {fade_bps:?}"
    );
    assert!(
        exit_decision.is_some(),
        "0.90 -> 0.01 flash crash must trigger immediate floor/hard-stop exit"
    );
    assert!(
        breaker_tripped,
        "LossBreaker must trip on 3rd consecutive loss"
    );
    assert!(
        loss_breaker.is_halted(t0 + 101),
        "LossBreaker must hold halt active immediately"
    );
    assert!(
        elapsed.as_micros() < 1_000,
        "all 4 flash-crash risk defenses must trigger in < 1ms, took {}us",
        elapsed.as_micros()
    );

    // ── Part B: End-to-end Core crash execution (0.90 -> 0.01) ───────────────
    let mut core = Core::new(CoreConfig {
        mode: Mode::Dry,
        dry_seed_balance: dec!(500),
        auto_exits_enabled: true,
        ..Default::default()
    });
    core.set_balance(dec!(500));

    // Seed normal book @ 0.89/0.91 and open a 10-share position @ 0.90 + a resting maker buy @ 0.88.
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(60000),
            trade_time: Some(t0),
            now_ms: t0,
        },
        t0,
    );
    core.book_snapshot(
        "tok-crash",
        vec![(dec!(0.89), dec!(200))],
        vec![(dec!(0.90), dec!(200))],
        t0,
    );
    let mut pos_req = make_order(
        "late_drift_5m_maker",
        "tok-crash",
        Side::Buy,
        FillPolicy::Taker,
        dec!(0.90),
        dec!(10),
        "k-pos-90",
    );
    pos_req.round_slot = t0 / 1_000;
    let (pos_ord, _) = core.place(pos_req, t0 + 300_000, t0 + 10).unwrap();
    assert_eq!(
        core.ome().get(&pos_ord).unwrap().status,
        OrderStatus::Filled
    );
    assert_eq!(core.positions().open_positions().len(), 1);

    // Place a resting passive Maker BUY on a sibling token that must be drained on crash.
    core.book_snapshot(
        "tok-rest",
        vec![(dec!(0.88), dec!(200))],
        vec![(dec!(0.90), dec!(200))],
        t0 + 20,
    );
    let mut rest_req = make_order(
        "late_drift_5m_maker",
        "tok-rest",
        Side::Buy,
        FillPolicy::Maker,
        dec!(0.88),
        dec!(5),
        "k-rest-88",
    );
    rest_req.asset = "ETH".into();
    rest_req.round_slot = t0 / 1_000;
    let (rest_ord, _) = core.place(rest_req, t0 + 300_000, t0 + 25).unwrap();
    assert!(core.ome().get(&rest_ord).unwrap().status.is_live());

    // Inject the vertical "0.90 -> 0.01" flash crash into Core!
    let t_crash = t0 + 1_000;
    core.engine_on_data(
        DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(57600),
            trade_time: Some(t_crash),
            now_ms: t_crash,
        },
        t_crash,
    );
    core.engine_on_data(
        DataEvent::Book {
            token_id: "tok-crash".into(),
            bids: vec![(dec!(0.01), dec!(500))],
            asks: vec![(dec!(0.02), dec!(500))],
            now_ms: t_crash,
        },
        t_crash,
    );
    core.tick(t_crash + 1).unwrap();

    // 1. Resting passive Maker BUY was cancelled immediately by Quote Fade / Panic drain.
    assert_eq!(
        core.ome().get(&rest_ord).unwrap().status,
        OrderStatus::Cancelled,
        "resting opening Maker BUY must be cancelled on vertical flash crash"
    );
    // 2. Open position @ 0.90 was force-exited by exit sweep on 0.01 floor.
    assert!(
        core.positions().open_positions().is_empty(),
        "0.90 position must be liquidated immediately upon 0.01 flash crash; open={:?}; live_orders={:?}",
        core.positions().open_positions(),
        core.ome().live_orders()
    );
    // 3. New directional opening entries are hard-blocked by SpotPanicGuard.
    let mut after_req = make_order(
        "late_drift_5m_maker",
        "tok-rest",
        Side::Buy,
        FillPolicy::Maker,
        dec!(0.40),
        dec!(5),
        "k-after-crash",
    );
    after_req.asset = "ETH".into();
    after_req.round_slot = t0 / 1_000;
    let blocked = core.place(after_req, t0 + 300_000, t_crash + 50);
    assert!(
        blocked.is_err(),
        "new directional buys must be blocked during Panic"
    );
    assert!(core.run_accounting_audit(t_crash + 100).ok);
}

#[test]
fn vps_power_loss_and_network_flap_preserve_sqlite_ledger_and_positions() {
    let dir = tmp_dir("powerloss-netflap");
    let make_cfg = |mode: Mode| CoreConfig {
        mode,
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: false,
        order_log_path: Some(join(&dir, "orders.jsonl")),
        position_log_path: Some(join(&dir, "positions.jsonl")),
        trade_log_path: Some(join(&dir, "trades.jsonl")),
        db_path: Some(dir.join("store.sqlite")),
        risk: RiskConfig {
            max_order_notional: dec!(1000),
            ..Default::default()
        },
        ..Default::default()
    };

    // ── Boot #1: partial resting order + open position + 1 closed trade ───────
    let (id_partial, id_full) = {
        let mut c = Core::new(make_cfg(Mode::Live));
        c.set_balance(dec!(1000));

        // Partial resting BUY (6 of 15 filled @ 0.60 -> 9 remaining = $5.40 reserved)
        let (p_id, _) = c
            .place_pending(
                make_order(
                    "s1",
                    "tok-p",
                    Side::Buy,
                    FillPolicy::Maker,
                    dec!(0.60),
                    dec!(15),
                    "k:p",
                ),
                1_000,
            )
            .unwrap();
        c.bind_venue(&p_id, "v-p".into(), 1_010).unwrap();
        c.confirm_live(&p_id, 1_020).unwrap();
        c.ingest_fill(
            make_fill(&p_id, "tr-p1", "tok-p", Side::Buy, dec!(0.60), dec!(6)),
            1_050,
        )
        .unwrap();

        // Full BUY + SELL closed trade persisted into SQLite trades table
        let (f_id, _) = c
            .place_pending(
                make_order(
                    "s1",
                    "tok-f",
                    Side::Buy,
                    FillPolicy::Maker,
                    dec!(0.40),
                    dec!(10),
                    "k:f",
                ),
                1_100,
            )
            .unwrap();
        c.confirm_live(&f_id, 1_110).unwrap();
        c.ingest_fill(
            make_fill(&f_id, "tr-f1", "tok-f", Side::Buy, dec!(0.40), dec!(10)),
            1_120,
        )
        .unwrap();

        let (ex_id, _) = c
            .place_pending(
                make_order(
                    "s1",
                    "tok-f",
                    Side::Sell,
                    FillPolicy::Maker,
                    dec!(0.70),
                    dec!(10),
                    "exit:f",
                ),
                1_200,
            )
            .unwrap();
        c.confirm_live(&ex_id, 1_210).unwrap();
        c.ingest_fill(
            make_fill(&ex_id, "tr-f2", "tok-f", Side::Sell, dec!(0.70), dec!(10)),
            1_220,
        )
        .unwrap();

        assert_eq!(c.ledger().reserved(), dec!(5.4));
        assert_eq!(c.positions().open_positions().len(), 1);
        // Simulate abrupt VPS power loss (drop without graceful shutdown).
        (p_id, f_id)
    };

    // ── Boot #2: restore from SQLite + journals, simulate network flash-drop ─
    {
        let mut c2 = Core::new(make_cfg(Mode::Live));
        c2.set_balance(dec!(1000));
        assert_eq!(
            c2.restore_orders(),
            1,
            "resting partial order must be restored"
        );
        assert_eq!(
            c2.restore_positions(),
            Ok(1),
            "open position must survive power loss"
        );
        assert_eq!(c2.ledger().reserved(), dec!(5.4));

        // Duplicate fill redelivery after reboot must be strict idempotent no-op.
        c2.ingest_fill(
            make_fill(
                &id_partial,
                "tr-p1",
                "tok-p",
                Side::Buy,
                dec!(0.60),
                dec!(6),
            ),
            2_000,
        )
        .unwrap();
        assert_eq!(c2.ledger().reserved(), dec!(5.4));
        assert_eq!(c2.positions().open_positions()[0].shares, dec!(6));

        // Simulate 3 consecutive network failures -> venue freeze -> network recovers with missed fill!
        for i in 0..3 {
            c2.on_venue_reconcile_failed(
                "polymarket",
                CoreError::new(CoreErrorCode::VenueError, "network flash drop"),
                3_000 + i * 1_000,
            );
        }
        // Network recovers: reconcile_for_venue delivers the remaining 9-share fill that occurred during outage.
        let gap_trade = VenueTrade {
            venue_order_id: "v-p".into(),
            trade_id: "tr-p2-gap".into(),
            token_id: "tok-p".into(),
            side: Side::Buy,
            size: dec!(9),
            price: dec!(0.60),
            ts_ms: 6_500,
            tx_hash: None,
            maker: Some(false),
            account: Some(default_account_id()),
            venue_fee_usd: Some(Decimal::ZERO),
        };
        let report = c2
            .reconcile_for_venue(
                VenueSnapshot {
                    open_order_ids: vec![],
                    trades: vec![gap_trade],
                    now_ms: 7_000,
                },
                "polymarket",
            )
            .expect("reconcile recovery must succeed");
        assert!(!report.actions.is_empty());
        assert_eq!(c2.ledger().reserved(), Decimal::ZERO);
        assert_eq!(c2.positions().open_positions()[0].shares, dec!(15));
        let audit2 = c2.run_accounting_audit(7_100);
        assert!(audit2.ok, "{}", audit2.note);
        assert_eq!(audit2.drift_usd, Decimal::ZERO);
        let _ = id_full;
        // Simulate second abrupt power loss immediately after gap-fill recovery!
    }

    // ── Boot #3: verify post-recovery SQLite ledger & zero drift ─────────────
    {
        let mut c3 = Core::new(make_cfg(Mode::Live));
        c3.set_balance(dec!(1000));
        assert_eq!(
            c3.restore_orders(),
            0,
            "filled order must stay terminal across 2nd crash"
        );
        assert_eq!(
            c3.restore_positions(),
            Ok(1),
            "repaired 15-share position survives 2nd crash"
        );
        assert_eq!(c3.positions().open_positions()[0].shares, dec!(15));
        assert_eq!(c3.ledger().reserved(), Decimal::ZERO);
        let audit3 = c3.run_accounting_audit(9_000);
        assert!(audit3.ok, "{}", audit3.note);
        assert_eq!(audit3.drift_usd, Decimal::ZERO);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
