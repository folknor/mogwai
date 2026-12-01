# Nautilus 0.68 to 0.69 bump

Work items from the 2026-12-01 scout pass over `research/nautilus_trader`,
0.68 at `da6b57a` (Python 2.0.0rc9) to 0.69 at `09d9233` (2.0.0rc10), plus
the rc10 GitHub release notes. Everything below was found by reading; nothing
has been built against 0.69 yet. Delete each item when it lands, and delete
the file when it is empty.

## The bump

1. **Bump the pins.** The five runtime crates in `mogwai-adapter/Cargo.toml`
   plus the `nautilus-portfolio` dev-dependency (used only by the
   reconciliation tests, easy to miss) go to 0.69.0, then refresh
   `Cargo.lock`. No symbol the adapter imports or calls was renamed, moved,
   removed, re-gated or changed signature, so this should be a version
   change only. Upstream MSRV is 1.100.0, which the workspace already
   declares; upstream pins `jiff` 0.2.46, matching ours, so the jiff 1.0
   hold stays right.

2. **Run `brokkr check --gate` on the bump.** The plain check cannot see the
   socket suites, and two upstream changes land exactly there: duplicate
   fill detection moved to a per-trade-id index (`fill_record`) inside a
   split-up `OrderAny::apply`, and the recovery default changed (item 3).

## Behaviour changes to absorb

3. **`submission_recovery_policy` now defaults to `RetainUnresolved`.** In
   0.68 an order stuck in `PendingCancel` or `PendingUpdate` past
   `inflight_max_retries` was cancelled locally with `INFLIGHT_TIMEOUT`, and
   one stuck in `Submitted` was rejected locally. In 0.69 the pending ones
   are restored to their prior status and the submitted one is retained.
   On a default-configured host, a havoc run with dropped acks or a
   blackout now leaves orders open where 0.68 closed them. Work: find any
   havoc or reconciliation test, and any doc sentence, that relies on the
   local cancel or reject; decide whether `docs/havoc.md` should state
   which policy its outcomes assume. broadarrow meets this through their
   own bump and may want a line from us.

4. **Open-order checks now query missing orders.** Expect more `QueryOrder`
   traffic into the adapter's venue-query path during periodic checks.
   `open_check_missing_retries` now counts checks before a targeted query.
   Confirm the query path tolerates the volume and that no havoc test
   counts queries.

5. **`LiveNode::start` now applies account events during execution
   connect.** Under 0.68 only `run()` did, so `await_account_registered`
   would have timed out after 5 s under `start()`. Nothing to change; worth
   one sentence where the adapter documents its connect handshake, if it
   names the entry point.

6. **Venue order id reuse across a venue relaunch.** `Cache::add_order` now
   refuses a venue order id owned by another client order
   (`VenueOrderIdOwnershipError`); in 0.68 that check ran only in
   `add_venue_order_id` and `refresh_order`. The engine numbers venue order
   ids per process (`next_venue_order_id`, `V-1`, `V-2`, ...), so a host
   whose cache outlives a venue relaunch, or is restored from a database,
   could have a reused id refused. A durable venue that keeps running never
   reuses one. Unconfirmed: decide whether the adapter can reach this
   state, and if so whether venue order ids should carry a per-launch
   component.

## Owner decisions

7. **Whether to set `balances_snapshot_complete`.** New in 0.69: an
   `AccountState` whose `info` carries `BALANCES_SNAPSHOT_COMPLETE_INFO_KEY`
   set to true, and is not older than the last applied state, makes
   `BaseAccount::base_apply` zero every cached currency it omits. Setting
   it on a full wire snapshot would stop a currency the venue emptied from
   lingering. It must never be set on a degraded snapshot where
   `balance_row` dropped a row, or a real balance is zeroed. It also bears
   on the todo entry about a degraded snapshot resetting locks, though
   `CashAccount::apply` itself is unchanged.

8. **Whether the exec factory should answer
   `requires_order_retention_on_command_timeout` true.** New on
   `ExecutionClientFactory`, default false, consulted by the live node
   before it creates clients. Read it against the adapter's design of
   reporting undelivered commands as rejected, then rule.

## Durable docs to correct

9. **`reference/nautilus.md`, balance rows.** The money section's "upserted
   per currency, never replaced as a set" and rule 4's "balances are
   upserted" are incomplete: true by default, which is what the adapter
   gets, but a snapshot marked complete replaces the set (item 7).

10. **`reference/nautilus.md`, expiry.** "With the single exception of
    binary-option expiry" is no longer true. `reconcile_option_deliveries`
    settles open `CryptoOption` positions from
    `ExecutionMassStatus::option_deliveries` through
    `settlement::settle_option_delivery`, hard-gated to venue `DERIBIT` by
    `option_expiration`. Effect on mogwai is still nil.

11. **`reference/nautilus.md`, variation margin.** "No carrier at all, live
    or backtest" is wrong. `MarginAccount` gained an option variation
    ledger (`record_option_variation_fill`, `settle_option_variation`)
    which books variation as cash and moves the clearing basis, and
    `Portfolio` values futures-style options from it. It covers
    futures-style options only, never `FuturesContract`, and is switched
    on only by `initialize_option_variations` in the backtest exchange.

12. **`reference/nautilus.md`, the backtest guard paragraph.**
    `SimulatedExchange::add_instrument` now delegates to
    `OrderMatchingEngine::validate_account_instrument` in the execution
    crate. Same refused set, so only the location moves.

13. **Version wording in adapter comments.** Every claim naming 0.68 still
    holds at 0.69. Sweep "under nautilus 0.68" phrasings into "since 0.68"
    where they describe something still true, so the next bump does not
    owe the same sweep.

## `notes/nautilus.md` status lines

14. **Expiry entry:** add the Deribit option-delivery path beside the
    binary-option one; dated futures are still untouched and no order is
    cancelled.

15. **Variation margin entry:** upstream now has the mechanism for
    futures-style options in the backtest. The PR narrows to widening the
    class gate to `FuturesContract` and giving the live path a way to
    initialize the ledger and deliver `InstrumentCloseType::Settlement`
    closes. `Settlement` alone is just an enum value and carries nothing.

16. **Registration signal entry:** still open. `Cache::add_account` is
    unchanged. Record that `PortfolioSnapshot.is_registration` is not a
    substitute: it is a bus publish from `Portfolio::update_account`, only
    when the host enables an equity curve, not a hook at cache insertion.

17. **Feed gap and funding entries:** still open; restamp the status lines
    against 0.69. The new `ExecutionEvent::Data(CustomData)` (venue account
    operations) carries neither a stream hole nor a position-attributed
    funding amount. `DataEvent`, `SystemEvent`, `PositionAdjustmentType`
    and the `FundingSettlement` consumers are unchanged.

18. **Corporate actions, `Equity` size fields, `TradesResponse` feed
    identity:** unchanged at 0.69 (`equity.rs` and `futures_contract.rs`
    have no diff); restamp only.

## Verified unchanged, no work

Recorded so the next reader does not re-derive them. The risk engine (one
blank line of diff), `CashAccount::apply` and its lock clearing,
reservations for unaccepted orders, the margin check reading a missing row
as zero, causation-id retirement, `calculate_commission`, a failed mass
status aborting startup, `MarketToLimitOrder`, `OrderRejected`,
`OrderFillVoided`, `CancelRejected`, `ModifyRejected`, `get_time_bar_bounds`,
`LiveTimer`, `replace_existing_timer`, the `DataClient` trait, and the
`docs/` pages' nautilus claims. Rules 1 to 3 and 5 to 11 of
`reference/nautilus.md` hold as written apart from items 9 to 12.

Breaking upstream changes that miss the adapter but reach hosts such as
broadarrow: one `LiveNode` per process, `LiveNodeBuilder` timeout setters
renamed to end in `_secs`, `timeout_shutdown` and
`with_delay_shutdown_secs` removed, `CacheConfig.tick_capacity` renamed to
`data_capacity`, and `Position` and `PortfolioSnapshot` struct literals
needing new fields.
