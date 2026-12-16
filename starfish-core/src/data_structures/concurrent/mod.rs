//! Collections that support concurrent operations.
//!
//! Lists, maps and tries mutate through `&self` and use a [`Guard`](crate::Guard)
//! for memory reclamation. Use `starfish_crossbeam::EpochGuard` or
//! `starfish_epoch::DomainGuard` for epoch reclamation. The [`queue`] module
//! uses separate producer and consumer handles and reclaims its own blocks.
//!
//! ```
//! use starfish_core::data_structures::concurrent::{MapCollection, Pair, SkipList};
//! use starfish_core::DeferredGuard;
//!
//! // DeferredGuard retains removed entries until drop in this short example.
//! let map = SkipList::<Pair<u32, u32>, DeferredGuard>::new();
//! assert!(map.insert(1, 10));
//! assert!(map.update(1, 20));
//! assert_eq!(map.get(&1), Some(20));
//! ```
//!
//! Ordered batches and iterators use types from this same module.
//!
//! ```
//! use starfish_core::DeferredGuard;
//! use starfish_core::data_structures::concurrent::{
//!     SkipList, SortedCollection, SortedCollectionIter, ordered_from_vec,
//! };
//!
//! let list = SkipList::<u32, DeferredGuard>::new();
//! assert_eq!(list.insert_batch(ordered_from_vec(vec![3, 1, 2])), 3);
//! let iter: SortedCollectionIter<'_, u32, _> = list.iter();
//! assert_eq!(iter.map(|item| *item).collect::<Vec<_>>(), [1, 2, 3]);
//! ```

pub use super::hash::{MapCollection, MapNode, SplitOrderedHashMap, split_ordered_hash_map};
pub use super::queue;
pub use super::sorted::{
    ListNodePosition, SkipList, SkipNodePosition, SortedList, skip_list, sorted_list,
};
pub use super::trie::{skip_trie, y_fast_trie};
pub use super::{
    CollectionNode, KeyBits, MapEntry, NodePosition, Ordered, OrderedIterator, Pair, SkipTrie,
    SortedCollection, SortedCollectionIter, SortedCollectionRange, YFastTrie, ordered_from_vec,
};
