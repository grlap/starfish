//! Lock-free skip list with Harris-style logical deletion.
//!
//! The bottom level determines membership. Up to 31 extra levels (p = 0.5)
//! accelerate searches. A set's `SortedCollection::update` checks presence.
//! Use `MapCollection::update` to change a stored value.
//!
//! Construction requires `G: Reclaims<T>`. Crossbeam's `EpochGuard` and
//! `starfish_epoch::DomainGuard` require `T: Send + 'static`.
//!
//! A comparison panic after an insertion, removal or replacement takes effect
//! leaves that change in place. The map accounts for each membership change
//! once. During unwind, the cleanup owner unlinks by address without comparing keys.
//!
//! # Concurrent changes to one key
//!
//! For maps, DELETE means `MapCollection::remove`. If `k` starts absent,
//! a lookup before `insert(k, 1)` publishes can give `remove(&k) == None`
//! or `update(k, 2) == false`. After publication either operation can
//! act on the key immediately, even before INSERT returns. A second
//! INSERT sees a duplicate while the first entry is live.
//!
//! # INSERT racing DELETE
//!
//! A publishes X at level 0 and starts linking upper levels. B removes X.
//! A checks the level-0 mark before each upper link attempt, but B can
//! mark X **after the check and before the link CAS**. B must allow for
//! that last link. It need not wait for A.
//!
//! X's `linked_height` starts at zero. The level-0 mark winner (B or a
//! helper) calls `fetch_or(DEL_PENDING)`. A's `PendingTower` calls
//! `swap(height)` after the last possible link, even on early exit.
//! These two `AcqRel` operations share one modification order. The second
//! reads the first one's write and owns the remaining unlink and retirement.
//!
//! - Marker first. It reads zero and hands cleanup to A. A sees the flag.
//! - Publisher first. It reads zero and the marker later sees the height.
//!
//! Neither side spins waiting for the other. DELETE may return `Some(1)`
//! before INSERT returns `true`. The key stays absent unless reinserted.
//!
//! # UPDATE racing DELETE
//!
//! With value 1 initially present and no other writers, `update(k, 2)`
//! and `remove(&k)` have two outcomes. If UPDATE takes effect first, it
//! returns `true` and DELETE returns `Some(2)`. Otherwise DELETE returns
//! `Some(1)` and UPDATE returns `false`. In both cases the key ends absent.
//!
//! - `SkipList<Pair<K, V>>` stores the value inline. UPDATE marks X's
//!   level-0 link and publishes replacement Y in one CAS. A DELETE that
//!   loses this CAS retries on the replacement. The key stays present
//!   across the splice. A second UPDATE can likewise replace Y.
//! - `SkipList<MapEntry<K, V>>` keeps X. UPDATE changes its non-null value
//!   pointer by CAS. DELETE swaps the same pointer to null. Only the
//!   claimer owns the removed value and count decrement. An INSERT that
//!   finds the claimed entry can help mark X and retry with a fresh node.
//!
//! # An insert, a replacement and a removal can all succeed
//!
//! 1. A publishes X with value 1 and pauses with its tower unfinished.
//! 2. U replaces X with Y holding 2. U signals X's builder A and starts
//!    building Y's tower. Each node has its own `linked_height`.
//! 3. B removes Y while U is still linking it. B signals U and returns `Some(2)`.
//! 4. U stops linking and cleans up Y. A resumes and cleans up X.
//!
//! This example uses `Pair`. With `MapEntry` the update creates no second
//! tower. In either map the insert counts once and the removal subtracts
//! once. `len()` may lag while a publisher is paused.
//!
//! A pin protects the allocation, even after unlinking. A cached
//! predecessor can still be stale. Cleanup rechecks its link and identifies
//! the target by address because a new node can have the same key.

use std::alloc::{Layout, alloc, dealloc};
use std::borrow::Borrow;
use std::mem::MaybeUninit;
use std::ptr;

use crate::data_structures::hash::map_collection::{
    MapCollection, MapCollectionInternal, MapNode, facade,
};
use crate::data_structures::map_entry::MapEntry;
use crate::data_structures::pair::Pair;
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicU8, AtomicUsize, Ordering};

use super::prefetch_read;

use crate::data_structures::{
    CollectionNode, MarkedPtr, NodePosition, SortedCollection, SortedCollectionInternal,
};
use crate::guard::{Guard, Reclaims};

const MAX_LEVEL: usize = 32;

type SkipNodePtr<T> = *mut SkipNode<T>;

// =============================================================================
// SKIP LIST INVARIANTS & REMOVE OPERATION
// =============================================================================
//
// IMPORTANT: Lock-free algorithms must be correct by design. When bugs occur
// (hangs, crashes, corruption), fix the ROOT CAUSE - do not add defensive
// checks or hacks to work around symptoms. Adding workarounds hides bugs and
// makes the code harder to reason about. Every operation must work correctly
// on its own merits.
//
// Skip List Structure (sorted ascending, multiple levels):
//
// Level 3:  HEAD ─────────────────────────────────────► 30 ─────────────────► NULL
//             │                                          │
// Level 2:  HEAD ──────────► 10 ─────────────────────► 30 ─────────────────► NULL
//             │               │                          │
// Level 1:  HEAD ──────────► 10 ──────────► 20 ──────► 30 ─────────────────► NULL
//             │               │              │           │
// Level 0:  HEAD ──────────► 10 ──────────► 20 ──────► 30 ──────────► 40 ──► NULL
//
// INVARIANTS
// 1. Keys are sorted at every level. Only one live node per key is allowed,
//    but marked predecessors and replacements can have the same key.
// 2. HEAD is never marked or removed.
// 3. Only the publisher writes unlinked upper slots. The level-0 mark winner
//    starts the handoff. Either participant may own the physical phase.
// 4. Traversals may bypass marked nodes. Only the handoff winner retires a
//    node, after it becomes unreachable from HEAD at every level.
//
// REMOVE OPERATION
// The logical step marks next[0] (MapEntry claims the value even earlier).
// After linking stops, visit upper levels top-down. At each level freeze
// the slot, then bypass the node. Finally unlink the marked base level.
//
// Normal Remove at Level 0 (no contention):
// ─────────────────────────────────────────
// Before:  pred ──────► node ──────► next
//
// Step 1 - Mark node (logical delete):
//          pred ──────► node ──╳───► next
//                              │
//                           (marked)
//
// Step 2 - Unlink (CAS pred.next from node to next):
//          pred ─────────────────────► next
//                       node ──╳───► next  (unlinked)
//
// =============================================================================
// RETRYING PHYSICAL UNLINK (unlink_at_level)
// =============================================================================
//
// A cached pred is a hint. Inspect its link before using it. A marked slot
// belongs to a deleted predecessor. Recover via preds[] or HEAD and retry,
// even if the stale slot points past the target. A pin preserves lifetime,
// but does not prove reachability.
//
// From a clean predecessor, CAS an edge to the target over to its frozen
// successor. Recheck the edge after a failed CAS. A direct edge to that
// successor already proves the bypass, even for a same-key replacement.
// Compare addresses only for this check. An unpublished slot can contain
// an old address that must never be dereferenced.
//
// Otherwise, stop at the end, a sentinel or a strictly greater key. Walk
// through equal keys because a reinserted node may precede the target on
// an upper level. During unwind the identity-only walk avoids comparisons.
//
// =============================================================================
// VISIBILITY & LINEARIZATION (one predicate, no waiting)
// =============================================================================
//
// For a set or Pair map the live node has an unmarked level-0 next link.
// Readers follow UPDATE links to the current carrier. A MapEntry map also
// checks its value pointer, since a claim can precede the level-0 mark.
//
// A successful level-0 CAS publishes an insertion. Even an unfinished tower
// blocks a duplicate. A level-0 DELETE mark removes a set or Pair entry.
// MapEntry removal takes effect earlier, at the successful value claim.
// These points determine the result, independently of response order.
//
// LOGICAL vs PHYSICAL DELETE — the linked_height handshake
// ─────────────────────────────────────────────────────────────────────────────
// Upper tower slots of an unlinked level are written with PLAIN stores by their
// single writer, the inserter (`set_next_relaxed`). Marking/unlinking upper
// levels while those stores may still be in flight could erase a DELETE mark or
// re-link an already-retired node (use-after-free under real reclamation). The
// physical phase therefore runs only under TOWER QUIESCENCE, decided by two
// RMWs on the SAME atomic (`linked_height`, AcqRel — its single modification
// order is the arbiter; no fences needed):
//
//   inserter (after linking stops, including unwind):   swap(height)
//   deleter  (after winning the level-0 mark):          fetch_or(DEL_PENDING)
//
//   swap returned DEL_PENDING set  → a delete landed mid-linking: the INSERTER
//                                    runs the physical phase (it helps complete
//                                    the delete — it is the one thread that
//                                    knows its own tower is now quiescent).
//   fetch_or returned height       → tower already quiescent: the DELETER runs
//                                    the physical phase itself.
//
// The first RMW reads zero. The second sees the first one's write and owns
// physical_delete. No load/check window can lose the notification. A height
// here means the publisher is finished, not that all levels were linked.
// The owner finishes cleanup before returning. The other thread need not
// wait. If the publisher pauses, readers can still bypass the marked node.
//
// A level-0-marked node whose physical phase is still pending is a "zombie":
// invisible to every read, snipped at level 0 by any traversal that meets it,
// and possibly still linked (unmarked) at upper levels where traversals simply
// route through it. A same-key insert can therefore briefly coexist with a
// zombie at upper levels; level lists stay sorted (non-strict at routing
// levels) and all presence answers come from level 0, so this is benign.
//
// =============================================================================
// UPDATE — two backends: value-CAS (MapEntry) and node-replacement (Pair)
// =============================================================================
//
// `SkipList<MapEntry<K, V>>`: the value lives behind an `AtomicPtr<V>` in the
// node's payload, `update` is a single value-pointer CAS (retiring the old
// value through the guard), and `remove` CLAIMS the value (null tombstone) as
// its linearization point before physically deleting the node. The node is
// never replaced, so updates have no tower/marking interaction at all, and
// `UPDATE_MARK` never appears on a MapEntry list.
//
// `SkipList<Pair<K, V>>`: node-replacement UPDATE via `update_internal` (the
// forward-splice protocol — see its section comment below): one CAS marks the
// old carrier with `UPDATE_MARK` AND links a same-key replacement after it, so
// the key is NEVER absent; the old node's teardown reuses the deferred
// physical-delete machinery (`linked_height` handshake) verbatim. The value is
// INLINE in the node — no pointer indirection on reads.
//
// Two independent handoffs can overlap for Pair:
//   A publishes X. U replaces X with Y before A finishes its tower.
//   U sets DEL_PENDING on X. A will clean up X, preserving the X -> Y splice.
//   B deletes Y before U finishes Y's tower and sets DEL_PENDING on Y.
//   U finishes linking and cleans up Y. Each node is retired exactly once.
// U arms PendingTower for Y immediately after the splice, before cleaning
// up X. Replacement does not change size. The fresh insert counts once,
// and only the winning remove decrements. Size settles after writers finish.
//
// =============================================================================
// RECOVERY STRATEGY (using preds[level+1])
// =============================================================================
//
// When traversing and encountering a marked predecessor, we use the predecessors
// array from higher levels to recover, instead of restarting from HEAD.
//
// find_position records predecessors top-down. Every cached candidate
// can become stale. Check both kinds of level-0 mark before reusing it,
// then recheck the actual link at the level where the walk resumes.
//
// RECOVERY ALGORITHM (recover_pred):
// ─────────────────────────────────────────────────────────────────────────────
//   1. Check preds[level+1], preds[level+2], etc. in order
//   2. For each pred, verify it's not logically deleted (check next[0] mark)
//   3. Verify pred has sufficient height for the current level
//   4. Return first valid pred, or HEAD as fallback
//
// COMPLEXITY:
//   - Expected O(1) - typically only need to go up one level
//   - Worst case O(log n) if many levels have stale preds
//
// VARIABLE HEIGHT NODES:
// ─────────────────────────────────────────────────────────────────────────────
// Each node has height H and only has next[0..H].
// When traversing level L, we can only use nodes with height > L.
//
// Example: To delete node 30 (height=4), we need preds at each level:
//
//   Level 3:  HEAD ─────────────────────────────────────► 30 ──► NULL
//   Level 2:  HEAD ──────────► 10 ─────────────────────► 30 ──► NULL
//   Level 1:  HEAD ──────────► 10 ──────────► 20 ──────► 30 ──► NULL
//   Level 0:  HEAD ──────────► 10 ──────────► 20 ──────► 30 ──► 40 ──► NULL
//
//   preds = [20, 20, 10, HEAD]  (each pred[L] only needs links at level L!)
//
// TRAVERSAL ALGORITHM (find_position):
// ─────────────────────────────────────────────────────────────────────────────
// Start from HEAD at max_level-1, descend level by level:
//   - At each level L, call find_at_level(key, L, pred_from_level_above)
//   - pred_from_level_above is always valid at level L (HEAD has all levels)
//   - The returned pred becomes the starting point for level L-1
//
// This gives O(log n) overall because:
//   - We traverse ~log(n) levels
//   - At each level, we skip ~n/2^level nodes
//
// =============================================================================

// ============================================================================
// SkipNode - Multi-level node with forward pointers
// ============================================================================

/// `linked_height` flag bit: a delete won the level-0 mark while the tower was
/// (possibly) still being linked. Set by the deleter's `fetch_or`; observed by
/// the inserter's publication `swap`, which then runs the deferred physical
/// delete phase. Distinct from any height value (`MAX_LEVEL = 32 < 0x40`).
const DEL_PENDING: u8 = 0x40;

/// A skip list node with tower structure.
///
/// Uses the flexible array member (FAM) pattern for a single heap allocation
/// per node: the `SkipNode<T>` header occupies `[0..size_of::<Self>())`, and
/// the `height` forward-pointer slots (`[next[0], ..., next[h - 1]]`) begin
/// strictly at byte offset `size_of::<SkipNode<T>>()` (after any trailing
/// header padding); see `SkipNode::layout_and_tower_offset` and `HeadNode`.
/// Separating the header and atomic tower avoids overlapping `&SkipNode<T>`
/// references with concurrent CAS operations on `next[0..h]`.
///
/// Each node has:
/// - Key data (uninit for sentinel)
/// - Forward pointers (next) at each level, with mark bits for deletion
///
/// `height_flags` layout: bits 0-5 = height (max 63), bit 7 = sentinel flag.
#[repr(C)]
pub struct SkipNode<T> {
    key: MaybeUninit<T>,
    height_flags: u8,
    /// Tower-quiescence handshake word — NOT a visibility bit (visibility is the
    /// level-0 mark alone; see [`SkipNode::is_visible`]).
    ///
    /// `0` at allocation. The inserter publishes tower quiescence with ONE
    /// `swap(height)` (AcqRel) after its linking loop ends — including when the
    /// loop aborts early because a concurrent delete marked level 0. A deleter
    /// that wins the level-0 mark does `fetch_or(DEL_PENDING)` (AcqRel). The
    /// single modification order of this atomic arbitrates the physical delete
    /// phase: whichever RMW observes the other's value runs `physical_delete`
    /// exactly once (see the protocol block at the top of this file). Reading
    /// `height` here proves the linking loop is done — no insert CAS or plain
    /// tower store for this node is or will be in flight — and it never
    /// regresses, unlike top-level reachability, which a concurrent delete
    /// transiently breaks (the gate that once made delete spuriously fail for a present key).
    linked_height: AtomicU8,
    // Zero-sized alignment anchor ensuring:
    // 1. `align_of::<SkipNode<T>>() >= align_of::<AtomicPtr<Self>>()` (>= 4 on
    //    32-bit, >= 8 on 64-bit), so `MarkedPtr`'s 2 low tag bits are always 0.
    // 2. `size_of::<SkipNode<T>>()` is always a multiple of
    //    `align_of::<AtomicPtr<Self>>()`, so the flexible tower array
    //    `[next[0], ..., next[h-1]]` placed at byte offset
    //    `size_of::<SkipNode<T>>()` is always aligned and NEVER overlaps
    //    `SkipNode<T>`'s trailing padding even when
    //    `align_of::<T>() > align_of::<AtomicPtr<Self>>()` (e.g. `u128` or
    //    `#[repr(align(64))]`).
    _tower_align: [AtomicPtr<SkipNode<T>>; 0],
}

const SENTINEL_FLAG: u8 = 0x80;

/// Head sentinel node with fixed MAX_LEVEL tower, embedded inline in SkipList.
///
/// Layout-compatible with SkipNode<T> when cast via pointer:
/// `header: SkipNode<T>` occupies `[0..size_of::<SkipNode<T>>())`, and
/// `pointers` starts at exact byte offset `size_of::<SkipNode<T>>()` (because
/// `SkipNode<T>` is aligned to at least `align_of::<AtomicPtr<SkipNode<T>>>()`),
/// matching [`SkipNode::layout_and_tower_offset`] for every `T` alignment.
#[repr(C)]
struct HeadNode<T> {
    header: SkipNode<T>,
    pointers: [AtomicPtr<SkipNode<T>>; MAX_LEVEL],
}

impl<T> HeadNode<T> {
    fn new() -> Self {
        let head = HeadNode {
            header: SkipNode {
                key: MaybeUninit::uninit(),
                height_flags: MAX_LEVEL as u8 | SENTINEL_FLAG,
                linked_height: AtomicU8::new(MAX_LEVEL as u8),
                _tower_align: [],
            },
            pointers: std::array::from_fn(|_| AtomicPtr::new(ptr::null_mut())),
        };
        debug_assert_eq!(
            (&raw const head.pointers as usize) - (&raw const head as usize),
            std::mem::size_of::<SkipNode<T>>(),
            "HeadNode::pointers offset must match SkipNode flexible tower offset"
        );
        head
    }
}

impl<T> SkipNode<T> {
    /// Calculate layout and tower byte offset for a node with given height.
    #[inline]
    fn layout_and_tower_offset(height: usize) -> (Layout, usize) {
        let (layout, tower_offset) = Layout::new::<Self>()
            .extend(Layout::array::<AtomicPtr<Self>>(height).unwrap())
            .unwrap();
        debug_assert_eq!(tower_offset, std::mem::size_of::<Self>());
        (layout.pad_to_align(), tower_offset)
    }

    /// Calculate layout for a node with given height
    fn get_layout(height: usize) -> Layout {
        Self::layout_and_tower_offset(height).0
    }

    /// Allocate and initialize a new node with a key
    fn alloc_with_key(key: T, height: usize) -> *mut Self {
        // SAFETY: Layout is computed from the node header + flexible array of
        // `height` AtomicPtrs starting at `size_of::<Self>()`. `alloc` returns
        // a valid, aligned, non-null pointer (or we abort via `handle_alloc_error`).
        // We field-initialize via `addr_of_mut!` + `write` to avoid creating an
        // intermediate reference to uninitialized memory, and zero-initialize the
        // pointer array to null (valid for AtomicPtr).
        unsafe {
            let (layout, tower_offset) = Self::layout_and_tower_offset(height);
            let ptr = alloc(layout) as *mut Self;
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }

            // Initialize fields
            ptr::addr_of_mut!((*ptr).key).write(MaybeUninit::new(key));
            ptr::addr_of_mut!((*ptr).height_flags).write(height as u8);
            // 0 = tower not yet quiescent: the inserter's single `swap(height)`
            // publication (after its linking loop) is what raises it. Must NOT
            // start at `height` even for height-1 nodes — a deleter's `fetch_or`
            // reading `height` claims the physical phase, and before the swap the
            // inserter would claim it again via DEL_PENDING (double retire).
            ptr::addr_of_mut!((*ptr).linked_height).write(AtomicU8::new(0));

            // Initialize all tower pointers to null at `tower_offset == size_of::<Self>()`.
            ptr.cast::<u8>()
                .add(tower_offset)
                .cast::<AtomicPtr<Self>>()
                .write_bytes(0, height);

            ptr
        }
    }

    /// Deallocate a node, dropping the key value.
    ///
    /// # Safety
    /// - The pointer must have been allocated by `alloc_with_key`.
    /// - The key must not have been moved out (e.g. via `take_value_unlinked`).
    ///   Use `dealloc_node_no_drop` if the key was already moved out.
    unsafe fn dealloc_node(ptr: *mut Self) {
        // SAFETY: Caller guarantees `ptr` was allocated by `alloc_with_key` and the
        // key has not been moved out. We reconstruct the same Layout from the stored
        // height, drop the key (if not a sentinel), then dealloc with the matching layout.
        unsafe {
            let hf = (*ptr).height_flags;
            let height = (hf & !SENTINEL_FLAG) as usize;
            let layout = Self::get_layout(height);

            // Drop the key if not a sentinel
            if hf & SENTINEL_FLAG == 0 {
                ptr::addr_of_mut!((*ptr).key).cast::<T>().drop_in_place();
            }

            dealloc(ptr as *mut u8, layout);
        }
    }

    /// Deallocate a node without dropping the key value.
    ///
    /// # Safety
    /// - The pointer must have been allocated by `alloc_with_key`.
    /// - The key must have already been moved out (e.g. via `take_value_unlinked`).
    unsafe fn dealloc_node_no_drop(ptr: *mut Self) {
        // SAFETY: Caller guarantees `ptr` was allocated by `alloc_with_key` and the key
        // was already moved out (e.g. via `take_value_unlinked`). We reconstruct the
        // matching Layout from the stored height and dealloc without dropping the key.
        unsafe {
            let height = ((*ptr).height_flags & !SENTINEL_FLAG) as usize;
            dealloc(ptr as *mut u8, Self::get_layout(height));
        }
    }

    #[inline(always)]
    fn is_sentinel(&self) -> bool {
        self.height_flags & SENTINEL_FLAG != 0
    }

    /// Get height
    #[inline(always)]
    fn height(&self) -> usize {
        (self.height_flags & !SENTINEL_FLAG) as usize
    }

    /// Take ownership of the value from this node.
    ///
    /// # Safety
    /// - Must only be called on an unlinked node (never inserted into list)
    /// - Must only be called once
    /// - Node must not be a sentinel
    ///
    /// This is an internal method used for CAS retry recovery, NOT exposed
    /// through the CollectionNode trait (which would be unsafe in concurrent contexts).
    unsafe fn take_value_unlinked(&mut self) -> T {
        // SAFETY: Caller guarantees the node was initialized by `alloc_with_key`
        // (so `key` is init), is not a sentinel, was never published to the list,
        // and this is called only once, so no double-read of the MaybeUninit.
        unsafe { self.key.assume_init_read() }
    }

    /// THE visibility predicate: a node is a *visible member* of the list
    /// iff its level-0 next pointer is unmarked — i.e. it has been published by the
    /// level-0 CAS and not logically deleted. A node whose tower is still being
    /// linked (`linked_height < height`) IS a member: the record exists the moment
    /// the level-0 CAS lands; upper levels are a routing accelerator, not presence.
    ///
    /// Every operation that answers "is this key present?" — `contains`/`find`
    /// (`find_node_internal`), exact-match `find_from_internal`, the iteration
    /// helpers, and insert's duplicate decision — MUST use this one predicate.
    /// Per-call-site ad-hoc gates are exactly what produced non-linearizable
    /// histories like `insert(k) -> "exists"` followed by `get(k) -> None` on the
    /// same thread — non-linearizable). Crucially, this predicate must NOT include tower
    /// publication: gating presence on `linked_height` forces insert to WAIT for a
    /// concurrent inserter's linking loop (an unbounded spin on another thread's
    /// progress — not lock-free). With level-0-only visibility, insert fails
    /// immediately on a physical duplicate and every read agrees it is present.
    ///
    /// Linearization points under this predicate:
    /// - insert: its successful level-0 publishing CAS;
    /// - delete: its level-0 DELETE-mark CAS (see `mark_and_unlink`);
    /// - reads:  evaluation of this predicate on the candidate node.
    ///
    /// `linked_height` plays no part in visibility; it is the tower-quiescence
    /// handshake word for the deferred PHYSICAL delete phase (see the protocol
    /// block at the top of this file).
    ///
    /// # Safety
    /// `node` must satisfy [`Self::tower_slot`]'s contract for level `0` (live,
    /// untagged, guard-protected or owned base pointer with whole-allocation or
    /// `HeadNode` provenance).
    #[inline(always)]
    unsafe fn is_visible(node: *mut Self) -> bool {
        // SAFETY: caller guarantees `node` validity; we read one atomic tower slot
        // (level 0 always exists).
        unsafe { !MarkedPtr::new(Self::get_next(node, 0)).is_any_marked() }
    }

    /// Resolve a key-matching candidate to the LIVE CARRIER of its key by
    /// following the UPDATE-replacement chain: an UPDATE-marked node's level-0
    /// next pointer is its same-key replacement (spliced in by the update's
    /// linearizing CAS — see `update_internal`). Returns
    /// `Some(carrier)` when the chain ends in an unmarked node (the key is
    /// present, carried by that node) or `None` when it ends in a DELETE mark
    /// (the key was removed).
    ///
    /// Lock-free: every hop follows another thread's already-linearized splice,
    /// and chains are finite (each link is a completed update; the final node is
    /// either live or deleted).
    ///
    /// This is the companion of [`Self::is_visible`]: `is_visible` says whether
    /// THIS node is the live carrier; `resolve_replacement` answers the question
    /// reads actually ask — "is the KEY present, and which node carries it?"
    ///
    /// # Safety
    /// `node` must be a non-sentinel node satisfying [`Self::tower_slot`]'s
    /// contract for level `0` (live, untagged, guard-protected base pointer with
    /// whole-allocation provenance); the guard pin must cover the whole call
    /// (chain nodes are kept alive by it).
    unsafe fn resolve_replacement(mut node: *mut Self) -> Option<*mut Self> {
        loop {
            // SAFETY: `node` starts valid per contract; each hop target was
            // published by a splice CAS (Release) and is guard-protected.
            let marked = MarkedPtr::new(unsafe { Self::get_next(node, 0) });
            if !marked.is_any_marked() {
                return Some(node);
            }
            if marked.is_delete_marked() {
                return None;
            }
            // UPDATE-marked: follow to the same-key replacement.
            node = marked.as_ptr();
        }
    }

    // =========================================================================
    // Pointer access helpers
    // =========================================================================

    /// Read node height from a raw pointer without creating a `&SkipNode<T>` reference.
    ///
    /// # Safety
    /// `node` must point to a live, initialized `SkipNode<T>` header (or `HeadNode<T>`).
    #[inline(always)]
    unsafe fn height_raw(node: *const Self) -> usize {
        // SAFETY: caller guarantees `node` points to an initialized header.
        unsafe { ((*ptr::addr_of!((*node).height_flags)) & !SENTINEL_FLAG) as usize }
    }

    /// Raw pointer to the AtomicPtr slot at `index` in the flexible tower array.
    ///
    /// Takes a RAW node pointer and offsets strictly to `size_of::<SkipNode<T>>()`
    /// — never through `&SkipNode<T>`/`&self` and never into `SkipNode<T>`'s
    /// trailing padding. Because the tower starts strictly past
    /// `size_of::<SkipNode<T>>()` (for every `T` alignment, including `u128` and
    /// over-aligned structs), `&SkipNode<T>` references used for in-struct fields
    /// (`key`, `height_flags`, `linked_height`) never overlap concurrent atomic
    /// writes to `next[0..height]`, while raw pointers preserve whole-allocation
    /// (or `HeadNode`) provenance over the tower.
    ///
    /// # Safety
    /// - `node` must be a non-null, untagged base pointer (zero low mark bits) to a
    ///   live `alloc_with_key` allocation (or the inline `HeadNode`, which places
    ///   `pointers` at exact offset `size_of::<SkipNode<T>>()`).
    /// - `node` must retain provenance covering the entire allocation (or entire
    ///   `HeadNode`, header plus all `height` tower slots) — never derived from a
    ///   `&SkipNode<T>` header reference.
    /// - `node`'s header (`height_flags`) and tower slots must be fully initialized,
    ///   and any shared caller must already have synchronized with `node`'s
    ///   publication (guard protection alone guarantees lifetime, not visibility
    ///   of initialization).
    /// - `index < height(node)`.
    #[inline(always)]
    unsafe fn tower_slot(node: *mut Self, index: usize) -> *const AtomicPtr<SkipNode<T>> {
        // SAFETY: caller guarantees `node` is an untagged base pointer with
        // whole-allocation (or `HeadNode`) provenance and `index < height`; the
        // slot lies at byte offset
        // `size_of::<Self>() + index * size_of::<AtomicPtr<Self>>()` within the
        // node's single allocation (or `HeadNode::pointers`) and was initialized
        // by `alloc_with_key` / `HeadNode::new`. Byte offsetting from the raw
        // pointer preserves `node`'s whole-allocation provenance.
        unsafe {
            debug_assert!(
                index < Self::height_raw(node),
                "level {index} >= height {}",
                Self::height_raw(node)
            );
            node.cast::<u8>()
                .add(std::mem::size_of::<Self>())
                .cast::<AtomicPtr<SkipNode<T>>>()
                .add(index)
        }
    }

    // =========================================================================
    // Next pointer accessors (indices 0..height) — raw-pointer based, see
    // `tower_slot` for the provenance rationale.
    // =========================================================================

    /// Load a published link, including a replacement in a marked slot.
    ///
    /// Acquire pairs with the publishing Release CAS before we read the
    /// successor's immutable fields or forward the link through another CAS.
    /// Pinning protects lifetime. It does not publish the node's contents.
    ///
    /// # Safety
    /// `node` and `level` must satisfy [`Self::tower_slot`]'s contract (live,
    /// untagged, guard-protected or owned base pointer with whole-allocation or
    /// `HeadNode` provenance and `level < height(node)`).
    #[inline(always)]
    unsafe fn get_next(node: *mut Self, level: usize) -> *mut SkipNode<T> {
        // SAFETY: slot derived with whole-allocation provenance; a shared reference
        // to ONE in-bounds, initialized AtomicPtr is created only for the atomic op.
        unsafe { (*Self::tower_slot(node, level)).load(Ordering::Acquire) }
    }

    /// Store next pointer at level (Relaxed ordering)
    /// Used for initial setup of unpublished nodes before CAS-linking.
    /// Safe because the CAS that publishes the node provides Release semantics.
    ///
    /// # Safety
    /// Same as [`Self::get_next`] (and [`Self::tower_slot`]); additionally the store
    /// must not race readers in a way the protocol forbids (only used on unpublished
    /// levels).
    #[inline(always)]
    unsafe fn set_next_relaxed(node: *mut Self, level: usize, ptr: *mut SkipNode<T>) {
        // SAFETY: see `tower_slot`; in-bounds initialized AtomicPtr.
        unsafe { (*Self::tower_slot(node, level)).store(ptr, Ordering::Relaxed) }
    }

    /// CAS next pointer at level (Release/Acquire ordering)
    ///
    /// # Safety
    /// Same as [`Self::get_next`] (and [`Self::tower_slot`]).
    #[inline(always)]
    unsafe fn cas_next(
        node: *mut Self,
        level: usize,
        expected: *mut SkipNode<T>,
        new: *mut SkipNode<T>,
    ) -> Result<*mut SkipNode<T>, *mut SkipNode<T>> {
        // SAFETY: see `tower_slot`; the CAS itself is atomic and cannot cause UB.
        // Acquire on failure ensures that when callers (e.g. `unlink_at_level`)
        // dereference the returned pointer (is_sentinel, key comparison), they
        // observe the stores made by the thread that published that node via a
        // Release CAS. Without Acquire, this is unsound on weakly-ordered
        // architectures (ARM/AArch64).
        unsafe {
            (*Self::tower_slot(node, level)).compare_exchange(
                expected,
                new,
                Ordering::Release,
                Ordering::Acquire,
            )
        }
    }

    /// Weak CAS next pointer at level (Release/Acquire ordering)
    ///
    /// # Safety
    /// Same as [`Self::get_next`] (and [`Self::tower_slot`]).
    #[inline(always)]
    unsafe fn cas_next_weak(
        node: *mut Self,
        level: usize,
        expected: *mut SkipNode<T>,
        new: *mut SkipNode<T>,
    ) -> Result<*mut SkipNode<T>, *mut SkipNode<T>> {
        // SAFETY: see `tower_slot`; Acquire on failure — same rationale as
        // `cas_next` above.
        unsafe {
            (*Self::tower_slot(node, level)).compare_exchange_weak(
                expected,
                new,
                Ordering::Release,
                Ordering::Acquire,
            )
        }
    }
}

impl<T> CollectionNode<T> for SkipNode<T> {
    #[inline(always)]
    fn key(&self) -> &T {
        // SAFETY: All non-sentinel nodes are initialized by `alloc_with_key`, which
        // writes a valid `T` into `key`. Callers must not invoke this on sentinels
        // (typically guarded by short-circuit checks like `is_sentinel() || ...`).
        // The reference borrows `self`, so it cannot outlive the node.
        unsafe { self.key.assume_init_ref() }
    }

    /// Deallocate using custom allocator (flexible array member pattern).
    ///
    /// SkipNode uses a custom layout with the allocator API for its flexible
    /// array member (pointers), so we must use the matching deallocation.
    ///
    unsafe fn dealloc_ptr(ptr: *mut Self) {
        // SAFETY: Caller guarantees `ptr` was allocated by `alloc_with_key`, the node
        // is fully unlinked, and the key has not been moved out. Delegates to
        // `dealloc_node` which drops the key and frees with the matching layout.
        unsafe {
            Self::dealloc_node(ptr);
        }
    }
}

impl<K: Eq, V> MapNode<K, V> for SkipNode<Pair<K, V>> {
    #[inline]
    fn key(&self) -> &K {
        &CollectionNode::key(self).key
    }

    #[inline]
    fn value(&self) -> Option<&V> {
        Some(&CollectionNode::key(self).value)
    }
}

impl<K: Eq, V> MapNode<K, V> for SkipNode<MapEntry<K, V>> {
    #[inline]
    fn key(&self) -> &K {
        CollectionNode::key(self).key()
    }

    #[inline]
    fn value(&self) -> Option<&V> {
        // `None` for a claimed (tombstoned) entry — logically removed (see MapEntry).
        let p = CollectionNode::key(self).value_ptr()?;
        // SAFETY: `NonNull` guarantees non-null; callers hold a pinned guard, so a
        // concurrently replaced/claimed+retired value is kept alive for this borrow.
        Some(unsafe { p.as_ref() })
    }
}

// ============================================================================
// SkipNodePosition - Position with predecessors at all levels
// ============================================================================

/// Position in a SkipList containing predecessors at all levels and current node.
///
/// This enables O(1) amortized batch inserts for sorted data because
/// we have predecessors at ALL levels, not just the hint node's height.
///
/// For batch inserts of sorted data, each insert only needs to traverse
/// ~1 node forward per level from the previous position.
///
pub struct SkipNodePosition<T> {
    /// Predecessors at all levels for O(1) batch operations
    preds: [SkipNodePtr<T>; MAX_LEVEL],
    /// Current node at this position
    node: SkipNodePtr<T>,
    /// Number of valid preds entries (0..valid_height are valid).
    /// Entries at or above this index may be uninitialized.
    valid_height: usize,
}

// No Copy/Clone: positions hold raw pointers and must not outlive
// the guard epoch in which they were created (move-only).

impl<T> NodePosition<T> for SkipNodePosition<T> {
    type Node = SkipNode<T>;

    fn node(&self) -> Option<*mut Self::Node> {
        if self.node.is_null() {
            None
        } else {
            Some(self.node)
        }
    }

    fn node_ptr(&self) -> *mut Self::Node {
        self.node
    }

    fn empty() -> Self {
        SkipNodePosition {
            preds: [ptr::null_mut(); MAX_LEVEL],
            node: ptr::null_mut(),
            valid_height: 0,
        }
    }

    fn from_node(node: *mut Self::Node) -> Self {
        SkipNodePosition {
            preds: [ptr::null_mut(); MAX_LEVEL],
            node,
            valid_height: 0,
        }
    }

    fn is_valid(&self) -> bool {
        !self.node.is_null()
    }
}

impl<T> SkipNodePosition<T> {
    /// Create a new position with predecessors and node
    pub fn new(
        preds: [SkipNodePtr<T>; MAX_LEVEL],
        node: SkipNodePtr<T>,
        valid_height: usize,
    ) -> Self {
        SkipNodePosition {
            preds,
            node,
            valid_height,
        }
    }

    /// Get the predecessors array and valid height
    pub fn preds(&self) -> (&[SkipNodePtr<T>; MAX_LEVEL], usize) {
        (&self.preds, self.valid_height)
    }
}

// ============================================================================
// SkipList - Lock-free skip list with level-based recovery
// ============================================================================

/// A lock-free skip list with recovery using predecessors from higher levels.
///
/// Construction requires `G: Reclaims<T>`. Both epoch guards require
/// `T: Send + 'static`, including keys and values in either map backend.
/// `DeferredGuard` drains retired nodes on list drop and permits local data.
///
/// An insertion can still be building upper levels when a concurrent
/// update or removal succeeds. See the
/// [module documentation](crate::data_structures::sorted::skip_list)
/// for the handoff and example interleavings. A search can recover from
/// a stale predecessor using higher-level predecessors or restart at HEAD.
pub struct SkipList<T, G: Guard> {
    /// Head sentinel with fixed MAX_LEVEL tower, embedded inline to avoid
    /// one heap allocation and one pointer dereference per traversal.
    head_node: HeadNode<T>,
    /// Highest level currently in use (1-indexed). Starts at 1 for empty list.
    /// Relaxed ordering: this is a hint for traversal optimization.
    /// Under-reading is safe (just starts higher), over-reading is impossible
    /// because we only ever increase it.
    current_height: AtomicUsize,
    // All constructors require G: Reclaims<T>. The head's atomic links
    // keep T invariant, so callers cannot shorten a stored lifetime.
    guard: G,
    /// Element count for the MAP layers' O(1) `len_internal` ONLY. Accounting
    /// follows publication/claim (MapEntry) or publication/mark (Pair) and can
    /// lag membership. The shared set path avoids a counter because a single
    /// contended cache line serializes otherwise-disjoint concurrent inserts
    /// (measured 4x anti-scaling at 32 threads). The set's `SortedCollection::len`
    /// walks the list — O(n) by design.
    ///
    /// Signed (`AtomicIsize`) and clamped with `.max(0)` on read: a concurrent
    /// `remove` can claim/mark a just-published node and run `fetch_sub(1)` before
    /// the inserter executes `fetch_add(1)`, transiently taking the counter to `-1`
    /// (which would wrap an `AtomicUsize` to `usize::MAX`). Relaxed ordering:
    /// exact after all map writers complete their counter updates.
    size: AtomicIsize,
}

/// Owns the inserter's half of the handshake from the level-zero CAS
/// until the last possible tower write. Also covers a replacement while
/// its updater is still cleaning up the old node.
struct PendingTower<'a, T: Ord, G: Guard> {
    list: &'a SkipList<T, G>,
    node: SkipNodePtr<T>,
    // Only a fresh map insertion changes membership.
    counter: Option<&'a AtomicIsize>,
    // Filled on normal completion only. On unwind, cleanup must use
    // pointer identity from HEAD. Only retirement may enter guard code.
    // A second panic during unwind (including in reclamation) aborts.
    preds: Option<&'a [SkipNodePtr<T>; MAX_LEVEL]>,
}

impl<'a, T: Ord, G: Guard> PendingTower<'a, T, G> {
    /// # Safety
    /// The caller just published `node` at level zero, owns all upper
    /// links and holds its pin until this guard drops. Create exactly once.
    unsafe fn new(
        list: &'a SkipList<T, G>,
        node: SkipNodePtr<T>,
        counter: Option<&'a AtomicIsize>,
    ) -> Self {
        Self {
            list,
            node,
            counter,
            preds: None,
        }
    }

    /// # Safety
    /// Non-null predecessors must come from the pinned insertion or
    /// replacement search for this key. Stale predecessors are allowed.
    unsafe fn link(mut self, preds: &'a mut [SkipNodePtr<T>; MAX_LEVEL]) {
        // SAFETY: the publication pin covers the node and search path.
        // A missing predecessor above the search height starts at HEAD.
        unsafe {
            let key = (*self.node).key();
            for level in 1..(*self.node).height() {
                let mut pred = preds[level];
                if pred.is_null() {
                    pred = self.list.head();
                }
                if !self
                    .list
                    .insert_at_level(level, &mut pred, self.node, key, preds)
                {
                    break;
                }
                preds[level] = pred;
            }
        }
        self.preds = Some(preds);
    }
}

impl<T: Ord, G: Guard> Drop for PendingTower<'_, T, G> {
    fn drop(&mut self) {
        // The level-zero CAS already committed the insertion. Account for
        // it even when an upper-level comparison interrupted the loop.
        if let Some(counter) = self.counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the publishing pin still protects the node. No further
        // tower writes can follow. Release publishes all completed links,
        // even for a partially built tower. Acquire observes the level-zero
        // mark if the marker handed us cleanup via DEL_PENDING.
        unsafe {
            let height = (*self.node).height() as u8;
            let prev = (*self.node).linked_height.swap(height, Ordering::AcqRel);
            if prev & DEL_PENDING != 0 {
                // A helper can mark a claimed MapEntry before the claimer
                // decrements size. The claimer still owns that decrement.
                self.list.physical_delete(self.node, self.preds);
            }
        }
    }
}

impl<T, G: Guard> SkipList<T, G> {
    /// Get head sentinel as a SkipNode pointer.
    ///
    /// Safe because `HeadNode<T>` is `#[repr(C)]` with `header: SkipNode<T>` at
    /// offset 0 followed immediately by `pointers` at byte offset
    /// `size_of::<SkipNode<T>>()`, matching `SkipNode::alloc_with_key`'s flexible
    /// tower layout while preserving `UnsafeCell` provenance over `pointers`.
    #[inline(always)]
    fn head(&self) -> *mut SkipNode<T> {
        (&raw const self.head_node).cast::<SkipNode<T>>().cast_mut()
    }
}

impl<T: Ord, G: Reclaims<T>> SkipList<T, G> {
    /// Create a new empty skip list
    pub fn new() -> Self
    where
        G: Default,
    {
        Self::with_guard(G::default())
    }

    /// Create a new empty skip list using `guard` for memory reclamation.
    ///
    /// Use this when the guard carries per-instance context (e.g. a
    /// domain-aware guard bound to a specific reclamation domain); every pin,
    /// deferral, and guarded reference of this list goes through it.
    pub fn with_guard(guard: G) -> Self {
        SkipList {
            head_node: HeadNode::new(),
            current_height: AtomicUsize::new(1),
            guard,
            size: AtomicIsize::new(0),
        }
    }
}

impl<T: Ord, G: Guard> SkipList<T, G> {
    /// Generate random level using bit manipulation for efficiency.
    ///
    /// Instead of calling RNG multiple times in a loop, we generate a single
    /// random number and count trailing zeros. With PROBABILITY = 0.5:
    /// - Level 1: 50% (bit 0 is 1)
    /// - Level 2: 25% (bits 0-1 are 0, bit 2 is 1)
    /// - Level N: (1/2)^N
    ///
    /// This is ~4x faster than the loop-based approach.
    ///
    /// Height clamping: prevents nodes from being much taller than the current
    /// list. If level `height-2` of the head sentinel is empty (no nodes at
    /// that level), reduce height. This ensures the list grows gradually and
    /// avoids sparse upper levels that hurt traversal performance.
    #[inline]
    fn random_level(&self) -> usize {
        // Generate random bits and count trailing ones
        // Each trailing 1 bit adds one level (with 50% probability each)
        let random_bits = fastrand::u32(..);

        // Count trailing ones (equivalent to counting consecutive "heads" in coin flips)
        // trailing_ones() counts how many 1s before the first 0
        let extra_levels = (!random_bits).trailing_zeros() as usize;

        // Height clamping: grow at most one level at a time, capped at MAX_LEVEL.
        let max = (self.current_height.load(Ordering::Relaxed) + 1).min(MAX_LEVEL);
        (1 + extra_levels).min(max)
    }

    /// Recovery when encountering a marked predecessor.
    ///
    /// Instead of using backlinks (which have memory safety issues),
    /// we restart from the predecessor at level+1.
    ///
    /// IMPORTANT: The preds array might contain stale pointers to nodes that
    /// have been marked by other threads. We must validate and go up multiple
    /// levels if needed.
    ///
    /// A node is logically deleted when its next[0] is DELETE-marked.
    /// We check level 0 to determine if a pred is still valid.
    ///
    #[cold]
    #[inline(never)]
    fn recover_pred(&self, level: usize, preds: &[SkipNodePtr<T>]) -> *mut SkipNode<T> {
        // Try each higher level until we find an unmarked pred or reach HEAD
        for &pred in preds.iter().skip(level + 1) {
            if pred.is_null() {
                break;
            }

            // Skip HEAD - it's always valid, use it directly if we reach here
            if pred == self.head() {
                return self.head();
            }

            // Check if this pred is logically deleted (next[0] is marked)
            // SAFETY: `pred` comes from the preds array, populated during a prior
            // traversal while a guard was pinned. The guard prevents
            // the node from being freed while it is held, so dereferencing
            // is valid. We only read atomic fields (next[0], height).
            unsafe {
                let pred_next_0 = SkipNode::get_next(pred, 0);
                if !MarkedPtr::new(pred_next_0).is_any_marked() {
                    // Pred is not deleted - but verify it has height > level
                    if (*pred).height() > level {
                        return pred;
                    }
                }
            }
            // This pred is deleted or doesn't have the right height, try next level up
        }

        // All preds were null or marked - fall back to HEAD
        self.head()
    }

    /// Recover a live predecessor at `level` AND return an unmarked `next[level]`
    /// pointer loaded from it.
    ///
    /// Unlike `recover_pred` (whose callers loop and re-check `next[level]` on the
    /// next iteration), traversal call sites (`snip_marked_node`,
    /// `find_node_internal`, `find_position`) immediately inspect or stop on the
    /// loaded successor. Validating that `pred.next[level]` is also unmarked
    /// closes the race where `pred` is marked between checking `next[0]` and
    /// reloading `next[level]`, so traversal never silently unmasks a dead
    /// predecessor's frozen slot.
    ///
    /// Bounded to at most `MAX_LEVEL` steps, falling back to `HEAD` (never marked).
    #[cold]
    #[inline(never)]
    unsafe fn recover_pred_and_next(
        &self,
        level: usize,
        preds: &[SkipNodePtr<T>],
    ) -> (SkipNodePtr<T>, SkipNodePtr<T>) {
        let head = self.head();
        for &pred in preds.iter().skip(level + 1) {
            if pred.is_null() || std::ptr::eq(pred, head) {
                break;
            }

            // SAFETY: `pred` comes from `preds` (guard-protected). Height is
            // checked before accessing slot `level`.
            unsafe {
                if (*pred).height() > level {
                    let pred_next_0 = SkipNode::get_next(pred, 0);
                    if !MarkedPtr::new(pred_next_0).is_any_marked() {
                        if level == 0 {
                            return (pred, pred_next_0);
                        }
                        let pred_next = SkipNode::get_next(pred, level);
                        if !MarkedPtr::new(pred_next).is_any_marked() {
                            return (pred, pred_next);
                        }
                    }
                }
            }
        }

        // SAFETY: HEAD is embedded inline and never marked.
        let head_next = unsafe { SkipNode::get_next(head, level) };
        debug_assert!(!MarkedPtr::new(head_next).is_any_marked());
        (head, head_next)
    }

    /// Handle a marked node encountered during traversal.
    ///
    /// `next` is the raw (possibly marked) pointer loaded from `curr.next[level]`.
    /// Tries to snip the marked `curr` out of the list at `level`.
    /// On CAS failure, recovers pred from higher levels.
    /// Returns (new_pred, new_curr) for the caller to continue with.
    #[cold]
    #[inline(never)]
    unsafe fn snip_marked_node(
        &self,
        level: usize,
        pred: SkipNodePtr<T>,
        curr: SkipNodePtr<T>,
        next: SkipNodePtr<T>,
        preds: &[SkipNodePtr<T>],
    ) -> (SkipNodePtr<T>, SkipNodePtr<T>) {
        // SAFETY: Caller guarantees `pred` and `curr` are valid, non-null node
        // pointers protected by the memory reclamation guard. `level < pred.height()`
        // is ensured by `recover_pred_and_next`'s height check. `cas_next` on pred
        // is an atomic CAS on a valid AtomicPtr. On failure, `recover_pred_and_next`
        // returns a live predecessor and its unmarked next pointer at `level`.
        unsafe {
            let clean_next = MarkedPtr::unmask(next);
            match SkipNode::cas_next(pred, level, curr, clean_next) {
                Ok(_) => (pred, clean_next),
                Err(_) => self.recover_pred_and_next(level, preds),
            }
        }
    }

    /// Lightweight key lookup — `find_position` minus the succs array.
    ///
    /// Same traversal and recovery logic as `find_position` (preds array,
    /// `recover_pred`, `snip_marked_node`), but only tracks the level-0
    /// candidate instead of recording successors at every level.
    ///
    /// # Precondition
    ///
    /// The caller **must** hold a pinned epoch guard (a read guard from the collection's stored `guard`) for the
    /// duration of this call. Without it, concurrent reclamation may free
    /// nodes that this traversal is still reading.
    #[inline]
    pub(crate) fn search_key_internal<Q>(&self, key: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        self.find_node_internal(key).is_some()
    }

    /// Like `search_key_internal`, but returns the node pointer instead of bool.
    ///
    /// Returns `Some(ptr)` if a VISIBLE node (level-0 linked, unmarked — see
    /// [`SkipNode::is_visible`]) with matching key exists, `None` otherwise.
    ///
    /// # Precondition
    ///
    /// The caller **must** hold a pinned epoch guard (a read guard from the collection's stored `guard`).
    pub(crate) fn find_node_internal<Q>(&self, key: &Q) -> Option<*mut SkipNode<T>>
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        let mut preds: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        let head = self.head();
        let mut pred = head;
        let top = self.current_height.load(Ordering::Relaxed);
        debug_assert!(top <= MAX_LEVEL);
        if top < MAX_LEVEL {
            preds[top] = ptr::null_mut();
        }
        let mut curr: *mut SkipNode<T> = std::ptr::null_mut();

        for level in (0..top).rev() {
            // SAFETY: `pred` is HEAD or a traversal-found node, guard-protected.
            // Reading its atomic next pointer is safe.
            curr = unsafe {
                let pred_next = SkipNode::get_next(pred, level);
                if MarkedPtr::new(pred_next).is_any_marked() {
                    let (new_pred, new_curr) = self.recover_pred_and_next(level, &preds);
                    pred = new_pred;
                    new_curr
                } else {
                    pred_next
                }
            };

            while !curr.is_null() {
                // SAFETY: `curr` is non-null (loop guard), loaded from a live node's
                // atomic next pointer, and guard-protected against reclamation.
                unsafe {
                    let next = SkipNode::get_next(curr, level);

                    // Prefetch next node's cache line while we compare curr's key.
                    // Overlaps memory latency with the comparison work below.
                    prefetch_read(next);

                    if MarkedPtr::new(next).is_any_marked() {
                        (pred, curr) = self.snip_marked_node(level, pred, curr, next, &preds);
                        continue;
                    }

                    if (*curr).key().borrow() < key {
                        pred = curr;
                        curr = next;
                    } else {
                        break;
                    }
                }
            }

            preds[level] = pred;
        }

        // SAFETY: `curr` is non-null (short-circuit `&&` below checks `is_null` first),
        // guard-protected, found at level 0. Reading key and next[0] is safe on a
        // valid node. Presence is decided by the ONE shared resolution
        // (`resolve_replacement` over the level-0 mark) so contains/find/insert/
        // delete/iteration agree (the one-predicate rule): an UPDATE-marked candidate resolves
        // to its same-key replacement (present), a DELETE-marked one to absent.
        if !curr.is_null() && unsafe { (*curr).key().borrow() == key } {
            unsafe { SkipNode::resolve_replacement(curr) }
        } else {
            None
        }
    }

    /// Link a new node at a specific level.
    ///
    /// Tries to CAS pred.next[level] from expected_succ to new_node.
    /// new_node.next[level] should already be set to expected_succ.
    ///
    /// Returns Ok(()) on success, Err(actual) on CAS failure.
    #[inline]
    #[allow(dead_code)]
    unsafe fn link_at_level(
        &self,
        level: usize,
        pred: SkipNodePtr<T>,
        new_node: SkipNodePtr<T>,
        expected_succ: SkipNodePtr<T>,
    ) -> Result<(), *mut SkipNode<T>> {
        // SAFETY: Caller guarantees `pred` is a valid, guard-protected node pointer
        // with `height > level`. The CAS is an atomic operation on a valid AtomicPtr.
        unsafe { SkipNode::cas_next(pred, level, expected_succ, new_node).map(|_| ()) }
    }

    /// Insert a new node at a specific level.
    ///
    /// Handles:
    /// - pred.next changed (concurrent insert - advance pred if smaller key)
    ///
    /// Returns true if successfully linked, false if:
    /// - new_node was marked (being deleted/updated)
    /// - pred.next is marked (being deleted - give up on this level)
    /// - CAS failed (concurrent modification - caller can give up)
    unsafe fn insert_at_level(
        &self,
        level: usize,
        pred: &mut SkipNodePtr<T>,
        new_node: SkipNodePtr<T>,
        node_key: &T,
        preds: &[SkipNodePtr<T>],
    ) -> bool {
        // SAFETY: Caller guarantees all node pointers (`pred`, `new_node`, preds entries)
        // are valid and guard-protected. `new_node` was allocated by `alloc_with_key` and
        // is already published at level 0. All dereferences read atomic fields (next
        // pointers, keys) on live nodes that cannot be reclaimed while the guard is held.
        unsafe {
            loop {
                // Check if new_node is being deleted/updated at level 0
                let node_next_0 = SkipNode::get_next(new_node, 0);
                if MarkedPtr::new(node_next_0).is_any_marked() {
                    return false; // Node is being removed, stop
                }

                // NOTE: there is deliberately NO level-0 mark check on `pred` or on
                // advance candidates here — only marks AT THIS LEVEL matter. A
                // level-0-marked zombie whose teardown is deferred can stay linked
                // (unmarked) at this level indefinitely; refusing to use it and
                // re-reading was an unbounded wait on another thread's physical
                // phase (a spin lock — not lock-free). Using a zombie as pred is
                // SAFE under the mark-before-unlink discipline: the teardown marks
                // each level before unlinking it, so our link CAS below either
                // fails on the marked slot (we recover), or lands first and the
                // teardown's unlink splice `pred.next: zombie -> unmask(zombie.next)`
                // carries our newly linked node.

                let pred_next = SkipNode::get_next(*pred, level);
                let pred_next_marked = MarkedPtr::new(pred_next);
                let pred_next_ptr = pred_next_marked.as_ptr();

                // If pred.next is marked at THIS level, pred is deleted at this
                // level — recover from level+1
                if pred_next_marked.is_any_marked() {
                    *pred = self.recover_pred(level, preds);
                    continue;
                }

                // Advance pred if needed (concurrent insert of smaller key)
                if !pred_next_ptr.is_null()
                    && !(*pred_next_ptr).is_sentinel()
                    && (*pred_next_ptr).height() > level
                    && (*pred_next_ptr).key() < node_key
                {
                    // If the candidate is deleted AT THIS LEVEL, snip it past
                    // (helping) instead of advancing onto it — advancing would
                    // bounce off its marked slot and recover back here forever.
                    let cand_next = SkipNode::get_next(pred_next_ptr, level);
                    let cand_marked = MarkedPtr::new(cand_next);
                    if cand_marked.is_any_marked() {
                        // Success or failure both mean progress (ours or another
                        // thread's CAS on this slot); re-read either way.
                        let _ = SkipNode::cas_next(
                            *pred,
                            level,
                            pred_next_ptr,
                            MarkedPtr::unmask(cand_next),
                        );
                        continue;
                    }
                    *pred = pred_next_ptr;
                    continue;
                }

                // If pred.next is already new_node, we're done
                if pred_next_ptr == new_node {
                    return true;
                }

                // Relaxed PLAIN store: this level isn't linked yet, so only this
                // inserter writes the slot — no other thread can CAS-mark
                // new_node.next[level] before the publishing CAS below makes it
                // reachable, and upper-level DELETE marks happen only in the
                // physical delete phase, which is gated on tower quiescence (the
                // `linked_height` handshake — it cannot start until this linking
                // loop has finished), so this store can never erase a mark. A
                // LEVEL-0 mark may land mid-loop; the loop-top check aborts
                // linking and the publication swap hands us the teardown.
                SkipNode::set_next_relaxed(new_node, level, pred_next_ptr);

                // CAS pred.next from pred_next_ptr to new_node
                // On failure, retry - re-read pred.next and try again
                match SkipNode::cas_next(*pred, level, pred_next_ptr, new_node) {
                    Ok(_) => return true,
                    Err(_) => continue, // CAS failed, retry the loop
                }
            }
        }
    }

    /// Unlink a node at a specific level with full retry logic.
    ///
    /// Handles:
    /// - pred.next != node (already unlinked or concurrent insert happened)
    /// - pred is marked (recover from level+1)
    /// - CAS failure with retry
    ///
    /// With no key bound the reader scans by pointer identity, potentially
    /// to the end of the level. Neither CAS outcome may call user comparisons.
    ///
    /// Returns when node is unlinked at this level (or already was).
    ///
    /// # Safety
    /// The caller pins the traversal and owns cleanup of the quiescent node.
    /// `replacement_ptr` must be the untagged, frozen next of `node` at this
    /// level. The initial predecessor and cached hints precede the target.
    unsafe fn unlink_at_level(
        &self,
        level: usize,
        pred: &mut SkipNodePtr<T>,
        node: SkipNodePtr<T>,
        replacement_ptr: SkipNodePtr<T>,
        node_key: Option<&T>,
        preds: &[SkipNodePtr<T>],
    ) -> u8 {
        // SAFETY: Caller guarantees `pred`, `node`, and preds entries are valid,
        // guard-protected pointers. `node` has been logically marked at this level.
        // All dereferences read atomic next pointers and immutable keys on live nodes.
        // CAS operations are atomic and do not cause UB on failure.
        unsafe {
            loop {
                let pred_next = SkipNode::get_next(*pred, level);
                let pred_next_marked = MarkedPtr::new(pred_next);
                let pred_next_ptr = pred_next_marked.as_ptr();

                // A MARKED slot means PRED ITSELF is deleted at this level. Its
                // frozen value is a snapshot from pred's own teardown — it may
                // point ANYWHERE relative to `node` (even past it, at a key
                // strictly greater, while `node` is still linked elsewhere).
                // NO conclusion may be drawn from a frozen slot: this check must
                // precede every early-return below. Drawing the "already
                // unlinked" conclusions from a dead pred's frozen slot was a
                // RETIRE-WHILE-REACHABLE use-after-free (release-mode SIGSEGV;
                // caught by `debug_assert_unreachable`, unlink reason 4).
                if pred_next_marked.is_any_marked() {
                    *pred = self.recover_pred(level, preds);
                    continue;
                }

                if pred_next_ptr != node {
                    if pred_next_ptr.is_null() {
                        return 2; // end of level — already unlinked
                    }
                    // A helper may have bypassed us before our first load.
                    // From a clean predecessor the suffix must contain the
                    // victim if it is still linked. Starting that suffix at
                    // its frozen successor would then form a cycle. This also
                    // covers an UPDATE replacement with the very same key.
                    // Compare identities only: an unpublished upper slot can
                    // hold an old address that we must never dereference.
                    if pred_next_ptr == replacement_ptr {
                        return 5;
                    }
                    // Without an identity match, stop at a sentinel or a
                    // STRICTLY greater key. An EQUAL key is NOT proof:
                    // a deleted zombie awaiting its
                    // deferred physical phase can coexist at routing levels with
                    // a re-inserted node of the same key, with `node` linked
                    // BEHIND it (pred -> new(k) -> zombie(k)). Advance THROUGH
                    // equal keys; the run is finite.
                    if (*pred_next_ptr).is_sentinel() {
                        return 3; // sentinel boundary — already unlinked
                    }
                    if node_key.is_some_and(|key| (*pred_next_ptr).key() > key) {
                        return 4; // strictly greater key — already unlinked
                    }
                    // Concurrent insert happened (or an equal-key run) — advance pred.
                    // NEVER advance onto a candidate whose own slot is marked at this
                    // level: the loop-top marked-slot check would bounce us to
                    // recover_pred and back here forever (with no other thread
                    // running, that is a SOLO infinite loop — observed via gdb in
                    // update's physical_delete). Same rule as insert_at_level's
                    // advance: help snip the marked candidate instead; success or
                    // failure both mean progress (ours or another thread's CAS).
                    let cand_next = SkipNode::get_next(pred_next_ptr, level);
                    let cand_marked = MarkedPtr::new(cand_next);
                    if cand_marked.is_any_marked() {
                        let _ = SkipNode::cas_next(
                            *pred,
                            level,
                            pred_next_ptr,
                            MarkedPtr::unmask(cand_next),
                        );
                        continue;
                    }
                    *pred = pred_next_ptr;
                    continue;
                }

                // pred.next == node on a CLEAN slot — unlink it.
                // Try to unlink: CAS pred.next from node to replacement
                match SkipNode::cas_next(*pred, level, node, replacement_ptr) {
                    Ok(_) => return 1,
                    Err(actual) => {
                        // Same rule as the loop top: a MARKED actual means pred
                        // died under us — its frozen value proves nothing.
                        if MarkedPtr::new(actual).is_any_marked() {
                            *pred = self.recover_pred(level, preds);
                            continue;
                        }
                        let actual_ptr = MarkedPtr::unmask(actual);
                        // Check if replacement is already linked
                        if actual_ptr == replacement_ptr {
                            return 6; // Already unlinked with this replacement
                        }
                        // CLEAN slot conclusions only — strictly-greater key
                        // (equal keys are advanced through, see above).
                        if actual_ptr.is_null() {
                            return 7;
                        }
                        if (*actual_ptr).is_sentinel() {
                            return 8;
                        }
                        if node_key.is_some_and(|key| (*actual_ptr).key() > key) {
                            return 9;
                        }
                        // Same advance rule as above: never step onto a candidate
                        // whose own slot is marked — help snip it instead (the
                        // recover/advance bounce is a solo infinite loop).
                        let cand_next = SkipNode::get_next(actual_ptr, level);
                        let cand_marked = MarkedPtr::new(cand_next);
                        if cand_marked.is_any_marked() {
                            let _ = SkipNode::cas_next(
                                *pred,
                                level,
                                actual_ptr,
                                MarkedPtr::unmask(cand_next),
                            );
                            continue;
                        }
                        *pred = actual_ptr;
                        continue;
                    }
                }
            }
        }
    }

    /// Find position for a key using proper top-down traversal.
    ///
    /// Returns (predecessors, successors) arrays for levels 0..max_height.
    /// This is O(log n) because we traverse from top level down,
    /// using the position found at each level as starting point for the next.
    ///
    /// # Position-based Optimization (O(1) amortized for sorted batch inserts)
    ///
    /// When `start_preds` is provided (predecessors at all levels from previous position):
    /// - For each level, start from start_preds[level] if valid (key < target and not marked)
    /// - For sorted batch inserts, each pred is typically ~1 node behind target
    /// - This gives O(1) amortized per insert because we only traverse forward ~1 node per level
    ///
    /// Fallback behavior:
    /// - If start_preds[level] is null or invalid, fall back to the pred from level+1
    /// - If no valid pred at any level, start from HEAD
    ///
    /// Monolithic find_position: inlines the per-level traversal directly to give
    /// the compiler maximum optimisation room (single function, no call overhead,
    /// shared register allocation across all levels).
    /// Not marked #[inline] — large function called from insert/remove/find;
    /// let the compiler decide (avoids icache bloat from duplication).
    fn find_position<Q>(
        &self,
        key: &Q,
        max_height: usize,
        start_preds: Option<(&[SkipNodePtr<T>; MAX_LEVEL], usize)>,
        preds: &mut [SkipNodePtr<T>; MAX_LEVEL],
        succs: &mut [SkipNodePtr<T>; MAX_LEVEL],
    ) -> usize
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        let head = self.head();
        let mut last_pred = head;

        // Start from current_height (Relaxed hint) instead of MAX_LEVEL.
        // Skips empty upper levels. Under-reading is safe (starts higher than needed).
        let top = self.current_height.load(Ordering::Relaxed).max(max_height);
        debug_assert!(top <= MAX_LEVEL);

        // Sentinel for recover_pred: stops upward scan above the traversed range.
        // When top == MAX_LEVEL (max_height callers), recover_pred at the highest
        // level gets an empty iterator (no entries above MAX_LEVEL-1), so no
        // sentinel is needed — all preds[0..MAX_LEVEL-1] are written by the loop.
        if top < MAX_LEVEL {
            preds[top] = ptr::null_mut();
        }

        for level in (0..top).rev() {
            // Try to use provided predecessor at this level for O(1) batch optimization.
            // Only adopt `hint_pred` if it is strictly ahead of `last_pred` (from
            // higher levels): otherwise a distant or HEAD hint would reset `last_pred`
            // backward and degrade O(log n) traversal to an O(n) level-0 scan.
            if let Some((hint_preds, valid_height)) = start_preds
                && level < valid_height
            {
                let hint_pred = hint_preds[level];
                // SAFETY: `hint_pred` and `last_pred` are non-null, guard-protected
                // nodes (from a prior `find_position` or HEAD). Height is checked
                // before `get_next` to avoid out-of-bounds on the flexible array
                // member. Sentinel checks guard every `key()` read.
                if !hint_pred.is_null() && !std::ptr::eq(hint_pred, last_pred) {
                    unsafe {
                        if !(*hint_pred).is_sentinel() && (*hint_pred).height() > level {
                            let hint_key = (*hint_pred).key().borrow();
                            let ahead_of_last = (*last_pred).is_sentinel()
                                || hint_key > (*last_pred).key().borrow();
                            if ahead_of_last && hint_key < key {
                                let hint_next = SkipNode::get_next(hint_pred, level);
                                if !MarkedPtr::new(hint_next).is_any_marked() {
                                    last_pred = hint_pred;
                                }
                            }
                        }
                    }
                }
            }

            // SAFETY (debug_assert only): `last_pred` is HEAD or a validated hint
            // node, both guard-protected. Reading `height` is safe on a valid node.
            debug_assert!(
                unsafe { (*last_pred).height() } > level,
                "INVARIANT VIOLATION: last_pred height {} <= level {}",
                unsafe { (*last_pred).height() },
                level,
            );

            // ── inlined find_at_level ──────────────────────────────────────
            let mut pred = last_pred;

            // Load pred.next[level]. If marked, recover and reload.
            // SAFETY: `pred` is HEAD or a validated node from a higher level,
            // guard-protected. Reading its atomic next pointer is safe.
            let mut curr = unsafe {
                let pred_next = SkipNode::get_next(pred, level);
                if MarkedPtr::new(pred_next).is_any_marked() {
                    let (new_pred, new_curr) = self.recover_pred_and_next(level, preds);
                    pred = new_pred;
                    new_curr
                } else {
                    pred_next
                }
            };

            // Horizontal traversal at this level
            while !curr.is_null() {
                // SAFETY: `curr` is non-null (loop guard), loaded from an atomic
                // next pointer of a live node, and guard-protected against reclamation.
                unsafe {
                    let next = SkipNode::get_next(curr, level);

                    // Prefetch next node's cache line while we compare curr's key.
                    // Overlaps memory latency with the comparison work below.
                    prefetch_read(next);

                    if MarkedPtr::new(next).is_any_marked() {
                        // Cold path: marked node — snip or recover
                        (pred, curr) = self.snip_marked_node(level, pred, curr, next, preds);
                        continue;
                    }

                    debug_assert!(
                        !(*curr).is_sentinel(),
                        "INVARIANT VIOLATION: sentinel as curr at level={}",
                        level,
                    );

                    if (*curr).key().borrow() < key {
                        pred = curr;
                        curr = next; // marks are zero on this path
                    } else {
                        break;
                    }
                }
            }
            // ── end inlined find_at_level ──────────────────────────────────

            last_pred = pred;
            preds[level] = pred;

            if level < max_height {
                succs[level] = curr;
            }
        }

        top
    }

    /// Internal insert implementation
    ///
    /// Takes ownership of key. On CAS failure, takes value back for retry.
    ///
    /// # Position-based Optimization (O(1) amortized for sorted batch inserts)
    ///
    /// When `start_preds` is provided (predecessors at all levels from previous position),
    /// the search starts from these predecessors, giving O(1) amortized insertion
    /// for sorted batch inserts.
    fn insert_internal(
        &self,
        key: T,
        start_preds: Option<(&[SkipNodePtr<T>; MAX_LEVEL], usize)>,
        out_preds: &mut [SkipNodePtr<T>; MAX_LEVEL],
    ) -> (Result<*mut SkipNode<T>, T>, usize) {
        // Delegate to insert_internal_with_height with random height
        // NOTE: `size` is deliberately NOT maintained here. A counter on the shared
        // insert path is a single contended cache line that serializes otherwise
        // disjoint concurrent inserts (measured 4x anti-scaling on the set-insert
        // path at 32 threads). Only the MAP layers count (their `len_internal` is
        // O(1)); the set's `SortedCollection::len` walks — O(n) by design.
        self.insert_internal_with_height(key, self.random_level(), start_preds, out_preds)
    }

    /// Set and sentinel inserts never contend on the map counter.
    fn insert_internal_with_height(
        &self,
        key: T,
        height: usize,
        start_preds: Option<(&[SkipNodePtr<T>; MAX_LEVEL], usize)>,
        out_preds: &mut [SkipNodePtr<T>; MAX_LEVEL],
    ) -> (Result<*mut SkipNode<T>, T>, usize) {
        self.insert_at_height(key, height, start_preds, out_preds, None)
    }

    fn insert_counted(&self, entry: T, height: usize) -> Result<SkipNodePtr<T>, T> {
        let mut preds = [ptr::null_mut(); MAX_LEVEL];
        self.insert_at_height(entry, height, None, &mut preds, Some(&self.size))
            .0
    }

    /// Shared level-zero insertion with a caller-selected height.
    ///
    /// Returns `Ok(node)` on success (linearizes at the level-0 publishing CAS), or
    /// `Err(key)` when an UNMARKED node with an equal key is physically present at
    /// level 0 — a visible member, even if its tower is still being linked. The key
    /// is handed back so the map layer can distinguish a live duplicate (genuine
    /// failure) from a claimed tombstone (help finish its delete, then retry).
    /// Marked duplicates never produce `Err`: the retry's traversal snips them.
    fn insert_at_height(
        &self,
        mut key: T,
        height: usize,
        start_preds: Option<(&[SkipNodePtr<T>; MAX_LEVEL], usize)>,
        out_preds: &mut [SkipNodePtr<T>; MAX_LEVEL],
        counter: Option<&AtomicIsize>,
    ) -> (Result<*mut SkipNode<T>, T>, usize) {
        'retry: loop {
            // Find position at all levels, using start preds if available
            // SAFETY: succs entries are only read at levels 0..height-1 below,
            // and find_position writes succs[level] for all level < height.
            let mut succs: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
            let top = self.find_position(&key, height, start_preds, out_preds, &mut succs);

            // Check for duplicates at level 0
            if !succs[0].is_null() {
                // SAFETY: `succs[0]` is non-null (just checked), set by `find_position`
                // during a guard-protected traversal. Reading sentinel flag and key
                // are safe on a valid, non-reclaimed node.
                unsafe {
                    if (*succs[0]).is_sentinel() {
                        continue 'retry;
                    }
                    if (*succs[0]).key() == &key {
                        // Duplicate decision must agree with the read resolution
                        // (the one-predicate rule): an UNMARKED physical duplicate is a member —
                        // even one whose tower is still being linked — and an
                        // UPDATE-marked one resolves to its live same-key
                        // replacement, so the insert fails immediately in both
                        // cases. No waiting on the blocker's inserter (that wait
                        // is an unbounded spin on another thread's progress — not
                        // lock-free).
                        if SkipNode::resolve_replacement(succs[0]).is_some() {
                            return (Err(key), top);
                        }
                        // Replacement chain ends DELETE-marked: logically gone,
                        // so it must not fail this insert, and inserting next to
                        // it would duplicate the key at level 0. Re-traverse —
                        // the traversal itself snips marked nodes (helping, not
                        // waiting): each retry follows either our own successful
                        // snip CAS or another thread's completed modification.
                        continue 'retry;
                    }
                }
            }

            // Create new node with specified height
            let new_node = SkipNode::alloc_with_key(key, height);

            // SAFETY: `new_node` was just allocated by `alloc_with_key` — valid and
            // exclusively owned until the publishing CAS. `out_preds` entries are
            // guard-protected nodes from `find_position`. On CAS failure, `new_node`
            // is still exclusively ours (never published), so `take_value_unlinked`
            // and `dealloc_node_no_drop` are safe. On CAS success, `new_node` is
            // published at level 0; subsequent `insert_at_level` calls link higher
            // levels using guard-protected predecessors.
            unsafe {
                // Relaxed: node is unpublished; the CAS below provides Release.
                for (level, &succ) in succs.iter().enumerate().take(height) {
                    SkipNode::set_next_relaxed(new_node, level, succ);
                }

                let result = SkipNode::cas_next(out_preds[0], 0, succs[0], new_node);

                if result.is_err() {
                    // Safe: node was never linked, we have exclusive ownership
                    key = (*new_node).take_value_unlinked();
                    SkipNode::dealloc_node_no_drop(new_node);
                    continue 'retry;
                }

                // Arm the handoff before the first post-publication comparison.
                PendingTower::new(self, new_node, counter).link(out_preds);

                // Update current_height hint if this node is taller
                let mut cur = self.current_height.load(Ordering::Relaxed);
                while height > cur {
                    match self.current_height.compare_exchange_weak(
                        cur,
                        height,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(h) => cur = h,
                    }
                }

                return (Ok(new_node), top);
            }
        }
    }

    /// Internal remove implementation.
    ///
    /// Only a Pair map removal supplies `Some(&self.size)` as `pair_counter`.
    /// It decrements only on winning the level-zero mark. Set callers pass
    /// `None`. MapEntry counts at the value claim and bypasses this search.
    ///
    /// # Precondition
    ///
    /// The caller **must** hold a pinned epoch guard (a read guard from the collection's stored `guard`) for the
    /// duration of this call. Without it, concurrent reclamation may free
    /// nodes that this traversal is still reading, and the CAS-based mark
    /// sequence may operate on a freed node.
    pub(crate) fn remove_internal<Q>(
        &self,
        key: &Q,
        start_preds: Option<(&[SkipNodePtr<T>; MAX_LEVEL], usize)>,
        pair_counter: Option<&AtomicIsize>,
    ) -> Option<*mut SkipNode<T>>
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        loop {
            // Find the node using O(log n) traversal, with optional start preds.
            // Pass max_height=1 so traversal starts at `current_height` instead of
            // scanning empty upper levels up to MAX_LEVEL; `physical_delete` falls
            // back to HEAD if a node's height transiently exceeds `current_height`.
            let mut preds: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
            let mut succs: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
            self.find_position(key, 1, start_preds, &mut preds, &mut succs);

            if succs[0].is_null() {
                return None;
            }

            // SAFETY: Non-null `succs` and `preds` entries are guard-protected node
            // pointers set by `find_position` (`preds[top..]` and `succs[1..]` stay
            // null under `max_height = 1`, and `physical_delete`/`recover_pred` fall
            // back to HEAD). `succs[0]` is non-null (checked above). We read immutable
            // fields (sentinel flag, key, height) and perform atomic CAS operations on
            // next pointers while the caller's guard prevents reclamation.
            unsafe {
                // A sentinel carries no user key. The pin protects this node.
                if (*succs[0]).is_sentinel() {
                    return None;
                }
                if (*succs[0]).key().borrow() != key {
                    return None;
                }

                // Eligibility — the SAME resolution as every read (the one-predicate rule): a
                // DELETE-marked candidate is "absent" (answering `None` agrees
                // with every concurrent read); an UPDATE-marked one resolves to
                // its live same-key replacement, which is the node this delete
                // must target. A node whose tower is still being linked IS
                // eligible (reads report it present); tower safety is handled
                // inside `mark_and_unlink` by deferring the physical phase until
                // tower quiescence — delete never waits on the inserter, and
                // there is no reachability/publication gate left to spuriously
                // fail a present key.
                let node = SkipNode::resolve_replacement(succs[0])?;

                if self.mark_and_unlink(node, Some(&preds), pair_counter) {
                    // Logical delete won (level-0 mark). Physical unlink + retirement
                    // are handled internally by the handshake winner — the caller must
                    // NOT retire the returned node; it is only an identity/result.
                    return Some(node);
                }

                // Lost the level-0 mark race. To another DELETE the key is gone —
                // answer None (their delete linearized first). To an UPDATE the
                // key is STILL PRESENT, carried by the replacement: returning
                // None for a continuously-present key is a
                // linearizability violation — retry onto the replacement
                // (lock-free: the update we lost to completed its splice).
                let lost_to = MarkedPtr::new(SkipNode::get_next(node, 0));
                if lost_to.is_delete_marked() {
                    return None;
                }
                debug_assert!(lost_to.is_update_marked());
            }
        }
    }

    /// Check map membership under one pin. A false predicate must mean the
    /// value has been irrevocably claimed, so this reader may help unlink it.
    fn map_is_empty(&self, has_value: impl Fn(&T) -> bool) -> bool {
        let _guard = self.guard.pin();
        let head = self.head();
        loop {
            // SAFETY: HEAD is permanent and never marked. The pin protects
            // each published first node and its successor through the retry.
            unsafe {
                let first = SkipNode::get_next(head, 0);
                if first.is_null() {
                    return true;
                }
                let next = MarkedPtr::new(SkipNode::get_next(first, 0));
                if next.is_any_marked() {
                    // The frozen link includes the replacement on UPDATE.
                    // Only the handshake owner may retire the bypassed node.
                    let _ = SkipNode::cas_next(head, 0, first, next.as_ptr());
                } else if has_value((*first).key()) {
                    // Pair is live at the unmarked read. For MapEntry a
                    // non-null value also rules out an intervening claim.
                    return false;
                } else {
                    // A paused claimer still owns the size change and value.
                    // A smaller key can appear before us. Clean by identity
                    // so a panicking comparator cannot strand our retirement.
                    self.mark_and_unlink(first, None, None);
                }
            }
            // Even a frozen null successor says nothing about new insertions
            // ahead of this node. Only a fresh null HEAD link proves emptiness.
        }
    }

    /// Win the level-0 DELETE mark and hand physical cleanup to one runner
    /// via `linked_height`. The mark linearizes a set or Pair removal. A
    /// MapEntry removal has already linearized at its value claim.
    ///
    /// Returns `true` iff this call won the level-0 mark — the delete succeeded.
    /// Returns `false` if another thread marked level 0 first.
    ///
    /// Pass `Some(&self.size)` as `pair_counter` only for a Pair map removal.
    /// The mark winner decrements before keyed cleanup. Set operations,
    /// MapEntry removers and helpers (including `is_empty`) pass `None`.
    ///
    /// Retirement is INTERNAL: `physical_delete` (run here when the tower is
    /// already quiescent, or by the node's inserter when the mark landed
    /// mid-linking) unlinks every level and retires the node through the guard.
    /// Callers must NOT `defer_destroy` the node; the physical-phase winner is
    /// the sole owner of retirement for both sorted and map operations.
    ///
    /// This never waits for a linking loop. If the tower is unfinished,
    /// its inserter takes responsibility for the upper levels.
    ///
    /// # Safety
    /// - The caller must hold a pinned epoch guard.
    /// - `node` must be a valid, guard-protected, non-sentinel node pointer.
    /// - `Some(preds)` must come from a search for this key (stale and null
    ///   entries are allowed). `None` starts at HEAD without comparing keys.
    unsafe fn mark_and_unlink(
        &self,
        node: SkipNodePtr<T>,
        preds: Option<&[SkipNodePtr<T>; MAX_LEVEL]>,
        pair_counter: Option<&AtomicIsize>,
    ) -> bool {
        // SAFETY: per this function's contract, `node` and `preds` entries are valid,
        // guard-protected pointers. All dereferences read atomic next pointers and
        // immutable keys on live nodes; CAS operations are atomic.
        unsafe {
            // OWNERSHIP + LINEARIZATION: first thread to mark level 0 wins. Safe
            // at ANY point of the node's life past its level-0 publishing CAS:
            // level-0 slots are only ever CAS'd after publication (plain stores
            // touch only unlinked upper levels), so this mark cannot be erased.
            let we_own = loop {
                let next = SkipNode::get_next(node, 0);
                let next_marked = MarkedPtr::new(next);

                if next_marked.is_any_marked() {
                    // Already marked by another thread - they own it
                    break false;
                }

                let marked = next_marked.with_mark(true);
                if SkipNode::cas_next_weak(node, 0, next, marked.as_raw()).is_ok() {
                    break true;
                }
                // CAS failed (successor changed under us), retry
            };

            if !we_own {
                return false;
            }

            // Only Pair counts at the mark. Pay before physical cleanup
            // can compare keys and unwind. MapEntry counts at the value
            // claim, so its helpers and set deletions pass no counter.
            if let Some(counter) = pair_counter {
                counter.fetch_sub(1, Ordering::Relaxed);
            }

            // HANDSHAKE: arbitrate the physical phase on `linked_height`'s
            // modification order. Reading `height` proves the inserter's linking
            // loop is done (tower quiescent) — we run the teardown. Reading less
            // means the inserter is still linking: its publication `swap` will
            // return our DEL_PENDING flag and IT runs the teardown. Either way
            // exactly one runner, with no waiting for the other thread.
            //
            // AcqRel: Acquire (when we read `height`) pairs with the inserter's
            // swap-Release so the teardown sees every tower link; Release makes
            // our level-0 mark visible to an inserter that reads the flag.
            let prev = (*node)
                .linked_height
                .fetch_or(DEL_PENDING, Ordering::AcqRel);
            if prev == (*node).height() as u8 {
                self.physical_delete(node, preds);
            }

            true
        }
    }

    /// Splice `new_node` onto `curr` (or the live tail of its UPDATE replacement
    /// chain) at level 0.
    ///
    /// On success returns `Some((replaced_curr, published_node, height))` — where
    /// `published_node` equals the input `new_node` whenever every hop in the
    /// replacement chain preserves `height` (no reallocation). On losing to
    /// `DELETE_MARK`, frees `new_node` before dropping its value and returns `None`.
    ///
    /// # Safety
    /// - The caller must hold a pinned epoch guard.
    /// - `curr` must be a valid, guard-protected, non-sentinel node pointer.
    /// - `new_node` must be an unpublished node allocated with `height` matching `(*curr).height()`.
    #[inline]
    unsafe fn splice_replacement(
        mut curr: SkipNodePtr<T>,
        mut new_node: SkipNodePtr<T>,
        mut height: usize,
    ) -> Option<(SkipNodePtr<T>, SkipNodePtr<T>, usize)> {
        // SAFETY: per contract, `curr` and every published replacement hop are
        // guard-protected; `new_node` is exclusively owned until the Release CAS
        // publishes it.
        unsafe {
            let mut next = SkipNode::get_next(curr, 0);
            loop {
                let next_marked = MarkedPtr::new(next);
                if next_marked.is_delete_marked() {
                    // Deleted under us: this update linearizes after that
                    // delete and fails (reads agree the key is absent).
                    // Free the node allocation before dropping `val` so a
                    // panicking `T::drop` cannot leak `new_node`.
                    let val = (*new_node).take_value_unlinked();
                    SkipNode::dealloc_node_no_drop(new_node);
                    drop(val);
                    return None;
                }
                if next_marked.is_update_marked() {
                    // Replaced under us: follow the winner's replacement
                    // (`as_ptr()`) and retry the splice CAS with the same
                    // `new_node` (lock-free: the winning update completed its
                    // splice).
                    curr = next_marked.as_ptr();
                    debug_assert!(!curr.is_null());
                    let repl_height = (*curr).height();
                    if repl_height != height {
                        // Defensive fallback (all updates preserve height).
                        let val = (*new_node).take_value_unlinked();
                        SkipNode::dealloc_node_no_drop(new_node);
                        height = repl_height;
                        new_node = SkipNode::alloc_with_key(val, height);
                    }
                    next = SkipNode::get_next(curr, 0);
                    continue;
                }
                // Unpublished: plain store; the CAS publishes with Release.
                SkipNode::set_next_relaxed(new_node, 0, next);
                let marked_new = MarkedPtr::new(new_node).with_update_mark(true);
                match SkipNode::cas_next_weak(curr, 0, next, marked_new.as_raw()) {
                    Ok(_) => return Some((curr, new_node, height)),
                    Err(actual) => {
                        // `cas_next_weak` uses Acquire on failure, synchronizing
                        // with a winning splice's Release store.
                        next = actual;
                    }
                }
            }
        }
    }

    /// Physical delete phase: mark every upper level (top-down), unlink the node
    /// at every level, and retire it through the guard. The sole owner of
    /// retirement is the winner of the `linked_height` handshake: the deleter
    /// whose `fetch_or` read `height`, or the inserter whose publication `swap`
    /// read `DEL_PENDING` (a delete landed while it was still linking).
    ///
    /// # Safety
    /// - The caller must hold a pinned epoch guard.
    /// - `node` must be level-0 DELETE- or UPDATE-marked and its
    ///   tower QUIESCENT: the caller won the `linked_height` handshake, proving no
    ///   insert CAS or plain tower store for this node is or will be in flight.
    ///   That is what makes marking + unlinking every level UAF-free under real
    ///   reclamation — no late re-link of a retired node, no mark erased by
    ///   `set_next_relaxed`.
    /// - `preds` as in [`Self::mark_and_unlink`] (stale/null entries tolerated).
    unsafe fn physical_delete(
        &self,
        node: SkipNodePtr<T>,
        preds: Option<&[SkipNodePtr<T>; MAX_LEVEL]>,
    ) {
        // A missing level (e.g. after an interrupted insertion) or a stale
        // predecessor can invoke Ord even after we own retirement. If that
        // comparison unwinds, finish by identity under the original pin.
        // Avoid user code until defer_destroy. During unwind a panic in a
        // reclamation callback or the reachability canary aborts the process.
        struct UnlinkOnUnwind<'a, T: Ord, G: Guard>(&'a SkipList<T, G>, SkipNodePtr<T>);
        impl<T: Ord, G: Guard> Drop for UnlinkOnUnwind<'_, T, G> {
            fn drop(&mut self) {
                // SAFETY: no retirement has run. Frozen slots stay frozen,
                // and already unlinked levels are safe to visit again. None
                // disables both key comparisons and this fallback.
                unsafe { self.0.physical_delete(self.1, None) }
            }
        }
        let fallback = preds.map(|_| UnlinkOnUnwind(self, node));
        // SAFETY: per contract — valid guard-protected pointers; atomic ops on
        // live nodes; quiescent tower makes the full sweep sound.
        unsafe {
            let height = (*node).height();
            // Both paths check frozen successor identity. Only callers
            // with a search path can also use the greater-key shortcut.
            // The empty cache also makes recover_pred restart at HEAD.
            let node_key = preds.map(|_| (*node).key());
            let preds = preds.map_or(&[][..], |path| path.as_slice());
            let start = |level: usize| {
                preds
                    .get(level)
                    .copied()
                    .filter(|p| !p.is_null())
                    .unwrap_or_else(|| self.head())
            };
            #[cfg(debug_assertions)]
            let mut unlink_reasons = [0u8; MAX_LEVEL];

            // Upper levels, top-down: mark (so traversals snip instead of route),
            // then unlink. Concurrent traversals may help unlink any level once
            // it is marked; unlink_at_level tolerates "already unlinked".
            for level in (1..height).rev() {
                let successor = loop {
                    let next = SkipNode::get_next(node, level);
                    let next_marked = MarkedPtr::new(next);

                    if next_marked.is_any_marked() {
                        break next_marked.as_ptr();
                    }

                    let marked = next_marked.with_mark(true);
                    if SkipNode::cas_next_weak(node, level, next, marked.as_raw()).is_ok() {
                        break next;
                    }
                    // CAS failed, retry
                };

                let mut pred = start(level);
                let _r = self.unlink_at_level(level, &mut pred, node, successor, node_key, preds);
                #[cfg(debug_assertions)]
                {
                    unlink_reasons[level] = _r;
                }
            }

            // Level 0 (already marked by the logical phase).
            let successor = MarkedPtr::unmask(SkipNode::get_next(node, 0));
            let mut pred = start(0);
            let _r0 = self.unlink_at_level(0, &mut pred, node, successor, node_key, preds);
            // No more comparisons. Never retry a canary failure or a
            // retirement whose callback might already have taken ownership.
            std::mem::forget(fallback);
            #[cfg(debug_assertions)]
            {
                unlink_reasons[0] = _r0;
            }

            // RETIREMENT: the node is unlinked at every level and, with the tower
            // quiescent, can never be re-linked — safe for deferred reclamation.
            #[cfg(debug_assertions)]
            self.debug_assert_unreachable(node, &unlink_reasons);
            self.guard
                .defer_destroy(node, <SkipNode<T> as CollectionNode<T>>::dealloc_ptr);
        }
    }

    /// Debug canary: walk EVERY level end-to-end and abort if `node` is still
    /// reachable — retiring a reachable node is the use-after-free precursor.
    /// Debug-assertions builds only (run release repros with
    /// `RUSTFLAGS="-C debug-assertions=yes"`).
    #[cfg(debug_assertions)]
    unsafe fn debug_assert_unreachable(&self, node: SkipNodePtr<T>, reasons: &[u8; MAX_LEVEL]) {
        // SAFETY: called under the physical-phase runner's pin; we only read
        // atomic next pointers of guard-protected nodes.
        unsafe {
            for level in (0..(*node).height()).rev() {
                let mut prev: SkipNodePtr<T> = self.head();
                let mut curr = MarkedPtr::unmask(SkipNode::get_next(self.head(), level));
                let mut hops = 0usize;
                while !curr.is_null() && hops < 10_000_000 {
                    if std::ptr::eq(curr, node) {
                        // Count ALL in-edges to `node` at this level (walk the
                        // entire level once more): >1 ⇒ DOUBLE-LINK.
                        let mut in_edges = 0usize;
                        let mut scan = self.head();
                        let mut scan_hops = 0usize;
                        while !scan.is_null() && scan_hops < 10_000_000 {
                            let nxt = SkipNode::get_next(scan, level);
                            if std::ptr::eq(MarkedPtr::unmask(nxt), node) {
                                in_edges += 1;
                            }
                            scan = MarkedPtr::unmask(nxt);
                            if std::ptr::eq(scan, node) {
                                // continue THROUGH node to catch later edges
                            }
                            scan_hops += 1;
                        }
                        let holder_edge = MarkedPtr::new(SkipNode::get_next(prev, level));
                        let holder_l0 = MarkedPtr::new(SkipNode::get_next(prev, 0));
                        let key_rel = if std::ptr::eq(prev, self.head()) {
                            "HEAD"
                        } else if (*prev).key() < (*node).key() {
                            "<"
                        } else if (*prev).key() == (*node).key() {
                            "=="
                        } else {
                            ">"
                        };
                        panic!(
                            "RETIRE-WHILE-REACHABLE: node {:p} (height {}) still linked at \
                             level {} (own slot marked: {}, linked_height: {:#x}); HOLDER {:p}: \
                             key {} node.key, edge marked@level: {} (UPD: {}, DEL: {}), \
                             holder level-0 marked: {} (UPD: {}, DEL: {}), holder linked_height: \
                             {:#x}, holder height: {}, hops from head: {}, IN-EDGES at level: {}, \
                             unlink reason@level: {} (1=cas 2=null 3=sent 4=keygt 5=successor 6=repl 7=enull 8=esent 9=ekeygt)",
                            node,
                            (*node).height(),
                            level,
                            MarkedPtr::new(SkipNode::get_next(node, level)).is_any_marked(),
                            (*node).linked_height.load(Ordering::Relaxed),
                            prev,
                            key_rel,
                            holder_edge.is_any_marked(),
                            holder_edge.is_update_marked(),
                            holder_edge.is_delete_marked(),
                            holder_l0.is_any_marked(),
                            holder_l0.is_update_marked(),
                            holder_l0.is_delete_marked(),
                            (*prev).linked_height.load(Ordering::Relaxed),
                            (*prev).height(),
                            hops,
                            in_edges,
                            reasons[level],
                        );
                    }
                    prev = curr;
                    curr = MarkedPtr::unmask(SkipNode::get_next(curr, level));
                    hops += 1;
                }
            }
        }
    }
}

impl<T: Ord, G: Reclaims<T> + Default> Default for SkipList<T, G> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, G: Guard> Drop for SkipList<T, G> {
    fn drop(&mut self) {
        // SAFETY: `drop` has exclusive `&mut self` access, so no concurrent operations
        // are possible. We walk the level-0 chain starting from HEAD, deallocating
        // each node. Every node was allocated by `alloc_with_key` and is visited
        // exactly once (level-0 chain covers all nodes). HEAD is embedded inline
        // and is not deallocated here.
        unsafe {
            let mut curr = SkipNode::get_next(self.head(), 0);
            curr = MarkedPtr::unmask(curr);

            while !curr.is_null() {
                let next = SkipNode::get_next(curr, 0);
                let next_marked = MarkedPtr::new(next);

                // INVARIANT CHECK: No marked nodes (DELETE or UPDATE) should remain
                // at drop time — every logically deleted/replaced node must have
                // been physically unlinked by its teardown (which always completes
                // within the deleter's, updater's, or inserter's own call) before
                // the collection can be dropped (&mut self ⇒ no in-flight ops).
                if next_marked.is_any_marked() && !(*curr).is_sentinel() {
                    panic!(
                        "INVARIANT VIOLATION: Found marked (deleted/replaced) node at drop \
                         time!\nMarked nodes should have been physically unlinked before drop."
                    );
                }

                let next_clean = next_marked.as_ptr();
                SkipNode::dealloc_node(curr);
                curr = next_clean;
            }

            // head_node is embedded in SkipList - no deallocation needed
        }
    }
}

// Safety: SkipList is thread-safe
unsafe impl<T: Send, G: Guard> Send for SkipList<T, G> {}
unsafe impl<T: Send + Sync, G: Guard> Sync for SkipList<T, G> {}

// ============================================================================
// SortedCollection trait implementation
// ============================================================================

impl<T: Ord, G: Guard> SortedCollectionInternal<T> for SkipList<T, G> {
    type Guard = G;
    type Node = SkipNode<T>;
    type NodePosition = SkipNodePosition<T>;

    fn guard(&self) -> &G {
        &self.guard
    }

    unsafe fn insert_from_internal(
        &self,
        key: T,
        position: Option<&Self::NodePosition>,
    ) -> Option<Self::NodePosition> {
        let start_preds = position.map(|pos| pos.preds());
        // SAFETY: find_position writes preds at all traversed levels (0..top-1).
        // valid_height tracks the boundary so reuse as start_preds is safe.
        let mut preds: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        let (node_res, top) = self.insert_internal(key, start_preds, &mut preds);

        node_res
            .ok()
            .map(|node| SkipNodePosition::new(preds, node, top))
    }

    unsafe fn remove_from_internal(
        &self,
        position: Option<&Self::NodePosition>,
        key: &T,
    ) -> Option<Self::NodePosition> {
        let start_preds = position.map(|pos| pos.preds());
        self.remove_internal(key, start_preds, None)
            .map(|node| SkipNodePosition::from_node(node))
    }

    unsafe fn find_from_internal(
        &self,
        position: Option<&Self::NodePosition>,
        key: &T,
        is_match: bool,
    ) -> Option<Self::NodePosition> {
        let start_preds = position.map(|pos| pos.preds());
        // SAFETY: find_position writes preds at all traversed levels (0..top-1)
        // and succs[0] (since max_height=1); `valid_height = top` bounds reuse.
        let mut preds: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        let mut succs: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        let top = self.find_position(key, 1, start_preds, &mut preds, &mut succs);

        if is_match {
            // Exact match required
            if !succs[0].is_null() {
                // SAFETY: `succs[0]` is non-null (just checked), set by `find_position`
                // during guard-protected traversal. Reading sentinel flag and key are
                // safe on a valid, non-reclaimed node.
                unsafe {
                    // A sentinel carries no user key. The pin protects this node.
                    if (*succs[0]).is_sentinel() {
                        return None;
                    }
                    // Exact match counts only if VISIBLE — the same predicate as
                    // contains/find_node_internal (`find -> Some` while
                    // `contains -> false` on the same thread is non-linearizable).
                    // An UPDATE-marked candidate resolves to its live same-key
                    // replacement; DELETE-marked resolves to absent.
                    if (*succs[0]).key().borrow() == key
                        && let Some(carrier) = SkipNode::resolve_replacement(succs[0])
                    {
                        return Some(SkipNodePosition::new(preds, carrier, top));
                    }
                }
            }
            None
        } else {
            // Return position at insertion point (preds). NOTE: `preds[0]` may be
            // the HEAD sentinel (key below all elements) — callers must not call
            // `NodePosition::key()` on a predecessor position (its `# Safety` forbids it).
            Some(SkipNodePosition::new(preds, preds[0], top))
        }
    }

    /// Apply a function to the given node's value.
    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&T) -> R,
    {
        let curr = MarkedPtr::unmask(node);

        if curr.is_null() || curr == self.head() {
            return None;
        }

        // SAFETY: `curr` is non-null and not HEAD (both checked above). The
        // caller holds a guard, so the node cannot be reclaimed. Reading
        // the immutable key field is safe on a valid, initialized node.
        unsafe { Some(f((*curr).key())) }
    }

    unsafe fn first_node_internal(&self) -> Option<*mut Self::Node> {
        // SAFETY: HEAD is always valid (embedded in SkipList). We traverse the
        // level-0 chain reading atomic next pointers. The guard (held by caller
        // or implicitly via SortedCollection::first()) protects against reclamation.
        // Yield only live carriers — the same resolution as contains/find/insert/
        // delete (the one-predicate rule): DELETE-marked nodes are skipped; an UPDATE-marked node
        // is skipped too, but its replacement (the very next node, same key) is
        // the natural next candidate, so a plain walk that yields the first
        // unmarked node implements "follow the replacement chain" for free.
        unsafe {
            // Start from head's next at level 0 (bottom level has all nodes)
            let mut curr = MarkedPtr::unmask(SkipNode::get_next(self.head(), 0));

            while !curr.is_null() {
                if SkipNode::is_visible(curr) {
                    return Some(curr);
                }
                curr = MarkedPtr::unmask(SkipNode::get_next(curr, 0));
            }

            None
        }
    }

    unsafe fn next_node_internal(&self, node: *mut Self::Node) -> Option<*mut Self::Node> {
        let node = MarkedPtr::unmask(node);

        if node.is_null() {
            return None;
        }

        // SAFETY: `node` is non-null (checked above) and guard-protected. We read
        // atomic next pointers at level 0, advancing to the next live carrier
        // (same resolution as contains/find — the one-predicate rule); DELETE-marked nodes are
        // skipped. SAME-KEY REPLACEMENT SKIP: the key at
        // `node` was already yielded; a forward-splice UPDATE links `node`'s
        // replacement (equal key) right after it, and update-chains can extend
        // this run — yielding any of them would produce the key twice. Keys are
        // unique among live carriers, so skip every candidate whose key equals
        // `node`'s; the genuine successor has a strictly greater key. All
        // traversed nodes are protected by the guard.
        unsafe {
            // HEAD / sentinel inputs carry no key (don't read it — the SortedList
            // analog of this skip read the key unconditionally and panics on the
            // HEAD sentinel — it carries no key): nothing was yielded, so nothing to skip.
            let node_key = if std::ptr::eq(node, self.head()) || (*node).is_sentinel() {
                None
            } else {
                Some((*node).key())
            };
            let mut curr = MarkedPtr::unmask(SkipNode::get_next(node, 0));

            while !curr.is_null() {
                let same_key = match node_key {
                    Some(k) if !(*curr).is_sentinel() => (*curr).key() == k,
                    _ => false,
                };
                if SkipNode::is_visible(curr) && !same_key {
                    return Some(curr);
                }
                curr = MarkedPtr::unmask(SkipNode::get_next(curr, 0));
            }
        }

        None
    }

    /// Insert a sentinel node with MAX_LEVEL height.
    ///
    /// For skip lists, sentinels need MAX_LEVEL height to enable O(log n)
    /// searches within buckets in split-ordered hash tables.
    ///
    unsafe fn insert_sentinel(
        &self,
        key: T,
        position: Option<&Self::NodePosition>,
    ) -> Option<Self::NodePosition> {
        let start_preds = position.map(|pos| pos.preds());
        let mut preds = [ptr::null_mut(); MAX_LEVEL];
        let (node_res, top) =
            self.insert_internal_with_height(key, MAX_LEVEL, start_preds, &mut preds);

        node_res
            .ok()
            .map(|node| SkipNodePosition::new(preds, node, top))
    }

    /// Forward-splice node-replacement update; see the dedicated protocol
    /// section comment below ("Node-replacement UPDATE (forward splice)").
    /// Retirement of the replaced node is INTERNAL (physical-phase winner), per
    /// the trait contract.
    ///
    /// NOTE: do not call this on a `SkipList<MapEntry<K, V>>` — mixing
    /// node-replacement with the value-CAS/tombstone protocol is outside the map
    /// contract (same rule as set-API mutation on a value-CAS map).
    unsafe fn update_internal(
        &self,
        position: Option<&Self::NodePosition>,
        new_value: T,
    ) -> Option<Self::NodePosition> {
        let start_preds = position.map(|pos| pos.preds());
        let mut preds: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        let mut succs: [SkipNodePtr<T>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        // Start at `current_height` (max_height=1) instead of scanning all MAX_LEVEL
        // empty slots; any upper-level null pred above `top` falls back to HEAD below.
        let top = self.find_position(&new_value, 1, start_preds, &mut preds, &mut succs);

        let initial = succs[0];
        if initial.is_null() {
            return None;
        }

        // SAFETY: `initial` and all non-null preds/succs entries are guard-protected
        // nodes from `find_position` (caller holds the pin per the trait contract).
        // `new_node` is exclusively owned until the splice CAS publishes it; every
        // non-published exit reclaims its memory via `take_value_unlinked` +
        // `dealloc_node_no_drop` before dropping the value.
        unsafe {
            if (*initial).is_sentinel() || (*initial).key() != &new_value {
                return None;
            }

            // Resolve any already-published UPDATE replacement chain before
            // allocating, and bail out immediately if `initial` (or its chain)
            // is DELETE-marked.
            let curr = SkipNode::resolve_replacement(initial)?;

            // Match the replaced node's height: every node in an UPDATE
            // replacement chain preserves height, so `new_node` can be reused
            // across update-vs-update contention without reallocating or
            // restarting `find_position` from HEAD.
            let height = (*curr).height();
            let new_node = SkipNode::alloc_with_key(new_value, height);

            // SPLICE — the linearization point on success.
            let (curr, new_node, height) = Self::splice_replacement(curr, new_node, height)?;
            // The replacement is visible. Even old-node cleanup can compare
            // keys, so establish the new node's handoff before running it.
            let tower = PendingTower::new(self, new_node, None);

            // `curr` is now a level-0-marked zombie — run or hand off its
            // physical teardown exactly as delete does. `size` is untouched
            // (replacement, not removal).
            let prev = (*curr)
                .linked_height
                .fetch_or(DEL_PENDING, Ordering::AcqRel);
            if prev == height as u8 {
                self.physical_delete(curr, Some(&preds));
            }

            let mut new_preds = preds;
            tower.link(&mut new_preds);

            Some(SkipNodePosition::new(new_preds, new_node, top))
        }
    }
}

impl<T: Ord, G: Guard> SortedCollection<T> for SkipList<T, G> {
    fn contains(&self, key: &T) -> bool {
        let _guard = self.guard.pin();
        self.search_key_internal(key)
    }

    // `update` uses the default `SortedCollection::update` (a presence check): a set has
    // no value to update. The key->value maps use `SkipList<MapEntry<K,V>>` (value-CAS)
    // or `SkipList<Pair<K,V>>` (node-replacement via `update_internal` below).
}

// ============================================================================
// Node-replacement UPDATE (forward splice) — SortedCollectionInternal::update_internal
// ============================================================================
//
// `update_internal` replaces the key's carrier node with a fresh node holding
// the new value, with NO window where the key is absent and NO waiting on any
// other thread:
//
//   Level 0:  pred ──► curr ─────────────► succ
//                 splice CAS: curr.next[0]: succ → new|UPDATE_MARK
//   Level 0:  pred ──► curr ──U──► new ──► succ        ← LINEARIZATION POINT
//
// The single CAS atomically marks `curr` replaced AND publishes `new` (same
// key) right after it: every reader either lands on `curr` pre-CAS (live) or
// follows the UPDATE mark to `new` post-CAS (`resolve_replacement`) — the key
// is continuously present. `curr`'s teardown then reuses the DELETE machinery
// verbatim: it is a level-0-marked zombie, so the `linked_height` handshake
// picks exactly one runner for `physical_delete` (this updater if the tower is
// quiescent, else `curr`'s still-linking inserter), which unlinks every level —
// the level-0 unlink splices `pred -> new` automatically because the
// replacement IS `unmask(curr.next[0])` — and retires `curr`. Traversal snips
// of the UPDATE-marked level-0 slot preserve the splice for the same reason.
//
// Mark interactions on next[0] (each is one CAS expecting an UNMARKED value,
// so the illegal UPD|DEL double-mark state is never created):
//   - update vs delete: whoever marks first wins. A losing update observes
//     DELETE and reports the key absent (linearizes after the delete); a losing
//     delete observes UPDATE and retries onto the replacement.
//   - update vs update: the loser follows the winner's replacement and retries.
//   - update vs `curr`'s in-flight insert: the splice is a level-0 CAS (always
//     safe post-publication); teardown defers to the inserter via the handshake.
//
// `size` is untouched throughout: a replacement is not a membership change.

// ============================================================================
// Value-CAS map: SkipList<MapEntry<K, V>>
// ============================================================================
//
// `SkipList` provides two `MapCollection` backends with distinct trade-offs:
//   1. `SkipList<MapEntry<K, V>>` (below): value behind an `AtomicPtr`, so
//      `update` is a single value-pointer CAS without replacing or relinking
//      the node tower.
//   2. `SkipList<Pair<K, V>>` (further below): value stored inline in the node
//      (single allocation per entry, better read locality), using the
//      forward-splice node-replacement `update_internal` protocol and the
//      `linked_height` handshake for epoch-safe retirement.
//
// In the value-CAS backend, the node is NEVER replaced, and the value pointer
// carries BOTH the value and the entry's logical presence (null = tombstone),
// giving single-atomic update↔remove linearization (see `map_entry.rs`):
//   - `update`  = value-pointer CAS that fails on the tombstone; retires the old
//     value through the guard (epoch-safe by construction).
//   - `remove`  = CLAIM the value (swap null) — the linearization point — then
//     retire the claimed value, physically delete the node, and clone-under-pin.
//   - reads (`get`/`get_ref`/`find_and_apply`/`contains`) treat a null value
//     pointer as absent.
//   - `insert` HELPS finish a claimed (tombstoned) duplicate's physical delete
//     (mark + unlink via the shared machinery) and retries — it never waits.
// Set-API mutation (`SortedCollection::insert/delete`) on a map-typed list is NOT
// part of the map contract: it bypasses the tombstone protocol (a set-delete can
// still race a value-CAS update) — use the `MapCollection` API exclusively.

impl<K, V, G: Guard> MapCollectionInternal<K, V> for SkipList<MapEntry<K, V>, G>
where
    K: Eq + Ord,
{
    type Guard = G;
    type Node = SkipNode<MapEntry<K, V>>;

    fn guard(&self) -> &G {
        &self.guard
    }

    unsafe fn insert_internal(&self, key: K, value: V) -> Option<*mut Self::Node> {
        let mut entry = MapEntry::new(key, value);
        loop {
            match self.insert_counted(entry, self.random_level()) {
                Ok(node) => return Some(node),
                Err(e) => {
                    // A node with this key is physically present and UNMARKED at
                    // level 0 (set-level Err contract). If its value is LIVE, the
                    // insert genuinely fails — consistent with map reads, which
                    // report a live entry present even while its tower is still
                    // being linked. If it is a claimed TOMBSTONE, the remove
                    // already linearized (reads say "absent"), so failing would be
                    // a program-order linearizability violation; instead HELP the
                    // remover's physical phase to completion (mark level 0 via the
                    // shared machinery — never wait for the remover) and retry.
                    // Lock-free: every retry follows our own successful mark/snip
                    // or another thread's completed operation.
                    entry = e;
                    let mut hpreds: [SkipNodePtr<MapEntry<K, V>>; MAX_LEVEL] =
                        [ptr::null_mut(); MAX_LEVEL];
                    let mut succs: [SkipNodePtr<MapEntry<K, V>>; MAX_LEVEL] =
                        [ptr::null_mut(); MAX_LEVEL];
                    self.find_position(entry.key(), 1, None, &mut hpreds, &mut succs);
                    let existing = succs[0];
                    if existing.is_null() {
                        continue; // blocker already gone — retry
                    }
                    // SAFETY: `existing` is guard-protected (caller's pin), set by
                    // find_position during the traversal above.
                    unsafe {
                        if (*existing).is_sentinel()
                            || CollectionNode::key(&*existing).key() != entry.key()
                            || !SkipNode::is_visible(existing)
                        {
                            // Different/absent/already-marked blocker: the
                            // re-traversal on retry handles it (snips marked).
                            continue;
                        }
                        if CollectionNode::key(&*existing).value_ptr().is_some() {
                            return None; // genuine live duplicate (drops the new entry)
                        }
                        // Claimed tombstone: finish the delete ourselves. Win or
                        // lose the mark race (vs the remover or another helper),
                        // the node is marked afterwards and the retry's traversal
                        // snips it. The handshake winner retires the node.
                        self.mark_and_unlink(existing, Some(&hpreds), None);
                    }
                }
            }
        }
    }

    /// Claim-first map removal (see [`MapEntry::claim_value`]): the CLAIM is the
    /// linearization point. This pointer-returning trait method cannot hand the
    /// claimed value to the caller, so it retires it unread — prefer the explicit
    /// [`MapCollection::remove`] implementation below for an owned result.
    /// It schedules destruction before cloning under the same pin.
    /// Returns `Some(node)` iff this call won the claim (the removal). The node is
    /// never the caller's to retire: the backend owns node retirement through the
    /// physical-phase winner (see `mark_and_unlink`).
    unsafe fn remove_internal(&self, key: &K) -> Option<*mut Self::Node> {
        // SAFETY: caller holds a pinned guard (trait contract).
        unsafe {
            let node = self.find_node_internal(key)?;
            let entry = CollectionNode::key(&*node);
            let claimed = entry.claim_value()?;
            // Only the value claimer decrements for MapEntry. An insert
            // or is_empty helper may win the later mark.
            self.size.fetch_sub(1, Ordering::Relaxed);
            self.guard
                .defer_destroy(claimed, MapEntry::<K, V>::drop_value);
            self.finish_remove_claimed(node, key);
            Some(node)
        }
    }

    unsafe fn find_internal(&self, key: &K) -> Option<*mut Self::Node> {
        let node = self.find_node_internal(key)?;
        // Tombstone gate: a claimed entry is logically ABSENT even while its node is
        // still linked and unmarked (map remove claims first, then marks + unlinks).
        // SAFETY: `node` is guard-protected (caller's pin).
        unsafe { CollectionNode::key(&*node).value_ptr() }?;
        Some(node)
    }

    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R,
    {
        let curr = MarkedPtr::unmask(node);
        if curr.is_null() || std::ptr::eq(curr, self.head()) {
            return None;
        }
        // SAFETY: `curr` is non-null and not HEAD; the caller holds a guard, so the
        // node — and the value observed by the load below — cannot be reclaimed for
        // the duration of `f`. The null check guards the tombstone state (entry
        // claimed by a concurrent remove between our find and this load).
        unsafe {
            let entry = CollectionNode::key(&*curr);
            let value = entry.value_ptr()?;
            Some(f(entry.key(), value.as_ref()))
        }
    }

    /// Epoch-safe value update: locate the entry by key, CAS in the new value, and
    /// retire the OLD VALUE via the guard. The node is never replaced or retired —
    /// only the old value. Returns `true` if the key existed, `false` otherwise.
    ///
    /// Linearizes at the value CAS ([`MapEntry::replace_value`]), which FAILS on a
    /// remover's tombstone — so an update can never succeed after a remove it races,
    /// and a successful update's value is always observable (the racing remover
    /// returns it). This is what makes update↔remove histories linearizable.
    unsafe fn update_internal(&self, key: K, value: V) -> bool {
        // find_node_internal precondition (pinned guard) is met by the caller.
        let node = match self.find_node_internal(&key) {
            Some(n) => n,
            None => return false,
        };
        let curr = MarkedPtr::unmask(node);
        if curr.is_null() || std::ptr::eq(curr, self.head()) {
            return false;
        }
        // SAFETY: `curr` is a live, guard-protected entry node; `old` (if returned) is
        // unreachable once the CAS lands (the entry now points at the new value), so
        // retiring it through the epoch guard is correct.
        unsafe {
            let entry = CollectionNode::key(&*curr);
            match entry.replace_value(value) {
                Some(old) => {
                    self.guard.defer_destroy(old, MapEntry::<K, V>::drop_value);
                    true
                }
                // Tombstone: a concurrent remove claimed the entry — the update
                // linearizes after it and fails.
                None => false,
            }
        }
    }

    unsafe fn len_internal(&self) -> usize {
        self.size.load(Ordering::Relaxed).max(0) as usize
    }
}

impl<K, V, G: Guard> MapCollection<K, V> for SkipList<MapEntry<K, V>, G>
where
    K: Eq + Ord,
{
    fn contains(&self, key: &K) -> bool {
        facade::contains::<Self, K, V>(self, key)
    }

    fn insert(&self, key: K, value: V) -> bool {
        facade::insert::<Self, K, V>(self, key, value)
    }

    fn find_and_apply<F, R>(&self, key: &K, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R,
    {
        facade::find_and_apply::<Self, K, V, F, R>(self, key, f)
    }

    /// Claim-first removal. Linearizes at `MapEntry::claim_value` — the unique
    /// winner of the value claim IS the removal, regardless of who later wins the
    /// physical level-0 mark. This serializes remove against the value-CAS `update`
    /// on the SAME atomic (the value pointer), so `remove` always returns the
    /// then-current value: a history like `update(k,v2)->true` + `remove(k)->v1` is
    /// impossible (the update either precedes the claim — remove returns v2 — or
    /// observes the tombstone and fails).
    fn remove(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        let _guard = self.guard.pin();
        // SAFETY: guard pinned above for the find, claim, clone, and physical delete.
        unsafe {
            let node = self.find_node_internal(key)?;
            let entry = CollectionNode::key(&*node);
            // REMOVE linearization point: claim the value (null tombstone).
            let claimed = entry.claim_value()?;
            // Map-layer counting: -1 at the claim (unique winner; see remove_internal).
            self.size.fetch_sub(1, Ordering::Relaxed);
            // Retire the claimed value and finish physical node deletion BEFORE
            // cloning: `_guard` keeps `claimed` alive through `clone()` (and
            // concurrent pinned readers may still hold a borrow, so it must never
            // be freed inline). Ordering cleanup before `clone()` ensures that a
            // panicking `V::clone` neither leaks `claimed` nor strands the
            // tombstoned node. Node retirement happens inside the physical-phase
            // winner (`mark_and_unlink` handshake), never here.
            self.guard
                .defer_destroy(claimed, MapEntry::<K, V>::drop_value);
            self.finish_remove_claimed(node, key);
            let value = (*claimed).clone();
            Some(value)
        }
    }

    fn update(&self, key: K, value: V) -> bool {
        facade::update::<Self, K, V>(self, key, value)
    }

    fn is_empty(&self) -> bool {
        self.map_is_empty(|entry| entry.value_ptr().is_some())
    }

    fn len(&self) -> usize {
        facade::len::<Self, K, V>(self)
    }
}

/// Zero-copy guarded value read for the value-CAS map.
impl<K, V, G: Guard> SkipList<MapEntry<K, V>, G>
where
    K: Eq + Ord,
{
    /// Physically delete a CLAIMED entry node: drive the shared logical/physical
    /// delete machinery (`mark_and_unlink`). Called after [`MapEntry::claim_value`]
    /// won (the logical removal already happened). The backend removal path
    /// retires the claimed value before this call. The handshake winner
    /// retires the node, possibly later in the inserter.
    ///
    /// An insert or is_empty helper may have already won the level-0 mark.
    ///
    /// # Safety
    /// - The caller must hold a pinned epoch guard covering `node` since before the
    ///   claim.
    /// - `node` must be the entry node whose value this thread just claimed.
    unsafe fn finish_remove_claimed(&self, node: *mut SkipNode<MapEntry<K, V>>, key: &K) {
        // Re-locate to collect fresh predecessors. Identity check: keys are unique
        // among unmarked nodes, so as long as `node` is unmarked it is reachable at
        // level 0 and find_position must land exactly on it. If it doesn't, another
        // thread won the level-0 mark (only marked nodes become unreachable)
        // and is responsible for the cleanup handshake.
        let mut preds: [SkipNodePtr<MapEntry<K, V>>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        let mut succs: [SkipNodePtr<MapEntry<K, V>>; MAX_LEVEL] = [ptr::null_mut(); MAX_LEVEL];
        self.find_position(key, 1, None, &mut preds, &mut succs);

        if succs[0] != node {
            // SAFETY (debug only): `node` is guard-protected per contract.
            debug_assert!(
                MarkedPtr::new(unsafe { SkipNode::get_next(node, 0) }).is_any_marked(),
                "claimed node unreachable at level 0 but not marked"
            );
            return;
        }

        // SAFETY: contract of this fn — `node` valid, guard-protected; `preds`
        // fresh from find_position for `node`'s key.
        unsafe {
            self.mark_and_unlink(node, Some(&preds), None);
        }
    }

    /// Look up `key` and return a guard-protected handle to its value — the map analog
    /// of [`SortedCollection::find`]. The returned `GuardedRef` holds its own pinned
    /// epoch guard, so the value stays alive — and a concurrent value-CAS `update`
    /// cannot reclaim it — for as long as the handle is held, without cloning `V`.
    ///
    /// Drop the handle promptly: while alive it pins the epoch and stalls reclamation.
    /// To keep a value past the read, deref and clone the inner `V`; for an owned copy
    /// directly, use [`MapCollection::get`].
    pub fn get_ref(&self, key: &K) -> Option<<G as Guard>::GuardedRef<'_, V>> {
        let _guard = self.guard.pin();
        // SAFETY: guard pinned above for the find + value-pointer load.
        let node = self.find_node_internal(key)?;
        let curr = MarkedPtr::unmask(node);
        if curr.is_null() || std::ptr::eq(curr, self.head()) {
            return None;
        }
        // SAFETY: under the pin, `curr` and its current value are protected. `make_ref`
        // pins its OWN guard before referencing the value pointer, so the returned handle
        // keeps the value alive after `_guard` drops; a concurrent `update`/`remove`'s
        // CAS/claim + deferred free of the old value cannot run while any such handle
        // is held. The null check guards the tombstone state (entry claimed by a
        // concurrent remove between our find and this load) — logically absent.
        unsafe {
            let value_ptr = CollectionNode::key(&*curr).value_ptr()?;
            Some(self.guard.make_ref(value_ptr.as_ptr()))
        }
    }
}

// ============================================================================
// Node-replacement map: SkipList<Pair<K, V>>
// ============================================================================
//
// The second map backend: the value lives INLINE in the node — no `AtomicPtr`
// indirection, so reads touch one allocation (better locality than the
// `MapEntry` value-CAS backend) — and `update` is the forward-splice node
// replacement (`update_internal` above): the key is never absent during an
// update, and no operation waits on any other thread.
//
// update↔remove still serialize on ONE atomic — the carrier's level-0 next
// pointer (update's splice CAS vs delete's DELETE-mark CAS, both expecting an
// unmarked value) — so `remove` always returns the then-current value: an
// update either precedes the mark (the remove targets and returns the
// REPLACEMENT's value, via the lost-to-update retry) or observes the mark and fails.
// This is the node-replacement analog of the value-CAS map's then-current-value guarantee.
//
// `Pair`'s Eq/Ord are KEY-ONLY, so lookups and replacement matching ignore the
// value. Retirement is internal to the physical-phase winner. Both remove and
// update use the same mark-and-unlink handshake, and callers never retire the
// returned node. Unlike SortedList/SkipTrie, `update_internal` therefore does
// not call `defer_destroy` directly.

impl<K, V, G: Guard> MapCollectionInternal<K, V> for SkipList<Pair<K, V>, G>
where
    K: Eq + Ord,
{
    type Guard = G;
    type Node = SkipNode<Pair<K, V>>;

    fn guard(&self) -> &G {
        &self.guard
    }

    unsafe fn insert_internal(&self, key: K, value: V) -> Option<*mut Self::Node> {
        // Err = a live carrier of this key exists (genuine duplicate, consistent
        // with map reads). Marked blockers are snipped/resolved inside the
        // set-level retry — this backend has no tombstones, so no helping loop
        // is needed here (unlike the MapEntry impl).
        self.insert_counted(Pair::new(key, value), self.random_level())
            .ok()
    }

    unsafe fn remove_internal(&self, key: &K) -> Option<*mut Self::Node> {
        // Logical removal (won the level-0 mark; retries past lost-to-update —
        // lost-to-update retry). The backend owns retirement through the unique
        // physical-phase winner; the caller must never retire the returned node.
        // Map-layer counting: -1 iff THIS call won the mark (unique winner).
        SkipList::remove_internal(self, key, None, Some(&self.size))
    }

    unsafe fn find_internal(&self, key: &K) -> Option<*mut Self::Node> {
        // resolve_replacement inside makes an UPDATE-marked carrier resolve to
        // its replacement — reads never miss a continuously-present key.
        self.find_node_internal(key)
    }

    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R,
    {
        let curr = MarkedPtr::unmask(node);
        if curr.is_null() || std::ptr::eq(curr, self.head()) {
            return None;
        }
        // SAFETY: non-null and not HEAD (checked); the caller holds a pinned
        // guard (trait contract), so the node cannot be reclaimed while `f`
        // runs. The pair is immutable for the node's lifetime — updates REPLACE
        // nodes, never mutate them.
        unsafe {
            let node_ref = &*curr;
            if node_ref.is_sentinel() {
                return None;
            }
            let pair = CollectionNode::key(node_ref);
            Some(f(&pair.key, &pair.value))
        }
    }

    unsafe fn update_internal(&self, key: K, value: V) -> bool {
        // SAFETY: guard pinned by caller (MapCollection::update). Old-node
        // retirement is INTERNAL to the node-replacement update (uniform trait
        // contract) — never defer here.
        unsafe {
            SortedCollectionInternal::update_internal(self, None, Pair::new(key, value)).is_some()
        }
    }

    unsafe fn len_internal(&self) -> usize {
        self.size.load(Ordering::Relaxed).max(0) as usize
    }
}

impl<K, V, G: Guard> MapCollection<K, V> for SkipList<Pair<K, V>, G>
where
    K: Eq + Ord,
{
    fn contains(&self, key: &K) -> bool {
        facade::contains::<Self, K, V>(self, key)
    }

    fn insert(&self, key: K, value: V) -> bool {
        facade::insert::<Self, K, V>(self, key, value)
    }

    fn find_and_apply<F, R>(&self, key: &K, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R,
    {
        facade::find_and_apply::<Self, K, V, F, R>(self, key, f)
    }

    /// Retirement belongs to the backend's physical-phase winner. This public
    /// method only clones under its pin; it must never retire the returned node.
    ///
    /// Linearizes at the level-0 DELETE mark, serialized against update's
    /// splice CAS on the same atomic — the returned value is therefore always
    /// the then-current one (see the section comment above).
    fn remove(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        let _guard = self.guard.pin();
        // SAFETY: guard pinned above; the node returned by `remove_internal` is
        // guard-protected for the duration of the clone.
        unsafe {
            let node = MapCollectionInternal::remove_internal(self, key)?;
            Some(CollectionNode::key(&*node).value.clone())
        }
    }

    fn update(&self, key: K, value: V) -> bool {
        facade::update::<Self, K, V>(self, key, value)
    }

    fn is_empty(&self) -> bool {
        self.map_is_empty(|_| true)
    }

    fn len(&self) -> usize {
        facade::len::<Self, K, V>(self)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::{SkipList, SkipNodePosition};
    use crate::DeferredGuard;
    use crate::data_structures::{SortedCollection, SortedCollectionInternal};

    // Positions must be move-only to prevent stale pointer reuse across guard epochs.
    static_assertions::assert_not_impl_any!(SkipNodePosition<i32>: Copy, Clone);

    // Common tests (test_basic_operations, test_concurrent_operations, etc.)
    // are in sorted_collection_core_tests.rs and run via deferred_collection_tests.rs

    #[test]
    fn test_trait_methods() {
        // Tests SortedCollection trait methods directly on SkipList
        let list: SkipList<i32, DeferredGuard> = SkipList::new();

        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        unsafe {
            // insert_from_internal
            assert!(list.insert_from_internal(5, None).is_some());
            assert!(list.insert_from_internal(3, None).is_some());
            assert!(list.insert_from_internal(5, None).is_none()); // Duplicate

            // find_from_internal
            assert!(list.find_from_internal(None, &5, true).is_some());
            assert!(list.find_from_internal(None, &99, true).is_none());

            // remove_from_internal — retirement is INTERNAL (the physical-phase
            // winner defer_destroys the node); the returned position is identity
            // only and must NOT be manually deallocated.
            let deleted_node = list.remove_from_internal(None, &5);
            assert!(deleted_node.is_some());
            assert!(list.find_from_internal(None, &5, true).is_none());
        }
    }

    #[test]
    fn test_basic_insert_delete() {
        // Basic test: insert values and delete some
        let list: SkipList<i32, DeferredGuard> = SkipList::new();

        // Insert some nodes
        for i in 0..20 {
            list.insert(i);
        }

        // Verify all values exist
        for i in 0..20 {
            assert!(list.contains(&i), "Value {} should exist", i);
        }

        // Delete some values. Node retirement is INTERNAL (deferred through the
        // collection's guard by the physical-phase winner) — no manual cleanup.
        for i in (0..20).step_by(2) {
            // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
            let deleted = unsafe { list.remove_from_internal(None, &i) };
            assert!(deleted.is_some(), "Should delete {}", i);
        }

        // Verify remaining values
        for i in 0..20 {
            if i % 2 == 0 {
                assert!(!list.contains(&i), "Even {} should be deleted", i);
            } else {
                assert!(list.contains(&i), "Odd {} should still exist", i);
            }
        }

        println!("Basic insert/delete test passed");
    }

    #[test]
    fn test_marked_node_recovery() {
        // Tests that contains/find work correctly after deleting nearby nodes.
        // Internally, search_key_internal and find_position must recover when they
        // encounter marked (deleted) nodes during traversal.
        let list: SkipList<i32, DeferredGuard> = SkipList::new();

        // Insert nodes
        for i in 0..100 {
            list.insert(i);
        }

        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        unsafe {
            // Delete node 50
            let deleted_node = list.remove_from_internal(None, &50);
            assert!(deleted_node.is_some());

            // Verify neighbors are still findable (traversal must skip marked node 50)
            assert!(list.contains(&49));
            assert!(!list.contains(&50));
            assert!(list.contains(&51));
            assert!(list.contains(&60));

            // Find with position hint from a node before the deleted one
            let pos_40 = list.find_from_internal(None, &40, true).unwrap();
            let pos_60 = list.find_from_internal(Some(&pos_40), &60, true);
            assert!(pos_60.is_some());

            // Deleted node retirement is INTERNAL — no manual cleanup.
        }
    }

    #[test]
    fn test_physical_delete_unlinks_zombie_behind_equal_key() {
        // Regression for the deferred-physical-delete protocol: a deleted zombie Z
        // can coexist at ROUTING levels with a re-inserted node N of the SAME key,
        // with Z linked BEHIND N (pred -> N(k) -> Z(k) at level 1). The unlink walk
        // used to conclude "already unlinked" at the first key >= k — satisfied by
        // N while Z was still reachable — so physical_delete retired a reachable
        // node (use-after-free under real reclamation). The walk must advance
        // THROUGH equal keys and stop only at a strictly greater key.
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::MarkedPtr;

        let list: SkipList<i32, DeferredGuard> = SkipList::new();
        // SAFETY: single-threaded test; DeferredGuard defers all frees to drop.
        unsafe {
            // Z: key 10, height 2, fully linked + published.
            let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let z = list
                .insert_internal_with_height(10, 2, None, &mut preds)
                .0
                .expect("insert Z");

            // Simulate a delete whose physical phase is still pending: DELETE-mark
            // Z at level 0 only (the logical delete), touch nothing else — the
            // state a deleter leaves when it defers teardown via the handshake.
            let next0 = SkipNode::get_next(z, 0);
            let m = MarkedPtr::new(next0);
            assert!(!m.is_any_marked());
            SkipNode::cas_next(z, 0, next0, m.with_mark(true).as_raw()).expect("mark Z@0");

            // Re-insert key 10, same height: the traversal snips Z at level 0 and
            // links N at level 1 in FRONT of Z (Z is unmarked there) — the
            // equal-key coexistence window.
            let mut preds2: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let n = list
                .insert_internal_with_height(10, 2, None, &mut preds2)
                .0
                .expect("re-insert N over the marked zombie");
            assert!(!std::ptr::eq(n, z));
            // Confirm the window: Z still linked at level 1 behind N.
            assert!(
                std::ptr::eq(MarkedPtr::unmask(SkipNode::get_next(n, 1)), z),
                "precondition: zombie linked behind equal-key node at level 1"
            );

            // Run Z's deferred physical phase, as the handshake winner would.
            let mut p: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let mut s: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            list.find_position(&10, MAX_LEVEL, None, &mut p, &mut s);
            list.physical_delete(z, Some(&p));

            // Z must be physically unreachable at EVERY level before retirement is
            // sound; N must remain the (only) member.
            for level in 0..2 {
                let mut curr = MarkedPtr::unmask(SkipNode::get_next(list.head(), level));
                while !curr.is_null() {
                    assert!(
                        !std::ptr::eq(curr, z),
                        "zombie still reachable at level {level} after physical_delete"
                    );
                    curr = MarkedPtr::unmask(SkipNode::get_next(curr, level));
                }
            }
            assert!(
                list.contains(&10),
                "re-inserted key must survive the teardown"
            );
        }
    }

    #[test]
    fn test_unlink_advance_snips_marked_equal_key_candidate() {
        // Regression for a SOLO infinite loop (caught by gdb in update's
        // physical_delete): `unlink_at_level`'s advance stepped onto a candidate
        // whose own slot was marked. The loop-top marked-slot check then bounced
        // to `recover_pred` (stale preds -> HEAD) and re-advanced onto the same
        // candidate — a closed cycle that no other thread was left to break.
        // The advance must HELP-SNIP a marked candidate instead of stepping onto
        // it (same rule as `insert_at_level`'s advance).
        //
        // State under test (level 0): HEAD -> Z(10, marked, STILL LINKED) -> X(10,
        // marked) — Z is an equal-key zombie in the walk's path to X. Run
        // `unlink_at_level(0, node=X)` on a watchdog thread: it must terminate
        // (pre-fix it spins forever) and X must be unlinked.
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::MarkedPtr;
        use crate::data_structures::internal::sorted_collection::CollectionNode;
        use crate::guard::Guard;
        use std::sync::Arc;

        struct SendNodePtr(*mut SkipNode<i32>);
        // SAFETY: test transfers exclusive single-threaded ownership of the
        // Arc-pinned fixture pointers to one worker thread.
        unsafe impl Send for SendNodePtr {}

        let list = Arc::new(SkipList::<i32, DeferredGuard>::new());
        // SAFETY: single-threaded construction; DeferredGuard defers frees; the
        // Arc keeps the list alive if a regression stalls the watchdog worker,
        // while joining on the passing path frees every allocation cleanly.
        let (x, z) = unsafe {
            // X: key 10, height 1, inserted normally. HEAD -> X.
            let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let x = list
                .insert_internal_with_height(10, 1, None, &mut preds)
                .0
                .expect("insert X");

            // Z: same key, hand-spliced IN FRONT of X (HEAD -> Z -> X), then
            // UPDATE-marked pointing at X — the shape an update's spliced-out old
            // node has (old.next = replacement|UPDATE) while still linked.
            let z = SkipNode::alloc_with_key(10, 1);
            SkipNode::set_next_relaxed(z, 0, x); // unpublished: plain store
            SkipNode::cas_next(list.head(), 0, x, z).expect("splice Z before X");
            let zn = SkipNode::get_next(z, 0);
            SkipNode::cas_next(z, 0, zn, MarkedPtr::new(zn).with_update_mark(true).as_raw())
                .expect("mark Z@0");

            // Logically mark X@0 (the unlink contract: node is already marked).
            let xn = SkipNode::get_next(x, 0);
            SkipNode::cas_next(x, 0, xn, MarkedPtr::new(xn).with_mark(true).as_raw())
                .expect("mark X@0");

            (x, z)
        };

        // Watchdog: the call must terminate. On regression the worker spins
        // forever — we fail via the timeout instead of hanging the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_list = Arc::clone(&list);
        let worker_x = SendNodePtr(x);
        let worker = std::thread::spawn(move || {
            let worker_x = worker_x;
            let head = worker_list.head();
            // SAFETY: pointers belong to `worker_list` (kept alive by the Arc);
            // X is level-0 marked per `unlink_at_level`'s contract.
            let reason = unsafe {
                let mut pred = head;
                let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
                preds[1] = head; // recover_pred fallback target — closes the pre-fix cycle
                let successor = MarkedPtr::unmask(SkipNode::get_next(worker_x.0, 0));
                worker_list.unlink_at_level(0, &mut pred, worker_x.0, successor, Some(&10), &preds)
            };
            let _ = tx.send(reason);
        });
        let reason = match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(reason) => reason,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // Suppress SkipList::drop before rethrowing the worker's panic so a
                // failure on intentionally marked reachable nodes cannot double-panic.
                std::mem::forget(list);
                match worker.join() {
                    Err(payload) => std::panic::resume_unwind(payload),
                    Ok(()) => panic!("watchdog worker exited without sending unlink reason"),
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Suppress SkipList::drop so timeout unwind cannot double-panic on the
                // still-marked fixture if the worker exits concurrently.
                std::mem::forget(list);
                panic!(
                    "unlink_at_level did not terminate within 10s: \
                     solo advance/recover cycle on a marked equal-key candidate"
                );
            }
        };
        if let Err(payload) = worker.join() {
            // Suppress SkipList::drop so a worker panic on a still-marked fixture
            // cannot trigger a second panic during unwind and abort the test binary.
            std::mem::forget(list);
            std::panic::resume_unwind(payload);
        }

        // The fixture only ever contained Z and X at level 0. Both must be physically
        // unlinked (Z help-snipped en route), so HEAD's unmasked level-0 link must be
        // null. Checking HEAD directly also avoids an unbounded walk if a regression
        // left a cycle through X or Z.
        //
        // SAFETY: the worker thread has joined, `list` is kept alive by this Arc, and
        // `DeferredGuard` has not freed any nodes.
        let head_next = unsafe { MarkedPtr::unmask(SkipNode::get_next(list.head(), 0)) };
        if !head_next.is_null() {
            // Suppress SkipList::drop so a regression failure does not double-panic
            // on intentionally marked reachable nodes and abort the test process.
            std::mem::forget(list);
            panic!(
                "expected empty level-0 list after unlink_at_level \
                 (head_next={head_next:p}, x={x:p}, z={z:p}, unlink reason {reason})"
            );
        }
        // SAFETY: neither X nor Z is linked at level 0 anymore, so register both with
        // DeferredGuard so dropping `list` frees them cleanly (Miri leak-free).
        unsafe {
            list.guard.defer_destroy(x, SkipNode::<i32>::dealloc_ptr);
            list.guard.defer_destroy(z, SkipNode::<i32>::dealloc_ptr);
        }
    }

    #[test]
    fn test_unlink_ignores_dead_pred_frozen_slot() {
        // Regression for the release-mode SIGSEGV (retire-while-reachable, unlink
        // reason 4): `unlink_at_level` drew "already unlinked" conclusions from a
        // DEAD predecessor's FROZEN slot. A pred that was torn down at this level
        // keeps a marked snapshot of its old successor — which can sort STRICTLY
        // GREATER than the victim while the victim is still linked elsewhere.
        // The walk must recover off marked slots BEFORE any conclusion.
        //
        // Construction: P_dead(10) marked at level 1 with frozen slot -> 30;
        // victim V(20) linked at level 1 between HEAD and 30; physical_delete(V)
        // is handed preds[1] = P_dead. Old code: reads frozen 30 (> 20), returns
        // "already unlinked", retires V still linked at level 1. New code:
        // recovers and properly unlinks V.
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::MarkedPtr;

        let list: SkipList<i32, DeferredGuard> = SkipList::new();
        // SAFETY: single-threaded test; DeferredGuard defers all frees to drop.
        unsafe {
            let mut p: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let p_dead = list
                .insert_internal_with_height(10, 2, None, &mut p)
                .0
                .expect("insert 10");
            let n30 = list
                .insert_internal_with_height(30, 2, None, &mut p)
                .0
                .expect("insert 30");
            assert!(std::ptr::eq(
                MarkedPtr::unmask(SkipNode::get_next(p_dead, 1)),
                n30
            ));

            // Freeze P_dead at level 1 pointing at 30 (simulates a teardown that
            // marked level 1 but whose unlink hasn't been helped yet).
            let frozen = SkipNode::get_next(p_dead, 1);
            SkipNode::cas_next(
                p_dead,
                1,
                frozen,
                MarkedPtr::new(frozen).with_mark(true).as_raw(),
            )
            .expect("freeze P_dead@1");

            // Insert the victim: its level-1 traversal snips P_dead@1 and links
            // V between HEAD and 30.
            let victim = list
                .insert_internal_with_height(20, 2, None, &mut p)
                .0
                .expect("insert victim");
            assert!(std::ptr::eq(
                MarkedPtr::unmask(SkipNode::get_next(victim, 1)),
                n30
            ));

            // Delete the victim through the shared machinery, but with FORGED
            // stale preds: preds[1] = P_dead (its frozen slot points at 30 > 20).
            let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            preds[0] = list.head();
            preds[1] = p_dead;
            assert!(
                list.mark_and_unlink(victim, Some(&preds), None),
                "delete must win the mark"
            );

            // The victim must be GONE from level 1 (the old code left it linked —
            // the debug canary aborts there; this assert catches it in any build).
            let mut curr = MarkedPtr::unmask(SkipNode::get_next(list.head(), 1));
            while !curr.is_null() {
                assert!(
                    !std::ptr::eq(curr, victim),
                    "victim still linked at level 1 after physical delete"
                );
                curr = MarkedPtr::unmask(SkipNode::get_next(curr, 1));
            }
            assert!(!list.contains(&20));
            assert!(list.contains(&10) && list.contains(&30));
        }
    }

    // ========================================================================
    // INSERT/DELETE Cooperation Tests
    // ========================================================================
    // These tests verify that INSERT correctly stops adding higher levels
    // when it detects the node is being deleted, and that DELETE handles
    // partially-linked nodes correctly.

    #[test]
    fn test_insert_delete_cooperation_basic() {
        // Test that concurrent insert and delete on the same key works correctly
        use std::sync::Arc;
        use std::thread;

        let list: Arc<SkipList<i32, DeferredGuard>> = Arc::new(SkipList::new());

        // Pre-populate with some values
        for i in 0..100 {
            list.insert(i);
        }

        let list1 = Arc::clone(&list);
        let list2 = Arc::clone(&list);

        // Thread 1: Insert new values
        let inserter = thread::spawn(move || {
            for i in 100..200 {
                list1.insert(i);
            }
        });

        // Thread 2: Delete some of the values being inserted.
        // Must go through `delete()`, which retires the node via the collection's
        // DeferredGuard (freed only at collection drop): deallocating immediately
        // here would free a node the inserter thread may still be traversing — a
        // real use-after-free (DeferredGuard's pin is a no-op and protects nothing).
        let deleter = thread::spawn(move || {
            for i in 100..200 {
                // Try to delete - might succeed if insert happened first
                list2.delete(&i);
            }
        });

        inserter.join().unwrap();
        deleter.join().unwrap();

        // Verify list is consistent - all remaining values should be findable
        let mut count = 0;
        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        unsafe {
            let mut node = list.first_node_internal();
            while let Some(n) = node {
                count += 1;
                node = list.next_node_internal(n);
            }
        }

        // At least the original 100 values should exist
        assert!(
            count >= 100,
            "Should have at least 100 values, found {}",
            count
        );

        println!(
            "Insert/delete cooperation basic test passed: {} nodes",
            count
        );
    }

    #[test]
    fn test_insert_delete_cooperation_high_contention() {
        use crate::common_tests::sorted_collection_core_tests::shared_key_rounds;
        shared_key_rounds::<SkipList<i32, DeferredGuard>>(8, 0, 50, 32, std::time::Duration::ZERO);
    }

    #[test]
    fn test_map_remove_returns_latest_update() {
        // Lost-update regression: remove and update serialize on the value pointer, so
        // remove must return the THEN-CURRENT value, including a just-installed
        // update, and an update racing a remove must fail (never silently vanish).
        use crate::data_structures::MapEntry;
        use crate::data_structures::hash::MapCollection;
        let map: SkipList<MapEntry<i32, u64>, DeferredGuard> = SkipList::new();

        assert!(MapCollection::insert(&map, 1, 10));
        assert!(MapCollection::update(&map, 1, 11));
        assert_eq!(MapCollection::remove(&map, &1), Some(11));
        assert_eq!(MapCollection::remove(&map, &1), None); // claim already gone
        assert!(!MapCollection::contains(&map, &1));
        // Key fully removed physically too: a fresh insert must succeed.
        assert!(MapCollection::insert(&map, 1, 12));
        assert_eq!(MapCollection::get(&map, &1), Some(12));
    }

    #[test]
    fn test_map_tombstone_window_reads_absent() {
        // Deterministically construct the claim→mark window of a map remove (entry
        // claimed, node still linked and unmarked) and verify EVERY map path treats
        // the entry as logically absent — this is the state a concurrent remover
        // exposes between its linearization point and its physical cleanup.
        use crate::data_structures::MapEntry;
        use crate::data_structures::hash::map_collection::MapCollection;
        use crate::guard::Guard;
        let map: SkipList<MapEntry<i32, u64>, DeferredGuard> = SkipList::new();
        assert!(MapCollection::insert(&map, 2, 20));

        // DeferredGuard's token is (), but route the pin through the stored
        // guard instance to mirror the collection protocol.
        SortedCollectionInternal::guard(&map).pin();
        let node = map.find_node_internal(&2).expect("key present");
        // SAFETY: single-threaded test, DeferredGuard defers frees to drop.
        let entry = unsafe { crate::data_structures::CollectionNode::key(&*node) };
        let claimed = entry.claim_value().expect("first claim wins");

        // Claimed-but-unmarked: absent on all map read/write paths.
        assert!(!MapCollection::contains(&map, &2));
        assert_eq!(MapCollection::get(&map, &2), None);
        assert!(map.get_ref(&2).is_none());
        assert!(
            !MapCollection::update(&map, 2, 99),
            "update must fail on a tombstone (linearizes after the remove)"
        );
        assert_eq!(
            MapCollection::remove(&map, &2),
            None,
            "second remove must lose the claim"
        );

        // Even before the claimer adjusts size or marks the node, the only
        // entry is gone. Helping must leave the value and size to the claimer.
        assert!(MapCollection::is_empty(&map));
        assert_eq!(MapCollection::len(&map), 1);
        map.size.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);

        // Late cleanup by the original remover must be harmless.
        // SAFETY: we claimed the value above (unique winner); node observed live
        // under the pin.
        unsafe {
            MapEntry::<i32, u64>::drop_value(claimed);
            map.finish_remove_claimed(node, &2);
        }
        assert!(MapCollection::insert(&map, 2, 22));
        assert_eq!(MapCollection::get(&map, &2), Some(22));
        assert_eq!(MapCollection::len(&map), 1);
    }

    #[test]
    fn test_map_is_empty_during_delayed_insert_accounting() {
        use super::MAX_LEVEL;
        use crate::data_structures::{MapCollection, MapEntry, Pair};
        use std::sync::atomic::Ordering;

        fn check<T: Ord>(payload: T)
        where
            SkipList<T, DeferredGuard>: MapCollection<i32, u64>,
        {
            let map = SkipList::<T, DeferredGuard>::new();
            assert!(MapCollection::is_empty(&map));
            assert!(MapCollection::insert(&map, 100, 123));

            // Stop the second insert just before its map-layer fetch_add.
            let mut preds = [std::ptr::null_mut(); MAX_LEVEL];
            assert!(map.insert_internal(payload, None, &mut preds).0.is_ok());
            assert_eq!(MapCollection::remove(&map, &10), Some(456));
            assert_eq!(MapCollection::len(&map), 0);
            assert!(!MapCollection::is_empty(&map));
            assert_eq!(MapCollection::get(&map, &100), Some(123));

            map.size.fetch_add(1, Ordering::Relaxed);
            assert_eq!(MapCollection::len(&map), 1);
            assert_eq!(MapCollection::remove(&map, &100), Some(123));
            assert!(MapCollection::is_empty(&map));
        }
        check(MapEntry::new(10_i32, 456_u64));
        check(Pair::new(10_i32, 456_u64));
    }

    #[test]
    fn test_map_is_empty_reloads_head_after_front_insertion() {
        use crate::data_structures::{MapCollection, MapEntry};
        let map = SkipList::<MapEntry<i32, u64>, DeferredGuard>::new();
        assert!(MapCollection::insert(&map, 20, 200));

        // Interleave after observing the old first node's unmarked null
        // successor, before reading its value. The map is never empty.
        let empty = map.map_is_empty(|entry| {
            if *entry.key() == 20 {
                assert!(MapCollection::insert(&map, 10, 100));
                assert_eq!(MapCollection::remove(&map, &20), Some(200));
            }
            entry.value_ptr().is_some()
        });
        assert!(!empty);
        assert_eq!(MapCollection::get(&map, &10), Some(100));
    }

    mod tower_linking {
        use super::super::{DEL_PENDING, MAX_LEVEL, SkipNode};
        use super::{DeferredGuard, SkipList, SortedCollection};
        use crate::data_structures::{CollectionNode, MapCollection, MapEntry, MarkedPtr, Pair};
        use crate::guard::Guard;
        use std::borrow::Borrow;
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::rc::Rc;
        use std::sync::atomic::Ordering;

        type List<T> = SkipList<T, DeferredGuard>;
        type Entry = MapEntry<Key, u64>;
        type Observer = Box<dyn Fn(&Key)>;
        struct Key(i32, Option<Observer>);

        impl Clone for Key {
            fn clone(&self) -> Self {
                // Only the original node observes its own publication.
                Self(self.0, None)
            }
        }

        impl PartialEq for Key {
            fn eq(&self, other: &Self) -> bool {
                self.0 == other.0
            }
        }
        impl Eq for Key {}
        impl PartialOrd for Key {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Key {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                if let Some(observe) = &other.1 {
                    observe(other);
                }
                self.0.cmp(&other.0)
            }
        }

        // 30 is a live successor of height at least three. The first comparison against
        // 20 after it becomes the level-one head happens in insert_at_level(2),
        // between the base mark check and the publishing CAS. If that changes,
        // the tests fail on the missing retirement or missing panic.
        fn observed_key<T: Borrow<Key> + 'static>(
            map: &Rc<List<T>>,
            on_link: impl Fn(&List<T>, *mut SkipNode<T>) + 'static,
        ) -> Key {
            let weak = Rc::downgrade(map);
            // One-shot interruption. A subsequent remove may compare the
            // same key when it encounters the unlinked third level.
            let fired = std::cell::Cell::new(false);
            Key(
                20,
                Some(Box::new(move |key| {
                    if fired.get() {
                        return;
                    }
                    let map = weak.upgrade().unwrap();
                    // SAFETY: only nodes of height at least three follow HEAD. DeferredGuard
                    // retains every allocation until this single-threaded map drops.
                    unsafe {
                        let node = SkipNode::get_next(map.head(), 1);
                        assert!(!node.is_null());
                        if !std::ptr::eq(CollectionNode::key(&*node).borrow(), key) {
                            return;
                        }
                        assert_eq!(SkipNode::get_next(map.head(), 0), node);
                        assert_ne!(SkipNode::get_next(map.head(), 2), node);
                        assert_eq!((*node).linked_height.load(Ordering::Acquire), 0);
                        fired.set(true);
                        on_link(&map, node);
                    }
                })),
            )
        }

        fn insert<T: Ord>(map: &List<T>, entry: T) -> *mut SkipNode<T> {
            map.insert_counted(entry, 3).ok().expect("new key")
        }

        fn claim_during_link(map: &List<Entry>, node: *mut SkipNode<Entry>) {
            // SAFETY: the observer passes the live first node. DeferredGuard
            // keeps it and the claimed value allocated through these checks.
            unsafe {
                let entry = CollectionNode::key(&*node);
                let value = entry.claim_value().expect("first claim");
                assert!(!MapCollection::is_empty(map));
                assert!(MarkedPtr::new(SkipNode::get_next(node, 0)).is_delete_marked());
                assert_ne!(SkipNode::get_next(map.head(), 0), node);
                assert_eq!(SkipNode::get_next(map.head(), 1), node);
                assert_eq!((*node).linked_height.load(Ordering::Acquire), DEL_PENDING);
                assert_eq!(map.guard.deferred_count(node), 0);
                assert_eq!(MapCollection::len(map), 1);

                // Resume the claimer with a lookup key without an observer.
                map.size.fetch_sub(1, Ordering::Relaxed);
                map.guard.defer_destroy(value, Entry::drop_value);
                map.finish_remove_claimed(node, &Key(20, None));
                assert_eq!(map.size.load(Ordering::Relaxed), 0);
                assert_eq!(map.guard.deferred_count(value), 1);
                assert_eq!(map.guard.deferred_count(node), 0);
            }
        }

        fn assert_survivor_links<T>(map: &List<T>, survivor: *mut SkipNode<T>) {
            // Inspect raw links before any lookup can help unlink a missed level.
            // SAFETY: the survivor is live throughout the test.
            unsafe {
                for level in 0..(*survivor).height() {
                    assert_eq!(SkipNode::get_next(map.head(), level), survivor);
                    assert!(SkipNode::get_next(survivor, level).is_null());
                }
            }
        }

        fn assert_only_survivor<T>(map: &List<T>, survivor: *mut SkipNode<T>) {
            assert_survivor_links(map, survivor);
            assert_eq!(map.size.load(Ordering::Relaxed), 1);
        }

        #[test]
        fn map_is_empty_hands_cleanup_to_unfinished_inserter() {
            let map = Rc::new(List::new());
            let survivor = insert(&map, Entry::new(Key(30, None), 1));
            let key = observed_key(&map, claim_during_link);
            let removed = insert(&map, Entry::new(key, 1));
            assert_only_survivor(&map, survivor);
            assert_eq!(map.guard.deferred_count(removed), 1);
            assert_eq!(MapCollection::get(&*map, &Key(30, None)), Some(1));
        }

        #[derive(Clone, Copy)]
        enum First {
            Publisher,
            Remover,
            Race,
        }

        // Stop exactly after the level-zero CAS. Exercise the production
        // completion and mark paths, including both orders of their RMWs.
        fn check_handoff(first: First) {
            use super::super::PendingTower;
            use std::sync::mpsc::channel;
            use std::time::Duration;

            const LIMIT: Duration = Duration::from_secs(10);
            let map = List::new();
            let survivor = insert(&map, Pair::new(30, 1u64));
            map.guard.pin();
            let mut preds = [map.head(); MAX_LEVEL];
            // SAFETY: the only live node is the height-three successor.
            // Initialize every slot before publishing. DeferredGuard keeps
            // all allocations alive until after the workers have joined.
            let (node, pending) = unsafe {
                let node = SkipNode::alloc_with_key(Pair::new(20, 2), 3);
                for level in 0..3 {
                    SkipNode::set_next_relaxed(node, level, survivor);
                }
                SkipNode::cas_next(map.head(), 0, survivor, node).unwrap();
                (node, PendingTower::new(&map, node, Some(&map.size)))
            };
            // SAFETY: DeferredGuard retains the allocation even after retirement.
            let state = || unsafe { (*node).linked_height.load(Ordering::Acquire) };
            assert_eq!(state(), 0);
            std::thread::scope(|scope| {
                let (ready, started) = channel();
                let (go, start) = channel();
                let (done, result) = channel();
                let list = &map;
                scope.spawn(move || {
                    ready.send(()).unwrap();
                    start.recv_timeout(LIMIT).unwrap();
                    done.send(MapCollection::remove(list, &20)).unwrap();
                });
                started.recv_timeout(LIMIT).unwrap();
                // SAFETY: this is the sole publisher and preds starts at HEAD.
                let finish = || unsafe { pending.link(&mut preds) };
                match first {
                    First::Remover => {
                        go.send(()).unwrap();
                        assert_eq!(result.recv_timeout(LIMIT).unwrap(), Some(2));
                        assert_eq!(state(), DEL_PENDING);
                        assert_eq!(map.guard.deferred_count(node), 0);
                        finish();
                        assert_eq!(state(), 3);
                    }
                    First::Publisher => {
                        finish();
                        assert_eq!(state(), 3);
                        assert_eq!(map.guard.deferred_count(node), 0);
                        go.send(()).unwrap();
                        assert_eq!(result.recv_timeout(LIMIT).unwrap(), Some(2));
                        assert_eq!(state(), 3 | DEL_PENDING);
                    }
                    First::Race => {
                        go.send(()).unwrap();
                        finish();
                        assert_eq!(result.recv_timeout(LIMIT).unwrap(), Some(2));
                        // No other writes are possible. Final 3 implies swap
                        // read DEL_PENDING, final 3|DEL_PENDING implies fetch_or
                        // read 3. In either case the first RMW read zero.
                        assert!(state() == 3 || state() == 3 | DEL_PENDING);
                    }
                }
            });
            assert_only_survivor(&map, survivor);
            assert_eq!(map.guard.deferred_count(node), 1);
            assert_eq!(MapCollection::get(&map, &20), None);
            assert_eq!(MapCollection::get(&map, &30), Some(1));
        }

        #[test]
        fn removal_hands_off_to_publisher() {
            check_handoff(First::Remover);
        }

        #[test]
        fn completed_tower_leaves_cleanup_to_remover() {
            check_handoff(First::Publisher);
        }

        #[test]
        fn completion_racing_remove_retires_once() {
            for _ in 0..64 {
                check_handoff(First::Race);
            }
        }

        fn expect_link_panic(f: impl FnOnce()) {
            let panic = catch_unwind(AssertUnwindSafe(f)).expect_err("comparison must unwind");
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"upper link"));
        }

        #[test]
        fn set_insert_link_panic_preserves_presence_and_cleanup() {
            let set = Rc::new(List::new());
            let mut preds = [std::ptr::null_mut(); MAX_LEVEL];
            let survivor = set
                .insert_internal_with_height(Key(30, None), 3, None, &mut preds)
                .0
                .ok()
                .expect("new successor");
            let key = observed_key(&set, |_, _| panic!("upper link"));
            // Exercise the public set path. Two trailing ones request
            // height three, which the existing successor permits.
            let saved = fastrand::get_seed();
            let seed = (0..1024)
                .find(|&s| fastrand::Rng::with_seed(s).u32(..).trailing_ones() == 2)
                .expect("height-three seed");
            fastrand::seed(seed);
            expect_link_panic(|| {
                SortedCollection::insert(&*set, key);
            });
            fastrand::seed(saved);

            // SAFETY: the observer saw the height-three node published
            // at level zero. DeferredGuard retains both allocations.
            let node = unsafe {
                let node = SkipNode::get_next(set.head(), 0);
                assert!(!node.is_null());
                assert_ne!(node, survivor);
                assert_eq!((*node).linked_height.load(Ordering::Acquire), 3);
                node
            };
            assert!(SortedCollection::contains(&*set, &Key(20, None)));
            assert_eq!(set.guard.deferred_count(node), 0);
            assert_eq!(set.size.load(Ordering::Relaxed), 0);
            let removed = SortedCollection::remove(&*set, &Key(20, None));
            assert_eq!(removed.map(|key| key.0), Some(20));
            assert_survivor_links(&set, survivor);
            assert_eq!(set.guard.deferred_count(node), 1);
            assert_eq!(set.size.load(Ordering::Relaxed), 0);
            drop(set);
        }

        #[test]
        fn remove_and_drop_after_link_panic() {
            let map = Rc::new(List::new());
            let survivor = insert(&map, Entry::new(Key(30, None), 1));
            let key = observed_key(&map, |_, _| panic!("upper link"));
            expect_link_panic(|| {
                insert(&map, Entry::new(key, 2));
            });
            // SAFETY: the interrupted insertion published its node at level zero.
            let node = unsafe { SkipNode::get_next(map.head(), 0) };
            let before = MapCollection::len(&*map);
            let value = MapCollection::remove(&*map, &Key(20, None));
            let retired = map.guard.deferred_count(node);
            // No helping traversal between remove and drop.
            // SAFETY: only the retained nodes 20 and 30 can follow HEAD.
            let clean = unsafe { (0..3).all(|i| SkipNode::get_next(map.head(), i) == survivor) };
            let after = MapCollection::len(&*map);
            drop(map);
            assert_eq!(value, Some(2));
            assert_eq!((before, after, retired), (2, 1, 1));
            assert!(clean);
        }

        type InlineEntry = Pair<Key, u64>;

        // Stop the owner after the mark/splice. A reader bypasses the node
        // before the owner's first predecessor load, with no failed CAS.
        fn helped_unlink(replace: bool) {
            use std::cell::Cell;
            let map: List<InlineEntry> = List::new();
            let comparisons = Rc::new(Cell::new(0));
            let calls = Rc::clone(&comparisons);
            let key = Key(20, Some(Box::new(move |_| calls.set(calls.get() + 1))));
            let old = map.insert_counted(Pair::new(key, 1), 1).ok().unwrap();
            let tail = map
                .insert_counted(Pair::new(Key(30, None), 3), 1)
                .ok()
                .unwrap();
            // SAFETY: exclusive DeferredGuard fixture. Both nodes are live.
            // The helper only bypasses old, leaving retirement to its owner.
            unsafe {
                let successor = if replace {
                    let new = SkipNode::alloc_with_key(Pair::new(Key(20, None), 2), 1);
                    List::splice_replacement(old, new, 1).unwrap();
                    (*new).linked_height.store(1, Ordering::Release);
                    new
                } else {
                    let marked = MarkedPtr::new(tail).with_mark(true).as_raw();
                    SkipNode::cas_next(old, 0, tail, marked).unwrap();
                    map.size.fetch_sub(1, Ordering::Relaxed);
                    tail
                };
                assert!(!MapCollection::is_empty(&map));
                assert_eq!(SkipNode::get_next(map.head(), 0), successor);
                assert_eq!(
                    (*old).linked_height.fetch_or(DEL_PENDING, Ordering::AcqRel),
                    1
                );
                let mut preds = [std::ptr::null_mut(); MAX_LEVEL];
                preds[0] = map.head();
                comparisons.set(0);
                map.physical_delete(old, Some(&preds));
                assert_eq!(comparisons.get(), 0);
                assert_eq!(map.guard.deferred_count(old), 1);
                assert_eq!(SkipNode::get_next(map.head(), 0), successor);
            }
            assert_eq!(
                MapCollection::get(&map, &Key(20, None)),
                replace.then_some(2)
            );
            assert_eq!(MapCollection::get(&map, &Key(30, None)), Some(3));
        }

        #[test]
        fn helped_delete_skips_successor_comparison() {
            helped_unlink(false);
        }

        #[test]
        fn helped_update_skips_equal_key_replacement_comparison() {
            helped_unlink(true);
        }

        fn interrupted_pair_insert() -> (Rc<List<InlineEntry>>, *mut SkipNode<InlineEntry>) {
            let map = Rc::new(List::new());
            let survivor = insert(&map, Pair::new(Key(30, None), 1u64));
            insert(&map, Pair::new(Key(25, None), 4));
            let weak = Rc::downgrade(&map);
            // Interrupt the third level, then interrupt the greater-key
            // shortcut on that missing level during remove or update.
            let key = Key(
                20,
                Some(Box::new(move |key| {
                    let map = weak.upgrade().unwrap();
                    // SAFETY: the live height-three successor keeps level one
                    // nonempty. DeferredGuard retains both candidate nodes.
                    unsafe {
                        let node = SkipNode::get_next(map.head(), 1);
                        if std::ptr::eq(&CollectionNode::key(&*node).key, key) {
                            if (*node).linked_height.load(Ordering::Acquire) == 0 {
                                panic!("upper link");
                            }
                            panic!("unlink");
                        }
                    }
                })),
            );
            expect_link_panic(|| {
                insert(&map, Pair::new(key, 2));
            });
            // The unpublished slot still names 25. Removing it makes the
            // clean head point at 30, forcing the keyed fallback.
            assert_eq!(MapCollection::remove(&*map, &Key(25, None)), Some(4));
            (map, survivor)
        }

        #[test]
        fn comparison_panics_again_during_unlink() {
            let (map, survivor) = interrupted_pair_insert();
            // SAFETY: the insertion published its node before unwinding.
            let node = unsafe { SkipNode::get_next(map.head(), 0) };
            let result = catch_unwind(AssertUnwindSafe(|| {
                MapCollection::remove(&*map, &Key(20, None))
            }));
            let after = MapCollection::len(&*map);
            let retired = map.guard.deferred_count(node);
            // SAFETY: DeferredGuard retains every allocation through drop.
            let clean = unsafe { (0..3).all(|i| SkipNode::get_next(map.head(), i) == survivor) };
            drop(map);
            let panic = result.expect_err("unlink must unwind");
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"unlink"));
            assert_eq!(after, 1);
            assert_eq!(retired, 1);
            assert!(clean);
        }

        #[test]
        fn old_unlink_panic_after_splice_finishes_replacement() {
            let (map, survivor) = interrupted_pair_insert();
            // SAFETY: the interrupted insertion published 20 before 30.
            let old = unsafe { SkipNode::get_next(map.head(), 0) };
            let result = catch_unwind(AssertUnwindSafe(|| {
                MapCollection::update(&*map, Key(20, None), 3)
            }));
            let panic = result.expect_err("old node cleanup must unwind");
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"unlink"));

            // The splice committed, but the replacement never started its
            // linking loop. Check raw links before any lookup can help.
            // SAFETY: DeferredGuard retains all three height-three allocations.
            let new = unsafe {
                let new = SkipNode::get_next(map.head(), 0);
                assert!(!new.is_null());
                assert_ne!(new, old);
                assert_ne!(new, survivor);
                assert_eq!(SkipNode::get_next(new, 0), survivor);
                for level in 1..3 {
                    assert_eq!(SkipNode::get_next(map.head(), level), survivor);
                }
                assert_eq!((*new).linked_height.load(Ordering::Acquire), 3);
                new
            };
            assert_eq!(map.guard.deferred_count(old), 1);
            assert_eq!(map.guard.deferred_count(new), 0);
            assert_eq!(MapCollection::len(&*map), 2);
            assert_eq!(MapCollection::remove(&*map, &Key(20, None)), Some(3));
            assert_eq!(map.guard.deferred_count(new), 1);
            assert_eq!(map.guard.deferred_count(old), 1);
            assert_only_survivor(&map, survivor);
            drop(map);
        }

        #[test]
        fn inherited_unlink_panic_retires_once_after_normal_link_exit() {
            use std::cell::Cell;
            let map = Rc::new(List::new());
            let survivor = insert(&map, Pair::new(Key(30, None), 1u64));
            let removed = Rc::new(Cell::new(std::ptr::null_mut::<SkipNode<InlineEntry>>()));
            let record = Rc::clone(&removed);
            let mut key = observed_key(&map, move |map, node| {
                assert_eq!(MapCollection::remove(map, &Key(20, None)), Some(2));
                // Change HEAD.next[3] from null to 40 without disturbing the
                // pending level-two CAS from HEAD to 30. The absent fourth
                // level must still take the keyed fallback after that CAS.
                map.insert_counted(Pair::new(Key(40, None), 4), 4)
                    .ok()
                    .expect("new top-level successor");
                // SAFETY: insertion still owns the unfinished tower.
                assert_eq!(
                    unsafe { (*node).linked_height.load(Ordering::Acquire) },
                    DEL_PENDING
                );
                record.set(node);
            });
            let observe = key.1.take().unwrap();
            let pending = Rc::clone(&removed);
            key.1 = Some(Box::new(move |key| {
                let node = pending.get();
                if node.is_null() {
                    return observe(key);
                }
                // SAFETY: DeferredGuard retains the recorded node. Check that
                // the swap ran and the unlink reached the missing top level.
                unsafe {
                    assert_eq!((*node).linked_height.load(Ordering::Acquire), 4);
                    assert!(MarkedPtr::new(SkipNode::get_next(node, 3)).is_delete_marked());
                }
                panic!("inherited unlink");
            }));

            let result = catch_unwind(AssertUnwindSafe(|| {
                let _ = map.insert_counted(Pair::new(key, 2), 4);
            }));
            let panic = result.expect_err("keyed cleanup must unwind");
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"inherited unlink"));
            // Check the raw path before another traversal could help unlink.
            // SAFETY: the fixture owns the map and both survivors are live.
            unsafe {
                let last = SkipNode::get_next(map.head(), 3);
                assert!(!last.is_null());
                assert_eq!(CollectionNode::key(&*last).key.0, 40);
                for level in 0..3 {
                    assert_eq!(SkipNode::get_next(map.head(), level), survivor);
                    assert_eq!(SkipNode::get_next(survivor, level), last);
                }
            }
            assert_eq!(MapCollection::remove(&*map, &Key(40, None)), Some(4));
            assert_only_survivor(&map, survivor);
            assert_eq!(MapCollection::len(&*map), 1);
            assert_eq!(map.guard.deferred_count(removed.get()), 1);
            drop(map);
        }

        #[test]
        fn link_panic_with_pending_cleanup() {
            use std::cell::Cell;
            let map = Rc::new(List::new());
            let survivor = insert(&map, Entry::new(Key(30, None), 1));
            let removed = Rc::new(Cell::new(std::ptr::null_mut()));
            let record = Rc::clone(&removed);
            let mut key = observed_key(&map, move |map, node| {
                claim_during_link(map, node);
                record.set(node);
                panic!("upper link");
            });
            // A keyed cleanup could call the comparator for the missing
            // level. Record any such call without panicking a second time.
            let compared = Rc::new(Cell::new(false));
            let flag = Rc::clone(&compared);
            let observe = key.1.take().unwrap();
            key.1 = Some(Box::new(move |k| {
                if std::thread::panicking() {
                    flag.set(true);
                }
                observe(k);
            }));
            expect_link_panic(|| {
                insert(&map, Entry::new(key, 2));
            });
            assert!(!compared.get());
            assert_only_survivor(&map, survivor);
            assert_eq!(map.guard.deferred_count(removed.get()), 1);
        }

        #[test]
        fn replacement_link_panic_preserves_size_and_cleanup() {
            let map = Rc::new(List::new());
            let survivor = insert(&map, Pair::new(Key(30, None), 1u64));
            let old = insert(&map, Pair::new(Key(20, None), 2));
            let key = observed_key(&map, |_, _| panic!("upper link"));
            expect_link_panic(|| {
                MapCollection::update(&*map, key, 3);
            });
            assert_eq!(map.guard.deferred_count(old), 1);
            assert_eq!(MapCollection::len(&*map), 2);
            // SAFETY: DeferredGuard retains the replacement until map drop.
            let new = unsafe { SkipNode::get_next(map.head(), 0) };
            let value = MapCollection::remove(&*map, &Key(20, None));
            let retired = map.guard.deferred_count(new);
            // SAFETY: the unremoved successor has height three.
            let clean = unsafe { (0..3).all(|i| SkipNode::get_next(map.head(), i) == survivor) };
            drop(map);
            assert_eq!(value, Some(3));
            assert_eq!(retired, 1);
            assert!(clean);
        }
    }

    #[test]
    fn test_map_is_empty_retires_claimed_front_without_comparing_keys() {
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::{CollectionNode, MapEntry};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Key(i32, Arc<AtomicBool>);
        impl PartialEq for Key {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other).is_eq()
            }
        }
        impl Eq for Key {}
        impl PartialOrd for Key {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Key {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                assert!(
                    !self.1.load(Ordering::Relaxed),
                    "comparison during is_empty"
                );
                self.0.cmp(&other.0)
            }
        }

        let map = SkipList::<MapEntry<Key, i32>, DeferredGuard>::new();
        let armed = Arc::new(AtomicBool::new(false));
        let insert = |k| {
            let mut preds = [std::ptr::null_mut(); MAX_LEVEL];
            let entry = MapEntry::new(Key(k, armed.clone()), k);
            let node = map
                .insert_internal_with_height(entry, 3, None, &mut preds)
                .0
                .ok()
                .expect("fresh key");
            map.size.fetch_add(1, Ordering::Relaxed);
            node
        };
        let old = insert(20);
        // SAFETY: simulate a paused remover under DeferredGuard. The claim
        // gives this single-threaded test sole ownership of the old value.
        unsafe {
            let value = CollectionNode::key(&*old).claim_value().unwrap();
            map.size.fetch_sub(1, Ordering::Relaxed);
            MapEntry::<Key, i32>::drop_value(value);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.map_is_empty(|entry| {
                if entry.key().0 == 20 {
                    // HEAD changed between the reader's loads and its help.
                    insert(10);
                    armed.store(true, Ordering::Relaxed);
                }
                entry.value_ptr().is_some()
            })
        }));
        armed.store(false, Ordering::Relaxed);
        // SAFETY: DeferredGuard retains all nodes until map drop. Let the
        // original remover resume even on regression before reporting failure.
        unsafe {
            map.finish_remove_claimed(old, &Key(20, armed.clone()));
            assert!(!result.expect("is_empty must not call Ord"));
            for level in 0..3 {
                let first = SkipNode::get_next(map.head(), level);
                assert!(!first.is_null());
                assert_eq!(CollectionNode::key(&*first).key().0, 10);
                assert!(SkipNode::get_next(first, level).is_null());
            }
        }
        drop(map);
        // A detached but unretired key would still own an Arc.
        assert_eq!(Arc::strong_count(&armed), 1);
    }

    #[test]
    fn test_map_is_empty_preserves_pending_pair_splice() {
        use super::{DEL_PENDING, SkipNode};
        use crate::data_structures::{MapCollection, Pair};
        use std::sync::atomic::Ordering;

        let map = SkipList::<Pair<i32, u64>, DeferredGuard>::new();
        assert!(MapCollection::insert(&map, 7, 70));
        let old = map.find_node_internal(&7).unwrap();
        // SAFETY: exclusive fixture, DeferredGuard keeps every node allocated.
        // Stop the updater after the splice and before either tower handshake.
        unsafe {
            let height = (*old).height();
            let new = SkipNode::alloc_with_key(Pair::new(7, 71), height);
            let (_, new, _) = SkipList::<_, DeferredGuard>::splice_replacement(old, new, height)
                .expect("uncontended splice");
            let empty = MapCollection::is_empty(&map);
            let front = SkipNode::get_next(map.head(), 0);
            let prev = (*old).linked_height.fetch_or(DEL_PENDING, Ordering::AcqRel);
            assert_eq!(prev, height as u8);
            map.physical_delete(old, None);
            (*new).linked_height.store(height as u8, Ordering::Release);
            assert!(!empty);
            assert_eq!(front, new);
        }
        assert_eq!(MapCollection::remove(&map, &7), Some(71));
        assert!(MapCollection::is_empty(&map));
    }

    #[test]
    fn test_map_insert_helps_finish_tombstone() {
        // An insert that hits a physically-present but CLAIMED (tombstoned)
        // duplicate must HELP finish the remover's physical phase and succeed
        // WITHOUT waiting for the remover — never report "exists" while reads
        // report "absent", and never spin on another thread's progress. The
        // remover deliberately parks inside its claim→cleanup window for the
        // whole insert; the insert must complete anyway (lock-freedom).
        use crate::data_structures::MapEntry;
        use crate::data_structures::hash::map_collection::MapCollection;
        use crate::guard::Guard;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrd};
        use std::thread;

        let map: Arc<SkipList<MapEntry<i32, u64>, DeferredGuard>> = Arc::new(SkipList::new());
        assert!(MapCollection::insert(&*map, 7, 70));

        // Deterministic handshake (no sleep-based racing): the main thread inserts
        // only AFTER the claim happened, so it provably enters the tombstone
        // window; the remover resumes its cleanup only AFTER the insert finished,
        // so the insert provably got no help from the remover.
        let claimed_flag = Arc::new(AtomicBool::new(false));
        let inserted_flag = Arc::new(AtomicBool::new(false));
        let m2 = Arc::clone(&map);
        let flag2 = Arc::clone(&claimed_flag);
        let ins2 = Arc::clone(&inserted_flag);
        let remover = thread::spawn(move || {
            // DeferredGuard's token is (), but route the pin through the
            // stored guard instance to mirror the collection protocol.
            SortedCollectionInternal::guard(&*m2).pin();
            let node = m2.find_node_internal(&7).expect("key present");
            // SAFETY: DeferredGuard defers frees to collection drop.
            let entry = unsafe { crate::data_structures::CollectionNode::key(&*node) };
            let claimed = entry.claim_value().expect("claim wins");
            flag2.store(true, AtomicOrd::Release);
            // Stay parked in the claim→cleanup window until the insert completed
            // on its own. (Test-only handshake spin — not part of the protocol.)
            while !ins2.load(AtomicOrd::Acquire) {
                thread::yield_now();
            }
            // SAFETY: unique claimer; node observed live under the pin. The late
            // cleanup must be harmless: the helper already finished the physical
            // phase (finish_remove_claimed detects the lost mark and backs off).
            unsafe {
                MapEntry::<i32, u64>::drop_value(claimed);
                m2.finish_remove_claimed(node, &7);
            }
        });

        // Wait for the claim, then insert the same key: the physical duplicate is
        // a tombstone, so the insert helps mark + unlink it and succeeds while the
        // remover is still parked mid-removal.
        while !claimed_flag.load(AtomicOrd::Acquire) {
            std::hint::spin_loop();
        }
        assert!(MapCollection::insert(&*map, 7, 71));
        assert_eq!(MapCollection::get(&*map, &7), Some(71));
        inserted_flag.store(true, AtomicOrd::Release);
        remover.join().unwrap();
        // The remover's late cleanup must not have clobbered the new entry.
        assert_eq!(MapCollection::get(&*map, &7), Some(71));
    }

    #[test]
    fn test_update_window_key_never_absent() {
        // Deterministically construct the UPDATE splice window: old node Z is
        // UPDATE-marked with replacement N spliced after it, but Z's physical
        // teardown has NOT run (the updater is "paused" mid-operation). Every
        // path must treat the key as continuously present, carried by N.
        use super::{DEL_PENDING, MAX_LEVEL, SkipNode};
        use crate::data_structures::MarkedPtr;
        use std::sync::atomic::Ordering as AtomOrd;

        let list: SkipList<i32, DeferredGuard> = SkipList::new();
        list.insert(5);
        list.insert(20);
        // SAFETY: single-threaded test; DeferredGuard defers frees to drop.
        unsafe {
            let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let z = list
                .insert_internal_with_height(10, 2, None, &mut preds)
                .0
                .expect("insert Z");

            // Manual splice: N (same key) linked after Z, Z UPDATE-marked.
            let n = SkipNode::alloc_with_key(10, 2);
            let succ = SkipNode::get_next(z, 0);
            SkipNode::set_next_relaxed(n, 0, succ);
            SkipNode::cas_next(
                z,
                0,
                succ,
                MarkedPtr::new(n).with_update_mark(true).as_raw(),
            )
            .expect("splice");
            // Publish N's tower-quiescence (height 2, level 1 left unlinked —
            // legal: towers are routing only).
            (*n).linked_height.store(2, AtomOrd::Release);

            // Window assertions: the key is present, carried by N.
            assert!(list.contains(&10), "key must never be absent mid-update");
            assert!(
                std::ptr::eq(list.find_node_internal(&10).expect("present"), n),
                "reads must resolve to the replacement"
            );
            assert!(
                !list.insert(10),
                "insert must see the replacement as a duplicate"
            );

            // Iteration yields the key exactly once — from Z (as if yielded
            // pre-splice) the same-key replacement is skipped (duplicate-free iteration).
            use crate::data_structures::CollectionNode;
            let first = self::SortedCollectionInternal::first_node_internal(&list).unwrap();
            assert_eq!(*CollectionNode::key(&*first), 5);
            let second = self::SortedCollectionInternal::next_node_internal(&list, first).unwrap();
            assert!(std::ptr::eq(second, n), "iteration lands on the carrier");
            let third = self::SortedCollectionInternal::next_node_internal(&list, second).unwrap();
            assert_eq!(
                *CollectionNode::key(&*third),
                20,
                "no duplicate 10 after the carrier"
            );
            let after_z = self::SortedCollectionInternal::next_node_internal(&list, z).unwrap();
            assert_eq!(
                *CollectionNode::key(&*after_z),
                20,
                "advancing from the replaced node must skip its same-key replacement"
            );

            // Finish the paused updater's teardown of Z, exactly as it would.
            let prev = (*z).linked_height.fetch_or(DEL_PENDING, AtomOrd::AcqRel);
            assert_eq!(prev, 2, "Z was published — teardown belongs to the updater");
            let mut p: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let mut s: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            list.find_position(&10, MAX_LEVEL, None, &mut p, &mut s);
            list.physical_delete(z, Some(&p));

            assert!(list.contains(&10));
            // Lost-to-update shape: delete after the update must succeed (on N).
            assert!(list.delete(&10), "delete must target the live carrier");
            assert!(!list.contains(&10));
        }
    }

    #[test]
    fn test_delete_loses_to_update_retries_onto_replacement() {
        // A delete that loses the level-0 race to an UPDATE must retry
        // onto the replacement and succeed — never report "absent" for a
        // continuously-present key. Single-threaded deterministic shape: the
        // window is open (Z UPD-marked, teardown pending) when delete runs.
        use super::{DEL_PENDING, MAX_LEVEL, SkipNode};
        use crate::data_structures::MarkedPtr;
        use std::sync::atomic::Ordering as AtomOrd;

        let list: SkipList<i32, DeferredGuard> = SkipList::new();
        // SAFETY: single-threaded test; DeferredGuard defers frees to drop.
        unsafe {
            let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let z = list
                .insert_internal_with_height(7, 1, None, &mut preds)
                .0
                .expect("insert Z");
            let n = SkipNode::alloc_with_key(7, 1);
            let succ = SkipNode::get_next(z, 0);
            SkipNode::set_next_relaxed(n, 0, succ);
            SkipNode::cas_next(
                z,
                0,
                succ,
                MarkedPtr::new(n).with_update_mark(true).as_raw(),
            )
            .expect("splice");
            (*n).linked_height.store(1, AtomOrd::Release);

            // The delete arrives mid-window: it must resolve Z -> N and delete N.
            assert!(
                list.delete(&7),
                "delete of a continuously-present key must succeed"
            );
            assert!(!list.contains(&7));

            // Late teardown of Z by the "paused" updater stays harmless.
            let prev = (*z).linked_height.fetch_or(DEL_PENDING, AtomOrd::AcqRel);
            assert_eq!(prev, 1);
            let mut p: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let mut s: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            list.find_position(&7, MAX_LEVEL, None, &mut p, &mut s);
            list.physical_delete(z, Some(&p));
            assert!(!list.contains(&7));
            assert!(list.insert(7), "slot reusable after both teardowns");
        }
    }

    #[test]
    fn test_pair_map_node_replacement_crud() {
        // The node-replacement map backend: update splices a replacement node
        // (key never absent), remove returns the then-current value (update and
        // analog — update and remove serialize on the level-0 next pointer).
        use crate::data_structures::Pair;
        use crate::data_structures::hash::MapCollection;
        let map: SkipList<Pair<i32, u64>, DeferredGuard> = SkipList::new();

        assert!(MapCollection::insert(&map, 1, 10));
        assert!(
            !MapCollection::insert(&map, 1, 999),
            "duplicate insert fails"
        );
        assert_eq!(MapCollection::get(&map, &1), Some(10));
        assert!(MapCollection::update(&map, 1, 11));
        assert_eq!(MapCollection::get(&map, &1), Some(11));
        assert!(MapCollection::update(&map, 1, 12));
        assert_eq!(
            MapCollection::remove(&map, &1),
            Some(12),
            "remove returns latest value"
        );
        assert_eq!(MapCollection::remove(&map, &1), None);
        assert!(
            !MapCollection::update(&map, 1, 13),
            "update of absent key fails"
        );
        assert!(MapCollection::insert(&map, 1, 14), "slot reusable");
        assert_eq!(MapCollection::get(&map, &1), Some(14));
        assert_eq!(MapCollection::len(&map), 1);
    }

    #[test]
    fn test_contains_after_sentinel_insert() {
        // Regression test: insert_sentinel creates a MAX_LEVEL-height node,
        // which raises current_height to MAX_LEVEL (32). search_key_internal must not
        // panic from an out-of-bounds preds[top] write.
        let list: SkipList<i32, DeferredGuard> = SkipList::new();

        // Insert a sentinel — this sets current_height to MAX_LEVEL
        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        let pos = unsafe { list.insert_sentinel(0, None) };
        assert!(pos.is_some(), "Sentinel insert should succeed");

        // Insert a regular node after the sentinel
        list.insert(42);

        // These calls would panic before the fix (preds[32] OOB)
        assert!(list.contains(&42));
        assert!(!list.contains(&99));
    }

    #[test]
    fn test_distant_hint_preserves_logarithmic_traversal() {
        // Regression test: `find_position` must only adopt `hint_pred` when it is
        // strictly ahead of `last_pred` (from higher levels). Previously, any
        // unmarked `hint_pred` with key < target (or HEAD) overwrote `last_pred`,
        // resetting lower levels back to a distant hint and turning O(log n)
        // lookups / sparse batch inserts into an O(n) level-0 scan.
        use crate::data_structures::ordered_iterator::Ordered;
        use std::cell::Cell;
        use std::cmp::Ordering as CmpOrd;

        thread_local! {
            static COMPARISONS: Cell<usize> = const { Cell::new(0) };
        }

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        struct CountedKey(usize);

        impl PartialOrd for CountedKey {
            fn partial_cmp(&self, other: &Self) -> Option<CmpOrd> {
                Some(self.cmp(other))
            }
        }

        impl Ord for CountedKey {
            fn cmp(&self, other: &Self) -> CmpOrd {
                COMPARISONS.with(|c| c.set(c.get() + 1));
                self.0.cmp(&other.0)
            }
        }

        fn reset_comparisons() {
            COMPARISONS.with(|c| c.set(0));
        }

        fn comparisons() -> usize {
            COMPARISONS.with(Cell::get)
        }

        const N: usize = 4096;
        let list: SkipList<CountedKey, DeferredGuard> = SkipList::new();
        for i in 0..N {
            assert!(list.insert(CountedKey(i * 2)));
        }

        let far_key = CountedKey((N - 1) * 2);

        // SAFETY: DeferredGuard defers all frees until drop; single-threaded test.
        unsafe {
            // 1. Distant non-HEAD hint: preds near key 20 at low levels.
            let pos_early = list
                .find_from_internal(None, &CountedKey(20), true)
                .expect("early key must exist");
            reset_comparisons();
            let found = list.find_from_internal(Some(&pos_early), &far_key, true);
            assert!(found.is_some(), "far key must be found with distant hint");
            let comps_early = comparisons();
            assert!(
                comps_early < 500,
                "distant hint regressed find_position to O(n): {comps_early} comparisons for N={N}"
            );

            // 2. All-HEAD hint (first element): HEAD must not overwrite an advanced last_pred.
            let pos_first = list
                .find_from_internal(None, &CountedKey(0), true)
                .expect("first key must exist");
            reset_comparisons();
            let found_from_head_hint = list.find_from_internal(Some(&pos_first), &far_key, true);
            assert!(
                found_from_head_hint.is_some(),
                "far key must be found with HEAD hint"
            );
            let comps_head = comparisons();
            assert!(
                comps_head < 500,
                "HEAD hint regressed find_position to O(n): {comps_head} comparisons for N={N}"
            );

            // 3. Nearby hint: verify the O(1) forward hint path still works.
            let near_hint = list
                .find_from_internal(None, &CountedKey((N - 3) * 2), true)
                .expect("near key must exist");
            reset_comparisons();
            let found_near = list.find_from_internal(Some(&near_hint), &far_key, true);
            assert!(found_near.is_some(), "far key must be found with near hint");
            let comps_near = comparisons();
            assert!(
                comps_near < 150,
                "nearby hint should stay fast: {comps_near} comparisons"
            );
        }

        // 4. Sparse sorted insert_batch with a large gap across the populated list.
        reset_comparisons();
        let inserted = list.insert_batch(Ordered::new(
            [CountedKey(21), CountedKey((N - 1) * 2 - 1)].into_iter(),
        ));
        assert_eq!(inserted, 2);
        let comps_batch = comparisons();
        assert!(
            comps_batch < 1000,
            "sparse insert_batch regressed to O(n): {comps_batch} comparisons for N={N}"
        );
        assert!(list.contains(&CountedKey(21)));
        assert!(list.contains(&CountedKey((N - 1) * 2 - 1)));
    }

    #[test]
    fn test_map_remove_clone_panic_retires_value_and_unlinks_node() {
        // Regression test: if `V::clone()` panics in `SkipList<MapEntry>::remove`,
        // the claimed value must still be retired (not leaked) and the tombstoned
        // node must already be physically unlinked rather than stranded.
        use super::SkipNode;
        use crate::data_structures::hash::MapCollection;
        use crate::data_structures::{MapEntry, MarkedPtr};
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};

        struct PanicOnClone {
            drops: Arc<AtomicUsize>,
        }

        impl Clone for PanicOnClone {
            fn clone(&self) -> Self {
                panic!("intentional clone panic");
            }
        }

        impl Drop for PanicOnClone {
            fn drop(&mut self) {
                self.drops.fetch_add(1, AtomOrd::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let map: SkipList<MapEntry<i32, PanicOnClone>, DeferredGuard> = SkipList::new();
        assert!(MapCollection::insert(
            &map,
            42,
            PanicOnClone {
                drops: Arc::clone(&drops),
            },
        ));

        let result = catch_unwind(AssertUnwindSafe(|| MapCollection::remove(&map, &42)));
        assert!(result.is_err(), "remove must propagate the clone panic");

        // Entry must be logically absent AND physically unlinked at level 0.
        assert_eq!(MapCollection::len(&map), 0);
        assert!(!MapCollection::contains(&map, &42));
        // SAFETY: single-threaded test; head is embedded inline.
        let level0_first = unsafe { MarkedPtr::unmask(SkipNode::get_next(map.head(), 0)) };
        assert!(
            level0_first.is_null(),
            "tombstoned node must be physically unlinked even when V::clone panics"
        );

        // DeferredGuard drops retired values when the collection drops — must run
        // exactly once (proving `claimed` was retired and not leaked).
        assert_eq!(drops.load(AtomOrd::SeqCst), 0);
        drop(map);
        assert_eq!(
            drops.load(AtomOrd::SeqCst),
            1,
            "claimed value must be retired and dropped once, not leaked"
        );
    }

    #[test]
    fn test_map_len_never_wraps_on_remove_before_insert_increment() {
        // Regression test: an insert publishes at level 0 before incrementing
        // `self.size`. On an empty map, a concurrent `remove` can decrement
        // `self.size` first, taking it transiently negative. `MapCollection::len`
        // must clamp negative values to 0 (never wrap to `usize::MAX`), and
        // `is_empty` must stay true; after the late increment runs, the count
        // settles back to exact.
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::hash::MapCollection;
        use crate::data_structures::{MapEntry, Pair};
        use std::sync::atomic::Ordering as AtomOrd;

        // 1. MapEntry backend
        {
            let map: SkipList<MapEntry<i32, u64>, DeferredGuard> = SkipList::new();
            let mut preds: [*mut SkipNode<MapEntry<i32, u64>>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            // Publish at level 0 WITHOUT running `size.fetch_add(1)` yet.
            assert!(
                SkipList::insert_internal(&map, MapEntry::new(1, 100), None, &mut preds)
                    .0
                    .is_ok()
            );
            // Concurrent remove runs `size.fetch_sub(1)` while `size == 0`.
            assert_eq!(MapCollection::remove(&map, &1), Some(100));
            assert_eq!(
                MapCollection::len(&map),
                0,
                "MapEntry len must clamp transient negative count to 0, not wrap to usize::MAX"
            );
            assert!(MapCollection::is_empty(&map));

            // Late inserter finishes its `size.fetch_add(1)`.
            map.size.fetch_add(1, AtomOrd::Relaxed);
            assert_eq!(MapCollection::len(&map), 0);
            assert!(MapCollection::insert(&map, 1, 200));
            assert_eq!(MapCollection::len(&map), 1);
        }

        // 2. Pair backend
        {
            let map: SkipList<Pair<i32, u64>, DeferredGuard> = SkipList::new();
            let mut preds: [*mut SkipNode<Pair<i32, u64>>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            // Publish at level 0 WITHOUT running `size.fetch_add(1)` yet.
            assert!(
                SkipList::insert_internal(&map, Pair::new(1, 100), None, &mut preds)
                    .0
                    .is_ok()
            );
            // Concurrent remove runs `size.fetch_sub(1)` while `size == 0`.
            assert_eq!(MapCollection::remove(&map, &1), Some(100));
            assert_eq!(
                MapCollection::len(&map),
                0,
                "Pair len must clamp transient negative count to 0, not wrap to usize::MAX"
            );
            assert!(MapCollection::is_empty(&map));

            // Late inserter finishes its `size.fetch_add(1)`.
            map.size.fetch_add(1, AtomOrd::Relaxed);
            assert_eq!(MapCollection::len(&map), 0);
            assert!(MapCollection::insert(&map, 1, 200));
            assert_eq!(MapCollection::len(&map), 1);
        }
    }

    #[test]
    fn test_map_len_concurrent_overlap_never_wraps() {
        // Overlapping single-key insert/remove churn while a reader checks `len()`.
        // With at most one distinct key in the map, `len()` must never expose a
        // wrapped huge count and must be exact after writers join.
        use crate::data_structures::hash::MapCollection;
        use crate::data_structures::{MapEntry, Pair};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering as AtomOrd};
        use std::thread;

        fn run_single_key_overlap<M>()
        where
            M: MapCollection<i32, u64> + Default + Send + Sync + 'static,
        {
            let map = Arc::new(M::default());
            let stop = Arc::new(AtomicBool::new(false));
            let wrapped = Arc::new(AtomicBool::new(false));

            let m_ins = Arc::clone(&map);
            let s_ins = Arc::clone(&stop);
            let inserter = thread::spawn(move || {
                for v in 0..5_000u64 {
                    let _ = m_ins.insert(1, v);
                }
                s_ins.store(true, AtomOrd::Release);
            });

            let m_rem = Arc::clone(&map);
            let s_rem = Arc::clone(&stop);
            let remover = thread::spawn(move || {
                while !s_rem.load(AtomOrd::Acquire) {
                    let _ = m_rem.remove(&1);
                }
            });

            let m_len = Arc::clone(&map);
            let s_len = Arc::clone(&stop);
            let w_len = Arc::clone(&wrapped);
            let reader = thread::spawn(move || {
                while !s_len.load(AtomOrd::Acquire) {
                    if m_len.len() > 2 {
                        w_len.store(true, AtomOrd::Relaxed);
                    }
                }
            });

            inserter.join().unwrap();
            remover.join().unwrap();
            reader.join().unwrap();

            assert!(
                !wrapped.load(AtomOrd::Relaxed),
                "concurrent len() observed wrapped negative count"
            );
            let expected = usize::from(map.contains(&1));
            assert_eq!(map.len(), expected);
        }

        run_single_key_overlap::<SkipList<MapEntry<i32, u64>, DeferredGuard>>();
        run_single_key_overlap::<SkipList<Pair<i32, u64>, DeferredGuard>>();
    }

    #[test]
    fn test_recover_pred_and_next_skips_marked_level_slot() {
        // Regression test: `recover_pred_and_next` must not return a predecessor
        // whose `next[level]` slot is marked (even if `next[0]` appeared unmarked
        // moments earlier), nor silently unmask its frozen slot.
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::MarkedPtr;

        let list: SkipList<i32, DeferredGuard> = SkipList::new();
        // SAFETY: single-threaded test; DeferredGuard defers all frees to drop.
        unsafe {
            let mut p: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            let p_live = list
                .insert_internal_with_height(5, 3, None, &mut p)
                .0
                .expect("insert 5");
            let p_race = list
                .insert_internal_with_height(10, 3, None, &mut p)
                .0
                .expect("insert 10");
            let n30 = list
                .insert_internal_with_height(30, 3, None, &mut p)
                .0
                .expect("insert 30");

            // Simulate the race window where `p_race.next[0]` was observed unmarked
            // but `p_race.next[1]` is already marked (frozen -> n30 | DELETE).
            let slot1 = SkipNode::get_next(p_race, 1);
            assert!(std::ptr::eq(slot1, n30));
            SkipNode::cas_next(
                p_race,
                1,
                slot1,
                MarkedPtr::new(slot1).with_mark(true).as_raw(),
            )
            .expect("mark p_race@1");

            // preds[2] = p_race (marked at level 1), preds[3] = p_live (clean at level 1).
            let mut preds: [*mut SkipNode<i32>; MAX_LEVEL] = [std::ptr::null_mut(); MAX_LEVEL];
            preds[2] = p_race;
            preds[3] = p_live;
            let (recovered_pred, recovered_next) = list.recover_pred_and_next(1, &preds);
            assert!(
                std::ptr::eq(recovered_pred, p_live),
                "must skip candidate whose next[level] is marked"
            );
            assert!(
                !MarkedPtr::new(recovered_next).is_any_marked(),
                "recovered next must be unmarked"
            );
            assert!(std::ptr::eq(recovered_next, p_race));

            // If no higher live candidate exists, must fall back to HEAD.
            let mut preds_only_marked: [*mut SkipNode<i32>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            preds_only_marked[2] = p_race;
            let (head_pred, head_next) = list.recover_pred_and_next(1, &preds_only_marked);
            assert!(std::ptr::eq(head_pred, list.head()));
            assert!(std::ptr::eq(head_next, p_live));
        }
    }

    #[test]
    fn test_update_internal_follows_replacement_without_retraversal() {
        // Regression test for w-f5695767536e & w-74a9a953ceac:
        // 1. Direct `splice_replacement` tests (bypassing `find_position`'s snipping):
        //    - UPDATE chain follow reuses the exact same `new_node` allocation
        //      (`std::ptr::eq(published, candidate)`) when height matches.
        //    - Defensive height-mismatch fallback reallocates to match the
        //      replacement's height without prematurely dropping the payload.
        //    - DELETE_MARK aborts, frees `new_node`, and drops the payload once.
        // 2. End-to-end `update_internal` tests with a `PartialEq` hook that fires
        //    AFTER `find_position` returns `initial` (during `(*initial).key() != &new_value`):
        //    - Concurrent UPDATE during the hook: `update_internal` resolves the
        //      replacement chain and succeeds in a SINGLE traversal (no second
        //      `find_position` from HEAD).
        //    - Concurrent DELETE during the hook: `update_internal` returns `None`,
        //      drops the rejected payload once, and leaks zero nodes.
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::{CollectionNode, MarkedPtr, Pair};
        use std::cell::RefCell;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone, Debug)]
        struct DropTracker {
            value: u64,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        // --- Part 1: Direct `splice_replacement` branch coverage ---
        let drops = Arc::new(AtomicUsize::new(0));
        // SAFETY: self-contained single-threaded node chain; every allocated node
        // is explicitly deallocated via `CollectionNode::dealloc_ptr` below.
        unsafe {
            let n0 = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 100,
                        drops: drops.clone(),
                    },
                ),
                2,
            );
            let r1 = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 101,
                        drops: drops.clone(),
                    },
                ),
                2,
            );
            let r2 = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 102,
                        drops: drops.clone(),
                    },
                ),
                2,
            );
            SkipNode::set_next_relaxed(r2, 0, std::ptr::null_mut());
            SkipNode::set_next_relaxed(r1, 0, MarkedPtr::new(r2).with_update_mark(true).as_raw());
            SkipNode::set_next_relaxed(n0, 0, MarkedPtr::new(r1).with_update_mark(true).as_raw());

            // 1a. Follow 2-hop UPDATE chain `n0 --U--> r1 --U--> r2` and reuse `candidate`.
            let candidate = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 200,
                        drops: drops.clone(),
                    },
                ),
                2,
            );
            let drops_before = drops.load(Ordering::Relaxed);
            let (replaced, published, height) =
                SkipList::<Pair<u64, DropTracker>, DeferredGuard>::splice_replacement(
                    n0, candidate, 2,
                )
                .expect("splice must follow 2-hop UPDATE chain to r2");
            assert!(
                std::ptr::eq(replaced, r2),
                "splice must land on the live tail r2"
            );
            assert!(
                std::ptr::eq(published, candidate),
                "splice must reuse the pre-allocated new_node when heights match"
            );
            assert_eq!(height, 2);
            assert_eq!(drops.load(Ordering::Relaxed), drops_before);
            let r2_next = MarkedPtr::new(SkipNode::get_next(r2, 0));
            assert!(r2_next.is_update_marked());
            assert!(std::ptr::eq(r2_next.as_ptr(), candidate));

            // 1b. Defensive height-mismatch fallback: attach height-3 replacement `r3`
            // onto `candidate`, then splice a height-2 node starting at `r2`.
            let r3 = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 201,
                        drops: drops.clone(),
                    },
                ),
                3,
            );
            SkipNode::set_next_relaxed(r3, 0, std::ptr::null_mut());
            SkipNode::cas_next(
                candidate,
                0,
                std::ptr::null_mut(),
                MarkedPtr::new(r3).with_update_mark(true).as_raw(),
            )
            .expect("splice r3 onto candidate");

            let mismatched = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 300,
                        drops: drops.clone(),
                    },
                ),
                2,
            );
            let (replaced_hm, published_hm, height_hm) =
                SkipList::<Pair<u64, DropTracker>, DeferredGuard>::splice_replacement(
                    r2, mismatched, 2,
                )
                .expect("splice must handle height mismatch defensively");
            assert!(std::ptr::eq(replaced_hm, r3));
            assert_eq!(height_hm, 3);
            assert_eq!((*published_hm).height(), 3);
            assert_eq!((*published_hm).key().value.value, 300);
            assert_eq!(
                drops.load(Ordering::Relaxed),
                drops_before,
                "height-mismatch reallocation must move the value without dropping it"
            );

            // 1c. DELETE_MARK abort: mark `published_hm` deleted, then call
            // `splice_replacement` starting at `r3` (UPDATE -> DELETE chain).
            SkipNode::cas_next(
                published_hm,
                0,
                std::ptr::null_mut(),
                MarkedPtr::new(std::ptr::null_mut())
                    .with_mark(true)
                    .as_raw(),
            )
            .expect("delete-mark published_hm");

            let rejected_drops = Arc::new(AtomicUsize::new(0));
            let rejected = SkipNode::alloc_with_key(
                Pair::new(
                    10u64,
                    DropTracker {
                        value: 400,
                        drops: rejected_drops.clone(),
                    },
                ),
                3,
            );
            let aborted = SkipList::<Pair<u64, DropTracker>, DeferredGuard>::splice_replacement(
                r3, rejected, 3,
            );
            assert!(
                aborted.is_none(),
                "splice must abort when chain ends in DELETE_MARK"
            );
            assert_eq!(
                rejected_drops.load(Ordering::Relaxed),
                1,
                "aborted splice must free new_node and drop its payload once"
            );

            // Clean up all manually allocated nodes so leak checkers stay clean.
            for ptr in [n0, r1, r2, candidate, r3, published_hm] {
                <SkipNode<Pair<u64, DropTracker>> as CollectionNode<_>>::dealloc_ptr(ptr);
            }
        }

        // --- Part 2: End-to-end `update_internal` post-`find_position` race ---
        // Fire a concurrent UPDATE (and then DELETE) inside `HookKey::eq`, which
        // runs on `(*initial).key() != &new_value` right AFTER `find_position`
        // returned `initial`.
        thread_local! {
            static CMP_COUNT: AtomicUsize = const { AtomicUsize::new(0) };
            static EQ_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
        }

        #[derive(Clone, Copy, Debug)]
        struct HookKey(u64);
        impl PartialEq for HookKey {
            fn eq(&self, other: &Self) -> bool {
                let eq = self.0 == other.0;
                if eq {
                    let cb = EQ_HOOK.with(|slot| slot.borrow_mut().take());
                    if let Some(cb) = cb {
                        cb();
                    }
                }
                eq
            }
        }
        impl Eq for HookKey {}
        impl PartialOrd for HookKey {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for HookKey {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                CMP_COUNT.with(|c| c.fetch_add(1, Ordering::Relaxed));
                self.0.cmp(&other.0)
            }
        }

        let list = Arc::new(SkipList::<Pair<HookKey, DropTracker>, DeferredGuard>::new());
        let list_drops = Arc::new(AtomicUsize::new(0));
        // Insert 20 height-1 keys so a full level-0 re-traversal from HEAD costs
        // >= 20 comparisons (making any second `find_position` immediately obvious).
        {
            let mut preds: [*mut SkipNode<Pair<HookKey, DropTracker>>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            for k in 1..=20u64 {
                list.insert_internal_with_height(
                    Pair::new(
                        HookKey(k),
                        DropTracker {
                            value: k,
                            drops: list_drops.clone(),
                        },
                    ),
                    1,
                    None,
                    &mut preds,
                )
                .0
                .expect("insert HookKey");
            }
        }

        // 2a. Concurrent UPDATE runs right after `find_position` returns node 20:
        // `update_internal` must resolve the replacement without re-running `find_position`.
        let list_for_upd = list.clone();
        let drops_for_upd = list_drops.clone();
        let hook_cmps = Arc::new(AtomicUsize::new(0));
        let hook_cmps_clone = hook_cmps.clone();
        EQ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let before_hook = CMP_COUNT.with(|c| c.load(Ordering::Relaxed));
                // SAFETY: single-threaded test; DeferredGuard defers frees to drop.
                let winner = unsafe {
                    list_for_upd.update_internal(
                        None,
                        Pair::new(
                            HookKey(20),
                            DropTracker {
                                value: 201,
                                drops: drops_for_upd,
                            },
                        ),
                    )
                };
                assert!(winner.is_some(), "racing winner update must succeed");
                let after_hook = CMP_COUNT.with(|c| c.load(Ordering::Relaxed));
                hook_cmps_clone.store(after_hook - before_hook, Ordering::Relaxed);
            }));
        });

        CMP_COUNT.with(|c| c.store(0, Ordering::Relaxed));
        // SAFETY: single-threaded test; DeferredGuard defers frees to drop.
        let pos = unsafe {
            list.update_internal(
                None,
                Pair::new(
                    HookKey(20),
                    DropTracker {
                        value: 202,
                        drops: list_drops.clone(),
                    },
                ),
            )
        }
        .expect("outer update must follow racing winner's replacement");
        let total_cmps = CMP_COUNT.with(|c| c.load(Ordering::Relaxed));
        let outer_cmps = total_cmps - hook_cmps.load(Ordering::Relaxed);
        // Single level-0 scan of 20 items is 20 comparisons (+ <= 2 for unlink_at_level).
        // A second `find_position` from HEAD would cost >= 40 comparisons.
        assert!(
            outer_cmps < 30,
            "update_internal re-traversed from HEAD on update race: outer_cmps={outer_cmps}"
        );
        // SAFETY: guard-protected node from `update_internal`.
        assert_eq!(unsafe { (*pos.node).key().value.value }, 202);

        // 2b. Concurrent real `remove_internal` runs right after `find_position`
        // returns node 20: `update_internal` must observe DELETE_MARK, return None,
        // drop its payload once, and leak zero nodes (remove retires the node).
        let list_for_del = list.clone();
        EQ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let removed = list_for_del.remove_internal(
                    &Pair::new(
                        HookKey(20),
                        DropTracker {
                            value: 0,
                            drops: Arc::new(AtomicUsize::new(0)),
                        },
                    ),
                    None,
                    None,
                );
                assert!(removed.is_some(), "racing remove must succeed");
            }));
        });
        let rejected_drops = Arc::new(AtomicUsize::new(0));
        // SAFETY: single-threaded test; DeferredGuard defers frees to drop.
        let res = unsafe {
            list.update_internal(
                None,
                Pair::new(
                    HookKey(20),
                    DropTracker {
                        value: 203,
                        drops: rejected_drops.clone(),
                    },
                ),
            )
        };
        assert!(
            res.is_none(),
            "update_internal must return None when racing remove deletes candidate"
        );
        assert_eq!(
            rejected_drops.load(Ordering::Relaxed),
            1,
            "rejected update value must be dropped exactly once"
        );

        // Verify the zero-leak claim: dropping `list` (and its DeferredGuard) must
        // drop all 22 `DropTracker` values created with `list_drops` (20 initial
        // inserts + racing winner update + outer update).
        drop(list);
        assert_eq!(
            list_drops.load(Ordering::Relaxed),
            22,
            "all inserted and updated nodes must be dropped without leaks"
        );
    }

    #[test]
    fn test_update_internal_hot_key_contention_all_succeed() {
        // Multi-threaded splice contention regression test for w-f5695767536e:
        // 8 threads concurrently update the same hot key on `SkipList<Pair<u64, u64>>`.
        // Every update must linearize and return `true`, leaving `len() == 1` and
        // no duplicate keys visible during or after contention.
        use crate::data_structures::Pair;
        use crate::data_structures::hash::MapCollection;
        use std::sync::{Arc, Barrier};
        use std::thread;

        let map = Arc::new(SkipList::<Pair<u64, u64>, DeferredGuard>::new());
        assert!(MapCollection::insert(&*map, 42, 0));

        let threads = 8usize;
        let iters = 1_500u64;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);

        for tid in 0..threads {
            let map = map.clone();
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                for i in 0..iters {
                    let val = ((tid as u64) << 32) | i;
                    assert!(
                        MapCollection::update(&*map, 42, val),
                        "update on continuously present hot key must never fail"
                    );
                    if i % 64 == 0 {
                        assert!(
                            MapCollection::get(&*map, &42).is_some(),
                            "hot key must remain continuously present during updates"
                        );
                    }
                }
            }));
        }

        for h in handles {
            h.join().expect("updater thread panicked");
        }

        assert_eq!(MapCollection::len(&*map), 1);
        assert!(MapCollection::get(&*map, &42).is_some());
        let keys: Vec<u64> = map.iter().map(|p| p.key).collect();
        assert_eq!(keys, vec![42]);
    }

    #[test]
    fn test_update_and_remove_respect_current_height_and_handle_taller_node() {
        // Regression test for w-2787403973d1:
        // 1. `update_internal` and `find_from_internal` traverse only up to
        //    `current_height` (not MAX_LEVEL = 32), leaving `preds[top..]` null.
        // 2. When a node's height transiently exceeds `current_height` (e.g.
        //    concurrent insert hasn't raised `current_height` yet), `update_internal`,
        //    `remove_internal`, and `MapEntry::remove` (`finish_remove_claimed`) fall
        //    back to HEAD for null `preds[level]` without null dereference and unlink
        //    every level cleanly (validated by `debug_assert_unreachable`).
        use super::{MAX_LEVEL, SkipNode};
        use crate::data_structures::hash::MapCollection;
        use crate::data_structures::{CollectionNode, MapEntry, MarkedPtr, Pair};
        use crate::guard::Guard;
        use std::sync::atomic::Ordering;

        let list: SkipList<Pair<u64, u64>, DeferredGuard> = SkipList::new();
        // SAFETY: single-threaded test; DeferredGuard defers frees to drop.
        unsafe {
            let mut p: [*mut SkipNode<Pair<u64, u64>>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            list.insert_internal_with_height(Pair::new(10, 1), 1, None, &mut p)
                .0
                .expect("insert 10");
            assert_eq!(list.current_height.load(Ordering::Relaxed), 1);

            let upd_pos = list
                .update_internal(None, Pair::new(10, 2))
                .expect("update 10");
            let (upd_preds, upd_valid_height) = upd_pos.preds();
            assert_eq!(
                upd_valid_height, 1,
                "update_internal must start at current_height, not MAX_LEVEL"
            );
            assert!(
                upd_preds[1..].iter().all(|ptr| ptr.is_null()),
                "levels above current_height must remain untouched"
            );

            let find_pos = list
                .find_from_internal(None, &Pair::new(10, 0), true)
                .expect("find 10");
            assert_eq!(
                find_pos.preds().1,
                1,
                "find_from_internal must start at current_height, not MAX_LEVEL"
            );

            // Insert a height-6 node, then force `current_height` back to 1 to
            // deterministically exercise `node.height() > current_height` (null
            // `preds[1..6]`) in both `update_internal` and `remove_internal`.
            let old_n20 = list
                .insert_internal_with_height(Pair::new(20, 10), 6, None, &mut p)
                .0
                .expect("insert height-6 node 20");
            list.current_height.store(1, Ordering::Relaxed);

            let tall_upd = list
                .update_internal(None, Pair::new(20, 20))
                .expect("update tall node with stale current_height=1");
            assert_eq!((*tall_upd.node).height(), 6);
            assert_eq!((*tall_upd.node).key().value, 20);

            // Check raw reachability BEFORE calling any helping public lookup
            // (`MapCollection::get`), so release builds cannot hide an unlinked-
            // level regression behind a traversal-side snip.
            for level in 0..6 {
                let mut cur = MarkedPtr::unmask(SkipNode::get_next(list.head(), level));
                let mut found_new = false;
                while !cur.is_null() {
                    assert!(
                        !std::ptr::eq(cur, old_n20),
                        "replaced tall node must be unlinked at level {level}"
                    );
                    if std::ptr::eq(cur, tall_upd.node) {
                        found_new = true;
                    }
                    cur = MarkedPtr::unmask(SkipNode::get_next(cur, level));
                }
                assert!(
                    found_new,
                    "updated tall node must be linked at level {level}"
                );
            }
            assert_eq!(MapCollection::get(&list, &20), Some(20));

            // Force `current_height` back to 1 again and remove the height-6 node.
            list.current_height.store(1, Ordering::Relaxed);
            let removed = list
                .remove_internal(&Pair::new(20, 0), None, None)
                .expect("remove tall node with stale current_height=1");
            assert!(std::ptr::eq(removed, tall_upd.node));

            // Release-visible unlink assertions BEFORE any helping public lookup:
            // only height-1 key 10 remains, so every upper HEAD slot 1..6 must be
            // null and level 0 must not reference `tall_upd.node`.
            for level in 1..6 {
                assert!(
                    SkipNode::get_next(list.head(), level).is_null(),
                    "removed tall Pair node still linked at HEAD level {level}"
                );
            }
            let mut cur0 = MarkedPtr::unmask(SkipNode::get_next(list.head(), 0));
            while !cur0.is_null() {
                assert!(
                    !std::ptr::eq(cur0, tall_upd.node),
                    "removed tall Pair node still linked at level 0"
                );
                cur0 = MarkedPtr::unmask(SkipNode::get_next(cur0, 0));
            }
            assert!(MapCollection::get(&list, &20).is_none());
        }

        // Also verify `SkipList<MapEntry<u64, u64>>` (`finish_remove_claimed`) with
        // `height > current_height`, checking raw slots BEFORE any helping lookup.
        let map: SkipList<MapEntry<u64, u64>, DeferredGuard> = SkipList::new();
        {
            let mut p: [*mut SkipNode<MapEntry<u64, u64>>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            map.insert_internal_with_height(MapEntry::new(99, 777), 6, None, &mut p)
                .0
                .ok()
                .expect("insert tall MapEntry");
            map.size.fetch_add(1, Ordering::Relaxed);
            map.current_height.store(1, Ordering::Relaxed);
        }
        assert_eq!(MapCollection::remove(&map, &99), Some(777));
        // SAFETY: single-threaded test; HEAD is embedded inline with MAX_LEVEL slots.
        unsafe {
            for level in 0..6 {
                assert!(
                    SkipNode::get_next(map.head(), level).is_null(),
                    "removed tall MapEntry node still linked at HEAD level {level}"
                );
            }
        }
        assert_eq!(MapCollection::get(&map, &99), None);
        assert_eq!(MapCollection::len(&map), 0);

        // Also verify the `MapEntry` claimed-tombstone insert-helper path when the
        // tombstoned node has `height > current_height` (null `hpreds[1..6]`).
        let tomb_node = {
            let mut p: [*mut SkipNode<MapEntry<u64, u64>>; MAX_LEVEL] =
                [std::ptr::null_mut(); MAX_LEVEL];
            let node = map
                .insert_internal_with_height(MapEntry::new(100, 888), 6, None, &mut p)
                .0
                .ok()
                .expect("insert tall MapEntry 100");
            map.size.fetch_add(1, Ordering::Relaxed);
            // SAFETY: single-threaded test; simulate a remover that claimed the
            // value (creating a tombstone) before its physical delete ran.
            unsafe {
                let claimed = CollectionNode::key(&*node)
                    .claim_value()
                    .expect("claim value on live MapEntry");
                map.size.fetch_sub(1, Ordering::Relaxed);
                map.guard
                    .defer_destroy(claimed, MapEntry::<u64, u64>::drop_value);
            }
            map.current_height.store(1, Ordering::Relaxed);
            node
        };
        assert!(
            MapCollection::insert(&map, 100, 999),
            "insert must help finish tall claimed tombstone and succeed"
        );
        // Check raw reachability across all 6 levels BEFORE `MapCollection::get`.
        // SAFETY: single-threaded test; HEAD and all linked nodes are live.
        unsafe {
            for level in 0..6 {
                let mut cur = MarkedPtr::unmask(SkipNode::get_next(map.head(), level));
                while !cur.is_null() {
                    assert!(
                        !std::ptr::eq(cur, tomb_node),
                        "tall claimed-tombstone MapEntry still linked at level {level}"
                    );
                    cur = MarkedPtr::unmask(SkipNode::get_next(cur, level));
                }
            }
        }
        assert_eq!(MapCollection::get(&map, &100), Some(999));
        assert_eq!(MapCollection::len(&map), 1);
    }

    #[repr(align(64))]
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
    struct Aligned64(u64);

    #[test]
    fn test_over_aligned_skip_node_tower_does_not_overlap_header() {
        // Regression test for w-185c3361f5de: when `align_of::<T>() >
        // align_of::<AtomicPtr<SkipNode<T>>>()` (e.g. `u128` on 64-bit or
        // cache-line aligned types), the flexible tower array MUST start
        // strictly at byte offset `size_of::<SkipNode<T>>()` — never inside
        // `SkipNode<T>`'s trailing padding — so `&SkipNode<T>` references never
        // overlap concurrent atomic writes to `next[0..]`.
        use super::{HeadNode, MAX_LEVEL, SkipNode};
        use crate::data_structures::{CollectionNode, MapEntry, Pair};
        use std::sync::atomic::{AtomicPtr, AtomicU8};

        // Confirm `SkipNode<Aligned64>` and `SkipNode<Pair<Aligned64, u128>>`
        // genuinely have trailing padding after `linked_height` that the old
        // zero-sized flexible-array field overlapped.
        assert!(
            std::mem::offset_of!(SkipNode<Aligned64>, linked_height)
                + std::mem::size_of::<AtomicU8>()
                < std::mem::size_of::<SkipNode<Aligned64>>(),
            "test precondition: SkipNode<Aligned64> must have trailing padding"
        );
        assert!(
            std::mem::offset_of!(SkipNode<Pair<Aligned64, u128>>, linked_height)
                + std::mem::size_of::<AtomicU8>()
                < std::mem::size_of::<SkipNode<Pair<Aligned64, u128>>>(),
            "test precondition: SkipNode<Pair<Aligned64, u128>> must have trailing padding"
        );

        fn check_layout<T: Ord>(sample: T, dummy: T, check_payload: impl Fn(&T)) {
            let node_size = std::mem::size_of::<SkipNode<T>>();
            let node_align = std::mem::align_of::<SkipNode<T>>();
            let ptr_align = std::mem::align_of::<AtomicPtr<SkipNode<T>>>();
            let ptr_size = std::mem::size_of::<AtomicPtr<SkipNode<T>>>();
            assert!(node_align >= ptr_align);
            assert!(
                node_align >= 4,
                "MarkedPtr requires at least 4-byte alignment"
            );
            assert_eq!(node_size % ptr_align, 0);

            for height in 1..=MAX_LEVEL {
                let (layout, tower_offset) = SkipNode::<T>::layout_and_tower_offset(height);
                assert_eq!(
                    tower_offset, node_size,
                    "flexible tower must start strictly past size_of::<SkipNode<T>>()"
                );
                assert_eq!(layout.align(), node_align);
                assert!(tower_offset + height * ptr_size <= layout.size());
            }

            let head = HeadNode::<T>::new();
            let head_base = &raw const head as usize;
            let head_ptrs = &raw const head.pointers as usize;
            assert_eq!(
                head_ptrs - head_base,
                node_size,
                "HeadNode::pointers must align with SkipNode's flexible tower offset"
            );

            let list: SkipList<T, DeferredGuard> = SkipList::new();
            let head_ptr = list.head();
            // SAFETY: HEAD has MAX_LEVEL inline tower slots; check both bounds.
            unsafe {
                assert_eq!(
                    SkipNode::tower_slot(head_ptr, 0) as usize,
                    (&raw const list.head_node.pointers[0]) as usize
                );
                assert_eq!(
                    SkipNode::tower_slot(head_ptr, MAX_LEVEL - 1) as usize,
                    (&raw const list.head_node.pointers[MAX_LEVEL - 1]) as usize
                );
            }

            let target = SkipNode::alloc_with_key(dummy, 1);
            let node = SkipNode::alloc_with_key(sample, 4);
            // SAFETY: `target` and `node` were allocated with heights 1 and 4;
            // clean up immediately after checking.
            unsafe {
                let slot0 = SkipNode::tower_slot(node, 0) as usize;
                let slot3 = SkipNode::tower_slot(node, 3) as usize;
                assert_eq!(
                    slot0,
                    (node as usize) + node_size,
                    "slot 0 must not overlap SkipNode<T>'s trailing padding"
                );
                assert_eq!(slot3, slot0 + 3 * ptr_size);
                assert_eq!((node as usize) & 0b11, 0);

                for level in 0..4 {
                    assert!(SkipNode::get_next(node, level).is_null());
                }

                // Keep a live `&SkipNode<T>` across atomic tower writes via the
                // original raw pointer. Under the old layout, tower slots
                // overlapped trailing padding covered by `header_ref`.
                let header_ref: &SkipNode<T> = &*node;
                SkipNode::set_next_relaxed(node, 0, target);
                assert_eq!(SkipNode::get_next(node, 0), target);
                assert_eq!(
                    SkipNode::cas_next(node, 3, std::ptr::null_mut(), target),
                    Ok(std::ptr::null_mut())
                );
                assert_eq!(SkipNode::get_next(node, 3), target);

                // Header metadata and full payload (key + value) read through
                // the retained `&SkipNode<T>` must stay intact after tower writes.
                assert_eq!(header_ref.height(), 4);
                assert!(!header_ref.is_sentinel());
                check_payload(CollectionNode::key(header_ref));

                SkipNode::dealloc_node(node);
                SkipNode::dealloc_node(target);
            }
        }

        check_layout((), (), |&()| {});
        check_layout(1u8, 0u8, |v| assert_eq!(*v, 1u8));
        check_layout(1i32, 0i32, |v| assert_eq!(*v, 1i32));
        check_layout(1u64, 0u64, |v| assert_eq!(*v, 1u64));
        check_layout(1u128, 0u128, |v| assert_eq!(*v, 1u128));
        check_layout(Pair::new(1u128, 2u128), Pair::new(0u128, 0u128), |p| {
            assert_eq!((p.key, p.value), (1u128, 2u128));
        });
        check_layout(
            MapEntry::new(1u128, 2u128),
            MapEntry::new(0u128, 0u128),
            |e| {
                assert_eq!(*e.key(), 1u128);
                // SAFETY: `e` owns a freshly boxed live `u128` value.
                assert_eq!(unsafe { *e.value_ptr().unwrap().as_ref() }, 2u128);
            },
        );
        check_layout(Aligned64(1), Aligned64(0), |v| {
            assert_eq!(*v, Aligned64(1));
        });
        check_layout(
            Pair::new(Aligned64(1), 2u128),
            Pair::new(Aligned64(0), 0u128),
            |p| {
                assert_eq!((p.key, p.value), (Aligned64(1), 2u128));
            },
        );
        check_layout(
            MapEntry::new(Aligned64(1), 2u128),
            MapEntry::new(Aligned64(0), 0u128),
            |e| {
                assert_eq!(*e.key(), Aligned64(1));
                // SAFETY: `e` owns a freshly boxed live `u128` value.
                assert_eq!(unsafe { *e.value_ptr().unwrap().as_ref() }, 2u128);
            },
        );
    }

    #[test]
    fn test_over_aligned_concurrent_crud_and_reads() {
        // Functional concurrency test for over-aligned payloads (`Aligned64`,
        // `Pair<u128, u128>`, `MapEntry<u128, u128>`): verifies synchronized
        // retained borrows and pending cursors across tower CAS mutations,
        // multi-threaded `Aligned64` insert/delete churn with verified anchor
        // lookups, disjoint-key updates with exact final values, and same-key
        // contention across `Pair` replacement chains and `MapEntry` value CAS.
        // (Deterministic header/tower non-overlap and `&SkipNode<T>` aliasing
        // checks live in `test_over_aligned_skip_node_tower_does_not_overlap_header`.)
        use crate::data_structures::{MapCollection, MapEntry, Pair};
        use std::sync::{Arc, Barrier};
        use std::thread;

        // Phase 1: Synchronized set test with cache-line aligned key
        // (`Aligned64`). Acquire a pending cursor on key 10 and an independently
        // held guarded reference to key 10 before spawning the writer, then
        // insert 20 and delete 10 on the writer and join while both remain live.
        let set = Arc::new(SkipList::<Aligned64, DeferredGuard>::new());
        assert!(set.insert(Aligned64(10)));
        assert!(set.insert(Aligned64(30)));

        let cursor = set.iter();
        {
            let held = set
                .find(&Aligned64(10))
                .expect("key 10 must exist before deletion");
            assert_eq!(*held, Aligned64(10));

            let writer_set = Arc::clone(&set);
            let writer = thread::spawn(move || {
                assert!(writer_set.insert(Aligned64(20)));
                assert!(writer_set.delete(&Aligned64(10)));
            });
            writer.join().unwrap();

            assert_eq!(*held, Aligned64(10));
        }

        let scanned: Vec<u64> = cursor.map(|v| v.0).collect();
        assert_eq!(scanned, vec![10, 20, 30]);
        assert!(!set.contains(&Aligned64(10)));
        assert_eq!(set.find_and_apply(&Aligned64(10), |v| v.0), None);
        let fresh_scan: Vec<u64> = set.iter().map(|v| v.0).collect();
        assert_eq!(fresh_scan, vec![20, 30]);

        // Phase 2: Multi-threaded insert/delete churn + verified non-key payload
        // reads on `Pair<Aligned64, u128>` (64-byte aligned header with 7 tower
        // slots past trailing padding). Writers churn disjoint keys while
        // readers verify permanent anchor payloads stay intact and any observed
        // churn entry carries its matching independent `u128` payload.
        #[cfg(miri)]
        const CHURN_KEYS: u64 = 8;
        #[cfg(not(miri))]
        const CHURN_KEYS: u64 = 32;
        #[cfg(miri)]
        const CHURN_ROUNDS: u64 = 8;
        #[cfg(not(miri))]
        const CHURN_ROUNDS: u64 = 60;
        const ANCHOR_BASE: u64 = 1000;
        const ANCHOR_COUNT: u64 = 8;
        let payload_for = |k: u64| ((k as u128) << 64) ^ 0xA5A5_5A5A_F00D_CAFE_u128;

        let churn_set = Arc::new(SkipList::<Pair<Aligned64, u128>, DeferredGuard>::new());
        for a in 0..ANCHOR_COUNT {
            let anchor = ANCHOR_BASE + a;
            assert!(MapCollection::insert(
                &*churn_set,
                Aligned64(anchor),
                payload_for(anchor)
            ));
        }

        let churn_barrier = Arc::new(Barrier::new(4));
        let mut churn_handles = Vec::with_capacity(4);
        for tid in 0..4u64 {
            let s = Arc::clone(&churn_set);
            let b = Arc::clone(&churn_barrier);
            churn_handles.push(thread::spawn(move || {
                b.wait();
                if tid < 2 {
                    for _ in 0..CHURN_ROUNDS {
                        for k in (tid..CHURN_KEYS).step_by(2) {
                            assert!(MapCollection::insert(&*s, Aligned64(k), payload_for(k)));
                            assert_eq!(
                                MapCollection::remove(&*s, &Aligned64(k)),
                                Some(payload_for(k))
                            );
                        }
                    }
                } else {
                    for _ in 0..CHURN_ROUNDS {
                        for a in 0..ANCHOR_COUNT {
                            let anchor = ANCHOR_BASE + a;
                            assert_eq!(
                                MapCollection::find_and_apply(&*s, &Aligned64(anchor), |k, v| (
                                    k.0, *v
                                )),
                                Some((anchor, payload_for(anchor))),
                                "permanent align(64) anchor must stay visible with intact payload"
                            );
                        }
                        for k in 0..CHURN_KEYS {
                            if let Some((observed_k, observed_v)) =
                                MapCollection::find_and_apply(&*s, &Aligned64(k), |k, v| (k.0, *v))
                            {
                                assert_eq!(observed_k, k);
                                assert_eq!(observed_v, payload_for(k));
                            }
                        }
                    }
                }
            }));
        }
        for h in churn_handles {
            h.join().unwrap();
        }
        let settled_anchors: Vec<(u64, u128)> =
            churn_set.iter().map(|p| (p.key.0, p.value)).collect();
        let expected_anchors: Vec<(u64, u128)> = (ANCHOR_BASE..ANCHOR_BASE + ANCHOR_COUNT)
            .map(|a| (a, payload_for(a)))
            .collect();
        assert_eq!(settled_anchors, expected_anchors);

        // Phase 3: Synchronized retained-value test for `Pair<u128, u128>` and
        // `MapEntry<u128, u128>`: hold the old value reference across a writer
        // updating 101 -> 202, verify retained 101 vs fresh 202.
        let sync_pair = Arc::new(SkipList::<Pair<u128, u128>, DeferredGuard>::new());
        let sync_entry = Arc::new(SkipList::<MapEntry<u128, u128>, DeferredGuard>::new());
        assert!(MapCollection::insert(&*sync_pair, 101u128, 101u128));
        assert!(MapCollection::insert(&*sync_entry, 101u128, 101u128));

        {
            let held_pair = sync_pair
                .find(&Pair::new(101u128, 0u128))
                .expect("pair key 101 must exist");
            let held_entry = sync_entry
                .get_ref(&101u128)
                .expect("entry key 101 must exist");
            assert_eq!((held_pair.key, held_pair.value), (101, 101));
            assert_eq!(*held_entry, 101);

            let pm = Arc::clone(&sync_pair);
            let em = Arc::clone(&sync_entry);
            let writer = thread::spawn(move || {
                assert!(MapCollection::update(&*pm, 101u128, 202u128));
                assert!(MapCollection::update(&*em, 101u128, 202u128));
            });
            writer.join().unwrap();

            assert_eq!((held_pair.key, held_pair.value), (101, 101));
            assert_eq!(*held_entry, 101);
        }

        assert_eq!(MapCollection::get(&*sync_pair, &101u128), Some(202u128));
        assert_eq!(
            *sync_entry.get_ref(&101u128).expect("key 101 must remain"),
            202u128
        );

        // Phase 4: Multi-threaded concurrent updates (asserted to succeed) and
        // verified reads on `Pair<u128, u128>` and `MapEntry<u128, u128>`, plus
        // exact final-value verification after join.
        #[cfg(miri)]
        const KEYS: u128 = 8;
        #[cfg(not(miri))]
        const KEYS: u128 = 32;
        #[cfg(miri)]
        const ROUNDS: u128 = 10;
        #[cfg(not(miri))]
        const ROUNDS: u128 = 120;

        let pair_map = Arc::new(SkipList::<Pair<u128, u128>, DeferredGuard>::new());
        let entry_map = Arc::new(SkipList::<MapEntry<u128, u128>, DeferredGuard>::new());
        for k in 0..KEYS {
            let initial = k << 64;
            assert!(MapCollection::insert(&*pair_map, k, initial));
            assert!(MapCollection::insert(&*entry_map, k, initial));
        }

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::with_capacity(4);
        for tid in 0..4u128 {
            let pm = Arc::clone(&pair_map);
            let em = Arc::clone(&entry_map);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                if tid < 2 {
                    for r in 1..=ROUNDS {
                        for k in (tid..KEYS).step_by(2) {
                            let v = (k << 64) | r;
                            assert!(MapCollection::update(&*pm, k, v));
                            assert!(MapCollection::update(&*em, k, v));
                        }
                    }
                } else {
                    for _ in 0..ROUNDS {
                        for k in 0..KEYS {
                            let pv = MapCollection::get(&*pm, &k)
                                .expect("pair key must remain visible during updates");
                            assert_eq!(pv >> 64, k);
                            assert!((pv & u64::MAX as u128) <= ROUNDS);

                            let ev = em
                                .get_ref(&k)
                                .expect("entry key must remain visible during updates");
                            assert_eq!(*ev >> 64, k);
                            assert!((*ev & u64::MAX as u128) <= ROUNDS);
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(MapCollection::len(&*pair_map), KEYS as usize);
        assert_eq!(MapCollection::len(&*entry_map), KEYS as usize);
        for k in 0..KEYS {
            let expected_val = (k << 64) | ROUNDS;
            assert_eq!(
                MapCollection::get(&*pair_map, &k),
                Some(expected_val),
                "pair_map final value mismatch for key {k}"
            );
            assert_eq!(
                *entry_map.get_ref(&k).expect("entry key must exist"),
                expected_val,
                "entry_map final value mismatch for key {k}"
            );
        }
        let pair_keys: Vec<u128> = pair_map.iter().map(|p| p.key).collect();
        let entry_keys: Vec<u128> = entry_map.iter().map(|e| *e.key()).collect();
        let expected: Vec<u128> = (0..KEYS).collect();
        assert_eq!(pair_keys, expected);
        assert_eq!(entry_keys, expected);

        // Phase 5: Coordinated same-key contention on `Pair<u128, u128>` and
        // `MapEntry<u128, u128>` in two waves so multiple writers race on the
        // SAME keys (exercising `Pair` UPDATE replacement chains and `MapEntry`
        // value-CAS contention) while rejecting stale round-0 reads and
        // guaranteeing exact `CONTENDED_ROUNDS` after the final wave joins
        // without any post-assertion barrier that could hang on failure.
        #[cfg(miri)]
        const CONTENDED_KEYS: u128 = 2;
        #[cfg(not(miri))]
        const CONTENDED_KEYS: u128 = 4;
        #[cfg(miri)]
        const CONTENDED_ROUNDS: u128 = 6;
        #[cfg(not(miri))]
        const CONTENDED_ROUNDS: u128 = 40;

        let shared_pair = Arc::new(SkipList::<Pair<u128, u128>, DeferredGuard>::new());
        let shared_entry = Arc::new(SkipList::<MapEntry<u128, u128>, DeferredGuard>::new());
        for k in 0..CONTENDED_KEYS {
            let initial = k << 64;
            assert!(MapCollection::insert(&*shared_pair, k, initial));
            assert!(MapCollection::insert(&*shared_entry, k, initial));
        }

        // Wave 1: multi-round same-key races (rounds 1..CONTENDED_ROUNDS).
        // Every read immediately following a successful update must observe a
        // non-zero round in `1..CONTENDED_ROUNDS` (never the initial round 0).
        let wave1_barrier = Arc::new(Barrier::new(4));
        let mut wave1_handles = Vec::with_capacity(4);
        for tid in 0..4u128 {
            let pm = Arc::clone(&shared_pair);
            let em = Arc::clone(&shared_entry);
            let b = Arc::clone(&wave1_barrier);
            wave1_handles.push(thread::spawn(move || {
                b.wait();
                for r in 1..CONTENDED_ROUNDS {
                    for k in 0..CONTENDED_KEYS {
                        let v = (k << 64) | (tid << 32) | r;
                        assert!(MapCollection::update(&*pm, k, v));
                        let pv = MapCollection::get(&*pm, &k)
                            .expect("contended pair key must stay visible");
                        assert_eq!(pv >> 64, k);
                        assert!(((pv >> 32) & 0xffff_ffff) < 4);
                        assert!((1..CONTENDED_ROUNDS).contains(&(pv & 0xffff_ffff)));

                        assert!(MapCollection::update(&*em, k, v));
                        let ev = em
                            .get_ref(&k)
                            .expect("contended entry key must stay visible");
                        assert_eq!(*ev >> 64, k);
                        assert!(((*ev >> 32) & 0xffff_ffff) < 4);
                        assert!((1..CONTENDED_ROUNDS).contains(&(*ev & 0xffff_ffff)));
                    }
                }
            }));
        }
        for h in wave1_handles {
            h.join().unwrap();
        }

        // Wave 2: final contended round (`CONTENDED_ROUNDS`) after all Wave 1
        // writes have completed, so every immediate post-update read and every
        // settled value after join MUST observe exact `CONTENDED_ROUNDS`.
        let wave2_barrier = Arc::new(Barrier::new(4));
        let mut wave2_handles = Vec::with_capacity(4);
        for tid in 0..4u128 {
            let pm = Arc::clone(&shared_pair);
            let em = Arc::clone(&shared_entry);
            let b = Arc::clone(&wave2_barrier);
            wave2_handles.push(thread::spawn(move || {
                b.wait();
                for k in 0..CONTENDED_KEYS {
                    let v = (k << 64) | (tid << 32) | CONTENDED_ROUNDS;
                    assert!(MapCollection::update(&*pm, k, v));
                    let pv = MapCollection::get(&*pm, &k)
                        .expect("contended pair key must stay visible in final round");
                    assert_eq!(pv >> 64, k);
                    assert!(((pv >> 32) & 0xffff_ffff) < 4);
                    assert_eq!(pv & 0xffff_ffff, CONTENDED_ROUNDS);

                    assert!(MapCollection::update(&*em, k, v));
                    let ev = em
                        .get_ref(&k)
                        .expect("contended entry key must stay visible in final round");
                    assert_eq!(*ev >> 64, k);
                    assert!(((*ev >> 32) & 0xffff_ffff) < 4);
                    assert_eq!(*ev & 0xffff_ffff, CONTENDED_ROUNDS);
                }
            }));
        }
        for h in wave2_handles {
            h.join().unwrap();
        }

        assert_eq!(MapCollection::len(&*shared_pair), CONTENDED_KEYS as usize);
        assert_eq!(MapCollection::len(&*shared_entry), CONTENDED_KEYS as usize);
        for k in 0..CONTENDED_KEYS {
            let pv = MapCollection::get(&*shared_pair, &k)
                .expect("contended pair key must exist after join");
            assert_eq!(pv >> 64, k);
            assert!(((pv >> 32) & 0xffff_ffff) < 4);
            assert_eq!(pv & 0xffff_ffff, CONTENDED_ROUNDS);

            let ev = shared_entry
                .get_ref(&k)
                .expect("contended entry key must exist after join");
            assert_eq!(*ev >> 64, k);
            assert!(((*ev >> 32) & 0xffff_ffff) < 4);
            assert_eq!(*ev & 0xffff_ffff, CONTENDED_ROUNDS);
        }
    }
}
