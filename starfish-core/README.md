# starfish-core

Sequential and concurrent collections, memory reclamation and synchronization for Starfish.

## Choosing a collection

Use `data_structures::sequential` when one owner controls writes. For example,
each reactor owns a `Treap` that tracks pending I/O timeouts. Mutations take
`&mut self` and readers can borrow values directly. The tree needs no atomics
or reclamation guard.

For tasks sharing one index on **one reactor**, the proposed
[`data_structures::cooperative` model](docs/cooperative-collections.md)
lets a reader keep a protected entry across `.await` while another task
changes the same key. This module is still a design. A local task can use
the current concurrent skip list today, with its usual atomic operations
and reclamation policy.

Use `data_structures::concurrent` for an index shared across threads. Lists,
maps and tries accept writes through `&self` and use a `Guard` for reclamation. Applications
can select `EpochGuard` from `starfish-crossbeam` or `DomainGuard` from
`starfish-epoch`. The MPSC queue has separate producer and consumer handles
and manages its own blocks.

```rust
use starfish_core::data_structures::{concurrent, sequential};
use starfish_crossbeam::EpochGuard;

type Deadlines = sequential::Treap<u64, String, std::time::SystemTime>;
type SharedIndex = concurrent::SkipList<concurrent::Pair<u64, String>, EpochGuard>;
```

Existing imports such as `data_structures::Treap`, `data_structures::sorted::Treap`
and `data_structures::SkipList` still refer to the same types.

## Features

- **Lock-free data structures** - Concurrent sorted lists, skip lists, and hash maps
- **Segmented MPSC queue** - Lock-free producer-side coordination, a reservation-FIFO consumer,
  and self-contained producer-quiescence reclamation
- **Atomic map updates** - `SkipList` supports both value-CAS (`MapEntry`, swapping an atomic value pointer without replacing the node) and inline-value forward-splice node replacement (`Pair`) — both epoch-safe with no "missing key" window
- **Batch insert optimization** - NodePosition-based O(1) amortized inserts for sorted data (6-7x faster for SortedList)
- **Trait-based design** - Pluggable memory reclamation strategies (epoch-based, hazard pointers, reference counting)
- **Synchronization primitives** - CountdownEvent and future utilities
- **Comprehensive test framework** - Reusable concurrent test suite for collection implementations

## Data Structures

### Sorted Collections

| Structure | Complexity | Batch Insert | Description |
|-----------|------------|--------------|-------------|
| `SortedList` | O(n) | 6-7x faster | Harris's lock-free linked list |
| `SkipList` | O(log n) | ~10% faster | Probabilistic multi-level skip list (32 levels, p=0.5) |

An executable [Lean 4 SortedList specification](../verification/lean/README.md)
proves ordering, uniqueness, insertion/removal membership, and mark/unlink
abstraction for natural-number keys. Its [heap/CAS model](../verification/lean/CAS.md)
also proves mutation-trace refinement, sentinel preservation and unreachability
after successful unlinking. The [traversal/recovery layer](../verification/lean/TRAVERSAL.md)
derives head-rooted search windows, proves frozen-predecessor unlink conditions,
and gives historical presence/absence witnesses for lookups. Full public-operation
histories, hints, weak memory and reclamation refinement remain open; the model
still assumes protected, non-reused allocations.

The [Lean SkipList tower model](../verification/lean/SKIPLIST.md) checks the
`linked_height` RMW arbitration, unique cleanup ownership, and no upper-level
publication after modeled retirement. Its routing layer allows equal-key upper
nodes and derives per-level absence from actual CAS matches or checked delayed
observations. Multi-level cleanup certificates survive unrelated mutations.
Full Rust traversal, heap/tower simulation and concrete reclamation remain unproved.

### Hash Maps

| Structure | Complexity | Description |
|-----------|------------|-------------|
| `SplitOrderedHashMap` | O(1) avg | Lock-free hash map with split-ordered list |

### Trie-Based Collections

| Structure | Complexity | Description |
|-----------|------------|-------------|
| `SkipTrie` | O(log log u) | Concurrent sorted map combining x-fast trie prefix hashing with skip list buckets |
| `YFastTrie` | O(log log u) | Concurrent key-value map with sorted-bucket partitioning |

### Other Structures

| Structure | Description |
|-----------|-------------|
| `Treap` | Sequential search tree with caller-supplied priorities and O(1) minimum-priority lookup |
| `queue::mpsc` | Unbounded segmented FIFO with cloneable producers and one non-`Sync` consumer |

## Modules

| Module | Description |
|--------|-------------|
| `data_structures` | Collection types and shared traits |
| `data_structures::sequential` | Exclusive mutation (`Treap`) |
| `data_structures::concurrent` | Shared lists, maps, tries and the split-handle MPSC queue |
| `data_structures::sorted` | `SkipList`, `SortedList` and a compatibility re-export of `Treap` |
| `data_structures::hash` | Hash-based collections (`SplitOrderedHashMap`, `MapCollection` trait) |
| `data_structures::trie` | Trie-based structures (`SkipTrie`, `YFastTrie`) |
| `data_structures::queue` | Concurrent FIFO queues (`mpsc::Producer`, `mpsc::Consumer`) |
| `data_structures::internal` | Internal implementation details (marked pointers, collection traits) |
| `guard` | `Guard` for pluggable reclamation and `Reclaims<T>` for payload restrictions |
| `preemptive_synchronization` | Blocking synchronization (`CountdownEvent`, `FutureExtension`) |
| `common_tests` | Reusable test suites and benchmark utilities |

## Core Traits

### `SortedCollectionInternal<T>` (crate-private)

Low-level trait for sorted collection algorithms. All methods are `unsafe fn`
requiring the caller to hold a pinned read guard (`Guard::pin()`):

```rust
pub trait SortedCollectionInternal<T: Eq + Ord> {
    type Node: CollectionNode<T>;
    type NodePosition: NodePosition<T, Node = Self::Node>;

    // The stored reclamation guard instance. Every pin, deferral, and
    // guarded reference of a collection goes through this instance, so they
    // all share one reclamation domain.
    fn guard(&self) -> &Self::Guard;

    // Core operations — all unsafe, require pinned guard
    unsafe fn insert_from_internal(&self, key: T, position: Option<&Self::NodePosition>) -> Option<Self::NodePosition>;
    unsafe fn remove_from_internal(&self, position: Option<&Self::NodePosition>, key: &T) -> Option<Self::NodePosition>;
    unsafe fn find_from_internal(&self, position: Option<&Self::NodePosition>, key: &T, exact: bool) -> Option<Self::NodePosition>;

    // Node-replacement UPDATE — on the core trait since all three sorted
    // collections implement it (the old separate `NodeReplaceUpdate` trait
    // existed only while SkipList could not). The replaced node is retired
    // INTERNALLY by every implementor.
    unsafe fn update_internal(&self, position: Option<&Self::NodePosition>, new_value: T)
        -> Option<Self::NodePosition>;
}
```

The safe public API is `SortedCollection<T>`, which pins the guard internally and delegates to the `unsafe` methods. It also provides `insert_batch` which uses `NodePosition` for O(1) amortized inserts on sorted data (similar to RocksDB's "splice" pattern).

The public `SortedCollection::update` checks for an equal element and leaves
the stored element intact. `Pair` and `MapEntry` compare by key only. To
change a value, call `MapCollection::update`. The `MapEntry` backend uses
a single value-pointer CAS. The `Pair` backend atomically marks the old node
and links its same-key replacement. Forward iteration skips the replacement
if it already yielded the old entry. The backend owns unlinking and retirement.

### `MapCollection<K, V>` and its internal backend

`MapCollection` is the public, safe map API. It has no raw-pointer supertrait and
can be imported without exposing the implementation boundary:

```rust
pub trait MapCollection<K: Eq, V> {
    fn insert(&self, key: K, value: V) -> bool;
    fn remove(&self, key: &K) -> Option<V> where V: Clone;
    fn contains(&self, key: &K) -> bool;
    fn get(&self, key: &K) -> Option<V> where V: Clone;
    fn update(&self, key: K, value: V) -> bool;
    fn find_and_apply<F, R>(&self, key: &K, f: F) -> Option<R>
        where F: FnOnce(&K, &V) -> R;
}
```

Inside `starfish-core`, the crate-private `MapCollectionInternal` trait provides
the raw-node algorithms. Its guard-dependent operations are `unsafe fn` and
require a pinned read guard. Public implementations pin before entering that
backend. Removal has one ownership contract for every implementation: the
backend schedules a removed node for destruction exactly once, when it can prove
the node unreachable. A returned raw pointer remains readable under the caller's
pin, but the caller never retires it.

Use `MapCollection` for every mutation of a SkipList map. Mixing in
`SortedCollection::insert` or `delete` bypasses map accounting and can
violate the map's removal protocol.

| SkipList payload | UPDATE | DELETE takes effect when |
|---|---|---|
| `MapEntry<K, V>` | Swaps a live value pointer by CAS and retires the old value | The remover swaps the value pointer to null |
| `Pair<K, V>` | Publishes a replacement node containing the new value | The remover marks the current node's level-0 link for deletion |

`SkipList<MapEntry<K, V>>::get_ref` returns a guarded reference without
cloning the value. See [concurrent operations on one key](#concurrent-operations-on-one-key)
for possible return values and the cleanup of partially linked nodes.

### Additional Public Traits & Types

| Type / Trait | Module | Description |
|--------------|--------|-------------|
| `Guard` | `guard` | Trait for pluggable memory reclamation (epoch, deferred, domain-aware). `pin`/`make_ref` are **instance methods** on the guard stored in the collection, so domain-aware guards can carry their reclamation domain; global strategies ignore the instance |
| `Reclaims<T>` | `guard` | Unsafe trait certifying that the guard can destroy the payload in its reclamation context. Required by list, trie and split-ordered hash map constructors. |
| `OrderedIterator` | `ordered_iterator` | Marker trait for iterators yielding elements in ascending order |
| `Ordered<I>` | `ordered_iterator` | Runtime-verified ordered iterator wrapper for batch operations |
| `SortedCollectionIter` | `data_structures` | Guard-protected zero-copy iterator over a sorted collection; `repin()` (`T: Clone`), `repin_with()` (non-`Clone`), and `repin_key()` (`MapEntry<K, V>`, clones only `K` without allocating/cloning `V`; follows node visibility) re-seek after refreshing the guard (O(log n) `SkipList`, O(log log u) `SkipTrie`, O(n) `SortedList`) |
| `SortedCollectionRange` | `data_structures` | Guard-protected zero-copy iterator over a bounded sorted range (same `repin` / `repin_with` / `repin_key` re-seek semantics) |
| `Pair<K, V>` | `pair` | Key-value wrapper (compares by key only); inline-value map payload for `SortedList`, `SkipTrie`, and `SkipList<Pair<K, V>>` |
| `MapEntry<K, V>` | `map_entry` | Value-CAS map payload for `SkipList<MapEntry<K, V>>` — key inline + value behind `AtomicPtr<V>`, enabling single-CAS UPDATE without node replacement |

## Synchronization Primitives

### CountdownEvent

A synchronization primitive similar to Java's `CountDownLatch`:

```rust
use starfish_core::preemptive_synchronization::CountdownEvent;

let event = CountdownEvent::new(3);

// In worker threads
event.signal();  // Decrements count

// In main thread
event.wait();    // Blocks until count reaches 0
```

### FutureExtension

Utility trait for synchronously evaluating futures:

```rust
use starfish_core::preemptive_synchronization::FutureExtension;

let result = async { 42 }.unwrap_result();
assert_eq!(result, 42);
```

## Usage Example

```rust
use starfish_core::data_structures::concurrent::{SortedCollection, SortedList};
use starfish_core::DeferredGuard;

// This short example keeps retired nodes until the list is dropped.
let list = SortedList::<i32, DeferredGuard>::new();

// Insert elements (thread-safe)
list.insert(5);
list.insert(10);
list.insert(3);

// Check membership
assert!(list.contains(&5));
assert!(!list.contains(&99));

// Find and apply function
let doubled = list.find_and_apply(&5, |x| x * 2);
assert_eq!(doubled, Some(10));
```

Every guard-parameterized collection (`SortedList`, `SkipList`, `SkipTrie`,
`YFastTrie`, `SplitOrderedHashMap`) also offers a `with_guard(guard)`
constructor (plus `with_universe_size_and_guard` / `with_hasher_and_guard`
and the corresponding bucket/capacity tuning variants where applicable) for
guards that carry per-instance context — e.g. a domain-aware guard bound to a
specific reclamation domain. `new()` is equivalent to
`with_guard(G::default())`.

### Payload bounds

The constructor checks which payload the stored guard can destroy.
Generic callers and custom guards need the corresponding `Reclaims` bound.

| Collection | Required bound |
|---|---|
| `SkipList<T, G>`, `SortedList<T, G>`, `SkipTrie<T, G>` | `G: Reclaims<T>` |
| `SplitOrderedHashMap<K, V, G, S>` | `G: Reclaims<SplitOrderedEntry<K, V>>` |
| `YFastTrie<K, V, G>` | `G: Reclaims<Pair<K, V>>` |

`SplitOrderedEntry` is public in `data_structures::hash::split_ordered_hash_map`.
Both epoch guards require `Send + 'static` keys and values because a
collector can run a destructor on another thread after the collection
drops. `DeferredGuard` keeps retired values locally until collection drop.

The same sharing rules apply even with a local guard. Moving a list
between threads requires `T: Send`. Sharing it requires `T: Send + Sync`.
For example, a list containing `Rc` stays on its owner thread, and a list
containing `Cell<u32>` can move to another thread but cannot be shared.
The split-ordered map inherits these constraints through its sorted list.

For production use with proper memory reclamation, use `starfish-crossbeam`:

```rust
use starfish_crossbeam::EpochGuard;
use starfish_core::data_structures::concurrent::{SortedCollection, SortedList};

let list: SortedList<i32, EpochGuard> = SortedList::new();

list.insert(5);
if let Some(val) = list.find(&5) {
    println!("Found: {}", *val);
}

// For a set, update(5) checks whether 5 is present.
// For key->value maps, use MapCollection on
// SkipList<MapEntry<K, V>> (value-CAS + zero-copy get_ref) or
// SkipList<Pair<K, V>> / SortedList<Pair<K, V>> / SkipTrie<Pair<K, V>>.
list.update(5);

list.delete(&5);
```

## Testing

The crate includes reusable test frameworks for both `SortedCollection` and `MapCollection`:

```rust
use starfish_core::common_tests::sorted_collection_core_tests;
use starfish_core::common_tests::map_collection_core_tests;

// Run standard SortedCollection test suite
sorted_collection_core_tests::test_basic_operations::<MyCollection>();
sorted_collection_core_tests::test_concurrent_operations::<MyCollection>();

// Run MapCollection test suite
map_collection_core_tests::test_insert_contains_get::<MyMap>();
map_collection_core_tests::test_concurrent_insert_get_remove::<MyMap>();
```

Enable the test framework features:

```toml
[features]
default = ["sorted_collection_core_tests", "map_collection_core_tests"]
```

The optional `bench_utils` feature provides shared benchmark helpers (e.g., dynamic thread-count generation) used across `starfish-crossbeam` benchmarks.

The internal `mpsc_test_hooks` feature exposes post-reservation queue scaffolding used only by
Starfish's cross-crate reactor regressions. Downstream consumers should not enable it.

## Benchmarks

The [shared-key workload](../starfish-crossbeam/docs/benchmarks.md#how-to-interpret-races-on-the-64-shared-keys)
compares both SkipList map backends and `SortedList<Pair>` under concurrent
inserts, updates and removals. The [race tests](docs/VERIFICATION.md)
force specific interleavings to check results and reclamation.

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-epoch` | Epoch-based memory reclamation |
| `starfish-crossbeam` | Crossbeam-epoch integration |
| `starfish-reactor` | Async I/O reactor |
| [`starfish-storage`](../starfish-storage/README.md) | Defines the ordered MVCC `VersionIndex` interface using `Pair`. The engine and concurrent adapter using `DomainGuard` are planned. |

## Memory Safety

After unlinking, the collection hands retired nodes to its guard. Epoch
guards delay destruction until protected readers have left the relevant
epoch. `DeferredGuard` retains retired nodes until the guard drops.

For `SkipList`, [tower completion and unlinking](docs/DESIGN.md) determine
when the node can be retired. The guard determines when it can be freed.
Examples of guard choices include
- `SkipList<T, EpochGuard>` (recommended) - Uses epoch-based reclamation via crossbeam
- `SortedList<T, EpochGuard>` - Same, for linked lists
- `SortedList<T, DeferredGuard>` - Defers destruction until guard drops (testing only)

## Algorithm Invariants

### Pointer Marking System

The library uses two mark bits in pointer LSBs for lock-free coordination:

| Mark | Bit | Purpose |
|------|-----|---------|
| `DELETE_MARK` | 0 | Node is logically deleted, next pointer points to successor |
| `UPDATE_MARK` | 1 | Replacement already published, next pointer points to the new node |

### Traversing marked nodes

When bypassing an obsolete node, check both marks with `is_any_marked()`
and preserve the untagged successor. For DELETE it is the next node. For
UPDATE it is the **same-key replacement**. Ignoring the update mark can
leave a traversal retrying the same frozen link indefinitely.

`SortedList<Pair>`, `SkipList<Pair>` and `SkipTrie<Pair>` use replacement
nodes. In `SkipList<MapEntry>`, a null value pointer makes the key absent
even before its node receives the delete mark.

### Epoch Guard Requirements

**Every operation that traverses the collection MUST pin an epoch guard BEFORE accessing any nodes.**

A thread may unlink a node and schedule its destruction while another
thread traverses it. The pin must cover the first pointer load through
the last use, including a retry through a cached predecessor.

```rust
// In a safe SortedCollection facade method
fn insert(&self, key: T) -> bool {
    // MUST pin the collection's stored guard before traversing nodes that
    // concurrent operations may unlink and schedule for destruction.
    let _guard = self.guard().pin();
    // SAFETY: guard pinned above protects against concurrent reclamation.
    unsafe { self.insert_from_internal(key, None) }.is_some()
}
```

Operations requiring epoch guards:
- `insert`, `insert_from`, `insert_batch` - traverse to find insertion point
- `delete`, `remove` - traverse to find and unlink target
- `update` - `SkipList<MapEntry>` map: traverse to find, then value-CAS (no unlink); `SkipList<Pair>` / `SortedList` / `SkipTrie` maps: traverse, replace, unlink; `SkipList` set: presence check
- `find`, `contains`, `find_and_apply`, `get_ref` - traverse to locate target
- `is_empty`, `iter`, `iter_from` - access list nodes

### Node Removal Requirements for Epoch Guard

**A replaced or removed node MUST be physically unlinked before it is retired.** Every backend owns that proof and the corresponding `defer_destroy` call. `SortedList` retires after its unlink loop, `SkipTrie` after both its skip-list and x-fast-index references are removed, and `SkipList` in the unique physical-phase winner selected by its tower-quiescence handshake. Public collection methods pin and may read a returned pointer, but never retire it. The `SkipList<MapEntry>` map `update` is a value-CAS that retires the old *value*, not a node, so it has nothing to unlink.

This is critical for epoch-based memory reclamation:

1. The backend schedules unreachable nodes through its configured `Guard`
2. The reclamation implementation assumes the node is no longer reachable
3. If the node remains linked, concurrent readers may access it after destruction → **use-after-free**

```rust
// Node-replacement update_internal (SortedList/SkipTrie)
fn update_internal(...) -> Option<Self::NodePosition> {
    // ... mark old_node with UPDATE_MARK ...
    // ... unlink old_node from ALL levels ...
    guard.defer_destroy(old_node, dealloc); // backend-owned retirement
    return Some(new_position);
}

// remove_internal returns a guard-protected pointer, not ownership
fn remove_internal(...) -> Option<Self::NodePosition> {
    // ... mark node with DELETE_MARK ...
    // ... unlink node from ALL levels ...
    guard.defer_destroy(node, dealloc); // exactly once, when unreachable
    return Some(removed_position);      // caller may read while pinned
}
```

### Concurrent operations on one key

These examples use `MapCollection` on `SkipList<Pair<K, V>>`,
`SkipList<MapEntry<K, V>>` and `SortedList<Pair<K, V>>`. DELETE means
`remove(&k)`. INSERT succeeds only if the key is absent. UPDATE changes
an existing value and cannot create a missing key.

Each row assumes only the two calls shown, both returning normally.
Read the columns in **logical order**, the order in which the calls take
effect. A thread can pause after that point and return last.

| Initial value | A | B | A takes effect first | B takes effect first |
|---|---|---|---|---|
| Absent | `insert(k, 1)` | `remove(&k)` | A succeeds, B returns `Some(1)`. Absent. | B returns `None`, A succeeds. Final value 1. |
| 1 | `insert(k, 2)` | `remove(&k)` | A fails, B returns `Some(1)`. Absent. | B returns `Some(1)`, A succeeds. Final value 2. |
| Absent | `insert(k, 1)` | `update(k, 2)` | Both succeed. Final value 2. | B fails, A succeeds. Final value 1. |
| 1 | `update(k, 2)` | `remove(&k)` | A succeeds, B returns `Some(2)`. Absent. | B returns `Some(1)`, A fails. Absent. |

Two inserts of an absent key have one winner. Two removals of a live
key return its value exactly once. Two updates of a live key can both
succeed, leaving the value from the last successful update. These rules
assume no intervening insert, update or removal by a third caller.

### INSERT and DELETE on an unfinished SkipList tower

A publishes node X by a successful compare-and-exchange (CAS) on the
predecessor's level-0 link. The key is now visible. Higher levels only
speed up searches. B can remove X while A is building them.

A checks X's level-0 mark before linking another level. B can still mark X
**between that check and A's link CAS**. B cannot safely retire X yet.
A late link could make X reachable again. The publisher of X and the
thread that wins its level-0 mark coordinate through X's `linked_height`,
initially zero.

| First operation | Second operation | Who finishes unlinking X and retires it? |
|---|---|---|
| Marker calls `fetch_or(DEL_PENDING)` and reads zero | Publisher calls `swap(height)` and reads the flag | Publisher |
| Publisher calls `swap(height)` and reads zero | Marker calls `fetch_or(DEL_PENDING)` and reads the height | Marker |

Both operations are `AcqRel` read-modify-writes on the same atomic. The
second observes the first one's write. No poll or separate check is
needed. `PendingTower` performs the swap after the last possible link,
even if linking stopped early. The height signals that linking has ended.

A remover that hands cleanup to A can return while A is paused. Other
threads can bypass X at level 0 and insert the same key again. X may
remain on upper levels until A resumes. The cleanup owner freezes and
unlinks upper links from the top down, confirms X is absent at level 0
and schedules destruction once. A traversal may already have bypassed X.

### UPDATE and DELETE on the same key

**Pair stores the value in the node.** Both lists use a single CAS on
X's outgoing link to mark X as replaced and publish Y with the new value.
The key stays present across the change.

```text
before UPDATE       pred -> X(1) -> next
after the splice    pred -> X(1) --UPDATE_MARK--> Y(2) -> next
after bypassing X   pred -> Y(2) -> next
```

DELETE competes for the same link. If it marks X first, an update
cannot replace X. If the splice wins, DELETE retries and can remove Y.
`SortedList` has one level. Its mark winner confirms unlinking before
retiring the old node. In `SkipList`, **each node has its own handoff**.

| Thread | One possible three-thread execution on `SkipList<Pair>` |
|---|---|
| A | Publishes X with value 1 and pauses before finishing X's tower. |
| U | Replaces X with Y holding 2. Sets `DEL_PENDING` on X and pauses before finishing Y's tower. |
| B | Marks Y for deletion, sets `DEL_PENDING` on Y and returns `Some(2)`. |
| U | Stops linking Y, observes the flag and cleans up Y. UPDATE returns `true`. |
| A | Stops linking X, observes the flag and cleans up X. INSERT returns `true`. |

The key ends up absent. Only INSERT increments the map count and only
the winning DELETE decrements it. The count can lag while writers are
active. Use a lookup to check a particular key.

**MapEntry keeps the node.** UPDATE uses a CAS to change a non-null
value pointer. DELETE swaps that same pointer to null. The first remover
to obtain a value owns the removal, even if a helper later marks the
node. An update that sees null fails. A new insert can help mark the
claimed node and retry with a fresh node. It never restores the old slot.
Only the original node's tower needs cleanup in this update/delete race.

### Epoch protection and stale predecessors

An epoch pin keeps a previously reached node alive, even after unlinking.
The allocator cannot reuse its address while that pin protects it.
The links can still change, so a cached predecessor may no longer lead
to that node.
A marked predecessor link is frozen. `SkipList` tries a higher cached
predecessor or HEAD and rechecks the link at the target level. A new node
with the same key may coexist with the old one on upper levels. Cleanup
must identify the old node by address.

For example, hold a `get_ref(&k)` handle to value 1 on a `MapEntry` map.
Another thread removes `k` and inserts `(k, 2)`. The held handle still reads
1. A fresh `get(&k)` after those calls returns `Some(2)` if there are no
further writes. Dropping the handle releases its protection. The collector
may run the destructor later on another thread.

See the [SkipList implementation](src/data_structures/sorted/skip_list.rs),
[unlink and accounting rules](docs/DESIGN.md) and
[forced race tests](../starfish-crossbeam/tests/skip_list_map_reclamation.rs).

## License

See the repository root for license information.
