# SkipList map operations, tower quiescence and cleanup ownership

This is a kernel-checked model of the ordinary-node deletion handshake in
[`skip_list.rs`](../../starfish-core/src/data_structures/sorted/skip_list.rs),
plus level-zero map operations, multi-level routing and adversarial schedules.
The model follows a search down to level zero and a selected tower from
base publication to retirement. Completed removal implies unreachability
on every modeled level. The [proof boundary](#exact-proof-boundary) lists
the source assumptions and the remaining Rust obligations.

Run `lake build` and `lake env lean -DwarningAsError=true Audit.lean` here.
The audit checks declarations whose names begin with `Starfish` against
Lean's three standard logical axioms. Run `lake env leanchecker --verbose Starfish`
to replay the imported modules. The project remains independent of Cargo.

## Why a skip list needs another proof layer

Level 0 determines membership. Upper levels still contain routing links to a
logically deleted node, and an inserter can have passed its deletion check before
another thread marks level 0. That inserter can subsequently publish an upper
link. Neither logical absence nor unlinking level 0 alone permits retirement.

The inserter's `PendingTower` guard performs `linked_height.swap(height, AcqRel)`
after its tower loop stops, including when a comparison unwinds. Lean models
the completion step and assumes it runs. The Rust `tower_linking` tests check
the unwind paths. The logical-delete winner
performs `fetch_or(DEL_PENDING, AcqRel)`; `DEL_PENDING` is `0x40`. On that word's
modification order, exactly one RMW sees the other's signal:

| RMW order | Cleanup owner | Final byte |
|---|---|---|
| notifier, then builder completion | inserter | `height` |
| builder completion, then notifier | deleter | `height \| 0x40` |

The completion byte reports **quiescence**, not the number of upper levels
actually published. A stopped partial tower is still completed for this purpose.
The model keeps logical marking separate from notification so a paused notifier
does not accidentally collapse these two atomic steps.

## Source correspondence

| Rust source symbol / operation | Lean transition or definition |
|---|---|
| Ordinary-node allocation, `linked_height = 0` | `Handshake {}` |
| `PendingTower::drop`, completion `swap` and pending-bit branch | `finish`, `finishTower` |
| `mark_and_unlink`, winning level-0 mark | `TowerStep.markZero` |
| Winning deleter's `fetch_or` and old-word equality branch | `notify`, `notifyTower` |
| `insert_at_level`, stores to unpublished slot | `TowerStep.prepare` |
| Upper-level publication CAS | `TowerStep.publish` |
| `physical_delete`, upper marking after quiescence | `TowerStep.markUpper` |
| Validated successful helping/unlink splice | `TowerStep.snip`, `snip_one_level` |
| Unique physical-delete continuation reaching `defer_destroy` | `TowerStep.retire` |
| Clean-word bypass CAS in `unlink_at_level` | `Routing.successful_snip`, `cleanup_bypass_enabled` |
| Clean predecessor below target, null/greater successor | `absence_probe_sound`, `delayed_null_absent`, `delayed_greater_absent` |
| Frozen victim successor reused after interference | `saved_marked_word` |
| Cleanup confirmed at every level | `completed_cleanup_unreachable`, `certified_retirement` |
| Level-zero insertion after predecessor validation | `Map.publish_cas` |
| `Pair` replacement splice and delete mark | `Map.pair_update_cas`, `Map.pair_delete_cas`, `Map.pair_no_second_winner` |
| `MapEntry::replace_value` and `claim_value` | `Map.entry_write`, `Map.claim_swap`, `Map.entry_no_second_winner` |
| `resolve_replacement` and delayed reads of a candidate | `Map.move_tracks`, `Map.miss_witness`, `Map.read_binding` |
| `map_is_empty` load sequence and helping | `Map.probe_sound`, `Map.help_front`, `Map.help_claim` |
| Delayed changes to the map size counter | `Map.balance`, `Map.settled_size` |
| `find_position`, `find_node_internal`, hint and recovery branches | `Search.Tick`, `Search.search_result`, `find_candidate` |
| `snip_marked_node` and predecessor recovery | `Routing.bypass_enabled`, `Search.snip_edge`, `Routing.recover_below` |
| Matching publication CAS after search, upper insertion | `searched_insert`, `upper_publish` |
| `unlink_at_level` including equal keys and CAS mismatch | `Routing.UnlinkStep`, `Routing.unlink_safe`, `Routing.replacement_absent` |
| Bottom-up publication and descent through a retained allocation | `Projection.lower_move`, `Search.run_lower`, `RefinementExamples.descend_after_reinsert` |
| Publication through the two `linked_height` RMWs | `Projection.Build`, `Projection.build_projects`, `Projection.owner_quiet` |
| Upper-level mark, descending scans and final retirement | `Projection.mark_enabled`, `Projection.Sweep`, `Projection.searched_delete` |

`finished` and `notified` are ghost program-counter flags making the two RMWs
one-shot. `claims` records which branch won; `tickets` records an outstanding
physical-delete continuation. None is an additional runtime lock or flag.
`linked level` abstracts root reachability, not merely the node's own successor.
The model begins just after level-0 publication, with a fixed positive height.

## Level-zero map operations

[`SkipListMap.lean`](Starfish/SkipListMap.lean) extends the sequentially
consistent heap and chain from `SortedList.CAS` with a value slot for each
allocation identity. Keys and values are natural numbers. The abstract
map skips marked carriers and HEAD. A structurally live `MapEntry` with a
null slot is already absent. The invariants require a strictly ordered set
of live structural keys, nondecreasing physical keys, and reachability of
every live record. All three properties are preserved from the empty map.

`Map.from_empty` proves that every finite sequence of admitted mutations
agrees with a sequential map. Each edit identifies the previous binding,
changes only that key and preserves all other bindings. A `Pair` update
changes the carrier and the value in one step. A `MapEntry` update keeps
the carrier. The swap to null removes the value and subsequent marking
and unlinking preserve the abstract map. `Map.no_revival` applies to the
claimed identity even after reinsertion of the key in a new allocation.

[`SkipListMapCAS.lean`](Starfish/SkipListMapCAS.lean) derives current
windows for successful insertion, deletion and replacement from matching
live words. Insertion also checks the two local key bounds. The proofs
establish that the modeled CAS produces the heap of the corresponding
map move. A marked `Pair` rejects any later live-word CAS on that identity.
For `MapEntry`, the model separates a value comparison from the remover's
unconditional exchange with null. Only one remover can receive a value
from an allocation. An earlier claim also prevents a successful update.

[`SkipListResolve.lean`](Starfish/SkipListResolve.lean) starts with a saved
live candidate or a chain of frozen UPDATE links to one. While the key
stays present, following those links still leads to its current carrier
after arbitrary modeled interference. A miss due to a DELETE mark or a
null slot has an absence witness within that history, even if the key has
already been reinserted by the time the reader returns. For a live carrier
and a later successful value read, the `Pair` value is witnessed at the
unmarked link read and the `MapEntry` value at the slot read. These results
assume the initial candidate has been obtained correctly.

[`SkipListEmpty.lean`](Starfish/SkipListEmpty.lean) gives the HEAD, successor
and value loads separate snapshots. Arbitrarily many admitted mutations can
intervene. A returning probe has a witness during that iteration.

* A null HEAD link witnesses an empty map at the HEAD read.
* A clean first node with a value witnesses a live binding at the successor
  read. A later non-null value excludes an earlier claim on that identity.
* A marked node or a tombstone requires a retry. A successful HEAD bypass
  uses the frozen successor, including a same-key replacement. Helping
  mark a claimed node remains valid even after a smaller key becomes first.
  Neither action changes the abstract map.

[`SkipListCount.lean`](Starfish/SkipListCount.lean) records one pending
increment or decrement per membership change. These obligations exist only
in the proof and may be discharged in any order. Counting the keys of the
abstract map gives the counter plus the sum of the outstanding changes.
The counter is exact when the obligations are exhausted. This result assumes
unbounded signed arithmetic, a current counter read and exactly one payment
per change. It gives no snapshot guarantee for `len()` during mutation.

[`SkipListMapExamples.lean`](Starfish/SkipListMapExamples.lean) constructs
histories starting from empty for both backends. Key 20 stays present while
key 10 is inserted and removed. Paying the decrement first leaves a zero
counter. Additional schedules check delayed cleanup of a claimed entry,
a miss after reinsertion and bypass of a replaced `Pair` before the writer finishes.

## Checked tower results

- `SkipListHandshake.lean`: exact reachable handshake states, at most one owner,
  an owner only after both sides signal, exactly one owner when both RMWs run.
  `byte_encoding` checks the actual bit operations for every source-supported
  height 1 through 32 and each abstract word state.
- `SkipListTower.lean`: preservation of the lifecycle invariant for arbitrary
  finite interleavings and arbitrary positive heights. Upper marks require a
  stopped builder, so preparatory plain stores cannot erase a cleanup mark.
  Retirements plus outstanding tickets equal issued claims. Retirement is at
  most once, and a retired tower remains quiescent and detached at every level.
  `cleanup_conservation` proves exactly one outstanding-or-consumed cleanup
  after both RMWs; it does not assert eventual scheduling of that cleanup.
- `SkipListLevels.lean`: projects each level onto the existing functional
  heap/chain representation. A local validated splice preserves all represented
  levels and removes the victim from that level alone. Retirement requires
  absence from **every** level, plus the separate quiescence guarantee.
- `SkipListExamples.lean`: relation-checked schedules for deletion during
  linking, helping at level 0 before a late upper publication, and a paused
  notifier with a partial tower. Concrete heaps show why level-0 absence alone
  is insufficient and why a frozen predecessor pointing beyond the victim is
  not a valid absence test.

The last example first removes a predecessor, then publishes the victim on that
level. The detached predecessor's frozen successor points beyond the victim,
which is still root-reachable. This is a valid per-level mutation history, not
a claim of a fully modeled cross-level Rust execution. It supports the source's
requirement to reject marked predecessor slots before early-return tests in
`unlink_at_level`. The SortedList temporal lemmas require an earlier observed
edge to the victim; that premise cannot be assumed for a cached upper-level
predecessor predating the victim's publication.

## Routing heaps and composed cleanup

`SkipListRouting.lean` uses a distinct invariant from the sequential set model.
Upper routing levels may contain **two unmarked nodes of the same key** while
one is logically absent at level zero. Non-strict physical ordering is preserved
through publication, marking and helping. One immutable directory maps identities
to keys across every level, including retained detached records. Per-level heaps
contain published slots only; initialization of still-private upper slots is
not a shared-heap transition here.

`Routing.successful_snip` takes the actual predecessor CAS result and a frozen
victim word. It derives current adjacency from the full-word match and live-slot
reachability, then proves victim absence after the CAS. The caller does not supply
a current chain window. Failed/spurious CAS retains the heap, as in the underlying
CAS model. Keys and already-marked words persist through permitted mutations.

`SkipListUnlink.lean` checks null and strictly-greater absence tests. Its supported
fast probe requires a **strictly smaller, clean predecessor**. It refuses frozen
predecessors, equal-key successors and equal-key predecessors; a bypass through
an equal-key predecessor is still supported by the CAS theorem. Temporal lemmas
allow the predecessor-word and successor-key loads to be separated by arbitrary
quiescent interference, even if the predecessor itself is meanwhile detached.
The later key read identifies the same immutable key, and victim absence cannot
be invalidated without publishing the victim again.

`SkipListCleanup.lean` combines these heaps across arbitrary heights. A ghost
`cleared` flag records a level certified by successful bypass CAS, a checked
probe, or one of the delayed-load rules. Arbitrary other-node publication,
marking and helping can intervene. Each step preserves representation, shared-key
agreement, ordering and every previously obtained certificate. Whole executions
project to the local interference histories used in the temporal proofs.
`completed_cleanup_unreachable` derives all-level heap unreachability from
completion; `certified_retirement` passes that fact to the ownership model and
proves the resulting retirement count is exactly one.
Here "all levels" means indices below the supplied model height; proving that
the Rust allocation's height excludes links at every other index remains part
of the source/layout correspondence.

`SkipListCleanupExamples.lean` tests the individual level projections with an equal-key
upper routing run, bottom-level unlinking, another node's publication, an absent
partial-tower level, and upper-level cleanup. These projections can have
independent allocation sets. The joint model below imposes bottom-up publication.
Additional schedules cover a
predecessor dying between loads, insertion after an observed null, stale-CAS
mismatch, and the conditional retirement bridge. A counterexample proves why
publication quiescence is essential: an absence certificate can become false
when the victim is allowed to publish at a previously empty level.

## From search to retirement

[`SkipListSearch.lean`](Starfish/SkipListSearch.lean) models a top-down
search with an arbitrary starting level inside the height bound. Each
transition handles one branch of the search or one competing routing
mutation on any level. A hint must advance the predecessor and remain
strictly below the target. A frozen predecessor, including a hint that
became stale, triggers recovery. Recovery scans higher cached entries
until it finds a usable predecessor or falls back to HEAD. The cache only
contains predecessors strictly below the target.

The initial search and construction states satisfy `Projection.LowerSlots`.
Every published identity has a record at every lower level. These records
can already be marked or detached. For each publication, including interference,
`BottomUp` checks the lower records of the newly published identity.
`Projection.lower_move` derives preservation for the whole heap from that
local condition and retention of old records. `Search.run_lower` proves it
for every snapshot. The same invariant is part of the tower correspondence
through construction, cleanup and retirement.

The search history records the heap used for each observation. At level
zero, a matching key has a clean carrier at the candidate read. A null or
greater candidate witnesses structural absence at the earlier predecessor
read or helping CAS. A new insertion can precede the response. The match
supplies the precondition of `Map.miss_witness` for a later claim or
replacement. A structural hit alone cannot establish a live value.

[`SkipListPaths.lean`](Starfish/SkipListPaths.lean) and
[`SkipListUnlinkLoop.lean`](Starfish/SkipListUnlinkLoop.lean) extend the
strict predecessor probe with a traversal history. After advancing onto a
different identity with the same key, the cursor carries a path to the
target for as long as it remains linked. Insert, replacement, marking
and bypass preserve the path to a retained target. This permits concurrent
changes between reading a clean edge and testing its successor.

| Rust return reason | Checked justification |
|---|---|
| 1 | A successful full-word bypass removes the target from the represented chain. |
| 2, 4 | A clean predecessor points to null or to a strictly greater successor. A retained target would have to be in that suffix. |
| 5, 6 | A clean predecessor load (5) or a failed CAS returning a clean word (6) already points to the frozen successor. Continued membership would produce a cycle through the target. |
| 7, 9 | The same suffix argument applies to the clean actual word returned by a failed CAS. |

The model permits skipping the greater-key exit. When `is_empty` owns
physical cleanup it starts at HEAD and follows identities without key
comparisons. `identity_walk` advances past a greater key to the null link.
Marked actual words trigger recovery before any absence test. A helper
can also bypass a different marked node and retry. The only sentinel in
this model is HEAD. The defensive successor-sentinel cases 3 and 8 are
outside the modeled branches.

The owner can compare the successor identity before reading a candidate key.
`RefinementExamples.helped_update` exercises the clean-load exit when a
helper has already linked a same-key replacement. The `base_absent` example
first crosses a different node with the target key, then finds the frozen
successor. The distinction matters because key equality alone cannot prove
absence. The proof uses `replacement_absent` for a published slot. For an
unpublished upper slot the model has no record, which already implies
absence. Rust only compares the saved address in that case. It never
dereferences a potentially obsolete pointer from the unpublished slot.

[`SkipListProjection.lean`](Starfish/SkipListProjection.lean) relates
every represented level to the selected tower's linked and marked flags.
If a routing move drops an identity, its *previous* word was marked.
This proves the premise of `TowerStep.snip`. A fresh publication, a mark
or a change affecting another identity also yields a corresponding step.
Pair replacement both marks the old carrier and publishes the new one.

[`SkipListConstruction.lean`](Starfish/SkipListConstruction.lean) begins
immediately after level-zero publication. Only a running builder can
publish the selected identity above level zero. This permits a late
publication after the base mark. Once both RMWs run, the ownership proof
supplies a unique outstanding ticket. It implies builder completion and
therefore excludes further publication, even at an unfilled level.

[`SkipListSweep.lean`](Starfish/SkipListSweep.lean) models the descending
loop. An upper slot can be missing, already marked or marked by a successful
CAS. The cleanup ticket implies the base mark. Each returning scan establishes
absence on its level. Concurrent changes during all later scans preserve
those results. `Projection.physical_delete` derives the final heap and
tower facts, enables `TowerStep.retire` and proves the resulting retirement
count is one. Its inputs contain no final reachability agreement, per-level
absence certificates or supplied ownership ticket.

[`SkipListRefinement.lean`](Starfish/SkipListRefinement.lean) connects
these layers. A matching predecessor word and a completed search justify
base insertion. The upper insertion theorem permits equal routing keys.
Admitted map histories with a shared directory project to the building
tower and a sequential value history. `Projection.searched_delete` uses
the search's cache even across a delay or a change in traversal height.

[`SkipListRefinementExamples.lean`](Starfish/SkipListRefinementExamples.lean)
checks a three-level schedule with a hint, a late publication after the
base mark, an incomplete tower, equal routing keys and a lost CAS taking
reason 6. The replacement key is inserted at the base after the old
carrier is bypassed. Its new identity is then published at level one.
`upper_only_rejected` rules out omitting the base insertion, and
`descend_after_reinsert` reads that base slot on a search for 30.
A separate schedule freezes a hint before its next load and
then recovers and helps. A counterexample rules out starting arbitrarily
at an equal-key predecessor.

## Exact proof boundary

The proofs quantify over finite executions of hand-written, sequentially
consistent transitions. They assume valid input levels, immutable keys,
protected allocations without reuse and the source's publication and
marking permissions. A single tower is tracked through cleanup. Other
identities may take any allowed routing step. Theorems for completed
searches and sweeps give partial correctness. They do not prove that an
operation completes, that every Rust instruction has a matching step,
or that every proposed trace is executable in Rust.

The recovery selection abstracts height and liveness checks as Boolean
choices. Successful hint reads and CAS operations use represented slots.
The model omits private slot bytes, pointer layout and proofs that every
access is in bounds. The search and cleanup can use separate histories
sharing a directory. Composing full public invocation/response histories,
proving lock-freedom, and deriving each retry and counter payment from Rust
remain separate obligations. Other open questions include acquire/release
visibility, pointer provenance, allocation reuse/ABA, guard protection,
value destruction and actual deallocation.

The arbitration model is tracked as `starfish-core.75` and the multi-level
refinement as `starfish-core.76`. Weak-memory and reclamation refinement
remains `starfish-core.74`. Rust stress, sanitizer and reclamation gates
remain necessary.
