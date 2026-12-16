//! The default epoch domain and its Coordinator/Reactor lifecycle wiring.
//!
//! Uses a **3-state epoch model**: garbage tagged at epoch E is safe to
//! reclaim once the domain epoch reaches E+2, because advancing from E+1
//! to E+2 requires all reactors to have observed E+1 (meaning no reactor
//! can still hold references from epoch E).
//!
//! Key types:
//! - [`Epoch`] — thin wrapper around the built-in **default domain**
//!   (`crate::domain::EpochDomain`); its static API (`pin`, `bump_epoch`,
//!   `local_epoch`, `deferred_delete`) resolves that domain via reactor TLS
//! - [`EpochToken`] (alias [`EpochGuard`]) — RAII pin token, in `crate::token`
//! - `EpochDomain` / `DomainCounter` — the domain machinery, in
//!   `crate::domain`
//!
//! This module also owns the reactor TLS cells (`EPOCH_INSTANCE`,
//! `DEFAULT_COUNTER_INSTANCE`, `REACTOR_INDEX`, `EPOCH_LIFECYCLE_ID`) and the
//! `CooperativeInitializer` implementation that installs them.
//!
//! Deferred allocations are stored in intrusive linked lists that reuse the
//! freed object's own memory for bookkeeping (zero extra allocations); the
//! list types and the epoch ring math live in `crate::deferred`.
//! `deferred_delete` defers only memory deallocation — the caller must drop
//! the value before scheduling.
//!
//! Per-reactor counter slots stay allocated and published while sibling
//! reactors drain during shutdown. Retirement is tracked out of band so dead
//! reactors no longer constrain epoch advancement. The active epoch ring uses
//! `0..=u32::MAX - 1`; its length is divisible by three, preserving garbage-bag
//! rotation across wraparound. Only coordinator-wide teardown,
//! after every reactor thread and value is gone, reclaims counters and their
//! slot array. The slot array is recreated for each coordinator lifecycle, so
//! one [`Epoch`] value can be reused with a different reactor count.

use std::alloc::Layout;
use std::cell::{Cell, UnsafeCell};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use starfish_reactor::coordinator::{CooperativeInitializer, Coordinator};
use starfish_reactor::reactor::Reactor;

use crate::destruction::ReclaimPanics;
use crate::domain::{DomainCounter, EpochDomain};
use crate::registry::{Cadence, DomainHandle, DomainId, DomainRegistry};

pub use crate::token::{EpochGuard, EpochToken};

/// The pre-domain global epoch, now a thin wrapper around a single built-in
/// **default domain** plus the dynamic-domain registry. The static API
/// (`pin`, `bump_epoch`, `local_epoch`, `deferred_delete`) operates on the
/// default domain via reactor TLS; dynamic domains are created with
/// [`Epoch::create_domain`] and used through their [`DomainHandle`].
pub struct Epoch {
    pub(crate) default_domain: Arc<EpochDomain>,
    pub(crate) registry: DomainRegistry,
    /// Process-unique id of the currently installed coordinator lifecycle.
    /// Zero means this initializer is inactive.
    active_lifecycle_id: AtomicUsize,
}

/// Identity captured when a default-target [`DomainGuard`](crate::DomainGuard)
/// first pins. The default-domain allocation is reusable, so its `Arc`
/// identity alone is not enough to distinguish sequential coordinator
/// lifecycles installed on the same [`Epoch`] value.
pub(crate) struct DefaultDomainBinding {
    domain: Arc<EpochDomain>,
    lifecycle_id: usize,
}

impl DefaultDomainBinding {
    pub(crate) fn domain_id(&self) -> DomainId {
        self.domain.id()
    }
}

/// Process-wide lifecycle ids prevent reactor-index collisions across two
/// simultaneously live coordinators from aliasing owner-local domain bags.
static NEXT_EPOCH_LIFECYCLE_ID: AtomicUsize = AtomicUsize::new(0);

fn allocate_lifecycle_id() -> usize {
    let previous = NEXT_EPOCH_LIFECYCLE_ID
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            (value < usize::MAX).then_some(value + 1)
        })
        .expect("epoch coordinator lifecycle id space exhausted");
    previous + 1
}

impl Epoch {
    pub fn new() -> Self {
        Epoch {
            default_domain: Arc::new(EpochDomain::new(DomainId::DEFAULT, Cadence::Manual, 0)),
            registry: DomainRegistry::new(),
            active_lifecycle_id: AtomicUsize::new(0),
        }
    }

    /// Creates a dynamic epoch domain in the active coordinator lifecycle,
    /// resolved through reactor TLS. Must be called on a reactor thread; use
    /// [`Epoch::create_domain_on`] when an [`Epoch`] reference is available.
    pub fn create_domain(cadence: Cadence) -> DomainHandle {
        Self::with_instance(|epoch| epoch.create_domain_on(cadence))
    }

    /// Creates a dynamic epoch domain in the active coordinator lifecycle.
    /// This method may be called concurrently from any thread while that
    /// lifecycle remains active.
    ///
    /// # Panics
    ///
    /// Panics when no coordinator lifecycle is active (the domain's counter
    /// slots are sized to the lifecycle's reactor count). Calling it
    /// concurrently with coordinator teardown is a lifecycle violation.
    pub fn create_domain_on(&self, cadence: Cadence) -> DomainHandle {
        self.registry.create_domain(cadence)
    }

    // Pins the current epoch of the default domain (epoch in use).
    //
    pub fn pin() -> EpochGuard {
        let counter = default_counter_ptr();
        Self::with_instance(|epoch| DomainCounter::pin(counter, &epoch.default_domain))
    }

    /// Captures the active coordinator lifecycle's default-domain identity
    /// for an internal domain-aware guard.
    pub(crate) fn bind_default_domain() -> DefaultDomainBinding {
        Self::with_instance(|epoch| {
            let lifecycle_id = EPOCH_LIFECYCLE_ID.with(|cell| cell.get());
            assert_ne!(
                lifecycle_id, 0,
                "DomainGuard cannot bind outside an active coordinator lifecycle"
            );
            assert_eq!(
                lifecycle_id,
                epoch.active_lifecycle_id.load(Ordering::SeqCst),
                "DomainGuard reactor TLS does not match the active Epoch lifecycle"
            );
            DefaultDomainBinding {
                domain: Arc::clone(&epoch.default_domain),
                lifecycle_id,
            }
        })
    }

    /// Pins a previously bound default domain on the current reactor.
    ///
    /// The identity check happens before the counter is dereferenced, so a
    /// collection whose default guard was bound in another coordinator
    /// lifecycle fails closed before traversing any of its pointers.
    pub(crate) fn pin_bound_default(binding: &DefaultDomainBinding) -> EpochGuard {
        Self::with_instance(|epoch| {
            let lifecycle_id = EPOCH_LIFECYCLE_ID.with(|cell| cell.get());
            assert!(
                Arc::ptr_eq(&binding.domain, &epoch.default_domain)
                    && binding.lifecycle_id == lifecycle_id,
                "DomainGuard default target belongs to a different coordinator lifecycle"
            );
            DomainCounter::pin(default_counter_ptr(), &binding.domain)
        })
    }

    // Returns the local default-domain epoch observed by the current reactor.
    //
    pub fn local_epoch() -> u32 {
        DomainCounter::local_epoch(default_counter_ptr())
    }

    // Attempts to advance the default domain's epoch by one.
    //
    // Succeeds only when all live reactors have observed the current epoch.
    //
    pub fn bump_epoch() -> bool {
        Self::with_instance(|epoch| epoch.default_domain.try_bump())
    }

    pub(crate) fn with_instance<R>(f: impl FnOnce(&Self) -> R) -> R {
        // SAFETY: Single-threaded access to the thread-local cell. Pointer
        // validity is checked below before it is dereferenced.
        let epoch_ptr = EPOCH_INSTANCE.with(|s| unsafe { *s.get() });
        assert!(!epoch_ptr.is_null(), "Epoch TLS is not initialized");

        // SAFETY: init_reactor installs this pointer before user tasks run,
        // per-reactor teardown clears it after the reactor drain, and global
        // teardown cannot destroy the Epoch while this thread is active. The
        // reference cannot escape the closure.
        unsafe { f(&*epoch_ptr) }
    }

    pub(super) fn set_local_instance(&self) {
        EPOCH_INSTANCE.with(|s| {
            // SAFETY: Single-threaded access to the thread-local cell.
            unsafe {
                *s.get() = self;
            };
        });
    }

    pub(super) fn reset_local_instance() {
        EPOCH_INSTANCE.with(|s| {
            // SAFETY: Single-threaded access to the thread-local cell.
            unsafe {
                *s.get() = ptr::null_mut();
            };
        });
    }

    /// Schedules a deferred deallocation for a previously-dropped object.
    ///
    /// This function defers only memory deallocation. The caller drops the value
    /// synchronously before calling it. The allocation is tagged with the owning
    /// reactor's currently observed local epoch.
    ///
    /// # Safety
    ///
    /// - `object` must be a non-null pointer to a valid heap allocation
    ///   (allocated via the global allocator, i.e., `EpochAlloc`).
    /// - The value must have already been dropped (`drop_in_place` or equivalent).
    /// - `T` must not be a zero-sized type (ZSTs are not heap-allocated by `Box`).
    /// - The caller must hold an active epoch pin (`Epoch::pin()`).
    ///
    /// # Panics
    ///
    /// Panics before touching `object` when `T` is zero-sized or its layout's
    /// size or alignment cannot be represented by the intrusive list's `u32`
    /// fields.
    ///
    pub unsafe fn deferred_delete<T>(object: *mut T) {
        let layout = Layout::new::<T>();
        assert!(
            layout.size() > 0,
            "deferred_delete: ZSTs have no allocation to defer"
        );
        let counter = default_counter_ptr();
        // SAFETY: Only the owning reactor accesses pin_count and generations.
        // Cross-thread readers borrow only the disjoint local_epoch atomic.
        unsafe {
            let pin_count = &*ptr::addr_of!((*counter).pin_count);
            debug_assert!(
                pin_count.load(Ordering::Relaxed) > 0,
                "deferred_delete called without an active epoch pin"
            );
            let local_epoch = &*ptr::addr_of!((*counter).local_epoch);
            let epoch = local_epoch.load(Ordering::Relaxed);
            let generations = &mut *ptr::addr_of_mut!((*counter).generations);
            generations.defer(epoch, object as *mut u8, layout);
        }
    }
}

impl CooperativeInitializer for Epoch {
    // Initialize Epoch Framework.
    //
    fn init(&self, coordinator: &Coordinator) {
        let lifecycle_id = allocate_lifecycle_id();
        // Install the reusable default-domain storage first. If a stale slot
        // array remains from an aborted lifecycle, install_slots reports that
        // root cause without leaving active_lifecycle_id spuriously claimed.
        self.default_domain
            .install_slots(coordinator.reactor_count());
        self.active_lifecycle_id
            .compare_exchange(0, lifecycle_id, Ordering::SeqCst, Ordering::SeqCst)
            .expect("Epoch is already installed in a coordinator lifecycle");
        self.registry
            .set_lifecycle(Some((coordinator.reactor_count(), lifecycle_id)));
    }

    unsafe fn uninit(&self, _: &Coordinator) {
        // Publish the lifecycle as inactive before any teardown work. This
        // makes new dynamic-domain creation fail closed instead of racing the
        // registry sweep below. A creator that already observed the former
        // stable nonzero pair remains outside the lifecycle contract.
        self.registry.set_lifecycle(None);
        self.active_lifecycle_id.store(0, Ordering::SeqCst);

        let mut panics = ReclaimPanics::new();
        // SAFETY: CooperativeInitializer::uninit guarantees that all reactor
        // owners and readers have terminated and joined. Keep sweeping the
        // dynamic registry if a default-domain destroy callback panics.
        panics.run(|| unsafe { self.default_domain.reclaim_counter_slots() });

        // Lifecycle-end sweep: release retired slots, and close + drain
        // dynamic domains whose handles outlived the lifecycle (including
        // domains leaked by a panicked handle drop). The sweep arbitrates
        // against concurrent external-thread handle drops via the single
        // `closed` swap, and — unlike the default domain above — never frees
        // counter/slot memory: public read-side operations (`try_bump`) may
        // run concurrently on any thread holding a shared Arc, so that
        // memory is reclaimed only by `Drop for EpochDomain` at the last
        // Arc. Default-target DomainGuards may retain the default domain's
        // identity Arc and a stale lifecycle id, but cannot expose the Arc or
        // pin without exact matching reactor TLS; after every reactor joins,
        // its slots can therefore still be reclaimed here for lifecycle reuse.
        panics.run(|| self.registry.sweep_lifecycle_end());
        panics.finish();
    }

    unsafe fn init_reactor(&self, reactor: &Reactor) {
        let reactor_index = reactor.reactor_index();
        let lifecycle_id = self.active_lifecycle_id.load(Ordering::SeqCst);
        assert_ne!(
            lifecycle_id, 0,
            "Epoch reactor initialized outside an active coordinator lifecycle"
        );
        let counter = self.default_domain.publish_counter(reactor_index);

        Epoch::set_local_instance(self);
        set_default_counter_instance(counter);
        EPOCH_LIFECYCLE_ID.with(|cell| cell.set(lifecycle_id));
        REACTOR_INDEX.with(|cell| cell.set(reactor_index));
    }

    unsafe fn uninit_reactor(&self, reactor: &Reactor) {
        // The counters intentionally remain allocated and published. A sibling
        // reactor may still be draining work and reading every counter.
        // Publishing retirement out of band removes this reactor from the
        // active set without exposing a null or dangling slot.
        // A pinned guard is an intentional terminal lifecycle error. The
        // retire assertion leaves the counter live when it fires: publishing
        // it as retired could let siblings reclaim memory that the parked
        // guard still protects. The resulting advancement stall is
        // conservative and persists only until coordinator-wide teardown
        // drains all counter bags.
        let reactor_index = reactor.reactor_index();
        let lifecycle_id = self.active_lifecycle_id.load(Ordering::SeqCst);
        assert_ne!(
            lifecycle_id, 0,
            "Epoch reactor retired outside an active coordinator lifecycle"
        );
        self.default_domain.retire_reactor(reactor_index);
        for domain in self.registry.snapshot_for_lifecycle(lifecycle_id) {
            domain.retire_reactor(reactor_index);
        }
        reset_default_counter_instance();
        Epoch::reset_local_instance();
        REACTOR_INDEX.with(|cell| cell.set(usize::MAX));
        EPOCH_LIFECYCLE_ID.with(|cell| cell.set(0));
    }
}

impl Default for Epoch {
    fn default() -> Self {
        Self::new()
    }
}

/// True when this thread has an [`Epoch`] instance installed in TLS.
///
/// Today only [`CooperativeInitializer::init_reactor`] installs this value,
/// so a true result also implies an initialized reactor thread. Keep callers
/// phrased in terms of the TLS invariant rather than relying on that installer
/// detail.
pub(crate) fn has_epoch_tls() -> bool {
    EPOCH_INSTANCE.with(|s| {
        // SAFETY: Single-threaded access to the thread-local cell. This only
        // inspects the pointer value; it does not dereference it.
        unsafe { !(*s.get()).is_null() }
    })
}

/// Returns this reactor's default-domain counter pointer from TLS.
///
/// Panics when called off a reactor thread (or before per-reactor init).
pub(crate) fn default_counter_ptr() -> *mut DomainCounter {
    // SAFETY: Single-threaded access to the thread-local cell. Pointer
    // validity is checked below before it is returned.
    let counter_ptr = DEFAULT_COUNTER_INSTANCE.with(|s| unsafe { *s.get() }) as *mut DomainCounter;
    assert!(
        !counter_ptr.is_null(),
        "DomainCounter TLS is not initialized"
    );

    counter_ptr
}

fn set_default_counter_instance(counter: *mut DomainCounter) {
    DEFAULT_COUNTER_INSTANCE.with(|s| {
        // SAFETY: Single-threaded access to the thread-local cell.
        unsafe {
            *s.get() = counter;
        };
    });
}

fn reset_default_counter_instance() {
    DEFAULT_COUNTER_INSTANCE.with(|s| {
        // SAFETY: Single-threaded access to the thread-local cell.
        unsafe {
            *s.get() = ptr::null_mut();
        };
    });
}

// Epoch Thread Instance.
//
thread_local! {
    static EPOCH_INSTANCE: UnsafeCell<*const Epoch> = const {UnsafeCell::new(ptr::null_mut())};
}

// Default-domain counter for the current reactor (fast path for the static
// `Epoch::pin` / `Epoch::deferred_delete` API).
//
thread_local! {
    static DEFAULT_COUNTER_INSTANCE: UnsafeCell<*const DomainCounter> = const {UnsafeCell::new(ptr::null_mut())};
}

// This reactor's index within the active coordinator lifecycle
// (usize::MAX = uninstalled). Used by dynamic-domain join/pin to find this
// reactor's slot without a Reactor::with_local round trip.
//
thread_local! {
    pub(crate) static REACTOR_INDEX: Cell<usize> = const { Cell::new(usize::MAX) };
}

// Process-unique coordinator lifecycle owning this reactor's epoch TLS.
// Zero means uninstalled. Dynamic domains compare this stamp before using
// the reactor index, preventing cross-coordinator slot aliasing.
thread_local! {
    pub(crate) static EPOCH_LIFECYCLE_ID: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::coordinator::{CooperativeInitializer, Coordinator};
    use starfish_reactor::reactor::{Reactor, cooperative_yield};

    use super::{Epoch, default_counter_ptr};
    use crate::deferred::MAX_ACTIVE_EPOCH;

    struct SharedEpoch(Arc<Epoch>);

    struct FirstReactorEpoch(Arc<Epoch>);

    struct EpochTlsDropProbe(Arc<AtomicBool>);

    impl Drop for EpochTlsDropProbe {
        fn drop(&mut self) {
            let guard = Epoch::pin();
            self.0.store(true, Ordering::Release);
            drop(guard);
        }
    }

    async fn wait_for_shutdown_signal(receiver: mpsc::Receiver<()>, context: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match receiver.try_recv() {
                Ok(()) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("{context}: shutdown signal channel disconnected")
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            assert!(
                Instant::now() < deadline,
                "{context}: liveness backstop expired waiting for sibling teardown"
            );
            // Coordinator terminal shutdown deliberately cancels delayed
            // futures, but still drains runnable work. Stay runnable here so
            // this teardown-order regression can observe the sibling's
            // initializer cleanup before the survivor exits.
            cooperative_yield().await;
        }
    }

    async fn wait_for_stage(stage: &AtomicU8, target: u8, context: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while stage.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "{context}: liveness backstop expired waiting for stage {target}"
            );
            starfish_reactor::reactor::cooperative_yield().await;
        }
    }

    impl CooperativeInitializer for SharedEpoch {
        fn init(&self, coordinator: &Coordinator) {
            <Epoch as CooperativeInitializer>::init(self.0.as_ref(), coordinator);
        }

        unsafe fn uninit(&self, coordinator: &Coordinator) {
            // SAFETY: This wrapper receives the same coordinator-wide teardown
            // guarantee as the wrapped Epoch implementation.
            unsafe {
                <Epoch as CooperativeInitializer>::uninit(self.0.as_ref(), coordinator);
            }
        }

        unsafe fn init_reactor(&self, reactor: &Reactor) {
            // SAFETY: The wrapper receives the same owning-thread lifecycle
            // guarantee as the wrapped Epoch implementation.
            unsafe {
                <Epoch as CooperativeInitializer>::init_reactor(self.0.as_ref(), reactor);
            }
        }

        unsafe fn uninit_reactor(&self, reactor: &Reactor) {
            // SAFETY: The wrapper receives the same owning-thread lifecycle
            // guarantee as the wrapped Epoch implementation.
            unsafe {
                <Epoch as CooperativeInitializer>::uninit_reactor(self.0.as_ref(), reactor);
            }
        }
    }

    impl CooperativeInitializer for FirstReactorEpoch {
        fn init(&self, coordinator: &Coordinator) {
            <Epoch as CooperativeInitializer>::init(self.0.as_ref(), coordinator);
        }

        unsafe fn uninit(&self, coordinator: &Coordinator) {
            // SAFETY: This wrapper receives the same coordinator-wide teardown
            // guarantee as the wrapped Epoch implementation.
            unsafe {
                <Epoch as CooperativeInitializer>::uninit(self.0.as_ref(), coordinator);
            }
        }

        unsafe fn init_reactor(&self, reactor: &Reactor) {
            if reactor.reactor_index() == 0 {
                // SAFETY: The wrapper receives the same owning-thread lifecycle
                // guarantee as the wrapped Epoch implementation.
                unsafe {
                    <Epoch as CooperativeInitializer>::init_reactor(self.0.as_ref(), reactor);
                }
            }
        }

        unsafe fn uninit_reactor(&self, reactor: &Reactor) {
            if reactor.reactor_index() == 0 {
                // SAFETY: Reactor zero completed the matching init hook on this
                // owning thread and retains its TLS environment.
                unsafe {
                    <Epoch as CooperativeInitializer>::uninit_reactor(self.0.as_ref(), reactor);
                }
            }
        }
    }

    struct ShutdownProbe {
        reactor_one_uninitialized: mpsc::Sender<()>,
    }

    struct CounterLifetimeProbe {
        epoch: Arc<Epoch>,
        observed_published_retired_counters: Arc<AtomicBool>,
    }

    impl CooperativeInitializer for ShutdownProbe {
        fn init(&self, _: &Coordinator) {}

        unsafe fn uninit(&self, _: &Coordinator) {}

        unsafe fn init_reactor(&self, _: &Reactor) {}

        unsafe fn uninit_reactor(&self, reactor: &Reactor) {
            if reactor.reactor_index() == 1 {
                let _ = self.reactor_one_uninitialized.send(());
            }
        }
    }

    impl CooperativeInitializer for CounterLifetimeProbe {
        fn init(&self, _: &Coordinator) {}

        unsafe fn uninit(&self, _: &Coordinator) {
            let slots = self.epoch.default_domain.counter_slots();
            for slot in &slots.slots {
                let counter = slot.load(Ordering::Acquire);
                assert!(
                    !counter.is_null(),
                    "counter must remain published until coordinator-wide Epoch teardown"
                );
                // SAFETY: All workers have joined before global teardown, and
                // Epoch owns every still-published counter allocation.
                assert!(unsafe { &*ptr::addr_of!((*counter).retired) }.load(Ordering::Acquire));
            }
            self.observed_published_retired_counters
                .store(true, Ordering::Release);
        }

        unsafe fn init_reactor(&self, _: &Reactor) {}

        unsafe fn uninit_reactor(&self, _: &Reactor) {}
    }

    /// Per-reactor retirement keeps counters published until the coordinator's
    /// global teardown has joined every worker.
    #[test]
    fn counter_lifetime_extends_until_all_reactors_join() {
        for round in 0..8 {
            let epoch = Arc::new(Epoch::new());
            let observed_published_retired_counters = Arc::new(AtomicBool::new(false));

            let mut coordinator = Coordinator::new();
            coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
            // Global hooks tear down in reverse registration order, so this
            // probe observes counters after per-reactor retirement but before
            // Epoch's global hook reclaims them.
            coordinator.register_initializer(CounterLifetimeProbe {
                epoch: Arc::clone(&epoch),
                observed_published_retired_counters: Arc::clone(
                    &observed_published_retired_counters,
                ),
            });
            coordinator.initialize(2);

            coordinator.join_all().unwrap();

            assert!(
                observed_published_retired_counters.load(Ordering::Acquire),
                "round {round}: global pre-reclaim probe must run"
            );
            assert!(
                epoch
                    .default_domain
                    .counter_slots
                    .load(Ordering::Acquire)
                    .is_null(),
                "round {round}: global teardown must reclaim the counter slot array"
            );
        }
    }

    /// A reactor panic must run per-reactor Epoch teardown before the thread
    /// exits, otherwise its frozen local epoch can stall surviving reactors.
    #[test]
    fn panicked_reactor_does_not_stall_surviving_reactor() {
        let epoch = Arc::new(Epoch::new());
        let (reactor_one_uninitialized, wait_for_reactor_one) = mpsc::channel();

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(ShutdownProbe {
            reactor_one_uninitialized,
        });
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let survivor = coordinator.reactor_instance(0).spawn_external(async move {
            wait_for_shutdown_signal(wait_for_reactor_one, "panicked sibling").await;

            assert!(Epoch::bump_epoch());
            let guard = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), 2);
            drop(guard);
            assert!(Epoch::bump_epoch());
        });
        let _panic_task = coordinator
            .reactor_instance(1)
            .spawn_external(async { panic!("intentional reactor panic") });

        assert!(coordinator.join_all().is_err());
        survivor.unwrap_result();
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }

    #[test]
    fn parked_epoch_guard_is_cancelled_before_counter_retirement() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let _schedule_parked = coordinator.reactor_instance(0).spawn_external(async {
            let _parked = Reactor::with_local(|reactor| {
                reactor.spawn(async {
                    let _guard = Epoch::pin();
                    let event = Reactor::with_local(|reactor| reactor.create_event());
                    event.cooperative_wait().await;
                })
            });
        });

        coordinator.join_all().unwrap();
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }

    #[test]
    fn terminal_parked_future_destructors_keep_epoch_tls() {
        let epoch = Arc::new(Epoch::new());
        let dropped_with_epoch_tls = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&dropped_with_epoch_tls);
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let _parked = coordinator.reactor_instance(0).spawn_external(async move {
            Reactor::with_local(|reactor| {
                reactor.spawn(async move {
                    let _drop_probe = EpochTlsDropProbe(probe);
                    let event = Reactor::with_local(|reactor| reactor.create_event());
                    event.cooperative_wait().await;
                })
            })
            .await;
        });

        coordinator.join_all().unwrap();
        assert!(dropped_with_epoch_tls.load(Ordering::Acquire));
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }

    #[test]
    fn absent_counter_slot_does_not_stall_live_reactors() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        // Model a reactor that failed before publishing an epoch counter rather
        // than temporarily unpublishing a live participant.
        coordinator.register_initializer(FirstReactorEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            assert!(
                Epoch::bump_epoch(),
                "a reactor that never published a counter is not a live participant"
            );
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }

    #[test]
    fn multi_reactor_reclamation_waits_for_every_live_reactor() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let stage = Arc::new(AtomicU8::new(0));
        let sibling_stage = Arc::clone(&stage);
        let sibling = coordinator.reactor_instance(1).spawn_external(async move {
            Reactor::with_local(|reactor| {
                reactor.spawn(async move {
                    let guard = Epoch::pin();
                    assert_eq!(Epoch::local_epoch(), 1);
                    sibling_stage.store(1, Ordering::Release);

                    wait_for_stage(&sibling_stage, 2, "release lagging sibling").await;
                    drop(guard);

                    let guard = Epoch::pin();
                    assert_eq!(Epoch::local_epoch(), 2);
                    sibling_stage.store(3, Ordering::Release);
                    wait_for_stage(&sibling_stage, 4, "owner reclamation").await;
                    drop(guard);
                })
            })
            .await;
        });

        let owner_stage = Arc::clone(&stage);
        let owner = coordinator.reactor_instance(0).spawn_external(async move {
            wait_for_stage(&owner_stage, 1, "sibling epoch-E pin").await;

            let guard = Epoch::pin();
            let deferred = Box::into_raw(Box::new([0_u64; 2]));
            // SAFETY: `[u64; 2]` has no Drop glue and the allocation is transferred
            // exactly once to epoch reclamation.
            unsafe {
                Epoch::deferred_delete(deferred);
                let counter = default_counter_ptr();
                assert!(
                    !(*counter).generations.bags[1].head.is_null(),
                    "epoch-E garbage must remain queued"
                );
            }
            drop(guard);

            assert!(Epoch::bump_epoch());
            let guard = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), 2);
            drop(guard);
            assert!(
                !Epoch::bump_epoch(),
                "a live sibling pinned at E must block the E+1 to E+2 advance"
            );

            owner_stage.store(2, Ordering::Release);
            wait_for_stage(&owner_stage, 3, "sibling E+1 observation").await;
            assert!(Epoch::bump_epoch());

            let guard = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), 3);
            // SAFETY: The owner reactor inspects its own bag after every live
            // reactor observed E+1. Empty proves the deferred allocation was
            // reclaimed at the E+2 boundary; ASan catches duplicate frees.
            unsafe {
                let counter = default_counter_ptr();
                assert!(
                    (*counter).generations.bags[1].head.is_null(),
                    "epoch-E garbage must be reclaimed at E+2"
                );
            }
            drop(guard);
            owner_stage.store(4, Ordering::Release);
        });

        coordinator.join_all().unwrap();
        owner.unwrap_result();
        sibling.unwrap_result();
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }

    #[test]
    fn repin_reclaims_only_when_the_guard_is_the_sole_pin() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async move {
            let outer = Epoch::pin();
            let mut inner = Epoch::pin();
            let deferred = Box::into_raw(Box::new([0_u64; 2]));
            // SAFETY: `[u64; 2]` has no Drop glue and the allocation is transferred
            // exactly once to epoch reclamation.
            unsafe {
                Epoch::deferred_delete(deferred);
            }

            assert!(Epoch::bump_epoch());
            assert_eq!(inner.repin(), 1);
            // SAFETY: Both guards are still pinned, so repin must not reclaim
            // or mutate the owner-local generation lists.
            unsafe {
                let counter = default_counter_ptr();
                assert!(
                    !(*counter).generations.bags[1].head.is_null(),
                    "nested repin must not reclaim epoch-E garbage"
                );
            }

            drop(outer);
            assert_eq!(inner.repin(), 2);
            assert_eq!(Epoch::local_epoch(), 2);
            assert!(Epoch::bump_epoch());
            assert_eq!(inner.repin(), 2);
            assert_eq!(Epoch::local_epoch(), 3);
            // SAFETY: `inner` is now the sole pin and its E+2 repin replays the
            // owner-local generation transition that reclaims epoch-E garbage.
            unsafe {
                let counter = default_counter_ptr();
                assert!(
                    (*counter).generations.bags[1].head.is_null(),
                    "sole-pin repin must reclaim epoch-E garbage at E+2"
                );
            }
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }

    #[test]
    fn active_epoch_wraps_without_stalling_multi_reactor_reclamation() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));
        coordinator.initialize(2);

        let release_sibling = Arc::new(AtomicBool::new(false));
        let sibling_release = Arc::clone(&release_sibling);
        let sibling = coordinator.reactor_instance(1).spawn_external(async move {
            while !sibling_release.load(Ordering::Acquire) {
                starfish_reactor::reactor::cooperative_yield().await;
            }
        });
        let task_release = Arc::clone(&release_sibling);
        let result = coordinator.reactor_instance(0).spawn_external(async move {
            Epoch::with_instance(|epoch| {
                epoch
                    .default_domain
                    .current_epoch_index
                    .store(MAX_ACTIVE_EPOCH, Ordering::Release);
                for slot in &epoch.default_domain.counter_slots().slots {
                    let counter = slot.load(Ordering::Acquire);
                    assert!(!counter.is_null());
                    // SAFETY: The atomic field may be updated while published.
                    unsafe {
                        (&*ptr::addr_of!((*counter).local_epoch))
                            .store(MAX_ACTIVE_EPOCH, Ordering::Release);
                    }
                }
            });

            let guard = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), MAX_ACTIVE_EPOCH);
            let deferred = Box::into_raw(Box::new([0_u64; 2]));
            // SAFETY: `[u64; 2]` has no Drop glue, the allocation is non-ZST storage
            // from the epoch global allocator, and ownership is transferred to
            // deferred reclamation.
            unsafe {
                Epoch::deferred_delete(deferred);
                let counter = default_counter_ptr();
                assert!(
                    !(*counter).generations.bags[MAX_ACTIVE_EPOCH as usize % 3]
                        .head
                        .is_null(),
                    "the allocation must be queued in the pre-wrap generation"
                );
            }
            drop(guard);

            assert!(Epoch::bump_epoch());
            let guard = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), 0);
            drop(guard);

            assert!(
                !Epoch::bump_epoch(),
                "a live sibling that has not observed the wrapped epoch must block advancement"
            );

            Epoch::with_instance(|epoch| {
                let sibling = epoch.default_domain.counter_slots().slots[1].load(Ordering::Acquire);
                assert!(!sibling.is_null());
                // SAFETY: The test advances the sibling's atomic observation to
                // model its next pin without touching owner-local fields.
                unsafe {
                    (&*ptr::addr_of!((*sibling).local_epoch)).store(0, Ordering::Release);
                }
            });

            assert!(Epoch::bump_epoch());
            let guard = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), 1);
            // SAFETY: This is the owner reactor inspecting its own generation
            // list after pin() replayed the MAX_ACTIVE_EPOCH -> 0 -> 1
            // transitions. Empty proves the real deferred allocation was
            // reclaimed at the correct boundary; ASan catches any later
            // duplicate deallocation.
            unsafe {
                let counter = default_counter_ptr();
                assert!(
                    (*counter).generations.bags[MAX_ACTIVE_EPOCH as usize % 3]
                        .head
                        .is_null(),
                    "pre-wrap garbage must be reclaimed exactly after two advances"
                );
            }
            drop(guard);
            Epoch::with_instance(|epoch| {
                assert_eq!(
                    epoch
                        .default_domain
                        .current_epoch_index
                        .load(Ordering::Acquire),
                    1
                );
            });
            task_release.store(true, Ordering::Release);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        sibling.unwrap_result();
    }

    #[test]
    #[should_panic(expected = "DomainCounter TLS is not initialized")]
    fn local_epoch_without_reactor_tls_panics() {
        Epoch::local_epoch();
    }

    #[test]
    #[should_panic(expected = "deferred_delete: ZSTs have no allocation to defer")]
    fn deferred_delete_rejects_zero_sized_types_in_every_build() {
        let ptr = std::ptr::NonNull::<std::mem::MaybeUninit<()>>::dangling().as_ptr();
        // SAFETY: This deliberately violates only the documented non-ZST
        // precondition; the all-build check must reject it before TLS or the
        // dangling pointer is touched.
        unsafe { Epoch::deferred_delete(ptr) };
    }

    #[cfg(debug_assertions)]
    #[test]
    fn deferred_delete_without_pin_hits_contract_assertion() {
        use std::alloc::{Layout, alloc, dealloc};
        use std::mem::MaybeUninit;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let layout = Layout::new::<MaybeUninit<[u64; 2]>>();
            // SAFETY: `layout` is non-zero and valid for the global allocator.
            let allocation = unsafe { alloc(layout) };
            assert!(!allocation.is_null());

            let rejected = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: The allocation is valid, non-ZST, and contains no
                // live value. The test deliberately omits only the required
                // active epoch pin and expects the debug contract assertion.
                unsafe { Epoch::deferred_delete(allocation.cast::<MaybeUninit<[u64; 2]>>()) };
            }));

            // SAFETY: deferred_delete panicked before linking the allocation,
            // so ownership remains with this test and the original layout is
            // the correct deallocation layout.
            unsafe { dealloc(allocation, layout) };
            assert!(rejected.is_err());
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }

    #[test]
    fn epoch_can_be_reused_with_a_different_reactor_count() {
        let epoch = Arc::new(Epoch::new());
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(SharedEpoch(Arc::clone(&epoch)));

        coordinator.initialize(1);
        let first = coordinator.for_each_reactor_with_result(|| async { Epoch::local_epoch() });
        coordinator.join_all().unwrap();
        assert_eq!(
            first
                .into_iter()
                .next()
                .expect("one reactor result")
                .unwrap_result(),
            1
        );
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );

        coordinator.initialize(3);
        let second = coordinator.for_each_reactor_with_result(|| async { Epoch::local_epoch() });
        coordinator.join_all().unwrap();
        assert_eq!(
            second
                .into_iter()
                .map(|result| result.unwrap_result())
                .collect::<Vec<_>>(),
            vec![1, 1, 1]
        );
        assert!(
            epoch
                .default_domain
                .counter_slots
                .load(Ordering::Acquire)
                .is_null()
        );
    }
}
