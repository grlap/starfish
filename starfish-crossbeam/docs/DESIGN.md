# starfish-crossbeam — Design

**Status:** IMPLEMENTED
**Crate:** starfish-crossbeam
**Key files:** `src/epoch_guard.rs`, `src/lib.rs`

> Crate-level design rationale. Cross-crate view: [docs/DESIGN.md](../../docs/DESIGN.md).
> Benchmarks: [benchmarks.md](benchmarks.md), [profile.md](profile.md).
> Verification: [VERIFICATION.md](VERIFICATION.md).

## 1. What this crate is

The production-ready bridge between starfish-core's collections and **crossbeam-epoch**
reclamation: `EpochGuard` implements `starfish_core::guard::Guard`, plus type aliases
(`EpochSkipList`, `EpochSkipListMap`, `EpochHashMap`, …) and the workspace's concurrency
benchmark/profiling harness. Until starfish-epoch's `DomainGuard` lands (its Phase 4), this is
the only real reclamation available to collections — and it is the substrate of the
lock-free reclamation validation gate (CLAUDE.md).

## 2. `EpochGuard` design

- **A ZST.** The guard instance stored inside every collection carries no state; this is what
  keeps collections `Send + Sync`. All actual state lives in crossbeam's global collector and
  thread-local participants.
- `pin()` → `crossbeam_epoch::pin()`; per-operation, matching the `Guard` trait's split between
  the stored instance (retirement scheduling) and per-op read protection.
- `defer_destroy` pins, schedules via `defer_unchecked` (the closure is not `Send` in general),
  and unpins immediately — destruction is globally managed, so the retiring thread holds no
  obligation past the call. The vetted crossbeam-epoch 0.9.21 collector (`Cargo.toml` minimum,
  re-vetted `Bag::drop`) does not catch a
  deferred callback panic: it propagates from whichever participant collects the bag, possibly
  an unrelated operation, and later callbacks in that bag may remain unexecuted.
- **`EpochRef` is the handoff type**: `make_ref` takes an *additional, overlapping* pin that the
  returned reference owns. It is deliberately `!Send` (a crossbeam guard must be dropped on the
  thread that pinned) but `Sync` where `T: Sync` (sharing `&EpochRef` exposes only `&T`; the
  private guard is never reached through a shared reference). Both facts are locked by static
  assertions.

## 3. `DeferredGuard` (starfish-core) in contrast

The testing guard frees **nothing** until the collection drops — which masks UAF/ABA entirely.
That is a feature (deterministic tests) and a hazard (false confidence), and is exactly why the
CLAUDE.md gate demands EpochGuard+ASan for any reclamation-adjacent change. Its debug builds
add duplicate-retirement detection (panic on double `defer_destroy` of one address) — the only
place that class of bug is caught cheaply.

## 4. Role in the test architecture

This crate hosts the epoch stress suites (`tests/*_epoch.rs`: presence/choke/churn matrices for
every collection backend under real reclamation) and the guarded-collection rstest matrix,
including the `make_ref` handoff-contract test (`iterator_items_own_epoch_pins`). Downstream,
these are the executable check of the core↔guard contract — see the assume-guarantee split in
[docs/VERIFICATION.md](../../docs/VERIFICATION.md).
