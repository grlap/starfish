# starfish-reactor — Design

**Status:** IMPLEMENTED (LLM rewrite in progress)
**Crate:** starfish-reactor
**Key files:** `src/reactor.rs`, `src/coordinator.rs`, `src/cooperative_synchronization/`, `src/cooperative_io/io_manager.rs`, `src/cooperative_io/io_{linux,macos,windows}/`

> Crate-level design rationale. The cross-crate view is [docs/DESIGN.md](../../docs/DESIGN.md);
> usage examples are in [README.md](../README.md); the idle-sleep design history is in
> [reactor-idle-sleep.md](reactor-idle-sleep.md). Verification: [VERIFICATION.md](VERIFICATION.md).

## 1. Ownership model

One `Reactor` per OS thread, **thread-confined by construction**: all scheduler state is
`RefCell`/`Cell`, the value is non-`Send`, and the only cross-thread surface is
`ReactorRemote` — an `Arc` bundle containing the producer half of a segmented
`MPSC<RemoteMessage>` queue, an `enqueue_state` word (closed bit + active-publisher count in one
atomic, sharing a single modification order to avoid store-buffering between "closed" and
"count"), a `sleeping` flag, and a `Mutex<Option<Arc<dyn IOWaker>>>`. The owner-thread `Reactor`
holds the unique consumer. Producer-side queue coordination is lock-free; reservation-FIFO
draining reports an unavailable head without calling it empty, uses a bounded kernel recheck when
a reservation is visible but unpublished, and never consumes a later slot first. Remote work is either a `Send` future *factory* (materialized only on the owner thread) or a
pointer-sized wait-one activation.

The `Coordinator` spawns workers, publishes only their remotes into
`Box<[OnceLock<Arc<ReactorRemote>>]>`, and is itself `!Send` — its owner must stay outside the
worker set so `join_all`/`Drop` can join every worker before global initializer teardown.
Placement is explicit sharding by index; there is no work stealing and no automatic balancing
(`external_queue_len()` is an O(1) advisory metric; cooperative-lock release uses it to prefer the
least-loaded reactor within its bounded anti-starvation scan window). CPU affinity: planned, not
implemented.

## 2. Scheduling

**Out-of-band rescheduling, not waker-driven.** `create_waker` builds a no-op vtable; a future
communicates *why* it is pending by setting `ScheduleReason` via TLS (`Reactor::with_local`)
during its own `poll`. Dispatch on `Pending` moves the runtime into exactly one home:

| reason | home |
|---|---|
| `Yield` | back of `active_futures`; as the later publication in a parent poll it supersedes an earlier pointer-bearing wait |
| `EventWait` / `WaitOne` | generational parked-slot table (`ParkedFutureId { slot, generation }` — a stale/duplicate activation can never wake a reused slot) |
| `IOWait` | **inside its own `IOOperationFuture`** (the operation owns the task box while in flight), plus a treap entry if it has a deadline |
| `DelayedWait` | timer min-heap |
| `Pending` (no reason) | **cancelled with `RuntimeDropped`** — foreign futures relying on `Context::waker()` are unsupported today (issue `w-c5dd2fc146b1`) |
| `ConflictingWaits` | **cancelled with `RuntimeDropped`** — one runtime cannot register two pointer-bearing Starfish waits from one parent poll |

The workspace poll-then-drop audit found no production select/combinator that
returns `Pending` after discarding the last Starfish wait reason. Regression
tests cover both required patterns: a select-style combinator republishes the
surviving branch's reason, while a genuinely reasonless pending task is
cancelled instead of disappearing silently. Join-style concurrent polling of
multiple pending Starfish primitives is rejected fail-closed because the
runtime deliberately retains exactly one scheduling reason. Otherwise the
latest publication in the top-level poll is authoritative: `Yield` supersedes a
pointer-bearing wait that the parent moved past, and a later pointer-bearing
wait supersedes `Yield`. A loop that repeatedly selects a Starfish wait against
a fresh cooperative yield never registers the wait and is an unsupported
cooperative spin loop by construction.

One item runs per loop iteration, priority: external work (another CPU may be blocked on the
handoff) bounded by an 8-pick streak valve → completed I/O → due timers → active queue.
Yields have a 1-per-turn anti-thrash budget; no time slice, no preemption. Tasks are a single
allocation (`FutureRuntimeImpl` stores the future inline). A task panic cancels the task and
propagates — it kills the reactor thread deliberately.

Reasonless pending tasks are always cancelled. Debug builds emit a stderr
invariant diagnostic for each such cancellation by default. Release builds
always emit the first occurrence per reactor and emit later occurrences when
`STARFISH_REACTOR_INVARIANT_DIAGNOSTICS=1` is set before process startup. Setting
`STARFISH_REACTOR_TRACE=1` before process startup enables additional stderr
diagnostics for scheduler lifecycle events and stale wait-one deadline
activations seen during terminal drain. Both flags are cached on first use, and
values `0`, `false`, `off`, and `no` disable them case-insensitively.

`with_local` uses a higher-ranked closure so the reactor reference cannot escape
(compile-fail doctest); TLS is guard-restored on unwind; `run()` is non-reentrant by assertion.

## 3. Idle sleep and wakeup

Three phases (full history in [reactor-idle-sleep.md](reactor-idle-sleep.md)):
spin 256 iterations → compute earliest deadline across timers, I/O and wait-one
→ **sleeping-flag Dekker handshake** then block in the backend's kernel wait:

```
sleeper: sleeping=true → SeqCst fence → re-check remote queue + exit predicate → wait_for_io(t)
sender:  queue.push    → SeqCst fence → wake_if_sleeping()
```

The paired SeqCst fences are load-bearing (store-buffering lost wakeup otherwise);
Release/Acquire is not sufficient. I/O completions need no flag: all three kernel waits
atomically observe pre-arrival completions. Linux and Windows keep separate
treaps for relative I/O waits (`Instant`) and absolute deadlines (`SystemTime`).
The reactor compares their remaining durations when choosing a sleep interval.
Expiry requests cancellation. If a full Linux submission queue prevents
staging the cancellation, the reactor schedules a retry after one millisecond
on the monotonic clock, even for a wall-clock deadline. Completion removes
any pending retry before the operation key can be reused. Once staged, the
manager retries submission of that same entry. Only backend completion
releases the task and its buffers.
All backends cap a relative wait at 100 years before parking. A running
`IOTimeout::Monotonic` retains the start time captured by the outer layer.
A future start supplied by a caller is clamped to the capture instant.
For new I/O, the first poll rejects an expired deadline, including a zero
relative wait, before publishing the operation. The reactor checks again after parking
the task and immediately before registration. Linux rechecks after making
room in the submission queue, before staging the entry.
TCP captures the deadline before creating the socket. Linux passes it to
both `IORING_OP_SOCKET` and `IORING_OP_CONNECT`. The manager records the
numeric completion result. In the Linux networking layer, `SocketWait`
owns a successful Socket or Accept descriptor until polling transfers it
to a `TcpStream`. Dropping the wait closes an unclaimed descriptor.
Linux and Windows deliver the backend result after submission, even
when expiry has requested cancellation.

On macOS the nonblocking connect checks the budget before the syscall.
If it is still in progress and the budget expires before kqueue arms the
timer, a zero-time writability probe checks for an available result.
Once the timer is armed, whichever event the manager dispatches first
decides the outcome. Writability lets the owner read `SO_ERROR` even
after a dispatch delay. A timer first gives `TimedOut` and delivery
removes any buffered writability event.

For UDP sends with a wall deadline, macOS keeps the reactor timer and
rechecks both the wall deadline and any monotonic cutoff on write
readiness, before the submission callback. Other kqueue waits use a
one-shot timer for the interval remaining at registration. The future
keeps the monotonic deadline in `WaitDeadlines`. At registration, kqueue
converts a standalone wall deadline to a fixed monotonic deadline for
these waits. Later wall clock changes leave it unchanged. The reactor
only indexes deadlines returned by `reactor_deadlines()`. Before starting
a new syscall, dispatch checks the future's deadline and reports `TimedOut`
if it elapsed while the event was queued.

The wait boundary resolves the caller's `IOTimeout` into `WaitDeadlines`,
with one optional `Instant` and one optional `SystemTime`. A running budget
retains its start. A future start is clamped to capture time before comparing
the caller's deadline with a UDP cutoff. Relative waits keep the 100-year
ceiling and expire immediately if the capped deadline still overflows.
Tracked UDP submission and completion use the same resolved deadlines.
When a UDP send has both a monotonic cutoff and a wall deadline, every
backend uses both reactor treaps for that operation.
The first expiry removes both entries and requests one cancellation.
On macOS the readiness filter stays live until normal completion cleanup.
A receipt checks both clocks immediately before the syscall or queue push.

Cooperative sleeps store an `Instant` in the delayed-future heap. The
interruptible form can take the original target instant directly. Terminal
shutdown reactivates these sleeps so cleanup can run.

## 4. I/O backends

**Submit and wait.** `IOOperation` describes the work. Once the OS accepts
it, the task keeps the operation and its buffers alive until the backend
observes completion. A timeout can request cancellation. If cancellation
is unavailable or races with completion, the task still waits for the
actual result. The submitting layer interprets that result and owns any
resource it represents. Keep protocol types out of the generic wait path.

Both TCP accept methods return the connected stream and its peer address
as a pair, including the client's source port. The networking layer
owns both results. Linux supplies address storage to io_uring, Windows
reads the address from the completed `AcceptEx` buffer and macOS uses
the pair from `accept`. This preserves the address even if the peer resets
the connection before the task resumes. The timeout covers the accept.

For an idle TCP socket, `is_read_ready` uses a zero-timeout poll on Unix or
WSAPoll on Windows. Unix retries a poll interrupted by a signal. The call
retains no buffers and creates no reactor wait.
TCP write shutdown checks for expiry immediately before the socket's
write half-close. An expired wait leaves the socket writable and returns
`TimedOut` with a `WriteShutdownDeadlineElapsed` payload. A successful
half-close leaves the receive side available to drain data. Protocol wrappers can flush final records
under the caller's timeout before forwarding the shutdown. Writers without
a half-close implementation return `Unsupported`.

`pub(crate) trait IOManager` — submit/complete/cancel/drain/wait; `IOWaker` is split out
(`Send + Sync`) because wake handles cross threads while the manager is owner-thread-only.
The address of the pinned IOOperationFuture identifies an operation across
registration, cancellation and completion. The future holds the parked
FutureRuntime, deadline, result and a platform IOOperation descriptor.
Dropping a branch or observing expiry on a second poll before registration
withdraws its scheduling request even if the parent retains the finished future.
Socket and file arguments remain in the caller's pinned frame. IOCP and the
Windows polling manager invoke the submission callback once at registration.
On macOS the file wrapper caches the descriptor type on first use. A regular
file operation checks its deadline after parking and before the cursor syscall.
Expiry returns TimedOut without issuing the syscall. Once started, it runs
to completion. Other descriptors use kqueue readiness and retry on WouldBlock.
When the timer would already be expired at setup, the manager records
`TimedOut` before any callback can start new I/O. The issued TCP connect
uses the writability probe described above.
Completion, timeout, timer registration failure and shutdown retain the task
until filter deletion succeeds or confirms absence.
Failed deletions retry without invoking the callback again.
A short transfer or EOF completes that call. io_uring stages the SQE after parking.

1. **A registered operation is a commitment** — once the kernel may reference it, registration
   must not report failure (the error path would free kernel-referenced memory).
2. **Undelivered operations keep the loop alive.** On macOS the pending list
   includes local results, kernel waits and operations awaiting filter removal.
   A queued result retains its owner until delivery.
3. **Terminal drain retains the owner until the kernel releases the operation.**
   The first terminal shutdown request sets one monotonic 30-second deadline.
   Direct owner teardown starts the same budget when there was no earlier request.
   Windows requests cancellation through CancelIoEx, Linux cancels by operation key,
   and macOS unregisters its readiness waits. A backend still holding I/O at expiry
   causes a panic. Its outstanding operations keep their buffers alive during unwind.
4. `WaitResult` is advisory — the reactor rescans everything after any wait.

**Terminal shutdown policy.** Treat terminal reactor shutdown as application
exit. Memory, file descriptors or OS handles retained only until process exit
are low priority. Prefer a simple fix in the owning layer. If cleanup would
complicate ordinary I/O or cross module boundaries, document the limitation
and leave it to the OS. This policy applies throughout shutdown, including
when drain finishes within 30 seconds. It never relaxes kernel buffer
lifetimes, the shutdown deadline, or cleanup during normal operation,
timeouts and cancellation.

Platform divergences (each backend's module header carries its own numbered invariants —
they are the authoritative statements):

| axis | io_uring | kqueue | IOCP |
|---|---|---|---|
| model | completion | regular files at registration, readiness for other descriptors | completion |
| correlation | `user_data` | `kevent.udata` | `OVERLAPPED.hEvent` (must be 0 at submission; set post-issue, pre-dequeue — safe only because the reactor is single-threaded between the two) |
| per-op timeout | reactor treap; `AsyncCancel` | pre-issue deadline for regular files, reactor timers for UDP sends with wall limits, one-shot kqueue timer for other readiness waits | treap; `CancelIoEx` |
| wake channel | eventfd + multishot `PollAdd` (`user_data = u64::MAX`) | `EVFILT_USER` `NOTE_TRIGGER` (ident `usize::MAX`) | `PostQueuedCompletionStatus` key 0 |
| pre-block lost-wake guard | `wake_observed` re-check (wake CQE may be reaped by the prologue) | none needed — event latches until reaped | none needed — GQCSEx dequeues atomically |
| degraded modes | bounded sleeps <5.13 | 1 ms-capped sleeps if `EVFILT_USER` registration fails | `PoolingIOManager` fallback spins by design |

Transports can call `UdpSocket::ensure_recv_buffer_size` at setup. It checks
the socket's existing capacity before requesting an increase and reads back
the OS value. Linux can report a preconfigured queue above the current
ordinary setter limit, for example after `SO_RCVBUFFORCE`. For growth only,
an unbound UDP socket of the same family probes the capped, doubled value
before the helper changes the live socket. This requires one temporary file
descriptor and assumes stable limits across both calls. The live kernel
queue is shared by socket clones. The reactor keeps the platform default
unless the caller requests a change.

A tracked UDP send samples its submission time at the last deadline check.
It publishes that instant when io_uring stages its SQE,
when the kqueue readiness callback sends the datagram, or when Winsock accepts
the overlapped operation. An immediate refusal leaves the receipt empty.
The receipt records commitment independently of the eventual completion result.

With outstanding readiness waits, the macOS manager checks for a kernel
result before delivering the oldest queued result. This keeps a stream of
local file completions from overtaking pipes, sockets or timers. It examines
at most one batch of notifications per turn so repeated readiness cannot
defer delivery or filter removal indefinitely. The first result wins when
a batch contains both a readiness event and its timer. Before starting
a syscall, the readiness callback must still have time left under its
registration interval or the live UDP send deadline. A nonblocking TCP
connect already started before
registration. Its writable event completes the wait and the resumed owner
checks `SO_ERROR`, even after a dispatch delay. Delivery purges any
remaining copies before returning the runtime.

## 5. Lifecycle

`CooperativeInitializer` hooks: global `init`/`uninit` (registration order / reverse), per-reactor
`unsafe init_reactor`/`uninit_reactor` (owner thread, exactly-once pairing). Startup is barrier-
gated: no worker enters `run()` until the main thread observed every worker's init outcome; a
failed worker init aborts the whole lifecycle with no active lifecycle published.

Terminal shutdown is **two-phase and synchronized**: all remotes close (publisher-permit
handshake) → barrier → all owners drain. So cross-reactor completion signaling can never race
into a sibling that already drained. Draining **detaches runtimes from all owner-local
containers before running user destructors** (destructors may re-enter the reactor). A panicked
worker drains locally first so its initializer hooks can still publish retirement.
`join_all` never early-returns on a panicked worker (would detach the rest).
The public run-until-idle flag is distinct from the one-way terminal-shutdown
signal: timed wait-one deadlines remain live work in ordinary run-until-idle
mode, but terminal owner drain cancels them and ordinary delayed futures
promptly. The terminal signal is one-way, so later clearing the run-until-idle
flag cannot resume the lifecycle.
Shutdown-interruptible delayed futures are the narrow exception: the owner
reactivates them once after observing terminal shutdown so protocol cleanup can
surface interruption or bypass a pacing wait before the final drain. Ordinary
delays are never reactivated and therefore cannot prolong shutdown.
External reactor owners
that formerly used the run-until-idle flag as lifecycle teardown must migrate
to `request_terminal_shutdown`; otherwise `run()` can legitimately remain live
until the latest parked wait-one or ordinary delayed-future deadline.

## 6. Synchronization primitives

- `CooperativeEventFuture` — multi-waiter, **reactor-affine** (assert on foreign use).
  `EventFuture` is intentionally no longer a `Future` itself: callers migrating
  from direct `event.await` use `event.cooperative_wait().await`, whose
  per-await guard owns and clears the scheduler registration.
- `CooperativeWaitOneFuture`/`Signaler` — one-shot, cross-reactor safe: 7-state atomic
  (`EMPTY/SIGNALED/WAITING/ACTIVATED/TIMED_OUT/DELIVERED/ENQUEUE_REFUSED`); exactly one signaler or owner-local monotonic
  deadline wins the transition from `WAITING` and retrieves the generation-checked parked
  runtime. `ACTIVATED` remains a live scheduler obligation until the owner records `DELIVERED`,
  closing the CAS-to-queue-publication window. A shutdown-time activation refusal transitions
  to `ENQUEUE_REFUSED`, so it cannot pin the deadline heap or reactor shutdown. The non-`Send`
  runtime never crosses threads and timed waits need no detached task. A live deadline does not
  extend terminal shutdown: owner drain clears its token and cancels the parked runtime. Dropping
  any pending waiter is cancellation and makes later use of its paired signaler a no-op.
- `CooperativeFairLock` — 3-state (`None/Owned/Releasing`), direct ownership transfer to the
  next waiter. Both ordinary `acquire` and deadline-aware `acquire_before` preserve FIFO order
  among already-queued waiters, wake a grant through the one-shot cross-reactor signaler, and use an atomic
  cancellation marker plus a drop guard so a dropped waiter cannot strand ownership. Deadline
  acquisition uses the reactor's native timed wait-one primitive, so signal and timeout compete
  atomically without a detached timer task. Enqueue settlement also checks the same monotonic
  deadline while yielding to `Releasing`, preventing a preempted releaser from overrunning the
  caller's bound. After a bounded yield phase, settlement uses a capped 50 µs–1 ms exponential
  backoff with exponentially spaced invariant reports; publishing `Releasing` is a fail-stop
  contract, so the owner must not unwind before finishing the transfer. Settlement uses the state
  returned by a failed `None -> Owned` compare-exchange,
  not a later load, so a releaser that popped an empty queue cannot publish `None` while the new
  waiter accepts a stale `Owned` observation. Cancellation that races
  with the claim records a nonblocking `CancelledAfterClaim` handoff for the releaser to skip;
  neither the future nor its `Drop` path spins waiting for the claiming thread. Both immediate and
  queued acquisition paths recheck the monotonic deadline after ownership is obtained and release
  it rather than returning a late guard. The unfair and reactor-aware policies use the same
  claim/grant/cancel record while retaining their selection rules, so dropping any queued lock
  acquisition cannot strand ownership. Deadline-aware `acquire_before` remains fair-lock-only;
  the other policies expose unbounded `acquire` and `try_acquire` so their selection semantics are
  unchanged. Release-handshake backoff now uses the monotonic delay heap.
  Release-handshake and fairness work
  remain in `w-8c6542da65ed`, `w-a0bd3fc0f46e`, and `w-3d946d60a0b6`.
  The uncontended fast path can barge before a concurrently publishing waiter, and a recoverable
  scheduler retry rejoins at the queue tail; strict global arrival-order fairness is not claimed.
- `CompletionSignaler` — idempotent; dropping an unfinished signaler publishes a reason-coded
  cancellation (`RuntimeDropped`/`TaskPanicked`/`ReactorShutdown`) so external waiters can
  never block forever or see the wrong terminal cause.

## 7. Known limitations / rewrite considerations

- Foreign (`Context::waker()`-based) futures unsupported — the central compat decision (issue `w-c5dd2fc146b1`).
- Blocking DNS on the reactor thread (`w-118d9f8ca95c`).
- No CPU affinity; no semaphore/poolable-future primitives (TODO block in `lib.rs`).
- Idle reactors never observe epochs — interacts with starfish-epoch advancement (issue
  `w-f94e6f5ed3ab`).
- **Determinism-by-construction is the open rewrite requirement**: a simulation backend
  (virtual clock, simulated I/O, seeded scheduling) must be designed in, not retrofitted — see
  [VERIFICATION.md](VERIFICATION.md) and the root strategy doc.
