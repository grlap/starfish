# starfish-epoch — Verification

**Status:** IN PROGRESS (reclamation stress gate implemented; formal artifacts not started)
**Crate:** starfish-epoch
**Key files:** `src/domain.rs`, `src/deferred.rs`, `src/destruction.rs`, `src/token.rs`, `src/registry.rs`, `src/epoch.rs`, `src/domain_guard.rs`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). This crate is the
> highest-value proof target in the workspace: small state space, rarely-changing protocol,
> catastrophic failure mode (use-after-free in every collection above it).

## 1. Properties

Safety (a violation is memory unsafety somewhere above this crate):

- **EP-1 — No reclamation while reachable (the core property).** Garbage retired at epoch E is
  freed only after the domain epoch reaches E+2. Justification chain: advancing E+1 → E+2
  requires every live, joined reactor to have observed E+1 (**EP-2**), and a reactor observing
  E+1 can no longer hold references obtained under a pin at epoch E.
- **EP-2 — Advancement soundness.** `try_bump` CASes E → E+1 only after
  `all_live_reactors_observed(E)`: every published, non-retired counter has `local_epoch == E`.
  Null slots (never joined) and retired counters are correctly excluded.
- **EP-3 — Pin/close exclusion.** A pin can never coexist with a completed domain close. The
  SeqCst Dekker handshake (`domain.rs::pin` publish-pin-then-check-closed vs
  `registry.rs` close-then-check-pins) guarantees at least one side observes the other.
- **EP-4 — Join misses at most one advance.** A counter is published stamped with an epoch
  observed before publication and fast-forwarded if the domain advanced during the join window;
  since reclamation requires two advances, a single missed advance cannot violate EP-1.
- **EP-5 — Single-writer pin count.** `pin_count` is written only by the owning reactor thread
  (plain load+store is a complete RMW); cross-thread readers see it only for zero-pin
  assertions. `EpochToken` is `!Send` so the decrement always lands on the pinning thread.
- **EP-6 — Wraparound correctness.** The active epoch ring excludes `u32::MAX` (length divisible
  by 3, compile-time asserted), so `epoch % 3` bag rotation and `epoch_distance` remain correct
  across wrap; EP-1 holds across a wrap boundary.
- **EP-7 — Teardown never frees protected memory.** Counters stay published (retirement flagged
  out-of-band) while siblings drain; a counter with a live pin is *never* retired (assert +
  conservative stall instead); domains with live pins are leaked, not freed; destruction bags
  drain exactly once at teardown.
- **EP-8 — Path discipline.** The intrusive path (`deferred.rs`, reuses the object's first
  16 bytes) is only ever used for values already dropped and never again readable; objects that
  pinned readers may still traverse go through the non-intrusive side-memory path
  (`destruction.rs`), untouched until E+2.
- **EP-9 — Bag single-ownership (retirement/close mutual exclusion).** Garbage bags are mutated
  only (a) on the owning reactor thread under a pin published *before* the mutation (the Dekker
  makes it visible to any closer's zero-pin scan), or (b) in provably exclusive contexts:
  close-winner `DomainHandle::drop` after a zero-pin scan, the lifecycle-end sweep (all reactor
  threads joined), and last-`Arc` `Drop`. Per-reactor retirement is **flag-only** — it touches
  no bags — so it can never race a concurrent handle drop.
- **EP-10 — Read-side operations never touch freed storage.** For any domain reachable through
  a shared `Arc<EpochDomain>`, counter and slot-array memory is freed only by
  `Drop for EpochDomain` (last `Arc`, exclusive by definition) — never by lifecycle teardown,
  which drains bags but retains the storage. Public read-side calls (`try_bump`) from arbitrary
  threads therefore cannot scan freed memory. (Default-target `DomainGuard`s may retain the
  default domain's identity `Arc` and lifecycle id, but cannot expose it or pin without matching
  reactor TLS from that exact lifecycle; the default domain therefore still reclaims its slots
  at `uninit` for lifecycle reuse.)
- **EP-11 — Reactor indices cannot alias across coordinator lifecycles.** Every dynamic domain
  carries its process-unique owning lifecycle id. `pin` checks the current reactor TLS stamp
  before indexing the domain's counter slots, and per-reactor teardown snapshots only domains
  stamped with its active lifecycle. Reactor 0 in lifecycle A therefore cannot mutate or retire
  the owner-local bags assigned to reactor 0 in lifecycle B.
- **EP-12 — Bump/close linearization.** `try_bump` publishes an active-bump participant before
  checking `closed`; the close winner publishes `closed` before waiting for all participants.
  An overlapping bump therefore finishes before close drains, while a later bump returns false
  without scanning counters or mutating the epoch.
- **EP-13 — Destruction callbacks are re-entrancy-safe.** Reactor-side catch-up detaches callback
  batches, publishes the newly observed local epoch, and finishes the old intrusive-bag pass
  before invocation. No mutable bag borrow spans user code, and nested pin/defer operations tag
  new garbage with the current epoch after the outer pass can reach it. Terminal drains do not
  support callback re-entry.
- **EP-14 — Panicking destruction callbacks do not strand the detached batch during normal
  execution.** Reclaim catches each callback panic, continues every other detached callback, and
  uses one accumulator across all three lists when a generations aggregate itself drops. It
  extends the same collection policy across terminal counter and registry-slot drains before
  resuming the first panic. Catch-up unwind retracts only its own published dynamic pin. If cleanup
  is already running during an existing unwind, the first callback panic is reported to stderr on
  a best-effort basis and aborts the process immediately before later callbacks can run
  (`panicking_destroy_fn_during_unwind_aborts`). Each callback remains at-most-once; on the
  recoverable normal path, a callback that panics before freeing its own node may conservatively
  leak that node.

Liveness (a violation is a stall/leak, not unsafety):

- **EP-L1 — Advancement liveness.** If every live reactor pins (and thereby observes) regularly,
  `try_bump` eventually succeeds and all garbage is eventually freed. *Known violation today:*
  idle reactors never observe epochs (issue `w-f94e6f5ed3ab`). (The former gap G2 — a shut-down
  reactor's frozen counter permanently blocking a dynamic domain — is fixed: `uninit_reactor`
  retires this reactor's counter in every joined domain, and retired counters are excluded from
  advancement.) Note EP-L1 violations are the *designed* failure direction: the protocol
  prefers stalls over frees (EP-7).

## 2. Current validation

| Property | Covered by |
|---|---|
| EP-1 | `epoch_reclamation_after_two_advances`, `epoch_reclamation_frees_memory`, `multi_reactor_reclamation_waits_for_every_live_reactor`, `destruction_reclaim_fires_exactly_at_e_plus_2`, `segmented_and_raw_destructions_reclaim_exactly_once` |
| EP-2 | `epoch_bump_and_catchup`, `epoch_multi_reactor_bump_blocked_by_lagging_reactor`, `absent_counter_slot_does_not_stall_live_reactors` |
| EP-3 | `pin_after_close_panics`, `handle_drop_with_live_pin_panics_and_sweep_drains_abandoned_close`, `first_lazy_join_pin_racing_handle_drop_never_allows_both_to_succeed` (forced-overlap sampling of counter publication plus the Dekker's at-most-one-success guarantee), `nested_pin_retracts_to_prior_depth_when_close_wins`, `domain_pin_off_reactor_panics` |
| EP-4 | `dynamic_join_starts_at_current_domain_epoch` (fast-forward path; the racing interleaving itself is a V2/loom target) |
| EP-5 | `epoch_multi_pin_unpin`, `pin_count_increment_accepts_boundary_and_rejects_wraparound`, `destruction_callback_retained_pin_preserves_default_pin_depth`, default-domain repin trio (`repin_reclaims_only_when_the_guard_is_the_sole_pin`, nested/formerly-nested tests), `dynamic_domain_repin_catches_up_and_reclaims` |
| EP-6 | `active_epoch_wraps_without_stalling_multi_reactor_reclamation`, `destruction_bag_wraparound` |
| EP-7 | `counter_lifetime_extends_until_all_reactors_join`, `parked_epoch_guard_is_cancelled_before_counter_retirement`, `terminal_parked_future_destructors_keep_epoch_tls`, `panicked_reactor_does_not_stall_surviving_reactor`, `destruction_bags_drained_on_teardown`, `live_pin_handle_drop_during_unwind_does_not_double_panic`, `retire_reactor_rejects_out_of_range_index_in_every_build` |
| EP-8 | `epoch_deferred_delete_small_type`, `token_defer_delete_targets_token_domain`, `deferred_layout_encoding_accepts_regular_layouts`, `deferred_layout_encoding_accepts_u32_boundaries`, oversized size/alignment rejection, zero-sized-type rejection, and the no-pin contract assertion |
| EP-9 | `handle_outliving_lifecycle_is_closed_and_drained`, `reactor_shutdown_retires_all_joined_domains`, `handle_drop_with_live_pin_panics_and_sweep_drains_abandoned_close` (flag-only retirement + exclusive drains + abandoned-close recovery; the racing interleavings are V2/loom targets) |
| EP-10 | `try_bump_racing_lifecycle_teardown_is_safe` (external-thread `try_bump` hammered across `join_all`; UAF regressions surface under ASan/MallocScribble) |
| EP-11 | `cross_lifecycle_pin_is_rejected_before_counter_access` (two concurrently-live coordinators with colliding reactor indices), `lifecycle_snapshot_excludes_live_foreign_domains` |
| EP-12 | `try_bump_racing_close_cannot_advance_after_close_returns`, `try_bump_racing_lifecycle_teardown_is_safe` |
| EP-13 | `destruction_callback_can_reenter_epoch_and_defer`, `destruction_callback_retained_pin_preserves_default_pin_depth`, `reentrant_intrusive_deferral_survives_multi_epoch_catch_up`, `panicking_destroy_fn_finishes_the_detached_batch`, plus the segmented/exact-once destruction tests |
| EP-14 | `panicking_destroy_fn_finishes_the_detached_batch`, `panicking_destroy_fns_finish_implicit_generations_drop`, `panicking_destroy_fn_finishes_implicit_reclaim_batch_drop`, `panicking_destroy_fn_during_unwind_aborts`, `dynamic_first_pin_panic_retracts_its_published_pin`, `dynamic_repin_panic_preserves_the_live_token`, `dynamic_terminal_drain_collects_panics_across_counters`, `default_terminal_drain_collects_panics_and_allows_reuse`; core-side safe generic coverage in `safe_collection_delete_allows_a_panicking_user_destructor`, `panicking_deallocator_does_not_skip_later_callbacks`, and `panicking_deallocator_during_unwind_aborts` |
| Multi-domain independence | `cross_domain_independence`, `lazy_join_leaves_non_participants_out`, `dynamic_domain_create_pin_bump_and_destroy`, `dynamic_domain_multi_reactor_teardown_stress_drains_once`, `tls_create_domain_off_reactor_panics` |
| DomainGuard identity and overlap | `default_target_rejects_cross_lifecycle_use_before_traversal`, `default_target_rejects_later_lifecycle_of_the_same_epoch`, `guarded_ref_pins_only_its_own_domain`, `custom_target_clone_and_failure_paths` |
| DomainGuard concurrent reclamation | `domain_guard_reader_delete_and_bump_stress` (overlapping cross-reactor reads, deletes/inserts, and external bumps) |
| Reclamation stress gate | the full `starfish-epoch` package (library plus `epoch_test` and `domain_guard_test`) and `starfish-crossbeam/tests/*_epoch.rs`, both under ASan, ≥10 poisoned release iterations, and release+debug-assertions (see the CLAUDE.md gate) |

All existing coverage is **rung 2–3** (sampled tests). Nothing explores interleavings
exhaustively — the Dekker, join-vs-bump, and retirement/close exclusion (EP-9/EP-10) races are
exactly what V1/V2 below exist to close.

## 3. Known gaps

Test coverage holes: slot-bounds panics and exhaustive exploration of the racing interleavings
behind EP-3/EP-4/EP-9/EP-10/EP-12. EP-3 and EP-12 now have forced-overlap multi-threaded stress tests, while
V1/V2 remain necessary to explore every window. No loom or Miri exists in the crate (the
destruction-bag unit logic is Miri-eligible; the coordinator lifecycle tests are not).

Code/design gaps from the 2026-08-20 survey — status after the domain-refactor completion and
the same-day review fixes:

- **G1 — resolved.** Coordinator teardown runs the registry's lifecycle-end sweep: dynamic
  domains are closed, their bags drained, retired slots released. Memory reclamation stays with
  the last `Arc` (EP-10).
- **G2 — resolved.** `uninit_reactor` retires this reactor's counter in every joined domain
  (flag-only; EP-9), so a shut-down reactor no longer blocks a dynamic domain's advancement.
- **G3 — resolved.** A panicked `DomainHandle::drop` now publishes an
  `abandoned` slot state via an unwind guard, so the lifecycle-end sweep claims the
  orphaned close and drains it once the pins are provably gone (review finding: without
  this, a won-but-panicked close looked like a mid-flight dropper forever and its garbage
  never drained). If a live-pin drop happens during an existing unwind, it returns after
  publishing `abandoned` instead of raising a second panic and aborting the process.
- **G4 — resolved.** `docs/epoch-domains.md` now carries an accurate implementation boundary,
  the "Deviations from the proposal" list, and updated phase checkboxes. Phase 4's Guard-trait
  signature change has landed in starfish-core/crossbeam, and `DomainGuard` +
  `DomainRef` have landed with coordinator-based integration tests
  (tests/domain_guard_test.rs).

## 4. Planned formal artifacts

In dependency order; each becomes a gate when it lands.

- **V1 — Model-checked protocol (rung 6, Stateright).** State machine over N reactors ×
  {pin, unpin, observe/reclaim, try_bump, join, close, retire, defer(E)}, including the
  active-bump close handshake and an explicit
  garbage set tagged by epoch. Checks EP-1..EP-4, EP-6, EP-7 exhaustively for small N (2–3
  reactors, ≥1 wrap boundary). Lives in `starfish-epoch` as `cfg`-gated Rust; the model's
  transition names mirror the real functions so drift is reviewable.
- **V2 — loom on the handshakes (rung 5).** The pin-vs-close Dekker, join-vs-bump window, and
  the repin/nested-pin rules, on the *real* atomics (requires the `cfg(loom)` aliasing pass).
  This is what V1 cannot see: the actual orderings (`SeqCst` fences, the Release unpin) rather
  than an idealized model.
- **V3 — Veil proof (rung 8, research track).** The V1 state machine transcribed to Veil
  (Lean 4): prove EP-1 inductively (unbounded N, unbounded epochs) instead of checking it for
  small N. The inductive invariant is expected to be the interesting deliverable — roughly
  "for every reactor R and epoch E: pinned(R) at E ⟹ no garbage tagged < E−1 is freed", plus
  the counter-exclusion facts that make it inductive. This is the designated LLM-writes-proofs
  experiment; the Stateright model is its executable cross-check.

Gate once V1/V2 exist: any change to `domain.rs`, `deferred.rs`, `destruction.rs`, `token.rs`,
`registry.rs` advancement/pin/close/teardown logic must pass V1 + V2 in addition to the
existing reclamation stress gate.

## 5. Non-goals

- Verifying crossbeam-epoch (`starfish-crossbeam` trusts the crossbeam crate).
- Verifying collection-side retirement decisions (the `linked_height` handshake, unlink proofs)
  — that is starfish-core's verification scope; this crate only guarantees what happens *after*
  a correct `defer_destroy`.
