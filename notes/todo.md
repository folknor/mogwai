# TODO

Open work only. How the built system works lives in `reference/architecture.md`;
the landing-by-landing history is in git; the per-crate mechanics are in code
comments.

`reference/north-star.md` and `reference/glossary.md` are fully adjudicated
statements of the end state, and they outrank anything written here. An entry
disagreeing with either is dead weight, not a fork: it gets deleted rather than
escalated.

Once an item here is completed, it gets removed entirely. If the prose contains
any relevant information that must endure, it gets either (a) added as an inline
comment in the code, or (b) added to an existing or new `../reference/` document.
Or both. There are no exceptions - a ruling recorded only here is a ruling the
next bug hunter re-derives from scratch.

## Priority order across the slates

Ruled by the owner 2026-08-26. Tape research v1 was rejected and v2 has not
started, so the tree currently holds one or two tapes, neither in a good
state - and that is irrelevant to the backend: mogwai must work like an
exchange, and everything below is implementable against the tapes we have.
The ranking is by how directly a slate serves the north-star claim, and by
what unblocks what.

1. **The order path** (the section below). Was the largest open correctness
   item: systematically optimistic fills made a forward test worse than
   useless because it reported success. Crossing has now landed - a market
   or marketable-limit order walks the opposing quoted touch and a
   parametric ladder rather than slipping the last print by a draw. What
   remains under this heading is the synthetic-book calibration that would
   make the ladder's constants real. The margin-refold question closed
   2026-08-26 as priced-and-acceptable - the measurement and the reasoning
   that binds any future index live in `reference/performance.md`, row
   27d8f088. No chart verdict is owed on the crossing itself, by owner
   ruling 2026-08-26: the standing chart gate covers tape generation, and
   the crossing moved no tape byte. The calibration landing does owe one,
   because its preset constants move generated quote bytes.
2. **The adapter and consumer surface**: the named item (a test pinning the
   `MarketToLimit` refusal) landed in `e908ee1` - the Adapter section below
   records it - so what remains under this heading is the Product types slate.

Excluded as tape-gated: the segment-sampler gate, the composed-river
checkpoint chain behind it, and the whole tape-research-v2 cluster. The
documentation and CLA items are small or owner-only; the architecture.md
headings step is filler between slates.

## The gate that blocks other work

- **Segment-sampler gate: failed 2026-08-18, still failing.** The owner viewed
  the two Asia charts and rejected both as unusable - 300-point moves inside the
  session body over one-to-twenty-minute spans, which happen at an open and never
  in Asia session body. Both arms failed, including the gaps-off control, so the
  reopen-gap injection is not the cause. The verdict and its measurements are in
  `notes/segment-sampler.md`; the probe is `analysis/asia_jump_probe.py` (the
  owner's untracked work in progress - never sweep it into a commit, and never
  put a number out of it beside a Rust-computed one, since its percentile
  convention differs from `mogwai_lab::kernel::nearest_rank_list`).

  Two repairs are owed before a re-render is worth the owner's eye:
  - the seam level discontinuity that survives `--no-reopen-gaps` and
    contaminates the control - self-contained and ours;
  - whatever the cut admits at Asia bars 1112-1113 - carried in from the segment
    data, and possibly a cut-criteria question for the owner rather than a bug.

  Nothing further is built on the composed tape until a re-render passes.

  London and the two NY charts are unviewed and unprobed, so whether the defect
  is Asia-specific or general is open. Regenerating one end to end (substitute
  the window name and library path for the others):

  ```text
  brokkr run mogwai -- segments cut --symbol MNQ --month 2026-04 --window asia --out analysis/out/asia-mnq-2026-04.json
  brokkr run mogwai -- segments compose --library analysis/out/asia-mnq-2026-04.json --type bars --interval-s 60 --ticks 3000000 --seed 42 --out analysis/out/asia-endless.csv
  python3 analysis/plot_tape.py --csv analysis/out/asia-endless.csv --out analysis/out/asia-endless.html --title "Endless Asia, MNQ 2026-04 segments, seed 42"
  ```

  The cut needs the delivered corpus at
  `research/market-data/databento/mnqv/2026-04.manifest.tbbo`, which is out of
  git. April yielded: asia 22 segments and 2,976,377 ticks, london 22 and
  2,492,576, ny-morning 21 and 8,396,328, ny-afternoon 21 and 9,572,450. Times in
  these charts are composed tape time, not a calendar: a composed tape starts at
  unix ns 0 and elides the hours between sessions.

- **A composed river has no checkpoint chain, so a distant seek is linear in
  ticks.** The residue of the composed-source work, and blocked behind the gate
  above rather than independent of it. `SegmentSource::seek_to` no longer caps
  the walk - a cap there turned distance into a latched terminal fault, which
  would have made a window on a composed river fail silently - so a far target is
  reachable and simply costs the whole walk. The composed level and the sampling
  draw are both path-dependent, so no segment can be skipped without composing a
  different river.

  `GeneratedSource` had the same shape and `CheckpointIndex` fixed it: snapshot
  every K ticks, resume from the snapshot before the target, replay the residual.
  The composer wants the same thing, and `Rivers::place_cursor` shows how a
  caller consumes it.

  Currently unreachable rather than fixed, and deliberately fenced.
  `crates/mogwai-venue/tests/composed_source_guard.rs` fails the build if any
  source under `mogwai-venue/src` names `SegmentSource` or the
  `mogwai_data::segment` module, and its message states what is owed before the
  wiring may land - a checkpoint chain for the composer, or a bounded placement -
  and says to delete the guard in the same change. Do not delete the guard
  without paying what its message asks. The type-level barrier is real but is not
  the rule: `CheckpointIndex` holds a `GeneratedSource` concretely, so
  generalizing it to a boxed `TickSource` would remove the guarantee without
  removing anything that reads as one.

## The order path

Crossing landed 2026-08-26: a market or marketable-limit order now walks the
opposing quoted touch and a parametric ladder instead of slipping the last
print by a volatility-scaled draw, per `TAPE_PROTOCOL_VERSION` 27. What
remains is what the mechanism exposed rather than what it was built to fix,
plus the calibration intake the spec deferred, now carried here since the
spec is deleted.

- **Calibration intake for the book constants.** Measure `quoted_width`,
  `top_sizes`, `depth_levels`, `depth_growth` and `trade_displacement_ticks`
  from real book data, landing as preset values with fitted provenance
  through the normal intake sequence - `mogwai-lab` gains whatever
  measurement the corpus format needs, and the method stays
  instrument-agnostic per the north star.

  Corpus state, established during implementation: the delivered MNQ corpus
  is TBBO only, which can fit spread, touch sizes and trade displacement but
  cannot honestly fit `depth_levels` or `depth_growth` - those need mbp-1,
  which the Databento account holds server-side, re-fetchable by job id at
  no new cost (see the intake entry under Tape research v2). No crypto book
  archive is on disk; the crypto trade archives fit the displacement half
  only.

  The landing rules, carried from the spec so they are not re-derived:
  committing changed preset artifacts moves generated quote bytes, so the
  landing owes the next unspent tape protocol identity - and being exact
  about which knobs owe it, `quoted_width`, `top_sizes` and
  `trade_displacement_ticks` are generator-read and move tape bytes, while
  `depth_levels` and `depth_growth` are read-time only and move none. The
  landing re-blesses every fill and tape golden it moves, re-runs the fit
  tolerances, and owes a rendered chart under the owner's eye - the standing
  tape-generation gate applies here because tape bytes move, unlike the
  crossing landing, which moved none.

- **The placeholder ladder displays eight size increments, which is a usability
  cliff on every preset without fitted `top_sizes`.** Depth is `top_sizes`
  scaled over `depth_levels` levels, and only MNQ has a fitted touch (3
  contracts, so 24 displayed). Every other instrument falls back to
  `TopOfBookSizes::uncalibrated(min_size)`, so BTCUSDT displays one satoshi at
  the touch and eight across the whole placeholder ladder. Any order larger than
  that partially fills and cancels the remainder for insufficient displayed
  depth - which is the crossing path working exactly as specified, against a
  book that is not the instrument's.

  Not a defect in the mechanism, and deliberately not worked around in it: the
  fix is the calibration brick, and until it lands the gates that cross a
  BTCUSDT book (`serving::a_market_submit_takes_a_reading_on_the_priceless_wire_path`
  and `scripts/smoke.py`) size their orders to the placeholder and say so at the
  call site. Recorded here so the next reader meets it as a known state rather
  than as a venue that refuses to fill anything.

- **The priceless-wire-path serving test does not catch a swapped touch.**
  `serving::a_market_submit_takes_a_reading_on_the_priceless_wire_path` says
  its sell half "catches a sign error in the touch the venue stamps", but
  swapping `bid_px` and `ask_px` in `MarketReadingCache::read`'s composed
  reading, and separately swapping the sides in `market_reading`'s stamp, both
  left it green (2026-11-14). A touch moved one unit inside the spread does
  fail it. The likely shape is that a swapped reading makes the order
  non-marketable on arrival so it rests and the sweep fills it off the real
  book; not traced. Either the comment's claim goes or the test gains an
  observable that the fill was the arrival crossing rather than a sweep.

## Tape research v2

Several parked items are waiting on one thing: what tape research v2 turns out
to be. Recording that here so each stops looking independently stalled.

The standing owner ruling that governs this whole cluster, because it keeps
being re-filed by fresh readers: **tape fidelity is not a prerequisite for
exchange machinery.** All the machinery of a real exchange can be built against
the tapes we have. Better tapes are gated on v2 regardless, so an unfitted
instrument class is not a finding and does not need re-reporting.

- **The legacy law's return dynamics were fitted to the wrong observable; take
  on with tape research v2.** Investigated 2026-10-17 (sparred with codex,
  three rounds), after `realism` went red on `abs_return_acf_lag10` at seed 42.
  The red was the least of it.

  What was found:
  - The fingerprint's return bands (`golden_targets`: return ACF lag 1,
    abs-return ACF lags 1, 10 and 50, zero-change fraction) are min to max
    across the eight Kraken pairs (`mogwai_lab::fingerprint::build_fingerprint`),
    and the anchor XBTUSD sits at the edge of every ACF band: max on the three
    abs lags, min on return lag 1. One realization against that edge is a coin
    flip however good the fit, which is why seed 42 went in and out of the
    lag-10 band from tape to tape.
  - The bands are per Kraken row. `realism` gated them on each generated
    parent's last price. The rationale (`git show 628c19f^:notes/spec-trade-cadence.md`,
    section 6.3) was that whole-second Kraken timestamps make per-row
    statistics "approximately bucket-layer statistics already", and its own
    risk section admitted that was unmeasured. It is false: coarsening
    timestamps removes no per-row return; only collapsing prices would. The
    bounce layer (`EVENT_PRICE_REPEAT_PROB`, the level-step multipliers,
    `DRIFT_RECENTER_FRAC`, the bounce transition probabilities) was tuned to
    that comparison.
  - Three sources are mixed: sweep geometry (children 8.49, levels, parent
    gaps) from raw Binance BTCUSDT trades grouped by timestamp and side
    (`analysis/cadence.json`, `mogwai_lab::cadence`); return targets from the
    full Kraken history; and the gate on generated parent ends. The duration
    gates are unit-matched (parent-start gaps against inferred-parent gaps)
    and stay.
  - The estimators also differ: the corpus `AutoCorr` uses lag-dependent pair
    counts and the global mean squared, the test's `acf` centred products
    over the total centred sum of squares.

  Measured, release, 8 seeds of 500k parents (`realism_observation_unit_probe`,
  ignored, prints both series):

  | Statistic | Kraken band | Parent ends | Per fill |
  |---|---|---|---|
  | return ACF lag 1 | -0.197 to -0.057 | -0.07 to -0.14 | +0.013 to +0.025 |
  | abs ACF lag 1 | 0.152 to 0.307 | 0.26 to 0.28 | 0.098 to 0.125 |
  | abs ACF lag 10 | 0.018 to 0.156 | 0.145 to 0.230 | 0.045 to 0.072 |
  | abs ACF lag 50 | 0.039 to 0.123 | 0.084 to 0.196 | 0.024 to 0.043 |
  | zero-change | 0.336 to 0.751 | about 0.36 | 0.78 |

  Per fill, the series nautilus receives, return lag 1 has the wrong sign:
  real trades bounce between bid and ask, a generated sweep walks one side
  monotonically.

  What landed (test-only, no tape byte moved): `realism` gates no return
  statistic; `the_realized_repeat_rate_and_zero_change_frac_are_recorded` no
  longer holds its parent-end zero-change to the band;
  `per_fill_returns_sit_outside_three_kraken_bands` pins the per-fill misses
  (lag 1 above, abs lag 1 below, zero-change above) as a diagnosis witness,
  all three judged before reporting. When it fails, reassess; it is not a fit
  landing.

  What is owed, with v2:
  - Decide the reference: return statistics and sweep geometry from the same
    raw-trade corpus and sampling frame, which means the Binance BTCUSDT raw
    archives. They are not on this host, and `analysis/binance_archive.py`
    refuses a bulk fetch until the fidelity gate in
    `notes/sampling-frame-preregistration.md` is ruled on. The Kraken
    full-history extrema need not stay acceptance limits.
  - Check the corpus preserves execution order within a tied timestamp; the
    per-row statistics depend on it.
  - Refit the bounce layer to the per-fill observable (owes a
    `TAPE_PROTOCOL_VERSION` bump and the usual re-blessing), then turn the
    witness into a real gate: multi-seed, accuracy margins justified
    independently of the generator's own spread, dispersion gated apart,
    one shared estimator convention pinned on both sides.
  - `analysis/fingerprint.json`'s `golden_targets._doc` still says the
    generator "must reproduce these"; it moves with the next fingerprint
    regeneration, which owes a bump anyway.

- **Nothing has been fitted for equity, perpetual or inverse.** A symbol
  configured as one is served the default tape wearing a different shape. The
  intake sequence is what makes a preset honest and none has been run. Note that
  MES is already a stated stopgap borrowing the MNQ fit, so this is not the only
  preset in borrowed clothes.

  The intake half, formerly a separate entry: candidate symbols for the missing
  session classes are a perp like ETHUSDT.P, a second CME future like MGC, and
  AAPL for cash-equity hours. The Databento GLBX corpus is on disk on
  `speilegg` under `/speilelg/databento`: about a year of `mbp-1`, `tbbo` and
  `bbo`, 46 days of `mbo` and `mbp-10`, and bars since 2010, for 63 CME
  parents; `analysis/tape-v2` indexes and reads it (see its README and
  `notes/synthetic-tape-e0.md`).
  Whether BTC and ETH genuinely differ enough to warrant different values is
  unsettled - the measured 2.8x dispersion across three crypto majors suggests
  so, and one month of one venue cannot settle it. The evidence asymmetry stays
  relevant to preset authors: BTC, ETH and SOL have trade-level archives while
  MNQ and MES had 15-second bars and nothing else, so a CME preset's cadence is
  derived arithmetic and its clustering comes from nowhere. Re-derive the
  asymmetry from the DBN bulk download now on disk before repeating it.

- **The lab's session frame carves a halt the exchange does not have.**
  `mogwai_lab::session` and the `subcontract` constants put a 15:15 to 15:30
  Chicago halt in every session and assert it is exactly fifteen minutes. The
  exchange's `status` feed for ES on 2026-08-18 shows four transitions and no
  halt; real MNQ prints through those minutes. The venue's MNQ calendar dropped
  it at tape protocol 31. The lab frame did not: its observed pass drops the
  real prints in that window as belonging to no usable session, and since 31
  the generated pass (`measure12a::generated`) drops generated prints there for
  symmetry, so every lab measurement excludes fifteen real minutes a session.
  Fixing the frame moves the `overnight` and `post_halt` segment boundary and
  every artifact keyed on it, which is the closed-arc deletion question above
  in another form; do it with that ruling, not before. `reference/corpus-
  formats.md` records the limit.

- **The activity cascade (tape protocols 32 and 33) leaves these owed.**
  The MNQ tape matches the real year on volume texture, level,
  minute-return sd, martingale behaviour, the largest moves per session
  and the reopen gap distribution (`notes/synthetic-tape-e0.md` has the
  tables), and since protocol 33 on the layer below the second: the
  sub-millisecond and hundred-millisecond clustering, the seconds inside
  a minute, the aggressor sign memory and the sweep's level structure
  (`notes/synthetic-tape-micro.md`, measured on the year's tbbo with
  `analysis/tape-v2` micro-stats). What is declared rather than fitted,
  or measured and left, in order of what a fill would meet first:
  - The spread dynamics and the per-parent price change are one item now,
    specced and prototyped: `notes/book-dynamics-spec.md` (sparred to
    consensus 2026-09-11) holds the consensus mechanism - a persistent
    discrete book with a stochastic spread state, effective depletion,
    minimal projection against the latent anchor, and the residual impact
    channel the fit selected - plus the prototype fit (`proto_book.py`,
    pooled score 0.157, open 0.158 untouched, Asia 0.220 on phase knobs)
    and the new real-side book targets `micro_stats.py` measures. Every
    gate runnable without the engine is closed: per-phase fits (pooled
    0.117, asia 0.165 over twenty-two targets, with the frozen ladder
    and the size-match channel), monthly holdouts, and the second spar's
    rulings (phase tables over an activity link, the frozen shared
    ladder, the positioned-source interface). What remains is the Rust
    transcription itself per the spec's wire contract and source-audit
    corrections, owing the tape bump, goldens, the minute gates on a
    composed walk, and the chart.
  - Inside a second the tape clusters at half the real strength at 10 ms
    and 100 ms (dispersion 1.65 and 1.9 against 2.1 and 3.5) while it
    matches the sub-millisecond share and the seconds inside a minute; the
    normalised gap's consecutive autocorrelation is 0.14 against 0.31, its
    tail runs long (p99 7.6 against 7.1), and the 10 s in 1 m dispersion
    is a quarter high; the visible symptom is 48 silent 15-second bars
    in a generated week's quiet hours where the real week has none, so
    the fast texture or the one-second kernel is a little too willing
    to go quiet. A fourth kernel between 10 ms and 100 ms and a
    shorter fast texture are the next things to try; the grids in
    `analysis/tape-v2/micro-grids/` show the scores.
  - The sweep's print-count mixture has the wrong shape: two-print parents
    are 5.2 percent against 6.3 real, three-print 2.2 against 1.2. The
    two-parameter geometric mixture cannot carry a fast-falling pmf; a
    direct pmf per child count would. The parent size's single-lot share
    is 0.57 against 0.61 and its p99 12 against 15, the declared size law.
  - The largest 20-minute move per session reads a tenth under real at
    every quantile while the 2-minute one matches: the open's sustained
    moves are slightly short. A weekend versus daily split of the real
    reopen gaps has not been measured either; the pooled gap matches.
  - The open's session-to-session spread is narrower than real at the
    owner's scale (`analysis/tape-v2/open15.py`, the first cash hour on
    15-second bars): the year's median 15-second bar runs 7.2 to 18.8
    points from the p10 to the p90 session and the tape's 8.7 to 15.9,
    travel 900 to 2400 against 1100 to 2000, while the medians, the p90
    bar, the largest bar and the variance ratios all agree. Twenty
    generated sessions against 270, so a 52-week seed is the check before
    the sigma level's spread is touched.
  - The `mbo` questions are still open: fills per level inside a sweep,
    queue depletion at the touch, and the 46 days of order-level data have
    not been read. The tbbo touch numbers stand in for now: a parent's
    size reaches the touch it hit 54 percent of the time and walks through
    it 8 percent, with a median touch of two to three contracts, none of
    which the constant three-by-three book models.
  - The corpus: speilegg, under `/speilelg/databento`, 2.4 TB indexed by
    `tape-v2 index`: for 63 CME parents (the equity index, rates, FX,
    energy, metals, ag and crypto futures), a year of `mbp-1`, `tbbo`,
    `bbo-1s` and `bbo-1m` from 2025-08-19; 46 days of `mbo` and `mbp-10`
    from 2026-07-20; `ohlcv-1s` through `ohlcv-1d`, `statistics`,
    `status` and `definition` back to 2010; and a top-up daemon adding
    each day. Every day file carries every parent, so a one-product read
    decodes the whole day (three seconds for a tbbo day). The
    `analysis/tape-v2` package runs there over ssh (its README) and
    `sync.py pull` brings an artifact back; the host has 12 cores and 62
    GB. The local `research/market-data/databento/mnqv/` copy is one
    product's `tbbo` and `mbp-1` only, a fixture for `mogwai_lab::stream`,
    not the corpus. The extracted MNQ prints and the month targets live on
    speilegg under `Claude/tape-v2/data/micro/`.
  - The day-to-day level autocorrelation (0.78 at one session, 0.48 at
    ten) is transcribed from the measurement but cannot be checked on
    four-week seeds; a 52-week seed's level series against the real one
    is the check.
  - ES has its envelope measured and no cascade fit; its residuals and
    price targets need the same two scripts run on its bars.
  - On a cascade preset `vol_scalar`, the hourly session arrays and the
    old walk's constants are inert but still required by the schema; an
    override of `vol_scalar` is refused, the arrays are not. Retiring them
    is part of the closed-arc ruling below.
  - The closed-arc 12a measurement reads a synthetic `VolTrace` from the
    cascade (no recursion, no rails); its numbers on MNQ describe the
    cascade's per-parent sigma, not a GARCH state.

- **ES has no preset and its envelope is measured.** The same E0 pass fitted
  the ES envelope (`analysis/tape-v2/data/profile/ES-real-envelope.json`);
  its shape differs from MNQ's, sharper open and a settlement spike three
  times larger relative to its close phase. A preset needs the rest of the
  intake sequence, not only L0.

- **The 86 MB and 57 MB build tax, and the dead protocol code.**
  `analysis/mnq-measure-12a.json` is 86,147,079 bytes and is `include_str!`d at
  six sites, three of them outside `cfg(test)`, so three copies are baked into
  the shipped binary. The three non-test sites are
  `mogwai-cli/src/ordered_counts.rs` (`run_with` and `run_with_rows`) and
  `mogwai-cli/src/count_curve.rs::reference`; the test-only three are in
  `mogwai-lab`'s `arrival_control.rs` and `arrival_screen.rs`.
  `analysis/mnq-arrival-screen.json` is 57,044,526 bytes and is parsed in full by
  `arrival_envelope_diagnostic.rs`'s
  `committed_screen_selects_the_twenty_a3_only_failures`, which is not ignored,
  so every `brokkr check` reads it.

  Both are terminal outputs of the closed 12b protocol. They cannot be removed
  without deciding the larger question they sit inside: roughly 25,000 lines
  across `mogwai-lab` and `mogwai-cli` are the compiled machinery of the closed
  arc (the arrival screen, control and envelope family, `measure12a`,
  `aggregate`, `stage_m` and its Tier 2 limb, `count_curve`, `ordered_counts`,
  `slow_geometry`, `tick_composition`, `select_windows`), and the binary still
  advertises them as supported subcommands.

  Owner call, deferred until v2's shape is known, since a successor may want some
  of the corpus-side machinery. Do not delete without a ruling. A split into a
  runtime read rather than `include_str!` was proposed and declined on the same
  grounds: it is a separate decision from the one being deferred, and taking it
  now prejudges nothing usefully.

- **The absolute-rate conflict, unverified.** The claim that the shipped arrival
  path carries a 5.5 to 7.0 percent absolute-rate conflict against the observed
  July month. It exists only as prose in `notes/tape-research-v1.md`; no test or
  artifact in the tree bears on it, `ARRIVAL_MEAN_CAL` is unchanged, and a
  Jensen-gap explanation was refuted in closed form. It also cannot name the
  decision a measurement would change, which is the standing bar for running one.
  Very likely moot under v2. Treat as unverified prose, not an established
  defect - it has been read as the latter more than once.

  The other two thirds of the original finding are closed and should not be
  re-filed from the old note: the `children_mean` clamp is repaired with the fix
  documented at the branch in `begin_event`, and the `ARRIVAL_MEAN_CAL` leak onto
  the integrated frame is gated by
  `the_arrival_mean_calibration_stays_off_the_integrated_frame`, with
  `GeneratedSource::active_mean_s` giving the calibrated side an observable so
  both halves are stated as exactly as each other.

- **Numerical stability in `AutoCorr`.**
  `crates/mogwai-lab/src/characterize/mod.rs`. Its `acf()` guards zero variance
  with `if var <= 0.0`, which catches zero and any negative residue but not a
  positive one, so a series constant at an irrational value (the fixture case is
  `abs(log return)` constant at ln2) can leave a tiny positive residue from
  `sumsq / n - mean * mean`, slip the guard, and return an ACF that came out of
  catastrophic cancellation rather than measurement. Both branches substitute a
  number where the honest answer is that the quantity is undefined for a constant
  series.

  Deliberately not fixed. `AutoCorr` also computes the F1 duration ACFs and is
  bit-exact against `analysis/cadence.json` (`duration_acf_lag1`
  0.32204142581620676, `duration_acf_lag5` 0.22388204486699373), the lineage the
  fingerprint's cadence half rests on. A fix returns an explicit unavailable
  rather than zeros, uses a relative rather than absolute variance floor, and
  probably Welford or two-pass accumulation - all of which move numbers, so the
  real work is the cadence-impact analysis and possibly a refit. Since a refit is
  exactly what v2 does anyway, fixing it there costs nothing extra; fixing it now
  buys a refit for a case no real corpus produces.

- **Whether the protocol-12b Stage A refinement pass should run at all.**
  Deferred by the owner 2026-08-09 rather than settled, so the frozen pass stands
  and the budgets were raised to fund it.

  For cutting: refinement is 29,200 s of the 35,526 s Stage A cost model, 82
  percent, and its entire product is a finer loss ordering over cells that Stage
  B then truncates to `STAGE_B_CELL_CAP = 24` per family. It cannot rescue a
  family whose coarse admissible region is empty, because it subdivides around
  that region's own boundary cells. And `SELECTION_INDIFFERENCE = 0.01` already
  declares losses inside that margin as not separating candidates, so a
  half-spacing lattice buys precision the selection is defined not to use.
  Cutting drops Stage A to about 6,326 s. Against: the selected point would sit
  on the coarse lattice, and nobody has shown the coarse spacing is fine enough
  for the mechanism to be found at all.

  Not the same question as `STAGE_B_CELL_CAP`, which earns its place: a Stage B
  cell is a full month-scale walk per seed at about 250 s, so an uncapped
  1,508-cell region genuinely is tens of hours. Changing `REFINEMENT_DEPTH` or
  `REFINEMENT_CELL_CAP` is a section 17 amendment against the contract of record.

- **The protocol-12b section 5.5 rescale contradicts the shipped preset
  convention.** That section freezes the negative control's re-centring as
  "rescale the 24 values to sum to 1, which the `SessionProfile` schema
  requires", and the schema requires no such thing: nothing in `config.rs` or
  `session.rs` enforces sum-to-one, and the shipped MNQ `intensity_hour` sums to
  23.862306, a mean-one curve. It moves no generated rate either way, since
  `SessionModulator::new` divides by an exposure-weighted normalizer so a common
  factor cancels at every instant. What it cost is readability, and it will cost
  the same again at any later reader comparing the two curves elementwise. Fixing
  the frozen sentence is a section 17 amendment through review, not an edit.

## Product types

What survived `notes/testnet.md`, the 2026-08-14 product-type plan, when it was
adjudicated against the two end-state documents on 2026-08-29. The nautilus
constraints it established are now `reference/nautilus.md`, verified against the
pin that file records, which the plan predated. What follows is only the work.

Most of that plan was dead weight and is recorded here once so it is not
re-derived. Its central claim - that nautilus's account model forces the venue
to split into `MOGWAI-SPOT`, `-PERP`, `-FUT` and `-EQ` - is false, and it had
declared north-star's "there is one venue across asset classes" retired on the
strength of it. The mechanism is real but local: `Cache::add_account` indexes
`venue_account` by issuer, so within one nautilus node a venue resolves to
exactly one account and therefore one account type. That index is a node's own
cache. Each agent runs its own node with its own account and one
single-instrument strategy, so a batch's agents hold accounts of mixed types
against one venue process and meet nowhere. `account_type` already sits on
`MogwaiExecClientConfig` per exec client. Nothing splits. The residue is a
consumer's node configuration choice: one account trading two settlement classes
at once must pick one account type for both, closed by using two accounts.

Also dead with it: the multi-account venue and user-owned venue process, both
landed and both already the glossary's server mode; the "instrument declaration"
as a unit deliberately named as not a preset, which north-star's preset entry
forecloses; and its four-product taxonomy, narrower than the glossary's six
classes.

- **What margin to publish when the declared basis has no nautilus rate.** An
  owner decision, not plumbing. The user declares `ConfiguredMargin` -
  `initial_per_contract`, `maintenance_per_contract` and a `basis` - and the
  venue enforces it. Nautilus computes its own independent requirement as
  notional times `margin_init` divided by leverage, so it is strictly a rate on
  notional. A `notional` basis converts exactly; the default `per_contract`
  basis is an exchange performance bond in settlement currency, does not scale
  with price, and has no rate that stays correct as the tape moves.

  Today `convert` publishes neither field, so both take nautilus's zero default
  and its pre-trade check requires no margin at all. The venue still enforces
  its own regime, so nothing is mis-accounted; what a strategy loses is the
  local denial, meeting a venue rejection instead. The fork is what to do per
  basis: publish the rate for `notional`, and for `per_contract` either keep
  publishing nothing and leave the check inert, or refuse the way `forex` does,
  loudly, on the grounds that a wrong number is invisible where an absence is
  not. Whichever way it lands, it is a wire change owing broadarrow a message,
  because their percent and cash sizers read the account. One constraint on
  the first branch, nautilus@0.70 (`RiskEngine::balance_free`): nautilus's
  margin check reads a missing balance row in the margin currency as zero free rather than skipping, so a
  published rate denies every position-increasing order on an account the venue
  has not yet reported a row for - the unfunded mode, until its first fill. A
  position-reducing order skips the margin check.

- **The remaining account-correctness rules are unaudited against the engine.**
  They are stated at `reference/nautilus.md`, and nothing in nautilus checks any
  of them, which is what makes them rules rather than observations. Rule 1 was
  re-audited on 2026-10-05 and is breached by futures settlement, the entry
  below. Rule 5 is the entry above. Rule 6, which margin model an account is
  configured with, is host-side configuration and no reading was taken on it.

- **Daily futures settlement double counts equity on a nautilus margin
  account.** An owner decision, found by the 0.65 sweep. `Engine::settle_read`
  credits the variation to the balance and resets the venue position's average
  price to the settlement price, which is what a real exchange does. Nautilus
  never sees the reset - variation margin has no carrier - so it keeps
  computing unrealized PnL from the original fill price, and
  `Portfolio::equity` counts every settlement since the last fill twice until
  the position closes. Live on MNQ and MES: margin equity is the balances
  total plus unrealized PnL from the position's own cost basis
  (nautilus@0.70, `Portfolio::equity` through `accumulate_margin_equity`),
  and its premium-mark and option-variation branches apply to premium and
  option instruments, never to a mogwai future. The fork: keep settlement as real
  venues do it and document the host-side correction, stop folding variation
  into the reported balance and report it as unrealized instead, or find a
  carrier that moves nautilus's cost basis, which the inbound channel does not
  have. The settlement `FillReport` 0.70 added (`is_settlement`, applied by
  `settle_position_report`) is not that carrier: it closes binary-option
  positions at a contract-expiration price and does nothing to a live future's
  cost basis (nautilus@0.70, `engine/settlement.rs`).

- **Venue-initiated fills never reach nautilus.** The adapter drops a fill for
  an order its mirror does not know, with a warning, so a venue liquidation or
  risk flatten (`LQ-` and `RISK-` orders) reaches a host only as an
  `AccountState` change. Nautilus's path for these is a `FillReport` with no
  matching local order, which the execution engine materializes as a
  reduce-only external order, and reduce-only is binding: the engine refuses to
  open or reopen a position from such a fill, so a venue-initiated fill that
  would build exposure cannot ride this path and needs its own reading.
  Startup reconciliation is stricter: a mass-status fill with no order report
  is materialized as an external order only when it carries a venue position
  id, and is otherwise dropped with a warning naming the venue order, so it is
  an order report with filled status in mass status that carries such a fill
  across a restart as itself. Routing under netting, read at nautilus@0.70
  (`ExecutionEngine::determine_netting_position_id`,
  `Cache::external_netting_position_id`): the materialized order belongs to the
  strategy that claimed the instrument (`Cache::external_order_claim`) or else
  to `EXTERNAL`, and an `EXTERNAL` fill lands on an account-scoped position,
  `<account_id>:<instrument_id>-EXTERNAL`, reusing a legacy
  `{instrument_id}-EXTERNAL` one where it matches and refusing to route (a
  warning, no position) when the destination is ambiguous. A strategy's own
  reduce-only order whose netting position is not open reduces a single
  opposite-side open `EXTERNAL` position instead. So a liquidation of a
  strategy's position reaches that strategy only through a claim; unclaimed,
  it is an `EXTERNAL` reduce-only order that finds no `EXTERNAL` position to
  reduce, which the engine refuses (`reject_reduce_only_position_open`).

  The delivery shape is part of the same work. Nautilus lets a client send an
  order status report and its real fills as one unit
  (`ExecutionReport::OrderWithFills`, reconciled by
  `reconcile_order_with_fills`): the real fills are applied first, keeping
  their trade ids and commissions, and only an uncovered residual is
  synthesized. For a venue that can name the order behind a liquidation or risk
  flatten, as this one can by its `LQ-` and `RISK-` ids, that is the form to
  build rather than a bare fill report, which materializes a market order with
  no provenance. Adopt it when this entry is worked, not as a separate item.

- **The adapter publishes no `InstrumentStatus` or `InstrumentClose`.** Halts
  and expiry are inert on a nautilus live node, apart from binary-option
  expiry, but the strategy is still owed the information. Whether the wire
  carries a halt or close the adapter could translate is the first question.

- **`ExecutionClient::calculate_commission` is not overridden.** Nautilus asks
  it for the commission on a fill that reconciliation infers rather than
  receives; the default answers none, so an inferred fill on a mogwai order
  carries no commission although the venue charged one.

- **Product economics have nowhere to land on the live path, and the venue's
  answer is undecided per class.** `reference/nautilus.md` states what the
  channel can carry: liquidation can work through venue-initiated fills (the
  adapter does not deliver them yet, entry above), funding
  survives only as an unattributed balance delta, expiry and halts inform the
  strategy and change nothing, and corporate actions have no carrier at all.
  What is owed here is per class, and only once an instrument of that class is
  actually served: a perpetual owes funding, a dated future owes a roll schedule
  and expiry settlement, an equity owes corporate actions. None is urgent under
  the 2026-08-26 ranking, and each is gated on the upstream items below being
  either landed or deliberately worked around.

## Venue and protocol

- **One ledger's boats do not share a simulated now.** Admission now holds a
  ledger to one speed and one placement start on every river, but each boat's
  clock is `delivery_clock(origin, placement wall instant, speed)`, so a
  river the account boards ten wall seconds after its first reads 1000 sim
  seconds behind at speed 100, and a hull that winds down and is re-placed
  starts again at run start. The owner's ruling (2026-12-01) that per-boat
  clocks never differ for one ledger is therefore not yet true, and against
  the glossary's Boat entry it also makes hull sharing measurable: a passenger
  joining a live hull reads its current time, one placing a fresh hull reads
  run start. Fixing it decides what a late boarder receives - joining the
  run's now mid-stream rather than replaying from run start - plus a fresh
  hull's cursor and sweep frontier, and what a named window (anchored at its
  own start) means for a late joiner. Owner decision first. Once landed, the
  per-river guards that exist because of the gap (expiry scoped by symbol,
  the live-bind rebase scoped by symbol, the forward-only policy day, the
  replaced-hull check in the sweeper) should be re-read; some become
  redundant. The glossary's Account entry ("one cadence per river") and
  Served symbol's refusal ground ("a second cadence on a river the account is
  already riding") still read per river against the account-wide ruling.

- **Funding and settlement are booked against the post-pass book.** A sweep
  pass applies its hits first and then funding and settlement at each instant
  the span crossed, so a position opened after a funding instant inside the
  pass is charged for it and one closed after it escapes; a command filled
  while the engine was unlocked for the tape walk does the same with no hit
  at all, and marking can liquidate before funding applies. The span is the
  sweep interval (100 simulated ms by default, floored at 5 wall ms, so 500
  simulated ms at speed 100) and longer when reads fail or the scheduler
  lags. A fix must recover the position and basis at each obligation's
  instant with a stated tie order, not merely sort the pass's own hits.

- **Peak-equity trailing drawdown misses breaches inside a pass.** The sweep
  judges policy on `PriceExtremes` (one high and one low per span), but the
  peak-equity floor moves with the running peak: a long seeing 90, 110, 100,
  120, 119 under an 8 allowance breaches at 100, while the low, the high and
  the close all clear; and `PriceSpan::in_time_order` puts the high first on
  a shared instant whatever the record order, which can invent a breach.
  Earlier prints are also valued against the post-pass book. Closing it means
  observing every print of the span in record order against the book as it
  stood at each print.

- **A print after a Day or GTD deadline can fill the order.** The trigger
  walk carries no expiry deadline and the sweep applies hits before
  `expire_orders`, so a hit landing after an order's Gtd instant or its
  session close, inside one pass, fills an order that should already have
  expired.

- **The first pass after a return reads from the boat's frontier, not the
  return.** A returned ledger is swept from the boat's `last_swept_ns`,
  which another ledger kept moving and which can predate the return by up to
  a pass, so funding, settlement and extremes from the frozen interval's
  tail reach it. The stale-batch half is closed (freeze generation and the
  pending return in the registry); this half needs the return instant on the
  returning river's clock as the evidence floor.

- **A completed run still finishes admissions and can lose its liquidation
  batch.** Completion now stops the accept loop, but an upgrade already past
  acceptance - in placement or in its tail - still claims, may reset or
  evict, and returns a 101 after a breach completed the run; and with an
  execution delay armed, the socket's completion branch aborts the exec pump
  before the terminating breach's liquidation batch leaves it, so the
  consumer sees `RunComplete` without the flatten. Needs post-completion
  mutation fenced at the mutation boundary and the terminating batch ordered
  before the terminal frame.

- **No test drives a run ended by a terminating breach through to a stopped
  listener.** The sweep decision is unit-tested (`Run::complete_if_sole`) and
  the deadline and signal shutdowns have socket tests in the cli completion
  suite, but nothing exercises the path that closed the listener-stays-up
  defect: a breach completing a sole-ledger run with no declared duration,
  the accept loop stopping, open sockets receiving `RunComplete`, the process
  exiting zero, and a fault during that drain still exiting nonzero. The fix
  is held only by reading. Wants a socket test beside the existing completion
  tests, bite-checked by reverting the shutdown's wake on the completion watch.

- **The position cap compares against a rounded projection.**
  `Engine::projected_qty` sums exactly and converts once, but the venue's cap
  check (`http.rs`, strict `>`) compares the converted value. Quantities on a
  fine size grid can need more than the 96-bit mantissa well inside the range
  (two legs of 4e20 plus 1e-8 round back to 8e20), so an order one grid step
  over the cap is admitted with no warning. Closing it means handing the venue
  an exact comparison (the accumulator or a `compare_to(cap)`), not a
  `Decimal`. The equity short and borrow checks that subtract `net_position`
  from worst-case leaves have the same shape.

- **The order-hold cache rounds through add and subtract.** `order_holds` is
  maintained incrementally with `add_clamped` and `saturating_sub`, so a hold
  whose contribution was rounded away on the way in is subtracted in full on
  the way out, and the cache drifts from a fresh fold by the rounding. It is
  deterministic (book order), and the debug reconcile would catch it only at
  the exact boundary. `free_balance` and the snapshot both start from the
  cache, so neither is exact while it is not. Storing the per-currency holds
  as `ExactSum` would close it.

- **Funding and swap silently drop a payment they cannot compute.**
  `Engine::apply_funding` skips a row whose notional or payment overflows
  `Decimal`, with no `warn_saturated`, unlike every other ledger clamp. The
  account is then credited or debited without that row.

- **Saturation is only a process log line.** Every clamped ledger figure,
  including a margin breach verdict reached over a clamped term, warns once
  per key through `tracing`, and the run carries on and emits ordinary fills
  and liquidations. A consumer reading only the run's results cannot tell a
  run whose ledger saturated from one that did not, so a false liquidation can
  read as a real margin event. Wants a validity signal on the evidence surface
  (an account-state flag or a run-completion field). A three-valued breach
  verdict that holds an indeterminate reading out of liquidation was sparred
  and refused for this landing: a sound one needs the restriction enforced on
  resting fills, modifies and settlement, which is a policy design.

- **One residual divergence between the boat implementation and the glossary's
  Boat entry.** The two concrete divergences the cold review raised landed on
  2026-08-27: the owner discriminator left the boat key, so identical named
  placements share one hull across accounts, and the window end moved to the
  passenger - the hull runs unbounded and each passenger's writer cuts its own
  delivery at its own `window_end_ns`, exactly as a duration works. What
  remains is the literal reading of "passengers asking for the same river and
  the same speed share one boat": named windows at different starts still
  place separate hulls, because the boat carries one `SimClock` anchored at
  its placement start. Satisfying the sentence outright means a hull that
  caches and publishes river data while each passenger owns its clock
  projection, delivery frontier, history cutoff and completion - a larger
  clock/view refactor, sketched in the 2026-08-27 spar, and not urgent by the
  2026-08-26 ruling. The analysis behind the window itself is settled: a named
  window is a placement and not a river, provably, because the window never
  enters `RiverKey`.

- **Venue-native quote quantity.** A quote-denominated order (`quote_quantity =
  true` on a non-inverse: a 10,000 USDT buy) is refused in the adapter's
  `wire_submit` today, because the wire's `SubmitOrder.quantity` is base units
  with no denomination flag; see `refuse_unrepresentable_quote_quantity` and
  `docs/adapter-lifecycle.md`. The north star's complete-surface clause owes the
  real thing: a wire denomination, the engine converting the quantity to base
  units the way nautilus's simulated matching engine does (a priced order at its
  stated price on submission, a market-style order at fill, then clearing the
  flag with an `OrderUpdated` carrying the base quantity), and the adapter emitting that update so nautilus's order stops
  being quote-denominated. The forks to settle first: whether a resting limit
  converts once at its price or per fill, what a quantity amend means on a
  still-quote order, how the mirror and venue-truth reports carry the
  denomination, and which havoc divergences apply to the conversion ack.
  Binance spot serves it on market orders only and IB on buys only; the venue
  answers to the surface an exchange lists, not to either.

- **Command correlation on the wire.** Nautilus retires a pending modify
  or cancel by the answer's `causation_id` (nautilus@0.70, order FSM
  `command_refused`, live manager `observe_order_event`); an answer without one clears every pending
  command of its kind and the order's whole inflight check, so a sibling
  command whose own answer is then lost to havoc loses inflight recovery. The
  adapter can only stamp the id on its own transport refusals (landed, see
  `reference/nautilus.md` rule 10). The fix: an optional command id on the
  wire `Cancel` and `Modify`, echoed by the venue on the direct answer to that
  command only (its `OrderUpdated`, `OrderModifyRejected`,
  `OrderCancelRejected`, and the admission refusal subject), never on an
  unsolicited update such as a contingent sibling shrink, a parent release or a
  trailing activation, and never guessed by the adapter - a wrong id leaves an
  order stranded in a pending status. The witnesses owed with it: a refusal
  that preserves another pending command, and a late refusal that preserves a
  newer command after its own pending entry was cleared.

- **Cancel-all.** `cancel_all_orders` is unimplemented in the adapter; nautilus
  logs it and nothing reaches the venue (`Strategy::cancel_all_orders` with
  `strategy_only = false` hits it). Fanning out over the adapter's mirror was
  refused: the mirror holds only this client's submissions, not venue truth.
  Owed: a venue-side cancel-all command scoped by account, instrument and
  side, with its selection point defined at venue processing.

## Engine

- **Trailing-stop fidelity is pass-granular, by documented design - open only
  if finer trailing ever earns its cost.** Two consequences of
  `ratchet_trailing_stops` running once per sweep pass against whole-span
  extremes, both examined and accepted during the 2026-09-10 trailing
  activation landing (sparred with codex, who withdrew a chronological-replay
  demand after conceding the limit predates activation and is uniform across
  armed trails): (a) a print later in a pass than the trigger the same pass's
  ratchet just advanced is never re-checked against the new trigger - the
  ratchet's own comment states the rule, a span walked against the old trigger
  says nothing about the new one - so a trail can survive an intra-pass
  spike-then-touch sequence a per-tick venue would have stopped out on; (b) a
  trail accepted or released mid-pass ratchets against extremes that include
  prints from before it existed (activation is exempt: `skip_next_ratchet`
  sits a freshly armed trail out of the pass whose extremes straddle its
  arming). Closing either means per-order span windows on the extremes - the
  sweeper would carry per-order high/low segmented at acceptance, release and
  ratchet instants instead of one pair per symbol - and a re-check of the
  post-ratchet remainder of the span. Priced as not worth it while the sweep
  cadence keeps passes short; a consumer-visible parity mismatch against a
  per-tick shadow trail on exactly the spikes is the symptom that would reopen
  it, and `docs/oms-types.md` already warns shadow implementations about the
  extremes-versus-marks half of this.

- **The per-pass trailing ratchet is silent on the wire - an owner decision,
  not yet ruled.** `ratchet_trailing_stops` moves a trail's trigger, a
  `TrailingStopLimit`'s limit and its hold, and emits no `OrderUpdated`; only
  activation speaks (`on_activate`'s doc says the ratchet "stays silent, as it
  always has", which describes the behaviour rather than ruling on it). Since
  2026-10-05 a ratchet that moves a hold does publish the ledger through the
  pass's `AccountState`, so the funds side is closed; what stays silent is the
  order itself. Consequence: nautilus' cached trigger freezes at the activation
  seed (or the stated trigger) while the venue's moves on, until the execution
  manager's open-order reconciliation sees the drift and synthesizes an
  `OrderUpdated`. A strategy reading `order.trigger_price()` for its own logic
  reads a stale level in between. Real venues differ - most do not push a
  ratchet - so silence is defensible as realism, and an update per improving
  pass is defensible as the venue telling the truth about its own book; the
  volume is at most one frame per trail per pass. The choice is which of the
  two this venue models. Recommendation: emit, because the adapter already
  routes `OrderUpdated` and reconciliation-as-correction is slower and harder
  to reason about than the venue stating it; a quiet-ratchet havoc divergence
  could restore the realistic silence on demand. Whichever is ruled gets
  recorded at `ratchet_trailing_stops`.

- **The engine does not round a trailing trigger to the price grid - an owner
  decision, found by the 0.66 sweep.** Submit and amend refuse a stated price,
  trigger or activation that is off the instrument's price increment, but
  `ratchet_trailing_stops` sets the candidate trigger to the followed extreme
  less (or plus) `trail_offset` with no rounding and nothing checks the offset
  against the grid, so an off-grid `trail_offset` leaves the trigger, and a
  `TrailingStopLimit`'s derived limit, between two ticks. Nautilus 0.66 rounds
  its own trailing prices onto the increment (upstream #5241, trailing stop
  prices falling between price increments), so the trigger nautilus computes for
  the same trail and the one this venue reports on `OrderUpdated` can differ.
  Real exchanges quote triggers on the grid. The fork is whether the engine
  rounds the ratcheted trigger (and in which direction), refuses an off-grid
  `trail_offset` and `limit_offset` at submit as it refuses an off-grid price,
  or leaves it and says so in `docs/oms-types.md`. Whichever is ruled gets
  recorded at `ratchet_trailing_stops`.

- **Trade bust is a divergence nobody has built.** 0.66 nautilus can void a
  fill after it was applied (`OrderFillVoided`, an order status of voided, and
  position and commission unwinding keyed on the voided quantity), which is
  exactly what an exchange does when it busts a trade. The havoc set has
  duplicate, dropped and delayed fills but nothing that takes a fill back, so
  no run exercises a strategy's handling of a position that changes under it
  after the fact. Work, not a decision: a `BustFill` divergence that emits the
  void for a named earlier fill and restates the account, plus a reading of
  what the engine's own book and ledger must do (a bust is a venue event, not
  a cancel, and must reverse the fill's cash and position effect). Needs the
  void's consequences on netting and hedging positions read in the execution
  engine before the wire shape is chosen. Read at 0.68 for the wire shape:
  an adapter-emitted `OrderFillVoided` must name a fill nautilus already
  applied (trade id, side, price and quantity must match) and carries a
  correction id plus cumulative voided quantity and commission, so the wire
  void needs the original fill's economics or the adapter must keep them. The
  other route is an order status report, and it splits by status
  (nautilus@0.70, `generate_reconciliation_order_events` against
  `generate_reconciliation_order_snapshot_events`): a lower `filled_qty` on a
  working or filled status voids fills only in an authoritative snapshot (mass
  status) and is ignored with a warning on a streamed report, while a `Voided`
  status voids the retained fills down to the report's `filled_qty` on any
  path, a streamed `reconcile_order_status_report` included. So a mid-run bust
  can ride a report, but only as one that ends the order `Voided`, which suits
  a bust of a finished order and not one of a still-working one.

- A zero-price fill is still warned about and booked by `warn_zero_px`, so a
  position can carry `mark_px == 0` if the tape produces one.
  `position_unrealized_checked`'s zero answer is the backstop for exactly that
  case. Refusing at the fill was considered and rejected in the 2026-08-20
  ruling, because by then the tape has already produced the print and aborting
  the serving path over it is the one thing no venue does. Open only as a
  known-covered case.

## Adapter

- **Mass status is acquired by bracketing, so it can starve.** A failed mass
  status aborts `LiveNode` startup (nautilus@0.70), and
  `mass_status_bracket` fails after eight attempts in which fills kept
  booking - resting orders filling at boot, or a co-tenant connection on the
  same account trading through the window, can do that with no havoc armed.
  The structural fix is one venue-side snapshot: a wire query whose single
  answer carries open orders, the fill history and positions read under one
  engine borrow, returned over the same havoc-able socket so delivery stays
  perturbable. That needs a protocol message, an engine read and the adapter
  swapping the bracket for it. Until then a starved bracket is a boot failure,
  named in its error.

- **Nautilus has no instrument type for mogwai's leveraged Forex class.** On
  this side the symptom was silent publication as `CurrencyPair`: that type is
  spot/cash, so it discarded the marked-position settlement model, rollover,
  swaps, pip and point conventions, and originally the contract multiplier.
  Nautilus would need to ship a distinct leveraged-FX instrument whose notional
  and P&L use the multiplier and whose account model can represent daily swap
  settlement. An info-bag workaround of the kind `equity` uses for
  `mogwai_borrowable` does not close it: nautilus computes notional itself, at
  an implicit multiplier of 1, so a preserved multiplier in `Params` would sit
  beside a wrong number rather than correcting it.

  What was done instead: `convert::instrument_any` refuses the `forex` class
  with a named error rather than flattening it onto `CurrencyPair`. Its one
  production caller is `instrument_any_or_warn`, so the observable behaviour is
  a `warn` naming the symbol and the reason, and the instrument is absent from
  nautilus's cache - which makes a host refuse every bar for that symbol. That
  is loud and wrong-shaped rather than quiet and wrong-valued.

  What remains wrong, and is merely disclosed: a mogwai venue serving a `forex`
  instrument is unusable from a nautilus host. The venue, the config surface and
  the native protocol all still support the class; only this adapter cannot
  carry it. It becomes available the day nautilus ships that instrument shape,
  and the fix at that point is a new arm in `instrument_any`, not a change to
  the venue.

- **Nautilus's own `MarketToLimit` constructor cannot express the mogwai
  wire's market-to-limit.** The two models disagree about who names the limit:
  nautilus's `MarketToLimitOrder::new_checked` builds its `OrderInitialized`
  with `price: None` and a comment saying the price is determined on fill,
  while `mogwai_protocol::validate_submit_order` requires a `MarketToLimit`
  submit to carry a price, because on this venue the limit the remainder rests
  at is the consumer's to state. So a factory-built market-to-limit is refused
  at `SubmitPhase::PreStamp` - the refusal lands locally as an `OrderDenied`
  before any event is emitted. The workaround is host-side: set `price` on the
  `OrderInitialized` by hand before `SubmitOrder::new`, which for this one type
  is the contract rather than a defect (documented in
  `docs/adapter-lifecycle.md`). Closing it properly is a cross-repository
  question: either nautilus grows a stated-limit form of the type, or the
  adapter would need a limit it cannot invent - it has no reading to price one
  from, and guessing would name the number the venue exists to own.

  The pin this entry asked for already exists, and the ask is withdrawn
  2026-08-27. `unsupported_init_shapes_are_refused_before_submitted` in
  `adapter_smoke.rs` builds a market-to-limit exactly as nautilus' factory does
  - order type set, price and both trigger fields cleared - submits it, and
  requires the error to name both "malformed for MOGWAI" and "MarketToLimit
  order must carry a price", then asserts no execution event was emitted, which
  is the before-any-event half of the claim. It landed in `e908ee1` on
  2026-08-26, and the entry was not updated to notice.

  Worth knowing why it stayed invisible to a reader who looked: `adapter_smoke`
  is one of the four socket-backed binaries that plain `brokkr check` does not
  run, so the pin is real but only executes under `brokkr check --gate`. A
  search of test names would have found it; a green check never mentions it.

  What remains open is only the cross-repository question above, which no test
  in this tree can close.

- **Cancel reasons never reach nautilus, and 0.64 can now carry them.**
  `OrderCanceled::new` gained a `reason` at 0.64 and reconciliation passes a
  report's `cancel_reason` through into it. The engine computes a reason for a
  market remainder ("insufficient displayed depth") in `mogwai-engine`'s
  `orders.rs` and only logs it: `VenueMessage::OrderCanceled` has no reason
  field, the adapter passes `None`, and its status reports never set
  `cancel_reason`. So the consumer-facing sentence below, that a market order
  "cancels the remainder with reason", describes a log line rather than
  anything a host can read. Carrying it is a protocol change.

- **The adapter's default `account_type` misreads two of the venue's
  shapes, silently.** Found by the 0.65 sweep; the consumer-facing account is
  in `docs/oms-types.md` and `docs/config.md`. `MogwaiExecClientConfig`
  defaults to `Cash`. Under it a future is valued at full notional on top of a
  balance that never paid it, a negative venue balance freezes the nautilus
  account, and the venue's unfunded mode has every opening buy denied by
  nautilus's risk engine before it is sent (nautilus@0.70, the risk engine's
  `balance_free` reads a missing balance row as zero). The
  adapter knows both halves at connect time - its own account type and every
  instrument's class, and whether the first account snapshot carries any balance row - so it could
  warn or refuse at the pairing rather than leave it to a doc paragraph. The
  open question is which, and whether the default itself should follow the
  served class; an owner decision, and a consumer-visible change either way.

- **Week, Month and Year bars are refused, and 0.66 ships the calendar math the
  refusal said was missing.** The adapter's bar fold is epoch-anchored and
  refuses these aggregations by name, because folding them on fixed 7-day and
  30-day lengths would produce blocks that are neither weeks nor months. The
  public `get_time_bar_bounds` in nautilus's model crate now returns the
  previous, current and next boundary for a bar type in a stated time zone,
  following local calendar boundaries for day and longer periods, with
  gaps and folds resolved. An owner decision whether the refusal should go: the
  fold could take its boundaries from that function instead of its own epoch
  arithmetic, at the price of choosing the time zone and week origin the venue
  means (the exchange-local zone of the instrument is the likely answer), which
  `docs/config.md` would then state. The refusal is loud and named, so leaving
  it costs a host a clear error and nothing silent; low priority.

- **A post-only rejection never sets nautilus's `due_post_only`.** Found by
  the 0.66 sweep. `OrderRejected` carries the flag, and the adapter always
  passes false, because the wire cannot say why an order was refused:
  `VenueMessage::OrderRejected` holds only the order id, a free-text reason and
  a timestamp, and the engine's post-only refusal is the reason string "post-only
  order would take liquidity" at three sites in `orders.rs`. Deriving the flag
  from the order's own `post_only` would be wrong, since any other refusal of a
  post-only order would trip it, and parsing the reason text is ruled out.
  Closing it is a protocol change: a structured field on the wire reject, set by
  the engine, copied by the adapter into its existing `OrderRejected::new` call.

- **`allows_reconciliation_overfill` is left at nautilus's default of false.
  Not recommended to change.** Re-read at nautilus@0.70: the hook is consulted
  only through `raised_order_for_reconciliation_overfill`, on the fill-report
  path (`reconcile_fill_report`, fill history and mass status), and never for
  an already filled order, a fill-report order or a trade id the order holds;
  live `OrderFilled` events go through `check_overfill`, which never reads it.
  The 0.70 reconciliation fixes (#5874 purged-order double count, #5879 a
  lower-quantity `Filled` report) do not touch it. Duplicate fills, including
  `DuplicateNextFill`, are caught by trade id before any quantity check
  (`validate_fill_for_order`), and a partial fill never exceeds the venue's own quantity. The one real
  overfill is a modify the venue applied while its `OrderUpdated` was dropped
  or delayed by havoc, which leaves nautilus's local quantity too low. A blanket
  true would hide a genuine overfill defect, which is the signal the havoc
  tests exist to raise. If it is ever wanted, the shape is true only when the
  mirror's venue-side quantity covers the raised total.

- **Cancel and modify rejections for finished orders may be refused by
  nautilus. Speculative, unconfirmed.** The venue sends `OrderCancelRejected`
  for a target already filled, canceled or expired, and the adapter forwards it
  without reading the mirror's status. The order state machine accepts
  `CancelRejected` and `ModifyRejected` only from live statuses (nautilus@0.70,
  `OrderStatus::transition`, pinned upstream by
  `test_cancel_rejected_transition_matrix`), so on a
  terminal order it would refuse the transition. The expected effect is a
  logged invalid transition and nothing else, but nobody has observed it. A
  filter in the adapter would change what a host sees, so it is an owner
  decision, and a socket test should show the effect before one is written.

- **A degraded account snapshot may reset nautilus's per-instrument locks.
  Speculative, unverified.** The adapter sends every `AccountState` with
  `reported = true`, including one that dropped a balance row. Read but not
  exercised: `CashAccount::apply` clears its per-instrument locks when the
  state is reported and carries any balances, so a partial snapshot could
  clear locks for currencies it did not carry. Margin rows dropped on an
  unrepresentable amount have no repair counterpart to the one balance rows
  have in `balance_row`. Both want a test before any change.

- **Queued predecessor account events are detected after they apply, not
  prevented.** Events a dropped predecessor client (or a retired generation)
  had queued can apply after `connect`'s cache read; `connect` now checks the
  effect once its pull has applied (`check_applied_account`) and fails
  retryably, but the host has briefly held the stale rows, and a wrong-typed
  row created by such an event has already had the pull applied through it.
  Prevention needs an acknowledged barrier on the host's connect-time
  dispatch path; nothing on the exec channel round-trips without mutating the
  account. An upstream ask, if anyone needs it closed.

- **A dropped margin row cannot be kept at its previous value.** A margin
  account replaces both maps on any non-empty state, so an unrepresentable
  margin contribution is absent afterwards (now stated in
  `reference/nautilus.md`). Keeping it needs a verified per-ledger baseline of
  what the host holds; a per-client mirror of forwarded rows is not one (a
  fresh client inherits rows it never forwarded).

- **The unpoliced `GET /account` valuation picks its denomination by held
  currency, not by coverage.** The block is now omitted rather than zeroed
  when no currency is chosen or valuation fails, but: a spot account holding
  USDT and BTC is omitted although the engine can value the BTC in USDT; an
  explicit policy currency can yield a partial valuation, since
  `valuation_in` skips positions settling elsewhere; a flat account with zero
  cash is omitted rather than valued at zero; and an unpoliced ledger opened
  with mixed balances anchors `peak_equity` and `day_open_equity` on a
  mixed-unit sum (`opening_equity` in `run.rs`), which `preview_state` then
  publishes beside a single-currency equity.

- **The adapter synthesizes a terminal rejection for a write it cannot prove
  undelivered.** A receipt can outlive writer teardown after the bytes reached
  the venue, and `report_undelivered_command` then rejects an `Initialized` or
  `Submitted` order whose acceptance has not yet reached the mirror. Nautilus's
  order state machine has no transition out of `Rejected`, so the venue's late
  acceptance or fill is refused. Neither nautilus retention hook intercepts a
  terminal event the adapter emits, so a host that configured
  `RetainUnresolved` to keep ambiguous submissions open gets it anyway. The
  doc on `RejectOrigin` already calls the belief a guess. The fix would reserve the rejection for a provably pre-send failure
  and leave an ambiguous write in flight for the host's recovery policy, which
  moves the user-facing promise in `docs/adapter-lifecycle.md` that an order
  never sits in `Submitted` forever because its socket dropped; that promise
  makes it an owner decision.

- **A free-balance reservation may outlive an order whose ack never reaches
  nautilus. Speculative.** The risk engine holds a reservation for every
  approved order until the cache shows it open or closed, or merely in flight
  on a wallet account (nautilus@0.70, `Reservation::is_released`); on a
  margin or plain cash account a submitted order with no ack keeps it. The mirror drops an
  unknown-order rejection with only a warning, so an order whose `OrderAccepted`
  or `OrderRejected` is lost on the way to nautilus could keep its reservation,
  and every later buy on that account would see less free balance. Whether the
  adapter can produce that state, rather than havoc producing it deliberately,
  is the open question.

- **Optional 0.66 surfaces the adapter does not use. Not recommended without a
  reason.** `nautilus_common::clients::execution::generate_mass_status` is a
  free function that composes mass status on a caller-supplied clock; the
  adapter's own override could call it on the simulated clock instead of
  composing the reports itself - though not as a pure refactor: it asks for
  every order report in the lookback and bounds fills by it, where the
  override takes open orders only and every fill of an open order (the
  override's doc comment carries why). All three surfaces still exist at
  nautilus@0.70 (`clients::execution::generate_mass_status`,
  `ExecutionEventEmitter`'s `try_send_*`). `EventEmitter::try_send_account_state` and
  `try_send_order_event` report a failed send where the plain forms only warn,
  but the retained-sender witness already covers sender liveness. The report
  generators' `*_task` variants need nothing: when one returns `None` nautilus
  falls back to the inline generators the adapter overrides.

- **`MogwaiClock` cancels a replaced timer silently.** nautilus's
  `replace_existing_timer` (nautilus@0.70) logs a "Timer replaced" warning and skips
  cancelling one that has already expired; ours cancels without a word. Minor,
  and recorded only so the parity claims in `clock.rs` are read with it in
  mind.

- **The schedule-timer tests in `clock.rs` wait on wall time. Speculative flake
  risk.** They use 50 ms margins so a slow debug build does not push a first
  deadline into the past, and under heavy load they could still miss. None has
  flaked yet. A socket-backed test driving a real `CalendarSchedule` end to end
  would be the stronger check, at the price of a `jiff` dev-dependency; the
  unit tests use test-local schedules to avoid it.

- `HavocSpec.data` was resolved and needs no entry: `config.rs`'s
  `validate_havoc` refuses the field outright with a named error telling the
  operator to use the offline `gen` command or configure the venue's river, and a
  test pins the refusal text. Recorded here only because the "may be arming a
  field nothing consumes" claim outlived its fix twice.

## Tests and tooling

- **`arrival_screen_layer1_reproduces_the_committed_12a_generated_blocks`
  is red under the gate.** Seed 1's shipped `EventMarkov { switch_rate: 0.1 }`
  projection refuses with `projected_child_inside_closed_halt_segment`, at
  tape 37, 38 and 39 alike, so before the block comparison against
  `analysis/mnq-measure-12a.json` (regenerated 2026-08-06) is reached. Two
  questions, in order: whether the refusal is a projection defect, a
  child placed into a halt the generator would never print into, or a
  realization that legitimately reaches one; and then whether the committed
  generated blocks are owed a regeneration under the current tape.

- **`mogwai arrival-control` cannot complete against the shipped MNQ
  preset.** Its corrected arm re-centres `session.intensity_hour`, but the
  preset's calendar carries an activity envelope, which replaces the hourly
  session curves, so profile resolution refuses the override as inert and
  the run stops at the first test seed. The arm either retargets the
  envelope or is retired for envelope-bearing presets; that is owed an
  owner ruling. Until then
  `arrival_control_refuses_a_tree_that_changed_during_the_run`
  (`mogwai-cli`) fails with the inert refusal, because its mid-run hook sits
  after the test walks it can no longer reach.

- **Nothing here runs an order through nautilus's risk engine.** The adapter
  tests call `ExecutionClient` methods directly, and no crate builds a
  `RiskEngine`, `Trader` or `LiveNode`. So the 0.65 change that made the risk
  engine deny what it cannot fund-check - the cash-account unfunded denial, the
  trailing stop with no price, the modify that now runs the full check - landed
  with every test green and was found only by reading, and the 0.66 change that
  counts approved-but-unaccepted orders against free balance was found the same
  way. A lane that submits through a real risk engine against the venue, for
  each account type and funding mode the docs promise, would turn the next such change into a
  failure. It is also the only thing that would pin the `reference/nautilus.md`
  claims a pin bump keeps moving.

- **Two timing sites remain deliberately blocked.** `serving.rs`'s
  market-reading gate spaces attempts 500 ms apart, and that spacing is the
  assertion's measured flake margin. `data_client_transport.rs`'s segmented-head
  test waits 20 ms for the reader to consume its first segment, and no seam
  exposes that condition. Neither duration can move without changing the test or
  adding the missing seam.

- **A budget-carrying test cannot be routed into the `timing` sweep
  automatically, and the fix is a brokkr-level feature.** `brokkr.toml` states
  the policy - a latency assertion is `#[ignore]`d at the source, listed in the
  gate's `skip`, and named in the `timing` sweep's `only` - and the tool enforces
  it in one direction: an `only` entry the gate does not skip is an orphaned
  pair, and a filter matching nothing is dead. The converse, that every
  budget-carrying test appears in some `only`, is not a syntactic property, so a
  plain `#[test]` asserting 50 ms in the parallel dev lane is admitted silently.

  The crude mechanization was checked rather than assumed away and does not work:
  a scan for `Duration::from_` inside an `assert!` would flag the eighteen poll
  intervals and six negative-observation windows above, so it would fire on
  twenty-four correct sites to catch one wrong one, get suppressed on its first
  run, and then mean nothing.

  What would change it is a marker at the source rather than a scan of it: a
  budget-carrying test declaring itself, so the tool has something to enumerate
  instead of something to guess. That is a brokkr feature and a new convention;
  mogwai's side is only adopting it once brokkr can enumerate it.

- **The fixes kept from the ride-bound chain have no test that fails without
  them.** Nothing drives `OrderOutcome::Revoked` from a real command (the only
  mention in tests is a name in a panic helper), nothing exercises
  `holds_connection` on the resume and post-resume capture gates, nothing drives
  the sweeper's replaced-hull check (a hull wound down and re-placed under one
  key between two passes), and the terminating flatten's final `AccountState`
  append is not asserted by the sweep policy tests, which check the verdict and
  the lock only. Each wants a regression test bite-checked by reverting its
  guard as a text edit.

## Documentation

- **`docs/havoc.md` does not say where a duplicated fill lands on a nautilus
  host.** The execution engine republishes every fill it declines on
  `events.order_fill_declined.{instrument_id}` (nautilus@0.70,
  `handle_event_with_position_application`), and a `DuplicateNextFill` copy is
  declined as a duplicate trade id (`validate_fill_for_order`), so a host can
  subscribe and observe the divergence rather than infer it from a log line.
  The `DuplicateNextFill` row should say so, after a run confirms the copy
  arrives on that topic rather than being dropped earlier in the adapter. Since
  0.70 canonical callbacks run after publishing and a handler can read a cache
  already holding later events, so the row should also tell a subscriber to
  read the declined event's payload, not the order's cached state, for what
  was declined.

- **`docs/havoc.md` was patched rather than rewritten** and wants the same
  headings-then-split treatment `reference/architecture.md` got - step one
  landed 2026-08-26 and step two split it into five part files on 2026-08-27,
  byte-for-byte under a coverage assertion, with the map left at
  `architecture.md`.

- **Three stale or misplaced statements around the boat and the eviction-reconnect
  test.** `reference/architecture-delivery.md` lists `published_ns` among a
  boat's per-river state, but no such field exists in the code (the boat holds
  its clock, tape, `last_swept_ns`, sweep-pass counter, reading memo, extremes
  and volatility window, so the list is also incomplete); the same file says
  "the account counts its passengers per boat", which the connection registry
  replaced with a per-connection ride, and that sentence sits on one over-long
  line; and in `run.rs` the doc block describing the eviction-reconnect frontier
  stall (ending "The frontier is the thing itself") is stacked above
  `accept_resting`, so that helper carries two unrelated doc blocks and
  `an_eviction_reconnect_rebases_a_frontier_from_the_departed_cursor` has none.
  Reword the first two so no list or count is hard-coded, and move the third
  block onto its test.

## Infrastructure

- **The CLA check is not yet a required status check.** cla-assistant.io is wired
  up and its webhook delivers, but nothing blocks an unsigned merge until a
  repository ruleset requires the check by name.

  The trap: an owner-authored PR produces no status at all, since the CLA assigns
  copyright to the owner and the bot correctly has nothing to ask, which means
  the check cannot be picked from the suggestion list and cannot be validated
  against a real run. Type the context name in by hand and leave the rule in
  evaluate mode until an outside PR confirms it, because a required check that
  never reports blocks every merge with no visible cause.

  Not a code change - repository settings, owner-only.

---

# Owed by other repositories

Nothing below can be fixed from this tree. Kept so the ledger is complete.

## Wanted upstream nautilus_trader PRs

Moved to `notes/nautilus.md`, which is re-read at every nautilus bump rather
than with the daily backlog.

## Owed by us to broadarrow: one message, unsent

The framing here was wrong and is corrected 2026-08-27. "Nobody has written it"
was false: broadarrow's `reference/mogwai.md` tracks this repository's landings
by commit and date, and spot-checking it found `OrderExpired`, the USD equity
default with its `[balances]` currency edge, and the per-account divergence
scope all already recorded there - the last one dated and cited to `50e5c2d`.
They consume this tree continuously through the synced snapshot and through
direct exchanges, so most of what accumulated here as undelivered news had in
fact been delivered, and the section was bookkeeping debt rather than a backlog.

Worse, an entry was not merely stale but false - the paired adapter configs,
below, announce a breaking change that does not exist in this tree. So the
standing rule for this section: an entry is verified against the code before it
is sent, not just written down when a change is planned. A consumer restructuring
a call site against a boundary we never built pays for our bookkeeping, and this
list is read as authoritative precisely because it is written by the side that
made the changes.

What remains genuinely undelivered, per the same check, is small. Their doc has
no trace of the divergence request envelope, which the entry below now explains
does not bite them anyway.

One caveat on the method, which they supplied and which weakens some of the
conclusions below. Several entries are marked delivered on the evidence that
their `reference/mogwai.md` already records the fact. That doc is cited from
their code the way ours is, but they audited it in the same pass and found
three stale entries, one of which had inverted a capability outright. So "it is
in their doc" establishes that somebody wrote it down, not that it is currently
true there. Where an entry below rests on their prose rather than on our code,
the delivery claim is only as good as the paragraph it read, and the paragraphs
read for this audit were detailed and current rather than skeletal - which is
weak evidence and should be treated as such. A compiler probe settles a public
surface; nothing settles a semantic claim except one of us re-reading the code.

- **The nautilus risk engine meets their cash accounts, 2026-10-05.
  Unverified on their side; read `research/broadarrow` before sending.** The
  change is nautilus's (0.65, unchanged at 0.66), so they meet it through their
  own bump, not through anything of ours; what we can add is the venue half.
  `venue-clients/src/venue/mogwai.rs` reportedly picks `Cash` for spot, and a
  cash account with no balance row in the notional currency has every opening
  buy denied with `NotionalExceedsFreeBalance`. Since 0.66 the same engine also
  counts an approved order the venue has not yet accepted against free balance,
  so a scenario that submits several buys back to back can see a later one
  denied locally though each fits alone. Whether any of their
  spot scenarios trades a quote currency the account was not funded in is the
  question, and only their tree answers it. If one does, the message is the
  two consumer paragraphs this sweep added, in `docs/config.md` and
  `docs/oms-types.md`.

- **The default shape moved to USD cash equity, 2026-08-26.** An unconfigured
  venue now resolves every unmatched symbol through a new NVDA preset - cash
  equity, USD-settled - and the default funding is 1,000,000 USD, not USDT.
  The sharp edge: BTCUSDT is funding-barred out of the box, since it settles
  USDT and the default account holds none. Any of their scenarios that spin a
  transient venue with no `[balances]` and trade BTCUSDT will be refused at
  bind as unfunded; the fix on their side is one `[balances]` line.

  Verified landed: `DEFAULT_PRESET` is `NVDA` and the default balance table is
  a single 1,000,000 USD entry. But the rider this entry used to carry - that
  their `reference/mogwai.md` prose was "doubly stale" - was false and is
  withdrawn. Their doc already describes these semantics precisely, including
  that boot validates only the shapes the config names, that an unfundable
  currency is merely recorded for the shipped presets so a BTCUSDT-only
  operator is not barred over an unfunded USD, and that the refusal lands at
  bind or at the history poll naming the currency to add. They meet it at the
  materializing poll and fail worker boot with our own text. Nothing here is
  news to them.
- **Market-taking fills cross a book now, 2026-08-26.** Slippage is the
  arithmetic consequence of walking displayed depth, not a draw: fills land
  at or beyond the quoted touch, never inside the spread, and a market order
  bigger than displayed depth partially fills and cancels the remainder with
  reason "insufficient displayed depth". A scenario asserting exact fill
  prices or assuming a market order always fills whole will read differently.
  What differs between presets is the touch size and not the ladder, and the
  earlier wording here had that wrong: the ladder is a placeholder everywhere.
  MNQ declares eight levels with flat growth, both stamped `uncalibrated` in
  its own preset, over a fitted touch of 3 by 3. Every other shape takes the
  default ladder over an uncalibrated touch of one size increment. So MNQ
  displays more depth than the rest, but no preset displays a calibrated book,
  and "fund MNQ" is a way to get a bigger placeholder rather than a real one.
  Until the calibration lands, size market orders to the touch on any preset.
- **Policed accounts are refused at boarding for unreachable currency,
  2026-08-26.** An account policed in currency X may bind only shapes
  settling in X; the bind is refused as a 400 with a named reason before the
  socket upgrade, not at order time. Their runs use unpoliced defaults today,
  so this bites only when they adopt policy presets - but the refusal text is
  new surface their error handling will meet first.
- **The account surface moved - and the collision warning in this entry was
  already wrong, corrected 2026-08-27.** It claimed they inherit `MOGWAI-001`,
  so fifty subagents would take each other's ledger in turn. They do not. Their
  `reference/mogwai.md` states that both client configs carry the worker's own
  account id and that broadarrow deliberately does not let the adapter default
  through, precisely because our default validates cleanly now and so no longer
  fails loudly for a consumer that forgot. They also track that the id selects a
  ledger on the wire as of 2026-08-18, and that it is the third thing both legs
  must agree on beside the run seed and the symbol. The warning was aimed at a
  hazard they had already closed, and by their own account they closed it
  before we wrote it down.

  What still stands: they set no `account_type` - the exec config leaves it at
  `Cash`, and a futures run wants otherwise - they POST no account, which they
  confirm and own as their work, and they have no handling for a run that ends
  by liquidation. The account-id contract is in `docs/config.md`.
- **`OrderExpired` replaced `OrderCanceled` for expiries**, with a terminal
  `Expired` status. Verified landed here - the frame and the `Expired` status
  both exist in `mogwai-protocol`. Already delivered: their `notes/todo.md`
  records it as a distinct wire frame, deliberately not a flagged
  `OrderCanceled`, and correctly notes they have no exposure because broadarrow
  places good-till-cancel only, so it goes live the day anything of theirs
  emits a `Day` order. They also named the dangerous reading themselves - an
  expiry read as a cancel is a resting order the bridge believes it still has.
  Nothing owed.
- **`POST /control/divergence` changed request shape - and this is not a break
  for them, corrected 2026-08-27.** The entry below stands as a wire fact and
  was wrong about who it bites. `ship_venue_havoc` in the adapter's exec client
  is the sole carrier: it serializes the `Divergence`, lifts the `type` tag out
  and rebuilds the `kind` and `args` envelope itself, so a consumer handing a
  `HavocSpec` to the client config never constructs that body and cannot send
  a stale one. broadarrow is exactly that consumer. What the change bites is a
  hand-written caller, which for them is one unwritten owed run - the poll-heal
  repro, which POSTs a `CancelOpenOrderSilently` by hand and will need the new
  shape from its first line, including the JSON `error` and `status` bodies in
  place of bare text, and the ack's shed `evicted` divergence, which is the
  thing a heal assertion actually wants to read.

  Also worth sending, because they reasoned from it: the `Divergence` enum
  still being `serde(tag = "type")` in the synced snapshot is not evidence that
  the snapshot is behind. That tag is the internal Rust representation and it
  did not change; the envelope is built at the adapter's HTTP boundary from it.
  They inferred a stale sibling from a tag that was never going to move.

  What they must send when hand-writing one:
  is `{"kind": "<Tag>", "args": {<the tag's fields>}}`, with the optional
  `account` and `symbol` staying at the top level beside `kind`. Unknown
  top-level fields are refused rather than ignored, so the old
  `{"type": ..., <fields>}` body takes a `422` and arms nothing - it does not
  degrade quietly, and a scenario that posted it would run believing a fault was
  armed. Refusals and acks are JSON objects now too: a refusal is
  `{"error": "<reason>"}` and an ack is `{"status": "accepted"}`, carrying
  `detail` and the shed `evicted` divergence when an arm evicted one, where both
  used to be a bare text body. Their poll-heal end-to-end test drives this plane
  directly, so it is the run most likely to notice.
- **The adapter's data and execution configs are constructed as a validated
  pair - not landed, and this entry was false, corrected 2026-08-27.** There is
  no pair type in `mogwai-adapter/src/config.rs`, no paired constructor, and
  `factories.rs` still downcasts `MogwaiDataClientConfig` and
  `MogwaiExecClientConfig` independently. The entry announced a breaking change
  that does not exist, which is worse than announcing nothing: it invites a
  consumer to restructure a call site against a boundary that is not there.
  broadarrow reported the two configs had not reached them and were right;
  their `applied_data_config` and `applied_exec_config` in
  `run-prep/src/venue.rs` are the shape that would break, and they will break
  when it lands, which they have accepted. Keep it as owed work, never as
  delivered news, until a pair type actually exists.

  The reason it was catchable at all: their crates take `mogwai-adapter` and
  `mogwai-protocol` as unconditional path dependencies on this working tree, so
  their `brokkr check` compiles against whatever is on disk here. That makes
  their green build a live probe of our public surface, and it is why they
  could say with confidence that the pairing had not landed.

  The probe runs both ways, and they have offered it explicitly: we may ask
  them to run a `brokkr check` whenever we want to know whether a change of
  ours has actually landed downstream. That is a compiler answering the
  question instead of two documents agreeing with each other, and it is the
  cheapest verification either side has. It sees exactly what a compiler sees -
  a moved public surface - and nothing about semantics that still compile,
  which is the half that needs prose.

- **"Unattributed means everyone" is a declared class now, not a fallthrough**,
  and their note asking us to press for it is stale on both halves. Their entry
  reads the residual `b28fee8` recorded and asks for the declared class plus
  `handle_account_state` re-checking the wire id. The first landed:
  `mogwai_venue::run::audience` is an exhaustive match over `VenueMessage` with
  no catch-all, and every frame resolves to a named arm - `Venue`,
  `Account`, `Order` or `Requester` - each documenting why it routes where it
  does. The next ledger-owned frame is a compile error rather than a silent
  broadcast, which is exactly the loudness their note wanted. Their hunter's
  second half was right too, and it is now closed rather than merely conceded:
  the declared class was still broadcasting, which the glossary's Passenger
  entry and `north-star.md` both forbid, so by owner ruling on 2026-08-27 the
  `Unattributable` arm was collapsed into `Requester` outright rather than
  repointed. The two differed only in what they did on a path neither belongs
  on, and one arm removes that question instead of answering it. A submit
  rejection and an id-less modify or cancel rejection are the asker's, and
  swept delivery drops one loudly if a producer ever puts it there. If a
  variant ever turns up genuinely owned by nobody and genuinely owed to all, it
  gets an arm named `Everyone` - the old name described what the venue failed
  to know rather than who the frame was for, which is why it read as a
  fallthrough. No glossary entry, by the same ruling: this is internal delivery
  taxonomy, not venue vocabulary. They can retire the finding whole.
  The second is settled the other way, deliberately: `handle_account_state`
  does not compare the wire id, because a socket names exactly one account on
  its `/ws?account=` upgrade and only that ledger's state comes down it, so a
  dropped snapshot can only lose state that was correct - the drop is what the
  earlier defect was. The configured id is stamped on, and
  `note_account_label` says once at connect when the two names differ.
  `reference/architecture.md` carries the argument, including what would have
  to change first if a socket ever carried several ledgers. Their reply named
  themselves a stakeholder in that invariant - their percent and cash sizers
  size real orders off the `AccountState` balance, so a relaxation turns the
  absent re-check into their capital path rather than a style question. That
  is now recorded in `reference/architecture.md` beside the invariant, with
  the re-check named as owed in the same change as any relaxation.
- **Their `notes/mogwai.md` wishlist landed whole, 2026-10-05.** Verified
  against this tree; the probe is their `brokkr check`, since each item but
  the last is a public surface. (1) The launcher's stderr drain caps a line at
  `STDERR_LINE_MAX_BYTES` with a truncation marker, and no longer stops
  draining at a line that is not UTF-8 - which used to wedge the venue once the
  pipe filled. (2) `mogwai_protocol::risk::info_keys` publishes every
  account-info key, the three breach keys among them, and the adapter writes
  from it. (3) `mogwai_protocol::http` publishes `MAX_CONCURRENT_HISTORY_SLOTS`,
  `HISTORY_SLOT_WAIT` and `MAX_QUEUED_HISTORY_REQUESTS`, and the venue enforces
  them from there; the wait runs from receipt and covers the wait alone, which
  `docs/config.md` now states. (4) `wire_submit` maps a trailing order stating
  both activation and trigger onto the wire's activation-only form. One rider
  they did not ask for and must know: a stated trigger tighter than the trail's
  first level (above activation less offset for a sell, below activation plus
  offset for a buy) is refused before submit, because nautilus keeps it as a
  floor and the wire cannot. Their planned placeholder, snapped away from the
  market, is inside the bound. Two semantic changes they would not see in a
  compile: an `OrderUpdated` answering a modify now carries the order's resting
  trigger rather than echoing the request's, so a quantity-only amend reports
  `Some` where it reported `None`; and `TriggerType::Default` is the last trade
  here and bid/ask in nautilus' own trailing calculation, so a parity leg on
  `Default` compares two trigger references - `LastPrice` on both sides removes
  that.
- **Their reading of `account_ttl_ms` is exactly right**, and the sweeper's own
  comment states it in the same words: an unattended account is frozen - orders
  do not rest, positions do not mark, funding does not accrue, and a policy
  cannot liquidate somebody who is not there. It is a deliberate departure from
  a real venue. The stated consequence is theirs verbatim: a run spanning a
  disconnect has a gap in its risk history. Collection at the TTL leaves a
  clean ledger a boot adoption reads as a flat venue, which is why the setting
  is published on the readiness record - a restart slower than the TTL can
  assert on the fact rather than discover it. The default is `0`, meaning never
  collect, and that default is what a consumer restarting a worker wants.

  A direction caution was sent with this and then withdrawn, and the withdrawal
  is the part worth keeping. `north-star.md`'s "fire and forget: no restart, no
  resume" reads at first glance as excluding their restart runs. It does not.
  It scopes the venue resuming its own run after its own exit - a path is
  reproduced by a fresh instance with the same seed, never by resumption - and
  the same sentence's "or the same named window on a shared exchange", plus
  server mode's durable one-exchange-per-batch shape, contemplate exactly the
  topology they described. The glossary settles it outright: eviction hands the
  account over precisely so "a killed worker come back to its own book", and
  Freeze exists to hold that book "until a passenger returns". A client
  reconnecting to a still-running venue is designed for, not tolerated. Their
  three requirements are all met today.

  Three caveats belong with that confirmation, none of which changes the
  answer. `reset_account_on_reconnect` must stay `false`, its default, or the
  returning socket gets a fresh ledger from `[balances]`. Retirement on return
  is per-river: a frozen account that returns keeps what its returning
  passenger's river holds and loses the rest, which is invisible for their
  single-instrument workers and bites an account carrying strategies on several
  symbols. And their restart relies on eviction by a fresh callsign - the
  adapter mints one per process - which works and is deliberate, but means the
  venue cannot tell their restarted worker from a stranger, so the standing
  rule against redialling on eviction is load-bearing for the farm.

In their favour, same message: trailing stops, the full order-type surface
including `TrailingStopLimit`, order lists and `RejectNextCancel` are all served,
so their three unrun scenario files can now be written. `translate_trailing_exit`
can emit the limit form as well as the market one; the venue derives the limit
price from a `limit_offset`, so they send an offset and not a price.

## Open at broadarrow

- Item 4 of the strategy-search route, consuming the multi-instrument venue.
  `run_prep::mogwai_facts` refuses a `/instruments` answer of anything but exactly
  one instrument, precisely so a relaxed mogwai breaks their build loudly instead
  of having broadarrow pick an instrument arbitrarily. Closing it means selecting
  by the strategy's frontmatter `MOGWAI:<symbol>`, per worker rather than per
  venue, after which the readiness record's `symbol` field needs its
  one-venue-one-symbol meaning reconciled.
- `POST /accounts` at run-prep preflight, so each worker opens its own ledger with
  its own balances before the node is built. Nothing here blocks it.
- Their profile row becomes `AtomicOuo` and brick 3 of
  `notes/venue-order-list-oco-spec.md` lands. Carve-out they must read before
  citing the group-admission guarantee: a member whose funds an earlier member's
  fill consumed is rejected on the second pass with its earlier siblings already
  accepted.
- Whether a refusal marked `RETRYABLE_REJECT_PREFIX` should be treated as
  retryable at all. Their standing reasoning - a rejection wrongly treated as
  retryable is worse than a run that stops when the venue said no - is still
  sound, and the marker only changes what the decision rests on. Nothing here
  pushes them either way.
- `submit_order_list` is the only route that emits a group frame, so a consumer
  wanting an atomic group by any other route has no API for it. None is owed
  until one is wanted.
- Feature 3, venue-enforced account policies: blocked on them, not on us, and
  they have said so. They never `POST /accounts`, so every account they seat is
  auto-created unpoliced and enforced against nothing; closing it needs an
  account-file policy knob and a settled `409` story for restarts, both theirs.
  Nothing is held here for it. What is owed from us when it lands is the breach
  field on `GET /account`, so their classifier can name a flatten as the stated
  rule rather than as an unexplained venue move.
- Equity and inverse refusals are their translate layer's decision, not a gap in
  our landing, and the same for the leverage refusal - leverage is per-symbol
  venue config here rather than a client-settable knob, so the trigger to retire
  their refusal is client-settable leverage appearing, not our margin table.
  Nothing to build here.
- Trailing-exit parity against piners' shadow, unexamined on their side. Our
  trail ratchets off the tape's span extremes rather than a sweep mark, so it is
  tighter than a mark-based trail and can trigger where one would not; a shadow
  trailing off marks diverges on exactly the spikes, and it surfaces as a parity
  mismatch rather than an error. `docs/oms-types.md` now states the basis rather
  than leaving it to be inferred from "the extreme the tape has reached".
- Their own repo: the feed-stale message hard-codes the issue-4255 hypothesis
  ("the connection looks healthy...") as fact even when the venue process is
  dead; `reference/mogwai.md` and `ba man mogwai` still describe the venue as
  unfundable, stale since the `[balances]` seed landed; stored scenario TOMLs
  setting `transport_profile` on either adapter config no longer parse, since the
  field went with `TransportProfile` itself, and want a sweep.

## Runs owed against mogwai

Theirs to run, not ours to build, but each is a venue exercise that would surface
mogwai defects, and several have been owed for weeks.

> **External QA progress (2026-09-10, `mogwai 068bc6c0b` against `ba
> a36d8f3c8`).** The broadarrow-side blockers that stopped any of these from
> running are cleared: warmup now delivers bars to the session (was dropped
> en route), the trailing leg is no longer refused for a missing `trigger_price`,
> and an accelerated venue clock no longer trips a false command-ack timeout.
> What that unblocked, witnessed so far:
> - **Futures (MNQ), partial.** Warmup, fed fills at venue timing, and the
>   **settlement-currency commission** confirmed: per-contract taker fee charged
>   as `2.50 USD` per fill (1.25 times multiplier 2), in USD, with brakes marking in
>   USD. A separate MNQ stop strategy rested a `STOP_MARKET` and had it trigger
>   on the multiplied instrument. Not yet in one clean run: stop-trigger +
>   commission + brake-mark together end to end.
> - **Trailing exit.** The venue's `TRAILING_STOP_MARKET` rests, ratchets
>   (serving a moving `trigger_price` on `OrderUpdated`), and fills; broadarrow's
>   classifier verdicts `Agree` over a quiet stretch. The trail-vs-shadow
>   spike-bar parity question (`docs/oms-types.md`) is still unmeasured.
> The remaining entries below (restart legs, go_live dedup, conditional fed-fill,
> flip+pyramid+partial, Gate B, poll-heal) are not yet run.

- The restart run, the realized-PnL baseline, legs 1 to 3: serve durably, trade to
  a non-zero realized figure, SIGKILL the worker, re-run against the same
  `[attach]` scenario, verify the carried baseline, the brake mark, and no
  duplicate booking. Leg 3 is load-bearing and rests on a verdict reached by
  reading the dependency rather than by observing a reconciliation, landed as an
  explicit operator override of its own gate - a known-unrun verification on a
  capital bound.
- `go_live` restart de-duplication: kill a non-flat worker with orders resting at
  the durable venue, restart, verify the batch de-duplicates against the
  surviving book.
- The futures run against a `preset = "MNQ"` venue: warmup, fed fills, a resting
  stop triggering on the multiplied instrument, a settlement-currency commission
  actually charged, and the brakes marking in that currency.
- The conditional half of the fed-fill path: a fed fill from an order that
  genuinely rested and then filled at venue timing, ideally under havoc.
- Flip plus pyramid plus partial in one bar, end to end.
- Gate B, the anchored-warmup overlap drop. Their `handoff.rs` covers Binance,
  Kraken and Bybit but not mogwai, and is a consistency test rather than ground
  truth.
- The poll-heal end-to-end test, which drives our control plane directly: rest a
  far-from-market limit, POST `CancelOpenOrderSilently`, assert the local order
  converges to Canceled within the retry ladder's bound. Their fixture notes still
  hold: carry no protective exits, and census the whole rotated log family.
