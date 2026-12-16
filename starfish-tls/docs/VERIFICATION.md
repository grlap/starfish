# starfish-tls — Verification

**Status:** IN PROGRESS (rung 2 coverage is adequate pending drift)
**Crate:** starfish-tls
**Key files:** `src/tls_client.rs`, `src/tls_server.rs`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). This crate is a
> thin adapter; nearly all risk is delegated to rustls (trusted) and the reactor (verified
> separately). Verification investment here is deliberately minimal.

## 1. Properties

- **TL-1 — Boundary integrity.** Every byte rustls emits via `write_tls` reaches the stream
  (including the final post-handshake flush of the client Finished), and every byte read from
  the stream reaches `read_tls` exactly once — no truncation, duplication, or reordering
  across the sync/async boundary, including on timeout paths.
- **TL-2 — Handshake-failure hygiene.** EOF, timeout, or alert during the handshake produces
  a typed error; no partially-handshaken connection is ever handed to callers (guaranteed
  structurally by the eager handshake in `new()`).
- **TL-3 — No plaintext bypass.** Post-handshake reads/writes flow only through the rustls
  connection; there is no code path from caller buffers to the raw stream.
- **TL-4 — Certificate checks.** The default public API excludes the legacy
  verifier. Both default and feature-enabled tests use ordinary rustls
  verification against a generated localhost certificate.

## 2. Current validation

Run `cargo test -p starfish-tls` and `cargo test -p starfish-tls --all-features`.
The default suite includes a compile-fail import of the legacy verifier.
The feature-enabled suite checks its type without installing it.
Both suites compile the README client and server examples without network
access and run the self-signed configuration example.
`certificate_rejection_preserves_rustls_error` checks the typed handshake
errors for an unknown issuer and a mismatched hostname, then completes a
trusted handshake with the same identity. Empty reads complete in one poll
on both wrappers and leave queued plaintext intact.
`handshake_packet_error_with_unread_input_preserves_tls_cause` checks that
a fatal alert during ingestion keeps its rustls cause and marks input failed.
Use `cargo test` for the doctests. A nextest run alone skips them.

Unit/integration tests over loopback TCP (handshake, bidirectional transfer, timeout paths).
The clean shutdown test checks that both wrappers can still exchange data
after an expired relative or absolute deadline rejects a write, flush or
shutdown. In each direction, the receiver reads one byte, calls
`has_buffered_input` twice, checks the remaining plaintext and observes
clean EOF after `close_notify`. Both wrappers accept a flush after a clean close
and reject new writes. The shutdown test checks that a later flush adds no
transport call. A unit test stages a fatal alert for output preparation
and checks that the input probe sees the error.
`read_tls_failure_keeps_input_non_idle` fills the rustls message buffer
before feeding a complete record through the handshake and plaintext
paths. Check the original refusal, a positive probe at a record boundary
and a local failure on retry without another transport read.
An in-memory rustls peer uses the default `Unsupported` half-close. Check
that it receives the alert once, including when the caller explicitly
closes TLS first. Repeated shutdown must report the refusal while flush
and close succeed without additional writes or flushes.
Expire the budget before the alert is queued. Check for
`WriteShutdownDeadlineElapsed`, no transport activity and one complete
shutdown on retry. A timeout on the first transport write, a partial
alert or its flush must carry no such marker. Further shutdown attempts
must fail with `BrokenPipe` on both client and server.
Expire the budget after an alert flush. Check for
`WriteShutdownDeadlineElapsed` and retry only the half-close. Inject expiry
between packet processing and output with queued ciphertext and with an
empty flush. Both cases must preserve the queue and allow a fresh attempt.
`interrupted_empty_transport_flush_disables_output` exercises timeout and
cancellation after a transport flush starts with no new ciphertext. Write,
flush, close and shutdown must then fail locally with `BrokenPipe`.
Exhaust the budget during the last ciphertext write. A no-op flush can
succeed, while a timed-out buffered flush disables output. A short write
that exhausts the budget must prevent further writes and the final flush.
The same peer delivers a whole response
in one transport read, with or without a following record fragment. It also
delivers a corrupt record to check that the probe reports the fatal error
and that the next read fails without querying the transport. Later flush,
write and close attempts must report the same rustls cause. A valid record
and a corrupt one in a single transport read must deliver the authenticated
prefix exactly once with small and large caller buffers, then report the
saved rustls error without making the connection idle.
`small_reads_preserve_split_and_coalesced_tls_records` completes a split
16,000-byte record alongside two more records. Reads of 37 bytes must
recover all 31,024 bytes and keep the input probe active until drained.
A handshake
probe forces short writes on both client and server. It checks that all
calls keep the same monotonic origin and duration, including a budget
started by the caller. It also checks exact wall deadlines and expiry
between writes. The in-memory peer verifies that expired reads leave
available ciphertext in the transport but still return buffered plaintext.
The [HTTP/1.1
integration tests](../../starfish-http/tests/http_client_integration.rs)
exercise TLS write shutdown on both sides of an interrupted upload and
reuse a quiet connection. The [HTTP client test](../../starfish-http/src/client.rs)
checks a partial record at checkout. Unit tests split a record at each byte.
The interrupted close test injects a short write followed by cancellation
or timeout on each wrapper. Retrying must fail without a transport half-close.
The in-memory peer also times out after flushing the alert. Only a
`WriteShutdownDeadlineElapsed` refusal permits a second half-close attempt.
Neither path may send the alert twice.
After a loopback handshake, a short-writing transport checks the original
monotonic start and duration at each alert write, flush and half-close,
and across two reads of a partial record. In
`expiry_after_a_partial_tls_record_prevents_a_second_read`, expire the
budget after one byte and check that TLS never asks for another byte.
TL-2/TL-3 are largely structural (type-level); TL-1 is exercised by transfer tests.

## 3. Planned artifacts

- **V1 — malformed-peer tests (TL-1, TL-2).** A raw-TCP fake peer sending truncated records,
  early EOF at each handshake stage, and oversized records; assert typed errors, no panic, no
  hang. (Fuzzing rustls itself is a non-goal; this fuzzes *our* buffer loop.)
- **V2 — timeout-path property tests (TL-1).** Inject timeouts at every await point in the
  handshake loop; assert no byte loss or double-delivery on retry/error paths.

No gate beyond the standard test suite; this crate escalates only if it grows its own parsing
or resumption state.

## 4. Non-goals

- TLS protocol correctness, certificate validation, crypto (rustls' scope).
- Transport delivery semantics (reactor's scope).
