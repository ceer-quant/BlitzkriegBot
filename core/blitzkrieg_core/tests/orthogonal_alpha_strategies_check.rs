//! Integration verification for the retained orthogonal Lua alpha strategies:
//! - `vol_squeeze_5m_maker`: volatility compression-to-expansion breakout
//! - `beta_diverge_5m_maker`: cross-asset idiosyncratic relative-strength divergence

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
fn btc_anchor_lag_fires_on_lagging_alt_stays_silent_on_btc_and_honors_thesis_death() {
    let mut a = load_adapter("btc_anchor_lag_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = all_four_markets(exp);
    a.on_round(SLOT, 200, BASE_MS + 100_000);

    let mut books = HashMap::new();
    for m in &markets {
        books.insert(
            m.up_token_id.clone(),
            make_book(
                &m.up_token_id,
                dec!(0.54),
                dec!(0.55),
                dec!(300),
                dec!(300),
                BASE_MS + 100_000,
            ),
        );
        books.insert(
            m.down_token_id.clone(),
            make_book(
                &m.down_token_id,
                dec!(0.44),
                dec!(0.45),
                dec!(300),
                dec!(300),
                BASE_MS + 100_000,
            ),
        );
    }

    let fresh = |t: &str| books.get(t).cloned();

    // Seed 15s flat baseline across all 4 assets.
    for sec in [0, 5, 10] {
        let ts = BASE_MS + 100_000 + sec * 1_000;
        a.on_spot("BTC:RAW", dec!(60000), ts);
        a.on_spot("ETH:RAW", dec!(3000), ts);
        a.on_spot("SOL:RAW", dec!(150), ts);
        a.on_spot("XRP:RAW", dec!(2.00), ts);
        feed_books(&mut a, &books, ts);
        let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 200 - sec, ts, &fresh));
        assert!(cands.is_empty(), "flat baseline must not fire");
    }

    // BTC surges +12 bps (60000 -> 60072).
    // ETH already caught up (+10 bps -> lag_gap = 2 bps < 6 bps -> skip).
    // SOL lags (+2 bps, r5 >= 0 -> lag_gap = 10 bps >= 6 bps -> FIRE).
    // XRP drops (-3 bps -> r5 < 0 adverse -> skip).
    // BTC itself is the anchor and must never be traded.
    let ts_fire = BASE_MS + 114_000;
    a.on_spot("BTC:RAW", dec!(60072), ts_fire); // +12 bps
    a.on_spot("ETH:RAW", dec!(3003.0), ts_fire); // +10 bps (caught up)
    a.on_spot("SOL:RAW", dec!(150.03), ts_fire); // +2 bps (lagging, non-adverse)
    a.on_spot("XRP:RAW", dec!(1.9994), ts_fire); // -3 bps (adverse 5s)
    feed_books(&mut a, &books, ts_fire);
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 186, ts_fire, &fresh));
    assert_eq!(cands.len(), 1, "only lagging SOL should fire: {cands:?}");
    assert_eq!(cands[0].token_id, "tok-sol-up");

    // Thesis death: BTC reverses decisively (r15 <= -8 bps and r5 <= -3 bps).
    let held = vec![HeldPosition {
        strategy: "btc_anchor_lag_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-sol".into(),
        token_id: "tok-sol-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.55".into(),
        round_slot: SLOT,
    }];
    let ts_rev = ts_fire + 4_000;
    a.on_spot("BTC:RAW", dec!(59940), ts_rev); // -10 bps vs 60000 and -22 bps vs 60072
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 182, ts_rev, &fresh).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-sol-up"),
        "BTC anchor reversal must trigger thesis_death_exit: {exits:?}"
    );
}

#[test]
fn ask_exhaustion_fires_on_thin_ask_absorption_skips_extreme_obi_and_honors_thesis_death() {
    let mut a = load_adapter("ask_exhaustion_5m_maker");
    let exp = BASE_MS + 300_000;
    let markets = vec![make_market("BTC", exp), make_market("SOL", exp)];
    a.on_round(SLOT, 180, BASE_MS + 120_000);

    let mut books = HashMap::new();
    // BTC UP: thin ask (60 <= 80), solid bid (260 >= 200), OBI = 200/320 = 0.625 in [0.35, 0.85) -> QUALIFIES
    books.insert(
        "tok-btc-up".to_string(),
        make_book(
            "tok-btc-up",
            dec!(0.53),
            dec!(0.54),
            dec!(260),
            dec!(60),
            BASE_MS + 120_000,
        ),
    );
    books.insert(
        "tok-btc-down".to_string(),
        make_book(
            "tok-btc-down",
            dec!(0.45),
            dec!(0.46),
            dec!(200),
            dec!(200),
            BASE_MS + 120_000,
        ),
    );
    // SOL UP: extreme OBI = (500-20)/520 = 0.923 >= 0.85 (belongs to obi_pressure, NOT ask_exhaustion) -> SKIP
    books.insert(
        "tok-sol-up".to_string(),
        make_book(
            "tok-sol-up",
            dec!(0.53),
            dec!(0.54),
            dec!(500),
            dec!(20),
            BASE_MS + 120_000,
        ),
    );
    books.insert(
        "tok-sol-down".to_string(),
        make_book(
            "tok-sol-down",
            dec!(0.45),
            dec!(0.46),
            dec!(200),
            dec!(200),
            BASE_MS + 120_000,
        ),
    );

    // Seed 10s favorable spot drift (+4 bps over 10s, +2 bps over 5s) for both BTC and SOL.
    let fresh_init = |t: &str| books.get(t).cloned();
    for (sec, btc_px, sol_px) in [
        (0, dec!(60000), dec!(150.00)),
        (5, dec!(60012), dec!(150.03)),
    ] {
        let ts = BASE_MS + 120_000 + sec * 1_000;
        a.on_spot("BTC:RAW", btc_px, ts);
        a.on_spot("SOL:RAW", sol_px, ts);
        feed_books(&mut a, &books, ts);
        let _ = a.find_candidates(&StrategyCtx::new(
            &markets,
            SLOT,
            180 - sec,
            ts,
            &fresh_init,
        ));
    }

    let ts_fire = BASE_MS + 129_000;
    a.on_spot("BTC:RAW", dec!(60024), ts_fire); // r10 = +4 bps, r5 = +2 bps
    a.on_spot("SOL:RAW", dec!(150.06), ts_fire); // r10 = +4 bps, r5 = +2 bps
    feed_books(&mut a, &books, ts_fire);
    let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 171, ts_fire, &fresh_init));
    assert_eq!(
        cands.len(),
        1,
        "only BTC (OBI 0.625) should fire; SOL (OBI 0.923 >= 0.85) must stay silent: {cands:?}"
    );
    assert_eq!(cands[0].token_id, "tok-btc-up");

    // Thesis death: ask refills (OBI <= -0.45) AND 5s spot reverses (<= -5 bps).
    let held = vec![HeldPosition {
        strategy: "ask_exhaustion_5m_maker".into(),
        account_id: default_account_id().to_string(),
        condition_id: "cond-btc".into(),
        token_id: "tok-btc-up".into(),
        direction: "up".into(),
        shares: "10".into(),
        entry_price: "0.54".into(),
        round_slot: SLOT,
    }];
    let ts_rev = ts_fire + 4_000;
    let mut rev_books = books.clone();
    rev_books.insert(
        "tok-btc-up".to_string(),
        make_book(
            "tok-btc-up",
            dec!(0.50),
            dec!(0.51),
            dec!(80),
            dec!(350),
            ts_rev,
        ), // OBI = -270/430 = -0.628 <= -0.45
    );
    a.on_spot("BTC:RAW", dec!(59980), ts_rev); // r5 = -7.3 bps <= -5 bps
    feed_books(&mut a, &rev_books, ts_rev);
    let fresh_rev = |t: &str| rev_books.get(t).cloned();
    let _ = a.find_candidates(
        &StrategyCtx::new(&markets, SLOT, 167, ts_rev, &fresh_rev).with_positions(&held),
    );
    let exits = a.take_exit_intents();
    assert!(
        exits
            .iter()
            .any(|e| e.reason == "thesis_death_exit" && e.token_id == "tok-btc-up"),
        "adverse OBI flip + 5s spot reversal must trigger thesis_death_exit: {exits:?}"
    );
}

#[test]
fn ported_v045_top3_makers_load_and_fire_on_synchronized_high_vol_impulse() {
    let exp = BASE_MS + 300_000;
    let markets = all_four_markets(exp);
    let mut books = HashMap::new();
    for m in &markets {
        books.insert(
            m.up_token_id.clone(),
            make_book(
                &m.up_token_id,
                dec!(0.58),
                dec!(0.59),
                dec!(300),
                dec!(300),
                BASE_MS + 100_000,
            ),
        );
        books.insert(
            m.down_token_id.clone(),
            make_book(
                &m.down_token_id,
                dec!(0.40),
                dec!(0.41),
                dec!(300),
                dec!(300),
                BASE_MS + 100_000,
            ),
        );
    }
    let fresh = |t: &str| books.get(t).cloned();

    for name in [
        "elevated_4asset_vol_sync_maker",
        "panic_early_btc_eth_shock_maker",
        "elevated_vol_breakout_maker",
    ] {
        let mut a = load_adapter(name);
        a.on_round(SLOT, 200, BASE_MS + 100_000);
        // Seed round open & flat baseline across 4 assets.
        for sec in [0, 5, 10] {
            let ts = BASE_MS + 100_000 + sec * 1_000;
            a.on_spot("BTC", dec!(60000), ts);
            a.on_spot("ETH", dec!(3000), ts);
            a.on_spot("SOL", dec!(150), ts);
            a.on_spot("XRP", dec!(2.00), ts);
            feed_books(&mut a, &books, ts);
            let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 200 - sec, ts, &fresh));
            assert!(cands.is_empty(), "{name} must stay silent on flat baseline");
        }

        // Synchronized +22 bps impulse across all 4 assets (satisfies vol60 >= 18,
        // aligned5 == 4, btc_sr15/eth_sr15 >= 10, sr15 >= 10, sr5 >= 3, s_open >= 10).
        let ts_mid = BASE_MS + 112_000;
        a.on_spot("BTC", dec!(60060), ts_mid);
        a.on_spot("ETH", dec!(3003.0), ts_mid);
        a.on_spot("SOL", dec!(150.15), ts_mid);
        a.on_spot("XRP", dec!(2.0020), ts_mid);
        feed_books(&mut a, &books, ts_mid);
        let _ = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 188, ts_mid, &fresh));

        let ts_fire = BASE_MS + 115_000;
        a.on_spot("BTC", dec!(60132), ts_fire); // +22 bps
        a.on_spot("ETH", dec!(3006.6), ts_fire); // +22 bps
        a.on_spot("SOL", dec!(150.33), ts_fire); // +22 bps
        a.on_spot("XRP", dec!(2.0044), ts_fire); // +22 bps
        feed_books(&mut a, &books, ts_fire);
        let cands = a.find_candidates(&StrategyCtx::new(&markets, SLOT, 185, ts_fire, &fresh));
        assert!(
            !cands.is_empty(),
            "{name} should fire on synchronized +22 bps high-vol impulse"
        );
        assert!(
            cands.iter().all(|c| c.token_id.ends_with("-up")),
            "{name} must only fire on UP leg during +22 bps rally: {cands:?}"
        );
    }
}
