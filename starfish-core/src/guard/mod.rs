//! Guard trait for memory reclamation strategies.
//!
//! This module defines the `Guard` trait that abstracts over different memory
//! reclamation strategies (epoch-based, hazard pointers, deferred, etc.).
//!
//! # Design
//!
//! The `Guard` trait enables collections to be generic over their memory
//! reclamation strategy. Guards are **instances** stored in the collection:
//! `pin` and `make_ref` are methods on that stored instance, so a
//! domain-aware guard can carry its reclamation domain and every pin,
//! deferral, and guarded reference of one collection shares that domain.
//! Global strategies (crossbeam `EpochGuard`, `DeferredGuard`) simply ignore
//! the instance. `repin` stays an associated function because a `ReadGuard`
//! is self-describing.
//!
//! List, trie and split-ordered map constructors require [`Reclaims<T>`] so the
//! payload can be destroyed where and when the guard runs its callbacks.
//!
//! ```text
//! SortedCollection<T, G: Guard>
//!     │
//!     ├── SortedList<T, EpochGuard>      (production)
//!     ├── SortedList<T, DeferredGuard>   (testing)
//!     └── SortedList<T, HazardGuard>     (alternative)
//! ```
//!
//! # Example
//!
//! ```rust,ignore
//! use starfish_core::{SortedList, Guard};
//! use starfish_crossbeam::EpochGuard;
//!
//! // Production: epoch-based reclamation
//! let list: SortedList<i32, EpochGuard> = SortedList::new();
//! list.insert(42);
//!
//! // Testing: deferred destruction
//! let test_list: SortedList<i32, DeferredGuard> = SortedList::new();
//! ```

mod deferred_guard;

use std::any::Any;
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

pub use deferred_guard::{DeferredGuard, DeferredRef};

/// During normal execution, collects panics while a reclamation owner finishes
/// every callback in a batch it exclusively owns. A callback panic caught
/// during an existing unwind aborts the process immediately.
///
/// This is public only so reclamation strategies in sibling Starfish crates
/// can share the exact same panic policy. It is not part of the collection
/// guard API.
#[doc(hidden)]
pub struct ReclaimPanics {
    first: Option<Box<dyn Any + Send>>,
}

impl ReclaimPanics {
    /// Creates an empty panic accumulator.
    pub fn new() -> Self {
        Self { first: None }
    }

    /// Runs one reclamation action, retaining its panic while allowing later
    /// actions in the batch to finish during normal execution. If the action
    /// panics while another unwind is already active, reports the failure and
    /// aborts immediately.
    pub fn run(&mut self, f: impl FnOnce()) {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
            if std::thread::panicking() {
                abort_reclamation_panic_during_unwind(payload.as_ref());
            }
            self.record(payload);
        }
    }

    fn record(&mut self, payload: Box<dyn Any + Send>) {
        if self.first.is_none() {
            self.first = Some(payload);
        } else {
            // A panic payload may itself have a panicking destructor. It is
            // secondary to the first callback failure, so leaking it avoids
            // turning panic collection into a double-panic abort.
            std::mem::forget(payload);
        }
    }

    /// Resumes the first callback panic after cleanup.
    ///
    /// The nested-unwind branch is a defensive backstop: [`Self::run`] aborts
    /// as soon as it catches such a panic, before it can be recorded.
    pub fn finish(self) {
        if let Some(payload) = self.first {
            if std::thread::panicking() {
                abort_reclamation_panic_during_unwind(payload.as_ref());
            }
            resume_unwind(payload);
        }
    }
}

impl Default for ReclaimPanics {
    fn default() -> Self {
        Self::new()
    }
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "non-string panic payload"
    }
}

fn abort_reclamation_panic_during_unwind(payload: &(dyn Any + Send)) -> ! {
    let message = panic_payload_message(payload);
    let diagnostic = catch_unwind(AssertUnwindSafe(|| {
        eprintln!("reclamation callback panicked during unwind; aborting: {message}");
    }));
    if let Err(payload) = diagnostic {
        // Reaching the explicit abort must not depend on the diagnostic panic
        // payload having a non-panicking destructor.
        std::mem::forget(payload);
    }
    std::process::abort()
}

/// A guard that can destroy a collection's payload `T` after retirement.
///
/// Each collection checks this at construction. Epoch collectors can run a
/// destructor on a different thread long after the list drops, so they
/// require `T: Send + 'static`. A guard owned exclusively by the list can
/// support local payloads if it drains them within the list's lifetime.
///
/// # Safety
///
/// The implementation must uphold the [`Guard`] contract for this payload.
/// Every deferred destruction must respect the payload's lifetime and
/// thread restrictions. This includes separately retired values owned by
/// a `MapEntry` and pairs inside retired Y-fast bucket snapshots. A
/// split-ordered map checks its full `SplitOrderedEntry<K, V>` payload.
/// The collection keeps the guard until drop, can move to
/// another thread only for `T: Send`, and shares access only for
/// `T: Send + Sync`.
pub unsafe trait Reclaims<T>: Guard {}

/// A memory reclamation guard that protects concurrent access to nodes.
///
/// Different implementations provide different trade-offs:
///
/// - **EpochGuard**: Low overhead, batched reclamation (crossbeam-epoch)
/// - **DeferredGuard**: Simple, defers all destruction until guard drops (testing)
/// - **HazardGuard**: Bounded memory, per-pointer protection (future)
///
/// # Safety Contract
///
/// Implementations must ensure:
/// 1. Nodes passed to `defer_destroy` are not freed until it's safe
/// 2. `GuardedRef` keeps the referenced data valid for its lifetime
///
/// # Design Note
///
/// Guards are stored in collections and must be `Send + Sync`. The guard
/// stored in a collection is used for deferred destruction scheduling.
/// Actual thread pinning (for epoch-based guards) happens per-operation,
/// not when the guard is created. `Guard` itself does not require `Default`:
/// constructors that synthesize a guard add that bound locally, while
/// `with_guard` accepts domain-bound guards with no meaningful default.
///
pub trait Guard: Sized + Send + Sync {
    /// A reference protected by a guard of this type.
    ///
    /// Must implement `Deref<Target = T>` for transparent access.
    /// The reference owns its guard and is valid for lifetime `'a`.
    ///
    type GuardedRef<'a, T: 'a>: Deref<Target = T>;

    /// An active guard that protects reads for its lifetime.
    ///
    /// For epoch-based guards, this holds an actual pinned `crossbeam_epoch::Guard`.
    /// For deferred guards, this can be a unit type `()` since protection
    /// is provided by the collection's stored guard.
    ///
    type ReadGuard: Sized;

    /// Pin an active read guard using the context of this guard instance.
    ///
    /// This creates a guard that protects all node reads until dropped.
    /// Use this for iteration or batch read operations.
    ///
    /// Domain-aware guards pin the reclamation domain stored in `self`;
    /// global strategies (crossbeam `EpochGuard`, `DeferredGuard`) ignore
    /// `self`. Collections always pin through their stored guard instance so
    /// every pin, deferral, and guarded reference of one collection shares
    /// one reclamation domain.
    ///
    fn pin(&self) -> Self::ReadGuard;

    /// Re-observe the current reclamation state while keeping the read guard active.
    ///
    /// Implementations may advance the underlying epoch, reclaim stale garbage,
    /// or simply no-op if the strategy does not require repinning.
    fn repin(guard: &mut Self::ReadGuard);

    /// Schedule a node for deferred destruction.
    ///
    /// The node will be deallocated when it's safe (no readers).
    ///
    /// # Safety
    ///
    /// - `node` must be a valid pointer previously allocated by the collection
    /// - `node` must be unlinked from the collection (not reachable by traversal)
    /// - `dealloc` must be the correct deallocation function for `node`
    /// - The payload must remain valid for destruction in the guard's
    ///   execution context, including its lifetime and thread requirements.
    ///   `SkipList` enforces this through [`Reclaims`] at construction.
    /// - `dealloc` must not rely on thread-local runtime or reactor state: a
    ///   reclamation strategy may invoke it later or on a different thread,
    ///   including during terminal teardown
    /// - `dealloc` may unwind (for example, because an unconstrained user
    ///   value's destructor panics). Implementations must never invoke it more
    ///   than once. A strategy may propagate that panic from the reclaiming
    ///   thread and may conservatively leak other pending allocations if its
    ///   underlying collector cannot continue the current batch. If a callback
    ///   panics while reclamation is already running during another unwind,
    ///   Starfish's reclamation strategies abort the process immediately.
    ///
    unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N));

    /// Create a guarded reference from a raw pointer.
    ///
    /// This establishes continued protection while the caller's existing read
    /// guard is still active. Depending on the strategy, that protection may be
    /// an item-owned pin or the lifetime of the collection's stored guard. The
    /// returned `GuardedRef` may outlive the guard used for the raw-pointer lookup.
    ///
    /// # Safety
    ///
    /// - `ptr` must point to initialized, properly aligned data managed by this
    ///   reclamation strategy
    /// - The calling thread must already hold an active `ReadGuard` protecting
    ///   `ptr`, and that guard must remain active until this call returns so the
    ///   old and new protections overlap
    /// - That active `ReadGuard` must have been pinned from **this same guard
    ///   instance** (the same reclamation domain): for domain-aware guards the
    ///   overlap argument only holds when the caller's pin and the pin created
    ///   here belong to one domain
    /// - The pointer's owner and reclamation domain must outlive `'a`
    /// - The allocation must only be destroyed through this reclamation strategy,
    ///   allowing the returned `GuardedRef` to keep it valid while accessible; or
    ///   the caller must otherwise guarantee that it remains valid for `'a`
    ///
    unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T>;
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::RandomState;
    use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{DeferredGuard, DeferredRef, Guard, ReclaimPanics};
    use crate::data_structures::{
        MapCollection, MapEntry, SkipList, SkipTrie, SortedCollection, SortedList,
        SplitOrderedHashMap, YFastTrie,
    };

    #[test]
    fn reclaim_panics_resumes_first_and_leaks_secondary_payload() {
        static FIRST_DROPS: AtomicUsize = AtomicUsize::new(0);
        static SECOND_RUNS: AtomicUsize = AtomicUsize::new(0);
        static SECOND_DROPS: AtomicUsize = AtomicUsize::new(0);

        #[derive(Debug)]
        struct PanicPayload {
            label: &'static str,
            drops: &'static AtomicUsize,
        }

        impl Drop for PanicPayload {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        FIRST_DROPS.store(0, Ordering::SeqCst);
        SECOND_RUNS.store(0, Ordering::SeqCst);
        SECOND_DROPS.store(0, Ordering::SeqCst);

        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut panics = ReclaimPanics::new();
            panics.run(|| {
                panic_any(PanicPayload {
                    label: "first",
                    drops: &FIRST_DROPS,
                });
            });
            panics.run(|| {
                SECOND_RUNS.fetch_add(1, Ordering::SeqCst);
                panic_any(PanicPayload {
                    label: "second",
                    drops: &SECOND_DROPS,
                });
            });
            panics.finish();
        }));

        let first = result
            .expect_err("the first reclamation panic must be resumed")
            .downcast::<PanicPayload>()
            .expect("the resumed payload must retain its concrete type");
        assert_eq!(first.label, "first");
        assert_eq!(FIRST_DROPS.load(Ordering::SeqCst), 0);
        assert_eq!(SECOND_RUNS.load(Ordering::SeqCst), 1);
        assert_eq!(SECOND_DROPS.load(Ordering::SeqCst), 0);

        drop(first);
        assert_eq!(FIRST_DROPS.load(Ordering::SeqCst), 1);
        assert_eq!(SECOND_DROPS.load(Ordering::SeqCst), 0);
    }

    /// Deliberately has no `Default` implementation. The counter makes it
    /// observable that each collection operation pins the supplied instance.
    struct ProbeGuard {
        inner: DeferredGuard,
        pins: Arc<AtomicUsize>,
        make_refs: Arc<AtomicUsize>,
        deferrals: Arc<AtomicUsize>,
    }

    impl ProbeGuard {
        fn new(
            pins: &Arc<AtomicUsize>,
            make_refs: &Arc<AtomicUsize>,
            deferrals: &Arc<AtomicUsize>,
        ) -> Self {
            Self {
                inner: DeferredGuard::new(),
                pins: Arc::clone(pins),
                make_refs: Arc::clone(make_refs),
                deferrals: Arc::clone(deferrals),
            }
        }
    }

    // SAFETY: the probe forwards retirement to its own DeferredGuard.
    unsafe impl<T> super::Reclaims<T> for ProbeGuard {}

    impl Guard for ProbeGuard {
        type GuardedRef<'a, T: 'a> = DeferredRef<'a, T>;
        type ReadGuard = ();

        fn pin(&self) -> Self::ReadGuard {
            self.pins.fetch_add(1, Ordering::Relaxed);
            self.inner.pin()
        }

        fn repin(guard: &mut Self::ReadGuard) {
            DeferredGuard::repin(guard);
        }

        unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N)) {
            self.deferrals.fetch_add(1, Ordering::Relaxed);
            // SAFETY: This probe preserves DeferredGuard's contract exactly.
            unsafe { self.inner.defer_destroy(node, dealloc) };
        }

        unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T> {
            self.make_refs.fetch_add(1, Ordering::Relaxed);
            // SAFETY: This probe preserves DeferredGuard's contract exactly.
            unsafe { self.inner.make_ref(ptr) }
        }
    }

    fn reset_and_expect_one_pin(pins: &AtomicUsize, operation: impl FnOnce()) {
        pins.store(0, Ordering::Relaxed);
        operation();
        assert_eq!(pins.load(Ordering::Relaxed), 1);
    }

    fn reset_and_expect_deferral(deferrals: &AtomicUsize, operation: impl FnOnce()) {
        deferrals.store(0, Ordering::Relaxed);
        operation();
        assert!(
            deferrals.load(Ordering::Relaxed) > 0,
            "successful removal must defer through the supplied guard instance"
        );
    }

    #[test]
    fn non_default_with_guard_constructors_route_operations_through_supplied_instance() {
        let pins = Arc::new(AtomicUsize::new(0));
        let make_refs = Arc::new(AtomicUsize::new(0));
        let deferrals = Arc::new(AtomicUsize::new(0));

        let sorted = SortedList::<i32, ProbeGuard>::with_guard(ProbeGuard::new(
            &pins, &make_refs, &deferrals,
        ));
        reset_and_expect_one_pin(&pins, || assert!(!sorted.contains(&1)));
        assert!(sorted.insert(1));
        pins.store(0, Ordering::Relaxed);
        make_refs.store(0, Ordering::Relaxed);
        assert_eq!(*sorted.find(&1).expect("inserted value must be found"), 1);
        assert_eq!(pins.load(Ordering::Relaxed), 1);
        assert_eq!(make_refs.load(Ordering::Relaxed), 1);

        pins.store(0, Ordering::Relaxed);
        make_refs.store(0, Ordering::Relaxed);
        let mut iter = sorted.iter();
        assert_eq!(pins.load(Ordering::Relaxed), 1);
        assert_eq!(*iter.next().expect("iterator must yield inserted value"), 1);
        assert_eq!(make_refs.load(Ordering::Relaxed), 1);

        pins.store(0, Ordering::Relaxed);
        make_refs.store(0, Ordering::Relaxed);
        let mut range = sorted.range(..);
        assert_eq!(pins.load(Ordering::Relaxed), 1);
        assert_eq!(*range.next().expect("range must yield inserted value"), 1);
        assert_eq!(make_refs.load(Ordering::Relaxed), 1);
        reset_and_expect_deferral(&deferrals, || assert!(sorted.delete(&1)));

        let skip =
            SkipList::<i32, ProbeGuard>::with_guard(ProbeGuard::new(&pins, &make_refs, &deferrals));
        reset_and_expect_one_pin(&pins, || assert!(!skip.contains(&1)));
        assert!(skip.insert(1));
        reset_and_expect_deferral(&deferrals, || assert!(skip.delete(&1)));

        let skip_map = SkipList::<MapEntry<i32, i32>, ProbeGuard>::with_guard(ProbeGuard::new(
            &pins, &make_refs, &deferrals,
        ));
        assert!(MapCollection::insert(&skip_map, 1, 10));
        pins.store(0, Ordering::Relaxed);
        make_refs.store(0, Ordering::Relaxed);
        assert_eq!(
            *skip_map
                .get_ref(&1)
                .expect("inserted map value must be found"),
            10
        );
        assert_eq!(pins.load(Ordering::Relaxed), 1);
        assert_eq!(make_refs.load(Ordering::Relaxed), 1);
        reset_and_expect_deferral(&deferrals, || {
            assert_eq!(MapCollection::remove(&skip_map, &1), Some(10))
        });

        let trie =
            SkipTrie::<i32, ProbeGuard>::with_guard(ProbeGuard::new(&pins, &make_refs, &deferrals));
        reset_and_expect_one_pin(&pins, || assert!(!trie.contains(&1)));
        assert!(trie.insert(1));
        assert!(trie.insert(3));
        pins.store(0, Ordering::Relaxed);
        make_refs.store(0, Ordering::Relaxed);
        assert_eq!(
            *trie
                .predecessor(&2)
                .expect("inserted predecessor must be found"),
            1
        );
        assert_eq!(pins.load(Ordering::Relaxed), 1);
        assert_eq!(make_refs.load(Ordering::Relaxed), 1);
        pins.store(0, Ordering::Relaxed);
        make_refs.store(0, Ordering::Relaxed);
        assert_eq!(
            *trie
                .strict_predecessor(&3)
                .expect("inserted strict predecessor must be found"),
            1
        );
        assert_eq!(pins.load(Ordering::Relaxed), 1);
        assert_eq!(make_refs.load(Ordering::Relaxed), 1);
        reset_and_expect_deferral(&deferrals, || {
            assert!(trie.delete(&1));
            assert!(trie.delete(&3));
        });

        let sized_trie = SkipTrie::<i32, ProbeGuard>::with_universe_size_and_guard(
            1 << 16,
            ProbeGuard::new(&pins, &make_refs, &deferrals),
        );
        reset_and_expect_one_pin(&pins, || assert!(!sized_trie.contains(&1)));
        assert!(sized_trie.insert(1));
        reset_and_expect_deferral(&deferrals, || assert!(sized_trie.delete(&1)));

        let y_fast = YFastTrie::<u64, u64, ProbeGuard>::with_guard(ProbeGuard::new(
            &pins, &make_refs, &deferrals,
        ));
        reset_and_expect_one_pin(&pins, || assert!(!y_fast.contains_key(&1)));
        assert!(y_fast.insert(1, 10));
        reset_and_expect_deferral(&deferrals, || assert_eq!(y_fast.remove(&1), Some(10)));

        let sized_y_fast = YFastTrie::<u64, u64, ProbeGuard>::with_universe_size_and_guard(
            1 << 16,
            ProbeGuard::new(&pins, &make_refs, &deferrals),
        );
        reset_and_expect_one_pin(&pins, || assert!(!sized_y_fast.contains_key(&1)));
        assert!(sized_y_fast.insert(1, 10));
        reset_and_expect_deferral(&deferrals, || assert_eq!(sized_y_fast.remove(&1), Some(10)));

        let tuned_y_fast = YFastTrie::<u64, u64, ProbeGuard>::with_bucket_max_and_guard(
            8,
            ProbeGuard::new(&pins, &make_refs, &deferrals),
        );
        reset_and_expect_one_pin(&pins, || assert!(!tuned_y_fast.contains_key(&1)));
        assert!(tuned_y_fast.insert(1, 10));
        reset_and_expect_deferral(&deferrals, || assert_eq!(tuned_y_fast.remove(&1), Some(10)));

        let hash = SplitOrderedHashMap::<i32, i32, ProbeGuard>::with_guard(ProbeGuard::new(
            &pins, &make_refs, &deferrals,
        ));
        reset_and_expect_one_pin(&pins, || assert!(!hash.contains(&1)));
        assert!(hash.insert(1, 10));
        pins.store(0, Ordering::Relaxed);
        assert_eq!(hash.len(), 1);
        assert!(!hash.is_empty());
        assert_eq!(MapCollection::len(&hash), 1);
        assert!(!MapCollection::is_empty(&hash));
        assert_eq!(pins.load(Ordering::Relaxed), 0);
        reset_and_expect_deferral(&deferrals, || assert_eq!(hash.remove(&1), Some(10)));

        let hash_with_hasher =
            SplitOrderedHashMap::<i32, i32, ProbeGuard, RandomState>::with_hasher_and_guard(
                RandomState::new(),
                ProbeGuard::new(&pins, &make_refs, &deferrals),
            );
        reset_and_expect_one_pin(&pins, || assert!(!hash_with_hasher.contains(&1)));
        assert!(hash_with_hasher.insert(1, 10));
        reset_and_expect_deferral(&deferrals, || {
            assert_eq!(hash_with_hasher.remove(&1), Some(10))
        });

        let hash_with_capacity =
            SplitOrderedHashMap::<i32, i32, ProbeGuard, RandomState>::with_hasher_capacity_and_guard(
                RandomState::new(),
                16,
                ProbeGuard::new(&pins, &make_refs, &deferrals),
            );
        reset_and_expect_one_pin(&pins, || assert!(!hash_with_capacity.contains(&1)));
        assert!(hash_with_capacity.insert(1, 10));
        reset_and_expect_deferral(&deferrals, || {
            assert_eq!(hash_with_capacity.remove(&1), Some(10))
        });
    }
}
