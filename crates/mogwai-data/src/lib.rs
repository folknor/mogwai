// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! Tape storage + replay, in two representations.
//!
//! A [`RiverSource`] yields one river's compact [`Record`]s in time order:
//! integer price and quantity mantissas at a decimal scale fixed for the river
//! (see the `record` module). It is what the running venue reads and fans out
//! to subscribers. A [`TickSource`] yields protocol [`TickEvent`]s, each
//! carrying its own symbol and exact decimals, for heterogeneous offline
//! streams; a [`Permutation`] can transform those in flight (e.g. tick-rule
//! aggressor inference), and [`EventView`] adapts a river into that world.
//!
//! The source lineages are not interchangeable - the running venue only ever
//! uses the first:
//!
//! - [`GeneratedSource`] - the synthetic generator the running venue uses, a
//!   [`RiverSource`] and a [`ParentSource`]. It synthesizes records from a
//!   committed fingerprint fitted offline to Kraken trade history; it opens no
//!   file, is a pure path-dependent walk (same seed plus tape anchor yields the
//!   same stream byte for byte), and is effectively infinite.
//!   [`CheckpointIndex`] turns a from-origin seek over it from O(distance)
//!   into roughly O(K) by snapshotting the walk at parent boundaries about
//!   every K records and replaying only the residual.
//! - [`KrakenCsvSource`] - the offline-analysis lineage, retained for fitting
//!   the fingerprint rather than for serving. Reads the Kraken trade-history CSV
//!   dump: one file per pair (symbol taken from the file stem), no header, three
//!   columns `time,price,volume` where time is unix **seconds** (optionally
//!   fractional). Files reach multiple GB, so it streams one buffered line at a
//!   time - O(1) memory.
//!
//! [`MergeSource`] linearly k-way merges several single-symbol sources into one
//! time-ordered stream, and [`MemorySource`] backs tests and the wiring skeleton.
//!
//! [`scan_triggers`] and [`vol_reading`] are the two bounded river walks behind
//! the venue's fill band - one asks whether a print went through a drawn
//! trigger, the other reads the trailing realized volatility that sized the band
//! the trigger was drawn from. They live here, next to the sources they drain,
//! so the venue and the benchmarks call the same shipped code rather than two
//! copies of it.

mod bars;
mod generated;
mod record;
pub mod segment;
mod tape_rng;
mod trigger;

// This library carries no `hotpath` annotation: the feature exists so that
// `mogwai-bench` and `mogwai-lab` can forward it uniformly and the instrumented
// check lane keeps compiling this crate's `hotpath` shape, which is why the
// dependency is optional and only the feature pulls it in. The feature-gated
// anchor below is what tells the unused-dependency lint the dependency is
// wanted when the feature is on.
#[cfg(feature = "hotpath")]
use hotpath as _;

use std::{
    fs::File,
    io::{self, BufRead, BufReader},
    path::Path,
    str::FromStr,
};

use mogwai_protocol::{AggressorSide, QuoteTick, Symbol, TradeTick};
use rust_decimal::Decimal;

pub use bars::{BarAcc, fold_trade, window_close_ns};
pub use generated::{
    ARRIVAL_KERNEL_VERSION, ARRIVAL_X_CEILING, AbsReturnAcf, AnchorRange, ArrivalConfig,
    ArrivalEnv, ArrivalKernel, ArrivalRefusal, ArrivalState, BookDynamicsConfig, BookPhaseKnobs,
    BookSnapshot, CadenceParts, CadenceWalk, CalendarError, CalibrationProvenance, CascadeConfig,
    CheckpointIndex, DepthGrowth, DepthLevels, DiscreteBook, EmpiricalRanges, Fingerprint,
    GeneratedSource, GeneratedSourceError, GeneratorScalars, GoldenTargets, LevelFill, LogOuParams,
    MAX_CASCADE_COMPONENTS, MAX_LOG_OU_SIGMA_Y, MAX_MEAN_EVENT_DURATION_S, MAX_PARENT_RECORDS,
    MAX_PRICE_DECIMALS, MinMedianMax, ParentDraw, ParentSummary, PendingReopen, PublishedBook,
    QuotedWidth, RuntimeModifiers, SIZE_LAW_ENTRIES, SIZE_UNITS_CEILING, ScalarDiagnostic,
    ScalarError, SelfExcitingParams, SessionCalendar, SessionEnvelope, SessionProfile,
    SessionProfileError, ShotNoiseParams, SizeGrid, Struck, SweepShape, TickTraversal,
    TopOfBookSizes, TradeDisplacement, Trichotomy, VolTrace, WalkOutcome, WallMmppParams,
    WeeklyWindow, book_mid_ticks, ladder_level_units, place_book,
};
pub use mogwai_protocol::MarketRegime;
pub use record::{
    EventView, MAX_RECORD_DP, MemoryParents, MemoryRiver, ParentSource, ParentView, Pushback,
    QuoteRec, Record, RecordScale, RiverSource, Round, ScaleError, SweepTrades, TradeRec,
    UnsizedParentView, UnsizedRecord, record_from_event,
};
pub use tape_rng::{FILL_LANES, TapeRng, UNTAGGED_DOMAIN, philox4x32_10, philox4x32_10_lanes};
pub use trigger::{
    BookState, FILL_HORIZON_NS, INSTANT_RECORD_CAP, MIN_VOL_SAMPLES, TriggerScan, VOL_WINDOW_NS,
    VolReading, Walk, book_reading, market_snapshot_reading, scan_first_hit_instant,
    scan_observed_instants, scan_triggers, vol_reading, vol_reading_from_trades,
};

/// Identity of the tape generation process, not of any one path. Two runs are
/// comparable only if their venues report the same value. Every
/// tape-determinism change owes a bump, unconditionally: nothing can detect a
/// change that should have bumped and did not.
///
/// 12 was the protocol-12b arrival-frame calibration repair (integrated
/// families take the bare mean): it changes outputs for `(config, seed)`
/// pairs already expressible under 11, even though no shipped preset declares
/// the arrival seam.
///
/// 13 normalizes the decimal price before it is hashed into the fill-band draw
/// key. `rust_decimal`'s serialized form carries the scale, so `100` and
/// `100.00` used to draw different fill triggers and different slippage for
/// economically identical orders - the band was a function of how the consumer
/// wrote its JSON. Every seeded fill trigger and market-slippage offset moves.
///
/// 14 makes calendar jumps part of the `ReopenGap` crossing frontier. An arm
/// inside a scheduled closure used to be skipped forever when the clock jumped
/// to the next open. The eventual 12b mechanism landing therefore takes 15.
///
/// 15 remains the arrival-mechanism reservation. 16 retires the second,
/// unnamed default knob bundle: a no-config run now resolves the shipped
/// BTCUSDT preset through the same path an operator config takes, instead of a
/// hardcoded def wrapped in fingerprint-median scalars. No generated byte
/// actually moves - the BTCUSDT preset declares no generator or session table,
/// so the resolved scalars are the same medians the retired bundle forced - and
/// the bump is taken anyway because the tape's origin changed and the rule is
/// unconditional. The committed fill golden re-renders unchanged, which is the
/// evidence for that claim.
///
/// 17 gives every river its own tape root keyed by the requested symbol label.
/// Every venue-generated tape moves, including a single-symbol run. Offline
/// `mogwai-lab` and `mogwai-cli` generation does not move because those paths
/// pass literal or command-line seeds directly to `GeneratedSource`; none uses
/// `RunSeeds`. The arrival-mechanism reservation remains 15.
/// 20 lands the session-segment sampler's composer, `segment::SegmentSource` -
/// a second tape origin beside `GeneratedSource`, drawing its returns from real
/// cut session slices rather than from the fitted fingerprint. No generated
/// byte moves: the composer is a new source and touches none of the generator's
/// draws. The bump is taken anyway because the rule is unconditional and a tape
/// can now come from somewhere it could not come from before, which is exactly
/// the thing this constant identifies.
/// 21 rails the composer's running price. `segment::SegmentSource` integrated
/// `price *= ret.exp()` with no floor and no ceiling, so an endless walk printed
/// exactly zero once the level fell below half a tick and panicked inside
/// `Decimal`'s division once it passed about 1.98e28. It now clamps to the same
/// `[tick, MID_CEILING]` band the generator uses, from the same constant. Two
/// smaller composer changes ride along: the tape origin is no longer treated as
/// a seam, so a first segment's `open_gap_ret` cannot displace `start_price`,
/// and the clock refuses rather than saturating at `u64::MAX`. Composed tapes
/// move; nothing the fitted generator produces does.
///
/// 22 stops an armed `FlowSurge` from exciting the self-exciting arrival
/// kernel. The kernel scores realized parent counts against a baseline
/// expectation, and that expectation was computed without `rate_mult` while the
/// counts were drawn with it, so the operator's own multiplier read as market
/// excitement and compounded: measured on the unfixed code, an 8x surge left
/// the mean latent at 123. The expectation now carries `rate_mult`, so a surge
/// is the output envelope it is declared to be. No clean tape moves - under
/// neutral modifiers the new factor is exactly 1.0 - but a tape served while a
/// `FlowSurge` was armed does, and the rule is unconditional.
///
/// 23 removes `clear_flow_surge` from the generator, the merge source and the
/// checkpoint index, with the `ClearDivergences` control that was its only
/// caller. No tape moves: nothing called it by the time it was deleted, and an
/// armed surge now ends only by expiring. The bump is owed anyway, because the
/// rule over the tape generation path is unconditional and a bump costs one
/// integer - and the surge's control-boundary snapshot is taken on arming alone
/// from here, which is a statement about the checkpoint chain rather than about
/// any byte.
/// 24 makes a flow surge part of a river's identity instead of an event in its
/// walk. `arm_flow_surge` is replaced by `with_surge`, which consumes a source
/// that has drawn nothing, so the window is present before the first draw and
/// every checkpoint of that river carries it. Surged tapes always move: the same
/// window applied from the origin is not the sequence the old mid-walk mutation
/// produced, because the generator's path-dependent state entering the window
/// differs. No clean tape moves - a river with no arm is byte-identical, which
/// is what the fill golden re-rendering unchanged shows. The pinned control
/// boundary, its coarsening exemption, the walk-back fence and the fence's
/// `last_trade_price` recovery all go with the mutation they existed to
/// contain.
/// 25 makes the session-segment composer's terminal conditions visible through
/// `TickSource::fault` - clock exhaustion, a level off its decimal grid, and a
/// forward seek against a river whose clock cannot advance - and removes the
/// library panic that stood where the price fault now is. No composed byte
/// moves: the walk is one function that a seek and a read share, and a read
/// takes the same path it always did. The bump is owed anyway, because the
/// generation-path rule is unconditional and no tape identity has ever been
/// depended on.
/// 26 lands named tape windows on the venue's `/ws` upgrade. No byte moves and
/// none can: a window is a placement, not water. The river key it resolves is
/// the same key the unnamed form resolves, so seed derivation, the tape origin
/// and the generated sequence at any instant are untouched; what the window
/// changes is where a cursor is placed on that sequence, which checkpoint it
/// resumes from, where its boat's sim clock is anchored, and where its delivery
/// stops. Materializing further than an unnamed run would is a forward walk of
/// the same deterministic sequence, so reaching a later origin cannot revise an
/// earlier instant. This crate saw no edit but this constant. The bump is kept
/// rather than owed - it costs one integer, no tape identity has ever been
/// depended on, and a spent identity is cheaper than an argument about whether
/// the next reader will agree the placement analysis was exhaustive.
/// 31 gives a calendar an optional activity envelope: a per-minute-of-session
/// arrival shape and range shape in the calendar's local frame, with a weekday
/// weight, fitted from the corpus and standing in for the hourly session
/// curves wherever a preset declares one. The MNQ preset declares one, and its
/// calendar drops the 15:15 to 15:30 Chicago halt that the exchange's own
/// status feed shows it never had, so every MNQ and MES tape moves: arrivals
/// are shaped by minute of session instead of by UTC hour, the per-parent
/// volatility follows range over the square root of volume, and seventy-five
/// minutes a week that were closed now trade. Calendar-less presets are
/// byte-identical: the hourly path's arithmetic is unchanged and the crypto
/// lineage's protocol-9 oracle still holds.
/// 32 lands the activity cascade, the synthetic tape v2 walk, as a second
/// walk inside `GeneratedSource` selected by `[instrument.generator.cascade]`.
/// Arrivals are a Poisson count per second at a rate the envelope shapes and
/// a multi-scale log-Gaussian cascade textures; the mid is a martingale moved
/// per parent by a Student-t innovation whose scale follows the count, with a
/// jump component and a gap at every scheduled reopen; no GARCH state, no
/// bounce regime, no drift. The MNQ preset declares it, so every MNQ and MES
/// tape moves, and its `mean_event_duration_s` is refit to the year's median
/// session. Presets without the table keep the fingerprint-fitted walk byte
/// for byte, so the crypto lineage's protocol-9 oracle still holds.
/// 33 takes the cascade below the second, fitted on a year of MNQ `tbbo`
/// (fourteen months, 260 million prints, measured by `analysis/tape-v2`'s
/// `micro-stats`). Parents are a branching process under the cascade's
/// rate: immigrants at the rate times one minus the branching ratio, every
/// parent spawning children at three exponential kernels from a third of a
/// millisecond to a second, plus a fast texture component at seconds; the
/// aggressor side is order splitting across live metaorders with a Pareto
/// print count in place of the declared Markov persistence; and the level
/// step inside a sweep takes its fitted probability instead of the bounce
/// regime's low multiplier, which never stepped on this path. Every MNQ and
/// MES tape moves; calendar-less presets are byte-identical.
/// 34 gives a parent an impact on the mid, a propagator: a parent kicks the
/// mid a fitted number of ticks in its own direction, part of which stays
/// and part decays at a fitted rate per later parent, so with the sign
/// memory the splitting model carries the response grows from half a tick
/// at one parent to two thirds at ten and stays there, as the year's `tbbo`
/// shows; the protocol 33 tape's response was zero. The variance the term
/// supplies over a minute is given up by `event_log_sigma`. Every MNQ and
/// MES tape moves; calendar-less presets are byte-identical.
/// 35 replaces the tape's representation with compact records: a generated
/// river emits integer price and quantity mantissas at a decimal scale fixed
/// for the river, and its wire text is written at that fixed scale (`0.00270000`
/// where it was `0.0027`). Sizes are quantized once onto the integer grid - the
/// spot lot-snap branch, which the decimal path never re-rounded, now lands on
/// the eight-place grid like every other draw - and the fill band's realized
/// volatility reads prices through one mantissa-to-float division instead of
/// `Decimal::to_f64`. No draw moves: every stochastic stage runs in the order
/// it did. Every generated tape's bytes move, and the protocol-9 oracle is
/// retired with them.
/// 36 takes a placed sweep's sizes off the main stream. A child's size and
/// round-lot snap are, for the river's size law, a function of the seed and the child's global
/// index, read from a stream of their own (the lognormal through the normal
/// quantile of an open uniform rather than a rejection sampler), so a parent
/// nobody reads - a checkpoint extension, `advance_parent`, a seek dropping a
/// parent short of its target - is skipped at the cost of its feedback draws
/// alone. The level steps inside a sweep, which do feed back, stay on the main
/// stream as geometric gaps between steps instead of one coin per child. Every
/// placed tape moves; a discrete-book parent's draws are untouched, but no
/// shipped preset carries one.
/// 37 gives the two bounce walks a fixed main-stream draw per parent: twelve
/// `u64` words on the legacy walk and seven on the integrated one, every slot
/// drawn whether its branch is taken or not, each turned into its variate
/// without rejection (the t(4) innovation as a normal quantile over the root
/// of `-0.5 ln(u1 u2)`, the gap as `-ln` of an open uniform, coins as a
/// uniform below their probability). The level-step gaps leave the main
/// stream for a stream addressed by child index. Every legacy tape moves -
/// BTCUSDT and NVDA - and every integrated one; the cascade presets, MNQ and
/// MES, are byte-identical.
/// 38 moves every generated-tape stream - the main stream, the integrated
/// cadence stream, the sizes, the level steps, the discrete book and its
/// reporting splits - from `ChaCha12Rng` and the step stream's SplitMix64 to
/// [`TapeRng`], Philox4x32-10 keyed by the river and addressed by a stream
/// domain and a position. In an unoptimized build ChaCha12 cost about 300 ns
/// per word, most of a parent's cost; Philox has no buffer to regenerate on
/// a seek, and its domains sit at disjoint counter addresses rather than at
/// random rotations of one sequence. Every generated tape moves, cascade
/// presets included; the session-segment composer keeps its ChaCha stream
/// and does not move.
/// 39 gives the activity cascade a fixed-word core. Its draws leave the main
/// stream for seven `TapeRng` domains of their own - initialisation,
/// component steps, windows, jumps, immigrants, offspring and parents - each
/// unit reading a fixed number of words at a position its allocation count
/// decides, every transform free of rejection: normals as the quantile of an
/// open uniform, Poisson counts by inversion of one uniform (capped at the
/// old ceiling), the Student-t from an integer `student_df` as a normal over
/// the root of `-2` times a sum of logs, plus a squared normal when the
/// degrees are odd. A parent's packet draws every word whether or not its
/// branch runs - the gap pair, the slot renewal, the sweep's count words -
/// and the cascade's level steps move to the child-indexed step stream. A
/// fractional `student_df` is refused. Every MNQ and MES tape moves; the
/// bounce walks are byte-identical.
/// 40 batches the generator's word supply: `TapeRng::fill` computes Philox
/// blocks four at a time, through AVX2 intrinsics where the CPU has them,
/// and the parent packets and the size decoration read through it. No byte
/// moves - every word is the one `next_word` would have given at its
/// position, and every golden, hash and transcript re-ran unchanged - and the
/// bump is taken because the generation path changed and the rule is
/// unconditional.
/// 41 gives the size law its own `exp` and batches its transforms: a placed
/// child's size is `tape_exp(mu + sigma z)`, a Cody-Waite reduction and a
/// degree-13 polynomial evaluated identically in scalar code and in AVX2
/// lanes, in place of the platform `exp`, from which it differs by an ulp or
/// two; a size whose value sat on a quantization or snap threshold can land
/// one step over. The size normals and the cascade's component-step normals
/// are computed in batches whose AVX2 central branch is bit-identical to the
/// scalar quantile, so only the `exp` moves bytes. Every placed tape's sizes
/// can move; prices, times and the cascade's draws do not.
/// 42 gives the bounce walks their own logarithm for the packet's three
/// random inputs - the gap's open uniform, the t(4) denominator's product of
/// two and the child-count geometric's - through `tape_ln`, fdlibm's `e_log`
/// tree applied uniformly, the legacy walk's three in one four-lane call.
/// It is within an ulp of the platform `ln`, so the gap, the innovation and
/// a count move at that level, and every legacy and integrated tape can move
/// with them; the cascade keeps the platform `ln` and does not move.
/// 43 decorates sizes across parents: a placed trade's quantity comes from
/// a block of 256 consecutive children's quantities computed ahead by the
/// same fill, batch transform and quantizer, refilled from the first child
/// still owed one. No byte moves - a quantity is a function of its child
/// index alone - and the bump is taken because the generation path changed.
/// 44 interleaves up to four independent four-block chains in the AVX2
/// Philox kernel, so a fill computes up to sixteen blocks per call. Integer
/// arithmetic, every word the one `next_word` gives at its position: no byte
/// moves, and the bump is taken because the generation path changed.
/// 45 selects the fill's backend by build: scalar Philox blocks where debug
/// assertions are on, because in an unoptimized build every intrinsic is a
/// call and the AVX2 kernel cost about five times the scalar blocks per word;
/// the batch kernels elsewhere, as before. Every backend gives the same word
/// at every position: no byte moves, and the bump is taken because the
/// generation path changed.
pub const TAPE_PROTOCOL_VERSION: u32 = 45;

/// A terminal condition that ended a [`TickSource`] before ordinary
/// exhaustion.
///
/// Sources report faults only after they have become terminal.  The default
/// [`TickSource::fault`] implementation is deliberately empty so the existing
/// finite and replay sources retain their ordinary exhaustion semantics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TickFault {
    Arrival(ArrivalRefusal),
    /// A fault the operator asked for, through the control plane's `FaultTape`
    /// divergence, rather than one a source produced.
    ///
    /// It exists because the real ones became unreachable. Every other variant
    /// here is an `ArrivalRefusal`, and the only config-reachable routes to one
    /// were `LogOuCox`'s `sigma_y` and `mean_event_duration_s` - both now
    /// bounded at admission, which is right on its own terms and closed the
    /// last door a test had to a terminal venue fault. A venue that dies
    /// mid-run is a thing a consumer's strategy must survive, so it belongs on
    /// the divergence surface beside the blackouts and the dropped updates
    /// rather than behind an out-of-range config value.
    ///
    /// Carries no detail on purpose: an injected fault has no clock instant and
    /// no latent state to report, and inventing one would put a number in the
    /// diagnostic that describes nothing.
    Injected,
    /// A river could not be materialized to the instant a placement needed.
    ///
    /// Not produced by a source, which is the point: it happens before there is
    /// a source to produce it, while the venue is walking a river to the
    /// placement origin. It is a fault rather than a refusal because the shape
    /// was already validated - the venue promised a servable river and its
    /// generator could not produce one - and the alternative was reporting it to
    /// the consumer as a bad request, which sends a consumer to fix a request
    /// that was never wrong.
    ///
    /// Carries no detail for the same reason `Injected` does not: there is no
    /// clock instant to report, because the failure is that no instant could be
    /// reached. The symbol and the underlying error are reported where the fault
    /// is latched, which is the only place that knows them.
    Materialize,
    /// A composed segment river could no longer advance its nanosecond clock.
    SegmentClockExhausted {
        clock_ns: u64,
    },
    /// A composed segment river's running level could not be represented on
    /// its declared decimal price grid.
    SegmentPrice {
        clock_ns: u64,
    },
    /// A forward seek was asked of a composed segment river whose clock cannot
    /// advance, so no later instant is reachable however long the walk runs.
    /// Distance never produces this: a far target is a cost, not a fault.
    SegmentSeekUnreachable {
        target_ns: u64,
    },
    /// The activity cascade could not advance its clock: the calendar never
    /// opens again, or the nanosecond epoch is exhausted.
    CascadeClockExhausted {
        clock_ns: u64,
    },
    /// A generated river reached a price level its record cannot carry: a
    /// tick coordinate that is not a positive integer inside the exact float
    /// range, or whose mantissa at the river's scale overflows. The parent
    /// that reached it publishes nothing.
    PriceUnrepresentable {
        clock_ns: u64,
    },
}

/// One replayable market-data event.
#[derive(Debug, Clone)]
pub enum TickEvent {
    Trade(TradeTick),
    Quote(QuoteTick),
}

impl TickEvent {
    /// Event timestamp (unix nanoseconds) used to order the replay stream.
    pub fn ts_event(&self) -> u64 {
        match self {
            TickEvent::Trade(t) => t.ts_event,
            TickEvent::Quote(q) => q.ts_event,
        }
    }
}

/// A source of ticks in replay (time) order.
///
/// The tape is exogenous by contract, not by accident: order flow never feeds
/// back into it. No implementer may consult submitted, resting or filled orders
/// when producing the next tick. That is what gives passengers
/// non-interference - one passenger's orders cannot reach another's fills -
/// and it is the reason there is no queue competition anywhere in the venue:
/// fifty passengers submitting the same buy at the same instant all get the
/// same fill, and their aggregate moves the water not at all.
///
/// Modelling market impact here is therefore forbidden rather than merely
/// unimplemented. An impact term would be a channel through which passengers
/// reach one another through the water, and nothing else in the design would
/// catch it: every downstream gate reads the tape as given, so the coupling
/// would be invisible in a green suite. If impact is ever wanted it needs a
/// separate seam with its own isolation story, not a term added in here.
pub trait TickSource {
    /// Next tick in replay order, or `None` at end of stream.
    fn next_tick(&mut self) -> Option<TickEvent>;

    /// The terminal fault that ended this source, if any.
    ///
    /// `None` means ordinary exhaustion.  Consumers must query this after a
    /// terminal `None` when exhaustion and failure have different outcomes.
    fn fault(&self) -> Option<TickFault> {
        None
    }

    /// Advance past ticks before `start_ts`, returning the first tick in the
    /// window. The default drains one tick at a time and keeps O(1) memory.
    ///
    /// Unbounded: a source whose `next_tick` never returns `None` (e.g.
    /// [`GeneratedSource`]) spins forever if `start_ts` is unreachable or
    /// simply far in the future, holding whatever lock the caller took to get
    /// here. This default has no way to bound the walk without an API change
    /// that would ripple to every implementer, so callers driving an
    /// effectively-infinite source must wrap it with their own bound (the
    /// venue's checkpointed seek does this) rather than call `seek_to`
    /// directly against an untrusted target.
    fn seek_to(&mut self, start_ts: u64) -> Option<TickEvent> {
        loop {
            let tick = self.next_tick()?;
            if tick.ts_event() >= start_ts {
                return Some(tick);
            }
        }
    }
}

/// Permutation applied to ticks as they are replayed (price jitter, time scaling,
/// aggressor inference). A no-op by default; real permutations slot in here.
///
/// `apply` takes `&mut self` because realistic permutations are stateful: the
/// tick rule, for instance, must remember the prior trade's price and the last
/// inferred side per symbol to classify the current trade.
pub trait Permutation {
    fn apply(&mut self, tick: TickEvent) -> TickEvent {
        tick
    }
}

/// Identity permutation - replays the data verbatim.
#[derive(Debug, Default, Clone, Copy)]
pub struct Identity;
impl Permutation for Identity {}

/// Infers each trade's aggressor side from the tick rule: a price uptick versus
/// the prior trade of the same symbol is buyer-initiated, a downtick is
/// seller-initiated, and an unchanged price inherits the prior classification.
///
/// State is per symbol because the replay stream interleaves pairs (see
/// [`MergeSource`]); a single global "prior price" would cross-contaminate
/// symbols whose price levels are unrelated. The first trade of each symbol has
/// no predecessor, so it stays [`AggressorSide::NoAggressor`] until a direction
/// is established. Quotes pass through untouched.
#[derive(Debug, Default, Clone)]
pub struct TickRuleAggressor {
    /// Per-symbol carried state: the last trade price and the last non-neutral
    /// aggressor side inferred for it (used to resolve unchanged-price ticks).
    state: std::collections::HashMap<Symbol, (Decimal, AggressorSide)>,
}

impl TickRuleAggressor {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Permutation for TickRuleAggressor {
    fn apply(&mut self, tick: TickEvent) -> TickEvent {
        let TickEvent::Trade(mut trade) = tick else {
            return tick;
        };
        let aggressor = match self.state.get_mut(&trade.symbol) {
            None => {
                self.state.insert(
                    std::sync::Arc::clone(&trade.symbol),
                    (trade.price, AggressorSide::NoAggressor),
                );
                AggressorSide::NoAggressor
            }
            Some((prior_price, prior_side)) => {
                use std::cmp::Ordering;
                let resolved = match trade.price.cmp(prior_price) {
                    Ordering::Greater => AggressorSide::Buyer,
                    Ordering::Less => AggressorSide::Seller,
                    Ordering::Equal => *prior_side,
                };
                *prior_price = trade.price;
                *prior_side = resolved;
                resolved
            }
        };
        trade.aggressor = aggressor;
        // Carry forward this trade's price; carry forward a *resolved* side so an
        // unchanged-price run after a neutral first trade stays neutral until a
        // real uptick/downtick establishes direction.
        TickEvent::Trade(trade)
    }
}

// ----------------------------------------------------------------------------
// Kraken CSV parsing (pure, IO-free - unit tested directly)
// ----------------------------------------------------------------------------

/// Parse a Kraken `time` field (unix seconds, optionally fractional) to unix ns.
///
/// Parsed as integer seconds + integer fraction rather than `f64`, because epoch
/// nanoseconds (~1.7e18) exceed `f64`'s integer precision.
///
/// Deliberately lenient at three edges that cannot occur in a real Kraken dump
/// and so are left as-is rather than tightened (this is the offline-analysis
/// lineage, and tightening only risks rejecting a valid row for no gain): a
/// trailing dot (`"1."`) parses as whole seconds with a zero fraction; a leading
/// `+` on the seconds field is accepted (Rust's integer `FromStr` allows it); and
/// [`parse_kraken_line`] ignores any columns past the third. The dump always
/// emits exactly `time,price,volume` with plain unsigned decimals, so none of
/// these shapes appears in practice.
pub fn parse_kraken_ts(field: &str) -> Option<u64> {
    let (sec, frac) = field.split_once('.').unwrap_or((field, ""));
    let secs: u64 = sec.parse().ok()?;
    let mut nanos = 0u64;
    if !frac.is_empty() {
        // Require the whole fractional field to be ASCII digits before
        // truncating to ns resolution. This rejects trailing garbage past
        // digit 9 instead of silently discarding it, and - since every ASCII
        // digit is exactly one byte - guarantees `frac.len().min(9)` always
        // lands on a char boundary, so a multi-byte character anywhere past
        // byte 9 can no longer panic the slice.
        if !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let frac = &frac[..frac.len().min(9)]; // ns resolution
        let val: u64 = frac.parse().ok()?;
        nanos = val * 10u64.pow(9 - frac.len() as u32);
    }
    secs.checked_mul(1_000_000_000)?.checked_add(nanos)
}

/// Parse one Kraken CSV line into a [`TradeTick`]. Returns `None` for blank or
/// malformed lines so a stream can skip them. Aggressor side is unknown in the
/// dump, so [`AggressorSide::NoAggressor`].
pub fn parse_kraken_line(symbol: &str, line: &str) -> Option<TradeTick> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let mut cols = line.split(',');
    let ts_event = parse_kraken_ts(cols.next()?)?;
    let price = Decimal::from_str(cols.next()?.trim()).ok()?;
    let size = Decimal::from_str(cols.next()?.trim()).ok()?;
    // A syntactically valid but non-positive price/size is not a real trade -
    // treat it the same as a malformed line so it never reaches the replay
    // stream, where a zero/negative price would poison downstream ln-return
    // math with -inf/NaN.
    if price <= Decimal::ZERO || size <= Decimal::ZERO {
        return None;
    }
    Some(TradeTick {
        symbol: symbol.into(),
        price,
        size,
        aggressor: AggressorSide::NoAggressor,
        ts_event,
    })
}

/// Streaming reader over one Kraken pair CSV. Holds a single line buffer; memory
/// is constant regardless of file size.
///
/// This type and [`TickRuleAggressor`] beside it belong to the offline corpus
/// lineage, not to the serving path. The Kraken dump is trades only: no quotes,
/// no L2, and no aggressor side, which is the entire reason a tick rule exists
/// to infer one. Both are kept for that lineage and its unit tests.
///
/// The running venue does not go through here. `GeneratedSource` synthesizes
/// trades that carry a native `Buyer`/`Seller` aggressor, and since tape
/// protocol 7 it also publishes an observable top of book, so nothing on the
/// live path needs to infer a side or invent a quote. What is still open there
/// is calibration, not the layer: the quoted width, the top-of-book sizes and
/// the trade displacement are placeholders pending CME TBBO data.
pub struct KrakenCsvSource {
    symbol: String,
    reader: BufReader<File>,
    buf: String,
    /// `ts_event` of the last tick emitted, so a backward-stepping row (the
    /// dump is assumed sorted ascending, but nothing upstream guarantees it)
    /// can be caught here instead of silently corrupting `MergeSource`'s
    /// "each head is its source's minimum" invariant downstream.
    last_ts: Option<u64>,
}

impl KrakenCsvSource {
    /// Open a pair file, deriving the symbol from the file stem (e.g. `XBTUSD`).
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let symbol = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("UNKNOWN")
            .to_string();
        Ok(Self {
            symbol,
            reader: BufReader::new(File::open(path)?),
            buf: String::new(),
            last_ts: None,
        })
    }

    pub fn symbol(&self) -> &str {
        &self.symbol
    }
}

impl TickSource for KrakenCsvSource {
    fn next_tick(&mut self) -> Option<TickEvent> {
        // Disjoint field borrows so the shared read loop can live as a free
        // function testable over an in-memory reader (see `read_next_trade`);
        // the file path itself is only exercised in production.
        read_next_trade(
            &mut self.reader,
            &mut self.buf,
            &self.symbol,
            &mut self.last_ts,
        )
        .map(TickEvent::Trade)
    }
}

/// Read forward from `reader` until the next in-order valid trade, skipping
/// blank, malformed, non-UTF-8, and backward-stepping lines. Returns `None` at
/// clean EOF or on a genuine (non-decode) read error, which truncates the
/// stream. Factored out of [`KrakenCsvSource::next_tick`] so the skip logic can
/// be unit-tested over a `Cursor` without a fixture file.
fn read_next_trade(
    reader: &mut impl BufRead,
    buf: &mut String,
    symbol: &str,
    last_ts: &mut Option<u64>,
) -> Option<TradeTick> {
    loop {
        buf.clear();
        match reader.read_line(buf) {
            Ok(0) => return None, // clean EOF ends the stream
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                // A non-UTF-8 line is a malformed row, not a stream-fatal IO
                // failure - so skip it and read on, exactly like every other
                // malformed-row case below, instead of truncating the whole
                // stream on one bad byte and dropping every valid trade after
                // it. `read_line` has already consumed the offending bytes (up
                // to and including the newline) even though it refused to append
                // them, so the reader is positioned at the next line. The notice
                // goes out as a `tracing` warning so a host that installs a
                // subscriber routes it like every other diagnostic.
                tracing::warn!(
                    source = "KrakenCsvSource",
                    symbol,
                    error = %err,
                    reason = "non_utf8_line",
                    "skipping non-UTF-8 line"
                );
                continue;
            }
            Err(err) => {
                // A genuine mid-file read error truncates the stream. The
                // streaming contract returns Option, so we still end with None -
                // but no longer silently: surface the error so a partial replay
                // is distinguishable from a complete one.
                tracing::warn!(
                    source = "KrakenCsvSource",
                    symbol,
                    error = %err,
                    reason = "read_error",
                    "read error, truncating stream"
                );
                return None;
            }
            Ok(_) => {}
        }
        if let Some(t) = parse_kraken_line(symbol, buf) {
            if let Some(last) = *last_ts
                && t.ts_event < last
            {
                // A backward-stepping row would break the ascending assumption
                // every consumer (MergeSource's k-way merge, replay pacing)
                // relies on. Skip it and keep reading rather than emit it and
                // silently let time run backwards downstream.
                tracing::warn!(
                    source = "KrakenCsvSource",
                    symbol,
                    ts_event = t.ts_event,
                    last_ts = last,
                    reason = "out_of_order_row",
                    "skipping out-of-order row"
                );
                continue;
            }
            *last_ts = Some(t.ts_event);
            return Some(t);
        }
        // malformed line - skip and keep reading
    }
}

/// In-memory tick source for tests and the wiring skeleton.
pub struct MemorySource {
    ticks: std::vec::IntoIter<TickEvent>,
}

impl MemorySource {
    /// Build from a tick list, sorted into replay (timestamp) order.
    pub fn new(mut ticks: Vec<TickEvent>) -> Self {
        ticks.sort_by_key(TickEvent::ts_event);
        Self {
            ticks: ticks.into_iter(),
        }
    }
}

impl TickSource for MemorySource {
    fn next_tick(&mut self) -> Option<TickEvent> {
        self.ticks.next()
    }
}

// ----------------------------------------------------------------------------
// Multi-symbol k-way merge
// ----------------------------------------------------------------------------

/// Merges several already-time-ordered sources into one time-ordered stream.
///
/// Each input file is sorted ascending. A linear scan of the per-source heads
/// yields a global ordering with one buffered tick per source. It belongs to
/// the heterogeneous event lineage: the serving path reads one river through
/// [`RiverSource`] and positions it with a one-record [`Pushback`], and the
/// offline CSV intake may merge several sources here.
///
/// Four behaviours here are contracts, not incidental implementation, and a
/// 2026-08 proposal to delete this type as redundant was rejected on exactly
/// that ground - the offline intake path depends on all four:
///
/// - The merge itself: the emitted stream is globally time-ordered across
///   sources, not merely per-source ordered.
/// - The index tie-break: equal timestamps resolve by source index, so a merge
///   over the same inputs in the same order is deterministic rather than
///   arbitrary.
/// - Fault latching: a child fault is absorbed once and made terminal
///   ([`Self::latch_fault`] clears every head), so a faulted merge yields
///   `None` forever instead of silently continuing on the surviving sources
///   and presenting a hole as a legitimate end of stream. The latch is the only
///   mechanism that ends a merge: [`Self::starting_at`] positions every child
///   even when an earlier one faults, so no child is ever left at its origin.
/// - The inclusive one-tick seek buffer: [`Self::starting_at`] seeks each child
///   and retains the first tick at or after `start_ts` as that child's head, so
///   a tick landing exactly on the seek instant is emitted rather than
///   consumed by the positioning. [`TickSource::seek_to`]'s `>= start_ts` is
///   the other half of that contract.
pub struct MergeSource {
    sources: Vec<Box<dyn TickSource>>,
    heads: Vec<Option<TickEvent>>,
    fault: Option<TickFault>,
}

impl MergeSource {
    pub fn new(sources: Vec<Box<dyn TickSource>>) -> Self {
        Self::starting_at(sources, None)
    }

    /// Build a merge that begins at `start_ts`, seeking each child before the
    /// first merge head is buffered.
    pub fn starting_at(sources: Vec<Box<dyn TickSource>>, start_ts: Option<u64>) -> Self {
        let heads = sources.iter().map(|_| None).collect();
        let mut s = Self {
            sources,
            heads,
            fault: None,
        };
        // Every child is positioned, faulted or not, and the latch happens
        // only after the whole pass. The loop used to `break` on the first fault,
        // leaving the tail of `sources` un-seeked while `latch_fault` cleared
        // the heads - two mechanisms doing one job, and only the second of them
        // load-bearing. It was harmless exactly as long as a latched fault stays
        // terminal; the moment anything makes one recoverable, a merge would
        // resume on children still parked at their origin rather than at
        // `start_ts`, and silently emit ticks from before the requested start.
        // Positioning everything costs one pass over a handful of sources at
        // construction and cannot leave that state behind.
        let mut first_fault = None;
        for i in 0..s.sources.len() {
            s.heads[i] = match start_ts {
                Some(ts) => s.sources[i].seek_to(ts),
                None => s.sources[i].next_tick(),
            };
            if s.heads[i].is_none()
                && let Some(fault) = s.sources[i].fault()
                && first_fault.is_none()
            {
                first_fault = Some(fault);
            }
        }
        if let Some(fault) = first_fault {
            s.latch_fault(fault);
        }
        s
    }

    fn latch_fault(&mut self, fault: TickFault) {
        self.fault = Some(fault);
        self.heads.fill(None);
    }
}

impl TickSource for MergeSource {
    fn next_tick(&mut self) -> Option<TickEvent> {
        if self.fault.is_some() {
            return None;
        }
        // Pick the source whose buffered head has the smallest timestamp.
        let pick = self
            .heads
            .iter()
            .enumerate()
            .filter_map(|(i, h)| h.as_ref().map(|t| (i, t.ts_event())))
            .min_by_key(|&(_, ts)| ts)
            .map(|(i, _)| i)?;
        let out = self.heads[pick].take();
        self.heads[pick] = self.sources[pick].next_tick();
        if self.heads[pick].is_none()
            && let Some(fault) = self.sources[pick].fault()
        {
            self.latch_fault(fault);
            return None;
        }
        out
    }

    fn fault(&self) -> Option<TickFault> {
        self.fault
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mogwai_protocol::Side;

    fn trade(sym: &str, ts: u64) -> TickEvent {
        TickEvent::Trade(TradeTick {
            symbol: sym.into(),
            price: Decimal::from(100),
            size: Decimal::from(1),
            aggressor: AggressorSide::NoAggressor,
            ts_event: ts,
        })
    }

    fn trade_at(sym: &str, ts: u64, price: i64) -> TickEvent {
        TickEvent::Trade(TradeTick {
            symbol: sym.into(),
            price: Decimal::from(price),
            size: Decimal::from(1),
            aggressor: AggressorSide::NoAggressor,
            ts_event: ts,
        })
    }

    fn aggressor_of(tick: &TickEvent) -> AggressorSide {
        match tick {
            TickEvent::Trade(t) => t.aggressor,
            TickEvent::Quote(_) => unreachable!("test only feeds trades"),
        }
    }

    #[test]
    fn memory_source_replays_in_time_order() {
        let mut src = MemorySource::new(vec![trade("A", 30), trade("A", 10), trade("A", 20)]);
        let order: Vec<u64> =
            std::iter::from_fn(|| src.next_tick().map(|t| t.ts_event())).collect();
        assert_eq!(order, vec![10, 20, 30]);
    }

    struct FaultAfterFirst {
        first: Option<TickEvent>,
        faulted: bool,
    }

    impl TickSource for FaultAfterFirst {
        fn next_tick(&mut self) -> Option<TickEvent> {
            if let Some(tick) = self.first.take() {
                return Some(tick);
            }
            self.faulted = true;
            None
        }

        fn fault(&self) -> Option<TickFault> {
            self.faulted
                .then_some(TickFault::Arrival(ArrivalRefusal::NoOpenExposure {
                    from_ns: 42,
                }))
        }
    }

    #[test]
    fn merge_source_latches_a_child_fault_and_discards_other_heads() {
        let faulting = FaultAfterFirst {
            first: Some(trade("fault", 10)),
            faulted: false,
        };
        let healthy = MemorySource::new(vec![trade("healthy", 20), trade("healthy", 30)]);
        let mut merged = MergeSource::new(vec![Box::new(faulting), Box::new(healthy)]);

        assert!(merged.next_tick().is_none());
        assert_eq!(
            merged.fault(),
            Some(TickFault::Arrival(ArrivalRefusal::NoOpenExposure {
                from_ns: 42,
            }))
        );
        assert!(merged.next_tick().is_none());
    }

    /// Refuses to produce a head at all, and records where it was positioned.
    struct RecordsItsSeek {
        seeked_to: std::rc::Rc<std::cell::Cell<Option<u64>>>,
    }

    impl TickSource for RecordsItsSeek {
        fn next_tick(&mut self) -> Option<TickEvent> {
            None
        }

        fn seek_to(&mut self, start_ts: u64) -> Option<TickEvent> {
            self.seeked_to.set(Some(start_ts));
            None
        }
    }

    /// The state a fault leaves behind, asserted on the child rather than on
    /// the merge's output - a merge whose heads were cleared reports `None`
    /// either way, so an output-only test cannot tell a positioned child from
    /// an un-seeked one. That is the shape this arc keeps finding: a thing that
    /// reads as covered and is not.
    #[test]
    fn a_faulting_child_does_not_leave_its_siblings_un_seeked() {
        let seeked_to = std::rc::Rc::new(std::cell::Cell::new(None));
        let faulting = FaultAfterFirst {
            first: None,
            faulted: false,
        };
        let watcher = RecordsItsSeek {
            seeked_to: std::rc::Rc::clone(&seeked_to),
        };
        let merged =
            MergeSource::starting_at(vec![Box::new(faulting), Box::new(watcher)], Some(25));

        assert_eq!(
            merged.fault(),
            Some(TickFault::Arrival(ArrivalRefusal::NoOpenExposure {
                from_ns: 42,
            })),
            "the first child's fault must still be the latched one"
        );
        assert_eq!(
            seeked_to.get(),
            Some(25),
            "a sibling behind a faulting child was never positioned"
        );
    }

    #[test]
    fn parses_integer_and_fractional_timestamps() {
        assert_eq!(
            parse_kraken_ts("1743439968"),
            Some(1_743_439_968_000_000_000)
        );
        assert_eq!(
            parse_kraken_ts("1660044887.5"),
            Some(1_660_044_887_500_000_000)
        );
        assert_eq!(parse_kraken_ts("1.123456789"), Some(1_123_456_789));
        assert_eq!(parse_kraken_ts("notanumber"), None);
    }

    #[test]
    fn fractional_timestamp_with_multibyte_char_does_not_panic() {
        // Regression: `frac[..frac.len().min(9)]` used to slice by byte index
        // regardless of char boundaries. "12345678é9" is 11 bytes with `é`
        // straddling bytes 8..10, so a naive byte-9 slice lands mid-character.
        // The field is correctly rejected (non-digit), but must not panic.
        assert_eq!(parse_kraken_ts("1.12345678é9"), None);
    }

    #[test]
    fn fractional_timestamp_rejects_trailing_garbage() {
        // Previously the field was truncated to 9 digits before validation, so
        // garbage past digit 9 was silently discarded instead of failing the
        // field like garbage within the first 9 digits already did.
        assert_eq!(parse_kraken_ts("1.123456789xyzzy"), None);
    }

    #[test]
    fn parses_kraken_trade_line() {
        let t = parse_kraken_line("XBTUSD", "1743439968,4.8000000,2.63045\n").unwrap();
        assert_eq!(t.symbol.as_ref(), "XBTUSD");
        assert_eq!(t.price, Decimal::from_str("4.8000000").unwrap());
        assert_eq!(t.size, Decimal::from_str("2.63045").unwrap());
        assert_eq!(t.aggressor, AggressorSide::NoAggressor);
        assert_eq!(t.ts_event, 1_743_439_968_000_000_000);
        // order side is unaffected by trade aggressor representation
        assert_ne!(Side::Buy, Side::Sell);
    }

    #[test]
    fn blank_and_malformed_lines_are_skipped() {
        assert!(parse_kraken_line("X", "").is_none());
        assert!(parse_kraken_line("X", "   ").is_none());
        assert!(parse_kraken_line("X", "1743439968,onlytwo").is_none());
    }

    #[test]
    fn nonpositive_price_or_size_is_rejected() {
        assert!(parse_kraken_line("X", "1743439968,-4.8,2.6").is_none());
        assert!(parse_kraken_line("X", "1743439968,4.8,0").is_none());
        assert!(parse_kraken_line("X", "1743439968,0,2.6").is_none());
    }

    #[test]
    fn non_utf8_line_is_skipped_not_fatal() {
        // Regression: a non-UTF-8 line made `read_line` return
        // `ErrorKind::InvalidData`, which used to be handled as a fatal read
        // error truncating the whole stream - so one bad byte dropped every
        // valid trade after it, unlike every other malformed-row case which is
        // skipped. Now it skips-with-warn, so a valid trade after the bad line
        // still comes through.
        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"1743439968,4.8,2.6\n");
        data.extend_from_slice(&[0xff, 0xfe, b'g', b'a', b'r', b'b', b'\n']); // invalid UTF-8
        data.extend_from_slice(b"1743439969,4.9,2.7\n");
        let mut reader = std::io::Cursor::new(data);
        let mut buf = String::new();
        let mut last_ts = None;

        let first =
            read_next_trade(&mut reader, &mut buf, "X", &mut last_ts).expect("first trade parses");
        assert_eq!(first.ts_event, 1_743_439_968_000_000_000);
        // The non-UTF-8 line between the two trades is skipped, not fatal.
        let second =
            read_next_trade(&mut reader, &mut buf, "X", &mut last_ts).expect("second trade parses");
        assert_eq!(second.ts_event, 1_743_439_969_000_000_000);
        assert!(read_next_trade(&mut reader, &mut buf, "X", &mut last_ts).is_none());
    }

    #[test]
    fn merge_interleaves_symbols_by_timestamp() {
        let a = Box::new(MemorySource::new(vec![trade("A", 10), trade("A", 40)]));
        let b = Box::new(MemorySource::new(vec![
            trade("B", 20),
            trade("B", 30),
            trade("B", 50),
        ]));
        let mut m = MergeSource::new(vec![a, b]);
        let mut seen = Vec::new();
        while let Some(t) = m.next_tick() {
            let TickEvent::Trade(tt) = t else {
                unreachable!()
            };
            seen.push((tt.symbol, tt.ts_event));
        }
        assert_eq!(
            seen,
            vec![
                ("A".into(), 10),
                ("B".into(), 20),
                ("B".into(), 30),
                ("A".into(), 40),
                ("B".into(), 50),
            ]
        );
    }

    /// The merge's tie rule is documented explicitly, so it is pinned rather than left to
    /// `min_by_key`'s first-minimum guarantee being remembered by the next
    /// reader. Equal timestamps come out in source-index order, which is what
    /// makes a multi-source offline merge deterministic across runs.
    #[test]
    fn merge_breaks_timestamp_ties_by_source_index() {
        let a = Box::new(MemorySource::new(vec![trade("A", 10), trade("A", 10)]));
        let b = Box::new(MemorySource::new(vec![trade("B", 10)]));
        let c = Box::new(MemorySource::new(vec![trade("C", 10)]));
        let mut m = MergeSource::new(vec![b, a, c]);
        let mut seen = Vec::new();
        while let Some(TickEvent::Trade(tt)) = m.next_tick() {
            seen.push(tt.symbol);
        }
        assert_eq!(
            seen,
            vec!["B".into(), "A".into(), "A".into(), "C".into()],
            "source 0 first, then source 1's whole tie run, then source 2"
        );
    }

    #[test]
    fn seek_to_skips_prefix_and_returns_first_in_window() {
        let mut src = MemorySource::new(vec![
            trade("A", 10),
            trade("A", 20),
            trade("A", 30),
            trade("A", 40),
        ]);

        assert_eq!(src.seek_to(25).map(|t| t.ts_event()), Some(30));
        assert_eq!(src.next_tick().map(|t| t.ts_event()), Some(40));
        assert!(src.next_tick().is_none());
    }

    #[test]
    fn seek_to_past_end_returns_none() {
        let mut src = MemorySource::new(vec![
            trade("A", 10),
            trade("A", 20),
            trade("A", 30),
            trade("A", 40),
        ]);

        assert!(src.seek_to(999).is_none());
    }

    #[test]
    fn identity_permutation_leaves_aggressor_untouched() {
        let mut perm = Identity;
        let out = perm.apply(trade_at("XBTUSD", 10, 100));
        assert_eq!(aggressor_of(&out), AggressorSide::NoAggressor);
    }

    #[test]
    fn tick_rule_first_trade_is_neutral() {
        let mut perm = TickRuleAggressor::new();
        let out = perm.apply(trade_at("XBTUSD", 10, 100));
        assert_eq!(aggressor_of(&out), AggressorSide::NoAggressor);
    }

    #[test]
    fn tick_rule_reuses_the_trade_symbol_allocation() {
        let symbol: Symbol = "XBTUSD".into();
        let tick = TickEvent::Trade(TradeTick {
            symbol: std::sync::Arc::clone(&symbol),
            price: Decimal::from(100),
            size: Decimal::ONE,
            aggressor: AggressorSide::NoAggressor,
            ts_event: 10,
        });
        let mut perm = TickRuleAggressor::new();
        let TickEvent::Trade(out) = perm.apply(tick) else {
            unreachable!()
        };
        assert!(std::sync::Arc::ptr_eq(&symbol, &out.symbol));
        // The permuter's own carried state reuses the same allocation for its
        // map key. This was `strong_count == 3` - the local, the outgoing tick
        // and the map key - which counts the handles rather than naming them,
        // so any change in how the tick is moved through `apply` breaks it
        // without a defect. `ptr_eq` on the key says what the count was there
        // for and cannot be moved by the plumbing.
        let (key, _) = perm
            .state
            .get_key_value(&symbol)
            .expect("the first trade of a symbol inserts its carried state");
        assert!(std::sync::Arc::ptr_eq(&symbol, key));
    }

    #[test]
    fn tick_rule_classifies_up_and_down_ticks() {
        let mut perm = TickRuleAggressor::new();
        perm.apply(trade_at("XBTUSD", 10, 100)); // first, neutral
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("XBTUSD", 20, 101))),
            AggressorSide::Buyer
        );
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("XBTUSD", 30, 100))),
            AggressorSide::Seller
        );
    }

    #[test]
    fn tick_rule_unchanged_price_inherits_prior_side() {
        let mut perm = TickRuleAggressor::new();
        perm.apply(trade_at("XBTUSD", 10, 100)); // neutral
        perm.apply(trade_at("XBTUSD", 20, 101)); // buyer (uptick)
        // unchanged price inherits the prior (buyer) classification
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("XBTUSD", 30, 101))),
            AggressorSide::Buyer
        );
        perm.apply(trade_at("XBTUSD", 40, 100)); // seller (downtick)
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("XBTUSD", 50, 100))),
            AggressorSide::Seller
        );
    }

    #[test]
    fn tick_rule_unchanged_price_after_neutral_first_stays_neutral() {
        let mut perm = TickRuleAggressor::new();
        perm.apply(trade_at("XBTUSD", 10, 100)); // neutral, no predecessor
        // second trade at the same price has no direction to inherit yet
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("XBTUSD", 20, 100))),
            AggressorSide::NoAggressor
        );
    }

    #[test]
    fn tick_rule_tracks_symbols_independently() {
        let mut perm = TickRuleAggressor::new();
        perm.apply(trade_at("XBTUSD", 10, 100));
        perm.apply(trade_at("ETHUSD", 15, 50));
        // XBT upticks while ETH downticks - neither price level bleeds into the other
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("XBTUSD", 20, 101))),
            AggressorSide::Buyer
        );
        assert_eq!(
            aggressor_of(&perm.apply(trade_at("ETHUSD", 25, 49))),
            AggressorSide::Seller
        );
    }

    #[test]
    fn merge_starting_at_windows_each_source() {
        let a = Box::new(MemorySource::new(vec![trade("A", 10), trade("A", 40)]));
        let b = Box::new(MemorySource::new(vec![
            trade("B", 20),
            trade("B", 30),
            trade("B", 50),
        ]));
        let mut m = MergeSource::starting_at(vec![a, b], Some(25));
        let order: Vec<u64> = std::iter::from_fn(|| m.next_tick().map(|t| t.ts_event())).collect();

        assert_eq!(order, vec![30, 40, 50]);
    }
}
