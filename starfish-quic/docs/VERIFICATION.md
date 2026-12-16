# starfish-quic — Verification

**Status:** NOT STARTED — properties defined; fuzzing is the top gap
**Crate:** starfish-quic
**Key files:** `src/connection.rs`, `src/stream.rs`, `src/packet/`, `src/frame/`, `src/server.rs`

> Per-crate instance of [docs/VERIFICATION.md](../../docs/VERIFICATION.md). Dominant failure
> classes: **parser memory safety on attacker-controlled datagrams** and **RFC conformance**.
> Interleaving tools are irrelevant here — the crate is a single-threaded state machine.

## 1. Properties

- **QC-1 — Parser totality.** No sequence of bytes delivered to any datagram-reachable parse
  path panics, overflows, or reads out of bounds. Applies to every entry in the parser
  inventory (root VERIFICATION.md §4.3): headers, per-type fields, varints, PNs, transport
  params, all frame bodies, tokens, HP/AEAD paths, the coalesced-datagram loop.
- **QC-2 — Bounded state per unauthenticated peer.** Before address validation/handshake
  completion, per-peer memory is bounded: CRYPTO reassembly caps, path-state eviction,
  connection cap dropping Initials statelessly. No datagram pattern grows server state
  unboundedly. Trace diagnostics for repeatable unauthenticated discard paths are
  constructed only after the trace flag is enabled, so the disabled production path
  performs no per-datagram diagnostic allocation or error-chain rendering.
- **QC-3 — Table 3 conformance.** Frames are accepted only in packet types where RFC 9000
  Table 3 permits them; violations produce the specified connection errors.
- **QC-4 — State-machine legality.** Connection and per-stream send/recv machines never take
  an undefined transition; events in illegal states produce errors, not panics or silent
  acceptance. A fresh peer reset uses `Reset Recvd` while its notification is
  observable. When that reset supersedes an unread cancellation of a live
  receive side, the receive side remains in its existing `ResetRead` state and
  liveness instead follows the replacement peer-reset code. A completed-data
  `DataRecvd`/`DataRead` side ignores a later reset after final-size validation,
  so a local cancellation installed there remains observable. Public
  abandonment has already reached `ResetRead`; direct recovery from a discarded
  `ResetRecvd` state is a defensive path for internally inconsistent state and
  still preserves the same final-size and flow-control checks.
  `StreamManager::get_mut`, direct `StreamState` field access, and
  connection-owned manager mutators are crate-private; crate-internal
  state-machine code uses validated transitions, and
  `QuicConnection::inspect_stream_receive` supplies a publicly nameable
  read-only snapshot. Canceled local
  bidirectional streams retain receive accounting until a peer
  final size is known or the connection closes, with at most 1024 such unresolved
  local cancellations accepted at once. Cancellation and explicit abandonment
  at that bound return `QuicError::CancelledReceiveCapacityExhausted` without
  mutating the stream or connection; the caller chooses the terminal policy.
  Post-cancel bytes remain charged to the
  enforced receive limits and advance connection-level `MAX_DATA` so unrelated
  streams retain liveness, but cannot trigger per-stream `MAX_STREAM_DATA`
  growth. Flow-control tests also withhold reads, repeat BLOCKED hints and
  replay a peer reset after a final-size increase. They verify that only
  consumed or discarded offsets replenish credit and each is counted once.
  `receive_windows_match_peer_credit_on_listener_and_endpoint` negotiates
  asymmetric limits, checks short writes at both levels and inspects the local
  receive limits for both bidirectional roles and incoming unidirectional
  streams. Zero and oversized values fail before any socket is bound.
  `default_server_windows_bound_unaccepted_streams_and_leave_control_credit`
  fills 100 readable request windows, counts 1,600 KiB of buffered payload
  and checks that a control stream and a selected reader can still progress.
  It also verifies the default endpoint's total advertised credit.
  `rejected_early_writes_must_fit_final_credit_before_replay` checks
  queued and in-flight writes under reduced aggregate credit, reduced stream
  credit and reduced stream counts in each direction. Exact fits replay
  once. `accepted_early_writes_exceeding_final_credit_are_a_protocol_violation`
  checks a reduced stream window after acceptance and verifies that the
  client closes without replay.
  `aggregate_credit_error_precedes_reassembly_capacity` checks error
  precedence without committing a final size or charging the rejected data.
  `endpoint_receive_turn_advances_the_same_gap_clock_for_both_owners`
  checks that a shared receive advances both owners' gap timers.
  `idle_owner_time_does_not_age_waiting_or_resolved_initial_gaps`
  distinguishes a pause between drives from a wait on the receive socket.
  Incoming stream discovery skips out-of-order fragments beyond a gap,
  reports a contiguous sibling, then exposes the original stream when its
  missing bytes arrive. Empty FIN and reset notifications remain visible.
  The initial-gap iterator retains the original time on duplicate fragments,
  includes a unidirectional FIN beyond a gap and excludes local streams,
  abandoned streams and later gaps after reading starts. Byte zero or an
  empty FIN freezes the duration through duplicate arrivals until consumed.
  Empty non-FIN openers on peer streams in both directions start one
  timer. Duplicate openers preserve it and byte zero or empty FIN clears it.
  The default-window regression charges 100 idle peer streams, reads three
  windows on a local bidirectional stream and receives peer control bytes.
  A small-window case checks both updates short of exhaustion without hints.
  Local receive cancellation is reported once as a typed terminal
  error, but an unread notice does not block stream retirement. Whole-buffer
  sends preserve partial progress and defer FIN across short writes under one
  finite default or caller-provided overall deadline. A scripted sender
  processes 512 authenticated receives ahead of credit in one poll under
  one deadline without entering idle backoff. Failure after partial
  acceptance returns `QuicError::StreamSendIncomplete` with the accepted prefix
  length and underlying cause, so it is never blindly retried from byte zero.
  A cancelled whole-buffer send with zero or three bytes of credit checks
  the caller's progress count against the stream offset, then submits only
  the remaining suffix with FIN.
  Once final size has been validated and both
  halves are terminal, ordinary streams retire without a lifetime cap; RFC 9000
  permits later frames for an already-closed stream to be ignored. Independent
  histories retain unread local-cancellation and peer-reset notifications for
  up to 1024 retired receive IDs per error class. At either bound, additional
  terminal streams carrying that error class remain live until their notices
  are consumed, while ordinary streams still retire and replenish peer stream
  credit. New local bidirectional opens return
  `QuicError::RetiredReceiveCancellationCapacityExhausted` or
  `QuicError::RetiredReceiveResetCapacityExhausted` while the corresponding
  history is full, so replacement streams cannot grow retained live state. A
  peer RESET_STREAM remains observable exactly once through cancellation of a
  live receive side and GC and supersedes that unread local notice. A
  completed-data receive side retains its local notice instead. Once a terminal
  notice is observed or discarded, a later reset resolves final-size accounting
  without creating a second notice.
  `drain_retired_stream_errors` provides a bulk recovery
  path when the application no longer retains those stream IDs and releases
  both independent notification histories. Explicit
  `abandon_stream` cleanup preserves transport
  final-size accounting but suppresses typed receive notifications that the
  higher layer has elected never to read, so repeated request abandonment
  cannot fill the 1024-entry history. Once final size is known, the discarded
  receive half becomes GC-eligible and replenishes peer stream credit when the
  independent send half is also terminal. The abandonment result is `true`
  when the call changes receive state or notification policy, discards a
  retained notification for an already-retired stream, or queues new send-side
  reset work. It is `false` when an already-retired stream has no retained
  notice, or both halves require no new state, policy, or wire work. Low-level callers use
  `is_stream_receive_active` to distinguish terminal `(0, false)` from
  backpressure. Live or GC-retired one-shot terminal notifications keep the
  predicate true until consumed. `QuicStream` maps only a notification-free
  `DataRead` state to `AsyncRead` EOF and maps notices it observes to
  `io::ErrorKind::ConnectionReset`, latching that exact terminal error for later
  reads through the same adapter value. If the notice is consumed elsewhere or
  the adapter is reconstructed, live or recently GC-retired reset classification
  still produces `ConnectionReset`; a recent clean retirement remains EOF.
  One keyed bounded history retains independent 256-entry clean and 1024-entry abnormal quotas with
  per-class FIFO indexes for amortized constant-time oldest eviction, so ordinary
  concurrent stream churn does not age a valid EOF out sooner than reset evidence
  and clean churn cannot evict recent reset classifications. On defensive FIFO/count
  divergence, the keyed map remains authoritative: transport rebuilds that class's
  FIFO/count metadata and retries oldest eviction. Only a second post-rebuild miss
  omits the new classification without exceeding its quota; reconstruction then
  reports conservative `UnexpectedEof`. Any outcome evicted
  from its history fails closed as `UnexpectedEof`. Both adapter
  classification and transport GC treat `DataRead` as clean only with a
  known final size, a receive offset exactly equal to that size, and an empty receive
  buffer; reset states always retire as abnormal. The keyed bounded history
  retains both classifications under independent quotas for recently retired
  receive streams. Connection teardown and fatal connection-drive failures are
  latched independently on read and write paths as `ConnectionAborted`; fatal
  drive failures enter peer-visible transport closing when keys exist and fall
  back to abandonment otherwise. Host readiness I/O remains non-terminal and
  preserves its kind; other host-I/O failures preserve their kind and consume
  a three-strike unmanaged-adapter budget reset by a successful datagram send.
  Exhaustion abandons locally. Malformed inbound datagrams carry an
  `UnauthenticatedDatagram` wrapper so they remain recoverable one-shot `Other`
  errors on directly driven connections without making local packet
  construction retryable. Endpoint routing discards those pre-authentication
  failures without removing the DCID-selected connection; output queued by an
  earlier authenticated packet in the same coalesced datagram is still flushed.
  Authenticated violations credit the attributable datagram before returning,
  so an unvalidated path can use the resulting anti-amplification allowance to
  enter `Closing` and flush the exact transport code when keys are available;
  deterministic local construction failures remove the handle, and
  repeated non-readiness host-I/O failures without an intervening successful
  datagram send exhaust a configurable finite per-handle budget. `TimedOut`, `WouldBlock`,
  and `Interrupted` readiness failures and the typed caller-requested deadline
  sentinel neither reset nor consume the streak; a successful no-op flush does
  not reset it, while an actual datagram send advances a monotonic generation
  and resets it. `QuicError::is_transient_host_io_drive_error()` is the
  authoritative cross-layer classification for those readiness failures and
  follows a host-I/O cause through `StreamSendIncomplete`. Managed flushes
  apply the current CID and accept-readiness
  snapshot before returning on success, retained error, and already-expired
  requested deadlines. An accepted Connected handle retains its
  announcement marker, so later endpoint maintenance cannot enqueue it for a
  second owner; leaving Connected revokes a still-queued announcement.
  Deferred native errors replay from their OS code, the requested-deadline
  sentinel preserves its retry provenance, and other contextual errors replay
  their captured kind and diagnostic. Other non-notification stream-operation
  errors remain `Other`. Empty adapter reads and writes are no-op `Ok(0)`
  operations; an empty read consumes neither buffered data nor terminal state.
  Positive adapter writes receive one best-effort connection drive.
  Non-terminal readiness failures return the accepted prefix and retain their
  diagnostic for the next non-empty write, flush, or close only while that
  stream still has queued STREAM data, so a timeout cannot invite a duplicate
  retry. A readiness error after the drive already drained those frames is not
  carried into the next operation. Fatal protocol/connection failures enter peer-visible
  `Closing` when packet-protection keys permit a close frame, fall back to local
  abandonment otherwise, and latch sticky `ConnectionAborted`; the accepting call still returns its
  byte count and the next operation reports the failure. A later non-empty
  write, flush, or close is therefore mandatory before the caller treats the
  accepted prefix as delivered; immediate adapter drop gives up that signal.
  Flush drives bytes
  retained after a retryable failure first. A successful drive that leaves no
  queued STREAM frames clears the older readiness diagnostic, including one
  recorded after those frames had already drained; a malformed-datagram
  diagnostic remains observable once, and a failed drive reports its current
  error. Non-terminal readiness I/O
  preserves its kind and is consumed after that report. `close` queues and
  drives FIN before reporting an older retryable error. A failed FIN submission
  or drive instead reports its current failure and retains the older diagnostic
  until a later successful drive, without resubmitting FIN, so deferred
  diagnostics cannot rotate one generation stale or strand a
  live send half. Successful drive completion is latched, making every later
  close on that adapter an immediate no-op. A reconstructed adapter treats a
  GC-retired send half as already closed and never recreates FIN.
  Receive reassembly drops retransmitted ranges below `recv_offset`, so
  consumed bytes cannot reappear after clean FIN. A deterministic 256-seed
  property regression feeds arbitrary valid overlaps, duplicates, arrival
  order, and interleaved reads before completing the range. After each
  operation a byte-array model checks every unread byte and hole, the read
  offset and the separation of stored ranges. Every case must
  preserve the payload, empty the reassembly map, and reach clean EOF without
  the defensive connection-close path. Boundary tests check duplicates
  and bridging at the per-stream range limit, rejection before FIN and
  credit changes, and recovery of connection capacity after reads, resets
  and abandonment. Reverse delivery retains one range and partial reads
  reproduce the full payload. A terminal notification
  attached to an internally non-terminal receive
  state, an unproven `DataRead`, or an impossible `ResetRecvd` without a notice
  leaves stream state intact and closes the connection through a peer-visible
  transport close with an internal error instead of stranding a non-retirable
  stream or reporting unproven EOF. The local result is the distinct
  `QuicError::InternalInvariant` classification; the detailed diagnostic remains local and
  the wire close reason is empty. Transport GC cannot initiate that owner-level
  close, so it retains an unprovable `DataRead` stream and its `MAX_STREAMS`
  credit until an owner-facing receive API exposes the failure or connection
  teardown discards the state. Exhausting the unresolved-final-size
  ledger returns `QuicError::CancelledReceiveCapacityExhausted` without mutating
  the stream or connection for either cancellation or abandonment, so the caller
  chooses whether to retry after peer final-size progress, close, or abandon the
  entire connection; repeated per-stream abandonment cannot release the ledger.
  Deadline-bounded direct and endpoint
  close APIs bound pacing and socket readiness; endpoint close failure removes
  only the affected handle. Relative whole-buffer send
  deadlines use monotonic elapsed time and expire even under continuous
  unrelated endpoint traffic; pacing, target-specific flushes, and UDP socket
  readiness consume that same budget, expiry is checked before mutation, and
  zero-progress retries back off to 64 ms. Terminal reactor shutdown interrupts
  a zero-progress whole-buffer retry with `ReactorShutdown` and bypasses an
  already-parked pacing delay for one best-effort datagram send. A targeted endpoint operation returns the
  original connection error. Unrelated work shares the caller budget and
  isolates its own errors. `background_flush_observes_wall_steps_and_monotonic_cutoffs`
  steps the caller clock in both directions after slice selection. Check the
  original absolute deadline and the earliest monotonic limit at pacing and
  UDP handoff. Unbounded drives preserve unbounded background flushing.
- **QC-5 — Recovery soundness.** Loss detection never declares an acked packet lost;
  persistent congestion accounts for packets acked in earlier rounds; congestion window
  arithmetic never underflows/overflows.
- **QC-6 — Token integrity.** Retry/NEW_TOKEN validation accepts only tokens this endpoint
  minted (HMAC), and reset-token comparison is constant-time-ish (no data-dependent
  short-circuit).

### QC-1 scope: the untrusted-parser inventory

Every datagram-reachable parse entry point (the fuzzing work-list):

| Entry point | Format |
|---|---|
| `packet/header.rs::parse_header` (+ `parse_long_header`, `parse_short_header`, `from_bits`) | long/short packet headers — first touch of a datagram |
| `packet/mod.rs`: `decode_varint`, `decode_packet_number`, `parse_transport_parameters`, `ConnectionId::from_slice` | varints, truncated PNs, transport params, CIDs |
| `packet/{initial,handshake,zero_rtt,retry,one_rtt}.rs` field parsers | per-type packet fields (incl. `one_rtt_pn_offset` arithmetic) |
| `packet/retry.rs`: `verify_retry_integrity_tag`, `validate_retry_token`, `validate_new_token` | Retry integrity + stateless tokens — server-side, pre-handshake, highest exposure |
| `frame/mod.rs::decode_frames` + `frame/{ack,stream,crypto}.rs` decoders | all frame bodies (ACK ranges/ECN, STREAM flag combos, CRYPTO offsets) |
| `crypto/header_protection.rs::remove_header_protection`, `crypto/aead.rs::decrypt_packet` | HP mask removal, AEAD open |
| `connection.rs`: `process_datagram*`, `process_packet`, `is_stateless_reset` + CRYPTO reassembly | whole-datagram loop (coalescing, reset sniff) — best single harness |
| `server.rs`: Initial parse-before-route, `evaluate_initial_token`, `version_negotiation_ids` | endpoint-level pre-connection parsing |
| `transport/connection_id.rs` | peer-issued CIDs, retire sequences, reset-token matching |

## 2. Current validation

- The `QuicEndpoint` usage doctest compiles the public bind, accept and
  greeting loop with `no_run`. Running that loop would wait for clients.
- `quic_bind_uses_one_platform_receive_queue_per_socket` compares the
  client, listener, endpoint and a cloned handle against the local OS
  setting, including the Windows request for 256 KiB.
- `windows_recv_buffer_shortfalls_are_diagnostic_only` checks the requested
  256 KiB independently of the policy constant. It verifies trace output
  for a refusal and a capped grant, and silence for two sufficient grants.
  `windows_bind_survives_failed_receive_buffer_trace` injects a broken
  output writer and receives a datagram through a cloned socket after bind.
- For throughput checks, repeat the
  [HTTP/3 bulk profiles](../../starfish-http/docs/benchmarks.md)
  on native Windows at 65,536 and 262,144 bytes of stream credit. Vary
  `--client-window` for download and `--server-window` for upload. Keep
  128 requests of 256 KiB after four warmups, and compare p95 and throughput
  per run. The benchmark flags control QUIC credit, not `SO_RCVBUF`.

- `standalone_poll_rearms_a_stale_timer_and_services_queued_input` leaves
  a probe timer due across polls. Check the 1, 2 and 4 ms intervals on
  actual timeouts, allowing a poll to skip a receive after a scheduling
  delay. Check that the task yields, another timer and the caller can
  wake it sooner, and a datagram resets the delay.
- `paced_first_send_cannot_restart_an_expired_idle_timer` holds the
  first ACK-eliciting send past idle expiry and checks both the receipt
  and the peer socket. `udp_submission_accounts_for_flight_pacing_and_amplification_once`
  checks that earlier commitment survives the original idle cutoff even
  when completion is withheld.
  `committed_send_timeout_at_old_idle_cutoff_preserves_caller_budget`
  simulates completion at the old cutoff. It checks in-flight accounting
  with a live or absent caller deadline, a simultaneous caller timeout,
  and terminal idle expiry when the send cannot renew the timer.
- `standalone_receive_preserves_idle_expiry_even_on_a_caller_tie` checks
  the terminal reason with and without a matching caller deadline.
  `expired_endpoint_drive_leaves_queued_input_for_a_live_receive` and
  `standalone_poll_rearms_a_stale_timer_and_services_queued_input` check
  that an expired budget skips queued UDP input until a live receive.
- `focused_idle_expiry_survives_routing_and_maintenance` dispatches at the
  idle cutoff with live and expired caller budgets. Check that the focused
  handle is retired with its idle error and the other connection survives.
- `focused_drive_reports_close_expiry_before_waiting_on_udp` checks both
  terminal phases with no caller budget and with an expired budget. Only
  expiry of the selected handle should surface to the driver.
- `focused_close_crossing_background_flush_or_receive_preserves_other_input`
  advances the close clock at each boundary. A datagram for a different
  handle must remain available for the next drive or finish routing before
  the focused driver returns its terminal error.
- `delayed_ack_maintenance_does_not_consume_the_first_retry` runs eight
  early flushes and verifies that the first unsent, due ACK still gets
  a 1 ms retry.
- `timer_due_ack_retries_after_pto_exhausts_flush_slice` leaves a single
  packet awaiting a delayed ACK while a PTO probe exhausts each flush.
  With unrelated timers already at 64 ms, the first retry must take 1 ms
  and repeated failures double the delay up to 64 ms.
- `delayed_ack_due_during_maintenance_keeps_its_original_deadline` places
  the ACK deadline between the maintenance cutoff and the end of the flush.
  The original deadline must trigger immediate service without a retry delay.
- Simulate crossing a keep-alive deadline during a flush while another timer
  remains overdue. Check that closing and draining finish on their first
  poll when due. Delay polling until both the close deadline and a later
  caller deadline have passed. Expect `ConnectionDraining` in both states
  and a retryable timeout only while the close deadline is still live.
  Keep a close retransmission pending through a standalone receive and
  through managed pacing. Check terminal state and zero sent datagrams.
  `pacing_wakes_at_the_original_close_or_caller_instant` verifies the actual
  wake target under wall-clock changes. `expired_close_send_without_a_caller_deadline_is_terminal`
  checks the sender directly without the outer poll's expiry checks.
  An expired managed poll must not even allocate a packet number.
  Cross a fresh timer on each endpoint pass with a queued UDP datagram.
  Verify a 1 ms receive opportunity after the first immediate pass and
  that an expired caller budget still prevents the receive.
  `consecutive_short_waits_cannot_revive_an_idle_connection` dispatches
  an authenticated Initial just before, at and after idle expiry within
  that opportunity. Only the first can update the peer connection ID.
  `standalone_receive_before_idle_cutoff_survives_delayed_processing`
  receives an Initial over loopback and delays processing past the old
  cutoff. Verify that the packet is accepted and the idle and ACK timers
  retain the socket receive time.
  `skipped_application_ack_stays_queued_without_send_keys` checks that
  completing a flush with no application keys leaves its ACK queued.
  Step the wall clock in the endpoint timeout selector and
  verify that relative and internal timers keep their monotonic deadlines.
- `idle_endpoint_rearms_absolute_receive_after_backward_wall_step` models
  a kqueue timeout with no protocol timer. Check that the original absolute
  deadline survives a backward step and expires at equality.
- Exercise a forward wall step during standalone UDP receive and a backward
  step during endpoint receive by offsetting only the initial wall sample.
  Check both clocks again after a slice, including ties. At 64 ms backoff
  on one connection, a pending immediate ACK on another must still cap
  the endpoint wait at 1 ms. Expire an Initial send after the Handshake
  ACK has been generated. Check that the endpoint still wakes in 1 ms and
  that repeated expired slices back off to 64 ms before a successful
  flush sends the ACK once. Check that an unvalidated server with no
  amplification credit keeps the Handshake ACK without arming a retry.
- Simulate a delayed UDP submission for a stateless reply. Check that
  relative and wall deadlines retain their original expiry, and that the
  endpoint distinguishes caller expiry from an unrelated socket timeout.
  `stateless_requested_deadline_expiry_is_a_bounded_drive_outcome` checks
  that expiry during reply preparation or transmission returns `Ok(false)`
  after the datagram has been consumed.
  On macOS run the reactor test `absolute_udp_send_rechecks_wall_time_at_dispatch`
  for both clock-step directions on the underlying UDP send path.
- `standalone_poll_releases_stream_slots_before_waiting_for_input` consumes
  short FINs on all peer unidirectional streams. A quiet loopback peer receives
  the stream limit update without sending a blocked hint or any more traffic.

- `tests/quic_integration.rs` + per-module `#[cfg(test)]` suites: handshake, streams, recovery
  unit tests — sampled, valid-input-weighted.
- `path_mtu_probes_stop_at_the_udp_payload_limit_for_each_destination` checks
  IPv4 and IPv4-mapped destinations (65,507 bytes), native IPv6 (65,527 bytes)
  and a lower peer limit after migration through PATH_RESPONSE.
  `server_uses_ipv4_probe_limit_for_a_mapped_peer` covers the server constructor.
  HTTP/3 loopback benchmarks exercise sustained transfers. The actual probe
  size depends on the path and OS and is not a benchmark assertion.
- The connection tests `active_send_limits_overdue_pacing_credit_by_window_and_path_mtu`
  and `validation_send_bypasses_pacing_for_ack_and_has_no_late_credit` check the deadlines
  recorded after loopback UDP sends. `coalesced_ack_and_data_wait_for_and_advance_the_active_pacer`
  covers a Handshake ACK followed by a 1-RTT STREAM packet in one datagram.
  `ack_only_datagrams_charge_only_padded_packets_and_release_on_ack` covers unpadded
  ACK bypass and padded ACK accounting on the active path.
- Compile-time bounds (`const` assertions on reassembly windows).
- Interop with real peers: not automated (no quic-interop-runner integration yet).
- **Fuzzing: none.** QC-1 is currently unchecked against adversarial input.

## 3. Planned artifacts

- **V1 — cargo-fuzz targets (QC-1, QC-2).** Priority order:
  1. `connection.rs::process_datagram` — whole-datagram harness (coalescing + reset sniff);
     the single highest-coverage entry point;
  2. `packet/retry.rs` token validation (server-side, pre-handshake — highest exposure);
  3. `frame/mod.rs::decode_frames` (+ ACK/STREAM/CRYPTO bodies);
  4. `packet/header.rs` + per-type field parsers + `parse_transport_parameters`;
  5. stateful fuzz: datagram sequences against a live connection (QC-2, QC-4).
- **V2 — Kani panic-freedom on leaf parsers (QC-1).** `decode_varint`,
  `decode_packet_number`, `one_rtt_pn_offset` arithmetic: prove no panic for *all* inputs
  within bounds — cheap, exhaustive complement to fuzzing on the small parsers.
- **V3 — Differential testing (QC-3, QC-4).** Same input corpora replayed against quinn/quiche
  where APIs permit; divergence = suspect. Add quic-interop-runner for live conformance.
- **V4 — Stream/connection state-machine model (QC-4).** Stateright model of the RFC 9000
  App. A + §3 machines; also serves as the conformance oracle for the implementation's
  transition tables.

Gate: every new parse path lands with a fuzz target in the same change ("a parser gets a fuzz
target the day it is born" — root doc §3); recovery changes gate on QC-5 property tests.

## 4. Non-goals

- TLS message parsing (rustls' scope), UDP delivery semantics (reactor's scope), HTTP/3
  semantics (starfish-http's scope).
