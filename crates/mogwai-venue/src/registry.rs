// SPDX-FileCopyrightText: 2026 folknor
// SPDX-License-Identifier: AGPL-3.0-only

//! The connection registry: one structure that answers who is reading an
//! account.
//!
//! Four structures used to hold parts of that answer - a run-wide lane table,
//! a per-account attach count, a per-account map of rides, and a freeze stamp
//! that doubled as the authority on whether an account was attended. The
//! consistency rules between them lived in prose, two live defects were closed
//! by adding the fourth rather than by removing the possibility, and nothing
//! detected the next lifecycle path that updated three of them.
//!
//! Here the connection is the record and everything else is derived from it. An
//! account is attended when some connection of it is reading; it rides a boat
//! when some reading connection of it holds that boat. Neither is stored, so
//! neither can disagree with the connection table that produced it.
//!
//! # The continuity lease
//!
//! Deriving attendance from readers alone is wrong during an eviction, and this
//! is the subtlety the whole design turns on. A newcomer is admitted, the
//! incumbent's lane is released, and the newcomer has not reached its own
//! reading boundary yet. There are zero readers in that window and the account
//! is not unattended: a successor has already been committed to it. Freezing
//! there would retire a book and re-base every scan frontier, nondeterministically,
//! because a socket arrived.
//!
//! So a committed admission takes a handoff, and the unattended transition is
//! readers reaching zero with no handoff outstanding. A pending admission is
//! deliberately not a handoff: it is a proposal that can still fail, and a
//! proposal must not thaw an account.
//!
//! # Reserve, place, commit
//!
//! Admission is fallible and slow - it places a boat, which materializes tape -
//! and it must be exclusive, because two upgrades claiming one account must not
//! each pass a check against a ledger the other is replacing. Holding this
//! registry's mutex across that work would make it an ambient lock over tape
//! synthesis.
//!
//! The reservation resolves it. Phase one takes the lock, decides every refusal
//! that can be decided from registry state, and installs an exclusive
//! `PendingAdmission`. Phase two does the fallible work holding no lock. Phase
//! three retakes the lock, revalidates the reservation is still the one it
//! installed, and commits. The commit is the sole linearization point, and the
//! incumbent is untouched until it succeeds - so a slow or failed placement
//! costs a live consumer nothing, where previously a placement failure could
//! arrive after the eviction.
//!
//! Phase three runs in a task of its own, spawned by `ws::admit` and awaited
//! before the upgrade response is built. Both halves are load-bearing and each
//! alone is a defect. The task owns the reservation, the ticket and the
//! connection guard, so an HTTP future dropped when a client goes away cannot
//! cancel a handoff that has already evicted somebody; and awaiting it before
//! the 101 is what keeps the handshake a linearization point, so a client
//! opening its second leg the instant the first completes never sees its own
//! account still reserved and answered `Busy`.
//!
//! # The ledger identity boundary
//!
//! A resetting admission replaces the account's ledger, and every check the
//! caller made - funding, daily-reset calendar, policy - was taken against the
//! outgoing one. `incarnation` names which ledger those checks saw, and it is
//! a boundary rather than decoration only because three things hold together:
//!
//! 1. The caller samples the incarnation *before* it reads the ledger, and
//!    hands that sample to [`ConnectionRegistry::reserve`], which refuses with
//!    [`AdmissionRefusal::LedgerMoved`] if the ledger has moved since. Sampling
//!    it inside `reserve` instead would read the identity after the reads it is
//!    supposed to cover, which is what made the check vacuous.
//! 2. The replacement itself happens while the reservation is outstanding, so
//!    no other admission can reserve across it - `pending` exclusivity is the
//!    exclusion the reviewer's "admissions must remain excluded until reopen
//!    finishes" asks for.
//! 3. The incarnation advances at the commit, inside that same exclusive
//!    window. A proposal that rolls back leaves the identity alone, because a
//!    proposal replaced no ledger.
//!
//! So any observation of this ledger lies wholly before the exclusive window or
//! wholly after it. One taken before carries the old incarnation and is refused
//! at `reserve`; one taken after sees the ledger it will get.
//!
//! TTL collection is the other writer the boundary has to hold against.
//! [`ConnectionRegistry::collect`] removes an entry only after re-deriving,
//! under this lock, that the account is unattended and no admission is pending -
//! the caller's own staleness check is a statement about the past by the time it
//! acts. And incarnations are minted from one registry-wide counter rather than
//! restarting at 1 per entry, so an entry recreated after a collection can never
//! wear an identity some in-flight admission sampled off its predecessor: a
//! sample taken before the collection is refused at `reserve` no matter how the
//! entry was reborn in between.
//!
//! The one hard rule, which is what keeps the lock graph flat: **no guard from
//! this module survives an await, a placement, an engine acquisition, a lane
//! send, or a ticket drop.** So the registry mutex is never held while an
//! engine is acquired. The other direction is permitted and used: the sweep
//! asks `ConnectionRegistry::awake_seats` while holding a ledger's engine
//! guard, because the freeze contract binds at the instant of mutation and
//! only a snapshot taken under that guard is ordered against it. A sync guard
//! cannot be held across the await an engine acquisition is, so the two
//! orders cannot meet and the graph stays acyclic. Displaced lanes are handed back out of the
//! commit and closed by the caller after the lock is released, so a destructor
//! cannot reach back in.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::admission::ExecLanes;
use crate::boatyard::BoatKey;
use crate::source::RiverKey;

/// The water an admission intends to read, and the cadence it intends to read
/// it at.
///
/// Known before the boat exists, which is what lets the cadence rule be decided
/// in phase one: the river is resolved from the request and the speed is
/// quantized from it, so neither waits on a placement.
///
/// One ledger, one cadence, on every river it rides. Two sockets of one
/// account may ride two rivers - the default account's two-symbol case rests
/// on that - but at one speed, because a ledger's balances, settled cash,
/// daily resets and peak-equity ratchet are all functions of simulated time
/// and one book judged on two rates has no one now. Account-wide by the
/// owner's ruling of 2026-12-01, which superseded the per-river ruling of
/// 2026-08-23.
///
/// The seat carries the placement start for the same reason it carries the
/// speed, and the two are one rule rather than two. What a ledger cannot hold
/// two of is a clock, and a clock is its epoch and its rate together: the
/// speed is the rate, and a named window's start is the epoch, because a named
/// placement anchors its boat's sim clock at the window's start instead of the
/// run's origin.
///
/// What this compares is admission parameters, and that is all it can promise.
/// Each boat's clock is anchored on the wall instant it was placed, so two
/// boats at one speed and one epoch placed at different moments still read
/// different simulated nows; equal parameters are necessary for one clock per
/// ledger and not sufficient. The window's end is deliberately not here: it never enters the
/// clock - it is each passenger's own delivery cutoff, exactly as a duration
/// is - so two named rides sharing a start and differing on the end are one
/// clock and coexist. `None` is the run's shared placement, and is one value
/// like any other - a shared and a named ride of one river disagree just as
/// surely as two named ones with different starts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Seat {
    pub(crate) river: RiverKey,
    pub(crate) speed_micros: u64,
    /// `None` for the run's shared placement; `Some(start)` for a named tape
    /// window's placement epoch.
    pub(crate) start_ns: Option<u64>,
}

impl Seat {
    pub(crate) fn speed(&self) -> f64 {
        self.speed_micros as f64 / 1_000_000.0
    }
}

/// How far a connection has got through admission.
///
/// `Committed` and `Reading` are distinct because attendance is a question
/// about delivery, not about admission: a committed connection has passed every
/// check and displaced whoever it replaced, but nothing reaches a consumer
/// through it until its handler binds lanes and begins reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Admitted and holding a continuity handoff, not yet delivering.
    Committed,
    /// Delivering. This is what makes an account attended.
    Reading,
}

struct ConnectionRecord {
    id: u64,
    callsign: Option<String>,
    /// Which ledger this connection was committed onto: the run-unique
    /// `Account::ledger` of the engine its passenger holds. Fixed for the
    /// connection's life, because a passenger keeps the `Arc<Account>` it was
    /// admitted with and never re-reads the account map. Swept delivery
    /// selects lanes by this rather than by account name, so a sweep still
    /// holding a ledger that a reset or a TTL collection has since replaced
    /// reaches only connections of that same ledger and never its successor.
    ledger: u64,
    phase: Phase,
    /// The boat this connection reads, and the only record of the ride. A ride
    /// is a property of the connection rather than a counted per-account map:
    /// two sockets of one ledger sharing a boat are two records naming it, so
    /// the first to close cannot take the ride away from the second, and there
    /// is no separate release to forget.
    ride: Option<BoatKey>,
    lanes: Option<ExecLanes>,
}

/// What the sweep may act on for one ledger, from one registry snapshot: the
/// boats it rides and the freeze generation it is awake in.
///
/// The generation is the Freeze rule made checkable across an await. A sweep
/// gathers a ledger's scans under its engine guard, walks the tape with the
/// guard released, and applies under the guard again. If the ledger froze and
/// returned in between - another ledger keeping the hull placed, so key, hull
/// and order revisions all still match - the gathered evidence was earned
/// before the freeze and must not be booked after the return. Every return
/// starts a new generation, so apply refuses a batch gathered in an older one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AwakeSeats {
    pub(crate) generation: u64,
    pub(crate) keys: Vec<BoatKey>,
}

/// An admission in flight, holding exclusive authority over one account while
/// the fallible work happens outside the lock.
///
/// The id alone, because what the admission intends - its ledger incarnation and
/// the seat it means to take - is carried by the `Reservation` the caller holds
/// and is checked back against this entry at commit. Storing a second copy here
/// would be two records of one intention that could disagree.
struct PendingAdmission {
    id: u64,
}

struct AccountEntry {
    /// Which ledger this is. Advanced by the commit of a resetting admission,
    /// which is the instant a reset becomes visible to anybody else, so a
    /// reservation taken against the outgoing ledger cannot commit onto the
    /// incoming one. See the ledger identity boundary in the module docs.
    incarnation: u64,
    connections: Vec<ConnectionRecord>,
    pending: Option<PendingAdmission>,
    /// Committed admissions that have not begun reading. See the continuity
    /// lease in the module docs.
    handoffs: usize,
    /// When this account last became unattended. Payload of a derived
    /// transition rather than an independent source of truth: whether the
    /// account is frozen is answered by the connection table, and this records
    /// the instant of a transition that cannot be reconstructed afterwards.
    ///
    /// Wall rather than simulated, because a frozen account has no simulated
    /// clock: the boat that carried one wound down with its last passenger.
    /// This is what the TTL is measured against.
    frozen_since: Option<Instant>,
    /// Whether the run has ever minted a ledger under this id.
    ///
    /// An admission's identity sample creates the entry before anything is
    /// minted, because the sample has to name the identity `reserve` will
    /// find. An upgrade refused after that sample mints nothing, and the TTL
    /// reaper walks the run's accounts, so an entry that never reached a mint
    /// is collected by `ConnectionRegistry::collect_unminted` instead - or it
    /// would live for the run.
    minted: bool,
    /// How many returns from a freeze this account has begun. See
    /// [`AwakeSeats`].
    generation: u64,
    /// A return from a freeze has been committed and its resume - retiring
    /// what the book holds off the returning river and re-basing the scan
    /// frontiers - has not run yet. Until it has, the book is still the frozen
    /// one, so the sweep does not act on it: a pass that took the engine guard
    /// between the commit and the resume would fill, cancel and judge a book
    /// the Freeze contract says is not yet back. Held by the account rather
    /// than by the returning connection, because the obligation belongs to the
    /// return: a returner evicted before its resume leaves it to whoever
    /// displaced it, whose commit then reads as a return too.
    return_pending: bool,
}

impl AccountEntry {
    fn new(incarnation: u64, minted: bool) -> Self {
        Self {
            generation: 0,
            return_pending: false,
            incarnation,
            connections: Vec::new(),
            pending: None,
            handoffs: 0,
            // Created frozen. An account exists from the instant its id is
            // first seen, which is before any socket reads it.
            frozen_since: Some(Instant::now()),
            minted,
        }
    }

    /// Whether some connection committed onto `ledger` is still here.
    ///
    /// The ledger-scoped form of attendance. Every record is either
    /// `Committed`, holding a handoff, or `Reading`, so a record on the ledger
    /// is exactly what attends it; `attended()` is asked too so this never
    /// claims more than the entry-wide answer does.
    fn attends(&self, ledger: u64) -> bool {
        self.attended() && self.connections.iter().any(|conn| conn.ledger == ledger)
    }

    /// Unattended, unreserved, and frozen for at least `ttl`: what the TTL may
    /// collect, decided in one place for both collection paths.
    fn expired(&self, ttl: Duration) -> bool {
        self.pending.is_none()
            && !self.attended()
            && self
                .frozen_since
                .is_some_and(|since| since.elapsed() >= ttl)
    }

    fn readers(&self) -> usize {
        self.connections
            .iter()
            .filter(|conn| conn.phase == Phase::Reading)
            .count()
    }

    /// The unattended test, and the one place it is decided.
    fn attended(&self) -> bool {
        self.readers() > 0 || self.handoffs > 0
    }

    /// Re-derive the freeze stamp after any transition that could have changed
    /// attendance. Idempotent, so every path that might be the last may call it.
    ///
    /// A frozen account holds no rides, because its connections are gone, so it
    /// is free to come back at whatever cadence its consumer now wants. That
    /// falls out of deriving the rule from connections rather than storing it.
    fn settle_attendance(&mut self) {
        if self.attended() {
            self.frozen_since = None;
        } else if self.frozen_since.is_none() {
            self.frozen_since = Some(Instant::now());
        }
    }
}

/// What a refused admission is refused for.
#[derive(Debug)]
pub(crate) enum AdmissionRefusal {
    /// This account's ledger was replaced after the caller took its funding and
    /// policy checks against it. Retryable: the next attempt reads the ledger
    /// that actually exists.
    LedgerMoved,
    /// This account already rides some river at a different cadence. Carries the
    /// seat it is sitting in, so the refusal can name the cadence that is
    /// actually there rather than the one that was asked for.
    CadenceConflict(Seat),
    /// This account already rides some river from a different placement origin.
    /// The epoch half of the same one-clock-per-ledger rule; carries the sitting
    /// seat for the same reason.
    PlacementConflict(Seat),
    /// Another upgrade holds this account. One admission at a time per account
    /// is what makes the commit a linearization point; a consumer that loses
    /// may retry.
    Busy,
}

/// Exclusive authority over one account's admission, held across the fallible
/// work that happens outside the registry lock.
///
/// Dropping it without committing rolls the reservation back, which is why the
/// upgrade path may bail at any point between reserve and commit - including by
/// having its future cancelled - without stranding the account. The rollback is
/// synchronous and touches only this registry: anything slow the caller was
/// holding, a boat ticket in particular, is dropped by the caller after this
/// guard has released the lock.
pub(crate) struct Reservation {
    registry: std::sync::Arc<ConnectionRegistry>,
    account_id: String,
    id: u64,
    incarnation: u64,
    resetting: bool,
    /// The identity this admission presents. Decided at reserve, where it
    /// guards the reset decision, and carried to the commit so the eviction
    /// rule is applied to the same callsign that guard was applied to.
    callsign: Option<String>,
    /// What this admission intends to ride. Kept so a test can read back what
    /// was reserved; the commit takes the ride it actually placed, because the
    /// boat is the authority on that once it exists.
    #[cfg_attr(not(test), expect(dead_code, reason = "read back only by tests"))]
    seat: Seat,
    committed: bool,
}

impl Reservation {
    #[cfg(test)]
    pub(crate) fn seat(&self) -> &Seat {
        &self.seat
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.account_id
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("account_id", &self.account_id)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.registry.rollback(&self.account_id, self.id);
    }
}

/// What a commit displaced, handed back so the caller can close it after the
/// registry lock is released.
pub(crate) struct Committed {
    /// Lanes belonging to connections this admission evicted. Closing a lane
    /// sends on a channel and can block, so it never happens under the lock.
    pub(crate) displaced: Vec<BoundLane>,
    /// This connection's identity, minted here rather than by the lanes it will
    /// later bind. The registry has to name the connection at commit, which is
    /// before any socket machinery exists, and the same id must reach
    /// `ExecLanes` so an order accepted on those lanes is attributable to the
    /// connection that submitted it.
    pub(crate) connection_id: u64,
    /// Whether this admission found the account unattended, and is therefore a
    /// return from a freeze rather than an additional socket on a live ledger.
    ///
    /// Answered here because this is the only instant that can answer it. The
    /// commit itself makes the account attended, so anything downstream that
    /// asks "was it frozen" gets `false` no matter how long the ledger had been
    /// sitting. What rides on it is whether the returning passenger retires the
    /// book its account holds off the river it is joining, which is a
    /// consumer-visible cancellation and must not fire on an ordinary second
    /// socket of a live account.
    pub(crate) resumed_from_freeze: bool,
}

/// One connection's outbound lanes, tagged with who holds them.
#[derive(Clone)]
pub(crate) struct BoundLane {
    pub(crate) id: u64,
    pub(crate) account_id: String,
    /// The ledger the connection was committed onto; see
    /// `ConnectionRecord::ledger`.
    pub(crate) ledger: u64,
    pub(crate) lanes: ExecLanes,
}

pub(crate) struct ConnectionRegistry {
    entries: Mutex<HashMap<String, AccountEntry>>,
    next_reservation: AtomicU64,
    next_connection: AtomicU64,
    /// The mint for ledger incarnations, registry-wide rather than per entry.
    /// One account's identities are drawn from a strictly increasing sequence
    /// across its whole life, collections and recreations included, which is
    /// what keeps a recreated entry from wearing an identity an in-flight
    /// admission sampled off its predecessor. See the module docs.
    next_incarnation: AtomicU64,
}

impl ConnectionRegistry {
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            next_reservation: AtomicU64::new(1),
            next_connection: AtomicU64::new(1),
            next_incarnation: AtomicU64::new(1),
        })
    }

    fn fresh_incarnation(&self) -> u64 {
        self.next_incarnation.fetch_add(1, Ordering::Relaxed)
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, HashMap<String, AccountEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Phase one. Decide every refusal answerable from registry state, then take
    /// exclusive authority over this account's admission.
    ///
    /// The cadence rule is decided here, against the rides this account's
    /// connections already hold, and the reservation then holds the account
    /// exclusively until it commits or rolls back. That is what closes the race
    /// the old ordering could not: the check and the claim used to be separate
    /// steps with an eviction between them, so an upgrade could pass the check,
    /// evict an incumbent, and then lose the account to a concurrent upgrade and
    /// have to refuse - after the incumbent was already closed.
    ///
    /// `resetting` says the caller is about to discard this ledger. A reset
    /// account keeps no book and no clock, so nothing it was riding constrains
    /// what the newcomer may ride; asking the outgoing ledger would refuse
    /// exactly the reconnect-at-a-new-cadence the reset knob exists to serve.
    ///
    /// `observed_incarnation` is the identity the caller read this account's
    /// ledger under, sampled with [`ConnectionRegistry::incarnation`] before any
    /// of those reads. It is refused rather than merely recorded, and that is
    /// what makes the identity boundary in the module docs real: a check taken
    /// against a ledger some other admission has since replaced can no longer
    /// be carried into a commit.
    ///
    /// The reset decision itself is revalidated here too, because the
    /// incarnation alone cannot see it go stale. `resetting` was decided
    /// before this lock from "no connection presents this callsign", and a
    /// non-resetting admission that commits a connection presenting it in
    /// the meantime leaves the incarnation unchanged. Admitting the reset
    /// then would discard the ledger that connection is trading while the
    /// commit spared it for sharing the callsign: two live sockets of one
    /// account on two books. So a resetting reservation finding a
    /// connection that presents its callsign is refused `LedgerMoved`, and
    /// the retry decides afresh against the ledger it will actually get.
    /// The reservation then holds the account exclusively until commit, so
    /// no such connection can arrive after this check. An absent callsign
    /// matches nothing, exactly as `Run::has_matching_identity_on` reads it.
    pub(crate) fn reserve(
        self: &std::sync::Arc<Self>,
        account_id: &str,
        callsign: Option<&str>,
        seat: Seat,
        resetting: bool,
        observed_incarnation: u64,
    ) -> Result<Reservation, AdmissionRefusal> {
        let mut entries = self.locked();
        // A missing entry means the one the caller sampled was collected in
        // between, so its checks were taken against an identity that no longer
        // exists. Refused without inserting: recreating the entry here would
        // leave a fresh one behind on the very refusal that says it is stale.
        let Some(entry) = entries.get_mut(account_id) else {
            return Err(AdmissionRefusal::LedgerMoved);
        };
        if entry.pending.is_some() {
            return Err(AdmissionRefusal::Busy);
        }
        if entry.incarnation != observed_incarnation {
            return Err(AdmissionRefusal::LedgerMoved);
        }
        if resetting
            && let Some(callsign) = callsign
            && entry
                .connections
                .iter()
                .any(|conn| conn.callsign.as_deref() == Some(callsign))
        {
            return Err(AdmissionRefusal::LedgerMoved);
        }
        // One ledger, one cadence and one placement epoch, on every river it
        // rides, decided over the seats its connections hold right now. The
        // rate is compared first only so a plain second-cadence dial keeps
        // naming itself the way the adapter already recognizes; a ride that
        // agrees on the rate and disagrees on the epoch is refused by the
        // sibling arm rather than admitted.
        if !resetting
            && let Some(sitting) = entry.connections.iter().find_map(|conn| {
                conn.ride.as_ref().filter(|ride| {
                    ride.speed_micros() != seat.speed_micros
                        || ride.placement_start_ns() != seat.start_ns
                })
            })
        {
            let held = Seat {
                river: sitting.river().clone(),
                speed_micros: sitting.speed_micros(),
                start_ns: sitting.placement_start_ns(),
            };
            return Err(if held.speed_micros == seat.speed_micros {
                AdmissionRefusal::PlacementConflict(held)
            } else {
                AdmissionRefusal::CadenceConflict(held)
            });
        }
        let id = self.next_reservation.fetch_add(1, Ordering::Relaxed);
        let incarnation = entry.incarnation;
        entry.pending = Some(PendingAdmission { id });
        Ok(Reservation {
            registry: std::sync::Arc::clone(self),
            account_id: account_id.to_owned(),
            id,
            incarnation,
            resetting,
            callsign: callsign.map(str::to_owned),
            seat,
            committed: false,
        })
    }

    /// Phase three. Install the connection, take its continuity handoff, and
    /// select whoever it displaces.
    ///
    /// The displaced set is returned rather than closed here: closing a lane
    /// sends on a channel, and doing that under this lock would make every
    /// consumer's teardown cost a registry acquisition.
    ///
    /// Sockets sharing a callsign coexist; a different or absent callsign
    /// displaces the incumbent, which is the whole of the eviction rule and is
    /// stated over the callsign because the callsign is the only identity the
    /// venue has.
    ///
    /// `evicts` is false for a connection that named no account. Naming an id is
    /// a statement about identity - this ledger is mine, hand it over - and
    /// eviction is the answer to it; naming none means the consumer has no
    /// opinion, and the default account exists for exactly that case. Evicting
    /// there would break the shape it serves, since one consumer opening two
    /// sockets on two symbols names no account on either and would evict itself.
    ///
    /// `None` means the exclusivity the reservation promises did not hold, and
    /// it is the enforcement of an invariant rather than a refusal any request
    /// can provoke: both arms that answer it are unreachable while a live
    /// reservation exists. They answer `None` rather than an empty `Committed`
    /// because a caller cannot distinguish "installed, displacing nobody" from
    /// "installed nothing at all", and acting on the second as though it were
    /// the first is what binds lanes the registry will never deliver to. An
    /// unreachable arm that returns a success is a claim nothing checks; one
    /// that returns `None` is a claim the caller has to answer.
    ///
    /// `ledger` is the `Account::ledger` of the account the caller claimed
    /// inside this reservation, recorded on the connection so swept delivery
    /// can select its lanes by ledger rather than by name.
    pub(crate) fn commit(
        &self,
        reservation: &mut Reservation,
        ledger: u64,
        ride: Option<BoatKey>,
        evicts: bool,
    ) -> Option<Committed> {
        let callsign = reservation.callsign.clone();
        let callsign = callsign.as_deref();
        let connection_id = self.next_connection.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.locked();
        let Some(entry) = entries.get_mut(&reservation.account_id) else {
            // The account cannot vanish while a reservation is outstanding, so
            // this is unreachable. It answers `None` rather than a `Committed`
            // that installed nothing, because the caller cannot tell those
            // apart: it would build an `Attach` for a connection the registry
            // never had, bind lanes nothing delivers to, and ride a boat no
            // sweeper can find. `committed` is still set, because the pending
            // this reservation held is not here to roll back.
            tracing::error!(
                account = %reservation.account_id,
                "admission commit found no account entry, which a live reservation forbids",
            );
            reservation.committed = true;
            return None;
        };
        // Revalidate under the lock. The reservation is exclusive, so nothing
        // should have moved, and this is cheap enough to assert rather than
        // assume: a commit onto a ledger incarnation other than the one every
        // check upstream was taken against would install a connection whose
        // funding and timeline were decided for a ledger that no longer exists.
        let stale = entry.pending.as_ref().map(|pending| pending.id) != Some(reservation.id)
            || entry.incarnation != reservation.incarnation;
        if stale {
            // Same shape and the same answer: the pending slot belongs to
            // somebody else now, so this reservation must neither install a
            // connection nor roll back a reservation it does not own.
            tracing::error!(
                account = %reservation.account_id,
                "admission commit found its reservation displaced, which exclusivity forbids",
            );
            reservation.committed = true;
            return None;
        }
        // Sampled before this admission is installed, because installing it is
        // what makes the account attended.
        // A return whose resume never ran is still owed, and this admission
        // inherits it: see `AccountEntry::return_pending`.
        let resumed_from_freeze = !entry.attended() || entry.return_pending;
        if resumed_from_freeze {
            entry.generation += 1;
            entry.return_pending = true;
        }
        entry.pending = None;
        reservation.committed = true;
        // A reset changes ledger identity only at the admission's linearization
        // point. A reservation is a proposal and may still fail placement or be
        // cancelled, so advancing the identity in `reserve` made rollback
        // mutate state and made this revalidation agree with its own mutation.
        //
        // This is inside the exclusive window, and so is the ledger replacement
        // the caller performs before it reaches here. That pairing is the whole
        // of the identity boundary: see the module docs. Move the replacement
        // back after this commit and the boundary is gone, because an admission
        // could then read the outgoing ledger and still reserve the new
        // identity.
        if reservation.resetting {
            entry.incarnation = self.fresh_incarnation();
        }
        // Who is displaced, and separately which of them have lanes to close.
        // The two are not the same set: a committed incumbent that has not
        // reached its reading boundary holds no lanes and must still be
        // displaced, so deriving the displaced set from the lanes it yielded
        // would leave it registered and holding a handoff forever.
        let evicted = |conn: &ConnectionRecord| {
            evicts
                && match (conn.callsign.as_deref(), callsign) {
                    // Sockets sharing a callsign coexist, which is what lets one
                    // nautilus host hold a data leg and an execution leg under
                    // one account without evicting itself.
                    (Some(held), Some(claiming)) => held != claiming,
                    // Silence is never a claim to be the incumbent, so an absent
                    // callsign on either side evicts. Reading it as "same
                    // identity" would let a stranger quietly share a ledger.
                    _ => true,
                }
        };
        let displaced: Vec<BoundLane> = entry
            .connections
            .iter_mut()
            .filter(|conn| evicted(conn))
            .filter_map(|conn| {
                conn.lanes.take().map(|lanes| BoundLane {
                    id: conn.id,
                    account_id: reservation.account_id.clone(),
                    ledger: conn.ledger,
                    lanes,
                })
            })
            .collect();
        // A displaced connection that was still Committed gives up the handoff
        // it was holding, or the account would be attended by a record nothing
        // will ever release.
        let surrendered = entry
            .connections
            .iter()
            .filter(|conn| evicted(conn) && conn.phase == Phase::Committed)
            .count();
        entry.handoffs = entry.handoffs.saturating_sub(surrendered);
        entry.connections.retain(|conn| !evicted(conn));
        entry.connections.push(ConnectionRecord {
            id: connection_id,
            callsign: callsign.map(str::to_owned),
            ledger,
            phase: Phase::Committed,
            ride,
            lanes: None,
        });
        entry.handoffs += 1;
        entry.settle_attendance();
        Some(Committed {
            displaced,
            connection_id,
            resumed_from_freeze,
        })
    }

    /// The connection reaches its reading boundary: bind its lanes, and retire
    /// the handoff it has been holding since commit.
    ///
    /// Retiring the handoff here rather than at commit is what makes the lease
    /// cover exactly the window it must: from the instant the incumbent may be
    /// closed until the instant the successor is actually delivering.
    ///
    /// Answers whether this call installed these lanes. `false` means the
    /// connection has no record to read through: a later admission under a
    /// different callsign displaced it between its commit and this call, and a
    /// displaced record that had no lanes yet had nothing for the commit to
    /// close. The caller must not resume the ledger or accept a command on
    /// that answer - it would trade a book nothing delivers swept output to.
    /// A record already `Reading` also answers `false`: one handler binds once
    /// per connection id, so that arm is an invariant failure, and a success
    /// would claim lanes the registry never installed.
    #[must_use]
    pub(crate) fn begin_reading(
        &self,
        account_id: &str,
        connection_id: u64,
        lanes: ExecLanes,
    ) -> bool {
        let mut entries = self.locked();
        let Some(entry) = entries.get_mut(account_id) else {
            return false;
        };
        let Some(conn) = entry
            .connections
            .iter_mut()
            .find(|conn| conn.id == connection_id)
        else {
            return false;
        };
        if conn.phase != Phase::Committed {
            tracing::error!(
                account = %account_id,
                connection_id,
                "a connection began reading twice, which one bind per handler forbids",
            );
            return false;
        }
        conn.phase = Phase::Reading;
        conn.lanes = Some(lanes);
        entry.handoffs = entry.handoffs.saturating_sub(1);
        entry.settle_attendance();
        true
    }

    /// The connection is gone. Removes its record, its ride and its lanes in one
    /// transition, and re-derives attendance.
    ///
    /// One removal rather than the several the old shape needed, which is what
    /// retires the tolerance it carried: a ride used to be given up separately
    /// from a lane and from an attach count, at different moments, so each
    /// release had to tolerate finding nothing.
    pub(crate) fn release(&self, account_id: &str, connection_id: u64) {
        let mut entries = self.locked();
        let Some(entry) = entries.get_mut(account_id) else {
            return;
        };
        if let Some(index) = entry
            .connections
            .iter()
            .position(|conn| conn.id == connection_id)
        {
            let conn = entry.connections.remove(index);
            if conn.phase == Phase::Committed {
                // Committed and gone before it ever read: release the handoff it
                // was holding. The incumbent it displaced is already gone, so
                // the account genuinely becomes unattended here.
                entry.handoffs = entry.handoffs.saturating_sub(1);
            }
        }
        entry.settle_attendance();
    }

    /// Every lane a venue-originated batch could be delivered to.
    ///
    /// Cloned out under the lock rather than held across the delivery: delivery
    /// serializes JSON and touches per-connection budgets, and doing that while
    /// holding a registry-wide mutex would let one connection's cost block every
    /// other connection's teardown.
    pub(crate) fn bound_lanes(&self) -> Vec<BoundLane> {
        let entries = self.locked();
        entries
            .iter()
            .flat_map(|(account_id, entry)| {
                entry.connections.iter().filter_map(move |conn| {
                    conn.lanes.clone().map(|lanes| BoundLane {
                        id: conn.id,
                        account_id: account_id.clone(),
                        ledger: conn.ledger,
                        lanes,
                    })
                })
            })
            .collect()
    }

    /// Whether this account holds a ride on `key`, derived from committed and
    /// reading connections rather than stored. A committed ride counts because
    /// the continuity handoff owns it before delivery begins.
    ///
    /// Scoped to one ledger, because the account name outlives the ledger: a
    /// sweep pass still holding a ledger that a reset or a TTL collection has
    /// replaced asks under the same name, and an unscoped answer let it borrow
    /// the successor's rides and sweep the retired book on the successor's
    /// clock. Only connections committed onto `ledger` seat it.
    pub(crate) fn is_seated_on(&self, account_id: &str, ledger: u64, key: &BoatKey) -> bool {
        let entries = self.locked();
        entries.get(account_id).is_some_and(|entry| {
            entry
                .connections
                .iter()
                .any(|conn| conn.ledger == ledger && conn.ride.as_ref() == Some(key))
        })
    }

    /// Whether connection `connection_id` still holds a record committed onto
    /// `ledger`. The authority a connection-owned engine write is ordered at:
    /// asked while the writer holds the ledger's engine guard, so a record
    /// removed by teardown or displaced by another callsign's commit before
    /// that instant refuses the write, exactly as the sweep's `awake_seats`
    /// snapshot under the same guard refuses a pass.
    pub(crate) fn holds_connection(
        &self,
        account_id: &str,
        ledger: u64,
        connection_id: u64,
    ) -> bool {
        let entries = self.locked();
        entries.get(account_id).is_some_and(|entry| {
            entry
                .connections
                .iter()
                .any(|conn| conn.id == connection_id && conn.ledger == ledger)
        })
    }

    /// Register an account that exists but has never been connected to.
    ///
    /// Called from every mint, so the registry knows an account from the instant
    /// its id is first seen rather than from its first admission. Without it a
    /// minted-and-abandoned ledger has no entry, and every derived answer about
    /// it has to guess: `frozen_for` would report nothing unattended and the TTL
    /// would never collect it, which is precisely the immortal-account failure
    /// the freeze stamp exists to prevent.
    ///
    /// Idempotent over a minted entry, which it never disturbs.
    ///
    /// An entry an admission's identity sample created and nothing has minted
    /// into yet is taken over here, and two things change at that instant. Its
    /// freeze clock restarts, because the ledger's lifetime begins at its mint
    /// and a ledger must not inherit the age of a placeholder that was nearly
    /// expired. And, when no admission holds the account reserved, it takes a
    /// fresh incarnation: a ledger has just appeared, so a sample taken against
    /// the placeholder decided its funding and policy checks against an
    /// account that did not exist and must be refused at `reserve`. Under a
    /// live reservation the mint is that admission's own claim, and moving the
    /// identity there would fail its commit.
    pub(crate) fn ensure(&self, account_id: &str) {
        let fresh = self.fresh_incarnation();
        let mut entries = self.locked();
        let entry = entries
            .entry(account_id.to_owned())
            .or_insert_with(|| AccountEntry::new(fresh, true));
        if !entry.minted {
            entry.minted = true;
            if entry.pending.is_none() {
                entry.incarnation = self.fresh_incarnation();
            }
            if !entry.attended() {
                entry.frozen_since = Some(Instant::now());
            }
        }
    }

    /// The registry half of `POST /accounts`: mint this id, or answer `false`
    /// because an admission holds it reserved.
    ///
    /// `ensure` cannot make this distinction, because it serves both mint
    /// sites and an admission's own mint runs under its own reservation. A
    /// consumer's open is never that admission, so it is refused outright
    /// rather than slipped under somebody else's reservation: the admission's
    /// funding, policy and reset checks were taken against the default terms,
    /// and its claim would otherwise reuse a ledger opened on custom terms
    /// none of them saw. A successful open always moves the identity, so a
    /// sample taken before it is refused at `reserve`, and restarts the freeze
    /// clock, so the ledger does not inherit a placeholder's age.
    #[must_use]
    pub(crate) fn open(&self, account_id: &str) -> bool {
        let fresh = self.fresh_incarnation();
        let mut entries = self.locked();
        let entry = entries
            .entry(account_id.to_owned())
            .or_insert_with(|| AccountEntry::new(fresh, true));
        if entry.pending.is_some() {
            return false;
        }
        entry.minted = true;
        entry.incarnation = self.fresh_incarnation();
        if !entry.attended() {
            entry.frozen_since = Some(Instant::now());
        }
        true
    }

    /// Which ledger this account currently holds.
    ///
    /// Sampled by an admission before it reads the ledger, and handed back to
    /// [`ConnectionRegistry::reserve`]. An account with no entry is created
    /// here, so the identity the sample names is the identity `reserve` will
    /// find rather than a guess at the one it would mint - incarnations come
    /// from a registry-wide counter, so the created value is not predictable
    /// without creating it.
    ///
    /// Creating it is also what defends a sample taken before any ledger
    /// exists: if a ledger is then opened and collected before `reserve`, the
    /// entry is gone and `reserve` refuses, where a non-creating sample of
    /// "absent" would have matched the absence again. The entry it creates is
    /// unminted, and an upgrade refused after this call leaves it to
    /// `collect_unminted`.
    pub(crate) fn incarnation(&self, account_id: &str) -> u64 {
        let fresh = self.fresh_incarnation();
        self.locked()
            .entry(account_id.to_owned())
            .or_insert_with(|| AccountEntry::new(fresh, false))
            .incarnation
    }

    /// Whether some connection of this account already presents `callsign`.
    ///
    /// Counts committed connections as well as reading ones, so a second leg
    /// arriving while the first is still between its commit and its first read
    /// is recognized as the same identity rather than treated as a stranger.
    pub(crate) fn has_callsign_on(&self, account_id: &str, callsign: &str) -> bool {
        let entries = self.locked();
        entries.get(account_id).is_some_and(|entry| {
            entry
                .connections
                .iter()
                .any(|conn| conn.callsign.as_deref() == Some(callsign))
        })
    }

    /// The return a committed admission began is complete: its resume has run
    /// under the ledger's engine guard. Cleared only on the ledger and by a
    /// connection still holding its record, so a displaced returner that
    /// reaches here late cannot clear an obligation its successor now owns.
    pub(crate) fn finish_return(&self, account_id: &str, ledger: u64, connection_id: u64) {
        let mut entries = self.locked();
        if let Some(entry) = entries.get_mut(account_id)
            && entry
                .connections
                .iter()
                .any(|conn| conn.id == connection_id && conn.ledger == ledger)
        {
            entry.return_pending = false;
        }
    }

    /// The boats `ledger` rides and the freeze generation it is awake in, or
    /// `None` while it is frozen or its return has not finished - all answered
    /// from one snapshot of the connection table. A key appears once per
    /// record holding it. See [`AwakeSeats`].
    ///
    /// Asking `is_frozen` and then `is_seated_on` takes two snapshots, and a
    /// last connection leaving between them reads as an attended ledger seated
    /// on nothing: the sweep then judged every resting order unreadable and
    /// cancelled the whole book of a ledger that had just frozen. One
    /// acquisition cannot disagree with itself. The sweep asks this while
    /// holding the ledger's engine guard, so the answer is the state its
    /// mutation is ordered at.
    pub(crate) fn awake_seats(&self, account_id: &str, ledger: u64) -> Option<AwakeSeats> {
        let entries = self.locked();
        let entry = entries.get(account_id)?;
        if !entry.attends(ledger) || entry.return_pending {
            return None;
        }
        Some(AwakeSeats {
            generation: entry.generation,
            keys: entry
                .connections
                .iter()
                .filter(|conn| conn.ledger == ledger)
                .filter_map(|conn| conn.ride.clone())
                .collect(),
        })
    }

    /// Whether nothing is reading this ledger of the account.
    ///
    /// Scoped to the ledger for the same reason `is_seated_on` is: a sweep
    /// holding a replaced ledger must find it frozen, not borrow the
    /// attendance of the successor that now wears its name.
    pub(crate) fn is_frozen(&self, account_id: &str, ledger: u64) -> bool {
        let entries = self.locked();
        entries
            .get(account_id)
            .is_none_or(|entry| !entry.attends(ledger))
    }

    /// How long this account has been unattended, or `None` while it is read.
    pub(crate) fn frozen_for(&self, account_id: &str) -> Option<Duration> {
        let entries = self.locked();
        let entry = entries.get(account_id)?;
        if entry.attended() {
            return None;
        }
        entry.frozen_since.map(|since| since.elapsed())
    }

    /// Forget an account the TTL has collected, or refuse because somebody got
    /// there first.
    ///
    /// The caller's expiry check is a statement about the past by the time this
    /// runs - an admission can reserve and even commit between the sweep's read
    /// and its removal - so the removal re-derives both conditions under the
    /// lock and answers whether it happened. An unconditional remove here was
    /// the finding-1 stranding through another door: it deleted the connection
    /// record a racing admission had just committed, and it made `commit`'s
    /// missing-entry arm reachable by deleting an entry whose reservation was
    /// still live.
    ///
    /// The expiry itself is re-derived too, against `ttl`: an account that
    /// reattached and froze again after the caller's read carries a fresh
    /// freeze stamp, and the caller's old expiry is not a statement about it.
    #[must_use]
    pub(crate) fn collect(&self, account_id: &str, ttl: Duration) -> bool {
        let mut entries = self.locked();
        let Some(entry) = entries.get(account_id) else {
            return false;
        };
        if !entry.expired(ttl) {
            return false;
        }
        entries.remove(account_id);
        true
    }

    /// Forget every entry no ledger was ever minted into that has sat
    /// unclaimed for `ttl`.
    ///
    /// These are what an upgrade refused after its identity sample leaves:
    /// the run's accounts never held them, so the account walk of the TTL
    /// reaper cannot reach them. The caller holds the run's accounts lock, so
    /// no mint can interleave, and the predicate and the removal share this
    /// one registry acquisition, so no reservation can either: a reservation
    /// that got here first is pending and spares the entry, and one that
    /// arrives after finds the entry gone and is refused `LedgerMoved`.
    pub(crate) fn collect_unminted(&self, ttl: Duration) -> Vec<String> {
        let mut entries = self.locked();
        let stale: Vec<String> = entries
            .iter()
            .filter(|(_, entry)| !entry.minted && entry.expired(ttl))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &stale {
            entries.remove(id);
        }
        stale
    }

    /// Give up a reservation that never committed.
    fn rollback(&self, account_id: &str, reservation_id: u64) {
        let mut entries = self.locked();
        let Some(entry) = entries.get_mut(account_id) else {
            return;
        };
        if entry.pending.as_ref().map(|pending| pending.id) == Some(reservation_id) {
            entry.pending = None;
        }
        // A failed proposal changes no lifecycle state, so attendance is
        // re-derived rather than assumed: the account was frozen before this
        // reservation and stays frozen, and a live one stays live.
        entry.settle_attendance();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry on which an admission has already sampled account `A`, the
    /// way `/ws` does before it reserves. The first incarnation the registry
    /// mints is 1, which is the identity these tests reserve under.
    fn sampled() -> std::sync::Arc<ConnectionRegistry> {
        let registry = ConnectionRegistry::new();
        assert_eq!(registry.incarnation("A"), 1);
        registry
    }

    fn seat() -> Seat {
        Seat {
            river: RiverKey::synthetic(1),
            speed_micros: 1_000_000,
            start_ns: None,
        }
    }

    fn seat_at(speed_micros: u64) -> Seat {
        Seat {
            river: RiverKey::synthetic(1),
            speed_micros,
            start_ns: None,
        }
    }

    fn seat_starting(start_ns: u64) -> Seat {
        Seat {
            river: RiverKey::synthetic(1),
            speed_micros: 1_000_000,
            start_ns: Some(start_ns),
        }
    }

    #[test]
    fn an_account_with_no_connection_is_frozen() {
        let registry = sampled();
        let reservation = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(reservation);
        assert!(registry.is_frozen("A", 0));
    }

    #[test]
    fn a_committed_admission_holds_the_account_attended_before_it_reads() {
        // The continuity lease. Between commit and the reading boundary there
        // are zero readers, and the account must not read as unattended - a
        // freeze there retires a book because a socket arrived.
        let registry = sampled();
        let mut reservation = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut reservation, 0, None, true));
        assert!(!registry.is_frozen("A", 0));
        assert!(registry.frozen_for("A").is_none());
    }

    #[test]
    fn a_committed_admission_that_never_reads_freezes_on_release() {
        let registry = sampled();
        let mut reservation = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut reservation, 0, None, true));
        registry.release("A", 1);
        assert!(registry.is_frozen("A", 0));
    }

    #[test]
    fn a_rolled_back_reservation_leaves_a_live_account_live() {
        let registry = sampled();
        let mut first = registry
            .reserve("A", Some("one"), seat(), false, 1)
            .unwrap();
        drop(registry.commit(&mut first, 0, None, true));
        // The reservation is dropped without committing, exactly as an upgrade
        // that fails placement or has its future cancelled would leave it.
        let second = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(second);
        assert!(!registry.is_frozen("A", 0));
    }

    #[test]
    fn one_admission_at_a_time_per_account() {
        let registry = sampled();
        let _first = registry.reserve("A", None, seat(), false, 1).unwrap();
        assert!(matches!(
            registry.reserve("A", None, seat(), false, 1),
            Err(AdmissionRefusal::Busy)
        ));
    }

    fn ride(speed: f64) -> BoatKey {
        BoatKey::new(RiverKey::synthetic(1), speed).expect("a legal speed")
    }

    /// Commit `callsign` onto ledger 0 riding `ride(1.0)`, returning the
    /// connection id and whether the commit began a return.
    fn admit(registry: &std::sync::Arc<ConnectionRegistry>, callsign: &str) -> (u64, bool) {
        let incarnation = registry.incarnation("A");
        let mut reservation = registry
            .reserve("A", Some(callsign), seat(), false, incarnation)
            .unwrap();
        let committed = registry
            .commit(&mut reservation, 0, Some(ride(1.0)), true)
            .expect("an exclusive reservation commits");
        (committed.connection_id, committed.resumed_from_freeze)
    }

    fn generation(registry: &ConnectionRegistry) -> u64 {
        registry
            .awake_seats("A", 0)
            .expect("the ledger is awake")
            .generation
    }

    /// A committed return is not awake to the sweep until its resume finishes,
    /// and a freeze and return start a new generation - which is what refuses
    /// a batch gathered before the freeze and applied after the return, when
    /// another ledger keeps the hull placed and key, hull and revisions match.
    #[test]
    fn a_return_is_asleep_until_its_resume_and_starts_a_new_generation() {
        let registry = sampled();
        let (first, returning) = admit(&registry, "one");
        assert!(returning, "a never-attended account is a return");
        assert_eq!(registry.awake_seats("A", 0), None);
        registry.finish_return("A", 0, first);
        let before = generation(&registry);
        // A second leg of a live ledger is not a return.
        let (second, returning) = admit(&registry, "one");
        assert!(!returning);
        assert_eq!(generation(&registry), before);
        registry.release("A", first);
        registry.release("A", second);
        assert_eq!(registry.awake_seats("A", 0), None);
        let (again, returning) = admit(&registry, "one");
        assert!(returning);
        assert_eq!(registry.awake_seats("A", 0), None);
        registry.finish_return("A", 0, again);
        assert_ne!(generation(&registry), before);
    }

    /// A returner evicted before its resume ran leaves the return to its
    /// successor, whose commit reads as a return and which alone may finish
    /// it: the displaced returner arriving late clears nothing.
    #[test]
    fn an_unfinished_return_passes_to_whoever_displaces_the_returner() {
        let registry = sampled();
        let (first, _) = admit(&registry, "one");
        let (second, returning) = admit(&registry, "two");
        assert!(returning, "the successor inherits the unfinished return");
        registry.finish_return("A", 0, first);
        assert_eq!(registry.awake_seats("A", 0), None);
        registry.finish_return("A", 0, second);
        assert!(registry.awake_seats("A", 0).is_some());
    }

    #[test]
    fn a_second_cadence_on_one_river_is_refused() {
        let registry = sampled();
        let mut first = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut first, 0, Some(ride(1.0)), true));
        assert!(matches!(
            registry.reserve("A", None,seat_at(2_000_000), false, 1),
            Err(AdmissionRefusal::CadenceConflict(held)) if held == seat()
        ));
    }

    /// One ledger carries one cadence on every river, not one per river: a
    /// second river at another speed is refused, naming the seat held, and the
    /// same river's speed on another river is admitted.
    #[test]
    fn a_second_cadence_on_another_river_is_refused() {
        let registry = sampled();
        let mut first = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut first, 0, Some(ride(1.0)), true));
        let elsewhere = |speed_micros| Seat {
            river: RiverKey::synthetic(2),
            speed_micros,
            start_ns: None,
        };
        assert!(matches!(
            registry.reserve("A", None, elsewhere(2_000_000), false, 1),
            Err(AdmissionRefusal::CadenceConflict(held)) if held == seat()
        ));
        assert!(
            registry
                .reserve("A", None, elsewhere(1_000_000), false, 1)
                .is_ok()
        );
    }

    /// The epoch half on another river: a named window there would put one
    /// ledger's rides on two simulated epochs.
    #[test]
    fn a_second_placement_on_another_river_is_refused() {
        let registry = sampled();
        let mut first = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut first, 0, Some(ride(1.0)), true));
        let elsewhere = Seat {
            river: RiverKey::synthetic(2),
            speed_micros: 1_000_000,
            start_ns: Some(1_000),
        };
        assert!(matches!(
            registry.reserve("A", None, elsewhere, false, 1),
            Err(AdmissionRefusal::PlacementConflict(held)) if held == seat()
        ));
    }

    fn named_ride(start_ns: u64) -> BoatKey {
        BoatKey::named(RiverKey::synthetic(1), 1.0, start_ns).expect("a legal speed")
    }

    /// The epoch half of the one-clock-per-ledger rule, and the property this
    /// test carries: a second placement of one river under one account is
    /// refused even though both sides agree on the cadence. Without it the seat
    /// compares only river and speed, both reservations pass, and one ledger is
    /// swept and commanded from two boats whose sim clocks start at different
    /// instants. The window's end is deliberately absent from the comparison:
    /// it is each passenger's own delivery cutoff, so ends never conflict.
    #[test]
    fn a_second_placement_on_one_river_is_refused_at_one_cadence() {
        let registry = sampled();
        let mut first = registry
            .reserve("A", None, seat_starting(1_000), false, 1)
            .unwrap();
        drop(registry.commit(&mut first, 0, Some(named_ride(1_000)), true));
        // A different named window start, same river, same speed.
        assert!(
            matches!(
                registry.reserve("A", None,seat_starting(1_500), false, 1),
                Err(AdmissionRefusal::PlacementConflict(held))
                    if held == seat_starting(1_000)
            ),
            "a second named window on one ledger's river must be refused"
        );
        // And the shared placement is a placement like any other, so mixing a
        // named and an unnamed ride of one river is the same refusal.
        assert!(
            matches!(
                registry.reserve("A", None,seat(), false, 1),
                Err(AdmissionRefusal::PlacementConflict(held))
                    if held == seat_starting(1_000)
            ),
            "an unnamed ride of a named river must be refused"
        );
        // An identical start is one clock, which is the paired-leg shape and
        // must still be admitted - whatever end each passenger carries.
        assert!(
            registry
                .reserve("A", None, seat_starting(1_000), false, 1)
                .is_ok()
        );
    }

    /// A placement disagreement that is also a cadence disagreement keeps naming
    /// itself a cadence conflict, because that is the refusal `mogwai-adapter`
    /// already retries on.
    #[test]
    fn a_differing_speed_still_reads_as_a_cadence_conflict() {
        let registry = sampled();
        let mut first = registry
            .reserve("A", None, seat_starting(1_000), false, 1)
            .unwrap();
        drop(registry.commit(&mut first, 0, Some(named_ride(1_000)), true));
        let faster = Seat {
            river: RiverKey::synthetic(1),
            speed_micros: 2_000_000,
            start_ns: None,
        };
        assert!(matches!(
            registry.reserve("A", None, faster, false, 1),
            Err(AdmissionRefusal::CadenceConflict(_))
        ));
    }

    /// A ride ends with its connection, so the cadence it held stops
    /// constraining the account. Nothing has to release it separately.
    #[test]
    fn a_departed_ride_stops_refusing_a_new_cadence() {
        let registry = sampled();
        let mut first = registry.reserve("A", None, seat(), false, 1).unwrap();
        let committed = registry
            .commit(&mut first, 0, Some(ride(1.0)), true)
            .expect("a live reservation commits");
        registry.release("A", committed.connection_id);
        assert!(
            registry
                .reserve("A", None, seat_at(2_000_000), false, 1)
                .is_ok()
        );
    }

    #[test]
    fn a_reset_ledger_may_bind_any_seat() {
        let registry = sampled();
        let mut first = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut first, 0, Some(ride(1.0)), true));
        let faster = seat_at(4_000_000);
        let reserved = registry
            .reserve("A", None, faster.clone(), true, 1)
            .unwrap();
        assert_eq!(reserved.seat(), &faster);
    }

    #[test]
    fn reset_identity_moves_on_commit_and_not_on_proposal() {
        let registry = sampled();
        let proposed = registry.reserve("A", None, seat(), true, 1).unwrap();
        assert_eq!(
            registry.incarnation("A"),
            1,
            "a proposal did not reset a ledger"
        );
        drop(proposed);
        assert_eq!(
            registry.incarnation("A"),
            1,
            "a rolled-back proposal left ledger identity unchanged"
        );

        let mut committed = registry.reserve("A", None, seat(), true, 1).unwrap();
        drop(registry.commit(&mut committed, 0, Some(ride(1.0)), true));
        assert_ne!(
            registry.incarnation("A"),
            1,
            "the committed reset advanced ledger identity"
        );
    }

    /// The identity boundary, with the interleaving forced rather than raced.
    ///
    /// The second admission reads the ledger first - that read is what
    /// `observed` stands for - and only then does the resetting admission
    /// commit. Sequencing the two calls by hand is the whole point: the window
    /// is a few instructions wide in `/ws`, so a threaded version of this would
    /// be a coin flip that passes against its own defect.
    #[test]
    fn a_check_taken_against_a_replaced_ledger_cannot_reserve() {
        let registry = sampled();
        // The second socket samples the identity it is about to check funding
        // and policy against.
        let observed = registry.incarnation("A");

        // The first socket's resetting admission commits, replacing the ledger.
        let mut resetting = registry
            .reserve("A", Some("first"), seat(), true, observed)
            .unwrap();
        drop(registry.commit(&mut resetting, 0, Some(ride(1.0)), true));

        // The second socket now tries to admit on checks nothing supports.
        assert!(
            matches!(
                registry.reserve("A", None, seat(), false, observed),
                Err(AdmissionRefusal::LedgerMoved)
            ),
            "an admission carrying checks against a replaced ledger was admitted"
        );
        // And a socket that reads the ledger that actually exists is admitted.
        let fresh = registry.incarnation("A");
        assert!(
            registry.reserve("A", None, seat(), false, fresh).is_ok(),
            "an admission that read the ledger it will be served was refused"
        );
    }

    /// The TTL's expiry read is stale by the time it removes anything, so the
    /// removal re-derives the guard under the registry lock. An admission that
    /// reserved, or committed, in the window between the sweep's read and its
    /// removal refuses the collection; only an account genuinely unattended
    /// with nothing pending goes.
    #[test]
    fn collection_refuses_an_account_an_admission_has_reached_first() {
        let registry = sampled();
        let observed = registry.incarnation("A");
        let mut reservation = registry
            .reserve("A", None, seat(), false, observed)
            .unwrap();
        assert!(
            !registry.collect("A", Duration::ZERO),
            "a live reservation forbids collection, or its commit finds no entry"
        );
        let committed = registry
            .commit(&mut reservation, 0, None, true)
            .expect("a live reservation commits");
        assert!(
            !registry.collect("A", Duration::ZERO),
            "a committed connection holds the account attended against the sweep"
        );
        registry.release("A", committed.connection_id);
        assert!(
            registry.collect("A", Duration::ZERO),
            "an account nothing holds any more is collectable"
        );
    }

    /// The recreation half of the boundary. A collected entry that came back
    /// must not wear the identity an in-flight admission sampled off its
    /// predecessor: incarnations are minted from a registry-wide counter, so
    /// the stale sample is refused at reserve however the entry was reborn.
    #[test]
    fn a_sample_taken_before_collection_cannot_reserve() {
        let registry = sampled();
        // The admission samples the identity it will read the ledger under.
        let observed = registry.incarnation("A");
        // The TTL collects the account, and the entry is later recreated.
        assert!(registry.collect("A", Duration::ZERO));
        assert!(
            matches!(
                registry.reserve("A", None, seat(), false, observed),
                Err(AdmissionRefusal::LedgerMoved)
            ),
            "checks taken against a collected ledger were carried into a reservation"
        );
        // An admission that samples the reborn entry is served.
        let fresh = registry.incarnation("A");
        assert!(registry.reserve("A", None, seat(), false, fresh).is_ok());
    }

    #[test]
    fn a_shared_callsign_coexists_and_a_different_one_displaces() {
        let registry = sampled();
        let mut first = registry
            .reserve("A", Some("leg"), seat(), false, 1)
            .unwrap();
        drop(registry.commit(&mut first, 0, None, true));
        let mut second = registry
            .reserve("A", Some("leg"), seat(), false, 1)
            .unwrap();
        let committed = registry
            .commit(&mut second, 0, None, true)
            .expect("a live reservation commits");
        assert!(committed.displaced.is_empty());
        let mut third = registry
            .reserve("A", Some("other"), seat(), false, 1)
            .unwrap();
        let committed = registry
            .commit(&mut third, 0, None, true)
            .expect("a live reservation commits");
        // Neither incumbent had bound lanes, so nothing is handed back to
        // close; what matters is that they are no longer registered.
        assert!(committed.displaced.is_empty());
        assert!(!registry.is_frozen("A", 0));
    }

    /// A reset decided against a callsign nobody presented is stale once a
    /// connection presenting it commits, and the incarnation cannot see that:
    /// a non-resetting commit leaves it alone. Interleaving forced by hand.
    ///
    /// Admitted, the reset would discard the ledger the sharing connection
    /// trades on while the commit spared that connection for sharing the
    /// callsign - two live sockets of one account on two books.
    #[test]
    fn a_reset_decided_before_a_shared_callsign_arrived_cannot_reserve() {
        let registry = sampled();
        // The resetting socket samples the identity and decides, with no
        // connection presenting `x`, that it will reset.
        let observed = registry.incarnation("A");
        // A socket presenting `x` reuses the ledger and commits first.
        let mut reuse = registry
            .reserve("A", Some("x"), seat(), false, observed)
            .unwrap();
        drop(registry.commit(&mut reuse, 1, None, true));
        assert_eq!(
            registry.incarnation("A"),
            observed,
            "the fixture needs the identity unmoved, or the old guard would already refuse"
        );
        assert!(
            matches!(
                registry.reserve("A", Some("x"), seat(), true, observed),
                Err(AdmissionRefusal::LedgerMoved)
            ),
            "a stale reset decision was admitted beside a connection sharing its callsign"
        );
        // A reset presenting another callsign evicts rather than coexists, so
        // it splits nothing and is still admitted.
        assert!(
            registry
                .reserve("A", Some("y"), seat(), true, observed)
                .is_ok()
        );
    }

    /// An upgrade refused after its identity sample mints nothing, and the
    /// entry the sample created is collected rather than living for the run.
    /// A minted entry is the account walk's to collect, never this one's.
    #[test]
    fn an_entry_no_ledger_was_minted_into_is_collected() {
        let registry = ConnectionRegistry::new();
        registry.incarnation("refused");
        registry.ensure("opened");
        assert_eq!(
            registry.collect_unminted(Duration::ZERO),
            vec!["refused".to_owned()],
            "only the sampled-and-abandoned entry goes"
        );
        assert!(registry.locked().contains_key("opened"));
        // A pending admission spares a placeholder, or its commit finds no entry.
        let observed = registry.incarnation("racing");
        let reservation = registry
            .reserve("racing", None, seat(), false, observed)
            .unwrap();
        assert!(registry.collect_unminted(Duration::ZERO).is_empty());
        drop(reservation);
        // And one that arrives after the collection is refused, not recreated.
        assert_eq!(registry.collect_unminted(Duration::ZERO).len(), 1);
        assert!(matches!(
            registry.reserve("racing", None, seat(), false, observed),
            Err(AdmissionRefusal::LedgerMoved)
        ));
        assert!(!registry.locked().contains_key("racing"));
    }

    /// A sample taken against a placeholder decided its checks against an
    /// account that did not exist. A ledger opened before the reservation
    /// moves the identity, so those checks cannot be carried into it.
    #[test]
    fn a_ledger_opened_after_the_sample_refuses_it() {
        let registry = ConnectionRegistry::new();
        let observed = registry.incarnation("A");
        registry.ensure("A");
        assert!(matches!(
            registry.reserve("A", None, seat(), false, observed),
            Err(AdmissionRefusal::LedgerMoved)
        ));
        // The admission's own mint happens under its reservation and must
        // leave the identity it is about to commit against alone.
        let fresh = registry.incarnation("B");
        let mut reservation = registry.reserve("B", None, seat(), false, fresh).unwrap();
        registry.ensure("B");
        assert!(registry.commit(&mut reservation, 0, None, true).is_some());
    }

    /// A consumer's open is never the reserving admission's own mint, so it
    /// is refused under a pending reservation instead of slipping a ledger
    /// on other terms beneath the checks that admission already took; and an
    /// open the reservation did not see moves the identity it sampled.
    #[test]
    fn an_open_under_a_pending_reservation_is_refused() {
        let registry = ConnectionRegistry::new();
        let observed = registry.incarnation("A");
        let mut reservation = registry
            .reserve("A", None, seat(), false, observed)
            .unwrap();
        assert!(!registry.open("A"));
        assert!(
            registry.commit(&mut reservation, 0, None, true).is_some(),
            "the refused open must leave the reserving admission's identity alone"
        );
        let before = registry.incarnation("B");
        assert!(registry.open("B"));
        assert!(matches!(
            registry.reserve("B", None, seat(), false, before),
            Err(AdmissionRefusal::LedgerMoved)
        ));
    }

    /// A connection displaced between its commit and its bind has no record
    /// to read through, and binding must say so rather than hand back lanes
    /// nothing delivers to.
    #[test]
    fn a_connection_evicted_before_it_binds_cannot_begin_reading() {
        let registry = sampled();
        let mut first = registry
            .reserve("A", Some("one"), seat(), false, 1)
            .unwrap();
        let first = registry
            .commit(&mut first, 0, None, true)
            .expect("a live reservation commits");
        let mut second = registry
            .reserve("A", Some("two"), seat(), false, 1)
            .unwrap();
        let second = registry
            .commit(&mut second, 0, None, true)
            .expect("a live reservation commits");
        let (evicted, _evicted_rx) = ExecLanes::detached_as(first.connection_id);
        assert!(!registry.begin_reading("A", first.connection_id, evicted));
        let (successor, _successor_rx) = ExecLanes::detached_as(second.connection_id);
        assert!(registry.begin_reading("A", second.connection_id, successor.clone()));
        assert!(
            !registry.begin_reading("A", second.connection_id, successor),
            "a second bind of one connection is an invariant failure, not a success"
        );
    }

    /// Attendance and rides answer for one ledger, so a holder of a replaced
    /// ledger cannot borrow the successor's under the shared name.
    #[test]
    fn attendance_and_rides_are_scoped_to_the_ledger() {
        let registry = sampled();
        let mut reservation = registry.reserve("A", None, seat(), false, 1).unwrap();
        drop(registry.commit(&mut reservation, 7, Some(ride(1.0)), true));
        assert!(!registry.is_frozen("A", 7));
        assert!(registry.is_seated_on("A", 7, &ride(1.0)));
        assert!(
            registry.is_frozen("A", 6),
            "a retired ledger is not attended"
        );
        assert!(
            !registry.is_seated_on("A", 6, &ride(1.0)),
            "a retired ledger rides nothing"
        );
    }
}
