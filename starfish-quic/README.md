# starfish-quic

QUIC transport protocol implementation (RFC 9000) for the Starfish runtime.

## Overview

`starfish-quic` provides a from-scratch QUIC implementation built on `starfish-reactor`'s `UdpSocket` and `rustls` for TLS 1.3 integration (RFC 9001). Includes RFC 9002-compliant loss detection and congestion control.

## Modules

| Module | Description |
|--------|-------------|
| `packet` | Wire-format packet parsing and serialization (RFC 9000 §17) |
| `frame` | QUIC frame encoding and decoding (RFC 9000 §19) |
| `crypto` | Packet protection: AEAD, header protection, key derivation (RFC 9001) |
| `transport` | Connection IDs, flow control, stream state machines |
| `recovery` | Loss detection and congestion control — NewReno + Cubic (RFC 9002) |
| `connection` | `QuicConnection` — main connection type |
| `deadline` | Internal monotonic requested-deadline projection and retryable-timeout classification |
| `stream` | `QuicStream` — `AsyncRead + AsyncWrite` over a QUIC stream |
| `stream_send` | Internal shared whole-buffer stream-send driver and backoff policy |
| `unstable_test_hooks` | Feature-and-cfg-gated invalid-state constructors for cross-crate lifecycle regressions |
| `client` | `QuicClient` — initiates QUIC connections |
| `server` | `QuicListener` + `QuicEndpoint` — single- and multi-connection servers |
| `error` | `QuicError` and `TransportErrorCode` — typed error handling |

## Key Types & Traits

| Type | Description |
|------|-------------|
| `QuicConnection` | Full QUIC connection: handshake, packet I/O, stream management |
| `StreamReceiveSnapshot` / `StreamReceiveState` | Public read-only receive-side inspection returned by `QuicConnection::inspect_stream_receive` |
| `QuicStream` | Single QUIC stream implementing `AsyncRead + AsyncWrite` |
| `QuicClientConfig` | Client configuration (TLS, CID length) |
| `QuicClient` | Client-side connection establishment |
| `QuicListener` | Server-side single-connection acceptance |
| `QuicEndpoint` | Multi-connection server with DCID routing, unauthenticated-malformed-packet discard, and a stateless silent-drop admission cap |
| `QuicServerConfig` | Server configuration (TLS, CID length, Retry, endpoint connection cap, managed host-I/O failure budget) |
| `DEFAULT_MAX_ENDPOINT_CONNECTIONS` | Default per-endpoint connection-admission cap |
| `DEFAULT_STREAM_SEND_TIMEOUT` | 30-second default whole-buffer stream-send deadline |
| `QuicError` | Non-exhaustive unified error type covering I/O, TLS, transport, local invariant, and resource-policy errors |
| `CongestionController` | Trait for pluggable congestion control algorithms |

Adding `#[non_exhaustive]` to the existing `QuicError` enum is an intentional
source-level compatibility break for downstream exhaustive matches. The new
`StreamReceiveState` enum is non-exhaustive from its introduction. Consumers
must include a wildcard arm so future transport errors, resource-policy errors,
and receive states can be added without another enum-wide break.
`QuicError::clone` preserves every typed variant. Because `std::io::Error` is
not generally cloneable, an I/O variant reconstructs its native OS error when
available; otherwise it preserves the error kind and rendered diagnostic but
not an opaque custom source value.

## Cargo features

- `test-support` is an unstable opt-in used by sibling-crate lifecycle
  regressions. The deliberately conspicuous `unstable_test_hooks` module is
  exposed only when this feature and the
  `starfish_quic_unstable_test_hooks` compiler cfg are both enabled. Additive
  feature unification alone therefore cannot expose protocol-corruption hooks
  in an ordinary library or application artifact. The compiler cfg is reserved
  for workspace lifecycle-test lanes: setting it without `test-support` is a
  compile-time error, and downstream builds must not set it. The hooks are
  unsupported test APIs and may change without compatibility.

The pre-1.0 `QuicConnection::streams_mut` escape hatch has been removed.
Per-stream `StreamManager::get_mut` access and direct reads and writes of
`StreamState` fields are crate-private. Connection-owned manager mutators for
stream creation/acceptance, peer limit updates, pending `MAX_STREAMS`
consumption, and transport garbage collection are crate-private too. The
read-only `advertised_remote_bidi_stream_limit` accessor (on
`QuicConnection` and per-handle on `QuicEndpoint`) exposes the peer-visible
cumulative remote-bidirectional stream limit — the initial transport
parameter plus MAX_STREAMS updates already taken for sending — as a
constant-time read so higher layers (for example RFC 9218 PRIORITY_UPDATE
validation in `starfish-http`) can range-check peer-referenced stream IDs
without new retained state. Those
changes prevent downstream code from bypassing receive reassembly, final-size,
terminal-notification, and stream-credit bookkeeping. This is an intentional
source-level break; callers should use `open_bidi_stream`, `open_uni_stream`,
`stream_recv`, `cancel_stream`, `abandon_stream`, `abandon_stream_receive`, `stream_send_closed`, `is_stream_active`, and
`is_stream_receive_active` for lifecycle work. `inspect_stream_receive`
provides a publicly nameable, read-only snapshot of the receive state, pending
terminal codes, abnormal-end classification, notification-discard flag and
contiguous application read offset. Send offsets, detailed send state and
final size remain private. Remaining field access is confined to crate-internal
state-machine code and validated transition helpers.

Low-level `stream_send` reports flow-control short writes. Protocol drivers that
need a complete-buffer handoff can use `stream_send_all` on either
`QuicConnection` or `QuicEndpoint`; it flushes and drives transport I/O until
connection- and stream-level credit accepts the complete buffer and requested
FIN, with a 30-second default deadline. Once FIN is queued, later `stream_send`
calls are rejected, including a repeated empty FIN; a failed whole-buffer send
can resume only from its reported unaccepted suffix. `stream_send_all_with_timeout` accepts
an explicit overall `IOTimeout`; a relative duration is captured once rather
than restarted after each partial write, is measured on the monotonic clock,
and expires even while unrelated inbound datagrams keep the driver active.
Passing `None` is deliberately unbounded: the task remains pending until peer
credit arrives, connection lifecycle/idle handling fires, or the transport
driver reports a terminal failure. Terminal reactor shutdown interrupts the
zero-progress backoff (and datagram pacing delays) and returns the typed
`QuicError::ReactorShutdown` (wrapped with accepted prefix progress when
needed) — a local runtime lifecycle event deliberately distinct from
`ConnectionDraining`, so retry and pooling policy classifying by variant
cannot mistake it for a peer-visible transport teardown. Success means the full buffer and requested
FIN are queued; callers still flush or poll/drive the connection to transmit
those queued frames.
An already-expired deadline is rejected before any STREAM bytes or FIN are
queued. Repeated zero-progress waits back off from 1 ms to 64 ms instead of
polling indefinitely at 1 kHz. A failure after accepting a prefix returns
`QuicError::StreamSendIncomplete`, including the accepted byte count and the
underlying transport error, so callers never need to guess whether retrying
the complete buffer would duplicate data.
When a standalone connection's internal timer remains due after maintenance,
`poll_with_timeout` gives the UDP socket a chance to receive. Its retry
delay starts at 1 ms, doubles up to 64 ms and resets on input. An earlier
caller deadline or another protocol timer still takes precedence.
Once polling observes the end of closing or draining, it returns
`QuicError::ConnectionDraining` even if the caller's budget also elapsed.
The closing interval also limits pacing and UDP submission for pending
`CONNECTION_CLOSE` frames, including retransmissions after a receive.
Pacing uses a monotonic wake time and resamples explicit wall deadlines at
most 25 ms apart while waiting. UDP checks both limits at commitment and
keeps both active until cancellation or completion.
Both standalone and endpoint receives use monotonic time for relative waits.
With only an absolute deadline, a socket timeout rechecks the wall clock
and resumes the same wait if the clock moved back.
When an absolute caller deadline competes with a monotonic timer, the
receiver rechecks both clocks at intervals of at most 25 ms while idle.
For long waits, use `IOTimeout::monotonic` to avoid cancelling and rearming
the receive just to sample the wall clock.
An immediate ACK left pending after a limited flush gets a first retry
after 1 ms. Repeated flushes without send progress back off to 64 ms per
connection only while a sendable ACK is due. Earlier maintenance leaves
the first retry intact. A server with no amplification credit waits for input.
The first timer crossed during a flush gets immediate service. When
successive passes would leave less than 1 ms for UDP, the driver gives
the socket a 1 ms receive opportunity within the caller's budget.
If the caller budget expires before a receive starts, even queued input
waits for a new poll or drive with a fresh budget. Standalone and endpoint
drivers timestamp the datagram when the socket receive returns, before
copying or parsing it. A datagram received at or after the idle deadline
cannot restart the connection. Idle expiry
during a receive, pacing or UDP submission returns `ConnectionClosed` with
reason `idle timeout`. The first ACK-eliciting send since the last receive
can restart the idle timer if it was submitted in time, even if its
completion arrives after the original cutoff. If only that cutoff expires
and the send outcome is uncertain, QUIC keeps the packet in flight for
acknowledgement or loss detection. The caller can keep using its remaining
budget.

For cancellation, `QuicConnection::stream_send_all_with_progress` updates
a caller-owned count before yielding. Initialize the count to zero and,
if continuing a cancelled write, submit only the unaccepted suffix.
The same deadline bounds pacing delay, targeted endpoint flushing, and UDP
socket readiness. Stateless replies and a new connection's first handshake
flight use the original endpoint drive deadline. On macOS, UDP sends with a
wall deadline recheck it on socket readiness. Endpoint-wide maintenance
still isolates a failing connection, while target-specific flush/drive APIs return that connection's
original transport error. Unbounded endpoint drives do not impose the bounded
background slice used by focused deadline operations. A failed whole-buffer
send may already have queued a reported prefix; callers can inspect
`stream_send_progress()` and must not blindly retry the complete buffer.
Terminal shutdown also interrupts an already-parked pacing delay and permits
one immediate best-effort datagram send so a graceful close is not stranded
behind a timer that owner drain intentionally cancels.
The corresponding lifecycle APIs are `QuicConnection::{cancel_stream,
abandon_stream, abandon_stream_receive, stream_send_closed, has_pending_stream_data,
drain_retired_stream_errors, is_stream_active,
is_stream_receive_active, abandon}` and
`QuicEndpoint::{connection_state, cancel_stream, abandon_stream, abandon_stream_receive, stream_send_closed, has_queued_stream_data, queued_stream_ids, incoming_bidi_stream_ids,
drain_retired_stream_errors, is_stream_active, is_stream_receive_active,
abandon_connection}`. `abandon_stream_receive` drops receive notifications and sends
STOP_SENDING when needed, preserving queued outgoing data and FIN. `stream_send_closed`
reports whether further writes are closed, including a queued FIN awaiting ACK, reset,
existing receive-only streams, and retired streams. After a flush,
`has_pending_stream_data(id)` reports whether STREAM data or FIN for that
stream remains queued on any path. It excludes packets already in flight.
When migrating from receive-driven credit updates, make sure each consumer
reads or abandons idle streams. Polling alone no longer releases their
credit. Unread STREAM data occupies both receive windows. The defaults
cover 100 bidirectional streams from each side and 100 incoming
unidirectional streams.

| Receiver | Per stream | Per connection |
| --- | ---: | ---: |
| Server (listener or endpoint) | 16 KiB | 4,800 KiB |
| Client | 256 KiB | 75 MiB |

On Windows, QUIC requests a 256 KiB UDP receive queue at bind time when
`SO_RCVBUF` is smaller. A host starting at 64 KiB can therefore grant
192 KiB more capacity per client socket or bound server socket. The listener
or endpoint shares that queue across its connections. The OS can cap or
refuse the request. QUIC continues with the available capacity and leaves
larger queues and other platforms' defaults alone. Set `STARFISH_QUIC_TRACE=1`
to see the requested byte count and the smaller grant or socket option
error at bind time. Cloning a handle does not repeat the request. The
advertised windows above are independent of this setting.

If a constrained host still drops bursts, compare smaller stream windows
under representative load. They limit each stream's burst at the cost of
more frequent credit updates and lower throughput on long paths.

The server default limits a single sustained upload or CONNECT tunnel to
roughly 16 KiB per round trip, about 160 KiB/s at 100 ms RTT. Batching,
congestion and slow reads can reduce that rate. For upload-heavy services,
set `QuicServerConfig::initial_max_stream_data` above the target bytes per
second times RTT in seconds. Allow room for batched credit updates and
raise `initial_max_data` to cover concurrent readers and control traffic.
For example, 256 KiB per stream across all 300 slots requires 75 MiB per
connection.

At 1,024 connections the default endpoint advertises 4,800 MiB of aggregate
credit. Even before acceptance, 100 readable peer requests can hold 1,600 KiB
per connection, or 1,600 MiB across that endpoint. Windows bound outstanding
offsets without preallocating buffers.
Allow extra memory for buffer capacity and reassembly metadata when setting
`max_connections`. STREAM reassembly holds at most 1,024 disjoint unread
ranges per stream and 16,384 across a connection. A new range beyond either
limit closes the connection with `INTERNAL_ERROR` if the data fits within
the advertised credit. A byte limit violation takes precedence and closes
with `FLOW_CONTROL_ERROR`. Retransmissions and data
that join existing ranges still fit at the limit.

Existing `QuicServerConfig` struct literals need the two new fields.
Use `QuicServerConfig::new` to inherit the defaults.
Set `initial_max_data` and `initial_max_stream_data` in `QuicServerConfig`
or `QuicClientConfig` before binding or connecting. Both are positive byte
counts up to `MAX_VARINT`. Larger windows leave the range limits unchanged.
Heavy reordering can therefore exhaust range storage before the byte limit.
Smaller windows require more frequent feedback on sustained uploads.
An aggregate limit below the sum of all receive windows lets unread streams
stall other traffic, including HTTP/3 control streams. When lowering server
limits, including when migrating to the smaller server defaults, disable
0-RTT for clients resuming under larger limits. After
early-data rejection, the client checks all reserved stream offsets and
stream counts against the negotiated limits, including queued writes.
If the reservations no longer fit, it closes locally with `INTERNAL_ERROR`
before replay. This can happen on the first reconnect after a server
upgrade. The client caches the new limits before closing. Start a fresh
connection and retry only operations whose application semantics allow it.
If the server accepted early data and its limits cannot cover the reserved
writes, the client closes with `PROTOCOL_VIOLATION`.

`QuicConnection::initial_receive_windows()` returns the local starting
limits for the connection and an incoming unidirectional stream, in bytes.
Protocols can check these limits before opening their control streams.
Starfish HTTP/3 requires at least 17 bytes in total and 15 per stream.

A receive snapshot's `read_offset()` lets a parser detect intervening raw reads.
`QuicConnection::accept_incoming_bidi()` finds one readable peer stream
or unread terminal event. The public iterator is available on the shared
endpoint as `QuicEndpoint::incoming_bidi_stream_ids(handle)` so dispatchers
can skip already assigned streams without consuming their data.
A fragment beyond a gap becomes readable only when
data reaches the current read offset. For preface deadlines, use
`QuicConnection::incoming_stream_gaps()` or
`QuicEndpoint::incoming_stream_gaps(handle)`. Check `InitialStreamGap::elapsed()`
before the first read. Each snapshot measures time spent driving the
transport. Time between drives is excluded. All connections on an endpoint
share a clock that advances once per socket receive. Refresh the snapshot
after each drive and arm timers only for `Waiting` entries. Even an empty
non-FIN STREAM starts the timer. Byte zero or an empty FIN ends the wait
and leaves a `Resolved` duration until the first read, reset or abandonment.
The application chooses the deadline and cleanup policy. The crate exports `MAX_VARINT`
for validating the 62-bit application error codes. Ordinary cancellation
preserves one typed terminal receive notification; explicit abandonment is for
higher layers that have discarded all stream state and suppresses current and
future receive notifications so they cannot exhaust the bounded retirement
history. Once peer FIN or RESET_STREAM supplies the final size, an abandoned
receive side is eligible for GC and peer stream-credit replenishment once an
independent send half is also terminal, without entering the
retired-notification history. `abandon_stream` returns `true` when it changes
receive state or notification policy, discards a retained notification for an
already-retired stream, or queues new send-side reset work; it can therefore
return `true` without retaining a local cancellation notice. It returns `false`
for an already-retired stream without a retained notice, or when no new
abandonment state, policy, or wire work is needed. Endpoint drivers can use
`drive_with_timeout`, `drive_connection_with_timeout`, and
`flush_connection_with_timeout` to keep shared-driver work bounded and preserve
the focused connection's error. A bounded drive spends that same budget on
unrelated flushes, with a separate 1 ms monotonic cap per background flush.
An absolute caller deadline remains in effect throughout each slice.
When the focused connection's closing or draining period
expires during maintenance, the focused drive returns `ConnectionDraining`
before waiting for more input. If expiry occurs during a receive, the
driver finishes routing the datagram before reporting the terminal error.
If the selected connection reaches its idle deadline by the time the
socket receive returns,
the endpoint removes it and returns `ConnectionClosed` with reason
`idle timeout`, even if the caller deadline has also passed.

`drive_with_timeout` can return `Ok(false)` after consuming a datagram
when the deadline expires while preparing or sending Version Negotiation,
Retry or a stateless reset. A later drive waits for new input in that case.

For idle backoff, use
`drive_connection_with_timeout_progress` to check whether the selected
connection's receive clock advanced during a drive. Traffic for other
connections leaves this clock unchanged. `close_with_timeout` and
`close_connection_with_timeout` similarly bound pacing and socket readiness
while sending `CONNECTION_CLOSE`; endpoint-managed close failures remove only
the affected handle.

Application-stream cancellation queues both `STOP_SENDING` and `RESET_STREAM`,
suppresses obsolete stream retransmission, and preserves peer final-size
validation until stream closure. A canceled receive side remains
minimal live state until the peer supplies FIN or RESET_STREAM, or the connection
closes; at most 1024 such unresolved local cancellations are permitted at once.
An additional cancellation at that bound returns the typed
`QuicError::CancelledReceiveCapacityExhausted` error without mutating the stream.
An explicit `abandon_stream` request at that bound returns the same typed error
without mutating the stream or connection, leaving the caller to retry, close,
or abandon the entire connection rather than letting peer timing alone choose
connection teardown. Repeating per-stream abandonment cannot release a slot:
RFC 9000 final-size validation remains mandatory until peer FIN/RESET_STREAM or
connection teardown.
Bytes accepted only to validate a canceled stream's final size count against
the existing connection and stream limits. They earn connection-level
`MAX_DATA` credit so traffic discarded on one canceled stream cannot exhaust
the connection window for unrelated streams, but they do not earn new
per-stream `MAX_STREAM_DATA` credit.
The first receive attempt after a live local receive cancellation returns the
typed `QuicError::StreamCancelled(code)`; subsequent reads return `(0, false)`.
Low-level callers use `is_stream_receive_active` to distinguish that terminal
sentinel from backpressure even while a bidirectional send half remains live;
live or GC-retired one-shot terminal notifications keep the predicate true
until consumed. FIN is consumed by `stream_recv` before the predicate becomes
false; later reads may still return its idempotent `(0, true)` sentinel.
Send-only streams have no receive half and return false, as do unknown stream
IDs. `QuicStream` and transport GC classify a notification-free `DataRead`
result as clean EOF only when final size is known, the receive offset reached
it, and no buffered data remains. Reset receive states are always cached as
abnormal even on defensive recovery paths. An internally inconsistent terminal notification on a
non-terminal receive state or an impossible `ResetRecvd` state with no retained
notice leaves the stream untouched and closes the connection through a
peer-visible transport `CONNECTION_CLOSE` with an internal error, returning the
distinct local `QuicError::InternalInvariant` classification so higher layers
need not infer invariant teardown from a shared transport code. Callers can use
`QuicError::is_internal_invariant_failure()` to classify that condition,
including when it is wrapped by partial-send progress, without matching the
error's structural representation.
Because reset and cancellation notifications are exactly-once, `QuicStream`
should remain the receive event's sole consumer when callers need the precise
terminal code. An observed notice is latched on that adapter value, so later
reads repeat the same `io::ErrorKind::ConnectionReset` and message. If another
consumer takes the notice or the adapter is reconstructed, the adapter consults
the connection's terminal classification. Live resets and recently GC-retired
resets still produce `ConnectionReset`, while a validated live or recently
GC-retired clean FIN remains `Ok(0)`. Transport GC retains one keyed bounded
history with independent clean and abnormal quotas plus per-class FIFO eviction
indexes: the clean path keeps 256 recent IDs, while the higher-value abnormal
path keeps 1024, and each evicts its oldest entry in amortized constant time.
Evicting old clean evidence is conservative (`UnexpectedEof`), so the smaller
clean quota reduces steady per-connection metadata without weakening the reset
classification window. Together with the separate 1024-entry peer-reset and
1024-entry local-cancellation notification quotas, one connection can retain at
most 3328 keyed retirement records plus 1280 FIFO index entries. At the default
1024-connection endpoint cap, the structural upper bound is therefore 3,407,872
keyed records plus 1,310,720 FIFO entries; deployments should lower connection
or stream-history limits when that worst-case peer-driven churn is unsuitable.
On defensive FIFO/count divergence, the keyed map remains
authoritative: transport rebuilds that class's FIFO/count metadata and retries
oldest eviction. Only a second post-rebuild miss omits the new classification,
so a later reconstructed adapter uses the conservative `UnexpectedEof` fallback.
In ordinary operation, concurrent stream churn does not age a valid EOF out sooner than reset
evidence and clean churn cannot evict recent reset classifications. Any outcome
that ages out fails closed with
`UnexpectedEof`; an existing
`QuicStream` value still latches its exact error text or EOF so repeated reads
remain stable.
Receive reassembly discards retransmitted byte ranges below `recv_offset`, so a
duplicate STREAM frame cannot recreate already-consumed data or invalidate that
clean-FIN proof while an independent send half keeps the stream live.
Connection teardown and fatal connection-drive failures are latched
independently on the adapter's read and write paths as
`io::ErrorKind::ConnectionAborted`; fatal drive failures enter peer-visible
transport closing when packet-protection keys exist and fall back to local
abandonment otherwise, so a reconstructed adapter cannot resume the
connection. `TimedOut`, `WouldBlock`, and `Interrupted` host readiness results
do not terminalize a directly driven `QuicStream` and preserve their underlying
kind. Other host-I/O failures preserve their kind and consume a three-strike
unmanaged-adapter budget; an intervening successful datagram send resets the
streak, while exhaustion locally abandons the connection without blaming the peer.
Inbound provenance is preserved as well: a malformed packet is wrapped as
`QuicError::UnauthenticatedDatagram`, making it a recoverable one-shot `Other`
error without classifying identically shaped local packet-construction failures
as retryable. A shared
`QuicEndpoint` instead discards that untrusted routed input without removing
the selected connection or surfacing it to the focused owner, then still
flushes output queued by an earlier authenticated packet in the same coalesced
datagram. Deterministic
local packet-construction failures remove the selected handle, repeated
non-readiness host-I/O failures without a successful datagram send are retained
for only a configurable finite per-handle budget, and authenticated protocol
violations first credit the attributable datagram to an unvalidated path's
anti-amplification allowance, then enter `Closing` and attempt to flush the
exact transport close before normal endpoint retirement.
`TimedOut`, `WouldBlock`, and `Interrupted` socket-readiness failures and the
typed caller-requested deadline sentinel do not erase or consume that failure
streak; successful no-op flushes do not reset it, while an actual datagram send
does. Every managed flush reconciles connection-ID routing and accept readiness
before it returns, including retained failures and deadlines that were already
expired before socket work began.
`QuicError::is_transient_host_io_drive_error()` is the public authoritative
classifier for those host-readiness kinds, including an I/O cause wrapped by
`StreamSendIncomplete`; higher protocol layers should delegate to it rather
than duplicate the kind table.
An established handle remains accept-ready only while its connection is
`Connected`; entering `Closing`, `Draining`, or `Closed` before `accept()`
removes it from the established queue so a new owner cannot acquire a terminal
connection. After `accept()` returns a handle, its announcement marker remains
until connection removal, so later successful flushes cannot return that same
handle to a second owner.
Cloned native errors replay from their OS code, the private requested-deadline
sentinel preserves its retry classification, and other contextual errors replay
their captured kind and diagnostic. Other non-notification stream-operation
failures remain `io::ErrorKind::Other`. Empty adapter reads and writes remain no-op `Ok(0)`
results; an empty read neither consumes buffered bytes nor observes a pending or
latched terminal error. Non-empty writes, flushes, and closes repeat a latched
terminal write error. A non-empty write gives accepted bytes one best-effort
connection drive. Non-terminal readiness failures preserve the accepted count
and are retained for the next non-empty write, flush, or close only while that
stream still has queued STREAM data, so already-queued bytes cannot be blindly
retried. A readiness error observed after the drive has already drained those
frames is not carried forward as a stale error. Fatal protocol/connection failure
enters peer-visible `Closing` when packet-protection keys permit a close frame,
falling back to local abandonment otherwise, and latches `ConnectionAborted`; the accepting call
still returns its byte count; the next operation reports the sticky failure.
After any accepted write, callers must use a later non-empty write, flush, or
close as the observation point before treating the prefix as delivered;
dropping the adapter immediately after `Ok(n)` deliberately gives up that
failure signal.
Flush first attempts to transmit bytes retained after a retryable failure. A
successful drive that leaves no queued STREAM frames clears the older
readiness diagnostic, including one recorded after those frames had already
drained; a malformed-datagram diagnostic remains observable once, and a failed
drive reports its current error.
Non-terminal readiness I/O reported by a write or close is reported once with its original
kind, after which the adapter can resume; a fatal drive error is sticky and
leaves the connection closing or closed. `close` queues and drives FIN before returning an older
one-shot error. If FIN submission or its drive fails, that current failure is returned
and the older diagnostic remains pending until a later successful drive. This prevents
deferred errors from stranding or repeatedly resubmitting the send half. Successful close completion is latched on
the adapter, making later closes immediate no-ops. A reconstructed adapter
treats a send half already retired by transport GC as closed, making `close`
idempotent without trying to recreate its FIN. Terminal connection state
maps to a sticky `ConnectionAborted` result.
Set `STARFISH_QUIC_TRACE` to emit local diagnostics for packet drops and
connection-terminal transport invariant failures; those callers receive
`QuicError::InternalInvariant`, while peer-visible close reasons remain empty so
internal stream identifiers are not disclosed on the wire.
If a peer `RESET_STREAM` is already known, or arrives while a cancellation of a
live receive side is still unread, its typed `QuicError::StreamReset(code)`
supersedes the local notification and remains observable exactly once through
stream GC. A receive side whose data had already completed remains in
`DataRecvd`/`DataRead`; a later reset does not replace a local cancellation
installed on that completed-data side. After the application observes or
explicitly discards a terminal notice, a later reset still resolves final-size
accounting but does not create a second notice.
Once both halves are terminal, ordinary streams are retired without a lifetime
connection cap. RFC 9000 permits frames for an already-closed stream to be
ignored, so their final sizes do not need permanent history. Only unread typed
reset/cancellation notifications are retained after retirement. Peer-reset and
local-cancellation histories each have an independent 1024-entry bound. When
one class is full, additional terminal streams carrying that error class remain
live until their notifications are read;
ordinary terminal streams still retire and peer stream credit continues to be
replenished. Standalone polling advertises newly available stream slots before
waiting for another datagram. New local bidirectional streams fail with
`QuicError::RetiredReceiveCancellationCapacityExhausted` or
`QuicError::RetiredReceiveResetCapacityExhausted` while all 1024 slots in the
corresponding history remain occupied. This prevents a peer from turning each
replacement stream into another reset-bearing live stream after the compact
history fills. Applications should drain terminal errors by
stream ID with `stream_recv`, use `drain_retired_stream_errors` after losing
those IDs, or explicitly abandon higher-layer streams they will never read.
Applications that do not retain every remote-initiated bidirectional stream
should still call `drain_retired_stream_errors` periodically to release the
separate peer-reset history and permit those terminal stream states to retire.

## Dependencies

```toml
[dependencies]
ring = "0.17"
rustls = { version = "0.23", features = ["ring"] }
starfish-reactor = "0.1"
rand = "0.9"
```

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-reactor` | Async I/O reactor providing `UdpSocket` |
| `starfish-tls` | TLS/SSL support (shares `rustls` dependency) |
| `starfish-http` | HTTP/3 client and server built on this crate |
