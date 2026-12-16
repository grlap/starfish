# starfish-db — Design

**Status:** NOT IMPLEMENTED (assembly shell; design lives in README)
**Crate:** starfish-db
**Key files:** `src/lib.rs` (shell), `README.md`

> Crate-level design pointer. The full design — deployment modes, stream processing, the
> Phase 0–7 plan — is in [README.md](../README.md). This doc records decisions and open
> questions. Verification: [VERIFICATION.md](VERIFICATION.md).

## 1. Planned shape

The assembly crate composing the stack into a transactional database with stream processing:

- **Planned crate graph**: `starfish-db` → { `starfish-stream` (Kafka wire subset:
  Produce/Fetch/Offsets), `starfish-query` (SQL, future), `starfish-wal-server` (Paxos) } →
  `starfish-storage`. Only starfish-storage exists today; the other three are unstarted.
- **Two deployment modes**: local/embedded (compute + WAL + pages in one process) and
  disaggregated, Aurora/Neon-shaped (compute nodes → Paxos WAL servers → page servers
  replaying WAL from checkpoints; compute-side buffer-pool caching, pull model).
- **Streams are transactional append-only tables**; consumer offsets are ordinary rows;
  **exactly-once** = one atomic commit covering input-offset update + table writes + output
  append in a single WAL entry. Full Kafka API compatibility is explicitly not a goal.
- Stated performance targets: point read <10 µs, point write <50 µs, committed write <5 ms
  (3-node Paxos), 100 K msg/s/partition, exactly-once txn <10 ms.

## 2. Open design questions

1. **Index-layer mismatch**: this README says `BPlusTreeIndex`; starfish-storage says LSM —
   reconcile before Phase 4.
2. Group-commit strategy (shared open question with starfish-storage).
3. Consensus layer: `starfish-wal-server`'s Paxos variant is unspecified — and is the
   workspace's designated Veil/formal-methods target when it starts (root VERIFICATION.md).
4. How the disaggregated mode's page-server replay interacts with the reactor's planned
   deterministic simulation mode — designing them together makes whole-cluster simulation
   possible (FoundationDB-style).
