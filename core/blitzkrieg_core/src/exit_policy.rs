//! Exit policy — pure, replayable exit decisions (Rust port of
//! `src/strategies/crypto-hft/exit-policy.ts`, deleted with the Node source
//! layer in `62b16c88`).
//!
//! Single source of truth for exit logic. The TS original this was ported from
//! no longer exists, so the "mirror" is gone and this is the only
//! implementation — offline replay goes through the core. Triggers and the
//! high-water mark are valued on the EXECUTABLE bid (what a long can be sold
//! for), never the mid: a token can show mid 0.82 while the bid is 0.59.
//!
//! Protective stops additionally require the bid not to be a dislocated wick
//! (bid within maxBidWickPct of mid); profit-side triggers don't need that.
//! The guard judges on the mid when the bid is a wick and on the last known
//! price when the book is dark — it must never be the reason a stop is skipped
//! in a waterfall (P0 #177): every trigger it withholds is reported as a
//! [`SuppressedStop`], and every exit evaluation carries that back to the
//! caller in an [`ExitVerdict`].

use crate::model::{ExitReason, OrderbookSnapshot};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

/// Issue #390: the scalar book surface the exit path reads, implemented by
/// both the full [`OrderbookSnapshot`] and the allocation-free [`BookView`]
/// so every function below can take either. `best_live_ask` must see the
/// emptiness flags, not just the sentinel-carrying top — a snapshot with a
/// real ask priced at exactly 1.00 is NOT the same as no ask side.
pub trait BookScalarView {
    fn best_bid(&self) -> Decimal;
    fn best_ask(&self) -> Decimal;
    fn mid_price(&self) -> Decimal;
    fn bid_depth(&self) -> Decimal;
    fn ask_depth(&self) -> Decimal;
    fn timestamp(&self) -> i64;
    fn has_bids(&self) -> bool;
    fn has_asks(&self) -> bool;
}

impl BookScalarView for OrderbookSnapshot {
    fn best_bid(&self) -> Decimal {
        self.best_bid
    }
    fn best_ask(&self) -> Decimal {
        self.best_ask
    }
    fn mid_price(&self) -> Decimal {
        self.mid_price
    }
    fn bid_depth(&self) -> Decimal {
        self.bid_depth
    }
    fn ask_depth(&self) -> Decimal {
        self.ask_depth
    }
    fn timestamp(&self) -> i64 {
        self.timestamp
    }
    fn has_bids(&self) -> bool {
        !self.bids.is_empty()
    }
    fn has_asks(&self) -> bool {
        !self.asks.is_empty()
    }
}

impl BookScalarView for BookView {
    fn best_bid(&self) -> Decimal {
        self.best_bid
    }
    fn best_ask(&self) -> Decimal {
        self.best_ask
    }
    fn mid_price(&self) -> Decimal {
        self.mid_price
    }
    fn bid_depth(&self) -> Decimal {
        self.bid_depth
    }
    fn ask_depth(&self) -> Decimal {
        self.ask_depth
    }
    fn timestamp(&self) -> i64 {
        self.timestamp
    }
    fn has_bids(&self) -> bool {
        self.has_bids
    }
    fn has_asks(&self) -> bool {
        self.has_asks
    }
}

mod config;
use config::conditional_stop_blocked;
pub use config::*;
#[cfg(test)]
use config::{BOOK_TRUST_SEC, QUOTE_TRUST_SEC};

// ── The taker-fee schedule lives in [`crate::exit_fees`] (issue #963: the
// #780 file-size ratchet). Every external path is unchanged — the module is
// re-exported wholesale below, so `crate::exit_policy::fee_schedule()` and
// friends keep their spelling and the fee keeps ONE owner.
pub use crate::exit_fees::{
    FEE_SCHEDULE_NAMES, FeeSchedule, fee_schedule, fee_schedule_by_name, legacy_quadratic_schedule,
    official_schedule, pinned_fee_parameters, set_fee_schedule, taker_fee_pct,
};

// ── State ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitState {
    pub high_pnl_pct: Decimal,
    pub low_pnl_pct: Decimal,
    pub was_ever_positive: bool,
    pub high_water_mark: Decimal,
    pub hwm_confirm_count: u32,
    pub confirmed_high: Decimal,
    pub last_bid_price: Decimal,
    pub bid_unchanged_since: i64,
    /// When the last usable quote was folded in. Ages the fallback price a
    /// protective stop may still use when the book goes dark (P0 #177).
    /// Snapshots written before this field existed carry the serde default 0 =
    /// "age unknown" (see `last_known_price`).
    #[serde(default)]
    pub last_quote_at_ms: i64,
    pub last_progress_at: i64,
    pub last_progress_pct: Decimal,
    pub initial_depth: Decimal,
    /// True once unrealized PnL dipped past the whipsaw drawdown hysteresis band.
    #[serde(default)]
    pub whipsaw_in_drawdown: bool,
    /// Number of valid loss-to-profit whipsaw cycles observed on this position.
    #[serde(default)]
    pub whipsaw_rebounds: u32,
}

impl ExitState {
    pub fn new(entry_price: Decimal, now_ms: i64) -> Self {
        Self {
            high_pnl_pct: Decimal::ZERO,
            low_pnl_pct: Decimal::ZERO,
            was_ever_positive: false,
            high_water_mark: entry_price,
            hwm_confirm_count: 0,
            confirmed_high: entry_price,
            last_bid_price: entry_price,
            bid_unchanged_since: now_ms,
            // The entry fill is itself a real price at `now_ms`: it is what the
            // position's last-known price means until a book arrives.
            last_quote_at_ms: now_ms,
            last_progress_at: now_ms,
            last_progress_pct: Decimal::ZERO,
            initial_depth: Decimal::ZERO,
            whipsaw_in_drawdown: false,
            whipsaw_rebounds: 0,
        }
    }
}

pub fn pnl_pct(price: Decimal, entry_price: Decimal) -> Decimal {
    if entry_price > Decimal::ZERO {
        ((price - entry_price) / entry_price) * Decimal::ONE_HUNDRED
    } else {
        Decimal::ZERO
    }
}

/// The price a long can realistically SELL at: the live best bid, or nothing.
///
/// F6: this must never fall back to the mid. A book with no bids has NO buyer —
/// the mid `(0 + ask)/2` is an arithmetic artifact, not a level anyone will
/// lift; returning it manufactured a sell price out of a one-sided book
/// (ask 0.90, no bid → a phantom 0.45) and let exits book profit no counterparty
/// was offering. Valuation (a display reference) and executability (an order
/// that can actually fill) are different questions; callers that need a
/// reference price use [`reference_price`], while anything that places a SELL
/// or books realised PnL prices itself off THIS function and must treat a zero
/// return as "no executable quote".
pub fn executable_bid<B: BookScalarView + ?Sized>(book: Option<&B>) -> Decimal {
    match book {
        None => Decimal::ZERO,
        Some(b) if b.best_bid() > Decimal::ZERO => b.best_bid(),
        _ => Decimal::ZERO,
    }
}

/// Issue #390: the SCALAR projection of a book — exactly the fields the exit
/// path and the marks refresh read, and none of the level vectors.
///
/// The replay's maintenance pass used to build a full [`OrderbookSnapshot`]
/// per open position per tick: two owned level-vector clones, a token
/// `String`, and five Decimal reductions (depth sums, OBI, spread)
/// recomputed from data the core's mirrored [`crate::sim::Book`] already
/// carries. Every one of those is per-position waste — the ladder and the
/// marks refresh read ONLY the scalars below (`best_bid`, `best_ask`,
/// `mid_price`, the two depths, `timestamp`), never the vectors. `BookView`
/// carries them computed ONCE per mirrored book and copied per position (a
/// flat `Copy` struct — no allocation), so a quiet-tick refresh of a few
/// hundred positions stops allocating entirely.
///
/// Semantics are the snapshot's, field for field:
///   * `best_bid` = highest bid, else 0; `best_ask` = lowest ask, else the
///     pre-existing ONE sentinel ("nothing for sale" read as maximally
///     expensive, see `strategy_logic::model`);
///   * `has_bids` / `has_asks` mirror the snapshot's `bids.is_empty()` /
///     `asks.is_empty()` — the ONE sentinel makes the emptiness flag the only
///     way to tell "no ask side" from "an ask genuinely priced at 1.00"
///     ([`best_live_ask`] depends on the distinction);
///   * `bid_depth` / `ask_depth` are the size sums;
///   * the F6 side-aware mid: zero unless BOTH sides quote a usable price —
///     the ask sentinel must not manufacture a mid from a one-sided book.
///
/// `from_book` reads the mirrored book UNORDERED (the mirror stores the
/// producer's level order; only `from_levels` sorts), so it derives the tops
/// with max/min — the same values `from_sorted_levels`' sort would put first.
#[derive(Debug, Clone, Copy)]
pub struct BookView {
    pub bid_depth: Decimal,
    pub ask_depth: Decimal,
    pub best_bid: Decimal,
    pub best_ask: Decimal,
    pub mid_price: Decimal,
    pub timestamp: i64,
    pub has_bids: bool,
    pub has_asks: bool,
}

impl BookView {
    /// The scalar projection of a mirrored [`crate::sim::Book`] at
    /// `timestamp` — the same values [`OrderbookSnapshot::from_levels`]
    /// produces for the same levels, without building the snapshot.
    pub fn from_book(book: &crate::sim::Book, timestamp: i64) -> Self {
        let bid_depth: Decimal = book.bids.iter().map(|(_, s)| *s).sum();
        let ask_depth: Decimal = book.asks.iter().map(|(_, s)| *s).sum();
        let best_bid = book
            .bids
            .iter()
            .map(|(p, _)| *p)
            .max()
            .unwrap_or(Decimal::ZERO);
        let best_ask = book
            .asks
            .iter()
            .map(|(p, _)| *p)
            .min()
            .unwrap_or(Decimal::ONE);
        // F6 side-aware mid, exactly as `from_sorted_levels` computes it: a
        // mid exists only when BOTH sides quote a usable price. The ask
        // sentinel (1 with no asks) must not manufacture a mid — a one-sided
        // book presents no tradeable reference.
        let both_sides_quote = !book.bids.is_empty()
            && !book.asks.is_empty()
            && best_bid > Decimal::ZERO
            && best_ask > Decimal::ZERO;
        let mid_price = if both_sides_quote {
            (best_bid + best_ask) / Decimal::TWO
        } else {
            Decimal::ZERO
        };
        Self {
            bid_depth,
            ask_depth,
            best_bid,
            best_ask,
            mid_price,
            timestamp,
            has_bids: !book.bids.is_empty(),
            has_asks: !book.asks.is_empty(),
        }
    }

    /// The scalar projection of an existing [`OrderbookSnapshot`] — a field
    /// copy (the snapshot already did the reductions), never a rebuild.
    pub fn from_snapshot(s: &OrderbookSnapshot) -> Self {
        Self {
            bid_depth: s.bid_depth,
            ask_depth: s.ask_depth,
            best_bid: s.best_bid,
            best_ask: s.best_ask,
            mid_price: s.mid_price,
            timestamp: s.timestamp,
            has_bids: !s.bids.is_empty(),
            has_asks: !s.asks.is_empty(),
        }
    }
}

/// A display/reference valuation for a long position when there is no
/// executable bid: the mid of a two-sided book, else the last known
/// `current_price`. NEVER use this to price a fill — realised PnL, SELL fills
/// and forced exits must go through [`executable_bid`] — it exists so the
/// dashboard keeps showing something sensible while a book is one-sided.
pub fn reference_price<B: BookScalarView + ?Sized>(book: Option<&B>, fallback: Decimal) -> Decimal {
    if let Some(b) = book {
        if b.best_bid() > Decimal::ZERO {
            return b.best_bid();
        }
        // model.rs zeroes the mid of a one-sided book, so this cannot
        // resurrect the phantom `(0 + ask)/2` price that started F6.
        if b.mid_price() > Decimal::ZERO {
            return b.mid_price();
        }
    }
    fallback
}

/// How old a book is at `now_ms`, or `None` when its age cannot be judged.
///
/// `OrderbookSnapshot::timestamp <= 0` is "no receive time recorded" — synthetic
/// fixtures and records written before the field was stamped. There is no age to
/// compute, which is a different statement from "age zero", and the two are kept
/// apart here so the choice made downstream ([`book_is_fresh`]) is visible
/// instead of hidden in an `||`.
pub fn book_age_ms<B: BookScalarView + ?Sized>(book: &B, now_ms: i64) -> Option<i64> {
    (book.timestamp() > 0).then(|| now_ms.saturating_sub(book.timestamp()))
}

/// Whether a book is inside the exit path's PRICING window ([#267], #268).
///
/// One spelling for a question the exit path asks in two places (this module's
/// callers and `position.rs`'s `priceable` gate): a book may price an exit while
/// it is younger than `max_book_age_sec`.
///
/// A book whose age is UNKNOWN (`timestamp <= 0`) is treated as fresh. That is a
/// deliberate choice and not an oversight: refusing to price every synthetic or
/// legacy snapshot would turn "this record carries no clock" into "this position
/// can never be exited", which is the failure this whole file is about. It is
/// asserted explicitly in this module's tests.
pub fn book_is_fresh<B: BookScalarView + ?Sized>(book: &B, now_ms: i64, cfg: &ExitConfig) -> bool {
    match book_age_ms(book, now_ms) {
        Some(age) => age <= cfg.max_book_age_sec * 1_000,
        None => true,
    }
}

/// Where a protective stop's reference price came from (P0 #177).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopRefSource {
    /// A live best bid that is not a dislocated wick.
    Bid,
    /// The mid, when the bid existed but was a dislocated wick: the mid is the
    /// price the guard judges on to decide whether the move is real.
    Mid,
    /// The best ask of a book with NO bid (#225): the buy side was swept, so
    /// the only real level left is what the market is offering to sell at. A
    /// long's value cannot exceed it, which is what makes it usable as an upper
    /// bound for the JUDGEMENT — it never prices a fill (see `executable_bid`).
    Ask,
    /// The last known price, when no book (or no usable price in it) is left.
    LastKnown,
}

/// The price a PROTECTIVE stop is judged on, with the provenance a reviewer
/// needs to explain the decision afterwards.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StopReference {
    pub price: Decimal,
    pub source: StopRefSource,
    /// The raw best bid that would have breached the stop, when the wick guard
    /// judged on a stable mid instead. `Some` means "the guard held a trigger
    /// back" — the caller must surface it, never swallow it (P0 #177).
    pub suppressed_bid: Option<Decimal>,
}

/// A protective stop the wick guard held back: the raw bid breached it while
/// the mid did NOT confirm the move. Reported so review sees the trigger that
/// was deliberately not taken (P0 #177).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SuppressedStop {
    pub bid: Decimal,
    pub mid: Decimal,
    pub pnl_pct_at_bid: Decimal,
    pub pnl_pct_at_mid: Decimal,
    pub stop_pct: Decimal,
}

/// What one exit evaluation concluded: the decision (if any) plus the
/// protective stop the guard suppressed (if any). [`decide_exit`] keeps the old
/// `Option<ExitDecision>` shape for callers that only act on the decision.
#[derive(Debug, Clone, PartialEq)]
pub struct ExitVerdict {
    pub decision: Option<ExitDecision>,
    pub suppressed_stop: Option<SuppressedStop>,
    /// The price the protective stop judged on this tick, with its provenance.
    /// `None` only when the tick returned before the stop was reached (a force
    /// exit on a live bid, a grace period, a dead entry price) — after that
    /// point it is always resolved, because a stop that judged on something
    /// must be able to say so.
    ///
    /// `check_exits` reports it when the fired exit cannot be priced into an
    /// order, so the operator sees WHICH price said "get out" instead of the
    /// position's stale valuation (#225).
    pub stop_reference: Option<StopReference>,
}

impl ExitVerdict {
    fn exit(reason: ExitReason, use_maker: bool, judged: Option<StopReference>) -> Self {
        Self {
            decision: Some(ExitDecision { reason, use_maker }),
            suppressed_stop: None,
            stop_reference: judged,
        }
    }
    fn hold() -> Self {
        Self {
            decision: None,
            suppressed_stop: None,
            stop_reference: None,
        }
    }
}

/// The last known price, if it is fresh enough to stand in for a live quote.
fn last_known_price(
    fallback: Option<Decimal>,
    state: &ExitState,
    now_ms: i64,
    cfg: &ExitConfig,
) -> Option<Decimal> {
    let price = fallback.filter(|p| *p > Decimal::ZERO)?;
    // Age unknown (a snapshot written before the field existed): the value is
    // the position's own last valuation, which is never newer than the position
    // itself — still the only honest number left, and a stale protective stop
    // errs toward exiting rather than toward staying in.
    if state.last_quote_at_ms <= 0 {
        return Some(price);
    }
    let age_ms = now_ms.saturating_sub(state.last_quote_at_ms);
    (age_ms <= cfg.max_last_price_age_sec.max(1) * 1_000).then_some(price)
}

/// The price a PROFIT-SIDE rule may JUDGE on when there is no executable bid
/// (#267). `None` = the rule has nothing to judge on and stays silent.
///
/// The ladder is [`reference_price`]'s, with one deliberate difference from the
/// protective stop's [`stop_reference`]:
///   1. a two-sided book's mid — a one-sided book has none, `from_levels` zeroes
///      it, so the F6 phantom `(0 + ask)/2` cannot come back through here;
///   2. the last known price, but ONLY while its age is KNOWN and inside
///      `max_last_price_age_sec`.
///
/// Step 2 is where this differs from `last_known_price`, which also accepts a
/// price of unknown age. That escape is granted to a protective stop on purpose
/// — "a stale protective stop errs toward exiting rather than toward staying in"
/// — and it must NOT be granted here: taking a PROFIT off a price nobody can
/// date is how a display reference becomes a trade, and it is exactly what
/// `dead_book_fallback_cannot_take_profit` forbids. So an unknown age is `None`
/// on this side.
///
/// Nothing here can price an order: a book with no bid has `executable_bid` 0
/// regardless of what this returns, so a trigger resolved here becomes a
/// REPORTED held exit ("I wanted out and nobody was bidding"), never a fill.
fn profit_reference<B: BookScalarView + ?Sized>(
    book: Option<&B>,
    fallback: Option<Decimal>,
    state: &ExitState,
    now_ms: i64,
    cfg: &ExitConfig,
) -> Option<Decimal> {
    // `reference_price` answers bid → mid → its fallback; with a zero fallback
    // its own answer is "the book has a reference price, or nothing".
    let from_book = reference_price(book, Decimal::ZERO);
    if from_book > Decimal::ZERO {
        return Some(from_book);
    }
    let price = fallback.filter(|p| *p > Decimal::ZERO)?;
    if state.last_quote_at_ms <= 0 {
        // Age unknown: no licence to take a profit (see the doc above).
        return None;
    }
    let age_ms = now_ms.saturating_sub(state.last_quote_at_ms);
    (age_ms <= cfg.max_last_price_age_sec.max(1) * 1_000).then_some(price)
}

/// The best ask a book actually carries, or `None` when it has no sell side.
///
/// `OrderbookSnapshot::best_ask` is `1` when the ask side is EMPTY — a
/// pre-existing entry-side sentinel ("nothing for sale" read as maximally
/// expensive, see `strategy_logic::model`), not a quote. The sentinel must be
/// read as "no ask", never as "someone is offering a dollar". The emptiness
/// FLAG (not the sentinel value) is the ground truth: a book that genuinely
/// quotes an ask at exactly 1.00 is a live ask, not an empty side.
fn best_live_ask<B: BookScalarView + ?Sized>(book: &B) -> Option<Decimal> {
    (book.has_asks() && book.best_ask() > Decimal::ZERO).then_some(book.best_ask())
}

/// Resolve the price a PROTECTIVE stop is judged on (P0 #177, #225).
///
/// The wick guard exists so a dislocated bid cannot TRIGGER a market exit — it
/// is not a reason to abandon the stop, and the one moment it must never win is
/// when the book is emptied and the mid collapsed with it. In order:
///   1. a live bid that is not a wick → judge on the bid (unchanged);
///   2. a live bid that IS a wick → judge on the mid: if the mid breached the
///      stop too the move is real and the stop fires; if the mid held, the
///      trigger the raw bid would have produced is reported as suppressed;
///   3. no bid at all but a live ASK → judge on `min(last known price, ask)`
///      (#225). The buy side was swept, so the only real level left is what the
///      market is offering to sell at; a long's value cannot exceed it, and a
///      remembered price that is ABOVE it is a price nobody is standing behind;
///   4. no usable price in the book → the last known price, if still fresh.
///
/// There is deliberately NO step that judges on a mid with no bid. F6 removed
/// the one-sided mid (`from_levels` zeroes it — `(0 + ask)/2` is arithmetic, not
/// a level anyone will lift), so that branch could never run on a real book;
/// leaving it in place is what made a swept book look like a quiet one (#225).
///
/// Nothing here can price an ORDER: a book with no bid has `executable_bid` 0
/// regardless of what this returns, so a trigger resolved through step 3 can
/// only ever become a reported held stop (#179's split — the gate prices the
/// order, not the decision).
fn stop_reference<B: BookScalarView + ?Sized>(
    book: Option<&B>,
    fallback: Option<Decimal>,
    state: &ExitState,
    now_ms: i64,
    cfg: &ExitConfig,
) -> Option<StopReference> {
    if let Some(b) = book {
        if b.best_bid() > Decimal::ZERO {
            if b.mid_price() > Decimal::ZERO {
                let wick = (b.mid_price() - b.best_bid()) / b.mid_price();
                if wick > cfg.max_bid_wick_pct / Decimal::ONE_HUNDRED {
                    return Some(StopReference {
                        price: b.mid_price(),
                        source: StopRefSource::Mid,
                        suppressed_bid: Some(b.best_bid()),
                    });
                }
            }
            return Some(StopReference {
                price: b.best_bid(),
                source: StopRefSource::Bid,
                suppressed_bid: None,
            });
        }
        if let Some(ask) = best_live_ask(b) {
            // `min` keeps the direction conservative: the ask may only ever fire
            // a stop the remembered price would have fired on its own, never
            // hold one back. A fresh last known price BELOW the ask — a book
            // that fell apart while a stale ask still hangs above it — stays
            // the judgement, exactly as before.
            let price =
                last_known_price(fallback, state, now_ms, cfg).map_or(ask, |known| known.min(ask));
            return Some(StopReference {
                price,
                source: StopRefSource::Ask,
                suppressed_bid: None,
            });
        }
    }
    last_known_price(fallback, state, now_ms, cfg).map(|price| StopReference {
        price,
        source: StopRefSource::LastKnown,
        suppressed_bid: None,
    })
}

/// The protective-stop verdict for one tick.
enum StopVerdict {
    /// The reference price breached the stop: place the exit.
    Fire,
    /// The raw bid breached the stop but the mid did not confirm the move: the
    /// guard withholds it, and the caller must report the withheld trigger.
    Suppressed(SuppressedStop),
    Nothing,
}

fn stop_verdict(
    entry_price: Decimal,
    stop_pct: Decimal,
    reference: Option<StopReference>,
) -> StopVerdict {
    let Some(reference) = reference else {
        return StopVerdict::Nothing;
    };
    let pct = pnl_pct(reference.price, entry_price);
    if pct <= -stop_pct {
        return StopVerdict::Fire;
    }
    // The guard only withholds a trigger it would otherwise have produced: the
    // raw bid must itself have breached the stop, and the mid must not have.
    // However, when a thin-book collapse drives the raw bid deeply past the
    // stop (>= stop_pct + 15 pct-pts) AND the mid itself has already lost at
    // least 75% of the stop budget (e.g. bid -70%, mid -48.8% vs 50% stop),
    // the move is a genuine crash rather than a single-sided wick — fire the
    // protective stop instead of holding into expiry.
    if let Some(bid) = reference.suppressed_bid {
        let at_bid = pnl_pct(bid, entry_price);
        if at_bid <= -stop_pct {
            let deep_bid_breach = at_bid <= -(stop_pct + dec!(15));
            let mid_mostly_confirmed = pct <= -(stop_pct * dec!(0.75));
            if deep_bid_breach && mid_mostly_confirmed {
                return StopVerdict::Fire;
            }
            return StopVerdict::Suppressed(SuppressedStop {
                bid,
                mid: reference.price,
                pnl_pct_at_bid: at_bid,
                pnl_pct_at_mid: pct,
                stop_pct,
            });
        }
    }
    StopVerdict::Nothing
}

/// Absolute price floor stop-loss verdict (symmetric mirror of
/// `ceiling_tp_price`). Disabled when `floor_price <= 0` or when the position
/// was entered at or below the floor (`entry_price <= floor_price`).
fn floor_stop_verdict(
    entry_price: Decimal,
    floor_price: Decimal,
    reference: Option<StopReference>,
) -> StopVerdict {
    if floor_price <= Decimal::ZERO || entry_price <= floor_price {
        return StopVerdict::Nothing;
    }
    let Some(reference) = reference else {
        return StopVerdict::Nothing;
    };
    if reference.price <= floor_price {
        return StopVerdict::Fire;
    }
    if let Some(bid) = reference.suppressed_bid
        && bid <= floor_price
    {
        let equiv_stop_pct = ((entry_price - floor_price) / entry_price) * Decimal::ONE_HUNDRED;
        return StopVerdict::Suppressed(SuppressedStop {
            bid,
            mid: reference.price,
            pnl_pct_at_bid: pnl_pct(bid, entry_price),
            pnl_pct_at_mid: pnl_pct(reference.price, entry_price),
            stop_pct: equiv_stop_pct,
        });
    }
    StopVerdict::Nothing
}

/// Update HWM / staleness / depth from a fresh book, using the executable price.
pub fn update_exit_state<B: BookScalarView + ?Sized>(
    state: &mut ExitState,
    entry_price: Decimal,
    book: Option<&B>,
    now_ms: i64,
    cfg: &ExitConfig,
) {
    update_exit_state_interval(
        state,
        entry_price,
        book,
        now_ms,
        cfg,
        now_ms,
        REPLAY_TICK_BOUNDARY_MS,
    );
}

/// [`update_exit_state_interval`] at the replay's DOUBLE update rate: the base
/// kernel advances `hwm_confirm_count` twice per maintenance tick (the
/// every-tick valuate pass and the every-tick ladder), so a replay run that
/// performs ONE merged update at `now_ms` must backfill the skipped
/// boundaries at 2× for the counter to track the base's walk. Everything else
/// in the maintenance update is idempotent under re-observation and needs no
/// rate. `last_run_ms >= now_ms` still leaves the update byte-identical to
/// [`update_exit_state`].
pub fn update_exit_state_interval_2x<B: BookScalarView + ?Sized>(
    state: &mut ExitState,
    entry_price: Decimal,
    book: Option<&B>,
    now_ms: i64,
    cfg: &ExitConfig,
    last_run_ms: i64,
    tick_boundary_ms: i64,
) {
    update_exit_state_interval(
        state,
        entry_price,
        book,
        now_ms,
        cfg,
        last_run_ms,
        2 * tick_boundary_ms,
    );
}

/// [`update_exit_state`] with an explicit run interval: the whole ladder sees
/// now_ms (the DECISION clock never moves — commands stamp the tick they fire
/// on), and `last_run_ms` is the previous call's own instant, used ONLY to
/// undo the per-tick counter ratchets the skipped maintenance ticks would
/// have walked through. Issue #390: the replay maintenance pass runs on the
/// 1 ms tick grid by default, and the fast path proves a quiet-tick re-run
/// reproduces the previous marks exactly — the cheap output-preserving
/// generalisation is
/// to run the pass on its deadlines and compensate the one stateful counter
/// the interval invalidates. `last_run_ms >= now_ms` (never ran, or the
/// same-tick legacy spelling) leaves the ladder byte-identical to
/// [`update_exit_state`].
pub fn update_exit_state_interval<B: BookScalarView + ?Sized>(
    state: &mut ExitState,
    entry_price: Decimal,
    book: Option<&B>,
    now_ms: i64,
    cfg: &ExitConfig,
    last_run_ms: i64,
    tick_boundary_ms: i64,
) {
    let Some(book) = book else { return };
    if entry_price <= Decimal::ZERO {
        return;
    }
    let val = executable_bid(Some(book));
    if val <= Decimal::ZERO {
        return;
    }
    // A usable quote was seen: stamps the age the protective stop's fallback is
    // bounded by (P0 #177).
    state.last_quote_at_ms = now_ms;
    let pct = pnl_pct(val, entry_price);

    if pct > state.high_pnl_pct {
        state.high_pnl_pct = pct;
    }
    if pct < state.low_pnl_pct {
        state.low_pnl_pct = pct;
    }
    if pct > Decimal::ZERO {
        state.was_ever_positive = true;
    }
    let whipsaw_mode = WhipsawExitMode::active();
    if whipsaw_mode != WhipsawExitMode::Off {
        let (dd_trigger, rb_trigger) = whipsaw_mode.hysteresis_pct();
        if pct <= -dd_trigger {
            state.whipsaw_in_drawdown = true;
        } else if state.whipsaw_in_drawdown && pct >= rb_trigger {
            state.whipsaw_rebounds = state.whipsaw_rebounds.saturating_add(1);
            state.whipsaw_in_drawdown = false;
        }
    }

    if val > state.high_water_mark {
        state.high_water_mark = val;
        state.hwm_confirm_count = 1;
    } else {
        let near_high = state.high_water_mark > Decimal::ZERO
            && ((val - state.high_water_mark).abs() / state.high_water_mark * Decimal::ONE_HUNDRED
                < cfg.ratchet_confirm_tolerance_pct);
        if near_high {
            // Issue #390: `hwm_confirm_count` walks once per MAINTENANCE tick
            // that sees the same near-high quote. An interval-compensated run
            // observes only its own boundaries, so the counter advances by the
            // tick boundaries the ladder did NOT run through (final +1 = the
            // observed one). The skipped boundaries carried UNCHANGED books —
            // a re-run against the same snapshot advances the counter and
            // touches nothing else — so the arithmetic below reproduces the
            // ratchet state the every-tick pass would have produced at this
            // quote. Two correction terms keep the replay exact:
            //   * `last_run_ms` bounds the backfill (ticks before the ladder
            //     first ran this position are not ladder ticks), and a
            //     same-instant legacy run is a plain +1;
            //   * the counter SATURATES at `ratchet_confirm_ticks` in
            //     observable terms — once it has fired `confirmed_high`, the
            //     every-tick pass keeps counting, but `confirmed_high` has
            //     already latched the value a later HWM step would only
            //     re-latch after a fresh confirm walk. Reproducing the
            //     post-saturation count exactly is therefore unnecessary for
            //     every observable output, and the saturating add (below)
            //     keeps a long-skipped interval from wrapping the u32.
            let skipped = if last_run_ms >= now_ms {
                0u64
            } else {
                let gap_ms = (now_ms - last_run_ms).max(0) as u64;
                // Tick boundaries strictly between the runs: the replay loop
                // fires its uniform grid, so a gap of G ms carries
                // floor((G-1)/tick_ms) skipped boundaries. The caller passes
                // its grid (`tick_boundary_ms`); the constant is only the
                // documented default.
                let step = if tick_boundary_ms > 0 {
                    tick_boundary_ms as u64
                } else {
                    REPLAY_TICK_BOUNDARY_MS as u64
                };
                gap_ms.saturating_sub(1) / step.max(1)
            };
            // `skipped` is bounded by u32::MAX-1 before the cast and the
            // +1 cannot overflow a saturating add, so the chain stays
            // within u32::MAX by construction — the explicit `.min`
            // would be a no-op clippy is right to flag.
            state.hwm_confirm_count = state
                .hwm_confirm_count
                .saturating_add((skipped.min(u64::from(u32::MAX - 1))) as u32)
                .saturating_add(1);
            if state.hwm_confirm_count >= cfg.ratchet_confirm_ticks {
                state.confirmed_high = state.high_water_mark;
            }
        } else {
            state.hwm_confirm_count = 0;
        }
    }

    if state.initial_depth == Decimal::ZERO {
        state.initial_depth = book.bid_depth() + book.ask_depth();
    }
    if book.best_bid() != state.last_bid_price {
        state.last_bid_price = book.best_bid();
        state.bid_unchanged_since = now_ms;
    }
    if (pct - state.last_progress_pct).abs() > Decimal::ONE {
        state.last_progress_at = now_ms;
        state.last_progress_pct = pct;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExitDecision {
    pub reason: ExitReason,
    pub use_maker: bool,
}

pub struct ExitTickInput<'a> {
    pub entry_price: Decimal,
    /// The book this tick judges on. Generic over the scalar view: callers
    /// holding a full [`OrderbookSnapshot`] and callers holding the
    /// allocation-free [`BookView`] (issue #390's replay maintenance pass)
    /// run the SAME decision code — the exit path reads only the scalars.
    pub book: Option<&'a dyn BookScalarView>,
    pub fallback_price: Option<Decimal>,
    pub time_left_sec: i64,
    pub hold_sec: i64,
    pub state: &'a ExitState,
    pub now_ms: i64,
    pub cfg: &'a ExitConfig,
}

const BREAKEVEN_LOCK_TRIGGER_PCT: i64 = 3;

/// Issue #390: the replay maintenance grid the interval-compensated ladder
/// backfills over. The replay grid defaults to 1 ms, so the count of skipped
/// boundaries inside a gap of G ms is (G-1)/tick_ms; the caller still passes
/// its own grid for non-default steps.
pub const REPLAY_TICK_BOUNDARY_MS: i64 = 1;

/// Pure exit decision; mutates nothing. Mandatory exits return use_maker=false.
///
/// This is the narrow shape for callers that only act on the decision (offline
/// replay, shadow variants); the kernel's live path uses
/// [`decide_exit_verdict`], which also carries back the protective stop the
/// wick guard withheld (P0 #177).
pub fn decide_exit(input: ExitTickInput) -> Option<ExitDecision> {
    decide_exit_verdict(input).decision
}

/// Pure exit decision plus the suppressed-stop report; mutates nothing.
///
/// F6: every exit ORDER is priced off the EXECUTABLE bid. `fallback_price` is a
/// stale display reference — a position can no longer be force-exited or
/// stopped out of it when nobody is bidding, because that books a SELL at a
/// price no counterparty ever offered. Expiry without a bid must be settled as
/// a market outcome (the service layer's job), not sold at the last price.
///
/// PRICING and JUDGING are different questions, and this function answers both
/// with different numbers (#267):
///
/// * the protective stop judges on [`stop_reference`] — bid, else the mid, else
///   the ask-side bound, else the last known price inside its freshness budget
///   (P0 #177 / #225) — and it is the one rule that keeps working when the quote
///   is gone, because "no usable bid" is the situation it exists for;
/// * the profit side judges on [`profit_reference`] — the live bid when there is
///   one, else a two-sided mid, else the last known price inside the SAME
///   budget. It used to require a live bid to judge at all, which made "cannot
///   be priced" mean "does not fire" and left a bid-less book with a stop that
///   still worked and a profit side that had gone dark;
/// * the live bid, and only the live bid, prices an order: a rule that fires
///   without one is reported as a held exit by `check_exits`, never filled.
pub fn decide_exit_verdict(input: ExitTickInput) -> ExitVerdict {
    let ExitTickInput {
        entry_price,
        book,
        fallback_price,
        time_left_sec,
        hold_sec,
        state,
        now_ms,
        cfg,
    } = input;
    if entry_price <= Decimal::ZERO {
        return ExitVerdict::hold();
    }

    let bid = executable_bid(book);
    // F6 (main #168) and the deploy line's stop machinery agree on the same
    // split: only a LIVE bid may price a mandatory/voluntary SELL. That is a
    // statement about PRICING an order and about nothing else — see below.
    let live = bid > Decimal::ZERO;

    // 1. Force exit — absolute deadline. It still prices off the live bid:
    //    deadline pressure alone must not mint a SELL against a dried-up book.
    //    `force_exit_sec <= 0` DISABLES the guillotine (the calibrated default:
    //    the deadline amputated rounds that went on to pay); a non-positive
    //    threshold can never be a deadline, it can only be a misfire.
    if cfg.force_exit_sec > 0 && time_left_sec <= cfg.force_exit_sec {
        if !live {
            return ExitVerdict::hold();
        }
        return ExitVerdict::exit(ExitReason::ForceExit, false, None);
    }

    // Calibrated expiry gate (@almach: SELL=0, every exit a REDEEM/MERGE).
    // When the guillotine is OFF (the shipped default) a position at/past
    // expiry belongs to SETTLEMENT, not to this ladder: every rule below
    // prices off a book that is dying with the round, and letting them fire
    // converts a $1 winner into a "stop-loss" at the residual bid — the same
    // failure that zeroed bid-less winners at settlement. Placed AFTER the
    // force-exit check on purpose: an operator who re-arms the guillotine has
    // made the explicit choice to sell at the deadline, expiry included; the
    // calibrated default lets settlement own the position (dry:
    // `drive_settlement`; live: the venue answer). Strategy-signal exits
    // bypass this ladder entirely, so an explicit "get out" is honoured.
    if cfg.force_exit_sec <= 0 && time_left_sec <= 0 {
        return ExitVerdict::hold();
    }

    // The stop needs SOME price to judge on, and may fall back to the last
    // known one; every other rule additionally requires a live quote. Resolve
    // it ONCE: the stop is the one rule that must keep working when the quote
    // is gone (#177), and `check_exits` has to report WHICH price judged when
    // the fired exit cannot be priced into an order (#225).
    let stop_ref = stop_reference(book, fallback_price, state, now_ms, cfg);

    // #267: the profit side needs a price to JUDGE on for exactly the same
    // reason the stop does. Gating the judgement on `live` conflated "can this
    // be priced" with "should this fire": on a book with no bid the stop still
    // fired through its fallback while every profit rule went dark, so the exit
    // ladder kept its loss half and lost its profit half — "该跑的没跑、该止损的
    // 照止损". The judgement now reads `profit_reference` (bid → mid → bounded
    // last known), while `live`/`executable_bid` still decide what may be
    // PRICED. A trigger with no bid behind it becomes a reported held exit
    // (`StopSuppressionCause::NoExecutableQuote`), which is the visible form of
    // "wanted out, nobody bidding" — never a silent non-trigger, and never a
    // fill priced off a mid.
    let profit_judge = if live {
        Some(bid)
    } else {
        profit_reference(book, fallback_price, state, now_ms, cfg)
    };
    if profit_judge.is_none() && stop_ref.is_none() {
        // Nothing at all to judge on: no bid, no ask, and no remembered price
        // inside its budget. There is no rule left that could honestly fire.
        return ExitVerdict::hold();
    }
    let pct = profit_judge.map_or(Decimal::ZERO, |p| pnl_pct(p, entry_price));
    let mut suppressed: Option<SuppressedStop> = None;

    if cfg.simple_exit_enabled {
        if profit_judge.is_some()
            && cfg.take_profit_pct > Decimal::ZERO
            && cfg.take_profit_pct < dec!(9999)
            && pct >= cfg.take_profit_pct
        {
            return ExitVerdict::exit(ExitReason::TakeProfit, cfg.maker_first_exit_enabled, None);
        }
        if live
            && cfg.ceiling_tp_price > Decimal::ZERO
            && bid >= cfg.ceiling_tp_price
            && bid > entry_price
        {
            return ExitVerdict::exit(ExitReason::TakeProfit, false, None);
        }
        let mut stop_pct = effective_stop_pct(cfg.stop_loss_pct, time_left_sec, cfg);
        if let Some(whipsaw_cap) = WhipsawExitMode::active().stop_cap_pct(state.whipsaw_rebounds) {
            stop_pct = if stop_pct > Decimal::ZERO {
                stop_pct.min(whipsaw_cap)
            } else {
                whipsaw_cap
            };
        }
        // During `exit_grace_sec` right after a fill, withhold protective
        // StopLoss when the offer side has not even dropped below `entry_price`
        // (`best_ask >= entry_price`) and the mid has not breached `-stop_pct`
        // — i.e. the raw bid dip is purely the initial bid-ask spread. A real
        // downward move where the whole book drops below entry still cuts
        // immediately to preserve the single-loss risk bottom line (#963).
        let spread_only_during_grace = hold_sec < cfg.exit_grace_sec
            && book.is_some_and(|b| {
                b.has_asks()
                    && b.best_ask() >= entry_price
                    && b.mid_price() > Decimal::ZERO
                    && pnl_pct(b.mid_price(), entry_price) > -stop_pct
            });
        let cond_stop_blocked = conditional_stop_blocked(cfg, time_left_sec, book);
        if stop_pct > Decimal::ZERO && !spread_only_during_grace && !cond_stop_blocked {
            match stop_verdict(entry_price, stop_pct, stop_ref) {
                StopVerdict::Fire => {
                    return ExitVerdict::exit(ExitReason::StopLoss, false, stop_ref);
                }
                StopVerdict::Suppressed(s) => suppressed = Some(s),
                StopVerdict::Nothing => {}
            }
        }
        let floor_spread_only_during_grace = hold_sec < cfg.exit_grace_sec
            && book.is_some_and(|b| {
                b.has_asks()
                    && b.best_ask() >= entry_price
                    && b.mid_price() > Decimal::ZERO
                    && b.mid_price() > cfg.floor_stop_price
            });
        if cfg.floor_stop_price > Decimal::ZERO
            && !floor_spread_only_during_grace
            && !cond_stop_blocked
        {
            match floor_stop_verdict(entry_price, cfg.floor_stop_price, stop_ref) {
                StopVerdict::Fire => {
                    return ExitVerdict::exit(ExitReason::StopLoss, false, stop_ref);
                }
                StopVerdict::Suppressed(s) => {
                    if suppressed.is_none() {
                        suppressed = Some(s);
                    }
                }
                StopVerdict::Nothing => {}
            }
        }
        if hold_sec >= cfg.exit_grace_sec
            && time_left_sec > HOLDER_BREAKEVEN_MIN_TIME_LEFT_SEC
            && cfg.holder_breakeven_trigger_pct > Decimal::ZERO
            && state.high_pnl_pct >= cfg.holder_breakeven_trigger_pct
            && let Some(r) = stop_ref
        {
            let lock_price = entry_price
                * (Decimal::ONE + HOLDER_BREAKEVEN_LOCK_FLOOR_PCT / Decimal::ONE_HUNDRED);
            if r.price <= lock_price {
                return ExitVerdict::exit(ExitReason::BreakevenLock, false, stop_ref);
            }
            if let Some(bid) = r.suppressed_bid
                && bid <= lock_price
                && suppressed.is_none()
            {
                suppressed = Some(SuppressedStop {
                    bid,
                    mid: r.price,
                    pnl_pct_at_bid: pnl_pct(bid, entry_price),
                    pnl_pct_at_mid: pnl_pct(r.price, entry_price),
                    stop_pct: -HOLDER_BREAKEVEN_LOCK_FLOOR_PCT,
                });
            }
        }
        if hold_sec >= cfg.exit_grace_sec
            && profit_judge.is_some()
            && cfg.trailing_enabled
            && state.high_pnl_pct >= cfg.trailing_min_high_pct
        {
            // Honor the wick guard when a single-sided bid dislocation is
            // present so a 1-tick hollow bid never knocks out a winning holder.
            let trailing_pct = stop_ref
                .filter(|r| r.suppressed_bid.is_some())
                .map_or(pct, |r| pnl_pct(r.price, entry_price));
            let profit_trail = get_profit_trail_pct(state.high_pnl_pct, cfg);
            let time_trail = get_time_trail_pct(time_left_sec);
            let trail = cfg.min_trail_pct.max(profit_trail.min(time_trail));
            if state.high_pnl_pct - trailing_pct >= trail {
                return ExitVerdict::exit(ExitReason::TrailingStop, false, None);
            }
        }
        if profit_judge.is_some() && time_left_sec <= cfg.min_time_left_sec {
            return ExitVerdict::exit(ExitReason::TimeExit, false, None);
        }
        return ExitVerdict {
            decision: None,
            suppressed_stop: suppressed,
            stop_reference: stop_ref,
        };
    }

    if profit_judge.is_some() && pct >= cfg.take_profit_pct {
        return ExitVerdict::exit(ExitReason::TakeProfit, cfg.maker_first_exit_enabled, None);
    }
    if live
        && cfg.ceiling_tp_price > Decimal::ZERO
        && bid >= cfg.ceiling_tp_price
        && bid > entry_price
    {
        return ExitVerdict::exit(ExitReason::TakeProfit, false, None);
    }

    let base_stop = if cfg.tight_stop_enabled {
        cfg.tight_stop_pct.min(cfg.stop_loss_pct)
    } else {
        cfg.stop_loss_pct
    };
    let stop_pct = effective_stop_pct(base_stop, time_left_sec, cfg);
    // During `exit_grace_sec` right after a fill, withhold spread-only
    // StopLoss dips (best_ask >= entry_price and mid > -stop_pct), while still
    // cutting genuine mid-confirmed crashes immediately (#963).
    let spread_only_during_grace = hold_sec < cfg.exit_grace_sec
        && book.is_some_and(|b| {
            b.has_asks()
                && b.best_ask() >= entry_price
                && b.mid_price() > Decimal::ZERO
                && pnl_pct(b.mid_price(), entry_price) > -stop_pct
        });
    let cond_stop_blocked = conditional_stop_blocked(cfg, time_left_sec, book);
    if stop_pct > Decimal::ZERO && !spread_only_during_grace && !cond_stop_blocked {
        match stop_verdict(entry_price, stop_pct, stop_ref) {
            StopVerdict::Fire => return ExitVerdict::exit(ExitReason::StopLoss, false, stop_ref),
            StopVerdict::Suppressed(s) => suppressed = Some(s),
            StopVerdict::Nothing => {}
        }
    }
    let floor_spread_only_during_grace = hold_sec < cfg.exit_grace_sec
        && book.is_some_and(|b| {
            b.has_asks()
                && b.best_ask() >= entry_price
                && b.mid_price() > Decimal::ZERO
                && b.mid_price() > cfg.floor_stop_price
        });
    if cfg.floor_stop_price > Decimal::ZERO && !floor_spread_only_during_grace && !cond_stop_blocked
    {
        match floor_stop_verdict(entry_price, cfg.floor_stop_price, stop_ref) {
            StopVerdict::Fire => return ExitVerdict::exit(ExitReason::StopLoss, false, stop_ref),
            StopVerdict::Suppressed(s) => {
                if suppressed.is_none() {
                    suppressed = Some(s);
                }
            }
            StopVerdict::Nothing => {}
        }
    }

    if hold_sec < cfg.exit_grace_sec {
        return ExitVerdict {
            decision: None,
            suppressed_stop: suppressed,
            stop_reference: stop_ref,
        };
    }

    if let Some(judge) = profit_judge {
        // None of these is the protective stop — they are the profit-side rules,
        // which now judge on `judge` (the live bid when there is one, else the
        // bounded reference) and still require an executable bid to become an
        // ORDER. They carry no stop reference forward: a report about one of
        // them is about the bid, and `check_exits` already reports `exit_price`
        // for that.
        if cfg.ratchet_enabled {
            let confirmed_high_pct = pnl_pct(state.confirmed_high, entry_price);
            if confirmed_high_pct >= Decimal::ONE && pct <= get_ratchet_floor(confirmed_high_pct) {
                return ExitVerdict::exit(ExitReason::RatchetFloor, false, None);
            }
        }

        if state.high_pnl_pct >= Decimal::from(BREAKEVEN_LOCK_TRIGGER_PCT) {
            let lock_floor = dec!(0.5).max(taker_fee_pct(judge) + dec!(0.2));
            if pct <= lock_floor {
                return ExitVerdict::exit(ExitReason::BreakevenLock, false, None);
            }
        }

        if cfg.trailing_enabled && state.high_pnl_pct >= cfg.trailing_min_high_pct {
            let profit_trail = get_profit_trail_pct(state.high_pnl_pct, cfg);
            let time_trail = get_time_trail_pct(time_left_sec);
            let trail = cfg.min_trail_pct.max(profit_trail.min(time_trail));
            if state.high_pnl_pct - pct >= trail {
                return ExitVerdict::exit(ExitReason::TrailingStop, false, None);
            }
        }

        if let Some(book) = book
            && state.initial_depth > Decimal::ZERO
        {
            let current_depth = book.bid_depth() + book.ask_depth();
            let depth_change = ((current_depth - state.initial_depth) / state.initial_depth)
                * Decimal::ONE_HUNDRED;
            if depth_change <= -cfg.depth_collapse_threshold_pct
                && judge < state.high_water_mark
                && pct >= dec!(2)
            {
                return ExitVerdict::exit(ExitReason::DepthCollapse, false, None);
            }
        }

        if pct >= cfg.stale_profit_pct {
            let stale_sec = (now_ms - state.bid_unchanged_since) / 1000;
            if stale_sec >= cfg.stale_profit_bid_unchanged_sec {
                return ExitVerdict::exit(ExitReason::StaleProfit, true, None);
            }
        }

        if pct >= cfg.stagnant_profit_pct && pct < cfg.take_profit_pct {
            let stagnant_sec = (now_ms - state.last_progress_at) / 1000;
            if stagnant_sec >= cfg.stagnant_duration_sec {
                return ExitVerdict::exit(ExitReason::StagnantProfit, true, None);
            }
        }

        if time_left_sec <= cfg.min_time_left_sec {
            return ExitVerdict::exit(ExitReason::TimeExit, cfg.maker_exits_for_tp_only, None);
        }
    }

    ExitVerdict {
        decision: None,
        suppressed_stop: suppressed,
        stop_reference: stop_ref,
    }
}

#[cfg(test)]
mod tests;
