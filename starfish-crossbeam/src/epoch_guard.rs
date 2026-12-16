//! Epoch-based guard implementation using crossbeam-epoch.
//!
//! This module provides `EpochGuard`, an implementation of the `Guard` trait
//! using crossbeam-epoch for memory reclamation.
//!
//! # Design
//!
//! `EpochGuard` is a zero-sized type that schedules destruction using the global
//! epoch collector. Collections parameterized with `EpochGuard` get epoch-based
//! memory reclamation:
//!
//! ```text
//! SortedList<i32, EpochGuard>
//!     │
//!     └── Uses crossbeam-epoch for memory safety
//! ```
//!
//! # Example
//!
//! ```rust,ignore
//! use starfish_core::data_structures::{SortedList, SortedCollection};
//! use starfish_crossbeam::EpochGuard;
//!
//! let list: SortedList<i32, EpochGuard> = SortedList::new();
//!
//! // All operations use epoch-based reclamation
//! list.insert(42);
//! list.insert(17);
//!
//! if let Some(val) = list.find(&42) {
//!     println!("Found: {}", *val);
//! }
//!
//! list.delete(&42);
//! ```

use crossbeam_epoch::{self as epoch, Guard as CrossbeamGuard};
use starfish_core::guard::Guard;
use std::marker::PhantomData;
use std::ops::Deref;

/// Epoch-based memory reclamation guard.
///
/// This guard uses crossbeam-epoch to safely defer node destruction.
/// Nodes are not freed until all threads have advanced past the epoch
/// in which they were removed.
///
/// # Design
///
/// Unlike `DeferredGuard` which stores pending destructions, `EpochGuard`
/// is a zero-sized type that schedules destruction using the global epoch
/// collector. This allows it to be stored in collections without making
/// them non-Send/non-Sync.
///
/// When `defer_destroy` is called, it:
/// 1. Pins the current thread to the current epoch
/// 2. Schedules the destruction to run after all threads have advanced
/// 3. Unpins immediately (the destruction is managed globally)
///
/// # Performance
///
/// - **Pin overhead**: Very low (thread-local check)
/// - **Reclamation**: Batched, amortized O(1) per node
/// - **Memory**: May accumulate during long-running operations
///
/// # Thread Safety
///
/// `EpochGuard` is `Send` and `Sync` - it can be safely shared across threads.
///
/// Lists, tries and split-ordered hash maps require `Send + 'static` keys
/// and values. The global collector can run destructors on another thread
/// after the collection has been dropped.
///
/// Static references work both as elements and inside a value with a destructor.
///
/// ```no_run
/// use starfish_core::data_structures::{Pair, SkipList};
/// use starfish_crossbeam::EpochGuard;
///
/// struct Borrowed<'a>(&'a str);
/// impl Drop for Borrowed<'_> {
///     fn drop(&mut self) { println!("{}", self.0); }
/// }
/// fn make() -> SkipList<Pair<i32, Borrowed<'static>>, EpochGuard> {
///     SkipList::new()
/// }
/// fn keep(list: SkipList<&'static str, EpochGuard>) -> SkipList<&'static str, EpochGuard> {
///     list
/// }
/// let _ = make();
/// let _ = keep(SkipList::new());
/// ```
///
/// A shorter borrow could expire before the collector runs.
///
/// ```compile_fail
/// use starfish_core::data_structures::{Pair, SkipList};
/// use starfish_crossbeam::EpochGuard;
///
/// struct Borrowed<'a>(&'a str);
/// impl Drop for Borrowed<'_> {
///     fn drop(&mut self) { println!("{}", self.0); }
/// }
/// fn make<'a>() -> SkipList<Pair<i32, Borrowed<'a>>, EpochGuard> {
///     SkipList::new()
/// }
/// ```
///
/// The element type stays invariant after construction. A list of static
/// references cannot be reused to insert shorter-lived references.
///
/// ```compile_fail
/// use starfish_core::data_structures::SkipList;
/// use starfish_crossbeam::EpochGuard;
///
/// fn shorten<'a>(list: SkipList<&'static str, EpochGuard>) -> SkipList<&'a str, EpochGuard> {
///     list
/// }
/// ```
///
/// Thread-bound payloads are rejected by both explicit and default construction.
///
/// ```compile_fail,E0277
/// use starfish_core::data_structures::{MapEntry, SkipList};
/// use starfish_crossbeam::EpochGuard;
/// use std::rc::Rc;
///
/// let _ = SkipList::<MapEntry<i32, Rc<i32>>, _>::with_guard(EpochGuard::new());
/// ```
///
/// ```compile_fail,E0277
/// use starfish_core::data_structures::SkipList;
/// use starfish_crossbeam::EpochGuard;
/// use std::rc::Rc;
///
/// let _: SkipList<Rc<i32>, EpochGuard> = Default::default();
/// ```
///
/// The same constraints apply to sorted lists, hash maps and tries. Each
/// constructor checks the payload that the collection hands to this guard.
///
/// ```compile_fail
/// use starfish_core::data_structures::SortedList;
/// use starfish_crossbeam::EpochGuard as G;
/// use std::rc::Rc;
/// let _ = SortedList::<Rc<u32>, _>::with_guard(G::default());
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::SplitOrderedHashMap;
/// use starfish_crossbeam::EpochGuard as G;
/// use std::rc::Rc;
/// let _ = SplitOrderedHashMap::<u32, Rc<u32>, _>::with_hasher_capacity_and_guard(
///     std::collections::hash_map::RandomState::new(), 16, G::default(),
/// );
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::{Pair, SkipTrie};
/// use starfish_crossbeam::EpochGuard as G;
/// use std::rc::Rc;
/// let _ = SkipTrie::<Pair<u32, Rc<u32>>, _>::with_universe_size_and_guard(16, G::default());
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::YFastTrie;
/// use starfish_crossbeam::EpochGuard as G;
/// use std::rc::Rc;
/// let _ = YFastTrie::<u32, Rc<u32>, _>::with_bucket_max_and_guard(8, G::default());
/// ```
///
/// A borrowed value cannot escape through a constructor with a shorter lifetime.
///
/// ```compile_fail
/// use starfish_core::data_structures::SortedList;
/// use starfish_crossbeam::EpochGuard as G;
/// fn make<'a>() -> SortedList<&'a str, G> {
///     SortedList::new()
/// }
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::SplitOrderedHashMap;
/// use starfish_crossbeam::EpochGuard as G;
/// fn make<'a>() -> SplitOrderedHashMap<u32, &'a str, G> {
///     Default::default()
/// }
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::{Pair, SkipTrie};
/// use starfish_crossbeam::EpochGuard as G;
/// fn make<'a>() -> SkipTrie<Pair<u32, &'a str>, G> {
///     SkipTrie::with_universe_size(16)
/// }
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::YFastTrie;
/// use starfish_crossbeam::EpochGuard as G;
/// fn make<'a>() -> YFastTrie<u32, &'a str, G> {
///     YFastTrie::with_guard(G::default())
/// }
/// ```
#[derive(Clone, Copy, Default)]
pub struct EpochGuard {
    // Zero-sized - all state is in the global epoch collector
}

impl EpochGuard {
    /// Create a new epoch guard.
    ///
    /// This is a no-op since EpochGuard is stateless - the actual pinning
    /// happens when operations are performed.
    pub fn new() -> Self {
        EpochGuard {}
    }
}

/// A reference protected by an epoch guard.
///
/// This struct bundles an epoch guard with a reference to ensure the reference
/// cannot outlive the guard. When the `EpochRef` is dropped, the guard is
/// unpinned, allowing epoch-based garbage collection to proceed.
///
/// # Thread affinity
///
/// `EpochRef` is deliberately not [`Send`]. Crossbeam's guard is attached to
/// the participant that pinned the current thread and must be dropped on that
/// same thread. Shared access is allowed when `T: Sync`, but ownership cannot
/// cross a thread boundary.
///
pub struct EpochRef<'a, T> {
    _guard: CrossbeamGuard,
    reference: &'a T,
    _thread_bound: PhantomData<*const ()>,
}

impl<'a, T> EpochRef<'a, T> {
    /// Create a new epoch-protected reference.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - The reference points to valid data
    /// - The guard protects access to that data
    /// - The data won't be freed while the guard is pinned
    ///
    pub(crate) unsafe fn new(guard: CrossbeamGuard, reference: &'a T) -> Self {
        EpochRef {
            _guard: guard,
            reference,
            _thread_bound: PhantomData,
        }
    }

    /// Get the inner reference.
    pub fn get(&self) -> &T {
        self.reference
    }
}

impl<T> Deref for EpochRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.reference
    }
}

impl<T: std::fmt::Display> std::fmt::Display for EpochRef<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reference)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for EpochRef<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EpochRef({:?})", self.reference)
    }
}

// SAFETY: sharing `&EpochRef` only exposes `&T`, which requires `T: Sync`.
// The private Crossbeam guard is neither accessed nor moved through a shared
// reference, and `EpochRef` itself is structurally !Send, so its destructor
// still runs on the thread that created the guard.
unsafe impl<T: Sync> Sync for EpochRef<'_, T> {}

// EpochGuard is Send and Sync since it's stateless (zero-sized)
unsafe impl Send for EpochGuard {}
unsafe impl Sync for EpochGuard {}

// SAFETY: a global collector participant may destroy T on another thread
// after the collection drops. Send and 'static permit both.
unsafe impl<T: Send + 'static> starfish_core::Reclaims<T> for EpochGuard {}

impl Guard for EpochGuard {
    type GuardedRef<'a, T: 'a> = EpochRef<'a, T>;

    /// For EpochGuard, ReadGuard is an actual crossbeam epoch guard
    /// that pins the current thread for the duration of reads.
    type ReadGuard = CrossbeamGuard;

    fn pin(&self) -> Self::ReadGuard {
        // The instance context is unused: crossbeam-epoch pins the global
        // collector, so every EpochGuard shares one reclamation domain.
        epoch::pin()
    }

    fn repin(guard: &mut Self::ReadGuard) {
        guard.repin();
    }

    unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N)) {
        // Pin the current thread, schedule destruction, then unpin
        // The destruction will happen after all threads have advanced past
        // the current epoch. Per the Guard contract, the callback is
        // TLS-independent and may unwind on whichever collector participant
        // eventually invokes it. `starfish-crossbeam/Cargo.toml` requires
        // crossbeam-epoch >= 0.9.21 (re-vetted against 0.9.21): its Bag::drop
        // replaces the current callback before invoking it, does not catch a
        // panic, and therefore propagates from that arbitrary participant call
        // site while later callbacks in the same bag may remain
        // unexecuted/leaked.
        let guard = epoch::pin();
        unsafe {
            guard.defer_unchecked(move || {
                dealloc(node);
            });
        }
        // guard dropped here - unpins the thread
    }

    unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T> {
        // The caller's existing pin protects `ptr` until this new, overlapping
        // item-owned pin is established. The instance context is unused: all
        // EpochGuards share crossbeam's global collector, so the caller's pin
        // and this one are always in the same domain.
        let new_guard = epoch::pin();
        unsafe { EpochRef::new(new_guard, &*ptr) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    assert_not_impl_any!(EpochRef<'static, i32>: Send);
    assert_impl_all!(EpochRef<'static, i32>: Sync);

    #[test]
    fn test_epoch_guard_basic() {
        // EpochGuard::default() creates a zero-sized guard for storage
        let guard = EpochGuard::default();

        // Create some test data
        let boxed = Box::new(42i32);
        let ptr = Box::into_raw(boxed);

        // Defer destruction - this pins internally
        unsafe {
            guard.defer_destroy(ptr, |p| {
                drop(Box::from_raw(p));
            });
        }

        // Node scheduled for reclamation via global epoch collector
    }

    #[test]
    fn test_epoch_ref() {
        let value = 42;
        let guard = EpochGuard::default();
        // pin() returns a CrossbeamGuard for read protection
        let _read_guard = guard.pin();

        unsafe {
            let guarded = guard.make_ref(&value);
            assert_eq!(*guarded, 42);
            assert_eq!(guarded.get(), &42);
        }
    }

    #[test]
    fn test_epoch_ref_display() {
        let value = 42;
        let guard = EpochGuard::default();
        let _read_guard = guard.pin();

        unsafe {
            let guarded = guard.make_ref(&value);
            assert_eq!(format!("{}", guarded), "42");
            assert_eq!(format!("{:?}", guarded), "EpochRef(42)");
        }
    }

    #[test]
    fn test_multiple_deferred() {
        // Multiple defer_destroy calls via the stored guard
        let guard = EpochGuard::default();

        let boxed1 = Box::new(1i32);
        let boxed2 = Box::new(2i32);
        let ptr1 = Box::into_raw(boxed1);
        let ptr2 = Box::into_raw(boxed2);

        unsafe {
            guard.defer_destroy(ptr1, |p| drop(Box::from_raw(p)));
            guard.defer_destroy(ptr2, |p| drop(Box::from_raw(p)));
        }
    }

    #[test]
    fn test_epoch_guard_repin() {
        let mut read_guard = EpochGuard::default().pin();
        EpochGuard::repin(&mut read_guard);
    }

    /// Pins the panic policy documented by `EpochGuard::defer_destroy` to the
    /// behavior of the vetted crossbeam-epoch dependency. Re-vetted against
    /// 0.9.21 (the minimum required in `Cargo.toml`): a bag replaces a
    /// callback before invoking it, so a panic propagates once and the
    /// callback cannot be retried by a later collection pass. Revisit this
    /// version guard whenever crossbeam-epoch is upgraded.
    #[test]
    fn crossbeam_deferred_panic_propagates_exactly_once() {
        let collector = epoch::Collector::new();
        let handle = collector.register();
        let calls = Arc::new(AtomicUsize::new(0));

        {
            let guard = handle.pin();
            let callback_calls = Arc::clone(&calls);
            // SAFETY: The callback owns all captured state, is Send + 'static,
            // and may be invoked by any participant in this private collector.
            unsafe {
                guard.defer_unchecked::<_, ()>(move || {
                    callback_calls.fetch_add(1, Ordering::SeqCst);
                    panic!("intentional crossbeam deferred callback panic");
                });
            }
            guard.flush();
        }

        let mut observed_panic = false;
        for _ in 0..128 {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let guard = handle.pin();
                guard.flush();
            }));
            if result.is_err() {
                assert!(
                    !observed_panic,
                    "resolved crossbeam-epoch (vetted at 0.9.21) retried a deferred callback after panic"
                );
                observed_panic = true;
            }
        }

        assert!(
            observed_panic,
            "resolved crossbeam-epoch (vetted at 0.9.21) did not propagate the deferred callback panic"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
