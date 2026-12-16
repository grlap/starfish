//! Lock-free hash map using split-ordered lists.
//!
//! Implements a concurrent hash map that embeds sentinel and regular nodes
//! into a single sorted list, partitioned by bit-reversed hash keys.
//! Grows dynamically by doubling bucket count when load exceeds threshold.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};

use crate::data_structures::hash::map_collection::facade;
use crate::data_structures::hash::{MapCollection, MapCollectionInternal, MapNode};
use crate::data_structures::sorted::sorted_list::{ListNodePosition, SortedList, SortedListNode};
use crate::data_structures::{CollectionNode, MarkedPtr, NodePosition, SortedCollectionInternal};
use crate::guard::{Guard, Reclaims};

const INITIAL_BUCKETS: usize = 16;
const MAX_BUCKETS: usize = 1 << 16;
const MAX_LOAD: usize = 4;

/// A unified entry type for the split-ordered list.
/// Combines sentinels and regular entries in a single type.
///
/// `split_key` is a direct field so the hot-path comparison (by split_key)
/// avoids enum matching entirely.
#[derive(Clone)]
pub struct SplitOrderedEntry<K, V> {
    split_key: usize,
    kind: EntryKind<K, V>,
}

#[derive(Clone)]
enum EntryKind<K, V> {
    Sentinel {
        bucket: usize,
    },
    Regular {
        hash: usize,
        key: K,
        value: Option<V>,
    },
}

impl<K: Eq, V> PartialEq for SplitOrderedEntry<K, V> {
    fn eq(&self, other: &Self) -> bool {
        if self.split_key != other.split_key {
            return false;
        }
        match (&self.kind, &other.kind) {
            (EntryKind::Sentinel { bucket: b1 }, EntryKind::Sentinel { bucket: b2 }) => b1 == b2,
            (
                EntryKind::Regular {
                    hash: h1, key: k1, ..
                },
                EntryKind::Regular {
                    hash: h2, key: k2, ..
                },
            ) => h1 == h2 && k1 == k2,
            _ => false,
        }
    }
}

impl<K: Eq, V> Eq for SplitOrderedEntry<K, V> {}

impl<K: Eq + Ord, V> PartialOrd for SplitOrderedEntry<K, V> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Eq + Ord, V> Ord for SplitOrderedEntry<K, V> {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Hot path: split_key comparison without enum matching
        match self.split_key.cmp(&other.split_key) {
            std::cmp::Ordering::Equal => {
                // Sentinels before regular entries; then by hash, then by key
                match (&self.kind, &other.kind) {
                    (EntryKind::Sentinel { .. }, EntryKind::Regular { .. }) => {
                        std::cmp::Ordering::Less
                    }
                    (EntryKind::Regular { .. }, EntryKind::Sentinel { .. }) => {
                        std::cmp::Ordering::Greater
                    }
                    (EntryKind::Sentinel { bucket: b1 }, EntryKind::Sentinel { bucket: b2 }) => {
                        b1.cmp(b2)
                    }
                    (
                        EntryKind::Regular {
                            hash: h1, key: k1, ..
                        },
                        EntryKind::Regular {
                            hash: h2, key: k2, ..
                        },
                    ) => h1.cmp(h2).then_with(|| k1.cmp(k2)),
                }
            }
            ord => ord,
        }
    }
}

impl<K, V> SplitOrderedEntry<K, V> {
    #[inline]
    fn reverse_bits(n: usize) -> usize {
        n.reverse_bits()
    }

    fn new_sentinel(bucket: usize) -> Self {
        SplitOrderedEntry {
            split_key: Self::reverse_bits(bucket) & !1, // Clear LSB for sentinels
            kind: EntryKind::Sentinel { bucket },
        }
    }

    fn new_regular(hash: usize, key: K, value: V) -> Self {
        SplitOrderedEntry {
            split_key: Self::reverse_bits(hash) | 1, // Set LSB for regular entries
            kind: EntryKind::Regular {
                hash,
                key,
                value: Some(value),
            },
        }
    }

    fn new_search(hash: usize, key: K) -> Self {
        SplitOrderedEntry {
            split_key: Self::reverse_bits(hash) | 1, // Set LSB like regular entries
            kind: EntryKind::Regular {
                hash,
                key,
                value: None, // None indicates this is for searching
            },
        }
    }
}

#[doc = r#"Lock-free Split-Ordered HashMap using SortedList

Based on Shalev and Shavit's "Split-Ordered Lists: Lock-Free Extensible Hash Tables" (2003).
The key insight is that items are ordered by reverse-bit hash, allowing bucket splits
without moving items in the list.

# Bucket Architecture in Split-Ordered Hash Table

## Overview
Buckets are logical divisions of a single sorted linked list. Each bucket is marked
by a "sentinel" node that acts as a starting point for operations on that bucket.

## Key Concepts

### 1. Reverse-Bit Ordering
Items are ordered by the reverse of their hash bits, not by hash value:
- Hash: 0b0101 → Reverse: 0b1010
- This ensures items destined for future buckets are already in position

### 2. Bucket Sentinels
Each bucket has a sentinel node with:
- split_key = reverse_bits(bucket_index) with LSB cleared
- Regular entries have LSB set to 1, sentinels have LSB = 0
- This ensures sentinels always come before their bucket's items

### 3. Parent-Child Hierarchy
Buckets form a binary tree where parent(b) = b with highest bit cleared:

Bucket 0: '0000' -> parent: 0 (root)
Bucket 1: '0001' -> parent: 0 (clear bit 0)
Bucket 2: '0010' -> parent: 0 (clear bit 1)  
Bucket 3: '0011' -> parent: 1 (clear bit 1)
Bucket 4: '0100' -> parent: 0 (clear bit 2)
Bucket 5: '0101' -> parent: 1 (clear bit 2)
Bucket 6: '0110' -> parent: 2 (clear bit 2)
Bucket 7: '0111' -> parent: 3 (clear bit 2)


### 4. Bucket Splitting During Resize
When table doubles from N to 2N buckets:
- Bucket i splits into buckets i and i+N
- Items don't move in the list!
- Example: When growing from 4 to 8 buckets:
  - Bucket 0 splits into 0 and 4
  - Bucket 1 splits into 1 and 5
  - Items with (hash % 8)=4 were already positioned after items with (hash % 8=0) due to reverse-bit ordering

### 5. Lazy Sentinel Initialization
Sentinels are inserted only when first accessed:
1. Look up bucket 7 in the sentinel table.
2. On a miss, initialize its parent chain (3, 1, 0) as needed.
3. Insert sentinel 7 from parent 3, or find the sentinel another thread inserted.
4. Publish the permanent sentinel pointer in slot 7. Any caller can finish this step.

## Example Walkthrough

Table with 4 buckets, inserting key with hash=5:
1. Bucket = 5 % 4 = 1
2. Ensure sentinel 1 exists (parent is 0, which always exists)
3. Insert entry with split_key = reverse_bits(5) | 1

After resize to 8 buckets, same key:
1. Bucket = 5 % 8 = 5  
2. Ensure sentinel 5 exists (parent is 1, then 0)
3. Entry is already in correct position due to reverse-bit ordering

## Memory Layout Example

List structure with 8 buckets (after resize from 4):

HEAD -> S0 -> K(h=8) -> K(h=16) -> S4 -> K(h=4) -> S2 → K(h=2) -> S6 -> K(h=6) →
        S1 -> K(h=1) -> K(h=9)  -> S5 -> K(h=5) -> S3 → K(h=3) -> S7 -> K(h=7) → NULL

Where:
- Sn = Sentinel for bucket n
- K(h=x) = Key with hash value x
- Order is by reverse-bit value, not hash value

## Implementation Details

- Sentinel table: Pre-allocated array of pointers for O(1) bucket access
- Max buckets: Currently 65536 (2^16), pre-allocated
- Resize: Just increments logical bucket count, no data movement"#]
pub struct SplitOrderedHashMap<K, V, G: Guard, S = RandomState> {
    list: SortedList<SplitOrderedEntry<K, V>, G>,
    // A removal may be counted before its matching insertion.
    size: AtomicIsize,
    bucket_size: AtomicUsize,
    // Growth makes more slots in the preallocated table accessible.
    sentinel_table: Vec<AtomicPtr<SortedListNode<SplitOrderedEntry<K, V>>>>,
    hasher: S,
}

impl<K, V, G> SplitOrderedHashMap<K, V, G, RandomState>
where
    K: Hash + Eq + Ord + Clone,
    G: Reclaims<SplitOrderedEntry<K, V>>,
{
    pub fn new() -> Self
    where
        G: Default,
    {
        Self::with_hasher(RandomState::new())
    }

    /// Create a new map using `guard` for memory reclamation.
    ///
    /// Use this when the guard carries per-instance context (e.g. a
    /// domain-aware guard bound to a specific reclamation domain); every pin,
    /// deferral, and guarded reference of this map goes through it (the
    /// guard is stored in the map's inner sorted list).
    pub fn with_guard(guard: G) -> Self {
        Self::with_hasher_and_guard(RandomState::new(), guard)
    }
}

impl<K, V, G> Default for SplitOrderedHashMap<K, V, G, RandomState>
where
    K: Hash + Eq + Ord + Clone,
    G: Reclaims<SplitOrderedEntry<K, V>> + Default,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, G, S> SplitOrderedHashMap<K, V, G, S>
where
    K: Hash + Eq + Ord + Clone,
    G: Reclaims<SplitOrderedEntry<K, V>>,
    S: BuildHasher,
{
    pub fn with_hasher(hasher: S) -> Self
    where
        G: Default,
    {
        Self::with_hasher_and_capacity(hasher, INITIAL_BUCKETS)
    }

    /// Create a new map with a specific hasher and reclamation guard.
    /// See [`SplitOrderedHashMap::with_guard`].
    pub fn with_hasher_and_guard(hasher: S, guard: G) -> Self {
        Self::with_hasher_capacity_and_guard(hasher, INITIAL_BUCKETS, guard)
    }

    /// Creates a new split-ordered hashmap with specified hasher and initial capacity.
    /// Pre-allocates space for future growth to avoid reallocation during resize.
    /// The bucket count is clamped to 1..=65,536 and rounded up to a power of two.
    pub fn with_hasher_and_capacity(hasher: S, initial_buckets: usize) -> Self
    where
        G: Default,
    {
        Self::with_hasher_capacity_and_guard(hasher, initial_buckets, G::default())
    }

    /// Creates a map with a specific hasher, initial capacity, and
    /// reclamation guard.
    ///
    /// This combines the tuning control of
    /// [`SplitOrderedHashMap::with_hasher_and_capacity`] with the
    /// per-instance routing guarantee of
    /// [`SplitOrderedHashMap::with_hasher_and_guard`].
    pub fn with_hasher_capacity_and_guard(hasher: S, initial_buckets: usize, guard: G) -> Self {
        let list = SortedList::with_guard(guard);

        let initial_buckets = initial_buckets.clamp(1, MAX_BUCKETS).next_power_of_two();
        let root = {
            let _guard = SortedCollectionInternal::guard(&list).pin();
            // SAFETY: the list is pinned and exclusively owned during construction.
            unsafe { list.insert_from_internal(SplitOrderedEntry::new_sentinel(0), None) }
                .expect("the empty list must accept the root sentinel")
                .node_ptr()
        };
        let mut sentinel_table = Vec::with_capacity(MAX_BUCKETS);
        sentinel_table.push(AtomicPtr::new(root));
        sentinel_table.resize_with(MAX_BUCKETS, AtomicPtr::default);

        SplitOrderedHashMap {
            list,
            size: AtomicIsize::new(0),
            bucket_size: AtomicUsize::new(initial_buckets),
            sentinel_table,
            hasher,
        }
    }
}

impl<K, V, G, S> SplitOrderedHashMap<K, V, G, S>
where
    K: Hash + Eq + Ord + Clone,
    G: Guard,
    S: BuildHasher,
{
    fn hash_key(&self, key: &K) -> usize {
        self.hasher.hash_one(key) as usize
    }

    /// Returns the parent bucket for a given bucket index.
    /// Following the paper: parent is the bucket with highest bit cleared.
    /// For example: bucket 5 (101) -> parent 1 (001), bucket 6 (110) -> parent 2 (010)
    fn get_parent_bucket(bucket: usize) -> usize {
        if bucket == 0 {
            return 0;
        }
        // Find and clear the highest set bit
        let highest_bit = 1usize << (usize::BITS - 1 - bucket.leading_zeros());
        bucket & !highest_bit
    }

    /// Get or publish the permanent sentinel for this bucket.
    ///
    /// # Safety
    /// The caller must hold the list's read guard during traversal.
    unsafe fn get_bucket_sentinel(
        &self,
        bucket: usize,
    ) -> *mut SortedListNode<SplitOrderedEntry<K, V>> {
        let slot = &self.sentinel_table[bucket];
        let cached = slot.load(Ordering::Acquire);
        if !cached.is_null() {
            return cached;
        }

        // Slot zero is populated during construction. Each parent clears one set bit.
        let parent = Self::get_parent_bucket(bucket);
        // SAFETY: the caller's pin also covers initialization of the parent.
        let parent_ptr = unsafe { self.get_bucket_sentinel(parent) };
        let parent_pos = ListNodePosition::from_node(parent_ptr);
        // SAFETY: the parent belongs to this list and traversal is pinned.
        let pos = unsafe {
            self.list
                .insert_from_internal(SplitOrderedEntry::new_sentinel(bucket), Some(&parent_pos))
                .unwrap_or_else(|| {
                    let sentinel = SplitOrderedEntry::new_sentinel(bucket);
                    self.list
                        .find_from_internal(Some(&parent_pos), &sentinel, true)
                        .expect("a duplicate bucket sentinel stays in the list")
                })
        };
        // List insertion enforces uniqueness and sentinels are never removed.
        // Every contender publishes the same pointer, even if the inserter paused.
        let node = pos.node_ptr();
        slot.store(node, Ordering::Release);
        node
    }

    /// Returns the number of key-value pairs. The count is exact once inserts
    /// and removals finish. During a mutation it may lag behind the list.
    pub fn len(&self) -> usize {
        self.size.load(Ordering::Relaxed).max(0) as usize
    }

    /// Returns true if the map is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ============================================================================
// MapNode implementation for SortedListNode<SplitOrderedEntry<K, V>>
// ============================================================================

impl<K, V> MapNode<K, V> for SortedListNode<SplitOrderedEntry<K, V>>
where
    K: Eq,
{
    fn key(&self) -> &K {
        match &CollectionNode::key(self).kind {
            EntryKind::Regular { key, .. } => key,
            EntryKind::Sentinel { .. } => panic!("called key() on sentinel node"),
        }
    }

    fn value(&self) -> Option<&V> {
        match &CollectionNode::key(self).kind {
            EntryKind::Regular { value, .. } => value.as_ref(),
            EntryKind::Sentinel { .. } => None,
        }
    }
}

// ============================================================================
// MapCollection implementation for SplitOrderedHashMap
// ============================================================================

impl<K, V, G, S> MapCollectionInternal<K, V> for SplitOrderedHashMap<K, V, G, S>
where
    K: Hash + Eq + Ord + Clone,
    G: Guard,
    S: BuildHasher,
{
    type Guard = G;
    type Node = SortedListNode<SplitOrderedEntry<K, V>>;

    fn guard(&self) -> &G {
        // The map's reclamation guard is the one stored in its inner list —
        // every deferral of this map already goes through that instance.
        SortedCollectionInternal::guard(&self.list)
    }

    unsafe fn insert_internal(&self, key: K, value: V) -> Option<*mut Self::Node> {
        let hash = self.hash_key(&key);
        let bucket_size = self.bucket_size.load(Ordering::Acquire);
        let bucket = hash % bucket_size;

        // SAFETY: the map operation holds the list's read guard.
        let sentinel_ptr = unsafe { self.get_bucket_sentinel(bucket) };
        let sentinel_pos = ListNodePosition::from_node(sentinel_ptr);
        let new_entry = SplitOrderedEntry::new_regular(hash, key, value);

        // Try to insert - returns position if successful
        // SAFETY: guard pinned by caller (MapCollection::insert).
        if let Some(pos) = unsafe {
            self.list
                .insert_from_internal(new_entry, Some(&sentinel_pos))
        } {
            let size = self.size.fetch_add(1, Ordering::Relaxed) + 1;
            if bucket_size < MAX_BUCKETS && size >= (bucket_size * MAX_LOAD) as isize {
                // Another inserter may already have grown this generation.
                let _ = self.bucket_size.compare_exchange(
                    bucket_size,
                    bucket_size * 2,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
            }
            return Some(pos.node_ptr());
        }

        // Key already exists - return None (insert failed)
        None
    }

    unsafe fn remove_internal(&self, key: &K) -> Option<*mut Self::Node> {
        let hash = self.hash_key(key);
        let bucket = hash % self.bucket_size.load(Ordering::Acquire);

        // SAFETY: the map operation holds the list's read guard.
        let sentinel_ptr = unsafe { self.get_bucket_sentinel(bucket) };
        let sentinel_pos = ListNodePosition::from_node(sentinel_ptr);

        let search_entry = SplitOrderedEntry::new_search(hash, key.clone());

        // SAFETY: guard pinned by caller (MapCollection::remove).
        if let Some(pos) = unsafe {
            self.list
                .remove_from_internal(Some(&sentinel_pos), &search_entry)
        } {
            self.size.fetch_sub(1, Ordering::Relaxed);
            Some(pos.node_ptr())
        } else {
            None
        }
    }

    unsafe fn find_internal(&self, key: &K) -> Option<*mut Self::Node> {
        let hash = self.hash_key(key);
        let bucket = hash % self.bucket_size.load(Ordering::Acquire);

        // SAFETY: the map operation holds the list's read guard.
        let sentinel_ptr = unsafe { self.get_bucket_sentinel(bucket) };
        let sentinel_pos = ListNodePosition::from_node(sentinel_ptr);

        let search_entry = SplitOrderedEntry::new_search(hash, key.clone());

        // SAFETY: guard pinned by caller (MapCollection::find_and_apply / contains).
        unsafe {
            self.list
                .find_from_internal(Some(&sentinel_pos), &search_entry, true)
                .map(|pos| pos.node_ptr())
        }
    }

    unsafe fn apply_on_internal<F, R>(&self, node: *mut Self::Node, f: F) -> Option<R>
    where
        F: FnOnce(&K, &V) -> R,
    {
        if node.is_null() {
            return None;
        }

        let node = MarkedPtr::unmask(node);

        // SAFETY: the caller guarantees `node` came from this collection and is used
        // under the same continuous pin that produced the pointer. That pin protects
        // nodes returned by insert, find, or remove while their key/value is borrowed.
        // `MarkedPtr::unmask` above strips any mark bits, yielding a properly aligned
        // pointer.
        unsafe {
            let entry = CollectionNode::key(&*node);
            match &entry.kind {
                EntryKind::Regular {
                    key,
                    value: Some(v),
                    ..
                } => Some(f(key, v)),
                _ => None,
            }
        }
    }

    unsafe fn update_internal(&self, key: K, value: V) -> bool {
        let hash = self.hash_key(&key);
        let bucket = hash % self.bucket_size.load(Ordering::Acquire);
        // SAFETY: the map operation holds the list's read guard.
        let sentinel_ptr = unsafe { self.get_bucket_sentinel(bucket) };
        let sentinel_pos = ListNodePosition::from_node(sentinel_ptr);
        let entry = SplitOrderedEntry::new_regular(hash, key, value);
        // SAFETY: guard pinned by caller (MapCollection::update). The replaced node is
        // unlinked AND retired internally by the inner list's node-replacement update.
        unsafe {
            SortedCollectionInternal::update_internal(&self.list, Some(&sentinel_pos), entry)
                .is_some()
        }
    }

    unsafe fn len_internal(&self) -> usize {
        self.len()
    }
}

impl<K, V, G, S> MapCollection<K, V> for SplitOrderedHashMap<K, V, G, S>
where
    K: Hash + Eq + Ord + Clone,
    G: Guard,
    S: BuildHasher,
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
        let _guard = self.guard().pin();
        // SAFETY: guard pinned above. The inner SortedList backend owns
        // retirement, and the returned node remains valid under this pin.
        let node = unsafe { MapCollectionInternal::remove_internal(self, key) }?;
        // SAFETY: `node` came from this collection and remains guard-protected.
        unsafe { MapCollectionInternal::apply_on_internal(self, node, |_, value| value.clone()) }
    }

    fn update(&self, key: K, value: V) -> bool {
        facade::update::<Self, K, V>(self, key, value)
    }

    fn len(&self) -> usize {
        SplitOrderedHashMap::len(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_structures::SortedCollection;
    use crate::guard::DeferredGuard;
    use std::{sync::Arc, thread};

    type DeferredHashMap<K, V> = SplitOrderedHashMap<K, V, DeferredGuard>;

    #[test]
    fn accepts_non_clone_values_and_moves_the_inserted_key() {
        struct Payload(u32);

        let map = DeferredHashMap::<String, Payload>::new();
        let key = String::from("payload");
        let original_buffer = key.as_ptr();
        assert!(map.insert(key, Payload(1)));

        let lookup = String::from("payload");
        assert_eq!(
            map.find_and_apply(&lookup, |key, value| (key.as_ptr(), value.0)),
            Some((original_buffer, 1))
        );
        assert!(map.update(lookup.clone(), Payload(2)));
        assert_eq!(map.find_and_apply(&lookup, |_, value| value.0), Some(2));
    }

    #[test]
    fn constructor_bounds_bucket_count_before_rounding() {
        for (requested, expected) in [(0, 1), (3, 4), (32, 32), (usize::MAX, MAX_BUCKETS)] {
            let map = DeferredHashMap::with_hasher_and_capacity(RandomState::new(), requested);
            assert_eq!(map.bucket_size.load(Ordering::Relaxed), expected);
            assert!(map.insert(123, 456));
            assert_eq!(map.get(&123), Some(456));
        }
    }

    #[test]
    fn lookup_publishes_an_already_linked_sentinel() {
        let map =
            DeferredHashMap::<usize, usize>::with_hasher_and_capacity(RandomState::new(), 128);
        SortedCollectionInternal::guard(&map.list).pin();
        for bucket in [31, 32, 63, 64, 65] {
            // Simulate an initializer paused between linking the sentinel and
            // storing the pointer in the table. The caller below must finish alone.
            // SAFETY: the list is pinned throughout and the sentinel stays linked.
            let pos = unsafe {
                map.list
                    .insert_from_internal(SplitOrderedEntry::new_sentinel(bucket), None)
            }
            .unwrap();
            assert!(map.sentinel_table[bucket].load(Ordering::Acquire).is_null());
            // SAFETY: covered by the same pin.
            assert_eq!(unsafe { map.get_bucket_sentinel(bucket) }, pos.node_ptr());
            assert_eq!(
                map.sentinel_table[bucket].load(Ordering::Acquire),
                pos.node_ptr()
            );
        }
    }

    #[test]
    fn keys_remain_reachable_after_growth_from_requested_capacity_three() {
        use std::hash::{BuildHasherDefault, Hasher};

        #[derive(Default)]
        struct HashFour;
        impl Hasher for HashFour {
            fn finish(&self) -> u64 {
                4
            }
            fn write(&mut self, _: &[u8]) {}
        }

        let map = SplitOrderedHashMap::<usize, usize, DeferredGuard, _>::with_hasher_and_capacity(
            BuildHasherDefault::<HashFour>::default(),
            3,
        );
        for key in 0..16 {
            assert!(map.insert(key, key));
        }
        for key in 0..16 {
            assert!(map.contains(&key));
            assert!(!map.insert(key, 42));
            assert!(map.update(key, 42));
            assert_eq!(map.remove(&key), Some(42));
        }
        assert!(map.is_empty());
    }

    #[test]
    fn removal_can_be_counted_before_the_matching_insertion() {
        let map = DeferredHashMap::new();
        // Pause the insertion after publication but before it increments size.
        let entry = SplitOrderedEntry::new_regular(map.hash_key(&7), 7, 9);
        assert!(map.list.insert(entry));
        assert_eq!(map.remove(&7), Some(9));
        assert_eq!(map.len(), 0);
        map.size.fetch_add(1, Ordering::Relaxed);
        assert_eq!(map.len(), 0);
        assert!(map.insert(8, 10));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn test_basic_operations() {
        let map: DeferredHashMap<i32, &str> = DeferredHashMap::new();

        // Test insertions
        assert!(map.insert(5, "five"));
        assert!(map.insert(3, "three"));
        assert!(map.insert(7, "seven"));

        // Test get
        assert_eq!(map.get(&5), Some("five"));
        assert_eq!(map.get(&3), Some("three"));
        assert_eq!(map.get(&7), Some("seven"));
        assert!(map.get(&10).is_none());

        // Test update (insert returns false if key exists)
        assert!(!map.insert(5, "FIVE")); // Key exists, so update happens but returns false
        // For update, we need to remove then insert
        map.remove(&5);
        assert!(map.insert(5, "FIVE"));
        assert_eq!(map.get(&5), Some("FIVE"));

        // Test contains
        assert!(map.contains(&5));
        assert!(map.contains(&3));
        assert!(map.contains(&7));
        assert!(!map.contains(&10));

        // Test removal
        assert_eq!(map.remove(&3), Some("three"));
        assert!(!map.contains(&3));
        assert_eq!(map.remove(&3), None);

        // Test size
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn test_concurrent_insertions() {
        let map: Arc<DeferredHashMap<usize, usize>> = Arc::new(DeferredHashMap::new());
        let num_threads = 16;
        let items_per_thread = 1000;

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let map = Arc::clone(&map);
                thread::spawn(move || {
                    for i in 0..items_per_thread {
                        let key = t * items_per_thread + i;
                        map.insert(key, key * 2);
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(map.len(), num_threads * items_per_thread);

        for i in 0..(num_threads * items_per_thread) {
            assert_eq!(
                map.get(&i),
                Some(i * 2),
                "Missing or wrong value for key: {}",
                i
            );
        }
    }

    #[test]
    fn test_simple_concurrent() {
        let map: Arc<DeferredHashMap<usize, usize>> = Arc::new(DeferredHashMap::new());

        // Just two threads, fewer operations
        let h1 = {
            let map = Arc::clone(&map);
            thread::spawn(move || {
                for i in 0..10 {
                    map.insert(i, i);
                }
            })
        };

        let h2 = {
            let map = Arc::clone(&map);
            thread::spawn(move || {
                for i in 5..15 {
                    map.insert(i, i);
                }
            })
        };

        h1.join().unwrap();
        h2.join().unwrap();
    }

    #[test]
    fn test_concurrent_mixed() {
        let map: Arc<DeferredHashMap<usize, usize>> = Arc::new(DeferredHashMap::new());
        let num_threads = 6;
        let num_operations = 1000;

        // Pre-populate
        for i in 0..100 {
            map.insert(i, i * 10);
        }

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let map = Arc::clone(&map);
                thread::spawn(move || {
                    for i in 0..num_operations {
                        let key = (t * num_operations + i) % 200;

                        match i % 3 {
                            0 => {
                                map.insert(key, key * 10);
                            }
                            1 => {
                                let _ = map.get(&key);
                            }
                            2 => {
                                map.remove(&key);
                            }
                            _ => unreachable!(),
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        println!("Final map size: {}", map.len());
    }

    #[test]
    fn test_update_basic() {
        let map: DeferredHashMap<i32, &str> = DeferredHashMap::new();

        // Update on missing key returns false
        assert!(!map.update(1, "one"));

        // Insert, then update
        assert!(map.insert(1, "one"));
        assert!(map.update(1, "ONE"));
        assert_eq!(map.get(&1), Some("ONE"));

        // Len unchanged after update
        assert_eq!(map.len(), 1);

        // Update again
        assert!(map.update(1, "uno"));
        assert_eq!(map.get(&1), Some("uno"));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn test_update_value_replacement() {
        let map: DeferredHashMap<String, String> = DeferredHashMap::new();

        map.insert("key".to_string(), "old".to_string());
        assert_eq!(map.get(&"key".to_string()), Some("old".to_string()));

        assert!(map.update("key".to_string(), "new".to_string()));
        assert_eq!(map.get(&"key".to_string()), Some("new".to_string()));

        // Key still exists, len unchanged
        assert!(map.contains(&"key".to_string()));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn test_update_after_remove() {
        let map: DeferredHashMap<i32, i32> = DeferredHashMap::new();

        map.insert(1, 100);
        map.remove(&1);

        // Update on removed key returns false
        assert!(!map.update(1, 200));
        assert!(!map.contains(&1));
    }

    #[test]
    fn test_update_multiple_keys() {
        let map: DeferredHashMap<i32, &str> = DeferredHashMap::new();

        for i in 0..100 {
            map.insert(i, "old");
        }

        // Update every other key
        for i in (0..100).step_by(2) {
            assert!(map.update(i, "new"));
        }

        // Verify
        for i in 0..100 {
            if i % 2 == 0 {
                assert_eq!(map.get(&i), Some("new"), "key {} should be updated", i);
            } else {
                assert_eq!(map.get(&i), Some("old"), "key {} should be unchanged", i);
            }
        }
        assert_eq!(map.len(), 100);
    }

    #[test]
    fn test_concurrent_update() {
        let map: Arc<DeferredHashMap<usize, usize>> = Arc::new(DeferredHashMap::new());
        let num_keys = 100;
        let num_threads = 8;
        let updates_per_thread = 1000;

        // Pre-populate
        for i in 0..num_keys {
            map.insert(i, 0);
        }

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let map = Arc::clone(&map);
                thread::spawn(move || {
                    for i in 0..updates_per_thread {
                        let key = i % num_keys;
                        map.update(key, t * updates_per_thread + i);
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        // All keys should still exist with some value
        assert_eq!(map.len(), num_keys);
        for i in 0..num_keys {
            assert!(map.contains(&i), "key {} should still exist", i);
        }
    }

    #[test]
    fn test_concurrent_update_insert_remove() {
        // Mix update with insert and remove to test interaction
        let map: Arc<DeferredHashMap<usize, usize>> = Arc::new(DeferredHashMap::new());
        let num_keys = 50;
        let num_threads = 12;
        let ops_per_thread = 5000;

        // Pre-populate half the keys
        for i in 0..num_keys / 2 {
            map.insert(i, i);
        }

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let map = Arc::clone(&map);
                thread::spawn(move || {
                    for i in 0..ops_per_thread {
                        let key = (t * ops_per_thread + i) % num_keys;
                        match i % 4 {
                            0 => {
                                map.insert(key, i);
                            }
                            1 => {
                                map.update(key, i * 10);
                            }
                            2 => {
                                let _ = map.get(&key);
                            }
                            3 => {
                                map.remove(&key);
                            }
                            _ => unreachable!(),
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        // Should not panic or hang — verify structural integrity
        let len = map.len();
        assert!(len <= num_keys, "len {} should be <= {}", len, num_keys);
    }

    #[test]
    fn test_contended_remove_and_update_stay_within_bucket_sentinel() {
        // Regression test: when `SortedList::unlink_marked_node` hits CAS
        // contention on `original_pred`, `SplitOrderedHashMap::remove` and
        // `update` must restart from the bucket sentinel (O(bucket)) instead of
        // rescanning from the global HEAD (O(total entries)).
        //
        // Proof mechanism: place a marked decoy node in bucket 0 (front of the
        // backing list) and run a contended remove & update in bucket 1 (second
        // half of the split-ordered list). Because `unlink_marked_node` help-snips
        // any marked node it crosses, leaving the bucket-0 decoy untouched proves
        // recovery started at bucket 1's sentinel rather than global HEAD.
        use std::cell::RefCell;
        use std::hash::{BuildHasher, Hasher};
        use std::sync::atomic::AtomicBool;

        #[derive(Clone, Default)]
        struct IdentityBuildHasher;
        struct IdentityHasher(u64);

        impl Hasher for IdentityHasher {
            fn finish(&self) -> u64 {
                self.0
            }
            fn write(&mut self, _bytes: &[u8]) {
                unreachable!("only write_usize is used");
            }
            fn write_usize(&mut self, i: usize) {
                self.0 = i as u64;
            }
        }

        impl BuildHasher for IdentityBuildHasher {
            type Hasher = IdentityHasher;
            fn build_hasher(&self) -> Self::Hasher {
                IdentityHasher(0)
            }
        }

        thread_local! {
            static ON_EQ_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
        }

        #[derive(Clone, Debug, Eq, Ord, PartialOrd)]
        struct HookKey(usize);

        impl Hash for HookKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                state.write_usize(self.0);
            }
        }

        impl PartialEq for HookKey {
            fn eq(&self, other: &Self) -> bool {
                let matched = self.0 == other.0;
                if matched && let Some(hook) = ON_EQ_HOOK.with(|slot| slot.borrow_mut().take()) {
                    hook();
                }
                matched
            }
        }

        let map: Arc<SplitOrderedHashMap<HookKey, usize, DeferredGuard, IdentityBuildHasher>> =
            Arc::new(SplitOrderedHashMap::with_hasher(IdentityBuildHasher));

        // Bucket 0 (reverse_bits(0) == 0): decoy key 0 at the front of the list.
        // Bucket 1 (hash % 16 == 1): split-order is sentinel(1) < 1 < 33 < 17
        // because reverse_bits(1) < reverse_bits(33) < reverse_bits(17).
        assert!(map.insert(HookKey(0), 0));
        assert!(map.insert(HookKey(17), 170));

        SortedCollectionInternal::guard(&map.list).pin();
        // SAFETY: single-threaded test; DeferredGuard defers frees until drop.
        let (bucket0_sentinel, decoy_node, bucket1_sentinel) = unsafe {
            let s0 = map.get_bucket_sentinel(0);
            let s1 = map.get_bucket_sentinel(1);
            let decoy = (*s0).test_get_next();
            assert!(!decoy.is_null());
            // Mark decoy in bucket 0 without unlinking it.
            (*decoy).test_mark_delete();
            (s0, decoy, s1)
        };

        // 1. Contended `update` in bucket 1: on the `curr.key() == key` check,
        //    insert key 33 (reverse_bits(33) < reverse_bits(17)) between bucket-1
        //    sentinel (`original_pred`) and key 17, forcing `unlink_marked_node`'s
        //    fast-path CAS to fail and enter recovery.
        let old_node_17 = unsafe { (*bucket1_sentinel).test_get_next() };
        assert!(!old_node_17.is_null());
        let upd_hook_fired = Arc::new(AtomicBool::new(false));
        let upd_hook_fired_clone = Arc::clone(&upd_hook_fired);
        let m_hook = Arc::clone(&map);
        ON_EQ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                upd_hook_fired_clone.store(true, Ordering::Relaxed);
                assert!(m_hook.insert(HookKey(33), 330));
            }));
        });
        assert!(map.update(HookKey(17), 171));
        assert!(
            upd_hook_fired.load(Ordering::Relaxed),
            "contended update hook must fire to invalidate original_pred"
        );
        // Check raw list links BEFORE any public lookup:
        // - bucket-0 decoy untouched (recovery stayed within bucket 1),
        // - bucket1_sentinel -> node_33 -> new_node_17 (proving `original_pred`
        //   changed from `old_node_17` to `node_33` and recovery unlinked
        //   `old_node_17` past `node_33`).
        // SAFETY: single-threaded test; nodes are kept live by DeferredGuard.
        let (node_33, new_node_17) = unsafe {
            assert_eq!(
                (*bucket0_sentinel).test_get_next(),
                decoy_node,
                "contended update in bucket 1 must recover from bucket 1 sentinel, not global HEAD"
            );
            let n33 = (*bucket1_sentinel).test_get_next();
            assert!(!n33.is_null() && !std::ptr::eq(n33, old_node_17));
            assert_eq!(MapNode::key(&*n33), &HookKey(33));
            let n17 = (*n33).test_get_next();
            assert!(!n17.is_null() && !std::ptr::eq(n17, old_node_17));
            assert_eq!(MapNode::key(&*n17), &HookKey(17));
            (n33, n17)
        };
        assert_eq!(map.get(&HookKey(17)), Some(171));
        assert_eq!(map.get(&HookKey(33)), Some(330));

        // 2. Contended `remove` in bucket 1: insert key 1
        //    (reverse_bits(1) < reverse_bits(33)) between bucket-1 sentinel and
        //    key 33, forcing `remove`'s `unlink_marked_node` into recovery.
        let rem_hook_fired = Arc::new(AtomicBool::new(false));
        let rem_hook_fired_clone = Arc::clone(&rem_hook_fired);
        let m_hook2 = Arc::clone(&map);
        ON_EQ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                rem_hook_fired_clone.store(true, Ordering::Relaxed);
                assert!(m_hook2.insert(HookKey(1), 10));
            }));
        });
        assert_eq!(map.remove(&HookKey(33)), Some(330));
        assert!(
            rem_hook_fired.load(Ordering::Relaxed),
            "contended remove hook must fire to invalidate original_pred"
        );
        // Check raw list links BEFORE any public lookup:
        // - bucket-0 decoy still untouched,
        // - bucket1_sentinel -> node_1 -> new_node_17 (proving recovery walked
        //   past `node_1` and unlinked `node_33`).
        // SAFETY: single-threaded test; nodes are kept live by DeferredGuard.
        unsafe {
            assert_eq!(
                (*bucket0_sentinel).test_get_next(),
                decoy_node,
                "contended remove in bucket 1 must recover from bucket 1 sentinel, not global HEAD"
            );
            let n1 = (*bucket1_sentinel).test_get_next();
            assert!(!n1.is_null() && !std::ptr::eq(n1, node_33));
            assert_eq!(MapNode::key(&*n1), &HookKey(1));
            assert_eq!(
                (*n1).test_get_next(),
                new_node_17,
                "recovery must unlink node 33 directly behind newly inserted node 1"
            );
        }
        assert!(!map.contains(&HookKey(33)));
        assert_eq!(map.get(&HookKey(1)), Some(10));

        // Clean up the bucket-0 decoy so `SortedList::drop` sees no marked nodes.
        assert!(!map.contains(&HookKey(0)));
        // SAFETY: `contains(&HookKey(0))` snipped `decoy_node` from bucket 0.
        unsafe {
            assert_ne!((*bucket0_sentinel).test_get_next(), decoy_node);
            CollectionNode::dealloc_ptr(decoy_node);
        }
    }

    #[test]
    fn test_concurrent_lazy_sentinel_initialization_after_growth() {
        // Multi-threaded regression test (w-82f4a5d1a4cc): many threads race to
        // initialize uninitialized bucket sentinels right after table growth.
        // Verifies that each initialized bucket slot holds one unique sentinel
        // (no duplicate sentinels in the backing SortedList) and zero keys are lost.
        use std::collections::HashSet;
        use std::sync::Barrier;

        let map: Arc<DeferredHashMap<usize, usize>> = Arc::new(
            DeferredHashMap::with_hasher_and_capacity(RandomState::new(), 4),
        );

        // Seed enough keys to trigger growth while leaving most upper buckets
        // uninitialized until the barrier releases.
        let seed_keys = 128usize;
        for k in 0..seed_keys {
            assert!(map.insert(k, k * 10));
        }
        let buckets_after_seed = map.bucket_size.load(Ordering::Acquire);
        assert!(
            buckets_after_seed > 4,
            "map must have grown past initial capacity 4 (got {buckets_after_seed})"
        );

        let num_threads = 8usize;
        let keys_per_thread = 128usize;
        let barrier = Arc::new(Barrier::new(num_threads));
        let mut handles = Vec::with_capacity(num_threads);

        for tid in 0..num_threads {
            let map = Arc::clone(&map);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                // Hammer overlapping uninitialized bucket lookups and disjoint inserts
                // simultaneously across all threads.
                for i in 0..keys_per_thread {
                    let probe = seed_keys + ((i * 7 + tid) % (num_threads * keys_per_thread));
                    let _ = map.get(&probe);
                    let key = seed_keys + tid * keys_per_thread + i;
                    assert!(map.insert(key, key * 10), "unique key {key} must insert");
                }
            }));
        }

        for h in handles {
            h.join().expect("sentinel-race worker panicked");
        }

        // Verify every seeded and concurrently inserted key is present with exact value.
        let total_keys = seed_keys + num_threads * keys_per_thread;
        assert_eq!(map.len(), total_keys);
        for k in 0..total_keys {
            assert_eq!(map.get(&k), Some(k * 10), "missing or corrupted key {k}");
        }

        // Verify sentinel uniqueness: every initialized slot in `sentinel_table`
        // must point to a distinct sentinel node matching its bucket's split key,
        // and the backing list must contain no duplicate sentinels.
        let bucket_count = map.bucket_size.load(Ordering::Acquire);
        let mut table_ptrs = HashSet::new();
        for (bucket, slot) in map.sentinel_table.iter().enumerate().take(bucket_count) {
            let ptr = slot.load(Ordering::Acquire);
            if !ptr.is_null() {
                assert!(
                    table_ptrs.insert(ptr as usize),
                    "duplicate sentinel pointer published across bucket slots"
                );
                // SAFETY: DeferredGuard keeps all sentinel nodes alive until map drop.
                let entry = unsafe { CollectionNode::key(&*ptr) };
                match entry.kind {
                    EntryKind::Sentinel { bucket: b } => {
                        assert_eq!(
                            b, bucket,
                            "bucket {bucket} slot holds sentinel for bucket {b}"
                        );
                    }
                    EntryKind::Regular { .. } => {
                        panic!("bucket {bucket} slot must hold a sentinel");
                    }
                }
                assert_eq!(
                    entry.split_key,
                    SplitOrderedEntry::<usize, usize>::reverse_bits(bucket) & !1,
                    "bucket {bucket} sentinel has wrong split_key"
                );
            }
        }

        let mut list_sentinels = HashSet::new();
        for item in map.list.iter() {
            if let EntryKind::Sentinel { bucket } = item.kind {
                assert!(
                    list_sentinels.insert(bucket),
                    "duplicate sentinel for bucket {bucket} found in backing SortedList",
                );
            }
        }
        assert!(
            list_sentinels.len() >= table_ptrs.len(),
            "every published sentinel slot must appear in the backing list"
        );
    }
}
