#![cfg(test)]
//! Verbatim move of the original inline `mod tests` (pure code motion,
//! no logic edits) — the shared dry_core/order/reset fixtures the sibling
//! theme files reach through `use super::*`.

use super::*;
use crate::risk::RiskConfig;
use crate::risk::limits::{Bound, LimitSource};
use rust_decimal_macros::dec;

pub(crate) fn dry_core(balance: Decimal) -> Core {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            systemic: crate::risk::limits::SystemicRiskLimits {
                account: crate::risk::limits::AccountRiskLimits {
                    max_order_notional_usd: Bound::new(dec!(3), LimitSource::Flag),
                    ..Default::default()
                },
                accounts: Default::default(),
            },
            ..Default::default()
        },
        dry_seed_balance: Decimal::from(10_000),
        // #457: pinned so a default change cannot silently arm the expiry
        // sweep in fixtures that jump the clock hours ahead.
        round_duration_sec: 900,
        ..Default::default()
    });
    c.set_balance(balance);
    c
}

pub(crate) fn order(mode: FillPolicy, price: Decimal, size: Decimal, key: &str) -> OrderRequest {
    OrderRequest {
        token_id: "tok".into(),
        condition_id: "cond".into(),
        side: Side::Buy,
        mode,
        price,
        size,
        internal_key: key.into(),
        strategy: "spread_arb".into(),
        asset: "BTC".into(),
        direction: "up".into(),
        round_slot: 1,
        account_id: crate::model::default_account_id(),
    }
}

// ── #458: system.reset_trading —— 三道门 + 重置闭环（直接单测） ─────────

pub(crate) fn reset_params(confirm: &str) -> crate::schema::ResetTradingParams {
    crate::schema::ResetTradingParams {
        confirm: confirm.to_string(),
        reason: Some("unit".to_string()),
        account_id: None,
    }
}

pub(crate) fn reset_audit_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("bk-reset-unit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub(crate) fn live_core(balance: Decimal) -> Core {
    let mut c = Core::new(CoreConfig {
        mode: Mode::Live,
        risk: RiskConfig {
            max_order_notional: dec!(3),
            ..Default::default()
        },
        dry_seed_balance: Decimal::from(10_000),
        ..Default::default()
    });
    c.set_balance(balance);
    c
}

#[test]
fn catastrophic_stop_bypass_protects_near_zero_collapse_while_filtering_whipsaws() {
    let mut c = dry_core(dec!(1_000));
    let acct_exit = crate::exit_policy::ExitConfig {
        exit_grace_sec: 15,
        stop_max_spread: dec!(0.05),
        stop_require_spot_flip: true,
        ..Default::default()
    };

    let entered_at_ms = 10_000;
    c.positions.open(
        crate::position::OpenParams {
            strategy: "btc_anchor_lag_5m_maker".into(),
            asset: "SOL".into(),
            direction: crate::model::SignalDirection::Down,
            token_id: "sol_down".into(),
            condition_id: "cond_sol".into(),
            entry_price: dec!(0.489),
            expires_at_ms: 300_000,
            was_maker: true,
            target_exit_price: None,
            account_id: crate::model::default_account_id(),
            venue: String::new(),
            partner_token_id: String::new(),
            round_duration_sec: 300,
            round_slot: 1,
        },
        entered_at_ms,
    );
    let pos = c.positions().open_positions()[0].clone();

    // Healthy tight book (spread 0.01 <= 0.05) at collapse price 0.08 (-83.6%).
    c.book_snapshot(
        "sol_down",
        vec![(dec!(0.08), dec!(500))],
        vec![(dec!(0.09), dec!(500))],
        58_500,
    );
    assert!(
        c.is_catastrophic_stop_bypass(&pos, dec!(0.08), &acct_exit, 58_500),
        "near-zero collapse with healthy spread past grace must bypass spot-flip hold"
    );
    assert!(
        !c.is_catastrophic_stop_bypass(&pos, dec!(0.08), &acct_exit, 20_000),
        "must not bypass inside the 15s entry grace window"
    );
    assert!(
        !c.is_catastrophic_stop_bypass(&pos, dec!(0.30), &acct_exit, 58_500),
        "mid-range -39% drawdown must still wait for spot confirmation"
    );
    assert!(
        c.is_catastrophic_stop_bypass(&pos, dec!(0.14), &acct_exit, 58_500),
        ">=70% drawdown (0.14 <= 0.489 * 0.30) with healthy spread must bypass"
    );

    // Wide dislocated spread (0.20 > 0.05): thin-book wick must NOT bypass.
    c.book_snapshot(
        "sol_down",
        vec![(dec!(0.08), dec!(500))],
        vec![(dec!(0.28), dec!(500))],
        59_000,
    );
    assert!(
        !c.is_catastrophic_stop_bypass(&pos, dec!(0.08), &acct_exit, 59_000),
        "dislocated wide-spread book must not trigger catastrophic bypass"
    );
}
