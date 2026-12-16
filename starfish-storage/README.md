# starfish-storage

Planned transactional storage engine for starfish-db.

The crate exports [`VersionIndex` and its entry types](src/mvcc.rs).
The [V2 visibility model](docs/VERIFICATION.md#3-running-the-v2-model)
runs as an integration test. The engine and production adapters are still proposals.

## Overview

The proposed storage engine has the following components.

- **WAL** - Write-ahead logging for durability and recovery
- **Transactions** - ACID transactions with MVCC
- **Buffer Pool** - In-memory page cache with LRU-K eviction
- **Page Management** - Fixed-size slotted pages for variable-length records
- **Index Structures** - SkipList, Hash, and LSM Tree indexes
- **Storage Backends** - Local disk or remote page server (disaggregated mode)

We plan to support standalone use as an embedded storage engine.

The proposed distributed deployment would use `starfish-wal-server` for
Paxos-based WAL consensus.

## Architecture

```
┌────────────────────────────────────────────────────────────────────┐
│                       starfish-storage                             │
│                                                                    │
│  ┌─────────────────────────────────────────────────────────────┐   │
│  │                   Transaction Layer                         │   │
│  │         MVCC │ Snapshots        │ Commit/Abort              │   │
│  └─────────────────────────────────────────────────────────────┘   │
│                              │                                     │
│  ┌─────────────────────────────────────────────────────────────┐   │
│  │                      Index Layer                            │   │
│  │  ┌───────────┐  ┌───────────┐  ┌─────────────────────────┐  │   │
│  │  │ SkipList  │  │   Hash    │  │       LSM Tree          │  │   │
│  │  │  Index    │  │   Index   │  │  ┌───────┐ ┌─────────┐  │  │   │
│  │  │           │  │           │  │  │MemTbl │ │ SSTable │  │  │   │
│  │  └───────────┘  └───────────┘  │  └───────┘ └─────────┘  │  │   │
│  │                                └─────────────────────────┘  │   │
│  └─────────────────────────────────────────────────────────────┘   │
│                              │                                     │
│  ┌─────────────────────────────────────────────────────────────┐   │
│  │                     Buffer Pool                             │   │
│  │            LRU-K eviction │ Page pinning │ Dirty tracking   │   │
│  └─────────────────────────────────────────────────────────────┘   │
│                              │                                     │
│  ┌─────────────────────────────────────────────────────────────┐   │
│  │                         WAL                                 │   │
│  │         Append-only │ Recovery │ Checkpoints                │   │
│  └─────────────────────────────────────────────────────────────┘   │
│                              │                                     │
│  ┌─────────────────────────────────────────────────────────────┐   │
│  │                   Storage Backend                           │   │
│  │         LocalBackend (disk) │ RemoteBackend (page server)   │   │
│  └─────────────────────────────────────────────────────────────┘   │
└────────────────────────────────────────────────────────────────────┘
```

## Module Structure

The current library has one public module, [`mvcc`](src/mvcc.rs). Its
types are also available at the crate root. The rest of this layout is planned.

```
starfish-storage/src/
├── lib.rs
├── mvcc.rs                  # Ordered version index contract and entry types
│
├── wal/                      # Write-Ahead Log
│   ├── mod.rs
│   ├── entry.rs              # Log entry types
│   ├── writer.rs             # Append-only writes + fsync
│   ├── reader.rs             # Sequential reads for recovery
│   ├── segment.rs            # Log file segments
│   └── sink.rs               # WalSink trait (local vs distributed)
│
├── transaction/              # Transaction Management
│   ├── mod.rs
│   ├── manager.rs            # Transaction lifecycle
│   ├── engine.rs             # Version selection, writes and compaction
│   ├── isolation.rs          # Snapshot scope and write conflict rules
│   └── lock.rs               # Tentative, serializable protocol undecided
│
├── page/                     # Page Management
│   ├── mod.rs
│   ├── page_id.rs            # Page addressing (file_id + offset)
│   ├── page.rs               # Fixed-size page (8KB default)
│   └── slotted.rs            # Variable-length record layout
│
├── buffer_pool/              # In-Memory Page Cache
│   ├── mod.rs
│   ├── pool.rs               # LRU-K cache implementation
│   ├── guard.rs              # RAII page pin guard
│   ├── eviction.rs           # Eviction policies
│   └── dirty_tracker.rs      # Modified page tracking
│
├── index/                    # Index Implementations
│   ├── mod.rs
│   ├── traits.rs             # Index trait definitions
│   ├── skiplist.rs           # SkipList index (wraps starfish-core)
│   ├── hash.rs               # Hash index (wraps SplitOrderedHashMap)
│   └── lsm/                  # LSM Tree
│       ├── mod.rs
│       ├── memtable.rs       # In-memory component (SkipList)
│       ├── sstable.rs        # Sorted String Table (immutable)
│       ├── bloom.rs          # Bloom filter for negative lookups
│       ├── compaction.rs     # Background merge strategies
│       ├── manifest.rs       # Level metadata tracking
│       └── iterator.rs       # Merge iterator across levels
│
├── backend/                  # Storage Backend Implementations
│   ├── mod.rs
│   ├── traits.rs             # StorageBackend trait
│   ├── local.rs              # LocalBackend (embedded mode)
│   └── remote.rs             # RemoteBackend (page server client)
│
├── serialization/            # Data Encoding
│   ├── mod.rs
│   └── codec.rs              # rkyv-based serialization
│
└── recovery/                 # Crash Recovery
    ├── mod.rs
    ├── checkpoint.rs         # Checkpoint management
    └── replay.rs             # WAL replay for recovery
```

## WAL (Write-Ahead Log)

Durability and recovery foundation:

```rust
pub struct WalEntry {
    pub lsn: Lsn,               // Log sequence number
    pub prev_lsn: Lsn,          // For undo chaining
    pub txn_id: TxnId,
    pub entry_type: EntryType,
    pub table_id: TableId,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub old_value: Option<Vec<u8>>,  // For undo/CDC
    pub checksum: u32,
}

pub enum EntryType {
    Begin,
    Commit,
    Abort,
    Insert,
    Update,
    Delete,
    CheckpointBegin,
    CheckpointEnd,
}
```

### WAL Sink Abstraction

Supports both local and distributed WAL:

```rust
#[async_trait]
pub trait WalSink: Send + Sync {
    /// Append entry, returns LSN when durable
    async fn append(&self, entry: WalEntry) -> Result<Lsn>;

    /// Flush up to LSN (durability guarantee)
    async fn flush(&self, lsn: Lsn) -> Result<()>;

    /// Read entries for recovery
    fn read_from(&self, lsn: Lsn) -> impl Iterator<Item = WalEntry>;
}

/// Local file-based WAL
pub struct LocalWalSink { /* ... */ }

/// Distributed WAL via starfish-wal-server
pub struct DistributedWalSink { /* ... */ }
```

### Sync Policies

```rust
pub enum WalSyncPolicy {
    /// Fsync after every write (safest, slowest)
    Immediate,
    /// Fsync at intervals (balanced)
    Batched { interval_ms: u64 },
    /// Let OS decide (fastest, least durable)
    OS,
}
```

## Transaction Layer

The [proposed MVCC engine](docs/mvcc-skiplist.md#one-mvcc-engine) shares
one visibility algorithm across three configurations. An independent shard
can keep its index and transaction state on one reactor. Shards can also
coordinate commits across reactors while keeping their own local indexes.
Threads accessing one index directly use a concurrent index and shared
coordination.

### Transaction Lifecycle

1. Register a snapshot. The model uses a statement snapshot for read
   committed and a transaction snapshot for snapshot isolation.
2. Buffer one final write per key. The transaction reads its private
   writes ahead of committed versions. A transaction with no writes can
   finish here and release its snapshot without a commit position.
3. During preparation, install pending versions.
   On abort, discard private writes and keep installed entries invisible
   until cleanup removes them from the index.
4. Under snapshot isolation, serialize conflict validation with the commit
   decision and preserve its effect through publication. Publish complete
   transactions in commit order. The [transaction protocol](docs/mvcc-skiplist.md#transaction-lifecycle)
   and any stronger isolation level still need verification.

### Ordered versions

[`VersionIndex<K, V>`](docs/mvcc-skiplist.md#versionindex) stores
`MvccEntry<K, V>` pairs. Each `MvccKey<K>` identifies one writer for
one user key. Its `MvccValue<V>` holds a value or a tombstone (`None`).
Insertion refuses a key and writer ID already present in the index.
Cleanup calls `delete` to remove one exact version from fresh lookups.
The index then accepts that composite key again. Existing handles still
refer to the original entry.

Use inclusive endpoints to cover every writer for a user key. Within
the group, larger writer IDs sort first.

```rust
use starfish_storage::MvccKey;

let group = MvccKey::first("a")..=MvccKey::last("a");
assert!(group.contains(&MvccKey::new("a", 42)));
assert!(MvccKey::new("a", 42) < MvccKey::new("a", 7));
```

The [module Rustdoc](src/mvcc.rs) contains the canonical examples.
The `MvccKey` doctest runs its own copy of the assertions above.
Run `cargo test -p starfish-storage --doc` to check that the
[`VersionIndex` examples](src/mvcc.rs) compile. They define
`record_delete`, `versions` and `exact` without calling them.
Run the [contract tests](tests/version_index/contract.rs) with both
test binaries.

```sh
cargo test -p starfish-storage --test version_index --test version_index_domain
```

`version_index` checks a local vector and a skip list with `DeferredGuard`.
The [reactor tests](tests/version_index/domain.rs) run the same skip list
checks with `DomainGuard` in a separate binary so that only the domain
tests use MiMalloc. Both binaries exercise tombstone insertion, range
bounds and retained handles after deletion. The reactor tests also check
concurrent reinsertion during a scan and reclamation after the last handle drops.
The [test supervisor](tests/version_index/supervisor.rs) runs the cross-reactor
scan in a child process with a 30-second deadline. Tests check that the
supervisor stops and reaps a child with or without a writer signal and
detects a child that exits on its own.

The range includes tombstones and pending versions. Commit order can
differ from writer ID order. The future engine will select visible
entries using the registered snapshot and commit log.

## Index Layer

### Index Selection Guide

| Index Type | Best For | Complexity | Storage |
|------------|----------|------------|---------|
| **SkipList** | Small tables, in-memory, range scans | O(log n) | Memory only |
| **Hash** | Point lookups, consumer offsets | O(1) avg | Memory only |
| **LSM Tree** | Large tables, write-heavy, streams | O(log n) | Memory + Disk |

### SkipList Index

The [cooperative skip list proposal](../starfish-core/docs/cooperative-collections.md)
describes an index shared by tasks on one reactor. A task could retain a
protected row across I/O while another task updates the same key.

For an index shared across threads, the planned storage facade can use
the existing concurrent map with `starfish_epoch::DomainGuard` on
coordinator-managed reactors. This supports ordered scans as well as
point access for the buffer pool page index or lock manager.

The following alias is for tests. `DeferredGuard` takes a mutex during
retirement and retains retired allocations until the guard is dropped.

```rust
use starfish_core::data_structures::{MapEntry, SkipList};
use starfish_core::guard::DeferredGuard;

type SkipListIndex<K, V> = SkipList<MapEntry<K, V>, DeferredGuard>;
```

`SkipListIndex` illustrates a general-purpose map with replaceable values.
It uses `MapCollection` for point access and `SortedCollection` for ordered
iteration and range scans. Each yielded item retains its own protection.
The [shared MVCC index](docs/mvcc-skiplist.md#mode-a-shared-everything-lock-free)
instead stores immutable versions inline in `Pair` entries.

### Hash Index

For point queries such as consumer group offsets, `SplitOrderedHashMap`
offers O(1) average lookups. This test alias also uses `DeferredGuard`.

```rust
use starfish_core::data_structures::SplitOrderedHashMap;
use starfish_core::guard::DeferredGuard;

type HashIndex<K, V> = SplitOrderedHashMap<K, V, DeferredGuard>;
```

Both backends own unlinking and deferred destruction. Storage callers use the
safe collection APIs and never retire removed nodes themselves.

For production, the proposed storage dependency is `starfish-epoch`.
An index such as `SkipList<MapEntry<K, V>, DomainGuard>` can use
`SkipList::with_guard(DomainGuard::new(&domain))` to isolate its
reclamation from long scans in other domains. Keep the owning `DomainHandle`
alive throughout index use. Dropping it closes the domain even if the
index still holds a guard. All users must run on reactors of the same
active runtime coordinator lifecycle. At shutdown, stop admitting users
and wait for outstanding operations, cursors and all retained `DomainRef`
results to release their pins. A result may outlive the last index call.
Synchronize with those drops, for example by joining the tasks or threads.
Only then drop the domain handle, before tearing down the runtime coordinator.
Closing with a live pin normally panics and leaves the domain for lifecycle
cleanup. During unwinding the handle avoids a second panic.
The transaction coordinator in the MVCC design has a separate role.

### LSM Tree

Log-Structured Merge Tree for large, write-heavy workloads:

```
┌─────────────────────────────────────────────────────────────────────┐
│                          LSM Tree                                   │
│                                                                     │
│   Writes ──►  ┌───────────────┐                                     │
│               │   MemTable    │  (SkipList, in-memory)              │
│               │    Active     │                                     │
│               └───────┬───────┘                                     │
│                       │ flush when full                             │
│               ┌───────▼───────┐                                     │
│               │   MemTable    │  (immutable, being flushed)         │
│               │   Immutable   │                                     │
│               └───────┬───────┘                                     │
│                       │                                             │
│   ─────────────────── │ ───────────────── disk boundary ─────────── │
│                       ▼                                             │
│   Level 0   ┌───────┐ ┌───────┐ ┌───────┐                          │
│   (unsorted)│SST-001│ │SST-002│ │SST-003│  (recently flushed)      │
│             └───────┘ └───────┘ └───────┘                          │
│                       │ compaction                                  │
│   Level 1   ┌─────────────────────────────┐                        │
│   (sorted)  │         SST-100             │  (merged, sorted)      │
│             └─────────────────────────────┘                        │
│                       │ compaction                                  │
│   Level 2   ┌─────────────────────────────────────────────┐        │
│   (sorted)  │                 SST-200                     │        │
│             └─────────────────────────────────────────────┘        │
└─────────────────────────────────────────────────────────────────────┘
```

#### LSM Components

**MemTable** is an in-memory write buffer. The
[MVCC design](docs/mvcc-skiplist.md#lsm-tree-integration) orders its
entries by composite key. When the buffer reaches its size limit, it
becomes immutable for flushing and a new buffer accepts writes.

**SSTable** - Immutable sorted file on disk
```rust
pub struct SSTable {
    path: PathBuf,
    index: Vec<BlockHandle>,      // Sparse index for binary search
    bloom: BloomFilter,           // Fast negative lookups
    min_key: Vec<u8>,
    max_key: Vec<u8>,
    entry_count: u64,
}
```

**Bloom Filter** - Probabilistic membership test
```rust
pub struct BloomFilter {
    bits: BitVec,
    hash_count: u32,
    // ~1% false positive rate with 10 bits per key
}
```

#### Compaction Strategies

| Strategy | Description | Best For |
|----------|-------------|----------|
| **Leveled** | Merge into sorted levels, size ratio ~10x | General workloads |
| **Tiered** | Group by size, merge similar-sized files | Write-heavy |
| **FIFO** | Delete oldest files, no merging | Streams with TTL |

```rust
pub enum CompactionStrategy {
    /// RocksDB-style leveled compaction
    Leveled { level_size_ratio: usize },

    /// Cassandra-style tiered compaction
    Tiered { min_threshold: usize, max_threshold: usize },

    /// Time-based deletion, no merging (for streams)
    Fifo { ttl: Duration },
}
```

#### LSM for Streams

Streams use FIFO compaction - perfect fit:
- Append-only writes (no updates)
- Time-ordered data
- Retention-based deletion (no merge needed)

```rust
// Stream storage configuration
let stream_lsm = LsmTree::builder()
    .memtable_size(64 * 1024 * 1024)  // 64MB
    .compaction(CompactionStrategy::Fifo {
        ttl: Duration::from_days(7)
    })
    .build()?;
```

## Page Management

### Page Format

Fixed-size pages (default 8KB) with slotted layout:

```
┌──────────────────────────────────────────────────────────┐
│ Page Header (64 bytes)                                   │
│ ┌─────────┬─────────┬───────────┬──────────┬──────────┐ │
│ │   LSN   │Checksum │ Slot Count│Free Start│Free End  │ │
│ └─────────┴─────────┴───────────┴──────────┴──────────┘ │
├──────────────────────────────────────────────────────────┤
│ Slot Directory (grows down)                              │
│ ┌─────────┬─────────┬─────────┬─────────┐               │
│ │ Slot 0  │ Slot 1  │ Slot 2  │   ...   │               │
│ │ off|len │ off|len │ off|len │         │               │
│ └─────────┴─────────┴─────────┴─────────┘               │
├──────────────────────────────────────────────────────────┤
│                    Free Space                            │
├──────────────────────────────────────────────────────────┤
│ Records (grow up)                                        │
│ ┌─────────────┬─────────────┬─────────────┐             │
│ │  Record 2   │  Record 1   │  Record 0   │             │
│ └─────────────┴─────────────┴─────────────┘             │
└──────────────────────────────────────────────────────────┘
```

### Page ID

64-bit identifier combining file and page number:

```rust
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct PageId(u64);

impl PageId {
    pub fn new(file_id: u32, page_num: u32) -> Self {
        PageId(((file_id as u64) << 32) | (page_num as u64))
    }

    pub fn file_id(&self) -> u32 { (self.0 >> 32) as u32 }
    pub fn page_num(&self) -> u32 { self.0 as u32 }
}
```

## Buffer Pool

In-memory page cache with LRU-K eviction:

```rust
pub struct BufferPool {
    frames: Vec<Frame>,
    page_table: SkipListIndex<PageId, FrameId>,
    eviction: LruK<FrameId>,
    dirty_tracker: DirtyTracker,
}

impl BufferPool {
    /// Get a page for reading
    pub async fn get_page(&self, page_id: PageId) -> Result<PageGuard>;

    /// Get a page for writing (marks dirty)
    pub async fn get_page_mut(&self, page_id: PageId) -> Result<PageGuardMut>;

    /// Flush dirty pages to storage
    pub async fn flush(&self) -> Result<()>;
}
```

### LRU-K Eviction

Tracks last K accesses to resist scan pollution:

```rust
pub struct LruK<T> {
    k: usize,  // typically 2
    history: HashMap<T, VecDeque<Instant>>,
    // Evict page with oldest K-th access time
}
```

## Storage Backend

Abstracts local vs remote storage:

```rust
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// Read a page
    async fn read_page(&self, page_id: PageId) -> Result<Page>;

    /// Write a page
    async fn write_page(&self, page_id: PageId, page: &Page) -> Result<()>;

    /// Allocate new page
    async fn allocate_page(&self) -> Result<PageId>;

    /// Sync to durable storage
    async fn sync(&self) -> Result<()>;
}
```

### Local Backend

Direct disk I/O for embedded mode:

```rust
pub struct LocalBackend {
    files: HashMap<u32, File>,
    page_size: usize,
}
```

### Remote Backend

Page server client for disaggregated mode:

```rust
pub struct RemoteBackend {
    endpoints: Vec<PageServerEndpoint>,
    // Routes requests based on page range sharding
}
```

## Design Decisions

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Page size | 8KB | Balance of I/O efficiency and fragmentation |
| Eviction | LRU-K (K=2) | Scan-resistant, proven in databases |
| LSM MemTable | SkipList | Reuse existing lock-free implementation |
| Bloom filter | 10 bits/key | ~1% false positive rate |
| Serialization | rkyv | Zero-copy deserialization |

## Dependencies

The only direct production dependency is `starfish-core`. Its `Pair`
compares entries by key alone. The index tests use `starfish-epoch` and
`starfish-reactor` as dev-dependencies.

### Planned production dependencies

- `starfish-epoch` - DomainGuard for production index reclamation
- `starfish-reactor` - Async I/O
- `starfish-wal` - WAL integration (separate crate)
- `rkyv` - Zero-copy serialization
- `crc32fast` - Checksums

## References

- [LSM Tree Paper](https://www.cs.umb.edu/~poneil/lsmtree.pdf)
- [RocksDB Compaction](https://github.com/facebook/rocksdb/wiki/Compaction)
- [LevelDB Implementation](https://github.com/google/leveldb/blob/main/doc/impl.md)
- [Bloom Filters by Example](https://llimllib.github.io/bloomfilter-tutorial/)
- [Buffer Pool Management (CMU)](https://15445.courses.cs.cmu.edu/fall2022/slides/06-bufferpool.pdf)
