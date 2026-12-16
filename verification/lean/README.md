# Concurrent sorted collections in Lean 4

This project contains a machine-checked sequential specification and a
[heap/CAS mutation model](CAS.md) for
[`SortedList<T, G>`](../../starfish-core/src/data_structures/sorted/sorted_list.rs)
with natural-number keys. The second layer proves that permitted CAS mutations
simulate the sequential specification, including DELETE, UPDATE, helping,
and failed CAS. A [traversal/recovery layer](TRAVERSAL.md) now derives stale
mutation windows, models executable search ticks, proves temporal unlink
conditions, and supplies historical witnesses for successful and unsuccessful
lookups. It is **not yet a proof of the full Rust implementation**: complete
public-operation histories, hints, weak memory, and reclamation remain separate
obligations. The proofs use only Lean's bundled `Std` library.

The [SkipList model](SKIPLIST.md) adds the actual `linked_height`
swap/fetch-or arbitration, arbitrary-height lifecycle invariants, per-level
heap lemmas and adversarial schedules. Its routing layer permits equal-key upper
nodes, derives unlink windows from successful CAS, and composes per-level absence
certificates through concurrent mutations. Separate-load proofs cover delayed
null/greater observations and frozen successors. The retirement bridge combines
checked heap unreachability with unique cleanup ownership. The
[search and deletion proofs](SKIPLIST.md#from-search-to-retirement) follow
the saved predecessors through recovery, equal-key runs and failed CAS.
The joint model derives the heap/tower correspondence as levels change.
Bottom-up publication preserves lower records for traversal even after unlinking.
Every completed modeled sweep detaches its target and enables exactly
one retirement. Source-level memory safety and progress remain open.
At level zero, the [map model](SKIPLIST.md#level-zero-map-operations) proves
the effects of admitted `Pair` and `MapEntry` mutations, validates the separate
reads in `is_empty()`, and proves the size balance with delayed accounting.

## Run the proofs

Install [Lean's toolchain manager](https://lean-lang.org/install/manual/), then:

```sh
cd verification/lean
lake build
lake env lean Audit.lean
```

`lean-toolchain` pins Lean 4.30.0. Lake checks every theorem and the executable
examples during the build, with warnings treated as errors. `Audit.lean` lists the logical axioms on which the
main theorems depend and enforces an axiom allowlist over declarations with
the `Starfish` namespace prefix. Only `propext`, `Classical.choice`, and `Quot.sound` are permitted;
`sorryAx` and project-specific axioms cause an error. No proof is admitted with `sorry`, and
no `native_decide` or unproved Rust behavior is used as a proof shortcut.
The project is separate from Cargo; Rust tests do not check these proofs.

## Sequential specification: `SortedList.lean`

`Ordered xs` means each key is strictly less than every key after it.
`VerifiedList` bundles a list with that invariant. Its `insert` and `erase`
operations construct new values together with proofs that the invariant holds.

| Rust concept | Lean representation | Checked result |
|---|---|---|
| Ascending traversal, no duplicate keys | `Ordered`, `ordered_nodup` | Strict order implies uniqueness |
| Insert / reject existing key | `insert` | Exact membership, order preservation, duplicate no-op, idempotence |
| Remove key / absent-key no-op | `erase` | Exact membership, order preservation, absent no-op, idempotence |
| Finite sequence of operations | `Action`, `run` | Every resulting list remains ordered and duplicate-free |
| Mark bit in a node's next pointer | `Node.marked` | The mark describes this node, not its successor |
| Reachable, logically present elements | `live` | Marked keys are excluded from the abstract list |
| Logical deletion | `mark`, `live_mark` | Marking has the same abstract effect as `erase` |
| Unlink a marked node anywhere | `unlink_marked` | Visible keys do not change |
| Help remove all marked nodes | `sweep` | Visible keys and ordering preserved; cleanup is idempotent |
| Mark followed by cleanup | `two_phase_delete` | Exactly the selected key disappears from membership |

For example, the kernel checks that inserting `3, 1, 3, 2` and removing `3`
produces `[1, 2]`. The universal theorems are stronger than these examples:
they quantify over arbitrary finite lists, keys, and sequential histories.

## Sequential abstraction boundary

The chain is a Lean `List Node`, so finite, acyclic structure is assumed by the
representation. There are no addresses or aliases. The head sentinel and null
tail are represented by list boundaries. `mark` marks all occurrences of a
key; under the live-key uniqueness invariant, at most one *live* node changes
membership. Already marked duplicates are allowed in the physical view.
`sweep` is an abstract cleanup pass, not a claim that Rust atomically cleans
the whole chain. `unlink_marked` states the smaller single-node step.

The sequential list and marked chain are connected by the proved `live_mark`
and `live_sweep` abstraction equations. The additional `SortedListCAS.lean`
module adds a functional heap, separate pointer identities, three mark states,
cached thread attempts, actual-word CAS comparison, chain representation,
root reachability, and refinement of permitted mutation traces. See [CAS.md](CAS.md)
for the first layer's source mapping, theorem inventory, and exact preconditions.
The [traversal layer](TRAVERSAL.md) discharges those window obligations for its
head-rooted search and validated mutation primitives under the stronger physical
and protected-heap invariants. Its lookup witnesses refer to states during a
search, rather than incorrectly requiring membership to match the return state.

There is **no** proof yet that all Rust executions refine that model. In
particular, the completed models do not establish:

- complete Rust mutator/recovery/hint programs or composed concurrent linearizability;
- acquire/release/consume ordering, pointer provenance, ABA, or guard lifetimes;
- unreachable-before-retire, exactly-once reclamation, or use-after-free freedom;
- lock-freedom, fairness, or termination of retry loops under interference;
- generic Rust `Ord` laws, bounded machine keys, borrowed-key lookup, concrete
  value-pointer lifetimes, cursor hints, bucket sentinels, or the proposed
  backlink protocol. Value semantics in the SkipList model use natural numbers.

Natural numbers give a concrete lawful order for these models. Generalizing
to Rust's generic ordering and deriving the CAS model's premises from source
execution are further obligations. Remaining traversal/history refinement is tracked by
`starfish-core.73`; weak-memory and reclamation refinement by `starfish-core.74`.
The existing Rust stress, Loom, Miri, and reclamation gates remain necessary.
