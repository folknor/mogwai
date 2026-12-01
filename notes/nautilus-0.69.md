# Nautilus 0.68 to 0.69 bump

Work items from the 2026-12-01 scout pass over `research/nautilus_trader`,
0.68 at `da6b57a` (Python 2.0.0rc9) to 0.69 at `09d9233` (2.0.0rc10), plus
the rc10 GitHub release notes. The pins are at 0.69 and the gate is green on
them; items keep their original numbers. Delete each item when it lands, and
delete the file when it is empty.

## Behaviour changes to absorb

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

## Verified unchanged, no work

Recorded so the next reader does not re-derive them. The risk engine (one
blank line of diff), `CashAccount::apply` and its lock clearing,
reservations for unaccepted orders, the margin check reading a missing row
as zero, causation-id retirement, `calculate_commission`, a failed mass
status aborting startup, `MarketToLimitOrder`, `OrderRejected`,
`OrderFillVoided`, `CancelRejected`, `ModifyRejected`, `get_time_bar_bounds`,
`LiveTimer`, `replace_existing_timer`, the `DataClient` trait, and the
`docs/` pages' nautilus claims. Rules 1 to 3 and 5 to 11 of
`reference/nautilus.md` hold at this pin.

Breaking upstream changes that miss the adapter but reach hosts such as
broadarrow: one `LiveNode` per process, `LiveNodeBuilder` timeout setters
renamed to end in `_secs`, `timeout_shutdown` and
`with_delay_shutdown_secs` removed, `CacheConfig.tick_capacity` renamed to
`data_capacity`, and `Position` and `PortfolioSnapshot` struct literals
needing new fields.
