//! Test adapter shared by the system-allocator and reactor-domain binaries.
//! Use the sorted collection API so a duplicate never replaces a version.

use starfish_core::data_structures::{SkipList, SortedCollection, SortedCollectionRange};
use starfish_core::{Guard, Reclaims};
use starfish_storage::{MvccEntry, MvccKey, VersionIndex};
use std::ops::Bound;

type Endpoint<K, V> = Bound<MvccEntry<K, V>>;

pub struct ListIndex<K, V, G: Guard>(SkipList<MvccEntry<K, V>, G>);

impl<K: Ord, V, G: Reclaims<MvccEntry<K, V>>> ListIndex<K, V, G> {
    pub fn with_guard(guard: G) -> Self {
        Self(SkipList::with_guard(guard))
    }
}

impl<K: Ord + Clone, V, G: Guard> VersionIndex<K, V> for ListIndex<K, V, G> {
    type EntryRef<'a>
        = G::GuardedRef<'a, MvccEntry<K, V>>
    where
        Self: 'a;
    type Iter<'a>
        = SortedCollectionRange<
        'a,
        MvccEntry<K, V>,
        SkipList<MvccEntry<K, V>, G>,
        (Endpoint<K, V>, Endpoint<K, V>),
    >
    where
        Self: 'a;

    fn insert(&self, entry: MvccEntry<K, V>) -> bool {
        self.0.insert(entry)
    }

    fn delete(&self, key: &MvccKey<K>) -> bool {
        self.0.delete(&MvccEntry::new(key.clone(), None))
    }

    fn range<'a>(&'a self, start: Bound<MvccKey<K>>, end: Bound<MvccKey<K>>) -> Self::Iter<'a>
    where
        K: 'a,
        V: 'a,
    {
        let probe = |key| MvccEntry::new(key, None);
        self.0.range((start.map(probe), end.map(probe)))
    }
}
