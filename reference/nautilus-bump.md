# Bumping nautilus

How to move `mogwai-adapter` to a new nautilus release, and how to write a
claim about nautilus behaviour so the next bump can find it.

`reference/nautilus.md` holds the claims themselves. This file holds the
procedure and the annotation convention that keep them true.

## Why a green build is not enough

A bump that compiles and passes `brokkr check --gate` has proven only that no
surface we call moved and no behaviour we test changed. Most of what this
repository says about nautilus is neither: it is prose in comments, docs and
notes stating what the other side does, read from its source at some pin. A
release can move any of it without breaking a build. The procedure below exists
for that half.

## The procedure

1. **Read the release notes.** `gh api` the upstream `RELEASES.md` at the
   release commit, or read it in the checkout after step 3. Note the breaking
   changes and anything touching the live execution path, reconciliation, the
   cache, the risk engine, accounts or instruments.

2. **Check the shared dependencies.** Read the upstream workspace `Cargo.toml`
   at the release commit and match any dependency both sides name in a way
   that must agree. `jiff` is pinned to nautilus's version because
   `mogwai-adapter` converts its values across the boundary; a newer major
   here would not be the type nautilus hands us. Anything else `ccu` reports as
   a major is decided on its own, not swept in with the bump.

3. **Pin the reading copy.** In `research/nautilus_trader`, fetch and check out
   the release commit - not `develop`, not a tag that might move. What is read
   there must be what compiles.

4. **Bump the crates.** `ccu -um` takes the nautilus minors with every other
   patch and minor; a nautilus major is edited by hand in
   `crates/mogwai-adapter/Cargo.toml`. Commit `Cargo.lock` with it.

5. **Build and gate.** `brokkr check`, then `brokkr check --gate`. The plain
   check cannot see the socket-backed adapter tests, which are where a
   reconciliation or callback-ordering change shows up first.

6. **Sweep the annotated claims.** Grep for the marker (next section) and
   re-read every claim stamped below the new version against the pinned
   source. A claim that holds is restamped; one that moved is rewritten and
   restamped; one that is no longer true and no longer matters is deleted.
   The working sets, each re-read at every bump:
   - every marker in the tree, transient notes included;
   - `reference/nautilus.md` in full;
   - the list of wanted upstream PRs kept among the transient notes - a gap
     that has closed is deleted, and a new one the release exposed is filed;
   - the backlog entries that rest on nautilus behaviour.

7. **Read the release for what it adds.** New surfaces the adapter could use,
   and new behaviour the adapter now meets. These land as backlog entries, not
   as unannounced code.

8. **Tell broadarrow only what a compiler cannot.** Their crates build against
   this working tree, so a moved public surface reaches them as a compile
   error. A semantic change that still compiles is the only thing worth a
   message, and only after reading `research/broadarrow` to see whether it
   reaches them at all.

## Annotating nautilus behaviour

Any statement, in code or prose, whose truth depends on what nautilus does
carries a marker naming the version it was verified against:

```text
nautilus@0.70
```

Lowercase, no space, the minor version only. Place it where the claim is made:
inside the comment, the doc paragraph, or the rule.

```rust
// nautilus@0.70: `Cache::add_order` refuses a venue order id already
// indexed to another client order id, so the mirror must not re-add on
// replay.
```

```markdown
Duplicate live fills are dropped by trade id before any quantity check
(nautilus@0.70, `ExecutionEngine::handle_order_fill`).
```

The rules:

- **The stamp means "verified at", never "introduced in".** It asserts that
  someone read the pinned source at that version and the claim held. When a
  bump re-reads the claim, the stamp moves to the new version.
- **Name the symbol that settles it.** A claim pointing at a function can be
  re-checked in a minute; one pointing at nothing must be re-derived.
- **History is written without the marker.** "Until 0.63 the emitter owned its
  sender" records a past change and is not re-checked, so it must not match
  the grep. Write such a version as plain prose (`0.63`, `nautilus 0.63`),
  never as `nautilus@0.63`.
- **One marker per claim, not per paragraph,** where a paragraph makes several
  separately checkable claims.

Finding what a bump owes is then one search:

```text
rg -n "nautilus@" crates docs reference notes
```

and every hit stamped below the new pin is a claim nobody has checked against
what now compiles.
