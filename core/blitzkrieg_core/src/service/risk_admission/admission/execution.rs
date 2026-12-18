//! Post-admission execution: marketable walk, post-submit wiring, authoritative fills, and maker fills.

use super::super::*;

impl Core {
    /// issue #848: is this BUY the naked-leg completion re-entry of a
    /// hold-to-settlement pair — the strategy holds the OPPOSITE direction
    /// of the SAME condition and does NOT yet hold this direction (the
    /// request is the MISSING leg)? The open position is the ground truth
    /// of "the first leg filled" (positions exist only for fills), not the
    /// eventually-consistent pair book. Scope: strategy + condition — the
    /// pair's legs may stamp DIFFERENT accounts (A≠B), so the sibling
    /// position is deliberately not scoped to the request's own account
    /// (the same looseness the can_open pair-completion exemption above
    /// already carries). The missing-leg half is the direction bound: once
    /// BOTH directions of the condition are held the pair is complete and
    /// a same-direction request is stacking, never completion — the OME's
    /// internal-key dedup keeps refusing those byte-identically, so the
    /// replace path cannot be ridden into doubling a filled pair.
    pub(super) fn is_naked_leg_requote(&self, req: &OrderRequest) -> bool {
        let direction = parse_direction(&req.direction);
        let held_shares = |dir: SignalDirection| -> Decimal {
            self.positions
                .open_positions()
                .iter()
                .filter(|p| {
                    p.strategy == req.strategy
                        && p.condition_id == req.condition_id
                        && p.direction == dir
                })
                .map(|p| p.shares)
                .sum()
        };
        let my_shares = held_shares(direction);
        let opp_shares = match direction {
            SignalDirection::Up => held_shares(SignalDirection::Down),
            SignalDirection::Down => held_shares(SignalDirection::Up),
        };
        (crate::position::is_hedge_strategy(&req.strategy)
            || self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_holds_to_settlement(&req.strategy)))
            && opp_shares > my_shares
    }

    /// True when `req` is an immediate Taker stop-loss hedge buying the
    /// counterpart leg of an already-held naked pair position.
    pub(crate) fn is_hedge_taker_rescue(&self, req: &OrderRequest) -> bool {
        req.side == Side::Buy
            && req.mode == FillPolicy::Taker
            && crate::position::is_hedge_strategy(&req.strategy)
            && self.is_naked_leg_requote(req)
    }

    /// Retire any live resting Maker BUY order on the counterpart leg BEFORE
    /// arbitration and quota checks run, so its reserved cash and OME slot
    /// are freed immediately for the Taker rescue order.
    pub(crate) fn retire_resting_maker_for_hedge_rescue(
        &mut self,
        req: &OrderRequest,
        now_ms: i64,
    ) {
        let mut to_cancel: Vec<String> = Vec::new();
        if let Some(resting_id) = self.ome.live_id_for(&req.internal_key)
            && self
                .ome
                .get(&resting_id)
                .is_some_and(|o| o.mode != FillPolicy::Taker)
        {
            to_cancel.push(resting_id);
        }
        for o in self.ome.live_orders() {
            if o.side == Side::Buy
                && o.mode != FillPolicy::Taker
                && o.account_id == req.account_id
                && o.token_id == req.token_id
                && o.strategy == req.strategy
                && !to_cancel.iter().any(|id| id == &o.order_id)
            {
                to_cancel.push(o.order_id.clone());
            }
        }
        if to_cancel.is_empty() {
            return;
        }
        self.supersede_intent(req, now_ms);
        for resting_id in to_cancel {
            tracing::info!(
                strategy = %req.strategy,
                token = %req.token_id,
                resting = %resting_id,
                price = %req.price,
                size = %req.size,
                "hedge taker stop-loss: immediately cancelling resting maker order before arbitration"
            );
            if let Err(err) = self.cancel(&resting_id, now_ms) {
                tracing::warn!(
                    strategy = %req.strategy,
                    token = %req.token_id,
                    resting = %resting_id,
                    error = %err,
                    "hedge taker stop-loss: failed to cancel resting maker order before arbitration"
                );
            }
        }
    }

    /// The price a taker leg must state to guarantee a full fill of `size` on
    /// `token`, walked off the mirrored book (best levels first, no worse
    /// than `limit`), plus the volume-weighted price the walk would fill at.
    /// `None` when the book cannot cover the size within `limit` — exactly
    /// what a live FOK would be killed for — or when the book is STALE
    /// (#462): the same `max_book_age_sec` budget the exit ladder prices
    /// under also gates what this walk may authorize. A chase priced off a
    /// quote the feed stopped updating minutes ago is not a fill guarantee,
    /// it is a blind limit; the walk refuses it the same way. Books with no
    /// receive time (`received_ms <= 0`, synthetic fixtures) keep the
    /// historical "age unknown" exemption so dry tests still walk.
    pub(crate) fn marketable_walk(
        &self,
        side: Side,
        token: &str,
        size: Decimal,
        limit: Decimal,
        now_ms: i64,
    ) -> Option<(Decimal, Decimal)> {
        let book = self.books.get(token)?;
        if !self.config.mode.settles_locally() && book.received_ms <= 0 {
            return None;
        }
        if book.received_ms > 0
            && book.received_ms
                < now_ms.saturating_sub(self.config.positions.exit.max_book_age_sec * 1_000)
        {
            return None;
        }
        book.walk_marketable(side, limit, size)
    }

    /// Like [`Self::marketable_walk`], but when the crossing depth within
    /// `limit` cannot cover the full `size`, shrinks to the available depth
    /// (floored to the 0.01 share grid) provided at least `min_size` shares
    /// are fillable. Returns `(vwap, worst_price, executable_size)`.
    pub(crate) fn marketable_walk_up_to(
        &self,
        side: Side,
        token: &str,
        size: Decimal,
        min_size: Decimal,
        limit: Decimal,
        now_ms: i64,
    ) -> Option<(Decimal, Decimal, Decimal)> {
        if let Some((vwap, worst)) = self.marketable_walk(side, token, size, limit, now_ms) {
            return Some((vwap, worst, size));
        }
        let book = self.books.get(token)?;
        if !self.config.mode.settles_locally() && book.received_ms <= 0 {
            return None;
        }
        if book.received_ms > 0
            && book.received_ms
                < now_ms.saturating_sub(self.config.positions.exit.max_book_age_sec * 1_000)
        {
            return None;
        }
        let avail = book.marketable_depth(side, limit).min(size);
        let shrunk = (avail * Decimal::from(100)).trunc() / Decimal::from(100);
        if shrunk < min_size || shrunk <= Decimal::ZERO {
            return None;
        }
        let (vwap, worst) = book.walk_marketable(side, limit, shrunk)?;
        Some((vwap, worst, shrunk))
    }

    /// The chase request's provenance fields, read off the token's live round
    /// market (the same engine registry the panels' Venue column and the
    /// cross-venue binding use): the round slot the missing leg belongs to,
    /// its asset, and its leg label. `None` = the token belongs to no live
    /// market right now (the engine down, a legacy corpus) — the chase caller
    /// falls back to the sweep's own defaults instead of guessing a venue
    /// fact it cannot see.
    pub(crate) fn books_round_slot(&self, token: &str) -> Option<i64> {
        self.engine.as_ref().and_then(|e| e.round_slot_of(token))
    }

    pub(crate) fn books_asset(&self, token: &str) -> Option<String> {
        self.engine
            .as_ref()
            .and_then(|e| e.asset_of(token))
            .map(|a| a.to_string())
    }

    pub(crate) fn books_direction(&self, token: &str) -> Option<String> {
        self.engine
            .as_ref()
            .and_then(|e| e.direction_of(token))
            .map(|d| d.as_str().to_string())
    }

    /// Why a dry/read-only taker leg could not be filled, as the structured
    /// error the submitter gets back (#180).
    ///
    /// Two different causes reach this point — nothing crosses the limit, or not
    /// enough size rests at or inside it — and they are different operational
    /// facts (a quote that moved vs a book too thin for our size), so each gets a
    /// stable leading token a log search, the panel and a gate can match on. Both
    /// carry `WOULD_CROSS`: that is exactly the code a live FOK is killed under
    /// (the venue adapter maps its "no match" / "cross" / "post-only" errors to
    /// it), and a refusal must not invent a second error model.
    pub(crate) fn taker_refusal(&self, order: &TrackedOrder, book: &Book) -> CoreError {
        let (crosses, depth) = book.crossing_depth(order.side, order.price);
        let best = match order.side {
            Side::Buy => book.best_ask().map(|p| format!("best ask {p}")),
            Side::Sell => book.best_bid().map(|p| format!("best bid {p}")),
        }
        .unwrap_or_else(|| {
            format!(
                "no {} rests",
                match order.side {
                    Side::Buy => "ask",
                    Side::Sell => "bid",
                }
            )
        });
        let message = match (order.side, crosses) {
            (Side::Buy, false) => format!(
                "taker_no_crossing_liquidity: no ask at or inside the {} buy limit ({best}; token {}, size {})",
                order.price, order.token_id, order.size
            ),
            (Side::Sell, false) => format!(
                "taker_no_crossing_liquidity: no bid at or inside the {} sell limit ({best}; token {}, size {})",
                order.price, order.token_id, order.size
            ),
            (Side::Buy, true) => format!(
                "taker_insufficient_depth: only {depth} of {} shares rest at or inside the {} buy limit ({best}; token {})",
                order.size, order.price, order.token_id
            ),
            (Side::Sell, true) => format!(
                "taker_insufficient_depth: only {depth} of {} shares rest at or inside the {} sell limit ({best}; token {})",
                order.size, order.price, order.token_id
            ),
        };
        CoreError::new(CoreErrorCode::WouldCross, message)
    }

    /// The locally-settling half of submission: on a `Mode::Dry` core, settle
    /// the leg against the mirrored book, since there is no venue to report a
    /// fill. Returns the kernel-side refusal when the leg was rejected here, so
    /// the submitter learns WHY (#180).
    ///
    /// #177: `Mode::ReadOnly` never reaches the settle logic. `place_gated`
    /// refuses read-only before submission, and the `Mode::ReadOnly` arm below
    /// unwinds the submit and answers `ReadOnlyNoExecution` as a second line —
    /// a read-only core books no fill, no trade and no position, simulated or
    /// otherwise. `Mode::settles_locally` still answers true for read-only
    /// (boot seeding, valuation basis, exit ladders read it); what changed is
    /// that nothing *executes* there to produce a fill in the first place.
    pub(crate) fn place_after_submit(
        &mut self,
        id: &str,
        maker_timeout_ms: i64,
        now_ms: i64,
    ) -> CoreResult<Option<CoreError>> {
        let order =
            self.ome.get(id).cloned().ok_or_else(|| {
                CoreError::new(CoreErrorCode::Internal, "order missing after submit")
            })?;

        match self.config.mode {
            // #177: read-only produces NO execution — not a real one and not a
            // simulated one. `place_gated` refuses before submission, so this
            // arm is the defensive second line: it can only run if the mode
            // flipped between `ome.submit` and here. Unwind what the submit
            // took (reservation, virtual hold, pending token) and refuse; never
            // a fill, a trade row or a position. The refusal travels back to
            // the submitter as the `orders.place` error, not as a booked leg.
            Mode::ReadOnly => {
                if order.side == Side::Buy {
                    if let Ok(l) = self.accounts.get_mut(&order.account_id) {
                        l.release(id);
                    }
                    self.virtual_release_order(&order);
                }
                self.ome.mark_terminal(id, OrderStatus::Rejected, now_ms)?;
                self.pair_on_order_event(&order.internal_key, Decimal::ZERO, true);
                if let Some(engine) = self.engine.as_mut() {
                    engine.release_pending_token_for_strategy(
                        order.account_id.as_str(),
                        &order.strategy,
                        &order.token_id,
                    );
                }
                let err = CoreError::new(
                    CoreErrorCode::ReadOnlyNoExecution,
                    "read-only core produced no execution: no simulated fill, \
                     trade row or position",
                );
                // Stamp WHY on the row before emitting: if this branch ever
                // runs, the stored order is a refusal, not a trading fact.
                self.ome
                    .mark_rejected_with_reason(id, &err.message, now_ms)?;
                tracing::error!(
                    order = id,
                    token = %order.token_id,
                    "order refused at the settle point: this core is read-only"
                );
                self.emit_error_at(err.clone(), now_ms);
                self.emit_order(id);
                Err(err)
            }
            // Dry settles locally: no venue can report a fill, so waiting would
            // leave the order Pending forever and the ledger would never move.
            // This is the simulation's economy and is unchanged by #177 — only
            // read-only left this arm.
            Mode::Dry => {
                // #351: an in-flight taker has NOT reached the venue yet — it
                // stays Pending (the same shape a LIVE order has until the
                // venue acks) and turns terminal only at its report time.
                let model = self.config.fill_model;
                let inflight = order.mode == FillPolicy::Taker
                    && (model.taker_latency_ms > 0 || model.taker_rtt_ms > 0);
                if !inflight {
                    self.ome.mark_live(id, now_ms)?;
                }
                let mut rejection = None;
                match order.mode {
                    FillPolicy::Taker => {
                        // #351: with the latency dials engaged the leg is IN
                        // FLIGHT — it matches at `execute_at_ms` against the
                        // book as it stands THEN (never the decision-time
                        // quote) and reports at `report_at_ms`. Zero dials
                        // keep the historic immediate fill below, bit-for-bit.
                        let model = self.config.fill_model;
                        if model.taker_latency_ms > 0 || model.taker_rtt_ms > 0 {
                            let arrive = order.execute_at_ms.max(now_ms);
                            self.inflight_takers.push(InflightTaker {
                                order_id: id.to_string(),
                                execute_at_ms: arrive,
                                report_at_ms: order.report_at_ms.max(arrive),
                                matched_price: None,
                                rejected_msg: None,
                            });
                        } else {
                            // Fill like a live FOK: walk the opposing side's resting
                            // levels, best first, no worse than the order's own
                            // limit, and fill at the volume-weighted price. A book
                            // that does not cross or cannot cover the size is what
                            // the venue would kill the order for — reject with the
                            // same economics instead of inventing a fill at a price
                            // nobody was offering. The walk prices the VISIBLE
                            // book; the fill model's slippage dial prices the
                            // impact of our own size beyond it (identity by
                            // default → unchanged economics).
                            let book = self.books.get(&order.token_id).cloned().unwrap_or_default();
                            match book.walk_marketable(order.side, order.price, order.size) {
                                Some((vwap, _)) => {
                                    let fill_price =
                                        self.config.fill_model.apply_slippage(order.side, vwap);
                                    // A FOK is all-or-nothing by construction, so it
                                    // is one execution of the whole size — the trade
                                    // id stays the one this path has always used.
                                    let trade_id = format!("{id}:{now_ms}");
                                    self.authoritative_fill(
                                        id, &trade_id, order.size, fill_price, false, now_ms,
                                    )?
                                }
                                None => {
                                    // #184: stamp the terminal fact first, then
                                    // release — never the reverse. This refusal
                                    // happened INSIDE the kernel (the dry matcher
                                    // found no crossing depth), so the honest
                                    // label is `SimulatedReject`, not a venue
                                    // claim (R7.1 L2).
                                    self.ome.mark_terminal_with_evidence(
                                        id,
                                        OrderStatus::Rejected,
                                        crate::model::TerminalEvidenceSource::SimulatedReject,
                                        now_ms,
                                    )?;
                                    if order.side == Side::Buy {
                                        // E28: the refused taker's reservation is
                                        // released in the ORDER'S OWN book.
                                        if let Ok(l) = self.accounts.get_mut(&order.account_id) {
                                            l.release(id);
                                        }
                                        // E-VA: the virtual hold releases with it
                                        // (the leg never rested).
                                        self.virtual_release_order(&order);
                                    }
                                    // RFC 568 阶段一：死亡事实（taker 拒绝）
                                    // 喂配对簿。
                                    self.pair_on_order_event(
                                        &order.internal_key,
                                        Decimal::ZERO,
                                        true,
                                    );
                                    // The refused FOK never rested: its token may
                                    // be re-attempted on a refreshed book.
                                    if let Some(engine) = self.engine.as_mut() {
                                        engine.release_pending_token_for_strategy(
                                            order.account_id.as_str(),
                                            &order.strategy,
                                            &order.token_id,
                                        );
                                    }
                                    // into the one error slot, reaches Node as an
                                    // Event::Error, lands in the log at error level and
                                    // travels back to the submitter on the
                                    // `orders.place` result. Before this, the reject
                                    // branch emitted an order update and nothing else,
                                    // so `orders.place` answered a bare REJECTED and
                                    // `engine.stats.lastError` stayed empty.
                                    let err = self.taker_refusal(&order, &book);
                                    tracing::error!(
                                        order = id,
                                        token = %order.token_id,
                                        side = ?order.side,
                                        size = %order.size,
                                        limit = %order.price,
                                        reason = %err.message,
                                        "order rejected: taker leg has no fillable liquidity"
                                    );
                                    self.emit_error_at(err.clone(), now_ms);
                                    self.emit_order(id);
                                    rejection = Some(err);
                                }
                            }
                        }
                    }
                    FillPolicy::Maker | FillPolicy::MakerThenTaker => {
                        if order.mode == FillPolicy::MakerThenTaker
                            && let Some(delay) = escalation_delay_ms(
                                maker_timeout_ms,
                                self.config.default_maker_timeout_ms,
                            )
                        {
                            self.ome.set_escalation(id, now_ms + delay)?;
                        }
                        // Fill now if the current book already crosses.
                        self.try_maker_fill(id, now_ms);
                    }
                }
                // `emit_order` after the rejection is recorded, so an event
                // consumer that reads stats on the update sees the reason.
                Ok(rejection)
            }
            Mode::Live => {
                // Pending until the venue adapter confirms; the async layer calls
                // mark_live / feeds user-WS fills. Implemented with the CLOB adapter.
                Ok(None)
            }
        }
    }

    /// Apply one authoritative (cumulative) fill and its ledger effect.
    ///
    /// `maker` is the role this execution actually had, which the dry matcher
    /// knows exactly: it either crossed a resting bid (`false`) or rested and was
    /// hit (`true`). Stating it keeps DRY and LIVE on the same authority — the
    /// execution itself — instead of DRY inferring from policy and LIVE reading
    /// the venue.
    ///
    /// `trade_id` is the execution's own identity, and `cumulative` is the size
    /// this identity has now reported — NOT an increment. Two executions of one
    /// order must therefore carry two different ids (a partial fill followed by
    /// a further partial fill is two trades), which is exactly how a venue
    /// reports them; re-reporting the same id is a revision of what was already
    /// booked, not a second trade (issue #178).
    pub(crate) fn authoritative_fill(
        &mut self,
        id: &str,
        trade_id: &str,
        cumulative: Decimal,
        price: Decimal,
        maker: bool,
        now_ms: i64,
    ) -> CoreResult<()> {
        let (token, side, account_id) = match self.ome.get(id) {
            Some(o) => (o.token_id.clone(), o.side, o.account_id.clone()),
            None => return Err(CoreError::new(CoreErrorCode::UnknownOrder, id)),
        };
        let fill = Fill {
            order_id: id.into(),
            trade_id: Some(trade_id.to_string()),
            token_id: token,
            account_id,
            side,
            price,
            size: cumulative,
            status: FillStatus::Confirmed,
            ts_ms: now_ms,
            tx_hash: None,
            maker: Some(maker),

            venue_fee_usd: None,
        };
        if let Some(d) = self.ome.apply_fill(fill, now_ms)? {
            self.apply_delta_effects(d, now_ms);
        }
        // Event-stream completeness: a fill applied HERE is outside `place`, so
        // `place`'s trailing `emit_order` cannot cover it. Without this final
        // update the order log / backtester only ever saw the resting LIVE state
        // (the Fill event alone carries no terminal status), so a cross-filled
        // maker read as still-open to every event consumer.
        self.emit_order(id);
        Ok(())
    }

    /// Fill a resting maker order if the latest book crosses its limit.
    ///
    /// The fill is bounded by the crossing side's DEPTH, not by the order's own
    /// size (issue #183): a maker trades only against the volume that actually
    /// reaches its limit, so an order bigger than the book leaves the rest
    /// resting — partially filled — instead of pretending the whole size
    /// traded. The depth reading is the taker walk's own
    /// ([`crate::sim::Book::marketable_depth`]), so dry cannot hold two
    /// different ideas of how much is available.
    ///
    /// #464: a maker that crosses the book AT SUBMISSION is refused here, not
    /// filled. Live sends a post-only limit and the venue answers WouldCross
    /// (`map_sdk_err`, extensions/polymarket/src/venue.rs) — filling the same
    /// order at its own limit with a zero maker fee in dry handed the
    /// simulation maker economics for what live would have paid a taker fee
    /// to cross. The refusal routes through the SAME live machinery:
    /// `reject_live_result` releases the reservation, and the MakerThenTaker
    /// branch there chases at the book's real price (`escalation_guard` +
    /// `place_escalated`), so both modes converge on one path. A maker that
    /// crosses only LATER (rested first, then hit) is the honest maker fill
    /// and still fills below.
    ///
    /// #351: advance the in-flight taker legs. Runs at every clock advance —
    /// the head of [`Self::engine_on_data`] (BEFORE the incoming book is
    /// mirrored, so a match can never see the event that triggered the drain)
    /// and in [`Self::tick`]. Both call sites observe the invariant that the
    /// mirrored book only holds events ≤ the current clock, so a match is
    /// priced strictly off data the venue could have had at `execute_at_ms`
    /// or earlier — no future data, by construction.
    ///
    /// Stage 1 (match, once per leg at the first drain with
    /// `now >= execute_at_ms`): the FOK walks the CURRENT mirrored book at the
    /// order's decision-time limit; a book that no longer crosses or cannot
    /// cover the size is a kill — exactly what a live venue does to a late
    /// FOK. Stage 2 (report, `now >= report_at_ms`): the fill books with that
    /// instant (ledger/position effects land at report time), or the kill
    /// releases the BUY reservation.
    pub(crate) fn drain_inflight_takers(&mut self, now_ms: i64) {
        if self.inflight_takers.is_empty() {
            return;
        }
        let model = self.config.fill_model;
        let legs = std::mem::take(&mut self.inflight_takers);
        let mut remaining = Vec::new();
        for mut leg in legs {
            // Stage 1: match at the venue.
            if leg.matched_price.is_none() && leg.rejected_msg.is_none() {
                if now_ms < leg.execute_at_ms {
                    remaining.push(leg);
                    continue;
                }
                let order = match self.ome.get(&leg.order_id).cloned() {
                    Some(o) if o.status.is_live() => o,
                    // Cancelled/terminal while in flight: the venue never
                    // filled it (the cancel won the race) — drop the leg.
                    _ => continue,
                };
                let book = self.books.get(&order.token_id).cloned().unwrap_or_default();
                match book.walk_marketable(order.side, order.price, order.size) {
                    Some((vwap, _)) => {
                        leg.matched_price = Some(model.apply_slippage(order.side, vwap));
                    }
                    None => leg.rejected_msg = Some(self.taker_refusal(&order, &book).message),
                }
            }
            // Stage 2: report at the local books.
            if now_ms < leg.report_at_ms {
                remaining.push(leg);
                continue;
            }
            if let Some(price) = leg.matched_price {
                let order = match self.ome.get(&leg.order_id) {
                    // A cancel that won the race between match and report
                    // leaves the order terminal: the venue never reports a
                    // fill for an order it was told to forget.
                    Some(o) if o.status.is_live() => o.clone(),
                    Some(_) => continue,
                    None => continue,
                };
                let trade_id = format!("{}:{}", order.order_id, leg.execute_at_ms);
                if let Err(e) = self.authoritative_fill(
                    &order.order_id,
                    &trade_id,
                    order.size,
                    price,
                    false,
                    leg.report_at_ms,
                ) {
                    tracing::error!(
                        order = %order.order_id,
                        error = %e,
                        "inflight taker fill could not be applied"
                    );
                    self.emit_error_at(e, leg.report_at_ms);
                }
            } else if let Some(msg) = leg.rejected_msg.take() {
                let order = match self.ome.get(&leg.order_id) {
                    Some(o) => o.clone(),
                    None => continue,
                };
                // #184: terminal fact + evidence land BEFORE the money moves.
                // This kill happens inside the kernel (the book no longer
                // crosses at execute_at), so the honest label is
                // `KernelForcedClose` — no venue answered anything.
                if let Err(e) = self.ome.mark_terminal_with_evidence(
                    &order.order_id,
                    OrderStatus::Rejected,
                    crate::model::TerminalEvidenceSource::KernelForcedClose,
                    leg.report_at_ms,
                ) {
                    tracing::error!(order = %order.order_id, error = %e, "mark_terminal rejected failed");
                    self.emit_error_at(e, leg.report_at_ms);
                    // Do NOT release money for an order that could not be
                    // marked terminal: the reservation must outlive the row,
                    // never the other way round.
                    continue;
                }
                if order.side == Side::Buy {
                    // E28: the killed FOK's reservation is released in the
                    // ORDER'S OWN book.
                    if let Ok(l) = self.accounts.get_mut(&order.account_id) {
                        let released = l.release(&order.order_id);
                        // The released notional must equal the order's
                        // outstanding commitment; over/under release is an
                        // accounting fault and must not be swallowed.
                        let remaining = (order.size - order.filled_size).max(Decimal::ZERO);
                        let expected = match order.price.checked_mul(remaining) {
                            Some(expected) => expected,
                            None => {
                                let err = CoreError::new(
                                    CoreErrorCode::InvalidParams,
                                    format!(
                                        "order {} reservation notional overflow (price {} x remaining {})",
                                        order.order_id, order.price, remaining
                                    ),
                                );
                                tracing::error!(order = %order.order_id, error = %err, "release notional overflow");
                                self.emit_error_at(err.clone(), leg.report_at_ms);
                                continue;
                            }
                        };
                        if released != expected {
                            let err = CoreError::new(
                                CoreErrorCode::InvalidParams,
                                format!(
                                    "order {} release mismatch: ledger released {}, outstanding commitment {}",
                                    order.order_id, released, expected
                                ),
                            );
                            tracing::error!(order = %order.order_id, error = %err, "release mismatch");
                            self.emit_error_at(err.clone(), leg.report_at_ms);
                        }
                    }
                    // E-VA: the virtual hold goes with it.
                    self.virtual_release_order(&order);
                }
                // RFC 568 阶段一：死亡事实（in-flight taker 被杀）喂配对簿。
                self.pair_on_order_event(&order.internal_key, Decimal::ZERO, true);
                let err = CoreError::new(CoreErrorCode::WouldCross, msg);
                tracing::error!(
                    order = %order.order_id,
                    reason = %err.message,
                    "inflight taker killed at execute_at (book no longer crosses)"
                );
                self.emit_error_at(err, leg.report_at_ms);
                self.emit_order(&order.order_id);
            }
        }
        self.inflight_takers = remaining;
    }

    /// Fill a resting maker order if the latest book crosses its limit.
    ///
    /// The fill is bounded by the crossing side's DEPTH, not by the order's own
    /// size (issue #183): a maker trades only against the volume that actually
    /// reaches its limit, so an order bigger than the book leaves the rest
    /// resting — partially filled — instead of pretending the whole size
    /// traded. The depth reading is the taker walk's own
    /// ([`crate::sim::Book::marketable_depth`]), so dry cannot hold two
    /// different ideas of how much is available.
    ///
    /// #464: a maker that crosses the book AT SUBMISSION is refused here, not
    /// filled. Live sends a post-only limit and the venue answers WouldCross
    /// (`map_sdk_err`, extensions/polymarket/src/venue.rs) — filling the same
    /// order at its own limit with a zero maker fee in dry handed the
    /// simulation maker economics for what live would have paid a taker fee
    /// to cross. The refusal routes through the SAME live machinery:
    /// `reject_live_result` releases the reservation, and the MakerThenTaker
    /// branch there chases at the book's real price (`escalation_guard` +
    /// `place_escalated`), so both modes converge on one path. A maker that
    /// crosses only LATER (rested first, then hit) is the honest maker fill
    /// and still fills below.
    pub(crate) fn try_maker_fill(&mut self, id: &str, now_ms: i64) {
        let Some(order) = self.ome.get(id).cloned() else {
            return;
        };
        if !order.status.is_live() || order.filled_size >= order.size {
            return;
        }
        let Some(book) = self.books.get(&order.token_id) else {
            return;
        };
        // #464 (see above): the venue would have refused the resting order —
        // post-only may not cross. Only the SUBMISSION instant is gated, so a
        // maker that rested and is hit by a later tick keeps its fill path
        // untouched (bit-for-bit for every order that did not cross on POST).
        // CLOSE intents are exempt: live refuses their POST too (the
        // WouldCross escalation branch is entry-only), so the honest mirror
        // of live is the exit runner's own reject→backoff→retry loop, not a
        // dry refusal that would strand the position with no closer at all.
        //
        // This gate is venue parity and runs BEFORE the #862 fill rule: the
        // venue refuses a POST that would cross whatever fill rule the replay
        // runs — a trade-through model must not turn a refused POST into a
        // silently resting order. The refusal condition is the venue's own
        // crossing check (`Book::crosses`), not the fill rule below.
        if order.submitted_at_ms == now_ms
            && book.crosses(&order)
            && !is_close_intent(&order.internal_key)
        {
            let side_word = if order.side == Side::Buy {
                "buy"
            } else {
                "sell"
            };
            self.reject_live_result(
                id,
                Some(CoreError::new(
                    CoreErrorCode::WouldCross,
                    format!(
                        "post-only order would cross: {side_word} {} @ {} (the venue refuses \
                         this POST; a MakerThenTaker entry escalates to taker on the same book)",
                        order.size, order.price
                    ),
                )),
                now_ms,
            )
            .ok();
            return;
        }
        let model = self.config.fill_model;
        let book_seq = self
            .book_snapshot_seq
            .get(&order.token_id)
            .copied()
            .unwrap_or(0);
        // Under strict TradeThrough + maker_latency_ms > 0, reject post-only
        // entries that arrive at the venue crossing the book after wire delay
        // (matching Polymarket/Kalshi post-only arrival physics).
        if model.maker_fill_rule == crate::sim::MakerFillRule::TradeThrough
            && model.maker_latency_ms > 0
            && order.filled_size <= Decimal::ZERO
            && !is_close_intent(&order.internal_key)
        {
            if now_ms < model.maker_eligible_at_ms(order.submitted_at_ms) {
                return;
            }
            if !self.maker_arrival_checked.contains(&order.order_id) {
                if self.maker_arrival_checked.len() > 512 {
                    self.maker_arrival_checked
                        .retain(|oid| self.ome.get(oid).is_some_and(|o| o.status.is_live()));
                }
                self.maker_arrival_checked.insert(order.order_id.clone());
                if book.crosses(&order) {
                    let side_word = if order.side == Side::Buy {
                        "buy"
                    } else {
                        "sell"
                    };
                    self.reject_live_result(
                        id,
                        Some(CoreError::new(
                            CoreErrorCode::WouldCross,
                            format!(
                                "post-only order would cross on arrival after {}ms maker latency: {side_word} {} @ {}",
                                model.maker_latency_ms, order.size, order.price
                            ),
                        )),
                        now_ms,
                    )
                    .ok();
                    return;
                }
                // Just arrived and rested passively; wait for a subsequent book
                // tick to trade through our resting quote.
                return;
            }
        }
        // #862: the maker crossing rule is the fill model's, judged HERE and
        // nowhere else — `Touch` is the historic reach-the-limit fill,
        // `TradeThrough` waits for the market to go strictly through the
        // resting price (a touch says nothing about queue position).
        let crossed = match model.maker_fill_rule {
            crate::sim::MakerFillRule::Touch => book.crosses(&order),
            crate::sim::MakerFillRule::TradeThrough => book.trades_through(&order),
        };
        if !crossed {
            return;
        }
        // Prevent a resting maker from double-filling the exact same unchanged
        // book snapshot across multiple ticks before a fresh L2 update arrives.
        if book_seq > 0
            && self.maker_last_fill_book_seq.get(&order.order_id).copied() == Some(book_seq)
        {
            return;
        }
        // The size cap reads the same book through the same rule the fill
        // decision used (#862 follow-up): a maker the TradeThrough rule fires
        // on was pierced STRICTLY (best price strictly through the resting
        // price), so the volume it can trade against is the depth at that
        // strictly-pierced price — levels merely AT the resting price are a
        // touch the rule refuses, and counting them let a fill take MORE than
        // the pierced volume (the acceptance saw 50 shares fill against a
        // strictly-pierced depth of 1). Touch keeps the at-or-through depth
        // (`crosses` fills on the touch).
        let depth = match model.maker_fill_rule {
            crate::sim::MakerFillRule::Touch => book.marketable_depth(order.side, order.price),
            crate::sim::MakerFillRule::TradeThrough => {
                book.strict_trade_through_depth(order.side, order.price)
            }
        };
        // Fill model (P-1.2), identity by default so this path is unchanged:
        //  - latency: the order cannot be hit before the venue could have it;
        //  - fill probability: a crossing does not guarantee a fill (queue
        //    position) — a deterministic per-order draw keeps replays exact.
        if now_ms < model.maker_eligible_at_ms(order.submitted_at_ms) {
            return;
        }
        if !model.maker_fill_wins(&order.order_id) {
            return;
        }
        let remaining = (order.size - order.filled_size).max(Decimal::ZERO);
        let chunk = model.maker_fill_size(&order.order_id, remaining, depth);
        if chunk <= Decimal::ZERO {
            // The crossing side offers nothing to take: the order keeps resting.
            return;
        }
        // A maker still fills at its own resting limit (Node parity); only the
        // SIZE is bounded by the book. Each chunk is its own trade identity, so
        // a later chunk books on top of this one instead of revising it.
        let trade_id = format!("{id}:{now_ms}:{}", order.filled_size + chunk);
        if let Err(e) = self.authoritative_fill(id, &trade_id, chunk, order.price, true, now_ms) {
            // Through the one error slot like every other internal failure: a fill
            // the OME refuses is exactly the kind of thing an operator must see
            // (#180/#184 rather than a bare Event::Error).
            tracing::error!(order = id, error = %e, "maker fill could not be applied");
            self.emit_error_at(e, now_ms);
        } else if book_seq > 0 {
            if self.maker_last_fill_book_seq.len() > 512 {
                self.maker_last_fill_book_seq
                    .retain(|oid, _| self.ome.get(oid).is_some_and(|o| o.status.is_live()));
            }
            self.maker_last_fill_book_seq
                .insert(order.order_id, book_seq);
        }
    }
}
