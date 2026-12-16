# Starfish Verification Strategy

> How Starfish provides guarantees. Companion to [DESIGN.md](DESIGN.md) (what the system is) —
> this document is about **why you can trust it**. This is the overview only: properties,
> current coverage, gaps, and planned artifacts live in each crate's
> `<crate>/docs/VERIFICATION.md`; work items live in Engram.
>
> Last synced with code: 2026-08-20.

## 0. Why this document exists

Starfish is an experiment in LLM-driven systems programming: code is largely LLM-written,
human code review is minimal, and trust comes from testing. That model has a precise failure
boundary, already observed in this repo: **the bug classes that sampling cannot reach.** A
release-only SIGSEGV in the skip-list reclamation path (2026-06-10) shipped past debug builds
*and* ASan, because the window needed release-speed churn. Tests sample interleavings and
inputs; the worst bugs live in the ones not sampled.

The operating principle:

> **Humans review specs and invariants; machines review code.**
> Every layer gets a machine-checkable oracle strong enough that "passed the gate" ≈ "shippable".
> The invariant-dense `//!` protocol blocks in the code are the spec surface; the oracles below
> check code against them.

## 1. The assurance ladder

Ordered by strength (and cost). Higher rungs are reserved for smaller, more stable, more
catastrophic-if-wrong code.

| Rung | What it gives | Tools here |
|---|---|---|
| 1. Types & lints | UB confined to `unsafe`; API misuse impossible (`!Send` tokens, compile_fail doctests, const asserts) | rustc, clippy, static_assertions |
| 2. Tests | Sampled behavior on chosen inputs | cargo nextest, common_tests harness |
| 3. Sanitizer & stress gates | Sampled behavior under hostile timing/memory | ASan, `MALLOC_PERTURB_`, release+debug-assertions canaries |
| 4. Fuzzing | All *inputs* explored (coverage-guided), one interleaving | cargo-fuzz |
| 5. Interleaving model checking | All *interleavings* explored, bounded scenario, real code | loom (atomics), Miri (UB) |
| 6. Protocol model checking | All states of a design-level model explored | Stateright (Rust-native), Quint/Apalache |
| 7. Bounded proof on real code | All inputs within bounds, proven, incl. `unsafe` | Kani |
| 8. Deductive proof | Unbounded correctness of spec'd component | Veil (Lean 4), Creusot, Verus |
| 9. Deterministic simulation | Whole-system behavior under seeded hostile schedules, replayable | simulation reactor backend (planned) |

Rung 9 is orthogonal to 1–8: it is the *integration* oracle, and it must be designed into the
reactor (virtual clock, simulated I/O, seeded scheduling), not retrofitted.

## 2. The slicing principle

Do not pick one tool for the project. Slice by **dominant failure class per layer**, then match
the oracle to the failure class. Details per crate in each `<crate>/docs/VERIFICATION.md`:

| Layer | Dominant failure class | Primary oracles | Rungs |
|---|---|---|---|
| starfish-core (lock-free) | interleavings, UB, ABA/UAF | loom, Kani, Miri, linearizability tests, stress+ASan gate | 3,5,7 |
| starfish-epoch | protocol safety: freed-while-reachable | model-checked epoch state machine → Veil proof; loom on handshakes | 5,6,8 |
| starfish-crossbeam | guard contract fidelity | epoch stress suites (hosts the reclamation gate) | 2,3 |
| starfish-reactor | lost wakeups, liveness, platform divergence | loom on sleep/wake; Stateright scheduler model; determinism-by-construction | 5,6,9 |
| starfish-quic / http / tls | parser memory safety, RFC conformance | cargo-fuzz on every untrusted parser; Kani panic-freedom; differential testing | 4,7 |
| starfish-storage / db | durability, recovery, isolation | **spec-first** models (WAL recovery, MVCC); crash injection; Elle; simulation | 6,8,9 |

The gradient is deliberate: **proofs at the bottom** of the dependency graph (small, stable,
catastrophic blast radius), **model checking in the middle** (protocols), **fuzzing and
simulation at the top** (large, churning, integration-shaped).

The layer boundaries use **assume-guarantee decomposition**: each crate verifies its own
obligations against the contracts stated at its API boundaries (e.g. starfish-core proves
nodes are unreachable before `defer_destroy`; the reclamation layer proves nothing retired is
freed while a pinned reader remains). Every crate doc has a "Non-goals" section stating what
it assumes from its neighbors — the union covers the system with no gaps and no
double-verification.

## 3. How to add verification to a component

Decision procedure — answer four questions:

1. **What is the dominant failure class?** Wrong output on some input → fuzz/Kani. Wrong
   behavior under some interleaving → loom/model checking. Wrong *protocol* (bug exists even in
   pseudocode) → protocol model/proof. Emergent whole-system behavior → simulation.
2. **How big is the state space?** Small and finite (a handshake, an epoch ring) → model-check
   exhaustively or prove. Unbounded (a parser over arbitrary bytes) → fuzz + bounded proof.
3. **How often does the code change?** Churning code wants cheap, automatic oracles (fuzz,
   loom, gates). Stable code with hard invariants justifies proof investment.
4. **What is the blast radius?** Reclamation and WAL corruption poison everything above them —
   they justify the top rungs. A cookie parser does not.

Then follow the conventions:

- **State the properties first**, in the crate's `docs/VERIFICATION.md`, each with a stable ID
  (`EP-1`, `CO-3`, …). A property that cannot be stated precisely cannot be checked. Reference
  property IDs from code comments and test names.
- **Spec-first for unimplemented protocols** (including storage and database protocols). The
  model is written and checked *before* the implementation; the implementation then inherits
  the model as its conformance oracle. Never write the model after the code merely to describe it.
- **Artifact locations**: loom/Kani/Stateright harnesses are Rust — they live in the crate
  (`tests/` or a `verification/` module, `cfg`-gated as needed). Non-Rust specs (Quint, Veil)
  live in `<crate>/specs/`. Every artifact is linked from the crate's `docs/VERIFICATION.md`.
- **A verification artifact is not done until it is a gate**: a command that runs in CI (or in
  the documented pre-merge checklist) and fails the change. Document the exact command in the
  crate doc.
- **No silent bounds**: every bounded artifact (loom scenario size, Kani unwind limits, fuzz
  corpus) states its bounds and what is *not* covered.
- **Track the work in Engram** (issues under the crate epic). The crate docs carry properties
  and gates; Engram carries status. No status tables in docs.

## 4. Normative gates

- **Lock-free reclamation gate** — canonically defined in [CLAUDE.md](../CLAUDE.md)
  (§ "Lock-free reclamation validation gate"); scope and rationale summarized in
  `starfish-core/docs/VERIFICATION.md` and `starfish-crossbeam/docs/VERIFICATION.md`.
- **Parser fuzz rule** — every parser of untrusted bytes gets a fuzz target the day it is
  born; per-crate inventories live in `starfish-quic/docs/VERIFICATION.md` and
  `starfish-http/docs/VERIFICATION.md`.
- **Spec-first rule** — no storage/consensus protocol implementation before its checked model
  (`starfish-storage/docs/VERIFICATION.md`, `starfish-db/docs/VERIFICATION.md`).

## 5. Tool notes

- **loom** — exhaustive interleaving exploration of `std::sync::atomic` under the C11 model, in
  `cargo test`. Use `cfg(loom)` type aliases for the atomics under test. SkipList tower
  loads already use Acquire on every platform. SkipTrie still uses `load_consume`.
  Modeling that helper with Acquire would strengthen its ARM ordering.
  Crossbeam-epoch supports `--cfg crossbeam_loom`. Keep scenarios small.
- **Kani** — CBMC-based bounded model checker on real Rust incl. `unsafe`. No concurrency
  support: use it for the sequential substrate (pointer math, layouts, decision tables,
  parser panic-freedom), never for protocols.
- **Miri** — UB/Stacked-Borrows interpreter; cheap CI win for non-syscall crates.
- **Stateright** — Rust-native explicit-state model checker; the model is Rust code in the
  workspace, and actor models can also run against real I/O. Default choice for protocol
  models here (no new language; LLM-friendly).
- **Quint/Apalache** — TLA+ semantics with modern syntax and symbolic checking. Escalation path
  when a Stateright model's state space blows up.
- **Veil** (Lean 4) — Ivy-lineage protocol proofs: SMT automation for the decidable fragment
  with escape to full Lean. The designated *proof* tier for the epoch protocol and future
  consensus (Raft/Paxos). Research-grade; pin versions.
- **Creusot / Verus** — deductive verification of Rust. Creusot: safe Rust only → candidate for
  starfish-storage (kept `unsafe`-free partly for this reason). Verus: concurrent proofs via
  tokenized state machines — the deep-end research track.
- **cargo-fuzz** — coverage-guided input exploration; the parser workhorse.
- **Deterministic simulation** — FoundationDB/TigerBeetle-style: virtual time, simulated
  disk/network, seeded schedules, crash/fault injection; failures replay from a seed. Must be a
  reactor design requirement, not a later add-on.
