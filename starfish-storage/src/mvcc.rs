//! A [`VersionIndex`] stores at most one immutable [`MvccEntry`] per user key
//! and writer transaction. [`MvccKey`] places the user key first and stores
//! the complemented writer ID second, so keys sort in ascending order and
//! writer IDs within each key sort in descending order.
//!
//! An [`MvccValue`] of `None` records a deletion. The transaction engine
//! determines visibility from commit order, which can differ from ID order.

use core::fmt;
use core::ops::{Bound, Deref};
use starfish_core::data_structures::Pair;

/// One version, ordered by user key ascending and writer ID descending.
///
/// The field order and complemented ID give the derived ordering. Transactions
/// can commit out of ID order, so the first entry need not be the visible one.
///
/// ```
/// use starfish_storage::MvccKey;
///
/// let group = MvccKey::first("a")..=MvccKey::last("a");
/// assert!(group.contains(&MvccKey::new("a", 42)));
/// assert!(MvccKey::new("a", 42) < MvccKey::new("a", 7));
/// assert!(!group.contains(&MvccKey::first("b")));
/// ```
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub struct MvccKey<K> {
    /// User key shared by the versions in this group.
    pub key: K,
    version: u64,
}

impl<K: fmt::Debug> fmt::Debug for MvccKey<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MvccKey")
            .field("key", &self.key)
            .field("txn_id", &self.txn_id())
            .finish()
    }
}

impl<K> MvccKey<K> {
    /// Identifies the final write to `key` by `txn_id`.
    pub fn new(key: K, txn_id: u64) -> Self {
        Self {
            key,
            version: !txn_id,
        }
    }

    /// Returns the original writer ID.
    pub fn txn_id(&self) -> u64 {
        !self.version
    }

    /// First possible version of `key`, including a real write by `u64::MAX`.
    pub fn first(key: K) -> Self {
        Self::new(key, u64::MAX)
    }

    /// Last possible version of `key`, including a real write by transaction zero.
    pub fn last(key: K) -> Self {
        Self::new(key, 0)
    }
}

/// A stored `None` is a tombstone. A missing version yields no entry at all.
pub type MvccValue<V> = Option<V>;

/// A version and its payload. [`Pair`] compares only the composite key,
/// so `V` needs no ordering or equality implementation.
pub type MvccEntry<K, V> = Pair<MvccKey<K>, MvccValue<V>>;

/// An ordered index shared by the tasks or threads allowed by its adapter.
///
/// Each operation borrows the index. Implementations choose how to protect
/// returned entries and may impose their own thread and lifetime bounds.
/// Keep each key's ordering stable as long as the index or a cursor can
/// compare or return it. This includes prefetched entries after deletion
/// and keys exposed through retained handles. Range endpoints must keep
/// their ordering for the entire scan.
///
/// The engine keeps versions and commit metadata needed by registered
/// snapshots available.
///
/// An interrupted mutation can already have taken effect. Before retrying
/// cleanup, let outstanding attempts settle and check the exact key again.
///
/// # Examples
///
/// Record a user deletion by inserting a tombstone. Use both inclusive
/// endpoints to scan all versions of the key, including tombstones and
/// pending writes.
///
/// ```
/// use starfish_storage::{MvccEntry, MvccKey, VersionIndex};
/// use std::ops::Bound::Included;
///
/// fn record_delete(index: &impl VersionIndex<u32, String>, key: u32, tx: u64) -> bool {
///     index.insert(MvccEntry::new(MvccKey::new(key, tx), None))
/// }
///
/// fn versions<I: VersionIndex<u32, String>>(index: &I, key: u32) -> I::Iter<'_> {
///     index.range(Included(MvccKey::first(key)), Included(MvccKey::last(key)))
/// }
/// ```
///
/// To look up one exact version, use its composite key for both endpoints.
/// The returned handle survives the temporary iterator.
///
/// ```
/// use starfish_storage::{MvccKey, VersionIndex};
/// use std::ops::Bound::Included;
///
/// fn exact<I: VersionIndex<u32, String>>(index: &I, key: MvccKey<u32>)
///     -> Option<I::EntryRef<'_>>
/// {
///     index.range(Included(key), Included(key)).next()
/// }
/// ```
pub trait VersionIndex<K: Ord, V> {
    /// Protects one immutable entry independently of the iterator, even
    /// after another operation removes it from the index.
    type EntryRef<'a>: Deref<Target = MvccEntry<K, V>>
    where
        Self: 'a,
        K: 'a,
        V: 'a;

    /// Yields protected entries in strictly increasing composite key order.
    type Iter<'a>: Iterator<Item = Self::EntryRef<'a>>
    where
        Self: 'a,
        K: 'a,
        V: 'a;

    /// Returns true when installing an absent composite key, including
    /// one removed by [`delete`](Self::delete). If the key is present,
    /// returns false and leaves its payload intact, including a tombstone.
    fn insert(&self, entry: MvccEntry<K, V>) -> bool;

    /// Removes just this version from fresh lookups for cleanup or compaction.
    /// Returns true if this call removed it and false if it was already absent.
    /// Reinserting the key leaves existing handles to the old entry intact.
    /// The collection owns physical unlinking and eventual reclamation.
    /// To record a user delete, insert a new tombstone instead.
    fn delete(&self, key: &MvccKey<K>) -> bool;

    /// Scans all matching versions, including tombstones, without filtering
    /// by transaction status. Unbounded ends impose no limit. Reversed bounds
    /// and equal bounds with either end excluded produce an empty iterator.
    ///
    /// A scan must include every matching version present throughout the
    /// scan. Overlapping inserts and deletes may or may not be observed.
    /// A cursor may return a previously fetched entry after its deletion.
    fn range<'a>(&'a self, start: Bound<MvccKey<K>>, end: Bound<MvccKey<K>>) -> Self::Iter<'a>
    where
        K: 'a,
        V: 'a;
}
