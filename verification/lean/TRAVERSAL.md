# SortedList traversal, stale observations, and lookup witnesses

This layer implements and checks a **head-rooted, protected, sequentially
consistent** traversal corresponding to `node_location_from_internal` in
`starfish-core/src/data_structures/sorted/sorted_list.rs`. It builds on the
[heap/CAS model](CAS.md), rather than replacing pointer identities with a
sequential list. It is not yet a complete refinement of Rust or of its public
operation histories.

## Executable thread state

`SortedListSearch.lean` defines `SearchPC` and `searchTick`. The program counter
holds saved predecessor/current identities and, when helping, the saved marked
word. It never reads the ghost chain.

| Program counter | Source behavior | Next action |
|---|---|---|
| `start` | Load head sentinel's next word | Inspect its successor |
| `inspect pred curr` | Null check, current-node load, immutable-key comparison | Return null, prepare helping, advance, or recheck candidate |
| `recheck pred curr` | Re-read candidate's mark | Restart if marked; otherwise return candidate |
| `help pred curr saved` | Strong CAS of predecessor's full word | Follow saved bypass successor on success; restart on failure |
| `found pred curr` | Returned traversal window retained by its caller | Interference can continue before the caller consumes it |
| `fault` | Total-function diagnostic for an absent allocation | Proved unreachable in safe modeled runs |

Each tick contains at most one atomic load or helping CAS. Null checks and
immutable-key comparisons are grouped with the corresponding load. The source's
pure computations can be delayed without changing the saved key; `Preserves`
proves the immutability fact used by this abstraction. Optional starting hints
and bucket sentinels are not modeled by this program.

`SearchMove` interleaves ticks with other threads' `PhysicalStep` mutations.
Ticks record an executable heap result plus a ghost mutation witness.
`search_tick_enabled` proves that every safe state has such a witness for the
actual tick result; this witness is not an extra condition that a thread must
somehow establish before executing. Environment mutations still have to satisfy
the mutation protocol: their complete per-operation programs are not yet modeled.

## Stronger invariants derived from mutations

`SortedListTraversal.lean`, `SortedListSearch.lean`, and
`SortedListReachability.lean` establish:

- **Immutable keys and frozen words:** every existing allocation persists with
  the same key; after DELETE or UPDATE marking, its entire outgoing word stays
  unchanged across any finite mutation execution. This includes detached nodes.
- **Live completeness:** every shared unmarked allocation is root-reachable.
  A matching CAS that expects a live owner word therefore validates current
  reachability, even when its address came from a stale traversal.
- **Closed heap links:** successors of every allocated record are null or
  allocated, including successors reached through detached records.
- **Physical order:** reachable cells are nondecreasing by key, while visible
  cells remain strictly ordered. UPDATE can temporarily link two identities of
  the same key. `PhysicalStep` adds local predecessor/successor ordering checks
  to insertion; marking, unlinking, and UPDATE preserve physical order without
  additional ordering premises.
- **Whole-heap order:** links in detached records remain nondecreasing too.
  Root-chain sorting alone would not justify ordering tests on a frozen path.

Private initialization remains grouped with successful publication in this
shared-heap model. It does not assert that an unpublished allocation is reachable.

## Deriving mutation windows

`matching_window` constructs a current ghost-chain window from a matching live
word, representation, and live completeness. The calling thread does not supply
its position in the chain.

`SearchFacts` records local key comparisons, allocation facts, and saved frozen
words. `preserves_searchFacts` proves these facts survive permitted interference
without refreshing local pointers. `search_run_safe` lifts tick safety to
arbitrary finite interleavings; `search_run_never_faults` excludes the abstract
invalid-dereference diagnostic.

`found_insert_safe` combines a returned traversal's comparisons, the caller's
duplicate-key check, and successful predecessor-word validation. It derives both
the global visible insertion bounds and the physical-order bounds and constructs
the exact `PhysicalStep` and successful CAS equation. It does **not** assume that
the predecessor/current pair stayed adjacent throughout the traversal.

`validated_mark` and `validated_update` similarly derive current membership of a
stale candidate from successful full-word validation. UPDATE is a same-key
identity replacement, not yet a model of map payload values.

`marked_allocation_has_no_second_winner` proves that no later live-word CAS can
win on an already marked allocation, even after detachment. This is mutation
arbitration, not a proof that a particular Rust caller invokes `defer_destroy`
exactly once.

## Frozen-predecessor unlink recovery

`execution_paths_to_retained` is a temporal in-edge continuity theorem: if an
old path reached an allocated victim, that path still reaches the victim for as
long as the victim remains on the root chain. Its starting node need not remain
live or root-reachable. Publication extends paths; unlinking preserves paths to
every target other than the removed identity. Old allocated identities cannot
be reintroduced because publication requires fresh addresses.

Combined with whole-heap ordering, this proves two recovery conditions in the model:

- `null_after_saved_edge_unreachable`: if the saved predecessor's current
  successor is null, the previously observed victim is no longer root-reachable.
- `greater_after_saved_edge_unreachable`: if that successor's key is **strictly
  greater** than the victim's immutable key, the victim is no longer root-reachable.

Both theorems allow the saved predecessor to be frozen and detached. They require
the old observed edge and distinct predecessor/victim identities. Those
theorems describe immutable natural-number keys. The Rust helper retries from
HEAD after a failed unlink and scans by pointer identity until it unlinks the
victim or reaches its frozen successor or the end. A proof of this complete
Rust recovery loop remains open.

The equality case is intentionally excluded. A checked counterexample inserts a
new live identity of key 20 before an old marked identity of key 20. The old
victim remains reachable, so `>=` would justify premature retirement incorrectly.
The successful-snip theorem remains in the CAS layer.

## Lookup results are historical, not return-state snapshots

`SortedListSearchCoverage.lean` introduces `KeyPath`, a path to a live
representative of a particular key. `step_keyPath` proves a mutation can destroy
such a path only by making the key absent. UPDATE transfers the path to its
replacement without an absence gap.

`ObservedSearch` retains every shared state in a finite search execution, without
imposing a presence condition. The two main results are:

- `search_presence_witness`: an equal-key returned candidate was present in a
  state during this search, even if another thread marked/unlinked it before
  the caller consumed the result.
- `search_absence_witness`: a null or greater-key returned candidate has a state
  during this search in which the sought key was absent, even if it is present
  again at return.

The absence proof first proves coverage under continuous presence and then
derives a historical absence witness. It does not assume absence at a convenient
linearization point. These are search-interval witnesses, **not yet a composed
linearizability theorem for all concurrent public operations**: invocation IDs,
responses, full insert/remove/update retry programs, and global history ordering
still need a common model.

## Executable regression schedules

Three added example modules are checked by Lean's kernel:

- `SortedListSearchExamples.lean`: exact-key, gap, and tail searches; deletion
  between load and recheck; failed helping after predecessor interference;
  following an UPDATE replacement; and a complete interleaved traversal whose
  returned window feeds the insertion-refinement theorem.
- `SortedListReachabilityExamples.lean`: null recovery after both predecessor
  and victim were detached, plus the equal-key/different-identity counterexample.
- `SortedListHistoryExamples.lean`: a successful result followed by deletion
  before consumption, and an unsuccessful result followed by reinsertion before
  consumption. Both invoke the historical witness theorems; the final state's
  membership disagrees with the saved result.

The universal theorems do not bound thread IDs, key sizes, list length, or finite
execution length. The concrete examples are regression witnesses, not exhaustive
schedule enumeration. No termination, fairness, or lock-freedom claim follows
from `search_tick_enabled`.

## Remaining refinement boundary

`starfish-core.73` remains in progress for complete mutator/recovery programs,
hint/bucket behavior and composed operation histories. `starfish-core.74` remains
open for weak memory and reclamation. Specifically:

- The model is SC. Rust's Release-success/Acquire-failure CAS, consume loads,
  relaxed initialization, publication, and compiler/architecture effects have
  not been related to it by a checked semantics refinement.
- Heap records persist and addresses are not reused. Abstract allocation safety
  is not a Rust use-after-free/ABA proof. `Guard::pin`, `repin`, reference handoff,
  retirement ownership, grace periods, callback panics and deallocation are not
  yet represented in this machine. No concrete epoch implementation is verified.
- Keys are natural numbers. Generic `Ord`, borrowed keys, interior sentinels,
  map values, allocation failure and panicking comparisons need additional work.
- The Rust-to-Lean correspondence is manual, not an extraction or verified
  compiler translation. Source changes require rechecking that correspondence.

Run `lake build` and `lake env lean Audit.lean`. The audit now rejects any axiom
outside `propext`, `Classical.choice`, and `Quot.sound` for every declaration in
the `Starfish` namespace, not just the displayed theorem inventory.
