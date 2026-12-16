# starfish-reactor — Verification

**Status:** IN PROGRESS — wait-one and FairLock cancellation handshakes modeled; broader scheduler artifacts pending
**Crate:** starfish-reactor
**Key files:** `src/reactor.rs`, `src/coordinator.rs`, `src/cooperative_io/`, `src/cooperative_synchronization/`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). Dominant failure
> classes: **lost wakeups** (liveness — the classic reactor bug, nearly invisible to testing),
> stale-activation UAF, and platform divergence.

## 1. Properties

Safety:

- **RX-1 — Generational parking safety.** A parked-slot activation with a stale generation is
  always rejected; no activation can ever wake a runtime other than the one it was issued for,
  across arbitrary slot reuse.
- **RX-2 — Wait-one single activation.** The 7-state handshake (`EMPTY/SIGNALED/WAITING/
  ACTIVATED/TIMED_OUT/DELIVERED/ENQUEUE_REFUSED`) admits at most one signal, deadline activation,
  or shutdown-time enqueue refusal per wait-one, under any
  interleaving of signalers, timeout, and the waiter; the non-`Send` runtime never crosses threads.
- **RX-3 — Registration commitment.** Once the kernel may reference an operation, no path
  reports registration failure (which would free kernel-referenced memory). Backend-specific:
  io_uring's staged-retry of transient submit errors; kqueue's no-event-on-error rule; IOCP's
  hEvent=0-at-submission rule.
- **RX-4 — Terminal drain never frees kernel-owned memory.** Runtimes are returned only when
  the kernel releases the operation. Both Windows managers exercise a pending receive and
  a registered send. Linux exercises cancellation with a pending pipe read. A stalled-backend
  regression uses an expired deadline to verify the shutdown panic and owner retention. Drain detaches all
  owner-local containers before user destructors run (destructors may re-enter).
- **RX-5 — Closed-remote exclusion.** After `stop_accepting_external_futures` returns, no
  publisher can still be writing (closed bit + publisher count share one atomic word's
  modification order).
- **RX-6 — Delivery exactly once (kqueue).** Readiness and timeout can arrive in
  one batch. Only the first result is delivered. The manager purges buffered
  siblings before releasing the owner. Timer setup failure followed by deletion
  failure preserves the original error through cleanup retries.
- **RX-7 — Pending I/O accounting.** Every registered operation keeps the loop
  alive until delivery or terminal drain. Wake events do not count. On macOS
  the pending list includes results awaiting delivery, even for regular files
  without kernel filters. Tests check that a replenished file queue allows
  both a ready pipe and a timer to complete. File tests cover empty and final
  EOF reads and verify that expired reads and writes preserve contents and cursor.

Liveness:

- **RX-L1 — No lost wakeup (the flagship property).** If a remote message is enqueued, the
  reactor is not permanently asleep: the paired-SeqCst-fence sleeping-flag handshake guarantees
  at least one side observes the other, and each backend's wake channel delivers (with the
  io_uring `wake_observed` re-check closing the reap-consumed-wake window).
- **RX-L2 — Streak-valve fairness.** Sustained external pressure cannot starve I/O completions
  beyond the 8-pick bound; no queue is starved forever while the reactor is awake.
- **RX-L3 — Shutdown termination.** Two-phase teardown terminates: every worker exits `run()`,
  every runtime is cancelled exactly once, `join_all` joins every thread even when some panic.

## 2. Current validation

The TCP readiness test covers an idle socket, queued bytes and peer EOF.
On Windows, `windows_poll_rejects_invalid_socket` checks that `POLLNVAL`
takes precedence over readability and reports `WSAENOTSOCK`.
`monotonic_capture_cannot_start_after_preparation` checks that a future
start cannot extend the budget and an earlier start still consumes time.
A flush-only writer must report unsupported shutdown. Injected clock readings
move wall time in both directions while relative and absolute I/O timers are
armed. Check which timer expires, removal on completion and the next sleep.
The [timer index tests](../src/cooperative_io/io_deadlines.rs) resolve
`Duration::MAX` through `WaitDeadlines` before registration and check that
the index receives the capped deadline and sleeps for at most 100 years.
The injected wall-clock steps exercise the Linux and Windows index.
On macOS `buffered_readiness_cannot_start_io_after_expiry` checks that
a kqueue timer leaves its monotonic deadline on the future, with no
reactor timer. A wall-clock step must not delay expiry at dispatch.
For dual-clock UDP, `capped_submission_observes_clock_steps_before_commit_and_completion`
moves the clock forward and backward and checks that expiry removes both timers.
Check that a successful receipt retains the timestamp of the submission check.
`tracked_udp_send_respects_both_limits_and_commits_once` checks receipt and
loopback delivery. An elapsed cutoff alone must leave the receipt empty.
`capped_submission_clamps_a_future_start_before_comparing_deadlines`
checks that a future start cannot extend a shorter caller budget.
On Linux,
`dual_clock_parked_wait_cancels_and_delivers_once_for_either_limit`
parks a quiet socket poll through the tracked submission path. Advance the
wall and monotonic clocks separately. Each run must remove both timers
before delivery and resume the task once with a cancelled io_uring result.
On macOS run `dual_clock_cancellation_retires_queued_readiness_once`
and `dual_clock_dispatch_checks_each_limit_before_readiness`. Advance
each clock separately with a read queued and verify that the callback
runs only while both limits are live.
`interruptible_sleep_until_resolves_on_first_poll_for_expiry_and_shutdown`
checks both immediate outcomes and an empty delay queue.
`terminal_shutdown_reactivates_an_interruptible_delay` parks a maximum-duration
sleep and checks shutdown interruption without overflow.
Delay a handoff before I/O preparation and again before timer registration.
Check that both delays consume the original budget and an expired handoff
completes without registration. Verify that completing either kind of wait
removes a scheduled cancellation retry before reusing the key. On Linux,
`full_sq_at_deadline_retries_cancellation_of_a_quiet_read` checks that the
read is staged, advances the cancellation clock and fills the submission
queue at the first cancel attempt. The pending read must time out before
the watchdog closes its peer and the manager must release all active slots.
`second_cancel_reaps_the_first_read_before_its_retry` queues a read completion
before two cancellations in one pass. The second cancellation reaps it.
Delivering that read must remove its retry and leave both timer queues empty.
The networking test `expired_connect_and_ready_read_leave_tcp_untouched`
checks that zero and expired budgets fail on the first poll, produce no
queued TCP connection and leave readable bytes untouched. It also holds a
published read past its deadline before the task yields to the reactor.
A fresh read must still receive the byte. On Linux,
`successful_socket_creation_consumes_the_connect_budget` verifies a live
descriptor after the socket completion, then advances elapsed time by one
budget before Connect. The listener must still have no connection.
`terminal_drain_releases_undelivered_socket_and_accept_results` reaps
a Socket and an Accept without polling their tasks. Check `FD_CLOEXEC`
on both descriptors before releasing them. Check the socket
identity in `/proc/self/fd` before and after dropping each parked owner.
`delivered_socket_and_accept_results_belong_to_the_streams` checks the
other path. Both streams must remain usable after their waits drop.
`test_tcp_accept_timeout` requires `TimedOut` when no client connects.
`accept_returns_the_client_address_with_and_without_timeout` compares
the address returned by each TCP accept method with the client's local
address on IPv4 and IPv6 loopback. IPv4 always runs. The IPv6 cases
skip only if a standard socket probe reports unavailable loopback or
unsupported IPv6.
`accept_preserves_the_peer_when_it_resets_before_delivery` closes the
client with zero linger between backend completion and result delivery.
The stream and its original peer address must still reach the caller.
On Linux and Windows, `accept_delivers_the_address_after_the_server_observes_reset`
also waits for the accepted socket to report `ConnectionReset` before the
backend reads the address captured by the OS.
In debug and release, `secondary_timer_cannot_be_registered_without_a_primary`
and `two_wall_deadlines_are_rejected` check that an additional wall deadline
requires a running monotonic cutoff. A standalone wall deadline remains valid.
On Linux,
`expired_wait_is_not_staged_after_making_submission_room` fills the ring
and checks that the expired operation never acquires a pending key.
The timer tests verify that an already
delivered backend result wins over an expired deadline. The UDP tests
check that a tracked send retains its clock and origin through preparation
and that an expired send leaves no receipt or datagram.
The reactor test `relative_deadline_wakes_a_parked_read_and_releases_the_buffer`
checks that a quiet TCP read has reached the backend before triggering
expiry. It advances the cancellation clock on Linux and Windows and
shortens the registered kqueue timer on macOS. It verifies `TimedOut`
and reuses the same socket and buffer to read the peer's byte.
The macOS CI matrix includes this case and the kqueue unit tests in debug
and release.

The loopback test `expired_write_shutdown_leaves_tcp_writable` checks
zero, expired monotonic and past wall deadlines. Each refusal carries
`WriteShutdownDeadlineElapsed`. The peer receives a byte
after every refusal and observes EOF after a successful half-close.
HTTP integration coverage for idle TCP readiness and write shutdown lives
in [the HTTP/1.1 checks](../../starfish-http/docs/VERIFICATION.md#h1-checks).
The checkout test observes both queued data and a peer half-close. The
terminal-response test requires the peer to read the final bytes before EOF.

- The `udp_socket` unit tests compare receive capacity with a native socket,
  check clone visibility and reject sizes outside the signed option range.
  `receive_buffer_skips_capped_or_failed_probe_before_setting` simulates a
  Linux grant below or equal to the existing queue and a probe error.
  None calls the setter. A satisfied request skips the probe entirely.
  `receive_buffer_growth_sets_requested_size_and_returns_live_readback`
  distinguishes the requested size, probe grant and final socket readback.
- Unit/integration tests in `reactor.rs`/`coordinator.rs` mod tests cover: stale parked-slot
  rejection (`parked_slot_reuse_rejects_stale_activation_ids` → RX-1), drain-detach ordering
  (`terminal_drain_detaches_parked_table_before_destructors_run` → RX-4), lifecycle/panic
  paths, TLS restoration, non-reentrancy, plus the epoch-integration lifecycle tests in
  starfish-epoch (parked guards cancelled before counter retirement).
- Compile-time enforcement: `Coordinator: !Send`, `with_local` higher-ranked-lifetime escape
  prevention (both with compile_fail doctests).
- Run the file and networking tests on Linux, macOS and Windows. The
  before_registration cases poll and discard I/O, then verify that the next
  operation sees the expected file position, connection or payload. Windows
  exercises both IOCP and the polling manager. The EOF test requires a
  zero-byte result on each backend. Re-poll an expired operation in the
  same parent poll and retain it while a replacement wait completes.
  On Windows, `dual_clock_udp_cancellation_keeps_the_iocp_owner_until_delivery`
  expires the wall deadline of a committed, capped send before delivery.
  Exercise both immediate cancellation and an already buffered completion.
  Check that cancellation disarms both timers and the send retains its
  owner until IOCP delivery.
- Before merging kqueue changes, require native macOS debug and release
  results from the CI test matrix or equivalent local runs of
  `cargo test -p starfish-reactor` and `cargo test --release -p starfish-reactor`.
  Include the kqueue manager tests, `io_file_test` and `io_networking_test`.
  Verify EOF, pre-issue expiry, expiry during timer setup on a ready pipe,
  buffered readiness dispatched after expiry with either clock,
  timer setup failure, deletion retries and bounded delivery under
  repeated readiness. The local file and sibling cleanup tests arm
  the timer after readiness registration. Check both real notifications
  before delivery in `delivery_purges_buffered_sibling_events`.
  `connect_timer_and_writability_follow_dispatch_order` dispatches each
  kind first in turn. Only a timer dispatched first should time out the
  connect, and neither order may deliver the parked task twice.
  `absolute_udp_send_rechecks_wall_time_at_dispatch` queues writability
  and moves wall time past expiry or back while the original interval
  elapses. Only the second case should invoke the callback.
  `completed_connect_survives_expiry_before_registration` delays the
  first poll of an established socket's completion until after expiry.
  `buffered_connect_completion_survives_late_dispatch` queues writability
  for an issued loopback connect and advances the dispatch clock beyond
  expiry. `buffered_connect_refusal_survives_late_dispatch` uses a
  freshly released loopback port. Both require exactly one delivery and
  verify the socket's `SO_ERROR` result, including `ConnectionRefused`.
  Compare with `buffered_readiness_cannot_start_io_after_expiry` for a fresh read.
- Loom models exhaust the production lock claim/cancel/grant atomic core shared by all three
  selection policies and the wait-one
  signal/timeout plus activation-delivery/enqueue-refusal races. Run them with
  `CARGO_TARGET_DIR=target/loom-reactor RUSTFLAGS="--cfg loom" LOOM_MAX_PREEMPTIONS=3 cargo test --release -p starfish-reactor --lib loom_model_tests`.
- **RX-L1 has no exhaustive check** — the fences were reasoned about in review (and one lost
  wakeup was *found* in review: the io_uring wake-CQE-consumed-by-prologue window). That is
  sampling by human eyeball; the property class this crate must gate on.

## 3. Known gaps

- No loom coverage yet for the sleeping-flag handshake or `enqueue_state` close/permit protocol.
  Issue `w-8c6542da65ed` remains for release-handshake/fairness work.
- The lock Loom models substitute `loom::sync::Mutex<VecDeque<_>>` for the production
  crossbeam `SegQueue`, but both adapters execute the same
  `run_release_owned_to_waiter` transition loop. They exhaust the claim/grant/cancel atomics
  and release/acquire publication, including the pop-empty-before-enqueue settlement race whose
  failed compare-exchange value must be used instead of a later state load. The production
  queue's own linearization remains covered only by the parameterized cross-thread race tests in
  `tests/lock_tests.rs`.
- No model of the scheduler state machine (task homes, exactly-one-home invariant).
- Platform divergence is tested only by running the same suite per-OS; no differential harness
  asserts identical observable behavior across backends.
- Windows `wake()` ignores `PostQueuedCompletionStatus` failure (issue `w-5da880b13491`) — RX-L1 hole.
- Foreign futures that return `Pending` without a Starfish scheduling reason are cancelled with
  `RuntimeDropped` instead of being lost silently. Native `Context::waker()` integration remains
  unsupported (issue `w-c5dd2fc146b1`).
- A task that concurrently polls multiple pending Starfish primitives is likewise cancelled:
  each runtime has one scheduler-reason slot, so join-style multi-wait registration remains
  unsupported rather than silently parking on only the last-polled branch.

## 4. Planned artifacts

- **V1 — loom: the sleep/wake handshake (RX-L1).** Model `sleeping` + queue + fences with 2
  threads (sleeper, sender); assert the sender's message is always observed or the sleeper is
  woken. Include the io_uring `wake_observed` variant. Highest value per line of any artifact
  in this crate.
- **V2 — loom: `enqueue_state` close protocol (RX-5).** The wait-one and FairLock cancellation
  submodels have landed; `enqueue_state` remains the small closed atomic protocol still needed.
- **V3 — Stateright: scheduler exactly-one-home model (RX-1, RX-7, RX-L2, RX-L3).** Abstract
  tasks moving between {active, parked, io, delayed, done}; check no task is lost, duplicated,
  or double-freed under any event order, including shutdown at every point.
- **V4 — Determinism-by-construction (rung 9).** The rewrite requirement: a fourth backend that
  simulates clock/I/O with seeded schedules and fault injection, making every reactor bug
  replayable and enabling whole-system deterministic simulation testing for the DB layers
  above. Acceptance criterion for the rewrite, not an afterthought.

Changes to wait-one or FairLock cancellation must pass the existing loom suite. Gate the
idle-sleep and remote enqueue/close paths on V1 and the remainder of V2 once those models land;
V3 gates scheduler-dispatch changes.

## 5. Non-goals

- Kernel API correctness (io_uring/kqueue/IOCP semantics are trusted as documented; the
  *assumptions* — e.g. "GQCSEx dequeues atomically", "kernel waits observe pre-arrival
  completions" — are recorded in `io_manager.rs` and the backend headers).
- Epoch reclamation safety (starfish-epoch's scope; this crate only guarantees the lifecycle
  hooks' ordering contract).
