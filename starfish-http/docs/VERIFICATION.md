# starfish-http — Verification

**Status:** IN PROGRESS
**Crate:** starfish-http
**Key files:** `src/h1/parser.rs`, `src/h1/chunked.rs`, `src/h3/`, `src/content_coding.rs`, `fuzz/`

Buffered requests and responses have raw-body limits (V6). The content decoder has
a corpus-backed fuzz target (V2), cooperative scheduling (V7), and a shared
window budget (V8). H1 parser fuzzing remains open.

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). Dominant failure
> classes: **parser safety on untrusted bytes** and **request-smuggling-shaped framing
> ambiguity** (h1's classic risk class).

## 1. Properties

- **HT-1 — Parser totality.** No byte sequence fed to any parse path (h1 wire text, chunked
  framing, h3 frames/varints, QPACK blocks, SETTINGS, cookie/proxy text) panics or reads out
  of bounds.
- **HT-2 — Framing unambiguity (h1).** Message boundaries are determined exactly once:
  conflicting Content-Length/Transfer-Encoding, bare or embedded LF in message lines, malformed
  status codes, unsupported or repeated transfer codings, malformed chunk framing, invalid
  header/trailer fields, and premature EOF are rejected, never reinterpreted — the anti-smuggling
  property. HEAD and 304 responses preserve legal descriptive Transfer-Encoding or
  Content-Length metadata independently, never together, without entering a body-reading state;
  1xx and 204 reject both
  fields, and outbound serialization applies the same status-based no-content/framing policy.
  A present Transfer-Encoding field must contain a coding. Status 205 forbids content but uses
  ordinary HTTP/1.1 framing: zero-length fixed, chunked, and close-delimited forms are accepted,
  while declared or received content fails closed.
  Buffered outbound messages with one `chunked` coding serialize the entire body
  plus the final zero chunk and round-trip through the strict parsers; other
  body-bearing transfer-coding chains fail before I/O. Outbound Content-Length
  values are strict identical decimals, match the exact buffered body whenever
  content is serialized, and are emitted once; HEAD/304 descriptive lengths are
  validated without being compared to the suppressed representation body.
  H1Server tracks pipelined request methods so HEAD responses preserve representation metadata
  without serializing content bytes, with at most 1024 unanswered requests retained. Responses are FIFO: sending without a pending request
  fails, while abandoning or partially writing one response disables later writes on that
  connection. A request declaring Connection: close ends the receive boundary even if a later
  request was already buffered; a response declaring Connection: close likewise disables reuse
  and discards buffered pipelined requests. Valid unsupported transfer codings are typed separately so a
  server can answer 501; malformed framing remains a parse error. Empty RFC list-rule elements in Transfer-Encoding are ignored only up to a
  fixed bound.
  Successful CONNECT responses stop at the header boundary and fail explicitly because H1Client
  and H1Server have no buffered-API tunnel handoff. Non-success H1Client responses use ordinary
  framing and decoding; the unified client's dedicated proxy path instead reports proxy failures
  from their headers without awaiting an optional error body or EOF. Unsupported 101 protocol
  upgrades likewise fail explicitly.
  Each exchange accepts at most 16 interim responses, and
  chunk-size lines have a 1 KiB incomplete-line cap. The parser ignores one leading CRLF before
  a request line and normalizes completed chunked messages to one computed Content-Length after
  removing Transfer-Encoding and Trailer.
  `excessive_chunk_framing_allows_a_terminal_413` exhausts the HTTP/1
  framing budget at the body ceiling. The server can answer 413 and close.
  `only_request_specific_limits_select_an_oversized_request_reset` keeps
  the bidirectional HTTP/1 error out of HTTP/3 request reset selection.
- **HT-3 — Bounded decompression.** `decode_body_chain` composes at most three gzip, Brotli,
  or Zstandard layers and stops before appending beyond the configured final-body ceiling.
  A shared budget charges raw encoded bytes and every layer's output; its limit is four times
  the final ceiling plus 1/64 of that ceiling and 256 KiB of base overhead, bounding cumulative
  input, decoded bytes, and decoder read-ahead.
  Brotli permits its 16 MiB standard maximum; Zstandard retains an 8 MiB floor and uses the
  remaining ceiling-derived window schedule. Aggregate state stays at most 64 MiB per in-flight
  response at the default, and a per-reactor-thread ledger (V8) additionally caps the summed
  Brotli/Zstandard reservations of concurrently in-flight decodes at 256 MiB
  (`DECODER_WINDOW_AGGREGATE_BUDGET`). Up to 64 additional decodes may wait for
  capacity on the reactor. Window-free chains reserve nothing.
  Zstandard-only one/two/three-layer chains
  permit 64/32/16 MiB per layer. Brotli headers are checked
  before ring allocation. Zstandard frames requiring larger windows fail with a typed policy
  error; the non-standard Brotli large-window extension is classified separately as unsupported. Repeated
  field lines form one ordered chain and coding tokens are case-insensitive. Before decoding,
  H1 fixed-length, chunked, and close-delimited responses, the standalone `ChunkedDecoder`, and
  regular H3 DATA payloads share an independent configurable 64 MiB default raw ceiling. H1
  rejects oversized declarations before reading payload bytes; H3 charges aggregate DATA lengths
  from frame headers before full payload arrival. H3 additionally charges frame headers, non-DATA
  payloads, and one retained frame value against an 8 MiB budget, so unknown frames and empty-DATA
  framing cannot grow either the encoded accumulator or decoded frame vector without bound. These
  policies expose typed errors and setters through their client APIs. Buffered server request
  bodies are bounded symmetrically (V6): H1 rejects oversized `Content-Length` declarations
  before payload reads and bounds chunked accumulation per declared chunk, while H3 request
  streams share the role-aware length tracker with request-typed errors and an independent
  request-framing budget; H3 rejections reset only the offending stream with
  `H3_EXCESSIVE_LOAD`, and a stream awaiting its deferred policy reset is never re-surfaced as
  a new request. The decoded
  limit remains an output and decompression-amplification bound, not a complete memory bound: the raw wire body,
  codec state, and final body may coexist. Decoding is cooperative (V7): the decode loop yields
  at raw-input and layer-output read boundaries. The shared 256 KiB slice
  also covers codec metadata, stacked representations, and exact-limit EOF probes.
- **HT-4 — h3 stream discipline.** Uni-stream demux and control-stream framing enforce RFC
  9114 rules (single control stream, SETTINGS-first, reserved-setting rejection, role-specific
  validation of initial/trailer/PUSH_PROMISE/pushed-response fields, no connection-specific
  fields, bounded comma-list parsing that permits only `trailers` as a nonempty request `TE`
  member, malformed request pseudo-header values, missing authority/Host or disagreeing
  `:authority` and `Host`, asterisk-form paths outside OPTIONS,
  client-created push streams, or edge field-value whitespace, and no DATA
  on HEAD/1xx/204/205/304 responses in either
  receive or outbound final-response paths). Content-Length values are identical decimal values,
  legal for the request/status combination, and equal the DATA length except for descriptive
  HEAD/304 metadata; 205 permits only zero. Buffered request/final-response APIs reject CONNECT tunnels because they
  cannot return a live stream handle. Outbound field sections enforce peer
  `SETTINGS_MAX_FIELD_SECTION_SIZE` before mutation. Direct and endpoint-backed
  SETTINGS advertise the shared 256 KiB decoded field-section ceiling; a section
  above it returns the typed local-limit error and resets only that request/response
  stream (`H3_EXCESSIVE_LOAD` server-side, `H3_REQUEST_CANCELLED` client-side)
  without sending `QPACK_DECOMPRESSION_FAILED` or terminalizing the connection.
  Request
  PRIORITY_UPDATE identifiers require the QUIC request-stream ID shape while
  allowing the update to precede the independently ordered request stream. The
  RFC 9218-recommended range check is enforced against the transport's
  peer-visible client-bidirectional stream limit
  (`advertised_remote_bidi_stream_limit`, a constant-time field read):
  identifiers at or beyond it fail with `H3_ID_ERROR`, pre-open in-range
  identifiers remain valid. The endpoint server retains up to 1024 priorities
  for batch scheduling. A loopback test withholds client feedback until a QUIC flush
  leaves STREAM frames queued, then reverses the response priorities and measures
  received service. It also stops one response and verifies the sibling completes.
  Congestion tests withhold feedback through FIN acceptance for batch, buffered
  and streaming responses and for an upload after early response EOF. A direct
  server also sends a response larger than its initial congestion window. The receiver
  verifies the body and FIN without a further sender drive. A second POST exercises
  request reads after STOP_SENDING closes the server's response writer.
  Direct and endpoint tests also stop a response after FIN acceptance with
  a congested send queue. The peer withholds ACKs and both drains finish.
  `stopped_undecided_connect_releases_its_slot_and_preserves_a_sibling`
  checks both read and response attempts on undecided CONNECT streams
  after a stop, then completes a GET through the same driver.
  `cancelled_buffered_request_cannot_reenter_the_driver_at_data` drops a
  buffered read after HEADERS, queues DATA and FIN, then switches the server
  to the driver. The client observes cancellation and a complete sibling reply.
  The direct reader regression also consumes a raw prefix, retries the
  cancelled ID and verifies a sibling reply. The lifecycle variant forces
  a cancellation-capacity refusal before restoring credit for the reset.
  The `bootstrap_windows` tests match the startup budget to the wire encoder,
  reject a one-byte stream window on both peers and exchange a complete
  request and response at the two minimum limits.
  `multiplexed_tunnel_survives_a_blocked_upload_and_its_cancellation` keeps
  CONNECT open, exhausts a POST stream's send credit, completes GET on the
  same connection and checks that repeated tunnel traffic leaves the POST
  blocked. Reading the POST reopens credit before cancellation and tunnel FIN.
  An explicit reset variant rejects an out-of-range code before checking the
  chosen reset code at the peer and continuing the tunnel. Buffered tests read
  a second response before a serial 300 KiB reply. Another case sends a 300 KiB
  POST while the server finishes the 300 KiB reply before reading the upload.
  The same ordering is tested with a complete early response on the POST
  itself and with a 300 KiB push on a previous GET. Cancelling a pending
  read with and without a prefix stops only those response halves and lets
  a sibling finish, including after a forced refusal of both stops.
  A separate 413 case stops the POST after the early reply and checks the
  entire reply plus the next GET. Direct sends are interrupted during the
  initial SETTINGS flush, after a partial response and after FIN acceptance.
  With 64 bytes of stream credit both server paths cancel a push before,
  during and after the promise. Only the middle parent receives a reset.
  The other two deliver their final response to the client.
  Lifecycle tests constrain MAX_DATA during direct setup. Cancellation
  before each preface reuses the same three stream IDs on retry. Cancellation
  after three bytes of the control preface closes QUIC and retires the request.
  Buffered POST cancellation while waiting for credit and while draining an
  accepted FIN resets both requests and leaves a sibling usable. The lifecycle
  build also forces a temporary refusal of both resets.
  A control stream with three bytes of credit cannot append a second
  PRIORITY_UPDATE after the first is interrupted. With credit withheld,
  `blocked_priority_update_wakes_for_earlier_uni_initial_gap` checks
  that a missing type byte closes with `H3_EXCESSIVE_LOAD` first.
  Late FIN tests withhold
  feedback on both server paths and verify that the remaining budget
  expires with the original tail still queued. The remaining time scales
  from 1 s to 3 s with `STARFISH_H3_TEST_PHASE_TIMEOUT_MS`. Both drains
  must time out in less than a fresh send budget. Authenticated traffic on
  the focused connection advances its receive clock without renewing the
  send deadline. With a 64-byte control window, both direct and endpoint
  servers deliver a 600 KiB response. The client reads one byte, completes
  32 priority updates and checks all DATA through FIN. Before allowing
  loss recovery the test checks that the original send queue drained.
  In a reverse-order test the first complete response fills the connection
  window. The second completes first at the reader, which then collects the
  original response after QUIC retires its stream. A blocked POST on a quiet
  socket wakes for an earlier unidirectional stream type deadline.
  Two incomplete response prefixes exhaust a reduced read-ahead allowance.
  A serial server sends a 300 KiB reply between PUSH_PROMISE and the push
  stream. The client checks the push and the entire buffered reply, including
  a retry through the decoded API after a forced timeout at capacity.
  A duplicate SETTINGS frame during a congestion-blocked FIN drain retires
  the exchange. Both finish methods reject retries after the close.
  Tests check the stall deadline, progress refresh, sibling availability and
  rejection of a gap after a raw read of a complete DATA frame. Peer reset
  and lowered body and framing limits stay local to the affected streams.
  The lifecycle build forces refusal of receive-only cleanup and checks error
  delivery before and after cancellation capacity returns. It also refuses
  a reset after a one-shot read times out at capacity. A later drive releases
  the method slot, the peer sees the stop and both siblings complete.
  Explicit abandonment during refusal frees a prefetched prefix. Later
  DATA stays unread while both siblings progress, and a drive after
  capacity returns completes the reset.
  With a serial 300 KiB buffered reply outstanding, standalone and driver
  opens return a local policy error. After collecting the reply, the client
  opens the next consecutive request ID and reads its streaming reply through FIN.
  The HTTP/3 integration and library fixtures accept the same positive
  `STARFISH_H3_TEST_PHASE_TIMEOUT_MS` override for 10 s network phases.
  Lifecycle tests inject a gap before byte zero using an empty non-FIN
  opener or a fragment at offset one. The peer sees a request
  reset while the driver serves two readable siblings in ID order. A shared
  endpoint also receives a late first byte and FIN before the owner checks
  the deadline. A direct owner's `poll()` wakes for a gap on an idle socket
  and retries a refused reset across late delivery. A resolved overdue gap
  triggers one immediate sweep. A refused reset then permits socket waits
  and a successful retry removes the gap. An expired untyped stream
  yields `H3_EXCESSIVE_LOAD` locally and the peer enters draining.
  A stalled direct request reader must reset an older sibling on a quiet
  socket before the peer sends the selected request's remaining bytes.
  A buffered response waiting at capacity also wakes for an earlier
  untyped stream deadline. The streaming upload cases give the writer
  32 bytes of credit. Both a new DATA write and a pending suffix from
  `try_send_data` must wake for the type deadline without further feedback.
  With ACKs withheld after FIN acceptance,
  `client_fin_drain_wakes_for_earlier_uni_initial_gap` checks that the
  type deadline closes the connection before the upload times out.
  In the lifecycle build `direct_response_drain_uses_remaining_send_time`
  also checks that an expired sibling is cancelled during the drain
  and that the original response still reaches FIN when ACKs resume.
  Driver tests exercise both capacity limits, role and field limits, a foreign
  token and client cleanup of an interrupted upload alongside an accepted FIN.
  A three-stream test exceeds the request limit on one handle and the response
  limit on another, then verifies the third body, FIN and method cleanup.
  They also check header expiry during sibling progress, an interrupted lock wait and peer reset on driver
  drop. The lifecycle suite forces a receive-only cancellation refusal after
  FIN and verifies that the peer still reads the entire upload on retry.
  A separate short-write regression cancels a buffered response, verifies its peer
  reset and rejects a batch retry on the same request. The direct connection discards validated priority values. The outbound client path keeps the shape-only check because
  the locally advertised limit does not constrain the client's own future opens.
  Pushed responses require a non-informational final
  field section after at most 16 interim sections, and push promises are restricted to safe,
  cacheable GET/HEAD requests without content. Pending-byte accumulation, retained request
  methods, and unmatched completed pushes are capped
  (`MAX_UNI_STREAM_PENDING_BYTES`, 1024 methods, a 17-entry unmatched-push map,
  a fixed connection-lifetime push-ID range 0..=16 with canonical promise retention,
  and 17 in-flight cancellable outbound push-stream associations that are pruned after
  transport ACK/collection;
  encoded push field-section blocks share a one MiB per-stream cap and completed
  bodies remain under one MiB each). Split-API abandonment queues QUIC
  STOP_SENDING/RESET_STREAM with H3_REQUEST_CANCELLED, suppresses obsolete STREAM
  retransmission, releases method state, and rejects later operations. Tracked request methods
  are capped before stream allocation/exposure. Server accept, poll, flush, and whole-buffer sends
  hold the endpoint lock only for bounded I/O slices; sends keep one overall deadline across lock
  acquisition and transport work and back off idle retries to at most 64 ms. Public
  accept timing setters clamp zero and extreme durations into the inclusive
  one-millisecond through 30-second range before deadline arithmetic. Targeted owner polls and
  other focused operations return the selected connection's original non-timeout
  drive error. Isolated host UDP failures and malformed unauthenticated
  datagrams do not reap the selected handle, so a later operation can retry;
  QUIC bounds repeated non-deadline host failures per handle. Expiry of one
  bounded owner-poll slice remains ordinary no-progress. Critical-stream bootstrap is failure-atomic and terminal after any partial
  creation; failed accepted handles are removed by one coalesced deferred worker using 50 ms
  endpoint-lock slices. Stream-only lock contention retains each pending reset-intent generation
  for a later slice under one nonrefreshing absolute budget rather than dropping it or immediately abandoning a healthy
  multiplexed connection. Dropping the owning H3
  connection converts the work to durable transport abandonment and makes the worker exit. A
  terminal deferred close/reset/flush failure is recorded before handle removal; every later owner operation,
  including a successful targeted flush that raced with publication,
  returns `HttpError::DeferredCleanupTerminal`, whose error source preserves the
  original QUIC failure, and clears every request/push association. A connection
  already in `Closing`/`Draining`/`Closed` makes redundant stream cleanup
  vacuously complete instead of publishing a sticky secondary refusal. A bounded flush timeout stays best effort because the handle and queued work remain available to ordinary endpoint driving. A bounded close timeout removes the handle and is retained as a terminal owner-visible failure. Only the typed pre-mutation cancellation-capacity refusal retains
  the tracked method entry or bounded pre-tracking inbound cleanup intent for an explicit
  direct-driver `abandon_request` retry. Ordinary driving prunes an intent only after live stream
  state and any retained one-shot receive outcome are gone, and
  saturation fails with `H3_EXCESSIVE_LOAD`; permanent cleanup errors release the
  failed bounded state. The endpoint-backed worker uses the same
  retry predicate, requeues the exact reset intent across capacity refusal, and uses bounded,
  connection-focused receive drives to process a capacity-releasing peer FIN or
  RESET_STREAM without an owner poll. Retryable QUIC drive errors may replace
  the pending diagnostic but do not refresh that reset-intent generation's absolute deadline; after reset
  frames are queued, ordinary endpoint driving owns their transmission. Within one pending reset-intent generation, lock-timeout and capacity-refusal retries share capped
  exponential delay and the same nonrefreshing one-second budget. Expiry makes the acquisition
  timeout or typed refusal sticky and the
  worker uses one further bounded interval to acquire the endpoint and abandon locally. If lock
  contention exhausts that interval, it records a durable server-owned abandonment and exits; the
  next owner makes a bounded drain attempt before surfacing the sticky failure, and listener
  endpoint acquisition also drains the fallback. Publishing the fallback immediately sets an
  owner-local tombstone; draining reinforces it through a weak owner reference before consuming
  the global entry, and direct worker abandonment publishes the same state. The owner clears
  HTTP/3 bookkeeping and returns `QuicError::ConnectionDraining` instead of returning a lock
  timeout or reaching an unknown endpoint handle, including when listener drain wins the lock.
  Every owner operation after ordinary endpoint reaping returns
  `ConnectionDraining`, publishes the same local tombstone, and releases HTTP/3 bookkeeping rather
  than exposing an internal unknown-handle diagnostic.
  A handle already reaped by ordinary QUIC close
  or timeout makes queued stream cleanup vacuously complete instead of publishing a sticky
  unknown-handle error. Direct callers retain their
  explicit retry choice. Direct-driver terminal send/read failures preserve the primary error.
  Synchronous cleanup that newly terminalizes QUIC on an invariant failure, or is refused before
  mutation while QUIC remains live, returns `HttpError::Cleanup { cleanup, primary }`; the live
  refusal retains the tracked method or a bounded untracked inbound cleanup intent for
  `abandon_request` retry. Outbound request creation uses `HttpError::RequestCleanup` when the
  allocated ID would otherwise be lost, and `request_cleanup_stream_id()` exposes it for retry.
  Cleanup-specific classifications take precedence and
  otherwise fall back to the primary cause. Send and owner-poll retry delegate to the authoritative
  `QuicError::is_transient_host_io_drive_error()` classification for `TimedOut`, `WouldBlock`,
  and `Interrupted` readiness causes; a fatal QUIC
  cleanup cause prevents fallback to a retryable primary operation. Neither diagnostic is copied into a transport
  close reason, and no second application close is attempted after
  QUIC is already terminal. Endpoint-backed deferred cleanup returns the
  initiating error first and checks for a later terminal cleanup result both at owner-operation
  entry and after endpoint-lock acquisition.
  Cleanup releases the failed method and, after terminalization,
  every request/push association. An
  impossible receive-state invariant failure during request cleanup terminalizes
  QUIC in release builds, clears all outstanding request/push bookkeeping, and
  returns the connection-terminal cleanup error synchronously for direct connections or on every
  later owner operation for endpoint-backed deferred cleanup. Direct and endpoint-backed paths
  both require that the cleanup transitioned a previously live connection; an
  error observed after QUIC was already terminal preserves unrelated bookkeeping.
  An already-retired transport stream still releases method state. CANCEL_PUSH is client-to-server:
  clients send it only for observed push IDs, servers cancel any associated outbound QUIC stream,
  process every queued cancellation, and return a newly triggered QUIC invariant
  failure without attempting a now-moot targeted flush. Otherwise a reset-flush
  failure precedes an individual stream-cleanup error. Clients reject a server-sent frame with
  H3_FRAME_UNEXPECTED. New promises require a parent request that still awaits its final response. A promise or stream racing with cancellation is validated and discarded as its first
  delivery, while true reuse fails closed.
  RFC 9114 and RFC 9204 connection-wide violations yield typed `HttpError::H3Connection`
  values, terminalize the direct or endpoint-backed transport, and best-effort
  transmit the same application close code. A retryable request-stream
  cancellation-capacity refusal stays secondary and cannot suppress that close
  while QUIC remains live. Structural frame, excessive-load,
  and QPACK decompression/encoder/decoder failures retain their assigned code. A failed local
  QPACK critical-stream flush after instructions leave the codec terminalizes with
  `H3_INTERNAL_ERROR` rather than continuing with divergent compression state.
  Message-scoped violations yield typed `HttpError::H3Stream` values; inbound
  stream cleanup retains `H3_MESSAGE_ERROR`, while local cancellation uses
  `H3_REQUEST_CANCELLED`. A peer `RESET_STREAM` observed by a request/response
  message reader is
  mapped to typed `HttpError::H3PeerStreamReset`, whose peer application code
  remains programmatically inspectable but cannot be reflected into locally
  emitted cleanup; that cleanup uses `H3_REQUEST_CANCELLED`. Local receive cancellation
  retains its locally selected application code, and other QUIC failures remain
  `HttpError::Quic`. Direct and endpoint-backed message readers check
  QUIC receive-half liveness after zero progress and reject a terminal half
  immediately even while the independent send half remains live. Invalid-state
  lifecycle regressions require both the
  `starfish-http/lifecycle-test-support` feature and the
  `starfish_quic_unstable_test_hooks` compiler cfg; feature unification alone
  cannot expose the QUIC corruption hooks in production artifacts. Hook-free
  loopback UDP/TLS worker, tombstone, and accept-timing tests run in the default
  library-test lane; only scenarios that invoke corruption hooks use the double
  gate. Debug and release lifecycle test/Clippy lanes exercise those gated cfg
  projections as well as the shared networked cleanup paths.
- **HT-5 — Header hygiene.** Set-Cookie parsing and proxy replies never inject state across
  connections; cookie domain/path matching follows the spec's suffix rules.

### HT-1 scope: the untrusted-parser inventory

Every untrusted-byte parse entry point (the fuzzing work-list; ✅ = fuzzed today):

| Entry point | Format |
|---|---|
| `h1/parser.rs`: `parse_request_line`, `parse_status_line`, `parse_header_line`, `read_body`, `parse_chunk_size`, `read_chunk_data`, `parse_chunk_data_terminator`, `parse_chunk_trailer` | HTTP/1.1 request + response wire text — **top gap** |
| `h1/chunked.rs::ChunkedDecoder` (`decode`, `read_size`, `read_data`, `read_data_crlf`, `read_trailer`) | chunked transfer-encoding |
| `h3/frame.rs::H3Frame::decode` ✅, `decode_all_frames_at_eof`, local `decode_varint` | HTTP/3 frames + varints |
| `h3/qpack/decoder.rs::decode_header_block` ✅ | QPACK header blocks (via external `qpack` crate) |
| `h3/connection.rs`: `validate_settings`, uni-stream type demux, control-stream frame loop | H3 control-stream framing |
| `h3/server.rs`: per-uni-stream varint + pending-byte accumulation | uni-stream demux (capped by `MAX_UNI_STREAM_PENDING_BYTES`) |
| `content_coding.rs::decode_body_chain` ✅ | gzip/Brotli/Zstandard of untrusted bodies — final output, layer depth, cumulative bytes, and Brotli/Zstandard windows are bounded |
| `client.rs`: `parse_set_cookie`, `ProxyConfig::parse`, `establish_socks5_tunnel` replies | header text, proxy URI, SOCKS5 protocol |

## 2. Current validation

- `tests/h3_bench_profiles.rs` checks the HTTP/3 workload selection, bounds,
  nearest-rank latency percentiles and application byte accounting in ordinary
  tests. Run `cargo test -p starfish-http --test h3_bench_profiles -- --ignored`
  to exercise the [loopback benchmark](benchmarks.md), including multiplex
  slot refill and delayed MAX_STREAMS. It checks status, both payloads and
  stream completion for every exchange. The CLI dispatch is also compiled
  through the integration test. Check the opt-in entry point explicitly
  with `cargo clippy -p starfish-http --bench h3 -- -D warnings`.
- `fuzz/` (cargo-fuzz): `h3_frame_decode`, `qpack_decode`, and `content_decode` (V2, with a
  committed seed corpus replayed by an ordinary unit test).
- Unit tests across h1/h3 modules — valid-input-weighted sampling.
- HT-3: bounded-reader unit regressions cover exact-limit and zero-limit behavior, limit+1
  rejection without response mutation, all three decoders, large multi-chunk output, stacked
  coding (including large near-ceiling success), repeated field lines, raw-input and cumulative-budget
  propagation, case-insensitive tokens, layer depth, multi-member gzip and trailing-garbage
  handling, interrupted reads in both the final and budgeted readers, single-layer
  interoperability, aggregate Zstandard window bounds, window-policy preservation across
  concatenated Zstandard frames, and public H1, H3, and
  unified-client paths (including healthy-connection reuse after typed policy failures).
  V6 raw-body regressions cover H1 Content-Length rejection before payload reads, aggregate
  chunked and close-delimited accumulation, standalone `ChunkedDecoder` exact-boundary and
  limit+1 behavior across incremental output drains, HEAD metadata behavior, H3 DATA frame-header
  accounting across fragmented and multiple frames, zero-length DATA and unknown-frame
  framing floods with retained frame metadata charged against the framing budget, forbidden-frame
  rejection from complete headers before payload decoding, and public unified-H1/H3 client paths
  for identity, compressed wire bodies, and configurable H3 framing limits. The raw, framing,
  and decoded limits are exercised independently so each retains its typed failure.
  V7 cooperative-decode and V8 aggregate-window regressions cover ledger charge/release
  accounting (`window_reservations_are_charged_and_released_on_the_thread_ledger`),
  response preservation on exhausted capacity outside the reactor
  (`exhausted_ledger_outside_reactor_preserves_response`), five concurrent
  successful decodes sharing four reservations, and unrelated
  reactor work progressing during a large decode
  (`unrelated_reactor_work_progresses_during_a_large_decode`).
  The `content_decode` fuzz target (V2) additionally asserts the no-mutation, final-size,
  depth, and ledger-balance properties on arbitrary inputs.
- HT-2: unit regressions cover strict CRLF chunk framing, unsigned hexadecimal chunk sizes,
  strict CRLF start/header lines (including embedded-LF rejection), exact three-digit 100–599
  response status codes, exact field names, unsigned Content-Length values,
  malformed chunk extensions and trailer names, oversized trailers, unsupported/repeated
  transfer codings, framing-relevant Transfer-Encoding plus
  Content-Length conflicts at every request/response split boundary, descriptive HEAD/304
  metadata, every split boundary for
  valid trailers, and bytes beyond a completed response. The standalone chunked decoder shares
  the same grammar. HEAD/304 transfer-coding metadata, explicit 101 rejection, non-reusable
  header-only CONNECT errors with delayed bodies, and the server's one closing response after a
  terminal parse failure have targeted regressions. Differential fuzzing remains planned. HT-5
  has unit tests only.

### H1 checks

Run these focused checks from the workspace root for the
[HTTP/1.1 client and server guide](http1.md). The runnable doctest and the
integration tests require TCP loopback access and a working Starfish reactor
backend. On Linux the default backend must be able to create an `io_uring`
instance. A container can allow loopback sockets while blocking that operation.

```sh
cargo test -p starfish-http --doc h1
cargo test --release -p starfish-http --doc h1
cargo test -p starfish-http --lib --test h1_integration --test http_client_integration -- --skip h3::
cargo test --release -p starfish-http --lib --test h1_integration --test http_client_integration -- --skip h3::
```

The H1 module includes the guide directly during doctest builds. The doctests
run the two-POST loopback example and type-check the HTTPS configuration and
accept helpers. The [targeted review](../../.claude/commands/review-changes.md)
runs both through the ordinary package tests in debug and release. Check
that both `h1` examples appear in each profile's rustdoc results.
The [CI workflow](../../.github/workflows/ci.yml) uses `cargo nextest run`
for HTTP tests and skips these doctests. Run the `--doc` commands above
when changing the guide or the APIs it uses.

The library selection includes H1 parsing and framing, client policy, pooling,
errors and content decoding. [The TCP round trip](../tests/h1_integration.rs)
sends a GET and a POST over one accepted connection with all three timeouts
enabled. Loopback peers also stall before sending, inside headers, in a
fixed body, before the end of chunk trailers and between requests.
Mock streams check the same monotonic start across reads, cancellation,
`100 Continue` and chunk trailers. They verify ordered replies after a
pipelined timeout and terminal cleanup on a timed-out Continue write or flush.
An ignored leading CRLF preserves the idle deadline at every read split.
The first request still uses the header clock, and EOF after a lone CR
remains an incomplete request.
The paused Continue test backdates the body clock during an earlier
reply and checks expiry on receive resumption before any Continue bytes.
[Client integration tests](../tests/http_client_integration.rs)
cover HTTPS, proxy negotiation, redirects, cookies, `100 Continue`, body limits
and whether a connection can be reused after an error. The
[server unit tests](../src/h1/server.rs) check that a mock read cancelled
before consuming more bytes can resume, while cancellation during the write
or flush of an automatic `100 Continue` prevents reuse. The focused commands
skip H3 tests while still building the library. Run the full package gates for
implementation changes.

The library tests exercise both CONNECT parser entry points at every split
of successful HTTP/1.0 and HTTP/1.1 replies with tunnel bytes attached.
They check that 1xx and 204 responses reject forbidden framing fields before
decoder selection and that a failed request extraction preserves the HEAD
method for error handling. Response extraction succeeds once for each body
framing mode and preserves connection metadata. A full pool key with a live
entry followed by an expired sibling retains both healthy connections on
return. A full pool of 64 idle connections survives a valid HTTPS response
followed by a corrupt TLS record. An in-memory TLS peer delivers both
records in one read while the real TCP socket stays quiet. This exercises
the pool admission check independently of TCP segmentation.
The client test checks that HTTP permits reuse but the transport probe
rejects the saved error. The server delivers the request once and retires
the connection on the next receive. Redirect chains
distinguish `Range` from upload metadata through
method changes and subsequent hops.
At both cookie count limits, sending and replacing cookies must refresh their
eviction priority without changing header order. Plaintext responses must preserve Secure cookies
even if this means refusing a new entry. A 4,096-byte deletion that exceeds
the storage limit with its implicit domain and path still expires the matching
cookie. An oversized field or an insecure overlay must leave it intact.
The tests also cover split transfer-coding lists, HTTP/1.0 persistence,
canonical lengths, terminal parser states and the chunk framing floor, scaling
and exact boundary. Tests reject transfer coding even as HTTP/1.0 HEAD or
304 metadata. A loopback client reuses a persistent HTTP/1.0 socket after
a fixed-length reply, rejects a transfer-coded reply on it and sends the
next request on a new socket. Split Keep-Alive fields exercise the first
valid timeout and remaining request count after malformed hints.
Buffered HTTP/1.1 and HTTP/3 tests check the identity default for Range,
explicit encoding overrides and coded 206 responses. The TCP loopback test
checks the header sent by `HttpClient`. Other cases cover cookie limits,
the peer timeout margin, idle eviction and replacement of sockets with
queued data or EOF. The direct client must reject a send after the peer
cutoff without writing bytes. The pooled POST regression advances idle age
after pruning and, in a separate case, after encoding but before the first
write. It checks that only the fresh socket receives the request
and that EOF after sending the POST on a live socket propagates without replay.
Returning a connection after decoding has consumed its local idle budget
must leave a healthy entry in a full pool key available for checkout.
Global eviction must find the oldest activity
even when connections return out of order. Setup and request timeouts
retain their monotonic start across partial writes and flush. The `terminal_and_tls`
integration cases verify ALPN before an HTTP write, including a CONNECT
tunnel. They send a 32 KiB upload against an eight-byte limit and require
the client to see the full 413 reply followed by clean EOF over TCP and TLS.
The scripted shutdown test measures the time spent in the write half-close
and two positive reads. Each following read, including the one that reports
EOF, must receive a budget reduced by at least the previous operation's cost.
Another peer keeps its write side open to check that a pending drain times out
when the backend completes cancellation. This test cannot guarantee a return
time if the backend fails to submit cancellation.
The HTTPS integration test verifies that the default ticket count is positive,
negotiates TLS 1.3 and serves two requests on one accepted connection.
A separate [client test](../src/client.rs)
sends a record fragment after pooling. It checks that the TLS reader holds
the fragment and TCP is quiet, then requires the next request to complete on
a newly accepted connection while the original socket stays open. A separate
thread owns the old peer during checkout and closes it after ten seconds
if the test stalls. The 500 ms read must return `TimedOut`. EOF from the
watchdog fails the test.
The pooled POST test makes a connection expire or queues a stale 408 after
encoding. The old peer must receive no request bytes. The replacement peer
must receive the POST. A failure after writing still reaches the caller.

## 3. Planned artifacts

- **V1 — fuzz the h1 stack (HT-1, HT-2).** `RequestParser`/`ResponseParser::feed` with
  *split-point fuzzing* (same bytes, arbitrary feed boundaries — incremental parsers fail at
  boundaries), `ChunkedDecoder`, `parse_chunk_size`. The top gap in the crate.
- **V2 — fuzz `content_coding::decode_body_chain` (HT-1, HT-3).
  IMPLEMENTED** — `fuzz/fuzz_targets/content_decode.rs` drives the hidden
  `fuzz_decode_response_input` hook, which runs the full cooperative decode on a reactor and
  asserts the final-size, layer-depth, no-mutation-on-error, and aggregate-window-ledger
  bounds on every input. The `content_decode_fuzz_corpus_contains_expected_seeds` test checks
  the committed seeds on every run. To regenerate them from the workspace root, run
  `STARFISH_WRITE_CONTENT_DECODE_CORPUS="$PWD/starfish-http/fuzz/corpus/content_decode" cargo test -p starfish-http --lib content_decode_fuzz_corpus_contains_expected_seeds`.
  The corpus covers all three codings, stacked
  chains, exact/over final-size limits, repeated field lines, case-insensitive and unsupported
  tokens, over-depth chains, window-policy rejection, and truncation; the
  `committed_content_decode_corpus_replays_clean` test replays it in every ordinary test lane,
  and extended sanitizer fuzzing is a manual Linux verification step.
- **V3 — fuzz remaining text parsers (HT-5)**: `parse_set_cookie`, `ProxyConfig::parse`,
  SOCKS5 reply handling.
- **V4 — h1 differential corpus (HT-2). IMPLEMENTED** —
  `framing_corpus_compares_requests_and_responses_at_every_split` replays
  each case through both parsers at every byte boundary. It checks the exact
  end of accepted messages and distinguishes malformed framing, unsupported
  codings and invalid chunks. Cases cover repeated lengths, CL/TE conflicts,
  bare LF, split coding lists and chunk extensions. The expected outcome for
  a final non-chunked coding differs between requests and responses.
- **V5 — Kani panic-freedom** on the small leaf parsers (varints, chunk-size, status-line)
  as the exhaustive complement.
- **V6 — bound buffered server request bodies. IMPLEMENTED** —
  `RequestParser::with_max_raw_request_body_size` / `H1Server::set_max_raw_request_body_size`
  reject oversized `Content-Length` declarations before payload reads and bound chunked
  accumulation per declared chunk; the role-aware `MessageStreamLengthTracker` charges H3
  request DATA from frame headers (plus an independent request-framing budget) for both
  `H3ServerConnection` and the direct `H3Connection` server role. Rejections are typed
  (`RawRequestBodyTooLarge` / `H3RequestFramingTooLarge`), stream-scoped on H3
  (reset `H3_EXCESSIVE_LOAD`, connection reusable), and answerable once on H1.
- **V7 — make content decoding cooperative. IMPLEMENTED** — see HT-3:
  the decode loop yields after bounded metered work slices while preserving every HT-3 limit
  and the no-mutation-on-error contract.
- **V8 — bound aggregate decoder-window state. IMPLEMENTED** — see HT-3:
  a per-reactor-thread ledger caps concurrent Brotli/Zstandard window reservations at 256 MiB
  with bounded waiting before codec allocation.

The ordinary HTTP library tests run the V4 framing corpus and replay the
V2 decoder seeds. Rerun V4 for HTTP/1 parser changes. V1 remains open for
parser fuzzing with arbitrary inputs and feed boundaries. Once V1 is in
place, add a fuzz target with each new externally reachable parse path.

## 4. Non-goals

- QUIC transport correctness (starfish-quic), TLS (rustls via starfish-tls), the external
  `qpack` crate's internals (fuzzed only through our wrapper).
