# Starfish

**Starfish** is a high-performance, cross-platform asynchronous I/O and cooperative multitasking runtime for Rust. It is designed to provide efficient, non-blocking I/O operations and concurrency primitives using native OS facilities (io_uring on Linux, kqueue on macOS, IOCP on Windows).

## Project Structure

This repository is a workspace containing several crates that make up the Starfish ecosystem:

- **[starfish-core](./starfish-core)** provides sequential and concurrent collections and synchronization primitives. [Cooperative collections](./starfish-core/docs/cooperative-collections.md) are proposed for tasks sharing an index on one reactor.
- **[starfish-crossbeam](./starfish-crossbeam)**: Epoch-based memory reclamation for starfish collections using crossbeam-epoch.
- **[starfish-epoch](./starfish-epoch)**: Custom epoch-based memory reclamation integrated with the Coordinator/Reactor runtime.
- **[starfish-reactor](./starfish-reactor)**: Cross-platform async I/O reactor (io_uring, kqueue, IOCP) and cooperative task scheduler.
- **[starfish-http](./starfish-http)**: HTTP/1.1 and HTTP/3 client and server (RFC 9112, RFC 9114).
- **[starfish-quic](./starfish-quic)**: QUIC transport protocol (RFC 9000, RFC 9001, RFC 9002).
- **[starfish-tls](./starfish-tls)**: Async TLS/SSL using rustls.
- **[starfish-storage](./starfish-storage)** exposes the ordered `VersionIndex` interface for a planned engine. Its [MVCC visibility model](./starfish-storage/tests/mvcc_v2) runs only in tests.
- **[starfish-streaming](./starfish-streaming)**: Proposed transactional queues with SQL-queryable processed state; crate scaffolding and design only.
- **[starfish-db](./starfish-db)** outlines a planned transactional database with stream processing.

## Key Features

- **True Cross-Platform Async I/O**: Leverages `io_uring` (Linux), `kqueue` (macOS), and `IOCP` (Windows) for optimal performance.
- **Cooperative Multitasking**: Efficient userspace task scheduling and async synchronization primitives (mutexes, events, channels).
- **Sequential collections** include `Treap`, which each reactor uses to look up the earliest pending I/O timeout in constant time.
- **Concurrent collections** include `SkipList` (value-CAS `MapEntry` and forward-splice `Pair` map backends, `repin_key`/`repin_with`, strict-provenance `MarkedPtr`), `SplitOrderedHashMap`, `SortedList`, `SkipTrie` and `YFastTrie` with pluggable epoch reclamation (`starfish-crossbeam` / `starfish-epoch`).
- **Networking & Transport**: Async TCP/UDP, TLS (`rustls`), QUIC (RFC 9000/9001/9002), and HTTP/1.1 + HTTP/3 (RFC 9112/9114).
- **File I/O**: Asynchronous file operations.

## Upgrade notes for the next release

- Reactor `TcpListener::accept` and `accept_with_timeout` now return
  `(TcpStream, SocketAddr)`. Use `let (stream, peer) = listener.accept().await?;`
  to obtain the client IP and port, or bind `_` for an unused peer.
  `HttpServer::accept` still returns an HTTP/1.1 server connection.
- `IOTimeout` is now non-exhaustive and includes `Monotonic`. Add a wildcard
  arm to downstream matches. `Duration` starts a monotonic budget at I/O
  preparation. Zero and expired waits return `TimedOut` before submission.
  Use `TcpStream::is_read_ready` for a readiness probe.
- HTTP/1.0 requests and responses carrying `Transfer-Encoding` are rejected,
  including metadata on HEAD and 304 responses. Successful CONNECT replies
  still ignore framing fields. Omit transfer coding when replying to HTTP/1.0.
- The HTTP/1 request parser returns `HttpError::Parse` for parameters on
  `chunked` or a transfer coding chain that ends in another coding. The
  server handler should choose 400 for these framing errors. For a valid
  chain ending in `chunked` with an unsupported coding, the parser returns
  `HttpError::UnsupportedTransferCoding` and the handler should choose 501.
  In either case, the handler sends the response with
  `H1Server::send_error_response` after answering earlier requests in order.
- Chunk framing over one eighth of the raw body limit (minimum allowance
  1 MiB) raises `HttpError::ChunkFramingTooLarge`. Producers sending many
  tiny chunks may need to combine them.
- Direct `H1Client::send` returns `ConnectionClosed` one second before
  the peer's `Keep-Alive: timeout` expires. A hint of one second or less
  disables reuse. `HttpClient` replaces expired pooled connections.
- For HTTPS, `HttpClient` accepts `http/1.1` or no ALPN selection. Other
  negotiated protocols fail with `HttpError::LocalPolicy` before HTTP I/O.
- Existing `AsyncWrite` implementations inherit an `Unsupported` result from
  `shutdown_write_with_timeout`. Implement write shutdown on custom transports
  so `H1Server::shutdown` can drain input after sending the final response.
- Writes to `TlsClient` and `TlsServer` return `BrokenPipe` after close or
  interrupted output. Discard the stream after an interrupted write or flush.
- When a key is full, `ConnectionPool::put` now keeps the incoming connection
  and evicts the one returned first. Previously it dropped the incoming one.
- When a QUIC connection has finished closing or draining, `poll_with_timeout`
  reports `ConnectionDraining` even if the caller's deadline has elapsed.

## Getting Started

To use the Starfish reactor in your project, add `starfish-reactor` to your dependencies, or `starfish-core` + `starfish-crossbeam` for epoch-guarded lock-free collections.

### Running Tests

Run the workspace test suite:

```bash
cargo test --workspace
cargo nextest run
```

For lock-free memory reclamation changes on dedicated multi-core Linux (x86-64) or macOS (ARM64) hardware, run the full ASan + poisoned release-loop + release `debug-assertions` validation gate:

```bash
bash .github/scripts/check-reclamation-gate.sh
```

### Benchmarks

Run Criterion benchmarks (one target at a time), e.g. the shared-keyspace YCSB suite:

```bash
cargo bench --package starfish-crossbeam --bench indexset_concurrent
```

See [starfish-crossbeam/docs/benchmarks.md](./starfish-crossbeam/docs/benchmarks.md) for cross-platform benchmark tables (4-socket Xeon Gold 6140, Apple M1, and Intel Core Ultra 9 285K).

## Documentation

- **[docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md)**: Workspace crate dependency graph, crate purposes, and key design decisions.
- **[docs/DESIGN-INDEX.md](./docs/DESIGN-INDEX.md)**: Index of per-crate design and verification documents.
- **[starfish-core README](./starfish-core/README.md)**: Lock-free data structures, guard trait, and map backend APIs.
- **[starfish-crossbeam benchmarks](./starfish-crossbeam/docs/benchmarks.md)**: Concurrent YCSB and microbenchmark comparisons across x86-64 and ARM64.
- **[verification/lean](./verification/lean/README.md)**: Lean 4 formal verification models and proofs for lock-free `SortedList` and `SkipList` invariants.
- **[starfish-reactor README](./starfish-reactor/README.md)**: Detailed async I/O reactor examples and API usage.
