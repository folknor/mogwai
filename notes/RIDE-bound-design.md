# Ride-bounded evidence: settled rulings and the link plan

The todo entry "Sweep evidence and the return from a freeze are not bounded by
the ride that earned them" was ruled a chain. This is its plan. Spar session
01a2314e-55ae-7a52-89ac-fa08b1c4ad7a (codex, read-only).

## Landed in the first link

- Hull identity in the sweep (old part c). The scheduler keeps an entry only
  while its held `Arc` is the hull placed now; the apply step checks
  `Boat::is_wound_down` after its `awake_seats` snapshot. No hull generation
  in the registry ride: the liveness check proves the same thing.
- Connection authority over engine writes (old part e). The command path,
  `Run::resume` and the handoff capture ask `Account::holds_connection` under
  the engine guard and write nothing when the record is gone. A refused
  command is silent and stops the dispatcher. Join-at-teardown was rejected:
  a displacing commit removes the record without the teardown ever running.

## The invariant the remaining links serve

Each ledger mutation is authorized by the ride interval that earned its
inputs. Hull liveness proves which placement a snapshot named; departure,
return and revocation decide when authorization begins and ends.

## Rejected shapes (do not re-propose without new evidence)

- Per-ride floor stamped at boarding, instants filtered above it: closes the
  pre-return leak for instants only; extremes, marks and old trigger results
  prepared before a return still reach policy.
- Per-(ledger, river) scalar frontier with late booking of owed instants:
  `Engine::apply_funding` charges the position held at apply time, so an
  instant booked after the consumer traded charges the wrong position. A
  replacement hull revisits the same simulated instants, so a scalar frontier
  keyed by ledger and river cannot tell which ride earned them.
- Settle-through at departure as sketched: same wrong-position problem one
  step earlier (a buy between instant and pass already shows it within one
  ordinary pass, because scans apply before funding); a failed price read at
  departure needs a debt that survives departure, and holding the engine for
  a retry keeps a gone ledger attended.
- Retire off the whole `awake_seats` set at discharge: committed handoffs are
  in the set, so a leg that commits and abandons preserves a book nobody
  reads, and a leg committing just after discharge finds itself flattened.

## Open questions, in link order

1. Financial ordering. Funding, settlement and session close must be applied
   against the position at their instant: either due events are processed
   before any position-changing action on that clock, or the engine
   reconstructs position and applies transitions in timestamp order. This is
   the prerequisite for any late or early booking, and already a one-pass
   defect today.
2. Attendance transitions per river. The end of attendance on a river is the
   transition, not the freeze: the first leg leaving a shared hull ends
   nothing, a leg on another river leaving ends that river while the ledger
   stays awake, and eviction can swap a river's clock without a freeze. Decide
   whether revisiting a scheduled instant on a new ride earns a new charge.
3. Evidence beyond instants. Paced extremes are a shared aggregate, so an
   instant filter cannot drop a spike inside a frozen gap; a pass prepared
   before a return carries trigger results and marks. The return must cut
   these off (no extremes for a ledger whose interval starts inside the span,
   or per-ledger extremes).
4. The discharge cut for a return. An explicit transition, serialized with
   sweeps, commands and ride changes, that decides the returning set of rides,
   captures each ride's clock witness (not a later yard lookup by key) and
   precedes ordinary mutations. Retirement and per-river re-basing hang off
   that cut, replacing the per-connection resume.
5. Revocation strength. Today a write is ordered by a record present under the
   engine guard. If link 4 needs ride transitions themselves serialized with
   the engine, revocation takes the engine guard too, and the sweep and
   command checks become one rule.

## Financial ordering ruling (spar 01a23157-53c7-7620-a9fc-d74eb4171244)

Sequencing, not replay. Replay is rejected except as speculative work inside a
batch nothing has published: settlement resets basis and can liquidate, a close
expires and reaps, and replaying either changes fills and cancels already on the
wire. Historical-quantity funding alone fixes funding only. An in-pass sort
alone leaves commands overtaking. A barrier sequencer with commands waiting for
the sweep was also rejected: an earlier command can commit after the barrier
with an older timestamp, the walk creates orders (activation then trigger) the
batch never tested, and waiting supplies no progress.

The mechanism, agreed:

- One sequencer per ledger owns mutation and publication order: the engine
  guard holder running advance(ride, cut). Blocking work only produces
  evidence; nothing awaits lane capacity under the guard; authority
  (connection, ride) is revalidated at each commit boundary.
- advance enumerates obligations from the ledger's own per-ride cursor, never
  the shared boat `last_swept_ns`: funding, rollover, settlement, session
  closes as open-to-shut transitions, good-till-date deadlines and the ride's
  own cash maturities. It walks and applies hits in tape order to a fixpoint
  through the cut (an activation or trigger re-walks its product from the hit
  before anything later commits), with resumable proven-prefix progress that
  can resume inside a timestamp.
- A coincident group at one instant commits atomically with the cursor in this
  order: hits at the instant, variation margin and basis reset, funding or
  rollover, expiry and cash maturity, then engine maintenance, then account
  policy. Settlement accounting is therefore split from the liquidation now
  embedded in `settle_read` and in marking.
- A failed or short read leaves the cursor at the proven prefix and records a
  blocked state; an economically valid no-op (no standing mark) is distinct
  from a failure, and an empty event vector certifies nothing.
- A command pins its logical slot (ts) once under the sequencer, advances its
  own ride to that slot first (catch-up commits even when the command is then
  refused), is priced and validated for that exact slot, is sized for
  admission against the post-catch-up book, and is refused retryable at the
  slot when the ride is blocked. Queries are always served. Cancel and modify
  resolve the target ride under the guard; cross-ride commands are refused
  until routing lands.
- Publication: state commit and the ledger-ordered enqueue happen together;
  admission failure is a delivery gap. Resume and handoff snapshots join the
  same rule.
- Cross-ride: cash, margin and policy read committed ledger state, an
  asynchronous account model whose verdicts depend on commit order, stated as
  such. Daily policy resets need one policy clock, and the flatten lock is
  separate from resettable risk state. A breach records the whole vector of
  ride cutoffs (each ride's own clock at the breach) and debts before draining
  any ride, advances each to its cutoff and flattens there; a second breach
  during discharge merges; discharge is checked against the postcondition
  (no residual orders or exposure); completion waits on discharge or a
  terminal fault; a ride that cannot advance keeps its debt and the lock holds.
- Trailing ratchets are cut-only until the evidence link feeds them into the
  ordered walk.
- Same-ride hit versus command without an obligation between them: a command
  may overtake an earlier unapplied hit as venue latency; the wire stamp is the
  mutation's effective time.

## Landed in the financial ordering link (uncommitted at handoff)

The closed write set for scheduled venue writes, which the sequencer's cursor
needs from day one or a fast ride certifies a false prefix for a slow one:

- `Engine::expire_orders` takes the swept ride's symbol and the enumerated
  closes: good-till-date expiry only for that symbol on that ride's clock, and
  Day expiry only at a close after the order's acceptance.
- `SessionCalendar::close_instants` enumerates every open-to-shut transition
  in a span (multi-week, adjacent and weekly-wrap windows close nothing); the
  sweep uses it in place of endpoint openness.

Not done here, deliberately: sale-credit maturity stays on any caller clock.
Scoping it to the selling ride strands the proceeds forever when that ride
departs and the ledger stays on another, so it waits for the departure cut,
which must preserve the remaining duration and hand the deadline to a
continuing settlement clock.

## Links that follow, in order

1. Sequencer core, single ride: per-ledger per-ride timestamp cursor,
   fixpoint walk in tape order across instants (never inside one, per the
   instant ruling), coincident group order with settlement split from
   liquidation (the split is built; the sweep still composes it), blocked
   state, command slot pinning and catch-up, ordered publication, and the
   items the instant ruling lists as owed by the core. Regression cases owed: fills on both sides of a funding
   instant, activation-then-trigger before an instant, a close followed by a
   reopen with an old Day order hit after the close, a command racing prepared
   sweep evidence, an incomplete read refusing a command retryably.
2. Cross-ride fences: cancel and modify routing or refusal, the policy clock,
   the breach cutoff vector and flatten debt, resume and handoff joining the
   ordered publication. Regression case owed: a cross-river flatten whose
   other ride owes funding before its cutoff.
3. Then the original questions 2 to 5 above (attendance, evidence, discharge
   cut, revocation), with credit maturity under the departure cut.

## Sequencer core handback: cash maturity and the departure cut

The sequencer core is still the next unbuilt link. This pass traced the
cash write set and made no production or test changes. The per-ride order
expiry and calendar close work from the financial ordering link remains
in the tree.

The ruling requires `advance(ride, cut)` to enumerate the ride's own cash
maturities and settle them before sizing command admission. The plan also
leaves cash maturity on any caller's clock until the departure cut. In
`Account::apply_fill` an unsettled sale credit stores its currency, amount
and simulated deadline, but no ride. `Engine::release_settled_cash` compares
every such deadline to its caller's cutoff. The sweep calls it with the
swept boat's time. That release immediately changes the free cash used by
admission, even if the selling ride has yet to reach the deadline.

For example, let a sale on a slow ride leave proceeds due at time 100.
A fast ride can reach 120 while the selling ride is still at 90. Keeping
the existing release in the sequencer makes the proceeds available to
the fast ride's next command. Excluding cash from advance while leaving
release on the sweep makes admission depend on whether a sweep happened
first. Adding a ride tag and releasing only on that ride, without a
departure cut, strands the proceeds when the selling ride departs while
the ledger continues elsewhere. A symbol tag alone cannot identify the
clock of the departed ride after replacement or return.

Spar needs to settle the minimum departure and clock ownership machinery
that moves into the core, or name a smaller first landing that makes no
cash-inclusive prefix or command admission guarantee. For the former,
settle where a credit takes its clock witness and which sequenced
transition takes ownership of its remaining duration when that clock
goes away. For the latter, specify the production entry points that can
switch and the guarantees they can make while cash is still released by
the sweep. The financial ordering ruling stands. The core and its five
regression cases remain owed. Add a maturity witness with a fast ride
past the slow ride's deadline, and a departure witness where the locked
credit becomes spendable once on the continuing clock.

## Cash maturity ruling (spar 01a23163-4168-73f1-b82e-e7b0921a09a1)

This settles the handback above, and supersedes "the ride's own cash
maturities" in the financial ordering ruling and the "credit maturity under
the departure cut" item in the link plan. Neither fork as framed: cash is a
ledger asset, not a ride obligation, and the cross-ride clause of the
financial ordering ruling already makes the account model asynchronous.

- An authorized ride reaching a credit's numeric deadline is sufficient to
  release it. A fast ride past a slow seller's deadline releasing the credit
  is a stated property of the asynchronous model, not a defect. No credit
  carries a ride witness and no departure hand-off is owed: nothing strands,
  because any continuing ride's clock releases it.
- Cash release is a ledger mutation outside the ride cursor's certified
  obligations, but ordered inside a walk: a credit due strictly before a hit
  releases before that hit; one due at the hit's own instant releases in the
  coincident group's expiry-and-cash phase, after the hits.
- Release never passes the proven prefix: a walk stopped short, or a blocked
  ride, releases nothing beyond what it proved.
- Command catch-up (owed by the core) releases through the proven cut before
  validation and admission, publishes a cash-only snapshot even when the
  command is then refused, and a blocked command releases nothing past its
  prefix.

Built in this link (uncommitted): `apply_scans_on_clock` applies hits in tape
order (stable on ties) and releases credits due strictly before each hit,
reporting whether cash moved; the sweep's own release runs through the minimum
reached instant of the pass's walks rather than the pass instant, and its
cash-only snapshot covers releases made inside the scan loop. Witness:
`a_scan_batch_releases_cash_only_strictly_before_each_hit`.

Residue, owed by the sequencer core: a funds-check witness (a cash-sensitive
triggered buy whose execution price exceeds its reservation, hits at 90 and 110
around a credit at 100 placed in reverse scan order, plus a hit at 100 and a
short walk); a pass whose walk returns nothing still releases through `to_ns`,
as it still applies funding and expiry through it; swept sales still stamp
their credit deadline from the pass time, not the hit time; the fixpoint hole
(an activation creating a trigger the batch never tested) can still let a
later prepared hit release cash first. The five original regression cases stay
owed with the core.

## Financial ordering handback (the input to the ruling above)

The second link stopped at the choice of sequencing boundary. It traced the
mutation paths below and made no production or test edits. Financial ordering
is still the next link. The settled rulings above still stand.

- `apply_engine_pass_on_clock` applies every scan result before settlement,
  expiry and funding. A buy hit after a funding instant can be charged at that
  instant. A Day order can take a hit after its session closed. The venue
  currently infers a close by comparing openness at the span endpoints, so a
  span that includes both a close and a reopen can miss the close entirely.
- A sweep merge alone leaves the same ordering hole at command entry.
  `process_order_cmd` samples the act time before reading the market and
  acquiring the engine guard. It can acquire that guard before a sweep that
  has already sampled an earlier cutoff. A later market command can therefore
  fill against a book whose earlier funding or settlement is still in flight.
  An amendment or cancellation can also invalidate an earlier hit before
  `apply_scans_on_clock` checks the result's revision and frontier.
- A scan may stop short of the requested cutoff. It reports where it reached,
  and the venue still prepares scheduled events through the requested cutoff.
  Any sequencer must use proven coverage before moving past an instant. It
  also needs a tie rule for hits and scheduled events at the same instant.
  `ScanResult` carries the hit time, but the engine currently stamps swept
  fills with the pass time. The choice needs to specify both mutation time and
  the timestamp published on the wire.
- The engine guard serializes a whole ledger. The evidence is per boat, and
  boat clocks can differ. `enforce_policy` calls `liquidate_all`, which cancels
  and closes across symbols using the triggering pass's time. `Run::resume`
  can retire positions on other rivers using the binding boat's time. A
  sequencer local to the triggering boat cannot establish which events were
  due on the other rivers before those writes.

The decision to argue is whether the venue should make scheduled work and
order actions share a sequencer, or reconstruct and replay ledger transitions.
A sequencer needs to say who owns the per-ride cutoff, how a cross-river
mutation obtains each affected clock's cutoff, and what happens to a command
or flatten if a due read fails or a scan stops short. The current boat
frontier is shared, advances before ledger apply and cannot serve as that
proof. If a new witness needs attendance transitions and the return cut to
exist first, decide which part of those later links must move forward.

For replay, historical quantity can price a funding debit. Settlement also
changes the position basis and can liquidate, while session close can expire
an order and reap its linked orders. Replaying those transitions may change
later fills and their outcomes, some of which have already been delivered.
A replay design needs to say how it handles published outcomes and which
state and evidence it retains. Choosing either design changes the authority
boundary for ordinary writes, so this link leaves that choice for spar.

Once that choice is made, the link still owes coverage for fills on both
sides of an instant, a close followed by a reopen in one span, and a command
racing prepared sweep evidence. The ordering contract also needs witnesses
for an incomplete read and a cross-river flatten.

## Instant ruling (spar 01a2316c-99ca-78d0-a4d4-f6d92b029877)

This settles the handback below. Neither fork as framed (a resumable
record-position walk, or a speculative group kept across slices): the
distinction between the activating print and a later print at the same instant
is one the venue does not make.

- Birth rule. Any order state born at instant T - a command's acceptance, an
  activation's armed trail, a trigger's product, a released child, a partial
  fill's new tranche - is exposed only to evidence strictly after T. Commands
  and activations already obeyed it; the sweep's trigger product resumed from
  the walk's reached instant (below the hit, so it was offered pre-birth prints
  and its own trigger print twice) and now resumes from the hit instant. The
  arrival path keeps the command slot. So the scan set inside an instant is
  fixed at its start, no fixpoint runs inside an instant, and the ride cursor
  is a timestamp, never a record position.
- Tape order inside an instant is record order. `Hit::seq` is the pull index
  in its walk; apply sorts on `(ts, seq)`, and orders hit by the same print
  keep `pending_scans` order (frontier, then acceptance, then venue sequence).
  A timestamp-only sort let the leg listed first win a one-cancels-the-other
  race its print lost.
- The walk finishes the instant it is inside. Its budget is soft within an
  instant and binding only at instant boundaries, so `reached_ns` always lands
  on a complete instant and a re-read cannot stall on a fat one.
  `INSTANT_RECORD_CAP` bounds the overshoot: an instant past it ends the walk
  with `Walk::overfull_ns`, the frontier stops short of it and no hit at it is
  reported. Re-walking meets it again, so the core must treat it as a blocked
  ride, not a short read. A generated river holds at most a quote and a print
  per instant.
- A predicate-preserving venue mutation does not invalidate a hit. The
  one-updates-the-other shrink no longer bumps revision: the sibling's hit
  applies in the same batch, sized off live leaves, cap and funds. Under a
  sequencer the dropped hit would have been re-found at T after group T
  committed. Consumer amends still bump, and stay fenced by catch-up.
- An empty result whose reach is at or below its own `from_ns` proved nothing
  for its order and is dropped; before, it moved the frontier backwards over
  pre-acceptance prints whenever a shared walk stopped below a later scan.

Rejected: switching the current sweep to stop at the first hit instant now. It
still applies settlement, marks, ratchets, expiry and funding through the pass
cutoff and advances `last_swept_ns` there, so a walk that read less would let
funding at 30 charge a position missing a hit at 20, or expire a Day order
whose hit at 20 went unread. First-hit stopping lands with the core, which
caps each walk at the next obligation and commits only the proven prefix.

Owed by the core from this ruling: stop the walk at the end of the first
instant carrying a hit (reached equals that instant, hits only there) once the
caller respects the prefix; cap each walk at the next scheduled mutation; seed
the walk with the standing quote at its restart point (today a restart has no
book until the next quote, and a child print hit there cancels with no market
data, which more restarts make more frequent); stamp swept mutations, child
releases and tranche resets with the group instant rather than the pass time;
treat `overfull_ns` and a faulted walk as blocked, discarding the unproved
instant. Owed by the evidence link: ratchet evidence filtered by each trail's
eligibility (a held child released already armed does not pass through the
activation's ratchet skip), and the phase in which a ratchet takes effect,
which under instant semantics is after T: an armed trail at 90 with prints 110
then 95 at T scans both against 90.

Replacement for the handback's same-instant witness, owed by the core: at T, a
later print hits an order already eligible with the budget falling between the
prints, the same print leaves a trail just activated at T armed, coincident
funding sees the first order's fill, and a crossing at the next distinct
instant fires the trail.

## Sequencer core partial landing and handback: progress inside an instant

The engine now exposes separate settlement accounting and maintenance phases.
`book_settlement` realizes variation margin, resets basis and records the
settlement book. `finish_settlement` runs maintenance and reports the resulting
state. The existing one-call path composes the two, so the current sweep
still has its existing ordering. The new engine witness holds the basis and
cash after accounting, the position still open, and the subsequent liquidation
against the book read at settlement. No tape generation changed.

The core still needs a decision about where to keep an incomplete coincident
group and how to resume its evidence. The financial ruling calls for both
bounded, resumable work inside a timestamp and atomic commitment of that
timestamp. The existing trigger API cannot supply that boundary:

- `mogwai_data::scan_triggers` can return a hit whose time is greater than
  `Walk::reached_ns`. It exits as soon as the original predicates all hit,
  and can also exhaust the record budget in the middle of an instant.
- `RiverSource` exposes time-based seeks, `Hit` names a timestamp and
  `PendingScan::from_ns` is exclusive. An order created by an activation at
  time T starts at T. Seeking after T skips every later record at T. Seeking
  back to T loses the distinction between the activating print and the next
  print, so it can replay evidence against a product that did not exist.
- The tape contract allows multiple records at one instant. A generated
  parent already shares an instant between its quote and first print, and
  the compact record walk also supports rivers with multiple prints at one
  instant. For example, a first print can activate a trailing buy, a later
  print at the same instant can cross its trigger, and funding can be due at
  that instant too. The completed group must charge the post-trigger position.
  If a budget boundary falls between the prints, applying the first hit to the
  live engine exposes a partial group to queries or a command. Dropping all
  progress and retrying from the timestamp with the same budget can stall.

Settle whether the core retains a pending record-position walk and complete
instant evidence before touching the live engine, or retains a private
speculative group across bounded slices and commits it only after proof.
Specify the record boundary after the activating print, restart behavior on
read failure, and when the pending group is discarded after authority changes
or another ride commits. Retaining complete evidence first needs a memory
bound and a rule for evidence generated by the walk. Retaining speculative
state needs isolation from the live ledger and from committed cross-ride cash
changes, as well as a way to preserve fill and divergence decisions. This is
a choice about what a blocked command and an always-served query can observe,
so this pass leaves it to spar.

The next production link remains the single-ride sequencer. The per-ride
cursor, command slot and catch-up, ordered enqueue, and the five integration
regressions are owed, along with the cash-sensitive timing, no-scan,
short-read and sale-stamp witnesses above. Add a same-instant witness with a
budget cut between the activating print and the product's trigger, with
funding coincident and no partial group observable. The existing expiry
and interleaved cash-release work remains in the tree.

## Sequencer core partial landing and handback: policy evidence at a group

The core remains the next unbuilt link. This pass adds
`mogwai_data::scan_first_hit_instant` for the ordered walk. Given a
source positioned after the scan frontier and a standing book at that
frontier, it reads through the first complete hit instant, keeps the
record order within it, and discards hits at a faulted or overfull
instant. A clean end with no hit proves the requested cut for trigger
purposes. It accepts the standing book as a witness from the caller so
a read failure can block before entering the walk. The current venue
sweep still uses the batch entry point. The new data tests cover stopping
at the first hit, completing ties past the budget, using the standing
book, and discarding a hit on a fault. This changes evidence reading
only. Tape generation is unchanged.

The financial ruling puts account policy after maintenance in each
committed group. The link plan leaves evidence beyond instants to a
later link. The current policy implementation consumes both extremes
from one pass and then observes the closing equity. The paced sweep
destructively takes one shared span. That span carries the timestamps
of its high and low but cannot reconstruct the high and low of a
prefix. In unpaced mode the sweep reconstructs a span, but still just
one across the whole pass. A command can reach a group before the sweep
consumes the span, and taking it from the command would consume evidence
for the boat's other ledgers.

For example, a long can cross its drawdown floor on a dip at 20, owe
funding at 30, and see a deeper dip at 40. The aggregate can contain
only the dip at 40. Filtering the aggregate to 30 still loses the dip
at 20. Judging both extremes at 30 leaks future evidence and can
flatten before that evidence was earned. Judging the aggregate at the
end evaluates the earlier dip against a book already changed by
funding or by hits. This can change which position is funded and
whether a command is allowed to open exposure.

Spar must decide whether bounded policy evidence and its valuation
move forward into the core, or whether the core may judge each group
on its standing mark and leave extreme-based policy enforcement to
the later evidence link. The latter would change which breaches
flatten the book in the interim. If the core retains a separate
cut-only extreme judgment instead, specify which position it values
and how that judgment is ordered with a command advancing the same
ride. Trailing ratchets already have a cut-only ruling. This decision
concerns account policy, including flatten and termination.

The venue restart quote reader, per-ride cursor, group application,
authority and blocked-state handling, command slot and catch-up,
ordered enqueue, and all named venue and cash regressions remain owed.

## Policy evidence ruling (spar 01a2317a-92df-7011-b444-1026e051d08e)

This settles the handback above. Bounded policy evidence moves into the
core, and not as extremes. Standing-mark-only policy (B) drops shipped
intrapass protection; a cut-only aggregate judgment (C) misorders against
funding and hits, as the handback shows.

Extremes were never sufficient. The peak-equity floor moves with the running
peak, so equity 100, 130, 110, 140 under a 15 allowance breaches at 110 while
both extremes clear; and `PriceSpan::in_time_order` puts the high first on a
shared instant whatever the record order. That is a shipped defect of the
current sweep, filed in `notes/todo.md` and stated at the code sites.

- Every print is observed. The core walk feeds every trade from the ride
  cursor, in record order, into a scratch copy of the `RiskLedger`: before the
  trigger price prefilter, whether or not any scan is pending (the empty-scan
  short circuit cannot certify policy evidence for a policed ledger), the
  restart quote seeding the book but never counted as a print. Readings are
  staged per complete instant; a faulted or overfull instant discards its
  staged readings with its hits, and lookahead past the instant is not
  consumed.
- Valuation is an exact frozen snapshot, not a fitted line. Under the guard
  at each segment start the core takes `Engine::valuation_snapshot(currency,
  ride symbol)` and evaluates `value_at(px)` per print. Two valuations cannot
  recover equity: an inverse row is reciprocal in the price, and the override
  can switch a spot base asset's pricing pair. The snapshot reruns the engine's
  own checked row arithmetic and `ExactSum`. A fresh snapshot after every
  commit; other symbols stay at their committed marks (the stated multi-river
  bound).
- An unpriceable print is skipped: it leaves the scratch ledger untouched,
  reset state included, and preserves any verdict already earned. The first
  priceable reading of a new period opens it. It does not block the cursor.
- The first actionable breach is a boundary like a hit: the walk ends at that
  instant, and `observe` continues through the rest of the instant on the
  scratch ledger (a terminated ledger ignores the rest; a locked one still
  ratchets peak and last equity). The commit at T runs: hits, settlement,
  funding, expiry and cash, maintenance; then the policy phase installs the
  whole staged ledger state (peak, day index and open, lock and breach,
  last equity), installs the earned mark (the last print at T) and the
  standing quote at the end of T, observes the post-maintenance close before
  any flatten, and executes the staged verdict, or the closing verdict if
  there is none. An unpriceable close does not void an earned verdict.
  Flattening does not run maintenance again.
- Commit validates before it writes. The snapshot carries a ledger-state
  generation covering cash, marks, positions and basis, instruments and
  pricing, the risk ledger, and orders relevant to prepared hits; it is
  checked with the cursor and ride authority under the guard before the group
  mutates anything, and a mismatch recomputes from the current state.
  Evidence prepared for a ride that has lost authority is refused now, not
  in the evidence link.
- Consumption is keyed by ledger and ride cursor and committed with the
  group. A command at an already-reached slot reads committed risk state; its
  catch-up judges the segment up to its slot the same way before validation.
- `PriceExtremes` retires from policy when the core is wired; until then the
  sweep keeps its current behaviour. Left to later links: the single policy
  clock across rides (a slow ride's print can predate the account's last
  observation, and `observe` would reset the day backward) stays with the
  cross-ride fences; interval clipping across departure, return and
  replacement, trail eligibility and ratchet phase stay with the evidence
  link.

Built in this link (uncommitted): `Engine::valuation_snapshot` and
`ValuationSnapshot::value_at`, with `valuation_at` sharing the row helper.
Witnesses: `a_valuation_snapshot_is_exact_for_an_inverse_position` and
`a_valuation_snapshot_follows_the_override_pricing_choice_and_none` (bite
checked by dropping the override from the pricing choice). The false
two-extrema claims in `extremes.rs`, `risk.rs`, `enforce_policy` and
`valuation_at` now state the gap. Owed by the core in addition to the list
above: the scratch-ledger fold in the walk, the generation check, and a
witness that 100, 130, 110, 140 flattens at 110 before a funding instant.

## Sequencer core partial landing and handback: authority across a return

Built the tape half of the policy fold. `scan_observed_instants` extends
the first-hit walk with an explicit cursor and a complete-instant observer.
It stages prints before the trigger prefilter, even with no pending scans.
The observer gets every print in record order, the closing quote, and a
chance to stop at that instant. A lookahead record proves the previous
instant and stays out of its evidence. A faulted or overfull instant is
never delivered to the observer. This is evidence reading only. The tape
generator and the current venue paths are unchanged.

The witness `observed_walk_bounds_policy_evidence_at_a_complete_instant_without_scans`
uses a budget inside the stopping instant and again with headroom, then
repeats with a river fault. Three text edits bit at the intended assertions:
requiring a trigger scan suppressed the observer, ignoring its stop request
delivered lookahead, and delivering the unfinished faulted instant exposed
its readings.

The authority check in the policy ruling needs a decision about the ride
identity it validates. The registry stores a boat key on a connection
record. `awake_seats` returns those keys, including committed handoffs when
the ledger attends. The hull liveness check proves the boat is still placed.
Neither tells whether this ledger rode that hull continuously while evidence
was being prepared. `begin_reading` exposes the seat to the sweeper before
`Run::resume` acquires the engine guard. A return can therefore become
visible while the ledger generation and cursor still match the old read.

For a concrete race, another ledger keeps the hull live. Ledger A starts a
walk, its last connection on that hull leaves, and A boards the same hull
again. At the commit check A can be awake on the same key, the hull can
still be live, and the engine and policy state can still equal the
preparation snapshot. No engine-generation check can detect the intervening
registry transitions. Even if an unrelated river kept A awake throughout,
the same loss of authority is possible without an account freeze. Binding
the prepared walk to one connection instead confuses a departing leg with
a departing ride when another leg shared the hull.

Spar needs to settle the minimum ride-identity and first-cursor boundary that
moves forward. One shape is an attendance epoch and clock witness per
ledger and hull, captured and checked at group commit, with an explicit
rule for whether a committed handoff preserves that epoch. This needs a
decision about whether the first cursor is pinned at admission, the first
reading leg, or the serialized return cut. A conservative invalidation on
registry changes would reject more prepared evidence, but still needs a
rule for initializing the new cursor instead of re-walking the absent span.
Decide also whether the present point-in-time registry check remains the
linearization point or the transitions must take the engine guard in this
link. The financial, cash, instant and policy evidence rulings stand.

The venue sequencer and all its named venue regressions remain owed. Add a
race witness with the same live hull before and after the last leg leaves,
and a companion where two legs share it and one leaves. The chain item and
the peak-equity drawdown item both remain open.

## Ride identity ruling (spar 01a23187-9854-70b0-8add-cf9bb5117d48)

This settles the handback above.

- Identity is a ride epoch per (ledger, boat key), held in the registry as
  `RideEpoch`. A commit that leaves a pair held which no record held before
  the transaction mints one from a registry-wide counter; every record on the
  pair shares it; it ends when the last record goes. An eviction onto the same
  pair is one transaction and keeps the epoch (the continuity lease: a
  committed successor with zero readers counts as attended, as today). A reset
  is a new ledger and so a new epoch on the same key. Rejected: a per-ledger
  generation bumped on any transition (refuses evidence when unrelated legs
  come and go and still leaves cursor initialization open), connection
  identity (confuses a departing leg with a departing ride), and transitions
  taking the engine guard (unneeded: the epoch removes the ABA that made the
  point-in-time check insufficient).
- The registry snapshot under the engine guard stays the linearization point
  for ride-local writes. A write touching other rivers needs authority per
  affected ride; the initiating epoch proves nothing about them.
- The first cursor is pinned at a serialized cut, not at admission and not at
  the first reading leg. The cut belongs to the epoch, not to the admission
  that minted it: any successful binder, under the engine guard and from one
  registry snapshot of its own authority and the current epoch, ensures the
  cut if the epoch is uncut, sampling the bound hull's clock there and
  committing the river's scan rebase and the initial cursor together. A binder
  refused authority leaves the cut to a surviving binder; an epoch whose
  records all go uncut dies uncut. Sweeps, the sequencer and commands act on a
  (key, epoch) only when the engine's cut epoch equals the registry's; an
  uncut epoch is not yet ridden (it may still shield the book from the
  unreadable cancellation, but authorizes no walk). Nothing between commit and
  cut is owed.
- The cut bounds the evidence, not just the identity: obligations and event
  evidence strictly after the cut instant; a standing quote at or before it
  may seed the walk; a shared extreme spanning the cut certifies nothing.
- A fresh epoch rebases only its own river. `retire_off_river` is not fired
  per epoch (it would cancel a continuing river's healthy book); it stays the
  account-wide return-from-freeze decision until the return cut gives it a
  per-ride rule, which should ask what to do with the book of the river that
  lost service. The bind-time `rebase_future_scans` goes when the cut lands:
  a continuing epoch keeps its cursor, and today that rebase compares every
  frontier with a bind-time sample, so a slow new leg can rewind a fast one.

Built in this link (uncommitted): `RideEpoch` in the registry, `awake_seats`
returning (key, epoch), and the current sweep capturing each gathered
ledger's epochs in its guarded gather snapshot and requiring the same epoch
for the boat at apply, before the existing hull check. Witnesses:
`a_ledger_that_leaves_and_boards_the_same_key_rides_a_new_epoch`,
`one_of_two_legs_on_a_key_leaving_keeps_the_epoch`,
`an_eviction_onto_the_same_key_keeps_the_epoch`,
`a_reset_onto_the_same_key_rides_a_new_epoch` (bite checked both ways: a
constant epoch fails the first and last, never reusing one fails the middle
two). Stated cost, agreed: a refused batch can drop an obligation the new ride
earned after its return (funding at 110 with the shared frontier already at
120), because the batch cannot tell it from a gap charge or a pre-return hit;
the per-ride cursor is what lets the new ride resume from its cut.

Owed by the core: the engine-side cut record and ensure-cut in `Run::resume`
for every binder, the read bounded at the cut, removal of the bind-time
rebase, and a sweep-level witness forcing a last-leg return between gather
and apply that observes no ledger write with the hull still live. The gather
that starts after a return commit and before `resume` still walks scans at
pre-return frontiers until the cut exists, and the shared-frontier
pre-return leak stands as recorded under rejected shapes.

## Sequencer core handback: authority for a staged policy breach

The core remains the next unbuilt link. This pass traced the production
policy and completion paths and made no production or test changes.

The policy evidence ruling puts the first actionable verdict at its earned
instant and requires the commit to execute it. The ride identity ruling
requires authority for each river a write touches. The current
`enforce_policy` implements either breach action with `Engine::liquidate_all`.
That method cancels every resting order and closes every eligible position
using the initiating timestamp, including symbols other than the one the
walk proved. The sweep may then complete the run for a terminating breach.
Position retirement waits for return from an account-wide freeze, so a
ledger can also retain a position on a river it no longer rides while a
different river keeps it awake.

For a witness, let a print on ride A earn a trailing drawdown breach while
ride B has an open perpetual position and unbooked funding before B's
breach cutoff. Calling the existing flatten at A's group closes B before
that funding, so later catch-up charges a different position. Validating B's
epoch alone cannot prove the funding prefix. Flattening A alone leaves B's
exposure and orders in place and gives the existing termination path a
false completion condition. A departed B has no live cutoff to sample,
even if the cross-ride fence from link 2 moves forward.

Settle whether to move the cutoff vector, debt and completion fence into
the core, including the treatment of residual exposure with no current
ride, or specify an interim breach contract for the first production
landing. An interim contract needs to say what is committed at the breach,
which orders and positions may still change, what keeps entry locked,
and when completion is authorized. The core has no independent sweep and
command switch that preserves these rulings: either entry point can be
first to observe the print that earns the verdict. This pass leaves the
existing sweep and command paths together until that boundary is settled.

The engine cut, binder changes, bounded read, per-ride cursor, command
catch-up, ordered publication and all core regression witnesses remain
owed. Both backlog entries remain open. No gate was run for this handback.

## Breach contract ruling (spar 01a2318e-b205-7983-8da2-2299513d33e0)

This settles the handback above. The core does not take on the cutoff vector,
flatten debt or departed-ride handling; it lands with an explicitly scoped
breach contract, and those stay owed by the cross-ride fences link. The
stated blocker was that link's own item re-raised against the core: the
cross-ride misordering ships today in `enforce_policy`, and the core neither
creates it nor needs it closed to be correct on its own ride.

- A breach is an account-wide emergency action at the earned group instant
  T: the group commits, the lock installs, `liquidate_all(T)` cancels every
  resting order and attempts to close every position on any river, departed
  ones included, under the same guard. Prepared evidence is invalidated
  ledger-wide by the core's whole-group generation check (owed by the core
  regardless); every other ride's cursor stays where it was and rebuilds
  from the live ledger. Entry is checked after catch-up on both entry paths.
- Not identical in effect to the shipped sweep, stated: the core can flatten
  sooner (at the earned group, including from command catch-up), and its
  per-ride cursor can recover an instant the shared frontier lost, so a
  partial flatten can book funding on a residual where the old path booked
  nothing. Neither double-charges. The wrong-quantity booking against another
  ride's unbooked obligations stays owed by the cross-ride fences, with its
  regression case.
- The flatten is an attempt bounded by the recorded book; residual exposure
  can survive. A terminating verdict completes a sole-account run after the
  attempt regardless (no discharge worker exists, a terminated ledger is
  locked forever, and the tape-fault shutdown would misstate an execution
  outcome), but the final account state rides the breach batch explicitly
  so completion is never the last word a client sees without it, subject to
  the ordinary delivery-gap contract. A non-terminating breach carries the
  residual into later groups under the lock.
- Rejected: flattening only the triggering ride (terminate completes with
  open exposure); flattening other rides at their committed cursors (a
  committed cursor does not authorize inserting a close behind mutations
  already published in commit order); gating completion on a zero-exposure
  postcondition (a dead run serving forever).
- A daily lock must not lift on an older day's print from a slow ride: the
  period crosses forward only. The single policy clock stays with link 2.

Built in this link (committed): the
forward-only day crossing in `RiskLedger::observe` with witness
`an_older_days_reading_does_not_lift_a_daily_lock`, and the explicit final
account snapshot on a terminating flatten in `enforce_policy`, whose comment
states the contract. The core itself, with every witness listed in the
sections above, remains the next link, now with no open policy-authority
question.
