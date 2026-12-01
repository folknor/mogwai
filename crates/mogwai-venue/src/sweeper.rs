// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! The venue re-checking the run's resting limits against the tape.
//!
//! Spawned once at boot, unconditionally, because every resting limit now
//! carries a trigger only a tape walk can advance. A pass with nothing resting
//! is still just one lock acquisition and a `continue`.
//!
//! Owned by the run rather than by an account or a passenger: the run holds
//! every ledger, and a passenger-owned sweep would freeze a disconnected consumer's
//! book mid-window, make the `QueryOrders` truth store honestly report a venue
//! that cannot execute, and double the tape walk when two sockets are open on
//! the one run.
//!
//! Without this task the venue accepts resting limits nothing will ever fill: a
//! submit decides only its own order, against the reading it arrived with, so
//! only a sweep pass ever walks the span a trigger is waiting on.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use mogwai_engine::{MarketReading, PendingScan, ScanResult};
use mogwai_protocol::{AdmissionSubject, VenueMessage};

use crate::{admission::ExecLanes, config::sim_now_ns, fills, run::Run, source::Rivers};

/// Wall floor under the converted sweep interval. Under an accelerated clock
/// `wall_duration` shrinks linearly while the per-pass fixed cost (checkpoint
/// restore, two lock round-trips) does not, so an unfloored sweep at
/// `speed = 100` is a 1 ms hot loop. The floor costs sim-time resolution the
/// gate does not need and buys a cost that stays bounded in wall time.
pub(crate) const MIN_SWEEP_WALL: Duration = Duration::from_millis(5);

pub(crate) struct FillSweep {
    pub(crate) run: Arc<Run>,
    pub(crate) rivers: Arc<Rivers>,
    pub(crate) interval_ms: u64,
    /// The fill-band knobs, threaded here so a pass can compose the same
    /// `MarketReading` the submit path composes: a venue-originated close
    /// crosses the book read beside its mark, and that reading is built by the
    /// boat's own cache under these parameters.
    pub(crate) fill_band_vol_mult: f64,
    pub(crate) fill_band_max_ticks: u32,
}

/// Three phases per pass, and the split is load-bearing: the tape walk costs a
/// checkpoint restore plus a bounded drain against a process-wide mutex, so it
/// runs off the engine lock and on `spawn_blocking` or it stalls both order
/// entry and a runtime worker. The engine re-validates every result against its
/// order revision in phase three, which is what makes the off-lock gap safe.
pub(crate) fn spawn_fill_sweeper(sweep: FillSweep) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut completion = sweep.run.completion();
        // Earliest-deadline schedule, one task. The sweep interval is simulated
        // milliseconds, so it converts through a clock before it becomes a wall
        // sleep - and since `/ws?speed=` landed, the boats on one venue no
        // longer share a speed, so there is no single conversion. Each boat
        // therefore carries its own next-due instant and the task sleeps to the
        // earliest of them. Deliberately not one task per boat: N tasks contend
        // the single engine lock and multiply the completion fan-out, to buy
        // cadence granularity that settlement correctness does not rest on
        // (per-boat `to_ns` and per-boat `last_swept_ns` already carry that).
        //
        // Keyed by `BoatKey`, not by the `Arc`'s address: an address is reused
        // after the last ticket drops a boat, so a newly placed boat could
        // inherit a departed one's due instant. The key alone is not enough
        // either: a hull that winds down and is re-placed under the same key
        // between two passes would keep its entry, and the pass would walk
        // the dead hull's clock, frontier and extremes on behalf of the
        // ledgers riding its replacement. So an entry survives a refresh only
        // while its `Arc` is the hull placed now; the held `Arc` pins the
        // address, which is what makes the pointer comparison sound.
        let mut next_due: HashMap<crate::boatyard::BoatKey, (Arc<crate::boatyard::Boat>, Instant)> =
            HashMap::new();
        // Labelled because the per-boat body below breaks on completion: an
        // unlabelled break there would leave only the boat loop and the
        // sweeper would keep walking a completed run forever.
        'passes: loop {
            // Re-derived every pass: boats appear and leave under this task. A
            // boat placed mid-pass is due immediately on the next one, which is
            // the latency it had under the old shared cadence too.
            let now = Instant::now();
            let boats = sweep.run.boatyard.boats();
            let placed_boats: HashMap<_, _> = boats
                .iter()
                .map(|boat| (boat.key(), Arc::clone(boat)))
                .collect();
            next_due.retain(|key, (held, _)| {
                placed_boats
                    .get(key)
                    .is_some_and(|placed| Arc::ptr_eq(placed, held))
            });
            for boat in boats {
                next_due.entry(boat.key()).or_insert((boat, now));
            }
            // A boatless venue has nothing to sweep, but the loop must still
            // tick to observe completion, so it falls back to the venue clock's
            // conversion.
            let venue_wall = sweep
                .run
                .sim
                .wall_duration(crate::config::sim_duration_from_millis(sweep.interval_ms))
                .max(MIN_SWEEP_WALL);
            let deadline = next_due
                .values()
                .map(|(_, due)| *due)
                .min()
                .unwrap_or(now + venue_wall);
            // A completed run stops walking the tape at once rather than one
            // interval late: the completion sequence is already announcing
            // itself on every socket, and a fill booked after that would be a
            // fill nobody is listening for.
            tokio::select! {
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                _ = completion.changed() => break 'passes,
            }
            // One acquisition per account, so each ledger's scans and mark
            // symbols come from one consistent read of it.
            //
            // Gathered across every account before the walk, deliberately: the
            // tape walk is the expensive part of a pass and is a property of the
            // river, not of any ledger, so N accounts resting orders on one
            // symbol still walk it once. Results are grouped back per account
            // afterwards.
            // Attached accounts only. An account nobody is reading is frozen:
            // its orders do not rest, its positions do not mark, its funding
            // does not accrue and its policy cannot liquidate somebody who is
            // not there. That is a deliberate departure from a real venue, where
            // being away is no defence, and it is the right one here - mogwai
            // exists to exercise a consumer's live path, not to run an account
            // nobody is trading. The consequence to state in any claim is that a
            // run spanning a disconnect has a gap in its risk history.
            //
            // It also closes the boatless-river gap from the other side. Every
            // resting order belongs to the river its account is bound to, which
            // has a boat for as long as the account is attached, so a frozen
            // account is the only way an order can end up on a river nobody
            // reads - and a frozen account is skipped here rather than swept
            // against a clock that no longer exists.
            //
            // The `Arc`s taken here can outlive their ledgers: a reset or a TTL
            // collection can replace one while this pass awaits. Every question
            // the pass asks of them - attended, seated - is answered for the
            // held ledger rather than the name, so a retired one reads frozen
            // and unseated instead of borrowing its successor's connections.
            let attached_accounts: Vec<_> = sweep
                .run
                .accounts()
                .into_iter()
                .filter(|account_state| !account_state.is_frozen())
                .collect();
            let mut scans: Vec<(usize, PendingScan)> = Vec::new();
            let mut mark_symbols = Vec::new();
            let venue_now = sim_now_ns(sweep.run.sim);
            // Which of the filtered accounts this pass actually gathered. One
            // found frozen once its engine guard was held contributed no scans
            // and no mark symbols, so it is not applied either: applying it
            // after a return would book a pass against marks never asked for
            // on its behalf.
            //
            // Kept as the guarded snapshot that authorized the gather, because
            // apply asks for the same freeze generation and the same boat: a
            // ledger that froze and returned while this pass walked, onto a
            // hull another ledger kept placed, matches on key, hull and order
            // revisions, and only the generation says the gathered evidence was
            // earned before the freeze. See `crate::registry::AwakeSeats`.
            let mut gathered: Vec<Option<crate::registry::AwakeSeats>> =
                vec![None; attached_accounts.len()];
            for (index, account_state) in attached_accounts.iter().enumerate() {
                let mut engine = account_state.engine.lock().await;
                // Attendance and seats re-read under the engine guard, in one
                // registry snapshot. The filter above is a cheap prefilter
                // taken before any guard, and the ledger can freeze between
                // it and here; the freeze contract binds at the instant of
                // mutation, so this is the answer the mutation below is
                // ordered at. Engine then registry is the one nesting the
                // registry permits - see its module docs.
                let Some(seats) = account_state.awake_seats() else {
                    continue;
                };
                let seats_keys = seats.keys.clone();
                gathered[index] = Some(seats);
                let seats = seats_keys;
                // What this account's own cursors are actually reading right
                // now. Its order outside this set rests on a river no cursor of
                // its own reads: the sweep decides a scan only for an account
                // seated on the due boat, so an order on anyone else's river is
                // never filled, never expired and never cancelled, and cannot be
                // told apart from an order the tape has not reached. The venue
                // refuses to leave it there rather than letting it sit forever -
                // the consumer is attached, so it can be told.
                //
                // Per account, not per venue, because the predicate that decides
                // cancellation must be the predicate that decides sweeping. A
                // venue-wide set is "rivers with a clock" while the sweep asks
                // "rivers with this account's clock", and those differ the moment
                // two accounts ride different symbols or one river at two
                // cadences. A frozen account is not in this loop at all, and its
                // book survives for the socket that returns to it.
                let readable = readable_symbols(&seats);
                // Stamped on the venue clock, which is the only one that
                // answers here: the order being cancelled is on a river with no
                // boat, so there is no river clock to date it by.
                let mut cancelled = engine.cancel_unreadable_orders(&readable, venue_now);
                if !cancelled.is_empty() {
                    let shape = engine.book_shape();
                    crate::http::stamp_account_risk(account_state, &mut cancelled);
                    deliver(
                        &sweep.run,
                        account_state,
                        &shape,
                        &cancelled,
                        cancelled.len(),
                        0,
                        venue_now,
                    );
                }
                scans.extend(engine.pending_scans().into_iter().map(|scan| (index, scan)));
                // Valuation symbols, not just the margin ones: a policed
                // account holding a spot asset needs that pair priced to state
                // its equity at all, and nothing else in the pass would ask for
                // it.
                mark_symbols.extend(engine.valuation_symbols());
            }
            mark_symbols.sort();
            mark_symbols.dedup();
            // Only the boats whose own converted interval has elapsed, each
            // re-armed on its clock and floored at `MIN_SWEEP_WALL` as before.
            let now = Instant::now();
            let due_boats: Vec<_> = next_due
                .values_mut()
                .filter(|(_, due)| *due <= now)
                .map(|(boat, due)| {
                    *due = now
                        + boat
                            .sim
                            .wall_duration(crate::config::sim_duration_from_millis(
                                sweep.interval_ms,
                            ))
                            .max(MIN_SWEEP_WALL);
                    Arc::clone(boat)
                })
                .collect();
            // The sweep is symbol-keyed by construction, and a survey once
            // flagged this walk as the likeliest hidden single-symbol
            // assumption in the venue and found the opposite. Pending scans are
            // grouped by the symbol of the boat they belong to, the walk runs
            // once per boat and therefore once per symbol, and the marks and
            // settlements below look each symbol up in the river store rather
            // than assuming one. Do not re-derive that suspicion from the shape
            // of this loop.
            for boat in due_boats {
                let symbol = boat.symbol().to_owned();
                let to_ns = sim_now_ns(boat.sim);
                // Scans on this river from accounts actually riding this
                // boat. The walk is a property of the water, but the clock is
                // a property of the cursor: applying a fast boat's now to a
                // slow account (or the reverse) would fill one ledger twice
                // against two clocks.
                let boat_key = boat.key();
                let boat_scans: Vec<(usize, PendingScan)> = scans
                    .iter()
                    .filter(|(index, scan)| {
                        scan.symbol.as_ref() == symbol
                            && attached_accounts[*index].is_seated_on(&boat_key)
                    })
                    .cloned()
                    .collect();
                let mut results: Vec<Vec<ScanResult>> = vec![Vec::new(); attached_accounts.len()];
                // Which accounts this walk owes an answer. One that is owed and
                // gets none had its scans unexamined, so the pass proves no
                // instant for its cash; see `cash_cut`.
                let mut owed = vec![false; attached_accounts.len()];
                for (owner, _) in &boat_scans {
                    owed[*owner] = true;
                }
                let rivers = Arc::clone(&sweep.rivers);
                let scans_for_walk: Vec<PendingScan> =
                    boat_scans.iter().map(|(_, scan)| scan.clone()).collect();
                // The boat's own river, not a key re-derived from the label it
                // carries. A sweep pass belongs to one boat, that boat holds
                // the exact water its passengers are reading, and a scan
                // decided against any other river would fill an order on prints
                // its owner never saw.
                let walk_river = boat.key().river().clone();
                let walked = tokio::task::spawn_blocking(move || {
                    fills::scan_triggers(&walk_river, &scans_for_walk, to_ns, &rivers)
                })
                .await
                .ok()
                .flatten();
                // A `None` walk (the positioning seek could not reach the
                // earliest frontier) yields no result at all for the symbol, so
                // nothing advances: an unreachable span is not a span
                // nothing triggered in.
                let walk_answered = walked.is_some();
                if let Some(walk) = walked {
                    for ((owner, scan), hit) in boat_scans.into_iter().zip(walk.hits) {
                        results[owner].push(ScanResult {
                            client_order_id: scan.client_order_id,
                            from_ns: scan.from_ns,
                            revision: scan.revision,
                            hit,
                            scanned_to_ns: walk.reached_ns,
                        });
                    }
                }
                let last_swept_ns = boat
                    .last_swept_ns
                    .load(std::sync::atomic::Ordering::Acquire);
                // This boat's own symbol, plus its funding index if that
                // river already exists. Reading an index must never spend a
                // river nobody asked for: `last_trade_at_or_before`
                // materializes, so an unmaterialized index is left unread
                // and the rate stays at the configured interest.
                //
                // The materialized list is only consulted when this boat
                // actually names an index: it takes a mutex and allocates
                // every river, and every non-perp would otherwise pay that
                // on every pass.
                //
                // An index is the second selector question the river fork has to
                // answer, and it is worth naming beside the mark one below. A
                // perpetual's boat names an index symbol it does not itself
                // ride, so it holds no key for that index and cannot hold one.
                // While a label names one river the registry answers
                // unambiguously; once generator havoc enters river identity,
                // which fork of the index prices funding is a real choice with
                // no passenger to ask. It differs from history in that it is
                // internal configuration rather than necessarily a wire field.
                let index = sweep
                    .rivers
                    .resolve_profile(&symbol)
                    .ok()
                    .and_then(|profile| profile.def.class.funding())
                    .and_then(|terms| terms.index_symbol)
                    .filter(|index| {
                        sweep
                            .rivers
                            .materialized_symbols()
                            .iter()
                            .any(|existing| existing == index)
                    });
                // This boat's own funding schedule: the perpetual interval or
                // the forex rollover minute, whichever the class carries. Like
                // the marks and settlements above, funding is scoped to the
                // boat's own symbol - an account seated on several boats used
                // to have `apply_funding` walk its whole instrument set once
                // per boat over overlapping spans, charging one instant once
                // per boat that crossed it.
                let funding_terms = sweep
                    .rivers
                    .resolve_profile(&symbol)
                    .ok()
                    .and_then(|profile| profile.def.class.funding())
                    .filter(|terms| terms.interval_ns != 0);
                let rollover_minute =
                    sweep
                        .rivers
                        .resolve_profile(&symbol)
                        .ok()
                        .and_then(|profile| match &profile.def.class {
                            mogwai_protocol::InstrumentClass::Forex {
                                rollover_minute_utc,
                                ..
                            } => Some(*rollover_minute_utc),
                            _ => None,
                        });
                let symbols: Vec<_> = mark_symbols
                    .iter()
                    .filter(|candidate| {
                        candidate.as_ref() == symbol
                            || index
                                .as_ref()
                                .is_some_and(|index| candidate.as_ref() == index)
                    })
                    .cloned()
                    .collect();
                // The session closes this boat's river crossed in the span just
                // swept, which is what expires a Day order. Enumerated by the
                // calendar rather than inferred from openness at the two ends,
                // which read a close followed by a reopen as no close at all.
                // Only an instrument that has a calendar has a day to end.
                let session_closes = sweep
                    .rivers
                    .resolve_profile(&symbol)
                    .ok()
                    .and_then(|profile| profile.calendar.clone())
                    .map_or_default(|calendar| calendar.close_instants(last_swept_ns, to_ns));
                // Settlements belong to this boat's instrument, never to a
                // funding index. `read_marks` fails the whole pass if any
                // settlement instant is unpriceable, and an index can carry a
                // calendar the account holds nothing in; walking that list
                // would stall the perp boat on a symbol it is not trading.
                let boat_symbol = mogwai_protocol::Symbol::from(symbol.as_str());
                let settlements: Vec<_> = std::iter::once(&boat_symbol)
                    .filter_map(|symbol| {
                        // Resolved, not configured-only: a symbol nobody
                        // configured is served on a bundle that may carry a
                        // calendar, and its settlements are as real as a
                        // configured shape's.
                        sweep
                            .rivers
                            .resolve_profile(symbol)
                            .ok()
                            .and_then(|profile| profile.calendar.clone())
                            .map(|calendar| {
                                (symbol, calendar.settlement_instants(last_swept_ns, to_ns))
                            })
                    })
                    .flat_map(|(symbol, instants)| {
                        instants
                            .into_iter()
                            .map(move |instant| (Arc::clone(symbol), instant))
                    })
                    .collect();
                let rivers = Arc::clone(&sweep.rivers);
                let unpaced = boat_key.speed_micros() == 0;
                let span_river = boat_key.river().clone();
                let boat_for_read = Arc::clone(&boat);
                let read_symbol = symbol.clone();
                let mult = sweep.fill_band_vol_mult;
                let max_ticks = sweep.fill_band_max_ticks;
                let interval_ms = sweep.interval_ms;
                let reads = run_blocking(move || {
                    let (marks, settlement_marks) =
                        read_marks(&symbols, &settlements, to_ns, &rivers)?;
                    // The book beside each mark, composed by the boat's own
                    // cache exactly as the submit path composes it, so a breach
                    // this pass originates crosses the same book every other
                    // taking path crosses. Only this boat's own symbol gets
                    // one: an index mark belongs to another river, whose own
                    // boat records its pair - handing it this boat's reading
                    // would pair a mark with a book from the wrong water. A
                    // settlement strikes its own instant, so its reading is
                    // read at that instant rather than at the pass end.
                    let reading_at = |ts: u64| {
                        boat_for_read.market_readings.read(
                            ts,
                            &rivers,
                            mult,
                            max_ticks,
                            interval_ms,
                            Some(&boat_for_read.vol_window),
                        )
                    };
                    let marks: Vec<_> = marks
                        .into_iter()
                        .map(|(mark_symbol, px)| {
                            let reading = (mark_symbol.as_ref() == read_symbol)
                                .then(|| reading_at(to_ns))
                                .flatten();
                            (mark_symbol, px, reading)
                        })
                        .collect();
                    let settlement_marks: Vec<_> = settlement_marks
                        .into_iter()
                        .map(|(mark_symbol, instant, px)| {
                            let reading = reading_at(instant);
                            (mark_symbol, instant, px, reading)
                        })
                        .collect();
                    // One funding observation per instant this span crossed,
                    // priced at the instant's standing marks - the same
                    // enumerator and the same rate inputs the publisher uses,
                    // so the cash the ledger moves reconciles with the
                    // `FundingRate` frames on the wire. An instant before the
                    // river's first trade has no standing mark; the publisher
                    // skips it and so does the charge. A failed read is
                    // different: the instant is a non-repeatable obligation
                    // like a settlement, so the whole pass is abandoned and
                    // the watermark holds.
                    let boat_key_for_read = boat_for_read.key();
                    let river = boat_key_for_read.river();
                    let mut owed_instants: Vec<u64> = Vec::new();
                    if let Some(terms) = &funding_terms {
                        owed_instants.extend(crate::tape::funding_instants(
                            last_swept_ns,
                            to_ns,
                            terms.interval_ns,
                        ));
                    }
                    if let Some(minute) = rollover_minute {
                        owed_instants.extend(daily_instants(last_swept_ns, to_ns, minute));
                    }
                    let index_key = index
                        .as_ref()
                        .and_then(|name| rivers.key_for_symbol(name).ok());
                    let mut funding = Vec::new();
                    for instant in owed_instants {
                        let mark = match rivers.last_trade_at_or_before(river, instant) {
                            Ok(Some(px)) => px,
                            Ok(None) => continue,
                            Err(error) => {
                                tracing::warn!(
                                    symbol = %read_symbol,
                                    instant,
                                    %error,
                                    "abandoning the pass: a funding instant's mark could not be read",
                                );
                                return None;
                            }
                        };
                        // The index at the instant, by the publisher's own
                        // rule: unmaterialized or unreadable means a zero
                        // premium, never a stalled pass.
                        let index_mark = index_key
                            .as_ref()
                            .and_then(|key| fills::read_last(key, instant, &rivers));
                        funding.push(mogwai_engine::FundingObservation {
                            symbol: mogwai_protocol::Symbol::from(read_symbol.as_str()),
                            instant_ns: instant,
                            mark,
                            index_mark,
                        });
                    }
                    let span = if unpaced {
                        fills::price_span(&span_river, last_swept_ns, to_ns, &rivers)?
                    } else {
                        None
                    };
                    Some(((marks, settlement_marks, funding), span))
                });
                let reads = tokio::select! {
                    reads = reads => reads.flatten(),
                    _ = completion.changed() => break 'passes,
                };
                let frontier = frontier_after(last_swept_ns, to_ns, reads.is_some());
                boat.last_swept_ns
                    .store(frontier, std::sync::atomic::Ordering::Release);
                let Some(((marks, settlement_marks, funding), span)) =
                    commit_pass(reads, &boat.extremes, unpaced)
                else {
                    // The reading task died, or one of this span's settlement
                    // instants had no readable price. Abandoning the whole pass is
                    // the only safe response either way: the scan results are
                    // re-derivable (the engine still holds every pending scan at
                    // its unadvanced `from_ns`), while the settlement instants this
                    // interval crossed exist nowhere but in the span
                    // `last_swept_ns..to_ns`.
                    continue;
                };
                // One pass per account over the shared reading. Each ledger
                // books its own fills, settles its own positions and marks its
                // own exposure against the same prices - which is what makes the
                // tape common and the money private. Deliveries are separate
                // too, since `deliver` attributes each frame to the lanes of
                // the ledger that produced it.
                //
                // The settlement marks are cloned per account rather than
                // moved: a settlement instant belongs to the calendar, so every
                // ledger holding that symbol crosses it.
                let symbol_key = mogwai_protocol::Symbol::from(symbol.as_str());
                let extremes: Vec<_> = span.map_or_default(|span| {
                    vec![(
                        mogwai_protocol::Symbol::clone(&symbol_key),
                        span.high_px,
                        span.low_px,
                    )]
                });
                for (index, account_state) in attached_accounts.iter().enumerate() {
                    let Some(gathered_seats) = gathered[index].as_ref() else {
                        continue;
                    };
                    if !account_state.is_seated_on(&boat_key) {
                        continue;
                    }
                    let mut engine = account_state.engine.lock().await;
                    // Re-asked under the guard. The check above is taken
                    // before the await, and the ledger can freeze while this
                    // pass waits for its engine: a frozen ledger is not
                    // marked, funded, settled or judged, so it is skipped
                    // here rather than mutated. What that costs is stated
                    // rather than hidden - a funding or settlement instant
                    // the ledger was attended through is not booked if it
                    // froze before this guard was held, because the boat's
                    // frontier has already moved past it.
                    //
                    // The same snapshot must name the freeze generation the
                    // gather was taken in, and the gather must have seen this
                    // boat among the ledger's seats: evidence gathered before
                    // a freeze is not booked after the return, and a river the
                    // ledger boarded mid-walk authorizes nothing gathered
                    // before it did. A refused batch books nothing, and the
                    // boat's frontier has moved, so what the span owed the
                    // returned ledger is lost with it - the Freeze boundary
                    // is honoured at pass granularity, never crossed.
                    //
                    // The hull is checked after the snapshot, and the order
                    // is the proof: the key names a river, a speed and a
                    // placement, not a hull, so the ride the snapshot found
                    // could be on a replacement placed while this pass
                    // walked. A replacement starts its clock afresh at its
                    // placement origin, so the old hull's frontier and
                    // extremes are not its water. If this hull is still
                    // placed after the snapshot, the ride is on it. See
                    // `Boat::is_wound_down`.
                    if !account_state.awake_seats().is_some_and(|seats| {
                        seats.generation == gathered_seats.generation
                            && seats.keys.contains(&boat_key)
                            && gathered_seats.keys.contains(&boat_key)
                    }) || boat.is_wound_down()
                    {
                        continue;
                    }
                    // How far this account's cash may mature this pass: as
                    // far as its scans were proven, all of `to_ns` when it had
                    // none on this boat, and nowhere when they were owed and
                    // the walk answered nothing - a credit must not become
                    // buying power ahead of a hit nobody has looked for.
                    let cash_cut = if owed[index] && !walk_answered {
                        None
                    } else {
                        Some(
                            results[index]
                                .iter()
                                .map(|result| result.scanned_to_ns)
                                .min()
                                .map_or(to_ns, |reached| reached.min(to_ns)),
                        )
                    };
                    let (events, emitted, originated) = apply_engine_pass_on_clock(
                        &mut engine,
                        &results[index],
                        settlement_marks.clone(),
                        &marks,
                        &extremes,
                        &funding,
                        to_ns,
                        cash_cut,
                        &symbol_key,
                        &session_closes,
                        boat.sim,
                    );
                    // The account's own rules, judged against the equity this
                    // pass just produced. Here rather than after delivery,
                    // because a breach flattens - and a consumer must not be told
                    // its position is open in one batch and gone in the next
                    // when both describe the same instant.
                    let mut events = events;
                    let (emitted, originated, terminated) = enforce_policy(
                        account_state,
                        &mut engine,
                        &mut events,
                        &symbol_key,
                        span,
                        to_ns,
                        emitted,
                        originated,
                    );
                    let shape = engine.book_shape();
                    // After `enforce_policy`, which has just judged this pass's
                    // equity, so the budget published is this pass's reading
                    // rather than the previous pass's. Every frame of the batch
                    // carries that one reading - the pass frame captured before
                    // any liquidation and the liquidation's own frames alike -
                    // because the block is the ledger's evaluation, not an image
                    // paired with each frame's balances; moving the capture
                    // after enforcement would not pair them either, since a
                    // liquidation emits frames of its own.
                    crate::http::stamp_account_risk(account_state, &mut events);
                    drop(engine);
                    if !events.is_empty() {
                        deliver(
                            &sweep.run,
                            account_state,
                            &shape,
                            &events,
                            emitted,
                            originated,
                            to_ns,
                        );
                    }
                    // A terminating breach on the venue's only account ends the
                    // run: its one account is dead, so there is nothing left to
                    // serve, which is the same "no consumer, no job" rule that
                    // governs disconnection. Announced after the batch is
                    // delivered, so the consumer learns why rather than seeing a
                    // bare close.
                    //
                    // Conditioned on there being only one account, deliberately.
                    // On a shared exchange one subagent breaching must not take
                    // down the batch, and the count is the only thing that
                    // distinguishes the two modes at runtime.
                    //
                    // Accounts held, not accounts attached, and the difference
                    // is the whole gate. A frozen account has no boat and is
                    // filtered out of the sweep above, so counting the attached
                    // set let one breaching account end a run whose other
                    // ledgers were merely between sockets - the shared-exchange
                    // case this is written to protect, failing exactly when the
                    // other passengers happened to be away. The venue holds
                    // those ledgers and a passenger can return to any of them,
                    // so they are the run, whether or not anyone is reading
                    // them this instant.
                    //
                    // Decided and published in one step by `complete_if_sole`,
                    // never from a count taken at the top of this pass: the
                    // run can open an account or replace this ledger while the
                    // pass awaits, and a check followed by a separate publish
                    // keeps that window open.
                    if terminated
                        && sweep.run.complete_if_sole(
                            account_state.ledger,
                            to_ns,
                            to_ns.saturating_sub(sweep.run.started_ns),
                        )
                    {
                        tracing::warn!(
                            account = %account_state.account_id.as_str(),
                            "the venue's only account terminated; ending the run",
                        );
                        boat.completed_sweep_passes
                            .fetch_add(1, std::sync::atomic::Ordering::Release);
                        break 'passes;
                    }
                }
                boat.completed_sweep_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
            }
        }
    })
}

/// The pass's marks and settlement prices as `read_marks` yields them, before
/// the book read beside each is attached.
type PlainMarkReads = (
    Vec<(mogwai_protocol::Symbol, rust_decimal::Decimal)>,
    Vec<(mogwai_protocol::Symbol, u64, rust_decimal::Decimal)>,
);

/// The pass's marks and settlement prices, each paired with the book read at
/// its own instant where the boat could read one, plus the funding
/// observations for the instants the span crossed.
type MarkReads = (
    Vec<(
        mogwai_protocol::Symbol,
        rust_decimal::Decimal,
        Option<MarketReading>,
    )>,
    Vec<(
        mogwai_protocol::Symbol,
        u64,
        rust_decimal::Decimal,
        Option<MarketReading>,
    )>,
    Vec<mogwai_engine::FundingObservation>,
);

/// Every tape price one sweep pass needs: the futures marks at `to_ns` and the
/// price at each settlement instant the pass crossed.
///
/// Both are exact-instant last-print reads rather than `MarketReadingCache`
/// lookups. That cache buckets by fill-sweep interval, which is a defensible
/// coarseness for a volatility band and is not one for a mark price: unrealized
/// P and L and the margin evaluation that follows it would freeze for every pass
/// sharing a bucket, which under an accelerated clock is several of them.
///
/// The two halves fail differently, and that asymmetry is the point. An
/// unreadable ordinary mark costs one pass of unrealized P and L freshness and
/// is asked again five milliseconds later, so it is dropped. An unreadable
/// settlement price cannot be asked again: `last_swept_ns` is about to move past
/// its instant and nothing looks further back, so the whole read is refused and
/// the caller leaves the watermark where it stands. A `filter_map` here - which
/// is what this was - loses that instant permanently and silently, the same
/// defect shape the round-1 error path had, arriving through a lookup that
/// legitimately returns nothing instead of through a panic.
fn read_marks(
    symbols: &[mogwai_protocol::Symbol],
    settlements: &[(mogwai_protocol::Symbol, u64)],
    to_ns: u64,
    rivers: &Rivers,
) -> Option<PlainMarkReads> {
    // A mark names an instrument, not a river, and this is where that becomes a
    // problem the fork has to answer. These symbols come from the ledger - a
    // position is aggregated per instrument - so nothing here carries the river
    // the position was traded against. Today one label resolves to one river and
    // the two are the same answer; once generator havoc enters river identity,
    // one account can hold a position in a symbol while its passengers watch
    // different realizations of it, and a single mark cannot be right for both.
    // Resolved here, at one named boundary, rather than by letting the readers
    // take labels: that keeps the ambiguity visible in one place instead of
    // spread across every water read.
    let key_for = |symbol: &mogwai_protocol::Symbol| rivers.key_for_symbol(symbol).ok();
    let marks: Vec<_> = symbols
        .iter()
        .filter_map(|symbol| {
            let river = key_for(symbol)?;
            fills::read_last(&river, to_ns, rivers).map(|px| (std::sync::Arc::clone(symbol), px))
        })
        .collect();
    let settlement_marks: Option<Vec<_>> = settlements
        .iter()
        .map(|(symbol, instant)| {
            let river = key_for(symbol)?;
            fills::read_last(&river, *instant, rivers)
                .map(|px| (std::sync::Arc::clone(symbol), *instant, px))
        })
        .collect();
    Some((marks, settlement_marks?))
}

/// The forex rollover instants the half-open span `(from_ns, to_ns]` crosses,
/// in order: one per UTC day, at `minute_utc` minutes past midnight.
///
/// The daily twin of `tape::funding_instants`, for the class that pays a swap
/// at a wall-clock minute rather than at epoch-aligned interval multiples. A
/// minute outside the day and an empty or reversed span both yield nothing.
fn daily_instants(from_ns: u64, to_ns: u64, minute_utc: u32) -> impl Iterator<Item = u64> {
    const DAY_NS: u64 = 86_400_000_000_000;
    let offset = u64::from(minute_utc).saturating_mul(60_000_000_000);
    // Instants at or before `instant`, counting the k-th instant as
    // `offset + k * DAY_NS`.
    let through = move |instant: u64| {
        if instant >= offset {
            (instant - offset) / DAY_NS + 1
        } else {
            0
        }
    };
    let (start, end) = if to_ns <= from_ns || offset >= DAY_NS {
        (1, 0)
    } else {
        (through(from_ns) + 1, through(to_ns))
    };
    (start..=end).map(move |ordinal| offset + (ordinal - 1) * DAY_NS)
}

/// Where the settlement frontier stands after a pass.
///
/// `last_swept_ns` is a watermark, and the only record that a span is still
/// owed settlement: the next pass asks the calendar for the instants inside
/// `last_swept_ns..to_ns` and nothing ever looks further back than that. So it
/// may only move over a span whose settlement prices were actually read.
/// Advancing it on a failed reading pass - which is what treating the failure
/// as an empty result does - retires every settlement instant the span crossed
/// without anyone having priced them, permanently and silently.
///
/// `read` is therefore the success of both halves: the reading task surviving,
/// and every settlement instant in the span having yielded a price. A partial
/// settlement answer never reaches here, because `read_marks` collects its
/// settlement prices into an `Option` rather than filtering the unreadable ones
/// away. That is the load-bearing part: two rounds of this bug hunt have now
/// advanced a frontier past work nobody did, first through an error path and
/// then through a lookup that legitimately returned nothing, so the guard sits
/// where neither door can bypass it.
fn frontier_after(last_swept_ns: u64, to_ns: u64, read: bool) -> u64 {
    if read { to_ns } else { last_swept_ns }
}

/// Commit one pass to the reading it just took, and only then consume the
/// river's price span.
///
/// The frontier rule applied to a destructive read. `PriceExtremes::take` bumps
/// the epoch and clears the published span, so it retires the high and the low
/// the tape reached exactly the way `last_swept_ns` retires a settlement
/// interval - and it may therefore only run over a pass that is going to use
/// them. Taking it before the reading was checked threw the extremes away on a
/// failed pass, over an interval the unadvanced watermark then makes the next
/// pass re-sweep: the account was marked across that span with its extremes
/// silently dropped and the next span starting from its own first print, which
/// is precisely the spike-between-two-passes hole `extremes.rs` exists to
/// close, reopened on the failure path.
///
/// Ordering alone is what enforces this, so the two steps are here, in one
/// expression a reordering has to delete rather than move.
fn commit_pass(
    reads: Option<(MarkReads, Option<crate::extremes::PriceSpan>)>,
    extremes: &crate::extremes::PriceExtremes,
    unpaced: bool,
) -> Option<(MarkReads, Option<crate::extremes::PriceSpan>)> {
    let (reads, bounded_span) = reads?;
    let span = if unpaced {
        bounded_span
    } else {
        extremes.take()
    };
    Some((reads, span))
}

async fn run_blocking<F, T>(work: F) -> Option<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| {
            tracing::error!(%error, "fill sweep market-reading task failed");
        })
        .ok()
}

#[cfg(test)]
fn apply_engine_pass(
    engine: &mut mogwai_engine::Engine,
    results: &[ScanResult],
    settlement_marks: Vec<(mogwai_protocol::Symbol, u64, rust_decimal::Decimal)>,
    marks: &[(mogwai_protocol::Symbol, rust_decimal::Decimal)],
    to_ns: u64,
) -> (Vec<VenueMessage>, usize, usize) {
    // No tape under these callers, so no readings either: every pair is
    // invalidated, which is the same statement `Engine::mark` makes.
    let settlement_marks = settlement_marks
        .into_iter()
        .map(|(symbol, instant, px)| (symbol, instant, px, None))
        .collect();
    let marks: Vec<_> = marks
        .iter()
        .map(|(symbol, px)| (mogwai_protocol::Symbol::clone(symbol), *px, None))
        .collect();
    apply_engine_pass_on_clock(
        engine,
        results,
        settlement_marks,
        &marks,
        // No tape under these callers, so no span: the trail follows the mark,
        // which is the pre-extremes behaviour.
        &[],
        // No funding observations and no session close: these callers are the
        // unit tests, which drive settlement and marking rather than the clock.
        &[],
        to_ns,
        Some(
            results
                .iter()
                .map(|result| result.scanned_to_ns)
                .min()
                .map_or(to_ns, |reached| reached.min(to_ns)),
        ),
        // No ride and no session: these callers drive settlement and marking,
        // and an empty symbol scopes expiry to no order at all.
        "",
        &[],
        mogwai_protocol::SimClock {
            sim_epoch_ns: 0,
            wall_anchor_ns: 0,
            speed: 1.0,
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "one pass over one ledger needs every one of these: the scans, the settlement and mark prices, the funding observations, the session close for expiry, and the clock to stamp with"
)]
fn apply_engine_pass_on_clock(
    engine: &mut mogwai_engine::Engine,
    results: &[ScanResult],
    settlement_marks: Vec<(
        mogwai_protocol::Symbol,
        u64,
        rust_decimal::Decimal,
        Option<MarketReading>,
    )>,
    marks: &[(
        mogwai_protocol::Symbol,
        rust_decimal::Decimal,
        Option<MarketReading>,
    )],
    extremes: &[(
        mogwai_protocol::Symbol,
        rust_decimal::Decimal,
        rust_decimal::Decimal,
    )],
    funding: &[mogwai_engine::FundingObservation],
    to_ns: u64,
    cash_cut: Option<u64>,
    swept_symbol: &str,
    session_closes: &[u64],
    sim: mogwai_protocol::SimClock,
) -> (Vec<VenueMessage>, usize, usize) {
    let (mut events, emitted, scans_released_cash) =
        engine.apply_scans_on_clock(results, to_ns, sim);
    let mut originated = 0;
    for (symbol, instant, px, reading) in settlement_marks {
        let settled = engine.settle_read(&[(symbol, px, reading)], instant);
        originated += settled.originated_orders;
        events.extend(settled.events);
    }
    // Sale proceeds whose settlement period has run. Before the mark, so the
    // pass's single snapshot reports the freed cash rather than reporting it one
    // pass late.
    //
    // Only through what the walk proved, which the caller decides as
    // `cash_cut`: a drain budget that stopped the walk short leaves hits
    // between its reach and `to_ns` unseen, and a credit maturing there must
    // not become buying power ahead of them; a walk that answered nothing
    // proves no instant at all.
    let settled_cash =
        cash_cut.is_some_and(|cut| engine.release_settled_cash(cut)) | scans_released_cash;
    let marked = engine.mark_over_read(marks, extremes, to_ns);
    // Time-driven expiry, which has nothing to do with triggers: a Gtd limit
    // nothing ever approached must still stop resting at its instant, and a Day
    // order must stop resting when its session closes whether or not the tape
    // came near it. Only the swept river's own orders: `to_ns` is this boat's
    // clock, each boat's clock is anchored on its own placement instant, so it
    // says nothing about another river this ledger rides, and a Day order's
    // close is its own instrument's calendar.
    events.extend(engine.expire_orders(to_ns, swept_symbol, session_closes, to_ns));
    // Funding is priced by the observations themselves - each instant carries
    // the standing mark the venue read at it - so its ordering against the
    // mark no longer decides a price; it stays after the mark so the pass's
    // one snapshot reports both.
    let funded = engine.apply_funding(funding, to_ns);
    events.extend(funded.events);
    originated += marked.originated_orders;
    events.extend(marked.events);
    // Exactly one `AccountState` from this phase, recomputed after every
    // mutation in the phase. Choosing an existing snapshot by vector position
    // is insufficient: marking is computed before expiry and funding but its
    // events are appended after both, so the last appended snapshot can be the
    // oldest ledger state. The presence of a surviving snapshot still decides
    // whether one is emitted, preserving `DropNextAccountUpdate`.
    let last_state = events
        .iter()
        .rposition(|event| matches!(event, VenueMessage::AccountState(_)));
    if let Some(last_state) = last_state {
        let mut index = 0;
        events.retain(|event| {
            let keep = !matches!(event, VenueMessage::AccountState(_)) || index == last_state;
            index += 1;
            keep
        });
        let snapshot = engine.account_snapshot(to_ns);
        if let Some(state) = events
            .iter_mut()
            .find(|event| matches!(event, VenueMessage::AccountState(_)))
        {
            *state = VenueMessage::AccountState(snapshot);
        }
    } else if settled_cash {
        // Cash settling moves `free` and `locked` without moving `total` and
        // without producing an order event, so it is the one transition that
        // owes a snapshot nothing else in the pass would have taken. A consumer
        // watching its buying power is watching exactly this.
        events.push(VenueMessage::AccountState(engine.account_snapshot(to_ns)));
    }
    (events, emitted, originated)
}

/// Hand one executed batch to the connections it belongs to.
///
/// Execution is run-scoped; delivery stays per connection, because `ExecLanes`
/// is per connection. A connection whose reservation is refused gets the
/// ordinary `AdmissionRejected` on its priority lane and learns the real state
/// from `QueryOrders`/`QueryFills`; the execution is never rolled back. A
/// consumer's byte budget does not get to decide whether the market traded
/// through a price, and making it decide is what would wedge a book permanently
/// once a batch outgrew the fixed per-connection budget.
///
/// Attributed, not broadcast. An order-scoped or account-scoped frame reaches
/// only the connections of the ledger that produced it; what reaches everyone is what is genuinely about the
/// venue - a fault, a completion, a feed gap. This used to
/// broadcast unconditionally, so a socket received `OrderFilled` for orders
/// another socket placed. That was invisible while one connection per venue was
/// the only shape.
///
/// The account snapshot was the residual hole, and it was the expensive one.
/// Order attribution alone left `AccountState` unaddressed, so it fanned to
/// every lane - and the sweep takes one engine pass per account, so an
/// N-account venue sent each socket N snapshots per pass, N-1 of them somebody
/// else's balances and positions. Attribution is now [`crate::run::audience`],
/// an exhaustive classification with no catch-all, so the next ledger-owned
/// frame variant is a compile error rather than a silent broadcast.
///
/// The reservation is taken against the unfiltered batch size, so a connection
/// reserves for frames it may not receive. Over-reserving is the safe direction:
/// sizing per connection would mean filtering the batch once per lane before
/// knowing what to reserve, and a refusal costs the consumer only a requery.
///
/// Routed by the producing ledger, which is the one thing a swept batch knows
/// for certain: it is one engine pass over `producer`'s ledger, so every order
/// it names is that ledger's - a consumer's submission and a venue-minted
/// liquidation alike - and its account snapshot is that ledger's snapshot. A
/// ledger-owned frame goes to the lanes committed onto `producer.ledger` and
/// to no other, which is what keeps a pass that outlived its ledger - a reset
/// or a TTL collection replaced it under the same name while the sweep held
/// its `Arc` - away from the successor's connections. There used to be a
/// run-wide order ownership table here instead, retired by account name, and
/// both of those races went through it; see `Run::next_ledger`.
fn deliver(
    run: &Arc<Run>,
    producer: &crate::run::Account,
    shape: &mogwai_protocol::sizing::BookShape,
    events: &[VenueMessage],
    emitted: usize,
    originated: usize,
    ts: u64,
) {
    let subject = (!events.is_empty()).then_some(AdmissionSubject::Frame {});
    let mut closed = Vec::new();
    enum Route {
        Everyone,
        Ledger,
        Drop,
    }
    let routes: Vec<Route> = events
        .iter()
        .map(|event| match crate::run::audience(event) {
            crate::run::Audience::Venue => Route::Everyone,
            // The frame names its own account, and that name is checked
            // against the producer rather than trusted or ignored: a snapshot
            // of another account in this batch is a defect in whoever built
            // it, and delivering it to either account would be wrong.
            crate::run::Audience::Account(account) if *account == producer.account_id => {
                Route::Ledger
            }
            crate::run::Audience::Account(account) => {
                tracing::warn!(
                    named = %account.as_str(),
                    producer = %producer.account_id.as_str(),
                    "a swept frame named an account other than the ledger that produced it and \
                     was dropped"
                );
                Route::Drop
            }
            crate::run::Audience::Order => Route::Ledger,
            // A requester-scoped frame has no business in a swept batch: it
            // belongs to the connection that issued the request, which this
            // path cannot know, and broadcasting it would leak one consumer's
            // orders, fills or refusals to every other. Dropped loudly - the
            // defect is in whatever put it here, not in delivery.
            //
            // Order rejections the venue never recognized route here as of the
            // 2026-08-27 collapse of the `Unattributable` arm, and they are the
            // reason the drop is the right half of the trade rather than the
            // cautious one: such a frame echoes the submitting side's own
            // `client_order_id`, so a broadcast would tell every account that
            // another exists. Losing a frame nobody can attribute costs the
            // asker a rejection it will also see on its own lane; broadcasting
            // it costs every passenger the invisibility they are owed.
            crate::run::Audience::Requester => {
                tracing::warn!(
                    ?event,
                    "a requester-scoped frame reached swept delivery and was dropped; \
                     it must be delivered on the issuing lane instead"
                );
                Route::Drop
            }
        })
        .collect();
    for bound in run.bound_lanes() {
        let mine: Vec<VenueMessage> = events
            .iter()
            .zip(&routes)
            .filter(|(_, route)| match route {
                Route::Everyone => true,
                Route::Ledger => bound.ledger == producer.ledger,
                Route::Drop => false,
            })
            .map(|(event, _)| event.clone())
            .collect();
        if mine.is_empty() {
            continue;
        }
        let Some(reservation) = bound.lanes.reserve_swept(shape, emitted, originated) else {
            if refuse(&bound.lanes, subject.clone(), ts).is_err() {
                closed.push((bound.account_id.clone(), bound.id));
            }
            continue;
        };
        if bound
            .lanes
            .submit_produced(reservation, Instant::now(), None, mine)
            .is_err()
        {
            closed.push((bound.account_id.clone(), bound.id));
        }
    }
    // A lane whose receiver is gone is a connection that is already tearing
    // down; retiring it here means a wedged socket cannot make every later pass
    // pay for it.
    for (account_id, id) in closed {
        run.release_lanes(&account_id, id);
    }
}

/// Judge one account against its own policy, and act if a rule fired.
///
/// Returns the possibly-grown admission counts, because a flatten produces
/// venue-originated orders and fills that the delivery reservation has to cover.
///
/// A breach flattens and then locks. Flattening is the enforcement: the whole
/// point is that a strategy which would have been liquidated actually is. The
/// lock is what the breach action decides - until the next reset for a daily
/// limit, forever for a trailing drawdown - and it is read by the order-entry
/// gate rather than here.
///
/// Evaluated at `symbol`'s two price extremes, which is what `span` buys. Equity
/// is monotone in each price it depends on, so holding every other price fixed,
/// its extreme over the span is attained at one of them. That reproduces a
/// per-tick walk only for a fixed floor: a peak-equity trailing drawdown can be
/// breached by an interior print after an earlier spike raised its floor, and
/// `in_time_order` puts the high first when both extremes share an instant,
/// whatever the record order. Both are known gaps; closing them takes observing
/// every print of the span in record order. A spike that opened and closed
/// between two passes now spends
/// drawdown budget, and a collapse that recovered before the pass now breaches,
/// both of which they did at the venue being modelled.
///
/// The bound, since an account rides as many rivers as its passengers have
/// boarded. `span` carries the due boat's river alone; `valuation_at` marks
/// that one symbol at the extreme and values every other symbol the account
/// holds at its last read. So the cross-river component of equity is evaluated
/// at mark cadence, and the ratchet sees a partial reconstruction of the
/// interval ordered by whichever boat came due first. That is a stated bound of
/// the model, not a defect here. See `extremes` for the same statement at the
/// type that records the span.
///
/// The closing equity is observed last regardless, because that is the reading
/// the published risk state has to agree with.
#[expect(
    clippy::too_many_arguments,
    reason = "one account's judgement needs the ledger, the batch it rides on, the span the tape covered and the admission counts it may grow"
)]
fn enforce_policy(
    account_state: &crate::run::Account,
    engine: &mut mogwai_engine::Engine,
    events: &mut Vec<VenueMessage>,
    symbol: &mogwai_protocol::Symbol,
    span: Option<crate::extremes::PriceSpan>,
    to_ns: u64,
    emitted: usize,
    originated: usize,
) -> (usize, usize, bool) {
    let mut ledger = account_state
        .risk
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(currency) = ledger.policed_currency().map(str::to_owned) else {
        // Unpoliced. No equity is computed at all, so an unpoliced account pays
        // nothing for a feature it does not use.
        return (emitted, originated, false);
    };
    let Some(equity) = crate::risk::equity_in(engine, &currency) else {
        // Opening, boarding and order entry bound which currencies a policed
        // account can acquire, but two live residues remain: a spot fill can be
        // swept before the first mark prices its base asset, and that base-asset
        // balance itself is valued through the admitted pair's one hop. A warn
        // here is evidence of one of those windows or a hole in a door.
        // Enforcing against a wrong number remains worse than declining.
        tracing::warn!(
            account = %account_state.account_id.as_str(),
            %currency,
            "cannot value this account in its policy currency; risk is not enforced this pass",
        );
        return (emitted, originated, false);
    };
    // Resolve every valuation before mutating the risk ledger. A span is one
    // unit of policy evidence: consuming one extreme and silently skipping the
    // other would publish a judgement over a path the venue could not value.
    let mut readings = Vec::new();
    for (px, ts) in span.map_or_default(|span| span.in_time_order()) {
        let Some(extreme_equity) =
            engine.valuation_at(&currency, &[(mogwai_protocol::Symbol::clone(symbol), px)])
        else {
            tracing::warn!(
                account = %account_state.account_id.as_str(),
                %currency,
                symbol = %symbol,
                "cannot value a price extreme in this account's policy currency; risk is not enforced this pass",
            );
            return (emitted, originated, false);
        };
        readings.push((extreme_equity, ts));
    }

    // The span's extremes first, in time order, then the close. The first
    // breach remains the action, but the close is still observed so a lock's
    // peak ratchet agrees with the last ledger reading.
    let mut verdict = crate::risk::Verdict::Clear;
    for (extreme_equity, ts) in readings {
        if let crate::risk::Verdict::Breached(breach) = ledger.observe(extreme_equity, ts) {
            verdict = crate::risk::Verdict::Breached(breach);
            break;
        }
    }
    let closing_verdict = ledger.observe(equity, to_ns);
    if verdict == crate::risk::Verdict::Clear {
        verdict = closing_verdict;
    }
    drop(ledger);
    let crate::risk::Verdict::Breached(breach) = verdict else {
        return (emitted, originated, false);
    };
    tracing::warn!(
        account = %account_state.account_id.as_str(),
        rule = ?breach.rule,
        action = ?breach.action,
        equity = %breach.equity,
        threshold = %breach.threshold,
        "an account breached its risk policy",
    );
    // The breach contract: an account-wide emergency action at the triggering
    // instant. Every resting order is cancelled and every position, on any
    // river, is closed by a reduce-only IOC against its last recorded book.
    // That close is an attempt bounded by the book's depth, so residual
    // exposure can survive it. A terminating verdict still completes a
    // sole-account run after the attempt, residual or not, since a terminated
    // ledger is locked forever and nothing could act on it.
    let flattened = engine.liquidate_all(to_ns);
    let terminating = breach.action == mogwai_protocol::risk::BreachAction::Terminate;
    let mut added = flattened.events.len();
    let attempt_reported_state = flattened
        .events
        .iter()
        .any(|event| matches!(event, VenueMessage::AccountState(_)));
    events.extend(flattened.events);
    if terminating && !attempt_reported_state {
        // A close can be rejected before it emits a snapshot, and completion
        // follows this batch with no chance to reconcile, so the final account
        // state, residual exposure included, rides the batch explicitly.
        events.push(VenueMessage::AccountState(engine.account_snapshot(to_ns)));
        added += 1;
    }
    (
        emitted + added,
        originated + flattened.originated_orders,
        terminating,
    )
}

fn refuse(
    lane: &ExecLanes,
    subject: Option<AdmissionSubject>,
    ts: u64,
) -> Result<(), crate::admission::LaneClosed> {
    let Some(subject) = subject else {
        return Ok(());
    };
    // No priority slot either: the connection is already saturated, and the
    // fill is in the truth store regardless. Silence here costs nothing a
    // reconciliation query does not recover.
    let Some(slot) = lane.reserve_admission() else {
        return Ok(());
    };
    lane.emit_admission(
        slot,
        VenueMessage::AdmissionRejected {
            subject,
            reason: "execution output admission budget exhausted".into(),
            retryable: true,
            ts_event: ts,
        },
    )
}

/// The symbols a ledger's own seats read, from the one snapshot
/// `Account::awake_seats` took.
///
/// Derived from the seats alone, never intersected with a separately sampled
/// list of placed boats: a seat committed onto a boat placed after that list
/// was taken would be missing from the intersection, and the empty answer
/// would cancel every order of the account that had just sat down.
fn readable_symbols(seats: &[crate::boatyard::BoatKey]) -> Vec<mogwai_protocol::Symbol> {
    let mut readable: Vec<_> = seats
        .iter()
        .map(|key| mogwai_protocol::Symbol::from(key.river().symbol()))
        .collect();
    readable.sort();
    readable.dedup();
    readable
}

#[cfg(test)]
mod tests {
    use super::*;
    use mogwai_engine::{EngineConfig, MarginBreachAction, MarginPolicy, MarketReading};
    use mogwai_protocol::{
        AccountId, Command, Hit, InstrumentClass, InstrumentDef, OrderType, Side, SubmitOrder,
        TimeInForce, WireAssetClass,
    };
    use rust_decimal::Decimal;

    #[test]
    fn readable_is_the_symbols_of_the_ledgers_own_seats() {
        let run = crate::run::test_run();
        let btc = run.rivers.test_key("BTCUSDT");
        // Two seats on one river at two cadences name one symbol once.
        let slow = crate::boatyard::BoatKey::new(btc.clone(), 1.0).unwrap();
        let fast = crate::boatyard::BoatKey::new(btc, 2.0).unwrap();
        let readable = readable_symbols(&[slow, fast]);
        assert_eq!(readable, vec![mogwai_protocol::Symbol::from("BTCUSDT")]);
        assert!(readable_symbols(&[]).is_empty());
    }

    /// The gather phase's snapshot: a ledger whose last connection left reads
    /// as frozen, never as attended and seated on nothing. The two-snapshot
    /// shape it replaced - `is_frozen`, then `is_seated_on` per boat - could
    /// answer the second way when the release landed between them, and the
    /// sweep then cancelled the whole book as unreadable.
    #[tokio::test(flavor = "current_thread")]
    async fn a_ledger_whose_last_connection_left_reads_frozen_not_unseated() {
        let run = crate::run::test_run();
        let id = AccountId::parse("MOGWAI-001").unwrap();
        let (_attach, conn) = crate::run::admit_for_test(&run, &id, None);
        let (lanes, _rx) = ExecLanes::detached_as(conn.connection_id);
        let bound = run
            .bind_lanes(lanes, "MOGWAI-001", None)
            .expect("a committed connection binds");
        let account = run.account(&id);
        let symbol = mogwai_protocol::Symbol::from(run.default_symbol.as_ref());
        drop(
            run.resume(
                &account,
                &symbol,
                crate::run::at(1),
                conn.resumed_from_freeze,
                conn.connection_id,
            )
            .await,
        );
        assert!(
            account.awake_seats().is_some(),
            "a reading connection must leave the ledger awake, or the assertion below proves nothing"
        );
        run.release_lanes("MOGWAI-001", bound);
        assert_eq!(account.awake_seats(), None);
    }

    /// A terminating breach ends the run only when the run holds one ledger,
    /// and a frozen account is one the run still holds.
    ///
    /// The gate reads `accounts_held`, taken before the frozen filter. Reading
    /// the attached set instead - which is what it did - made the
    /// shared-exchange protection fail exactly when the other passengers
    /// happened to be between sockets: their accounts are skipped by the sweep,
    /// so the breaching one looks like the only account and completes a run
    /// whose other ledgers are still holding positions, orders and balances a
    /// returning socket can claim.
    ///
    /// What is asserted is the discriminator rather than the sweep, because the
    /// two counts differing is the whole of the defect: if a frozen account
    /// could never make them differ, the fix would be vacuous and this test
    /// would pass against the old code.
    #[tokio::test(flavor = "current_thread")]
    async fn a_frozen_account_is_still_an_account_this_run_holds() {
        let run = crate::run::test_run();
        let mine_account = AccountId::parse("MOGWAI-001").unwrap();
        let theirs_account = AccountId::parse("MOGWAI-002").unwrap();
        // An account is unattended until a connection of it is reading, so both
        // are admitted and bound and only one is then released. A test that
        // bound neither would find both frozen and prove nothing about the
        // split the gate turns on.
        let (_mine_attach, mine_conn) = crate::run::admit_for_test(&run, &mine_account, None);
        let (_theirs_attach, theirs_conn) = crate::run::admit_for_test(&run, &theirs_account, None);
        let (mine, _my_rx) = ExecLanes::detached_as(mine_conn.connection_id);
        let (theirs, _their_rx) = ExecLanes::detached_as(theirs_conn.connection_id);
        let mine_id = run
            .bind_lanes(mine, "MOGWAI-001", None)
            .expect("a committed connection binds");
        run.bind_lanes(theirs, "MOGWAI-002", None)
            .expect("a committed connection binds");
        let first = run.account(&mine_account);
        let second = run.account(&theirs_account);
        let symbol = mogwai_protocol::Symbol::from(run.default_symbol.as_ref());
        drop(
            run.resume(
                &first,
                &symbol,
                crate::run::at(1),
                mine_conn.resumed_from_freeze,
                mine_conn.connection_id,
            )
            .await,
        );
        drop(
            run.resume(
                &second,
                &symbol,
                crate::run::at(1),
                theirs_conn.resumed_from_freeze,
                theirs_conn.connection_id,
            )
            .await,
        );

        // The first passenger leaves. Its ledger survives - that is what makes
        // a reconnect a continuation - but it stops being attended.
        run.release_lanes("MOGWAI-001", mine_id);

        let held = run.accounts();
        // The fixture's own premise first. If the release did not actually
        // freeze anything, the two sets below are equal and the assertion that
        // matters would hold for a reason that has nothing to do with the gate.
        assert_eq!(
            held.iter().filter(|account| !account.is_frozen()).count(),
            1,
            "exactly one of the two accounts must be frozen, or this fixture \
             cannot tell the two counts apart"
        );

        // Read through the gate's own function rather than recomputed here. A
        // test that counted `accounts()` itself would pass whatever the gate
        // did, which is how the first version of this test came to pass against
        // the defect it names.
        assert!(
            !run.complete_if_sole(second.ledger, 1, 1),
            "a run holding two ledgers must not end on one account's breach, \
             even while the other is between sockets"
        );
        assert!(run.completion().borrow().is_none());
    }

    /// The completion gate is decided at publication, against the ledger the
    /// run holds by identity. A pass that outlived its ledger - replaced by a
    /// reset while the pass awaited - must not end a run whose live ledger is
    /// healthy, and a run that opened a second account after the pass began
    /// must not end on the first one's breach.
    #[tokio::test(flavor = "current_thread")]
    async fn a_breach_ends_the_run_only_on_the_ledger_it_still_holds() {
        let run = crate::run::test_run();
        let account = AccountId::parse("MOGWAI-001").unwrap();
        let retired = run.account(&account);
        let successor = run.claim_account(&account, true, None, true);
        assert_ne!(
            retired.ledger, successor.ledger,
            "the fixture must replace the ledger"
        );
        assert_eq!(
            run.accounts().len(),
            1,
            "a replacement holds one ledger, never zero"
        );
        assert!(
            !run.complete_if_sole(retired.ledger, 1, 1),
            "a retired ledger's breach ended a run whose live ledger is healthy"
        );
        assert!(run.completion().borrow().is_none());

        drop(run.account(&AccountId::parse("MOGWAI-002").unwrap()));
        assert!(
            !run.complete_if_sole(successor.ledger, 1, 1),
            "a breach ended a run that holds a second ledger"
        );
        assert!(run.completion().borrow().is_none());
    }

    /// The other half: on the venue's one ledger the breach does end the run,
    /// exactly once, and a later completion does not overwrite the pair a
    /// receiver already read.
    #[tokio::test(flavor = "current_thread")]
    async fn the_sole_ledgers_breach_ends_the_run_once() {
        let run = crate::run::test_run();
        let only = run.account(&AccountId::parse("MOGWAI-001").unwrap());
        assert!(run.complete_if_sole(only.ledger, 5, 6));
        assert!(
            !run.complete(7, 8),
            "the deadline arriving second must not republish"
        );
        assert_eq!(*run.completion().borrow(), Some((5, 6)));
    }

    /// A sweep pass holding an account whose ledger was replaced asks its
    /// questions of that ledger, not of the name: it finds it frozen and
    /// unseated even while the successor is attended and riding, so the pass
    /// does not sweep the retired book on the successor's clock.
    #[test]
    fn a_retired_ledger_does_not_borrow_its_successors_attendance() {
        let run = crate::run::test_run();
        let account = AccountId::parse("MOGWAI-001").unwrap();
        let retired = run.account(&account);
        let successor = run.claim_account(&account, true, None, true);
        let key = crate::boatyard::BoatKey::new(run.rivers.test_key("BTCUSDT"), 1.0).unwrap();
        let observed = run.ledger_incarnation(&account);
        let mut reservation = run
            .reserve_admission(
                account.as_str(),
                None,
                crate::registry::Seat {
                    river: key.river().clone(),
                    speed_micros: key.speed_micros(),
                    start_ns: None,
                },
                false,
                observed,
            )
            .unwrap();
        let (_attach, _committed) = run
            .commit_admission(&mut reservation, &successor, Some(key.clone()), true)
            .expect("a live reservation commits");
        assert!(!successor.is_frozen());
        assert!(successor.is_seated_on(&key));
        assert!(
            retired.is_frozen(),
            "a retired ledger borrowed its successor's attendance"
        );
        assert!(
            !retired.is_seated_on(&key),
            "a retired ledger borrowed its successor's ride"
        );
    }

    /// A fill swept on one account's ledger must not reach another account.
    ///
    /// The whole point of the attribution in `deliver`: before it, every bound
    /// lane received every sweep-produced frame, so an account was told about
    /// orders it never placed. Reverting the filter makes the second assertion
    /// fail - the unrelated connection receives the fill.
    #[tokio::test(flavor = "current_thread")]
    async fn a_swept_fill_reaches_only_the_account_whose_ledger_produced_it() {
        let run = crate::run::test_run();
        // Admitted through the real path, because a lane only becomes
        // deliverable once its connection has been committed and reaches its
        // reading boundary.
        let mine_account = AccountId::parse("MOGWAI-001").unwrap();
        let theirs_account = AccountId::parse("MOGWAI-002").unwrap();
        let (_mine_attach, mine_conn) = crate::run::admit_for_test(&run, &mine_account, None);
        let (_theirs_attach, theirs_conn) = crate::run::admit_for_test(&run, &theirs_account, None);
        let (mine, mut my_rx) = ExecLanes::detached_as(mine_conn.connection_id);
        let (theirs, mut their_rx) = ExecLanes::detached_as(theirs_conn.connection_id);
        run.bind_lanes(mine.clone(), "MOGWAI-001", None)
            .expect("a committed connection binds");
        run.bind_lanes(theirs.clone(), "MOGWAI-002", None)
            .expect("a committed connection binds");
        let order: mogwai_protocol::VenueOrderId = "V-1".into();
        let producer = run.account(&mine_account);

        let events = vec![VenueMessage::OrderFilled(mogwai_protocol::OrderFilled {
            client_order_id: "C-1".into(),
            venue_order_id: order,
            trade_id: "T-1".into(),
            symbol: mogwai_protocol::Symbol::from("BTCUSDT"),
            position_id: None,
            side: Side::Buy,
            last_qty: Decimal::ONE,
            last_px: Decimal::from(100),
            leaves_qty: Decimal::ONE,
            commission: Decimal::ZERO,
            commission_currency: "USDT".into(),
            liquidity_side: mogwai_protocol::LiquiditySide::Taker,
            ts_event: 1,
        })];
        deliver(
            &run,
            &producer,
            &mogwai_protocol::sizing::BookShape {
                balances: 1,
                positions: 1,
                margins: 1,
                open_orders: 1,
                closed_orders: 1,
                recorded_fills: 1,
            },
            &events,
            1,
            0,
            1,
        );

        assert!(
            my_rx.held_rx.try_recv().is_ok(),
            "the submitting connection must receive its own fill"
        );
        assert!(
            their_rx.held_rx.try_recv().is_err(),
            "a connection that submitted nothing must not learn about another's fill"
        );
    }

    /// A ledger replaced under the same name while a sweep held it cannot
    /// reach its successor's connections.
    ///
    /// The sweep takes its `Arc<Account>`s at the top of a pass and holds them
    /// across awaits, so a reconnect reset can replace the ledger before the
    /// pass delivers. Routed by account name, the old ledger's fill reached the
    /// successor's lane; routed by ledger, it reaches nobody the successor
    /// owns. Sequenced exactly as `/ws` sequences a reset, with the stale pass
    /// forced rather than raced. Routing `Route::Ledger` by `bound.account_id`
    /// instead makes the first assertion fail.
    #[tokio::test(flavor = "current_thread")]
    async fn a_replaced_ledgers_fill_never_reaches_its_successor() {
        let run = crate::run::tests::run_with_reset(1_000, 400, None, true);
        let account = AccountId::parse("RESET-002").unwrap();
        // The ledger a sweep pass took before the reset.
        let stale = run.account(&account);
        let observed = run.ledger_incarnation(&account);
        let resetting = run.claim_discards_ledger(&account, true, Some("new"));
        assert!(resetting, "the fixture must actually reset");
        let mut reservation = run
            .reserve_admission(
                account.as_str(),
                Some("new"),
                crate::registry::Seat {
                    river: run.rivers.test_key("BTCUSDT"),
                    speed_micros: crate::boatyard::quantize_speed(1.0).unwrap(),
                    start_ns: None,
                },
                resetting,
                observed,
            )
            .unwrap();
        let fresh = run.claim_account(&account, true, Some("new"), resetting);
        assert_ne!(fresh.ledger, stale.ledger, "the reset minted a new ledger");
        let (_attach, committed) = run
            .commit_admission(&mut reservation, &fresh, None, true)
            .expect("a live reservation commits");
        let (lanes, mut rx) = ExecLanes::detached_as(committed.connection_id);
        run.bind_lanes(lanes, account.as_str(), Some("new"))
            .expect("a committed connection binds");

        let fill = |venue_order_id: &str| {
            vec![VenueMessage::OrderFilled(mogwai_protocol::OrderFilled {
                client_order_id: "C-1".into(),
                venue_order_id: venue_order_id.into(),
                trade_id: "T-1".into(),
                symbol: mogwai_protocol::Symbol::from("BTCUSDT"),
                position_id: None,
                side: Side::Buy,
                last_qty: Decimal::ONE,
                last_px: Decimal::from(100),
                leaves_qty: Decimal::ZERO,
                commission: Decimal::ZERO,
                commission_currency: "USDT".into(),
                liquidity_side: mogwai_protocol::LiquiditySide::Taker,
                ts_event: 1,
            })]
        };
        let shape = mogwai_protocol::sizing::BookShape {
            balances: 1,
            positions: 1,
            margins: 1,
            open_orders: 1,
            closed_orders: 1,
            recorded_fills: 1,
        };
        deliver(&run, &stale, &shape, &fill("V-old"), 1, 0, 1);
        assert!(
            rx.held_rx.try_recv().is_err(),
            "a fill on the discarded ledger reached the successor's connection"
        );
        deliver(&run, &fresh, &shape, &fill("V-new"), 1, 0, 1);
        assert!(
            rx.held_rx.try_recv().is_ok(),
            "the successor's own fill must still reach it"
        );
    }

    /// A venue-originated order's fill reaches only the account whose ledger
    /// produced it - nobody submitted it, and it still reaches its account.
    ///
    /// This was the one deliberate hole in the invisibility property: a
    /// liquidation order the venue mints has no submitting connection, the
    /// run-wide ownership table this venue kept then missed it, and the fill
    /// broadcast to every lane. Ruled closed 2026-08-20, and now closed by
    /// construction: delivery routes by the producing ledger, so a submission
    /// and a venue-minted order are the same case.
    #[tokio::test(flavor = "current_thread")]
    async fn a_venue_originated_fill_reaches_only_the_account_that_produced_it() {
        let run = crate::run::test_run();
        // Admitted through the real path, because a lane only becomes
        // deliverable once its connection has been committed and reaches its
        // reading boundary.
        let mine_account = AccountId::parse("MOGWAI-001").unwrap();
        let theirs_account = AccountId::parse("MOGWAI-002").unwrap();
        let (_mine_attach, mine_conn) = crate::run::admit_for_test(&run, &mine_account, None);
        let (_theirs_attach, theirs_conn) = crate::run::admit_for_test(&run, &theirs_account, None);
        let (mine, mut my_rx) = ExecLanes::detached_as(mine_conn.connection_id);
        let (theirs, mut their_rx) = ExecLanes::detached_as(theirs_conn.connection_id);
        run.bind_lanes(mine.clone(), "MOGWAI-001", None)
            .expect("a committed connection binds");
        run.bind_lanes(theirs.clone(), "MOGWAI-002", None)
            .expect("a committed connection binds");

        // The shape a risk flatten produces: a venue-minted id under the
        // reserved prefix, never seen by any dispatcher.
        let events = vec![VenueMessage::OrderFilled(mogwai_protocol::OrderFilled {
            client_order_id: "RISK-1".into(),
            venue_order_id: "V-9".into(),
            trade_id: "T-9".into(),
            symbol: mogwai_protocol::Symbol::from("BTCUSDT"),
            position_id: None,
            side: Side::Sell,
            last_qty: Decimal::ONE,
            last_px: Decimal::from(100),
            leaves_qty: Decimal::ZERO,
            commission: Decimal::ZERO,
            commission_currency: "USDT".into(),
            liquidity_side: mogwai_protocol::LiquiditySide::Taker,
            ts_event: 1,
        })];
        deliver(
            &run,
            &run.account(&mine_account),
            &mogwai_protocol::sizing::BookShape {
                balances: 1,
                positions: 1,
                margins: 1,
                open_orders: 1,
                closed_orders: 1,
                recorded_fills: 1,
            },
            &events,
            1,
            1,
            1,
        );

        assert!(
            my_rx.held_rx.try_recv().is_ok(),
            "the liquidated account must receive the fill that closed its position"
        );
        assert!(
            their_rx.held_rx.try_recv().is_err(),
            "a venue-originated fill must not reach an account it does not concern"
        );
    }

    /// An account snapshot reaches only the connections bound to that account.
    ///
    /// The residual half of the same attribution: `AccountState` names no order,
    /// so order-only attribution read it as venue-wide and fanned one
    /// account's balances and positions to every other account. The sweep
    /// takes a pass per account, so this happened on every pass rather than at
    /// some edge. Asserting on the frame rather than on receipt is the point -
    /// the wrong lane receiving something is only a bug because of what the
    /// something is.
    #[tokio::test(flavor = "current_thread")]
    async fn a_swept_account_snapshot_reaches_only_that_account() {
        let run = crate::run::test_run();
        // Admitted through the real path, because a lane only becomes
        // deliverable once its connection has been committed and reaches its
        // reading boundary.
        let mine_account = AccountId::parse("MOGWAI-001").unwrap();
        let theirs_account = AccountId::parse("MOGWAI-002").unwrap();
        let (_mine_attach, mine_conn) = crate::run::admit_for_test(&run, &mine_account, None);
        let (_theirs_attach, theirs_conn) = crate::run::admit_for_test(&run, &theirs_account, None);
        let (mine, mut my_rx) = ExecLanes::detached_as(mine_conn.connection_id);
        let (theirs, mut their_rx) = ExecLanes::detached_as(theirs_conn.connection_id);
        run.bind_lanes(mine.clone(), "MOGWAI-001", None)
            .expect("a committed connection binds");
        run.bind_lanes(theirs.clone(), "MOGWAI-002", None)
            .expect("a committed connection binds");

        let events = vec![VenueMessage::AccountState(mogwai_protocol::AccountState {
            account_id: AccountId::parse("MOGWAI-002").expect("a legal account label"),
            balances: vec![mogwai_protocol::Balance {
                currency: "USDT".into(),
                total: Decimal::from(100_000),
                free: Decimal::from(100_000),
                locked: Decimal::ZERO,
                held: None,
            }],
            positions: Vec::new(),
            margins: Vec::new(),
            risk: None,
            order: None,
            ts_event: 1,
        })];
        deliver(
            &run,
            &run.account(&theirs_account),
            &mogwai_protocol::sizing::BookShape {
                balances: 1,
                positions: 1,
                margins: 1,
                open_orders: 1,
                closed_orders: 1,
                recorded_fills: 1,
            },
            &events,
            1,
            0,
            1,
        );

        assert!(
            their_rx.held_rx.try_recv().is_ok(),
            "the account the snapshot is about must receive it"
        );
        assert!(
            my_rx.held_rx.try_recv().is_err(),
            "a connection on another account must not receive its balances"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_market_walk_does_not_occupy_the_runtime_worker() {
        let runtime_thread = std::thread::current().id();
        let walk = run_blocking(move || {
            std::thread::sleep(Duration::from_millis(50));
            std::thread::current().id()
        });
        tokio::pin!(walk);
        tokio::select! {
            biased;
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
            _ = &mut walk => panic!("blocking walk occupied the runtime worker"),
        };
        let walked_thread = walk.await.unwrap();
        assert_ne!(walked_thread, runtime_thread);
    }

    #[test]
    fn an_unread_pass_leaves_its_settlement_span_owed() {
        let calendar = mogwai_data::SessionCalendar {
            utc_offset_minutes: 0,
            // Wraps the week, so every minute but the epoch-week's first is
            // open and the settlement crossing below cannot be a closure.
            open_windows: vec![mogwai_data::WeeklyWindow {
                start_minute: 1,
                end_minute: 0,
            }],
            settlement_minute_of_day: Some(960),
            envelope: None,
        };
        calendar.validate().expect("a valid always-open calendar");
        let start = 0u64;
        let week_ns = 7 * 86_400_000_000_000u64;
        let instant = calendar.settlement_instants(start, week_ns)[0];
        // The pass that crossed the settlement and failed to read a price for
        // it, then the pass after it.
        let crossed_to = instant + 60_000_000_000;
        let next_to = crossed_to + 60_000_000_000;

        let held = frontier_after(start, crossed_to, false);
        assert_eq!(held, start, "an unread pass may not move the watermark");
        assert!(
            calendar
                .settlement_instants(held, next_to)
                .contains(&instant),
            "the held watermark must leave the settlement to the next pass"
        );
        // Stated so the assertion above cannot be read as vacuous: the span is
        // the sole record, so an advanced watermark loses the instant outright.
        assert!(
            !calendar
                .settlement_instants(crossed_to, next_to)
                .contains(&instant)
        );
        assert_eq!(
            frontier_after(start, crossed_to, true),
            crossed_to,
            "a pass that did read its prices advances normally"
        );
    }

    /// The destructive-read half of the same guard: a pass that abandons its
    /// interval must not have consumed that interval's price extremes.
    ///
    /// `take` is a consuming read, so taking it before the reading was checked
    /// left the high and the low of an interval the venue then re-swept gone
    /// permanently - the account marked over a span whose extremes had been
    /// dropped, which is the hole `extremes.rs` exists to close.
    #[test]
    fn an_unread_pass_leaves_its_price_extremes_owed() {
        let extremes = crate::extremes::PriceExtremes::default();
        let mut writer = crate::extremes::SpanWriter::default();
        extremes.record(&mut writer, rust_decimal::Decimal::from(140), 1);
        extremes.record(&mut writer, rust_decimal::Decimal::from(90), 2);

        assert!(
            commit_pass(None, &extremes, false).is_none(),
            "a failed reading abandons the pass"
        );

        // The next pass re-sweeps the same interval, and must still find the
        // spike the tape actually printed in it.
        let (_reads, span) = commit_pass(
            Some(((Vec::new(), Vec::new(), Vec::new()), None)),
            &extremes,
            false,
        )
        .expect("the reading succeeded");
        let span = span.expect("the tape printed in this interval");
        assert_eq!(span.high_px, rust_decimal::Decimal::from(140));
        assert_eq!(span.low_px, rust_decimal::Decimal::from(90));

        // And a committed pass does consume it, so the next span starts from
        // its own prints rather than re-ratcheting a peak already spent.
        let (_reads, span) = commit_pass(
            Some(((Vec::new(), Vec::new(), Vec::new()), None)),
            &extremes,
            false,
        )
        .expect("the reading succeeded");
        assert!(span.is_none(), "a committed pass consumes the span");
    }

    /// The settlement half of the frontier guard, at the layer that decides it.
    ///
    /// An unreadable ordinary mark is dropped and the pass proceeds; an
    /// unreadable settlement price refuses the whole read, which is what makes
    /// `frontier_after` leave the span owed. Before this, `read_marks` filtered
    /// both alike, so a settlement instant whose price could not be read was
    /// retired by a watermark that then never looked back at it.
    #[test]
    fn an_unreadable_settlement_price_refuses_the_whole_read() {
        let profiles = crate::fills::test_rivers();
        let readable = crate::source::TAPE_ORIGIN_NS + 86_400_000_000_000;
        let known: mogwai_protocol::Symbol = "BTCUSDT".into();
        let unknown: mogwai_protocol::Symbol = "NOT-A-SYMBOL".into();

        let (marks, settlement_marks) = read_marks(
            std::slice::from_ref(&known),
            &[(std::sync::Arc::clone(&known), readable)],
            readable,
            &profiles,
        )
        .expect("a readable pair answers");
        assert_eq!(marks.len(), 1);
        assert_eq!(settlement_marks.len(), 1);

        let (marks, settlement_marks) = read_marks(
            &[
                std::sync::Arc::clone(&known),
                std::sync::Arc::clone(&unknown),
            ],
            &[(std::sync::Arc::clone(&known), readable)],
            readable,
            &profiles,
        )
        .expect("an unreadable ordinary mark is dropped, not fatal");
        assert_eq!(marks.len(), 1);
        assert_eq!(settlement_marks.len(), 1);

        assert!(
            read_marks(
                std::slice::from_ref(&known),
                &[
                    (std::sync::Arc::clone(&known), readable),
                    (unknown, readable)
                ],
                readable,
                &profiles,
            )
            .is_none(),
            "one unreadable settlement price refuses the pass"
        );
    }

    fn engine_with_position() -> mogwai_engine::Engine {
        let def = InstrumentDef {
            symbol: "MNQ".into(),
            class: InstrumentClass::Future {
                underlying: "NQ".into(),
                settlement_currency: "USD".into(),
                multiplier: Decimal::from(2),
                asset_class: WireAssetClass::Index,
            },
            price_precision: 2,
            size_precision: 0,
            price_increment: Decimal::new(25, 2),
            size_increment: Decimal::ONE,
        };
        let mut engine = mogwai_engine::Engine::build(EngineConfig {
            account_id: AccountId::parse("TEST-001").unwrap(),
            instruments: vec![def],
            balances: HashMap::from([("USD".into(), Decimal::from(10_000))]),
            fill_seed: 7,
            oms_type: mogwai_protocol::OmsType::Netting,
            id_namespace: None,
        });
        engine.set_margin_policy(
            "MNQ".into(),
            MarginPolicy {
                initial_per_contract: Decimal::from(2_000),
                maintenance_per_contract: Decimal::from(1_800),
                breach_action: MarginBreachAction::Refuse,
                basis: Default::default(),
            },
        );
        let order = SubmitOrder {
            client_order_id: "OPEN".into(),
            symbol: "MNQ".into(),
            position_id: None,
            side: Side::Buy,
            order_type: OrderType::Market,
            quantity: Decimal::ONE,
            price: Some(Decimal::from(21_000)),
            trigger_price: None,
            trail_offset: None,
            limit_offset: None,
            activation_price: None,
            reduce_only: false,
            post_only: false,
            time_in_force: TimeInForce::Gtc,
            expire_time: None,
            link: None,
        };
        engine.process_with_market(
            Command::SubmitOrder(order),
            1,
            Some(MarketReading::flat(Decimal::from(21_000), 1, 0)),
        );
        engine
    }

    fn engine_with_perpetual_position() -> mogwai_engine::Engine {
        let def = InstrumentDef {
            symbol: "BTCUSDT.P".into(),
            class: InstrumentClass::Perpetual {
                underlying: "BTC".into(),
                settlement_currency: "USDT".into(),
                multiplier: Decimal::ONE,
                asset_class: WireAssetClass::Cryptocurrency,
                funding_interval_ns: 8 * 3_600 * 1_000_000_000,
                funding_rate: Decimal::new(1, 4),
                index_symbol: None,
                funding_clamp: Decimal::ZERO,
            },
            price_precision: 2,
            size_precision: 0,
            price_increment: Decimal::new(1, 2),
            size_increment: Decimal::ONE,
        };
        let mut engine = mogwai_engine::Engine::build(EngineConfig {
            account_id: AccountId::parse("TEST-001").unwrap(),
            instruments: vec![def],
            balances: HashMap::from([("USDT".into(), Decimal::from(100_000))]),
            fill_seed: 7,
            oms_type: mogwai_protocol::OmsType::Netting,
            id_namespace: None,
        });
        engine.set_margin_policy(
            "BTCUSDT.P".into(),
            MarginPolicy {
                initial_per_contract: Decimal::ZERO,
                maintenance_per_contract: Decimal::ZERO,
                breach_action: MarginBreachAction::Refuse,
                basis: Default::default(),
            },
        );
        engine.process_with_market(
            Command::SubmitOrder(SubmitOrder {
                client_order_id: "OPEN-PERP".into(),
                symbol: "BTCUSDT.P".into(),
                position_id: None,
                side: Side::Buy,
                order_type: OrderType::Market,
                quantity: Decimal::ONE,
                price: Some(Decimal::from(50_000)),
                trigger_price: None,
                trail_offset: None,
                limit_offset: None,
                activation_price: None,
                reduce_only: false,
                post_only: false,
                time_in_force: TimeInForce::Gtc,
                expire_time: None,
                link: None,
            }),
            1,
            Some(MarketReading::flat(Decimal::from(50_000), 1, 0)),
        );
        engine
    }

    /// The account for the tick-resolution tests: long one MNQ at 21,000 under
    /// a trailing drawdown, on a venue whose engine already holds the position.
    async fn policed_account_with_action(
        run: &Arc<crate::run::Run>,
        amount: u64,
        action: mogwai_protocol::risk::BreachAction,
    ) -> Arc<crate::run::Account> {
        let account = AccountId::parse("RISK-001").unwrap();
        run.open_account(
            &account,
            HashMap::from([("USD".to_string(), Decimal::from(10_000))]),
            mogwai_protocol::risk::AccountPolicy {
                trailing_drawdown: Some(mogwai_protocol::risk::TrailingDrawdown {
                    amount: Decimal::from(amount),
                    basis: mogwai_protocol::risk::TrailingBasis::PeakEquity,
                    lock_at_equity: None,
                    on_breach: action,
                }),
                daily_loss_limit: None,
                reset_minute_utc: 0,
                currency: Some("USD".to_owned()),
                ..mogwai_protocol::risk::AccountPolicy::default()
            },
        )
        .expect("a fresh account opens");
        let account_state = run.account(&account);
        *account_state.engine.lock().await = engine_with_position();
        account_state
    }

    async fn policed_account(run: &Arc<crate::run::Run>, amount: u64) -> Arc<crate::run::Account> {
        policed_account_with_action(run, amount, mogwai_protocol::risk::BreachAction::Terminate)
            .await
    }

    /// The gap this closes. A spike that opened and closed entirely between two
    /// sweep passes used to be invisible: the pass saw only the closing mark, so
    /// the account kept drawdown room it had actually spent. The span carries
    /// the high, so the ratchet sees it.
    ///
    /// One MNQ long at 21,000 with a 2 multiplier: a 100-point spike is 200
    /// dollars of equity, so a 500-dollar trail that ratcheted spends 200 of it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_spike_between_two_passes_spends_drawdown_budget() {
        let run = crate::run::test_run();
        let account_state = policed_account(&run, 500).await;
        let mut engine = account_state.engine.lock().await;
        let mut events = Vec::new();
        let symbol = mogwai_protocol::Symbol::from("MNQ");
        // The tape spiked to 21,100 and came back to 21,000, which is the only
        // price a mark-cadence evaluation would ever have seen.
        engine.mark(
            &[(
                mogwai_protocol::Symbol::clone(&symbol),
                Decimal::from(21_000),
            )],
            10,
        );
        let span = crate::extremes::PriceSpan {
            high_px: Decimal::from(21_100),
            high_ns: 5,
            low_px: Decimal::from(21_000),
            low_ns: 9,
        };
        let (_, _, terminated) = enforce_policy(
            &account_state,
            &mut engine,
            &mut events,
            &symbol,
            Some(span),
            10,
            0,
            0,
        );
        assert!(!terminated, "the spike breaches nothing on its own");
        let state = account_state
            .risk
            .lock()
            .unwrap()
            .preview_state(engine.valuation_in("USD").expect("valuable"));
        assert_eq!(
            state.peak_equity,
            Decimal::from(10_200),
            "the peak ratcheted to the spike, not to the close"
        );
        assert_eq!(
            state.trailing_remaining,
            Some(Decimal::from(300)),
            "flat on the pass and 200 of the 500 budget is gone",
        );
    }

    /// A policy that names a currency and sets no rule is unpoliced, valid and
    /// reachable, and this pass must not value it.
    ///
    /// The gate used to read `ledger.currency()` under a comment claiming the
    /// `else` arm was the unpoliced one - a claim that expression does not
    /// check. Such an account was valued and run against every rule it does not
    /// have, which reaches no false breach and is therefore invisible. The
    /// observable that does move is the day anchor: `observe` rolls
    /// `day_open_equity` onto the reading whenever the pass crosses a day
    /// boundary, and it does that with no rule set, so an anchor still sitting
    /// on the opening balance is the pass declining to value the account at
    /// all. The ratchet is the wrong observable here and was tried first: the
    /// peak only moves inside the trailing-drawdown arm, so a policy with no
    /// rules leaves it flat either way and the assertion could not fail.
    #[tokio::test(flavor = "current_thread")]
    async fn a_currency_with_no_rule_is_not_valued_by_the_pass() {
        let run = crate::run::test_run();
        let account = AccountId::parse("RISK-002").unwrap();
        run.open_account(
            &account,
            HashMap::from([("USD".to_string(), Decimal::from(10_000))]),
            mogwai_protocol::risk::AccountPolicy {
                currency: Some("USD".to_owned()),
                ..mogwai_protocol::risk::AccountPolicy::default()
            },
        )
        .expect("a currency with no rule is a valid policy");
        let account_state = run.account(&account);
        *account_state.engine.lock().await = engine_with_position();
        let mut engine = account_state.engine.lock().await;
        let symbol = mogwai_protocol::Symbol::from("MNQ");
        engine.mark(
            &[(
                mogwai_protocol::Symbol::clone(&symbol),
                Decimal::from(21_500),
            )],
            10,
        );
        // Two days in, so the pass crosses a day boundary and would re-anchor.
        let to_ns = 2 * 86_400 * 1_000_000_000;
        let mut events = Vec::new();
        let (_, _, terminated) = enforce_policy(
            &account_state,
            &mut engine,
            &mut events,
            &symbol,
            None,
            to_ns,
            0,
            0,
        );
        assert!(!terminated, "there is no rule to breach");
        let equity = engine.valuation_in("USD").expect("valuable");
        assert_eq!(
            equity,
            Decimal::from(11_000),
            "the mark is worth 1,000 more than the opening balance, so a re-anchor is visible"
        );
        assert_eq!(
            account_state
                .risk
                .lock()
                .unwrap()
                .preview_state(equity)
                .day_open_equity,
            Decimal::from(10_000),
            "an unpoliced account must not be valued, so its day never re-anchored"
        );
    }

    /// A policed account's own remaining budget rides out on its account
    /// frames, so a strategy can size against it.
    ///
    /// Asserting on the frame rather than on the ledger is the point. The
    /// ledger has always known the number - `GET /account` has published it
    /// since it existed - and what was missing is that no pushed frame carried
    /// it, so a strategy driving the venue through a nautilus host could not
    /// reach it at all. A test that read `account_state.risk` would pass
    /// against exactly the tree that had the defect.
    ///
    /// What this does not cover, stated so nobody reads it as more: it calls
    /// `stamp_account_risk` directly, so it pins what the stamp produces and
    /// not that either production path takes it. Delete the call in
    /// `sweeper`'s pass or in `process_order_cmd` and this test still passes.
    /// Nothing holds those two call sites yet. Closing that wants a
    /// socket-level test observing the frames a real passenger receives, which
    /// is where a dropped stamp would actually show.
    #[tokio::test(flavor = "current_thread")]
    async fn a_policed_accounts_frames_carry_its_remaining_budget() {
        let run = crate::run::test_run();
        let account_state = policed_account(&run, 500).await;
        let mut engine = account_state.engine.lock().await;
        let mut events = vec![VenueMessage::AccountState(engine.account_snapshot(10))];
        assert!(
            matches!(&events[0], VenueMessage::AccountState(frame) if frame.risk.is_none()),
            "the engine owns no risk policy, so the frame leaves its ledger bare"
        );

        crate::http::stamp_account_risk(&account_state, &mut events);

        let VenueMessage::AccountState(frame) = &events[0] else {
            panic!("the batch still holds one account frame");
        };
        let risk = frame
            .risk
            .as_ref()
            .expect("a policed account publishes what is being enforced against it");
        assert_eq!(
            risk.trailing_remaining,
            Some(Decimal::from(500)),
            "the whole 500-dollar trail is intact on an account that has not traded"
        );
    }

    /// The other half, and the reason the stamp asks before it fills: an
    /// unpoliced account has no thresholds, so it has no budget to report. A
    /// risk block of all-absent optionals would read as a policed account with
    /// nothing left, which is the opposite of the truth.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unpoliced_accounts_frames_carry_no_budget() {
        let run = crate::run::test_run();
        let account = AccountId::parse("BARE-001").unwrap();
        run.open_account(
            &account,
            HashMap::from([("USD".to_string(), Decimal::from(10_000))]),
            // The default policy, which polices nothing.
            mogwai_protocol::risk::AccountPolicy::default(),
        )
        .expect("a fresh account opens");
        let account_state = run.account(&account);
        let mut engine = account_state.engine.lock().await;
        let mut events = vec![VenueMessage::AccountState(engine.account_snapshot(10))];

        crate::http::stamp_account_risk(&account_state, &mut events);

        assert!(
            matches!(&events[0], VenueMessage::AccountState(frame) if frame.risk.is_none()),
            "an account under no policy has no budget, and says so by absence"
        );
    }

    /// The other half: a collapse that recovered before the pass. A
    /// mark-cadence evaluation sees an account comfortably inside its floor; the
    /// account was liquidated at the venue being modelled.
    #[tokio::test(flavor = "current_thread")]
    async fn a_collapse_that_recovered_before_the_pass_still_breaches() {
        let run = crate::run::test_run();
        let account_state = policed_account(&run, 500).await;
        let mut engine = account_state.engine.lock().await;
        let mut events = Vec::new();
        let symbol = mogwai_protocol::Symbol::from("MNQ");
        engine.mark(
            &[(
                mogwai_protocol::Symbol::clone(&symbol),
                Decimal::from(21_000),
            )],
            10,
        );
        // Down 400 points - 800 dollars, well through a 500-dollar floor - and
        // back before the pass looked.
        let span = crate::extremes::PriceSpan {
            high_px: Decimal::from(21_000),
            high_ns: 9,
            low_px: Decimal::from(20_600),
            low_ns: 5,
        };
        let (_, _, terminated) = enforce_policy(
            &account_state,
            &mut engine,
            &mut events,
            &symbol,
            Some(span),
            10,
            0,
            0,
        );
        assert!(
            terminated,
            "the account crossed its floor inside the span and is dead",
        );
        assert!(
            account_state.risk.lock().unwrap().is_locked(),
            "a terminating breach locks the account"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_lock_breach_still_observes_the_closing_equity() {
        let run = crate::run::test_run();
        let account_state = policed_account_with_action(
            &run,
            500,
            mogwai_protocol::risk::BreachAction::LockUntilReset,
        )
        .await;
        let mut engine = account_state.engine.lock().await;
        let mut events = Vec::new();
        let symbol = mogwai_protocol::Symbol::from("MNQ");
        engine.mark(
            &[(
                mogwai_protocol::Symbol::clone(&symbol),
                Decimal::from(21_200),
            )],
            10,
        );
        let span = crate::extremes::PriceSpan {
            high_px: Decimal::from(21_200),
            high_ns: 9,
            low_px: Decimal::from(20_600),
            low_ns: 5,
        };
        let (_, _, terminated) = enforce_policy(
            &account_state,
            &mut engine,
            &mut events,
            &symbol,
            Some(span),
            10,
            0,
            0,
        );
        assert!(!terminated, "a lock breach does not terminate the account");
        let state = account_state
            .risk
            .lock()
            .unwrap()
            .preview_state(engine.valuation_in("USD").expect("valuable"));
        assert_eq!(
            state.peak_equity,
            Decimal::from(10_400),
            "the close ratchets the peak even after the earlier reading locks"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_unvaluable_extreme_refuses_the_whole_policy_span() {
        let run = crate::run::test_run();
        let account_state = policed_account(&run, 500).await;
        let mut engine = account_state.engine.lock().await;
        let mut events = Vec::new();
        let symbol = mogwai_protocol::Symbol::from("MNQ");
        engine.mark(
            &[(
                mogwai_protocol::Symbol::clone(&symbol),
                Decimal::from(21_000),
            )],
            10,
        );
        let before = account_state
            .risk
            .lock()
            .unwrap()
            .preview_state(engine.valuation_in("USD").expect("valuable"));
        let span = crate::extremes::PriceSpan {
            high_px: Decimal::MAX,
            high_ns: 9,
            low_px: Decimal::from(21_100),
            low_ns: 5,
        };
        let (_, _, terminated) = enforce_policy(
            &account_state,
            &mut engine,
            &mut events,
            &symbol,
            Some(span),
            10,
            0,
            0,
        );
        assert!(!terminated);
        let after = account_state
            .risk
            .lock()
            .unwrap()
            .preview_state(engine.valuation_in("USD").expect("valuable"));
        assert_eq!(
            after.peak_equity, before.peak_equity,
            "no reading from a partly unvaluable span may enter the ledger"
        );
    }

    /// A trailing stop follows the span's high rather than its closing mark,
    /// which is the same tick-resolution fix on the order side.
    #[test]
    fn a_trailing_stop_ratchets_to_the_span_high_not_the_close() {
        let mut engine = engine_with_position();
        let trail = SubmitOrder {
            client_order_id: "TRAIL".into(),
            symbol: "MNQ".into(),
            position_id: None,
            side: Side::Sell,
            order_type: OrderType::TrailingStopMarket,
            quantity: Decimal::ONE,
            price: None,
            trigger_price: Some(Decimal::from(20_900)),
            trail_offset: Some(Decimal::from(100)),
            limit_offset: None,
            activation_price: None,
            reduce_only: true,
            post_only: false,
            time_in_force: TimeInForce::Gtc,
            expire_time: None,
            link: None,
        };
        engine.process(Command::SubmitOrder(trail), 2);
        let symbol = mogwai_protocol::Symbol::from("MNQ");
        // Spiked to 21,100 and closed back at 21,000.
        engine.mark_over(
            &[(
                mogwai_protocol::Symbol::clone(&symbol),
                Decimal::from(21_000),
            )],
            &[(symbol, Decimal::from(21_100), Decimal::from(21_000))],
            10,
        );
        let trigger = engine
            .open_orders()
            .iter()
            .find(|order| order.submit.client_order_id == "TRAIL")
            .and_then(|order| order.submit.trigger_price)
            .expect("the trail still rests");
        assert_eq!(
            trigger,
            Decimal::from(21_000),
            "the trail followed the spike's high less its offset, not the close",
        );
    }

    #[test]
    fn a_futures_run_marks_with_no_resting_orders() {
        let mut engine = engine_with_position();
        let (events, emitted, _) = apply_engine_pass(
            &mut engine,
            &[],
            Vec::new(),
            &[("MNQ".into(), Decimal::from(21_001))],
            2,
        );
        assert_eq!(emitted, 0);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, VenueMessage::AccountState(_)))
        );
    }

    #[test]
    fn a_pass_emits_exactly_one_account_state_after_marking() {
        let mut engine = engine_with_position();
        let (events, _, _) = apply_engine_pass(
            &mut engine,
            &[],
            Vec::new(),
            &[("MNQ".into(), Decimal::from(21_001))],
            2,
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, VenueMessage::AccountState(_)))
                .count(),
            1
        );
    }

    /// The daily enumerator's semantics, pinned the same way as the interval
    /// one in `tape.rs`: explicit expected instants over a table of spans.
    #[test]
    fn daily_instants_enumerate_the_half_open_span() {
        const DAY_NS: u64 = 86_400_000_000_000;
        let offset = 1_320 * 60_000_000_000_u64;
        let cases: [(u64, u64, u32, Vec<u64>); 6] = [
            (offset - 1, offset + 1, 1_320, vec![offset]),
            (offset, offset + DAY_NS, 1_320, vec![offset + DAY_NS]),
            (0, offset - 1, 1_320, vec![]),
            (
                offset - 1,
                offset + DAY_NS,
                1_320,
                vec![offset, offset + DAY_NS],
            ),
            // A reversed span and a minute outside the day both yield nothing.
            (offset + 1, offset, 1_320, vec![]),
            (0, 10 * DAY_NS, 1_441, vec![]),
        ];
        for (from, to, minute, expected) in cases {
            let actual: Vec<_> = daily_instants(from, to, minute).collect();
            assert_eq!(actual, expected, "instants over ({from}, {to}] at {minute}");
        }
    }

    #[test]
    fn a_pass_snapshot_is_taken_after_its_funding_payment() {
        const FUNDING: u64 = 8 * 3_600 * 1_000_000_000;
        let mut engine = engine_with_perpetual_position();
        let (events, _, _) = apply_engine_pass_on_clock(
            &mut engine,
            &[],
            Vec::new(),
            &[("BTCUSDT.P".into(), Decimal::from(60_000), None)],
            &[],
            &[mogwai_engine::FundingObservation {
                symbol: "BTCUSDT.P".into(),
                instant_ns: FUNDING,
                mark: Decimal::from(60_000),
                index_mark: None,
            }],
            FUNDING,
            Some(FUNDING),
            "BTCUSDT.P",
            &[],
            mogwai_protocol::SimClock::identity(),
        );
        let delivered = events.iter().find_map(|event| match event {
            VenueMessage::AccountState(state) => Some(state),
            _ => None,
        });
        assert_eq!(
            serde_json::to_value(delivered.expect("the pass emitted its account state")).unwrap(),
            serde_json::to_value(engine.account_snapshot(FUNDING)).unwrap(),
            "the delivered state must include the funding payment"
        );
    }

    #[test]
    fn an_unpaced_pass_uses_its_clock_bounded_span() {
        let extremes = crate::extremes::PriceExtremes::default();
        let mut writer = crate::extremes::SpanWriter::default();
        extremes.record(&mut writer, Decimal::from(999), 999);
        let bounded = crate::extremes::PriceSpan::of(Decimal::from(100), 5);
        let (_, span) = commit_pass(
            Some(((Vec::new(), Vec::new(), Vec::new()), Some(bounded))),
            &extremes,
            true,
        )
        .expect("the market reads succeeded");
        assert_eq!(span, Some(bounded));
        assert!(
            extremes.take().is_some(),
            "the future publisher span was not consumed as this pass's prices"
        );
    }

    #[test]
    fn two_settlements_crossed_by_one_pass_book_at_their_own_prices() {
        let mut engine = engine_with_position();
        let (events, _, _) = apply_engine_pass(
            &mut engine,
            &[],
            vec![
                ("MNQ".into(), 2, Decimal::from(21_001)),
                ("MNQ".into(), 3, Decimal::from(21_003)),
            ],
            &[("MNQ".into(), Decimal::from(21_003))],
            3,
        );
        let state = events
            .iter()
            .rev()
            .find_map(|event| match event {
                VenueMessage::AccountState(state) => Some(state),
                _ => None,
            })
            .unwrap();
        assert_eq!(state.balances[0].total, Decimal::from(10_006));
        assert_eq!(state.positions[0].avg_px, Decimal::from(21_003));
    }

    #[test]
    fn a_resting_order_survives_a_closure_and_fills_after_the_reopen() {
        let mut engine = engine_with_position();
        let order = SubmitOrder {
            client_order_id: "REST".into(),
            symbol: "MNQ".into(),
            position_id: None,
            side: Side::Sell,
            order_type: OrderType::Limit,
            quantity: Decimal::ONE,
            price: Some(Decimal::from(21_100)),
            trigger_price: None,
            trail_offset: None,
            limit_offset: None,
            activation_price: None,
            reduce_only: true,
            post_only: false,
            time_in_force: TimeInForce::Gtc,
            expire_time: None,
            link: None,
        };
        engine.process(Command::SubmitOrder(order), 2);
        let scan = engine
            .pending_scans()
            .into_iter()
            .find(|scan| scan.client_order_id == "REST")
            .unwrap();
        let closed = ScanResult {
            client_order_id: scan.client_order_id.clone(),
            from_ns: scan.from_ns,
            revision: scan.revision,
            hit: None,
            scanned_to_ns: 3,
        };
        let (closed_events, _) = engine.apply_scans(&[closed], 3);
        assert!(
            !closed_events
                .iter()
                .any(|event| matches!(event, VenueMessage::OrderFilled(_)))
        );
        // Survives, which is the half the fill assertion below cannot see: a
        // closure that cancelled the order would also produce no fill here.
        assert!(
            engine
                .open_orders()
                .iter()
                .any(|order| order.submit.client_order_id == "REST"),
            "a resting order must persist across a closure, not be cancelled by it"
        );
        let scan = engine
            .pending_scans()
            .into_iter()
            .find(|scan| scan.client_order_id == "REST")
            .unwrap();
        let reopened = ScanResult {
            client_order_id: scan.client_order_id,
            from_ns: scan.from_ns,
            revision: scan.revision,
            hit: Some(Hit::flat(4, Decimal::from(21_100))),
            scanned_to_ns: 4,
        };
        let (events, _) = engine.apply_scans(&[reopened], 4);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, VenueMessage::OrderFilled(_)))
        );
    }

    #[test]
    fn the_mark_freezes_across_a_closure() {
        let mut engine = engine_with_position();
        apply_engine_pass(
            &mut engine,
            &[],
            Vec::new(),
            &[("MNQ".into(), Decimal::from(21_001))],
            2,
        );
        let before = engine.account_snapshot(2).positions[0].clone();
        assert_eq!(before.mark_px, Decimal::from(21_001));

        // A closure is an empty mark set: there is no tape inside it, so the
        // sweeper reads no price and hands the engine nothing. Re-passing the
        // same price instead would assert nothing at all - it holds whether or
        // not the mark is frozen.
        for ts in 3..6 {
            let (events, _, _) = apply_engine_pass(&mut engine, &[], Vec::new(), &[], ts);
            assert!(events.is_empty(), "a closed pass moves nothing: {events:?}");
        }
        let after = engine.account_snapshot(6).positions[0].clone();
        assert_eq!(after.mark_px, before.mark_px);
        assert_eq!(after.unrealized_pnl, before.unrealized_pnl);

        // And the freeze thaws: the first mark after the reopen moves again.
        apply_engine_pass(
            &mut engine,
            &[],
            Vec::new(),
            &[("MNQ".into(), Decimal::from(21_005))],
            7,
        );
        assert_eq!(
            engine.account_snapshot(7).positions[0].mark_px,
            Decimal::from(21_005)
        );
    }
}
