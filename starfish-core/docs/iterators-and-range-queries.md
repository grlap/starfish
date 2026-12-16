# Iterators and Range Queries

**Status:** SUPERSEDED
**Crate:** starfish-core
**Key files:** src/data_structures/internal/sorted_collection.rs

The original SkipList-specific proposal in this document was superseded by the
generic implementation on `SortedCollection`. The authoritative code is in
[`sorted_collection.rs`](../src/data_structures/internal/sorted_collection.rs).

## Shipped API

Every `SortedCollection<T>` implementation receives two default methods:

```rust,ignore
fn iter(&self) -> SortedCollectionIter<'_, T, Self>;

fn range<R>(&self, range: R) -> SortedCollectionRange<'_, T, Self, R>
where
    R: RangeBounds<T>;
```

This covers `SkipList`, `SortedList`, and `SkipTrie`; there are no separate
`SkipListIter`, `SkipListRange`, or `SkipListRef` types.

Both iterators walk the collection's sorted forward links and yield
`Guard::GuardedRef<'a, T>` values. Each yielded value owns its reclamation
protection, so it may outlive the iterator or range object that produced it.
The traversal guard and item guard overlap during the handoff.

For `EpochGuard`, a guarded item owns a nested Crossbeam epoch pin and is
thread-bound: it can be shared when `T: Sync`, but it cannot be moved to another
thread because its guard must be dropped by the originating participant.

## Usage

```rust,ignore
use starfish_core::data_structures::{SkipList, SortedCollection};
use starfish_crossbeam::EpochGuard;

let list: SkipList<i32, EpochGuard> = SkipList::new();
for value in 0..100 {
    list.insert(value);
}

for value in list.iter() {
    println!("{}", *value);
}

for value in list.range(20..=30) {
    println!("{}", *value);
}
```

## Not Shipped

The proposal's `iter_from`, `lower_bound`, and `upper_bound` methods were not
implemented. Callers can express bounded scans through `range`; adding direct
bound-query methods would be separate future work rather than unfinished parts
of the shipped iterator types.

## Safety Invariants

- The iterator's read guard protects raw-pointer traversal.
- Creating an item guard happens while that traversal guard is still active.
- A yielded item keeps its node valid until the item is dropped.
- Epoch-backed item guards remain on the thread that pinned them.
