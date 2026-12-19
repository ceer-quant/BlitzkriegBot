//! Exit policy configuration, defaults, and static stop-loss / trail tables.

use super::BookScalarView;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

/// Exit-relevant config subset. Mirrors fields read by the TS `decideExit`.
///
/// #464: `Serialize`/`Deserialize` exist only so the wrapper
/// [`crate::position::PositionConfig`] can carry a serde-defaulted field
/// (`daily_loss_marks_unrealized`) — nothing in the kernel round-trips an
/// `ExitConfig` itself, and the derive is additive (every field type already
/// serializes).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExitConfig {
    pub force_exit_sec: i64,
    pub min_time_left_sec: i64,
    pub take_profit_pct: Decimal,
    /// Price ceiling take-profit (0 disables; default `0.98`): once the live
    /// executable bid reaches this price and is above `entry_price`, bank the
    /// near-certain binary win immediately as a taker instead of risking a
    /// last-second reversal to `$0.00` for the final 1–2 cents.
    pub ceiling_tp_price: Decimal,
    /// Absolute price floor stop-loss (0 disables; default `0.15`): the
    /// symmetric mirror of `ceiling_tp_price`. Once the confirmed stop
    /// reference drops to or below this absolute price (when
    /// `entry_price > floor_stop_price`), exit immediately as a taker.
    /// Gives consistent tail protection across high-price ($0.85) and
    /// low-price ($0.40) entries without percentage-stop distortion.
    pub floor_stop_price: Decimal,
    pub stop_loss_pct: Decimal,
    /// Percentage stop width for hold-to-settlement strategies (`0` disables;
    /// default `80` — wide tail containment so 5m binary positions avoid
    /// mid-round whipsaw and settle at 0%-fee `$1.00`/`$0.00`).
    /// Operators can still opt in hot via `risk.setExit`.
    pub holder_stop_pct: Decimal,
    /// Unrealized profit percentage that arms profit-lock protection for
    /// hold-to-settlement / simple-exit positions (`0` disables; default `30`).
    /// When set > 0, once `high_pnl_pct >= holder_breakeven_trigger_pct` and
    /// `time_left_sec > HOLDER_BREAKEVEN_MIN_TIME_LEFT_SEC`, if the wick-guarded
    /// stop reference drops back to or below the `+5%` profit-lock floor,
    /// exit immediately as a taker (`ExitReason::BreakevenLock`).
    pub holder_breakeven_trigger_pct: Decimal,
    pub simple_exit_enabled: bool,
    pub dynamic_stop_enabled: bool,
    pub stop_tighten_start_sec: i64,
    pub stop_min_pct: Decimal,
    pub trailing_enabled: bool,
    pub trailing_min_high_pct: Decimal,
    pub min_trail_pct: Decimal,
    pub proportional_trail_enabled: bool,
    pub proportional_trail_pct: Decimal,
    pub proportional_trail_min_pct: Decimal,
    pub proportional_trail_min_giveback_pct: Decimal,
    pub tight_stop_enabled: bool,
    pub tight_stop_pct: Decimal,
    pub ratchet_enabled: bool,
    pub ratchet_confirm_ticks: u32,
    pub ratchet_confirm_tolerance_pct: Decimal,
    pub max_bid_wick_pct: Decimal,
    /// How old the last known price may be to stand in for a live quote. A
    /// trigger judged on a price older than this has nothing honest to stand on
    /// and stays silent (P0 #177).
    ///
    /// This is the JUDGEMENT window and BOTH sides of the ladder read it: a
    /// protective stop may act on a remembered price inside it (#177), and a
    /// profit-side rule may judge on one inside it too (#267 — before that the
    /// profit side had no fallback at all and went blind the moment the buy side
    /// emptied). One number for both sides is the point: the two can never
    /// disagree about what the market is doing. It never prices an ORDER — see
    /// [`executable_bid`].
    pub max_last_price_age_sec: i64,
    pub stale_profit_pct: Decimal,
    pub stale_profit_bid_unchanged_sec: i64,
    pub stagnant_profit_pct: Decimal,
    pub stagnant_duration_sec: i64,
    pub depth_collapse_threshold_pct: Decimal,
    pub exit_grace_sec: i64,
    pub maker_exits_for_tp_only: bool,
    pub maker_first_exit_enabled: bool,
    /// #935 fix 2: strategy-signal exits that declare `use_maker` AND carry a
    /// profit-side reason (take_profit / trailing_stop) rest as a maker
    /// (escalating on the OME's `maker_timeout_ms` clock, like every maker).
    /// Default OFF — byte behaviour until the operator opts in (`risk.setExit`,
    /// hot). Protective reasons (stop_loss, time_exit) never convert
    /// regardless of this switch or the advisory (#915: a resting stop does
    /// not protect a crashing leg — 0/2).
    pub strategy_exit_maker_first: bool,
    /// #963: how long a maker-mode EXIT rests before it stops waiting on the
    /// maker queue and crosses as a taker — the exit's OWN escalation clock.
    ///
    /// The entry side has had one all along (`entry_maker_timeout_ms`, 5 s):
    /// an entry that cannot fill retries as a taker, while a maker exit
    /// (#936's maker-first TP, `maker_first_exit_enabled = true` shipped)
    /// rested FOREVER — the one order the operator most wants filled had no
    /// deadline at all. Three-valued, the same convention
    /// [`crate::service::escalation_delay_ms`] spells for entries: `0` = the
    /// entry default (`default_maker_timeout_ms`, the pre-#963 shape),
    /// a positive value is the clock itself (the shipped 250 ms), a NEGATIVE
    /// value is the operator's off switch (a pure-maker exit that rests until
    /// it fills or its round ends).
    pub exit_maker_timeout_ms: i64,
    /// F6: a book older than this (sec, measured against the tick's `now_ms`)
    /// must not price an exit — a stale quote is not an executable one.
    /// Snapshots with `timestamp <= 0` (synthetic tests, legacy records) are
    /// exempt because their age cannot be judged (see [`book_age_ms`]: that
    /// exemption is a deliberate choice, not an accident, and it is asserted in
    /// this module's tests). Live service books are rebuilt with
    /// `timestamp = now_ms` and are therefore always "fresh" at this layer; real
    /// receive-time preservation happens upstream.
    ///
    /// This is the PRICING window, and it is the same concept as
    /// `max_last_price_age_sec` (the JUDGEMENT window) at twice the budget
    /// (#268): a book still carries real LEVELS a remembered number has nothing
    /// behind, so a book may be read for longer. Both defaults are derived from
    /// [`QUOTE_TRUST_SEC`], so "how long may a quote speak for the market" has
    /// ONE answer, and the 30–60 s band where a stop could still act while the
    /// profit side was already blind is stated here rather than implied.
    pub max_book_age_sec: i64,
    /// Conditional stop-loss time-window guard (default `0` = disabled):
    /// when `> 0`, suppress protective `StopLoss` when `time_left_sec` is below
    /// this threshold. Disabled by default so late-round positions are never
    /// silently prevented from honoring `holder_stop_pct` / `stop_loss_pct`.
    pub stop_min_time_left_sec: i64,
    /// Conditional stop-loss spread guard (default `0.05`): when `> 0`,
    /// suppress protective `StopLoss` when the live two-sided book spread
    /// (`best_ask - best_bid`) exceeds this dollar width, avoiding blind
    /// taker hedge sweeps into temporary thin-book liquidity vacuums.
    pub stop_max_spread: Decimal,
    /// Conditional stop-loss thesis-death guard (default `true`): when `true`,
    /// `Core::run_exit_checks` only admits `StopLoss` when live spot momentum
    /// confirms movement against the position's direction (fails open if spot
    /// telemetry is unavailable).
    pub stop_require_spot_flip: bool,
    /// Smart Synthetic Hedge Exit ("用对冲来止损", default `true` = enabled):
    /// when `true`, protective and profit-lock exits compare direct SELL on the
    /// held leg's bid book against BUYing the opposite binary leg (`1 - ask`) to
    /// lock `$1.00` settlement, routing to the opposite-leg BUY whenever its net
    /// proceeds are at least as good (or held-leg bid depth is hollow) and free
    /// cash covers the opposite leg.
    pub hedge_exit_enabled: bool,
}

/// The one "how long may a quote still speak for the market" budget the two
/// windows below are derived from (#268, item 3). It is the JUDGEMENT window:
/// how old a remembered price may be before neither a stop nor a profit rule may
/// judge on it.
pub(super) const QUOTE_TRUST_SEC: i64 = 30;

/// The PRICING window: how old a book may be before its levels stop being
/// quotable. Twice the judgement budget, because a book carries real levels
/// while a remembered price has no one standing behind it.
pub(super) const BOOK_TRUST_SEC: i64 = QUOTE_TRUST_SEC * 2;

/// Default percentage stop width for hold-to-settlement strategies (`80%`).
/// Paired with `exit_grace_sec = 15`, `stop_max_spread = 0.05`, and
/// `stop_require_spot_flip = true` to absorb 5m thin-book whipsaws without
/// sacrificing catastrophic tail containment; operators can tune any field hot
/// via `risk.setExit`.
pub const HOLDS_STOP_PCT: Decimal = dec!(80);

/// Default unrealized profit (%) that arms hold-to-settlement Taker
/// breakeven-lock protection (`0` = disabled by default: on cheap 5m binary
/// options, a fixed `+5%` taker breakeven trigger pays ~9-10% round-trip taker
/// fees and chops normal noise into net losses; profit protection is handled by
/// the 0%-fee profit-hedge Maker at `+75%` plus `80%/25%` trailing backstop).
/// Operators can still opt in hot via `risk.setExit`.
pub const DEFAULT_HOLDER_BREAKEVEN_TRIGGER_PCT: Decimal = Decimal::ZERO;

/// Profit-lock floor (%) above entry when an operator explicitly enables
/// `holder_breakeven_trigger_pct > 0`.
pub const HOLDER_BREAKEVEN_LOCK_FLOOR_PCT: Decimal = dec!(5);

/// Minimum remaining round time (seconds) required for hold-to-settlement
/// profit-lock to fire (`30s`), protecting near-expiry 0%-fee settlement.
pub const HOLDER_BREAKEVEN_MIN_TIME_LEFT_SEC: i64 = 30;

/// Unrealized profit (%) at which the passive 0%-fee opposite-leg profit-hedge
/// Maker (`exit-hedge-maker:`) steps immediately to `opp_best_ask - 0.01`
/// (captures peak-side liquidity at 0% exit fee while letting normal swings
/// peak-side liquidity at 0% exit fee).
pub const HOLDER_PROFIT_HEDGE_MAKER_ARM_PCT: Decimal = dec!(75);

/// Minimum peak unrealized profit (%) that arms the pullback-stepped 0%-fee
/// profit-hedge Maker: once a winner peaks at or above `+35%` and then gives
/// back at least [`HOLDER_PROFIT_HEDGE_MAKER_PULLBACK_DROP_PCT`] from peak,
/// step the passive opposite-leg Maker immediately to `opp_best_ask - 0.01` to
/// bank 0%-fee net profit before a full reversal into stop-loss, while leaving
/// uninterrupted runners free to ride toward `+75%+` or `$1.00` settlement.
pub const HOLDER_PROFIT_HEDGE_MAKER_PULLBACK_ARM_PCT: Decimal = dec!(35);

/// Drawdown from peak unrealized profit (percentage points) that triggers the
/// pullback-stepped 0%-fee profit-hedge Maker once peak reaches
/// [`HOLDER_PROFIT_HEDGE_MAKER_PULLBACK_ARM_PCT`].
pub const HOLDER_PROFIT_HEDGE_MAKER_PULLBACK_DROP_PCT: Decimal = dec!(10);

/// Maximum opposite-leg ask-book VWAP slippage (`opp_vwap - opp_best_ask`)
/// permitted for a Taker synthetic hedge-exit sweep (`5c`). When sweeping the
/// opposite ask book causes deeper impact, the opposite book itself is a
/// liquidity black hole and Taker hedge-exit yields to direct SELL or the
/// bounded 0%-fee Maker escape channel.
pub const DEFAULT_HEDGE_EXIT_MAX_OPP_IMPACT: Decimal = dec!(0.05);

/// Hard combined complete-set cost ceiling (`entry_price + opp_vwap + hedge_fee`)
/// for Taker synthetic hedge-exit (`$1.38`). Prevents a Taker opposite-leg sweep
/// into an extreme `>= $0.90` spike or hollow-bid dislocation from locking in a
/// worse loss than posting a bounded 0%-fee Maker escape order.
pub const DEFAULT_HEDGE_EXIT_MAX_COMBINED_COST: Decimal = dec!(1.38);

/// Per-strategy comfort-zone thresholds for the 0%-fee opposite-leg
/// profit-hedge Maker: `(direct_arm_pct, pullback_arm_pct, pullback_drop_pct)`.
///
/// Cheap-convexity contrarian mean-reversion (`reversion_fade_5m_maker`) enters
/// at `0.30–0.52` targeting right-tail payoff toward `$1.00` settlement; arming
/// at `+35% / +75%` chops off its right tail and inverts its R:R. Giving it
/// `(120%, 65%, 15pp)` preserves its convexity comfort zone while keeping
/// global `hedge_exit_enabled`, near-settlement lock (`>= 0.85`), and
/// `bk_thesis_death` / `holder_stop_pct` downside protection intact.
pub fn profit_hedge_maker_thresholds(strategy: &str) -> (Decimal, Decimal, Decimal) {
    if strategy == "reversion_fade_5m_maker" {
        (dec!(120), dec!(65), dec!(15))
    } else {
        (
            HOLDER_PROFIT_HEDGE_MAKER_ARM_PCT,
            HOLDER_PROFIT_HEDGE_MAKER_PULLBACK_ARM_PCT,
            HOLDER_PROFIT_HEDGE_MAKER_PULLBACK_DROP_PCT,
        )
    }
}

/// Minimum peak unrealized profit (%) before a hold-to-settlement position arms
/// trailing take-profit (`80%`), preventing mid-round noise on cheap binary
/// contracts (`0.22-0.52`) from chopping winners out prematurely.
pub const HOLDER_TRAILING_MIN_HIGH_PCT: Decimal = dec!(80);

/// Minimum drawdown (%) from peak before a hold-to-settlement trailing stop
/// fires (`25%`), preserving right-tail convexity while still locking gains on
/// genuine reversals.
pub const HOLDER_MIN_TRAIL_PCT: Decimal = dec!(25);

impl ExitConfig {
    /// The config-in-force for a position whose strategy declared
    /// hold-to-settlement: disables fixed TP, floor/ceiling taker exits,
    /// ratchet, and `min_time_left_sec` while honoring `holder_stop_pct`,
    /// `holder_breakeven_trigger_pct`, and `trailing_enabled` so strong
    /// winners can ride to 0%-fee `$1.00` settlement yet protect floating
    /// profit on sharp pullbacks instead of reversing into tail stop-losses.
    pub fn holder_view(&self) -> ExitConfig {
        ExitConfig {
            stop_loss_pct: self.holder_stop_pct,
            stop_min_pct: self.holder_stop_pct,
            tight_stop_pct: self.holder_stop_pct,
            // Hold-to-settlement: disable mid-round fixed TP and floor/ceiling
            // taker exits so uninterrupted winners ride to 0%-fee `$1.00`
            // settlement, while inheriting `trailing_enabled` and
            // `holder_breakeven_trigger_pct` to lock gains on sharp pullbacks.
            take_profit_pct: Decimal::ZERO,
            ceiling_tp_price: Decimal::ZERO,
            floor_stop_price: Decimal::ZERO,
            simple_exit_enabled: true,
            ratchet_enabled: false,
            // Hold-to-settlement strategies enter near expiry (5-90s left) and
            // intend to hold to $1 settlement; the scanner's `min_time_left_sec`
            // (e.g. 180s scaled to 60s on 5m) must not immediately trigger a
            // `TimeExit` milliseconds after entry.
            min_time_left_sec: 0,
            // Pure Post-Only Maker exit (-1 disables maker->taker escalation)
            // so backstop take-profit on low-entry positions never pays taker
            // fees.
            exit_maker_timeout_ms: -1,
            // Calibrate holder trailing thresholds for cheap convexity contracts
            // (0.22-0.52) so normal 2-3c noise does not amputate winners, while
            // still honoring wider operator overrides.
            trailing_min_high_pct: self.trailing_min_high_pct.max(HOLDER_TRAILING_MIN_HIGH_PCT),
            min_trail_pct: self.min_trail_pct.max(HOLDER_MIN_TRAIL_PCT),
            ..self.clone()
        }
    }
}

impl Default for ExitConfig {
    fn default() -> Self {
        // Calibrated against the one proven-profitable on-chain operator the
        // replay was ever pointed at (@almach, 85k fills, SELL=0 — every exit
        // is a REDEEM or a MERGE): the profit side HOLDS to settlement and the
        // only in-flight exits are protective. Concretely:
        //   * force_exit_sec 0 = the guillotine is OFF (0 disables the rule) —
        //     the old 120s deadline amputated rounds that went on to pay;
        //   * min_time_left_sec 0 = the time exit fires only at expiry itself,
        //     i.e. "time exit" and "settlement" are the same event;
        //   * trailing_enabled false = no profit-banking sells (SELL=0); the
        //     fixed TP 100% backstop stays as the only profit-side rule.
        // The stop half is untouched (12% hard stop, tighten ramp) — containment
        // is what the ladder must keep doing. A caller that wants the pre-
        // calibration behaviour pins the old values explicitly (the tests do).
        Self {
            force_exit_sec: 0,
            min_time_left_sec: 0,
            // Fixed take-profit is a BACKSTOP only, matching Node (takeProfitPct=100):
            // normal profits are locked by the trailing stop below, while this guard
            // banks a near-certain binary win (+100%, e.g. 0.45 -> 0.90) if it ever
            // runs that far. An aggressive fixed TP (e.g. 20%) would cut winners
            // short and hand the profit-taking job back to a static level.
            take_profit_pct: dec!(100),
            ceiling_tp_price: dec!(0.98),
            floor_stop_price: dec!(0.15),
            // Was 50. A 50% stop meant a binary contract (entry ~0.40-0.45) could
            // ride to ~0.20 before exiting — a ~$2.4 loss vs a ~$0.45 median win.
            // 12% caps the loss near $0.55; the canonical exit sweep over 62
            // path-recorded trades puts SL12 as the profit/PF sweet spot.
            stop_loss_pct: dec!(12),
            // Hold-to-settlement wide tail-stop default (`80%` stop, `0%` breakeven lock);
            // operators can still tune these hot via `risk.setExit`.
            holder_stop_pct: HOLDS_STOP_PCT,
            holder_breakeven_trigger_pct: DEFAULT_HOLDER_BREAKEVEN_TRIGGER_PCT,
            // Full exit ladder by default so tight stop, ratchet floor, and
            // maker time-exit are active out of the box.
            simple_exit_enabled: false,
            dynamic_stop_enabled: true,
            stop_tighten_start_sec: 300,
            stop_min_pct: dec!(10),
            // Factory default ON: lock in profits when unrealized gains pull back.
            trailing_enabled: true,
            trailing_min_high_pct: dec!(15),
            // Node uses 10. A canonical sweep shows 8 locks profit slightly sooner
            // and raises net at essentially unchanged PF; 6 gains only ~$0.5 more
            // (within noise) at a bigger deviation from Node, so 8 is the pick.
            min_trail_pct: dec!(8),
            proportional_trail_enabled: true,
            proportional_trail_pct: dec!(15),
            proportional_trail_min_pct: dec!(15),
            proportional_trail_min_giveback_pct: dec!(3),
            tight_stop_enabled: true,
            tight_stop_pct: dec!(12),
            ratchet_enabled: true,
            ratchet_confirm_ticks: 3,
            ratchet_confirm_tolerance_pct: dec!(0.5),
            max_bid_wick_pct: dec!(8),
            // The judgement window, and now the profit side's fallback window
            // too (#267): a quote a few multiples older than the engine's 8s
            // entry budget may still JUDGE an exit rather than nothing at all
            // (see `stop_reference` and `profit_reference`).
            max_last_price_age_sec: QUOTE_TRUST_SEC,
            stale_profit_pct: dec!(20),
            stale_profit_bid_unchanged_sec: 10,
            stagnant_profit_pct: dec!(5),
            stagnant_duration_sec: 30,
            depth_collapse_threshold_pct: dec!(60),
            exit_grace_sec: 15,
            maker_exits_for_tp_only: true,
            maker_first_exit_enabled: true,
            strategy_exit_maker_first: true,
            // #963: the shipped exit-escalation clock. 250 ms is the same
            // order as the #351 fill model's live latency dial — an exit that
            // has not filled within one round-trip stops queueing and crosses.
            exit_maker_timeout_ms: 250,
            max_book_age_sec: BOOK_TRUST_SEC,
            stop_min_time_left_sec: 0,
            stop_max_spread: dec!(0.05),
            stop_require_spot_flip: true,
            // Default ON ("用对冲来止损"): protective and profit-lock exits compare
            // direct SELL against buying the opposite leg to lock `$1.00` settlement,
            // routing to whichever yields higher net proceeds (or hedging when bids
            // are hollow). Operators can still toggle it hot via `risk.setExit`.
            hedge_exit_enabled: true,
        }
    }
}

/// Conditional stop-loss guard (time-window + spread filter): returns `true`
/// when a protective `StopLoss` should be withheld to avoid dumping into
/// last-minute or wide-spread hollow bid books.
pub(super) fn conditional_stop_blocked(
    cfg: &ExitConfig,
    time_left_sec: i64,
    book: Option<&dyn BookScalarView>,
) -> bool {
    if cfg.stop_min_time_left_sec > 0 && time_left_sec < cfg.stop_min_time_left_sec {
        return true;
    }
    if cfg.stop_max_spread > Decimal::ZERO
        && let Some(b) = book
        && b.has_bids()
        && b.has_asks()
        && (b.best_ask() - b.best_bid()) > cfg.stop_max_spread
    {
        return true;
    }
    false
}

// ── Tables ──────────────────────────────────────────────────────────────────

const RATCHET_TABLE: &[(i64, i64)] = &[
    (100, 94),
    (50, 44),
    (40, 35),
    (30, 25),
    (25, 20),
    (20, 15),
    (15, 10),
    (10, 6),
    (8, 4),
    (6, 3),
    (5, 2),
    (4, 1),
    (3, 0),
    (2, -2),
    (1, -4),
];
const RATCHET_DEFAULT_FLOOR: i64 = -12;

pub fn get_ratchet_floor(confirmed_high_pct: Decimal) -> Decimal {
    for (threshold, floor) in RATCHET_TABLE {
        if confirmed_high_pct >= Decimal::from(*threshold) {
            return Decimal::from(*floor);
        }
    }
    Decimal::from(RATCHET_DEFAULT_FLOOR)
}

pub fn get_profit_trail_pct(high_pnl_pct: Decimal, cfg: &ExitConfig) -> Decimal {
    let table = if high_pnl_pct >= dec!(50) {
        dec!(15)
    } else if high_pnl_pct >= dec!(30) {
        dec!(12)
    } else if high_pnl_pct >= dec!(20) {
        dec!(9)
    } else if high_pnl_pct >= dec!(10) {
        dec!(6)
    } else if high_pnl_pct >= dec!(5) {
        dec!(4)
    } else if high_pnl_pct >= dec!(3) {
        dec!(3)
    } else {
        dec!(2)
    };

    if cfg.proportional_trail_enabled && high_pnl_pct >= cfg.proportional_trail_min_pct {
        let prop = high_pnl_pct * (cfg.proportional_trail_pct / Decimal::ONE_HUNDRED);
        return cfg.proportional_trail_min_giveback_pct.max(table.min(prop));
    }
    table
}

pub fn get_time_trail_pct(time_left_sec: i64) -> Decimal {
    if time_left_sec > 420 {
        dec!(12)
    } else if time_left_sec > 180 {
        dec!(8)
    } else {
        dec!(6)
    }
}

pub fn effective_stop_pct(base: Decimal, time_left_sec: i64, cfg: &ExitConfig) -> Decimal {
    if !cfg.dynamic_stop_enabled {
        return base;
    }
    let start = cfg.stop_tighten_start_sec;
    let floor_t = cfg.force_exit_sec.min((start - 1).max(1));
    let min_pct = base.min(cfg.stop_min_pct);
    if time_left_sec >= start {
        return base;
    }
    if time_left_sec <= floor_t {
        return min_pct;
    }
    let frac = Decimal::from(time_left_sec - floor_t) / Decimal::from(start - floor_t);
    min_pct + (base - min_pct) * frac
}

/// The stop percent the exit ladder enforces on a position whose strategy
/// declared hold-to-settlement: the holder view's numbers through the SAME
/// [`effective_stop_pct`] the ordinary path walks (which, for the holder
/// view, is flat at [`ExitConfig::holder_stop_pct`]). Called by BOTH
/// enforcement points — the position walker's overlay and the PHYSICS
/// projection — so the binding and the walker cannot quote different
/// numbers.
pub fn holder_effective_stop_pct(time_left_sec: i64, cfg: &ExitConfig) -> Decimal {
    effective_stop_pct(cfg.holder_stop_pct, time_left_sec, &cfg.holder_view())
}

/// Whipsaw oscillation stop-loss ratchet mode
/// (`BK_WHIPSAW_EXIT_MODE`: default `stop_wide` | `stop_mod` | `stop_strict` | `off`).
///
/// Tracks hysteresis-filtered loss-to-profit cycles on a position and tightens
/// the holder stop-loss cap after repeated whipsaws without clipping 0%-fee
/// profit-hedge Maker targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhipsawExitMode {
    Off,
    StopWide,
    StopMod,
    StopStrict,
}

impl WhipsawExitMode {
    pub fn active() -> Self {
        static MODE: std::sync::OnceLock<WhipsawExitMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            match std::env::var("BK_WHIPSAW_EXIT_MODE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "off" | "0" | "false" => Self::Off,
                "stop_mod" | "moderate" => Self::StopMod,
                "stop_strict" | "strict" => Self::StopStrict,
                _ => Self::StopWide,
            }
        })
    }

    /// Hysteresis thresholds `(drawdown_trigger_pct, rebound_trigger_pct)` in %:
    /// a position must dip to `-drawdown_trigger_pct` and then rebound to
    /// `+rebound_trigger_pct` to count as 1 valid whipsaw cycle.
    pub fn hysteresis_pct(self) -> (Decimal, Decimal) {
        match self {
            Self::StopStrict => (dec!(6), dec!(4)),
            _ => (dec!(8), dec!(5)),
        }
    }

    /// Tightened stop-loss cap (%) for a holder position after `rebounds`
    /// valid loss-to-profit whipsaw cycles, or `None` if stop tightening is off.
    pub fn stop_cap_pct(self, rebounds: u32) -> Option<Decimal> {
        if rebounds == 0 {
            return None;
        }
        match self {
            Self::Off => None,
            Self::StopWide => Some(if rebounds == 1 { dec!(50) } else { dec!(30) }),
            Self::StopMod => Some(if rebounds == 1 { dec!(40) } else { dec!(20) }),
            Self::StopStrict => Some(if rebounds == 1 { dec!(30) } else { dec!(15) }),
        }
    }
}

/// Cross-asset counter-consensus stop-loss shield mode
/// (`BK_COUNTER_CONSENSUS_EXIT_MODE`: default `stop_strict` | `stop_soft` | `stop_mod` | `off`).
///
/// When all 3 sibling crypto assets in the same round are decisively decided
/// against the held position's direction (via opposite-leg bid or spot
/// displacement), tightens the protective stop-loss cap and bypasses
/// `stop_require_spot_flip` without clipping 0%-fee profit-hedge Maker targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterConsensusExitMode {
    Off,
    StopSoft,
    StopMod,
    StopStrict,
}

impl CounterConsensusExitMode {
    pub fn active() -> Self {
        static MODE: std::sync::OnceLock<CounterConsensusExitMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            match std::env::var("BK_COUNTER_CONSENSUS_EXIT_MODE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "off" | "0" | "false" => Self::Off,
                "stop_soft" | "soft" => Self::StopSoft,
                "stop_mod" | "moderate" => Self::StopMod,
                _ => Self::StopStrict,
            }
        })
    }

    /// Thresholds `(sibling_opp_bid_threshold, sibling_spot_against_bps)` for
    /// classifying a sibling asset as "already decided against our position".
    pub fn sibling_decided_thresholds(self) -> (Decimal, f64) {
        match self {
            Self::StopSoft => (dec!(0.72), 5.0),
            Self::StopStrict => (dec!(0.75), 6.0),
            _ => (dec!(0.78), 10.0),
        }
    }

    /// Tightened stop-loss cap (%) when all 3 sibling coins are decisively
    /// against our position, or `None` if stop tightening is disabled.
    pub fn stop_cap_pct(self) -> Option<Decimal> {
        match self {
            Self::Off => None,
            Self::StopSoft | Self::StopMod => Some(dec!(30)),
            Self::StopStrict => Some(dec!(25)),
        }
    }
}

/// Position-weight tiered stop-loss mode (`BK_HEAVY_POS_STOP_MODE`:
/// default `on` | `off`).
///
/// Scales protective stop-loss width down for disproportionately heavy
/// positions without clipping 0%-fee profit-hedge Maker targets. Combines two
/// scale-invariant anchors (taking the tighter cap):
/// 1. Relative rolling-median weight (`pos.cost_usd / recent_median_notional_usd`):
///    - `1.5x .. < 2.2x` median notional: stop-loss capped at `50%`
///    - `>= 2.2x` median notional: stop-loss capped at `35%`
/// 2. Absolute account-equity anchor (immune to rolling-median drift when many
///    orders are large; toggleable via `BK_HEAVY_POS_EQUITY_ANCHOR=off`):
///    - `cost_usd / equity >= 2.0%` or `shares / equity >= 3.5%`: capped at `50%`
///    - `cost_usd / equity >= 3.5%` or `shares / equity >= 5.0%`: capped at `35%`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeavyPositionStopMode {
    Off,
    Tiered,
}

impl HeavyPositionStopMode {
    pub fn active() -> Self {
        static MODE: std::sync::OnceLock<HeavyPositionStopMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            match std::env::var("BK_HEAVY_POS_STOP_MODE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "off" | "0" | "false" => Self::Off,
                _ => Self::Tiered,
            }
        })
    }

    pub fn equity_anchor_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            !matches!(
                std::env::var("BK_HEAVY_POS_EQUITY_ANCHOR")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "off" | "0" | "false"
            )
        })
    }

    /// Tightened protective stop-loss cap (%) for a position whose notional
    /// weight relative to recent median order notional is `weight_ratio`.
    pub fn stop_cap_pct(self, weight_ratio: Decimal) -> Option<Decimal> {
        match self {
            Self::Off => None,
            Self::Tiered => {
                if weight_ratio >= dec!(2.2) {
                    Some(dec!(35))
                } else if weight_ratio >= dec!(1.5) {
                    Some(dec!(50))
                } else {
                    None
                }
            }
        }
    }

    /// Tightened protective stop-loss cap (%) anchored directly to account
    /// equity so rolling-median inflation cannot disable heavy-position stops.
    pub fn equity_anchor_stop_cap_pct(
        self,
        cost_usd: Decimal,
        shares: Decimal,
        account_equity: Decimal,
    ) -> Option<Decimal> {
        if self == Self::Off
            || !Self::equity_anchor_enabled()
            || account_equity <= Decimal::ZERO
            || cost_usd <= Decimal::ZERO
        {
            return None;
        }
        let cost_frac = cost_usd / account_equity;
        let share_frac = shares / account_equity;
        if cost_frac >= dec!(0.035) || share_frac >= dec!(0.05) {
            Some(dec!(35))
        } else if cost_frac >= dec!(0.020) || share_frac >= dec!(0.035) {
            Some(dec!(50))
        } else {
            None
        }
    }
}

/// Binary risk/reward symmetry stop-loss cap (`BK_RISK_SYMMETRY_STOP_MODE`:
/// default `off` | `on` / `1x` | `1.25` / `wide`).
///
/// Opt-in experimental cap: for a binary contract bought at `entry_price`,
/// caps stop-loss width relative to remaining upside (`1 - entry_price`, floor
/// `20%`). Disabled by default after 7-window 5m L2 OOS ablation (24h+) showed
/// that tightening stops to 20%–33% on normal-sized `0.70–0.90` entries caused
/// +12 premature Taker Merge stop-outs and -$26.78 net PnL drag (hurting or
/// tying all 7/7 windows) with zero reduction in worst single-trade loss
/// (`-$16.11`, already bounded by [`HeavyPositionStopMode`] + equity anchor):
/// - `0.55` entry -> `81.8%` (does not clip `80%` default)
/// - `0.64` entry -> `56.25%` (`1.0x`) / `70.31%` (`1.25x`)
/// - `0.75` entry -> `33.33%` (`1.0x`) / `41.67%` (`1.25x`)
/// - `0.80` entry -> `25.00%` (`1.0x`) / `31.25%` (`1.25x`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskSymmetryStopMode {
    Off,
    Symmetric1x,
    Symmetric125x,
}

impl RiskSymmetryStopMode {
    pub fn active() -> Self {
        static MODE: std::sync::OnceLock<RiskSymmetryStopMode> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            Self::from_env_str(
                std::env::var("BK_RISK_SYMMETRY_STOP_MODE")
                    .unwrap_or_default()
                    .as_str(),
            )
        })
    }

    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "1x" | "1.0" | "1.0x" | "true" | "symmetric" => Self::Symmetric1x,
            "1.25" | "1.25x" | "wide" => Self::Symmetric125x,
            _ => Self::Off,
        }
    }

    pub fn stop_cap_pct(self, entry_price: Decimal) -> Option<Decimal> {
        let mult = match self {
            Self::Off => return None,
            Self::Symmetric1x => dec!(1.0),
            Self::Symmetric125x => dec!(1.25),
        };
        if entry_price <= Decimal::ZERO || entry_price >= Decimal::ONE {
            return None;
        }
        let upside = Decimal::ONE - entry_price;
        let raw_pct = ((upside / entry_price) * Decimal::ONE_HUNDRED * mult).round_dp(2);
        Some(raw_pct.max(dec!(20)))
    }
}

#[cfg(test)]
mod risk_symmetry_and_equity_anchor_tests {
    use super::*;

    #[test]
    fn heavy_position_equity_anchor_tiers_trigger_by_cost_or_shares() {
        let mode = HeavyPositionStopMode::Tiered;
        // Tier 1 (>= 3.5% cost or >= 5.0% shares) -> 35% cap
        assert_eq!(
            mode.equity_anchor_stop_cap_pct(dec!(35), dec!(40), dec!(1000)),
            Some(dec!(35))
        );
        assert_eq!(
            mode.equity_anchor_stop_cap_pct(dec!(25), dec!(50), dec!(1000)),
            Some(dec!(35))
        );
        // Tier 2 (>= 2.0% cost or >= 3.5% shares) -> 50% cap
        assert_eq!(
            mode.equity_anchor_stop_cap_pct(dec!(20), dec!(25), dec!(1000)),
            Some(dec!(50))
        );
        assert_eq!(
            mode.equity_anchor_stop_cap_pct(dec!(15), dec!(35), dec!(1000)),
            Some(dec!(50))
        );
        // Below thresholds -> None
        assert_eq!(
            mode.equity_anchor_stop_cap_pct(dec!(19.99), dec!(34.99), dec!(1000)),
            None
        );
        // Off / invalid inputs -> None
        assert_eq!(
            HeavyPositionStopMode::Off.equity_anchor_stop_cap_pct(dec!(60), dec!(94), dec!(1000)),
            None
        );
        assert_eq!(
            mode.equity_anchor_stop_cap_pct(dec!(60), dec!(94), dec!(0)),
            None
        );
    }

    #[test]
    fn risk_symmetry_stop_cap_bounds_high_price_downside_with_20pct_floor() {
        assert_eq!(RiskSymmetryStopMode::Off.stop_cap_pct(dec!(0.75)), None);
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(0.50)),
            Some(dec!(100))
        );
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(0.64)),
            Some(dec!(56.25))
        );
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(0.75)),
            Some(dec!(33.33))
        );
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(0.80)),
            Some(dec!(25))
        );
        // Floor at 20% for very high prices (0.90 raw upside = 11.11%)
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(0.90)),
            Some(dec!(20))
        );
        assert_eq!(
            RiskSymmetryStopMode::Symmetric125x.stop_cap_pct(dec!(0.64)),
            Some(dec!(70.31))
        );
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(0)),
            None
        );
        assert_eq!(
            RiskSymmetryStopMode::Symmetric1x.stop_cap_pct(dec!(1)),
            None
        );
    }

    #[test]
    fn risk_symmetry_stop_defaults_off_with_explicit_opt_in() {
        assert_eq!(
            RiskSymmetryStopMode::from_env_str(""),
            RiskSymmetryStopMode::Off
        );
        assert_eq!(
            RiskSymmetryStopMode::from_env_str("off"),
            RiskSymmetryStopMode::Off
        );
        assert_eq!(
            RiskSymmetryStopMode::from_env_str("0"),
            RiskSymmetryStopMode::Off
        );
        assert_eq!(
            RiskSymmetryStopMode::from_env_str("on"),
            RiskSymmetryStopMode::Symmetric1x
        );
        assert_eq!(
            RiskSymmetryStopMode::from_env_str("1x"),
            RiskSymmetryStopMode::Symmetric1x
        );
        assert_eq!(
            RiskSymmetryStopMode::from_env_str("1.25"),
            RiskSymmetryStopMode::Symmetric125x
        );
        assert_eq!(
            RiskSymmetryStopMode::from_env_str("wide"),
            RiskSymmetryStopMode::Symmetric125x
        );
    }
}
