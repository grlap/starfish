# starfish-reactor

Cross-platform async I/O reactor with cooperative multitasking for the Starfish ecosystem.

## Overview

`starfish-reactor` provides a high-performance, platform-independent async I/O reactor designed for cooperative multitasking. It leverages the best native I/O mechanisms on each platform (io_uring on Linux, kqueue on macOS, IOCP on Windows) while exposing a unified async API.

## Features

- **Cross-platform async I/O** - Unified API across Linux, macOS, and Windows
- **Platform-optimized backends** - io_uring (Linux), kqueue (macOS), IOCP (Windows)
- **Cooperative scheduling** - Efficient task scheduling with yield support
- **Multi-reactor coordination** - Orchestrate multiple reactors across threads
- **Cancelable I/O** - Timeout support for all I/O operations
- **TCP/UDP networking** - Full async networking support
- **File I/O** - Async file read/write operations
- **Synchronization primitives** - Events, locks, and delayed futures

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                      Coordinator                             │
│   (Multi-reactor orchestration, thread management)           │
└─────────────────────────────────────────────────────────────┘
                              │
        ┌─────────────────────┼─────────────────────┐
        ▼                     ▼                     ▼
┌───────────────┐     ┌───────────────┐     ┌───────────────┐
│   Reactor 0   │     │   Reactor 1   │     │   Reactor N   │
│  (Thread 0)   │     │  (Thread 1)   │     │  (Thread N)   │
└───────────────┘     └───────────────┘     └───────────────┘
        │                     │                     │
        ▼                     ▼                     ▼
┌───────────────────────────────────────────────────────────┐
│                      IOManager                             │
│  ┌──────────────┬──────────────┬──────────────┐           │
│  │   io_uring   │    kqueue    │     IOCP     │           │
│  │   (Linux)    │   (macOS)    │  (Windows)   │           │
│  └──────────────┴──────────────┴──────────────┘           │
└───────────────────────────────────────────────────────────┘
```

## Modules

| Module | Description |
|--------|-------------|
| `reactor` | Core reactor implementing cooperative scheduling of futures |
| `coordinator` | Multi-reactor coordination for parallel cooperative scheduling |
| `cooperative_io` | Async I/O abstractions and platform-specific backends |
| `cooperative_io::async_read` | Asynchronous read trait and extension methods |
| `cooperative_io::async_write` | Asynchronous write trait and extension methods |
| `cooperative_io::file` | Cooperative async file I/O |
| `cooperative_io::file_open_options` | Async-aware file open options |
| `cooperative_io::tcp_listener` | Cooperative async TCP listener |
| `cooperative_io::tcp_stream` | Cooperative async TCP stream |
| `cooperative_io::udp_socket` | Cooperative async UDP socket, ECN metadata, and oversized-datagram error classification |
| `cooperative_io::io_manager` | I/O manager trait and associated types |
| `cooperative_io::io_timeout` | I/O timeout specification for async operations |
| `cooperative_synchronization` | Cooperative synchronization primitives for the reactor |
| `cooperative_synchronization::event_future` | Multi-waiter cooperative event future |
| `cooperative_synchronization::wait_one_future` | One-shot cooperative wait/signal future |
| `cooperative_synchronization::delayed_future` | Cooperative sleep and delayed execution |
| `cooperative_synchronization::lock` | Cooperative locks for async reactors |
| `rc_pointer` | Single-threaded and atomic reference-counted smart pointers |

## Platform Backends

| Platform | Backend | Description |
|----------|---------|-------------|
| Linux | io_uring | Kernel async I/O with per-operation cancellation |
| macOS | kqueue | BSD event notification interface |
| Windows | IOCP | I/O Completion Ports |

## Diagnostics

Set `STARFISH_REACTOR_TRACE=1` before process startup to emit additional
scheduler lifecycle diagnostics to standard error. Current messages identify
stale wait-one deadline activations observed during terminal drain. A task
returning `Poll::Pending` without a Starfish scheduling reason is an invariant
failure and is cancelled regardless of diagnostic configuration. Debug builds
report every such cancellation by default. Release builds always report the
first occurrence per reactor and report later occurrences when
`STARFISH_REACTOR_INVARIANT_DIAGNOSTICS=1` is set before any reactor runs. Both
flags are sampled on first use and latched for the process lifetime, and empty
values plus `0`, `false`, `off`, and `no` disable them case-insensitively.

This is also a contract of the public spawn APIs: pending work must park through
a Starfish cooperative primitive rather than relying only on `Context::waker()`.
A select-style combinator that drops one pending Starfish branch must repoll the
surviving branch before returning `Poll::Pending`, allowing that survivor to
republish the single scheduler reason retained by the runtime.
Join-style concurrent polling of two pending Starfish primitives in the same
parent poll is unsupported because a runtime has only one scheduler-reason
slot. The reactor detects two pointer-bearing wait publications and cancels the
task fail-closed rather than silently registering only the last-polled branch.
A later unambiguous publication in the same parent poll is authoritative:
`cooperative_yield` supersedes an earlier pointer-bearing wait that the parent
moved past, and a later pointer-bearing wait supersedes `Yield`. Repeatedly
selecting a Starfish wait against a fresh `cooperative_yield` therefore never
registers the wait and is an unsupported cooperative spin loop by construction.

## Quick Start

### Single Reactor

```rust
use starfish_reactor::reactor::Reactor;
use starfish_reactor::cooperative_io::file_open_options::FileOpenOptions;
use starfish_reactor::cooperative_io::async_read::AsyncReadExtension;

fn main() {
    let mut reactor = Reactor::new();

    reactor.spawn(async {
        // Open and read a file asynchronously
        let mut file = FileOpenOptions::new()
            .read(true)
            .open("example.txt")
            .unwrap();

        let mut buffer = vec![0u8; 1024];
        let bytes_read = file.read(&mut buffer).await.unwrap();
        println!("Read {} bytes", bytes_read);
    });

    reactor.run();
}
```

### Multi-Reactor with Coordinator

```rust
use starfish_reactor::coordinator::Coordinator;

fn main() {
    let mut coordinator = Coordinator::new();

    // Initialize 4 reactor threads
    coordinator.initialize(4);

    // Spawn work on specific reactors
    let futures: Vec<_> = coordinator.for_each_reactor(|| async {
        println!("Running on reactor!");
    });

    // Wait for all futures
    for future in futures {
        // Handle completion
    }

    coordinator.join_all().unwrap();
}
```

## Core Components

### Reactor

The main event loop that executes async futures cooperatively:

```rust
use starfish_reactor::reactor::{Reactor, cooperative_yield};

let mut reactor = Reactor::new();

// Spawn a future
reactor.spawn(async {
    println!("Task 1 - part 1");
    cooperative_yield().await;  // Yield to other tasks
    println!("Task 1 - part 2");
});

// Spawn another future
reactor.spawn(async {
    println!("Task 2");
});

// Run the reactor
reactor.run();
```

### Coordinator

Manages multiple reactors across threads:

```rust
use starfish_reactor::coordinator::Coordinator;

let mut coordinator = Coordinator::new();
coordinator.initialize(num_cpus::get());

// Access specific reactor
let external_reactor = Coordinator::reactor(0);
external_reactor.spawn_external(async {
    // Work on reactor 0
});

coordinator.join_all().unwrap();
```

`CooperativeInitializer` supports coordinator-wide `init`, per-reactor setup
and teardown, and a final global teardown. Initialization runs in registration
order; per-reactor and global teardown run in reverse order so later
initializers can depend on earlier ones. Per-reactor teardown also runs when a
reactor unwinds. A panic during coordinator-wide initialization unwinds the
completed initializer prefix before the panic resumes. `initialize` returns
only after every worker has completed per-reactor initialization; a worker
failure aborts startup, joins all workers, reverses every completed hook, and
resumes the original panic without publishing an active lifecycle.

Global hooks receive a callback-scoped shared `&Coordinator`; they do not
rediscover a mutable coordinator through TLS. Per-reactor initialization and
teardown hooks are `unsafe` to call directly because the coordinator must
install the owning thread's reactor TLS and enforce exactly-once pairing.

Each worker owns and drops its `Reactor` on that worker thread. The coordinator
publishes only an `Arc`-owned remote scheduling queue, shutdown flag, and I/O
wake handle; it never shares a pointer or reference to the thread-confined
reactor. Workers perform terminal shutdown in two synchronized phases: every
remote queue first closes, then each owner cancels queued and event/wait-one
parked runtimes, active and delayed work, and every I/O runtime its backend can
safely release before dropping its reactor. On terminal shutdown the reactor requests
cancellation and waits up to 30 seconds in total for outstanding I/O to finish.
If the deadline expires, the reactor panics and retains kernel-accessible buffers.
Cross-reactor cancellation can therefore never transfer or destroy a
thread-affine runtime on the wrong worker. Terminal shutdown also releases each
remote state's OS wake handle.

Cooperative event and wait-one runtimes are parked in an owner-local
generational slot table. Signals send a typed activation through the remote
queue and resolve its `{slot, generation}` token on the owner, without a lock,
hash lookup, or per-wake boxed closure. The generation prevents delayed or
duplicated activations from selecting a runtime after its slot is reused. A
seven-state atomic handshake admits at most one signal or timeout activation, so
repeated signals and a racing deadline cannot enqueue another raw activation
pointer. The delivered state distinguishes an activation still being published
from one already recovered by the owner. Timed wait-one deadlines live in the
owner reactor's monotonic heap and do not allocate detached polling tasks.
They and ordinary delayed futures do not keep terminal shutdown alive: the
owner drain clears both heaps and cancels their runtimes promptly. Dropping any
pending waiter is cancellation
and permanently defeats later use of its paired signaler.
Protocol cleanup that must observe shutdown before owner drain can use the
shutdown-interruptible cooperative delay. The reactor reactivates those opted-in
timers once when terminal shutdown begins; they report interruption, while
ordinary sleeps retain cancellation-on-drain semantics.
`Reactor::set_is_in_shutdown_flag(true)` only selects ordinary run-until-idle
mode, in which live wait-one deadlines still fire. Terminal lifecycle teardown
uses the separate one-way `Reactor::request_terminal_shutdown` signal before
owner drain; clearing the run-until-idle flag cannot resume a lifecycle after
that terminal signal. `Coordinator` shutdown uses this terminal path, so
`set_is_in_shutdown_flag(false)` cannot restart a coordinator-managed worker
once shutdown begins. Embedders migrating from the former single shutdown flag must call
`request_terminal_shutdown()` when parked timed waiters should be cancelled;
plain `Reactor::run()` and the run-until-idle flag can otherwise remain active
until their furthest live deadline.

`Coordinator` is intentionally not `Send`. The thread that owns it must remain
outside the managed worker set and call `join_all` (or drop it) there, so every
worker can be joined before global teardown. A thread may install only one
active coordinator lifecycle at a time; initializing a nested coordinator on
that thread panics.

`join_all` joins every reactor thread and then invokes global teardown exactly
once for that lifecycle. Global teardown can still query the lifecycle's
reactor count and inspect remote handles, but no worker remains to execute new
work because every thread-confined reactor has already been dropped. Dropping
an active `Coordinator` performs the same shutdown. The global teardown hook is
`unsafe` to call directly because
implementations may reclaim state previously shared with reactor threads.
An `ExternalReactor` retained after `join_all` stays memory-safe but rejects new
work with a panic. Work accepted after the reactor loop's final check but before
the terminal queue closes is cancelled on the owning reactor thread; its
completion waiter resumes with an `external reactor work was cancelled during
shutdown` panic instead of hanging.

This lifecycle refactor intentionally changes several public APIs:
`Coordinator::instance()` was removed in favor of callback-scoped or direct
access, `Coordinator` is no longer `Send`, `ExternalReactor` no longer carries
a lifetime, `Reactor::run` uses owner-thread interior mutability, and
`Reactor::with_local` provides callback-scoped access that cannot outlive the
active TLS scope. Direct construction of `ExternalReactor` is crate-private.
`ReactorAssigned` and
`Reactor::is_active_future` are now crate-private implementation details.
Callers should obtain remote handles from `Coordinator::reactor` or
`Coordinator::reactor_instance`.

## Cooperative I/O

### File Operations

```rust
use starfish_reactor::cooperative_io::file_open_options::FileOpenOptions;
use starfish_reactor::cooperative_io::async_read::AsyncReadExtension;
use starfish_reactor::cooperative_io::async_write::AsyncWriteExtension;

// Read from file
let mut file = FileOpenOptions::new()
    .read(true)
    .open("input.txt")?;

let mut buffer = vec![0u8; 4096];
let n = file.read(&mut buffer).await?;

// Write to file
let mut file = FileOpenOptions::new()
    .write(true)
    .create(true)
    .open("output.txt")?;

file.write_all(b"Hello, World!").await?;
```

### TCP Networking

```rust
use starfish_reactor::cooperative_io::tcp_stream::TcpStream;
use starfish_reactor::cooperative_io::tcp_listener::TcpListener;
use starfish_reactor::cooperative_io::async_read::AsyncReadExtension;
use starfish_reactor::cooperative_io::async_write::AsyncWriteExtension;

// TCP Client
let mut stream = TcpStream::connect("127.0.0.1:8080".parse().unwrap()).await?;
stream.write_all(b"Hello").await?;

let mut buf = vec![0u8; 1024];
let n = stream.read(&mut buf).await?;

// TCP Server
let mut listener = TcpListener::bind("127.0.0.1:8080").await?;
let (mut client, _) = listener.accept().await?;
```

`TcpStream::is_read_ready()` checks for data, EOF or socket errors without
consuming input. An invalid socket returns an error on both Unix and Windows.
The peer can close after the check. To finish sending and
continue reading, use `AsyncWrite::shutdown_write_with_timeout`. TCP checks
the timeout before closing its write side synchronously. A zero or expired
timeout returns `TimedOut` with a `WriteShutdownDeadlineElapsed` payload
and leaves the write side open. That payload tells wrappers they can
retry the half-close. Other timeouts can indicate an interrupted write.
Writers without half-close support return
`io::ErrorKind::Unsupported` by default.

### I/O registration and cancellation

A pending first poll lets the reactor park the task before submitting I/O.
The reactor checks the deadline again after parking. The Linux backend
also checks after making room in the submission queue.
`TcpStream::connect_with_timeout` starts its budget before socket creation.
On Linux the socket and connect operations share that deadline.
On Windows, IOCP and the polling manager issue TCP, UDP and file operations
during registration. On Linux the manager stages the io_uring entry then.
On macOS the first operation caches the file type. For a regular file the
manager checks the deadline after parking, then issues one read or write.
An expired operation returns `TimedOut` without moving the cursor. Once
started, the syscall runs to completion. EOF does not require a readiness
event. For sockets, the manager checks the deadline again before starting
a syscall on buffered readiness. A connect has already started and follows
the event ordering in [I/O Timeouts](#io-timeouts). The manager checks
kqueue for pending socket events and timers
even when regular file operations keep completing.
Once the OS owns a buffer, the task stays parked until completion,
including when a timer requests cancellation.
All three backends use the caller's original buffers.

### UDP Networking

`UdpSocket::ensure_recv_buffer_size(bytes)` compares the requested byte count
with the OS readback of `SO_RCVBUF` and returns the resulting readback.
Pass zero to query it. A socket that already meets the target is left alone.
Set the option before cloning because handles share the queue.

Linux caps ordinary requests at `net.core.rmem_max` and doubles the result
for kernel accounting. The reported size includes this overhead. When a
larger queue is requested, the helper first checks the grant on a temporary
unbound UDP socket. It skips the update if that grant would leave the
current queue unchanged or smaller. The probe needs one temporary file
descriptor. If the process runs out of descriptors or a sandbox denies
socket creation, the helper returns the error and leaves the queue untouched.
System limits can still change between the probe and the update.

A transport can pass an empty `Arc<OnceLock<Instant>>` to
`UdpSocket::send_to_with_submission` and inspect it after cancellation.
It records when the backend first committed the datagram. For a budget shared
with earlier work, pass the captured `IODeadline` to
`send_to_with_submission_until`. Commitment and the completion timer use
that deadline. A timeout while
waiting for kqueue write readiness leaves it empty.

After a tracked send returns a timeout, `udp_socket::is_io_cancelled_by_kernel`
identifies a cancellation confirmed by the operation's own completion.
A submitted datagram with an ambiguous result can still have reached the wire.

```rust
use starfish_reactor::cooperative_io::udp_socket::{
    UdpEcnCodepoint, UdpSocket, is_udp_datagram_too_large,
};

let mut socket = UdpSocket::bind("127.0.0.1:0".parse().unwrap()).await?;

// Send datagram
let mut data = b"Hello".to_vec();
let dest: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
socket.send_to(dest, &mut data).await?;

// Receive datagram
let mut buf = vec![0u8; 1024];
let (n, addr) = socket.recv_from(&mut buf).await?;

// Optional ECN-aware UDP APIs
socket
    .send_to_with_ecn(dest, &mut data, Some(UdpEcnCodepoint::Ect0))
    .await?;

// Path-MTU discovery can treat a locally rejected oversized datagram as
// negative probe feedback instead of a fatal transport error.
if let Err(error) = socket.send_to(dest, &mut data).await {
    if is_udp_datagram_too_large(&error) {
        // Retry with a smaller datagram.
    }
}
let (n, addr, ecn) = socket.recv_from_with_ecn(&mut buf).await?;
```

### I/O Timeouts

**Breaking change for existing callers.** The public `IOTimeout` enum is now
non-exhaustive and has a new `Monotonic` variant. Add a wildcard arm to
downstream matches. Relative waits previously used the wall clock. Use
`at_time` if clock adjustments should affect a pending deadline.

Pass `IOTimeout::Duration` for a relative wait. The reactor measures it
from operation preparation with a monotonic clock, capped at 100 years.
A zero duration or an already expired deadline returns `TimedOut` before
the reactor submits I/O. This also applies when a socket is ready. Use
`TcpStream::is_read_ready()` to probe readiness without consuming input.
`IOTimeout::normalize` explicitly converts a relative duration to a wall-clock
deadline. Calling it on an absolute deadline preserves the original value.
`IOTimeout::from_duration` captures a wall-clock deadline immediately and
`IOTimeout::at_time` takes one explicitly. When adding a duration to the wall
clock would overflow, the conversion tries a 100-year deadline and falls
back to immediate expiry if that also overflows.

Linux and Windows recheck absolute deadlines against the wall clock on
reactor turns. macOS does the same for UDP sends and checks the wall
deadline again on write readiness. Other kqueue waits keep the interval
remaining at registration. The manager rechecks that interval before
starting I/O on readiness. For an already issued TCP connect, expiry at
registration triggers a nonblocking check for an available socket result.
Once the timer is armed, the first event dispatched wins. Writability
preserves the socket result even after a dispatch delay. If the timer
comes first, the connect returns `TimedOut`.
For tracked UDP sends, `send_to_with_submission_until` uses the captured
deadline for both the submission check and the completion wait. Relative
budgets stay monotonic through both phases. Use
`send_to_with_submission_until_capped` to add a monotonic cutoff. With an
explicit wall deadline and a cutoff, every backend checks both clocks at
commitment and on reactor turns. Either deadline can request cancellation.

Expiry requests cancellation. If the Linux submission queue is full, the
reactor retries an unstaged cancellation after one millisecond. An operation
keeps its buffers until the backend reports completion, which may be later
than the deadline.

For several waits sharing one budget, start it with `IOTimeout::monotonic`.
Forward the returned `IOTimeout::Monotonic` unchanged through wrappers to
include scheduling delays. For a manually constructed variant, the
reactor clamps a future `started_at` to the time it captures the budget.
To check expiry before each operation, capture
an `IODeadline` once and call `remaining_io_timeout()`. It returns `TimedOut`
once the deadline passes.

```rust
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use std::time::Duration;

let timeout = Some(IOTimeout::from_duration(Duration::from_secs(5)));

// Read with timeout
let result = file.read_with_timeout(&mut buffer, &timeout).await;

// Connect with timeout
let stream = TcpStream::connect_with_timeout(addr, &timeout).await?;
```

## Cooperative Synchronization

### Events

`EventFuture` is no longer directly awaitable. Existing `event.await` call
sites must migrate to `event.cooperative_wait().await`; the per-await guard is
what makes independent pending branches safe to drop.

```rust
use starfish_reactor::reactor::Reactor;

let event = Reactor::with_local(|reactor| reactor.create_event());
let waiter = event.clone();

// In one task: wait for event
Reactor::with_local(|reactor| reactor.spawn(async move {
    waiter.cooperative_wait().await;
    println!("Event signaled!");
}));

// In another task: signal event
event.signal();
```

### Fair Locks

```rust
let lock = Reactor::with_local(|reactor| reactor.create_fair_lock(0i32));

Reactor::with_local(|reactor| reactor.spawn(async move {
    let mut guard = lock.acquire().await;
    *guard += 1;
    // Lock automatically released when guard is dropped
}));
```

`CooperativeFairLock::acquire_before` preserves FIFO order among waiters that
are already queued while bounding acquisition by a monotonic `Instant`. An
uncontended fast-path acquisition can precede a concurrently publishing
waiter, and a recoverable scheduler retry rejoins at the queue tail. Grants wake the waiter
immediately; timeout or future cancellation removes the queue entry without
stranding ownership, including a cancellation that races with cross-thread
handoff. Ordinary `CooperativeFairLock::acquire` uses the same cancellable
handoff, so dropping either fair-lock acquisition future cannot leave an
unobservable owner behind. Deadline acquisition uses the reactor's native
monotonic wait-one deadline; signal and timeout compete atomically without
spawning a detached timer task. The same deadline is checked while an enqueued
waiter yields to an in-progress `Releasing` handshake, so a preempted releaser
cannot make `acquire_before` overrun its bound. Untimed settlement changes from
cooperative yields to a 50 µs–1 ms capped exponential backoff; invariant reports
are exponentially spaced so a broken fail-stop release cannot flood stderr.

`CooperativeUnfairLock` and `CooperativeReactorAwareLock` use the same
claim/grant/cancel ownership record while retaining their random and
least-loaded-reactor selection policies. Dropping any queued lock acquisition,
including one racing a cross-thread handoff, therefore cannot strand ownership.
Deadline-bounded `acquire_before` is currently a fair-lock-only API; the unfair
and reactor-aware policies expose `acquire` and `try_acquire` without changing
their selection rules to provide deadline ordering.
Default cross-thread race regressions use eight repetitions as a debug smoke
test. The routine release validation lane explicitly sets
`STARFISH_LOCK_RACE_ITERATIONS=64`; use another positive value for shorter or
longer stress runs.

### Sleep/Delay

Cooperative sleeps use a monotonic clock. Use
`cooperative_sleep_until_interruptible` when you already have an `Instant`
and need terminal shutdown to interrupt the wait.

```rust
use starfish_reactor::cooperative_synchronization::delayed_future::{
    cooperative_sleep, cooperative_sleep_interruptible,
};
use std::time::Duration;

// Sleep for 100ms
cooperative_sleep(Duration::from_millis(100)).await;

// Shutdown-aware retry loops use the interruptible form. A false result means
// terminal reactor shutdown interrupted the delay and the loop must stop.
if !cooperative_sleep_interruptible(Duration::from_millis(100)).await {
    return;
}
```

### Yielding

```rust
use starfish_reactor::reactor::cooperative_yield;

// Yield control to other tasks
cooperative_yield().await;
```

## Async Traits

### AsyncRead

```rust
pub trait AsyncRead {
    fn read_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<usize>>;
}

// Extension methods: read(), read_exact(), read_exact_with_timeout()
```

### AsyncWrite

```rust
pub trait AsyncWrite {
    fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<usize>>;
}

// Extension methods: write(), write_all(), write_all_with_timeout()
```

## Custom I/O Manager

You can provide custom I/O manager options:

```rust
use starfish_reactor::coordinator::Coordinator;
use starfish_reactor::cooperative_io::io_manager::IOManagerCreateOptions;

// Use default IO manager with custom options
let mut coordinator = Coordinator::new();
coordinator.initialize_with_io_manager(
    DefaultIOManagerCreateOptions::new(),
    4
);
```

## Dependencies

- `starfish-core` - Core data structures (segmented MPSC remote queue and Treap timers)
- `crossbeam` - Concurrent waiter queues used by cooperative locks
- `socket2` - Low-level socket operations
- Platform-specific:
  - Linux: `io-uring`, `libc`
  - macOS: `kqueue-sys`, `libc`
  - Windows: `windows` crate

## Benchmarks

Run benchmarks:

```bash
cargo bench --bench reactor_benchmark
```

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-core` | Core concurrent data structures |
| `starfish-epoch` | Epoch-based memory reclamation |
| `starfish-tls` | TLS/SSL support |
| `starfish-http` | HTTP protocol support |

## License

See the repository root for license information.
