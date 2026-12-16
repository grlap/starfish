//! Choose a collection by how it is mutated.
//!
//! - [`sequential`] collections require exclusive access for writes.
//! - [`concurrent`] collections support shared mutation or split handles.
//!
//! The same types remain available directly here and through the [`sorted`],
//! [`hash`], [`trie`] and [`queue`] modules.

// Submodules
pub mod concurrent;
pub mod hash;
pub(crate) mod internal;
pub mod map_entry;
pub mod pair;
pub mod queue;
pub mod sequential;
pub mod sorted;
pub mod trie;

// Top-level public modules
pub mod ordered_iterator;

// Re-exports for convenience
pub use hash::{MapCollection, MapNode, SplitOrderedHashMap};
pub use map_entry::MapEntry;
pub use ordered_iterator::{Ordered, OrderedIterator, ordered_from_vec};
pub use pair::Pair;
pub use sequential::Treap;
pub use sorted::ListNodePosition;
pub use sorted::SkipList;
pub use sorted::SkipNodePosition;
pub use sorted::SortedList;
pub use trie::skip_trie::{KeyBits, SkipTrie};
pub use trie::y_fast_trie::YFastTrie;

// Re-export internal types
// MarkedPtr stays pub(crate) - truly internal implementation detail
// SortedCollection and CollectionNode are part of the public collection API.
pub(crate) use internal::MarkedPtr;
// SortedCollectionInternal is pub inside the pub(crate) `internal` module,
// making it effectively crate-private. Not re-exported from the crate root.
pub(crate) use internal::SortedCollectionInternal;
pub use internal::{
    CollectionNode, NodePosition, SortedCollection, SortedCollectionIter, SortedCollectionRange,
};
