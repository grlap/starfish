//! Deferred guard implementation for testing.
//!
//! This module provides `DeferredGuard`, a simple guard implementation that
//! defers all node destruction until the guard is dropped.

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Mutex;

use super::{Guard, ReclaimPanics};

/// A simple guard that defers all node destruction until the guard is dropped.
///
/// This is useful for testing where you want predictable destruction timing.
/// Not suitable for production use in long-running applications as memory
/// will accumulate until the guard is dropped.
///
/// # Thread Safety
///
/// `DeferredGuard` uses a `Mutex` internally to safely collect nodes from
/// multiple threads. The nodes are freed when the guard is dropped.
///
pub struct DeferredGuard {
    deferred: Mutex<Vec<DeferredNode>>,
    #[cfg(debug_assertions)]
    seen: Mutex<HashSet<usize>>,
}

struct DeferredNode {
    ptr: *mut (),
    dealloc: unsafe fn(*mut ()),
}

// Safety: DeferredNode is Send because we only store the pointer
// and deallocation function, and ensure proper synchronization via Mutex
unsafe impl Send for DeferredNode {}

impl DeferredGuard {
    /// Count retirements of a specific allocation before the guard frees it.
    #[cfg(test)]
    pub(crate) fn deferred_count<N>(&self, ptr: *mut N) -> usize {
        self.deferred
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.ptr == ptr.cast())
            .count()
    }

    /// Create a new deferred guard.
    pub fn new() -> Self {
        DeferredGuard {
            deferred: Mutex::new(Vec::new()),
            #[cfg(debug_assertions)]
            seen: Mutex::new(HashSet::new()),
        }
    }
}

impl Default for DeferredGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DeferredGuard {
    fn drop(&mut self) {
        let nodes = self.deferred.get_mut().unwrap();

        // Check for duplicates before freeing
        let mut seen: HashSet<usize> = HashSet::new();
        let mut dup_count = 0;
        for (i, node) in nodes.iter().enumerate() {
            let addr = node.ptr as usize;
            if !seen.insert(addr) {
                dup_count += 1;
                if dup_count <= 5 {
                    // Find first occurrence
                    let first_idx = nodes.iter().position(|n| n.ptr as usize == addr).unwrap();
                    eprintln!(
                        "DUPLICATE #{}: ptr={:#x} first_at_idx={} dup_at_idx={}",
                        dup_count, addr, first_idx, i
                    );
                }
            }
        }
        if dup_count > 0 {
            eprintln!(
                "Total duplicates: {}, total nodes: {}",
                dup_count,
                nodes.len()
            );
            panic!("Found {} duplicate pointer(s) in deferred list", dup_count);
        }

        let mut panics = ReclaimPanics::new();
        for node in nodes.drain(..) {
            panics.run(|| {
                // SAFETY: Each pointer was registered exactly once via
                // `defer_destroy`, guaranteed by the runtime duplicate check
                // above. The `dealloc` function matches the original type via
                // the transmute at registration.
                unsafe {
                    (node.dealloc)(node.ptr);
                }
            });
        }

        // During normal cleanup, finish every deferred callback before
        // propagating the first panic. If this Drop already runs during an
        // unwind, ReclaimPanics reports the first callback panic and aborts
        // immediately; the process must not continue in a potentially corrupt
        // state or run further user destructors.
        panics.finish();
    }
}

/// A simple reference wrapper for DeferredGuard.
///
/// Since DeferredGuard defers all destruction until drop, references
/// are always valid while the guard exists.
///
pub struct DeferredRef<'a, T> {
    data: &'a T,
}

impl<'a, T> DeferredRef<'a, T> {
    /// Create a new deferred reference.
    pub fn new(data: &'a T) -> Self {
        DeferredRef { data }
    }
}

impl<T> Deref for DeferredRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.data
    }
}

// SAFETY: the list owns this guard and drains its private queue on drop.
// The list's own Send and Sync bounds also cover the queued payloads.
unsafe impl<T> super::Reclaims<T> for DeferredGuard {}

impl Guard for DeferredGuard {
    type GuardedRef<'a, T: 'a> = DeferredRef<'a, T>;

    /// For DeferredGuard, ReadGuard is a no-op since all nodes are protected
    /// until the collection's stored guard drops.
    type ReadGuard = ();

    fn pin(&self) -> Self::ReadGuard {
        // No-op for DeferredGuard - protection is provided by the stored
        // guard; the instance context is unused because this strategy has no
        // per-domain state.
    }

    fn repin(_: &mut Self::ReadGuard) {
        // No-op: deferred reclamation has no epoch state to refresh.
    }

    unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N)) {
        #[cfg(debug_assertions)]
        {
            let addr = node as usize;
            let mut seen = self.seen.lock().unwrap();
            if !seen.insert(addr) {
                panic!("DUPLICATE defer_destroy at {:#x}", addr);
            }
        }

        // Per the Guard contract, `dealloc` is TLS-independent and may unwind;
        // DeferredGuard invokes every queued callback before propagating the
        // first panic from whichever thread eventually drops the stored guard.
        let node = DeferredNode {
            ptr: node as *mut (),
            // SAFETY: `*mut N` and `*mut ()` have the same size and ABI (both are thin
            // pointers), so transmuting `fn(*mut N)` to `fn(*mut ())` is valid. The erased
            // pointer will only be passed back to this function, which was created for type N.
            dealloc: unsafe {
                std::mem::transmute::<unsafe fn(*mut N), unsafe fn(*mut ())>(dealloc)
            },
        };
        self.deferred.lock().unwrap().push(node);
    }

    unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T> {
        // SAFETY: The caller's active read guard represents the collection guard
        // that defers destruction until after `'a`, or the caller otherwise
        // guarantees that `ptr` remains valid for `'a`. The instance context
        // is unused: protection comes from the stored guard's lifetime.
        DeferredRef::new(unsafe { &*ptr })
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering as CmpOrdering;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::data_structures::{SortedCollection, SortedList};

    #[test]
    fn test_deferred_guard_basic() {
        let guard = DeferredGuard::default();

        // Create some test data
        let boxed = Box::new(42i32);
        let ptr = Box::into_raw(boxed);

        // Defer destruction
        // SAFETY: `ptr` was obtained from `Box::into_raw` above and has not been freed,
        // and the dealloc closure reconstructs the original `Box` to free it.
        unsafe {
            guard.defer_destroy(ptr, |p| {
                drop(Box::from_raw(p));
            });
        }

        // Guard dropped here, node should be freed
    }

    #[test]
    fn test_deferred_ref() {
        let value = 42;
        let guard = DeferredGuard::default();
        guard.pin(); // ReadGuard is a no-op () for this strategy

        // SAFETY: the no-op read guard is active, and `value` remains live for the
        // full lifetime of the returned reference.
        unsafe {
            let guarded = guard.make_ref(&value);
            assert_eq!(*guarded, 42);
        }
    }

    #[test]
    fn test_multiple_deferred_nodes() {
        let guard = DeferredGuard::default();

        for i in 0..10 {
            let boxed = Box::new(i);
            let ptr = Box::into_raw(boxed);
            // SAFETY: `ptr` was obtained from `Box::into_raw` on the line above and is
            // unique (each loop iteration creates a new allocation).
            unsafe {
                guard.defer_destroy(ptr, |p| {
                    drop(Box::from_raw(p));
                });
            }
        }
        // All 10 nodes freed when guard drops
    }

    #[test]
    fn test_repin_is_noop() {
        DeferredGuard::repin(&mut ());
    }

    #[test]
    fn panicking_deallocator_does_not_skip_later_callbacks() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);

        unsafe fn destroy_then_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            panic!("expected destructor panic");
        }

        unsafe fn destroy_and_count(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        DESTROYED.store(0, Ordering::SeqCst);
        let guard = DeferredGuard::default();
        // SAFETY: Both pointers are unique Box allocations transferred to the
        // guard, and each callback reconstructs its matching Box exactly once.
        unsafe {
            guard.defer_destroy(Box::into_raw(Box::new(1)), destroy_then_panic);
            guard.defer_destroy(Box::into_raw(Box::new(2)), destroy_and_count);
        }

        let panic = catch_unwind(AssertUnwindSafe(|| drop(guard)));
        assert!(panic.is_err(), "the first deallocator panic must propagate");
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "later deferred callbacks must still run"
        );
    }

    #[test]
    fn panicking_deallocator_during_unwind_aborts() {
        const CHILD_ENV: &str = "STARFISH_RECLAMATION_PANIC_DURING_UNWIND_CHILD";
        const TEST_NAME: &str =
            "guard::deferred_guard::tests::panicking_deallocator_during_unwind_aborts";
        const FIRST_CALLBACK_MARKER: &str = "first reclamation callback ran";
        const LATER_CALLBACK_MARKER: &str = "later reclamation callback ran";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = Command::new(std::env::current_exe().expect("test executable must exist"))
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_ENV, "1")
                .output()
                .expect("during-unwind reclamation child must start");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert!(
                !output.status.success(),
                "during-unwind reclamation child unexpectedly survived\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                stderr.contains(FIRST_CALLBACK_MARKER),
                "first callback did not run before abort\nstderr:\n{stderr}"
            );
            assert!(
                stderr.contains(
                    "reclamation callback panicked during unwind; aborting: expected destructor panic"
                ),
                "missing fail-fast reclamation diagnostic\nstderr:\n{stderr}"
            );
            assert!(
                !stderr.contains(LATER_CALLBACK_MARKER),
                "later callback ran after the fail-fast boundary\nstderr:\n{stderr}"
            );
            return;
        }

        unsafe fn destroy_then_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            eprintln!("{FIRST_CALLBACK_MARKER}");
            panic!("expected destructor panic");
        }

        unsafe fn destroy_later(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            eprintln!("{LATER_CALLBACK_MARKER}");
        }

        struct DropGuard(Option<DeferredGuard>);

        impl Drop for DropGuard {
            fn drop(&mut self) {
                drop(self.0.take());
            }
        }

        let panic = catch_unwind(AssertUnwindSafe(|| {
            let guard = DeferredGuard::default();
            // SAFETY: Both pointers are unique Box allocations transferred to
            // their matching callbacks exactly once. The first callback aborts
            // before the second callback can run during the outer unwind.
            unsafe {
                guard.defer_destroy(Box::into_raw(Box::new(1)), destroy_then_panic);
                guard.defer_destroy(Box::into_raw(Box::new(2)), destroy_later);
            }
            let _drop_during_unwind = DropGuard(Some(guard));
            panic!("outer panic");
        }));

        // This is reachable only if the fail-fast policy regresses. Let the
        // child pass so the parent detects the unexpected successful exit.
        assert!(panic.is_err(), "the original panic must still propagate");
    }

    #[test]
    fn safe_collection_delete_allows_a_panicking_user_destructor() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);

        struct PanicKey {
            id: u64,
            panic_on_drop: bool,
        }

        impl PartialEq for PanicKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }

        impl Eq for PanicKey {}

        impl PartialOrd for PanicKey {
            fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for PanicKey {
            fn cmp(&self, other: &Self) -> CmpOrdering {
                self.id.cmp(&other.id)
            }
        }

        impl Drop for PanicKey {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
                if self.panic_on_drop {
                    panic!("expected user destructor panic");
                }
            }
        }

        DROPS.store(0, Ordering::SeqCst);
        let list: SortedList<PanicKey, DeferredGuard> = SortedList::new();
        assert!(list.insert(PanicKey {
            id: 1,
            panic_on_drop: true,
        }));
        let query = PanicKey {
            id: 1,
            panic_on_drop: false,
        };
        assert!(list.delete(&query), "safe deletion must retire the node");
        drop(query);

        let panic = catch_unwind(AssertUnwindSafe(|| drop(list)));
        assert!(panic.is_err(), "the user destructor panic must propagate");
        assert_eq!(
            DROPS.load(Ordering::SeqCst),
            2,
            "both the lookup key and retired collection value must be dropped"
        );
    }
}
