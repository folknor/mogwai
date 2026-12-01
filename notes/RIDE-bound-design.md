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
