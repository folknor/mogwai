# What nautilus can and cannot represent

The constraints the consumer framework places on this venue, and the rules the
venue must therefore enforce on itself. Every claim here is about nautilus, not
about mogwai, and each one is load-bearing because nothing in nautilus will
catch us being wrong about the thing it describes.

Read the source from `research/nautilus_trader`; build against the crates.io
release pinned in `mogwai-adapter/Cargo.toml`. The two are kept
in sync, so what is read here is what compiles.

Provenance, because it bears on how far each claim can be trusted. The spine of
this document came out of three read-only investigations of nautilus on
2026-08-14, made against HEAD `409214a` rather than against the pin. Since then
the whole document has been re-swept at every pin bump. Each separately
checkable claim carries a `nautilus@` marker naming the release it was last
verified against and the symbol that settles it, under the convention in
`reference/nautilus-bump.md`; a version written as plain prose ("since 0.65",
"through 0.67") records history and is not re-checked. The paragraphs below
record what each sweep found.

That first sweep was worth its cost, which is the argument for repeating it
after any pin bump: four claims had moved or were wrong. The equity double count
was read as gated on the account being a margin account (itself wrong, as the
0.65 sweep found); the inbound
channel had more variants than the three claimed; `Equity` hardcodes its
multiplier as well as its size fields; and rule 8's stated justification could
not be found in the tree at all.

The 0.63 sweep bears that out again. Every behavioural claim survived unchanged.
What moved was structural, and it was the one section previously carried without
re-reading: the per-type mandatory fields. That section used to be excused as a
restatement of constructor signatures which the compiler settles the moment
anything is built on them. The excuse is false and this sweep is how we found
out. The compiler settles only the fields a caller actually passes, so a field
wrongly described as mandatory is never contradicted by anyone who omits it -
and `convert` has always omitted the two the section got wrong. Read that
section as a behavioural claim owing verification like any other.

0.63 also moved construction itself. `new_checked` is now private on the
instrument types and construction goes through a `bon` builder, so "mandatory"
means a builder parameter that is not `Option` rather than a positional argument
that is not `None`. The correctness checks still run on `build`, so every
construction-time check below is unaffected.

The 0.65 sweep is the strongest case yet for the habit, and for reading the
mogwai side of each claim as well as the nautilus side. Three claims moved with
the release: commission lost its instrument fee schedule, binary-option expiry
became the one live case that acts, and the risk engine began refusing what it
cannot establish, which reaches mogwai through the cash account. But more than
twice that many had been wrong since before 0.64 and survived two sweeps: the
cash-account equity valuation, the liquidation provenance convention, the
inferred-fill consequence in rule 8, the validation nautilus applies to a
venue state, the spot pair's lot size default, and the public constructors.
And the audit of what mogwai itself does turned up the settlement breach of
rule 1 and the adapter's dropped venue-initiated fills, both of which this
document had stated the other way.

The 0.66 sweep moved only what reaches mogwai through the risk engine and the
reconciliation path; every other behavioural claim survived. The risk engine
now holds the free balance of an approved order until its account reflects it
(rule 5), and a reduce-only venue-initiated fill that would open a position is
refused. Four statements
had been wrong before the release and are corrected: account balances are
upserted per currency rather than replaced wholesale, the first state of an
account is exempt from the cash-account negative-balance refusal, the
reconciliation flag also rides fills built from venue fill reports and not only
synthesized ones, and the trailing-stop denial depends on the order's trigger
type.

The 0.67 release moved no behavioural claim about money, margin or the account
model; what it changed there is precision and checking, which reaches mogwai
through rule 7 only. One claim was wrong independently of the release and is
corrected below: the accounts manager does run on live, at startup, on a
margin account (see the money section; 0.68 stopped it). It moved three things at the edges. The risk engine
denies a whole order list when one member fails its checks, and re-checks an
emulated order when the emulator releases it (rule 5). The data side of the
inbound channel gained a correlated request failure, which the adapter now uses
for every history request it cannot serve (see the inbound channel below). And
`PositionStatusReport` gained an optional venue liquidation price, which the
adapter leaves unset because the venue's position state carries none.

The 0.68 release added fill `info` metadata to `OrderFilled` and carried a
trailing order's `activation_price` through reconstruction. The adapter leaves
fill `info` empty: every field of the wire fill already lands in a typed slot,
nothing in nautilus's execution, portfolio or position code reads the bag, and
`FillReport` has none, so a reconciled fill could not keep it anyway. It
already sets `activation_price` on every order status report for a trailing
order, dormant or armed, which is what lets nautilus rebuild an external
trailing order from a report. No live order event has an activation field to
fill. Nautilus 0.68 also activates a trailing order stating neither trigger nor
activation at the first update; the venue does not serve that shape and refuses
it by name at submit (see `docs/oms-types.md`), even though the risk engine
admits it.

0.68 also moved order average and slippage prices to `Decimal` and made
`OrderStatusReport::with_avg_px` infallible. The adapter never sets an order
report's average price (a partially filled order is paired from its own fills)
and never reads slippage, so neither change reaches it. What it took from the
same release is the integer path in: every wire price, quantity and money
amount becomes a nautilus value through `Price::from_decimal_dp`,
`Quantity::from_decimal_dp` and `Money::from_decimal`, never through `f64`, so
a fill price keeps every digit the fixed-point type holds before nautilus
averages it. Excess fractional digits round half to even.

The 0.69 sweep restamped the reconciliation rules (9 to 12), the inbound
channel and the cash-account validator, and added the complete-snapshot flag
to the money section.

The 0.70 release moved no claim here. `FillReport` gained `is_settlement`,
which routes a report to a whole-position settlement rather than a fill, but
only for a `HYPERLIQUID` venue and a sell priced in `[0, 1]`; the adapter
builds every report through `FillReport::new`, which sets it false (see the
inbound channel). A new `EXTERNAL` netting position id is now scoped to the
account as well as the instrument, which changes where an unclaimed external
fill lands only in name. Actor and strategy callbacks now run after an event
is published, so a host handler reads a cache that can already hold later
events. That binds a host's strategies, not the adapter, which is an
execution and data client rather than an actor. The reconciliation
refinements leave rules 9 to 12 standing. Two statements had been wrong
before the release and are corrected: rule 9 missed that a continuous check
does reverse fills on a report stating `Voided`, which has held since the
fill-void lifecycle landed in 0.62; and rule 5 named the risk engine's local
modify denial `OrderModifyRejected`, which it stopped being at 0.68. A fatal
callback error now also stops strategies without a market exit, and a
callback failure latched during startup aborts it (rule 11).

## The venue is the sole authority for money

One boolean is the whole boundary of trust (nautilus@0.70, the
`!calculate_account_state && !is_wallet` early return in the portfolio's
order handler). `AccountBase` carries
`calculate_account_state`, set false whenever an account is materialized from a
venue-reported `AccountState`, which is the live path always; the backtest sets
it true. The portfolio's order handler early-returns on
`!calculate_account_state && !is_wallet`, so `AccountsManager` - the entire
balance, margin and PnL-to-balance arithmetic layer - never runs on live order
events. The wallet half of that condition is an exception worth knowing: a
wallet account takes the recompute path even on a venue-reported state.

Startup no longer touches the venue's money. After reconciling each client's mass
status, `LiveNode` calls `Portfolio::initialize_orders` and
`initialize_positions`. Through 0.67 those ran the manager on a
venue-reported margin account whatever `calculate_account_state` said,
recomputing margin at the instrument's published rates - zero, since
`convert` publishes none (rule 5) - so the venue's margin rows were cleared
and `locked` rewritten, and the adapter repaired it with a fresh snapshot
from `generate_mass_status`. Since 0.68 both initializers skip a cash or
margin account with `calculate_account_state` false, and the repair is
gone (nautilus@0.70, `Portfolio::initialize_orders`). Wallet and betting
accounts still recompute at startup: a host
configuring either gets nautilus's own reservation accounting there, not the
venue's. Verified against the published crates, for a margin account with an
open order and an open position, by the reconciliation test
`startup_initializers_keep_the_venue_reported_margin`.

The split is absolute:

- The venue is authority for balances total, free and locked, for initial and
  maintenance margin, and for commission. Nautilus blind-inserts what the venue
  reports and keeps no shadow ledger. Its validation is internal consistency
  only: `locked + free == total` within each reported triple, and on a cash
  account a refusal of any negative total, because an account built from venue
  state never allows borrowing. The refusal applies to every state after the
  one that creates the account, which is taken as is. Neither check is ever
  made against the fills nautilus actually saw. A refused state is logged and
  dropped, and the account keeps its previous balances for as long as the
  venue keeps reporting states it refuses. Balance rows are upserted per
  currency by default. A state with `BALANCES_SNAPSHOT_COMPLETE_INFO_KEY`
  set to true (nautilus@0.70, added in 0.69) and a timestamp at least
  as recent as the last applied state also zeros every omitted cached
  currency. The mogwai adapter orders venue snapshots by the capture's
  `SnapshotOrder` (ledger and revision), never by timestamp, and admits only
  captures of the ledger the live socket's upgrade named. Within one ledger
  the venue never drops a currency it has reported, so an emptied one arrives
  as a zero row and no flag is needed. The first whole snapshot of a ledger
  the host holds no whole view of - a ledger replaced by
  `reset_account_on_reconnect` or collected by `account_ttl_ms` - is a
  replacement: the adapter sets the flag on it and adds an explicit zero row
  for every currency it forwarded or found in the host's cache at connect.
  The rows are what make a replacement that reports nothing non-empty, which
  is the only way a margin account routes it and clears its old margin maps
  (`MarginAccount::apply` skips a state with no balances and no margins before
  the flag is consulted). The adapter floors each forwarded `ts_event` at the
  latest one it has handed over, or found cached, so a replacement stamped on
  the venue clock behind a boat-stamped push still passes the flag's
  timestamp gate; when the floor moves a stamp, the capture's own is kept in
  `info` under `mogwai_wire_ts_event`. Delivery is part of it: `connect` pulls
  after the socket is bound and waits until nautilus has applied the pull,
  and an internal redial names the ledger it holds on the upgrade, so the
  venue sends one capture whenever the ledger boarded differs. Pinned against
  the built crates by the reconciliation test
  `a_replaced_ledger_clears_what_the_old_one_left_in_the_cache`. Ordering and
  establishment are kept apart: every forwarded capture, whole or not, bars
  any older one from following it, while a ledger counts as held only after a
  whole capture the host's account type is known to apply (a margin account
  always; a cash or betting account only with no negative total; a wallet
  only when `connect` observes it applied). A degraded replacement (a row
  dropped as unrepresentable) is forwarded as an upsert and the replacement
  stays owed until a whole one lands, as does one a cash account will refuse.
  A balance row dropped as unrepresentable leaves that currency's previous
  value standing, since balances are upserted. A margin row dropped as
  unrepresentable does not: a margin account replaces both margin maps
  wholesale on any state carrying a balance or margin row, so the dropped
  contribution is simply absent afterwards (an instrument's entry gone, or a
  currency's cross-margin bucket holding only the rows that survived). Only a
  frame left with no rows at all keeps the previous maps, because nautilus
  routes no margins for it. Keeping a dropped margin would need a verified
  per-ledger baseline of what the host holds, which the adapter does not have
  off the runner's thread. After the connect-time pull applies, `connect`
  checks that a replacement left what it was built to leave (the account type,
  no non-zero currency it did not carry, and on a margin account exactly the
  margins it carried) and fails retryably otherwise: account events a dropped
  predecessor client had already queued can apply after the cache read the
  replacement was built from.
  `generate_account_state` is refused: a host-built state carries no snapshot
  order and would outrank the venue's captures. One mogwai execution client
  writes a given account row; a second on the same cache and account id is
  refused at construction. A wallet account derives `locked` from its own
  reservations.
- Nautilus is authority for position quantity, average open price, realized and
  unrealized PnL, and notional, all computed from fills plus the instrument
  definition.

They meet in exactly two places and neither raises on disagreement:
`Portfolio::equity`, and the risk engine's pre-trade balance and margin checks.

The consequence is the reason this document exists. Commission is not one
instance of a class of gaps, it is the general rule: nautilus computes
commission client-side only in its simulated engine, so a venue reporting none
is indistinguishable from one charging none. The one live exception is a fill
that reconciliation infers rather than receives, whose commission nautilus asks
of `ExecutionClient::calculate_commission`; the trait default answers none and
the mogwai adapter does not override it. Nothing in nautilus will catch mogwai
being wrong about money, anywhere.

## The rules that follow, which nothing checks

Each is a rule the venue enforces on itself or a defect nobody sees.

1. **Report cash-only balances, never mark-to-market equity.** nautilus@0.70,
   `Portfolio::equity`: it starts from the account's reported balances total
   and adds a valuation of the open positions that nautilus computes itself, so
   a venue reporting an already-marked equity is double counted, and nothing
   detects it. Get this wrong and every forward test's equity curve is off by
   the marked amount a second time, with a plausible-looking chart and no error
   anywhere. This is the highest-consequence rule here.

   What nautilus adds depends on the account type. A margin account adds each
   open position's unrealized PnL; only an account nautilus calculates itself,
   which the live path never has, values premium-based classes by their mark
   instead. A cash account adds each open position's full signed mark value -
   its notional - except a position whose base currency is already a reported
   balance on an account with no base currency, which is the crypto spot
   shape; a wallet account follows the cash rule. So on a margin account the
   venue must report cash net of unrealized PnL, and on a cash account cash net of what it paid
   for positions, without also listing held instruments as money. The account
   type is the host's configuration, not ours, and the same venue balances are
   read under whichever type the host chose, so a venue that is right under one
   type can still be read wrongly under the other. An earlier version of this
   rule held that a cash account's equity was its balances total alone; that
   was false at every pin it was stated against.

   Audited against the engine on 2026-10-05, and breached in one place.
   `Account::snapshot` reports each currency's total straight from the cash
   balance ledger, and positions ride their own field. The ledger moves on
   fills - realized PnL and commission for futures, the full notional for an
   equity, both legs for spot - and on perpetual funding and forex swap, which
   are real cash transfers and honour the rule. It also moves on daily futures
   settlement: `Engine::settle_read` credits the variation to the balance and
   resets the venue position's average price to the settlement price, emitting
   only an `AccountState`. Real exchanges settle variation into cash the same
   way. Nautilus has no live settlement carrier for dated futures (see the
   inbound channel below). It keeps computing unrealized PnL from the original
   fill price on a margin account, so every settlement
   since the last fill is counted twice until the position closes. The
   owner's ruling on which side yields is owed.

   Two pairings of instrument class and account type also misstate equity,
   both through the host's choice rather than any venue error. Futures on a
   cash account - the adapter's default `account_type` - are valued at their
   full notional on top of a balance that never paid it, a gross
   overstatement. An equity on a margin account is valued at its cash after
   purchase plus only its unrealized PnL, understating by the whole cost
   basis.
2. **Build balance triples so the invariant holds by construction.** nautilus@0.70,
   `AccountBalance::from_total_and_locked`.
   `AccountBalance::new_checked` returns an error unless
   `locked + free == total` at matching currencies, and `AccountBalance::new`
   unwraps it, so a rounding residue in a synthetic balance computation is a
   panic rather than a warning. `from_total_and_locked` derives `free` in
   fixed point so the invariant cannot break, and it returns a `Result` rather
   than panicking. It clamps `locked` into `[0, total]` when `total` is
   non-negative, and passes `locked` through verbatim when `total` is negative,
   so a borrow deficit or an underwater margin account preserves venue-reported
   reserved margin and lets `free` carry the shortfall.
3. **Set `is_reported` on every `AccountState`.** nautilus@0.70, `CashAccount::apply`: the cash account
   applies its balance rows regardless, but clears its local per-instrument
   lock table only under `event.is_reported && !event.balances.is_empty()`, so
   an unreported state leaves a stale lock table. On the live path that table
   is written only by the account manager, which never runs on a
   venue-reported cash account there (startup included, since 0.67), so the harm
   stays latent unless a host turns on `calculate_account_state`.
4. **Route margin by `instrument_id`.** nautilus@0.70, `MarginAccount::apply`,
   in behaviour as well
   as in the `MarginBalance` constructor signature: the margin account sends a
   `Some` row to its per-instrument map and a `None` row to its cross-margin
   map keyed by currency, and replaces both wholesale on every state that
   carries any balance or margin row. Two `None` rows in one currency
   would therefore collapse to the last, so the adapter folds its
   unattributed rows (a symbol it holds no definition for) into one row per
   currency carrying their sum before it builds the state. Balance rows are upserted by default, with
   omitted currencies zeroed for a current state marked complete (see the
   money section).
5. **Margin is two authorities that never meet.** The venue's reported margins
   populate the account, while the risk engine independently computes its own
   requirement and checks it against the venue's free balance. If the published
   `margin_init` and `margin_maint` do not match the regime the venue actually
   enforces, orders are denied or admitted wrongly and nothing logs it.

   Nautilus's side of that check is strictly a rate on notional: a margin
   account computes the requirement as notional times `margin_init` divided by
   the account's leverage for that instrument (`MarginAccount::get_leverage`,
   defaulting to one) under the default leveraged model. That is what makes the
   rule hard rather than
   clerical, because only one of the two margin bases a mogwai user can declare
   has a faithful rate. A fraction-of-notional declaration converts exactly; a
   fixed amount of settlement currency per contract, which is an exchange
   performance bond and mogwai's default basis, does not scale with price and
   therefore has no rate that stays correct as the tape moves. Publishing a rate
   fitted at one price would drift silently, which is the failure this rule
   describes rather than a fix for it.

   Audited 2026-08-29: `convert` sets neither field, so both take nautilus's
   zero default and its pre-trade check requires no margin on any mogwai
   instrument. The venue's own enforcement is unaffected and remains the only
   gate. What to publish instead is open work. At nautilus@0.70
   (`RiskEngine`'s margin check), a zero
   requirement still passes, but a missing balance row in the margin currency
   reads as zero free rather than skipping the check, which stops being
   harmless the moment a rate is published.

   0.65 also made the risk engine refuse what it cannot establish, and that
   reaches mogwai through the cash account rather than through margin. An order
   is denied outright when no account resolves for it (nautilus@0.70,
   `RiskEngine::check_orders_risk_for_account`), which the adapter prevents by
   holding `connect()` until the account is registered. A trailing stop with
   neither a trigger price nor a limit price is denied unless the cache holds
   the data its trigger type reads: a last trade for any type but bid/ask, a
   quote for bid/ask and for last-or-bid/ask, so a bid/ask trail is denied on a
   cached trade alone and a last-price trail on a cached quote alone
   (nautilus@0.70, `AccountRisk::calculate_trailing_price`, whose `None`
   becomes `deny_no_market_price` in `AccountRisk::check_order`). A trailing
   stop-limit that states its limit price is valued at that price and needs no
   data. And a cash account reads a missing balance row as zero free
   (nautilus@0.70, `AccountRisk::balance_free`): an opening buy whose notional
   currency the venue reports no balance in is denied with
   `NotionalExceedsFreeBalance`, unless the host enabled borrowing. That covers
   the venue's unfunded mode, which reports no rows until a fill or a resting
   order's hold creates one, and any funded account lacking the instrument's
   quote currency. Modifies run the same funding check through
   `check_modify_orders_risk`, and a denial there is a local
   `OrderModifyDenied` carrying the modify's command id as its
   `causation_id`, which the venue never sees (nautilus@0.70,
   `RiskEngine::create_modify_denied`). Through 0.67 it was an
   `OrderModifyRejected`; 0.68 changed the event, and this entry named the old
   one until the 0.70 sweep. Nothing in this repository builds a risk engine,
   so no test here would notice any of it.

   0.66 added a third refusal, again host-side. The risk engine now keeps a
   reservation for every order it approves, holding the funds that order needs
   out of the free balance seen by later submissions until the order is open or
   closed in the cache (a wallet account also releases on in-flight;
   nautilus@0.70, `Reservation::is_released`). An order
   the venue has not yet acknowledged therefore costs free balance as a
   reservation until the acknowledgement lands, and an account state reporting
   the venue's own hold for it in the meantime is counted on top. Amendments
   check the account alone and skip the reservations (nautilus@0.70,
   `AccountRisk::balance_free`). For mogwai, the delayed
   acknowledgement, the dropped acknowledgement and the venue blackout all
   hold reservations, so a burst of submissions into a slow venue is denied
   host-side with `CumulativeNotionalExceedsFreeBalance` or
   `NotionalExceedsFreeBalance` where a real venue would have admitted them.
   A cash account reserves the debit of a buy that is not position-reducing,
   and on a sell reserves base-asset quantity only when the instrument has a
   base currency: an instrument with none, such as an equity or a future,
   reserves nothing on a sell (nautilus@0.70, `check_balance` routes buys
   through `check_balance_funding` to `check_cumulative_balance`, sells
   through `check_balance_inventory` to `check_asset_balance`, which returns
   early without a base currency, and `reserve_balance` records only a
   positive amount). A position-reducing buy skips the funding check and
   reserves nothing. Two further sell reservations exist: a single-currency
   cash account trading a base-currency instrument reserves a non-reducing
   sell's positive impact through `check_balance_funding`, and a
   negative-price sell is a cash disposal funded like a buy. A margin
   account reserves only a positive initial margin, and `convert` publishes no
   margin rate, so on a margin account the reservation is zero today.

   0.67 widened two refusals, both host-side. When one member of an order list
   fails its risk checks, every other member is now denied with it, where 0.66
   denied that member and left its siblings unsent (nautilus@0.70,
   `RiskEngine::handle_submit_order_list`); for mogwai that means a
   bracket is refused whole before any leg reaches the venue, which never sees
   the list. And an order the host's emulator holds is risk-checked again at
   release (nautilus@0.70, `OrderEmulator::send_risk_command` routes the
   released submit to `risk_engine_queue_execute`), so an emulated stop can be denied at the moment it would have been
   sent, by the same funding and reservation checks as above.
6. **The margin model default is leveraged**, dividing by leverage. nautilus@0.70:
   `MarginModelAny::default` is the leveraged model, and a margin account takes
   it unless a host calls `set_margin_model`. A venue expecting
   fixed-percentage margin needs the standard model, the choice is the host's
   rather than ours, and getting it wrong is silent.
7. **Commission is venue-absolute.** nautilus@0.70, `Position::apply`: a position accumulates
   `fill.commission` into its per-currency commission map directly. Since 0.67
   that sum is kept at `Money`'s native precision rather than rounded to the
   currency's, and a fill whose cumulative commission would leave `Money`'s
   bounds is refused before it changes the position. Neither reaches mogwai
   today: `convert::money` builds every commission at the currency's precision,
   so there is nothing finer to accumulate. The venue states a commission on
   every fill, and a zero reaches nautilus as a zero in the venue-named
   currency, never as an absent commission, on the live fill and on the fill
   report reconciliation rebuilds alike; a live fill carries no commission only
   when the venue's amount or currency code cannot be represented, and says so
   in a warning. Since 0.65
   instruments carry no maker or taker fee at all; the rates moved to the venue
   `fee_model`, which only the simulated matching engine reads, so the live
   path has no fee schedule to compare a reported commission against. That is
   what makes the venue's fee schedule load-bearing rather than decorative.
8. **`OrderFilled.reconciliation` is false on ordinary fills.** The field exists
   on the event and is exposed through the order-event trait, and nautilus's own
   reconciliation machinery constructs every fill it builds with it set true,
   both the fills it synthesizes and the fills it builds from venue fill
   reports. So the flag means the fill came out of reconciliation, and setting
   it on an ordinary venue fill misrepresents one as the other.

   Stated more narrowly than it was on 2026-08-14, deliberately. That version
   justified the rule by saying reconciliation-flagged fills take a different
   path through the commission-void logic. Audited 2026-08-29: no consumer in
   the execution or portfolio crates branched on the flag at all, and the
   commission-void path keys on voided quantity rather than on it. The use of
   the flag changed at 0.64 and again at 0.65. Now (nautilus@0.70,
   `inferred_reconciliation_trade_ids`), `has_active_inferred_fill` in the live crate
   now delegates to `inferred_reconciliation_trade_ids` in the execution crate,
   which counts a fill as inferred only when the flag is true and its trade id
   equals the deterministic reconciliation id recomputed from the replayed
   order. The flag is a precondition of that path rather than the whole of it,
   so a venue fill falsely flagged true is not mistaken for a synthesized one;
   an earlier version of this paragraph said it would be, which was never so.
   It is pushed onto a path built only for synthesized fills all the same. The
   rule stands because a truthful label costs nothing and a false one is
   unrecoverable downstream; the adapter sets it false on every venue fill.
9. **The adapter never voids a fill, and mass status must not imply one.**
   nautilus@0.70, `OrderFillVoided`. Nautilus can take back an applied fill with
   `OrderFillVoided`, ending a fully filled order in `OrderStatus::Voided`. The
   mogwai venue never takes a fill back - the wire has no void, bust or
   correction, and `WireOrderStatus` maps one to one onto non-void statuses -
   so the adapter neither emits the event nor maps any status to `Voided`.
   A bust divergence that would exercise the path is unbuilt work.

   The live manager also derives voids on its own. A snapshot reconciliation,
   which is what startup mass status is, reads an order report stating less
   cumulative quantity than its companion fills project as void evidence and
   reverses the excess out of the order and the position (nautilus@0.70,
   `generate_reconciliation_order_snapshot_events`). Continuous checks (the
   targeted order query, the periodic open-order check) reverse a fill only
   when the report itself states `Voided`, and otherwise log the decrease and
   ignore it (nautilus@0.70, `generate_reconciliation_order_events`); the
   adapter never reports `Voided`. That exception has existed since 0.62,
   when the fill-void lifecycle landed; earlier versions of this rule
   omitted it. So the mass status the adapter returns must be internally coherent:
   it reads fills, open orders, positions and fills again, accepts only when
   the two fill reads match, retries otherwise, and fails loudly when fills
   never stop booking. Pinned by the reconciliation test
   `mass_status_never_reports_an_order_behind_its_fills`. A wire
   `DuplicateNextFill` repeats a trade id and is deduplicated by nautilus at
   order level; it never reaches the void path.
10. **Command answers name their command only where the adapter holds it.**
   Nautilus retires a pending modify or cancel by the answer's
   `causation_id`: the order FSM removes only the named pending command
   (nautilus@0.70, `OrderCore::command_refused` and `record_pending_command`),
   and the live execution manager clears only that command's inflight
   tracking (nautilus@0.70, `ExecutionManager::clear_command_tracking`). An
   uncorrelated `OrderUpdated`, `OrderModifyRejected` or `OrderCancelRejected`
   clears every pending command of its kind on the order and the order's whole
   inflight check (nautilus@0.70, the uncorrelated arm of
   `ExecutionManager::observe_order_event`). An uncorrelated
   `OrderModifyDenied` or `OrderCancelDenied` clears nothing in either place;
   the risk engine's own denials always carry the command id. The adapter stamps
   the refused command's own id on the modify and cancel refusals it
   synthesizes for a transport failure. Venue answers - `OrderUpdated` and the
   venue's or admission lane's modify and cancel refusals - carry none, because
   the protocol's `Cancel` and `Modify` carry no command id for the venue to
   echo. So an uncorrelated modify acknowledgement or modify or cancel
   refusal clears the whole order's reconciliation tracking, and a sibling
   command still awaiting its answer loses inflight recovery if that answer is
   then lost. Guessing the id adapter-side was refused: the venue sends
   `OrderUpdated` with no command behind it, and a wrong id can strand an order
   in a pending status, which is worse than none. Exact attribution is owed and
   needs the venue to echo a command id on the direct answer.

   Duplicate live fills arrive as `OrderFilled` order events. The execution
   engine drops a repeat (nautilus@0.70, `OrderAny::is_duplicate_fill`) when the latest fill on the order
   with the same trade id and side has the same quantity and price. The
   node's recent-fill gate keys on account, instrument and trade id and
   intercepts only standalone fill reports, which the live adapter never
   sends (nautilus@0.70, `LiveNode::observe_exec_event_before_dispatch`
   skips only an `ExecutionReport::Fill` for which
   `ExecutionManager::is_fill_recently_processed` holds). The adapter's
   `OrderFilled` events do feed that gate: a direct fill is marked once the
   engine has applied it to its order (nautilus@0.70,
   `dispatch_exec_event_and_commit_fill` and
   `commit_recent_fill_if_applied`), so a later report of the same fill
   would be skipped.
   The adapter's `batch_cancel_orders` fans out to `cancel_order` child
   by child, each keeping its own command id. `cancel_all_orders` is not
   implemented: the adapter keeps the trait default, which logs it as
   unimplemented (nautilus@0.70, `ExecutionClient::cancel_all_orders`), and
   nothing reaches the
   venue, which has no cancel-all command for the adapter to send.
11. **A failed mass status fails node startup.** No test here drives a
   `LiveNode`; this is read from its source. When reconciliation is on, an
   `Err` from `generate_mass_status`, or the node's `timeout_reconciliation`
   running out around it, aborts startup, tears the components down and
   returns the error, and the trader is never started (nautilus@0.70,
   `LiveNode::perform_startup_reconciliation` and its caller's
   `abort_live_startup`). A callback failure latched during startup aborts it
   the same way: it is checked before each client's mass status request and
   once reconciliation ends (nautilus@0.70,
   `LiveNode::check_startup_callbacks`), so a host handler that fails on an
   event the adapter delivers while connecting stops the node before it
   trades. After startup, a fatal callback failure stops every strategy
   at once, cancelling any market exit in progress, so open orders and
   positions at this venue can be left standing (nautilus@0.70,
   `Trader::stop_components`).
   Earlier releases logged the failure and ran on. Only `Ok(None)` is still
   logged past, and the adapter never returns it: every read failure
   propagates, with the bracket attempt and stage named in its context. No
   read is retried inside the adapter; a lost reply is the query-timeout path
   havoc-able delivery exists to exercise. The causes are not all havoc - a
   dead socket, a failed account pull and a bracket that never goes quiet
   (rule 9) fail it the same way. What havoc can do to it is in
   `docs/havoc.md`. The periodic reconciliation passes after startup are
   unchanged: a failed collection there is a warning and the node keeps
   running.
12. **What closes an unanswered command is the host's recovery policy.**
   nautilus@0.70, by reading the live execution manager; no test here drives
   it. `submission_recovery_policy` defaults to `RetainUnresolved`
   (nautilus@0.70, `SubmissionRecoveryPolicy`'s default, new in 0.69):
   a submit unanswered past `inflight_max_retries` stays `Submitted`, is
   retained with an exhaustion diagnostic rather than rejected, and is no
   longer queried per order; a modify or cancel that times out gets a command
   refusal restoring the order's prior status. Under `ResolveLocally` the
   manager instead attempts a local rejection of the submit and cancels the
   pending order locally, both with reason `INFLIGHT_TIMEOUT`. The adapter does not choose the policy, and
   declines both hooks nautilus offers an adapter to: its exec factory
   answers `requires_order_retention_on_command_timeout` false, so the node
   builder does not refuse `ResolveLocally`, and its client answers
   `retain_unresolved_submissions` false, so that policy is not quietly
   overridden for its submissions. A host testing against this venue meets
   whichever policy it configured; under `ResolveLocally` a local
   `INFLIGHT_TIMEOUT` rejection can precede a late venue acceptance or fill,
   which nautilus's order state machine then refuses. When it
   observes a transport failure - the enqueue failing, or the lifecycle
   reporting a command undelivered - it synthesizes the answer itself: a
   rejection for a submit, a refusal naming the command for a modify or
   cancel. A frame written to the socket and then lost before the venue
   processed it is not observed, so under the default such a submit stays
   retained until venue evidence arrives. The periodic open-order check also
   asks (nautilus@0.70, `open_check_missing_retries`) `generate_order_status_report` for an order it cannot
   find, once `open_check_missing_retries` is reached. That generator returns
   `None` only when the venue's reply holds no row with the requested
   identity; a reply naming another order, two matches, a contradicting
   identifier, a wrong instrument or an unrepresentable row is an error,
   which leaves the host's coverage incomplete rather than letting a
   full-history check resolve the order as missing.

## The live inbound channel is closed

nautilus@0.70, `ExecutionEvent`: it carries `Order`, three order-event batch
variants, `Report`, `Account` and `Data(CustomData)`. The custom data branch
publishes to the bus, for example for venue account operations. The data side
carries market data and answers to the host's correlated requests. Mogwai
reports venue-initiated cash movements as `AccountState` balance rows. Nautilus
applies those rows as described in the money section.

- **Liquidation works, and is the pattern to copy.** nautilus@0.70,
  `ExecutionEngine::reconcile_fill_report`: the engine's
  venue-initiated fill path names liquidation, auto-deleveraging and settlement
  together, with Hyperliquid liquidations as the worked case. The execution engine
  materializes an external order from a fill report carrying no matching local
  order, synthesizing initialized and accepted and then applying the fill. The
  materialized order is reduce-only, owned by the instrument's external-order
  claim or else `EXTERNAL`, and dropped outright if the host filters unclaimed
  external orders. Because it is reduce-only, the engine refuses to open or
  reopen a position from its fill, so the pattern carries closes and
  reductions only; a venue-initiated fill that would build exposure is logged
  as an error and its position effect is lost. A fill that predates an open
  position which a synthetic reconciliation order opened, and which that
  position does not already hold, updates its order but not the position,
  which is how a venue replaying executions after a restart avoids doubling
  it. A venue that sends the status report and its fills together can emit
  them as one `ExecutionReport::OrderWithFills` (the emitter's
  `send_order_with_fills`), which the engine reconciles through
  `reconcile_order_with_fills`: the real fills are applied first and only the
  uncovered residual is synthesized. There is no distinct liquidation type,
  and on this path no provenance survives at all: `FillReport` has no info bag
  (nautilus@0.70), and the engine
  builds the resulting `OrderFilled` with `info` empty. A `liquidation=true`
  key on `OrderFilled.info` appears only in nautilus's own test fixtures, and
  the shipped adapters, Hyperliquid and Binance included, record a liquidation
  only in a log line. An earlier version of this entry called that key the
  existing convention; it never was. Real adapters flatten liquidation,
  auto-deleveraging and settlement into this one shape, indistinguishable
  downstream from any other external fill.

  The one exception is `FillReport::is_settlement`, added in 0.70: a report
  carrying it is not applied as a fill but settles the account's whole
  position in the instrument (nautilus@0.70,
  `ExecutionEngine::reconcile_position_settlement`). It is refused unless the
  venue is `HYPERLIQUID`, the side is a sell and the price lies in `[0, 1]`
  (nautilus@0.70, `account_settlement_from_fill`), so it is a binary-outcome
  carrier for one venue, not a dated-futures settlement path mogwai could use.
  An unclaimed external fill under netting lands on an `EXTERNAL` position
  whose id names the account as well as the instrument (nautilus@0.70,
  `external_netting_position_id`); a legacy `{instrument_id}-EXTERNAL`
  position already cached is still found.

  The mogwai adapter does not use this path yet, which is owed. It drops a fill
  for an order its own mirror does not know, with a warning, and emits no fill
  report on the live stream, so a venue liquidation or risk flatten reaches a
  nautilus host only as the `AccountState` change it causes.
- **Funding is built and unreachable.** nautilus@0.70, `FundingSettlement`:
  `FundingSettlement` appears only in the model's event definitions and in the
  backtest crate, nowhere in live, execution or common, and `ExecutionEvent`
  has no variant that could carry it. `FundingSettlement` and the funding
  position-adjustment type exist with full semantics including rollback, and
  only the backtest exchange constructs either; the portfolio and strategy
  crates consume the adjustment event, but nothing live produces one. No live
  client can construct or deliver either, and `ExecutionEvent` has no variant
  for them.
  `FundingRateUpdate` is fully live but carries a rate rather than a payment, so
  it names no account and no amount. Every shipped perp adapter therefore drops
  funding, and it reaches the portfolio only as an unattributed balance delta
  inside the next `AccountState`. It cannot use the liquidation trick, because
  funding moves cash without moving quantity and the fill shape cannot express
  that.
- **Expiry and halts have limited live effects.** nautilus@0.70,
  `settlement::settle_instrument_close`. `InstrumentClose` is carried widely through the data, serialization and
  persistence layers, and the only place that acts on it in full - cancelling
  orders, closing positions, setting market status - is the matching engine,
  which only the backtest exchange and the sandbox adapter instantiate. Since
  0.65 the live execution engine acts on one narrow case: a `ContractExpired`
  close for a cached `BinaryOption` settles every open position in it at the
  close price and stops later fills from moving those positions. The live node
  subscribes that for every execution client's venue unless the client
  declares `settles_contract_expirations`. `reconcile_option_deliveries`
  (nautilus@0.70, added in 0.69) also settles open `CryptoOption` positions for
  the reporting account from `ExecutionMassStatus::option_deliveries` through
  `settlement::settle_option_delivery`. `option_expiration` restricts this path
  to Deribit, and settlement checks the expiry timestamp and cached exposure
  against the delivery. Neither live path cancels orders or settles dated
  futures, and neither applies to mogwai. The data engine caches and publishes
  `InstrumentStatus` halts. The matching engine is the only consumer that
  acts on them.
- **Variation margin settlement is wired for futures-style options in backtest.**
  The backtest exchange enables the `MarginAccount` ledger with
  `initialize_option_variations` (nautilus@0.70, added in 0.69). `record_option_variation_fill` records the
  fill basis, `settle_option_variation` books cash and moves the clearing
  basis, and `Portfolio` values those options from the ledger. The class gate
  excludes `FuturesContract`, and the live path has no ledger initialization
  or settlement dispatch.
- **Dividends and splits have no carrier.** The model crate defines no
  dividend, split or corporate-action event.

Where an upstream carrier does not exist, the honest course is what real
venues do - funding through
`AccountState`, liquidation and expiry settlement through venue-initiated
fills, halts through `InstrumentStatus` - because it is what a real
integration experiences, and it is lossy in exactly the way that motivates the
upstream fix. The mogwai adapter does the first today: funding and every other
venue-initiated balance movement reach nautilus as `AccountState`. The other
two are owed. Venue-initiated fills are dropped at the adapter, as the
liquidation entry above records, and the adapter publishes no
`InstrumentStatus` or `InstrumentClose` at all.

## Publishing an instrument

`reference/glossary.md` owns the instrument classes. This section says only what
nautilus demands of each, and what it silently gets wrong.

`convert::instrument_any` maps our six classes onto nautilus types: `spot` to
`CurrencyPair`, `future` to `FuturesContract`, `equity` to `Equity`, `perpetual`
and `inverse` to a nautilus type chosen by their declared asset class -
`CryptoPerpetual` for cryptocurrency, `PerpetualContract` (the cross-asset
generic, which carries the asset class and the underlying) for everything
else - and `forex` to a named refusal because nautilus ships no leveraged-FX
instrument with a multiplier: its `Cfd` can represent a fiat pair but
hardcodes the multiplier to one. The refusal is deliberate and its reasoning
lives with the open work. The split follows nautilus's own taxonomy rather
than publishing one type uniformly, and the choice is load-bearing: nautilus's
risk engine accepts every inverse `CryptoPerpetual` on its full-position exit
path but a `PerpetualContract` only when linear, so moving crypto inverses
onto the generic would silently change risk-engine behavior on any venue a
host lists in the risk engine's `full_position_exit_venues`, which defaults to
empty. A non-crypto linear
perpetual publishes `base_currency: None` - its underlying is an asset
identity, not a currency, and the costing path reads the base only for an
inverse - while a non-crypto inverse states its settlement currency as the
base, which the checked constructor requires.

Mandatory fields beyond the common spine, re-derived rather than carried
(nautilus@0.70, each type's `bon` builder): a spot pair owes base and quote currency; an equity owes its currency;
a `CryptoPerpetual` owes base, quote and settlement currency and the inverse
flag; a `PerpetualContract` owes underlying, asset class, quote and settlement
currency and the inverse flag, with base optional except on an inverse; a dated
future owes asset class, underlying, activation and expiration timestamps,
currency, multiplier and lot size. 0.65 removed `maker_fee` and `taker_fee`
from every instrument type; they were optional, `convert` never set them, and
the mandatory sets did not move.

Multiplier and lot size are non-optional positive quantities on the dated type
alone. On both perpetual types and on the spot pair they are optional. Omitted,
the multiplier defaults to one everywhere and lot size defaults to one on the
perpetual types, while the spot pair keeps an absent lot size as `None`; an
earlier version of this paragraph gave the spot pair the default too. The
previous version
of this paragraph claimed they were mandatory on the perpetual types too, and
that `CryptoPerpetual` owes underlying and asset class; neither is true. Those
two fields exist on `PerpetualContract`, which is required to carry them -
and now publishes them for the non-crypto perpetual classes, taken from the
wire. Mixing the generic type's signature into the elder crypto-only one is
what produced the original error.

Four traps, each of which must be guarded rather than exposed as a knob:

- **Quanto valuation is inferred, never declared.** nautilus@0.70: `is_quanto` is a
  trait default reading true when the instrument has a base currency, its
  settlement currency differs from that base, and settlement is not equivalent
  to quote under nautilus's own currency-equivalence rule. `cost_currency`
  switches on it, so setting settlement currency casually flips a linear perp
  into quanto valuation, silently, and the valuation currency changes with it.
- **Price precision must equal the price increment's precision**, checked at
  construction. nautilus@0.70, on both `Equity` and `FuturesContract`: the two cannot
  be declared independently, and the venue's tick grid must agree exactly or
  construction errors.
- **`Equity` has no size precision, size increment or multiplier.** nautilus@0.70, `Instrument` for `Equity`:
  the trait hardcodes size precision zero, size increment one and multiplier
  one, so fractional-share equities are not expressible. The
  hardcoded multiplier is the same mechanism that makes the `forex` refusal
  necessary rather than fixable with an info bag, since nautilus computes
  notional itself at an implicit multiplier of one. `FuturesContract` has the
  same shape on its size fields: its constructor sets size precision zero and
  size increment one with no parameter for either, and defaults
  `min_quantity` to one, which is why `convert` refuses a fractional contract.
- **Activation and expiration are mandatory on dated types.** nautilus@0.70, `FuturesContract::build_checked`: both are
  bare `UnixNanos` on `FuturesContract` and on every constructor - the private
  `new_checked`, the public positional `build_checked`, and the fluent
  `builder()` that `bon` generates over it - optional only in the accessor's
  return type. A synthetic future must invent a contract lifecycle rather than a
  single symbol, which means a roll schedule. At 0.62 this said three
  constructors; 0.63 removed the panicking `new` and made `new_checked` private,
  leaving `build_checked` and its builder as the public ways in. An earlier
  version called the builder the only one.

The 0.64 sweep moved two claims and no trap: the cash-account guard below now
covers dated futures, and rule 8's audit sentence gained a consumer of the flag.
The 0.65 sweep moved no claim in this section; what it corrected here had been
wrong since before 0.64. The 0.66 sweep moved none either: every instrument
type gained only a check that a named tick scheme is registered, and `convert`
names none. Nor did the 0.67 sweep, or any since: no instrument type's
fields or checks changed.

nautilus@0.70, `OrderMatchingEngine::validate_account_instrument`:
`SimulatedExchange::add_instrument` delegates account and
instrument validation to `OrderMatchingEngine::validate_account_instrument`
in the execution crate. The validator refuses `CryptoPerpetual`,
`CryptoFuture`, `FuturesContract` and `PerpetualContract` on a cash account.
At 0.63 the match left out both dated types, so a cash account held a dated
future with no complaint. A live node against mogwai does not run this
validator.
