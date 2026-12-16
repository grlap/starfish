//! Core traits for sorted collections.
//!
//! Defines `CollectionNode` (node deallocation), `NodePosition` (cursor into
//! a collection), `SortedCollectionInternal` (crate-private low-level operations),
//! and `SortedCollection` (the public safe API for lock-free sorted data structures).

use crate::data_structures::map_entry::MapEntry;
use crate::data_structures::ordered_iterator::OrderedIterator;
use crate::guard::Guard;
use std::marker::PhantomData;
use std::ops::{Bound, RangeBounds};
use std::ptr;

pub trait CollectionNode<T> {
    fn key(&self) -> &T;

    /// Deallocate this node.
    ///
    /// # Safety
    /// - The pointer must have been allocated by the collection that created it
    /// - Must only be called once
    /// - Node must not be accessed after this call
    ///
    /// # Default Implementation
    /// Uses `Box::from_raw` which is correct for nodes allocated with `Box::new`.
    /// Nodes with custom allocation (like SkipNode with flexible array members)
    /// must override this method.
    ///
    unsafe fn dealloc_ptr(ptr: *mut Self)
    where
        Self: Sized,
    {
        // SAFETY: caller must ensure ptr was allocated with Box::new
        unsafe { drop(Box::from_raw(ptr)) };
    }
}

/// A position in a sorted collection, containing the node and predecessors at each level.
///
/// This provides:
/// - Access to the node's key and value (like CollectionNode)
/// - Predecessors for efficient O(1) batch operations on sorted data
///
pub trait NodePosition<T> {
    type Node: CollectionNode<T>;

    /// Get the node pointer at this position (None if empty/invalid)
    fn node(&self) -> Option<*mut Self::Node>;

    /// Get the node pointer, returning null if no node
    fn node_ptr(&self) -> *mut Self::Node {
        self.node().unwrap_or(ptr::null_mut())
    }

    /// Create an empty/invalid position
    fn empty() -> Self;

    /// Create a position from just a node pointer (for backwards compatibility)
    /// Predecessors will be null, so this won't give O(1) batch performance
    fn from_node(node: *mut Self::Node) -> Self;

    /// Check if this position has a valid node
    fn is_valid(&self) -> bool {
        self.node().is_some()
    }

    /// Access key through the position (delegates to node)
    ///
    /// # Safety
    /// - Position must be valid (have a non-null node).
    /// - The node must **not** be a sentinel/head node. A position returned by
    ///   `find_from_internal(.., is_match = false)` holds the *predecessor*, which is
    ///   the head sentinel whenever the search key precedes all elements — a sentinel's
    ///   key slot is uninitialized (`MaybeUninit`) or `None`, so reading it is UB or a
    ///   panic. Only call `key()` on element positions (exact-match finds, inserts).
    unsafe fn key(&self) -> &T {
        // SAFETY: Caller guarantees the position is valid (node is non-null, not freed,
        // and not a sentinel). The node was returned by a collection lookup and is
        // protected by the guard.
        unsafe { (*self.node().unwrap()).key() }
    }
}

/// Crate-private trait for low-level sorted collection operations.
///
/// These methods operate on raw node pointers and require proper guard
/// discipline (pinned epoch guard) for memory safety. They are **not**
/// exposed to external crates — use the safe [`SortedCollection`] API instead.
///
/// # Safety
///
/// All `unsafe` methods on this trait require the caller to have pinned a
/// read guard (pinned from the collection's stored guard via
/// `self.guard().pin()`) that remains alive for the duration of
/// the call **and** for as long as any returned raw pointers / positions are
/// used. Calling these methods without a pinned guard can result in
/// use-after-free when epoch-based reclamation is active.
///
/// # Associated Types
///
/// - `Guard`: The memory reclamation guard type (e.g., `EpochGuard`, `DeferredGuard`)
/// - `Node`: The concrete node type stored in the collection
/// - `NodePosition`: A cursor/position within the collection (with predecessor hints)
///
/// Note: This trait is `pub` at the declaration site but lives in the `pub(crate)`
/// `internal` module, making it effectively crate-private. External crates cannot
/// name or import this trait.
pub trait SortedCollectionInternal<T: Eq + Ord> {
    type Guard: Guard;
    type Node: CollectionNode<T>;
    type NodePosition: NodePosition<T, Node = Self::Node>;

    /// The reclamation guard instance stored in this collection.
    ///
    /// Every pin, deferral, and guarded reference of this collection is
    /// created through this instance, so they all share one reclamation
    /// domain (relevant for domain-aware guards; global strategies ignore
    /// the instance).
    fn guard(&self) -> &Self::Guard;

    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn insert_from_internal(
        &self,
        key: T,
        position: Option<&Self::NodePosition>,
    ) -> Option<Self::NodePosition>;

    /// Remove a node and return its guard-protected position.
    ///
    /// The backend owns retirement: after a successful logical removal it must
    /// schedule the node for destruction exactly once, at the point where the
    /// backend can prove that the node is unreachable. The caller must never
    /// retire the returned node.
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call and for
    /// as long as the returned position or node pointer is used.
    unsafe fn remove_from_internal(
        &self,
        position: Option<&Self::NodePosition>,
        key: &T,
    ) -> Option<Self::NodePosition>;

    /// Update by NODE REPLACEMENT: replace the node whose key matches `new_value`
    /// with a new node carrying `new_value`, with no window where the key is
    /// absent (forward splice: one CAS marks the old node `UPDATE_MARK` AND links
    /// the same-key replacement after it — readers follow the mark). Returns the
    /// new node's position, or `None` if the key is absent (including when a
    /// concurrent delete wins the race for the carrier).
    ///
    /// RETIREMENT IS INTERNAL for every implementor: the old node is unlinked and
    /// retired by the collection itself — the only party that can prove it
    /// unreachable (`SortedList::unlink_marked_node` loops until confirmed;
    /// `SkipTrie` additionally maintains its x-fast trie; `SkipList` gates its
    /// teardown on tower quiescence via the `linked_height` handshake). Callers
    /// never retire anything.
    ///
    /// Validated epoch-safe for all implementors under EpochGuard + ASan
    /// (`starfish-crossbeam/tests/{sorted_list,skip_trie}_map_epoch.rs`,
    /// `skip_list_pair_epoch.rs`). Forward iteration skips a node's same-key
    /// UPDATE replacement (`next_node_internal`), so a concurrent update never
    /// yields a key twice.
    ///
    /// For maps this is the node-replacement backend (`Pair` payloads — value
    /// inline in the node); `SkipList<MapEntry>` maps use value-CAS instead and
    /// must NOT be driven through this method (it bypasses the tombstone
    /// protocol — same rule as set-API mutation on a value-CAS map). History:
    /// this method was split out to a separate `NodeReplaceUpdate` trait while
    /// `SkipList` could not support node replacement; folded back once the
    /// deferred-physical-delete protocol restored it (2026-06-10).
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn update_internal(
        &self,
        position: Option<&Self::NodePosition>,
        new_value: T,
    ) -> Option<Self::NodePosition>;

    /// Finds and returns a node position.
    ///
    /// When `is_match` is `true`, returns the position of an exact match (or `None`).
    /// When `is_match` is `false`, returns the **predecessor** position — the node
    /// whose successor is `>= key`. This is the insertion point: callers (e.g.,
    /// `SortedCollectionRange`) use `next_node_internal` on the returned position
    /// to reach the first node `>= key`.
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn find_from_internal(
        &self,
        position: Option<&Self::NodePosition>,
        key: &T,
        is_match: bool,
    ) -> Option<Self::NodePosition>;

    /// Apply a function on specific node.
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&T) -> R;

    /// Get the first data node (skips sentinel).
    /// With concurrent mutations the scan may miss a node inserted ahead of it.
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn first_node_internal(&self) -> Option<*mut Self::Node>;

    /// Get the next valid (unmarked) node after the given node.
    /// Returns None if there are no more nodes.
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn next_node_internal(&self, node: *mut Self::Node) -> Option<*mut Self::Node>;

    /// Insert a sentinel node with maximum height (for skip lists) or standard insert (for lists).
    ///
    /// For skip lists used in split-ordered hash tables, sentinels need maximum height
    /// to enable O(log n) searches within buckets. Regular sorted lists don't have
    /// a concept of "height" so they just perform a normal insert.
    ///
    /// Default implementation delegates to `insert_from_internal`.
    ///
    /// # Safety
    /// Caller must hold a pinned read guard for the duration of the call.
    unsafe fn insert_sentinel(
        &self,
        key: T,
        position: Option<&Self::NodePosition>,
    ) -> Option<Self::NodePosition> {
        // SAFETY: caller holds pinned guard, forwarding precondition.
        unsafe { self.insert_from_internal(key, position) }
    }
}

/// Public safe API for sorted collections.
///
/// All methods pin the guard internally, ensuring memory safety.
/// Low-level operations are on the crate-private `SortedCollectionInternal` supertrait.
///
/// # Type Parameters
///
/// - `T`: The element type (must be `Eq + Ord`)
///
/// Element comparisons and destructors should complete without panicking.
/// If a comparison unwinds during mutation, the change may already be visible
/// and cleanup may be incomplete. If an element's destructor unwinds during
/// collection teardown, the remaining elements may leak.
///
/// # Design
///
/// The guard type determines the memory reclamation strategy:
///
/// ```text
/// SortedList<i32, EpochGuard>      - Production: epoch-based reclamation
/// SortedList<i32, DeferredGuard>   - Testing: deferred destruction
/// SkipList<i64, EpochGuard>        - Skip list with epoch-based reclamation
/// ```
///
pub trait SortedCollection<T: Eq + Ord>: SortedCollectionInternal<T> {
    /// Insert a value into the collection.
    ///
    /// Returns `true` if the value was inserted, `false` if it already exists.
    ///
    /// # Panics
    ///
    /// In `SkipList`, a comparison can panic while linking upper levels
    /// after the element is visible at level zero. Unwinding finishes the
    /// tower handoff and leaves the insertion in effect.
    fn insert(&self, key: T) -> bool {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above.
        unsafe { self.insert_from_internal(key, None) }.is_some()
    }

    /// Remove a value from the collection.
    ///
    /// Returns `true` if the value was removed, `false` if not found.
    ///
    /// # Panics
    ///
    /// A comparison in `SkipList` cleanup can panic after the element was
    /// marked for deletion. Catching the panic does not undo the deletion.
    fn delete(&self, key: &T) -> bool {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above. The backend owns retirement.
        unsafe { self.remove_from_internal(None, key) }.is_some()
    }

    /// Remove and return the value if it exists.
    ///
    /// Returns `Some(value)` if found and removed, `None` if not found.
    ///
    /// # Panics
    ///
    /// In `SkipList`, the removal may already have taken effect when a
    /// comparison during cleanup or a call to `Clone::clone` panics.
    fn remove(&self, key: &T) -> Option<T>
    where
        T: Clone,
    {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above.
        let pos = unsafe { self.remove_from_internal(None, key) }?;
        let node_ptr = pos.node_ptr();

        // SAFETY: the backend owns retirement, while the pin above keeps the
        // returned node valid through this clone.
        unsafe { self.apply_on_internal(node_ptr, |entry| entry.clone()) }
    }

    /// Check whether an equal element is present. The default implementation
    /// used by `SkipList` never replaces the stored element.
    ///
    /// `Pair` and `MapEntry` compare by key only. A `true` result leaves
    /// the stored value intact. Use `MapCollection::update` to change it.
    ///
    /// ```
    /// use starfish_core::DeferredGuard;
    /// use starfish_core::data_structures::{MapCollection, Pair, SkipList, SortedCollection};
    ///
    /// let map = SkipList::<Pair<i32, i32>, DeferredGuard>::new();
    /// assert!(MapCollection::insert(&map, 7, 10));
    /// assert!(SortedCollection::update(&map, Pair::new(7, 20)));
    /// assert_eq!(MapCollection::get(&map, &7), Some(10));
    /// assert!(MapCollection::update(&map, 7, 20));
    /// assert_eq!(MapCollection::get(&map, &7), Some(20));
    /// ```
    ///
    /// # Panics
    ///
    /// Element comparison can panic during the lookup. The presence check
    /// itself makes no change to membership or stored values.
    fn update(&self, new_value: T) -> bool {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above; `find_from_internal` requires it.
        unsafe { self.find_from_internal(None, &new_value, true).is_some() }
    }

    /// Check if a value exists in the collection.
    ///
    fn contains(&self, key: &T) -> bool {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above.
        unsafe { self.find_from_internal(None, key, true) }.is_some()
    }

    /// Find and return a guarded reference to the value.
    ///
    /// Returns a guarded reference that protects the value according to
    /// the guard's memory reclamation strategy.
    ///
    fn find(&self, key: &T) -> Option<<Self::Guard as Guard>::GuardedRef<'_, T>> {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above.
        let pos = unsafe { self.find_from_internal(None, key, true) }?;

        // SAFETY: guard pinned above.
        let data_ptr =
            unsafe { self.apply_on_internal(pos.node_ptr(), |entry| entry as *const T) }?;

        // SAFETY: The guard ensures the node is not reclaimed. `make_ref` wraps the
        // pointer into a guard-protected reference; both pins come from this
        // collection's stored guard, so they share one reclamation domain.
        unsafe { Some(self.guard().make_ref(data_ptr)) }
    }

    /// Find a value and apply a function to it.
    ///
    fn find_and_apply<F, R>(&self, key: &T, f: F) -> Option<R>
    where
        F: FnOnce(&T) -> R,
    {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above.
        match unsafe { self.find_from_internal(None, key, true) } {
            // SAFETY: guard pinned above.
            Some(pos) => unsafe { self.apply_on_internal(pos.node_ptr(), f) },
            None => None,
        }
    }

    /// Returns whether the scan from the front found no live element.
    ///
    /// The result is exact while the collection is stable. During concurrent
    /// insertions and removals, the scan can return `true` even if at least one
    /// element was present throughout the call.
    fn is_empty(&self) -> bool {
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above.
        unsafe { self.first_node_internal() }.is_none()
    }

    /// Returns an iterator over all elements in the collection.
    ///
    /// The iterator returns zero-copy guarded references. Each item owns its
    /// reclamation protection, so it remains valid if it outlives the iterator.
    /// Values can be accessed without cloning, or explicitly cloned when needed.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Zero-copy iteration
    /// for item in collection.iter() {
    ///     println!("{}", *item);
    /// }
    ///
    /// // Collect with explicit clones
    /// let values: Vec<T> = collection.iter().map(|item| item.clone()).collect();
    /// ```
    fn iter(&self) -> SortedCollectionIter<'_, T, Self>
    where
        Self: Sized,
    {
        SortedCollectionIter::new(self)
    }

    /// Returns an iterator over elements in the specified range.
    ///
    /// The range can be any type implementing `RangeBounds<T>`:
    /// - `5..10` - from 5 (inclusive) to 10 (exclusive)
    /// - `5..=10` - from 5 to 10 (both inclusive)
    /// - `..10` - all elements less than 10
    /// - `5..` - all elements >= 5
    /// - `..` - all elements (equivalent to `iter()`)
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Range query
    /// for item in collection.range(100..200) {
    ///     println!("{}", *item);
    /// }
    ///
    /// // Open-ended range
    /// for item in collection.range(500..) {
    ///     println!("{}", *item);
    /// }
    /// ```
    fn range<R>(&self, range: R) -> SortedCollectionRange<'_, T, Self, R>
    where
        Self: Sized,
        R: RangeBounds<T>,
    {
        SortedCollectionRange::new(self, range)
    }

    /// Collects all elements into a Vec.
    ///
    /// This is a convenience method equivalent to:
    /// `collection.iter().map(|item| (*item).clone()).collect()`
    ///
    fn to_vec(&self) -> Vec<T>
    where
        T: Clone,
        Self: Sized,
    {
        self.iter().map(|item| (*item).clone()).collect()
    }

    /// Returns the number of elements in the collection.
    ///
    /// The default implementation counts elements as it traverses them. If inserts
    /// or removals overlap the traversal, the count can differ from the collection's
    /// size at every instant during the call.
    fn len(&self) -> usize {
        let _guard = self.guard().pin();
        let mut count = 0;
        // SAFETY: guard pinned above.
        let mut current = unsafe { self.first_node_internal() };
        while current.is_some() {
            count += 1;
            // SAFETY: guard pinned above.
            current = unsafe { self.next_node_internal(current.unwrap()) };
        }
        count
    }

    /// Insert multiple values in batch from an ordered iterator.
    ///
    /// The default implementation reuses the position of the last successful
    /// insert. The cost depends on the backend and the existing keys between
    /// successive inputs.
    ///
    /// Returns the number of elements successfully inserted (excludes duplicates).
    ///
    fn insert_batch<I>(&self, iter: I) -> usize
    where
        I: OrderedIterator<Item = T>,
    {
        let _guard = self.guard().pin();
        let mut count = 0;
        let mut last_position: Option<Self::NodePosition> = None;

        for value in iter {
            // SAFETY: guard pinned above.
            if let Some(pos) = unsafe { self.insert_from_internal(value, last_position.as_ref()) } {
                last_position = Some(pos);
                count += 1;
            }
            // If insert returns None (duplicate), keep using the last successful position
            // as hint - the next value will still be >= that position
        }
        count
    }
}

// ============================================================================
// Iterator Support
// ============================================================================

/// Find the first element satisfying the lower bound, under the caller's pin.
///
/// # Safety
/// Keep the collection pinned from before the call through the last use of the result.
unsafe fn first_at_bound<T: Ord, C: SortedCollection<T>>(
    collection: &C,
    bound: Bound<&T>,
) -> Option<*mut C::Node> {
    // SAFETY: all nodes and positions below are obtained under the caller's pin.
    unsafe {
        let (key, inclusive) = match bound {
            Bound::Unbounded => return collection.first_node_internal(),
            Bound::Included(key) => (key, true),
            Bound::Excluded(key) => (key, false),
        };
        if let Some(node) = collection
            .find_from_internal(None, key, true)
            .and_then(|p| p.node())
        {
            return if inclusive {
                Some(node)
            } else {
                collection.next_node_internal(node)
            };
        }
        let pred = collection
            .find_from_internal(None, key, false)
            .and_then(|p| p.node());
        let mut candidate = match pred {
            Some(node) => collection.next_node_internal(node),
            None => collection.first_node_internal(),
        };
        // Some backends return no predecessor below the minimum or when a
        // predecessor is concurrently deleted. Check the bound after that fallback.
        while let Some(node) = candidate {
            let candidate_key = (*node).key();
            if (bound, Bound::Unbounded).contains(candidate_key) {
                return Some(node);
            }
            candidate = collection.next_node_internal(node);
        }
        None
    }
}

/// # Safety
/// Any cached node must be an element protected by this collection's read guard.
unsafe fn repin_cursor<T: Ord, C: SortedCollection<T>, F: FnOnce(&T) -> T>(
    collection: &C,
    guard: &mut <C::Guard as Guard>::ReadGuard,
    cursor: &mut Option<*mut C::Node>,
    make_search_key: F,
) {
    // Take the cursor before repinning: even if `make_search_key`, reclamation,
    // or lookup panics, the iterator can never resume through a pointer from
    // the previous pin.
    let key = cursor.take().map(|node| {
        // SAFETY: per this function's contract, `node` is a valid element node
        // protected by `guard`, which is still pinned until `C::Guard::repin`
        // below.
        make_search_key(unsafe { (*node).key() })
    });
    C::Guard::repin(guard);
    if let Some(key) = key {
        // SAFETY: the refreshed guard protects this lookup and the new cursor.
        *cursor = unsafe { first_at_bound(collection, Bound::Included(&key)) };
    }
}

/// Iterator over a sorted collection with guard protection.
///
/// This iterator holds a read guard for traversal and returns zero-copy
/// [`Guard::GuardedRef`] values that each own independent reclamation
/// protection. A yielded item may therefore safely outlive the iterator.
///
/// For epoch-based guards, this pins the thread once for the entire iteration.
/// For deferred guards, this is a no-op since the collection's guard provides protection.
///
/// # Zero-Copy Design
///
/// Users can access values without cloning, or explicitly clone when needed:
///
/// ```ignore
/// for item in list.iter() {
///     process(&*item);        // Zero-copy access
///     let copy = item.clone(); // Explicit clone if needed
/// }
/// ```
pub struct SortedCollectionIter<'a, T, C>
where
    C: SortedCollection<T>,
    T: Eq + Ord,
{
    _guard: <C::Guard as Guard>::ReadGuard,
    collection: &'a C,
    current_node: Option<*mut C::Node>,
    _phantom: PhantomData<T>,
}

impl<'a, T, C> SortedCollectionIter<'a, T, C>
where
    C: SortedCollection<T>,
    T: Eq + Ord,
{
    /// Create a new iterator over the collection.
    pub fn new(collection: &'a C) -> Self {
        let guard = collection.guard().pin();
        // SAFETY: guard pinned above and stored in Self for the iterator's lifetime.
        let first = unsafe { collection.first_node_internal() };
        Self {
            _guard: guard,
            collection,
            current_node: first,
            _phantom: PhantomData,
        }
    }

    /// Refresh the read guard and seek back to the next pending key using a
    /// caller-provided key extractor.
    ///
    /// Because unpinning allows the pending node to be reclaimed before the new
    /// pin is established, `make_search_key` runs while the old pin is still
    /// active and must return an owned value comparing equal (under `Ord`) to
    /// the pending element. If that key was removed, traversal resumes at the
    /// first greater key found.
    ///
    /// # Panics
    ///
    /// Panics if `make_search_key` returns a value that does not compare
    /// [`Ordering::Equal`](core::cmp::Ordering::Equal) to the pending element
    /// under `Ord`.
    ///
    /// Re-seek cost per call with a pending element: `O(log n)` on `SkipList`,
    /// `O(log log u)` amortized on `SkipTrie`, and `O(n)` on `SortedList`.
    pub fn repin_with<F>(&mut self, make_search_key: F)
    where
        F: FnOnce(&T) -> T,
    {
        // SAFETY: the iterator's guard protects its pending element.
        unsafe {
            repin_cursor(
                self.collection,
                &mut self._guard,
                &mut self.current_node,
                |pending| {
                    let extracted = make_search_key(pending);
                    assert_eq!(
                        extracted.cmp(pending),
                        core::cmp::Ordering::Equal,
                        "repin_with extractor must return a key comparing equal (under Ord) to the pending element"
                    );
                    extracted
                },
            )
        };
    }

    /// Refresh the read guard and seek back to the next pending key.
    /// If that key was removed, traversal resumes at the first greater key found.
    /// Each call with a pending element clones its key and performs a new lookup
    /// (`O(log n)` on `SkipList`, `O(log log u)` amortized on `SkipTrie`, `O(n)`
    /// on `SortedList`). For non-`Clone` elements, use [`Self::repin_with`] (or
    /// [`Self::repin_key`] on `MapEntry<K, V>` collections).
    pub fn repin(&mut self)
    where
        T: Clone,
    {
        // SAFETY: the iterator's guard protects its pending element; `Clone`
        // preserves the key without a redundant `Ord` comparison.
        unsafe {
            repin_cursor(
                self.collection,
                &mut self._guard,
                &mut self.current_node,
                Clone::clone,
            )
        };
    }
}

impl<'a, K, V, C> SortedCollectionIter<'a, MapEntry<K, V>, C>
where
    C: SortedCollection<MapEntry<K, V>>,
    K: Ord + Clone,
{
    /// Refresh the read guard on a `MapEntry<K, V>` collection by cloning only
    /// the key `K` (avoids allocating or cloning `V`; any heap allocation
    /// depends on `K::clone`).
    ///
    /// Like [`SortedCollection::iter`], iteration is weakly consistent and
    /// follows the backend's structural node-visibility rule rather than
    /// `MapEntry` claim state (on `SkipList`, traversal and `repin_key` skip
    /// nodes marked for deletion at selection time, while a node already cached
    /// in the cursor under the current pin is yielded by `next()` without
    /// rechecking concurrent claims or marks).
    pub fn repin_key(&mut self) {
        // SAFETY: the iterator's guard protects its pending element; `MapEntry`
        // orders solely by key, so cloning `K` preserves `Ord` equality without
        // a redundant comparison.
        unsafe {
            repin_cursor(
                self.collection,
                &mut self._guard,
                &mut self.current_node,
                |entry| MapEntry::search_key(entry.key().clone()),
            )
        };
    }
}

impl<'a, T, C> Iterator for SortedCollectionIter<'a, T, C>
where
    C: SortedCollection<T>,
    T: Eq + Ord + 'a,
{
    type Item = <C::Guard as Guard>::GuardedRef<'a, T>;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.current_node?;

        // SAFETY: `_guard: ReadGuard` keeps `node` alive while traversal advances and
        // while `make_ref` establishes independent protection for the returned item.
        // That overlap closes the handoff window: after `make_ref` returns, the item
        // remains protected even if this iterator is immediately dropped.
        unsafe {
            // Get next node before returning current
            self.current_node = self.collection.next_node_internal(node);

            Some(self.collection.guard().make_ref((*node).key() as *const T))
        }
    }
}

// ============================================================================
// Range Iterator Support
// ============================================================================

/// Iterator over a range of elements in a sorted collection.
///
/// This iterator is created by the `range()` method and supports all
/// standard Rust range types (`a..b`, `a..=b`, `..b`, `a..`, etc.).
///
/// Like [`SortedCollectionIter`], this returns zero-copy [`Guard::GuardedRef`]
/// values that remain protected independently of the range iterator.
///
/// # Example
///
/// ```ignore
/// // Iterate from 100 to 200 (exclusive)
/// for item in collection.range(100..200) {
///     println!("{}", *item);
/// }
///
/// // Iterate from 50 onwards
/// for item in collection.range(50..) {
///     println!("{}", *item);
/// }
/// ```
pub struct SortedCollectionRange<'a, T, C, R>
where
    C: SortedCollection<T>,
    T: Eq + Ord,
    R: RangeBounds<T>,
{
    _guard: <C::Guard as Guard>::ReadGuard,
    collection: &'a C,
    current_node: Option<*mut C::Node>,
    range: R,
    _phantom: PhantomData<T>,
}

impl<'a, T, C, R> SortedCollectionRange<'a, T, C, R>
where
    C: SortedCollection<T>,
    T: Eq + Ord,
    R: RangeBounds<T>,
{
    /// Create a new range iterator.
    pub fn new(collection: &'a C, range: R) -> Self {
        let guard = collection.guard().pin();

        // SAFETY: guard pinned above and stored in Self for the iterator's lifetime.
        let start_node = unsafe { first_at_bound(collection, range.start_bound()) };

        Self {
            _guard: guard,
            collection,
            current_node: start_node,
            range,
            _phantom: PhantomData,
        }
    }

    fn clear_if_past_end(&mut self) {
        if let Some(node) = self.current_node {
            // SAFETY: `self._guard` protects `node` until `repin_cursor` unpins.
            if !(Bound::Unbounded, self.range.end_bound()).contains(unsafe { (*node).key() }) {
                self.current_node = None;
            }
        }
    }

    /// Refresh the read guard and seek back to the next pending key using a
    /// caller-provided key extractor, as in [`SortedCollectionIter::repin_with`].
    /// If the cached cursor already lies beyond the upper bound, it is cleared
    /// before invoking `make_search_key` (so the extractor is never called on an
    /// out-of-range element, while the guard is still refreshed). The upper
    /// bound still applies after the lookup.
    ///
    /// # Panics
    ///
    /// Panics if `make_search_key` returns a value that does not compare
    /// [`Ordering::Equal`](core::cmp::Ordering::Equal) to the pending element
    /// under `Ord`.
    pub fn repin_with<F>(&mut self, make_search_key: F)
    where
        F: FnOnce(&T) -> T,
    {
        self.clear_if_past_end();
        // SAFETY: the range iterator's guard protects its pending element.
        unsafe {
            repin_cursor(
                self.collection,
                &mut self._guard,
                &mut self.current_node,
                |pending| {
                    let extracted = make_search_key(pending);
                    assert_eq!(
                        extracted.cmp(pending),
                        core::cmp::Ordering::Equal,
                        "repin_with extractor must return a key comparing equal (under Ord) to the pending element"
                    );
                    extracted
                },
            )
        };
    }

    /// Refresh the read guard and seek back to the next pending key, as in
    /// [`SortedCollectionIter::repin`]. The upper bound still applies after the lookup.
    pub fn repin(&mut self)
    where
        T: Clone,
    {
        self.clear_if_past_end();
        // SAFETY: the range iterator's guard protects its pending element;
        // `Clone` preserves the key without a redundant `Ord` comparison.
        unsafe {
            repin_cursor(
                self.collection,
                &mut self._guard,
                &mut self.current_node,
                Clone::clone,
            )
        };
    }
}

impl<'a, K, V, C, R> SortedCollectionRange<'a, MapEntry<K, V>, C, R>
where
    C: SortedCollection<MapEntry<K, V>>,
    K: Ord + Clone,
    R: RangeBounds<MapEntry<K, V>>,
{
    /// Refresh the read guard on a `MapEntry<K, V>` range iterator by cloning
    /// only the key `K` (avoids allocating or cloning `V`; any heap allocation
    /// depends on `K::clone`). Iteration is weakly consistent with the same
    /// node-visibility semantics as [`SortedCollectionIter::repin_key`].
    pub fn repin_key(&mut self) {
        self.clear_if_past_end();
        // SAFETY: the range iterator's guard protects its pending element;
        // `MapEntry` orders solely by key, so cloning `K` preserves `Ord`
        // equality without a redundant comparison.
        unsafe {
            repin_cursor(
                self.collection,
                &mut self._guard,
                &mut self.current_node,
                |entry| MapEntry::search_key(entry.key().clone()),
            )
        };
    }
}

impl<'a, T, C, R> Iterator for SortedCollectionRange<'a, T, C, R>
where
    C: SortedCollection<T>,
    T: Eq + Ord + 'a,
    R: RangeBounds<T>,
{
    type Item = <C::Guard as Guard>::GuardedRef<'a, T>;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.current_node?;

        // SAFETY: the lookup or traversal that produced `node` ran under the
        // current pin. `_guard` prevents reclamation through traversal and
        // overlaps the independent guard created by `make_ref` for every returned
        // item, so an item remains valid after this range iterator is dropped.
        unsafe {
            let key = (*node).key();

            if !(Bound::Unbounded, self.range.end_bound()).contains(key) {
                self.current_node = None;
                return None;
            }

            // Advance to next node
            // SAFETY: guard is held by iterator.
            self.current_node = self.collection.next_node_internal(node);

            // Return current item with protection independent of this iterator.
            Some(self.collection.guard().make_ref(key as *const T))
        }
    }
}
