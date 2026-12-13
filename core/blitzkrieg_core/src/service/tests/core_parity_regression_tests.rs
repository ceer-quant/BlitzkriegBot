#![cfg(test)]

//! In-process parity regression matching `scripts/core-parity.mjs` sections 1–9
//! under the compiled default 5m (`300s`) round grid and `ExitConfig::default()`.
//!
//! Guards F20: deriving `live_slot` from `round_duration_readout(&c).effective_sec`
//! ensures resting makers, `maker_then_taker` escalations, and profit-exit
//! positions stay on a live round instead of being force-closed on tick 1 by a
//! legacy 900s slot landing in the past.

use super::*;
use crate::position::PositionConfig;
use crate::risk::RiskConfig;
use crate::service::config::round_duration_readout;
use rust_decimal_macros::dec;

#[allow(clippy::too_many_arguments)]
fn parity_order(
    mode: FillPolicy,
    token_id: &str,
    price: Decimal,
    size: Decimal,
    key: &str,
    asset: &str,
    direction: &str,
    live_slot: i64,
) -> OrderRequest {
    OrderRequest {
        token_id: token_id.into(),
        condition_id: format!("cond-{key}"),
        side: Side::Buy,
        mode,
        price,
        size,
        internal_key: key.into(),
        strategy: "operator".into(),
        asset: asset.into(),
        direction: direction.into(),
        round_slot: live_slot,
        account_id: crate::model::default_account_id(),
    }
}

#[test]
fn core_parity_order_layer_passes_on_default_round_duration() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(5),
            ..Default::default()
        },
        positions: PositionConfig {
            max_positions: 99,
            ..Default::default()
        },
        dry_seed_balance: dec!(100),
        auto_exits_enabled: false,
        max_slippage_tolerance: Decimal::ZERO,
        ..Default::default()
    });
    c.set_balance(dec!(100));

    let rd = round_duration_readout(&c);
    assert!(
        rd.effective_sec > 0,
        "round_duration_readout must report positive effective_sec"
    );
    let round_sec = rd.effective_sec;
    let mut now_ms = 1_765_000_000_000i64;
    let live_slot = |t_ms: i64| (t_ms + round_sec * 1_000) / 1_000 / round_sec;

    let (tx, mut rx) = mpsc::unbounded_channel();
    c.set_event_sink(tx);

    let fee_sched = crate::exit_policy::fee_schedule();
    let fee_usd =
        |price: Decimal, size: Decimal| price * size * fee_sched.fee_pct(price) / dec!(100);

    // 1. Taker fills immediately, spends 0.4 * 5 = 2 + taker fee.
    c.book_snapshot("tk1", vec![], vec![(dec!(0.40), dec!(100))], now_ms);
    let (_, st1) = c
        .place(
            parity_order(
                FillPolicy::Taker,
                "tk1",
                dec!(0.40),
                dec!(5),
                "k1",
                "BTC",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("taker immediate fill");
    assert_eq!(st1, OrderStatus::Filled);

    // 2. Risk cap rejects 0.4 * 100 = 40 > 5.
    let err = c
        .place(
            parity_order(
                FillPolicy::Taker,
                "tkX",
                dec!(0.40),
                dec!(100),
                "kX",
                "BTC",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .unwrap_err();
    assert_eq!(err.code, CoreErrorCode::RiskRejected);

    // 3. Maker rests LIVE, stays LIVE above bid across 60ms of 20ms ticks, fills on cross.
    let (k2_id, k2_st) = c
        .place(
            parity_order(
                FillPolicy::Maker,
                "mk1",
                dec!(0.40),
                dec!(5),
                "k2",
                "ETH",
                "down",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("maker rests");
    assert_eq!(k2_st, OrderStatus::Live);
    let expected_avail = dec!(100) - dec!(2) - fee_usd(dec!(0.40), dec!(5)) - dec!(2);
    assert_eq!(c.ledger().available(), expected_avail);

    c.book_snapshot("mk1", vec![], vec![(dec!(0.45), dec!(100))], now_ms);
    for _ in 0..3 {
        now_ms += 20;
        c.tick(now_ms).unwrap();
    }
    assert_eq!(
        c.ome().get(&k2_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "maker must stay LIVE above the bid"
    );

    c.book_snapshot("mk1", vec![], vec![(dec!(0.40), dec!(100))], now_ms);
    for _ in 0..4 {
        now_ms += 20;
        c.tick(now_ms).unwrap();
    }
    assert_eq!(
        c.ome().get(&k2_id).map(|o| o.status),
        Some(OrderStatus::Filled),
        "maker must fill on cross"
    );

    // 4. Cancel releases reservation.
    let (k3_id, _) = c
        .place(
            parity_order(
                FillPolicy::Maker,
                "cx1",
                dec!(0.30),
                dec!(5),
                "k3",
                "SOL",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("k3 rests");
    c.cancel(&k3_id, now_ms).unwrap();
    assert_eq!(
        c.ome().get(&k3_id).map(|o| o.status),
        Some(OrderStatus::Cancelled)
    );

    // 5. maker_then_taker escalates after 100ms timeout and fills as taker at 0.50.
    let (_, k4_st) = c
        .place(
            parity_order(
                FillPolicy::MakerThenTaker,
                "mt1",
                dec!(0.40),
                dec!(5),
                "k4",
                "XRP",
                "up",
                live_slot(now_ms),
            ),
            100,
            now_ms,
        )
        .expect("k4 rests");
    assert_eq!(k4_st, OrderStatus::Live);
    c.book_snapshot("mt1", vec![], vec![(dec!(0.50), dec!(100))], now_ms);
    for _ in 0..13 {
        now_ms += 20;
        c.tick(now_ms).unwrap();
    }
    assert!(
        c.ome()
            .all()
            .iter()
            .any(|o| o.internal_key.ends_with(":escalated") && o.status == OrderStatus::Filled),
        "maker_then_taker must escalate to a filled taker"
    );

    // Final balance reflects 3 fills, net of taker fees, with 0 reserved.
    let expected_final =
        dec!(100) - dec!(6.5) - fee_usd(dec!(0.40), dec!(5)) - fee_usd(dec!(0.50), dec!(5));
    assert!(
        (c.ledger().balance() - expected_final).abs() < dec!(0.000001),
        "balance {} != expected {}",
        c.ledger().balance(),
        expected_final
    );
    assert_eq!(c.ledger().reserved(), Decimal::ZERO);

    let mut fill_count = 0usize;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, Event::Fill { .. }) {
            fill_count += 1;
        }
    }
    assert_eq!(fill_count, 3, "expected 3 authoritative FILL events");

    // 5b. Three taker outcomes: no book -> Rejected, outside limit -> Rejected, two-level walk -> VWAP.
    let (_, nb_st) = c
        .place(
            parity_order(
                FillPolicy::Taker,
                "tk-nb",
                dec!(0.40),
                dec!(5),
                "k-nb",
                "LINK",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("no-book taker returns Rejected");
    assert_eq!(nb_st, OrderStatus::Rejected);

    c.book_snapshot("tk-out", vec![], vec![(dec!(0.45), dec!(100))], now_ms);
    let (_, out_st) = c
        .place(
            parity_order(
                FillPolicy::Taker,
                "tk-out",
                dec!(0.40),
                dec!(5),
                "k-out",
                "SOL",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("outside-limit taker returns Rejected");
    assert_eq!(out_st, OrderStatus::Rejected);

    c.book_snapshot(
        "tk-walk",
        vec![],
        vec![(dec!(0.39), dec!(2)), (dec!(0.40), dec!(3))],
        now_ms,
    );
    let before = c.ledger().balance();
    let (_, walk_st) = c
        .place(
            parity_order(
                FillPolicy::Taker,
                "tk-walk",
                dec!(0.40),
                dec!(5),
                "k-walk",
                "DOT",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("two-level walk fills");
    assert_eq!(walk_st, OrderStatus::Filled);
    let vwap = (dec!(0.39) * dec!(2) + dec!(0.40) * dec!(3)) / dec!(5);
    let expected_cost = dec!(0.39) * dec!(2) + dec!(0.40) * dec!(3) + fee_usd(vwap, dec!(5));
    assert!(
        ((before - c.ledger().balance()) - expected_cost).abs() < dec!(0.000001),
        "walked ledger debit {} != expected {}",
        before - c.ledger().balance(),
        expected_cost
    );
}

#[test]
fn core_parity_position_layer_passes_on_default_round_duration() {
    let mut pc = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(5),
            ..Default::default()
        },
        dry_seed_balance: dec!(100),
        auto_exits_enabled: true,
        max_slippage_tolerance: Decimal::ZERO,
        ..Default::default()
    });
    pc.set_balance(dec!(100));

    let round_sec = round_duration_readout(&pc).effective_sec;
    let mut now_ms = 1_765_000_000_000i64;
    let live_slot = |t_ms: i64| (t_ms + round_sec * 1_000) / 1_000 / round_sec;

    let (tx, mut rx) = mpsc::unbounded_channel();
    pc.set_event_sink(tx);

    // 8. Buy opens ADA position; profitable book (bid 0.99, ask 1.00) closes it on tick.
    pc.book_snapshot("pos1", vec![], vec![(dec!(0.40), dec!(100))], now_ms);
    let (_, opened_st) = pc
        .place(
            parity_order(
                FillPolicy::Taker,
                "pos1",
                dec!(0.40),
                dec!(5),
                "kp1",
                "ADA",
                "up",
                live_slot(now_ms),
            ),
            0,
            now_ms,
        )
        .expect("pos1 opens");
    assert_eq!(opened_st, OrderStatus::Filled);
    assert_eq!(pc.positions().open_positions().len(), 1);
    assert_eq!(pc.positions().open_positions()[0].asset, "ADA");

    pc.book_snapshot(
        "pos1",
        vec![(dec!(0.99), dec!(100))],
        vec![(dec!(1.00), dec!(100))],
        now_ms,
    );
    let mut closed_net_pnl: Option<Decimal> = None;
    for _ in 0..250 {
        now_ms += 20;
        pc.tick(now_ms).unwrap();
        while let Ok(ev) = rx.try_recv() {
            if let Event::PositionClosed { net_pnl_usd, .. } = ev {
                closed_net_pnl = Some(net_pnl_usd);
            }
        }
        if closed_net_pnl.is_some() {
            break;
        }
    }
    assert!(
        pc.positions().open_positions().is_empty(),
        "profit exit must close pos1 within 5s"
    );
    assert!(
        closed_net_pnl.is_some_and(|pnl| pnl > Decimal::ZERO),
        "POSITION_CLOSED must carry positive realised PnL, got {closed_net_pnl:?}"
    );

    // 9. Manual flatten closes only the 1 open position (pos2).
    pc.book_snapshot("pos2", vec![], vec![(dec!(0.40), dec!(100))], now_ms);
    pc.place(
        parity_order(
            FillPolicy::Taker,
            "pos2",
            dec!(0.40),
            dec!(5),
            "kp2",
            "DOT",
            "up",
            live_slot(now_ms),
        ),
        0,
        now_ms,
    )
    .expect("pos2 opens");
    let closed = pc.flatten(None, ExitReason::Manual, now_ms).unwrap();
    assert_eq!(closed, 1, "manual flatten must close exactly 1 position");
}
