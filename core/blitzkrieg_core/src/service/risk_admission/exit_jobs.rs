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
            // Smart Synthetic Hedge Exit ("用对冲来止损"): when enabled, compare
            // direct SELL on the held leg's bid book against BUYing the opposite
            // binary leg to lock `$1.00` settlement. If a live hedge-exit BUY is
            // already in flight for this position's partner token, wait for it
            // instead of double-selling; otherwise route to the opposite-leg BUY
            // whenever net proceeds are >= direct SELL (or held-leg bids are
            // hollow) and free cash covers the opposite leg.
            if exit_cfg.hedge_exit_enabled {
                if self.has_live_hedge_exit_buy(&job) {
                    continue;
                }
                if let Some(hedge_order) = self.try_build_hedge_exit_order(&job, size, now_ms) {
                    if let Err(e) = self.place(hedge_order, 0, now_ms) {
                        self.emit_error(e);
                    } else {
                        continue;
                    }
                }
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

    /// True when a live BUY order is already resting/in-flight on this
    /// position's opposite binary leg for the same account.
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
            .any(|o| o.status.is_live() && o.account_id == job.account_id)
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
        if pos.condition_id.is_empty() {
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
        // Skip if a live BUY already exists on the opposite leg.
        if self
            .ome
            .live_for(&partner_token, Side::Buy)
            .into_iter()
            .any(|o| o.status.is_live() && o.account_id == job.account_id)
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
        if let Some(direct_sell_net) = sell_net
            && hedge_net < direct_sell_net
        {
            return None;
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
}

#[cfg(test)]
mod hedge_exit_tests {
    use super::*;
    use crate::model::{FillPolicy, OrderRole, Side, SignalDirection};
    use crate::position::OpenParams;
    use crate::service::CoreConfig;
    use rust_decimal_macros::dec;

    fn make_dry_core_with_balance(balance: Decimal, hedge_exit_enabled: bool) -> Core {
        let mut cfg = CoreConfig::default();
        cfg.dry_seed_balance = balance;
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
}
