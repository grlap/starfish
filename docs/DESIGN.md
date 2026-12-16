# Starfish Design

**Status:** IMPLEMENTED

> Companion to [ARCHITECTURE.md](ARCHITECTURE.md) (the crate map). This document explains the
> **cross-crate runtime design**: the execution model, the I/O abstraction, the memory-reclamation
> stack, and how the upper layers compose. Per-topic design docs live in `<crate>/docs/` and are
> indexed in [DESIGN-INDEX.md](DESIGN-INDEX.md). Verification strategy lives in
> [VERIFICATION.md](VERIFICATION.md).
>
> Last synced with code: 2026-08-20.

## 1. Execution model and reactor ownership

`Coordinator::initialize(n)` spawns `n` worker threads. Each constructs and owns
its `Reactor` and schedules local tasks without work stealing or a shared run
queue (`starfish-reactor/src/coordinator.rs`, `reactor.rs`). Local tasks can
share application state through `Rc`. Applications can also use concurrent
collections across workers. The [collection access models](../starfish-core/docs/cooperative-collections.md)
describe both cases.

The load-bearing invariant:

> The `Reactor` is thread-confined. All of its scheduling state uses plain interior mutability
> (`RefCell`/`Cell`). The *only* cross-thread-visible surface is `ReactorRemote` — an
> independently refcounted bundle containing the producer half of a segmented
> `MPSC<RemoteMessage>` queue, a few atomics, and an `IOWaker` handle. The owner-thread `Reactor`
> holds the unique consumer. Producer-side queue coordination is lock-free; the reservation-FIFO
> consumer reports a temporarily unavailable head without calling it empty, uses a bounded kernel
> recheck when a reservation is visible but unpublished, and never consumes a later slot first. No pointer or reference to the
> thread-confined reactor ever crosses threads. (`reactor.rs` `ReactorRemote` docs;
> `coordinator.rs` `CoordinatorShared` docs)

Placement is **explicit sharding by reactor index** — `Coordinator::reactor(index)`,
`for_each_reactor(..)`. There is no automatic task-placement balancing;
`Reactor::external_queue_len()` is an O(1) advisory mixed-message metric, and cooperative-lock
release uses it to prefer the least-loaded reactor within its bounded anti-starvation scan window.
CPU affinity is planned but not implemented.

## 2. Task model and scheduling

- A task is a `FutureRuntime = Pin<Box<dyn FutureRuntimeTrait>>`; the future is stored **inline**
  in the same allocation (`FutureRuntimeImpl`).
- `Reactor::spawn` accepts non-`Send` futures (thread-confined). `ExternalReactor::spawn_external`
  requires `Send` and ships a *factory* through the remote queue; the runtime is materialized only
  on the owner thread.

**Scheduling is out-of-band, not waker-driven.** The `Context` waker handed to futures is a
no-op vtable; a Starfish future communicates *why* it is pending by setting the reactor's
`ScheduleReason` through TLS (`Reactor::with_local`) during its own `poll`. Dispatch on
`Poll::Pending` moves the runtime into exactly one home: the active queue (`Yield`), the
generational parked-slot table (`EventWait`/`WaitOne`), the `IOWaitFuture` itself (`IOWait` —
the task box is *owned by* its I/O operation while in flight), or the timer heap (`DelayedWait`).

Consequences worth knowing:

- A non-Starfish future that returns `Pending` relying on `Context::waker()` is **silently
  dropped** (reason `Pending` falls through). Tracked as issue `w-c5dd2fc146b1`; this is the
  main ecosystem-compat design question for the rewrite.
- Parked tasks live in a **generational slot table** (`ParkedFutureId { slot, generation }`), so
  a stale or duplicated activation can never wake a different runtime after slot reuse.

Each loop iteration runs **one** item, picked in priority order: remote/external work first
(another CPU may be blocked on the handoff), bounded by an 8-pick **streak valve** so sustained
external pressure cannot starve I/O completions; then completed I/O; then due timers; then the
active queue. Yielding has a 1-per-turn anti-thrash budget; there is no time slice and no
preemption.

## 3. Idle sleep and cross-thread wakeup

Three phases (`docs/../starfish-reactor/docs/reactor-idle-sleep.md`): a 256-iteration spin window
(absorbs transient lulls without syscalls), deadline computation (earliest timer or I/O timeout),
then a **sleeping-flag handshake** before blocking in the kernel wait:

```
sleeper:  sleeping.store(true) → SeqCst fence → re-check remote queue → block in kernel
sender:   queue.push(msg)      → SeqCst fence → wake_if_sleeping()
```

The paired SeqCst fences are the classic Dekker/store-buffering pattern — Release/Acquire is
**not** sufficient; without them a wakeup can be lost. I/O completions need no flag: all three
kernel waits (io_uring_enter / kevent / GQCSEx) atomically observe completions that arrived
before blocking. This handshake is a prime model-checking target (see VERIFICATION.md).

## 4. The I/O abstraction: `IOManager`

One backend instance per reactor, behind `pub(crate) trait IOManager` (submit / complete /
cancel / drain / wait, plus a `Send + Sync` `IOWaker` split out because wake handles are used
cross-thread while the manager itself is owner-thread-only). The correlation token everywhere is
the raw `*const IOWaitFuture`.

Contract points that all backends must honor:

1. **A registered operation is a commitment.** Once the kernel may reference the operation,
   `register_io_wait` must not report failure — the error path frees buffers the kernel still
   references (io_uring states this the most sharply: "a pushed SQE is a commitment").
2. **`active_io` counts *undelivered* operations**, so buffered completions keep the loop alive.
3. **Terminal drain releases kernel ownership before freeing.** An operation that cannot be
   proven released is **deliberately leaked, never freed** (leak-over-UAF policy).
4. `WaitResult` is advisory: the reactor rescans all queues after any wait outcome.

Where the platforms genuinely diverge:

| axis | io_uring (Linux) | kqueue (macOS) | IOCP (Windows) |
|---|---|---|---|
| model | completion | readiness + stored callback re-issues the syscall | completion |
| correlation | `user_data` | `kevent.udata` | `OVERLAPPED.hEvent` (must be 0 at submission) |
| per-op timeout | reactor timer treaps and async cancellation | pre-issue check for files, reactor timer for UDP wall limits, one-shot timer for other readiness waits | timer treaps and `CancelIoEx` |
| wake channel | eventfd + multishot poll | `EVFILT_USER` `NOTE_TRIGGER` | `PostQueuedCompletionStatus` |
| lost-wake guard before blocking | `wake_observed` re-check needed | none needed (event latches) | none needed (atomic dequeue) |
| degraded modes | bounded sleeps pre-5.13; leak in-flight ops pre-5.19 | 1 ms-capped sleeps if `EVFILT_USER` fails | polling fallback spins by design |

The kqueue backend has one extra hazard class of its own: a reaped kevent is a completion or a
wake, never discardable, and a batch reap can deliver a timed wait's two knotes together —
delivery must purge buffered siblings or a freed future gets a second delivery (UAF).

## 5. Lifecycle

`CooperativeInitializer` provides four hooks — global `init`/`uninit` and per-reactor
`init_reactor`/`uninit_reactor` (the per-reactor pair is `unsafe`: owner thread only,
exactly-once pairing). Init runs in registration order, teardown in reverse. Startup is gated by
a barrier: no worker enters `run()` until the main thread observed every worker's init outcome.
The only external implementer today is `starfish-epoch`.

Shutdown is **two-phase and synchronized**: every remote queue closes (publisher-count handshake
on one atomic word), barrier, then every owner drains — so cross-reactor completion signaling
can never race into a sibling that already finished its drain. Draining **detaches every
runtime from owner-local containers before running user destructors**, because destructors can
re-enter the reactor. `Coordinator` is `!Send` and must be owned outside the worker set so
`join_all`/`Drop` can join every worker before global teardown.

## 6. Memory reclamation

### 6.1 The `Guard` abstraction (starfish-core)

The shared node-based collection hierarchy is parameterized by `G: Guard`
(`starfish-core/src/guard/mod.rs`). The segmented MPSC queue is deliberately outside that
hierarchy and uses producer-quiescent block reclamation instead. For Guard-backed collections,
the design splits two roles:

- the **stored** guard instance (created by default constructors or supplied to `with_guard`, one
  per collection) schedules deferred destruction (`defer_destroy`);
- **per-operation read protection** is `collection.guard().pin()` — an instance method taken at
  the top of every safe collection method. A domain-aware guard therefore routes pins,
  retirement, and guarded references through the same stored domain.

Contract highlights:

- **The backend owns retirement.** After a successful logical removal the collection retires the
  node exactly once, at the point it can *prove* unreachability. Callers never retire nodes.
- `make_ref` is the **handoff primitive**: called under an active pin, it returns a
  `GuardedRef` that may outlive the pin (for `EpochGuard` it takes its own overlapping pin).
  Iterators call `make_ref` before they can be dropped — the overlap closes the handoff window.
- Unpublished (thread-private) nodes are freed immediately, never deferred.

Two implementations exist: `DeferredGuard` (starfish-core; frees nothing until the collection
drops — testing only, deliberately masks UAF) and `EpochGuard` (starfish-crossbeam; a ZST that
routes `defer_destroy` through `crossbeam_epoch`, which is what keeps collections `Send + Sync`).

The exemplar of collection-side retirement safety is the skip list's **`linked_height`
handshake**: two RMWs on one atomic word arbitrate, between a racing inserter and deleter,
exactly which thread runs the physical delete phase (mark + unlink every level + retire) — and
only under *tower quiescence*, because upper tower slots are plain stores by their single writer.
Exactly-once retirement, and no thread ever waits on another's progress. See the protocol block
at the top of `starfish-core/src/data_structures/sorted/skip_list.rs`.

### 6.2 Custom epoch reclamation (starfish-epoch)

A reactor-integrated epoch reclaimer built around **epoch domains** (design doc:
`starfish-epoch/docs/epoch-domains.md`). Core elements:

- Per-domain epoch counter (`AtomicU32` ring excluding `u32::MAX` so the length is divisible by
  3 — the `epoch % 3` bag rotation survives wraparound); per-reactor `DomainCounter` with a
  single-writer `pin_count`.
- **The safety rule: garbage retired at epoch E is freed when the domain reaches E+2**, because
  advancing E+1 → E+2 requires every live, joined reactor to have observed E+1 — hence no
  reactor can still hold epoch-E references.
- Advancement (`try_bump`) is permission-gated: scan all counters; null slots (never joined) and
  retired counters are skipped; everyone else must have observed the current epoch.
- Pin-vs-close and join-vs-bump races are closed by explicit SeqCst (Dekker) handshakes; a
  joiner can miss at most one advance — harmless, since reclamation requires two. Bump vs close
  uses a SeqCst active-participant count so terminal drain waits for overlapping scans/CAS
  operations.
- Two garbage paths: **intrusive** (`deferred.rs`, bookkeeping written into the freed object's
  own first 16 bytes — only for values already dropped and never again read) and
  **non-intrusive** (`destruction.rs`, side-memory `(node, destroy-fn)` bags — the contract
  lock-free collections need, since pinned readers may still traverse a retired node until E+2).
- Reactor integration is via `CooperativeInitializer`: counters are published per reactor at
  init, retirement is published out-of-band (the counter allocation stays live while siblings
  drain), and a pin surviving terminal drain is a reported lifecycle error, never a forced free.
- Pins are `!Send` tokens and may legitimately span `.await` points — but only inside
  reactor-local (non-`Send`) tasks; `spawn_external` tasks cannot hold one across an await by
  construction. A long-lived pin freezes the domain; `repin` is the escape hatch.

### 6.3 Current seam: domain-aware reclamation is available

Collections can run on crossbeam (`EpochGuard`), `DeferredGuard`, or starfish-epoch's
`DomainGuard`. The instance-based `Guard::pin(&self)` / `Guard::make_ref(&self)` APIs and
stored-guard constructors preserve one collection's reclamation-domain identity. A default
`DomainGuard` binds once to one lifecycle's default-domain `Arc` plus lifecycle id and rejects
cross-lifecycle use, including later reuse of the same `Epoch`;
`DomainGuard::new(&handle)` binds an explicit dynamic domain. starfish-storage can therefore use
domain-aware production indexes; its remaining work is selecting and plumbing those aliases.

## 7. Network stack composition

- **starfish-quic** is a **poll/step-driven state machine** — library code never spawns tasks
  and never constructs a reactor; the caller owns scheduling. It consumes the reactor at exactly
  three points: `UdpSocket` (+ ECN codepoints), `IOTimeout`, and `cooperative_sleep`. Connection
  state follows RFC 9000 App. A; streams carry independent send/recv state machines. All
  parsing of untrusted datagrams is bounded (e.g. CRYPTO reassembly is capped by a compile-time
  assertion tying the window to the max UDP payload).
- **starfish-tls** never hands rustls a socket: rustls' synchronous buffer API is driven by
  hand, and **the async boundary is exactly at `write_tls`/`read_tls`** — every `.await` is a
  reactor `AsyncRead`/`AsyncWrite` call with an optional timeout. The handshake is eager
  (completes inside `new()`); afterwards `TlsClient/TlsServer` are themselves
  `AsyncRead + AsyncWrite`, which is what lets HTTP be generic over plain-TCP vs TLS streams.
- **starfish-http** implements HTTP/1.1 (incremental parser state machines, generic over any
  async stream) and HTTP/3 over starfish-quic (QPACK is currently stateless with a zero
  dynamic-table capacity, delegating to the external `qpack` crate). No HTTP/2. The HTTP/1.1
  pool groups idle connections by `(host, port, is_tls, proxy)`. HTTP/3 multiplexes over QUIC.
- **None of the network crates use epoch reclamation.** Their concurrency primitives are the
  reactor's cooperative locks and timeouts. Epoch is a storage-side concern.

## 8. Storage and DB (design stage)

`starfish-storage` defines [`VersionIndex`](../starfish-storage/src/mvcc.rs)
for immutable versions ordered by `(key ASC, txn_id DESC)`. It has a
[test-only MVCC model](../starfish-storage/docs/VERIFICATION.md#3-running-the-v2-model).
The [proposed engine](../starfish-storage/docs/mvcc-skiplist.md) uses a
commit log for visibility and stores tombstones as `None`. Other planned
components include an ARIES-style WAL behind a `WalSink` trait (local or
Paxos-distributed), an LRU-K buffer pool over 8 KB slotted pages and LSM
indexes. `starfish-db` is the proposed assembly crate for embedded mode and a
disaggregated (Aurora/Neon-shaped) mode, with streams as transactional append-only tables and
exactly-once semantics from single-WAL-entry atomic commits.

Model and check the storage protocols before implementing them. See
[the verification strategy](VERIFICATION.md).

## 9. Known cross-crate tensions

| Seam | Issue | Tracking |
|---|---|---|
| reactor ↔ epoch | Idle reactors stall epoch advancement (idle sleep never observes epochs) | issue `w-f94e6f5ed3ab` |
| reactor ↔ ecosystem | Non-Starfish futures silently dropped after `Poll::Pending` (no-op waker) | issue `w-c5dd2fc146b1` |
| reactor timers | Relative I/O, cooperative sleeps, TLS budgets and HTTP/1 timeouts use `Instant`. Explicit wall deadlines follow system time on reactor turns. macOS keeps wall deadlines live for UDP sends and projects other single-clock socket waits at registration. A tracked UDP send with both limits retains both clocks on every platform. | [Reactor timer design](../starfish-reactor/docs/DESIGN.md) |
| core ↔ epoch | `DomainGuard` and stored-instance routing are implemented; storage still needs to adopt domain-bound production aliases | epoch-domains doc, Phase 4; starfish-storage backlog |
