# Handoff: open work after the 2026-12-01 resolve-spar session

What a fresh session needs to pick up where this one stopped. Transient: delete
each section as it is worked, and the file when it is empty. The per-item
detail lives in the `notes/todo.md` entries named below; this file only says
what is queued, what is held, and what was learned.

Read `reference/glossary.md` and `reference/north-star.md` in full before
working any of it. They outrank every other document and the code, and the
session's one serious failure came from agents that never read them (see the
last section).

## The decision that comes first

`notes/execution-model.md`: whether the venue keeps applying the tape to
ledgers in batched sweep passes or moves to event-driven application, and with
it whether one account may ride rivers at different speeds. Undecided by the
owner. Several entries below depend on its answer, so it is worth settling
before them:

- `075d4bd` currently refuses a second speed or placement start on any river
  while an account holds a seat, which contradicts the glossary as the owner
  meant it ("one cadence per river"). Revert it or keep it as part of that
  decision.
- The within-pass defects (funding booked against the end-of-pass book, the
  peak-equity dip missed inside a pass, a fill after a Day or GTD deadline in
  the same pass) and the placement-anchored boat clocks are filed in
  `notes/todo.md` and disappear or change shape under an event-driven model.
  Do not fix them inside the sweep before the decision.

## Queued work, in `notes/todo.md`

Each was filed as a lateral by an implementer this session, is stated in its
own words there, and has not been scouted:

- **A completed run still finishes admissions and can lose its liquidation
  batch**, with its sibling **no test drives a run ended by a terminating
  breach through to a stopped listener**. Venue and protocol.
- **Four engine entries from the symbol-free id landing**: the position cap
  compares a rounded projected quantity; the order-holds cache rounds through
  add and subtract; `apply_funding` drops a payment it cannot compute
  silently; saturation has no run-level validity signal.
- **Three adapter residues from the snapshot work**: a barrier on the host's
  dispatch path for events a dropped predecessor queued; a verified per-ledger
  margin baseline; the unpoliced `GET /account` valuation questions.

The funding entry overlaps the execution-model decision; check it against
`notes/execution-model.md` before working it.

## Held for the owner

- **Terminal rejection for a write the adapter cannot prove undelivered.**
  `notes/todo.md`, Adapter. Changing it moves the promise in
  `docs/adapter-lifecycle.md` that an order never sits in `Submitted` forever
  because its socket dropped.
- **Placement-anchored boat clocks**: whether a boat an account boards later
  joins at the account's current simulated time. Part of the execution-model
  note.

## Owed to broadarrow, unsent

Nothing was sent this session beyond bz broadarrow#200 (a stale sentence in
their own docs about synthetic cancels under the new nautilus recovery
default). Their `brokkr check` catches a moved public surface; these are the
semantic changes it would not, each to be verified against
`research/broadarrow` before it is sent, per `AGENTS.md`:

- the nautilus pin is 0.69 (`07ef7d8`); their own bump meets one `LiveNode`
  per process, renamed `_secs` builder setters and the `RetainUnresolved`
  recovery default;
- account snapshots carry a venue-owned order (ledger and revision), the
  upgrade answers `x-mogwai-ledger`, and exec `connect()` can fail retryably
  when another socket replaces the ledger mid-connect (`c544304`,
  `0e9c87c`);
- venue-minted ids changed format: `VP-`, `LQ-`, `RISK-`, `V-`, `T-` followed
  by a sequence and a per-ledger namespace (`e0bfddd`, `dcbad30`);
- `generate_account_state` now refuses, and one mogwai execution client per
  account row in a cache is enforced at construction (`6d39f52`);
- `POST /accounts` is refused 409 while a `/ws` reservation is pending
  (`6c7ca06`);
- one speed per account across rivers is enforced (`075d4bd`), possibly to be
  reverted by the execution-model decision.

## Tickets

- mogwai#19: `control-plane-shapes` is commented out of `brokkr.toml`; the
  scripts above the test suite are ungated until it closes.
- orchestrate#20: a `projects/mogwai.md` for the orchestrate procedures, so
  scouts and implementers read the glossary and north star in full.
- orchestrate#21: the spar procedure asking the partner, after round two or
  three, whether the argument is drifting out of scope.

## What this session learned about running the loop here

- **Read the end-state documents first.** A thirteen-link chain designed a
  per-ledger sequencer from a todo entry framed around rides on different
  clocks. No scout read the glossary in full (it was searched by terms taken
  from the entry), no implementer checked the premise against it, and no spar
  round asked whether it was still in scope. Until orchestrate#20 lands, put
  the full read and the premise check in every brief by hand.
- **The orchestrator's own summaries are not facts.** It relayed the clock
  picture wrongly in both directions during the day. Check claims about the
  glossary against the glossary.
- **Mechanical link implementers hand back.** Codex `write-l2` links on the
  chain built a piece and stopped at the next decision every time; a chain of
  design-heavy links stalls there. Spar implementers did the building.
- **Codex gate runs** need `MOGWAI_CACHE_DIR` pointed inside the workspace,
  or a fit test fails on a read-only path in the sandbox.
- **The queue grows about as fast as it drains**, which the owner rates as
  better than par for a first run on a project; non-convergence, not growth,
  is the stop signal.
