//! Integration verification for the 4 orthogonal ordinary Lua alpha strategies:
//! - `btc_lead_lag_5m_taker`: cross-asset BTC-to-altcoin lead-lag spillover
//! - `vol_squeeze_5m_maker`: volatility compression-to-expansion breakout
//! - `beta_diverge_5m_maker`: cross-asset idiosyncratic relative-strength divergence
//! - `thin_bid_rebound_5m_maker`: bid-wall defended discounted rebound under thin-book stress

use std::collections::HashMap;
use std::path::PathBuf;

use blitzkrieg_core::model::{CryptoMarket, OrderbookSnapshot, default_account_id};
use blitzkrieg_core::strategies::{EngineStrategy, HeldPosition, StrategyCtx};
use blitzkrieg_core::strategy_engine::lua_loader::{LuaEngineAdapter, load_lua_package};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const SLOT: i64 = 5_700_000;
const BASE_MS: i64 = SLOT * 300_000;

fn strategy_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../user_layer/strategies_lua")
        .join(name)
}

fn load_adapter(name: &str) -> LuaEngineAdapter {
    let loaded = load_lua_package(&strategy_dir(name))
        .unwrap_or_else(|e| panic!("failed to load Lua strategy `{name}`: {e}"));
    LuaEngineAdapter::new(loaded.strategy, loaded.tunables)
}

fn make_market(asset: &str, expires_at_ms: i64) -> CryptoMarket {
    let lo = asset.to_ascii_lowercase();
    CryptoMarket {
        asset: asset.to_string(),
        condition_id: format!("cond-{lo}"),
        question_id: format!("q-{lo}"),
        up_token_id: format!("tok-{lo}-up"),
        down_token_id: format!("tok-{lo}-down"),
        up_price: dec!(0.50),
        down_price: dec!(0.50),
        expires_at_ms,
        round_slot: SLOT,
        round_duration_sec: 300,
        archive_verdict: false,
        venue: String::new(),
        neg_risk: false,
        question: format!("{asset} 5m up or down"),
    }
}

fn make_book(
    token: &str,
    bid: Decimal,
    ask: Decimal,
    bid_sz: Decimal,
    ask_sz: Decimal,
    ts: i64,
) -> OrderbookSnapshot {
    OrderbookSnapshot::from_levels(
        token.to_string(),
        vec![(bid, bid_sz)],
        vec![(ask, ask_sz)],
        ts,
    )
}

fn all_four_markets(expires_at_ms: i64) -> Vec<CryptoMarket> {
    vec![
        make_market("BTC", expires_at_ms),
        make_market("ETH", expires_at_ms),
        make_market("SOL", expires_at_ms),
        make_market("XRP", expires_at_ms),
    ]
}

fn feed_books(a: &mut LuaEngineAdapter, books: &HashMap<String, OrderbookSnapshot>, ts: i64) {
    for (tok, snap) in books {
        a.on_book(tok, snap, ts);
    }
}

#[test]
fn btc_lead_lag_fires_only_on_lagging_altcoin_and_triggers_thesis_death_on_btc_reversal() {
    let mut a = load_adapter("btc_lead_lag_5m_taker");
    let exp = BASE_MS + 300_000;
    let markets = all_four_markets(exp);
    a.on_round(SLOT, 200, BASE_MS + 100_000);

    let mut books = HashMap::new();
    for m in &markets {
        books.insert(
            m.up_token_id.clone(),
            make_book(
                &m.up_token_id,
                dec!(0.49),
                dec!(0.50),
                dec!(300),
                dec!(300),
                BASE_MS + 100_000,
            ),
        );
        books.insert(
            m.down_token_id.clone(),
            make_book(
                &m.down_token_id,
                dec!(0.49),
                dec!(0.50),
                dec!(300),
                dec!(300),
                BASE_MS + 100_000,
            ),
        );
    }

    // Warm up 10s of flat spot across BTC, ETH, SOL, XRP.
    for sec in 0..=8 {
        let ts = BASE_MS + 100_000 + sec * 1_000;
        a.on_spot("BTC:RAW", dec!(60000), ts);
        a.on_spot("ETH:RAW", dec!(3000), ts);
        a.on_spot("SOL:RAW", dec!(150), ts);
        a.on_spot("XRP:RAW", dec!(2.00), ts);
        feed_books(&mut a, &books, ts);
        let fresh = |t: &str| books.get(t).cloned();
        let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 200 - sec, ts, &fresh));
        assert!(cands.is_empty(), "flat spot must not fire at sec {sec}");
    }

    // BTC surges +15 bps (+90 USD) with sharp 3s burst; ETH stays flat (lagging),
    // SOL already caught up (+14 bps), XRP flat.
    let ts_fire = BASE_MS + 110_000;
    a.on_spot("BTC:RAW", dec!(60030), ts_fire - 2_000);
    a.on_spot("BTC:RAW", dec!(60090), ts_fire); // +15 bps over 10s, +10 bps over 2s
    a.on_spot("ETH:RAW", dec!(3000.3), ts_fire); // +1 bps (lags by 14 bps)
    a.on_spot("SOL:RAW", dec!(150.21), ts_fire); // +14 bps (already caught up!)
    a.on_spot("XRP:RAW", dec!(2.0002), ts_fire); // +1 bps (lags by 14 bps)
    feed_books(&mut a, &books, ts_fire);

    let fresh = |t: &str| books.get(t).cloned();
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 190, ts_fire, &fresh));
    let fired_tokens: Vec<&str> = cands.iter().map(|c| c.token_id.as_str()).collect();
    assert!(
        !fired_tokens.contains(&"tok-btc-up"),
        "BTC itself must never be traded by btc_lead_lag"
    );
    assert!(
        !fired_tokens.contains(&"tok-sol-up"),
        "SOL already caught up (+14 bps) so must not fire"
    );
    assert!(
        fired_tokens.contains(&"tok-eth-up") && fired_tokens.contains(&"tok-xrp-up"),
        "expected lagging ETH and XRP UP entries, got: {fired_tokens:?}"
    );

    // Thesis death: BTC reverses sharply (-10 bps over 10s, -5 bps over 5s).
    let held = vec![HeldPosition {
        strategy: "btc_lead_lag_5m_taker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-eth".into(),
        token_id: "tok-eth-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.50".into(),
        round_slot: SLOT,
    }];
    let ts_rev = ts_fire + 5_000;
    a.on_spot("BTC:RAW", dec!(59950), ts_rev);
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 185, ts_rev, &fresh).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-eth-up"),
        "BTC reversal must trigger thesis_death_exit on held ETH UP: {exits:?}"
    );
}

#[test]
fn vol_squeeze_fires_on_coil_breakout_stays_silent_in_chop_and_honors_thesis_death() {
    let mut a = load_adapter("vol_squeeze_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = vec![make_market("BTC", exp), make_market("ETH", exp)];
    a.on_round(SLOT, 220, BASE_MS + 80_000);

    let mut books = HashMap::new();
    for m in &markets {
        books.insert(
            m.up_token_id.clone(),
            make_book(
                &m.up_token_id,
                dec!(0.57),
                dec!(0.58),
                dec!(300),
                dec!(300),
                BASE_MS + 80_000,
            ),
        );
        books.insert(
            m.down_token_id.clone(),
            make_book(
                &m.down_token_id,
                dec!(0.41),
                dec!(0.42),
                dec!(300),
                dec!(300),
                BASE_MS + 80_000,
            ),
        );
    }

    // 40s tight coil on BTC (range ~2 bps <= 7 bps), vs choppy 20 bps range on ETH (> 7 bps).
    for step in 0..16 {
        let ts = BASE_MS + 80_000 + step * 2_500;
        let btc_px = if step % 2 == 0 {
            dec!(60000)
        } else {
            dec!(60010)
        }; // 1.7 bps range
        let eth_px = if step % 2 == 0 {
            dec!(3000)
        } else {
            dec!(3006)
        }; // 20 bps chop
        a.on_spot("BTC:RAW", btc_px, ts);
        a.on_spot("ETH:RAW", eth_px, ts);
        feed_books(&mut a, &books, ts);
        let fresh = |t: &str| books.get(t).cloned();
        let cands = a.find_candidates(&StrategyCtx::new(
            &markets,
            SLOT,
            220 - step * 2,
            ts,
            &fresh,
        ));
        assert!(
            cands.is_empty(),
            "must remain silent during coil at step {step}"
        );
    }

    // Breakout: both BTC and ETH jump +8 bps past prior 40s high.
    // Only coiled BTC should fire; already-choppy ETH must stay silent!
    let ts_brk = BASE_MS + 125_000;
    a.on_spot("BTC:RAW", dec!(60060), ts_brk); // +8.3 bps above 60010 coil high
    a.on_spot("ETH:RAW", dec!(3009), ts_brk); // +10 bps above 3006, but coil_range was 20 bps
    feed_books(&mut a, &books, ts_brk);
    let fresh = |t: &str| books.get(t).cloned();
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 175, ts_brk, &fresh));
    assert_eq!(cands.len(), 1, "only coiled BTC should fire: {cands:?}");
    assert_eq!(cands[0].token_id, "tok-btc-up");

    // False breakout reversal -> thesis death.
    let held = vec![HeldPosition {
        strategy: "vol_squeeze_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-btc".into(),
        token_id: "tok-btc-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.58".into(),
        round_slot: SLOT,
    }];
    let ts_fail = ts_brk + 4_000;
    a.on_spot("BTC:RAW", dec!(59960), ts_fail); // -16.6 bps crash
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 171, ts_fail, &fresh).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-btc-up"),
        "false breakout must trigger thesis_death_exit: {exits:?}"
    );
}

#[test]
fn beta_diverge_fires_on_idiosyncratic_move_and_stays_silent_on_correlated_basket_rally() {
    let mut a = load_adapter("beta_diverge_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = all_four_markets(exp);
    a.on_round(SLOT, 210, BASE_MS + 90_000);

    let mut books = HashMap::new();
    for m in &markets {
        books.insert(
            m.up_token_id.clone(),
            make_book(
                &m.up_token_id,
                dec!(0.59),
                dec!(0.60),
                dec!(300),
                dec!(300),
                BASE_MS + 90_000,
            ),
        );
        books.insert(
            m.down_token_id.clone(),
            make_book(
                &m.down_token_id,
                dec!(0.39),
                dec!(0.40),
                dec!(300),
                dec!(300),
                BASE_MS + 90_000,
            ),
        );
    }

    // Seed baseline across all 4 assets.
    for sec in [0, 10, 20] {
        let ts = BASE_MS + 90_000 + sec * 1_000;
        a.on_spot("BTC:RAW", dec!(60000), ts);
        a.on_spot("ETH:RAW", dec!(3000), ts);
        a.on_spot("SOL:RAW", dec!(150), ts);
        a.on_spot("XRP:RAW", dec!(2.00), ts);
        feed_books(&mut a, &books, ts);
        let fresh = |t: &str| books.get(t).cloned();
        let _ = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 210 - sec, ts, &fresh));
    }

    // Scenario A: Correlated 4-coin rally (+18 bps everywhere) -> median = +18 bps > 6 bps -> MUST STAY SILENT!
    let ts_corr = BASE_MS + 115_000;
    a.on_spot("BTC:RAW", dec!(60108), ts_corr);
    a.on_spot("ETH:RAW", dec!(3005.4), ts_corr);
    a.on_spot("SOL:RAW", dec!(150.27), ts_corr);
    a.on_spot("XRP:RAW", dec!(2.0036), ts_corr);
    feed_books(&mut a, &books, ts_corr);
    let fresh = |t: &str| books.get(t).cloned();
    let cands_corr = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 185, ts_corr, &fresh));
    assert!(
        cands_corr.is_empty(),
        "correlated 4-coin rally must NOT trigger beta_diverge: {cands_corr:?}"
    );

    // Scenario B: Reset on new slot; basket stays flat (median ~0 bps) while SOL surges +20 bps alone!
    let slot2 = SLOT + 1;
    let base2 = slot2 * 300_000;
    let markets2 = all_four_markets(base2 + 300_000);
    a.on_round(slot2, 210, base2 + 90_000);
    for sec in [0, 10, 20] {
        let ts = base2 + 90_000 + sec * 1_000;
        a.on_spot("BTC:RAW", dec!(60000), ts);
        a.on_spot("ETH:RAW", dec!(3000), ts);
        a.on_spot("SOL:RAW", dec!(150), ts);
        a.on_spot("XRP:RAW", dec!(2.00), ts);
        feed_books(&mut a, &books, ts);
        let _ = a.find_candidates(&StrategyCtx::new(&markets2, slot2, 210 - sec, ts, &fresh));
    }
    let ts_idio = base2 + 115_000;
    a.on_spot("BTC:RAW", dec!(60006), ts_idio); // +1 bps
    a.on_spot("ETH:RAW", dec!(3000.3), ts_idio); // +1 bps
    a.on_spot("SOL:RAW", dec!(150.30), ts_idio); // +20 bps idiosyncratic!
    a.on_spot("XRP:RAW", dec!(2.0002), ts_idio); // +1 bps
    feed_books(&mut a, &books, ts_idio);
    let cands_idio = a.find_candidates(&StrategyCtx::new(&markets2, slot2, 185, ts_idio, &fresh));
    assert_eq!(
        cands_idio.len(),
        1,
        "only idiosyncratic SOL should fire: {cands_idio:?}"
    );
    assert_eq!(cands_idio[0].token_id, "tok-sol-up");

    // Thesis death: SOL idiosyncratic residual flips negative while basket stays flat.
    let held = vec![HeldPosition {
        strategy: "beta_diverge_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-sol".into(),
        token_id: "tok-sol-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.60".into(),
        round_slot: slot2,
    }];
    let ts_rev = ts_idio + 4_000;
    a.on_spot("BTC:RAW", dec!(60006), ts_rev);
    a.on_spot("ETH:RAW", dec!(3000.3), ts_rev);
    a.on_spot("SOL:RAW", dec!(149.75), ts_rev); // drops -16.7 bps vs baseline
    a.on_spot("XRP:RAW", dec!(2.0002), ts_rev);
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets2, slot2, 181, ts_rev, &fresh).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-sol-up"),
        "idiosyncratic reversal must trigger thesis_death_exit: {exits:?}"
    );
}

#[test]
fn thin_bid_rebound_fires_on_bid_support_dip_and_honors_thesis_death() {
    let mut a = load_adapter("thin_bid_rebound_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = vec![make_market("ETH", exp)];
    a.on_round(SLOT, 200, BASE_MS + 100_000);

    // Seed 3 ticks with flat spot and balanced book (OBI = 0 < 0.30).
    for sec in 0..=2 {
        let ts = BASE_MS + 100_000 + sec * 1_000;
        a.on_spot("ETH:RAW", dec!(3000), ts);
        let mut books = HashMap::new();
        books.insert(
            "tok-eth-up".to_string(),
            make_book(
                "tok-eth-up",
                dec!(0.44),
                dec!(0.45),
                dec!(200),
                dec!(200),
                ts,
            ),
        );
        books.insert(
            "tok-eth-down".to_string(),
            make_book(
                "tok-eth-down",
                dec!(0.54),
                dec!(0.55),
                dec!(200),
                dec!(200),
                ts,
            ),
        );
        feed_books(&mut a, &books, ts);
        let fresh = |t: &str| books.get(t).cloned();
        let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 200 - sec, ts, &fresh));
        assert!(
            cands.is_empty(),
            "flat spot & balanced OBI must not fire at sec {sec}"
        );
    }

    // Discounted 0.44 bid with strong bid wall (240 >= 200), light ask (80 <= 140, OBI = 0.50 >= 0.40),
    // and +7.0 bps 5s spot rebound (with 15s spot stabilized >= -2 bps).
    let ts_reb = BASE_MS + 104_000;
    a.on_spot("ETH:RAW", dec!(3002.1), ts_reb);
    let mut books_reb = HashMap::new();
    books_reb.insert(
        "tok-eth-up".to_string(),
        make_book(
            "tok-eth-up",
            dec!(0.44),
            dec!(0.45),
            dec!(240),
            dec!(80),
            ts_reb,
        ),
    );
    books_reb.insert(
        "tok-eth-down".to_string(),
        make_book(
            "tok-eth-down",
            dec!(0.54),
            dec!(0.55),
            dec!(200),
            dec!(200),
            ts_reb,
        ),
    );
    feed_books(&mut a, &books_reb, ts_reb);
    let fresh_reb = |t: &str| books_reb.get(t).cloned();
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 196, ts_reb, &fresh_reb));
    assert_eq!(
        cands.len(),
        1,
        "bid-supported thin-ask rebound must fire ETH UP: {cands:?}"
    );
    assert_eq!(cands[0].token_id, "tok-eth-up");
    assert_eq!(
        cands[0].price,
        dec!(0.44),
        "thin_bid_rebound must post passive Maker quote at best_bid (< best_ask)"
    );

    // Take-profit exit: best_bid >= entry_price + 0.10 triggers take_profit_rebound.
    let held = vec![HeldPosition {
        strategy: "thin_bid_rebound_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-eth".into(),
        token_id: "tok-eth-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.44".into(),
        round_slot: SLOT,
    }];
    let ts_tp = ts_reb + 2_000;
    let mut books_tp = books_reb.clone();
    books_tp.insert(
        "tok-eth-up".to_string(),
        make_book(
            "tok-eth-up",
            dec!(0.55),
            dec!(0.56),
            dec!(240),
            dec!(80),
            ts_tp,
        ),
    );
    feed_books(&mut a, &books_tp, ts_tp);
    let fresh_tp = |t: &str| books_tp.get(t).cloned();
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 194, ts_tp, &fresh_tp).with_positions(&held),
    );
    let tp_exits = a.take_exit_intents();
    assert!(
        tp_exits
            .iter()
            .any(|e| e.reason == "take_profit_rebound" && e.token_id == "tok-eth-up"),
        "+11c bid rebound must trigger take_profit_rebound: {tp_exits:?}"
    );

    // Thesis death: 10s spot <= -6 bps and 5s spot <= -3.5 bps.
    let ts_rev = ts_tp + 3_000;
    a.on_spot("ETH:RAW", dec!(2997.0), ts_rev);
    feed_books(&mut a, &books_reb, ts_rev);
    let fresh_rev = |t: &str| books_reb.get(t).cloned();
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 191, ts_rev, &fresh_rev).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-eth-up"),
        "spot selloff must trigger thesis_death_exit: {exits:?}"
    );
}
#[test]
fn trend_pullback_fires_on_confirmed_trend_dip_and_honors_thesis_death() {
    let mut a = load_adapter("trend_pullback_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = vec![make_market("BTC", exp)];
    a.on_round(SLOT, 220, BASE_MS + 80_000);

    let mut peak_books = HashMap::new();
    peak_books.insert(
        "tok-btc-up".to_string(),
        make_book(
            "tok-btc-up",
            dec!(0.72),
            dec!(0.73),
            dec!(300),
            dec!(300),
            BASE_MS + 80_000,
        ),
    );
    peak_books.insert(
        "tok-btc-down".to_string(),
        make_book(
            "tok-btc-down",
            dec!(0.27),
            dec!(0.28),
            dec!(300),
            dec!(300),
            BASE_MS + 80_000,
        ),
    );
    for step in 0..8 {
        let ts = BASE_MS + 80_000 + step * 5_000;
        let px = dec!(60000) + Decimal::from(step) * dec!(15);
        a.on_spot("BTC:RAW", px, ts);
        feed_books(&mut a, &peak_books, ts);
        let fresh = |t: &str| peak_books.get(t).cloned();
        let cands = a.find_candidates(&StrategyCtx::new(
            &markets,
            SLOT,
            220 - step * 5,
            ts,
            &fresh,
        ));
        assert!(
            cands.is_empty(),
            "must wait for >= 3c pullback from peak bid at step {step}"
        );
    }

    let ts_dip = BASE_MS + 120_000;
    a.on_spot("BTC:RAW", dec!(60105), ts_dip);
    let mut dip_books = HashMap::new();
    dip_books.insert(
        "tok-btc-up".to_string(),
        make_book(
            "tok-btc-up",
            dec!(0.68),
            dec!(0.69),
            dec!(300),
            dec!(300),
            ts_dip,
        ),
    );
    dip_books.insert(
        "tok-btc-down".to_string(),
        make_book(
            "tok-btc-down",
            dec!(0.31),
            dec!(0.32),
            dec!(300),
            dec!(300),
            ts_dip,
        ),
    );
    feed_books(&mut a, &dip_books, ts_dip);
    let fresh_dip = |t: &str| dip_books.get(t).cloned();
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 180, ts_dip, &fresh_dip));
    assert_eq!(cands.len(), 1, "trend pullback must fire BTC UP: {cands:?}");
    assert_eq!(cands[0].token_id, "tok-btc-up");

    let held = vec![HeldPosition {
        strategy: "trend_pullback_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-btc".into(),
        token_id: "tok-btc-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.69".into(),
        round_slot: SLOT,
    }];
    let ts_rev = ts_dip + 4_000;
    a.on_spot("BTC:RAW", dec!(60040), ts_rev);
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 176, ts_rev, &fresh_dip).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-btc-up"),
        "trend break must trigger thesis_death_exit: {exits:?}"
    );
}

#[test]
fn range_snap_fires_on_chop_snapback_and_honors_thesis_death_on_breakout() {
    let mut a = load_adapter("range_snap_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = vec![make_market("SOL", exp)];
    a.on_round(SLOT, 200, BASE_MS + 100_000);

    let mut books = HashMap::new();
    books.insert(
        "tok-sol-up".to_string(),
        make_book(
            "tok-sol-up",
            dec!(0.40),
            dec!(0.41),
            dec!(300),
            dec!(200),
            BASE_MS + 100_000,
        ),
    );
    books.insert(
        "tok-sol-down".to_string(),
        make_book(
            "tok-sol-down",
            dec!(0.58),
            dec!(0.59),
            dec!(300),
            dec!(300),
            BASE_MS + 100_000,
        ),
    );

    let path = [dec!(150.00), dec!(150.06), dec!(149.90), dec!(149.94)];
    for (i, px) in path.iter().enumerate() {
        let ts = BASE_MS + 100_000 + (i as i64) * 4_000;
        a.on_spot("SOL:RAW", *px, ts);
        feed_books(&mut a, &books, ts);
        let fresh = |t: &str| books.get(t).cloned();
        let _ = a.find_candidates(&StrategyCtx::new(
            &markets,
            SLOT,
            200 - (i as i64) * 4,
            ts,
            &fresh,
        ));
    }

    // +8.0 bps 10s snapback + +5.3 bps 5s follow-through + OBI 0.20 >= 0.10.
    let ts_snap = BASE_MS + 116_000;
    a.on_spot("SOL:RAW", dec!(150.02), ts_snap);
    feed_books(&mut a, &books, ts_snap);
    let fresh = |t: &str| books.get(t).cloned();
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 184, ts_snap, &fresh));
    assert_eq!(cands.len(), 1, "range snapback must fire SOL UP: {cands:?}");
    assert_eq!(cands[0].token_id, "tok-sol-up");
    assert_eq!(
        cands[0].price,
        dec!(0.40),
        "range_snap must post passive Maker quote at best_bid (< best_ask)"
    );

    let held = vec![HeldPosition {
        strategy: "range_snap_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-sol".into(),
        token_id: "tok-sol-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.40".into(),
        round_slot: SLOT,
    }];

    // Take-profit exit: best_bid >= entry_price + 0.10 triggers take_profit_range_snap.
    let ts_tp = ts_snap + 2_000;
    let mut books_tp = books.clone();
    books_tp.insert(
        "tok-sol-up".to_string(),
        make_book(
            "tok-sol-up",
            dec!(0.51),
            dec!(0.52),
            dec!(300),
            dec!(200),
            ts_tp,
        ),
    );
    feed_books(&mut a, &books_tp, ts_tp);
    let fresh_tp = |t: &str| books_tp.get(t).cloned();
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 182, ts_tp, &fresh_tp).with_positions(&held),
    );
    let tp_exits = a.take_exit_intents();
    assert!(
        tp_exits
            .iter()
            .any(|e| e.reason == "take_profit_range_snap" && e.token_id == "tok-sol-up"),
        "+11c bid snapback must trigger take_profit_range_snap: {tp_exits:?}"
    );

    // Thesis death: range breakout against held leg (<= -8 bps vs open and <= -4 bps 10s).
    let ts_brk = ts_tp + 3_000;
    a.on_spot("SOL:RAW", dec!(149.75), ts_brk);
    feed_books(&mut a, &books, ts_brk);
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 179, ts_brk, &fresh).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-sol-up"),
        "range breakout must trigger thesis_death_exit: {exits:?}"
    );
}

#[test]
fn late_drift_fires_on_calm_steady_drift_in_window_and_honors_thesis_death() {
    let mut a = load_adapter("late_drift_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = vec![make_market("ETH", exp)];
    a.on_round(SLOT, 200, BASE_MS + 100_000);

    let mut books = HashMap::new();
    books.insert(
        "tok-eth-up".to_string(),
        make_book(
            "tok-eth-up",
            dec!(0.71),
            dec!(0.72),
            dec!(300),
            dec!(300),
            BASE_MS + 100_000,
        ),
    );
    books.insert(
        "tok-eth-down".to_string(),
        make_book(
            "tok-eth-down",
            dec!(0.28),
            dec!(0.29),
            dec!(300),
            dec!(300),
            BASE_MS + 100_000,
        ),
    );

    let mut fired_tokens = Vec::new();
    for step in 0..=10 {
        let ts = BASE_MS + 100_000 + step * 10_000;
        let px = dec!(3000) + Decimal::from(step) * dec!(0.30);
        a.on_spot("ETH:RAW", px, ts);
        feed_books(&mut a, &books, ts);
        let fresh = |t: &str| books.get(t).cloned();
        let tl = 200 - step * 10;
        let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, tl, ts, &fresh));
        if tl > 135 {
            assert!(
                cands.is_empty(),
                "must not fire before 135s late-mid window (tl={tl})"
            );
        } else {
            for c in cands {
                fired_tokens.push(c.token_id);
            }
        }
    }
    assert_eq!(
        fired_tokens,
        vec!["tok-eth-up".to_string()],
        "expected exactly one late_drift ETH UP entry inside 45..135s window"
    );

    let held = vec![HeldPosition {
        strategy: "late_drift_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-eth".into(),
        token_id: "tok-eth-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.72".into(),
        round_slot: SLOT,
    }];
    let ts_rev = BASE_MS + 205_000;
    a.on_spot("ETH:RAW", dec!(3000.2), ts_rev);
    let fresh = |t: &str| books.get(t).cloned();
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 95, ts_rev, &fresh).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-eth-up"),
        "abrupt reversal must trigger thesis_death_exit: {exits:?}"
    );
}
