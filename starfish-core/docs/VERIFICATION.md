# starfish-core — Verification

**Status:** IN PROGRESS (MPSC bounded Loom/ASan/stress gate implemented; planned collection
model, Kani, and CI artifacts outstanding)
**Crate:** starfish-core
**Key files:** `src/data_structures/sorted/skip_list.rs`, `src/data_structures/queue/mpsc.rs`, `internal/marked_ptr.rs`, `internal/sorted_collection.rs`, `trie/y_fast_trie.rs`, `src/common_tests/`, `tests/mpsc_queue_stress.rs`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). Dominant failure
> classes: **interleaving bugs and UB in unsafe pointer code** — the crate that produced the
> release-only SIGSEGV (2026-06-10) motivating the whole strategy. In the assume-guarantee
> split with the reclamation layer, this crate owns the *caller side* of the `defer_destroy`
> contract: proving nodes are unreachable before retirement.

## 1. Properties

Safety:

- **CO-1 — Unreachable-before-retire (the flagship; mirror of epoch's EP-1).** No backend
  calls `defer_destroy` on a node that an operation beginning *after* the call could reach.
  Per backend: SkipList — level-0 mark + full-tower mark/unlink under tower quiescence won via
  the `linked_height` handshake; SortedList — `unlink_marked_node` loops until confirmed
  unlink (3-case CAS-failure analysis); SkipTrie — unlink at every level *and* x-fast trie;
  YFastTrie — old Vecs/buckets retired only by the S-note completion-gate winner.
- **CO-2 — Exactly-once retirement.** Each node/value is retired exactly once: the
  `linked_height` two-RMW arbitration (single modification order picks one physical-phase
  winner); `MapEntry` claim/replace CAS uniqueness; the S-note `completed` gate. Double-retire
  is caught in debug by `DeferredGuard`'s duplicate detection.
- **CO-3 — Linearizability.** Point operations on `SortedCollection` and `MapCollection`
  must have a linearization point. In `SkipList`, successful map inserts publish at level 0.
  A `Pair` removal wins the delete mark and an update splices a same-key replacement.
  A `MapEntry` removal wins `claim_value` and an update wins `replace_value`. A claimed
  slot cannot be updated. For both maps, `is_empty()` must hold at some instant during
  the call, even with a paused writer. The O(1) map `len()` counter may lag membership
  during mutations. Exact length after writers finish requires map-only
  mutations and a completed counter update for every membership change.
  Traversals and counts follow the consistency guarantees documented on each method.
- **CO-4 — Pin discipline.** Every safe method pins before touching shared memory; every
  returned reference/iterator item carries overlapping protection (`make_ref` handoff);
  positions are move-only and never outlive their guard epoch (static-asserted non-`Copy`).
- **CO-5 — Marked-pointer algebra.** `MarkedPtr` round-trips preserve address bits; setters
  preserve the other mark; state `0b11` (DELETE|UPDATE) is never constructed.
- **CO-6 — Layout/provenance soundness.** FAM tower allocation size/offset arithmetic is
  correct for all `SkipNode` heights `1..=32` and `SkipTrieNode` heights `0..=127`, placing
  tower pointers strictly at `size_of::<Self>()` (past any trailing header padding for
  over-aligned payloads); post-initialization tower access goes only through raw
  whole-allocation accessors (`tower_slot`), with `alloc_with_key` zeroing at `tower_offset`
  and `HeadNode::new` initializing its inline `pointers` field; `UnpublishedNode` frees
  immediately and via the node's own deallocator.
- **CO-7 — Lock-freedom (progress).** Node-based collection operations do not spin on another
  thread's progress (documented explicitly for SkipList; the split-ordered sentinel and Y-fast
  split paths are helping loops). The segmented MPSC queue makes a narrower guarantee:
  producer-side coordination is lock-free, and its reservation-FIFO consumer exposes a
  nonblocking `try_pop_published` probe whose `None` deliberately covers both empty and
  unpublished-head states. Conventional `pop` resolves that state with `is_empty()` and waits
  rather than consuming a later slot. Allocation and producer-quiescent deallocation remain
  outside the producer-side progress proof.
- **CO-8 — Panicking user destructors remain a safe case.** Collection node deallocators may
  run unconstrained `T`/`K`/`V` destructors, so `Guard::defer_destroy` permits unwinding and
  requires only at-most-once callback invocation. Safe delete operations never depend on an
  impossible no-panic promise from their generic value types.
- **CO-9 — Segmented MPSC ownership and reclamation.** A global 64-bit reservation index never
  wraps or decreases; a successful ticket pins its block until publication, while a stale pointer
  is never dereferenced after its monotonic ticket CAS fails. One non-cloneable, non-`Sync`
  consumer observes reservation FIFO. Drained blocks are freed only after the
  preferred-flag/shared-fallback zero-RMW scan excludes the rare transition helpers that may hold
  an unticketed raw pointer. Published queued values are destroyed exactly once, with the shared
  first-panic-wins/fail-fast-during-unwind policy.

Drop-time canaries (already implemented, keep): "marked node at drop" panics in
SkipList/SortedList/SkipTrie; `debug_assert_unreachable` retire-while-reachable check with
per-path reason codes.

## 2. Current validation

- **Payload bounds.** Doctests for `starfish_crossbeam::EpochGuard` and
  `starfish_epoch::DomainGuard` check construction with borrowed and
  thread-bound values in lists, tries and split-ordered hash maps.
  [Collection bounds](../tests/collection_bounds.rs) checks transfer and
  sharing of `Cell`, `Rc` and owned values. It also checks that deferred
  destruction releases locally borrowed data.
- **Shared-key histories.** The [history test](../../starfish-crossbeam/tests/list_map_history.rs)
  checks all three list maps with both guards. Each history races insert,
  update and remove with a fourth call on one initially present or absent
  key. The checker tries every ordering consistent with completed calls
  and verifies each result and the settled contents. Controls reject a
  lost update and an ordering that contradicts the recorded intervals.
  These sampled histories complement the forced tower schedules below.
- **Worker progress.** Each worker completes a private insert/delete pair
  before sampling. Only measured rounds count toward the existing thresholds.
  A failed mutation, a missed warm-up deadline and a missed completion
  deadline have distinct diagnostics.
- **Lean SortedList specification** ([model and proof scope](../../verification/lean/README.md)):
  `lake build` in `verification/lean` checks strict order and uniqueness, exact
  insertion/removal membership, mark/unlink abstraction equations, and a conditional
  [heap/CAS mutation simulation](../../verification/lean/CAS.md) for natural-number keys.
  The latter proves sentinel preservation, unique reachable identities and root
  unreachability after a successful snip. Saved-CAS schedules exercise insertion during
  unlink, frozen predecessors, UPDATE/DELETE races and weak-CAS spurious failure.
  The [traversal/recovery layer](../../verification/lean/TRAVERSAL.md) checks
  executable head-rooted search ticks under interference, derives successful-CAS
  windows, and proves both frozen-predecessor early-return conditions (null or
  strictly greater key). Historical presence/absence witnesses cover searches
  whose result disagrees with membership at return; UPDATE preserves continuous
  key coverage. An equal-key/different-identity example refutes a non-strict
  unlink test. The audit enforces a standard-axiom allowlist across the project.
  The pinned Lean 4 project uses only `Std`, warnings as errors, and no admitted proofs
  or custom axioms. Complete Rust mutator/hint and history refinement (`starfish-core.73`)
  and weak-memory/guard/reclamation refinement (`starfish-core.74`) remain open. This
  does **not** establish full CO-1/CO-2 reclamation, CO-3 Rust linearizability, or CO-7
  lock-freedom; the model retains detached allocations and does not yet execute
  every public operation, hint path, or retirement/guard transition.

- **Lean SkipList tower arbitration** ([scope](../../verification/lean/SKIPLIST.md)):
  the same build/audit checks the two-RMW handshake, its literal byte encoding
  for heights 1..=32, and arbitrary-height lifecycle invariants. Cleanup ownership
  is unique after both RMWs and cannot precede builder quiescence. Adversarial
  schedules include upper publication after level-0 unlinking, paused notification,
  and partial towers. The routing layer preserves non-strict physical order and
  cross-level key agreement, including equal-key live upper slots. Successful CAS
  yields an unlink window; delayed null/greater observations and saved frozen
  successors remain valid through quiescent interference.

- **Lean SkipList traversal and removal**
  ([scope](../../verification/lean/SKIPLIST.md#from-search-to-retirement)).
  Top-down search with hints, recovery and helping establishes cache bounds
  and a historical level-zero hit or miss. The unlink loop checks equal-key
  advances and the replacement-pointer shortcut after a lost CAS. The joint
  model preserves lower-level records for published identities and agreement
  between heap reachability and tower flags. It
  derives quiescence from the cleanup ticket and the publication rule. A
  completed sweep establishes all-level absence and exactly one retirement.
  These are partial correctness results for modeled executions. CO-1 and CO-2
  still require the Rust guard, allocation and deallocation obligations.

- **Lean SkipList map operations** ([scope](../../verification/lean/SKIPLIST.md#level-zero-map-operations)).
  The level-zero model checks the old and new bindings for each admitted mutation,
  preservation of unrelated keys, single-winner removal, and the effects of helping.
  The emptiness proof allows arbitrary modeled changes between the head, link and
  value reads. The accounting proof allows delayed increments and decrements.
  `Map.settled_size` requires an empty list of pending counter updates.
  The CO-3 proofs assume sequential consistency and do not model Rust unwinding.
  The Rust regression tests pause publication accounting, value claims and
  replacement cleanup. Both epoch suites also check a stable key behind a
  concurrently changing first key.
  A fixed-height insertion pauses while linking its third level. The test
  checks that `is_empty()` marks a claimed entry, the inserter retires it
  exactly once and no level still links to it. The `tower_linking` tests
  interrupt linking before and after a deletion request, then check accounting,
  retirement and drop. They interrupt replacement both during old-node
  cleanup after the splice and while linking the new tower. The
  set insertion test checks that a published key survives an interrupted
  insert without changing the map counter. Another test arms a panicking
  comparator after inserting a smaller key in front of a claimed entry.
  Under `EpochGuard`, the [reclamation tests](../../starfish-crossbeam/tests/skip_list_map_reclamation.rs)
  force removal while the publisher is linking level three. In
  `epoch_pair_remove_during_insert` the publisher inserts a new key.
  In `epoch_pair_remove_during_update` it has just replaced a node.
  Both tests wait for removal to return before letting the publisher
  continue. They check the returned value, final count, survival under
  a held pin and eventual reclamation after release.
  `epoch_pair_remove_races_normal_completion` lets removal race the
  completion swap in both cases. Separate cases exercise unwinding during
  linking and a held value reference across removal and reinsertion.

- **The reclamation gate** (CLAUDE.md, normative): EpochGuard+ASan epoch stress suites, ≥10×
  release loops with `MALLOC_PERTURB_`, and release+debug-assertions canary runs for the
  Guard-backed collections; the segmented MPSC lane adds actual-code Loom models, Miri, ASan,
  release loops, and release+debug-assertions for its self-contained reclamation.
- **Shared generic suites** (`common_tests/`): 22 core + 16 stress sorted-collection fns and
  7 map fns, instantiated per backend × per guard (DeferredGuard in-crate: 63+45+35 rstest
  cases; EpochGuard in starfish-crossbeam). Includes linearizability, ABA, progress,
  extreme-contention scenarios (CO-3, CO-7 — sampled).
- Hand-written stress files: `sorted_list_stress_tests.rs` (overlaps the shared suite —
  consolidation candidate), `split_ordered_hash_map_tests.rs` (the only resize/collision
  coverage).
- Static assertions: position non-`Copy`, `MapEntry` Send/Sync matrix.
- Segmented MPSC functional and stress coverage: empty/FIFO boundary counts
  (1/191/192/193/1,000),
  deterministic last-slot helping, multi-producer exact-once/per-producer FIFO, partial and
  consumer-first final drop, exact value/block destruction, destructor panic aggregation, and
  O(1) index snapshots across block boundaries, non-fatal saturation of inconsistent advisory
  samples, the subprocess regression
  `panicking_post_claim_hook_payload_never_unwinds` for abort-on-panic post-claim test-hook
  enforcement, in-place large-payload block
  construction whose one-block footprint exceeds the test stack, a repeated two-producer
  transition-churn diagnostic,
  and a synchronized 17-thread
  production-TLS collision/fallback reclamation regression. The cross-crate reactor regression
  `unpublished_remote_head_uses_bounded_wait_then_dispatches`, enabled by the internal
  `mpsc_test_hooks` feature, pauses a claimed head and verifies the actual `Reactor::run`
  bounded-wait branch before publication. Under
  test-only `cfg(loom)`, the actual queue runs at capacity two with two preferred activity flags
  plus a shared fallback under eight
  bounded model families: concurrent publication, controlled reservation FIFO, the reactor
  snapshot/wake handshake, a producer snapshot racing head advancement and reclamation, a stale
  tail snapshot spanning repeated block transitions, the zero-observation/new-admission race, and
  distinct-slot plus forced-collision producer exit orders, and shared-fallback admission racing
  an in-progress quiescence scan. An external
  live-address oracle checks raw-reference acquisition plus critical
  tail-advance/publication accesses, making logically freed block use visible even though Loom
  does not track ordinary `Box` liveness. Monotonic ticket validation protects ordinary pushes;
  the activity/quiescence model supplies the residual transition-helper lifetime proof (CO-9).
- `ProbeGuard` instance-routing coverage: every `with_guard` constructor plus sorted `find`,
  map `get_ref`, trie predecessor queries, iterator/range construction and yield, and deferred
  destruction are observed through the supplied non-`Default` guard instance (CO-4).
- `safe_collection_delete_allows_a_panicking_user_destructor` exercises CO-8 through the safe
  `SortedList` API; `panicking_deallocator_does_not_skip_later_callbacks` checks the in-crate
  `DeferredGuard` cleanup policy before the first panic is propagated, while
  `reclaim_panics_resumes_first_and_leaks_secondary_payload` pins first-panic-wins ordering,
  continued callback execution, and the deliberate secondary-payload leak. If DeferredGuard
  cleanup itself begins during another unwind, the first callback panic is reported to stderr
  on a best-effort basis and then aborts the process immediately, before any later callback can
  run (`panicking_deallocator_during_unwind_aborts`).
- The [sequential Treap tests](../src/data_structures/sequential/treap.rs)
  verify key order, heap order and the minimum after priority increases,
  decreases and ties. They compare 4,096 seeded updates and removals with
  a `BTreeMap` and a scan for the minimum. A 256 KiB thread stack exercises
  lookup, insertion, leaf and two-child removal, traversal and destruction
  on skewed trees with 32,768 pointer keys and ordered deadlines in both
  directions. Per-value counters check that replacement, removal and
  teardown release each value exactly once. The `Treap` doctests cover
  declaration order for a borrowed key.
- [Collection bounds](../tests/collection_bounds.rs) checks type identity
  across the original imports and the `sequential` and `concurrent` modules.
  With integer keys and priorities, the test checks that a Treap with
  `u32` values is `Send + Sync`, one with `Cell<u32>` values is only `Send`,
  and one with `Rc<u32>` values implements neither trait. The `&mut self`
  signatures of `insert` and `remove` enforce exclusive writes.

Most collection coverage remains rung 2–3 sampling. The MPSC queue now adds bounded exhaustive
Loom exploration; the other unsafe collection protocols retain the exact model-checking gap
that let the 2026-06-10 SIGSEGV ship.

## 3. Known gaps

- **YFastTrie is the risk outlier**: the crate's most intricate protocol (freeze-CAS S-note
  split, generation counter, three `defer_destroy` sites behind one completion gate) has
  45 `unsafe` occurrences with **zero** inline `// SAFETY` comments, no integration tests
  (excluded from shared suites — implements neither trait), and only 13 inline tests.
- `MarkedPtr` (the live 2-bit one) has zero tests; the dead 3-bit variant has the tests.
- Loom currently covers only the segmented MPSC queue; the sorted collection protocols still
  have no exhaustive model. Miri is not yet a workspace CI gate, and there is no Kani coverage.
- Untested: `insert_sentinel` override path, `CountdownEvent`, `FutureExtension`.

## 4. Planned artifacts

- **V1 — loom: skip-list mark/unlink/retire/`linked_height` (CO-1, CO-2).** 2–3 threads
  racing insert/delete/update on 1–2 keys, few levels; assert exactly-once physical phase and
  no retire-while-reachable (reuse `debug_assert_unreachable` as the loom oracle). Requires
  the `cfg(loom)` atomic-aliasing pass. Tower loads already use Acquire. *This is the
  artifact that would have caught the 2026-06-10 bug deterministically.*
- **V2 — Kani: the sequential substrate (CO-5, CO-6).** Harnesses for `MarkedPtr` round-trips
  (all pointers × all mark states), FAM layout arithmetic (all heights), `is_visible`/
  `resolve_replacement` decision-table totality. Cheap, exhaustive-within-bounds, no refactor.
- **V3 — Miri in CI (CO-6).** The provenance rules are already documented; make them enforced.
  Start with the non-stress test subset for runtime reasons, including the targeted
  over-aligned layout/aliasing tests (`test_over_aligned_skip_node_*`,
  `test_over_aligned_concurrent_crud_and_reads`, and `test_over_aligned_skip_trie_*`).
- **V4 — loom: SortedList 3-case unlink + `MapEntry` claim/replace races (CO-1, CO-2, CO-3).**
- **V5 — YFastTrie remediation, then loom on the S-note protocol (CO-1, CO-2).** Ordering
  matters: first SAFETY comments + shared-trait (or dedicated) test coverage, then loom on
  freeze/help/complete. Consider whether trait integration should precede — it unlocks the
  whole shared suite for free.
- **V6 — Linearizability checking (CO-3).** lincheck-style randomized history checking over
  the `SortedCollection`/`MapCollection` API as a shared suite addition — every backend and
  guard inherits it.

Gate evolution: V1 joins the CLAUDE.md reclamation gate as item 5; V2/V3 run in CI
unconditionally; V5's loom scenarios gate Y-fast changes.

## 5. Non-goals

- Reclamation-protocol correctness *after* a valid `defer_destroy` (starfish-epoch /
  crossbeam scope — see the assume-guarantee split in the root doc).
- `Treap` concurrency (sequential by design).
