//! Minimal P0 risk gate that every order must pass inside the core.
//!
//! Full daily-loss / consecutive-loss / cooldown risk lands in P1/P2 with
//! positions. P0 enforces the invariants no order must ever bypass:
//!  - global kill switch — an ENTRY freeze: closing intents always pass
//!  - per-order notional cap
//!  - (the ledger independently prevents overspending)

use crate::model::{CoreError, CoreErrorCode, CoreResult, OrderRequest, Side};
use rust_decimal::Decimal;
use std::collections::HashMap;

/// The internal-key prefixes that name a CLOSING intent: an automated exit, a
/// strategy close, a manual flatten or the residual backstop. This is the ONE
/// definition — the placement path (`service::is_close_intent`) delegates here,
/// because the risk gate and the retry policy must agree on what "closing"
/// means or one of them re-locks the escape hatch the other opened (P0 #174).
pub fn is_close_intent(internal_key: &str) -> bool {
    internal_key.starts_with("exit:")
        || internal_key.starts_with("exit-strategy:")
        || internal_key.starts_with("flatten:")
        || internal_key.starts_with("exit-residual:")
        // #963: the maker→taker ESCALATION of a resting close (the exit
        // sweep mints `exit-escalated:{order}` for a close leg's chase). The
        // escalated taker must keep every close hatch its maker had — the
        // kill switch and the family gate never trap the way OUT (#174), so
        // a re-keyed leg must not lose the close-intent status the original
        // exit key carried.
        || internal_key.starts_with("exit-escalated:")
        // Smart Synthetic Hedge Exit ("用对冲来止损"): BUYing the opposite
        // binary leg (either Taker `exit-hedge:` or resting 0%-fee profit-side
        // Maker `exit-hedge-maker:`) to lock `$1.00` settlement reduces
        // directional exposure to zero just like a closing SELL, so it keeps
        // every close hatch.
        || internal_key.starts_with("exit-hedge:")
        || internal_key.starts_with("exit-hedge-maker:")
}

/// True when this request only REDUCES exposure. The kernel cannot see the
/// book from here, so a SELL is only trusted as a close when its intent key
/// says so; a synthetic hedge-exit BUY (`exit-hedge:` / `exit-hedge-maker:`)
/// likewise locks a complete binary set and reduces directional exposure to zero.
fn closes_exposure(req: &OrderRequest) -> bool {
    (req.side == Side::Sell && is_close_intent(&req.internal_key))
        || (req.side == Side::Buy
            && (req.internal_key.starts_with("exit-hedge:")
                || req.internal_key.starts_with("exit-hedge-maker:")))
}

#[derive(Debug, Clone)]
pub struct RiskConfig {
    pub max_order_notional: Decimal,
    /// P0 #202 — the same per-order bound, expressed as a PERCENTAGE of the
    /// account's cash equity at submission time. 0 = disabled (the shipped
    /// default: an unconfigured kernel behaves exactly as before).
    ///
    /// The absolute `max_order_notional` is a fixed number, so on a small book
    /// it is decoration rather than a bound: the supervisor derives 6.00 USD
    /// from `max_shares × 0.6`, which on the live 4.8 USDC account is 125% of
    /// it — and 10 shares at 0.60 (the smallest ticket the default share band
    /// produces) is already 125% of the book. A cap relative to the account is
    /// the only form that bounds "any one order" on every account size, which
    /// is what the operator actually asked for.
    pub max_order_notional_pct: Decimal,
    /// Portfolio-level cap on TOTAL open notional across all strategies
    /// (E16/#98). 0 = disabled (the shipped default); per-strategy caps are
    /// partitioned by `StrategyLimit.max_open_notional_usd`.
    pub max_open_notional_usd: Decimal,
    pub min_price: Decimal,
    pub max_price: Decimal,
    /// E26 (§4): the systemic limit set in force — the per-account and
    /// process-wide matrices, every bound off at the factory (§4.1). Carried
    /// on this type so `RiskGate::new` — the one hand-off the kernel already
    /// makes — delivers it to the judgment sites with no second constructor
    /// and no new wiring in the service layer.
    pub systemic: crate::risk::limits::SystemicRiskLimits,
    /// E26 (§4.3): an explicit `[[risk.ladder]]` opts in and takes over the
    /// Gate 4 projection. Empty = the shipped projection stays in charge,
    /// which is every existing deployment's behavior.
    pub explicit_ladder: Vec<crate::risk::physics::LadderStep>,
    /// Multi-modal category capital & drawdown bulkhead (30% Directional /
    /// 30% MarketMaking / 40% Arbitrage). Factory-silent by default.
    pub bulkhead: crate::risk::bulkhead::BulkheadConfig,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            // Mirrors the Node HFT defaults ($2.5/order, prices within the band).
            max_order_notional: Decimal::from(100),
            // Off by default: a shipped-behaviour change would need data.
            max_order_notional_pct: Decimal::ZERO,
            max_open_notional_usd: Decimal::ZERO,
            min_price: Decimal::ZERO,
            max_price: Decimal::ONE,
            // §4.1: the factory posture — every systemic bound off, no
            // explicit ladder. An unconfigured kernel enforces nothing new.
            systemic: Default::default(),
            explicit_ladder: Vec::new(),
            bulkhead: Default::default(),
        }
    }
}

// ── The hot-reload boundary (#191) ───────────────────────────────────────────

/// The knobs `risk.setLimits` may change WITHOUT a restart — the whole safe
/// subset, in wire (camelCase) spelling.
///
/// Membership is a statement about how a knob is read, not about how it sounds:
///
/// 1. the order path reads it LIVE on every check (the risk gate for the caps,
///    the engine's own config for the share band), so there is no cached copy to
///    keep coherent;
/// 2. it bounds NEW exposure only — a close is exempt (#174), so tightening a
///    limit can never trap an open position;
/// 3. it carries NO accumulated state, so a change cannot retroactively decide
///    something a book of past events already decided.
///
/// The per-entry budget (`sizeUsd` / `sizePct`) is deliberately outside: it is a
/// target, not a bound, and it decides how much to commit rather than how much
/// is allowed. Everything not listed here is refused — see
/// [`hot_reload_refusal`] and [`crate::schema::SetRiskLimitsParams`].
pub const HOT_RELOADABLE: &[&str] = &[
    "maxOrderNotionalPct",
    "maxOpenNotionalUsd",
    "minShares",
    "maxShares",
];

/// Knobs refused BY NAME by `risk.setLimits`, each with the reason it needs a
/// restart. The typed patch already refuses everything outside
/// [`HOT_RELOADABLE`]; this table exists so the refusal names the cause for the
/// knobs an operator actually reaches for, instead of answering a daily-loss or
/// credential change with "unknown field".
///
/// Each row lists the spellings that name the SAME startup knob — the wire
/// camelCase, the struct/TOML snake_case and the `--flag` spelling — because an
/// operator does not stop to ask which one this method speaks. Lookup ignores
/// case and separators, so `max_daily_loss_usd`, `maxDailyLossUsd` and
/// `max-daily-loss` all land on one reason.
///
/// Every entry is a real startup knob (`main.rs`'s flags / `CoreConfig` /
/// `PositionConfig` / `ExitConfig`), so the refusal is actionable, never a dead
/// end.
pub const HOT_RELOAD_REFUSED: &[(&[&str], &str)] = &[
    (
        &["maxDailyLossUsd", "max_daily_loss_usd", "max-daily-loss"],
        "the daily-loss breaker is judged against the day's accumulated realized-loss \
         book; re-arming it mid-day silently changes what is already spent",
    ),
    (
        &[
            "maxDailyLossEquityPct",
            "max_daily_loss_equity_pct",
            "max-daily-loss-pct",
        ],
        "a share of the day's OPENING equity — a number the day fixed when it rolled, \
         so a live change would be measured against a basis the day no longer has",
    ),
    (
        &[
            "maxConsecutiveLosses",
            "max_consecutive_losses",
            "max-consecutive-losses",
        ],
        "the consecutive-loss counter is already running; a new threshold \
         retroactively decides whether the streak on file has tripped",
    ),
    (
        &[
            "breakerCooldownSec",
            "breaker_cooldown_sec",
            "breaker-cooldown-sec",
        ],
        "the cooldown is a deadline already running against the streak on file",
    ),
    (
        &["maxPositions", "max_positions", "max-positions"],
        "enforced by the position manager, in the same config block as the exit \
         policy — the whole block is outside this whitelist and needs that review",
    ),
    (
        &["stopLossPct", "stop_loss_pct", "stop-loss-pct"],
        "an exit threshold: already-open positions were entered under the old one, \
         and a live change moves their risk budget invisibly",
    ),
    (
        &["takeProfitPct", "take_profit_pct", "take-profit-pct"],
        "an exit threshold — same reason as stopLossPct",
    ),
    (
        &["privateKey", "private_key", "POLYMARKET_PRIVATE_KEY"],
        "credentials are read from the environment at startup and the live executor \
         is built from them; they are never a runtime parameter",
    ),
    (
        &[
            "seedBalance",
            "seed_balance",
            "drySeedBalance",
            "dry_seed_balance",
        ],
        "the ledger's principal is fixed when the session opens; changing it \
         mid-session breaks the balance identity the audit checks",
    ),
    (
        &["sizeUsd", "size_usd", "sizePct", "size_pct"],
        "the per-entry BUDGET, not a bound: it decides how much a new ticket \
         commits, so a live change moves every future entry's size at once",
    ),
];

/// `key` with case and separators dropped, so the three spellings of one knob
/// compare equal.
fn normalised(key: &str) -> String {
    key.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Why `key` cannot be hot-changed, or `None` when it is not a named refusal
/// (the typed patch still refuses it if it is outside [`HOT_RELOADABLE`]).
pub fn hot_reload_refusal(key: &str) -> Option<&'static str> {
    let key = normalised(key);
    HOT_RELOAD_REFUSED
        .iter()
        .find(|(names, _)| names.iter().any(|n| normalised(n) == key))
        .map(|(_, why)| *why)
}

#[derive(Debug, Default)]
pub struct RiskGate {
    config: RiskConfig,
    killed: bool,
    kill_reason: Option<String>,
}

/// Consecutive-loss circuit breaker (mirrors the Node engine's MAX_CONSECUTIVE_LOSSES).
#[derive(Debug)]
pub struct LossBreaker {
    max_consecutive_losses: u32,
    cooldown_sec: i64,
    consecutive_losses: u32,
    halted_until_ms: i64,
}

impl LossBreaker {
    pub fn new(max_consecutive_losses: u32, cooldown_sec: i64) -> Self {
        Self {
            max_consecutive_losses,
            cooldown_sec,
            consecutive_losses: 0,
            halted_until_ms: 0,
        }
    }

    pub fn record(&mut self, net_pnl: Decimal, now_ms: i64) -> bool {
        if net_pnl < Decimal::ZERO {
            self.consecutive_losses += 1;
            if self.consecutive_losses >= self.max_consecutive_losses {
                self.halted_until_ms = now_ms + self.cooldown_sec * 1000;
                return true; // tripped
            }
        } else if net_pnl > Decimal::ZERO {
            self.consecutive_losses = 0;
        }
        false
    }

    pub fn is_halted(&self, now_ms: i64) -> bool {
        now_ms < self.halted_until_ms
    }

    /// Clear the halt if its cooldown elapsed; returns true if it just resumed.
    pub fn maybe_resume(&mut self, now_ms: i64) -> bool {
        if self.halted_until_ms > 0 && now_ms >= self.halted_until_ms {
            self.halted_until_ms = 0;
            self.consecutive_losses = 0;
            return true;
        }
        false
    }

    pub fn consecutive_losses(&self) -> u32 {
        self.consecutive_losses
    }
    pub fn halted_until_ms(&self) -> i64 {
        self.halted_until_ms
    }
}

/// Consecutive-loss breakers, ONE PER STRATEGY (KI-10 / D-18 option A).
///
/// A losing streak in one leg freezes only THAT leg's entries, so a
/// multi-strategy run stays attributable — with a single global breaker, any
/// strategy's streak silently vetoed every other strategy's candidates and the
/// out-of-sample numbers could not be read per strategy (see
/// `reports/TREND_FOLLOW_HOLDOUT_REPORT.md` §3.2).
///
/// The split is deliberately limited to the consecutive-loss breaker: the daily
/// loss cap and the kill switch stay GLOBAL, because they are account-level
/// constraints rather than per-strategy heuristics.
#[derive(Debug)]
pub struct LossBreakers {
    max_consecutive_losses: u32,
    cooldown_sec: i64,
    per_strategy: HashMap<String, LossBreaker>,
}

impl LossBreakers {
    pub fn new(max_consecutive_losses: u32, cooldown_sec: i64) -> Self {
        Self {
            max_consecutive_losses,
            cooldown_sec,
            per_strategy: HashMap::new(),
        }
    }

    /// Record a closed trade for `strategy`. Returns true when THIS strategy's
    /// breaker just tripped (its own cooldown starts now).
    pub fn record(&mut self, strategy: &str, net_pnl: Decimal, now_ms: i64) -> bool {
        let b = self
            .per_strategy
            .entry(strategy.to_string())
            .or_insert_with(|| LossBreaker::new(self.max_consecutive_losses, self.cooldown_sec));
        b.record(net_pnl, now_ms)
    }

    /// E26 (§4.2): record a close under an EXPLICIT threshold pair — the
    /// account-level streak (`account_breaker_key`) runs the account's own
    /// configured bounds, not the kernel-wide pair the constructor holds.
    /// The breaker created for `key` keeps the pair it was born with for its
    /// whole life (the same rule the strategy breakers follow, whose pair
    /// happens to equal the shared one).
    pub fn record_with(
        &mut self,
        key: &str,
        max_consecutive_losses: u32,
        cooldown_sec: i64,
        net_pnl: Decimal,
        now_ms: i64,
    ) -> bool {
        let b = self
            .per_strategy
            .entry(key.to_string())
            .or_insert_with(|| LossBreaker::new(max_consecutive_losses, cooldown_sec));
        b.record(net_pnl, now_ms)
    }

    /// F4: unwind one recorded close for `strategy`. A FAILED status arriving
    /// for a trade whose close was already booked must not leave the breaker
    /// counting a close that never settled.
    ///
    /// `streak_before` is the consecutive-loss count on file just before the
    /// close was recorded; a reversed WIN had reset the streak and that is the
    /// only recoverable value for it. A reversed loss decrements the count and
    /// lifts a halt this loss caused (the count dropping below the trip
    /// threshold means the halt's cause is gone).
    pub fn retract(&mut self, strategy: &str, net_pnl: Decimal, streak_before: u32) {
        let Some(b) = self.per_strategy.get_mut(strategy) else {
            return;
        };
        if net_pnl < Decimal::ZERO {
            b.consecutive_losses = b.consecutive_losses.saturating_sub(1);
            // The lift condition reads the breaker's OWN threshold, not the
            // shared pair: strategy breakers were born from the shared pair
            // (identical behavior), but an E26 account key (§4.2,
            // `record_with`) carries the account matrix's own pair — a halt
            // it caused must lift when the streak drops below ITS number.
            if b.halted_until_ms > 0 && b.consecutive_losses < b.max_consecutive_losses {
                b.halted_until_ms = 0;
            }
        } else if net_pnl > Decimal::ZERO {
            b.consecutive_losses = streak_before;
        }
    }

    /// Is `strategy` currently halted? An unknown strategy is never halted —
    /// a breaker only exists once that leg has recorded a close.
    pub fn is_halted(&self, strategy: &str, now_ms: i64) -> bool {
        self.per_strategy
            .get(strategy)
            .is_some_and(|b| b.is_halted(now_ms))
    }

    pub fn halted_until_ms(&self, strategy: &str) -> i64 {
        self.per_strategy
            .get(strategy)
            .map_or(0, |b| b.halted_until_ms())
    }

    pub fn consecutive_losses(&self, strategy: &str) -> u32 {
        self.per_strategy
            .get(strategy)
            .map_or(0, |b| b.consecutive_losses())
    }

    /// Clear any active halt/streak for `strategy` (used when an operator
    /// explicitly unfreezes an account-level breaker gate).
    pub fn clear(&mut self, strategy: &str) {
        self.per_strategy.remove(strategy);
    }

    /// Clear the halts whose cooldown elapsed; returns the strategies that just
    /// resumed, so the caller can log/report one resume per strategy.
    pub fn maybe_resume_all(&mut self, now_ms: i64) -> Vec<String> {
        let mut resumed = Vec::new();
        for (name, b) in self.per_strategy.iter_mut() {
            if b.maybe_resume(now_ms) {
                resumed.push(name.clone());
            }
        }
        resumed.sort();
        resumed
    }

    /// Strategies with an active halt at `now_ms` (observability/tests).
    pub fn halted(&self, now_ms: i64) -> Vec<String> {
        let mut v: Vec<String> = self
            .per_strategy
            .iter()
            .filter(|(_, b)| b.is_halted(now_ms))
            .map(|(name, _)| name.clone())
            .collect();
        v.sort();
        v
    }

    /// Issue #390 (replay deadline jump): the earliest instant any strategy
    /// breaker resumes, `i64::MAX` when none is halted. Pure read — no halt
    /// state is consumed, so a wake that lands on this instant still sees
    /// `maybe_resume_all` fire exactly as the every-tick walk would have.
    pub fn next_resume_ms(&self) -> i64 {
        self.per_strategy
            .values()
            .filter(|b| b.halted_until_ms > 0)
            .map(|b| b.halted_until_ms)
            .min()
            .unwrap_or(i64::MAX)
    }
}

impl RiskGate {
    pub fn new(config: RiskConfig) -> Self {
        Self {
            config,
            killed: false,
            kill_reason: None,
        }
    }

    pub fn kill(&mut self, reason: impl Into<String>) {
        self.killed = true;
        self.kill_reason = Some(reason.into());
    }
    pub fn resume(&mut self) {
        self.killed = false;
        self.kill_reason = None;
    }
    pub fn is_killed(&self) -> bool {
        self.killed
    }
    /// Why trading is frozen, when it is.
    pub fn kill_reason(&self) -> Option<&str> {
        self.kill_reason.as_deref()
    }
    pub fn set_config(&mut self, c: RiskConfig) {
        self.config = c;
    }

    /// The live risk config (runtime updates land here, not in `CoreConfig`).
    pub fn config(&self) -> &RiskConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut RiskConfig {
        &mut self.config
    }

    /// E26 (§4.4): the systemic limit set in force. A readout, not a lock —
    /// the same no-side-effect posture the `risk.limits` wire answer keeps.
    pub fn systemic_snapshot(&self) -> &crate::risk::limits::SystemicRiskLimits {
        &self.config.systemic
    }

    /// The risk limits in force for ONE account: the account's own row when
    /// one exists, else the default/fallback matrix. The admission path and
    /// the arbitration pipeline both resolve through this one lookup.
    pub fn account_limits(&self, account_id: &str) -> &crate::risk::limits::AccountRiskLimits {
        self.config.systemic.account_for(account_id)
    }

    /// Install one account's risk row (the panel write path). The default
    /// matrix is untouched; callers that need the legacy single-account
    /// spelling update it explicitly.
    pub fn set_account_limits(
        &mut self,
        account_id: &str,
        limits: crate::risk::limits::AccountRiskLimits,
    ) {
        self.config.systemic.set_account(account_id, limits);
    }

    /// The effective per-order notional cap for ONE account: the account's
    /// own bound OR'd with the CLI fallback, tighter one wins, `None` = the
    /// cap is off (unlimited). This is the clamp-side twin of the gate inside
    /// [`check_with_equity`]: the sizing path reads it to shrink an over-cap
    /// ticket BEFORE submission, so the gate itself never fires on the
    /// clamped order (#1199 — silent clamp instead of reject).
    pub fn per_order_cap(&self, account_id: &str) -> Option<Decimal> {
        let account_cap = &self.account_limits(account_id).max_order_notional_usd;
        let cli_cap = self.config.max_order_notional;
        match (
            account_cap.is_enabled().then_some(account_cap.value()),
            (cli_cap > Decimal::ZERO).then_some(cli_cap),
        ) {
            (Some(a), Some(c)) => Some(a.min(c)),
            (Some(a), None) => Some(a),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        }
    }

    pub fn check(&self, req: &OrderRequest) -> CoreResult<()> {
        self.check_with_equity(req, Decimal::ZERO)
    }

    /// [`RiskGate::check`] with the account's cash equity, which the
    /// equity-relative per-order cap (#202) is a percentage of. The caller that
    /// knows the balance is the one that holds the ledger, so the equity is
    /// passed in rather than remembered here: a stored copy can go stale, and a
    /// stale equity silently bounds a grown account by an old number.
    ///
    /// `equity_usd <= 0` means "unknown" and disables only the relative cap. An
    /// absent equity must not veto orders (the cap is a bound, and refusing
    /// everything because a caller did not say how big the account is would be
    /// the wrong failure); the wiring test in `service` is what keeps the live
    /// path from silently losing the cap.
    pub fn check_with_equity(&self, req: &OrderRequest, equity_usd: Decimal) -> CoreResult<()> {
        self.check_with_equity_exempt(req, equity_usd, false)
    }

    /// Same as [`Self::check_with_equity`], with an explicit
    /// `exempt_exposure_reducing` flag for BUY orders that reduce directional
    /// exposure (e.g. `gap-fill-taker` hedge stop-loss buying the counterpart
    /// leg of a naked pair). Like `closes_exposure`, an exposure-reducing
    /// hedge bypasses the kill switch, per-order notional cap, and
    /// equity-relative cap while still enforcing price-band and positive-size
    /// invariants.
    pub fn check_with_equity_exempt(
        &self,
        req: &OrderRequest,
        equity_usd: Decimal,
        exempt_exposure_reducing: bool,
    ) -> CoreResult<()> {
        let exposure_reducing = closes_exposure(req) || exempt_exposure_reducing;
        // The kill switch freezes NEW exposure, never the way OUT of it. A kill
        // is raised exactly when the book is most dangerous (venue refusals,
        // failed self-check, blind sweeps), so vetoing the closing SELL or
        // exposure-reducing hedge BUY would stretch the stop-limited risk into
        // a total one: the escape hatch has to stay open by construction
        // (P0 #174). A genuine global stop of trading is a process-level action
        // (`service` stop path), not an order rejection.
        if self.killed && !exposure_reducing {
            return Err(CoreError::new(
                CoreErrorCode::KillSwitchActive,
                self.kill_reason
                    .clone()
                    .unwrap_or_else(|| "kill switch active".into()),
            ));
        }
        if req.price <= self.config.min_price || req.price > self.config.max_price {
            return Err(CoreError::new(
                CoreErrorCode::RiskRejected,
                format!(
                    "price {} outside ({}..{}]",
                    req.price, self.config.min_price, self.config.max_price
                ),
            ));
        }
        if req.size <= Decimal::ZERO {
            return Err(CoreError::new(
                CoreErrorCode::RiskRejected,
                "size must be positive",
            ));
        }
        // Notional cap applies to new BUY commitment; SELL and exposure-reducing
        // hedge rescue BUYs are exempt so a naked pair leg is never trapped or
        // partially clipped.
        if req.side == Side::Buy && !exposure_reducing {
            let account_cap = &self
                .account_limits(req.account_id.as_str())
                .max_order_notional_usd;
            let cli_cap = self.config.max_order_notional;
            let cap = match (
                account_cap.is_enabled().then_some(account_cap.value()),
                (cli_cap > Decimal::ZERO).then_some(cli_cap),
            ) {
                (Some(a), Some(c)) => Some(a.min(c)),
                (Some(a), None) => Some(a),
                (None, Some(c)) => Some(c),
                (None, None) => None,
            };
            if let Some(cap_value) = cap {
                let notional = req.price * req.size;
                if notional > cap_value {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!("notional {notional} exceeds per-order cap {}", cap_value),
                    ));
                }
            }
        }
        // P0 #202 — the equity-relative cap. Bounds new exposure only;
        // closes and exposure-reducing hedge rescues are exempt (#174).
        if !exposure_reducing
            && self.config.max_order_notional_pct > Decimal::ZERO
            && equity_usd > Decimal::ZERO
        {
            let cap = equity_usd * self.config.max_order_notional_pct / Decimal::ONE_HUNDRED;
            let notional = req.price * req.size;
            if notional > cap {
                return Err(CoreError::new(
                    CoreErrorCode::RiskRejected,
                    format!(
                        "notional {notional} exceeds the {}% equity cap {cap} (equity {equity_usd}); \
                         size the order down or raise the cap — the cap never truncates",
                        self.config.max_order_notional_pct
                    ),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FillPolicy, Side};
    use crate::risk::limits::{Bound, LimitSource};
    use rust_decimal_macros::dec;

    fn req(side: Side, price: Decimal, size: Decimal) -> OrderRequest {
        OrderRequest {
            token_id: "t".into(),
            condition_id: "c".into(),
            side,
            mode: FillPolicy::Taker,
            price,
            size,
            internal_key: "k".into(),
            strategy: "s".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            round_slot: 1,
            account_id: crate::model::default_account_id(),
        }
    }

    fn req_with_key(side: Side, key: &str) -> OrderRequest {
        OrderRequest {
            internal_key: key.into(),
            ..req(side, dec!(0.5), dec!(4))
        }
    }

    #[test]
    fn gates_notional_and_kill() {
        let mut g = RiskGate::new(RiskConfig {
            systemic: crate::risk::limits::SystemicRiskLimits {
                account: crate::risk::limits::AccountRiskLimits {
                    max_order_notional_usd: Bound::new(dec!(3), LimitSource::Flag),
                    ..Default::default()
                },
                accounts: Default::default(),
            },
            ..Default::default()
        });
        // 0.5 * 4 = 2.0 within cap; 0.5 * 8 = 4.0 rejected.
        g.check(&req(Side::Buy, dec!(0.5), dec!(4))).unwrap();
        g.check(&req(Side::Buy, dec!(0.5), dec!(8))).unwrap_err();
        g.kill("manual");
        assert_eq!(
            g.check(&req(Side::Buy, dec!(0.5), dec!(1)))
                .unwrap_err()
                .code,
            CoreErrorCode::KillSwitchActive
        );
        g.resume();
        g.check(&req(Side::Buy, dec!(0.5), dec!(1))).unwrap();
    }

    /// P0 #174: the kill switch freezes entries, never the exit. A kill is
    /// raised exactly when the book is most dangerous, so a blocked closing
    /// SELL turns the stop-limited risk into a total one.
    #[test]
    fn kill_switch_freezes_entries_but_never_exits() {
        let mut g = RiskGate::new(RiskConfig {
            systemic: crate::risk::limits::SystemicRiskLimits {
                account: crate::risk::limits::AccountRiskLimits {
                    max_order_notional_usd: Bound::new(dec!(3), LimitSource::Flag),
                    ..Default::default()
                },
                accounts: Default::default(),
            },
            ..Default::default()
        });
        g.kill("self-check failed");
        let buy = req(Side::Buy, dec!(0.5), dec!(1));
        assert_eq!(
            g.check(&buy).unwrap_err().code,
            CoreErrorCode::KillSwitchActive,
            "entries stay frozen"
        );
        // Every closing-intent prefix the placement path produces must pass.
        // The escalated variant is here because a maker→taker close leg keeps
        // the SAME key with `:escalated` appended (service.rs), so an exemption
        // that stopped at the first colon would re-lock the exit exactly when
        // the maker leg failed to fill.
        for key in [
            "exit:tok:StopLoss",
            "exit-strategy:tok:close",
            "flatten:hft-3",
            "exit-residual:tok",
            "exit:tok:StopLoss:escalated",
            "flatten:hft-3:escalated",
            "exit-residual:tok:escalated",
        ] {
            g.check(&req_with_key(Side::Sell, key))
                .unwrap_or_else(|e| panic!("{key} must pass the kill gate: {e}"));
        }
        // A SELL that does NOT name a close intent is not assumed to reduce
        // exposure, so it stays frozen with the entries.
        assert_eq!(
            g.check(&req_with_key(Side::Sell, "spread_arb:BTC"))
                .unwrap_err()
                .code,
            CoreErrorCode::KillSwitchActive
        );
        // The exemption is from the KILL gate only: the other invariants still
        // apply to a closing SELL (size must be positive, price in band).
        assert_eq!(
            g.check(&OrderRequest {
                internal_key: "flatten:hft-1".into(),
                size: Decimal::ZERO,
                ..req(Side::Sell, dec!(0.5), dec!(1))
            })
            .unwrap_err()
            .code,
            CoreErrorCode::RiskRejected
        );
        // ...and resuming restores entries.
        g.resume();
        g.check(&buy).unwrap();
    }

    /// P0 #202: the per-order notional bound written as a share of the account
    /// — and the one thing it must never do, block the way out of a position.
    #[test]
    fn equity_notional_cap_rejects_over_cap_orders_but_never_closes() {
        // A 4.8 USDC account with a 20% cap: 0.96 USD per order. The absolute
        // cap is deliberately wide (1000) so only the RELATIVE one can bite.
        let equity = dec!(4.8);
        let g = RiskGate::new(RiskConfig {
            systemic: crate::risk::limits::SystemicRiskLimits {
                account: crate::risk::limits::AccountRiskLimits {
                    max_order_notional_usd: Bound::new(dec!(1000), LimitSource::Flag),
                    ..Default::default()
                },
                accounts: Default::default(),
            },
            max_order_notional_pct: dec!(20),
            ..Default::default()
        });
        // The measured live ticket — 10 shares at 0.40 = 4.00 = 83% of the
        // account — is refused. This is the order the 6.00 absolute cap waved
        // through (issue #202's premise).
        let err = g
            .check_with_equity(&req(Side::Buy, dec!(0.40), dec!(10)), equity)
            .unwrap_err();
        assert_eq!(err.code, CoreErrorCode::RiskRejected);
        assert!(
            err.message.contains("equity cap"),
            "the refusal must name the cap that bit: {}",
            err.message
        );
        // The largest whole ticket inside the cap passes: 2 shares = 0.80.
        g.check_with_equity(&req(Side::Buy, dec!(0.40), dec!(2)), equity)
            .unwrap();
        // "Any one order" means any: a SELL that does not name a close intent
        // is bounded too. Today's gate only capped BUYs; this is the wider
        // scope of the new cap, and it is why the exemption below matters.
        assert_eq!(
            g.check_with_equity(&req_with_key(Side::Sell, "spread_arb:BTC"), equity)
                .unwrap_err()
                .code,
            CoreErrorCode::RiskRejected
        );
        // Every close-intent spelling passes at a notional far over the cap
        // (10 shares at 0.60 = 6.00 = 6.25x). This is the escape hatch #174
        // depends on; a cap that re-locks it is #174 over again.
        for key in [
            "exit:tok:StopLoss",
            "exit-strategy:tok:close",
            "flatten:hft-3",
            "exit-residual:tok",
            "exit:tok:StopLoss:escalated",
            "flatten:hft-3:escalated",
        ] {
            let mut close = req_with_key(Side::Sell, key);
            close.price = dec!(0.60);
            close.size = dec!(10);
            g.check_with_equity(&close, equity)
                .unwrap_or_else(|e| panic!("{key} must pass the equity cap: {e}"));
        }
        // The exemption is exactly one gate wide: the other invariants still
        // apply to a closing SELL (here: size must be positive).
        assert_eq!(
            g.check_with_equity(
                &OrderRequest {
                    internal_key: "flatten:hft-1".into(),
                    size: Decimal::ZERO,
                    ..req(Side::Sell, dec!(0.5), dec!(1))
                },
                equity
            )
            .unwrap_err()
            .code,
            CoreErrorCode::RiskRejected
        );
    }

    /// Unconfigured (`pct = 0`) and equity-less calls must behave exactly as
    /// before: the relative cap exists only when someone asked for it, so a
    /// shipped deployment's order flow is unchanged by this PR.
    #[test]
    fn equity_notional_cap_is_inert_when_unconfigured_or_equityless() {
        let plain = RiskGate::new(RiskConfig {
            systemic: crate::risk::limits::SystemicRiskLimits {
                account: crate::risk::limits::AccountRiskLimits {
                    max_order_notional_usd: Bound::new(dec!(3), LimitSource::Flag),
                    ..Default::default()
                },
                accounts: Default::default(),
            },
            ..Default::default()
        });
        // 6.00 over the absolute 3.00 cap → refused by the ABSOLUTE cap only.
        assert!(
            plain
                .check_with_equity(&req(Side::Buy, dec!(0.60), dec!(10)), dec!(4.8))
                .is_err()
        );
        // 2.00 under it → admitted, with or without an equity argument.
        plain
            .check_with_equity(&req(Side::Buy, dec!(0.5), dec!(4)), dec!(4.8))
            .unwrap();
        plain
            .check_with_equity(&req(Side::Buy, dec!(0.5), dec!(4)), Decimal::ZERO)
            .unwrap();
        // Relative cap armed, equity unknown: still inert (2.00 is 42% of 4.8,
        // and with the equity stated it IS refused — so the only difference
        // between these two lines is the argument).
        let armed = RiskGate::new(RiskConfig {
            systemic: crate::risk::limits::SystemicRiskLimits {
                account: crate::risk::limits::AccountRiskLimits {
                    max_order_notional_usd: Bound::new(dec!(1000), LimitSource::Flag),
                    ..Default::default()
                },
                accounts: Default::default(),
            },
            max_order_notional_pct: dec!(20),
            ..Default::default()
        });
        armed
            .check_with_equity(&req(Side::Buy, dec!(0.5), dec!(4)), Decimal::ZERO)
            .unwrap();
        assert!(
            armed
                .check_with_equity(&req(Side::Buy, dec!(0.5), dec!(4)), dec!(4.8))
                .is_err()
        );
    }

    #[test]
    fn breaker_trips_on_consecutive_losses_and_resumes() {
        let mut b = LossBreaker::new(3, 300);
        assert!(!b.record(dec!(-1), 0));
        assert!(!b.record(dec!(-1), 1));
        assert!(b.record(dec!(-1), 2)); // 3rd loss trips
        assert!(b.is_halted(1000));
        // A win resets the streak but the halt persists until cooldown.
        assert!(!b.record(dec!(5), 2000));
        assert!(b.is_halted(2000));
        assert!(b.maybe_resume(300_100));
        assert!(!b.is_halted(300_100));
        assert_eq!(b.consecutive_losses(), 0);
    }

    /// KI-10 / D-18 option A: one leg's losing streak must freeze only that leg.
    #[test]
    fn a_per_strategy_breaker_does_not_freeze_other_strategies() {
        let mut bs = LossBreakers::new(3, 300);
        // Two losses are below the threshold; the third trips.
        assert!(!bs.record("trend_follow", dec!(-1), 0));
        assert!(!bs.record("trend_follow", dec!(-1), 1));
        assert!(bs.record("trend_follow", dec!(-1), 2));
        assert!(bs.is_halted("trend_follow", 1_000));
        assert!(
            !bs.is_halted("spread_arb", 1_000),
            "an unrelated strategy must stay free to enter"
        );
        assert!(!bs.is_halted("never_seen", 1_000));
        assert_eq!(bs.halted(1_000), vec!["trend_follow".to_string()]);

        // A win on the halted leg clears the streak but not the cooldown.
        assert!(!bs.record("trend_follow", dec!(5), 2_000));
        assert!(bs.is_halted("trend_follow", 2_000));
        // Other legs keep recording normally while the halt is active.
        assert!(!bs.record("spread_arb", dec!(-1), 2_000));
        assert_eq!(bs.consecutive_losses("spread_arb"), 1);

        assert_eq!(
            bs.maybe_resume_all(300_100),
            vec!["trend_follow".to_string()]
        );
        assert!(!bs.is_halted("trend_follow", 300_100));
        assert!(bs.halted(300_100).is_empty());
        // A second pass resumes nothing (the halt is already cleared).
        assert!(bs.maybe_resume_all(400_000).is_empty());
    }

    /// #191 — the hot-reload boundary is a WALL, not a mood. The allowed set and
    /// the refused table must not overlap (a knob both allowed and refused is an
    /// unanswered question), and a refused knob must answer in the spellings an
    /// operator actually reaches for: the wire camelCase, the struct/TOML
    /// snake_case, the `--flag`. The refusal is the feature, so it is pinned
    /// here rather than left to the message text of one RPC test.
    #[test]
    fn the_hot_reload_boundary_names_what_it_refuses() {
        for allowed in HOT_RELOADABLE {
            assert!(
                hot_reload_refusal(allowed).is_none(),
                "{allowed} is inside the patch, so it cannot be refused by name"
            );
        }
        for key in [
            "maxDailyLossUsd",
            "max_daily_loss_usd",
            "max-daily-loss",
            "maxDailyLossEquityPct",
            "stopLossPct",
            "stop_loss_pct",
            "takeProfitPct",
            "privateKey",
            "dry_seed_balance",
            "size_pct",
        ] {
            assert!(
                hot_reload_refusal(key).is_some(),
                "{key} must be refused WITH a reason, not as an unknown field"
            );
        }
        // Nothing else is claimed: an unknown key is refused by the schema, and
        // this table must not invent an explanation for it.
        assert!(hot_reload_refusal("maxOrderNotionalUsd").is_none());
        assert!(hot_reload_refusal("aKnobThatDoesNotExist").is_none());
    }
}

// ── E26 (§4): systemic limits + the survival binding ─────────────────────────
//
// The gate above is untouched — the hard constraint is that the EXISTING
// judgment bodies get zero edits (§14.3: a modified existing check is
// rejected at review). Everything E26 adds lives in these two submodules;
// the readout (`risk.limits`) and the tail-append hooks wire them in,
// default-off (§4.1 factory-silent): an unconfigured kernel behaves
// exactly as before.
/// issue #1189: the per-account risk/exit rows' durable store (`account_risk`
/// / `account_exit_policy`). `None` = the env fallback the tests run under.
pub mod account_store;
pub mod bulkhead;
pub mod limits;
pub mod physics;
pub mod trading_window;
// E-VA: strategy-level virtual accounts — a risk-layer quota book on the
// (account, strategy) axis. Default-off: an unconfigured core never holds a
// pot and every call site short-circuits on `governed` (byte-identical bypass).
pub mod virtual_account;
