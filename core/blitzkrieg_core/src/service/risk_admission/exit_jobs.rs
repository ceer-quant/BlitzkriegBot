//! The strategy-exit submission pipeline, split from `exits.rs` verbatim
//! (issue #963: the #780 file-size ratchet — pure code motion, no logic
//! edits). The intent half resolves `StrategyExitIntent`s into [`ExitJob`]s
//! and the submission half places them; `run_exit_checks` (which stays in
//! `exits.rs`, adding the policy-ladder and residual halves) and the engine
//! cycle's same-cycle submission (`submit_strategy_exits_now`, the #963 exit
//! priority fix) share BOTH halves here.

use super::exits::{
    exit_reason_from_strategy_tag, position_pnl_pct, reason_is_profit_side,
    strategy_signal_sell_bid,
};
use super::*;
use crate::position::OpenPosition;

/// A unit of closing work resolved against a concrete open position.
///
/// #963: hoisted from `run_exit_checks`'s local scope so the strategy-signal
/// half of the exit pipeline (`exit_jobs_from_strategy_intents` +
/// `submit_exit_jobs`) can also serve the engine cycle's same-cycle intent
/// submission — an exit signal born in `engine_evaluate` must not wait behind
/// the entries that same cycle places.
#[derive(Clone)]
pub(crate) struct ExitJob {
    pub(crate) position_id: String,
    pub(crate) token: String,
    pub(crate) condition_id: String,
    pub(crate) price: Decimal,
    pub(crate) reason: ExitReason,
    pub(crate) use_maker: bool,
    /// #915: the strategy's own maker-TP limit (validated against the
    /// live book in the submission loop before it is used). `None` =
    /// the kernel's own maker pricing (`maker_exit_price`).
    pub(crate) exit_price: Option<Decimal>,
    pub(crate) internal_key: String,
    pub(crate) strategy: String,
    pub(crate) asset: String,
    pub(crate) direction: String,
    /// E28 (§9.2): the account the closing SELL spends from — the
    /// position's own book, so an exit can never debit another account.
    pub(crate) account_id: AccountId,
    /// Issue #464: shares to sell (`None` = the whole sellable
    /// position, every path's historical behavior). A ladder step's
    /// tranche rides here from the `ExitRequest`.
    pub(crate) close_shares: Option<Decimal>,
}

impl Core {
    /// #963: submit strategy-signal close intents IMMEDIATELY, before this
    /// cycle's entries are placed. The live engine cycle drains exit intents
    /// from the strategies in the same call that places their entries; the
    /// deferred path (extend `strategy_exits`, consume next tick's
    /// `run_exit_checks`) let the entry win the same-cycle race every time —
    /// the exit signal waited a full maintenance interval behind the very
    /// orders it races for liquidity. Replays keep the deferred path (the
    /// #390 scheduling shape is output-pinned); merge intents stay deferred
    /// too (a pair collection is settlement work, not a liquidity race).
    pub(crate) fn submit_strategy_exits_now(
        &mut self,
        intents: Vec<crate::strategies::StrategyExitIntent>,
        now_ms: i64,
    ) {
        let (merge_intents, sell_intents): (Vec<_>, Vec<_>) =
            intents.into_iter().partition(|i| i.reason == "merge");
        self.strategy_exits.extend(merge_intents);
        let mut has_job: HashSet<String> = HashSet::new();
        let jobs = self.exit_jobs_from_strategy_intents(sell_intents, &mut has_job, now_ms);
        self.submit_exit_jobs(jobs, now_ms);
        // Immediately merge any complete UP+DOWN pair created by a same-cycle
        // synthetic hedge-exit before the next 25ms tick can re-emit a strategy
        // close intent on the original leg and tear the locked pair apart.
        self.auto_merge_hedge_exit_pairs(now_ms);
    }

    /// Resolve strategy-signal close intents into [`ExitJob`]s: the intent half
    /// of `run_exit_checks` (position resolution, the fresh-bid pricing gate,
    /// the maker-first advisory gates, reason mapping). Verbatim from the loop
    /// it replaces (pure code motion, #963).
    pub(crate) fn exit_jobs_from_strategy_intents(
        &mut self,
        intents: Vec<crate::strategies::StrategyExitIntent>,
        has_job: &mut HashSet<String>,
        now_ms: i64,
    ) -> Vec<ExitJob> {
        let mut jobs: Vec<ExitJob> = Vec::new();
        // Strategy-signal exits: resolve the token to a live position and price
        // off its latest valuation, exactly like a manual flatten. The intent's
        // OWN account is the first key (账户↔venue 解耦: two scopes can hold
        // the same token; the close must land on the intending scope's row),
        // and the job's internal key carries the account segment so two
        // accounts' exit ladders never collide in the place-cooldown/dedup
        // map. A legacy intent (no account — the pre-fanout shape) resolves
        // to `default`, the same row it always hit.
        for intent in intents {
            // #915: the strategy MAY ride its own maker-TP limit
            // (`exit_price`) on the intent. It is honoured ONLY when the same
            // maker-first gate stack accepts the close as a maker — a price
            // advisory can never convert a taker exit into a maker one.
            let strategy_exit_price = intent
                .exit_price
                .as_deref()
                .and_then(|s| Decimal::from_str_exact(s).ok());
            let intent_account = AccountId::from(intent.account_id.as_str());
            let Some(pos) = self
                .positions
                .open_positions()
                .iter()
                .find(|p| p.token_id == intent.token_id && p.account_id == intent_account)
                .cloned()
            else {
                continue;
            };
            if !has_job.insert(pos.id.clone()) {
                continue; // an automated/policy exit already closes it this cycle
            }
            if self.is_already_paired_hedge_exit_position(&pos) {
                tracing::debug!(
                    target: "exit",
                    position_id = %pos.id,
                    token = %pos.token_id,
                    strategy = %pos.strategy,
                    "strategy exit skipped: position is already hedge-paired awaiting auto-merge"
                );
                continue;
            }
            // Best bid only. A missing or stale bid must not fall through to
            // the mid or to `current_price` (a display mark). The strategy
            // already judged the exit off this same bid; selling a different
            // number would book a profit nobody was offering.
            let max_book_age_sec = self.exit_config_for(&pos.account_id).max_book_age_sec;
            let Some(price) =
                strategy_signal_sell_bid(self.books.get(&pos.token_id), now_ms, max_book_age_sec)
            else {
                // 2026-11-08 pre-release find: a restored position whose book
                // never freshens re-emits this intent every engine tick, and
                // the per-tick INFO ran at hundreds of lines/second for
                // minutes (~2M lines from one boot). Log the state CHANGE:
                // once per position while the withhold holds, cleared as soon
                // as a fresh bid resolves it again.
                if self.withheld_exit_logged.insert(pos.id.clone()) {
                    tracing::info!(
                        token = %pos.token_id,
                        strategy = %pos.strategy,
                        "strategy exit withheld: no fresh best bid (will not sell the mid)"
                    );
                }
                continue;
            };
            // Fresh bid back: the next withhold for this position is news
            // again.
            self.withheld_exit_logged.remove(&pos.id);
            let tag: String = intent
                .reason
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .take(32)
                .collect();
            // #935 fix 1: the strategy's own reason is what the ledger records
            // when this close fills. Only tags that map to a real `ExitReason`
            // variant pass through; an unknown tag keeps the historic blanket
            // `StrategySignal` stamp (old files are never rewritten either
            // way, so history stays stable).
            let reason = exit_reason_from_strategy_tag(&intent.reason);
            // Anti-instant-spread-stop-loss guard: strategy-emitted `stop_loss`
            // intents must respect the account's `exit_grace_sec` (default 3s)
            // whenever the live two-sided mid has not crashed past the kernel's
            // stop_loss_pct, so a fresh maker fill is never instantaneously
            // dumped as a Taker on tick 0–2s by the initial bid-ask spread.
            // `ThesisDeathExit`, `TakeProfit`, `TimeExit`, and real crashes
            // are unaffected.
            let exit_cfg = self.exit_config_for(&pos.account_id);
            if reason == ExitReason::StopLoss {
                let grace = exit_cfg.exit_grace_sec;
                let hold_sec = (now_ms.saturating_sub(pos.entered_at_ms)) / 1_000;
                if grace > 0 && hold_sec < grace {
                    let stop_pct = if self
                        .engine
                        .as_ref()
                        .is_some_and(|e| e.strategy_holds_to_settlement(&pos.strategy))
                    {
                        exit_cfg.holder_stop_pct
                    } else {
                        exit_cfg.stop_loss_pct
                    };
                    let mid_crashed = self.books.get(&pos.token_id).is_some_and(|b| {
                        let view = crate::exit_policy::BookView::from_book(b, b.received_ms);
                        view.mid_price > Decimal::ZERO
                            && stop_pct > Decimal::ZERO
                            && crate::exit_policy::pnl_pct(view.mid_price, pos.entry_price)
                                <= -stop_pct
                    });
                    if !mid_crashed {
                        tracing::debug!(
                            token = %pos.token_id,
                            strategy = %pos.strategy,
                            hold_sec,
                            grace,
                            "strategy stop_loss withheld during exit_grace_sec window"
                        );
                        continue;
                    }
                }
            }
            // #935 fix 2: a TP-class close may rest as a maker (the advisory
            // rides the intent; the gate + the driver's own `use_maker` have
            // to agree). Stops and time outs never convert — #915's
            // counterfactual showed a resting stop does not protect a
            // crashing leg (0/2), so `use_maker` on those reasons is ignored
            // no matter what the strategy declared.
            // #939: the depth-loss half. `reason_is_profit_side` passes a
            // `trailing_stop` tag from the ROUND side of the ledger, but the
            // trailing math itself anchors nothing at entry (`gave_back`
            // constrains peak−cur only; manifest knobs like arm=0/give=500
            // fire it below the entry too) — gate on the position's own
            // holders' PnL mark instead: a close the kernel is ALREADY below
            // its entry on is a loss to be escaped, not a profit to bank.
            // Resting it above the bid would repeat #915's "stop resting,
            // 0/2 filled" (the maker-first maker never crosses a falling
            // touch until `maker_timeout_ms` escalates it), so when the
            // position is underwater the advisory degrades to the taker
            // sweep right here.
            let pnl_pct = position_pnl_pct(&pos);
            let use_maker = intent.use_maker
            && reason_is_profit_side(reason)
            && exit_cfg.strategy_exit_maker_first
            // #939 labor-core kernel PnL guard: proceeds at-or-above entry only.
            && pnl_pct >= Decimal::ZERO;
            if intent.use_maker && !use_maker {
                tracing::debug!(
                    token = %pos.token_id,
                    strategy = %pos.strategy,
                    reason = %intent.reason,
                    pnl_pct = %pnl_pct,
                    "maker-first exit advisory not applied (reason class, kernel gate, or underwater)"
                );
            }
            // #915: the intent's own price is candidate material ONLY in the
            // maker path. Taker closes always price off the fresh best bid
            // (the #180 rule — the kernel sells at what a buyer offers, never
            // at a number a strategy quoted); a `Some` price on a taker
            // conversion is advisory-only and silently unused, matching how
            // `use_maker` degrades.
            let exit_price = if use_maker { strategy_exit_price } else { None };
            jobs.push(ExitJob {
                position_id: pos.id.clone(),
                token: pos.token_id.clone(),
                condition_id: pos.condition_id.clone(),
                price,
                reason,
                use_maker,
                // #915: the strategy's own post-only limit rides the job —
                // the submission loop validates it against the live book
                // before using it.
                exit_price,
                internal_key: exit_intent_key("exit-strategy", &pos, &tag),
                strategy: pos.strategy.clone(),
                asset: pos.asset.clone(),
                direction: pos.direction.as_str().to_string(),
                // E28 (§9.2): the strategy-signal exit spends from the
                // position's own account.
                account_id: pos.account_id.clone(),
                close_shares: None,
            });
        }

        jobs
    }

    /// Submit resolved [`ExitJob`]s: the submission half of `run_exit_checks`
    /// (live-sell dedup, reject backoff, sizing, maker/taker pricing, place).
    /// Verbatim from the loop it replaces (pure code motion, #963).
    pub(crate) fn submit_exit_jobs(&mut self, jobs: Vec<ExitJob>, now_ms: i64) {
        for job in jobs {
            let already_live = self
                .ome
                .live_for(&job.token, Side::Sell)
                .into_iter()
                .any(|o| o.status.is_live() && o.account_id == job.account_id);
            if already_live {
                continue;
            }
            // The venue already refused this exit a moment ago: let the
            // backoff run instead of re-POSTing every tick (the 380+-rejection
            // storm this guards against). Silent skip — the rejection was
            // already accounted for when it happened.
            if self.placement_blocked(&job.internal_key, now_ms) {
                continue;
            }
            // #464: a ladder tranche sells exactly its floor-to-grid size
            // (never more than the position still holds); `None` sells the
            // whole sellable position — every no-ladder path, unchanged.
            let size = if let Some(tranche) = job.close_shares {
                let Some(whole) = self.positions.sell_shares(&job.position_id) else {
                    continue;
                };
                tranche.min(whole)
            } else {
                let Some(size) = self.positions.sell_shares(&job.position_id) else {
                    continue;
                };
                size
            };
            // #963: a maker-first exit rests as `MakerThenTaker` under the
            // exit's OWN escalation clock (`exit_maker_timeout_ms`, shipped
            // 250 ms) — it used to rest as a pure `Maker` and NEVER escalate,
            // while entries waited at most the 5 s entry default. The exit
            // the operator most wants filled had no deadline at all. A
            // negative timeout keeps the pure-maker posture (the operator's
            // off switch); `0` falls back to the entry default, the pre-#963
            // shape. Stops and every other taker sweep are unchanged.
            let mode = if job.use_maker {
                FillPolicy::MakerThenTaker
            } else {
                FillPolicy::Taker
            };
            // A FOK sell must fill in FULL at or above its limit; priced at
            // the touch it dies on the first thin tick (thin books race the
            // quote). Selling LOWER only widens the marketable range — the
            // venue still fills at the bid or better, so the slip is a floor
            // for where we agree to sell, not a price we pay.
            //
            // #496: a resting (maker) sell priced AT the bid is a crossing
            // post-only order — the venue refuses it every time, so a live TP
            // exit could never rest (the rejection storm #163 only backs off;
            // dry's close-intent exemption masked it). The resting sell goes
            // one tick ABOVE the bid, clamped to stay strictly inside the
            // ask (a price at/above the ask would cross the other side and
            // be refused too). No bid or no book: there is nothing to rest
            // against, so the job's judged price stands and the venue's own
            // refusal (or the dry book aging) reports it.
            //
            // #915: a strategy-quoted maker limit (`exit_price`) is honoured
            // only when it is post-only-safe against the LIVE book — strictly
            // above the best bid (resting, never crossing) and at or below
            // the best ask (never crossing the other side). Anything else
            // (no book, no bid,<=bid,>=ask) falls back to the kernel's own
            // maker pricing: the advisory can choose where to rest among the
            // legal grid points, it cannot widen what the kernel pays for.
            let price = if mode == FillPolicy::Taker {
                let base = marketable_exit_price(job.price, self.config.exit_taker_slip_ticks);
                if matches!(
                    job.reason,
                    ExitReason::ThesisDeathExit | ExitReason::StopLoss | ExitReason::ForceExit
                ) {
                    // Protective stops must not stall on a thin or fast-moving
                    // top-of-book (FAK no-match rejection storm): walk the bid
                    // book to the level covering `size`, apply slip-tick cushion
                    // below that worst level so a 1-tick in-flight drop still
                    // crosses, and when total resting bid depth is thinner than
                    // `size`, sweep all resting bids down to the lowest bid
                    // (minus slip cushion, floored at 0.01) so FAK partially
                    // liquidates immediately instead of rejecting at zero fill.
                    if let Some((_, worst)) = self.marketable_walk(
                        Side::Sell,
                        &job.token,
                        size,
                        Decimal::new(1, 2),
                        now_ms,
                    ) {
                        marketable_exit_price(worst, self.config.exit_taker_slip_ticks).min(base)
                    } else if let Some(lowest_bid) = self.books.get(&job.token).and_then(|b| {
                        b.bids
                            .iter()
                            .filter(|(p, s)| *p > Decimal::ZERO && *s > Decimal::ZERO)
                            .map(|(p, _)| *p)
                            .min()
                    }) {
                        marketable_exit_price(lowest_bid, self.config.exit_taker_slip_ticks)
                            .min(base)
                    } else {
                        base
                    }
                } else {
                    base
                }
            } else {
                match job.exit_price {
                    Some(quoted) => {
                        // #915: live book only. A quote is post-only-safe
                        // when it rests STRICTLY above the best bid (never
                        // crossing) at or under a LIVE best ask (never
                        // crossing the other side) — otherwise the kernel's
                        // own maker pricing takes over. The 0.99 / 0.01
                        // clamp is the same cell the path's other legs use.
                        let safe = self
                            .books
                            .get(&job.token)
                            .map(|b| {
                                b.best_bid()
                                    .zip(b.best_ask().filter(|a| *a > Decimal::ZERO))
                                    .is_some_and(|(bid, ask)| quoted > bid && quoted <= ask)
                            })
                            .unwrap_or(false);
                        let price = if safe {
                            quoted
                        } else {
                            tracing::debug!(
                                token = %job.token,
                                quoted = %quoted,
                                "strategy maker-TP limit not post-only-safe — kernel pricing takes over"
                            );
                            self.maker_exit_price(&job.token, job.price)
                        };
                        price.min(Decimal::new(99, 2)).max(Decimal::new(1, 2))
                    }
                    None => self.maker_exit_price(&job.token, job.price),
                }
            };
            // Protect `thesis_death_exit` against single-tick liquidity air
            // pockets: when the top-of-book bid sits more than `max_bid_wick_pct`
            // below the live mid AND the live mid itself has NOT breached the
            // stop-loss threshold below entry, withhold the dislocated dump on
            // this tick and emit a rate-limited WARN. When the live mid confirms
            // the crash (or bid/ask move down together), the full-taker close
            // proceeds immediately on the same tick.
            let exit_cfg = self.exit_config_for(&job.account_id);
            if job.reason == ExitReason::ThesisDeathExit
                && let Some(book) = self.books.get(&job.token)
            {
                let view = crate::exit_policy::BookView::from_book(book, book.received_ms);
                let threshold = exit_cfg.max_bid_wick_pct;
                if view.mid_price > Decimal::ZERO
                    && job.price > Decimal::ZERO
                    && job.price < view.mid_price
                {
                    let wick_pct =
                        (view.mid_price - job.price) / view.mid_price * Decimal::ONE_HUNDRED;
                    if wick_pct > threshold {
                        let entry_price = self
                            .positions
                            .open_positions()
                            .iter()
                            .find(|p| p.id == job.position_id)
                            .map(|p| p.entry_price)
                            .unwrap_or(Decimal::ZERO);
                        let stop_pct = if self
                            .engine
                            .as_ref()
                            .is_some_and(|e| e.strategy_holds_to_settlement(&job.strategy))
                        {
                            exit_cfg.holder_stop_pct
                        } else {
                            exit_cfg.stop_loss_pct
                        };
                        let mid_confirmed_crash = entry_price > Decimal::ZERO
                            && stop_pct > Decimal::ZERO
                            && view.mid_price < entry_price
                            && ((entry_price - view.mid_price) / entry_price
                                * Decimal::ONE_HUNDRED)
                                >= stop_pct;
                        let repeat_ms = self
                            .config
                            .positions
                            .stop_suppression_repeat_sec
                            .max(1)
                            .saturating_mul(1_000);
                        let should_warn = self
                            .thesis_wick_warned_at
                            .get(&job.position_id)
                            .is_none_or(|last| now_ms.saturating_sub(*last) >= repeat_ms);
                        if should_warn {
                            self.thesis_wick_warned_at
                                .insert(job.position_id.clone(), now_ms);
                            self.thesis_wick_warn_count += 1;
                            tracing::warn!(
                                target: "exit",
                                position_id = %job.position_id,
                                token = %job.token,
                                strategy = %job.strategy,
                                bid = %job.price,
                                mid = %view.mid_price,
                                wick_pct = %wick_pct.round_dp(2),
                                threshold_pct = %threshold,
                                mid_confirmed_crash,
                                "thesis_death_exit dislocated bid detected"
                            );
                        }
                        if !mid_confirmed_crash {
                            continue;
                        }
                    }
                }
            }
            // Smart Synthetic Hedge Exit ("用对冲来止损"): when enabled, first
            // retire any resting 0%-fee profit-side `exit-hedge-maker:` BUY on
            // the partner token (freeing its cash reservation and avoiding
            // double-fills), then compare direct SELL on the held leg's bid
            // book against Taker BUYing the opposite binary leg to lock `$1.00`
            // settlement. If a live Taker `exit-hedge:` BUY is already in
            // flight for this position's partner token, wait for it instead of
            // double-selling.
            if exit_cfg.hedge_exit_enabled {
                if self
                    .positions
                    .open_positions()
                    .iter()
                    .find(|p| p.id == job.position_id && p.account_id == job.account_id)
                    .is_some_and(|p| self.is_already_paired_hedge_exit_position(p))
                {
                    tracing::debug!(
                        target: "exit",
                        position_id = %job.position_id,
                        token = %job.token,
                        reason = ?job.reason,
                        "submit_exit_jobs skipped direct SELL: position is already hedge-paired awaiting auto-merge"
                    );
                    continue;
                }
                if self.has_live_hedge_exit_buy(&job) {
                    continue;
                }
                if self.cancel_resting_hedge_exit_makers_for_job(&job, now_ms) {
                    continue;
                }
                if let Some(hedge_order) = self.try_build_hedge_exit_order(&job, size, now_ms) {
                    if let Err(e) = self.place(hedge_order, 0, now_ms) {
                        self.emit_error(e);
                    } else {
                        continue;
                    }
                } else if let Some(escape_order) =
                    self.try_build_hedge_maker_escape_order(&job, size, now_ms)
                {
                    if let Err(e) = self.place(escape_order, -1, now_ms) {
                        self.emit_error(e);
                    } else {
                        continue;
                    }
                }
            } else {
                // Even if toggled off mid-position, cancel any leftover
                // resting `exit-hedge-maker:` order before executing a direct
                // SELL so no orphaned opposite-leg buy fills afterwards.
                let _ = self.cancel_resting_hedge_exit_makers_for_job(&job, now_ms);
            }
            let exit_maker_timeout_ms = exit_cfg.exit_maker_timeout_ms;
            let order = OrderRequest {
                token_id: job.token.clone(),
                condition_id: job.condition_id,
                side: Side::Sell,
                mode,
                price,
                size,
                internal_key: job.internal_key,
                strategy: job.strategy,
                asset: job.asset,
                direction: job.direction,
                round_slot: 0,
                // E28 (§9.2): the closing SELL spends from the position's own
                // account (carried on the job from the position).
                account_id: job.account_id,
            };
            // Record the intended exit reason so a full sell fill closes with it
            // (bounded and cleaned up by the close: issue #190).
            self.note_exit_reason(&job.token, job.reason);
            // #963: the exit's own maker→taker clock rides here — a taker
            // job ignores it (nothing to escalate), a maker job arms its
            // escalation at `exit_maker_timeout_ms` instead of resting
            // forever.
            if let Err(e) = self.place(order, exit_maker_timeout_ms, now_ms) {
                self.emit_error(e);
            }
        }
    }

    /// True when a non-hedge, non-`pair_` open position under an account with
    /// `hedge_exit_enabled == true` already has an open opposite-direction leg
    /// on the same `(account_id, condition_id)` awaiting `auto_merge_hedge_exit_pairs`.
    /// Prevents a subsequent exit tick from falling through to a direct Taker SELL
    /// and tearing apart the locked `$1.00` complete set.
    fn is_already_paired_hedge_exit_position(&self, pos: &OpenPosition) -> bool {
        if pos.condition_id.is_empty()
            || crate::position::is_hedge_strategy(&pos.strategy)
            || pos.strategy.starts_with("pair_")
        {
            return false;
        }
        if !self.exit_config_for(&pos.account_id).hedge_exit_enabled {
            return false;
        }
        let partner_token = self.resolve_partner_token_for_position(pos);
        self.positions.open_positions().iter().any(|other| {
            other.id != pos.id
                && other.account_id == pos.account_id
                && other.condition_id == pos.condition_id
                && other.shares > Decimal::ZERO
                && (other.direction != pos.direction
                    || partner_token
                        .as_deref()
                        .is_some_and(|tok| other.token_id == tok))
        })
    }

    /// Resolve the opposite binary token ID for an open position (preferring
    /// `pos.partner_token_id`, falling back to the engine's live market pair).
    fn resolve_partner_token_for_position(&self, pos: &OpenPosition) -> Option<String> {
        if !pos.partner_token_id.is_empty() && pos.partner_token_id != pos.token_id {
            return Some(pos.partner_token_id.clone());
        }
        self.engine
            .as_ref()
            .and_then(|e| e.market_for_token(&pos.token_id))
            .and_then(|m| {
                let opp = if m.up_token_id == pos.token_id {
                    &m.down_token_id
                } else if m.down_token_id == pos.token_id {
                    &m.up_token_id
                } else {
                    return None;
                };
                (!opp.is_empty() && *opp != pos.token_id).then(|| opp.clone())
            })
    }

    /// True when an active Taker `exit-hedge:` BUY order is already in flight
    /// on this position's opposite binary leg for the same account. Resting
    /// passive `exit-hedge-maker:` orders do NOT block escalation.
    fn has_live_hedge_exit_buy(&self, job: &ExitJob) -> bool {
        let Some(pos) = self
            .positions
            .open_positions()
            .iter()
            .find(|p| p.id == job.position_id)
        else {
            return false;
        };
        let Some(partner_token) = self.resolve_partner_token_for_position(pos) else {
            return false;
        };
        self.ome
            .live_for(&partner_token, Side::Buy)
            .into_iter()
            .any(|o| {
                o.status.is_live()
                    && !o.cancel_requested
                    && o.account_id == job.account_id
                    && (o.internal_key.starts_with("exit-hedge:")
                        || o.internal_key.starts_with("exit-hedge-escape:"))
            })
    }

    /// Cancel any resting `exit-hedge-maker:` BUY orders on `partner_token` for
    /// `job.account_id`. Returns `true` if any cancelled order is still awaiting
    /// venue cancel confirmation (`!is_terminal()`, live mode), signaling the
    /// caller to defer the replacement Taker order to the next tick so we never
    /// double-fill.
    fn cancel_resting_hedge_exit_makers_for_job(&mut self, job: &ExitJob, now_ms: i64) -> bool {
        let Some(pos) = self
            .positions
            .open_positions()
            .iter()
            .find(|p| p.id == job.position_id)
            .cloned()
        else {
            return false;
        };
        let Some(partner_token) = self.resolve_partner_token_for_position(&pos) else {
            return false;
        };
        let maker_ids: Vec<String> = self
            .ome
            .live_for(&partner_token, Side::Buy)
            .into_iter()
            .filter(|o| {
                o.status.is_live()
                    && o.account_id == job.account_id
                    && o.internal_key.starts_with("exit-hedge-maker:")
            })
            .map(|o| o.order_id.clone())
            .collect();
        let mut waiting_ack = false;
        for id in maker_ids {
            let already_cancelling = self.ome.get(&id).is_some_and(|o| o.cancel_requested);
            if !already_cancelling && let Err(e) = self.cancel(&id, now_ms) {
                tracing::debug!(
                    target: "exit",
                    order = %id,
                    error = %e.message,
                    "failed to cancel resting exit-hedge-maker before escalation"
                );
            }
            if self.ome.get(&id).is_some_and(|o| !o.status.is_terminal()) {
                waiting_ack = true;
            }
        }
        waiting_ack
    }

    /// Build a synthetic hedge-exit BUY order on the opposite binary leg when
    /// `hedge_exit_enabled` is on and buying the opposite leg locks at least as
    /// much net value as direct selling (or held-leg bids are hollow), with
    /// sufficient free cash in the position's account.
    pub(crate) fn try_build_hedge_exit_order(
        &self,
        job: &ExitJob,
        size: Decimal,
        now_ms: i64,
    ) -> Option<OrderRequest> {
        if size <= Decimal::ZERO {
            return None;
        }
        let pos = self
            .positions
            .open_positions()
            .iter()
            .find(|p| p.id == job.position_id && p.account_id == job.account_id)?
            .clone();
        if pos.condition_id.is_empty()
            || crate::position::is_hedge_strategy(&pos.strategy)
            || pos.strategy.starts_with("pair_")
        {
            return None;
        }
        let partner_token = self.resolve_partner_token_for_position(&pos)?;
        // Never double-hedge a position that already has a paired counterpart
        // leg open on the same (account_id, condition_id).
        let already_paired = self.positions.open_positions().iter().any(|other| {
            other.account_id == pos.account_id
                && other.condition_id == pos.condition_id
                && other.shares > Decimal::ZERO
                && (other.token_id == partner_token || other.direction != pos.direction)
        });
        if already_paired {
            return None;
        }
        // Skip if a live non-cancelling BUY already exists on the opposite leg.
        if self
            .ome
            .live_for(&partner_token, Side::Buy)
            .into_iter()
            .any(|o| o.status.is_live() && !o.cancel_requested && o.account_id == job.account_id)
        {
            return None;
        }
        let hedge_key = format!(
            "exit-hedge:{}:{}:{:?}",
            job.account_id.as_str(),
            job.token,
            job.reason
        );
        if self.placement_blocked(&hedge_key, now_ms) {
            return None;
        }
        let exit_cfg = self.exit_config_for(&job.account_id);
        let opp_book = self.books.get(&partner_token)?;
        if exit_cfg.max_book_age_sec > 0
            && opp_book.received_ms > 0
            && now_ms.saturating_sub(opp_book.received_ms) > exit_cfg.max_book_age_sec * 1_000
        {
            return None;
        }
        let (opp_vwap, opp_worst_ask) =
            opp_book.walk_marketable(Side::Buy, Decimal::new(99, 2), size)?;
        if opp_worst_ask <= Decimal::ZERO || opp_worst_ask >= Decimal::ONE {
            return None;
        }
        let opp_best_ask = opp_book.best_ask().unwrap_or(opp_vwap);
        let opp_impact = (opp_vwap - opp_best_ask).max(Decimal::ZERO);
        if opp_impact > crate::exit_policy::DEFAULT_HEDGE_EXIT_MAX_OPP_IMPACT {
            tracing::debug!(
                target: "exit",
                position_id = %job.position_id,
                partner_token = %partner_token,
                opp_best_ask = %opp_best_ask,
                opp_vwap = %opp_vwap.round_dp(4),
                opp_impact = %opp_impact.round_dp(4),
                cap = %crate::exit_policy::DEFAULT_HEDGE_EXIT_MAX_OPP_IMPACT,
                "hedge-exit taker rejected: opposite-leg sweep impact exceeds cap"
            );
            return None;
        }
        let fees = crate::exit_policy::fee_schedule();
        let hedge_fee = fees.fee_per_share(opp_vwap);
        let hedge_net = Decimal::ONE - opp_vwap - hedge_fee;
        if hedge_net <= Decimal::ZERO {
            return None;
        }
        // Compare against actual L2 direct-sell net proceeds on the held leg.
        // If held-leg bid depth cannot even cover `size` (`None`), the bid book
        // is hollow (flash-dump scenario) and synthetic hedge wins immediately.
        let sell_net = self
            .books
            .get(&job.token)
            .and_then(|b| b.sell_sweep_vwap(size))
            .map(|(sell_vwap, _)| sell_vwap - fees.fee_per_share(sell_vwap));
        let combined_cost = pos.entry_price + opp_vwap + hedge_fee;
        if combined_cost > crate::exit_policy::DEFAULT_HEDGE_EXIT_MAX_COMBINED_COST
            && (sell_net.is_none() || opp_vwap >= Decimal::new(90, 2))
        {
            tracing::debug!(
                target: "exit",
                position_id = %job.position_id,
                partner_token = %partner_token,
                entry_price = %pos.entry_price,
                opp_vwap = %opp_vwap.round_dp(4),
                combined_cost = %combined_cost.round_dp(4),
                cap = %crate::exit_policy::DEFAULT_HEDGE_EXIT_MAX_COMBINED_COST,
                "hedge-exit taker rejected: combined cost exceeds cap"
            );
            return None;
        }
        let prefer_hedge_on_tie = matches!(
            job.reason,
            ExitReason::StopLoss
                | ExitReason::ThesisDeathExit
                | ExitReason::ForceExit
                | ExitReason::TrailingStop
                | ExitReason::BreakevenLock
                | ExitReason::RatchetFloor
        );
        if let Some(direct_sell_net) = sell_net {
            // Protective stop and pullback profit-lock exits route to
            // opposite-leg BUY on a tie (>=) for immediate fill certainty and
            // instant pair auto-merge during live bid-pulling. Passive
            // TakeProfit still requires strictly better net proceeds (>).
            let hedge_wins = if prefer_hedge_on_tie {
                hedge_net >= direct_sell_net
            } else {
                hedge_net > direct_sell_net
            };
            if !hedge_wins {
                return None;
            }
        }
        let slip_ticks = self.config.exit_taker_slip_ticks.max(1);
        let opp_limit = (opp_worst_ask + Decimal::new(slip_ticks, 2)).min(Decimal::new(99, 2));
        let required_cash = (opp_limit + fees.fee_per_share(opp_limit)) * size;
        let available_cash = self.accounts.ledger_of(&job.account_id).ok()?.available();
        if available_cash < required_cash {
            tracing::debug!(
                target: "exit",
                position_id = %job.position_id,
                partner_token = %partner_token,
                available_cash = %available_cash,
                required_cash = %required_cash,
                "hedge-exit skipped (insufficient free cash); falling back to direct SELL"
            );
            return None;
        }
        let opp_direction = if job.direction.eq_ignore_ascii_case("up") {
            "down".to_string()
        } else {
            "up".to_string()
        };
        tracing::info!(
            target: "exit",
            position_id = %job.position_id,
            token = %job.token,
            partner_token = %partner_token,
            reason = ?job.reason,
            size = %size,
            opp_vwap = %opp_vwap.round_dp(4),
            opp_limit = %opp_limit,
            hedge_net = %hedge_net.round_dp(4),
            direct_sell_net = ?sell_net.map(|v| v.round_dp(4)),
            "smart hedge-exit routed: BUY opposite leg instead of direct SELL"
        );
        Some(OrderRequest {
            token_id: partner_token,
            condition_id: job.condition_id.clone(),
            side: Side::Buy,
            mode: FillPolicy::Taker,
            price: opp_limit,
            size,
            internal_key: hedge_key,
            strategy: job.strategy.clone(),
            asset: job.asset.clone(),
            direction: opp_direction,
            round_slot: pos.round_slot,
            account_id: job.account_id.clone(),
        })
    }

    /// Maker escape hatch for protective exits (`StopLoss | ThesisDeathExit | ForceExit`)
    /// when the held leg's bid book is hollow (`sell_sweep_vwap(size).is_none()`) and
    /// Taker hedge-exit was rejected (e.g., opposite-leg sweep impact or combined cost
    /// exceeded hard caps). Posts a 0%-fee post-only `FillPolicy::Maker` opposite-leg
    /// BUY capped strictly inside `DEFAULT_HEDGE_EXIT_MAX_COMBINED_COST` and below
    /// `opp_best_ask` so the opposite leg can absorb bounces without blowing up cost.
    pub(crate) fn try_build_hedge_maker_escape_order(
        &self,
        job: &ExitJob,
        size: Decimal,
        now_ms: i64,
    ) -> Option<OrderRequest> {
        if size <= Decimal::ZERO
            || !matches!(
                job.reason,
                ExitReason::StopLoss | ExitReason::ThesisDeathExit | ExitReason::ForceExit
            )
        {
            return None;
        }
        let held_bid_hollow = self
            .books
            .get(&job.token)
            .and_then(|b| b.sell_sweep_vwap(size))
            .is_none();
        if !held_bid_hollow {
            return None;
        }
        let pos = self
            .positions
            .open_positions()
            .iter()
            .find(|p| p.id == job.position_id && p.account_id == job.account_id)?
            .clone();
        if pos.condition_id.is_empty()
            || crate::position::is_hedge_strategy(&pos.strategy)
            || pos.strategy.starts_with("pair_")
        {
            return None;
        }
        let partner_token = self.resolve_partner_token_for_position(&pos)?;
        let already_paired = self.positions.open_positions().iter().any(|other| {
            other.account_id == pos.account_id
                && other.condition_id == pos.condition_id
                && other.shares > Decimal::ZERO
                && (other.token_id == partner_token || other.direction != pos.direction)
        });
        if already_paired {
            return None;
        }
        if self
            .ome
            .live_for(&partner_token, Side::Buy)
            .into_iter()
            .any(|o| o.status.is_live() && !o.cancel_requested && o.account_id == job.account_id)
        {
            return None;
        }
        let escape_key = format!(
            "exit-hedge-escape:{}:{}:{:?}",
            job.account_id.as_str(),
            job.token,
            job.reason
        );
        if self.placement_blocked(&escape_key, now_ms) {
            return None;
        }
        let exit_cfg = self.exit_config_for(&job.account_id);
        let opp_book = self.books.get(&partner_token)?;
        if exit_cfg.max_book_age_sec > 0
            && opp_book.received_ms > 0
            && now_ms.saturating_sub(opp_book.received_ms) > exit_cfg.max_book_age_sec * 1_000
        {
            return None;
        }
        let one_cent = Decimal::new(1, 2);
        let opp_best_ask = opp_book.best_ask().filter(|px| *px > one_cent)?;
        let cost_cap_px =
            (crate::exit_policy::DEFAULT_HEDGE_EXIT_MAX_COMBINED_COST - pos.entry_price - one_cent)
                .min(Decimal::new(95, 2));
        let target_px = (opp_best_ask - one_cent).min(cost_cap_px).round_dp(2);
        if target_px < Decimal::new(3, 2) || target_px >= opp_best_ask {
            return None;
        }
        let required_cash = target_px * size;
        let available_cash = self.accounts.ledger_of(&job.account_id).ok()?.available();
        if available_cash < required_cash {
            return None;
        }
        let opp_direction = if job.direction.eq_ignore_ascii_case("up") {
            "down".to_string()
        } else {
            "up".to_string()
        };
        tracing::info!(
            target: "exit",
            position_id = %job.position_id,
            token = %job.token,
            partner_token = %partner_token,
            reason = ?job.reason,
            size = %size,
            target_px = %target_px,
            opp_best_ask = %opp_best_ask,
            "hedge-exit Maker escape hatch placed on opposite leg (0% fee, hollow held bid)"
        );
        Some(OrderRequest {
            token_id: partner_token,
            condition_id: job.condition_id.clone(),
            side: Side::Buy,
            mode: FillPolicy::Maker,
            price: target_px,
            size,
            internal_key: escape_key,
            strategy: job.strategy.clone(),
            asset: job.asset.clone(),
            direction: opp_direction,
            round_slot: pos.round_slot,
            account_id: job.account_id.clone(),
        })
    }

    /// True when at least 3 sibling crypto assets (excluding `pos.asset`) in
    /// the same round are decisively decided AGAINST `pos.direction`, judged by
    /// either sibling opposite-leg `best_bid >= opp_bid_thresh` OR sibling spot
    /// displacement against `pos.direction` by `>= spot_bps` vs round open.
    pub(crate) fn is_counter_consensus_against(
        &self,
        pos: &OpenPosition,
        now_ms: i64,
        opp_bid_thresh: Decimal,
        spot_bps: f64,
    ) -> bool {
        let held_asset = pos.asset.trim().to_ascii_uppercase();
        if held_asset.is_empty() {
            return false;
        }
        let held_is_up = pos.direction == SignalDirection::Up;
        let dur_sec = self.position_eff_round_sec(pos.account_id.as_str(), pos);
        let eff_dur = if dur_sec > 0 { dur_sec } else { 300 };

        let mut sibling_decided: HashMap<String, bool> = HashMap::new();

        for (asset, against_bps) in self.spot_panic_guard.sibling_spot_against_bps(
            &held_asset,
            held_is_up,
            pos.round_slot,
            eff_dur,
            now_ms,
        ) {
            let entry = sibling_decided.entry(asset).or_insert(false);
            if against_bps >= spot_bps {
                *entry = true;
            }
        }

        if let Some(engine) = self.engine.as_ref() {
            let max_book_age_ms = self
                .exit_config_for(&pos.account_id)
                .max_book_age_sec
                .saturating_mul(1_000);
            for m in engine.scanner().markets() {
                let m_asset = m.asset.trim().to_ascii_uppercase();
                if m_asset.is_empty() || m_asset == held_asset {
                    continue;
                }
                let m_dur = if m.round_duration_sec > 0 {
                    m.round_duration_sec
                } else {
                    eff_dur
                };
                if m_dur != eff_dur {
                    continue;
                }
                if pos.round_slot > 0 && m.round_slot > 0 && m.round_slot != pos.round_slot {
                    continue;
                }
                let opp_tok = if held_is_up {
                    &m.down_token_id
                } else {
                    &m.up_token_id
                };
                if let Some(book) = self.books.get(opp_tok) {
                    let fresh = max_book_age_ms <= 0
                        || book.received_ms <= 0
                        || now_ms.saturating_sub(book.received_ms) <= max_book_age_ms;
                    if fresh && let Some(bid) = book.best_bid() {
                        let entry = sibling_decided.entry(m_asset).or_insert(false);
                        if bid >= opp_bid_thresh {
                            *entry = true;
                        }
                    }
                }
            }
        }

        let tracked = sibling_decided.len();
        let decided_against = sibling_decided.values().filter(|&&d| d).count();
        tracked >= 3 && decided_against >= 3
    }

    /// Phase 2 Profit-Hedge Maker Escape Hatch ("盈利单预挂 0% 手续费对手腿 Maker 保险单"):
    ///
    /// When `hedge_exit_enabled` is on for an account:
    /// 1. Cleans up any resting `exit-hedge-maker:` BUY whose held position is
    ///    gone, already paired, no longer profitable, currently exiting, or
    ///    whose account disabled `hedge_exit_enabled` — immediately releasing
    ///    reserved cash.
    /// 2. For every profitable directional position (`held_mark > entry_price`
    ///    and unrealized PnL >= +1%), maintains a post-only `FillPolicy::Maker`
    ///    BUY on `partner_token_id` priced to lock target take-profit (or
    ///    trailing profit) at 0% Maker fee (`entry + opp_price <= 0.99`,
    ///    strictly `< opp_best_ask`). Reprices only when target moves by >= 2
    ///    cents (debounced >= 2s) or position size changes.
    pub(crate) fn sync_hedge_exit_makers(&mut self, now_ms: i64) {
        const REPRICE_DEBOUNCE_MS: i64 = 2_000;
        let min_reprice_delta = Decimal::new(2, 2);
        let one_cent = Decimal::new(1, 2);
        let max_px = Decimal::new(99, 2);

        // Pass 1: cancel stale, disabled, paired, or no-longer-profitable
        // `exit-hedge-maker:` orders so reserved cash is freed immediately.
        let open_snapshot: Vec<OpenPosition> = self.positions.open_positions().to_vec();
        let stale_makers: Vec<(String, Option<String>)> = self
            .ome
            .live_orders()
            .into_iter()
            .filter(|o| {
                o.status.is_live()
                    && !o.cancel_requested
                    && o.side == Side::Buy
                    && (o.internal_key.starts_with("exit-hedge-maker:")
                        || o.internal_key.starts_with("exit-hedge-escape:"))
            })
            .filter_map(|o| {
                let is_escape = o.internal_key.starts_with("exit-hedge-escape:");
                let exit_cfg = self.exit_config_for(&o.account_id);
                if !exit_cfg.hedge_exit_enabled {
                    return Some((o.order_id.clone(), None));
                }
                let held = open_snapshot.iter().find(|p| {
                    p.account_id == o.account_id
                        && p.condition_id == o.condition_id
                        && p.shares > Decimal::ZERO
                        && self.resolve_partner_token_for_position(p).as_deref()
                            == Some(o.token_id.as_str())
                });
                let Some(pos) = held else {
                    return Some((o.order_id.clone(), None));
                };
                if pos.expires_at_ms > 0 && pos.expires_at_ms <= now_ms {
                    return Some((o.order_id.clone(), Some(pos.id.clone())));
                }
                let already_paired = open_snapshot.iter().any(|other| {
                    other.account_id == pos.account_id
                        && other.condition_id == pos.condition_id
                        && other.shares > Decimal::ZERO
                        && (other.token_id == o.token_id || other.direction != pos.direction)
                });
                if already_paired {
                    return Some((o.order_id.clone(), Some(pos.id.clone())));
                }
                let exiting = self
                    .ome
                    .live_for(&pos.token_id, Side::Sell)
                    .into_iter()
                    .any(|s| s.status.is_live() && s.account_id == pos.account_id)
                    || self
                        .ome
                        .live_for(&o.token_id, Side::Buy)
                        .into_iter()
                        .any(|b| {
                            b.status.is_live()
                                && !b.cancel_requested
                                && b.account_id == pos.account_id
                                && b.internal_key.starts_with("exit-hedge:")
                        });
                if exiting {
                    return Some((o.order_id.clone(), Some(pos.id.clone())));
                }
                if !is_escape {
                    let held_mark = self
                        .books
                        .get(&pos.token_id)
                        .and_then(|b| b.best_bid())
                        .filter(|px| *px > Decimal::ZERO)
                        .unwrap_or_else(|| pos.mark_or_zero());
                    if pos.entry_price <= Decimal::ZERO || held_mark <= pos.entry_price {
                        return Some((o.order_id.clone(), Some(pos.id.clone())));
                    }
                }
                None
            })
            .collect();
        for (id, pos_id) in stale_makers {
            if let Err(e) = self.cancel(&id, now_ms) {
                tracing::debug!(
                    target: "exit",
                    order = %id,
                    error = %e.message,
                    "failed to cancel stale exit-hedge-maker order"
                );
            } else if let Some(pid) = pos_id {
                self.hedge_exit_maker_cooldown_ms.insert(pid, now_ms);
            }
        }

        // Pass 2: maintain a resting 0%-fee Maker BUY on the opposite leg for
        // every profitable directional position whose account has
        // `hedge_exit_enabled == true`.
        for pos in open_snapshot {
            let exit_cfg = self.exit_config_for(&pos.account_id);
            if !exit_cfg.hedge_exit_enabled {
                continue;
            }
            if self
                .hedge_exit_maker_cooldown_ms
                .get(&pos.id)
                .is_some_and(|&last| now_ms.saturating_sub(last) < REPRICE_DEBOUNCE_MS)
            {
                continue;
            }
            let holds_to_settlement = self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_holds_to_settlement(&pos.strategy));
            if pos.shares <= Decimal::ZERO
                || pos.entry_price <= Decimal::ZERO
                || pos.condition_id.is_empty()
                || (pos.expires_at_ms > 0 && pos.expires_at_ms <= now_ms)
                || crate::position::is_hedge_strategy(&pos.strategy)
                || pos.strategy.starts_with("pair_")
                || (holds_to_settlement && pos.entry_price >= Decimal::new(80, 2))
            {
                continue;
            }
            let Some(partner_token) = self.resolve_partner_token_for_position(&pos) else {
                continue;
            };
            let already_paired = self.positions.open_positions().iter().any(|other| {
                other.account_id == pos.account_id
                    && other.condition_id == pos.condition_id
                    && other.shares > Decimal::ZERO
                    && (other.token_id == partner_token || other.direction != pos.direction)
            });
            if already_paired {
                continue;
            }
            let has_active_exit = self
                .ome
                .live_for(&pos.token_id, Side::Sell)
                .into_iter()
                .any(|o| o.status.is_live() && o.account_id == pos.account_id)
                || self
                    .ome
                    .live_for(&partner_token, Side::Buy)
                    .into_iter()
                    .any(|o| {
                        o.status.is_live()
                            && !o.cancel_requested
                            && o.account_id == pos.account_id
                            && !o.internal_key.starts_with("exit-hedge-maker:")
                    });
            if has_active_exit {
                continue;
            }
            let held_mark = self
                .books
                .get(&pos.token_id)
                .and_then(|b| b.best_bid())
                .filter(|px| *px > Decimal::ZERO)
                .unwrap_or_else(|| pos.mark_or_zero());
            if held_mark <= pos.entry_price {
                continue;
            }
            let pnl_pct = (held_mark - pos.entry_price) / pos.entry_price * Decimal::ONE_HUNDRED;
            if pnl_pct < Decimal::ONE {
                continue;
            }
            let Some(opp_book) = self.books.get(&partner_token) else {
                continue;
            };
            if exit_cfg.max_book_age_sec > 0
                && opp_book.received_ms > 0
                && now_ms.saturating_sub(opp_book.received_ms) > exit_cfg.max_book_age_sec * 1_000
            {
                continue;
            }
            let Some(opp_best_ask) = opp_book.best_ask().filter(|px| *px > one_cent) else {
                continue;
            };
            // Target held-leg take-profit price: prefer strategy's explicit
            // `target_exit_price`; for hold-to-settlement strategies let rising
            // winners ride toward 0.90 (preserving +100%..+260% right-tail
            // convexity on cheap options) instead of hard-capping at +100%.
            let effective_exit_cfg = if holds_to_settlement {
                exit_cfg.holder_view()
            } else {
                exit_cfg.clone()
            };
            let explicit_target = pos
                .target_exit_price
                .filter(|t| *t > pos.entry_price && *t < Decimal::ONE);
            let tp_held = if let Some(t) = explicit_target {
                t
            } else if holds_to_settlement {
                Decimal::new(90, 2)
                    .max(pos.entry_price + one_cent)
                    .min(max_px)
            } else if exit_cfg.take_profit_pct > Decimal::ZERO {
                (pos.entry_price * (Decimal::ONE + exit_cfg.take_profit_pct / Decimal::ONE_HUNDRED))
                    .min(max_px)
            } else if exit_cfg.ceiling_tp_price > pos.entry_price
                && exit_cfg.ceiling_tp_price < Decimal::ONE
            {
                exit_cfg.ceiling_tp_price
            } else {
                (pos.entry_price * Decimal::new(125, 2)).min(max_px)
            };
            let base_tp_opp = (Decimal::ONE - tp_held).round_dp(2);
            // Guarantee strictly positive NET locked profit after any Taker entry
            // fee (`entry + opp + entry_fee <= 0.99`), strictly passive post-only
            // resting (`opp < opp_best_ask`), and skip `$0.01-$0.02` opposite-leg
            // penny floors where holding to `$1.00` expiry avoids nuisance drag.
            let min_maker_opp_px = Decimal::new(3, 2);
            let fees = crate::exit_policy::fee_schedule();
            let entry_fee_per_share = if pos.was_maker_entry {
                Decimal::ZERO
            } else if pos.flows.opened_shares > Decimal::ZERO
                && pos.flows.entry_fee_usd > Decimal::ZERO
            {
                pos.flows.entry_fee_usd / pos.flows.opened_shares
            } else {
                fees.fee_per_share(pos.entry_price)
            };
            let max_profit_opp =
                (Decimal::ONE - pos.entry_price - entry_fee_per_share - one_cent).round_dp(2);
            let post_only_cap = opp_best_ask - one_cent;
            // Calibrated two-stage 0%-fee profit-hedge Maker approach:
            // - Uninterrupted runners below `+75%` keep resting passively at
            //   `base_tp_opp` so normal low-profit breathing does not cap upside.
            // - Stage 1 (pullback lock): once peak gain reaches `+35%` and live
            //   gain pulls back by `>= 10pp` from peak, step immediately to
            //   `opp_best_ask - 0.01` (capped by `max_profit_opp`) to bank 0%-fee
            //   net profit before a reversal runs into stop-loss.
            // - Stage 2 (direct lock): once unrealized gain reaches `+75%` or
            //   held mark surges near `$1.00` (`>= 0.85`), step immediately while
            //   momentum is still pushing the opposite leg into our passive bid.
            let (direct_arm_pct, pullback_arm_pct, pullback_drop_pct) =
                crate::exit_policy::profit_hedge_maker_thresholds(&pos.strategy);
            let peak_pnl_pct = pos.state.high_pnl_pct.max(pnl_pct);
            let pullback_maker_armed = effective_exit_cfg.trailing_enabled
                && peak_pnl_pct >= pullback_arm_pct
                && (peak_pnl_pct - pnl_pct) >= pullback_drop_pct;
            let profit_maker_armed = effective_exit_cfg.trailing_enabled
                && (peak_pnl_pct >= direct_arm_pct || pullback_maker_armed);
            let near_settlement_lock =
                pos.entry_price < Decimal::new(80, 2) && held_mark >= Decimal::new(85, 2);
            let dynamic_opp = if profit_maker_armed || near_settlement_lock {
                base_tp_opp.max(post_only_cap)
            } else {
                base_tp_opp
            };
            let target_px = dynamic_opp.min(max_profit_opp).min(post_only_cap);
            if target_px < min_maker_opp_px
                || target_px >= opp_best_ask
                || pos.entry_price + target_px > max_px
            {
                continue;
            }

            let existing = self
                .ome
                .live_for(&partner_token, Side::Buy)
                .into_iter()
                .find(|o| {
                    o.status.is_live()
                        && o.account_id == pos.account_id
                        && o.internal_key.starts_with("exit-hedge-maker:")
                })
                .map(|o| {
                    (
                        o.order_id.clone(),
                        o.price,
                        o.size,
                        o.submitted_at_ms,
                        o.cancel_requested,
                    )
                });
            if let Some((oid, cur_px, cur_sz, submitted_at, cancelling)) = existing {
                if cancelling {
                    continue;
                }
                // Tolerate < 1 share truncation delta (integer-share venues)
                // so a truncated resting maker never triggers a 15ms cancel loop.
                let size_changed = (cur_sz - pos.shares).abs() >= Decimal::ONE;
                let price_moved = (cur_px - target_px).abs() >= min_reprice_delta;
                if (!size_changed && !price_moved)
                    || now_ms.saturating_sub(submitted_at) < REPRICE_DEBOUNCE_MS
                {
                    continue;
                }
                if self.cancel(&oid, now_ms).is_err() {
                    continue;
                }
                self.hedge_exit_maker_cooldown_ms
                    .insert(pos.id.clone(), now_ms);
                if self.ome.get(&oid).is_some_and(|o| !o.status.is_terminal()) {
                    continue;
                }
            }

            let required_cash = target_px * pos.shares;
            let Ok(available_cash) = self
                .accounts
                .ledger_of(&pos.account_id)
                .map(|l| l.available())
            else {
                continue;
            };
            if available_cash < required_cash {
                continue;
            }
            let opp_direction = if pos.direction == SignalDirection::Up {
                "down".to_string()
            } else {
                "up".to_string()
            };
            let req = OrderRequest {
                token_id: partner_token.clone(),
                condition_id: pos.condition_id.clone(),
                side: Side::Buy,
                mode: FillPolicy::Maker,
                price: target_px,
                size: pos.shares,
                internal_key: format!(
                    "exit-hedge-maker:{}:{}:{}",
                    pos.account_id.as_str(),
                    pos.id,
                    now_ms
                ),
                strategy: pos.strategy.clone(),
                asset: pos.asset.clone(),
                direction: opp_direction,
                round_slot: pos.round_slot,
                account_id: pos.account_id.clone(),
            };
            match self.place(req, -1, now_ms) {
                Ok((oid, status)) => {
                    self.hedge_exit_maker_cooldown_ms
                        .insert(pos.id.clone(), now_ms);
                    tracing::info!(
                        target: "exit",
                        order = %oid,
                        ?status,
                        position_id = %pos.id,
                        partner_token = %partner_token,
                        target_px = %target_px,
                        size = %pos.shares,
                        pnl_pct = %pnl_pct.round_dp(2),
                        "profit-hedge maker escape hatch placed on opposite leg (0% fee)"
                    );
                }
                Err(e) => {
                    tracing::debug!(
                        target: "exit",
                        position_id = %pos.id,
                        partner_token = %partner_token,
                        error = %e.message,
                        "profit-hedge maker escape hatch skipped"
                    );
                }
            }
        }
    }

    /// Automatically merge complete UP+DOWN pairs created by Smart Synthetic
    /// Hedge Exit (`exit-hedge:`) or Profit-Hedge Maker Escape Hatch
    /// (`exit-hedge-maker:`) for ordinary (non-hedge) strategies whenever
    /// `hedge_exit_enabled` is on. Burns complete sets immediately into
    /// `$1.00/pair` collateral (`ExitReason::Merge`), records combined pair
    /// PnL into the strategy breaker, and lets the UI collapse both legs into
    /// a single hedged `PAIR` order instead of two separate settlement rows.
    pub(crate) fn auto_merge_hedge_exit_pairs(&mut self, now_ms: i64) {
        let open_snapshot = self.positions.open_positions();
        if open_snapshot.len() < 2 {
            return;
        }
        let mut seen: HashSet<(AccountId, String)> = HashSet::new();
        let mut candidates: Vec<(AccountId, String, String)> = Vec::new();
        for pos in open_snapshot {
            if pos.shares <= Decimal::ZERO
                || pos.condition_id.is_empty()
                || crate::position::is_hedge_strategy(&pos.strategy)
                || pos.strategy.starts_with("pair_")
            {
                continue;
            }
            if !self.exit_config_for(&pos.account_id).hedge_exit_enabled {
                continue;
            }
            let key = (pos.account_id.clone(), pos.condition_id.clone());
            if seen.contains(&key) {
                continue;
            }
            let has_opposite = open_snapshot.iter().any(|other| {
                other.id != pos.id
                    && other.account_id == pos.account_id
                    && other.condition_id == pos.condition_id
                    && other.direction != pos.direction
                    && other.shares > Decimal::ZERO
            });
            if has_opposite {
                seen.insert(key);
                candidates.push((
                    pos.account_id.clone(),
                    pos.condition_id.clone(),
                    pos.token_id.clone(),
                ));
            }
        }

        for (account_id, condition_id, sample_token_id) in candidates {
            let Some(outcome) =
                self.positions
                    .merge_condition_for_account(&account_id, &condition_id, now_ms)
            else {
                continue;
            };
            if outcome.pairs_merged > Decimal::ZERO {
                let neg_risk = self
                    .engine
                    .as_ref()
                    .and_then(|e| e.neg_risk_of(&sample_token_id))
                    .unwrap_or(false);
                let claim_id = self.settlement.note_merge_burned(
                    &outcome.condition_id,
                    outcome.account_id.as_str(),
                    &outcome.venue,
                    neg_risk,
                    outcome.pairs_merged,
                    now_ms,
                );
                tracing::info!(
                    target: "exit",
                    condition = %outcome.condition_id,
                    pairs = %outcome.pairs_merged,
                    claim = %claim_id,
                    "hedge-exit auto-merged complete UP+DOWN pair into $1.00 collateral"
                );
            }
            self.persist_positions();
            let mut merged_pnl_by_strategy: std::collections::BTreeMap<String, Decimal> =
                std::collections::BTreeMap::new();
            for closed in &outcome.closed {
                *merged_pnl_by_strategy
                    .entry(closed.strategy.clone())
                    .or_insert(Decimal::ZERO) += closed.net_pnl_usd;
                self.on_position_closed_with_breaker(closed, now_ms, false);
            }
            for (strategy, net_pair_pnl) in merged_pnl_by_strategy {
                self.record_breaker_outcome(&strategy, &outcome.account_id, net_pair_pnl, now_ms);
            }
        }
    }
}

#[cfg(test)]
mod hedge_exit_tests {
    use super::*;
    use crate::model::{FillPolicy, OrderRole, Side, SignalDirection};
    use crate::position::OpenParams;
    use crate::service::CoreConfig;
    use rust_decimal_macros::dec;

    fn make_dry_core_with_balance(balance: Decimal, hedge_exit_enabled: bool) -> Core {
        let mut cfg = CoreConfig {
            dry_seed_balance: balance,
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        };
        cfg.positions.exit.hedge_exit_enabled = hedge_exit_enabled;
        Core::new(cfg)
    }

    fn seed_open_up_position(core: &mut Core, shares: Decimal) -> String {
        let pos = core.positions.open(
            OpenParams {
                strategy: "trend_follow".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_btc_5m".into(),
                entry_price: dec!(0.50),
                was_maker: true,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        core.positions.apply_entry_fill(
            &pos.id,
            shares,
            dec!(0.50),
            Decimal::ZERO,
            OrderRole::Maker,
        );
        pos.id
    }

    fn make_stop_job(pos_id: &str) -> ExitJob {
        ExitJob {
            position_id: pos_id.into(),
            token: "tok_up".into(),
            condition_id: "cond_btc_5m".into(),
            price: dec!(0.20),
            reason: ExitReason::StopLoss,
            use_maker: false,
            exit_price: None,
            internal_key: "exit:default:tok_up:StopLoss".into(),
            strategy: "trend_follow".into(),
            asset: "BTC".into(),
            direction: "up".into(),
            account_id: crate::model::default_account_id(),
            close_shares: None,
        }
    }

    #[test]
    fn hedge_exit_routes_to_opposite_buy_on_flash_dump_slippage() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Held UP leg bid book collapsed (-80% fill at 0.10 for 20 shares).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        // Opposite DOWN leg ask book offers 0.78 -> synthetic recovery 1 - 0.78 = 0.22 (-56%).
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        let req = core
            .try_build_hedge_exit_order(&job, dec!(20), 10_000)
            .expect("should route to opposite-leg BUY");
        assert_eq!(req.side, Side::Buy);
        assert_eq!(req.token_id, "tok_dn");
        assert_eq!(req.direction, "down");
        assert_eq!(req.mode, FillPolicy::Taker);
        assert!(req.internal_key.starts_with("exit-hedge:"));
        assert_eq!(req.size, dec!(20));
    }

    #[test]
    fn hedge_exit_routes_to_opposite_buy_when_held_bid_book_is_hollow() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Held UP leg has only 5 shares of bid depth (< 20 shares needed).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.20), dec!(5))],
            vec![(dec!(0.25), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.78), dec!(50))],
            vec![(dec!(0.80), dec!(50))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        let req = core
            .try_build_hedge_exit_order(&job, dec!(20), 10_000)
            .expect("hollow held bid book should route to opposite-leg BUY");
        assert_eq!(req.token_id, "tok_dn");
        assert_eq!(req.side, Side::Buy);
    }

    #[test]
    fn hedge_exit_falls_back_to_sell_when_direct_sell_is_better() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Held UP leg has thick bid at 0.25; opposite DOWN ask is expensive at 0.80 (1-0.80 = 0.20 < 0.25).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.25), dec!(100))],
            vec![(dec!(0.26), dec!(100))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.74), dec!(100))],
            vec![(dec!(0.80), dec!(100))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        assert!(
            core.try_build_hedge_exit_order(&job, dec!(20), 10_000)
                .is_none(),
            "direct SELL yields strictly better net proceeds"
        );
    }

    #[test]
    fn hedge_exit_falls_back_to_sell_when_cash_is_insufficient() {
        let mut core = make_dry_core_with_balance(dec!(5), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        assert!(
            core.try_build_hedge_exit_order(&job, dec!(20), 10_000)
                .is_none(),
            "insufficient free cash must fall back cleanly to direct SELL"
        );
    }

    #[test]
    fn hedge_exit_disabled_keeps_normal_sell_path() {
        let mut core = make_dry_core_with_balance(dec!(100), false);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        core.submit_exit_jobs(vec![job], 10_000);
        // Should have placed a SELL on tok_up, never a BUY on tok_dn.
        assert!(
            core.ome.live_for("tok_dn", Side::Buy).is_empty(),
            "must not submit opposite-leg BUY when hedge_exit_enabled is false"
        );
    }

    #[test]
    fn hedge_exit_submits_and_bypasses_kill_switch_and_entry_caps() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        // Engage kill switch: new entries are frozen, but hedge-exit BUY must still pass.
        core.risk.kill("emergency");
        let job = make_stop_job(&pos_id);
        core.submit_exit_jobs(vec![job], 10_000);
        // In dry mode, the taker BUY on tok_dn fills immediately and opens the paired DOWN leg!
        let has_dn_pos = core
            .positions
            .open_positions()
            .iter()
            .any(|p| p.token_id == "tok_dn" && p.shares == dec!(20));
        assert!(
            has_dn_pos,
            "hedge-exit BUY should fill on tok_dn to lock $1.00 complete set even under kill switch"
        );
    }

    #[test]
    fn profit_hedge_maker_places_resting_zero_fee_opposite_buy_and_cleans_up_on_loss() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        core.config.positions.exit.take_profit_pct = dec!(50); // TP held = 0.75 -> opp = 0.25
        let _pos_id = seed_open_up_position(&mut core, dec!(20));
        // Held UP rallied from 0.50 -> 0.65 (+30% in profit); DOWN ask is 0.36.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.65), dec!(50))],
            vec![(dec!(0.66), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.34), dec!(50))],
            vec![(dec!(0.36), dec!(50))],
            10_000,
        );
        core.sync_hedge_exit_makers(10_000);
        let live_makers: Vec<_> = core
            .ome
            .live_for("tok_dn", Side::Buy)
            .into_iter()
            .filter(|o| o.internal_key.starts_with("exit-hedge-maker:"))
            .collect();
        assert_eq!(
            live_makers.len(),
            1,
            "should place 1 resting Maker BUY on tok_dn"
        );
        assert_eq!(live_makers[0].mode, FillPolicy::Maker);
        assert_eq!(live_makers[0].price, dec!(0.25));
        assert_eq!(live_makers[0].size, dec!(20));

        // Now UP drops back underwater to 0.45 -> Maker BUY must be cancelled to free cash.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.45), dec!(50))],
            vec![(dec!(0.46), dec!(50))],
            12_000,
        );
        core.sync_hedge_exit_makers(12_000);
        let live_after = core.ome.live_for("tok_dn", Side::Buy);
        assert!(
            live_after.is_empty(),
            "resting exit-hedge-maker must cancel immediately when position drops out of profit"
        );
    }

    #[test]
    fn profit_hedge_maker_cancels_and_escalates_to_taker_hedge_on_stop_loss() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        core.config.positions.exit.take_profit_pct = dec!(50);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // 1. Position enters profit -> resting exit-hedge-maker placed on tok_dn @ 0.25
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.65), dec!(50))],
            vec![(dec!(0.66), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.34), dec!(50))],
            vec![(dec!(0.36), dec!(50))],
            10_000,
        );
        core.sync_hedge_exit_makers(10_000);
        assert_eq!(core.ome.live_for("tok_dn", Side::Buy).len(), 1);

        // 2. Sudden flash dump! UP bid collapses to 0.10, DOWN ask jumps to 0.78.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            11_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            11_000,
        );
        // Stop-loss fires: must cancel the resting Maker BUY and immediately
        // fill the Taker hedge-exit BUY on tok_dn!
        let job = make_stop_job(&pos_id);
        core.submit_exit_jobs(vec![job], 11_000);
        assert!(
            core.ome.live_for("tok_dn", Side::Buy).is_empty(),
            "resting Maker BUY must be retired and Taker BUY filled"
        );
        let has_dn_pos = core
            .positions
            .open_positions()
            .iter()
            .any(|p| p.token_id == "tok_dn" && p.shares == dec!(20));
        assert!(
            has_dn_pos,
            "Taker hedge-exit BUY must fill immediately after cancelling resting Maker"
        );
    }

    #[test]
    fn hedge_exit_tie_prefers_hedge_for_stop_but_sell_for_take_profit() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Exact price tie: held bid = 0.25, opposite ask = 0.75 (1 - 0.75 = 0.25;
        // symmetric fee at p and 1-p -> identical net proceeds).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.25), dec!(100))],
            vec![(dec!(0.26), dec!(100))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.74), dec!(100))],
            vec![(dec!(0.75), dec!(100))],
            10_000,
        );
        let stop_job = make_stop_job(&pos_id);
        assert!(
            core.try_build_hedge_exit_order(&stop_job, dec!(20), 10_000)
                .is_some(),
            "emergency StopLoss must still prefer opposite-leg BUY on a price tie"
        );
        let mut tp_job = make_stop_job(&pos_id);
        tp_job.reason = ExitReason::TakeProfit;
        assert!(
            core.try_build_hedge_exit_order(&tp_job, dec!(20), 10_000)
                .is_none(),
            "profit-side TakeProfit must require strictly better net proceeds than direct SELL"
        );
    }

    #[test]
    fn profit_hedge_maker_skips_penny_floor_below_three_cents() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        core.config.positions.exit.take_profit_pct = dec!(35);
        // High-probability position entered at 0.85 -> TP held clamps to 0.99 -> tp_opp = 0.01.
        let pos = core.positions.open(
            OpenParams {
                strategy: "trend_follow".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_btc_5m".into(),
                entry_price: dec!(0.85),
                was_maker: true,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        core.positions.apply_entry_fill(
            &pos.id,
            dec!(10),
            dec!(0.85),
            Decimal::ZERO,
            OrderRole::Maker,
        );
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.95), dec!(50))],
            vec![(dec!(0.96), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.04), dec!(50))],
            vec![(dec!(0.05), dec!(50))],
            10_000,
        );
        core.sync_hedge_exit_makers(10_000);
        assert!(
            core.ome.live_for("tok_dn", Side::Buy).is_empty(),
            "must not place $0.01-$0.02 penny opposite-leg Maker BUY on near-certain winners"
        );
    }

    #[test]
    fn locked_hedge_exit_pair_does_not_block_same_asset_entry_cap() {
        let mut cfg = CoreConfig {
            dry_seed_balance: dec!(100),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        };
        cfg.positions.exit.hedge_exit_enabled = true;
        cfg.positions.max_positions = 1;
        cfg.positions.max_positions_per_asset = 1;
        let mut core = Core::new(cfg);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Before hedge-exit fills, BTC asset slot is full.
        assert!(
            core.positions
                .can_open_for_strategy(
                    "default",
                    Some("trend_follow"),
                    Some("BTC"),
                    Some(SignalDirection::Up),
                    10_000,
                )
                .is_err()
        );
        // Flash-dump stop-loss fills the opposite leg (tok_dn, 20 shares).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        core.submit_exit_jobs(vec![make_stop_job(&pos_id)], 10_000);
        // Now both legs (UP 20 + DOWN 20) form a locked risk-free pair: slot is freed!
        assert!(
            core.positions
                .can_open_for_strategy(
                    "default",
                    Some("trend_follow"),
                    Some("BTC"),
                    Some(SignalDirection::Up),
                    10_500,
                )
                .is_ok(),
            "locked hedge-exit complete set must not block max_positions / max_positions_per_asset"
        );
    }

    #[test]
    fn hedge_exit_auto_merges_complete_pair_into_single_merge_outcome() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Flash-dump stop-loss fills opposite DOWN leg (20 shares @ 0.78).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        core.submit_exit_jobs(vec![make_stop_job(&pos_id)], 10_000);
        assert_eq!(core.positions.open_positions().len(), 2);

        // Auto-merge burns both legs immediately into $1.00/pair collateral with ExitReason::Merge.
        core.auto_merge_hedge_exit_pairs(10_500);
        assert!(
            core.positions.open_positions().is_empty(),
            "auto-merge must close both UP and DOWN hedge-exit legs"
        );
        assert_eq!(core.positions.closed_positions().len(), 2);
        assert!(
            core.positions
                .closed_positions()
                .iter()
                .all(|t| t.exit_reason == ExitReason::Merge),
            "both merged legs must carry ExitReason::Merge so UI collapses them into one PAIR row"
        );
    }

    #[test]
    fn profit_hedge_maker_throttles_rapid_flicker_cancel_replace_loop() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        core.config.positions.exit.take_profit_pct = dec!(50);
        let _pos_id = seed_open_up_position(&mut core, dec!(20));
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.34), dec!(50))],
            vec![(dec!(0.36), dec!(50))],
            10_000,
        );
        for i in 0..20 {
            let ts = 10_000 + i * 15;
            let bid = if i % 2 == 0 { dec!(0.52) } else { dec!(0.50) };
            core.book_snapshot(
                "tok_up",
                vec![(bid, dec!(50))],
                vec![(bid + dec!(0.01), dec!(50))],
                ts,
            );
            core.sync_hedge_exit_makers(ts);
        }
        let total_orders = core
            .ome
            .all()
            .into_iter()
            .filter(|o| o.internal_key.starts_with("exit-hedge-maker:"))
            .count();
        assert_eq!(
            total_orders, 1,
            "rapid 15ms flicker must not churn exit-hedge-maker orders inside 2s cooldown"
        );
    }

    #[test]
    fn hedge_exit_tie_prefers_hedge_for_trailing_and_breakeven_locks() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Exact tie on profitable pullback: held bid = 0.60, opposite ask = 0.40
        // (1 - 0.40 = 0.60; symmetric fee at 0.60 and 0.40 -> identical net proceeds).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.60), dec!(100))],
            vec![(dec!(0.61), dec!(100))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.39), dec!(100))],
            vec![(dec!(0.40), dec!(100))],
            10_000,
        );
        for reason in [
            ExitReason::TrailingStop,
            ExitReason::BreakevenLock,
            ExitReason::RatchetFloor,
        ] {
            let mut job = make_stop_job(&pos_id);
            job.reason = reason;
            let req = core
                .try_build_hedge_exit_order(&job, dec!(20), 10_000)
                .unwrap_or_else(|| {
                    panic!("{reason:?} must prefer opposite-leg hedge BUY on a price tie")
                });
            assert_eq!(req.token_id, "tok_dn");
            assert_eq!(req.side, Side::Buy);
        }
    }

    #[test]
    fn profit_hedge_maker_arms_at_75_pct_and_covers_taker_entry_fee() {
        let mut core = make_dry_core_with_balance(dec!(200), true);
        // Factory backstop take_profit_pct = 100% -> for entry 0.35, base_tp_opp = 0.30.
        core.config.positions.exit.take_profit_pct = dec!(100);
        let pos = core.positions.open(
            OpenParams {
                strategy: "obi_pressure_5m_maker".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_btc_5m".into(),
                entry_price: dec!(0.35),
                was_maker: false,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        core.positions.apply_entry_fill(
            &pos.id,
            dec!(20),
            dec!(0.35),
            Decimal::ZERO,
            OrderRole::Taker,
        );

        // 1. Modest gain below +75% (+57.1%: 0.35 -> 0.55, opp_ask = 0.46):
        //    stays patiently at base_tp_opp (0.30) without capping normal breathing.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.55), dec!(100))],
            vec![(dec!(0.56), dec!(100))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.44), dec!(100))],
            vec![(dec!(0.46), dec!(100))],
            10_000,
        );
        core.sync_hedge_exit_makers(10_000);
        let m1 = core.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].price, dec!(0.30));

        // 2. Once gain hits >= +75% (+77.1%: 0.35 -> 0.62, opp_ask = 0.39),
        //    immediately steps 0%-fee Maker BUY to opp_ask - 0.01 = 0.38 while
        //    momentum pushes into the passive bid (no dead pullback wait).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.62), dec!(100))],
            vec![(dec!(0.63), dec!(100))],
            13_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.37), dec!(100))],
            vec![(dec!(0.39), dec!(100))],
            13_000,
        );
        core.sync_hedge_exit_makers(13_000);
        let m_armed = core.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m_armed.len(), 1);
        assert_eq!(m_armed[0].price, dec!(0.38));

        // 3. Entry-fee guard: when a Taker entry at 0.24 (fee ~0.013/share)
        //    rallies >= +75% (+79.2% at 0.43) and then pulls back to 0.25 (opp_ask = 0.76),
        //    max_profit_opp must subtract entry_fee_per_share so the resting
        //    Maker BUY caps at 0.74 (not 0.75) and never fills at a net loss.
        let mut core_fee = make_dry_core_with_balance(dec!(200), true);
        core_fee.config.positions.exit.take_profit_pct = dec!(100);
        let pos_fee = core_fee.positions.open(
            OpenParams {
                strategy: "obi_pressure_5m_maker".into(),
                asset: "ETH".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_eth_fee".into(),
                entry_price: dec!(0.24),
                was_maker: false,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        let entry_fee_usd = crate::exit_policy::fee_schedule().fee_per_share(dec!(0.24)) * dec!(20);
        core_fee.positions.apply_entry_fill(
            &pos_fee.id,
            dec!(20),
            dec!(0.24),
            entry_fee_usd,
            OrderRole::Taker,
        );
        core_fee.book_snapshot(
            "tok_up",
            vec![(dec!(0.43), dec!(100))],
            vec![(dec!(0.44), dec!(100))],
            5_000,
        );
        let books = &core_fee.books;
        let peak_books = |tok: &str| {
            books
                .get(tok)
                .map(|b| crate::exit_policy::BookView::from_book(b, b.received_ms))
        };
        core_fee.positions.valuate(&peak_books, 5_000);
        core_fee.book_snapshot(
            "tok_up",
            vec![(dec!(0.25), dec!(100))],
            vec![(dec!(0.26), dec!(100))],
            10_000,
        );
        core_fee.book_snapshot(
            "tok_dn",
            vec![(dec!(0.74), dec!(100))],
            vec![(dec!(0.76), dec!(100))],
            10_000,
        );
        core_fee.sync_hedge_exit_makers(10_000);
        let m_fee = core_fee.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m_fee.len(), 1);
        let expected_cap = (Decimal::ONE
            - dec!(0.24)
            - crate::exit_policy::fee_schedule().fee_per_share(dec!(0.24))
            - dec!(0.01))
        .round_dp(2);
        assert_eq!(m_fee[0].price, expected_cap);
        assert!(
            m_fee[0].price < dec!(0.75),
            "entry-fee guard must cap opposite Maker BUY strictly below gross breakeven 0.75, got {}",
            m_fee[0].price
        );

        // 4. Near-settlement surge (0.35 -> 0.86 >= 0.85, opp_ask = 0.15):
        //    steps passively to opp_ask - 0.01 = 0.14 to lock right-tail gain at 0% fee,
        //    and auto-merges into $1.00 collateral once filled.
        let mut core_hi = make_dry_core_with_balance(dec!(200), true);
        core_hi.config.positions.exit.take_profit_pct = dec!(100);
        let pos_hi = core_hi.positions.open(
            OpenParams {
                strategy: "obi_pressure_5m_maker".into(),
                asset: "SOL".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_sol_5m".into(),
                entry_price: dec!(0.35),
                was_maker: false,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        core_hi.positions.apply_entry_fill(
            &pos_hi.id,
            dec!(20),
            dec!(0.35),
            Decimal::ZERO,
            OrderRole::Taker,
        );
        core_hi.book_snapshot(
            "tok_up",
            vec![(dec!(0.86), dec!(100))],
            vec![(dec!(0.87), dec!(100))],
            10_000,
        );
        core_hi.book_snapshot(
            "tok_dn",
            vec![(dec!(0.13), dec!(100))],
            vec![(dec!(0.15), dec!(100))],
            10_000,
        );
        core_hi.sync_hedge_exit_makers(10_000);
        let m2 = core_hi.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].price, dec!(0.14));

        core_hi.book_snapshot(
            "tok_up",
            vec![(dec!(0.89), dec!(100))],
            vec![(dec!(0.90), dec!(100))],
            13_000,
        );
        core_hi.book_snapshot(
            "tok_dn",
            vec![(dec!(0.10), dec!(100))],
            vec![(dec!(0.12), dec!(100))],
            13_000,
        );
        core_hi.auto_merge_hedge_exit_pairs(13_000);
        assert!(
            core_hi.positions.open_positions().is_empty(),
            "filled 0%-fee near-settlement profit-hedge maker must auto-merge into $1.00 collateral"
        );
        assert_eq!(core_hi.positions.closed_positions().len(), 2);
        assert!(
            core_hi
                .positions
                .closed_positions()
                .iter()
                .all(|t| t.exit_reason == ExitReason::Merge)
        );
    }

    #[test]
    fn submit_strategy_exits_now_auto_merges_and_never_tears_paired_hedge_exit() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let _pos_id = seed_open_up_position(&mut core, dec!(20));
        // Flash-dump book where synthetic hedge-exit BUY wins over direct SELL.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.76), dec!(50))],
            vec![(dec!(0.78), dec!(50))],
            10_000,
        );
        let intent = crate::strategies::StrategyExitIntent {
            token_id: "tok_up".into(),
            reason: "thesis_death_exit".into(),
            use_maker: false,
            exit_price: None,
            account_id: "default".into(),
        };
        // First tick: hedge-exit BUY fills on tok_dn AND auto-merges immediately in the same call.
        core.submit_strategy_exits_now(vec![intent.clone()], 10_000);
        assert!(
            core.positions.open_positions().is_empty(),
            "submit_strategy_exits_now must auto-merge the paired hedge-exit immediately"
        );
        assert_eq!(core.positions.closed_positions().len(), 2);
        assert!(
            core.positions
                .closed_positions()
                .iter()
                .all(|t| t.exit_reason == ExitReason::Merge),
            "both legs must close via Merge, never ThesisDeathExit direct SELL"
        );

        // Second tick 25ms later with duplicate thesis_death_exit intent: no-op, zero SELLs.
        core.submit_strategy_exits_now(vec![intent], 10_025);
        assert!(
            core.ome.all().into_iter().all(|o| o.side != Side::Sell),
            "duplicate 25ms thesis_death_exit must never emit a direct SELL"
        );
    }

    #[test]
    fn submit_exit_jobs_skips_direct_sell_on_already_paired_hedge_exit_position() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Manually open the paired opposite leg (simulating a hedge-exit fill before merge).
        let opp = core.positions.open(
            OpenParams {
                strategy: "trend_follow".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Down,
                token_id: "tok_dn".into(),
                condition_id: "cond_btc_5m".into(),
                entry_price: dec!(0.78),
                was_maker: false,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_up".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            10_000,
        );
        core.positions.apply_entry_fill(
            &opp.id,
            dec!(20),
            dec!(0.78),
            Decimal::ZERO,
            OrderRole::Taker,
        );
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.20), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_025,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.78), dec!(50))],
            vec![(dec!(0.80), dec!(50))],
            10_025,
        );
        // Defense-in-depth: even if submit_exit_jobs is called directly before auto-merge,
        // it must skip direct SELL instead of falling through when try_build_hedge_exit_order returns None.
        let mut job = make_stop_job(&pos_id);
        job.reason = ExitReason::ThesisDeathExit;
        core.submit_exit_jobs(vec![job], 10_025);
        assert!(
            core.ome.all().into_iter().all(|o| o.side != Side::Sell),
            "already-paired hedge-exit position must never fall through to direct SELL"
        );
        assert_eq!(
            core.positions.open_positions().len(),
            2,
            "both paired legs must remain intact for auto-merge"
        );
    }

    #[test]
    fn profit_hedge_maker_arms_on_pullback_from_35_pct_peak() {
        let mut core = make_dry_core_with_balance(dec!(200), true);
        core.config.positions.exit.take_profit_pct = dec!(100);
        let pos = core.positions.open(
            OpenParams {
                strategy: "obi_pressure_5m_maker".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_btc_pb".into(),
                entry_price: dec!(0.35),
                was_maker: false,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        core.positions.apply_entry_fill(
            &pos.id,
            dec!(20),
            dec!(0.35),
            Decimal::ZERO,
            OrderRole::Taker,
        );

        // 1. Uninterrupted rally to +60% (0.35 -> 0.56): zero pullback, stays at base_tp_opp (0.30).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.56), dec!(100))],
            vec![(dec!(0.57), dec!(100))],
            5_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.43), dec!(100))],
            vec![(dec!(0.45), dec!(100))],
            5_000,
        );
        {
            let books = &core.books;
            let view = |tok: &str| {
                books
                    .get(tok)
                    .map(|b| crate::exit_policy::BookView::from_book(b, b.received_ms))
            };
            core.positions.valuate(&view, 5_000);
        }
        core.sync_hedge_exit_makers(5_000);
        let m1 = core.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].price, dec!(0.30));

        // 2. Pulls back >= 10pp from +60% peak to +48.6% (0.52, opp_ask = 0.49):
        //    pullback-stepped 0%-fee profit-hedge Maker immediately steps to opp_ask - 0.01 = 0.48.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.52), dec!(100))],
            vec![(dec!(0.53), dec!(100))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.47), dec!(100))],
            vec![(dec!(0.49), dec!(100))],
            10_000,
        );
        core.sync_hedge_exit_makers(10_000);
        let m_pb = core.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m_pb.len(), 1);
        assert_eq!(m_pb[0].price, dec!(0.48));
    }

    #[test]
    fn reversion_fade_uses_wider_profit_hedge_maker_comfort_zone() {
        let mut core = make_dry_core_with_balance(dec!(200), true);
        core.config.positions.exit.take_profit_pct = dec!(100);
        let pos = core.positions.open(
            OpenParams {
                strategy: "reversion_fade_5m_maker".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Up,
                token_id: "tok_up".into(),
                condition_id: "cond_rev_cz".into(),
                entry_price: dec!(0.35),
                was_maker: true,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_dn".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            1_000,
        );
        core.positions.apply_entry_fill(
            &pos.id,
            dec!(20),
            dec!(0.35),
            Decimal::ZERO,
            OrderRole::Maker,
        );

        // +77.1% (0.35 -> 0.62) would arm default +75% strategies, but reversion_fade
        // has a wider (120%, 65%, 15pp) comfort zone so it stays patiently at base_tp_opp (0.30).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.62), dec!(100))],
            vec![(dec!(0.63), dec!(100))],
            5_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.37), dec!(100))],
            vec![(dec!(0.39), dec!(100))],
            5_000,
        );
        {
            let books = &core.books;
            let view = |tok: &str| {
                books
                    .get(tok)
                    .map(|b| crate::exit_policy::BookView::from_book(b, b.received_ms))
            };
            core.positions.valuate(&view, 5_000);
        }
        core.sync_hedge_exit_makers(5_000);
        let m_hold = core.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m_hold.len(), 1);
        assert_eq!(m_hold[0].price, dec!(0.30));

        // Pullback of >= 15pp from +77.1% peak (>= 65% pullback arm) to +57.1% (0.55,
        // opp_ask = 0.46) arms reversion_fade's pullback lock at opp_ask - 0.01 = 0.45.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.55), dec!(100))],
            vec![(dec!(0.56), dec!(100))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.44), dec!(100))],
            vec![(dec!(0.46), dec!(100))],
            10_000,
        );
        core.sync_hedge_exit_makers(10_000);
        let m_pb = core.ome.live_for("tok_dn", Side::Buy);
        assert_eq!(m_pb.len(), 1);
        assert_eq!(m_pb[0].price, dec!(0.45));
    }

    #[test]
    fn auto_merge_hedge_exit_pairs_scopes_merge_by_account_and_ignores_disabled_or_partial_siblings()
     {
        let acct_a = AccountId::from("default");
        let acct_b = AccountId::from("acct_b");
        let make_account = |id: &str| crate::account::Account {
            id: AccountId::from(id),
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
        let book = crate::account::AccountLedgers::new(
            vec![make_account("default"), make_account("acct_b")],
            acct_a.clone(),
        );
        let mut cfg = CoreConfig {
            dry_seed_balance: dec!(500),
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        };
        // Account A ("default") disables hedge-exit auto-merge; Account B enables it.
        cfg.positions.exit.hedge_exit_enabled = false;
        let mut cfg_b = cfg.positions.exit.clone();
        cfg_b.hedge_exit_enabled = true;
        let mut core = Core::with_account_book(cfg, book);
        core.config
            .positions
            .account_exit
            .insert(acct_b.as_str().to_string(), cfg_b);

        let open_leg = |core: &mut Core,
                        account_id: &AccountId,
                        condition_id: &str,
                        token_id: &str,
                        partner_id: &str,
                        direction: SignalDirection,
                        price: Decimal,
                        ts: i64| {
            let pos = core.positions.open(
                OpenParams {
                    strategy: "trend_follow".into(),
                    asset: "BTC".into(),
                    direction,
                    token_id: token_id.into(),
                    condition_id: condition_id.into(),
                    entry_price: price,
                    was_maker: true,
                    target_exit_price: None,
                    expires_at_ms: 300_000,
                    account_id: account_id.clone(),
                    venue: "polymarket".into(),
                    partner_token_id: partner_id.into(),
                    round_duration_sec: 300,
                    round_slot: 100,
                },
                ts,
            );
            core.positions.apply_entry_fill(
                &pos.id,
                dec!(10),
                price,
                Decimal::ZERO,
                OrderRole::Maker,
            );
        };

        // Case 1: Account A (disabled) inserts UP+DOWN on cond_shared first,
        // then Account B (enabled) inserts UP+DOWN on cond_shared.
        open_leg(
            &mut core,
            &acct_a,
            "cond_shared",
            "tok_up_1",
            "tok_dn_1",
            SignalDirection::Up,
            dec!(0.48),
            1_000,
        );
        open_leg(
            &mut core,
            &acct_a,
            "cond_shared",
            "tok_dn_1",
            "tok_up_1",
            SignalDirection::Down,
            dec!(0.48),
            1_001,
        );
        open_leg(
            &mut core,
            &acct_b,
            "cond_shared",
            "tok_up_1",
            "tok_dn_1",
            SignalDirection::Up,
            dec!(0.47),
            1_002,
        );
        open_leg(
            &mut core,
            &acct_b,
            "cond_shared",
            "tok_dn_1",
            "tok_up_1",
            SignalDirection::Down,
            dec!(0.47),
            1_003,
        );

        // Case 2: Account A inserts ONLY UP on cond_partial first,
        // then Account B inserts UP+DOWN on cond_partial.
        open_leg(
            &mut core,
            &acct_a,
            "cond_partial",
            "tok_up_2",
            "tok_dn_2",
            SignalDirection::Up,
            dec!(0.50),
            1_004,
        );
        open_leg(
            &mut core,
            &acct_b,
            "cond_partial",
            "tok_up_2",
            "tok_dn_2",
            SignalDirection::Up,
            dec!(0.45),
            1_005,
        );
        open_leg(
            &mut core,
            &acct_b,
            "cond_partial",
            "tok_dn_2",
            "tok_up_2",
            SignalDirection::Down,
            dec!(0.45),
            1_006,
        );

        core.auto_merge_hedge_exit_pairs(10_000);

        // Account B merged all 4 of its legs across both conditions; Account A's 3 legs stay open.
        assert_eq!(core.positions.open_positions().len(), 3);
        assert!(
            core.positions
                .open_positions()
                .iter()
                .all(|p| p.account_id == acct_a),
            "only disabled account A's legs should remain open"
        );
        assert_eq!(core.positions.closed_positions().len(), 4);
        assert!(
            core.positions
                .closed_positions()
                .iter()
                .all(|c| c.account_id == acct_b && c.exit_reason == ExitReason::Merge),
            "only enabled account B's pairs should close via Merge"
        );
    }

    #[test]
    fn auto_exits_disabled_skips_hedge_exit_makers_and_auto_merge_on_tick() {
        let mut cfg = CoreConfig {
            dry_seed_balance: dec!(200),
            auto_exits_enabled: false,
            trade_log_path: None,
            order_log_path: None,
            position_log_path: None,
            ..Default::default()
        };
        cfg.positions.exit.hedge_exit_enabled = true;
        cfg.positions.exit.take_profit_pct = dec!(50);
        let mut core = Core::new(cfg);

        // Seed a profitable single UP position that would trigger sync_hedge_exit_makers when auto_exits_enabled=true.
        let _up_id = seed_open_up_position(&mut core, dec!(20));
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.65), dec!(50))],
            vec![(dec!(0.66), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.34), dec!(50))],
            vec![(dec!(0.36), dec!(50))],
            10_000,
        );

        core.tick(10_000).expect("tick succeeds");
        assert!(
            core.ome.all().is_empty(),
            "auto_exits_enabled=false must not place automatic exit-hedge-maker orders on tick"
        );

        // Now add the paired DOWN leg on the same condition; tick must NOT auto-merge while auto_exits_enabled=false.
        let dn = core.positions.open(
            OpenParams {
                strategy: "trend_follow".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Down,
                token_id: "tok_dn".into(),
                condition_id: "cond_btc_5m".into(),
                entry_price: dec!(0.36),
                was_maker: true,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_up".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            10_500,
        );
        core.positions.apply_entry_fill(
            &dn.id,
            dec!(20),
            dec!(0.36),
            Decimal::ZERO,
            OrderRole::Maker,
        );

        core.tick(11_000).expect("tick succeeds");
        assert_eq!(
            core.positions.open_positions().len(),
            2,
            "auto_exits_enabled=false must not auto-merge hedge-exit pairs on tick"
        );
        assert!(core.positions.closed_positions().is_empty());
        assert!(core.ome.all().is_empty());
    }

    #[test]
    fn hedge_exit_rejects_taker_when_opp_book_impact_exceeds_cap() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Held UP bid collapsed to 0.10.
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.10), dec!(50))],
            vec![(dec!(0.22), dec!(50))],
            10_000,
        );
        // Opposite DOWN ask has thin top 2 shares at 0.72 and 50 shares at 0.82:
        // VWAP for 20 shares = (2*0.72 + 18*0.82)/20 = 0.81 -> impact 0.09 > 0.05 cap.
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.70), dec!(50))],
            vec![(dec!(0.72), dec!(2)), (dec!(0.82), dec!(50))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        assert!(
            core.try_build_hedge_exit_order(&job, dec!(20), 10_000)
                .is_none(),
            "Taker hedge-exit must reject when opposite-leg sweep impact exceeds 5c cap"
        );
    }

    #[test]
    fn hedge_exit_rejects_taker_when_combined_cost_exceeds_cap_and_posts_maker_escape_on_hollow_bid()
     {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        // Held UP bid book is hollow (only 2 shares < 20 needed).
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.08), dec!(2))],
            vec![(dec!(0.15), dec!(50))],
            10_000,
        );
        // Opposite DOWN ask is 0.92 -> combined cost 0.50 + 0.92 + fee > 1.38 cap.
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.90), dec!(50))],
            vec![(dec!(0.92), dec!(50))],
            10_000,
        );
        let job = make_stop_job(&pos_id);
        assert!(
            core.try_build_hedge_exit_order(&job, dec!(20), 10_000)
                .is_none(),
            "Taker hedge-exit must reject when combined cost exceeds 1.38 cap on hollow bid"
        );
        // submit_exit_jobs must fall back to 0%-fee post-only Maker escape on tok_dn
        // capped at min(0.92 - 0.01, 1.38 - 0.50 - 0.01) = 0.87.
        core.submit_exit_jobs(vec![job], 10_000);
        let escapes: Vec<_> = core
            .ome
            .live_for("tok_dn", Side::Buy)
            .into_iter()
            .filter(|o| o.internal_key.starts_with("exit-hedge-escape:"))
            .collect();
        assert_eq!(
            escapes.len(),
            1,
            "should post 1 Maker escape order on tok_dn"
        );
        assert_eq!(escapes[0].mode, FillPolicy::Maker);
        assert_eq!(escapes[0].price, dec!(0.87));
        assert_eq!(escapes[0].size, dec!(20));
        assert!(
            core.ome.live_for("tok_up", Side::Sell).is_empty(),
            "must not dump direct SELL into hollow bid once Maker escape is posted"
        );
    }

    #[test]
    fn hedge_exit_maker_escape_cleans_up_when_position_closes_or_pairs() {
        let mut core = make_dry_core_with_balance(dec!(100), true);
        let pos_id = seed_open_up_position(&mut core, dec!(20));
        core.book_snapshot(
            "tok_up",
            vec![(dec!(0.08), dec!(2))],
            vec![(dec!(0.15), dec!(50))],
            10_000,
        );
        core.book_snapshot(
            "tok_dn",
            vec![(dec!(0.90), dec!(50))],
            vec![(dec!(0.92), dec!(50))],
            10_000,
        );
        core.submit_exit_jobs(vec![make_stop_job(&pos_id)], 10_000);
        assert_eq!(core.ome.live_for("tok_dn", Side::Buy).len(), 1);

        // While position is still open & underwater, sync_hedge_exit_makers must KEEP the escape order.
        core.sync_hedge_exit_makers(11_000);
        assert_eq!(
            core.ome.live_for("tok_dn", Side::Buy).len(),
            1,
            "underwater Maker escape must remain resting while held position is still open"
        );

        // Once paired with an opposite leg, sync_hedge_exit_makers must cancel the escape order.
        let opp = core.positions.open(
            OpenParams {
                strategy: "trend_follow".into(),
                asset: "BTC".into(),
                direction: SignalDirection::Down,
                token_id: "tok_dn".into(),
                condition_id: "cond_btc_5m".into(),
                entry_price: dec!(0.87),
                was_maker: true,
                target_exit_price: None,
                expires_at_ms: 300_000,
                account_id: crate::model::default_account_id(),
                venue: String::new(),
                partner_token_id: "tok_up".into(),
                round_duration_sec: 300,
                round_slot: 100,
            },
            12_000,
        );
        core.positions.apply_entry_fill(
            &opp.id,
            dec!(20),
            dec!(0.87),
            Decimal::ZERO,
            OrderRole::Maker,
        );
        core.sync_hedge_exit_makers(12_500);
        assert!(
            core.ome.live_for("tok_dn", Side::Buy).is_empty(),
            "Maker escape must cancel immediately once position becomes paired"
        );
    }
}
