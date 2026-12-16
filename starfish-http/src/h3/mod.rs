//! HTTP/3 implementation (RFC 9114).
//!
//! Modules:
//! - [`frame`] — HTTP/3 frame encoding and decoding
//! - [`qpack`] — QPACK header compression (RFC 9204)
//! - [`exchange`] — incremental bodies, CONNECT tunnels and multiplexed stream handles
//! - [`H3Priority`] — request priorities shared by clients and servers
//! - [`connection`] — HTTP/3 connection management
//! - [`client`] — HTTP/3 client
//! - [`server`] — HTTP/3 server
//!
//! This module also owns message-level field-section validation, receive-half
//! liveness and terminal-error taxonomy, plus the shared control/push limits
//! used by both connection drivers. Test-only transport/TLS helpers live in
//! `test_support.rs` under `cfg(test)` and support stable regressions in the
//! ordinary debug/release lanes. Individual tests that manufacture invalid
//! QUIC state additionally require both the explicit `lifecycle-test-support`
//! feature and the `starfish_quic_unstable_test_hooks` compiler cfg.

use std::collections::{HashMap, HashSet};
use std::fmt;

#[cfg(test)]
use starfish_quic::TransportErrorCode;
use starfish_quic::{ConnectionState, QuicError};

use crate::error::HttpError;

use self::frame::{is_reserved_http2_setting_id, H3Setting};

pub(crate) const H3_ALPN: &[u8] = b"h3";
pub(crate) const LOCAL_MAX_PUSH_ID: u64 = 16;

// Both peers finish their own prefaces before entering the read loop.
// Reserve the larger (client) flight on either side. The control stream
// carries its type, SETTINGS and MAX_PUSH_ID. Each QPACK type takes one byte.
// The wire-size regression below checks these bounds against our encoder.
const MIN_CONTROL_WINDOW: u64 = 15;
const MIN_BOOTSTRAP_WINDOW: u64 = MIN_CONTROL_WINDOW + 2;

fn check_bootstrap_windows(connection: u64, stream: u64) -> Result<(), HttpError> {
    if stream < MIN_CONTROL_WINDOW || connection < MIN_BOOTSTRAP_WINDOW {
        return Err(HttpError::LocalPolicy(format!(
            "HTTP/3 startup requires initial_max_stream_data >= {MIN_CONTROL_WINDOW} and initial_max_data >= {MIN_BOOTSTRAP_WINDOW} bytes"
        )));
    }
    Ok(())
}

pub(crate) const LOCAL_QPACK_MAX_TABLE_CAPACITY: u64 = 0;
pub(crate) const LOCAL_QPACK_BLOCKED_STREAMS: u64 = 0;
/// Maximum decoded field-section size, in RFC 9114 name + value + 32 units.
pub(crate) const LOCAL_MAX_FIELD_SECTION_SIZE: u64 = 256 * 1024;
/// Default maximum retained framing cost for one regular HTTP/3 response.
///
/// Complete frame headers are charged before payload arrival. The budget also
/// includes non-DATA payload bytes and one in-memory `H3Frame` value per frame,
/// preventing ignored extensions and tiny-frame floods from amplifying a
/// bounded encoded response into an unbounded decoded frame vector. Clients
/// may raise this independently when accepting highly fragmented responses.
pub const MAX_H3_RESPONSE_FRAMING_SIZE: usize = 8 * 1024 * 1024;
/// Default maximum retained framing cost for one regular HTTP/3 request.
///
/// The server-side counterpart of [`MAX_H3_RESPONSE_FRAMING_SIZE`]: it bounds
/// complete frame headers, non-DATA payloads, and one in-memory `H3Frame`
/// value per frame on an inbound request stream, independent of the raw
/// request-body ceiling.
pub const MAX_H3_REQUEST_FRAMING_SIZE: usize = 8 * 1024 * 1024;

/// Divisor deriving an effective default framing budget from a raw DATA
/// ceiling.
///
/// Unless a framing budget is configured explicitly, the effective default is
/// `max(floor, raw_ceiling / 8)`, where `floor` is
/// [`MAX_H3_RESPONSE_FRAMING_SIZE`] or [`MAX_H3_REQUEST_FRAMING_SIZE`]. With a
/// DATA frame header of a few bytes plus one retained in-memory `H3Frame`
/// value (~40 bytes) charged per frame, one-eighth of the body ceiling
/// accepts compliant messages fragmented down to roughly 350-byte average
/// DATA frames at any configured raw ceiling — including QUIC-packet-sized
/// (~1200 byte) fragmentation with ample margin — while keeping retained
/// framing metadata proportional, never larger than one-eighth of the body
/// policy a caller already accepted. At the default 64 MiB ceilings the
/// derived value equals the 8 MiB floor, so default behavior is unchanged.
const H3_FRAMING_DEFAULT_DIVISOR: usize = 8;

/// Effective default framing budget for a message direction.
///
/// `floor` is the direction's exported default constant; an explicitly
/// configured budget always takes precedence over this derivation.
pub(crate) fn derived_framing_default(raw_body_ceiling: usize, floor: usize) -> usize {
    floor.max(raw_body_ceiling / H3_FRAMING_DEFAULT_DIVISOR)
}
const MAX_EMPTY_TE_ELEMENTS: usize = 16;
/// Independent memory cap for simultaneously retained outbound push streams.
///
/// Seventeen bounds retained stream/QPACK/body state to a small fixed set while
/// allowing modest parallel push. Its equality to `LOCAL_MAX_PUSH_ID + 1` is
/// coincidental: changing the inbound Push ID advertisement must not silently
/// retune this server-side concurrency policy.
pub(crate) const MAX_OUTBOUND_PUSHES: usize = 17;

/// The parent needs a reset only if it has a truncated PUSH_PROMISE.
/// The transport publishes accepted bytes before each suspension. Once it
/// accepts the push FIN, dropping the flush must preserve both streams.
struct PendingPush<'a, C> {
    conn: &'a mut C,
    push_id: u64,
    stream: u64,
    parent: u64,
    promise_len: usize,
    accepted: usize,
    cleanup: Option<PushCleanup<C>>,
}

type PushCleanup<C> = fn(&mut C, u64, u64, Option<u64>) -> Option<HttpError>;

impl<C> PendingPush<'_, C> {
    fn abort(&mut self) -> Option<HttpError> {
        let cleanup = self.cleanup.take()?;
        let partial = self.accepted > 0 && self.accepted < self.promise_len;
        cleanup(
            self.conn,
            self.push_id,
            self.stream,
            partial.then_some(self.parent),
        )
    }

    fn finish(mut self, result: Result<(), HttpError>) -> Result<(), HttpError> {
        if let Err(error) = result {
            return Err(select_terminal_cleanup_error(error, self.abort()));
        }
        self.cleanup = None;
        Ok(())
    }
}

impl<C> Drop for PendingPush<'_, C> {
    fn drop(&mut self) {
        self.abort();
    }
}

pub(crate) fn force_h3_alpn(protocols: &mut Vec<Vec<u8>>) {
    protocols.clear();
    protocols.push(H3_ALPN.to_vec());
}

#[cfg(test)]
pub(crate) mod test_support;

pub(crate) fn h3_message_error(message: impl Into<String>) -> HttpError {
    HttpError::H3Stream {
        code: error::H3_MESSAGE_ERROR,
        message: format!("H3_MESSAGE_ERROR: {}", message.into()),
    }
}

const DEFAULT_REQUEST_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A request blocked before byte zero cannot be assigned a reader yet.
/// An untyped unidirectional stream could be critical, so it has a separate
/// preface budget and cannot safely be stopped as a cancelled request.
fn initial_gap_budget(id: u64, request_timeout: std::time::Duration) -> std::time::Duration {
    if id & 2 == 0 {
        request_timeout
    } else {
        DEFAULT_REQUEST_READ_TIMEOUT
    }
}

fn expired_request_gaps(
    gaps: impl Iterator<Item = (u64, starfish_quic::InitialStreamGap)>,
    request_timeout: std::time::Duration,
) -> Result<Vec<u64>, HttpError> {
    let mut expired = Vec::new();
    for (id, gap) in gaps {
        if gap.elapsed() < initial_gap_budget(id, request_timeout) {
            continue;
        }
        if id & 2 != 0 {
            return Err(h3_excessive_load(format!(
                "stream {id} exceeded its initial type reassembly budget"
            )));
        }
        expired.push(id);
    }
    Ok(expired)
}

fn request_read_timeout_error(stream_id: u64) -> HttpError {
    HttpError::H3Stream {
        code: error::H3_REQUEST_CANCELLED,
        message: format!("request stream {stream_id} exceeded its receive deadline"),
    }
}

fn request_read_time_left(
    started: std::time::Instant,
    timeout: std::time::Duration,
    stream_id: u64,
) -> Result<std::time::Duration, HttpError> {
    let left = timeout.saturating_sub(started.elapsed());
    if left.is_zero() {
        Err(request_read_timeout_error(stream_id))
    } else {
        Ok(left)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MessageRole {
    Request,
    Response,
}

impl MessageRole {
    fn stream_label(self) -> &'static str {
        match self {
            Self::Request => "request stream",
            Self::Response => "response stream",
        }
    }
}

pub(crate) fn retired_message_stream_error(role: MessageRole, stream_id: u64) -> HttpError {
    HttpError::H3Stream {
        code: error::H3_REQUEST_CANCELLED,
        message: format!(
            "H3_REQUEST_CANCELLED: {} {stream_id} receive half terminated before message FIN",
            role.stream_label()
        ),
    }
}

/// Map a request/response message-stream terminal notice to the local HTTP/3
/// error taxonomy.
///
/// A peer RESET_STREAM preserves its application code in a dedicated error
/// variant so callers can distinguish retry-safe `H3_REQUEST_REJECTED` from
/// cancellation and other peer decisions. The peer code is not reused by
/// [`stream_reset_code_for_error`], so subsequent local cleanup remains
/// `H3_REQUEST_CANCELLED`. Local receive cancellation retains its locally
/// selected stream code. Other QUIC errors retain their transport
/// classification.
pub(crate) fn message_stream_receive_error(
    role: MessageRole,
    stream_id: u64,
    error: QuicError,
) -> HttpError {
    let stream_label = role.stream_label();
    match error {
        QuicError::StreamReset(code) => HttpError::H3PeerStreamReset {
            stream_id,
            code,
            message: format!(
                "{stream_label} {stream_id} was reset before message FIN with peer application code {code}"
            ),
        },
        QuicError::StreamCancelled(code) => HttpError::H3Stream {
            code,
            message: format!(
                "{stream_label} {stream_id} receive was cancelled before message FIN with application code {code}"
            ),
        },
        error => HttpError::Quic(error),
    }
}

/// Reject zero-progress message reads whose receive half cannot produce more work.
///
/// QUIC exposes clean EOF, abnormal termination, and ambiguity separately, but
/// callers invoke this only after `stream_recv` returned `(0, false)`: clean EOF
/// would have set `fin`, while unknown streams and retained reset notices return
/// errors before this check. Therefore the remaining inactive outcome is mapped
/// deliberately to `H3_REQUEST_CANCELLED` rather than flattening arbitrary QUIC
/// retirement states to a boolean at an unconstrained call site.
pub(crate) fn ensure_message_stream_receive_active<F>(
    role: MessageRole,
    stream_id: u64,
    receive_is_active: F,
) -> Result<(), HttpError>
where
    F: FnOnce() -> Result<bool, HttpError>,
{
    if receive_is_active()? {
        Ok(())
    } else {
        Err(retired_message_stream_error(role, stream_id))
    }
}

/// Whether one cleanup call terminalized a connection that was previously live.
///
/// An internal-invariant error returned after the connection was already
/// closing must not let an untracked stream erase unrelated HTTP/3 bookkeeping.
pub(crate) fn quic_cleanup_terminalized_transport(
    previous_state: ConnectionState,
    error: &QuicError,
) -> bool {
    !matches!(
        previous_state,
        ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
    ) && error.is_internal_invariant_failure()
}

/// Whether stream cleanup was refused before mutation and can become possible
/// after later peer final-size progress releases cancellation capacity.
///
/// Other live-connection errors are permanent for the same cleanup request and
/// must not retain a bounded HTTP/3 request-method slot for a retry that cannot
/// succeed.
pub(crate) fn stream_cleanup_refusal_is_retryable(error: &QuicError) -> bool {
    matches!(error, QuicError::CancelledReceiveCapacityExhausted { .. })
}

/// Release request and push associations after cleanup terminalizes QUIC.
///
/// Direct and endpoint-backed drivers store different method metadata, but
/// connection-terminal cleanup has the same ownership consequence for both.
/// Keeping that clearing policy generic and shared prevents the two drivers
/// from silently diverging.
pub(crate) fn release_terminal_http3_bookkeeping<T>(
    request_methods: &mut HashMap<u64, T>,
    outbound_push_streams: &mut HashMap<u64, u64>,
    cleanup_terminalized_connection: bool,
) {
    if cleanup_terminalized_connection {
        request_methods.clear();
        outbound_push_streams.clear();
    }
}

/// Prefer a cleanup-triggered terminal QUIC failure without erasing the
/// operation that exposed the need for cleanup.
///
/// Cleanup reports `Some` only when it is authoritative for subsequent error
/// classification. Preserve both causes structurally: folding the primary
/// diagnostic into a QUIC connection-close reason would blur the transport
/// boundary and could expose stream identifiers to an application that renders
/// the transport error. This result selection never emits another peer-visible
/// reason.
pub(crate) fn select_terminal_cleanup_error(
    primary_error: HttpError,
    cleanup_error: Option<HttpError>,
) -> HttpError {
    match cleanup_error {
        Some(cleanup_error) => HttpError::Cleanup {
            cleanup: Box::new(cleanup_error),
            primary: Box::new(primary_error),
        },
        None => primary_error,
    }
}

/// Preserve the identity of a newly allocated outbound request when its
/// cleanup was refused before mutation.
///
/// Ordinary and terminal cleanup failures keep the general [`HttpError::Cleanup`]
/// shape. Only a retryable capacity refusal can leave a live request stream for
/// the caller to abandon later, so only that case exposes `stream_id` through
/// [`HttpError::request_cleanup_stream_id`].
pub(crate) fn select_outbound_request_cleanup_error(
    primary_error: HttpError,
    cleanup_error: Option<HttpError>,
    stream_id: u64,
) -> HttpError {
    match cleanup_error {
        Some(cleanup_error)
            if matches!(
                &cleanup_error,
                HttpError::Quic(error) if stream_cleanup_refusal_is_retryable(error)
            ) =>
        {
            HttpError::RequestCleanup {
                stream_id,
                cleanup: Box::new(cleanup_error),
                primary: Box::new(primary_error),
            }
        }
        cleanup_error => select_terminal_cleanup_error(primary_error, cleanup_error),
    }
}

pub(crate) fn stream_reset_code_for_error(error: &HttpError) -> u64 {
    error
        .h3_stream_reset()
        .unwrap_or(error::H3_REQUEST_CANCELLED)
}

/// Select the peer-visible reset code for a rejected inbound request stream.
pub(crate) fn request_stream_reset_code_for_error(error: &HttpError) -> u64 {
    if error.is_h3_field_section_too_large() || error.is_raw_request_too_large() {
        // Oversized field sections, request bodies, and request framing are
        // local resource-policy refusals, not peer protocol violations.
        error::H3_EXCESSIVE_LOAD
    } else {
        stream_reset_code_for_error(error)
    }
}

pub(crate) fn local_settings() -> Vec<H3Setting> {
    vec![
        H3Setting {
            id: frame::setting_id::QPACK_MAX_TABLE_CAPACITY,
            value: LOCAL_QPACK_MAX_TABLE_CAPACITY,
        },
        H3Setting {
            id: frame::setting_id::QPACK_BLOCKED_STREAMS,
            value: LOCAL_QPACK_BLOCKED_STREAMS,
        },
        H3Setting {
            id: frame::setting_id::MAX_FIELD_SECTION_SIZE,
            value: LOCAL_MAX_FIELD_SECTION_SIZE,
        },
    ]
}

pub(crate) fn h3_connection_error(
    code: u64,
    name: &'static str,
    message: impl Into<String>,
) -> HttpError {
    HttpError::H3Connection {
        code,
        message: format!("{name}: {}", message.into()),
    }
}

pub(crate) fn h3_connection_frame_unexpected(message: impl Into<String>) -> HttpError {
    h3_connection_error(error::H3_FRAME_UNEXPECTED, "H3_FRAME_UNEXPECTED", message)
}

pub(crate) fn h3_frame_error(message: impl Into<String>) -> HttpError {
    h3_connection_error(error::H3_FRAME_ERROR, "H3_FRAME_ERROR", message)
}

pub(crate) fn map_peer_uni_stream_recv_error(
    error: QuicError,
    critical_stream_label: Option<&'static str>,
) -> Result<(), HttpError> {
    if matches!(error, QuicError::StreamReset(_)) {
        if let Some(label) = critical_stream_label {
            return Err(h3_connection_error(
                error::H3_CLOSED_CRITICAL_STREAM,
                "H3_CLOSED_CRITICAL_STREAM",
                format!("peer reset {label} stream"),
            ));
        }

        // RFC 9114 section 6.2 requires resets before a unidirectional
        // stream header to be tolerated. The same stream-local outcome is
        // harmless after an unknown or push stream has been identified; its
        // partially accumulated state is discarded by the caller.
        return Ok(());
    }
    Err(HttpError::Quic(error))
}

pub(crate) fn h3_excessive_load(message: impl Into<String>) -> HttpError {
    h3_connection_error(error::H3_EXCESSIVE_LOAD, "H3_EXCESSIVE_LOAD", message)
}

pub(crate) fn qpack_decompression_failed(error: HttpError) -> HttpError {
    if matches!(error, HttpError::H3Stream { .. }) || error.is_h3_field_section_too_large() {
        return error;
    }
    h3_connection_error(
        self::error::QPACK_DECOMPRESSION_FAILED,
        "QPACK_DECOMPRESSION_FAILED",
        error.to_string(),
    )
}

pub(crate) fn qpack_encoder_stream_error(error: HttpError) -> HttpError {
    h3_connection_error(
        self::error::QPACK_ENCODER_STREAM_ERROR,
        "QPACK_ENCODER_STREAM_ERROR",
        error.to_string(),
    )
}

pub(crate) fn qpack_decoder_stream_error(error: HttpError) -> HttpError {
    h3_connection_error(
        self::error::QPACK_DECODER_STREAM_ERROR,
        "QPACK_DECODER_STREAM_ERROR",
        error.to_string(),
    )
}

pub(crate) fn connection_close_for_error(error: &HttpError) -> Option<(u64, Vec<u8>)> {
    if let Some((code, message)) = error.h3_connection_close() {
        return Some((code, message.as_bytes().to_vec()));
    }
    None
}

pub(crate) fn h3_stream_creation_error(message: impl Into<String>) -> HttpError {
    h3_connection_error(
        error::H3_STREAM_CREATION_ERROR,
        "H3_STREAM_CREATION_ERROR",
        message,
    )
}

pub(crate) fn h3_critical_stream_send_error(
    stream_label: &str,
    source: impl fmt::Display,
) -> HttpError {
    h3_connection_error(
        error::H3_INTERNAL_ERROR,
        "H3_INTERNAL_ERROR",
        format!("failed to send complete local {stream_label} stream data: {source}"),
    )
}

pub(crate) fn h3_id_error(message: impl Into<String>) -> HttpError {
    h3_connection_error(error::H3_ID_ERROR, "H3_ID_ERROR", message)
}

fn h3_settings_error(message: impl Into<String>) -> HttpError {
    h3_connection_error(error::H3_SETTINGS_ERROR, "H3_SETTINGS_ERROR", message)
}

pub(crate) fn update_peer_max_push_id(
    current: &mut Option<u64>,
    max_push_id: u64,
) -> Result<(), HttpError> {
    if let Some(previous) = *current {
        if max_push_id >= previous {
            *current = Some(max_push_id);
            return Ok(());
        }
        return Err(h3_id_error(format!(
            "peer reduced MAX_PUSH_ID from {previous} to {max_push_id}"
        )));
    }
    *current = Some(max_push_id);
    Ok(())
}

pub(crate) fn ensure_initial_headers_seen(
    saw_initial_headers: bool,
    stream_label: &str,
) -> Result<(), HttpError> {
    if !saw_initial_headers {
        return Err(h3_message_error(format!(
            "{stream_label} stream ended without an initial HEADERS frame",
        )));
    }
    Ok(())
}

pub(crate) fn validate_cancel_push_id(
    peer_max_push_id: Option<u64>,
    push_id: u64,
) -> Result<(), HttpError> {
    match peer_max_push_id {
        Some(max_push_id) if push_id <= max_push_id => Ok(()),
        Some(max_push_id) => Err(h3_id_error(format!(
            "CANCEL_PUSH referenced push ID {push_id} above allowed maximum {max_push_id}"
        ))),
        None => Err(h3_id_error(
            "CANCEL_PUSH received before MAX_PUSH_ID permitted any push",
        )),
    }
}

pub(crate) fn ensure_outbound_push_capacity(outbound_pushes: usize) -> Result<(), HttpError> {
    if outbound_pushes >= MAX_OUTBOUND_PUSHES {
        return Err(h3_excessive_load(format!(
            "more than {MAX_OUTBOUND_PUSHES} outbound push streams remain in flight"
        )));
    }
    Ok(())
}

pub(crate) fn validate_settings(settings: &[H3Setting]) -> Result<(), HttpError> {
    let mut seen_ids = HashSet::new();
    for setting in settings {
        if is_reserved_http2_setting_id(setting.id) {
            return Err(h3_settings_error(format!(
                "reserved HTTP/2 setting id 0x{:02x}",
                setting.id,
            )));
        }
        if !seen_ids.insert(setting.id) {
            return Err(h3_settings_error(format!(
                "duplicate setting id 0x{:02x}",
                setting.id,
            )));
        }
    }
    Ok(())
}

/// Enforce the peer's RFC 9114 / RFC 9204 field-section size limit before
/// QPACK or transport state is mutated.
pub(crate) fn validate_outbound_field_section_size(
    headers: &[(String, bytes::Bytes)],
    peer_limit: Option<u64>,
) -> Result<(), HttpError> {
    let Some(peer_limit) = peer_limit else {
        return Ok(());
    };

    let size = headers.iter().try_fold(0u64, |total, (name, value)| {
        let name_len = u64::try_from(name.len()).ok()?;
        let value_len = u64::try_from(value.len()).ok()?;
        total
            .checked_add(name_len)?
            .checked_add(value_len)?
            .checked_add(32)
    });
    let Some(size) = size else {
        return Err(HttpError::LocalPolicy(
            "outbound HTTP/3 field-section size overflow".into(),
        ));
    };
    if size > peer_limit {
        return Err(HttpError::LocalPolicy(format!(
            "outbound HTTP/3 field section size {size} exceeds peer SETTINGS_MAX_FIELD_SECTION_SIZE {peer_limit}"
        )));
    }
    Ok(())
}

/// Whether `next_push_id` is within the peer's inclusive advertised limit.
pub(crate) fn push_id_within_limit(next_push_id: u64, peer_max_push_id: Option<u64>) -> bool {
    peer_max_push_id.is_some_and(|limit| next_push_id <= limit)
}

/// Record the peer's first rejected GOAWAY identifier.
///
/// RFC 9114 section 5.2 permits a peer to repeat GOAWAY only with the same or
/// a smaller identifier. The identifier is a client-initiated bidirectional
/// request stream ID when sent by a server and a Push ID when sent by a client.
pub(crate) fn update_peer_goaway_id(
    current: &mut Option<u64>,
    first_rejected_id: u64,
) -> Result<(), HttpError> {
    if let Some(previous) = *current {
        if first_rejected_id > previous {
            return Err(h3_id_error(format!(
                "GOAWAY identifier increased from {previous} to {first_rejected_id}"
            )));
        }
    }
    *current = Some(first_rejected_id);
    Ok(())
}

/// Validate the request-stream identifier carried by a server GOAWAY.
pub(crate) fn validate_server_goaway_id(first_rejected_stream_id: u64) -> Result<(), HttpError> {
    if !first_rejected_stream_id.is_multiple_of(4) {
        return Err(h3_id_error(format!(
            "server GOAWAY identifier {first_rejected_stream_id} is not a client-initiated bidirectional stream ID"
        )));
    }
    Ok(())
}

/// Validate the prioritized element of an RFC 9218 request-stream update.
///
/// The referenced request stream need not have arrived yet: control and request
/// streams are independently ordered, and RFC 9218 section 7 explicitly allows
/// a client to send the update before opening the request stream. Pre-open
/// identifiers are therefore accepted while they remain within
/// `advertised_remote_bidi_stream_limit`, the cumulative client-initiated
/// bidirectional stream count the transport has advertised; an identifier at
/// or beyond that limit references a stream the client cannot legally open
/// and is treated as the RFC-recommended `H3_ID_ERROR`.
pub(crate) fn validate_priority_update_request_id(
    stream_id: u64,
    advertised_remote_bidi_stream_limit: u64,
) -> Result<(), HttpError> {
    validate_priority_update_request_id_shape(stream_id)?;
    // Client-initiated bidirectional streams are IDs 0, 4, 8, …; the N-th
    // permitted stream has ID 4 * (N - 1).
    if stream_id / 4 >= advertised_remote_bidi_stream_limit {
        return Err(h3_id_error(format!(
            "PRIORITY_UPDATE request identifier {stream_id} is beyond the advertised \
             client bidirectional stream limit {advertised_remote_bidi_stream_limit}"
        )));
    }
    Ok(())
}

/// Validate only the mandatory RFC 9218 request-stream ID shape rule.
///
/// The outbound client path uses this alone: the inbound range check compares
/// against the limit the local transport advertised, which does not constrain
/// the identifiers a client may prioritize ahead of its own future opens.
pub(crate) fn validate_priority_update_request_id_shape(stream_id: u64) -> Result<(), HttpError> {
    if !stream_id.is_multiple_of(4) {
        return Err(h3_id_error(format!(
            "PRIORITY_UPDATE request identifier {stream_id} is not a client-initiated bidirectional stream ID"
        )));
    }
    Ok(())
}

/// Validate that an RFC 9218 push update references an already-promised push.
pub(crate) fn validate_priority_update_push_id(
    peer_max_push_id: Option<u64>,
    next_local_push_id: u64,
    push_id: u64,
) -> Result<(), HttpError> {
    match peer_max_push_id {
        Some(max_push_id) if push_id <= max_push_id => {}
        Some(max_push_id) => {
            return Err(h3_id_error(format!(
                "PRIORITY_UPDATE referenced push ID {push_id} above allowed maximum {max_push_id}"
            )));
        }
        None => {
            return Err(h3_id_error(
                "PRIORITY_UPDATE referenced a push before MAX_PUSH_ID permitted any push",
            ));
        }
    }
    if push_id >= next_local_push_id {
        return Err(h3_id_error(format!(
            "PRIORITY_UPDATE referenced unpromised push ID {push_id}"
        )));
    }
    Ok(())
}

/// Whether a server may initiate `push_id` after a client GOAWAY.
pub(crate) fn push_id_before_goaway(push_id: u64, first_rejected_push_id: Option<u64>) -> bool {
    first_rejected_push_id.is_none_or(|first_rejected| push_id < first_rejected)
}

pub(crate) fn track_request_method<T>(
    methods: &mut HashMap<u64, T>,
    stream_id: u64,
    method: T,
) -> Result<(), HttpError> {
    ensure_request_method_capacity(methods, stream_id)?;
    methods.insert(stream_id, method);
    Ok(())
}

pub(crate) fn ensure_request_method_capacity<T>(
    methods: &HashMap<u64, T>,
    stream_id: u64,
) -> Result<(), HttpError> {
    if methods.contains_key(&stream_id) {
        return Ok(());
    }
    ensure_new_request_method_capacity(methods)
}

pub(crate) fn ensure_push_parent_active<T>(
    methods: &HashMap<u64, T>,
    stream_id: u64,
) -> Result<(), HttpError> {
    if methods.contains_key(&stream_id) {
        Ok(())
    } else {
        Err(h3_message_error(format!(
            "PUSH_PROMISE parent stream {stream_id} has no outstanding response"
        )))
    }
}

pub(crate) fn ensure_new_request_method_capacity<T>(
    methods: &HashMap<u64, T>,
) -> Result<(), HttpError> {
    if methods.len() >= crate::MAX_TRACKED_REQUEST_METHODS {
        return Err(h3_excessive_load(format!(
            "more than {} request methods retained",
            crate::MAX_TRACKED_REQUEST_METHODS
        )));
    }
    Ok(())
}

fn parse_content_length(headers: &[(String, bytes::Bytes)]) -> Result<Option<u64>, HttpError> {
    let mut parsed = None;
    for (_, value) in headers
        .iter()
        .filter(|(name, _)| name == http::header::CONTENT_LENGTH.as_str())
    {
        for item in field_text("content-length", value)?.split(',') {
            let item = item.trim_matches([' ', '\t']);
            if item.is_empty() || !item.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(h3_message_error("invalid Content-Length field value"));
            }
            let value = item
                .parse::<u64>()
                .map_err(|_| h3_message_error("Content-Length field value overflow"))?;
            match parsed {
                Some(previous) if previous != value => {
                    return Err(h3_message_error("conflicting Content-Length field values"));
                }
                Some(_) => {}
                None => parsed = Some(value),
            }
        }
    }
    Ok(parsed)
}

fn body_len_u64(body_len: usize) -> Result<u64, HttpError> {
    u64::try_from(body_len).map_err(|_| h3_message_error("message body length overflow"))
}

/// Buffered requests are complete at FIN. CONNECT DATA belongs to a tunnel
/// established by the streaming response and cannot become a request body.
pub(crate) fn validate_request_body_semantics(
    headers: &[(String, bytes::Bytes)],
    body_len: usize,
) -> Result<(), HttpError> {
    if body_len != 0
        && headers
            .iter()
            .any(|(name, value)| name == ":method" && value == "CONNECT")
    {
        return Err(h3_message_error(
            "buffered CONNECT cannot carry request content",
        ));
    }
    if let Some(content_length) = parse_content_length(headers)? {
        if content_length != body_len_u64(body_len)? {
            return Err(h3_message_error(format!(
                "Content-Length {content_length} does not match {body_len} bytes of DATA"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_buffered_request_method(method: Option<&str>) -> Result<(), HttpError> {
    if method == Some(http::Method::CONNECT.as_str()) {
        return Err(h3_message_error("CONNECT requires a streaming tunnel API"));
    }
    Ok(())
}

pub(crate) fn request_pseudo_headers(
    method: &http::Method,
    uri: &http::Uri,
) -> Result<H3HeaderFields, HttpError> {
    let mut headers = vec![(
        ":method".to_string(),
        bytes::Bytes::copy_from_slice(method.as_str().as_bytes()),
    )];
    if method == http::Method::CONNECT {
        let authority = uri
            .authority()
            .ok_or_else(|| h3_message_error("CONNECT request is missing :authority"))?;
        headers.push((
            ":authority".to_string(),
            bytes::Bytes::copy_from_slice(authority.as_str().as_bytes()),
        ));
    } else {
        headers.push((
            ":scheme".to_string(),
            bytes::Bytes::copy_from_slice(uri.scheme_str().unwrap_or("https").as_bytes()),
        ));
        headers.push((
            ":path".to_string(),
            uri.path_and_query()
                .map(|value| bytes::Bytes::copy_from_slice(value.as_str().as_bytes()))
                .unwrap_or_else(|| bytes::Bytes::from_static(b"/")),
        ));
        if let Some(authority) = uri.authority() {
            headers.push((
                ":authority".to_string(),
                bytes::Bytes::copy_from_slice(authority.as_str().as_bytes()),
            ));
        }
    }
    Ok(headers)
}

fn is_connection_specific_field(name: &str) -> bool {
    matches!(
        name,
        "connection" | "proxy-connection" | "keep-alive" | "transfer-encoding" | "upgrade"
    )
}

fn field_text<'a>(name: &str, value: &'a [u8]) -> Result<&'a str, HttpError> {
    std::str::from_utf8(value)
        .map_err(|_| h3_message_error(format!("invalid text in HTTP/3 field {name}")))
}

fn validate_field_value(name: &str, value_bytes: &[u8]) -> Result<(), HttpError> {
    if http::HeaderValue::from_bytes(value_bytes).is_err()
        || matches!(value_bytes.first(), Some(b' ' | b'\t'))
        || matches!(value_bytes.last(), Some(b' ' | b'\t'))
    {
        return Err(h3_message_error(format!(
            "invalid HTTP/3 header field {name}"
        )));
    }
    Ok(())
}

fn validate_regular_header(name: &str, value: &[u8]) -> Result<(), HttpError> {
    if name.bytes().any(|byte| byte.is_ascii_uppercase())
        || http::HeaderName::from_bytes(name.as_bytes()).is_err()
    {
        return Err(h3_message_error(format!(
            "invalid HTTP/3 header field {name}"
        )));
    }
    validate_field_value(name, value)?;
    if is_connection_specific_field(name) {
        return Err(h3_message_error(format!(
            "connection-specific field {name} is forbidden in HTTP/3"
        )));
    }
    Ok(())
}

fn validate_request_pseudo_header(name: &str, value: &str) -> Result<(), HttpError> {
    validate_field_value(name, value.as_bytes())?;
    let valid = match name {
        ":method" => http::Method::from_bytes(value.as_bytes()).is_ok(),
        ":scheme" => {
            let mut bytes = value.bytes();
            bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                && bytes
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        }
        ":authority" => crate::valid_host_authority(value, false),
        ":path" => {
            (value.starts_with('/') || value == "*")
                && !value.contains('#')
                && value.parse::<http::uri::PathAndQuery>().is_ok()
        }
        _ => false,
    };
    if !valid {
        let message = if name == ":method" {
            "invalid method pseudo-header value".to_string()
        } else {
            format!("invalid URI pseudo-header {name} value")
        };
        return Err(h3_message_error(message));
    }
    Ok(())
}

pub(crate) fn validate_request_header(name: &str, value: &[u8]) -> Result<(), HttpError> {
    validate_regular_header(name, value)?;
    if name == "host" {
        let value = field_text(name, value)?;
        if !crate::valid_host_authority(value, false) {
            return Err(h3_message_error("invalid HTTP/3 Host field authority"));
        }
    }
    if name == "te" {
        let mut empty_elements = 0usize;
        for member in field_text(name, value)?.split(',') {
            let member = member.trim_matches([' ', '\t']);
            if member.is_empty() {
                empty_elements += 1;
                if empty_elements > MAX_EMPTY_TE_ELEMENTS {
                    return Err(h3_message_error(
                        "HTTP/3 request TE field contains too many empty list elements",
                    ));
                }
            } else if !member.eq_ignore_ascii_case("trailers") {
                return Err(h3_message_error(
                    "HTTP/3 request TE field must contain only trailers",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_response_header(name: &str, value: &[u8]) -> Result<(), HttpError> {
    validate_regular_header(name, value)?;
    if name == "te" {
        return Err(h3_message_error("TE is not valid in an HTTP/3 response"));
    }
    Ok(())
}

pub(crate) fn validate_response_status(status: http::StatusCode) -> Result<(), HttpError> {
    let status = status.as_u16();
    if !(100..=599).contains(&status) || status == 101 {
        return Err(h3_message_error(format!(
            "status {status} is not valid in HTTP/3"
        )));
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(crate) struct RequestPseudoHeaders<'a> {
    pub(crate) method: Option<&'a str>,
    pub(crate) scheme: Option<&'a str>,
    pub(crate) authority: Option<&'a str>,
    pub(crate) path: Option<&'a str>,
}

pub(crate) fn validate_request_headers(
    headers: &[(String, bytes::Bytes)],
) -> Result<RequestPseudoHeaders<'_>, HttpError> {
    let mut pseudo = RequestPseudoHeaders::default();
    let mut saw_regular_header = false;
    let mut host = None;

    for (name, value) in headers {
        if name.starts_with(':') {
            if saw_regular_header {
                return Err(h3_message_error(
                    "request pseudo-header field appeared after a regular header field",
                ));
            }
            let slot = match name.as_str() {
                ":method" => &mut pseudo.method,
                ":scheme" => &mut pseudo.scheme,
                ":authority" => &mut pseudo.authority,
                ":path" => &mut pseudo.path,
                _ => {
                    return Err(h3_message_error(format!(
                        "unexpected request pseudo-header {name}"
                    )));
                }
            };
            let value = field_text(name, value)?;
            validate_request_pseudo_header(name, value)?;
            if slot.replace(value).is_some() {
                return Err(h3_message_error(format!("duplicate {name} pseudo-header")));
            }
        } else {
            saw_regular_header = true;
            validate_request_header(name, value)?;
            if name == "host" && host.replace(field_text(name, value)?).is_some() {
                return Err(h3_message_error("duplicate Host field"));
            }
        }
    }

    let method = pseudo
        .method
        .ok_or_else(|| h3_message_error("missing :method pseudo-header"))?;
    if method == http::Method::CONNECT.as_str() {
        if pseudo.scheme.is_some() || pseudo.path.is_some() {
            return Err(h3_message_error(
                "CONNECT request must not include :scheme or :path pseudo-headers",
            ));
        }
        let authority = pseudo.authority.ok_or_else(|| {
            h3_message_error("CONNECT request is missing :authority pseudo-header")
        })?;
        if !crate::valid_host_authority(authority, true) {
            return Err(h3_message_error(
                "CONNECT :authority requires a host and explicit numeric port",
            ));
        }
    } else {
        if pseudo.scheme.is_none() {
            return Err(h3_message_error("missing :scheme pseudo-header"));
        }
        let path = pseudo
            .path
            .ok_or_else(|| h3_message_error("missing :path pseudo-header"))?;
        if path == "*" && method != http::Method::OPTIONS.as_str() {
            return Err(h3_message_error(
                "asterisk-form :path is permitted only for OPTIONS requests",
            ));
        }
        if pseudo.authority.is_none() && host.is_none() {
            return Err(h3_message_error(
                "request is missing both :authority pseudo-header and Host field",
            ));
        }
    }
    if let (Some(authority), Some(host)) = (pseudo.authority, host) {
        if !authority.eq_ignore_ascii_case(host) {
            return Err(h3_message_error(
                ":authority pseudo-header and Host field disagree",
            ));
        }
    }
    // CONNECT requires an actual :authority, which was checked above. For
    // other requests Host supplies the target authority when :authority is absent.
    pseudo.authority = pseudo.authority.or(host);
    let length = parse_content_length(headers)?;
    if method == http::Method::CONNECT.as_str() && length.is_some_and(|n| n > 0) {
        return Err(h3_message_error(
            "ordinary CONNECT cannot declare positive Content-Length",
        ));
    }
    Ok(pseudo)
}

/// Validate the additional RFC 9114 semantics of a promised push request.
///
/// Server push can represent only a safe, cacheable request without content.
/// Restricting promised methods to GET and HEAD makes that property explicit
/// and shared by both outbound server APIs and inbound push validation.
pub(crate) fn validate_push_request_headers(
    headers: &[(String, bytes::Bytes)],
) -> Result<RequestPseudoHeaders<'_>, HttpError> {
    let pseudo = validate_request_headers(headers)?;
    validate_request_body_semantics(headers, 0)?;
    match pseudo.method {
        Some(method)
            if method == http::Method::GET.as_str() || method == http::Method::HEAD.as_str() =>
        {
            Ok(pseudo)
        }
        Some(method) => Err(h3_message_error(format!(
            "PUSH_PROMISE method {method} is not safe and cacheable"
        ))),
        None => Err(h3_message_error("missing :method pseudo-header")),
    }
}

pub(crate) fn validate_response_headers(
    headers: &[(String, bytes::Bytes)],
) -> Result<http::StatusCode, HttpError> {
    let status = validate_response_fields(headers)?;
    response_content_length(headers, status)?;
    Ok(status)
}

fn validate_response_fields(
    headers: &[(String, bytes::Bytes)],
) -> Result<http::StatusCode, HttpError> {
    let mut status = None;
    let mut saw_regular_header = false;

    for (name, value) in headers {
        if name.starts_with(':') {
            if saw_regular_header {
                return Err(h3_message_error(
                    "response pseudo-header field appeared after a regular header field",
                ));
            }
            if name != ":status" {
                return Err(h3_message_error(format!(
                    "unexpected response pseudo-header {name}"
                )));
            }
            if status.replace(field_text(name, value)?).is_some() {
                return Err(h3_message_error("duplicate :status pseudo-header"));
            }
        } else {
            saw_regular_header = true;
            validate_response_header(name, value)?;
        }
    }

    let status = status.ok_or_else(|| h3_message_error("missing :status pseudo-header"))?;
    if status.len() != 3 || !status.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(h3_message_error("invalid :status pseudo-header"));
    }
    let status = status
        .parse::<u16>()
        .ok()
        .and_then(|status| http::StatusCode::from_u16(status).ok())
        .ok_or_else(|| h3_message_error("invalid :status pseudo-header"))?;
    validate_response_status(status)?;
    Ok(status)
}

fn response_content_length(
    headers: &[(String, bytes::Bytes)],
    status: http::StatusCode,
) -> Result<Option<u64>, HttpError> {
    let content_length = parse_content_length(headers)?;
    if (status.is_informational() || status == http::StatusCode::NO_CONTENT)
        && content_length.is_some()
    {
        return Err(h3_message_error(format!(
            "Content-Length is forbidden on response status {status}"
        )));
    }
    if status == http::StatusCode::RESET_CONTENT && content_length.is_some_and(|length| length != 0)
    {
        return Err(h3_message_error(
            "Content-Length on status 205 must be zero",
        ));
    }
    Ok(content_length)
}

fn validate_trailers(
    trailers: &[(String, bytes::Bytes)],
    validate: fn(&str, &[u8]) -> Result<(), HttpError>,
) -> Result<(), HttpError> {
    for (name, value) in trailers {
        if name.starts_with(':') {
            return Err(h3_message_error(
                "pseudo-header field is forbidden in a trailer section",
            ));
        }
        if name == http::header::CONTENT_LENGTH.as_str() {
            return Err(h3_message_error(
                "Content-Length is forbidden in a trailer section",
            ));
        }
        validate(name, value)?;
    }
    Ok(())
}

pub(crate) fn validate_request_trailers(
    trailers: &[(String, bytes::Bytes)],
) -> Result<(), HttpError> {
    validate_trailers(trailers, validate_request_header)
}

pub(crate) fn validate_response_trailers(
    trailers: &[(String, bytes::Bytes)],
) -> Result<(), HttpError> {
    validate_trailers(trailers, validate_response_header)
}

pub(crate) fn validate_response_body_semantics(
    headers: &[(String, bytes::Bytes)],
    status: http::StatusCode,
    request_method: Option<&str>,
    body_len: usize,
) -> Result<(), HttpError> {
    let content_length = parse_content_length(headers)?;
    let successful_connect = matches!(request_method, Some(method) if method == http::Method::CONNECT.as_str())
        && status.is_success();
    if successful_connect && content_length.is_some() {
        return Err(h3_message_error(
            "Content-Length is forbidden on a successful CONNECT response",
        ));
    }

    let body_is_forbidden = matches!(request_method, Some(method) if method == http::Method::HEAD.as_str())
        || crate::response_status_forbids_content(status);
    if body_is_forbidden && body_len != 0 {
        return Err(h3_message_error(format!(
            "DATA is forbidden on response status {status} for this request"
        )));
    }

    let descriptive_content_length = matches!(request_method, Some(method) if method == http::Method::HEAD.as_str())
        || status == http::StatusCode::NOT_MODIFIED;
    if !descriptive_content_length {
        if let Some(content_length) = content_length {
            if content_length != body_len_u64(body_len)? {
                return Err(h3_message_error(format!(
                    "Content-Length {content_length} does not match {body_len} bytes of DATA"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_outbound_response(
    headers: &[(String, bytes::Bytes)],
    status: http::StatusCode,
    request_method: Option<&str>,
    body_len: usize,
) -> Result<(), HttpError> {
    validate_response_status(status)?;
    if status.is_informational() {
        return Err(h3_message_error(
            "final-response API cannot send an informational response",
        ));
    }
    if status.is_success()
        && matches!(request_method, Some(method) if method == http::Method::CONNECT.as_str())
    {
        return Err(h3_message_error(
            "successful CONNECT requires a streaming tunnel API",
        ));
    }
    validate_response_body_semantics(headers, status, request_method, body_len)
}

#[cfg(test)]
mod message_validation_tests {
    use super::*;

    #[test]
    fn initial_gap_budget_keeps_untyped_uni_streams_separate_from_requests() {
        use starfish_quic::InitialStreamGap::{Resolved, Waiting};
        use std::time::Duration;
        let now = Waiting(Duration::ZERO);
        assert_eq!(
            expired_request_gaps([(0, now), (2, now)].into_iter(), Duration::ZERO).unwrap(),
            [0]
        );
        let expired = [(2, Resolved(DEFAULT_REQUEST_READ_TIMEOUT))];
        let err = expired_request_gaps(expired.into_iter(), Duration::MAX).unwrap_err();
        assert_eq!(
            connection_close_for_error(&err).unwrap().0,
            error::H3_EXCESSIVE_LOAD
        );
    }

    #[test]
    fn initial_gap_resolved_before_inspection_charges_only_the_wait_for_byte_zero() {
        use starfish_quic::InitialStreamGap::Resolved;
        use std::time::Duration;
        let gaps = [
            (0, Resolved(Duration::from_millis(5))),
            (4, Resolved(Duration::from_millis(1))),
            (8, Resolved(Duration::from_millis(2))),
        ];
        assert_eq!(
            expired_request_gaps(gaps.into_iter(), Duration::from_millis(2)).unwrap(),
            [0, 8]
        );
    }

    #[test]
    fn request_path_preserves_encoded_hash_and_rejects_a_wire_fragment() {
        validate_request_pseudo_header(":path", "/docs%23part?q=%23").unwrap();
        for path in ["/docs#part", "/docs?q=x#part"] {
            assert!(matches!(
                validate_request_pseudo_header(":path", path),
                Err(HttpError::H3Stream {
                    code: error::H3_MESSAGE_ERROR,
                    ..
                })
            ));
        }
    }

    #[test]
    fn opaque_values_are_valid_only_where_the_field_syntax_allows_them() {
        let opaque = bytes::Bytes::from_static(b"\xff");
        let mut headers =
            request_pseudo_headers(&http::Method::GET, &"https://example.com/".parse().unwrap())
                .unwrap();
        headers.push(("x-opaque".into(), opaque.clone()));
        validate_request_headers(&headers).unwrap();
        for name in ["host", "te", "content-length"] {
            headers.last_mut().unwrap().0 = name.into();
            assert!(matches!(
                validate_request_headers(&headers),
                Err(HttpError::H3Stream {
                    code: error::H3_MESSAGE_ERROR,
                    ..
                })
            ));
        }
        headers.pop();
        headers[0].1 = opaque.clone();
        assert!(validate_request_headers(&headers).is_err());
        assert!(validate_response_headers(&[(":status".into(), opaque)]).is_err());
        assert!(validate_response_header("x-opaque", b"\xff\n").is_err());
    }

    #[test]
    fn framing_default_derivation_floors_at_the_constant_and_scales_with_the_ceiling() {
        // Zero and the 64 MiB default ceiling both resolve to the 8 MiB
        // floor, so default behavior is unchanged by the derivation.
        assert_eq!(
            derived_framing_default(0, MAX_H3_RESPONSE_FRAMING_SIZE),
            MAX_H3_RESPONSE_FRAMING_SIZE
        );
        assert_eq!(
            derived_framing_default(
                crate::DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE,
                MAX_H3_RESPONSE_FRAMING_SIZE
            ),
            MAX_H3_RESPONSE_FRAMING_SIZE
        );
        // Raised ceilings scale the effective default proportionally.
        assert_eq!(
            derived_framing_default(1024 * 1024 * 1024, MAX_H3_RESPONSE_FRAMING_SIZE),
            128 * 1024 * 1024
        );
        assert_eq!(
            derived_framing_default(
                crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE,
                MAX_H3_REQUEST_FRAMING_SIZE
            ),
            MAX_H3_REQUEST_FRAMING_SIZE
        );
    }

    fn quic_internal_invariant_failure<T>(result: &Result<T, QuicError>) -> bool {
        result
            .as_ref()
            .err()
            .is_some_and(QuicError::is_internal_invariant_failure)
    }

    #[test]
    fn outbound_request_cleanup_exposes_only_a_retryable_retained_stream() {
        let retryable = select_outbound_request_cleanup_error(
            HttpError::Parse("request send failed".into()),
            Some(HttpError::Quic(
                QuicError::CancelledReceiveCapacityExhausted { limit: 7 },
            )),
            44,
        );
        assert_eq!(retryable.request_cleanup_stream_id(), Some(44));
        assert!(matches!(
            retryable.cleanup_cause(),
            Some(HttpError::Quic(
                QuicError::CancelledReceiveCapacityExhausted { limit: 7 }
            ))
        ));
        assert!(matches!(
            retryable.primary_cause(),
            Some(HttpError::Parse(message)) if message == "request send failed"
        ));

        let terminal = select_outbound_request_cleanup_error(
            HttpError::Parse("priority update failed".into()),
            Some(HttpError::Quic(QuicError::ConnectionDraining)),
            48,
        );
        assert_eq!(terminal.request_cleanup_stream_id(), None);
        assert!(matches!(terminal, HttpError::Cleanup { .. }));
    }

    #[test]
    fn request_stream_terminal_notices_preserve_peer_and_local_codes_without_reflection() {
        let peer_reset = message_stream_receive_error(
            MessageRole::Request,
            12,
            QuicError::StreamReset(error::H3_REQUEST_REJECTED),
        );
        assert!(matches!(
            peer_reset,
            HttpError::H3PeerStreamReset { stream_id: 12, code: error::H3_REQUEST_REJECTED, ref message }
                if message.contains("stream 12")
                    && message.contains(&error::H3_REQUEST_REJECTED.to_string())
        ));
        assert_eq!(
            stream_reset_code_for_error(&peer_reset),
            error::H3_REQUEST_CANCELLED
        );

        let local_cancel = message_stream_receive_error(
            MessageRole::Request,
            12,
            QuicError::StreamCancelled(0x107),
        );
        assert!(matches!(
            &local_cancel,
            HttpError::H3Stream { code: 0x107, message }
                if message.contains("stream 12") && message.contains("263")
        ));
        assert_eq!(stream_reset_code_for_error(&local_cancel), 0x107);

        assert!(matches!(
            message_stream_receive_error(MessageRole::Request, 12, QuicError::BufferTooSmall),
            HttpError::Quic(QuicError::BufferTooSmall)
        ));

        let response_reset = message_stream_receive_error(
            MessageRole::Response,
            16,
            QuicError::StreamReset(error::H3_REQUEST_CANCELLED),
        );
        assert!(matches!(
            response_reset,
            HttpError::H3PeerStreamReset { ref message, .. }
                if message.contains("response stream 16") && !message.contains("request stream")
        ));
    }

    #[test]
    fn goaway_identifiers_only_move_toward_lower_rejected_ids() {
        let mut current = None;
        update_peer_goaway_id(&mut current, 12).unwrap();
        update_peer_goaway_id(&mut current, 12).unwrap();
        update_peer_goaway_id(&mut current, 8).unwrap();
        assert_eq!(current, Some(8));

        let error = update_peer_goaway_id(&mut current, 9).unwrap_err();
        assert!(matches!(
            error,
            HttpError::H3Connection { code: error::H3_ID_ERROR, message }
                if message.contains("increased from 8 to 9")
        ));
        assert_eq!(current, Some(8));
    }

    #[test]
    fn client_goaway_push_boundary_is_first_rejected_id() {
        assert!(push_id_before_goaway(0, None));
        assert!(!push_id_before_goaway(0, Some(0)));
        assert!(push_id_before_goaway(2, Some(3)));
        assert!(!push_id_before_goaway(3, Some(3)));
    }

    #[test]
    fn server_goaway_requires_a_client_initiated_bidirectional_stream_id() {
        for valid in [0, 4, 8, (1u64 << 62) - 4] {
            validate_server_goaway_id(valid).unwrap();
        }
        for invalid in [1, 2, 3, 5] {
            assert!(validate_server_goaway_id(invalid).is_err());
        }
    }

    #[test]
    fn connection_close_policy_preserves_h3_codes() {
        let protocol = h3_connection_frame_unexpected("DATA on control stream");
        let (code, reason) = connection_close_for_error(&protocol).unwrap();
        assert_eq!(code, error::H3_FRAME_UNEXPECTED);
        assert!(String::from_utf8(reason)
            .unwrap()
            .contains("DATA on control"));
    }

    #[test]
    fn critical_stream_send_failures_are_connection_terminal() {
        let error = h3_critical_stream_send_error("control", "partial send");
        assert!(matches!(
            error,
            HttpError::H3Connection { code: error::H3_INTERNAL_ERROR, message }
                if message.contains("control") && message.contains("partial send")
        ));
    }

    #[test]
    fn quic_internal_invariant_failures_are_identified_for_bookkeeping_cleanup() {
        let internal = QuicError::InternalInvariant {
            reason: "receive lifecycle invariant failed".into(),
        };
        assert!(internal.is_internal_invariant_failure());
        assert!(quic_internal_invariant_failure(&Err::<bool, _>(internal)));

        let internal = QuicError::InternalInvariant {
            reason: "receive lifecycle invariant failed".into(),
        };
        assert!(quic_cleanup_terminalized_transport(
            ConnectionState::Connected,
            &internal
        ));
        assert!(!quic_cleanup_terminalized_transport(
            ConnectionState::Draining,
            &internal
        ));

        let ordinary = QuicError::Transport(
            TransportErrorCode::StreamStateError,
            "already closed".into(),
        );
        assert!(!ordinary.is_internal_invariant_failure());
        assert!(!quic_internal_invariant_failure(&Err::<bool, _>(ordinary)));

        let ordinary_internal_close = QuicError::ConnectionClosed {
            error_code: TransportErrorCode::InternalError,
            reason: "packet number space exhausted".into(),
        };
        assert!(!ordinary_internal_close.is_internal_invariant_failure());

        // Endpoint lookup failures may use the same transport error code as a
        // local invariant close, but the variant proves the connection was not
        // newly terminalized and therefore must not wipe unrelated bookkeeping.
        let unknown_handle = QuicError::Transport(
            TransportErrorCode::InternalError,
            "connection handle not found".into(),
        );
        assert!(!unknown_handle.is_internal_invariant_failure());
        assert!(!quic_internal_invariant_failure(&Err::<bool, _>(
            unknown_handle
        )));
    }

    #[test]
    fn stream_cleanup_policy_preserves_message_error_codes() {
        let peer_error = h3_message_error("invalid request field section");
        assert_eq!(
            stream_reset_code_for_error(&peer_error),
            error::H3_MESSAGE_ERROR
        );
        assert!(matches!(
            peer_error,
            HttpError::H3Stream {
                code: error::H3_MESSAGE_ERROR,
                message
            } if message.contains("invalid request field section")
        ));

        assert_eq!(
            stream_reset_code_for_error(&HttpError::Parse("local failure".into())),
            error::H3_REQUEST_CANCELLED
        );
        assert_eq!(
            stream_reset_code_for_error(&HttpError::H3ResponseFramingTooLarge { limit: 1 }),
            error::H3_REQUEST_CANCELLED
        );
        assert_eq!(
            stream_reset_code_for_error(&HttpError::RawResponseBodyTooLarge { limit: 1 }),
            error::H3_REQUEST_CANCELLED
        );
        let oversized = HttpError::H3FieldSectionTooLarge {
            size: LOCAL_MAX_FIELD_SECTION_SIZE + 1,
            limit: LOCAL_MAX_FIELD_SECTION_SIZE,
        };
        assert_eq!(
            stream_reset_code_for_error(&oversized),
            error::H3_REQUEST_CANCELLED
        );
        assert_eq!(
            request_stream_reset_code_for_error(&oversized),
            error::H3_EXCESSIVE_LOAD
        );
        assert!(matches!(
            qpack_decompression_failed(oversized),
            HttpError::H3FieldSectionTooLarge { .. }
        ));

        let wrapped_oversized = HttpError::Cleanup {
            cleanup: Box::new(HttpError::Parse("cleanup failed".into())),
            primary: Box::new(HttpError::H3FieldSectionTooLarge {
                size: LOCAL_MAX_FIELD_SECTION_SIZE + 1,
                limit: LOCAL_MAX_FIELD_SECTION_SIZE,
            }),
        };
        assert_eq!(
            request_stream_reset_code_for_error(&wrapped_oversized),
            error::H3_EXCESSIVE_LOAD
        );
        assert!(matches!(
            qpack_decompression_failed(wrapped_oversized),
            HttpError::Cleanup { .. }
        ));
    }

    #[test]
    fn local_settings_advertise_the_decoder_field_section_limit() {
        let settings = local_settings();
        assert!(settings.contains(&H3Setting {
            id: frame::setting_id::MAX_FIELD_SECTION_SIZE,
            value: LOCAL_MAX_FIELD_SECTION_SIZE,
        }));
    }

    #[test]
    fn critical_stream_reset_maps_to_a_typed_h3_connection_error() {
        let error =
            map_peer_uni_stream_recv_error(QuicError::StreamReset(7), Some("control")).unwrap_err();
        let (code, reason) = connection_close_for_error(&error).unwrap();
        assert_eq!(code, error::H3_CLOSED_CRITICAL_STREAM);
        assert!(String::from_utf8(reason).unwrap().contains("reset control"));

        map_peer_uni_stream_recv_error(QuicError::StreamReset(7), None).unwrap();
        assert!(matches!(
            map_peer_uni_stream_recv_error(QuicError::InvalidPacket("bad packet".into()), None),
            Err(HttpError::Quic(QuicError::InvalidPacket(message)))
                if message == "bad packet"
        ));
    }

    #[test]
    fn every_field_section_rejects_forbidden_fields_and_pseudo_trailers() {
        let request = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.test".into()),
            (":path".into(), "/asset".into()),
            ("te".into(), "trailers".into()),
        ];
        validate_request_headers(&request).unwrap();

        for trailers in [
            vec![(":status".into(), "200".into())],
            vec![("connection".into(), "close".into())],
        ] {
            assert!(validate_request_trailers(&trailers).is_err());
            assert!(validate_response_trailers(&trailers).is_err());
        }

        let invalid_promise = vec![
            (":method".into(), "GET".into()),
            (":path".into(), "/missing-scheme".into()),
        ];
        assert!(validate_request_headers(&invalid_promise).is_err());
    }

    #[test]
    fn field_values_reject_leading_and_trailing_whitespace() {
        for value in [" value", "value ", "\tvalue", "value\t"] {
            assert!(validate_response_header("x-test", value.as_bytes()).is_err());
            assert!(validate_request_header("x-test", value.as_bytes()).is_err());
        }
    }

    #[test]
    fn request_te_accepts_only_a_bounded_list_of_trailers_members() {
        for value in [
            "trailers",
            "trailers, trailers",
            "trailers, ,\ttrailers,",
            "",
            ",",
        ] {
            validate_request_header("te", value.as_bytes()).unwrap();
        }

        for value in ["gzip", "trailers, gzip", "trailers;q=1"] {
            assert!(validate_request_header("te", value.as_bytes()).is_err());
        }

        let excessive_empty = ",".repeat(MAX_EMPTY_TE_ELEMENTS + 1);
        assert!(validate_request_header("te", excessive_empty.as_bytes()).is_err());

        let mut repeated = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.test".into()),
            (":path".into(), "/asset".into()),
        ];
        repeated.push(("te".into(), "trailers".into()));
        repeated.push(("te".into(), "trailers, trailers".into()));
        validate_request_headers(&repeated).unwrap();
    }

    #[test]
    fn buffered_request_api_rejects_connect_tunnels() {
        validate_buffered_request_method(Some(http::Method::GET.as_str())).unwrap();
        assert!(validate_buffered_request_method(Some(http::Method::CONNECT.as_str())).is_err());
        assert!(validate_outbound_response(
            &[],
            http::StatusCode::OK,
            Some(http::Method::CONNECT.as_str()),
            0,
        )
        .is_err());
    }

    #[test]
    fn request_pseudo_header_values_are_validated() {
        let valid = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.test:443".into()),
            (":path".into(), "/asset?q=1".into()),
        ];
        validate_request_headers(&valid).unwrap();

        for (name, invalid_value) in [
            (":method", "G ET"),
            (":scheme", "1https"),
            (":authority", "user@example.test"),
            (":authority", "bad host"),
            (":path", "relative/path"),
            (":path", " /edge-space"),
            (":path", "/line\rbreak"),
            (":path", "/nul\0byte"),
        ] {
            let mut headers = valid.clone();
            headers
                .iter_mut()
                .find(|(candidate, _)| candidate == name)
                .unwrap()
                .1 = invalid_value.into();
            assert!(
                validate_request_headers(&headers).is_err(),
                "accepted {name}: {invalid_value:?}"
            );
        }
    }

    #[test]
    fn asterisk_form_path_is_reserved_for_options() {
        let headers_for = |method: &str| {
            vec![
                (
                    ":method".into(),
                    bytes::Bytes::copy_from_slice(method.as_bytes()),
                ),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.test".into()),
                (":path".into(), "*".into()),
            ]
        };

        validate_request_headers(&headers_for("OPTIONS")).unwrap();
        for method in ["GET", "HEAD", "POST"] {
            assert!(validate_request_headers(&headers_for(method)).is_err());
        }
    }

    #[test]
    fn push_promises_allow_only_get_and_head_without_content() {
        for method in ["GET", "HEAD"] {
            validate_push_request_headers(&[
                (
                    ":method".into(),
                    bytes::Bytes::copy_from_slice(method.as_bytes()),
                ),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.test".into()),
                (":path".into(), "/asset".into()),
            ])
            .unwrap();
        }

        for method in ["CONNECT", "OPTIONS", "POST"] {
            let mut headers = vec![(":method".into(), method.into())];
            if method == "CONNECT" {
                headers.push((":authority".into(), "example.test:443".into()));
            } else {
                headers.push((":scheme".into(), "https".into()));
                headers.push((":path".into(), "/asset".into()));
            }
            assert!(validate_push_request_headers(&headers).is_err());
        }
    }

    #[test]
    fn body_forbidden_statuses_and_head_reject_data() {
        for (status, method) in [
            (http::StatusCode::OK, Some("HEAD")),
            (http::StatusCode::NO_CONTENT, Some("GET")),
            (http::StatusCode::RESET_CONTENT, Some("GET")),
            (http::StatusCode::NOT_MODIFIED, Some("GET")),
            (http::StatusCode::EARLY_HINTS, Some("GET")),
        ] {
            assert!(validate_response_body_semantics(&[], status, method, 1).is_err());
            validate_response_body_semantics(&[], status, method, 0).unwrap();
        }

        assert!(validate_outbound_response(&[], http::StatusCode::EARLY_HINTS, None, 0).is_err());
    }

    #[test]
    fn content_length_is_identical_decimal_and_matches_data() {
        let repeated = vec![
            ("content-length".into(), "004, 4".into()),
            ("content-length".into(), "4".into()),
        ];
        validate_request_body_semantics(&repeated, 4).unwrap();
        validate_response_body_semantics(&repeated, http::StatusCode::OK, Some("GET"), 4).unwrap();

        for invalid in [
            vec![("content-length".into(), "4, 5".into())],
            vec![("content-length".into(), "+4".into())],
            vec![("content-length".into(), "18446744073709551616".into())],
        ] {
            assert!(validate_request_headers(&[
                (":method".into(), "POST".into()),
                (":scheme".into(), "https".into()),
                (":path".into(), "/".into()),
                invalid[0].clone(),
            ])
            .is_err());
        }
        assert!(validate_request_body_semantics(&repeated, 3).is_err());
        assert!(
            validate_response_body_semantics(&repeated, http::StatusCode::OK, Some("GET"), 3,)
                .is_err()
        );
    }

    #[test]
    fn response_content_length_obeys_status_and_method_exceptions() {
        let length = vec![("content-length".into(), "9".into())];
        validate_response_body_semantics(&length, http::StatusCode::OK, Some("HEAD"), 0).unwrap();
        validate_response_body_semantics(&length, http::StatusCode::NOT_MODIFIED, Some("GET"), 0)
            .unwrap();
        assert!(validate_response_headers(&[
            (":status".into(), "204".into()),
            ("content-length".into(), "0".into()),
        ])
        .is_err());
        validate_response_headers(&[
            (":status".into(), "205".into()),
            ("content-length".into(), "0".into()),
        ])
        .unwrap();
        assert!(validate_response_headers(&[
            (":status".into(), "205".into()),
            ("content-length".into(), "1".into()),
        ])
        .is_err());
        assert!(validate_response_body_semantics(
            &length,
            http::StatusCode::OK,
            Some("CONNECT"),
            0,
        )
        .is_err());
        assert!(validate_response_trailers(&length).is_err());
    }

    #[test]
    fn connect_authority_requires_an_explicit_numeric_port() {
        for (authority, valid) in [
            ("example.test:443", true),
            ("[2001:db8::1]:65535", true),
            ("example.test", false),
            ("[::1]", false),
            ("example.test:", false),
            ("example.test:65536", false),
            ("example.test:service", false),
        ] {
            let fields = vec![
                (":method".into(), "CONNECT".into()),
                (
                    ":authority".into(),
                    bytes::Bytes::from_static(authority.as_bytes()),
                ),
            ];
            let result = validate_request_headers(&fields);
            if valid {
                result.unwrap();
            } else {
                assert!(
                    matches!(
                        result,
                        Err(HttpError::H3Stream {
                            code: error::H3_MESSAGE_ERROR,
                            ..
                        })
                    ),
                    "{authority}"
                );
            }
        }
    }

    #[test]
    fn connect_pseudo_headers_and_request_method_tracking_are_bounded() {
        let uri: http::Uri = "example.com:443".parse().unwrap();
        let headers = request_pseudo_headers(&http::Method::CONNECT, &uri).unwrap();
        validate_request_headers(&headers).unwrap();
        assert!(!headers.iter().any(|(name, _)| name == ":scheme"));
        assert!(!headers.iter().any(|(name, _)| name == ":path"));

        let mut methods = HashMap::new();
        for stream_id in 0..crate::MAX_TRACKED_REQUEST_METHODS as u64 {
            track_request_method(&mut methods, stream_id, "GET").unwrap();
        }
        assert!(track_request_method(&mut methods, u64::MAX, "GET").is_err());
        assert!(ensure_new_request_method_capacity(&methods).is_err());
        methods.remove(&0);
        track_request_method(&mut methods, u64::MAX, "GET").unwrap();
        ensure_push_parent_active(&methods, u64::MAX).unwrap();
        assert!(ensure_push_parent_active(&methods, 0).is_err());
    }

    #[test]
    fn request_priority_update_may_precede_the_request_stream() {
        // Pre-open identifiers are valid while they stay inside the
        // advertised client-bidi stream limit.
        validate_priority_update_request_id(0, 4).unwrap();
        validate_priority_update_request_id(12, 4).unwrap();
        validate_priority_update_request_id_shape(0).unwrap();
        validate_priority_update_request_id_shape(12).unwrap();
    }

    #[test]
    fn request_priority_update_beyond_the_advertised_stream_limit_is_an_id_error() {
        // With 4 permitted client-bidi streams, the largest valid ID is 12.
        let error = validate_priority_update_request_id(16, 4).unwrap_err();
        assert!(matches!(
            &error,
            HttpError::H3Connection {
                code: error::H3_ID_ERROR,
                message,
            } if message.contains("beyond the advertised")
        ));
        assert!(validate_priority_update_request_id(0, 0).is_err());
        // The outbound shape-only check deliberately has no range component.
        validate_priority_update_request_id_shape(16).unwrap();
    }

    #[test]
    fn priority_update_identifiers_are_role_appropriate_and_pushes_are_promised() {
        assert!(validate_priority_update_request_id(1, u64::MAX).is_err());
        assert!(validate_priority_update_request_id(2, u64::MAX).is_err());
        assert!(validate_priority_update_request_id(3, u64::MAX).is_err());

        validate_priority_update_push_id(Some(3), 3, 0).unwrap();
        validate_priority_update_push_id(Some(3), 3, 2).unwrap();
        assert!(validate_priority_update_push_id(Some(3), 3, 3).is_err());
        assert!(validate_priority_update_push_id(Some(2), 4, 3).is_err());
        assert!(validate_priority_update_push_id(None, 1, 0).is_err());
    }

    #[test]
    fn outbound_field_sections_honor_the_peer_limit() {
        let headers = [
            (":status".into(), "200".into()),
            ("x".into(), "value".into()),
        ];
        // (7 + 3 + 32) + (1 + 5 + 32) = 80.
        validate_outbound_field_section_size(&headers, None).unwrap();
        validate_outbound_field_section_size(&headers, Some(80)).unwrap();
        assert!(matches!(
            validate_outbound_field_section_size(&headers, Some(79)),
            Err(HttpError::LocalPolicy(message))
                if message.contains("SETTINGS_MAX_FIELD_SECTION_SIZE 79")
        ));
        assert!(validate_outbound_field_section_size(&[], Some(0)).is_ok());
        assert!(validate_outbound_field_section_size(&[("x".into(), "".into())], Some(0)).is_err());
    }

    #[test]
    fn requests_require_authority_or_host_and_reject_disagreement() {
        let base = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":path".into(), "/asset".into()),
        ];
        assert!(validate_request_headers(&base).is_err());

        let mut host_only = base.clone();
        host_only.push(("host".into(), "example.test:443".into()));
        validate_request_headers(&host_only).unwrap();

        let mut authority_only = base.clone();
        authority_only.insert(2, (":authority".into(), "example.test:443".into()));
        validate_request_headers(&authority_only).unwrap();

        let mut matching = authority_only.clone();
        matching.push(("host".into(), "EXAMPLE.TEST:443".into()));
        validate_request_headers(&matching).unwrap();

        let mut mismatched = authority_only.clone();
        mismatched.push(("host".into(), "other.test:443".into()));
        assert!(validate_request_headers(&mismatched).is_err());

        let mut duplicate_host = host_only;
        duplicate_host.push(("host".into(), "example.test:443".into()));
        assert!(validate_request_headers(&duplicate_host).is_err());
    }
}

/// An ordered HTTP/3 field section, including pseudo-headers and repeated fields.
pub type H3HeaderFields = Vec<(String, bytes::Bytes)>;

/// HTTP/3 request priority expressed using RFC 9218 priority-field syntax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H3Priority {
    urgency: u8,
    incremental: bool,
}

impl H3Priority {
    /// Create a priority with urgency `0..=7` and optional incremental delivery.
    pub fn new(urgency: u8, incremental: bool) -> Self {
        Self {
            urgency: urgency.min(7),
            incremental,
        }
    }

    fn as_header_value(self) -> String {
        if self.incremental {
            format!("u={}, i", self.urgency)
        } else {
            format!("u={}", self.urgency)
        }
    }
}

pub mod client;
pub mod connection;
pub mod error;
pub mod exchange;
pub mod frame;
pub mod qpack;
pub mod server;
