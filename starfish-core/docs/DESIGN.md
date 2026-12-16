# starfish-core — Design

**Status:** IMPLEMENTED
**Crate:** starfish-core
**Key files:** `src/data_structures/`, `src/guard/mod.rs`, `src/common_tests/`

> Crate-level design rationale. Cross-crate view: [docs/DESIGN.md](../../docs/DESIGN.md).
> The authoritative protocol documentation is **in the code** — this doc maps it. Deep dives:
> `src/data_structures/README.md`, [skip_trie.md](skip_trie.md). Verification:
> [VERIFICATION.md](VERIFICATION.md).

The [Lean SortedList specification](../../verification/lean/README.md) provides
a checked ordered-set model and mark/unlink abstraction for natural-number keys.
Its [heap/CAS layer](../../verification/lean/CAS.md) adds explicit identities,
successor words, DELETE/UPDATE tags and cached CAS attempts. Permitted mutation
traces preserve representation, ordering and the sentinel and simulate the
sequential key-set specification; successful unlinking removes root reachability.
The [traversal/recovery layer](../../verification/lean/TRAVERSAL.md) adds executable
head-rooted search ticks, derives validated mutation windows from saved local
facts, and proves temporal frozen-predecessor recovery and historical lookup
witnesses. Complete public-operation/hint refinement remains `starfish-core.73`;
weak-memory publication and guard/reclamation refinement by `starfish-core.74`.
The current model keeps detached allocations and is not a Rust memory-safety proof.

The [SkipList tower layer](../../verification/lean/SKIPLIST.md) models the
`linked_height` completion/deletion RMWs separately from level-0 marking and
upper publication. Its checked ownership conservation permits only one cleanup
continuation, after tower construction stops. The routing layer uses non-strict
ordering for equal-key upper nodes and one immutable key directory across levels.
The top-down search proves a strict lower bound for cached predecessors.
During cleanup an equal-key predecessor is safe only with a traversal history
showing that the cursor has not passed the target. The joint model preserves
agreement between tower flags and heap reachability. A completed descending
sweep implies unreachability on every modeled level and one retirement.
The [proof boundary](../../verification/lean/SKIPLIST.md#exact-proof-boundary)
describes the assumptions on source transitions, storage and progress.

## 1. Collection ownership and reclamation

The public modules group collections by how callers mutate them. The original
type and algorithm paths remain available.

- `data_structures::sequential::Treap` requires `&mut self` to insert or remove
  entries. A lower priority moves an entry up by splitting the subtree at
  its key. A higher priority can rotate it down. Correlated keys and
  priorities can make a search linear. With non-panicking comparisons and
  element destructors, the root of a nonempty tree holds a minimum priority
  and tree operations and destruction use constant call stack space.
  If a comparison panics during mutation, the tree may lose entries or
  heap order. Unwinding can also destroy detached or remaining subtrees
  recursively. The iterative destructor requires borrowed entries to
  remain valid through the destruction of the tree.
- [`data_structures::cooperative`](cooperative-collections.md) is proposed
  for tasks on one reactor. A read handle would retain a selected entry
  across `.await` while other tasks can mutate the index through `&self`.
  The first proposed collection is a separate local skip list.
- `data_structures::concurrent` exposes lists, maps and tries with shared
  mutation through `&self`. The segmented MPSC queue also lives under
  `concurrent::queue` and manages its own blocks through split handles.

Concurrent lists, maps and tries are parameterized by `G: Guard`, decoupling
the algorithm from reclamation. The **stored** guard instance schedules retirement
(`defer_destroy`), while **per-operation read protection** is
`collection.guard().pin()` — an instance method taken at the top of every safe method. Default
constructors require `G: Default`; `with_guard` accepts domain-bound guards without that bound.
`make_ref` is the handoff primitive (returns a `GuardedRef` that may outlive the pin via
overlapping protection — iterators rely on this).
The contract's cardinal rule: **the backend owns retirement** — it retires a node exactly once,
at the point it can *prove* unreachability; callers never retire.

[Collection constructors](../README.md#payload-bounds)
check `Reclaims` on the stored payload, including entries in the
split-ordered list and pairs in Y-fast bucket snapshots. The private
fields and invariant element types preserve this requirement after
construction. Both epoch guards require `Send + 'static` for every key
and value. This covers separately retired `MapEntry` values as well.

`DeferredGuard` drains its queue when the collection drops. Local payloads
are supported, so the collection's own thread bounds matter. A sorted
list owns its payloads through atomic pointers. It requires `T: Send` to
move them and `T: Send + Sync` to expose them through shared references.
A split-ordered hash map inherits these bounds from its sorted list.

Trait layering (in `internal/sorted_collection.rs`, `hash/map_collection.rs`):

- `SortedCollectionInternal` — the unsafe raw-pointer layer, pub-in-private so external crates
  cannot name it; every method requires a live pin for the call *and* for the lifetime of
  returned pointers/positions.
- `SortedCollection` — the safe layer: defaulted methods pin then delegate. `iter`/`range`
  hold a `ReadGuard`, expose `repin()` (`T: Clone`), `repin_with()` (non-`Clone`), and
  `repin_key()` (for `MapEntry<K, V>`, cloning only `K` without allocating/cloning `V`; follows node visibility) — each
  re-seeks after unpinning (O(log n) on `SkipList`, O(log log u) on `SkipTrie`, O(n) on
  `SortedList`) — and yield `GuardedRef` items. `insert_batch` threads
  positions as hints. On a stable `SortedList`, an ordered batch of `m` items crossing
  `n` existing nodes takes O(m + n), including when every item is a duplicate.
- `MapCollection`/`MapCollectionInternal` + a `facade` module of free functions that
  centralize pin+unsafe-call without hiding each backend's removal policy (`remove` is
  deliberately absent from the facade — removal policy differs per backend).

## 2. The backends

| structure | algorithm | concurrency approach | map mode |
|---|---|---|---|
| `SkipList` | 32-level, p=0.5, Harris-style logical deletion | tower quiescence via the **`linked_height` handshake** (two RMWs on one word arbitrate the physical-delete phase — exactly-once retirement, no thread ever waits on another) | **two backends**: `MapEntry` value-CAS (update = one CAS on the value ptr; tombstone remove) and `Pair` node-replacement (forward splice, key never absent) |
| `SortedList` | Harris two-phase delete, single level | mark then CAS-unlink; the 3-case CAS-failure analysis (pred marked / already unlinked / insert raced in) is documented at the top of the file | `Pair` node-replacement |
| `SplitOrderedHashMap` | Shalev–Shavit split-ordered list | A single `SortedList` orders entries by reverse-bit hash. Resizing doubles the bucket count in place. Any thread can initialize a bucket from its parent and publish its unique sentinel. | native |
| `SkipTrie` | Oshman–Shavit (PODC 2013): x-fast trie over a truncated skip list | O(log log u) predecessor; mark-then-insert forward-splice update (key never absent); FAM node layout | `Pair` node-replacement |
| `YFastTrie` | Willard, adapted | **COW everywhere**: buckets and rep table are `AtomicPtr<Vec<..>>`, writes clone-modify-CAS; bucket split is the **S-note protocol** (freeze CAS → split descriptor → any-thread helping → exactly-once completion gate). Deviations from classic: sorted-Vec rep index (not x-fast), no merge-on-underflow | inherent API only — implements **neither** shared trait |
| `Treap` | BST by key, min-heap by caller-supplied priority | **sequential** (`&mut self`, no `Guard`) | — |

See the [same-key race examples](../README.md#concurrent-operations-on-one-key)
for return values and cleanup ownership. A successful `MapEntry` update
changes the value pointer by CAS. Removal claims the same pointer by
exchanging it for null. A later update cannot revive that entry. A new
insertion of the same key creates a fresh entry. `SortedCollection::update`
on sets checks presence. Maps change values through `MapCollection::update`.

Both `SkipList` maps use one signed counter for O(1) `len()`. A writer can pause
between changing membership and updating the counter. For example, a second key
can be inserted and removed before the insert is counted. The counter can then
read zero while the original key remains present. The count is exact once
all writers finish if every mutation used `MapCollection` and every membership
change completed its counter update. Mutating the same list through
`SortedCollection` bypasses map accounting and the map's removal protocol.

After level-zero publication, `PendingTower` owns the completion swap and,
for a fresh map insertion, the increment. If an upper-level comparison
unwinds, the published change stands. The guard counts the insertion and
publishes tower quiescence even when only some levels were linked. A
replacement uses the same guard without changing the count. A `Pair` remover
decrements after winning the mark, before cleanup can invoke a comparison.
A `MapEntry` remover owns the decrement from the value claim, even if a
helper marks the node first.

For a `Pair` update the splice publishes the replacement and marks the old
node in one CAS. The updater signals `DEL_PENDING` on the old tower. If its
builder already published completion, the updater cleans it up. Otherwise
the builder inherits cleanup. The replacement has its own `PendingTower`
before old-node cleanup starts, so a second update or delete can proceed
immediately. A `MapEntry` update changes the value pointer by CAS and retires the old value.

At each level the cleanup owner uses a cached predecessor or HEAD. A marked
predecessor link is a frozen snapshot and forces recovery. On a clean link,
an exact match with the victim's frozen successor proves that the victim
is already absent. Otherwise the suffix would lead from that successor
back to the victim, forming a cycle. This check works both on the initial
load and after a failed CAS, even when the successor is a same-key
replacement. A different node with an equal key proves nothing. If the
successor itself has disappeared, the normal walk keeps its strictly
greater-key exit. No per-node bitmap or additional RMW is needed.

If the guard inherits a pending removal during unwind, it unlinks by address
from HEAD. If a comparison interrupts a normal unlink, the cleanup owner
restarts that sweep by address under the same pin. The retry ends before
retirement, so a callback cannot cause a second retirement. The sweep
avoids user comparisons and leaves destruction to `Guard::defer_destroy`.
The caller's pin still protects the retired node. A collector may run
callbacks for older retirements. As specified by the guard contract, a
second panic during unwind aborts the process. This also applies to a
failed reachability assertion. Otherwise the original panic propagates
and visible changes remain in effect.

`MapCollection::is_empty()` pins once and reads the level-zero link from HEAD.
Only a null HEAD link proves emptiness. An unmarked first node with a value
proves presence. A reader can bypass a marked node using its frozen successor
(including an UPDATE replacement) or help mark a claimed `MapEntry` through
the existing deletion handshake. It retries from HEAD because a smaller key
may have appeared in front of the old node. The claimer still owns the value
and decrement. When the reader wins physical cleanup, it walks from HEAD by
pointer identity. This avoids invoking user comparisons after taking ownership,
even if an insert changes the front. A missing target may require scanning
an entire level. Writers with cached predecessors keep the greater-key shortcut.

## 3. Shared substrate

- **`MarkedPtr`** (pub(crate)): 2 LSBs — `DELETE 0b01`, `UPDATE 0b10`; `0b11` is documented
  invalid. Mark-preserving setters; zero unsafe.
- **Publication**. SkipList uses Acquire for every tower link on all platforms.
  A reader can inspect initialized fields and forward a link through a Release
  CAS. The epoch pin protects lifetime. SkipTrie still uses `load_consume`.
  Its ARM compiler fence does not establish the inter-thread ordering needed
  for publication under Rust's memory model (Engram `w-a35c7e50d777`).
- **`UnpublishedNode`**: RAII for allocated-but-not-yet-CAS-published nodes — fixes
  leak-on-panic in user comparators; frees **immediately** (thread-private, epoch machinery
  untouched) and layout-agnostically (FAM nodes can't `Box::from_raw`).
- **FAM layout**: `SkipList`/`SkipTrie` nodes allocate struct+tower contiguously; tower access
  must go through raw accessors (a `&self`-based access is out-of-provenance UB — documented,
  Miri-relevant). `CollectionNode::dealloc_ptr` is overridden accordingly.
- `preemptive_synchronization`: OS-level `CountdownEvent` and `FutureExtension::unwrap_result`
  for use *outside* the cooperative scheduler.

## 4. The shared test architecture

`common_tests/` hosts guard-agnostic generic suites (22 core + 16 stress sorted-collection
fns, 7 map fns, bench utils), feature-gated and instantiated by thin rstest layers: in-crate
against `DeferredGuard`, in starfish-crossbeam against `EpochGuard`. One contract, every
backend × every guard. This is the crate's main verification lever (see VERIFICATION.md).

## 5. Known drift / dead weight

- `MarkedPtr3Bit` (`src/data_structures/internal/marked_ptr_3bit.rs`) is unused prototype code
  for the [DEL_NEXT backlinks proposal](../../docs/proposal/proposal-sorted-list-backlinks.md);
  current `SortedList` uses 2-bit marks and identity-based recovery from `start_node`/`HEAD`.
- `YFastTrie`'s trait gap (no `MapCollection`) excludes it from every shared suite.
- Test-suite features are **default-on** (downstream release builds compile them unless
  `default-features = false`).
- `lib.rs` carries stale scratch comments (tooling invocations, old TODOs).
