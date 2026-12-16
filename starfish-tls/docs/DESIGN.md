# starfish-tls — Design

**Status:** IMPLEMENTED
**Crate:** starfish-tls
**Key files:** `src/lib.rs`, `src/tls_client.rs`, `src/tls_server.rs`

> Crate-level design rationale. Cross-crate view: [docs/DESIGN.md](../../docs/DESIGN.md).
> Verification: [VERIFICATION.md](VERIFICATION.md).

## 1. Design: drive sync rustls by hand; never give it a socket

rustls' synchronous, buffer-oriented `Connection` API is driven directly: **the async boundary
is exactly at `write_tls`/`read_tls`.** All record parsing and crypto happen synchronously in
memory inside rustls; every `.await` is a reactor `AsyncRead`/`AsyncWrite` call with an
optional `IOTimeout`. The shared handshake loop processes packets, drains
pending output and then checks whether it needs more input. This order
flushes the final TLS 1.3 client Finished. EOF mid-handshake is an error.
Both constructors capture one deadline. Before each transport read and
ciphertext write, the wrapper checks expiry and forwards the original
monotonic start and duration or the original wall-clock deadline. The
final flush receives that same deadline even if the last write used up
the budget. TCP can finish immediately. A buffered transport must honor
the deadline for any remaining I/O, and a failed flush disables output.

Consequences of this shape:

- rustls validates and decrypts records. The wrappers count bytes across reads
  from the start of the handshake to identify incomplete records. This needs
  a five-byte header and a remaining byte count. The length field never
  determines an allocation or transport read size.
- The handshake is **eager**: it completes inside `TlsClient::new()`/`TlsServer::new()`; there
  is no lazy-handshake-on-first-read state to reason about.
- Post-handshake, `TlsClient<S>`/`TlsServer<S>` implement `AsyncRead + AsyncWrite`
  themselves — TLS is transparent to callers, which is what lets starfish-http's h1 stack be
  generic over plain-TCP vs TLS streams with one code path.
- The two wrappers pass their side-specific rustls connection to the same
  `handshake`, `read_plaintext` and `TlsIo` implementation via `ConnectionCommon`.
  Constructors preserve rustls packet errors as `TlsError::Tls`, including a
  rejected certificate. Transport errors and timeouts return `TlsError::Io`.
- ALPN is available through `alpn_protocol()`. The default build excludes
  the deprecated `AcceptAnyServerCertVerifier`. The compatibility feature
  `dangerous-insecure-testing` exposes it without changing either constructor.
  Tests use a trust store containing the local server certificate.

An empty read returns zero before checking the deadline or consulting rustls.
For nonempty reads the reader drains rustls plaintext first. When the caller buffer fills,
it keeps the unread ciphertext range in the existing transport buffer.
The next call drains queued plaintext before feeding the retained range
to rustls. This avoids overflowing the plaintext queue while processing
multiple records. Both kinds of buffered input keep the idle probe active.
An expired deadline prevents the next transport read,
even if the underlying socket is already readable.
Even when TCP is quiet, `has_buffered_input()` can detect a partial record,
unread plaintext, EOF or a TLS input failure. The record counter advances
only for bytes accepted by `read_tls`. A refusal loses the rest of that
transport read. The wrappers retain the failure, as they do for packet
processing, even if the plaintext reader reports `WouldBlock` at a record
boundary. If a later record fails, return plaintext already copied and
drain earlier authenticated bytes from rustls on subsequent reads. The
first read after that prefix reports the saved error. Further reads fail
locally and the connection remains ineligible for reuse.
Before accepting plaintext or starting output, the writer checks for the
fatal error retained by rustls. This preserves the original error on retries.
The caller can query the transport via `get_ref()`. Both read and output
preparation record fatal packet errors in the same input state. The input
probe then reports the failure and the next read skips transport I/O.

`AsyncWrite::close` flushes `close_notify` without a deadline and leaves the
transport open. For a timed half-close, `shutdown_write_with_timeout`
flushes the alert before forwarding write shutdown to the transport. After
a successful close or half-close, flush succeeds without further I/O and
new writes fail with `BrokenPipe`. If transport shutdown returns
`Unsupported` or `TimedOut` carrying `WriteShutdownDeadlineElapsed`, the
wrapper reports the refusal and keeps the flushed alert state. TLS returns
the same timeout marker if the alert flush succeeds but exhausts the budget.
A subsequent shutdown then retries only the transport half-close. If the
deadline expires before the alert is queued, the marker allows the entire
shutdown to be retried while the writer is still open. An unmarked
timeout during half-close leaves output interrupted because the transport
may already have acted. Short transport operations share the shutdown budget.
After packet processing the wrapper checks for expiry again before accepting
plaintext, queuing an alert or starting a flush.
An expired budget at entry leaves the output state unchanged. The wrapper
marks output interrupted before the first transport write or flush and
clears that state only after success. Even an empty rustls queue can sit
above a buffered transport. Failure or cancellation during that flush
leaves delivery uncertain and disables subsequent output. The owner must
drop the stream.

## 2. Known limitations

- `starfish-core` appears in Cargo.toml but is unused in `src/` (stale or test-only dep).
- No session resumption/0-RTT surface exposed; no client-cert flows beyond rustls defaults.
