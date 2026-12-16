# SortedList heap/CAS proof scope

`Starfish/SortedListCAS.lean` formalizes the mutation rules of the Harris-style
list in `starfish-core/src/data_structures/sorted/sorted_list.rs`. The proofs
are **conditional on valid mutation windows**. They do not yet prove that the
Rust traversal and retry program always establishes those windows.
The later [traversal/recovery layer](TRAVERSAL.md) derives the windows for an
executable head-rooted search and validated mutation primitives, and proves the
temporal null/strict-greater unlink conditions. The boundaries below describe
this first CAS layer on its own; full Rust refinement remains unfinished.

## Representation

`Heap` maps natural-number addresses to optional records. A `Record` contains
an immutable optional key and an atomic `Word`. The word contains a successor
address and a tag: `live`, `deleted`, or `updated`. The tag belongs to the node
holding that word. `none` is a null successor; address `0` holds the sentinel,
whose key is `none`. Ordinary keys are `some k`, so key `0` is not the sentinel.
UPDATE allocates a distinct address with the same key and atomically makes the
old node point to it with the `updated` tag. Payload values are abstracted away.

A `State` also carries a ghost chain. `Represents` checks that every chain
entry matches its heap record, including its exact successor and mark. The
chain is not an oracle available to Rust threads. It is a mathematical witness
used in the proofs. `represents_unique` proves that a given root has at most
one such null-terminated chain in a heap; `represents_nodup` proves the chain
cannot revisit an address. `reachable_iff_mem` connects membership in this
witness to traversal of actual heap links, including links of marked nodes.

`visible` excludes sentinels and both kinds of marked nodes. `Invariant`
requires the heap representation and strict ordering of visible keys.
Starting from the empty sentinel, `execution_from_empty` also proves sentinel
preservation, unique reachable addresses, and unique visible keys.

## Rust correspondence

| Rust operation | Lean rule and concrete CAS equation | Abstract effect |
|---|---|---|
| `cas_next`, `cas_next_weak` | `execute`, `cas_success`, `cas_mismatch`, explicit spurious failure | Failed CAS preserves the heap |
| `insert_from_internal` | `Step.insert`, `insert_is_cas`: privately initialize fresh node, CAS `pred.next` from successor to fresh | Insert the new key |
| `remove_internal` mark | `Step.mark`, `mark_is_cas`: CAS the victim's exact unmarked word to DELETE with the same successor | Remove exactly the victim key |
| `unlink_marked_node`, traversal helping | `Step.unlink`, `unlink_is_cas`: CAS unmarked predecessor past a marked victim | No visible-key change |
| `update_internal` | `Step.update`, `update_is_cas`: initialize same-key replacement, CAS old word to replacement + UPDATE | Preserve key membership while replacing node identity |
| Cached predecessor/successor words | `Attempt` carries thread, address, expected word and desired word | Compare against the current heap, including mark bits |

`frozen_predecessor_rejects_cas` proves that a CAS expecting an unmarked word
cannot publish through a marked predecessor, even if the pointer component
still matches. Heap framing lemmas prove that the other represented cells
remain valid after each local rewrite. No result-state invariant is assumed
as a premise of these mutation rules.

## Theorems about arbitrary finite traces

`Step` relates a thread's permitted mutation to an event: insertion, deletion,
or an abstractly silent step. UPDATE is silent **only at the key-set level**;
it would need a value-replacement event in a map model.

- `step_represents`: each permitted mutation preserves the heap/chain relation.
- `step_refines`: the new visible keys equal the corresponding sequential operation.
- `step_invariant`: representation and visible ordering are preserved together.
- `execution_refines`: any finite sequence of permitted steps, from arbitrarily
  interleaved thread identities, simulates the sequential event sequence.
- `execution_from_empty`: the same result from an actual empty sentinel state,
  with sentinel, address-uniqueness and key-uniqueness guarantees.
- `unlinked_unreachable`: a successful snip removes the victim's identity from
  root reachability, even if another node carries the same key.
- `unlink_keeps_victim_record`: the snip does not destroy its allocation.

The last two distinguish unlinking from reclamation. The model proves a
postcondition useful for retirement. It does not prove that every early-return
branch of Rust's unlink loop has established that postcondition, or that an
epoch grace period has elapsed.

## Checked interleaving examples

`SortedListCASExamples.lean` is built with the library. Its examples use ordinary
kernel reduction (`decide`), not `native_decide` or an external model-checker oracle.
They exercise concrete heap records and saved thread-local CAS attempts:

1. Thread 0 marks key 20. It disappears from visible keys but remains reachable.
2. Thread 1 inserts key 15 between the predecessor and the marked node. That
   CAS succeeds: it tests the predecessor word, not the successor's mark.
3. Thread 0's saved unlink CAS fails. The marked node is still reachable.
4. Thread 0 retries through the new predecessor. The snip succeeds, the old
   identity becomes unreachable, and its allocation still exists.

Other examples cover a marked predecessor with an unchanged successor address,
UPDATE winning against stale DELETE, DELETE winning against stale UPDATE,
spurious weak-CAS failure, and a complete insert/mark/unlink execution from the
initial sentinel. These are illustrative schedules; the trace theorem covers
all finite sequences satisfying `Step`, without a fixed bound on thread count
or trace length.

## Assumptions and remaining source refinement

The distinction between an algorithm model and Rust verification is essential:

- **Windows are premises.** Insertion assumes that visible prefix keys are
  below the new key and suffix keys above it. Mark and unlink require the
  appropriate live/marked nodes in a current represented window. The model
  does not assert that Rust rechecks these conditions atomically. Proving that
  traversal plus CAS validation implies them despite stale observations is
  the main remaining obligation in `starfish-core.73`.
- **Local control flow is incomplete.** `Attempt` models saved words and thread
  identity, but there are no Rust instruction program counters, full load/retry
  loops, cursor/bucket-sentinel traversal, or negative lookup results. In
  particular, the unlink helper's inference from a failed CAS returning null
  or a greater key, its equal-key/different-address recovery, and its frozen
  predecessor history argument are not proved here.
- **Sequential consistency is a modeling assumption.** Each `execute` observes
  one coherent current atomic word. The Release/Acquire CAS operations,
  relaxed private initialization and architecture-specific consume loads in
  Rust require a weak-memory publication/refinement argument. The code is not
  compiled or automatically translated into Lean.
- **There is no deallocation.** Detached heap records remain present, allocated
  addresses are never reused, and fresh publication requires an absent heap
  record. This abstracts guard protection, but cannot prove use-after-free
  freedom, ABA safety with reuse, exactly-once retirement, or guard lifetimes.
  Those obligations are tracked in `starfish-core.74`.
  `execute` has an `invalidAddress` diagnostic to make it a total function;
  `Step.failed` requires an allocated address, so this diagnostic is excluded
  from permitted traces. It is not a claim that Rust invalid dereferences are safe.
- **Mutation traces are not operation histories.** Invocation/response events,
  real-time ordering, unsuccessful operations and lookup results are absent.
  Thus `execution_refines` is a mutation simulation, not a full linearizability
  theorem for the public Rust API. No lock-freedom or fairness result is claimed.
- **Keys are natural numbers.** Generic lawful `Ord`, key borrowing, map values,
  destructor panics and allocation failure are outside this model.

The Lean build and axiom audit validate exactly the stated theorems under these
premises. They do not replace the production Rust concurrency and reclamation gates.
See [TRAVERSAL.md](TRAVERSAL.md) for the subsequently discharged window, saved-word,
frozen-path and historical-search obligations and for the remaining source boundary.
