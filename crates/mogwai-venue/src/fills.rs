// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! Trades-only tape reading for the venue's fill band: the sweep walk that
//! decides resting limits, and the volatility reading that sizes the band a
//! trigger is drawn from.

pub(crate) use mogwai_data::Walk;
use mogwai_data::{TriggerScan, VOL_WINDOW_NS};
use mogwai_engine::{MarketReading, PendingScan};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::sync::Mutex;

use crate::source;
#[cfg(test)]
use crate::source::InstrumentProfiles;

/// Ticks one sweep pass may drain per symbol before it reports where it got to
/// and stops. Positioning refuses a target the checkpoint extension cap did
/// not reach, but once positioned `GeneratedSource` never ends, so the drain
/// needs its own budget or a far-from-market order walks forever.
///
/// The original 5,000,000 cap covered ordinary multi-hour gaps of roughly
/// 700,000 ticks. Protocol 7 raised it to 282,000,000 on the required-reach
/// rule; protocol 8 to 1,434,000,000 and protocol 10 to 5,799,000,000 on
/// the doubling rule against their measured expansions. Protocol 11's
/// session refit measures an 11/10 p99.9 window ratio of 1.13, and the
/// standing rule - prior times ratio times two, next-million rounding,
/// above the 281,678,600-frame required reach - lands here. Either way a
/// complete supported window is never refused as truncated.
///
/// This is a refusal ceiling, not an acceptable latency. At the measured 2.9M
/// synthesis ticks per second, exhausting it would occupy a blocking worker
/// for over an hour. `SWEEP_DRAIN_WARN_TICKS` therefore remains separate
/// and preserves the old operational warning point.
pub(crate) const SWEEP_DRAIN_BUDGET: usize = 13_110_000_000;

/// Latency diagnostic, intentionally independent of the refusal budget.
/// Protocol 7's required-reach rule enlarged the refusal ceiling to cover a
/// maximum-surge 300-second window; scaling this warning with that ceiling
/// would silence the original signal until the synchronous sweep had already
/// monopolized its worker for an unacceptable interval. This preserves the
/// old 5,000,000-budget warning point exactly.
const SWEEP_DRAIN_WARN_TICKS: usize = 2_500_000;

/// One-entry memo of the volatility-band half of an acceptance-time reading.
///
/// Why it exists: `read_market` walks `VOL_WINDOW_NS` (300 s) of tape, which at
/// the raw-fill cadence is ~15,000 prints instead of the ~32 the print-layer
/// generator produced. Every priced submit paid that walk; a burst of submits
/// inside one sweep interval paid it once per order.
///
/// It is lever two of the keep/revert rule on
/// `read_market_latency_stays_within_submit_budget`, which named exactly this
/// ("caching one reading per symbol per sweep interval and serving submits from
/// it, which is sound because the band is a coarse scale rather than a
/// per-microsecond quantity"). Lever one, re-scoping the reading, was never
/// taken and no longer needs to be: the miss itself is served from the boat's
/// resident `crate::vol_window::VolWindow` wherever that window can prove
/// coverage, and pays the tape walk only as the fallback (a cold boat's first
/// `VOL_WINDOW_NS`, a bucket the pacing has not proven, `speed = 0.0`).
///
/// Only the queue-position band is bucketed. Each returned reading composes it
/// with the last quote at or before the exact requested `ts`, served from the
/// boat's retained quote series where coverage is proven and from a tape walk
/// otherwise. A repeated exact instant is memoized too. Marketability and book
/// crossing therefore never consult the bucket's stale touch.
///
/// One boat owns one memo for its river. The bucket is a function of that
/// boat's clock, and the walk it saves is a walk of that river only. The lock
/// is held across the walk deliberately: two passengers landing in the same
/// bucket then pay for one walk rather than two, which is the whole point.
/// Callers already run this on `spawn_blocking`.
pub(crate) struct MarketReadingCache {
    /// The one river this memo is allowed to hold a reading for. Set at
    /// construction, never compared per read: it is the cache's identity, not
    /// a per-entry tag. Binding it here rather than taking it per read makes
    /// mis-keying unrepresentable instead of merely unreachable.
    ///
    /// A key rather than a label, and the difference is the whole claim. This
    /// held a symbol, and a symbol will name several rivers once generator
    /// havoc enters river identity - so the binding would have been to an
    /// instrument rather than to water, and the memo could have answered a
    /// passenger on the surged river with a reading taken from the clean one.
    /// The doc above was already written as though it bound water; now it does.
    river: source::RiverKey,
    entry: Mutex<Option<CachedMarketReading>>,
    #[cfg(test)]
    walks: std::sync::atomic::AtomicU64,
}

struct CachedMarketReading {
    bucket_ns: u64,
    mult_bits: u64,
    max_ticks: u32,
    band_ticks: u32,
    exact_ts: Option<u64>,
    exact_reading: Option<MarketReading>,
}

impl MarketReadingCache {
    pub(crate) fn for_river(river: source::RiverKey) -> Self {
        Self {
            river,
            entry: Mutex::new(None),
            #[cfg(test)]
            walks: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The reading for `ts`'s sweep-interval bucket, served in preference
    /// order: the memo, then the boat's resident window when one is passed and
    /// can prove coverage, then the tape walk. The window and the walk are one
    /// estimator (`vol_window`'s module doc carries the identity argument), so
    /// which of the two answered is invisible in the reading - only the cost
    /// differs, and `walks()` counts the walks so a test can pin the split.
    pub(crate) fn read(
        &self,
        ts: u64,
        rivers: &source::Rivers,
        mult: f64,
        max_ticks: u32,
        interval_ms: u64,
        vol: Option<&crate::vol_window::VolWindow>,
    ) -> Option<MarketReading> {
        let width_ns = interval_ms.saturating_mul(1_000_000).max(1);
        let bucket_ns = ts / width_ns * width_ns;
        let mult_bits = mult.to_bits();
        let mut entry = self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The exact-instant memo is keyed on the band's parameters as well as
        // on `ts`, not on `ts` alone: the reading it holds carries a band
        // computed under one `mult` and `max_ticks`, and serving it back after
        // either moved would answer the new configuration with the old band.
        if let Some(cached) = entry.as_ref()
            && cached.exact_ts == Some(ts)
            && cached.bucket_ns == bucket_ns
            && cached.mult_bits == mult_bits
            && cached.max_ticks == max_ticks
        {
            return cached.exact_reading.clone();
        }
        let cached_band = if let Some(cached) = entry.as_ref()
            && cached.bucket_ns == bucket_ns
            && cached.mult_bits == mult_bits
            && cached.max_ticks == max_ticks
        {
            cached.band_ticks
        } else {
            let resident_band = vol.and_then(|window| {
                // This must stay the same budget `read_market` passes to the tape
                // walk. The window may answer only where that walk would answer.
                window.read(
                    bucket_ns.saturating_sub(VOL_WINDOW_NS),
                    bucket_ns,
                    SWEEP_DRAIN_BUDGET,
                )
            });
            let band_ticks = match resident_band {
                Some(answer) => answer
                    .and_then(|vol| band_ticks(&self.river, rivers, &vol, mult, max_ticks))
                    .unwrap_or(0),
                None => {
                    #[cfg(test)]
                    self.walks
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    read_band(&self.river, bucket_ns, rivers, mult, max_ticks).unwrap_or(0)
                }
            };
            *entry = Some(CachedMarketReading {
                bucket_ns,
                mult_bits,
                max_ticks,
                band_ticks,
                exact_ts: None,
                exact_reading: None,
            });
            band_ticks
        };
        drop(entry);
        let book = match vol.and_then(|window| window.book_at(ts, SWEEP_DRAIN_BUDGET)) {
            Some(book) => book?,
            None => read_book(&self.river, ts, rivers)?,
        };
        let last_px = vol
            .and_then(|window| window.last_trade_at(ts))
            .or_else(|| read_last(&self.river, ts, rivers))?;
        let profile = rivers.resolve_profile(self.river.symbol()).ok()?;
        let composed = MarketReading {
            bid_px: book.bid_px,
            ask_px: book.ask_px,
            bid_sz: book.bid_sz,
            ask_sz: book.ask_sz,
            ts_ns: book.ts_ns,
            band_ticks: cached_band,
            last_px,
            depth: profile.resolved_ladder(),
        };
        let mut entry = self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only onto the entry this reading's band actually came from. Another
        // thread may have replaced it against a different bucket or a different
        // multiplier while the book read ran outside the lock, and stamping the
        // exact memo onto that one would pair this instant with a band it was
        // not composed with.
        if let Some(cached) = entry.as_mut()
            && cached.bucket_ns == bucket_ns
            && cached.mult_bits == mult_bits
            && cached.max_ticks == max_ticks
        {
            cached.exact_ts = Some(ts);
            cached.exact_reading = Some(composed.clone());
        }
        Some(composed)
    }

    /// Walks actually performed. The memo's hit/miss split is invisible in the
    /// returned value - a hit and a miss return the same reading - so this is
    /// the only way a test can gate the memo without timing it. The increment
    /// happens inside the entry lock, on the same critical section that
    /// performs the walk, and this reader takes that lock too, so a concurrent
    /// reader cannot observe a count that disagrees with the number of
    /// `read_market` calls made.
    #[cfg(test)]
    pub(crate) fn walks(&self) -> u64 {
        let _entry = self
            .entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.walks.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A history source positioned at `start`, or `None` with the reason recorded.
///
/// The sweep paths have nothing useful to do with a synthesis failure - they
/// leave their frontier unadvanced and retry next pass - but "nothing useful to
/// do" must not become silence, which is the failure mode the river registry
/// exists to delete.
///
/// Exactly one refusal is quiet: a funding-barred shape is a standing
/// configuration state for the whole run, already refused loudly at every bind,
/// so warning about it once per sweep pass is noise and nothing else. Every
/// other refusal - an illegal symbol reaching the sweep, a resolved shape that
/// does not validate, an exhausted river cap, a key mismatch, a blown reach -
/// is logged at `warn` naming the symbol.
fn history_or_warn(
    rivers: &source::Rivers,
    river: &source::RiverKey,
    start: u64,
    what: &'static str,
) -> Option<Box<dyn mogwai_data::RiverSource>> {
    let symbol = river.symbol();
    match rivers.history_source(river, Some(start)) {
        Ok(source) => Some(source),
        Err(source::MaterializeRefusal::Resolve(source::ResolveRefusal::FundingBarred {
            ..
        })) => None,
        Err(error) => {
            tracing::warn!(symbol, %error, "{what}");
            None
        }
    }
}

/// Decide every scan on one symbol in one walk of the clean river.
///
/// One walk per symbol, not per order: every resting limit on a symbol shares
/// the same river and the same pass span, so a per-order walk would pay a
/// checkpoint restore and a process-wide mutex acquisition per order per
/// interval - fifty resting limits at 100 ms would be five hundred restores a
/// second contending with `/trades` and market-price stamping. The scans'
/// `from_ns` may differ (orders rest at different instants); the walk starts at
/// the earliest and each scan judges only ticks after its own bound.
///
/// The canonical river realization. A run-level `MarketRegime` fixes its tape
/// identity, and a `FlowSurge` arm names a river of its own through the
/// `RiverKey`, so subscribed prints, history and trigger decisions on one key
/// agree.
///
/// Composed from the same `Rivers::history_source` the `/trades` cursor pages
/// through, so the prints deciding a fill are the prints the consumer can fetch
/// and check. `None` when the positioning seek could not reach the earliest
/// bound; the caller then leaves every frontier unadvanced rather than treating
/// an unreachable span as a span nothing triggered in.
///
/// Synchronous and CPU-bound. Callers run it on `spawn_blocking`, as the
/// `/trades` handler already does for the same synthesis.
///
/// The walk itself is `mogwai_data::scan_triggers`; this function is the
/// composition - it builds the source, converts the engine's `PendingScan` to
/// the tape-shaped `TriggerScan` the walk takes, and applies the venue's
/// drain budget. The conversion is one allocation per symbol per pass and is
/// deliberate: `mogwai-data` does not depend on `mogwai-engine` (the dependency
/// runs the other way, through this crate) and the engine's scan additionally
/// carries the order identity and revision the tape has no business seeing.
pub(crate) fn scan_triggers(
    river: &source::RiverKey,
    scans: &[PendingScan],
    to_ns: u64,
    rivers: &source::Rivers,
) -> Option<Walk> {
    scan_triggers_with_budget(river, scans, to_ns, rivers, SWEEP_DRAIN_BUDGET)
}

/// Read the exact trade extremes in one half-open sweep continuation.
///
/// Unpaced tape publication can run arbitrarily ahead of its boat clock, so
/// its tape-thread accumulator cannot describe the clock-bounded span the
/// engine is allowed to observe. The sweeper regenerates that short span from
/// the same river instead. The outer `None` is a failed read - including a
/// river that faulted inside the span, which proves nothing about the rest of
/// it; the inner `None` is the ordinary answer that the span contained no
/// trade.
pub(crate) fn price_span(
    river: &source::RiverKey,
    from_ns: u64,
    to_ns: u64,
    rivers: &source::Rivers,
) -> Option<Option<crate::extremes::PriceSpan>> {
    let mut source = history_or_warn(
        rivers,
        river,
        from_ns.saturating_add(1),
        "price-extremes scan could not read its river",
    )?;
    let mut span = None;
    let mut drained = 0usize;
    while drained < SWEEP_DRAIN_BUDGET {
        let Some(record) = source.next_record() else {
            if let Some(fault) = source.fault() {
                tracing::warn!(
                    symbol = river.symbol(),
                    ?fault,
                    "price-extremes scan hit a river fault"
                );
                return None;
            }
            break;
        };
        if record.ts() > to_ns {
            return Some(span);
        }
        drained += 1;
        if let mogwai_data::Record::Trade(trade) = record {
            let price = source.scale().price(trade.px);
            match &mut span {
                Some(span) => {
                    span.fold(price, trade.ts);
                }
                slot @ None => {
                    *slot = Some(crate::extremes::PriceSpan::of(price, trade.ts));
                }
            }
        }
    }
    if drained == SWEEP_DRAIN_BUDGET {
        tracing::warn!(
            symbol = river.symbol(),
            budget = SWEEP_DRAIN_BUDGET,
            "price-extremes scan exhausted its drain budget"
        );
        return None;
    }
    Some(span)
}

fn scan_triggers_with_budget(
    river: &source::RiverKey,
    scans: &[PendingScan],
    to_ns: u64,
    rivers: &source::Rivers,
    budget: usize,
) -> Option<Walk> {
    let earliest = scans.iter().map(|scan| scan.from_ns).min()?;
    let mut source = history_or_warn(
        rivers,
        river,
        earliest.saturating_add(1),
        "fill scan could not read its river",
    )?;
    let mapped: Vec<_> = scans
        .iter()
        .map(|scan| TriggerScan {
            side: scan.side,
            px: scan.px,
            kind: scan.kind,
            from_ns: scan.from_ns,
        })
        .collect();
    let mut walk = mogwai_data::scan_triggers(source.as_mut(), &mapped, to_ns, budget);
    // A faulted walk still reports the frontier it proved before the fault,
    // and the caller advances to exactly that and no further, so the fault
    // cannot retire a span the river never produced. It is named here because
    // nothing downstream of the walk would otherwise say why the frontier
    // stopped moving.
    if let Some(fault) = walk.fault {
        tracing::warn!(
            symbol = river.symbol(),
            ?fault,
            reached_ns = walk.reached_ns,
            "fill scan stopped on a river fault"
        );
    }
    if let Some(instant) = walk.overfull_ns {
        tracing::warn!(
            symbol = river.symbol(),
            instant,
            cap = mogwai_data::INSTANT_RECORD_CAP,
            "fill scan met an instant with more records than it will finish; \
             the frontier cannot pass it"
        );
    }
    // The walk read the river; only this side of the seam can resolve the
    // instrument. Stamping the ladder here is what turns the walk's unresolved
    // books into ones the engine may cross, and it is the same resolution the
    // arrival path's `MarketReading` carries, so the two paths cannot disagree
    // about an instrument's depth.
    let profile = rivers.resolve_profile(river.symbol()).ok()?;
    for hit in walk.hits.iter_mut().flatten() {
        if let Some(book) = hit.book.as_mut() {
            book.resolve_ladder(profile.resolved_ladder());
        }
    }
    if walk.drained > SWEEP_DRAIN_WARN_TICKS {
        tracing::warn!(
            symbol = river.symbol(),
            drained = walk.drained,
            budget,
            warning_threshold = SWEEP_DRAIN_WARN_TICKS,
            "one sweep pass crossed the independent latency warning threshold; \
             the pass is spending wall seconds inside a sweep interval"
        );
    }
    Some(walk)
}

/// What the venue reads off its own tape at a command instant: the last print
/// at or before `ts`, and the band half width in ticks that print's trailing
/// realized volatility prices.
///
/// One walk produces both, which is why the separate last-print walk the
/// penetration gate used is gone from this path:
///
/// ```text
/// band_ticks = clamp(floor(mult * horizon_return * last_px / increment),
///                    0, max_ticks)
/// ```
///
/// `horizon_return` carries the time dimension (see `mogwai_data::vol_reading`),
/// so one `mult` stays meaningful across instruments and cadences. `None`
/// whenever the reading would be untrue rather than imprecise - a cold
/// estimator, a truncated walk, or a price that will not convert. A refused
/// volatility half becomes a zero queue-position band; it never suppresses the
/// exact book half or changes a taking fill price.
///
/// Synchronous and CPU-bound; callers run it on `spawn_blocking`.
///
/// Test-only since the cache stopped calling it. The serving path composes a
/// bucketed band with a per-instant book read instead, and `read_band` and
/// `read_book` are the halves it walks; this whole-reading walk survives
/// because `fill_golden` needs the exact per-order reading at an arbitrary
/// instant with no boat resident. `cfg(test)` rather than an `allow(dead_code)`
/// so it cannot quietly become a second answer to "what is the market" on a
/// shipped path.
#[cfg(test)]
pub(crate) fn read_market(
    river: &source::RiverKey,
    ts: u64,
    rivers: &source::Rivers,
    mult: f64,
    max_ticks: u32,
) -> Option<MarketReading> {
    let from_ns = ts.saturating_sub(VOL_WINDOW_NS);
    let mut source = history_or_warn(
        rivers,
        river,
        from_ns.saturating_add(1),
        "market reading could not read its river",
    )?;
    let (vol, book) =
        mogwai_data::market_snapshot_reading(source.as_mut(), from_ns, ts, SWEEP_DRAIN_BUDGET)?;
    let profile = rivers.resolve_profile(river.symbol()).ok()?;
    let last_px = vol
        .as_ref()
        .map_or_else(|| read_last(river, ts, rivers), |v| Some(v.last_px))?;
    let band_ticks = vol
        .as_ref()
        .and_then(|reading| band_ticks(river, rivers, reading, mult, max_ticks))
        .unwrap_or(0);
    Some(MarketReading {
        bid_px: book.bid_px,
        ask_px: book.ask_px,
        bid_sz: book.bid_sz,
        ask_sz: book.ask_sz,
        ts_ns: book.ts_ns,
        band_ticks,
        last_px,
        depth: profile.resolved_ladder(),
    })
}

fn read_band(
    river: &source::RiverKey,
    ts: u64,
    rivers: &source::Rivers,
    mult: f64,
    max_ticks: u32,
) -> Option<u32> {
    let from_ns = ts.saturating_sub(VOL_WINDOW_NS);
    let mut source = history_or_warn(
        rivers,
        river,
        from_ns.saturating_add(1),
        "band reading could not read its river",
    )?;
    let reading = mogwai_data::vol_reading(source.as_mut(), from_ns, ts, SWEEP_DRAIN_BUDGET);
    Some(
        reading
            .as_ref()
            .and_then(|value| band_ticks(river, rivers, value, mult, max_ticks))
            .unwrap_or(0),
    )
}

fn read_book(
    river: &source::RiverKey,
    ts: u64,
    rivers: &source::Rivers,
) -> Option<mogwai_data::BookState> {
    let start = ts.saturating_sub(VOL_WINDOW_NS).saturating_add(1);
    let mut source = history_or_warn(
        rivers,
        river,
        start,
        "book reading could not read its river",
    )?;
    mogwai_data::book_reading(source.as_mut(), ts, SWEEP_DRAIN_BUDGET)
}

/// One volatility reading converted into the band the engine consumes. The one
/// implementation of that conversion, whether the reading came from the tape
/// walk above or from a boat's resident window - splitting it out is what keeps
/// the two sources indistinguishable past this point.
fn band_ticks(
    river: &source::RiverKey,
    rivers: &source::Rivers,
    reading: &mogwai_data::VolReading,
    mult: f64,
    max_ticks: u32,
) -> Option<u32> {
    // Resolved, not configured-only: this reading is taken for whatever symbol
    // a boat is serving, and after piece 13 that need not be one an operator
    // named. A configured-only lookup would silently drop the reading.
    let increment = rivers
        .resolve_profile(river.symbol())
        .ok()?
        .def
        .price_increment
        .to_f64()?;
    let last_px = reading.last_px.to_f64()?;
    let raw = mult * reading.horizon_return * last_px / increment;
    let ticks = if !raw.is_finite() || raw < 0.0 {
        0
    } else {
        raw.floor().min(f64::from(max_ticks)) as u32
    };
    Some(ticks)
}

/// The last print at or before `ts`, with no volatility reading attached.
///
/// Two callers, both wanting a price rather than a band. A price-less market
/// submit has to be stamped with a price for the protocol's own validator, and
/// `read_market` legitimately refuses (a cold estimator, a truncated walk) at
/// instants where a last print does exist. The fill sweeper's futures mark and
/// settlement prices come through here too, and for a different reason: those
/// feed unrealized P&L and margin, which is not a coarse scale, so they are read
/// at the exact instant instead of from `MarketReadingCache`'s per-interval
/// bucket. It is not a second answer to "what is the market" that fill
/// decisions may consult - every one of those goes through `read_market`.
pub(crate) fn read_last(
    river: &source::RiverKey,
    ts: u64,
    rivers: &source::Rivers,
) -> Option<Decimal> {
    rivers
        .last_trade_at_or_before(river, ts)
        .unwrap_or_else(|error| {
            let symbol = river.symbol();
            tracing::warn!(symbol, %error, "last-price reading could not read its river");
            None
        })
}

/// The one deterministic profile set every in-crate test reaching the run's
/// rivers shares. Lives outside the test module because the sweeper's tests
/// need the same rivers. Tests needing another identity construct another
/// registry.
#[cfg(test)]
pub(crate) fn test_profiles() -> InstrumentProfiles {
    InstrumentProfiles::from_profiles(vec![
        crate::config::profile_for_symbol("BTCUSDT").expect("BTCUSDT preset must resolve"),
    ])
}

/// Test-only label-to-key resolution for the fill readers.
///
/// Named apart from the production entry points on purpose: those take a
/// `RiverKey` so a fork cannot leave execution reading another river, and a
/// fixture with one river per label is the only place where a label is a
/// sufficient answer.
#[cfg(test)]
fn by_symbol(rivers: &source::Rivers, symbol: &str) -> source::RiverKey {
    rivers.test_key(symbol)
}

#[cfg(test)]
impl MarketReadingCache {
    fn for_symbol(symbol: &str, rivers: &source::Rivers) -> Self {
        Self::for_river(by_symbol(rivers, symbol))
    }
}

#[cfg(test)]
pub(crate) fn test_rivers() -> std::sync::Arc<source::Rivers> {
    rivers_over(test_profiles())
}

#[cfg(test)]
fn rivers_over(profiles: InstrumentProfiles) -> std::sync::Arc<source::Rivers> {
    source::Rivers::new(
        source::TapeIdentity {
            seeds: mogwai_protocol::RunSeeds::from_run_seed(42),
            regime: None,
        },
        source::TAPE_ORIGIN_NS,
        std::sync::Arc::new(profiles),
    )
}

/// The shipped BTCUSDT shape plus a second spot shape that is fully resolvable -
/// a real def, real scalars, a real session profile. Fully resolvable is the
/// point: a registry test run against a symbol the profile table does not carry
/// would pass against a `profiles.get` lookup that never keyed a chain at all.
///
/// Both profiles come out of `config::profile_for_symbol`, which resolves an
/// unnamed symbol onto the default bundle and stamps the requested label onto
/// the def, so the two differ in nothing but that label - identical scalars,
/// identical session profile. Hand-building the second shape instead, as this
/// fixture once did, left its `top_sizes` and precision quietly different and
/// would have made a distinct-prints assertion prove nothing about seeding.
/// Verified by reverting `generator`'s label to `""` as a text edit: the two
/// rivers' first 32 prints then come out equal, so
/// `a_second_river_is_realized_under_its_own_def_and_chain` is observing the
/// symbol term in seed derivation and nothing else.
#[cfg(test)]
pub(crate) fn test_rivers_with_a_second_symbol() -> std::sync::Arc<source::Rivers> {
    rivers_over(InstrumentProfiles::from_profiles(vec![
        crate::config::profile_for_symbol("BTCUSDT").expect("BTCUSDT preset must resolve"),
        crate::config::profile_for_symbol("SECOND").expect("SECOND must resolve through default"),
    ]))
}

#[cfg(test)]
mod tests {
    use mogwai_data::{Record, RiverSource};
    use mogwai_engine::PendingScan;
    use mogwai_protocol::Side;

    use super::*;

    const TEST_ORIGIN: u64 = source::TAPE_ORIGIN_NS + 86_400_000_000_000;

    /// One river index shared by every test here that only reads the clean
    /// BTCUSDT river. A fresh `Rivers` walks a dev build from the tape origin
    /// to `TEST_ORIGIN`, the end of the default one-day warmup and the only
    /// tape production fills read, which cost each test a cold day walk and
    /// made this module the lib binary's whole wall. Sharing is sound because
    /// the river is a pure function of seed and config whatever checkpoints
    /// exist, and every reader here positions with `Pushback::starting_at`,
    /// which seeks to its start before anything counts a drain. A test whose
    /// subject is cold reach, the registry, a measured wall, or a replay
    /// budget that charges for checkpoint layout builds `super::test_rivers()`
    /// fresh instead, as `vol_probe`, `read_market_latency_*` and
    /// `every_configured_symbol_gets_its_own_chain` do; cold reach itself is
    /// covered by the fresh-river tests in `source.rs`. The initializer warms
    /// through the latest instant these tests read so one test pays the walk
    /// and the rest take short checkpoint locks.
    fn profiles() -> std::sync::Arc<source::Rivers> {
        static SHARED: std::sync::OnceLock<std::sync::Arc<source::Rivers>> =
            std::sync::OnceLock::new();
        std::sync::Arc::clone(SHARED.get_or_init(|| {
            let rivers = super::test_rivers();
            let river = rivers.test_key("BTCUSDT");
            rivers
                .history_source(&river, Some(TEST_ORIGIN + 3_600_000_000_000))
                .expect("warm the shared river");
            rivers
        }))
    }

    fn tape(start: u64) -> Box<dyn RiverSource> {
        let rivers = profiles();
        let river = rivers.test_key("BTCUSDT");
        rivers.history_source(&river, Some(start)).expect("history")
    }

    fn trades(start: u64, count: usize) -> Vec<(u64, Decimal)> {
        let mut tape = tape(start);
        let mut out = Vec::with_capacity(count);
        while out.len() < count {
            if let Record::Trade(trade) = tape.next_record().expect("infinite generated tape") {
                out.push((trade.ts, tape.scale().price(trade.px)));
            }
        }
        out
    }

    /// A resident window fed from `start` through the first record past
    /// `horizon`, the way the boat's tape thread feeds it.
    fn fed_window(start: u64, horizon: u64) -> crate::vol_window::VolWindow {
        let mut feed = tape(start + 1);
        let window = crate::vol_window::VolWindow::starting_at(start, feed.scale().clone());
        loop {
            let record = feed.next_record().expect("infinite generated tape");
            window.fold(&record);
            if record.ts() > horizon {
                break;
            }
        }
        window
    }

    fn scan(id: &str, side: Side, trigger_px: Decimal, from_ns: u64) -> PendingScan {
        PendingScan {
            client_order_id: id.into(),
            symbol: "BTCUSDT".into(),
            side,
            px: trigger_px,
            kind: mogwai_protocol::ScanKind::FillThrough,
            from_ns,
            revision: 0,
        }
    }

    #[test]
    fn triggers_only_on_prints_strictly_through_the_trigger() {
        let ticks = trades(TEST_ORIGIN, 1);
        let (tick_ts, tick_price) = ticks[0];
        let increment = Decimal::new(1, 2);
        // The window is exactly the first print: every probe is placed relative
        // to that one price, so admitting a second print would make the
        // expectation a statement about whichever way the walk happened to move
        // next rather than about the strictly-through rule under test.
        let from = tick_ts.saturating_sub(1);
        let to = tick_ts;
        let probes = vec![
            scan("touch-buy", Side::Buy, tick_price, from),
            scan("touch-sell", Side::Sell, tick_price, from),
            scan("above-buy", Side::Buy, tick_price + increment, from),
            scan("above-sell", Side::Sell, tick_price + increment, from),
            scan("below-buy", Side::Buy, tick_price - increment, from),
            scan("below-sell", Side::Sell, tick_price - increment, from),
        ];
        let walk = scan_triggers(&by_symbol(&profiles(), "BTCUSDT"), &probes, to, &profiles())
            .expect("walk");
        assert_eq!(
            walk.hits.iter().map(Option::is_some).collect::<Vec<_>>(),
            vec![false, false, true, false, false, true]
        );
    }

    #[test]
    fn stop_touch_scans_and_limit_through_scans_share_one_walk() {
        let ticks = trades(TEST_ORIGIN, 2);
        let (ts, px) = ticks[0];
        let mut touch = scan("touch", Side::Buy, px, ts.saturating_sub(1));
        touch.kind = mogwai_protocol::ScanKind::StopTrigger;
        let through = scan("through", Side::Buy, px, ts.saturating_sub(1));
        let walk = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &[touch, through],
            ts,
            &profiles(),
        )
        .expect("walk");
        assert!(walk.hits[0].is_some());
        assert!(walk.hits[1].is_none());
        // Three, not two: the quote opening the burst, the print, and then one
        // event past `ts` - which is the only thing that can establish that `ts`
        // held nothing further. The walk cannot stop on the print without
        // leaving the caller a frontier it has no right to claim.
        assert_eq!(walk.drained, 3);
    }

    #[test]
    fn a_span_the_tape_never_crossed_triggers_nothing() {
        let probes = [scan("far", Side::Buy, Decimal::ONE, TEST_ORIGIN)];
        let walk = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &probes,
            TEST_ORIGIN + 3_600_000_000_000,
            &profiles(),
        )
        .expect("walk");
        assert!(walk.hits[0].is_none());
    }

    #[test]
    fn a_walk_stops_once_every_scan_has_triggered() {
        let ticks = trades(TEST_ORIGIN, 4);
        let probe = scan("one", Side::Buy, ticks[0].1 + Decimal::ONE, TEST_ORIGIN);
        let walk = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &[probe],
            ticks[3].0,
            &profiles(),
        )
        .expect("walk");
        assert!(walk.hits[0].is_some());
        // Was `ticks[0].0`, the instant the hit printed at. The walk stops there
        // with every scan answered, but it never saw a later instant, so it has
        // not established that this one is finished - the quote opening the
        // burst shares it, and on a coarser source other prints could too. The
        // frontier stays where the walk began. A triggered stop's product limit
        // inherits this number and gets its own predicate applied to a span
        // that was only ever walked for the STOP's, so conceding it is right.
        assert_eq!(walk.reached_ns, TEST_ORIGIN);
        assert!(walk.reached_ns < ticks[0].0);
    }

    #[test]
    fn a_truncated_drain_reports_where_it_stopped() {
        let first = trades(TEST_ORIGIN, 1).remove(0);
        let probes = [scan("never", Side::Buy, Decimal::ONE, TEST_ORIGIN)];
        // Deliberately much longer than a day: the fitted tape has fewer than
        // 20k prints in that window, so a day does not actually exercise the
        // drain cap.
        let to = TEST_ORIGIN + 3_650 * 24 * 3_600_000_000_000;
        let walk = scan_triggers_with_budget(
            &by_symbol(&profiles(), "BTCUSDT"),
            &probes,
            to,
            &profiles(),
            1_024,
        )
        .expect("walk");
        assert!(walk.reached_ns < to);
        assert!(walk.reached_ns > first.0);
        assert!(walk.hits[0].is_none());
    }

    #[test]
    fn one_walk_serves_every_probe_on_a_symbol() {
        let ticks = trades(TEST_ORIGIN, 6);
        let probes = vec![
            scan("a", Side::Buy, ticks[0].1 + Decimal::ONE, TEST_ORIGIN),
            scan("b", Side::Sell, ticks[2].1 - Decimal::ONE, ticks[1].0),
            scan("c", Side::Buy, Decimal::ONE, ticks[3].0),
        ];
        let to = ticks[5].0;
        let batched = scan_triggers(&by_symbol(&profiles(), "BTCUSDT"), &probes, to, &profiles())
            .expect("batched");
        let singles: Vec<_> = probes
            .iter()
            .map(|probe| {
                scan_triggers(
                    &by_symbol(&profiles(), "BTCUSDT"),
                    std::slice::from_ref(probe),
                    to,
                    &profiles(),
                )
                .expect("single")
                .hits[0]
                    .is_some()
            })
            .collect();
        assert_eq!(
            batched.hits.iter().map(Option::is_some).collect::<Vec<_>>(),
            singles
        );
    }

    #[test]
    fn the_deciding_prints_are_the_prints_trades_serves() {
        let ticks = trades(TEST_ORIGIN, 8);
        let probe = scan("served", Side::Buy, ticks[0].1 + Decimal::ONE, TEST_ORIGIN);
        let walk = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &[probe],
            ticks[7].0,
            &profiles(),
        )
        .expect("walk");
        let expected = ticks
            .iter()
            .filter(|(ts, price)| *ts > TEST_ORIGIN && *price < ticks[0].1 + Decimal::ONE)
            .count() as u32;
        assert_eq!(walk.hits[0].is_some(), expected > 0);
    }

    #[test]
    fn last_trade_at_or_before_never_looks_ahead() {
        let ticks = trades(TEST_ORIGIN, 2);
        let before_second = ticks[1].0.saturating_sub(1);
        assert_eq!(
            read_last(
                &by_symbol(&profiles(), "BTCUSDT"),
                before_second,
                &profiles()
            ),
            Some(ticks[0].1)
        );
    }

    #[test]
    fn every_configured_symbol_gets_its_own_chain() {
        // Both configured shapes answer, and each answers from its own chain -
        // the fixture's second symbol is fully resolvable, so a pass here means
        // the registry really keyed a river rather than a lookup vacuously
        // succeeding.
        //
        // Re-anchored by piece 13: the last assertion no longer pins "an
        // unconfigured symbol is unservable" - it is servable now. This fixture
        // is built through `from_profiles`, which carries no config, so the
        // resolver here is deliberately non-total and refuses. What is pinned
        // is that a test rig does not silently acquire consumer-driven
        // resolution; the total path is exercised in `source.rs`.
        let rivers = super::test_rivers_with_a_second_symbol();
        assert!(source::build_history_source("BTCUSDT", Some(TEST_ORIGIN), &rivers).is_some());
        assert!(
            source::build_history_source("SECOND", Some(TEST_ORIGIN), &rivers).is_some(),
            "each configured symbol owns a distinct river"
        );
        assert!(source::build_history_source("NOT-A-SYMBOL", Some(TEST_ORIGIN), &rivers).is_none());
    }

    /// The resident window serves a cache miss with no walk and with the
    /// identical reading the walk produces - the cross-implementation pin on
    /// real river water, beside `vol_window`'s unit pin on a hand-built
    /// stream. The window is fed from a history source positioned exactly the
    /// way `read_market` positions its own, so the two paths read one tape.
    #[test]
    fn a_resident_window_serves_a_miss_walk_free_and_walk_identical() {
        const INTERVAL_MS: u64 = 100;
        const BUCKET_NS: u64 = INTERVAL_MS * 1_000_000;
        let rivers = profiles();
        let bucket = (TEST_ORIGIN + 3_600_000_000_000) / BUCKET_NS * BUCKET_NS;
        let from = bucket - VOL_WINDOW_NS;
        let window = fed_window(from, bucket);
        let resident = MarketReadingCache::for_symbol("BTCUSDT", &rivers);
        let walked = MarketReadingCache::for_symbol("BTCUSDT", &rivers);
        let a = resident
            .read(bucket, &rivers, 0.005, 200, INTERVAL_MS, Some(&window))
            .expect("the window covers a full bucket window");
        let b = walked
            .read(bucket, &rivers, 0.005, 200, INTERVAL_MS, None)
            .expect("the walk reads the same window");
        assert_eq!(
            resident.walks(),
            0,
            "the resident window must serve the miss"
        );
        assert_eq!(walked.walks(), 1);
        assert_eq!(a.last_px, b.last_px);
        assert_eq!(a.ts_ns, b.ts_ns);
        assert_eq!(a.band_ticks, b.band_ticks);
    }

    #[test]
    fn market_reading_cache_recovers_after_a_poisoned_lock() {
        let rivers = profiles();
        let cache = MarketReadingCache::for_symbol("BTCUSDT", &rivers);
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = cache.entry.lock().unwrap();
            panic!("poison cache for test");
        });
        assert!(poisoned.is_err());
        let _ = cache.read(TEST_ORIGIN, &profiles(), 0.005, 200, 100, None);
    }

    #[test]
    fn sweep_pass_walks_only_the_new_span() {
        let ticks = trades(TEST_ORIGIN, 3);
        let from = ticks[1].0;
        let to = ticks[2].0;
        // Read from before both passes to count the records in the second
        // span independently of the fill scan's seek. Include the first
        // record past the upper bound, which proves that bound was reached.
        let mut river = tape(TEST_ORIGIN);
        let mut expected_drained = 0;
        loop {
            let ts = river.next_record().expect("infinite generated tape").ts();
            expected_drained += usize::from(ts > from);
            if ts > to {
                break;
            }
        }
        let first = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &[scan("old", Side::Buy, Decimal::ONE, ticks[0].0)],
            from,
            &profiles(),
        )
        .expect("first pass");
        let second = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &[scan("old", Side::Buy, Decimal::ONE, first.reached_ns)],
            to,
            &profiles(),
        )
        .expect("second pass");
        assert_eq!(
            (second.reached_ns, second.drained),
            (to, expected_drained),
            "second pass must drain exactly the new span and its lookahead"
        );
    }

    /// Compare the reported drain count for one and fifty identical probes
    /// on the same symbol and span.
    #[test]
    fn identical_probes_report_the_same_drain_count_as_one_probe() {
        let to = TEST_ORIGIN + 100_000_000;
        let one = scan_triggers(
            &by_symbol(&profiles(), "BTCUSDT"),
            &[scan("one", Side::Buy, Decimal::ONE, TEST_ORIGIN)],
            to,
            &profiles(),
        )
        .expect("one probe");
        let many: Vec<_> = (0..50)
            .map(|i| scan(&format!("many-{i}"), Side::Buy, Decimal::ONE, TEST_ORIGIN))
            .collect();
        let fifty = scan_triggers(&by_symbol(&profiles(), "BTCUSDT"), &many, to, &profiles())
            .expect("fifty probes");
        assert_eq!(fifty.drained, one.drained);
    }

    /// The calibration table `fill_band_vol_mult` is read off. Prints; asserts
    /// only that the instrument itself ran.
    ///
    /// One sim day of readings, one per sim minute, on the committed BTCUSDT
    /// profile and the fixed tape origin, starting one sim hour in so the window is
    /// clear of both `VOL_WINDOW_NS` and the generator's own warmup. Quantiles
    /// are nearest-rank on the sorted vector of non-`None` readings - element
    /// `ceil(q * m) - 1`, zero-indexed, no interpolation - stated because
    /// "median" and "p90" have three common definitions that disagree at these
    /// sample counts.
    ///
    /// The implied band is computed through the real `read_market` conversion
    /// per multiplier rather than by scaling one column, so the floor and the
    /// clamp are the shipped ones. A refusal count above zero is a finding in
    /// its own right and is read before the table is.
    ///
    /// `Proceed` threshold: the chosen multiplier is the smallest whose median
    /// implied band is at least 3 ticks and at most 100. Below 3 the band is
    /// indistinguishable from the degenerate `u = 0` case; above 100 the p90
    /// band approaches the move the tape makes over a whole `VOL_WINDOW_NS`, at
    /// which point a fill is decided by the draw rather than by the tape.
    // Measurement instrument. Its name is in the gate profile's `skip` list in
    // the workspace runner config, and has to be: the gate sets
    // `include_ignored` deliberately - that is how the socket-backed suites get
    // covered - so `#[ignore]` does not keep this out of it. Every instrument of
    // this shape has to be added to that list as well. Nothing detects the
    // omission; the symptom is the full gate dying on the 20-second per-test
    // hang watchdog, blaming a test that was never meant to run there.
    //
    // Run it deliberately by name, raising the watchdog for that one run:
    //   test -p mogwai-venue vol_probe --timeout 280
    // `--timeout` applies to the focused runner only, takes 1 to 280 seconds,
    // and is refused when the name matches more than one test. 280 is a hard
    // cap. See `reference/technical-implementation-spec.md` for the runner.
    #[test]
    #[ignore = "calibration instrument"]
    fn vol_probe() {
        const WARMUP_NS: u64 = 3_600_000_000_000;
        // The probe's job is a refusal rate against a one-percent threshold, so
        // the sample count has to be able to express one percent: 32 instants
        // cannot - its finest resolution is 3%, and a single refusal reads as a
        // failure. 128 instants resolves 0.78% - one refusal still clears the
        // threshold and two do not - at a 10-minute stride, which spans ~21
        // simulated hours. This ignored calibration instrument is run by name
        // with an explicit watchdog above the ordinary 20-second ceiling.
        // The dominant cost is the tape synthesis the span implies, not the
        // readings, which is why the stride shrank rather than the count.
        const PROBE_STRIDE_NS: u64 = 600_000_000_000;
        const PROBE_SAMPLES: usize = 128;
        // Extended downward from the print-layer sweep. At the raw-fill cadence
        // a 300 s window carries ~15,700 returns instead of ~32, so the same
        // multiplier implies a far larger band: 0.5 yields a median 439 ticks,
        // four times the 100-tick usable ceiling and above the shipped
        // `fill_band_max_ticks` clamp of 200. The instrument has to be able to
        // reach the multipliers that land in the window, or its `Proceed` rule
        // has no candidate to select.
        //
        // The rule selected 0.005 here (median 4, p90 8) and that is the shipped
        // `fill_band_vol_mult` default. The wider multipliers are retained rather
        // than pruned: the table is the provenance for that choice, and a table
        // that only spans the neighbourhood of the answer cannot show why the
        // neighbours were rejected.
        const MULTIPLIERS: [f64; 7] = [0.001, 0.002, 0.005, 0.01, 0.1, 0.5, 1.0];
        let profiles = super::test_rivers();
        let increment = profiles
            .profiles()
            .configured("BTCUSDT")
            .expect("BTCUSDT profile")
            .def
            .price_increment;
        let instants: Vec<u64> = (0..PROBE_SAMPLES)
            .map(|k| TEST_ORIGIN + WARMUP_NS + k as u64 * PROBE_STRIDE_NS)
            .collect();

        // The estimator's own inputs, unscaled, plus the refusal census. Split
        // by cause: a budget exhaustion is a different finding from a cold
        // window, and only the first says to raise `SWEEP_DRAIN_BUDGET`.
        let mut readings = Vec::new();
        let (mut refused_cold, mut refused_drained) = (0, 0);
        for &ts in &instants {
            let from_ns = ts
                .saturating_sub(mogwai_data::VOL_WINDOW_NS)
                .max(TEST_ORIGIN);
            let mut source = source::build_history_source("BTCUSDT", Some(from_ns + 1), &profiles)
                .expect("probe tape");
            match mogwai_data::vol_reading(source.as_mut(), from_ns, ts, SWEEP_DRAIN_BUDGET) {
                Some(reading) => readings.push(reading),
                None => {
                    // Re-walk with an unbounded-in-practice budget: if that
                    // succeeds, the budget was what refused the reading.
                    let mut retry =
                        source::build_history_source("BTCUSDT", Some(from_ns + 1), &profiles)
                            .expect("probe tape");
                    if mogwai_data::vol_reading(retry.as_mut(), from_ns, ts, usize::MAX).is_some() {
                        refused_drained += 1;
                    } else {
                        refused_cold += 1;
                    }
                }
            }
        }
        println!(
            "readings={} refused_cold={refused_cold} refused_budget={refused_drained} of {PROBE_SAMPLES}",
            readings.len()
        );
        assert!(
            !readings.is_empty(),
            "every calibration reading was refused"
        );
        assert_eq!(
            refused_drained, 0,
            "raise SWEEP_DRAIN_BUDGET before reading this table"
        );

        let quantile = |mut values: Vec<f64>, q: f64| -> f64 {
            values.sort_by(f64::total_cmp);
            values[((q * values.len() as f64).ceil() as usize).saturating_sub(1)]
        };
        let column = |pick: fn(&mogwai_data::VolReading) -> f64, q: f64| -> f64 {
            quantile(readings.iter().map(pick).collect(), q)
        };
        println!(
            "rms_return median={:.3e} p90={:.3e}",
            column(|r| r.rms_return, 0.5),
            column(|r| r.rms_return, 0.9)
        );
        println!(
            "samples median={:.0} span_ns median={:.0}",
            column(|r| r.samples as f64, 0.5),
            column(|r| r.span_ns as f64, 0.5)
        );
        println!(
            "horizon_return median={:.3e} p90={:.3e}",
            column(|r| r.horizon_return, 0.5),
            column(|r| r.horizon_return, 0.9)
        );

        // The refusal census above walks every instant; the band table walks a
        // strided subset of them, once per multiplier. Each walk pays a
        // checkpoint restore whose residual is bounded by `CHECKPOINT_K`, so a full cross product
        // costs more than the per-test budget allows. A quantile of a band
        // scale does not need 128 points; a refusal rate against a 1% threshold
        // does, which is why only one of the two was thinned.
        const TABLE_STRIDE: usize = 8;
        for mult in MULTIPLIERS {
            let ticks: Vec<f64> = instants
                .iter()
                .step_by(TABLE_STRIDE)
                .filter_map(|&ts| {
                    read_market(
                        &by_symbol(&profiles, "BTCUSDT"),
                        ts,
                        &profiles,
                        mult,
                        10_000,
                    )
                })
                .map(|reading| f64::from(reading.band_ticks))
                .collect();
            let bps = |ticks: f64| {
                let last = column(|r| r.last_px.to_f64().unwrap_or_default(), 0.5);
                ticks * increment.to_f64().unwrap_or_default() / last * 10_000.0
            };
            let (median, p90) = (quantile(ticks.clone(), 0.5), quantile(ticks, 0.9));
            println!(
                "mult={mult:<4} median_ticks={median:<7.0} p90_ticks={p90:<7.0} median_bps={:<7.3} p90_bps={:.3}",
                bps(median),
                bps(p90)
            );
        }
    }

    /// The submit path's cost gate, over its three tiers: the memo hit, a miss
    /// served by the boat's resident window (the ordinary production miss),
    /// and a miss that falls back to the tape walk (a cold boat's first 300
    /// simulated seconds, a bucket the pacing has not proven, `speed = 0.0`).
    /// The engine-side fill bench is structurally blind to all of them because
    /// it takes a `MarketReading` as an argument.
    ///
    /// The hit and the resident miss are gated against the original 5 ms
    /// submit budget, which the resident window is what finally satisfied. The
    /// walk keeps the regression ceilings pinned from the 2026-08-14
    /// measurement (median 25 ms, p99 50 ms): it is no longer what a warm
    /// submit pays, but it is still what a cold one pays, and a fallback whose
    /// cost quietly grows is a boot path quietly getting worse.
    // Measurement instrument. Its name is in the gate profile's `skip` list in
    // the workspace runner config, and has to be: the gate sets
    // `include_ignored` deliberately - that is how the socket-backed suites get
    // covered - so `#[ignore]` does not keep this out of it. Every instrument of
    // this shape has to be added to that list as well. Nothing detects the
    // omission; the symptom is the full gate dying on the 20-second per-test
    // hang watchdog, blaming a test that was never meant to run there.
    //
    // Run it deliberately by name, raising the watchdog for that one run:
    //   test -p mogwai-venue read_market_latency_stays_within_submit_budget --timeout 280
    // `--timeout` applies to the focused runner only, takes 1 to 280 seconds,
    // and is refused when the name matches more than one test. 280 is a hard
    // cap. See `reference/technical-implementation-spec.md` for the runner.
    #[test]
    #[ignore = "latency instrument"]
    fn read_market_latency_stays_within_submit_budget() {
        const INTERVAL_MS: u64 = 100;
        let profiles = super::test_rivers();
        let base_ts = TEST_ORIGIN + 3_600_000_000_000;
        let cache = MarketReadingCache::for_symbol("BTCUSDT", &profiles);
        // The miss path is what a submit pays, and it is the only thing worth
        // gating: a hit is a mutex acquisition and a struct copy. Every sample
        // therefore lands in its own bucket, so none of them can be served from
        // the entry the previous one left behind - timing repeated reads at one
        // instant would measure the memo and pass no matter what the walk cost.
        let mut samples = Vec::with_capacity(100);
        for k in 0..100_u64 {
            let ts = base_ts + k * INTERVAL_MS * 1_000_000;
            let started = std::time::Instant::now();
            let _ = cache.read(ts, &profiles, 0.005, 200, INTERVAL_MS, None);
            samples.push(started.elapsed());
        }
        // The hit path, reported next to it so the memo's value is visible
        // rather than assumed. Not gated - it cannot regress past the miss.
        let warm_started = std::time::Instant::now();
        for _ in 0..100 {
            let _ = cache.read(base_ts, &profiles, 0.005, 200, INTERVAL_MS, None);
        }
        let warm = warm_started.elapsed() / 100;
        samples.sort_unstable();
        let median = samples[49];
        let p99 = samples[98];
        // The resident tier: the same hundred one-per-bucket misses, on a
        // fresh cache, served from a window fed the identical water the walks
        // above regenerated. Fed here the way the boat's tape thread feeds it,
        // from a source positioned the way `read_market` positions its own.
        let window_from = base_ts.saturating_sub(VOL_WINDOW_NS);
        let horizon = base_ts + 100 * INTERVAL_MS * 1_000_000;
        let window = fed_window(window_from, horizon);
        let resident_cache = MarketReadingCache::for_symbol("BTCUSDT", &profiles);
        let mut resident_samples = Vec::with_capacity(100);
        for k in 0..100_u64 {
            let ts = base_ts + k * INTERVAL_MS * 1_000_000;
            let started = std::time::Instant::now();
            let _ = resident_cache.read(ts, &profiles, 0.005, 200, INTERVAL_MS, Some(&window));
            resident_samples.push(started.elapsed());
        }
        assert_eq!(
            resident_cache.walks(),
            0,
            "a resident tier that walked measured the wrong path"
        );
        resident_samples.sort_unstable();
        let resident_median = resident_samples[49];
        let resident_p99 = resident_samples[98];
        println!(
            "read_market walk_median={median:?} walk_p99={p99:?} resident_median={resident_median:?} resident_p99={resident_p99:?} cached={warm:?}"
        );
        // Measured state, stated rather than assumed: at the raw-fill cadence a
        // 300 s window carries ~15,000 prints and a positioning restore replays
        // up to `CHECKPOINT_K` ticks. Measured 2026-08-14 on host `bygg`: walk
        // miss median 9.78 ms, p99 9.99 ms, hit 0.096 ms - the window walk, not
        // the restore, is what that cost was. The resident window removed the
        // walk from the ordinary miss, so the 5 ms budget is gated where
        // production pays, and the walk's ceilings pin the fallback at the cost
        // it measured rather than the budget it missed.
        assert!(
            warm <= std::time::Duration::from_millis(5),
            "cached={warm:?}"
        );
        assert!(
            resident_median <= std::time::Duration::from_millis(5),
            "resident_median={resident_median:?}"
        );
        assert!(
            resident_p99 <= std::time::Duration::from_millis(5),
            "resident_p99={resident_p99:?}"
        );
        assert!(
            median <= std::time::Duration::from_millis(25),
            "median={median:?}"
        );
        assert!(p99 <= std::time::Duration::from_millis(50), "p99={p99:?}");
    }
}
