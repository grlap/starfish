//! HTTP/3 connection management (RFC 9114 §3).
//!
//! [`H3Connection`] wraps a [`QuicConnection`] and manages the HTTP/3
//! control streams and SETTINGS exchange. The first request/response operation
//! fixes the endpoint role so role-specific control frames and push streams
//! cannot cross paths. Received GOAWAY identifiers are validated according to
//! that role: server frames carry request Stream IDs, while client frames carry
//! the first rejected Push ID and immediately constrain server push admission.
//! Peer field-section limits are enforced before QPACK or request-stream
//! mutation. Inbound request PRIORITY_UPDATE frames require request-stream IDs
//! within the advertised client-bidirectional stream limit (`H3_ID_ERROR`
//! beyond it) but may precede the independently ordered request stream;
//! priority values are discarded and no per-priority state is retained.
//! Cancelling a push resets its parent only for a partial promise.
//! In-flight outbound push-to-stream associations are
//! bounded, retained while transport state is live, and removed after ACK-side
//! collection or `CANCEL_PUSH` cancellation. Local critical-stream bootstrap is
//! failure-atomic. Cancellation before a preface starts retains its stream ID
//! for retry. A partial preface silently terminates the QUIC connection. Requests that
//! the HTTP layer permanently abandons suppress transport receive notifications
//! while retaining QUIC final-size and flow-control accounting. Message readers
//! use receive-half liveness, so a terminal response half is rejected promptly
//! while whole-stream transport state remains active. An impossible QUIC
//! receive-state cleanup failure terminalizes the transport in release builds,
//! clears all request/push bookkeeping, and supersedes the primary operation
//! error while retaining that failure in the local terminal diagnostic so
//! callers cannot continue driving a dead connection or lose the trigger.
//! Direct polls, buffered reads, blocked uploads, critical stream writes
//! and FIN drains wake for the earliest initial gap. Servicing it leaves the
//! original read or send budget unchanged.
//! A cancelled direct request reader retires its stream before another
//! parser can start on the remaining bytes. A fresh reader requires offset zero.
//! Buffered sends share one deadline for credit waits and the DATA/FIN drain.
//! On a short write, requests and responses process peer control streams
//! before waiting for more credit. Uploads, response reads and push waits
//! share the same bounded read-ahead for buffered replies.
//! A streaming client shares one write budget across pending DATA and new
//! frames in a call. Streaming exchanges bound the final drain separately.
//! A retryable request-stream cancellation-capacity refusal leaves QUIC live,
//! retains either the tracked method or a bounded pre-tracking cleanup intent
//! for `abandon_request`; ordinary driving prunes an intent only after both
//! live stream state and any retained one-shot receive outcome are gone.
//! Request creation exposes a retained ID through
//! `HttpError::request_cleanup_stream_id`. Failed selected reads queue their
//! own reset retries, including when the one-shot client owns the ID.
//! Cleanup refusal cannot suppress a peer-visible close required by a
//! concurrent HTTP/3 connection-class error.
//! Peer protocol errors attempt a peer-visible application close under a
//! bounded cleanup deadline, then return the original HTTP/3 error regardless
//! of pacing or socket-readiness cleanup failure.
//! [`H3Connection::open_exchange`] delivers headers and DATA incrementally.
//! Dropping an exchange retains its cleanup intent and method slot when QUIC
//! needs cancellation capacity. Subsequent drives retry the same operation,
//! preserving the request FIN when only the response needs stopping.
//! Buffered request and response APIs accumulate through FIN before
//! frame decoding. Blocked uploads drive pushes and read buffered responses
//! (including early replies to the upload) under the same 8 MiB allowance
//! as buffered reads. Read-ahead retains a consumed FIN through QUIC
//! retirement. Selection requires a contiguous wire prefix. Cancelling
//! a selected read stops its response without resetting the submitted request.
//! At capacity QUIC backpressures those siblings. Stream-local failures stay
//! with the failed response, including receive-only cleanup retries.
//! Streaming exchanges never participate. A peer stop ends a buffered upload
//! without discarding the reply. Dropping a partial direct write resets a
//! response stream or abandons the connection for an incomplete critical frame.
//!
//! Response DATA lengths are charged from complete frame headers as bytes
//! arrive, while frame headers, non-DATA payloads, and one
//! retained decoded-frame value per frame consume an independently configurable
//! framing budget. Oversized declarations are therefore rejected before their
//! payload can grow the encoded accumulator without bound; forbidden control
//! and HTTP/2-reserved frame types fail from their headers before waiting for
//! their declared payload or performing nested decoding. Server-side requests
//! have independent raw-body and framing limits.

use super::H3HeaderFields;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use starfish_quic::{decode_varint, encode_varint, ConnectionState, QuicConnection, QuicError};
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use super::error;
use super::frame::{decode_all_frames_at_eof, H3Frame, H3Setting, MessageStreamLengthTracker};
use super::qpack::decoder::QpackDecoder;
use super::qpack::encoder::QpackEncoder;
use super::{
    connection_close_for_error, ensure_initial_headers_seen, ensure_message_stream_receive_active,
    ensure_new_request_method_capacity, ensure_outbound_push_capacity, ensure_push_parent_active,
    ensure_request_method_capacity, h3_connection_error, h3_connection_frame_unexpected,
    h3_critical_stream_send_error, h3_excessive_load, h3_frame_error, h3_id_error,
    h3_message_error, h3_stream_creation_error, local_settings, map_peer_uni_stream_recv_error,
    message_stream_receive_error, push_id_before_goaway, push_id_within_limit,
    qpack_decoder_stream_error, qpack_decompression_failed, qpack_encoder_stream_error,
    quic_cleanup_terminalized_transport, release_terminal_http3_bookkeeping,
    request_stream_reset_code_for_error, select_outbound_request_cleanup_error,
    select_terminal_cleanup_error, stream_cleanup_refusal_is_retryable,
    stream_reset_code_for_error, track_request_method, update_peer_goaway_id,
    update_peer_max_push_id, validate_buffered_request_method, validate_cancel_push_id,
    validate_outbound_field_section_size, validate_outbound_response,
    validate_priority_update_push_id, validate_priority_update_request_id,
    validate_priority_update_request_id_shape, validate_push_request_headers,
    validate_request_body_semantics, validate_request_headers, validate_request_trailers,
    validate_response_body_semantics, validate_response_headers, validate_response_trailers,
    validate_server_goaway_id, validate_settings, MessageRole, PendingPush, LOCAL_MAX_PUSH_ID,
    LOCAL_QPACK_BLOCKED_STREAMS, LOCAL_QPACK_MAX_TABLE_CAPACITY, MAX_H3_RESPONSE_FRAMING_SIZE,
};
use crate::error::HttpError;
use crate::{DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE, MAX_INFORMATIONAL_RESPONSES};

const CONTROL_STREAM_TYPE: u64 = 0x00;
const PUSH_STREAM_TYPE: u64 = 0x01;
const QPACK_ENCODER_STREAM_TYPE: u64 = 0x02;
const QPACK_DECODER_STREAM_TYPE: u64 = 0x03;
const MAX_UNI_STREAM_TYPE_BYTES: usize = 8;
const MAX_CONTROL_STREAM_PENDING_BYTES: usize = 64 * 1024;
const MAX_PUSH_STREAM_PENDING_BYTES: usize = 1024 * 1024;
const MAX_PUSH_STREAM_HEADER_BYTES: usize = 1024 * 1024;
const MAX_PUSH_STREAM_BODY_BYTES: usize = 1024 * 1024;
const MAX_PENDING_PUSHES: usize = LOCAL_MAX_PUSH_ID as usize + 1;
const MAX_PROMISED_PUSHES: usize = LOCAL_MAX_PUSH_ID as usize + 1;
const MAX_PIPELINED_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Undecoded prefix of a buffered response awaiting selection. Keep the frame
/// tracker across transport polls to charge each declaration once.
#[derive(Debug, Default)]
struct ResponsePrefix {
    bytes: Vec<u8>,
    /// QUIC can retire a stream as soon as this reader consumes its FIN.
    /// A complete prefix owns the entire message until selection or abandonment.
    fin: bool,
    tracker: Option<MessageStreamLengthTracker>,
}

impl ResponsePrefix {
    /// A changed limit invalidates the incremental scan. The next turn must
    /// check already buffered declarations even if no more bytes can be read.
    fn observe(&mut self, body_limit: usize, framing_limit: usize) -> Result<(), HttpError> {
        self.tracker
            .get_or_insert_with(|| {
                MessageStreamLengthTracker::new(MessageRole::Response, body_limit, framing_limit)
            })
            .observe(&self.bytes)
    }
}

/// Upper bound for pre-tracking inbound request cleanup intents retained after
/// QUIC refuses cancellation before mutation.
const MAX_PENDING_UNTRACKED_REQUEST_ABANDONS: usize = crate::MAX_TRACKED_REQUEST_METHODS;
/// Best-effort budget for sending a peer-visible close before returning the
/// original HTTP/3 connection error. Cleanup must never extend a hostile
/// peer's malformed-input request into an unbounded pacing/readiness wait.
const DIRECT_CONNECTION_CLOSE_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedRequestMethodCleanup {
    Tracked,
    UntrackedInbound,
}

#[derive(Clone, Copy)]
pub(super) enum ExchangeCleanup {
    Reset(u64),
    StopResponse(u64),
}

/// Only a buffered upload owns response read-ahead and can return its ID
/// on an early peer stop. Exchanges handle STOP_SENDING in their own state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    BufferedUpload,
    Stream,
}

/// A direct response can be reset independently. Critical streams cannot
/// be reset or continued with a new frame after a partial write.
enum DirectWriteKind {
    Response,
    Critical,
}

struct DirectWrite<'a> {
    conn: &'a mut H3Connection,
    id: u64,
    kind: DirectWriteKind,
    accepted: usize,
}

impl Drop for DirectWrite<'_> {
    fn drop(&mut self) {
        if self.accepted == 0 {
            return;
        }
        match self.kind {
            DirectWriteKind::Response => {
                self.conn
                    .cleanup_exchange(self.id, ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED));
            }
            DirectWriteKind::Critical => self.conn.abandon_critical_streams(),
        }
    }
}

/// The request method is registered only after the complete message is
/// validated. A cancelled parser can therefore need a reset without a slot.
struct DirectRequestRead<'a> {
    conn: &'a mut H3Connection,
    id: u64,
    cancel_on_drop: bool,
}

impl Drop for DirectRequestRead<'_> {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            let _ = self.conn.cancel_inbound_read(self.id);
        }
    }
}

/// A buffered send has no caller-owned ID yet. A selected read has taken
/// its prefix out of the shared allowance. Neither can simply disappear
/// on cancellation. Use the same retry path as dropped streaming exchanges.
struct BufferedOperation<'a> {
    conn: &'a mut H3Connection,
    id: u64,
    on_cancel: Option<ExchangeCleanup>,
}

impl Drop for BufferedOperation<'_> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.on_cancel {
            self.conn.buffered_responses.remove(&self.id);
            self.conn.dropped_exchange_resets.remove(&self.id);
            let _ = self.conn.cleanup_exchange(self.id, cleanup);
        }
    }
}

fn retain_untracked_request_abandon(
    pending: &mut HashSet<u64>,
    stream_id: u64,
) -> Result<(), HttpError> {
    if !pending.contains(&stream_id) && pending.len() >= MAX_PENDING_UNTRACKED_REQUEST_ABANDONS {
        return Err(h3_excessive_load(format!(
            "more than {MAX_PENDING_UNTRACKED_REQUEST_ABANDONS} untracked request cleanups retained"
        )));
    }
    pending.insert(stream_id);
    Ok(())
}

fn prune_retired_untracked_request_abandons(
    pending: &mut HashSet<u64>,
    mut is_stream_active: impl FnMut(u64) -> bool,
    mut is_stream_receive_active: impl FnMut(u64) -> bool,
) {
    pending
        .retain(|stream_id| is_stream_active(*stream_id) || is_stream_receive_active(*stream_id));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectionRole {
    Client,
    Server,
}

fn validate_peer_goaway_id(role: ConnectionRole, first_rejected_id: u64) -> Result<(), HttpError> {
    match role {
        ConnectionRole::Client => validate_server_goaway_id(first_rejected_id),
        ConnectionRole::Server => Ok(()),
    }
}

/// A server-pushed response received by an HTTP/3 client.
///
/// [`crate::H3Client::recv_push`] returns these headers and body before content
/// decoding. Use [`crate::H3Client::recv_push_decoded`] for a decoded response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H3Push {
    pub push_id: u64,
    pub request_headers: H3HeaderFields,
    pub response_headers: H3HeaderFields,
    pub body: Vec<u8>,
}

/// HTTP/3 connection wrapping a QUIC connection.
pub struct H3Connection {
    /// Underlying QUIC connection.
    pub(crate) quic: QuicConnection,
    /// QPACK encoder for outgoing headers.
    pub(crate) encoder: QpackEncoder,
    /// QPACK decoder for incoming headers.
    pub(crate) decoder: QpackDecoder,
    /// Peer's settings, once received.
    pub(crate) peer_settings: Option<Vec<H3Setting>>,
    /// Peer's maximum decoded field-section size, if advertised.
    peer_max_field_section_size: Option<u64>,
    /// Maximum DATA payload bytes accepted on a response stream.
    max_raw_response_body_size: Option<usize>,
    /// Explicit retained-framing budget for response streams, when set.
    ///
    /// `None` derives the effective default from the raw response-body
    /// ceiling; see [`super::derived_framing_default`].
    max_response_framing_size: Option<usize>,
    /// Maximum DATA payload bytes accepted on an inbound request stream.
    max_raw_request_body_size: usize,
    request_read_timeout: Duration,
    /// Explicit retained-framing budget for inbound request streams, when set.
    max_request_framing_size: Option<usize>,
    /// Whether the local control/QPACK streams have been opened.
    pub(crate) control_stream_opened: bool,
    critical_stream_failed: bool,
    /// A reserved uni stream waiting for its first byte. Only one preface
    /// is written at a time. The completed IDs below advance in setup order.
    pending_preface_id: Option<u64>,
    /// Stream ID of the local control stream once SETTINGS is queued.
    local_control_stream_id: Option<u64>,
    /// Stream ID of the local QPACK encoder stream, once opened.
    local_qpack_encoder_stream_id: Option<u64>,
    /// Stream ID of the local QPACK decoder stream, once opened.
    local_qpack_decoder_stream_id: Option<u64>,
    /// Incremental parse state for incoming unidirectional streams.
    uni_stream_states: HashMap<u64, UniStreamState>,
    /// Stream ID of the peer's control stream, once identified.
    peer_control_stream_id: Option<u64>,
    /// Stream ID of the peer's QPACK encoder stream, once identified.
    peer_qpack_encoder_stream_id: Option<u64>,
    /// Stream ID of the peer's QPACK decoder stream, once identified.
    peer_qpack_decoder_stream_id: Option<u64>,
    /// Peer's first rejected GOAWAY identifier.
    ///
    /// This is a request stream ID in the client role and a Push ID in the
    /// server role. It can be retained before the first role-specific API call;
    /// role-dependent validation is then completed by `assume_role`.
    peer_goaway_id: Option<u64>,
    /// Maximum push ID the peer has permitted us to use.
    peer_max_push_id: Option<u64>,
    /// Maximum push ID we have advertised to the peer, if any.
    local_max_push_id: Option<u64>,
    /// Next locally-generated push ID.
    next_local_push_id: u64,
    /// Outbound push stream IDs retained while the QUIC stream is cancellable.
    outbound_push_streams: HashMap<u64, u64>,
    /// Request methods retained until the corresponding server response is sent.
    request_methods: HashMap<u64, String>,
    /// Release the test peer once a flush leaves a committed FIN queued.
    #[cfg(test)]
    queued_fin_gate: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Registered before the first buffered write so an early reply can
    /// receive credit. A refused response keeps its error for its own reader.
    /// Allocate shared space in stream ID order when several streams are ready.
    buffered_responses: BTreeMap<u64, Result<ResponsePrefix, HttpError>>,
    /// Shared upper bound on wire bytes retained outside the selected read.
    prefetch_limit: usize,
    /// Maximum stall while other responses occupy the full allowance.
    prefetch_stall_timeout: Duration,
    /// Failed inbound request streams whose first abandonment attempt was
    /// refused before mutation by the cancelled-receive capacity bound.
    ///
    /// These streams fail before a method can be tracked, so this set retains
    /// the exact cleanup intent for a later [`Self::abandon_request`] retry.
    /// Its size is bounded and ordinary connection driving prunes IDs after
    /// both live stream state and any retained one-shot receive outcome end.
    pending_untracked_request_abandons: HashSet<u64>,
    /// Dropped exchanges and failed buffered reads need automatic cleanup retries.
    /// A failed sibling keeps its error and method slot until its caller collects it.
    dropped_exchange_resets: HashMap<u64, ExchangeCleanup>,
    /// Canonical promised request fields retained for every permitted push ID.
    ///
    /// The fixed local `MAX_PUSH_ID` policy allows only IDs 0 through 16 for
    /// the connection lifetime, so repeated-promise checking stays bounded.
    promised_pushes: HashMap<u64, H3HeaderFields>,
    /// Completed push streams waiting for their PUSH_PROMISE field section.
    pending_pushes: HashMap<u64, H3Push>,
    /// Completed pushed responses ready for the caller.
    ready_pushes: VecDeque<H3Push>,
    /// Push IDs already observed, retained to reject reuse after delivery.
    seen_push_ids: HashSet<u64>,
    /// Pushes canceled by this client; one late in-flight delivery is discarded.
    cancelled_incoming_pushes: HashSet<u64>,
    /// Whether a peer opened a server-only push stream before role selection.
    peer_sent_push_stream: bool,
    /// Role selected by the first request/response API used on this connection.
    role: Option<ConnectionRole>,
}

#[derive(Debug, Default)]
struct UniStreamState {
    stream_type: Option<u64>,
    push_id: Option<u64>,
    pending: Vec<u8>,
    /// Whether we have received a SETTINGS frame on this control stream.
    settings_seen: bool,
    push_header_blocks: Vec<Vec<u8>>,
    push_trailers_block: Option<Vec<u8>>,
    push_header_bytes: usize,
    push_saw_data: bool,
    push_body: Vec<u8>,
}

impl UniStreamState {
    fn ingest(&mut self, chunk: &[u8], fin: bool) -> Result<(), HttpError> {
        self.pending.extend_from_slice(chunk);

        if self.stream_type.is_none() {
            match decode_varint(&self.pending) {
                Ok((stream_type, consumed)) => {
                    self.stream_type = Some(stream_type);
                    self.pending.drain(..consumed);
                }
                Err(_) if fin => {
                    return Err(h3_stream_creation_error(
                        "truncated unidirectional stream type",
                    ));
                }
                Err(_) => {
                    if self.pending.len() > MAX_UNI_STREAM_TYPE_BYTES {
                        return Err(h3_connection_error(
                            error::H3_EXCESSIVE_LOAD,
                            "H3_EXCESSIVE_LOAD",
                            format!(
                                "unidirectional stream type exceeded {} bytes",
                                MAX_UNI_STREAM_TYPE_BYTES,
                            ),
                        ));
                    }
                    return Ok(());
                }
            }
        }

        self.ensure_pending_limit()?;
        Ok(())
    }

    fn stream_type(&self) -> Option<u64> {
        self.stream_type
    }

    fn ingest_push_id(&mut self, fin: bool) -> Result<Option<u64>, HttpError> {
        if self.push_id.is_some() {
            return Ok(self.push_id);
        }

        match decode_varint(&self.pending) {
            Ok((push_id, consumed)) => {
                self.push_id = Some(push_id);
                self.pending.drain(..consumed);
                Ok(self.push_id)
            }
            Err(_) if fin => Err(h3_stream_creation_error("truncated push stream push ID")),
            Err(_) => Ok(None),
        }
    }

    fn ingest_control_frames(&mut self, fin: bool) -> Result<Vec<H3Frame>, HttpError> {
        let mut frames = Vec::new();
        loop {
            match H3Frame::decode(&self.pending)? {
                Some((frame, consumed)) => {
                    self.pending.drain(..consumed);

                    // RFC 9114 §6.2.1: First frame on control stream MUST be SETTINGS
                    if !self.settings_seen {
                        match &frame {
                            H3Frame::Settings(_) => {
                                self.settings_seen = true;
                            }
                            _ => {
                                return Err(h3_connection_error(
                                    error::H3_MISSING_SETTINGS,
                                    "H3_MISSING_SETTINGS",
                                    format!(
                                        "first frame on control stream must be SETTINGS, got {:?}",
                                        std::mem::discriminant(&frame),
                                    ),
                                ));
                            }
                        }
                    } else if matches!(frame, H3Frame::Settings(_)) {
                        return Err(h3_connection_frame_unexpected(
                            "duplicate SETTINGS frame on control stream",
                        ));
                    }

                    // RFC 9114 §7.2.4: Reject frames not allowed on control stream
                    match &frame {
                        H3Frame::Data(_) | H3Frame::Headers(_) | H3Frame::PushPromise { .. } => {
                            return Err(h3_connection_frame_unexpected(
                                "frame type not allowed on control stream",
                            ));
                        }
                        _ => {}
                    }

                    frames.push(frame);
                }
                None if fin && !self.pending.is_empty() => {
                    return Err(h3_connection_error(
                        error::H3_FRAME_ERROR,
                        "H3_FRAME_ERROR",
                        "truncated control stream frame",
                    ));
                }
                None => break,
            }
        }

        self.ensure_pending_limit()?;
        Ok(frames)
    }

    fn ingest_push_frames(&mut self, fin: bool) -> Result<(), HttpError> {
        loop {
            match H3Frame::decode(&self.pending)? {
                Some((frame, consumed)) => {
                    self.pending.drain(..consumed);
                    match frame {
                        H3Frame::Headers(block) => {
                            if self.push_saw_data && self.push_trailers_block.is_none() {
                                self.record_push_header_bytes(block.len())?;
                                self.push_trailers_block = Some(block);
                            } else if !self.push_saw_data
                                && self.push_header_blocks.len() < MAX_INFORMATIONAL_RESPONSES + 2
                            {
                                self.record_push_header_bytes(block.len())?;
                                self.push_header_blocks.push(block);
                            } else {
                                return Err(h3_connection_frame_unexpected(
                                    "push stream exceeds the bounded informational/final/trailer HEADERS sequence",
                                ));
                            }
                        }
                        H3Frame::Data(data) => {
                            if self.push_header_blocks.is_empty() {
                                return Err(h3_connection_frame_unexpected(
                                    "DATA before HEADERS on push stream",
                                ));
                            }
                            self.push_saw_data = true;
                            if self.push_trailers_block.is_some() {
                                return Err(h3_connection_frame_unexpected(
                                    "DATA after trailers on push stream",
                                ));
                            }
                            self.ensure_push_body_capacity(data.len())?;
                            self.push_body.extend_from_slice(&data);
                        }
                        H3Frame::PushPromise { .. }
                        | H3Frame::Settings(_)
                        | H3Frame::GoAway(_)
                        | H3Frame::MaxPushId(_)
                        | H3Frame::CancelPush(_)
                        | H3Frame::PriorityUpdateRequest { .. }
                        | H3Frame::PriorityUpdatePush { .. } => {
                            return Err(h3_connection_frame_unexpected(
                                "invalid frame on push stream",
                            ));
                        }
                        H3Frame::Unknown { .. } => {}
                    }
                }
                None if fin && !self.pending.is_empty() => {
                    return Err(h3_frame_error("truncated push stream frame"));
                }
                None => break,
            }
        }

        self.ensure_pending_limit()?;
        Ok(())
    }

    fn record_push_header_bytes(&mut self, additional: usize) -> Result<(), HttpError> {
        let total = self.push_header_bytes.saturating_add(additional);
        if total > MAX_PUSH_STREAM_HEADER_BYTES {
            return Err(h3_excessive_load(format!(
                "push response header blocks buffered {total} bytes (limit {MAX_PUSH_STREAM_HEADER_BYTES})"
            )));
        }

        self.push_header_bytes = total;
        Ok(())
    }

    fn ensure_push_body_capacity(&self, additional: usize) -> Result<(), HttpError> {
        let total = self.push_body.len().saturating_add(additional);
        if total > MAX_PUSH_STREAM_BODY_BYTES {
            return Err(h3_excessive_load(format!(
                "push response body buffered {total} bytes (limit {MAX_PUSH_STREAM_BODY_BYTES})"
            )));
        }

        Ok(())
    }

    fn ensure_pending_limit(&self) -> Result<(), HttpError> {
        let (limit, label) = match self.stream_type {
            Some(CONTROL_STREAM_TYPE) => (MAX_CONTROL_STREAM_PENDING_BYTES, "control"),
            Some(PUSH_STREAM_TYPE) => (MAX_PUSH_STREAM_PENDING_BYTES, "push"),
            Some(_) => return Ok(()),
            None => (MAX_UNI_STREAM_TYPE_BYTES, "untyped"),
        };

        if self.pending.len() > limit {
            return Err(h3_connection_error(
                error::H3_EXCESSIVE_LOAD,
                "H3_EXCESSIVE_LOAD",
                format!(
                    "{label} unidirectional stream buffered {} bytes (limit {limit})",
                    self.pending.len(),
                ),
            ));
        }

        Ok(())
    }
}

fn received_push_stream_before_role(role: Option<ConnectionRole>) -> Result<bool, HttpError> {
    match role {
        Some(ConnectionRole::Client) => Ok(false),
        Some(ConnectionRole::Server) => Err(h3_stream_creation_error(
            "client opened a server-only push stream",
        )),
        None => Ok(true),
    }
}

fn h3_general_protocol_error(message: impl Into<String>) -> HttpError {
    h3_connection_error(
        error::H3_GENERAL_PROTOCOL_ERROR,
        "H3_GENERAL_PROTOCOL_ERROR",
        message,
    )
}

fn validate_local_max_push_id(current: Option<u64>, max_push_id: u64) -> Result<(), HttpError> {
    if max_push_id > LOCAL_MAX_PUSH_ID {
        return Err(HttpError::LocalPolicy(format!(
            "MAX_PUSH_ID {max_push_id} exceeds the local retained-push limit {LOCAL_MAX_PUSH_ID}",
        )));
    }
    if let Some(previous) = current {
        if max_push_id < previous {
            return Err(h3_id_error(format!(
                "locally advertised MAX_PUSH_ID decreased from {} to {}",
                previous, max_push_id,
            )));
        }
    }
    Ok(())
}

fn validate_incoming_push_id(
    local_max_push_id: Option<u64>,
    push_id: u64,
) -> Result<(), HttpError> {
    match local_max_push_id {
        Some(max_push_id) if push_id <= max_push_id => Ok(()),
        Some(max_push_id) => Err(h3_id_error(format!(
            "received push ID {push_id} above advertised MAX_PUSH_ID {max_push_id}",
        ))),
        None => Err(h3_id_error(format!(
            "received push ID {push_id} before advertising MAX_PUSH_ID",
        ))),
    }
}

fn validate_observed_push_id(
    promised_pushes: &HashMap<u64, H3HeaderFields>,
    seen_push_ids: &HashSet<u64>,
    push_id: u64,
) -> Result<(), HttpError> {
    if promised_pushes.contains_key(&push_id) || seen_push_ids.contains(&push_id) {
        return Ok(());
    }
    Err(h3_id_error(format!(
        "CANCEL_PUSH referenced unobserved push ID {push_id}"
    )))
}

fn validate_received_cancel_push_direction(role: Option<ConnectionRole>) -> Result<(), HttpError> {
    // RFC 9114 section 7.2.3 defines CANCEL_PUSH as a client request to cancel
    // a server push. A client therefore rejects this frame from its server.
    match role {
        Some(ConnectionRole::Server) => Ok(()),
        Some(ConnectionRole::Client) => Err(h3_connection_frame_unexpected(
            "server sent client-only CANCEL_PUSH",
        )),
        None => Err(h3_id_error(
            "CANCEL_PUSH arrived before any push direction was established",
        )),
    }
}

fn validate_received_priority_update_direction(
    role: Option<ConnectionRole>,
) -> Result<(), HttpError> {
    // RFC 9218 section 7.2 permits PRIORITY_UPDATE only on the client control
    // stream. Unlike a local role-selection error, receiving one from a server
    // is a connection-scoped H3_FRAME_UNEXPECTED violation.
    match role {
        Some(ConnectionRole::Server) => Ok(()),
        Some(ConnectionRole::Client) => Err(h3_connection_frame_unexpected(
            "server sent client-only PRIORITY_UPDATE",
        )),
        None => Ok(()),
    }
}

impl H3Connection {
    /// Create a new H3Connection from an established QUIC connection.
    pub fn new(quic: QuicConnection) -> Self {
        Self {
            quic,
            encoder: QpackEncoder::new(),
            decoder: QpackDecoder::with_capacity(
                LOCAL_QPACK_MAX_TABLE_CAPACITY as usize,
                LOCAL_QPACK_BLOCKED_STREAMS as usize,
            ),
            peer_settings: None,
            peer_max_field_section_size: None,
            max_raw_response_body_size: None,
            max_response_framing_size: None,
            max_raw_request_body_size: crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE,
            request_read_timeout: super::DEFAULT_REQUEST_READ_TIMEOUT,
            max_request_framing_size: None,
            control_stream_opened: false,
            critical_stream_failed: false,
            pending_preface_id: None,
            local_control_stream_id: None,
            local_qpack_encoder_stream_id: None,
            local_qpack_decoder_stream_id: None,
            uni_stream_states: HashMap::new(),
            peer_control_stream_id: None,
            peer_qpack_encoder_stream_id: None,
            peer_qpack_decoder_stream_id: None,
            peer_goaway_id: None,
            peer_max_push_id: None,
            local_max_push_id: None,
            next_local_push_id: 0,
            outbound_push_streams: HashMap::new(),
            request_methods: HashMap::new(),
            #[cfg(test)]
            queued_fin_gate: None,
            pending_untracked_request_abandons: HashSet::new(),
            dropped_exchange_resets: HashMap::new(),
            buffered_responses: BTreeMap::new(),
            prefetch_limit: MAX_PIPELINED_RESPONSE_BYTES,
            prefetch_stall_timeout: starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT,
            promised_pushes: HashMap::new(),
            pending_pushes: HashMap::new(),
            ready_pushes: VecDeque::new(),
            seen_push_ids: HashSet::new(),
            cancelled_incoming_pushes: HashSet::new(),
            peer_sent_push_stream: false,
            role: None,
        }
    }

    /// Set the maximum response DATA bytes buffered before content decoding.
    /// An explicit setting also caps cumulative inbound DATA on future streaming exchanges and tunnels.
    ///
    /// The default is [`DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE`]. The limit is
    /// independent of the decoded-output limit owned by [`crate::H3Client`]
    /// and does not apply to request bodies or pushed responses. Calling this
    /// method selects the client role. It fails if that role cannot be selected,
    /// either because the connection was already used in the server role or
    /// because buffered peer control state is invalid for a client.
    pub fn set_max_raw_response_body_size(&mut self, max: usize) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        self.set_client_max_raw_response_body_size(max);
        Ok(())
    }

    /// Set the maximum retained framing cost for a regular response stream.
    /// For streaming exchanges this bounds each retained HEADERS or PUSH_PROMISE including its wire header.
    ///
    /// Complete frame headers, non-DATA payloads, and retained decoded-frame
    /// metadata consume this independent budget. When it is not set
    /// explicitly, the effective default is derived from the raw DATA-body
    /// ceiling as `max(MAX_H3_RESPONSE_FRAMING_SIZE, ceiling / 8)`, so
    /// raising the body ceiling keeps compliant small-DATA-frame
    /// fragmentation decodable without weakening the proportional
    /// retained-memory bound; an explicit setting always wins. Calling this
    /// method selects the client role and fails if that role cannot be
    /// selected.
    pub fn set_max_response_framing_size(&mut self, max: usize) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        self.set_client_max_response_framing_size(max);
        Ok(())
    }

    fn effective_response_framing_size(&self) -> usize {
        self.max_response_framing_size.unwrap_or_else(|| {
            super::derived_framing_default(
                self.max_raw_response_body_size
                    .unwrap_or(DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE),
                MAX_H3_RESPONSE_FRAMING_SIZE,
            )
        })
    }

    fn effective_request_framing_size(&self) -> usize {
        self.max_request_framing_size.unwrap_or_else(|| {
            super::derived_framing_default(
                self.max_raw_request_body_size,
                super::MAX_H3_REQUEST_FRAMING_SIZE,
            )
        })
    }

    /// Set the maximum DATA bytes buffered for one inbound request body.
    ///
    /// The default is [`crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE`]. Aggregate
    /// DATA lengths are charged from frame headers before full payload
    /// arrival; oversized requests fail with
    /// [`HttpError::RawRequestBodyTooLarge`] and reset only that request
    /// stream. Calling this method selects the server role and fails if that
    /// role cannot be selected.
    pub fn set_max_raw_request_body_size(&mut self, max: usize) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Server)?;
        self.max_raw_request_body_size = max;
        Ok(())
    }

    /// Set the server-side time allowed to assemble a request through FIN.
    /// The same limit bounds an initial gap before byte zero becomes readable.
    pub fn set_request_read_timeout(&mut self, timeout: Duration) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Server)?;
        self.request_read_timeout = timeout;
        Ok(())
    }

    /// Set the maximum retained framing cost for one inbound request stream.
    ///
    /// Complete frame headers, non-DATA payloads, and retained decoded-frame
    /// metadata consume this budget independently of the raw request-body
    /// ceiling. When it is not set explicitly, the effective default is
    /// `max(MAX_H3_REQUEST_FRAMING_SIZE, request-body ceiling / 8)`; an
    /// explicit setting always wins. Calling this method selects the server
    /// role and fails if that role cannot be selected.
    pub fn set_max_request_framing_size(&mut self, max: usize) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Server)?;
        self.max_request_framing_size = Some(max);
        Ok(())
    }

    pub(crate) fn set_client_max_raw_response_body_size(&mut self, max: usize) {
        debug_assert!(matches!(self.role, Some(ConnectionRole::Client)));
        self.max_raw_response_body_size = Some(max);
        self.invalidate_prefix_limits();
    }

    pub(crate) fn set_client_max_response_framing_size(&mut self, max: usize) {
        debug_assert!(matches!(self.role, Some(ConnectionRole::Client)));
        self.max_response_framing_size = Some(max);
        self.invalidate_prefix_limits();
    }

    fn invalidate_prefix_limits(&mut self) {
        for prefix in self.buffered_responses.values_mut().flatten() {
            prefix.tracker = None;
        }
    }

    pub(super) async fn terminalize_connection_result<T>(
        &mut self,
        result: Result<T, HttpError>,
    ) -> Result<T, HttpError> {
        if let Some((code, reason)) = result.as_ref().err().and_then(connection_close_for_error) {
            if self
                .quic
                .close_with_timeout(
                    code,
                    &reason,
                    &Some(IOTimeout::Duration(DIRECT_CONNECTION_CLOSE_TIMEOUT)),
                )
                .await
                .is_err()
            {
                self.quic.abandon();
            }
            let transport_is_terminal = matches!(
                self.quic.state(),
                ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
            );
            release_terminal_http3_bookkeeping(
                &mut self.request_methods,
                &mut self.outbound_push_streams,
                transport_is_terminal,
            );
            if transport_is_terminal {
                self.clear_pending_requests();
            }
        }
        self.prune_retired_untracked_request_abandons();
        result
    }

    fn clear_pending_requests(&mut self) {
        self.buffered_responses.clear();
        self.dropped_exchange_resets.clear();
        self.pending_untracked_request_abandons.clear();
    }

    fn prune_retired_untracked_request_abandons(&mut self) {
        prune_retired_untracked_request_abandons(
            &mut self.pending_untracked_request_abandons,
            |stream_id| self.quic.is_stream_active(stream_id),
            |stream_id| self.quic.is_stream_receive_active(stream_id),
        );
    }

    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    pub(crate) fn preload_cancelled_receive_capacity_for_test(&mut self, available_slots: usize) {
        starfish_quic::unstable_test_hooks::preload_connection_cancelled_receive_capacity(
            &mut self.quic,
            available_slots,
        );
    }

    /// Return a failed message read after preserving any cleanup failure.
    ///
    /// Cleanup can either have already terminalized QUIC or can be a retryable
    /// cancellation-capacity refusal that left the connection live. Only the
    /// former suppresses another close attempt. A live connection must still
    /// process an HTTP/3 connection-class primary error so its peer observes
    /// the required CONNECTION_CLOSE.
    async fn finish_failed_message_read<T>(
        &mut self,
        read_error: HttpError,
        cleanup_error: Option<HttpError>,
    ) -> Result<T, HttpError> {
        let error = select_terminal_cleanup_error(read_error, cleanup_error);
        if matches!(
            self.quic.state(),
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        ) {
            Err(error)
        } else {
            self.terminalize_connection_result(Err(error)).await
        }
    }

    // Track the accepted prefix before every suspension. While a control or
    // QPACK frame is incomplete, a full poll_control could recursively write
    // more QPACK instructions ahead of its suffix. Sweep just the deadlines.
    async fn write_critical(&mut self, id: u64, data: &[u8]) -> Result<(), HttpError> {
        let deadline = std::time::Instant::now() + starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT;
        let mut write = DirectWrite {
            conn: self,
            id,
            kind: DirectWriteKind::Critical,
            accepted: 0,
        };
        let result = async {
            while write.accepted < data.len() {
                if std::time::Instant::now() >= deadline {
                    return Err(HttpError::Quic(QuicError::Io(
                        std::io::ErrorKind::TimedOut.into(),
                    )));
                }
                write.accepted +=
                    write
                        .conn
                        .quic
                        .stream_send(id, &data[write.accepted..], false)?;
                if write.accepted == data.len() {
                    break;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                match write.conn.poll_transport_before_gap(Some(remaining)).await {
                    Err(HttpError::Quic(e)) if e.is_transient_host_io_drive_error() => {
                        starfish_reactor::reactor::cooperative_yield().await;
                    }
                    other => other?,
                }
                write.conn.sweep_initial_gaps()?;
            }
            Ok(())
        }
        .await;
        // Explicit failures are handled by the caller. Only cancellation
        // after a partial write must abandon the connection here.
        write.accepted = 0;
        result
    }

    async fn send_critical_stream_all(
        &mut self,
        stream_id: u64,
        data: &[u8],
        stream_label: &str,
    ) -> Result<(), HttpError> {
        if let Err(source) = self.write_critical(stream_id, data).await {
            self.critical_stream_failed = true;
            let error = if connection_close_for_error(&source).is_some() {
                source
            } else {
                h3_critical_stream_send_error(stream_label, source)
            };
            return self.terminalize_connection_result(Err(error)).await;
        }
        Ok(())
    }

    fn assume_role(&mut self, role: ConnectionRole) -> Result<(), HttpError> {
        match self.role {
            Some(current) if current != role => Err(h3_message_error(
                "HTTP/3 connection cannot switch client/server roles",
            )),
            Some(_) => Ok(()),
            None => {
                if role == ConnectionRole::Client && self.peer_max_push_id.is_some() {
                    return Err(h3_connection_frame_unexpected(
                        "server sent MAX_PUSH_ID before the connection role was selected",
                    ));
                }
                if role == ConnectionRole::Server && self.peer_sent_push_stream {
                    return Err(h3_stream_creation_error(
                        "client opened a push stream before the connection role was selected",
                    ));
                }
                if let Some(first_rejected_id) = self.peer_goaway_id {
                    validate_peer_goaway_id(role, first_rejected_id)?;
                }
                self.role = Some(role);
                Ok(())
            }
        }
    }

    fn abandon_critical_streams(&mut self) {
        self.critical_stream_failed = true;
        self.pending_preface_id = None;
        self.quic.abandon();
        self.request_methods.clear();
        self.outbound_push_streams.clear();
        self.clear_pending_requests();
    }

    async fn write_preface(&mut self, stream_type: u64) -> Result<u64, HttpError> {
        let mut buf = Vec::new();
        encode_varint(stream_type, &mut buf).map_err(HttpError::Quic)?;
        if stream_type == CONTROL_STREAM_TYPE {
            H3Frame::Settings(local_settings()).encode(&mut buf)?;
        }
        let id = match self.pending_preface_id {
            Some(id) => id,
            None => {
                let id = self.quic.open_uni_stream().map_err(HttpError::Quic)?;
                self.pending_preface_id = Some(id);
                id
            }
        };
        // DirectWrite abandons a truncated frame on cancellation. With
        // zero accepted bytes the same stream can retry this whole preface.
        self.write_critical(id, &buf).await?;
        self.pending_preface_id = None;
        Ok(id)
    }

    /// Send the initial SETTINGS frame and open the QPACK streams.
    /// Direct QUIC owners must reserve at least 15 bytes per stream and
    /// 17 bytes total in their initial receive windows for HTTP/3 startup.
    /// Cancellation between complete prefaces or during the final flush
    /// allows retry. Cancelling a partially written preface closes QUIC.
    pub async fn open_control_stream(&mut self) -> Result<(), HttpError> {
        if self.critical_stream_failed {
            return Err(HttpError::LocalPolicy(
                "HTTP/3 local critical stream previously failed".into(),
            ));
        }
        if self.control_stream_opened {
            return Ok(());
        }

        let (connection, stream) = self.quic.initial_receive_windows();
        super::check_bootstrap_windows(connection, stream)?;
        let result = async {
            // Publish each completed ID before the next suspension. A
            // cancelled final flush therefore retries just the flush.
            if self.local_control_stream_id.is_none() {
                self.local_control_stream_id = Some(self.write_preface(CONTROL_STREAM_TYPE).await?);
            }
            if self.local_qpack_encoder_stream_id.is_none() {
                self.local_qpack_encoder_stream_id =
                    Some(self.write_preface(QPACK_ENCODER_STREAM_TYPE).await?);
            }
            if self.local_qpack_decoder_stream_id.is_none() {
                self.local_qpack_decoder_stream_id =
                    Some(self.write_preface(QPACK_DECODER_STREAM_TYPE).await?);
            }
            self.quic.flush().await.map_err(HttpError::Quic)
        }
        .await;

        match result {
            Ok(()) => {
                self.control_stream_opened = true;
                Ok(())
            }
            Err(error) if connection_close_for_error(&error).is_some() => {
                self.critical_stream_failed = true;
                self.pending_preface_id = None;
                self.terminalize_connection_result(Err(error)).await
            }
            Err(error) => {
                self.abandon_critical_streams();
                Err(error)
            }
        }
    }

    /// Drive QUIC I/O and then process any HTTP/3 unidirectional streams.
    pub async fn poll(&mut self) -> Result<(), HttpError> {
        // Queue pending cancellations before the transport waits. poll_control
        // retries after that wait because final-size feedback can release capacity.
        let result = self.retry_exchange_resets();
        self.terminalize_connection_result(result).await?;
        self.poll_for_read(None).await
    }

    /// Limit each QUIC wait by the first request or stream type that needs
    /// attention, even on a quiet socket. The caller owns the operation deadline.
    fn initial_gap_wait(&self) -> Option<Duration> {
        // A refused reset is already queued. Let QUIC wait for final-size
        // feedback instead of repeatedly polling with a zero timeout.
        self.quic
            .incoming_stream_gaps()
            .filter(|(id, _)| !self.dropped_exchange_resets.contains_key(id))
            .filter_map(|(id, gap)| {
                let budget = super::initial_gap_budget(id, self.request_read_timeout);
                match gap {
                    starfish_quic::InitialStreamGap::Waiting(elapsed) => {
                        Some(budget.saturating_sub(elapsed))
                    }
                    // A raw QUIC drive may have resolved a gap since the last
                    // control sweep. A timely resolution needs no further wake.
                    starfish_quic::InitialStreamGap::Resolved(elapsed) => {
                        (elapsed >= budget).then_some(Duration::ZERO)
                    }
                }
            })
            .min()
    }

    async fn poll_for_read(&mut self, reader_wait: Option<Duration>) -> Result<(), HttpError> {
        let result = self.poll_transport_before_gap(reader_wait).await;
        self.terminalize_connection_result(result).await?;
        self.poll_control().await
    }

    // Every caller must sweep the initial gaps even on a timeout or a tie
    // with the operation deadline. The caller decides whether it can also
    // process control frames and flush QPACK instructions at this point.
    async fn poll_transport_before_gap(
        &mut self,
        limit: Option<Duration>,
    ) -> Result<(), HttpError> {
        let timeout = self
            .initial_gap_wait()
            .into_iter()
            .chain(limit)
            .min()
            .map(IOTimeout::Duration);
        if matches!(timeout, Some(IOTimeout::Duration(left)) if left.is_zero()) {
            return Ok(());
        }
        match self.quic.poll_with_timeout(&timeout).await {
            Err(QuicError::Io(e))
                if timeout.is_some() && e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(())
            }
            result => result.map_err(HttpError::Quic),
        }
    }

    pub(super) async fn flush_pending(&mut self) -> Result<(), HttpError> {
        let result = self.quic.flush().await.map_err(HttpError::Quic);
        self.terminalize_connection_result(result).await?;
        self.poll_control().await
    }

    pub(super) async fn flush_finished_stream(&mut self, id: u64) -> Result<(), HttpError> {
        self.flush_message_since(Some(id), std::time::Instant::now())
            .await
    }

    // An unfinished streaming write needs only one successful flush. After
    // FIN, also drive feedback until that stream leaves the send queue.
    async fn flush_message_since(
        &mut self,
        drain: Option<u64>,
        started: std::time::Instant,
    ) -> Result<(), HttpError> {
        let timeout = starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT;
        // A flush may use up the congestion window. Each poll processes feedback
        // and flushes again. Unrelated traffic must not renew the budget.
        let mut flushed = false;
        loop {
            if self.quic.state() != ConnectionState::Connected {
                return Err(HttpError::ConnectionClosed);
            }
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(HttpError::Quic(QuicError::Io(
                    std::io::ErrorKind::TimedOut.into(),
                )));
            }
            // Both the first flush (pacing or socket readiness) and later
            // feedback waits can outlast a sibling's initial gap.
            let wait = self.initial_gap_wait().map_or(left, |gap| gap.min(left));
            if wait.is_zero() {
                self.poll_control().await?;
                continue;
            }
            let budget = Some(IOTimeout::Duration(wait));
            let result = if flushed {
                self.quic.poll_with_timeout(&budget).await
            } else {
                self.quic.flush_with_timeout(&budget).await
            };
            match result {
                Err(e) if e.is_transient_host_io_drive_error() => {
                    // A timer can wake us before the send budget expires.
                    // Sweep even on a tie, then retry the same drive phase.
                    self.poll_control().await?;
                    starfish_reactor::reactor::cooperative_yield().await;
                    continue;
                }
                other => {
                    self.terminalize_connection_result(other.map_err(HttpError::Quic))
                        .await?
                }
            }
            self.poll_control().await?;
            // A close discards queued STREAM frames, including accepted FINs.
            if self.quic.state() != ConnectionState::Connected {
                return Err(HttpError::ConnectionClosed);
            }
            if drain.is_none_or(|id| !self.quic.has_pending_stream_data(id)) {
                return Ok(());
            }
            #[cfg(test)]
            if let Some(gate) = self.queued_fin_gate.take() {
                assert!(self.quic.stream_send_closed(drain.unwrap()));
                gate.store(true, std::sync::atomic::Ordering::Release);
            }
            flushed = true;
        }
    }

    /// Send an HTTP request on a new bidirectional stream.
    ///
    /// Encodes the headers with QPACK, sends HEADERS + optional DATA frames.
    /// Returns the stream ID even if the peer stops the upload early.
    /// Collect the response or its reset with [`Self::read_response`].
    /// Dropping the upload or exhausting its deadline abandons both directions,
    /// even when FIN is already queued. A drain timeout discards any prefetched
    /// response because the caller has no response ID yet.
    ///
    /// Returns an error if the peer has sent a GOAWAY frame — no new requests
    /// should be initiated after receiving GOAWAY. If request transmission
    /// fails and pre-mutation cleanup is temporarily refused, the returned
    /// [`HttpError::request_cleanup_stream_id`] identifies the retained stream
    /// for a later [`Self::abandon_request`] retry.
    pub async fn send_request(
        &mut self,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<u64, HttpError> {
        self.send_request_fields(&text_fields(headers), body).await
    }

    /// Start a streaming request. The caller may send DATA and receive response
    /// events independently until both halves finish. The exchange borrows this
    /// connection until dropped, including while it waits for peer credit.
    /// Read or abandon every buffered response first. Otherwise this returns
    /// [`HttpError::LocalPolicy`] before allocating a request stream.
    pub async fn open_exchange(
        &mut self,
        headers: &H3HeaderFields,
    ) -> Result<super::exchange::H3Exchange<'_>, HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        // A streaming borrow prevents the caller from reading a buffered
        // reply. A serial peer might need that read to grant more credit
        // before it can serve this stream, even with bounded read-ahead.
        if !self.buffered_responses.is_empty() {
            return Err(HttpError::LocalPolicy(
                "receive or abandon outstanding buffered responses before opening a streaming exchange".into(),
            ));
        }
        let method = validate_request_headers(headers)?
            .method
            .expect("validated request method")
            .to_owned();
        let length = super::parse_content_length(headers)?;
        self.open_control_stream().await?;
        self.poll_control().await?;
        validate_outbound_field_section_size(headers, self.peer_max_field_section_size)?;
        if self.peer_goaway_id.is_some() {
            return Err(HttpError::ConnectionClosed);
        }
        ensure_new_request_method_capacity(&self.request_methods)?;
        let stream = self.quic.open_bidi_stream().map_err(HttpError::Quic);
        let id = self.terminalize_connection_result(stream).await?;
        self.request_methods.insert(id, method.clone());
        let wire = (|| {
            let mut wire = Vec::new();
            H3Frame::Headers(self.encoder.encode_header_block_bytes(id, headers)?)
                .encode(&mut wire)?;
            Ok(wire)
        })();
        let wire = wire.map_err(|e| self.finish_failed_outbound_request(id, e))?;
        let limits = (
            self.max_raw_response_body_size,
            self.effective_response_framing_size(),
        );
        let mut exchange = super::exchange::H3Exchange::client(self, id, method, length, limits);
        exchange.write_wire(&wire, false).await?;
        Ok(exchange)
    }

    pub(super) fn cleanup_exchange(
        &mut self,
        id: u64,
        cleanup: ExchangeCleanup,
    ) -> Option<HttpError> {
        if !self.request_methods.contains_key(&id) {
            return None;
        }
        let result =
            self.cleanup_request_transport(id, cleanup, FailedRequestMethodCleanup::Tracked);
        if matches!(&result, Some(HttpError::Quic(e)) if stream_cleanup_refusal_is_retryable(e)) {
            self.dropped_exchange_resets.insert(id, cleanup);
        }
        result
    }

    fn retry_exchange_resets(&mut self) -> Result<(), HttpError> {
        // Keep the other intents in the owner map. Terminal cleanup can clear
        // them together; an error local to one stream leaves the rest retryable.
        let ids: Vec<_> = self.dropped_exchange_resets.keys().copied().collect();
        for id in ids {
            self.retry_exchange_reset(id)?;
        }
        Ok(())
    }

    fn retry_exchange_reset(&mut self, id: u64) -> Result<(), HttpError> {
        let Some(cleanup) = self.dropped_exchange_resets.remove(&id) else {
            return Ok(());
        };
        if self.pending_untracked_request_abandons.contains(&id) {
            return self.cancel_inbound_read(id);
        }
        match self.cleanup_exchange(id, cleanup) {
            Some(HttpError::Quic(e)) if stream_cleanup_refusal_is_retryable(&e) => Ok(()),
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn cancel_inbound_read(&mut self, id: u64) -> Result<(), HttpError> {
        let code = error::H3_REQUEST_CANCELLED;
        match self.finish_failed_inbound_request(id, code) {
            Some(HttpError::Quic(e)) if stream_cleanup_refusal_is_retryable(&e) => {
                // Keep the intent even if more bytes arrive before capacity
                // recovers. The request may have no method slot yet.
                self.dropped_exchange_resets
                    .insert(id, ExchangeCleanup::Reset(code));
                Ok(())
            }
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub(super) fn complete_exchange(&mut self, id: u64) {
        self.request_methods.remove(&id);
    }

    pub(super) async fn with_buffered_cleanup<T>(
        &mut self,
        id: u64,
        on_cancel: ExchangeCleanup,
        operation: impl AsyncFnOnce(&mut Self) -> Result<T, HttpError>,
    ) -> Result<T, HttpError> {
        let mut guard = BufferedOperation {
            conn: self,
            id,
            on_cancel: Some(on_cancel),
        };
        let result = operation(guard.conn).await;
        // The caller handles explicit errors, either exposing the retained
        // request ID on creation failure or queuing the failed read's reset.
        guard.on_cancel = None;
        result
    }

    /// Send request fields, preserving arbitrary HTTP field value bytes.
    /// See [`Self::send_request`] for early responses and drain timeouts.
    pub async fn send_request_fields(
        &mut self,
        headers: &[(String, bytes::Bytes)],
        body: Option<&[u8]>,
    ) -> Result<u64, HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        let request = validate_request_headers(headers)?;
        validate_request_body_semantics(headers, body.map_or(0, <[u8]>::len))?;
        validate_buffered_request_method(request.method)?;

        self.open_control_stream().await?;
        self.poll_control().await?;

        validate_outbound_field_section_size(headers, self.peer_max_field_section_size)?;

        if self.peer_goaway_id.is_some() {
            return Err(HttpError::ConnectionClosed);
        }
        ensure_new_request_method_capacity(&self.request_methods)?;
        let stream_id_result = self.quic.open_bidi_stream().map_err(HttpError::Quic);
        let stream_id = self.terminalize_connection_result(stream_id_result).await?;

        // The identical capacity predicate immediately above reserves the only
        // fallible condition in track_request_method; no await or map mutation
        // can intervene between this stream allocation and the insertion.
        track_request_method(
            &mut self.request_methods,
            stream_id,
            request
                .method
                .expect("validated :method pseudo-header")
                .to_string(),
        )?;

        self.buffered_responses
            .insert(stream_id, Ok(ResponsePrefix::default()));
        let result = self
            .with_buffered_cleanup(
                stream_id,
                ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED),
                async |conn| {
                    let mut buf = Vec::new();

                    let header_block =
                        conn.encoder.encode_header_block_bytes(stream_id, headers)?;
                    let headers_frame = H3Frame::Headers(header_block);
                    headers_frame.encode(&mut buf)?;

                    // Optionally send DATA frame
                    if let Some(body_data) = body {
                        if !body_data.is_empty() {
                            let data_frame = H3Frame::Data(body_data.to_vec());
                            data_frame.encode(&mut buf)?;
                        }
                    }

                    conn.send_buffered_request(stream_id, &buf).await?;
                    Ok(stream_id)
                },
            )
            .await;
        result.map_err(|e| self.finish_failed_outbound_request(stream_id, e))
    }

    /// A peer may have to finish this response, an earlier one or a push
    /// before it can read the rest of this request.
    /// All retries share the original send budget, including prefetch time.
    async fn send_buffered_request(&mut self, id: u64, wire: &[u8]) -> Result<(), HttpError> {
        let started = std::time::Instant::now();
        if self
            .write_message(id, wire, WriteMode::BufferedUpload, true, started, &mut 0)
            .await?
        {
            // An early reply might already be complete. Reading it need not
            // drive QUIC again to flush the last frames of this upload.
            self.flush_qpack_stream_data().await?;
            self.flush_message_since(Some(id), started).await?;
        }
        Ok(())
    }

    /// Complete a prior short DATA write before the next frame or FIN.
    /// Both use the same deadline. No exchange reads another stream's DATA.
    pub(super) async fn write_exchange(
        &mut self,
        id: u64,
        pending: &[u8],
        wire: &[u8],
        fin: bool,
        started: std::time::Instant,
    ) -> Result<(), HttpError> {
        if !pending.is_empty() {
            self.write_message(id, pending, WriteMode::Stream, false, started, &mut 0)
                .await?;
        }
        self.write_message(id, wire, WriteMode::Stream, fin, started, &mut 0)
            .await?;
        // FIN must reach the exchange's committed state before another await.
        if !fin {
            self.flush_message_since(None, started).await?;
        }
        Ok(())
    }

    /// Write message bytes, returning false only when the peer stops a
    /// buffered upload early. Publish the accepted prefix before any
    /// suspension and return synchronously on FIN acceptance. A peer can
    /// block on control credit before reading more of our message.
    async fn write_message(
        &mut self,
        id: u64,
        wire: &[u8],
        mode: WriteMode,
        fin: bool,
        started: std::time::Instant,
        written: &mut usize,
    ) -> Result<bool, HttpError> {
        let remaining = || {
            let left = starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(QuicError::Io(std::io::ErrorKind::TimedOut.into()));
            }
            Ok(left)
        };
        let mut scratch = Vec::new();
        let result = async {
            loop {
                remaining()?;
                // QUIC queues FIN only when it accepts the entire suffix.
                match self.quic.stream_send(id, &wire[*written..], fin) {
                    Ok(n) => *written += n,
                    // This is a new stream and no earlier write queued FIN.
                    // A live connection with a closed writer received STOP_SENDING.
                    // Keep the response prefix and let the reader see FIN or reset.
                    Err(QuicError::Transport(
                        starfish_quic::TransportErrorCode::StreamStateError,
                        _,
                    )) if mode == WriteMode::BufferedUpload
                        && self.quic.state() == ConnectionState::Connected
                        && self.quic.stream_send_closed(id) =>
                    {
                        return Ok(false)
                    }
                    Err(e) => return Err(HttpError::Quic(e)),
                }
                if *written == wire.len() {
                    break;
                }
                // In stateless QPACK mode this consumes all ready uni streams
                // and retries deferred stops without waiting for peer input.
                self.poll_control().await?;
                if mode == WriteMode::BufferedUpload {
                    scratch.resize(16 * 1024, 0);
                    let prefetch = self.prefetch_responses(&mut scratch);
                    self.terminalize_connection_result(prefetch).await?;
                }
                // Flush the accepted prefix and any released control credit
                // before waiting for the peer or an earlier gap deadline.
                match self.poll_for_read(Some(remaining()?)).await {
                    Err(HttpError::Quic(e)) if e.is_transient_host_io_drive_error() => {
                        starfish_reactor::reactor::cooperative_yield().await;
                    }
                    other => other?,
                }
            }
            Ok(true)
        }
        .await;
        match result {
            Err(HttpError::Quic(source)) if *written != 0 => {
                Err(HttpError::Quic(QuicError::StreamSendIncomplete {
                    written: *written,
                    source: Box::new(source),
                }))
            }
            other => other,
        }
    }

    /// Read a response from a request stream.
    ///
    /// Reads HEADERS and DATA frames from the given stream and returns
    /// the decoded headers and body. Waiting can prefetch up to 8 MiB total
    /// from other buffered responses, including complete replies. At capacity
    /// sibling reads pause. If this read then stalls for 30 seconds,
    /// its read times out. If QUIC temporarily refuses cleanup after a read
    /// error, subsequent drives retry the reset with the original error code.
    /// Read or abandon every response to release space.
    /// Cancelling a pending read abandons this response. Its request FIN
    /// remains queued and the next drive retries a refused stop.
    pub async fn read_response(
        &mut self,
        stream_id: u64,
    ) -> Result<(H3HeaderFields, Vec<u8>), HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        if let std::collections::btree_map::Entry::Occupied(entry) =
            self.buffered_responses.entry(stream_id)
        {
            if entry.get().is_err() {
                // If STOP_SENDING is still pending, the deferred worker now
                // owns the method slot and releases it when QUIC accepts it.
                if !self.dropped_exchange_resets.contains_key(&stream_id) {
                    self.request_methods.remove(&stream_id);
                }
                return Err(entry.remove().unwrap_err());
            }
        }
        if self.dropped_exchange_resets.contains_key(&stream_id) {
            return Err(h3_message_error(format!(
                "request stream {stream_id} is awaiting cleanup"
            )));
        }
        let request_method = self
            .request_methods
            .get(&stream_id)
            .cloned()
            .ok_or_else(|| {
                h3_message_error(format!(
                    "unknown, completed, or abandoned request stream {stream_id}"
                ))
            })?;
        let result = self
            .with_buffered_cleanup(
                stream_id,
                ExchangeCleanup::StopResponse(error::H3_REQUEST_CANCELLED),
                async |conn| {
                    conn.read_message(
                        stream_id,
                        MessageRole::Response,
                        Some(request_method.as_str()),
                    )
                    .await
                },
            )
            .await;
        // read_message consumes the stream through FIN or returns a terminal
        // parse/transport error; its local accumulation cannot be retried.
        match result {
            Ok(response) => {
                self.request_methods.remove(&stream_id);
                Ok(response)
            }
            Err(read_error) => {
                let reset_code = stream_reset_code_for_error(&read_error);
                // The one-shot client never handed its caller the ID. Keep a
                // refused reset just as we keep a dropped reader's stop.
                let cleanup_error =
                    self.cleanup_exchange(stream_id, ExchangeCleanup::Reset(reset_code));
                self.finish_failed_message_read(read_error, cleanup_error)
                    .await
            }
        }
    }

    /// Drain contiguous prefixes before waiting for another datagram. A peer
    /// sending replies serially may need MAX_DATA or MAX_STREAM_DATA
    /// before it can even start the selected response.
    /// Returns whether the shared allowance is full.
    fn prefetch_responses(&mut self, buf: &mut [u8]) -> Result<bool, HttpError> {
        let body_limit = self
            .max_raw_response_body_size
            .unwrap_or(DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE);
        let framing_limit = self.effective_response_framing_size();
        let used: usize = self
            .buffered_responses
            .values()
            .flatten()
            .map(|p| p.bytes.len())
            .sum();
        let mut remaining = self.prefetch_limit.saturating_sub(used);
        let mut needs_stop = Vec::new();
        for (&id, slot) in &mut self.buffered_responses {
            let Ok(prefix) = slot else { continue };
            if !prefix.fin {
                let Some(snapshot) = self
                    .quic
                    .inspect_stream_receive(id)
                    .filter(|s| !s.ended_abnormally())
                else {
                    // QUIC owns any pending reset notification. Its response
                    // bytes can no longer be returned, so release them now.
                    remaining += prefix.bytes.len();
                    *prefix = ResponsePrefix::default();
                    continue;
                };
                // Even a known final size occupies aggregate credit until read.
                // A raw read may have left the next byte in the middle of a frame.
                use starfish_quic::StreamReceiveState::{DataReceived, Receiving, SizeKnown};
                if snapshot.read_offset() != prefix.bytes.len() as u64
                    || !matches!(snapshot.state(), Some(Receiving | SizeKnown | DataReceived))
                {
                    continue;
                }
            }
            let mut result = if !prefix.bytes.is_empty() && prefix.tracker.is_none() {
                prefix.observe(body_limit, framing_limit)
            } else {
                Ok(())
            };
            while result.is_ok() && remaining > 0 && !prefix.fin {
                let len = buf.len().min(remaining);
                match self.quic.stream_recv(id, &mut buf[..len]) {
                    Ok((0, false)) => break,
                    Ok((n, fin)) => {
                        prefix.fin = fin;
                        prefix.bytes.extend_from_slice(&buf[..n]);
                        remaining -= n;
                        result = prefix.observe(body_limit, framing_limit);
                    }
                    Err(e) => {
                        result = Err(message_stream_receive_error(MessageRole::Response, id, e))
                    }
                }
            }
            if let Err(error) = result {
                if connection_close_for_error(&error).is_some()
                    || matches!(
                        self.quic.state(),
                        ConnectionState::Closing
                            | ConnectionState::Draining
                            | ConnectionState::Closed
                    )
                {
                    return Err(error);
                }
                remaining += prefix.bytes.len();
                let code = stream_reset_code_for_error(&error);
                *slot = Err(error);
                self.dropped_exchange_resets
                    .insert(id, ExchangeCleanup::StopResponse(code));
                needs_stop.push(id);
            }
        }
        for id in needs_stop {
            self.retry_exchange_reset(id)?;
        }
        Ok(remaining == 0)
    }

    /// Only a stalled selected read at capacity needs a deadline. Receiving
    /// traffic for other streams must not move that deadline forward.
    fn response_poll_timeout(
        &mut self,
        buf: &mut [u8],
        selected_progress: bool,
        stalled_since: &mut Option<std::time::Instant>,
        now: std::time::Instant,
    ) -> Result<Option<Duration>, HttpError> {
        // The selected reader still owns the bytes in buf until it consumes
        // this result. Only an empty, non-final read lends scratch to siblings.
        if selected_progress {
            *stalled_since = None;
            return Ok(None);
        }
        if self.buffered_responses.is_empty() || !self.prefetch_responses(buf)? {
            *stalled_since = None;
            return Ok(None);
        }
        let since = *stalled_since.get_or_insert(now);
        let left = self
            .prefetch_stall_timeout
            .saturating_sub(now.saturating_duration_since(since));
        if left.is_zero() {
            return Err(HttpError::Quic(QuicError::Io(
                std::io::ErrorKind::TimedOut.into(),
            )));
        }
        Ok(Some(left))
    }

    async fn read_message(
        &mut self,
        stream_id: u64,
        role: MessageRole,
        request_method: Option<&str>,
    ) -> Result<(H3HeaderFields, Vec<u8>), HttpError> {
        self.poll_control().await?;

        let (body_limit, framing_limit) = match role {
            MessageRole::Request => (
                self.max_raw_request_body_size,
                self.effective_request_framing_size(),
            ),
            MessageRole::Response => (
                self.max_raw_response_body_size
                    .unwrap_or(DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE),
                self.effective_response_framing_size(),
            ),
        };
        let mut prefix = match role {
            MessageRole::Request => ResponsePrefix::default(),
            MessageRole::Response => self
                .buffered_responses
                .remove(&stream_id)
                .transpose()?
                .unwrap_or_default(),
        };
        if !prefix.fin {
            match self.quic.inspect_stream_receive(stream_id) {
                Some(snapshot) if !snapshot.ended_abnormally() => {
                    if snapshot.read_offset() != prefix.bytes.len() as u64 {
                        return Err(HttpError::LocalPolicy(format!(
                            "{} {stream_id} was read outside the buffered reader",
                            role.stream_label()
                        )));
                    }
                }
                // A live or retired reset must be read from QUIC before
                // validating any old prefix against the current limits.
                _ => prefix.bytes.clear(),
            }
        }
        let started = std::time::Instant::now();
        let mut saturated_since = None;
        let accumulated = MessageStreamLengthTracker::new(role, body_limit, framing_limit)
            .read_after_prefix(prefix.bytes, prefix.fin, async |buf| {
                let mut time_left = if role == MessageRole::Request {
                    // A sweep may just have rejected this request. A refused
                    // reset leaves the late bytes readable until retry.
                    if self.dropped_exchange_resets.contains_key(&stream_id)
                        && self.pending_untracked_request_abandons.contains(&stream_id)
                    {
                        return Err(super::request_read_timeout_error(stream_id));
                    }
                    Some(super::request_read_time_left(
                        started,
                        self.request_read_timeout,
                        stream_id,
                    )?)
                } else {
                    None
                };
                let (n, fin) = self
                    .quic
                    .stream_recv(stream_id, buf)
                    .map_err(|error| message_stream_receive_error(role, stream_id, error))?;
                if n == 0 && !fin {
                    ensure_message_stream_receive_active(role, stream_id, || {
                        Ok(self.quic.is_stream_receive_active(stream_id))
                    })?;
                }
                if role == MessageRole::Response {
                    time_left = self.response_poll_timeout(
                        buf,
                        n != 0 || fin,
                        &mut saturated_since,
                        std::time::Instant::now(),
                    )?;
                }
                if n == 0 && !fin {
                    self.poll_for_read(time_left).await?;
                }
                Ok((n, fin))
            })
            .await?;

        // Decode frames with request-stream validation (RFC 9114 §4.1):
        //   HEADERS (initial) → DATA* → HEADERS (trailers, optional)
        // Control frames are not allowed on request streams.
        let mut headers = Vec::new();
        let mut body = Vec::new();
        let mut saw_initial_headers = false;
        let mut saw_trailers = false;
        let mut informational_responses = 0;
        let mut response_status = None;

        for frame in decode_all_frames_at_eof(&accumulated)? {
            match frame {
                H3Frame::Headers(block) => {
                    if !saw_initial_headers {
                        let decoded = self.decode_header_block_wait(stream_id, &block).await?;
                        match role {
                            MessageRole::Request => {
                                validate_request_headers(&decoded)?;
                                headers = decoded;
                                saw_initial_headers = true;
                            }
                            MessageRole::Response => {
                                let status = validate_response_headers(&decoded)?;
                                if status.is_informational() {
                                    informational_responses += 1;
                                    if informational_responses > MAX_INFORMATIONAL_RESPONSES {
                                        return Err(h3_message_error(format!(
                                            "more than {MAX_INFORMATIONAL_RESPONSES} informational responses"
                                        )));
                                    }
                                } else {
                                    response_status = Some(status);
                                    headers = decoded;
                                    saw_initial_headers = true;
                                }
                            }
                        }
                    } else if !saw_trailers {
                        // Trailers — decode but don't overwrite initial headers
                        let trailers = self.decode_header_block_wait(stream_id, &block).await?;
                        match role {
                            MessageRole::Request => validate_request_trailers(&trailers)?,
                            MessageRole::Response => validate_response_trailers(&trailers)?,
                        }
                        saw_trailers = true;
                    } else {
                        return Err(h3_connection_frame_unexpected(
                            "more than two HEADERS frames on request stream",
                        ));
                    }
                }
                H3Frame::Data(data) => {
                    if !saw_initial_headers {
                        return Err(h3_connection_frame_unexpected(
                            "DATA before HEADERS on request stream",
                        ));
                    }
                    if saw_trailers {
                        return Err(h3_connection_frame_unexpected(
                            "DATA after trailers on request stream",
                        ));
                    }
                    body.extend_from_slice(&data);
                }
                H3Frame::Settings(_)
                | H3Frame::GoAway(_)
                | H3Frame::MaxPushId(_)
                | H3Frame::CancelPush(_)
                | H3Frame::PriorityUpdateRequest { .. }
                | H3Frame::PriorityUpdatePush { .. } => {
                    return Err(h3_connection_frame_unexpected(
                        "control frame on request stream",
                    ));
                }
                H3Frame::PushPromise {
                    push_id,
                    headers: block,
                } => {
                    if matches!(role, MessageRole::Request) {
                        return Err(h3_connection_frame_unexpected(
                            "PUSH_PROMISE on request stream",
                        ));
                    }
                    let promised = self.decode_header_block_wait(stream_id, &block).await?;
                    self.store_promised_push(push_id, promised)?;
                }
                H3Frame::Unknown { .. } => {
                    // Unknown frame types MUST be ignored (RFC 9114 §9)
                }
            }
        }

        ensure_initial_headers_seen(saw_initial_headers, "request/response")?;
        match role {
            MessageRole::Request => validate_request_body_semantics(&headers, body.len())?,
            MessageRole::Response => {
                if let Some(status) = response_status {
                    validate_response_body_semantics(&headers, status, request_method, body.len())?;
                }
            }
        }
        Ok((headers, body))
    }

    /// Read a request from a stream (server side).
    ///
    /// Start at offset zero. Dropping a pending read cancels this request.
    /// If cancellation capacity is full, subsequent drives retry cleanup.
    /// Continue with another stream instead of restarting the cancelled read.
    pub async fn read_request(
        &mut self,
        stream_id: u64,
    ) -> Result<(H3HeaderFields, Vec<u8>), HttpError> {
        self.assume_role(ConnectionRole::Server)?;
        if self.dropped_exchange_resets.contains_key(&stream_id) {
            return Err(super::retired_message_stream_error(
                MessageRole::Request,
                stream_id,
            ));
        }
        if let Err(error) = ensure_request_method_capacity(&self.request_methods, stream_id) {
            let reset_code = request_stream_reset_code_for_error(&error);
            let cleanup_error = self.finish_failed_inbound_request(stream_id, reset_code);
            return self.finish_failed_message_read(error, cleanup_error).await;
        }
        let result = async {
            let (headers, body) = {
                let mut read = DirectRequestRead {
                    conn: self,
                    id: stream_id,
                    cancel_on_drop: true,
                };
                let result = read
                    .conn
                    .read_message(stream_id, MessageRole::Request, None)
                    .await;
                read.cancel_on_drop = false;
                result?
            };
            let request = validate_request_headers(&headers)?;
            track_request_method(
                &mut self.request_methods,
                stream_id,
                request
                    .method
                    .expect("validated :method pseudo-header")
                    .to_string(),
            )?;
            Ok((headers, body))
        }
        .await;
        match result {
            Ok(request) => Ok(request),
            Err(read_error) => {
                let reset_code = request_stream_reset_code_for_error(&read_error);
                let cleanup_error = self.finish_failed_inbound_request(stream_id, reset_code);
                self.finish_failed_message_read(read_error, cleanup_error)
                    .await
            }
        }
    }

    /// Send a final response on a request stream (server side).
    ///
    /// Status- and request-method-defined body prohibitions are enforced.
    /// After critical stream setup (see [`Self::open_control_stream`]),
    /// dropping the write before acceptance allows retry. Cancelling after
    /// a partial write resets the response and retires the request.
    /// Once QUIC accepts FIN, the request is retired. Successful return means
    /// this stream's DATA and FIN have left the queue. ACKs can follow later.
    /// Once QUIC accepts FIN, a peer STOP_SENDING also completes the drain
    /// successfully by cancelling the remaining transmission.
    pub async fn send_response(
        &mut self,
        stream_id: u64,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<(), HttpError> {
        self.send_response_fields(stream_id, &text_fields(headers), body)
            .await
    }

    /// Send response fields with byte-preserving values and the same completion
    /// guarantees as [`Self::send_response`].
    pub async fn send_response_fields(
        &mut self,
        stream_id: u64,
        headers: &[(String, bytes::Bytes)],
        body: Option<&[u8]>,
    ) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Server)?;
        self.open_control_stream().await?;
        self.poll_control().await?;

        let status = validate_response_headers(headers)?;
        if self.dropped_exchange_resets.contains_key(&stream_id) {
            return Err(h3_message_error(format!(
                "response stream {stream_id} is awaiting cleanup"
            )));
        }
        let request_method = self.request_methods.get(&stream_id).ok_or_else(|| {
            h3_message_error(format!(
                "unknown, completed, or abandoned request stream {stream_id}"
            ))
        })?;
        validate_outbound_response(
            headers,
            status,
            Some(request_method.as_str()),
            body.map_or(0, <[u8]>::len),
        )?;
        validate_outbound_field_section_size(headers, self.peer_max_field_section_size)?;

        let mut buf = Vec::new();

        let header_block = self.encoder.encode_header_block_bytes(stream_id, headers)?;
        let headers_frame = H3Frame::Headers(header_block);
        headers_frame.encode(&mut buf)?;

        if let Some(body_data) = body {
            if !body_data.is_empty() {
                let data_frame = H3Frame::Data(body_data.to_vec());
                data_frame.encode(&mut buf)?;
            }
        }

        self.send_response_wire(stream_id, &buf, std::time::Instant::now())
            .await
    }

    async fn send_response_wire(
        &mut self,
        stream_id: u64,
        buf: &[u8],
        started: std::time::Instant,
    ) -> Result<(), HttpError> {
        let result = {
            let mut write = DirectWrite {
                conn: self,
                id: stream_id,
                kind: DirectWriteKind::Response,
                accepted: 0,
            };
            let result = write
                .conn
                .write_message(
                    stream_id,
                    buf,
                    WriteMode::Stream,
                    true,
                    started,
                    &mut write.accepted,
                )
                .await;
            // Only cancellation uses Drop. Explicit errors are handled below.
            write.accepted = 0;
            result
        };
        if let Err(error) = result {
            return Err(select_terminal_cleanup_error(
                error,
                self.finish_failed_request(stream_id, error::H3_REQUEST_CANCELLED),
            ));
        }
        // FIN is committed. Even if the subsequent drain is interrupted, no
        // second response may be appended or reset the accepted one.
        self.request_methods.remove(&stream_id);
        self.flush_qpack_stream_data().await?;
        self.flush_message_since(Some(stream_id), started).await
    }

    /// Send a PRIORITY_UPDATE frame for a request stream on the control stream.
    /// RFC 9218 permits the update to precede opening that request stream.
    /// Credit waits keep the original write deadline and wake for earlier
    /// initial gaps, including a peer stream missing its type byte.
    /// Cancelling after only part of a frame is accepted abandons the
    /// connection because no subsequent frame can repair the missing suffix.
    pub async fn send_priority_update(
        &mut self,
        stream_id: u64,
        value: &[u8],
    ) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        validate_priority_update_request_id_shape(stream_id)?;
        self.open_control_stream().await?;
        let control_stream_id = self
            .local_control_stream_id
            .ok_or_else(|| HttpError::Parse("local control stream missing".into()))?;

        let mut buf = Vec::new();
        H3Frame::PriorityUpdateRequest {
            stream_id,
            value: value.to_vec(),
        }
        .encode(&mut buf)?;
        self.send_critical_stream_all(control_stream_id, &buf, "control")
            .await?;
        self.flush_pending().await
    }

    /// Advertise the maximum push ID the peer may use for server push.
    pub async fn send_max_push_id(&mut self, max_push_id: u64) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        validate_local_max_push_id(self.local_max_push_id, max_push_id)?;
        self.open_control_stream().await?;
        let control_stream_id = self
            .local_control_stream_id
            .ok_or_else(|| HttpError::Parse("local control stream missing".into()))?;

        let mut buf = Vec::new();
        H3Frame::MaxPushId(max_push_id).encode(&mut buf)?;
        self.send_critical_stream_all(control_stream_id, &buf, "control")
            .await?;
        self.local_max_push_id = Some(max_push_id);
        self.flush_pending().await
    }

    /// Send a server push promise plus push stream for a final pushed response.
    ///
    /// The promised request must be a content-free GET or HEAD, its parent must
    /// still await a final response, and its final response status/body
    /// semantics are validated before any bytes are sent. Once the complete
    /// promise is queued, a later pushed-stream failure resets only that push;
    /// it does not cancel the parent's request/response exchange.
    ///
    /// Cancelling an unfinished push resets the push stream. Only a partial
    /// promise also resets the parent. Cancellation after push FIN acceptance
    /// leaves both streams queued for the next connection drive.
    pub async fn send_push(
        &mut self,
        parent_stream_id: u64,
        request_headers: &[(&str, &str)],
        response_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<u64, HttpError> {
        self.send_push_fields(
            parent_stream_id,
            &text_fields(request_headers),
            &text_fields(response_headers),
            body,
        )
        .await
    }

    /// Send a push promise and response with byte-preserving field values.
    pub async fn send_push_fields(
        &mut self,
        parent_stream_id: u64,
        request_headers: &[(String, bytes::Bytes)],
        response_headers: &[(String, bytes::Bytes)],
        body: Option<&[u8]>,
    ) -> Result<u64, HttpError> {
        self.assume_role(ConnectionRole::Server)?;
        self.open_control_stream().await?;
        self.poll_control().await?;
        if self.dropped_exchange_resets.contains_key(&parent_stream_id) {
            return Err(h3_message_error("push parent is awaiting cleanup"));
        }
        ensure_push_parent_active(&self.request_methods, parent_stream_id)?;

        let request_pseudo = validate_push_request_headers(request_headers)?;
        let status = validate_response_headers(response_headers)?;
        validate_outbound_response(
            response_headers,
            status,
            request_pseudo.method,
            body.map_or(0, <[u8]>::len),
        )?;
        validate_outbound_field_section_size(request_headers, self.peer_max_field_section_size)?;
        validate_outbound_field_section_size(response_headers, self.peer_max_field_section_size)?;

        if !push_id_within_limit(self.next_local_push_id, self.peer_max_push_id) {
            return Err(HttpError::LocalPolicy(
                "peer did not permit another server push".into(),
            ));
        }
        if !push_id_before_goaway(self.next_local_push_id, self.peer_goaway_id) {
            return Err(HttpError::ConnectionClosed);
        }
        self.outbound_push_streams
            .retain(|_, stream_id| self.quic.is_stream_active(*stream_id));
        ensure_outbound_push_capacity(self.outbound_push_streams.len())?;
        let push_id = self.next_local_push_id;

        let request_block = self
            .encoder
            .encode_header_block_bytes(parent_stream_id, request_headers)?;
        let mut promise_buf = Vec::new();
        H3Frame::PushPromise {
            push_id,
            headers: request_block,
        }
        .encode(&mut promise_buf)?;

        let push_stream_id = self.quic.open_uni_stream().map_err(HttpError::Quic)?;
        let push_buf = match (|| -> Result<Vec<u8>, HttpError> {
            let mut push_buf = Vec::new();
            encode_varint(PUSH_STREAM_TYPE, &mut push_buf).map_err(HttpError::Quic)?;
            encode_varint(push_id, &mut push_buf).map_err(HttpError::Quic)?;
            let response_block = self
                .encoder
                .encode_header_block_bytes(push_stream_id, response_headers)?;
            H3Frame::Headers(response_block).encode(&mut push_buf)?;
            if let Some(body) = body {
                if !body.is_empty() {
                    H3Frame::Data(body.to_vec()).encode(&mut push_buf)?;
                }
            }
            Ok(push_buf)
        })() {
            Ok(push_buf) => push_buf,
            Err(build_error) => {
                let cleanup_error = self.cancel_failed_push_stream(push_stream_id);
                return Err(select_terminal_cleanup_error(build_error, cleanup_error));
            }
        };

        let mut send = PendingPush {
            conn: self,
            push_id,
            stream: push_stream_id,
            parent: parent_stream_id,
            promise_len: promise_buf.len(),
            accepted: 0,
            cleanup: Some(Self::finish_failed_push),
        };
        let result = async {
            send.conn.flush_qpack_stream_data().await?;
            // Reserve before either stream can expose the ID. Even a
            // cancelled partial promise must never reuse it.
            send.conn.next_local_push_id += 1;
            send.conn
                .outbound_push_streams
                .insert(push_id, push_stream_id);
            send.conn
                .write_message(
                    parent_stream_id,
                    &promise_buf,
                    WriteMode::Stream,
                    false,
                    std::time::Instant::now(),
                    &mut send.accepted,
                )
                .await?;
            send.conn
                .write_message(
                    push_stream_id,
                    &push_buf,
                    WriteMode::Stream,
                    true,
                    std::time::Instant::now(),
                    &mut 0,
                )
                .await?;
            Ok(())
        }
        .await;
        send.finish(result)?;
        if let Err(error) = self.flush_pending().await {
            let cleanup = self.finish_failed_push(push_id, push_stream_id, None);
            return Err(select_terminal_cleanup_error(error, cleanup));
        }
        Ok(push_id)
    }

    /// Return the next completed pushed response, if one is ready.
    pub fn accept_push(&mut self) -> Option<H3Push> {
        accept_ready_push(&mut self.ready_pushes)
    }

    pub(super) async fn wait_for_push(&mut self) -> Result<H3Push, HttpError> {
        if let Some(push) = self.accept_push() {
            return Ok(push);
        }
        let mut stalled_since = None;
        let mut scratch = vec![0; 16384];
        loop {
            // A serial server may need credit for another response before
            // it can open the promised stream. Keep that response resumable.
            let control = self.poll_control_inner().await;
            if self.terminalize_connection_result(control).await? {
                stalled_since = None;
            }
            if let Some(push) = self.accept_push() {
                return Ok(push);
            }
            let wait = self.response_poll_timeout(
                &mut scratch,
                false,
                &mut stalled_since,
                std::time::Instant::now(),
            );
            let wait = self.terminalize_connection_result(wait).await?;
            let result = self.poll_transport_before_gap(wait).await;
            self.terminalize_connection_result(result).await?;
        }
    }

    /// Cancel an abandoned request/response stream and release its retained state.
    ///
    /// Queues QUIC `STOP_SENDING` and/or `RESET_STREAM` with
    /// `H3_REQUEST_CANCELLED`; the next poll or flush transmits them. A tracked
    /// method entry or a pre-tracking retry intent is released even when the
    /// transport has already retired the stream. Callers receiving a non-`None`
    /// [`HttpError::request_cleanup_stream_id`] from outbound request creation
    /// must retry this method after peer final-size progress.
    /// For an outstanding buffered response, even a temporary cancellation
    /// refusal discards its prefix and queues a reset for subsequent drives.
    pub fn abandon_request(&mut self, stream_id: u64) -> Result<bool, HttpError> {
        self.cancel_retained_request(stream_id)
    }

    fn cancel_retained_request(&mut self, stream_id: u64) -> Result<bool, HttpError> {
        if !self.request_methods.contains_key(&stream_id)
            && !self.pending_untracked_request_abandons.contains(&stream_id)
        {
            return Ok(false);
        }
        if let Err(error) = self
            .quic
            .abandon_stream(stream_id, error::H3_REQUEST_CANCELLED)
        {
            if matches!(
                self.quic.state(),
                ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
            ) {
                self.request_methods.clear();
                self.outbound_push_streams.clear();
                self.clear_pending_requests();
            } else if stream_cleanup_refusal_is_retryable(&error)
                && self.buffered_responses.remove(&stream_id).is_some()
            {
                // The caller gave up this response. Retain only the method
                // and reset intent, so read-ahead cannot refill its prefix.
                self.dropped_exchange_resets.insert(
                    stream_id,
                    ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED),
                );
            }
            return Err(HttpError::Quic(error));
        }
        self.request_methods.remove(&stream_id);
        self.buffered_responses.remove(&stream_id);
        self.pending_untracked_request_abandons.remove(&stream_id);
        self.dropped_exchange_resets.remove(&stream_id);
        Ok(true)
    }

    /// Best-effort transport cleanup for a tracked request after terminal
    /// operation failure.
    ///
    /// The primary send/read error must reach the caller even if QUIC cannot
    /// queue another cancellation. A retryable pre-mutation cleanup refusal is
    /// returned alongside that primary error and retains either the method
    /// entry or a pre-tracking cleanup intent so [`Self::abandon_request`] can
    /// retry the exact cancellation after capacity becomes available. A QUIC
    /// receive-state invariant failure is different: `abandon_stream` enters
    /// connection closing before returning it, which prevents further HTTP/3
    /// progress. Likewise, a tracked request failure observed after peer or
    /// local connection termination makes every retained method obsolete. This
    /// method releases every outstanding request and push entry in either
    /// terminal case. A cleanup call that itself transitions QUIC into a
    /// terminal invariant failure is returned to the caller because continuing
    /// with the primary operation error would hide that the connection is no
    /// longer usable. Inbound
    /// read failures use [`Self::finish_failed_inbound_request`] instead; that
    /// helper detects whether this stream already owns a method slot so an
    /// already-closing connection cannot erase unrelated request bookkeeping.
    /// `Some` means that cleanup either newly terminalized a previously live
    /// transport or hit the typed pre-mutation cancellation-capacity refusal
    /// that can succeed after peer final-size progress. Other permanent
    /// cleanup errors release the failed method slot and remain secondary to
    /// the primary request error.
    pub(crate) fn finish_failed_request(
        &mut self,
        stream_id: u64,
        reset_code: u64,
    ) -> Option<HttpError> {
        if !self.request_methods.contains_key(&stream_id) {
            return None;
        }
        self.finish_failed_request_transport(
            stream_id,
            reset_code,
            FailedRequestMethodCleanup::Tracked,
        )
    }

    /// Clean up a failed outbound request while preserving a retry identity.
    ///
    /// `send_request` cannot return its newly allocated stream ID on failure.
    /// Likewise, the high-level client's priority-update path has not yet
    /// returned the ID. A retryable pre-mutation cleanup refusal therefore
    /// uses a structured error that exposes the retained stream to callers.
    pub(crate) fn finish_failed_outbound_request(
        &mut self,
        stream_id: u64,
        primary_error: HttpError,
    ) -> HttpError {
        // A failed upload supersedes any stop queued for its early response.
        self.dropped_exchange_resets.remove(&stream_id);
        let cleanup_error = self.finish_failed_request(stream_id, error::H3_REQUEST_CANCELLED);
        select_outbound_request_cleanup_error(primary_error, cleanup_error, stream_id)
    }

    /// Best-effort cleanup for an inbound request read/validation failure.
    ///
    /// Most calls occur before method tracking, but a repeated read of an
    /// already-tracked request stream must release that stream's existing slot.
    /// Unrelated request-method entries are cleared only when this cleanup call
    /// itself detects an internal QUIC invariant failure and terminalizes a
    /// previously nonterminal transport. An already-closing connection does
    /// not let an untracked stream erase unrelated request bookkeeping.
    /// `Some` has the same terminal-or-retryable-cleanup meaning as
    /// [`Self::finish_failed_request`].
    fn finish_failed_inbound_request(
        &mut self,
        stream_id: u64,
        reset_code: u64,
    ) -> Option<HttpError> {
        let method_cleanup = failed_inbound_method_cleanup(&self.request_methods, stream_id);
        self.finish_failed_request_transport(stream_id, reset_code, method_cleanup)
    }

    /// Apply request transport cleanup and report a terminal invariant failure
    /// or a retryable refusal that left the live stream untouched.
    ///
    /// The typed cancellation-capacity refusal preserves tracked method state
    /// or records an untracked inbound cleanup intent so the public abandonment
    /// API can retry after peer final-size progress.
    /// Other permanent live-connection errors release the failed method slot;
    /// errors reported after QUIC was already terminal remain secondary and do
    /// not masquerade as a new cleanup cause.
    fn finish_failed_request_transport(
        &mut self,
        stream_id: u64,
        reset_code: u64,
        method_cleanup: FailedRequestMethodCleanup,
    ) -> Option<HttpError> {
        self.cleanup_request_transport(
            stream_id,
            ExchangeCleanup::Reset(reset_code),
            method_cleanup,
        )
    }

    fn cleanup_request_transport(
        &mut self,
        stream_id: u64,
        cleanup: ExchangeCleanup,
        method_cleanup: FailedRequestMethodCleanup,
    ) -> Option<HttpError> {
        let previous_state = self.quic.state();
        let cleanup_result = match cleanup {
            ExchangeCleanup::Reset(code) => self.quic.abandon_stream(stream_id, code),
            ExchangeCleanup::StopResponse(code) => {
                self.quic.abandon_stream_receive(stream_id, code)
            }
        };
        let cleanup_terminalized_connection =
            cleanup_terminalized_transport(previous_state, &cleanup_result);
        let transport_is_terminal = matches!(
            self.quic.state(),
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        );
        let cleanup_refused_while_live = cleanup_result
            .as_ref()
            .is_err_and(stream_cleanup_refusal_is_retryable)
            && !transport_is_terminal;
        let release_all_bookkeeping = cleanup_terminalized_connection
            || (method_cleanup == FailedRequestMethodCleanup::Tracked && transport_is_terminal);
        // An automatic stop frees transport resources. The caller still owns
        // the failed response and must be able to retrieve its original error.
        let retain_error = matches!(cleanup, ExchangeCleanup::StopResponse(_))
            && self
                .buffered_responses
                .get(&stream_id)
                .is_some_and(Result::is_err);
        if method_cleanup == FailedRequestMethodCleanup::Tracked && !retain_error {
            self.buffered_responses.remove(&stream_id);
        }
        release_failed_request_bookkeeping(
            &mut self.request_methods,
            &mut self.outbound_push_streams,
            stream_id,
            release_all_bookkeeping,
            method_cleanup == FailedRequestMethodCleanup::Tracked
                && !cleanup_refused_while_live
                && !retain_error,
        );
        let retention_error = if release_all_bookkeeping {
            self.clear_pending_requests();
            None
        } else if cleanup_refused_while_live
            && method_cleanup == FailedRequestMethodCleanup::UntrackedInbound
        {
            self.prune_retired_untracked_request_abandons();
            retain_untracked_request_abandon(
                &mut self.pending_untracked_request_abandons,
                stream_id,
            )
            .err()
        } else {
            self.pending_untracked_request_abandons.remove(&stream_id);
            None
        };
        if let Some(retention_error) = retention_error {
            Some(retention_error)
        } else if cleanup_terminalized_connection || cleanup_refused_while_live {
            cleanup_result.err().map(HttpError::Quic)
        } else {
            None
        }
    }

    /// Clean up a failed push and report only a newly terminalized transport.
    fn finish_failed_push(
        &mut self,
        push_id: u64,
        push_stream_id: u64,
        partial_parent: Option<u64>,
    ) -> Option<HttpError> {
        self.outbound_push_streams.remove(&push_id);
        let push_cleanup_error = self.cancel_failed_push_stream(push_stream_id);
        let parent_cleanup_error = partial_parent.and_then(|id| {
            self.cleanup_exchange(id, ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED))
        });
        select_failed_push_cleanup_error(push_cleanup_error, parent_cleanup_error)
    }

    /// Cancel a failed push, surfacing a cleanup-triggered terminal failure.
    ///
    /// An internal QUIC invariant failure closes the whole connection. At that
    /// point every HTTP/3 request/push association is stale, so clear it and
    /// return that terminal error. Ordinary cleanup refusal remains secondary
    /// to the build, encode, send, or flush error that made the push fail.
    /// Consequently `Some` means this call newly terminalized the transport.
    fn cancel_failed_push_stream(&mut self, stream_id: u64) -> Option<HttpError> {
        let previous_state = self.quic.state();
        let cleanup_result = self
            .quic
            .cancel_stream(stream_id, error::H3_REQUEST_CANCELLED);
        let cleanup_error = finish_terminal_http3_cleanup(
            &mut self.request_methods,
            &mut self.outbound_push_streams,
            previous_state,
            cleanup_result,
        );
        if cleanup_error.is_some() {
            self.clear_pending_requests();
        }
        cleanup_error
    }

    /// Return the validated method retained for an outstanding request.
    pub(crate) fn request_method(&self, stream_id: u64) -> Option<&str> {
        self.request_methods.get(&stream_id).map(String::as_str)
    }

    /// Cancel an observed pushed response by push ID.
    ///
    /// An advertised but not yet promised or streamed push ID is rejected so
    /// this client cannot provoke an `H3_ID_ERROR` from a conforming server.
    pub async fn cancel_push(&mut self, push_id: u64) -> Result<(), HttpError> {
        self.assume_role(ConnectionRole::Client)?;
        validate_incoming_push_id(self.local_max_push_id, push_id)?;
        validate_observed_push_id(&self.promised_pushes, &self.seen_push_ids, push_id)?;
        // Cancellation is a durable local decision even if emitting the
        // control frame later fails. Mark the ID spent before transport work
        // so a reordered promise or push stream cannot resurrect it.
        cancel_incoming_push_state(
            &mut self.pending_pushes,
            &mut self.ready_pushes,
            &mut self.cancelled_incoming_pushes,
            push_id,
        );
        self.open_control_stream().await?;
        let control_stream_id = self
            .local_control_stream_id
            .ok_or_else(|| HttpError::Parse("local control stream missing".into()))?;

        let mut buf = Vec::new();
        H3Frame::CancelPush(push_id).encode(&mut buf)?;
        self.send_critical_stream_all(control_stream_id, &buf, "control")
            .await?;
        self.flush_pending().await
    }

    /// Apply settings received from the peer.
    ///
    /// Stores the settings and updates encoder/decoder configuration
    /// (e.g. QPACK max table capacity) accordingly.
    /// Returns an error if duplicate setting identifiers are present.
    pub fn apply_peer_settings(&mut self, settings: Vec<H3Setting>) -> Result<(), HttpError> {
        validate_settings(&settings)?;
        let max_table_capacity = settings
            .iter()
            .find(|setting| setting.id == super::frame::setting_id::QPACK_MAX_TABLE_CAPACITY)
            .map(|setting| setting.value as usize)
            .unwrap_or(0);
        let blocked_streams = settings
            .iter()
            .find(|setting| setting.id == super::frame::setting_id::QPACK_BLOCKED_STREAMS)
            .map(|setting| setting.value as usize)
            .unwrap_or(0);
        let max_field_section_size = settings
            .iter()
            .find(|setting| setting.id == super::frame::setting_id::MAX_FIELD_SECTION_SIZE)
            .map(|setting| setting.value);
        self.encoder
            .apply_peer_settings(max_table_capacity, blocked_streams)?;
        self.peer_max_field_section_size = max_field_section_size;
        self.peer_settings = Some(settings);
        Ok(())
    }

    /// Get the peer's settings, if received.
    pub fn peer_settings(&self) -> Option<&[H3Setting]> {
        self.peer_settings.as_deref()
    }

    /// Read and process frames from the peer's control stream.
    ///
    /// Reads incoming unidirectional streams looking for control and QPACK
    /// streams, then processes control frames incrementally.
    pub async fn poll_control(&mut self) -> Result<(), HttpError> {
        let result = self.poll_control_inner().await.map(|_| ());
        self.terminalize_connection_result(result).await
    }

    fn sweep_initial_gaps(&mut self) -> Result<(), HttpError> {
        self.retry_exchange_resets()?;
        for id in super::expired_request_gaps(
            self.quic.incoming_stream_gaps(),
            self.request_read_timeout,
        )? {
            if !self.dropped_exchange_resets.contains_key(&id) {
                self.cancel_inbound_read(id)?;
            }
        }
        Ok(())
    }

    // Report progress on a known promise so unrelated control traffic
    // cannot renew the read-ahead stall budget during a push wait.
    async fn poll_control_inner(&mut self) -> Result<bool, HttpError> {
        self.sweep_initial_gaps()?;
        let mut push_progress = false;
        let mut recv_buf = vec![0u8; 4096];
        let mut pending_streams: HashSet<u64> = self.uni_stream_states.keys().copied().collect();
        // `accept_incoming_uni()` is a pure lookup, not a consuming iterator.
        // Snapshot the current ready streams once so we don't spin on the same ID.
        pending_streams.extend(self.quic.incoming_uni_stream_ids());

        for stream_id in pending_streams {
            let mut state = self
                .uni_stream_states
                .remove(&stream_id)
                .unwrap_or_default();
            let critical_stream_label = self
                .is_peer_critical_stream(stream_id)
                .then(|| self.critical_stream_label(stream_id));
            let mut peer_reset_noncritical_stream = false;
            let stream_finished = loop {
                let (n, fin) = match self.quic.stream_recv(stream_id, &mut recv_buf) {
                    Ok(result) => result,
                    Err(error) => {
                        map_peer_uni_stream_recv_error(error, critical_stream_label)?;
                        peer_reset_noncritical_stream = true;
                        break true;
                    }
                };
                state.ingest(&recv_buf[..n], fin)?;
                self.process_uni_stream(stream_id, &mut state, fin)?;
                push_progress |= n != 0
                    && state
                        .push_id
                        .is_some_and(|id| self.promised_pushes.contains_key(&id));
                if fin || n == 0 {
                    break fin;
                }
            };

            if peer_reset_noncritical_stream {
                // A reset unknown/push stream is a stream-local outcome. Drop
                // its partially accumulated type, push ID, frames, and body;
                // critical streams were rejected by the helper above.
                continue;
            }

            if stream_finished && state.stream_type() == Some(PUSH_STREAM_TYPE) {
                self.finish_push_stream(stream_id, &mut state).await?;
            }

            if stream_finished && self.is_peer_critical_stream(stream_id) {
                return Err(h3_connection_error(
                    error::H3_CLOSED_CRITICAL_STREAM,
                    "H3_CLOSED_CRITICAL_STREAM",
                    format!(
                        "peer closed {} stream",
                        self.critical_stream_label(stream_id)
                    ),
                ));
            }

            if !stream_finished {
                self.uni_stream_states.insert(stream_id, state);
            }
        }

        self.flush_qpack_stream_data().await?;
        Ok(push_progress)
    }

    fn process_uni_stream(
        &mut self,
        stream_id: u64,
        state: &mut UniStreamState,
        fin: bool,
    ) -> Result<(), HttpError> {
        match state.stream_type() {
            Some(CONTROL_STREAM_TYPE) => {
                Self::register_peer_uni_stream(
                    &mut self.peer_control_stream_id,
                    stream_id,
                    "control",
                )?;
                for frame in state.ingest_control_frames(fin)? {
                    self.process_control_frame(stream_id, frame)?;
                }
            }
            Some(QPACK_ENCODER_STREAM_TYPE) => {
                Self::register_peer_uni_stream(
                    &mut self.peer_qpack_encoder_stream_id,
                    stream_id,
                    "QPACK encoder",
                )?;
                if !state.pending.is_empty() {
                    self.decoder
                        .feed_encoder_stream(&state.pending)
                        .map_err(qpack_encoder_stream_error)?;
                    state.pending.clear();
                }
            }
            Some(QPACK_DECODER_STREAM_TYPE) => {
                Self::register_peer_uni_stream(
                    &mut self.peer_qpack_decoder_stream_id,
                    stream_id,
                    "QPACK decoder",
                )?;
                if !state.pending.is_empty() {
                    self.encoder
                        .feed_decoder_stream(&state.pending)
                        .map_err(qpack_decoder_stream_error)?;
                    state.pending.clear();
                }
            }
            Some(PUSH_STREAM_TYPE) => {
                if received_push_stream_before_role(self.role)? {
                    self.peer_sent_push_stream = true;
                }
                if state.ingest_push_id(fin)?.is_some() {
                    state.ingest_push_frames(fin)?;
                }
            }
            Some(_) => {
                state.pending.clear();
            }
            None => {}
        }

        Ok(())
    }

    fn register_peer_uni_stream(
        slot: &mut Option<u64>,
        stream_id: u64,
        label: &str,
    ) -> Result<(), HttpError> {
        match slot {
            Some(existing) if *existing != stream_id => Err(h3_stream_creation_error(format!(
                "duplicate peer {label} stream"
            ))),
            Some(_) => Ok(()),
            None => {
                *slot = Some(stream_id);
                Ok(())
            }
        }
    }

    fn is_peer_critical_stream(&self, stream_id: u64) -> bool {
        self.peer_control_stream_id == Some(stream_id)
            || self.peer_qpack_encoder_stream_id == Some(stream_id)
            || self.peer_qpack_decoder_stream_id == Some(stream_id)
    }

    fn critical_stream_label(&self, stream_id: u64) -> &'static str {
        if self.peer_control_stream_id == Some(stream_id) {
            "control"
        } else if self.peer_qpack_encoder_stream_id == Some(stream_id) {
            "QPACK encoder"
        } else if self.peer_qpack_decoder_stream_id == Some(stream_id) {
            "QPACK decoder"
        } else {
            "critical"
        }
    }

    /// Process a single control frame, enforcing RFC 9114 rules.
    fn process_control_frame(&mut self, stream_id: u64, frame: H3Frame) -> Result<(), HttpError> {
        match frame {
            H3Frame::Settings(settings) => {
                if self.peer_control_stream_id != Some(stream_id) {
                    return Err(h3_stream_creation_error(
                        "SETTINGS received on non-control stream",
                    ));
                }
                self.apply_peer_settings(settings)?;
            }
            H3Frame::GoAway(first_rejected_id) => {
                // RFC 9114 section 5.2 assigns the payload by receiver role:
                // clients receive a request Stream ID, servers a Push ID.
                if let Some(role) = self.role {
                    validate_peer_goaway_id(role, first_rejected_id)?;
                }
                update_peer_goaway_id(&mut self.peer_goaway_id, first_rejected_id)?;
            }
            H3Frame::MaxPushId(max_push_id) => match self.role {
                Some(ConnectionRole::Server) => {
                    update_peer_max_push_id(&mut self.peer_max_push_id, max_push_id)?;
                }
                None => {
                    // poll() can observe the control stream before the caller's
                    // first role-specific API call. Retain the limit and verify
                    // it when assume_role selects client or server.
                    update_peer_max_push_id(&mut self.peer_max_push_id, max_push_id)?;
                }
                Some(ConnectionRole::Client) => {
                    return Err(h3_connection_frame_unexpected(format!(
                        "server sent MAX_PUSH_ID {max_push_id}"
                    )));
                }
            },
            H3Frame::CancelPush(push_id) => {
                validate_received_cancel_push_direction(self.role)?;
                match self.role {
                    Some(ConnectionRole::Server) => {
                        validate_cancel_push_id(self.peer_max_push_id, push_id)?;
                        if push_id >= self.next_local_push_id {
                            return Err(h3_id_error(format!(
                                "CANCEL_PUSH referenced unpromised push ID {push_id}"
                            )));
                        }
                        if let Some(stream_id) = self.outbound_push_streams.remove(&push_id) {
                            let previous_state = self.quic.state();
                            let cleanup_result = self
                                .quic
                                .cancel_stream(stream_id, error::H3_REQUEST_CANCELLED);
                            let cleanup_terminalized_connection =
                                cleanup_terminalized_transport(previous_state, &cleanup_result);
                            release_terminal_http3_bookkeeping(
                                &mut self.request_methods,
                                &mut self.outbound_push_streams,
                                cleanup_terminalized_connection,
                            );
                            if cleanup_terminalized_connection {
                                self.clear_pending_requests();
                            }
                            cleanup_result.map_err(HttpError::Quic)?;
                        }
                    }
                    Some(ConnectionRole::Client) => {
                        return Err(h3_connection_frame_unexpected(
                            "server sent client-only CANCEL_PUSH",
                        ));
                    }
                    None => {
                        return Err(h3_id_error(
                            "received CANCEL_PUSH before the HTTP/3 role was established",
                        ));
                    }
                }
            }
            H3Frame::PriorityUpdateRequest { stream_id, .. } => {
                // PRIORITY_UPDATE is client-to-server only. Receiving it before
                // another role-specific operation therefore establishes the
                // local server role.
                validate_received_priority_update_direction(self.role)?;
                self.assume_role(ConnectionRole::Server)?;
                validate_priority_update_request_id(
                    stream_id,
                    self.quic.advertised_remote_bidi_stream_limit(),
                )?;
            }
            H3Frame::PriorityUpdatePush { push_id, .. } => {
                validate_received_priority_update_direction(self.role)?;
                self.assume_role(ConnectionRole::Server)?;
                validate_priority_update_push_id(
                    self.peer_max_push_id,
                    self.next_local_push_id,
                    push_id,
                )?;
            }
            H3Frame::Data(_) | H3Frame::Headers(_) | H3Frame::PushPromise { .. } => {
                return Err(h3_connection_frame_unexpected(
                    "frame type not allowed on control stream",
                ));
            }
            H3Frame::Unknown { .. } => {
                // Unknown frame types are ignored per RFC 9114 §9
            }
        }
        Ok(())
    }

    /// Whether the peer has sent a GOAWAY frame.
    pub fn goaway_received(&self) -> bool {
        self.peer_goaway_id.is_some()
    }

    /// The peer's first rejected GOAWAY identifier, if received.
    ///
    /// This is a client-initiated bidirectional request Stream ID when this
    /// connection is used as a client, and a Push ID when used as a server.
    pub fn peer_goaway_id(&self) -> Option<u64> {
        self.peer_goaway_id
    }

    /// Get a mutable reference to the underlying QUIC connection.
    pub fn quic_mut(&mut self) -> &mut QuicConnection {
        &mut self.quic
    }

    pub(super) async fn flush_qpack_stream_data(&mut self) -> Result<(), HttpError> {
        if !self.control_stream_opened {
            return Ok(());
        }

        if let Some(stream_id) = self.local_qpack_encoder_stream_id {
            let pending = self.encoder.take_pending_stream_data();
            if !pending.is_empty() {
                // QPACK has already removed these instructions from its
                // pending buffer, and RFC 9204 critical streams cannot be
                // reset and retried. Continuing would leave the codec state
                // permanently divergent from the peer.
                self.send_critical_stream_all(stream_id, &pending, "QPACK encoder")
                    .await?;
            }
        }

        if let Some(stream_id) = self.local_qpack_decoder_stream_id {
            let pending = self.decoder.take_pending_stream_data();
            if !pending.is_empty() {
                self.send_critical_stream_all(stream_id, &pending, "QPACK decoder")
                    .await?;
            }
        }

        Ok(())
    }

    pub(super) async fn decode_header_block_wait(
        &mut self,
        stream_id: u64,
        block: &[u8],
    ) -> Result<H3HeaderFields, HttpError> {
        if let Some(headers) = self
            .decoder
            .decode_header_block(stream_id, block)
            .map_err(qpack_decompression_failed)?
        {
            self.flush_qpack_stream_data().await?;
            return Ok(headers);
        }

        let mut polls = 0;
        loop {
            polls += 1;
            if polls >= 1000 {
                return Err(h3_excessive_load(
                    "header block remained blocked after repeated polls",
                ));
            }

            Box::pin(self.poll()).await?;
            if let Some(headers) = self
                .decoder
                .try_unblocked(stream_id)
                .map_err(qpack_decompression_failed)?
            {
                self.flush_qpack_stream_data().await?;
                return Ok(headers);
            }
        }
    }

    async fn finish_push_stream(
        &mut self,
        stream_id: u64,
        state: &mut UniStreamState,
    ) -> Result<(), HttpError> {
        let push_id = state
            .ingest_push_id(true)?
            .ok_or_else(|| h3_stream_creation_error("missing push stream ID"))?;
        validate_incoming_push_id(self.local_max_push_id, push_id)?;
        if self.cancelled_incoming_pushes.contains(&push_id) {
            if !self.seen_push_ids.insert(push_id) {
                return Err(h3_id_error("duplicate push stream ID"));
            }
            state.push_header_blocks.clear();
            state.push_trailers_block = None;
            state.push_header_bytes = 0;
            state.push_body.clear();
            state.pending.clear();
            return Ok(());
        }
        ensure_initial_headers_seen(!state.push_header_blocks.is_empty(), "push response")?;
        let mut header_sections = Vec::with_capacity(state.push_header_blocks.len());
        for block in std::mem::take(&mut state.push_header_blocks) {
            header_sections.push(self.decode_header_block_wait(stream_id, &block).await?);
        }
        let (response_headers, trailers_before_data) =
            final_push_response_headers(header_sections)?;
        if trailers_before_data && state.push_saw_data {
            return Err(h3_connection_frame_unexpected(
                "DATA after trailers on push stream",
            ));
        }
        if let Some(block) = state.push_trailers_block.take() {
            let trailers = self.decode_header_block_wait(stream_id, &block).await?;
            validate_response_trailers(&trailers)?;
        }

        validate_response_headers(&response_headers)?;
        let push = H3Push {
            push_id,
            request_headers: Vec::new(),
            response_headers,
            body: std::mem::take(&mut state.push_body),
        };
        queue_completed_push(
            &mut self.promised_pushes,
            &mut self.pending_pushes,
            &mut self.ready_pushes,
            &mut self.seen_push_ids,
            push,
        )?;
        state.pending.clear();
        Ok(())
    }

    pub(super) fn store_promised_push(
        &mut self,
        push_id: u64,
        request_headers: H3HeaderFields,
    ) -> Result<(), HttpError> {
        validate_incoming_push_id(self.local_max_push_id, push_id)?;
        if self.cancelled_incoming_pushes.contains(&push_id) {
            return store_cancelled_push_promise(
                &mut self.promised_pushes,
                push_id,
                request_headers,
            );
        }
        associate_promised_push(
            &mut self.promised_pushes,
            &mut self.pending_pushes,
            &mut self.ready_pushes,
            &self.seen_push_ids,
            push_id,
            request_headers,
        )
    }
}

fn release_failed_request_bookkeeping(
    request_methods: &mut HashMap<u64, String>,
    outbound_push_streams: &mut HashMap<u64, u64>,
    stream_id: u64,
    cleanup_terminalized_connection: bool,
    remove_failed_stream: bool,
) {
    if cleanup_terminalized_connection {
        request_methods.clear();
        outbound_push_streams.clear();
    } else if remove_failed_stream {
        request_methods.remove(&stream_id);
    }
}

fn failed_inbound_method_cleanup<T>(
    request_methods: &HashMap<u64, T>,
    stream_id: u64,
) -> FailedRequestMethodCleanup {
    if request_methods.contains_key(&stream_id) {
        FailedRequestMethodCleanup::Tracked
    } else {
        FailedRequestMethodCleanup::UntrackedInbound
    }
}

/// Finish a stream-cleanup attempt and surface only a newly terminal failure.
///
/// This is the result-handling path used by failed push cleanup. Keeping the
/// transition test, global bookkeeping release, and error selection together
/// makes the otherwise defensive `Some` branch directly regression-testable.
fn finish_terminal_http3_cleanup(
    request_methods: &mut HashMap<u64, String>,
    outbound_push_streams: &mut HashMap<u64, u64>,
    previous_state: ConnectionState,
    cleanup_result: Result<bool, QuicError>,
) -> Option<HttpError> {
    let cleanup_terminalized_connection =
        cleanup_terminalized_transport(previous_state, &cleanup_result);
    release_terminal_http3_bookkeeping(
        request_methods,
        outbound_push_streams,
        cleanup_terminalized_connection,
    );
    if cleanup_terminalized_connection {
        cleanup_result.err().map(HttpError::Quic)
    } else {
        None
    }
}

fn cleanup_terminalized_transport(
    previous_state: ConnectionState,
    cleanup_result: &Result<bool, QuicError>,
) -> bool {
    cleanup_result
        .as_ref()
        .err()
        .is_some_and(|error| quic_cleanup_terminalized_transport(previous_state, error))
}

fn select_failed_push_cleanup_error(
    push_cleanup_error: Option<HttpError>,
    parent_cleanup_error: Option<HttpError>,
) -> Option<HttpError> {
    push_cleanup_error.or(parent_cleanup_error)
}

fn cancel_incoming_push_state(
    pending_pushes: &mut HashMap<u64, H3Push>,
    ready_pushes: &mut VecDeque<H3Push>,
    cancelled_pushes: &mut HashSet<u64>,
    push_id: u64,
) {
    pending_pushes.remove(&push_id);
    ready_pushes.retain(|push| push.push_id != push_id);
    cancelled_pushes.insert(push_id);
}

fn store_cancelled_push_promise(
    promised_pushes: &mut HashMap<u64, H3HeaderFields>,
    push_id: u64,
    request_headers: H3HeaderFields,
) -> Result<(), HttpError> {
    validate_push_request_headers(&request_headers)?;
    if let Some(previous) = promised_pushes.get(&push_id) {
        return if *previous == request_headers {
            Ok(())
        } else {
            Err(h3_general_protocol_error(
                "repeated PUSH_PROMISE field section does not match",
            ))
        };
    }
    if promised_pushes.len() >= MAX_PROMISED_PUSHES {
        return Err(h3_excessive_load(format!(
            "more than {MAX_PROMISED_PUSHES} retained PUSH_PROMISE sections"
        )));
    }
    promised_pushes.insert(push_id, request_headers);
    Ok(())
}

fn validate_completed_push(push: &H3Push) -> Result<(), HttpError> {
    let request = validate_push_request_headers(&push.request_headers)?;
    let status = validate_response_headers(&push.response_headers)?;
    validate_response_body_semantics(
        &push.response_headers,
        status,
        request.method,
        push.body.len(),
    )
}

fn final_push_response_headers(
    sections: Vec<H3HeaderFields>,
) -> Result<(H3HeaderFields, bool), HttpError> {
    let mut informational_responses = 0usize;
    let mut final_headers = None;
    let mut saw_trailers = false;

    for headers in sections {
        if final_headers.is_some() {
            if saw_trailers {
                return Err(h3_message_error(
                    "more than one trailer field section on push stream",
                ));
            }
            validate_response_trailers(&headers)?;
            saw_trailers = true;
            continue;
        }

        let status = validate_response_headers(&headers)?;
        if status.is_informational() {
            informational_responses += 1;
            if informational_responses > MAX_INFORMATIONAL_RESPONSES {
                return Err(h3_message_error(format!(
                    "more than {MAX_INFORMATIONAL_RESPONSES} informational responses on push stream"
                )));
            }
        } else {
            final_headers = Some(headers);
        }
    }

    final_headers
        .map(|headers| (headers, saw_trailers))
        .ok_or_else(|| h3_message_error("push stream ended without a final response"))
}

fn queue_completed_push(
    promised_pushes: &mut HashMap<u64, H3HeaderFields>,
    pending_pushes: &mut HashMap<u64, H3Push>,
    ready_pushes: &mut VecDeque<H3Push>,
    seen_push_ids: &mut HashSet<u64>,
    mut push: H3Push,
) -> Result<(), HttpError> {
    if seen_push_ids.contains(&push.push_id) {
        return Err(h3_id_error("duplicate push stream ID"));
    }
    if let Some(request_headers) = promised_pushes.get(&push.push_id) {
        push.request_headers = request_headers.clone();
        validate_completed_push(&push)?;
        seen_push_ids.insert(push.push_id);
        ready_pushes.push_back(push);
    } else {
        if pending_pushes.len() >= MAX_PENDING_PUSHES {
            return Err(h3_excessive_load(format!(
                "more than {MAX_PENDING_PUSHES} completed pushes awaiting PUSH_PROMISE"
            )));
        }
        seen_push_ids.insert(push.push_id);
        pending_pushes.insert(push.push_id, push);
    }
    Ok(())
}

fn associate_promised_push(
    promised_pushes: &mut HashMap<u64, H3HeaderFields>,
    pending_pushes: &mut HashMap<u64, H3Push>,
    ready_pushes: &mut VecDeque<H3Push>,
    seen_push_ids: &HashSet<u64>,
    push_id: u64,
    request_headers: H3HeaderFields,
) -> Result<(), HttpError> {
    validate_push_request_headers(&request_headers)?;
    if pending_pushes.contains_key(&push_id) {
        if promised_pushes.len() >= MAX_PROMISED_PUSHES {
            return Err(h3_excessive_load(format!(
                "more than {MAX_PROMISED_PUSHES} retained PUSH_PROMISE sections"
            )));
        }
        let mut push = pending_pushes
            .remove(&push_id)
            .expect("pending push checked immediately before removal");
        push.request_headers = request_headers.clone();
        validate_completed_push(&push)?;
        promised_pushes.insert(push_id, request_headers);
        ready_pushes.push_back(push);
        return Ok(());
    }
    if let Some(push) = ready_pushes.iter().find(|push| push.push_id == push_id) {
        return if push.request_headers == request_headers {
            Ok(())
        } else {
            Err(h3_general_protocol_error(
                "repeated PUSH_PROMISE field section does not match",
            ))
        };
    }
    if let Some(previous) = promised_pushes.get(&push_id) {
        return if *previous == request_headers {
            Ok(())
        } else {
            Err(h3_general_protocol_error(
                "repeated PUSH_PROMISE field section does not match",
            ))
        };
    }
    if seen_push_ids.contains(&push_id) {
        return Err(h3_id_error("PUSH_PROMISE reused a spent push ID"));
    }
    if promised_pushes.len() >= MAX_PROMISED_PUSHES {
        return Err(h3_excessive_load(format!(
            "more than {MAX_PROMISED_PUSHES} retained PUSH_PROMISE sections"
        )));
    }
    promised_pushes.insert(push_id, request_headers);
    Ok(())
}

pub(super) fn text_fields(headers: &[(&str, &str)]) -> H3HeaderFields {
    headers
        .iter()
        .map(|(name, value)| {
            (
                (*name).to_owned(),
                bytes::Bytes::copy_from_slice(value.as_bytes()),
            )
        })
        .collect()
}

fn accept_ready_push(ready_pushes: &mut VecDeque<H3Push>) -> Option<H3Push> {
    // Canonical PUSH_PROMISE fields deliberately remain in `promised_pushes`
    // for the bounded connection lifetime. A peer may repeat the same promise
    // after application delivery, and RFC validation still has to distinguish
    // that legal repeat from mismatched metadata or Push ID reuse.
    ready_pushes.pop_front()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::retired_message_stream_error;
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use crate::h3::test_support::{
        accept_endpoint_before, connect_quic_before, drive_endpoint_connection_before,
        flush_endpoint_connection_before, make_configs, poll_quic_before, test_phase_timeout,
        CompletionFlagOnDrop, SignalEventOnDrop,
    };
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use starfish_quic::QuicEndpoint;
    use starfish_quic::QuicError;
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use starfish_reactor::reactor::Reactor;

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use std::cell::{Cell, RefCell};
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use std::rc::Rc;
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use std::time::Instant;

    fn assert_h3_connection_error(error: HttpError, code: u64, text: &str) {
        match error {
            HttpError::H3Connection {
                code: actual,
                message,
            } => {
                assert_eq!(actual, code);
                assert!(
                    message.contains(text),
                    "{message:?} did not contain {text:?}"
                );
            }
            other => panic!("expected HTTP/3 connection error, got {other:?}"),
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum PipelineCase {
        Interleaved,
        CancelRead,
        Abandon,
        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
        UniGap,
        SaturationTimeout,
        OffsetGap,
        PeerReset,
        BodyLimit,
        FramingLimit,
    }

    #[test]
    fn full_pipeline_backpressures_interleaved_siblings_until_selected() {
        check_pipeline(PipelineCase::Interleaved);
    }

    #[test]
    fn cancelled_buffered_posts_reset_before_id_delivery_and_leave_siblings_usable() {
        use crate::h3::test_support as fixture;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        use std::future::Future;
        use std::task::{Context, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = fixture::make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let c = client.connection_mut();
                    #[cfg(all(
                        feature = "lifecycle-test-support",
                        starfish_quic_unstable_test_hooks
                    ))]
                    c.preload_cancelled_receive_capacity_for_test(0);
                    // First wait for upload credit, then cancel a smaller POST
                    // in the final flush after QUIC accepted its FIN.
                    for (id, size) in [(0, 300 * 1024), (4, 1024)] {
                        let body = vec![42; size];
                        let fields = &[
                            (":method", "POST"),
                            (":scheme", "https"),
                            (":authority", "localhost"),
                            (":path", "/"),
                        ];
                        {
                            let mut send = std::pin::pin!(c.send_request(fields, Some(&body)));
                            assert!(send
                                .as_mut()
                                .poll(&mut Context::from_waker(Waker::noop()))
                                .is_pending());
                        }
                        assert!(!c.buffered_responses.contains_key(&id));
                        #[cfg(all(
                            feature = "lifecycle-test-support",
                            starfish_quic_unstable_test_hooks
                        ))]
                        {
                            assert!(matches!(
                                c.dropped_exchange_resets.get(&id),
                                Some(ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED))
                            ));
                            assert_eq!(c.request_method(id), Some("POST"));
                            assert_eq!(c.quic.stream_send_closed(id), id == 4);
                        }
                    }
                    #[cfg(all(
                        feature = "lifecycle-test-support",
                        starfish_quic_unstable_test_hooks
                    ))]
                    c.preload_cancelled_receive_capacity_for_test(usize::MAX);
                    c.poll_control().await.unwrap();
                    assert!(c.dropped_exchange_resets.is_empty());
                    assert!(c.request_methods.is_empty());
                    for id in [0, 4] {
                        assert!(!c.quic.has_pending_stream_data(id));
                    }
                    let request = http::Request::get("https://localhost/")
                        .body(vec![])
                        .unwrap();
                    let id = client.send_request(request).await.unwrap();
                    assert_eq!(id, 8);
                    fixture::wait_for_response_fin(&mut client, id).await;
                    assert_eq!(client.recv_response(id).await.unwrap().body(), b"ok");
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            let deadline = std::time::Instant::now() + fixture::test_phase_timeout();
            for id in [0, 4] {
                loop {
                    if server.quic.is_stream_receive_active(id) {
                        match server.quic.stream_recv(id, &mut [0; 1]) {
                            Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                            Ok((0, false)) => {}
                            other => panic!("expected reset for POST {id}, got {other:?}"),
                        }
                    }
                    fixture::poll_quic_before(&mut server.quic, deadline, "awaiting POST reset")
                        .await
                        .unwrap();
                }
            }
            while !server.quic.is_stream_receive_active(8) {
                fixture::poll_quic_before(&mut server.quic, deadline, "awaiting sibling")
                    .await
                    .unwrap();
            }
            server.read_request(8).await.unwrap();
            server
                .send_response(8, &[(":status", "200")], Some(b"ok"))
                .await
                .unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn cancelled_buffered_reads_stop_only_their_responses_and_retry_refused_stops() {
        check_pipeline(PipelineCase::CancelRead);
    }

    #[test]
    fn abandoned_buffered_response_releases_its_prefix_even_when_reset_is_refused() {
        check_pipeline(PipelineCase::Abandon);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn blocked_buffered_upload_wakes_for_earlier_uni_initial_gap() {
        check_blocked_upload_gap(UploadKind::Buffered);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn blocked_streaming_upload_wakes_for_earlier_uni_initial_gap() {
        check_blocked_upload_gap(UploadKind::Streaming);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn pending_streaming_suffix_wakes_for_earlier_uni_initial_gap() {
        check_blocked_upload_gap(UploadKind::PendingSuffix);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    enum UploadKind {
        Buffered,
        Streaming,
        PendingSuffix,
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn check_blocked_upload_gap(kind: UploadKind) {
        use starfish_quic::unstable_test_hooks::receive_connection_initial_gap;

        let budget = crate::h3::DEFAULT_REQUEST_READ_TIMEOUT;
        crate::h3::test_support::prepare_clock_history(budget);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (mut sc, cc) = make_configs();
            sc.initial_max_stream_data = 32;
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let conn = client.connection_mut();
                    let start = Instant::now();
                    let since = start - (budget - Duration::from_millis(150));
                    receive_connection_initial_gap(&mut conn.quic, 3, false, since).unwrap();
                    let fields = [
                        (":method", "POST"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ];
                    let error = match kind {
                        UploadKind::Buffered => conn
                            .send_request(&fields, Some(&[1; 128]))
                            .await
                            .unwrap_err(),
                        UploadKind::Streaming | UploadKind::PendingSuffix => {
                            let mut exchange =
                                conn.open_exchange(&text_fields(&fields)).await.unwrap();
                            if matches!(kind, UploadKind::PendingSuffix) {
                                assert_eq!(exchange.try_send_data(&[2; 128]).await.unwrap(), 128);
                                assert_eq!(exchange.try_send_data(&[3]).await.unwrap(), 0);
                            }
                            exchange.send_data(&[1; 128]).await.unwrap_err()
                        }
                    };
                    assert_h3_connection_error(
                        error,
                        error::H3_EXCESSIVE_LOAD,
                        "initial type reassembly",
                    );
                    assert!(since.elapsed() >= budget);
                    assert!(start.elapsed() < test_phase_timeout());
                    assert_eq!(conn.quic.state(), ConnectionState::Closing);
                    assert!(conn.request_methods.is_empty());
                    assert!(conn.buffered_responses.is_empty());
                })
            });
            // Do not drive the peer or release upload credit until the gap fires.
            let mut server = listener.accept().await.unwrap();
            client.await;
            let deadline = Instant::now() + test_phase_timeout();
            // Streaming sends HEADERS separately. Read across datagrams
            // after the client exits and verify the exact blocked offset.
            let mut received = 0;
            while received < 32 {
                if server.inspect_stream_receive(0).is_some() {
                    let (n, fin) = server.stream_recv(0, &mut [0; 128]).unwrap();
                    assert!(!fin);
                    received += n;
                    if n > 0 {
                        continue;
                    }
                }
                poll_quic_before(&mut server, deadline, "blocked POST prefix")
                    .await
                    .unwrap();
            }
            assert_eq!(received, 32);
        });
        reactor.run();
        test.unwrap_result();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn client_fin_drain_wakes_for_earlier_uni_initial_gap() {
        use crate::h3::test_support::{late_send_start, prepare_clock_history};

        let budget = crate::h3::DEFAULT_REQUEST_READ_TIMEOUT;
        prepare_clock_history(budget.max(starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (mut sc, cc) = make_configs();
            // Queue FIN immediately, then block on congestion alone.
            sc.initial_max_stream_data = 128 * 1024;
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let conn = client.connection_mut();
                    let id = conn.quic.open_bidi_stream().unwrap();
                    let fields = [
                        (":method", "POST"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ];
                    let mut wire = Vec::new();
                    H3Frame::Headers(
                        QpackEncoder::new()
                            .encode_header_block(id, &fields)
                            .unwrap(),
                    )
                    .encode(&mut wire)
                    .unwrap();
                    H3Frame::Data(vec![42; 64 * 1024])
                        .encode(&mut wire)
                        .unwrap();
                    assert_eq!(conn.quic.stream_send(id, &wire, true).unwrap(), wire.len());
                    conn.quic.flush().await.unwrap();
                    assert!(conn.quic.stream_send_closed(id));
                    assert!(conn.quic.has_pending_stream_data(id));

                    let since = Instant::now() - (budget - Duration::from_millis(50));
                    starfish_quic::unstable_test_hooks::receive_connection_initial_gap(
                        &mut conn.quic,
                        3,
                        false,
                        since,
                    )
                    .unwrap();
                    let error = conn
                        .flush_message_since(Some(id), late_send_start())
                        .await
                        .unwrap_err();
                    assert_h3_connection_error(
                        error,
                        error::H3_EXCESSIVE_LOAD,
                        "initial type reassembly",
                    );
                    assert!(since.elapsed() >= budget);
                    assert_eq!(conn.quic.state(), ConnectionState::Closing);
                })
            });
            // Withhold ACKs so the accepted FIN cannot leave the send queue.
            let _server = listener.accept().await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn stalled_buffered_response_wakes_for_earlier_uni_initial_gap() {
        crate::h3::test_support::prepare_clock_history(crate::h3::DEFAULT_REQUEST_READ_TIMEOUT);
        check_pipeline(PipelineCase::UniGap);
    }

    #[test]
    fn full_pipeline_times_out_only_the_stalled_reader_and_preserves_siblings() {
        check_pipeline(PipelineCase::SaturationTimeout);
    }

    #[test]
    fn push_wait_prefetches_a_large_serial_response_and_preserves_it_on_timeout() {
        use crate::h3::test_support as fixture;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;

        let _ = rustls::crypto::ring::default_provider().install_default();
        for saturate in [false, true] {
            let reactor = Reactor::new();
            let task = reactor.spawn_with_result(async move {
                let (sc, cc) = fixture::make_configs();
                let mut listener =
                    starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                        .await
                        .unwrap();
                let addr = listener.local_addr().unwrap();
                let client = Reactor::with_local(|r| {
                    r.spawn_with_result(async move {
                        let mut client = crate::H3Client::connect(addr, "localhost", cc)
                            .await
                            .unwrap();
                        for id in [0, 4] {
                            let request = http::Request::get("https://localhost/")
                                .body(vec![])
                                .unwrap();
                            assert_eq!(client.send_request(request).await.unwrap(), id);
                        }
                        assert_eq!(client.recv_response(0).await.unwrap().body(), b"parent");
                        if saturate {
                            let c = client.connection_mut();
                            c.prefetch_limit = 32;
                            c.prefetch_stall_timeout = Duration::ZERO;
                            let err = client.recv_push().await.unwrap_err();
                            assert!(err.is_retryable_quic_io_readiness());
                            let c = client.connection_mut();
                            assert_eq!(c.buffered_responses[&4].as_ref().unwrap().bytes.len(), 32);
                            c.prefetch_limit = MAX_PIPELINED_RESPONSE_BYTES;
                            c.prefetch_stall_timeout = fixture::test_phase_timeout();
                            let push = client.recv_push_decoded().await.unwrap();
                            assert_eq!(push.response.body(), b"asset");
                        } else {
                            assert_eq!(client.recv_push().await.unwrap().body, b"asset");
                        }
                        assert_eq!(
                            client.recv_response(4).await.unwrap().body(),
                            &vec![42; 300 * 1024]
                        );
                    })
                });
                let mut server = H3Connection::new(listener.accept().await.unwrap());
                for id in [0, 4] {
                    while !server.quic.is_stream_receive_active(id) {
                        server.poll().await.unwrap();
                    }
                    server.read_request(id).await.unwrap();
                }
                server.open_control_stream().await.unwrap();
                // Split the promise and the push stream around a response
                // larger than the client's entire per-stream receive window.
                let fields = [
                    (":method", "GET"),
                    (":scheme", "https"),
                    (":authority", "localhost"),
                    (":path", "/asset"),
                ];
                let mut wire = Vec::new();
                H3Frame::PushPromise {
                    push_id: 0,
                    headers: server.encoder.encode_header_block(0, &fields).unwrap(),
                }
                .encode(&mut wire)
                .unwrap();
                server.quic.stream_send_all(0, &wire, false).await.unwrap();
                let headers = &[(":status", "200")];
                server
                    .send_response(0, headers, Some(b"parent"))
                    .await
                    .unwrap();
                server
                    .send_response(4, headers, Some(&vec![42; 300 * 1024]))
                    .await
                    .unwrap();
                let id = server.quic.open_uni_stream().unwrap();
                wire.clear();
                encode_varint(PUSH_STREAM_TYPE, &mut wire).unwrap();
                encode_varint(0, &mut wire).unwrap();
                H3Frame::Headers(server.encoder.encode_header_block(id, headers).unwrap())
                    .encode(&mut wire)
                    .unwrap();
                H3Frame::Data(b"asset".to_vec()).encode(&mut wire).unwrap();
                server.quic.stream_send_all(id, &wire, true).await.unwrap();
                server.flush_finished_stream(id).await.unwrap();
                client.await;
            });
            reactor.run();
            task.unwrap_result();
        }
    }

    #[test]
    fn complete_sibling_releases_aggregate_credit_and_survives_quic_retirement() {
        use crate::h3::test_support as fixture;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        use std::time::Instant;

        // Static :status 200 plus DATA. Only response streams use credit on
        // this raw server, so A fills the entire client connection window.
        const A: &[u8] = b"\x01\x03\x00\x00\xd9\x00\x0ecomplete first";
        const B: &[u8] = b"\x01\x03\x00\x00\xd9\x00\x06second";
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let (sc, mut cc) = fixture::make_configs();
            cc.initial_max_data = A.len() as u64;
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Instant::now() + fixture::test_phase_timeout();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    for id in [0, 4] {
                        let request = http::Request::get("https://localhost/")
                            .body(vec![])
                            .unwrap();
                        assert_eq!(client.send_request(request).await.unwrap(), id);
                    }
                    fixture::wait_for_response_fin(&mut client, 0).await;
                    let conn = client.connection_mut();
                    conn.prefetch_limit = A.len();
                    assert_eq!(conn.read_response(4).await.unwrap().1, b"second");
                    // The delivered FIN and request ACK let QUIC remove stream
                    // zero. Later prefetch turns must preserve its entire message.
                    while conn.quic.is_stream_active(0) {
                        fixture::poll_quic_before(&mut conn.quic, deadline, "retiring response A")
                            .await
                            .unwrap();
                    }
                    assert!(conn.prefetch_responses(&mut [0; 8]).unwrap());
                    assert_eq!(conn.read_response(0).await.unwrap().1, b"complete first");
                    assert!(conn.buffered_responses.is_empty());
                    assert!(conn.request_methods.is_empty());
                })
            });
            let mut server = listener.accept().await.unwrap();
            for id in [0, 4] {
                while server.inspect_stream_receive(id).and_then(|s| s.state())
                    != Some(starfish_quic::StreamReceiveState::DataReceived)
                {
                    fixture::poll_quic_before(&mut server, deadline, "both requests")
                        .await
                        .unwrap();
                }
            }
            assert_eq!(server.stream_send(0, A, true).unwrap(), A.len());
            assert_eq!(server.stream_send(4, B, true).unwrap(), 0);
            server.flush().await.unwrap();
            let timeout = Some(IOTimeout::Duration(fixture::test_phase_timeout() / 2));
            let sent = server
                .stream_send_all_with_timeout(4, B, true, &timeout)
                .await;
            if sent.is_err() {
                // Wake the reader if the regression strands the first FIN.
                server
                    .cancel_stream(4, error::H3_REQUEST_CANCELLED)
                    .unwrap();
            }
            server.flush().await.unwrap();
            sent.expect("a complete first response must release MAX_DATA for the second");
            client.await;
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn prefetched_peer_reset_is_reported_only_on_its_own_response() {
        check_pipeline(PipelineCase::PeerReset);
    }

    #[test]
    fn prefetched_response_rejects_a_complete_data_frame_consumed_through_raw_quic() {
        check_pipeline(PipelineCase::OffsetGap);
    }

    #[test]
    fn prefetched_declarations_respect_tightened_limits_and_retry_refused_stops() {
        check_pipeline(PipelineCase::BodyLimit);
        check_pipeline(PipelineCase::FramingLimit);
    }

    fn check_pipeline(case: PipelineCase) {
        use crate::h3::test_support as fixture;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::{cooperative_yield, Reactor};
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Instant;

        // HEADERS with static :status 200, then DATA. Two prefixes fill the
        // reduced allowance exactly. The selected response is stream 8.
        const HEAD: &[u8] = &[1, 3, 0, 0, 0xd9];
        const DATA: &[u8] = &[0, 2, b'a', b'b'];
        let limited = matches!(case, PipelineCase::BodyLimit | PipelineCase::FramingLimit);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (config, cc) = fixture::make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let stage = Rc::new(Cell::new(0));
            let progress = stage.clone();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    for id in [0, 4, 8] {
                        if id == 8 && case == PipelineCase::SaturationTimeout {
                            // The one-shot API will open this stream after
                            // both sibling prefixes fill the allowance.
                            break;
                        }
                        let request = http::Request::get("https://localhost/")
                            .body(vec![])
                            .unwrap();
                        assert_eq!(client.send_request(request).await.unwrap(), id);
                    }
                    let c = client.connection_mut();
                    let deadline = Instant::now() + fixture::test_phase_timeout();
                    c.prefetch_limit = 2 * (HEAD.len() + DATA.len());
                    loop {
                        fixture::poll_quic_before(c.quic_mut(), deadline, "waiting for prefixes")
                            .await
                            .unwrap();
                        if c.prefetch_responses(&mut [0; 16]).unwrap() {
                            break;
                        }
                    }
                    for id in [0, 4] {
                        assert_eq!(
                            c.buffered_responses[&id].as_ref().unwrap().bytes,
                            [HEAD, DATA].concat()
                        );
                    }
                    match case {
                        PipelineCase::BodyLimit => c.set_max_raw_response_body_size(1).unwrap(),
                        PipelineCase::FramingLimit => c
                            .set_max_response_framing_size(
                                std::mem::size_of::<H3Frame>() + HEAD.len(),
                            )
                            .unwrap(),
                        _ => {}
                    }
                    #[cfg(all(
                        feature = "lifecycle-test-support",
                        starfish_quic_unstable_test_hooks
                    ))]
                    if limited || matches!(case, PipelineCase::CancelRead | PipelineCase::Abandon) {
                        c.preload_cancelled_receive_capacity_for_test(0);
                    }
                    progress.set(1);
                    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                    if case == PipelineCase::UniGap {
                        // Both sibling prefixes fill the allowance. The peer
                        // sends nothing else until it sees the connection close.
                        c.prefetch_stall_timeout = fixture::test_phase_timeout() / 2;
                        starfish_quic::unstable_test_hooks::receive_connection_initial_gap(
                            &mut c.quic, 3, false, Instant::now() - (crate::h3::DEFAULT_REQUEST_READ_TIMEOUT - Duration::from_millis(50)),
                        ).unwrap();
                        let err = c.read_response(8).await.unwrap_err();
                        assert_h3_connection_error(err, error::H3_EXCESSIVE_LOAD, "initial type reassembly");
                        assert_eq!(c.quic.state(), ConnectionState::Closing);
                        return;
                    }
                    if case == PipelineCase::Abandon {
                        let result = c.abandon_request(0);
                        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                        {
                            assert!(matches!(result, Err(HttpError::Quic(QuicError::CancelledReceiveCapacityExhausted { .. }))));
                            assert_eq!(c.request_method(0), Some("GET"));
                            assert!(matches!(c.dropped_exchange_resets.get(&0), Some(ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED))));
                            assert!(c.read_response(0).await.is_err());
                        }
                        #[cfg(not(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks)))]
                        assert!(result.unwrap());
                        assert!(!c.buffered_responses.contains_key(&0));
                        assert!(!c.prefetch_responses(&mut [0; 16]).unwrap());
                        assert_eq!(c.read_response(8).await.unwrap().1, b"ab");
                        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                        {
                            // The server sent more DATA on 0 while cleanup was
                            // refused. Only stream 4 can use the freed space.
                            assert_eq!(c.quic.inspect_stream_receive(0).unwrap().read_offset(),
                                       (HEAD.len() + DATA.len()) as u64);
                            c.preload_cancelled_receive_capacity_for_test(usize::MAX);
                        }
                        c.poll_control().await.unwrap();
                        assert!(c.dropped_exchange_resets.is_empty());
                        assert!(c.request_method(0).is_none());
                        assert_eq!(c.read_response(4).await.unwrap().1, b"abab");
                        assert!(c.request_methods.is_empty());
                        assert!(c.buffered_responses.is_empty());
                        return;
                    }
                    if case == PipelineCase::CancelRead {
                        use std::future::Future;
                        use std::task::{Context, Waker};
                        // Stream 8 has no bytes yet. Stream 0 owns a partial
                        // prefix. Dropping either read must free its allowance.
                        for id in [8, 0] {
                            let mut read = std::pin::pin!(c.read_response(id));
                            assert!(read.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
                        }
                        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                        {
                            for id in [8, 0] {
                                assert!(c.dropped_exchange_resets.contains_key(&id));
                                assert!(c.request_method(id).is_some());
                            }
                            c.preload_cancelled_receive_capacity_for_test(usize::MAX);
                        }
                        c.poll_control().await.unwrap();
                        assert!(c.dropped_exchange_resets.is_empty());
                        for id in [8, 0] {
                            assert!(c.request_method(id).is_none());
                            assert!(!c.buffered_responses.contains_key(&id));
                        }
                        assert_eq!(c.read_response(4).await.unwrap().1, b"abab");
                        assert!(c.request_methods.is_empty());
                        return;
                    }
                    if case == PipelineCase::SaturationTimeout {
                        // Exercise the actual saturated read decision with a
                        // synthetic clock. Only the selected reader can reset it.
                        let mut stalled = None;
                        let start = Instant::now();
                        let limit = starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT;
                        let mut tick = |at, progress| {
                            c.response_poll_timeout(&mut [0; 16], progress, &mut stalled, at)
                        };
                        assert!(matches!(tick(start, false), Ok(Some(d)) if d == limit));
                        assert!(matches!(tick(start + limit / 2, false), Ok(Some(d)) if d == limit / 2));
                        assert!(matches!(tick(start + limit / 2, true), Ok(None)));
                        assert!(matches!(tick(start + limit, false), Ok(Some(d)) if d == limit));
                        assert!(matches!(tick(start + limit + limit, false),
                            Err(HttpError::Quic(QuicError::Io(e))) if e.kind() == std::io::ErrorKind::TimedOut));
                        // Exercise the one-shot API without a real 30 s wait.
                        // Its caller does not own stream 8 to retry cleanup.
                        c.prefetch_stall_timeout = Duration::ZERO;
                        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                        c.preload_cancelled_receive_capacity_for_test(0);
                        let request = http::Request::get("https://localhost/stalled").body(vec![]).unwrap();
                        let err = client.send(request).await.unwrap_err();
                        assert!(matches!(err.primary_cause().unwrap_or(&err),
                            HttpError::Quic(QuicError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut));
                        let c = client.connection_mut();
                        assert!(!c.buffered_responses.contains_key(&8));
                        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                        {
                            assert!(matches!(err.cleanup_cause(),
                                Some(HttpError::Quic(QuicError::CancelledReceiveCapacityExhausted { .. }))));
                            assert!(matches!(c.dropped_exchange_resets.get(&8),
                                Some(ExchangeCleanup::Reset(error::H3_REQUEST_CANCELLED))));
                            assert_eq!(c.request_method(8), Some("GET"));
                            c.preload_cancelled_receive_capacity_for_test(usize::MAX);
                        }
                        c.poll_control().await.unwrap();
                        assert!(c.request_method(8).is_none());
                        assert!(c.dropped_exchange_resets.is_empty());
                        c.quic.flush().await.unwrap();
                        for id in [0, 4] {
                            assert_eq!(c.read_response(id).await.unwrap().1, b"abab");
                        }
                        assert!(c.request_methods.is_empty());
                        return;
                    }
                    let (_, body) = c.read_response(8).await.unwrap();
                    if limited {
                        assert!(body.is_empty());
                        #[cfg(all(
                            feature = "lifecycle-test-support",
                            starfish_quic_unstable_test_hooks
                        ))]
                        for id in [0, 4] {
                            assert!(matches!(
                                c.dropped_exchange_resets.get(&id),
                                Some(ExchangeCleanup::StopResponse(code))
                                    if *code == stream_reset_code_for_error(c.buffered_responses[&id].as_ref().unwrap_err())
                            ));
                            assert!(c.quic.is_stream_receive_active(id));
                        }
                        let check_error = |e| match case {
                            PipelineCase::BodyLimit => assert!(matches!(
                                e,
                                HttpError::RawResponseBodyTooLarge { limit: 1 }
                            )),
                            PipelineCase::FramingLimit => {
                                assert!(matches!(e, HttpError::H3ResponseFramingTooLarge { .. }))
                            }
                            _ => unreachable!(),
                        };
                        // Collect one error before capacity returns and the
                        // other after. Both must retain the original reason.
                        check_error(c.read_response(0).await.unwrap_err());
                        #[cfg(all(
                            feature = "lifecycle-test-support",
                            starfish_quic_unstable_test_hooks
                        ))]
                        c.preload_cancelled_receive_capacity_for_test(usize::MAX);
                        c.poll_control().await.unwrap();
                        assert!(c.dropped_exchange_resets.is_empty());
                        assert!(c.request_method(0).is_none());
                        assert!(c.request_method(4).is_some());
                        assert!(!c.quic.is_stream_receive_active(4));
                        check_error(c.read_response(4).await.unwrap_err());
                    } else {
                        assert_eq!(body, b"ab".repeat(16));
                        if matches!(case, PipelineCase::Interleaved | PipelineCase::OffsetGap) {
                            for id in [0, 4] {
                                assert_eq!(
                                    c.quic.inspect_stream_receive(id).unwrap().read_offset(),
                                    (HEAD.len() + DATA.len()) as u64
                                );
                            }
                        }
                        if case == PipelineCase::OffsetGap {
                            // No Content-Length. The suffix starts at another
                            // valid DATA frame and would decode without error.
                            let mut raw = [0; DATA.len()];
                            let mut n = 0;
                            while n < raw.len() {
                                let (read, fin) = c.quic_mut().stream_recv(0, &mut raw[n..]).unwrap();
                                assert!(!fin);
                                n += read;
                                if read == 0 {
                                    fixture::poll_quic_before(c.quic_mut(), deadline, "raw DATA")
                                        .await.unwrap();
                                }
                            }
                            assert_eq!(raw, DATA);
                        }
                        progress.set(2);
                        if case == PipelineCase::PeerReset {
                            assert!(matches!(
                                c.read_response(0).await,
                                Err(HttpError::H3PeerStreamReset { code: 0x123, .. })
                            ));
                        } else if case == PipelineCase::OffsetGap {
                            assert!(matches!(c.read_response(0).await, Err(HttpError::LocalPolicy(_))));
                        } else {
                            assert_eq!(c.read_response(0).await.unwrap().1, b"ab".repeat(17));
                        }
                        assert_eq!(c.read_response(4).await.unwrap().1, b"ab".repeat(17));
                    }
                    assert!(c.buffered_responses.is_empty());
                    assert!(c.request_methods.is_empty());
                })
            });
            let mut server = listener.accept().await.unwrap();
            let deadline = Instant::now() + fixture::test_phase_timeout();
            for id in [0, 4, 8] {
                if id == 8 && case == PipelineCase::SaturationTimeout {
                    break;
                }
                while server.inspect_stream_receive(id).is_none() {
                    fixture::poll_quic_before(&mut server, deadline, "waiting for request")
                        .await
                        .unwrap();
                }
                if id != 8 {
                    server
                        .stream_send_all(id, &[HEAD, DATA].concat(), false)
                        .await
                        .unwrap();
                }
            }
            server.flush().await.unwrap();
            while stage.get() < 1 {
                assert!(
                    Instant::now() < deadline,
                    "prefixes did not fill the allowance"
                );
                cooperative_yield().await;
            }
            #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
            if case == PipelineCase::UniGap {
                while server.state() != ConnectionState::Draining {
                    let result = fixture::poll_quic_before(&mut server, deadline, "waiting for uni gap close").await;
                    if server.state() != ConnectionState::Draining {
                        result.unwrap();
                    }
                }
                client.await;
                return;
            }
            if case == PipelineCase::Abandon {
                server.stream_send_all(0, DATA, false).await.unwrap();
                server.stream_send_all(8, &[HEAD, DATA].concat(), true).await.unwrap();
                server.flush().await.unwrap();
                while !server.stream_send_closed(0) {
                    fixture::poll_quic_before(&mut server, deadline, "waiting for explicit abandonment").await.unwrap();
                }
                server.stream_send_all(4, DATA, true).await.unwrap();
                server.flush().await.unwrap();
                client.await;
                return;
            }
            if case == PipelineCase::CancelRead {
                while !server.stream_send_closed(0) || !server.stream_send_closed(8) {
                    fixture::poll_quic_before(&mut server, deadline, "waiting for both STOP_SENDINGs")
                        .await.unwrap();
                }
                server.stream_send_all(4, DATA, true).await.unwrap();
                server.flush().await.unwrap();
                client.await;
                return;
            }
            if case == PipelineCase::SaturationTimeout {
                while !server.stream_send_closed(8) {
                    fixture::poll_quic_before(&mut server, deadline, "waiting for selected response stop")
                        .await.unwrap();
                }
                for id in [0, 4] {
                    server.stream_send_all(id, DATA, true).await.unwrap();
                }
                server.flush().await.unwrap();
                client.await;
                return;
            }
            server.stream_send_all(8, HEAD, limited).await.unwrap();
            if !limited {
                if case == PipelineCase::PeerReset {
                    server.cancel_stream(0, 0x123).unwrap();
                }
                for i in 0..16 {
                    if matches!(case, PipelineCase::Interleaved | PipelineCase::OffsetGap) {
                        server.stream_send_all(0, DATA, false).await.unwrap();
                    }
                    server.stream_send_all(4, DATA, false).await.unwrap();
                    server.stream_send_all(8, DATA, i == 15).await.unwrap();
                }
                server.flush().await.unwrap();
                while stage.get() < 2 {
                    assert!(Instant::now() < deadline, "selected response stalled");
                    cooperative_yield().await;
                }
                if matches!(case, PipelineCase::Interleaved | PipelineCase::OffsetGap) {
                    server.stream_send_all(0, &[], true).await.unwrap();
                }
                server.stream_send_all(4, &[], true).await.unwrap();
            }
            server.flush().await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn cancelled_direct_request_and_raw_prefix_cannot_restart_at_a_suffix() {
        use crate::h3::test_support as fixture;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        use std::future::Future;
        use std::task::{Context, Waker};
        use std::time::Instant;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = fixture::make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Instant::now() + fixture::test_phase_timeout();
            let release = Reactor::with_local(|r| r.create_event());
            let released = release.clone();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let peer = client.connection_mut().quic_mut();
                    let id = peer.open_bidi_stream().unwrap();
                    let fields = [
                        (":method", "POST"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ];
                    let mut wire = Vec::new();
                    H3Frame::Headers(
                        QpackEncoder::new()
                            .encode_header_block(id, &fields)
                            .unwrap(),
                    )
                    .encode(&mut wire)
                    .unwrap();
                    peer.stream_send_all(id, &wire, false).await.unwrap();
                    peer.flush().await.unwrap();
                    released.cooperative_wait().await;
                    // Deliver DATA after the original reader has gone away.
                    peer.stream_send_all(id, &[0, 1, b'x'], true).await.unwrap();
                    let raw = peer.open_bidi_stream().unwrap();
                    // An ignored extension followed by independently valid HEADERS.
                    let mut second = vec![0x21, 0];
                    second.extend_from_slice(&wire);
                    peer.stream_send_all(raw, &second, true).await.unwrap();
                    let request = http::Request::get("https://localhost/sibling")
                        .body(vec![])
                        .unwrap();
                    let sibling = client.send_request(request).await.unwrap();
                    assert_eq!((id, raw, sibling), (0, 4, 8));
                    let peer = client.connection_mut().quic_mut();
                    for cancelled in [id, raw] {
                        loop {
                            match peer.stream_recv(cancelled, &mut [0; 1]) {
                                Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                                Ok((0, false)) => fixture::poll_quic_before(
                                    peer,
                                    deadline,
                                    "direct request reset",
                                )
                                .await
                                .unwrap(),
                                other => panic!("unexpected direct reset result {other:?}"),
                            }
                        }
                    }
                    fixture::wait_for_response_fin(&mut client, sibling).await;
                    assert_eq!(client.recv_response(sibling).await.unwrap().body(), b"ok");
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            while server.quic.accept_incoming_bidi() != Some(0) {
                fixture::poll_quic_before(&mut server.quic, deadline, "request HEADERS")
                    .await
                    .unwrap();
            }
            #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
            server.preload_cancelled_receive_capacity_for_test(0);
            {
                let mut read = std::pin::pin!(server.read_request(0));
                assert!(read
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
            {
                assert!(server.quic.inspect_stream_receive(0).unwrap().read_offset() > 0);
                assert!(server.dropped_exchange_resets.contains_key(&0));
                assert!(server.pending_untracked_request_abandons.contains(&0));
            }
            release.signal();
            for id in [4, 8] {
                while server
                    .quic
                    .inspect_stream_receive(id)
                    .and_then(|s| s.state())
                    != Some(starfish_quic::StreamReceiveState::DataReceived)
                {
                    fixture::poll_quic_before(&mut server.quic, deadline, "sibling requests")
                        .await
                        .unwrap();
                }
            }
            assert!(server.read_request(0).await.is_err());
            #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
            server.preload_cancelled_receive_capacity_for_test(1);
            server.poll_control().await.unwrap();
            assert!(server.dropped_exchange_resets.is_empty());
            assert!(server.pending_untracked_request_abandons.is_empty());
            assert!(!server.quic.is_stream_receive_active(0));
            assert_eq!(server.quic.stream_recv(4, &mut [0; 2]).unwrap(), (2, false));
            assert!(matches!(
                server.read_request(4).await,
                Err(HttpError::LocalPolicy(_))
            ));
            assert!(server.request_methods.is_empty());
            server.read_request(8).await.unwrap();
            server
                .send_response(8, &[(":status", "200")], Some(b"ok"))
                .await
                .unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn direct_request_read_services_an_older_initial_gap_on_a_quiet_socket() {
        let budget = (test_phase_timeout() / 2).min(crate::h3::DEFAULT_REQUEST_READ_TIMEOUT);
        crate::h3::test_support::prepare_clock_history(budget);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (config, cc) = make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Instant::now() + test_phase_timeout();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut peer =
                        connect_quic_before(addr, cc, deadline, "staggered gap handshake")
                            .await
                            .unwrap();
                    let gap = peer.open_bidi_stream().unwrap();
                    let selected = peer.open_bidi_stream().unwrap();
                    assert_eq!((gap, selected), (0, 4));
                    let fields = [
                        (":method", "GET"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ];
                    let mut wire = Vec::new();
                    H3Frame::Headers(
                        QpackEncoder::new()
                            .encode_header_block(selected, &fields)
                            .unwrap(),
                    )
                    .encode(&mut wire)
                    .unwrap();
                    peer.stream_send_all(selected, &wire[..1], false)
                        .await
                        .unwrap();
                    peer.flush().await.unwrap();
                    // Withhold the rest of the selected request until its older
                    // sibling is reset. No application datagram can wake that read.
                    loop {
                        match peer.stream_recv(gap, &mut [0; 1]) {
                            Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                            Ok((0, false)) => {
                                poll_quic_before(&mut peer, deadline, "older gap reset")
                                    .await
                                    .unwrap()
                            }
                            other => panic!("unexpected older gap result {other:?}"),
                        }
                    }
                    peer.stream_send_all(selected, &wire[1..], true)
                        .await
                        .unwrap();
                    peer.flush().await.unwrap();
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            while server.quic.accept_incoming_bidi() != Some(4) {
                poll_quic_before(&mut server.quic, deadline, "selected request prefix")
                    .await
                    .unwrap();
            }
            server.set_request_read_timeout(budget).unwrap();
            let remaining = Duration::from_millis(50).min(budget / 4);
            let since = Instant::now() - (budget - remaining);
            starfish_quic::unstable_test_hooks::receive_connection_initial_gap(
                &mut server.quic,
                0,
                true,
                since,
            )
            .unwrap();
            let (_, body) = server.read_request(4).await.unwrap();
            assert!(since.elapsed() >= budget);
            assert!(body.is_empty());
            assert_eq!(server.request_method(4), Some("GET"));
            assert!(!server.quic.is_stream_receive_active(0));
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn direct_initial_gap_reset_survives_capacity_refusal_and_late_byte_zero() {
        check_direct_gap_sweep(false);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn resolved_overdue_gap_wakes_the_reader_only_once() {
        crate::h3::test_support::prepare_clock_history(Duration::from_millis(20));
        check_direct_gap_sweep(true);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn check_direct_gap_sweep(resolve_before_sweep: bool) {
        use starfish_quic::unstable_test_hooks::{
            preload_connection_cancelled_receive_capacity, receive_connection_initial_gap,
        };
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (config, cc) = make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Instant::now() + test_phase_timeout();
            let release = Reactor::with_local(|r| r.create_event());
            let released = release.clone();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let quic = client.connection_mut().quic_mut();
                    let id = quic.open_bidi_stream().unwrap();
                    assert_eq!(id, 0);
                    released.cooperative_wait().await;
                    quic.stream_send_all(id, &[1, 1], false).await.unwrap();
                    quic.flush().await.unwrap();
                    loop {
                        match quic.stream_recv(id, &mut [0; 1]) {
                            Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                            Ok((0, false)) => poll_quic_before(quic, deadline, "direct gap reset")
                                .await
                                .unwrap(),
                            other => panic!("unexpected gap result {other:?}"),
                        }
                    }
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            let timeout = Duration::from_millis(20);
            server.set_request_read_timeout(timeout).unwrap();
            let since = if resolve_before_sweep {
                Instant::now() - timeout
            } else {
                Instant::now()
            };
            receive_connection_initial_gap(&mut server.quic, 0, false, since).unwrap();
            preload_connection_cancelled_receive_capacity(&mut server.quic, 0);
            if resolve_before_sweep {
                release.signal();
                while server.quic.accept_incoming_bidi().is_none() {
                    poll_quic_before(&mut server.quic, deadline, "resolve before H3 sweep")
                        .await
                        .unwrap();
                }
                assert_eq!(server.initial_gap_wait(), Some(Duration::ZERO));
                server.poll_for_read(None).await.unwrap();
                assert!(server.dropped_exchange_resets.contains_key(&0));
            } else {
                // Only the gap timer can wake this otherwise quiet poll.
                while !server.dropped_exchange_resets.contains_key(&0) {
                    assert!(Instant::now() < deadline, "missing initial-gap wake");
                    server.poll().await.unwrap();
                }
                assert!(since.elapsed() >= timeout);
                release.signal();
                while server.quic.accept_incoming_bidi().is_none() {
                    assert!(Instant::now() < deadline, "a refused reset blocked receive");
                    server.poll().await.unwrap();
                }
            }
            assert_eq!(
                server.initial_gap_wait(),
                None,
                "refused reset must allow socket progress"
            );
            assert!(matches!(server.quic.incoming_stream_gaps().next(),
                Some((0, starfish_quic::InitialStreamGap::Resolved(elapsed))) if elapsed >= timeout
            ));
            assert!(matches!(
                server.read_request(0).await,
                Err(HttpError::H3Stream {
                    code: error::H3_REQUEST_CANCELLED,
                    ..
                })
            ));
            preload_connection_cancelled_receive_capacity(&mut server.quic, 1);
            server.poll_control().await.unwrap();
            assert!(server.dropped_exchange_resets.is_empty());
            assert!(server.quic.incoming_stream_gaps().next().is_none());
            assert_eq!(server.initial_gap_wait(), None);
            assert!(server.pending_untracked_request_abandons.is_empty());
            assert!(!server.quic.is_stream_receive_active(0));
            server.quic.flush().await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn direct_poll_closes_on_expired_uni_initial_gap() {
        crate::h3::test_support::prepare_clock_history(crate::h3::DEFAULT_REQUEST_READ_TIMEOUT);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Instant::now() + test_phase_timeout();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut peer = connect_quic_before(addr, cc, deadline, "uni gap handshake")
                        .await
                        .unwrap();
                    while peer.state() != ConnectionState::Draining {
                        let result = poll_quic_before(&mut peer, deadline, "uni gap close").await;
                        if peer.state() != ConnectionState::Draining {
                            result.unwrap();
                        }
                    }
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            starfish_quic::unstable_test_hooks::receive_connection_initial_gap(
                &mut server.quic,
                2,
                false,
                Instant::now() - crate::h3::DEFAULT_REQUEST_READ_TIMEOUT,
            )
            .unwrap();
            let error = server.poll().await.unwrap_err();
            assert_h3_connection_error(error, error::H3_EXCESSIVE_LOAD, "initial type reassembly");
            assert_eq!(server.quic.state(), ConnectionState::Closing);
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn cancelled_bootstrap_retries_when_no_preface_byte_was_accepted() {
        check_cancelled_bootstrap(0);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn cancelled_bootstrap_abandons_a_partial_settings_frame() {
        // Stream type, SETTINGS type and length, but none of its payload.
        check_cancelled_bootstrap(3);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn check_cancelled_bootstrap(credit: u64) {
        use starfish_quic::unstable_test_hooks::set_connection_send_max;
        use std::future::Future;
        use std::task::{Context, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (config, cc) = make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let request = http::Request::get("https://localhost/")
                        .body(vec![])
                        .unwrap();
                    let id = client.send_request(request).await.unwrap();
                    if credit == 0 {
                        crate::h3::test_support::wait_for_response_fin(&mut client, id).await;
                        assert_eq!(client.recv_response(id).await.unwrap().body(), b"ok");
                    }
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            let deadline = Instant::now() + test_phase_timeout();
            while server.quic.accept_incoming_bidi().is_none() {
                poll_quic_before(&mut server.quic, deadline, "awaiting GET")
                    .await
                    .unwrap();
            }
            server.read_request(0).await.unwrap();
            // MAX_DATA constrains the same write as the peer's uni-stream
            // limit. No application bytes have left this server yet.
            set_connection_send_max(&mut server.quic, credit);
            let headers = &[(":status", "200")];
            {
                let mut send = std::pin::pin!(server.send_response(0, headers, Some(b"ok")));
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            if credit == 0 {
                assert_eq!(server.quic.state(), ConnectionState::Connected);
                assert!(server.request_method(0).is_some());
                assert_eq!(server.pending_preface_id, Some(3));
                // Grant exactly SETTINGS, then the one-byte encoder preface.
                // Cancel each time the next preface stalls at its first byte.
                let mut control = Vec::new();
                encode_varint(CONTROL_STREAM_TYPE, &mut control).unwrap();
                H3Frame::Settings(local_settings())
                    .encode(&mut control)
                    .unwrap();
                let len = control.len() as u64;
                for (limit, pending_id) in [(len, 7), (len + 1, 11)] {
                    set_connection_send_max(&mut server.quic, limit);
                    {
                        let mut send =
                            std::pin::pin!(server.send_response(0, headers, Some(b"ok")));
                        assert!(send
                            .as_mut()
                            .poll(&mut Context::from_waker(Waker::noop()))
                            .is_pending());
                    }
                    assert_eq!(server.pending_preface_id, Some(pending_id));
                    assert_eq!(server.local_control_stream_id, Some(3));
                    assert!(!server.control_stream_opened);
                }
                set_connection_send_max(&mut server.quic, 1024);
                server.send_response(0, headers, Some(b"ok")).await.unwrap();
                // The three original server uni IDs suffice, even on retry.
                assert_eq!(server.local_control_stream_id, Some(3));
                assert_eq!(server.local_qpack_encoder_stream_id, Some(7));
                assert_eq!(server.local_qpack_decoder_stream_id, Some(11));
                assert_eq!(server.quic.open_uni_stream().unwrap(), 15);
            } else {
                assert_eq!(server.quic.state(), ConnectionState::Closed);
                assert!(!server.quic.has_pending_stream_data(3));
                assert!(server.request_methods.is_empty());
                assert!(matches!(
                    server.open_control_stream().await,
                    Err(HttpError::LocalPolicy(_))
                ));
            }
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn cancelled_priority_update_blocks_later_control_frames() {
        check_blocked_priority_update(false);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn blocked_priority_update_wakes_for_earlier_uni_initial_gap() {
        crate::h3::test_support::prepare_clock_history(crate::h3::DEFAULT_REQUEST_READ_TIMEOUT);
        check_blocked_priority_update(true);
    }

    fn check_blocked_priority_update(expire_gap: bool) {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        use std::future::Future;
        use std::task::{Context, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (mut config, cc) = crate::h3::test_support::make_configs();
            // Grant exactly three bytes after the client's control preamble.
            // The server withholds all subsequent control credit.
            let mut preamble = Vec::new();
            encode_varint(CONTROL_STREAM_TYPE, &mut preamble).unwrap();
            H3Frame::Settings(local_settings())
                .encode(&mut preamble)
                .unwrap();
            H3Frame::MaxPushId(LOCAL_MAX_PUSH_ID)
                .encode(&mut preamble)
                .unwrap();
            config.initial_max_stream_data = preamble.len() as u64 + 3;
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let conn = client.connection_mut();
                    if expire_gap {
                        #[cfg(all(
                            feature = "lifecycle-test-support",
                            starfish_quic_unstable_test_hooks
                        ))]
                        {
                            let start = Instant::now();
                            let budget = crate::h3::DEFAULT_REQUEST_READ_TIMEOUT;
                            starfish_quic::unstable_test_hooks::receive_connection_initial_gap(
                                &mut conn.quic,
                                3,
                                false,
                                start - (budget - Duration::from_millis(150)),
                            )
                            .unwrap();
                            let error = conn.send_priority_update(0, b"u=2").await.unwrap_err();
                            assert_h3_connection_error(
                                error,
                                error::H3_EXCESSIVE_LOAD,
                                "initial type reassembly",
                            );
                            assert!(start.elapsed() < test_phase_timeout());
                            assert_eq!(conn.quic.state(), ConnectionState::Closing);
                        }
                    } else {
                        let mut send = std::pin::pin!(conn.send_priority_update(0, b"u=2"));
                        assert!(send
                            .as_mut()
                            .poll(&mut Context::from_waker(Waker::noop()))
                            .is_pending());
                    }
                    assert!(conn.critical_stream_failed);
                    if !expire_gap {
                        assert_eq!(conn.quic.state(), ConnectionState::Closed);
                    }
                    assert!(matches!(
                        conn.send_priority_update(4, b"u=0").await,
                        Err(HttpError::LocalPolicy(_))
                    ));
                })
            });
            let _server = listener.accept().await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn cancelling_direct_push_only_resets_a_partial_promise() {
        use crate::h3::test_support::{
            cancel_on_first_wait, check_cancelled_push_parents, make_configs, push_window_filler,
        };
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(check_cancelled_push_parents(addr, cc))
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            for id in [0, 4, 8] {
                while server.quic.accept_incoming_bidi().is_none() {
                    server.poll().await.unwrap();
                }
                server.read_request(id).await.unwrap();
                server.open_control_stream().await.unwrap();
                if id == 0 {
                    assert_eq!(
                        server
                            .quic
                            .stream_send(id, &push_window_filler(), false)
                            .unwrap(),
                        64
                    );
                }
                let path = format!("/{}", "x".repeat(if id == 4 { 256 } else { 1 }));
                let request = &[
                    (":method", "GET"),
                    (":scheme", "https"),
                    (":authority", "localhost"),
                    (":path", path.as_str()),
                ];
                cancel_on_first_wait(server.send_push(
                    id,
                    request,
                    &[(":status", "200")],
                    Some(&[7; 128]),
                ));
                assert_eq!(server.next_local_push_id, id / 4 + 1);
                assert!(server.outbound_push_streams.is_empty());
                assert_eq!(server.request_methods.contains_key(&id), id != 4);
                let response = server
                    .send_response(id, &[(":status", "200")], Some(b"ok"))
                    .await;
                if id == 4 {
                    assert!(response.is_err());
                } else {
                    response.unwrap();
                }
            }
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn cancelling_a_direct_response_retires_only_an_accepted_prefix() {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        use std::future::Future;
        use std::task::{Context, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = crate::h3::test_support::make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let request = || {
                        http::Request::get("https://localhost/")
                            .body(vec![])
                            .unwrap()
                    };
                    let first = client.send_request(request()).await.unwrap();
                    let second = client.send_request(request()).await.unwrap();
                    assert!(matches!(
                        client.recv_response(first).await,
                        Err(HttpError::H3PeerStreamReset {
                            code: error::H3_REQUEST_CANCELLED,
                            ..
                        })
                    ));
                    assert_eq!(client.recv_response(second).await.unwrap().body(), b"done");
                })
            });
            let mut server = H3Connection::new(listener.accept().await.unwrap());
            for id in [0, 4] {
                while server.quic.accept_incoming_bidi().is_none() {
                    server.poll().await.unwrap();
                }
                server.read_request(id).await.unwrap();
            }
            let headers = &[(":status", "200")];
            let body = vec![42; 300 * 1024];
            // The first UDP wait is the SETTINGS flush, before any response
            // bytes. Retrying must reuse these same three critical streams.
            {
                let mut send = std::pin::pin!(server.send_response(0, headers, Some(&body)));
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            assert!(server.request_method(0).is_some());
            assert!(!server.quic.has_pending_stream_data(0));
            let control = server.local_control_stream_id.unwrap();
            server.open_control_stream().await.unwrap();
            assert_eq!(server.local_control_stream_id, Some(control));
            {
                let mut send = std::pin::pin!(server.send_response(0, headers, Some(&body)));
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            assert!(server.request_method(0).is_none());
            assert!(!server.quic.has_pending_stream_data(0));
            assert!(server.send_response(0, headers, None).await.is_err());
            // Cancel a second response after FIN acceptance, in the first
            // UDP flush. Dropping it must preserve the queued wire image.
            {
                let mut send = std::pin::pin!(server.send_response(4, headers, Some(b"done")));
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            assert!(server.request_method(4).is_none());
            assert!(server.quic.has_pending_stream_data(4));
            server.flush_finished_stream(4).await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn direct_response_drains_data_and_fin_before_return() {
        check_direct_response_drain(DirectFeedback::Normal, 64 * 1024);
    }

    #[test]
    fn direct_response_spans_multiple_windows_with_control_traffic_before_credit() {
        check_direct_response_drain(DirectFeedback::Normal, 600 * 1024);
    }

    #[test]
    fn direct_response_drain_uses_remaining_send_time() {
        crate::h3::test_support::prepare_clock_history(starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT);
        check_direct_response_drain(DirectFeedback::Late, 64 * 1024);
    }

    #[test]
    fn direct_peer_stop_after_fin_acceptance_completes_drain() {
        check_direct_response_drain(DirectFeedback::Stop, 64 * 1024);
    }

    #[derive(Clone, Copy)]
    enum DirectFeedback {
        Normal,
        Late,
        Stop,
    }

    fn check_direct_response_drain(feedback: DirectFeedback, size: usize) {
        let withhold_feedback = matches!(feedback, DirectFeedback::Late);
        let stop = matches!(feedback, DirectFeedback::Stop);
        use crate::h3::test_support::{late_send_start, test_phase_timeout};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::{cooperative_yield, Reactor};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::{cell::Cell, rc::Rc, sync::Arc, time::Instant};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (mut config, cc) = crate::h3::test_support::make_configs();
            if size > 64 * 1024 {
                config.initial_max_stream_data = 64;
            }
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), config)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let body = vec![42; size];
            let expected = body.clone();
            let resume = Arc::new(AtomicBool::new(false));
            let gate = resume.clone();
            let complete = Rc::new(Cell::new(false));
            let done = crate::h3::test_support::CompletionFlagOnDrop::new(complete.clone());
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let _done = done;
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let request = http::Request::get("https://localhost/")
                        .body(vec![])
                        .unwrap();
                    let id = client.send_request(request).await.unwrap();
                    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                    if withhold_feedback {
                        // Reserve the request whose first byte will be missing on the server.
                        assert_eq!(client.connection_mut().quic_mut().open_bidi_stream().unwrap(), 4);
                    }
                    let deadline = Instant::now() + test_phase_timeout();
                    while !gate.load(Ordering::Acquire) {
                        assert!(Instant::now() < deadline, "direct response restarted the drain timeout");
                        cooperative_yield().await;
                    }
                    if stop {
                        crate::h3::test_support::stop_queued_response(&mut client, id).await;
                        return;
                    }
                    if size <= 64 * 1024 {
                        crate::h3::test_support::wait_for_response_fin(&mut client, id).await;
                        assert_eq!(client.recv_response(id).await.unwrap().body(), &expected);
                        return;
                    }
                    crate::h3::test_support::read_response_after_control_burst(
                        &mut client, id, &expected, deadline,
                    ).await;
                })
            });
            let mut server = super::H3Connection::new(listener.accept().await.unwrap());
            let id = loop {
                if let Some(id) = server.quic_mut().accept_incoming_bidi() {
                    break id;
                }
                server.poll().await.unwrap();
            };
            server.read_request(id).await.unwrap();
            if stop {
                server.queued_fin_gate = Some(resume.clone());
                server.send_response(id, &[(":status", "200")], Some(&body)).await.unwrap();
                assert!(resume.load(Ordering::Acquire), "FIN never waited for feedback");
                assert!(server.request_method(id).is_none());
                assert_eq!(server.quic.state(), starfish_quic::ConnectionState::Connected);
            } else if withhold_feedback {
                server.open_control_stream().await.unwrap();
                let mut wire = vec![1, 3, 0, 0, 0xd9]; // HEADERS, static :status 200
                H3Frame::Data(body).encode(&mut wire).unwrap();
                #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                {
                    server.set_request_read_timeout(Duration::from_millis(50)).unwrap();
                    starfish_quic::unstable_test_hooks::receive_connection_initial_gap(
                        &mut server.quic, 4, true, Instant::now(),
                    ).unwrap();
                    assert!(server.quic.is_stream_receive_active(4));
                }
                let waiting = Instant::now();
                let error = server.send_response_wire(id, &wire, late_send_start()).await.unwrap_err();
                assert!(waiting.elapsed() < starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT, "drain restarted the send deadline");
                assert!(matches!(error, HttpError::Quic(QuicError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut));
                assert!(server.request_method(id).is_none());
                assert!(server.quic.stream_send_closed(id));
                assert!(server.quic.has_pending_stream_data(id));
                #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
                assert!(!server.quic.is_stream_receive_active(4), "sibling gap survived the drain");
                resume.store(true, Ordering::Release);
                server.flush_finished_stream(id).await.unwrap();
            } else {
                resume.store(true, Ordering::Release);
                server.send_response(id, &[(":status", "200")], Some(&body)).await.unwrap();
            }
            assert!(!server.quic_mut().has_pending_stream_data(id));
            // The small drain cases stop driving here. In the multi-window
            // case allow retransmission of data lost during the control burst
            // only after checking that the entire original queue was drained.
            if size > 64 * 1024 {
                let deadline = Instant::now() + test_phase_timeout();
                while !complete.get() {
                    crate::h3::test_support::poll_quic_before(server.quic_mut(), deadline, "response recovery")
                        .await.unwrap();
                }
            }
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn message_stream_limits_apply_to_both_roles_with_role_typed_errors() {
        let mut encoded = Vec::new();
        H3Frame::Data(vec![0; 8]).encode(&mut encoded).unwrap();

        let mut response_tracker =
            MessageStreamLengthTracker::new(MessageRole::Response, 7, usize::MAX);
        assert!(matches!(
            response_tracker.observe(&encoded),
            Err(HttpError::RawResponseBodyTooLarge { limit: 7 })
        ));

        let mut request_tracker =
            MessageStreamLengthTracker::new(MessageRole::Request, 7, usize::MAX);
        assert!(matches!(
            request_tracker.observe(&encoded),
            Err(HttpError::RawRequestBodyTooLarge { limit: 7 })
        ));

        let mut request_framing_tracker =
            MessageStreamLengthTracker::new(MessageRole::Request, usize::MAX, 1);
        assert!(matches!(
            request_framing_tracker.observe(&encoded),
            Err(HttpError::H3RequestFramingTooLarge { limit: 1 })
        ));
    }

    #[test]
    fn untracked_request_cleanup_intents_are_bounded_and_pruned() {
        let mut pending =
            (0..MAX_PENDING_UNTRACKED_REQUEST_ABANDONS as u64).collect::<HashSet<_>>();
        retain_untracked_request_abandon(&mut pending, 0).unwrap();
        assert_eq!(pending.len(), MAX_PENDING_UNTRACKED_REQUEST_ABANDONS);

        let capacity_error = retain_untracked_request_abandon(&mut pending, u64::MAX).unwrap_err();
        assert_h3_connection_error(
            capacity_error,
            error::H3_EXCESSIVE_LOAD,
            "untracked request cleanups",
        );

        prune_retired_untracked_request_abandons(
            &mut pending,
            |stream_id| stream_id % 4 == 0,
            |stream_id| stream_id % 4 == 2,
        );
        assert_eq!(
            pending.len(),
            MAX_PENDING_UNTRACKED_REQUEST_ABANDONS.div_ceil(2)
        );
        retain_untracked_request_abandon(&mut pending, u64::MAX).unwrap();
        assert!(pending.contains(&u64::MAX));
    }

    #[test]
    fn retired_message_stream_is_reported_without_polling_for_progress() {
        assert!(
            ensure_message_stream_receive_active(MessageRole::Response, 12, || Ok(true)).is_ok()
        );
        match retired_message_stream_error(MessageRole::Response, 12) {
            HttpError::H3Stream { code, message } => {
                assert_eq!(code, error::H3_REQUEST_CANCELLED);
                assert!(message
                    .contains("response stream 12 receive half terminated before message FIN"));
                assert!(!message.contains("request stream"));
            }
            other => panic!("expected a typed stream error, got {other:?}"),
        }
        assert!(matches!(
            ensure_message_stream_receive_active(MessageRole::Response, 12, || Ok(false)),
            Err(HttpError::H3Stream {
                code: error::H3_REQUEST_CANCELLED,
                ..
            })
        ));
    }

    #[test]
    fn failed_push_cleanup_prefers_the_push_stream_then_the_parent() {
        let selected = select_failed_push_cleanup_error(
            Some(HttpError::Parse("push cleanup failed".to_string())),
            Some(HttpError::Parse("parent cleanup failed".to_string())),
        );
        assert!(matches!(
            selected,
            Some(HttpError::Parse(message)) if message == "push cleanup failed"
        ));

        let selected = select_failed_push_cleanup_error(
            None,
            Some(HttpError::Parse("parent cleanup failed".to_string())),
        );
        assert!(matches!(
            selected,
            Some(HttpError::Parse(message)) if message == "parent cleanup failed"
        ));

        let selected = select_failed_push_cleanup_error(
            Some(HttpError::Parse("push cleanup failed".to_string())),
            None,
        );
        assert!(matches!(
            selected,
            Some(HttpError::Parse(message)) if message == "push cleanup failed"
        ));

        assert!(select_failed_push_cleanup_error(None, None).is_none());
    }

    #[test]
    fn failed_request_cleanup_releases_one_request_or_all_terminal_bookkeeping() {
        let mut request_methods = HashMap::from([
            (0, "GET".to_string()),
            (4, "POST".to_string()),
            (8, "HEAD".to_string()),
        ]);
        let mut outbound_push_streams = HashMap::from([(0, 3), (1, 7)]);

        release_failed_request_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            4,
            false,
            false,
        );
        assert_eq!(request_methods.len(), 3);
        assert_eq!(outbound_push_streams.len(), 2);

        release_failed_request_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            4,
            false,
            true,
        );
        assert_eq!(request_methods.len(), 2);
        assert!(!request_methods.contains_key(&4));
        assert_eq!(outbound_push_streams.len(), 2);

        release_failed_request_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            12,
            false,
            true,
        );
        assert_eq!(request_methods.len(), 2);
        assert_eq!(outbound_push_streams.len(), 2);

        release_failed_request_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            12,
            true,
            false,
        );
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());
    }

    #[test]
    fn inbound_failure_cleanup_releases_an_existing_method_slot() {
        let mut request_methods = HashMap::from([(0, "GET".to_string()), (4, "POST".to_string())]);
        let mut outbound_push_streams = HashMap::from([(0, 3)]);

        let tracked = failed_inbound_method_cleanup(&request_methods, 4);
        assert_eq!(tracked, FailedRequestMethodCleanup::Tracked);
        release_failed_request_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            4,
            false,
            tracked == FailedRequestMethodCleanup::Tracked,
        );
        assert_eq!(request_methods, HashMap::from([(0, "GET".to_string())]));
        assert_eq!(outbound_push_streams, HashMap::from([(0, 3)]));

        assert_eq!(
            failed_inbound_method_cleanup(&request_methods, 8),
            FailedRequestMethodCleanup::UntrackedInbound
        );
    }

    #[test]
    fn cleanup_detects_invariant_termination_before_and_after_handshake() {
        let internal_error = Err(QuicError::InternalInvariant {
            reason: "local receive invariant failed".to_string(),
        });

        assert!(cleanup_terminalized_transport(
            ConnectionState::Initial,
            &internal_error
        ));
        assert!(cleanup_terminalized_transport(
            ConnectionState::Handshake,
            &internal_error
        ));
        assert!(cleanup_terminalized_transport(
            ConnectionState::Connected,
            &internal_error
        ));
        assert!(!cleanup_terminalized_transport(
            ConnectionState::Closing,
            &internal_error
        ));
        assert!(!cleanup_terminalized_transport(
            ConnectionState::Draining,
            &internal_error
        ));
        assert!(!cleanup_terminalized_transport(
            ConnectionState::Closed,
            &internal_error
        ));
        assert!(!cleanup_terminalized_transport(
            ConnectionState::Initial,
            &Ok(false)
        ));

        let mut request_methods = HashMap::from([(0, "GET".to_string()), (4, "POST".to_string())]);
        let mut outbound_push_streams = HashMap::from([(2, 7), (3, 11)]);
        let terminalized =
            cleanup_terminalized_transport(ConnectionState::Initial, &internal_error);
        release_failed_request_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            8,
            terminalized,
            false,
        );
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());

        let mut request_methods = HashMap::from([(0, "GET".to_string()), (4, "POST".to_string())]);
        let mut outbound_push_streams = HashMap::from([(2, 7), (3, 11)]);
        let terminalized =
            cleanup_terminalized_transport(ConnectionState::Connected, &internal_error);
        release_terminal_http3_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            terminalized,
        );
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());

        let mut request_methods = HashMap::from([(0, "GET".to_string())]);
        let mut outbound_push_streams = HashMap::from([(2, 7)]);
        let cleanup_error = finish_terminal_http3_cleanup(
            &mut request_methods,
            &mut outbound_push_streams,
            ConnectionState::Connected,
            Err(QuicError::InternalInvariant {
                reason: "push cleanup violated a receive invariant".to_string(),
            }),
        );
        assert!(matches!(
            cleanup_error,
            Some(HttpError::Quic(QuicError::InternalInvariant { .. }))
        ));
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());

        let mut request_methods = HashMap::from([(0, "GET".to_string())]);
        let mut outbound_push_streams = HashMap::from([(2, 7)]);
        assert!(finish_terminal_http3_cleanup(
            &mut request_methods,
            &mut outbound_push_streams,
            ConnectionState::Closing,
            Err(QuicError::InternalInvariant {
                reason: "already closing".to_string(),
            }),
        )
        .is_none());
        assert_eq!(request_methods, HashMap::from([(0, "GET".to_string())]));
        assert_eq!(outbound_push_streams, HashMap::from([(2, 7)]));
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn direct_reader_and_failed_cleanup_use_receive_and_connection_liveness() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let client_finished = Rc::new(Cell::new(false));
        let server_client_finished = Rc::clone(&client_finished);

        let server = reactor.spawn_with_result(async move {
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let mut endpoint = QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            *server_addr_writer.borrow_mut() =
                Some(endpoint.local_addr().map_err(|error| error.to_string())?);
            ready_guard.signal();
            let accept_deadline = Instant::now() + test_phase_timeout();
            let handle = accept_endpoint_before(
                &mut endpoint,
                accept_deadline,
                "server waiting for the QUIC handshake",
            )
            .await?;
            let first_stream_deadline = Instant::now() + test_phase_timeout();
            let first_stream_id = loop {
                if let Some(stream_id) = endpoint.accept_incoming_bidi(handle) {
                    break stream_id;
                }
                drive_endpoint_connection_before(
                    &mut endpoint,
                    handle,
                    first_stream_deadline,
                    "server waiting for the first request stream",
                )
                .await?;
            };
            endpoint
                .cancel_stream(handle, first_stream_id, error::H3_REQUEST_CANCELLED)
                .map_err(|error| error.to_string())?;

            // accept_incoming_bidi is a pure lookup. Cancelling the first
            // stream removes its pending incoming event before we look up the
            // second distinct request stream.
            let second_stream_deadline = Instant::now() + test_phase_timeout();
            let second_stream_id = loop {
                if let Some(stream_id) = endpoint.accept_incoming_bidi(handle) {
                    if stream_id != first_stream_id {
                        break stream_id;
                    }
                }
                drive_endpoint_connection_before(
                    &mut endpoint,
                    handle,
                    second_stream_deadline,
                    "server waiting for the second request stream",
                )
                .await?;
            };
            endpoint
                .cancel_stream(handle, second_stream_id, error::H3_REQUEST_CANCELLED)
                .map_err(|error| error.to_string())?;
            let flush_deadline = Instant::now() + test_phase_timeout();
            flush_endpoint_connection_before(
                &mut endpoint,
                handle,
                flush_deadline,
                "server flushing the response reset",
            )
            .await?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !server_client_finished.get() {
                drive_endpoint_connection_before(
                    &mut endpoint,
                    handle,
                    teardown_deadline,
                    "server driving the response reset",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        let client = reactor.spawn_with_result(async move {
            // The outer guard releases the peer on setup failures; the inner
            // guard below releases it before an established transport drops.
            let transport_finished = Rc::clone(&client_finished);
            let _setup_done_guard = CompletionFlagOnDrop::new(client_finished);
            let result = async {
                client_ready.cooperative_wait().await;
                let addr = server_addr
                    .borrow()
                    .as_ref()
                    .copied()
                    .ok_or_else(|| "server failed before publishing its address".to_string())?;
                let quic = connect_quic_before(
                    addr,
                    client_config,
                    Instant::now() + test_phase_timeout(),
                    "client waiting for the QUIC handshake",
                )
                .await?;
                let mut connection = H3Connection::new(quic);
                if connection.role.is_some() {
                    return Err("fresh direct H3 connection already had a role".into());
                }
                connection.peer_max_push_id = Some(0);
                let buffered_control_error = connection
                    .set_max_raw_response_body_size(5)
                    .expect_err("invalid buffered server control state selected client role");
                if !matches!(
                    buffered_control_error,
                    HttpError::H3Connection {
                        code: error::H3_FRAME_UNEXPECTED,
                        ..
                    }
                ) || connection.max_raw_response_body_size.is_some()
                    || connection.role.is_some()
                {
                    return Err(format!(
                        "unexpected buffered-control setter result: {buffered_control_error:?}"
                    ));
                }
                connection.peer_max_push_id = None;
                connection.role = Some(ConnectionRole::Server);
                let server_role_error = connection
                    .set_max_raw_response_body_size(5)
                    .expect_err("server-role connection accepted a client response limit");
                let server_framing_error = connection
                    .set_max_response_framing_size(5)
                    .expect_err("server-role connection accepted a client framing limit");
                if !matches!(
                    server_role_error,
                    HttpError::H3Stream {
                        code: error::H3_MESSAGE_ERROR,
                        ..
                    }
                ) || connection.max_raw_response_body_size.is_some()
                    || !matches!(
                        server_framing_error,
                        HttpError::H3Stream {
                            code: error::H3_MESSAGE_ERROR,
                            ..
                        }
                    )
                    || connection.effective_response_framing_size() != MAX_H3_RESPONSE_FRAMING_SIZE
                {
                    return Err(format!(
                        "unexpected server-role setter results: {server_role_error:?}, {server_framing_error:?}"
                    ));
                }
                connection.role = None;
                connection
                    .set_max_raw_response_body_size(4)
                    .map_err(|error| error.to_string())?;
                connection
                    .set_max_response_framing_size(6)
                    .map_err(|error| error.to_string())?;
                if connection.max_raw_response_body_size != Some(4)
                    || connection.max_response_framing_size != Some(6)
                    || connection.role != Some(ConnectionRole::Client)
                {
                    return Err(
                        "direct H3 response limit setters did not commit the client role".into(),
                    );
                }
                // Drop the completion guard before `connection`, so the peer
                // stops driving before this UDP socket can disappear.
                let _transport_done_guard = CompletionFlagOnDrop::new(transport_finished);
                let stream_id = connection
                    .quic
                    .open_bidi_stream()
                    .map_err(|error| error.to_string())?;
                let reader_stream_id = connection
                    .quic
                    .open_bidi_stream()
                    .map_err(|error| error.to_string())?;
                connection
                    .quic
                    .stream_send(stream_id, b"request", false)
                    .map_err(|error| error.to_string())?;
                connection
                    .quic
                    .stream_send(reader_stream_id, b"request", false)
                    .map_err(|error| error.to_string())?;
                connection
                    .quic
                    .flush()
                    .await
                    .map_err(|error| error.to_string())?;

                let reset_deadline = Instant::now() + test_phase_timeout();
                loop {
                    match connection.quic.stream_recv(stream_id, &mut []) {
                        Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                        Ok((0, false)) => {
                            poll_quic_before(
                                &mut connection.quic,
                                reset_deadline,
                                "client waiting for the response reset",
                            )
                            .await?;
                        }
                        other => {
                            return Err(format!(
                                "unexpected response-reset probe result: {other:?}"
                            ));
                        }
                    }
                }

                if !connection.quic.is_stream_active(stream_id)
                    || connection.quic.is_stream_receive_active(stream_id)
                {
                    return Err(
                        "test did not preserve active transport state with a terminal receive half"
                            .into(),
                    );
                }
                let read_error = match connection
                    .read_message(stream_id, MessageRole::Response, None)
                    .await
                {
                    Ok(_) => return Err("direct reader unexpectedly succeeded".into()),
                    Err(error) => error,
                };
                if !matches!(
                    read_error,
                    HttpError::H3Stream {
                        code: error::H3_REQUEST_CANCELLED,
                        ..
                    }
                ) {
                    return Err(format!("unexpected direct-reader error: {read_error:?}"));
                }

                // The second stream leaves the terminal notice unread so the
                // message reader itself must preserve the peer code
                // structurally while keeping any later local cleanup at
                // H3_REQUEST_CANCELLED.
                let reset_error = match connection
                    .read_message(reader_stream_id, MessageRole::Response, None)
                    .await
                {
                    Ok(_) => return Err("direct reader unexpectedly accepted a reset".into()),
                    Err(error) => error,
                };
                if !matches!(
                    reset_error,
                    HttpError::H3PeerStreamReset {
                        stream_id: reset_stream_id,
                        code: error::H3_REQUEST_CANCELLED,
                        ..
                    } if reset_stream_id == reader_stream_id
                ) {
                    return Err(format!(
                        "direct reader misclassified the response reset: {reset_error:?}"
                    ));
                }

                let dropped_id = connection.quic.open_bidi_stream().unwrap();
                let invalid_id = connection.quic.open_bidi_stream().unwrap();
                connection.request_methods.insert(dropped_id, "POST".into());
                connection.preload_cancelled_receive_capacity_for_test(0);
                drop(super::super::exchange::H3Exchange::client(&mut connection, dropped_id, "POST".into(), None, (Some(1024), 1024)));
                assert!(connection.dropped_exchange_resets.contains_key(&dropped_id));
                // A permanent local-code refusal releases its own method slot.
                // Its sibling still owns a retry intent until capacity recovers.
                connection.request_methods.insert(invalid_id, "POST".into());
                connection.dropped_exchange_resets.insert(invalid_id, super::ExchangeCleanup::Reset(starfish_quic::MAX_VARINT + 1));
                connection.retry_exchange_resets().unwrap();
                assert!(!connection.request_methods.contains_key(&invalid_id));
                assert!(connection.dropped_exchange_resets.contains_key(&dropped_id));
                assert!(connection.request_methods.contains_key(&dropped_id));
                connection.preload_cancelled_receive_capacity_for_test(usize::MAX);
                connection.poll_control().await.map_err(|e| e.to_string())?;
                assert!(!connection.request_methods.contains_key(&dropped_id));
                assert!(connection.dropped_exchange_resets.is_empty());

                // A capacity refusal is pre-mutation and nonterminal. Preserve
                // the failed request's method slot, surface the cleanup cause
                // beside the primary error, and let the public abandonment API
                // retry after capacity becomes available.
                let retryable_cleanup_stream_id = connection
                    .quic
                    .open_bidi_stream()
                    .map_err(|error| error.to_string())?;
                starfish_quic::unstable_test_hooks::preload_connection_cancelled_receive_capacity(
                    &mut connection.quic,
                    0,
                );
                connection.request_methods = HashMap::from([
                    (retryable_cleanup_stream_id, "GET".to_string()),
                    (retryable_cleanup_stream_id + 4, "POST".to_string()),
                ]);
                connection.outbound_push_streams =
                    HashMap::from([(9, retryable_cleanup_stream_id + 2)]);
                let request_error = connection.finish_failed_outbound_request(
                    retryable_cleanup_stream_id,
                    HttpError::Parse("request transmission failed".into()),
                );
                if request_error.request_cleanup_stream_id()
                    != Some(retryable_cleanup_stream_id)
                    || !matches!(
                        request_error.cleanup_cause(),
                        Some(HttpError::Quic(
                            QuicError::CancelledReceiveCapacityExhausted { .. }
                        ))
                    )
                {
                    return Err(format!(
                        "outbound cleanup error hid its retained stream: {request_error:?}"
                    ));
                }
                if connection.quic.state() != ConnectionState::Connected {
                    return Err("retryable cleanup refusal terminalized QUIC".into());
                }
                if connection.request_methods
                    != HashMap::from([
                        (retryable_cleanup_stream_id, "GET".to_string()),
                        (retryable_cleanup_stream_id + 4, "POST".to_string()),
                    ])
                    || connection.outbound_push_streams
                        != HashMap::from([(9, retryable_cleanup_stream_id + 2)])
                {
                    return Err(
                        "retryable cleanup refusal erased unrelated H3 bookkeeping".into(),
                    );
                }
                starfish_quic::unstable_test_hooks::preload_connection_cancelled_receive_capacity(
                    &mut connection.quic,
                    usize::MAX,
                );
                if !connection
                    .abandon_request(retryable_cleanup_stream_id)
                    .map_err(|error| error.to_string())?
                {
                    return Err("retryable cleanup intent was not retained".into());
                }
                if connection
                    .request_methods
                    .contains_key(&retryable_cleanup_stream_id)
                    || connection
                        .quic
                        .is_stream_receive_active(retryable_cleanup_stream_id)
                {
                    return Err("retryable cleanup did not terminalize the request stream".into());
                }

                // A request that fails before method tracking has no method
                // entry to preserve. Retain its stream ID explicitly so the
                // same public abandonment API can retry after capacity returns.
                let untracked_cleanup_stream_id = connection
                    .quic
                    .open_bidi_stream()
                    .map_err(|error| error.to_string())?;
                starfish_quic::unstable_test_hooks::preload_connection_cancelled_receive_capacity(
                    &mut connection.quic,
                    0,
                );
                let untracked_cleanup_error = connection
                    .finish_failed_request_transport(
                        untracked_cleanup_stream_id,
                        error::H3_REQUEST_CANCELLED,
                        FailedRequestMethodCleanup::UntrackedInbound,
                    )
                    .ok_or_else(|| "untracked cleanup refusal was hidden".to_string())?;
                if !matches!(
                    untracked_cleanup_error,
                    HttpError::Quic(QuicError::CancelledReceiveCapacityExhausted { .. })
                ) || !connection
                    .pending_untracked_request_abandons
                    .contains(&untracked_cleanup_stream_id)
                {
                    return Err(
                        "untracked cleanup refusal did not retain its exact retry intent".into(),
                    );
                }
                starfish_quic::unstable_test_hooks::preload_connection_cancelled_receive_capacity(
                    &mut connection.quic,
                    usize::MAX,
                );
                if !connection
                    .abandon_request(untracked_cleanup_stream_id)
                    .map_err(|error| error.to_string())?
                    || connection
                        .pending_untracked_request_abandons
                        .contains(&untracked_cleanup_stream_id)
                    || connection
                        .quic
                        .is_stream_receive_active(untracked_cleanup_stream_id)
                {
                    return Err(
                        "untracked cleanup retry did not terminalize and release its stream"
                            .into(),
                    );
                }

                // A permanent pre-mutation cleanup error must release the
                // failed request's bounded method slot instead of retaining an
                // intent that the public abandonment API can never complete.
                let permanent_cleanup_stream_id = connection
                    .quic
                    .open_bidi_stream()
                    .map_err(|error| error.to_string())?;
                connection.request_methods.insert(
                    permanent_cleanup_stream_id,
                    "PATCH".to_string(),
                );
                let unrelated_methods = connection.request_methods.clone();
                let unrelated_pushes = connection.outbound_push_streams.clone();
                if connection
                    .finish_failed_request_transport(
                        permanent_cleanup_stream_id,
                        u64::MAX,
                        FailedRequestMethodCleanup::Tracked,
                    )
                    .is_some()
                {
                    return Err("permanent cleanup refusal replaced the primary error".into());
                }
                let mut expected_methods = unrelated_methods;
                expected_methods.remove(&permanent_cleanup_stream_id);
                if connection.request_methods != expected_methods
                    || connection.outbound_push_streams != unrelated_pushes
                {
                    return Err(
                        "permanent cleanup refusal retained its method slot or erased unrelated bookkeeping"
                            .into(),
                    );
                }

                // Exercise the complete direct-driver selection path against
                // an actual H3Connection and QUIC transition. The test-support
                // hook constructs the defensive state that abandon_stream must
                // turn into a connection-terminal InternalError.
                let cleanup_stream_id = connection
                    .quic
                    .open_bidi_stream()
                    .map_err(|error| error.to_string())?;
                starfish_quic::unstable_test_hooks::force_connection_data_received_without_final_size(
                    &mut connection.quic,
                    cleanup_stream_id,
                )
                .map_err(|error| error.to_string())?;
                connection.request_methods = HashMap::from([
                    (cleanup_stream_id, "GET".to_string()),
                    (cleanup_stream_id + 4, "POST".to_string()),
                ]);
                connection.outbound_push_streams =
                    HashMap::from([(0, cleanup_stream_id + 2), (1, cleanup_stream_id + 6)]);
                let selected = select_terminal_cleanup_error(
                    HttpError::Parse("response decode failed".to_string()),
                    connection.finish_failed_request(
                        cleanup_stream_id,
                        error::H3_REQUEST_CANCELLED,
                    ),
                );
                if !matches!(
                    &selected,
                    HttpError::Cleanup {
                        cleanup,
                        primary,
                    } if matches!(
                        cleanup.as_ref(),
                        HttpError::Quic(QuicError::InternalInvariant { reason })
                            if reason.contains("DataRecvd without a final size")
                            && !reason.contains("response decode failed")
                    ) && matches!(
                        primary.as_ref(),
                        HttpError::Parse(reason) if reason == "response decode failed"
                    )
                ) {
                    return Err(format!(
                        "cleanup did not preserve the terminal and primary failures structurally: {selected:?}"
                    ));
                }
                if connection.quic.state() != ConnectionState::Closing {
                    return Err("cleanup invariant failure did not enter QUIC Closing state".into());
                }
                if !connection.request_methods.is_empty()
                    || !connection.outbound_push_streams.is_empty()
                {
                    return Err("terminal cleanup retained H3 bookkeeping".into());
                }

                // Once Closing, later cleanup must not masquerade as a newly
                // triggered failure or erase untracked unrelated state.
                connection.request_methods = HashMap::from([
                    (stream_id, "GET".to_string()),
                    (stream_id + 4, "POST".to_string()),
                ]);
                connection.outbound_push_streams =
                    HashMap::from([(0, stream_id + 2), (1, stream_id + 6)]);
                if connection
                    .finish_failed_request_transport(
                    stream_id,
                    error::H3_REQUEST_CANCELLED,
                    FailedRequestMethodCleanup::Tracked,
                )
                    .is_some()
                {
                    return Err("already-terminal cleanup replaced the primary error".into());
                }
                if !connection.request_methods.is_empty() {
                    return Err("tracked terminal cleanup retained request methods".into());
                }
                if !connection.outbound_push_streams.is_empty() {
                    return Err("tracked terminal cleanup retained outbound pushes".into());
                }

                connection.request_methods = HashMap::from([
                    (stream_id + 4, "GET".to_string()),
                    (stream_id + 8, "POST".to_string()),
                ]);
                connection.outbound_push_streams =
                    HashMap::from([(2, stream_id + 10), (3, stream_id + 14)]);
                if connection
                    .finish_failed_request_transport(
                    stream_id + 12,
                    error::H3_REQUEST_CANCELLED,
                    FailedRequestMethodCleanup::UntrackedInbound,
                )
                    .is_some()
                {
                    return Err("untracked cleanup replaced the primary error".into());
                }
                if connection.request_methods.len() != 2
                    || connection.outbound_push_streams.len() != 2
                {
                    return Err(
                        "untracked cleanup on an already-closing connection erased unrelated bookkeeping"
                            .into(),
                    );
                }
                Ok::<(), String>(())
            }
            .await;
            result
        });

        reactor.run();
        client.unwrap_result().unwrap();
        server.unwrap_result().unwrap();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn connection_error_still_closes_after_retryable_request_cleanup_refusal() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let client_finished = Rc::new(Cell::new(false));
        let server_client_finished = Rc::clone(&client_finished);

        let server = reactor.spawn_with_result(async move {
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let mut endpoint = QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            *server_addr_writer.borrow_mut() =
                Some(endpoint.local_addr().map_err(|error| error.to_string())?);
            ready_guard.signal();
            let handle = accept_endpoint_before(
                &mut endpoint,
                Instant::now() + test_phase_timeout(),
                "server waiting for the cleanup-refusal QUIC handshake",
            )
            .await?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !server_client_finished.get() {
                drive_endpoint_connection_before(
                    &mut endpoint,
                    handle,
                    teardown_deadline,
                    "server driving the cleanup-refusal connection close",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        let client = reactor.spawn_with_result(async move {
            let _setup_done_guard = CompletionFlagOnDrop::new(Rc::clone(&client_finished));
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| "server failed before publishing its address".to_string())?;
            let quic = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client waiting for the cleanup-refusal QUIC handshake",
            )
            .await?;
            let mut connection = H3Connection::new(quic);
            let _transport_done_guard = CompletionFlagOnDrop::new(client_finished);
            let stream_id = connection
                .quic
                .open_bidi_stream()
                .map_err(|error| error.to_string())?;
            let untracked_stream_id = connection
                .quic
                .open_bidi_stream()
                .map_err(|error| error.to_string())?;
            connection
                .request_methods
                .insert(stream_id, "GET".to_string());
            connection.outbound_push_streams.insert(7, stream_id + 2);
            starfish_quic::unstable_test_hooks::preload_connection_cancelled_receive_capacity(
                &mut connection.quic,
                0,
            );
            let cleanup_error = connection
                .finish_failed_request(stream_id, error::H3_REQUEST_CANCELLED)
                .ok_or_else(|| "retryable cleanup refusal was hidden".to_string())?;
            if !matches!(
                cleanup_error,
                HttpError::Quic(QuicError::CancelledReceiveCapacityExhausted { .. })
            ) {
                return Err(format!("unexpected cleanup refusal: {cleanup_error:?}"));
            }
            if connection.quic.state() != ConnectionState::Connected {
                return Err("cleanup refusal terminalized QUIC before the H3 error".into());
            }
            let untracked_cleanup_error = connection
                .finish_failed_request_transport(
                    untracked_stream_id,
                    error::H3_REQUEST_CANCELLED,
                    FailedRequestMethodCleanup::UntrackedInbound,
                )
                .ok_or_else(|| "untracked cleanup refusal was hidden".to_string())?;
            if !matches!(
                untracked_cleanup_error,
                HttpError::Quic(QuicError::CancelledReceiveCapacityExhausted { .. })
            ) || !connection
                .pending_untracked_request_abandons
                .contains(&untracked_stream_id)
            {
                return Err("untracked cleanup retry intent was not retained".into());
            }

            let result: Result<(), HttpError> = connection
                .finish_failed_message_read(
                    h3_connection_frame_unexpected("control frame on request stream"),
                    Some(cleanup_error),
                )
                .await;
            if !matches!(
                &result,
                Err(HttpError::Cleanup { cleanup, primary })
                    if matches!(
                        cleanup.as_ref(),
                        HttpError::Quic(QuicError::CancelledReceiveCapacityExhausted { .. })
                    ) && matches!(
                        primary.as_ref(),
                        HttpError::H3Connection { code: error::H3_FRAME_UNEXPECTED, .. }
                    )
            ) {
                return Err(format!("unexpected combined read failure: {result:?}"));
            }
            if !matches!(
                connection.quic.state(),
                ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
            ) {
                return Err(
                    "H3 connection error did not terminalize live QUIC after cleanup refusal"
                        .into(),
                );
            }
            if !connection.request_methods.is_empty() {
                return Err("terminal connection error retained request methods".into());
            }
            if !connection.outbound_push_streams.is_empty() {
                return Err("terminal connection error retained outbound pushes".into());
            }
            if !connection.pending_untracked_request_abandons.is_empty() {
                return Err("terminal connection error retained untracked cleanup intents".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        client.unwrap_result().unwrap();
        server.unwrap_result().unwrap();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn failed_push_cleanup_surfaces_the_real_transport_invariant_before_parent_cleanup() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let client_finished = Rc::new(Cell::new(false));
        let server_client_finished = Rc::clone(&client_finished);

        let server = reactor.spawn_with_result(async move {
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let mut endpoint = QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            *server_addr_writer.borrow_mut() =
                Some(endpoint.local_addr().map_err(|error| error.to_string())?);
            ready_guard.signal();
            let handle = accept_endpoint_before(
                &mut endpoint,
                Instant::now() + test_phase_timeout(),
                "server waiting for the push-cleanup QUIC handshake",
            )
            .await?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !server_client_finished.get() {
                if let Err(error) = drive_endpoint_connection_before(
                    &mut endpoint,
                    handle,
                    teardown_deadline,
                    "server driving the push-cleanup connection",
                )
                .await
                {
                    if server_client_finished.get() {
                        break;
                    }
                    return Err(error);
                }
            }
            Ok::<(), String>(())
        });

        let client = reactor.spawn_with_result(async move {
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| "server address was not published".to_string())?;
            let quic = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client establishing the push-cleanup QUIC connection",
            )
            .await?;
            let mut connection = super::H3Connection::new(quic);
            // Signal before the established transport is dropped, including
            // on assertion failure, so the peer drive cannot mask the cause.
            let _transport_done_guard = CompletionFlagOnDrop::new(client_finished);
            let parent_stream_id = connection
                .quic
                .open_bidi_stream()
                .map_err(|error| error.to_string())?;
            let push_stream_id = connection
                .quic
                .open_bidi_stream()
                .map_err(|error| error.to_string())?;
            starfish_quic::unstable_test_hooks::force_connection_data_received_without_final_size(
                &mut connection.quic,
                push_stream_id,
            )
            .map_err(|error| error.to_string())?;
            connection.request_methods = HashMap::from([
                (parent_stream_id, "GET".to_string()),
                (parent_stream_id + 8, "POST".to_string()),
            ]);
            connection.outbound_push_streams =
                HashMap::from([(7, push_stream_id), (8, push_stream_id + 4)]);

            let selected = connection
                .finish_failed_push(7, push_stream_id, Some(parent_stream_id))
                .ok_or_else(|| {
                    "terminal push cleanup did not surface its QUIC failure".to_string()
                })?;
            if !matches!(
                &selected,
                HttpError::Quic(QuicError::InternalInvariant { reason })
                    if reason.contains("DataRecvd without a final size")
            ) {
                return Err(format!(
                    "unexpected failed-push cleanup result: {selected:?}"
                ));
            }
            if connection.quic.state() != ConnectionState::Closing {
                return Err("failed-push cleanup did not enter QUIC Closing state".into());
            }
            if !connection.request_methods.is_empty()
                || !connection.outbound_push_streams.is_empty()
            {
                return Err("failed-push cleanup retained terminal H3 bookkeeping".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        client.unwrap_result().unwrap();
        server.unwrap_result().unwrap();
    }

    #[test]
    fn push_stream_is_server_to_client_only() {
        assert!(!received_push_stream_before_role(Some(ConnectionRole::Client)).unwrap());
        assert!(received_push_stream_before_role(None).unwrap());
        assert_h3_connection_error(
            received_push_stream_before_role(Some(ConnectionRole::Server)).unwrap_err(),
            error::H3_STREAM_CREATION_ERROR,
            "client opened",
        );
    }

    #[test]
    fn control_stream_state_buffers_partial_settings() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded)
            .map_err(HttpError::Quic)
            .unwrap();
        H3Frame::Settings(vec![H3Setting { id: 0x01, value: 0 }])
            .encode(&mut encoded)
            .unwrap();

        state.ingest(&encoded[..2], false).unwrap();
        assert!(state.ingest_control_frames(false).unwrap().is_empty());

        state.ingest(&encoded[2..4], false).unwrap();
        assert!(state.ingest_control_frames(false).unwrap().is_empty());

        state.ingest(&encoded[4..], true).unwrap();
        let frames = state.ingest_control_frames(true).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(matches!(frames[0], H3Frame::Settings(_)));
    }

    #[test]
    fn control_stream_state_rejects_truncated_frame_at_fin() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded)
            .map_err(HttpError::Quic)
            .unwrap();
        H3Frame::Settings(vec![H3Setting { id: 0x01, value: 0 }])
            .encode(&mut encoded)
            .unwrap();

        state.ingest(&encoded[..encoded.len() - 1], true).unwrap();
        let err = state.ingest_control_frames(true).unwrap_err();
        assert_h3_connection_error(err, error::H3_FRAME_ERROR, "truncated");
    }

    #[test]
    fn control_stream_rejects_missing_settings_first() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        // Send a GOAWAY before SETTINGS
        H3Frame::GoAway(0).encode(&mut encoded).unwrap();

        state.ingest(&encoded, true).unwrap();
        let err = state.ingest_control_frames(true).unwrap_err();
        assert_h3_connection_error(err, error::H3_MISSING_SETTINGS, "first frame");
    }

    #[test]
    fn control_stream_rejects_data_frame() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        // SETTINGS first (valid)
        H3Frame::Settings(vec![]).encode(&mut encoded).unwrap();
        // Then a DATA frame (invalid on control stream)
        H3Frame::Data(b"hello".to_vec())
            .encode(&mut encoded)
            .unwrap();

        state.ingest(&encoded, true).unwrap();
        let err = state.ingest_control_frames(true).unwrap_err();
        assert_h3_connection_error(err, error::H3_FRAME_UNEXPECTED, "not allowed");
    }

    #[test]
    fn control_stream_rejects_headers_frame() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        H3Frame::Settings(vec![]).encode(&mut encoded).unwrap();
        H3Frame::Headers(vec![1, 2, 3])
            .encode(&mut encoded)
            .unwrap();

        state.ingest(&encoded, true).unwrap();
        let err = state.ingest_control_frames(true).unwrap_err();
        assert_h3_connection_error(err, error::H3_FRAME_UNEXPECTED, "not allowed");
    }

    #[test]
    fn control_stream_rejects_push_promise_frame() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        H3Frame::Settings(vec![]).encode(&mut encoded).unwrap();
        H3Frame::PushPromise {
            push_id: 0,
            headers: Vec::new(),
        }
        .encode(&mut encoded)
        .unwrap();

        state.ingest(&encoded, true).unwrap();
        let err = state.ingest_control_frames(true).unwrap_err();
        assert_h3_connection_error(err, error::H3_FRAME_UNEXPECTED, "not allowed");
    }

    #[test]
    fn control_stream_rejects_duplicate_settings() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        H3Frame::Settings(vec![]).encode(&mut encoded).unwrap();
        H3Frame::Settings(vec![]).encode(&mut encoded).unwrap();

        state.ingest(&encoded, true).unwrap();
        let err = state.ingest_control_frames(true).unwrap_err();
        assert_h3_connection_error(err, error::H3_FRAME_UNEXPECTED, "duplicate SETTINGS");
    }

    #[test]
    fn ensure_initial_headers_seen_rejects_missing_initial_headers() {
        let err = ensure_initial_headers_seen(false, "response").unwrap_err();
        match err {
            HttpError::H3Stream { code, message } => {
                assert_eq!(code, error::H3_MESSAGE_ERROR);
                assert!(message.contains("H3_MESSAGE_ERROR"));
            }
            other => panic!("expected H3 stream error, got {other:?}"),
        }
    }

    #[test]
    fn validate_incoming_push_id_rejects_exceeding_local_limit() {
        let err = validate_incoming_push_id(Some(16), 17).unwrap_err();
        assert_h3_connection_error(err, error::H3_ID_ERROR, "above advertised");
    }

    #[test]
    fn validate_incoming_push_id_rejects_unadvertised_pushes() {
        let err = validate_incoming_push_id(None, 0).unwrap_err();
        assert_h3_connection_error(err, error::H3_ID_ERROR, "before advertising");
    }

    #[test]
    fn cancel_push_must_reference_an_allowed_push_id() {
        validate_cancel_push_id(Some(3), 0).unwrap();
        validate_cancel_push_id(Some(3), 3).unwrap();
        assert!(validate_cancel_push_id(Some(3), 4).is_err());
        assert!(validate_cancel_push_id(None, 0).is_err());
    }

    #[test]
    fn cancel_push_is_client_to_server_only_after_role_selection() {
        validate_received_cancel_push_direction(Some(ConnectionRole::Server)).unwrap();
        assert_h3_connection_error(
            validate_received_cancel_push_direction(Some(ConnectionRole::Client)).unwrap_err(),
            error::H3_FRAME_UNEXPECTED,
            "server sent client-only",
        );
        assert_h3_connection_error(
            validate_received_cancel_push_direction(None).unwrap_err(),
            error::H3_ID_ERROR,
            "before any push direction",
        );
    }

    #[test]
    fn priority_update_is_client_to_server_only() {
        validate_received_priority_update_direction(None).unwrap();
        validate_received_priority_update_direction(Some(ConnectionRole::Server)).unwrap();
        assert_h3_connection_error(
            validate_received_priority_update_direction(Some(ConnectionRole::Client)).unwrap_err(),
            error::H3_FRAME_UNEXPECTED,
            "server sent client-only",
        );
    }

    #[test]
    fn goaway_validation_is_role_specific_even_when_role_is_selected_late() {
        validate_peer_goaway_id(ConnectionRole::Client, 8).unwrap();
        assert_h3_connection_error(
            validate_peer_goaway_id(ConnectionRole::Client, 7).unwrap_err(),
            error::H3_ID_ERROR,
            "not a client-initiated bidirectional stream ID",
        );

        // The same numeric value is a Push ID when received by a server.
        validate_peer_goaway_id(ConnectionRole::Server, 7).unwrap();
    }

    #[test]
    fn local_cancel_push_must_reference_an_observed_push() {
        let mut promised = HashMap::new();
        let mut seen = HashSet::new();

        assert!(validate_observed_push_id(&promised, &seen, 4).is_err());
        promised.insert(4, Vec::new());
        validate_observed_push_id(&promised, &seen, 4).unwrap();
        promised.clear();
        seen.insert(4);
        validate_observed_push_id(&promised, &seen, 4).unwrap();
    }

    #[test]
    fn outbound_push_tracking_is_bounded() {
        ensure_outbound_push_capacity(crate::h3::MAX_OUTBOUND_PUSHES - 1).unwrap();
        let error = ensure_outbound_push_capacity(crate::h3::MAX_OUTBOUND_PUSHES).unwrap_err();
        assert_h3_connection_error(error, error::H3_EXCESSIVE_LOAD, "outbound push streams");
    }

    #[test]
    fn validate_local_max_push_id_rejects_decrease() {
        let current = Some(8);
        let err = validate_local_max_push_id(current, 7).unwrap_err();
        assert_h3_connection_error(err, error::H3_ID_ERROR, "decreased");
        assert_eq!(current, Some(8));
    }

    #[test]
    fn validate_local_max_push_id_rejects_values_above_retention_capacity() {
        let error = validate_local_max_push_id(None, LOCAL_MAX_PUSH_ID + 1).unwrap_err();
        assert!(matches!(
            error,
            HttpError::LocalPolicy(message)
                if message.contains("exceeds the local retained-push limit")
        ));
        validate_local_max_push_id(None, LOCAL_MAX_PUSH_ID).unwrap();
    }

    #[test]
    fn non_control_uni_streams_clear_payload_after_type() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(QPACK_DECODER_STREAM_TYPE, &mut encoded).unwrap();
        encoded.extend_from_slice(b"ignored");

        state.ingest(&encoded, false).unwrap();
        assert_eq!(state.stream_type(), Some(QPACK_DECODER_STREAM_TYPE));
    }

    #[test]
    fn control_stream_state_rejects_excessive_buffering() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        H3Frame::Unknown {
            frame_type: 0x21,
            data: vec![0u8; MAX_CONTROL_STREAM_PENDING_BYTES + 1],
        }
        .encode(&mut encoded)
        .unwrap();

        let err = state.ingest(&encoded, false).unwrap_err();
        assert_h3_connection_error(err, error::H3_EXCESSIVE_LOAD, "buffered");
    }

    #[test]
    fn push_stream_state_parses_frames_incrementally() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(PUSH_STREAM_TYPE, &mut encoded).unwrap();
        encode_varint(7, &mut encoded).unwrap();
        H3Frame::Headers(vec![1, 2, 3])
            .encode(&mut encoded)
            .unwrap();
        H3Frame::Data(b"hello".to_vec())
            .encode(&mut encoded)
            .unwrap();

        state.ingest(&encoded, false).unwrap();
        assert_eq!(state.ingest_push_id(false).unwrap(), Some(7));
        state.ingest_push_frames(false).unwrap();

        assert!(state.pending.is_empty());
        assert_eq!(state.push_header_blocks, vec![vec![1, 2, 3]]);
        assert_eq!(state.push_body, b"hello");
    }

    #[test]
    fn pushed_response_requires_a_final_header_section() {
        let error =
            final_push_response_headers(vec![vec![(":status".into(), "103".into())]]).unwrap_err();
        assert!(
            matches!(error, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("without a final response"))
        );
    }

    #[test]
    fn pushed_response_accepts_bounded_informational_headers_before_final() {
        let sections = vec![
            vec![(":status".into(), "103".into())],
            vec![(":status".into(), "200".into())],
        ];
        let (final_headers, saw_trailers) = final_push_response_headers(sections).unwrap();
        assert_eq!(final_headers, vec![(":status".into(), "200".into())]);
        assert!(!saw_trailers);

        let excessive = (0..=MAX_INFORMATIONAL_RESPONSES)
            .map(|_| vec![(":status".into(), "103".into())])
            .chain(std::iter::once(vec![(":status".into(), "200".into())]))
            .collect();
        assert!(final_push_response_headers(excessive).is_err());
    }

    #[test]
    fn push_stream_state_rejects_excessive_body_buffering() {
        let mut state = UniStreamState::default();
        let mut setup = Vec::new();
        encode_varint(PUSH_STREAM_TYPE, &mut setup).unwrap();
        encode_varint(7, &mut setup).unwrap();
        H3Frame::Headers(vec![1, 2, 3]).encode(&mut setup).unwrap();

        state.ingest(&setup, false).unwrap();
        assert_eq!(state.ingest_push_id(false).unwrap(), Some(7));
        state.ingest_push_frames(false).unwrap();

        let chunk_len = 8 * 1024;
        let mut chunk = Vec::new();
        H3Frame::Data(vec![0u8; chunk_len])
            .encode(&mut chunk)
            .unwrap();

        for _ in 0..(MAX_PUSH_STREAM_BODY_BYTES / chunk_len) {
            state.ingest(&chunk, false).unwrap();
            state.ingest_push_frames(false).unwrap();
        }

        let mut overflow = Vec::new();
        H3Frame::Data(vec![0u8; 1]).encode(&mut overflow).unwrap();
        state.ingest(&overflow, false).unwrap();
        let err = state.ingest_push_frames(false).unwrap_err();

        assert_h3_connection_error(err, error::H3_EXCESSIVE_LOAD, "buffered");
    }

    #[test]
    fn push_stream_state_rejects_excessive_header_block_buffering() {
        let mut state = UniStreamState::default();
        let mut setup = Vec::new();
        encode_varint(PUSH_STREAM_TYPE, &mut setup).unwrap();
        encode_varint(7, &mut setup).unwrap();

        state.ingest(&setup, false).unwrap();
        assert_eq!(state.ingest_push_id(false).unwrap(), Some(7));

        let block_len = 64 * 1024;
        let mut block = Vec::new();
        H3Frame::Headers(vec![0u8; block_len])
            .encode(&mut block)
            .unwrap();

        for _ in 0..(MAX_PUSH_STREAM_HEADER_BYTES / block_len) {
            state.ingest(&block, false).unwrap();
            state.ingest_push_frames(false).unwrap();
        }

        state.ingest(&block, false).unwrap();
        let err = state.ingest_push_frames(false).unwrap_err();
        assert_h3_connection_error(err, error::H3_EXCESSIVE_LOAD, "header blocks buffered");
    }

    #[test]
    fn push_stream_trailers_share_the_header_block_byte_budget() {
        let mut state = UniStreamState::default();
        let mut setup = Vec::new();
        encode_varint(PUSH_STREAM_TYPE, &mut setup).unwrap();
        encode_varint(7, &mut setup).unwrap();

        state.ingest(&setup, false).unwrap();
        assert_eq!(state.ingest_push_id(false).unwrap(), Some(7));

        let block_len = 64 * 1024;
        let mut block = Vec::new();
        H3Frame::Headers(vec![0u8; block_len])
            .encode(&mut block)
            .unwrap();
        for _ in 0..(MAX_PUSH_STREAM_HEADER_BYTES / block_len) {
            state.ingest(&block, false).unwrap();
            state.ingest_push_frames(false).unwrap();
        }

        let mut data = Vec::new();
        H3Frame::Data(vec![0]).encode(&mut data).unwrap();
        state.ingest(&data, false).unwrap();
        state.ingest_push_frames(false).unwrap();

        let mut trailer = Vec::new();
        H3Frame::Headers(vec![0]).encode(&mut trailer).unwrap();
        state.ingest(&trailer, false).unwrap();
        let err = state.ingest_push_frames(false).unwrap_err();
        assert_h3_connection_error(err, error::H3_EXCESSIVE_LOAD, "header blocks buffered");
    }

    #[test]
    fn validate_settings_rejects_duplicate_ids() {
        let result = validate_settings(&[
            H3Setting {
                id: 0x01,
                value: 100,
            },
            H3Setting {
                id: 0x01,
                value: 200,
            },
        ]);
        assert!(result.is_err());
        assert_h3_connection_error(
            result.unwrap_err(),
            error::H3_SETTINGS_ERROR,
            "duplicate setting",
        );
    }

    #[test]
    fn validate_settings_rejects_reserved_ids() {
        let result = validate_settings(&[H3Setting { id: 0x02, value: 1 }]);
        assert!(result.is_err());
        assert_h3_connection_error(
            result.unwrap_err(),
            error::H3_SETTINGS_ERROR,
            "reserved HTTP/2",
        );
    }

    #[test]
    fn update_peer_max_push_id_requires_advertisement_and_rejects_decrease() {
        let mut current = None;
        update_peer_max_push_id(&mut current, 0).unwrap();
        assert_eq!(current, Some(0));
        update_peer_max_push_id(&mut current, 0).unwrap();
        let mut current = Some(4);
        let err = update_peer_max_push_id(&mut current, 3).unwrap_err();
        assert_h3_connection_error(err, error::H3_ID_ERROR, "reduced MAX_PUSH_ID");
    }

    #[test]
    fn validate_settings_accepts_unique_ids() {
        let result = validate_settings(&[
            H3Setting {
                id: 0x01,
                value: 100,
            },
            H3Setting {
                id: 0x06,
                value: 200,
            },
        ]);
        assert!(result.is_ok());
    }

    #[test]
    fn push_id_limit_is_inclusive() {
        assert!(!push_id_within_limit(0, None));
        assert!(push_id_within_limit(0, Some(0)));
        assert!(push_id_within_limit(16, Some(16)));
        assert!(!push_id_within_limit(17, Some(16)));
    }

    #[test]
    fn completed_push_waits_for_out_of_order_promise() {
        let mut promised = HashMap::new();
        let mut pending = HashMap::new();
        let mut ready = VecDeque::new();
        let mut seen = HashSet::new();
        let push = H3Push {
            push_id: 7,
            request_headers: Vec::new(),
            response_headers: vec![(":status".into(), "200".into())],
            body: b"pushed".to_vec(),
        };

        queue_completed_push(&mut promised, &mut pending, &mut ready, &mut seen, push).unwrap();
        assert!(ready.is_empty());
        assert!(pending.contains_key(&7));

        associate_promised_push(
            &mut promised,
            &mut pending,
            &mut ready,
            &seen,
            7,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/asset".into()),
            ],
        )
        .unwrap();

        assert!(pending.is_empty());
        assert_eq!(ready.front().unwrap().request_headers[0].1, "GET");
    }

    #[test]
    fn late_head_promise_revalidates_push_body_semantics() {
        let mut promised = HashMap::new();
        let mut pending = HashMap::new();
        let mut ready = VecDeque::new();
        let mut seen = HashSet::new();
        queue_completed_push(
            &mut promised,
            &mut pending,
            &mut ready,
            &mut seen,
            H3Push {
                push_id: 8,
                request_headers: Vec::new(),
                response_headers: vec![(":status".into(), "200".into())],
                body: b"illegal HEAD body".to_vec(),
            },
        )
        .unwrap();

        let error = associate_promised_push(
            &mut promised,
            &mut pending,
            &mut ready,
            &seen,
            8,
            vec![
                (":method".into(), "HEAD".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/asset".into()),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(error, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("DATA is forbidden"))
        );
        assert!(ready.is_empty());
    }

    #[test]
    fn cancelled_push_accepts_matching_late_promise_only() {
        let headers = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
            (":path".into(), "/".into()),
        ];
        let mut promised = HashMap::from([(4, headers)]);
        store_cancelled_push_promise(
            &mut promised,
            4,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/".into()),
            ],
        )
        .unwrap();

        let error = store_cancelled_push_promise(
            &mut promised,
            4,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/different".into()),
            ],
        )
        .unwrap_err();
        assert_h3_connection_error(error, error::H3_GENERAL_PROTOCOL_ERROR, "does not match");
    }

    #[test]
    fn local_cancel_push_discards_pending_and_ready_delivery_state() {
        let pending_push = H3Push {
            push_id: 4,
            request_headers: Vec::new(),
            response_headers: vec![(":status".into(), "200".into())],
            body: Vec::new(),
        };
        let ready_push = H3Push {
            push_id: 4,
            request_headers: vec![(":method".into(), "GET".into())],
            response_headers: vec![(":status".into(), "200".into())],
            body: Vec::new(),
        };
        let mut pending = HashMap::from([(4, pending_push)]);
        let mut ready = VecDeque::from([ready_push]);
        let mut cancelled = HashSet::new();

        cancel_incoming_push_state(&mut pending, &mut ready, &mut cancelled, 4);

        assert!(pending.is_empty());
        assert!(ready.is_empty());
        assert!(cancelled.contains(&4));
    }

    #[test]
    fn repeated_push_promise_accepts_identical_fields_and_rejects_mismatch() {
        let original = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
            (":path".into(), "/first".into()),
        ];
        let mut promised = HashMap::from([(3, original.clone())]);
        associate_promised_push(
            &mut promised,
            &mut HashMap::new(),
            &mut VecDeque::new(),
            &HashSet::new(),
            3,
            original.clone(),
        )
        .unwrap();

        let error = associate_promised_push(
            &mut promised,
            &mut HashMap::new(),
            &mut VecDeque::new(),
            &HashSet::new(),
            3,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/replacement".into()),
            ],
        )
        .unwrap_err();

        assert_h3_connection_error(error, error::H3_GENERAL_PROTOCOL_ERROR, "does not match");
        assert_eq!(promised[&3], original);
    }

    #[test]
    fn repeated_push_promise_remains_valid_after_application_dequeue() {
        let headers = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
            (":path".into(), "/delivered".into()),
        ];
        let mut promised = HashMap::new();
        let mut pending = HashMap::from([(
            6,
            H3Push {
                push_id: 6,
                request_headers: Vec::new(),
                response_headers: vec![(":status".into(), "200".into())],
                body: Vec::new(),
            },
        )]);
        let mut ready = VecDeque::new();
        let seen = HashSet::from([6]);

        associate_promised_push(
            &mut promised,
            &mut pending,
            &mut ready,
            &seen,
            6,
            headers.clone(),
        )
        .unwrap();
        assert_eq!(accept_ready_push(&mut ready).unwrap().push_id, 6);
        assert_eq!(promised[&6], headers);

        associate_promised_push(&mut promised, &mut pending, &mut ready, &seen, 6, headers)
            .unwrap();
    }

    #[test]
    fn completed_pushes_waiting_for_promises_have_an_independent_cap() {
        let mut promised = HashMap::new();
        let mut pending = HashMap::new();
        let mut ready = VecDeque::new();
        let mut seen = HashSet::new();
        for push_id in 0..MAX_PENDING_PUSHES as u64 {
            queue_completed_push(
                &mut promised,
                &mut pending,
                &mut ready,
                &mut seen,
                H3Push {
                    push_id,
                    request_headers: Vec::new(),
                    response_headers: vec![(":status".into(), "200".into())],
                    body: Vec::new(),
                },
            )
            .unwrap();
        }
        let error = queue_completed_push(
            &mut promised,
            &mut pending,
            &mut ready,
            &mut seen,
            H3Push {
                push_id: u64::MAX,
                request_headers: Vec::new(),
                response_headers: vec![(":status".into(), "200".into())],
                body: Vec::new(),
            },
        )
        .unwrap_err();
        assert_h3_connection_error(error, error::H3_EXCESSIVE_LOAD, "completed pushes");
    }

    #[test]
    fn promised_pushes_waiting_for_streams_have_an_independent_cap() {
        let mut promised = HashMap::new();
        let mut pending = HashMap::new();
        let mut ready = VecDeque::new();
        let seen = HashSet::new();
        for push_id in 0..MAX_PROMISED_PUSHES as u64 {
            associate_promised_push(
                &mut promised,
                &mut pending,
                &mut ready,
                &seen,
                push_id,
                vec![
                    (":method".into(), "GET".into()),
                    (":scheme".into(), "https".into()),
                    (":authority".into(), "example.com".into()),
                    (":path".into(), format!("/asset/{push_id}").into()),
                ],
            )
            .unwrap();
        }

        let error = associate_promised_push(
            &mut promised,
            &mut pending,
            &mut ready,
            &seen,
            u64::MAX,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/overflow".into()),
            ],
        )
        .unwrap_err();

        assert_h3_connection_error(error, error::H3_EXCESSIVE_LOAD, "PUSH_PROMISE");
    }

    #[test]
    fn delivered_push_stream_id_cannot_be_reused() {
        let request_headers = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
            (":path".into(), "/asset".into()),
        ];
        let push = || H3Push {
            push_id: 5,
            request_headers: Vec::new(),
            response_headers: vec![(":status".into(), "200".into())],
            body: Vec::new(),
        };
        let mut promised = HashMap::from([(5, request_headers)]);
        let mut pending = HashMap::new();
        let mut ready = VecDeque::new();
        let mut seen = HashSet::new();

        queue_completed_push(&mut promised, &mut pending, &mut ready, &mut seen, push()).unwrap();
        assert!(ready.pop_front().is_some());

        let error =
            queue_completed_push(&mut promised, &mut pending, &mut ready, &mut seen, push())
                .unwrap_err();
        assert_h3_connection_error(error, error::H3_ID_ERROR, "duplicate push stream ID");
    }

    #[test]
    fn completed_push_rejects_content_length_that_disagrees_with_data() {
        let push = H3Push {
            push_id: 1,
            request_headers: vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/asset".into()),
            ],
            response_headers: vec![
                (":status".into(), "200".into()),
                ("content-length".into(), "4".into()),
            ],
            body: b"abc".to_vec(),
        };

        assert!(matches!(
            validate_completed_push(&push),
            Err(HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message }) if message.contains("does not match")
        ));
    }
}
