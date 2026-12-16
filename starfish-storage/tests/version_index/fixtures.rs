//! Test fixtures for local and deferred reads, including borrowed data.

use super::list::ListIndex;
use starfish_core::DeferredGuard;
use starfish_storage::{MvccEntry, MvccKey, VersionIndex};
use std::cell::RefCell;
use std::ops::{Bound, RangeBounds};
use std::rc::Rc;

/// Each cursor borrows the vector only while fetching its next entry.
pub struct Local<K, V>(RefCell<Vec<Rc<MvccEntry<K, V>>>>);

impl<K, V> Local<K, V> {
    pub fn new() -> Self {
        Self(RefCell::new(Vec::new()))
    }
}

pub struct LocalCursor<'a, K, V> {
    index: &'a Local<K, V>,
    bounds: (Bound<MvccKey<K>>, Bound<MvccKey<K>>),
    last: Option<Rc<MvccEntry<K, V>>>,
}

impl<K: Ord, V> Iterator for LocalCursor<'_, K, V> {
    type Item = Rc<MvccEntry<K, V>>;

    fn next(&mut self) -> Option<Self::Item> {
        // A retained key gives us an exclusive resume point even if the
        // previous entry was removed. No key or payload cloning is needed.
        let next = {
            let entries = self.index.0.borrow();
            let start = self
                .last
                .as_ref()
                .map_or(0, |last| entries.partition_point(|row| row.key <= last.key));
            entries[start..]
                .iter()
                .find(|row| self.bounds.contains(&row.key))
                .cloned()
        };
        self.last = next.clone();
        next
    }
}

impl<K: Ord, V> VersionIndex<K, V> for Local<K, V> {
    type EntryRef<'a>
        = Rc<MvccEntry<K, V>>
    where
        Self: 'a;
    type Iter<'a>
        = std::iter::Fuse<LocalCursor<'a, K, V>>
    where
        Self: 'a;

    fn insert(&self, entry: MvccEntry<K, V>) -> bool {
        let mut entries = self.0.borrow_mut();
        let Err(at) = entries.binary_search_by(|row| row.key.cmp(&entry.key)) else {
            return false;
        };
        entries.insert(at, Rc::new(entry));
        true
    }

    fn delete(&self, key: &MvccKey<K>) -> bool {
        let mut entries = self.0.borrow_mut();
        let Ok(at) = entries.binary_search_by(|row| row.key.cmp(key)) else {
            return false;
        };
        let removed = entries.remove(at);
        drop(entries);
        drop(removed);
        true
    }

    fn range<'a>(&'a self, start: Bound<MvccKey<K>>, end: Bound<MvccKey<K>>) -> Self::Iter<'a>
    where
        K: 'a,
        V: 'a,
    {
        LocalCursor {
            index: self,
            bounds: (start, end),
            last: None,
        }
        .fuse()
    }
}

/// Allows the borrowed key and value cases without requiring a reactor.
pub type DeferredList<K, V> = ListIndex<K, V, DeferredGuard>;

impl<K: Ord, V> DeferredList<K, V> {
    pub fn new() -> Self {
        Self::with_guard(DeferredGuard::new())
    }
}
