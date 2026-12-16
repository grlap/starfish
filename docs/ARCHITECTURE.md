# Starfish Architecture

## Crate Dependency Graph

Dev-dependency edges are excluded. Each row names the crate first and its
direct production dependencies second, avoiding ambiguous arrow direction.

| Crate | Direct production dependencies |
|---|---|
| `starfish-core` | — |
| `starfish-reactor` | `starfish-core` |
| `starfish-tls` | `starfish-core`, `starfish-reactor` |
| `starfish-epoch` | `starfish-core`, `starfish-reactor` |
| `starfish-storage` | `starfish-core` |
| `starfish-streaming` | — (design scaffold; no runtime dependencies yet) |
| `starfish-crossbeam` | `starfish-core` |
| `starfish-quic` | `starfish-reactor` |
| `starfish-http` | `starfish-reactor`, `starfish-tls`, `starfish-quic` |
| `starfish-db` | Future composition: storage, stream, WAL server, query |

## Crate Purposes

### starfish-core
`data_structures::sequential::Treap` owns its nodes and requires `&mut self`
for writes. It orders entries by key and keeps a minimum-priority entry at
the root. The compatibility path `data_structures::sorted::Treap` names the
same type.

The proposed [`data_structures::cooperative` namespace](../starfish-core/docs/cooperative-collections.md)
targets one index shared by tasks on a single reactor. A task could retain a
read across I/O while another updates the same key. The local skip list
would use synchronous link changes and protect retained entries separately.

The lists, maps and tries in `data_structures::concurrent` share a `Guard`
abstraction for memory reclamation. The segmented MPSC queue has separate
producer and consumer handles and reclaims its own blocks after producer
quiescence.

**Key types** include `SortedCollection<T>`, `MapCollection<K, V>`, `Guard`, `SkipList`, `SortedList`, `SplitOrderedHashMap`, `SkipTrie`, `Treap`, `YFastTrie` and `queue::mpsc::{Producer, Consumer}`.

### starfish-reactor
Cross-platform async I/O reactor with cooperative task scheduling. Each OS thread runs one `Reactor` that polls futures in a single-threaded loop. The `Coordinator` orchestrates multiple reactors across threads. Platform-specific I/O backends (io_uring, kqueue, IOCP) hide behind the `IOManager` trait.

Linux and Windows reactors keep separate treaps for relative I/O waits
(`Instant`) and explicit wall deadlines (`SystemTime`). Each treap uses the
operation pointer as its key and the deadline as its priority. On macOS,
UDP sends with a wall deadline use the reactor timer and recheck wall
time on dispatch. Other readiness waits use a one-shot kqueue timer and
retain the same interval for callbacks. Regular-file I/O checks expiry before issue.
All backends can put a tracked UDP send in both treaps when an explicit
wall deadline competes with a monotonic cutoff. Delayed futures and
wait-one deadlines each use a separate monotonic `BinaryHeap`.

**Key types**: `Reactor`, `Coordinator`, `IOManager`, `ExternalReactor`, `FutureRuntime`.
`ExternalReactor` is an owned, lifetime-free handle around internal
`Arc`-managed remote scheduling state; it never borrows the thread-confined
`Reactor` and rejects scheduling after coordinator shutdown.

### starfish-epoch
Custom epoch-based memory reclamation integrated with the Coordinator/Reactor runtime. `Epoch` owns the built-in default `EpochDomain`; applications can also create independent dynamic domains, each with its own epoch ring and lazily joined per-reactor `DomainCounter` state. `DomainHandle` controls a dynamic domain's close/drain lifecycle, while shared `Arc<EpochDomain>` values bind guards and collections to that domain. Intrusive deferred deletion and non-intrusive destroy callbacks reclaim only after every participating reactor has advanced far enough.

**Key types**: `Epoch`, `EpochDomain`, `DomainHandle`, `DomainId`, `Cadence`, `EpochToken`, `EpochAlloc`

### starfish-crossbeam
Crossbeam-epoch reclamation for the standard starfish-core collections. Users
parameterize `SkipList`, `SortedList`, `SkipTrie`, or `SplitOrderedHashMap` with
`EpochGuard`; the collections pin operations and own node-retirement scheduling.
Zero-copy reads return the thread-bound `EpochRef` guarded-reference type.

**Key types**: `EpochGuard`, `EpochRef`

### starfish-tls
Async TLS/SSL using rustls, integrated with the reactor's `AsyncRead`/`AsyncWrite` traits. Wraps TCP streams for transparent encryption.

**Key types**: `TlsClient`, `TlsServer`, `TlsError`

### starfish-quic
QUIC transport protocol implementation (RFC 9000) built on `starfish-reactor`'s `UdpSocket` and `rustls` for TLS 1.3 (RFC 9001). Full packet I/O pipeline: AEAD encryption, header protection, loss detection, congestion control (NewReno + Cubic), stream multiplexing, and flow control.

**Key types**: `QuicConnection`, `StreamReceiveSnapshot`, `StreamReceiveState`, `QuicStream`, `QuicClient`, `QuicListener`, `QuicEndpoint`, `QuicServerConfig`, `QuicError`, `CongestionController`, `DEFAULT_MAX_ENDPOINT_CONNECTIONS`, `DEFAULT_STREAM_SEND_TIMEOUT`.
Receive lifecycle inspection is snapshot-only; no mutable stream-manager surface
is part of the public API.

### starfish-http
HTTP/1.1 and HTTP/3 client and server support. HTTP/1.1 includes a connection-pooling client, incremental request/response parsers, and chunked transfer encoding. HTTP/3 provides a QUIC-based client and server using QPACK header compression.

**Key types**: `H1Client`, `H1Server`, `H3Client`, `H3Server`, `HttpClient`, `HttpServer`, `HttpError`, `ContentCoding`, `ContentDecodingError`, `DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE`, `MAX_H3_RESPONSE_FRAMING_SIZE`, `DEFAULT_MAX_DECODED_BODY_SIZE`

### starfish-storage
The [ordered version index](../starfish-storage/src/mvcc.rs) uses `Pair`
from `starfish-core`. A bounded visibility model runs in tests. The
[transactional storage engine](../starfish-storage/README.md) and its
production index adapters are planned.

**Key types** include `VersionIndex`, `MvccKey`, `MvccEntry` and `MvccValue`.

### starfish-streaming
Proposed transactional durable stream and SQL-table processing service where consumer table mutations, output appends, and input acknowledgements commit atomically within a partition. Currently a design-only crate scaffold — see `starfish-streaming/README.md` and `starfish-streaming/docs/DESIGN.md`.

### starfish-db
The [database proposal](../starfish-db/README.md) combines transactional
storage and stream processing. The assembly crate has no production
dependencies yet.

## Key Design Decisions

### 1. Guard Trait Abstraction

The concurrent lists, hash map and tries are generic over `G: Guard`.
The guard manages node lifetimes through the following operations.

- `pin(&self)` → active read guard protecting node traversal
- `repin(&mut guard)` → refresh the read guard according to the reclamation strategy
- `defer_destroy(&self, ...)` → schedule node for deferred deallocation
- `make_ref(&self, ...)` → create a guarded reference (zero-copy access)

Each Guard-backed collection stores its guard instance and routes pins, guarded references, and
deferrals through that exact instance; `with_guard` constructors bind domain-aware guards
explicitly. This decouples node-collection logic from GC strategy while preserving
reclamation-domain identity. The same `SkipList` works with `EpochGuard` (global crossbeam
reclamation), `DeferredGuard` (testing), or `DomainGuard` (per-instance epoch domains); hazard
guards remain a future option. The segmented MPSC queue sits outside this hierarchy and uses its
own producer-quiescent block reclamation.

### 2. Lock-Free Lists via CAS

`SortedList` and `SkipList` use compare-and-swap (CAS) to update links.
Both use Harris-style deletion. A mark on an outgoing link precedes physical
unlinking of the node. A pinned reader can still hold a reference after
unlinking, so the guard defers reclamation.

For ordered batches, `SortedList` resumes from the last inserted or existing
node. `SkipList` caches predecessors at multiple levels in `SkipNodePosition`.
Both lists recheck their hints because concurrent mutations can invalidate them.

### 3. Cooperative Scheduling (No Preemption)

Each reactor runs a single-threaded event loop. Futures yield cooperatively via `await`. There is no preemption, no work-stealing, no shared run queues. This eliminates synchronization overhead within a reactor thread.

The scheduling loop gives cross-reactor spawns first priority, with a bounded
streak valve that gives I/O one turn after eight consecutive external picks.
When neither source yields work, expired timers run before the local active
queue. Cross-thread messages arrive through `starfish-core`'s segmented MPSC
queue: `ReactorRemote` owns the cloneable producer while the owner-thread
`Reactor` owns the unique non-`Sync` consumer. This keeps cross-core handoff
latency low without starving in-flight I/O and encodes the single-consumer
invariant in the handle types.

### 4. Platform-Specific IO Behind IOManager Trait

```
IOManager (trait)
├── register_io_wait()    → submit async IO operation
├── completed_io()        → harvest completion
├── cancel_io_wait()      → cancel pending IO
└── has_active_io()       → check for pending work

Implementations:
├── UringIOManager     (Linux — io_uring SQE/CQE)
├── KqueueIOManager    (macOS — kqueue/kevent)
└── CompletionPortIOManager  (Windows — IOCP/OVERLAPPED)
```

### 5. Thread-Per-Core Model

Each worker thread runs one reactor. Its local tasks can share state through
`Rc`. Cross-thread coordination includes the following mechanisms.

- `ExternalReactor::spawn_external()` — producer-side lock-free cross-reactor enqueue through the
  segmented MPSC queue owned by `ReactorRemote`/`Reactor`; reservation-FIFO draining reports an
  unavailable head without calling it empty, uses a bounded kernel recheck when a reservation is
  visible but unpublished, and never consumes a later slot first
- `Epoch` global state — atomic epoch index with per-reactor counters

An application can route requests to the reactor that owns a shard or use
a concurrent collection for an index accessed directly from several threads.

### 6. Epoch-Based Memory Reclamation

Two implementations coexist:
- **starfish-crossbeam**: Uses crossbeam-epoch (production-ready, well-tested)
- **starfish-epoch**: Custom implementation integrated with the Coordinator lifecycle (has known bugs — see the crate epic via `engram work show w-30056e1fa408`)

## Module Conventions

### starfish-core Layout
```
src/
├── data_structures/
│   ├── sequential/      # Treap
│   ├── concurrent/      # Re-exports lists, maps, tries and queue
│   ├── sorted/          # SkipList, SortedList, Treap re-export
│   ├── hash/            # SplitOrderedHashMap
│   ├── trie/            # SkipTrie, YFastTrie
│   ├── queue/           # Split-handle segmented MPSC queue
│   └── internal/        # Shared internals (marked_ptr, traits)
├── guard/               # Guard trait + implementations
├── preemptive_synchronization/  # CountdownEvent, FutureExtension
└── common_tests/        # Reusable test harness for SortedCollection impls
```

### starfish-reactor Layout
```
src/
├── cooperative_io/
│   ├── io_linux/        # io_uring backend
│   ├── io_macos/        # kqueue backend
│   ├── io_windows/      # IOCP backend
│   ├── async_read.rs    # AsyncRead + AsyncReadExtension traits
│   ├── async_write.rs   # AsyncWrite + AsyncWriteExtension traits
│   └── tcp_stream.rs    # TcpStream, TcpListener, UdpSocket
├── cooperative_synchronization/
│   ├── event_future.rs  # CooperativeEventFuture
│   ├── wait_one_future.rs  # CooperativeWaitOneFuture
│   ├── fair_lock.rs     # CooperativeFairLock
│   └── sleep.rs         # Delay, Sleep
├── reactor.rs           # Reactor (single-threaded event loop)
└── coordinator.rs       # Coordinator (multi-reactor orchestration)
```
