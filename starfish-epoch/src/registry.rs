//! Dynamic epoch-domain registry and ownership handle.
//!
//! Key types:
//! - [`DomainId`] — unique identifier (0 = the built-in default domain)
//! - [`Cadence`] — epoch advancement policy (only `Manual` today)
//! - [`DomainHandle`] — RAII ownership of a dynamic domain; dropping it
//!   closes the domain, bulk-frees all pending garbage, and deregisters it
//! - `DomainRegistry` — append-only atomic segment registry of active domains
//!
//! The registry is **fully lock-free** (append-only atomic segment chain):
//! its touchpoints — `DomainHandle::drop`, coordinator-thread create and
//! teardown — are synchronous. A handle may be dropped from a reactor task,
//! where an OS mutex could block its worker and a cooperative lock cannot be
//! awaited from `Drop`.
//! Deregistration only publishes a slot state; slot strong references are
//! released solely at exclusive lifecycle points, so nothing a concurrent
//! reader can observe is ever freed under it. Create/destroy/shutdown are
//! rare and **never on the pin path** (tokens and guards hold the domain
//! `Arc` directly).
//!
//! Dynamic domains are scoped to one coordinator lifecycle: coordinator-wide
//! teardown closes any domain whose handle outlives the lifecycle; pinning a
//! closed domain panics, and dropping its handle afterwards is a clean
//! deregistration with no further effect.

use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use crate::destruction::ReclaimPanics;
use crate::domain::EpochDomain;
use crate::token::EpochToken;

/// Unique identifier of an epoch domain. Id 0 is the built-in default
/// domain; registry-assigned ids start at 1.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct DomainId(pub(crate) u32);

impl DomainId {
    pub(crate) const DEFAULT: DomainId = DomainId(0);
}

/// How a domain's epoch advances.
#[non_exhaustive]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Cadence {
    /// The application calls `try_bump` explicitly (via
    /// [`DomainHandle::try_bump`] or `Epoch::bump_epoch` for the default
    /// domain).
    #[default]
    Manual,
}

/// Slots per registry segment: 32 slots ≈ half a KiB per segment.
const REGISTRY_SEGMENT_CAPACITY: usize = 32;

/// Slot lifecycle states (`RegistrySlot::state`).
///
/// - `SLOT_LIVE`: domain registered, handle not yet dropped.
/// - `SLOT_RETIRED`: the handle finished its mid-lifecycle close **and
///   drain**; the slot's strong reference can be released at the next
///   exclusive point.
/// - `SLOT_ABANDONED`: a close winner could not drain because it observed live
///   pins (normally a panicking handle drop; defensively, possibly the
///   lifecycle sweep itself). No finisher exists — a later exclusive sweep
///   must claim the slot: drain if the pins are gone by then, or keep the
///   conservative leak.
const SLOT_LIVE: u8 = 0;
const SLOT_RETIRED: u8 = 1;
const SLOT_ABANDONED: u8 = 2;

pub(crate) struct RegistrySlot {
    /// `Arc::into_raw` of the registered domain; null = free (claimable).
    /// A non-null value is released only in exclusive contexts (the
    /// lifecycle-end sweep, registry drop), so concurrent readers may clone
    /// the `Arc` from it at any time without a use-after-free window.
    domain: AtomicPtr<EpochDomain>,
    /// See `SLOT_LIVE`/`SLOT_RETIRED`/`SLOT_ABANDONED`.
    pub(crate) state: AtomicU8,
}

impl RegistrySlot {
    const fn new() -> Self {
        RegistrySlot {
            domain: AtomicPtr::new(std::ptr::null_mut()),
            state: AtomicU8::new(SLOT_LIVE),
        }
    }
}

struct RegistrySegment {
    slots: [RegistrySlot; REGISTRY_SEGMENT_CAPACITY],
    next: AtomicPtr<RegistrySegment>,
}

impl RegistrySegment {
    fn new_boxed() -> Box<Self> {
        Box::new(RegistrySegment {
            slots: [const { RegistrySlot::new() }; REGISTRY_SEGMENT_CAPACITY],
            next: AtomicPtr::new(std::ptr::null_mut()),
        })
    }
}

/// Lock-free registry state, shared with `DomainHandle`s through
/// `Weak` references so a handle outliving the `Epoch` stays safe.
///
/// Fully atomic — **no locks**: registry touchpoints (`DomainHandle::drop`,
/// coordinator-thread create/teardown) are synchronous, including handle
/// drops from reactor tasks, where neither an OS mutex (blocks the worker)
/// nor a cooperative lock (needs an async task) fits. The design that makes
/// this sound:
/// the segment chain is append-only, deregistration only sets a `retired`
/// flag, and slot strong references are released exclusively at lifecycle
/// boundaries — so nothing a concurrent reader can observe is ever freed
/// under it.
pub(crate) struct RegistryShared {
    /// Append-only chain of slot segments. Segments are freed only in
    /// `Drop` (exclusive `&mut`).
    head: AtomicPtr<RegistrySegment>,
    /// Reactor count of the active coordinator lifecycle; 0 = none.
    reactor_count: AtomicUsize,
    /// Process-unique id of the active coordinator lifecycle; 0 = none.
    lifecycle_id: AtomicUsize,
    /// Monotonic id source (ids are not reused; id 0 is the default domain).
    next_id: AtomicU32,
}

// SAFETY: All shared state is atomic. Raw segment/domain pointers are
// published with release CAS/stores, read with acquire loads, and freed only
// under exclusive access (`Drop`) or at documented exclusive lifecycle
// points with no concurrent readers.
unsafe impl Send for RegistryShared {}
unsafe impl Sync for RegistryShared {}

impl RegistryShared {
    /// Walks every segment, applying `f` to each slot.
    fn for_each_slot(&self, mut f: impl FnMut(&RegistrySlot)) {
        let mut segment = self.head.load(Ordering::Acquire);
        while !segment.is_null() {
            // SAFETY: Segments are published before use and freed only in
            // Drop, which cannot run concurrently with a `&self` walker.
            let segment_ref = unsafe { &*segment };
            for slot in &segment_ref.slots {
                f(slot);
            }
            segment = segment_ref.next.load(Ordering::Acquire);
        }
    }

    /// Claims a free slot for `raw` (an `Arc::into_raw` strong reference),
    /// appending a new segment when the chain is full.
    fn claim_slot(&self, raw: *const EpochDomain) -> *const RegistrySlot {
        let mut link = &self.head;
        loop {
            let segment = link.load(Ordering::Acquire);
            if segment.is_null() {
                let candidate = Box::into_raw(RegistrySegment::new_boxed());
                match link.compare_exchange(
                    std::ptr::null_mut(),
                    candidate,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => continue,
                    Err(_) => {
                        // SAFETY: The candidate was never published; this
                        // thread still uniquely owns it.
                        unsafe { drop(Box::from_raw(candidate)) };
                        continue;
                    }
                }
            }

            // SAFETY: Published segments live until registry Drop.
            let segment_ref = unsafe { &*segment };
            for slot in &segment_ref.slots {
                if slot.domain.load(Ordering::Relaxed).is_null()
                    && slot
                        .domain
                        .compare_exchange(
                            std::ptr::null_mut(),
                            raw as *mut EpochDomain,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    return slot as *const RegistrySlot;
                }
            }
            link = &segment_ref.next;
        }
    }

    /// Releases one slot's strong reference and recycles the slot.
    ///
    /// # Safety
    ///
    /// Exclusive-context only (lifecycle-end sweep or Drop): no concurrent
    /// snapshot reader or slot-touching handle drop may exist for this slot.
    unsafe fn release_slot(slot: &RegistrySlot) {
        let raw = slot.domain.swap(std::ptr::null_mut(), Ordering::AcqRel);
        // Recycle the slot before releasing the Arc. If the last-Arc drop
        // propagates a user destructor panic, the exclusive sweep can still
        // continue without leaving a null domain in a stale state.
        slot.state.store(SLOT_LIVE, Ordering::Release);
        if !raw.is_null() {
            // SAFETY: `raw` came from Arc::into_raw at claim time and is
            // released exactly once, here.
            unsafe { drop(Arc::from_raw(raw)) };
        }
    }
}

impl Drop for RegistryShared {
    fn drop(&mut self) {
        // Exclusive access (&mut). Close every remaining domain, release its
        // strong reference, and free the segments. A `DomainHandle` that
        // outlives the registry sees `close()` already done and never touches
        // its (now freed) slot. This fallback intentionally does not invoke
        // user destroy callbacks: external `Arc<EpochDomain>` values can
        // outlive the registry, so this path cannot generally prove that it
        // owns every bag. Closing prevents new pins; pending bags are drained
        // by `Drop for EpochDomain` when the last surviving Arc is released.
        // If an Arc is leaked, callbacks are likewise conservatively leaked.
        let mut panics = ReclaimPanics::new();
        let mut segment = *self.head.get_mut();
        while !segment.is_null() {
            // SAFETY: Exclusive access; each segment was allocated by
            // claim_slot via Box::into_raw and is freed exactly once.
            unsafe {
                let boxed = Box::from_raw(segment);
                for slot in &boxed.slots {
                    let raw = slot.domain.load(Ordering::Relaxed);
                    if !raw.is_null() {
                        let domain = Arc::from_raw(raw);
                        domain.close();
                        panics.run(|| drop(domain));
                    }
                }
                segment = boxed.next.load(Ordering::Relaxed);
            }
        }
        panics.finish();
    }
}

pub(crate) struct DomainRegistry {
    shared: Arc<RegistryShared>,
}

impl DomainRegistry {
    pub(crate) fn new() -> Self {
        DomainRegistry {
            shared: Arc::new(RegistryShared {
                head: AtomicPtr::new(std::ptr::null_mut()),
                reactor_count: AtomicUsize::new(0),
                lifecycle_id: AtomicUsize::new(0),
                next_id: AtomicU32::new(0),
            }),
        }
    }

    pub(crate) fn set_lifecycle(&self, lifecycle: Option<(usize, usize)>) {
        let (reactor_count, lifecycle_id) = lifecycle.unwrap_or((0, 0));
        // Legal coordinator transitions are exclusive and always pass
        // through (0, 0). Publishing the count first makes every intermediate
        // state fail create_domain's nonzero-pair check: (new_count, 0) while
        // starting and (0, old_id) while stopping. create_domain is allowed
        // concurrently only while the active pair is stable, never with this
        // transition.
        self.shared
            .reactor_count
            .store(reactor_count, Ordering::SeqCst);
        self.shared
            .lifecycle_id
            .store(lifecycle_id, Ordering::SeqCst);
    }

    /// Creates and registers a new domain sized for the active lifecycle.
    ///
    /// # Panics
    ///
    /// Panics when no coordinator lifecycle is active. Calling this
    /// concurrently with `Coordinator::join_all` teardown is a lifecycle
    /// violation (unsynchronized against the teardown sweep).
    pub(crate) fn create_domain(&self, cadence: Cadence) -> DomainHandle {
        // set_lifecycle publishes only stable nonzero pairs and transitions
        // through (0, 0), storing the count first. Therefore these separate
        // SeqCst loads either observe the stable active pair or a pair with a
        // zero member that the assertion rejects. Concurrent lifecycle
        // transition is outside this method's contract.
        let reactor_count = self.shared.reactor_count.load(Ordering::SeqCst);
        let lifecycle_id = self.shared.lifecycle_id.load(Ordering::SeqCst);
        assert!(
            reactor_count != 0 && lifecycle_id != 0,
            "create_domain requires an active coordinator lifecycle"
        );

        // Fail permanently closed at exhaustion: fetch_update never advances
        // past the cap, so every later call keeps panicking instead of
        // wrapping (a wrap could mint DomainId(0), colliding with the
        // default domain).
        let previous = self
            .shared
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("domain id space exhausted");
        let id = previous + 1;

        let domain = Arc::new(EpochDomain::new(DomainId(id), cadence, lifecycle_id));
        domain.install_slots(reactor_count);
        let raw = Arc::into_raw(Arc::clone(&domain));
        let slot = self.shared.claim_slot(raw);

        DomainHandle {
            domain,
            registry: Arc::downgrade(&self.shared),
            slot,
        }
    }

    /// Snapshot of live domains owned by `lifecycle_id`, for per-reactor
    /// shutdown iteration. Filtering by the process-unique lifecycle stamp
    /// prevents a stale live slot from a concurrent prior-lifecycle handle
    /// drop being indexed with the new lifecycle's reactor namespace.
    ///
    /// Safe against concurrent handle drops: a dropper only changes slot
    /// state — slot strong references are never released while a reader can
    /// run, so cloning from the raw pointer cannot race a free.
    pub(crate) fn snapshot_for_lifecycle(&self, lifecycle_id: usize) -> Vec<Arc<EpochDomain>> {
        let mut domains = Vec::new();
        self.shared.for_each_slot(|slot| {
            let raw = slot.domain.load(Ordering::Acquire);
            if raw.is_null() || slot.state.load(Ordering::Acquire) != SLOT_LIVE {
                return;
            }
            // SAFETY: The slot's registry-held strong reference stays live
            // throughout this non-exclusive walk.
            if !unsafe { &*raw }.belongs_to_lifecycle(lifecycle_id) {
                return;
            }
            // SAFETY: `raw` is a live Arc::into_raw reference; the strong
            // count it represents is released only in exclusive contexts, so
            // it is non-zero for the duration of this call.
            unsafe {
                Arc::increment_strong_count(raw);
                domains.push(Arc::from_raw(raw));
            }
        });
        domains
    }

    /// Lifecycle-end sweep (coordinator `uninit`; exclusive: all reactor
    /// threads have joined).
    ///
    /// - Retired slots (their handle finished a mid-lifecycle close+drain):
    ///   release the strong reference, recycle the slot.
    /// - Live slots (handle outlived the lifecycle): win-or-skip via
    ///   `close()` — the winner drains every bag (garbage must not outlive
    ///   the lifecycle) and releases the slot (the surviving handle's later
    ///   drop sees `close()` already done and never touches the slot). If a
    ///   racing handle drop on an external thread won the close instead, it
    ///   is (or was) draining the bags itself; its slot is released at the
    ///   next exclusive point once its retired flag is up.
    ///
    /// The sweep **never frees counter or slot-array memory**: `try_bump`
    /// (and other read-side operations) are public and callable from any
    /// thread holding a shared `Arc<EpochDomain>`, so freeing that storage
    /// here could pull it out from under a concurrent reader. Draining bags
    /// is safe — readers never touch bags — while the memory itself is
    /// reclaimed only by `Drop for EpochDomain` when the last `Arc` goes
    /// (exclusive by definition).
    pub(crate) fn sweep_lifecycle_end(&self) {
        let mut panics = ReclaimPanics::new();
        self.shared.for_each_slot(|slot| {
            let raw = slot.domain.load(Ordering::Acquire);
            if raw.is_null() {
                return;
            }

            match slot.state.load(Ordering::Acquire) {
                SLOT_RETIRED => {
                    // SAFETY: Exclusive lifecycle point; the dropper
                    // published RETIRED with Release after finishing its
                    // drain.
                    panics.run(|| unsafe { RegistryShared::release_slot(slot) });
                }
                SLOT_ABANDONED => {
                    // A prior close winner could not drain because it saw
                    // live pins. No finisher exists, so this exclusive sweep
                    // claims the slot: if the pins are gone by now (reactors
                    // joined, tokens dropped), drain and release; a
                    // still-standing count (e.g. a forgotten token) keeps
                    // the conservative leak.
                    //
                    // SAFETY: `raw` stays valid (releases only happen on
                    // this thread at exclusive points); with zero pins and
                    // the domain closed, the bags have exactly one owner.
                    let domain = unsafe { &*raw };
                    if domain.has_no_pins() {
                        panics.run(|| unsafe { domain.drain_all_bags() });
                        panics.run(|| unsafe { RegistryShared::release_slot(slot) });
                    }
                }
                _ => {
                    // SAFETY: `raw` stays valid: releases happen only on
                    // this thread at exclusive points.
                    let domain = unsafe { &*raw };
                    if !domain.close() {
                        // We won the close. Joined reactors should imply zero
                        // pins, but enforce that prerequisite in all builds:
                        // a forgotten token must preserve the conservative
                        // leak rather than let teardown drain protected bags.
                        if domain.has_no_pins() {
                            // SAFETY: the domain is closed, the zero-pin scan
                            // proves exclusive ownership of every bag, and
                            // memory reclamation remains with the last Arc.
                            panics.run(|| unsafe { domain.drain_all_bags() });
                            panics.run(|| unsafe { RegistryShared::release_slot(slot) });
                        } else {
                            slot.state.store(SLOT_ABANDONED, Ordering::Release);
                        }
                    }
                    // else: a concurrent handle drop won and owns the
                    // drain; leave the slot for the next exclusive point.
                }
            }
        });
        panics.finish();
    }
}

/// Owns a dynamic [`EpochDomain`]'s lifetime.
///
/// Dropping the handle **closes** the domain: it requires a zero-pin scan,
/// runs every pending destroy fn and deferred deallocation on every
/// reactor's bags regardless of epoch, and deregisters the domain. The scan
/// panics and conservatively leaks when it observes either a live pin or the
/// provisional count of a racing pin that will fail after seeing the close.
/// The latter both-panic outcome is permitted by the pin-vs-close handshake;
/// it still prevents a pin and a clean close from both succeeding. Collections
/// or guards holding the domain `Arc` keep the memory alive, but any later pin
/// panics. If this drop encounters either nonzero-count case while the thread
/// is already unwinding, it preserves the abandoned-domain leak for the
/// lifecycle sweep without raising a second panic and aborting the process.
/// To guarantee a clean close after pins on other threads, callers must first
/// synchronize with those token drops (for example by joining the tasks or
/// threads); wall-clock completion without a happens-before edge is not a
/// zero-pin proof.
pub struct DomainHandle {
    domain: Arc<EpochDomain>,
    registry: Weak<RegistryShared>,
    /// This handle's registry slot. Only dereferenced under an upgraded
    /// `registry` Arc (the slot lives inside the registry's segments).
    slot: *const RegistrySlot,
}

// SAFETY: `domain` and `registry` are Send + Sync; `slot` is dereferenced
// only while an upgraded registry Arc keeps the segment chain alive, and the
// only mutation through it is an atomic store.
unsafe impl Send for DomainHandle {}
unsafe impl Sync for DomainHandle {}

impl DomainHandle {
    /// This domain's unique id.
    pub fn id(&self) -> DomainId {
        self.domain.id()
    }

    /// Shares the underlying domain (e.g. to build a `DomainGuard`).
    pub fn share(&self) -> Arc<EpochDomain> {
        Arc::clone(&self.domain)
    }

    /// Pins this domain on the current reactor.
    pub fn pin(&self) -> EpochToken {
        self.domain.pin()
    }

    /// Attempts to advance this domain's epoch by one.
    pub fn try_bump(&self) -> bool {
        self.domain.try_bump()
    }
}

/// Publishes `SLOT_ABANDONED` if the handle's drop unwinds between winning
/// the close and finishing its drain, so the exclusive lifecycle sweep can
/// distinguish "a dropper is (or was) mid-flight" from "the dropper panicked
/// and will never finish" and claim the cleanup itself.
struct AbandonOnUnwind {
    /// Keeps the slot's segment chain alive for the unwind store.
    shared: Option<Arc<RegistryShared>>,
    slot: *const RegistrySlot,
    armed: bool,
}

impl AbandonOnUnwind {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbandonOnUnwind {
    fn drop(&mut self) {
        if self.armed && self.shared.is_some() {
            // SAFETY: `slot` points into the segment chain kept alive by the
            // `shared` Arc this guard holds; `state` is atomic.
            unsafe { (*self.slot).state.store(SLOT_ABANDONED, Ordering::Release) };
        }
    }
}

impl Drop for DomainHandle {
    fn drop(&mut self) {
        if self.domain.close() {
            // Already closed by lifecycle teardown (or registry drop), which
            // owns — or already performed — the full cleanup including the
            // slot. Never touch the slot here: it may already be recycled.
            return;
        }

        // We won the close. The Dekker handshake (pins publish their count
        // with SeqCst before checking `closed`; we published `closed` with a
        // SeqCst swap before the scan below) guarantees a pin can never
        // coexist with a completed close.
        //
        // A non-zero count can be either a genuinely live pin or the
        // provisional publication of a racing pin that will observe `closed`
        // and retract. In both cases the assert panics and deliberately leaks
        // the domain for now (the registry keeps its strong reference), so
        // memory a live token might protect is never freed. The unwind guard
        // publishes ABANDONED so the next exclusive lifecycle sweep can drain
        // and release once the pins are provably gone — without it, the won
        // close would look like a dropper that is still mid-flight, and the
        // pending garbage would never drain.
        let mut unwind_guard = AbandonOnUnwind {
            shared: self.registry.upgrade(),
            slot: self.slot,
            armed: true,
        };

        if !self.domain.has_no_pins() {
            // A second panic from Drop while unwinding would abort the
            // process. The armed guard still publishes ABANDONED, allowing
            // the exclusive lifecycle sweep to drain once the live token is
            // gone, so returning here preserves the deliberate leak-first
            // safety policy without escalating an unrelated panic to abort.
            if std::thread::panicking() {
                return;
            }
            panic!(
                "cannot cleanly drop a DomainHandle while a domain pin is active or racing closure"
            );
        }

        // SAFETY: The domain is closed and the zero-pin scan above proves
        // exclusive access to every counter's bags.
        unsafe {
            self.domain.drain_all_bags();
        }
        unwind_guard.disarm();

        // Deregister: publish RETIRED so the next exclusive lifecycle point
        // releases the slot's strong reference. The guard's upgraded Arc
        // keeps the slot's segment alive across the store; if the upgrade
        // failed the registry is gone and already released every slot.
        if unwind_guard.shared.is_some() {
            // SAFETY: `slot` points into the segment chain kept alive by the
            // guard's Arc; `state` is atomic.
            unsafe { (*self.slot).state.store(SLOT_RETIRED, Ordering::Release) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::coordinator::{CooperativeInitializer, Coordinator};
    use starfish_reactor::reactor::Reactor;
    use std::sync::{Arc, Barrier};

    use crate::epoch::Epoch;
    use crate::registry::Cadence;
    use crate::{DomainId, EpochDomain};

    use super::{DomainRegistry, REGISTRY_SEGMENT_CAPACITY};

    /// Test wrapper keeping the Epoch shared with the test thread (mirrors
    /// the SharedEpoch pattern in crate::epoch::tests).
    struct SharedEpoch(Arc<Epoch>);

    impl CooperativeInitializer for SharedEpoch {
        fn init(&self, coordinator: &Coordinator) {
            <Epoch as CooperativeInitializer>::init(self.0.as_ref(), coordinator);
        }

        unsafe fn uninit(&self, coordinator: &Coordinator) {
            // SAFETY: Same coordinator-wide teardown guarantee as Epoch.
            unsafe {
                <Epoch as CooperativeInitializer>::uninit(self.0.as_ref(), coordinator);
            }
        }

        unsafe fn init_reactor(&self, reactor: &Reactor) {
            // SAFETY: Same owning-thread lifecycle guarantee as Epoch.
            unsafe {
                <Epoch as CooperativeInitializer>::init_reactor(self.0.as_ref(), reactor);
            }
        }

        unsafe fn uninit_reactor(&self, reactor: &Reactor) {
            // SAFETY: Same owning-thread lifecycle guarantee as Epoch.
            unsafe {
                <Epoch as CooperativeInitializer>::uninit_reactor(self.0.as_ref(), reactor);
            }
        }
    }

    #[test]
    fn dynamic_domain_create_pin_bump_and_destroy() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut u64) {
            // SAFETY: produced by Box::into_raw below; runs exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            assert_ne!(handle.id().0, 0, "registry ids start at 1");

            let token = handle.pin();
            assert_eq!(token.epoch_index(), 1);
            let node = Box::into_raw(Box::new(21_u64));
            // SAFETY: node is unlinked and destroyed only by `destroy`.
            unsafe { token.defer_destroy(node, destroy) };
            drop(token);

            assert!(handle.try_bump());
            drop(handle.pin()); // observe E+1
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 0);

            assert!(handle.try_bump());
            let token = handle.pin(); // observe E+2 -> reclaim
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
            drop(token);

            drop(handle); // clean close: zero pins, nothing pending
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dynamic_domain_repin_catches_up_and_reclaims() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut u64) {
            // SAFETY: produced by Box::into_raw below; runs exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        DESTROYED.store(0, Ordering::SeqCst);
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            let mut token = handle.pin();
            let node = Box::into_raw(Box::new(34_u64));
            // SAFETY: node is unlinked and destroyed only by `destroy`.
            unsafe { token.defer_destroy(node, destroy) };

            assert!(handle.try_bump());
            assert_eq!(token.repin(), 1);
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 0);

            assert!(handle.try_bump());
            assert_eq!(token.repin(), 2);
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);

            drop(token);
            drop(handle);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
    }

    struct DynamicStressNode {
        destroyed: Arc<AtomicUsize>,
    }

    unsafe fn destroy_dynamic_stress_node(node: *mut DynamicStressNode) {
        // SAFETY: Every node is produced by Box::into_raw in the stress test,
        // unlinked, and transferred exactly once to defer_destroy.
        let node = unsafe { Box::from_raw(node) };
        node.destroyed.fetch_add(1, Ordering::SeqCst);
    }

    fn schedule_dynamic_stress_node(
        domain: &Arc<EpochDomain>,
        scheduled: &AtomicUsize,
        destroyed: &Arc<AtomicUsize>,
    ) {
        let token = domain.pin();
        let node = Box::into_raw(Box::new(DynamicStressNode {
            destroyed: Arc::clone(destroyed),
        }));
        // SAFETY: node is an unlinked, uniquely owned Box allocation whose
        // ownership transfers exactly once to the destroy callback.
        unsafe { token.defer_destroy(node, destroy_dynamic_stress_node) };
        scheduled.fetch_add(1, Ordering::SeqCst);
    }

    /// Multiple reactors mutate disjoint bags in one dynamic domain while an
    /// external handle drop closes the domain. The forced live-pin overlap
    /// sends the drop through SLOT_ABANDONED; lifecycle teardown must then
    /// drain every scheduled callback exactly once.
    #[test]
    fn dynamic_domain_multi_reactor_teardown_stress_drains_once() {
        const REACTORS: usize = 2;
        const OPERATIONS_PER_REACTOR: usize = 64;

        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(REACTORS);

        let handle = epoch.create_domain_on(Cadence::Manual);
        let ready = Arc::new(AtomicUsize::new(0));
        let close_finished = Arc::new(AtomicBool::new(false));
        let scheduled = Arc::new(AtomicUsize::new(0));
        let destroyed = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..REACTORS)
            .map(|reactor_index| {
                let domain = handle.share();
                let ready = Arc::clone(&ready);
                let close_finished = Arc::clone(&close_finished);
                let scheduled = Arc::clone(&scheduled);
                let destroyed = Arc::clone(&destroyed);
                coordinator
                    .reactor_instance(reactor_index)
                    .spawn_external(async move {
                        for _ in 0..OPERATIONS_PER_REACTOR {
                            schedule_dynamic_stress_node(&domain, &scheduled, &destroyed);
                            let _ = domain.try_bump();
                            starfish_reactor::reactor::cooperative_yield().await;
                        }

                        // Hold one final pin while the external closer starts,
                        // forcing the conservative panic+abandon path while
                        // both reactors still own their disjoint bags.
                        let token = domain.pin();
                        let node_addr = Box::into_raw(Box::new(DynamicStressNode {
                            destroyed: Arc::clone(&destroyed),
                        })) as usize;
                        // SAFETY: same unique Box ownership transfer as above.
                        unsafe {
                            token.defer_destroy(
                                node_addr as *mut DynamicStressNode,
                                destroy_dynamic_stress_node,
                            )
                        };
                        scheduled.fetch_add(1, Ordering::SeqCst);
                        ready.fetch_add(1, Ordering::Release);
                        while !close_finished.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                        assert!(!domain.try_bump(), "a closing domain must not advance");
                        drop(token);
                    })
            })
            .collect();

        let close_finished_on_thread = Arc::clone(&close_finished);
        let ready_on_thread = Arc::clone(&ready);
        let closer = std::thread::spawn(move || {
            while ready_on_thread.load(Ordering::Acquire) != REACTORS {
                std::thread::yield_now();
            }
            let panicked = catch_unwind(AssertUnwindSafe(|| drop(handle))).is_err();
            close_finished_on_thread.store(true, Ordering::Release);
            panicked
        });
        assert!(
            closer.join().expect("closer thread must return"),
            "the forced live-pin close must take the conservative panic path"
        );

        coordinator.join_all().unwrap();
        for task in tasks {
            task.unwrap_result();
        }
        let expected = REACTORS * (OPERATIONS_PER_REACTOR + 1);
        assert_eq!(scheduled.load(Ordering::SeqCst), expected);
        assert_eq!(
            destroyed.load(Ordering::SeqCst),
            expected,
            "teardown must invoke every dynamic-domain callback exactly once"
        );
    }

    /// A held pin in domain A blocks only A's advancement — B and the
    /// default domain bump freely.
    #[test]
    fn cross_domain_independence() {
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let a = Epoch::create_domain(Cadence::Manual);
            let b = Epoch::create_domain(Cadence::Manual);

            let token_a = a.pin(); // A pinned at epoch 1
            assert!(a.try_bump(), "first advance sees every joined reactor at 1");
            assert!(
                !a.try_bump(),
                "the reactor pinned at 1 must block A's second advance"
            );

            // B advances freely while A is pinned.
            drop(b.pin());
            assert!(b.try_bump());
            drop(b.pin());
            assert!(b.try_bump());

            // So does the default domain.
            drop(Epoch::pin());
            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert!(Epoch::bump_epoch());

            assert!(!a.try_bump(), "A is still blocked by its live pin");
            drop(token_a);
            drop(a.pin()); // observe A's epoch 2
            assert!(a.try_bump());
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }

    /// Reactors that never touch a domain have null slots and do not
    /// constrain its advancement.
    #[test]
    fn lazy_join_leaves_non_participants_out() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut u64) {
            // SAFETY: produced by Box::into_raw below; runs exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(2);

        // Reactor 1 never joins the domain; everything happens on reactor 0.
        let result = coordinator.reactor_instance(0).spawn_external(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            let token = handle.pin();
            let node = Box::into_raw(Box::new(23_u64));
            // SAFETY: node is unlinked and destroyed only by `destroy`.
            unsafe { token.defer_destroy(node, destroy) };
            drop(token);

            assert!(
                handle.try_bump(),
                "reactor 1's null slot must not block advancement"
            );
            drop(handle.pin());
            assert!(handle.try_bump());
            drop(handle.pin());
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
            drop(handle);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }

    /// A reactor joining a domain late starts at the domain's current epoch,
    /// not at 1.
    #[test]
    fn dynamic_join_starts_at_current_domain_epoch() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let handle = epoch.create_domain_on(Cadence::Manual);
        let domain_r0 = handle.share();
        let domain_r1 = handle.share();

        let advanced = coordinator.reactor_instance(0).spawn_external(async move {
            drop(domain_r0.pin()); // join at epoch 1
            assert!(domain_r0.try_bump()); // -> 2
            drop(domain_r0.pin()); // observe 2
            assert!(domain_r0.try_bump()); // -> 3
        });
        advanced.unwrap_result();

        let late_joiner = coordinator.reactor_instance(1).spawn_external(async move {
            let token = domain_r1.pin(); // first join on reactor 1
            assert_eq!(
                token.epoch_index(),
                3,
                "late join must start at the domain's current epoch"
            );
        });
        late_joiner.unwrap_result();

        drop(handle);
        coordinator.join_all().unwrap();
    }

    /// Dropping a DomainHandle while a token is pinned panics and leaks the
    /// domain instead of freeing protected memory — and the panicked
    /// (abandoned) close is claimed by the lifecycle-end sweep, which drains
    /// the pending destructors exactly once when the pins are gone.
    #[test]
    fn handle_drop_with_live_pin_panics_and_sweep_drains_abandoned_close() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut u64) {
            // SAFETY: produced by Box::into_raw below; runs exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            let token = handle.pin();
            let node = Box::into_raw(Box::new(43_u64));
            // SAFETY: node is unlinked and destroyed only by `destroy`.
            unsafe { token.defer_destroy(node, destroy) };

            let dropped = catch_unwind(AssertUnwindSafe(move || drop(handle)));
            assert!(
                dropped.is_err(),
                "handle drop with a live pin must panic (and leak the domain)"
            );
            assert_eq!(
                DESTROYED.load(Ordering::SeqCst),
                0,
                "a panicked close must not have drained anything"
            );
            drop(token);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "the lifecycle sweep must claim the abandoned close and drain exactly once"
        );
    }

    /// Pinning a domain after its handle dropped (clean close) panics.
    #[test]
    fn pin_after_close_panics() {
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            let shared = handle.share();
            drop(handle.pin());
            drop(handle); // clean close

            let pinned = catch_unwind(AssertUnwindSafe(|| shared.pin()));
            assert!(pinned.is_err(), "pin after close must panic");
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }

    /// The SeqCst pin-vs-close handshake must never allow a first lazy-join
    /// pin and a clean close to both succeed across the same forced overlap.
    /// Every fresh domain starts with a null counter slot, so each attempt
    /// exercises counter publication as well as pin-count publication.
    #[test]
    fn first_lazy_join_pin_racing_handle_drop_never_allows_both_to_succeed() {
        const ATTEMPTS: usize = 128;

        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        for attempt in 0..ATTEMPTS {
            let handle = epoch.create_domain_on(Cadence::Manual);
            let domain = handle.share();
            let start = Arc::new(Barrier::new(2));
            let finish = Arc::new(Barrier::new(2));
            let pin_succeeded = Arc::new(AtomicBool::new(false));

            let pin_result = {
                let start = Arc::clone(&start);
                let finish = Arc::clone(&finish);
                let pin_succeeded = Arc::clone(&pin_succeeded);
                coordinator.reactor_instance(0).spawn_external(async move {
                    start.wait();
                    let pin = catch_unwind(AssertUnwindSafe(|| domain.pin()));
                    // Keep a successful token alive until the closer has
                    // completed its zero-pin scan.
                    finish.wait();
                    pin_succeeded.store(pin.is_ok(), Ordering::Release);
                })
            };

            start.wait();
            let close_succeeded = catch_unwind(AssertUnwindSafe(|| drop(handle))).is_ok();
            finish.wait();
            pin_result.unwrap_result();
            let pin_succeeded = pin_succeeded.load(Ordering::Acquire);

            assert!(
                !(pin_succeeded && close_succeeded),
                "attempt {attempt}: pin and clean close must not both succeed"
            );
        }

        coordinator.join_all().unwrap();
    }

    /// Dropping a live-pin handle while another panic is already unwinding
    /// must preserve the abandoned-domain leak without causing a second panic
    /// (which would abort the entire process).
    #[test]
    fn live_pin_handle_drop_during_unwind_does_not_double_panic() {
        struct HandleAndToken {
            // Fields drop in declaration order: the handle observes the token
            // still pinned while the primary panic is unwinding.
            _handle: super::DomainHandle,
            _token: crate::token::EpochToken,
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let unwind = catch_unwind(AssertUnwindSafe(|| {
                let handle = Epoch::create_domain(Cadence::Manual);
                let token = handle.pin();
                let _owned = HandleAndToken {
                    _handle: handle,
                    _token: token,
                };
                panic!("primary panic");
            }));
            assert!(unwind.is_err());
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }

    /// A reactor index is meaningful only within its coordinator lifecycle.
    /// Two live coordinators both have a reactor 0, so a foreign domain must
    /// reject the lifecycle mismatch before either reactor can touch the
    /// other's owner-local counter bags.
    #[test]
    fn cross_lifecycle_pin_is_rejected_before_counter_access() {
        let epoch_a = Arc::new(Epoch::new());
        let mut coordinator_a = Coordinator::new();
        coordinator_a.register_initializer(SharedEpoch(Arc::clone(&epoch_a)));
        coordinator_a.initialize(1);

        let handle = epoch_a.create_domain_on(Cadence::Manual);
        let foreign_domain = handle.share();
        let rejected = Arc::new(AtomicBool::new(false));

        let rejected_on_thread = Arc::clone(&rejected);
        std::thread::spawn(move || {
            let epoch_b = Arc::new(Epoch::new());
            let mut coordinator_b = Coordinator::new();
            coordinator_b.register_initializer(SharedEpoch(epoch_b));
            coordinator_b.initialize(1);

            let result = coordinator_b
                .reactor_instance(0)
                .spawn_external(async move {
                    rejected_on_thread.store(
                        catch_unwind(AssertUnwindSafe(|| foreign_domain.pin())).is_err(),
                        Ordering::Release,
                    );
                });
            coordinator_b.join_all().unwrap();
            result.unwrap_result()
        })
        .join()
        .expect("secondary coordinator thread must not panic");

        assert!(
            rejected.load(Ordering::Acquire),
            "cross-lifecycle domain pin must be rejected"
        );
        drop(handle);
        coordinator_a.join_all().unwrap();
    }

    #[test]
    #[should_panic(expected = "active coordinator lifecycle")]
    fn create_domain_without_lifecycle_panics() {
        let epoch = Epoch::new();
        let _ = epoch.create_domain_on(Cadence::Manual);
    }

    #[test]
    fn domain_id_allocator_uses_final_nonzero_id_then_stays_exhausted() {
        let registry = DomainRegistry::new();
        registry.set_lifecycle(Some((1, 101)));
        registry
            .shared
            .next_id
            .store(u32::MAX - 1, Ordering::Relaxed);

        let final_handle = registry.create_domain(Cadence::Manual);
        assert_eq!(final_handle.id(), DomainId(u32::MAX));
        assert_eq!(registry.shared.next_id.load(Ordering::Relaxed), u32::MAX);

        let exhausted = catch_unwind(AssertUnwindSafe(|| {
            let _ = registry.create_domain(Cadence::Manual);
        }));
        assert!(
            exhausted.is_err(),
            "allocation after DomainId::MAX must fail"
        );
        assert_eq!(
            registry.shared.next_id.load(Ordering::Relaxed),
            u32::MAX,
            "exhaustion must not wrap the allocator"
        );

        drop(final_handle);
    }

    struct TeardownCreateProbe {
        epoch: Arc<Epoch>,
        rejected: Arc<AtomicBool>,
    }

    unsafe fn probe_create_during_teardown(node: *mut TeardownCreateProbe) {
        // SAFETY: produced by Box::into_raw in the regression below and
        // transferred exactly once to this destroy callback.
        let probe = unsafe { Box::from_raw(node) };
        let rejected = catch_unwind(AssertUnwindSafe(|| {
            drop(probe.epoch.create_domain_on(Cadence::Manual));
        }))
        .is_err();
        probe.rejected.store(rejected, Ordering::Release);
    }

    #[test]
    fn lifecycle_teardown_disables_creation_before_sweep_callbacks() {
        let epoch = Arc::new(Epoch::new());
        let rejected = Arc::new(AtomicBool::new(false));
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let handle = epoch.create_domain_on(Cadence::Manual);
        let domain = handle.share();
        let probe_addr = Box::into_raw(Box::new(TeardownCreateProbe {
            epoch: Arc::clone(&epoch),
            rejected: Arc::clone(&rejected),
        })) as usize;
        let result = coordinator.reactor_instance(0).spawn_external(async move {
            let token = domain.pin();
            // SAFETY: `probe_addr` is the unchanged address produced by
            // Box::into_raw above. Ownership transfers to the destroy callback.
            let probe = probe_addr as *mut TeardownCreateProbe;
            // SAFETY: probe is unlinked test-owned memory transferred exactly
            // once to the teardown callback.
            unsafe { token.defer_destroy(probe, probe_create_during_teardown) };
            drop(token);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert!(
            rejected.load(Ordering::Acquire),
            "domain creation must fail before lifecycle-end callbacks run"
        );
        drop(handle);
    }

    #[test]
    #[should_panic(expected = "Epoch TLS is not initialized")]
    fn tls_create_domain_off_reactor_panics() {
        let _ = Epoch::create_domain(Cadence::Manual);
    }

    #[test]
    fn domain_pin_off_reactor_panics() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let handle = epoch.create_domain_on(Cadence::Manual);
        let domain = handle.share();
        let panicked =
            std::thread::spawn(move || catch_unwind(AssertUnwindSafe(|| domain.pin())).is_err())
                .join()
                .expect("off-reactor probe thread must not panic outside catch_unwind");
        assert!(panicked, "dynamic-domain pinning requires reactor TLS");

        drop(handle);
        coordinator.join_all().unwrap();
    }

    /// Concurrent creators must safely contend for slots and for the CAS
    /// that appends each segment. Keeping every handle live until all workers
    /// finish forces the registry beyond its first segment.
    #[test]
    fn concurrent_domain_creation_forces_registry_segment_growth() {
        const THREADS: usize = 8;
        const DOMAINS_PER_THREAD: usize = REGISTRY_SEGMENT_CAPACITY;
        const TOTAL_DOMAINS: usize = THREADS * DOMAINS_PER_THREAD;

        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let start = Arc::new(Barrier::new(THREADS));
        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let epoch = Arc::clone(&epoch);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    (0..DOMAINS_PER_THREAD)
                        .map(|_| epoch.create_domain_on(Cadence::Manual))
                        .collect::<Vec<_>>()
                })
            })
            .collect();

        let handles: Vec<_> = workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("domain creator must not panic"))
            .collect();
        assert_eq!(handles.len(), TOTAL_DOMAINS);
        assert_eq!(
            handles
                .iter()
                .map(|handle| handle.id())
                .collect::<HashSet<_>>()
                .len(),
            TOTAL_DOMAINS,
            "concurrent creators must receive unique domain ids"
        );

        let mut segment_count = 0;
        let mut segment = epoch.registry.shared.head.load(Ordering::Acquire);
        while !segment.is_null() {
            segment_count += 1;
            // SAFETY: Registry segments are append-only and the live `epoch`
            // keeps the registry alive for this read-only traversal.
            segment = unsafe { (*segment).next.load(Ordering::Acquire) };
        }
        assert_eq!(
            segment_count,
            TOTAL_DOMAINS / REGISTRY_SEGMENT_CAPACITY,
            "live domains must force allocation of every required segment"
        );

        drop(handles);
        coordinator.join_all().unwrap();
    }

    /// Per-reactor teardown must ignore a still-live registry slot from a
    /// different coordinator lifecycle, even before its concurrent dropper
    /// has published RETIRED.
    #[test]
    fn lifecycle_snapshot_excludes_live_foreign_domains() {
        let registry = DomainRegistry::new();
        registry.set_lifecycle(Some((1, 101)));
        let handle = registry.create_domain(Cadence::Manual);

        registry.set_lifecycle(None);
        registry.set_lifecycle(Some((2, 202)));
        assert!(registry.snapshot_for_lifecycle(202).is_empty());
        assert_eq!(registry.snapshot_for_lifecycle(101).len(), 1);

        drop(handle);
    }

    /// A close racing an epoch bump must wait for any bump that registered
    /// first; once close returns, no overlapping or later CAS may change the
    /// epoch.
    #[test]
    fn try_bump_racing_close_cannot_advance_after_close_returns() {
        const ATTEMPTS: usize = 128;

        for attempt in 0..ATTEMPTS {
            let domain = Arc::new(EpochDomain::new(
                DomainId(attempt as u32 + 1),
                Cadence::Manual,
                1,
            ));
            domain.install_slots(1);
            let start = Arc::new(Barrier::new(2));
            let bumper = {
                let domain = Arc::clone(&domain);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    domain.try_bump()
                })
            };

            start.wait();
            assert!(!domain.close(), "attempt {attempt}: first close must win");
            let epoch_at_close = domain.current_epoch_index.load(Ordering::SeqCst);
            let _ = bumper.join().unwrap();
            assert_eq!(
                domain.current_epoch_index.load(Ordering::SeqCst),
                epoch_at_close,
                "attempt {attempt}: epoch changed after close returned"
            );
            assert!(!domain.try_bump());
        }
    }

    /// Regression (review finding): `try_bump` from an external thread
    /// holding a shared Arc must never scan freed storage while coordinator
    /// teardown closes the domain — the lifecycle sweep drains bags but
    /// leaves counter/slot memory to the last Arc's Drop. Run under
    /// ASan/MallocScribble to catch regressions; deterministically, the
    /// domain must read as closed afterwards.
    #[test]
    fn try_bump_racing_lifecycle_teardown_is_safe() {
        use std::sync::atomic::AtomicBool;

        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let handle = epoch.create_domain_on(Cadence::Manual);
        let shared = handle.share();
        let joined = {
            let domain = handle.share();
            coordinator.reactor_instance(0).spawn_external(async move {
                // Join + leave some pending garbage so the sweep has work.
                let token = domain.pin();
                let node = Box::into_raw(Box::new(41_u64));
                unsafe fn destroy(node: *mut u64) {
                    // SAFETY: produced by Box::into_raw; runs exactly once.
                    unsafe { drop(Box::from_raw(node)) };
                }
                // SAFETY: node is unlinked and destroyed only by `destroy`.
                unsafe { token.defer_destroy(node, destroy) };
                drop(token);
            })
        };
        joined.unwrap_result();

        // External thread hammers the public read-side API while teardown
        // runs concurrently on this thread.
        let stop = Arc::new(AtomicBool::new(false));
        let bumper = {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut bumps = 0_u64;
                while !stop.load(Ordering::Relaxed) {
                    if shared.try_bump() {
                        bumps += 1;
                    }
                }
                bumps
            })
        };

        coordinator.join_all().unwrap();

        stop.store(true, Ordering::Relaxed);
        bumper.join().unwrap();

        assert!(
            !shared.try_bump(),
            "a domain closed by lifecycle teardown must never advance again"
        );
        drop(handle); // close() already done by the sweep: clean no-op drop
    }

    /// A handle outliving its coordinator lifecycle: teardown closes the
    /// domain and drains its pending destructors; dropping the handle later
    /// is a clean no-op; the Epoch remains reusable with a different reactor
    /// count.
    #[test]
    fn handle_outliving_lifecycle_is_closed_and_drained() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut u64) {
            // SAFETY: produced by Box::into_raw below; runs exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let handle = epoch.create_domain_on(Cadence::Manual);
        let domain = handle.share();
        let worker = coordinator.reactor_instance(0).spawn_external(async move {
            let token = domain.pin();
            let node = Box::into_raw(Box::new(31_u64));
            // SAFETY: node is unlinked and destroyed only by `destroy`.
            unsafe { token.defer_destroy(node, destroy) };
            drop(token);
            // The epoch never advances: the destructor stays pending.
        });
        worker.unwrap_result();

        coordinator.join_all().unwrap();
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "coordinator teardown must drain a surviving domain's destructors"
        );
        assert!(
            !handle.try_bump(),
            "a domain closed by lifecycle teardown must not advance"
        );
        drop(handle); // clean deregistration, nothing further to free

        // The Epoch is reusable afterwards, with a different reactor count.
        coordinator.initialize(2);
        let handle = epoch.create_domain_on(Cadence::Manual);
        let domain = handle.share();
        let reused = coordinator.reactor_instance(1).spawn_external(async move {
            assert_eq!(domain.pin().epoch_index(), 1);
        });
        reused.unwrap_result();
        drop(handle);
        coordinator.join_all().unwrap();
    }

    /// Per-reactor shutdown retires every joined domain counter without
    /// touching non-joined slots, and teardown drains all reactors' pending
    /// destructors exactly once.
    #[test]
    fn reactor_shutdown_retires_all_joined_domains() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut u64) {
            // SAFETY: produced by Box::into_raw below; runs exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let handle = epoch.create_domain_on(Cadence::Manual);
        for reactor_index in 0..2 {
            let domain = handle.share();
            let joined = coordinator
                .reactor_instance(reactor_index)
                .spawn_external(async move {
                    let token = domain.pin();
                    let node = Box::into_raw(Box::new(37_u64));
                    // SAFETY: node is unlinked and destroyed only by `destroy`.
                    unsafe { token.defer_destroy(node, destroy) };
                    drop(token);
                });
            joined.unwrap_result();
        }

        coordinator.join_all().unwrap();
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            2,
            "both reactors' pending destructors must drain exactly once each"
        );
        drop(handle);
    }

    /// `EpochToken::defer_delete` targets the token's own domain, not the
    /// default domain.
    #[test]
    fn token_defer_delete_targets_token_domain() {
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            let shared = handle.share();

            let token = handle.pin();
            let deferred = Box::into_raw(Box::new([0_u64; 2]));
            // SAFETY: `[u64; 2]` has no Drop glue and the allocation is
            // transferred exactly once to epoch reclamation while pinned.
            unsafe {
                token.defer_delete(deferred);
            }

            // The garbage sits in the DYNAMIC domain's epoch-1 bag …
            let domain_counter = shared.counter_slots().slots[0].load(Ordering::Acquire);
            // SAFETY: owner-thread probe of a published counter's bag head.
            unsafe {
                assert!(
                    !(*domain_counter).generations.bags[1].head.is_null(),
                    "intrusive garbage must be queued in the token's domain"
                );
                let default_counter = crate::epoch::default_counter_ptr();
                assert!(
                    (*default_counter).generations.bags[1].head.is_null(),
                    "the default domain must not receive the garbage"
                );
            }
            drop(token);

            // … and two advances of that domain reclaim it.
            assert!(handle.try_bump());
            drop(handle.pin());
            assert!(handle.try_bump());
            drop(handle.pin());
            // SAFETY: owner-thread probe; ASan would catch a double free.
            unsafe {
                assert!(
                    (*domain_counter).generations.bags[1].head.is_null(),
                    "domain advances must reclaim the domain's own bag"
                );
            }
            drop(handle);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }
}
