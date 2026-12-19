use super::*;
use crate::service::intent_gate::IntentGate;

impl Core {
    // ── Orders ─────────────────────────────────────────────────────────────
    pub fn place(
        &mut self,
        req: OrderRequest,
        maker_timeout_ms: i64,
        now_ms: i64,
    ) -> CoreResult<(OrderId, OrderStatus)> {
        let outcome = self.place_inner(req, maker_timeout_ms, now_ms, true)?;
        Ok((outcome.order_id, outcome.status))
    }

    /// [`Core::place`] with the full outcome: the id, the status AND — when the
    /// kernel itself refused the leg after accepting it (a dry/read-only taker
    /// the book cannot fill) — the structured reason for that refusal.
    ///
    /// `orders.place` answers from this (#180) so a caller is never handed a
    /// bare `REJECTED`; everything in-tree keeps the tuple shape, which is what
    /// the strategy/engine paths use.
    pub fn place_outcome(
        &mut self,
        req: OrderRequest,
        maker_timeout_ms: i64,
        now_ms: i64,
    ) -> CoreResult<PlaceOutcome> {
        self.place_inner(req, maker_timeout_ms, now_ms, true)
    }

    /// Submit a leg that COMPLETES an already-open position rather than starting
    /// a new one — the maker→taker escalation of the same entry.
    ///
    /// The entry gates (`can_open`, breaker) exist to stop a SECOND position on
    /// an asset. When the maker leg filled only partially, the position already
    /// exists, so `can_open` rejects the escalated remainder with "Already in
    /// {asset}" and the leg is silently dropped: the venue-driven partial fill
    /// stays half-filled forever. A LIVE-only defect — dry maker fills are always
    /// full fills. The risk gate still applies to the escalated notional.
    pub(crate) fn place_escalated(
        &mut self,
        req: OrderRequest,
        now_ms: i64,
    ) -> CoreResult<(OrderId, OrderStatus)> {
        let outcome = self.place_inner(req, 0, now_ms, false)?;
        Ok((outcome.order_id, outcome.status))
    }

    /// Every refusal this kernel makes about an order funnels through here, so
    /// the one error slot (#180) is updated whichever gate said no — and so the
    /// slot can never be skipped because one path forgot to record.
    pub(crate) fn place_inner(
        &mut self,
        req: OrderRequest,
        maker_timeout_ms: i64,
        now_ms: i64,
        entry_gates: bool,
    ) -> CoreResult<PlaceOutcome> {
        let outcome = self.place_gated(req, maker_timeout_ms, now_ms, entry_gates);
        if let Err(e) = &outcome {
            self.note_error(e, now_ms);
        }
        // Replay fast path: a placed order is a live order — the escalation
        // sweep and the audit input changed.
        if outcome.is_ok() && self.replay_sched() {
            self.fast_path.fast_orders_dirty = true;
        }
        outcome
    }

    /// E28 (§9.2, G5): a CLOSE is inventory-bound — the open position for a
    /// token belongs to exactly one account, and a close order naming another
    /// account would settle money into a book that never paid for the shares.
    /// Refused, never re-routed: re-routing would be the implicit-ledger
    /// accident (§9.3) under a different name. Opens are unaffected (a BUY
    /// commits its own book's cash); an exit for a token with NO open
    /// position anywhere passes here and is handled by the fill projection
    /// as before. The judgment is per-account first: the REQUEST'S OWN
    /// account holding the token is the legitimate close (the fill lands on
    /// that account's row); the refusal fires only when the request names an
    /// account that holds NOTHING while the token sits in a SIBLING book —
    /// that order would settle into the wrong book.
    pub(crate) fn refuse_cross_account_close(&self, req: &OrderRequest) -> CoreResult<()> {
        if req.side != Side::Sell || !crate::risk::is_close_intent(&req.internal_key) {
            return Ok(());
        }
        let own = self
            .positions
            .open_positions()
            .iter()
            .any(|p| p.token_id == req.token_id && p.account_id == req.account_id);
        if own {
            return Ok(());
        }
        if let Some(p) = self
            .positions
            .open_positions()
            .iter()
            .find(|p| p.token_id == req.token_id)
        {
            return Err(CoreError::new(
                CoreErrorCode::InvalidParams,
                format!(
                    "cross-account close refused: position {} on token {} belongs to \
                     account `{}`, the order names `{}`",
                    p.id, p.token_id, p.account_id, req.account_id
                ),
            ));
        }
        Ok(())
    }

    /// Account↔venue binding (first batch): an order whose token belongs to a
    /// DIFFERENT venue's live round market than the account is pinned to is
    /// refused, naming both venues. Untagged on either side passes — an
    /// unbound account (`venue == ""`, the zero-config default) trades
    /// anywhere, and an order whose token belongs to no labelled market (the
    /// engine down, a legacy corpus) carries no venue evidence to judge. The
    /// venue read is the ORDER'S EXECUTION VENUE (`execution_venue_of`):
    /// a shared token carries one row per venue, and judging on a token-only
    /// read alone would refuse on the ambiguity (or pick the wrong row) —
    /// the account's binding names its own row, the same admission blindness
    /// the engine's `scope_admits_token` resolves.
    pub(crate) fn refuse_cross_venue_order(&self, req: &OrderRequest) -> CoreResult<()> {
        let Some(account) = self.accounts.account(&req.account_id) else {
            // Unknown accounts are refused by the ledger lookup right after;
            // nothing venue-shaped to check here.
            return Ok(());
        };
        let bound = account.venue.as_str();
        if bound.is_empty() {
            return Ok(());
        }
        let token_venue = self.execution_venue_of(req.account_id.as_str(), &req.token_id);
        if token_venue.is_empty() || token_venue == bound {
            return Ok(());
        }
        Err(CoreError::new(
            CoreErrorCode::InvalidParams,
            format!(
                "cross-venue order refused: account `{}` is bound to venue `{bound}` but the \
                 order's token {} belongs to venue `{token_venue}`",
                req.account_id, req.token_id
            ),
        ))
    }

    /// The account's SUBSCRIBED round-duration families — the set of
    /// (venue, duration_sec) pairs this account is allowed to trade — as the
    /// admission gate sees it. THIS PR (B1c) the account book carries no
    /// subscription field (pre-B1d env rows have no rounds key; B1d adds it),
    /// so the set is EMPTY for every account: an empty set means "no declared
    /// restriction", and the gate admits everything — today's behaviour,
    /// byte-identical. B1d assembles the real set here (the comment above the
    /// return is the single seam); hot management (subscribe/unsubscribe at
    /// runtime) lands in B2.
    pub(crate) fn account_duration_subscriptions(
        &self,
        account_id: &AccountId,
    ) -> HashSet<(String, i64)> {
        // Test override first (the gate's teeth must stay constructible
        // without a config surface).
        #[cfg(test)]
        if let Some(subs) = &self.test_duration_subscriptions {
            return subs.clone();
        }
        // B1d 装配：真订阅集 = 账户族声明 rounds × venue 绑定。每个声明的
        // duration 与该账户绑定的 venue 组成一对；未绑 venue（空）账户的
        // 声明作用于所有 venue —— 一行 duration 膨胀为当前 live 市场里该
        // duration 的每个 venue（抖动的 venue 集合由 live 市场承载，声明
        // 本身保持 venue 无关）。空 rounds = 未声明任何限制 ⇒ 空表 ⇒ 门
        // 全放行（回放/单族部署的逐字节不变量）。热管理（增族/移族）
        // 落在 B2。
        let Some(account) = self.accounts.account(account_id) else {
            return HashSet::new();
        };
        if account.rounds.is_empty() {
            return HashSet::new();
        }
        let bound_venue = account.venue.as_str();
        let mut out = HashSet::new();
        if !bound_venue.is_empty() {
            for &dur in &account.rounds {
                out.insert((bound_venue.to_string(), dur));
            }
            return out;
        }
        // Unbound: the declaration speaks for every venue the live book
        // currently labels with each declared duration. A venue with no
        // live market at that duration gets no pair — nothing to admit
        // there anyway.
        if let Some(e) = self.engine.as_ref() {
            for m in e.scanner().markets() {
                if m.round_duration_sec > 0 && account.rounds.contains(&m.round_duration_sec) {
                    out.insert((m.venue.clone(), m.round_duration_sec));
                }
            }
        }
        out
    }

    /// Duration-family admission gate (B1c): an order whose (venue, duration)
    /// family is NOT in the account's subscribed family set is refused with
    /// the AccountLimit vocabulary — the same admission dimension family as
    /// `refuse_cross_venue_order` (which binds the venue axis; this binds the
    /// duration axis on top), NOT a new public contract hop (#559/#568's
    /// untouched list is about new hops, not about extending the account
    /// admission chain's existing dimensions).
    ///
    /// Exemptions copy the frozen-gate precedent (the #174 hatch):
    ///  - CLOSE intents always pass — a position admitted when the family was
    ///    subscribed must never be trapped by a later unsubscribe;
    ///  - an account with NO declared family set (the zero-config / pre-B1d
    ///    shape, and today's always-shape) admits everything — an empty set
    ///    is "no restriction declared", not "subscribed to nothing";
    ///  - an order whose token belongs to no labelled live market (the engine
    ///    down, a legacy corpus) carries no family evidence to judge, so it
    ///    passes — whatever refuses it must be another gate with its own
    ///    reason (same stance the venue guard takes for untagged tokens).
    ///
    /// Placement: the `place_gated` chain calls this right AFTER
    /// `refuse_cross_venue_order` and BEFORE the risk/equity gates, so a
    /// family refusal surfaces before notional is reserved against the
    /// ledger. The call convention, the order and the semantics of every
    /// existing gate are untouched.
    pub(crate) fn refuse_unsubscribed_duration(&self, req: &OrderRequest) -> CoreResult<()> {
        // The #174 hatch: closing intents are never family-gated.
        if crate::risk::is_close_intent(&req.internal_key) {
            return Ok(());
        }
        let subs = self.account_duration_subscriptions(&req.account_id);
        if subs.is_empty() {
            // No declared subscription set ⇒ no restriction ⇒ admit. Today's
            // behaviour for every account until B1d wires the real set.
            return Ok(());
        }
        // The venue read is the ORDER'S EXECUTION VENUE: a shared token
        // carries one row per venue, and the placing account's binding names
        // its own row — a token-only read could not pick between the
        // candidates (the same blindness the venue guard above sheds).
        let token_venue = self.execution_venue_of(req.account_id.as_str(), &req.token_id);
        if token_venue.is_empty() {
            // No labelled market, no family evidence — same stance as the
            // venue guard's untagged-token pass.
            return Ok(());
        }
        let duration = self.duration_of_token_for_admission_on_venue(&token_venue, &req.token_id);
        if subs.contains(&(token_venue.clone(), duration)) {
            return Ok(());
        }
        Err(CoreError::new(
            CoreErrorCode::AccountLimit,
            format!(
                "unsubscribed round family: account `{}` has no (venue, duration) subscription \
                 for (`{token_venue}`, {duration}s) — order's token {} refused (close intents \
                 are exempt)",
                req.account_id, req.token_id
            ),
        ))
    }

    /// Align order size to integer shares for venues whose executors truncate
    /// fractional shares before submission, preventing reservation/fill drift.
    pub(crate) fn align_order_size_for_venue(&self, req: &mut OrderRequest) -> CoreResult<()> {
        let exec_venue = self.execution_venue_of(req.account_id.as_str(), &req.token_id);
        let venue = if !exec_venue.is_empty() {
            exec_venue
        } else {
            self.accounts
                .account(&req.account_id)
                .map(|a| a.venue.clone())
                .unwrap_or_default()
        };
        if matches!(venue.as_str(), "polysimulator" | "kalshi") {
            let truncated = req.size.trunc();
            if truncated < Decimal::ONE {
                return Err(CoreError::new(
                    CoreErrorCode::InvalidParams,
                    format!(
                        "order size {} rounds to zero on integer-share venue {venue}",
                        req.size
                    ),
                ));
            }
            req.size = truncated;
        }
        Ok(())
    }

    /// The round-length family a token's market declares on `venue`, in seconds,
    /// as the admission gate reads it. Resolves the venue-qualified dual-key row
    /// first so shared-token `feed_source` consumers (e.g. `polysimulator`
    /// sharing token ids with `polymarket` under RFC-661 M1) read their own
    /// row's duration instead of hitting token-only ambiguity (`0s`).
    pub(crate) fn duration_of_token_for_admission_on_venue(
        &self,
        venue: &str,
        token_id: &str,
    ) -> i64 {
        self.engine
            .as_ref()
            .and_then(|e| {
                (!venue.is_empty())
                    .then(|| e.market_for_token_on_venue(venue, token_id))
                    .flatten()
                    .or_else(|| e.market_for_token(token_id))
            })
            .map(|m| m.round_duration_sec)
            .unwrap_or(0)
    }

    /// Test seam for the B1c gate's teeth: stages a subscription set that
    /// [`Self::account_duration_subscriptions`] returns for every account.
    /// The real per-account assembly is B1d's (the Account struct gains its
    /// rounds field there); this override exists so the gate's two verdicts
    /// (subscribed / unsubscribed) are provable TODAY, red-green, before any
    /// config surface exists. Never compiled outside tests — production reads
    /// the constant empty set.
    #[cfg(test)]
    pub(crate) fn stage_duration_subscriptions_for_test(&mut self, subs: HashSet<(String, i64)>) {
        self.test_duration_subscriptions = Some(subs);
    }

    /// #774 test seam: stage a fill that reaches the OME after the escalation
    /// sweep has taken its `size - filled_size` snapshot, but before it cancels
    /// the maker — the venue-race window the sweep's fresh re-read exists for.
    /// A single-threaded unit test has no interleaving point there, so the
    /// staged fill is applied at that seam by `run_escalation_sweep`. Never
    /// compiled outside tests.
    #[cfg(test)]
    pub(crate) fn stage_escalation_snapshot_fill_for_test(&mut self, fill: Fill) {
        self.test_escalation_snapshot_fill = Some(fill);
    }

    pub(crate) fn refuse_maintenance_entry(
        &self,
        req: &OrderRequest,
        now_ms: i64,
    ) -> CoreResult<()> {
        if req.side == Side::Buy
            && !crate::risk::is_close_intent(&req.internal_key)
            && let Some(reason) = self.maintenance_guard.blocks_new_entries(now_ms)
        {
            return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
        }
        Ok(())
    }

    pub(crate) fn place_gated(
        &mut self,
        mut req: OrderRequest,
        maker_timeout_ms: i64,
        now_ms: i64,
        entry_gates: bool,
    ) -> CoreResult<PlaceOutcome> {
        // #177 second layer, first enforcement point: a read-only core does not
        // EXECUTE, and execution starts here. Refusing before `reserve` /
        // `ome.submit` is what keeps read-only free of side effects — an order
        // registered and then rejected would still write a row into the shared
        // order log (a persistent write in the very mode that must not write),
        // and an engine-driven intent in read-only mode would do that every
        // tick. The IPC gate refuses these verbs already; this guard is the
        // kernel-side fact for callers that never pass the gate (the strategy
        // engine's `Core::place`, an in-process embedder).
        if self.config.mode.readonly() {
            return Err(CoreError::new(
                CoreErrorCode::ReadOnlyNoExecution,
                "read-only core refuses execution: no order is registered, no \
                 simulated fill is booked and no position is opened",
            ));
        }
        let is_hedge_exit = req.side == Side::Buy
            && (req.internal_key.starts_with("exit-hedge:")
                || req.internal_key.starts_with("exit-hedge-maker:")
                || req.internal_key.starts_with("exit-hedge-escape:"));
        let is_hedge_taker_rescue = self.is_hedge_taker_rescue(&req) || is_hedge_exit;
        // Scheduled venue maintenance-window guard: block new opening BUY
        // entries during PreDrain / InWindow / PostCooldown; exits (SELL /
        // close intents) and hedge taker rescues are never blocked.
        if entry_gates && !is_hedge_taker_rescue {
            self.refuse_maintenance_entry(&req, now_ms)?;
        }
        // Microstructure Toxicity Guard & Latency Decay Penalty (Dec 14 CLOB
        // anti-bagholder defense): opening BUY entries only — closes and
        // market-neutral pair collectors (`pair_*` / `atomic_batch`) are NEVER
        // blocked here.
        let is_pair_strategy = req.strategy.starts_with("pair_")
            || self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_atomic_batch(&req.strategy));
        if entry_gates
            && req.side == Side::Buy
            && !crate::risk::is_close_intent(&req.internal_key)
            && !is_pair_strategy
            && let Some(book) = self.books.get(&req.token_id)
        {
            // 1) Toxicity Guard: if best-ask sell-wall depth surged >= 10x in
            //    one tick, treat as toxic flow dumping into bids and refuse.
            if let Some(ratio) = book.ask_surge_ratio()
                && ratio >= Decimal::from(10)
            {
                let msg = format!(
                    "toxic_flow_ask_surge: best-ask depth jumped {ratio:.1}x on {} (strategy {}) — refusing opening buy",
                    req.token_id, req.strategy
                );
                self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                    level: blitzkrieg_market_api::AlertLevel::Warn,
                    event_type: blitzkrieg_market_api::AlertEventType::SlippageRejected,
                    account_id: Some(req.account_id.as_str().to_string()),
                    venue: None,
                    message: msg.clone(),
                    timestamp_ms: now_ms,
                });
                return Err(CoreError::new(CoreErrorCode::WouldCross, msg));
            }
            // 2) Latency Decay Penalty (Taker BUY only): deduct EW-RLS expected
            //    adverse drift for this host's P90 delay; refuse if net crossing
            //    price exceeds limit. Passive Maker BUY orders always rest
            //    strictly below best_ask by design and must never be evaluated
            //    against a taker crossing condition.
            if req.mode == FillPolicy::Taker {
                let decay_bps = self.shadow_evolution.latency_edge_buffer_bps();
                if decay_bps > Decimal::ZERO
                    && let Some(best_ask) = book.best_ask()
                    && best_ask > Decimal::ZERO
                {
                    let drift = best_ask * decay_bps / Decimal::from(10_000u32);
                    if best_ask + drift > req.price {
                        return Err(CoreError::new(
                            CoreErrorCode::WouldCross,
                            format!(
                                "latency_decay_negative_edge: best_ask {best_ask} + P90 decay {drift:.4} ({decay_bps} bps) > buy limit {} (strategy {})",
                                req.price, req.strategy
                            ),
                        ));
                    }
                }
            }
        }
        // Entry-only adverse slippage guard: reject entries whose limit pays
        // worse than live top-of-book beyond `max_slippage_tolerance` (BUY
        // above best_ask, SELL below best_bid). Passive Maker quotes placed
        // inside or behind the spread are favorable pricing, not adverse
        // slippage. Exits and risk stop-losses are NEVER blocked here. A
        // missing or empty opposite side of the book also fails closed.
        if entry_gates
            && !is_hedge_taker_rescue
            && !crate::risk::is_close_intent(&req.internal_key)
            && self.config.max_slippage_tolerance > Decimal::ZERO
        {
            let ref_price = self
                .books
                .get(&req.token_id)
                .and_then(|book| match req.side {
                    Side::Buy => book.best_ask(),
                    Side::Sell => book.best_bid(),
                });
            match ref_price {
                Some(book_price) => {
                    let slippage = match req.side {
                        Side::Buy => (req.price - book_price).max(Decimal::ZERO),
                        Side::Sell => (book_price - req.price).max(Decimal::ZERO),
                    };
                    if slippage > self.config.max_slippage_tolerance {
                        let msg = format!(
                            "entry slippage guard rejected {} ({:?}): order_price={} book_price={} diff={} > max={}",
                            req.token_id,
                            req.side,
                            req.price,
                            book_price,
                            slippage,
                            self.config.max_slippage_tolerance
                        );
                        self.emit_alert(blitzkrieg_market_api::SystemAlertEvent {
                            level: blitzkrieg_market_api::AlertLevel::Warn,
                            event_type: blitzkrieg_market_api::AlertEventType::SlippageRejected,
                            account_id: Some(req.account_id.as_str().to_string()),
                            venue: None,
                            message: msg.clone(),
                            timestamp_ms: now_ms,
                        });
                        return Err(CoreError::new(CoreErrorCode::RiskRejected, msg));
                    }
                }
                None => {
                    let msg = format!(
                        "entry slippage guard rejected {} ({:?}): missing or empty opposite book",
                        req.token_id, req.side
                    );
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, msg));
                }
            }
        }
        // An intent the venue just refused waits out its backoff locally —
        // re-POSTing at full tick rate is exactly the rejection storm this
        // guards against. Manual attempts are only paused while the backoff
        // window is running (≤ 30s), never permanently abandoned.
        if !is_hedge_taker_rescue
            && let Some(cd) = self.place_cooldowns.get(&req.internal_key)
            && now_ms < cd.next_ok_ms
        {
            return Err(crate::model::CoreError::new(
                blitzkrieg_market_api::CoreErrorCode::RiskRejected,
                format!(
                    "intent {} in rejection cooldown ({}ms left): {}",
                    req.internal_key,
                    cd.next_ok_ms - now_ms,
                    cd.last_error
                ),
            ));
        }
        // E28 Gate 2 (§9.1): the account's posture gates the place BEFORE the
        // risk gates consult equity — only `Active` places new entries; closes
        // pass every posture except `ReadOnly` (a freeze must never trap a
        // position). This is the submission-path enforcement point; the
        // arbitration pipeline carries the same check earlier for strategy
        // intents (defense in depth, one vocabulary: ACCOUNT_LIMIT).
        // Gate 2: runtime account gate (single verb). Config posture is derived
        // into AccountGates at boot and on every config write
        // (`reconcile_config_gate_for`); `account_gate_permits` is the sole
        // entry enforcement.
        if !is_hedge_taker_rescue {
            self.account_gate_permits(&req, now_ms)?;
        }
        // G5: a close settles into the book that PAID for the shares — a
        // close order naming another account is refused, never re-routed.
        self.refuse_cross_account_close(&req)?;
        // Account↔venue binding (first batch): an account pinned to venue V
        // may not trade a token that belongs to venue W's round market —
        // money must not leave through a book that was never wired to that
        // venue. Unbound accounts (venue == "") and orders whose token
        // belongs to no labelled live market pass untouched, so the 0.2
        // single-plugin behaviour is bit-identical. The account.switch
        // linkage (switching accounts switching the default plugin) is left
        // for the next batch — the "switch" semantics (session vs process
        // level) are still ambiguous and must not be guessed here.
        self.refuse_cross_venue_order(&req)?;
        // Duration-family admission (B1c): the same account-admission chain
        // extended to the (venue, duration) axis — an order of a round-length
        // family the account has not subscribed is refused (AccountLimit),
        // closes exempt. Until B1d wires the real subscription set no account
        // declares one, so this admits everything today — the hook is placed
        // now, in position, and takes its teeth from B1d's assembly.
        self.refuse_unsubscribed_duration(&req)?;
        self.align_order_size_for_venue(&mut req)?;
        // #202: the equity-relative per-order cap is a percentage of the account
        // AT SUBMISSION, so the gate is handed the live balance rather than a
        // remembered copy of it. E28: the account is the one the request names —
        // an unknown account is refused, never implicitly created.
        self.risk.check_with_equity_exempt(
            &req,
            self.accounts.ledger_of(&req.account_id)?.balance(),
            is_hedge_taker_rescue,
        )?;
        // #461 Fix 2/4: the systemic nine judge EVERY opening entry here —
        // manual `orders.place` included (hedge taker rescues are exempt).
        if req.side == Side::Buy {
            let account_limits = self.risk.account_limits(req.account_id.as_str());
            if !is_hedge_taker_rescue && account_limits.any_armed() {
                // issue #983: systemic limits are per-account only — no
                // process-wide facts needed.
                // The bound stop is the discipline that will ACTUALLY fire:
                // a hold-to-settlement strategy's ladder walks the wide
                // containment width, so the cap judges on that number too
                // (the same doctrine the PHYSICS projection binds).
                //
                // issue #963: the ordinary path sizes against the WIDEST stop
                // the ramp ever produces (`time_left >= start` → the base —
                // what a fresh position's stop actually IS,
                // `decide_exit_verdict`), not the tightest. Passing 0 here
                // used to size against the 10% floor while the ladder
                // enforced the 12% base for the position's first minutes — a
                // 1.2× hole in the one hard limit the operator names. The
                // ramp only TIGHTENS with time held, so the base is the
                // always-safe worst case for any entry instant.
                let holder = self
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.strategy_holds_to_settlement(&req.strategy));
                // Use the same `time_left_sec` the arbitration pipeline used (from
                // `engine.last_time_left_sec()`), so the submission gate's shrink
                // matches the pipeline's audit. Passing `i64::MAX` here always
                // resolves to the base stop %, while the pipeline may tighten the
                // stop when `time_left_sec < stop_tighten_start_sec` — that split
                // made `place_gated` re-shrink an already-shrunk entry, so the
                // audit's `approved` no longer matched the placed order's `size`.
                let time_left_sec = self
                    .engine
                    .as_ref()
                    .map(|e| e.last_time_left_sec())
                    .unwrap_or(i64::MAX);
                let exit_cfg = self.exit_config_for(&req.account_id);
                let bound_stop_pct = if is_pair_strategy {
                    Decimal::ZERO
                } else if holder {
                    crate::exit_policy::holder_effective_stop_pct(time_left_sec, &exit_cfg)
                } else {
                    crate::exit_policy::effective_stop_pct(
                        exit_cfg.stop_loss_pct,
                        time_left_sec,
                        &exit_cfg,
                    )
                };
                match crate::risk::limits::judge_entry_account(
                    account_limits,
                    req.price,
                    req.size,
                    bound_stop_pct,
                ) {
                    crate::risk::limits::EntryJudgment::Pass => {}
                    crate::risk::limits::EntryJudgment::Reduce { approved, limit } => {
                        tracing::info!(
                            strategy = %req.strategy,
                            requested = %req.size,
                            approved = %approved,
                            limit,
                            "systemic: entry shrunk at the submission gate"
                        );
                        req.size = approved;
                        self.align_order_size_for_venue(&mut req)?;
                    }
                    crate::risk::limits::EntryJudgment::Reject { detail, .. } => {
                        return Err(CoreError::new(CoreErrorCode::RiskRejected, detail));
                    }
                }
            }
            // Issue 1140: market_decl vs account grid conflict — a market that
            // declares a duration family different from the account's anchor
            // grid (`ACCOUNT_<ID>_ROUND_DURATION_SEC`, explicitly set) must not
            // be entered. This prevents the grid pollution that caused #1139's
            // losses (config said 15m, execution traded 5m). Only applies when
            // the account has an explicit anchor; falling back to the default
            // grid is not a conflict — the market's declaration is used for
            // the family stamp (B1b three-state). Reject with both values so
            // the operator can see the mismatch.
            if req.side == Side::Buy
                && let Some(engine) = self.engine.as_ref()
                && let Some(market) =
                    engine.market_for_account_token(req.account_id.as_str(), &req.token_id)
                && let market_decl = market.round_duration_sec
                && market_decl > 0
                && let Some(account_grid) = self
                    .config
                    .account_round_durations
                    .get(req.account_id.as_str())
                && *account_grid > 0
                && market_decl != *account_grid
            {
                // Cross-venue arb spans two leg accounts that may anchor on
                // different round durations (e.g. polymarket 300s + kalshi 900s).
                // Admit the leg when it is a configured atomic cross-venue arb
                // leg and the market's duration matches the shared arb duration
                // (or legacy partner leg's grid).
                let arb_partner_grid_ok = engine.strategy_atomic_batch(&req.strategy)
                    && self.arb_leg_config.as_ref().is_some_and(|arb| {
                        let acct = req.account_id.as_str();
                        arb.leg_account_for_venue(&market.venue) == Some(acct)
                            && (arb.round_duration_sec == Some(market_decl) || {
                                let partner = if acct == arb.leg_a_account.trim() {
                                    arb.leg_b_account.trim()
                                } else {
                                    arb.leg_a_account.trim()
                                };
                                let partner_grid = self.account_round_duration(partner);
                                partner_grid == market_decl
                            })
                    });
                if !arb_partner_grid_ok {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "round duration conflict: market `{}` declares {market_decl}s \
                             but account `{}` anchors on {account_grid}s — \
                             refuse entry (fail-closed: align the account's \
                             ACCOUNT_<ID>_ROUND_DURATION_SEC with the market's family)",
                            req.token_id,
                            req.account_id,
                            account_grid = *account_grid
                        ),
                    ));
                }
            }
        }

        // Entry gates apply to opening BUY orders only; exits (SELL) and
        // synthetic hedge-exit BUYs (`exit-hedge:`) are never blocked by
        // capacity, breaker, or cooldowns.
        let mut fv_prob_for_calib: Option<Decimal> = None;
        if entry_gates && req.side == Side::Buy && !is_hedge_exit {
            // A failing accounting audit blocks NEW entries for the affected
            // account (issue #189, multi-account audit fix). Exits (SELL) are
            // never blocked so a drifted ledger never traps a position.
            self.audit_entry_gate_for(&req.account_id)?;
            // Market-Making Phase 0 shadow-only fail-closed gate: block opening
            // BUY entries for `StrategyCategory::MarketMaking` strategies (e.g.
            // `passive_market_maker`) on live cores and engine-driven dry cores
            // until Slow-MM live entries are explicitly unlocked. Exits/closes
            // and historical replay backtests are never blocked here.
            if !crate::risk::is_close_intent(&req.internal_key)
                && (self.config.mode == Mode::Live || self.engine.is_some())
            {
                self.check_market_making_live_gate(&req)?;
            }
            // Adverse-selection ("falling knife") guard for high-probability
            // favorite Taker BUY entries: when a strategy submits a high-price
            // Taker BUY (>= 0.70) and the live mirrored book's best ask has
            // already collapsed >= 25% below the limit (e.g. intent 0.93 while
            // ask dropped to 0.33 or 0.06), crossing the book would buy a dead
            // outcome under the guise of "price improvement". Refuse with
            // WouldCross (does not count toward venue-reject freeze).
            // LIVE pre-flight ask-liquidity guard: if the live book has no
            // resting ask or the best ask is strictly above a Taker BUY limit,
            // a FAK/FOK order has zero executable counterparty — reject locally
            // without burning an API round-trip or triggering rejection storms.
            if self.config.mode == Mode::Live
                && req.mode == FillPolicy::Taker
                && let Some(book) = self.books.get(&req.token_id)
            {
                match book.best_ask() {
                    None => {
                        return Err(CoreError::new(
                            CoreErrorCode::WouldCross,
                            format!(
                                "no_ask_liquidity_at_limit: empty ask book for taker buy limit {} (strategy {}, token {})",
                                req.price, req.strategy, req.token_id
                            ),
                        ));
                    }
                    Some(best_ask) if best_ask <= Decimal::ZERO || best_ask > req.price => {
                        return Err(CoreError::new(
                            CoreErrorCode::WouldCross,
                            format!(
                                "no_ask_liquidity_at_limit: live best ask {best_ask} exceeds taker buy limit {} (strategy {}, token {})",
                                req.price, req.strategy, req.token_id
                            ),
                        ));
                    }
                    Some(_) => {
                        let (crosses, depth) = book.crossing_depth(Side::Buy, req.price);
                        if !crosses || depth <= Decimal::ZERO {
                            return Err(CoreError::new(
                                CoreErrorCode::WouldCross,
                                format!(
                                    "no_ask_liquidity_at_limit: zero executable ask depth at taker buy limit {} (strategy {}, token {})",
                                    req.price, req.strategy, req.token_id
                                ),
                            ));
                        }
                    }
                }
            }
            if !is_pair_strategy
                && req.mode == FillPolicy::Taker
                && req.price >= Decimal::new(80, 2)
                && let Some(book) = self.books.get(&req.token_id)
                && let Some(best_ask) = book.best_ask()
                && best_ask > Decimal::ZERO
                && best_ask <= req.price * Decimal::new(75, 2)
            {
                return Err(CoreError::new(
                    CoreErrorCode::WouldCross,
                    format!(
                        "adverse_book_collapse: live best ask {best_ask} dropped >25% below \
                         high-price taker buy limit {} (strategy {}, token {}) — refusing \
                         falling-knife entry",
                        req.price, req.strategy, req.token_id
                    ),
                ));
            }
            // KI-10: only the ORDER'S OWN strategy's streak can block it — a
            // losing leg no longer vetoes every other strategy's entries.
            // Exposure-reducing hedge taker rescues are exempt so a tripped
            // breaker never traps an already-open naked leg.
            if !is_hedge_taker_rescue && self.breaker.is_halted(&req.strategy, now_ms) {
                return Err(CoreError::new(
                    CoreErrorCode::RiskRejected,
                    format!(
                        "breaker active until {} for strategy {}",
                        self.breaker.halted_until_ms(&req.strategy),
                        req.strategy
                    ),
                ));
            }
            let account_breaker = crate::risk::limits::account_breaker_key(req.account_id.as_str());
            if !is_hedge_taker_rescue && self.breaker.is_halted(&account_breaker, now_ms) {
                return Err(CoreError::new(
                    CoreErrorCode::RiskRejected,
                    format!(
                        "breaker active until {} for account {}",
                        self.breaker.halted_until_ms(&account_breaker),
                        req.account_id.as_str()
                    ),
                ));
            }
            let direction = parse_direction(&req.direction);
            let is_hedge_req = crate::position::is_hedge_strategy(&req.strategy);
            if crate::service::is_hedge_cockpit_profile(&req.strategy)
                && !is_hedge_taker_rescue
                && !crate::risk::is_close_intent(&req.internal_key)
                && !self.hedge_config.enabled
            {
                return Err(CoreError::new(
                    CoreErrorCode::RiskRejected,
                    "hedge cockpit disabled",
                ));
            }
            // Hedge Market Regime Gate (live/dry and `--auto-route` replay):
            // blocks FRESH opening `pair_*` entries during macro stress,
            // TrendShock, single-asset 6s/30s/60s/180s/300s breakout, or
            // negative-EV speculative strangle quoting (`ask_up + ask_dn > 0.995`
            // or skewed `leg_price > 0.50`), while NEVER blocking gap-fill
            // completions (`is_naked_leg_requote`), taker rescues, merges, or exits.
            let live_or_auto_route = true;
            if live_or_auto_route
                && is_hedge_req
                && !is_hedge_taker_rescue
                && !self.is_naked_leg_requote(&req)
                && !crate::risk::is_close_intent(&req.internal_key)
            {
                if let Some(reason) = self
                    .hedge_regime_guard
                    .blocks_fresh_entry(&req.asset, now_ms)
                {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
                let live_ask = self.books.get(&req.token_id).and_then(|b| b.best_ask());
                let opp_ask = self
                    .engine
                    .as_ref()
                    .and_then(|e| e.market_for_token(&req.token_id))
                    .and_then(|m| {
                        let opp_tok = if m.up_token_id == req.token_id {
                            &m.down_token_id
                        } else {
                            &m.up_token_id
                        };
                        self.books.get(opp_tok).and_then(|b| b.best_ask())
                    });
                // True simultaneous dual-ask discount (`ask_up + ask_dn <= 0.995`)
                // applies to Taker cross-book entries only; passive Maker pair
                // quoting (`pair_*_5m_maker`) rests bids below the ask on normal
                // `1.00-1.02` books and is already governed by `max_pair_cost`
                // plus `blocks_fresh_entry` (TrendShock / breakout / book shock).
                let require_ask_discount = req.mode == FillPolicy::Taker
                    && self.spot_panic_guard.auto_route_enabled()
                    && self.hedge_config.regime_gate_enabled;
                if let Some(reason) = self.hedge_regime_guard.blocks_fresh_pair_ev(
                    &req.asset,
                    req.price,
                    live_ask,
                    opp_ask,
                    require_ask_discount,
                ) {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
            }
            // Serial single-asset pair lock (live/dry and `--auto-route` replay, tied to regime gate):
            // at most one non-arb, non-atomic-batch `pair_*` condition may be
            // actively resting or unpaired per account at any time, preventing
            // simultaneous multi-coin blowups from a single macro candle while
            // still allowing both legs of the same condition (UP + DOWN),
            // gap-fill/rescue orders, and declared atomic_batch strategies.
            let is_atomic_batch = self
                .engine
                .as_ref()
                .is_some_and(|e| e.strategy_atomic_batch(&req.strategy));
            if live_or_auto_route
                && self.hedge_config.regime_gate_enabled
                && is_hedge_req
                && !is_atomic_batch
                && req.strategy != crate::service::helpers::ARB_STRATEGY
                && !is_hedge_taker_rescue
                && !self.is_naked_leg_requote(&req)
                && !crate::risk::is_close_intent(&req.internal_key)
                && !req.condition_id.is_empty()
            {
                let busy_order_asset = self.ome.live_orders().into_iter().find_map(|o| {
                    (o.status.is_live()
                        && !o.cancel_requested
                        && o.side == Side::Buy
                        && o.account_id == req.account_id
                        && crate::position::is_hedge_strategy(&o.strategy)
                        && o.strategy != crate::service::helpers::ARB_STRATEGY
                        && !crate::risk::is_close_intent(&o.internal_key)
                        && !o.condition_id.is_empty()
                        && o.condition_id != req.condition_id)
                        .then(|| o.asset.clone())
                });
                if let Some(other_asset) = busy_order_asset {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "hedge_serial_pair_lock: {other_asset} 对冲挂单尚未配对完成，暂缓并发开仓 {}",
                            req.asset
                        ),
                    ));
                }
                let open_pos = self.positions.open_positions();
                let busy_unpaired_asset = open_pos.iter().find_map(|p| {
                    if (p.expires_at_ms > 0 && p.expires_at_ms <= now_ms)
                        || p.account_id != req.account_id
                        || !crate::position::is_hedge_strategy(&p.strategy)
                        || p.strategy == crate::service::helpers::ARB_STRATEGY
                        || p.condition_id.is_empty()
                        || p.condition_id == req.condition_id
                        || p.shares <= Decimal::ZERO
                    {
                        return None;
                    }
                    let opp_shares: Decimal = open_pos
                        .iter()
                        .filter(|other| {
                            other.account_id == p.account_id
                                && other.condition_id == p.condition_id
                                && other.direction != p.direction
                        })
                        .map(|other| other.shares)
                        .sum();
                    (p.shares != opp_shares).then(|| p.asset.clone())
                });
                if let Some(other_asset) = busy_unpaired_asset {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "hedge_serial_pair_lock: {other_asset} 存在未配平单腿，暂缓并发开仓 {}",
                            req.asset
                        ),
                    ));
                }
            }
            if is_hedge_req
                && !is_hedge_taker_rescue
                && req.strategy != crate::service::helpers::ARB_STRATEGY
                && self.hedge_config.max_order_notional_usd > Decimal::ZERO
            {
                let order_notional = req.price * req.size;
                if order_notional > self.hedge_config.max_order_notional_usd {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "hedge order notional {order_notional} > max {}",
                            self.hedge_config.max_order_notional_usd
                        ),
                    ));
                }
            }
            if is_hedge_req && !is_hedge_taker_rescue && self.hedge_config.max_positions > 0 {
                let hedge_live = self
                    .positions
                    .open_positions()
                    .iter()
                    .filter(|p| {
                        p.expires_at_ms > now_ms
                            && p.account_id == req.account_id
                            && crate::position::is_hedge_strategy(&p.strategy)
                    })
                    .count();
                if hedge_live >= self.hedge_config.max_positions {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!("hedge max positions ({})", self.hedge_config.max_positions),
                    ));
                }
            }
            if is_hedge_req
                && !is_hedge_taker_rescue
                && self.hedge_config.max_positions_per_asset > 0
            {
                let hedge_asset_live = self
                    .positions
                    .open_positions()
                    .iter()
                    .filter(|p| {
                        p.expires_at_ms > now_ms
                            && p.account_id == req.account_id
                            && p.asset == req.asset
                            && crate::position::is_hedge_strategy(&p.strategy)
                    })
                    .count();
                if hedge_asset_live >= self.hedge_config.max_positions_per_asset as usize {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!("Already in {}", req.asset),
                    ));
                }
            }
            if let Err(reason) = self.positions.can_open_for_strategy(
                req.account_id.as_str(),
                Some(&req.strategy),
                Some(&req.asset),
                Some(direction),
                now_ms,
            ) {
                // PAIR-COMPLETION exemption (hold-to-settlement strategies
                // only): the one-position-per-asset / max-positions gate would
                // reject the second leg or partial-fill remainder of a complete
                // set, but UP + DOWN of the SAME condition is market-neutral —
                // the pair pays $1 at settlement regardless of the outcome, so
                // it is not a doubling of exposure.
                let pair_completion = (reason.starts_with("Already in")
                    || reason.starts_with("Max positions"))
                    && (is_pair_strategy
                        || self
                            .engine
                            .as_ref()
                            .is_some_and(|e| e.strategy_holds_to_settlement(&req.strategy)))
                    && (self.is_naked_leg_requote(&req)
                        || self.positions.open_positions().iter().any(|p| {
                            p.asset == req.asset
                                && p.condition_id == req.condition_id
                                && p.strategy == req.strategy
                                && (p.direction != direction || p.shares < req.size)
                        }));
                if !pair_completion {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
                tracing::info!(
                    strategy = %req.strategy,
                    asset = %req.asset,
                    direction = req.direction,
                    "pair-completion entry allowed past capacity gate (hold-to-settlement)"
                );
            }
            // Same-direction per-round correlation cap: prevents multiple
            // directional strategies from stacking 3–4 correlated BTC/ETH/SOL/XRP
            // bets in the same direction within one 5m/15m round. Market-neutral
            // pair collectors, pair-completion legs, atomic cross-venue arb legs,
            // and manual `operator` orders are exempt from rejection.
            let is_operator_manual = req.strategy.eq_ignore_ascii_case("operator");
            let is_pair_collector = |strategy: &str| -> bool {
                crate::position::is_hedge_strategy(strategy)
                    || crate::risk::bulkhead::StrategyCategory::classify(strategy)
                        == crate::risk::bulkhead::StrategyCategory::MarketMaking
                    || self
                        .engine
                        .as_ref()
                        .is_some_and(|e| e.strategy_atomic_batch(strategy))
            };
            let is_pair_or_arb = is_pair_collector(&req.strategy)
                || self.engine.as_ref().is_some_and(|e| {
                    e.strategy_holds_to_settlement(&req.strategy)
                        && (self.positions.open_positions().iter().any(|p| {
                            p.asset == req.asset
                                && p.condition_id == req.condition_id
                                && p.strategy == req.strategy
                                && p.direction != direction
                        }) || self.ome.live_orders().into_iter().any(|o| {
                            o.side == Side::Buy
                                && o.status.is_live()
                                && o.asset == req.asset
                                && o.condition_id == req.condition_id
                                && o.strategy == req.strategy
                                && parse_direction(&o.direction) != direction
                        }))
                });
            let same_dir_cap = self.config.positions.max_same_direction_per_round;
            if same_dir_cap > 0 && !is_pair_or_arb && !is_operator_manual {
                let target_slot = if req.round_slot > 0 {
                    req.round_slot
                } else {
                    self.books_round_slot(&req.token_id).unwrap_or(0)
                };
                let req_dur_sec =
                    self.round_family_of_token(req.account_id.as_str(), &req.token_id);
                let req_dur_ms = req_dur_sec.max(1).saturating_mul(1_000);
                let slot_window_ms = |slot: i64, dur_ms: i64| -> (i64, i64) {
                    if slot >= 1_000_000_000 {
                        let start = slot.saturating_mul(1_000);
                        (start, start.saturating_add(dur_ms))
                    } else {
                        let start = slot.saturating_mul(dur_ms);
                        (start, start.saturating_add(dur_ms))
                    }
                };
                let (req_start_ms, req_end_ms) = if target_slot > 0 {
                    slot_window_ms(target_slot, req_dur_ms)
                } else {
                    (now_ms, now_ms.saturating_add(req_dur_ms))
                };
                // Count same-slot AND strictly time-overlapping cross-horizon
                // exposure (e.g. concurrent 5m + 15m + 1h same-direction crypto
                // bets) while allowing consecutive non-overlapping next rounds.
                let windows_overlap =
                    |other_slot: i64, other_end_ms: i64, other_dur_ms: i64| -> bool {
                        if target_slot == 0 || other_slot == 0 || other_slot == target_slot {
                            return true;
                        }
                        let (other_start, other_end) = if other_end_ms > 0 {
                            let start = if other_slot >= 1_000_000_000 {
                                other_slot.saturating_mul(1_000)
                            } else {
                                other_end_ms.saturating_sub(other_dur_ms)
                            };
                            (start, other_end_ms)
                        } else {
                            slot_window_ms(other_slot, other_dur_ms)
                        };
                        other_start < req_end_ms && req_start_ms < other_end
                    };
                let open_same_dir = self
                    .positions
                    .open_positions()
                    .iter()
                    .filter(|p| {
                        let p_dur_ms = p
                            .effective_round_duration_sec(
                                None,
                                self.config.default_round_duration_sec,
                            )
                            .max(1)
                            .saturating_mul(1_000);
                        p.expires_at_ms > now_ms
                            && p.account_id == req.account_id
                            && p.direction == direction
                            && p_dur_ms == req_dur_ms
                            && !is_pair_collector(&p.strategy)
                            && windows_overlap(p.round_slot, p.expires_at_ms, p_dur_ms)
                    })
                    .count();
                let resting_same_dir = self
                    .ome
                    .live_orders()
                    .into_iter()
                    .filter(|o| {
                        let o_dur_ms = self
                            .round_family_of_token(o.account_id.as_str(), &o.token_id)
                            .max(1)
                            .saturating_mul(1_000);
                        o.side == Side::Buy
                            && o.status.is_live()
                            && !crate::risk::is_close_intent(&o.internal_key)
                            && o.internal_key != req.internal_key
                            && o.account_id == req.account_id
                            && parse_direction(&o.direction) == direction
                            && o_dur_ms == req_dur_ms
                            && !is_pair_collector(&o.strategy)
                            && windows_overlap(o.round_slot, 0, o_dur_ms)
                    })
                    .count();
                let mut closed_loss_keys: HashSet<(&str, &str)> = HashSet::new();
                for c in self.positions.closed_positions() {
                    if c.account_id == req.account_id
                        && c.direction == direction
                        && !is_pair_collector(&c.strategy)
                        && c.net_pnl_usd < Decimal::ZERO
                        && ((c.exited_at_ms >= req_start_ms && c.exited_at_ms < req_end_ms)
                            || (c.entered_at_ms >= req_start_ms && c.entered_at_ms < req_end_ms))
                    {
                        closed_loss_keys.insert((c.condition_id.as_str(), c.strategy.as_str()));
                    }
                }
                let closed_same_dir_losses = closed_loss_keys.len();
                let total_same_dir = open_same_dir + resting_same_dir + closed_same_dir_losses;
                if total_same_dir >= same_dir_cap {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "same_direction_round_cap: account `{}` already has {total_same_dir}/{same_dir_cap} live/stopped {} positions/orders overlapping round {target_slot} — refusing correlated stack (strategy {})",
                            req.account_id,
                            direction.as_str(),
                            req.strategy
                        ),
                    ));
                }
            }
            // Spot-panic fail-closed entry gate (Unsure / Panic), per-asset 1m
            // shock gate, high-volatility regime entry price cap, and structural
            // +EV Smart Routing quality gate (peak reversal, short-window adverse
            // momentum, cross-asset consensus, whipsaw, favorite floor).
            // Runs live/dry and in backtest replay when `auto_route` is on.
            if live_or_auto_route {
                if let Some(reason) = self
                    .spot_panic_guard
                    .blocks_new_entry(&req.strategy, now_ms)
                {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
                if !is_pair_or_arb
                    && let Some(reason) =
                        self.spot_panic_guard
                            .blocks_asset_entry(&req.asset, &req.strategy, now_ms)
                {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
                if !is_pair_or_arb
                    && let Some(reason) = self
                        .spot_panic_guard
                        .blocks_high_vol_entry_price(req.price, &req.strategy)
                {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
                if !is_pair_or_arb
                    && let Some(reason) = self
                        .spot_panic_guard
                        .blocks_smart_route_entry_price(req.price, &req.strategy)
                {
                    return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                }
                if !is_pair_or_arb {
                    let book = self.books.get(&req.token_id);
                    let live_bid = book.and_then(|b| b.best_bid());
                    let live_ask = book.and_then(|b| b.best_ask());
                    let is_up = matches!(direction, crate::model::SignalDirection::Up);
                    let round_dur_sec =
                        self.round_family_of_token(req.account_id.as_str(), &req.token_id);
                    let round_dur_ms = round_dur_sec.max(1).saturating_mul(1_000);
                    let tl_sec = self
                        .engine
                        .as_ref()
                        .map(|e| e.last_time_left_sec())
                        .filter(|&tl| tl > 0)
                        .unwrap_or_else(|| {
                            if req.round_slot > 0 {
                                let round_end_ms = if req.round_slot >= 1_000_000_000 {
                                    req.round_slot
                                        .saturating_mul(1_000)
                                        .saturating_add(round_dur_ms)
                                } else {
                                    (req.round_slot + 1).saturating_mul(round_dur_ms)
                                };
                                round_end_ms.saturating_sub(now_ms) / 1_000
                            } else {
                                0
                            }
                        });
                    if !self.spot_panic_guard.high_conviction_config().enabled
                        && let Some(reason) = self.spot_panic_guard.blocks_smart_route_ev_quality(
                            &req.asset,
                            &req.strategy,
                            is_up,
                            req.price,
                            live_bid,
                            live_ask,
                            tl_sec,
                            now_ms,
                        )
                    {
                        return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                    }
                    if !self.spot_panic_guard.high_conviction_config().enabled
                        && let Some(b) = book
                    {
                        let l2_bid_depth_usd = (!b.bids.is_empty())
                            .then(|| b.bids.iter().map(|(p, s)| *p * *s).sum::<Decimal>());
                        let top3_obi = b.top_n_imbalance(crate::spot_panic::L2_OBI_TOP_LEVELS);
                        let taker_vwap_impact = if req.mode == FillPolicy::Taker {
                            live_ask
                                .filter(|a| *a > Decimal::ZERO)
                                .zip(b.buy_sweep_vwap(req.size))
                                .map(|(ask, (vwap, _))| (vwap - ask).max(Decimal::ZERO))
                        } else {
                            None
                        };
                        if let Some(reason) = self.spot_panic_guard.blocks_smart_route_l2_quality(
                            &req.strategy,
                            req.mode == FillPolicy::Taker,
                            live_bid,
                            live_ask,
                            l2_bid_depth_usd,
                            taker_vwap_impact,
                            top3_obi,
                        ) {
                            return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                        }
                    }
                    if !self.spot_panic_guard.high_conviction_config().enabled
                        && let Some(reason) =
                            self.spot_panic_guard.blocks_smart_route_regime_signal(
                                &req.asset,
                                &req.strategy,
                                is_up,
                                req.round_slot,
                                round_dur_sec,
                                now_ms,
                            )
                    {
                        return Err(CoreError::new(CoreErrorCode::RiskRejected, reason));
                    }
                    // Same-condition directional deduplication under Smart Routing:
                    // prevents correlated directional strategies (maker, taker, or mined)
                    // from stacking duplicate bets onto the same round condition.
                    if self.spot_panic_guard.is_enabled()
                        && self.spot_panic_guard.auto_route_enabled()
                        && (req.strategy.ends_with("_maker")
                            || req.strategy.ends_with("_taker")
                            || req.strategy.starts_with("mined_"))
                        && crate::risk::bulkhead::StrategyCategory::classify(&req.strategy)
                            == crate::risk::bulkhead::StrategyCategory::Directional
                        && !is_pair_collector(&req.strategy)
                        && !req.condition_id.is_empty()
                    {
                        let dup_open = self.positions.open_positions().iter().any(|p| {
                            p.account_id == req.account_id
                                && p.condition_id == req.condition_id
                                && p.direction == direction
                                && p.shares > Decimal::ZERO
                                && !is_pair_collector(&p.strategy)
                        });
                        let dup_live = self.ome.live_orders().into_iter().any(|o| {
                            o.account_id == req.account_id
                                && o.side == Side::Buy
                                && o.status.is_live()
                                && !o.cancel_requested
                                && o.internal_key != req.internal_key
                                && !crate::risk::is_close_intent(&o.internal_key)
                                && o.condition_id == req.condition_id
                                && parse_direction(&o.direction) == direction
                                && !is_pair_collector(&o.strategy)
                        });
                        if dup_open || dup_live {
                            return Err(CoreError::new(
                                CoreErrorCode::RiskRejected,
                                format!(
                                    "smart_route_condition_dedup: account `{}` already holds directional exposure on condition `{}` (strategy `{}`)",
                                    req.account_id, req.condition_id, req.strategy
                                ),
                            ));
                        }
                    }
                }
            }
            // Autonomous toxic-fill pause, Bootstrap-CI lifecycle retirement,
            // analytical Asian TWAP Fair Value negative-EV veto, and High-Conviction
            // Gate (live/dry and `--auto-route` replay).
            if live_or_auto_route && !is_pair_or_arb {
                if let Some(&until_ms) = self.toxic_paused_until_ms.get(&req.strategy)
                    && now_ms < until_ms
                {
                    let rem = (until_ms - now_ms + 999) / 1_000;
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "toxic_fill_rate_pause: strategy `{}` paused for adverse-selection ({rem}s remaining)",
                            req.strategy
                        ),
                    ));
                }
                if self
                    .lifecycle_registry
                    .is_blocked_by_graveyard(&req.strategy)
                {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "lifecycle_strategy_retired: strategy `{}` retired by statistical lifecycle gate",
                            req.strategy
                        ),
                    ));
                }
                let round_dur_sec =
                    self.round_family_of_token(req.account_id.as_str(), &req.token_id);
                let round_dur_ms = round_dur_sec.max(1).saturating_mul(1_000);
                let tl_sec = self
                    .engine
                    .as_ref()
                    .map(|e| e.last_time_left_sec())
                    .filter(|&tl| tl > 0)
                    .unwrap_or_else(|| {
                        if req.round_slot > 0 {
                            let round_end_ms = if req.round_slot >= 1_000_000_000 {
                                req.round_slot
                                    .saturating_mul(1_000)
                                    .saturating_add(round_dur_ms)
                            } else {
                                (req.round_slot + 1).saturating_mul(round_dur_ms)
                            };
                            round_end_ms.saturating_sub(now_ms) / 1_000
                        } else {
                            0
                        }
                    });
                let is_up = matches!(direction, crate::model::SignalDirection::Up);
                let fv_est = if tl_sec > 0 {
                    self.fair_value_engine.estimate_fair_prob_for_duration(
                        &req.asset,
                        is_up,
                        req.round_slot,
                        round_dur_sec,
                        tl_sec,
                        now_ms,
                    )
                } else {
                    None
                };
                if let Some(ref est) = fv_est {
                    let l2_buy_px = if req.mode == FillPolicy::Taker {
                        self.books
                            .get(&req.token_id)
                            .and_then(|b| b.buy_sweep_vwap(req.size))
                            .map_or(req.price, |(vwap, _)| req.price.max(vwap))
                    } else {
                        req.price
                    };
                    let fee_per_share = if req.mode == FillPolicy::Maker {
                        Decimal::ZERO
                    } else {
                        crate::exit_policy::fee_schedule().fee_per_share(l2_buy_px)
                    };
                    let slip_per_share = if req.mode == FillPolicy::Maker {
                        self.maker_markout
                            .expected_maker_adverse_cost(&req.strategy)
                    } else {
                        self.realized_slippage
                            .expected_taker_slippage(&req.strategy)
                    };
                    let eff_px = l2_buy_px + fee_per_share + slip_per_share;
                    // Extreme-dislocation guardrail: reject high-price entries
                    // only when the analytical fair probability is on the wrong
                    // side of strike (< 0.50) and lags effective price by > 0.35.
                    // Avoids rejecting valid 0.85-0.94 favorites due to local
                    // strike-capture approximation or fat-tail Student-t4 skew.
                    if est.fair_prob < rust_decimal_macros::dec!(0.50)
                        && eff_px - est.fair_prob > rust_decimal_macros::dec!(0.35)
                    {
                        return Err(CoreError::new(
                            CoreErrorCode::RiskRejected,
                            format!(
                                "fair_value_negative_ev: eff_px {eff_px:.4} severely exceeds wrong-side Asian TWAP fair_prob {:.4} (strategy `{}`)",
                                est.fair_prob, req.strategy
                            ),
                        ));
                    }
                    fv_prob_for_calib = Some(est.fair_prob);
                } else if self.spot_panic_guard.auto_route_enabled()
                    && tl_sec > 0
                    && self.fair_value_engine.has_raw_spot_for(&req.asset)
                    && !self
                        .fair_value_engine
                        .has_fresh_raw_spot(&req.asset, now_ms)
                {
                    return Err(CoreError::new(
                        CoreErrorCode::RiskRejected,
                        format!(
                            "fair_value_unavailable: spot feed active for `{}` but fair_prob estimate is missing or stale (strategy `{}`)",
                            req.asset, req.strategy
                        ),
                    ));
                }
                // High-Conviction Gate: when strict mode is enabled, refuse marginal
                // directional opportunities unless L2 bid depth is thick, 5s underlying
                // spot is calm, and predicted win probability strictly exceeds 90%.
                let hc_cfg = self.spot_panic_guard.high_conviction_config();
                if hc_cfg.enabled {
                    let l2_bid_depth_usd: Decimal = self
                        .books
                        .get(&req.token_id)
                        .map(|b| b.bids.iter().map(|(p, s)| *p * *s).sum())
                        .unwrap_or(Decimal::ZERO);
                    let spot_move_5s_bps = self
                        .spot_panic_guard
                        .short_window_spot_move_bps(&req.asset, now_ms);
                    let empirical_win_prob = self
                        .recent_verified_trades
                        .get(&req.strategy)
                        .filter(|h| h.len() >= 20)
                        .map(|h| {
                            let wins =
                                h.iter().filter(|t| t.net_pnl_usd > Decimal::ZERO).count() as u64;
                            Decimal::from(wins) / Decimal::from(h.len() as u64)
                        });
                    let predicted_win_prob =
                        fv_est.as_ref().map(|e| e.fair_prob).or(empirical_win_prob);
                    let is_mm = req.strategy.contains("market_maker")
                        || req.strategy.starts_with("slow_mm");
                    let verdict = crate::spot_panic::evaluate_high_conviction(
                        hc_cfg,
                        &crate::spot_panic::HighConvictionInput {
                            strategy: &req.strategy,
                            l2_bid_depth_usd,
                            spot_move_5s_bps,
                            predicted_win_prob,
                            liquidity_cliff_reason: self
                                .spot_panic_guard
                                .is_liquidity_cliff_sleeping(now_ms),
                            is_exempt_delta_neutral: is_pair_or_arb || is_mm,
                        },
                    );
                    if let Some(reason) = verdict.reject_reason() {
                        return Err(CoreError::new(
                            CoreErrorCode::RiskRejected,
                            reason.to_string(),
                        ));
                    }
                }
            }
        }

        // LIVE pre-flight bid-liquidity guard for Taker SELL (including exits):
        // if the mirrored book has no bid at or above the sell limit, a FAK
        // sell is guaranteed to be rejected by the venue with no counterparty.
        // Reject locally with WouldCross so we neither spam the CLOB nor trap
        // a protective stop-loss inside a multi-second venue backoff.
        if self.config.mode == Mode::Live
            && req.side == Side::Sell
            && req.mode == FillPolicy::Taker
            && let Some(book) = self.books.get(&req.token_id)
        {
            match book.best_bid() {
                None => {
                    return Err(CoreError::new(
                        CoreErrorCode::WouldCross,
                        format!(
                            "no_bid_liquidity_at_limit: empty bid book for taker sell limit {} (strategy {}, token {})",
                            req.price, req.strategy, req.token_id
                        ),
                    ));
                }
                Some(best_bid) if best_bid <= Decimal::ZERO || best_bid < req.price => {
                    return Err(CoreError::new(
                        CoreErrorCode::WouldCross,
                        format!(
                            "no_bid_liquidity_at_limit: live best bid {best_bid} below taker sell limit {} (strategy {}, token {})",
                            req.price, req.strategy, req.token_id
                        ),
                    ));
                }
                Some(_) => {
                    let (crosses, depth) = book.crossing_depth(Side::Sell, req.price);
                    if !crosses || depth <= Decimal::ZERO {
                        return Err(CoreError::new(
                            CoreErrorCode::WouldCross,
                            format!(
                                "no_bid_liquidity_at_limit: zero executable bid depth at taker sell limit {} (strategy {}, token {})",
                                req.price, req.strategy, req.token_id
                            ),
                        ));
                    }
                }
            }
        }

        // issue #848 — the pair completion gap-fill's REPLACE: a retry of a
        // naked pair leg whose sibling FILLED collides with the leg's own
        // still-resting order under the SAME internal key (the key is
        // kernel-derived: `strategy:asset:direction:slot` — the strategy
        // layer cannot rekey). The dedup guard's purpose — never two live
        // orders under one key — is honoured by RETIRING the resting order
        // through the standard cancel path (reservation release, pair-book
        // death fact, venue cancel) before the retry submits, so the OME
        // always holds at most one live order per key. Two shapes:
        //  - the retry DIFFERS from the resting order (price/size — the
        //    fresh-book requote): cancel, then fall through and place;
        //  - the retry is byte-identical (a re-emit while the requote is
        //    already standing): answer Ok with the standing order — the
        //    intent IS on the book; a per-cycle refusal storm would be
        //    noise, not protection.
        // Everything else (no live order under the key, or a same-key
        // resubmit without a filled sibling — a plain duplicate entry)
        // keeps today's dedup refusal byte-identically. The predicate sits
        // AFTER every refusal gate above, so a doomed retry never cancels
        // the resting order it meant to replace.
        if entry_gates && req.side == Side::Buy {
            if let Some(resting_id) = self.ome.live_id_for(&req.internal_key) {
                let resting = self.ome.get(&resting_id);
                let differs = resting
                    .map(|o| {
                        o.price != req.price
                            || (o.size - o.filled_size) != req.size
                            || o.mode != req.mode
                    })
                    .unwrap_or(true);
                if self.is_naked_leg_requote(&req) {
                    if differs {
                        // Debounce passive Maker gap-fill price-jitter churn:
                        // keep the resting Maker order (and its queue priority)
                        // for at least 2s when only the price moved and the
                        // remaining size is unchanged. Crisis Taker rescues
                        // (`FillPolicy::Taker`) and size changes always replace
                        // immediately.
                        const GAP_FILL_REPRICE_DEBOUNCE_MS: i64 = 2_000;
                        let is_passive_price_jitter = resting.is_some_and(|o| {
                            o.mode == FillPolicy::Maker
                                && req.mode == FillPolicy::Maker
                                && (o.size - o.filled_size) == req.size
                                && now_ms.saturating_sub(o.submitted_at_ms)
                                    < GAP_FILL_REPRICE_DEBOUNCE_MS
                        });
                        if is_passive_price_jitter {
                            let (id, status) = resting
                                .map(|o| (o.order_id.clone(), o.status))
                                .expect("looked up above");
                            return Ok(PlaceOutcome {
                                order_id: id,
                                status,
                                rejection: None,
                            });
                        }
                        tracing::info!(
                            strategy = %req.strategy,
                            token = %req.token_id,
                            resting = %resting_id,
                            price = %req.price,
                            size = %req.size,
                            "pair completion gap-fill: retiring the resting leg order, \
                             the requote replaces it (same internal key, one live order)"
                        );
                        // #185: the intent row still names the order being
                        // retired. Supersede it BEFORE the cancel, so a duplicate
                        // replays the REPLACEMENT (recorded below), never the dead
                        // id; a failed cancel leaves the row re-claimable and the
                        // retry finds the resting order here again.
                        self.supersede_intent(&req, now_ms);
                        self.cancel(&resting_id, now_ms)?;
                    } else {
                        let (id, status) = resting
                            .map(|o| (o.order_id.clone(), o.status))
                            .expect("looked up above");
                        return Ok(PlaceOutcome {
                            order_id: id,
                            status,
                            rejection: None,
                        });
                    }
                }
            } else if self.is_naked_leg_requote(&req) {
                tracing::info!(
                    strategy = %req.strategy,
                    token = %req.token_id,
                    price = %req.price,
                    size = %req.size,
                    "pair completion gap-fill: superseding prior dead leg intent \
                     (no live resting order, naked counterpart remains)"
                );
                self.supersede_intent(&req, now_ms);
            }
        }

        // ── Issue #185: the durable intent gate ─────────────────────────────
        // Every refusal gate and the #848 replace have had their turn above;
        // the next statement is the first WRITE (a reservation). Claiming the
        // intent HERE is what makes the guard honest: a duplicate is answered
        // from the first submit's recorded result and can never reach the
        // reservation or the OME. `Open` = nothing claimed (a close, an
        // escalation, or a core with no store wired) — unchanged behaviour.
        let intent_owned = match self.intent_gate(&req, now_ms)? {
            IntentGate::Open => None,
            IntentGate::Replay(outcome) => return Ok(outcome),
            IntentGate::ReplayRefusal(err) => return Err(err),
            IntentGate::Claimed(key) => Some(key),
        };

        let id = self.new_order_id();
        let buy = req.side == Side::Buy;
        let req_account = req.account_id.clone();
        let req_token = req.token_id.clone();

        // Reserve BUY notional up front (prevents over-commitment). E28: the
        // reservation commits cash in the REQUEST'S OWN book.
        if buy {
            self.accounts
                .get_mut(&req.account_id)?
                .reserve(&id, req.price * req.size)?;
        }

        // #351 order lifecycle: the decision is THIS instant; the leg arrives
        // at the venue `taker_latency_ms` later and its report lands
        // `taker_rtt_ms` after that. Zero dials = all three collapse to
        // `now_ms`, the historic immediate-fill behaviour.
        let execute_at = now_ms.saturating_add(self.config.fill_model.taker_latency_ms.max(0));
        let report_at = execute_at.saturating_add(self.config.fill_model.taker_rtt_ms.max(0));

        let req_account_str = req.account_id.as_str().to_string();
        let arrival_ask = if buy && !crate::risk::is_close_intent(&req.internal_key) {
            self.books
                .get(&req.token_id)
                .and_then(|b| b.best_ask())
                .filter(|p| *p > Decimal::ZERO)
        } else {
            None
        };

        if let Err(e) = self.ome.submit(SubmitParams {
            decision_at_ms: now_ms,
            execute_at_ms: execute_at,
            report_at_ms: report_at,
            order_id: id.clone(),
            request: req,
            submitted_at_ms: now_ms,
            maker_timeout_ms,
            // B1b: the order's round-length family, resolved three-state off
            // the token's market and the account's grid.
            round_duration_sec: self.round_family_of_token(&req_account_str, &req_token),
        }) {
            // #537: same rollback contract as the pre-submit path — a submit
            // refusal must not strand the notional it just reserved.
            if buy && let Some(l) = self.accounts.get_mut(&req_account).ok() {
                l.release(&id);
            }
            // #185: no order exists behind this claim — release it so a later
            // attempt inside the round window is not refused by a phantom.
            if let Some(key) = &intent_owned {
                self.abandon_intent(key, now_ms);
            }
            return Err(e);
        }
        if let Some(ask) = arrival_ask {
            if self.pending_arrival_ask.len() >= 512 {
                self.pending_arrival_ask.clear();
            }
            self.pending_arrival_ask.insert(id.clone(), ask);
        }
        let rejection = match self.place_after_submit(&id, maker_timeout_ms, now_ms) {
            Ok(r) => r,
            Err(e) => {
                // The order IS registered in the OME now: record it as the
                // intent's result before propagating, or a duplicate would be
                // free to place a second order for an order that exists. The
                // status read reflects whatever transition the error left.
                if let Some(key) = &intent_owned {
                    let status = self
                        .ome
                        .get(&id)
                        .map(|o| o.status)
                        .unwrap_or(OrderStatus::Pending);
                    self.settle_intent_ordered(
                        key,
                        &PlaceOutcome {
                            order_id: id.clone(),
                            status,
                            rejection: Some(e.clone()),
                        },
                        now_ms,
                    );
                }
                return Err(e);
            }
        };

        let status = self
            .ome
            .get(&id)
            .map(|o| o.status)
            .unwrap_or(OrderStatus::Pending);
        if rejection.is_none()
            && let Some(pred_prob) = fv_prob_for_calib
        {
            if self.pending_fv_predictions.len() >= 1024 {
                self.pending_fv_predictions.clear();
            }
            self.pending_fv_predictions
                .insert((req_account_str.clone(), req_token.clone()), pred_prob);
        }
        self.emit_order(&id);
        if !self.config.mode.settles_locally() {
            self.order_activity_notify.notify_waiters();
        }
        let outcome = PlaceOutcome {
            order_id: id,
            status,
            rejection,
        };
        // #185: record the FIRST submit's real result, so every duplicate
        // replays exactly this (same order id, same status, same rejection).
        if let Some(key) = &intent_owned {
            self.settle_intent_ordered(key, &outcome, now_ms);
        }
        Ok(outcome)
    }

    /// Configure the High-Conviction directional routing gate & instantaneous
    /// liquidity-cliff route sleep parameters at runtime.
    pub fn set_high_conviction_gate(&mut self, cfg: crate::spot_panic::HighConvictionConfig) {
        self.spot_panic_guard.set_high_conviction_config(cfg);
    }
}

mod execution;
