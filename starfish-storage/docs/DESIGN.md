# starfish-storage — Design

**Status:** IN PROGRESS
**Crate:** starfish-storage
**Key files:** `src/mvcc.rs`, `docs/mvcc-skiplist.md`, `docs/VERIFICATION.md`, `tests/mvcc_v2/main.rs`, `tests/version_index/main.rs`

> Crate-level design pointer. The detailed component designs are in [README.md](../README.md)
> (WAL, buffer pool, pages, indexes) and [mvcc-skiplist.md](mvcc-skiplist.md) (MVCC). This doc
> records the *decisions and their status*, not the designs themselves.
> Verification: [VERIFICATION.md](VERIFICATION.md) — **this crate is spec-first territory.**

## 1. Current contract and planned components

The [ordered index interface](../src/mvcc.rs) and its [contract suite](../tests/version_index/main.rs)
are implemented. The production engine, adapters and recovery protocols
are not implemented.

- **WAL** uses `prev_lsn` undo chains, checkpoints and checksummed segments
  behind `WalSink`. Segment layout and sync policy are independent decisions.
  Per-core segments are one layout option. Time-batched fsync is one
  `WalSyncPolicy` option. The layout and group commit protocol remain open.
- **MVCC** uses [one proposed engine](mvcc-skiplist.md#one-mvcc-engine)
  parameterized by an ordered version index and a transaction coordinator.
  Storage defines the `VersionIndex` trait. The planned cooperative and
  concurrent skip list adapters will both live in storage and order entries
  by `(key ASC, txn_id DESC)`.
  A shared commit log can coordinate several reactor-local indexes.
  The [reference lookup](mvcc-skiplist.md#point-reads-and-visibility)
  selects the latest visible commit for each key and gives the transaction's
  private writes precedence. The [bounded V2 tests](VERIFICATION.md#3-running-the-v2-model)
  exercise these rules independently of either adapter. V1 recovery and
  conformance checks against the eventual implementation remain planned.
- **Buffer pool**: LRU-K (K=2), pin/unpin RAII, 8 KB slotted pages, `PageId = (file_id << 32) | page_num`,
  behind `trait StorageBackend` (local vs remote page servers).
- **Indexes**: SkipList/Hash on starfish-core collections; LSM (memtable/SSTable/bloom/
  compaction) for bulk; streams use FIFO compaction.
- **Reclamation** belongs to the collection. Shared indexes on coordinator-managed
  reactors can use `starfish_epoch::DomainGuard`. A shard owned by one reactor
  could use the [proposed cooperative skip list](../../starfish-core/docs/cooperative-collections.md)
  with local read protection. In both cases MVCC decides when a version can
  leave the index and the collection decides when to free it. `DeferredGuard`
  is test-only.
- **Safe Rust.** The [crate root](../src/lib.rs) enforces
  `#![forbid(unsafe_code)]`. The [verification plan](VERIFICATION.md#2-verification-artifacts)
  considers Creusot for pure functions.

## 2. Known design drift (to resolve before implementation)

These questions remain open beyond the bounded model.

1. The `VersionIndex` interface describes required behavior. Both adapters
   still need to demonstrate ordered coverage under concurrent writes and
   compaction. A protected entry alone cannot preserve a snapshot.
2. The [MVCC design](mvcc-skiplist.md#versionindex) specifies composite
   bounds. Verify the concurrent adapter preserves them when building
   `Pair` ranges, including at resumption. Check visibility and compaction
   and avoid `len` drift from mixing map and set mutations.
3. The interface uses only `starfish-core` for `Pair`. The integration
   point for reactor I/O and coordinator-managed domains is still open.
4. The architecture diagram in starfish-db's README names `BPlusTreeIndex`
   where this crate proposes an LSM tree.
5. No group-commit decision (see §1).

## 3. Implementation ordering (per starfish-db phases)

Phase 0 defines the ordered `VersionIndex` contract and its test fixtures.
The [remaining phases](../../starfish-db/README.md#implementation-phases)
start with WAL recovery, then the buffer pool and pages, transaction
support and finally production index adapters. Each protocol needs a
checked model before implementation. Conformance tests replay the model's
histories against the implementation.
