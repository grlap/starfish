//! Traits for key-value map collections.
//!
//! Defines `MapNode` (node with key and value accessors), `MapCollectionInternal`
//! (crate-private low-level operations), and `MapCollection` (the public safe API
//! for concurrent map collections).
//!
//! Implementations: `SkipList<MapEntry<K, V>>` (value-CAS UPDATE), `SkipList<Pair<K, V>>`
//! (inline-value forward-splice node-replacement UPDATE), `SortedList` and `SkipTrie`
//! (via `Pair<K, V>`, node-replacement UPDATE), and `SplitOrderedHashMap` (implemented over
//! an internal `SortedList`).

use crate::guard::Guard;

/// A node in a map collection.
///
pub trait MapNode<K, V> {
    fn key(&self) -> &K;
    fn value(&self) -> Option<&V>;
}

/// Crate-private trait for low-level map collection operations.
///
/// These methods operate on raw node pointers and require proper guard
/// discipline (pinned epoch guard) for memory safety. They are **not**
/// exposed to external crates — use the safe [`MapCollection`] API instead.
///
pub(crate) trait MapCollectionInternal<K, V>
where
    K: Eq,
{
    type Guard: Guard;
    type Node: MapNode<K, V>;

    /// The reclamation guard instance stored in this collection.
    ///
    /// Every pin, deferral, and guarded reference of this collection is
    /// created through this instance, so they all share one reclamation
    /// domain (relevant for domain-aware guards; global strategies ignore
    /// the instance).
    fn guard(&self) -> &Self::Guard;

    /// Insert a key-value pair.
    /// Returns the node pointer if inserted, None if key already exists.
    ///
    /// # Safety
    ///
    /// The caller must hold a pinned read guard for the entire call and for as
    /// long as the returned pointer is used.
    unsafe fn insert_internal(&self, key: K, value: V) -> Option<*mut Self::Node>;

    /// Remove a key and return the node pointer.
    /// Returns the removed node pointer if found, None otherwise.
    ///
    /// # Safety
    ///
    /// The caller must hold a pinned read guard for the entire call and for as
    /// long as the returned pointer is used. A returned pointer is non-null and
    /// remains valid under that pin.
    ///
    /// The backend owns retirement: after a successful logical removal it must
    /// schedule the node for destruction exactly once, at the point where the
    /// backend can prove that the node is unreachable. The caller must never
    /// retire the returned pointer.
    unsafe fn remove_internal(&self, key: &K) -> Option<*mut Self::Node>;

    /// Find a key and return the node pointer.
    /// Returns the node pointer if found, None otherwise.
    ///
    /// # Safety
    ///
    /// The caller must hold a pinned read guard for the entire call and for as
    /// long as the returned pointer is used.
    unsafe fn find_internal(&self, key: &K) -> Option<*mut Self::Node>;

    /// Apply a function on a specific node's value.
    ///
    /// # Safety
    ///
    /// `node` must be null or a pointer returned by this collection, and the
    /// caller must hold a pinned read guard for the duration of the call.
    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R;

    /// Update a key's value atomically: if the key exists, replace its value and
    /// **retire the old value/node internally** (value-CAS maps `defer_destroy` the
    /// replaced value; node-replacement maps `defer_destroy` the old node). Returns
    /// `true` if the key existed and was updated, `false` otherwise.
    ///
    /// # Safety
    ///
    /// The caller must hold a pinned read guard for the duration of the call.
    unsafe fn update_internal(&self, key: K, value: V) -> bool;

    /// Get the number of elements.
    ///
    /// # Safety
    ///
    /// The caller must hold a pinned read guard because implementations may
    /// compute the length by traversing reclaimable nodes.
    unsafe fn len_internal(&self) -> usize;
}

/// Public safe API for concurrent map collections.
///
/// Methods that access nodes pin the guard internally. Low-level
/// pointer operations live behind a separate crate-private trait and are not
/// part of this public API.
///
/// # Implementations
///
/// ```text
/// MapCollection (this trait)
///    ↓ implemented by
/// SplitOrderedHashMap              ← Hash-based (K: Hash + Ord + Clone, Ord breaks hash ties)
/// SkipList<MapEntry<K,V>>          ← Order-based (K: Eq + Ord), epoch-safe value-CAS UPDATE
/// SkipList<Pair<K,V>>              ← Order-based (K: Eq + Ord), inline value, forward-splice UPDATE
/// SortedList<Pair<K,V>>            ← Order-based (K: Eq + Ord)
/// SkipTrie<Pair<K,V>>              ← Trie-based (K: Eq + Ord + KeyBits + Clone + Default)
/// ```
///
pub trait MapCollection<K, V>
where
    K: Eq,
{
    /// Check if a key exists.
    ///
    fn contains(&self, key: &K) -> bool;

    /// Insert a key-value pair.
    /// Returns true if inserted, false if key already exists.
    ///
    /// # Panics
    ///
    /// In both `SkipList` maps a key comparison can panic after the new
    /// entry is visible at level zero. Unwinding counts the insertion and
    /// finishes the tower handoff. Catching the panic does not undo the insert.
    fn insert(&self, key: K, value: V) -> bool;

    /// Find a key and apply a function to its value.
    ///
    fn find_and_apply<F, R>(&self, key: &K, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R;

    /// Get a cloned value for a key.
    ///
    fn get(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.find_and_apply(key, |_, v| v.clone())
    }

    /// Remove a key and return its value (cloned).
    ///
    /// Note: The value is cloned because in concurrent contexts other threads
    /// may still be reading the node. The node destruction is deferred via the guard.
    ///
    /// # Panics
    ///
    /// In a `SkipList` map, key comparison during cleanup or cloning the
    /// result can panic after removal. Once the value claim (`MapEntry`) or
    /// deletion mark (`Pair`) succeeds, the removal stands and the counter
    /// is decremented even if the call unwinds.
    fn remove(&self, key: &K) -> Option<V>
    where
        V: Clone;

    /// Update a key's value atomically.
    ///
    /// Returns `true` if the key existed and was updated, `false` otherwise.
    /// Unlike remove-then-insert, the key is never "missing" during the
    /// update — concurrent readers always see either the old or new value.
    ///
    /// # Panics
    ///
    /// In a `SkipList<Pair<K, V>>`, a comparison can panic while unlinking
    /// the old node or linking the replacement's upper levels. The replacement
    /// is already visible and unwinding does not roll it back. Replacing a
    /// value leaves the entry count unchanged.
    fn update(&self, key: K, value: V) -> bool;

    /// Check if the map is empty.
    ///
    /// Both `SkipList` map backends check membership directly. The result
    /// holds at some instant during this call, even when concurrent writers
    /// have not yet updated the length counter. A reader helping a claimed
    /// `MapEntry` can scan a full level without invoking the key comparator.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the number of entries in the map.
    ///
    /// Both `SkipList` map backends use an O(1) counter. While insertions or
    /// removals overlap, it can differ from the size at every instant during
    /// the call. Once writers finish, the counter is exact if all mutations
    /// used `MapCollection` and every membership change completed its counter
    /// update. Mutating the same list through `SortedCollection` bypasses
    /// map accounting and the map's removal protocol. Use
    /// `MapCollection::is_empty` to test for emptiness.
    ///
    /// The `SortedList` implementation counts live entries as it traverses them.
    /// If inserts or removals overlap the traversal, the count can differ from the
    /// map's size at every instant during the call.
    fn len(&self) -> usize;
}

/// Safe adapters for the crate-internal raw-pointer backend.
///
/// Public [`MapCollection`] implementations delegate to these functions
/// explicitly. This keeps guard pinning and unsafe calls centralized without
/// hiding each implementation's removal policy behind macro expansion.
pub(crate) mod facade {
    use super::{Guard, MapCollectionInternal};

    pub(crate) fn contains<C, K, V>(collection: &C, key: &K) -> bool
    where
        C: MapCollectionInternal<K, V> + ?Sized,
        K: Eq,
    {
        let _guard = <C as MapCollectionInternal<K, V>>::guard(collection).pin();
        // SAFETY: guard pinned above for the complete lookup.
        unsafe { MapCollectionInternal::find_internal(collection, key) }.is_some()
    }

    pub(crate) fn insert<C, K, V>(collection: &C, key: K, value: V) -> bool
    where
        C: MapCollectionInternal<K, V> + ?Sized,
        K: Eq,
    {
        let _guard = <C as MapCollectionInternal<K, V>>::guard(collection).pin();
        // SAFETY: guard pinned above for traversal and publication.
        unsafe { MapCollectionInternal::insert_internal(collection, key, value) }.is_some()
    }

    pub(crate) fn find_and_apply<C, K, V, F, R>(collection: &C, key: &K, f: F) -> Option<R>
    where
        C: MapCollectionInternal<K, V> + ?Sized,
        K: Eq,
        F: FnOnce(&K, &V) -> R,
    {
        let _guard = <C as MapCollectionInternal<K, V>>::guard(collection).pin();
        // SAFETY: guard pinned above and remains held through
        // `apply_on_internal`.
        match unsafe { MapCollectionInternal::find_internal(collection, key) } {
            // SAFETY: `node` came from this collection under the same guard.
            Some(node) => unsafe { MapCollectionInternal::apply_on_internal(collection, node, f) },
            None => None,
        }
    }

    pub(crate) fn update<C, K, V>(collection: &C, key: K, value: V) -> bool
    where
        C: MapCollectionInternal<K, V> + ?Sized,
        K: Eq,
    {
        let _guard = <C as MapCollectionInternal<K, V>>::guard(collection).pin();
        // SAFETY: guard pinned above for the complete update.
        unsafe { MapCollectionInternal::update_internal(collection, key, value) }
    }

    pub(crate) fn len<C, K, V>(collection: &C) -> usize
    where
        C: MapCollectionInternal<K, V> + ?Sized,
        K: Eq,
    {
        let _guard = <C as MapCollectionInternal<K, V>>::guard(collection).pin();
        // SAFETY: guard pinned above in case the implementation traverses nodes.
        unsafe { MapCollectionInternal::len_internal(collection) }
    }
}
