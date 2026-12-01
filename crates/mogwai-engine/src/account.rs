// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! The account ledger: balances, positions, order holds, and the
//! `AccountState` snapshot. Includes the saturating arithmetic that keeps
//! unbounded cross-fill accumulation from panicking the engine.

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet},
};

use mogwai_protocol::{AccountState, Balance, OrderFilled, Side, SubmitOrder, Symbol};
use rust_decimal::Decimal;

use crate::Engine;
use crate::exact_sum::ExactSum;

/// What one resting order holds, and in which of the instrument's two
/// currencies. Margin-equity sells are the exception: their shared cover is
/// allocated by the aggregate fold rather than by this per-order shape.
pub(crate) enum Hold {
    /// Nothing is held: a reduce-only order, or a future with no margin policy.
    None,
    /// Settlement (quote) cash: futures initial margin, or a spot buy notional.
    Settlement(Decimal),
    /// Base currency: a spot sell delivering what it already holds.
    Base(Decimal),
}

#[derive(Debug, Default)]
pub(crate) struct Account {
    pub(crate) balances: HashMap<String, Decimal>,
    pub(crate) positions: HashMap<(Symbol, Option<String>), PositionState>,
    /// Sale proceeds credited but not yet settled, each with the instant it
    /// becomes spendable.
    ///
    /// This is what a `T+N` convention actually is: the money is yours the
    /// moment the trade prints, and you cannot use it to buy anything until
    /// settlement. It rides `balances` as a full credit and is subtracted by
    /// `free_balance`, so it appears on the wire as `locked` - which is exactly
    /// what it is, and needs no new balance field for a consumer to understand.
    pub(crate) unsettled: Vec<UnsettledCredit>,
}

/// One sale's proceeds waiting out its settlement period.
#[derive(Debug, Clone)]
pub(crate) struct UnsettledCredit {
    pub(crate) currency: String,
    pub(crate) amount: Decimal,
    /// Sim instant this becomes spendable. Released by the sweeper's pass.
    pub(crate) settles_at_ns: u64,
}

/// One currency's held amount, split by what would release it. Summed into the
/// wire's `Balance.locked` and published beside it as `Balance.held`.
///
/// The three senses used to be added into one running total here, and the
/// consumer got a number that could not be acted on: an order hold frees on
/// cancel, maintenance collateral frees on closing the position, an unsettled
/// credit frees only when its instant arrives. Keeping them apart through the
/// fold costs nothing and is what makes `locked` interpretable.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct HeldParts {
    pub(crate) orders: Decimal,
    pub(crate) margin: Decimal,
    pub(crate) unsettled: Decimal,
}

impl HeldParts {
    /// The three summed, saturating, with `clipped` set if any addition
    /// saturated. This is the only place the total is formed, so `locked` and
    /// the published breakdown cannot disagree about what they mean.
    fn total(self, clipped: &mut bool) -> Decimal {
        let sum = add_clamped(self.orders, self.margin, clipped);
        add_clamped(sum, self.unsettled, clipped)
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct PositionState {
    pub(crate) qty: Decimal,
    pub(crate) avg_px: Decimal,
    pub(crate) mark_px: Decimal,
    /// When this position lifetime began on its ledger: the ordinal of the
    /// first booked fill that opened the row, drawn from the engine's
    /// `position_open_seq`. Preserved through adds, partial closes and flips;
    /// a row closed exactly is removed, so a later fill on the same key opens
    /// a new lifetime with a new ordinal.
    ///
    /// This is the close-order key, second after the symbol, for every path
    /// that walks the book (`Engine::positions_in_close_order`). The position
    /// id string cannot serve: an unpadded sequence sorts `VP-10-` before
    /// `VP-9-`, and a caller-supplied id can compare against the ledger's
    /// random namespace, so its order against a minted leg would change
    /// between launches. The ordinal is unique per ledger, so the order is
    /// total and never falls back to `HashMap` iteration.
    pub(crate) opened: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Warned {
    pub(crate) missing_instrument: HashSet<Symbol>,
    pub(crate) zero_px: HashSet<Symbol>,
    /// Symbols/currencies whose ledger arithmetic has saturated at the Decimal
    /// range boundary (see `add_clamped` and friends). Once a key clips, its
    /// stored value is a boundary, not a true total, so the condition persists
    /// across every later snapshot - warn once per key, not once per event.
    pub(crate) saturated: RefCell<HashSet<SaturationKey>>,
    /// Inverse symbols a caller has offered a non-positive settlement price
    /// for. The mark is refused rather than applied, and the condition is a
    /// property of the caller rather than of one instant, so it would repeat on
    /// every settlement instant of the run - warn once per symbol.
    pub(crate) unpriceable_settlement: HashSet<Symbol>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SaturationKey {
    Symbol(Symbol),
    Currency(String),
}

impl Engine {
    pub(crate) fn rest_open(&mut self, order: crate::OpenOrder) {
        let aggregate_sell_hold = self.is_margin_equity_sell(&order);
        self.add_order_hold(&order);
        self.open.push(order);
        if aggregate_sell_hold {
            self.rebuild_order_holds_excluding(None);
        }
    }

    pub(crate) fn take_open(&mut self, pos: usize) -> crate::OpenOrder {
        let order = self.open.remove(pos);
        if self.is_margin_equity_sell(&order) {
            self.rebuild_order_holds_excluding(None);
        } else {
            self.remove_order_hold(&order);
        }
        order
    }

    pub(crate) fn refresh_open_hold(&mut self, pos: usize, before: &crate::OpenOrder) {
        let aggregate_sell_hold =
            self.is_margin_equity_sell(before) || self.is_margin_equity_sell(&self.open[pos]);
        if aggregate_sell_hold {
            self.rebuild_order_holds_excluding(None);
            return;
        }
        self.remove_order_hold(before);
        let after = self.open[pos].clone();
        self.add_order_hold(&after);
    }

    pub(crate) fn order_hold_entry(
        &self,
        order: &crate::OpenOrder,
    ) -> Option<(String, Decimal, bool)> {
        // A held order-list child places no hold. It cannot execute until its
        // parent fills, and holding funds against it would let a bracket's exit
        // legs starve the entry that has to fill before either can do anything.
        // The hold appears at release, through the same `refresh_open_hold`
        // any other state change goes through. An unactivated trailing order
        // is the same policy at a different gate: it has no price the hold
        // could be computed from (the `?` below would decline it anyway, but
        // the policy is stated rather than incidental), and its hold appears
        // at activation, after the activation-time funds check passes.
        if matches!(
            order.resting,
            crate::Resting::Held | crate::Resting::Unactivated { .. }
        ) {
            return None;
        }
        // Covered equity sells share one finite pool of long shares. Their hold
        // is therefore derived once by `margin_equity_sell_hold`, never once per
        // order here. Giving every sell `net_position` independently handed the
        // same shares to every resting order.
        if self.is_margin_equity_sell(order) {
            return None;
        }
        let instrument = self.instruments.get(&order.submit.symbol)?;
        let price = order.submit.price.or(order.submit.trigger_price)?;
        let mut clipped = false;
        let hold = self.order_hold(&order.submit, order.leaves_qty, price, &mut clipped);
        let entry = match hold {
            Hold::None => None,
            Hold::Settlement(amount) => Some((
                instrument.class.settlement_currency().to_owned(),
                amount,
                clipped,
            )),
            Hold::Base(amount) => instrument
                .class
                .base_currency()
                .map(|currency| (currency.to_owned(), amount, clipped)),
        };
        // A zero hold (a margin policy with `initial_per_contract` of zero)
        // contributes nothing, so it is treated as no entry at all. Without
        // this the incremental cache and the reconciliation fold could
        // disagree about whether a currency KEY exists while agreeing on
        // every amount: the fold inserts a zero entry per zero-hold order,
        // but the incremental remove deletes a key the moment its total hits
        // zero - a spurious debug panic on states that are economically equal.
        entry.filter(|(_, amount, clipped)| !amount.is_zero() || *clipped)
    }

    fn add_order_hold(&mut self, order: &crate::OpenOrder) {
        let Some((currency, amount, mut clipped)) = self.order_hold_entry(order) else {
            return;
        };
        if let Some(total) = self.order_holds.get_mut(currency.as_str()) {
            *total = add_clamped(*total, amount, &mut clipped);
        } else {
            self.order_holds.insert(currency.clone(), amount);
        }
        if clipped {
            self.order_holds_clipped.insert(currency);
        }
    }

    fn remove_order_hold(&mut self, order: &crate::OpenOrder) {
        let Some((currency, amount, _)) = self.order_hold_entry(order) else {
            return;
        };
        if self.order_holds_clipped.contains(&currency) {
            self.rebuild_order_holds_excluding(Some(&order.submit.client_order_id));
            return;
        }
        let Some(total) = self.order_holds.get_mut(&currency) else {
            debug_assert!(false, "hold cache missing currency");
            return;
        };
        *total = total.saturating_sub(amount);
        if total.is_zero() {
            self.order_holds.remove(&currency);
        }
    }

    pub(crate) fn rebuild_order_holds_excluding(&mut self, excluded: Option<&str>) {
        let (holds, clipped) = self.compute_order_holds(excluded);
        self.order_holds = holds;
        self.order_holds_clipped = clipped;
    }

    fn compute_order_holds(
        &self,
        excluded: Option<&str>,
    ) -> (HashMap<String, Decimal>, HashSet<String>) {
        let mut holds = HashMap::<String, Decimal>::new();
        let mut clipped_currencies = HashSet::new();
        for order in self
            .open
            .iter()
            .filter(|order| excluded != Some(order.submit.client_order_id.as_str()))
        {
            let Some((currency, amount, mut clipped)) = self.order_hold_entry(order) else {
                continue;
            };
            let total = holds.entry(currency.clone()).or_default();
            *total = add_clamped(*total, amount, &mut clipped);
            if clipped {
                clipped_currencies.insert(currency);
            }
        }
        for (currency, amount, mut clipped) in self.margin_equity_sell_holds(excluded) {
            let total = holds.entry(currency.clone()).or_default();
            *total = add_clamped(*total, amount, &mut clipped);
            if clipped {
                clipped_currencies.insert(currency);
            }
        }
        (holds, clipped_currencies)
    }

    fn is_margin_equity_sell(&self, order: &crate::OpenOrder) -> bool {
        order.submit.side == Side::Sell
            && !order.submit.reduce_only
            && !matches!(
                order.resting,
                crate::Resting::Held | crate::Resting::Unactivated { .. }
            )
            && self.margin.contains_key(&order.submit.symbol)
            && self
                .instruments
                .get(&order.submit.symbol)
                .is_some_and(|instrument| instrument.class.is_equity())
    }

    /// Aggregate hold for executable sells on margin equities.
    ///
    /// Long shares cover the aggregate worst-case leaves exactly once. The
    /// uncovered remainder is priced at the highest resting sell price. That is
    /// deliberately conservative: another sell may consume the shares first,
    /// and using the highest price keeps the account safe under that fill order.
    ///
    /// Why the highest price is the sound bound, not merely a cautious one.
    /// Under either margin basis the requirement is nondecreasing in the price
    /// the short is established at, and which sells end up uncovered is not
    /// something the account controls - the fill order does. The worst
    /// assignment is therefore the one where the cheapest sells consume the long
    /// shares and the dearest are left short, and pricing the whole uncovered
    /// quantity at the maximum resting price is an upper bound over every
    /// assignment, that one included. The uncovered quantity itself is already
    /// the worst-case one, since it folds exclusive groups by their maximum leg.
    ///
    /// The cost is real and it is consumer-visible, not merely internal: when
    /// resting sell prices differ the excess over an exact allocation appears in
    /// the `Balance.locked` a consumer reads, and in the matching `initial`
    /// margin row. An account resting a sell at 150 and one at 200 against 100
    /// covered shares locks the 200 price on the whole uncovered remainder.
    /// Locking too much only ever refuses an order that a finer allocation would
    /// have admitted, which is the direction a venue may err in; locking too
    /// little admits a short the account cannot carry, which it may not.
    fn margin_equity_sell_holds(&self, excluded: Option<&str>) -> Vec<(String, Decimal, bool)> {
        let mut by_symbol: HashMap<&str, (ExactSum, HashMap<&str, Decimal>, Decimal)> =
            HashMap::new();
        for order in self.open.iter().filter(|order| {
            excluded != Some(order.submit.client_order_id.as_str())
                && self.is_margin_equity_sell(order)
        }) {
            let entry = by_symbol.entry(order.submit.symbol.as_ref()).or_default();
            // A price-less sell still contributes its quantity and contributes
            // no price. Skipping it outright would have dropped the quantity
            // here while `worst_case_leaves` - the fold
            // `margin_equity_sell_hold_with_pending` runs for the same number -
            // counted it, so the two would report different requirements for
            // one account and `margin_requirement`'s stated reconciliation with
            // `held_balances` would be false. Validation admits no such order
            // today (every order type carries a price or a trigger price, and a
            // modify cannot remove either), so this is agreement by
            // construction rather than a live correction: the point is that the
            // two folds cannot disagree even if a future path rests one.
            if let Some(price) = order.submit.price.or(order.submit.trigger_price) {
                entry.2 = entry.2.max(price);
            }
            match order.submit.link.as_ref().filter(|link| {
                matches!(
                    link.contingency,
                    mogwai_protocol::Contingency::Oco | mogwai_protocol::Contingency::Ouo
                )
            }) {
                Some(link) => {
                    let slot = entry
                        .1
                        .entry(link.order_list_id.as_str())
                        .or_insert(Decimal::ZERO);
                    *slot = (*slot).max(order.leaves_qty);
                }
                None => entry.0.add(order.leaves_qty),
            }
        }

        // Both folds below are exact and convert once - the additive legs and
        // the exclusive groups' maxima of one symbol, then the per-symbol
        // requirements of one currency - because both walk a `HashMap`, and a
        // `Decimal` fold over one rounds and saturates in its launch's order.
        let mut totals: HashMap<String, ExactSum> = HashMap::new();
        for (symbol, (mut worst, exclusive, max_price)) in by_symbol {
            let instrument = &self.instruments[symbol];
            let policy = &self.margin[symbol];
            for qty in exclusive.values() {
                worst.add(*qty);
            }
            let mut clipped = false;
            let worst = worst.to_decimal_clamped(&mut clipped);
            if clipped {
                self.warn_saturated(&SaturationKey::Symbol(Symbol::from(symbol)));
            }
            let uncovered =
                (worst - self.net_position(symbol).max(Decimal::ZERO)).max(Decimal::ZERO);
            if uncovered.is_zero() {
                continue;
            }
            totals
                .entry(instrument.class.settlement_currency().to_owned())
                .or_default()
                .add(policy.initial(instrument, uncovered, max_price));
        }
        let mut totals: Vec<_> = totals
            .into_iter()
            .map(|(currency, sum)| {
                let mut clipped = false;
                let amount = sum.to_decimal_clamped(&mut clipped);
                (currency, amount, clipped)
            })
            .collect();
        totals.sort_by(|left, right| left.0.cmp(&right.0));
        totals
    }

    /// The part of the margin-equity sell aggregate that `client_order_id`
    /// alone accounts for, in `currency` - the settlement currency the caller
    /// releases it in. Only that currency's subtotal is differenced: summing
    /// the aggregates across currencies would add amounts in different units.
    /// A clipped subtotal on either side makes the difference meaningless, so
    /// it is warned about here, where the excluded subtotal - which no
    /// snapshot ever publishes - is the only place it is seen.
    pub(crate) fn margin_equity_sell_hold_for(
        &self,
        client_order_id: &str,
        currency: &str,
    ) -> Decimal {
        let in_currency = |holds: Vec<(String, Decimal, bool)>| {
            holds
                .into_iter()
                .find(|(held, _, _)| held == currency)
                .map_or((Decimal::ZERO, false), |(_, amount, clipped)| {
                    (amount, clipped)
                })
        };
        let (current, current_clipped) = in_currency(self.margin_equity_sell_holds(None));
        let (excluded, excluded_clipped) =
            in_currency(self.margin_equity_sell_holds(Some(client_order_id)));
        let mut clipped = current_clipped || excluded_clipped;
        let release = sub_clamped(current, excluded, &mut clipped);
        if clipped {
            self.warn_saturated(&SaturationKey::Currency(currency.to_owned()));
        }
        release
    }

    pub(crate) fn margin_equity_sell_hold_with_pending(
        &self,
        symbol: &str,
        pending: &[SubmitOrder],
    ) -> Decimal {
        let Some(instrument) = self.instruments.get(symbol) else {
            return Decimal::ZERO;
        };
        let Some(policy) = self.margin.get(symbol) else {
            return Decimal::ZERO;
        };
        let worst = self.worst_case_leaves(symbol, Side::Sell, pending);
        let uncovered = (worst - self.net_position(symbol).max(Decimal::ZERO)).max(Decimal::ZERO);
        let max_price = self
            .open
            .iter()
            .filter(|order| {
                self.is_margin_equity_sell(order) && order.submit.symbol.as_ref() == symbol
            })
            .filter_map(|order| order.submit.price.or(order.submit.trigger_price))
            .chain(
                pending
                    .iter()
                    .filter(|order| {
                        order.symbol.as_ref() == symbol
                            && order.side == Side::Sell
                            && !order.reduce_only
                            // The trigger-less trailing shape is deferred-funded
                            // (it rests `Unactivated`), so it contributes no
                            // price here just as `worst_case_leaves` counts no
                            // quantity for it - the two folds must exclude the
                            // same members or the requirement and the count
                            // disagree about one book.
                            && !(order.order_type.trails() && order.trigger_price.is_none())
                            && order
                                .link
                                .as_ref()
                                .is_none_or(|link| link.parent_order_id.is_none())
                    })
                    .filter_map(|order| order.price.or(order.trigger_price)),
            )
            .max()
            .unwrap_or_default();
        policy.initial(instrument, uncovered, max_price)
    }

    /// Compare the fast aggregate with a fresh fold through the authoritative
    /// order book, and panic on any difference.
    ///
    /// This is a debug-only check, called under `cfg!(debug_assertions)` at
    /// every command and sweep boundary, and the choice is deliberate on both
    /// halves. It panics rather than repairing because a drifted hold is a
    /// logic defect in incremental maintenance, and a silent repair would
    /// convert that defect into a log line nobody reads while leaving every
    /// funds decision taken before the repair already wrong. It is debug-only
    /// because the fold is exactly the `O(open orders)` walk with its
    /// per-order allocation that this cache exists to remove: running it in
    /// release would reinstate that cost per command on the funded venue,
    /// which is the only configuration that ships.
    ///
    /// What holds the invariant in release is construction, not verification.
    /// `OpenBook`'s storage is private and every mutation of a resting order's
    /// hold inputs goes through `rest_open`, `take_open` or
    /// `refresh_open_hold`. A new mutation path that bypasses those
    /// three is the defect this design is exposed to, and the debug assertion
    /// is what catches it: the whole test suite runs under it.
    pub(crate) fn reconcile_order_holds(&self) {
        let (holds, clipped) = self.compute_order_holds(None);
        assert_eq!(
            (&self.order_holds, &self.order_holds_clipped),
            (&holds, &clipped),
            "resting-order hold cache drifted from the book"
        );
    }

    #[cfg(all(test, debug_assertions))]
    pub(crate) fn corrupt_order_holds_for_test(&mut self, currency: &str, amount: Decimal) {
        self.order_holds.insert(currency.to_owned(), amount);
    }

    pub(crate) fn apply_fill(&mut self, fill: &OrderFilled) {
        let previous_position = self
            .account
            .positions
            .get(&(
                std::sync::Arc::clone(&fill.symbol),
                self.position_key_id(fill.position_id.as_ref()),
            ))
            .cloned()
            .unwrap_or_default();
        self.apply_position(fill);
        if self.margin.contains_key(&fill.symbol)
            && self
                .instruments
                .get(&fill.symbol)
                .is_some_and(|instrument| instrument.class.is_equity())
        {
            self.rebuild_order_holds_excluding(None);
        }

        // Defense-in-depth, unreachable through `process` today: a fill's
        // `last_px` is `order.price`, which `validate_submit` already proved
        // `> 0`, so a zero price never gets here on the public path. `apply_fill`
        // is private, so the only way in is a future in-crate caller that builds
        // a fill some other way; the warn is kept (rather than an `.expect`
        // panic) so such a caller books its ledger loudly-wrong instead of
        // silently, matching this crate's saturate-and-warn philosophy.
        if fill.last_px == Decimal::ZERO {
            self.warn_zero_px(&fill.symbol);
        }

        // Also defense-in-depth: `validate_submit` rejects an unknown
        // instrument at the door and there is no instrument-removal API, so
        // every accepted fill's symbol resolves here on the public path. Kept
        // for the same reason - a future direct caller with a delisted symbol
        // skips the balance leg with a once-per-symbol warn rather than
        // silently corrupting the ledger or panicking.
        let Some(instrument) = self.instruments.get(&fill.symbol) else {
            self.warn_missing_instrument(&fill.symbol);
            return;
        };

        if instrument.class.is_future() {
            let settlement = instrument.class.settlement_currency().to_owned();
            let before = previous_position;
            let reducing = (before.qty > Decimal::ZERO && fill.side == Side::Sell)
                || (before.qty < Decimal::ZERO && fill.side == Side::Buy);
            if reducing {
                let closed = before.qty.abs().min(fill.last_qty);
                let direction = if before.qty > Decimal::ZERO {
                    Decimal::ONE
                } else {
                    -Decimal::ONE
                };
                // Through `InstrumentDef::unrealized`, which is the one place
                // the inverse arithmetic lives: a coin-margined contract's P and
                // L is `multiplier * qty * (1/entry - 1/exit)`, not
                // `(exit - entry) * qty * multiplier`. Realized and unrealized
                // must come from the same expression or a position's value would
                // jump the moment it closed.
                let pnl = instrument
                    .unrealized(
                        closed.saturating_mul(direction),
                        before.avg_px,
                        fill.last_px,
                    )
                    .unwrap_or(Decimal::ZERO);
                let total = self.account.balances.entry(settlement).or_default();
                *total = total.saturating_add(pnl).saturating_sub(fill.commission);
            } else if !fill.commission.is_zero() {
                let total = self.account.balances.entry(settlement).or_default();
                *total = total.saturating_sub(fill.commission);
            }
            return;
        }
        // Equity moves cash only. The shares are the position, which
        // `apply_position` above already recorded, and crediting them as a
        // balance too would both double-count them and make them spendable as
        // money. This is the spot branch's quote leg without its base leg, and
        // the difference is exactly what makes an equity account statable in one
        // currency where a spot account needs its base priced.
        if matches!(
            instrument.class,
            mogwai_protocol::InstrumentClass::Equity { .. }
        ) {
            let currency = instrument.class.settlement_currency().to_owned();
            let settlement_ns = instrument.class.settlement_ns();
            let mut clipped = false;
            let notional = mul_clamped(
                mul_clamped(fill.last_qty, fill.last_px, &mut clipped),
                instrument.class.multiplier(),
                &mut clipped,
            );
            let proceeds = sub_clamped(notional, fill.commission, &mut clipped);
            let total = self.account.balances.entry(currency.clone()).or_default();
            *total = match fill.side {
                Side::Buy => sub_clamped(
                    *total,
                    add_clamped(notional, fill.commission, &mut clipped),
                    &mut clipped,
                ),
                Side::Sell => add_clamped(
                    *total,
                    sub_clamped(notional, fill.commission, &mut clipped),
                    &mut clipped,
                ),
            };
            // The settlement period. A sale's proceeds are credited above and
            // held unspendable until the instrument's period has run - which is
            // the whole of what `T+N` means to a strategy, and is invisible to
            // one that never tries to spend the money before it lands.
            if fill.side == Side::Sell && settlement_ns > 0 && proceeds > Decimal::ZERO {
                self.account.unsettled.push(UnsettledCredit {
                    currency,
                    amount: proceeds,
                    settles_at_ns: fill.ts_event.saturating_add(settlement_ns),
                });
            }
            if clipped {
                self.warn_saturated(&SaturationKey::Symbol(Symbol::clone(&fill.symbol)));
            }
            return;
        }
        let Some(base) = instrument.class.base_currency().map(str::to_owned) else {
            return;
        };
        let quote = instrument.class.settlement_currency().to_owned();
        // Fees are charged in the settlement currency. A buy adds commission
        // to its quote spend; a sell subtracts commission from its proceeds.
        // The order path includes the same charge in its funded-account checks
        // before this ledger mutation can run.

        // This fill's own notional is representable (`validate_submit` /
        // `on_modify` checked `quantity * price`, and `last_qty <= quantity`),
        // but the running balance totals accumulate notionals across every
        // fill the account has ever taken, and no validator bounds that sum -
        // two individually-valid orders can push a total past `Decimal::MAX`.
        // Saturate instead of letting the operator forms panic; `clipped`
        // surfaces the (persistent) corruption as a once-per-symbol warning.
        let mut clipped = false;
        let notional = mul_clamped(fill.last_qty, fill.last_px, &mut clipped);
        match fill.side {
            Side::Buy => {
                let base_total = self.account.balances.entry(base).or_default();
                *base_total = add_clamped(*base_total, fill.last_qty, &mut clipped);
                let spend = add_clamped(notional, fill.commission, &mut clipped);
                let quote_total = self.account.balances.entry(quote).or_default();
                *quote_total = sub_clamped(*quote_total, spend, &mut clipped);
            }
            Side::Sell => {
                let base_total = self.account.balances.entry(base).or_default();
                *base_total = sub_clamped(*base_total, fill.last_qty, &mut clipped);
                let proceeds = sub_clamped(notional, fill.commission, &mut clipped);
                let quote_total = self.account.balances.entry(quote).or_default();
                *quote_total = add_clamped(*quote_total, proceeds, &mut clipped);
            }
        }
        if clipped {
            self.warn_saturated(&SaturationKey::Symbol(Symbol::clone(&fill.symbol)));
        }
    }

    fn apply_position(&mut self, fill: &OrderFilled) {
        let delta = match fill.side {
            Side::Buy => fill.last_qty,
            Side::Sell => -fill.last_qty,
        };
        let existing = self
            .account
            .positions
            .get(&(
                std::sync::Arc::clone(&fill.symbol),
                self.position_key_id(fill.position_id.as_ref()),
            ))
            .cloned();
        let opens = existing.is_none();
        let current = existing.unwrap_or_default();

        let mut clipped = false;
        let mut next = next_position(&current, delta, fill.last_px, &mut clipped);
        if opens && next.qty != Decimal::ZERO {
            next.opened = self.next_position_open();
        }
        if clipped {
            self.warn_saturated(&SaturationKey::Symbol(Symbol::clone(&fill.symbol)));
        }
        if next.qty == Decimal::ZERO {
            self.account.positions.remove(&(
                std::sync::Arc::clone(&fill.symbol),
                self.position_key_id(fill.position_id.as_ref()),
            ));
        } else {
            self.account.positions.insert(
                (
                    std::sync::Arc::clone(&fill.symbol),
                    self.position_key_id(fill.position_id.as_ref()),
                ),
                next,
            );
        }
    }

    // `&mut self` keeps the snapshot API explicit about warning bookkeeping,
    // although `free_balance` also reaches that bookkeeping through a shared
    // reference and therefore stores it behind interior mutability.
    pub(crate) fn snapshot(&mut self, ts: u64) -> AccountState {
        let (held_balances, mut clipped_currencies) = self.held_balances();
        let currencies: BTreeSet<String> = self
            .account
            .balances
            .keys()
            .chain(held_balances.keys())
            .chain(self.reported_currencies.iter())
            .cloned()
            .collect();
        // Never drop a currency once reported; see `reported_currencies`.
        self.reported_currencies.extend(currencies.iter().cloned());

        let balances = currencies
            .into_iter()
            .map(|currency| {
                let total = *self
                    .account
                    .balances
                    .get(&currency)
                    .unwrap_or(&Decimal::ZERO);
                let parts = held_balances.get(&currency).copied().unwrap_or_default();
                // `total` and the held amount are each in range, but they can sit
                // near opposite Decimal boundaries (a huge short spend vs a
                // huge buy hold), so the difference itself can
                // overflow. Saturate rather than panic; a clipped `free` is
                // already implied by the clipped inputs it derives from.
                let mut clipped = false;
                // The sum is formed here and nowhere else, so `locked` is the
                // three published parts added up rather than a number that
                // merely ought to equal them.
                let held = parts.total(&mut clipped);
                let free = sub_clamped(total, held, &mut clipped);
                if clipped {
                    clipped_currencies.push(currency.clone());
                }
                Balance {
                    currency,
                    total,
                    free,
                    locked: held,
                    held: Some(mogwai_protocol::HeldBreakdown {
                        orders: parts.orders,
                        margin: parts.margin,
                        unsettled: parts.unsettled,
                    }),
                }
            })
            .collect();

        for currency in clipped_currencies {
            self.warn_saturated(&SaturationKey::Currency(currency));
        }

        // `None`, always, and not because the budget is unknown: this crate is
        // the venue-agnostic exchange core and owns no risk policy at all. The
        // thresholds live in `mogwai-venue`'s risk engine, which stamps the
        // field on the way out. An engine that filled this in would be an
        // engine that had opinions about drawdown, which is the boundary this
        // crate exists to keep.
        let order = self.id_namespace.clone().map(|ledger| {
            self.snapshot_revision += 1;
            mogwai_protocol::SnapshotOrder {
                ledger,
                revision: self.snapshot_revision,
            }
        });
        AccountState {
            account_id: self.account_id.clone(),
            balances,
            positions: self.positions(),
            margins: self.margin_requirement(),
            risk: None,
            order,
            ts_event: ts,
        }
    }

    /// The account's net quantity in one symbol, across every position key. The
    /// number a short-sale check is against: under hedging two legs of opposite
    /// sign are one net exposure to the borrow desk.
    ///
    /// Summed exactly, since a hedging ledger's rows sit in a `HashMap`; see
    /// `ExactSum`. A clipped net is warned about under the symbol.
    pub(crate) fn net_position(&self, symbol: &str) -> Decimal {
        let mut clipped = false;
        let net = self
            .account
            .positions
            .iter()
            .filter(|((position_symbol, _), _)| position_symbol.as_ref() == symbol)
            .map(|(_, state)| state.qty)
            .collect::<ExactSum>()
            .to_decimal_clamped(&mut clipped);
        if clipped {
            self.warn_saturated(&SaturationKey::Symbol(Symbol::from(symbol)));
        }
        net
    }

    /// The spendable amount of one currency: the booked total minus every
    /// resting order's hold. This is what the funds checks in
    /// `validate_submit` and `on_modify` compare an order's requirement
    /// against, and it matches the `free` the snapshot reports for the same
    /// currency wherever neither saturates.
    ///
    /// One exact expression - the total less the cached order holds, the
    /// unsettled credits and every row's maintenance - converted once, because
    /// the maintenance terms come from a `HashMap` walk and a `Decimal` fold
    /// over it rounds and saturates in the launch's order. A cached hold that
    /// already clipped, or a final value outside the range, is warned about.
    pub(crate) fn free_balance(&self, currency: &str) -> Decimal {
        let total = *self
            .account
            .balances
            .get(currency)
            .unwrap_or(&Decimal::ZERO);
        let mut clipped = self.order_holds_clipped.contains(currency);
        let mut free = ExactSum::from_term(total);
        free.sub(*self.order_holds.get(currency).unwrap_or(&Decimal::ZERO));
        // Unsettled sale proceeds are held, not absent: the account owns them
        // and cannot spend them until their instant.
        for credit in self
            .account
            .unsettled
            .iter()
            .filter(|credit| credit.currency == currency)
        {
            free.sub(credit.amount);
        }
        for ((symbol, _), position) in &self.account.positions {
            let Some(policy) = self.margin.get(symbol) else {
                continue;
            };
            // Marked, not merely a future. An equity carrying a margin policy is
            // a Reg-T margin account and posts maintenance collateral exactly as
            // a future does; a spot symbol carrying one still moves no number,
            // which is what the class check is here for.
            let Some(instrument) = self
                .instruments
                .get(symbol)
                .filter(|instrument| instrument.class.is_marked())
            else {
                continue;
            };
            if instrument.class.settlement_currency() == currency {
                // At the position's mark, which is what makes a notional-basis
                // requirement move with the price the way a leveraged account's
                // actually does. A per-contract policy ignores the price, so
                // this is the same number it always was for futures.
                free.sub(self.maintenance_term(policy, instrument, symbol, position));
            }
        }
        let free = free.to_decimal_clamped(&mut clipped);
        if clipped {
            self.warn_saturated(&SaturationKey::Currency(currency.to_owned()));
        }
        free
    }

    /// The hold one ordinary resting order contributes, as a currency kind and
    /// an amount. Margin-equity sells are folded as one aggregate because their
    /// cover is shared. A future posts initial margin in settlement cash on
    /// either side (and needs a margin policy to post anything at all); a spot
    /// buy holds quote notional, a spot sell holds base quantity. The
    /// instrument class is consulted before the margin map, so a margin policy
    /// configured against a spot symbol - which venue config rejects at boot,
    /// but the public `set_margin_policy` cannot - moves neither number.
    pub(crate) fn order_hold(
        &self,
        submit: &SubmitOrder,
        leaves: Decimal,
        price: Decimal,
        clipped: &mut bool,
    ) -> Hold {
        if submit.reduce_only {
            return Hold::None;
        }
        let Some(instrument) = self.instruments.get(&submit.symbol) else {
            return Hold::None;
        };
        if instrument.class.is_future() {
            return match self.margin.get(&submit.symbol) {
                // Priced at the caller's `price`, since that is the notional the
                // account is committing to; there is no mark for an order that
                // has not filled. It is the argument and not `submit.price`
                // because a price-less `StopMarket` commits at its trigger, and
                // every caller already resolves that fallback - reaching back
                // into `submit` discarded the resolution and held
                // `initial(qty, 0)`, which under `MarginBasis::Notional` is
                // nothing at all, so a resting stop held no collateral.
                Some(policy) => Hold::Settlement(policy.initial(instrument, leaves, price)),
                None => Hold::None,
            };
        }
        // An equity is a cash account or a margin account, and the margin policy
        // is which. A cash account commits the whole notional on a buy, the way
        // a spot buy does, and places no hold on a sell because it can only
        // ever sell shares it already holds. A margin account commits the
        // Reg-T initial requirement on either side - and on a sell, only for the
        // portion the account is not already long, since selling what you hold
        // is not a short.
        if instrument.class.is_equity() {
            let policy = self.margin.get(&submit.symbol);
            return match (submit.side, policy) {
                (Side::Buy, Some(policy)) => {
                    Hold::Settlement(policy.initial(instrument, leaves, price))
                }
                (Side::Buy, None) => Hold::Settlement(mul_clamped(leaves, price, clipped)),
                (Side::Sell, Some(policy)) => {
                    let uncovered = leaves - self.net_position(&submit.symbol).max(Decimal::ZERO);
                    if uncovered <= Decimal::ZERO {
                        Hold::None
                    } else {
                        Hold::Settlement(policy.initial(instrument, uncovered, price))
                    }
                }
                (Side::Sell, None) => Hold::None,
            };
        }
        match submit.side {
            // One order's `leaves * price` is representable (submit and modify
            // both `checked_mul` the full notional), but the SUM across all
            // resting buys is unbounded - saturate instead of letting `*`
            // panic.
            Side::Buy => Hold::Settlement(mul_clamped(leaves, price, clipped)),
            Side::Sell => Hold::Base(leaves),
        }
    }

    /// Sums the per-order holds. Returns the totals published as `locked` plus the
    /// currencies whose accumulation clipped at the Decimal boundary, so the
    /// caller (`snapshot`, which holds `&mut self`) can warn once per key -
    /// this stays `&self` because it runs inside iteration over `self.open`.
    /// The per-currency held total, its three-way split, and the currencies
    /// whose arithmetic saturated.
    ///
    /// The split is accumulated in the same pass that builds the total rather
    /// than by a second traversal, so the three parts sum to the total by
    /// construction. A separate fold could disagree with this one after any
    /// future edit to either, and the wire contract is that they agree.
    fn held_balances(&self) -> (HashMap<String, HeldParts>, Vec<String>) {
        let mut held: HashMap<String, HeldParts> = self
            .order_holds
            .iter()
            .map(|(currency, amount)| {
                (
                    currency.clone(),
                    HeldParts {
                        orders: *amount,
                        margin: Decimal::ZERO,
                        unsettled: Decimal::ZERO,
                    },
                )
            })
            .collect();
        // Sorted because the source is a `HashSet`: the only consumer is the
        // once-per-currency saturation warning, and an unordered log is a
        // needless nondeterminism in an otherwise deterministic venue.
        let mut clipped_currencies: Vec<_> = self.order_holds_clipped.iter().cloned().collect();
        clipped_currencies.sort();
        let mut margin: HashMap<String, ExactSum> = HashMap::new();
        let mut unsettled: HashMap<String, ExactSum> = HashMap::new();

        for ((symbol, _), position) in &self.account.positions {
            let Some(policy) = self.margin.get(symbol) else {
                continue;
            };
            let Some(instrument) = self.instruments.get(symbol) else {
                continue;
            };
            // Only a marked class posts maintenance collateral - futures,
            // perpetuals, inverses, and an equity whose margin policy makes it a
            // Reg-T margin account. The class is checked here for the same
            // reason `order_hold` checks it: a margin policy attached to
            // a spot symbol must move no number.
            if !instrument.class.is_marked() {
                continue;
            }
            let currency = instrument.class.settlement_currency().to_owned();
            margin
                .entry(currency)
                .or_default()
                .add(self.maintenance_term(policy, instrument, symbol, position));
        }

        // Unsettled sale proceeds, so the `locked` a consumer reads is the same
        // number `free_balance` subtracts. A wire snapshot that disagreed with
        // the venue's own funds check would be the worst of both.
        for credit in &self.account.unsettled {
            unsettled
                .entry(credit.currency.clone())
                .or_default()
                .add(credit.amount);
        }

        // Converted once per currency, in currency order, so neither the
        // `HashMap` walk above nor the warning order depends on the launch.
        let mut converted: Vec<_> = margin
            .into_iter()
            .map(|(currency, sum)| (currency, sum, true))
            .chain(
                unsettled
                    .into_iter()
                    .map(|(currency, sum)| (currency, sum, false)),
            )
            .collect();
        converted.sort_by(|left, right| (&left.0, left.2).cmp(&(&right.0, right.2)));
        for (currency, sum, is_margin) in converted {
            let mut clipped = false;
            let amount = sum.to_decimal_clamped(&mut clipped);
            if clipped {
                clipped_currencies.push(currency.clone());
            }
            let parts = held.entry(currency).or_default();
            if is_margin {
                parts.margin = amount;
            } else {
                parts.unsettled = amount;
            }
        }

        (held, clipped_currencies)
    }

    fn warn_missing_instrument(&mut self, symbol: &str) {
        if self.warned.missing_instrument.insert(symbol.into()) {
            tracing::warn!(%symbol, "account balance leg skipped for unknown instrument");
        }
    }

    /// Warn rather than refuse, ruled 2026-08-20 alongside [`Engine::settle`]'s
    /// inverse guard. Refusing a non-positive price at the fill was considered
    /// and rejected: by the time a fill is booked the tape has already produced
    /// the print, and aborting the serving path over it is the one thing no
    /// venue does. `Engine::position_unrealized_checked`'s zero answer is the
    /// backstop for what gets through here, not the policy.
    fn warn_zero_px(&mut self, symbol: &str) {
        if self.warned.zero_px.insert(symbol.into()) {
            tracing::warn!(%symbol, "account fill booked with zero price");
        }
    }

    /// An inverse position cannot be settled at a non-positive price, so the
    /// mark is declined and the position is left where it was. See
    /// [`Engine::settle`] for why a price like that is a caller defect rather
    /// than a market event.
    pub(crate) fn warn_unpriceable_settlement(&mut self, symbol: &Symbol) {
        if self
            .warned
            .unpriceable_settlement
            .insert(Symbol::clone(symbol))
        {
            tracing::warn!(
                %symbol,
                "settlement declined: an inverse contract has no value at a non-positive price, \
                 so the position keeps the mark it had"
            );
        }
    }

    /// One position row's maintenance requirement, clamped to `Decimal::MAX`
    /// where the policy's arithmetic overflowed, and warned about once per
    /// symbol when it did. The one maintenance reader of every position walk -
    /// `free_balance`, `held_balances`, `margin_requirement` and the breach
    /// test - so none of them clamps silently.
    pub(crate) fn maintenance_term(
        &self,
        policy: &crate::MarginPolicy,
        def: &mogwai_protocol::InstrumentDef,
        symbol: &Symbol,
        position: &PositionState,
    ) -> Decimal {
        policy
            .maintenance_checked(def, position.qty, position.mark_px)
            .unwrap_or_else(|| {
                self.warn_saturated(&SaturationKey::Symbol(Symbol::clone(symbol)));
                Decimal::MAX
            })
    }

    /// `crate::position_unrealized` at `mark_px`, warning once per symbol
    /// when the checked form overflowed and the answer is the clamp toward the
    /// gain's sign. Every clamped unrealized reader comes through here: the
    /// breach test's derivative collateral, `unrealized_pnl`, the wire
    /// position rows and the settlement credit.
    pub(crate) fn unrealized_term(
        &self,
        def: &mogwai_protocol::InstrumentDef,
        symbol: &Symbol,
        position: &PositionState,
        mark_px: Decimal,
    ) -> Decimal {
        if crate::position_unrealized_checked(def, position.qty, position.avg_px, mark_px).is_none()
        {
            self.warn_saturated(&SaturationKey::Symbol(Symbol::clone(symbol)));
        }
        crate::position_unrealized(def, position.qty, position.avg_px, mark_px)
    }

    /// What one row contributes to the breach test's collateral (see
    /// `crate::row_collateral_checked`), clamped toward the row's sign and
    /// warned about once per symbol where the arithmetic overflowed. The sum
    /// over the terms stays exact over whatever the terms are; a clamped term
    /// makes the verdict unreliable, and the warning is what says so.
    pub(crate) fn collateral_term(
        &self,
        def: &mogwai_protocol::InstrumentDef,
        symbol: &Symbol,
        position: &PositionState,
    ) -> Decimal {
        if def.class.is_future() {
            return self.unrealized_term(def, symbol, position, position.mark_px);
        }
        crate::row_collateral_checked(def, position).unwrap_or_else(|| {
            self.warn_saturated(&SaturationKey::Symbol(Symbol::clone(symbol)));
            if position.qty.is_sign_negative() {
                Decimal::MIN
            } else {
                Decimal::MAX
            }
        })
    }

    /// Saturation is sticky, so this fires once per namespaced key rather than
    /// flooding the log on every subsequent fill and snapshot.
    pub(crate) fn warn_saturated(&self, key: &SaturationKey) {
        if self.warned.saturated.borrow_mut().insert(key.clone()) {
            let (namespace, key) = match key {
                SaturationKey::Symbol(symbol) => ("symbol", symbol.as_ref()),
                SaturationKey::Currency(currency) => ("currency", currency.as_str()),
            };
            tracing::warn!(
                %namespace,
                %key,
                "ledger arithmetic saturated at the Decimal range boundary; \
                 the stored value is clipped, not an exact total"
            );
        }
    }
}

fn next_position(
    current: &PositionState,
    delta: Decimal,
    px: Decimal,
    clipped: &mut bool,
) -> PositionState {
    if current.qty == Decimal::ZERO {
        return PositionState {
            qty: delta,
            avg_px: px,
            mark_px: px,
            opened: current.opened,
        };
    }

    if same_sign(current.qty, delta) {
        // The VWAP numerator is a sum of notionals: each product is bounded
        // by its own order's `checked_mul` at submit time, but the running
        // position can carry an arbitrary accumulated notional, so both
        // products and the sum can overflow on input every validator rightly
        // accepted. Saturate rather than panic (this was a caller-reachable
        // panic through `process` with two individually-valid orders).
        let current_abs = current.qty.abs();
        let delta_abs = delta.abs();
        let numerator = add_clamped(
            mul_clamped(current_abs, current.avg_px, clipped),
            mul_clamped(delta_abs, px, clipped),
            clipped,
        );
        let denominator = add_clamped(current_abs, delta_abs, clipped);
        // The true VWAP is a weighted average of `avg_px` and `px`, so it is
        // always representable; the division fails only when the numerator
        // itself already saturated, and then the newest fill's price is as
        // honest an estimate as any other clipped value.
        let avg_px = numerator.checked_div(denominator).unwrap_or_else(|| {
            *clipped = true;
            px
        });
        return PositionState {
            qty: add_clamped(current.qty, delta, clipped),
            avg_px,
            mark_px: current.mark_px,
            opened: current.opened,
        };
    }

    let current_abs = current.qty.abs();
    let delta_abs = delta.abs();
    // Opposite signs: the magnitude shrinks (or flips within the larger
    // operand's range), so this addition cannot overflow.
    let qty = current.qty + delta;
    if delta_abs < current_abs {
        PositionState {
            qty,
            avg_px: current.avg_px,
            mark_px: current.mark_px,
            opened: current.opened,
        }
    } else if delta_abs == current_abs {
        PositionState {
            qty: Decimal::ZERO,
            avg_px: Decimal::ZERO,
            mark_px: Decimal::ZERO,
            opened: current.opened,
        }
    } else {
        PositionState {
            qty,
            avg_px: px,
            mark_px: current.mark_px,
            opened: current.opened,
        }
    }
}

fn same_sign(a: Decimal, b: Decimal) -> bool {
    (a > Decimal::ZERO && b > Decimal::ZERO) || (a < Decimal::ZERO && b < Decimal::ZERO)
}

// Overflow-tolerant arithmetic for the ledger accumulation paths.
//
// `validate_submit` and `on_modify` bound a single order's notional with
// `checked_mul`, so any one fill's arithmetic is representable - but nothing
// bounds what many individually-valid orders accumulate to. Balance totals,
// held funds, the position VWAP numerator and the snapshot's
// `total - locked` all combine values across fills and orders, and
// rust_decimal's operator forms panic on overflow, so two orders the
// validators rightly accept could crash the engine mid-fill. These helpers
// compute checked first and saturate at the Decimal range boundary on
// overflow, flagging `clipped` so the caller can surface a once-per-key
// warning through `Engine::warn_saturated`: a saturated ledger is
// numerically wrong, and clipping silently would corrupt the accounting
// invisibly, but a loudly-wrong fake venue beats one that panics
// mid-scenario.
//
// The wrongness is sticky, and the warning must not be read as a transient:
// once a value has clipped, a later opposite-direction fill moves off the
// clipped base rather than back toward the true one, so the ledger stays wrong
// for the rest of the run. The saturation is a loud failure mode, not a
// self-healing one.

fn add_clamped(a: Decimal, b: Decimal, clipped: &mut bool) -> Decimal {
    a.checked_add(b).unwrap_or_else(|| {
        *clipped = true;
        a.saturating_add(b)
    })
}

fn sub_clamped(a: Decimal, b: Decimal, clipped: &mut bool) -> Decimal {
    a.checked_sub(b).unwrap_or_else(|| {
        *clipped = true;
        a.saturating_sub(b)
    })
}

fn mul_clamped(a: Decimal, b: Decimal, clipped: &mut bool) -> Decimal {
    a.checked_mul(b).unwrap_or_else(|| {
        *clipped = true;
        a.saturating_mul(b)
    })
}
