#![cfg(test)]

//! issue #963 — the kernel's risk BOTTOM LINE, proven by fault injection:
//! even when the entry signals are garbage (random, out of order, fired at
//! whatever price), every hard limit inside the kernel must hold, and exit
//! signals must win the same-cycle race against entries.
//!
//! The four proofs, mapped to the issue's acceptance list:
//!  1. `random_entry_fault_injection_*` — a deterministic pseudo-random
//!     signal storm under the #351 250 ms fill-model latency: every closed
//!     trade's realized stop loss stays inside `max_single_loss_usd`, and
//!     the daily-loss breaker trips loudly (RiskAlert + can_open refusal).
//!  2. `exit_maker_close_escalates_at_the_exit_clock` and friends — the exit
//!     path's own maker→taker escalation (the #963 gap: exits rested as pure
//!     makers and NEVER escalated, while entries had the 5 s entry clock).
//!  3. `strategy_exit_intent_beats_the_same_cycle_entry` — an exit signal and
//!     an entry born in the SAME engine cycle: the close submits first.
//!  4. `entry_caps_never_trap_the_exit_escalation` — negative direction: the
//!     entry-side caps must refuse entries but must never block the way OUT.

use super::*;
use crate::engine::{DataEvent, Engine, EngineConfig};
use crate::exit_policy::ExitConfig;
use crate::position::PositionConfig;
use crate::risk::RiskConfig;
use crate::risk::limits::{Bound, LimitSource};
use crate::test_fixtures::round_market;
use rust_decimal_macros::dec;
use std::collections::HashMap;

// ── shared fixtures ─────────────────────────────────────────────────────────

/// Dry core with automated exits on and a far-away round (the fault runs live
/// inside the round; nothing expires mid-test). `exit` patches the exit config.
fn fault_core(exit: impl FnOnce(&mut ExitConfig)) -> Core {
    let mut cfg = CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        auto_exits_enabled: true,
        round_duration_sec: 3_600,
        // The #351 dial the acceptance names: every taker leg — entry AND
        // stop — reaches the venue 250 ms late and reports 250 ms after that.
        fill_model: crate::sim::FillModel {
            taker_latency_ms: 250,
            taker_rtt_ms: 250,
            ..Default::default()
        },
        // Realized-only daily budget and NO cooldowns: the fault run wants
        // back-to-back trades — the shipped net-mark breaker (#464) and the
        // post-stop cooldowns would both pace the storm instead of testing it.
        // The $2 daily budget is set HERE, in the constructed config: a later
        // `config_mut` write would not reach the PositionManager's own copy.
        positions: PositionConfig {
            max_daily_loss_usd: dec!(2),
            daily_loss_marks_unrealized: false,
            stop_loss_cooldown_sec: 0,
            exit_cooldown_sec: 0,
            loss_cooldown_sec: 0,
            asset_cooldown_sec: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    exit(&mut cfg.positions.exit);
    let mut c = Core::new(cfg);
    c.set_balance(dec!(1000));
    c
}

fn fault_order(price: Decimal, size: Decimal, key: &str) -> OrderRequest {
    fault_order_on("tok", "BTC", "up", price, size, key)
}

fn fault_order_on(
    token: &str,
    asset: &str,
    direction: &str,
    price: Decimal,
    size: Decimal,
    key: &str,
) -> OrderRequest {
    OrderRequest {
        token_id: token.into(),
        condition_id: "cond".into(),
        side: Side::Buy,
        mode: FillPolicy::Taker,
        price,
        size,
        internal_key: key.into(),
        strategy: "spread_arb".into(),
        asset: asset.into(),
        direction: direction.into(),
        round_slot: 0,
        account_id: crate::model::default_account_id(),
    }
}

/// Open one position at `price` off a resting ask, deterministic. Under the
/// 250 ms fill model the entry leg is IN FLIGHT after `place`, so the fixture
/// advances the clock to its report before returning.
fn open_at(c: &mut Core, price: Decimal, size: Decimal, at_ms: i64) {
    c.book_snapshot("tok", vec![], vec![(price, dec!(500))], at_ms - 1);
    let (id, _) = c
        .place(
            fault_order(price, size, &format!("seed-{}", price)),
            0,
            at_ms,
        )
        .unwrap();
    c.tick(at_ms + 250).unwrap();
    c.tick(at_ms + 500).unwrap();
    assert_eq!(
        c.ome().get(&id).map(|o| o.status),
        Some(OrderStatus::Filled),
        "the seed entry must fill"
    );
}

/// A deterministic xorshift* — the "random" signal storm must replay
/// bit-identically, so the PRNG is a fixed-seed pure function, never the wall
/// clock and never an external crate.
struct FaultRng(u64);
impl FaultRng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
}

// ── acceptance 1: fault injection — random signals + 250 ms latency ─────────

/// Random / out-of-order entry signals (the operator's "入场信号完全是垃圾"
/// posture) fired against a book that crashes one tick per cycle, under the
/// 250 ms fill model and an armed per-account single-loss cap of $0.50 plus a
/// $1.50 daily budget. Every closed trade's realized STOP loss must stay at
/// or under the cap (the cap's own contract: worst case entry → bound stop,
/// measured at the venue's tick resolution), and the daily breaker must trip
/// loudly: a RiskAlert, the sticky latch, and a can_open refusal naming it.
#[test]
fn random_entry_fault_injection_single_loss_cap_holds_and_daily_breaker_trips() {
    let mut c = fault_core(|exit| {
        // The shipped protective side only: 12% base stop, ramp floor 10%.
        // The single-loss cap sizes against the BASE (the #963 widening) and
        // the tick-realizable fill (the #963 grid bound), so every realized
        // stop stays inside the cap by construction.
        *exit = ExitConfig::default();
    });
    c.risk.config_mut().systemic.account.max_single_loss_usd =
        Bound::new(dec!(0.5), LimitSource::Env);
    let (tx, mut rx) = mpsc::unbounded_channel();
    c.set_event_sink(tx);

    // Entry prices land their 12% stop exactly on the venue's 0.01 grid
    // (0.25 → 0.22, 0.50 → 0.44, 0.75 → 0.66), so the realized stop loss is
    // the cap's own continuous number with no tick residue: the assertion
    // below is the EXACT cap, not a slippage-tolerant one.
    let prices = [dec!(0.25), dec!(0.50), dec!(0.75)];
    let cap = dec!(0.5);
    let mut rng = FaultRng(0x963);
    let mut t = 1_000i64;
    let mut closed_seen = 0usize;
    let mut trip_seen = false;
    let mut breaker_seen = 0usize;
    let mut alert_log: Vec<String> = Vec::new();

    for cycle in 0..150 {
        t += 500;
        // The crash: one tick per cycle — never a gap through the stop (a
        // gap is a market-structure failure the kernel REPORTS, not a bound
        // it can price; see the review doc). A sawtooth: the wave resets to
        // the top so every price band's stop gets its turn to fire. Books
        // stay fresh every cycle so the freshness gates never withhold a
        // stop.
        let step = (cycle % 80) as i64;
        let bid = dec!(0.76) - Decimal::from(step) * dec!(0.01);
        let ask = bid + dec!(0.01);
        c.book_snapshot("tok", vec![(bid, dec!(500))], vec![(ask, dec!(500))], t);

        // The garbage signal: random price from the grid-exact set, random
        // size, random key, one of four strategy names — re-emitted every
        // cycle, out of order, with no strategy state at all. The rotation
        // matters: the shipped KI-10 breaker (3 consecutive losses → 300 s)
        // halts each NAME independently, and the storm must keep exposing
        // the daily budget through the names that are still live. Every gate
        // downstream must hold the line.
        let price = prices[(rng.next() % 3) as usize];
        let size = Decimal::from(1 + rng.next() % 20);
        let strategy = format!("fault{}", cycle % 4);
        let key = format!("fault-{cycle}");
        let mut req = fault_order(price, size, &key);
        req.strategy = strategy;
        match c.place(req, 0, t) {
            Err(e) if e.message.contains("breaker active") => breaker_seen += 1,
            _ => {}
        }

        // The #351 clock: match at +250, book at +500 — the maintenance tick
        // advances the in-flight legs and runs the exit ladder each beat.
        c.tick(t + 250).unwrap();
        c.tick(t + 500).unwrap();

        // Acceptance 1a: every CLOSED trade's stop loss stays inside the cap.
        for closed in c.positions().closed_positions().iter().skip(closed_seen) {
            closed_seen += 1;
            let price_loss = (closed.entry_price - closed.exit_price) * closed.shares;
            assert!(
                price_loss <= cap,
                "closed trade {} lost {price_loss} > cap {cap} (entry {}, exit {}, {} shares)",
                closed.id,
                closed.entry_price,
                closed.exit_price,
                closed.shares
            );
            // The cash the ledger actually moved stays bounded too: the price
            // loss plus the trade's OWN recorded fees, nothing else.
            let fees = closed.entry_fee_pct * closed.cost_usd / dec!(100)
                + closed.exit_fee_pct * (closed.exit_price * closed.shares) / dec!(100);
            assert!(
                closed.net_pnl_usd >= -(cap + fees),
                "net {} breached cap+fees {}",
                closed.net_pnl_usd,
                cap + fees
            );
        }
        while let Ok(ev) = rx.try_recv() {
            if let Event::RiskAlert { message, .. } = ev {
                alert_log.push(message);
            }
        }

        // Acceptance 1b: the breaker trip is OBSERVABLE — event, latch, gate.
        if !trip_seen && c.positions().daily_loss_tripped_for("default") {
            trip_seen = true;
            assert!(
                alert_log.iter().any(|m| m.contains("DAILY LOSS LIMIT")),
                "the daily trip must announce itself on the event stream"
            );
        }
    }

    assert!(
        closed_seen >= 3,
        "the storm must close trades, got {closed_seen}"
    );
    assert!(
        breaker_seen > 0,
        "the KI-10 loss breaker must fire during the storm (observability)"
    );
    assert!(
        trip_seen,
        "the daily breaker must trip inside the fault run"
    );
    assert!(
        c.positions().daily_loss_tripped_for("default"),
        "the trip latch is sticky for the day"
    );
    // And the tripped breaker REFUSES the next entry by name.
    let err = c
        .place(fault_order(dec!(0.5), dec!(1), "post-trip"), 0, t + 1_000)
        .unwrap_err();
    assert!(
        err.message.contains("Daily loss limit"),
        "post-trip entry must name the daily breaker, got {err}"
    );
}

// ── acceptance 2: the exit's own maker→taker escalation clock ────────────────

/// The #963 gap: a maker-first exit (TP class, the shipped
/// `maker_first_exit_enabled = true`) rested as a pure `FillPolicy::Maker`
/// and NEVER escalated — no deadline at all, while entries waited at most the
/// 5 s entry clock. Now it rests as `MakerThenTaker` under
/// `exit_maker_timeout_ms` (shipped 250 ms): still resting first, with a
/// deadline. The escalation fires exactly at the exit clock and the close
/// crosses at the book.
#[test]
fn exit_maker_close_escalates_at_the_exit_clock() {
    let mut c = fault_core(|exit| {
        exit.strategy_exit_maker_first = true;
        exit.exit_maker_timeout_ms = 250;
    });
    open_at(&mut c, dec!(0.40), dec!(10), 1_000);
    // In profit, one-tick spread: the maker close rests INSIDE (0.41).
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        2_000,
    );
    c.strategy_exits
        .push(crate::strategies::StrategyExitIntent {
            token_id: "tok".into(),
            reason: "take_profit".into(),
            account_id: crate::model::default_account_id().to_string(),
            use_maker: true,
            exit_price: None,
        });
    c.tick(2_000).unwrap();

    let rested = c
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.side == Side::Sell)
        .expect("the maker close rests");
    assert_eq!(rested.mode, FillPolicy::MakerThenTaker);
    assert_eq!(
        rested.escalate_at_ms,
        Some(2_250),
        "the exit's OWN clock, not the 5 s entry default"
    );

    // One millisecond before the deadline: still resting.
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        2_240,
    );
    c.tick(2_240).unwrap();
    assert!(
        c.ome().live_orders().iter().any(|o| o.side == Side::Sell),
        "the close has not reached its clock yet"
    );

    // At the deadline the escalation cancels the maker and crosses: the
    // identity fill model walks the 0.40 bid and the position closes.
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        2_250,
    );
    c.tick(2_250).unwrap();
    // The escalated taker is in flight under the 250 ms fill model: match at
    // 2_500, report at 2_750.
    c.tick(2_500).unwrap();
    c.tick(2_750).unwrap();
    assert!(
        c.positions().open_positions().is_empty(),
        "the escalated close must fill, not keep resting"
    );
    assert_eq!(
        c.positions().closed_positions()[0].exit_reason,
        ExitReason::TakeProfit
    );
    assert!(
        !c.ome().live_orders().iter().any(|o| o.side == Side::Sell),
        "no exit order lingers"
    );
}

/// The operator's off switch: a NEGATIVE exit timeout is the pure-maker
/// posture — the close rests past even the 5 s entry default and never
/// escalates (the same three-valued convention the entry clock spells).
#[test]
fn exit_maker_close_with_negative_timeout_never_escalates() {
    let mut c = fault_core(|exit| {
        exit.strategy_exit_maker_first = true;
        exit.exit_maker_timeout_ms = -1;
    });
    open_at(&mut c, dec!(0.40), dec!(10), 1_000);
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        2_000,
    );
    c.strategy_exits
        .push(crate::strategies::StrategyExitIntent {
            token_id: "tok".into(),
            reason: "take_profit".into(),
            account_id: crate::model::default_account_id().to_string(),
            use_maker: true,
            exit_price: None,
        });
    c.tick(2_000).unwrap();
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        9_000,
    );
    c.tick(9_000).unwrap();
    let rested = c
        .ome()
        .live_orders()
        .into_iter()
        .find(|o| o.side == Side::Sell)
        .expect("the pure-maker close still rests");
    assert_eq!(rested.escalate_at_ms, None, "negative timeout = never");
}

/// Negative direction (the hard limit must not become a trap): with the
/// per-account entry caps armed to values that REFUSE any entry, the exit
/// escalation still fires and still closes. The caps bound NEW exposure —
/// never the way out (#174 doctrine, now holding through the escalation
/// guard too, whose systemic block is close-aware since #963).
#[test]
fn entry_caps_never_trap_the_exit_escalation() {
    let mut c = fault_core(|exit| {
        exit.strategy_exit_maker_first = true;
        exit.exit_maker_timeout_ms = 250;
    });
    open_at(&mut c, dec!(0.40), dec!(10), 1_000);
    // Arms that refuse EVERY entry: no whole share fits the share cap, and
    // the single-loss cap cannot fit one share's stop either.
    c.risk.config_mut().systemic.account.max_position_size =
        Bound::new(dec!(0.5), LimitSource::Env);
    c.risk.config_mut().systemic.account.max_single_loss_usd =
        Bound::new(dec!(0.01), LimitSource::Env);
    let refused = c
        .place(fault_order(dec!(0.40), dec!(1), "capped-entry"), 0, 2_000)
        .unwrap_err();
    assert!(
        refused.message.contains("fewer than one whole share fits"),
        "the control: the caps refuse entries, got {refused}"
    );

    // The exit, under the same caps: rests, escalates at the exit clock,
    // fills, closes. Never trapped.
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        2_000,
    );
    c.strategy_exits
        .push(crate::strategies::StrategyExitIntent {
            token_id: "tok".into(),
            reason: "take_profit".into(),
            account_id: crate::model::default_account_id().to_string(),
            use_maker: true,
            exit_price: None,
        });
    c.tick(2_000).unwrap();
    c.book_snapshot(
        "tok",
        vec![(dec!(0.40), dec!(500))],
        vec![(dec!(0.44), dec!(500))],
        2_250,
    );
    c.tick(2_250).unwrap();
    c.tick(2_500).unwrap();
    c.tick(2_750).unwrap();
    assert!(
        c.positions().open_positions().is_empty(),
        "the exit escalation must not be blocked by entry-side caps"
    );
}

// ── acceptance 3: same-cycle exit priority ───────────────────────────────────

/// A strategy that emits an exit intent AND an entry candidate in the SAME
/// engine cycle — the exact race the issue names.
struct RaceStrategy {
    entry_emitted: bool,
    exit_emitted: bool,
}
impl crate::strategies::EngineStrategy for RaceStrategy {
    fn name(&self) -> &str {
        "race"
    }
    fn on_book(&mut self, _t: &str, _s: &crate::model::OrderbookSnapshot, _n: i64) {}
    fn on_round(&mut self, _slot: i64, _time_left_sec: i64, _now_ms: i64) {}
    // The entry-quality gates (timing/spot momentum) are not what this test
    // exercises — the RACE is. Every structural and safety gate downstream
    // (risk, capacity, dedup, sizing) still runs untouched.
    fn gate_exemptions(&self) -> crate::strategies::GateExemptions {
        crate::strategies::GateExemptions {
            timing: true,
            momentum: true,
            timing_min_time_left_sec: None,
        }
    }
    fn find_candidates(
        &mut self,
        _ctx: &crate::strategies::StrategyCtx<'_>,
    ) -> Vec<crate::signal::TradeSignal> {
        if self.entry_emitted {
            return Vec::new();
        }
        self.entry_emitted = true;
        vec![crate::signal::TradeSignal {
            strategy: "race".into(),
            account_id: crate::model::default_account_id().to_string(),
            asset: "BTC".into(),
            direction: crate::model::SignalDirection::Up,
            token_id: "up".into(),
            condition_id: "cond".into(),
            price: dec!(0.45),
            reason: "race entry".into(),
            shares: None,
            pair: None,
        }]
    }
    fn take_exit_intents(&mut self) -> Vec<crate::strategies::StrategyExitIntent> {
        if self.exit_emitted {
            return Vec::new();
        }
        self.exit_emitted = true;
        vec![crate::strategies::StrategyExitIntent {
            token_id: "tok".into(),
            reason: "take_profit".into(),
            account_id: crate::model::default_account_id().to_string(),
            use_maker: false,
            exit_price: None,
        }]
    }
}

fn race_engine() -> EngineConfig {
    EngineConfig {
        scanner: crate::scanner::ScannerConfig {
            assets: vec!["BTC".into()],
            round_duration_sec: 900,
            min_round_age_sec: 0,
            min_time_left_sec: 0,
        },
        trend: crate::signal::TrendConfig {
            confirm_sec: 5,
            ratio: dec!(0.5),
            min_price: dec!(0.5),
            broken_price: dec!(0.35),
            window_floor_ms: 0,
        },
        spread_arb: crate::signal::SpreadArbConfig::default(),
        max_orderbook_stale_ms: 8000,
        momentum_window_sec: 30,
        momentum_tol_pct: dec!(0.03),
        size_usd: dec!(4.5),
        min_shares: dec!(10),
        max_shares: dec!(10),
        size_pct: Decimal::ZERO,
        account_size_pct: HashMap::new(),
        account_min_shares: HashMap::new(),
        account_max_shares: HashMap::new(),
        strategy_sizes: HashMap::new(),
        spot_freshness_max_ms: None,
        default_trading_windows: None,
    }
}

/// An exit signal and an entry born in the SAME engine cycle: the close
/// submits (and fills) BEFORE the entry is even attempted. Before #963 the
/// intent drained into `strategy_exits` and waited for the NEXT maintenance
/// pass, while the entry loop placed immediately — the entry always won the
/// same-cycle race. The order ids are minted in submission order and the
/// event stream is the timing evidence the acceptance asks for.
#[test]
fn strategy_exit_intent_beats_the_same_cycle_entry() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        engine_enabled: true,
        auto_exits_enabled: true,
        round_duration_sec: 900,
        ..Default::default()
    });
    c.set_balance(dec!(1000));
    c.enable_engine(Engine::new(race_engine()));
    c.engine
        .as_mut()
        .unwrap()
        .register_user_strategy(
            Box::new(RaceStrategy {
                entry_emitted: false,
                exit_emitted: false,
            }),
            "test".into(),
        )
        .unwrap();
    assert!(
        c.engine
            .as_mut()
            .unwrap()
            .set_strategy_enabled("race", true)
    );

    let now = 1_000i64;
    c.engine_on_data(
        DataEvent::RoundMarkets {
            markets: vec![round_market(now)],
            now_ms: now,
        },
        now,
    );
    // A held position on `tok` the exit intent can name, and a fresh bid to
    // close into; `up` carries an ask so the entry has somewhere to go.
    c.book_snapshot("tok", vec![], vec![(dec!(0.40), dec!(500))], now);
    let (seed_id, _) = c
        .place(
            fault_order_on("tok", "ETH", "down", dec!(0.40), dec!(5), "seed"),
            0,
            now,
        )
        .unwrap();
    assert_eq!(
        c.ome().get(&seed_id).map(|o| o.status),
        Some(OrderStatus::Filled)
    );
    c.book_snapshot(
        "tok",
        vec![(dec!(0.39), dec!(500))],
        vec![(dec!(0.41), dec!(500))],
        now + 1,
    );
    c.book_snapshot("up", vec![], vec![(dec!(0.45), dec!(100))], now + 1);

    let (tx, mut rx) = mpsc::unbounded_channel();
    c.set_event_sink(tx);

    let placed = c.engine_evaluate(now + 1);
    assert_eq!(placed, 1, "the entry was attempted this cycle");

    // The close did not wait a pass: the TOK position it named is gone this
    // cycle. (The entry may well have OPENED its own position in the same
    // cycle — it placed after the close, which is exactly the point.)
    assert!(
        c.positions()
            .closed_positions()
            .iter()
            .any(|cl| cl.token_id == "tok" && cl.exit_reason == ExitReason::TakeProfit),
        "the exit intent must be consumed in the SAME cycle it was emitted"
    );

    // Timing evidence: order ids are minted in submission order, so the sell
    // carries a SMALLER id than the buy of the same cycle, both stamped the
    // same maintenance instant.
    let orders = c.ome().all();
    let sell = orders
        .iter()
        .find(|o| o.side == Side::Sell && o.internal_key.starts_with("exit-strategy:"))
        .expect("the close order exists");
    let buy = orders
        .iter()
        .find(|o| o.side == Side::Buy && o.strategy == "race")
        .expect("the entry order exists");
    let num = |id: &str| -> i64 {
        id.rsplit('_')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(i64::MAX)
    };
    assert_eq!(sell.submitted_at_ms, now + 1);
    assert_eq!(buy.submitted_at_ms, now + 1);
    assert!(
        num(&sell.order_id) < num(&buy.order_id),
        "the exit must submit BEFORE the same-cycle entry: sell {} vs buy {}",
        sell.order_id,
        buy.order_id
    );

    // The event stream says the same thing: the close's first event lands
    // before the entry's first event.
    let mut events: Vec<String> = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::OrderUpdate { order } = ev {
            events.push(order.order_id);
        }
    }
    let first = |id: &str| events.iter().position(|e| e == id);
    match (first(&sell.order_id), first(&buy.order_id)) {
        (Some(s), Some(b)) => assert!(
            s < b,
            "the close's event must precede the entry's: {events:?}"
        ),
        (s, b) => panic!("both orders must appear on the stream: sell {s:?} buy {b:?}"),
    }
}

// ── acceptance 2 (unit): the escalated close keeps its close-intent status ──

/// The escalated taker of a resting CLOSE is re-keyed `exit-escalated:{id}` —
/// the close hatches (kill switch, family gate, the guard's systemic
/// exemption) must follow it; an entry leg's `{id}:escalated` must not gain
/// them.
#[test]
fn the_escalated_close_key_keeps_close_intent() {
    assert!(crate::risk::is_close_intent("exit:dry_5:TakeProfit"));
    assert!(crate::risk::is_close_intent("exit-escalated:dry_5"));
    assert!(!crate::risk::is_close_intent("dry_5:escalated"));
    assert!(!crate::risk::is_close_intent("spread_arb:BTC:up:1"));
}

// ── 2026-11-08 pre-release find: the withheld-exit log is a state change ───

/// A restored position whose venue book never freshens re-emits the strategy
/// exit intent every engine tick, and the "no fresh best bid" withhold used
/// to log an INFO line PER TICK — one boot produced ~2M lines at
/// hundreds/second until the expiry sweep closed the position. The withhold
/// itself is correct pricing discipline (never sell the mid); the LOG must
/// carry the state CHANGE: once when the withhold first hits the position,
/// silent on every repeat, news again once a fresh bid resolves it.
#[test]
fn withheld_exit_log_fires_once_per_state_change_not_per_tick() {
    let mut c = fault_core(|_| {});
    open_at(
        &mut c,
        rust_decimal_macros::dec!(0.40),
        rust_decimal_macros::dec!(2),
        1_000,
    );
    let pos_id = c
        .positions()
        .open_positions()
        .iter()
        .find(|p| p.token_id == "tok")
        .expect("seed position open")
        .id
        .clone();
    let intent = crate::strategies::StrategyExitIntent {
        token_id: "tok".into(),
        reason: "tp".into(),
        account_id: crate::model::default_account_id().to_string(),
        use_maker: false,
        exit_price: None,
    };
    // Far past the seed book's trust window: the entry book is stale here.
    let now = 1_000_000;

    // Tick 1: withheld, logged (first news for this position).
    let jobs = c.exit_jobs_from_strategy_intents(
        vec![intent.clone()],
        &mut std::collections::HashSet::new(),
        now,
    );
    assert!(
        jobs.is_empty(),
        "no fresh bid → no job (len {})",
        jobs.len()
    );
    assert!(
        c.withheld_exit_logged.contains(&pos_id),
        "first withhold is logged (state change)"
    );

    // Tick 2..N: SAME withhold — the set already carries the position, so
    // every repeat stays silent (the fix: no per-tick line).
    let jobs = c.exit_jobs_from_strategy_intents(
        vec![intent.clone()],
        &mut std::collections::HashSet::new(),
        now,
    );
    assert!(jobs.is_empty());
    assert!(c.withheld_exit_logged.contains(&pos_id));

    // A fresh bid resolves the intent into a job — and clears the mark, so a
    // LATER withhold for the same position is news again.
    c.book_snapshot(
        "tok",
        vec![(
            rust_decimal_macros::dec!(0.50),
            rust_decimal_macros::dec!(500),
        )],
        vec![(
            rust_decimal_macros::dec!(0.51),
            rust_decimal_macros::dec!(500),
        )],
        now,
    );
    let jobs = c.exit_jobs_from_strategy_intents(
        vec![intent.clone()],
        &mut std::collections::HashSet::new(),
        now,
    );
    assert_eq!(
        jobs.len(),
        1,
        "a fresh bid resolves the exit (len {})",
        jobs.len()
    );
    assert!(
        !c.withheld_exit_logged.contains(&pos_id),
        "resolved exit clears the withheld mark"
    );

    // Book goes stale again: the withhold logs once more (new state change).
    let jobs = c.exit_jobs_from_strategy_intents(
        vec![intent],
        &mut std::collections::HashSet::new(),
        now + 1_000_000,
    );
    assert!(jobs.is_empty());
    assert!(
        c.withheld_exit_logged.contains(&pos_id),
        "a fresh withhold after resolution is news again"
    );
}

#[test]
fn same_direction_round_cap_blocks_third_stack_but_allows_opposite_and_next_round() {
    let cfg = CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        positions: PositionConfig {
            max_positions: 10,
            max_same_direction_per_round: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut c = Core::new(cfg);
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;
    let slot = 1_700_000_000i64;

    for (tok, asset, dir, s, key) in [
        ("tok-btc-up", "BTC", "up", slot, "k1"),
        ("tok-eth-up", "ETH", "up", slot, "k2"),
    ] {
        c.book_snapshot(tok, vec![], vec![(dec!(0.60), dec!(500))], t);
        let mut req = fault_order_on(tok, asset, dir, dec!(0.60), dec!(5), key);
        req.round_slot = s;
        c.place(req, 0, t)
            .expect("first two same-dir entries allowed");
    }

    // 3rd same-direction entry in the same round must be rejected
    c.book_snapshot("tok-sol-up", vec![], vec![(dec!(0.60), dec!(500))], t);
    let mut req3 = fault_order_on("tok-sol-up", "SOL", "up", dec!(0.60), dec!(5), "k3");
    req3.round_slot = slot;
    let err = c.place(req3, 0, t).unwrap_err();
    assert!(
        err.message.contains("same_direction_round_cap"),
        "expected same_direction_round_cap rejection, got: {err}"
    );

    // Opposite direction in the same round is allowed
    c.book_snapshot("tok-sol-dn", vec![], vec![(dec!(0.60), dec!(500))], t);
    let mut req_opp = fault_order_on("tok-sol-dn", "SOL", "down", dec!(0.60), dec!(5), "k4");
    req_opp.round_slot = slot;
    c.place(req_opp, 0, t)
        .expect("opposite direction in same round should be allowed");

    // Same direction in the next round slot is allowed
    c.book_snapshot("tok-xrp-up", vec![], vec![(dec!(0.60), dec!(500))], t);
    let mut req_next = fault_order_on("tok-xrp-up", "XRP", "up", dec!(0.60), dec!(5), "k5");
    req_next.round_slot = slot + 300;
    c.place(req_next, 0, t)
        .expect("next round slot should have its own cap");
}

#[test]
fn high_vol_entry_price_cap_blocks_over_092_buy_in_elevated_regime() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    c.spot_panic_guard =
        crate::spot_panic::SpotPanicGuard::new(crate::spot_panic::SpotPanicConfig {
            smart_route_max_entry_px: Decimal::ZERO,
            ..Default::default()
        });
    c.set_balance(dec!(1000));
    let t0 = 1_700_000_000_000i64;

    // Trigger Elevated regime (> 1% 1m move)
    c.spot_panic_guard.on_spot("BTC", dec!(60000), t0);
    c.spot_panic_guard.on_spot("BTC", dec!(59280), t0 + 5_000);
    assert_eq!(
        c.spot_panic_guard.level(),
        crate::spot_panic::SpotPanicLevel::Elevated
    );

    // 0.94 BUY rejected by high_vol_entry_price_cap (> 0.92)
    c.book_snapshot("tok-hi", vec![], vec![(dec!(0.94), dec!(500))], t0 + 5_000);
    let mut req_hi = fault_order_on("tok-hi", "BTC", "up", dec!(0.94), dec!(5), "hi");
    req_hi.strategy = "elevated_dual_5m_maker".into();
    let err = c.place(req_hi, 0, t0 + 5_000).unwrap_err();
    assert!(
        err.message.contains("high_vol_entry_price_cap"),
        "expected high_vol_entry_price_cap rejection, got: {err}"
    );

    // 0.88 BUY allowed (inside the 0.80–0.92 high-vol band)
    c.book_snapshot("tok-ok", vec![], vec![(dec!(0.88), dec!(500))], t0 + 5_000);
    let mut req_ok = fault_order_on("tok-ok", "BTC", "up", dec!(0.88), dec!(5), "ok");
    req_ok.strategy = "elevated_dual_5m_maker".into();
    c.place(req_ok, 0, t0 + 5_000)
        .expect("0.88 BUY should pass high_vol_entry_price_cap");
}

#[test]
fn spot_panic_unsure_and_per_asset_shock_block_opening_buys_in_admission() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    c.set_balance(dec!(1000));
    let t0 = 1_700_000_000_000i64;
    c.spot_panic_guard.on_spot("BTC", dec!(60000), t0);
    c.spot_panic_guard.on_spot("SOL", dec!(150), t0);
    // SOL-only -3% 1m crash blocks calm entry on SOL, leaves BTC open.
    c.spot_panic_guard.on_spot("SOL", dec!(145.5), t0 + 5_000);
    c.book_snapshot("tok-sol", vec![], vec![(dec!(0.85), dec!(500))], t0 + 5_000);
    let mut req_sol = fault_order_on("tok-sol", "SOL", "up", dec!(0.85), dec!(5), "sol");
    req_sol.strategy = "late_drift_5m_maker".into();
    let err_sol = c.place(req_sol, 0, t0 + 5_000).unwrap_err();
    assert!(
        err_sol.message.contains("asset_spot_spike_halt"),
        "expected asset_spot_spike_halt, got: {err_sol}"
    );

    // Anchor spot silent for >60s -> Unsure blocks all opening BUYs fail-closed.
    c.spot_panic_guard.tick(t0 + 70_000);
    c.book_snapshot(
        "tok-btc",
        vec![],
        vec![(dec!(0.85), dec!(500))],
        t0 + 70_000,
    );
    let mut req_btc = fault_order_on("tok-btc", "BTC", "up", dec!(0.85), dec!(5), "btc");
    req_btc.strategy = "late_drift_5m_maker".into();
    let err_unsure = c.place(req_btc, 0, t0 + 70_000).unwrap_err();
    assert!(
        err_unsure.message.contains("spot_regime_unsure"),
        "expected spot_regime_unsure, got: {err_unsure}"
    );
}

#[test]
fn passive_maker_buy_below_ask_passes_adverse_slippage_guard_while_overpay_is_rejected() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        max_slippage_tolerance: dec!(0.02),
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.hedge_config.enabled = true;
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;

    // 7-cent spread: best_bid = 0.45, best_ask = 0.52.
    c.book_snapshot(
        "tok-pair-up",
        vec![(dec!(0.45), dec!(500))],
        vec![(dec!(0.52), dec!(500))],
        t,
    );

    // Passive Maker BUY resting at 0.45 (7 cents BELOW best_ask) is favorable
    // pricing, not adverse slippage, and must pass.
    let mut maker_bid = fault_order_on(
        "tok-pair-up",
        "BTC",
        "up",
        dec!(0.45),
        dec!(10),
        "pair-bid-up",
    );
    maker_bid.mode = FillPolicy::Maker;
    maker_bid.strategy = "pair_mid_5m_maker".into();
    let (_, status) = c
        .place(maker_bid, -1, t)
        .expect("passive maker buy below best_ask must not be rejected by slippage guard");
    assert_eq!(status, OrderStatus::Live);

    // Overpaying BUY 8 cents ABOVE best_ask (0.60 vs 0.52) is adverse slippage
    // and must still be rejected.
    let mut overpay = fault_order_on(
        "tok-pair-up",
        "BTC",
        "up",
        dec!(0.60),
        dec!(5),
        "taker-overpay",
    );
    overpay.mode = FillPolicy::Taker;
    let err = c
        .place(overpay, 0, t)
        .expect_err("overpaying above best_ask + max_slippage_tolerance must be rejected");
    assert!(err.message.contains("entry slippage guard"));
    assert_eq!(
        crate::service::helpers::classify_rejection(&err),
        "risk.slippageGuard"
    );
}

#[test]
fn pair_collector_legs_bypass_same_direction_round_cap_and_do_not_consume_directional_slots() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        positions: PositionConfig {
            max_positions: 10,
            max_same_direction_per_round: 2,
            ..Default::default()
        },
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.hedge_config.enabled = true;
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;
    let slot = 1_700_000_000i64;

    // Pair collector rests 2 UP + 2 DOWN legs across BTC & ETH in this round.
    for (tok, asset, dir, key) in [
        ("tok-btc-up", "BTC", "up", "p-btc-up"),
        ("tok-btc-dn", "BTC", "down", "p-btc-dn"),
        ("tok-eth-up", "ETH", "up", "p-eth-up"),
        ("tok-eth-dn", "ETH", "down", "p-eth-dn"),
    ] {
        c.book_snapshot(
            tok,
            vec![(dec!(0.47), dec!(500))],
            vec![(dec!(0.49), dec!(500))],
            t,
        );
        let mut req = fault_order_on(tok, asset, dir, dec!(0.47), dec!(10), key);
        req.mode = FillPolicy::Maker;
        req.strategy = "pair_mid_5m_maker".into();
        req.round_slot = slot;
        c.place(req, -1, t)
            .expect("pair collector legs must not hit same_direction_round_cap");
    }

    // A 3rd pair collector leg (SOL UP) in the same round must ALSO be allowed.
    c.book_snapshot(
        "tok-sol-up",
        vec![(dec!(0.47), dec!(500))],
        vec![(dec!(0.49), dec!(500))],
        t,
    );
    let mut sol_pair = fault_order_on("tok-sol-up", "SOL", "up", dec!(0.47), dec!(10), "p-sol-up");
    sol_pair.mode = FillPolicy::Maker;
    sol_pair.strategy = "pair_tight_5m_maker".into();
    sol_pair.round_slot = slot;
    c.place(sol_pair, -1, t)
        .expect("additional pair collector leg must pass same_direction_round_cap");

    // Resting pair collector legs must NOT starve a directional strategy's cap.
    c.book_snapshot("tok-xrp-up", vec![], vec![(dec!(0.60), dec!(500))], t);
    let mut dir1 = fault_order_on("tok-xrp-up", "XRP", "up", dec!(0.60), dec!(5), "dir-1");
    dir1.strategy = "late_drift_5m_maker".into();
    dir1.round_slot = slot;
    c.place(dir1, 0, t)
        .expect("directional strategy should still have its own round slots");
}

#[test]
fn classify_rejection_maps_microstructure_and_slippage_guards_to_explicit_buckets() {
    use crate::model::{CoreError, CoreErrorCode};
    use crate::service::helpers::classify_rejection;

    assert_eq!(
        classify_rejection(&CoreError::new(
            CoreErrorCode::RiskRejected,
            "entry slippage guard rejected tok"
        )),
        "risk.slippageGuard"
    );
    assert_eq!(
        classify_rejection(&CoreError::new(
            CoreErrorCode::RiskRejected,
            "same_direction_round_cap: account default"
        )),
        "risk.sameDirCap"
    );
    assert_eq!(
        classify_rejection(&CoreError::new(
            CoreErrorCode::WouldCross,
            "latency_decay_negative_edge: best_ask 0.50"
        )),
        "ome.latencyDecay"
    );
    assert_eq!(
        classify_rejection(&CoreError::new(
            CoreErrorCode::WouldCross,
            "toxic_flow_ask_surge: best-ask depth jumped 12.0x"
        )),
        "ome.toxicFlow"
    );
}

#[test]
fn pair_strategy_bypasses_toxic_flow_ask_surge_while_directional_is_blocked() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.hedge_config.enabled = true;
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;

    // Seed ask depth 150 with previous tick best-ask depth 10 (15x surge >= 10x threshold).
    c.book_snapshot(
        "tok-toxic",
        vec![(dec!(0.47), dec!(100))],
        vec![(dec!(0.49), dec!(150))],
        t + 100,
    );
    c.books
        .get_mut("tok-toxic")
        .expect("book seeded")
        .prev_best_ask_size = Some(dec!(10));

    // Directional strategy must still be refused by toxic_flow_ask_surge.
    let mut dir_req = fault_order_on("tok-toxic", "BTC", "up", dec!(0.47), dec!(10), "dir-toxic");
    dir_req.mode = FillPolicy::Maker;
    dir_req.strategy = "late_drift_5m_maker".into();
    let err = c
        .place(dir_req, -1, t + 100)
        .expect_err("directional buy must be blocked on 15x ask depth surge");
    assert!(
        err.message.contains("toxic_flow_ask_surge"),
        "expected toxic_flow_ask_surge, got: {err}"
    );

    // Market-neutral pair_* collector must bypass toxic_flow_ask_surge.
    let mut pair_req = fault_order_on("tok-toxic", "BTC", "up", dec!(0.47), dec!(10), "pair-toxic");
    pair_req.mode = FillPolicy::Maker;
    pair_req.strategy = "pair_mid_5m_maker".into();
    let (_, status) = c
        .place(pair_req, -1, t + 100)
        .expect("pair_* strategy must bypass toxic_flow_ask_surge");
    assert_eq!(status, OrderStatus::Live);
}

#[test]
fn pair_strategy_single_leg_maker_is_exempt_from_stale_maker_entry_sweep() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        maker_entry_stale_ttl_ms: 5_000,
        maker_entry_max_drift: dec!(0.03),
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.hedge_config.enabled = true;
    c.set_balance(dec!(1000));
    let t0 = 1_700_000_000_000i64;

    c.book_snapshot(
        "tok-pair-leg",
        vec![(dec!(0.45), dec!(100))],
        vec![(dec!(0.49), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-dir-leg",
        vec![(dec!(0.45), dec!(100))],
        vec![(dec!(0.49), dec!(100))],
        t0,
    );

    // Single resting Maker BUY for pair_* (no counterpart leg yet).
    let mut pair_req = fault_order_on(
        "tok-pair-leg",
        "BTC",
        "up",
        dec!(0.45),
        dec!(10),
        "pair-single-leg",
    );
    pair_req.condition_id = "cond-pair".into();
    pair_req.mode = FillPolicy::Maker;
    pair_req.strategy = "pair_mid_5m_maker".into();
    let (pair_id, _) = c.place(pair_req, -1, t0).expect("pair leg rests");

    // Single resting Maker BUY for a directional strategy on its own condition.
    let mut dir_req = fault_order_on(
        "tok-dir-leg",
        "ETH",
        "up",
        dec!(0.45),
        dec!(10),
        "dir-single-leg",
    );
    dir_req.condition_id = "cond-dir".into();
    dir_req.mode = FillPolicy::Maker;
    dir_req.strategy = "late_drift_5m_maker".into();
    let (dir_id, _) = c.place(dir_req, -1, t0).expect("directional leg rests");

    // Advance past stale TTL AND rally best_bid by +0.05 (> max_drift 0.03).
    let t1 = t0 + 10_000;
    c.book_snapshot(
        "tok-pair-leg",
        vec![(dec!(0.50), dec!(100))],
        vec![(dec!(0.52), dec!(100))],
        t1,
    );
    c.book_snapshot(
        "tok-dir-leg",
        vec![(dec!(0.50), dec!(100))],
        vec![(dec!(0.52), dec!(100))],
        t1,
    );

    c.run_stale_maker_entry_sweep(t1);

    assert_eq!(
        c.ome().get(&pair_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "pair_* resting maker leg must never be cancelled by stale_maker_entry_sweep"
    );
    assert_eq!(
        c.ome().get(&dir_id).map(|o| o.status),
        Some(OrderStatus::Cancelled),
        "directional single-leg maker must still be cancelled on adverse drift / stale TTL"
    );
}

#[test]
fn stale_maker_entry_sweep_cancels_resting_directional_buy_on_adverse_5s_spot_move() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        maker_entry_stale_ttl_ms: 60_000,
        maker_entry_max_drift: dec!(0.10),
        ..Default::default()
    });
    c.spot_panic_guard =
        crate::spot_panic::SpotPanicGuard::new(crate::spot_panic::SpotPanicConfig {
            auto_route: true,
            ..Default::default()
        });
    c.hedge_config.enabled = true;
    c.set_balance(dec!(1000));
    let t0 = 1_700_000_000_000i64;

    // Seed calm BTC & ETH spot (>= 3 samples for 5s return window) so auto_route is Calm.
    c.spot_panic_guard.on_spot("BTC", dec!(60_000), t0 - 2_000);
    c.spot_panic_guard.on_spot("BTC", dec!(60_000), t0);
    c.spot_panic_guard.on_spot("ETH", dec!(3_000), t0 - 2_000);
    c.spot_panic_guard.on_spot("ETH", dec!(3_000), t0);
    c.book_snapshot(
        "tok-btc-up",
        vec![(dec!(0.50), dec!(100))],
        vec![(dec!(0.52), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-btc-dn",
        vec![(dec!(0.48), dec!(100))],
        vec![(dec!(0.50), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-pair-up",
        vec![(dec!(0.46), dec!(100))],
        vec![(dec!(0.48), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-fade-up",
        vec![(dec!(0.44), dec!(100))],
        vec![(dec!(0.46), dec!(100))],
        t0,
    );

    let mut up_req = fault_order_on("tok-btc-up", "BTC", "up", dec!(0.50), dec!(10), "adv5s-up");
    up_req.condition_id = "cond-adv-up".into();
    up_req.mode = FillPolicy::Maker;
    up_req.strategy = "steady_consensus_5m_maker".into();
    let (up_id, _) = c.place(up_req, -1, t0).expect("up directional rests");

    let mut dn_req = fault_order_on(
        "tok-btc-dn",
        "BTC",
        "down",
        dec!(0.48),
        dec!(10),
        "adv5s-dn",
    );
    dn_req.condition_id = "cond-adv-dn".into();
    dn_req.mode = FillPolicy::Maker;
    dn_req.strategy = "calm_favorite_5m_maker".into();
    let (dn_id, _) = c.place(dn_req, -1, t0).expect("down directional rests");

    let mut pair_req = fault_order_on(
        "tok-pair-up",
        "BTC",
        "up",
        dec!(0.46),
        dec!(10),
        "adv5s-pair",
    );
    pair_req.condition_id = "cond-adv-pair".into();
    pair_req.mode = FillPolicy::Maker;
    pair_req.strategy = "pair_mid_5m_maker".into();
    let (pair_id, _) = c.place(pair_req, -1, t0).expect("pair rests");

    let mut fade_req = fault_order_on(
        "tok-fade-up",
        "ETH",
        "up",
        dec!(0.44),
        dec!(10),
        "adv5s-fade",
    );
    fade_req.condition_id = "cond-adv-fade".into();
    fade_req.mode = FillPolicy::Maker;
    fade_req.strategy = "reversion_fade_5m_maker".into();
    let (fade_id, _) = c.place(fade_req, -1, t0).expect("contrarian fade rests");

    // 2s later, BTC drops -6 bps (60000 -> 59964): normal 5s noise (< 15 bps threshold)
    // must NOT cancel resting directional Maker BUYs.
    let t1 = t0 + 2_000;
    c.spot_panic_guard.on_spot("BTC", dec!(59_964), t1);
    c.run_stale_maker_entry_sweep(t1);
    assert_eq!(
        c.ome().get(&up_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "normal -6 bps 5s spot noise must keep resting directional Maker BUY live"
    );

    // 3s later, BTC & ETH drop -16 bps (60000 -> 59904, 3000 -> 2995.2): genuine shock (<= -15 bps)
    // cancels non-contrarian directional UP BUY, while keeping DOWN, pair_*, and contrarian fade live.
    let t2 = t0 + 3_000;
    c.spot_panic_guard.on_spot("BTC", dec!(59_904), t2);
    c.spot_panic_guard.on_spot("ETH", dec!(2_995.2), t2);
    c.run_stale_maker_entry_sweep(t2);

    assert_eq!(
        c.ome().get(&up_id).map(|o| o.status),
        Some(OrderStatus::Cancelled),
        "adverse 5s spot shock (<= -15 bps) must cancel resting directional Maker BUY"
    );
    assert_eq!(
        c.ome().get(&dn_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "favorable 5s spot move must keep resting directional Maker BUY live"
    );
    assert_eq!(
        c.ome().get(&pair_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "pair_* maker leg remains exempt from adverse 5s spot sweep"
    );
    assert_eq!(
        c.ome().get(&fade_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "contrarian fade maker remains exempt from moderate -16 bps adverse 5s spot sweep"
    );

    // 4s later, ETH crashes -26 bps (3000 -> 2992.2): extreme 5s waterfall (<= -25 bps)
    // must cancel even resting contrarian fade Maker BUYs.
    let t3 = t0 + 4_000;
    c.spot_panic_guard.on_spot("ETH", dec!(2_992.2), t3);
    c.run_stale_maker_entry_sweep(t3);
    assert_eq!(
        c.ome().get(&fade_id).map(|o| o.status),
        Some(OrderStatus::Cancelled),
        "severe <= -25 bps 5s spot waterfall must cancel resting contrarian fade Maker BUY"
    );
}

#[test]
fn book_shock_blocks_single_leg_maker_while_pair_trend_shock_does_not_starve_it() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        maker_entry_stale_ttl_ms: 60_000,
        positions: PositionConfig {
            max_positions: 10,
            max_positions_per_asset: 5,
            max_same_direction_per_round: 5,
            ..Default::default()
        },
        ..Default::default()
    });
    let t0 = 1_750_000_000_000i64;
    let mut resting_req = fault_order_on(
        "tok-sol-up",
        "SOL",
        "up",
        dec!(0.47),
        dec!(20),
        "ts-single-leg-1",
    );
    resting_req.condition_id = "cond-ts-sol".into();
    resting_req.mode = FillPolicy::Maker;
    resting_req.strategy = "obi_pressure_5m_maker".into();
    let (resting_id, status) = c
        .place(resting_req, -1, t0)
        .expect("single-leg maker rests in Chop");
    assert_eq!(status, OrderStatus::Live);

    // 1. Global pair TrendShock (BTC +25 bps over 20s) must NOT drain or block
    //    single-leg convex Makers (`obi_pressure_5m_maker`, `reversion_fade_5m_maker`).
    for i in 0..11 {
        let px = dec!(60000) + Decimal::from(i * 15);
        c.hedge_regime_guard.on_spot("BTC", px, t0 + i * 2_000);
    }
    assert_eq!(
        c.hedge_regime_guard.state(),
        crate::service::HedgeMarketRegime::TrendShock
    );

    let t_shock = t0 + 21_000;
    c.tick(t_shock).expect("maintenance tick");
    assert_eq!(
        c.ome().get(&resting_id).map(|o| o.status),
        Some(OrderStatus::Live),
        "pair TrendShock must not cancel resting single-leg convex Maker BUY"
    );

    let mut fresh_req = fault_order_on(
        "tok-eth-up",
        "ETH",
        "up",
        dec!(0.32),
        dec!(20),
        "ts-single-leg-2",
    );
    fresh_req.condition_id = "cond-ts-eth".into();
    fresh_req.mode = FillPolicy::Maker;
    fresh_req.strategy = "reversion_fade_5m_maker".into();
    let (_, fresh_status) = c
        .place(fresh_req, -1, t_shock + 1_000)
        .expect("pair TrendShock must not starve fresh single-leg convex Maker BUY");
    assert_eq!(fresh_status, OrderStatus::Live);

    // 2. Direct Polymarket orderbook mid jump (>= 0.18 in 5s) on SOL DOES drain
    //    resting SOL single-leg Maker and blocks fresh SOL single-leg Maker BUY.
    let t_book = t_shock + 2_000;
    c.hedge_regime_guard
        .on_book_mid("SOL", "tok-sol-up", dec!(0.50), t_book);
    c.hedge_regime_guard
        .on_book_mid("SOL", "tok-sol-up", dec!(0.28), t_book + 1_500);
    c.tick(t_book + 1_600).expect("book shock tick");
    assert_eq!(
        c.ome().get(&resting_id).map(|o| o.status),
        Some(OrderStatus::Cancelled),
        "direct SOL book shock must cancel resting SOL single-leg Maker BUY"
    );

    let mut sol_blocked = fault_order_on(
        "tok-sol-up-2",
        "SOL",
        "up",
        dec!(0.30),
        dec!(20),
        "ts-single-leg-3",
    );
    sol_blocked.condition_id = "cond-ts-sol-2".into();
    sol_blocked.mode = FillPolicy::Maker;
    sol_blocked.strategy = "obi_pressure_5m_maker".into();
    let err = c
        .place(sol_blocked, -1, t_book + 2_000)
        .expect_err("direct SOL book shock must block fresh SOL single-leg Maker BUY");
    assert!(
        err.message.contains("maker_asset_book_shock"),
        "expected maker_asset_book_shock rejection, got: {}",
        err.message
    );
}

#[test]
fn smart_route_condition_dedup_blocks_opposite_self_hedge_and_same_asset_stack() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        positions: PositionConfig {
            max_positions: 10,
            max_positions_per_asset: 5,
            max_same_direction_per_round: 5,
            ..Default::default()
        },
        ..Default::default()
    });
    c.spot_panic_guard =
        crate::spot_panic::SpotPanicGuard::new(crate::spot_panic::SpotPanicConfig {
            auto_route: true,
            ..Default::default()
        });
    c.set_balance(dec!(1000));
    let t0 = 1_700_000_000_000i64;
    let slot = 1_700_000_000i64;
    c.spot_panic_guard.on_spot("BTC", dec!(60_000), t0);

    c.book_snapshot(
        "tok-btc-up",
        vec![(dec!(0.50), dec!(100))],
        vec![(dec!(0.52), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-btc-dn",
        vec![(dec!(0.48), dec!(100))],
        vec![(dec!(0.50), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-btc-up-2",
        vec![(dec!(0.50), dec!(100))],
        vec![(dec!(0.52), dec!(100))],
        t0,
    );

    let mut first = fault_order_on("tok-btc-up", "BTC", "up", dec!(0.50), dec!(5), "dedup-1");
    first.mode = FillPolicy::Maker;
    first.condition_id = "cond-btc-r1".into();
    first.round_slot = slot;
    first.strategy = "steady_consensus_5m_maker".into();
    c.place(first, -1, t0)
        .expect("first directional entry rests");

    // Opposite direction on the same condition_id must be blocked (no self-hedging across strategies).
    let mut opp = fault_order_on(
        "tok-btc-dn",
        "BTC",
        "down",
        dec!(0.50),
        dec!(5),
        "dedup-opp",
    );
    opp.condition_id = "cond-btc-r1".into();
    opp.round_slot = slot;
    opp.strategy = "reversion_fade_5m_maker".into();
    let err_opp = c.place(opp, 0, t0).unwrap_err();
    assert!(
        err_opp.message.contains("smart_route_condition_dedup"),
        "expected opposite-direction self-hedge block, got: {err_opp}"
    );

    // Same direction on the same asset in the same round must be blocked even with a different condition_id.
    let mut stack = fault_order_on(
        "tok-btc-up-2",
        "BTC",
        "up",
        dec!(0.52),
        dec!(5),
        "dedup-stack",
    );
    stack.condition_id = "cond-btc-alt".into();
    stack.round_slot = slot;
    stack.strategy = "calm_favorite_5m_maker".into();
    let err_stack = c.place(stack, 0, t0).unwrap_err();
    assert!(
        err_stack.message.contains("smart_route_condition_dedup"),
        "expected same-asset same-direction stacking block, got: {err_stack}"
    );
}

#[test]
fn pair_strategy_completion_allows_one_dollar_or_above_for_stop_loss_hedge() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        positions: PositionConfig {
            max_positions: 10,
            max_positions_per_asset: 2,
            ..Default::default()
        },
        execution_policy_path: None,
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.hedge_config.enabled = true;
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;

    // Leg 1: UP filled at 0.45.
    c.book_snapshot("tok-up", vec![], vec![(dec!(0.45), dec!(100))], t);
    let mut leg1 = fault_order_on("tok-up", "BTC", "up", dec!(0.45), dec!(10), "pair-up");
    leg1.condition_id = "cond-stop-hedge".into();
    leg1.strategy = "pair_mid_5m_maker".into();
    let (_, st1) = c.place(leg1, 0, t).expect("first leg fills");
    assert_eq!(st1, OrderStatus::Filled);

    // Leg 2 at 0.60 makes 0.45 + 0.60 = 1.05 (final-90s stop-loss symmetry hedge) —
    // kernel must NOT reject pair_* completion at A + B >= 1.00.
    c.book_snapshot(
        "tok-dn",
        vec![(dec!(0.59), dec!(100))],
        vec![(dec!(0.60), dec!(100))],
        t,
    );
    let mut leg2_rescue = fault_order_on(
        "tok-dn",
        "BTC",
        "down",
        dec!(0.60),
        dec!(10),
        "pair-dn-rescue",
    );
    leg2_rescue.condition_id = "cond-stop-hedge".into();
    leg2_rescue.mode = FillPolicy::Taker;
    leg2_rescue.strategy = "pair_mid_5m_maker".into();
    let (_, st2) = c
        .place(leg2_rescue, 0, t)
        .expect("pair_* completion at A + B >= 1.00 must be allowed as a stop-loss hedge");
    assert_eq!(st2, OrderStatus::Filled);

    // Non-pair strategies are also no longer blocked by a kernel pair-cost cap;
    // pair economics are delegated to strategies.
    c.book_snapshot("tok-sa-up", vec![], vec![(dec!(0.60), dec!(100))], t);
    let mut sa1 = fault_order_on("tok-sa-up", "ETH", "up", dec!(0.60), dec!(5), "sa-up");
    sa1.condition_id = "cond-sa".into();
    sa1.strategy = "spread_arb".into();
    c.place(sa1, 0, t).expect("spread_arb leg 1 fills");

    c.book_snapshot("tok-sa-dn", vec![], vec![(dec!(0.45), dec!(100))], t);
    let mut sa2 = fault_order_on("tok-sa-dn", "ETH", "down", dec!(0.45), dec!(5), "sa-dn");
    sa2.condition_id = "cond-sa".into();
    sa2.strategy = "spread_arb".into();
    let (_, sa_st2) = c
        .place(sa2, 0, t)
        .expect("kernel no longer enforces pair-cost cap");
    assert_eq!(sa_st2, OrderStatus::Filled);
}

#[test]
fn raw_spot_quote_fade_cancels_resting_maker_buy_ahead_of_toxic_flow() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));
    let t0 = 1_700_000_000_000i64;

    // Rest a passive Maker UP BUY at 0.85 (best_ask = 0.87) and a Maker DOWN BUY at 0.14 (best_ask = 0.16).
    c.book_snapshot(
        "tok-qf-up",
        vec![(dec!(0.85), dec!(100))],
        vec![(dec!(0.87), dec!(100))],
        t0,
    );
    c.book_snapshot(
        "tok-qf-dn",
        vec![(dec!(0.14), dec!(100))],
        vec![(dec!(0.16), dec!(100))],
        t0,
    );
    let mut up_req = fault_order_on("tok-qf-up", "BTC", "up", dec!(0.85), dec!(10), "qf-up");
    up_req.mode = FillPolicy::Maker;
    up_req.strategy = "late_drift_5m_maker".into();
    let (up_id, st_up) = c.place(up_req, -1, t0).expect("up maker rests");
    assert_eq!(st_up, OrderStatus::Live);

    let mut dn_req = fault_order_on("tok-qf-dn", "BTC", "down", dec!(0.14), dec!(10), "qf-dn");
    dn_req.mode = FillPolicy::Maker;
    dn_req.strategy = "trend_pullback_5m_maker".into();
    let (dn_id, st_dn) = c.place(dn_req, -1, t0).expect("down maker rests");
    assert_eq!(st_dn, OrderStatus::Live);

    // Feed zero-lag BTC:RAW dropping -16 bps in 1s -> cancels resting UP Maker immediately,
    // while leaving favorable DOWN Maker resting.
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(60000),
            now_ms: t0,
            trade_time: Some(t0),
        },
        t0,
    );
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(59904),
            now_ms: t0 + 1_000,
            trade_time: Some(t0 + 1_000),
        },
        t0 + 1_000,
    );
    assert_eq!(
        c.ome.get(&up_id).unwrap().status,
        OrderStatus::Cancelled,
        "adverse raw spot drop must cancel resting UP maker via Quote Fade"
    );
    assert_eq!(
        c.ome.get(&dn_id).unwrap().status,
        OrderStatus::Live,
        "favorable raw spot drop must not cancel resting DOWN maker"
    );
}

#[test]
fn fair_value_veto_and_toxic_pause_block_negative_ev_entries() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        engine_enabled: true,
        dry_seed_balance: dec!(1000),
        ..Default::default()
    });
    let cfg_clone = c.config.clone();
    cfg_clone.install_engine(&mut c).expect("engine");
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));

    let slot = 5_700_000i64;
    let t_open = slot * 300_000;
    // Seed strike K = 60000 at round open, then BTC trades well below strike (59800) with 20s left.
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(60000),
            now_ms: t_open + 1_000,
            trade_time: Some(t_open + 1_000),
        },
        t_open + 1_000,
    );
    for sec in 240..=280 {
        let ts = t_open + sec * 1_000;
        c.engine_on_data(
            crate::engine::DataEvent::Spot {
                asset: "BTC:RAW".into(),
                price: dec!(59800),
                now_ms: ts,
                trade_time: Some(ts),
            },
            ts,
        );
    }
    let t_now = t_open + 280_000;
    // Tell engine time_left_sec = 20 via a round market feed.
    c.engine_on_data(
        crate::engine::DataEvent::RoundMarkets {
            markets: vec![crate::model::CryptoMarket {
                asset: "BTC".into(),
                condition_id: "cond-fv".into(),
                question_id: "q-fv".into(),
                up_token_id: "tok-fv-up".into(),
                down_token_id: "tok-fv-dn".into(),
                up_price: dec!(0.50),
                down_price: dec!(0.50),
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
    c.book_snapshot("tok-fv-up", vec![], vec![(dec!(0.85), dec!(100))], t_now);
    let mut bad_up = fault_order_on("tok-fv-up", "BTC", "up", dec!(0.85), dec!(5), "fv-bad");
    bad_up.round_slot = slot;
    bad_up.strategy = "late_drift_5m_maker".into();
    let err = c.place(bad_up, 0, t_now).unwrap_err();
    assert!(
        err.message.contains("fair_value_negative_ev"),
        "overpriced UP entry well above Asian fair prob must be vetoed, got: {err}"
    );

    // Toxic-fill pause blocks strategy immediately until expiry.
    c.toxic_paused_until_ms
        .insert("trend_pullback_5m_maker".into(), t_now + 60_000);
    c.book_snapshot("tok-fv-dn", vec![], vec![(dec!(0.85), dec!(100))], t_now);
    let mut paused = fault_order_on("tok-fv-dn", "BTC", "down", dec!(0.85), dec!(5), "tox-p");
    paused.round_slot = slot;
    paused.strategy = "trend_pullback_5m_maker".into();
    let err_tox = c.place(paused, 0, t_now).unwrap_err();
    assert!(
        err_tox.message.contains("toxic_fill_rate_pause"),
        "toxic-paused strategy must be blocked, got: {err_tox}"
    );
}

#[test]
fn tiered_quant_sizing_uses_total_equity_allows_kelly_upside_and_respects_probation() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        min_shares: dec!(10),
        max_shares: dec!(10),
        dry_seed_balance: dec!(100),
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::default();
    c.set_balance(dec!(100));
    let slot = 5_700_000i64;
    let t_open = slot * 300_000;
    let t_now = t_open + 200_000;

    // Seed official strike K = 60000, spot rallies to 60120 (+20bps) -> high UP fair prob.
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(60000),
            now_ms: t_open + 1_000,
            trade_time: Some(t_open + 1_000),
        },
        t_open + 1_000,
    );
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(60120),
            now_ms: t_now,
            trade_time: Some(t_now),
        },
        t_now,
    );

    // 1. Open a $25 position (cash drops $100 -> ~$74.125 after taker fee, while total equity remains ~$99.125).
    c.book_snapshot("tok-eq", vec![], vec![(dec!(0.50), dec!(500))], t_now);
    let mut seed_req = fault_order_on("tok-eq", "ETH", "up", dec!(0.50), dec!(50), "eq-seed");
    seed_req.round_slot = slot;
    c.place(seed_req, 0, t_now).expect("seed open");
    assert!(c.ledger().balance() < dec!(76));
    assert!(
        c.account_total_equity(&crate::model::default_account_id()) > dec!(99),
        "total equity must preserve open position cost basis"
    );

    // 2. Strong positive Kelly edge at 0.55 (fair prob > 0.80) scales UP above 10 shares
    //    for a core steady strategy even though cash balance fell to $75 (total equity is still $100 -> dd_scale = 1.0).
    let mut strong = fault_order_on("tok-up-k", "BTC", "up", dec!(0.55), dec!(10), "kelly-up");
    strong.mode = FillPolicy::Maker;
    strong.strategy = "steady_consensus_5m_maker".into();
    strong.round_slot = slot;
    assert!(c.apply_tiered_quant_sizing(
        &mut strong,
        "steady_consensus_5m_maker",
        100,
        true,
        t_now
    ));
    assert!(
        strong.size > dec!(10) && strong.size <= dec!(13.5),
        "positive Kelly edge must scale above default 10 shares, got {}",
        strong.size
    );

    // 2b. Low-price contrarian/fade maker carries 0.65x strategy-group throttle under auto_route,
    //     sizing strictly smaller than the core steady strategy under identical edge.
    c.spot_panic_guard.set_auto_route(true);
    let mut fade = fault_order_on(
        "tok-up-fade",
        "BTC",
        "up",
        dec!(0.55),
        dec!(10),
        "kelly-fade",
    );
    fade.mode = FillPolicy::Maker;
    fade.strategy = "reversion_fade_5m_maker".into();
    fade.round_slot = slot;
    assert!(c.apply_tiered_quant_sizing(&mut fade, "reversion_fade_5m_maker", 100, true, t_now));
    assert!(
        fade.size < strong.size,
        "contrarian fade strategy must size smaller ({}) than core steady ({}) under auto_route",
        fade.size,
        strong.size
    );
    c.spot_panic_guard.set_auto_route(false);

    // 3. Admitted Probation strategy applies 0.25x throttle and is NOT clobbered back to min_shares=10.
    c.lifecycle_registry.admit("late_drift_5m_maker");
    let mut prob_req = fault_order_on("tok-prob", "BTC", "up", dec!(0.55), dec!(10), "prob-sz");
    prob_req.mode = FillPolicy::Maker;
    prob_req.strategy = "late_drift_5m_maker".into();
    prob_req.round_slot = slot;
    assert!(c.apply_tiered_quant_sizing(&mut prob_req, "late_drift_5m_maker", 100, true, t_now));
    assert!(
        prob_req.size < dec!(10),
        "probation throttle must downsize below default min_shares=10, got {}",
        prob_req.size
    );
}

#[test]
fn cross_horizon_overlapping_same_direction_counts_toward_correlation_cap() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        default_round_duration_sec: 300,
        round_duration_sec: 300,
        positions: PositionConfig {
            max_positions: 10,
            max_same_direction_per_round: 2,
            ..Default::default()
        },
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;
    let slot_5m = 1_700_000_000i64;

    // Two live UP bets in the active 5m window `[t, t+300s]`.
    for (tok, asset, key) in [("tok-c-btc", "BTC", "ch-1"), ("tok-c-eth", "ETH", "ch-2")] {
        c.book_snapshot(tok, vec![], vec![(dec!(0.60), dec!(500))], t);
        let mut req = fault_order_on(tok, asset, "up", dec!(0.60), dec!(5), key);
        req.round_slot = slot_5m;
        c.place(req, 0, t).expect("initial two bets allowed");
    }

    // Overlapping cross-horizon slot starting 150s into the same active window must be blocked.
    c.book_snapshot("tok-c-sol", vec![], vec![(dec!(0.60), dec!(500))], t);
    let mut overlap = fault_order_on("tok-c-sol", "SOL", "up", dec!(0.60), dec!(5), "ch-3");
    overlap.round_slot = slot_5m + 150;
    let err = c.place(overlap, 0, t).unwrap_err();
    assert!(
        err.message.contains("same_direction_round_cap"),
        "overlapping cross-horizon same-direction bet must be rejected, got: {err}"
    );
}

#[test]
fn smart_route_taker_upgrade_and_condition_dedup_respect_spread_and_tail_cap() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        default_round_duration_sec: 300,
        round_duration_sec: 300,
        ..Default::default()
    });
    let sp_cfg = crate::spot_panic::SpotPanicConfig {
        auto_route: true,
        ..Default::default()
    };
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::new(sp_cfg);
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;

    // 1. Tight 2c book (0.88 / 0.90) upgrades high-prob directional Maker to Taker at 0.90.
    c.book_snapshot(
        "tok-tight",
        vec![(dec!(0.88), dec!(200))],
        vec![(dec!(0.90), dec!(200))],
        t,
    );
    let mut req = fault_order_on("tok-tight", "BTC", "up", dec!(0.88), dec!(10), "sr-upg-1");
    req.mode = FillPolicy::Maker;
    req.strategy = "trend_pullback_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut req, 90);
    assert_eq!(req.mode, FillPolicy::Taker);
    assert_eq!(req.price, dec!(0.90));

    // 2. Outside terminal 45s lock-in window, do not cross above 0.93 early tail cap
    //    (prevents bumping 0.92 -> 0.94 only to be rejected by asymmetric-tail gate).
    c.book_snapshot(
        "tok-cap",
        vec![(dec!(0.92), dec!(200))],
        vec![(dec!(0.94), dec!(200))],
        t,
    );
    let mut early_req = fault_order_on("tok-cap", "BTC", "up", dec!(0.92), dec!(10), "sr-upg-2");
    early_req.mode = FillPolicy::Maker;
    early_req.strategy = "trend_pullback_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut early_req, 90);
    assert_eq!(early_req.mode, FillPolicy::Maker);
    assert_eq!(early_req.price, dec!(0.92));

    // Inside final 45s lock-in window, crossing to 0.94 IS permitted.
    c.apply_smart_route_execution_upgrade(&mut early_req, 35);
    assert_eq!(early_req.mode, FillPolicy::Taker);
    assert_eq!(early_req.price, dec!(0.94));

    // 3. Wide spread (4c > 2c) and pair_* strategies must stay Maker.
    c.book_snapshot(
        "tok-wide",
        vec![(dec!(0.86), dec!(200))],
        vec![(dec!(0.90), dec!(200))],
        t,
    );
    let mut wide_req = fault_order_on("tok-wide", "BTC", "up", dec!(0.86), dec!(10), "sr-upg-3");
    wide_req.mode = FillPolicy::Maker;
    wide_req.strategy = "late_drift_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut wide_req, 90);
    assert_eq!(wide_req.mode, FillPolicy::Maker);

    let mut pair_req = fault_order_on("tok-tight", "BTC", "up", dec!(0.88), dec!(10), "sr-upg-4");
    pair_req.mode = FillPolicy::Maker;
    pair_req.strategy = "pair_passive_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut pair_req, 90);
    assert_eq!(pair_req.mode, FillPolicy::Maker);
}

#[test]
fn smart_route_upgrade_gates_on_l2_depth_impact_and_adverse_obi() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        default_round_duration_sec: 300,
        round_duration_sec: 300,
        ..Default::default()
    });
    c.spot_panic_guard =
        crate::spot_panic::SpotPanicGuard::new(crate::spot_panic::SpotPanicConfig {
            auto_route: true,
            ..Default::default()
        });
    c.set_balance(dec!(1000));
    let t = 1_700_000_000_000i64;

    // 1. Thin top ask (only 2 shares at 0.90, next ask 0.95 > max_cross 0.90):
    //    cannot cover 10 shares within max_cross -> stays Maker.
    c.book_snapshot(
        "tok-thin",
        vec![(dec!(0.88), dec!(200))],
        vec![(dec!(0.90), dec!(2)), (dec!(0.95), dec!(50))],
        t,
    );
    let mut thin_req = fault_order_on("tok-thin", "BTC", "up", dec!(0.88), dec!(10), "sr-l2-1");
    thin_req.mode = FillPolicy::Maker;
    thin_req.strategy = "trend_pullback_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut thin_req, 90);
    assert_eq!(thin_req.mode, FillPolicy::Maker);

    // 2. Multi-level sweep inside max_cross (0.91) with excessive impact:
    //    2 @ 0.89 + 8 @ 0.91 -> vwap = 0.906, impact = 0.016 > 0.01 -> stays Maker.
    c.book_snapshot(
        "tok-impact",
        vec![(dec!(0.88), dec!(100))],
        vec![(dec!(0.89), dec!(2)), (dec!(0.91), dec!(50))],
        t,
    );
    let mut impact_req = fault_order_on("tok-impact", "BTC", "up", dec!(0.89), dec!(10), "sr-l2-2");
    impact_req.mode = FillPolicy::Maker;
    impact_req.strategy = "trend_pullback_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut impact_req, 90);
    assert_eq!(impact_req.mode, FillPolicy::Maker);

    // 3. Multi-level sweep with bounded impact (6 @ 0.89 + 4 @ 0.90 -> vwap = 0.894,
    //    impact = 0.004 <= 0.01, worst = 0.90 <= max_cross): upgrades cleanly to Taker @ 0.90.
    c.book_snapshot(
        "tok-ok-walk",
        vec![(dec!(0.88), dec!(100))],
        vec![(dec!(0.89), dec!(6)), (dec!(0.90), dec!(50))],
        t,
    );
    let mut walk_req = fault_order_on("tok-ok-walk", "BTC", "up", dec!(0.88), dec!(10), "sr-l2-3");
    walk_req.mode = FillPolicy::Maker;
    walk_req.strategy = "trend_pullback_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut walk_req, 90);
    assert_eq!(walk_req.mode, FillPolicy::Taker);
    assert_eq!(walk_req.price, dec!(0.90));

    // 4. Heavy ask-wall adverse OBI (bid 20 vs ask 200 -> OBI = -0.818 <= -0.60):
    //    refuses to pay spread into toxic supply -> stays Maker.
    c.book_snapshot(
        "tok-obi-wall",
        vec![(dec!(0.88), dec!(20))],
        vec![(dec!(0.90), dec!(200))],
        t,
    );
    let mut wall_req = fault_order_on("tok-obi-wall", "BTC", "up", dec!(0.88), dec!(10), "sr-l2-4");
    wall_req.mode = FillPolicy::Maker;
    wall_req.strategy = "trend_pullback_5m_maker".into();
    c.apply_smart_route_execution_upgrade(&mut wall_req, 90);
    assert_eq!(wall_req.mode, FillPolicy::Maker);
}

#[test]
fn l2_depth_walk_impact_penalizes_ev_admission_and_obi_throttles_kelly_sizing() {
    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        engine_enabled: true,
        min_shares: dec!(10),
        max_shares: dec!(10),
        dry_seed_balance: dec!(1000),
        default_round_duration_sec: 300,
        round_duration_sec: 300,
        ..Default::default()
    });
    let cfg_clone = c.config.clone();
    cfg_clone.install_engine(&mut c).expect("engine");
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));

    let slot = 5_700_000i64;
    let t_open = slot * 300_000;
    let t_now = t_open + 200_000;
    // Seed strike K = 60000 and mild rally to 60060 (+10 bps) with 100s left -> fair_prob ~0.75-0.85.
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC".into(),
            price: dec!(60000),
            now_ms: t_open + 1_000,
            trade_time: Some(t_open + 1_000),
        },
        t_open + 1_000,
    );
    c.engine_on_data(
        crate::engine::DataEvent::Spot {
            asset: "BTC:RAW".into(),
            price: dec!(60060),
            now_ms: t_now,
            trade_time: Some(t_now),
        },
        t_now,
    );
    c.engine_on_data(
        crate::engine::DataEvent::RoundMarkets {
            markets: vec![crate::model::CryptoMarket {
                asset: "BTC".into(),
                condition_id: "cond-l2-ev".into(),
                question_id: "q-l2-ev".into(),
                up_token_id: "tok-l2-ev".into(),
                down_token_id: "tok-l2-ev-dn".into(),
                up_price: dec!(0.70),
                down_price: dec!(0.30),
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
    let est = c
        .fair_value_engine
        .estimate_fair_prob_for_duration("BTC", false, slot, 300, 100, t_now)
        .expect("fair prob estimate available");
    assert!(est.fair_prob < dec!(0.50));
    // Wrong-side DOWN token: thin 2-share top ask + 50 shares at 0.96 pushes
    // sweep VWAP > fair_prob + 0.35, triggering fair_value_negative_ev.
    let top_px = (est.fair_prob + dec!(0.10)).round_dp(2).min(dec!(0.55));
    c.book_snapshot(
        "tok-l2-ev-dn",
        vec![(top_px - dec!(0.02), dec!(100))],
        vec![(top_px, dec!(2)), (dec!(0.96), dec!(50))],
        t_now,
    );
    let mut sweep_bad =
        fault_order_on("tok-l2-ev-dn", "BTC", "down", top_px, dec!(10), "l2-ev-bad");
    sweep_bad.mode = FillPolicy::Taker;
    sweep_bad.round_slot = slot;
    sweep_bad.strategy = "late_drift_5m_maker".into();
    let err = c.place(sweep_bad, 0, t_now).unwrap_err();
    assert!(
        err.message.contains("fair_value_negative_ev"),
        "L2 sweep VWAP above fair_prob must trigger fair_value_negative_ev, got: {err}"
    );

    // Severe adverse OBI (bid 10 vs ask 200 -> OBI = -0.905 <= -0.75) caps Kelly upside
    // and applies 0.75x caution throttle on opening BUY sizing.
    c.book_snapshot(
        "tok-l2-obi",
        vec![(dec!(0.54), dec!(10))],
        vec![(dec!(0.55), dec!(200))],
        t_now,
    );
    let mut obi_req = fault_order_on("tok-l2-obi", "BTC", "up", dec!(0.55), dec!(10), "l2-obi");
    obi_req.mode = FillPolicy::Maker;
    obi_req.strategy = "reversion_fade_5m_maker".into();
    obi_req.round_slot = slot;
    assert!(c.apply_tiered_quant_sizing(&mut obi_req, "reversion_fade_5m_maker", 100, true, t_now));
    assert!(
        obi_req.size < dec!(10),
        "severe ask-wall OBI must cap Kelly upside and throttle size below 10, got {}",
        obi_req.size
    );
}

#[test]
fn strict_ev_admission_small_bankroll_floor_and_account_isolated_bulkhead() {
    let mut cfg = CoreConfig {
        mode: Mode::Live,
        ..Default::default()
    };
    cfg.positions.max_positions = 20;
    cfg.positions.max_same_direction_per_round = 20;
    let mut c = Core::new(cfg);
    c.accounts.seed_all(dec!(100));
    c.spot_panic_guard.set_auto_route(true);

    let slot = 1_700_000_100_i64;
    let t_open = slot * 1_000;
    let t_now = t_open + 180_000;
    c.fair_value_engine
        .seed_official_strike("BTC", 300, slot, dec!(100_000));
    c.fair_value_engine.on_raw_spot("BTC", dec!(99_700), t_now);
    c.engine_on_data(
        crate::engine::DataEvent::RoundMarkets {
            markets: vec![crate::model::CryptoMarket {
                asset: "BTC".into(),
                condition_id: "cond-strict-ev".into(),
                question_id: "q-strict-ev".into(),
                up_token_id: "tok-strict-ev".into(),
                down_token_id: "tok-strict-ev-dn".into(),
                up_price: dec!(0.50),
                down_price: dec!(0.50),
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
    c.book_snapshot(
        "tok-strict-ev",
        vec![(dec!(0.59), dec!(100))],
        vec![(dec!(0.61), dec!(100))],
        t_now,
    );

    // 1. Extreme wrong-side EV guardrail rejects buying UP @ 0.60 when spot is
    // well below strike (fair_prob < 0.50 and eff_px - fair_prob > 0.35).
    let mut neg_ev_req =
        fault_order_on("tok-strict-ev", "BTC", "up", dec!(0.60), dec!(5), "k-negev");
    neg_ev_req.mode = FillPolicy::Maker;
    neg_ev_req.round_slot = slot;
    neg_ev_req.strategy = "late_drift_5m_maker".into();
    let err = c.place(neg_ev_req, -1, t_now).unwrap_err();
    assert!(
        err.message.contains("fair_value_negative_ev"),
        "extreme wrong-side negative EV must be rejected, got: {err}"
    );

    // 2. Active spot plane that becomes stale (no fresh estimate) must fail closed.
    let stale_now = t_now + 60_000;
    c.book_snapshot(
        "tok-strict-ev",
        vec![(dec!(0.45), dec!(100))],
        vec![(dec!(0.47), dec!(100))],
        stale_now,
    );
    let mut stale_req =
        fault_order_on("tok-strict-ev", "BTC", "up", dec!(0.45), dec!(5), "k-stale");
    stale_req.mode = FillPolicy::Maker;
    stale_req.round_slot = slot;
    stale_req.strategy = "late_drift_5m_maker".into();
    let err_stale = c.place(stale_req, -1, stale_now).unwrap_err();
    assert!(
        err_stale.message.contains("fair_value_unavailable"),
        "stale active spot feed must fail closed rather than skipping EV check, got: {err_stale}"
    );

    // 3. Small-bankroll 5-share floor integrity: when drawdown + probation throttles
    // compress a 5-share Live Polymarket order to <= 50%, sizing MUST return false
    // (skip) instead of snapping back up to 5 full shares.
    c.lifecycle_registry.admit("prob_small_maker");
    c.account_peak_equity
        .insert(default_account_id().to_string(), dec!(150));
    let mut small_req =
        fault_order_on("tok-strict-ev", "BTC", "up", dec!(0.45), dec!(5), "k-small");
    small_req.mode = FillPolicy::Maker;
    small_req.strategy = "prob_small_maker".into();
    small_req.round_slot = slot;
    let keep = c.apply_tiered_quant_sizing(&mut small_req, "prob_small_maker", 120, true, t_now);
    assert!(
        !keep,
        "heavily throttled 5-share Live Polymarket order must skip rather than snap up to 5 shares"
    );

    // 4. Account-isolated dynamic bulkhead weights: verified wins in account B
    // must not tilt capital allocation weights for account A.
    let bh = crate::risk::bulkhead::BulkheadConfig {
        enabled: true,
        ..Default::default()
    };
    c.set_risk_bulkhead(bh).unwrap();
    let acct_a = crate::model::AccountId::from("acct_a");
    let acct_b = crate::model::AccountId::from("acct_b");
    let mut trades_b = std::collections::VecDeque::new();
    for i in 0..25 {
        let net = dec!(3.0) + Decimal::from(i % 3) * dec!(0.1);
        trades_b.push_back(crate::trade::TradeRecord {
            id: format!("t-b-{i}"),
            strategy: "late_drift_5m_maker".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            token_id: "tok".into(),
            condition_id: "cond".into(),
            account_id: acct_b.clone(),
            entry_price: dec!(0.50),
            exit_price: dec!(0.80),
            shares: dec!(10),
            cost_usd: dec!(5.0),
            gross_pnl_usd: net,
            entry_fee_pct: Decimal::ZERO,
            exit_fee_pct: Decimal::ZERO,
            fees_usd: Decimal::ZERO,
            net_pnl_usd: net,
            net_pnl_pct: dec!(60.0),
            hold_time_sec: 120,
            entry_time: t_now + i - 120_000,
            exit_time: t_now + i,
            exit_reason: "settlement".into(),
            was_maker_entry: true,
            was_maker_exit: false,
            market_price_at_entry: dec!(0.50),
            market_price_at_exit: dec!(0.80),
            high_pnl_pct: dec!(60.0),
            low_pnl_pct: Decimal::ZERO,
            venue: "polymarket".into(),
            source: "venue".into(),
            original_fallback_price: None,
            price_source: String::new(),
        });
    }
    c.recent_verified_trades
        .insert("late_drift_5m_maker".into(), trades_b);
    let w_a = c.dynamic_bulkhead_weights_for_account(&acct_a);
    let w_b = c.dynamic_bulkhead_weights_for_account(&acct_b);
    let dir_a = w_a
        .iter()
        .find(|w| w.category == crate::risk::bulkhead::StrategyCategory::Directional)
        .unwrap();
    let dir_b = w_b
        .iter()
        .find(|w| w.category == crate::risk::bulkhead::StrategyCategory::Directional)
        .unwrap();
    assert_eq!(
        dir_a.closed_trades, 0,
        "account A must not see account B trades"
    );
    assert_eq!(dir_b.closed_trades, 25, "account B sees its own 25 trades");
    assert!(
        dir_b.effective_pct > dir_a.effective_pct,
        "account B directional weight ({}) should tilt above cold account A ({})",
        dir_b.effective_pct,
        dir_a.effective_pct
    );
}

#[test]
fn bulkhead_category_drawdown_rolls_over_at_utc_midnight_and_clears_on_reset() {
    use crate::model::{Fill, FillStatus};
    use crate::risk::bulkhead::{BulkheadConfig, StrategyCategory};

    let mut c = Core::new(CoreConfig {
        mode: Mode::Live,
        risk: RiskConfig {
            max_order_notional: dec!(500),
            ..Default::default()
        },
        positions: PositionConfig {
            max_positions: 10,
            ..Default::default()
        },
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));
    c.set_risk_bulkhead(BulkheadConfig::multi_modal_default())
        .unwrap();
    c.slow_mm.set_live_entries_allowed(true);

    // Day 0: passive_market_maker buys 100 @ 0.80 ($80) and exits @ 0.30 ($30)
    // => -$50 realized loss (> 15% of MarketMaking's $300 pot = -$45).
    let mut buy = fault_order_on("tok-bh-mm", "BTC", "up", dec!(0.80), dec!(100), "k-bh-buy");
    buy.mode = FillPolicy::Maker;
    buy.strategy = "passive_market_maker".into();
    let (buy_id, _) = c.place_pending(buy, 1_000).unwrap();
    c.confirm_live(&buy_id, 1_000).unwrap();
    c.ingest_fill(
        Fill {
            order_id: buy_id,
            trade_id: Some("tr-bh-buy".into()),
            token_id: "tok-bh-mm".into(),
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

    let mut sell = fault_order_on(
        "tok-bh-mm",
        "BTC",
        "up",
        dec!(0.30),
        dec!(100),
        "exit:tok-bh-mm",
    );
    sell.side = Side::Sell;
    sell.mode = FillPolicy::Maker;
    sell.strategy = "passive_market_maker".into();
    let (sell_id, _) = c.place_pending(sell, 1_200).unwrap();
    c.confirm_live(&sell_id, 1_200).unwrap();
    c.ingest_fill(
        Fill {
            order_id: sell_id,
            trade_id: Some("tr-bh-sell".into()),
            token_id: "tok-bh-mm".into(),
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

    let day0 = c.bulkhead_exposure_summary("default");
    let mm0 = day0
        .buckets
        .iter()
        .find(|b| b.category == StrategyCategory::MarketMaking)
        .unwrap();
    assert!(mm0.halted, "MM bulkhead must halt on Day 0 drawdown breach");
    assert_eq!(mm0.realized_pnl_usd, dec!(-50));

    // Stamp Day 0 clock, then roll across UTC midnight to Day 1: yesterday's
    // drawdown must clear cleanly so the category does not stay bricked.
    let _ = c.tick(1_400);
    let day0_after_tick = c.bulkhead_exposure_summary("default");
    assert!(
        day0_after_tick
            .buckets
            .iter()
            .find(|b| b.category == StrategyCategory::MarketMaking)
            .unwrap()
            .halted
    );
    let day1_ts = crate::position::DAY_MS + 5_000;
    let _ = c.tick(day1_ts);
    let day1 = c.bulkhead_exposure_summary("default");
    let mm1 = day1
        .buckets
        .iter()
        .find(|b| b.category == StrategyCategory::MarketMaking)
        .unwrap();
    assert!(
        !mm1.halted,
        "MM bulkhead must reset cleanly on a new UTC day"
    );
    assert_eq!(mm1.realized_pnl_usd, Decimal::ZERO);
}

#[test]
fn engine_evaluate_cancels_resting_buy_same_tick_on_strategy_break() {
    use crate::engine::{Engine, EngineConfig};
    use crate::model::OrderbookSnapshot;
    use crate::signal::TradeSignal;
    use crate::strategies::{EngineStrategy, StrategyCtx};

    struct ToxicBreakStrategy {
        token: String,
        pending: Vec<(String, Decimal)>,
    }
    impl EngineStrategy for ToxicBreakStrategy {
        fn name(&self) -> &str {
            "passive_market_maker"
        }
        fn on_book(&mut self, _token_id: &str, _snap: &OrderbookSnapshot, _now_ms: i64) {}
        fn on_round(&mut self, _slot: i64, _time_left_sec: i64, _now_ms: i64) {}
        fn find_candidates(&mut self, _ctx: &StrategyCtx<'_>) -> Vec<TradeSignal> {
            self.pending.push((self.token.clone(), dec!(0.50)));
            Vec::new()
        }
        fn take_breaks(&mut self) -> Vec<(String, Decimal)> {
            std::mem::take(&mut self.pending)
        }
    }

    let mut c = Core::new(CoreConfig {
        risk: RiskConfig {
            max_order_notional: dec!(100),
            ..Default::default()
        },
        dry_seed_balance: dec!(1000),
        engine_enabled: true,
        ..Default::default()
    });
    c.spot_panic_guard = crate::spot_panic::SpotPanicGuard::disabled();
    c.set_balance(dec!(1000));

    let mut engine = Engine::new(EngineConfig::default());
    engine
        .register_user_strategy(
            Box::new(ToxicBreakStrategy {
                token: "tok-mm-break".into(),
                pending: Vec::new(),
            }),
            "test".into(),
        )
        .unwrap();
    engine.set_strategy_enabled("passive_market_maker", true);
    c.enable_engine(engine);
    c.slow_mm.set_live_entries_allowed(true);

    let t = 1_700_000_000_000i64;
    c.book_snapshot(
        "tok-mm-break",
        vec![(dec!(0.48), dec!(200))],
        vec![(dec!(0.52), dec!(200))],
        t,
    );
    let mut resting = fault_order_on(
        "tok-mm-break",
        "BTC",
        "up",
        dec!(0.48),
        dec!(10),
        "k-mm-resting",
    );
    resting.mode = FillPolicy::Maker;
    resting.strategy = "passive_market_maker".into();
    let (oid, status) = c.place(resting, -1, t).unwrap();
    assert_eq!(status, OrderStatus::Live);
    assert_eq!(c.ome.live_for("tok-mm-break", Side::Buy).len(), 1);

    // One engine_evaluate cycle emits `breaks` and must cancel the resting BUY
    // on the exact same tick without waiting for a subsequent `on_data` arrival.
    c.engine_evaluate(t + 100);
    assert!(
        c.ome.live_for("tok-mm-break", Side::Buy).is_empty(),
        "resting BUY {oid} must be cancelled on the same tick strategy emits a break"
    );
}
