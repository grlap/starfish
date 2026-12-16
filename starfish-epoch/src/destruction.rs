//! Non-intrusive deferred-destruction bags.
//!
//! Unlike the intrusive path in `crate::deferred` — which requires the value
//! to be dropped up front and immediately reuses the freed object's first 16
//! bytes for bookkeeping — this path stores `(node, destroy fn)` entries in
//! **side memory** and leaves the retired object completely untouched until
//! its epoch quiesces (E+2). That is the contract lock-free collections need:
//! concurrent pinned readers may still traverse a retired node (its keys and
//! marked next pointers) until no pin from its epoch remains.
//!
//! Key types:
//! - [`DeferredDestruction`] — one entry: node pointer + typed destroy fn +
//!   monomorphized invoker
//! - [`DestructionSegment`] / [`DestructionList`] — chunked storage
//!   (one ~1 KiB allocation per [`SEGMENT_CAPACITY`] retirements)
//! - [`DestructionGenerations`] — three lists cycling through epochs with the
//!   same `epoch % 3` rotation as the intrusive bags
//!
//! # Type erasure without transmute
//!
//! The destroy fn arrives as a runtime value of type `unsafe fn(*mut N)`.
//! We never transmute it and never call through a mismatched fn-pointer
//! type. Instead, the entry contains a `MaybeUninit<unsafe fn(*mut u8)>`
//! used purely as fn-pointer-sized **storage**: `defer::<N>` writes the
//! typed value with `ptr::write(slot.cast::<unsafe fn(*mut N)>(), destroy)`
//! and stores the monomorphized `invoke_typed::<N>`, which reads the slot
//! back as the **exact same type** and calls it. All function pointers share
//! size and alignment, so the slot always fits; the round trip is a plain
//! fn-pointer copy through memory — fully defined behavior.
//!
//! # Destroy-fn contract
//!
//! - Called exactly once, on reclaim.
//! - The node is not read or written by this module before then.
//! - Must fully destroy and free the node (`drop_in_place` + dealloc, or
//!   whatever the caller's fn does).
//! - May unwind (an unconstrained user value's destructor can panic). During
//!   normal execution, the reclaim walk catches each callback panic, finishes
//!   every detached entry, frees the segment storage, then resumes the first
//!   panic. A three-generation owner uses one accumulator across all of its
//!   lists, including from its own `Drop`, so sibling list drops remain one
//!   normal reclamation batch. A callback that panics before freeing its own
//!   node may still leak that node. If a callback panics while reclamation is already running
//!   during another unwind, the process reports the failure and aborts
//!   immediately without invoking later callbacks; continuing from potentially
//!   corrupt destructor state is not supported.
//! - May run on a thread other than the deferring reactor (domain teardown
//!   and handle-drop bulk-free), so it must not rely on reactor TLS.
//! - During ordinary reactor-side catch-up, may re-enter epoch APIs. Reclaim
//!   detaches the callback batch and finishes the old intrusive-bag pass
//!   before invocation, so nested pin/defer operations cannot alias or be
//!   swept by the outer pass. Re-entry during terminal close/teardown drains
//!   is unsupported.

use std::mem::{MaybeUninit, align_of, size_of};
use std::ptr::{self, null_mut};

pub(crate) use starfish_core::guard::ReclaimPanics;

use crate::deferred::{epoch_distance, next_epoch};

/// Fn-pointer-sized storage slot. The value stored is an
/// `unsafe fn(*mut N)` for the `N` of the defer call; it is only ever read
/// back as that exact type by the entry's monomorphized `invoke`.
type ErasedDestroySlot = MaybeUninit<unsafe fn(*mut u8)>;

pub(crate) struct DeferredDestruction {
    node: *mut u8,
    destroy: ErasedDestroySlot,
    invoke: unsafe fn(*mut u8, *const ErasedDestroySlot),
}

impl DeferredDestruction {
    fn new<N>(node: *mut N, destroy: unsafe fn(*mut N)) -> Self {
        const {
            assert!(
                size_of::<unsafe fn(*mut N)>() == size_of::<ErasedDestroySlot>(),
                "typed destroy fn must fit the erased storage slot"
            );
            assert!(
                align_of::<unsafe fn(*mut N)>() <= align_of::<ErasedDestroySlot>(),
                "typed destroy fn alignment must fit the erased storage slot"
            );
        }
        let mut slot: ErasedDestroySlot = MaybeUninit::uninit();
        // SAFETY: The inline const assertions compile-check that the typed
        // fn pointer fits this slot. It is read back only by
        // `invoke_typed::<N>` below, with the same type written here.
        unsafe {
            ptr::write(slot.as_mut_ptr().cast::<unsafe fn(*mut N)>(), destroy);
        }
        DeferredDestruction {
            node: node.cast::<u8>(),
            destroy: slot,
            invoke: invoke_typed::<N>,
        }
    }

    fn new_raw(node: *mut u8, destroy: unsafe fn(*mut u8)) -> Self {
        Self::new::<u8>(node, destroy)
    }

    // Runs the destroy fn. Consumes the entry logically; the caller must not
    // invoke it twice.
    //
    unsafe fn run(&self) {
        // SAFETY: `invoke` is `invoke_typed::<N>` for the same `N` the entry
        // was built with, and `destroy` holds a valid `unsafe fn(*mut N)`.
        unsafe { (self.invoke)(self.node, &self.destroy) }
    }
}

// Monomorphized invoker: recovers the typed destroy fn from the storage slot
// with the exact type it was written as, then calls it.
//
unsafe fn invoke_typed<N>(node: *mut u8, slot: *const ErasedDestroySlot) {
    // SAFETY: the slot was initialized by `DeferredDestruction::new::<N>`
    // with a value of type `unsafe fn(*mut N)`; reading it back with the
    // identical type is a plain fn-pointer copy through memory.
    let destroy = unsafe { ptr::read(slot.cast::<unsafe fn(*mut N)>()) };
    // SAFETY: `node` is the pointer passed to `new::<N>`, cast back to its
    // original type. The destroy contract (exactly-once, node untouched
    // until now) is upheld by DestructionList.
    unsafe { destroy(node.cast::<N>()) }
}

/// Entries per segment: 42 × 24-byte entries + 16-byte header = 1024 bytes.
const SEGMENT_CAPACITY: usize = 42;

pub(crate) struct DestructionSegment {
    next: *mut DestructionSegment,
    len: usize,
    entries: [MaybeUninit<DeferredDestruction>; SEGMENT_CAPACITY],
}

impl DestructionSegment {
    fn new(next: *mut DestructionSegment) -> Box<Self> {
        Box::new(DestructionSegment {
            next,
            len: 0,
            entries: [const { MaybeUninit::uninit() }; SEGMENT_CAPACITY],
        })
    }
}

/// Chunked list of deferred destructions. Owner-thread only (no atomics);
/// the head segment has spare capacity, full segments hang off `next`.
pub(crate) struct DestructionList {
    pub(crate) head: *mut DestructionSegment,
}

impl DestructionList {
    pub(crate) fn new() -> Self {
        DestructionList { head: null_mut() }
    }

    fn push(&mut self, entry: DeferredDestruction) {
        // SAFETY: `head` is either null or a segment allocated by `push` and
        // exclusively owned by this list.
        unsafe {
            if self.head.is_null() || (*self.head).len == SEGMENT_CAPACITY {
                self.head = Box::into_raw(DestructionSegment::new(self.head));
            }
            let segment = &mut *self.head;
            segment.entries[segment.len].write(entry);
            segment.len += 1;
        }
    }

    pub(crate) fn defer<N>(&mut self, node: *mut N, destroy: unsafe fn(*mut N)) {
        self.push(DeferredDestruction::new(node, destroy));
    }

    pub(crate) fn defer_raw(&mut self, node: *mut u8, destroy: unsafe fn(*mut u8)) {
        self.push(DeferredDestruction::new_raw(node, destroy));
    }

    // During normal execution, runs every stored destroy fn exactly once and
    // frees every segment while collecting (rather than immediately
    // propagating) the first panic. A callback panic during an existing unwind
    // aborts immediately, before any later callback or segment cleanup.
    fn reclaim_into(&mut self, panics: &mut ReclaimPanics) {
        let mut segment = self.head;
        self.head = null_mut();
        while !segment.is_null() {
            // SAFETY: each segment was allocated by `push` via Box::into_raw
            // and is reclaimed exactly once; entries 0..len were fully
            // initialized by `push`.
            let boxed = unsafe { Box::from_raw(segment) };
            for entry in &boxed.entries[..boxed.len] {
                panics.run(|| {
                    // SAFETY: Entries 0..len are initialized, and this
                    // detached list is their unique exactly-once owner.
                    unsafe { entry.assume_init_ref().run() };
                });
            }
            segment = boxed.next;
        }
    }

    // During normal execution, runs every stored destroy fn exactly once,
    // frees the segments, resets the list, and only then propagates the first
    // callback panic. A nested-unwind callback panic aborts immediately.
    pub(crate) fn reclaim(&mut self) {
        let mut panics = ReclaimPanics::new();
        self.reclaim_into(&mut panics);
        panics.finish();
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.head.is_null()
    }
}

impl Default for DestructionList {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DestructionList {
    fn drop(&mut self) {
        self.reclaim();
    }
}

/// Three destruction lists cycling through epochs — identical rotation to
/// `crate::deferred::EpochGenerations`: entries tagged at epoch E go into
/// slot `E % 3` and are reclaimed once the domain epoch reaches E+2.
pub(crate) struct DestructionGenerations {
    pub(crate) bags: [DestructionList; 3],
}

/// Detached destruction lists whose callbacks can run without retaining a
/// mutable borrow of the originating counter's generations.
pub(crate) struct DestructionReclaimBatch {
    bags: [DestructionList; 3],
}

impl DestructionReclaimBatch {
    pub(crate) fn reclaim(mut self) {
        let mut panics = ReclaimPanics::new();
        self.reclaim_into(&mut panics);
        panics.finish();
    }

    pub(crate) fn reclaim_into(&mut self, panics: &mut ReclaimPanics) {
        for bag in &mut self.bags {
            bag.reclaim_into(panics);
        }
    }
}

impl Drop for DestructionReclaimBatch {
    fn drop(&mut self) {
        let mut panics = ReclaimPanics::new();
        self.reclaim_into(&mut panics);
        panics.finish();
    }
}

impl DestructionGenerations {
    pub(crate) fn new() -> Self {
        DestructionGenerations {
            bags: [
                DestructionList::new(),
                DestructionList::new(),
                DestructionList::new(),
            ],
        }
    }

    pub(crate) fn defer<N>(&mut self, epoch: u32, node: *mut N, destroy: unsafe fn(*mut N)) {
        self.bags[epoch as usize % 3].defer(node, destroy);
    }

    pub(crate) fn defer_raw(&mut self, epoch: u32, node: *mut u8, destroy: unsafe fn(*mut u8)) {
        self.bags[epoch as usize % 3].defer_raw(node, destroy);
    }

    // Detaches every destruction bag that became safe since `old_epoch`.
    // The caller must end this mutable borrow before invoking callbacks via
    // DestructionReclaimBatch::reclaim.
    pub(crate) fn take_reclaimable(
        &mut self,
        old_epoch: u32,
        current_epoch: u32,
    ) -> DestructionReclaimBatch {
        let mut detached = std::array::from_fn(|_| DestructionList::new());
        let advances = epoch_distance(old_epoch, current_epoch).min(3);
        let mut epoch = old_epoch;
        for destination in detached.iter_mut().take(advances as usize) {
            epoch = next_epoch(epoch);
            let source = ((epoch % 3) + 1) as usize % 3;
            *destination = std::mem::take(&mut self.bags[source]);
        }
        DestructionReclaimBatch { bags: detached }
    }

    // Detaches every pending destroy fn regardless of epoch (domain close /
    // teardown). The caller invokes the returned batch after this borrow
    // ends.
    pub(crate) fn take_all(&mut self) -> DestructionReclaimBatch {
        let mut detached = std::array::from_fn(|_| DestructionList::new());
        for (destination, source) in detached.iter_mut().zip(&mut self.bags) {
            *destination = std::mem::take(source);
        }
        DestructionReclaimBatch { bags: detached }
    }
}

impl Drop for DestructionGenerations {
    fn drop(&mut self) {
        // The three lists form one reclamation batch. Letting the array's
        // implicit drop glue destroy them independently would resume a panic
        // from the first list before the later lists had drained. A later
        // callback panic would then be mistaken for a genuinely nested-unwind
        // failure and abort the process.
        let mut panics = ReclaimPanics::new();
        for bag in &mut self.bags {
            bag.reclaim_into(&mut panics);
        }
        panics.finish();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::coordinator::Coordinator;

    use crate::deferred::MAX_ACTIVE_EPOCH;
    use crate::epoch::{Epoch, default_counter_ptr};
    use crate::token::EpochToken;

    use super::SEGMENT_CAPACITY;

    // Each test uses its own counter so parallel test execution cannot
    // interfere. Destroy fns are plain fns (no captures): they free the node
    // and bump the counter.
    macro_rules! destroy_counter {
        ($name:ident, $counter:ident) => {
            static $counter: AtomicUsize = AtomicUsize::new(0);
            unsafe fn $name(node: *mut u64) {
                // SAFETY: `node` was produced by Box::into_raw in the test and
                // this destroy fn runs exactly once.
                unsafe { drop(Box::from_raw(node)) };
                $counter.fetch_add(1, Ordering::SeqCst);
            }
        };
    }

    fn destruction_bag_is_empty(bag_index: usize) -> bool {
        let counter = default_counter_ptr();
        // SAFETY: Called on the owning reactor thread while the counter is
        // published; the owner-only borrow cannot race.
        unsafe { (*counter).destructions.bags[bag_index].is_empty() }
    }

    fn intrusive_bag_is_empty(bag_index: usize) -> bool {
        let counter = default_counter_ptr();
        // SAFETY: Called on the owning reactor thread while the counter is
        // published; the owner-only access cannot race.
        unsafe { (*counter).generations.bags[bag_index].head.is_null() }
    }

    fn default_pin_count() -> u32 {
        let counter = default_counter_ptr();
        // SAFETY: Called on the owning reactor while its default counter is
        // published; pin_count is an atomic field in that live allocation.
        unsafe { (*counter).pin_count.load(Ordering::Relaxed) }
    }

    /// A deferred destruction fires exactly once, exactly at E+2 — not after
    /// a single advance.
    #[test]
    fn destruction_reclaim_fires_exactly_at_e_plus_2() {
        destroy_counter!(destroy, DESTROYED);

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let token = Epoch::pin();
            let node = Box::into_raw(Box::new(7_u64));
            // SAFETY: `node` is unlinked (never shared) and destroyed only by
            // `destroy`, exactly once, at reclaim.
            unsafe { token.defer_destroy(node, destroy) };
            assert!(!destruction_bag_is_empty(1), "entry must be queued at E=1");
            drop(token);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin()); // observe E+1
            assert_eq!(
                DESTROYED.load(Ordering::SeqCst),
                0,
                "one advance must not reclaim"
            );

            assert!(Epoch::bump_epoch());
            let token = Epoch::pin(); // observe E+2 -> reclaim epoch-1 bag
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
            assert!(destruction_bag_is_empty(1));
            drop(token);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
    }

    /// A nested repin must not run destroy fns; the sole remaining pin's
    /// repin reclaims once the domain reaches E+2.
    #[test]
    fn nested_repin_does_not_run_destroy_fns() {
        destroy_counter!(destroy, DESTROYED);

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let outer = Epoch::pin();
            let mut inner = Epoch::pin();
            let node = Box::into_raw(Box::new(9_u64));
            // SAFETY: as in destruction_reclaim_fires_exactly_at_e_plus_2.
            unsafe { inner.defer_destroy(node, destroy) };

            assert!(Epoch::bump_epoch());
            assert_eq!(inner.repin(), 1);
            assert_eq!(
                DESTROYED.load(Ordering::SeqCst),
                0,
                "nested repin must not reclaim"
            );

            drop(outer);
            assert_eq!(inner.repin(), 2);
            assert!(Epoch::bump_epoch());
            assert_eq!(inner.repin(), 2);
            assert_eq!(
                DESTROYED.load(Ordering::SeqCst),
                1,
                "sole-pin repin must reclaim epoch-1 destructions at E+2"
            );
            assert!(destruction_bag_is_empty(1));
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
    }

    /// Pre-wrap destructions are reclaimed exactly after two post-wrap
    /// advances (ring length divisible by three keeps bag rotation aligned).
    #[test]
    fn destruction_bag_wraparound() {
        destroy_counter!(destroy, DESTROYED);

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            Epoch::with_instance(|epoch| {
                epoch
                    .default_domain
                    .current_epoch_index
                    .store(MAX_ACTIVE_EPOCH, Ordering::Release);
            });

            let token = Epoch::pin();
            assert_eq!(Epoch::local_epoch(), MAX_ACTIVE_EPOCH);
            let node = Box::into_raw(Box::new(11_u64));
            // SAFETY: as in destruction_reclaim_fires_exactly_at_e_plus_2.
            unsafe { token.defer_destroy(node, destroy) };
            assert!(!destruction_bag_is_empty(MAX_ACTIVE_EPOCH as usize % 3));
            drop(token);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin()); // observe 0
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 0);

            assert!(Epoch::bump_epoch());
            let token = Epoch::pin(); // observe 1 -> reclaim pre-wrap bag
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
            assert!(destruction_bag_is_empty(MAX_ACTIVE_EPOCH as usize % 3));
            drop(token);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
    }

    /// Pending destructions are drained when the domain's counters are torn
    /// down at coordinator-wide uninit, even if the epoch never advanced.
    #[test]
    fn destruction_bags_drained_on_teardown() {
        destroy_counter!(destroy, DESTROYED);

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let token = Epoch::pin();
            let node = Box::into_raw(Box::new(13_u64));
            // SAFETY: as in destruction_reclaim_fires_exactly_at_e_plus_2.
            unsafe { token.defer_destroy(node, destroy) };
            drop(token);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "teardown must drain pending destructions exactly once"
        );
    }

    /// More than two full segments, including a raw callback, must traverse
    /// every segment and destroy every node exactly once at E+2.
    #[test]
    fn segmented_and_raw_destructions_reclaim_exactly_once() {
        destroy_counter!(destroy, DESTROYED);
        static RAW_DESTROYED: AtomicUsize = AtomicUsize::new(0);

        unsafe fn destroy_raw(node: *mut u8) {
            // SAFETY: `node` was produced by Box::into_raw for a u64 below and
            // this callback is queued exactly once through defer_destroy_raw.
            unsafe { drop(Box::from_raw(node.cast::<u64>())) };
            RAW_DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let typed_count = SEGMENT_CAPACITY * 2 + 7;
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async move {
            let token = Epoch::pin();
            for value in 0..typed_count {
                let node = Box::into_raw(Box::new(value as u64));
                // SAFETY: every node is unlinked, uniquely owned by its queued
                // callback, and the callback does not unwind.
                unsafe { token.defer_destroy(node, destroy) };
            }
            let raw = Box::into_raw(Box::new(999_u64)).cast::<u8>();
            // SAFETY: raw was allocated as u64, remains unlinked, and is freed
            // exactly once by destroy_raw without unwinding.
            unsafe { token.defer_destroy_raw(raw, destroy_raw) };
            drop(token);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 0);
            assert_eq!(RAW_DESTROYED.load(Ordering::SeqCst), 0);

            assert!(Epoch::bump_epoch());
            let token = Epoch::pin();
            assert_eq!(DESTROYED.load(Ordering::SeqCst), typed_count);
            assert_eq!(RAW_DESTROYED.load(Ordering::SeqCst), 1);
            assert!(destruction_bag_is_empty(1));
            drop(token);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), typed_count);
        assert_eq!(RAW_DESTROYED.load(Ordering::SeqCst), 1);
    }

    /// User destruction may safely re-enter the owning epoch and defer a
    /// child. The reclaim pass must have detached its bags and published the
    /// observed epoch before invoking the callback.
    #[test]
    fn destruction_callback_can_reenter_epoch_and_defer() {
        struct Node {
            spawn_child: bool,
        }

        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn destroy(node: *mut Node) {
            // SAFETY: each node is allocated by Box::into_raw below and this
            // callback runs exactly once for it.
            let node = unsafe { Box::from_raw(node) };
            if node.spawn_child {
                let token = Epoch::pin();
                let child = Box::into_raw(Box::new(Node { spawn_child: false }));
                // SAFETY: child is unlinked, uniquely transferred to this
                // epoch, and destroy does not unwind.
                unsafe { token.defer_destroy(child, destroy) };
            }
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let token = Epoch::pin();
            let parent = Box::into_raw(Box::new(Node { spawn_child: true }));
            // SAFETY: parent is unlinked, uniquely transferred to this epoch,
            // and destroy does not unwind.
            unsafe { token.defer_destroy(parent, destroy) };
            drop(token);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert!(Epoch::bump_epoch());
            drop(Epoch::pin()); // parent callback queues child at current E
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert!(Epoch::bump_epoch());
            drop(Epoch::pin()); // child reaches E+2
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 2);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(DESTROYED.load(Ordering::SeqCst), 2);
    }

    /// A callback may retain a nested token after returning. The outer
    /// default-domain pin must add itself to that published depth rather than
    /// overwrite it with the zero observed before callback dispatch.
    #[test]
    fn destruction_callback_retained_pin_preserves_default_pin_depth() {
        thread_local! {
            static RETAINED_TOKEN: RefCell<Option<EpochToken>> = const { RefCell::new(None) };
        }

        unsafe fn destroy(node: *mut u64) {
            // SAFETY: `node` was produced by Box::into_raw below and this
            // callback is queued exactly once.
            unsafe { drop(Box::from_raw(node)) };
            RETAINED_TOKEN.with(|slot| {
                let previous = slot.borrow_mut().replace(Epoch::pin());
                assert!(previous.is_none(), "test retained more than one token");
            });
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let token = Epoch::pin();
            let node = Box::into_raw(Box::new(23_u64));
            // SAFETY: node is unlinked, uniquely transferred to this epoch,
            // and destroy does not unwind.
            unsafe { token.defer_destroy(node, destroy) };
            drop(token);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert!(Epoch::bump_epoch());

            let outer = Epoch::pin(); // callback retains a nested token
            let outer_depth = default_pin_count();
            drop(outer);
            let retained_depth = default_pin_count();

            let retained = RETAINED_TOKEN.with(|slot| slot.borrow_mut().take());
            drop(retained);
            let final_depth = default_pin_count();

            assert_eq!(outer_depth, 2);
            assert_eq!(retained_depth, 1);
            assert_eq!(final_depth, 0);
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
    }

    /// A callback reached through a multi-epoch catch-up may intrusively
    /// defer new garbage. The outer catch-up must not reclaim that current-E
    /// entry; it remains queued until its own E+2 grace period completes.
    #[test]
    fn reentrant_intrusive_deferral_survives_multi_epoch_catch_up() {
        static CALLBACKS: AtomicUsize = AtomicUsize::new(0);

        unsafe fn destroy(parent: *mut u64) {
            // SAFETY: parent was allocated below and this callback is queued
            // exactly once.
            unsafe { drop(Box::from_raw(parent)) };

            let token = Epoch::pin();
            let deferred = Box::into_raw(Box::new([0_u64; 2]));
            // SAFETY: `[u64; 2]` has no Drop glue and its allocation is
            // transferred exactly once to epoch reclamation while pinned.
            unsafe {
                token.defer_delete(deferred);
            }
            CALLBACKS.fetch_add(1, Ordering::SeqCst);
        }

        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(Epoch::new());
        coordinator.initialize(1);

        let result = coordinator.reactor_instance(0).spawn_external(async {
            let token = Epoch::pin();
            let parent = Box::into_raw(Box::new(17_u64));
            // SAFETY: parent is unlinked, uniquely transferred to this epoch,
            // and destroy does not unwind.
            unsafe { token.defer_destroy(parent, destroy) };
            drop(token);

            // Force the next observation to replay all three generation
            // transitions in one pass. The parent callback then queues its
            // intrusive child at E=4 (bag 1).
            Epoch::with_instance(|epoch| {
                epoch
                    .default_domain
                    .current_epoch_index
                    .store(4, Ordering::Release);
            });
            let token = Epoch::pin();
            assert_eq!(CALLBACKS.load(Ordering::SeqCst), 1);
            assert!(
                !intrusive_bag_is_empty(1),
                "callback-created E=4 garbage must survive the outer catch-up"
            );
            drop(token);

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert!(
                !intrusive_bag_is_empty(1),
                "callback-created garbage must survive through E+1"
            );

            assert!(Epoch::bump_epoch());
            drop(Epoch::pin());
            assert!(
                intrusive_bag_is_empty(1),
                "callback-created garbage must reclaim exactly at E+2"
            );
        });

        coordinator.join_all().unwrap();
        result.unwrap_result();
        assert_eq!(CALLBACKS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn panicking_destroy_fn_finishes_the_detached_batch() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);

        unsafe fn destroy_then_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            panic!("expected destroy callback panic");
        }

        unsafe fn destroy_and_count(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        DESTROYED.store(0, Ordering::SeqCst);
        let mut generations = super::DestructionGenerations::new();
        generations.defer(1, Box::into_raw(Box::new(1)), destroy_then_panic);
        // Put the later callback in another bag to verify batch-level cleanup,
        // not just continued iteration within one segment.
        generations.defer(2, Box::into_raw(Box::new(2)), destroy_and_count);
        let batch = generations.take_all();

        let panic = catch_unwind(AssertUnwindSafe(|| batch.reclaim()));
        assert!(panic.is_err(), "the first destroy panic must propagate");
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "every other detached callback must still run"
        );
        assert!(
            generations
                .bags
                .iter()
                .all(super::DestructionList::is_empty)
        );
    }

    #[test]
    fn panicking_destroy_fns_finish_implicit_generations_drop() {
        static SECOND_PANICS: AtomicUsize = AtomicUsize::new(0);
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);

        unsafe fn destroy_then_first_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            panic!("first generations drop panic");
        }

        unsafe fn destroy_then_second_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            SECOND_PANICS.fetch_add(1, Ordering::SeqCst);
            panic!("second generations drop panic");
        }

        unsafe fn destroy_and_count(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        SECOND_PANICS.store(0, Ordering::SeqCst);
        DESTROYED.store(0, Ordering::SeqCst);
        let mut generations = super::DestructionGenerations::new();
        generations.defer(0, Box::into_raw(Box::new(1)), destroy_then_first_panic);
        generations.defer(1, Box::into_raw(Box::new(2)), destroy_then_second_panic);
        generations.defer(2, Box::into_raw(Box::new(3)), destroy_and_count);

        let panic = catch_unwind(AssertUnwindSafe(|| drop(generations)))
            .expect_err("the first generations callback panic must propagate");
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"first generations drop panic"),
            "implicit generations Drop must resume the first panic"
        );
        assert_eq!(
            SECOND_PANICS.load(Ordering::SeqCst),
            1,
            "a panicking callback in a later bag must still run"
        );
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "a non-panicking callback after both panics must still run"
        );
    }

    #[test]
    fn panicking_destroy_fn_finishes_implicit_reclaim_batch_drop() {
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);

        unsafe fn destroy_then_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            panic!("implicit reclaim batch drop panic");
        }

        unsafe fn destroy_and_count(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            DESTROYED.fetch_add(1, Ordering::SeqCst);
        }

        DESTROYED.store(0, Ordering::SeqCst);
        let mut generations = super::DestructionGenerations::new();
        generations.defer(0, Box::into_raw(Box::new(1)), destroy_then_panic);
        generations.defer(2, Box::into_raw(Box::new(2)), destroy_and_count);
        let batch = generations.take_all();

        let panic = catch_unwind(AssertUnwindSafe(|| drop(batch)))
            .expect_err("the first detached-batch callback panic must propagate");
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"implicit reclaim batch drop panic"),
            "implicit reclaim-batch Drop must resume the first panic"
        );
        assert_eq!(
            DESTROYED.load(Ordering::SeqCst),
            1,
            "implicit reclaim-batch Drop must finish later bags"
        );
        assert!(
            generations
                .bags
                .iter()
                .all(super::DestructionList::is_empty)
        );
    }

    #[test]
    fn panicking_destroy_fn_during_unwind_aborts() {
        const CHILD_ENV: &str = "STARFISH_EPOCH_RECLAMATION_PANIC_DURING_UNWIND_CHILD";
        const TEST_NAME: &str = "destruction::tests::panicking_destroy_fn_during_unwind_aborts";
        const FIRST_CALLBACK_MARKER: &str = "first epoch destruction callback ran";
        const LATER_CALLBACK_MARKER: &str = "later epoch destruction callback ran";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = Command::new(std::env::current_exe().expect("test executable must exist"))
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_ENV, "1")
                .output()
                .expect("epoch during-unwind reclamation child must start");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert!(
                !output.status.success(),
                "epoch during-unwind child unexpectedly survived\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                stderr.contains(FIRST_CALLBACK_MARKER),
                "first epoch callback did not run before abort\nstderr:\n{stderr}"
            );
            assert!(
                stderr.contains(
                    "reclamation callback panicked during unwind; aborting: expected destroy callback panic"
                ),
                "missing fail-fast reclamation diagnostic\nstderr:\n{stderr}"
            );
            assert!(
                !stderr.contains(LATER_CALLBACK_MARKER),
                "later epoch callback ran after the fail-fast boundary\nstderr:\n{stderr}"
            );
            return;
        }

        unsafe fn destroy_then_panic(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            eprintln!("{FIRST_CALLBACK_MARKER}");
            panic!("expected destroy callback panic");
        }

        unsafe fn destroy_later(node: *mut u64) {
            // SAFETY: The test transfers this Box exactly once.
            unsafe { drop(Box::from_raw(node)) };
            eprintln!("{LATER_CALLBACK_MARKER}");
        }

        struct DropList(Option<super::DestructionList>);

        impl Drop for DropList {
            fn drop(&mut self) {
                drop(self.0.take());
            }
        }

        let panic = catch_unwind(AssertUnwindSafe(|| {
            let mut list = super::DestructionList::new();
            list.defer(Box::into_raw(Box::new(1)), destroy_then_panic);
            list.defer(Box::into_raw(Box::new(2)), destroy_later);
            let _drop_during_unwind = DropList(Some(list));
            panic!("outer panic");
        }));

        // This is reachable only if the fail-fast policy regresses. Let the
        // child pass so the parent detects the unexpected successful exit.
        assert!(panic.is_err(), "the original panic must still propagate");
    }
}
