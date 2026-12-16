# starfish-db

Proposed transactional database with stream processing on the Starfish async runtime.

`starfish-db` is an assembly scaffold. [`starfish-storage`](../starfish-storage/README.md)
exports the ordered `VersionIndex` interface and its entry types. Its
[V2 model](../starfish-storage/docs/VERIFICATION.md#3-running-the-v2-model)
exercises MVCC visibility and compaction in tests. The database API, storage
engine and deployment modes below are planned.

## Overview

The design targets applications that need the following capabilities.

- **ACID transactions** with read committed and snapshot isolation
- **Integrated stream processing** - read, process, and commit atomically (exactly-once semantics)
- **Kafka protocol subset** for Produce, Fetch and Offsets requests
- **Disaggregated architecture** - separate compute and storage for scalability
- **Ordered indexes** shared by tasks on one reactor or across threads
- **Cross-platform async I/O** via `starfish-reactor`

## Deployment Modes

### Mode 1: Local (Embedded)

Single-process deployment for development or embedded use cases.

```
┌─────────────────────────────────────────────────────────────────┐
│                        starfish-db                              │
│  ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────────────┐       │
│  │ Compute │ │   WAL   │ │  Pages  │ │  Buffer Pool    │       │
│  └─────────┘ └─────────┘ └─────────┘ └─────────────────┘       │
│                      ▼ Local Disk                               │
└─────────────────────────────────────────────────────────────────┘
```

### Mode 2: Disaggregated (Scalable)

Separate compute and storage for horizontal scaling.

```
┌──────────────────────────────────────────────────────────────────────────┐
│                                                                          │
│  ┌──────────────────────┐                                                │
│  │   Compute Node(s)    │        ┌─────────────────────────────┐       │
│  │  ┌─────────────────┐ │        │      WAL Servers (Paxos)    │       │
│  │  │  Query/Txn      │ │───────►│  ┌──────┐┌──────┐┌──────┐   │       │
│  │  │  Buffer Pool    │ │  WAL   │  │ WAL1 ││ WAL2 ││ WAL3 │   │       │
│  │  │  (cache only)   │ │        │  └──┬───┘└──┬───┘└──┬───┘   │       │
│  │  └─────────────────┘ │        │     └───────┼───────┘       │       │
│  └──────────────────────┘        │        Consensus            │       │
│         │ │ │                    └─────────────┬───────────────┘       │
│    Multiple compute                            │                        │
│    nodes supported                             │ WAL Stream             │
│                                                ▼                        │
│                           ┌──────────────────────────────────────┐     │
│                           │         Page Server(s)               │     │
│                           │  ┌────────────┐  ┌────────────┐      │     │
│                           │  │   Pages    │  │    WAL     │      │     │
│                           │  │  Storage   │  │   Replay   │      │     │
│                           │  └────────────┘  └────────────┘      │     │
│                           └──────────────────────────────────────┘     │
│                                                                          │
└──────────────────────────────────────────────────────────────────────────┘
```

**Why WAL Servers?**
- Optimized for low-latency consensus (Paxos)
- Lightweight - just append-only log
- Can deploy on NVMe-optimized machines
- Decoupled from heavy page reconstruction work

**Page Flow:**
1. Compute nodes request pages from Page Servers (pull model)
2. Page Servers reconstruct pages by replaying WAL from last checkpoint
3. Page Servers cache reconstructed pages for subsequent requests
4. Compute nodes cache pages locally in their buffer pools

## Architecture

This diagram shows the proposed layers. The [choice of on-disk index](docs/DESIGN.md#2-open-design-questions)
is still open.

```
┌─────────────────────────────────────────────────────────────────┐
│                        Client API                               │
│  (Database → Table → Transaction → Stream)                      │
├─────────────────────────────────────────────────────────────────┤
│                   Stream Protocol Layer                         │
│  (Kafka protocol subset)                                        │
├─────────────────────────────────────────────────────────────────┤
│                    Transaction Layer                            │
│  (TransactionManager → MVCC → Streams as Tables)                │
├─────────────────────────────────────────────────────────────────┤
│                      Index Layer                                │
│  (SkipListIndex │ HashIndex │ BPlusTreeIndex)                   │
├─────────────────────────────────────────────────────────────────┤
│                     Storage Layer                               │
│  (BufferPool → PageManager → StorageBackend)                    │
├─────────────────────────────────────────────────────────────────┤
│                      WAL Layer                                  │
│  (WAL Servers with Paxos │ Local WAL)                           │
├─────────────────────────────────────────────────────────────────┤
│                   I/O Foundation                                │
│  (starfish-reactor: kqueue / io_uring / IOCP)                   │
└─────────────────────────────────────────────────────────────────┘
```

## Modules

The only module, [`lib.rs`](src/lib.rs), outlines the planned assembly.
It has no component re-exports yet.

## Component Crates

```
                         ┌─────────────────────┐
                         │    starfish-db      │  ← Final assembly, high-level API
                         └─────────┬───────────┘
                                   │
               ┌───────────────────┼───────────────────┐
               │                   │                   │
               ▼                   ▼                   ▼
      ┌─────────────────┐ ┌───────────────┐ ┌─────────────────┐
      │ starfish-stream │ │starfish-query │ │starfish-wal-    │
      │ (Kafka subset)  │ │  (future)     │ │server (Paxos)   │
      └────────┬────────┘ └───────────────┘ └────────┬────────┘
               │                                     │
               └──────────────────┬──────────────────┘
                                  │
                                  ▼
                    ┌─────────────────────────┐
                    │    starfish-storage     │  ← Planned storage engine
                    │  ┌───────────────────┐  │
                    │  │ WAL, Transactions │  │
                    │  │ MVCC, Recovery    │  │
                    │  │ Buffer Pool       │  │
                    │  │ Pages, Indexes    │  │
                    │  │ LSM Tree          │  │
                    │  └───────────────────┘  │
                    └─────────────────────────┘
```

| Crate | Role in the proposed database |
|-------|---------|
| `starfish-db` | Final assembly - high-level Database/Table API |
| `starfish-storage` | Defines `VersionIndex` today. The planned engine adds transactions, WAL, recovery, pages, a buffer pool and indexes. |
| `starfish-stream` | Kafka protocol subset and stream operations on top of storage |
| `starfish-wal-server` | Distributed WAL servers with Paxos (for disaggregated mode only) |
| `starfish-query` | SQL parsing & execution (future) |

## Stream Processing

### Streams are Transactional Tables

The proposed engine would commit stream and table writes together.

- **Append-only tables** with partition keys
- **Consumer groups** track offsets (stored as regular table rows)
- **Exactly-once semantics** via single transaction commit

### Transactional Stream Processing Example

This pseudocode uses one snapshot for the whole transaction. The method
names illustrate the design and are subject to change.

```rust
let db = Database::open("my_data", Options::default()).await?;
let txn = db.begin_snapshot().await?;

// 1. Read from input stream (consumer group tracks offset)
let records = txn.stream("orders")
    .consumer_group("order-processor")
    .poll(100)
    .await?;

// 2. Process records
for record in records {
    let order: Order = record.value()?;
    let invoice = process_order(&order);

    // Write to regular table
    txn.table("invoices").insert(&invoice.id, &invoice).await?;

    // Write to output stream
    txn.stream("invoices-stream").send(&invoice.id, &invoice).await?;
}

// 3. Atomic commit: input offset + table writes + output stream
//    All or nothing - exactly-once semantics
txn.commit().await?;
```

### What Gets Committed Atomically

```
┌─────────────────────────────────────────────────────────────────────┐
│                     Single WAL Entry                                │
│                                                                     │
│  LSN: 5001                                                          │
│  TxnId: 42                                                          │
│  Operations:                                                        │
│    - UPDATE consumer_offsets                                        │
│        SET offset = 1043                                            │
│        WHERE group = 'order-processor' AND stream = 'orders'        │
│    - INSERT INTO invoices (id, data) VALUES (...)                   │
│    - INSERT INTO invoices_stream (partition, key, value) VALUES     │
│                                                                     │
│  ──────────────────────────────────────────────────────────────     │
│  All operations in ONE atomic commit                                │
└─────────────────────────────────────────────────────────────────────┘
```

## Core Components

### Storage Engine (`starfish-storage`)

The [MVCC proposal](../starfish-storage/docs/mvcc-skiplist.md#one-mvcc-engine)
uses one engine over either a cooperative or a concurrent index. Both
production adapters and the following storage services are planned.

**WAL (Write-Ahead Log)**
- Append-only durability log
- Log segments with checksums
- Recovery and crash safety
- Configurable sync policies

**Transactions & MVCC**

Each immutable version has a composite key ordered by user key ascending
and writer transaction ID descending. Writers can commit out of ID order.
For each key, the transaction reads its own last write first. Otherwise
it selects the greatest committed position below the snapshot's exclusive
cutoff. A winning tombstone hides the key.

| Proposed isolation level | [Snapshot and conflict rules](../starfish-storage/docs/mvcc-skiplist.md#transaction-lifecycle) |
|--------------------------|-----------------------------|
| Read committed | Take a new snapshot for each statement. Two unconditional writes to the same key can both commit. The later commit wins. |
| Snapshot isolation | Keep one snapshot from transaction start. Abort if another writer committed a value or tombstone for any key in the write set at or after the cutoff. |

The proposal leaves the default isolation level open. Serializable
isolation would need additional checks for read dependencies and
predicates. Serializable snapshot isolation (SSI) is one option to evaluate.

**Buffer Pool & Pages**
- LRU-K page cache with pinning
- Slotted pages for variable-length records
- Dirty page tracking and background flush

**Indexes**
- Cooperative and concurrent skip lists for ordered version scans
- Hash (O(1) point lookups)
- LSM Tree (write-heavy, large datasets)

### WAL Server (`starfish-wal-server`)

For disaggregated mode only:
- **Paxos consensus** across WAL server cluster
- **WAL streaming** to page servers
- Optimized for NVMe, low-latency writes

### Stream Layer (`starfish-stream`)

The proposed stream layer supports the following operations.
- **Kafka protocol subset** - Produce, Fetch, Offsets (v0-v3)
- **Partitioned topics** - scalable parallel processing
- **Consumer groups** - coordinated consumption
- **Exactly-once** - via transactional commits

Note: Initial implementation targets a minimal Kafka protocol subset sufficient for
basic produce/consume operations. Full Kafka API compatibility is not a goal.

## Design Decisions

| Aspect | Choice | Rationale |
|--------|--------|-----------|
| WAL consensus | Paxos | Proven, low-latency for write path |
| WAL servers | Dedicated | Separate from page servers for latency |
| Page versioning | Hybrid | Recent versions cached, old from WAL |
| Streams | As tables | Unified transactional model |
| Protocol | Kafka protocol subset | Support basic produce and consume operations |
| Serialization | rkyv | Zero-copy deserialization |

## Implementation Phases

### Phase 0: Crate Scaffolding
- [x] Define the ordered version interface in [`starfish_storage::mvcc`](../starfish-storage/src/mvcc.rs)
- [ ] Add the remaining storage modules as their protocols are verified
- [ ] Create `starfish-stream` crate skeleton
- [ ] Create `starfish-wal-server` crate skeleton
- [ ] Establish dependency graph between crates

### Phase 1: WAL Foundation (`starfish-storage`)
- [ ] WAL entry format and serialization (rkyv)
- [ ] Log segment management with checksums
- [ ] Local WAL writer with configurable sync
- [ ] WAL reader and recovery logic
- [ ] Checkpoint support for faster recovery

### Phase 2: Buffer Pool & Pages (`starfish-storage`)
- [ ] Slotted page format for variable-length records
- [ ] Page allocation and free list
- [ ] Buffer pool with LRU-K eviction
- [ ] Dirty page tracking and flush
- [ ] Pin/unpin semantics

### Phase 3: Transaction Support (`starfish-storage`)
- [ ] Transaction manager (begin/commit/abort)
- [ ] Implement MVCC visibility over immutable entries keyed by user key and writer ID
- [ ] Verify snapshot isolation and read committed against the V2 histories
- [ ] Evaluate stronger isolation levels and their verification requirements

### Phase 4: Indexes (`starfish-storage`)
- [ ] Implement cooperative and concurrent `VersionIndex` adapters and replay the same histories against both
- [ ] Hash index for point lookups
- [ ] LSM Tree for write-heavy workloads
- [ ] Compaction strategies

### Phase 5: Stream Integration (`starfish-stream`)
- [ ] Stream table format (append-only)
- [ ] Consumer group offset tracking
- [ ] Transactional stream operations
- [ ] Kafka protocol subset (Produce, Fetch, Offsets - v0-v3)

### Phase 6: Distributed Mode (`starfish-wal-server`)
- [ ] WAL server with Paxos consensus
- [ ] WAL streaming to page servers
- [ ] Remote storage backend
- [ ] Compute node implementation

### Phase 7: Query Engine (Future - `starfish-query`)
- [ ] SQL parser integration
- [ ] Query planner
- [ ] Execution operators

## Performance Targets

| Operation | Target | Notes |
|-----------|--------|-------|
| Point read | < 10μs | Hot data in buffer pool |
| Point write | < 50μs | Excludes consensus |
| Committed write | < 5ms | With Paxos (3 nodes) |
| Stream consume | 100K msg/sec | Per partition |
| Exactly-once txn | < 10ms | Read + process + commit |

## Dependencies

[`starfish-db`](Cargo.toml) has no production dependencies yet.
[`starfish-storage`](../starfish-storage/Cargo.toml) currently depends on
`starfish-core` for `Pair`. The [storage design](../starfish-storage/docs/DESIGN.md)
leaves integration with reactor I/O and epoch domains open.

## References

- [Amazon Aurora: Design Considerations](https://www.allthingsdistributed.com/files/p1041-verbitski.pdf)
- [Neon: Serverless Postgres Architecture](https://neon.tech/docs/introduction/architecture-overview)
- [Kafka Exactly-Once Semantics](https://www.confluent.io/blog/exactly-once-semantics-are-possible-heres-how-apache-kafka-does-it/)
- [ARIES Recovery Algorithm](https://cs.stanford.edu/people/chr101/cs345/aries.pdf)
- [Architecture of a Database System](https://dsf.berkeley.edu/papers/fntdb07-architecture.pdf)
