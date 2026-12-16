# starfish-db — Verification

**Status:** NOT STARTED — specification precedes implementation
**Crate:** starfish-db
**Key files:** none yet

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). As the top of the
> stack, this crate's verification story is dominated by **rung 9: deterministic simulation
> testing** — whole-system oracles that no per-crate artifact can provide.

## 1. Properties (initial; refined as design firms up)

- **DB-1 — Transactional atomicity end-to-end.** A crash at any point leaves each transaction
  all-or-nothing across tables *and* streams (the exactly-once single-WAL-entry commit).
- **DB-2 — Exactly-once stream processing.** Under crash/retry, each input message's effects
  (offset advance + table writes + output append) apply exactly once — no duplicates, no loss.
- **DB-3 — Disaggregated consistency.** A page server's replayed page at LSN L equals the
  embedded-mode page at L; compute-side caches never serve pages ahead of their WAL horizon.
- **DB-4 — Consensus safety** (when `starfish-wal-server` exists): committed log prefixes are
  never lost or reordered across failover. This is the workspace's designated Veil target —
  consensus is exactly what Ivy-lineage tooling was built for.

## 2. Planned artifacts

- **V1 — Deterministic simulation harness (DB-1..DB-3).** The FoundationDB/TigerBeetle
  pattern: seeded schedules, simulated disk/network faults (torn writes, partitions, crash at
  every step), invariant checks over whole-cluster runs; every failure replays from its seed.
  **Depends on the reactor rewrite adopting determinism-by-construction** (see
  starfish-reactor/docs/VERIFICATION.md V4) — this dependency is why that decision must be
  made now, before this crate exists.
- **V2 — Elle-style isolation/consistency checking (DB-1, DB-2)** over generated
  transaction+stream histories from simulation runs.
- **V3 — Veil spec of the WAL-server consensus protocol (DB-4)**, before its implementation —
  the spec-first rule applies to consensus above all.
- **V4 — Kafka-subset conformance corpus (DB-2)** against real client libraries for the
  supported API surface.

Gate: no phase of the README's Phase 0–7 plan is "done" without its corresponding oracle
running in CI (phases 1–4 inherit starfish-storage's model gates; phases 5–6 require V1/V2).

## 3. Non-goals

- Re-verifying lower layers (storage models, reactor loom suites, parser fuzzing) — this
  crate's oracles assume those and hunt *emergent* failures only.
