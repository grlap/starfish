# starfish-quic — Design

**Status:** IMPLEMENTED
**Crate:** starfish-quic
**Key files:** `src/connection.rs`, `src/deadline.rs`, `src/stream.rs`, `src/stream_send.rs`, `src/packet/`, `src/frame/`, `src/transport/`, `src/recovery/`, `src/crypto/`, `src/server.rs`

> Crate-level design rationale (RFC 9000/9001/9002). Cross-crate view:
> [docs/DESIGN.md](../../docs/DESIGN.md). Verification: [VERIFICATION.md](VERIFICATION.md).

## 1. Shape: a poll-driven state machine, not a task runtime

The central design decision: **library code never spawns tasks and never constructs a
reactor.** `QuicConnection` is a state machine the caller drives; scheduling belongs to the
caller. The crate consumes starfish-reactor at exactly three points — `UdpSocket` (+ ECN
codepoints), `IOTimeout`, and `cooperative_sleep` — and uses no epoch guards anywhere. This
keeps the transport testable without a runtime and portable across schedulers.

Public surface is deliberately narrow (`lib.rs` re-exports; all modules `pub(crate)`):
`QuicConnection`, `QuicStream`, `QuicClient`, `QuicListener`/`QuicEndpoint`, error types,
`StreamId`, and the varint codec (`decode_varint`/`encode_varint` — reused by starfish-http).
One deliberate exception is configuration-dependent: `unstable_test_hooks` is
public only when both the `test-support` Cargo feature and the private
`starfish_quic_unstable_test_hooks` compiler cfg are present. This two-key test
surface manufactures invalid state for workspace lifecycle regressions and is
not a supported downstream API; neither key may be collapsed into the other.
`stream_send` exposes ordinary flow-control short writes; the connection and endpoint
`stream_send_all` helpers flush and drive I/O until a protocol frame buffer and its FIN have been
accepted in full. The convenience call uses a 30-second overall deadline;
`stream_send_all_with_timeout` accepts an explicit deadline, captures a relative budget once on
the monotonic clock, and expires it even if unrelated inbound datagrams keep the driver active.
An explicit `None` has no operation deadline and therefore depends on peer credit or terminal
connection/driver failure for liveness. Terminal reactor shutdown interrupts a zero-progress
retry and surfaces `ReactorShutdown`, preserving any accepted-prefix count. Whole-buffer
success means the complete payload and FIN
are queued in transport; it does not replace the caller's final flush/poll/drive.
Expiry is checked before every mutating STREAM/FIN handoff. After a zero-byte
write, an advance of the focused connection's authenticated receive time allows
an immediate retry under the same deadline. Other idle turns use bounded
exponential backoff, including packets received in the same clock tick.
Failure after partial acceptance returns
`QuicError::StreamSendIncomplete` with the accepted prefix length and underlying cause.
The standalone `stream_send_all_with_progress` records the same count in
caller-owned storage at each synchronous write. An owner whose future is
cancelled can then distinguish an untouched stream from a partial message.
`QuicError` is cloneable for owner-local sticky failure publication: typed
variants are preserved exactly, while an opaque `std::io::Error` source is
reconstructed from its OS code or from its kind plus rendered diagnostic.
On probe timeout, the active path sends queued STREAM or CRYPTO data from the
selected packet-number space, or repeats an outstanding range when the queue
has none. A PING can probe an empty flight or fit a smaller amplification
allowance. An ACK for either copy still tracked in flight satisfies the range.
Loss requeues the range when its last copy leaves flight. A late ACK for a copy
already declared lost can therefore result in a redundant retransmission.
Cancellation during pacing or kqueue write readiness and definitive local UDP
refusals keep unsent work available for retry on a live connection. The
backend samples the send time at the final deadline check. It publishes
that time only when sendmsg succeeds on macOS, the SQE enters the Linux
submission ring, or Winsock accepts the overlapped send.
An uncertain completion spends the path's amplification and pacing budgets.
It updates the keepalive clock and starts a new idle period for the first
ACK-eliciting send since the last receive. The endpoint's host-error streak
requires a confirmed successful send to clear. On the active path the
original packet number and congestion-controlled bytes enter ordinary ACK and
loss recovery, including PTO copies and path-MTU probes. Once a submission is
recorded, the sender refunds a kernel-confirmed cancellation of the send operation,
EMSGSIZE, InvalidInput, WouldBlock, AddrNotAvailable
and PermissionDenied. Other completion errors, including unreachable destinations,
conservatively retain the charge even when the peer receives no datagram.

An unpadded ACK-only datagram bypasses the data pacer. When the congestion
window cannot admit a full datagram, a due ACK can travel separately so peers
sending bulk data can acknowledge each other. On the active path a late wakeup earns pacing credit at the current congestion-window/RTT rate,
capped at the smaller of one quarter of the window and eight path-sized
datagrams. Each successful paced send spends credit according to its wire
size. Candidate-path validation retains its separate initial-rate schedule. An
unanswered PATH_CHALLENGE expires after three times the larger of the active and
initial candidate PTOs (RFC 9000 §8.2.4). Expiry frees the validation slot and
bounds pacing and UDP submission during a flush, and discards an unsent challenge
while preserving the active path and all charged
amplification bytes.
QUIC passes its captured deadline through to UDP. A live connection also
caps pacing and UDP submission at its idle deadline. Closing and draining
use the closing interval instead. The backend checks both limits before
commitment and the reactor uses them for cancellation. On completion the
sender accounts for any committed datagram before checking idle expiry,
since that send may have restarted the timer. A definite local refusal
clears the submission receipt. If a receipt remains and only the internal
cutoff has elapsed, a timed-out completion leaves the packet in flight
without counting a confirmed send. Terminal connection expiry takes
precedence, and a concurrent caller timeout still reaches the caller.

The endpoint hands that deadline directly to the new connection's first
flush. Retry, Version Negotiation and stateless reset sends preserve the
clock and start time across UDP preparation. On macOS the reactor keeps
an absolute send deadline in its wall timer index and checks it again at
write readiness before calling the socket. Expiry before submission has
the same bounded drive outcome as expiry during the wait. For a stateless
reply, both return `Ok(false)` even though the socket already consumed
the triggering datagram. Unrelated I/O timeouts remain errors.
An expired wait can return before yielding to the reactor. Standalone and
endpoint polls apply a 1 to 64 ms backoff to timers that were already
due at the last maintenance pass. The first timer crossed during a flush
wakes the driver immediately. For consecutive waits below 1 ms, both
drivers give UDP a 1 ms receive opportunity before more maintenance.
The caller can still cut the wait short. Both drivers check idle expiry
before processing a received datagram, so even an authenticated packet
cannot revive an expired connection. A receive that has yet to start when
the caller budget expires leaves the datagram in the socket queue. Timer
maintenance reports idle expiry as `ConnectionClosed` with reason
`idle timeout` even when the caller timeout fires on the same turn.
Receiving a datagram resets both limits. An ACK already due when maintenance
began gets a first 1 ms retry independent of other connections if a limited
flush leaves it pending. This includes delayed ACKs whose timer expired.
A flush increases
backoff only if no send succeeded and a sendable ACK remains due. Work
before a delayed ACK's deadline does not count as a retry. Successive
retries double to 64 ms. A received packet resets that
connection's ACK delay. A server with no amplification credit suppresses
ACK wakeups until it receives more data. If a flush
stops before reaching a later packet number space, its queued ACK is
regenerated immediately from the latest receive ranges on the next
attempt. Only ACKs that were already due reached the frame queue, so
regeneration must not start a new delayed ACK interval.
A space visited but skipped for missing send keys keeps its queued ACK.
Both paths keep internal and relative waits on the monotonic clock.
An absolute wait without a protocol timer retains the caller's wall
deadline. A kqueue interval can expire before that deadline after a
backward clock step. The receiver then rearms the original deadline
without running maintenance or increasing backoff.
When an explicit wall deadline competes with an internal timer, each
UDP wait uses the shorter remaining interval, capped at 25 ms on the
monotonic clock. After a timeout the receiver resamples both clocks.
If neither deadline has elapsed, it continues receiving without running
maintenance or increasing backoff. The caller wins ties when choosing
the wakeup. Once timer maintenance has moved a closing or draining
connection to `Closed`, the terminal state takes precedence over a
retryable timeout. Both drivers check the close timer before a pending
close send and after its completion. The closing interval caps pacing
and UDP waits, so receiving a datagram cannot revive an expired close.
The pacer sleeps until the earliest monotonic instant. An absolute caller
adds a wall-clock check at least every 25 ms during pacing. A tracked
datagram carries the original caller deadline and close instant into
backend commitment and completion tracking. Expiry of the close interval
returns `ConnectionDraining` even without a caller timeout. Endpoint
maintenance preserves that result for the selected handle while retiring
other expired handles without surfacing their errors to the caller.
The driver rechecks the selected close and idle deadlines after background
flushes and on return from routing. Both drivers use the timestamp captured
by `ReceiveWait` when the UDP receive returns, before gap accounting, copying
or routing. Authenticated packets in a coalesced datagram share that timestamp
for idle renewal and ACK timing.
If the idle deadline had already passed at receipt, the endpoint retires
the handle before flushing and reports `ConnectionClosed` to its owner,
even if the caller budget has also elapsed. An unrelated datagram already read from the
shared socket is processed before the terminal error is returned.
Cancellation still waits for backend completion
before the next slice can begin.

Pacing sleeps, endpoint flushes and UDP waits share the caller's budget.
Terminal shutdown wakes a parked pacing delay once for a best-effort close.
The endpoint services the focused connection first and preserves its error.
During a bounded drive, each unrelated flush in maintenance or routing also
has a 1 ms monotonic limit. Time spent on those flushes can exhaust the
focused caller's budget. `SendDeadline` keeps the caller's original clock
through pacing and UDP commitment. The earliest of the slice, connection
and path validation cutoffs limits the same send. Unrelated failures stay
local to their handles. Unbounded drives impose no background slice.
Failure can follow an unreported accepted prefix, so callers abandon the stream rather than retry
the complete buffer.

## 2. Layering

| layer | contents |
|---|---|
| `packet/` | header parse (long/short), per-type field parsers (Initial/Handshake/0-RTT/Retry/1-RTT/VN), varints, truncated packet numbers, transport parameters, Retry integrity + stateless tokens |
| `frame/` | the complete RFC 9000 §19 frame set (one `enum Frame`), with `is_ack_eliciting`/`is_retransmittable` classification |
| `crypto/` | Initial-key derivation (HKDF from the client's first DCID), rustls `quic::Keys` for Handshake/1-RTT, AEAD (header-through-PN as AAD), sample-based header protection |
| `transport/` | CID issuance/retirement state, two-level (connection+stream) flow control, stream lifecycle |
| `recovery/` | packet- and time-threshold loss detection, PTO, persistent congestion (tracking send times *across* ACK rounds), `CongestionController` trait with NewReno and CUBIC |
| `connection.rs` | the composition: datagram loop (coalescing, stateless-reset sniffing), RFC 9000 Table 3 packet-type→frame policy, handshake orchestration, path validation/migration, PMTU probing, key update, idle timeout |
| `server.rs` | endpoint: parse-before-route of Initials, authentication-aware routed-error handling (discard untrusted malformed suffixes while flushing output queued by earlier authenticated coalesced packets; construct opt-in discard diagnostics lazily; credit attributable bytes before flushing the exact close for authenticated violations), origin-aware local drive failures, configurable bounded repeated host-I/O retention, one-shot Connected-handle announcement plus accept-readiness revocation when a queued connection leaves `Connected`, Retry/token address validation, connection cap (silently drop Initials at cap — refused clients cost no server state) |

State machines: connection `Initial → Handshake → Connected → Closing|Draining → Closed`
(RFC 9000 App. A); per-stream **independent** send and recv machines (RFC 9000 §3).
Fresh peer resets enter `Reset Recvd` while their notification remains
observable. A reset that supersedes an unread cancellation of a live receive
side keeps the already-terminal `ResetRead` state and replaces only the pending
application code; receive liveness remains true until that code is consumed.
Completed-data `DataRecvd`/`DataRead` sides ignore a later reset after final-size
validation, so a local notice installed there is not superseded. Public
abandonment has likewise already moved the receive side to `ResetRead`; a peer
FIN or reset normally supplies only the final size that makes it collectable.
An internally inconsistent discarded `ResetRecvd` state is recovered directly
to `ResetRead` because the intermediate state is application bookkeeping, while
final-size and flow-control validation remain unchanged.
The pre-1.0 `streams_mut` escape hatch has been removed. `StreamManager::get_mut`,
direct `StreamState` field access, and
connection-owned manager mutators for stream creation, peer limit updates,
pending `MAX_STREAMS` consumption, and transport GC are crate-private. The
receive snapshot exposes the contiguous application read offset through
`read_offset()`. Detailed send state, send offsets and final size remain private.
`QuicConnection::inspect_stream_receive` returns a publicly nameable snapshot
for diagnostic observation, while crate-internal state-machine code and
validated `StreamState` transition helpers own receive reassembly, final-size,
and terminal-notification mutation.
Flow control charges increases in the highest received offset at both
levels, including gaps. Readiness requires contiguous data or a terminal
event. Owners can inspect `incoming_stream_gaps` separately to time out peer
streams still waiting for byte zero. The first explicit STREAM fixes the
start on a transport clock, even with no payload and no FIN. A standalone
connection counts socket waits and pending sends. Endpoint connections share
one clock. Each socket receive advances it once before routing the datagram
or returning a timeout, independent of the number of connections. Between calls the application
may leave datagrams queued in the OS. Since QUIC cannot infer their arrival
times, these pauses consume no gap budget. Opening a higher ID implicitly
does not start timers on lower IDs. An empty FIN is a terminal event.
Arrival of byte zero or an empty FIN freezes the elapsed duration for owner
inspection. Duplicates leave this value intact. After consumption the reader
owns any remaining reassembly deadlines.
Reads release a contiguous prefix. Reset and local
abandonment release the remaining charged offsets once, including any increase
to the final size. Each new limit is bounded by released bytes plus the
initial window. BLOCKED hints can expedite an update within that bound.
Both defaults budget a window for each of 100 peer-initiated bidirectional
streams, 100 locally initiated bidirectional streams and 100 incoming
unidirectional streams. Clients allow 256 KiB each (75 MiB total). Servers
allow 16 KiB each (4,800 KiB total) because one endpoint admits up to
1,024 connections. This bounds the endpoint's aggregate receive credit at
4,800 MiB by default. The 100 peer request slots can retain 1,600 KiB per
connection before acceptance, leaving 3,200 KiB for the other streams.
Compared with granting the client window on both sides, the server needs
more frequent credit updates and can limit upload throughput on long paths.
An actively read stream can replenish roughly one window per round trip.
At 100 ms RTT the 16 KiB window therefore caps a sustained upload at about
160 KiB/s, even before allowing for batching or congestion. An upload-heavy
server should provision more than its bandwidth-delay product per stream
and increase aggregate credit for concurrent readers.
Reducing both windows in proportion keeps room for active streams and
control traffic alongside unread requests. Credit is a bound
on outstanding offsets and does not preallocate payload buffers. A peer
allowing more local streams can still expose the aggregate limit if the
application opens extra readers and leaves them idle.

Each STREAM receive buffer uses a `BTreeMap` keyed by the start of a
contiguous unread range. Insertion looks up the predecessor and visits
only touching successors. Existing bytes win on overlap. Joining the
smaller deque into the larger avoids repeatedly copying a growing suffix
on reverse delivery. Partial reads drain the front and shrink long-lived
short tails. With disjoint, non-adjacent ranges, a single range covering
the unread suffix proves completion once the final size is known.

The local metadata budget admits 1,024 live ranges per stream and 16,384
per connection regardless of the configured windows. Larger windows and
reordering can exhaust range slots while byte credit remains available.
Only a new disjoint range needs space. Admission counts
live ranges across streams when the aggregate cap could bind. Reads,
resets, abandonment and retirement therefore free space immediately.
A frame exceeding either byte limit triggers `FLOW_CONTROL_ERROR` even if
range storage is full. Within the advertised limits, exhausting range storage
starts a transport close with `INTERNAL_ERROR` before committing credit or FIN.

The client, listener and endpoint validate both configured receive windows
before binding. The same local transport parameters supply the TLS handshake,
the connection receive limit and all three stream receive limits. Each read or
discard replenishes credit against the corresponding configured window.
Send limits come from the peer independently. Lowering only the aggregate
window trades concurrent progress for a tighter bound on unread offsets.

The UDP receive queue holds datagrams until the reactor reads them. On
Windows a 64 KiB queue can fill during a single 256 KiB transfer, causing
loss, congestion recovery and long pacing waits. At bind time QUIC asks for
256 KiB when the current queue is smaller. This was the smallest tested
capacity that avoided those losses across both bulk directions on the
Windows loopback host. A 512 KiB setting would double the requested socket
capacity. Reducing stream credit instead would constrain remote transfers
and would still allow multiple streams to fill the shared queue.

The request applies once per client, listener or endpoint socket, before
cloning. Its size is independent of stream credit and connection count.
Socket option errors and OS caps leave the bound socket usable. With
`STARFISH_QUIC_TRACE` enabled, a shortfall produces one diagnostic at bind
time. Other platforms keep their existing settings.

The Windows IPv4 loopback comparison used one reactor, one warm connection
and 256 KiB of QUIC stream credit. A build based on `cbe3ac1` varied only
the receiving socket's `SO_RCVBUF`. Each row shows medians from four runs
of 128 transfers of 256 KiB after four warmups per run.

| Receive queue | GET MiB/s | GET p95 (ms) | POST MiB/s | POST p95 (ms) |
|---|---:|---:|---:|---:|
| 64 KiB | 3.64 | 135.79 | 5.18 | 81.35 |
| 256 KiB | 114.34 | 3.86 | 102.13 | 4.00 |
| 512 KiB | 133.63 | 4.87 | 149.74 | 4.85 |

These results describe one host. The middle setting brought both p95
latencies down to about 4 ms with half the requested capacity of 512 KiB.

To repeat the [HTTP/3 bulk workloads](../../starfish-http/docs/benchmarks.md#workloads)
on Windows, run these commands from the workspace root.

```sh
cargo bench -p starfish-http --bench h3 -- --profile download --requests 128 --warmup 4 --bytes 262144 --client-window 262144
cargo bench -p starfish-http --bench h3 -- --profile upload --requests 128 --warmup 4 --bytes 262144 --server-window 262144
```

The window flags fix QUIC stream credit. To reproduce the table's control
runs (`w-6330721b18dc`), use a separate build of `cbe3ac1` with a socket
option change immediately after bind. Vary only the receiver's `SO_RCVBUF`
(client for download, server for upload). Start with the host default
(64 KiB here), then request 256 and 512 KiB, reversing the order on
alternate runs. Check the OS readback and leave both send buffers unchanged.
The same commands on the current build exercise the 256 KiB policy on
both sockets, as measured separately in `w-fa200c469db5`.

A client reserves credit when accepting a write, including its unsent
suffix and any bytes in flight. Installing the final transport parameters
rechecks these reservations before replaying rejected 0-RTT frames. A
reduction that leaves a stream count, stream offset or total above the new
limit starts a local `INTERNAL_ERROR` close and clears both transmission
queues. If the reservations fit, replay uses the original offsets once.
If the server accepts early data with insufficient credit for the reserved
writes, the client reports `PROTOCOL_VIOLATION` instead. In both cases the
client caches the final parameters for future connections.

An update normally batches half a window of releases. It can go earlier
when the released bytes cover the remaining credit, or when the remaining
credit is at most one eighth of the window (capped at 64 KiB). Both levels
can therefore reopen before exact exhaustion without relying on BLOCKED.

Canceled bidirectional streams retain minimal live receive accounting until the peer
supplies a final size or the connection closes; at most 1024 locally canceled
receive sides may await that peer value at once. Explicit abandonment at that
bound reports `QuicError::CancelledReceiveCapacityExhausted` without mutating
the stream or connection. The application protocol then chooses whether to
retry after peer progress, close the connection, or abandon the entire
connection locally; repeating per-stream abandonment cannot release the RFC
9000 final-size obligation. Bytes accepted only for
post-cancel final-size validation consume both enforced flow-control windows.
They advance connection-level `MAX_DATA` so a canceled stream cannot starve
unrelated streams, while per-stream `MAX_STREAM_DATA` remains frozen.
A live local receive cancellation reports `QuicError::StreamCancelled` once to
the reader before subsequent reads return no data.
Final-size consistency is validated while the receive stream remains live.
After both halves are terminal, ordinary streams retire without a lifetime
connection cap. RFC 9000 permits frames for an already-closed stream to be
ignored, so permanent final-size history is unnecessary. Independent bounded
histories retain unread peer-reset and local-cancellation notifications for up
to 1024 retired receive IDs per error class. At either bound, additional
error-bearing terminal streams of that class remain live until their
notifications are consumed, while ordinary terminal streams continue to retire
and replenish peer stream credit. Standalone polling collects closed streams
and sends any resulting MAX_STREAMS before waiting for input, even if a short
read through FIN produced no byte-level credit update.
New local bidirectional opens return
`QuicError::RetiredReceiveCancellationCapacityExhausted` or
`QuicError::RetiredReceiveResetCapacityExhausted` while the corresponding
history is full. The reset-side backpressure prevents replacements from
accumulating as live reset-bearing streams after that history fills. Callers release retained
errors by observing the terminal notification or explicitly abandoning
discarded higher-layer streams. Callers that no longer retain the individual
stream IDs can use `drain_retired_stream_errors` to observe every retired typed
error and release both bounded histories. A peer RESET_STREAM notification is
retained through cancellation of a live receive side and GC and supersedes that
unread local notice so exactly one terminal error remains observable.
Completed-data receive sides retain their local notice instead. Once the
application observes or discards a terminal notice, a later reset resolves
final-size accounting without creating a second notification.
Higher layers that permanently discard their own stream state use
`abandon_stream` instead of ordinary cancellation. It retains the same
final-size and flow-control accounting while suppressing current and future
typed receive notifications, preventing intentionally abandoned streams from
filling the retirement history; exhausting the separate unresolved-final-size
ledger while abandoning a stream returns a typed error without mutating the
stream or connection, leaving retry, graceful close, or abandonment of the
entire connection to the caller. Once peer FIN or RESET_STREAM supplies the
final size, the discarded receive half is terminal and can replenish peer
stream credit as soon as the independent send half is also terminal.
The abandonment result is `true` when the call changes receive state or
notification policy, discards a retained notification for an already-retired
stream, or queues new send-side reset work; it can be `true` without retaining
a local cancellation notice. An already-retired stream without a retained
notice, or one requiring no new abandonment state, policy, or wire work,
returns `false`.
Low-level consumers distinguish terminal `(0, false)` from backpressure through
`is_stream_receive_active`; a live or GC-retired one-shot terminal notification
keeps that predicate true until consumed. The `QuicStream` adapter and
transport GC classify notification-free `DataRead` as clean EOF only after the
same drained final-size proof, even if a bidirectional send half remains live;
reset states always retire as abnormal. Reset/cancellation notices map to
`io::ErrorKind::ConnectionReset`, and the adapter latches the exact error for
later reads through that value. Because those notices are exactly-once, another
consumer can remove the precise code; a reconstructed adapter then derives the
terminal class from live state or one keyed ordered bounded history of clean
and abnormal retirements. It still reports `ConnectionReset` for recent
reset/cancellation and EOF for a recent clean retirement. The independent clean
quota keeps 256 entries; the abnormal quota keeps 1024, and FIFO side indexes
make oldest-entry eviction amortized constant time. Clean eviction is allowed
to fall back conservatively to `UnexpectedEof`, while clean churn cannot evict
abnormal evidence. With the independent 1024-entry peer-reset and local-cancel
notification quotas, each connection is bounded to 3328 keyed retirement
records plus 1280 FIFO entries. The default 1024-connection endpoint cap thus
has a structural worst case of 3,407,872 keyed records and 1,310,720 FIFO
entries; operators should tune endpoint or history limits for tighter memory
budgets. On defensive FIFO/count divergence, the keyed map remains authoritative:
transport rebuilds the affected class's FIFO/count metadata and retries oldest
eviction. Only a second post-rebuild miss omits the new classification, and
reconstruction then uses the same conservative `UnexpectedEof` fallback as an aged-out entry. A classification that
has aged out fails closed with `UnexpectedEof`; a handle that already observed FIN or a typed error
latches that exact outcome for stable repeated reads. Connection teardown is
likewise terminal and latches
`ConnectionAborted` independently on read and write paths. Fatal drive errors
enter peer-visible transport closing when packet-protection keys exist and
fall back to local abandonment otherwise, so reconstruction cannot resume it;
host readiness I/O remains non-terminal and preserves its kind. Other host-I/O
failures preserve their kind and consume a three-strike unmanaged-adapter
budget that resets after a successful datagram send; exhaustion abandons locally,
while malformed inbound datagrams carry an `UnauthenticatedDatagram` origin wrapper and remain
recoverable one-shot `Other` errors on a directly driven connection. Local
packet construction retains its underlying `InvalidPacket` classification and
is terminal. Shared endpoint routing discards pre-authentication failures
without removing the DCID-selected connection and still flushes output queued
by earlier authenticated packets in the same coalesced datagram. Authenticated
protocol violations credit the attributable datagram before entering `Closing`,
so an unvalidated path can flush its exact transport code.
Isolated host-I/O failures preserve a managed handle, but repeated
non-readiness failures without an intervening successful datagram send exhaust
a configurable finite per-handle budget. Direct adapters apply the same default
three-strike policy per handle. This lets roaming deployments tolerate short
`NetworkUnreachable` / `HostUnreachable` bursts without retrying a broken
socket forever. `TimedOut`, `WouldBlock`, and `Interrupted`
readiness failures and the typed caller-requested deadline sentinel neither
erase nor consume that streak; successful no-op flushes do not reset it, while
an actual datagram send advances a monotonic generation and erases it. A
public `QuicError::is_transient_host_io_drive_error()` predicate is the
authoritative cross-layer classification for those host-readiness failures,
including a cause wrapped by `StreamSendIncomplete`.
managed flush always applies the connection's current CID and accept-readiness
snapshot before returning, even after a retained failure or when its requested
deadline had already elapsed. Connected
handles are announced to `accept` only once; the
announcement marker survives dequeue until the handle leaves Connected or is
removed. Deferred native errors replay from their OS code; the
requested-deadline sentinel preserves its retry provenance, while other
contextual errors replay their captured kind and diagnostic. Other
non-notification stream-operation
errors remain `Other`. Empty adapter reads and writes remain no-op `Ok(0)`
results; an empty read neither consumes buffered bytes nor observes a pending or
latched terminal error. Non-empty writes, flushes, and closes repeat a latched
terminal write error. Positive write progress receives one best-effort
connection drive. A non-terminal readiness failure preserves AsyncWrite's
accepted-prefix accounting and is retained for the next non-empty write, flush,
or close only while that stream still has queued STREAM data. A readiness error
after the drive has already drained those frames is not retained as a stale
diagnostic. A fatal protocol/connection failure also terminalizes the
connection through that close-or-abandon policy and latches sticky
`ConnectionAborted`, but the accepting call still returns its
byte count and the next operation reports the failure. Callers must perform a
later non-empty write, flush, or close before treating that accepted prefix as
delivered; dropping the adapter immediately gives up the failure observation.
Flush attempts to
transmit bytes retained after a retryable failure. A successful drive that
leaves no queued STREAM frames clears an older readiness diagnostic, including
one recorded after those frames had already drained; a
malformed-datagram diagnostic remains observable once, and a failed drive
reports its current error. Non-terminal readiness I/O
preserves its kind and is consumed after that report so later operations can
resume. When `close` can queue FIN, it drives that transition before returning
an older one-shot retryable error. If FIN submission or its drive fails, the
current failure is returned while the older diagnostic remains pending until a
later successful drive, without resubmitting FIN to the already-`DataSent` send
half. A successful drive latches close
completion on the adapter, so subsequent closes do not poll the connection.
Adapter reconstruction recognizes a send half already retired by transport GC
as closed, so `close` remains idempotent without reconstructing its FIN.
Receive reassembly trims byte ranges below `recv_offset`, preventing
benign retransmissions from recreating consumed data after `DataRead`. If
internal state attaches a terminal notification to a non-terminal
receive state, leaves `DataRead` without drained final-size proof, or reaches
`ResetRecvd` without a notice, the connection enters the ordinary peer-visible
transport-close path with an internal error rather than leaving a permanently
non-retirable stream or reporting unproven clean EOF. The local caller receives
the distinct `QuicError::InternalInvariant` classification, so higher protocols
do not conflate it with other `INTERNAL_ERROR` closures.
`QuicError::is_internal_invariant_failure()` is the authoritative public
predicate and follows partial-send wrappers around the underlying failure.
Detailed invariant
diagnostics stay local; the wire close carries no identifying reason text.
Background transport GC has no authority to initiate that connection close. If
it defensively encounters a `DataRead` stream without the same clean-drain
proof, it retains the stream and its `MAX_STREAMS` credit until an owner-facing
receive API exposes the invariant failure or connection teardown discards all
state. This bounded fail-closed leak is preferable to caching unproven EOF.
Direct and endpoint-managed connection-close
operations also provide deadline-bounded variants; an endpoint timeout or send
failure removes only the affected handle so a shared endpoint lock is never
held by an unbounded close attempt.
TLS handshake bytes are handed to rustls — this crate never parses TLS messages.

## 3. Hostile-input posture

Everything reachable from a datagram is bounded, and the bounds are stated in code:

- CRYPTO reassembly: `MAX_CRYPTO_REASSEMBLY_BYTES = 64 KiB` with a compile-time assertion tying
  it to the max UDP payload (a CRYPTO frame cannot span packets, so contiguous input is never
  rejected), plus a chunk-count cap bounding BTreeMap overhead from tiny out-of-order frames.
- Per-peer path state and CID state are bounded with deterministic conservative eviction.
- Stateless-reset token lookup compares **all** known tokens without data-dependent
  short-circuiting (`subtle`); Retry integrity via ring AES-128-GCM, tokens via HMAC-SHA256.
- Server: frames pass an exhaustive packet-type policy; handshake confirmed only after rustls
  reports completion *with 1-RTT keys available*.

## 4. Known limitations

- No fuzz targets yet (the parser inventory lives in
  [docs/VERIFICATION.md](../../docs/VERIFICATION.md) §4.3) — the crate's top verification gap.
- `connection.rs` is a ~10 KLOC monolith; decomposition is a rewrite-era question.
- Deployments must disable early data for tickets issued under larger receive
  limits. The server does not bind these limits to tickets automatically.
