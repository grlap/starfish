# MPSC Segmented Queue

**Status:** IMPLEMENTED
**Crate:** starfish-core
**Key files:** `src/data_structures/queue/mod.rs`, `src/data_structures/queue/mpsc.rs`, `benches/mpsc_comparison.rs`, `starfish-reactor/src/reactor.rs`

## Goal

Provide an unbounded multi-producer, single-consumer FIFO for cross-reactor messages. The queue
specializes Crossbeam's segmented-queue shape for one consumer, owns its block reclamation, and
keeps producer reservation and transition helping lock-free.

The public contract deliberately separates two receive operations:

- `pop()` has the conventional queue contract. It waits for an already-reserved FIFO head and
  returns `None` only when no reservation exists.
- `try_pop_published()` never waits. Its `None` means either empty or a reserved but unpublished
  head; `is_empty()` distinguishes those states when a caller needs to decide whether to sleep.

No receive operation skips an earlier reservation to return a later publication.

## Handle and progress model

`channel()` returns cloneable `Producer<T>` handles and exactly one `Consumer<T>`. `Consumer<T>`
is `Send` but is neither `Clone` nor `Sync`, making racing consumers unrepresentable through the
safe API.

The progress guarantee is deliberately narrow:

- reservation CAS retries and block-transition helping are lock-free;
- the ordinary transition path optimistically spins before helping, but a stalled last-slot owner
  can still be bypassed by another producer;
- allocation is outside the lock-free guarantee;
- `try_pop_published()` is nonblocking, while reservation-FIFO `pop()` may bounded-spin and yield
  until the head owner publishes;
- destruction may run arbitrary user `Drop` implementations and has no progress guarantee.

## Index and block layout

The queue uses one non-wrapping 64-bit reservation index instead of a mutable claim counter in
every block. Each block owns an immutable generation start:

```text
Inner<T>
  head_index: AtomicU64                 // published by the unique consumer
  tail:
    index: AtomicU64                    // global next reservation ticket
    block: AtomicPtr<Block<T>>          // low bit tags a transition
  consumer: UnsafeCell<ConsumerState<T>>
  active_producers[17]                  // transition helpers only

Block<T>
  next: AtomicPtr<Block<T>>
  start: u64                            // immutable generation identity
  slots[BLOCK_CAP]

Slot<T>
  value: UnsafeCell<MaybeUninit<T>>
  state: AtomicUsize                    // WRITE publication bit
```

Production uses `BLOCK_CAP = 192`. The logical lap is the next power of two, 256, so offset
calculation compiles to a mask instead of an integer division. Indices 192 through 255 are a
transition gap; the next block starts at 256. Loom uses capacity two and lap four to preserve the
same shape with a tractable state space.

The low pointer bit is available because `Block<T>` is 64-byte aligned. A tagged tail pointer is
never dereferenced as-is; the tag says that a producer must finish or help the current transition.

## Producer algorithm

The common path performs one contended RMW per message:

```text
tail  = tail.index.load(Acquire)
block = tail.block.load(Acquire)
backoff = 0

loop:
    offset = tail % LAP
    if offset > BLOCK_CAP:
        abort invariant
    if offset == BLOCK_CAP or block is tagged:
        optimistically spin for the transition owner
        then enter helper activity, re-sample, and help
        reload tail and block
        continue

    next = checked_add(tail, 1)          // never wrap
    if tail.index.CAS_weak(tail, next, SeqCst, Acquire) fails:
        reload block
        PAUSE 1, 2, 4, ... 64 times
        retry with the observed index
        continue

    // The successful monotonic ticket validates block before any dereference.
    if offset is the last slot:
        complete/help the tail transition before publication
    initialize slot[offset]
    slot[offset].state.store(WRITE, Release)
    return
```

The exponential PAUSE backoff is load-bearing for throughput under contention: a tight CAS loop
made eight producers repeatedly invalidate the same tail cache line. It does not yield or wait for
a particular producer; every failed CAS proves that another producer advanced the queue.

The index deliberately never wraps. Reusing a numeric ticket could allow a producer paused with an
old pointer to validate a recycled allocation. Every addition is checked and process-aborts before
exhaustion; reaching the bound would require more successful reservations than a process can
execute or store.

### Why a stale pointer cannot be dereferenced

A normal producer may load `(index = I, block = B)` and pause without entering activity. Other
threads may move the tail, drain `B`, and reclaim it. On resume, its CAS from `I` fails because the
global index is monotonic and non-wrapping. The producer reloads the pointer and never dereferences
the stale value.

If the CAS succeeds, that producer uniquely owns the matching slot. The FIFO consumer cannot pass
an unpublished reservation, so it cannot retire and free the block before the producer's Release
publication. Thus successful ticket ownership itself pins the block.

This is the core reclamation optimization: ordinary pushes need no producer-activity RMW. Activity
admission is reserved for the rare transition helper that must dereference a pointer without first
owning a slot.

## Helpable block transition

The last usable ticket advances the global index to the transition sentinel. The last-slot owner,
or any admitted helper after a short optimistic spin, performs these idempotent stages:

1. tag the old tail pointer (`old -> tagged old`);
2. allocate or observe `old.next`;
3. move the tail pointer to the tagged successor;
4. move the index from the sentinel to the successor's generation start; and
5. remove the successor tag.

The old block's immutable `start` distinguishes `tagged old` from `tagged successor`; there is no
separately published generation atomic. This matters because a pointer and generation stored in
two independent atomics can be sampled as a torn pair and can strand the tail.

Every last-slot owner calls `ensure_next` even if another helper already moved the tail. Its slot's
Release publication must carry a linked successor to the consumer. Competing helpers use CAS at
each stage, so a paused participant does not prevent another producer from completing the
transition.

The owner needs no activity guard while its last reservation remains unpublished. Other helpers
enter activity before loading the transition pointer and leave after their final raw-pointer use.

## Consumer algorithm

The consumer owns `ConsumerState { block, index, retired }`. Its publication probe is:

```text
try_reclaim_retired()
offset = index % LAP
if offset >= BLOCK_CAP:
    abort invariant
if slot[offset].state.load(Acquire) != WRITE:
    return None
value = slot[offset].value.assume_init_read()
advance index and publish head_index
if this was the last slot:
    advance to block.next, skipping the transition gap
    retire the old block and retry reclamation
return Some(value)
```

`pop()` loops around that probe only while `head_index != tail.index`, bounded-spinning and then
yielding. This preserves conventional FIFO semantics without making the reactor use a blocking
operation in its scheduling loop.

## Producer-quiescent reclamation

Drained blocks enter the consumer-owned retired list. A normal producer with a stale pointer is
safe by the monotonic-ticket validation above. Transition helpers are the remaining raw-pointer
holders, so reclamation scans only their activity shards.

Production has 16 preferred zero/one flags plus one shared collision counter. A helper attempts a
SeqCst `0 -> 1` CAS on its thread-local preferred shard; collisions use the shared SeqCst RMW
counter. The consumer first performs cheap Relaxed rejection loads, then authorizes reclamation
only after a SeqCst zero-to-zero RMW succeeds on every shard. A preferred helper exits with a
Release store; a shared helper exits with a Release RMW.

A helper admitted before its shard is checked keeps that shard nonzero. A helper admitted after
its shard is checked must acquire the consumer's published head before it loads a tail pointer and
therefore cannot reach a retired block. The Loom liveness oracle checks the raw-reference funnel
because Loom does not otherwise diagnose dangling ordinary `Box` pointers.

Reclamation is retried on ordinary and empty probes as well as immediately after retirement. A
temporary helper stall may retain blocks, but the next quiescent consumer probe reclaims them;
final `Inner::drop` is the terminal backstop.

## O(1) structural snapshots

`len()` samples `head_index` before `tail.index` and subtracts the transition gaps crossed between
them. Observing a published head imports the earlier reservation ticket that enabled the consume,
so the following tail load cannot precede that ticket in the tail index's modification order. The
arithmetic saturates defensively instead of turning an advisory observation into a process abort.
`is_empty()` compares the two indices directly. Both operations perform a fixed number of atomic
loads, are advisory under concurrency, and neither traverses blocks nor enters producer activity.
The live queue population and process address space make conversion to `usize` structurally
bounded.

The reactor does not use snapshots as a publication or shutdown authority. Its enqueue-permit,
closed-state, sleeping-flag, and wake handshakes remain authoritative.

## Destruction and panic policy

The final `Inner::drop` has exclusive access. It frees already-retired blocks, walks the current
chain from the consumer index to the tail index while skipping transition gaps, drops every
published unconsumed value exactly once, and frees every remaining block.

`ReclaimPanics` runs all destructors and resumes the first panic. Secondary panic payloads are
deliberately retained so dropping one cannot replace the first panic or trigger a nested-unwind
abort. From a successful reservation until WRITE publication, and after a value has moved out,
there must be no recoverable panic point: any queue invariant failure aborts without locking,
allocating, formatting, or performing fallible I/O rather than unwinding through partially
advanced ownership state. The static reason string is materialized only as a best-effort debugger
aid and is not emitted. A post-claim test-hook panic payload is deliberately retained before the
same invariant abort. Unlike the guard reclamation fail-fast path, this queue path deliberately
performs no diagnostic I/O because an unpublished reservation cannot tolerate blocking on the
process-wide stderr lock.

## Memory ordering

| Operation | Ordering | Purpose |
|---|---|---|
| reservation-index CAS | SeqCst success / Acquire failure | unique non-repeating ticket; participates in the reactor snapshot/fence proof |
| transition pointer CAS | AcqRel / Acquire | serializes tagged transition stages and publishes the successor identity |
| transition index CAS | Release / Acquire | publishes the already-installed successor pointer before normal tickets resume |
| `block.next` install/load | Release / Acquire | publishes initialized successor storage to helpers and consumer |
| slot WRITE store/load | Release / Acquire | publishes value initialization and last-slot successor linkage |
| consumer head store | Release | publishes retirement progress before later helper admission |
| helper preferred enter/exit | SeqCst CAS / Release store | exclusive activity and publication of final raw-pointer access |
| helper shared enter/exit | SeqCst fetch-add / Release fetch-sub | collision fallback and RMW release sequence |
| reclamation zero scan | SeqCst zero-to-zero CAS | proves every admitted helper has exited or starts after head publication |

The documented Loom gate sets `LOOM_MAX_PREEMPTIONS=3`; omitting it asks Loom for its default
unbounded-preemption search. Recorded results with the gate are bounded evidence, not an unbounded
proof. Orderings may be weakened only with a corresponding proof and model change.

## Reactor integration

`ReactorRemote` owns `Producer<RemoteMessage>` and the reactor owner owns the matching consumer.
`RemoteMessage::Spawn` continues to materialize the future on the owner thread;
`RemoteMessage::ActivateWaitOne` preserves wait-one activation. Shutdown still closes external
enqueue admission, waits for active publisher permits, and only then performs the terminal drain.

The idle protocol uses `try_pop_published()` in the owner loop. If the probe misses but the
structural snapshot sees a reservation, the reactor requests a 50-microsecond kernel recheck,
avoiding an unbounded busy-spin on a preempted publisher. Platform backends may round that request
upward; Windows IOCP uses at least one millisecond and may observe the coarser system timer
granularity. If the snapshot is empty, the sender's post-publication SeqCst fence and sleeping-flag
wake pair with the owner's sleeping store, SeqCst fence, and snapshot. The
`[MPSC_SLEEP_HANDSHAKE]` source comments and Loom model must remain synchronized with this sequence.

## Comparative benchmark

`benches/mpsc_comparison.rs` compares this queue with `crossbeam_queue::SegQueue`:

```bash
cargo bench -p starfish-core --bench mpsc_comparison -- --sample-size 50
```

The burst case pushes and drains 4,096 `usize` values on one thread. Contended cases keep 1, 2, 4,
or 8 producer threads alive across iterations; each sends 4,096 values to one consumer. Both
queues share the payload, barriers, spin/yield drain loop, and Criterion throughput accounting.

On Windows the benchmark pins the consumer to logical processor 0 and producer `i` to logical
processor `i + 1`. This removes the large adjacent-run variance caused by hybrid-core migration;
the affinity selection is part of the method, not a production requirement. Pinning is
best-effort: a restricted process mask, unsupported processor-group placement, or smaller host
runs unpinned rather than panicking a worker before the synchronization barriers. The harness
emits a warning when it cannot honor a requested affinity; the recorded host emitted none.

The final 2026-08-26 paired run used an Intel Core Ultra 9 285K, Windows 11, Rust 1.98.0, and 50
samples with Criterion's default three-second warm-up and five-second measurement target:

| Scenario | Starfish center | Crossbeam center | Starfish throughput advantage |
|---|---:|---:|---:|
| Burst | 44.958 us | 83.837 us | 1.86x |
| 1 producer | 76.782 us | 129.05 us | 1.68x |
| 2 producers | 182.18 us | 506.22 us | 2.78x |
| 4 producers | 381.09 us | 937.56 us | 2.46x |
| 8 producers | 1.0249 ms | 2.5286 ms | 2.47x |

These are paired observations on one host, not acceptance thresholds. Crossbeam provides the
broader MPMC contract; Starfish specializes for MPSC reservation FIFO and its own reclamation.

The final performance sequence was instructive. Removing the per-message activity RMW made burst
and one-producer fast, but a tight weak-CAS retry loop still collapsed at 4-8 producers. A
power-of-two logical lap removed constant division, and Crossbeam-style exponential PAUSE backoff
on failed reservations produced the high-contention crossover. The 192-slot physical capacity
remains the earlier measured compromise; the logical lap is independently rounded to 256.

## Validation matrix

The implementation is covered by:

1. empty/FIFO, boundary, partial-drop, consumer-first-drop, exact value/block drop, trait, and
   large-payload construction unit tests;
2. controlled earlier-reservation/later-publication FIFO and last-slot-owner helping tests, plus a
   subprocess regression proving that a panicking post-claim hook payload is retained before the
   invariant abort rather than unwinding across the unpublished reservation;
3. a repeated two-producer transition-churn diagnostic that was used to reproduce and eliminate
   torn tail publication;
4. production TLS collision coverage with at least 17 simultaneous helper activity scopes;
5. eight bounded actual-queue Loom models: exact-once boundary publication, controlled FIFO,
   stale tail snapshot versus reclamation, producer snapshot versus head reclamation, preferred
   and shared admission/zero-scan races, exit ordering, and the reactor sleep handshake;
6. an external Loom block-liveness oracle at every raw-reference acquisition;
7. Miri seeds 0, 1, and 2; Linux ASan unit and stress lanes; ten release stress iterations with
   distinct `MALLOC_PERTURB_` values; and release plus debug assertions; and
8. the cross-crate reactor regression
   `unpublished_remote_head_uses_bounded_wait_then_dispatches`, enabled only by the internal
   `mpsc_test_hooks` feature, which pauses a claimed head and verifies the actual `Reactor::run`
   bounded-wait branch before publication; and
9. workspace format, all-target check, warnings-denied Clippy, and tests.

The destructor-panic test is excluded only from leak-detection lanes because `ReclaimPanics`
deliberately retains secondary panic payloads; it remains in ordinary and release-with-debug-
assertions testing.

The monotonic-ticket/tagged-transition optimization was revalidated on 2026-08-26 with the full
MPSC gate: the 4,000-batch transition diagnostic; all eight bounded Loom models; Miri seeds 0, 1,
and 2; Linux ASan unit and stress lanes with leak detection; ten release stress iterations using
distinct `MALLOC_PERTURB_` values; and Linux release-plus-debug-assertions unit and stress lanes.
The cross-crate unpublished-head reactor regression, workspace format, all-target check,
warnings-denied Clippy, and the complete workspace test suite also passed.

---

Design index entry: `docs/DESIGN-INDEX.md` (run `/sync-design-index` after metadata changes).
