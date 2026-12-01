// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! Enforcing one account's policy against its own equity.
//!
//! The venue enforces rather than reports: a strategy that would have been
//! liquidated must actually be liquidated, or the forward claim is worth
//! nothing. What is published alongside is for the evaluator - mogwai presents
//! no dashboard, so numbers that are not on the wire cannot be judged after the
//! run.
//!
//! Evaluated at tick resolution, which is the design ruling: peak equity tracks
//! every tick, because at a real venue the ratchet is effectively tick-by-tick
//! and a spike lasting 200 ms still spends budget. This ran on the fill
//! sweeper's mark cadence until 2026-08-16, so a spike entirely between two
//! marks was invisible and the account kept room it should have lost.
//!
//! It is not closed by evaluating per tick. Equity is linear in each price it
//! depends on, so an account holding one marked symbol attains its extreme over
//! a span at that symbol's price extreme. The tape thread records the high and
//! the low that river reached (`crate::extremes`), and the sweeper replays those
//! two readings in the order the tape reached them before observing the close.
//! Two valuations per pass answer what thousands would have for a fixed floor,
//! the engine lock is still taken once, and the tape thread's whole
//! contribution is two comparisons per tick. They do not for a peak-equity
//! trailing drawdown: its floor rises with the running peak, so an interior
//! print that is neither extreme can breach a floor raised earlier in the same
//! span. That is a known gap, closed only by observing every print of the span
//! in record order; see `crate::extremes`.
//!
//! That is exact, for a fixed floor, for an account on one river. An account rides as many rivers as
//! its passengers have boarded, and the sweeper judges its policy once per due
//! boat, so the span in hand covers that boat's river and every other symbol the
//! account holds is valued at its last mark. Equity is then a sum whose extreme
//! need not sit at either river's extreme, so the cross-river component is
//! evaluated at mark cadence and the ratchet below sees a partial reconstruction
//! of the interval, ordered by whichever boat came due first. It is a stated
//! bound of the model rather than a defect: what a policy measures per symbol -
//! a trailing stop, which is monotone in its own river's tape - stays exact.
//!
//! The time order is what keeps it honest. A span that spiked and then fell is a
//! different run from one that fell and then spiked: in the first the ratchet
//! raises the floor before the fall tests it. Replaying favourable-first would
//! invent breaches that never happened, which is the opposite error to the
//! leniency being removed.

use mogwai_protocol::risk::{
    AccountPolicy, Breach, BreachAction, BreachedRule, RiskState, TrailingBasis,
};
use rust_decimal::Decimal;

/// Whether this shape reaches `currency` in the venue's one-hop valuation
/// model.
///
/// A future settling in `currency` moves only that currency and carries its own
/// unrealized, so it qualifies. A spot pair quoted in `currency` qualifies too:
/// that pair's own mark is the one hop that prices its base asset. "Reaches"
/// means that hop and no other. A second hop would require an exchange-rate
/// surface and therefore a price the venue did not observe.
pub(crate) fn reaches_policy_currency(
    def: &mogwai_protocol::InstrumentDef,
    currency: &str,
) -> bool {
    def.class.settlement_currency() == currency
}

/// Nanoseconds in one minute, for the reset-boundary arithmetic.
const NANOS_PER_MINUTE: u64 = 60 * 1_000_000_000;

/// The evolving half of an account's risk position: what the policy needs to
/// remember between evaluations.
#[derive(Debug)]
pub(crate) struct RiskLedger {
    policy: AccountPolicy,
    /// Equity at construction. The static overall drawdown measures from this
    /// and never updates: a peak that is given back does not raise this floor.
    opening_equity: Decimal,
    /// Ratcheted high-water mark. Starts at the opening equity, so an account
    /// that only ever loses still has a meaningful floor.
    peak_equity: Decimal,
    day_open_equity: Decimal,
    /// Which reset period `day_open_equity` was taken in, so a crossing is
    /// detected without keeping a wall clock.
    day_index: u64,
    /// Frozen once a rule fires. A breached account is not re-evaluated: the
    /// first breach is the one that describes the run.
    breach: Option<Breach>,
    /// Set by a `LockUntilReset` breach and cleared at the next boundary.
    locked: bool,
    /// The last equity reading the ledger consumed, which is what `state`
    /// publishes. The opening equity until the first evaluation.
    last_equity: Decimal,
}

/// What the caller must do about an evaluation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Nothing to do.
    Clear,
    /// A rule fired. Flatten, then apply the action.
    Breached(Breach),
}

/// The UTC minute a policy resets its daily loss limit at, or `None` when it
/// polices no daily loss at all and so has no boundary to cross.
///
/// Stated over the policy rather than only over a live ledger, because the
/// upgrade path has to ask it of a policy whose ledger does not exist yet: a
/// resetting claim is served a ledger minted after the check.
pub(crate) fn daily_reset_minute_of(policy: &AccountPolicy) -> Option<u32> {
    policy
        .daily_loss_limit
        .as_ref()
        .map(|_| policy.reset_minute_utc)
}

impl RiskLedger {
    pub(crate) fn new(policy: AccountPolicy, opening_equity: Decimal, now_ns: u64) -> Self {
        Self {
            opening_equity,
            peak_equity: opening_equity,
            day_open_equity: opening_equity,
            day_index: day_index(now_ns, policy.reset_minute_utc),
            policy,
            breach: None,
            locked: false,
            last_equity: opening_equity,
        }
    }

    /// The currency this policy's thresholds are stated in, if it polices
    /// anything.
    pub(crate) fn currency(&self) -> Option<&str> {
        self.policy.currency.as_deref()
    }

    /// The currency only when this ledger actually enforces a rule.
    pub(crate) fn policed_currency(&self) -> Option<&str> {
        (!self.is_unpoliced()).then_some(self.currency()).flatten()
    }

    /// Whether this ledger enforces nothing at all.
    ///
    /// Asked by the account-frame stamp: an unpoliced account has no
    /// thresholds, so it has no remaining budget to publish, and a frame
    /// carrying a risk block of all-`None` optionals would read as a policed
    /// account with nothing left rather than as an account under no policy.
    pub(crate) fn is_unpoliced(&self) -> bool {
        self.policy.is_unpoliced()
    }

    /// Whether the account may open. A locked account is flat and stays flat
    /// until its next reset; a terminated one never opens again.
    pub(crate) fn is_locked(&self) -> bool {
        self.locked
            || matches!(&self.breach, Some(breach) if breach.action == BreachAction::Terminate)
    }

    /// The position cap, if the policy sets one. Refused at entry, not
    /// evaluated on the mark: an oversized submit is a consumer error.
    pub(crate) fn max_position(&self) -> Option<Decimal> {
        self.policy.max_position.as_ref().map(|cap| cap.quantity)
    }

    pub(crate) fn daily_reset_minute(&self) -> Option<u32> {
        daily_reset_minute_of(&self.policy)
    }

    /// Fold one equity reading in, and say what it costs.
    ///
    /// Order matters here. The day boundary is crossed first, so a reading in a
    /// new period is measured against that period's opening equity rather than
    /// yesterday's. The ratchet is applied second, before the thresholds are
    /// compared, because a reading that sets a new peak cannot simultaneously
    /// breach the floor that peak just raised.
    pub(crate) fn observe(&mut self, equity: Decimal, now_ns: u64) -> Verdict {
        if self.breach.is_some() {
            return Verdict::Clear;
        }
        // Consumed from here on: a terminated ledger takes nothing, while a
        // locked one still ratchets and crosses its reset below.
        self.last_equity = equity;
        let today = day_index(now_ns, self.policy.reset_minute_utc);
        // Forward only. Readings do not arrive in simulated-time order: each
        // river's boat is swept on its own schedule and anchored on its own
        // placement instant, so a pass on one river can offer an extreme older
        // than the close another river's pass has already observed. Crossing
        // on inequality rolled the period backward and lifted a daily lock on
        // evidence older than the breach. An older reading is folded into the
        // current period instead.
        if today > self.day_index {
            self.day_index = today;
            self.day_open_equity = equity;
            // A daily limit that locked the account lifts here, which is the
            // whole difference between it and a terminating rule.
            self.locked = false;
            if let Some(trailing) = &self.policy.trailing_drawdown
                && trailing.basis == TrailingBasis::EndOfDayBalance
            {
                // The soft basis ratchets only here, on the period's closing
                // equity, so an intraday spike given back never counts.
                self.peak_equity = self.peak_equity.max(equity);
            }
        }
        if let Some(trailing) = &self.policy.trailing_drawdown
            && trailing.basis == TrailingBasis::PeakEquity
        {
            self.peak_equity = self.peak_equity.max(equity);
        }
        // An already-acted lock is inert until the reset above lifts it. The
        // ratchet still runs, because the peak is a property of the tape rather
        // than of the account's permission to trade, and a rule below this one
        // is evaluated the first pass after the lift rather than never.
        if self.locked {
            return Verdict::Clear;
        }

        let mut first = None;
        let mut terminating = None;
        if let Some(trailing) = &self.policy.trailing_drawdown {
            let threshold = self.trailing_threshold(trailing.amount, trailing.lock_at_equity);
            if equity < threshold {
                let candidate = (
                    BreachedRule::TrailingDrawdown,
                    trailing.on_breach,
                    threshold,
                );
                first = Some(candidate);
                if trailing.on_breach == BreachAction::Terminate {
                    terminating = Some(candidate);
                }
            }
        }
        if let Some(daily) = &self.policy.daily_loss_limit {
            let threshold = self.day_open_equity - daily.amount;
            if equity < threshold {
                let candidate = (BreachedRule::DailyLossLimit, daily.on_breach, threshold);
                first.get_or_insert(candidate);
                if daily.on_breach == BreachAction::Terminate && terminating.is_none() {
                    terminating = Some(candidate);
                }
            }
        }
        if let Some(overall) = &self.policy.overall_drawdown {
            let threshold = self.opening_equity - overall.amount;
            if equity < threshold {
                let candidate = (BreachedRule::OverallDrawdown, overall.on_breach, threshold);
                first.get_or_insert(candidate);
                if overall.on_breach == BreachAction::Terminate && terminating.is_none() {
                    terminating = Some(candidate);
                }
            }
        }
        if let Some((rule, action, threshold)) = terminating.or(first) {
            return self.fire(rule, action, equity, threshold, now_ns);
        }
        Verdict::Clear
    }

    /// The trailing floor: the ratcheted peak less the allowance, except that
    /// a `lock_at_equity` freezes it once it reaches that level.
    fn trailing_threshold(&self, amount: Decimal, lock_at: Option<Decimal>) -> Decimal {
        let trailed = self.peak_equity - amount;
        match lock_at {
            Some(locked) if trailed >= locked => locked,
            _ => trailed,
        }
    }

    fn fire(
        &mut self,
        rule: BreachedRule,
        action: BreachAction,
        equity: Decimal,
        threshold: Decimal,
        now_ns: u64,
    ) -> Verdict {
        let breach = Breach {
            rule,
            action,
            ts_event: now_ns,
            equity,
            threshold,
        };
        self.locked = true;
        // A lock is remembered as a lock and not as a terminal breach, so the
        // next reset can lift it. Only a terminating rule is recorded as the
        // breach that describes the run.
        if action == BreachAction::Terminate {
            self.breach = Some(breach.clone());
        }
        Verdict::Breached(breach)
    }

    /// What to publish for a policed account: the budget as of the last
    /// reading the ledger consumed. Computed from the ledger rather than
    /// stored, so it can never disagree with the thresholds the enforcement
    /// used, and taking no equity so no caller can hand it a fresher
    /// valuation than the one judged.
    ///
    /// It once took the equity from its caller, which valued the engine at
    /// stamp time - after a sweep's liquidation, or on an order between
    /// sweeps - and substituted zero where the valuation failed, exactly where
    /// enforcement declines to judge, so a strategy could read a budget no
    /// evaluation produced.
    pub(crate) fn state(&self) -> RiskState {
        self.state_at(self.last_equity)
    }

    /// The same block against an equity the caller supplies. In production
    /// only the unpoliced `GET /account` preview takes it, which reports a
    /// live valuation for the evaluator and has no budget for it to
    /// contradict; tests use it to read thresholds at a chosen equity. A
    /// policed publication goes through `state`.
    pub(crate) fn preview_state(&self, equity: Decimal) -> RiskState {
        self.state_at(equity)
    }

    fn state_at(&self, equity: Decimal) -> RiskState {
        let trailing = self
            .policy
            .trailing_drawdown
            .as_ref()
            .map(|trailing| self.trailing_threshold(trailing.amount, trailing.lock_at_equity));
        RiskState {
            equity,
            peak_equity: self.peak_equity,
            day_open_equity: self.day_open_equity,
            trailing_threshold: trailing,
            trailing_remaining: trailing.map(|threshold| equity - threshold),
            daily_remaining: self
                .policy
                .daily_loss_limit
                .as_ref()
                .map(|daily| equity - (self.day_open_equity - daily.amount)),
            overall_threshold: self
                .policy
                .overall_drawdown
                .as_ref()
                .map(|overall| self.opening_equity - overall.amount),
            overall_remaining: self
                .policy
                .overall_drawdown
                .as_ref()
                .map(|overall| equity - (self.opening_equity - overall.amount)),
            max_position: self.policy.max_position.as_ref().map(|cap| cap.quantity),
            breached: self.breach.clone(),
        }
    }
}

/// Account equity in one currency, answered by the engine because only it knows
/// which instrument prices which asset.
///
/// One currency and never a sum across them. An earlier version summed every
/// balance total, which silently valued one unit of any asset at one unit of
/// any other - and that is not an exotic case, it is the default one: a spot
/// fill credits the base asset as a currency balance, so buying one BTC at
/// 60,000 leaves `BTC: 1` beside `USDT: -60,000` and the sum read a 59,999 loss
/// on a trade that changed nothing.
///
/// `None` when the account holds something nothing prices in `currency`, which
/// is the caller's signal to refuse rather than to enforce against a wrong
/// number.
pub(crate) fn equity_in(engine: &mogwai_engine::Engine, currency: &str) -> Option<Decimal> {
    engine.valuation_in(currency)
}

/// Which reset period a sim instant falls in.
///
/// The period is a whole day offset by the account's reset minute, so crossing
/// the minute increments the index whatever the calendar underneath is doing.
/// That is what lets the daily budget reset without a rule about loops.
///
/// A day here is defined by the account policy and not by the instrument, which
/// is why the minute does not come from `[instrument.calendar]` even though that
/// carries a settlement minute and real open windows. A prop firm's reset is its
/// own instant, typically 17:00 or 18:00 in New York, and is a property of the
/// account rather than of whatever it trades.
///
/// The policy names an instant on the tape's civil clock and the reset fires
/// whenever sim time crosses it, so a one-session loop crosses it once per loop
/// and a multi-day loop as often as it contains it. A footprint that never
/// contains the instant never resets, which is a known open hazard rather than
/// an accident of this function.
fn day_index(now_ns: u64, reset_minute_utc: u32) -> u64 {
    let offset = u64::from(reset_minute_utc) * NANOS_PER_MINUTE;
    now_ns.saturating_sub(offset) / (24 * 60 * NANOS_PER_MINUTE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mogwai_protocol::risk::{DailyLossLimit, OverallDrawdown, TrailingDrawdown};

    const DAY: u64 = 24 * 60 * NANOS_PER_MINUTE;

    fn trailing(amount: u64, basis: TrailingBasis) -> AccountPolicy {
        AccountPolicy {
            trailing_drawdown: Some(TrailingDrawdown {
                amount: Decimal::from(amount),
                basis,
                lock_at_equity: None,
                on_breach: BreachAction::Terminate,
            }),
            daily_loss_limit: None,
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        }
    }

    /// The case that motivated the whole feature: a day ending 3,000 up having
    /// spent 700 of drawdown budget, because the floor ratcheted on a peak that
    /// was touched and not held.
    #[test]
    fn a_peak_that_is_given_back_still_spends_budget() {
        let mut ledger =
            RiskLedger::new(trailing(2_000, TrailingBasis::PeakEquity), 50_000.into(), 0);
        assert_eq!(ledger.observe(53_700.into(), 1), Verdict::Clear);
        let state = ledger.preview_state(53_000.into());
        assert_eq!(
            state.trailing_threshold,
            Some(51_700.into()),
            "the floor ratcheted to the peak less the allowance"
        );
        assert_eq!(
            state.trailing_remaining,
            Some(1_300.into()),
            "up 3,000 on the day and 700 of the 2,000 budget is gone"
        );
    }

    /// A policed block publishes the reading the ledger consumed, not whatever
    /// the caller valued at stamp time. The stamp once valued the engine after
    /// a sweep's liquidation, so a frame showed a budget no evaluation had
    /// judged, and zero where the valuation failed.
    #[test]
    fn the_published_budget_is_the_last_consumed_reading() {
        let mut ledger =
            RiskLedger::new(trailing(2_000, TrailingBasis::PeakEquity), 50_000.into(), 0);
        assert_eq!(
            ledger.state().equity,
            Decimal::from(50_000),
            "the opening equity before any evaluation"
        );
        assert_eq!(ledger.observe(53_700.into(), 1), Verdict::Clear);
        assert_eq!(ledger.observe(53_000.into(), 2), Verdict::Clear);
        let state = ledger.state();
        assert_eq!(state.equity, Decimal::from(53_000));
        assert_eq!(state.trailing_remaining, Some(1_300.into()));
        assert!(matches!(
            ledger.observe(40_000.into(), 3),
            Verdict::Breached(_)
        ));
        assert_eq!(ledger.observe(60_000.into(), 4), Verdict::Clear);
        assert_eq!(
            ledger.state().equity,
            Decimal::from(40_000),
            "a terminated ledger consumes nothing after its breach"
        );
    }

    /// The soft basis is the reason two accounts advertising the same number
    /// are different accounts: the same intraday spike costs nothing.
    #[test]
    fn an_end_of_day_basis_ignores_the_intraday_spike() {
        let mut ledger = RiskLedger::new(
            trailing(2_000, TrailingBasis::EndOfDayBalance),
            50_000.into(),
            0,
        );
        assert_eq!(ledger.observe(53_700.into(), 1), Verdict::Clear);
        assert_eq!(
            ledger.preview_state(53_000.into()).trailing_threshold,
            Some(48_000.into()),
            "an intraday peak does not ratchet an end-of-day trail"
        );
    }

    #[test]
    fn a_trailing_breach_terminates() {
        let mut ledger =
            RiskLedger::new(trailing(2_000, TrailingBasis::PeakEquity), 50_000.into(), 0);
        let Verdict::Breached(breach) = ledger.observe(47_999.into(), 1) else {
            panic!("crossing the floor breaches");
        };
        assert_eq!(breach.rule, BreachedRule::TrailingDrawdown);
        assert_eq!(breach.action, BreachAction::Terminate);
        assert!(ledger.is_locked(), "a terminated account never opens again");
    }

    /// A locked account is not a dead one, which is the whole difference
    /// between the two breach actions.
    #[test]
    fn a_daily_lock_lifts_at_the_next_reset() {
        let policy = AccountPolicy {
            trailing_drawdown: None,
            daily_loss_limit: Some(DailyLossLimit {
                amount: Decimal::from(500),
                on_breach: BreachAction::LockUntilReset,
            }),
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        };
        let mut ledger = RiskLedger::new(policy, 50_000.into(), 0);
        let Verdict::Breached(breach) = ledger.observe(49_499.into(), 1) else {
            panic!("crossing the daily floor breaches");
        };
        assert_eq!(breach.rule, BreachedRule::DailyLossLimit);
        assert!(ledger.is_locked());

        assert_eq!(ledger.observe(49_499.into(), DAY + 1), Verdict::Clear);
        assert!(
            !ledger.is_locked(),
            "the next session restores the daily budget"
        );
        assert_eq!(
            ledger.preview_state(49_499.into()).day_open_equity,
            49_499.into(),
            "the new day measures from where the account actually opened it"
        );
    }

    /// A reading from an earlier day, offered by another river's pass, must not
    /// roll the period back
    /// and lift a lock the current day earned.
    #[test]
    fn an_older_days_reading_does_not_lift_a_daily_lock() {
        let policy = AccountPolicy {
            trailing_drawdown: None,
            daily_loss_limit: Some(DailyLossLimit {
                amount: Decimal::from(500),
                on_breach: BreachAction::LockUntilReset,
            }),
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        };
        let mut ledger = RiskLedger::new(policy, 50_000.into(), DAY + 1);
        assert!(matches!(
            ledger.observe(49_499.into(), DAY + 2),
            Verdict::Breached(_)
        ));
        assert_eq!(ledger.observe(49_499.into(), 5), Verdict::Clear);
        assert!(
            ledger.is_locked(),
            "a reading from the previous day leaves today's lock in place"
        );
        assert_eq!(
            ledger.preview_state(49_499.into()).day_open_equity,
            50_000.into(),
            "an older reading does not reopen the period"
        );
    }

    /// A firm that trails only to breakeven stops there rather than following
    /// the account up forever.
    #[test]
    fn a_locked_trail_stops_following() {
        let policy = AccountPolicy {
            trailing_drawdown: Some(TrailingDrawdown {
                amount: Decimal::from(2_000),
                basis: TrailingBasis::PeakEquity,
                lock_at_equity: Some(Decimal::from(50_000)),
                on_breach: BreachAction::Terminate,
            }),
            daily_loss_limit: None,
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        };
        let mut ledger = RiskLedger::new(policy, 50_000.into(), 0);
        assert_eq!(ledger.observe(60_000.into(), 1), Verdict::Clear);
        assert_eq!(
            ledger.preview_state(60_000.into()).trailing_threshold,
            Some(50_000.into()),
            "the trail froze at its lock level instead of reaching 58,000"
        );
    }

    #[test]
    fn an_unpoliced_account_never_breaches() {
        let mut ledger = RiskLedger::new(AccountPolicy::default(), 50_000.into(), 0);
        assert_eq!(ledger.observe(Decimal::ZERO, 1), Verdict::Clear);
        assert!(!ledger.is_locked());
    }

    #[test]
    fn a_currency_on_an_unpoliced_policy_does_not_turn_into_enforcement() {
        let ledger = RiskLedger::new(
            AccountPolicy {
                currency: Some("USD".to_owned()),
                ..AccountPolicy::default()
            },
            50_000.into(),
            0,
        );
        assert_eq!(ledger.currency(), Some("USD"));
        assert_eq!(ledger.policed_currency(), None);
    }

    /// A static overall floor does not follow a peak. Up 3,000 and back to
    /// open still has the full 5,000 of room; the trail would have spent 3,000
    /// of a same-sized budget on that same path.
    #[test]
    fn an_overall_drawdown_does_not_ratchet() {
        let policy = AccountPolicy {
            overall_drawdown: Some(mogwai_protocol::risk::OverallDrawdown {
                amount: Decimal::from(5_000),
                on_breach: BreachAction::Terminate,
            }),
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        };
        let mut ledger = RiskLedger::new(policy, 50_000.into(), 0);
        assert_eq!(ledger.observe(53_000.into(), 1), Verdict::Clear);
        let state = ledger.preview_state(50_000.into());
        assert_eq!(state.overall_threshold, Some(45_000.into()));
        assert_eq!(
            state.overall_remaining,
            Some(5_000.into()),
            "a peak that was given back spent nothing of a static floor"
        );
        let Verdict::Breached(breach) = ledger.observe(44_999.into(), 2) else {
            panic!("crossing the opening-less-amount floor breaches");
        };
        assert_eq!(breach.rule, BreachedRule::OverallDrawdown);
        assert_eq!(breach.action, BreachAction::Terminate);
    }

    #[test]
    fn a_lock_rule_cannot_mask_a_simultaneous_terminating_breach() {
        let policy = AccountPolicy {
            trailing_drawdown: Some(TrailingDrawdown {
                amount: Decimal::from(1_000),
                basis: TrailingBasis::PeakEquity,
                lock_at_equity: None,
                on_breach: BreachAction::LockUntilReset,
            }),
            overall_drawdown: Some(OverallDrawdown {
                amount: Decimal::from(2_000),
                on_breach: BreachAction::Terminate,
            }),
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        };
        let mut ledger = RiskLedger::new(policy, Decimal::from(50_000), 0);
        let Verdict::Breached(breach) = ledger.observe(Decimal::from(47_000), 1) else {
            panic!("the reading crosses both floors");
        };
        assert_eq!(breach.rule, BreachedRule::OverallDrawdown);
        assert_eq!(breach.action, BreachAction::Terminate);
        assert_eq!(
            ledger.preview_state(Decimal::from(47_000)).breached,
            Some(breach)
        );
    }

    #[test]
    fn a_lock_breach_is_acted_on_once_until_reset() {
        let policy = AccountPolicy {
            daily_loss_limit: Some(DailyLossLimit {
                amount: Decimal::from(500),
                on_breach: BreachAction::LockUntilReset,
            }),
            reset_minute_utc: 0,
            currency: Some("USD".to_owned()),
            ..AccountPolicy::default()
        };
        let mut ledger = RiskLedger::new(policy, Decimal::from(50_000), 0);
        assert!(matches!(
            ledger.observe(Decimal::from(49_000), 1),
            Verdict::Breached(_)
        ));
        assert_eq!(
            ledger.observe(Decimal::from(49_000), 2),
            Verdict::Clear,
            "an already-flattened lock must not fire on every sweep"
        );
    }
}
