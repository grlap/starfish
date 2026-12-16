//! Epoch domains: independent epoch namespaces with per-reactor counters.
//!
//! An [`EpochDomain`] owns one epoch ring (`current_epoch_index`), a slot
//! array of per-reactor [`DomainCounter`]s, and advances independently of
//! every other domain. The pre-domain global `Epoch` is now a thin wrapper
//! around a single **default domain** (see `crate::epoch`).
//!
//! Key invariants (inherited from the pre-domain implementation):
//! - Counter slots stay allocated and published while sibling reactors drain
//!   during shutdown; retirement is published out of band via an atomic flag.
//! - The active epoch ring excludes `u32::MAX`; its length is divisible by
//!   three, so garbage-bag rotation remains continuous across wraparound.
//! - Advancing E→E+1 requires every live, joined reactor to have observed E.
//! - Dynamic domains are stamped with their coordinator lifecycle id; `pin`
//!   validates that stamp before using the reactor-index slot namespace.
//! - Counter allocations are reclaimed only when the domain itself is
//!   dropped (default domain: coordinator-wide teardown re-creates slots per
//!   lifecycle and reclaims them in `uninit`).

use std::ptr::{self, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use crate::deferred::EpochGenerations;
use crate::destruction::{DestructionGenerations, ReclaimPanics};
use crate::epoch::{EPOCH_LIFECYCLE_ID, REACTOR_INDEX};
use crate::registry::{Cadence, DomainId};
use crate::token::EpochToken;

pub(crate) struct DomainCounterSlots {
    pub(crate) slots: Box<[AtomicPtr<DomainCounter>]>,
}

/// An independent epoch namespace.
///
/// Each domain has its own epoch counter and per-reactor state. One domain's
/// lagging or long-pinned reactor does not block another domain's
/// reclamation.
pub struct EpochDomain {
    id: DomainId,
    cadence: Cadence,
    /// Coordinator lifecycle whose reactor-index namespace owns the slots.
    /// Zero is reserved for the built-in default domain, which uses its
    /// dedicated TLS counter rather than [`EpochDomain::pin`].
    owner_lifecycle_id: usize,
    pub(crate) current_epoch_index: AtomicU32,
    /// Number of public epoch-bump operations currently in flight. A closer
    /// publishes `closed` and then waits for this count to reach zero before
    /// draining bags, making bump-vs-close linearizable without putting a
    /// lock on either path.
    active_bumps: AtomicUsize,
    /// Set exactly once when the owning `DomainHandle` drops or when
    /// coordinator-wide teardown closes a domain whose handle outlived the
    /// lifecycle. Checked (SeqCst) by every dynamic-domain pin.
    pub(crate) closed: AtomicBool,
    pub(crate) counter_slots: AtomicPtr<DomainCounterSlots>,
}

// SAFETY: EpochDomain is shared across reactor threads. Interior mutability is
// provided by AtomicU32 (current_epoch_index) and AtomicPtr (counter slots).
// The slot array is published by install_slots() before reactor threads start
// and is reclaimed only after every reactor is gone (coordinator-wide uninit
// for the default domain, or the last Arc dropping). Individual counter
// pointers are published by their owning reactor, remain valid through
// per-reactor teardown, and are freed with the slot array.
unsafe impl Send for EpochDomain {}
unsafe impl Sync for EpochDomain {}

impl EpochDomain {
    pub(crate) fn new(id: DomainId, cadence: Cadence, owner_lifecycle_id: usize) -> Self {
        EpochDomain {
            id,
            cadence,
            owner_lifecycle_id,
            current_epoch_index: AtomicU32::new(1),
            active_bumps: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            counter_slots: AtomicPtr::new(null_mut()),
        }
    }

    /// This domain's unique id (0 = default domain).
    pub fn id(&self) -> DomainId {
        self.id
    }

    /// This domain's epoch-advancement policy.
    pub fn cadence(&self) -> Cadence {
        self.cadence
    }

    pub(crate) fn belongs_to_lifecycle(&self, lifecycle_id: usize) -> bool {
        self.owner_lifecycle_id == lifecycle_id
    }

    /// Pins this domain on the current reactor, lazily joining it on first
    /// use.
    ///
    /// # Panics
    ///
    /// Panics when called off a reactor thread, from a different coordinator
    /// lifecycle, or when the domain has been closed (its `DomainHandle`
    /// dropped or its coordinator lifecycle torn down).
    pub fn pin(self: &Arc<Self>) -> EpochToken {
        let reactor_index = REACTOR_INDEX.with(|cell| cell.get());
        assert!(
            reactor_index != usize::MAX,
            "EpochDomain::pin requires a reactor thread with an installed Epoch"
        );
        let lifecycle_id = EPOCH_LIFECYCLE_ID.with(|cell| cell.get());
        assert_eq!(
            lifecycle_id, self.owner_lifecycle_id,
            "EpochDomain belongs to a different coordinator lifecycle"
        );

        // Advisory early check for a clear panic message (e.g. when the
        // domain's lifecycle has been torn down and its slots reclaimed).
        // The authoritative check is the Dekker handshake below.
        assert!(
            !self.closed.load(Ordering::SeqCst),
            "EpochDomain is closed (its DomainHandle was dropped)"
        );

        let slots = &self.counter_slots().slots;
        assert!(
            reactor_index < slots.len(),
            "reactor index {reactor_index} exceeds domain slot count {}",
            slots.len()
        );
        let mut counter = slots[reactor_index].load(Ordering::Acquire);
        if counter.is_null() {
            counter = self.join(reactor_index);
        }

        // Dekker handshake with DomainHandle::drop: PUBLISH the pin (SeqCst
        // pin_count store) before checking `closed` (SeqCst load), while the
        // closer publishes `closed` (SeqCst swap) before scanning pin counts
        // (SeqCst loads). In the SeqCst total order either our increment
        // precedes the closer's scan (the scan sees it and panics on the
        // closer's side), or the closer's swap precedes our load (we see
        // `closed`, retract the pin, and panic here). Either way a pin can
        // never coexist with a completed close.
        //
        // SAFETY: `counter` is this reactor's published counter for this
        // domain; the owner is the sole pin_count writer.
        let pin_count = unsafe { &*ptr::addr_of!((*counter).pin_count) };
        let count = publish_pin_or_panic_if_closed(pin_count, &self.closed);
        let mut published_pin = RetractPublishedPin {
            counter,
            armed: true,
        };

        if count == 0 {
            // First pin on this reactor: observe the domain epoch and
            // reclaim newly safe garbage. Safe to do after publishing the
            // pin — the closer's zero-pin scan now excludes us.
            DomainCounter::observe_and_reclaim(counter, self);
        }

        // SAFETY: local_epoch is atomic; the counter stays published while
        // this domain Arc is held.
        let epoch = unsafe { &*ptr::addr_of!((*counter).local_epoch) }.load(Ordering::Relaxed);
        published_pin.armed = false;
        EpochToken::new(Arc::clone(self), counter, epoch)
    }

    /// Joins this reactor to the domain: allocates and publishes its counter.
    ///
    /// The join-vs-bump race is closed with SeqCst ordering: the counter is
    /// published stamped with an epoch observed *before* publication, and
    /// the domain epoch is re-read *after*. In the SeqCst total order, a
    /// concurrent `try_bump` whose scan missed the new counter must have
    /// CASed the epoch either before our re-read (we fast-forward the still
    /// unpinned counter) or after our publication (the *next* bump's scan
    /// sees the counter). At most one advance can be missed, which is
    /// harmless: reclamation needs two. This proof relies on `try_bump`
    /// loading its target epoch before scanning slots; do not reverse that
    /// order without revisiting the handshake.
    fn join(&self, reactor_index: usize) -> *mut DomainCounter {
        let observed = self.current_epoch_index.load(Ordering::SeqCst);
        let counter = Box::into_raw(Box::new(DomainCounter::new(observed)));
        let slots = &self.counter_slots().slots;
        if slots[reactor_index]
            .compare_exchange(null_mut(), counter, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: Publication failed, so the allocation remains uniquely
            // owned by this thread; only the owning reactor publishes its
            // slot, so this is unreachable in correct usage.
            unsafe {
                drop(Box::from_raw(counter));
            }
            panic!("domain counter slot {reactor_index} was published twice");
        }

        let reread = self.current_epoch_index.load(Ordering::SeqCst);
        if reread != observed {
            // Still unpinned: fast-forward before the first pin so a bump
            // that missed our publication cannot strand us at a stale epoch.
            // SAFETY: the counter was just published by this thread and has
            // never been pinned; local_epoch is atomic.
            unsafe { &*ptr::addr_of!((*counter).local_epoch) }.store(reread, Ordering::Release);
        }

        counter
    }

    /// Retires this reactor's counter during per-reactor teardown.
    ///
    /// The counter intentionally remains allocated and published — a sibling
    /// reactor may still be draining work and scanning every counter.
    /// Publishing retirement out of band removes this reactor from the
    /// active set without exposing a null or dangling slot.
    ///
    /// Retirement is **flag-only**: it touches only the atomic `pin_count`
    /// (assert) and `retired` fields, never the garbage bags. Reclaiming here
    /// would race a concurrent `DomainHandle::drop` on another thread (e.g. a
    /// sibling reactor dropping a cancelled task that owned the handle):
    /// retirement holds no pin, so the dropper's zero-pin scan cannot see it,
    /// and both sides would mutate the same bags. Instead, every bag is
    /// drained only under the pin-published Dekker (pin/repin catch-up) or in
    /// exclusive contexts after all reactor threads are gone (coordinator
    /// teardown, handle drop after a clean zero-pin close, last-Arc drop).
    /// A dying reactor's pending garbage therefore lingers a little longer —
    /// until coordinator-wide teardown — which is bounded and harmless.
    ///
    /// Must be called on the owning reactor thread. A live pin is a terminal
    /// lifecycle error: the assertion leaves the counter unretired so
    /// siblings cannot reclaim memory the parked pin may still protect.
    pub(crate) fn retire_reactor(&self, reactor_index: usize) {
        let slots = &self.counter_slots().slots;
        assert!(
            reactor_index < slots.len(),
            "reactor index {reactor_index} exceeds domain slot count {}",
            slots.len()
        );
        let slot = &slots[reactor_index];
        let counter = slot.load(Ordering::Acquire);
        if counter.is_null() {
            // This reactor never joined the domain.
            return;
        }

        // SAFETY: pin_count and retired are atomic; the counter allocation
        // stays published until domain teardown. No bag is accessed here.
        unsafe {
            assert_eq!(
                (&*ptr::addr_of!((*counter).pin_count)).load(Ordering::Relaxed),
                0,
                "cannot retire a DomainCounter while an EpochToken is pinned"
            );
            (&*ptr::addr_of!((*counter).retired)).store(true, Ordering::Release);
        }
    }

    /// Returns true when every published counter has zero pins.
    ///
    /// Reads are SeqCst — pairing with the pin-side Dekker (see
    /// [`EpochDomain::pin`]) after `closed` has been published.
    pub(crate) fn has_no_pins(&self) -> bool {
        for counter_slot in &self.counter_slots().slots {
            // The slot read participates in the same SeqCst order as counter
            // publication and the pin/close handshake. An Acquire read could
            // miss a concurrent first lazy join and skip its pin_count.
            let counter = counter_slot.load(Ordering::SeqCst);
            if counter.is_null() {
                continue;
            }
            // SAFETY: counters stay published while the domain is alive;
            // pin_count is atomic.
            let pins = unsafe { &*ptr::addr_of!((*counter).pin_count) }.load(Ordering::SeqCst);
            if pins != 0 {
                return false;
            }
        }
        true
    }

    /// Runs every pending destroy fn and deferred deallocation on every
    /// counter, regardless of epoch.
    ///
    /// # Safety
    ///
    /// The domain must be closed and proven pin-free with
    /// [`EpochDomain::has_no_pins`]: no thread may concurrently access any
    /// counter's bags, now or later.
    pub(crate) unsafe fn drain_all_bags(&self) {
        let mut panics = ReclaimPanics::new();
        for counter_slot in &self.counter_slots().slots {
            // Acquire is sufficient after the SeqCst zero-pin scan: slots are
            // append-only, `closed` prevents a later successful pin, and a
            // counter published by a losing post-close join has no garbage.
            let counter = counter_slot.load(Ordering::Acquire);
            if counter.is_null() {
                continue;
            }
            // Detach destruction bags while exclusively borrowed, then end
            // that borrow before invoking user callbacks. Terminal drains
            // may run without reactor TLS or after a dynamic domain closes,
            // so callback re-entry is unsupported here.
            // SAFETY: The closed, pin-free precondition gives this terminal
            // drain exclusive access to the counter and all of its bags.
            let mut destructions = unsafe { (*counter).destructions.take_all() };
            destructions.reclaim_into(&mut panics);
            // The intrusive pass is currently panic-free, but keep it inside
            // the terminal-drain accumulator so future cleanup additions
            // cannot skip the remaining counters on unwind.
            panics.run(|| {
                // SAFETY: The caller guarantees exclusive access to the bags.
                unsafe { (*counter).generations.reclaim_all() };
            });
        }
        panics.finish();
    }

    /// Publishes a fresh slot array for `reactor_count` reactors and resets
    /// the domain epoch to 1.
    ///
    /// Panics if a slot array is already installed — the previous lifecycle
    /// must be torn down (`reclaim_counter_slots`) before reuse.
    pub(crate) fn install_slots(&self, reactor_count: usize) {
        let slots = Box::new(DomainCounterSlots {
            slots: (0..reactor_count)
                .map(|_| AtomicPtr::new(null_mut()))
                .collect(),
        });
        let slots = Box::into_raw(slots);

        if self
            .counter_slots
            .compare_exchange(null_mut(), slots, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: compare_exchange failed, so this allocation was never
            // published and remains exclusively owned here.
            unsafe {
                drop(Box::from_raw(slots));
            }
            panic!("EpochDomain is already initialized; tear the previous lifecycle down first");
        }

        self.current_epoch_index.store(1, Ordering::Release);
    }

    /// Allocates and publishes this reactor's counter in `slot_index`.
    ///
    /// The counter starts at the domain's current epoch.
    pub(crate) fn publish_counter(&self, slot_index: usize) -> *mut DomainCounter {
        let slots = &self.counter_slots().slots;
        assert!(
            slot_index < slots.len(),
            "reactor index {slot_index} exceeds domain slot count {}",
            slots.len()
        );

        let observed = self.current_epoch_index.load(Ordering::Acquire);
        let counter = Box::into_raw(Box::new(DomainCounter::new(observed)));
        if slots[slot_index]
            .compare_exchange(null_mut(), counter, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: Publication failed, so the allocation remains uniquely
            // owned by this thread and no reader can observe it.
            unsafe {
                drop(Box::from_raw(counter));
            }
            panic!("domain counter slot {slot_index} is already initialized");
        }

        counter
    }

    /// Attempts to advance this domain's epoch by one.
    ///
    /// Succeeds only when all live, joined reactors have observed the current
    /// epoch.
    ///
    /// The scan and CAS are SeqCst to pair with the lazy-join protocol (see
    /// `EpochDomain::join`): a scan that misses a counter published after
    /// it started is ordered before that publication, so the joiner's
    /// epoch re-read observes this bump's CAS (or a later scan sees the
    /// counter). A joiner can therefore miss at most one advance — harmless,
    /// since reclamation requires two. The target epoch load intentionally
    /// precedes the slot scan; that order is part of the proof.
    pub fn try_bump(&self) -> bool {
        // Fast path after closure. The authoritative check remains after
        // participation is published, closing a race with the closer; this
        // early read prevents a stream of post-close callers from keeping
        // active_bumps non-zero and starving the close winner.
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }

        // Publish participation before checking `closed`, paired with
        // `close` publishing closed before waiting for active_bumps. In the
        // SeqCst order, either close observes this participant and waits for
        // its scan/CAS to finish, or this operation observes closed and does
        // not inspect counters or mutate the epoch.
        self.active_bumps
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                count.checked_add(1)
            })
            .expect("too many concurrent EpochDomain::try_bump operations");
        let _active_bump = ActiveBump(&self.active_bumps);

        if self.closed.load(Ordering::SeqCst) {
            // A closed domain never advances; its remaining garbage is
            // drained by close/teardown, not by epoch progress. (Also keeps
            // a handle that outlived its lifecycle safe to call.)
            return false;
        }

        let global = self.current_epoch_index.load(Ordering::SeqCst);
        if !self.all_live_reactors_observed(global) {
            // Some reactors haven't caught up to the current epoch yet.
            //
            return false;
        }

        // All reactors are on the current epoch. Safe to advance.
        //
        self.current_epoch_index
            .compare_exchange(
                global,
                crate::deferred::next_epoch(global),
                Ordering::SeqCst,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Marks the domain closed and waits for overlapping bump operations to
    /// finish. Returns `true` if another closer had already won.
    pub(crate) fn close(&self) -> bool {
        let already_closed = self.closed.swap(true, Ordering::SeqCst);
        if !already_closed {
            let mut spins = 0;
            while self.active_bumps.load(Ordering::SeqCst) != 0 {
                // An active bump contains only a bounded counter scan and one
                // CAS, but it can be preempted. Yield periodically so a close
                // from a reactor task does not monopolize its OS worker while
                // waiting for an external bumper to finish.
                if spins < 64 {
                    std::hint::spin_loop();
                    spins += 1;
                } else {
                    std::thread::yield_now();
                    spins = 0;
                }
            }
        }
        already_closed
    }

    fn all_live_reactors_observed(&self, expected_epoch: u32) -> bool {
        for counter_slot in &self.counter_slots().slots {
            let counter = counter_slot.load(Ordering::SeqCst);
            if counter.is_null() {
                // A null slot belongs to a reactor that never joined this
                // domain (or failed before publishing); it is not a live
                // epoch participant.
                continue;
            }

            // SAFETY: Counter allocations remain published until domain
            // teardown. Both fields are atomic and borrowed independently of
            // the owner-only fields.
            let retired = unsafe { &*ptr::addr_of!((*counter).retired) };
            if retired.load(Ordering::Acquire) {
                continue;
            }
            let local_epoch = unsafe { &*ptr::addr_of!((*counter).local_epoch) };
            if local_epoch.load(Ordering::Acquire) != expected_epoch {
                return false;
            }
        }

        true
    }

    pub(crate) fn counter_slots(&self) -> &DomainCounterSlots {
        let slots = self.counter_slots.load(Ordering::Acquire);
        assert!(!slots.is_null(), "domain counter slots are not initialized");

        // SAFETY: install_slots publishes the allocation before reactor
        // threads use the domain, and it is reclaimed only after every
        // reactor is gone.
        unsafe { &*slots }
    }

    /// Reclaims the lifecycle-owned slot array and every published counter.
    ///
    /// # Safety
    ///
    /// No reactor thread may still own or read a published counter, and no
    /// per-reactor lifecycle hook may still be running.
    pub(crate) unsafe fn reclaim_counter_slots(&self) {
        let slots = self.counter_slots.swap(null_mut(), Ordering::AcqRel);
        if slots.is_null() {
            return;
        }

        // SAFETY: The caller excludes all owners and readers. install_slots
        // allocated and published this exact pointer, and swapping it to null
        // transfers its unique ownership back here.
        let slots = unsafe { Box::from_raw(slots) };
        let mut panics = ReclaimPanics::new();
        for counter_slot in &slots.slots {
            let counter = counter_slot.swap(null_mut(), Ordering::AcqRel);
            if counter.is_null() {
                continue;
            }

            // SAFETY: publish_counter allocated this pointer with
            // Box::into_raw. Each slot is reclaimed exactly once after all
            // readers are gone.
            panics.run(|| unsafe { drop(Box::from_raw(counter)) });
        }
        panics.finish();
    }
}

impl Drop for EpochDomain {
    fn drop(&mut self) {
        // SAFETY: `&mut self` on the last owner proves no other reference to
        // this domain remains, so no reactor can still read a counter.
        unsafe {
            self.reclaim_counter_slots();
        }
    }
}

/// Per-reactor, per-domain epoch state.
///
/// Tracks this reactor's observed epoch, pin nesting depth, and three
/// generation bags (one per epoch slot in the 3-state cycle).
///
pub(crate) struct DomainCounter {
    // Last global epoch observed by this reactor.
    // AtomicU32 because try_bump() reads it cross-thread.
    //
    pub(crate) local_epoch: AtomicU32,

    // True after the owning reactor finishes teardown. Cross-thread readers
    // skip retired counters while the allocation remains published.
    //
    pub(crate) retired: AtomicBool,

    // Pin nesting depth. Written only by the owning reactor thread (single
    // writer); atomic so other threads may read it for zero-pin assertions
    // (e.g. domain-close checks) without a data race.
    //
    pub(crate) pin_count: AtomicU32,

    // Non-intrusive deferred-destruction bags (`defer_destroy` path):
    // retired nodes stay fully readable until reclaim. Declared before
    // `generations` so destroy fns run before the intrusive bags drop.
    //
    pub(crate) destructions: DestructionGenerations,

    // Generational garbage bags (intrusive deferred-deallocation path).
    //
    pub(crate) generations: EpochGenerations,
}

impl DomainCounter {
    pub(crate) fn new(initial_epoch: u32) -> Self {
        DomainCounter {
            local_epoch: AtomicU32::new(initial_epoch),
            retired: AtomicBool::new(false),
            pin_count: AtomicU32::new(0),
            destructions: DestructionGenerations::new(),
            generations: EpochGenerations::new(),
        }
    }

    // Pins the domain's current epoch on this reactor.
    //
    // On the first pin (pin_count == 0), reads the domain epoch. If it has
    // advanced, reclaims garbage from 2 epochs ago and updates local_epoch.
    //
    pub(crate) fn pin(counter: *mut Self, domain: &Arc<EpochDomain>) -> EpochToken {
        debug_assert_eq!(
            domain.id(),
            DomainId::DEFAULT,
            "DomainCounter::pin is reserved for the built-in default domain"
        );
        debug_assert!(
            !domain.closed.load(Ordering::Relaxed),
            "the default epoch domain must remain open while reactors run"
        );

        // SAFETY: counter is this reactor's counter for `domain`. The owner is
        // the only thread that writes pin_count and the only one that accesses
        // the bags. Cross-thread readers touch only the disjoint atomics.
        let pin_count = unsafe { &*ptr::addr_of!((*counter).pin_count) };
        let local_epoch = unsafe { &*ptr::addr_of!((*counter).local_epoch) };

        let mut count = pin_count.load(Ordering::Relaxed);
        if count == 0 {
            Self::observe_and_reclaim(counter, domain);
            // `observe_and_reclaim` may invoke a destroy callback after its
            // reclaim passes finish. Such a callback may re-enter this
            // default domain and retain a nested token, so reload rather than
            // overwriting that callback-published pin with the stale zero.
            count = pin_count.load(Ordering::Relaxed);
        }

        // Single writer (owner thread): a plain load+store increment is a
        // complete read-modify-write here; no CAS needed. (The default
        // domain is never closed while its reactors run, so no SeqCst
        // publish is required here — dynamic-domain pins go through
        // `EpochDomain::pin`, which publishes with SeqCst before its closed
        // check.)
        pin_count.store(increment_pin_count(count), Ordering::Relaxed);

        EpochToken::new(
            Arc::clone(domain),
            counter,
            local_epoch.load(Ordering::Relaxed),
        )
    }

    // First-pin epoch observation: reads the domain epoch and, if it moved,
    // reclaims the newly safe garbage bags and updates local_epoch.
    //
    // Callers must either be the sole active pin holder-to-be on the owning
    // reactor (default path: pin_count == 0) or have already published their
    // pin (dynamic path), so the owner-only bag borrows cannot race.
    //
    pub(crate) fn observe_and_reclaim(counter: *mut Self, domain: &EpochDomain) {
        // SAFETY: `counter` remains published for the domain lifecycle, and
        // local_epoch is atomic and disjoint from the owner-only bag fields.
        let local_epoch = unsafe { &*ptr::addr_of!((*counter).local_epoch) };

        let global = domain.current_epoch_index.load(Ordering::Acquire);
        let local = local_epoch.load(Ordering::Relaxed);
        if global != local {
            // Detach callbacks under a short owner-only borrow, publish the
            // newly observed epoch, and reclaim the old intrusive bags before
            // invoking user code. This ordering is essential: a re-entrant
            // callback may defer an intrusive allocation into the current
            // epoch's bag, which must not be swept by this catch-up pass.
            // SAFETY: The caller is the owning reactor and the pin protocol
            // excludes concurrent bag mutation. The temporary mutable borrow
            // ends when the detached batch is returned, before callbacks run.
            let destructions = unsafe {
                (&mut *ptr::addr_of_mut!((*counter).destructions)).take_reclaimable(local, global)
            };
            local_epoch.store(global, Ordering::Release);
            // SAFETY: owner-thread-only bag access. This borrow ends before
            // the detached destruction callbacks run below.
            unsafe { (&mut *ptr::addr_of_mut!((*counter).generations)).reclaim(local, global) };
            destructions.reclaim();
        }
    }

    pub(crate) fn unpin(counter: *mut Self) {
        // SAFETY: pin_count is written only by the owning reactor thread;
        // the atomic allows concurrent cross-thread zero-pin assertions.
        let pin_count = unsafe { &*ptr::addr_of!((*counter).pin_count) };
        let count = pin_count.load(Ordering::Relaxed);
        let decremented = count
            .checked_sub(1)
            .expect("epoch token dropped without a matching pin");
        // Release so a cross-thread observer that reads 0 also observes every
        // access this pin protected.
        pin_count.store(decremented, Ordering::Release);
    }

    pub(crate) fn local_epoch(counter: *mut Self) -> u32 {
        // SAFETY: local_epoch is an AtomicU32 in a counter allocation that
        // remains live until domain teardown.
        unsafe { &*ptr::addr_of!((*counter).local_epoch) }.load(Ordering::Relaxed)
    }
}

/// Returns the next owner-local pin depth without ever publishing zero for an
/// outstanding pin. Exhaustion is a contract failure rather than a wrapping
/// counter update, because zero is the cross-thread quiescence signal used by
/// close and teardown.
fn increment_pin_count(count: u32) -> u32 {
    count
        .checked_add(1)
        .expect("epoch pin nesting depth exhausted")
}

/// Publishes one owner-local pin and completes the pin-vs-close handshake.
///
/// Returns the prior nesting depth. If closure won the SeqCst race, restores
/// that exact depth before panicking; in particular, a failed nested pin must
/// not erase its already-live outer pin.
fn publish_pin_or_panic_if_closed(pin_count: &AtomicU32, closed: &AtomicBool) -> u32 {
    let count = pin_count.load(Ordering::Relaxed);
    let incremented = increment_pin_count(count);
    pin_count.store(incremented, Ordering::SeqCst);

    if closed.load(Ordering::SeqCst) {
        pin_count.store(count, Ordering::Release);
        panic!("EpochDomain is closed (its DomainHandle was dropped)");
    }

    count
}

/// Retracts only the pin published by the in-progress dynamic-domain `pin`
/// call if catch-up unwinds before an [`EpochToken`] can take ownership.
///
/// Retraction decrements the current depth instead of restoring the original
/// depth: a destroy callback may re-enter the same domain and retain another
/// token, whose independently published pin must survive this unwind.
struct RetractPublishedPin {
    counter: *mut DomainCounter,
    armed: bool,
}

impl Drop for RetractPublishedPin {
    fn drop(&mut self) {
        if self.armed {
            DomainCounter::unpin(self.counter);
        }
    }
}

struct ActiveBump<'a>(&'a AtomicUsize);

impl Drop for ActiveBump<'_> {
    fn drop(&mut self) {
        let previous = self.0.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0);
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use super::{EpochDomain, increment_pin_count, publish_pin_or_panic_if_closed};
    use crate::registry::{Cadence, DomainId};

    #[test]
    fn pin_count_increment_accepts_boundary_and_rejects_wraparound() {
        assert_eq!(increment_pin_count(u32::MAX - 1), u32::MAX);
        assert!(
            catch_unwind(AssertUnwindSafe(|| increment_pin_count(u32::MAX))).is_err(),
            "a nested pin must panic before u32::MAX wraps to the zero-pin signal"
        );
    }

    #[test]
    fn nested_pin_retracts_to_prior_depth_when_close_wins() {
        let pin_count = AtomicU32::new(1);
        let closed = AtomicBool::new(true);

        let result = catch_unwind(AssertUnwindSafe(|| {
            publish_pin_or_panic_if_closed(&pin_count, &closed)
        }));

        assert!(result.is_err(), "a pin that observes closure must panic");
        assert_eq!(
            pin_count.load(Ordering::Acquire),
            1,
            "the failed nested pin must preserve the already-live outer pin"
        );
    }

    #[test]
    #[should_panic(expected = "exceeds domain slot count")]
    fn retire_reactor_rejects_out_of_range_index_in_every_build() {
        let domain = EpochDomain::new(DomainId(1), Cadence::Manual, 1);
        domain.install_slots(1);
        domain.retire_reactor(1);
    }
}
