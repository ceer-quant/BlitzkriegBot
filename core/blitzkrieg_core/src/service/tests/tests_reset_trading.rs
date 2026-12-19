#![cfg(test)]

use super::*;
use rust_decimal_macros::dec;

// ── #trades-mode-split: live 与 dry 的成交账本互不可见 ───────────────────

/// The end-to-end isolation the bug report asked for: a LIVE core must not
/// see rows in the DRY ledger. Since schema v4 the two books share ONE
/// database file and are separated by `mode` in the row identity, so the
/// isolation that used to be a path split is now an address split — every
/// read predicate carries the mode, and the shared file makes the two books
/// *harder* to leak between, not easier. Mirrors production: the dry book
/// already holds a dry-era probe row when live boots.
#[test]
fn live_recent_trades_do_not_read_the_dry_ledger() {
    let dir = reset_audit_dir("trades-split");
    let db_path = dir.join("store.sqlite");

    // The dry era's leftover: one probe row in the DRY book of the shared DB.
    let dry_closed = crate::position::ClosedPosition {
        id: "hft-probe-1".into(),
        strategy: "kline_probe".into(),
        asset: "BTC".into(),
        direction: crate::model::SignalDirection::Up,
        token_id: "tok".into(),
        condition_id: "cond".into(),
        entry_price: Decimal::ONE / Decimal::from(2),
        exit_price: Decimal::ONE,
        shares: Decimal::from(10),
        cost_usd: Decimal::from(5),
        was_maker_entry: true,
        was_maker_exit: false,
        entry_fee_pct: Decimal::ZERO,
        exit_fee_pct: Decimal::ZERO,
        maker_rebate_usd: Decimal::ZERO,
        pnl_usd: Decimal::from(5),
        pnl_pct: Decimal::from(100),
        net_pnl_usd: Decimal::ONE,
        net_pnl_pct: Decimal::from(20),
        high_pnl_pct: Decimal::ZERO,
        low_pnl_pct: Decimal::ZERO,
        hold_time_sec: 0,
        exit_reason: crate::model::ExitReason::TakeProfit,
        entered_at_ms: 0,
        exited_at_ms: 1,
        entry_role: crate::model::OrderRole::Maker,
        exit_role: crate::model::OrderRole::Taker,
        dust_shares: Decimal::ZERO,
        account_id: crate::model::default_account_id(),
        venue: "polymarket".into(),
        source: String::new(),
        original_fallback_price: None,
        price_source: String::new(),
    };
    // The dry book already carries its probe row — written through a dry-mode
    // core onto the SAME database file live is about to open, which is the
    // deployment shape the bug report describes (one store, two books).
    let mut dry = Core::new(CoreConfig {
        mode: Mode::Dry,
        db_path: Some(db_path.clone()),
        manual_ops_audit_path: Some(dir.join("manual-ops.jsonl").to_string_lossy().into_owned()),
        dry_seed_balance: Decimal::from(1_000),
        ..Default::default()
    });
    dry.set_balance(Decimal::from(1_000));
    dry.trade_log
        .as_ref()
        .expect("a core with db_path carries a trade ledger")
        .append(&crate::trade::TradeRecord::from_closed(&dry_closed))
        .expect("the dry probe row lands");

    // A live core on the same DB — no explicit --trade-log, exactly the
    // deployment shape from the bug report.
    let mut live = Core::new(CoreConfig {
        mode: Mode::Live,
        db_path: Some(db_path.clone()),
        manual_ops_audit_path: Some(dir.join("manual-ops.jsonl").to_string_lossy().into_owned()),
        dry_seed_balance: Decimal::from(1_000),
        ..Default::default()
    });
    live.set_balance(Decimal::from(1_000));

    // Boot view: the dry row is invisible. The fallback (in-memory closed
    // positions) is empty too — the panel shows nothing, not dry history.
    assert!(
        live.recent_trades(50).is_empty(),
        "live core saw the dry book's probe row: {:?}",
        live.recent_trades(50)
    );

    // One live trade books into the LIVE book only.
    let mut live_closed = dry_closed.clone();
    live_closed.id = "live-1".into();
    live_closed.strategy = "spread_arb".into();
    live.trade_log
        .as_ref()
        .expect("a core with db_path carries a trade ledger")
        .append(&crate::trade::TradeRecord::from_closed(&live_closed))
        .expect("the live row lands");
    let rows = live.recent_trades(50);
    assert_eq!(rows.len(), 1, "exactly the live row: {rows:?}");
    assert_eq!(rows[0]["id"], serde_json::json!("live-1"));

    // The dry book is untouched by the live run: same file, different address.
    let dry_rows = dry.recent_trades(50);
    assert_eq!(
        dry_rows.len(),
        1,
        "dry book must stay one row: {dry_rows:?}"
    );
    assert_eq!(dry_rows[0]["id"], serde_json::json!("hft-probe-1"));
}

#[test]
fn reset_trading_is_allowed_in_live_mode_and_clears_history_and_opening_equity() {
    let dir = reset_audit_dir("live-reset");
    let db_path = dir.join("store.sqlite");
    let audit = dir.join("manual-ops.jsonl");
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
    let mut c = Core::new(CoreConfig {
        mode: Mode::Live,
        manual_ops_audit_path: Some(audit.to_string_lossy().into_owned()),
        db_path: Some(db_path.clone()),
        trade_log_path: log("trades.jsonl"),
        order_log_path: log("orders.jsonl"),
        position_log_path: log("positions.jsonl"),
        dry_seed_balance: Decimal::from(1_000),
        ..Default::default()
    });
    // Live balance differs from dry_seed_balance; reset must preserve the live
    // balance and clear opening_equity so the next venue sync re-anchors cleanly.
    c.realign_venue_cash("polymarket", dec!(42.5));
    assert_eq!(
        c.accounts
            .account(&crate::model::default_account_id())
            .and_then(|a| a.opening_equity),
        Some(dec!(42.5))
    );

    let r = c
        .reset_trading(&reset_params("RESET"), "uid:t", 7)
        .expect("live reset succeeds with confirm word and audit path");
    assert_eq!(r.balances, vec![("default".to_string(), dec!(42.5))]);
    assert_eq!(
        c.accounts
            .account(&crate::model::default_account_id())
            .and_then(|a| a.opening_equity),
        None,
        "live reset must clear opening_equity in memory"
    );
    let persisted_oe = c
        .account_risk_db
        .as_ref()
        .expect("sqlite risk db")
        .load_accounts()
        .expect("load accounts")
        .into_iter()
        .find(|a| a.id == "default")
        .and_then(|a| a.opening_equity);
    assert_eq!(
        persisted_oe, None,
        "live reset must clear persisted opening_equity in SQLite"
    );
    let text = std::fs::read_to_string(&audit).unwrap();
    let rec: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(rec["op"], serde_json::json!("reset_trading"));
    assert_eq!(rec["mode"], serde_json::json!("live"));
    assert_eq!(rec["pre"]["balance"], serde_json::json!("42.5"));

    // Subsequent periodic venue balance poll reporting the SAME balance must
    // still re-establish `venue_reported` and re-anchor `opening_equity` so the
    // live panel does not stay stuck at $0.00 / unknown cumulative PnL.
    c.fold_venue_free("polymarket", dec!(42.5));
    let views = c.account_views(8);
    assert_eq!(views[0].balance, dec!(42.5));
    assert_eq!(views[0].equity, dec!(42.5));
    assert_eq!(views[0].cumulative_net_pnl, Some(Decimal::ZERO));
    assert_eq!(
        c.accounts
            .account(&crate::model::default_account_id())
            .and_then(|a| a.opening_equity),
        Some(dec!(42.5)),
        "fold_venue_free must re-anchor opening_equity after live reset even when balance is unchanged"
    );
}

#[test]
fn live_opening_equity_includes_open_position_cost_basis() {
    use crate::position::{CashFlows, OpenPosition};

    let dir = reset_audit_dir("live-opening-equity-open-pos");
    let db_path = dir.join("store.sqlite");
    let mut c = Core::new(CoreConfig {
        mode: Mode::Live,
        db_path: Some(db_path),
        ..Default::default()
    });
    // Account already holds a $18.22 open position when the first venue cash
    // report ($20.69 bare cash) arrives. Opening equity must anchor at
    // $20.69 + $18.22 = $38.91, never bare cash $20.69.
    let held = OpenPosition {
        id: "pos-1".into(),
        strategy: "consensus_favorite".into(),
        asset: "ETH".into(),
        direction: crate::model::SignalDirection::Up,
        token_id: "tok".into(),
        condition_id: "cond".into(),
        entry_price: dec!(0.911),
        price_state: crate::price_state::PriceState::observed_bid(dec!(0.911), 0),
        shares: dec!(20),
        cost_usd: dec!(18.22),
        was_maker_entry: false,
        entry_fee_pct: Decimal::ZERO,
        entry_role: crate::model::OrderRole::Taker,
        exit_role: crate::model::OrderRole::Taker,
        target_exit_price: None,
        entered_at_ms: 0,
        expires_at_ms: 60_000,
        account_id: crate::model::default_account_id(),
        venue: "polymarket".into(),
        partner_token_id: String::new(),
        last_book_ts: 0,
        round_duration_sec: 300,
        round_slot: 1,
        state: crate::exit_policy::ExitState::new(dec!(0.911), 0),
        flows: CashFlows::default(),
    };
    c.positions.restore_open(vec![held], None);

    c.realign_venue_cash("polymarket", dec!(20.69));

    assert_eq!(
        c.accounts
            .account(&crate::model::default_account_id())
            .and_then(|a| a.opening_equity),
        Some(dec!(38.91)),
        "opening_equity must include open position cost basis"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn reset_trading_requires_the_verbatim_confirm_word() {
    let mut c = dry_core(dec!(10));
    for bad in ["", "reset", "RESET ", "confirm"] {
        let err = c
            .reset_trading(&reset_params(bad), "uid:t", 1)
            .expect_err("a wrong confirm word is refused");
        assert_eq!(err.code, CoreErrorCode::InvalidParams, "{bad}: {err}");
    }
}

#[test]
fn reset_trading_refuses_without_an_audit_path_and_wipes_with_one() {
    let mut c = dry_core(dec!(10));
    let err = c
        .reset_trading(&reset_params("RESET"), "uid:t", 1)
        .expect_err("no audit path = no wipe");
    assert!(
        err.message.contains("no manual-ops audit path"),
        "the refusal names the missing audit: {err}"
    );

    // 有审计路径 → 重置落地：记录清空、余额复原、审计行存在。The three
    // log paths are PRIVATE absolute paths: the reset self-check counts
    // the log files and parallel tests trade on the default RELATIVE
    // data/ paths (in a cwd this test family used to hijack), so a
    // shared path would count a neighbour's lines as a failed reset.
    // `db_path` is what makes the trade ledger exist at all now — the reset's
    // own post-wipe verifier reads the SQL book, so a core without a store
    // would skip that leg of the check entirely.
    let dir = reset_audit_dir("happy");
    let audit = dir.join("manual-ops.jsonl");
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
    let mut c = Core::new(CoreConfig {
        manual_ops_audit_path: Some(audit.to_string_lossy().into_owned()),
        db_path: Some(dir.join("store.sqlite")),
        trade_log_path: log("trades.jsonl"),
        order_log_path: log("orders.jsonl"),
        position_log_path: log("positions.jsonl"),
        dry_seed_balance: Decimal::from(5_000),
        ..Default::default()
    });
    c.set_balance(Decimal::from(5_000));
    let r = c.reset_trading(&reset_params("RESET"), "uid:t", 7).unwrap();
    assert_eq!(
        r.balances,
        vec![("default".to_string(), Decimal::from(5_000))]
    );
    assert_eq!(c.trade_summary(None)["totalTrades"], serde_json::json!(0));
    let text = std::fs::read_to_string(&audit).unwrap();
    let rec: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(rec["op"], serde_json::json!("reset_trading"));
    assert_eq!(rec["pre"]["balance"], serde_json::json!("5000"));
}

/// 重置必须连记账审计的状态一起清：账本归零后，带着旧 realized 的
/// 锚点会让 trade_ledger_identity 永久假红（真实事故 2026-10-16：重置后
/// 漂移 94.72，halt_entries 拦下之后每一笔意图——策略页看着在下单，
/// 行情页一支挂单都没有）。重置后下一次审计必须在干净账目上重新取锚、
/// 不 halt；而不是把锚点永远钉在过去。
#[test]
fn reset_trading_re_anchors_the_accounting_audit_instead_of_halting_forever() {
    let dir = reset_audit_dir("reanchor");
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
    let mut c = Core::new(CoreConfig {
        manual_ops_audit_path: Some(dir.join("manual-ops.jsonl").to_string_lossy().into_owned()),
        db_path: Some(dir.join("store.sqlite")),
        trade_log_path: log("trades.jsonl"),
        order_log_path: log("orders.jsonl"),
        position_log_path: log("positions.jsonl"),
        dry_seed_balance: Decimal::from(1_000),
        ..Default::default()
    });
    c.set_balance(Decimal::from(1_000));

    // 一个已平仓的交易把 realized 写进账本（重置前的事实）。
    let closed = crate::position::ClosedPosition {
        id: "hft-r1".into(),
        strategy: "spread_arb".into(),
        asset: "BTC".into(),
        direction: crate::model::SignalDirection::Up,
        token_id: "tok".into(),
        condition_id: "cond".into(),
        entry_price: Decimal::ONE / Decimal::from(2),
        exit_price: Decimal::ONE,
        shares: Decimal::from(10),
        cost_usd: Decimal::from(5),
        was_maker_entry: true,
        was_maker_exit: false,
        entry_fee_pct: Decimal::ZERO,
        exit_fee_pct: Decimal::ZERO,
        maker_rebate_usd: Decimal::ZERO,
        pnl_usd: Decimal::from(5),
        pnl_pct: Decimal::from(100),
        net_pnl_usd: Decimal::from(94),
        net_pnl_pct: Decimal::from(100),
        high_pnl_pct: Decimal::ZERO,
        low_pnl_pct: Decimal::ZERO,
        hold_time_sec: 0,
        exit_reason: crate::model::ExitReason::TakeProfit,
        entered_at_ms: 0,
        exited_at_ms: 1,
        entry_role: crate::model::OrderRole::Maker,
        exit_role: crate::model::OrderRole::Taker,
        dust_shares: Decimal::ZERO,
        account_id: crate::model::default_account_id(),
        venue: "polymarket".into(),
        source: String::new(),
        original_fallback_price: None,
        price_source: String::new(),
    };
    c.trade_log
        .as_ref()
        .expect("a core with db_path carries a trade ledger")
        .append(&crate::trade::TradeRecord::from_closed(&closed))
        .expect("the pre-reset close lands");
    // 锚点在旧账目上取下：realized=94 成为本轮基线。
    let anchored = c.run_accounting_audit(2);
    assert!(anchored.ok, "pre-reset audit on consistent books is clean");

    // 重置：记录归零、现金重播种——审计状态必须跟着归零。
    c.reset_trading(&reset_params("RESET"), "uid:t", 3).unwrap();

    let after_report = c.run_accounting_audit(4);
    assert!(after_report.ok, "post-reset audit must pass cleanly");
    let v = c.accounting_audit_view();
    assert_eq!(
        v["halted"],
        serde_json::json!(false),
        "reset must clear the audit halt; entries must not stay blocked"
    );
}

/// #537 重置漏清牙：reset_trading 清了账本/positions/OME，但
/// 策略页盈亏的源（`strategy_accounting` 的 per-(strategy,account) 切片
/// —— closed_trades/wins/net_pnl_usd）留在了内存里。症状是总览的
/// 「真实余额 = 本金 + 净利」继续按已抹掉的历史加减（操作者 2026-10-19
/// 报告：reset 后余额回 1000，总览却跟着策略页旧盈亏走）。重置后每一个
/// 计数器必须从零开始。
#[test]
fn reset_trading_clears_the_strategy_pnl_counters() {
    let dir = reset_audit_dir("strategy-counters");
    // All three log paths are PRIVATE absolute paths: this reset runs its
    // post-wipe self-check against the log files, and the default
    // cwd-relative `data/…` spellings trade with every parallel test in
    // the suite — a neighbour's lines read as a failed reset.
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());
    let mut c = Core::new(CoreConfig {
        manual_ops_audit_path: Some(dir.join("manual-ops.jsonl").to_string_lossy().into_owned()),
        db_path: Some(dir.join("store.sqlite")),
        trade_log_path: log("trades.jsonl"),
        order_log_path: log("orders.jsonl"),
        position_log_path: log("positions.jsonl"),
        dry_seed_balance: Decimal::from(1_000),
        ..Default::default()
    });
    c.set_balance(Decimal::from(1_000));

    // A closed trade folds into BOTH stores: the trade ledger and the
    // strategy_accounting slice the strategy page reads.
    let closed = crate::position::ClosedPosition {
        id: "hft-r1".into(),
        strategy: "spread_arb".into(),
        asset: "BTC".into(),
        direction: crate::model::SignalDirection::Up,
        token_id: "tok".into(),
        condition_id: "cond".into(),
        entry_price: Decimal::ONE / Decimal::from(2),
        exit_price: Decimal::ONE,
        shares: Decimal::from(10),
        cost_usd: Decimal::from(5),
        was_maker_entry: true,
        was_maker_exit: false,
        entry_fee_pct: Decimal::ZERO,
        exit_fee_pct: Decimal::ZERO,
        maker_rebate_usd: Decimal::ZERO,
        pnl_usd: Decimal::from(5),
        pnl_pct: Decimal::from(100),
        net_pnl_usd: Decimal::from(7),
        net_pnl_pct: Decimal::from(100),
        high_pnl_pct: Decimal::ZERO,
        low_pnl_pct: Decimal::ZERO,
        hold_time_sec: 0,
        exit_reason: crate::model::ExitReason::TakeProfit,
        entered_at_ms: 0,
        exited_at_ms: 1,
        entry_role: crate::model::OrderRole::Maker,
        exit_role: crate::model::OrderRole::Taker,
        dust_shares: Decimal::ZERO,
        account_id: crate::model::default_account_id(),
        venue: "polymarket".into(),
        source: String::new(),
        original_fallback_price: None,
        price_source: String::new(),
    };
    c.trade_log
        .as_ref()
        .expect("a core with db_path carries a trade ledger")
        .append(&crate::trade::TradeRecord::from_closed(&closed))
        .expect("the close lands");
    c.on_position_closed(&closed, 1);
    let pre = c.strategy_stats();
    assert!(
        pre.iter().any(|r| r["netPnlUsd"] == serde_json::json!(7.0)),
        "the counter is live before the reset: {pre:?}"
    );

    c.reset_trading(&reset_params("RESET"), "uid:t", 3).unwrap();

    let post = c.strategy_stats();
    assert!(
        post.iter().all(|r| r["netPnlUsd"] != serde_json::json!(7.0)
            && r["closedTrades"] == serde_json::json!(0)
            && r["wins"] == serde_json::json!(0)),
        "no strategy counter may survive the wipe: {post:?}"
    );
}

#[test]
fn reset_trading_revokes_persisted_strategies_across_restart() {
    // Gitea #285 Option B: reset_trading permanently revokes the target
    // account's strategies in SQLite `account_settings.strategies` so a
    // subsequent boot stays disarmed rather than silently re-arming.
    let dir = reset_audit_dir("reset-revokes-strategies");
    let db_path = dir.join("store.sqlite");
    let audit_path = dir.join("manual-ops.jsonl");
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());

    let db = crate::risk::account_store::AccountRiskDb::open(&db_path).expect("open risk db");
    db.save_setting(
        "default",
        crate::risk::account_store::STRATEGIES_SETTING,
        Some(r#"["late_favorite"]"#),
    )
    .expect("seed strategies");

    let cfg = CoreConfig {
        manual_ops_audit_path: Some(audit_path.to_string_lossy().into_owned()),
        db_path: Some(db_path.clone()),
        trade_log_path: log("trades.jsonl"),
        order_log_path: log("orders.jsonl"),
        position_log_path: log("positions.jsonl"),
        ..CoreConfig::default()
    };
    let mut c = Core::new(cfg.clone());
    c.account_risk_db = Some(db.clone());
    c.accounts
        .set_strategies(
            &crate::model::default_account_id(),
            vec!["late_favorite".into()],
            1,
        )
        .expect("seed in-memory strategies");

    c.reset_trading(&reset_params("RESET"), "uid:t", 3)
        .expect("reset succeeds");

    // 1. Persisted SQLite setting is explicitly revoked to "[]".
    let settings = db.load_settings().expect("load settings");
    let persisted = settings
        .get("default")
        .and_then(|m| m.get(crate::risk::account_store::STRATEGIES_SETTING))
        .map(String::as_str);
    assert_eq!(
        persisted,
        Some("[]"),
        "reset_trading must persist revoked strategies as [] in SQLite"
    );
    // 2. In-memory account book matches SQLite.
    let in_mem = c
        .accounts
        .account(&crate::model::default_account_id())
        .map(|a| a.strategies.clone())
        .unwrap_or_default();
    assert!(
        in_mem.is_empty(),
        "in-memory account strategies must be empty after reset: {in_mem:?}"
    );

    // 3. Simulated restart: a fresh Core reading the same SQLite DB must boot
    //    with 0 strategies armed for `default`.
    let db2 = crate::risk::account_store::AccountRiskDb::open(&db_path).expect("reopen risk db");
    let mut c2 = Core::new(cfg);
    c2.account_risk_db = Some(db2.clone());
    let settings2 = db2.load_settings().expect("reload settings after restart");
    let reloaded = settings2
        .get("default")
        .and_then(|m| m.get(crate::risk::account_store::STRATEGIES_SETTING))
        .map(String::as_str);
    assert_eq!(reloaded, Some("[]"));
    let parsed: Vec<String> = serde_json::from_str(reloaded.unwrap_or("[]")).unwrap();
    c2.accounts
        .set_strategies(&crate::model::default_account_id(), parsed, 4)
        .expect("hydrate strategies on restart");
    let boot_armed = c2
        .apply_account_strategy_assignments_at_boot()
        .expect("boot assignment succeeds");
    assert!(
        boot_armed.is_empty(),
        "restart after reset_trading must keep the account disarmed: {boot_armed:?}"
    );
}

#[test]
fn reset_trading_clears_lifecycle_graveyard_toxic_pauses_and_peak_equity() {
    let dir = reset_audit_dir("reset-clears-lifecycle");
    let db_path = dir.join("store.sqlite");
    let audit_path = dir.join("manual-ops.jsonl");
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());

    let cfg = CoreConfig {
        manual_ops_audit_path: Some(audit_path.to_string_lossy().into_owned()),
        db_path: Some(db_path.clone()),
        trade_log_path: log("trades.jsonl"),
        order_log_path: log("orders.jsonl"),
        position_log_path: log("positions.jsonl"),
        dry_seed_balance: dec!(1000),
        ..CoreConfig::default()
    };
    let mut c = Core::new(cfg.clone());
    c.open_account_risk_db(&db_path).expect("open risk db");

    // Seed retired graveyard entry, toxic pause, and inflated peak equity.
    c.lifecycle_registry.set_operator_override(
        "mined_bleeder",
        crate::lifecycle_gate::OperatorGateOverride {
            force_retire: true,
            reason: Some("test_retire".into()),
            ..Default::default()
        },
    );
    c.lifecycle_registry
        .evaluate_and_apply("mined_bleeder", &[], 1_700_000_000_000);
    c.persist_lifecycle_state();
    assert_eq!(
        c.lifecycle_registry.state_of("mined_bleeder"),
        crate::lifecycle_gate::LifecycleState::Retired
    );
    c.toxic_paused_until_ms
        .insert("reversion_fade_5m_maker".to_string(), 1_700_999_000_000);
    c.account_peak_equity
        .insert("default".to_string(), dec!(5000));

    c.reset_trading(&reset_params("RESET"), "uid:t", 1_700_000_010_000)
        .expect("reset succeeds");

    assert!(c.lifecycle_registry.archived_records().is_empty());
    assert_ne!(
        c.lifecycle_registry.state_of("mined_bleeder"),
        crate::lifecycle_gate::LifecycleState::Retired
    );
    assert!(c.toxic_paused_until_ms.is_empty());
    assert_eq!(c.account_peak_equity.get("default"), Some(&dec!(1000)));

    // Reopen on a fresh Core to confirm cleared graveyard persisted to SQLite.
    let mut c2 = Core::new(cfg);
    c2.open_account_risk_db(&db_path).expect("reopen risk db");
    assert!(c2.lifecycle_registry.archived_records().is_empty());
    assert_ne!(
        c2.lifecycle_registry.state_of("mined_bleeder"),
        crate::lifecycle_gate::LifecycleState::Retired
    );
    assert_eq!(c2.account_peak_equity.get("default"), Some(&dec!(1000)));
}

#[test]
fn multi_account_reset_trading_preserves_global_manual_blacklist_and_toxic_gates() {
    let dir = reset_audit_dir("multi-acct-reset-preserves-blacklist");
    let db_path = dir.join("store.sqlite");
    let audit_path = dir.join("manual-ops.jsonl");
    let log = |name: &str| Some(dir.join(name).to_string_lossy().into_owned());

    let make_account = |id: &str| crate::account::Account {
        id: crate::account::AccountId::from(id),
        name: id.into(),
        market_type: blitzkrieg_market_api::MarketType::Prediction,
        status: crate::account::AccountStatus::Active,
        credential_keys: crate::account::CredentialKeys::default(),
        venue: "polymarket".into(),
        trading_enabled: true,
        strategies: Vec::new(),
        rounds: Vec::new(),
        opening_equity: None,
        updated_at_ms: 0,
    };
    let make_core = || {
        let book = crate::account::AccountLedgers::new(
            vec![make_account("default"), make_account("paper")],
            crate::account::AccountId::from("default"),
        );
        let mut c = Core::with_account_book(
            CoreConfig {
                manual_ops_audit_path: Some(audit_path.to_string_lossy().into_owned()),
                db_path: Some(db_path.clone()),
                trade_log_path: log("trades.jsonl"),
                order_log_path: log("orders.jsonl"),
                position_log_path: log("positions.jsonl"),
                dry_seed_balance: dec!(1000),
                ..CoreConfig::default()
            },
            book,
        );
        c.open_account_risk_db(&db_path).expect("open risk db");
        c
    };

    let mut c = make_core();
    // Seed a global manual graveyard blacklist entry and a toxicity pause.
    c.lifecycle_registry.blacklist_strategy(
        "reversion_fade_5m_maker",
        Some("operator_manual_block"),
        1_700_000_000_000,
    );
    c.persist_lifecycle_state();
    c.toxic_paused_until_ms
        .insert("obi_pressure_5m_maker".to_string(), 1_700_999_000_000);
    assert!(
        c.lifecycle_registry
            .is_blocked_by_graveyard("reversion_fade_5m_maker")
    );

    // 1. Reset secondary account "paper" while recent_verified_trades is empty.
    c.reset_trading(
        &crate::schema::ResetTradingParams {
            confirm: "RESET".into(),
            reason: Some("paper reset".into()),
            account_id: Some("paper".into()),
        },
        "uid:t",
        1_700_000_010_000,
    )
    .expect("paper reset succeeds");
    assert!(
        c.lifecycle_registry
            .is_blocked_by_graveyard("reversion_fade_5m_maker"),
        "resetting paper must not clear global manual blacklist"
    );
    assert_eq!(c.lifecycle_registry.archived_records().len(), 1);
    assert!(
        c.toxic_paused_until_ms
            .contains_key("obi_pressure_5m_maker"),
        "resetting paper must not clear global toxicity pause"
    );

    // 2. Reset "default" in a multi-account core: sibling account "paper" still
    // shares the global lifecycle registry, so global manual blacklists stay intact.
    c.reset_trading(
        &crate::schema::ResetTradingParams {
            confirm: "RESET".into(),
            reason: Some("default reset".into()),
            account_id: Some("default".into()),
        },
        "uid:t",
        1_700_000_020_000,
    )
    .expect("default reset succeeds");
    assert!(
        c.lifecycle_registry
            .is_blocked_by_graveyard("reversion_fade_5m_maker"),
        "resetting default in a multi-account core must preserve global manual blacklist"
    );
    assert_eq!(c.lifecycle_registry.archived_records().len(), 1);
    assert!(
        c.toxic_paused_until_ms
            .contains_key("obi_pressure_5m_maker")
    );

    // 3. Reopen from SQLite to verify the persisted global blacklist survived both resets.
    let c2 = make_core();
    assert!(
        c2.lifecycle_registry
            .is_blocked_by_graveyard("reversion_fade_5m_maker")
    );
    assert_eq!(c2.lifecycle_registry.archived_records().len(), 1);
    drop(c);
    drop(c2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn boot_db_overlay_heals_legacy_builtin_graveyard_retirements() {
    let dir = reset_audit_dir("boot-heal-graveyard");
    let db_path = dir.join("store.sqlite");
    let db = crate::risk::account_store::AccountRiskDb::open(&db_path).expect("open risk db");

    let mut reg = crate::lifecycle_gate::StrategyLifecycleRegistry::default();
    let bad_trades: Vec<crate::trade::TradeRecord> = (0..40)
        .map(|i| crate::trade::TradeRecord {
            id: format!("t-{i}"),
            strategy: "ask_exhaustion_5m_maker".to_string(),
            asset: "BTC".to_string(),
            direction: "UP".to_string(),
            token_id: format!("tok-{i}"),
            condition_id: format!("cond-{i}"),
            account_id: crate::model::default_account_id(),
            entry_price: dec!(0.50),
            exit_price: dec!(0.35),
            shares: dec!(10),
            cost_usd: dec!(5),
            gross_pnl_usd: dec!(-1.50),
            entry_fee_pct: Decimal::ZERO,
            exit_fee_pct: Decimal::ZERO,
            fees_usd: Decimal::ZERO,
            net_pnl_usd: dec!(-1.50),
            net_pnl_pct: dec!(-30),
            hold_time_sec: 30,
            entry_time: 1_700_000_000_000 + i * 300_000,
            exit_time: 1_700_000_030_000 + i * 300_000,
            exit_reason: "stop_loss".to_string(),
            was_maker_entry: true,
            was_maker_exit: true,
            market_price_at_entry: dec!(0.50),
            market_price_at_exit: dec!(0.35),
            high_pnl_pct: Decimal::ZERO,
            low_pnl_pct: dec!(-30),
            venue: "polymarket".to_string(),
            source: "live".to_string(),
            original_fallback_price: None,
            price_source: "gamma".to_string(),
        })
        .collect();
    let mined_trades: Vec<crate::trade::TradeRecord> = bad_trades
        .iter()
        .cloned()
        .map(|mut t| {
            t.strategy = "mined_bad_v1".to_string();
            t
        })
        .collect();
    reg.evaluate_and_apply("ask_exhaustion_5m_maker", &bad_trades, 1_700_050_000_000);
    reg.evaluate_and_apply("mined_bad_v1", &mined_trades, 1_700_050_000_000);
    let mut legacy_state = reg.export_persistence_state();
    // Simulate historical duplicate archive rows from repeated restarts.
    let mut dup = legacy_state.archived[0].clone();
    dup.retired_at_ms += 60_000;
    legacy_state.archived.push(dup);
    let raw = serde_json::to_string(&legacy_state).expect("serialize legacy state");
    db.save_setting(
        "default",
        crate::lifecycle_gate::LIFECYCLE_PERSISTENCE_SETTING,
        Some(&raw),
    )
    .expect("seed legacy graveyard");

    let mut core = Core::new(CoreConfig {
        db_path: Some(db_path.clone()),
        ..CoreConfig::default()
    });
    core.open_account_risk_db(&db_path).expect("open risk db");

    // Canonical built-in is healed; mined strategy remains buried; duplicates cleaned.
    assert_ne!(
        core.lifecycle_registry.state_of("ask_exhaustion_5m_maker"),
        crate::lifecycle_gate::LifecycleState::Retired
    );
    assert_eq!(
        core.lifecycle_registry
            .active_size_scale("ask_exhaustion_5m_maker"),
        Decimal::ONE
    );
    assert_eq!(
        core.lifecycle_registry.state_of("mined_bad_v1"),
        crate::lifecycle_gate::LifecycleState::Retired
    );
    assert_eq!(core.lifecycle_registry.archived_records().len(), 1);
    assert_eq!(
        core.lifecycle_registry.archived_records()[0].strategy,
        "mined_bad_v1"
    );

    // Persisted SQLite setting is cleaned on disk as well.
    let saved = db.load_settings().expect("load settings");
    let persisted_raw = saved
        .get("default")
        .and_then(|m| m.get(crate::lifecycle_gate::LIFECYCLE_PERSISTENCE_SETTING))
        .expect("persisted graveyard row");
    let persisted: crate::lifecycle_gate::LifecyclePersistenceState =
        serde_json::from_str(persisted_raw).expect("parse cleaned state");
    assert_eq!(persisted.archived.len(), 1);
    assert_eq!(persisted.archived[0].strategy, "mined_bad_v1");
}
