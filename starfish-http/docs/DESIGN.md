# starfish-http — Design

**Status:** IMPLEMENTED (HTTP/1.1 + HTTP/3; no HTTP/2)
**Crate:** starfish-http
**Key files:** `src/h1/`, `src/h3/`, `src/client.rs`, `src/pool.rs`, `src/content_coding.rs`

> Crate-level design rationale (RFC 9112, RFC 9114). Cross-crate view:
> [docs/DESIGN.md](../../docs/DESIGN.md). Verification: [VERIFICATION.md](VERIFICATION.md).

## 1. Two protocols, one abstraction seam

The [HTTP/1.1 guide](http1.md) shows how to choose a client or server adapter,
configure TLS and keep multiple exchanges on one connection.

- **h1** is generic over any `AsyncRead + AsyncWrite` stream — the same code path serves plain
  TCP and `starfish-tls` streams (TLS transparency is starfish-tls's design; see its docs).
  Incremental `feed()`-driven parser state machines for requests and responses handle
  Content-Length, chunked TE, and connection-close framing. Accepted duplicate lengths
  collapse to one decimal field. The parser checks the full framing before reporting
  unsupported transfer codings. A request transfer coding list must end in a single
  unparameterized chunked coding. HTTP/1.0 transfer coding fails in either direction
  even as HEAD or 304 metadata. A successful CONNECT ignores framing fields.
  Each response slot retains the request version so a 1.0 peer cannot receive a 1xx
  or transfer-coded reply. Response status codes range from 100 through 599.
  Strict CRLF (including embedded newline rejection), status-code, and field-name validation
  applies to start lines, headers, chunk extensions, data terminators, and trailers across both
  parsers and the public chunked decoder. A framing error stops that parser or decoder.
  Chunk-size lines use a 1 KiB incomplete-line cap. Size lines including extensions
  and chunk delimiters share a per-message allowance of `max(1 MiB, raw_limit / 8)`.
  Exceeding it yields `ChunkFramingTooLarge`. Trailers retain their own cap. The
  public parsers normalize completed chunked messages by removing Transfer-Encoding, Trailer,
  and any wire Content-Length, then inserting the decoded body's exact Content-Length. One
  leading CRLF before a request line is ignored. For compatibility, an empty reason phrase may
  omit its separator; any suffix after the three-digit status code must begin with a space. The
  server retains bytes after a complete request for the
  next pipelined exchange and binds responses to those requests in FIFO order, except that a
  request declaring Connection: close ends the receive boundary and discards later buffered
  request bytes. A response declaring Connection: close also latches the connection
  non-reusable and discards buffered pipelined requests. Sending without
  a pending request fails; abandoning or partially writing a response disables later writes on
  that connection. A terminal parse failure can receive one closing 4xx/5xx response after all
  earlier pipelined requests are answered. `H1Server` retains one running
  monotonic budget for the current [receive phase](http1.md#request-timeouts).
  Timing out discards the partial request and preserves earlier response
  slots in order. After a final reply, `H1Server::shutdown` can
  half-close writes and drain unread input so a TCP or TLS peer can finish
  receiving a rejection while still sending a request body. The shared deadline
  requests cancellation. On Linux the reactor retries if the submission
  queue was full before staging. Buffer ownership lasts through backend
  completion, which can still be delayed indefinitely by a stalled backend.
  `ResponseParser::take_response` consumes the status and body once. The
  parser retains headers and version for connection policy queries.
  Buffered body-bearing client responses are normalized
  to representation framing regardless of content coding: Transfer-Encoding and Trailer are
  removed and Content-Length becomes the exact buffered length. Every
  Transfer-Encoding plus Content-Length combination is rejected before a body framing mode
  is selected, including when the fields are descriptive metadata on HEAD or 304 responses;
  an empty or comma-only Transfer-Encoding fails closed. 1xx and 204 responses reject both
  framing fields. Status 205 forbids content but retains ordinary HTTP/1.1 framing: zero-length
  fixed, chunked, and close-delimited forms are accepted, while declared or received content
  fails closed. Syntactically valid unsupported transfer codings return the typed
  `HttpError::UnsupportedTransferCoding` so a server can answer 501; malformed or repeated
  transfer codings remain parse errors. The response encoder mirrors the status rules by
  stripping framing/content from 1xx and 204, canonicalizing 205 to Content-Length zero,
  suppressing 304 content, and preserving explicit
  descriptive 304 metadata. The fallible buffered encoders accept exactly one `chunked`
  transfer coding on body-bearing messages and emit a complete chunk sequence including the
  final zero chunk; other chains are rejected before any bytes are written. They reject
  Transfer-Encoding plus Content-Length, require repeated Content-Length list values to be
  identical decimal integers, validate body-bearing lengths against the exact buffered body,
  and emit one canonical value. The standalone encoder retains validated descriptive 304
  lengths without comparing them to suppressed representation bytes. H1Server additionally
  suppresses response content for HEAD while retaining validated descriptive lengths and
  preserving or deriving representation length. H1Server retains no more than 1024 unanswered
  request methods. Successful CONNECT responses stop at the header boundary and ignore
  Content-Length and Transfer-Encoding as required by RFC 9110; non-success responses use
  ordinary response framing and content decoding and can remain reusable when fully consumed;
  successful responses are rejected by H1Client and H1Server because their buffered APIs cannot
  hand off the tunnel, while the unified
  client's dedicated proxy CONNECT path applies the same header-boundary rules and the same 16-interim
  cap before handing off the tunnel and reports non-success status headers without awaiting an
  optional proxy error body or EOF. The
  client explicitly rejects 101 upgrades because its transport handoff cannot preserve already
  buffered upgraded-protocol bytes, and bounds each exchange to 16 interim responses. Response
  accumulation has its own configurable 64 MiB default wire-body ceiling: body-bearing
  Content-Length values are rejected at the header boundary when oversized, while chunked and
  close-delimited bodies are charged incrementally. HEAD and descriptive 304 metadata do not
  consume that budget because those APIs read no representation bytes.
- **h3** rides `starfish-quic`'s public surface only (`QuicConnection`, `QuicEndpoint`,
  `StreamId`, the shared varint codec). Control streams and SETTINGS exchange/validation
  (including the reserved-HTTP/2-setting guard), uni-stream type demux, RFC 9218 priorities,
  push tracking. **QPACK is deliberately stateless**: dynamic-table capacity advertised as
  zero, encoding/decoding delegated to the external `qpack` crate — interoperable with peers
  that honor SETTINGS while avoiding dynamic-table state machines for now. Every H3 initial,
  trailer, PUSH_PROMISE, and pushed-response field section rejects RFC 9114 connection-specific
  fields, malformed request pseudo-header values, missing authority/Host or disagreeing
  `:authority` and `Host`, asterisk-form paths outside OPTIONS,
  client-created push streams, and leading/trailing field-value whitespace;
  request `TE` is parsed as a bounded comma list whose only nonempty member is
  `trailers`, pseudo-fields are forbidden in trailers, and DATA is rejected on receive and send
  when HEAD or the response status forbids a body, including 205. Content-Length values must be identical,
  legal for the request/status combination, and equal the DATA length except for descriptive
  HEAD/304 metadata; 205 permits only zero. The buffered client rejects CONNECT. A buffered server can receive a bodyless CONNECT
  and send a rejection after the peer sends FIN. A server answering an open CONNECT
  uses the streaming exchange for either a rejection or a successful tunnel. Nonempty CONNECT DATA yields a stream-scoped `H3_MESSAGE_ERROR`
  even when Content-Length is absent. Use the streaming exchange to establish a tunnel
  and deliver its DATA after a successful response. Current send methods are final-response APIs
  and reject informational statuses rather than ending a stream without a final response.
  Outbound field sections honor the peer's `SETTINGS_MAX_FIELD_SECTION_SIZE`
  before QPACK or transport mutation. Both drivers advertise the matching 256 KiB
  local decoded field-section limit. A section over that limit remains a typed,
  stream-scoped resource-policy error rather than being flattened into connection-fatal
  `QPACK_DECOMPRESSION_FAILED`; servers use `H3_EXCESSIVE_LOAD` for the rejected
  request stream and clients cancel the response stream with `H3_REQUEST_CANCELLED`.
  Incremental HTTP/3 exchanges deliver DATA as it arrives. An explicit raw-body
  limit caps an exchange's lifetime DATA. The streaming parser bounds individual
  retained field blocks and accepts up to 65,536 empty DATA or non-DATA frames per
  one-second window. Nonempty DATA contributes only to the optional DATA quota.
  A peer STOP_SENDING normally leaves the exchange reader usable. If it
  prevents a server from deciding CONNECT, either a read or a response
  attempt retires the exchange and queues cleanup of the unread request.
  `try_finish_send` reports transport acceptance so duplex peers can keep reading
  for flow-control credit. Blocking `finish_send` and buffered `send_response`
  drive outstanding STREAM frames for the selected stream under a bounded
  deadline after FIN acceptance. They can return before the peer acknowledges
  those frames. Dropping the caller during this drain preserves the accepted FIN.
  A peer STOP_SENDING after FIN acceptance removes any remaining STREAM frames
  and satisfies a single-stream drain on a live connection. This also lets
  clients read an early response when the server stops the upload.
  Streaming exchanges bound a pending suffix write and the post-FIN drain
  separately, each with a 30-second limit.
  The direct and endpoint buffered response writers keep the original
  30-second deadline through the drain. Both track accepted bytes before
  yielding. After a short write they consume incoming control bytes and
  flush released credit. A client waiting to finish a priority update
  can then resume reading a response that spans multiple windows. The
  endpoint releases the send lock before reading control streams and
  defers QPACK output to avoid nesting whole-buffer writes.
  Cancellation before the first response byte permits retry,
  a partial response is reset, and acceptance of FIN retires the method.
  A partial frame on the direct connection's critical stream cannot be
  reset independently. Cancellation there abandons the connection before a
  later control write can append bytes to the missing suffix.
  After a short critical write the sender waits for the earlier of its
  original deadline and the next initial gap. Each wake checks for expired
  gaps without starting another QPACK write inside the unfinished frame.
  An expired peer type deadline keeps its `H3_EXCESSIVE_LOAD` close code.
  During direct setup the connection retains the stream ID waiting for its
  first byte. It records each completed control or QPACK preface before
  starting the next one. Cancelling at zero progress reuses that ID, and
  cancelling the last flush retries only the flush. Interrupting a partial
  SETTINGS frame abandons QUIC and clears request and push associations.
  Regular client responses also have a configurable 64 MiB default raw DATA ceiling. An
  incremental frame-header tracker charges each declared DATA payload before its bytes finish
  arriving, so multiple DATA frames cannot bypass the aggregate per-response bound. Request
  bodies are server policy and pushed responses retain their separate fixed 1 MiB cap.
  Request PRIORITY_UPDATE identifiers
  must have the request-stream ID shape but may precede the independently
  ordered request stream as RFC 9218 permits. The recommended range check is
  enforced against the transport's peer-visible client-bidirectional stream
  limit (a constant-time read): identifiers at or beyond it are `H3_ID_ERROR`.
  The endpoint server retains up to 1024 request priorities. Its batch response
  sender weights byte service by urgency and uses shorter bursts for incremental
  delivery. RFC 9218 §10 recommends urgency order and serial service for
  equal-urgency non-incremental responses. Starfish uses weighted shares and
  larger non-incremental bursts to give each writable response progress under
  sustained higher-priority load. The scheduler admits one burst at a time to the
  active QUIC send queue. While congestion holds STREAM frames there, it drives
  ACKs and priority updates before choosing the next burst. A fully blocked batch waits for feedback;
  a writable batch samples feedback on a timer. The direct connection validates update identifiers. Received push
  streams accept at most 16 informational field sections before one required
  final response. Per-stream request-method state is capped at 1024 entries before new local
  streams are opened or newly accepted requests are exposed. Endpoint-backed accept, focused owner poll, flush,
  and stream sends use short lock-held I/O slices; sends retain one overall deadline across lock
  acquisition and transport work. The direct buffered writer polls QUIC and
  processes control after each wake. After a zero-byte write, endpoint
  sends retry immediately if the focused connection's authenticated
  receive timestamp advanced. A credit update may be behind other packets.
  Unrelated traffic and packets within the same clock tick can still incur
  up to 64 ms of idle backoff within the original deadline.
  The listener exposes both its accept drive slice and maximum idle
  backoff so operators can trade idle wakeups against handshake latency until a
  dedicated event-driven endpoint driver exists; both setters clamp input to
  the safe inclusive range from one millisecond through 30 seconds before
  deadline projection. Target-specific operations surface the selected connection's
  original non-timeout drive error. Isolated host UDP failures and malformed
  unauthenticated datagrams do not reap the selected handle, so a later
  operation can retry; QUIC bounds repeated non-deadline host failures per
  handle. Expiry of one bounded owner-poll slice remains ordinary no-progress.
  Critical control/QPACK stream bootstrap is failure-atomic: partial
  creation terminalizes the connection, cannot be retried, and schedules removal of the failed
  accepted endpoint handle without extending the failed caller's deadline. Deferred cleanup is
  coalesced into one owner-local worker that retries endpoint-lock acquisition in 50 ms slices;
  unperformed stream resets remain durable without immediately abandoning the healthy multiplexed
  connection. For each pending reset-intent generation, lock-contention and
  cancellation-capacity retries share one nonrefreshing one-second budget and capped exponential
  delay, so that generation cannot hot-contend or retry indefinitely.
  Expiry publishes the acquisition timeout or typed refusal and converts the worker to
  local connection abandonment for one further bounded acquisition interval. If contention
  outlives that interval, the worker transfers the handle to the server-owned abandonment map and
  exits; the next owner or listener endpoint acquisition drains that durable fallback. Publishing
  the fallback immediately sets an owner-local tombstone, so an endpoint-lock timeout cannot hide
  the terminal state. Draining reinforces it through a weak owner reference before consuming the
  global entry, and a worker that abandons the handle directly publishes the same state. The owner
  therefore releases HTTP/3 bookkeeping and returns `QuicError::ConnectionDraining` rather than
  operating on the removed endpoint handle, even when the listener drained first. Owner drop converts the work to durable connection abandonment and makes the
  worker exit rather than retaining the reactor for a normal stream-send timeout. A terminal
  deferred close/reset/flush failure is published as sticky owner-visible state before the worker
  removes the QUIC handle; every later owner operation, including one whose
  lock-held targeted flush raced with publication, clears every request/push association and
  returns `HttpError::DeferredCleanupTerminal`, whose error source is the
  original QUIC cleanup failure. A connection already in
  `Closing`/`Draining`/`Closed` makes redundant stream cleanup vacuously
  complete, so a secondary refusal cannot replace the transport's real
  terminal cause. Every owner operation whose handle was already reaped by
  ordinary endpoint maintenance maps that absence to `ConnectionDraining`,
  publishes a local tombstone, and releases HTTP/3 bookkeeping instead of
  exposing the endpoint's internal unknown-handle diagnostic. A bounded flush timeout remains best effort
  because the handle and queued transport work remain available to ordinary endpoint driving.
  A bounded close timeout removes the handle and is therefore retained as a terminal failure.
  Explicit abandonment
  releases method state immediately and schedules QUIC STOP_SENDING and RESET_STREAM with
  H3_REQUEST_CANCELLED, suppresses obsolete STREAM retransmission, and makes later stream
  operations fail. The typed pre-mutation exhaustion of QUIC's
  unresolved-cancellation ledger retains method state without forcing a direct
  connection close; other permanent cleanup errors release the failed bounded
  method slot. The endpoint-backed worker uses the same retry predicate and
  requeues that exact reset intent across capacity
  refusal and performs bounded, connection-focused receive drives so a peer FIN
  or RESET_STREAM can release capacity without an owner poll. Retryable QUIC
  drive errors may replace the pending diagnostic but cannot refresh the
  reset-intent generation's absolute deadline; after reset frames are queued, ordinary endpoint
  driving owns their transmission. Exhausting its one-second budget publishes the refusal and gives local
  abandonment one further bounded endpoint-lock interval before transferring the handle to the
  server-owned fallback map. If ordinary QUIC close or timeout already reaped the handle, queued
  stream cleanup is vacuously complete rather than becoming a sticky unknown-handle error.
  Direct-driver terminal operation failures preserve their primary error. Synchronous cleanup
  that newly terminalizes QUIC on an invariant failure, or is refused before mutation while QUIC
  remains live, returns `HttpError::Cleanup { cleanup, primary }` with both structural causes.
  The live refusal retains either the tracked method entry or a bounded pre-tracking inbound cleanup
  intent so explicit `abandon_request` can retry the exact stream cancellation. Ordinary driving
  prunes an intent only after live stream state and any retained one-shot receive outcome are gone;
  saturation is an `H3_EXCESSIVE_LOAD` connection failure. When outbound
  request creation cannot return the allocated ID normally, `HttpError::RequestCleanup` preserves
  both causes and exposes the retained stream through `request_cleanup_stream_id()`.
  Generic `Error::source()` traversal follows cleanup, while public `cleanup_cause()` and
  `primary_cause()` accessors expose both branches directly.
  Cleanup-specific classifications take precedence and otherwise fall back to the primary cause,
  without copying local diagnostics into a transport close reason. Send and owner-poll retry
  delegate to the authoritative `QuicError::is_transient_host_io_drive_error()` readiness
  classification for `TimedOut`, `WouldBlock`, and `Interrupted`: a fatal QUIC cleanup cause
  prevents fallback to a retryable primary operation;
  the driver does not attempt a second application close after QUIC is already terminal.
  Endpoint-backed deferred cleanup returns the initiating error first and exposes a later terminal
  cleanup result at operation entry and again after any shared endpoint-lock wait, so an
  already-started operation cannot degrade it to an unknown-handle error. Cleanup is otherwise
  best-effort, always releases the failed method, and clears every
  request/push association when the connection becomes terminal. Server push remains
  disabled until MAX_PUSH_ID is received and promises are limited to safe, cacheable GET/HEAD
  requests without content while their parent request still awaits its final response. This client advertises a fixed MAX_PUSH_ID of 16, accepts at most 17
  pushes over a connection lifetime, retains their canonical promise fields to validate repeats,
  and separately caps unmatched completed pushes at 17 entries. Completed bodies remain under
  the 1 MiB cap, and the encoded initial/informational/trailer field-section blocks share a
  separate 1 MiB aggregate cap per push stream. CANCEL_PUSH is client-to-server: clients send it only for observed pushes,
  while clients reject a server-sent frame with H3_FRAME_UNEXPECTED. Servers
  retain at most 17 in-flight outbound push-ID/QUIC-stream associations. Raced first deliveries
  for a locally or remotely canceled push are
  validated and discarded, while true reuse still fails closed. Associations remain
  cancellable; acknowledged streams are pruned, and batched cancellation processes every
  queued stream before returning. A newly triggered QUIC invariant failure is
  surfaced without attempting a now-moot targeted flush; otherwise a failed
  reset flush precedes an individual stream-cleanup error. Every post-promise failure resets the
  reserved push stream. Both server paths track accepted promise bytes across
  suspension. On cancellation they retire the unfinished push and reset the
  parent only for a partial promise. Acceptance of push FIN disarms cleanup
  before the final flush.
  Peer violations defined as HTTP/3 or QPACK connection errors surface as typed
  `HttpError::H3Connection { code, message }`; direct and endpoint-backed drivers
  terminalize the transport and best-effort send the same application code in
  QUIC CONNECTION_CLOSE. A retryable request-stream cancellation-capacity
  refusal remains secondary and does not suppress that close while QUIC is
  still live. Structural frame failures, configured excessive-load
  bounds, and QPACK decompression/encoder/decoder stream failures preserve their
  RFC 9114/RFC 9204 application codes. A transport write failure after local QPACK instructions have been
  removed from the codec is terminal `H3_INTERNAL_ERROR`, because a critical stream cannot be
  reset or safely retried.
  Message-scoped violations use typed `HttpError::H3Stream` values. Cleanup of
  malformed inbound request/response streams preserves `H3_MESSAGE_ERROR` in
  RESET_STREAM/STOP_SENDING; local abandonment remains `H3_REQUEST_CANCELLED`.
  Request/response message readers translate a peer `RESET_STREAM` into typed
  `HttpError::H3PeerStreamReset`, preserving the peer application code for
  programmatic retry decisions without reflecting it into locally emitted
  cleanup, which remains `H3_REQUEST_CANCELLED`. A local receive cancellation retains its locally selected
  application code, while other QUIC failures remain `HttpError::Quic`.
  An impossible QUIC receive-state invariant failure during best-effort request
  cleanup terminalizes the transport and clears outstanding request/push bookkeeping.
  Synchronous direct cleanup becomes caller-visible instead of the primary HTTP operation error;
  the endpoint worker publishes the terminal error for every later owner operation. Both direct and
  endpoint-backed invariant classification applies the same previous-state guard: an invariant
  error reported after QUIC was already closing cannot let an untracked stream
  erase unrelated request or push bookkeeping.
  Direct and endpoint-backed message readers consult QUIC receive-half liveness
  after zero progress, so a terminal half fails immediately even while the
  independent bidirectional send half remains live.
- **No HTTP/2** — a deliberate scope decision (h1 for simplicity/TLS reuse, h3 as the modern
  path).

The h3 server shares one `QuicEndpoint` across per-connection state via
`CooperativeFairLock` — this crate is the only network consumer of the reactor's cooperative
lock (relevant to that lock's open issues).

## 2. The unified client

Each TLS handshake must negotiate HTTP/1.1 or no ALPN, including in a tunnel.
Before pool admission and at checkout the client discards connections with
buffered input, a partial TLS record, a retained TLS failure or a readable
socket. This snapshot cannot guarantee future liveness. The pool uses
`H1Client::is_reusable_with` to combine HTTP policy with its transport
probe. A direct client supplies its own non-consuming probe there.
`is_reusable` alone evaluates HTTP policy.
The client rechecks the transport and idle limits after encoding. If input
has arrived, the probe fails or the cutoff has passed,
the request remains unsent and checkout can select another connection.
Once a write starts, failures propagate without replay.
The pool prunes expired entries across keys on checkout
and return, with eight idle connections per key and 64 total. It evicts the oldest
idle entries by last activity across keys. The pool has a local idle limit
of 60 seconds. Return checks this limit before per-key eviction, using the
same instant for admission and pruning. Both pooled and direct clients also honor the peer's timeout
hint minus a one-second margin, floored at zero. Client setup, request writes
and individual reads use monotonic budgets.
See the [client policy](http1.md#https-and-client-policy) for cookie budgets.
Buffered HTTP clients default to identity coding for Range requests and retain
any explicit Accept-Encoding. Streaming HTTP/3 callers select the coding themselves.
The shared decoder skips decoding on 206 so that Content-Range
offsets describe the returned bytes, including buffered HTTP/3 replies and
pushes read through `recv_push_decoded`.

`HttpClient` composes redirects, a cookie jar (domain/path/secure matching), connection
pooling keyed `(host, port, is_tls, proxy)`, proxies
(HTTP CONNECT and SOCKS5), a 64 MiB default pre-decode response-body ceiling, and bounded
content decoding (gzip/Brotli/Zstandard in `content_coding.rs`). The raw ceiling is propagated
to each `H1Client`; `H3Client` and direct `H3Connection` users expose the same setting for
regular HTTP/3 responses. The standalone `ChunkedDecoder` applies the same default, exposes a
custom output ceiling, and charges monotonically across incremental `take_body` drains. H3 DATA
payload declarations consume the configurable raw budget, while frame headers, non-DATA payloads,
and one retained `H3Frame` value per frame consume a separate framing budget whose effective
default is derived from the raw body ceiling (`max(8 MiB, ceiling / 8)`; equal to the 8 MiB
floor at the default ceiling). This
bounds both the encoded regular-response stream and decoded frame vector even when a peer sends
ignored extension or empty DATA frames. Forbidden control and HTTP/2-reserved frame types fail
from their headers before waiting for their declared payload or performing nested decoding. The framing budget remains independently
configurable because highly fragmented DATA consumes more retained frame metadata; the
derivation keeps compliant small-DATA-frame workloads decodable when callers raise the raw
body ceiling without touching the framing budget, while an explicit setting always wins. Oversized input returns `RawResponseBodyTooLarge` or
`H3ResponseFramingTooLarge` before decoder construction.
The direct `H3Connection` raw and framing setters select the client role and report any failure to
select it, including a server role or incompatible buffered peer control state. The final
representation independently defaults to a 64 MiB ceiling; stacked layers
also share a cumulative work budget that charges raw encoded input, intermediate output, and
decoder read-ahead. Brotli permits its 16 MiB standard maximum; Zstandard retains an 8 MiB
floor and uses the remaining ceiling-derived window schedule. Aggregate state stays at most
64 MiB per in-flight response at the default and therefore multiplies with concurrency;
that cross-response total is capped by a per-reactor-thread aggregate window ledger
(256 MiB) whose reservation precedes codec allocation. Brotli headers are checked
before ring allocation and its non-standard large-window extension is classified as
unsupported. Oversized Zstandard windows surface as typed policy errors.
`HttpClient` itself drives HTTP/1.1 only; callers use `H3Client` directly for H3.
`HttpServer` accepts plaintext TCP. For HTTPS, use the reactor's `TcpListener`
directly, complete the TLS handshake and pass the TLS stream to `H1Server::new`.
HTTP/3 uses `h3::server::H3Server`.
Buffered H1/H3 server request bodies are bounded symmetrically to responses: oversized H1
`Content-Length` declarations fail before payload reads, chunked accumulation is bounded per
declared chunk, H3 charges declared request DATA from frame headers (plus an independent
request-framing budget), and rejections are stream-scoped on H3 / answerable-once on H1.
The H3 listener and accepted connection values remain owner-reactor-local
(`!Send`) because `QuicEndpoint` contains owner-local congestion-controller
state; the cooperative fair lock coordinates same-reactor futures rather than
providing cross-thread migration. A shutdown path that stops accepting can
explicitly drain connection handles recorded by dropped owners.
Decoder reads share a 256 KiB work slice across raw input and decoded layers.
A codec can pause for another reactor task even while processing metadata. Up
to 64 additional reactor tasks may wait for window capacity. The
bounded adapters intentionally use low-level streaming APIs from
`brotli-decompressor` 5.x (whose internal LSB-first `DecodeWindowBits`
grammar is mirrored by the pre-allocation policy and was verified unchanged
from 4.x during the 5.0.3 upgrade review) and Zstandard 0.13; dependency
upgrades must revalidate prefix policy, stream completion, trailing-data rejection,
and decoder policy classification.

## 3. Hostile-input surfaces

This crate parses more *kinds* of untrusted input than any other: wire text (h1), binary
frames/varints (h3), compressed bodies (decompression-bomb surface), header text
(`Set-Cookie`), and proxy protocol replies (SOCKS5). The full inventory with fuzz status is in
[VERIFICATION.md](VERIFICATION.md) section 1 — the two h3 binary decoders and the bounded
content-decoding pipeline are fuzzed today.

## 4. Known limitations

- HTTP/3 advertises zero QPACK dynamic-table capacity. The pilot decision and measurements follow below.
- HTTP/1.1 buffers request and response bodies and cannot hand off an upgraded
  stream or a successful application CONNECT tunnel. The server has no built-in
  header, body or idle deadlines. [H1 parser fuzzing](VERIFICATION.md#3-planned-artifacts)
  remains the main verification gap.
- No HTTP/2. HTTP/3 server push supports bounded GET/HEAD promises and final
  pushed responses. Clients can receive raw bodies or apply regular response
  content decoding with `H3Client::recv_push_decoded`.

### Buffered response ordering

The client registers a buffered response before writing the request. While
waiting for upload credit it drains ready control and push streams, retries
deferred cleanup and reads contiguous response prefixes, including an early
response on the upload stream. A server can finish a large reply or push
before reading the upload. Short writes resume at the accepted offset.
While blocked, the upload wakes for earlier initial stream deadlines even
when no datagrams arrive. Retries and the final DATA and FIN drain share
the original 30-second budget.
The buffered client owns both halves until upload completion. A timeout
during this drain abandons both halves and discards any prefetched reply,
even if QUIC has accepted FIN. The caller has no response ID at this point.
If the peer stops an unfinished upload on a live connection, the client
returns the stream ID and keeps any prefetched reply, as required for early
responses by RFC 9114 §4.1. The reader can still receive a peer reset.
While waiting for a selected reply the client also reads contiguous bytes
from other buffered responses, even when QUIC already knows the final size.
A complete unread response can occupy the entire connection window.
Reading it releases credit for the next reply. The client retains its FIN
with the wire bytes so selection still works after QUIC retires the stream.
Each prefix tracks declared DATA and framing costs as it grows. The selected
reader rechecks current limits and decodes the message through FIN. Raw QUIC reads
that advance the offset beyond the prefix disable further read-ahead there.
Selection checks the offset again and rejects a gap on that stream, even if
the suffix would parse as complete frames. Pending resets take precedence.

All sibling prefixes together retain at most 8 MiB of wire bytes, separate
from the selected message. Ready siblings get space in stream ID order.
At capacity the client pauses read-ahead and leaves further bytes in QUIC.
A serial sender can then be waiting for credit on another response. To
bound that wait, the selected read times out after 30 seconds of inactivity
at capacity. Only data on the selected stream refreshes that budget.
Push waits also prefetch buffered replies because a serial peer may finish
those replies before opening a promised stream. Progress on a known promise
refreshes the push wait at capacity. Expiry leaves the buffered responses
and the promise available for later collection.
An explicit read failure resets the stream. If QUIC lacks cancellation
capacity, the connection retains the reset code and method slot until a
later drive can complete cleanup. This also covers `H3Client::send`, whose
caller never receives the stream ID.
Callers must read or abandon outstanding responses to release their prefixes.
Explicit abandonment releases the prefix even when QUIC temporarily refuses
the reset. The caller receives the error and the owner retains only the
method and reset intent for retry. Read-ahead cannot refill the slot.
Cancelling a selected read releases its prefix and stops that response only.
The request FIN survives and the next drive retries any refused stop.
Cancelling an unfinished upload resets the request because its caller has
no stream ID yet.

Read-ahead checks tightened limits against existing prefixes, even at
capacity. Stream errors stay with the affected response. Its receive-only
stop retries on cancellation-capacity refusal. The method slot stays live
until both stop and error delivery are complete, in either order. Peer reset
notifications remain in QUIC until selected. Connection errors still take
the normal close path.

### Concurrent streaming exchanges

Both peers write their critical stream prefaces before ordinary reads can
return QUIC credit. HTTP/3 checks local windows against the larger startup
flight on both sides. The control type and SETTINGS use 12 bytes. MAX_PUSH_ID
uses 3 more on the client, and the two QPACK type bytes bring the aggregate
to 17. This policy applies before client connect and server bind, and before
opening control streams on a direct QUIC connection. Raw QUIC retains its
own positive-window policy.

`H3Client::multiplex` and `H3ServerConnection::multiplex` lend their connection
to one cooperative `H3Driver`. The driver owns per-stream parser state and the
only access to QUIC and the control streams. A handle carries a stream ID and
an identity token unique to that exchange. A temporary view reuses the same
`H3Exchange` operations as a standalone exchange. An application selects its own
service order and uses short writes and incremental reads to avoid blocking
other streams. There are no background tasks submitting I/O for the handles.

Both client streaming entry points check for outstanding buffered replies
before allocating a stream. The caller must collect or abandon those replies
first. A driver owns the only connection borrow, so its caller cannot drain a
buffered reply while a serial server waits for receive credit. Even reading
ahead during driver turns would eventually hit the shared 8 MiB allowance.
Refusing the open with `LocalPolicy` keeps the buffered reader and next ID intact.

The server selects the lowest readable request stream ID after skipping
assigned IDs and deferred cleanup. Once `recv_request` selects an ID, its
buffered parser owns the stream through FIN. Cancellation drops that parser
and immediately records a reset intent, so a later driver cannot interpret
the body as the start of a new request. Explicit read errors retain their
specific reset codes. The direct `read_request` guard retires an interrupted
request even before a method slot exists. A refused cancellation joins the
same retry queue as an expired initial gap. A new parser checks the transport
read offset before consuming data, preserving peer reset notifications.

Before acceptance, QUIC reports streams
missing byte zero separately. The first explicit STREAM, even an empty
non-FIN frame, starts the QUIC drive-time clock for the gap. The clock
pauses between transport calls and advances during shared socket receives.
Duplicates leave the timer in place. An
initial gap lasting the request-read timeout triggers request cancellation
without allocating a driver handle. QUIC freezes elapsed time at byte zero
or an empty FIN. The server checks it under the endpoint lock used for
selection, even when a different owner received the first byte. Time waiting
to select a readable request does not extend the gap. The endpoint cleanup worker retries a
refused reset. A direct owner retains the untracked reset across late delivery
of byte zero. A unidirectional stream missing its type prefix at offset zero
for 30 s may be critical, so either peer closes the connection with
`H3_EXCESSIVE_LOAD` instead of cancelling that stream in isolation.

Direct polls, buffered reads, blocked uploads and post-FIN drains wait
until the earlier of the operation deadline and the next initial-gap
deadline. A streaming client uses the same control processing as a buffered
upload but leaves response DATA to the exchange reader. One write budget
covers the pending suffix and all new DATA frames in a call to `send_data`.
During a drain the earlier deadline bounds both the first flush and subsequent
ACK waits. Control processing runs after each wake, including a timeout.
Cancelling an expired request leaves a sibling's queued FIN intact and
preserves the original send budget. A refused reset has its own retry
intent and no longer arms an expired timer.

Once accepted, headers can arrive across multiple turns under the original
request deadline. Each driver operation releases expired incomplete requests
before checking capacity. A full server driver pauses acceptance until a slot
opens. Only a selected stream yields DATA. QUIC renews credit for bytes read or
discarded, so driving siblings leaves unread bytes charged to both windows.
The handles charge at most `min(initial_max_data, 32 × initial_max_stream_data)`
bytes of receive credit. With the default windows, 32 idle handles leave
4,288 KiB of 4,800 KiB on the server and 67 MiB of 75 MiB on the client
for other streams. A smaller aggregate window can stall even control and QPACK
traffic if idle handles consume all of it. With 32 handles, the driver
retains at most 16 MiB of incomplete field blocks, 512 KiB of read fragments
and 512 KiB of pending DATA plus framing. These are payload bounds. Transport
buffers, allocator capacity, method strings and caller-owned events are separate.
Client request field sections are bounded to 256 KiB before opening a stream.

On the next driver call, expired tokens and interrupted exchanges go through
the normal stream cleanup path. A dropped driver also releases live entries.
Explicit reset cancels both directions. Ordinary release after FIN acceptance
abandons only the unread direction. Client cleanup retries preserve that choice
when QUIC needs a peer final size to free cancellation capacity. Once QUIC
accepts FIN, a transient flush failure leaves the writer sealed. A subsequent
`finish_send` drains that same FIN under a bounded deadline. Terminal errors
retire the exchange. An empty queue on a closing transport cannot prove that
FIN left the sender.

A server's default QUIC window limits sustained request DATA on one stream
to roughly 16 KiB per round trip (about 160 KiB/s at 100 ms RTT). Long-lived
CONNECT and upload services can increase both receive windows to allow
more data in flight while preserving credit for control traffic.

### QPACK capacity for the HTTP/3 pilot

Keep capacity at zero for the pilot. In the repeated GET workload a 4 KiB table saved
35.20 bytes per request/response pair, about 3.2% of the combined QPACK bytes and
1 KiB response body. On a connection carrying one GET, table setup cost six extra bytes.
The repeated API workload saved 98.95 bytes per pair. A deployment with that header mix and
small bodies would justify measuring end-to-end latency with a bounded dynamic implementation.

Each cell gives mean QPACK bytes per exchange and median process CPU in µs per exchange.

| Connection workload | Starfish release, capacity 0 | pylsqpack, capacity 0 | pylsqpack, 4 KiB |
| --- | ---: | ---: | ---: |
| One pilot GET | 66.00 B / 2.80 µs | 66.00 B / 4.17 µs | 72.00 B / 4.47 µs |
| 512 pilot GETs, batches of 16 | 68.34 B / 2.86 µs | 68.34 B / 2.26 µs | 33.14 B / 2.26 µs |
| 512 synthetic API GETs, batches of 16 | 150.20 B / 5.72 µs | 150.20 B / 3.76 µs | 51.26 B / 3.40 µs |

The pilot fixture varies the path and echoes it in the response. The API fixture also
repeats application headers and varies a request ID. Byte totals include field sections,
encoder instructions and decoder feedback in both directions. They exclude HTTP/3 and
QUIC framing. The dynamic configuration allows 16 blocked streams and delivers encoder
instructions before their field sections. It measures compression with prompt delivery.

The measurements used seven samples of 262,144 exchanges on Windows, Intel Core Ultra 9
285K, with Starfish at `e4b9a1b`, Python 3.14.7 and pylsqpack 0.3.24. CPU includes
encoding, decoding and checking every field. Compare the two pylsqpack columns for
the CPU effect of the table in the same implementation. The Starfish column is historical
reference data from an unpublished Rust harness at the revision above. Only the pylsqpack
columns are reproducible from this checkout. Transport latency and Rust dynamic-table CPU remain unmeasured.

With pylsqpack 0.3.24 installed, this command reproduces the reference comparison.

```sh
python starfish-http/tests/interop/measure_qpack.py --exchanges-per-sample 262144 --samples 7
```
