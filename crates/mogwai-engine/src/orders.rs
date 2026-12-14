// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! Order lifecycle: submit (validation, divergence gates, fills, resting),
//! cancel, and modify. Fills are synthetic - the size/price grid, the
//! partial-fill divergence, and the FOK all-or-nothing gate all live here.

use std::collections::HashMap;

use mogwai_protocol::{
    ClientOrderId, Contingency, Hit, HitBook, LiquiditySide, MAX_LINKED_ORDERS, OrderFilled,
    OrderType, Side, SubmitOrder, TimeInForce, VenueMessage, VenueOrderId, WireOrderStatus,
    control::Divergence, touches_trigger, trades_through,
};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rust_decimal::Decimal;

use crate::{Engine, MarketReading, OpenOrder, Resting, ScanResult};

impl Engine {
    pub(crate) fn on_submit(
        &mut self,
        order: SubmitOrder,
        ts: u64,
        reading: Option<MarketReading>,
    ) -> Vec<VenueMessage> {
        self.on_submit_from(order, ts, reading, true, &[], None)
    }

    /// The one refusal `on_submit_from` makes before `validate_submit`, lifted
    /// out so the group's dry pass can make it too.
    ///
    /// It has to be a separate function rather than a rule inside
    /// `validate_submit`, because its sibling branch mutates - a hedging order
    /// with no `position_id` that is not reduce-only gets a fresh one assigned -
    /// and `validate_submit` is a pure read that the dry pass depends on staying
    /// pure. Splitting the refusal from the assignment is what lets both passes
    /// ask the same question.
    ///
    /// A dry pass that skipped this admitted a group whose hedging reduce-only
    /// member was then refused in pass two, with its siblings already accepted
    /// and possibly filled - the exact atomicity break the group frame exists to
    /// prevent, in the mode a bracket's exits are most likely to be written for.
    ///
    /// It also holds the fence between caller-supplied and venue-minted
    /// hedging ids. A supplied id keys its row verbatim, so a caller that
    /// supplied `SYM-7-<namespace>` before this ledger minted sequence 7 would
    /// book into the same row as the later anonymous order the ledger minted
    /// it for. The rule refuses exactly the strings this ledger will mint in
    /// future: its own grammar for this symbol (`{symbol}-{n}-{namespace}`, or
    /// `{symbol}-{n}` with no namespace), with `n` the canonical render of a
    /// sequence above `position_seq`. Echoing back an id the ledger already
    /// minted stays legal - a hedging reduce-only order must name one - and an
    /// id in another ledger's namespace is never minted here. What the fence
    /// proves is only that the ledger never mints that string, not that it
    /// issued it for this symbol: `position_seq` is ledger-wide, so a sequence
    /// spent on another symbol or on a rejected submit passes, and is safe
    /// because it is never minted again. The namespace and keying are
    /// construction inputs, so the fence's domain cannot move under it, and
    /// the sequence only advances, so the group's second pass never refuses
    /// what the dry pass admitted.
    fn hedging_refusal(&self, order: &SubmitOrder) -> Option<String> {
        if self.oms_type != mogwai_protocol::OmsType::Hedging {
            return None;
        }
        match &order.position_id {
            None => order
                .reduce_only
                .then(|| "hedging reduce-only order requires a position_id".to_string()),
            Some(id) => self.is_future_minted_position_id(id).then(|| {
                "position_id is in the venue-minted form for a sequence not yet minted".to_string()
            }),
        }
    }

    /// Whether `next_position_id` would, at some later sequence, mint `id`.
    /// The minted form carries no symbol and the sequence is ledger-wide, so
    /// a future id is refused on every symbol. See `hedging_refusal`.
    ///
    /// Future ids only: an already-minted id supplied on another symbol is
    /// admitted, as it always was. That keeps this ledger's `(symbol, id)`
    /// rows apart, but nautilus keys a position by its id alone, so a host
    /// echoing a spent id under a second symbol shares one nautilus position
    /// between two venue rows. That is the consumer's id choice, not a mint.
    fn is_future_minted_position_id(&self, id: &str) -> bool {
        let Some(rest) = id.strip_prefix(crate::VENUE_POSITION_ID_PREFIX) else {
            return false;
        };
        let digits = match self.id_namespace.as_deref() {
            Some(namespace) => match rest
                .strip_suffix(namespace)
                .and_then(|rest| rest.strip_suffix('-'))
            {
                Some(digits) => digits,
                None => return false,
            },
            None => rest,
        };
        // Canonical only: `mint` renders a u64 with no sign and no leading
        // zero, so "07" or "+7" is a string it never produces.
        if digits.is_empty()
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
            || (digits.len() > 1 && digits.starts_with('0'))
        {
            return false;
        }
        digits
            .parse::<u64>()
            .is_ok_and(|seq| seq > self.position_seq)
    }

    /// The one home of the closing-snapshot rule for the order-entry paths.
    ///
    /// The rule has two halves and both are load-bearing. A batch that moved
    /// the ledger owes a snapshot, and that snapshot is exactly what
    /// `DropNextAccountUpdate` exists to hide - so an armed drop takes it and
    /// the consumer is left to notice. A batch that moved nothing (a bare
    /// acceptance, a held child taking no hold) still reports the
    /// account, because there is nothing to hide and spending the arm on it
    /// would burn a divergence the operator armed against a real fill.
    ///
    /// `apply_divergences` carries the same meaning it does everywhere else in
    /// this file: false for a venue-originated batch - a margin or risk breach
    /// closing a position at the mark - which reports the account but must
    /// never spend an arm the consumer aimed at its own next fill. Passing it is
    /// what makes that structural rather than incidental; see `on_cancel`,
    /// which states the same rule for the cancel path.
    ///
    /// What this does not cover, stated exactly, because a comment claiming a
    /// wider set than it has is this file's signature defect. Three
    /// order-entry sites are exempt and each says so in place - the
    /// resting-limit acceptance, the held-child acceptance and `on_modify`.
    /// `on_submit_from`'s fill snapshot and `on_cancel`'s spell the rule
    /// themselves because each carries an extra carve-out the helper has no
    /// argument for. And the venue-maintenance snapshots in `lib.rs` - `on_mark`,
    /// `settle` and the funding exchange - do not come from an order-entry
    /// command at all: they report unconditionally and consult no arm, which is
    /// the same ruling `apply_divergences` encodes here.
    ///
    /// A caller that must also stay silent on a batch that moved nothing - the
    /// clock-driven sweep, which runs on every tick - tests `account_changed`
    /// itself before calling and gets the arm half from here. An empty batch is
    /// no batch and reports nothing.
    fn push_account_snapshot(
        &mut self,
        out: &mut Vec<VenueMessage>,
        ts: u64,
        apply_divergences: bool,
    ) {
        if out.is_empty() {
            return;
        }
        if apply_divergences
            && account_changed(out)
            && self
                .take_armed(|d| matches!(d, Divergence::DropNextAccountUpdate {}))
                .is_some()
        {
            return;
        }
        out.push(VenueMessage::AccountState(self.snapshot(ts)));
    }

    /// Submit a linked group: every member admitted, or none of them.
    ///
    /// Two passes, and the split is the whole mechanism.
    ///
    /// Pass one is a dry validation of every member against the current book and
    /// against the rest of the group - the group's own ids count as known, so a
    /// child may name a parent that has not been accepted yet. It mutates
    /// nothing and consumes no divergence arm. If any member would be refused,
    /// the group is refused: one `OrderRejected` per member, the failing one
    /// carrying its own reason and the others naming it, and no `OrderAccepted`
    /// for anything. That is the atomic-admission guarantee, and it is cheap
    /// precisely because `validate_submit` is a pure read.
    ///
    /// The guarantee is qualified, and the qualification is exactly one thing:
    /// admission is atomic for everything decidable in advance, and not for a
    /// balance the group's own fills moved. A member whose funds an earlier
    /// member's fill consumed is refused on pass two below, with its earlier
    /// siblings already accepted, and `report_group_member_refusal` is what
    /// tells that case apart from an admission hole. The member is rejected,
    /// not cancelled: the cancel reading belongs to a triggered order that
    /// outruns its account, which is a different path with a different meaning
    /// for the consumer reconciling it.
    ///
    /// Whether a given consumer's exit orders meet the guarantee depends on the
    /// run's `oms_type`. A reduce-only exit reserves nothing, so it never meets
    /// it; an exit submitted without the flag takes initial margin per resting
    /// contract at admission and is not clamped to the position it means to
    /// close. `mogwai-venue` states the same qualification where it names the
    /// group, so neither side is the sole record of it.
    ///
    /// Pass two submits each member through the ordinary path, in the order the
    /// consumer sent them, at one instant against one market reading. So no tape
    /// advances between members and no member meets a market a sibling did not.
    ///
    /// Then the closing linkage pass, which is what makes the guarantee bite
    /// rather than merely sound good, and which is the sole application of a
    /// member's linkage - pass two suppresses the one `on_submit_from` would
    /// otherwise do at the fill.
    ///
    /// Applying it at the fill covers only siblings already on the book, and a
    /// filling member's later siblings are not there yet. That is the hazard
    /// the group frame exists to close: an `Ouo` entry filling before its stop
    /// is admitted would leave the stop at full size, so the pair's aggregate
    /// fill would be twice the bracket quantity and a crossed slice would
    /// reverse the account. Applying it at the fill and again here would fix
    /// that one and introduce its mirror, because `Ouo` subtracts the filled
    /// quantity rather than setting a target: a sibling that was on the book
    /// would be shrunk twice, and a two-leg bracket sent stop-first would have
    /// its stop driven to zero leaves and cancelled outright. Hence exactly
    /// once, here, with every member admitted.
    ///
    /// It runs before this call returns, under the engine lock, so no sweep can
    /// have looked at any member in between.
    ///
    /// `RejectNextSubmit` is consumed once, for the group, before pass one.
    /// Spending it per member would refuse one leg of an atomic group, which is
    /// the shape this whole path exists to make impossible.
    ///
    /// The wire-shape validator runs here, before anything else, because the
    /// atomicity guarantee must not be contingent on a caller. Two of its rules
    /// are unreachable from the dry pass by construction: a duplicate id within
    /// the group cannot be seen by `validate_submit`, whose duplicate test reads
    /// `seen_client_order_ids` and no member is in it yet, so pass one admitted
    /// the group whole and pass two refused the second copy with its sibling
    /// already accepted and possibly filled; and an `Ioc`/`Fok` member is a
    /// now-or-never order whose fate admission does not decide. `mogwai-venue`
    /// runs the same validator at the boundary, so nothing arriving over the
    /// wire changes verdict - with one deliberate exception, which is why the
    /// call below names `SubmitPhase::PostStamp`. The venue stamps a synthesized
    /// price onto every market member between the two calls, so the pre-stamp
    /// rule (a market order must not carry a price) is false of every group that
    /// reaches here, and the post-stamp rule - that it must - is what holds. A
    /// market-entry bracket is the shape that separates the two, and judging one
    /// here by the pre-stamp rule rejects it for carrying exactly what the venue
    /// put on it. What changes is that a caller reaching
    /// `process_with_market` directly (a test, a bench, a future gateway) can no
    /// longer break the group open. It is called rather than copied: one arm of
    /// a validator re-spelled here would read as the rule's home while
    /// implementing a fraction of it, which is the defect this file's structural
    /// note names.
    pub(crate) fn on_submit_group(
        &mut self,
        orders: &[SubmitOrder],
        ts: u64,
        reading: Option<&MarketReading>,
    ) -> Vec<VenueMessage> {
        let ids: Vec<ClientOrderId> = orders
            .iter()
            .map(|order| order.client_order_id.clone())
            .collect();
        let reject_all = |reason: &str, blame: Option<&str>| {
            ids.iter()
                .map(|id| VenueMessage::OrderRejected {
                    client_order_id: id.clone(),
                    reason: mogwai_protocol::truncate_reason(match blame {
                        Some(blamed) if blamed != id => format!(
                            "order group rejected whole: {blamed} was refused because {reason}"
                        ),
                        _ => reason.to_owned(),
                    }),
                    ts_event: ts,
                })
                .collect::<Vec<_>>()
        };

        // Before the divergence arm: a malformed group is not a submit the
        // author armed against, and spending the arm on one would hide it.
        if let Err(reason) =
            mogwai_protocol::validate_submit_group(orders, mogwai_protocol::SubmitPhase::PostStamp)
        {
            return reject_all(reason, None);
        }

        if let Some(Divergence::RejectNextSubmit { reason }) =
            self.take_armed(|d| matches!(d, Divergence::RejectNextSubmit { .. }))
        {
            return reject_all(&reason, None);
        }

        // Pass one. Note it validates each member against the book as it is
        // now, not as it will be after earlier members fill - which is why the
        // funds carve-out on `Command::SubmitOrderGroup` exists and is
        // stated there rather than papered over here.
        for order in orders {
            if let Some(reason) = self.dry_refusal(order, ts, orders) {
                return reject_all(&reason, Some(&order.client_order_id));
            }
        }

        // Pass two. The whole member list travels into both passes, not just
        // the ids: a check that reads the working book - the equity short check
        // does - has to see the members that have not rested yet, or pass one
        // and pass two compute different numbers over the same intent.
        let mut out = Vec::new();
        let mut filled: Vec<(SubmitOrder, Decimal)> = Vec::new();
        for order in orders {
            // The booked quantity comes back out of `on_submit_from` by
            // reference rather than being summed back out of `events`. The wire
            // is the layer this venue deliberately corrupts - `DuplicateNextFill`
            // emits the same fill twice, `last_qty` included - so a control-flow
            // quantity reconstructed from it shrinks an `Ouo` sibling by twice
            // the real fill and cancels it outright, leaving the position naked.
            // No engine control flow may be derived from a `Vec<VenueMessage>`
            // that divergences have already touched.
            let mut member_filled = Decimal::ZERO;
            let events = self.on_submit_from(
                order.clone(),
                ts,
                reading.cloned(),
                true,
                orders,
                Some(&mut member_filled),
            );
            // Pass one said every member was admissible, so a refusal here is
            // either the disclosed funds carve-out or a hole in the dry pass.
            // Which one it is decides whether this is a warning or a defect,
            // and nothing else in the system can tell them apart afterwards.
            if let Some(reason) = events.iter().find_map(|event| match event {
                VenueMessage::OrderRejected {
                    client_order_id,
                    reason,
                    ..
                } if *client_order_id == order.client_order_id => Some(reason.clone()),
                _ => None,
            }) {
                self.report_group_member_refusal(order, &reason, ts, orders);
            }
            if member_filled > Decimal::ZERO {
                filled.push((order.clone(), member_filled));
            }
            out.extend(events);
        }

        // The closing pass, and it is the only place a group member's linkage
        // is applied - `on_submit_from` skips its own application for a member,
        // because `Ouo` subtracts rather than sets and applying it twice would
        // shrink an already-resting sibling by twice the fill. Running it here
        // and only here means each filled member's rule is applied exactly
        // once, against every member, with all of them on the book - which is
        // both halves of the guarantee at one stroke: the sibling admitted
        // after the fill is covered, and the sibling admitted before it is not
        // adjusted twice.
        let mut closing = Vec::new();
        for (order, qty) in filled {
            closing.extend(self.apply_linkage_after_fill(&order, qty, ts));
        }
        if !closing.is_empty() {
            // The rule is asked of the closing pass alone, not of `out`: every
            // member's own batch already took its own snapshot decision, and
            // re-reading their fills here would make this pass owe a second
            // snapshot for a ledger move somebody else already reported and
            // already paid an arm for.
            let mut closing = closing;
            self.push_account_snapshot(&mut closing, ts, true);
            out.extend(closing);
        }
        out
    }

    /// Every refusal a submit can meet, asked as one pure question.
    ///
    /// This exists so the group's dry pass and the group's own self-check ask
    /// the same question, and so the standing invariant has somewhere to live:
    /// no refusal may reach a submit from outside this function. Three
    /// atomicity bugs came from that invariant being unwritten - the dry pass
    /// was built from `validate_submit` alone while the real path also refused
    /// on the hedging `position_id` rule and on a link validated without the
    /// group's ids, so a group could pass admission whole and lose a member on
    /// the second pass with its siblings already accepted.
    ///
    /// Pure: it clones what it must mutate and touches no engine state, which
    /// is what lets it run twice per member without the second run meaning
    /// anything different from the first.
    ///
    /// `group` is the member orders, not their ids, and that is load-bearing
    /// rather than a convenience. A refusal computed from the working book -
    /// the equity short check - has to count the members that have not rested
    /// yet, or this pass and the real pass judge different books and the
    /// difference is misfiled as the disclosed funds carve-out by
    /// `report_group_member_refusal`. See `Engine::worst_case_leaves`.
    fn dry_refusal(&self, order: &SubmitOrder, ts: u64, group: &[SubmitOrder]) -> Option<String> {
        if let Some(reason) = self.hedging_refusal(order) {
            return Some(reason);
        }
        let mut candidate = order.clone();
        // The derived trailing limit is what `risk_px` and therefore the funds
        // check read, so a dry pass that skipped the derivation would judge a
        // `TrailingStopLimit` against its trigger rather than its limit and
        // could pass a member pass two then refuses.
        if let Err(reason) = self.derive_trailing_limit(&mut candidate) {
            return Some(reason);
        }
        if let Err(reason) = self.validate_submit(&candidate, ts, true, group) {
            return Some(reason);
        }
        None
    }

    /// A group member was refused on pass two, which the dry pass was supposed
    /// to have made impossible. Decide which of the two causes it was and say
    /// so, because they are a disclosed limit and a defect respectively.
    ///
    /// The discriminator is to ask the dry question again, now, after the
    /// refusal:
    ///
    /// - It still refuses. Then the two passes agree and the state moved under
    ///   them - an earlier member's fill spent the balance this one needed.
    ///   That is the disclosed funds carve-out on `SubmitOrderGroup`: the dry
    ///   pass reads the book before the group runs and cannot see money the
    ///   group is about to spend. A warning, not a defect.
    /// - It passes. Then the two passes disagree about the same state, which is
    ///   the defect family this whole split exists to prevent: a refusal
    ///   reachable from the real path and invisible to the dry one. Loud, and a
    ///   `debug_assert` so it cannot survive a single dev run of the path.
    ///
    /// Deliberately not a classification of the reason string. Matching text
    /// would pin the check to today's wording and would say nothing about a
    /// refusal added later, which is exactly the case that needs catching.
    fn report_group_member_refusal(
        &self,
        order: &SubmitOrder,
        reason: &str,
        ts: u64,
        group: &[SubmitOrder],
    ) {
        if self.dry_refusal(order, ts, group).is_some() {
            tracing::warn!(
                client_order_id = %order.client_order_id,
                %reason,
                "order group member refused after admission: an earlier member's fill moved the \
                 balance it needed - the disclosed funds carve-out, not an admission hole",
            );
            return;
        }
        tracing::error!(
            client_order_id = %order.client_order_id,
            %reason,
            "ATOMICITY DEFECT: an order group member was refused by the submit path that the dry \
             pass admits against this same state, so the group was broken open with earlier \
             members already accepted - a refusal exists outside Engine::dry_refusal",
        );
        debug_assert!(
            false,
            "order group member {} refused on pass two ({reason}) but the dry pass admits it: a \
             refusal reachable from on_submit_from is missing from dry_refusal",
            order.client_order_id,
        );
    }

    /// A trailing stop limit's limit is derived, never stated - the wire refuses
    /// a price on this type for exactly that reason. Deriving it before
    /// `risk_px` reads it is what makes the hold the one the limit
    /// implies rather than the one the trigger implies; the ratchet re-derives
    /// it through the same function so the two cannot disagree about which side
    /// of the trigger the limit sits on.
    ///
    /// A no-op for every other order type, so callers run it unconditionally.
    fn derive_trailing_limit(&self, order: &mut SubmitOrder) -> Result<(), String> {
        if order.order_type != OrderType::TrailingStopLimit {
            return Ok(());
        }
        // The unactivated shape has no trigger to derive from yet; the limit
        // is derived at activation, through this same function, once the
        // activating print has seeded the trigger. `validate_submit` owns the
        // refusal of a trailing order stating neither trigger nor activation,
        // so a bare `Ok` here cannot admit that shape.
        let Some(trigger) = order.trigger_price else {
            return Ok(());
        };
        let offset = order
            .limit_offset
            .ok_or_else(|| "TrailingStopLimit must carry limit_offset".to_string())?;
        let Some(limit) = OrderType::trailing_limit_px(order.side, trigger, offset) else {
            return Err("limit_offset overflows the trigger price".into());
        };
        if limit <= Decimal::ZERO {
            return Err("limit_offset puts the derived limit at or below zero".into());
        }
        order.price = Some(limit);
        Ok(())
    }

    pub(crate) fn on_submit_from(
        &mut self,
        mut order: SubmitOrder,
        ts: u64,
        reading: Option<MarketReading>,
        apply_divergences: bool,
        group: &[SubmitOrder],
        booked_fill: Option<&mut Decimal>,
    ) -> Vec<VenueMessage> {
        if let Some(reason) = self.hedging_refusal(&order) {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason,
                ts_event: ts,
            }];
        }
        if self.oms_type == mogwai_protocol::OmsType::Hedging && order.position_id.is_none() {
            order.position_id = Some(self.next_position_id());
        }
        // The group's members travel into `validate_link` on this pass too, not just
        // the dry one. A child may name a parent that has not been accepted yet,
        // and a group is not required to list parents before children - so a
        // pass that dropped the group context here refused a forward parent
        // reference that pass one had already passed, breaking the group open
        // with its earlier members accepted.
        if let Err(reason) = self.validate_submit(&order, ts, apply_divergences, group) {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason,
                ts_event: ts,
            }];
        }
        if let Err(reason) = self.derive_trailing_limit(&mut order) {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason,
                ts_event: ts,
            }];
        }

        // Divergence: reject the next submit outright. `RejectNextSubmit`
        // carries no target, so it applies to whatever submit arrives next.
        //
        // Not for a group member, though: `on_submit_group` consumed the arm once for
        // the whole group, because spending it per member would refuse one leg
        // of a group whose whole promise is that its legs share a fate.
        if apply_divergences
            && group.is_empty()
            && let Some(Divergence::RejectNextSubmit { reason }) =
                self.take_armed(|d| matches!(d, Divergence::RejectNextSubmit { .. }))
        {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                // `validate_divergence` refuses an over-length reason at every
                // wire arming path, but `Engine::arm` is a public in-process
                // API that reaches no validator, so the byte budget sized
                // against `MAX_REASON_LEN` cannot rest on the caller alone.
                // Truncating at the echo closes it by construction for every
                // arming path there will ever be, and an already-valid reason
                // passes through untouched.
                reason: mogwai_protocol::truncate_reason(reason),
                ts_event: ts,
            }];
        }

        // The queue-position band, and only that. Every resting order draws a
        // trigger from a stream keyed on its own identity, never on the
        // generator's: a limit fills at its stated price the moment a print is
        // strictly through that trigger. Market-taking does not use the band at
        // all - a taking price is the arithmetic consequence of the quoted
        // ladder below, with no draw in it anywhere.
        let increment = self.instruments[&order.symbol].price_increment;
        let size_increment = self.instruments[&order.symbol].size_increment;
        let band_ticks = reading.as_ref().map_or(0, |value| value.band_ticks);

        // An order-list child whose parent has not executed rests held: accepted
        // and answerable, scanned by nothing, holding nothing. It is routed here,
        // ahead of every marketability and fill decision, precisely because none
        // of those questions may be asked of it yet - a child released later gets
        // its band draw and its funds check at release, against the market that
        // exists then rather than the one its parent was submitted into.
        //
        // A child whose parent has already filled skips this and takes the
        // ordinary path, which is the fast-market case: a market entry that
        // filled on arrival leaves its exits nothing to wait for.
        if let Some(parent) = order
            .link
            .as_ref()
            .and_then(|link| link.parent_order_id.as_ref())
            && !self.has_filled(parent)
        {
            let venue_order_id = self.next_venue_order_id();
            self.seen_client_order_ids
                .insert(order.client_order_id.clone(), venue_order_id.clone());
            // Marked exemption from `push_account_snapshot`, two of three, and
            // for the same reason as the resting-limit one: a held child takes
            // no hold and books no balance, so there is no update for
            // `DropNextAccountUpdate` to hide and spending the arm here would
            // burn it on an order that cannot fill until its parent does.
            let out = vec![
                VenueMessage::OrderAccepted {
                    client_order_id: order.client_order_id.clone(),
                    venue_order_id: venue_order_id.clone(),
                    ts_event: ts,
                },
                VenueMessage::AccountState(self.snapshot(ts)),
            ];
            let leaves_qty = order.quantity;
            self.rest_open(OpenOrder {
                venue_order_id,
                submit: order,
                leaves_qty,
                ts_accepted: ts,
                ts_last: ts,
                ts_triggered: None,
                band_ticks,
                resting: Resting::Held,
                band_draw: 0,
                scanned_ns: ts,
                revision: 0,
                skip_next_ratchet: false,
            });
            return out;
        }

        // The unactivated trailing shape: an activation level instead of a
        // trigger. It rests scanning for the activation touch, holding
        // nothing - the deferred-funding policy stated on
        // `Resting::Unactivated` - and a reading already through the level
        // activates it on arrival, exactly as an already-touched conditional
        // triggers on arrival below.
        if order.order_type.trails() && order.trigger_price.is_none() {
            let activation_px = order
                .activation_price
                .expect("validated trigger-less trailing carries activation_price");
            let venue_order_id = self.next_venue_order_id();
            self.seen_client_order_ids
                .insert(order.client_order_id.clone(), venue_order_id.clone());
            let touched = reading.as_ref().is_some_and(|value| {
                mogwai_protocol::touches_toward(order.side, activation_px, value.last_px)
            });
            let leaves_qty = order.quantity;
            let mut out = vec![VenueMessage::OrderAccepted {
                client_order_id: order.client_order_id.clone(),
                venue_order_id: venue_order_id.clone(),
                ts_event: ts,
            }];
            self.rest_open(OpenOrder {
                venue_order_id,
                submit: order,
                leaves_qty,
                ts_accepted: ts,
                ts_last: ts,
                ts_triggered: None,
                band_ticks,
                resting: Resting::Unactivated { activation_px },
                band_draw: 0,
                scanned_ns: ts,
                revision: 0,
                skip_next_ratchet: false,
            });
            if let (true, Some(value)) = (touched, reading.as_ref()) {
                let pos = self.open.len() - 1;
                let hit = Hit {
                    ts_ns: value.ts_ns,
                    seq: 0,
                    px: value.last_px,
                    book: Some(HitBook {
                        bid_px: value.bid_px,
                        ask_px: value.ask_px,
                        bid_sz: value.bid_sz,
                        ask_sz: value.ask_sz,
                        depth: Some(value.depth.clone()),
                    }),
                };
                // The arrival path's frontier is the acceptance instant, not
                // the reading's own timestamp: the synthesized hit can carry
                // an older last print, and resuming from that print would
                // offer this order pre-acceptance history.
                out.extend(self.on_activate(pos, &hit, ts, ts));
            }
            self.push_account_snapshot(&mut out, ts, apply_divergences);
            return out;
        }

        let stated_px = risk_px(&order);
        let trigger_px = draw_trigger(self.fill_seed, &order, stated_px, increment, band_ticks, 0);
        // A market-to-limit takes the market, and its stated price is the limit
        // that bounds what it will pay and the price its remainder rests at -
        // not, as this used to read, the price it fills its whole quantity at.
        // It crosses the ladder for the part that executes and takes the limit
        // order's marketability test for whether any of it does, which is both
        // halves of the type's name. It filled at its own limit with no
        // reference to the tape until 2026-08-19: a buy limited at 200 against a
        // last print of 100 paid 200.
        let takes_the_market = matches!(
            order.order_type,
            OrderType::Market | OrderType::MarketToLimit
        );
        if takes_the_market && reading.is_none() {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason: "no market data available".into(),
                ts_event: ts,
            }];
        }
        let price_bound = matches!(
            order.order_type,
            OrderType::Limit | OrderType::MarketToLimit
        )
        .then_some(stated_px);
        // Planned against the requested quantity, before any divergence cuts
        // it, because fill-or-kill is judged against what the consumer asked
        // for and the book's capacity within its price bound - a targeted
        // partial must not be able to turn a kill into a fill.
        let requested_cross = reading.as_ref().map(|value| {
            cross_book(
                order.side,
                order.quantity,
                price_bound,
                value,
                increment,
                size_increment,
            )
        });
        // A market order is marketable by definition; every type that states a
        // limit - `MarketToLimit` included, which is what the type's first act
        // is judged by - is judged against the opposing touch. Against the
        // touch, not against the last print and a drawn trigger: a price that
        // crosses the quoted book is exactly what marketable means, and the
        // drawn trigger is a queue-position claim about a resting order that
        // has no bearing on whether the order rests at all.
        //
        // The two judgments therefore use different prices and can disagree: an
        // order non-marketable against the touch may already sit through its
        // drawn trigger. Arrival wins for acceptance and the order rests; the
        // first sweep after acceptance may then fill it at once at its own
        // stated price, which is never better than the price it asked for.
        let marketable = order.order_type == OrderType::Market
            || reading.as_ref().is_some_and(|value| match order.side {
                Side::Buy => stated_px >= taking_touch(order.side, value),
                Side::Sell => stated_px <= taking_touch(order.side, value),
            });

        if order.order_type.is_conditional() {
            let venue_order_id = self.next_venue_order_id();
            self.seen_client_order_ids
                .insert(order.client_order_id.clone(), venue_order_id.clone());
            let stop_px = order
                .trigger_price
                .expect("validated conditional has trigger");
            // Which predicate this conditional waits on: a stop fires when
            // price runs away from what it protects, a touched order when
            // price comes toward the level it is waiting at.
            let toward = order.order_type.triggers_toward();
            let touched = reading.as_ref().is_some_and(|value| {
                if toward {
                    mogwai_protocol::touches_toward(order.side, stop_px, value.last_px)
                } else {
                    touches_trigger(order.side, stop_px, value.last_px)
                }
            });
            let leaves_qty = order.quantity;
            let record = OpenOrder {
                venue_order_id: venue_order_id.clone(),
                submit: order,
                leaves_qty,
                ts_accepted: ts,
                ts_last: ts,
                ts_triggered: None,
                band_ticks,
                resting: Resting::Conditional { stop_px, toward },
                band_draw: 0,
                scanned_ns: ts,
                revision: 0,
                skip_next_ratchet: false,
            };
            let mut out = vec![VenueMessage::OrderAccepted {
                client_order_id: record.submit.client_order_id.clone(),
                venue_order_id,
                ts_event: ts,
            }];
            self.rest_open(record);
            if let (true, Some(value)) = (touched, reading.as_ref()) {
                // The synthesized hit of section 1.4: the reading's own last
                // print, which is a real print off the canonical tape. The
                // frontier is the application instant, because a stop accepted
                // at `ts` must never be offered prints that predate it.
                let pos = self.open.len() - 1;
                // A stop that triggers on arrival crosses the book the same
                // reading carries, so it crosses a book and not a price - the
                // arrival path and the sweep path reach `on_trigger` with the
                // same shape of evidence.
                let hit = Hit {
                    ts_ns: value.ts_ns,
                    seq: 0,
                    px: value.last_px,
                    book: Some(HitBook {
                        bid_px: value.bid_px,
                        ask_px: value.ask_px,
                        bid_sz: value.bid_sz,
                        ask_sz: value.ask_sz,
                        depth: Some(value.depth.clone()),
                    }),
                };
                out.extend(self.on_trigger(pos, &hit, ts, ts));
            }
            // A trigger that booked a fill or freed a hold owes its
            // snapshot under the same `DropNextAccountUpdate` rule as any other
            // fill; a bare acceptance moves no balance and leaves the arm alone.
            self.push_account_snapshot(&mut out, ts, apply_divergences);
            return out;
        }

        if order.post_only && marketable {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason: "post-only order would take liquidity".into(),
                ts_event: ts,
            }];
        }

        // The types that rest as a limit once accepted: the limit itself, and
        // the market-to-limit, whose whole remainder rests at its stated price
        // when the touch is short of it and whose partial remainder rests there
        // when the touch takes only part of it. Spelled once and read at all
        // three decisions below, because a hand-rolled `== Limit` at each is how
        // the market-to-limit came to rest `Inert` - on the book with a positive
        // `leaves_qty`, offered to no sweep, unable to fill or expire.
        let rests_as_limit = matches!(
            order.order_type,
            OrderType::Limit | OrderType::MarketToLimit
        );
        if rests_as_limit && !marketable {
            if order.time_in_force == TimeInForce::Fok {
                // `plan_fill` is called for its consuming effect and its plan
                // thrown away. A targeted `PartialFillNext` which is the very
                // reason a FOK cannot fill must go with the FOK that hit it,
                // rather than stay armed to ambush a resubmit of the same id.
                // Short of its trigger is still now-or-never, so the rejection
                // follows immediately.
                let _ = self.plan_fill(&order, order.quantity, apply_divergences);
                return vec![VenueMessage::OrderRejected {
                    client_order_id: order.client_order_id,
                    reason: "fill-or-kill could not fill at its trigger".into(),
                    ts_event: ts,
                }];
            }
            let venue_order_id = self.next_venue_order_id();
            self.seen_client_order_ids
                .insert(order.client_order_id.clone(), venue_order_id.clone());
            let mut out = vec![VenueMessage::OrderAccepted {
                client_order_id: order.client_order_id.clone(),
                venue_order_id: venue_order_id.clone(),
                ts_event: ts,
            }];
            let leaves_qty = order.quantity;
            let record = OpenOrder {
                venue_order_id,
                submit: order,
                leaves_qty,
                ts_accepted: ts,
                ts_last: ts,
                ts_triggered: None,
                band_ticks,
                resting: Resting::Limit {
                    fill_trigger_px: trigger_px,
                },
                band_draw: 0,
                scanned_ns: ts,
                revision: 0,
                skip_next_ratchet: false,
            };
            match record.submit.time_in_force {
                // GTC rests and is swept; an IOC is evaluated exactly once,
                // against the acceptance-time reading, and cancels short of its
                // trigger rather than filling at a price the market never
                // reached.
                TimeInForce::Gtc | TimeInForce::Day | TimeInForce::Gtd => self.rest_open(record),
                TimeInForce::Ioc => {
                    out.push(VenueMessage::OrderCanceled {
                        client_order_id: record.submit.client_order_id.clone(),
                        venue_order_id: record.venue_order_id.clone(),
                        ts_event: ts,
                    });
                    out.extend(self.close_unrested(&record, WireOrderStatus::Canceled, ts));
                }
                TimeInForce::Fok => unreachable!("FOK rejected above"),
            }
            // Marked exemption from `push_account_snapshot`, one of three.
            // Deliberately does not consume `DropNextAccountUpdate`, and does
            // not call `plan_fill`, so neither that divergence nor a targeted
            // `PartialFillNext` is spent here: both are armed against the fill,
            // and a resting order has not had one yet. The helper would reach
            // the same verdict today, because an acceptance-and-rest batch
            // moves no ledger - but it would do so incidentally, and a future
            // event in this batch that did move one must not silently start
            // spending the arm on an order that has never traded.
            out.push(VenueMessage::AccountState(self.snapshot(ts)));
            return out;
        }

        // Order here is load-bearing. `plan_fill` consumes the targeted
        // `PartialFillNext` for this id, and it must run before the FOK decision
        // because the divergence is consumed before all-or-nothing is judged
        // against requested quantity and book capacity. A killed FOK takes its
        // targeted divergence with it, but a cut cannot turn insufficient book
        // capacity into a fill. `plan_fill` needs no venue id precisely so this
        // ordering survives: a rejected FOK must not burn its client order id.
        let planned_qty = self.plan_fill(&order, order.quantity, apply_divergences);
        let cap = self.reduce_only_cap(&order);
        let diverged_qty = cap.map_or(planned_qty, |cap| planned_qty.min(cap));
        let crossed = reading.map(|value| {
            cross_book(
                order.side,
                diverged_qty,
                price_bound,
                &value,
                increment,
                size_increment,
            )
        });
        let last_qty = crossed.map_or(diverged_qty, |outcome| outcome.filled_qty);
        // The price of the walk the diverged quantity actually makes, not of
        // the one the requested quantity would have made. A cut fill walks less
        // depth and is therefore priced better, which is what a smaller order
        // really gets, and it is why the requested walk above may not be reused
        // for pricing. A resting limit never crossed anything and books at its
        // own stated price.
        let fill_px = crossed
            .and_then(|outcome| outcome.vwap_px)
            .unwrap_or(stated_px);
        let leaves_qty = order.quantity - last_qty;

        if last_qty > Decimal::ZERO
            && let Err(reason) = self.validate_fill_funds(
                &order,
                last_qty,
                fill_px,
                Decimal::ZERO,
                LiquiditySide::Taker,
                ts,
                apply_divergences,
            )
        {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason,
                ts_event: ts,
            }];
        }

        // Judged on the requested quantity against the book's capacity within
        // this type's price bound, so a targeted `PartialFillNext` cannot turn
        // a kill into a fill - and cannot rescue one either: the divergence was
        // already consumed above, so a killed fill-or-kill still spends it
        // rather than leaving it armed to ambush a later resubmit of the id.
        if order.time_in_force == TimeInForce::Fok
            && requested_cross.is_some_and(|outcome| outcome.filled_qty < order.quantity)
        {
            return vec![VenueMessage::OrderRejected {
                client_order_id: order.client_order_id,
                reason: "fill-or-kill could not fully fill".into(),
                ts_event: ts,
            }];
        }

        // Reserve the id only now, past every reject gate (validation,
        // RejectNextSubmit, FOK). Only an accepted order reserves its id, so a
        // rejected submit can be corrected and resubmitted under the same id,
        // while a duplicate of an accepted id is caught in `validate_submit`.
        // The venue id rides along so a cancel/modify that arrives after this
        // order has gone terminal can still name it on the reject.
        let venue_order_id = self.next_venue_order_id();
        self.seen_client_order_ids
            .insert(order.client_order_id.clone(), venue_order_id.clone());

        let mut out = vec![VenueMessage::OrderAccepted {
            client_order_id: order.client_order_id.clone(),
            venue_order_id: venue_order_id.clone(),
            ts_event: ts,
        }];

        if cap == Some(Decimal::ZERO) {
            let record = OpenOrder {
                venue_order_id: venue_order_id.clone(),
                submit: order,
                leaves_qty,
                ts_accepted: ts,
                ts_last: ts,
                ts_triggered: None,
                band_ticks,
                resting: Resting::Inert,
                band_draw: 0,
                scanned_ns: ts,
                revision: 0,
                skip_next_ratchet: false,
            };
            out.push(VenueMessage::OrderCanceled {
                client_order_id: record.submit.client_order_id.clone(),
                venue_order_id,
                ts_event: ts,
            });
            out.extend(self.close_unrested(&record, WireOrderStatus::Canceled, ts));
            // Reachable from a venue-originated close: `close_at_mark` submits a
            // reduce-only market order, and a position that went flat between
            // the breach walk and this submit caps it at zero. Hence
            // `apply_divergences` rather than `true` - the venue's own flatten
            // must not spend the consumer's arm here any more than it does at the
            // fill snapshot below.
            self.push_account_snapshot(&mut out, ts, apply_divergences);
            return out;
        }

        // A zero `last_qty` means a wire-valid `PartialFillNext` fraction
        // floored below one size increment on a minimum-lot order: the grid
        // cannot represent the partial, so nothing fills (see `fill_quantity`).
        // Skip the fill entirely rather than emit a zero-qty fill or silently
        // promote it to a full fill - the order simply rests (GTC) or cancels
        // (IOC) on its full `leaves_qty`, and a FOK was already rejected above
        // because that same `leaves_qty` is the whole order. `last_qty == 0`
        // only ever happens under an armed partial (the clean path fills fully),
        // so this never perturbs a normal submit. An armed `DuplicateNextFill`
        // is left in place: it applies to a fill, and no fill was produced.
        if last_qty > Decimal::ZERO {
            if let Some(booked_fill) = booked_fill {
                *booked_fill = last_qty;
            }
            let fill = self.commit_fill(
                &order,
                &venue_order_id,
                last_qty,
                leaves_qty,
                fill_px,
                LiquiditySide::Taker,
                ts,
                apply_divergences,
            );
            out.extend(fill);
            // Before this order is routed to rest or close: a sibling reaped
            // here is off the book by the time anything else looks at it, and
            // the order's own record is untouched by the linkage.
            //
            // Not for a group member, and this is load-bearing rather than an
            // optimization. `Ouo` subtracts the filled quantity from each
            // sibling still resting, so it is not idempotent: applying it here
            // and again in `on_submit_group`'s closing pass shrinks a sibling
            // that was already on the book by twice the fill. For a two-leg
            // bracket sent stop-first that drove the stop's leaves to zero and
            // cancelled it, leaving the position naked - the mirror image of
            // the hazard the group frame was built to close, and reachable only
            // through one of the two member orderings. The group applies every
            // filled member's rule exactly once, in the closing pass, once all
            // members are on the book.
            if group.is_empty() {
                out.extend(self.apply_linkage_after_fill(&order, last_qty, ts));
            }
        }

        // Freeze the accepted order's state once, then route it: rest it
        // (GTC remainder), or close it into the terminal truth store (full
        // fill, or an IOC's canceled remainder) so a `QueryOrders` reply can
        // attest to it after it leaves the book.
        let resting = if rests_as_limit {
            Resting::Limit {
                fill_trigger_px: trigger_px,
            }
        } else {
            Resting::Inert
        };
        let mut record = OpenOrder {
            venue_order_id,
            submit: order,
            leaves_qty,
            ts_accepted: ts,
            ts_last: ts,
            ts_triggered: None,
            band_ticks,
            resting,
            band_draw: 0,
            scanned_ns: ts,
            revision: 0,
            skip_next_ratchet: false,
        };
        if leaves_qty > Decimal::ZERO && cap.is_some_and(|cap| cap < planned_qty) {
            out.push(VenueMessage::OrderCanceled {
                client_order_id: record.submit.client_order_id.clone(),
                venue_order_id: record.venue_order_id.clone(),
                ts_event: ts,
            });
            out.extend(self.close_unrested(&record, WireOrderStatus::Canceled, ts));
        } else if leaves_qty > Decimal::ZERO && record.submit.order_type == OrderType::Market {
            // A market order has no resting price, so no time in force can
            // convert its remainder into a resting order - a price the venue
            // invented is exactly what crossing removes. The remainder is
            // cancelled under every one of them, which is the protection-band
            // behaviour a real venue shows and the one place a market order
            // partially fills.
            //
            // Reached whenever the walk left something behind, whether the
            // ladder exhausted or a targeted `PartialFillNext` cut the fill;
            // the warn names the exhausted case because that is the one an
            // operator can act on, and a diverged cut is already visible as the
            // divergence it was armed as.
            let reason = if requested_cross.is_some_and(|outcome| outcome.exhausted) {
                "insufficient displayed depth"
            } else {
                "market remainder cancelled"
            };
            tracing::warn!(client_order_id = %record.submit.client_order_id, reason);
            out.push(VenueMessage::OrderCanceled {
                client_order_id: record.submit.client_order_id.clone(),
                venue_order_id: record.venue_order_id.clone(),
                ts_event: ts,
            });
            out.extend(self.close_unrested(&record, WireOrderStatus::Canceled, ts));
        } else if leaves_qty > Decimal::ZERO {
            // Every partial increments `band_draw`, and the sweep is not the
            // only place a partial happens: a marketable-on-arrival limit cut
            // short by an armed `PartialFillNext` leaves a remainder that is a
            // NEW tranche, so it draws a fresh queue position around the
            // unchanged price with the band it was accepted under.
            if last_qty > Decimal::ZERO && rests_as_limit {
                record.band_draw = 1;
                record.resting = Resting::Limit {
                    fill_trigger_px: draw_trigger(
                        self.fill_seed,
                        &record.submit,
                        stated_px,
                        increment,
                        band_ticks,
                        1,
                    ),
                };
            }
            match record.submit.time_in_force {
                TimeInForce::Gtc | TimeInForce::Day | TimeInForce::Gtd => {
                    self.rest_open(record);
                }
                TimeInForce::Ioc | TimeInForce::Fok => {
                    out.push(VenueMessage::OrderCanceled {
                        client_order_id: record.submit.client_order_id.clone(),
                        venue_order_id: record.venue_order_id.clone(),
                        ts_event: ts,
                    });
                    out.extend(self.close_unrested(&record, WireOrderStatus::Canceled, ts));
                }
            }
        } else {
            out.extend(self.close_unrested(&record, WireOrderStatus::Filled, ts));
        }

        // Spells the rule itself rather than calling `push_account_snapshot`,
        // and its doc names this site: the helper has no argument for the
        // `last_qty > 0` carve-out below, which is a statement about what the
        // arm was aimed at rather than about whether the batch moved anything.
        //
        // Untargeted: applies to this submit's account-state snapshot. Scanned
        // for the same head-of-line-blocking reason as the duplicate divergence.
        // Gated on an actual execution: a zero `last_qty` (a partial floored
        // below one size increment) fills nothing, so the order either merely
        // comes to rest - the one carve-out, an arm spent there could never
        // reach the fill it was aimed at - or, as an IOC, cancels without ever
        // having held anything, which moves no ledger either. Both keep the
        // arm for the transition the author armed it against.
        let drop_update = apply_divergences
            && last_qty > Decimal::ZERO
            && self
                .take_armed(|d| matches!(d, Divergence::DropNextAccountUpdate {}))
                .is_some();
        if !drop_update {
            out.push(VenueMessage::AccountState(self.snapshot(ts)));
        }
        out
    }

    /// Apply a batch of off-lock walk results and execute every order the tape
    /// printed through the trigger of.
    ///
    /// Each result is matched back to a still-resting order whose `revision`
    /// AND `scanned_ns` both still equal what the walk was planned against;
    /// anything cancelled, filled, repriced, amended or already
    /// advanced by an overlapping pass is dropped. That check, not liveness, is
    /// what makes walking the tape off the engine lock safe: two overlapping
    /// walks naming one order would otherwise both credit the span they share.
    ///
    /// Returns the batch's events and the number of orders it emitted any event
    /// for, which is what the caller reserves delivery bytes against - a scan
    /// the tape did not satisfy produces no bytes, so reserving for it would
    /// grow the request with the open-order count against a fixed budget. Fills
    /// are not the only bytes: a stop-limit that triggers and rests writes an
    /// `OrderTriggered` and nothing else, and counting only fills would leave
    /// that frame unreserved.
    ///
    /// Runs on the identity clock; the sweeper calls `apply_scans_on_clock`
    /// with the swept boat's.
    pub fn apply_scans(&mut self, results: &[ScanResult], ts: u64) -> (Vec<VenueMessage>, usize) {
        let (events, emitted, _) =
            self.apply_scans_on_clock(results, ts, mogwai_protocol::SimClock::identity());
        (events, emitted)
    }

    /// Cancel every resting order whose time-in-force has run out.
    ///
    /// Time-driven and nothing to do with triggers, which is why it is its own
    /// pass rather than a branch of the trigger walk: a `Gtd` limit nothing ever
    /// approached must still stop resting at its instant, and a `Day` order must
    /// stop resting at the session boundary whether or not the tape came near
    /// it.
    ///
    /// Scoped to `symbol`, the instrument of the river whose clock `now_ns` was
    /// read on, and to nothing else. A ledger rides several rivers at one
    /// speed, but each boat's clock is anchored on the wall instant it was
    /// placed, so one river's now says nothing about another's: a pass on a
    /// river placed earlier used to expire a good-till-date order on one placed
    /// later before that river had walked the span in which the order could
    /// still fill. An order on a symbol no seat is reading is not stranded
    /// here: the sweep cancels unreadable orders and a return retires them.
    ///
    /// `closes` are the instants in the swept span at which `symbol`'s session
    /// went from open to shut, enumerated by the calendar rather than inferred
    /// from openness at the span's two ends, which missed a close followed by a
    /// reopen inside one span. A day order expires at a close only if it was
    /// accepted before it: an order placed after Friday's close must not die
    /// for that close merely because the pass that books it ran late. An
    /// instrument with no calendar supplies no closes - so a day order on a
    /// 24/7 symbol rests like a `Gtc`, which is the honest answer: with no
    /// session to end there is no instant to expire at, and inventing one
    /// (midnight UTC, say) would expire orders at a time the market they trade
    /// has never heard of.
    pub fn expire_orders(
        &mut self,
        now_ns: u64,
        symbol: &str,
        closes: &[u64],
        ts: u64,
    ) -> Vec<VenueMessage> {
        let expired: Vec<String> = self
            .open
            .iter()
            .filter(|order| order.submit.symbol.as_ref() == symbol)
            .filter(|order| match order.submit.time_in_force {
                TimeInForce::Gtd => order
                    .submit
                    .expire_time
                    .is_some_and(|expire_at| now_ns >= expire_at),
                TimeInForce::Day => closes.iter().any(|close| order.ts_accepted < *close),
                _ => false,
            })
            .map(|order| order.submit.client_order_id.clone())
            .collect();
        let mut out = Vec::new();
        for client_order_id in expired {
            let Some(pos) = self.open.position(&client_order_id) else {
                continue;
            };
            let order = self.open[pos].clone();
            let reaped = self.close_out(pos, &order, WireOrderStatus::Expired, ts);
            // Expired, not Canceled. Nobody cancelled this order: the consumer
            // stated its lifetime at submit and the clock reached the end of
            // it. Reporting a cancel says an actor pulled the order, which is
            // a different fact about the venue and the one a host would act on
            // when reconciling. This used to report `Canceled` on the argument
            // that no consumer matched the difference; that argument is the
            // one the order-type completeness ruling overturned, since the
            // venue's surface is not sized against a consumer's current
            // catalog.
            tracing::debug!(
                client_order_id = %order.submit.client_order_id,
                time_in_force = ?order.submit.time_in_force,
                "resting order expired",
            );
            out.push(VenueMessage::OrderExpired {
                client_order_id: order.submit.client_order_id.clone(),
                venue_order_id: order.venue_order_id.clone(),
                ts_event: ts,
            });
            // An expired parent is a parent that will never fill; `close_out`
            // already decided that and reaped accordingly.
            out.extend(reaped);
        }
        if !out.is_empty() {
            // An expiry frees a hold, so this batch moves the ledger and
            // owes the snapshot under the same rule a fill does - including the
            // `DropNextAccountUpdate` half, which this site used to skip. It
            // was the last unconditional push outside the two marked
            // exemptions: an operator could arm the arm, watch a GTD order
            // expire, and be handed the fresh balances anyway. True, though the
            // clock rather than a consumer drives it: the arm is armed against an
            // order leaving the book, which is exactly what an expiry is, and
            // `an_expiry_obeys_drop_next_account_update` pins that.
            self.push_account_snapshot(&mut out, ts, true);
        }
        out
    }

    /// Advance every resting `TrailingStopMarket` whose trigger the tape has
    /// left behind, against the extreme its side follows.
    ///
    /// A sell trail rises with the high and never falls back; a buy trail falls
    /// with the low and never rises. That one-way movement is the whole
    /// mechanism - a trigger that retreated would be a stop somebody keeps
    /// amending, not a trailing stop - so the candidate is only taken when it
    /// improves on where the trigger already is.
    ///
    /// The trigger is moved on both the resting state and the submit, because
    /// the order's hold is derived from the submit and a trail that moved
    /// only the scan predicate would hold the wrong amount.
    ///
    /// `extremes` carries, per symbol, the highest and lowest price the tape
    /// reached since the last pass - not the closing mark. That is what gives
    /// the trail tick resolution: a sell trail tracks the running high and a buy
    /// trail the running low, both monotone, so the maximum over a span's ticks
    /// IS the span's high and ratcheting once against it is bit-for-bit what
    /// ratcheting per tick would have produced. A symbol with no span (a river
    /// that printed nothing, or a symbol the tape did not cover) falls back to
    /// its mark, which is the pre-extremes behaviour and the honest answer when
    /// there is no finer evidence.
    ///
    /// Answers whether the ratchets moved the account's order holds. A buy
    /// trail holds its notional at the trigger, so ratcheting it moves the
    /// ledger, and the pass owes the snapshot that publishes it: on a spot pair
    /// nothing else in the pass would, because a spot pair has no marked
    /// position. The holds are compared whole rather than per order, because a
    /// margin-equity sell's refresh rebuilds the aggregate hold.
    pub(crate) fn ratchet_trailing_stops(
        &mut self,
        marks: &[(mogwai_protocol::Symbol, Decimal)],
        extremes: &[(mogwai_protocol::Symbol, Decimal, Decimal)],
        ts: u64,
    ) -> bool {
        // Taken at the first ratchet, so a pass that moves no trail pays
        // nothing for the comparison.
        let mut holds_before: Option<HashMap<String, Decimal>> = None;
        for (symbol, mark) in marks {
            let span = extremes
                .iter()
                .find(|(candidate, _, _)| candidate == symbol)
                .map(|(_, high, low)| (*high, *low));
            let positions: Vec<usize> = self
                .open
                .iter()
                .enumerate()
                .filter(|(_, order)| {
                    order.submit.order_type.trails()
                        && order.submit.symbol == *symbol
                        && matches!(order.resting, Resting::Conditional { .. })
                })
                .map(|(pos, _)| pos)
                .collect();
            for pos in positions {
                // A trail armed during this pass sits the pass out: the
                // per-symbol extremes straddle its activation, and its scan
                // window just restarted - ratcheting it against evidence from
                // before that restart is what the restart disclaimed. The
                // flag is consumed here so the next pass ratchets normally.
                if self.open[pos].skip_next_ratchet {
                    self.open[pos].skip_next_ratchet = false;
                    continue;
                }
                let order = &self.open[pos];
                let Some(offset) = order.submit.trail_offset else {
                    continue;
                };
                let Resting::Conditional { stop_px, toward } = order.resting else {
                    continue;
                };
                // The price this side's trail follows: the span's high for a
                // sell, its low for a buy - the extreme the trail would have
                // ratcheted to had it seen every tick. Without a span, the
                // closing mark.
                let followed = match (order.submit.side, span) {
                    (Side::Sell, Some((high, _))) => high,
                    (Side::Buy, Some((_, low))) => low,
                    (_, None) => *mark,
                };
                let candidate = match order.submit.side {
                    Side::Sell => followed.checked_sub(offset),
                    Side::Buy => followed.checked_add(offset),
                };
                let Some(candidate) = candidate else {
                    continue;
                };
                let improves = match order.submit.side {
                    Side::Sell => candidate > stop_px,
                    Side::Buy => candidate < stop_px,
                };
                if !improves {
                    continue;
                }
                // A trailing stop limit carries its limit `limit_offset` from
                // its own trigger, so the limit ratchets with it. Derived
                // through the same function the accept path uses. An offset
                // that overflows or drives the limit non-positive leaves the
                // trigger where it was rather than moving one of the two: a
                // trigger that advanced without its limit would rest at a price
                // the consumer never agreed to.
                let trailing_limit = if order.submit.order_type == OrderType::TrailingStopLimit {
                    match order.submit.limit_offset.and_then(|gap| {
                        OrderType::trailing_limit_px(order.submit.side, candidate, gap)
                    }) {
                        Some(limit) if limit > Decimal::ZERO => Some(limit),
                        _ => continue,
                    }
                } else {
                    None
                };
                let before = order.clone();
                if holds_before.is_none() {
                    holds_before = Some(self.order_holds.clone());
                }
                let order = &mut self.open[pos];
                order.submit.trigger_price = Some(candidate);
                if let Some(limit) = trailing_limit {
                    order.submit.price = Some(limit);
                }
                order.resting = Resting::Conditional {
                    stop_px: candidate,
                    toward,
                };
                // The trigger window restarts, exactly as an amend restarts a
                // limit's: a span walked against the old trigger says nothing
                // about the new one.
                order.scanned_ns = ts;
                order.revision = order.revision.saturating_add(1);
                order.ts_last = ts;
                self.refresh_open_hold(pos, &before);
            }
        }
        holds_before.is_some_and(|holds| holds != self.order_holds)
    }

    /// As `apply_scans`, on the clock of the boat whose sweep produced these
    /// results. The sweeper walks one boat at a time and every `ts` here was
    /// sampled on that boat, so the fee surcharge is judged on it.
    pub fn apply_scans_on_clock(
        &mut self,
        results: &[ScanResult],
        ts: u64,
        sim: mogwai_protocol::SimClock,
    ) -> (Vec<VenueMessage>, usize, bool) {
        self.event_sim = sim;
        if cfg!(debug_assertions) {
            self.reconcile_order_holds();
        }
        let mut out = Vec::new();
        let mut emitted = 0;
        let mut cash_released = false;
        // Hits apply in tape order, so a sale credit maturing between two hits
        // is spendable by the later one and by no earlier one. Tape order is
        // the record order inside an instant too, not just the timestamp: two
        // one-cancels-the-other exits hit by different prints at one instant
        // are decided by the earlier print, never by which scan was listed
        // first. Orders hit by the very same print keep the order given, which
        // is `pending_scans` order. Scan order is frontier order, which says
        // nothing about where on the tape each hit landed. Results without a
        // hit only move a frontier and touch no funds, so where they sort does
        // not matter.
        let mut order: Vec<&ScanResult> = results.iter().collect();
        order.sort_by_key(|result| {
            result
                .hit
                .as_ref()
                .map_or((u64::MAX, u64::MAX), |hit| (hit.ts_ns, hit.seq))
        });
        for result in order {
            // A walk is shared by every scan on a river and reports one reached
            // instant for all of them, which can sit below a scan that started
            // later - the walk stopped on another scan's hit, or on its budget,
            // before this scan's span began. Such a result proved nothing for
            // this order, and taking its `scanned_to_ns` would move the frontier
            // backwards over evidence the order already excluded, prints before
            // its acceptance or its tranche among them. A result with a hit
            // always lies past its own `from_ns`, so only the empty kind is
            // dropped.
            if result.hit.is_none() && result.scanned_to_ns <= result.from_ns {
                continue;
            }
            let Some(pos) = self.open.position(&result.client_order_id).filter(|pos| {
                let order = &self.open[*pos];
                order.revision == result.revision && order.scanned_ns == result.from_ns
            }) else {
                continue;
            };
            // Credits due strictly before this hit settle before it reads
            // buying power, and only for a hit that is still this order's: a
            // stale result proves nothing about the tape and must not move
            // cash. A credit due at the hit's own instant does not settle here:
            // hits at an instant commit first, then cash maturity, which the
            // caller's release through its proven cut performs.
            if let Some(hit) = result.hit.as_ref()
                && hit.ts_ns > 0
            {
                cash_released |= self.release_settled_cash(hit.ts_ns - 1);
            }
            let resting = self.open[pos].resting;
            if let (Resting::Conditional { .. }, Some(hit)) = (resting, result.hit.as_ref()) {
                // The product resumes from the hit's own instant, exclusive, the
                // same rule an activation's armed survivor and a command's new
                // order follow: whatever is born at an instant is exposed only
                // to evidence strictly after it. The triggering print itself is
                // offered through `hit` already. The walk's reached instant
                // would be wrong both ways: it sits below the hit, so the
                // product would be offered prints that predate it, and the
                // trigger print a second time.
                out.extend(self.on_trigger(pos, hit, ts, hit.ts_ns));
                emitted += 1;
                continue;
            }
            if let (Resting::Unactivated { .. }, Some(hit)) = (resting, result.hit.as_ref()) {
                // The activation touch. The armed survivor resumes from the
                // hit's own instant, not the walk's reached instant: the
                // seeded trigger was derived from this print, and the span
                // between it and where the walk stopped was walked against
                // the activation predicate, which says nothing about the
                // freshly seeded stop.
                out.extend(self.on_activate(pos, hit, ts, hit.ts_ns));
                emitted += 1;
                continue;
            }
            let (submit, venue_order_id, leaves) = {
                let order = &mut self.open[pos];
                // The frontier advances to exactly where the walk reached, which
                // a spent drain budget may leave short of the pass's target, so
                // a truncated pass loses no span rather than skipping over it.
                order.scanned_ns = result.scanned_to_ns;
                order.revision = order.revision.saturating_add(1);
                (
                    order.submit.clone(),
                    order.venue_order_id.clone(),
                    order.leaves_qty,
                )
            };
            if result.hit.is_none() {
                continue;
            }
            // Sized off the leaves, never `submit.quantity`: a swept order may
            // already be partly filled or have been amended, and multiplying a
            // partial-fill fraction by the original quantity would over-fill.
            let planned_qty = self.plan_fill(&submit, leaves, true);
            let cap = self.reduce_only_cap(&submit);
            let last_qty = cap.map_or(planned_qty, |cap| planned_qty.min(cap));
            let new_leaves = leaves - last_qty;
            if cap == Some(Decimal::ZERO) {
                let order = self.open[pos].clone();
                let reaped = self.close_out(pos, &order, WireOrderStatus::Canceled, ts);
                out.push(VenueMessage::OrderCanceled {
                    client_order_id: submit.client_order_id,
                    venue_order_id,
                    ts_event: ts,
                });
                out.extend(reaped);
                emitted += 1;
                continue;
            }
            let fill_px = submit
                .price
                .expect("validated resting limit carries a price");
            // The order is resting, so `free_balance` has already had its own
            // hold subtracted; adding it back is what keeps a fully funded
            // order from failing its own fill against its own hold.
            let held = self.hold_for(&submit, leaves, fill_px);
            if let Err(reason) = self.validate_fill_funds(
                &submit,
                last_qty,
                fill_px,
                held,
                LiquiditySide::Maker,
                ts,
                true,
            ) {
                tracing::warn!(client_order_id = %submit.client_order_id, %reason, "resting order canceled at funds check");
                let order = self.open[pos].clone();
                let reaped = self.close_out(pos, &order, WireOrderStatus::Canceled, ts);
                out.push(VenueMessage::OrderCanceled {
                    client_order_id: submit.client_order_id,
                    venue_order_id,
                    ts_event: ts,
                });
                out.extend(reaped);
                emitted += 1;
                continue;
            }
            if last_qty > Decimal::ZERO {
                out.extend(self.commit_fill(
                    &submit,
                    &venue_order_id,
                    last_qty,
                    new_leaves,
                    fill_px,
                    LiquiditySide::Maker,
                    ts,
                    true,
                ));
                emitted += 1;
            }
            // Between results, never after the loop. Two legs of one bracket can
            // both be in this batch, and a sibling reaped after the loop would
            // already have filled against the same span of tape.
            //
            // Position indices do not survive it - `OpenBook::remove` swaps - and
            // they do not have to: every later iteration looks its own order up
            // again by client order id. The `pos` captured above is not used past
            // this point, and must not be.
            //
            // No `emitted` increment: linkage only ever runs off a fill, and the
            // fill already counted this order once - the per-order hold
            // `swept_fill_max_bytes` charges includes the linkage allowance.
            if last_qty > Decimal::ZERO {
                let linkage = self.apply_linkage_after_fill(&submit, last_qty, ts);
                out.extend(linkage);
            }
            let Some(pos) = self.open.position(&submit.client_order_id) else {
                // The order that just filled was itself reaped by its own
                // linkage - impossible today, since an order never links itself
                // and its own record is not touched above, but the lookup is
                // what makes that a checked fact rather than an assumption.
                continue;
            };
            if new_leaves > Decimal::ZERO && cap.is_some_and(|cap| cap < planned_qty) {
                let order = self.open[pos].clone();
                let reaped = self.close_out(pos, &order, WireOrderStatus::Canceled, ts);
                out.push(VenueMessage::OrderCanceled {
                    client_order_id: order.submit.client_order_id,
                    venue_order_id: order.venue_order_id,
                    ts_event: ts,
                });
                out.extend(reaped);
            } else if new_leaves > Decimal::ZERO {
                let before = self.open[pos].clone();
                let order = &mut self.open[pos];
                order.leaves_qty = new_leaves;
                order.ts_last = ts;
                // An execution starts a new tranche, so the remainder draws a
                // fresh trigger around the unchanged price and re-covers the
                // span from here. Without this the remainder would rest already
                // triggered and the next pass would fill it for free - the band
                // would leak open on precisely the orders it most has to hold.
                // Each tranche has to be traded through on its own, and gets a
                // fresh queue position while it waits.
                //
                // A zero-quantity result - a `PartialFillNext` floored below one
                // size increment - opened no tranche, so it must touch neither
                // the draw nor the frontier. Resetting `scanned_ns` to `ts`
                // there would discard the span between where a truncated drain
                // budget actually reached and `ts`, skipping prints no pass
                // would ever look at again. Only a real execution earns the
                // reset, because only a real execution starts covering from
                // here.
                if last_qty > Decimal::ZERO {
                    order.band_draw = order.band_draw.saturating_add(1);
                    order.resting = Resting::Limit {
                        fill_trigger_px: draw_trigger(
                            self.fill_seed,
                            &order.submit,
                            order.submit.price.expect("validated limit carries a price"),
                            self.instruments[&order.submit.symbol].price_increment,
                            order.band_ticks,
                            order.band_draw,
                        ),
                    };
                    order.scanned_ns = ts;
                }
                order.revision = order.revision.saturating_add(1);
                self.refresh_open_hold(pos, &before);
            } else {
                let order = self.open[pos].clone();
                out.extend(self.close_out(pos, &order, WireOrderStatus::Filled, ts));
            }
        }
        // A single snapshot for the whole batch, taken after every transition it
        // booked - which is what `sizing::swept_fill_max_bytes` bounds. A pass
        // whose only transitions were hold-freeing cancels still owes
        // it, so the test is "did anything move the ledger", not "did anything
        // fill".
        // The outer test is not redundant with the helper's. A sweep pass runs
        // on every clock tick and routinely produces events that move nothing -
        // an `OrderTriggered`, an acceptance - and this path must stay silent
        // for those rather than stamp an unchanged account onto every tick,
        // which is what `swept_fill_max_bytes` sizes against. What the helper
        // owns here is the `DropNextAccountUpdate` half.
        if account_changed(&out) {
            // True for the same reason the expiry pass passes it: a swept fill
            // or a funds-check eviction is an order executing or leaving the
            // book, which is precisely what the arm names.
            self.push_account_snapshot(&mut out, ts, true);
        }
        if cfg!(debug_assertions) {
            self.reconcile_order_holds();
        }
        (out, emitted, cash_released)
    }

    /// Whether the venue has seen this order execute at all - the predicate a
    /// child's release waits on.
    ///
    /// "Filled" is deliberately not the test. A parent that filled partially and
    /// was then cancelled did execute, and its child was released at that fill;
    /// reading only the terminal status would call such a parent unfillable and
    /// refuse a resubmitted child that the venue had already honoured one of.
    fn has_filled(&self, client_order_id: &str) -> bool {
        if let Some(pos) = self.open.position(client_order_id) {
            let order = &self.open[pos];
            return order.leaves_qty < order.submit.quantity;
        }
        self.closed.get(client_order_id).is_some_and(|info| {
            info.status == WireOrderStatus::Filled || info.filled_qty > Decimal::ZERO
        })
    }

    /// Every still-held child of this order, by client order id.
    pub(crate) fn held_children_of(&self, parent: &str) -> Vec<ClientOrderId> {
        self.open
            .iter()
            .filter(|order| {
                matches!(order.resting, Resting::Held) && order.parent_order_id() == Some(parent)
            })
            .map(|order| order.submit.client_order_id.clone())
            .collect()
    }

    /// What one order's fill does to the orders it is linked to, applied where
    /// the fill is committed rather than on a later sweep.
    ///
    /// The timing is the whole point and it is why this is not a periodic reap:
    /// two legs of one bracket can both be swept in a single batch, so a stop
    /// reaped after the batch would already have filled against the same span of
    /// tape that filled its take-profit. The caller applies this between
    /// results, so a sibling cancelled here is off the book before the next
    /// result is even looked up.
    ///
    /// Two independent things happen, in this order:
    ///
    /// 1. Release. Every held child of this order becomes live, whatever rule
    ///    the parent carries - a child waits on its parent's execution, not on a
    ///    contingency value. Release emits an `OrderUpdated`: status stays
    ///    accepted, but scan eligibility, the hold and the order's revision all
    ///    change, so silence would leave a wire consumer unable to tell held
    ///    from live.
    /// 2. The rule. `Oco` cancels every named sibling still resting; `Ouo`
    ///    shrinks each by the quantity just filled and cancels the ones that
    ///    reach zero. `Oto` and `NoContingency` do neither - an OTO parent's
    ///    whole effect is the release above.
    ///
    /// Deliberately emits no `AccountState`: the caller owns the batch's single
    /// snapshot, so a linkage that freed holds is reflected in a snapshot
    /// taken after it rather than in one of its own.
    pub(crate) fn apply_linkage_after_fill(
        &mut self,
        order: &SubmitOrder,
        last_qty: Decimal,
        ts: u64,
    ) -> Vec<VenueMessage> {
        let mut out = Vec::new();
        for child in self.held_children_of(&order.client_order_id) {
            if let Some(released) = self.release_child(&child, ts) {
                out.push(released);
            }
        }
        let Some(link) = order.link.as_ref() else {
            return out;
        };
        match link.contingency {
            Contingency::NoContingency | Contingency::Oto => {}
            Contingency::Oco => {
                for sibling in &link.linked_order_ids {
                    let Some(pos) = self.open.position(sibling) else {
                        self.note_absent_sibling(&order.client_order_id, sibling, "Oco");
                        continue;
                    };
                    let canceled = self.open[pos].clone();
                    let reaped = self.close_out(pos, &canceled, WireOrderStatus::Canceled, ts);
                    tracing::debug!(
                        filled = %order.client_order_id,
                        sibling = %canceled.submit.client_order_id,
                        "one-cancels-the-other: sibling reaped at the fill",
                    );
                    out.push(VenueMessage::OrderCanceled {
                        client_order_id: canceled.submit.client_order_id.clone(),
                        venue_order_id: canceled.venue_order_id.clone(),
                        ts_event: ts,
                    });
                    out.extend(reaped);
                }
            }
            Contingency::Ouo => {
                for sibling in &link.linked_order_ids {
                    let Some(pos) = self.open.position(sibling) else {
                        self.note_absent_sibling(&order.client_order_id, sibling, "Ouo");
                        continue;
                    };
                    let before = self.open[pos].clone();
                    let new_total = before.submit.quantity.saturating_sub(last_qty);
                    let new_leaves = before.leaves_qty.saturating_sub(last_qty);
                    if new_leaves <= Decimal::ZERO {
                        let reaped = self.close_out(pos, &before, WireOrderStatus::Canceled, ts);
                        out.push(VenueMessage::OrderCanceled {
                            client_order_id: before.submit.client_order_id.clone(),
                            venue_order_id: before.venue_order_id.clone(),
                            ts_event: ts,
                        });
                        out.extend(reaped);
                        continue;
                    }
                    let updated = {
                        let sibling = &mut self.open[pos];
                        sibling.submit.quantity = new_total;
                        sibling.leaves_qty = new_leaves;
                        sibling.ts_last = ts;
                        // No revision bump: a shrink moves neither the
                        // sibling's predicate nor its frontier, so a hit the
                        // same walk found for it is still a true hit, and the
                        // swept-fill path sizes it from the live leaves, cap
                        // and funds at apply. Dropping it would only defer it:
                        // the frontier is unmoved, so the next walk finds the
                        // same print again and applies it after everything a
                        // later group committed at or past its instant.
                        // A consumer amend is different, and still bumps.
                        VenueMessage::OrderUpdated {
                            client_order_id: sibling.submit.client_order_id.clone(),
                            venue_order_id: sibling.venue_order_id.clone(),
                            quantity: new_total,
                            price: sibling.submit.price,
                            trigger_price: sibling.submit.trigger_price,
                            leaves_qty: new_leaves,
                            ts_event: ts,
                        }
                    };
                    self.refresh_open_hold(pos, &before);
                    out.push(updated);
                }
            }
        }
        out
    }

    /// A linkage rule found a sibling it names not on the book, which used to be
    /// a silent `continue` and is now said out loud.
    ///
    /// There are two causes and they are not equally innocent. The ordinary one
    /// is a sibling already terminal - filled, cancelled, or reaped by an
    /// earlier rule in this same batch - and there is genuinely nothing to do,
    /// which is why this is a `debug` and not a warning. The dangerous one is a
    /// sibling that has not been admitted yet, which is what a per-leg
    /// submission of a bracket produces: the rule adjusts nothing, and the
    /// sibling then arrives at full size with the position already open. That
    /// second case is what `Command::SubmitOrderGroup` exists to make
    /// unreachable, and this line is what makes it visible when a consumer takes
    /// the per-leg route anyway.
    ///
    /// It is a log rather than a refusal because a rule cannot tell the two
    /// causes apart from where it stands - both look like an id that is not in
    /// `open` - and refusing the innocent one would break every ordinary
    /// bracket at its second leg.
    fn note_absent_sibling(&self, filled: &str, sibling: &str, rule: &str) {
        let terminal = self.closed.contains_key(sibling);
        tracing::debug!(
            %filled,
            %sibling,
            %rule,
            terminal,
            "linkage named a sibling that is not on the book; if it was never admitted, the rule \
             adjusted nothing and the sibling will arrive at full size - submit linked orders as \
             one SubmitOrderGroup",
        );
    }

    /// Promote a held child to the state it would have rested in had it been
    /// submitted standalone, and place the hold it did not have
    /// while it waited.
    ///
    /// The draw is fresh (`band_draw` advances), because a queue position earned
    /// at submit is not one a child sitting out its parent's execution kept, and
    /// the scan frontier starts at the release instant: the span before it was
    /// walked against an order that could not fill.
    fn release_child(&mut self, client_order_id: &str, ts: u64) -> Option<VenueMessage> {
        let pos = self.open.position(client_order_id)?;
        let before = self.open[pos].clone();
        let increment = self
            .instruments
            .get(&before.submit.symbol)
            .map_or(Decimal::ZERO, |def| def.price_increment);
        let band_draw = before.band_draw.saturating_add(1);
        let resting = if before.submit.order_type.is_conditional() {
            match (before.submit.trigger_price, before.submit.activation_price) {
                (Some(stop_px), _) => Resting::Conditional {
                    stop_px,
                    toward: before.submit.order_type.triggers_toward(),
                },
                // A trailing child that stated an activation level instead of
                // a trigger: its parent's fill releases it into the same
                // awaiting-activation state a standalone submit would have
                // rested in. Mapping it to `Inert` - the pre-activation
                // behaviour of this arm - stranded it forever, since an inert
                // order is never scanned and activation is a scan.
                (None, Some(activation_px)) if before.submit.order_type.trails() => {
                    Resting::Unactivated { activation_px }
                }
                (None, _) => Resting::Inert,
            }
        } else {
            match before.submit.price {
                Some(price) => Resting::Limit {
                    fill_trigger_px: draw_trigger(
                        self.fill_seed,
                        &before.submit,
                        price,
                        increment,
                        before.band_ticks,
                        band_draw,
                    ),
                },
                None => Resting::Inert,
            }
        };
        {
            let child = &mut self.open[pos];
            child.resting = resting;
            child.band_draw = band_draw;
            child.scanned_ns = ts;
            child.revision = child.revision.saturating_add(1);
            child.ts_last = ts;
        }
        self.refresh_open_hold(pos, &before);
        tracing::debug!(child = %client_order_id, "order-list child released by its parent's fill");
        let child = &self.open[pos];
        Some(VenueMessage::OrderUpdated {
            client_order_id: child.submit.client_order_id.clone(),
            venue_order_id: child.venue_order_id.clone(),
            quantity: child.submit.quantity,
            price: child.submit.price,
            trigger_price: child.submit.trigger_price,
            leaves_qty: child.leaves_qty,
            ts_event: ts,
        })
    }

    /// Freeze a terminal order into the truth store and reap the held children
    /// its own terminality has just orphaned. The single home of that rule.
    ///
    /// `record` is the copy that goes into the store - the caller's own where
    /// it has mutated it (a triggered order's leaves), the book's otherwise -
    /// and `pos` is where the order still sits on the book. The invariant used
    /// to be maintained by remembering at ten sites and was missed at six of
    /// them: the reduce-only cap-zero cancels, the post-only trigger
    /// rejection, the trigger-time and resting funds cancels, and the silent
    /// control-plane cancel all took an order terminal while leaving any
    /// `Resting::Held` child of it waiting for a release nothing could ever
    /// perform.
    ///
    /// The set this covers, stated exactly, because a comment claiming a wider
    /// set than it has is how the rule got lost the first time. Every terminal
    /// path that closes an order the consumer submitted routes through here or
    /// through `close_unrested` - including the several whose reap is provably
    /// a no-op because the order filled, since a site that skips the call on
    /// the strength of an early return three hundred lines up is maintained by
    /// remembering again. The one path that does not is `reap_children_of`
    /// itself, which closes the children: it must not re-enter, and it carries
    /// the generation walk in its own worklist instead.
    ///
    /// Returns the child cancellations, which the caller emits after its own
    /// terminal event so the wire reads parent-then-children.
    pub(crate) fn close_out(
        &mut self,
        pos: usize,
        record: &OpenOrder,
        status: WireOrderStatus,
        ts: u64,
    ) -> Vec<VenueMessage> {
        self.take_open(pos);
        self.close_unrested(record, status, ts)
    }

    /// `close_out` for an order that never reached the book - a submit that
    /// closed inside `on_submit_from`. It can still be a parent: a group may
    /// name its parent after a child (`validate_link` admits the forward
    /// reference on purpose), so the child is already resting `Held` when the
    /// parent's own submit cancels it out.
    fn close_unrested(
        &mut self,
        record: &OpenOrder,
        status: WireOrderStatus,
        ts: u64,
    ) -> Vec<VenueMessage> {
        self.record_closed(record, status, ts);
        // Asked after `record_closed`, so the store answers for an order that
        // is no longer on the book. A parent that filled at all can still
        // release its children, so only a wholly unfilled terminal reaps.
        if self.has_filled(&record.submit.client_order_id) {
            return Vec::new();
        }
        self.reap_children_of(vec![record.submit.client_order_id.clone()], ts)
    }

    /// Cancel every held child of an order that has gone terminal without ever
    /// filling, so a bracket whose entry was cancelled does not leave its exits
    /// waiting for a release that can never come.
    ///
    /// Iterative over a worklist rather than recursive, and the depth it can
    /// reach is bounded by `validate_submit` refusing a child of a child: a
    /// cancel reaps one generation, and each generation is capped at
    /// `MAX_LINKED_ORDERS`, which is what makes the byte budget for a
    /// cancel computable.
    pub(crate) fn reap_children_of(
        &mut self,
        parents: Vec<ClientOrderId>,
        ts: u64,
    ) -> Vec<VenueMessage> {
        let mut out = Vec::new();
        let mut worklist = parents;
        while let Some(parent) = worklist.pop() {
            for child in self.held_children_of(&parent) {
                let Some(pos) = self.open.position(&child) else {
                    continue;
                };
                let canceled = self.take_open(pos);
                self.record_closed(&canceled, WireOrderStatus::Canceled, ts);
                tracing::debug!(
                    %parent,
                    %child,
                    "order-list child cancelled: its parent went terminal without filling",
                );
                out.push(VenueMessage::OrderCanceled {
                    client_order_id: canceled.submit.client_order_id.clone(),
                    venue_order_id: canceled.venue_order_id.clone(),
                    ts_event: ts,
                });
                worklist.push(child);
            }
        }
        out
    }

    /// The quantity a reduce-only order may fill: the netted position it
    /// opposes, or zero. `None` for an order that is not reduce-only, which is
    /// what every call site distinguishes from a cap that happens to be zero.
    ///
    /// Reads the ledger's own position map rather than `positions()`, which
    /// clones and sorts the whole book - this runs at every fill decision.
    fn reduce_only_cap(&self, order: &SubmitOrder) -> Option<Decimal> {
        if !order.reduce_only {
            return None;
        }
        let qty = self
            .account
            .positions
            .get(&(
                std::sync::Arc::clone(&order.symbol),
                self.position_key_id(order.position_id.as_ref()),
            ))
            .map_or(Decimal::ZERO, |state| state.qty);
        Some(match order.side {
            Side::Sell if qty > Decimal::ZERO => qty,
            Side::Buy if qty < Decimal::ZERO => -qty,
            _ => Decimal::ZERO,
        })
    }

    /// Arm an unactivated trailing order: its activation touch has been
    /// delivered (a scan hit on the sweep path, the arrival reading in
    /// `on_submit_from`), and this is the whole transition from
    /// `Resting::Unactivated` to an ordinary armed `Conditional` - seed the
    /// trigger `trail_offset` from the activating print, derive a
    /// `TrailingStopLimit`'s limit from it, ask the deferred admission funds
    /// question, place the hold, and hand the order to the same scan and
    /// ratchet machinery every armed trail uses.
    ///
    /// Deliberately not routed through `on_trigger`: activation is not the
    /// stop firing, so nothing here stamps `ts_triggered` or emits the wire
    /// `OrderTriggered` - for a `TrailingStopLimit` that event would tell the
    /// consumer its stop had fired while it was only beginning to trail. The
    /// transition speaks as `OrderUpdated`, which carries the seeded trigger
    /// and derived limit to the consumer and is what routes the installed
    /// hold into the batch's snapshot decision (`account_changed` counts
    /// `OrderUpdated`); the later per-pass ratchet stays silent, as it always
    /// has.
    ///
    /// The seeded trigger follows the ratchet's convention, not the stated
    /// price's: positive and notional-representable, never grid-checked,
    /// because `ratchet_trailing_stops` installs `extreme - offset` without a
    /// grid check every pass and a rule enforced at the seed and waived one
    /// pass later would be incoherent.
    ///
    /// A failing answer anywhere - an offset that drives the trigger or the
    /// derived limit out of range, an account that cannot fund the armed
    /// order - cancels through the same `close_out` path as a trigger-time
    /// funds cancel, with the reap and the snapshot that path already owes.
    ///
    /// `frontier` is where the armed survivor resumes scanning: the hit's own
    /// instant on the sweep path, the acceptance instant on the arrival path
    /// (the synthesized arrival hit can carry an older print, and resuming
    /// from it would offer pre-acceptance history).
    fn on_activate(&mut self, pos: usize, hit: &Hit, ts: u64, frontier: u64) -> Vec<VenueMessage> {
        let order = self.open[pos].clone();
        let Some(offset) = order.submit.trail_offset else {
            // Unreachable through any validator (a trailing order owes its
            // offset at the wire and in `validate_submit`), kept as a cancel
            // rather than a panic so a future in-crate caller fails loudly
            // without taking the engine down.
            return self.cancel_unactivated(pos, &order, "trailing order has no trail_offset", ts);
        };
        let candidate = match order.submit.side {
            Side::Sell => hit.px.checked_sub(offset),
            Side::Buy => hit.px.checked_add(offset),
        };
        let Some(candidate) = candidate.filter(|px| *px > Decimal::ZERO) else {
            return self.cancel_unactivated(
                pos,
                &order,
                "trail_offset puts the seeded trigger at or below zero",
                ts,
            );
        };
        let mut submit = order.submit.clone();
        submit.trigger_price = Some(candidate);
        if let Err(reason) = self.derive_trailing_limit(&mut submit) {
            return self.cancel_unactivated(pos, &order, &reason, ts);
        }
        // The deferred admission funds question, asked against this order's
        // actual reservation of zero. The pending copy clears its parent
        // provenance and nothing else: a released bracket child retains
        // `parent_order_id`, and both `worst_case_leaves` and the aggregate
        // sell fold exclude parented pending members - so without this the
        // activating order would be counted zero times (its `Unactivated`
        // book entry is excluded too) and a short-sale or margin requirement
        // would be waved through unexamined. The contingency half of the
        // link stays, so exclusive-group accounting still folds it with its
        // siblings. The stored submit keeps its full link.
        let mut eligible = submit.clone();
        if let Some(link) = eligible.link.as_mut() {
            link.parent_order_id = None;
        }
        if let Err(reason) =
            self.validate_admission_funds(&submit, risk_px(&submit), ts, true, &[eligible])
        {
            return self.cancel_unactivated(pos, &order, &reason, ts);
        }
        let before = order.clone();
        {
            let live = &mut self.open[pos];
            let toward = live.submit.order_type.triggers_toward();
            live.submit = submit;
            live.resting = Resting::Conditional {
                stop_px: candidate,
                toward,
            };
            live.scanned_ns = frontier;
            live.revision = live.revision.saturating_add(1);
            live.ts_last = ts;
            live.skip_next_ratchet = true;
        }
        self.refresh_open_hold(pos, &before);
        let live = &self.open[pos];
        vec![VenueMessage::OrderUpdated {
            client_order_id: live.submit.client_order_id.clone(),
            venue_order_id: live.venue_order_id.clone(),
            quantity: live.submit.quantity,
            price: live.submit.price,
            trigger_price: live.submit.trigger_price,
            leaves_qty: live.leaves_qty,
            ts_event: ts,
        }]
    }

    /// The activation-time twin of `cancel_triggered`: an unactivated trail
    /// whose activation found it unservable - an out-of-range seed or an
    /// account that cannot fund the armed order - leaves through `close_out`
    /// with the reason said out loud. It held nothing, so the cancel frees
    /// nothing; the reap and the terminal record are what matter.
    fn cancel_unactivated(
        &mut self,
        pos: usize,
        order: &OpenOrder,
        reason: &str,
        ts: u64,
    ) -> Vec<VenueMessage> {
        tracing::warn!(client_order_id = %order.submit.client_order_id, %reason, "unactivated trailing order canceled at activation");
        let reaped = self.close_out(pos, order, WireOrderStatus::Canceled, ts);
        let mut out = vec![VenueMessage::OrderCanceled {
            client_order_id: order.submit.client_order_id.clone(),
            venue_order_id: order.venue_order_id.clone(),
            ts_event: ts,
        }];
        out.extend(reaped);
        out
    }

    /// The triggered conditional's transition, under the engine lock: emits
    /// `OrderTriggered` and then either commits the market fill, promotes the
    /// stop-limit to a live banded limit (filling it at once if the triggering
    /// print is already through its drawn trigger), rejects a post-only
    /// stop-limit that would take liquidity, or cancels the order when the
    /// crossed price outruns the account or a reduce-only cap has gone to zero.
    /// Every terminal branch removes the order, frees its hold and calls
    /// `record_closed`.
    ///
    /// `hit` is a real print on the sweep path and the reading's own last print
    /// on the arrival path; `ts` is the application instant and is what every
    /// emitted `ts_event` and `ts_triggered` carries. `frontier` is the instant the
    /// surviving order is born at and resumes scanning from, exclusive - the
    /// hit's own instant on the sweep path, the application instant on the
    /// arrival path.
    ///
    /// The account snapshot is deliberately not emitted here: the caller owns
    /// it, so one sweep pass takes one snapshot (which is what
    /// `sizing::swept_fill_max_bytes` bounds) and `DropNextAccountUpdate` is
    /// consumed exactly once per batch.
    fn on_trigger(&mut self, pos: usize, hit: &Hit, ts: u64, frontier: u64) -> Vec<VenueMessage> {
        let mut order = self.open[pos].clone();
        order.ts_triggered = Some(ts);
        order.ts_last = ts;
        // Held across the match because every arm may move `order` into the
        // book, and the linkage is applied once at the end - after `pos` has
        // stopped meaning anything, which is what makes reaping a sibling here
        // safe.
        let submit = order.submit.clone();
        let mut filled_qty = Decimal::ZERO;
        let mut out = vec![VenueMessage::OrderTriggered {
            client_order_id: order.submit.client_order_id.clone(),
            venue_order_id: order.venue_order_id.clone(),
            ts_event: ts,
        }];
        // The cap is read before any fill is planned: a reduce-only order whose
        // position is already gone never reaches `plan_fill`, so it consumes no
        // armed `PartialFillNext` on the way to its cancel.
        let cap = self.reduce_only_cap(&order.submit);
        if cap == Some(Decimal::ZERO) {
            let reaped = self.close_out(pos, &order, WireOrderStatus::Canceled, ts);
            tracing::warn!(client_order_id = %order.submit.client_order_id, "reduce-only order canceled at trigger: nothing left to reduce");
            out.push(VenueMessage::OrderCanceled {
                client_order_id: order.submit.client_order_id,
                venue_order_id: order.venue_order_id,
                ts_event: ts,
            });
            out.extend(reaped);
            return out;
        }
        let increment = self.instruments[&order.submit.symbol].price_increment;
        match order.submit.order_type {
            // Every conditional that takes liquidity once triggered. The three
            // differ only in what made them live - a stop running away from a
            // position, a touched order coming toward its level, a trailing stop
            // whose own trigger followed the tape - and not at all in what
            // happens next, which is why they share this arm rather than three
            // copies of it.
            OrderType::StopMarket | OrderType::TrailingStopMarket | OrderType::MarketIfTouched => {
                let planned = self.plan_fill(&order.submit, order.leaves_qty, true);
                let diverged = cap.map_or(planned, |cap| planned.min(cap));
                let size_increment = self.instruments[&order.submit.symbol].size_increment;
                let Some(reading) = hit_reading(hit, order.band_ticks) else {
                    out.extend(self.cancel_triggered(pos, &order, "no market data available", ts));
                    return out;
                };
                let crossed = cross_book(
                    order.submit.side,
                    diverged,
                    None,
                    &reading,
                    increment,
                    size_increment,
                );
                if order.submit.time_in_force == TimeInForce::Fok {
                    let requested = cross_book(
                        order.submit.side,
                        order.leaves_qty,
                        None,
                        &reading,
                        increment,
                        size_increment,
                    );
                    if requested.filled_qty < order.leaves_qty {
                        out.extend(self.cancel_triggered(
                            pos,
                            &order,
                            "fill-or-kill could not fully fill",
                            ts,
                        ));
                        return out;
                    }
                }
                let fill_qty = crossed.filled_qty;
                let Some(fill_px) = crossed.vwap_px else {
                    out.extend(self.cancel_triggered(
                        pos,
                        &order,
                        "insufficient displayed depth",
                        ts,
                    ));
                    return out;
                };
                let held = self.hold_for(&order.submit, order.leaves_qty, risk_px(&order.submit));
                if let Err(reason) = self.validate_fill_funds(
                    &order.submit,
                    fill_qty,
                    fill_px,
                    held,
                    LiquiditySide::Taker,
                    ts,
                    true,
                ) {
                    out.extend(self.cancel_triggered(pos, &order, &reason, ts));
                    return out;
                }
                let leaves = order.leaves_qty - fill_qty;
                if fill_qty > Decimal::ZERO {
                    out.extend(self.commit_fill(
                        &order.submit,
                        &order.venue_order_id,
                        fill_qty,
                        leaves,
                        fill_px,
                        LiquiditySide::Taker,
                        ts,
                        true,
                    ));
                    filled_qty = fill_qty;
                }
                self.take_open(pos);
                order.leaves_qty = leaves;
                if leaves == Decimal::ZERO {
                    out.extend(self.close_unrested(&order, WireOrderStatus::Filled, ts));
                } else if cap.is_some_and(|cap| cap < planned) {
                    // A cap-clamped remainder can never again have a non-zero
                    // cap, and `Inert` reaches no further fill decision, so it
                    // would sit open forever. Close it in the same batch.
                    let reaped = self.close_unrested(&order, WireOrderStatus::Canceled, ts);
                    out.push(VenueMessage::OrderCanceled {
                        client_order_id: order.submit.client_order_id.clone(),
                        venue_order_id: order.venue_order_id.clone(),
                        ts_event: ts,
                    });
                    out.extend(reaped);
                } else {
                    tracing::warn!(client_order_id = %order.submit.client_order_id, "insufficient displayed depth");
                    let reaped = self.close_unrested(&order, WireOrderStatus::Canceled, ts);
                    out.push(VenueMessage::OrderCanceled {
                        client_order_id: order.submit.client_order_id.clone(),
                        venue_order_id: order.venue_order_id.clone(),
                        ts_event: ts,
                    });
                    out.extend(reaped);
                    // The frontier and the revision move even though nothing
                    // scans an inert remainder, and that is not bookkeeping for
                    // its own sake: `apply_scans_on_clock` admits a result whose
                    // `from_ns` and `revision` still match the order, and this
                    // record's pair still named the walk that triggered it. A
                    // second delivery of that same result would therefore be
                    // applied to an order that is no longer conditional, fall
                    // through to the resting-limit arm, and panic on a
                    // market-on-trigger order's absent price. The staleness
                    // guard is what makes a duplicate or late result harmless,
                    // so every record that outlives its walk has to invalidate
                    // it - the same bump the limit remainder below already does.
                    order.scanned_ns = frontier;
                    order.revision = order.revision.saturating_add(1);
                    self.rest_open(order);
                }
            }
            // Every conditional that rests as a limit once triggered. A
            // trailing stop limit reaches here with a trigger and a limit that
            // ratcheted together, so by this point it is a stop-limit whose
            // prices happen to have moved - nothing about the trigger handling
            // differs, which is why it shares the arm rather than copying it.
            OrderType::StopLimit | OrderType::LimitIfTouched | OrderType::TrailingStopLimit => {
                // A live limit at the stated price, judged exactly as a limit
                // submitted at this instant: the print that made it live is
                // offered to it, and a gap that never reached the limit leaves
                // it resting rather than manufacturing a price.
                let stated = order.submit.price.expect("validated stop-limit has price");
                order.band_draw = order.band_draw.saturating_add(1);
                let fill_trigger_px = draw_trigger(
                    self.fill_seed,
                    &order.submit,
                    stated,
                    increment,
                    order.band_ticks,
                    order.band_draw,
                );
                let Some(reading) = hit_reading(hit, order.band_ticks) else {
                    out.extend(self.cancel_triggered(pos, &order, "no market data available", ts));
                    return out;
                };
                let marketable = match order.submit.side {
                    Side::Buy => stated >= taking_touch(order.submit.side, &reading),
                    Side::Sell => stated <= taking_touch(order.submit.side, &reading),
                };
                if !marketable {
                    order.resting = Resting::Limit { fill_trigger_px };
                    order.scanned_ns = frontier;
                    order.revision = order.revision.saturating_add(1);
                    // Writing the slot back directly would bypass the
                    // hold cache. Today it moves no hold - a stop-limit
                    // becoming live changes neither `leaves_qty` nor
                    // `submit.price`, which is what the hold derives from -
                    // but the refresh is what keeps that a fact about this
                    // arm's fields rather than an invariant every future edit
                    // to it has to rediscover.
                    let before = self.open[pos].clone();
                    self.open[pos] = order;
                    self.refresh_open_hold(pos, &before);
                    return out;
                }
                if order.submit.post_only {
                    self.take_open(pos);
                    let reaped = self.close_unrested(&order, WireOrderStatus::Rejected, ts);
                    out.push(VenueMessage::OrderRejected {
                        client_order_id: order.submit.client_order_id,
                        reason: "post-only order would take liquidity".into(),
                        ts_event: ts,
                    });
                    out.extend(reaped);
                    return out;
                }
                let planned = self.plan_fill(&order.submit, order.leaves_qty, true);
                let diverged = cap.map_or(planned, |cap| planned.min(cap));
                let size_increment = self.instruments[&order.submit.symbol].size_increment;
                let crossed = cross_book(
                    order.submit.side,
                    diverged,
                    Some(stated),
                    &reading,
                    increment,
                    size_increment,
                );
                if order.submit.time_in_force == TimeInForce::Fok {
                    let requested = cross_book(
                        order.submit.side,
                        order.leaves_qty,
                        Some(stated),
                        &reading,
                        increment,
                        size_increment,
                    );
                    if requested.filled_qty < order.leaves_qty {
                        out.extend(self.cancel_triggered(
                            pos,
                            &order,
                            "fill-or-kill could not fully fill",
                            ts,
                        ));
                        return out;
                    }
                }
                let fill_qty = crossed.filled_qty;
                let Some(fill_px) = crossed.vwap_px else {
                    order.resting = Resting::Limit { fill_trigger_px };
                    order.scanned_ns = frontier;
                    order.revision = order.revision.saturating_add(1);
                    let before = self.open[pos].clone();
                    self.open[pos] = order;
                    self.refresh_open_hold(pos, &before);
                    return out;
                };
                let held = self.hold_for(&order.submit, order.leaves_qty, stated);
                if let Err(reason) = self.validate_fill_funds(
                    &order.submit,
                    fill_qty,
                    fill_px,
                    held,
                    LiquiditySide::Taker,
                    ts,
                    true,
                ) {
                    out.extend(self.cancel_triggered(pos, &order, &reason, ts));
                    return out;
                }
                let leaves = order.leaves_qty - fill_qty;
                if fill_qty > Decimal::ZERO {
                    out.extend(self.commit_fill(
                        &order.submit,
                        &order.venue_order_id,
                        fill_qty,
                        leaves,
                        fill_px,
                        LiquiditySide::Taker,
                        ts,
                        true,
                    ));
                    filled_qty = fill_qty;
                }
                self.take_open(pos);
                order.leaves_qty = leaves;
                if leaves == Decimal::ZERO {
                    out.extend(self.close_unrested(&order, WireOrderStatus::Filled, ts));
                } else if cap.is_some_and(|cap| cap < planned) {
                    let reaped = self.close_unrested(&order, WireOrderStatus::Canceled, ts);
                    out.push(VenueMessage::OrderCanceled {
                        client_order_id: order.submit.client_order_id.clone(),
                        venue_order_id: order.venue_order_id.clone(),
                        ts_event: ts,
                    });
                    out.extend(reaped);
                } else {
                    // A partial makes the remainder a new tranche, exactly as
                    // it does for any other limit.
                    order.band_draw = order.band_draw.saturating_add(1);
                    order.resting = Resting::Limit {
                        fill_trigger_px: draw_trigger(
                            self.fill_seed,
                            &order.submit,
                            stated,
                            increment,
                            order.band_ticks,
                            order.band_draw,
                        ),
                    };
                    order.scanned_ns = frontier;
                    order.revision = order.revision.saturating_add(1);
                    self.rest_open(order);
                }
            }
            OrderType::Market | OrderType::Limit | OrderType::MarketToLimit => {
                unreachable!("only conditionals trigger")
            }
        }
        if filled_qty > Decimal::ZERO {
            out.extend(self.apply_linkage_after_fill(&submit, filled_qty, ts));
        }
        out
    }

    /// The hold this order itself already contributes to
    /// `held_balances` in the settlement currency, which
    /// `validate_fill_funds` adds back before it compares. Zero for a
    /// reduce-only order (which places no hold) and zero for a spot sell
    /// (whose hold is base currency, and whose settlement-side check is about
    /// commission rather than the hold). Ordinary orders derive from the same
    /// `order_hold` the snapshot folds. A margin-equity sell reads its marginal
    /// contribution to the aggregate, since covered shares cannot be allocated
    /// correctly by a per-order formula.
    fn hold_for(&self, order: &SubmitOrder, leaves: Decimal, price: Decimal) -> Decimal {
        if order.side == Side::Sell
            && self.margin.contains_key(&order.symbol)
            && let Some(instrument) = self
                .instruments
                .get(&order.symbol)
                .filter(|instrument| instrument.class.is_equity())
        {
            return self.margin_equity_sell_hold_for(
                &order.client_order_id,
                instrument.class.settlement_currency(),
            );
        }
        let mut clipped = false;
        match self.order_hold(order, leaves, price, &mut clipped) {
            crate::account::Hold::Settlement(amount) => amount,
            crate::account::Hold::None | crate::account::Hold::Base(_) => Decimal::ZERO,
        }
    }

    /// The trigger-time funds failure: an accepted, triggered order whose
    /// slipped price outran the account is canceled, not rejected - running out
    /// of money at the moment of execution is an economic outcome on a live
    /// order, not the venue refusing a request.
    fn cancel_triggered(
        &mut self,
        pos: usize,
        order: &OpenOrder,
        reason: &str,
        ts: u64,
    ) -> Vec<VenueMessage> {
        tracing::warn!(client_order_id = %order.submit.client_order_id, %reason, "triggered order canceled at funds check");
        let reaped = self.close_out(pos, order, WireOrderStatus::Canceled, ts);
        let mut out = vec![VenueMessage::OrderCanceled {
            client_order_id: order.submit.client_order_id.clone(),
            venue_order_id: order.venue_order_id.clone(),
            ts_event: ts,
        }];
        // A conditional that never filled cannot release the children waiting
        // on it, so they leave with it - the cancel goes out first.
        out.extend(reaped);
        out
    }

    /// The size this fill would be, and nothing else: consumes the targeted
    /// `PartialFillNext`, clamps it and floors it onto the size grid against
    /// `remaining` (the order's leaves, not its original quantity). Mutates no
    /// ledger and needs no venue id, so `on_submit` can judge FOK against its
    /// answer while a rejected FOK still leaves its client order id unreserved.
    fn plan_fill(
        &mut self,
        order: &SubmitOrder,
        remaining: Decimal,
        apply_divergences: bool,
    ) -> Decimal {
        let fraction = if apply_divergences {
            self.fill_fraction(order)
        } else {
            Decimal::ONE
        };
        // `validate_submit` already confirmed the instrument exists; a missing
        // entry here would mean `Decimal::ZERO`, which `floor_to_increment`
        // treats as "not a grid" and passes the raw fraction through.
        let increment = self
            .instruments
            .get(&order.symbol)
            .map_or(Decimal::ZERO, |instrument| instrument.size_increment);
        let mut remaining_order = order.clone();
        remaining_order.quantity = remaining;
        fill_quantity(&remaining_order, fraction, increment)
    }

    /// Emit and book a planned fill at the price the caller decided: `apply_fill`,
    /// `record_fill`, and the `DuplicateNextFill` consumption. Shared by
    /// `on_submit` (marketable on arrival) and
    /// `apply_scans` (the tape has now traded through a trigger), so the two
    /// paths cannot diverge in what they produce, only in when. The caller
    /// supplies either a crossed ladder price or a resting limit's stated price.
    #[expect(
        clippy::too_many_arguments,
        reason = "fill booking carries the complete execution fact"
    )]
    fn commit_fill(
        &mut self,
        order: &SubmitOrder,
        venue_order_id: &VenueOrderId,
        last_qty: Decimal,
        leaves_qty: Decimal,
        fill_px: Decimal,
        liquidity_side: LiquiditySide,
        ts: u64,
        apply_divergences: bool,
    ) -> Vec<VenueMessage> {
        // `FeeSurcharge` is a consumer-armed divergence, so a venue-originated
        // order (liquidation) does not pay it. The window is read purely from
        // `ts`; booking a later fill must not erase its answer for an earlier
        // replayed timestamp.
        let surcharge = if apply_divergences {
            self.fee_surcharge_multiplier_for(self.event_sim, ts)
        } else {
            Decimal::ONE
        };
        let commission = self.commission_for(order, last_qty, fill_px, liquidity_side, surcharge);
        let def = &self.instruments[&order.symbol];
        let commission_currency = def.class.settlement_currency().to_owned();
        let fill = OrderFilled {
            client_order_id: order.client_order_id.clone(),
            venue_order_id: venue_order_id.clone(),
            trade_id: self.next_trade_id(),
            symbol: std::sync::Arc::clone(&order.symbol),
            position_id: order.position_id.clone(),
            side: order.side,
            last_qty,
            last_px: fill_px,
            leaves_qty,
            commission,
            commission_currency,
            liquidity_side,
            ts_event: ts,
        };
        self.apply_fill(&fill);
        // Booked exactly once into the QueryFills truth store, before the
        // duplicate divergence doubles the wire event: the duplication is the
        // lie this venue injects, the store keeps the truth a reconciler checks
        // against.
        self.record_fill(&fill);
        // Untargeted: applies to the fill just produced. Scanned (not peeked at
        // `front()`) so a non-matching targeted `PartialFillNext` parked ahead
        // of it in the queue cannot block it - see `take_armed`.
        let duplicate = apply_divergences
            && self
                .take_armed(|d| matches!(d, Divergence::DuplicateNextFill {}))
                .is_some();
        let mut out = Vec::new();
        if duplicate {
            // The duplicate is a byte-identical clone, `trade_id` included, and
            // that is what a retransmitting venue sends. A nautilus host never
            // books this arm (nautilus@0.70, `validate_fill_for_order`):
            // `ExecutionEngine`'s `validate_fill_for_order` calls
            // `Order::is_duplicate_fill`, which matches the latest fill with
            // the same `trade_id` and `order_side` on `last_qty` and `last_px`
            // - all identical here - logs "Duplicate fill: ... skipping" and
            // bails before the event reaches `Position::apply`. The declined
            // copy is republished on `events.order_fill_declined.{instrument_id}`
            // (nautilus@0.70, `handle_event_with_position_application`).
            //
            // So against nautilus the arm is inert on the event path, and that
            // was ruled the correct state on 2026-08-27, closing the choice the
            // backlog carried: the shared id stays. Keeping it models a
            // retransmitting venue - the divergence real venues actually
            // produce - and nautilus silently deduplicating it is the consumer
            // surviving the divergence, the good outcome rather than a vacuous
            // one: the venue emits the duplicate, the adapter forwards both
            // frames (pinned in `havoc.rs`), and the host books once. Minting
            // a fresh id would instead model a phantom execution that a
            // correct consumer is right to book twice - a different venue lie,
            // one that punishes correct consumers and shifts every later trade
            // id. If a corrupt-fill-stream divergence is ever wanted, it is a
            // separately named arm with its own contract, never this one
            // repurposed.
            out.push(VenueMessage::OrderFilled(fill.clone()));
        }
        out.push(VenueMessage::OrderFilled(fill));
        out
    }

    fn commission_for(
        &self,
        order: &SubmitOrder,
        qty: Decimal,
        px: Decimal,
        liquidity_side: LiquiditySide,
        surcharge: Decimal,
    ) -> Decimal {
        let def = &self.instruments[&order.symbol];
        self.fees
            .get(&order.symbol)
            .map_or(Decimal::ZERO, |schedule| {
                let rate = match liquidity_side {
                    LiquiditySide::Maker => schedule.maker,
                    LiquiditySide::Taker => schedule.taker,
                };
                match rate {
                    crate::FeeRate::BasisPoints { rate } => def
                        .notional(qty, px)
                        .unwrap_or(Decimal::MAX)
                        .saturating_mul(rate)
                        .checked_div(Decimal::from(10_000))
                        .unwrap_or(Decimal::MAX),
                    crate::FeeRate::PerContract { amount } => amount.saturating_mul(qty),
                }
            })
            .saturating_mul(surcharge)
    }

    fn maximum_commission(
        &self,
        order: &SubmitOrder,
        qty: Decimal,
        px: Decimal,
        ts: u64,
        apply_divergences: bool,
    ) -> Decimal {
        let surcharge = if apply_divergences {
            self.fee_surcharge_multiplier_for(self.event_sim, ts)
        } else {
            Decimal::ONE
        };
        self.commission_for(order, qty, px, LiquiditySide::Maker, surcharge)
            .max(self.commission_for(order, qty, px, LiquiditySide::Taker, surcharge))
    }

    /// The half of the linkage contract that only the live book can answer.
    /// `mogwai_protocol::validate_submit_order` has already ruled on the shape;
    /// what is left is whether the orders this one names can mean anything here.
    ///
    /// The depth rule is load-bearing, not tidiness. A child of a child would
    /// make cancelling one order reap a chain of unbounded length, and the byte
    /// budget a cancel takes has to be computable before the cancel runs.
    /// One generation, capped at `MAX_LINKED_ORDERS`, is what
    /// `sizing::LINKAGE_MAX_BYTES` bounds - and it costs nothing real, because a
    /// bracket is one entry and its exits.
    /// `group` names the members of the `SubmitOrderGroup` this order arrived
    /// in, empty for a standalone submit. A parent that is a group member is
    /// known even before it has been accepted, which is the point of the group
    /// frame: the members are admitted together, so a child may name a parent
    /// that is one frame's worth of work away rather than one round trip.
    /// `validate_submit_group` has already checked that every named id is a
    /// member and that no member is both a parent and a child, so the depth and
    /// existence rules below still hold for the group as a whole.
    fn validate_link(
        &self,
        link: &mogwai_protocol::OrderLink,
        group: &[SubmitOrder],
    ) -> Result<(), String> {
        if matches!(link.contingency, Contingency::Oto) && link.linked_order_ids.is_empty() {
            return Err("Oto must name the orders it triggers".into());
        }
        let Some(parent) = link.parent_order_id.as_ref() else {
            return Ok(());
        };
        // A parent the venue has not accepted yet but which travels in this
        // group is known: the frame admits every member, so it will exist by
        // the time this child does. Narrowed to the existence question alone -
        // every rule below still runs once the parent is really on the book,
        // which it is on the second pass.
        if group.iter().any(|member| member.client_order_id == *parent)
            && !self.seen_client_order_ids.contains_key(parent.as_str())
        {
            return Ok(());
        }
        if !self.seen_client_order_ids.contains_key(parent.as_str()) {
            return Err(
                "unknown parent order: an order list's parent is submitted before its children"
                    .into(),
            );
        }
        // Terminal and never executed: nothing will ever release this child, and
        // resting it forever is worse than saying so.
        if self.open.position(parent).is_none() && !self.has_filled(parent) {
            return Err(
                "parent order is terminal and never filled: its child could never be released"
                    .into(),
            );
        }
        if let Some(pos) = self.open.position(parent)
            && self.open[pos].parent_order_id().is_some()
        {
            return Err("an order-list child may not itself be a parent".into());
        }
        if self
            .open
            .iter()
            .filter(|open| open.parent_order_id() == Some(parent.as_str()))
            .count()
            >= MAX_LINKED_ORDERS
        {
            return Err(format!(
                "parent order already carries {MAX_LINKED_ORDERS} children"
            ));
        }
        Ok(())
    }

    fn validate_submit(
        &self,
        order: &SubmitOrder,
        ts: u64,
        apply_divergences: bool,
        group: &[SubmitOrder],
    ) -> Result<(), String> {
        if order.client_order_id.trim().is_empty() {
            return Err("empty client_order_id".into());
        }
        if apply_divergences
            && crate::RESERVED_ID_PREFIXES
                .iter()
                .any(|prefix| order.client_order_id.starts_with(prefix))
        {
            // The list is formatted in rather than spelled out, so the message
            // cannot name a narrower set than the check enforces.
            return Err(format!(
                "client_order_id uses a venue-reserved prefix ({})",
                crate::RESERVED_ID_PREFIXES.join(", ")
            ));
        }

        // "Duplicate" means an id already accepted (the map is populated only on
        // the accept path in `on_submit`), so a previously-rejected id is free to
        // reuse; an id that named a live or completed order is not.
        if self
            .seen_client_order_ids
            .contains_key(order.client_order_id.as_str())
        {
            return Err("duplicate client_order_id".into());
        }

        if let Some(link) = order.link.as_ref() {
            self.validate_link(link, group)?;
        }

        let Some(instrument) = self.instruments.get(&order.symbol) else {
            return Err("unknown instrument".into());
        };

        if !order.reduce_only && self.margin_breached.contains(&order.symbol) {
            let currency = instrument.class.settlement_currency();
            return Err(format!(
                "margin breach: account equity below maintenance requirement in {currency}"
            ));
        }

        if order.quantity <= Decimal::ZERO {
            return Err("submit with non-positive quantity".into());
        }

        if !on_increment(order.quantity, instrument.size_increment) {
            return Err("quantity violates size increment".into());
        }

        // The round lot, which is a rule about what may be submitted and not
        // about what the grid can represent. A partial fill legitimately leaves
        // an odd-lot remainder, so the size increment stays at one share and the
        // lot rule sits here, where an order is judged.
        let lot = instrument.class.lot_size();
        if lot > Decimal::ONE && !on_increment(order.quantity, lot) {
            return Err(format!(
                "quantity must be a multiple of the {lot}-share lot"
            ));
        }

        match order.order_type {
            OrderType::Market if order.price.is_none() => {
                return Err("submit price required".into());
            }
            OrderType::Market if order.trigger_price.is_some() => {
                return Err("Market order must not carry trigger_price".into());
            }
            OrderType::Limit if order.trigger_price.is_some() => {
                return Err("Limit order must not carry trigger_price".into());
            }
            OrderType::StopMarket | OrderType::MarketIfTouched | OrderType::TrailingStopMarket
                if order.price.is_some() =>
            {
                return Err("a market-on-trigger order must not carry a price".into());
            }
            // The same trailing shape rules as the wire validator, restated
            // here because `process_with_market` is reachable without the
            // wire: a fixed conditional states its trigger, a trailing order
            // states exactly one of trigger and activation, and activation
            // belongs to trailing types alone.
            _ if order.order_type.is_conditional()
                && !order.order_type.trails()
                && order.trigger_price.is_none() =>
            {
                return Err("conditional order must carry trigger_price".into());
            }
            _ if order.order_type.trails()
                && order.trigger_price.is_none()
                && order.activation_price.is_none() =>
            {
                return Err("a trailing order must carry trigger_price or activation_price".into());
            }
            _ if order.order_type.trails()
                && order.trigger_price.is_some()
                && order.activation_price.is_some() =>
            {
                return Err(
                    "a trailing order must carry trigger_price or activation_price, not both"
                        .into(),
                );
            }
            _ if order.activation_price.is_some() && !order.order_type.trails() => {
                return Err("activation_price is legal only on a trailing order".into());
            }
            // The trailing distances, mirrored from the wire validator because
            // the unactivated shape returns from this function before any
            // price check runs: without these arms, `process_with_market`
            // admitted a trailing order with no offset that activation could
            // only cancel - a malformed submit accepted and refused later,
            // which is the admission contract inverted.
            _ if order.order_type.trails()
                && !order
                    .trail_offset
                    .is_some_and(|offset| offset > Decimal::ZERO) =>
            {
                return Err("a trailing order must carry a positive trail_offset".into());
            }
            _ if order.trail_offset.is_some() && !order.order_type.trails() => {
                return Err("trail_offset is legal only on a trailing order".into());
            }
            OrderType::TrailingStopLimit
                if !order
                    .limit_offset
                    .is_some_and(|offset| offset > Decimal::ZERO) =>
            {
                return Err("TrailingStopLimit must carry a positive limit_offset".into());
            }
            _ if order.limit_offset.is_some()
                && order.order_type != OrderType::TrailingStopLimit =>
            {
                return Err("limit_offset is legal only on TrailingStopLimit".into());
            }
            OrderType::Limit
            | OrderType::StopLimit
            | OrderType::LimitIfTouched
            | OrderType::MarketToLimit
                if order.price.is_none() =>
            {
                return Err("limit order must carry a price".into());
            }
            _ => {}
        }
        // The same predicate the wire gate reads, in the same position. This
        // was a hand-rolled `Limit | StopLimit | LimitIfTouched` and it had
        // drifted: the wire admitted a post-only `TrailingStopLimit` and this
        // then rejected it, so a consumer was told its order was on its way and
        // then that it was not. `on_trigger` has always enforced post-only on
        // that type, so the list was the only thing refusing it.
        //
        // The order of these two checks is part of the contract, not an
        // accident of how they were written. An order can break both rules at
        // once - a post-only `StopMarket` marked `Ioc` - and unifying the
        // predicate while leaving the two gates to reach it in opposite orders
        // reinstates the same defect one layer up: two gates, one order, two
        // different reasons, and a consumer that still cannot tell which of them
        // spoke. Post-only is checked first here because `validate_submit_order`
        // checks it first. Pinned by
        // `post_only_is_admitted_by_one_rule_at_the_wire_and_in_the_engine`.
        if order.post_only && !order.order_type.may_be_post_only() {
            return Err(mogwai_protocol::POST_ONLY_REFUSAL.into());
        }
        if order.order_type.is_conditional()
            && matches!(order.time_in_force, TimeInForce::Ioc | TimeInForce::Fok)
        {
            return Err("conditional orders cannot be immediate-or-cancel: a now-or-never order cannot wait for a trigger".into());
        }
        // Activation is a consumer-stated level, so it lives on the price grid
        // like a stated trigger does - unlike the venue-derived trigger the
        // activation will later seed, which follows the ratchet's convention
        // and is not grid-checked.
        if let Some(activation) = order.activation_price {
            if activation <= Decimal::ZERO {
                return Err("activation price must be > 0".into());
            }
            if !on_increment(activation, instrument.price_increment) {
                return Err("activation price violates price increment".into());
            }
        }
        // The unactivated trailing shape stops here: it has no price yet, so
        // every check below - positivity, grid, notional, the funded-account
        // requirement - is deferred to activation, where `on_activate` asks
        // them against the seeded trigger and cancels the order on a failing
        // answer. Deferral is the policy, not an accident: the order holds
        // nothing until it can execute, exactly like a held bracket child.
        if order.order_type.trails() && order.trigger_price.is_none() {
            return Ok(());
        }
        let price = risk_px(order);
        // The child form of this rule is not repeated here, deliberately.
        // `mogwai_protocol::validate_order_link` already refuses a `Market`
        // child and an `Ioc`/`Fok` child for exactly these reasons, and
        // `validate_submit_order` runs it on every wire submit - the standalone
        // `SubmitOrder` frame and every member of a `SubmitOrderGroup` alike -
        // so no consumer-reachable route delivers one here. Restating it in this
        // function would be a second home for a rule that has one, which is the
        // defect the reap consolidation above just closed. The engine's own
        // exposure to a caller that skips the protocol validator is the whole
        // group-validation gap filed as finding 10, and it is closed by having
        // `on_submit_group` call the validator, not by copying one arm of it.
        if let Some(trigger) = order.trigger_price
            && !on_increment(trigger, instrument.price_increment)
        {
            return Err("trigger price violates price increment".into());
        }

        // No order-type special case: this venue prices Market orders like any
        // other submit (a price is required just above, since synthetic fills
        // execute at the order's own price), so a non-positive price earns the
        // same rejection regardless of order type.
        if price <= Decimal::ZERO {
            return Err("submit with non-positive price".into());
        }

        if !on_increment(price, instrument.price_increment) {
            return Err("price violates price increment".into());
        }

        self.validate_admission_funds(order, price, ts, apply_divergences, group)
    }

    /// The financial half of admission - the notional-overflow guard and the
    /// funded-account requirement - split out of `validate_submit` so
    /// activation can ask the same question. An unactivated trailing order
    /// defers exactly this block: at submit it has no price, so
    /// `validate_submit` returns before reaching here, and `on_activate` calls
    /// this against the seeded trigger (or the derived trailing limit) with
    /// the order itself as the one `group` member - which counts it once from
    /// `pending` in `worst_case_leaves` and the aggregate sell fold while its
    /// still-`Unactivated` book entry is excluded, and judges it against its
    /// actual reservation of zero.
    fn validate_admission_funds(
        &self,
        order: &SubmitOrder,
        price: Decimal,
        ts: u64,
        apply_divergences: bool,
        group: &[SubmitOrder],
    ) -> Result<(), String> {
        let Some(instrument) = self.instruments.get(&order.symbol) else {
            return Err("unknown instrument".into());
        };
        // No upstream layer bounds order size, and rust_decimal's `Mul` panics
        // on overflow: `apply_fill`'s `last_qty * last_px` runs unconditionally
        // once this order is accepted, so a notional this validator lets
        // through must be one `apply_fill` can actually compute. Reject here,
        // at the venue's front door, rather than let a single oversized order
        // panic the engine mid-fill.
        let Some(notional) = instrument.notional(order.quantity, price) else {
            return Err("order notional exceeds maximum representable value".into());
        };

        // Funded accounts are honest cash accounts: an order the free balance
        // cannot cover is rejected at the door, exactly like a real exchange.
        // A buy requires the full quote notional (the immediate synthetic fill
        // spends it, or the resting remainder holds it - same requirement
        // either way); a sell requires the base quantity. Unfunded accounts
        // skip this entirely and keep the permissive delta-off-zero ledger -
        // see `Engine::enforce_funds`.
        if self.enforce_funds && !order.reduce_only {
            if instrument.class.is_future() {
                let policy = self
                    .margin
                    .get(&order.symbol)
                    .ok_or_else(|| "cash-settled futures require the margin ledger".to_string())?;
                let commission =
                    self.maximum_commission(order, order.quantity, price, ts, apply_divergences);
                let required = policy
                    .initial(instrument, order.quantity, price)
                    .saturating_add(commission);
                let currency = instrument.class.settlement_currency();
                if self.free_balance(currency) < required {
                    return Err(format!("insufficient {currency} balance"));
                }
                return Ok(());
            }
            if instrument.class.is_equity() {
                let currency = instrument.class.settlement_currency();
                let commission =
                    self.maximum_commission(order, order.quantity, price, ts, apply_divergences);
                let policy = self.margin.get(&order.symbol);
                let required = match order.side {
                    // A cash account pays the whole notional; a margin account
                    // posts the Reg-T initial requirement and borrows the rest.
                    Side::Buy => match policy {
                        Some(policy) => policy.initial(instrument, order.quantity, price),
                        None => notional,
                    },
                    Side::Sell => {
                        // How short this order would leave the account in the
                        // worst fill order. Selling shares you hold is not a
                        // short and needs neither a borrow nor collateral - but
                        // the shares can only cover one sale, and this check
                        // used to hand the same holding to every resting sell
                        // independently. Holding 100 shares, two sells of 100
                        // each computed `short = 0`, so both passed the cash
                        // account's by-name short refusal and the locate, and a
                        // cash equity account ended the run short 100 through an
                        // order path that refuses shorting outright.
                        //
                        // Worst fill order is `worst_case_leaves`, not a sum,
                        // and this order is one of its inputs rather than a
                        // term added to it. A plain bracket - a take-profit sell
                        // and a stop sell over the same held shares - is one
                        // exclusive group whose legs cannot both fill, and a
                        // held child cannot fill at all; a sum over the resting
                        // sells counted both and refused the second leg of every
                        // bracket a cash equity account ever placed.
                        //
                        // The group's members travel in as `pending` so this
                        // number is the same on the dry pass and the real one.
                        let mut pending: Vec<SubmitOrder> = group.to_vec();
                        if !pending
                            .iter()
                            .any(|member| member.client_order_id == order.client_order_id)
                        {
                            pending.push(order.clone());
                        }
                        let worst_sells =
                            self.worst_case_leaves(&order.symbol, Side::Sell, &pending);
                        let short = (self.net_position(&order.symbol) - worst_sells)
                            .min(Decimal::ZERO)
                            .abs();
                        if short.is_zero() {
                            Decimal::ZERO
                        } else {
                            // Shorting is a margin activity. A cash account
                            // cannot do it at any price, which is the whole
                            // cash-versus-margin distinction and not a funding
                            // question - so it is refused by name rather than
                            // as an insufficient balance.
                            if policy.is_none() {
                                return Err(format!(
                                    "a cash equity account cannot sell {symbol} short; shorting \
                                     needs a margin account, which is a margin policy on this \
                                     symbol",
                                    symbol = order.symbol
                                ));
                            }
                            // The locate. A venue that states a borrow has a
                            // finite one, and a name it states as zero cannot be
                            // shorted at all.
                            if let Some(borrowable) = instrument.class.borrowable()
                                && short > borrowable
                            {
                                return Err(format!(
                                    "no shares to borrow: {symbol} allows a short of {borrowable} \
                                     and this order would leave {short}",
                                    symbol = order.symbol
                                ));
                            }
                            let current =
                                self.margin_equity_sell_hold_with_pending(&order.symbol, &[]);
                            let prospective =
                                self.margin_equity_sell_hold_with_pending(&order.symbol, &pending);
                            prospective.saturating_sub(current)
                        }
                    }
                };
                let required = required.saturating_add(commission);
                if self.free_balance(currency) < required {
                    return Err(format!("insufficient {currency} balance"));
                }
                return Ok(());
            }
            if order.side == Side::Sell {
                let currency = instrument.class.settlement_currency();
                let commission =
                    self.maximum_commission(order, order.quantity, price, ts, apply_divergences);
                if self.free_balance(currency).saturating_add(notional) < commission {
                    return Err(format!("insufficient {currency} balance"));
                }
            }
            let (currency, required) = match order.side {
                Side::Buy => (
                    instrument.class.settlement_currency(),
                    notional.saturating_add(self.maximum_commission(
                        order,
                        order.quantity,
                        price,
                        ts,
                        apply_divergences,
                    )),
                ),
                Side::Sell => (
                    instrument.class.base_currency().ok_or_else(|| {
                        "cash-settled futures require the margin ledger".to_string()
                    })?,
                    order.quantity,
                ),
            };
            if self.free_balance(currency) < required {
                return Err(format!("insufficient {currency} balance"));
            }
        }

        Ok(())
    }

    /// The funds check re-run against the price the order will actually fill
    /// at, which for a taking order is the ladder's volume-weighted price rather
    /// than the stated risk price. Without this recheck, a buy that walks depth
    /// could overdraw an account that validation passed at the touch.
    #[expect(
        clippy::too_many_arguments,
        reason = "the funds question carries the complete prospective execution"
    )]
    fn validate_fill_funds(
        &self,
        order: &SubmitOrder,
        qty: Decimal,
        fill_px: Decimal,
        held: Decimal,
        liquidity_side: LiquiditySide,
        ts: u64,
        apply_divergences: bool,
    ) -> Result<(), String> {
        if !self.enforce_funds {
            return Ok(());
        }
        let instrument = &self.instruments[&order.symbol];
        // A spot sell normally pays commission from its quote proceeds, but a
        // configured per-unit fee can exceed those proceeds. Check that case
        // explicitly so even an extreme legal schedule cannot overdraw the
        // settlement balance. A future pays fees from settlement cash on
        // either side. A reduce-only future releases maintenance collateral,
        // and that release is included below when checking whether its
        // commission is payable.
        let commission = self.commission_for(
            order,
            qty,
            fill_px,
            liquidity_side,
            // A venue-originated order pays no consumer-armed `FeeSurcharge`,
            // so checking it against one could cancel a forced liquidation
            // and leave the breached position open.
            if apply_divergences {
                self.fee_surcharge_multiplier_for(self.event_sim, ts)
            } else {
                Decimal::ONE
            },
        );
        if !instrument.class.is_future() && order.side == Side::Sell {
            let proceeds = qty
                .checked_mul(fill_px)
                .ok_or_else(|| "order notional exceeds maximum representable value".to_string())?;
            let currency = instrument.class.settlement_currency();
            if self.free_balance(currency).saturating_add(proceeds) < commission {
                return Err(format!("insufficient {currency} balance"));
            }
            return Ok(());
        }
        // A margined equity posts the Reg-T requirement rather than the whole
        // notional, exactly as a future posts its bond, and borrows the rest -
        // which is what makes the settlement balance go negative on a margin
        // buy and is the loan itself. A cash equity falls through to the
        // notional branch below, where it belongs.
        let (required, released) = if instrument.class.is_equity()
            && let Some(policy) = self.margin.get(&order.symbol)
        {
            if order.reduce_only {
                (commission, policy.maintenance(instrument, qty, fill_px))
            } else {
                (
                    policy
                        .initial(instrument, qty, fill_px)
                        .saturating_add(commission),
                    Decimal::ZERO,
                )
            }
        } else if instrument.class.is_future() {
            let policy = self
                .margin
                .get(&order.symbol)
                .ok_or_else(|| "cash-settled futures require the margin ledger".to_string())?;
            if order.reduce_only {
                (commission, policy.maintenance(instrument, qty, fill_px))
            } else {
                (
                    policy
                        .initial(instrument, qty, fill_px)
                        .saturating_add(commission),
                    Decimal::ZERO,
                )
            }
        } else {
            (
                qty.checked_mul(fill_px)
                    .ok_or_else(|| {
                        "order notional exceeds maximum representable value".to_string()
                    })?
                    .saturating_add(commission),
                Decimal::ZERO,
            )
        };
        let currency = instrument.class.settlement_currency();
        if self
            .free_balance(currency)
            .saturating_add(held)
            .saturating_add(released)
            < required
        {
            return Err(format!("insufficient {currency} balance"));
        }
        Ok(())
    }

    fn fill_fraction(&mut self, order: &SubmitOrder) -> Decimal {
        // Divergence: partial-fill the next order. `PartialFillNext` is
        // targeted: it applies only to the order whose id it names, so a
        // divergence for a different order is left armed and does not block the
        // rest of the queue.
        let order_id = order.client_order_id.clone();
        match self.take_armed(|d| {
            matches!(
                d,
                Divergence::PartialFillNext { client_order_id, .. }
                    if *client_order_id == order_id
            )
        }) {
            Some(Divergence::PartialFillNext { fraction, .. }) => fraction,
            _ => Decimal::ONE,
        }
    }

    /// `apply_divergences` is false for every venue-originated cancel, exactly
    /// as it is for every venue-originated submit.
    ///
    /// `liquidate_all`, `retire_off_river` and `cancel_unreadable_orders` all
    /// flatten the book through here, and an arm the consumer aimed at its own
    /// next cancel must not be spent on one of those. `RejectNextCancel` was
    /// the serious half: the first order a risk-breach liquidation tried to
    /// pull came back `OrderCancelRejected` and stayed resting, so the
    /// liquidation went on to close the positions while leaving live orders
    /// behind - precisely the hazard `liquidate_all`'s "resting orders go
    /// first" rule exists to prevent. `DropNextAccountUpdate` was the quiet
    /// half: spent on a transition the scenario author never aimed at.
    ///
    /// One flag, two effects, and the second is worth stating because it
    /// changes what a liquidation puts on the wire. With `apply_divergences`
    /// false the `DropNextAccountUpdate` check is not merely unspent, it is not
    /// consulted, so a flatten emits one `AccountState` per cancelled order
    /// unconditionally. That is the same stream a run with no arm produces, and
    /// it is the right one: a snapshot suppressed here would leave the consumer's
    /// ledger disagreeing with the venue's over a transition the consumer did not
    /// ask for. They stay one flag because both effects answer the same
    /// question - is this cancel the consumer's, or the venue's.
    pub(crate) fn on_cancel(
        &mut self,
        client_order_id: ClientOrderId,
        ts: u64,
        apply_divergences: bool,
    ) -> Vec<VenueMessage> {
        // Divergence: refuse a cancel the venue could have honoured, leaving the
        // order resting. Checked before the book is touched, so the refusal
        // really does leave everything where it was - the whole point is that
        // the consumer's model and the book disagree afterwards.
        //
        // Only when the order exists: refusing a cancel for an unknown or
        // already-terminal id would spend the arm on a rejection that was going
        // to happen anyway, which is the failure mode a scenario author would
        // never see and would misread as the arm not firing.
        if apply_divergences
            && let Some(resting) = self
                .open
                .position(&client_order_id)
                .map(|pos| self.open[pos].venue_order_id.clone())
            && let Some(Divergence::RejectNextCancel { reason }) =
                self.take_armed(|d| matches!(d, Divergence::RejectNextCancel { .. }))
        {
            return vec![VenueMessage::OrderCancelRejected {
                client_order_id,
                venue_order_id: Some(resting),
                reason: mogwai_protocol::truncate_reason(reason),
                ts_event: ts,
            }];
        }
        if let Some(pos) = self.open.position(&client_order_id) {
            let o = self.open[pos].clone();
            // A cancelled parent that never filled can never release its
            // children, and a held child left behind would rest for the life of
            // the run holding a promise nothing can keep. `close_out` owns that
            // rule for every terminal path, this one included.
            let reaped = self.close_out(pos, &o, WireOrderStatus::Canceled, ts);
            let mut out = vec![VenueMessage::OrderCanceled {
                client_order_id: client_order_id.clone(),
                venue_order_id: o.venue_order_id,
                ts_event: ts,
            }];
            out.extend(reaped);
            // Spells the rule itself rather than calling
            // `push_account_snapshot`, and its doc names this site: a cancel
            // always moves the ledger, so the helper's `account_changed` half
            // would be dead weight, and the `apply_divergences` half is stated
            // here in the negative form this path was fixed into.
            //
            // A cancel takes the order off the book and gives its hold back, so
            // the snapshot it owes is exactly the account movement
            // `DropNextAccountUpdate` exists to hide - suppressing it leaves the
            // consumer overstating `locked`, which is the drift the arm is for.
            // The arm is spent on transitions, not on fills specifically; the
            // one carve-out is an order merely coming to rest, which `on_submit`
            // holds open for the fill the author is aiming at.
            if !apply_divergences
                || self
                    .take_armed(|d| matches!(d, Divergence::DropNextAccountUpdate {}))
                    .is_none()
            {
                out.push(VenueMessage::AccountState(self.snapshot(ts)));
            }
            out
        } else {
            // The order is not resting, so there is nothing to cancel: it is
            // either unknown or already terminal (the no-book engine fills a
            // limit on accept, so it can be gone before a cancel arrives). This
            // is a cancel rejection, not an order rejection - emitting
            // OrderRejected here would drive the adapter (and nautilus) to flip
            // an already-filled order to Rejected, an invalid transition.
            // Mirrors on_modify's OrderModifyRejected path: a terminal id keeps
            // the venue id it was accepted under, and only a genuinely unknown
            // id goes out with venue_order_id absent.
            let (reason, venue_order_id) =
                terminal_or_unknown_reject(&self.seen_client_order_ids, &client_order_id);
            vec![VenueMessage::OrderCancelRejected {
                reason,
                client_order_id,
                venue_order_id,
                ts_event: ts,
            }]
        }
    }

    pub(crate) fn on_modify(
        &mut self,
        client_order_id: ClientOrderId,
        price: Option<Decimal>,
        quantity: Option<Decimal>,
        trigger_price: Option<Decimal>,
        ts: u64,
        reading: Option<&MarketReading>,
    ) -> Vec<VenueMessage> {
        let Some(pos) = self.open.position(&client_order_id) else {
            let (reason, venue_order_id) =
                terminal_or_unknown_reject(&self.seen_client_order_ids, &client_order_id);
            return vec![VenueMessage::OrderModifyRejected {
                reason,
                client_order_id,
                venue_order_id,
                ts_event: ts,
            }];
        };

        let venue_order_id = self.open[pos].venue_order_id.clone();
        if price.is_none() && quantity.is_none() && trigger_price.is_none() {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "empty modify (no price, quantity or trigger price)".into(),
                ts_event: ts,
            }];
        }

        // A trigger amend is legal on an untriggered conditional and on nothing
        // else. After the trigger there is nothing left to trigger; on a plain
        // limit or market there never was, and silently ignoring the field
        // would make the amend a lie either way - so the two cases are refused
        // with the reason that is actually true of each.
        if trigger_price.is_some() && !matches!(self.open[pos].resting, Resting::Conditional { .. })
        {
            let conditional = self.open[pos].submit.order_type.is_conditional();
            // A held child has not triggered - it has not been released, and
            // saying it triggered is a false statement about the venue's own
            // state on the wire. Its trigger is still amendable in principle;
            // refusing it is the conservative answer while the child holds
            // nothing, and the reason now says which of the two it is.
            let held = conditional && matches!(self.open[pos].resting, Resting::Held);
            // An unactivated trail has no trigger yet - the venue seeds one at
            // activation - so a trigger amend is refused with that state
            // named rather than the false "already triggered". Quantity
            // amends pass through below and preserve the state.
            let unactivated =
                conditional && matches!(self.open[pos].resting, Resting::Unactivated { .. });
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: if held {
                    "order-list child is held: its trigger is not live until its parent executes"
                        .into()
                } else if unactivated {
                    "trailing order is unactivated: the venue seeds its trigger at activation, \
                     so there is no trigger to amend yet"
                        .into()
                } else if conditional {
                    "order has already triggered".into()
                } else {
                    "order carries no trigger to amend".into()
                },
                ts_event: ts,
            }];
        }

        // A market or market-on-trigger order has no live limit price. A
        // partial-fill remainder may rest inert, and giving it a price must not
        // turn it into a scannable limit. A trailing stop limit's price is
        // derived from its trigger and offset, never consumer-stated.
        if price.is_some()
            && matches!(
                self.open[pos].submit.order_type,
                OrderType::Market
                    | OrderType::StopMarket
                    | OrderType::MarketIfTouched
                    | OrderType::TrailingStopMarket
                    | OrderType::TrailingStopLimit
            )
        {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: if self.open[pos].submit.order_type == OrderType::TrailingStopLimit {
                    "TrailingStopLimit price is derived and cannot be amended".into()
                } else if self.open[pos].submit.order_type == OrderType::StopMarket {
                    "StopMarket order must not carry a price".into()
                } else if self.open[pos].submit.order_type.is_conditional() {
                    "a market-on-trigger order must not carry a price".into()
                } else {
                    "Market order must not carry a price amend".into()
                },
                ts_event: ts,
            }];
        }

        let order = &self.open[pos];
        let new_total = quantity.unwrap_or(order.submit.quantity);
        let filled = order.submit.quantity - order.leaves_qty;

        if quantity.is_some() && new_total <= Decimal::ZERO {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "modify to non-positive quantity".into(),
                ts_event: ts,
            }];
        }

        // `<=`, not `<`: a new total equal to the filled amount would leave
        // zero remaining - shrinking an order to nothing is a cancel, not a
        // modify - so equality is rejected too, and the reason says "at or
        // below" to match what the condition actually fires on.
        if quantity.is_some() && new_total <= filled {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "modify to at or below already-filled quantity".into(),
                ts_event: ts,
            }];
        }

        if let Some(new_price) = price
            && new_price <= Decimal::ZERO
        {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "modify to non-positive price".into(),
                ts_event: ts,
            }];
        }
        // Submit enforces the instrument's price/size grid; modify must too,
        // or a resting order can drift to an off-grid price/quantity that a
        // fresh submit would have rejected outright (and that off-grid state
        // then goes out on the wire via `OrderUpdated`).
        let Some(instrument) = self.instruments.get(&order.submit.symbol) else {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "unknown instrument".into(),
                ts_event: ts,
            }];
        };

        if let Some(new_trigger) = trigger_price
            && (new_trigger <= Decimal::ZERO
                || !on_increment(new_trigger, instrument.price_increment))
        {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "trigger price violates price increment".into(),
                ts_event: ts,
            }];
        }

        if !on_increment(new_total, instrument.size_increment) {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: "quantity violates size increment".into(),
                ts_event: ts,
            }];
        }

        let lot = instrument.class.lot_size();
        if lot > Decimal::ONE && !on_increment(new_total, lot) {
            return vec![VenueMessage::OrderModifyRejected {
                client_order_id,
                venue_order_id: Some(venue_order_id),
                reason: format!("quantity must be a multiple of the {lot}-share lot"),
                ts_event: ts,
            }];
        }

        let derived_price =
            if trigger_price.is_some() && order.submit.order_type == OrderType::TrailingStopLimit {
                let mut amended = order.submit.clone();
                amended.trigger_price = trigger_price;
                if let Err(reason) = self.derive_trailing_limit(&mut amended) {
                    return vec![VenueMessage::OrderModifyRejected {
                        client_order_id,
                        venue_order_id: Some(venue_order_id),
                        reason,
                        ts_event: ts,
                    }];
                }
                amended.price
            } else {
                None
            };

        if let Some(new_price) = price
            && order.submit.post_only
            && matches!(order.resting, Resting::Limit { .. })
        {
            let band_draw = order.band_draw.saturating_add(1);
            let band_ticks = reading
                .as_ref()
                .map_or(order.band_ticks, |value| value.band_ticks);
            let trigger = draw_trigger(
                self.fill_seed,
                &order.submit,
                new_price,
                instrument.price_increment,
                band_ticks,
                band_draw,
            );
            if reading
                .as_ref()
                .is_some_and(|value| trades_through(order.submit.side, trigger, value.last_px))
            {
                return vec![VenueMessage::OrderModifyRejected {
                    client_order_id,
                    venue_order_id: Some(venue_order_id),
                    reason: "post-only order would take liquidity".into(),
                    ts_event: ts,
                }];
            }
        }

        // The price this order's hold, notional and funds check are
        // taken against after the amend - `risk_px` under amendment. For a
        // price-less `StopMarket` that is its trigger, new or existing, which
        // is what `held_balances` will hold against; for everything else it
        // is the limit price. Spelled as `or` rather than unwrapped so the
        // validation degrades instead of panicking if the invariant loosens.
        let effective_price = if order.submit.order_type == OrderType::TrailingStopLimit {
            derived_price.or(order.submit.price)
        } else if matches!(
            order.submit.order_type,
            OrderType::StopMarket | OrderType::MarketIfTouched | OrderType::TrailingStopMarket
        ) {
            trigger_price.or(order.submit.trigger_price)
        } else {
            price.or(order.submit.price)
        };
        if let Some(effective_price) = effective_price {
            if !on_increment(effective_price, instrument.price_increment) {
                return vec![VenueMessage::OrderModifyRejected {
                    client_order_id,
                    venue_order_id: Some(venue_order_id),
                    reason: "price violates price increment".into(),
                    ts_event: ts,
                }];
            }

            // Same overflow guard as `validate_submit`: `held_balances`
            // multiplies `leaves_qty * price` for every open buy order on
            // every snapshot, including the one this very modify emits below,
            // so an unbounded notional here panics immediately rather than in
            // some later, harder-to-trace fill.
            if new_total.checked_mul(effective_price).is_none() {
                return vec![VenueMessage::OrderModifyRejected {
                    client_order_id,
                    venue_order_id: Some(venue_order_id),
                    reason: "order notional exceeds maximum representable value".into(),
                    ts_event: ts,
                }];
            }

            // Funded accounts check the amended hold against free
            // balance, mirroring the submit-side funds check: an amend that
            // grows a hold past what the account holds is refused, or
            // the venue would advertise free < 0 in its own snapshot. The
            // order's current hold is excluded from the comparison
            // (it is being replaced, not added to), so free-plus-own-hold
            // must cover the new hold. Both products are bounded: the new
            // one by the checked_mul just above (leaves <= total), the old
            // one by the same check at its own submit/amend time.
            if self.enforce_funds && !self.open[pos].submit.reduce_only {
                let order = &self.open[pos];
                let new_leaves = new_total - filled;
                // The amended fill will be charged commission just like a
                // fresh submit, so the amended requirement carries it too -
                // the worse of the maker and taker rate, because which side
                // the order ends up providing is not known until it fills.
                // Without this an amend is admitted that the fill-time check
                // then cancels.
                let commission =
                    self.maximum_commission(&order.submit, new_leaves, effective_price, ts, true);
                // A spot sell places a base hold, but pays its fee out of the
                // quote proceeds, so its commission is checked against the
                // settlement balance separately - the same split
                // `validate_submit` makes.
                if !instrument.class.is_future() && order.submit.side == Side::Sell {
                    let settlement = instrument.class.settlement_currency();
                    let proceeds = new_leaves.saturating_mul(effective_price);
                    if self.free_balance(settlement).saturating_add(proceeds) < commission {
                        return vec![VenueMessage::OrderModifyRejected {
                            client_order_id,
                            venue_order_id: Some(venue_order_id),
                            reason: format!("insufficient {settlement} balance"),
                            ts_event: ts,
                        }];
                    }
                }
                // Both sides of the comparison come from `order_hold`,
                // the one home of the hold's shape. This block used to be a
                // fourth hand-rolled copy of that formula, and it had drifted
                // twice over: the futures arm priced the amended requirement at
                // the amend's own optional `price` rather than
                // `effective_price`, so a quantity-only amend of a futures order
                // under a notional policy required `initial(new_leaves, 0)` -
                // zero - and the funds check could not fail however far the
                // amend grew the position; and the buy arm held the full
                // notional even for a margined equity, which posts the Reg-T
                // initial instead. The refusals below stay explicit because they
                // name a misconfigured instrument rather than a funding
                // shortfall, and `order_hold` answers `None` for both.
                if instrument.class.is_future() && !self.margin.contains_key(&order.submit.symbol) {
                    return vec![VenueMessage::OrderModifyRejected {
                        client_order_id,
                        venue_order_id: Some(venue_order_id),
                        reason: "cash-settled futures require the margin ledger".into(),
                        ts_event: ts,
                    }];
                }
                // A non-future, non-equity sell places a hold on its base asset, so an
                // instrument declaring no base currency has nowhere to take the
                // hold from. The reason string used to say "cash-settled futures
                // require the margin ledger" here, carried over verbatim from
                // the futures arm it shared a block with, which named the wrong
                // class of instrument for the wrong reason - the order being
                // refused is a spot sell, not a future.
                if !instrument.class.is_future()
                    && !instrument.class.is_equity()
                    && order.submit.side == Side::Sell
                    && instrument.class.base_currency().is_none()
                {
                    return vec![VenueMessage::OrderModifyRejected {
                        client_order_id,
                        venue_order_id: Some(venue_order_id),
                        reason:
                            "a sell of this instrument places a hold on its base asset, which it \
                                 declares none of"
                                .into(),
                        ts_event: ts,
                    }];
                }
                // A held order-list child holds nothing on either side of this
                // comparison, and an amend does not release it - round 1's
                // promotion guard excludes `Held` deliberately - so the amended
                // order is still held and still holds nothing. The rule's home
                // is `order_hold_entry`, which declines a held child
                // before it computes anything; asking `order_hold`
                // directly (as the two calls below do, because they must price
                // an order that is not on the book in this shape yet) bypasses
                // that home, so the test is made here rather than left implicit.
                // Without it an amend of a bracket's held exit leg was checked
                // against a hold the venue would never take, and could be
                // refused for funds an unheld order would not have needed.
                if !matches!(order.resting, Resting::Held) {
                    // The amended order, built as a submit and priced at
                    // `effective_price`, is what the venue would hold once the
                    // amend lands - the same construction `hold_for` makes for a
                    // resting order, so an amend can never be checked against a
                    // requirement the hold would not actually take.
                    let mut amended = order.submit.clone();
                    amended.quantity = new_total;
                    if let Some(new_price) = price {
                        amended.price = Some(new_price);
                    }
                    if let Some(new_trigger) = trigger_price {
                        amended.trigger_price = Some(new_trigger);
                    }
                    // `clipped` is dropped, exactly as `hold_for` drops it and
                    // every other check-time hold site does. The flag
                    // belongs to the recording path: `add_order_hold`
                    // re-derives it through `order_hold_entry` when the
                    // amend actually lands below, and that is what puts the
                    // currency into `order_holds_clipped` and raises the
                    // saturation warning. Recording it here would warn about a
                    // hold the venue may yet refuse to take.
                    let mut clipped = false;
                    // `unwrap_or_default` rather than `risk_px`: the order being
                    // amended may be a Market remainder resting inert with
                    // neither a price nor a trigger, and its hold is zero either
                    // way.
                    let held_price = order
                        .submit
                        .price
                        .or(order.submit.trigger_price)
                        .unwrap_or_default();
                    let existing_hold =
                        self.order_hold(&order.submit, order.leaves_qty, held_price, &mut clipped);
                    let required_hold =
                        self.order_hold(&amended, new_leaves, effective_price, &mut clipped);
                    let settlement = instrument.class.settlement_currency();
                    let base = instrument.class.base_currency().unwrap_or(settlement);
                    let amount_in = |currency: &str, hold: &crate::account::Hold| match hold {
                        crate::account::Hold::None => Decimal::ZERO,
                        crate::account::Hold::Settlement(amount) => {
                            if currency == settlement {
                                *amount
                            } else {
                                Decimal::ZERO
                            }
                        }
                        crate::account::Hold::Base(amount) => {
                            if currency == base {
                                *amount
                            } else {
                                Decimal::ZERO
                            }
                        }
                    };
                    // The currency the check runs in is whichever one the
                    // amended hold lands in, falling back to the current hold's
                    // when the amend places no hold at all - a comparison
                    // against a currency neither side touches is vacuously true,
                    // which is exactly what it should be.
                    let currency = match (&required_hold, &existing_hold) {
                        (crate::account::Hold::Base(_), _)
                        | (crate::account::Hold::None, crate::account::Hold::Base(_)) => base,
                        _ => settlement,
                    };
                    let held = amount_in(currency, &existing_hold);
                    let required = amount_in(currency, &required_hold).saturating_add(
                        // Commission is paid in settlement cash; a base-currency
                        // hold's fee was already checked against the settlement
                        // balance by the spot-sell branch above.
                        if currency == settlement {
                            commission
                        } else {
                            Decimal::ZERO
                        },
                    );
                    if self.free_balance(currency).saturating_add(held) < required {
                        return vec![VenueMessage::OrderModifyRejected {
                            client_order_id,
                            venue_order_id: Some(venue_order_id),
                            reason: format!("insufficient {currency} balance"),
                            ts_event: ts,
                        }];
                    }
                }
            }
        }

        let before = self.open[pos].clone();
        let (quantity, price, trigger_price, leaves_qty) = {
            let order = &mut self.open[pos];
            // Either kind of amend bumps the revision, so a trigger walk
            // already in flight against the pre-amend state is discarded.
            order.revision = order.revision.saturating_add(1);
            if let Some(new_price) = price {
                order.submit.price = Some(new_price);
                // A reprice is a new draw: prints through the old trigger are
                // not evidence about the new one, and the order rejoins the
                // queue at the back. A quantity-only amend touches none of it,
                // because the price the market has to trade through has not
                // moved.
                //
                // The re-draw takes a fresh band when the venue supplies one.
                // An amend arrives over the same path that reads the tape on
                // every limit submit, so a reading is available and cheap next
                // to the amend itself; an order repriced hours after acceptance
                // would otherwise keep a band fitted to a regime that is gone.
                // The stored value is the fallback, and is updated to whatever
                // the re-draw used so a later tranche inherits the current
                // regime rather than the acceptance one.
                order.band_draw = order.band_draw.saturating_add(1);
                order.band_ticks = reading
                    .as_ref()
                    .map_or(order.band_ticks, |value| value.band_ticks);
                // A price amend on an untriggered stop-limit changes the limit
                // the order will take once it fires, not the price the tape has
                // to touch. It re-reads the band (which the trigger will draw
                // against) but leaves the order conditional and does not
                // restart the trigger window - promoting it here would make the
                // venue fill a stop that never triggered.
                //
                // And a held child stays held. `Resting::Held` is not
                // `Conditional`, so this used to promote an order-list child
                // still waiting on its parent into a live, scannable limit -
                // taking a hold it had deliberately not taken and
                // letting it fill before its parent ever executed. That is
                // one-triggers-the-other defeated by a consumer amend. The amend
                // moves `submit.price`, which is the price the child will rest
                // at when its parent releases it and re-draws.
                if !matches!(order.resting, Resting::Conditional { .. } | Resting::Held) {
                    order.resting = Resting::Limit {
                        fill_trigger_px: draw_trigger(
                            self.fill_seed,
                            &order.submit,
                            new_price,
                            instrument.price_increment,
                            order.band_ticks,
                            order.band_draw,
                        ),
                    };
                    order.scanned_ns = ts;
                }
            }
            // Amending the trigger restarts the trigger window, exactly as a
            // price amend restarts a limit's band window.
            if let Some(new_trigger) = trigger_price {
                order.submit.trigger_price = Some(new_trigger);
                if let Some(derived_price) = derived_price {
                    order.submit.price = Some(derived_price);
                }
                order.resting = Resting::Conditional {
                    stop_px: new_trigger,
                    toward: order.submit.order_type.triggers_toward(),
                };
                order.scanned_ns = ts;
            }
            order.submit.quantity = new_total;
            order.leaves_qty = new_total - filled;
            order.ts_last = ts;
            // Read back from the order rather than from the request: a
            // quantity-only amend states no price and must still report the one
            // the order rests at, and a trigger amend on a trailing stop limit
            // must report the limit just rederived above. Reporting the request
            // instead published `price: None` for every quantity-only amend.
            // The trigger is read back for the same reason: a quantity-only
            // amend of a resting stop still rests at its trigger, and the
            // update must say where rather than report the request's absence.
            (
                order.submit.quantity,
                order.submit.price,
                order.submit.trigger_price,
                order.leaves_qty,
            )
        };
        self.refresh_open_hold(pos, &before);

        // Marked exemption from `push_account_snapshot`, three of three, and the
        // only one whose batch genuinely does move the ledger -
        // `refresh_open_hold` above just moved the hold. It is exempt by
        // an existing ruling rather than by the helper's rule:
        // `modify_does_not_consume_armed_drop` pins the arm surviving an amend
        // so it lands on the next fill, which is what an author arming
        // `DropNextAccountUpdate` was pointing at. Routing this site through the
        // helper is therefore a deliberate behaviour change and an owner
        // question, not a bug fix - the cold review that proposed it had not
        // seen the test.
        vec![
            VenueMessage::OrderUpdated {
                client_order_id,
                venue_order_id,
                quantity,
                price,
                trigger_price,
                leaves_qty,
                ts_event: ts,
            },
            VenueMessage::AccountState(self.snapshot(ts)),
        ]
    }
}

/// FNV-1a over the run's fill seed and the order's identity. Deliberately a
/// pure function of consumer-supplied fields plus `fill_seed`, which means a
/// consumer that dislikes its trigger can cancel and resubmit under a fresh
/// `client_order_id` to re-roll it. For a test venue whose consumers are
/// strategies rather than adversaries that is accepted; it is written down here
/// so nobody later reports it as a leak.
fn draw_key(fill_seed: u64, order: &SubmitOrder, price: Decimal, band_draw: u32) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    feed(&fill_seed.to_le_bytes());
    feed(order.symbol.as_bytes());
    feed(&[0]);
    feed(order.client_order_id.as_bytes());
    feed(&[0]);
    feed(&[match order.side {
        Side::Buy => 0,
        Side::Sell => 1,
    }]);
    feed(&price.normalize().serialize());
    feed(&band_draw.to_le_bytes());
    hash
}

/// The band draw: an integer number of ticks uniform on `0 ..= band_ticks`.
///
/// Uniform is a declaration, not a fit: the scale comes from trailing
/// volatility, and the maximum-entropy shape on a bounded support is the one
/// that claims nothing further. A fresh `ChaCha8Rng` per draw rather than a
/// long-lived stream, so the offset is a pure function of its key and no
/// ordering of submits can perturb another order's trigger.
pub(super) fn draw_offset(
    fill_seed: u64,
    order: &SubmitOrder,
    price: Decimal,
    band_ticks: u32,
    band_draw: u32,
) -> u32 {
    ChaCha8Rng::seed_from_u64(draw_key(fill_seed, order, price, band_draw))
        .random_range(0..=band_ticks)
}

/// Total-function guard for every price the band computes. `Decimal` arithmetic
/// is checked throughout, and a `None` or a non-positive result degenerates to
/// the order's stated price: unreachable at any sane band, but a sell trigger
/// and a buy market fill can overflow at a wide one, and a sell market fill can
/// slip to zero.
fn safe_price(stated: Decimal, candidate: Option<Decimal>) -> Decimal {
    candidate
        .filter(|price| *price > Decimal::ZERO)
        .unwrap_or(stated)
}

/// The trigger for a limit: its stated price moved away from the market by the
/// draw.
///
/// One-sided on purpose. A symmetric band would fill a buy limit while the
/// market traded above it - a fill better than any price the market offered,
/// which is free money the venue manufactured and a strictly worse forward test
/// than the instant fill this replaced. `u = 0` is the front-of-queue draw and
/// reduces to one print strictly through the stated price.
pub(super) fn draw_trigger(
    fill_seed: u64,
    order: &SubmitOrder,
    price: Decimal,
    increment: Decimal,
    band_ticks: u32,
    band_draw: u32,
) -> Decimal {
    let offset = increment.checked_mul(Decimal::from(draw_offset(
        fill_seed, order, price, band_ticks, band_draw,
    )));
    safe_price(
        price,
        offset.and_then(|offset| match order.side {
            Side::Buy => price.checked_sub(offset),
            Side::Sell => price.checked_add(offset),
        }),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CrossOutcome {
    filled_qty: Decimal,
    vwap_px: Option<Decimal>,
    exhausted: bool,
}

/// The touch size in whole units of the size increment, exactly. `None` on a
/// touch off the integral grid, which a ratio-ladder book can never publish:
/// the generator's walk consumes whole units by construction, so an off-grid
/// touch here is a malformed reading, not a quantization question, and
/// rounding it would cross quantities that were never published.
fn exact_touch_units(touch_size: Decimal, size_increment: Decimal) -> Option<u64> {
    use rust_decimal::prelude::ToPrimitive;
    if size_increment <= Decimal::ZERO {
        return None;
    }
    let units = touch_size.checked_div(size_increment)?;
    if units < Decimal::ZERO || units.fract() != Decimal::ZERO {
        return None;
    }
    units.to_u64()
}

fn cross_book(
    side: Side,
    qty: Decimal,
    limit: Option<Decimal>,
    reading: &MarketReading,
    increment: Decimal,
    size_increment: Decimal,
) -> CrossOutcome {
    let mut remaining = qty;
    let mut filled = Decimal::ZERO;
    let mut notional = Decimal::ZERO;
    let touch_size = match side {
        Side::Buy => reading.ask_sz,
        Side::Sell => reading.bid_sz,
    };
    // The ratio ladder anchors every level at the touch in whole units of
    // the size grid - the shared arithmetic of `ladder_level_units`. An
    // off-grid touch under it is refused outright (asserted in dev builds),
    // never coerced onto the grid.
    let touch_units = match &reading.depth {
        crate::DepthLadder::Geometric { .. } => None,
        crate::DepthLadder::Ratios(_) => {
            let Some(units) = exact_touch_units(touch_size, size_increment) else {
                debug_assert!(
                    false,
                    "a ratio-ladder book published a touch off its integral size grid"
                );
                return CrossOutcome {
                    filled_qty: Decimal::ZERO,
                    vwap_px: None,
                    exhausted: remaining > Decimal::ZERO,
                };
            };
            Some(units)
        }
    };
    let mut level_size = touch_size;
    let touch = taking_touch(side, reading);
    for level in 0..reading.depth.levels() {
        if level > 0 {
            // This level's size, from the shape's own arithmetic. Computed
            // at the top of the iteration so the ratio vector is only ever
            // indexed for a level the walk actually reaches.
            level_size = match &reading.depth {
                crate::DepthLadder::Geometric { growth, .. } => {
                    let Some(grown) = level_size.checked_mul(*growth) else {
                        break;
                    };
                    floor_to_increment(grown, size_increment).max(size_increment)
                }
                crate::DepthLadder::Ratios(ratios) => {
                    let units = mogwai_protocol::ladder_level_units(
                        touch_units.expect("resolved above for every ratio ladder"),
                        level,
                        ratios,
                    );
                    let Some(sized) = Decimal::from(units).checked_mul(size_increment) else {
                        break;
                    };
                    sized
                }
            };
        }
        let offset = increment
            .checked_mul(Decimal::from(level))
            .unwrap_or(Decimal::MAX);
        let price = match side {
            Side::Buy => touch.checked_add(offset),
            Side::Sell => touch.checked_sub(offset),
        };
        let Some(price) = price else { break };
        if limit.is_some_and(|bound| match side {
            Side::Buy => price > bound,
            Side::Sell => price < bound,
        }) {
            break;
        }
        let take = remaining.min(level_size);
        if take > Decimal::ZERO {
            let Some(part) = take.checked_mul(price) else {
                break;
            };
            let Some(next) = notional.checked_add(part) else {
                break;
            };
            notional = next;
            filled += take;
            remaining -= take;
        }
        if remaining <= Decimal::ZERO {
            break;
        }
    }
    let vwap_px = if filled > Decimal::ZERO {
        let raw = notional / filled;
        let floor = floor_to_increment(raw, increment);
        Some(match side {
            Side::Buy if floor < raw => floor + increment,
            _ => floor,
        })
    } else {
        None
    };
    CrossOutcome {
        filled_qty: filled,
        vwap_px,
        exhausted: remaining > Decimal::ZERO,
    }
}

/// The reading a triggered order crosses: the book the sweep carried beside the
/// print that made the order live, with the band the order was accepted under.
///
/// Never a second `read_market`. The print is what made the order live, and a
/// fresh reading at the delivery instant would be exactly the look-ahead the
/// venue refuses.
///
/// `None` when the walk carried no book, which is the reachable refusal the
/// caller answers with a named cancel. A book whose ladder is unresolved is a
/// venue that forgot to resolve it rather than a river that could not be read,
/// so it trips an assertion in test and dev builds and is refused the same way
/// in release rather than crossing a ladder with no levels in it.
fn hit_reading(hit: &Hit, band_ticks: u32) -> Option<MarketReading> {
    let book = hit.book.as_ref()?;
    debug_assert!(
        book.depth.is_some(),
        "the sweep delivered a hit whose ladder was never resolved from a preset"
    );
    let depth = book.depth.clone()?;
    if let crate::DepthLadder::Geometric { levels, growth } = &depth {
        debug_assert!(
            *levels >= 1 && *growth >= Decimal::ONE,
            "the sweep delivered a hit whose ladder was never resolved from a preset"
        );
        if *levels == 0 || *growth < Decimal::ONE {
            return None;
        }
    }
    Some(MarketReading {
        bid_px: book.bid_px,
        ask_px: book.ask_px,
        bid_sz: book.bid_sz,
        ask_sz: book.ask_sz,
        ts_ns: hit.ts_ns,
        band_ticks,
        last_px: hit.px,
        depth,
    })
}

/// The price the first level of an aggressor's walk is quoted at: a buy takes
/// the offer, a sell hits the bid. The one definition of "the touch" on the
/// taking path, so marketability and the walk's first level cannot disagree.
fn taking_touch(side: Side, reading: &MarketReading) -> Decimal {
    match side {
        Side::Buy => reading.ask_px,
        Side::Sell => reading.bid_px,
    }
}

/// The one price a price-less `StopMarket` substitutes everywhere the engine
/// assumes an order has one: its hold, its notional overflow guard, its
/// funded-account requirement and its RNG key. Total for every shape
/// `validate_submit_order` admits.
fn risk_px(order: &SubmitOrder) -> Decimal {
    order
        .price
        .or(order.trigger_price)
        .expect("validated submit carries a price or a trigger")
}

/// Whether a batch moved the ledger and therefore owes an account snapshot. A
/// no-fill transition that frees a hold - a cap-zero reduce-only cancel,
/// a post-only trigger rejection, a trigger-time funds cancel - owes one just
/// as a fill does.
/// Exhaustive over `VenueMessage` deliberately: the predicate claims to answer
/// "did anything move the ledger", and a `matches!` over a hand-written list
/// answers "is it one of the ones I thought of". A variant added later must be
/// classified here rather than inherit `false` silently - which is how
/// `OrderUpdated` and `OrderExpired` came to be missing. An `Ouo` shrink plainly
/// moves the hold, and an expiry releases one; neither is reachable today
/// without an accompanying fill or cancel at either call site, so closing the
/// gap changes no behaviour now and cannot open one later.
pub(crate) fn account_changed(out: &[VenueMessage]) -> bool {
    out.iter().any(|event| match event {
        VenueMessage::OrderFilled(_)
        | VenueMessage::OrderCanceled { .. }
        | VenueMessage::OrderRejected { .. }
        | VenueMessage::OrderUpdated { .. }
        | VenueMessage::OrderExpired { .. } => true,
        // Accepted, triggered and the modify/cancel refusals move nothing: the
        // order is answerable but no balance has changed hands. `AccountState`
        // itself is the snapshot, not a reason to take one.
        VenueMessage::OrderAccepted { .. }
        | VenueMessage::OrderTriggered { .. }
        | VenueMessage::OrderModifyRejected { .. }
        | VenueMessage::OrderCancelRejected { .. }
        | VenueMessage::AccountState(_)
        // Not order lifecycle at all: replies, tape frames and transport
        // notices, none of which an engine batch books a balance through.
        | VenueMessage::RunComplete { .. }
        | VenueMessage::PassengerDurationComplete { .. }
        | VenueMessage::AdmissionRejected { .. }
        | VenueMessage::OrderStatusSnapshot(_)
        | VenueMessage::FillSnapshot(_)
        | VenueMessage::Trade(_)
        | VenueMessage::Quote(_)
        | VenueMessage::FundingRate { .. }
        | VenueMessage::Heartbeat { .. }
        | VenueMessage::FeedLagged { .. }
        | VenueMessage::HavocDiagnostic { .. }
        | VenueMessage::HistoryPage { .. }
        | VenueMessage::HistoryRejected { .. }
        | VenueMessage::ProtocolError { .. } => false,
    })
}

fn fill_quantity(order: &SubmitOrder, fill_fraction: Decimal, size_increment: Decimal) -> Decimal {
    // Defensive guard against an unvalidated `PartialFillNext.fraction`.
    // Public control validation rejects out-of-range fractions, but
    // `Engine::arm` performs no range check of its own, so the engine still
    // protects its arithmetic so direct callers cannot emit zero, negative,
    // or over-sized fills - or panic it. The clamp must run before the
    // multiply: rust_decimal's `Mul` panics on overflow, so an extreme
    // fraction (e.g. `Decimal::MAX`) would take the engine down before
    // `.min(order.quantity)` ever saw the product. With the fraction confined
    // to [0, 1] the product's magnitude is bounded by the already-validated
    // order quantity and cannot overflow. A negative fraction clamps to zero
    // on purpose: that routes it into the existing non-positive fallback
    // below, preserving its full-fill-plus-warn semantics.
    let fill_fraction = fill_fraction.clamp(Decimal::ZERO, Decimal::ONE);
    let candidate = (order.quantity * fill_fraction).min(order.quantity);
    // Re-align to the instrument's size grid: `quantity * fraction` has no
    // reason to land on a size-increment multiple, and a real venue's tick
    // rules could never produce a fill (or the resulting leaves_qty) off that
    // grid. Floor rather than round so the fill never exceeds the fraction
    // the divergence asked for.
    let aligned = floor_to_increment(candidate, size_increment);
    if aligned > Decimal::ZERO {
        return aligned;
    }

    let symbol = order.symbol.as_ref();
    if candidate > Decimal::ZERO {
        // The fraction was a valid positive partial, but `quantity * fraction`
        // is smaller than one size increment: on a minimum-lot order the grid
        // simply cannot represent the partial. Fill zero rather than round the
        // partial up to a full fill - a `PartialFillNext` armed to leave a
        // remainder must never invert into its opposite. Critically this keeps
        // a FOK the divergence was armed to kill dead: `last_qty == 0` leaves
        // the whole order unfilled, so the FOK all-or-nothing gate rejects it
        // instead of letting a full fill sneak through. `on_submit` emits no
        // fill event for a zero `last_qty`.
        tracing::warn!(
            %symbol,
            "PartialFillNext fraction floors below one size increment on a \
             minimum-lot order; the partial cannot be represented on the size \
             grid, so nothing fills"
        );
        Decimal::ZERO
    } else {
        // `candidate <= 0` is the genuinely-degenerate case: the fraction
        // clamped to a non-positive value (an unvalidated direct arm - a
        // negative, zero, or `Decimal::MIN` fraction). Here the defensive
        // fallback is a normal full fill, as documented above.
        tracing::warn!(
            %symbol,
            "PartialFillNext produced non-positive last_qty; treating as a normal full fill"
        );
        order.quantity
    }
}

/// Floors `value` down to the nearest multiple of `increment`. Used to keep a
/// diverged partial fill on the instrument's size grid; `increment <= 0` is
/// not a valid grid, so it passes `value` through unchanged rather than
/// dividing by a non-positive number.
fn floor_to_increment(value: Decimal, increment: Decimal) -> Decimal {
    if increment <= Decimal::ZERO {
        return value;
    }
    match value.checked_div(increment) {
        Some(steps) => steps.trunc() * increment,
        None => value,
    }
}

fn on_increment(value: Decimal, increment: Decimal) -> bool {
    if increment <= Decimal::ZERO {
        return false;
    }
    // `checked_div` rather than `/`: rust_decimal's `Div` panics on overflow,
    // and nothing upstream bounds order quantity/price, so a wildly oversized
    // value (still grid-aligned in principle) must fail this check instead of
    // taking down the engine. A value that cannot even be divided by the
    // increment without overflowing is not on the grid as far as this venue
    // is concerned.
    match value.checked_div(increment) {
        Some(ratio) => ratio.fract() == Decimal::ZERO,
        None => false,
    }
}

/// Distinguishes a cancel/modify target that was never a real order from one
/// that was accepted but has since gone terminal: filled - the no-book engine
/// fills a limit immediately on accept, so it can already be gone by the time
/// a cancel/modify for it arrives - canceled, expired, or refused after
/// acceptance. The reason text names none of them, because it covers all four.
/// `seen_client_order_ids`
/// is populated only on accept and never cleared, so key presence is exactly
/// "this id was once a real order, just not a resting one anymore" - and the
/// venue id retained alongside it goes out on the reject, upholding the wire
/// contract that `venue_order_id` is absent only when the order id is unknown.
/// An id the venue genuinely never saw reads as "unknown order" with no venue
/// id, because none was ever assigned.
fn terminal_or_unknown_reject(
    seen: &HashMap<ClientOrderId, VenueOrderId>,
    client_order_id: &str,
) -> (String, Option<VenueOrderId>) {
    match seen.get(client_order_id) {
        Some(venue_order_id) => (
            "order already terminal".into(),
            Some(venue_order_id.clone()),
        ),
        None => ("unknown order".into(), None),
    }
}

#[cfg(test)]
mod book_cross_tests {
    use super::*;
    use crate::DepthLadder;

    fn reading() -> MarketReading {
        MarketReading {
            bid_px: Decimal::from(99),
            ask_px: Decimal::from(101),
            bid_sz: Decimal::ONE,
            ask_sz: Decimal::ONE,
            last_px: Decimal::from(100),
            ts_ns: 1,
            band_ticks: 0,
            depth: DepthLadder::Geometric {
                levels: 3,
                growth: Decimal::ONE,
            },
        }
    }

    #[test]
    fn a_larger_buy_walks_beyond_the_offer() {
        let one = cross_book(
            Side::Buy,
            Decimal::ONE,
            None,
            &reading(),
            Decimal::ONE,
            Decimal::ONE,
        );
        let three = cross_book(
            Side::Buy,
            Decimal::from(3),
            None,
            &reading(),
            Decimal::ONE,
            Decimal::ONE,
        );
        assert_eq!(one.vwap_px, Some(Decimal::from(101)));
        assert_eq!(three.vwap_px, Some(Decimal::from(102)));
    }

    #[test]
    fn adverse_rounding_never_places_a_buy_inside_the_offer() {
        let mut book = reading();
        book.ask_sz = Decimal::from(2);
        let outcome = cross_book(
            Side::Buy,
            Decimal::from(3),
            None,
            &book,
            Decimal::new(25, 2),
            Decimal::ONE,
        );
        assert_eq!(outcome.vwap_px, Some(Decimal::new(10125, 2)));
    }

    #[test]
    fn a_limit_bound_stops_the_walk() {
        let outcome = cross_book(
            Side::Buy,
            Decimal::from(3),
            Some(Decimal::from(101)),
            &reading(),
            Decimal::ONE,
            Decimal::ONE,
        );
        assert_eq!(outcome.filled_qty, Decimal::ONE);
        assert!(outcome.exhausted);
    }

    fn ratio_reading(touch_sz: Decimal, ratios: &[f64]) -> MarketReading {
        MarketReading {
            bid_sz: touch_sz,
            ask_sz: touch_sz,
            depth: DepthLadder::Ratios(ratios.into()),
            ..reading()
        }
    }

    #[test]
    fn the_ratio_ladder_crosses_the_generator_quantities() {
        // Touch 2 units, ratios 2.0 and 3.0: the ladder is 2, 4, 6 - the
        // exact quantities `ladder_level_units` hands the generator's walk.
        let book = ratio_reading(Decimal::from(2), &[2.0, 3.0]);
        let outcome = cross_book(
            Side::Buy,
            Decimal::from(7),
            None,
            &book,
            Decimal::ONE,
            Decimal::ONE,
        );
        assert_eq!(outcome.filled_qty, Decimal::from(7));
        assert!(!outcome.exhausted);
        // 2 at 101, 4 at 102, 1 at 103: vwap 101.857, adversely rounded up.
        assert_eq!(outcome.vwap_px, Some(Decimal::from(102)));
        // The whole declared ladder is 12; a request beyond it partially
        // fills and never appends a level, exactly as the generator's walk.
        let outcome = cross_book(
            Side::Buy,
            Decimal::from(13),
            None,
            &book,
            Decimal::ONE,
            Decimal::ONE,
        );
        assert_eq!(outcome.filled_qty, Decimal::from(12));
        assert!(outcome.exhausted);
    }

    #[test]
    fn the_ratio_ladder_rounds_ties_to_even_like_the_prototype() {
        // Touch 1 at ratio 2.5: two units behind the touch, not three -
        // the fitted constants were derived under Python's ties-to-even
        // round, and a ties-away crossing would quietly quote deeper
        // liquidity than the generator consumed.
        let book = ratio_reading(Decimal::ONE, &[2.5]);
        let outcome = cross_book(
            Side::Buy,
            Decimal::from(4),
            None,
            &book,
            Decimal::ONE,
            Decimal::ONE,
        );
        assert_eq!(outcome.filled_qty, Decimal::from(3));
        assert!(outcome.exhausted);
    }

    #[test]
    fn the_ratio_ladder_converts_a_fractional_size_grid_exactly() {
        // Size increment 0.5, touch 1.5 (three units): level one is six
        // units, 3.0 on the wire. The conversion is exact division, never
        // a rounding of the touch onto the grid.
        let book = ratio_reading(Decimal::new(15, 1), &[2.0]);
        let outcome = cross_book(
            Side::Buy,
            Decimal::from(4),
            None,
            &book,
            Decimal::ONE,
            Decimal::new(5, 1),
        );
        assert_eq!(outcome.filled_qty, Decimal::from(4));
        assert!(!outcome.exhausted);
        // 1.5 at 101 and 2.5 at 102: vwap 101.625, adversely rounded to 102.
        assert_eq!(outcome.vwap_px, Some(Decimal::from(102)));
    }
}
