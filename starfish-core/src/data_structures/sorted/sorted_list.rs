//! Lock-free sorted linked list with Harris-style two-phase deletion.
//!
//! Implements `SortedCollection` using a singly-linked list with mark-based
//! logical deletion. Simpler than skip list but O(n) traversal.
//! Parameterized by `Guard` for memory reclamation.
//!
//! # Concurrent changes to a `SortedList<Pair<K, V>>` map
//!
//! INSERT publishes the new node by changing its predecessor's link.
//! Another thread can remove that node before INSERT returns. In that
//! case both calls succeed and the key is absent until reinserted.
//!
//! UPDATE and DELETE (`MapCollection::remove`) compete on the current
//! node's outgoing link. Assume the key holds 1 and only two calls race.
//!
//! - If `update(k, 2)` wins, one CAS marks the old node and links a
//!   same-key replacement. DELETE retries on the replacement and returns
//!   `Some(2)`. There is no gap in which an INSERT can claim the key.
//! - If DELETE marks the old node first, it returns `Some(1)`. UPDATE
//!   finds no live entry and returns `false`.
//!
//! A concurrent reinsertion changes the example. A retry searches by key
//! and can find a new node. Cleanup still targets the specific marked
//! node. With only one level, the mark winner can confirm the bypass and
//! retire that node directly. Traversals may help bypass it.
//!
//! Use `MapCollection::update` to change a value. The set operation
//! `SortedCollection::update` only checks membership.
//!
//! `verification/lean/TRAVERSAL.md` documents the corresponding protected,
//! sequentially consistent Lean model: traversal ticks, stale CAS validation,
//! historical lookup witnesses, and frozen-predecessor unlink recovery.
//! These proofs do not yet establish Rust weak-memory or reclamation refinement.

use std::borrow::Borrow;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use crate::data_structures::CollectionNode;
use crate::data_structures::MarkedPtr;
use crate::data_structures::NodePosition;
use crate::data_structures::Pair;
use crate::data_structures::hash::map_collection::{
    MapCollection, MapCollectionInternal, MapNode, facade,
};
use crate::data_structures::internal::UnpublishedNode;
use crate::data_structures::ordered_iterator::OrderedIterator;
use crate::data_structures::{SortedCollection, SortedCollectionInternal};
use crate::guard::{Guard, Reclaims};

type NodePtr<T> = *mut SortedListNode<T>;

///
/// Concurrent single list implementation based on Harris's paper 'A Pragmatic Implementation of Non-Blocking Linked-Lists'.
/// Modified to support find() and update() operations for use in SplitOrderedHashMap
///
// MEMORY RECLAMATION:
// ===================
// The selected Guard controls deferred destruction. Unlinking is not freeing:
// guard-protected readers may still hold the detached allocation. The successful
// logical mutation owns retirement after physical unlink has been established.
// The Lean collection model retains detached records; that modeling boundary
// must not be mistaken for a proof of any concrete Guard implementation.
//
// FAILURE RECOVERY:
// =================
// When CAS operations fail during traversal (e.g., pred was marked), we restart
// from the start_node passed to node_location_from_internal. This maintains
// compatibility with split-ordered hashmap which provides bucket sentinels as
// start nodes (not HEAD).
//
// If the start_node itself is observed marked, it is permanently degraded to
// HEAD for the rest of the operation: a marked slot is FROZEN (every CAS
// expects a clean value), so retrying any snip or publish CAS through it can
// never succeed — restarting from the dead hint would reproduce the same state
// forever. Bucket sentinels are never marked.
//
// =============================================================================
// SORTED LIST INVARIANTS & REMOVE OPERATION
// =============================================================================
//
// List Structure (sorted ascending):
// ┌──────┐    ┌──────┐    ┌──────┐    ┌──────┐    ┌──────┐
// │ HEAD │───►│  10  │───►│  20  │───►│  30  │───►│ NULL │
// │(sent)│    │      │    │      │    │      │    │      │
// └──────┘    └──────┘    └──────┘    └──────┘    └──────┘
//
// Marked Pointer: The mark bit on node.next indicates the NODE is logically deleted.
//                 pred.next = (curr | MARK) means pred is marked for deletion.
//
// INVARIANTS:
// 1. List is always sorted by key (ascending)
// 2. No duplicate LIVE keys; marked old nodes may share a replacement's key
// 3. Marked nodes must be physically unlinked before Drop
// 4. HEAD sentinel is never marked or removed
//
// =============================================================================
// REMOVE OPERATION (Two-Phase Delete)
// =============================================================================
//
// Phase 1: LOGICAL DELETE (mark curr.next)
// Phase 2: PHYSICAL UNLINK (CAS pred.next from curr to curr.next)
//
// Normal Remove (no contention):
// ─────────────────────────────
// Before:  pred ──────► curr ──────► next
//
// Step 1 - Mark curr (logical delete):
//          pred ──────► curr ──╳───► next
//                              │
//                           (marked)
//
// Step 2 - Unlink (CAS pred.next from curr to next):
//          pred ─────────────────────► next
//                       curr ──╳───► next  (unlinked, will be freed)
//
// =============================================================================
// CAS FAILURE CASES IN PHYSICAL UNLINK
// =============================================================================
//
// A failed CAS can mean a helper already unlinked curr, another node was
// inserted before curr, or pred itself was marked. Recover by following links
// from the live start_node (e.g. a SplitOrderedHashMap bucket sentinel) —
// permanently degrading to HEAD if start_node is marked — and checking node
// identities. Keys may run user comparison code, so physical cleanup and
// retirement must be independent of their ordering.
//
#[derive(Debug)]
pub struct SortedListNode<T> {
    data: Option<T>,
    next: AtomicPtr<SortedListNode<T>>,
}

impl<T> SortedListNode<T> {
    fn new(key: T) -> Self {
        SortedListNode {
            data: Some(key),
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }

    fn new_sentinel() -> Self {
        SortedListNode {
            data: None,
            next: AtomicPtr::new(ptr::null_mut()),
        }
    }

    fn is_sentinel(&self) -> bool {
        self.data.is_none()
    }

    // =========================================================================
    // Next pointer accessors
    // =========================================================================

    /// Acquire the initialization published by a CAS on this link.
    #[inline]
    pub(super) fn get_next(&self) -> NodePtr<T> {
        self.next.load(Ordering::Acquire)
    }

    /// Store next pointer (Relaxed ordering)
    /// Used for initial setup of unpublished nodes before CAS-linking.
    /// Safe because the CAS that publishes the node provides Release semantics.
    #[inline]
    fn set_next_relaxed(&self, ptr: NodePtr<T>) {
        self.next.store(ptr, Ordering::Relaxed)
    }

    /// CAS next pointer (Release/Acquire ordering)
    #[inline]
    fn cas_next(&self, expected: NodePtr<T>, new: NodePtr<T>) -> Result<NodePtr<T>, NodePtr<T>> {
        // first_node_internal follows the published pointer returned on failure.
        self.next
            .compare_exchange(expected, new, Ordering::Release, Ordering::Acquire)
    }

    /// Weak CAS next pointer (Release/Acquire ordering)
    #[inline]
    fn cas_next_weak(
        &self,
        expected: NodePtr<T>,
        new: NodePtr<T>,
    ) -> Result<NodePtr<T>, NodePtr<T>> {
        // Same rationale as `cas_next`: callers may inspect the failure value
        // as a published node pointer before retrying.
        self.next
            .compare_exchange_weak(expected, new, Ordering::Release, Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn test_get_next(&self) -> NodePtr<T> {
        self.get_next()
    }

    #[cfg(test)]
    pub(crate) fn test_mark_delete(&self) {
        let next = self.get_next();
        self.cas_next(next, MarkedPtr::new(next).with_mark(true).as_raw())
            .expect("test_mark_delete expects an uncontended unmarked slot");
    }
}

impl<T> CollectionNode<T> for SortedListNode<T> {
    fn key(&self) -> &T {
        self.data
            .as_ref()
            .expect("Cannot get key from sentinel node")
    }
}

// Internal traversal helper — Copy is intentional (short-lived, single-call scope).
#[derive(Debug, Copy, Clone)]
struct NodeLocation<T> {
    pub pred: NodePtr<T>,
    pub curr: NodePtr<T>,
}

/// Position in a SortedList containing predecessor and current node.
///
/// For a single linked list, we only need one predecessor pointer.
/// This enables O(1) amortized batch inserts when iterating through sorted data.
///
pub struct ListNodePosition<T> {
    /// Predecessor node (for batch insert optimization)
    pred: NodePtr<T>,
    /// Current node at this position
    node: NodePtr<T>,
}

// No Copy/Clone: positions hold raw pointers and must not outlive
// the guard epoch in which they were created (move-only).

impl<T> NodePosition<T> for ListNodePosition<T> {
    type Node = SortedListNode<T>;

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
        ListNodePosition {
            pred: ptr::null_mut(),
            node: ptr::null_mut(),
        }
    }

    fn from_node(node: *mut Self::Node) -> Self {
        ListNodePosition {
            pred: ptr::null_mut(),
            node,
        }
    }

    fn is_valid(&self) -> bool {
        !self.node.is_null()
    }
}

impl<T> ListNodePosition<T> {
    /// Create a new position with both predecessor and node
    pub fn new(pred: NodePtr<T>, node: NodePtr<T>) -> Self {
        ListNodePosition { pred, node }
    }

    /// Get the predecessor pointer (for batch operations)
    pub fn pred(&self) -> NodePtr<T> {
        self.pred
    }

    /// Get the best starting node for a traversal: predecessor if available, otherwise the node.
    pub fn start_node(&self) -> Option<NodePtr<T>> {
        if !self.pred.is_null() {
            Some(self.pred)
        } else {
            self.node()
        }
    }
}

pub struct SortedList<T, G: Guard> {
    pub(crate) head: AtomicPtr<SortedListNode<T>>,
    /// Shared guard instance for deferred destruction.
    /// Its reclamation policy must support every stored payload.
    guard: G,
}

// SAFETY: the list owns its nodes, including retired payloads still held
// by a local guard. Moving the list can move their destruction. Shared
// methods may transfer ownership and expose &T under a pin. AtomicPtr
// alone would impose neither constraint. Guard requires Send + Sync.
unsafe impl<T: Send, G: Guard> Send for SortedList<T, G> {}
unsafe impl<T: Send + Sync, G: Guard> Sync for SortedList<T, G> {}

impl<T, G> SortedList<T, G>
where
    T: Eq + Ord,
    G: Reclaims<T>,
{
    pub fn new() -> Self
    where
        G: Default,
    {
        Self::with_guard(G::default())
    }

    /// Create a new empty sorted list using `guard` for memory reclamation.
    ///
    /// Use this when the guard carries per-instance context (e.g. a
    /// domain-aware guard bound to a specific reclamation domain); every pin,
    /// deferral, and guarded reference of this list goes through it.
    pub fn with_guard(guard: G) -> Self {
        // Create sentinel head node without a value.
        //
        let head_node = Box::into_raw(Box::new(SortedListNode::new_sentinel()));
        SortedList {
            head: AtomicPtr::new(head_node),
            guard,
        }
    }
}

impl<T: Ord, G: Guard> SortedList<T, G> {
    /// Unlinks a marked node from the list, guaranteeing completion before return.
    ///
    /// After marking a node (DELETE or UPDATE), this function snips it out
    /// by CASing pred.next from `marked_node` to `replacement`.
    ///
    /// For DELETE: replacement = marked_node.next.as_ptr() (the successor)
    /// For UPDATE: replacement = new_node (the replacement node)
    ///
    /// Unlike try_unlink, this function loops until the node is confirmed unlinked.
    /// This is REQUIRED for safe epoch-based reclamation - nodes must be fully
    /// unlinked before being deferred for deallocation.
    ///
    /// Returns the predecessor used for the unlink, or the original search hint if a helper won.
    ///
    /// # Safety
    /// - `original_pred` must be the pinned predecessor observed by the original search
    /// - `replacement` must be the untagged successor frozen in `marked_node.next` (possibly null)
    /// - `marked_node` must already be marked (DELETE or UPDATE)
    /// - `start_node`, if `Some`, must be a pinned node from this list that either
    ///   strictly precedes `marked_node` (e.g. a `SplitOrderedHashMap` bucket sentinel
    ///   from which `marked_node` was reached) or is already marked (in which case it
    ///   permanently degrades to `HEAD`).
    /// - The caller must hold a pinned epoch guard; this function traverses and
    ///   CAS-retries against nodes that a concurrent thread may be reclaiming.
    unsafe fn unlink_marked_node(
        &self,
        original_pred: NodePtr<T>,
        marked_node: NodePtr<T>,
        replacement: NodePtr<T>,
        mut start_node: Option<NodePtr<T>>,
    ) -> NodePtr<T> {
        // SAFETY: the caller keeps the original predecessor and target pinned.
        if unsafe { (*original_pred).cas_next(marked_node, replacement) }.is_ok() {
            return original_pred;
        }

        let head = self.head.load(Ordering::Acquire);
        'restart: loop {
            let (mut pred, mut curr) = match start_node {
                Some(hint) => {
                    let hint = MarkedPtr::unmask(hint);
                    if hint.is_null() {
                        start_node = None;
                        // SAFETY: HEAD lives as long as the list and its link is always clean.
                        (head, unsafe { (*head).get_next() })
                    } else {
                        // SAFETY: `hint` is a valid pinned node per contract. If its
                        // link is unmarked, it is live (reachable from HEAD) and
                        // strictly precedes `marked_node`; otherwise its slot is frozen,
                        // so permanently degrade to HEAD.
                        let hint_next = unsafe { (*hint).get_next() };
                        if MarkedPtr::new(hint_next).is_any_marked() {
                            start_node = None;
                            // SAFETY: HEAD lives as long as the list and its link is always clean.
                            (head, unsafe { (*head).get_next() })
                        } else {
                            (hint, hint_next)
                        }
                    }
                }
                None => {
                    // SAFETY: HEAD lives as long as the list and its link is always clean.
                    (head, unsafe { (*head).get_next() })
                }
            };
            while !curr.is_null() && curr != replacement {
                // SAFETY: curr came from a published, untagged link under the caller's pin.
                let next = MarkedPtr::new(unsafe { (*curr).get_next() });
                if next.is_any_marked() {
                    // A clean incoming link can be changed only on a live predecessor.
                    // Help other marked nodes as well, so a stalled remover cannot
                    // leave a frozen predecessor blocking our own unlink.
                    // SAFETY: `pred` is HEAD or a guard-protected node reached via an
                    // untagged link while pinned; `cas_next` is an atomic operation on
                    // its valid `AtomicPtr`.
                    if unsafe { (*pred).cas_next(curr, next.as_ptr()) }.is_err() {
                        continue 'restart;
                    }
                    if curr == marked_node {
                        return pred;
                    }
                } else {
                    pred = curr;
                }
                curr = next.as_ptr();
            }
            // A marked node stays in its original position until unlinked. A
            // traversal from a live predecessor strictly ahead of `marked_node`
            // (a live `start_node` or HEAD) reaching its frozen successor or the
            // end without crossing it therefore establishes that another thread
            // unlinked it. Keep the original hint: the scan may have ended far
            // beyond its key.
            return original_pred;
        }
    }

    // Core operation: Find with cleanup
    // Returns NodeLocation (pred_node, curr_node, next_node)
    //
    // When CAS fails during snipping, we restart from start_node (not HEAD).
    // This maintains compatibility with split-ordered hashmap which provides
    // bucket sentinels as start nodes.
    //
    // A start_node observed marked is permanently degraded to HEAD (see the
    // livelock guard below): its slot is frozen, so a returned pred == start
    // could never be CASed and a marked frozen successor could never be
    // snipped — each retry would reproduce the same state forever.
    //
    // INVARIANT: All returned pointers (pred, curr) are clean (unmasked).
    // Callers may rely on this without additional unmasking.
    //
    // Precondition: the caller must hold a pinned epoch guard for the duration
    // of this call. Without it, concurrent reclamation may free nodes that
    // this traversal is still reading.
    //
    fn node_location_from_internal<Q>(
        &self,
        key: &Q,
        head_node: Option<NodePtr<T>>,
    ) -> NodeLocation<T>
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        // Shadow with a mutable local — once the start hint is observed dead
        // (its slot marked), it stays degraded to HEAD for all remaining retries.
        let mut head_node = head_node;

        'retry: loop {
            let mut pred_node = match head_node {
                Some(start_node) => MarkedPtr::unmask(start_node),
                None => self.head.load(Ordering::Acquire),
            };

            // SAFETY: `pred_node` is either HEAD (loaded with Acquire) or an unmasked
            // caller-provided start_node. Both are valid, allocated nodes. The caller
            // holds a pinned guard, preventing reclamation.
            let mut curr_node = unsafe { (*pred_node).get_next() };

            // LIVELOCK GUARD: a mark on the start hint's own slot means the hint
            // node is logically deleted and its slot is FROZEN (marked slots are
            // terminal: every CAS expects a clean value). The unmask at the loop
            // top would silently erase that fact, after which any help-snip of a
            // marked successor — and any caller CAS against a returned
            // pred == hint — fails forever while each `'retry` reproduces the
            // identical state. Degrade to HEAD permanently instead. The check may race with a
            // concurrent mark, but marking is irreversible, so the very next
            // retry detects it — at most one wasted round. HEAD's slot is never
            // marked (only keyed nodes are marked), so this fires only for
            // caller-provided hints and costs the fast path a single bit test on
            // an already-loaded value.
            if head_node.is_some() && MarkedPtr::new(curr_node).is_any_marked() {
                head_node = None;
                pred_node = self.head.load(Ordering::Acquire);
                // SAFETY: the HEAD sentinel is allocated in `new()` and never
                // deallocated until `Drop`; the caller's pinned guard covers
                // the traversal.
                curr_node = unsafe { (*pred_node).get_next() };
            }

            loop {
                curr_node = MarkedPtr::unmask(curr_node);

                if curr_node.is_null() {
                    debug_assert!(!MarkedPtr::new(pred_node).is_any_marked());
                    return NodeLocation {
                        pred: pred_node,
                        curr: curr_node,
                    };
                }

                // SAFETY: `curr_node` is non-null (checked above) and unmasked.
                // It was reached by following next pointers from a valid node under the guard.
                let next_node = unsafe { (*curr_node).get_next() };
                let next_marked = MarkedPtr::new(next_node);

                if next_marked.is_any_marked() {
                    // Try to physically remove the marked node (DELETE or UPDATE).
                    // For both: snip curr out by pointing pred to curr's successor.
                    // For UPDATE-marked: next_marked.as_ptr() is the replacement node.
                    //
                    // SAFETY: `pred_node` is valid — it started as HEAD or start_node and was
                    // only advanced to unmasked, unmarked nodes during traversal. Guard-protected.
                    let snip = unsafe { (*pred_node).cas_next(curr_node, next_marked.as_ptr()) };

                    if snip.is_err() {
                        // CAS failed - pred_node.next != curr_node
                        // Either someone else snipped, or pred was marked.
                        // Restart from start_node to find a valid path.
                        //
                        continue 'retry;
                    }

                    // Successfully snipped, continue with next node
                    curr_node = next_marked.as_ptr();
                } else {
                    // Node is not marked, check if we found position
                    // SAFETY: `curr_node` is non-null, unmasked, and its next pointer was just
                    // verified unmarked. It is a live node protected by the guard.
                    unsafe {
                        if !(*curr_node).is_sentinel() && (*curr_node).key().borrow() >= key {
                            // Before returning, double-check the node isn't marked.
                            //
                            let recheck = (*curr_node).get_next();
                            if MarkedPtr::new(recheck).is_any_marked() {
                                // Node got marked while we were checking - restart
                                continue 'retry;
                            }
                            debug_assert!(!MarkedPtr::new(pred_node).is_any_marked());
                            debug_assert!(!MarkedPtr::new(curr_node).is_any_marked());
                            return NodeLocation {
                                pred: pred_node,
                                curr: curr_node,
                            };
                        }
                    }

                    pred_node = curr_node;
                    curr_node = next_marked.as_ptr();
                }
            }
        }
    }
}

/// Generic key-lookup helpers using Borrow-based lookups.
///
impl<T: Ord, G: Guard> SortedList<T, G> {
    /// Finds the node whose borrow equals `key` and returns its pointer.
    ///
    /// # Precondition
    ///
    /// The caller **must** hold a pinned epoch guard (a read guard from the collection's stored `guard`) for the
    /// duration of this call.
    pub(crate) fn find_by_internal<Q>(&self, key: &Q) -> Option<NodePtr<T>>
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        let loc = self.node_location_from_internal(key, None);
        if loc.curr.is_null() {
            return None;
        }
        // SAFETY: `loc.curr` is non-null (checked above) and was returned by
        // `node_location_from_internal`, which guarantees it is a valid, unmasked, live node.
        if unsafe { (*loc.curr).key().borrow() == key } {
            Some(loc.curr)
        } else {
            None
        }
    }

    /// Removes the element whose borrow equals `key`.
    /// Returns the removed node pointer if found, None otherwise.
    ///
    /// Core CAS-mark-snip loop for node removal. Returns `(final_pred, curr)`
    /// on success.
    ///
    /// The caller **must** hold a pinned epoch guard (a read guard from the collection's stored `guard`).
    fn remove_internal<Q>(
        &self,
        key: &Q,
        start_node: Option<NodePtr<T>>,
    ) -> Option<(NodePtr<T>, NodePtr<T>)>
    where
        T: Borrow<Q>,
        Q: Ord,
    {
        loop {
            let location = self.node_location_from_internal(key, start_node);
            let (pred, curr) = (location.pred, location.curr);
            debug_assert!(!MarkedPtr::new(pred).is_any_marked());

            if curr.is_null() {
                return None;
            }

            // SAFETY: `curr` is non-null (checked above), returned by `node_location_from_internal`
            // which guarantees it is valid, unmasked, and live. The caller holds a guard.
            unsafe {
                if (*curr).key().borrow() != key {
                    return None;
                }

                let curr_next = (*curr).get_next();
                let curr_next_marked = MarkedPtr::new(curr_next);

                // If DELETE-marked, already deleted. If UPDATE-marked, retry
                // to find the replacement node.
                if curr_next_marked.is_any_marked() {
                    if curr_next_marked.is_delete_marked() {
                        return None;
                    }
                    continue;
                }

                // Try to mark for deletion.
                let marked = curr_next_marked.with_mark(true);
                if (*curr).cas_next_weak(curr_next, marked.as_raw()).is_err() {
                    continue;
                }

                // Successfully marked — unlink before return (required for epoch reclamation).
                let successor = curr_next_marked.as_ptr();
                let final_pred = self.unlink_marked_node(pred, curr, successor, start_node);
                return Some((final_pred, curr));
            }
        }
    }
}

/// Wrap a freshly allocated, unpublished `SortedListNode` in the shared
/// [`UnpublishedNode`] guard (frees on unwind; relinquish at the publishing CAS). The
/// node is `Box`-allocated, so its deallocator is `CollectionNode::dealloc_ptr`.
#[inline]
fn unpublished_node<T>(node: SortedListNode<T>) -> UnpublishedNode<SortedListNode<T>> {
    // SAFETY: `Box::into_raw` yields the sole owning pointer to a fresh, unpublished
    // node, and `dealloc_ptr` (a `Box::from_raw` drop) is its matching deallocator.
    unsafe {
        UnpublishedNode::new(
            Box::into_raw(Box::new(node)),
            <SortedListNode<T> as CollectionNode<T>>::dealloc_ptr,
        )
    }
}

impl<T: Ord, G: Guard> SortedList<T, G> {
    /// Returns the inserted position or the node containing the duplicate.
    ///
    /// # Safety
    /// Hold this list's pin through the last use of the returned pointers.
    /// A hint must be a protected node from this list at or before the key.
    unsafe fn insert_or_find(
        &self,
        key: T,
        start_node: Option<NodePtr<T>>,
    ) -> Result<ListNodePosition<T>, NodePtr<T>> {
        // RAII-owned until published: a panic in a user `Eq`/`Ord` comparison below
        // (position search / duplicate checks) frees the node instead of leaking it.
        // Returning an existing node also drops the unpublished allocation.
        let new = unpublished_node(SortedListNode::new(key));

        loop {
            // SAFETY: `new` owns a live, exclusively-owned (unpublished) node.
            let key = unsafe { (*new.as_ptr()).key() };

            // Check if start_node itself has the same key (duplicate check for hint-based insert).
            // This prevents inserting duplicates when the hint node IS the duplicate.
            //
            // LINEARIZABILITY: only a LIVE hint (slot unmarked) proves a duplicate.
            // A DELETE-marked hint is logically deleted — its key may be absent for
            // this entire call, so concluding "duplicate" from it alone would not be
            // linearizable. Keys are immutable, so observing the slot unmarked plus
            // key equality yields one instant at which the key was present. Any
            // marked hint (DELETE or UPDATE) falls through to the traversal below,
            // which handles every case (for UPDATE it finds the live same-key
            // replacement and still reports the duplicate).
            if let Some(hint) = start_node {
                let hint = MarkedPtr::unmask(hint);
                // SAFETY: `hint` is an unmasked, non-null pointer from the caller's position.
                // The caller holds a guard, ensuring the node remains valid.
                unsafe {
                    if !(*hint).is_sentinel()
                        && !MarkedPtr::new((*hint).get_next()).is_any_marked()
                        && (*hint).key() == key
                    {
                        return Err(hint);
                    }
                }
            }

            let loc = self.node_location_from_internal(key, start_node);
            let (pred, curr) = (loc.pred, loc.curr);
            debug_assert!(!MarkedPtr::new(pred).is_any_marked());

            // Check for duplicate.
            //
            if !curr.is_null() {
                // SAFETY: `curr` is non-null (checked above) and was returned by
                // `node_location_from_internal` — a valid, unmasked, live node under the guard.
                unsafe {
                    if (*curr).key() == key {
                        return Err(curr);
                    }
                }
            }

            // Relaxed: node is unpublished; the CAS below provides Release.
            // SAFETY: `new` owns the node exclusively (not yet published). Writing to
            // it is safe because no other thread can observe it.
            unsafe {
                (*new.as_ptr()).set_next_relaxed(curr);
            }

            // Try to link new node
            // SAFETY: `pred` is valid — returned by `node_location_from_internal` as an unmasked,
            // live node. The guard prevents reclamation during the CAS.
            let result = unsafe { (*pred).cas_next_weak(curr, new.as_ptr()) };

            if result.is_ok() {
                // Published: relinquish ownership so the guard does not free the now-live node.
                let new_node = new.publish();
                // Return position with predecessor for O(1) batch operations
                return Ok(ListNodePosition::new(pred, new_node));
            }
            // CAS failed, retry (guard still owns the unpublished node)
        }
    }
}

impl<T: Ord, G: Guard> SortedCollectionInternal<T> for SortedList<T, G> {
    type Guard = G;
    type Node = SortedListNode<T>;
    type NodePosition = ListNodePosition<T>;

    fn guard(&self) -> &G {
        &self.guard
    }

    unsafe fn insert_from_internal(
        &self,
        key: T,
        position: Option<&Self::NodePosition>,
    ) -> Option<Self::NodePosition> {
        // SAFETY: the caller supplies a pinned search position.
        unsafe { self.insert_or_find(key, position.and_then(ListNodePosition::start_node)) }.ok()
    }

    /// Removes a node starting from a position and return position if it existed.
    ///
    unsafe fn remove_from_internal(
        &self,
        position: Option<&Self::NodePosition>,
        key: &T,
    ) -> Option<Self::NodePosition> {
        let start_node = position.and_then(|pos| pos.start_node());
        let (pred, curr) = self.remove_internal(key, start_node)?;
        // SAFETY: `remove_internal` does not return until `curr` is physically
        // unreachable. This backend therefore owns its one retirement call;
        // the caller's pin keeps the returned position readable.
        unsafe {
            self.guard
                .defer_destroy(curr, <Self::Node as CollectionNode<T>>::dealloc_ptr);
        }
        Some(ListNodePosition::new(pred, curr))
    }

    unsafe fn find_from_internal(
        &self,
        position: Option<&Self::NodePosition>,
        key: &T,
        is_match: bool,
    ) -> Option<Self::NodePosition> {
        let start_node = position.and_then(|pos| pos.start_node());

        let location = self.node_location_from_internal(key, start_node);
        debug_assert!(!MarkedPtr::new(location.pred).is_any_marked());

        if location.curr.is_null() {
            return None;
        }

        let node = location.curr;

        // Check the key (no sentinel check needed).
        //
        if is_match {
            // SAFETY: `node` is non-null (checked above) and was returned by
            // `node_location_from_internal` — a valid, unmasked, live node under the guard.
            if unsafe { (*node).key().borrow() == key } {
                return Some(ListNodePosition::new(location.pred, node));
            } else {
                return None;
            }
        }

        Some(ListNodePosition::new(location.pred, location.pred))
    }

    /// Apply a function to the given node's value.
    ///
    /// If we have a pointer to a node, use it directly - no need to follow UPDATE marks.
    /// UPDATE-mark following is only needed during traversal to find a node by key.
    ///
    /// # Precondition
    ///
    /// The caller must hold a pinned epoch guard. `node` is a raw pointer obtained
    /// from a prior traversal; without a guard it may be freed by the time this
    /// function dereferences it.
    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&T) -> R,
    {
        let curr = MarkedPtr::unmask(node);

        if curr.is_null() {
            return None;
        }

        // SAFETY: `curr` is non-null (checked above) and unmasked. The caller holds a
        // pinned guard (per precondition), so the node cannot be reclaimed. The
        // shared reference is valid because we only read and no mutable alias exists.
        unsafe {
            let node_ref = &*curr;

            if node_ref.is_sentinel() {
                return None;
            }

            Some(f(node_ref.key()))
        }
    }

    /// # Precondition
    ///
    /// The caller must hold a pinned epoch guard for the duration of this call.
    unsafe fn first_node_internal(&self) -> Option<*mut Self::Node> {
        // SAFETY: the permanent head sentinel is valid until exclusive drop.
        let head = unsafe { &*self.head.load(Ordering::Acquire) };
        let mut first = head.get_next();
        while !first.is_null() {
            // SAFETY: the caller's pin protects nodes loaded from HEAD.
            let next = MarkedPtr::new(unsafe { (*first).get_next() });
            if !next.is_any_marked() {
                return Some(first);
            }
            // Validate HEAD before skipping a marked node. A concurrent insert
            // may have installed a new first element ahead of this one.
            first = match head.cas_next(first, next.as_ptr()) {
                Ok(_) => next.as_ptr(),
                Err(current_first) => current_first,
            };
        }
        None
    }

    /// # Precondition
    ///
    /// The caller must hold a pinned epoch guard for the duration of this call.
    unsafe fn next_node_internal(&self, node: *mut Self::Node) -> Option<*mut Self::Node> {
        if node.is_null() {
            return None;
        }

        let node = MarkedPtr::unmask(node);

        // SAFETY: `node` is non-null (checked above) and unmasked. The caller holds a pinned
        // guard (per precondition), and all nodes reached via next pointers are protected
        // from reclamation. No mutable aliases exist — we only read through shared references.
        unsafe {
            // Key just yielded for `node`. A forward-insertion UPDATE links `node`'s NEW
            // same-key replacement immediately after it and UPDATE-marks `node`; returning
            // that replacement would yield the key TWICE. Keys are unique, so any
            // node reached here whose key equals `node`'s is a transient UPDATE replacement —
            // skip it (this also covers update-during-update chains). The genuine successor has
            // a strictly greater key. (Point reads are unaffected; only forward iteration must
            // distinguish "my replacement" from "my successor".)
            // The HEAD sentinel carries NO key — reading it panics. It is a
            // legitimate input: `find_from_internal(.., is_match = false)` returns the
            // PREDECESSOR position, which is HEAD whenever the search key precedes every
            // element (the `range(start..)` below-minimum shape). Nothing was yielded
            // for it, so there is no same-key replacement to skip.
            let node_key = if (*node).is_sentinel() {
                None
            } else {
                Some((*node).key())
            };
            let mut curr = (*node).get_next();

            while !curr.is_null() {
                curr = MarkedPtr::unmask(curr);

                if curr.is_null() {
                    return None;
                }

                // Return `curr` only if it is live (its own `next` unmarked) AND its key
                // differs from the one just yielded. Otherwise skip: DELETE/UPDATE-marked
                // nodes, and same-key replacements of `node`.
                let next_marked = MarkedPtr::new((*curr).get_next());
                if !next_marked.is_any_marked() && node_key.is_none_or(|k| (*curr).key() != k) {
                    return Some(curr);
                }

                curr = next_marked.as_ptr();
            }
        }

        None
    }

    /// Update a value by replacing the node atomically using UPDATE_MARK.
    ///
    /// This approach keeps the key always available during updates:
    /// - Readers encountering an UPDATE-marked node follow curr.next to the new node
    /// - The key is never "unavailable" - readers always find either old or new value
    ///
    /// Algorithm (Forward Insertion - no backlinks needed):
    /// 1. Find pred and curr where curr.key == key
    /// 2. Create new_node with new_value
    /// 3. Set new_node.next = curr.next (the successor)
    /// 4. CAS curr.next: succ -> (new_node | UPDATE_MARK) [LINEARIZATION POINT]
    ///    - This atomically inserts new_node AND marks curr as updated
    /// 5. CAS pred.next: curr -> new_node (snip curr out)
    /// 6. Return position of new_node
    ///
    /// Key insight: Forward insertion - new_node is inserted right after curr.
    /// The UPDATE-marked curr.next points directly to new_node. No backlinks needed.
    /// Readers seeing UPDATE-marked curr just follow curr.next to find new_node.
    ///
    unsafe fn update_internal(
        &self,
        position: Option<&Self::NodePosition>,
        new_value: T,
    ) -> Option<Self::NodePosition> {
        // RAII-owned until published: a panic in a user `Eq`/`Ord` comparison (the
        // position search / key match below) frees the node instead of leaking it.
        // The not-found / key-mismatch `return None` paths drop it too.
        let new = unpublished_node(SortedListNode::new(new_value));

        // Use the new node's key for lookups
        // SAFETY: `new` owns a live, exclusively-owned (unpublished) node.
        let key = unsafe { (*new.as_ptr()).key() };

        loop {
            let start_node = position.and_then(|pos| pos.start_node());

            let location = self.node_location_from_internal(key, start_node);
            let (pred, curr) = (location.pred, location.curr);
            debug_assert!(!MarkedPtr::new(pred).is_any_marked());

            // Key not found
            if curr.is_null() {
                return None; // `new` drops, freeing the unpublished node.
            }

            // SAFETY: `curr` is non-null (checked above), returned by `node_location_from_internal`
            // as a valid, unmasked, live node. `new` owns its node exclusively (unpublished).
            // The caller holds a guard, preventing reclamation of traversed nodes.
            unsafe {
                // Verify key matches
                if (*curr).key() != key {
                    return None; // `new` drops, freeing the unpublished node.
                }

                // Get curr's next pointer (the successor)
                let curr_next = (*curr).get_next();
                let curr_next_marked = MarkedPtr::new(curr_next);

                // If curr is already DELETE-marked, someone else is deleting it
                if curr_next_marked.is_delete_marked() {
                    continue; // Retry - will find a different node or none
                }

                // If curr is already UPDATE-marked, another update is in progress
                // In forward insertion approach, curr.next already points to new value
                if curr_next_marked.is_update_marked() {
                    continue; // Retry - the key might be gone or we'll find the new node
                }

                // Relaxed: node is unpublished; the CAS below provides Release.
                let succ = curr_next_marked.as_ptr();
                (*new.as_ptr()).set_next_relaxed(succ);

                // LINEARIZATION POINT: CAS curr.next from succ to (new_node | UPDATE_MARK)
                // This atomically:
                // 1. Inserts new_node right after curr (curr -> new_node -> succ)
                // 2. Marks curr as UPDATE-marked
                // Readers finding UPDATE-marked curr will follow curr.next to find new_node
                let update_marked_new_node =
                    MarkedPtr::new(new.as_ptr()).with_update_mark(true).as_raw();
                let mark_result = (*curr).cas_next_weak(curr_next, update_marked_new_node);

                if mark_result.is_err() {
                    // Someone modified curr.next, retry
                    continue;
                }

                // Successfully UPDATE-marked with new_node inserted! Published — so
                // relinquish ownership; the node is now the list's.
                // The UPDATE is logically complete (linearization point was the CAS above).
                let new_node = new.publish();
                // Now unlink curr - this MUST complete before return.
                // Required for safe epoch-based reclamation.
                let final_pred = self.unlink_marked_node(pred, curr, new_node, start_node);
                // RETIREMENT (internal, per the trait contract): `unlink_marked_node`
                // loops until `curr` is confirmed unreachable from HEAD, so deferring
                // its destruction here is epoch-safe. Callers never retire.
                self.guard
                    .defer_destroy(curr, <Self::Node as CollectionNode<T>>::dealloc_ptr);
                return Some(ListNodePosition::new(final_pred, new_node));
            }
        }
    }
}

impl<T, G> SortedCollection<T> for SortedList<T, G>
where
    T: Eq + Ord,
    G: Guard,
{
    /// Advances from the last inserted or existing node. Without concurrent
    /// mutation, a batch of `m` items crossing `n` existing nodes takes O(m + n).
    fn insert_batch<I: OrderedIterator<Item = T>>(&self, iter: I) -> usize {
        let _guard = self.guard.pin();
        let mut count = 0;
        let mut hint = None;
        for key in iter {
            // SAFETY: the pin spans the batch. Ordered input makes the previous
            // key a valid starting point; traversal restarts if its node was deleted.
            hint = Some(match unsafe { self.insert_or_find(key, hint) } {
                Ok(inserted) => {
                    count += 1;
                    inserted.node_ptr()
                }
                Err(existing) => existing,
            });
        }
        count
    }
}

// ============================================================================
// MapNode<K, V> impl
// ============================================================================

impl<K: Eq, V> MapNode<K, V> for SortedListNode<Pair<K, V>> {
    #[inline]
    fn key(&self) -> &K {
        &CollectionNode::key(self).key
    }

    #[inline]
    fn value(&self) -> Option<&V> {
        Some(&CollectionNode::key(self).value)
    }
}

// ============================================================================
// MapCollection<K, V> impl
// ============================================================================

impl<K, V, G: Guard> MapCollectionInternal<K, V> for SortedList<Pair<K, V>, G>
where
    K: Eq + Ord,
{
    type Guard = G;
    type Node = SortedListNode<Pair<K, V>>;

    fn guard(&self) -> &G {
        &self.guard
    }

    unsafe fn insert_internal(&self, key: K, value: V) -> Option<*mut Self::Node> {
        // SAFETY: guard pinned by caller (MapCollection::insert).
        let pos = unsafe {
            SortedCollectionInternal::insert_from_internal(self, Pair::new(key, value), None)
        };
        pos.map(|p| p.node_ptr())
    }

    unsafe fn remove_internal(&self, key: &K) -> Option<*mut Self::Node> {
        let (_, curr) = SortedList::remove_internal(self, key, None)?;
        // SAFETY: the inner removal confirmed that `curr` is unreachable. The
        // map backend owns retirement; the caller only reads under its pin.
        unsafe {
            self.guard.defer_destroy(
                curr,
                <Self::Node as CollectionNode<Pair<K, V>>>::dealloc_ptr,
            );
        }
        Some(curr)
    }

    unsafe fn find_internal(&self, key: &K) -> Option<*mut Self::Node> {
        self.find_by_internal(key)
    }

    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R,
    {
        let curr = MarkedPtr::unmask(node);
        if curr.is_null() {
            return None;
        }
        // SAFETY: `curr` is non-null (checked above) and unmasked. The caller holds a pinned
        // guard, so the node cannot be reclaimed. We only take a shared reference.
        unsafe {
            let node_ref = &*curr;
            if node_ref.is_sentinel() {
                return None;
            }
            let pair = CollectionNode::key(node_ref);
            Some(f(&pair.key, &pair.value))
        }
    }

    unsafe fn len_internal(&self) -> usize {
        // Walk the list counting live nodes. A node is live if its own next
        // pointer is unmarked (not DELETE-marked or UPDATE-marked).
        let mut count = 0;
        let head = self.head.load(Ordering::Acquire);
        // SAFETY: `head` is the HEAD sentinel, allocated in `new()` and valid until `Drop`.
        let mut curr = unsafe { MarkedPtr::new((*head).get_next()).as_ptr() };
        while !curr.is_null() {
            // SAFETY: `curr` is non-null (loop condition) and was reached by following next
            // pointers from the valid HEAD sentinel. The guard prevents reclamation.
            unsafe {
                let curr_next = MarkedPtr::new((*curr).get_next());
                if !curr_next.is_any_marked() {
                    count += 1;
                }
                curr = curr_next.as_ptr();
            }
        }
        count
    }

    unsafe fn update_internal(&self, key: K, value: V) -> bool {
        // SAFETY: guard pinned by caller (MapCollection::update). The replaced node is
        // unlinked AND retired internally by the node-replacement update.
        unsafe {
            SortedCollectionInternal::update_internal(self, None, Pair::new(key, value)).is_some()
        }
    }
}

impl<K, V, G: Guard> MapCollection<K, V> for SortedList<Pair<K, V>, G>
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

    fn remove(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        let _guard = self.guard.pin();
        // SAFETY: guard pinned above. `remove_internal` owns retirement and the
        // returned node remains valid under this pin.
        let node = unsafe { MapCollectionInternal::remove_internal(self, key) }?;
        // SAFETY: `node` came from this collection and remains guard-protected.
        unsafe { MapCollectionInternal::apply_on_internal(self, node, |_, value| value.clone()) }
    }

    fn update(&self, key: K, value: V) -> bool {
        facade::update::<Self, K, V>(self, key, value)
    }

    fn is_empty(&self) -> bool {
        let _guard = self.guard.pin();
        // SAFETY: guard pinned above for the duration of this call.
        unsafe { self.first_node_internal() }.is_none()
    }

    fn len(&self) -> usize {
        facade::len::<Self, K, V>(self)
    }
}

impl<T, G> Default for SortedList<T, G>
where
    T: Eq + Ord,
    G: Reclaims<T> + Default,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<T, G: Guard> Drop for SortedList<T, G> {
    fn drop(&mut self) {
        // Clean up all nodes including sentinel.
        //
        let mut curr = self.head.load(Ordering::Acquire);

        while !curr.is_null() {
            // SAFETY: `curr` is non-null (loop condition). During `drop(&mut self)` we have
            // exclusive access (&mut self), so no concurrent readers exist. Each node was
            // allocated via `Box::into_raw` and we have ownership to deallocate it.
            unsafe {
                let next_raw = (*curr).get_next();
                let next_marked = MarkedPtr::new(next_raw);

                // Check invariant: no DELETE-marked nodes should exist at drop time.
                // DELETE-marked nodes indicate incomplete physical unlinking.
                // UPDATE-marked nodes are allowed as they'll be cleaned up normally.
                if next_marked.is_delete_marked() && !(*curr).is_sentinel() {
                    panic!(
                        "INVARIANT VIOLATION: Found DELETE-marked node at drop time!\n\
                         DELETE-marked nodes should have been physically unlinked before drop."
                    );
                }

                let next = next_marked.as_ptr();
                CollectionNode::dealloc_ptr(curr);

                curr = next;
            }
        }
    }
}

// ============================================================================
// Tests - Unique to SortedList
// ============================================================================
// Note: Common tests are in tests/deferred_collection_tests.rs

#[cfg(test)]
mod tests {
    use crate::guard::DeferredGuard;

    use super::*;
    use std::sync::Arc;
    use std::thread;

    // Positions must be move-only to prevent stale pointer reuse across guard epochs.
    static_assertions::assert_not_impl_any!(ListNodePosition<i32>: Copy, Clone);

    #[test]
    fn ordered_batch_advances_past_existing_keys() {
        use crate::data_structures::ordered_iterator::Ordered;
        use std::sync::atomic::AtomicUsize;

        static COMPARISONS: AtomicUsize = AtomicUsize::new(0);

        #[derive(Clone, PartialEq, Eq)]
        struct Key(usize);

        impl Ord for Key {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                COMPARISONS.fetch_add(1, Ordering::Relaxed);
                self.0.cmp(&other.0)
            }
        }

        impl PartialOrd for Key {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        for n in [1_000, 2_000] {
            let list = SortedList::<Key, DeferredGuard>::new();
            assert_eq!(
                list.insert_batch(Ordered::new((0..n).step_by(2).map(Key))),
                n / 2
            );
            for expected_insertions in [n / 2, 0] {
                COMPARISONS.store(0, Ordering::Relaxed);
                assert_eq!(
                    list.insert_batch(Ordered::new((0..n).map(Key))),
                    expected_insertions
                );
                let comparisons = COMPARISONS.load(Ordering::Relaxed);
                assert!(
                    comparisons <= 4 * n,
                    "{comparisons} ordering comparisons for {n} keys"
                );
                assert!(list.iter().map(|key| key.0).eq(0..n));
            }
        }
    }

    /// Key type that counts live instances and panics in its comparators on demand.
    /// Lets a leak test prove that a freshly allocated, unpublished node is freed
    /// (its payload dropped, count balanced) when a user `Eq`/`Ord` unwinds.
    struct PanickingKey(i32);
    impl PanickingKey {
        fn new(v: i32) -> Self {
            LIVE_KEYS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            PanickingKey(v)
        }
    }
    impl Drop for PanickingKey {
        fn drop(&mut self) {
            LIVE_KEYS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl PartialEq for PanickingKey {
        fn eq(&self, o: &Self) -> bool {
            assert!(
                !PANIC_ARMED.load(std::sync::atomic::Ordering::SeqCst),
                "boom (Eq)"
            );
            self.0 == o.0
        }
    }
    impl Eq for PanickingKey {}
    impl PartialOrd for PanickingKey {
        fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(o))
        }
    }
    impl Ord for PanickingKey {
        fn cmp(&self, o: &Self) -> std::cmp::Ordering {
            assert!(
                !PANIC_ARMED.load(std::sync::atomic::Ordering::SeqCst),
                "boom (Ord)"
            );
            self.0.cmp(&o.0)
        }
    }
    static LIVE_KEYS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    static PANIC_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    #[test]
    fn unlink_recovery_ignores_changed_key_order() {
        use std::cell::Cell;

        let list = SortedList::<Cell<i32>, DeferredGuard>::new();
        assert!(list.insert(Cell::new(20)));
        SortedCollectionInternal::guard(&list).pin();
        let original = list.node_location_from_internal(&Cell::new(20), None);
        assert!(list.insert(Cell::new(10)));
        let inserted = list.find(&Cell::new(10)).unwrap();
        inserted.set(30);

        // Model the remover after a second insertion invalidated its predecessor.
        // SAFETY: this single-threaded test owns the list; DeferredGuard keeps both
        // nodes alive. The target is the tail and we install its real delete mark.
        unsafe {
            let target = &*original.curr;
            let end = ptr::null_mut();
            let marked_end = MarkedPtr::new(end).with_mark(true).as_raw();
            target.cas_next(end, marked_end).unwrap();
            list.unlink_marked_node(original.pred, original.curr, end, None);

            let first = (*original.pred).get_next();
            let detached = (*first).get_next().is_null();
            if detached {
                CollectionNode::dealloc_ptr(original.curr);
            } else {
                // Restore ownership to the list before reporting a regression.
                target.cas_next(marked_end, end).unwrap();
            }
            assert!(detached, "the changed key hid a still-linked target");
        }
    }

    #[test]
    fn unlink_recovery_uses_live_start_node_and_degrades_when_marked() {
        // Regression test: `unlink_marked_node` must restart from a live
        // `start_node` (e.g. a SplitOrderedHashMap bucket sentinel) rather than
        // rescanning from global HEAD, and fall back to HEAD only if `start_node`
        // itself is marked.
        let list = SortedList::<i32, DeferredGuard>::new();
        for k in [10, 50, 60, 70, 80] {
            assert!(list.insert(k));
        }

        SortedCollectionInternal::guard(&list).pin();
        // SAFETY: single-threaded test; DeferredGuard defers all frees until drop.
        unsafe {
            // Locate `start_50` and `decoy_loc` first (before marking decoy 10,
            // since a `None`-hint search from HEAD snips marked nodes).
            let decoy_loc = list.node_location_from_internal(&10, None);
            let start_50 = list.node_location_from_internal(&50, None).curr;

            // Leave a marked decoy node right after HEAD (key 10): any scan from
            // global HEAD will cross and help-snip it.
            let decoy_next = (*decoy_loc.curr).get_next();
            (*decoy_loc.curr)
                .cas_next(
                    decoy_next,
                    MarkedPtr::new(decoy_next).with_mark(true).as_raw(),
                )
                .expect("mark decoy 10");

            // Locate 60 from `start_50` (does not touch HEAD / decoy 10).
            let loc_60 = list.node_location_from_internal(&60, Some(start_50));
            assert_eq!(*(*loc_60.curr).key(), 60);

            // Invalidate `loc_60.pred` (50) by inserting 55 between 50 and 60, so
            // `unlink_marked_node`'s fast-path CAS fails and enters recovery.
            assert!(
                list.insert_from_internal(55, Some(&ListNodePosition::from_node(start_50)))
                    .is_some()
            );

            // Precondition: decoy 10 is still linked at HEAD.next.
            let head = list.head.load(Ordering::Acquire);
            assert_eq!((*head).get_next(), decoy_loc.curr);

            // Verify `target` is genuinely unreachable from HEAD by pointer identity
            // before manually freeing it, so any unlink regression fails with an
            // assertion instead of causing a use-after-free during list teardown.
            let assert_unlinked =
                |head: *mut SortedListNode<i32>, target: *mut SortedListNode<i32>, label: &str| {
                    let mut cur = MarkedPtr::unmask((*head).get_next());
                    while !cur.is_null() {
                        assert!(
                            !std::ptr::eq(cur, target),
                            "{label} is still reachable from HEAD after unlink_marked_node"
                        );
                        cur = MarkedPtr::unmask((*cur).get_next());
                    }
                };

            // Mark 60 and recover using `start_node = Some(start_50)`.
            let succ_60 = (*loc_60.curr).get_next();
            (*loc_60.curr)
                .cas_next(succ_60, MarkedPtr::new(succ_60).with_mark(true).as_raw())
                .expect("mark 60");
            list.unlink_marked_node(loc_60.pred, loc_60.curr, succ_60, Some(start_50));
            assert_unlinked(head, loc_60.curr, "node 60");
            CollectionNode::dealloc_ptr(loc_60.curr);

            // Decoy 10 at HEAD.next must be UNTOUCHED (proving recovery started
            // at `start_50`, NOT global HEAD).
            assert_eq!(
                (*head).get_next(),
                decoy_loc.curr,
                "live start_node recovery must not rescan from global HEAD"
            );

            // Now test the marked-start degradation: mark `start_50` and invalidate
            // `loc_70.pred` (insert 65 from `start_50`), then recover 70 with `Some(start_50)`.
            let loc_70 = list.node_location_from_internal(&70, Some(start_50));
            assert_eq!(*(*loc_70.curr).key(), 70);
            assert!(
                list.insert_from_internal(65, Some(&ListNodePosition::from_node(start_50)))
                    .is_some()
            );
            let next_50 = (*start_50).get_next();
            (*start_50)
                .cas_next(next_50, MarkedPtr::new(next_50).with_mark(true).as_raw())
                .expect("mark start_50");
            let succ_70 = (*loc_70.curr).get_next();
            (*loc_70.curr)
                .cas_next(succ_70, MarkedPtr::new(succ_70).with_mark(true).as_raw())
                .expect("mark 70");

            list.unlink_marked_node(loc_70.pred, loc_70.curr, succ_70, Some(start_50));
            assert_unlinked(head, loc_70.curr, "node 70");
            CollectionNode::dealloc_ptr(loc_70.curr);

            // Degrading to HEAD must have unlinked 70 and snipped both marked
            // nodes (decoy 10 and start_50) along the way.
            assert_ne!((*head).get_next(), decoy_loc.curr);
            assert_unlinked(head, decoy_loc.curr, "decoy 10");
            assert_unlinked(head, start_50, "start_50");
            CollectionNode::dealloc_ptr(decoy_loc.curr);
            CollectionNode::dealloc_ptr(start_50);
            assert_eq!(list.to_vec(), vec![55, 65, 80]);
        }
    }

    #[test]
    fn is_empty_during_front_replacement() {
        use std::sync::Barrier;

        let list = SortedList::<i32, DeferredGuard>::new();
        assert!(list.insert(20));
        let start = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..20_000 {
                    assert!(list.insert(10));
                    assert!(list.delete(&20));
                    assert!(list.insert(20));
                    assert!(list.delete(&10));
                }
            });
            start.wait();
            for _ in 0..80_000 {
                assert!(!list.is_empty());
            }
        });
    }

    #[test]
    fn test_insert_no_leak_when_comparator_panics() {
        // Leak-on-panic regression: `insert` allocates the node, then runs user `Eq`/`Ord`
        // during the position search. A panic there must FREE the unpublished node
        // (the `UnpublishedNode` guard frees on unwind), not leak it. A balanced
        // live count proves no leak. The comparator is disarmed before the list drops
        // so teardown does not re-panic.
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::atomic::Ordering::SeqCst;

        {
            let list: SortedList<PanickingKey, DeferredGuard> = SortedList::new();
            assert!(list.insert(PanickingKey::new(1))); // seed so the search actually compares
            let before = LIVE_KEYS.load(SeqCst);

            PANIC_ARMED.store(true, SeqCst);
            let r = catch_unwind(AssertUnwindSafe(|| list.insert(PanickingKey::new(2))));
            PANIC_ARMED.store(false, SeqCst);

            assert!(r.is_err(), "the comparator should have panicked");
            assert_eq!(
                LIVE_KEYS.load(SeqCst),
                before,
                "insert leaked the unpublished node when the comparator panicked"
            );
        } // list drops here (disarmed) — frees the seeded node

        assert_eq!(
            LIVE_KEYS.load(SeqCst),
            0,
            "list drop should free every node"
        );
    }

    #[test]
    fn test_range_start_below_minimum_does_not_panic() {
        // Below-minimum-range regression: `range(start..)` with `start` below the minimum
        // element makes `find_from_internal(.., is_match = false)` return the
        // HEAD-sentinel predecessor position; `next_node_internal` then read its
        // (absent) key for the same-key-replacement skip and panicked.
        let list: SortedList<i32, DeferredGuard> = SortedList::new();
        list.insert(10);
        list.insert(20);
        let v: Vec<i32> = list.range(5..15).map(|x| *x).collect();
        assert_eq!(v, vec![10]);
        let all: Vec<i32> = list.range(0..).map(|x| *x).collect();
        assert_eq!(all, vec![10, 20]);
    }

    #[test]
    fn test_recovery_from_marked_start() {
        let list: SortedList<i32, DeferredGuard> = SortedList::new();

        // Insert nodes 0..100
        for i in 0..100 {
            list.insert(i);
        }

        // Get a pointer to node 50
        // DeferredGuard's token is (), but use the list's stored instance.
        SortedCollectionInternal::guard(&list).pin();
        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        let node_50 = unsafe { list.find_from_internal(None, &50, true) }.unwrap();

        // Mark node 50 for deletion. The backend owns deferred retirement.
        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        let deleted_node = unsafe { list.remove_from_internal(None, &50) };
        assert!(deleted_node.is_some());

        // Now try to search starting from the marked node 50
        // Should restart from start_node and find node 60
        let location = list.node_location_from_internal(&60, Some(node_50.node_ptr()));

        // Should successfully find node 60
        assert!(!location.curr.is_null());
        // SAFETY: `location.curr` is non-null (asserted above) and returned by
        // `node_location_from_internal`. The guard is held and the list is alive.
        // The removed node remains valid because DeferredGuard retains it until
        // collection drop; the test must not deallocate it manually.
        unsafe {
            assert_eq!(*(*location.curr).key(), 60);
        }

        println!("Successfully recovered from marked starting node");
    }

    #[test]
    fn test_marked_pointer_as_start_node() {
        let list: SortedList<i32, DeferredGuard> = SortedList::new();

        // Insert nodes
        for i in 0..100 {
            list.insert(i);
        }

        // Get pointer to node 50
        // DeferredGuard's token is (), but use the list's stored instance.
        SortedCollectionInternal::guard(&list).pin();
        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        let node_50 = unsafe { list.find_from_internal(None, &50, true) }.unwrap();

        // Mark node 50 for deletion. The backend owns deferred retirement.
        // SAFETY: test uses DeferredGuard — all frees deferred to collection drop; single-threaded.
        let deleted_node = unsafe { list.remove_from_internal(None, &50) };
        assert!(deleted_node.is_some());

        // The node_50 pointer might now be marked (or point to marked node)
        // This should NOT crash - the code should unmask before dereferencing
        let location = list.node_location_from_internal(&60, Some(node_50.node_ptr()));

        // Should successfully find node 60
        assert!(!location.curr.is_null());
        // SAFETY: `location.curr` is non-null (asserted above) and returned by
        // `node_location_from_internal`. The guard is held and the list is alive.
        // The removed node remains valid because DeferredGuard retains it until
        // collection drop; the test must not deallocate it manually.
        unsafe {
            assert_eq!(*(*location.curr).key(), 60);
        }

        println!("Successfully handled marked pointer as start_node");
    }

    /// Run a potentially livelocking regression test on a worker thread with a
    /// bounded deadline so a regression fails fast instead of hanging the test
    /// runner (without joining a stalled worker on timeout).
    fn run_bounded_livelock_test<F: FnOnce() + Send + 'static>(name: &str, f: F) {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => handle.join().expect("regression worker panicked"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("{name} timed out after 5s (livelock regression)");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Worker panicked before sending; join to surface the panic message.
                handle.join().expect("regression worker panicked");
            }
        }
    }

    #[test]
    fn test_find_does_not_livelock_on_marked_start_with_marked_successor() {
        // Frozen-start livelock regression (starfish-core.77, traversal shape):
        // a traversal starting from a DELETE-marked hint whose frozen successor
        // is ALSO marked used to retry forever — the help-snip CASes against the
        // hint's frozen slot (which can never succeed because marked slots are
        // terminal), and every `'retry` reproduced the identical state. The fix
        // degrades a marked start to HEAD. Before the fix this test hangs.
        run_bounded_livelock_test(
            "test_find_does_not_livelock_on_marked_start_with_marked_successor",
            || {
                let list: SortedList<i32, DeferredGuard> = SortedList::new();
                for i in [10, 20, 30, 40] {
                    list.insert(i);
                }

                SortedCollectionInternal::guard(&list).pin();
                // SAFETY: test uses DeferredGuard — all frees deferred to collection drop;
                // single-threaded.
                let node_10 = unsafe { list.find_from_internal(None, &10, true) }.unwrap();
                let start_ptr = node_10.node_ptr();

                // Delete 10 first so its slot freezes pointing at 20, then delete 20 so
                // the hint's frozen successor is itself marked.
                assert!(list.delete(&10));
                assert!(list.delete(&20));

                // Search a key past both dead nodes, starting from the dead hint.
                let location = list.node_location_from_internal(&25, Some(start_ptr));
                assert!(!location.curr.is_null());
                // SAFETY: `location.curr` is non-null (asserted above) and returned
                // unmasked/live by `node_location_from_internal`; DeferredGuard retains
                // the removed nodes until collection drop.
                unsafe {
                    assert_eq!(*(*location.curr).key(), 30);
                }
            },
        );
    }

    #[test]
    fn test_insert_does_not_livelock_on_marked_start() {
        // Frozen-start livelock regression (starfish-core.77, insert shape): an
        // insert whose location traversal returned the marked hint itself as pred
        // used to CAS against the hint's frozen slot forever. Before the fix this
        // test hangs.
        run_bounded_livelock_test("test_insert_does_not_livelock_on_marked_start", || {
            let list: SortedList<i32, DeferredGuard> = SortedList::new();
            for i in [10, 20, 30] {
                list.insert(i);
            }

            SortedCollectionInternal::guard(&list).pin();
            // SAFETY: test uses DeferredGuard; single-threaded.
            let node_10 = unsafe { list.find_from_internal(None, &10, true) }.unwrap();
            let hint = ListNodePosition::from_node(node_10.node_ptr());

            // Hint node is now DELETE-marked with its slot frozen at 20|DELETE.
            assert!(list.delete(&10));

            // The insertion point for 15 is immediately after the dead hint: without
            // the HEAD fallback, pred would be the hint itself.
            // SAFETY: test uses DeferredGuard; single-threaded.
            let pos = unsafe { list.insert_from_internal(15, Some(&hint)) };
            assert!(pos.is_some(), "insert must succeed; 15 is absent");
            assert_eq!(list.to_vec(), vec![15, 20, 30]);
        });
    }

    #[test]
    fn test_insert_after_delete_with_stale_hint_is_not_a_duplicate() {
        // False-duplicate regression (starfish-core.78): the hint duplicate
        // short-circuit used to conclude "duplicate" from a DELETE-marked hint
        // with an equal key, reporting a logically absent key as already present
        // (not linearizable: the key was deleted before this insert began).
        let list: SortedList<i32, DeferredGuard> = SortedList::new();
        list.insert(10);
        list.insert(20);

        SortedCollectionInternal::guard(&list).pin();
        // SAFETY: test uses DeferredGuard; single-threaded.
        let node_10 = unsafe { list.find_from_internal(None, &10, true) }.unwrap();
        let hint = ListNodePosition::from_node(node_10.node_ptr());

        assert!(list.delete(&10)); // 10 is now logically absent

        // Re-inserting 10 with the stale equal-key hint must succeed.
        // SAFETY: test uses DeferredGuard; single-threaded.
        let pos = unsafe { list.insert_from_internal(10, Some(&hint)) };
        assert!(
            pos.is_some(),
            "key 10 was deleted; insert must not report a duplicate"
        );
        assert_eq!(list.to_vec(), vec![10, 20]);
    }

    #[test]
    fn test_concurrent_recovery() {
        let list: Arc<SortedList<i32, DeferredGuard>> = Arc::new(SortedList::new());

        // Pre-populate with nodes
        for i in 0..1000 {
            list.insert(i);
        }

        let num_threads = 8;
        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let list = Arc::clone(&list);
                thread::spawn(move || {
                    for i in 0..100 {
                        let key = thread_id * 100 + i;

                        // Some threads delete
                        if thread_id % 2 == 0 {
                            list.delete(&key);
                        }

                        // Some threads search (might hit marked nodes)
                        if thread_id % 2 == 1 {
                            let _ = list.contains(&key);
                        }

                        // All threads do some insertions
                        list.insert(key + 1000);
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        println!("Concurrent operations with recovery completed successfully");
    }

    #[test]
    fn test_concurrent_delete_insert() {
        let list: Arc<SortedList<i32, DeferredGuard>> = Arc::new(SortedList::new());
        let num_threads = 4;
        let operations_per_thread = 100;

        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let list = Arc::clone(&list);
                thread::spawn(move || {
                    for i in 0..operations_per_thread {
                        let key = thread_id * operations_per_thread + i;
                        list.insert(key);

                        // Occasionally delete
                        if i % 10 == 0 && key > 0 {
                            list.delete(&(key - 1));
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        println!("Concurrent delete/insert operations completed successfully");
    }

    // =========================================================================
    // Set update is a lookup. Exercise UPDATE_MARK through Pair maps below.
    // =========================================================================

    #[test]
    fn set_update_checks_presence() {
        let set: SortedList<i32, DeferredGuard> = SortedList::new();
        assert!(set.insert(10));
        assert!(set.update(10));
        assert!(!set.update(20));
        assert_eq!(set.to_vec(), vec![10]);
    }

    mod pair_updates {
        use super::{DeferredGuard, Pair, SortedList};
        use crate::data_structures::{MapCollection, SortedCollection};
        use std::sync::Barrier;
        use std::thread;

        type Map = SortedList<Pair<i32, i32>, DeferredGuard>;

        #[test]
        fn replacement_preserves_order_and_size() {
            let map = Map::default();
            for key in 0..10 {
                assert!(MapCollection::insert(&map, key, key));
            }
            assert!(!MapCollection::update(&map, 10, 99));
            assert!(MapCollection::update(&map, 5, 99));
            assert_eq!(MapCollection::len(&map), 10);
            let entries: Vec<_> = map.iter().map(|p| (p.key, p.value)).collect();
            let expected: Vec<_> = (0..10).map(|k| (k, if k == 5 { 99 } else { k })).collect();
            assert_eq!(entries, expected);
            assert_eq!(MapCollection::remove(&map, &5), Some(99));
        }

        #[test]
        fn concurrent_updates_keep_the_last_value_for_each_key() {
            let map = Map::default();
            let start = Barrier::new(4);
            for key in 0..100 {
                assert!(MapCollection::insert(&map, key, 0));
            }
            thread::scope(|scope| {
                for worker in 0..4 {
                    let map = &map;
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        for round in 1..=50 {
                            for key in (0..100).step_by(10) {
                                assert!(MapCollection::update(map, key, round * 4 + worker));
                            }
                        }
                    });
                }
            });
            for key in 0..100 {
                let value = map.get(&key).unwrap();
                if key % 10 == 0 {
                    // The last write must be a final-round write of some worker.
                    assert!((200..204).contains(&value));
                } else {
                    assert_eq!(value, 0);
                }
            }
        }

        #[test]
        fn delete_returns_the_winning_value() {
            let map = Map::default();
            let start = Barrier::new(2);
            for key in 0..100 {
                assert!(MapCollection::insert(&map, key, key));
            }
            thread::scope(|scope| {
                let updates = scope.spawn(|| {
                    start.wait();
                    (0..100)
                        .map(|k| MapCollection::update(&map, k, k + 100))
                        .collect::<Vec<_>>()
                });
                start.wait();
                let removed: Vec<_> = (0..100).map(|k| MapCollection::remove(&map, &k)).collect();
                for (key, (updated, removed)) in
                    (0..100).zip(updates.join().unwrap().into_iter().zip(removed))
                {
                    assert_eq!(removed, Some(if updated { key + 100 } else { key }));
                }
            });
            assert_eq!(MapCollection::len(&map), 0);
            assert!(map.iter().next().is_none());
        }

        #[test]
        fn update_succeeds_only_after_insert() {
            let map = Map::default();
            let start = Barrier::new(2);
            let expected = thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    for key in 0..100 {
                        assert!(MapCollection::insert(&map, key, key));
                    }
                });
                start.wait();
                (0..100)
                    .map(|key| {
                        if MapCollection::update(&map, key, key + 100) {
                            key + 100
                        } else {
                            key
                        }
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(MapCollection::len(&map), 100);
            for (key, value) in (0..100).zip(expected) {
                assert_eq!(map.get(&key), Some(value));
            }
        }
    }
}
