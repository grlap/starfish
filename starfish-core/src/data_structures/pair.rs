//! Key-value pair wrapper for sorted collections.
//!
//! Provides `Pair<K, V>` which implements `Ord`/`Eq` by key only, carrying `V` inline.
//! Used as the inline-value map payload for `SortedList`, `SkipTrie`, and `SkipList<Pair<K, V>>`
//! (all three use epoch-safe node-replacement UPDATE; see
//! `starfish-crossbeam/tests/sorted_list_map_epoch.rs`, `skip_trie_map_epoch.rs`, and
//! `skip_list_pair_epoch.rs` — their iterators skip a node's same-key UPDATE replacement, so
//! iteration is duplicate-free too).
//!
//! For `SkipList`, [`MapEntry`](super::map_entry::MapEntry) provides an alternative value-CAS
//! map backend (value behind an `AtomicPtr`, single-CAS UPDATE with no node replacement or
//! `UPDATE_MARK`). Choose `SkipList<Pair<K, V>>` for inline value locality or
//! `SkipList<MapEntry<K, V>>` for update-heavy workloads that avoid node replacement.

use std::borrow::Borrow;

/// A key-value pair that compares and orders only by key.
///
/// Lets `SortedList`, `SkipTrie`, and `SkipList` act as an inline-value key-value map: the
/// collection orders by `K`, and `V` is carried inline as payload. (`SkipList` also supports
/// [`MapEntry`](super::map_entry::MapEntry) for value-CAS updates without node replacement.)
///
/// # Example
/// ```ignore
/// use starfish_core::data_structures::{Pair, SortedCollection};
/// use starfish_core::data_structures::sorted::sorted_list::SortedList;
///
/// let map: SortedList<Pair<String, i64>, DeferredGuard> = SortedList::new();
/// map.insert(Pair::new("alice".into(), 100));
/// ```
#[derive(Debug, Clone)]
pub struct Pair<K, V> {
    pub key: K,
    pub value: V,
}

impl<K, V> Pair<K, V> {
    #[inline]
    pub fn new(key: K, value: V) -> Self {
        Pair { key, value }
    }
}

impl<K: PartialEq, V> PartialEq for Pair<K, V> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<K: Eq, V> Eq for Pair<K, V> {}

impl<K: PartialOrd, V> PartialOrd for Pair<K, V> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.key.partial_cmp(&other.key)
    }
}

impl<K: Ord, V> Ord for Pair<K, V> {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

impl<K: Default, V: Default> Default for Pair<K, V> {
    fn default() -> Self {
        Pair {
            key: K::default(),
            value: V::default(),
        }
    }
}

impl<K, V> Borrow<K> for Pair<K, V> {
    #[inline]
    fn borrow(&self) -> &K {
        &self.key
    }
}
