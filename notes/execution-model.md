# Execution model: batched sweep or event-driven application

Open question, raised 2026-12-01 and deliberately not decided that day. This
document carries everything the next agent needs to pick it up. Read
`reference/glossary.md` and `reference/north-star.md` in full before acting on
any of it: they state the end state and outrank this note, the code and every
other document.

## The question

How does time act on an account? Today the venue applies the tape to ledgers in
batches: a periodic sweep pass per boat walks the span of tape since its last
pass and then applies, to every account seated on that boat, the fills its
resting orders earned, the marks, funding, settlement, expiry, cash maturity
and the risk policy. The owner's picture when writing the glossary was
different: an event-driven model in which each change is applied to the
ledger immediately, when it happens on its river, whatever speed that river
runs at.

The two models diverge exactly where the glossary allows an account to ride
several rivers at several speeds, and that is where a long chain of work went
wrong on 2026-12-01 (see below).

## What the glossary says, and why

- **Account**: an account "rides as many rivers as its passengers have
  boarded - many strategies, one ledger, one cadence per river."
- **Served symbol**: one refusal ground is "a second cadence on a river the
  account is already riding".
- **Boat**: "a different quantized speed places a second boat on the same
  water ... One ledger still carries one cadence." Read in context this sits
  under two speeds on one river, so it most plausibly means per river too.
- **Strategy**: single-instrument by settled premise; an account carries as
  many single-instrument strategies as its consumer launches, over as many
  symbols.

The owner's ruling on these (2026-12-01): one account riding NVDA at 1x and
MNQ at 100x should be allowed. "One cadence per river" was a guiding principle
written while picturing the event-driven model, where nothing about two
rivers' speeds interacts: each river's events land on the shared ledger as
they happen. It is not set in stone, and can change if it proves very
impractical.

The principle is cheap under the event-driven model and expensive under the
batched one. That asymmetry is the whole question.

## How the sweep came to be

It was neither present from the start nor an optimization over an
event-driven design. It was the first mechanism that let the tape drive
execution at all.

- Before `b8031d8` (2026-08-02, "Gate resting limit fills on trades printing
  through the price", spec in `af80f4a`), a limit order filled immediately at
  submit. Nothing reacted to the tape after submission.
- That commit introduced resting fills gated on the tape, and with them the
  sweeper. Its message gives the reasons for the shape: "The engine stays
  clock-free and tape-free. The server counts, the engine applies." An
  account-owned sweeper "walks the clean tape off the engine lock, one walk per
  symbol per pass under its own drain budget, and re-validates every result
  under the lock against a per-order revision." The spec review made it
  account-owned rather than session-owned so an HTTP-submitted order and a
  disconnected account would still fill.
- Every later time-driven feature attached to it, because it was the only
  place time passed for an account: stop triggers (`b48da05`), the fill band
  (`8ff0334`), futures settlement (`8fd6c6b`), funding (`944dc37`, then
  `42189b8` "Fund each instant at its own standing marks"), risk policy and
  peak equity (`a59309c`, `33fd466`), freeze (`2d06a30`), per-boat clocks and
  speeds (`d1a96a6`, `a09c977`).

So the batching follows from one early design decision (keep the engine pure
and the expensive tape walk off the engine lock), made when there was one
tape, one speed and only resting limits. Nobody since weighed it against the
event-driven picture.

## Cadence

`fill_sweep_interval_ms` defaults to 100 simulated ms, converted per boat
through its own clock and floored at `MIN_SWEEP_WALL` = 5 ms of wall time.
So a pass spans 100 simulated ms at speeds up to 20x, 500 ms at 100x, 5 s at
1000x, and longer when a read fails or a budget runs out.

## What is wrong under the sweep

Within one pass, regardless of how many rivers an account rides:

- **Funding and settlement are booked against the end-of-pass book**, not the
  position held at their instant. Fills are applied before funding in a pass,
  so a fill after the funding instant changes what is charged. A command
  filled during the tape walk is charged with no hit at all.
- **The peak-equity trailing drawdown misses a dip inside a pass.** The
  policy sees only extremes and the close. Witness: a long seeing 90, 110,
  100, 120, 119 under an 8 allowance breaches at 100, but the low, the high and
  the close all clear.
- **A fill can land after a Day or GTD deadline in the same pass.**

Across rivers of one account, once speeds differ (allowed by the glossary):

- Each boat's pass judges account-wide state against that boat's own now. A
  fast river's pass can roll the risk policy's day, release cash, or act on
  account-wide obligations at a simulated time a slow river has not reached.

Independently of speed:

- **Boats are clock-anchored at placement.** A boat's `SimClock` is anchored
  at the wall moment the boat is placed, so a river an account boards 10 wall
  seconds after its first reads 1000 simulated seconds behind at 100x, at the
  same speed. A hull that winds down and is placed again restarts at run
  start, which also lets a passenger tell a fresh hull from a live one,
  against the glossary's Boat entry. `reference/clock.md` states that per-boat
  clocks vary in wall anchor and speed but never in sim epoch.

Each of these is filed in `notes/todo.md` in its own words.

## What we might change

**Event-driven application.** Each boat applies its own events to the ledgers
seated on it as it produces them, in tape order and wall-clock arrival order
across boats:

- fills and triggers land immediately on the order's own river;
- per-river obligations (a perpetual's funding, a future's settlement, expiry
  of an order resting on that river) fire when that river's own clock crosses
  their instant, so a 100x river ticks through them a hundred times faster,
  which is what speed means;
- account-wide state (cash, positions, risk) is whatever the ledger holds
  after the last event applied, and interleaving two rivers' events in arrival
  order is coherent, the way a real account trading two venues behaves.

Under this model the within-pass defects above disappear, because there is no
pass, and mixed speeds per account need no reconciling machinery.

The engine-purity constraint from `b8031d8` survives: the engine can stay
clock-free and tape-free and still be driven per instant, with the boat that
produces a print handing the result to the engine immediately. What has to be
re-solved is the other half of that decision, keeping the tape walk off the
engine lock.

Questions it leaves open:

1. **Whose clock decides a genuinely account-wide boundary?** Mainly the risk
   policy's day, which the glossary defines as a minute of the UTC day. With
   rivers at 1x and 100x there are two candidate nows: the venue clock, or
   each river judging only its own readings. One ruling, owed before building.
2. **Cost.** Every print touches every seated account's engine. The current
   design already walks every print for the risk policy, so this may be close
   to free, but it has to be measured, not assumed. Lock contention between
   boats on one ledger is part of it.
3. **Freeze** already says an unattended account is not swept, marked,
   funded or judged, and retires what lies off the returning river. That
   carries over unchanged; check it reads the same with no sweep.
4. **Placement anchoring** is a separate product decision either way: should
   a boat an account boards later join at the account's current simulated
   time, or start from its own placement as now? It decides what a late
   boarder receives and what a named window means for someone joining late.

**Keeping the sweep.** If event-driven application proves impractical, the
alternatives already explored are:

- Restrict to one speed per account, which removes the cross-river problem at
  the cost of the glossary principle. `075d4bd` currently enforces this (see
  below). The within-pass defects remain and need their own fixes.
- Shrink the batch (lower interval or floor), which narrows the within-pass
  windows without removing them, and does nothing for mixed speeds.
- A per-ledger sequencer that makes the batch behave as if it ran in order.
  This was designed across thirteen chain links on 2026-12-01 and never
  built; its core kept being handed back. It is the expensive way to recover
  ordering the batch throws away, and it is recorded here so it is not
  rediscovered as if new. The design document was deleted in `075d4bd`; the
  chain's commits are `94f74df`, `50cc611`, `43d40e8`, `7952603`.

## State of the tree as of 2026-12-01

- `075d4bd` reviewed the sequencer chain: it reverted the parts built only for
  the sequencer (ride epochs, settlement split, first-hit and observed-instant
  walks, valuation snapshot), kept the genuine fixes (connection fencing,
  replaced-hull guard, tape-order hits with print-order ties, finishing an
  instant, triggers born at their hit, per-symbol expiry, forward-only policy
  days, the final flatten snapshot), and replaced ride epochs with a
  per-account freeze generation.
- **`075d4bd` also enforces one speed and one placement start per account
  across rivers.** The reviewing agent did this on a reading of the glossary
  the orchestrator relayed ("one ledger carries one cadence", taken
  account-wide), which the owner has since said is not what was meant. Under
  the owner's ruling this refusal contradicts the glossary as written. Whether
  to revert it now or keep it until the execution model is decided is part of
  this question; it is user-visible, and
  `a_second_cadence_on_another_river_is_refused` and
  `a_second_placement_on_another_river_is_refused` pin it.

## Why the chain went wrong, so it is not repeated

The chain began from a todo entry framed in terms of rides on different
clocks and argued, round after round, inside that frame. No scout read the
glossary in full (it was searched by terms taken from the entry itself), no
implementer checked the premise against it, and no spar round asked whether
the argument was still about the original request. Two orchestrate tickets
came out of it: orchestrate#20 (a mogwai project file making scouts and
implementers read the glossary and north star in full) and orchestrate#21
(the spar procedure asking the partner, after round two or three, whether the
argument is drifting out of scope).

The orchestrator also relayed a wrong picture in both directions during the
day: first that rides of one account could not differ in clock, then the
reverse. The facts are above; check them against the glossary and
`reference/clock.md` rather than against any summary, this one included.
