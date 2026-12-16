# starfish-crossbeam — Verification

**Status:** IN PROGRESS (stress suites are part of the reclamation gate; formal artifacts N/A)
**Crate:** starfish-crossbeam
**Key files:** `src/epoch_guard.rs`, `tests/*_epoch.rs`, `tests/epoch_guarded_collection_tests.rs`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). This crate is thin
> glue plus the workspace's reclamation test host; most of its "verification" is verification
> *of other crates* executed here.

## 1. Properties

- **CB-1 — Guard contract fidelity.** `EpochGuard` meets `starfish_core::guard::Guard`'s
  safety contract: nodes passed to `defer_destroy` are not freed until no pin from their epoch
  remains; `GuardedRef` keeps data valid for its lifetime.
- **CB-2 — Handoff overlap.** `make_ref` establishes its own pin while the caller's pin is
  still active, so a returned `EpochRef` remains protected after the source guard/iterator
  drops.
- **CB-3 — Thread affinity.** `EpochRef` is `!Send` (crossbeam guards must drop on the pinning
  thread) and `Sync` iff `T: Sync`.
- **CB-4 — ZST soundness.** The stored `EpochGuard` being stateless never routes retirement to
  the wrong collector state (all state is crossbeam-global/thread-local by design).

## 2. Current validation

- CB-2: `iterator_items_own_epoch_pins` — asserts pin state before/during/after iterator drop
  while an item is held, then dereferences the detached item after deleting its key.
- CB-3: `static_assertions` (`assert_not_impl_any!(EpochRef: Send)`, `assert_impl_all!(: Sync)`).
- CB-1: indirectly, and heavily — the epoch stress suites under ASan (automated for multi-core
  Linux/macOS hardware via `.github/scripts/check-reclamation-gate.sh`, covering nightly ASan,
  10× poisoned release loops, and release + `debug-assertions=yes`):
  `skip_list_map_epoch`, `skip_list_map_reclamation`, `skip_list_pair_epoch`, `sorted_list_map_epoch`,
  `skip_trie_map_epoch`, plus `starfish-core::map_collection_tests`
  (and `epoch_guarded_collection_tests` / `y_fast_trie_tests` in the release lanes; the script
  also runs `starfish-epoch` release/debug-assertion suites, though `starfish-epoch`'s `EpochAlloc`
  currently bypasses ASan/malloc poisoning — tracked in `w-9216a67b1f41`). A CB-1 violation in
  `starfish-crossbeam` manifests as ASan UAF in these runs.

## 3. Known gaps / non-goals

- **crossbeam-epoch itself is trusted**, not verified here (it has its own loom coverage
  upstream). If workspace-level loom lands for collections, note crossbeam supports
  `--cfg crossbeam_loom` so the whole stack can run under loom together.
- The stress suites *sample*; exhaustive interleaving coverage of collection+guard belongs to
  starfish-core's planned loom work, run with `EpochGuard` where practical.
- No property here covers starfish-epoch — the two reclamation systems are disjoint today.
