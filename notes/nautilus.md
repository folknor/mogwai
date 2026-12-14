# Wanted upstream nautilus_trader PRs

Moved out of `notes/todo.md` on 2026-09-15: nautilus moves far more slowly than
the backlog does, so these are re-read at a pin bump rather than daily. Nothing
here can be fixed from this tree. Revisit the whole file on every nautilus bump.

Read the source from `research/nautilus_trader`; build against the pinned
crates.io release. Each of these names what the other side would have to ship,
which is what makes it a writable patch rather than a grievance.

Every entry is checked against the pinned source rather than against memory, at
each bump, and a closed entry is deleted rather than struck: this file holds
current gaps only. That is worth doing for a reason this file should keep in
view: the checkout used to sit on `develop`, which is neither what we link nor
what this file claims to describe, and a maintainer may reshape or reject what
we file, so an entry can go stale without anyone touching this repository.

One lesson from the entries that have closed. An entry here names a problem,
not a solution, and it closes when the problem goes away by any route. The
execution event sender entry offered two acceptable patches; one landed and
asking upstream showed the other was never needed, so reading a PR title as
closing an entry outright, and assuming the second patch was therefore owed,
were both wrong. Ask upstream before concluding either way.

Status lines below say "still open" with a `nautilus@` marker naming the
version verified against and the symbols that were read, per
`reference/nautilus-bump.md`, so they stay true until the symbol changes rather than until the
next bump.

- **No channel for a declared feed gap.** `VenueMessage::FeedLagged` carries
  `skipped` and `sim_now_ns` and the adapter has nowhere to put it. No
  `DataEvent` variant means "the stream you are aggregating has a hole", the
  client is handed to the host boxed as `dyn DataClient` so an adapter-owned
  counter or health accessor is unreachable, and `is_connected` is true
  throughout because the socket never broke. So bar aggregation over the
  missing span is silently wrong and the polling cursor resumes past it, and a
  strategy cannot distinguish a quiet market from a dropped one. Fabricating a
  report from the local mirror is not the escape: the mirror is built from the
  frames the venue just said it dropped. The execution socket cannot self-heal
  either: the frame translator that sees `FeedLagged` runs as `handler(msg).await`
  inside the reader's own frame loop, so a venue-truth query issued there
  deadlocks by construction, and the client is `!Send` so spawning it off is
  unavailable. The PR: a data-side degradation signal and a client-initiated
  reconciliation request. Until then, a host driving mogwai should treat an
  error from `mogwai-adapter` mentioning a feed gap or a refused frame as a
  reconcile-and-distrust-the-window signal.

  Still open (nautilus@0.70, `DataEvent`, `SystemEvent`): `DataEvent` carries `Data`, `Response`, `RequestFailed`,
  `ResponseEnvelope` and two `defi`-gated variants, and none of them means a
  hole in the stream - the three correlated ones answer a request the host
  made, and a live stream gap answers none. The enumeration in
  `client/data.rs`'s gap comment matches the pinned source.
  `SystemEvent::SocketState` and `SystemCommand::ReconnectSocket` are still the
  only system variants, and neither helps: both are about the socket itself,
  and this gap happens while the socket never breaks. Upstream's stale-feed and
  reconnect work is per adapter and internal to each, not a host-visible
  signal. The new `ExecutionEvent::Data(CustomData)` carries venue account
  operations, with no defined stream-gap signal.

- **No registration signal at the account cache insertion boundary.**
  `await_account_registered` polls every 10 ms until nautilus's runner has
  consumed the forwarded account event and inserted the row, with a 5 s wall
  bound. The pinned cache exposes no registration notification, and notifying
  when the adapter forwards the event would be too early, because forwarding only
  queues it. The PR: a signal at the cache insertion boundary. No adapter-side
  latch can substitute.

  Still open (nautilus@0.70, `Cache::add_account`). `Cache::add_account` writes the database, inserts into
  `accounts` and indexes `venue_account`, then returns without notifying
  waiters. `Portfolio::update_account` can publish a bus snapshot with
  `PortfolioSnapshot.is_registration` when the host enables the equity curve.
  Its timing and availability depend on portfolio processing, so it cannot
  serve as a hook at cache insertion.

  The connection half of this is already closed and should not be re-filed:
  `wait_connected` sleeps on an adapter-owned notification with a 250 ms backstop
  re-read, and that backstop is not a leftover poll - bite-checking the
  notification by deleting `notify_waiters` hung every socket test for the full
  dial timeout rather than failing on anything that named the cause, so a latch
  with one publisher and no fallback was trading five hundred cheap wakeups for a
  wedge.

Funding, expiry and corporate actions below came from the 2026-08-14
product-type plan and are ordered by leverage. The rest were filed later. They
are what separates mogwai modelling a product from mogwai faking it the way
every other adapter fakes it. `reference/nautilus.md` carries the mechanism
each one names.

- **Lift `FundingSettlement` onto the live path.** The types exist, the
  semantics exist including rollback, and they are wired only into the backtest.
  Every shipped perp adapter currently launders funding through an unattributed
  balance delta. The highest-value change in this list: it is additive, its
  shape is obvious - an `ExecutionEvent` variant plus a live emitter method -
  and mogwai emitting it correctly is what makes the gap visible. Still open
  (nautilus@0.70, `ExecutionEvent`, `PositionAdjustmentType`):
  `FundingSettlement` is consumed only by the model and backtest crates (the
  message bus carries a `get_funding_settlement_topic` and nothing in the live
  or execution crates publishes to it), `ExecutionEvent` has no variant for it,
  and `PositionAdjustmentType` has only `Commission` and `Funding`. The new
  `ExecutionEvent::Data(CustomData)` has no position-attributed funding amount.

- **Make expiry act on the live path.** `InstrumentClose` carrying a
  contract-expired reason already arrives; the machinery that cancels orders and
  closes positions is matching-engine-only. Dated futures are not honestly
  forward-testable until this exists.

  Partly wired (nautilus@0.70, `settlement::settle_instrument_close`,
  `supports_position_settlement`). The live node subscribes to instrument closes unless
  the client declares `settles_contract_expirations`.
  `settlement::settle_instrument_close` acts on a `ContractExpired` close for
  a `BinaryOption`, settling its open positions at the close price.
  `reconcile_mass_status_settlements` settles open Deribit `CryptoOption`
  positions from mass-status delivery evidence (`settle_option_delivery`).
  Since 0.70, a `FillReport` with `is_settlement` set is routed by
  `handle_fill_report` to `reconcile_position_settlement`, which closes
  positions with a `PositionReplayEvent::Settled`; but
  `account_settlement_from_fill` requires a sell priced in zero to one, and
  `supports_position_settlement` admits only the `HYPERLIQUID` venue, so it
  is a binary-option receipt path, not a general one. Every path leaves
  orders and dated futures untouched. The upstream work still owes dated futures settlement
  and order cancellation. The mogwai adapter publishes no `InstrumentClose`.

- **Wire variation margin settlement for dated futures on the live path.**
  Filed 2026-10-05. A futures venue settles variation into cash daily and
  restates the clearing basis. Nautilus receives the cash half as an
  `AccountState`. Without the basis reset, margin-account equity counts
  each settlement twice, in the balance and in unrealized PnL from the fill
  price. The mogwai-side choice remains in `notes/todo.md`.

  Narrowed at 0.69, and still open (nautilus@0.70,
  `validate_option_variation_instrument`). The backtest exchange enables the
  `MarginAccount` variation ledger (`initialize_option_variations`,
  `settle_option_variation`) only for an instrument whose `premium_style` is
  `OptionPremiumStyle::FuturesStyle`, gated in
  `validate_option_variation_instrument`, and nothing in the live crates
  initializes it. The upstream work is to
  extend its class gate to `FuturesContract` and give the live path a way to
  initialize the ledger and route closes carrying
  `InstrumentCloseType::Settlement` into it. The enum value needs a live
  dispatch path to move the basis or book cash.

- **Corporate actions.** Genuinely new - no dividend or split type exists
  anywhere. Splits are the hard half, because they rewrite an open position's
  quantity and average price retroactively. Only needed when equities become
  real. Still open (nautilus@0.70, `nautilus_model::enums`): no dividend, split or corporate-action type exists under
  the model, execution or portfolio crates.

- **`Equity` cannot express a fractional share.** Filed 2026-09-02. The
  `Instrument` impl in `model/src/instruments/equity.rs` hardcodes
  `size_precision` to 0, `size_increment` to 1 and `multiplier` to 1 as trait
  method bodies rather than struct fields, so there is no declaration a venue
  can make that admits a fractional quantity. Unlike the `forex` case this has
  no named refusal on our side: `convert::instrument_any` publishes the equity,
  and a venue serving fractional lots would have its sizes silently rounded to
  whole shares by nautilus's own quantity handling rather than rejected.

  The PR: carry size precision, size increment and multiplier as fields on
  `Equity` the way `CurrencyPair` does, defaulting to today's 0, 1 and 1 so every
  existing declaration keeps its behaviour. An info-bag workaround does not close
  it, for the same reason it does not close `forex` - nautilus computes notional
  and normalizes quantity itself, so a preserved precision in `Params` would sit
  beside a wrong number rather than correct it.

  Still open (nautilus@0.70, `Equity::size_precision`): the three methods are trait bodies on `Equity`.
  `FuturesContract` has `size_increment`, `size_precision` and `multiplier`
  fields, but its constructor fixes size precision 0 and size increment 1 with
  no parameter and takes only the multiplier - which `convert` already guards
  with a named refusal, so a PR carrying the fields on one type would want
  them on both.

  Not urgent, and honestly stated as such: no shipped preset is a fractional-lot
  equity, NVDA is whole-share, and this only bites when equities become real. It
  is filed because the constraint is verified and the fix is small and additive,
  which makes it writable now rather than rediscovered later.

- **Tape sparsity has no attribution channel.** An empty historical window is
  correct behaviour here - the fitted ACD arrival process is persistent and
  heavy-tailed, so a short window can legitimately hold zero trades and `/trades`
  correctly answers `200 []` - but it still costs the consumer a fatal halt, and
  one of the two fixes is blocked on the same gap as `FeedLagged`: an empty
  historical response carries no feed identity, so it cannot be attributed.
  Narrowed at 0.67: a window the adapter failed to retrieve is now a
  `DataRequestFailed` with a reason, so a failure no longer reads as sparsity.
  Still open for the genuinely empty success (nautilus@0.70,
  `TradesResponse`): `TradesResponse` carries
  correlation id, client id, its instrument ids, the window and `params`, and
  nothing naming the feed or why the window is empty.
