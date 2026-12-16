//! QUIC connection (RFC 9000).
//!
//! Standalone receives rearm overdue internal timers with a short backoff
//! so an unadvanced timer cannot starve socket input or other reactor tasks.
//! Idle and ACK timers use the socket receive time for authenticated packets,
//! including all packets coalesced in a single datagram.
//! Pacing and UDP submission honor the caller's clock and the earliest
//! applicable idle, closing, path validation or background flush cutoff.
//! A committed datagram uses its submission time for idle and loss accounting.
//! If only an internal cutoff expires, ACK and loss recovery still own
//! the uncertain send while the connection and caller budget remain live.
//!
//! Path MTU discovery accounts for the active IP header when bounding UDP probes.
//! On Windows each newly bound QUIC socket requests 256 KiB of receive
//! capacity if the system default is smaller. Clones share the same queue.
//! `STARFISH_QUIC_TRACE` reports a capped grant or socket option error.
//! A UDP submission receipt transfers the original packet to ACK/loss accounting.
//! A definitive local refusal restores unsent frames. A data-carrying PTO probe
//! can duplicate a tracked range; loss requeues it once the last copy leaves flight.
//! [`QuicConnection::abandon_stream_receive`] stops only the receive half and
//! preserves queued send data and FIN. [`QuicConnection::has_pending_stream_data`]
//! lets an owner check for queued frames independently of outstanding ACKs.
//!
//! [`QuicConnection`] manages the full lifecycle of a QUIC connection:
//! handshake, packet I/O, stream management, flow control, and loss recovery.
//! It wraps a `UdpSocket` and integrates with rustls for TLS 1.3.
//!
//! Received frames pass through an exhaustive RFC 9000 Table 3 packet-type
//! policy. Handshake CRYPTO reassembly and per-peer-address path state are
//! bounded, with deterministic conservative eviction for inactive paths.
//! Connection-ID limits are retained from local transport parameters, and a
//! server confirms the RFC 9001 handshake only after rustls reports TLS
//! completion with 1-RTT keys available. Application stream cancellation
//! terminalizes both local directions and queues `STOP_SENDING` plus
//! `RESET_STREAM` for the next flush, suppresses obsolete stream-data
//! retransmission, and retains receive state until the peer supplies a final
//! size or the connection closes. At most 1024 locally cancelled receive sides
//! may await that peer final size at once. After a receive stream has supplied
//! and validated its final size and both halves are terminal, transport GC can
//! retire it. RFC 9000 permits the endpoint to ignore later STREAM and
//! RESET_STREAM frames for that closed ID. A bounded notification history keeps
//! unobserved reset/cancellation errors deliverable without imposing a lifetime
//! stream limit on otherwise healthy long-lived connections.
//! Post-cancel bytes still count against both enforced receive limits and earn
//! connection-level `MAX_DATA` credit so unrelated streams keep progressing,
//! but never trigger per-stream `MAX_STREAM_DATA` growth.
//! STREAM reassembly keeps at most 1,024 disjoint runs per stream and
//! 16,384 per connection. Joining runs needs no additional slot.
//! Reads and deliberate discards release receive credit. Pending credit alone
//! wakes the send path before polling for more data from a blocked peer.
//! [Initial receive windows](QuicConnection::initial_receive_windows) let an
//! application check local capacity before starting its control streams.
//! Clients check early reservations against final peer limits before replay.
//! Accepting early data with insufficient credit is a peer protocol violation.
//! Initial stream gaps count transport drive time.
//! Whole-buffer sends use a finite default deadline, check it before mutation,
//! back off boundedly while credit is stalled, and expose an explicit timeout
//! variant. [`QuicConnection::stream_send_all_with_progress`] also publishes
//! the accepted prefix before each suspension for cancellation cleanup.
//! A local receive cancellation is surfaced once as a typed
//! [`QuicError::StreamCancelled`] before later reads report no data; transport
//! retirement moves a still-pending notification into a bounded recent-error
//! history instead of pinning live stream state. Explicit stream abandonment
//! preserves final-size accounting but suppresses notifications that the
//! higher layer has permanently discarded. Once a later FIN or peer reset
//! supplies the final size, the already-`ResetRead` receive side becomes
//! collectable without consuming notification history. Defensive handling also
//! terminalizes an internally inconsistent discarded `ResetRecvd` state. Public
//! read-only stream inspection uses [`StreamReceiveSnapshot`] instead of
//! exposing those mutable transport fields.
//! Deadline-bounded close variants keep pacing and socket readiness inside the
//! caller's budget.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use rustls::quic;
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use starfish_reactor::cooperative_io::udp_socket::{
    is_io_cancelled_by_kernel, is_udp_datagram_too_large, UdpEcnCodepoint, UdpSocket,
};
use starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep_until_interruptible;

use crate::crypto::aead;
use crate::crypto::header_protection;
use crate::crypto::keys::{self, PacketKeys};
use crate::deadline::{
    allow_receive_after_maintenance, next_expired_internal_rearm_delay, pacing_wake,
    requested_deadline_timeout, ReceiveWait, ReceivedDatagram, RequestedDeadline, SendDeadline,
    EXPIRED_INTERNAL_DEADLINE_REARM_DELAY, MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
};
use crate::error::{QuicError, TransportErrorCode};
use crate::frame::ack::{AckFrame, AckRange, EcnCounts};
use crate::frame::crypto::CryptoFrame;
use crate::frame::stream::StreamFrame;
use crate::frame::{self, Frame};
use crate::packet::header::{LongPacketType, PacketHeader, PacketNumberSpace};
use crate::packet::retry;
use crate::packet::{self, ConnectionId};
use crate::recovery::congestion::CongestionController;
use crate::recovery::cubic::Cubic;
use crate::recovery::loss_detection::{LossDetection, RttEstimator, SentPacket};
use crate::stream_send::{stream_send_all_with_timeout, StreamSendDriver};
use crate::transport::connection_id::ConnectionIdManager;
use crate::transport::flow_control::ConnectionFlowControl;
use crate::transport::stream_manager::{
    ConsumedReceiveNotification, InitialGapTimer, InitialStreamGap, ReceiveRetirementOutcome,
    RecvState, RetiredReceiveNotification, SendState, Side, StreamId, StreamManager, StreamState,
    MAX_CANCELLED_RECV_STREAMS,
};

/// QUIC connection state (RFC 9000 §Appendix A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// Sending/receiving Initial packets.
    Initial,
    /// Exchanging Handshake packets.
    Handshake,
    /// Handshake complete, exchanging application data.
    Connected,
    /// Sent CONNECTION_CLOSE, waiting for the closing period to expire.
    Closing,
    /// Received CONNECTION_CLOSE, draining period.
    Draining,
    /// Connection fully closed.
    Closed,
}

/// Public, read-only view of the RFC 9000 receive-side stream state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamReceiveState {
    /// Ready to receive stream data.
    Receiving,
    /// A final size is known but not all data has been received.
    SizeKnown,
    /// All data through the final size has been received.
    DataReceived,
    /// A peer reset is waiting for its one-shot notification to be consumed.
    ResetReceived,
    /// All data was received and then either read or discarded.
    ///
    /// Use [`StreamReceiveSnapshot::ended_abnormally`] to distinguish a clean
    /// FIN from local cancellation/abandonment that discarded unread data.
    DataRead,
    /// The receive side ended through reset or local cancellation.
    ResetRead,
}

impl From<RecvState> for StreamReceiveState {
    fn from(state: RecvState) -> Self {
        match state {
            RecvState::Recv => Self::Receiving,
            RecvState::SizeKnown => Self::SizeKnown,
            RecvState::DataRecvd => Self::DataReceived,
            RecvState::ResetRecvd => Self::ResetReceived,
            RecvState::DataRead => Self::DataRead,
            RecvState::ResetRead => Self::ResetRead,
        }
    }
}

/// Read-only receive-side details for one live QUIC stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamReceiveSnapshot {
    /// Position of the next contiguous read.
    read_offset: u64,
    /// Current receive state, or `None` for a send-only stream.
    state: Option<StreamReceiveState>,
    /// Peer reset code that remains observable exactly once.
    pending_peer_reset_error_code: Option<u64>,
    /// Local cancellation code that remains observable exactly once.
    pending_local_cancel_error_code: Option<u64>,
    /// Whether current and future receive notifications were suppressed.
    notifications_discarded: bool,
    /// Whether the receive side ended through reset or cancellation.
    ended_abnormally: bool,
}

impl StreamReceiveSnapshot {
    /// Offset of the next byte to read, excluding any buffered, unread data.
    /// This lets a protocol parser check whether another reader intervened.
    pub const fn read_offset(&self) -> u64 {
        self.read_offset
    }

    /// Current receive state, or `None` for a send-only stream.
    pub const fn state(&self) -> Option<StreamReceiveState> {
        self.state
    }

    /// Peer reset code that remains observable exactly once.
    pub const fn pending_peer_reset_error_code(&self) -> Option<u64> {
        self.pending_peer_reset_error_code
    }

    /// Local cancellation code that remains observable exactly once.
    pub const fn pending_local_cancel_error_code(&self) -> Option<u64> {
        self.pending_local_cancel_error_code
    }

    /// Whether current and future receive notifications were suppressed.
    pub const fn notifications_discarded(&self) -> bool {
        self.notifications_discarded
    }

    /// Whether the receive side ended through reset or cancellation.
    pub const fn ended_abnormally(&self) -> bool {
        self.ended_abnormally
    }
}

/// Transport-derived receive outcome used by the async stream adapter after
/// the ordinary read path reports a notification-free terminal sentinel.
///
/// This deliberately remains crate-private: the public low-level contract is
/// expressed by [`QuicConnection::stream_recv`] and
/// [`QuicConnection::is_stream_receive_active`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamReceiveOutcome {
    /// The receive half can still produce data or a one-shot notification.
    Active,
    /// A clean FIN was consumed and the live receive state is `DataRead`.
    CleanEof,
    /// The live receive state ended through reset or local cancellation.
    Reset,
    /// Transport GC removed a receive stream after its bounded clean or
    /// abnormal outcome entry aged out. This conservative fallback avoids
    /// guessing whether retirement followed FIN or reset.
    Retired,
    /// The ID is unknown or has no receive half.
    Unavailable,
}

/// Default initial flow control window.
pub(crate) const DEFAULT_INITIAL_MAX_STREAM_DATA: u64 = 256 * 1024;
pub(crate) const DEFAULT_INITIAL_MAX_STREAMS_BIDI: u64 = 100;
pub(crate) const DEFAULT_INITIAL_MAX_STREAMS_UNI: u64 = 100;
// Budget one receive window for every default bidi slot in both directions
// and every peer uni slot. Unread payloads cannot spend a sibling's share
// at this concurrency. The credit does not preallocate receive buffers.
pub(crate) const DEFAULT_RECEIVE_SLOTS: u64 =
    2 * DEFAULT_INITIAL_MAX_STREAMS_BIDI + DEFAULT_INITIAL_MAX_STREAMS_UNI;
pub(crate) const DEFAULT_INITIAL_MAX_DATA: u64 =
    DEFAULT_INITIAL_MAX_STREAM_DATA * DEFAULT_RECEIVE_SLOTS;

// A burst can fill a 64 KiB Windows queue before the next receive. Keep
// this request independent of peer count and advertised stream credit.
#[cfg(any(windows, test))]
pub(crate) const WINDOWS_UDP_RECV_BUFFER_BYTES: usize = 256 * 1024;

fn trace_output() -> Option<std::io::Stderr> {
    std::env::var_os("STARFISH_QUIC_TRACE").map(|_| std::io::stderr())
}

fn write_trace(mut output: impl std::io::Write, message: impl std::fmt::Display) {
    // Trace output failures must never interrupt transport operations.
    let _ = writeln!(output, "starfish-quic: {message}");
}

#[cfg(any(windows, test))]
async fn bind_windows_udp_socket<W: std::io::Write>(
    addr: SocketAddr,
    request: impl FnOnce(&UdpSocket, usize) -> std::io::Result<usize>,
    trace: impl FnOnce() -> Option<W>,
) -> std::io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr).await?;
    let target = WINDOWS_UDP_RECV_BUFFER_BYTES;
    let report = |message: std::fmt::Arguments<'_>| {
        if let Some(output) = trace() {
            write_trace(output, message);
        }
    };
    match request(&socket, target) {
        Ok(granted) if granted >= target => {}
        Ok(granted) => report(format_args!(
            "SO_RCVBUF requested={target} granted={granted}"
        )),
        Err(error) => report(format_args!("SO_RCVBUF requested={target} error={error}")),
    }
    Ok(socket)
}

/// Validate advertised credit before binding the socket shared by its users.
pub(crate) async fn bind_udp_socket(
    addr: SocketAddr,
    connection: u64,
    stream: u64,
) -> Result<UdpSocket, QuicError> {
    // A zero window cannot be reopened by reads, since no bytes can arrive.
    for (name, value) in [
        ("initial_max_data", connection),
        ("initial_max_stream_data", stream),
    ] {
        if !(1..=packet::MAX_VARINT).contains(&value) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{name} must be a positive QUIC variable-length integer"),
            )
            .into());
        }
    }
    #[cfg(windows)]
    let socket =
        bind_windows_udp_socket(addr, UdpSocket::ensure_recv_buffer_size, trace_output).await?;
    #[cfg(not(windows))]
    let socket = UdpSocket::bind(addr).await?;
    Ok(socket)
}

/// Default deadline used by the convenience whole-buffer stream send API.
pub const DEFAULT_STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(30);

struct ConnectionStreamSendDriver<'a> {
    connection: &'a mut QuicConnection,
    stream_id: StreamId,
    accepted: &'a mut usize,
}

impl StreamSendDriver for ConnectionStreamSendDriver<'_> {
    fn send_chunk(&mut self, data: &[u8], fin: bool) -> Result<usize, QuicError> {
        let n = self.connection.stream_send(self.stream_id, data, fin)?;
        *self.accepted += n;
        Ok(n)
    }

    async fn flush_send(&mut self, deadline: Option<RequestedDeadline>) -> Result<(), QuicError> {
        self.connection.flush_before(deadline.into()).await
    }

    async fn drive_send(&mut self, deadline: Option<RequestedDeadline>) -> Result<bool, QuicError> {
        let before = self.connection.last_receive_time();
        self.connection.poll_before(deadline).await?;
        Ok(self.connection.last_receive_time() > before)
    }
}

/// Default idle timeout in milliseconds (RFC 9000 §10.1).
pub(crate) const DEFAULT_IDLE_TIMEOUT_MS: u64 = 30_000; // 30 seconds

/// PING keep-alive is sent when this fraction of the idle timeout has elapsed.
const KEEP_ALIVE_FRACTION: u32 = 2; // send at 1/2 of idle timeout

/// Maximum UDP datagram size.
pub(crate) const MAX_DATAGRAM_SIZE: usize = 1472;
/// Maximum UDP payload size we can receive and advertise locally.
pub(crate) const MAX_LOCAL_UDP_PAYLOAD_SIZE: usize = packet::DEFAULT_MAX_UDP_PAYLOAD_SIZE as usize;

/// Conservative estimate of QUIC packet overhead (header + PN + AEAD tag).
/// Initial: ~50B, Handshake: ~45B, 1-RTT: ~25B. Use worst case + margin.
const PACKET_OVERHEAD: usize = 100;

/// Default ACK delay exponent (RFC 9000 §18.2).
const DEFAULT_ACK_DELAY_EXPONENT: u32 = 3;
/// Default active connection ID limit (RFC 9000 §18.2).
const DEFAULT_ACTIVE_CONNECTION_ID_LIMIT: u64 = 2;
const MAX_STREAMS_LIMIT: u64 = 1 << 60;
const MAX_TRACKED_RECV_PN_RANGES: usize = 32;
/// Maximum out-of-order CRYPTO data retained per packet-number space.
///
/// This exceeds [`MAX_LOCAL_UDP_PAYLOAD_SIZE`]. Because a CRYPTO frame cannot
/// span packets, even an in-order frame is necessarily smaller than this
/// window on the wire; the range check in `process_crypto_data` therefore
/// bounds reassembly distance without rejecting contiguous input.
const MAX_CRYPTO_REASSEMBLY_BYTES: usize = 64 * 1024;
const _: () = assert!(MAX_CRYPTO_REASSEMBLY_BYTES > MAX_LOCAL_UDP_PAYLOAD_SIZE);
/// Bound BTreeMap node overhead from many tiny out-of-order CRYPTO frames.
const MAX_CRYPTO_REASSEMBLY_CHUNKS: usize = 1024;
/// Stateless reset token size (RFC 9000 §10.3).
pub(crate) const STATELESS_RESET_TOKEN_LEN: usize = 16;
/// Minimum valid stateless reset datagram length.
const MIN_STATELESS_RESET_LEN: usize = 1 + 4 + STATELESS_RESET_TOKEN_LEN;
/// Rotate keys slightly before the AEAD confidentiality limit is reached.
const KEY_UPDATE_SAFETY_MARGIN: u64 = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingPeerPathValidation {
    peer_addr: SocketAddr,
    challenge_data: [u8; 8],
    expires_at: Instant,
    kind: PathValidationKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathValidationKind {
    ObservedPeerMigration,
    PreferredAddress(PreferredPeerAddress),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreferredPeerAddress {
    peer_addr: SocketAddr,
    connection_id: ConnectionId,
    stateless_reset_token: [u8; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PeerPathState {
    bytes_received: usize,
    bytes_sent: usize,
    validated: bool,
    last_activity: u64,
}

/// Maximum server-side address-validation states retained per connection.
const MAX_TRACKED_PEER_PATHS: usize = 8;

struct PendingRemoteKeyUpdate {
    key_phase: bool,
    remote: Box<dyn quic::PacketKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PathMtuProbe {
    pn: u64,
    size: usize,
    sent_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PathMtuState {
    peer_max_udp_payload_size: usize,
    /// Starts at the IP family UDP payload cap and is only narrowed while
    /// this path remains active. Validated migration replaces the whole state.
    probe_upper_bound: usize,
    in_flight_probe: Option<PathMtuProbe>,
    next_probe_at: Option<Instant>,
}

impl PathMtuState {
    fn new(peer_addr: SocketAddr) -> Self {
        // IPv4 total length includes the minimum 20-byte IP header and the
        // 8-byte UDP header. IPv6 payload length excludes the base IP header.
        // A dual-stack socket still uses IPv4 for mapped addresses.
        let probe_upper_bound = if peer_addr.ip().to_canonical().is_ipv4() {
            MAX_LOCAL_UDP_PAYLOAD_SIZE.min(u16::MAX as usize - 20 - 8)
        } else {
            MAX_LOCAL_UDP_PAYLOAD_SIZE
        };
        Self {
            peer_max_udp_payload_size: MAX_DATAGRAM_SIZE,
            probe_upper_bound,
            in_flight_probe: None,
            next_probe_at: None,
        }
    }

    fn search_limit(&self) -> usize {
        self.peer_max_udp_payload_size.min(self.probe_upper_bound)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PacketSendKind {
    Regular,
    UntrackedFrames,
    PtoProbe,
}

/// Identity shared by exact copies across transmissions in a packet-number space.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ProbeRange {
    Crypto(u64, usize),
    Stream(StreamId, u64, usize, bool),
}

impl ProbeRange {
    fn of(frame: &Frame) -> Option<Self> {
        match frame {
            Frame::Crypto(f) => Some(Self::Crypto(f.offset, f.data.len())),
            Frame::Stream(f) => Some(Self::Stream(f.stream_id, f.offset, f.data.len(), f.fin)),
            _ => None,
        }
    }
}

enum ProbeSource {
    Queued {
        index: usize,
        range: ProbeRange,
        tail: Option<Frame>,
    },
    InFlight(u64, ProbeRange),
    Ping,
}

struct BuiltPacket {
    space: PacketNumberSpace,
    pn: u64,
    frames: Vec<Frame>,
    bytes: Vec<u8>,
    ack_eliciting: bool,
    track_retransmission: bool,
    congestion_controlled: bool,
    app_kind: Option<ApplicationPacketKind>,
}

// A flush can suspend with one datagram in the socket/pacer and more work
// already removed from the connection queues. Each guard owns one of those
// disjoint sets. Cancellation drops the in-progress datagram guard first.
struct FlushAssembly<'a> {
    conn: &'a mut QuicConnection,
    space: PacketNumberSpace,
    remaining: VecDeque<Frame>,
    coalesced: Vec<BuiltPacket>,
    following: Option<BuiltPacket>,
}

impl Drop for FlushAssembly<'_> {
    fn drop(&mut self) {
        if self.conn.state == ConnectionState::Closed {
            return;
        }
        // generate_acks cleared ack_needed for all spaces. If this flush
        // stopped early, ACKs in later spaces never entered the assembly
        // guards below. Rearm them from the current receive ranges so the
        // next flush sends one fresh ACK, including any newly arrived data.
        // Even an application ACK had to be due to enter this queue. Its
        // generation reset the packet count, so preserve urgency explicitly.
        if self.space != PacketNumberSpace::ApplicationData {
            self.conn.pending_frames.retain(|(space, frame)| {
                let idx = *space as usize;
                if idx > self.space as usize && matches!(frame, Frame::Ack(_)) {
                    self.conn.ack_needed[idx] = true;
                    self.conn.ack_immediate[idx] = true;
                    return false;
                }
                true
            });
        }
        for packet in self.coalesced.drain(..).chain(self.following.take()) {
            self.conn.restore_locally_unsent_frames(
                packet.space,
                Some(packet),
                &mut VecDeque::new(),
            );
        }
        self.conn
            .restore_locally_unsent_frames(self.space, None, &mut self.remaining);
    }
}

struct SubmittedDatagram {
    at: Instant,
    bytes: usize,
    ecn: Option<UdpEcnCodepoint>,
    ack_only: bool,
}

struct DatagramSend<'a> {
    conn: &'a mut QuicConnection,
    peer: SocketAddr,
    packets: Vec<BuiltPacket>,
    origin: DatagramOrigin,
    bytes: usize,
    ecn: Option<UdpEcnCodepoint>,
    ack_only: bool,
}

impl Drop for DatagramSend<'_> {
    fn drop(&mut self) {
        // Once submission is possible an ACK can refer to the original packet
        // number. Let ACK/loss recovery own its frames, even if the completion
        // was cancelled. Only a definite local refusal restores unsent work.
        if let Some(&at) = self.conn.udp_submission.get() {
            let submitted = SubmittedDatagram {
                at,
                bytes: self.bytes,
                ecn: self.ecn,
                ack_only: self.ack_only,
            };
            self.conn.record_submitted_datagram(
                self.peer,
                std::mem::take(&mut self.packets),
                std::mem::replace(&mut self.origin, DatagramOrigin::Pending),
                submitted,
            );
            return;
        }
        if self.conn.state == ConnectionState::Closed {
            return;
        }
        for packet in self.packets.drain(..).rev() {
            for frame in packet.frames.into_iter().rev() {
                self.conn
                    .restore_unsent_frame(self.peer, packet.space, frame, &self.origin, true);
            }
        }
    }
}

/// Charge a successful datagram send at the path's current window/RTT rate.
fn next_pacing_deadline(
    previous: Option<Instant>,
    sent: Instant,
    size: usize,
    window: usize,
    rtt: Duration,
    credit_bytes: usize,
) -> Instant {
    let window = window.max(size) as f64;
    let spacing = rtt
        .mul_f64(size as f64 / window)
        .max(Duration::from_micros(1));
    // A coarse timer can wake several packet intervals late. Keep that elapsed
    // time on the pacing clock, but cap idle credit so it cannot fund an
    // arbitrarily large burst. A validation path uses zero credit.
    let credit = rtt.mul_f64(credit_bytes as f64 / window);
    let earliest = sent.checked_sub(credit).unwrap_or(sent);
    previous.unwrap_or(sent).clamp(earliest, sent) + spacing
}

enum UdpSendBehavior {
    Socket,
    #[cfg(test)]
    ReturnError(std::io::Error),
    #[cfg(test)]
    HoldCompletion(std::rc::Rc<std::cell::Cell<bool>>),
    #[cfg(test)]
    SubmissionError(std::io::Error),
    #[cfg(test)]
    TimeoutAtCutoff {
        submitted_at: Instant,
    },
}

enum DatagramOrigin {
    ConnectionClose,
    PathMtuProbe,
    PtoProbe(ProbeSource),
    /// Retry on the connection's active path.
    Pending,
    /// Restore the frame at its original position on the validation path.
    Targeted(usize),
}

struct FrameSendOptions {
    kind: PacketSendKind,
    origin: DatagramOrigin,
    deadline: SendDeadline,
}

type PeerTransportParameterCache = Arc<Mutex<HashMap<String, packet::PeerTransportParameters>>>;
type ClientTokenCache = Arc<Mutex<HashMap<String, Vec<u8>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplicationPacketKind {
    ZeroRtt,
    OneRtt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceivedPacketKind {
    Initial,
    Handshake,
    ZeroRtt,
    OneRtt,
}

/// Error produced while processing one externally routed datagram.
///
/// Endpoint routing must distinguish discardable failures that occur before
/// packet authentication from violations carried by authenticated plaintext.
/// A valid pre-authentication protocol result such as unsupported Version
/// Negotiation is still terminal for a directly driven client, so origin and
/// retry disposition are represented separately.
pub(crate) struct DatagramProcessingError {
    error: QuicError,
    authenticated: bool,
    retryable_untrusted_input: bool,
}

impl DatagramProcessingError {
    fn unauthenticated(error: QuicError) -> Self {
        Self {
            error,
            authenticated: false,
            retryable_untrusted_input: true,
        }
    }

    fn unauthenticated_terminal(error: QuicError) -> Self {
        Self {
            error,
            authenticated: false,
            retryable_untrusted_input: false,
        }
    }

    fn authenticated(error: QuicError) -> Self {
        Self {
            error,
            authenticated: true,
            retryable_untrusted_input: false,
        }
    }

    pub(crate) fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    pub(crate) fn is_retryable_untrusted_input(&self) -> bool {
        self.retryable_untrusted_input
    }

    pub(crate) fn error(&self) -> &QuicError {
        &self.error
    }

    pub(crate) fn into_error(self) -> QuicError {
        if self.retryable_untrusted_input {
            QuicError::UnauthenticatedDatagram {
                source: Box::new(self.error),
            }
        } else {
            self.error
        }
    }
}

/// A standalone driver advances its own clock. All connections on a
/// shared socket observe the same clock, advanced only by the endpoint.
#[derive(Clone, Default)]
pub(crate) struct GapClock(Rc<Cell<Duration>>);

impl GapClock {
    pub(crate) fn now(&self) -> Duration {
        self.0.get()
    }

    pub(crate) fn advance(&self, elapsed: Duration) {
        self.0.set(self.now() + elapsed);
    }
}

/// A QUIC connection.
pub struct QuicConnection {
    /// Current connection state.
    pub(crate) state: ConnectionState,
    /// Which side we are (client or server).
    pub(crate) side: Side,
    /// The UDP socket for sending and receiving packets.
    pub(crate) socket: UdpSocket,
    /// Reused for one datagram at a time while the send guard borrows the connection.
    udp_submission: Arc<OnceLock<Instant>>,
    /// Remote peer address.
    pub(crate) peer_addr: SocketAddr,
    /// TLS state (rustls QUIC-mode connection).
    pub(crate) tls: QuicTls,
    /// Packet protection keys.
    pub(crate) keys: PacketKeys,
    /// Connection ID management.
    pub(crate) cid_manager: ConnectionIdManager,
    /// Stream management.
    pub(crate) streams: StreamManager,
    /// Cumulative time driving the receive socket. Application work between
    /// calls cannot tell us how long an unread datagram waited in the OS.
    gap_clock: GapClock,
    /// Connection-level flow control.
    pub(crate) flow_control: ConnectionFlowControl,
    /// Loss detection.
    pub(crate) loss_detection: LossDetection,
    /// A due probe survives pacing, I/O failure, and insufficient path credit.
    pto_probe_pending: bool,
    /// Start of the client PTO while awaiting handshake progress without outstanding packets.
    handshake_pto_start: Instant,
    /// Congestion controller.
    pub(crate) congestion: Box<dyn CongestionController>,
    /// Next packet number for each space.
    pub(crate) next_pn: [u64; 3],
    /// Largest packet number received for each space (for decoding truncated PNs).
    pub(crate) largest_recv_pn: [u64; 3],
    /// Arrival time of the largest packet received in each space.
    largest_recv_pn_time: [Option<Instant>; 3],
    /// Whether a packet number has been received in each space yet.
    received_packets: [bool; 3],
    /// Pending frames to send.
    pub(crate) pending_frames: VecDeque<(PacketNumberSpace, Frame)>,
    /// Pending frames that must be sent to a specific path instead of `peer_addr`.
    pending_targeted_frames: VecDeque<(SocketAddr, PacketNumberSpace, Frame)>,
    /// Whether we need to send an ACK.
    pub(crate) ack_needed: [bool; 3],
    /// Number of ack-eliciting packets received since the last ACK was sent per space.
    ack_eliciting_packets_since_last_ack: [u8; 3],
    /// Whether the next ACK in a space should bypass the delay timer.
    ack_immediate: [bool; 3],
    /// Independent of stale timers on other connections. Zero until a
    /// flush ends with an ACK still due and no datagram sent.
    ack_retry_delay: Duration,
    /// Received packet numbers for generating ACKs.
    pub(crate) recv_pn_ranges: [Vec<(u64, u64)>; 3],
    /// Cumulative ECN counts for successfully received packets per space.
    recv_ecn_counts: [EcnCounts; 3],
    /// Crypto stream reassembly buffers (one per space), keyed by offset.
    pub(crate) crypto_recv_buf: [BTreeMap<u64, Vec<u8>>; 3],
    /// Next expected crypto receive offset per space.
    pub(crate) crypto_recv_offset: [u64; 3],
    /// Total allocation retained in each out-of-order CRYPTO map.
    crypto_recv_buffered_bytes: [usize; 3],
    /// Next crypto send offset per space.
    pub(crate) crypto_send_offset: [u64; 3],
    /// Frames sent in each packet, keyed by (space_idx, pn) for retransmission on loss.
    sent_frames: [BTreeMap<u64, Vec<Frame>>; 3],
    /// Entries exist only while multiple in-flight packets carry the same range.
    probe_copies: [BTreeMap<ProbeRange, BTreeSet<u64>>; 3],
    /// Application-data packets that were protected with 0-RTT keys.
    zero_rtt_in_flight: BTreeSet<u64>,
    /// Time of last ack-eliciting packet received per space (for ACK delay).
    last_ack_eliciting_recv: [Option<Instant>; 3],
    /// Last peer-reported ACK_ECN counters per space.
    peer_ack_ecn_counts: [Option<EcnCounts>; 3],
    /// Cumulative ECN markings on active-path in-flight packets, including padded ACKs.
    sent_ecn_counts: [EcnCounts; 3],
    /// Whether outbound application packets should still be marked ECT(0).
    outbound_ecn_enabled: bool,
    /// Peer's ACK delay exponent (RFC 9000 §18.2), default 3.
    peer_ack_delay_exponent: u32,
    /// Peer's max_ack_delay (RFC 9000 §18.2), default 25ms.
    peer_max_ack_delay: Duration,
    /// Whether the QUIC handshake is confirmed (RFC 9001 §4.1.2).
    handshake_confirmed: bool,
    /// Our local ACK delay exponent sent to the peer.
    local_ack_delay_exponent: u32,
    /// Maximum delayed-ACK timer we advertise to the peer.
    local_max_ack_delay: Duration,
    /// Maximum UDP payload size the peer is willing to receive.
    max_send_udp_payload_size: usize,
    /// PMTUD state for larger application-data datagram probes.
    path_mtu: PathMtuState,
    /// Initial-key discards deferred until after pending frames are sent.
    deferred_key_discards: Vec<PacketNumberSpace>,
    /// Buffer for receiving UDP datagrams.
    recv_buf: Vec<u8>,
    // ---- QUIC-5: Idle timeout (RFC 9000 §10.1) ----
    /// Idle timeout duration (minimum of local and peer's max_idle_timeout).
    idle_timeout: Duration,
    /// Time of last packet received (or connection creation).
    last_recv_time: Instant,
    /// Timer restart point for QUIC idle-timeout accounting.
    idle_timeout_start: Instant,
    /// Whether we have already sent an ack-eliciting packet since the last receive.
    sent_ack_eliciting_since_last_recv: bool,
    /// Time of last packet sent (for keep-alive scheduling).
    last_send_time: Instant,
    /// Generation advanced after every datagram successfully reaches the UDP
    /// socket. Endpoint-managed failure accounting uses this instead of
    /// `Instant` equality, which may not distinguish adjacent sends on a
    /// coarse-resolution clock.
    successful_datagram_send_generation: u64,
    /// Earliest paced send time for the next outbound packet.
    next_paced_send_time: Option<Instant>,
    /// Validation traffic shares a separate initial-rate pacer until the path is selected.
    next_validation_send_time: Option<Instant>,
    /// Total bytes received from the peer before its address is validated.
    bytes_received: usize,
    /// Total bytes sent to the peer before its address is validated.
    bytes_sent: usize,
    /// Whether the peer's current address is validated for amplification purposes.
    peer_address_validated: bool,
    /// Server-side anti-amplification and validation state indexed by peer address.
    peer_paths: HashMap<SocketAddr, PeerPathState>,
    /// Monotonic recency stamp used to evict the least-recent alternate path.
    peer_path_activity_counter: u64,
    /// Deadline for remaining in the closing or draining state.
    draining_until: Option<Instant>,
    /// Stored local CONNECTION_CLOSE frames for closing-state responses.
    closing_frames: Vec<(PacketNumberSpace, Frame)>,
    /// Whether a closing-state retransmission of CONNECTION_CLOSE is queued.
    closing_response_pending: bool,
    /// Remembered peer transport parameters from the resumed session.
    remembered_peer_transport_parameters: Option<packet::PeerTransportParameters>,
    /// Shared client-side cache of peer transport parameters.
    peer_transport_parameter_cache: Option<PeerTransportParameterCache>,
    /// Cache key used for remembered peer transport parameters.
    peer_transport_parameter_cache_key: Option<String>,
    /// Shared client-side cache of NEW_TOKEN values keyed by server name.
    client_token_cache: Option<ClientTokenCache>,
    /// Whether the peer forbids active migration away from the current path.
    peer_disable_active_migration: bool,
    /// Server-advertised preferred address information, if any.
    peer_preferred_address: Option<PreferredPeerAddress>,
    /// Whether this client has actually sent any 0-RTT application data.
    attempted_zero_rtt: bool,
    /// Whether the peer accepted sent 0-RTT data, once known.
    early_data_accepted: Option<bool>,
    // ---- QUIC-6: Endpoint-managed mode ----
    /// When true, poll() skips recv_from (the endpoint routes datagrams to us).
    pub(crate) endpoint_managed: bool,
    /// Standalone receive backoff for an internal timer still due after maintenance.
    expired_internal_rearm_delay: Duration,
    previous_short_wait: bool,
    /// Datagrams queued by the endpoint for processing.
    pub(crate) incoming_datagrams: VecDeque<Vec<u8>>,
    // ---- QUIC-10: Key update rotation (RFC 9001 §6) ----
    /// Next-generation TLS secrets for deriving updated 1-RTT keys.
    next_secrets: Option<rustls::quic::Secrets>,
    /// Current key phase bit used for locally-sent 1-RTT packets.
    local_key_phase: bool,
    /// Current key phase expected for peer-sent 1-RTT packets.
    remote_key_phase: bool,
    /// A locally-initiated key update awaiting the peer's matching key phase.
    pending_remote_key_update: Option<PendingRemoteKeyUpdate>,
    /// Number of 1-RTT packets sent with the current local keys.
    one_rtt_packets_sent_with_current_keys: u64,
    /// The PN at which we accepted the current receive key phase.
    key_update_pn: u64,
    // ---- QUIC-12: Retry support (RFC 9000 §17.2.5) ----
    /// Token to include in Initial packets (received via Retry or NEW_TOKEN).
    retry_token: Vec<u8>,
    /// The original DCID sent in our first Initial (before any Retry).
    /// Needed for Retry integrity tag validation on the client side.
    original_dcid: ConnectionId,
    /// Whether a Retry has already been processed (at most one per attempt).
    retry_received: bool,
    /// Saved Initial CRYPTO data (ClientHello) for re-queuing after Retry.
    /// `write_hs()` drains its buffer, so we must cache it for the re-send.
    initial_crypto_data: Option<Vec<u8>>,
    /// Server-side secret used to mint NEW_TOKEN frames for future connections.
    new_token_secret: Option<[u8; 32]>,
    /// Whether a NEW_TOKEN frame has already been queued on this connection.
    new_token_sent: bool,
    /// Whether the peer's transport parameters have been parsed and applied.
    peer_transport_parameters_applied: bool,
    /// Peer's active connection ID limit.
    peer_active_connection_id_limit: u64,
    /// Peer's first non-Retry source connection ID, for transport-parameter validation.
    peer_initial_source_connection_id: Option<ConnectionId>,
    /// Retry source connection ID expected from server transport parameters.
    expected_retry_source_connection_id: Option<ConnectionId>,
    /// Pending validation state for a newly observed peer path.
    pending_peer_path_validation: Option<PendingPeerPathValidation>,
}

/// Wrapper for rustls QUIC connection (client or server).
pub(crate) enum QuicTls {
    Client(rustls::quic::ClientConnection),
    Server(rustls::quic::ServerConnection),
}

impl QuicTls {
    fn quic_transport_parameters(&self) -> Option<&[u8]> {
        match self {
            Self::Client(c) => c.quic_transport_parameters(),
            Self::Server(s) => s.quic_transport_parameters(),
        }
    }

    fn zero_rtt_keys(&self) -> Option<quic::DirectionalKeys> {
        match self {
            Self::Client(c) => c.zero_rtt_keys(),
            Self::Server(s) => s.zero_rtt_keys(),
        }
    }

    fn alpn_protocol(&self) -> Option<&[u8]> {
        match self {
            Self::Client(c) => c.alpn_protocol(),
            Self::Server(s) => s.alpn_protocol(),
        }
    }

    fn tls13_tickets_received(&self) -> u32 {
        match self {
            Self::Client(c) => c.tls13_tickets_received(),
            Self::Server(_) => 0,
        }
    }

    fn is_early_data_accepted(&self) -> Option<bool> {
        match self {
            Self::Client(c) => Some(c.is_early_data_accepted()),
            Self::Server(_) => None,
        }
    }

    fn is_handshaking(&self) -> bool {
        match self {
            Self::Client(c) => c.is_handshaking(),
            Self::Server(s) => s.is_handshaking(),
        }
    }
}

impl QuicConnection {
    fn transport_parameter_error(message: impl Into<String>) -> QuicError {
        QuicError::Transport(TransportErrorCode::TransportParameterError, message.into())
    }

    fn negotiated_idle_timeout(local_ms: u64, peer_ms: u64) -> Duration {
        let effective_ms = match (local_ms, peer_ms) {
            (0, 0) => 0,
            (0, peer) => peer,
            (local, 0) => local,
            (local, peer) => local.min(peer),
        };
        Duration::from_millis(effective_ms)
    }

    fn peer_path_state_for_addr(&self, peer_addr: SocketAddr) -> PeerPathState {
        if self.side == Side::Server && peer_addr == self.peer_addr {
            PeerPathState {
                bytes_received: self.bytes_received,
                bytes_sent: self.bytes_sent,
                validated: self.peer_address_validated,
                ..PeerPathState::default()
            }
        } else {
            self.peer_paths.get(&peer_addr).copied().unwrap_or_default()
        }
    }

    fn ensure_peer_path_state(&mut self, peer_addr: SocketAddr) {
        if self.side != Side::Server {
            return;
        }

        self.peer_path_activity_counter = self.peer_path_activity_counter.saturating_add(1);
        let activity = self.peer_path_activity_counter;
        if let Some(state) = self.peer_paths.get_mut(&peer_addr) {
            state.last_activity = activity;
            return;
        }

        if self.peer_paths.len() >= MAX_TRACKED_PEER_PATHS {
            let pending_addr = self
                .pending_peer_path_validation
                .as_ref()
                .map(|validation| validation.peer_addr);
            // Prefer an unvalidated alternate path, then the least-recently
            // active candidate, with address ordering only as a stable final
            // tie-break. If every eligible alternate is validated, one is
            // still evicted to preserve the hard memory bound; traffic on that
            // path must authenticate and validate it again. The active and
            // currently validating paths are never eviction candidates.
            if let Some(evicted_addr) = self
                .peer_paths
                .iter()
                .filter(|(addr, _)| **addr != self.peer_addr && Some(**addr) != pending_addr)
                .min_by_key(|(addr, state)| (state.validated, state.last_activity, **addr))
                .map(|(addr, _)| *addr)
            {
                self.peer_paths.remove(&evicted_addr);
            }
        }

        if self.peer_paths.len() < MAX_TRACKED_PEER_PATHS {
            self.peer_paths.insert(
                peer_addr,
                PeerPathState {
                    last_activity: activity,
                    ..PeerPathState::default()
                },
            );
        }
    }

    fn store_active_peer_path_state(&mut self) {
        if self.side != Side::Server {
            return;
        }

        self.ensure_peer_path_state(self.peer_addr);
        if let Some(state) = self.peer_paths.get_mut(&self.peer_addr) {
            state.bytes_received = self.bytes_received;
            state.bytes_sent = self.bytes_sent;
            state.validated = self.peer_address_validated;
        }
    }

    fn load_active_peer_path_state(&mut self) {
        if self.side != Side::Server {
            return;
        }

        let state = self
            .peer_paths
            .get(&self.peer_addr)
            .copied()
            .unwrap_or_default();
        self.bytes_received = state.bytes_received;
        self.bytes_sent = state.bytes_sent;
        self.peer_address_validated = state.validated;
    }

    fn set_active_peer_addr(&mut self, peer_addr: SocketAddr) {
        if self.side == Side::Server {
            self.store_active_peer_path_state();
            self.ensure_peer_path_state(peer_addr);
        }
        self.peer_addr = peer_addr;
        self.load_active_peer_path_state();
    }

    fn record_unvalidated_bytes_received(&mut self, peer_addr: SocketAddr, bytes: usize) {
        if self.side != Side::Server {
            return;
        }

        if peer_addr == self.peer_addr {
            if !self.peer_address_validated {
                self.bytes_received = self.bytes_received.saturating_add(bytes);
                self.store_active_peer_path_state();
            }
            return;
        }

        self.ensure_peer_path_state(peer_addr);
        if let Some(state) = self.peer_paths.get_mut(&peer_addr) {
            if !state.validated {
                state.bytes_received = state.bytes_received.saturating_add(bytes);
            }
        }
    }

    fn record_authenticated_datagram_received(
        &mut self,
        peer_addr: SocketAddr,
        datagram_len: usize,
        already_recorded: &mut bool,
    ) {
        // Deliberately require an authenticated packet before granting
        // anti-amplification credit. RFC 9000 section 8.1 also counts
        // uniquely attributed datagrams whose packets are all discarded;
        // Starfish takes the more conservative budget here so spoofed or
        // undecryptable traffic cannot increase what an unvalidated path may
        // send. The tradeoff is potentially slower progress before keys are
        // available.
        if *already_recorded {
            return;
        }

        self.record_unvalidated_bytes_received(peer_addr, datagram_len);
        *already_recorded = true;
    }

    fn record_unvalidated_bytes_sent(&mut self, peer_addr: SocketAddr, bytes: usize) {
        if self.side != Side::Server {
            return;
        }

        if peer_addr == self.peer_addr {
            if !self.peer_address_validated {
                self.bytes_sent = self.bytes_sent.saturating_add(bytes);
                self.store_active_peer_path_state();
            }
            return;
        }

        self.ensure_peer_path_state(peer_addr);
        if let Some(state) = self.peer_paths.get_mut(&peer_addr) {
            if !state.validated {
                state.bytes_sent = state.bytes_sent.saturating_add(bytes);
            }
        }
    }

    fn mark_peer_path_validated(&mut self, peer_addr: SocketAddr) {
        if self.side != Side::Server {
            return;
        }

        if peer_addr == self.peer_addr {
            self.peer_address_validated = true;
            self.store_active_peer_path_state();
            return;
        }

        self.ensure_peer_path_state(peer_addr);
        if let Some(state) = self.peer_paths.get_mut(&peer_addr) {
            state.validated = true;
        }
    }

    fn should_auto_validate_peer_path(
        &self,
        space: PacketNumberSpace,
        peer_addr: SocketAddr,
    ) -> bool {
        self.side == Side::Server
            && space != PacketNumberSpace::Initial
            && peer_addr == self.peer_addr
    }

    fn apply_remembered_peer_transport_parameter_values(
        &mut self,
        params: &packet::PeerTransportParameters,
    ) {
        self.flow_control.set_send_max(params.initial_max_data);
        self.streams.apply_peer_initial_limits(
            params.initial_max_stream_data_bidi_local,
            params.initial_max_stream_data_bidi_remote,
            params.initial_max_stream_data_uni,
            params.initial_max_streams_bidi,
            params.initial_max_streams_uni,
        );
    }

    fn apply_peer_transport_parameter_values(&mut self, params: &packet::PeerTransportParameters) {
        self.flow_control.set_send_max(params.initial_max_data);
        self.streams.apply_peer_initial_limits(
            params.initial_max_stream_data_bidi_local,
            params.initial_max_stream_data_bidi_remote,
            params.initial_max_stream_data_uni,
            params.initial_max_streams_bidi,
            params.initial_max_streams_uni,
        );
        self.idle_timeout =
            Self::negotiated_idle_timeout(DEFAULT_IDLE_TIMEOUT_MS, params.max_idle_timeout_ms);
        self.peer_ack_delay_exponent = params.ack_delay_exponent;
        self.peer_max_ack_delay = Duration::from_millis(params.max_ack_delay_ms);
        self.loss_detection
            .set_max_ack_delay(self.peer_max_ack_delay);
        self.path_mtu.peer_max_udp_payload_size = params.max_udp_payload_size as usize;
        self.max_send_udp_payload_size = self
            .max_send_udp_payload_size
            .min(self.path_mtu.search_limit());
        if let Some(probe) = self.path_mtu.in_flight_probe {
            if probe.size > self.path_mtu.search_limit() {
                self.abandon_path_mtu_probe(probe.pn);
            }
        }
        if self.path_mtu.search_limit() > self.max_send_udp_payload_size {
            self.path_mtu.next_probe_at.get_or_insert_with(Instant::now);
        } else {
            self.path_mtu.next_probe_at = None;
        }
        self.peer_disable_active_migration = params.disable_active_migration;
        self.peer_active_connection_id_limit = params.active_connection_id_limit;
        if let Some(token) = params.stateless_reset_token {
            self.cid_manager
                .set_active_peer_stateless_reset_token(token);
        }
        self.peer_preferred_address = params
            .preferred_address
            .as_deref()
            .and_then(|encoded| self.select_preferred_peer_address(encoded));
        self.maybe_begin_preferred_address_validation();
    }

    fn select_preferred_peer_address(&self, encoded: &[u8]) -> Option<PreferredPeerAddress> {
        let decoded = packet::decode_preferred_address(encoded).ok()?;
        let peer_addr = if self.peer_addr.is_ipv4() {
            decoded.ipv4.or(decoded.ipv6)
        } else {
            decoded.ipv6.or(decoded.ipv4)
        }?;

        Some(PreferredPeerAddress {
            peer_addr,
            connection_id: decoded.connection_id,
            stateless_reset_token: decoded.stateless_reset_token,
        })
    }

    fn maybe_begin_preferred_address_validation(&mut self) {
        if self.side != Side::Client || self.state != ConnectionState::Connected {
            return;
        }

        let Some(preferred) = self.peer_preferred_address.clone() else {
            return;
        };

        if preferred.peer_addr == self.peer_addr {
            self.cid_manager
                .set_peer_cid(preferred.connection_id.clone());
            self.cid_manager
                .set_active_peer_stateless_reset_token(preferred.stateless_reset_token);
            self.peer_preferred_address = None;
            return;
        }

        self.start_path_validation(
            preferred.peer_addr,
            PathValidationKind::PreferredAddress(preferred),
        );
    }

    fn cache_peer_transport_parameters(&self, params: &packet::PeerTransportParameters) {
        let (Some(cache), Some(cache_key)) = (
            self.peer_transport_parameter_cache.as_ref(),
            self.peer_transport_parameter_cache_key.as_ref(),
        ) else {
            return;
        };

        if let Ok(mut cache) = cache.lock() {
            cache.insert(cache_key.clone(), params.clone());
        }
    }

    fn cache_new_token(&self, token: &[u8]) {
        let (Some(cache), Some(cache_key)) = (
            self.client_token_cache.as_ref(),
            self.peer_transport_parameter_cache_key.as_ref(),
        ) else {
            return;
        };

        if let Ok(mut cache) = cache.lock() {
            cache.insert(cache_key.clone(), token.to_vec());
        }
    }

    pub(crate) fn configure_client_resumption_state(
        &mut self,
        cache_key: String,
        cache: PeerTransportParameterCache,
        token_cache: ClientTokenCache,
    ) {
        self.peer_transport_parameter_cache_key = Some(cache_key.clone());
        self.peer_transport_parameter_cache = Some(cache.clone());
        self.client_token_cache = Some(token_cache.clone());

        let remembered = cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(&cache_key).cloned());
        if let Some(params) = remembered {
            self.remembered_peer_transport_parameters = Some(params.clone());
            self.apply_remembered_peer_transport_parameter_values(&params);
        }

        let remembered_token = token_cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.remove(&cache_key));
        if let Some(token) = remembered_token {
            self.retry_token = token;
        }
    }

    fn refresh_zero_rtt_keys(&mut self) {
        if self.side == Side::Client && self.keys.one_rtt.is_some() {
            self.keys.discard_zero_rtt();
            return;
        }

        let has_zero_rtt = match self.side {
            Side::Client => self.keys.zero_rtt_local().is_some(),
            Side::Server => self.keys.zero_rtt_remote().is_some(),
        };
        if !has_zero_rtt {
            if let Some(keys) = self.tls.zero_rtt_keys() {
                if self.side == Side::Server || self.remembered_peer_transport_parameters.is_some()
                {
                    self.keys.set_zero_rtt(self.side == Side::Client, keys);
                }
            }
        }
    }

    fn requeue_zero_rtt_in_flight(&mut self) {
        let pns: Vec<u64> = self.zero_rtt_in_flight.iter().copied().collect();
        for pn in pns {
            if let Some(pkt) = self
                .loss_detection
                .remove_sent_packet(PacketNumberSpace::ApplicationData, pn)
            {
                self.congestion.on_packet_discarded(pkt.size);
            }
            {
                for frame in
                    self.take_recovery_frames(PacketNumberSpace::ApplicationData, pn, false)
                {
                    if frame.is_retransmittable()
                        && self.stream_frame_allowed_after_state_change(&frame)
                    {
                        self.pending_frames
                            .push_back((PacketNumberSpace::ApplicationData, frame));
                    }
                }
            }
            self.zero_rtt_in_flight.remove(&pn);
        }
    }

    fn finalize_client_early_data_state(&mut self) {
        if self.side != Side::Client || self.keys.one_rtt.is_none() {
            return;
        }

        if !self.attempted_zero_rtt {
            self.keys.discard_zero_rtt();
            return;
        }

        if self.early_data_accepted.is_some() {
            self.keys.discard_zero_rtt();
            return;
        }

        let accepted = self.tls.is_early_data_accepted().unwrap_or(false);
        self.early_data_accepted = Some(accepted);
        if !accepted {
            self.requeue_zero_rtt_in_flight();
        }
        self.keys.discard_zero_rtt();
    }

    fn can_send_zero_rtt(&self) -> bool {
        self.side == Side::Client
            && self.keys.zero_rtt_local().is_some()
            && self.keys.one_rtt.is_none()
            && self.remembered_peer_transport_parameters.is_some()
    }

    fn application_send_kind(&self) -> Option<ApplicationPacketKind> {
        if self.keys.one_rtt.is_some() {
            Some(ApplicationPacketKind::OneRtt)
        } else if self.can_send_zero_rtt() {
            Some(ApplicationPacketKind::ZeroRtt)
        } else {
            None
        }
    }

    /// Whether RFC 9000 permits `frame` in the received packet type.
    ///
    /// The outer match is intentionally exhaustive so a newly implemented
    /// frame type cannot be dispatched until it has an explicit policy.
    fn frame_allowed_in_packet(kind: ReceivedPacketKind, frame: &Frame) -> bool {
        match frame {
            Frame::Padding | Frame::Ping => true,
            Frame::Ack(_) | Frame::Crypto(_) => !matches!(kind, ReceivedPacketKind::ZeroRtt),
            Frame::ConnectionClose { is_transport, .. } => {
                if *is_transport {
                    // RFC 9000 §12.5 explicitly says type 0x1c MAY appear in
                    // any packet-number space. Table 3 encodes that as `ih01`:
                    // `0` is the 0-RTT marker, while lowercase `ih` only means
                    // Initial and Handshake must use this transport form rather
                    // than the application-close form.
                    true
                } else {
                    matches!(
                        kind,
                        ReceivedPacketKind::ZeroRtt | ReceivedPacketKind::OneRtt
                    )
                }
            }
            Frame::ResetStream { .. }
            | Frame::StopSending { .. }
            | Frame::Stream(_)
            | Frame::MaxData { .. }
            | Frame::MaxStreamData { .. }
            | Frame::MaxStreams { .. }
            | Frame::DataBlocked { .. }
            | Frame::StreamDataBlocked { .. }
            | Frame::StreamsBlocked { .. }
            | Frame::NewConnectionId { .. }
            | Frame::PathChallenge { .. } => {
                matches!(
                    kind,
                    ReceivedPacketKind::ZeroRtt | ReceivedPacketKind::OneRtt
                )
            }
            Frame::RetireConnectionId { .. } => {
                // RFC 9000 Table 3 permits this frame in 0-RTT. Section
                // 17.2.3 independently prevents a client from using 0-RTT to
                // respond to frames learned from this connection's 1-RTT
                // traffic; that sender-side sequencing rule does not narrow
                // the receiver's packet-type admission table.
                matches!(
                    kind,
                    ReceivedPacketKind::ZeroRtt | ReceivedPacketKind::OneRtt
                )
            }
            Frame::NewToken { .. } | Frame::PathResponse { .. } | Frame::HandshakeDone => {
                matches!(kind, ReceivedPacketKind::OneRtt)
            }
        }
    }

    /// Whether a locally queued frame may be emitted in client 0-RTT.
    ///
    /// This is intentionally separate from receiver-side Table 3 admission.
    /// RFC 9000 §17.2.3 prevents 0-RTT packets from responding to frames that
    /// were learned from this connection's 1-RTT traffic. In particular, a
    /// receiver accepts RETIRE_CONNECTION_ID in 0-RTT per Table 3, while a
    /// sender must defer locally queued retirements until 1-RTT.
    fn frame_allowed_to_send_in_zero_rtt(frame: &Frame) -> bool {
        match frame {
            Frame::Padding
            | Frame::Ping
            | Frame::ResetStream { .. }
            | Frame::StopSending { .. }
            | Frame::Stream(_)
            | Frame::MaxData { .. }
            | Frame::MaxStreamData { .. }
            | Frame::MaxStreams { .. }
            | Frame::DataBlocked { .. }
            | Frame::StreamDataBlocked { .. }
            | Frame::StreamsBlocked { .. }
            | Frame::NewConnectionId { .. }
            | Frame::PathChallenge { .. }
            | Frame::ConnectionClose { .. } => true,
            Frame::Ack(_)
            | Frame::Crypto(_)
            | Frame::NewToken { .. }
            | Frame::RetireConnectionId { .. }
            | Frame::PathResponse { .. }
            | Frame::HandshakeDone => false,
        }
    }

    /// Decode a peer-reported ACK delay for RTT estimation (RFC 9002 §5.3).
    ///
    /// Initial ACK delay is ignored. Before handshake confirmation, the RFC
    /// explicitly uses the decoded delay without limiting it to the peer's
    /// `max_ack_delay`; after confirmation, only Application Data delay is
    /// capped. [`RttEstimator`](crate::recovery::loss_detection::RttEstimator)
    /// separately prevents delay subtraction from reducing a sample below
    /// `min_rtt`.
    fn peer_ack_delay(&self, space: PacketNumberSpace, encoded_delay: u64) -> Duration {
        if space == PacketNumberSpace::Initial {
            return Duration::ZERO;
        }

        let exponent = self
            .peer_ack_delay_exponent
            .min(packet::MAX_ACK_DELAY_EXPONENT);
        let delay_us = encoded_delay.saturating_mul(1_u64 << exponent);
        let delay = Duration::from_micros(delay_us);
        if space == PacketNumberSpace::ApplicationData && self.handshake_confirmed {
            delay.min(self.peer_max_ack_delay)
        } else {
            delay
        }
    }

    fn apply_peer_transport_parameters(&mut self) -> Result<(), QuicError> {
        if self.peer_transport_parameters_applied {
            return Ok(());
        }

        let raw = self.tls.quic_transport_parameters();

        let Some(raw) = raw else {
            return Ok(());
        };

        if self.side == Side::Client && self.keys.one_rtt.is_none() {
            return Ok(());
        }

        let params = packet::parse_transport_parameters(raw)?;
        self.validate_peer_transport_parameters(&params)?;
        self.install_peer_transport_parameters(params, self.tls.is_early_data_accepted())
    }

    fn install_peer_transport_parameters(
        &mut self,
        params: packet::PeerTransportParameters,
        early_data_accepted: Option<bool>,
    ) -> Result<(), QuicError> {
        self.peer_transport_parameters_applied = true;
        self.apply_peer_transport_parameter_values(&params);
        if self.side == Side::Client {
            self.remembered_peer_transport_parameters = Some(params.clone());
            self.cache_peer_transport_parameters(&params);
            // Reservation happens at stream_send, before packet assembly.
            // This covers both recovery and unsent queues, even when no
            // 0-RTT packet left the socket. A rejected attempt can legally
            // receive less credit. We cannot retract accepted application
            // offsets, so fail locally before any 1-RTT replay.
            if self.flow_control.exceeds_send_limit() || self.streams.exceeds_peer_initial_limits()
            {
                if self.attempted_zero_rtt {
                    self.early_data_accepted = early_data_accepted;
                }
                self.keys.discard_zero_rtt();
                // A server accepting early data must honor the remembered
                // credit (RFC 9000 §7.4.1), even for bytes still in our queue.
                let code = if early_data_accepted == Some(true) {
                    TransportErrorCode::ProtocolViolation
                } else {
                    TransportErrorCode::InternalError
                };
                let error = QuicError::Transport(
                    code,
                    "early stream reservations exceed negotiated QUIC limits".into(),
                );
                self.terminate_after_fatal_drive_error(&error);
                return Err(error);
            }
        }

        Ok(())
    }

    fn validate_peer_transport_parameters(
        &self,
        params: &packet::PeerTransportParameters,
    ) -> Result<(), QuicError> {
        Self::validate_peer_transport_parameters_for_state(
            self.side,
            &self.original_dcid,
            self.peer_initial_source_connection_id.as_ref(),
            self.expected_retry_source_connection_id.as_ref(),
            params,
        )
    }

    fn validate_peer_transport_parameters_for_state(
        side: Side,
        original_dcid: &ConnectionId,
        peer_initial_source_connection_id: Option<&ConnectionId>,
        expected_retry_source_connection_id: Option<&ConnectionId>,
        params: &packet::PeerTransportParameters,
    ) -> Result<(), QuicError> {
        if params.ack_delay_exponent > packet::MAX_ACK_DELAY_EXPONENT {
            return Err(Self::transport_parameter_error(format!(
                "ack_delay_exponent {} exceeds {}",
                params.ack_delay_exponent,
                packet::MAX_ACK_DELAY_EXPONENT
            )));
        }
        if params.initial_max_streams_bidi > MAX_STREAMS_LIMIT {
            return Err(Self::transport_parameter_error(format!(
                "initial_max_streams_bidi {} exceeds {}",
                params.initial_max_streams_bidi, MAX_STREAMS_LIMIT
            )));
        }
        if params.initial_max_streams_uni > MAX_STREAMS_LIMIT {
            return Err(Self::transport_parameter_error(format!(
                "initial_max_streams_uni {} exceeds {}",
                params.initial_max_streams_uni, MAX_STREAMS_LIMIT
            )));
        }

        let Some(expected_initial_scid) = peer_initial_source_connection_id else {
            return Err(Self::transport_parameter_error(
                "peer initial source connection ID is not known yet",
            ));
        };

        match params.initial_source_connection_id.as_ref() {
            Some(actual) if actual.as_slice() == expected_initial_scid.as_slice() => {}
            Some(actual) => {
                return Err(Self::transport_parameter_error(format!(
                    "initial_source_connection_id {:?} does not match peer source CID {:?}",
                    actual, expected_initial_scid
                )));
            }
            None => {
                return Err(Self::transport_parameter_error(
                    "missing initial_source_connection_id",
                ));
            }
        }

        match side {
            Side::Client => {
                match params.original_destination_connection_id.as_ref() {
                    Some(actual) if actual.as_slice() == original_dcid.as_slice() => {}
                    Some(actual) => {
                        return Err(Self::transport_parameter_error(format!(
                            "original_destination_connection_id {:?} does not match original DCID {:?}",
                            actual, original_dcid
                        )));
                    }
                    None => {
                        return Err(Self::transport_parameter_error(
                            "missing original_destination_connection_id",
                        ));
                    }
                }

                match (
                    expected_retry_source_connection_id,
                    params.retry_source_connection_id.as_ref(),
                ) {
                    (Some(expected), Some(actual)) if actual.as_slice() == expected.as_slice() => {}
                    (Some(expected), Some(actual)) => {
                        return Err(Self::transport_parameter_error(format!(
                            "retry_source_connection_id {:?} does not match Retry SCID {:?}",
                            actual, expected
                        )));
                    }
                    (Some(_), None) => {
                        return Err(Self::transport_parameter_error(
                            "missing retry_source_connection_id",
                        ));
                    }
                    (None, Some(actual)) => {
                        return Err(Self::transport_parameter_error(format!(
                            "unexpected retry_source_connection_id {:?}",
                            actual
                        )));
                    }
                    (None, None) => {}
                }
            }
            Side::Server => {
                if params.original_destination_connection_id.is_some() {
                    return Err(Self::transport_parameter_error(
                        "client transport parameters must not include original_destination_connection_id",
                    ));
                }
                if params.retry_source_connection_id.is_some() {
                    return Err(Self::transport_parameter_error(
                        "client transport parameters must not include retry_source_connection_id",
                    ));
                }
            }
        }

        Ok(())
    }

    fn validate_stream_final_size(
        stream_id: StreamId,
        stream: &StreamState,
        final_size: u64,
    ) -> Result<(), QuicError> {
        if let Some(existing) = stream.final_size {
            if existing != final_size {
                return Err(QuicError::Transport(
                    TransportErrorCode::FinalSizeError,
                    format!(
                        "stream {stream_id} changed final size from {existing} to {final_size}"
                    ),
                ));
            }
        }

        if stream.flow_control.received_max_offset() > final_size {
            return Err(QuicError::Transport(
                TransportErrorCode::FinalSizeError,
                format!("stream {stream_id} final size {final_size} is smaller than received data"),
            ));
        }

        Ok(())
    }

    /// Create a new client connection.
    pub(crate) fn new_client(
        socket: UdpSocket,
        peer_addr: SocketAddr,
        local_cid: ConnectionId,
        remote_cid: ConnectionId,
        tls: rustls::quic::ClientConnection,
        local: &packet::LocalTransportParameters,
    ) -> Result<Self, QuicError> {
        let original_dcid = remote_cid.clone();
        let provider = rustls::crypto::ring::default_provider();
        let initial_keys = keys::derive_initial_keys(remote_cid.as_slice(), true, &provider)?;
        let mut pkt_keys = PacketKeys::new();
        pkt_keys.set_from_quic_keys(PacketNumberSpace::Initial, initial_keys);

        let now = Instant::now();
        let mut peer_paths = HashMap::new();
        peer_paths.insert(
            peer_addr,
            PeerPathState {
                validated: true,
                ..PeerPathState::default()
            },
        );
        Ok(Self {
            state: ConnectionState::Initial,
            side: Side::Client,
            socket,
            udp_submission: Arc::default(),
            peer_addr,
            tls: QuicTls::Client(tls),
            keys: pkt_keys,
            cid_manager: ConnectionIdManager::new_with_active_connection_id_limit(
                local_cid,
                remote_cid,
                local.active_connection_id_limit,
            ),
            streams: StreamManager::from_local_parameters(
                Side::Client,
                local,
                DEFAULT_INITIAL_MAX_STREAM_DATA,
            ),
            gap_clock: GapClock::default(),
            flow_control: ConnectionFlowControl::new(
                DEFAULT_INITIAL_MAX_DATA,
                local.initial_max_data,
            ),
            loss_detection: LossDetection::new(),
            pto_probe_pending: false,
            handshake_pto_start: now,
            congestion: Box::new(Cubic::new()),
            next_pn: [0; 3],
            largest_recv_pn: [0; 3],
            largest_recv_pn_time: [None; 3],
            received_packets: [false; 3],
            pending_frames: VecDeque::new(),
            pending_targeted_frames: VecDeque::new(),
            ack_needed: [false; 3],
            ack_eliciting_packets_since_last_ack: [0; 3],
            ack_immediate: [false; 3],
            ack_retry_delay: Duration::ZERO,
            recv_pn_ranges: [vec![], vec![], vec![]],
            recv_ecn_counts: [EcnCounts::default(); 3],
            crypto_recv_buf: [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()],
            crypto_recv_offset: [0; 3],
            crypto_recv_buffered_bytes: [0; 3],
            crypto_send_offset: [0; 3],
            sent_frames: [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()],
            probe_copies: Default::default(),
            zero_rtt_in_flight: BTreeSet::new(),
            last_ack_eliciting_recv: [None; 3],
            peer_ack_ecn_counts: [None; 3],
            sent_ecn_counts: [EcnCounts::default(); 3],
            outbound_ecn_enabled: true,
            peer_ack_delay_exponent: DEFAULT_ACK_DELAY_EXPONENT,
            peer_max_ack_delay: Duration::from_millis(packet::DEFAULT_MAX_ACK_DELAY_MS),
            handshake_confirmed: false,
            local_ack_delay_exponent: DEFAULT_ACK_DELAY_EXPONENT,
            local_max_ack_delay: Duration::from_millis(packet::DEFAULT_MAX_ACK_DELAY_MS),
            max_send_udp_payload_size: MAX_DATAGRAM_SIZE,
            path_mtu: PathMtuState::new(peer_addr),
            deferred_key_discards: Vec::new(),
            recv_buf: vec![0u8; MAX_LOCAL_UDP_PAYLOAD_SIZE],
            idle_timeout: Duration::from_millis(DEFAULT_IDLE_TIMEOUT_MS),
            last_recv_time: now,
            idle_timeout_start: now,
            sent_ack_eliciting_since_last_recv: false,
            last_send_time: now,
            successful_datagram_send_generation: 0,
            next_paced_send_time: None,
            next_validation_send_time: None,
            bytes_received: 0,
            bytes_sent: 0,
            peer_address_validated: true,
            peer_paths,
            peer_path_activity_counter: 0,
            draining_until: None,
            closing_frames: Vec::new(),
            closing_response_pending: false,
            remembered_peer_transport_parameters: None,
            peer_transport_parameter_cache: None,
            peer_transport_parameter_cache_key: None,
            client_token_cache: None,
            peer_disable_active_migration: false,
            peer_preferred_address: None,
            attempted_zero_rtt: false,
            early_data_accepted: None,
            endpoint_managed: false,
            expired_internal_rearm_delay: EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
            previous_short_wait: false,
            incoming_datagrams: VecDeque::new(),
            next_secrets: None,
            local_key_phase: false,
            remote_key_phase: false,
            pending_remote_key_update: None,
            one_rtt_packets_sent_with_current_keys: 0,
            key_update_pn: 0,
            retry_token: Vec::new(),
            original_dcid,
            retry_received: false,
            initial_crypto_data: None,
            new_token_secret: None,
            new_token_sent: false,
            peer_transport_parameters_applied: false,
            peer_active_connection_id_limit: DEFAULT_ACTIVE_CONNECTION_ID_LIMIT,
            peer_initial_source_connection_id: None,
            expected_retry_source_connection_id: None,
            pending_peer_path_validation: None,
        })
    }

    /// Create a new server connection.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_server(
        socket: UdpSocket,
        peer_addr: SocketAddr,
        local_cid: ConnectionId,
        remote_cid: ConnectionId,
        tls: rustls::quic::ServerConnection,
        local: &packet::LocalTransportParameters,
        initial_dcid: &[u8],
        original_dcid: ConnectionId,
        retry_source_connection_id: Option<ConnectionId>,
        new_token_secret: Option<[u8; 32]>,
        peer_address_validated: bool,
    ) -> Result<Self, QuicError> {
        let provider = rustls::crypto::ring::default_provider();
        let initial_keys = keys::derive_initial_keys(initial_dcid, false, &provider)?;
        let mut pkt_keys = PacketKeys::new();
        pkt_keys.set_from_quic_keys(PacketNumberSpace::Initial, initial_keys);
        let peer_initial_source_connection_id = Some(remote_cid.clone());

        let now = Instant::now();
        let mut peer_paths = HashMap::new();
        peer_paths.insert(
            peer_addr,
            PeerPathState {
                validated: peer_address_validated,
                ..PeerPathState::default()
            },
        );
        Ok(Self {
            state: ConnectionState::Initial,
            side: Side::Server,
            socket,
            udp_submission: Arc::default(),
            peer_addr,
            tls: QuicTls::Server(tls),
            keys: pkt_keys,
            cid_manager: ConnectionIdManager::new_with_active_connection_id_limit(
                local_cid,
                remote_cid,
                local.active_connection_id_limit,
            ),
            streams: StreamManager::from_local_parameters(
                Side::Server,
                local,
                DEFAULT_INITIAL_MAX_STREAM_DATA,
            ),
            gap_clock: GapClock::default(),
            flow_control: ConnectionFlowControl::new(
                DEFAULT_INITIAL_MAX_DATA,
                local.initial_max_data,
            ),
            loss_detection: LossDetection::new(),
            pto_probe_pending: false,
            handshake_pto_start: now,
            congestion: Box::new(Cubic::new()),
            next_pn: [0; 3],
            largest_recv_pn: [0; 3],
            largest_recv_pn_time: [None; 3],
            received_packets: [false; 3],
            pending_frames: VecDeque::new(),
            pending_targeted_frames: VecDeque::new(),
            ack_needed: [false; 3],
            ack_eliciting_packets_since_last_ack: [0; 3],
            ack_immediate: [false; 3],
            ack_retry_delay: Duration::ZERO,
            recv_pn_ranges: [vec![], vec![], vec![]],
            recv_ecn_counts: [EcnCounts::default(); 3],
            crypto_recv_buf: [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()],
            crypto_recv_offset: [0; 3],
            crypto_recv_buffered_bytes: [0; 3],
            crypto_send_offset: [0; 3],
            sent_frames: [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()],
            probe_copies: Default::default(),
            zero_rtt_in_flight: BTreeSet::new(),
            last_ack_eliciting_recv: [None; 3],
            peer_ack_ecn_counts: [None; 3],
            sent_ecn_counts: [EcnCounts::default(); 3],
            outbound_ecn_enabled: true,
            peer_ack_delay_exponent: DEFAULT_ACK_DELAY_EXPONENT,
            peer_max_ack_delay: Duration::from_millis(packet::DEFAULT_MAX_ACK_DELAY_MS),
            handshake_confirmed: false,
            local_ack_delay_exponent: DEFAULT_ACK_DELAY_EXPONENT,
            local_max_ack_delay: Duration::from_millis(packet::DEFAULT_MAX_ACK_DELAY_MS),
            max_send_udp_payload_size: MAX_DATAGRAM_SIZE,
            path_mtu: PathMtuState::new(peer_addr),
            deferred_key_discards: Vec::new(),
            recv_buf: vec![0u8; MAX_LOCAL_UDP_PAYLOAD_SIZE],
            idle_timeout: Duration::from_millis(DEFAULT_IDLE_TIMEOUT_MS),
            last_recv_time: now,
            idle_timeout_start: now,
            sent_ack_eliciting_since_last_recv: false,
            last_send_time: now,
            successful_datagram_send_generation: 0,
            next_paced_send_time: None,
            next_validation_send_time: None,
            bytes_received: 0,
            bytes_sent: 0,
            peer_address_validated,
            peer_paths,
            peer_path_activity_counter: 0,
            draining_until: None,
            closing_frames: Vec::new(),
            closing_response_pending: false,
            remembered_peer_transport_parameters: None,
            peer_transport_parameter_cache: None,
            peer_transport_parameter_cache_key: None,
            client_token_cache: None,
            peer_disable_active_migration: false,
            peer_preferred_address: None,
            attempted_zero_rtt: false,
            early_data_accepted: None,
            endpoint_managed: false,
            expired_internal_rearm_delay: EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
            previous_short_wait: false,
            incoming_datagrams: VecDeque::new(),
            next_secrets: None,
            local_key_phase: false,
            remote_key_phase: false,
            pending_remote_key_update: None,
            one_rtt_packets_sent_with_current_keys: 0,
            key_update_pn: 0,
            retry_token: Vec::new(),
            original_dcid,
            retry_received: false,
            initial_crypto_data: None,
            new_token_secret,
            new_token_sent: false,
            peer_transport_parameters_applied: false,
            peer_active_connection_id_limit: DEFAULT_ACTIVE_CONNECTION_ID_LIMIT,
            peer_initial_source_connection_id,
            expected_retry_source_connection_id: retry_source_connection_id,
            pending_peer_path_validation: None,
        })
    }

    // ---- Public query API ----

    /// Get the current connection state.
    pub fn state(&self) -> ConnectionState {
        self.state
    }

    /// Generation of the most recent datagram successfully handed to the UDP
    /// socket.
    ///
    /// The shared endpoint uses this marker to distinguish real recovery of a
    /// managed connection's send path from a successful no-op flush. Only the
    /// former resets its bounded host-I/O failure streak.
    pub(crate) fn successful_datagram_send_generation(&self) -> u64 {
        self.successful_datagram_send_generation
    }

    /// Endpoint backoff hint. Only authenticated packets refresh this clock.
    pub(crate) fn last_receive_time(&self) -> Instant {
        self.last_recv_time
    }

    #[cfg(test)]
    pub(crate) fn record_successful_datagram_send_for_test(&mut self) {
        self.record_confirmed_datagram_send();
        self.record_packet_sent(Instant::now(), false);
    }

    #[cfg(any(test, all(feature = "test-support", starfish_quic_unstable_test_hooks)))]
    pub(crate) fn set_next_paced_send_time_for_test(&mut self, deadline: Instant) {
        self.next_paced_send_time = Some(deadline);
    }

    /// Whether the handshake is complete.
    pub fn is_established(&self) -> bool {
        self.state == ConnectionState::Connected
    }

    /// Get the negotiated ALPN protocol.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.tls.alpn_protocol()
    }

    /// Whether this connection can currently send 0-RTT application data.
    pub fn can_send_early_data(&self) -> bool {
        self.can_send_zero_rtt()
    }

    /// Whether sent 0-RTT data was accepted by the peer, once known.
    pub fn early_data_accepted(&self) -> Option<bool> {
        self.early_data_accepted
    }

    /// Number of TLS 1.3 resumption tickets received on this connection.
    pub fn tls13_tickets_received(&self) -> u32 {
        self.tls.tls13_tickets_received()
    }

    /// Initiate a local 1-RTT key update (RFC 9001 §6).
    ///
    /// Returns `Ok(true)` when a new local key phase was installed and future
    /// 1-RTT packets will use it. Returns `Ok(false)` if there are no 1-RTT
    /// keys yet or a previously-initiated update is still waiting for the peer.
    pub fn initiate_key_update(&mut self) -> Result<bool, QuicError> {
        if self.keys.one_rtt.is_none() || self.next_secrets.is_none() {
            return Ok(false);
        }
        if self.pending_remote_key_update.is_some() {
            return Ok(false);
        }

        let next_keys = self
            .next_secrets
            .as_mut()
            .ok_or_else(|| {
                QuicError::Transport(
                    TransportErrorCode::KeyUpdateError,
                    "no next secrets available".into(),
                )
            })?
            .next_packet_keys();

        let target_phase = !self.local_key_phase;
        if let Some(ref mut keys) = self.keys.one_rtt {
            keys.local = next_keys.local;
        }
        self.pending_remote_key_update = Some(PendingRemoteKeyUpdate {
            key_phase: target_phase,
            remote: next_keys.remote,
        });
        self.local_key_phase = target_phase;
        self.one_rtt_packets_sent_with_current_keys = 0;

        Ok(true)
    }

    pub(crate) fn set_primary_local_stateless_reset_token(&mut self, token: [u8; 16]) {
        self.cid_manager
            .set_primary_local_stateless_reset_token(token);
    }

    pub(crate) fn local_cid_bytes(&self) -> Vec<Vec<u8>> {
        self.cid_manager
            .local_cids()
            .map(|entry| entry.cid.as_slice().to_vec())
            .collect()
    }

    pub(crate) fn local_cid_reset_tokens(&self) -> Vec<(Vec<u8>, [u8; 16])> {
        self.cid_manager
            .local_cids()
            .filter_map(|entry| {
                entry
                    .stateless_reset_token
                    .map(|token| (entry.cid.as_slice().to_vec(), token))
            })
            .collect()
    }

    pub(crate) fn encode_stateless_reset(
        token: [u8; 16],
        triggering_datagram_len: usize,
    ) -> Option<Vec<u8>> {
        if triggering_datagram_len <= MIN_STATELESS_RESET_LEN {
            return None;
        }

        use rand::Rng;

        let target_len = triggering_datagram_len
            .saturating_sub(1)
            .clamp(MIN_STATELESS_RESET_LEN, MAX_DATAGRAM_SIZE);
        let mut buf = vec![0u8; target_len];
        rand::rng().fill(&mut buf[..target_len - STATELESS_RESET_TOKEN_LEN]);
        buf[0] &= 0x7f;
        buf[0] |= 0x40;
        buf[target_len - STATELESS_RESET_TOKEN_LEN..].copy_from_slice(&token);
        Some(buf)
    }

    fn queue_targeted_frame(
        &mut self,
        peer_addr: SocketAddr,
        space: PacketNumberSpace,
        frame: Frame,
    ) {
        self.pending_targeted_frames
            .push_back((peer_addr, space, frame));
    }

    fn start_path_validation(&mut self, peer_addr: SocketAddr, kind: PathValidationKind) {
        if self.state != ConnectionState::Connected
            || peer_addr == self.peer_addr
            || self.cid_manager.cid_len() == 0
        {
            return;
        }

        if matches!(&kind, PathValidationKind::ObservedPeerMigration)
            && self.side == Side::Client
            && self.peer_disable_active_migration
        {
            return;
        }

        if self
            .pending_peer_path_validation
            .as_ref()
            .is_some_and(|validation| validation.peer_addr == peer_addr && validation.kind == kind)
        {
            return;
        }
        if self.pending_peer_path_validation.is_some() {
            return;
        }

        self.ensure_peer_path_state(peer_addr);

        use rand::Rng;

        let mut challenge_data = [0u8; 8];
        rand::rng().fill(&mut challenge_data);

        // RFC 9000 §8.2.4 allows the new path a full validation interval even
        // when the current path's measured RTT is short.
        let candidate_pto = RttEstimator::new().pto() + self.peer_max_ack_delay;
        let interval = self.loss_detection.pto_timeout().max(candidate_pto) * 3;
        self.pending_peer_path_validation = Some(PendingPeerPathValidation {
            peer_addr,
            challenge_data,
            expires_at: Instant::now() + interval,
            kind,
        });
        self.queue_targeted_frame(
            peer_addr,
            PacketNumberSpace::ApplicationData,
            Frame::PathChallenge {
                data: challenge_data,
            },
        );
    }

    fn expire_path_validation(&mut self, now: Instant) {
        let Some(expired) = self
            .pending_peer_path_validation
            .take_if(|v| now >= v.expires_at)
        else {
            return;
        };
        // The challenge may still be queued for amplification credit, or its
        // UDP completion may be uncertain. Preserve the per-address byte ledger.
        self.pending_targeted_frames.retain(|(addr, _, frame)| {
            !(*addr == expired.peer_addr
                && matches!(frame, Frame::PathChallenge { data } if *data == expired.challenge_data))
        });
        if let PathValidationKind::PreferredAddress(preferred) = expired.kind {
            if self.peer_preferred_address.as_ref() == Some(&preferred) {
                self.peer_preferred_address = None;
            }
        }
        self.maybe_begin_preferred_address_validation();
    }

    fn begin_peer_path_validation(&mut self, peer_addr: SocketAddr) {
        self.expire_path_validation(Instant::now());
        self.start_path_validation(peer_addr, PathValidationKind::ObservedPeerMigration);
    }

    fn process_path_response(&mut self, peer_addr: SocketAddr, data: [u8; 8]) {
        self.expire_path_validation(Instant::now());
        let Some(validation) = self.pending_peer_path_validation.clone() else {
            return;
        };

        if validation.peer_addr == peer_addr && validation.challenge_data == data {
            self.mark_peer_path_validated(peer_addr);
            if peer_addr != self.peer_addr {
                self.reset_path_recovery_after_validation(peer_addr);
                match &validation.kind {
                    PathValidationKind::ObservedPeerMigration => {
                        self.cid_manager.rotate_active_peer_cid();
                    }
                    PathValidationKind::PreferredAddress(preferred) => {
                        self.cid_manager
                            .set_peer_cid(preferred.connection_id.clone());
                        self.cid_manager
                            .set_active_peer_stateless_reset_token(preferred.stateless_reset_token);
                        self.peer_preferred_address = None;
                    }
                }
            } else if let PathValidationKind::PreferredAddress(preferred) = &validation.kind {
                self.cid_manager
                    .set_peer_cid(preferred.connection_id.clone());
                self.cid_manager
                    .set_active_peer_stateless_reset_token(preferred.stateless_reset_token);
                self.peer_preferred_address = None;
            }
            self.set_active_peer_addr(peer_addr);
            self.pending_peer_path_validation = None;
            self.maybe_begin_preferred_address_validation();
        }
    }

    fn reset_path_recovery_after_validation(&mut self, peer_addr: SocketAddr) {
        let peer_max_udp_payload_size = self.path_mtu.peer_max_udp_payload_size;

        for space in [
            PacketNumberSpace::Initial,
            PacketNumberSpace::Handshake,
            PacketNumberSpace::ApplicationData,
        ] {
            for pkt in self.loss_detection.take_sent_packets(space) {
                self.congestion.on_packet_discarded(pkt.size);
            }

            while let Some((&pn, _)) = self.sent_frames[space as usize].first_key_value() {
                for frame in self.take_recovery_frames(space, pn, false) {
                    if frame.is_retransmittable()
                        && self.stream_frame_allowed_after_state_change(&frame)
                    {
                        self.pending_frames.push_back((space, frame));
                    }
                }
            }
        }

        self.pto_probe_pending = false;
        self.handshake_pto_start = Instant::now();
        self.loss_detection = LossDetection::new();
        self.loss_detection
            .set_max_ack_delay(self.peer_max_ack_delay);
        self.congestion = self.congestion.new_instance();
        self.next_paced_send_time = None;
        self.next_validation_send_time = None;
        self.max_send_udp_payload_size = MAX_DATAGRAM_SIZE;
        self.path_mtu = PathMtuState::new(peer_addr);
        self.path_mtu.peer_max_udp_payload_size = peer_max_udp_payload_size;
        self.path_mtu.probe_upper_bound = self.path_mtu.search_limit();
        if self.path_mtu.search_limit() > self.max_send_udp_payload_size {
            self.path_mtu.next_probe_at = Some(Instant::now());
        }
    }

    fn peer_cid_for_addr(&self, peer_addr: SocketAddr) -> ConnectionId {
        if let Some(PendingPeerPathValidation {
            peer_addr: validation_addr,
            kind: PathValidationKind::PreferredAddress(preferred),
            ..
        }) = self.pending_peer_path_validation.as_ref()
        {
            if *validation_addr == peer_addr {
                return preferred.connection_id.clone();
            }
        }

        self.cid_manager.active_peer_cid().clone()
    }

    fn enter_draining(&mut self) {
        self.enter_draining_at(Instant::now());
    }

    /// Exhausting a packet-number space is an immediate silent close: RFC
    /// 9000 §12.3 forbids sending even a CONNECTION_CLOSE frame afterward.
    fn close_for_packet_number_exhaustion(&mut self) {
        self.abandon();
    }

    /// Terminate this connection immediately without attempting a wire close.
    ///
    /// Higher protocol layers use this after a failure-atomic bootstrap can no
    /// longer be retried safely. All pending transmission state is discarded;
    /// no CONNECTION_CLOSE is emitted, so the peer observes only its idle
    /// timeout unless another path already sent a close.
    pub fn abandon(&mut self) {
        self.state = ConnectionState::Closed;
        self.draining_until = None;
        self.closing_frames.clear();
        self.closing_response_pending = false;
        self.pending_frames.clear();
        self.pending_targeted_frames.clear();
        self.ack_needed = [false; 3];
        self.ack_eliciting_packets_since_last_ack = [0; 3];
        self.ack_immediate = [false; 3];
        self.path_mtu.in_flight_probe = None;
        self.path_mtu.next_probe_at = None;
    }

    fn enter_draining_at(&mut self, now: Instant) {
        if self.state == ConnectionState::Closed {
            return;
        }

        self.state = ConnectionState::Draining;
        self.draining_until = Some(now + self.loss_detection.pto_timeout() * 3);
        self.closing_frames.clear();
        self.closing_response_pending = false;
    }

    fn idle_timeout_active(&self) -> bool {
        !self.idle_timeout.is_zero()
            && matches!(
                self.state,
                ConnectionState::Initial | ConnectionState::Handshake | ConnectionState::Connected
            )
    }

    fn idle_deadline(&self) -> Option<Instant> {
        self.idle_timeout_active()
            .then_some(self.idle_timeout_start + self.idle_timeout)
    }

    fn keep_alive_deadline(&self) -> Option<Instant> {
        if self.state != ConnectionState::Connected
            || self.idle_timeout.is_zero()
            || self
                .pending_frames
                .iter()
                .any(|(_, frame)| frame.is_ack_eliciting())
        {
            return None;
        }
        Some(self.last_send_time + self.idle_timeout / KEEP_ALIVE_FRACTION)
    }

    fn record_packet_received(&mut self, now: Instant) {
        self.ack_retry_delay = Duration::ZERO;
        self.last_recv_time = now;
        self.idle_timeout_start = now;
        self.sent_ack_eliciting_since_last_recv = false;
    }

    fn record_confirmed_datagram_send(&mut self) {
        self.successful_datagram_send_generation =
            self.successful_datagram_send_generation.wrapping_add(1);
    }

    fn record_packet_sent(&mut self, now: Instant, ack_eliciting: bool) {
        self.last_send_time = now;
        if ack_eliciting && !self.sent_ack_eliciting_since_last_recv {
            self.idle_timeout_start = now;
            self.sent_ack_eliciting_since_last_recv = true;
        }
    }

    fn close_deadline(&self) -> Option<Instant> {
        matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining
        )
        .then_some(self.draining_until)
        .flatten()
    }

    fn begin_local_close(&mut self, close_frames: Vec<(PacketNumberSpace, Frame)>, now: Instant) {
        self.state = ConnectionState::Closing;
        self.draining_until = Some(now + self.loss_detection.pto_timeout() * 3);
        self.closing_frames = close_frames;
        self.closing_response_pending = false;
        self.pending_frames.clear();
        self.pending_targeted_frames.clear();
        self.ack_needed = [false; 3];
        self.ack_eliciting_packets_since_last_ack = [0; 3];
        self.ack_immediate = [false; 3];
        self.path_mtu.in_flight_probe = None;
        self.path_mtu.next_probe_at = None;
    }

    fn local_close_frames(
        &self,
        error_code: u64,
        reason: &[u8],
    ) -> Vec<(PacketNumberSpace, Frame)> {
        let transport_close = Frame::ConnectionClose {
            is_transport: true,
            error_code: TransportErrorCode::ApplicationError.to_u64(),
            frame_type: Some(0),
            reason: Vec::new(),
        };
        let application_close = Frame::ConnectionClose {
            is_transport: false,
            error_code,
            frame_type: None,
            reason: reason.to_vec(),
        };

        self.close_frames_for_available_keys(transport_close, application_close)
    }

    /// Build the early-space fallback and application-data close frames from
    /// one shared key-availability policy. `application_data_close` may be an
    /// application close (normal API shutdown) or a transport close (internal
    /// transport failure).
    fn close_frames_for_available_keys(
        &self,
        early_transport_close: Frame,
        application_data_close: Frame,
    ) -> Vec<(PacketNumberSpace, Frame)> {
        let mut frames = Vec::new();
        if self.keys.one_rtt.is_some() {
            if self.keys.get(PacketNumberSpace::Handshake).is_some() {
                frames.push((PacketNumberSpace::Handshake, early_transport_close.clone()));
            }
            frames.push((PacketNumberSpace::ApplicationData, application_data_close));
            return frames;
        }

        if self.can_send_zero_rtt() {
            if self.keys.get(PacketNumberSpace::Initial).is_some() {
                frames.push((PacketNumberSpace::Initial, early_transport_close.clone()));
            }
            frames.push((PacketNumberSpace::ApplicationData, application_data_close));
            return frames;
        }

        if self.keys.get(PacketNumberSpace::Handshake).is_some() {
            frames.push((PacketNumberSpace::Handshake, early_transport_close));
        } else if self.keys.get(PacketNumberSpace::Initial).is_some() {
            frames.push((PacketNumberSpace::Initial, early_transport_close));
        }

        frames
    }

    fn initiate_application_close(&mut self, error_code: u64, reason: &[u8]) -> bool {
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        ) {
            return true;
        }
        let close_frames = self.local_close_frames(error_code, reason);
        if close_frames.is_empty() {
            return false;
        }
        self.begin_local_close(close_frames, Instant::now());
        self.closing_response_pending = true;
        true
    }

    /// Enter the ordinary peer-visible closing path for a locally detected
    /// transport failure. Returns `false` only when no packet-protection keys
    /// exist, in which case the caller must abandon the connection.
    fn initiate_transport_close(&mut self, error_code: TransportErrorCode) -> bool {
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        ) {
            return true;
        }
        let close = Frame::ConnectionClose {
            is_transport: true,
            error_code: error_code.to_u64(),
            frame_type: Some(0),
            // Keep local diagnostics private. Detailed parser and state-machine
            // messages can contain connection or stream identifiers.
            reason: Vec::new(),
        };
        let close_frames = self.close_frames_for_available_keys(close.clone(), close);
        if close_frames.is_empty() {
            return false;
        }
        self.begin_local_close(close_frames, Instant::now());
        self.closing_response_pending = true;
        true
    }

    /// Terminalize a fatal connection-drive failure without silently dropping
    /// the peer. Typed transport errors retain their RFC error code; local
    /// framing failures use `FRAME_ENCODING_ERROR`, and other fatal local
    /// failures use `INTERNAL_ERROR`.
    pub(crate) fn terminate_after_fatal_drive_error(&mut self, error: &QuicError) {
        let error_code = match error {
            QuicError::Transport(error_code, _) => *error_code,
            QuicError::InvalidFrame(_) | QuicError::BufferTooSmall => {
                TransportErrorCode::FrameEncodingError
            }
            _ => TransportErrorCode::InternalError,
        };
        Self::trace_event(|| {
            format!("terminal connection drive: code={error_code:?} error={error}")
        });
        if !self.initiate_transport_close(error_code) {
            self.abandon();
        }
    }

    #[cfg(test)]
    pub(crate) fn has_transport_close_for_test(&self, expected: TransportErrorCode) -> bool {
        self.closing_frames.iter().any(|(_, frame)| {
            matches!(
                frame,
                Frame::ConnectionClose {
                    is_transport: true,
                    error_code,
                    reason,
                    ..
                } if *error_code == expected.to_u64() && reason.is_empty()
            )
        })
    }

    /// Enter the ordinary peer-visible closing path for an internal invariant
    /// violation and return the terminal error reported to the local caller.
    fn fail_internal_invariant(&mut self, reason: String) -> QuicError {
        let error_code = TransportErrorCode::InternalError;
        Self::trace_event(|| {
            format!("terminal transport invariant: code={error_code:?} reason={reason}")
        });
        if !self.initiate_transport_close(error_code) {
            self.abandon();
        }
        QuicError::InternalInvariant { reason }
    }

    /// Close on a defensive receive-plan divergence without hiding bytes that
    /// were already copied into the caller's buffer.
    fn fail_stream_receive_after_progress(
        &mut self,
        total: usize,
        reason: String,
    ) -> Result<(usize, bool), QuicError> {
        let error = self.fail_internal_invariant(reason);
        if total == 0 {
            Err(error)
        } else {
            Ok((total, false))
        }
    }

    fn can_send_to_addr(&self, peer_addr: SocketAddr, packet_len: usize) -> bool {
        if self.side != Side::Server {
            return true;
        }

        let state = self.peer_path_state_for_addr(peer_addr);
        if state.validated {
            return true;
        }

        // RFC 9000 caps unvalidated server sends at 3x the bytes received.
        // `saturating_mul` only reaches `usize::MAX` at absurd receive volumes,
        // but keeping it explicit avoids overflow in the comparison itself.
        state.bytes_sent.saturating_add(packet_len) <= state.bytes_received.saturating_mul(3)
    }

    fn ack_deadline(&self, space: PacketNumberSpace, immediate: Instant) -> Option<Instant> {
        let idx = space as usize;
        // An unvalidated server with no amplification credit needs input
        // before it can send an ACK. Keep its ranges but omit the wakeup.
        if !self.ack_needed[idx]
            || self.keys.get(space).is_none()
            || !self.can_send_to_addr(self.peer_addr, 1)
        {
            return None;
        }

        match space {
            PacketNumberSpace::Initial | PacketNumberSpace::Handshake => Some(immediate),
            PacketNumberSpace::ApplicationData => {
                if self.ack_immediate[idx] || self.ack_eliciting_packets_since_last_ack[idx] >= 2 {
                    Some(immediate)
                } else {
                    self.last_ack_eliciting_recv[idx].map(|t| t + self.local_max_ack_delay)
                }
            }
        }
    }

    fn path_mtu_probe_interval(&self) -> Duration {
        self.loss_detection
            .rtt
            .smoothed_rtt
            .max(Duration::from_millis(10))
    }

    fn path_mtu_probe_timeout_deadline(&self) -> Option<Instant> {
        let probe = self.path_mtu.in_flight_probe?;
        Some(
            probe.sent_at
                + self
                    .loss_detection
                    .pto_timeout()
                    .max(self.path_mtu_probe_interval()),
        )
    }

    fn next_path_mtu_probe_size(&self) -> Option<usize> {
        let current = self.max_send_udp_payload_size;
        let limit = self.path_mtu.search_limit();
        if limit <= current {
            return None;
        }

        let doubled = current.saturating_mul(2);
        let candidate = if limit < doubled {
            current + (limit - current).div_ceil(2)
        } else {
            doubled
        };

        (candidate > current).then_some(candidate.min(limit))
    }

    fn schedule_next_path_mtu_probe(&mut self, now: Instant) {
        if self.next_path_mtu_probe_size().is_some() {
            self.path_mtu.next_probe_at = Some(now + self.path_mtu_probe_interval());
        } else {
            self.path_mtu.next_probe_at = None;
        }
    }

    fn complete_path_mtu_probe_success(&mut self, pn: u64, now: Instant) {
        let Some(probe) = self.path_mtu.in_flight_probe else {
            return;
        };
        if probe.pn != pn {
            return;
        }

        self.path_mtu.in_flight_probe = None;
        self.max_send_udp_payload_size = probe.size;
        self.schedule_next_path_mtu_probe(now);
    }

    fn abandon_path_mtu_probe(&mut self, pn: u64) {
        let Some(probe) = self.path_mtu.in_flight_probe else {
            return;
        };
        if probe.pn != pn {
            return;
        }

        self.path_mtu.in_flight_probe = None;
        self.sent_frames[PacketNumberSpace::ApplicationData as usize].remove(&pn);
        if let Some(pkt) = self
            .loss_detection
            .remove_sent_packet(PacketNumberSpace::ApplicationData, pn)
        {
            self.congestion.on_packet_discarded(pkt.size);
        }
    }

    fn complete_path_mtu_probe_failure(&mut self, probe: PathMtuProbe, now: Instant) {
        self.abandon_path_mtu_probe(probe.pn);
        self.reduce_path_mtu_probe_ceiling(probe.size, now);
    }

    // A local EMSGSIZE can reflect a destination-specific cached PMTU. No
    // packet was sent in that case, so only the search ceiling changes.
    // Switching paths resets the ceiling along with the rest of PMTU state.
    fn reduce_path_mtu_probe_ceiling(&mut self, probe_size: usize, now: Instant) {
        self.path_mtu.probe_upper_bound = self
            .path_mtu
            .probe_upper_bound
            .min(probe_size.saturating_sub(1));
        self.schedule_next_path_mtu_probe(now);
    }

    /// Consume a definite oversized-datagram refusal as path-MTU feedback.
    /// The send guard has already accounted for any possibly submitted probe.
    fn handle_path_mtu_probe_send_result(
        &mut self,
        probe_size: usize,
        result: Result<(), QuicError>,
    ) -> Result<(), QuicError> {
        match result {
            Ok(()) => Ok(()),
            Err(QuicError::Io(error)) if is_udp_datagram_too_large(&error) => {
                self.reduce_path_mtu_probe_ceiling(probe_size, Instant::now());
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn handle_path_mtu_probe_timeout(&mut self, now: Instant) {
        let Some(deadline) = self.path_mtu_probe_timeout_deadline() else {
            return;
        };
        if now < deadline {
            return;
        }

        if let Some(probe) = self.path_mtu.in_flight_probe {
            self.complete_path_mtu_probe_failure(probe, now);
        }
    }

    fn path_mtu_probe_due(&self, now: Instant) -> bool {
        self.state == ConnectionState::Connected
            && self.keys.one_rtt.is_some()
            && self.peer_transport_parameters_applied
            && self.path_mtu.in_flight_probe.is_none()
            && self.next_path_mtu_probe_size().is_some()
            && self
                .path_mtu
                .next_probe_at
                .is_none_or(|deadline| now >= deadline)
    }

    fn record_recv_ecn(&mut self, space: PacketNumberSpace, ecn: Option<UdpEcnCodepoint>) {
        let Some(ecn) = ecn else {
            return;
        };

        let counts = &mut self.recv_ecn_counts[space as usize];
        match ecn {
            UdpEcnCodepoint::Ect0 => counts.ect0 = counts.ect0.saturating_add(1),
            UdpEcnCodepoint::Ect1 => counts.ect1 = counts.ect1.saturating_add(1),
            UdpEcnCodepoint::Ce => counts.ce = counts.ce.saturating_add(1),
        }
    }

    fn should_ack_immediately_for_packet(
        had_previous_packets: bool,
        previous_largest: u64,
        full_pn: u64,
        range_count: usize,
    ) -> bool {
        range_count > 1
            || (had_previous_packets && full_pn < previous_largest)
            || (!had_previous_packets && full_pn > 0)
            || (had_previous_packets && full_pn > previous_largest + 1)
    }

    fn ack_ecn_counts(&self, space: PacketNumberSpace) -> Option<EcnCounts> {
        let counts = self.recv_ecn_counts[space as usize];
        (counts != EcnCounts::default()).then_some(counts)
    }

    fn disable_outbound_ecn(&mut self) {
        self.outbound_ecn_enabled = false;
    }

    fn acknowledge_stream_frame(&mut self, stream_frame: &StreamFrame) {
        if let Some(stream) = self.streams.get_mut(stream_frame.stream_id) {
            stream.acknowledge_sent_data(
                stream_frame.offset,
                stream_frame.data.len(),
                stream_frame.fin,
            );
            if stream.send == Some(SendState::DataSent) && stream.all_sent_data_acked() {
                stream.send = Some(SendState::DataRecvd);
            }
        }
    }

    fn acknowledge_reset_stream(&mut self, stream_id: StreamId) {
        if let Some(stream) = self.streams.get_mut(stream_id) {
            if stream.send == Some(SendState::ResetSent) {
                stream.send = Some(SendState::ResetRecvd);
            }
        }
    }

    fn stream_frame_allowed_after_state_change(&self, frame: &Frame) -> bool {
        let stream_id = match frame {
            Frame::Stream(stream) => stream.stream_id,
            Frame::StreamDataBlocked { stream_id, .. } => *stream_id,
            _ => return true,
        };
        self.streams.get(stream_id).is_some_and(|stream| {
            matches!(
                stream.send,
                Some(SendState::Ready | SendState::Send | SendState::DataSent)
            )
        })
    }

    fn discard_pending_stream_send_frames(&mut self, stream_id: StreamId) {
        self.pending_frames.retain(|(_, frame)| {
            !matches!(frame, Frame::Stream(stream) if stream.stream_id == stream_id)
                && !matches!(
                    frame,
                    Frame::StreamDataBlocked {
                        stream_id: queued_stream_id,
                        ..
                    } if *queued_stream_id == stream_id
                )
        });
        self.pending_targeted_frames.retain(|(_, _, frame)| {
            !matches!(frame, Frame::Stream(stream) if stream.stream_id == stream_id)
                && !matches!(
                    frame,
                    Frame::StreamDataBlocked {
                        stream_id: queued_stream_id,
                        ..
                    } if *queued_stream_id == stream_id
                )
        });
    }

    /// Return whether STREAM data or FIN for `stream_id` is queued for transmission.
    /// Packets already in flight do not count as queued.
    ///
    /// This deliberately ignores ACKs and other application-space frames so a
    /// successful drive of unrelated traffic cannot masquerade as stream flush
    /// progress.
    pub fn has_pending_stream_data(&self, stream_id: StreamId) -> bool {
        self.queued_stream_ids().any(|id| id == stream_id)
    }

    /// One stream ID per STREAM frame awaiting transmission on any path.
    pub(crate) fn queued_stream_ids(&self) -> impl Iterator<Item = StreamId> + '_ {
        self.pending_frames
            .iter()
            .map(|(_, frame)| frame)
            .chain(
                self.pending_targeted_frames
                    .iter()
                    .map(|(_, _, frame)| frame),
            )
            .filter_map(|frame| match frame {
                Frame::Stream(stream) => Some(stream.stream_id),
                _ => None,
            })
    }

    /// Validate cumulative peer ECN feedback against sent markings and the
    /// minimum increase required by this ACK (RFC 9000 section 13.4.2.1).
    /// Return whether the cumulative CE count increased. Failed validation
    /// on an advancing ACK, including missing feedback for marked flight,
    /// disables further outbound marking (RFC 9002 section 7.1).
    fn validate_ack_ecn(
        &mut self,
        space: PacketNumberSpace,
        ack_ecn: Option<EcnCounts>,
        acked: &[SentPacket],
        is_new_largest: bool,
    ) -> bool {
        if !self.outbound_ecn_enabled {
            return false;
        }

        let idx = space as usize;
        let newly_acked_ect0 = acked
            .iter()
            .filter(|pkt| pkt.ecn_marking == Some(UdpEcnCodepoint::Ect0))
            .count() as u64;
        let newly_acked_ect1 = acked
            .iter()
            .filter(|pkt| pkt.ecn_marking == Some(UdpEcnCodepoint::Ect1))
            .count() as u64;
        let newly_acked_ecn = newly_acked_ect0 + newly_acked_ect1;
        let Some(ack_ecn) = ack_ecn else {
            if newly_acked_ecn > 0 && is_new_largest {
                self.disable_outbound_ecn();
            }
            return false;
        };

        let previous = self.peer_ack_ecn_counts[idx].unwrap_or_default();
        let counts_regressed = ack_ecn.ect0 < previous.ect0
            || ack_ecn.ect1 < previous.ect1
            || ack_ecn.ce < previous.ce;
        if counts_regressed {
            if is_new_largest {
                self.disable_outbound_ecn();
            }
            return false;
        }

        let ect0_delta = ack_ecn.ect0 - previous.ect0;
        let ect1_delta = ack_ecn.ect1 - previous.ect1;
        let ce_delta = ack_ecn.ce - previous.ce;
        let sent = self.sent_ecn_counts[idx];
        let exceeds_total_sent = ack_ecn.ect0 > sent.ect0 || ack_ecn.ect1 > sent.ect1;
        let remaining_ect = sent
            .ect0
            .saturating_sub(ack_ecn.ect0)
            .saturating_add(sent.ect1.saturating_sub(ack_ecn.ect1));
        let missing_marks = ect0_delta + ce_delta < newly_acked_ect0
            || ect1_delta + ce_delta < newly_acked_ect1
            || ect0_delta + ect1_delta + ce_delta < newly_acked_ecn;
        if exceeds_total_sent || ack_ecn.ce > remaining_ect || missing_marks {
            if is_new_largest {
                self.disable_outbound_ecn();
            }
            return false;
        }

        self.peer_ack_ecn_counts[idx] = Some(ack_ecn);
        ce_delta > 0
    }

    fn finish_close(&mut self) {
        self.state = ConnectionState::Closed;
        self.draining_until = None;
        self.closing_frames.clear();
        self.closing_response_pending = false;
    }

    fn expire_close_if_due(&mut self, now: Instant) -> bool {
        if self.close_deadline().is_some_and(|end| now >= end) {
            self.finish_close();
            return true;
        }
        false
    }

    fn idle_timeout_error() -> QuicError {
        QuicError::ConnectionClosed {
            error_code: TransportErrorCode::NoError,
            reason: "idle timeout".into(),
        }
    }

    fn expire_idle_if_due(&mut self, now: Instant) -> bool {
        if self.idle_deadline().is_some_and(|end| now >= end) {
            self.finish_close();
            return true;
        }
        false
    }

    // Return the cause at the transition. Once Closed, the state alone
    // cannot distinguish idle expiry from the end of a closing interval.
    pub(crate) fn check_expiry(&mut self, now: Instant) -> Result<(), QuicError> {
        if self.state == ConnectionState::Closed || self.expire_close_if_due(now) {
            return Err(QuicError::ConnectionDraining);
        }
        if self.expire_idle_if_due(now) {
            return Err(Self::idle_timeout_error());
        }
        Ok(())
    }

    pub(crate) fn handle_internal_timers(&mut self, now: Instant) -> Result<(), QuicError> {
        self.check_expiry(now)?;

        if self.state == ConnectionState::Connected
            && self
                .keep_alive_deadline()
                .is_some_and(|deadline| now >= deadline)
        {
            self.pending_frames
                .push_back((PacketNumberSpace::ApplicationData, Frame::Ping));
        }

        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        ) {
            return Ok(());
        }

        self.expire_path_validation(now);
        self.handle_path_mtu_probe_timeout(now);
        if let Some((deadline, space)) = self.loss_detection.next_loss_timer() {
            if now >= deadline {
                let lost = self.loss_detection.detect_lost_packets(space, now);
                self.handle_lost_packets(space, &[], &lost, now);
            }
        } else {
            self.pto_probe_pending = self
                .pto_timer()
                .is_some_and(|(deadline, _)| deadline <= now);
        }
        Ok(())
    }

    pub(crate) fn next_internal_deadline(&self) -> Option<Instant> {
        self.earliest_internal_deadline(
            Instant::now(),
            std::convert::identity,
            std::convert::identity,
        )
    }

    /// Only timers due at the last maintenance pass have had a chance to
    /// advance. A deadline crossed during a flush needs immediate service.
    pub(crate) fn recv_deadline_after_maintenance(
        &self,
        maintained_at: Instant,
        now: Instant,
        rearm_delay: Duration,
    ) -> Option<Instant> {
        // A PTO probe can exhaust the flush slice before ACK generation.
        // All due ACKs use this connection's retry delay, even when a
        // delayed ACK became due by timer rather than by packet count.
        let ack_delay = self
            .ack_retry_delay
            .max(EXPIRED_INTERNAL_DEADLINE_REARM_DELAY);
        let rearm = |deadline: Instant, delay: Duration| {
            if deadline <= maintained_at {
                now + delay
            } else {
                deadline
            }
        };
        self.earliest_internal_deadline(
            maintained_at,
            |deadline| rearm(deadline, rearm_delay),
            |deadline| rearm(deadline, ack_delay),
        )
    }

    fn earliest_internal_deadline(
        &self,
        immediate: Instant,
        adjust: impl Fn(Instant) -> Instant,
        adjust_ack: impl Fn(Instant) -> Instant,
    ) -> Option<Instant> {
        if self.state == ConnectionState::Closed {
            return None;
        }
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining
        ) {
            return self.close_deadline();
        }

        let acks = [
            PacketNumberSpace::Initial,
            PacketNumberSpace::Handshake,
            PacketNumberSpace::ApplicationData,
        ]
        .into_iter()
        .filter_map(|space| self.ack_deadline(space, immediate))
        .map(adjust_ack);
        [
            self.loss_detection
                .next_loss_timer()
                .map(|(deadline, _)| deadline)
                .or_else(|| {
                    if self.pto_probe_pending {
                        None
                    } else {
                        self.pto_timer().map(|(deadline, _)| deadline)
                    }
                }),
            self.pending_peer_path_validation
                .as_ref()
                .map(|v| v.expires_at),
            self.path_mtu_probe_timeout_deadline(),
            self.path_mtu.next_probe_at,
            self.idle_deadline(),
            self.keep_alive_deadline(),
        ]
        .into_iter()
        .flatten()
        .map(adjust)
        .chain(acks)
        .min()
    }

    #[cfg(test)]
    pub(crate) fn set_close_deadline_for_test(&mut self, deadline: Instant) {
        self.draining_until = Some(deadline);
    }

    #[cfg(test)]
    pub(crate) fn set_idle_timeout_for_test(&mut self, timeout: Duration) {
        self.idle_timeout = timeout;
        self.idle_timeout_start = Instant::now();
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn force_data_received_without_final_size_for_test(
        &mut self,
        stream_id: StreamId,
    ) -> Result<(), QuicError> {
        let stream = self.streams.get_mut(stream_id).ok_or_else(|| {
            QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("unknown stream {stream_id}"),
            )
        })?;
        if stream.recv.is_none() {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("stream {stream_id} has no receive side"),
            ));
        }
        stream.recv = Some(RecvState::DataRecvd);
        stream.final_size = None;
        Ok(())
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn receive_initial_gap_for_test(
        &mut self,
        stream_id: StreamId,
        empty_opener: bool,
        since: Instant,
    ) -> Result<(), QuicError> {
        self.process_frame_from_packet(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::Stream(StreamFrame {
                stream_id,
                offset: if empty_opener { 0 } else { 1 },
                fin: false,
                data: if empty_opener { Vec::new() } else { vec![1] },
            }),
            self.peer_addr,
            None,
        )?;
        let stream = self.streams.get_mut(stream_id).expect("injected stream");
        stream
            .initial_gap
            .as_mut()
            .expect("injected gap")
            .set_age_for_test(since.elapsed());
        Ok(())
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn set_send_max_for_test(&mut self, limit: u64) {
        self.flow_control.set_send_max(limit);
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn preload_cancelled_receive_capacity_for_test(&mut self, available_slots: usize) {
        self.streams
            .preload_cancelled_recv_capacity_for_test(available_slots);
    }

    fn peer_completed_address_validation(&self) -> bool {
        self.side == Side::Server
            || self.handshake_confirmed
            || self
                .loss_detection
                .largest_acked(PacketNumberSpace::Handshake)
                .is_some()
    }

    fn pto_timer(&self) -> Option<(Instant, PacketNumberSpace)> {
        if !self.can_send_to_addr(self.peer_addr, 1) {
            return None;
        }
        if let Some(timer) = self.loss_detection.next_pto(self.handshake_confirmed) {
            return Some(timer);
        }
        if self.peer_completed_address_validation() {
            return None;
        }
        let space = if self.keys.get(PacketNumberSpace::Handshake).is_some() {
            PacketNumberSpace::Handshake
        } else {
            PacketNumberSpace::Initial
        };
        Some((
            self.handshake_pto_start + self.loss_detection.pto_timeout_for_space(space),
            space,
        ))
    }

    fn has_pending_send_work(&self) -> bool {
        self.pto_probe_pending
            || !self.pending_frames.is_empty()
            || !self.pending_targeted_frames.is_empty()
            || self.ack_needed.iter().any(|needed| *needed)
            || self.path_mtu_probe_due(Instant::now())
            || self.flow_control.should_send_max_data().is_some()
            || self.streams.has_pending_stream_limits()
            || self.streams.has_pending_stream_credit()
    }

    fn should_initiate_key_update(&self) -> bool {
        let Some(keys) = self.keys.one_rtt.as_ref() else {
            return false;
        };
        if self.pending_remote_key_update.is_some() {
            return false;
        }

        let limit = keys.local.confidentiality_limit();
        let threshold = limit.saturating_sub(KEY_UPDATE_SAFETY_MARGIN);
        self.one_rtt_packets_sent_with_current_keys >= threshold
    }

    fn maybe_initiate_key_update(&mut self) -> Result<(), QuicError> {
        if self.should_initiate_key_update() {
            let _ = self.initiate_key_update()?;
        }
        Ok(())
    }

    // ---- Stream API ----

    /// Open a new bidirectional stream.
    ///
    /// [`QuicError::RetiredReceiveCancellationCapacityExhausted`] means the
    /// bounded unread local-cancellation notification history is retaining
    /// local bidirectional stream state.
    /// Drain the affected stream with [`stream_recv`](Self::stream_recv) before
    /// retrying, or use
    /// [`drain_retired_stream_errors`](Self::drain_retired_stream_errors) when
    /// its ID is no longer available. Peer resets use an independent bounded
    /// history; when that history is full this method returns
    /// [`QuicError::RetiredReceiveResetCapacityExhausted`] until the retained
    /// errors are drained.
    /// Unidirectional opens are independent of that receive history.
    pub fn open_bidi_stream(&mut self) -> Result<StreamId, QuicError> {
        self.streams.open_bidi()
    }

    /// Drain terminal reset and cancellation errors retained after stream GC.
    ///
    /// This is the recovery path for applications that no longer retain every
    /// completed stream ID. It preserves exactly-once observation while
    /// releasing both bounded notification histories. Either bounded history
    /// can otherwise make
    /// [`open_bidi_stream`](Self::open_bidi_stream) return
    /// [`QuicError::RetiredReceiveCancellationCapacityExhausted`] or
    /// [`QuicError::RetiredReceiveResetCapacityExhausted`]. Results have
    /// unspecified order. Live stream errors remain available through
    /// [`stream_recv`](Self::stream_recv).
    pub fn drain_retired_stream_errors(&mut self) -> Vec<(StreamId, QuicError)> {
        self.streams
            .drain_retired_receive_notifications()
            .into_iter()
            .map(|(stream_id, notification)| {
                let error = match notification {
                    RetiredReceiveNotification::PeerReset(code) => QuicError::StreamReset(code),
                    RetiredReceiveNotification::LocalCancel(code) => {
                        QuicError::StreamCancelled(code)
                    }
                };
                (stream_id, error)
            })
            .collect()
    }

    /// Open a new unidirectional stream.
    pub fn open_uni_stream(&mut self) -> Result<StreamId, QuicError> {
        self.streams.open_uni()
    }

    /// Local initial receive credit in bytes for the connection and for one
    /// incoming unidirectional stream, respectively. These are the advertised
    /// starting limits, independent of later reads and credit updates.
    pub fn initial_receive_windows(&self) -> (u64, u64) {
        (
            self.flow_control.initial_receive_window(),
            self.streams.initial_uni_receive_window(),
        )
    }

    /// Inspect receive-side state without exposing mutable transport internals.
    ///
    /// Returns `None` when no live stream state exists. A send-only stream has
    /// a snapshot whose [`StreamReceiveSnapshot::state`] is `None`.
    pub fn inspect_stream_receive(&self, stream_id: StreamId) -> Option<StreamReceiveSnapshot> {
        self.streams
            .get(stream_id)
            .map(|stream| StreamReceiveSnapshot {
                read_offset: stream.recv_offset,
                state: stream.receive_state().map(StreamReceiveState::from),
                pending_peer_reset_error_code: stream.pending_peer_reset_error_code(),
                pending_local_cancel_error_code: stream.pending_local_cancel_error_code(),
                notifications_discarded: stream.receive_notifications_discarded(),
                ended_abnormally: stream.receive_ended_abnormally(),
            })
    }

    /// Whether transport state for `stream_id` is still live.
    ///
    /// Protocol layers can use this to release auxiliary associations once a
    /// fully acknowledged stream has been garbage-collected. Retired stream
    /// IDs remain recognizable internally for QUIC state validation.
    pub fn is_stream_active(&self, stream_id: StreamId) -> bool {
        self.streams.get(stream_id).is_some()
    }

    /// Whether the receive half can still produce data or an unconsumed
    /// one-shot reset/cancellation notification.
    ///
    /// This is narrower than [`Self::is_stream_active`]: a bidirectional send
    /// half can remain live after its receive half has reached `DataRead` or
    /// `ResetRead`. The result remains `true` while a live or GC-retired
    /// one-shot reset/cancellation notification is still readable. A FIN is
    /// reported by [`Self::stream_recv`]; once that read advances the state to
    /// `DataRead`, this predicate is `false` even though later reads preserve
    /// the idempotent `(0, true)` terminal sentinel. Send-only streams have no
    /// receive half and return `false`, as do unknown stream IDs.
    pub fn is_stream_receive_active(&self, stream_id: StreamId) -> bool {
        self.streams.get(stream_id).map_or_else(
            || self.streams.has_retired_receive_notification(stream_id),
            StreamState::receive_is_active,
        )
    }

    /// Classify a notification-free receive side for [`crate::stream::QuicStream`].
    ///
    /// `stream_recv` remains the authority for buffered data and typed one-shot
    /// notifications. This classification is consulted only after that call
    /// returned `(0, false)` and receive liveness became false, so a recreated
    /// adapter cannot turn a live `ResetRead` state into clean EOF. Transport GC
    /// retains a keyed recent-outcome history with independent clean and
    /// abnormal quotas, allowing reconstructed adapters to preserve EOF/reset
    /// classification without retaining full stream state indefinitely.
    /// Outcomes that age out
    /// use the conservative [`StreamReceiveOutcome::Retired`] fallback. Encountering a live
    /// `DataRead` state without the drained final-size proof is a transport
    /// invariant violation: this ordinary adapter read path intentionally enters
    /// peer-visible connection closing before returning the internal error.
    pub(crate) fn stream_receive_outcome(
        &mut self,
        stream_id: StreamId,
    ) -> Result<StreamReceiveOutcome, QuicError> {
        if let Some(stream) = self.streams.get(stream_id) {
            if stream.receive_ended_abnormally() {
                return Ok(StreamReceiveOutcome::Reset);
            }
            let outcome = match stream.recv {
                Some(RecvState::DataRead) if stream.receive_is_cleanly_drained() => {
                    StreamReceiveOutcome::CleanEof
                }
                Some(RecvState::DataRead) => {
                    let reason = format!(
                        "stream {stream_id} reached DataRead without drained final-size proof"
                    );
                    return Err(self.fail_internal_invariant(reason));
                }
                Some(RecvState::ResetRecvd | RecvState::ResetRead) => StreamReceiveOutcome::Reset,
                Some(RecvState::Recv | RecvState::SizeKnown | RecvState::DataRecvd) => {
                    StreamReceiveOutcome::Active
                }
                None => StreamReceiveOutcome::Unavailable,
            };
            return Ok(outcome);
        }

        if self.streams.is_retired_receive_stream(stream_id) {
            return Ok(match self.streams.retired_receive_outcome(stream_id) {
                Some(ReceiveRetirementOutcome::Clean) => StreamReceiveOutcome::CleanEof,
                Some(ReceiveRetirementOutcome::Abnormal) => StreamReceiveOutcome::Reset,
                // Retired receive histories never record NoReceiveHalf; keep
                // the arm defensive so a corrupted/internal future writer
                // fails closed as an unclassified retirement.
                Some(ReceiveRetirementOutcome::NoReceiveHalf) | None => {
                    StreamReceiveOutcome::Retired
                }
            });
        }
        Ok(StreamReceiveOutcome::Unavailable)
    }

    /// Find an incoming (remotely-initiated) bidirectional stream with readable
    /// data or an unread peer terminal receive event.
    ///
    /// A local [`cancel_stream`](Self::cancel_stream) notification is not a new
    /// incoming event: the caller that cancelled the stream already knows its
    /// ID and must call [`stream_recv`](Self::stream_recv) directly to consume
    /// the retained notification.
    pub fn accept_incoming_bidi(&self) -> Option<StreamId> {
        self.streams.find_incoming_bidi()
    }

    pub(crate) fn incoming_bidi_stream_ids(&self) -> impl Iterator<Item = StreamId> + '_ {
        self.streams.incoming_bidi_ids()
    }

    /// Initial gaps on unread peer streams, including empty non-FIN openers
    /// and FIN beyond a gap. Only [waiting gaps](InitialStreamGap::Waiting)
    /// need a timer. Check the elapsed time before accepting a readable stream
    /// too, since the first byte or an empty FIN may have arrived late.
    /// Reading, resetting or abandoning the stream removes it from this view.
    pub fn incoming_stream_gaps(&self) -> impl Iterator<Item = (StreamId, InitialStreamGap)> + '_ {
        self.streams.incoming_stream_gaps(self.gap_clock.now())
    }

    /// Attach before routing any frames so all gap times use one origin.
    pub(crate) fn attach_endpoint(&mut self, clock: &GapClock) {
        self.endpoint_managed = true;
        self.gap_clock = clock.clone();
    }

    /// Find an incoming (remotely-initiated) unidirectional stream with readable
    /// data or an unread peer terminal receive event.
    pub fn accept_incoming_uni(&self) -> Option<StreamId> {
        self.streams.find_incoming_uni()
    }

    /// Largest cumulative count of peer-initiated bidirectional streams this
    /// endpoint has advertised to the peer.
    ///
    /// The value reflects the initial transport parameter plus every
    /// MAX_STREAMS update already taken for sending, so it is exactly the
    /// limit the peer may rely on when opening streams. Higher protocol
    /// layers use it for checks such as RFC 9218 PRIORITY_UPDATE validation:
    /// an identifier at or beyond this limit references a stream the peer
    /// cannot have opened yet. Reading it is a constant-time field access and
    /// retains no per-call state.
    pub fn advertised_remote_bidi_stream_limit(&self) -> u64 {
        self.streams.advertised_remote_bidi_stream_limit()
    }

    /// Collect incoming remotely-initiated unidirectional streams with readable
    /// data at the current offset or an unread peer terminal receive event.
    pub fn incoming_uni_stream_ids(&self) -> Vec<StreamId> {
        self.streams.incoming_uni_ids()
    }

    /// Whether further application writes are closed. This includes a queued FIN
    /// awaiting acknowledgment, a reset, an existing receive-only stream, and retired streams.
    /// An unknown ID returns false, including an unopened local ID. Callers must obtain
    /// a local stream ID through the open API before writing to it.
    pub fn stream_send_closed(&self, stream_id: StreamId) -> bool {
        self.streams.is_retired(stream_id)
            || self
                .streams
                .get(stream_id)
                .is_some_and(|s| !matches!(s.send, Some(SendState::Ready | SendState::Send)))
    }

    /// Write data to a stream. Returns the number of bytes written.
    ///
    /// Once a call queues FIN, the send side enters `DataSent` and every later
    /// call is rejected, including a repeated empty FIN. A whole-buffer helper
    /// that reports [`QuicError::StreamSendIncomplete`] may be resumed only
    /// with the unaccepted suffix and only when FIN was not already queued.
    pub fn stream_send(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) -> Result<usize, QuicError> {
        match self.application_send_kind() {
            Some(ApplicationPacketKind::ZeroRtt) => {}
            Some(ApplicationPacketKind::OneRtt) if self.state == ConnectionState::Connected => {}
            _ => {
                return Err(QuicError::Transport(
                    TransportErrorCode::StreamStateError,
                    format!(
                        "application data is not sendable while connection state is {:?}",
                        self.state
                    ),
                ));
            }
        }

        let stream = self.streams.get_mut(stream_id).ok_or_else(|| {
            QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("unknown stream {stream_id}"),
            )
        })?;

        if stream.send.is_none() {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("stream {stream_id} is receive-only"),
            ));
        }

        // QUIC-8: Check send state allows sending
        if !matches!(stream.send, Some(SendState::Ready | SendState::Send)) {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("stream {stream_id} send side is closed"),
            ));
        }

        let send_window = stream
            .flow_control
            .send_window()
            .min(self.flow_control.send_window());
        let len = (data.len() as u64).min(send_window) as usize;

        // Only send FIN when all data fits; a short write means the caller
        // still has unsent bytes, so FIN must wait for a later call.
        let actual_fin = fin && len == data.len();

        if len > 0 || actual_fin {
            let offset = stream.send_offset;
            stream.send_offset += len as u64;
            stream.flow_control.on_data_sent(len as u64);
            self.flow_control.on_data_sent(len as u64);

            // QUIC-8: Transition send state (RFC 9000 §3.1)
            if stream.send == Some(SendState::Ready) {
                stream.send = Some(SendState::Send);
            }

            if actual_fin {
                stream.fin_sent = true;
                stream.send = Some(SendState::DataSent);
            }

            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset,
                    fin: actual_fin,
                    data: data[..len].to_vec(),
                }),
            ));
        }

        Ok(len)
    }

    /// Write an entire application buffer, waiting for QUIC flow-control credit.
    ///
    /// Unlike [`Self::stream_send`], this method does not expose short writes.
    /// It flushes queued data and polls the connection whenever the peer's
    /// connection- or stream-level send window prevents completing the buffer.
    pub async fn stream_send_all(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) -> Result<(), QuicError> {
        self.stream_send_all_with_timeout(
            stream_id,
            data,
            fin,
            &Some(IOTimeout::Duration(DEFAULT_STREAM_SEND_TIMEOUT)),
        )
        .await
    }

    /// Write an entire application buffer with an optional overall deadline.
    ///
    /// A relative timeout is captured once, so repeated flow-control waits do
    /// not restart the caller's budget. `None` preserves an explicitly
    /// unbounded wait that can remain pending until peer credit arrives, the
    /// connection's own idle/lifecycle handling fires, or the driver reports a
    /// terminal failure; [`Self::stream_send_all`] uses a finite default.
    /// Terminal local reactor shutdown interrupting a flow-control wait
    /// reports the typed [`QuicError::ReactorShutdown`], never
    /// [`QuicError::ConnectionDraining`].
    /// If the operation fails after queuing a prefix, the returned
    /// [`QuicError::StreamSendIncomplete`] reports the accepted byte count.
    /// Retrying the complete buffer would duplicate application data. Success
    /// means the complete buffer and requested FIN were queued in the transport;
    /// callers still drive [`Self::flush`] or [`Self::poll`] to put them on wire.
    pub async fn stream_send_all_with_timeout(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        self.stream_send_all_with_progress(stream_id, data, fin, timeout, &mut 0)
            .await
    }

    /// Like [`Self::stream_send_all_with_timeout`], also recording bytes queued
    /// from this buffer before every suspension. Initialize `accepted` to zero
    /// in case the future is never polled. After dropping a pending future,
    /// only the suffix `&data[accepted..]` may be retried. A nonempty buffer's
    /// FIN is accepted only with the last byte. This count says nothing about
    /// delivery or acknowledgement.
    pub async fn stream_send_all_with_progress(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        timeout: &Option<IOTimeout>,
        accepted: &mut usize,
    ) -> Result<(), QuicError> {
        *accepted = 0;
        if self.endpoint_managed {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                "endpoint-managed connections must use QuicEndpoint::stream_send_all_with_timeout"
                    .into(),
            ));
        }
        let mut driver = ConnectionStreamSendDriver {
            connection: self,
            stream_id,
            accepted,
        };
        stream_send_all_with_timeout(&mut driver, data, fin, timeout).await
    }

    /// Cancel both directions of an application stream.
    ///
    /// Queues `STOP_SENDING` for a live receive side and `RESET_STREAM` for a
    /// live send side, discards locally buffered receive data, and transitions
    /// both local state machines to terminal states. The queued frames are sent
    /// by the next connection flush or poll. Re-cancelling a stream already
    /// retired by transport garbage collection is an idempotent no-op.
    /// On bidirectional streams, the local cancellation notification remains
    /// retained until [`Self::stream_recv`] reports it. A later peer
    /// `RESET_STREAM` supersedes that notice when cancellation interrupted a
    /// live receive side; RFC 9000 keeps a completed-data `DataRecvd`/`DataRead`
    /// side unchanged, so a cancellation installed after completed data remains
    /// the observable notice. Either form consumes bounded notification capacity
    /// while pending. Use [`Self::abandon_stream`] instead when the caller will
    /// never read that terminal notification.
    /// Returns `true` only when cancellation creates a new local cancellation
    /// outcome or queues a reset frame. Advancing an already peer-reset receive
    /// side to `ResetRead` preserves that peer error and returns `false` because
    /// it adds no local cancellation outcome or wire work.
    ///
    /// A defensive internal-state invariant failure terminates the connection
    /// and returns [`QuicError::InternalInvariant`]. Callers must treat that result as
    /// connection-terminal rather than as a recoverable per-stream failure.
    pub fn cancel_stream(
        &mut self,
        stream_id: StreamId,
        application_error_code: u64,
    ) -> Result<bool, QuicError> {
        self.cancel_stream_with_notification_policy(stream_id, application_error_code, false, true)
    }

    fn cancel_stream_with_notification_policy(
        &mut self,
        stream_id: StreamId,
        application_error_code: u64,
        discard_receive_notifications: bool,
        reset_send_half: bool,
    ) -> Result<bool, QuicError> {
        if application_error_code > packet::MAX_VARINT {
            return Err(QuicError::InvalidFrame(format!(
                "application error code {application_error_code} exceeds QUIC maximum {}",
                packet::MAX_VARINT,
            )));
        }

        if self.streams.is_retired(stream_id) {
            return Ok(discard_receive_notifications
                && self.streams.discard_retired_receive_notification(stream_id));
        }

        let cancellation_would_await_final_size =
            self.streams.get(stream_id).is_some_and(|stream| {
                stream.recv == Some(RecvState::Recv) && stream.final_size.is_none()
            });
        if cancellation_would_await_final_size
            && self.streams.cancelled_recv_streams_awaiting_final_size()
                >= MAX_CANCELLED_RECV_STREAMS
        {
            return Err(QuicError::CancelledReceiveCapacityExhausted {
                limit: MAX_CANCELLED_RECV_STREAMS,
            });
        }

        let stream = self.streams.get_mut(stream_id).ok_or_else(|| {
            QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("unknown stream {stream_id}"),
            )
        })?;

        let (
            target_recv,
            clear_receive_buffer,
            install_local_cancel,
            stop_receiving,
            receive_cancelled,
            abandonment_terminalized_receive,
        ) = match stream.recv {
            state @ (None | Some(RecvState::DataRead | RecvState::ResetRead)) => {
                (state, false, false, false, false, false)
            }
            Some(RecvState::DataRecvd) => {
                if stream.final_size.is_none() {
                    let reason =
                        format!("stream {stream_id} reached DataRecvd without a final size");
                    return Err(self.fail_internal_invariant(reason));
                }
                (Some(RecvState::DataRead), true, true, false, true, false)
            }
            Some(RecvState::ResetRecvd) => {
                (Some(RecvState::ResetRead), true, false, false, false, true)
            }
            Some(RecvState::Recv | RecvState::SizeKnown) => {
                (Some(RecvState::ResetRead), true, true, true, true, false)
            }
        };
        let receive_notification_policy_changed = discard_receive_notifications
            && target_recv.is_some()
            && (!stream.receive_notifications_discarded()
                || stream.pending_peer_reset_error_code().is_some()
                || stream.pending_local_cancel_error_code().is_some());

        if discard_receive_notifications {
            if let Some(target_recv) = target_recv {
                if !stream.terminalize_and_suppress_receive_notifications(
                    target_recv,
                    clear_receive_buffer,
                    target_recv == RecvState::ResetRead || install_local_cancel,
                ) {
                    let reason = format!(
                        "stream {stream_id} cancellation did not terminalize the receive side"
                    );
                    return Err(self.fail_internal_invariant(reason));
                }
            }
        } else if !stream.apply_local_receive_cancellation(
            target_recv,
            clear_receive_buffer,
            install_local_cancel.then_some(application_error_code),
        ) {
            let reason =
                format!("stream {stream_id} cancellation produced an invalid receive state");
            return Err(self.fail_internal_invariant(reason));
        }

        if clear_receive_buffer {
            self.flow_control.discard_received(&mut stream.flow_control);
        }
        let reset_sending = reset_send_half
            && match stream.send {
                None
                | Some(SendState::DataRecvd | SendState::ResetSent | SendState::ResetRecvd) => {
                    false
                }
                Some(SendState::Ready | SendState::Send | SendState::DataSent) => {
                    stream.send = Some(SendState::ResetSent);
                    true
                }
            };
        let final_size = stream.send_offset;

        if stop_receiving {
            if cancellation_would_await_final_size {
                self.streams.begin_cancelled_recv_wait();
            }
            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::StopSending {
                    stream_id,
                    application_error_code,
                },
            ));
        }
        if reset_sending {
            // Once RESET_STREAM is queued, RFC 9000 section 3.1 forbids any
            // further STREAM or STREAM_DATA_BLOCKED frames for this stream.
            self.discard_pending_stream_send_frames(stream_id);
            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id,
                    application_error_code,
                    final_size,
                },
            ));
        }

        Ok(receive_cancelled
            || (discard_receive_notifications && abandonment_terminalized_receive)
            || receive_notification_policy_changed
            || reset_sending)
    }

    /// Abandon both directions of an application stream without retaining a
    /// terminal receive notification for the caller.
    ///
    /// This is intended for higher protocol layers that have permanently
    /// discarded their stream bookkeeping and will never call
    /// [`stream_recv`](Self::stream_recv) again. Unlike
    /// [`cancel_stream`](Self::cancel_stream), a later peer `RESET_STREAM` does
    /// not create an unread notification that can backpressure future stream
    /// opens. If the bounded cancelled-receive ledger is already full, this
    /// returns [`QuicError::CancelledReceiveCapacityExhausted`] without
    /// mutating the stream or connection. Because RFC 9000 final-size
    /// validation cannot be released for one live connection, the caller can
    /// then retry after peer FIN/RESET_STREAM progress, close gracefully, or
    /// abandon the entire connection. Repeating `abandon_stream` cannot release
    /// a slot held by a non-cooperating peer. Once peer FIN or RESET_STREAM
    /// supplies the final size, the already-`ResetRead` receive side becomes
    /// eligible for transport GC and peer `MAX_STREAMS` replenishment once an
    /// independent send half is also terminal, without retaining a typed
    /// notification. As a defensive invariant check, a future internal
    /// transition that failed to select a valid terminal receive target would
    /// enter peer-visible connection closing and return
    /// [`QuicError::InternalInvariant`] before
    /// mutating the stream. Every receive-bearing arm selects a valid target
    /// for internally consistent state; a send-only stream has no receive
    /// transition to apply.
    ///
    /// Returns `true` when this call changes receive state or notification
    /// policy, discards a retained notification for an already-retired stream,
    /// or queues new send-side `RESET_STREAM` work. The receive transition can
    /// make the result `true` without retaining a local cancellation notice.
    /// Returns `false` for an already-retired stream without a retained notice,
    /// or when neither half requires new abandonment state, policy, or wire
    /// work.
    pub fn abandon_stream(
        &mut self,
        stream_id: StreamId,
        application_error_code: u64,
    ) -> Result<bool, QuicError> {
        self.cancel_stream_with_notification_policy(stream_id, application_error_code, true, true)
    }

    /// Discard the receive half while preserving all outbound data and its FIN.
    /// Returns true when local receive state or a pending receive notification changes.
    /// Queues STOP_SENDING for a live receive half that still needs the peer to stop.
    /// On a retired stream it consumes a retained notification, if present.
    /// [`QuicError::CancelledReceiveCapacityExhausted`] preserves both halves so callers
    /// can retry after peer final-size progress. An internal invariant failure is terminal.
    pub fn abandon_stream_receive(
        &mut self,
        stream_id: StreamId,
        code: u64,
    ) -> Result<bool, QuicError> {
        self.cancel_stream_with_notification_policy(stream_id, code, true, false)
    }

    /// Read data from a stream's receive buffer.
    ///
    /// Returns `(bytes_read, fin)`. Callers using the low-level connection
    /// driver must drain buffered data with a non-empty `buf` before awaiting
    /// [`poll`](Self::poll): keep reading while `bytes_read > 0`, and poll only
    /// after `(0, false)`. A zero-length buffer never copies payload bytes or
    /// advances the receive offset. It may remove a defensive zero-length
    /// reassembly entry at that offset, but it still cannot establish that the
    /// stream is drained and must not be used as the drain signal. A direct
    /// `stream_recv` call can still report a
    /// known FIN at the current receive offset or surface a pending stream-reset
    /// error; [`QuicStream`](crate::QuicStream) follows `AsyncRead` convention
    /// and short-circuits an empty caller buffer to `Ok(0)` without making this
    /// probe. A stream-reset
    /// error is reported exactly once: observing it marks the reset as read, so
    /// later reads return `(0, false)`. Local receive cancellation similarly
    /// reports [`QuicError::StreamCancelled`] exactly once. Direct
    /// `stream_recv` callers that choose an empty-buffer probe must not discard
    /// either error. This raw-API rule is deliberately distinct from
    /// [`QuicStream`](crate::QuicStream)'s conventional zero-length `AsyncRead`
    /// no-op described above. Once
    /// transport GC has retired a terminal receive stream, its bounded history
    /// retains only an unread reset/cancellation notification; later reordered
    /// STREAM or RESET_STREAM frames are ignored as permitted by RFC 9000
    /// section 3. After that one-shot notification has been observed, retired
    /// streams return `(0, false)` and cannot report FIN. Cancellation-aware
    /// callers must therefore use
    /// [`is_stream_receive_active`](Self::is_stream_receive_active) as the
    /// termination test instead of looping only until `fin == true`.
    /// An explicitly discarded reset also returns `(0, false)` and moves
    /// directly to `ResetRead`; it never recreates a terminal notification.
    /// If internally inconsistent state retains a terminal notification before
    /// its receive state is terminal, if `ResetRecvd` retains no notice, or if
    /// the projected final read lacks clean-drain proof, validation fails before
    /// mutation: this leaves the stream and caller buffer untouched, enters
    /// peer-visible connection closing, and returns
    /// [`QuicError::InternalInvariant`]. A defensive post-application self-check
    /// can detect a future planning/application divergence only after the read
    /// plan has been applied. In that case the connection still enters closing:
    /// zero progress returns the invariant error directly, while copied bytes
    /// are returned with `fin == false` so consumption is never hidden.
    /// Polling after a partial read can wait for another datagram even though
    /// this stream still has readable bytes buffered.
    pub fn stream_recv(
        &mut self,
        stream_id: StreamId,
        buf: &mut [u8],
    ) -> Result<(usize, bool), QuicError> {
        if self.streams.get(stream_id).is_none() {
            if let Some(error_code) = self.streams.take_retired_receive_reset_error(stream_id) {
                return Err(QuicError::StreamReset(error_code));
            }
            if let Some(error_code) = self.streams.take_retired_receive_cancel_error(stream_id) {
                return Err(QuicError::StreamCancelled(error_code));
            }
            if self.streams.is_retired_receive_stream(stream_id) {
                return Ok((0, false));
            }
            if self.streams.is_retired_send_stream(stream_id) {
                return Err(QuicError::Transport(
                    TransportErrorCode::StreamStateError,
                    format!("stream {stream_id} is send-only"),
                ));
            }
        }
        let stream = self.streams.get_mut(stream_id).ok_or_else(|| {
            QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("unknown stream {stream_id}"),
            )
        })?;

        if stream.recv.is_none() {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("stream {stream_id} is send-only"),
            ));
        }

        // QUIC-8: Check for reset. ResetRecvd is terminal even when the
        // application previously discarded the notification and no error code
        // remains to report; always advance it so transport GC can retire the
        // stream and replenish peer stream credit.
        if stream.recv == Some(RecvState::ResetRecvd) {
            return match stream.consume_reset_received_notification() {
                Ok(ConsumedReceiveNotification::PeerReset(error_code)) => {
                    Err(QuicError::StreamReset(error_code))
                }
                Ok(ConsumedReceiveNotification::LocalCancellation(error_code)) => {
                    Err(QuicError::StreamCancelled(error_code))
                }
                Ok(ConsumedReceiveNotification::Suppressed) => Ok((0, false)),
                Err(()) => {
                    let reason = format!(
                        "stream {stream_id} reached ResetRecvd without a terminal notification"
                    );
                    // This state is unreachable through validated transitions.
                    // Enter peer-visible connection closing rather than
                    // returning a repeatable per-stream error that can never
                    // become GC eligible or replenish peer stream credit.
                    Err(self.fail_internal_invariant(reason))
                }
            };
        }
        if let Some(error_code) = stream.reset_error_code {
            if !stream.suppress_receive_notifications() {
                let reason = format!(
                    "stream {stream_id} receive side was not terminal before peer-reset notification suppression"
                );
                return Err(self.fail_internal_invariant(reason));
            }
            return Err(QuicError::StreamReset(error_code));
        }
        if let Some(error_code) = stream.local_cancel_error_code {
            if !stream.suppress_receive_notifications() {
                let reason = format!(
                    "stream {stream_id} receive side was not terminal before local-cancellation notification suppression"
                );
                return Err(self.fail_internal_invariant(reason));
            }
            return Err(QuicError::StreamCancelled(error_code));
        }
        if stream.recv == Some(RecvState::DataRead) && stream.discard_receive_notifications {
            return Ok((0, false));
        }
        if stream.recv == Some(RecvState::ResetRead) {
            return Ok((0, false));
        }

        // Project this read before mutating either stream state or the caller's
        // buffer. Ordinary partial reads need no terminal proof, but a read that
        // would reach final size must also consume every remaining reassembly
        // segment and contain no abnormal evidence. This keeps invariant errors
        // side-effect free instead of draining bytes and returning only Err.
        let mut planned_total = 0;
        let mut planned_offset = stream.recv_offset;
        let mut planned_entry_count = 0;
        let mut partial_chunk_remaining = false;
        while let Some(data) = stream.recv_buf.get(&planned_offset) {
            if data.is_empty() {
                // The application loop below removes this defensive empty
                // segment and stops without advancing the receive offset.
                planned_entry_count += 1;
                break;
            }
            if planned_total == buf.len() {
                break;
            }
            // The application loop removes this entry before copying either
            // all of it or a prefix. Do not count the next entry merely because
            // it was inspected after the caller's buffer became full.
            planned_entry_count += 1;
            let copy_len = data.len().min(buf.len() - planned_total);
            planned_total += copy_len;
            planned_offset += copy_len as u64;
            if copy_len < data.len() {
                partial_chunk_remaining = true;
                break;
            }
        }
        let reaches_final_size = stream
            .final_size
            .is_some_and(|final_size| planned_offset >= final_size);
        if reaches_final_size {
            // Prove directly that the projection visited every buffered entry
            // in the exact contiguous run the application loop will remove.
            // Range containment alone is insufficient: an overlapping
            // defensive entry can sit strictly inside that run without ever
            // becoming the loop's next offset. Any such entry, stale prefix,
            // overflowed range, partial suffix, or non-contiguous segment
            // triggers the fail-closed invariant path before mutation.
            let projected_read_start = stream.recv_offset;
            let receive_buffer_empty_after_read = !partial_chunk_remaining
                && planned_entry_count == stream.recv_buf.len()
                && stream.recv_buf.iter().all(|(&offset, data)| {
                    offset >= projected_read_start
                        && offset
                            .checked_add(data.len() as u64)
                            .is_some_and(|end| end <= planned_offset)
                });
            if !stream.can_finish_clean_receive_delivery_after(
                planned_offset,
                receive_buffer_empty_after_read,
            ) {
                let reason = format!(
                    "stream {stream_id} reached its final size without a valid clean receive drain"
                );
                return Err(self.fail_internal_invariant(reason));
            }
        }

        let mut total = 0;
        let mut is_fin = false;

        loop {
            let offset = stream.recv_offset;
            match stream.recv_buf.get(&offset) {
                None => break,
                Some(data) if data.is_empty() => {
                    // Empty defensive segments carry no application data, so
                    // removing one is consistent even for a zero-length caller
                    // buffer and lets an already-known zero-length FIN surface.
                    stream.recv_buf.remove(&offset);
                    break;
                }
                Some(_) if total == buf.len() => break,
                Some(_) => {}
            }
            let Some(mut data) = stream.recv_buf.remove(&offset) else {
                // The entry was inspected immediately above with no intervening
                // map mutation. Fail soft if future edits invalidate that local
                // proof instead of panicking on a peer-driven receive path.
                break;
            };
            let copy_len = data.len().min(buf.len() - total);
            let (first, second) = data.as_slices();
            let head = first.len().min(copy_len);
            buf[total..total + head].copy_from_slice(&first[..head]);
            buf[total + head..total + copy_len].copy_from_slice(&second[..copy_len - head]);
            total += copy_len;
            stream.recv_offset += copy_len as u64;

            if copy_len < data.len() {
                data.drain(..copy_len);
                // Do not retain a large allocation for a short unread tail.
                if data.capacity() / 4 > data.len() {
                    data.shrink_to_fit();
                }
                stream.recv_buf.insert(stream.recv_offset, data);
                break;
            }
        }

        if reaches_final_size {
            // The projection above validated these exact post-read values
            // before mutation. Keep the release-mode check in case a future
            // edit makes planning and application diverge.
            if !stream.finish_clean_receive_delivery() {
                let reason = format!(
                    "stream {stream_id} clean receive delivery diverged from its validated plan"
                );
                return self.fail_stream_receive_after_progress(total, reason);
            }
            is_fin = true;
        }

        self.flow_control
            .consume_through(&mut stream.flow_control, stream.recv_offset);
        Ok((total, is_fin))
    }

    // ---- Connection driver ----

    /// Drive the connection — send and receive packets. Call this in a loop.
    ///
    /// This can wait for socket input. After [`stream_recv`](Self::stream_recv)
    /// returns data without FIN, drain the stream with a non-empty buffer until
    /// it returns `(0, false)` before polling again.
    pub async fn poll(&mut self) -> Result<(), QuicError> {
        self.poll_with_timeout(&None).await
    }

    /// Drive the connection forward with an optional I/O timeout.
    ///
    /// Identical to [`poll`](Self::poll), but applies one overall deadline to
    /// socket receive, paced sends, and pending packet flushes. A `TimedOut`
    /// I/O error is returned as `QuicError::Io` when that deadline expires
    /// on a live connection. Once timer maintenance finishes closing or
    /// draining, polling returns [`QuicError::ConnectionDraining`] even if
    /// the caller's deadline has also elapsed. Idle expiry returns
    /// [`QuicError::ConnectionClosed`] with reason `idle timeout`.
    /// The idle check uses the time the socket receive returned, so a
    /// delay copying or processing a timely datagram cannot make it late.
    /// An expired budget skips a new socket receive even if input is
    /// queued. Use a fresh deadline on the next poll to read that input.
    /// As with [`poll`](Self::poll), drain buffered stream data before waiting.
    /// A standalone receive backs off from 1 to 64 ms when an internal
    /// timer stays due. Earlier caller and protocol deadlines still win.
    /// Prefer [`IOTimeout::monotonic`] for long waits. An absolute wall
    /// deadline competing with a protocol timer can cancel and rearm an
    /// idle UDP receive every 25 ms to check both clocks.
    pub async fn poll_with_timeout(
        &mut self,
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        let operation_deadline = timeout
            .as_ref()
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.poll_before(operation_deadline).await
    }

    pub(crate) async fn poll_before(
        &mut self,
        operation_deadline: Option<RequestedDeadline>,
    ) -> Result<(), QuicError> {
        self.check_expiry(Instant::now())?;

        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining
        ) {
            let mut recv_timed_out = false;
            let mut requested_timeout_armed = false;
            if self.state == ConnectionState::Closing && !self.incoming_datagrams.is_empty() {
                self.closing_response_pending = true;
            }
            self.incoming_datagrams.clear();
            if !self.endpoint_managed {
                let now = Instant::now();
                self.handle_internal_timers(now)?;
                let mut wait = ReceiveWait::new(
                    operation_deadline,
                    self.close_deadline(),
                    now,
                    SystemTime::now(),
                );
                let result = wait.recv(&mut self.socket, &mut self.recv_buf).await;
                requested_timeout_armed = wait.caller_timeout;
                match result {
                    Ok(_) => {
                        if self.state == ConnectionState::Closing {
                            self.closing_response_pending = true;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        recv_timed_out = true;
                    }
                    Err(e) => return Err(QuicError::Io(e)),
                }
            }

            // The receive may have used the entire remaining close interval.
            self.flush_pending_connection_close(operation_deadline.into())
                .await?;
            if recv_timed_out
                && (requested_timeout_armed
                    || operation_deadline.is_some_and(|deadline| {
                        deadline.has_elapsed(Instant::now(), SystemTime::now())
                    }))
            {
                return Err(requested_deadline_timeout(
                    "timed out polling a closing QUIC connection",
                ));
            }
            return Ok(());
        }

        // Process queued datagrams from endpoint (QUIC-6)
        while let Some(data) = self.incoming_datagrams.pop_front() {
            self.process_datagram(&data)?;
        }

        let maintained_at = Instant::now();
        self.handle_internal_timers(maintained_at)?;
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining
        ) {
            self.flush_pending_connection_close(operation_deadline.into())
                .await?;
            return Ok(());
        }

        // A short read through FIN can release a peer stream slot without
        // releasing enough bytes to trigger MAX_DATA. Collect before sleeping
        // when idle. An active flush already collects before packet assembly.
        self.process_tls_output()?;
        let mut flush = self.has_pending_send_work();
        if !flush {
            self.streams.gc_closed_streams();
            flush = self.streams.has_pending_stream_limits();
        }
        if flush {
            self.send_pending_frames_before(operation_deadline.into())
                .await?;
        }

        // In standalone mode, receive directly from socket
        if !self.endpoint_managed {
            let internal_deadline = self.recv_deadline_after_maintenance(
                maintained_at,
                Instant::now(),
                self.expired_internal_rearm_delay,
            );
            let now_instant = Instant::now();
            let internal_deadline = allow_receive_after_maintenance(
                &mut self.previous_short_wait,
                internal_deadline,
                now_instant,
            );
            let mut wait = ReceiveWait::new(
                operation_deadline,
                internal_deadline,
                now_instant,
                SystemTime::now(),
            );
            let mut recv_timeout_error = None;
            // Fall through for the first timer crossed during the send.
            if wait.caller_timeout || internal_deadline.is_none_or(|end| end > now_instant) {
                let received = wait.recv(&mut self.socket, &mut self.recv_buf).await;
                self.gap_clock.advance(now_instant.elapsed());
                match received {
                    Ok(received) => self.process_received_datagram(received)?,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        recv_timeout_error = Some(e);
                    }
                    Err(e) => return Err(QuicError::Io(e)),
                }
            }
            let now = Instant::now();
            self.handle_internal_timers(now)?;
            if let Some(error) = recv_timeout_error {
                self.expired_internal_rearm_delay = next_expired_internal_rearm_delay(
                    self.expired_internal_rearm_delay,
                    self.next_internal_deadline(),
                    maintained_at,
                );
                if wait.caller_timeout
                    || operation_deadline
                        .is_some_and(|deadline| deadline.has_elapsed(now, SystemTime::now()))
                {
                    return Err(requested_deadline_timeout(
                        "timed out polling a QUIC connection",
                    ));
                }
                if internal_deadline.is_none_or(|deadline| now < deadline) {
                    return Err(QuicError::Io(error));
                }
            }
        } else {
            self.handle_internal_timers(Instant::now())?;
        }
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining
        ) {
            self.flush_pending_connection_close(operation_deadline.into())
                .await?;
            return Ok(());
        }

        // Process TLS output (CRYPTO frames to send)
        self.process_tls_output()?;

        // Send pending frames (includes ACK generation)
        if self.has_pending_send_work() {
            self.send_pending_frames_before(operation_deadline.into())
                .await?;
        }

        // Periodically garbage-collect fully closed streams (QUIC-8)
        self.streams.gc_closed_streams();

        Ok(())
    }

    /// Feed a datagram from an external source (used by QuicEndpoint).
    pub fn feed_datagram(&mut self, data: &[u8]) -> Result<(), QuicError> {
        self.feed_datagram_from_with_ecn(data, self.peer_addr, None, Instant::now())
    }

    /// Feed a datagram and its source address from an external source.
    pub fn feed_datagram_from(
        &mut self,
        data: &[u8],
        peer_addr: SocketAddr,
    ) -> Result<(), QuicError> {
        self.feed_datagram_from_with_ecn(data, peer_addr, None, Instant::now())
    }

    pub(crate) fn feed_datagram_from_with_ecn(
        &mut self,
        data: &[u8],
        peer_addr: SocketAddr,
        ecn: Option<UdpEcnCodepoint>,
        received_at: Instant,
    ) -> Result<(), QuicError> {
        self.feed_datagram_from_with_ecn_classified(data, peer_addr, ecn, received_at)
            .map_err(DatagramProcessingError::into_error)
    }

    pub(crate) fn feed_datagram_from_with_ecn_classified(
        &mut self,
        data: &[u8],
        peer_addr: SocketAddr,
        ecn: Option<UdpEcnCodepoint>,
        received_at: Instant,
    ) -> Result<(), DatagramProcessingError> {
        if self.state == ConnectionState::Closing {
            let _ = (data, peer_addr, ecn);
            self.closing_response_pending = true;
            return Ok(());
        }
        if matches!(
            self.state,
            ConnectionState::Draining | ConnectionState::Closed
        ) {
            return Ok(());
        }
        self.process_datagram_from_with_ecn_classified(data, peer_addr, ecn, received_at)?;
        if !matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        ) {
            self.process_tls_output()
                .map_err(DatagramProcessingError::authenticated)?;
        }
        Ok(())
    }

    /// Send any pending frames. Must be called after `feed_datagram()`.
    pub async fn flush(&mut self) -> Result<(), QuicError> {
        self.flush_before(SendDeadline::default()).await
    }

    /// Send pending frames while bounding pacing and UDP readiness waits.
    ///
    /// A timeout before UDP submission leaves unsent frames available for retry.
    /// After submission the datagram may already be on the wire. Its bytes stay
    /// charged and active-path packets are tracked for ACK or loss recovery.
    /// A subsequent flush drives the remaining work and any due retransmission.
    pub async fn flush_with_timeout(
        &mut self,
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        let deadline = timeout
            .as_ref()
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.flush_before(deadline.into()).await
    }

    pub(crate) async fn flush_before(&mut self, deadline: SendDeadline) -> Result<(), QuicError> {
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining
        ) {
            self.flush_pending_connection_close(deadline).await?;
            return Ok(());
        }
        if matches!(
            self.state,
            ConnectionState::Draining | ConnectionState::Closed
        ) {
            return Ok(());
        }
        self.check_expiry(Instant::now())?;
        self.process_tls_output()?;
        self.send_pending_frames_before(deadline).await
    }

    /// Close the connection with an application error.
    pub async fn close(&mut self, error_code: u64, reason: &[u8]) -> Result<(), QuicError> {
        self.close_before(error_code, reason, None).await
    }

    /// Close the connection with an application error under a caller deadline.
    ///
    /// The deadline bounds pacing delay and UDP socket readiness while sending
    /// CONNECTION_CLOSE. While the closing interval is live, a caller
    /// timeout leaves this connection in `Closing` so a
    /// standalone caller may retry with [`flush_with_timeout`](Self::flush_with_timeout)
    /// or abandon it.
    pub async fn close_with_timeout(
        &mut self,
        error_code: u64,
        reason: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        let deadline = timeout
            .as_ref()
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.close_before(error_code, reason, deadline).await
    }

    pub(crate) async fn close_before(
        &mut self,
        error_code: u64,
        reason: &[u8],
        deadline: Option<RequestedDeadline>,
    ) -> Result<(), QuicError> {
        if matches!(
            self.state,
            ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
        ) {
            return Ok(());
        }

        self.check_expiry(Instant::now())?;
        if !self.initiate_application_close(error_code, reason) {
            return Err(QuicError::Transport(
                TransportErrorCode::InternalError,
                "no packet protection keys available to send CONNECTION_CLOSE".into(),
            ));
        }
        self.flush_pending_connection_close(deadline.into()).await
    }

    // ---- Datagram processing (receive path) ----

    /// Check if a datagram is a stateless reset (RFC 9000 §10.3).
    ///
    /// A stateless reset looks like a short header packet whose last 16 bytes
    /// match a known peer stateless reset token.  The datagram must be at
    /// least 21 bytes (1 header + 4 random + 16 token) to be valid.
    fn is_stateless_reset(&self, data: &[u8]) -> bool {
        if data.len() < MIN_STATELESS_RESET_LEN {
            return false;
        }
        // Must have short header form (first bit = 0)
        if data[0] & 0x80 != 0 {
            return false;
        }
        let token_start = data.len() - 16;
        let token: [u8; 16] = data[token_start..].try_into().unwrap();
        self.cid_manager.is_peer_stateless_reset_token(&token)
    }

    fn should_silently_drop_protected_packet(err: &QuicError) -> bool {
        matches!(
            err,
            QuicError::InvalidPacket(msg)
                if matches!(
                    msg.as_str(),
                    "AEAD decryption failed" | "header protection decrypt failed"
                )
        )
    }

    /// Emit an opt-in trace without formatting silent-drop diagnostics unless
    /// tracing is enabled. Protected-packet failures are peer-controlled and
    /// can repeat without terminating the connection.
    fn trace_event(message: impl FnOnce() -> String) {
        if let Some(output) = trace_output() {
            write_trace(output, message());
        }
    }

    fn frame_kind(frame: &Frame) -> &'static str {
        match frame {
            Frame::Padding => "Padding",
            Frame::Ping => "Ping",
            Frame::Ack(_) => "Ack",
            Frame::Crypto(_) => "Crypto",
            Frame::NewToken { .. } => "NewToken",
            Frame::Stream(_) => "Stream",
            Frame::MaxData { .. } => "MaxData",
            Frame::MaxStreamData { .. } => "MaxStreamData",
            Frame::MaxStreams { .. } => "MaxStreams",
            Frame::DataBlocked { .. } => "DataBlocked",
            Frame::StreamDataBlocked { .. } => "StreamDataBlocked",
            Frame::StreamsBlocked { .. } => "StreamsBlocked",
            Frame::ResetStream { .. } => "ResetStream",
            Frame::ConnectionClose { .. } => "ConnectionClose",
            Frame::HandshakeDone => "HandshakeDone",
            Frame::PathChallenge { .. } => "PathChallenge",
            Frame::PathResponse { .. } => "PathResponse",
            Frame::NewConnectionId { .. } => "NewConnectionId",
            Frame::RetireConnectionId { .. } => "RetireConnectionId",
            Frame::StopSending { .. } => "StopSending",
        }
    }

    fn process_received_datagram(&mut self, received: ReceivedDatagram) -> Result<(), QuicError> {
        self.expired_internal_rearm_delay = EXPIRED_INTERNAL_DEADLINE_REARM_DELAY;
        self.previous_short_wait = false;
        let datagram = self.recv_buf[..received.len].to_vec();
        self.process_datagram_from_with_ecn(
            &datagram,
            received.peer_addr,
            received.ecn,
            received.received_at,
        )
    }

    /// Process an incoming UDP datagram, handling coalesced packets.
    pub(crate) fn process_datagram(&mut self, data: &[u8]) -> Result<(), QuicError> {
        self.process_datagram_from_with_ecn(data, self.peer_addr, None, Instant::now())
    }

    fn process_datagram_from_with_ecn(
        &mut self,
        data: &[u8],
        peer_addr: SocketAddr,
        ecn: Option<UdpEcnCodepoint>,
        received_at: Instant,
    ) -> Result<(), QuicError> {
        self.process_datagram_from_with_ecn_classified(data, peer_addr, ecn, received_at)
            .map_err(DatagramProcessingError::into_error)
    }

    fn process_datagram_from_with_ecn_classified(
        &mut self,
        data: &[u8],
        peer_addr: SocketAddr,
        ecn: Option<UdpEcnCodepoint>,
        received_at: Instant,
    ) -> Result<(), DatagramProcessingError> {
        // Both drivers can extend the socket wait for fairness. Check the
        // connection's original idle deadline before a packet can refresh it.
        if self.expire_idle_if_due(received_at) {
            // Local timer expiry is terminal even though the packet has
            // not been authenticated. It must survive endpoint cleanup.
            return Err(DatagramProcessingError::unauthenticated_terminal(
                Self::idle_timeout_error(),
            ));
        }
        let cid_len = self.cid_manager.cid_len() as usize;
        let mut remaining = data;
        let mut authenticated_datagram = false;

        while !remaining.is_empty() {
            let header = match packet::header::parse_header(remaining, cid_len) {
                Ok(h) => h,
                Err(e) => {
                    // If header parsing fails, check for stateless reset
                    // before propagating the error.
                    if self.is_stateless_reset(remaining) {
                        self.enter_draining();
                        return Ok(());
                    }
                    return Err(DatagramProcessingError::unauthenticated(e));
                }
            };

            match header {
                PacketHeader::Long(ref h) => {
                    let space = match h.packet_type {
                        LongPacketType::Initial => PacketNumberSpace::Initial,
                        LongPacketType::Handshake => PacketNumberSpace::Handshake,
                        LongPacketType::ZeroRtt => PacketNumberSpace::ApplicationData,
                        LongPacketType::Retry => {
                            // QUIC-12: Client-side Retry handling (RFC 9000 §17.2.5)
                            self.process_retry(remaining, h)
                                .map_err(DatagramProcessingError::unauthenticated)?;
                            return Ok(());
                        }
                    };

                    // Parse type-specific fields to find packet boundaries
                    let packet_end = match h.packet_type {
                        LongPacketType::Initial => {
                            let fields = crate::packet::initial::parse_initial_fields(
                                remaining,
                                h.header_len,
                                h.first_byte,
                            )
                            .map_err(DatagramProcessingError::unauthenticated)?;
                            fields.pn_offset + fields.length as usize
                        }
                        LongPacketType::Handshake => {
                            let fields = crate::packet::handshake::parse_handshake_fields(
                                remaining,
                                h.header_len,
                                h.first_byte,
                            )
                            .map_err(DatagramProcessingError::unauthenticated)?;
                            fields.pn_offset + fields.length as usize
                        }
                        LongPacketType::ZeroRtt => {
                            let fields = crate::packet::zero_rtt::parse_zero_rtt_fields(
                                remaining,
                                h.header_len,
                                h.first_byte,
                            )
                            .map_err(DatagramProcessingError::unauthenticated)?;
                            fields.pn_offset + fields.length as usize
                        }
                        LongPacketType::Retry => remaining.len(),
                    };

                    let packet_end = packet_end.min(remaining.len());
                    if self.side == Side::Client && h.packet_type == LongPacketType::ZeroRtt {
                        remaining = &remaining[packet_end..];
                        continue;
                    }
                    let kind = match h.packet_type {
                        LongPacketType::Initial => ReceivedPacketKind::Initial,
                        LongPacketType::Handshake => ReceivedPacketKind::Handshake,
                        LongPacketType::ZeroRtt => ReceivedPacketKind::ZeroRtt,
                        LongPacketType::Retry => unreachable!(),
                    };
                    match self.process_packet(
                        space,
                        kind,
                        &remaining[..packet_end],
                        peer_addr,
                        ecn,
                        received_at,
                    ) {
                        Ok(true) => {
                            self.record_authenticated_datagram_received(
                                peer_addr,
                                data.len(),
                                &mut authenticated_datagram,
                            );
                            self.begin_peer_path_validation(peer_addr);
                        }
                        Ok(false) => {}
                        Err(e)
                            if !e.is_authenticated()
                                && Self::should_silently_drop_protected_packet(&e.error) =>
                        {
                            Self::trace_event(|| {
                                format!(
                                    "drop {:?}/{:?} len={} err={}",
                                    kind, space, packet_end, e.error
                                )
                            });
                        }
                        Err(e) => {
                            if e.is_authenticated() {
                                // Authentication is sufficient to attribute
                                // the whole datagram to this peer for RFC 9000
                                // anti-amplification accounting, even when a
                                // decoded frame is fatal. Path validation is a
                                // separate policy and intentionally remains on
                                // the successful-packet path above.
                                self.record_authenticated_datagram_received(
                                    peer_addr,
                                    data.len(),
                                    &mut authenticated_datagram,
                                );
                            }
                            return Err(e);
                        }
                    }
                    remaining = &remaining[packet_end..];
                }
                PacketHeader::Short(_) => {
                    // Short header packet extends to end of datagram.
                    // If processing fails (decrypt error or no keys), check
                    // for a stateless reset (RFC 9000 §10.3).
                    match self.process_packet(
                        PacketNumberSpace::ApplicationData,
                        ReceivedPacketKind::OneRtt,
                        remaining,
                        peer_addr,
                        ecn,
                        received_at,
                    ) {
                        Ok(true) => {
                            self.record_authenticated_datagram_received(
                                peer_addr,
                                data.len(),
                                &mut authenticated_datagram,
                            );
                            self.begin_peer_path_validation(peer_addr);
                        }
                        Ok(false) => {}
                        Err(e) => {
                            if self.is_stateless_reset(remaining) {
                                self.enter_draining();
                                return Ok(());
                            }
                            if !e.is_authenticated()
                                && Self::should_silently_drop_protected_packet(&e.error)
                            {
                                Self::trace_event(|| {
                                    format!(
                                        "drop {:?}/{:?} len={} err={}",
                                        ReceivedPacketKind::OneRtt,
                                        PacketNumberSpace::ApplicationData,
                                        remaining.len(),
                                        e.error
                                    )
                                });
                                break;
                            }
                            if e.is_authenticated() {
                                // See the long-header branch: fatal plaintext
                                // still grants receive credit, but does not
                                // implicitly validate a newly observed path.
                                self.record_authenticated_datagram_received(
                                    peer_addr,
                                    data.len(),
                                    &mut authenticated_datagram,
                                );
                            }
                            return Err(e);
                        }
                    }
                    // Also check for stateless reset when the packet was
                    // silently dropped (e.g. no keys yet). A legitimate
                    // 1-RTT packet would have been decrypted above.
                    if self.state != ConnectionState::Draining
                        && self.keys.get(PacketNumberSpace::ApplicationData).is_none()
                        && self.is_stateless_reset(remaining)
                    {
                        self.enter_draining();
                        return Ok(());
                    }
                    break;
                }
                PacketHeader::VersionNegotiation {
                    supported_versions, ..
                } => {
                    // QUIC-11: Version Negotiation handling (RFC 9000 §6.2)
                    // If our version is NOT supported, error out. If it IS
                    // supported, silently ignore (potential downgrade attack).
                    if self.side == Side::Client
                        && !supported_versions.contains(&packet::QUIC_VERSION_1)
                    {
                        return Err(DatagramProcessingError::unauthenticated_terminal(
                            QuicError::Transport(
                                TransportErrorCode::InternalError,
                                "server does not support QUIC v1".into(),
                            ),
                        ));
                    }
                    break;
                }
            }
        }

        Ok(())
    }

    /// Process a Retry packet received from the server (RFC 9000 §17.2.5).
    ///
    /// Validates the integrity tag, stores the token, resets Initial crypto
    /// state, and re-queues CRYPTO frames using the new DCID (Retry SCID).
    fn process_retry(
        &mut self,
        data: &[u8],
        header: &packet::header::LongHeader,
    ) -> Result<(), QuicError> {
        // Only clients process Retry packets
        if self.side != Side::Client {
            return Ok(());
        }

        // A client MUST accept and process at most one Retry packet (RFC 9000 §17.2.5.2)
        if self.retry_received {
            return Ok(());
        }

        // Validate the Retry Integrity Tag using the original DCID
        if !crate::packet::retry::verify_retry_integrity_tag(&self.original_dcid, data)? {
            return Err(QuicError::InvalidPacket(
                "retry integrity tag validation failed".into(),
            ));
        }

        // Parse the Retry fields to extract token and new SCID
        let retry = crate::packet::retry::parse_retry_fields(
            data,
            header.header_len,
            header.dcid.clone(),
            header.scid.clone(),
        )?;

        if retry.token.is_empty() {
            return Err(QuicError::InvalidPacket(
                "retry packet has empty token".into(),
            ));
        }

        // Store the token for inclusion in subsequent Initial packets
        self.retry_token = retry.token;
        self.retry_received = true;
        self.expected_retry_source_connection_id = Some(retry.scid.clone());

        // Update the remote CID to the Retry's SCID (RFC 9000 §17.2.5.1)
        self.cid_manager.set_peer_cid(retry.scid.clone());

        // Re-derive Initial keys using the new remote CID (Retry SCID)
        let provider = rustls::crypto::ring::default_provider();
        let new_initial_keys = keys::derive_initial_keys(retry.scid.as_slice(), true, &provider)?;
        self.keys
            .set_from_quic_keys(PacketNumberSpace::Initial, new_initial_keys);

        // Reset Initial packet number space
        self.next_pn[PacketNumberSpace::Initial as usize] = 0;
        self.largest_recv_pn[PacketNumberSpace::Initial as usize] = 0;
        self.largest_recv_pn_time[PacketNumberSpace::Initial as usize] = None;
        self.received_packets[PacketNumberSpace::Initial as usize] = false;
        self.recv_pn_ranges[PacketNumberSpace::Initial as usize].clear();
        self.recv_ecn_counts[PacketNumberSpace::Initial as usize] = EcnCounts::default();
        self.ack_needed[PacketNumberSpace::Initial as usize] = false;
        self.peer_ack_ecn_counts[PacketNumberSpace::Initial as usize] = None;
        self.sent_ecn_counts[PacketNumberSpace::Initial as usize] = EcnCounts::default();
        self.crypto_recv_offset[PacketNumberSpace::Initial as usize] = 0;
        self.crypto_recv_buffered_bytes[PacketNumberSpace::Initial as usize] = 0;
        self.crypto_send_offset[PacketNumberSpace::Initial as usize] = 0;
        self.crypto_recv_buf[PacketNumberSpace::Initial as usize].clear();
        self.sent_frames[PacketNumberSpace::Initial as usize].clear();
        self.probe_copies[PacketNumberSpace::Initial as usize].clear();
        for pkt in self
            .loss_detection
            .take_sent_packets(PacketNumberSpace::Initial)
        {
            self.congestion.on_packet_discarded(pkt.size);
        }

        self.pto_probe_pending = false;
        self.handshake_pto_start = Instant::now();

        // Remove any pending Initial frames (they used the old keys)
        self.pending_frames
            .retain(|(s, _)| *s != PacketNumberSpace::Initial);
        self.requeue_zero_rtt_in_flight();

        // Re-queue the cached ClientHello CRYPTO data with offset 0.
        // write_hs() drains its internal buffer, so calling process_tls_output()
        // again would produce no output. We must use the saved copy.
        if let Some(data) = self.initial_crypto_data.clone() {
            self.crypto_send_offset[PacketNumberSpace::Initial as usize] = data.len() as u64;
            self.pending_frames.push_back((
                PacketNumberSpace::Initial,
                Frame::Crypto(CryptoFrame { offset: 0, data }),
            ));
        }

        Ok(())
    }

    /// Process a single QUIC packet: remove protection, decrypt, parse frames.
    fn process_packet(
        &mut self,
        space: PacketNumberSpace,
        kind: ReceivedPacketKind,
        data: &[u8],
        peer_addr: SocketAddr,
        ecn: Option<UdpEcnCodepoint>,
        recv_time: Instant,
    ) -> Result<bool, DatagramProcessingError> {
        // Make a mutable copy for in-place header protection removal and decryption
        let mut buf = data.to_vec();
        let cid_len = self.cid_manager.cid_len() as usize;
        let is_short_header = !packet::header::is_long_header(buf[0]);

        // Get keys for this space; drop packet if no keys available
        let remote_header_key = match kind {
            ReceivedPacketKind::ZeroRtt => match self.keys.zero_rtt_remote() {
                Some(k) => k.header.as_ref(),
                None => return Ok(false),
            },
            _ => match self.keys.get(space) {
                Some(k) => k.remote_header.as_ref(),
                None => return Ok(false),
            },
        };

        let parsed_header = packet::header::parse_header(&buf, cid_len)
            .map_err(DatagramProcessingError::unauthenticated)?;
        let packet_dcid = match &parsed_header {
            PacketHeader::Long(header) => &header.dcid,
            PacketHeader::Short(header) => &header.dcid,
            PacketHeader::VersionNegotiation { .. } => return Ok(false),
        };

        // Determine pn_offset based on packet type
        let (pn_offset, payload_end) = match &parsed_header {
            PacketHeader::Long(h) => match h.packet_type {
                LongPacketType::Initial => {
                    let fields = crate::packet::initial::parse_initial_fields(
                        &buf,
                        h.header_len,
                        h.first_byte,
                    )
                    .map_err(DatagramProcessingError::unauthenticated)?;
                    (fields.pn_offset, fields.pn_offset + fields.length as usize)
                }
                LongPacketType::Handshake => {
                    let fields = crate::packet::handshake::parse_handshake_fields(
                        &buf,
                        h.header_len,
                        h.first_byte,
                    )
                    .map_err(DatagramProcessingError::unauthenticated)?;
                    (fields.pn_offset, fields.pn_offset + fields.length as usize)
                }
                LongPacketType::ZeroRtt => {
                    let fields = crate::packet::zero_rtt::parse_zero_rtt_fields(
                        &buf,
                        h.header_len,
                        h.first_byte,
                    )
                    .map_err(DatagramProcessingError::unauthenticated)?;
                    (fields.pn_offset, fields.pn_offset + fields.length as usize)
                }
                LongPacketType::Retry => (h.header_len, buf.len()),
            },
            PacketHeader::Short(_) => (
                crate::packet::one_rtt::one_rtt_pn_offset(cid_len),
                buf.len(),
            ),
            PacketHeader::VersionNegotiation { .. } => return Ok(false),
        };

        // Remove header protection (unmasks first byte and packet number bytes)
        let pn_len =
            header_protection::remove_header_protection(&mut buf, pn_offset, remote_header_key)
                .map_err(DatagramProcessingError::unauthenticated)?;

        // Read key phase from the now-unmasked first byte (must be after HP removal)
        let recv_key_phase = if is_short_header {
            buf[0] & 0x04 != 0
        } else {
            false
        };

        // Read truncated packet number
        let mut truncated_pn: u64 = 0;
        for i in 0..pn_len {
            truncated_pn = (truncated_pn << 8) | buf[pn_offset + i] as u64;
        }

        // Decode full packet number
        let full_pn = packet::decode_packet_number(
            truncated_pn,
            pn_len as u8,
            self.largest_recv_pn[space as usize],
        );

        // Split into header (AAD) and ciphertext
        let header_end = pn_offset + pn_len;
        let payload_end = payload_end.min(buf.len());

        if header_end >= payload_end {
            return Err(DatagramProcessingError::unauthenticated(
                QuicError::InvalidPacket("packet too short for payload".into()),
            ));
        }

        let header_bytes = buf[..header_end].to_vec();
        let mut ciphertext = buf[header_end..payload_end].to_vec();

        // AEAD decrypt — try key rotation if this is a 1-RTT packet with a different key phase
        let plaintext_len = if is_short_header && recv_key_phase != self.remote_key_phase {
            // Try to decrypt with next keys (key update in progress)
            self.try_decrypt_with_next_keys(full_pn, recv_key_phase, &header_bytes, &mut ciphertext)
                .map_err(DatagramProcessingError::unauthenticated)?
        } else {
            // Normal decryption with current keys
            let remote_packet_key = match kind {
                ReceivedPacketKind::ZeroRtt => match self.keys.zero_rtt_remote() {
                    Some(k) => k.packet.as_ref(),
                    None => return Ok(false),
                },
                _ => match self.keys.get(space) {
                    Some(k) => k.remote.as_ref(),
                    None => return Ok(false),
                },
            };
            aead::decrypt_packet(full_pn, &header_bytes, &mut ciphertext, remote_packet_key)
                .map_err(DatagramProcessingError::unauthenticated)?
        };

        // Do not let an unauthenticated long header choose the peer's initial
        // source CID. Commit it only after AEAD authentication succeeds.
        if let PacketHeader::Long(header) = &parsed_header {
            if header.packet_type != LongPacketType::Retry
                && self.peer_initial_source_connection_id.is_none()
            {
                self.peer_initial_source_connection_id = Some(header.scid.clone());
                if self.side == Side::Client {
                    // Once the client authenticates the server's first
                    // non-Retry SCID, subsequent Handshake / 1-RTT packets use it.
                    self.cid_manager.set_peer_cid(header.scid.clone());
                }
            }
        }

        // Parse frames from decrypted payload
        let frames = frame::decode_frames(&ciphertext[..plaintext_len])
            .map_err(DatagramProcessingError::authenticated)?;
        let frame_kinds: Vec<&'static str> = frames.iter().map(Self::frame_kind).collect();
        Self::trace_event(|| {
            format!(
                "recv {:?}/{:?} pn={} len={} frames={:?}",
                kind,
                space,
                full_pn,
                data.len(),
                frame_kinds
            )
        });

        // Only an authenticated packet can refresh idle and ACK timing.
        self.record_packet_received(recv_time);

        // Update largest received PN
        let space_idx = space as usize;
        let had_previous_packets = self.received_packets[space_idx];
        let previous_largest = self.largest_recv_pn[space_idx];
        if !had_previous_packets || full_pn > previous_largest {
            self.largest_recv_pn[space_idx] = full_pn;
            self.largest_recv_pn_time[space_idx] = Some(recv_time);
        }
        self.received_packets[space_idx] = true;

        // Record received PN for ACK generation
        self.record_recv_pn(space, full_pn);
        self.record_recv_ecn(space, ecn);

        // Check if any frame is ack-eliciting
        let has_ack_eliciting = frames.iter().any(|f| f.is_ack_eliciting());
        if has_ack_eliciting {
            self.ack_needed[space_idx] = true;
            self.last_ack_eliciting_recv[space_idx] = Some(recv_time);
            self.ack_eliciting_packets_since_last_ack[space_idx] =
                self.ack_eliciting_packets_since_last_ack[space_idx].saturating_add(1);
            if Self::should_ack_immediately_for_packet(
                had_previous_packets,
                previous_largest,
                full_pn,
                self.recv_pn_ranges[space_idx].len(),
            ) {
                self.ack_immediate[space_idx] = true;
            }
        }

        // Process each frame
        for f in frames {
            self.process_frame_from_packet(space, kind, f, peer_addr, Some(packet_dcid))
                .map_err(DatagramProcessingError::authenticated)?;
        }

        if self.should_auto_validate_peer_path(space, peer_addr) {
            self.mark_peer_path_validated(peer_addr);
        }

        Ok(true)
    }

    // ---- Frame dispatch ----

    /// Process a single decoded frame.
    #[cfg(test)]
    fn process_frame(&mut self, space: PacketNumberSpace, frame: Frame) -> Result<(), QuicError> {
        let kind = match space {
            PacketNumberSpace::Initial => ReceivedPacketKind::Initial,
            PacketNumberSpace::Handshake => ReceivedPacketKind::Handshake,
            PacketNumberSpace::ApplicationData => ReceivedPacketKind::OneRtt,
        };
        self.process_frame_from(space, kind, frame, self.peer_addr)
    }

    #[cfg(test)]
    fn process_frame_from(
        &mut self,
        space: PacketNumberSpace,
        kind: ReceivedPacketKind,
        frame: Frame,
        peer_addr: SocketAddr,
    ) -> Result<(), QuicError> {
        self.process_frame_from_packet(space, kind, frame, peer_addr, None)
    }

    fn process_frame_from_packet(
        &mut self,
        space: PacketNumberSpace,
        kind: ReceivedPacketKind,
        frame: Frame,
        peer_addr: SocketAddr,
        packet_dcid: Option<&ConnectionId>,
    ) -> Result<(), QuicError> {
        if !Self::frame_allowed_in_packet(kind, &frame) {
            return Err(QuicError::Transport(
                TransportErrorCode::ProtocolViolation,
                format!(
                    "{} frame is not permitted in {kind:?} packets",
                    Self::frame_kind(&frame)
                ),
            ));
        }

        match frame {
            Frame::Padding | Frame::Ping => {
                // No-op (ACK already scheduled if ack-eliciting)
            }

            Frame::Ack(ack) => {
                let next_unsent_pn = self.next_pn[space as usize];
                if ack.largest_acknowledged >= next_unsent_pn {
                    return Err(QuicError::Transport(
                        TransportErrorCode::ProtocolViolation,
                        format!(
                            "ACK acknowledges unsent packet {} in {space:?} space; next packet number is {next_unsent_pn}",
                            ack.largest_acknowledged
                        ),
                    ));
                }

                let ack_ranges: Vec<(u64, u64)> =
                    ack.ranges.iter().map(|r| (r.start, r.end)).collect();
                let previous_largest_acked = self.loss_detection.largest_acked(space);
                let ack_delay = self.peer_ack_delay(space, ack.ack_delay);
                let now = Instant::now();

                let ecn_event_time = ack.ecn.filter(|counts| counts.ce > 0).and_then(|_| {
                    self.loss_detection
                        .ecn_event_time(space, ack.largest_acknowledged)
                });
                let (acked, lost) = self.loss_detection.on_ack_received(
                    space,
                    ack.largest_acknowledged,
                    ack_delay,
                    &ack_ranges,
                    now,
                );
                // Initial ACKs alone cannot tell a client that its address
                // has been validated (RFC 9002 section 6.2.1).
                if !acked.is_empty() {
                    if self.peer_completed_address_validation() {
                        self.loss_detection.pto_count = 0;
                    } else if space == PacketNumberSpace::Initial {
                        self.handshake_pto_start = now;
                    }
                }
                let rtt = self.loss_detection.rtt.latest_rtt;
                let is_new_largest = previous_largest_acked
                    .is_none_or(|previous| ack.largest_acknowledged > previous);
                if self.validate_ack_ecn(space, ack.ecn, &acked, is_new_largest) {
                    if let Some(sent) = ecn_event_time {
                        // CE is cumulative and does not identify marked packets. Retired
                        // flight may already have released all of the associated bytes.
                        self.congestion.on_ecn_ce(0, sent, now);
                        self.loss_detection.record_congestion_event(sent, now);
                    }
                }
                for pkt in &acked {
                    if pkt.space == PacketNumberSpace::ApplicationData {
                        self.zero_rtt_in_flight.remove(&pkt.pn);
                        self.complete_path_mtu_probe_success(pkt.pn, now);
                    }
                    self.congestion.on_ack(pkt.size, rtt, pkt.time_sent, now);
                    for f in &self.take_recovery_frames(space, pkt.pn, true) {
                        match f {
                            Frame::Stream(sf) => self.acknowledge_stream_frame(sf),
                            Frame::ResetStream { stream_id, .. } => {
                                self.acknowledge_reset_stream(*stream_id);
                            }
                            _ => {}
                        }
                    }
                }
                self.handle_lost_packets(space, &acked, &lost, now);
            }

            Frame::Crypto(crypto_frame) => {
                Self::trace_event(|| {
                    format!(
                        "crypto {:?} offset={} len={}",
                        space,
                        crypto_frame.offset,
                        crypto_frame.data.len()
                    )
                });
                self.process_crypto_data(space, crypto_frame.offset, crypto_frame.data)?;
            }

            Frame::Stream(stream_frame) => {
                let sid = stream_frame.stream_id;
                let data_len = stream_frame.data.len() as u64;
                let end = stream_frame.offset.checked_add(data_len).ok_or_else(|| {
                    QuicError::Transport(
                        TransportErrorCode::FinalSizeError,
                        format!("stream {sid} final size overflow"),
                    )
                })?;

                if self.streams.is_retired_receive_stream(sid) {
                    // RFC 9000 section 3.2 permits later frames for a closed
                    // receive stream to be ignored. Retired state keeps only an
                    // optional terminal notification plus ordinal high-water
                    // marks, so it cannot distinguish a retransmission from
                    // newly claimed offsets without restoring unbounded
                    // per-stream offset history. Do not charge a possible
                    // retransmission twice; authenticated late frames remain
                    // subject to QUIC congestion control and packet work.
                    return Ok(());
                }

                // Accept the stream if it's remotely-initiated and new
                if self.streams.get(sid).is_none() {
                    self.streams.accept_stream(sid)?;
                }

                let mut resolved_cancelled_wait = false;
                let mut receive_coverage_error = None;
                if let Some(stream) = self.streams.get(sid) {
                    if stream.recv.is_none() {
                        return Err(QuicError::Transport(
                            TransportErrorCode::StreamStateError,
                            format!("stream {sid} is send-only"),
                        ));
                    }

                    if let Some(final_size) = stream.final_size {
                        if end > final_size {
                            return Err(QuicError::Transport(
                                TransportErrorCode::FinalSizeError,
                                format!(
                                    "stream {sid} received data beyond final size {final_size}"
                                ),
                            ));
                        }
                    }

                    // FIN fixes the final size. Validate it before updating
                    // either stream or connection flow-control accounting, or
                    // buffering any peer-controlled bytes, so rejection is
                    // side-effect free just like RESET_STREAM handling.
                    if stream_frame.fin {
                        Self::validate_stream_final_size(sid, stream, end)?;
                    }

                    // Track the highest byte offset (RFC 9000 §4.1).  The
                    // delta is the new bytes not yet counted, so overlapping
                    // retransmissions don't inflate the connection total.
                    let receive_cancelled = stream.recv == Some(RecvState::ResetRead);
                    let accepts_stream_data = stream.receive_accepts_stream_data();
                    let delta = stream.flow_control.received_delta_to(end);

                    // Validate projected flow-control state before mutating it.
                    // A rejected peer frame must not poison later processing.
                    if !stream.flow_control.can_receive_through(end) {
                        return Err(QuicError::Transport(
                            TransportErrorCode::FlowControlError,
                            format!("stream {sid} exceeded stream-level flow control"),
                        ));
                    }
                    // Skip local allocation checks on an over-limit frame.
                    // The aggregate check below reports FLOW_CONTROL_ERROR
                    // without charging the offset, even if both limits bind.
                    if accepts_stream_data
                        && self.flow_control.can_receive(delta)
                        && !self
                            .streams
                            .can_reassemble(stream, stream_frame.offset, end)
                    {
                        // Byte limits can still be respected. This is a local
                        // resource limit, not a peer flow-control violation.
                        let error = QuicError::Transport(
                            TransportErrorCode::InternalError,
                            format!("stream {sid} exceeds receive reassembly capacity"),
                        );
                        self.terminate_after_fatal_drive_error(&error);
                        return Err(error);
                    }
                    let stream = self.streams.get_mut(sid).expect("validated live stream");
                    if !self.flow_control.on_data_received(delta) {
                        return Err(QuicError::Transport(
                            TransportErrorCode::FlowControlError,
                            "connection-level flow control exceeded".into(),
                        ));
                    }
                    let committed_delta = stream.flow_control.commit_receive_through(end);
                    debug_assert_eq!(committed_delta, delta);
                    // Even an empty non-FIN STREAM explicitly opens a stream.
                    // It consumes a slot without charging any byte credit.
                    if accepts_stream_data && stream.recv_offset == 0 {
                        if stream_frame.offset == 0 && (data_len != 0 || stream_frame.fin) {
                            // Freeze before exposing the stream to an owner.
                            if let Some(gap) = &mut stream.initial_gap {
                                gap.resolve(self.gap_clock.now());
                            }
                        } else if !stream.recv_buf.contains_key(&0) {
                            stream.initial_gap.get_or_insert_with(|| {
                                InitialGapTimer::start(self.gap_clock.now())
                            });
                        }
                    }
                    if receive_cancelled {
                        // Late data on a stopped receive half never enters reassembly.
                        self.flow_control.discard_received(&mut stream.flow_control);
                    }

                    if accepts_stream_data && !stream_frame.data.is_empty() {
                        stream.buffer_stream_data(stream_frame.offset, stream_frame.data);
                    }

                    if stream_frame.fin {
                        resolved_cancelled_wait = receive_cancelled && stream.final_size.is_none();
                        stream.final_size = Some(end);
                        // QUIC-8: Transition recv state to SizeKnown (RFC 9000 ?3.2)
                        if stream.recv == Some(RecvState::Recv) {
                            stream.recv = Some(RecvState::SizeKnown);
                        }
                    }
                    if accepts_stream_data && stream.recv == Some(RecvState::SizeKnown) {
                        match Self::stream_has_received_all_data(stream) {
                            Ok(true) => stream.recv = Some(RecvState::DataRecvd),
                            Ok(false) => {}
                            Err(reason) => receive_coverage_error = Some(reason),
                        }
                    }
                }
                if let Some(reason) = receive_coverage_error {
                    return Err(self.fail_internal_invariant(format!(
                        "stream {sid} receive coverage is inconsistent: {reason}"
                    )));
                }
                if resolved_cancelled_wait {
                    self.streams.finish_cancelled_recv_wait();
                }
            }

            Frame::MaxData { maximum_data } => {
                self.flow_control.update_send_max(maximum_data);
            }

            Frame::MaxStreamData {
                stream_id,
                maximum_stream_data,
            } => {
                if let Some(stream) = self.streams.get_mut(stream_id) {
                    stream.flow_control.update_send_max(maximum_stream_data);
                }
            }

            Frame::MaxStreams {
                bidirectional,
                maximum_streams,
            } => {
                if maximum_streams > MAX_STREAMS_LIMIT {
                    return Err(QuicError::Transport(
                        TransportErrorCode::FrameEncodingError,
                        format!("MAX_STREAMS exceeds protocol limit: {maximum_streams}"),
                    ));
                }
                if bidirectional {
                    self.streams.update_max_bidi_streams(maximum_streams);
                } else {
                    self.streams.update_max_uni_streams(maximum_streams);
                }
            }

            Frame::ResetStream {
                stream_id,
                application_error_code,
                final_size,
            } => {
                if self.streams.is_retired_receive_stream(stream_id) {
                    // The final size was validated before retirement. RFC 9000
                    // section 3.2 permits later resets for the closed stream to
                    // be ignored without recreating per-stream state.
                    return Ok(());
                }
                if self.streams.get(stream_id).is_none() {
                    self.streams.accept_stream(stream_id)?;
                }
                let mut resolved_cancelled_wait = false;
                if let Some(stream) = self.streams.get_mut(stream_id) {
                    if stream.recv.is_none() {
                        return Err(QuicError::Transport(
                            TransportErrorCode::StreamStateError,
                            format!("stream {stream_id} is send-only"),
                        ));
                    }

                    Self::validate_stream_final_size(stream_id, stream, final_size)?;
                    // RFC 9000 section 3.2: once a receive side has reached
                    // DataRecvd, a later RESET_STREAM with the same final size
                    // does not replace the completed-data state. In particular,
                    // preserve unread bytes and keep DataRead eligible for GC.
                    // If local cancellation installed a notice after completed
                    // data, that local notice likewise remains authoritative.
                    if matches!(
                        stream.recv,
                        Some(RecvState::DataRecvd | RecvState::DataRead)
                    ) {
                        return Ok(());
                    }
                    let receive_cancelled = stream.recv == Some(RecvState::ResetRead);
                    resolved_cancelled_wait = receive_cancelled && stream.final_size.is_none();
                    let delta = stream.flow_control.received_delta_to(final_size);
                    if !stream.flow_control.can_receive_through(final_size) {
                        return Err(QuicError::Transport(
                            TransportErrorCode::FlowControlError,
                            format!("stream {stream_id} exceeded stream-level flow control"),
                        ));
                    }
                    if !self.flow_control.on_data_received(delta) {
                        return Err(QuicError::Transport(
                            TransportErrorCode::FlowControlError,
                            "connection-level flow control exceeded".into(),
                        ));
                    }
                    let committed_delta = stream.flow_control.commit_receive_through(final_size);
                    debug_assert_eq!(committed_delta, delta);
                    self.flow_control.discard_received(&mut stream.flow_control);
                    stream.final_size = Some(final_size);
                    // QUIC-8: A fresh peer reset enters RFC 9000 ResetRecvd
                    // while its notification remains observable. If local
                    // cancellation of a live receive side already moved it to
                    // ResetRead, the peer code supersedes the local code without
                    // moving the state backward. Completed-data states returned
                    // above retain any local notice instead. Explicit discard
                    // keeps ResetRead and drops both application notifications.
                    // Every path still records and validates the peer's final
                    // size before transport GC.
                    stream.record_peer_reset(application_error_code);
                }
                if resolved_cancelled_wait {
                    self.streams.finish_cancelled_recv_wait();
                }
            }

            Frame::ConnectionClose {
                error_code, reason, ..
            } => {
                self.enter_draining();
                // Log or store the close reason for diagnostic purposes
                let _ = (error_code, reason);
            }

            Frame::HandshakeDone => {
                if self.side == Side::Server {
                    return Err(QuicError::Transport(
                        TransportErrorCode::ProtocolViolation,
                        "client sent server-only HANDSHAKE_DONE frame".into(),
                    ));
                }

                self.state = ConnectionState::Connected;
                self.handshake_confirmed = true;
                self.finalize_client_early_data_state();
                // RFC 9001 section 4.9.2 binds the client's Handshake-key
                // discard to receipt of HANDSHAKE_DONE, not 1-RTT key install.
                self.discard_packet_number_space(PacketNumberSpace::Handshake);
            }

            Frame::PathChallenge { data } => {
                // Respond with PATH_RESPONSE
                self.queue_targeted_frame(
                    peer_addr,
                    PacketNumberSpace::ApplicationData,
                    Frame::PathResponse { data },
                );
            }

            Frame::NewConnectionId {
                sequence_number,
                retire_prior_to,
                connection_id,
                stateless_reset_token,
            } => {
                if retire_prior_to > sequence_number {
                    return Err(QuicError::Transport(
                        TransportErrorCode::FrameEncodingError,
                        format!(
                            "NEW_CONNECTION_ID retire_prior_to {retire_prior_to} exceeds sequence {sequence_number}"
                        ),
                    ));
                }
                if !(1..=packet::MAX_CID_LEN).contains(&connection_id.len()) {
                    return Err(QuicError::Transport(
                        TransportErrorCode::FrameEncodingError,
                        format!(
                            "NEW_CONNECTION_ID invalid connection ID length {}",
                            connection_id.len()
                        ),
                    ));
                }
                let cid = ConnectionId::from_slice(&connection_id);
                self.cid_manager.add_peer_cid(
                    sequence_number,
                    cid,
                    stateless_reset_token,
                    retire_prior_to,
                )?;
            }

            Frame::RetireConnectionId { sequence_number } => {
                self.cid_manager
                    .retire_local_cid_from_packet(sequence_number, packet_dcid)?;
            }
            Frame::StopSending {
                stream_id,
                application_error_code,
            } => {
                // Peer requests we stop sending on this stream (RFC 9000 ?3.3).
                // Peer-initiated streams can be created implicitly by reordered
                // STOP_SENDING or RESET_STREAM before the first STREAM frame arrives.
                if self.streams.is_retired_send_stream(stream_id) {
                    return Ok(());
                }
                if self.streams.get(stream_id).is_none() {
                    self.streams.accept_stream(stream_id)?;
                }
                let Some(stream) = self.streams.get_mut(stream_id) else {
                    return Err(QuicError::Transport(
                        TransportErrorCode::StreamStateError,
                        format!("unknown stream {stream_id}"),
                    ));
                };
                if stream.send.is_none() {
                    return Err(QuicError::Transport(
                        TransportErrorCode::StreamStateError,
                        format!("stream {stream_id} is receive-only"),
                    ));
                }
                let reset_sending = matches!(
                    stream.send,
                    Some(SendState::Ready | SendState::Send | SendState::DataSent)
                );
                let final_size = stream.send_offset;
                if reset_sending {
                    // QUIC-8: Transition send state to ResetSent (RFC 9000 §3.1).
                    stream.send = Some(SendState::ResetSent);
                    self.discard_pending_stream_send_frames(stream_id);
                    self.pending_frames.push_back((
                        PacketNumberSpace::ApplicationData,
                        Frame::ResetStream {
                            stream_id,
                            application_error_code,
                            final_size,
                        },
                    ));
                }
            }

            Frame::NewToken { token } => {
                if self.side != Side::Client {
                    return Err(QuicError::Transport(
                        TransportErrorCode::ProtocolViolation,
                        "clients must not send NEW_TOKEN".into(),
                    ));
                }
                if token.is_empty() {
                    return Err(QuicError::Transport(
                        TransportErrorCode::FrameEncodingError,
                        "NEW_TOKEN token must be non-empty".into(),
                    ));
                }
                if self.retry_token != token {
                    self.retry_token = token.clone();
                    self.cache_new_token(&token);
                }
            }

            // Frames we acknowledge but don't need to act on further
            Frame::DataBlocked { maximum_data } => {
                if let Some(new_max) = self.flow_control.update_from_data_blocked(maximum_data) {
                    self.pending_frames.push_back((
                        PacketNumberSpace::ApplicationData,
                        Frame::MaxData {
                            maximum_data: new_max,
                        },
                    ));
                }
            }

            Frame::StreamDataBlocked {
                stream_id,
                maximum_stream_data,
            } => {
                if let Some(stream) = self.streams.get_mut(stream_id) {
                    if matches!(stream.recv, Some(RecvState::Recv)) {
                        if let Some(new_max) = stream
                            .flow_control
                            .update_from_stream_data_blocked(maximum_stream_data)
                        {
                            self.pending_frames.push_back((
                                PacketNumberSpace::ApplicationData,
                                Frame::MaxStreamData {
                                    stream_id,
                                    maximum_stream_data: new_max,
                                },
                            ));
                        }
                    }
                }
            }

            Frame::StreamsBlocked {
                bidirectional,
                maximum_streams,
            } => {
                let current_limit = self.streams.local_max_streams(bidirectional);
                if maximum_streams < current_limit {
                    self.pending_frames.push_back((
                        PacketNumberSpace::ApplicationData,
                        Frame::MaxStreams {
                            bidirectional,
                            maximum_streams: current_limit,
                        },
                    ));
                }
            }

            Frame::PathResponse { data } => {
                self.process_path_response(peer_addr, data);
            }
        }

        Ok(())
    }

    // ---- CRYPTO stream processing ----

    /// Process received CRYPTO frame data, feeding it to rustls.
    fn process_crypto_data(
        &mut self,
        space: PacketNumberSpace,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<(), QuicError> {
        let idx = space as usize;
        let expected = self.crypto_recv_offset[idx];
        if data.is_empty() {
            return Ok(());
        }

        let frame_end = offset.checked_add(data.len() as u64).ok_or_else(|| {
            QuicError::Transport(
                TransportErrorCode::CryptoBufferExceeded,
                format!("CRYPTO frame range overflows in {space:?} space"),
            )
        })?;

        if frame_end <= expected {
            // Duplicate data, ignore
            return Ok(());
        }

        if frame_end > expected.saturating_add(MAX_CRYPTO_REASSEMBLY_BYTES as u64) {
            return Err(QuicError::Transport(
                TransportErrorCode::CryptoBufferExceeded,
                format!(
                    "CRYPTO frame [{offset}, {frame_end}) exceeds the {}-byte reassembly window in {space:?} space",
                    MAX_CRYPTO_REASSEMBLY_BYTES
                ),
            ));
        }

        if offset > expected {
            // Out of order — buffer for later reassembly
            let existing_len = self.crypto_recv_buf[idx].get(&offset).map(Vec::len);
            if existing_len.is_some_and(|len| len >= data.len()) {
                return Ok(());
            }

            let retained_bytes = self.crypto_recv_buffered_bytes[idx]
                .saturating_sub(existing_len.unwrap_or(0))
                .checked_add(data.len())
                .ok_or_else(|| {
                    QuicError::Transport(
                        TransportErrorCode::CryptoBufferExceeded,
                        format!("CRYPTO reassembly accounting overflow in {space:?} space"),
                    )
                })?;
            let retained_chunks =
                self.crypto_recv_buf[idx].len() + usize::from(existing_len.is_none());
            if retained_bytes > MAX_CRYPTO_REASSEMBLY_BYTES
                || retained_chunks > MAX_CRYPTO_REASSEMBLY_CHUNKS
            {
                return Err(QuicError::Transport(
                    TransportErrorCode::CryptoBufferExceeded,
                    format!(
                        "CRYPTO reassembly limit exceeded in {space:?} space: {retained_bytes} bytes across {retained_chunks} chunks"
                    ),
                ));
            }

            self.crypto_recv_buf[idx].insert(offset, data);
            self.crypto_recv_buffered_bytes[idx] = retained_bytes;
            return Ok(());
        }

        // In-order: trim any overlap and feed to TLS
        let skip = (expected - offset) as usize;
        let useful = &data[skip..];
        self.crypto_recv_offset[idx] += useful.len() as u64;

        match &mut self.tls {
            QuicTls::Client(c) => c.read_hs(useful).map_err(QuicError::Tls)?,
            QuicTls::Server(s) => s.read_hs(useful).map_err(QuicError::Tls)?,
        }

        // Check if buffered data is now contiguous
        loop {
            let next_expected = self.crypto_recv_offset[idx];
            let stale: Vec<u64> = self.crypto_recv_buf[idx]
                .iter()
                .filter_map(|(&start, chunk)| {
                    (start + chunk.len() as u64 <= next_expected).then_some(start)
                })
                .collect();
            for start in stale {
                if let Some(chunk) = self.crypto_recv_buf[idx].remove(&start) {
                    self.crypto_recv_buffered_bytes[idx] =
                        self.crypto_recv_buffered_bytes[idx].saturating_sub(chunk.len());
                }
            }

            let next_start = self.crypto_recv_buf[idx]
                .range(..=next_expected)
                .rev()
                .find_map(|(&start, chunk)| {
                    (start + chunk.len() as u64 > next_expected).then_some(start)
                });

            let Some(start) = next_start else {
                break;
            };

            let buffered = self.crypto_recv_buf[idx].remove(&start).unwrap();
            self.crypto_recv_buffered_bytes[idx] =
                self.crypto_recv_buffered_bytes[idx].saturating_sub(buffered.len());
            let skip = (next_expected - start) as usize;
            let useful = &buffered[skip..];
            self.crypto_recv_offset[idx] += useful.len() as u64;
            match &mut self.tls {
                QuicTls::Client(c) => c.read_hs(useful).map_err(QuicError::Tls)?,
                QuicTls::Server(s) => s.read_hs(useful).map_err(QuicError::Tls)?,
            }
        }

        self.apply_peer_transport_parameters()?;

        // Process any TLS output generated by the handshake data we just fed
        self.process_tls_output()?;

        Ok(())
    }

    // ---- TLS output processing ----

    /// Extract TLS handshake data from rustls and queue CRYPTO frames.
    /// Handles key changes correctly by processing data per encryption level.
    pub(crate) fn process_tls_output(&mut self) -> Result<(), QuicError> {
        self.refresh_zero_rtt_keys();

        let mut buf = Vec::new();
        let mut space = match self.state {
            ConnectionState::Initial => PacketNumberSpace::Initial,
            ConnectionState::Handshake => PacketNumberSpace::Handshake,
            _ => PacketNumberSpace::ApplicationData,
        };

        loop {
            let prev_len = buf.len();

            let key_change = match &mut self.tls {
                QuicTls::Client(c) => c.write_hs(&mut buf),
                QuicTls::Server(s) => s.write_hs(&mut buf),
            };

            // Queue CRYPTO frame for data written at the current space
            let data = buf[prev_len..].to_vec();
            if !data.is_empty() {
                // Cache the Initial CRYPTO data (ClientHello) so we can re-queue
                // it after Retry — rustls drains write_hs() and won't re-emit it.
                if space == PacketNumberSpace::Initial && self.initial_crypto_data.is_none() {
                    self.initial_crypto_data = Some(data.clone());
                }
                let offset = self.crypto_send_offset[space as usize];
                self.crypto_send_offset[space as usize] += data.len() as u64;
                self.pending_frames
                    .push_back((space, Frame::Crypto(CryptoFrame { offset, data })));
            }

            match key_change {
                Some(kc) => {
                    self.install_keys(kc);
                    // Advance to next encryption level
                    space = match space {
                        PacketNumberSpace::Initial => PacketNumberSpace::Handshake,
                        _ => PacketNumberSpace::ApplicationData,
                    };
                }
                None => break,
            }
        }

        self.refresh_zero_rtt_keys();
        self.apply_peer_transport_parameters()?;
        self.finalize_client_early_data_state();
        self.maybe_confirm_server_handshake();

        Ok(())
    }

    fn maybe_confirm_server_handshake(&mut self) {
        self.confirm_server_handshake_if_ready(self.tls.is_handshaking());
    }

    fn confirm_server_handshake_if_ready(&mut self, tls_is_handshaking: bool) {
        if self.side != Side::Server
            || self.handshake_confirmed
            || self.keys.one_rtt.is_none()
            || tls_is_handshaking
        {
            return;
        }

        // RFC 9001 section 4.1.2 confirms the server handshake when TLS
        // completes. rustls can expose 1-RTT keys before that transition, so
        // KeyChange::OneRtt alone is not sufficient to emit HANDSHAKE_DONE.
        self.handshake_confirmed = true;
        // RFC 9001 section 4.9.2 requires Handshake keys to be discarded at
        // confirmation. Clear the entire packet-number space together so no
        // stale ACK, loss, ECN, CRYPTO, or retransmission state survives.
        self.discard_packet_number_space(PacketNumberSpace::Handshake);
        self.pending_frames
            .push_back((PacketNumberSpace::ApplicationData, Frame::HandshakeDone));
        self.queue_new_token_frame();
    }

    fn queue_new_token_frame(&mut self) {
        if self.side != Side::Server || self.new_token_sent || self.keys.one_rtt.is_none() {
            return;
        }

        let Some(secret) = self.new_token_secret.as_ref() else {
            return;
        };

        self.pending_frames.push_back((
            PacketNumberSpace::ApplicationData,
            Frame::NewToken {
                token: retry::encode_new_token(&self.peer_addr, secret),
            },
        ));
        self.new_token_sent = true;
    }

    /// Install new keys from a TLS key change event.
    ///
    /// Initial-key discard is deferred until `send_pending_frames` has sent
    /// any remaining Initial frames (QUIC-15 fix). Handshake keys instead
    /// remain installed until the role-specific confirmation transition.
    fn install_keys(&mut self, key_change: quic::KeyChange) {
        match key_change {
            quic::KeyChange::Handshake { keys } => {
                Self::trace_event(|| "install handshake keys".to_string());
                self.keys
                    .set_from_quic_keys(PacketNumberSpace::Handshake, keys);
                // Defer Initial key discard until after pending Initial frames are sent
                self.deferred_key_discards.push(PacketNumberSpace::Initial);
                if self.state == ConnectionState::Initial {
                    self.state = ConnectionState::Handshake;
                }
            }
            quic::KeyChange::OneRtt { keys, next } => {
                Self::trace_event(|| "install 1-rtt keys".to_string());
                self.keys
                    .set_from_quic_keys(PacketNumberSpace::ApplicationData, keys);
                // QUIC-10: Store next secrets for key rotation (RFC 9001 §6)
                self.next_secrets = Some(next);
                self.local_key_phase = false;
                self.remote_key_phase = false;
                self.pending_remote_key_update = None;
                self.one_rtt_packets_sent_with_current_keys = 0;
                self.key_update_pn = 0;
                self.state = ConnectionState::Connected;
            }
        }
    }

    // Delivery of any copy satisfies the range. Only loss of the last copy
    // needs a retransmission. Congestion accounting still retires every packet.
    fn take_recovery_frames(
        &mut self,
        space: PacketNumberSpace,
        pn: u64,
        delivered: bool,
    ) -> Vec<Frame> {
        let flight = &mut self.sent_frames[space as usize];
        let mut frames = flight.remove(&pn).unwrap_or_default();
        let copies = &mut self.probe_copies[space as usize];
        if !copies.is_empty() {
            frames.retain(|frame| {
                let Some(key) = ProbeRange::of(frame) else {
                    return true;
                };
                let Some(packets) = copies.get_mut(&key) else {
                    return true;
                };
                packets.remove(&pn);
                if delivered {
                    for other in packets.iter() {
                        if let Some(frames) = flight.get_mut(other) {
                            frames.retain(|f| ProbeRange::of(f) != Some(key));
                        }
                    }
                }
                if delivered || packets.len() <= 1 {
                    copies.remove(&key);
                }
                delivered
            });
        }
        frames
    }

    fn handle_lost_packets(
        &mut self,
        space: PacketNumberSpace,
        acked: &[SentPacket],
        lost: &[SentPacket],
        now: Instant,
    ) {
        let mtu_probe = self
            .path_mtu
            .in_flight_probe
            .filter(|_| space == PacketNumberSpace::ApplicationData);
        // A PMTU probe can be lost solely because of its size (RFC 9000
        // section 14.4). Exclude it from both congestion loss signals.
        let congestion_losses = lost
            .iter()
            .filter(|pkt| mtu_probe.is_none_or(|probe| probe.pn != pkt.pn));
        let persistent_congestion =
            self.loss_detection
                .detects_persistent_congestion(space, acked, congestion_losses);
        self.loss_detection
            .prune_acknowledged_ack_eliciting_times(space);
        for pkt in lost {
            if space == PacketNumberSpace::ApplicationData {
                self.zero_rtt_in_flight.remove(&pkt.pn);
            }
            if let Some(probe) = mtu_probe.filter(|probe| probe.pn == pkt.pn) {
                // Loss detection already removed this packet from its flight map.
                self.complete_path_mtu_probe_failure(probe, now);
                self.congestion.on_packet_discarded(pkt.size);
                continue;
            }
            self.congestion.on_loss(pkt.size, pkt.time_sent, now);
            self.loss_detection
                .record_congestion_event(pkt.time_sent, now);
            for frame in self.take_recovery_frames(space, pkt.pn, false) {
                if frame.is_retransmittable()
                    && self.stream_frame_allowed_after_state_change(&frame)
                {
                    self.pending_frames.push_back((space, frame));
                }
            }
        }
        if persistent_congestion {
            self.congestion.on_persistent_congestion();
        }
    }

    /// Discard keys and all state owned by one packet-number space.
    fn discard_packet_number_space(&mut self, space: PacketNumberSpace) {
        let idx = space as usize;
        if self.keys.get(space).is_some() {
            self.loss_detection.pto_count = 0;
            self.handshake_pto_start = Instant::now();
        }
        self.keys.discard(space);
        for pkt in self.loss_detection.take_sent_packets(space) {
            self.congestion.on_packet_discarded(pkt.size);
        }
        self.sent_frames[idx].clear();
        self.probe_copies[idx].clear();
        self.recv_pn_ranges[idx].clear();
        self.recv_ecn_counts[idx] = EcnCounts::default();
        self.largest_recv_pn_time[idx] = None;
        self.received_packets[idx] = false;
        self.ack_needed[idx] = false;
        self.ack_eliciting_packets_since_last_ack[idx] = 0;
        self.ack_immediate[idx] = false;
        self.last_ack_eliciting_recv[idx] = None;
        self.peer_ack_ecn_counts[idx] = None;
        self.sent_ecn_counts[idx] = EcnCounts::default();
        self.crypto_recv_buf[idx].clear();
        self.crypto_recv_buffered_bytes[idx] = 0;
        self.pending_frames
            .retain(|(pending_space, _)| *pending_space != space);
        self.pending_targeted_frames
            .retain(|(_, pending_space, _)| *pending_space != space);
        self.deferred_key_discards
            .retain(|pending_space| *pending_space != space);
    }

    /// Process deferred Initial-key discards after pending frames are sent.
    fn process_deferred_key_discards(&mut self) {
        let discards = std::mem::take(&mut self.deferred_key_discards);
        for space in discards {
            self.discard_packet_number_space(space);
        }
    }

    // ---- Send path ----

    /// Generate ACK frames for spaces that need acknowledgment.
    fn generate_acks(&mut self) {
        let now = Instant::now();

        for space_idx in 0..3 {
            if !self.ack_needed[space_idx] || self.recv_pn_ranges[space_idx].is_empty() {
                continue;
            }

            let space = match space_idx {
                0 => PacketNumberSpace::Initial,
                1 => PacketNumberSpace::Handshake,
                _ => PacketNumberSpace::ApplicationData,
            };

            // Skip if we don't have keys for this space
            if space == PacketNumberSpace::ApplicationData {
                if self.application_send_kind().is_none() {
                    continue;
                }
            } else if self.keys.get(space).is_none() {
                continue;
            }

            let should_send = match space {
                PacketNumberSpace::Initial | PacketNumberSpace::Handshake => true,
                PacketNumberSpace::ApplicationData => {
                    self.ack_immediate[space_idx]
                        || self.ack_eliciting_packets_since_last_ack[space_idx] >= 2
                        || self.last_ack_eliciting_recv[space_idx]
                            .is_some_and(|t| now.duration_since(t) >= self.local_max_ack_delay)
                }
            };
            if !should_send {
                continue;
            }

            let ranges: Vec<AckRange> = self.recv_pn_ranges[space_idx]
                .iter()
                .map(|&(start, end)| AckRange { start, end })
                .collect();

            if ranges.is_empty() {
                continue;
            }

            // Compute ACK delay, scaled by 2^local_ack_delay_exponent (RFC 9000 §19.3)
            let ack_delay = self.largest_recv_pn_time[space_idx]
                .map(|t| now.duration_since(t).as_micros() as u64 >> self.local_ack_delay_exponent)
                .unwrap_or(0);

            let ack = AckFrame {
                largest_acknowledged: ranges[0].end,
                ack_delay,
                ranges,
                ecn: self.ack_ecn_counts(space),
            };

            self.pending_frames.push_front((space, Frame::Ack(ack)));
            self.ack_needed[space_idx] = false;
            self.ack_eliciting_packets_since_last_ack[space_idx] = 0;
            self.ack_immediate[space_idx] = false;
        }
    }

    /// Advertise credit released by reads or discards (RFC 9000 §4.2).
    /// Batch half a window unless the release covers the remaining credit
    /// or that credit falls to at most min(window / 8, 64 KiB).
    fn generate_flow_control_updates(&mut self) {
        // Connection-level MAX_DATA
        if let Some(new_max) = self.flow_control.should_send_max_data() {
            self.flow_control.commit_max_data(new_max);
            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::MaxData {
                    maximum_data: new_max,
                },
            ));
        }

        // Per-stream MAX_STREAM_DATA
        let stream_ids: Vec<StreamId> = self.streams.stream_ids().copied().collect();
        for sid in stream_ids {
            if let Some(stream) = self.streams.get_mut(sid) {
                if stream.recv != Some(RecvState::Recv) {
                    continue;
                }
                if let Some(new_max) = stream.flow_control.should_send_max_stream_data() {
                    stream.flow_control.commit_max_stream_data(new_max);
                    self.pending_frames.push_back((
                        PacketNumberSpace::ApplicationData,
                        Frame::MaxStreamData {
                            stream_id: sid,
                            maximum_stream_data: new_max,
                        },
                    ));
                }
            }
        }
    }

    fn generate_stream_limit_updates(&mut self) {
        let (bidi, uni) = self.streams.take_max_streams_updates();
        if let Some(maximum_streams) = bidi {
            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::MaxStreams {
                    bidirectional: true,
                    maximum_streams,
                },
            ));
        }
        if let Some(maximum_streams) = uni {
            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::MaxStreams {
                    bidirectional: false,
                    maximum_streams,
                },
            ));
        }
    }

    fn generate_connection_id_updates(&mut self) -> Result<(), QuicError> {
        if !self.peer_transport_parameters_applied
            || self.state != ConnectionState::Connected
            || self.cid_manager.cid_len() == 0
        {
            return Ok(());
        }

        let target_active_local_cids = self.peer_active_connection_id_limit.min(2) as usize;
        while self.cid_manager.active_local_cid_count() < target_active_local_cids {
            self.cid_manager.issue_new_cid()?;
        }

        for sequence_number in self.cid_manager.take_peer_cids_to_retire() {
            self.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::RetireConnectionId { sequence_number },
            ));
        }

        let retire_prior_to = self.cid_manager.local_retire_prior_to();
        for entry in self.cid_manager.take_unadvertised_local_cids() {
            if let Some(stateless_reset_token) = entry.stateless_reset_token {
                self.pending_frames.push_back((
                    PacketNumberSpace::ApplicationData,
                    Frame::NewConnectionId {
                        sequence_number: entry.sequence_number,
                        retire_prior_to: retire_prior_to.min(entry.sequence_number),
                        connection_id: entry.cid.as_slice().to_vec(),
                        stateless_reset_token,
                    },
                ));
            }
        }
        Ok(())
    }

    /// Split a CRYPTO or STREAM frame so the head fits within `budget` bytes.
    ///
    /// Returns `Some((head, tail))` if the frame can be split, `None` if it is
    /// not a data-carrying frame, the data already fits, or even the smallest
    /// positive fragment cannot fit within the budget.
    fn split_frame(frame: &Frame, budget: usize) -> Option<(Frame, Frame)> {
        match frame {
            Frame::Crypto(cf) => {
                if cf.data.len() <= 1 {
                    return None;
                }
                let mut full_buf = Vec::new();
                Frame::Crypto(cf.clone()).encode(&mut full_buf).ok()?;
                if full_buf.len() <= budget {
                    return None;
                }
                let mut low = 1usize;
                let mut high = cf.data.len() - 1;
                let mut split_at = 0usize;
                while low <= high {
                    let mid = low + (high - low) / 2;
                    let candidate = Frame::Crypto(frame::crypto::CryptoFrame {
                        offset: cf.offset,
                        data: cf.data[..mid].to_vec(),
                    });
                    let mut candidate_buf = Vec::new();
                    candidate.encode(&mut candidate_buf).ok()?;
                    if candidate_buf.len() <= budget {
                        split_at = mid;
                        low = mid + 1;
                    } else {
                        high = mid.saturating_sub(1);
                    }
                }
                if split_at == 0 {
                    return None;
                }
                let head = Frame::Crypto(frame::crypto::CryptoFrame {
                    offset: cf.offset,
                    data: cf.data[..split_at].to_vec(),
                });
                let tail = Frame::Crypto(frame::crypto::CryptoFrame {
                    offset: cf.offset + split_at as u64,
                    data: cf.data[split_at..].to_vec(),
                });
                Some((head, tail))
            }
            Frame::Stream(sf) => {
                if sf.data.len() <= 1 {
                    return None;
                }
                let mut full_buf = Vec::new();
                Frame::Stream(sf.clone()).encode(&mut full_buf).ok()?;
                if full_buf.len() <= budget {
                    return None;
                }
                let mut low = 1usize;
                let mut high = sf.data.len() - 1;
                let mut split_at = 0usize;
                while low <= high {
                    let mid = low + (high - low) / 2;
                    let candidate = Frame::Stream(frame::stream::StreamFrame {
                        stream_id: sf.stream_id,
                        offset: sf.offset,
                        fin: false,
                        data: sf.data[..mid].to_vec(),
                    });
                    let mut candidate_buf = Vec::new();
                    candidate.encode(&mut candidate_buf).ok()?;
                    if candidate_buf.len() <= budget {
                        split_at = mid;
                        low = mid + 1;
                    } else {
                        high = mid.saturating_sub(1);
                    }
                }
                if split_at == 0 {
                    return None;
                }
                let head = Frame::Stream(frame::stream::StreamFrame {
                    stream_id: sf.stream_id,
                    offset: sf.offset,
                    fin: false, // FIN only on the last fragment
                    data: sf.data[..split_at].to_vec(),
                });
                let tail = Frame::Stream(frame::stream::StreamFrame {
                    stream_id: sf.stream_id,
                    offset: sf.offset + split_at as u64,
                    fin: sf.fin,
                    data: sf.data[split_at..].to_vec(),
                });
                Some((head, tail))
            }
            _ => None,
        }
    }

    fn build_packet_to_addr(
        &mut self,
        space: PacketNumberSpace,
        packet_frames: Vec<Frame>,
        mut payload: Vec<u8>,
        peer_addr: SocketAddr,
        kind: PacketSendKind,
        pending_datagram_bytes: usize,
    ) -> Result<Option<BuiltPacket>, QuicError> {
        let pn = self.next_pn[space as usize];
        // RFC 9000 section 12.3 requires silent closure when the sending
        // packet number reaches 2^62-1, before a packet with that number is
        // emitted. Although the packet-number field can represent MAX_VARINT,
        // the exhaustion rule reserves that boundary as the stop condition.
        if pn >= packet::MAX_VARINT {
            self.close_for_packet_number_exhaustion();
            return Err(QuicError::ConnectionClosed {
                error_code: TransportErrorCode::InternalError,
                reason: format!("{space:?} packet number space exhausted"),
            });
        }

        let app_kind = if space == PacketNumberSpace::ApplicationData {
            Some(match self.application_send_kind() {
                Some(kind) => kind,
                None => return Ok(None),
            })
        } else {
            None
        };
        let tag_len = match app_kind {
            Some(ApplicationPacketKind::ZeroRtt) => self
                .keys
                .zero_rtt_local()
                .map(|k| k.packet.tag_len())
                .unwrap_or(16),
            _ => self
                .keys
                .get(space)
                .map(|k| k.local.tag_len())
                .unwrap_or(16),
        };
        let sample_len = match app_kind {
            Some(ApplicationPacketKind::ZeroRtt) => self
                .keys
                .zero_rtt_local()
                .map(|k| k.header.sample_len())
                .unwrap_or(16),
            _ => self
                .keys
                .get(space)
                .map(|k| k.local_header.sample_len())
                .unwrap_or(16),
        };
        let is_ack_eliciting = packet_frames.iter().any(|f| f.is_ack_eliciting());
        let is_close_only = !packet_frames.is_empty()
            && packet_frames
                .iter()
                .all(|frame| matches!(frame, Frame::ConnectionClose { .. }));
        let unpadded_payload_len = payload.len();

        let largest_acked = self.loss_detection.largest_acked(space).unwrap_or(0);

        let dcid = self.peer_cid_for_addr(peer_addr);
        let local_cid = self.cid_manager.primary_local_cid().clone();
        let encode_packet = |payload: &[u8]| -> Result<(Vec<u8>, usize, u8), QuicError> {
            match space {
                PacketNumberSpace::Initial => {
                    let token = &self.retry_token;
                    let (trial, _, _) = crate::packet::initial::encode_initial_packet(
                        &dcid,
                        &local_cid,
                        token,
                        pn,
                        largest_acked,
                        payload,
                        tag_len,
                    )?;
                    let wire_size = trial.len() + tag_len;
                    let mut payload = payload.to_vec();
                    if (self.side == Side::Client || is_ack_eliciting)
                        && wire_size < crate::packet::initial::INITIAL_MIN_DATAGRAM_SIZE
                    {
                        let pad = crate::packet::initial::INITIAL_MIN_DATAGRAM_SIZE - wire_size;
                        payload.resize(payload.len() + pad, 0x00);
                    }
                    crate::packet::initial::encode_initial_packet(
                        &dcid,
                        &local_cid,
                        token,
                        pn,
                        largest_acked,
                        &payload,
                        tag_len,
                    )
                }
                PacketNumberSpace::Handshake => crate::packet::handshake::encode_handshake_packet(
                    &dcid,
                    &local_cid,
                    pn,
                    largest_acked,
                    payload,
                    tag_len,
                ),
                PacketNumberSpace::ApplicationData => match app_kind {
                    Some(ApplicationPacketKind::ZeroRtt) => {
                        crate::packet::zero_rtt::encode_zero_rtt_packet(
                            &dcid,
                            &local_cid,
                            pn,
                            largest_acked,
                            payload,
                            tag_len,
                        )
                    }
                    Some(ApplicationPacketKind::OneRtt) => {
                        Ok(crate::packet::one_rtt::encode_one_rtt_packet(
                            &dcid,
                            false,
                            self.local_key_phase,
                            pn,
                            largest_acked,
                            payload,
                        ))
                    }
                    None => unreachable!(),
                },
            }
        };

        let (mut packet_data, mut pn_offset, mut pn_len) = encode_packet(&payload)?;
        let min_plaintext_len = sample_len
            .saturating_add(4)
            .saturating_sub(pn_len as usize)
            .saturating_sub(tag_len);
        if payload.len() < min_plaintext_len {
            payload.resize(min_plaintext_len, 0x00);
            (packet_data, pn_offset, pn_len) = encode_packet(&payload)?;
        }

        let header_end = pn_offset + pn_len as usize;
        let has_padding = packet_data.len() - header_end > unpadded_payload_len
            || packet_frames
                .iter()
                .any(|frame| matches!(frame, Frame::Padding));
        let congestion_controlled = !is_close_only && (is_ack_eliciting || has_padding);
        let packet_len = packet_data.len().saturating_add(tag_len);
        // INVARIANT (AEAD nonce uniqueness): the amplification/congestion gates below MUST
        // run before encryption and before `next_pn` is advanced. The packet number is the
        // AEAD nonce; encrypting a packet that is then dropped without advancing `next_pn`
        // would reuse the same packet number — and thus the same nonce — on the next send,
        // breaking AEAD. Never reorder `encrypt_packet` or the `next_pn += 1` above these gates.
        if congestion_controlled
            && peer_addr == self.peer_addr
            && kind != PacketSendKind::PtoProbe
            && !self
                .congestion
                .can_send(pending_datagram_bytes.saturating_add(packet_len))
        {
            return Ok(None);
        }
        if !self.can_send_to_addr(peer_addr, pending_datagram_bytes.saturating_add(packet_len)) {
            return Ok(None);
        }

        let header = packet_data[..header_end].to_vec();
        let mut payload_bytes = packet_data[header_end..].to_vec();

        let mut send_data = header;
        {
            let (local_packet_key, local_header_key) = match app_kind {
                Some(ApplicationPacketKind::ZeroRtt) => match self.keys.zero_rtt_local() {
                    Some(k) => (k.packet.as_ref(), k.header.as_ref()),
                    None => return Ok(None),
                },
                _ => match self.keys.get(space) {
                    Some(k) => (k.local.as_ref(), k.local_header.as_ref()),
                    None => return Ok(None),
                },
            };

            aead::encrypt_packet(pn, &send_data, &mut payload_bytes, local_packet_key)?;
            send_data.extend_from_slice(&payload_bytes);

            header_protection::apply_header_protection(
                &mut send_data,
                pn_offset,
                pn_len as usize,
                local_header_key,
            )?;
        }

        if app_kind == Some(ApplicationPacketKind::ZeroRtt) {
            self.attempted_zero_rtt = true;
        }
        // Advance only after the packet cleared the gates and was actually built (nonce uniqueness — see above).
        self.next_pn[space as usize] += 1;
        Ok(Some(BuiltPacket {
            space,
            pn,
            frames: packet_frames,
            bytes: send_data,
            ack_eliciting: is_ack_eliciting,
            track_retransmission: kind == PacketSendKind::Regular,
            congestion_controlled,
            app_kind,
        }))
    }

    async fn send_built_datagram_to_addr(
        &mut self,
        peer_addr: SocketAddr,
        datagram: Vec<u8>,
        packets: Vec<BuiltPacket>,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        self.send_built_datagram_to_addr_with_behavior(
            peer_addr,
            datagram,
            packets,
            DatagramOrigin::Pending,
            UdpSendBehavior::Socket,
            deadline,
        )
        .await
    }

    fn restore_unsent_frame(
        &mut self,
        peer_addr: SocketAddr,
        space: PacketNumberSpace,
        frame: Frame,
        origin: &DatagramOrigin,
        at_front: bool,
    ) {
        match frame {
            Frame::Ack(_) => {
                if matches!(
                    origin,
                    DatagramOrigin::Pending | DatagramOrigin::Targeted(_)
                ) {
                    let space_idx = space as usize;
                    self.ack_needed[space_idx] = true;
                    self.ack_immediate[space_idx] = true;
                }
            }
            Frame::ConnectionClose { .. } => {}
            frame => match origin {
                DatagramOrigin::ConnectionClose
                | DatagramOrigin::PathMtuProbe
                | DatagramOrigin::PtoProbe(_) => {}
                DatagramOrigin::Pending => {
                    if at_front {
                        self.pending_frames.push_front((space, frame));
                    } else {
                        self.pending_frames.push_back((space, frame));
                    }
                }
                DatagramOrigin::Targeted(index) => {
                    self.pending_targeted_frames.insert(
                        (*index).min(self.pending_targeted_frames.len()),
                        (peer_addr, space, frame),
                    );
                }
            },
        }
    }

    fn restore_locally_unsent_frames(
        &mut self,
        space: PacketNumberSpace,
        orphaned_packet: Option<BuiltPacket>,
        remaining_frames: &mut VecDeque<Frame>,
    ) {
        if let Some(packet) = orphaned_packet {
            debug_assert_eq!(packet.space, space);
            for frame in packet.frames {
                self.restore_unsent_frame(
                    self.peer_addr,
                    space,
                    frame,
                    &DatagramOrigin::Pending,
                    false,
                );
            }
        }
        while let Some(frame) = remaining_frames.pop_front() {
            self.restore_unsent_frame(
                self.peer_addr,
                space,
                frame,
                &DatagramOrigin::Pending,
                false,
            );
        }
    }

    fn restore_packet_assembly_after_error(
        &mut self,
        coalesced_packets: &mut Vec<BuiltPacket>,
        space: PacketNumberSpace,
        packet_frames: Vec<Frame>,
        current_frame: Option<Frame>,
        remaining_frames: &mut VecDeque<Frame>,
    ) {
        // Packet-number exhaustion deliberately clears all pending work before
        // returning ConnectionClosed. Do not resurrect it through the generic
        // assembly-error path.
        if self.state == ConnectionState::Closed {
            return;
        }

        for packet in std::mem::take(coalesced_packets) {
            let packet_space = packet.space;
            self.restore_locally_unsent_frames(packet_space, Some(packet), &mut VecDeque::new());
        }

        let mut locally_unsent = VecDeque::from(packet_frames);
        if let Some(frame) = current_frame {
            locally_unsent.push_back(frame);
        }
        locally_unsent.append(remaining_frames);
        self.restore_locally_unsent_frames(space, None, &mut locally_unsent);
    }

    async fn send_built_datagram_to_addr_with_behavior(
        &mut self,
        peer_addr: SocketAddr,
        mut datagram: Vec<u8>,
        packets: Vec<BuiltPacket>,
        origin: DatagramOrigin,
        send_behavior: UdpSendBehavior,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        if datagram.is_empty() {
            return Ok(());
        }
        if packets.is_empty() {
            return Err(QuicError::InvalidPacket(
                "outgoing datagram has no packet metadata".into(),
            ));
        }

        let terminal_shutdown_send_allowed = packets.iter().any(|packet| {
            packet
                .frames
                .iter()
                .any(|frame| matches!(frame, Frame::ConnectionClose { .. }))
        });
        // Exactly one of these can be active. A first ACK-eliciting send
        // may restart the idle timer only if committed before this cutoff.
        let deadline = deadline.capped(self.close_deadline().or_else(|| self.idle_deadline()));

        let active_path = peer_addr == self.peer_addr;
        // An unpadded ACK-only datagram neither waits on nor advances the data
        // pacer (RFC 9002 section 7.7). A coalesced data packet or padding
        // still subjects the entire datagram to pacing.
        let ack_only = packets.iter().all(|packet| {
            !packet.congestion_controlled
                && packet.frames.iter().all(|f| matches!(f, Frame::Ack(_)))
        });
        let pacing_deadline = if ack_only {
            None
        } else if active_path {
            self.next_paced_send_time
        } else {
            self.next_validation_send_time
        };
        let ecn = (active_path
            && self.outbound_ecn_enabled
            && packets.iter().all(|packet| {
                packet.space == PacketNumberSpace::ApplicationData && packet.congestion_controlled
            }))
        .then_some(UdpEcnCodepoint::Ect0);
        Arc::make_mut(&mut self.udp_submission).take();
        let attempt = DatagramSend {
            conn: self,
            peer: peer_addr,
            packets,
            origin,
            bytes: datagram.len(),
            ecn,
            ack_only,
        };
        let mut bypass_pacing = false;
        loop {
            let now = Instant::now();
            attempt.conn.check_expiry(now)?;
            let wall = SystemTime::now();
            if deadline.has_elapsed(now, wall) {
                return Err(requested_deadline_timeout(
                    "timed out before QUIC datagram submission",
                ));
            }
            let Some(paced) = pacing_deadline.filter(|&end| !bypass_pacing && end > now) else {
                break;
            };
            let wake = pacing_wake(paced, deadline.cutoff, deadline.caller, now, wall);
            if !cooperative_sleep_until_interruptible(wake).await {
                if !terminal_shutdown_send_allowed {
                    return Err(QuicError::ReactorShutdown);
                }
                // Terminal shutdown allows one best-effort close. Recheck
                // both deadlines before bypassing the remaining pacing wait.
                bypass_pacing = true;
            }
        }
        let (result, completion_time) = match send_behavior {
            #[cfg(test)]
            UdpSendBehavior::ReturnError(error) => (Err(error), None),
            #[cfg(test)]
            UdpSendBehavior::SubmissionError(error) => {
                attempt.conn.udp_submission.get_or_init(Instant::now);
                (Err(error), None)
            }
            #[cfg(test)]
            UdpSendBehavior::TimeoutAtCutoff { submitted_at } => {
                attempt.conn.udp_submission.set(submitted_at).unwrap();
                (Err(std::io::ErrorKind::TimedOut.into()), deadline.cutoff)
            }
            _behavior => {
                let result = attempt
                    .conn
                    .socket
                    .send_to_with_submission_until_capped(
                        peer_addr,
                        &mut datagram,
                        deadline.caller,
                        deadline.cutoff,
                        ecn,
                        Arc::clone(&attempt.conn.udp_submission),
                    )
                    .await;
                #[cfg(test)]
                if let (Ok(_), UdpSendBehavior::HoldCompletion(submitted)) = (&result, _behavior) {
                    submitted.set(true);
                    std::future::pending::<()>().await;
                }
                (result, None)
            }
        };
        if let Err(error) = &result {
            // A published submission may still receive a definitive local refusal.
            if is_io_cancelled_by_kernel(error)
                || is_udp_datagram_too_large(error)
                || matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::AddrNotAvailable
                        | std::io::ErrorKind::PermissionDenied
                )
            {
                Arc::make_mut(&mut attempt.conn.udp_submission).take();
            }
        } else {
            // A managed endpoint clears its host-error streak on confirmed I/O.
            attempt.conn.record_confirmed_datagram_send();
        }
        // Account for a committed datagram before checking expiry. Its
        // submission may have extended the idle deadline while we waited
        // for completion. A definite refusal cannot extend that deadline.
        drop(attempt);
        let completed_at = completion_time.unwrap_or_else(Instant::now);
        self.check_expiry(completed_at)?;
        // The old idle cutoff can wake a send that already restarted the
        // idle timer. Leave the packet in flight without claiming confirmed
        // delivery or charging a still-live caller with an expired budget.
        if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::TimedOut)
            && self.udp_submission.get().is_some()
            && deadline.cutoff.is_some_and(|end| completed_at >= end)
            && deadline
                .caller
                .is_none_or(|caller| !caller.has_elapsed(completed_at, SystemTime::now()))
        {
            return Ok(());
        }
        result.map(|_| ()).map_err(QuicError::Io)
    }

    fn record_submitted_datagram(
        &mut self,
        peer: SocketAddr,
        mut packets: Vec<BuiltPacket>,
        origin: DatagramOrigin,
        submitted: SubmittedDatagram,
    ) {
        let SubmittedDatagram {
            at: now,
            bytes,
            ecn,
            ack_only,
        } = submitted;
        // The peer can ACK a submitted packet even if its completion was lost.
        // Use the same submission time for idle, keepalive and recovery.
        self.record_packet_sent(now, packets.iter().any(|packet| packet.ack_eliciting));
        self.record_unvalidated_bytes_sent(peer, bytes);
        let active_path = peer == self.peer_addr;
        // Dedicated probes occupy one packet. Commit their recovery metadata in
        // the same transition as bytes in flight, before another flush or ACK.
        match origin {
            DatagramOrigin::PathMtuProbe => {
                self.path_mtu.in_flight_probe = Some(PathMtuProbe {
                    pn: packets[0].pn,
                    size: bytes,
                    sent_at: now,
                });
                self.path_mtu.next_probe_at = None;
            }
            DatagramOrigin::PtoProbe(source) => {
                let packet = &mut packets[0];
                packet.track_retransmission = !matches!(source, ProbeSource::Ping);
                match source {
                    ProbeSource::Queued { index, range, tail } => {
                        self.consume_queued_probe(packet.space, index, range, tail);
                    }
                    ProbeSource::InFlight(original, range) => {
                        self.probe_copies[packet.space as usize]
                            .entry(range)
                            .or_default()
                            .extend([original, packet.pn]);
                    }
                    ProbeSource::Ping => {}
                }
                self.pto_probe_pending = false;
                self.loss_detection.on_pto_timeout();
            }
            DatagramOrigin::Pending
            | DatagramOrigin::Targeted(_)
            | DatagramOrigin::ConnectionClose => {}
        }

        for packet in packets {
            for frame in &packet.frames {
                if let Frame::NewConnectionId {
                    sequence_number, ..
                } = frame
                {
                    self.cid_manager
                        .record_local_cid_advertised(*sequence_number);
                }
                if let Frame::RetireConnectionId { sequence_number } = frame {
                    self.cid_manager
                        .record_peer_cid_retirement_sent(*sequence_number);
                }
            }
            if packet.congestion_controlled {
                let sent_ecn_counts = &mut self.sent_ecn_counts[packet.space as usize];
                match ecn {
                    Some(UdpEcnCodepoint::Ect0) => {
                        sent_ecn_counts.ect0 = sent_ecn_counts.ect0.saturating_add(1);
                    }
                    Some(UdpEcnCodepoint::Ect1) => {
                        sent_ecn_counts.ect1 = sent_ecn_counts.ect1.saturating_add(1);
                    }
                    _ => {}
                }
            }
            let frame_kinds: Vec<&'static str> =
                packet.frames.iter().map(Self::frame_kind).collect();
            Self::trace_event(|| {
                format!(
                    "send {:?} pn={} len={} ack_eliciting={} frames={:?}",
                    packet.space,
                    packet.pn,
                    packet.bytes.len(),
                    packet.ack_eliciting,
                    frame_kinds
                )
            });
            // Candidate-path validation has its own pacing and amplification
            // budget. Its delivery or loss says nothing about the active path.
            if active_path && packet.congestion_controlled {
                self.congestion.on_packet_sent(packet.bytes.len(), now);
                if packet.track_retransmission && packet.ack_eliciting {
                    self.sent_frames[packet.space as usize].insert(packet.pn, packet.frames);
                }
                self.loss_detection.on_packet_sent(SentPacket {
                    pn: packet.pn,
                    space: packet.space,
                    time_sent: now,
                    size: packet.bytes.len(),
                    ack_eliciting: packet.ack_eliciting,
                    ecn_marking: ecn,
                });
                if packet.app_kind == Some(ApplicationPacketKind::ZeroRtt) {
                    self.zero_rtt_in_flight.insert(packet.pn);
                }
            }
            if active_path && !packet.congestion_controlled {
                self.loss_detection
                    .record_send_time(packet.space, packet.pn, now);
            }
            if packet.app_kind == Some(ApplicationPacketKind::OneRtt) {
                self.one_rtt_packets_sent_with_current_keys = self
                    .one_rtt_packets_sent_with_current_keys
                    .saturating_add(1);
            }
        }

        if ack_only {
            return;
        }
        let (next_send, rtt, window, credit_bytes) = if active_path {
            (
                &mut self.next_paced_send_time,
                self.loss_detection.rtt.smoothed_rtt,
                self.congestion.window(),
                (self.congestion.window() / 4).min(8 * self.max_send_udp_payload_size),
            )
        } else {
            (
                &mut self.next_validation_send_time,
                crate::recovery::loss_detection::INITIAL_RTT,
                crate::recovery::congestion::INITIAL_WINDOW,
                0,
            )
        };
        *next_send = Some(next_pacing_deadline(
            *next_send,
            now,
            bytes,
            window,
            rtt,
            credit_bytes,
        ));
    }

    async fn send_frames_to_addr(
        &mut self,
        space: PacketNumberSpace,
        packet_frames: Vec<Frame>,
        payload: Vec<u8>,
        peer_addr: SocketAddr,
        options: FrameSendOptions,
    ) -> Result<bool, QuicError> {
        self.send_frames_with_behavior(
            space,
            packet_frames,
            payload,
            peer_addr,
            options,
            UdpSendBehavior::Socket,
        )
        .await
    }

    async fn send_frames_with_behavior(
        &mut self,
        space: PacketNumberSpace,
        packet_frames: Vec<Frame>,
        payload: Vec<u8>,
        peer_addr: SocketAddr,
        options: FrameSendOptions,
        behavior: UdpSendBehavior,
    ) -> Result<bool, QuicError> {
        let Some(packet) =
            self.build_packet_to_addr(space, packet_frames, payload, peer_addr, options.kind, 0)?
        else {
            return Ok(false);
        };

        let datagram = packet.bytes.clone();
        self.send_built_datagram_to_addr_with_behavior(
            peer_addr,
            datagram,
            vec![packet],
            options.origin,
            behavior,
            options.deadline,
        )
        .await?;

        Ok(true)
    }

    async fn flush_pending_connection_close(
        &mut self,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        // This path is shared by standalone receives, managed polls and
        // explicit flushes. None may start a retransmission after expiry.
        if self.expire_close_if_due(Instant::now()) {
            return Err(QuicError::ConnectionDraining);
        }
        if self.state == ConnectionState::Closing && self.closing_response_pending {
            let close_frames = self.closing_frames.clone();
            let result = self
                .send_connection_close_frames(&close_frames, deadline)
                .await;
            // Pacing or an in-flight send can finish at either deadline.
            // Resolve the terminal state before propagating a caller timeout.
            if self.expire_close_if_due(Instant::now()) {
                return Err(QuicError::ConnectionDraining);
            }
            self.closing_response_pending = !result?;
        }
        Ok(())
    }

    async fn send_connection_close_frames(
        &mut self,
        close_frames: &[(PacketNumberSpace, Frame)],
        deadline: SendDeadline,
    ) -> Result<bool, QuicError> {
        let mut sent_all = true;

        for (space, frame) in close_frames {
            let mut payload = Vec::new();
            frame.encode(&mut payload)?;
            if !self
                .send_frames_to_addr(
                    *space,
                    vec![frame.clone()],
                    payload,
                    self.peer_addr,
                    FrameSendOptions {
                        kind: PacketSendKind::UntrackedFrames,
                        origin: DatagramOrigin::ConnectionClose,
                        deadline,
                    },
                )
                .await?
            {
                sent_all = false;
            }
        }

        Ok(sent_all)
    }

    async fn send_targeted_pending_frames(
        &mut self,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        let mut index = 0;
        loop {
            self.expire_path_validation(Instant::now());
            let Some(&(peer, space, ref frame)) = self.pending_targeted_frames.get(index) else {
                break;
            };
            let challenge_expiry = if let Frame::PathChallenge { data } = frame {
                let Some(validation) = self
                    .pending_peer_path_validation
                    .as_ref()
                    .filter(|v| v.peer_addr == peer && v.challenge_data == *data)
                else {
                    // Validation may already have completed while the frame was queued.
                    self.pending_targeted_frames.remove(index);
                    continue;
                };
                Some(validation.expires_at)
            } else {
                None
            };
            let ready = match space {
                PacketNumberSpace::ApplicationData => match self.application_send_kind() {
                    Some(ApplicationPacketKind::ZeroRtt) => {
                        Self::frame_allowed_to_send_in_zero_rtt(frame)
                    }
                    Some(ApplicationPacketKind::OneRtt) => true,
                    None => false,
                },
                _ => self.keys.get(space).is_some(),
            };
            if !ready {
                index += 1;
                continue;
            }

            // Leave deferred frames and the not-yet-built frame in the queue.
            // Encoding or key-update failure must preserve their original order.
            let frame = frame.clone();
            if space == PacketNumberSpace::ApplicationData {
                self.maybe_initiate_key_update()?;
            }
            let mut payload = Vec::new();
            frame.encode(&mut payload)?;
            let Some(packet) = self.build_packet_to_addr(
                space,
                vec![frame],
                payload,
                peer,
                PacketSendKind::UntrackedFrames,
                0,
            )?
            else {
                break;
            };
            self.pending_targeted_frames.remove(index);
            let bytes = packet.bytes.clone();
            let result = self
                .send_built_datagram_to_addr_with_behavior(
                    peer,
                    bytes,
                    vec![packet],
                    DatagramOrigin::Targeted(index),
                    UdpSendBehavior::Socket,
                    deadline.capped(challenge_expiry),
                )
                .await;
            // An internal validation timeout retires only this challenge. The
            // send guard has already restored or charged it according to the receipt.
            let now = Instant::now();
            if challenge_expiry.is_some_and(|at| now >= at)
                && !deadline.has_elapsed(now, SystemTime::now())
                && matches!(&result, Err(QuicError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut)
            {
                continue;
            }
            result?;
        }
        Ok(())
    }

    fn build_path_mtu_probe_packet(
        &mut self,
        target_size: usize,
    ) -> Result<Option<BuiltPacket>, QuicError> {
        let space = PacketNumberSpace::ApplicationData;
        let Some(keys) = self.keys.get(space) else {
            return Ok(None);
        };

        let pn = self.next_pn[space as usize];
        let largest_acked = self.loss_detection.largest_acked(space).unwrap_or(0);
        let dcid = self.cid_manager.active_peer_cid().clone();
        let (base_packet, _, _) = crate::packet::one_rtt::encode_one_rtt_packet(
            &dcid,
            false,
            self.local_key_phase,
            pn,
            largest_acked,
            &[0x01],
        );
        let base_size = base_packet.len() + keys.local.tag_len();
        if target_size <= base_size {
            return Ok(None);
        }

        let mut payload = vec![0x01];
        payload.resize(payload.len() + (target_size - base_size), 0x00);
        self.build_packet_to_addr(
            space,
            vec![Frame::Ping],
            payload,
            self.peer_addr,
            PacketSendKind::Regular,
            0,
        )
    }

    async fn send_path_mtu_probe(&mut self, deadline: SendDeadline) -> Result<(), QuicError> {
        self.send_path_mtu_probe_with_behavior(UdpSendBehavior::Socket, deadline)
            .await
    }

    async fn send_path_mtu_probe_with_behavior(
        &mut self,
        send_behavior: UdpSendBehavior,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        let now = Instant::now();
        if !self.path_mtu_probe_due(now) {
            return Ok(());
        }

        let Some(target_size) = self.next_path_mtu_probe_size() else {
            return Ok(());
        };

        let Some(packet) = self.build_path_mtu_probe_packet(target_size)? else {
            self.schedule_next_path_mtu_probe(now);
            return Ok(());
        };

        let probe_size = packet.bytes.len();
        let datagram = packet.bytes.clone();
        let send_result = self
            .send_built_datagram_to_addr_with_behavior(
                self.peer_addr,
                datagram,
                vec![packet],
                DatagramOrigin::PathMtuProbe,
                send_behavior,
                deadline,
            )
            .await;
        self.handle_path_mtu_probe_send_result(probe_size, send_result)
    }

    fn packet_payload_budget(&self, space: PacketNumberSpace) -> usize {
        let tag_len = if space == PacketNumberSpace::ApplicationData {
            match self.application_send_kind() {
                Some(ApplicationPacketKind::ZeroRtt) => self
                    .keys
                    .zero_rtt_local()
                    .map(|k| k.packet.tag_len())
                    .unwrap_or(16),
                _ => self
                    .keys
                    .get(space)
                    .map(|k| k.local.tag_len())
                    .unwrap_or(16),
            }
        } else {
            self.keys
                .get(space)
                .map(|k| k.local.tag_len())
                .unwrap_or(16)
        };
        self.max_send_udp_payload_size
            .saturating_sub(PACKET_OVERHEAD)
            .saturating_sub(tag_len)
    }

    fn select_probe_frame(
        &self,
        space: PacketNumberSpace,
    ) -> Result<(Frame, ProbeSource), QuicError> {
        let budget = self.packet_payload_budget(space);
        for (index, (queued_space, frame)) in self.pending_frames.iter().enumerate() {
            let Some(range) = ProbeRange::of(frame) else {
                continue;
            };
            if *queued_space != space || !self.stream_frame_allowed_after_state_change(frame) {
                continue;
            }
            let mut encoded = Vec::new();
            frame.encode(&mut encoded)?;
            if encoded.len() <= budget {
                return Ok((
                    frame.clone(),
                    ProbeSource::Queued {
                        index,
                        range,
                        tail: None,
                    },
                ));
            }
            if let Some((head, tail)) = Self::split_frame(frame, budget) {
                return Ok((
                    head,
                    ProbeSource::Queued {
                        index,
                        range,
                        tail: Some(tail),
                    },
                ));
            }
        }
        for (&pn, frames) in &self.sent_frames[space as usize] {
            for frame in frames {
                if let Some(key) = ProbeRange::of(frame) {
                    if self.stream_frame_allowed_after_state_change(frame) {
                        let mut encoded = Vec::new();
                        frame.encode(&mut encoded)?;
                        if encoded.len() <= budget {
                            return Ok((frame.clone(), ProbeSource::InFlight(pn, key)));
                        }
                    }
                }
            }
        }
        Ok((Frame::Ping, ProbeSource::Ping))
    }

    fn consume_queued_probe(
        &mut self,
        space: PacketNumberSpace,
        index: usize,
        range: ProbeRange,
        tail: Option<Frame>,
    ) {
        // The selected range stayed queued until UDP acceptance. If intervening
        // bookkeeping moved it, identify it by its immutable stream/crypto offsets.
        let matches =
            |(s, f): &(PacketNumberSpace, Frame)| *s == space && ProbeRange::of(f) == Some(range);
        let index = if self.pending_frames.get(index).is_some_and(matches) {
            index
        } else if let Some(index) = self.pending_frames.iter().position(matches) {
            index
        } else {
            return;
        };
        if let Some(tail) = tail {
            self.pending_frames[index].1 = tail;
        } else {
            self.pending_frames.remove(index);
        }
    }

    async fn send_pending_pto_probe(&mut self, deadline: SendDeadline) -> Result<(), QuicError> {
        self.send_pto_probe_with_behavior(deadline, UdpSendBehavior::Socket)
            .await
    }

    async fn send_pto_probe_with_behavior(
        &mut self,
        deadline: SendDeadline,
        behavior: UdpSendBehavior,
    ) -> Result<(), QuicError> {
        if !self.pto_probe_pending {
            return Ok(());
        }
        // ACKs and key discard can obsolete a probe between the timer and the flush.
        let due = self.pto_timer().filter(|(at, _)| {
            self.loss_detection.next_loss_timer().is_none() && *at <= Instant::now()
        });
        let Some((_, space)) = due else {
            self.pto_probe_pending = false;
            return Ok(());
        };
        if space == PacketNumberSpace::ApplicationData {
            self.maybe_initiate_key_update()?;
        }
        let (frame, source) = self.select_probe_frame(space)?;
        let mut payload = Vec::new();
        frame.encode(&mut payload)?;
        let carries_data = !matches!(source, ProbeSource::Ping);
        let sent = self
            .send_frames_with_behavior(
                space,
                vec![frame],
                payload,
                self.peer_addr,
                FrameSendOptions {
                    kind: PacketSendKind::PtoProbe,
                    origin: DatagramOrigin::PtoProbe(source),
                    deadline,
                },
                behavior,
            )
            .await;
        match sent {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(QuicError::Io(e)) if carries_data && is_udp_datagram_too_large(&e) => {}
            Err(e) => return Err(e),
        }
        // A smaller PING may fit the path MTU or remaining amplification allowance.
        if carries_data {
            let mut ping = Vec::new();
            Frame::Ping.encode(&mut ping)?;
            self.send_frames_to_addr(
                space,
                vec![Frame::Ping],
                ping,
                self.peer_addr,
                FrameSendOptions {
                    kind: PacketSendKind::PtoProbe,
                    origin: DatagramOrigin::PtoProbe(ProbeSource::Ping),
                    deadline,
                },
            )
            .await?;
        }
        Ok(())
    }

    /// Send all pending frames as QUIC packets with AEAD protection.
    ///
    /// Coalesces multiple frames into a single packet up to the MTU,
    /// fragments CRYPTO/STREAM frames that exceed the payload budget,
    /// checks the congestion window before sending, and records frames
    /// for retransmission on loss.
    pub(crate) async fn send_pending_frames(&mut self) -> Result<(), QuicError> {
        self.send_pending_frames_before(SendDeadline::default())
            .await
    }

    async fn send_pending_frames_before(
        &mut self,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        // Account for pacing and UDP readiness in the standalone drive,
        // including a timed-out flush. The shared socket accounts for all
        // connections together in the endpoint receive loop.
        let started = Instant::now();
        let sent_before = self.successful_datagram_send_generation;
        let result = self.send_pending_frames_inner(deadline).await;
        // Unrelated endpoint traffic may trigger many flushes while a
        // delayed ACK is still waiting for its first send opportunity.
        self.ack_retry_delay = if self.successful_datagram_send_generation == sent_before
            && [
                PacketNumberSpace::Initial,
                PacketNumberSpace::Handshake,
                PacketNumberSpace::ApplicationData,
            ]
            .into_iter()
            .any(|space| {
                self.ack_deadline(space, started)
                    .is_some_and(|due| due <= started)
            }) {
            self.ack_retry_delay.saturating_mul(2).clamp(
                EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
                MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
            )
        } else {
            Duration::ZERO
        };
        if !self.endpoint_managed {
            self.gap_clock.advance(started.elapsed());
        }
        result
    }

    async fn send_pending_frames_inner(&mut self, deadline: SendDeadline) -> Result<(), QuicError> {
        self.send_pending_pto_probe(deadline).await?;

        // Reap terminal streams before advertising replenished stream credit.
        self.streams.gc_closed_streams();

        // Generate ACK frames first
        self.generate_acks();

        // Generate flow control updates
        self.generate_flow_control_updates();

        // Generate MAX_STREAMS replenishment.
        self.generate_stream_limit_updates();

        // Generate NEW_CONNECTION_ID / RETIRE_CONNECTION_ID frames.
        self.generate_connection_id_updates()?;

        let mut coalesced_datagram = Vec::new();
        let mut assembly = FlushAssembly {
            conn: self,
            space: PacketNumberSpace::Initial,
            remaining: VecDeque::new(),
            coalesced: Vec::new(),
            following: None,
        };

        // Send one or more packets per encryption space.
        for space_idx in 0..3usize {
            let space = match space_idx {
                0 => PacketNumberSpace::Initial,
                1 => PacketNumberSpace::Handshake,
                _ => PacketNumberSpace::ApplicationData,
            };

            // A space skipped for missing keys was visited normally. Only
            // an early exit should rearm ACKs in unvisited spaces on drop.
            assembly.space = space;
            if space == PacketNumberSpace::ApplicationData {
                if assembly.conn.application_send_kind().is_none() {
                    continue;
                }
            } else if assembly.conn.keys.get(space).is_none() {
                continue;
            }

            // Separate frames for this space from other spaces.
            let mut other_frames = VecDeque::new();
            while let Some((s, frame)) = assembly.conn.pending_frames.pop_front() {
                if s == space {
                    assembly.remaining.push_back(frame);
                } else {
                    other_frames.push_back((s, frame));
                }
            }
            assembly.conn.pending_frames = other_frames;

            if space == PacketNumberSpace::ApplicationData
                && matches!(
                    assembly.conn.application_send_kind(),
                    Some(ApplicationPacketKind::ZeroRtt)
                )
            {
                let mut zero_rtt_frames = VecDeque::new();
                while let Some(frame) = assembly.remaining.pop_front() {
                    if Self::frame_allowed_to_send_in_zero_rtt(&frame) {
                        zero_rtt_frames.push_back(frame);
                    } else {
                        assembly.conn.pending_frames.push_back((space, frame));
                    }
                }
                assembly.remaining = zero_rtt_frames;
            }

            // Send packets until all frames for this space are consumed
            // (or the congestion window blocks us).
            while !assembly.remaining.is_empty() {
                if space == PacketNumberSpace::ApplicationData {
                    if let Err(error) = assembly.conn.maybe_initiate_key_update() {
                        assembly.conn.restore_packet_assembly_after_error(
                            &mut assembly.coalesced,
                            space,
                            Vec::new(),
                            None,
                            &mut assembly.remaining,
                        );
                        return Err(error);
                    }
                }
                let max_payload = assembly.conn.packet_payload_budget(space);

                let mut packet_frames: Vec<Frame> = Vec::new();
                let mut payload = Vec::new();

                while let Some(frame) = assembly.remaining.pop_front() {
                    let mut trial_buf = Vec::new();
                    if let Err(error) = frame.encode(&mut trial_buf) {
                        assembly.conn.restore_packet_assembly_after_error(
                            &mut assembly.coalesced,
                            space,
                            packet_frames,
                            Some(frame),
                            &mut assembly.remaining,
                        );
                        return Err(error);
                    }
                    let budget = max_payload.saturating_sub(payload.len());

                    if trial_buf.len() <= budget {
                        // A due ACK can leave a full congestion window on its own. Bundling
                        // STREAM data with it could leave both peers waiting for each other's ACK.
                        let send_ack_alone = packet_frames.is_empty()
                            && matches!(frame, Frame::Ack(_))
                            && !assembly.conn.congestion.can_send(
                                assembly
                                    .conn
                                    .max_send_udp_payload_size
                                    .saturating_add(coalesced_datagram.len()),
                            );
                        payload.extend_from_slice(&trial_buf);
                        packet_frames.push(frame);
                        if send_ack_alone {
                            break;
                        }
                    } else if budget > 0 && matches!(&frame, Frame::Crypto(_) | Frame::Stream(_)) {
                        // Data-carrying frame too large: split at budget boundary.
                        if let Some((head, tail)) = Self::split_frame(&frame, budget) {
                            let mut head_buf = Vec::new();
                            if let Err(error) = head.encode(&mut head_buf) {
                                assembly.remaining.push_front(tail);
                                assembly.conn.restore_packet_assembly_after_error(
                                    &mut assembly.coalesced,
                                    space,
                                    packet_frames,
                                    Some(head),
                                    &mut assembly.remaining,
                                );
                                return Err(error);
                            }
                            payload.extend_from_slice(&head_buf);
                            packet_frames.push(head);
                            assembly.remaining.push_front(tail);
                        } else {
                            // Even the smallest fragment header does not fit.
                            // Preserve the whole frame for the next packet.
                            assembly.remaining.push_front(frame);
                        }
                        break; // packet full
                    } else if payload.is_empty() {
                        // Non-splittable frame as first frame — accept it to avoid
                        // an infinite loop (control frames are always small enough).
                        payload.extend_from_slice(&trial_buf);
                        packet_frames.push(frame);
                    } else {
                        // Doesn't fit alongside existing payload — defer to next packet.
                        assembly.remaining.push_front(frame);
                        break; // flush current packet first
                    }
                }

                if packet_frames.is_empty() {
                    break;
                }

                // Earlier packets still need their congestion and amplification credit
                // even when Application Data will go into a separate datagram.
                let pending_bytes = coalesced_datagram.len();

                let packet = match assembly.conn.build_packet_to_addr(
                    space,
                    packet_frames.clone(),
                    payload,
                    assembly.conn.peer_addr,
                    PacketSendKind::Regular,
                    pending_bytes,
                ) {
                    Ok(Some(packet)) => packet,
                    Ok(None) => {
                        // Re-queue frames — we're congestion-limited.
                        for frame in packet_frames.into_iter().rev() {
                            assembly.remaining.push_front(frame);
                        }
                        break; // stop sending for this space
                    }
                    Err(error) => {
                        assembly.conn.restore_packet_assembly_after_error(
                            &mut assembly.coalesced,
                            space,
                            packet_frames,
                            None,
                            &mut assembly.remaining,
                        );
                        return Err(error);
                    }
                };

                let application = space == PacketNumberSpace::ApplicationData;
                let packet = if !assembly.coalesced.is_empty()
                    && (application
                        || coalesced_datagram.len() + packet.bytes.len()
                            > assembly.conn.max_send_udp_payload_size)
                {
                    // This packet belongs to the next datagram; keep it under
                    // the assembly guard until the earlier datagram completes.
                    assembly.following = Some(packet);
                    let datagram = std::mem::take(&mut coalesced_datagram);
                    let packets = std::mem::take(&mut assembly.coalesced);
                    assembly
                        .conn
                        .send_built_datagram_to_addr(
                            assembly.conn.peer_addr,
                            datagram,
                            packets,
                            deadline,
                        )
                        .await?;
                    assembly.following.take().expect("next datagram packet")
                } else {
                    packet
                };

                if application {
                    let bytes = packet.bytes.clone();
                    assembly
                        .conn
                        .send_built_datagram_to_addr(
                            assembly.conn.peer_addr,
                            bytes,
                            vec![packet],
                            deadline,
                        )
                        .await?;
                } else {
                    coalesced_datagram.extend_from_slice(&packet.bytes);
                    assembly.coalesced.push(packet);
                }
            }

            // Re-queue any unsent frames (congestion-limited).
            for f in assembly.remaining.drain(..) {
                assembly.conn.pending_frames.push_back((space, f));
            }
        }

        if !assembly.coalesced.is_empty() {
            let datagram = std::mem::take(&mut coalesced_datagram);
            let packets = std::mem::take(&mut assembly.coalesced);
            assembly
                .conn
                .send_built_datagram_to_addr(assembly.conn.peer_addr, datagram, packets, deadline)
                .await?;
        }

        drop(assembly);

        self.send_targeted_pending_frames(deadline).await?;
        self.send_path_mtu_probe(deadline).await?;

        // Discard deferred Initial keys after their final queued frames (QUIC-15).
        self.process_deferred_key_discards();

        Ok(())
    }

    // ---- PN range tracking for ACK generation ----

    /// Record a received packet number for ACK generation.
    /// Ranges are stored in descending order of `end` values.
    fn record_recv_pn(&mut self, space: PacketNumberSpace, pn: u64) {
        let ranges = &mut self.recv_pn_ranges[space as usize];
        let insert_idx = ranges
            .iter()
            .position(|&(_, end)| end < pn)
            .unwrap_or(ranges.len());

        if insert_idx > 0 {
            let (start, end) = ranges[insert_idx - 1];
            if pn >= start && pn <= end {
                return;
            }
        }
        if insert_idx < ranges.len() {
            let (start, end) = ranges[insert_idx];
            if pn >= start && pn <= end {
                return;
            }
        }

        let mut merged_start = pn;
        let mut merged_end = pn;
        let mut remove_from = insert_idx;
        let mut remove_to = insert_idx;

        if insert_idx > 0 {
            let (start, end) = ranges[insert_idx - 1];
            if Self::packet_numbers_are_adjacent(pn, start) {
                merged_end = end;
                remove_from = insert_idx - 1;
            }
        }

        if insert_idx < ranges.len() {
            let (start, end) = ranges[insert_idx];
            if Self::packet_numbers_are_adjacent(end, merged_start) {
                merged_start = start;
                merged_end = merged_end.max(end);
                remove_to = insert_idx + 1;
            }
        }

        ranges.splice(remove_from..remove_to, [(merged_start, merged_end)]);
        if ranges.len() > MAX_TRACKED_RECV_PN_RANGES {
            ranges.truncate(MAX_TRACKED_RECV_PN_RANGES);
        }
    }

    fn packet_numbers_are_adjacent(lower: u64, higher: u64) -> bool {
        lower.checked_add(1) == Some(higher)
    }

    fn stream_has_received_all_data(stream: &StreamState) -> Result<bool, &'static str> {
        let Some(final_size) = stream.final_size else {
            return Ok(false);
        };

        if stream.recv_offset > final_size {
            return Err("read offset exceeds final size");
        }
        if stream.recv_offset == final_size {
            return Ok(true);
        }

        // Runs are ordered and every pair of neighbors has a gap. The
        // last run therefore has the largest end and only a single run
        // can cover the entire unread suffix.
        let Some((&start, bytes)) = stream.recv_buf.last_key_value() else {
            return Ok(false);
        };
        let end = start
            .checked_add(bytes.len() as u64)
            .ok_or("buffered receive coverage overflowed")?;
        if end > final_size {
            return Err("buffered receive coverage exceeds final size");
        }
        Ok(stream.recv_buf.len() == 1 && start == stream.recv_offset && end == final_size)
    }

    // ---- QUIC-10: Key update rotation (RFC 9001 §6) ----

    /// Try to decrypt a 1-RTT packet using the next key generation.
    /// Called when the received key phase differs from our current key phase.
    ///
    /// On success, commits the key update: replaces packet keys in the existing
    /// DirectionalKeys (header protection keys never change — RFC 9001 §5.4),
    /// toggles `key_phase`, and advances `next_secrets`.
    fn try_decrypt_with_next_keys(
        &mut self,
        pn: u64,
        recv_key_phase: bool,
        header: &[u8],
        ciphertext: &mut [u8],
    ) -> Result<usize, QuicError> {
        // Don't process key updates for packets older than when we last updated
        if pn < self.key_update_pn {
            return Err(QuicError::InvalidPacket("stale key phase packet".into()));
        }

        if self
            .pending_remote_key_update
            .as_ref()
            .is_some_and(|update| update.key_phase == recv_key_phase)
        {
            let plaintext_len = aead::decrypt_packet(
                pn,
                header,
                ciphertext,
                self.pending_remote_key_update
                    .as_ref()
                    .expect("checked above")
                    .remote
                    .as_ref(),
            )?;

            let pending = self
                .pending_remote_key_update
                .take()
                .expect("checked above");
            if let Some(ref mut dk) = self.keys.one_rtt {
                dk.remote = pending.remote;
            }
            self.remote_key_phase = pending.key_phase;
            self.key_update_pn = pn;

            return Ok(plaintext_len);
        }

        // Derive next keys from secrets (this also advances the secret state).
        let next_keys = self
            .next_secrets
            .as_mut()
            .ok_or_else(|| {
                QuicError::Transport(
                    TransportErrorCode::KeyUpdateError,
                    "no next secrets available".into(),
                )
            })?
            .next_packet_keys();

        // Try to decrypt with the new remote key.
        let plaintext_len =
            aead::decrypt_packet(pn, header, ciphertext, next_keys.remote.as_ref())?;

        // Decryption succeeded — commit the key update.
        // Replace only the packet keys; header protection keys are unchanged (RFC 9001 §5.4).
        if let Some(ref mut dk) = self.keys.one_rtt {
            dk.local = next_keys.local;
            dk.remote = next_keys.remote;
        }

        self.local_key_phase = recv_key_phase;
        self.remote_key_phase = recv_key_phase;
        self.pending_remote_key_update = None;
        self.one_rtt_packets_sent_with_current_keys = 0;
        self.key_update_pn = pn;

        Ok(plaintext_len)
    }
}

// Manual Debug implementation since QuicTls contains dyn types
impl std::fmt::Debug for QuicConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicConnection")
            .field("state", &self.state)
            .field("side", &self.side)
            .field("peer_addr", &self.peer_addr)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{QuicClient, QuicClientConfig};
    use crate::packet::header::{PacketHeader, PacketNumberSpace};
    use crate::packet::retry;
    use crate::recovery::congestion::INITIAL_WINDOW;
    use crate::server::QuicListener;
    use crate::server::QuicServerConfig;
    use crate::transport::flow_control::StreamFlowControl;
    use crate::transport::stream_manager::StreamState;
    use rcgen::{CertifiedKey, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ClientConfig, RootCertStore, ServerConfig};
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep;
    use starfish_reactor::reactor::Reactor;
    use std::collections::HashMap;
    use std::net::Ipv6Addr;
    use std::sync::{Arc, Mutex};

    #[test]
    fn windows_recv_buffer_shortfalls_are_diagnostic_only() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            // Pin the documented policy independently of the production constant.
            let target = 256 * 1024;
            for (result, expected) in [
                (Ok(target), None),
                (Ok(target + 1), None),
                (Ok(65536), Some("granted=65536")),
                (Err(std::io::Error::other("refused")), Some("error=refused")),
            ] {
                let mut output = Vec::new();
                let _socket = bind_windows_udp_socket(
                    "127.0.0.1:0".parse().unwrap(),
                    |_, requested| {
                        assert_eq!(requested, target);
                        result
                    },
                    || Some(&mut output),
                )
                .await
                .unwrap();
                assert_eq!(
                    String::from_utf8(output).unwrap(),
                    expected
                        .map(|detail| format!(
                            "starfish-quic: SO_RCVBUF requested={target} {detail}\n"
                        ))
                        .unwrap_or_default()
                );
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn windows_bind_survives_failed_receive_buffer_trace() {
        #[derive(Default)]
        struct BrokenTrace {
            attempted: bool,
        }
        impl std::io::Write for BrokenTrace {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                self.attempted = true;
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut output = BrokenTrace::default();
            let socket = bind_windows_udp_socket(
                "127.0.0.1:0".parse().unwrap(),
                |_, _| Err(std::io::ErrorKind::PermissionDenied.into()),
                || Some(&mut output),
            )
            .await
            .unwrap();
            assert!(output.attempted);
            let mut clone = socket.try_clone().unwrap();
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.send_to(b"ok", socket.local_addr().unwrap()).unwrap();
            let mut buf = [0; 2];
            let timeout = Some(IOTimeout::Duration(Duration::from_secs(2)));
            let (n, _) = clone
                .recv_from_with_timeout(&mut buf, &timeout)
                .await
                .unwrap();
            assert_eq!(&buf[..n], b"ok");
        });
        reactor.run();
        task.unwrap_result();
    }

    /// Create a client QuicConnection for testing (no reactor needed).
    fn make_test_client() -> QuicConnection {
        make_test_client_for_peer("127.0.0.1:4433".parse().unwrap())
    }

    fn make_test_client_for_peer(peer_addr: SocketAddr) -> QuicConnection {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let std_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = starfish_reactor::cooperative_io::udp_socket::UdpSocket::new(std_socket);
        let local_cid = ConnectionId::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let remote_cid =
            ConnectionId::from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x11, 0x22]);

        // Minimal TLS config that doesn't verify server certs (test only)
        let mut tls_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth();
        tls_config.alpn_protocols = vec![b"h3".to_vec()];

        let mut transport_params = packet::LocalTransportParameters::new(
            DEFAULT_INITIAL_MAX_DATA,
            DEFAULT_INITIAL_MAX_STREAM_DATA,
            DEFAULT_INITIAL_MAX_STREAMS_BIDI,
            DEFAULT_INITIAL_MAX_STREAMS_UNI,
        );
        transport_params.max_idle_timeout_ms = DEFAULT_IDLE_TIMEOUT_MS;
        transport_params.max_udp_payload_size = MAX_LOCAL_UDP_PAYLOAD_SIZE as u64;
        transport_params.initial_source_connection_id = Some(local_cid.clone());

        let encoded = packet::encode_transport_parameters(&transport_params).unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("localhost".to_string()).unwrap();
        let tls = rustls::quic::ClientConnection::new(
            Arc::new(tls_config),
            rustls::quic::Version::V1,
            server_name,
            encoded,
        )
        .unwrap();

        let mut conn = QuicConnection::new_client(
            socket,
            peer_addr,
            local_cid,
            remote_cid,
            tls,
            &transport_params,
        )
        .unwrap();
        conn.process_tls_output().unwrap();
        conn
    }

    fn enable_application_data(conn: &mut QuicConnection) {
        let provider = rustls::crypto::ring::default_provider();
        let keys =
            crate::crypto::keys::derive_initial_keys(&[1, 2, 3, 4, 5, 6, 7, 8], true, &provider)
                .unwrap();
        conn.keys
            .set_from_quic_keys(PacketNumberSpace::ApplicationData, keys);
        conn.state = ConnectionState::Connected;
        conn.peer_transport_parameters_applied = true;
        conn.path_mtu.peer_max_udp_payload_size = MAX_LOCAL_UDP_PAYLOAD_SIZE;
        conn.path_mtu.next_probe_at = Some(Instant::now());
        conn.pending_frames.clear();
    }

    fn enable_handshake_data(conn: &mut QuicConnection) {
        let provider = rustls::crypto::ring::default_provider();
        let keys =
            crate::crypto::keys::derive_initial_keys(&[8, 7, 6, 5, 4, 3, 2, 1], true, &provider)
                .unwrap();
        conn.keys
            .set_from_quic_keys(PacketNumberSpace::Handshake, keys);
        conn.state = ConnectionState::Handshake;
    }

    fn enable_zero_rtt(conn: &mut QuicConnection) {
        let provider = rustls::crypto::ring::default_provider();
        let keys =
            crate::crypto::keys::derive_initial_keys(&[9, 8, 7, 6, 5, 4, 3, 2], true, &provider)
                .unwrap();
        conn.keys.set_zero_rtt(
            true,
            rustls::quic::DirectionalKeys {
                header: keys.local.header,
                packet: keys.local.packet,
            },
        );
        conn.remembered_peer_transport_parameters =
            Some(packet::PeerTransportParameters::default());
    }

    fn make_connected_test_client() -> QuicConnection {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);
        conn
    }

    fn assert_transport_close(conn: &QuicConnection, expected: TransportErrorCode) {
        assert_eq!(conn.state(), ConnectionState::Closing);
        assert!(conn.closing_response_pending);
        assert!(conn.closing_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::ConnectionClose {
                is_transport: true,
                error_code,
                reason,
                ..
            } if *error_code == expected.to_u64()
                && reason.is_empty()
        )));
    }

    fn assert_internal_transport_close(conn: &QuicConnection) {
        assert_transport_close(conn, TransportErrorCode::InternalError);
    }

    fn generate_self_signed_cert() -> CertifiedKey {
        let subject_alt_names = vec!["localhost".to_string()];
        let mut params = rcgen::CertificateParams::new(subject_alt_names).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "localhost");

        let key_pair = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key_pair).unwrap();
        CertifiedKey { cert, key_pair }
    }

    fn make_quic_configs() -> (QuicServerConfig, QuicClientConfig) {
        let certified = generate_self_signed_cert();
        let key_der =
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

        let server_tls = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key_der)
            .unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(certified.cert.der().clone()).unwrap();
        let client_tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();

        (
            QuicServerConfig::new(server_tls),
            QuicClientConfig::new(client_tls),
        )
    }

    fn arm_path_mtu_probe(conn: &mut QuicConnection) -> BuiltPacket {
        let target_size = conn.next_path_mtu_probe_size().unwrap();
        let packet = conn
            .build_path_mtu_probe_packet(target_size)
            .unwrap()
            .unwrap();
        let sent_at = Instant::now() - Duration::from_millis(1);
        conn.sent_ecn_counts[PacketNumberSpace::ApplicationData as usize].ect0 = conn
            .sent_ecn_counts[PacketNumberSpace::ApplicationData as usize]
            .ect0
            .saturating_add(1);
        conn.sent_frames[PacketNumberSpace::ApplicationData as usize]
            .insert(packet.pn, packet.frames.clone());
        conn.loss_detection
            .on_packet_sent(crate::recovery::loss_detection::SentPacket {
                pn: packet.pn,
                space: packet.space,
                time_sent: sent_at,
                size: packet.bytes.len(),
                ack_eliciting: packet.ack_eliciting,
                ecn_marking: Some(UdpEcnCodepoint::Ect0),
            });
        conn.congestion.on_packet_sent(packet.bytes.len(), sent_at);
        conn.path_mtu.in_flight_probe = Some(PathMtuProbe {
            pn: packet.pn,
            size: packet.bytes.len(),
            sent_at,
        });
        conn.path_mtu.next_probe_at = None;
        packet
    }

    /// No-op TLS certificate verifier for tests.
    #[derive(Debug)]
    struct NoVerify;

    impl rustls::client::danger::ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    /// Build a valid Retry packet (with correct integrity tag) targeting the given connection.
    fn build_retry_packet(
        original_dcid: &ConnectionId,
        client_dcid: &ConnectionId,
        retry_scid: &ConnectionId,
        token: &[u8],
    ) -> Vec<u8> {
        // Encode the Retry packet without tag (DCID = client's local CID, SCID = new server CID)
        let mut pkt = retry::encode_retry_packet(client_dcid, retry_scid, token);
        let tag = retry::compute_retry_integrity_tag(original_dcid, &pkt).unwrap();
        pkt.extend_from_slice(&tag);
        pkt
    }

    fn build_preferred_address_bytes(
        addr: SocketAddr,
        connection_id: &[u8],
        stateless_reset_token: [u8; 16],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        match addr {
            SocketAddr::V4(v4) => {
                out.extend_from_slice(&v4.ip().octets());
                out.extend_from_slice(&v4.port().to_be_bytes());
                out.extend_from_slice(&Ipv6Addr::UNSPECIFIED.octets());
                out.extend_from_slice(&0u16.to_be_bytes());
            }
            SocketAddr::V6(v6) => {
                out.extend_from_slice(&[0u8; 4]);
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&v6.ip().octets());
                out.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        out.push(connection_id.len() as u8);
        out.extend_from_slice(connection_id);
        out.extend_from_slice(&stateless_reset_token);
        out
    }

    fn make_stream_state() -> StreamState {
        StreamState {
            send: Some(SendState::Ready),
            recv: Some(RecvState::Recv),
            flow_control: StreamFlowControl::new(
                DEFAULT_INITIAL_MAX_STREAM_DATA,
                DEFAULT_INITIAL_MAX_STREAM_DATA,
            ),
            recv_buf: BTreeMap::new(),
            recv_offset: 0,
            initial_gap: None,
            final_size: None,
            reset_error_code: None,
            local_cancel_error_code: None,
            receive_ended_abnormally: false,
            discard_receive_notifications: false,
            send_offset: 0,
            fin_sent: false,
            acked_send_ranges: Vec::new(),
            fin_acked: false,
        }
    }

    #[derive(Debug, Default)]
    struct RecordingCongestionState {
        acked_packets: Vec<usize>,
        ce_packets: Vec<usize>,
        lost_packets: Vec<usize>,
        persistent_congestion_events: usize,
    }

    #[derive(Debug)]
    struct RecordingCongestionController {
        shared: Arc<Mutex<RecordingCongestionState>>,
        bytes_in_flight: usize,
    }

    impl RecordingCongestionController {
        fn new(shared: Arc<Mutex<RecordingCongestionState>>) -> Self {
            Self {
                shared,
                bytes_in_flight: 0,
            }
        }
    }

    impl CongestionController for RecordingCongestionController {
        fn new_instance(&self) -> Box<dyn CongestionController> {
            Box::new(RecordingCongestionController::new(Arc::new(Mutex::new(
                RecordingCongestionState::default(),
            ))))
        }

        fn on_packet_sent(&mut self, bytes: usize, _now: Instant) {
            self.bytes_in_flight += bytes;
        }

        fn on_ack(&mut self, bytes: usize, _rtt: Duration, _sent_time: Instant, _now: Instant) {
            self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
            self.shared.lock().unwrap().acked_packets.push(bytes);
        }

        fn on_loss(&mut self, bytes: usize, _sent_time: Instant, _now: Instant) {
            self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
            self.shared.lock().unwrap().lost_packets.push(bytes);
        }

        fn on_ecn_ce(&mut self, bytes: usize, _sent_time: Instant, _now: Instant) {
            self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
            self.shared.lock().unwrap().ce_packets.push(bytes);
        }

        fn on_packet_discarded(&mut self, bytes: usize) {
            self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
        }

        fn on_persistent_congestion(&mut self) {
            self.shared.lock().unwrap().persistent_congestion_events += 1;
        }

        fn window(&self) -> usize {
            usize::MAX
        }

        fn bytes_in_flight(&self) -> usize {
            self.bytes_in_flight
        }

        fn ssthresh(&self) -> usize {
            usize::MAX
        }
    }

    #[test]
    fn open_bidi_stream_returns_valid_id() {
        let mut conn = make_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        // Client-initiated bidi streams have IDs 0, 4, 8, ... (RFC 9000 §2.1)
        assert_eq!(stream_id, 0);
        let stream_id2 = conn.open_bidi_stream().unwrap();
        assert_eq!(stream_id2, 4);
    }

    #[test]
    fn stream_send_buffers_data() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let n = conn.stream_send(stream_id, b"hello", false).unwrap();
        assert_eq!(n, 5);
    }

    #[test]
    fn stream_send_rejects_new_application_data_after_fin() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        assert_eq!(conn.stream_send(stream_id, b"final", true).unwrap(), 5);
        let pending_before = conn.pending_frames.len();
        let send_offset = conn.streams.get(stream_id).unwrap().send_offset;

        let error = conn.stream_send(stream_id, b"too late", false).unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
        assert_eq!(conn.pending_frames.len(), pending_before);
        assert_eq!(
            conn.streams.get(stream_id).unwrap().send_offset,
            send_offset
        );
    }

    #[test]
    fn receive_only_abandon_preserves_queued_response_and_fin() {
        let mut conn = make_connected_test_client();
        let id = conn.open_bidi_stream().unwrap();
        assert!(!conn.stream_send_closed(id));
        assert!(!conn.stream_send_closed(1)); // future peer bidi
        conn.stream_send(id, b"head", false).unwrap();
        assert!(!conn.stream_send_closed(id));
        conn.stream_send(id, b"body", true).unwrap();
        assert!(conn.stream_send_closed(id));
        assert!(conn.abandon_stream_receive(id, 0x100).unwrap());
        assert_eq!(
            conn.streams.get(id).unwrap().send,
            Some(SendState::DataSent)
        );
        assert!(conn.pending_frames.iter().any(|(_, f)| matches!(f, Frame::Stream(s) if s.stream_id == id && s.fin && s.data == b"body")));
        assert!(conn.pending_frames.iter().any(|(_, f)| matches!(f, Frame::StopSending { stream_id, application_error_code: 0x100 } if *stream_id == id)));
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(_, f)| matches!(f, Frame::ResetStream { stream_id, .. } if *stream_id == id)));
    }

    #[test]
    fn cancel_stream_queues_both_directions_and_discards_receive_data() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.stream_send(stream_id, b"request", true).unwrap();
        let stream = conn.streams.get_mut(stream_id).unwrap();
        stream.recv_buf.insert(0, (*b"buffered response").into());

        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        assert!(conn.stream_send_closed(stream_id));
        assert!(!conn.cancel_stream(stream_id, 0x10c).unwrap());

        let stream = conn.streams.get(stream_id).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert_eq!(stream.send, Some(SendState::ResetSent));
        assert!(stream.recv_buf.is_empty());
        assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::StopSending {
                stream_id: id,
                application_error_code: 0x10c,
            } if *id == stream_id
        )));

        let mut receive = [0u8; 1];
        assert!(matches!(
            conn.stream_recv(stream_id, &mut receive),
            Err(QuicError::StreamCancelled(0x10c))
        ));
        assert_eq!(
            conn.stream_recv(stream_id, &mut receive).unwrap(),
            (0, false)
        );
        assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::ResetStream {
                stream_id: id,
                application_error_code: 0x10c,
                ..
            } if *id == stream_id
        )));
    }

    #[test]
    fn drain_retired_stream_errors_preserves_typed_error_without_stream_id_bookkeeping() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(stream_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.local_cancel_error_code = Some(0x10c);
        }
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.is_stream_receive_active(stream_id));

        let drained = conn.drain_retired_stream_errors();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0, stream_id);
        assert!(matches!(drained[0].1, QuicError::StreamCancelled(0x10c)));
        assert!(!conn.is_stream_receive_active(stream_id));
        assert!(conn.drain_retired_stream_errors().is_empty());
    }

    #[test]
    fn cancel_stream_suppresses_queued_and_lost_stream_data() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.stream_send(stream_id, b"request", false).unwrap();
        conn.pending_frames.push_back((
            PacketNumberSpace::ApplicationData,
            Frame::StreamDataBlocked {
                stream_id,
                maximum_stream_data: 7,
            },
        ));
        let stale_stream = conn
            .pending_frames
            .iter()
            .find_map(|(_, frame)| match frame {
                Frame::Stream(stream) if stream.stream_id == stream_id => Some(frame.clone()),
                _ => None,
            })
            .expect("missing queued STREAM frame");

        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        assert!(!conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::Stream(stream) if stream.stream_id == stream_id
        ) || matches!(
            frame,
            Frame::StreamDataBlocked {
                stream_id: queued_stream_id,
                ..
            } if *queued_stream_id == stream_id
        )));

        let now = Instant::now();
        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(0, vec![stale_stream]);
        for pn in [0, 3] {
            conn.loss_detection.on_packet_sent(SentPacket {
                pn,
                space: PacketNumberSpace::ApplicationData,
                time_sent: now,
                size: 100,
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.congestion.on_packet_sent(100, now);
        }
        conn.next_pn[PacketNumberSpace::ApplicationData as usize] = 4;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Ack(crate::frame::ack::AckFrame {
                largest_acknowledged: 3,
                ack_delay: 0,
                ranges: vec![crate::frame::ack::AckRange { start: 3, end: 3 }],
                ecn: None,
            }),
        )
        .unwrap();

        assert!(!conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::Stream(stream) if stream.stream_id == stream_id
        )));
    }

    #[test]
    fn receive_frames_after_local_cancel_remain_discarded_and_accounted() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id,
                offset: 0,
                fin: false,
                data: b"abc".to_vec(),
            }),
        )
        .unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id,
                offset: 3,
                fin: true,
                data: b"d".to_vec(),
            }),
        )
        .unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id,
                application_error_code: 7,
                final_size: 4,
            },
        )
        .unwrap();

        let stream = conn.streams.get(stream_id).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert!(stream.recv_buf.is_empty());
        assert_eq!(stream.final_size, Some(4));
        assert_eq!(stream.flow_control.received_max_offset(), 4);
    }

    #[test]
    fn cancelled_receive_streams_release_connection_but_not_stream_credit() {
        let mut conn = make_connected_test_client();
        conn.flow_control = ConnectionFlowControl::new(0, 1 << 20);

        for _ in 0..3 {
            let stream_id = conn.open_bidi_stream().unwrap();
            assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset: 0,
                    fin: false,
                    data: vec![0; 200_000],
                }),
            )
            .unwrap();
        }

        conn.generate_flow_control_updates();

        assert!(conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::MaxData { .. })));
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::MaxStreamData { .. })));
    }

    #[test]
    fn cancel_stream_handles_one_way_and_already_finished_sides() {
        let mut conn = make_connected_test_client();

        let send_only = conn.open_uni_stream().unwrap();
        assert!(conn.cancel_stream(send_only, 0x10c).unwrap());
        let stream = conn.streams.get(send_only).unwrap();
        assert_eq!(stream.send, Some(SendState::ResetSent));
        assert_eq!(stream.recv, None);

        let abandoned_send_only = conn.open_uni_stream().unwrap();
        assert!(conn.abandon_stream(abandoned_send_only, 0x10d).unwrap());
        let snapshot = conn.inspect_stream_receive(abandoned_send_only).unwrap();
        assert_eq!(snapshot.state, None);
        assert!(!snapshot.notifications_discarded);

        let receive_only = 3;
        conn.streams.accept_stream(receive_only).unwrap();
        assert!(conn.cancel_stream(receive_only, 0x10c).unwrap());
        let stream = conn.streams.get(receive_only).unwrap();
        assert_eq!(stream.send, None);
        assert_eq!(stream.recv, Some(RecvState::ResetRead));

        let finished_send = conn.open_bidi_stream().unwrap();
        conn.streams.get_mut(finished_send).unwrap().send = Some(SendState::DataRecvd);
        assert!(conn.cancel_stream(finished_send, 0x10c).unwrap());
        let stream = conn.streams.get(finished_send).unwrap();
        assert_eq!(stream.send, Some(SendState::DataRecvd));
        assert_eq!(stream.recv, Some(RecvState::ResetRead));

        let peer_reset = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(peer_reset).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(7);
        }
        assert!(!conn.cancel_stream(peer_reset, 0x10c).unwrap());
        assert!(matches!(
            conn.stream_recv(peer_reset, &mut []),
            Err(QuicError::StreamReset(7))
        ));
    }

    #[test]
    fn cancel_stream_reports_cancellation_after_receive_data_is_complete() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(stream_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(8);
            stream.recv_buf.insert(0, (*b"response").into());
        }

        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        assert!(conn.streams.get(stream_id).unwrap().recv_buf.is_empty());

        let mut receive = [0u8; 1];
        assert!(matches!(
            conn.stream_recv(stream_id, &mut receive),
            Err(QuicError::StreamCancelled(0x10c))
        ));
        assert_eq!(
            conn.stream_recv(stream_id, &mut receive).unwrap(),
            (0, false)
        );
    }

    #[test]
    fn cancel_stream_never_re_reports_fin_after_a_completed_body_was_read() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(stream_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(8);
            stream.recv_offset = 8;
        }

        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        assert!(matches!(
            conn.stream_recv(stream_id, &mut []),
            Err(QuicError::StreamCancelled(0x10c))
        ));
        assert_eq!(conn.stream_recv(stream_id, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn abandon_stream_suppresses_a_late_peer_reset_notification() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::DataRecvd);

        assert!(conn.abandon_stream(stream_id, 0x10c).unwrap());
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id,
                application_error_code: 7,
                final_size: 0,
            },
        )
        .unwrap();

        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert_eq!(conn.stream_recv(stream_id, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn abandoned_streams_do_not_exhaust_retired_notification_capacity() {
        let mut conn = make_connected_test_client();
        let stream_count =
            crate::transport::stream_manager::MAX_RETIRED_RECV_NOTIFICATIONS as u64 + 17;
        conn.streams.update_max_bidi_streams(stream_count + 1);

        for _ in 0..stream_count {
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::DataRecvd);
            assert!(conn.abandon_stream(stream_id, 0x10c).unwrap());
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id,
                    application_error_code: 7,
                    final_size: 0,
                },
            )
            .unwrap();
            assert_eq!(conn.streams.gc_closed_streams(), 1);
        }

        assert_eq!(conn.streams.active_count(), 0);
        assert!(conn.open_bidi_stream().is_ok());
    }

    #[test]
    fn cancel_stream_validates_application_error_code_before_mutation() {
        let mut conn = make_connected_test_client();
        let accepted = conn.open_bidi_stream().unwrap();
        assert!(conn.cancel_stream(accepted, packet::MAX_VARINT).unwrap());

        let rejected = conn.open_bidi_stream().unwrap();
        let pending_before = conn.pending_frames.len();
        let error = conn
            .cancel_stream(rejected, packet::MAX_VARINT + 1)
            .unwrap_err();
        assert!(matches!(error, QuicError::InvalidFrame(_)));
        let stream = conn.streams.get(rejected).unwrap();
        assert_eq!(stream.send, Some(SendState::Ready));
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(conn.pending_frames.len(), pending_before);
    }

    #[test]
    fn acknowledged_reset_stream_becomes_collectable() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        let reset_index = conn
            .pending_frames
            .iter()
            .position(|(_, frame)| matches!(frame, Frame::ResetStream { .. }))
            .expect("missing queued RESET_STREAM");
        let reset = conn.pending_frames.remove(reset_index).unwrap().1;

        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(0, vec![reset]);
        conn.loss_detection.on_packet_sent(SentPacket {
            pn: 0,
            space: PacketNumberSpace::ApplicationData,
            time_sent: Instant::now(),
            size: 100,
            ack_eliciting: true,
            ecn_marking: None,
        });
        conn.next_pn[PacketNumberSpace::ApplicationData as usize] = 1;

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Ack(crate::frame::ack::AckFrame {
                largest_acknowledged: 0,
                ack_delay: 0,
                ranges: vec![crate::frame::ack::AckRange { start: 0, end: 0 }],
                ecn: None,
            }),
        )
        .unwrap();

        assert_eq!(
            conn.streams.get(stream_id).unwrap().send,
            Some(SendState::ResetRecvd)
        );
        assert!(conn.is_stream_active(stream_id));
        // The receive side was locally abandoned, but the peer has not yet
        // supplied its final size. Keep the stream until RESET_STREAM arrives.
        assert_eq!(conn.streams.gc_closed_streams(), 0);
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id,
                application_error_code: 0x10c,
                final_size: 4,
            },
        )
        .unwrap();
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.get(stream_id).is_none());
        assert!(!conn.is_stream_active(stream_id));
        assert!(matches!(
            conn.stream_recv(stream_id, &mut []),
            Err(QuicError::StreamReset(0x10c))
        ));
        assert_eq!(conn.stream_recv(stream_id, &mut []).unwrap(), (0, false));
        assert!(!conn.cancel_stream(stream_id, 0x10c).unwrap());

        // Reordered duplicates for the retired local stream are ignored rather
        // than being mistaken for attempts to create a locally initiated stream.
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id,
                offset: 0,
                fin: true,
                data: vec![1, 2, 3, 4],
            }),
        )
        .unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id,
                application_error_code: 0x10c,
                final_size: 4,
            },
        )
        .unwrap();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id,
                application_error_code: 0x10c,
                final_size: 5,
            },
        )
        .unwrap();
    }

    #[test]
    fn retired_local_unidirectional_stream_accepts_reordered_stop_sending() {
        let mut conn = make_test_client();
        let stream_id = conn.open_uni_stream().unwrap();
        conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::DataRecvd);

        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.get(stream_id).is_none());
        assert!(conn.streams.is_retired_send_stream(stream_id));

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::StopSending {
                stream_id,
                application_error_code: 0x10c,
            },
        )
        .unwrap();
    }

    #[test]
    fn retired_receive_streams_ignore_late_stream_and_reset_frames() {
        let mut conn = make_connected_test_client();
        let stream_count =
            crate::transport::stream_manager::MAX_RETIRED_RECV_NOTIFICATIONS as u64 + 17;
        conn.streams.update_max_bidi_streams(stream_count);

        for _ in 0..stream_count {
            let stream_id = conn.open_bidi_stream().unwrap();
            let stream = conn.streams.get_mut(stream_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.final_size = Some(0);
        }

        assert_eq!(conn.streams.gc_closed_streams(), stream_count as usize);
        let retired = 0;
        assert_eq!(conn.streams.active_count(), 0);

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: retired,
                // RFC 9000 section 3.2 permits silently ignoring frames for a
                // closed stream even when their apparent end offset exceeds
                // the remembered final size.
                offset: 7,
                fin: true,
                data: vec![1, 2, 3],
            }),
        )
        .unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: retired,
                application_error_code: 0x10c,
                final_size: 1,
            },
        )
        .unwrap();
    }

    #[test]
    fn cancel_stream_bounds_receive_sides_awaiting_peer_final_size() {
        let mut conn = make_connected_test_client();
        let stream_count = crate::transport::stream_manager::MAX_CANCELLED_RECV_STREAMS as u64 + 1;
        conn.streams.update_max_bidi_streams(stream_count);

        for _ in 0..crate::transport::stream_manager::MAX_CANCELLED_RECV_STREAMS {
            let stream_id = conn.open_bidi_stream().unwrap();
            assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        }

        let rejected = conn.open_bidi_stream().unwrap();
        let error = conn.cancel_stream(rejected, 0x10c).unwrap_err();
        assert!(matches!(
            error,
            QuicError::CancelledReceiveCapacityExhausted { .. }
        ));
        assert_eq!(
            conn.streams.get(rejected).unwrap().recv,
            Some(RecvState::Recv)
        );
    }

    #[test]
    fn abandon_stream_reports_capacity_without_closing_connection() {
        let mut conn = make_connected_test_client();
        let capacity = crate::transport::stream_manager::MAX_CANCELLED_RECV_STREAMS;
        conn.streams.update_max_bidi_streams(capacity as u64 + 1);

        for _ in 0..capacity {
            let stream_id = conn.open_bidi_stream().unwrap();
            assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        }

        let rejected = conn.open_bidi_stream().unwrap();
        let before = conn.pending_frames.len();
        assert!(matches!(
            conn.abandon_stream_receive(rejected, 0x100),
            Err(QuicError::CancelledReceiveCapacityExhausted { .. })
        ));
        assert_eq!(before, conn.pending_frames.len());
        assert!(!conn.stream_send_closed(rejected));
        let error = conn.abandon_stream(rejected, 0x10c).unwrap_err();
        assert!(matches!(
            error,
            QuicError::CancelledReceiveCapacityExhausted { .. }
        ));
        assert_eq!(conn.state(), ConnectionState::Connected);
        assert!(!conn.closing_response_pending);
        assert!(conn.closing_frames.is_empty());
        assert_eq!(
            conn.streams.get(rejected).unwrap().recv,
            Some(RecvState::Recv)
        );
    }

    #[test]
    fn abandon_stream_does_not_restart_an_already_draining_connection() {
        let mut conn = make_connected_test_client();
        let capacity = crate::transport::stream_manager::MAX_CANCELLED_RECV_STREAMS;
        conn.streams.update_max_bidi_streams(capacity as u64 + 1);

        for _ in 0..capacity {
            let stream_id = conn.open_bidi_stream().unwrap();
            assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        }
        let rejected = conn.open_bidi_stream().unwrap();
        let draining_until = Instant::now() + Duration::from_secs(7);
        conn.state = ConnectionState::Draining;
        conn.draining_until = Some(draining_until);
        conn.closing_frames = vec![(
            PacketNumberSpace::ApplicationData,
            Frame::ConnectionClose {
                is_transport: false,
                error_code: 0x100,
                frame_type: None,
                reason: b"peer close".to_vec(),
            },
        )];
        let error = conn.abandon_stream(rejected, 0x10c).unwrap_err();
        assert!(matches!(
            error,
            QuicError::CancelledReceiveCapacityExhausted { .. }
        ));
        assert_eq!(conn.state(), ConnectionState::Draining);
        assert_eq!(conn.draining_until, Some(draining_until));
        assert!(matches!(
            conn.closing_frames.as_slice(),
            [(
                PacketNumberSpace::ApplicationData,
                Frame::ConnectionClose {
                    is_transport: false,
                    error_code: 0x100,
                    reason,
                    ..
                }
            )] if reason == b"peer close"
        ));
    }

    #[test]
    fn cancelling_size_known_streams_does_not_consume_final_size_wait_slots() {
        let mut conn = make_connected_test_client();
        let stream_count =
            crate::transport::stream_manager::MAX_RETIRED_RECV_NOTIFICATIONS as u64 + 17;
        conn.streams.update_max_bidi_streams(stream_count);

        for _ in 0..stream_count {
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::DataRecvd);
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset: 1,
                    fin: true,
                    data: vec![1],
                }),
            )
            .unwrap();
            assert_eq!(
                conn.streams.get(stream_id).unwrap().recv,
                Some(RecvState::SizeKnown)
            );
            assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
            assert_eq!(conn.streams.gc_closed_streams(), 1);
            assert!(matches!(
                conn.stream_recv(stream_id, &mut []),
                Err(QuicError::StreamCancelled(0x10c))
            ));
            assert_eq!(conn.stream_recv(stream_id, &mut []).unwrap(), (0, false));
        }

        assert_eq!(conn.streams.cancelled_recv_streams_awaiting_final_size(), 0);
        assert_eq!(conn.streams.active_count(), 0);
        conn.streams.update_max_bidi_streams(stream_count + 1);
        assert!(conn.open_bidi_stream().is_ok());
    }

    #[test]
    fn cancelled_receive_final_size_wait_slots_are_reusable_after_fin_and_reset() {
        let mut conn = make_connected_test_client();
        let capacity = crate::transport::stream_manager::MAX_CANCELLED_RECV_STREAMS;
        conn.streams.update_max_bidi_streams(capacity as u64 + 2);

        let mut cancelled = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            let stream_id = conn.open_bidi_stream().unwrap();
            assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
            cancelled.push(stream_id);
        }
        assert_eq!(
            conn.streams.cancelled_recv_streams_awaiting_final_size(),
            capacity
        );

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: cancelled[0],
                offset: 0,
                fin: true,
                data: vec![1],
            }),
        )
        .unwrap();
        assert_eq!(
            conn.streams.cancelled_recv_streams_awaiting_final_size(),
            capacity - 1
        );

        let after_fin = conn.open_bidi_stream().unwrap();
        assert!(conn.cancel_stream(after_fin, 0x10c).unwrap());
        assert_eq!(
            conn.streams.cancelled_recv_streams_awaiting_final_size(),
            capacity
        );

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: cancelled[1],
                application_error_code: 0x10c,
                final_size: 0,
            },
        )
        .unwrap();
        assert_eq!(
            conn.streams.cancelled_recv_streams_awaiting_final_size(),
            capacity - 1
        );

        let after_reset = conn.open_bidi_stream().unwrap();
        assert!(conn.cancel_stream(after_reset, 0x10c).unwrap());
        assert_eq!(
            conn.streams.cancelled_recv_streams_awaiting_final_size(),
            capacity
        );
    }

    #[test]
    fn stream_send_rejects_application_data_before_connection_ready() {
        let mut conn = make_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();

        let err = conn.stream_send(stream_id, b"hello", false).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
    }

    #[test]
    fn stream_send_on_receive_only_stream_errors() {
        let mut conn = make_test_client();
        let stream_id = 3; // server-initiated unidirectional
        conn.streams.accept_stream(stream_id).unwrap();

        let err = conn.stream_send(stream_id, b"hello", false).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
    }

    #[test]
    fn stream_recv_on_empty_stream_returns_zero() {
        let mut conn = make_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut buf = [0u8; 64];
        let (n, fin) = conn.stream_recv(stream_id, &mut buf).unwrap();
        assert_eq!(n, 0);
        assert!(!fin);
    }

    #[test]
    fn stream_recv_on_send_only_stream_errors() {
        let mut conn = make_test_client();
        let stream_id = conn.open_uni_stream().unwrap();
        let mut buf = [0u8; 16];

        let err = conn.stream_recv(stream_id, &mut buf).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, ref message)
                if message == &format!("stream {stream_id} is send-only")
        ));

        conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::DataRecvd);
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.is_retired_send_stream(stream_id));

        let err = conn.stream_recv(stream_id, &mut buf).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, ref message)
                if message == &format!("stream {stream_id} is send-only")
        ));
    }

    #[test]
    fn quic_stream_id_accessor() {
        let mut conn = make_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let stream = crate::stream::QuicStream::new(stream_id, &mut conn);
        assert_eq!(stream.stream_id(), stream_id);
    }

    #[test]
    fn connection_state_initial() {
        let conn = make_test_client();
        assert_eq!(conn.state(), ConnectionState::Initial);
        assert!(!conn.is_established());
    }

    #[test]
    fn validate_stream_final_size_rejects_changed_value() {
        let mut stream = make_stream_state();
        stream.final_size = Some(8);

        let err = QuicConnection::validate_stream_final_size(1, &stream, 9).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::FinalSizeError, _)
        ));
    }

    #[test]
    fn validate_stream_final_size_rejects_smaller_than_received() {
        let mut stream = make_stream_state();
        assert_eq!(stream.flow_control.on_data_received(0, 10), Some(10));

        let err = QuicConnection::validate_stream_final_size(1, &stream, 9).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::FinalSizeError, _)
        ));
    }

    #[test]
    fn ack_delay_overflow_does_not_panic() {
        let mut conn = make_test_client();
        conn.next_pn[PacketNumberSpace::Initial as usize] = 1;
        // Set a large exponent that would cause overflow with << on large ack_delay
        conn.peer_ack_delay_exponent = 62;

        let ack = Frame::Ack(crate::frame::ack::AckFrame {
            largest_acknowledged: 0,
            ack_delay: u64::MAX,
            ranges: vec![crate::frame::ack::AckRange { start: 0, end: 0 }],
            ecn: None,
        });

        // Should not panic — checked_shl clamps to u64::MAX
        let result = conn.process_frame(PacketNumberSpace::Initial, ack);
        assert!(result.is_ok());
    }

    #[test]
    fn ack_delay_normal_exponent_scales_correctly() {
        let mut conn = make_test_client();
        conn.next_pn[PacketNumberSpace::Initial as usize] = 1;
        conn.peer_ack_delay_exponent = 3; // default

        let ack = Frame::Ack(crate::frame::ack::AckFrame {
            largest_acknowledged: 0,
            ack_delay: 100, // 100 << 3 = 800 microseconds
            ranges: vec![crate::frame::ack::AckRange { start: 0, end: 0 }],
            ecn: None,
        });

        // Should process without error (no matching sent packets, but no panic)
        let result = conn.process_frame(PacketNumberSpace::Initial, ack);
        assert!(result.is_ok());
    }

    #[test]
    fn peer_ack_delay_follows_packet_space_and_confirmation_rules() {
        let mut conn = make_test_client();
        conn.peer_ack_delay_exponent = 3;
        conn.peer_max_ack_delay = Duration::from_millis(25);

        assert_eq!(
            conn.peer_ack_delay(PacketNumberSpace::Initial, 10_000),
            Duration::ZERO
        );
        assert_eq!(
            conn.peer_ack_delay(PacketNumberSpace::Handshake, 10_000),
            Duration::from_millis(80)
        );
        assert_eq!(
            conn.peer_ack_delay(PacketNumberSpace::ApplicationData, 1_000),
            Duration::from_millis(8)
        );
        assert_eq!(
            conn.peer_ack_delay(PacketNumberSpace::ApplicationData, 10_000),
            Duration::from_millis(80)
        );

        conn.handshake_confirmed = true;
        assert_eq!(
            conn.peer_ack_delay(PacketNumberSpace::ApplicationData, 10_000),
            Duration::from_millis(25)
        );

        conn.peer_ack_delay_exponent = packet::MAX_ACK_DELAY_EXPONENT;
        assert_eq!(
            conn.peer_ack_delay(PacketNumberSpace::Handshake, u64::MAX),
            Duration::from_micros(u64::MAX),
            "ACK-delay decoding must saturate instead of truncating high bits"
        );
    }

    #[test]
    fn ack_of_unsent_packet_is_protocol_violation_without_recovery_mutation() {
        let mut conn = make_test_client();
        conn.next_pn[PacketNumberSpace::Initial as usize] = 3;
        let previous_largest = conn
            .loss_detection
            .largest_acked(PacketNumberSpace::Initial);

        let ack = Frame::Ack(crate::frame::ack::AckFrame {
            largest_acknowledged: 3,
            ack_delay: 0,
            ranges: vec![crate::frame::ack::AckRange { start: 3, end: 3 }],
            ecn: None,
        });

        let err = conn
            .process_frame(PacketNumberSpace::Initial, ack)
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
        assert_eq!(
            conn.loss_detection
                .largest_acked(PacketNumberSpace::Initial),
            previous_largest
        );
    }

    #[test]
    fn acking_fin_packet_waits_for_all_stream_data() {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);

        let sid = conn.open_bidi_stream().unwrap();
        assert_eq!(conn.stream_send(sid, b"hello", false).unwrap(), 5);
        assert_eq!(conn.stream_send(sid, b" world", true).unwrap(), 6);

        let pending: Vec<Frame> = conn
            .pending_frames
            .drain(..)
            .map(|(_, frame)| frame)
            .collect();
        assert_eq!(pending.len(), 2);
        let mut data_frame = None;
        let mut fin_frame = None;
        for frame in pending {
            match frame {
                Frame::Stream(stream_frame) if stream_frame.fin => {
                    fin_frame = Some(Frame::Stream(stream_frame));
                }
                Frame::Stream(stream_frame) => {
                    data_frame = Some(Frame::Stream(stream_frame));
                }
                other => panic!("expected STREAM frame, got {other:?}"),
            }
        }
        let data_frame = data_frame.expect("missing non-FIN stream frame");
        let fin_frame = fin_frame.expect("missing FIN stream frame");

        // Capture `now` immediately before processing to simulate realistic timing:
        // in production, time_sent is recorded when packets are actually transmitted,
        // and ACKs arrive after network RTT - keeping the timing relationship consistent.
        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(0, vec![data_frame]);
        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(1, vec![fin_frame]);

        let now = Instant::now();
        conn.loss_detection.on_packet_sent(SentPacket {
            pn: 0,
            space: PacketNumberSpace::ApplicationData,
            time_sent: now,
            size: 100,
            ack_eliciting: true,
            ecn_marking: None,
        });
        conn.loss_detection.on_packet_sent(SentPacket {
            pn: 1,
            space: PacketNumberSpace::ApplicationData,
            time_sent: now,
            size: 200,
            ack_eliciting: true,
            ecn_marking: None,
        });
        conn.next_pn[PacketNumberSpace::ApplicationData as usize] = 2;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Ack(crate::frame::ack::AckFrame {
                largest_acknowledged: 1,
                ack_delay: 0,
                ranges: vec![crate::frame::ack::AckRange { start: 1, end: 1 }],
                ecn: None,
            }),
        )
        .unwrap();

        assert_eq!(
            conn.streams.get(sid).unwrap().send,
            Some(SendState::DataSent)
        );

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Ack(crate::frame::ack::AckFrame {
                largest_acknowledged: 1,
                ack_delay: 0,
                ranges: vec![crate::frame::ack::AckRange { start: 0, end: 1 }],
                ecn: None,
            }),
        )
        .unwrap();

        assert_eq!(
            conn.streams.get(sid).unwrap().send,
            Some(SendState::DataRecvd)
        );
    }

    #[test]
    fn cumulative_ce_event_is_independent_of_acknowledged_bytes() {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);
        let shared = Arc::new(Mutex::new(RecordingCongestionState::default()));
        conn.congestion = Box::new(RecordingCongestionController::new(shared.clone()));

        let now = Instant::now();
        conn.loss_detection.on_packet_sent(SentPacket {
            pn: 0,
            space: PacketNumberSpace::ApplicationData,
            time_sent: now,
            size: 100,
            ack_eliciting: true,
            ecn_marking: None,
        });
        conn.loss_detection.on_packet_sent(SentPacket {
            pn: 1,
            space: PacketNumberSpace::ApplicationData,
            time_sent: now + Duration::from_millis(1),
            size: 200,
            ack_eliciting: true,
            ecn_marking: Some(UdpEcnCodepoint::Ect0),
        });
        conn.next_pn[PacketNumberSpace::ApplicationData as usize] = 2;
        conn.sent_ecn_counts[PacketNumberSpace::ApplicationData as usize] = EcnCounts {
            ect0: 1,
            ect1: 0,
            ce: 0,
        };

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Ack(crate::frame::ack::AckFrame {
                largest_acknowledged: 1,
                ack_delay: 0,
                ranges: vec![crate::frame::ack::AckRange { start: 0, end: 1 }],
                ecn: Some(EcnCounts {
                    ect0: 0,
                    ect1: 0,
                    ce: 1,
                }),
            }),
        )
        .unwrap();

        let state = shared.lock().unwrap();
        assert_eq!(state.ce_packets, vec![0]);
        assert_eq!(state.acked_packets, vec![100, 200]);
        assert!(state.lost_packets.is_empty());
    }

    #[test]
    fn persistent_congestion_signal_propagates_to_congestion_controller() {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);
        let shared = Arc::new(Mutex::new(RecordingCongestionState::default()));
        conn.congestion = Box::new(RecordingCongestionController::new(shared.clone()));
        conn.loss_detection.rtt.smoothed_rtt = Duration::from_millis(10);
        conn.loss_detection.rtt.latest_rtt = Duration::from_millis(10);
        conn.loss_detection.rtt.rttvar = Duration::ZERO;
        conn.loss_detection.set_max_ack_delay(Duration::ZERO);

        let base = Instant::now() - Duration::from_millis(120);
        for (pn, offset_ms) in [
            (0, 0),
            (1, 20),
            (2, 44),
            (3, 60),
            (4, 80),
            (5, 100),
            (6, 120),
        ] {
            conn.loss_detection.on_packet_sent(SentPacket {
                pn,
                space: PacketNumberSpace::ApplicationData,
                time_sent: base + Duration::from_millis(offset_ms),
                size: 1200,
                ack_eliciting: true,
                ecn_marking: None,
            });
        }
        conn.next_pn[PacketNumberSpace::ApplicationData as usize] = 7;

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Ack(AckFrame {
                largest_acknowledged: 6,
                ack_delay: 0,
                ranges: vec![AckRange { start: 6, end: 6 }],
                ecn: None,
            }),
        )
        .unwrap();

        let state = shared.lock().unwrap();
        assert_eq!(state.persistent_congestion_events, 1);
    }

    #[test]
    fn first_packet_gap_requests_immediate_ack() {
        assert!(!QuicConnection::should_ack_immediately_for_packet(
            false, 0, 0, 1
        ));
        assert!(QuicConnection::should_ack_immediately_for_packet(
            false, 0, 1, 1
        ));
        assert!(QuicConnection::should_ack_immediately_for_packet(
            false, 0, 2, 1
        ));
        assert!(!QuicConnection::should_ack_immediately_for_packet(
            true, 4, 5, 1
        ));
        assert!(QuicConnection::should_ack_immediately_for_packet(
            true, 4, 6, 1
        ));
        assert!(QuicConnection::should_ack_immediately_for_packet(
            true, 4, 3, 1
        ));
        assert!(QuicConnection::should_ack_immediately_for_packet(
            true, 4, 5, 2
        ));
    }

    #[test]
    fn negotiated_idle_timeout_uses_minimum_non_zero_value() {
        assert_eq!(
            QuicConnection::negotiated_idle_timeout(0, 0),
            Duration::ZERO
        );
        assert_eq!(
            QuicConnection::negotiated_idle_timeout(30_000, 10_000),
            Duration::from_millis(10_000)
        );
        assert_eq!(
            QuicConnection::negotiated_idle_timeout(30_000, 0),
            Duration::from_millis(30_000)
        );
        assert_eq!(
            QuicConnection::negotiated_idle_timeout(0, 5_000),
            Duration::from_millis(5_000)
        );
    }

    #[test]
    fn encode_stateless_reset_builds_short_header_packet() {
        let token = [0xabu8; 16];
        let packet = QuicConnection::encode_stateless_reset(token, 1200).unwrap();

        assert_eq!(packet.len(), 1199);
        assert_eq!(packet[0] & 0x80, 0);
        assert_eq!(packet[0] & 0x40, 0x40);
        assert_eq!(&packet[packet.len() - 16..], &token);
    }

    fn client_with_one_delayed_ack() -> QuicConnection {
        let mut conn = make_test_client();
        let app = PacketNumberSpace::ApplicationData;
        let idx = app as usize;
        let keys = crate::crypto::keys::derive_initial_keys(
            &[7; 8],
            true,
            &rustls::crypto::ring::default_provider(),
        )
        .unwrap();
        conn.keys.set_from_quic_keys(app, keys);
        conn.pending_frames.clear();
        conn.recv_pn_ranges[idx].push((0, 0));
        conn.ack_needed[idx] = true;
        conn.ack_eliciting_packets_since_last_ack[idx] = 1;
        conn.last_ack_eliciting_recv[idx] = Some(Instant::now());
        conn
    }

    #[test]
    fn delayed_ack_due_during_maintenance_keeps_its_original_deadline() {
        let mut conn = client_with_one_delayed_ack();
        let idx = PacketNumberSpace::ApplicationData as usize;
        let received = conn.last_ack_eliciting_recv[idx].unwrap();
        conn.local_max_ack_delay = Duration::from_millis(25);
        let due = received + conn.local_max_ack_delay;
        let maintained_at = due - Duration::from_millis(1);
        let now = due + Duration::from_millis(1);

        // The ACK was not eligible at the maintenance cutoff. It needs
        // immediate service now, without even the first 1 ms retry delay.
        assert_eq!(
            conn.recv_deadline_after_maintenance(
                maintained_at,
                now,
                MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
            ),
            Some(due)
        );
    }

    #[test]
    fn timer_due_ack_retries_after_pto_exhausts_flush_slice() {
        let mut conn = client_with_one_delayed_ack();
        let idx = PacketNumberSpace::ApplicationData as usize;
        let start = Instant::now();
        conn.local_max_ack_delay = Duration::from_millis(25);
        conn.last_ack_eliciting_recv[idx] = Some(start - Duration::from_millis(50));
        conn.handshake_pto_start = start - Duration::from_secs(4);
        conn.handle_internal_timers(start).unwrap();
        assert!(conn.pto_probe_pending);

        for millis in [1, 2, 4, 8, 16, 32, 64, 64] {
            let maintained_at = Instant::now();
            let slice = SendDeadline::default().capped(Some(maintained_at));
            let error = conn
                .send_pending_frames_before(slice)
                .unwrap_result()
                .unwrap_err();
            assert!(crate::deadline::is_requested_deadline_timeout(&error));
            assert!(conn.pto_probe_pending);
            assert!(conn.ack_needed[idx]);
            let now = Instant::now();
            assert_eq!(
                conn.recv_deadline_after_maintenance(
                    maintained_at,
                    now,
                    MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
                ),
                Some(now + Duration::from_millis(millis))
            );
        }
    }

    #[test]
    fn delayed_ack_maintenance_does_not_consume_the_first_retry() {
        let mut conn = client_with_one_delayed_ack();
        let idx = PacketNumberSpace::ApplicationData as usize;
        conn.local_max_ack_delay = Duration::from_secs(60);
        // Traffic on other handles repeatedly drives this connection
        // before the first delayed ACK is eligible for transmission.
        for _ in 0..8 {
            conn.send_pending_frames_before(SendDeadline::default())
                .unwrap_result()
                .unwrap();
        }
        assert!(conn.ack_needed[idx]);
        assert_eq!(conn.ack_retry_delay, Duration::ZERO);

        conn.ack_eliciting_packets_since_last_ack[idx] = 2;
        let expired =
            RequestedDeadline::capture(IOTimeout::Duration(Duration::ZERO), Instant::now());
        let error = conn
            .send_pending_frames_before(Some(expired).into())
            .unwrap_result()
            .unwrap_err();
        assert!(crate::deadline::is_requested_deadline_timeout(&error));
        let now = Instant::now();
        assert_eq!(
            conn.recv_deadline_after_maintenance(
                now,
                now,
                MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
            ),
            Some(now + EXPIRED_INTERNAL_DEADLINE_REARM_DELAY)
        );
    }

    #[test]
    fn generate_acks_delays_application_ack_until_timer_or_second_packet() {
        let mut conn = make_test_client();
        let provider = rustls::crypto::ring::default_provider();
        let keys =
            crate::crypto::keys::derive_initial_keys(&[1, 2, 3, 4, 5, 6, 7, 8], true, &provider)
                .unwrap();
        conn.keys
            .set_from_quic_keys(PacketNumberSpace::ApplicationData, keys);
        conn.pending_frames.clear();

        conn.ack_needed[PacketNumberSpace::ApplicationData as usize] = true;
        conn.ack_eliciting_packets_since_last_ack[PacketNumberSpace::ApplicationData as usize] = 1;
        conn.last_ack_eliciting_recv[PacketNumberSpace::ApplicationData as usize] =
            Some(Instant::now());
        conn.recv_pn_ranges[PacketNumberSpace::ApplicationData as usize] = vec![(0, 0)];

        conn.generate_acks();
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::Ack(_))));

        conn.ack_eliciting_packets_since_last_ack[PacketNumberSpace::ApplicationData as usize] = 2;
        conn.generate_acks();
        assert!(conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::Ack(_))));

        conn.pending_frames.clear();
        conn.ack_needed[PacketNumberSpace::ApplicationData as usize] = true;
        conn.ack_eliciting_packets_since_last_ack[PacketNumberSpace::ApplicationData as usize] = 1;
        conn.last_ack_eliciting_recv[PacketNumberSpace::ApplicationData as usize] =
            Some(Instant::now() - conn.local_max_ack_delay - Duration::from_millis(1));
        conn.generate_acks();
        assert!(conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::Ack(_))));
    }

    #[test]
    fn generated_ack_delay_uses_largest_received_packet_time() {
        let mut conn = make_connected_test_client();
        let now = Instant::now();

        conn.ack_needed[PacketNumberSpace::ApplicationData as usize] = true;
        conn.ack_eliciting_packets_since_last_ack[PacketNumberSpace::ApplicationData as usize] = 2;
        conn.last_ack_eliciting_recv[PacketNumberSpace::ApplicationData as usize] =
            Some(now - Duration::from_millis(1));
        conn.largest_recv_pn_time[PacketNumberSpace::ApplicationData as usize] =
            Some(now - Duration::from_millis(20));
        conn.recv_pn_ranges[PacketNumberSpace::ApplicationData as usize] = vec![(7, 9)];

        conn.generate_acks();

        let ack = conn
            .pending_frames
            .iter()
            .find_map(|(_, frame)| match frame {
                Frame::Ack(ack) => Some(ack),
                _ => None,
            })
            .expect("expected generated ACK");
        assert!(
            ack.ack_delay >= 1_000,
            "ack delay should reflect older largest packet arrival"
        );
    }

    #[test]
    fn generate_acks_includes_ecn_counts_when_present() {
        let mut conn = make_connected_test_client();
        let counts = EcnCounts {
            ect0: 3,
            ect1: 1,
            ce: 2,
        };

        conn.ack_needed[PacketNumberSpace::ApplicationData as usize] = true;
        conn.ack_eliciting_packets_since_last_ack[PacketNumberSpace::ApplicationData as usize] = 2;
        conn.last_ack_eliciting_recv[PacketNumberSpace::ApplicationData as usize] =
            Some(Instant::now());
        conn.recv_pn_ranges[PacketNumberSpace::ApplicationData as usize] = vec![(7, 9)];
        conn.recv_ecn_counts[PacketNumberSpace::ApplicationData as usize] = counts;

        conn.generate_acks();

        let ack = conn
            .pending_frames
            .iter()
            .find_map(|(_, frame)| match frame {
                Frame::Ack(ack) => Some(ack),
                _ => None,
            })
            .expect("expected generated ACK");
        assert_eq!(ack.ecn, Some(counts));
    }

    #[test]
    fn data_blocked_hint_requeues_capped_max_data() {
        let mut conn = make_connected_test_client();
        conn.flow_control = ConnectionFlowControl::new(0, 1024);
        conn.pending_frames.clear();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::DataBlocked {
                maximum_data: u64::MAX,
            },
        )
        .unwrap();

        assert!(conn.pending_frames.iter().any(|(_, frame)| {
            matches!(
                frame,
                Frame::MaxData { maximum_data }
                    if *maximum_data == 1024
            )
        }));
    }

    #[test]
    fn stream_data_blocked_hint_requeues_capped_max_stream_data() {
        let mut conn = make_connected_test_client();
        let sid = 1;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams.get_mut(sid).unwrap().flow_control = StreamFlowControl::new(0, 2048);
        conn.pending_frames.clear();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::StreamDataBlocked {
                stream_id: sid,
                maximum_stream_data: u64::MAX,
            },
        )
        .unwrap();

        assert!(conn.pending_frames.iter().any(|(_, frame)| {
            matches!(
                frame,
                Frame::MaxStreamData {
                    stream_id,
                    maximum_stream_data,
                } if *stream_id == sid
                    && *maximum_stream_data == 2048
            )
        }));
    }

    #[test]
    fn stream_data_blocked_does_not_reopen_cancelled_receive_credit() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        assert!(conn.cancel_stream(stream_id, 0x10c).unwrap());
        let recv_max = conn.streams.get(stream_id).unwrap().flow_control.recv_max();
        conn.pending_frames.clear();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::StreamDataBlocked {
                stream_id,
                maximum_stream_data: recv_max,
            },
        )
        .unwrap();

        assert_eq!(
            conn.streams.get(stream_id).unwrap().flow_control.recv_max(),
            recv_max
        );
        assert!(!conn.pending_frames.iter().any(|(_, frame)| {
            matches!(
                frame,
                Frame::MaxStreamData {
                    stream_id: id,
                    ..
                } if *id == stream_id
            )
        }));
    }

    #[test]
    fn streams_blocked_hint_requeues_current_max_streams() {
        let mut conn = make_connected_test_client();
        conn.pending_frames.clear();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::StreamsBlocked {
                bidirectional: true,
                maximum_streams: DEFAULT_INITIAL_MAX_STREAMS_BIDI - 1,
            },
        )
        .unwrap();

        assert!(conn.pending_frames.iter().any(|(_, frame)| {
            matches!(
                frame,
                Frame::MaxStreams {
                    bidirectional: true,
                    maximum_streams,
                } if *maximum_streams == DEFAULT_INITIAL_MAX_STREAMS_BIDI
            )
        }));
    }

    #[test]
    fn application_data_uses_zero_rtt_before_one_rtt_keys() {
        let mut conn = make_test_client();
        enable_zero_rtt(&mut conn);
        conn.pending_frames.clear();

        let stream_id = conn.open_bidi_stream().unwrap();
        let written = conn.stream_send(stream_id, b"early", true).unwrap();
        assert_eq!(written, 5);
        assert!(conn.can_send_early_data());

        let frame = match conn.pending_frames.pop_front() {
            Some((PacketNumberSpace::ApplicationData, frame)) => frame,
            other => panic!("expected pending application frame, got {other:?}"),
        };
        let mut payload = Vec::new();
        frame.encode(&mut payload).unwrap();
        let packet = conn
            .build_packet_to_addr(
                PacketNumberSpace::ApplicationData,
                vec![frame],
                payload,
                conn.peer_addr,
                PacketSendKind::Regular,
                0,
            )
            .unwrap()
            .unwrap();

        match packet::header::parse_header(&packet.bytes, conn.cid_manager.cid_len() as usize)
            .unwrap()
        {
            PacketHeader::Long(h) => assert_eq!(h.packet_type, LongPacketType::ZeroRtt),
            other => panic!("expected 0-RTT long header, got {other:?}"),
        }
    }

    #[test]
    fn retire_connection_id_is_received_but_not_sent_in_zero_rtt() {
        let retirement = Frame::RetireConnectionId { sequence_number: 7 };
        assert!(QuicConnection::frame_allowed_in_packet(
            ReceivedPacketKind::ZeroRtt,
            &retirement
        ));
        assert!(!QuicConnection::frame_allowed_to_send_in_zero_rtt(
            &retirement
        ));

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_test_client();
            enable_zero_rtt(&mut conn);
            conn.pending_frames.clear();
            conn.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::RetireConnectionId { sequence_number: 7 },
            ));

            conn.send_pending_frames().await?;

            assert!(matches!(
                conn.pending_frames.front(),
                Some((
                    PacketNumberSpace::ApplicationData,
                    Frame::RetireConnectionId { sequence_number: 7 }
                ))
            ));
            assert!(conn.sent_frames[PacketNumberSpace::ApplicationData as usize].is_empty());

            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn pto_flush_sends_queued_stream_data_through_a_full_window() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            conn.handshake_confirmed = true;
            conn.path_mtu.next_probe_at = None;
            let space = PacketNumberSpace::ApplicationData;
            let window = conn.congestion.window();
            let sent = Instant::now() - Duration::from_secs(4);
            conn.loss_detection.on_packet_sent(SentPacket {
                pn: 0,
                space,
                time_sent: sent,
                size: window,
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.congestion.on_packet_sent(window, sent);
            conn.next_pn[space as usize] = 1;
            let stream = conn.open_bidi_stream().unwrap();
            conn.stream_send(stream, b"request", true).unwrap();
            conn.handle_internal_timers(Instant::now()).unwrap();
            conn.flush().await.unwrap();
            assert_eq!(conn.next_pn[space as usize], 2);
            assert!(conn.congestion.bytes_in_flight() > window);
            assert!(!conn.has_pending_stream_data(stream));
            assert!(matches!(&conn.sent_frames[space as usize][&1][..],
                [Frame::Stream(f)] if f.data == b"request" && f.fin));
            conn.handle_internal_timers(Instant::now()).unwrap();
            conn.flush().await.unwrap();
            assert_eq!(conn.next_pn[space as usize], 2);
            conn.process_frame(
                space,
                Frame::Ack(AckFrame {
                    largest_acknowledged: 1,
                    ack_delay: 0,
                    ranges: vec![AckRange { start: 0, end: 1 }],
                    ecn: None,
                }),
            )
            .unwrap();
            conn.flush().await.unwrap();
            assert!(!conn.has_pending_stream_data(stream));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn oversized_data_probe_falls_back_to_ping_and_retains_the_queued_range() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            conn.handshake_confirmed = true;
            conn.pending_frames.clear();
            let space = PacketNumberSpace::ApplicationData;
            let sent = Instant::now() - Duration::from_secs(4);
            conn.loss_detection.on_packet_sent(SentPacket {
                pn: 0, space, time_sent: sent, size: 100, ack_eliciting: true, ecn_marking: None
            });
            conn.congestion.on_packet_sent(100, sent);
            conn.next_pn[space as usize] = 1;
            let stream = conn.open_bidi_stream().unwrap();
            let bytes = vec![42; 8192];
            conn.stream_send(stream, &bytes, true).unwrap();
            let (head, ProbeSource::Queued {tail: Some(Frame::Stream(tail)), ..}) = conn.select_probe_frame(space).unwrap() else {
                panic!("large queued range must split");
            };
            let Frame::Stream(head) = head else { panic!("expected STREAM") };
            assert_eq!(tail.offset, head.data.len() as u64);
            assert!(!head.fin && tail.fin);
            conn.handle_internal_timers(Instant::now()).unwrap();
            let rejected = conn.send_pto_probe_with_behavior(SendDeadline::default(), UdpSendBehavior::ReturnError(std::io::Error::other("local socket refusal"))).await.unwrap_err();
            assert!(matches!(rejected, QuicError::Io(_)));
            assert!(conn.pto_probe_pending);
            assert_eq!(conn.loss_detection.pto_count, 0);
            assert!(matches!(&conn.pending_frames[0].1, Frame::Stream(f) if f.data == bytes));
            #[cfg(unix)]
            let raw = libc::EMSGSIZE;
            #[cfg(windows)]
            let raw = windows::Win32::Networking::WinSock::WSAEMSGSIZE.0;
            conn.send_pto_probe_with_behavior(SendDeadline::default(), UdpSendBehavior::SubmissionError(std::io::Error::from_raw_os_error(raw))).await.unwrap();
            assert_eq!(conn.next_pn[space as usize], 4);
            assert_eq!(conn.loss_detection.pto_count, 1);
            assert!(!conn.pto_probe_pending);
            assert!(conn.sent_frames[space as usize].is_empty());
            assert!(matches!(&conn.pending_frames[0].1, Frame::Stream(f) if f.offset == 0 && f.data == bytes && f.fin));
            conn.process_frame(space, single_ack(3, None)).unwrap();
            assert!(conn.has_pending_stream_data(stream));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn tail_loss_probe_repeats_outstanding_data_and_retires_either_copy() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            for (first, delivered) in [(0, true), (1, true), (0, false), (1, false)] {
                let mut conn = make_connected_test_client();
                conn.handshake_confirmed = true;
                conn.path_mtu.next_probe_at = None;
                conn.pending_frames.clear();
                let space = PacketNumberSpace::ApplicationData;
                let stream = conn.open_bidi_stream().unwrap();
                conn.stream_send(stream, b"tail", true).unwrap();
                let (_, frame) = conn.pending_frames.pop_front().unwrap();
                conn.sent_frames[space as usize].insert(0, vec![frame]);
                conn.next_pn[space as usize] = 1;
                let sent = Instant::now() - Duration::from_secs(4);
                conn.loss_detection.on_packet_sent(SentPacket {
                    pn: 0,
                    space,
                    time_sent: sent,
                    size: 100,
                    ack_eliciting: true,
                    ecn_marking: None,
                });
                conn.congestion.on_packet_sent(100, sent);
                conn.handle_internal_timers(Instant::now()).unwrap();
                conn.send_pending_pto_probe(SendDeadline::default())
                    .await
                    .unwrap();
                assert_eq!(conn.loss_detection.pto_count, 1);
                assert!(matches!(&conn.sent_frames[space as usize][&1][..],
                    [Frame::Stream(f)] if f.data == b"tail" && f.fin));
                if delivered {
                    conn.process_frame(space, single_ack(first, None)).unwrap();
                    assert!(conn
                        .take_recovery_frames(space, 1 - first, false)
                        .is_empty());
                } else {
                    assert!(conn.take_recovery_frames(space, first, false).is_empty());
                    assert_eq!(conn.take_recovery_frames(space, 1 - first, false).len(), 1);
                }
                assert!(conn.probe_copies[space as usize].is_empty());
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn client_waiting_for_handshake_progress_probes_the_available_handshake_space() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            for space in [PacketNumberSpace::Initial, PacketNumberSpace::Handshake] {
                let mut conn = make_test_client();
                conn.pending_frames.clear();
                let initial = PacketNumberSpace::Initial;
                let early = PacketNumberSpace::ApplicationData;
                let sent = Instant::now() - Duration::from_secs(4);
                conn.next_pn[initial as usize] = 1;
                conn.loss_detection.on_packet_sent(SentPacket {
                    pn: 0,
                    space: initial,
                    time_sent: Instant::now(),
                    size: 1200,
                    ack_eliciting: true,
                    ecn_marking: None,
                });
                conn.process_frame(
                    initial,
                    Frame::Ack(AckFrame {
                        largest_acknowledged: 0,
                        ack_delay: 0,
                        ranges: vec![AckRange { start: 0, end: 0 }],
                        ecn: None,
                    }),
                )
                .unwrap();
                assert!(!conn.loss_detection.has_unacked(initial));
                if space == PacketNumberSpace::Handshake {
                    enable_handshake_data(&mut conn);
                }
                let (at, armed_space) = conn.pto_timer().unwrap();
                assert_eq!(armed_space, space);
                assert_eq!(at, conn.handshake_pto_start + conn.loss_detection.rtt.pto());
                enable_zero_rtt(&mut conn);
                conn.loss_detection.on_packet_sent(SentPacket {
                    pn: 0,
                    space: early,
                    time_sent: sent,
                    size: 64,
                    ack_eliciting: true,
                    ecn_marking: None,
                });
                assert_eq!(conn.pto_timer(), Some((at, space)));
                let before = conn.next_pn;
                conn.handshake_pto_start = sent;
                conn.handle_internal_timers(Instant::now()).unwrap();
                conn.flush().await.unwrap();
                assert_eq!(conn.next_pn[space as usize], before[space as usize] + 1);
                assert_eq!(conn.next_pn[early as usize], before[early as usize]);
                assert_eq!(conn.loss_detection.pto_count, 1);
                if space == initial {
                    assert!(conn.congestion.bytes_in_flight() >= 1200);
                }
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn pending_data_probe_uses_ping_with_partial_amplification_credit() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            let stream = conn.open_bidi_stream().unwrap();
            conn.pending_frames.clear();
            conn.stream_send(stream, &[3; 900], true).unwrap();
            conn.side = Side::Server;
            conn.handshake_confirmed = true;
            conn.peer_address_validated = false;
            conn.bytes_received = 64;
            conn.bytes_sent = 0;
            conn.store_active_peer_path_state();
            let space = PacketNumberSpace::ApplicationData;
            let sent = Instant::now() - Duration::from_secs(4);
            conn.next_pn[space as usize] = 1;
            conn.loss_detection.on_packet_sent(SentPacket {
                space,
                pn: 0,
                time_sent: sent,
                size: 100,
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.congestion.on_packet_sent(100, sent);
            conn.handle_internal_timers(Instant::now()).unwrap();
            conn.send_pending_pto_probe(SendDeadline::default())
                .await
                .unwrap();
            assert_eq!(conn.loss_detection.pto_count, 1);
            assert!((1..=192).contains(&conn.bytes_sent));
            assert!(conn.sent_frames[space as usize].is_empty());
            assert!(conn.has_pending_stream_data(stream));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn server_pto_preserves_amplification_limit_and_retries_when_credit_arrives() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_test_client();
            conn.pending_frames.clear();
            conn.side = Side::Server;
            conn.peer_address_validated = false;
            conn.bytes_received = 0;
            conn.bytes_sent = 0;
            conn.store_active_peer_path_state();
            let space = PacketNumberSpace::Initial;
            conn.next_pn[space as usize] = 1;
            conn.loss_detection.on_packet_sent(SentPacket {
                pn: 0,
                space,
                time_sent: Instant::now() - Duration::from_secs(4),
                size: 1200,
                ack_eliciting: true,
                ecn_marking: None,
            });
            assert!(conn.pto_timer().is_none());
            conn.record_unvalidated_bytes_received(conn.peer_addr, 1);
            conn.handle_internal_timers(Instant::now()).unwrap();
            conn.flush().await.unwrap();
            assert!(conn.pto_probe_pending);
            assert_eq!(conn.next_pn[space as usize], 1);
            assert_eq!(conn.loss_detection.pto_count, 0);
            assert!(conn
                .next_internal_deadline()
                .is_none_or(|at| at > Instant::now()));
            conn.record_unvalidated_bytes_received(conn.peer_addr, 1200);
            conn.flush().await.unwrap();
            assert!(!conn.pto_probe_pending);
            assert_eq!(conn.next_pn[space as usize], 2);
            assert_eq!(conn.loss_detection.pto_count, 1);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn only_new_ack_progress_after_address_validation_resets_client_pto() {
        let mut conn = make_test_client();
        for space in [PacketNumberSpace::Initial, PacketNumberSpace::Handshake] {
            let now = Instant::now();
            conn.next_pn[space as usize] = 1;
            conn.loss_detection.on_packet_sent(SentPacket {
                pn: 0,
                space,
                time_sent: now,
                size: 128,
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.congestion.on_packet_sent(128, now);
            conn.loss_detection.pto_count = 2;
            let ack = Frame::Ack(crate::frame::ack::AckFrame {
                largest_acknowledged: 0,
                ack_delay: 0,
                ranges: vec![crate::frame::ack::AckRange { start: 0, end: 0 }],
                ecn: None,
            });
            conn.process_frame(space, ack.clone()).unwrap();
            let expected = if space == PacketNumberSpace::Initial {
                2
            } else {
                0
            };
            assert_eq!(conn.loss_detection.pto_count, expected);
            conn.loss_detection.on_pto_timeout();
            conn.process_frame(space, ack).unwrap();
            assert_eq!(conn.loss_detection.pto_count, expected + 1);
        }
        conn.discard_packet_number_space(PacketNumberSpace::Initial);
        assert_eq!(conn.loss_detection.pto_count, 0);
        conn.loss_detection.on_pto_timeout();
        conn.discard_packet_number_space(PacketNumberSpace::Initial);
        assert_eq!(conn.loss_detection.pto_count, 1);
    }

    #[test]
    fn loss_timer_requeues_data_without_another_ack_or_a_pto() {
        let mut conn = make_connected_test_client();
        conn.path_mtu.next_probe_at = None;
        let space = PacketNumberSpace::ApplicationData;
        let sent = Instant::now();
        for pn in 0..2 {
            conn.loss_detection.on_packet_sent(SentPacket {
                pn,
                space,
                time_sent: sent,
                size: 128,
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.congestion.on_packet_sent(128, sent);
        }
        conn.sent_frames[space as usize].insert(0, vec![Frame::MaxData { maximum_data: 2048 }]);
        let ack_time = sent + Duration::from_millis(80);
        let (_, lost) =
            conn.loss_detection
                .on_ack_received(space, 1, Duration::ZERO, &[(1, 1)], ack_time);
        assert!(lost.is_empty());
        let deadline = sent + Duration::from_millis(90);
        assert_eq!(conn.next_internal_deadline(), Some(deadline));
        conn.handle_internal_timers(ack_time).unwrap();
        assert!(conn.pending_frames.is_empty());
        conn.handle_internal_timers(deadline).unwrap();
        assert!(matches!(
            conn.pending_frames.pop_front(),
            Some((
                PacketNumberSpace::ApplicationData,
                Frame::MaxData { maximum_data: 2048 }
            ))
        ));
        assert_eq!(conn.loss_detection.next_loss_timer(), None);
        assert_eq!(conn.loss_detection.pto_count, 0);
        conn.handle_internal_timers(deadline).unwrap();
        assert!(conn.pending_frames.is_empty());
    }

    #[test]
    fn accepted_early_writes_exceeding_final_credit_are_a_protocol_violation() {
        let mut conn = make_test_client();
        enable_zero_rtt(&mut conn);
        let id = conn.open_bidi_stream().unwrap();
        assert_eq!(conn.stream_send(id, b"accepted", true).unwrap(), 8);
        conn.attempted_zero_rtt = true;
        let frame = conn.pending_frames.pop_back().unwrap().1;
        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(7, vec![frame]);
        conn.zero_rtt_in_flight.insert(7);
        enable_application_data(&mut conn);
        let result = conn.install_peer_transport_parameters(
            packet::PeerTransportParameters {
                initial_max_data: 64,
                initial_max_stream_data_bidi_remote: 7,
                initial_max_streams_bidi: 1,
                ..Default::default()
            },
            Some(true),
        );
        assert!(matches!(
            result,
            Err(QuicError::Transport(
                TransportErrorCode::ProtocolViolation,
                _
            ))
        ));
        assert_eq!(conn.state, ConnectionState::Closing);
        assert_eq!(conn.early_data_accepted(), Some(true));
        conn.finalize_client_early_data_state();
        assert!(!conn.has_pending_stream_data(id));
    }

    #[test]
    fn rejected_early_writes_must_fit_final_credit_before_replay() {
        for in_flight in [false, true] {
            // Isolate byte and stream-count limits. Each direction has an
            // exact-fit case and a count-only reduction with byte headroom.
            for (uni, aggregate, stream, slots, allowed) in [
                (false, 7, 8, 1, false),
                (false, 8, 7, 1, false),
                (false, 8, 8, 1, true),
                (false, 64, 64, 0, false),
                (false, 64, 64, 1, true),
                (true, 64, 64, 0, false),
                (true, 64, 64, 1, true),
            ] {
                let mut conn = make_test_client();
                enable_zero_rtt(&mut conn);
                conn.pending_frames.clear();
                let id = if uni {
                    conn.open_uni_stream()
                } else {
                    conn.open_bidi_stream()
                }
                .unwrap();
                assert_eq!(conn.stream_send(id, b"retry-me", true).unwrap(), 8);
                let queued = conn.pending_frames.pop_front().unwrap();
                if in_flight {
                    conn.sent_frames[PacketNumberSpace::ApplicationData as usize]
                        .insert(7, vec![queued.1.clone()]);
                    conn.zero_rtt_in_flight.insert(7);
                    conn.attempted_zero_rtt = true;
                }
                enable_application_data(&mut conn);
                if !in_flight {
                    conn.pending_frames.push_back(queued);
                }
                let result = conn.install_peer_transport_parameters(
                    packet::PeerTransportParameters {
                        initial_max_data: aggregate,
                        initial_max_stream_data_bidi_remote: stream,
                        initial_max_stream_data_uni: stream,
                        initial_max_streams_bidi: if uni { 1 } else { slots },
                        initial_max_streams_uni: if uni { slots } else { 1 },
                        ..Default::default()
                    },
                    Some(false),
                );
                if allowed {
                    result.unwrap();
                } else {
                    assert!(matches!(
                        result,
                        Err(QuicError::Transport(TransportErrorCode::InternalError, _))
                    ));
                    assert_eq!(conn.state, ConnectionState::Closing);
                    assert!(
                        conn.pending_frames.is_empty() && conn.pending_targeted_frames.is_empty()
                    );
                }
                // A later drive cannot resurrect rejected work on a closing connection.
                conn.finalize_client_early_data_state();
                // Re-entering finalization must not duplicate a successful replay.
                conn.finalize_client_early_data_state();
                assert_eq!(conn.has_pending_stream_data(id), allowed);
                if allowed {
                    assert!(matches!(conn.pending_frames.pop_front(),
                        Some((PacketNumberSpace::ApplicationData, Frame::Stream(frame)))
                            if frame.stream_id == id && frame.offset == 0 && frame.fin && frame.data == b"retry-me"
                    ));
                }
                assert!(conn.pending_frames.is_empty());
                assert_eq!(conn.early_data_accepted(), in_flight.then_some(false));
            }
        }
    }

    #[test]
    fn rejected_zero_rtt_frames_are_requeued_for_one_rtt() {
        let mut conn = make_test_client();
        enable_zero_rtt(&mut conn);
        conn.pending_frames.clear();

        let stream_id = conn.open_bidi_stream().unwrap();
        conn.stream_send(stream_id, b"retry-me", true).unwrap();
        let frame = match conn.pending_frames.pop_front() {
            Some((PacketNumberSpace::ApplicationData, frame)) => frame,
            other => panic!("expected pending application frame, got {other:?}"),
        };

        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(7, vec![frame]);
        conn.loss_detection
            .on_packet_sent(crate::recovery::loss_detection::SentPacket {
                pn: 7,
                space: PacketNumberSpace::ApplicationData,
                time_sent: Instant::now(),
                size: 128,
                ack_eliciting: true,
                ecn_marking: Some(UdpEcnCodepoint::Ect0),
            });
        conn.congestion.on_packet_sent(128, Instant::now());
        conn.zero_rtt_in_flight.insert(7);
        conn.attempted_zero_rtt = true;

        // ACK and loss processing in the handshake spaces can both cover
        // packet number 7 before the early-data decision arrives.
        for (space, largest) in [
            (PacketNumberSpace::Initial, 7),
            (PacketNumberSpace::Handshake, 10),
        ] {
            let now = Instant::now();
            conn.loss_detection.on_packet_sent(SentPacket {
                pn: 7,
                space,
                time_sent: now,
                size: 128,
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.congestion.on_packet_sent(128, now);
            if largest > 7 {
                // The later handshake packet was an unpadded ACK on this path.
                conn.loss_detection.record_send_time(space, largest, now);
            }
            conn.next_pn[space as usize] = largest + 1;
            conn.process_frame(
                space,
                Frame::Ack(crate::frame::ack::AckFrame {
                    largest_acknowledged: largest,
                    ack_delay: 0,
                    ranges: vec![crate::frame::ack::AckRange {
                        start: largest,
                        end: largest,
                    }],
                    ecn: None,
                }),
            )
            .unwrap();
            assert!(!conn.loss_detection.has_unacked(space));
            assert!(conn.zero_rtt_in_flight.contains(&7));
        }

        enable_application_data(&mut conn);
        conn.finalize_client_early_data_state();

        assert_eq!(conn.early_data_accepted(), Some(false));
        assert!(conn.zero_rtt_in_flight.is_empty());
        match conn.pending_frames.pop_front() {
            Some((PacketNumberSpace::ApplicationData, Frame::Stream(sf))) => {
                assert_eq!(sf.stream_id, stream_id);
                assert_eq!(sf.data, b"retry-me");
                assert!(sf.fin);
            }
            other => panic!("expected retransmitted STREAM frame, got {other:?}"),
        }
    }

    #[test]
    fn ack_ecn_ce_feedback_reduces_congestion_window() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);
        let initial_window = conn.congestion.window();

        let ack = Frame::Ack(crate::frame::ack::AckFrame {
            largest_acknowledged: packet.pn,
            ack_delay: 0,
            ranges: vec![crate::frame::ack::AckRange {
                start: packet.pn,
                end: packet.pn,
            }],
            ecn: Some(EcnCounts {
                ect0: 0,
                ect1: 0,
                ce: 1,
            }),
        });

        conn.process_frame(PacketNumberSpace::ApplicationData, ack)
            .unwrap();

        assert_eq!(
            conn.peer_ack_ecn_counts[PacketNumberSpace::ApplicationData as usize],
            Some(EcnCounts {
                ect0: 0,
                ect1: 0,
                ce: 1,
            })
        );
        assert!(conn.congestion.window() < initial_window);
    }

    fn single_ack(pn: u64, ecn: Option<EcnCounts>) -> Frame {
        Frame::Ack(AckFrame {
            largest_acknowledged: pn,
            ranges: vec![AckRange { start: pn, end: pn }],
            ack_delay: 0,
            ecn,
        })
    }

    #[test]
    fn delayed_ce_after_mtu_probe_timeout_reduces_the_window_once() {
        let mut conn = make_connected_test_client();
        let probe = arm_path_mtu_probe(&mut conn);
        let window = conn.congestion.window();
        let deadline =
            conn.path_mtu.in_flight_probe.unwrap().sent_at + conn.loss_detection.pto_timeout();
        conn.handle_path_mtu_probe_timeout(deadline + Duration::from_millis(1));
        assert_eq!(conn.congestion.bytes_in_flight(), 0);
        assert_eq!(conn.congestion.window(), window);
        // Evict the exact timestamp as well as the flight entry.
        for pn in probe.pn + 1..=probe.pn + 300 {
            conn.loss_detection
                .record_send_time(probe.space, pn, Instant::now());
        }
        let ack = single_ack(
            probe.pn,
            Some(EcnCounts {
                ce: 1,
                ..Default::default()
            }),
        );
        conn.process_frame(probe.space, ack.clone()).unwrap();
        let reduced = conn.congestion.window();
        assert!(reduced < window);
        conn.process_frame(probe.space, ack).unwrap();
        assert_eq!(conn.congestion.window(), reduced);
        assert_eq!(conn.congestion.bytes_in_flight(), 0);
    }

    #[test]
    fn ce_cannot_exceed_remaining_ect() {
        let mut conn = make_connected_test_client();
        let probe = arm_path_mtu_probe(&mut conn);
        conn.process_frame(
            probe.space,
            single_ack(
                probe.pn,
                Some(EcnCounts {
                    ect0: 1,
                    ce: 1,
                    ect1: 0,
                }),
            ),
        )
        .unwrap();
        assert!(!conn.outbound_ecn_enabled);
    }

    #[test]
    fn lost_mtu_probe_does_not_extend_persistent_congestion() {
        let mut conn = make_connected_test_client();
        let recorder = Arc::new(Mutex::new(RecordingCongestionState::default()));
        conn.congestion = Box::new(RecordingCongestionController::new(recorder.clone()));
        let probe = arm_path_mtu_probe(&mut conn);
        let flight = conn
            .loss_detection
            .remove_sent_packet(probe.space, probe.pn)
            .unwrap();
        let now = flight.time_sent + Duration::from_secs(10);
        let other = SentPacket {
            pn: probe.pn + 1,
            time_sent: now,
            size: 1200,
            ..flight.clone()
        };
        conn.handle_lost_packets(probe.space, &[], &[flight, other], now);
        let observed = recorder.lock().unwrap();
        assert_eq!(observed.lost_packets, vec![1200]);
        assert_eq!(observed.persistent_congestion_events, 0);
    }

    #[test]
    fn pending_pto_survives_pacing_timeout_and_retries_once() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_test_client();
            conn.pending_frames.clear();
            let space = PacketNumberSpace::Initial;
            conn.pending_frames.push_back((
                space,
                Frame::Crypto(frame::crypto::CryptoFrame {
                    offset: 0,
                    data: b"handshake".to_vec(),
                }),
            ));
            conn.handshake_pto_start = Instant::now() - Duration::from_secs(4);
            conn.handle_internal_timers(Instant::now()).unwrap();
            assert!(conn.pto_probe_pending);
            let now = Instant::now();
            conn.next_paced_send_time = Some(now + Duration::from_secs(1));
            let deadline = RequestedDeadline::capture(IOTimeout::Duration(Duration::ZERO), now);
            let err = conn
                .send_pending_pto_probe(Some(deadline).into())
                .await
                .unwrap_err();
            assert!(crate::deadline::is_requested_deadline_timeout(&err));
            assert!(conn.pto_probe_pending);
            assert_eq!(conn.loss_detection.pto_count, 0);
            assert_eq!(conn.congestion.bytes_in_flight(), 0);
            assert!(
                matches!(&conn.pending_frames[0].1, Frame::Crypto(c) if c.data == b"handshake")
            );
            conn.next_paced_send_time = None;
            conn.send_pending_pto_probe(SendDeadline::default())
                .await
                .unwrap();
            assert!(!conn.pto_probe_pending);
            assert_eq!(conn.loss_detection.pto_count, 1);
            assert!(conn.pending_frames.is_empty());
            assert!(conn.sent_frames[space as usize].values().any(
                |frames| matches!(frames.as_slice(), [Frame::Crypto(c)] if c.data == b"handshake")
            ));
            let flight = conn.congestion.bytes_in_flight();
            assert!(flight >= 1200);
            conn.send_pending_pto_probe(SendDeadline::default())
                .await
                .unwrap();
            assert_eq!(conn.congestion.bytes_in_flight(), flight);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn ack_progress_obsoletes_pending_initial_pto() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_test_client();
            let space = PacketNumberSpace::Initial;
            conn.loss_detection.on_packet_sent(SentPacket {
                space,
                pn: 0,
                size: 1200,
                time_sent: Instant::now() - Duration::from_secs(4),
                ack_eliciting: true,
                ecn_marking: None,
            });
            conn.next_pn[space as usize] = 1;
            conn.handle_internal_timers(Instant::now()).unwrap();
            assert!(conn.pto_probe_pending);
            conn.process_frame(space, single_ack(0, None)).unwrap();
            conn.send_pending_pto_probe(SendDeadline::default())
                .await
                .unwrap();
            assert!(!conn.pto_probe_pending);
            assert_eq!(conn.loss_detection.pto_count, 0);
            assert_eq!(conn.next_pn[space as usize], 1);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn server_flush_sends_initial_ack_at_a_full_window() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_test_client();
            conn.side = Side::Server;
            conn.pending_frames.clear();
            conn.peer_address_validated = false;
            conn.record_unvalidated_bytes_received(conn.peer_addr, 1200);
            let space = PacketNumberSpace::Initial;
            let deferred = Frame::Crypto(frame::crypto::CryptoFrame {
                offset: 0,
                data: vec![7; 16],
            });
            conn.pending_frames.push_back((space, deferred));
            conn.ack_needed[space as usize] = true;
            conn.record_recv_pn(space, 0);
            let window = conn.congestion.window();
            conn.congestion.on_packet_sent(window, Instant::now());
            let before = conn.bytes_sent;
            conn.flush().await.unwrap();
            assert_eq!(conn.next_pn[space as usize], 1);
            assert!((1..1200).contains(&(conn.bytes_sent - before)));
            assert_eq!(conn.congestion.bytes_in_flight(), window);
            assert!(!conn.loss_detection.has_unacked(space));
            assert!(conn
                .pending_frames
                .iter()
                .any(|(s, f)| *s == space && matches!(f, Frame::Crypto(_))));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn full_window_sends_due_application_ack_and_keeps_stream_data_queued() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            let space = PacketNumberSpace::ApplicationData;
            let stream = conn.open_bidi_stream().unwrap();
            conn.stream_send(stream, b"pending", true).unwrap();
            conn.record_recv_pn(space, 0);
            conn.ack_needed[space as usize] = true;
            conn.ack_eliciting_packets_since_last_ack[space as usize] = 2;
            let window = conn.congestion.window();
            conn.congestion.on_packet_sent(window, Instant::now());
            let pn = conn.next_pn[space as usize];
            conn.flush().await.unwrap();
            assert_eq!(conn.next_pn[space as usize], pn + 1);
            assert_eq!(conn.congestion.bytes_in_flight(), window);
            assert!(!conn.loss_detection.has_unacked(space));
            assert!(conn.has_pending_stream_data(stream));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn candidate_challenge_delivery_and_loss_leave_active_recovery_untouched() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            for delivered in [false, true] {
                let mut conn = make_connected_test_client();
                let space = PacketNumberSpace::ApplicationData;
                let addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
                let pn = conn.next_pn[space as usize];
                conn.begin_peer_path_validation(addr);
                conn.send_targeted_pending_frames(SendDeadline::default())
                    .await
                    .unwrap();
                assert_eq!(conn.next_pn[space as usize], pn + 1);
                assert_eq!(conn.congestion.bytes_in_flight(), 0);
                assert!(conn.loss_detection.next_pto(true).is_none());
                assert!(conn.next_paced_send_time.is_none());
                if delivered {
                    conn.process_frame(space, single_ack(pn, None)).unwrap();
                }
                // Active-path delivery passes the loss threshold for the candidate.
                let later = pn + 3;
                conn.loss_detection
                    .record_send_time(space, later, Instant::now());
                conn.next_pn[space as usize] = later + 1;
                conn.process_frame(space, single_ack(later, None)).unwrap();
                assert_eq!(conn.congestion.window(), INITIAL_WINDOW);
                assert_eq!(conn.loss_detection.rtt.latest_rtt, Duration::ZERO);
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn cumulative_ecn_feedback_survives_a_missing_ack() {
        let mut conn = make_connected_test_client();
        let space = PacketNumberSpace::ApplicationData;
        // Packet 0 was previously declared lost. Its ACK was lost too, and
        // the peer no longer includes its range in the next ACK.
        conn.next_pn[space as usize] = 1;
        conn.sent_ecn_counts[space as usize].ect0 = 1;
        let packet = arm_path_mtu_probe(&mut conn);
        let counts = EcnCounts {
            ect0: 2,
            ..Default::default()
        };
        conn.process_frame(
            space,
            Frame::Ack(AckFrame {
                largest_acknowledged: packet.pn,
                ranges: vec![AckRange {
                    start: packet.pn,
                    end: packet.pn,
                }],
                ack_delay: 0,
                ecn: Some(counts),
            }),
        )
        .unwrap();
        assert!(conn.outbound_ecn_enabled);
        assert_eq!(conn.peer_ack_ecn_counts[space as usize], Some(counts));
    }

    #[test]
    fn missing_ect_mark_in_ack_counts_disables_ecn() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);
        conn.process_frame(
            packet.space,
            Frame::Ack(AckFrame {
                largest_acknowledged: packet.pn,
                ranges: vec![AckRange {
                    start: packet.pn,
                    end: packet.pn,
                }],
                ack_delay: 0,
                ecn: Some(EcnCounts::default()),
            }),
        )
        .unwrap();
        assert!(!conn.outbound_ecn_enabled);
    }

    #[test]
    fn missing_ack_ecn_feedback_disables_outbound_ecn() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);

        let ack = Frame::Ack(crate::frame::ack::AckFrame {
            largest_acknowledged: packet.pn,
            ack_delay: 0,
            ranges: vec![crate::frame::ack::AckRange {
                start: packet.pn,
                end: packet.pn,
            }],
            ecn: None,
        });

        conn.process_frame(PacketNumberSpace::ApplicationData, ack)
            .unwrap();

        assert!(!conn.outbound_ecn_enabled);
        assert_eq!(
            conn.peer_ack_ecn_counts[PacketNumberSpace::ApplicationData as usize],
            None
        );
    }

    #[test]
    fn local_close_before_one_rtt_uses_transport_close_in_initial_space() {
        let conn = make_test_client();
        let close_frames = conn.local_close_frames(0x42, b"app-close");

        assert_eq!(close_frames.len(), 1);
        match &close_frames[0] {
            (
                PacketNumberSpace::Initial,
                Frame::ConnectionClose {
                    is_transport,
                    error_code,
                    frame_type,
                    reason,
                },
            ) => {
                assert!(*is_transport);
                assert_eq!(*error_code, TransportErrorCode::ApplicationError.to_u64());
                assert_eq!(*frame_type, Some(0));
                assert!(reason.is_empty());
            }
            other => panic!("expected Initial transport close, got {other:?}"),
        }
    }

    #[test]
    fn internal_transport_close_uses_application_space_with_zero_rtt_keys() {
        let mut conn = make_test_client();
        enable_zero_rtt(&mut conn);
        let close = Frame::ConnectionClose {
            is_transport: true,
            error_code: TransportErrorCode::InternalError.to_u64(),
            frame_type: Some(0),
            reason: b"internal".to_vec(),
        };

        let close_frames = conn.close_frames_for_available_keys(close.clone(), close);

        assert!(close_frames.iter().any(|(space, frame)| {
            *space == PacketNumberSpace::Initial
                && matches!(
                    frame,
                    Frame::ConnectionClose {
                        is_transport: true,
                        error_code,
                        ..
                    } if *error_code == TransportErrorCode::InternalError.to_u64()
                )
        }));
        assert!(close_frames.iter().any(|(space, frame)| {
            *space == PacketNumberSpace::ApplicationData
                && matches!(
                    frame,
                    Frame::ConnectionClose {
                        is_transport: true,
                        error_code,
                        ..
                    } if *error_code == TransportErrorCode::InternalError.to_u64()
                )
        }));
    }

    #[test]
    fn fatal_drive_error_preserves_its_transport_code_in_peer_visible_close() {
        let mut conn = make_connected_test_client();
        let error = QuicError::Transport(
            TransportErrorCode::ProtocolViolation,
            "peer sent an invalid packet-space frame".into(),
        );

        conn.terminate_after_fatal_drive_error(&error);

        assert_transport_close(&conn, TransportErrorCode::ProtocolViolation);
    }

    #[test]
    fn local_close_with_one_rtt_keeps_app_close_and_handshake_fallback() {
        let mut conn = make_test_client();
        enable_handshake_data(&mut conn);
        enable_application_data(&mut conn);

        let close_frames = conn.local_close_frames(0x33, b"bye");

        assert!(close_frames.iter().any(|(space, frame)| {
            *space == PacketNumberSpace::Handshake
                && matches!(
                    frame,
                    Frame::ConnectionClose {
                        is_transport: true,
                        error_code,
                        frame_type: Some(0),
                        reason,
                    } if *error_code == TransportErrorCode::ApplicationError.to_u64()
                        && reason.is_empty()
                )
        }));
        assert!(close_frames.iter().any(|(space, frame)| {
            *space == PacketNumberSpace::ApplicationData
                && matches!(
                    frame,
                    Frame::ConnectionClose {
                        is_transport: false,
                        error_code: 0x33,
                        frame_type: None,
                        reason,
                    } if reason == b"bye"
                )
        }));
    }

    #[test]
    fn local_close_bypasses_congestion_window_accounting() {
        let reactor = Reactor::new();

        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let bytes_in_flight = conn.congestion.window();
            conn.congestion
                .on_packet_sent(bytes_in_flight, Instant::now());
            let pn_before = conn.next_pn;

            conn.close(0x44, b"busy").await.map_err(|e| e.to_string())?;

            assert_eq!(conn.state(), ConnectionState::Closing);
            assert!(!conn.closing_response_pending);
            assert!(conn
                .next_pn
                .iter()
                .zip(pn_before.iter())
                .any(|(after, before)| after > before));
            assert_eq!(conn.congestion.bytes_in_flight(), bytes_in_flight);
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn late_pacing_wakeup_credits_elapsed_intervals_but_bounds_the_burst() {
        let previous = Instant::now();
        let sent = previous + Duration::from_millis(50);
        // One packet per millisecond, with two packets of catch-up credit.
        let charge = |deadline, credit| {
            next_pacing_deadline(
                Some(deadline),
                sent,
                1200,
                12_000,
                Duration::from_millis(10),
                credit,
            )
        };
        let first = charge(previous, 2400);
        assert_eq!(first, sent - Duration::from_millis(1));
        let second = charge(first, 2400);
        assert_eq!(second, sent);
        assert_eq!(charge(second, 2400), sent + Duration::from_millis(1));
        assert_eq!(charge(previous, 0), sent + Duration::from_millis(1));
    }

    #[test]
    fn ack_only_datagrams_charge_only_padded_packets_and_release_on_ack() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            let space = PacketNumberSpace::ApplicationData;
            let ack = |pn| {
                Frame::Ack(AckFrame {
                    largest_acknowledged: pn,
                    ranges: vec![AckRange { start: pn, end: pn }],
                    ack_delay: 0,
                    ecn: None,
                })
            };
            for padded in [false, true] {
                let mut frames = vec![ack(0)];
                if padded {
                    frames.push(Frame::Padding);
                }
                let mut payload = Vec::new();
                for frame in &frames {
                    frame.encode(&mut payload).unwrap();
                }
                let pn = conn.next_pn[space as usize];
                let packet = conn
                    .build_packet_to_addr(
                        space,
                        frames,
                        payload,
                        conn.peer_addr,
                        PacketSendKind::Regular,
                        0,
                    )
                    .unwrap()
                    .unwrap();
                let expected_flight = if padded { packet.bytes.len() } else { 0 };
                let later = Instant::now() + Duration::from_secs(10);
                let deadline = if padded {
                    conn.next_paced_send_time = None;
                    None
                } else {
                    conn.next_paced_send_time = Some(later);
                    Some(RequestedDeadline::capture(
                        IOTimeout::Duration(Duration::from_secs(1)),
                        Instant::now(),
                    ))
                };
                conn.send_built_datagram_to_addr(
                    conn.peer_addr,
                    packet.bytes.clone(),
                    vec![packet],
                    deadline.into(),
                )
                .await
                .unwrap();
                if padded {
                    assert!(conn.next_paced_send_time.is_some());
                } else {
                    assert_eq!(conn.next_paced_send_time, Some(later));
                }
                assert_eq!(conn.congestion.bytes_in_flight(), expected_flight);
                assert!(conn.sent_frames[space as usize].is_empty());
                assert!(conn.loss_detection.next_pto(true).is_none());
                conn.process_frame(space, ack(pn)).unwrap();
                assert_eq!(conn.congestion.bytes_in_flight(), 0);
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    fn build_pacing_test_packet(
        conn: &mut QuicConnection,
        peer: SocketAddr,
        space: PacketNumberSpace,
        frame: Frame,
    ) -> BuiltPacket {
        let mut payload = Vec::new();
        frame.encode(&mut payload).unwrap();
        conn.build_packet_to_addr(
            space,
            vec![frame],
            payload,
            peer,
            PacketSendKind::Regular,
            0,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn active_send_limits_overdue_pacing_credit_by_window_and_path_mtu() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = peer.local_addr().unwrap();
            let mut conn = make_connected_test_client();
            conn.peer_addr = addr;
            conn.max_send_udp_payload_size = 1400;
            let rtt = Duration::from_millis(100);
            conn.loss_detection.rtt.smoothed_rtt = rtt;

            for (window, credit) in [(INITIAL_WINDOW, INITIAL_WINDOW / 4), (64_000, 8 * 1400)] {
                let now = Instant::now();
                let growth = window - conn.congestion.window();
                conn.congestion.on_packet_sent(growth, now);
                conn.congestion.on_ack(growth, rtt, now, now);
                assert_eq!(conn.congestion.window(), window);
                let overdue = Some(now - Duration::from_secs(1));
                conn.next_paced_send_time = overdue;
                let packet = build_pacing_test_packet(
                    &mut conn,
                    addr,
                    PacketNumberSpace::ApplicationData,
                    Frame::Ping,
                );
                let len = packet.bytes.len();
                conn.send_built_datagram_to_addr(
                    addr,
                    packet.bytes.clone(),
                    vec![packet],
                    SendDeadline::default(),
                )
                .await
                .unwrap();
                assert_eq!(
                    conn.next_paced_send_time,
                    Some(next_pacing_deadline(
                        overdue,
                        conn.last_send_time,
                        len,
                        window,
                        rtt,
                        credit
                    ))
                );
                assert_eq!(conn.next_validation_send_time, None);
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn validation_send_bypasses_pacing_for_ack_and_has_no_late_credit() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let candidate = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = candidate.local_addr().unwrap();
            let mut conn = make_connected_test_client();
            let space = PacketNumberSpace::ApplicationData;
            let later = Instant::now() + Duration::from_secs(60);
            conn.next_validation_send_time = Some(later);
            let ack = build_pacing_test_packet(&mut conn, addr, space, single_ack(0, None));
            let deadline = RequestedDeadline::capture(
                IOTimeout::Duration(Duration::from_secs(1)),
                Instant::now(),
            );
            conn.send_built_datagram_to_addr(
                addr,
                ack.bytes.clone(),
                vec![ack],
                Some(deadline).into(),
            )
            .await
            .unwrap();
            assert_eq!(conn.next_validation_send_time, Some(later));

            let overdue = Some(Instant::now() - Duration::from_secs(1));
            conn.next_validation_send_time = overdue;
            let probe = build_pacing_test_packet(
                &mut conn,
                addr,
                space,
                Frame::PathChallenge { data: [0; 8] },
            );
            let len = probe.bytes.len();
            conn.send_built_datagram_to_addr(
                addr,
                probe.bytes.clone(),
                vec![probe],
                SendDeadline::default(),
            )
            .await
            .unwrap();
            assert_eq!(
                conn.next_validation_send_time,
                Some(next_pacing_deadline(
                    overdue,
                    conn.last_send_time,
                    len,
                    INITIAL_WINDOW,
                    crate::recovery::loss_detection::INITIAL_RTT,
                    0
                ))
            );
            assert_eq!(conn.next_paced_send_time, None);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn coalesced_ack_and_data_wait_for_and_advance_the_active_pacer() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let addr = peer.local_addr().unwrap();
            let mut conn = make_test_client();
            conn.peer_addr = addr;
            enable_handshake_data(&mut conn);
            enable_application_data(&mut conn);
            let ack = build_pacing_test_packet(
                &mut conn,
                addr,
                PacketNumberSpace::Handshake,
                single_ack(0, None),
            );
            let stream = Frame::Stream(StreamFrame {
                stream_id: conn.open_bidi_stream().unwrap(),
                offset: 0,
                fin: true,
                data: vec![42],
            });
            let data = build_pacing_test_packet(
                &mut conn,
                addr,
                PacketNumberSpace::ApplicationData,
                stream,
            );
            assert!(!ack.congestion_controlled && data.congestion_controlled);
            let mut datagram = ack.bytes.clone();
            datagram.extend_from_slice(&data.bytes);
            let len = datagram.len();
            let due = Instant::now() + Duration::from_millis(25);
            conn.next_paced_send_time = Some(due);
            conn.send_built_datagram_to_addr(
                addr,
                datagram,
                vec![ack, data],
                SendDeadline::default(),
            )
            .await
            .unwrap();
            assert!(conn.last_send_time >= due);
            let window = conn.congestion.window();
            assert_eq!(
                conn.next_paced_send_time,
                Some(next_pacing_deadline(
                    Some(due),
                    conn.last_send_time,
                    len,
                    window,
                    conn.loss_detection.rtt.smoothed_rtt,
                    window / 4
                ))
            );
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn outgoing_datagram_requires_packet_metadata() {
        let mut conn = make_connected_test_client();
        let sent = conn.last_send_time;
        let result = conn
            .send_built_datagram_to_addr(
                conn.peer_addr,
                vec![0],
                Vec::new(),
                SendDeadline::default(),
            )
            .unwrap_result();
        assert!(matches!(result, Err(QuicError::InvalidPacket(_))));
        assert_eq!(conn.last_send_time, sent);
    }

    #[test]
    fn expired_keep_alive_queues_one_ping_while_send_is_blocked() {
        let mut conn = make_connected_test_client();
        conn.pending_frames.clear();
        let now = Instant::now();
        conn.last_send_time = now - conn.idle_timeout / KEEP_ALIVE_FRACTION;
        conn.handle_internal_timers(now).unwrap();
        conn.handle_internal_timers(now).unwrap();
        assert_eq!(conn.pending_frames.len(), 1);
        assert!(matches!(
            conn.pending_frames.front(),
            Some((PacketNumberSpace::ApplicationData, Frame::Ping))
        ));
        assert!(conn.keep_alive_deadline().is_none());
    }

    #[test]
    fn initial_padding_counts_toward_congestion_admission() {
        let mut conn = make_test_client();
        let remaining_window = crate::packet::initial::INITIAL_MIN_DATAGRAM_SIZE - 1;
        let bytes_in_flight = conn.congestion.window() - remaining_window;
        conn.congestion
            .on_packet_sent(bytes_in_flight, Instant::now());

        let frame = Frame::Ping;
        let mut payload = Vec::new();
        frame.encode(&mut payload).unwrap();
        let pn_before = conn.next_pn[PacketNumberSpace::Initial as usize];

        let packet = conn
            .build_packet_to_addr(
                PacketNumberSpace::Initial,
                vec![frame],
                payload,
                conn.peer_addr,
                PacketSendKind::Regular,
                0,
            )
            .unwrap();

        assert!(packet.is_none());
        assert_eq!(conn.next_pn[PacketNumberSpace::Initial as usize], pn_before);
    }

    #[test]
    fn packet_number_exhaustion_closes_before_sending_maximum() {
        for space in [
            PacketNumberSpace::Initial,
            PacketNumberSpace::Handshake,
            PacketNumberSpace::ApplicationData,
        ] {
            let mut conn = make_test_client();
            match space {
                PacketNumberSpace::Initial => {}
                PacketNumberSpace::Handshake => enable_handshake_data(&mut conn),
                PacketNumberSpace::ApplicationData => enable_application_data(&mut conn),
            }
            conn.next_pn[space as usize] = packet::MAX_VARINT;
            conn.pending_frames.push_back((space, Frame::Ping));
            conn.ack_needed = [true; 3];

            let frame = Frame::Ping;
            let mut payload = Vec::new();
            frame.encode(&mut payload).unwrap();
            let error = match conn.build_packet_to_addr(
                space,
                vec![frame],
                payload,
                conn.peer_addr,
                PacketSendKind::Regular,
                0,
            ) {
                Err(error) => error,
                Ok(_) => panic!("packet was built after {space:?} packet-number exhaustion"),
            };

            assert!(matches!(
                error,
                QuicError::ConnectionClosed {
                    error_code: TransportErrorCode::InternalError,
                    ..
                }
            ));
            assert_eq!(conn.state(), ConnectionState::Closed);
            assert_eq!(conn.next_pn[space as usize], packet::MAX_VARINT);
            assert!(conn.pending_frames.is_empty());
            assert!(conn.pending_targeted_frames.is_empty());
            assert!(conn.closing_frames.is_empty());
            assert_eq!(conn.ack_needed, [false; 3]);
        }
    }

    #[test]
    fn abandon_immediately_discards_all_transmission_state() {
        let mut conn = make_connected_test_client();
        conn.pending_frames
            .push_back((PacketNumberSpace::ApplicationData, Frame::Ping));
        conn.pending_targeted_frames.push_back((
            conn.peer_addr,
            PacketNumberSpace::ApplicationData,
            Frame::Ping,
        ));
        conn.closing_frames = conn.local_close_frames(0x10, b"closing");
        conn.closing_response_pending = true;
        conn.ack_needed = [true; 3];
        conn.ack_eliciting_packets_since_last_ack = [1; 3];
        conn.ack_immediate = [true; 3];

        conn.abandon();

        assert_eq!(conn.state(), ConnectionState::Closed);
        assert!(conn.draining_until.is_none());
        assert!(conn.pending_frames.is_empty());
        assert!(conn.pending_targeted_frames.is_empty());
        assert!(conn.closing_frames.is_empty());
        assert!(!conn.closing_response_pending);
        assert_eq!(conn.ack_needed, [false; 3]);
        assert_eq!(conn.ack_eliciting_packets_since_last_ack, [0; 3]);
        assert_eq!(conn.ack_immediate, [false; 3]);
    }

    #[test]
    fn local_close_stays_pending_when_anti_amplification_limited() {
        let reactor = Reactor::new();

        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.side = Side::Server;
            conn.peer_address_validated = false;
            conn.bytes_received = 0;
            conn.bytes_sent = 0;
            conn.store_active_peer_path_state();
            let pn_before = conn.next_pn;

            conn.close(0x45, b"amp").await.map_err(|e| e.to_string())?;

            assert_eq!(conn.state(), ConnectionState::Closing);
            assert!(conn.closing_response_pending);
            assert_eq!(conn.next_pn, pn_before);
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn begin_local_close_enters_closing_and_peer_close_resets_deadline() {
        let mut conn = make_connected_test_client();
        let now = Instant::now();
        let later = now + Duration::from_millis(50);
        let close_frames = conn.local_close_frames(0x11, b"bye");

        conn.begin_local_close(close_frames, now);

        assert_eq!(conn.state(), ConnectionState::Closing);
        let closing_deadline = conn.draining_until.expect("closing deadline");
        conn.enter_draining_at(later);

        assert_eq!(conn.state(), ConnectionState::Draining);
        assert_eq!(
            conn.draining_until,
            Some(later + conn.loss_detection.pto_timeout() * 3)
        );
        assert!(conn.draining_until.expect("draining deadline") > closing_deadline);
    }

    #[test]
    fn draining_state_closes_when_deadline_expires() {
        let mut conn = make_connected_test_client();
        conn.enter_draining();

        let deadline = conn.draining_until.expect("draining deadline");
        conn.handle_internal_timers(deadline - Duration::from_millis(1))
            .unwrap();
        assert_eq!(conn.state(), ConnectionState::Draining);

        assert!(matches!(
            conn.handle_internal_timers(deadline + Duration::from_millis(1)),
            Err(QuicError::ConnectionDraining)
        ));
        assert_eq!(conn.state(), ConnectionState::Closed);
    }

    #[test]
    fn anti_amplification_caps_unvalidated_server_to_three_times_bytes_received() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        conn.peer_address_validated = false;
        conn.bytes_received = 100;
        conn.bytes_sent = 299;
        conn.store_active_peer_path_state();

        assert!(conn.can_send_to_addr(conn.peer_addr, 1));
        assert!(!conn.can_send_to_addr(conn.peer_addr, 2));

        conn.peer_address_validated = true;
        conn.store_active_peer_path_state();
        assert!(conn.can_send_to_addr(conn.peer_addr, 1_000));
    }

    #[test]
    fn anti_amplification_budget_is_tracked_per_path() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        conn.peer_address_validated = false;
        conn.bytes_received = 100;
        conn.bytes_sent = 0;
        conn.store_active_peer_path_state();

        let alt_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        assert!(!conn.can_send_to_addr(alt_addr, 1));

        conn.record_unvalidated_bytes_received(alt_addr, 50);

        assert!(conn.can_send_to_addr(conn.peer_addr, 300));
        assert!(!conn.can_send_to_addr(conn.peer_addr, 301));
        assert!(conn.can_send_to_addr(alt_addr, 150));
        assert!(!conn.can_send_to_addr(alt_addr, 151));
    }

    #[test]
    fn authenticated_datagram_bytes_are_recorded_once() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        conn.peer_address_validated = false;
        conn.bytes_received = 0;
        conn.bytes_sent = 0;
        conn.store_active_peer_path_state();
        let peer_addr = conn.peer_addr;
        let mut recorded = false;

        conn.record_authenticated_datagram_received(peer_addr, 1_200, &mut recorded);
        conn.record_authenticated_datagram_received(peer_addr, 1_200, &mut recorded);

        assert!(recorded);
        assert_eq!(conn.bytes_received, 1_200);
    }

    #[test]
    fn unauthenticated_datagrams_do_not_allocate_peer_path_state() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        let initial_path_count = conn.peer_paths.len();

        for port in 45_000..45_000 + MAX_TRACKED_PEER_PATHS as u16 * 2 {
            let peer_addr = SocketAddr::from(([127, 0, 0, 1], port));
            assert!(conn
                .process_datagram_from_with_ecn(&[0], peer_addr, None, Instant::now())
                .is_err());
        }

        assert_eq!(conn.peer_paths.len(), initial_path_count);
    }

    #[test]
    fn peer_path_state_is_bounded_and_preserves_active_path() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        let active_addr = conn.peer_addr;
        conn.store_active_peer_path_state();

        for port in 46_000..46_000 + MAX_TRACKED_PEER_PATHS as u16 * 3 {
            let peer_addr = SocketAddr::from(([127, 0, 0, 1], port));
            conn.record_unvalidated_bytes_received(peer_addr, 1);
        }

        assert_eq!(conn.peer_paths.len(), MAX_TRACKED_PEER_PATHS);
        assert!(conn.peer_paths.contains_key(&active_addr));
    }

    #[test]
    fn peer_path_eviction_prefers_lowest_unvalidated_unprotected_path() {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);
        conn.side = Side::Server;
        conn.peer_address_validated = true;
        let active_addr = conn.peer_addr;
        conn.store_active_peer_path_state();

        let pending_addr = SocketAddr::from(([127, 0, 0, 1], 46_001));
        conn.begin_peer_path_validation(pending_addr);
        assert_eq!(
            conn.pending_peer_path_validation
                .as_ref()
                .map(|validation| validation.peer_addr),
            Some(pending_addr)
        );

        let validated_addr = SocketAddr::from(([127, 0, 0, 1], 46_002));
        conn.record_unvalidated_bytes_received(validated_addr, 1);
        conn.mark_peer_path_validated(validated_addr);

        let unvalidated_addrs: Vec<_> = (46_010..46_010 + (MAX_TRACKED_PEER_PATHS - 3) as u16)
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .collect();
        for peer_addr in &unvalidated_addrs {
            conn.record_unvalidated_bytes_received(*peer_addr, 1);
        }
        assert_eq!(conn.peer_paths.len(), MAX_TRACKED_PEER_PATHS);

        let evicted_addr = unvalidated_addrs[0];
        let new_addr = SocketAddr::from(([127, 0, 0, 1], 46_100));
        conn.record_unvalidated_bytes_received(new_addr, 1);

        assert_eq!(conn.peer_paths.len(), MAX_TRACKED_PEER_PATHS);
        assert!(conn.peer_paths.contains_key(&active_addr));
        assert!(conn.peer_paths.contains_key(&pending_addr));
        assert!(conn.peer_paths.contains_key(&validated_addr));
        assert!(!conn.peer_paths.contains_key(&evicted_addr));
        assert!(conn.peer_paths.contains_key(&new_addr));
    }

    #[test]
    fn validated_peer_path_eviction_prefers_least_recently_active() {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);
        conn.side = Side::Server;
        conn.peer_address_validated = true;
        let active_addr = conn.peer_addr;
        conn.store_active_peer_path_state();

        let alternate_addrs: Vec<_> = (46_200..46_200 + (MAX_TRACKED_PEER_PATHS - 1) as u16)
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .collect();
        for peer_addr in &alternate_addrs {
            conn.record_unvalidated_bytes_received(*peer_addr, 1);
            conn.mark_peer_path_validated(*peer_addr);
        }
        assert_eq!(conn.peer_paths.len(), MAX_TRACKED_PEER_PATHS);

        let recently_active_addr = alternate_addrs[0];
        let least_recent_addr = alternate_addrs[1];
        conn.record_unvalidated_bytes_sent(recently_active_addr, 1);

        let new_addr = SocketAddr::from(([127, 0, 0, 1], 46_100));
        conn.record_unvalidated_bytes_received(new_addr, 1);

        assert_eq!(conn.peer_paths.len(), MAX_TRACKED_PEER_PATHS);
        assert!(conn.peer_paths.contains_key(&active_addr));
        assert!(conn.peer_paths.contains_key(&recently_active_addr));
        assert!(!conn.peer_paths.contains_key(&least_recent_addr));
        assert!(conn.peer_paths.contains_key(&new_addr));
    }

    #[test]
    fn validating_one_path_does_not_lift_other_paths_budget() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        conn.peer_address_validated = false;
        conn.bytes_received = 0;
        conn.bytes_sent = 0;
        conn.store_active_peer_path_state();

        let alt_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        conn.record_unvalidated_bytes_received(alt_addr, 10);
        conn.mark_peer_path_validated(alt_addr);

        assert!(conn.can_send_to_addr(alt_addr, 10_000));
        assert!(!conn.peer_address_validated);
        assert!(!conn.can_send_to_addr(conn.peer_addr, 1));
    }

    #[test]
    fn non_initial_packet_on_alternate_path_does_not_auto_validate_it() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        conn.state = ConnectionState::Connected;
        conn.peer_address_validated = false;
        conn.bytes_received = 1;
        conn.bytes_sent = 0;
        conn.store_active_peer_path_state();

        let alt_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        conn.record_unvalidated_bytes_received(alt_addr, 50);

        assert!(!conn.should_auto_validate_peer_path(PacketNumberSpace::Handshake, alt_addr));
        assert!(!conn.peer_path_state_for_addr(alt_addr).validated);
        assert!(conn.can_send_to_addr(alt_addr, 150));
        assert!(!conn.can_send_to_addr(alt_addr, 151));
    }

    #[test]
    fn closing_connection_retransmits_close_after_subsequent_datagram() {
        let reactor = Reactor::new();

        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let close_frames = conn.local_close_frames(0x55, b"done");
            let pn_before = conn.next_pn;

            conn.begin_local_close(close_frames, Instant::now());
            conn.feed_datagram_from(b"ignored", conn.peer_addr)
                .map_err(|e| e.to_string())?;
            assert!(conn.closing_response_pending);

            conn.flush().await.map_err(|e| e.to_string())?;

            assert!(!conn.closing_response_pending);
            assert!(conn
                .next_pn
                .iter()
                .zip(pn_before.iter())
                .any(|(after, before)| after > before));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn standalone_poll_releases_stream_slots_before_waiting_for_input() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut conn = make_connected_test_client();
            conn.peer_addr = peer.local_addr().unwrap();
            conn.path_mtu.next_probe_at = Some(Instant::now() + Duration::from_secs(10));
            // Simulate already acknowledged one-byte streams. No pending
            // ACK, byte credit or STREAMS_BLOCKED can cause this flush.
            for i in 0..DEFAULT_INITIAL_MAX_STREAMS_UNI {
                let id = 3 + i * 4;
                conn.process_frame(
                    PacketNumberSpace::ApplicationData,
                    Frame::Stream(crate::frame::stream::StreamFrame {
                        stream_id: id,
                        offset: 0,
                        fin: true,
                        data: vec![1],
                    }),
                )
                .unwrap();
                assert_eq!(conn.stream_recv(id, &mut [0]).unwrap(), (1, true));
            }
            assert!(!conn.has_pending_send_work());
            let timeout = IOTimeout::Duration(Duration::from_millis(100));
            let result = conn.poll_with_timeout(&Some(timeout)).await;
            assert!(
                matches!(result, Err(QuicError::Io(ref e)) if e.kind() == std::io::ErrorKind::TimedOut),
                "{result:?}"
            );
            let expected = 2 * DEFAULT_INITIAL_MAX_STREAMS_UNI;
            assert_eq!(conn.streams.local_max_streams(false), expected);
            // A datagram alone could contain only unrelated connection IDs.
            let sent = &conn.sent_frames[PacketNumberSpace::ApplicationData as usize];
            assert!(sent.values().flatten().any(|frame| matches!(
                frame,
                Frame::MaxStreams {
                    bidirectional: false,
                    maximum_streams,
                } if *maximum_streams == expected
            )));
            assert_eq!(conn.streams.take_max_streams_updates(), (None, None));
            assert!(peer.recv_from(&mut [0; 1500]).unwrap().0 > 0);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn poll_with_timeout_does_not_send_after_queued_datagram_enters_draining() {
        let reactor = Reactor::new();

        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.endpoint_managed = true;

            let token = [0xAB; 16];
            let peer_cid = ConnectionId::from_slice(&[9, 10, 11, 12]);
            conn.cid_manager
                .add_peer_cid(1, peer_cid, token, 0)
                .unwrap();

            let mut datagram = vec![0x40u8];
            datagram.extend_from_slice(&[0u8; 20]);
            datagram.extend_from_slice(&token);
            conn.incoming_datagrams.push_back(datagram);
            conn.pending_frames
                .push_back((PacketNumberSpace::ApplicationData, Frame::Ping));

            let pn_before = conn.next_pn;
            conn.poll_with_timeout(&None)
                .await
                .map_err(|e| e.to_string())?;

            assert_eq!(conn.state(), ConnectionState::Draining);
            assert_eq!(conn.next_pn, pn_before);
            assert!(conn
                .pending_frames
                .iter()
                .any(|(_, frame)| matches!(frame, Frame::Ping)));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn requested_poll_timeout_is_not_swallowed_while_closing() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.state = ConnectionState::Closing;
            conn.draining_until = Some(Instant::now() + Duration::from_secs(1));

            let error = conn
                .poll_with_timeout(&Some(IOTimeout::Duration(Duration::ZERO)))
                .await
                .unwrap_err();

            assert!(crate::deadline::is_requested_deadline_timeout(&error));
            assert_eq!(conn.state(), ConnectionState::Closing);
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn expired_close_send_without_a_caller_deadline_is_terminal() {
        let mut conn = make_connected_test_client();
        let frames = conn.local_close_frames(0x55, b"done");
        conn.begin_local_close(frames.clone(), Instant::now());
        conn.draining_until = Some(Instant::now());
        // Bypass the outer poll/flush expiry checks to exercise the sender.
        let error = conn
            .send_connection_close_frames(&frames, SendDeadline::default())
            .unwrap_result()
            .unwrap_err();
        assert!(matches!(error, QuicError::ConnectionDraining), "{error:?}");
        assert_eq!(conn.state(), ConnectionState::Closed);
        assert!(conn.udp_submission.get().is_none());
    }

    #[test]
    fn paced_first_send_cannot_restart_an_expired_idle_timer() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.set_nonblocking(true).unwrap();
            let addr = peer.local_addr().unwrap();
            let mut conn = make_connected_test_client();
            conn.peer_addr = addr;
            let packet = build_pacing_test_packet(
                &mut conn,
                addr,
                PacketNumberSpace::ApplicationData,
                Frame::Ping,
            );
            assert!(packet.ack_eliciting);
            let start = Instant::now();
            conn.idle_timeout = Duration::from_millis(30);
            conn.record_packet_received(start);
            conn.next_paced_send_time = Some(start + Duration::from_millis(150));
            let result = conn
                .send_built_datagram_to_addr(
                    addr,
                    packet.bytes.clone(),
                    vec![packet],
                    SendDeadline::default(),
                )
                .await;
            assert!(
                matches!(&result, Err(QuicError::ConnectionClosed { reason, .. })
                if reason == "idle timeout"),
                "{result:?}"
            );
            assert_eq!(conn.state(), ConnectionState::Closed);
            assert_eq!(conn.idle_timeout_start, start);
            assert!(conn.udp_submission.get().is_none());
            assert_eq!(conn.successful_datagram_send_generation(), 0);
            assert_eq!(conn.congestion.bytes_in_flight(), 0);
            assert_eq!(
                peer.recv_from(&mut [0; 128]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn committed_send_timeout_at_old_idle_cutoff_preserves_caller_budget() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            for (caller_seconds, first_send) in [
                (None, true),
                (Some(90), true),
                (Some(30), true),
                (Some(90), false),
            ] {
                let mut conn = make_connected_test_client();
                let peer = conn.peer_addr;
                let space = PacketNumberSpace::ApplicationData;
                let packet = build_pacing_test_packet(&mut conn, peer, space, Frame::Ping);
                let size = packet.bytes.len();
                assert!(packet.ack_eliciting);
                let start = Instant::now();
                conn.idle_timeout = Duration::from_secs(30);
                conn.record_packet_received(start);
                let submitted_at = start + conn.idle_timeout / 2;
                conn.sent_ack_eliciting_since_last_recv = !first_send;
                let old_cutoff = conn.idle_deadline().unwrap();
                let caller = caller_seconds.map(|seconds| RequestedDeadline::Relative {
                    started_at: start,
                    duration: Duration::from_secs(seconds),
                });
                let result = conn
                    .send_built_datagram_to_addr_with_behavior(
                        peer,
                        packet.bytes.clone(),
                        vec![packet],
                        DatagramOrigin::Pending,
                        UdpSendBehavior::TimeoutAtCutoff { submitted_at },
                        caller.into(),
                    )
                    .await;
                let submitted = *conn.udp_submission.get().unwrap();
                assert_eq!(submitted, submitted_at);
                assert!(submitted < old_cutoff);
                assert_eq!(conn.successful_datagram_send_generation(), 0);
                if !first_send {
                    assert!(
                        matches!(result, Err(QuicError::ConnectionClosed { reason, .. })
                        if reason == "idle timeout")
                    );
                    continue;
                }
                assert_eq!(conn.state(), ConnectionState::Connected);
                assert_eq!(conn.idle_timeout_start, submitted);
                assert_eq!(conn.congestion.bytes_in_flight(), size);
                if caller_seconds == Some(30) {
                    assert!(matches!(result, Err(QuicError::Io(e))
                        if e.kind() == std::io::ErrorKind::TimedOut));
                } else {
                    result.unwrap();
                }
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn standalone_receive_preserves_idle_expiry_even_on_a_caller_tie() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            for tie in [false, true] {
                let mut conn = make_connected_test_client();
                conn.path_mtu.peer_max_udp_payload_size = conn.max_send_udp_payload_size;
                conn.path_mtu.next_probe_at = None;
                assert!(!conn.has_pending_send_work());
                // Keep the synthetic keepalive deadline beyond the receive
                // window so idle expiry is the only protocol wake.
                let now = Instant::now();
                conn.idle_timeout = Duration::from_millis(30);
                conn.record_packet_received(now);
                let cutoff = conn.idle_deadline().unwrap();
                conn.last_send_time = cutoff;
                assert_eq!(conn.next_internal_deadline(), Some(cutoff));
                let deadline = tie.then_some(IOTimeout::Monotonic {
                    started_at: now,
                    duration: cutoff - now,
                });
                let result = conn.poll_with_timeout(&deadline).await;
                assert!(Instant::now() >= cutoff);
                assert!(
                    matches!(&result, Err(QuicError::ConnectionClosed { reason, .. })
                    if reason == "idle timeout"),
                    "{result:?}"
                );
                assert_eq!(conn.state(), ConnectionState::Closed);
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn pending_close_expires_while_receiving_or_pacing_without_a_late_send() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            for managed in [false, true] {
                let mut conn = make_connected_test_client();
                conn.peer_addr = peer.local_addr().unwrap();
                conn.endpoint_managed = managed;
                conn.begin_local_close(conn.local_close_frames(0x55, b"done"), Instant::now());
                conn.closing_response_pending = true;
                let before = conn.next_pn;
                let now = Instant::now();
                conn.draining_until = Some(now + Duration::from_millis(20));
                if managed {
                    // A managed poll skips receive and goes straight to the pacer.
                    conn.next_paced_send_time = Some(now + Duration::from_secs(2));
                }
                let error = conn
                    .poll_with_timeout(&Some(IOTimeout::Duration(Duration::from_millis(500))))
                    .await
                    .unwrap_err();
                assert!(matches!(error, QuicError::ConnectionDraining), "{error:?}");
                assert_eq!(conn.state(), ConnectionState::Closed);
                assert!(!conn.closing_response_pending);
                assert_eq!(conn.successful_datagram_send_generation(), 0);
                if !managed {
                    assert_eq!(conn.next_pn, before, "built a packet after receive expiry");
                }
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn expired_managed_close_does_not_start_a_pending_retransmission() {
        let mut conn = make_connected_test_client();
        conn.endpoint_managed = true;
        conn.begin_local_close(conn.local_close_frames(0x55, b"done"), Instant::now());
        conn.closing_response_pending = true;
        conn.draining_until = Some(Instant::now());
        let before = conn.next_pn;
        let error = conn
            .poll_with_timeout(&Some(IOTimeout::Duration(Duration::ZERO)))
            .unwrap_result()
            .unwrap_err();
        assert!(matches!(error, QuicError::ConnectionDraining), "{error:?}");
        assert_eq!(conn.state(), ConnectionState::Closed);
        assert_eq!(conn.next_pn, before);
    }

    #[test]
    fn elapsed_close_is_terminal_even_when_the_poll_budget_has_expired() {
        // Model a delayed poll. The connection expired before the caller's
        // budget, and both deadlines have passed by the time we run.
        let now = Instant::now();
        let close_at = now.checked_sub(Duration::from_millis(10)).unwrap_or(now);
        for state in [ConnectionState::Closing, ConnectionState::Draining] {
            for timeout in [
                IOTimeout::Monotonic {
                    started_at: close_at,
                    duration: (now - close_at) / 2,
                },
                IOTimeout::Duration(Duration::ZERO),
            ] {
                let mut conn = make_connected_test_client();
                conn.state = state;
                conn.draining_until = Some(close_at);
                let error = conn
                    .poll_with_timeout(&Some(timeout))
                    .unwrap_result()
                    .unwrap_err();
                assert!(matches!(error, QuicError::ConnectionDraining), "{error:?}");
                assert_eq!(conn.state(), ConnectionState::Closed);
            }
        }
    }

    #[test]
    fn timer_crossed_during_flush_gets_maintenance_before_receive_backoff() {
        let mut conn = make_connected_test_client();
        let start = Instant::now();
        conn.idle_timeout = Duration::from_millis(30);
        conn.idle_timeout_start = start;
        conn.last_send_time = start;
        conn.path_mtu.peer_max_udp_payload_size = conn.max_send_udp_payload_size;
        conn.path_mtu.next_probe_at = Some(start);
        conn.handle_internal_timers(start).unwrap();
        let keep_alive = conn.keep_alive_deadline().unwrap();
        assert!(keep_alive > start);
        // Model a paced send crossing the keep-alive deadline while
        // the path probe is still due from the previous pass.
        let after_flush = keep_alive + Duration::from_millis(1);
        let backoff = Duration::from_millis(64);
        assert_eq!(
            conn.recv_deadline_after_maintenance(start, after_flush, backoff),
            Some(keep_alive)
        );
        conn.handle_internal_timers(after_flush).unwrap();
        assert!(conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::Ping)));
        assert_eq!(
            conn.recv_deadline_after_maintenance(after_flush, after_flush, backoff),
            conn.idle_deadline()
        );
    }

    #[test]
    fn elapsed_close_deadline_finishes_without_parking_for_receive() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        for state in [ConnectionState::Closing, ConnectionState::Draining] {
            let mut conn = make_connected_test_client();
            conn.state = state;
            conn.draining_until = Some(Instant::now());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                std::pin::pin!(conn.poll()).as_mut().poll(&mut cx),
                Poll::Ready(Err(QuicError::ConnectionDraining))
            ));
            assert_eq!(conn.state(), ConnectionState::Closed);
        }
    }

    #[test]
    fn standalone_poll_rearms_a_stale_timer_and_services_queued_input() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut conn = make_connected_test_client();
            conn.peer_addr = peer.local_addr().unwrap();
            // Leave a due probe timer with no larger probe to send.
            conn.path_mtu.peer_max_udp_payload_size = conn.max_send_udp_payload_size;
            let stale = Instant::now();
            conn.path_mtu.next_probe_at = Some(stale);
            assert!(!conn.has_pending_send_work());
            let budget = Some(IOTimeout::monotonic(Duration::from_secs(5)));
            let mut parked = 0;
            for ms in [1, 2, 4] {
                let now = Instant::now();
                assert_eq!(conn.next_internal_deadline(), Some(stale));
                assert_eq!(
                    conn.recv_deadline_after_maintenance(
                        now,
                        now,
                        conn.expired_internal_rearm_delay
                    ),
                    Some(now + Duration::from_millis(ms))
                );
                // A scheduling pause between clock samples can skip the
                // first receive. Only an actual timeout advances the delay.
                while conn.expired_internal_rearm_delay == Duration::from_millis(ms) {
                    let mut poll = std::pin::pin!(conn.poll_with_timeout(&budget));
                    std::future::poll_fn(|cx| {
                        let result = std::future::Future::poll(poll.as_mut(), cx);
                        parked += usize::from(result.is_pending());
                        result
                    })
                    .await
                    .unwrap();
                }
                assert_eq!(
                    conn.expired_internal_rearm_delay,
                    Duration::from_millis(2 * ms)
                );
            }
            assert!(parked > 0, "a stale timer must yield to the reactor");

            // The backoff must neither hide a different timer nor extend
            // a caller's deadline.
            let now = Instant::now();
            conn.idle_timeout_start = now;
            conn.idle_timeout = Duration::from_millis(3);
            conn.last_send_time = now;
            assert_eq!(
                conn.recv_deadline_after_maintenance(now, now, conn.expired_internal_rearm_delay),
                conn.keep_alive_deadline()
            );
            conn.idle_timeout = Duration::from_secs(30);
            // An expired receive must leave queued input for the next poll.
            peer.send_to(&[], conn.socket.local_addr().unwrap())
                .unwrap();
            let error = conn
                .poll_with_timeout(&Some(IOTimeout::Duration(Duration::ZERO)))
                .await
                .unwrap_err();
            assert!(crate::deadline::is_requested_deadline_timeout(&error));

            // A zero-length UDP datagram has no QUIC frames to process.
            // Receiving it with the live budget must still reset the backoff.
            while conn.expired_internal_rearm_delay != EXPIRED_INTERNAL_DEADLINE_REARM_DELAY {
                conn.poll_with_timeout(&budget).await.unwrap();
            }
            assert_eq!(conn.next_internal_deadline(), Some(stale));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn standalone_receive_notices_a_forward_wall_step_while_parked() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            // Offset only the first wall sample. The real sample after
            // the first UDP timeout will be past the caller's deadline.
            let wall = SystemTime::now() - Duration::from_secs(10);
            let now = Instant::now();
            let mut wait = ReceiveWait::new(
                Some(RequestedDeadline::Absolute(wall + Duration::from_secs(5))),
                Some(now + Duration::from_secs(1)),
                now,
                wall,
            );
            assert!(!wait.caller_timeout);
            let error = wait
                .recv(&mut conn.socket, &mut conn.recv_buf)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert!(wait.caller_timeout);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn requested_receive_deadline_wins_ties_but_not_earlier_internal_wakes() {
        let now = Instant::now();
        let requested =
            RequestedDeadline::capture(IOTimeout::Duration(Duration::from_millis(10)), now);
        let armed = |delay| {
            ReceiveWait::new(
                Some(requested),
                Some(now + Duration::from_millis(delay)),
                now,
                SystemTime::now(),
            )
            .caller_timeout
        };
        assert!(armed(10));
        assert!(!armed(5));
    }

    #[test]
    fn first_ack_eliciting_send_restarts_idle_timeout_once() {
        let mut conn = make_connected_test_client();
        conn.idle_timeout = Duration::from_secs(10);

        let recv_time = Instant::now() - Duration::from_secs(8);
        conn.record_packet_received(recv_time);

        let first_send = recv_time + Duration::from_secs(3);
        conn.record_packet_sent(first_send, true);
        assert_eq!(conn.idle_deadline(), Some(first_send + conn.idle_timeout));

        let second_send = first_send + Duration::from_secs(3);
        conn.record_packet_sent(second_send, true);
        assert_eq!(conn.idle_deadline(), Some(first_send + conn.idle_timeout));

        conn.handle_internal_timers(first_send + conn.idle_timeout - Duration::from_millis(1))
            .unwrap();
        assert_eq!(conn.state(), ConnectionState::Connected);

        assert!(matches!(
            conn.handle_internal_timers(first_send + conn.idle_timeout + Duration::from_millis(1)),
            Err(QuicError::ConnectionClosed { .. })
        ));
        assert_eq!(conn.state(), ConnectionState::Closed);
    }

    fn validate_peer_path(conn: &mut QuicConnection, peer: SocketAddr) {
        conn.begin_peer_path_validation(peer);
        let data = conn
            .pending_peer_path_validation
            .as_ref()
            .unwrap()
            .challenge_data;
        conn.process_frame_from(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::PathResponse { data },
            peer,
        )
        .unwrap();
        assert_eq!(conn.peer_addr, peer);
        assert!(conn.pending_peer_path_validation.is_none());
    }

    #[test]
    fn path_mtu_probes_stop_at_the_udp_payload_limit_for_each_destination() {
        let mut conn = make_connected_test_client();
        assert_eq!(conn.path_mtu.search_limit(), 65_507);
        for (addr, limit) in [
            ("[::1]:4433", 65_527),
            ("[::ffff:127.0.0.1]:4433", 65_507),
            ("127.0.0.1:4433", 65_507),
        ] {
            let peer = addr.parse().unwrap();
            assert_eq!(
                make_test_client_for_peer(peer).path_mtu.probe_upper_bound,
                limit
            );
            validate_peer_path(&mut conn, peer);
            assert_eq!(conn.path_mtu.search_limit(), limit);
            conn.max_send_udp_payload_size = limit - 1;
            assert_eq!(conn.next_path_mtu_probe_size(), Some(limit));
            conn.max_send_udp_payload_size = limit;
            assert_eq!(conn.next_path_mtu_probe_size(), None);
        }

        conn.path_mtu.peer_max_udp_payload_size = 1500;
        validate_peer_path(&mut conn, "[::1]:4433".parse().unwrap());
        assert_eq!(conn.path_mtu.search_limit(), 1500);
    }

    #[test]
    fn server_uses_ipv4_probe_limit_for_a_mapped_peer() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let server = make_quic_configs().0;
        let local = packet::LocalTransportParameters::default();
        let tls = rustls::quic::ServerConnection::new(
            Arc::new(server.tls_config),
            rustls::quic::Version::V1,
            packet::encode_transport_parameters(&local).unwrap(),
        )
        .unwrap();
        let dcid = ConnectionId::from_slice(&[1; 8]);
        // Construction only. No IPv6 socket or network traffic is required.
        let conn = QuicConnection::new_server(
            UdpSocket::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap()),
            "[::ffff:127.0.0.1]:4433".parse().unwrap(),
            ConnectionId::from_slice(&[2; 8]),
            ConnectionId::from_slice(&[3; 8]),
            tls,
            &local,
            dcid.as_slice(),
            dcid.clone(),
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(conn.path_mtu.probe_upper_bound, 65_507);
    }

    #[test]
    fn build_path_mtu_probe_packet_hits_requested_size() {
        let mut conn = make_connected_test_client();
        let target_size = conn.next_path_mtu_probe_size().unwrap();

        let packet = conn
            .build_path_mtu_probe_packet(target_size)
            .unwrap()
            .unwrap();

        assert_eq!(packet.space, PacketNumberSpace::ApplicationData);
        assert_eq!(packet.bytes.len(), target_size);
        assert!(packet.bytes.len() > MAX_DATAGRAM_SIZE);
        assert!(matches!(packet.frames.as_slice(), [Frame::Ping]));
    }

    #[test]
    fn path_mtu_probe_ack_increases_send_limit() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);

        let ack = Frame::Ack(crate::frame::ack::AckFrame {
            largest_acknowledged: packet.pn,
            ack_delay: 0,
            ranges: vec![crate::frame::ack::AckRange {
                start: packet.pn,
                end: packet.pn,
            }],
            ecn: None,
        });

        conn.process_frame(PacketNumberSpace::ApplicationData, ack)
            .unwrap();

        assert_eq!(conn.max_send_udp_payload_size, packet.bytes.len());
        assert!(conn.max_send_udp_payload_size > MAX_DATAGRAM_SIZE);
        assert!(conn.path_mtu.in_flight_probe.is_none());
        assert!(conn.path_mtu.next_probe_at.is_some());
    }

    #[test]
    fn path_mtu_probe_timeout_reduces_upper_bound_and_reschedules() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);
        let failed_size = packet.bytes.len();

        let window = conn.congestion.window();
        if let Some(probe) = conn.path_mtu.in_flight_probe.as_mut() {
            probe.sent_at =
                Instant::now() - conn.loss_detection.pto_timeout() - Duration::from_millis(1);
        }

        conn.handle_path_mtu_probe_timeout(Instant::now());

        assert_eq!(conn.congestion.bytes_in_flight(), 0);
        assert_eq!(conn.congestion.window(), window);
        assert!(conn.path_mtu.in_flight_probe.is_none());
        assert_eq!(conn.max_send_udp_payload_size, MAX_DATAGRAM_SIZE);
        assert_eq!(conn.path_mtu.probe_upper_bound, failed_size - 1);
        assert!(conn.path_mtu.next_probe_at.is_some());
        assert!(conn.next_path_mtu_probe_size().unwrap() < failed_size);
    }

    #[test]
    fn ack_detected_mtu_probe_loss_releases_flight_without_reducing_window() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);
        let window = conn.congestion.window();
        let largest = packet.pn + 3;
        conn.loss_detection
            .record_send_time(packet.space, largest, Instant::now());
        conn.next_pn[packet.space as usize] = largest + 1;
        conn.process_frame(
            packet.space,
            Frame::Ack(AckFrame {
                largest_acknowledged: largest,
                ranges: vec![AckRange {
                    start: largest,
                    end: largest,
                }],
                ack_delay: 0,
                ecn: None,
            }),
        )
        .unwrap();
        assert_eq!(conn.congestion.bytes_in_flight(), 0);
        assert_eq!(conn.congestion.window(), window);
        assert!(conn.path_mtu.in_flight_probe.is_none());
        assert_eq!(conn.path_mtu.probe_upper_bound, packet.bytes.len() - 1);
    }

    #[test]
    fn local_path_mtu_probe_failure_reduces_ceiling_without_congestion_loss() {
        let mut conn = make_connected_test_client();
        conn.max_send_udp_payload_size = 5_888;
        conn.path_mtu.probe_upper_bound = 11_776;
        let congestion_window = conn.congestion.window();
        let bytes_in_flight = conn.congestion.bytes_in_flight();

        conn.reduce_path_mtu_probe_ceiling(11_776, Instant::now());

        assert_eq!(conn.max_send_udp_payload_size, 5_888);
        assert_eq!(conn.path_mtu.probe_upper_bound, 11_775);
        assert_eq!(conn.next_path_mtu_probe_size(), Some(8_832));
        assert!(conn.path_mtu.in_flight_probe.is_none());
        assert_eq!(conn.congestion.window(), congestion_window);
        assert_eq!(conn.congestion.bytes_in_flight(), bytes_in_flight);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn oversized_io_error_flows_into_path_mtu_feedback() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let raw_error = libc::EMSGSIZE;
        #[cfg(windows)]
        let raw_error = windows::Win32::Networking::WinSock::WSAEMSGSIZE.0;

        let mut conn = make_connected_test_client();
        conn.max_send_udp_payload_size = 5_888;
        conn.path_mtu.probe_upper_bound = 11_776;
        let congestion_window = conn.congestion.window();
        let bytes_in_flight = conn.congestion.bytes_in_flight();

        conn.handle_path_mtu_probe_send_result(
            11_776,
            Err(QuicError::Io(std::io::Error::from_raw_os_error(raw_error))),
        )
        .unwrap();

        assert_eq!(conn.path_mtu.probe_upper_bound, 11_775);
        assert!(conn.path_mtu.next_probe_at.is_some());
        assert!(conn.path_mtu.in_flight_probe.is_none());
        assert_eq!(conn.congestion.window(), congestion_window);
        assert_eq!(conn.congestion.bytes_in_flight(), bytes_in_flight);
    }

    #[test]
    fn path_specific_send_ceiling_resets_after_validated_migration() {
        let mut conn = make_connected_test_client();
        conn.max_send_udp_payload_size = 5_888;
        conn.path_mtu.probe_upper_bound = 11_776;
        conn.reduce_path_mtu_probe_ceiling(11_776, Instant::now());

        validate_peer_path(&mut conn, "[::1]:4433".parse().unwrap());

        assert_eq!(conn.max_send_udp_payload_size, MAX_DATAGRAM_SIZE);
        assert_eq!(conn.path_mtu.probe_upper_bound, MAX_LOCAL_UDP_PAYLOAD_SIZE);
        assert!(conn.path_mtu.next_probe_at.is_some());
    }

    #[test]
    fn failed_datagram_send_requeues_every_frame() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let local_cid = conn.cid_manager.issue_new_cid()?;
            assert_eq!(conn.cid_manager.take_unadvertised_local_cids().len(), 1);

            conn.cid_manager.add_peer_cid(
                1,
                ConnectionId::from_slice(&[9, 10, 11, 12]),
                [0x55; 16],
                1,
            )?;
            assert_eq!(conn.cid_manager.take_peer_cids_to_retire(), vec![0]);

            let packet = BuiltPacket {
                space: PacketNumberSpace::ApplicationData,
                pn: 0,
                frames: vec![
                    Frame::Ack(AckFrame {
                        largest_acknowledged: 0,
                        ack_delay: 0,
                        ranges: vec![AckRange { start: 0, end: 0 }],
                        ecn: None,
                    }),
                    Frame::NewConnectionId {
                        sequence_number: local_cid.sequence_number,
                        retire_prior_to: 0,
                        connection_id: local_cid.cid.as_slice().to_vec(),
                        stateless_reset_token: local_cid.stateless_reset_token.unwrap(),
                    },
                    Frame::RetireConnectionId { sequence_number: 0 },
                    Frame::HandshakeDone,
                    Frame::NewToken {
                        token: b"retry-token".to_vec(),
                    },
                    Frame::Stream(StreamFrame {
                        stream_id: 0,
                        offset: 0,
                        fin: false,
                        data: b"stream-data".to_vec(),
                    }),
                    Frame::ConnectionClose {
                        is_transport: true,
                        error_code: TransportErrorCode::InternalError.to_u64(),
                        frame_type: Some(0),
                        reason: b"dedicated-close-state".to_vec(),
                    },
                ],
                bytes: vec![0],
                ack_eliciting: true,
                track_retransmission: true,
                congestion_controlled: true,
                app_kind: Some(ApplicationPacketKind::OneRtt),
            };
            let crypto_packet = BuiltPacket {
                space: PacketNumberSpace::Handshake,
                pn: 0,
                frames: vec![Frame::Crypto(CryptoFrame {
                    offset: 0,
                    data: b"crypto-data".to_vec(),
                })],
                bytes: vec![0],
                ack_eliciting: true,
                track_retransmission: true,
                congestion_controlled: true,
                app_kind: None,
            };

            let error = conn
                .send_built_datagram_to_addr_with_behavior(
                    conn.peer_addr,
                    vec![0],
                    vec![crypto_packet, packet],
                    DatagramOrigin::Pending,
                    UdpSendBehavior::ReturnError(std::io::Error::other("injected send failure")),
                    SendDeadline::default(),
                )
                .await
                .unwrap_err();
            assert!(matches!(error, QuicError::Io(_)));
            assert!(conn.cid_manager.take_unadvertised_local_cids().is_empty());
            assert!(conn.cid_manager.take_peer_cids_to_retire().is_empty());
            assert!(conn.ack_needed[PacketNumberSpace::ApplicationData as usize]);
            assert!(conn.ack_immediate[PacketNumberSpace::ApplicationData as usize]);
            assert_eq!(conn.pending_frames.len(), 6);
            assert!(matches!(
                conn.pending_frames.front(),
                Some((PacketNumberSpace::Handshake, Frame::Crypto(frame)))
                    if frame.data == b"crypto-data"
            ));
            assert!(matches!(
                conn.pending_frames.get(1),
                Some((
                    PacketNumberSpace::ApplicationData,
                    Frame::NewConnectionId { .. }
                ))
            ));
            assert!(matches!(
                conn.pending_frames.get(2),
                Some((
                    PacketNumberSpace::ApplicationData,
                    Frame::RetireConnectionId { sequence_number: 0 }
                ))
            ));
            assert!(matches!(
                conn.pending_frames.get(3),
                Some((PacketNumberSpace::ApplicationData, Frame::HandshakeDone))
            ));
            assert!(matches!(
                conn.pending_frames.get(4),
                Some((PacketNumberSpace::ApplicationData, Frame::NewToken { .. }))
            ));
            assert!(matches!(
                conn.pending_frames.get(5),
                Some((PacketNumberSpace::ApplicationData, Frame::Stream(frame)))
                    if frame.data == b"stream-data"
            ));

            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn packet_assembly_encode_error_restores_cid_frames() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let local_cid = conn.cid_manager.issue_new_cid()?;
            conn.cid_manager.add_peer_cid(
                1,
                ConnectionId::from_slice(&[9, 10, 11, 12]),
                [0x66; 16],
                1,
            )?;

            conn.pending_frames.push_front((
                PacketNumberSpace::ApplicationData,
                Frame::MaxData {
                    maximum_data: packet::MAX_VARINT + 1,
                },
            ));

            let error = conn.send_pending_frames().await.unwrap_err();
            assert!(matches!(error, QuicError::InvalidFrame(_)));
            assert!(conn.cid_manager.take_unadvertised_local_cids().is_empty());
            assert!(conn.cid_manager.take_peer_cids_to_retire().is_empty());
            assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::MaxData { maximum_data } if *maximum_data == packet::MAX_VARINT + 1
            )));
            assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::NewConnectionId {
                    sequence_number,
                    ..
                } if *sequence_number == local_cid.sequence_number
            )));
            assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::RetireConnectionId { sequence_number: 0 }
            )));

            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn unsplittable_data_frame_is_deferred_instead_of_dropped() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.peer_transport_parameters_applied = false;
            conn.max_send_udp_payload_size = PACKET_OVERHEAD + 16 + 2;
            conn.pending_frames
                .push_back((PacketNumberSpace::ApplicationData, Frame::Ping));
            conn.pending_frames.push_back((
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id: 0,
                    offset: 0,
                    fin: false,
                    data: b"preserve-me".to_vec(),
                }),
            ));

            conn.send_pending_frames().await?;

            assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::Stream(stream) if stream.data == b"preserve-me"
            )));

            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn mid_flush_error_restores_orphaned_packet_and_remaining_frames() {
        let mut conn = make_connected_test_client();
        let space = PacketNumberSpace::ApplicationData;
        let orphaned_packet = BuiltPacket {
            space,
            pn: 0,
            frames: vec![
                Frame::Ack(AckFrame {
                    largest_acknowledged: 0,
                    ack_delay: 0,
                    ranges: vec![AckRange { start: 0, end: 0 }],
                    ecn: None,
                }),
                Frame::HandshakeDone,
            ],
            bytes: vec![0],
            ack_eliciting: true,
            track_retransmission: true,
            congestion_controlled: true,
            app_kind: Some(ApplicationPacketKind::OneRtt),
        };
        let mut remaining_frames = VecDeque::from([
            Frame::NewToken {
                token: b"retry-token".to_vec(),
            },
            Frame::Ping,
            Frame::ConnectionClose {
                is_transport: true,
                error_code: TransportErrorCode::InternalError.to_u64(),
                frame_type: Some(0),
                reason: b"dedicated-close-state".to_vec(),
            },
        ]);

        conn.restore_locally_unsent_frames(space, Some(orphaned_packet), &mut remaining_frames);

        assert!(remaining_frames.is_empty());
        assert!(conn.ack_needed[space as usize]);
        assert!(conn.ack_immediate[space as usize]);
        assert_eq!(conn.pending_frames.len(), 3);
        assert!(matches!(
            conn.pending_frames.front(),
            Some((PacketNumberSpace::ApplicationData, Frame::HandshakeDone))
        ));
        assert!(matches!(
            conn.pending_frames.get(1),
            Some((PacketNumberSpace::ApplicationData, Frame::NewToken { .. }))
        ));
        assert!(matches!(
            conn.pending_frames.get(2),
            Some((PacketNumberSpace::ApplicationData, Frame::Ping))
        ));
    }

    #[test]
    fn failed_targeted_datagram_preserves_retry_address() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let target_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
            let response = Frame::PathResponse { data: [0x5a; 8] };
            let packet = BuiltPacket {
                space: PacketNumberSpace::ApplicationData,
                pn: 0,
                frames: vec![response],
                bytes: vec![0],
                ack_eliciting: true,
                track_retransmission: false,
                congestion_controlled: true,
                app_kind: Some(ApplicationPacketKind::OneRtt),
            };

            let error = conn
                .send_built_datagram_to_addr_with_behavior(
                    target_addr,
                    vec![0],
                    vec![packet],
                    DatagramOrigin::Targeted(0),
                    UdpSendBehavior::ReturnError(std::io::Error::other(
                        "injected targeted send failure",
                    )),
                    SendDeadline::default(),
                )
                .await
                .unwrap_err();

            assert!(matches!(error, QuicError::Io(_)));
            assert!(conn.pending_frames.is_empty());
            assert!(matches!(
                conn.pending_targeted_frames.front(),
                Some((
                    addr,
                    PacketNumberSpace::ApplicationData,
                    Frame::PathResponse { data }
                )) if *addr == target_addr && *data == [0x5a; 8]
            ));

            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn targeted_packet_number_exhaustion_does_not_restore_cleared_work() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let target_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
            conn.next_pn[PacketNumberSpace::ApplicationData as usize] = packet::MAX_VARINT;
            conn.pending_targeted_frames.push_back((
                target_addr,
                PacketNumberSpace::ApplicationData,
                Frame::PathResponse { data: [0x5a; 8] },
            ));

            let error = conn
                .send_targeted_pending_frames(SendDeadline::default())
                .await
                .unwrap_err();

            assert!(matches!(error, QuicError::ConnectionClosed { .. }));
            assert_eq!(conn.state(), ConnectionState::Closed);
            assert!(conn.pending_frames.is_empty());
            assert!(conn.pending_targeted_frames.is_empty());

            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn socket_boundary_rejection_is_non_fatal_and_congestion_clean() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let raw_error = libc::EMSGSIZE;
        #[cfg(windows)]
        let raw_error = windows::Win32::Networking::WinSock::WSAEMSGSIZE.0;

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.max_send_udp_payload_size = 5_888;
            conn.path_mtu.probe_upper_bound = 11_776;
            conn.path_mtu.next_probe_at = None;
            let rejected_probe_size = conn.next_path_mtu_probe_size().unwrap();
            assert_eq!(rejected_probe_size, 11_776);
            let congestion_window = conn.congestion.window();
            let bytes_in_flight = conn.congestion.bytes_in_flight();
            let had_unacked_packets = conn
                .loss_detection
                .has_unacked(PacketNumberSpace::ApplicationData);

            conn.send_path_mtu_probe_with_behavior(
                UdpSendBehavior::ReturnError(std::io::Error::from_raw_os_error(raw_error)),
                SendDeadline::default(),
            )
            .await
            .map_err(|error| error.to_string())?;

            assert_eq!(conn.state(), ConnectionState::Connected);
            assert!(conn.path_mtu.in_flight_probe.is_none());
            assert_eq!(conn.max_send_udp_payload_size, 5_888);
            assert_eq!(conn.path_mtu.probe_upper_bound, rejected_probe_size - 1);
            assert!(conn.path_mtu.next_probe_at.is_some());
            assert_eq!(conn.congestion.window(), congestion_window);
            assert_eq!(conn.congestion.bytes_in_flight(), bytes_in_flight);
            assert_eq!(
                conn.loss_detection
                    .has_unacked(PacketNumberSpace::ApplicationData),
                had_unacked_packets
            );

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn smaller_peer_limit_abandons_in_flight_path_mtu_probe_without_loss() {
        let mut conn = make_connected_test_client();
        let packet = arm_path_mtu_probe(&mut conn);
        let initial_window = conn.congestion.window();
        let initial_upper_bound = conn.path_mtu.probe_upper_bound;

        let params = packet::PeerTransportParameters {
            max_idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
            max_udp_payload_size: MAX_DATAGRAM_SIZE as u64,
            initial_max_data: DEFAULT_INITIAL_MAX_DATA,
            initial_max_stream_data_bidi_local: DEFAULT_INITIAL_MAX_STREAM_DATA,
            initial_max_stream_data_bidi_remote: DEFAULT_INITIAL_MAX_STREAM_DATA,
            initial_max_stream_data_uni: DEFAULT_INITIAL_MAX_STREAM_DATA,
            initial_max_streams_bidi: DEFAULT_INITIAL_MAX_STREAMS_BIDI,
            initial_max_streams_uni: DEFAULT_INITIAL_MAX_STREAMS_UNI,
            ack_delay_exponent: DEFAULT_ACK_DELAY_EXPONENT,
            max_ack_delay_ms: packet::DEFAULT_MAX_ACK_DELAY_MS,
            active_connection_id_limit: DEFAULT_ACTIVE_CONNECTION_ID_LIMIT,
            ..Default::default()
        };

        conn.apply_peer_transport_parameter_values(&params);

        assert!(conn.path_mtu.in_flight_probe.is_none());
        assert_eq!(conn.congestion.window(), initial_window);
        assert_eq!(conn.path_mtu.probe_upper_bound, initial_upper_bound);
        assert!(!conn
            .loss_detection
            .has_unacked(PacketNumberSpace::ApplicationData));
        assert!(
            !conn.sent_frames[PacketNumberSpace::ApplicationData as usize].contains_key(&packet.pn)
        );
    }

    #[test]
    fn remembered_resumption_parameters_only_apply_zero_rtt_send_limits() {
        let mut conn = make_test_client();
        let cache: PeerTransportParameterCache = Arc::new(Mutex::new(HashMap::new()));
        let cache_key = "localhost:h3".to_string();
        let params = packet::PeerTransportParameters {
            max_idle_timeout_ms: 1,
            max_udp_payload_size: MAX_LOCAL_UDP_PAYLOAD_SIZE as u64,
            initial_max_data: 1234,
            initial_max_stream_data_bidi_local: 111,
            initial_max_stream_data_bidi_remote: 222,
            initial_max_stream_data_uni: 333,
            initial_max_streams_bidi: 1,
            initial_max_streams_uni: 0,
            ack_delay_exponent: 5,
            max_ack_delay_ms: 99,
            active_connection_id_limit: 9,
            stateless_reset_token: Some([0xabu8; 16]),
            ..Default::default()
        };
        cache
            .lock()
            .unwrap()
            .insert(cache_key.clone(), params.clone());

        let token_cache: ClientTokenCache = Arc::new(Mutex::new(HashMap::new()));
        conn.configure_client_resumption_state(cache_key, cache, token_cache);

        assert_eq!(conn.flow_control.send_window(), 1234);
        assert!(conn.open_bidi_stream().is_ok());
        assert!(matches!(
            conn.open_bidi_stream(),
            Err(QuicError::Transport(
                TransportErrorCode::StreamLimitError,
                _
            ))
        ));
        assert_eq!(
            conn.idle_timeout,
            Duration::from_millis(DEFAULT_IDLE_TIMEOUT_MS)
        );
        assert_eq!(conn.peer_ack_delay_exponent, DEFAULT_ACK_DELAY_EXPONENT);
        assert_eq!(
            conn.peer_max_ack_delay,
            Duration::from_millis(packet::DEFAULT_MAX_ACK_DELAY_MS)
        );
        assert_eq!(conn.path_mtu.peer_max_udp_payload_size, MAX_DATAGRAM_SIZE);
        assert_eq!(
            conn.peer_active_connection_id_limit,
            DEFAULT_ACTIVE_CONNECTION_ID_LIMIT
        );
        assert!(!conn.peer_transport_parameters_applied);
    }

    #[test]
    fn configure_client_resumption_state_loads_and_consumes_cached_new_token() {
        let mut conn = make_test_client();
        let cache: PeerTransportParameterCache = Arc::new(Mutex::new(HashMap::new()));
        let token_cache: ClientTokenCache = Arc::new(Mutex::new(HashMap::new()));
        let cache_key = "localhost:h3".to_string();
        let token = vec![0xde, 0xad, 0xbe, 0xef];
        token_cache
            .lock()
            .unwrap()
            .insert(cache_key.clone(), token.clone());

        conn.configure_client_resumption_state(cache_key.clone(), cache, token_cache.clone());

        assert_eq!(conn.retry_token, token);
        assert!(!token_cache.lock().unwrap().contains_key(&cache_key));
    }

    #[test]
    fn validate_peer_transport_parameters_accepts_expected_server_cids() {
        let original_dcid = ConnectionId::from_slice(&[0x10, 0x20]);
        let peer_initial_source_connection_id = ConnectionId::from_slice(&[0x44, 0x55]);
        let retry_source_connection_id = ConnectionId::from_slice(&[0x66, 0x77]);

        let params = packet::PeerTransportParameters {
            original_destination_connection_id: Some(original_dcid.clone()),
            initial_source_connection_id: Some(ConnectionId::from_slice(&[0x44, 0x55])),
            retry_source_connection_id: Some(ConnectionId::from_slice(&[0x66, 0x77])),
            ..Default::default()
        };

        assert!(
            QuicConnection::validate_peer_transport_parameters_for_state(
                Side::Client,
                &original_dcid,
                Some(&peer_initial_source_connection_id),
                Some(&retry_source_connection_id),
                &params,
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_peer_transport_parameters_rejects_large_ack_delay_exponent() {
        let original_dcid = ConnectionId::from_slice(&[0x10, 0x20]);
        let peer_initial_source_connection_id = ConnectionId::from_slice(&[0x44, 0x55]);

        let params = packet::PeerTransportParameters {
            original_destination_connection_id: Some(original_dcid.clone()),
            initial_source_connection_id: Some(peer_initial_source_connection_id.clone()),
            ack_delay_exponent: packet::MAX_ACK_DELAY_EXPONENT + 1,
            ..Default::default()
        };

        let err = QuicConnection::validate_peer_transport_parameters_for_state(
            Side::Client,
            &original_dcid,
            Some(&peer_initial_source_connection_id),
            None,
            &params,
        )
        .unwrap_err();

        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::TransportParameterError, _)
        ));
    }

    #[test]
    fn validate_peer_transport_parameters_rejects_stream_counts_above_limit() {
        let original_dcid = ConnectionId::from_slice(&[0x10, 0x20]);
        let peer_initial_source_connection_id = ConnectionId::from_slice(&[0x44, 0x55]);

        for (initial_max_streams_bidi, initial_max_streams_uni) in
            [(MAX_STREAMS_LIMIT + 1, 0), (0, MAX_STREAMS_LIMIT + 1)]
        {
            let params = packet::PeerTransportParameters {
                original_destination_connection_id: Some(original_dcid.clone()),
                initial_source_connection_id: Some(peer_initial_source_connection_id.clone()),
                initial_max_streams_bidi,
                initial_max_streams_uni,
                ..Default::default()
            };

            let err = QuicConnection::validate_peer_transport_parameters_for_state(
                Side::Client,
                &original_dcid,
                Some(&peer_initial_source_connection_id),
                None,
                &params,
            )
            .unwrap_err();

            assert!(matches!(
                err,
                QuicError::Transport(TransportErrorCode::TransportParameterError, _)
            ));
        }
    }

    #[test]
    fn validate_peer_transport_parameters_accepts_stream_count_limit() {
        let original_dcid = ConnectionId::from_slice(&[0x10, 0x20]);
        let peer_initial_source_connection_id = ConnectionId::from_slice(&[0x44, 0x55]);
        let params = packet::PeerTransportParameters {
            original_destination_connection_id: Some(original_dcid.clone()),
            initial_source_connection_id: Some(peer_initial_source_connection_id.clone()),
            initial_max_streams_bidi: MAX_STREAMS_LIMIT,
            initial_max_streams_uni: MAX_STREAMS_LIMIT,
            ..Default::default()
        };

        assert!(
            QuicConnection::validate_peer_transport_parameters_for_state(
                Side::Client,
                &original_dcid,
                Some(&peer_initial_source_connection_id),
                None,
                &params,
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_peer_transport_parameters_rejects_missing_initial_source_cid() {
        let original_dcid = ConnectionId::from_slice(&[0x10, 0x20]);
        let peer_initial_source_connection_id = ConnectionId::from_slice(&[0x44, 0x55]);

        let params = packet::PeerTransportParameters {
            original_destination_connection_id: Some(original_dcid.clone()),
            ..Default::default()
        };

        let err = QuicConnection::validate_peer_transport_parameters_for_state(
            Side::Client,
            &original_dcid,
            Some(&peer_initial_source_connection_id),
            None,
            &params,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::TransportParameterError, _)
        ));
    }

    #[test]
    fn begin_peer_path_validation_queues_path_challenge() {
        let mut conn = make_test_client();
        conn.state = ConnectionState::Connected;
        let new_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();

        conn.begin_peer_path_validation(new_addr);

        let validation = conn.pending_peer_path_validation.clone().unwrap();
        assert_eq!(validation.peer_addr, new_addr);
        assert_eq!(validation.kind, PathValidationKind::ObservedPeerMigration);
        assert_eq!(conn.pending_targeted_frames.len(), 1);
        match conn.pending_targeted_frames.front() {
            Some((addr, PacketNumberSpace::ApplicationData, Frame::PathChallenge { data })) => {
                assert_eq!(*addr, new_addr);
                assert_eq!(*data, validation.challenge_data);
            }
            other => panic!("expected queued PATH_CHALLENGE, got {other:?}"),
        }
    }

    #[test]
    fn unanswered_candidate_challenge_expires_after_an_uncertain_send() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            conn.side = Side::Server;
            let active = conn.peer_addr;
            let candidate = "127.0.0.1:4444".parse().unwrap();
            conn.record_unvalidated_bytes_received(candidate, 1200);
            conn.begin_peer_path_validation(candidate);
            let validation = conn.pending_peer_path_validation.clone().unwrap();
            let (_, space, frame) = conn.pending_targeted_frames.pop_front().unwrap();
            let mut payload = Vec::new();
            frame.encode(&mut payload).unwrap();
            let packet = conn
                .build_packet_to_addr(
                    space,
                    vec![frame],
                    payload,
                    candidate,
                    PacketSendKind::UntrackedFrames,
                    0,
                )
                .unwrap()
                .unwrap();
            let size = packet.bytes.len();
            let err = conn
                .send_built_datagram_to_addr_with_behavior(
                    candidate,
                    packet.bytes.clone(),
                    vec![packet],
                    DatagramOrigin::Targeted(0),
                    UdpSendBehavior::SubmissionError(std::io::ErrorKind::TimedOut.into()),
                    SendDeadline::default(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, QuicError::Io(ref e) if e.kind() == std::io::ErrorKind::TimedOut)
            );
            assert!(conn.pending_targeted_frames.is_empty());
            assert_eq!(conn.peer_path_state_for_addr(candidate).bytes_sent, size);
            assert!(conn
                .next_internal_deadline()
                .is_some_and(|at| at <= validation.expires_at));
            conn.handle_internal_timers(validation.expires_at - Duration::from_millis(1))
                .unwrap();
            assert!(conn.pending_peer_path_validation.is_some());
            conn.handle_internal_timers(validation.expires_at).unwrap();
            assert!(conn.pending_peer_path_validation.is_none());
            conn.process_path_response(candidate, validation.challenge_data);
            assert_eq!(conn.peer_addr, active);
            assert_eq!(conn.peer_path_state_for_addr(candidate).bytes_sent, size);
            conn.begin_peer_path_validation(candidate);
            let again = conn.pending_peer_path_validation.clone().unwrap();
            assert_eq!(conn.pending_targeted_frames.len(), 1);
            // A queued, unsent challenge also expires; unrelated response work survives.
            conn.queue_targeted_frame(candidate, space, Frame::PathResponse { data: [1; 8] });
            conn.handle_internal_timers(again.expires_at).unwrap();
            assert!(conn.pending_peer_path_validation.is_none());
            assert_eq!(conn.pending_targeted_frames.len(), 1);
            assert!(matches!(
                conn.pending_targeted_frames[0].2,
                Frame::PathResponse { .. }
            ));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn public_flush_skips_expired_challenges_and_preserves_candidate_credit() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver.set_nonblocking(true).unwrap();
            let addr = receiver.local_addr().unwrap();
            let mut conn = make_connected_test_client();
            conn.side = Side::Server;
            conn.record_unvalidated_bytes_received(addr, 1200);
            for budget in [Duration::ZERO, Duration::from_millis(10)] {
                conn.begin_peer_path_validation(addr);
                let now = Instant::now();
                conn.pending_peer_path_validation
                    .as_mut()
                    .unwrap()
                    .expires_at = now + budget;
                conn.next_validation_send_time = Some(now + Duration::from_secs(10));
                if budget.is_zero() {
                    conn.flush().await.unwrap();
                } else {
                    conn.flush_with_timeout(&Some(IOTimeout::Duration(Duration::from_secs(1))))
                        .await
                        .unwrap();
                }
                assert!(conn.pending_peer_path_validation.is_none());
                assert!(conn.pending_targeted_frames.is_empty());
                assert_eq!(conn.peer_path_state_for_addr(addr).bytes_sent, 0);
                assert_eq!(
                    receiver.recv_from(&mut [0; 128]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn disable_active_migration_blocks_observed_peer_path_validation() {
        let mut conn = make_connected_test_client();
        let new_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        let params = packet::PeerTransportParameters {
            disable_active_migration: true,
            ..Default::default()
        };

        conn.apply_peer_transport_parameter_values(&params);
        conn.begin_peer_path_validation(new_addr);

        assert!(conn.pending_peer_path_validation.is_none());
        assert!(conn.pending_targeted_frames.is_empty());
    }

    #[test]
    fn preferred_address_queues_validation_even_when_active_migration_is_disabled() {
        let mut conn = make_connected_test_client();
        let preferred_addr: SocketAddr = "127.0.0.1:5444".parse().unwrap();
        let preferred_cid = [0x90, 0x91, 0x92, 0x93];
        let preferred_token = [0x55; 16];
        let params = packet::PeerTransportParameters {
            disable_active_migration: true,
            preferred_address: Some(build_preferred_address_bytes(
                preferred_addr,
                &preferred_cid,
                preferred_token,
            )),
            ..Default::default()
        };

        conn.apply_peer_transport_parameter_values(&params);

        let validation = conn
            .pending_peer_path_validation
            .clone()
            .expect("preferred-address validation");
        assert_eq!(validation.peer_addr, preferred_addr);
        assert!(matches!(
            validation.kind,
            PathValidationKind::PreferredAddress(_)
        ));
        match conn.pending_targeted_frames.front() {
            Some((addr, PacketNumberSpace::ApplicationData, Frame::PathChallenge { data })) => {
                assert_eq!(*addr, preferred_addr);
                assert_eq!(*data, validation.challenge_data);
            }
            other => panic!("expected preferred-address PATH_CHALLENGE, got {other:?}"),
        }

        let frame = Frame::PathChallenge {
            data: validation.challenge_data,
        };
        let mut payload = Vec::new();
        frame.encode(&mut payload).unwrap();
        let packet = conn
            .build_packet_to_addr(
                PacketNumberSpace::ApplicationData,
                vec![frame],
                payload,
                preferred_addr,
                PacketSendKind::UntrackedFrames,
                0,
            )
            .unwrap()
            .unwrap();
        let header =
            crate::packet::header::parse_header(&packet.bytes, preferred_cid.len()).unwrap();
        match header {
            PacketHeader::Short(short) => {
                assert_eq!(short.dcid.as_slice(), preferred_cid);
            }
            other => panic!("expected short header, got {other:?}"),
        }
        conn.handle_internal_timers(validation.expires_at).unwrap();
        assert!(conn.pending_peer_path_validation.is_none());
        assert!(conn.peer_preferred_address.is_none());
        assert!(conn.pending_targeted_frames.is_empty());
        assert_ne!(conn.peer_addr, preferred_addr);
    }

    #[test]
    fn matching_path_response_updates_active_peer_addr() {
        let mut conn = make_test_client();
        conn.state = ConnectionState::Connected;
        let new_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();

        conn.begin_peer_path_validation(new_addr);
        let challenge_data = conn
            .pending_peer_path_validation
            .as_ref()
            .unwrap()
            .challenge_data;

        conn.process_frame_from(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::PathResponse {
                data: challenge_data,
            },
            new_addr,
        )
        .unwrap();

        assert_eq!(conn.peer_addr, new_addr);
        assert!(conn.pending_peer_path_validation.is_none());
    }

    #[test]
    fn successful_path_validation_rotates_peer_cid_and_resets_recovery_state() {
        let mut conn = make_connected_test_client();
        let old_addr = conn.peer_addr;
        let new_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        let old_peer_cid = conn.cid_manager.active_peer_cid().clone();
        let replacement_peer_cid = ConnectionId::from_slice(&[0x99, 0x98, 0x97, 0x96]);
        conn.cid_manager
            .add_peer_cid(1, replacement_peer_cid.clone(), [0xaa; 16], 0)
            .unwrap();

        let sent_at = Instant::now() - Duration::from_millis(5);
        conn.loss_detection.on_packet_sent(SentPacket {
            pn: 7,
            space: PacketNumberSpace::ApplicationData,
            time_sent: sent_at,
            size: 1200,
            ack_eliciting: true,
            ecn_marking: None,
        });
        conn.sent_frames[PacketNumberSpace::ApplicationData as usize].insert(
            7,
            vec![Frame::MaxData {
                maximum_data: DEFAULT_INITIAL_MAX_DATA + 1,
            }],
        );
        conn.congestion.on_packet_sent(1200, sent_at);
        conn.congestion
            .on_loss(1200, sent_at, sent_at + Duration::from_millis(1));
        assert!(conn.congestion.window() < INITIAL_WINDOW);

        conn.begin_peer_path_validation(new_addr);
        let challenge_data = conn
            .pending_peer_path_validation
            .as_ref()
            .unwrap()
            .challenge_data;

        conn.process_frame_from(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::PathResponse {
                data: challenge_data,
            },
            new_addr,
        )
        .unwrap();

        assert_eq!(conn.peer_addr, new_addr);
        assert_ne!(conn.peer_addr, old_addr);
        assert_eq!(
            conn.cid_manager.active_peer_cid().as_slice(),
            replacement_peer_cid.as_slice()
        );
        assert_ne!(
            conn.cid_manager.active_peer_cid().as_slice(),
            old_peer_cid.as_slice()
        );
        assert_eq!(conn.congestion.window(), INITIAL_WINDOW);
        assert_eq!(conn.congestion.bytes_in_flight(), 0);
        assert!(!conn
            .loss_detection
            .has_unacked(PacketNumberSpace::ApplicationData));
        assert!(conn.pending_frames.iter().any(|(space, frame)| *space
            == PacketNumberSpace::ApplicationData
            && matches!(frame, Frame::MaxData { .. })));
    }

    #[test]
    fn mismatched_path_response_keeps_old_peer_addr() {
        let mut conn = make_test_client();
        conn.state = ConnectionState::Connected;
        let old_addr = conn.peer_addr;
        let new_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();

        conn.begin_peer_path_validation(new_addr);
        conn.process_frame_from(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::PathResponse { data: [0u8; 8] },
            new_addr,
        )
        .unwrap();

        assert_eq!(conn.peer_addr, old_addr);
        assert!(conn.pending_peer_path_validation.is_some());
    }

    #[test]
    fn preferred_address_path_response_switches_peer_cid_and_token() {
        let mut conn = make_connected_test_client();
        let preferred_addr: SocketAddr = "127.0.0.1:5444".parse().unwrap();
        let preferred_cid = [0xa0, 0xa1, 0xa2, 0xa3];
        let preferred_token = [0x77; 16];
        let params = packet::PeerTransportParameters {
            preferred_address: Some(build_preferred_address_bytes(
                preferred_addr,
                &preferred_cid,
                preferred_token,
            )),
            ..Default::default()
        };

        conn.apply_peer_transport_parameter_values(&params);
        let challenge_data = conn
            .pending_peer_path_validation
            .clone()
            .unwrap()
            .challenge_data;

        conn.process_frame_from(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::PathResponse {
                data: challenge_data,
            },
            preferred_addr,
        )
        .unwrap();

        assert_eq!(conn.peer_addr, preferred_addr);
        assert_eq!(conn.cid_manager.active_peer_cid().as_slice(), preferred_cid);
        assert!(conn
            .cid_manager
            .is_peer_stateless_reset_token(&preferred_token));
        assert!(conn.peer_preferred_address.is_none());
        assert!(conn.pending_peer_path_validation.is_none());
    }

    #[test]
    fn preferred_address_validation_waits_for_existing_migration_probe() {
        let mut conn = make_connected_test_client();
        let migration_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        let preferred_addr: SocketAddr = "127.0.0.1:5444".parse().unwrap();
        let preferred_cid = [0xa0, 0xa1, 0xa2, 0xa3];
        let preferred_token = [0x77; 16];

        conn.begin_peer_path_validation(migration_addr);
        let observed_validation = conn.pending_peer_path_validation.clone().unwrap();

        conn.apply_peer_transport_parameter_values(&packet::PeerTransportParameters {
            preferred_address: Some(build_preferred_address_bytes(
                preferred_addr,
                &preferred_cid,
                preferred_token,
            )),
            ..Default::default()
        });

        let in_flight = conn.pending_peer_path_validation.clone().unwrap();
        assert_eq!(in_flight.peer_addr, migration_addr);
        assert_eq!(in_flight.challenge_data, observed_validation.challenge_data);
        assert!(matches!(
            in_flight.kind,
            PathValidationKind::ObservedPeerMigration
        ));

        conn.process_frame_from(
            PacketNumberSpace::ApplicationData,
            ReceivedPacketKind::OneRtt,
            Frame::PathResponse {
                data: observed_validation.challenge_data,
            },
            migration_addr,
        )
        .unwrap();

        assert_eq!(conn.peer_addr, migration_addr);
        let preferred_validation = conn.pending_peer_path_validation.clone().unwrap();
        assert_eq!(preferred_validation.peer_addr, preferred_addr);
        assert!(matches!(
            preferred_validation.kind,
            PathValidationKind::PreferredAddress(_)
        ));
    }

    #[test]
    fn initiate_key_update_rotates_local_phase_while_preserving_old_read_phase() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_quic_configs();
        let observed = Arc::new(Mutex::new((false, false, false)));
        let addr_slot: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

        let server_slot = Arc::clone(&addr_slot);
        let server = reactor.spawn_with_result(async move {
            let mut listener = QuicListener::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|e| e.to_string())?;
            *server_slot.lock().unwrap() = Some(listener.local_addr().map_err(|e| e.to_string())?);
            let _conn = listener.accept().await.map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        });

        let client_slot = Arc::clone(&addr_slot);
        let client_observed = Arc::clone(&observed);
        let client = reactor.spawn_with_result(async move {
            let deadline = Instant::now() + Duration::from_secs(1);
            let addr = loop {
                if let Some(addr) = *client_slot.lock().unwrap() {
                    break addr;
                }
                if Instant::now() >= deadline {
                    return Err("timed out waiting for server bind".into());
                }
                cooperative_sleep(Duration::from_millis(1)).await;
            };
            let mut conn = QuicClient::connect(addr, "localhost", client_config)
                .await
                .map_err(|e| e.to_string())?;

            assert!(!conn.local_key_phase);
            assert!(!conn.remote_key_phase);
            assert!(conn.pending_remote_key_update.is_none());

            if !conn.initiate_key_update().map_err(|e| e.to_string())? {
                return Err("expected a usable 1-RTT key update".into());
            }

            let mut state = client_observed.lock().unwrap();
            *state = (
                conn.local_key_phase,
                !conn.remote_key_phase,
                conn.pending_remote_key_update.is_some(),
            );
            Ok::<(), String>(())
        });

        reactor.run();

        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
        assert_eq!(*observed.lock().unwrap(), (true, true, true));
    }

    #[test]
    fn process_retry_stores_token_and_updates_cid() {
        let mut conn = make_test_client();
        let original_dcid = conn.original_dcid.clone();
        let local_cid = conn.cid_manager.primary_local_cid().clone();
        let initial_space = PacketNumberSpace::Initial as usize;

        // Verify initial state
        assert!(!conn.retry_received);
        assert!(conn.retry_token.is_empty());

        // Exercise the Retry reset for buffered out-of-order CRYPTO data, not
        // just the packet-number and offset state initialized by the fixture.
        conn.crypto_recv_buf[initial_space].insert(128, vec![1, 2, 3, 4]);
        conn.crypto_recv_buffered_bytes[initial_space] = 4;

        // The peer CID should be the original remote_cid
        let old_peer_cid = conn.cid_manager.active_peer_cid().clone();

        // Build a Retry with a new SCID and token
        let retry_scid = ConnectionId::from_slice(&[0x99, 0x88, 0x77, 0x66]);
        let token = b"test_retry_token_value";

        let header = packet::header::parse_header(
            &build_retry_packet(&original_dcid, &local_cid, &retry_scid, token),
            8,
        )
        .unwrap();
        let retry_pkt = build_retry_packet(&original_dcid, &local_cid, &retry_scid, token);
        let h = match &header {
            PacketHeader::Long(h) => h,
            _ => panic!("expected long header"),
        };

        conn.process_retry(&retry_pkt, h).unwrap();

        // Token should be stored
        assert_eq!(conn.retry_token, token);

        // retry_received flag should be set
        assert!(conn.retry_received);
        assert_eq!(
            conn.expected_retry_source_connection_id
                .as_ref()
                .map(ConnectionId::as_slice),
            Some(retry_scid.as_slice())
        );

        // Peer CID should be updated to the Retry SCID
        assert_eq!(
            conn.cid_manager.active_peer_cid().as_slice(),
            retry_scid.as_slice()
        );
        assert_ne!(
            conn.cid_manager.active_peer_cid().as_slice(),
            old_peer_cid.as_slice()
        );

        // Initial PN space should be reset
        assert_eq!(conn.next_pn[initial_space], 0);
        assert_eq!(conn.largest_recv_pn[initial_space], 0);
        assert!(conn.recv_pn_ranges[initial_space].is_empty());
        assert!(!conn.ack_needed[initial_space]);
        assert_eq!(conn.crypto_recv_offset[initial_space], 0);
        assert!(conn.crypto_recv_buf[initial_space].is_empty());
        assert_eq!(conn.crypto_recv_buffered_bytes[initial_space], 0);
        // crypto_send_offset should be > 0 because the cached ClientHello was re-queued
        assert!(conn.crypto_send_offset[initial_space] > 0);
        // There should be a pending Initial CRYPTO frame with the re-queued ClientHello
        assert!(conn
            .pending_frames
            .iter()
            .any(|(s, f)| *s == PacketNumberSpace::Initial && matches!(f, Frame::Crypto(_))));
    }

    #[test]
    fn process_retry_rejects_second_retry() {
        let mut conn = make_test_client();
        let original_dcid = conn.original_dcid.clone();
        let local_cid = conn.cid_manager.primary_local_cid().clone();

        let retry_scid = ConnectionId::from_slice(&[0x99, 0x88, 0x77, 0x66]);
        let retry_pkt = build_retry_packet(&original_dcid, &local_cid, &retry_scid, b"first_token");

        let header = packet::header::parse_header(&retry_pkt, 8).unwrap();
        let h = match &header {
            PacketHeader::Long(h) => h,
            _ => panic!("expected long header"),
        };

        // First Retry should succeed
        conn.process_retry(&retry_pkt, h).unwrap();
        assert!(conn.retry_received);
        assert_eq!(conn.retry_token, b"first_token");

        // Second Retry with different token should be silently ignored
        let retry_scid2 = ConnectionId::from_slice(&[0x11, 0x22, 0x33, 0x44]);
        let retry_pkt2 =
            build_retry_packet(&original_dcid, &local_cid, &retry_scid2, b"second_token");
        let header2 = packet::header::parse_header(&retry_pkt2, 8).unwrap();
        let h2 = match &header2 {
            PacketHeader::Long(h) => h,
            _ => panic!("expected long header"),
        };

        conn.process_retry(&retry_pkt2, h2).unwrap();

        // Token should still be the first one
        assert_eq!(conn.retry_token, b"first_token");
    }

    #[test]
    fn process_retry_rejects_bad_integrity_tag() {
        let mut conn = make_test_client();
        let local_cid = conn.cid_manager.primary_local_cid().clone();

        let retry_scid = ConnectionId::from_slice(&[0x99, 0x88, 0x77, 0x66]);

        // Build retry packet with wrong original DCID (bad integrity tag)
        let wrong_dcid = ConnectionId::from_slice(&[0xff, 0xfe, 0xfd, 0xfc]);
        let retry_pkt = build_retry_packet(&wrong_dcid, &local_cid, &retry_scid, b"bad_token");

        let header = packet::header::parse_header(&retry_pkt, 8).unwrap();
        let h = match &header {
            PacketHeader::Long(h) => h,
            _ => panic!("expected long header"),
        };

        // Should return an error (integrity tag mismatch)
        let result = conn.process_retry(&retry_pkt, h);
        assert!(result.is_err());
        assert!(!conn.retry_received);
    }

    #[test]
    fn process_retry_rejects_empty_token() {
        let mut conn = make_test_client();
        let original_dcid = conn.original_dcid.clone();
        let local_cid = conn.cid_manager.primary_local_cid().clone();

        let retry_scid = ConnectionId::from_slice(&[0x99, 0x88, 0x77, 0x66]);
        let retry_pkt = build_retry_packet(&original_dcid, &local_cid, &retry_scid, b"");

        let header = packet::header::parse_header(&retry_pkt, 8).unwrap();
        let h = match &header {
            PacketHeader::Long(h) => h,
            _ => panic!("expected long header"),
        };

        let result = conn.process_retry(&retry_pkt, h);
        assert!(result.is_err());
    }

    #[test]
    fn process_retry_removes_pending_initial_frames() {
        let mut conn = make_test_client();
        let original_dcid = conn.original_dcid.clone();
        let local_cid = conn.cid_manager.primary_local_cid().clone();

        // After process_tls_output, there should be Initial CRYPTO frames pending
        let initial_frame_count = conn
            .pending_frames
            .iter()
            .filter(|(s, _)| *s == PacketNumberSpace::Initial)
            .count();
        assert!(initial_frame_count > 0, "should have Initial CRYPTO frames");

        let retry_scid = ConnectionId::from_slice(&[0x99, 0x88, 0x77, 0x66]);
        let retry_pkt = build_retry_packet(&original_dcid, &local_cid, &retry_scid, b"retry_tok");

        let header = packet::header::parse_header(&retry_pkt, 8).unwrap();
        let h = match &header {
            PacketHeader::Long(h) => h,
            _ => panic!("expected long header"),
        };

        conn.process_retry(&retry_pkt, h).unwrap();

        // Old Initial frames should be removed
        // (process_tls_output may or may not add new ones depending on rustls state)
        // Verify that no frame has crypto_send_offset from the old generation
        // The crypto_send_offset was reset to 0, so any new frames start at 0
        for (space, frame) in &conn.pending_frames {
            if *space == PacketNumberSpace::Initial {
                if let Frame::Crypto(cf) = frame {
                    assert_eq!(cf.offset, 0, "new Initial CRYPTO should start at offset 0");
                }
            }
        }
    }

    // ---- QuicStream unit tests ----

    #[test]
    fn quic_stream_send_then_recv() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        // Inject data into the stream's recv buffer (simulating peer sending)
        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"hello world").into());
        stream.recv = Some(RecvState::Recv);

        let mut buf = [0u8; 64];
        let (n, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(n, 11);
        assert!(!fin);
        assert_eq!(&buf[..n], b"hello world");
    }

    #[test]
    fn quic_stream_recv_fin() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        // Inject data with FIN
        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"data").into());
        stream.final_size = Some(4);
        stream.recv = Some(RecvState::SizeKnown);

        let mut buf = [0u8; 64];
        let (n, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(n, 4);
        assert!(fin);
        assert_eq!(&buf[..n], b"data");
        assert_eq!(
            conn.streams.get(sid).unwrap().recv,
            Some(RecvState::DataRead)
        );
    }

    #[test]
    fn quic_stream_recv_partial_reads() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"abcdef").into());
        stream.recv = Some(RecvState::Recv);

        // Read with a small buffer
        let mut buf = [0u8; 3];
        let (n, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(n, 3);
        assert!(!fin);
        assert_eq!(&buf[..n], b"abc");

        // Read the rest
        let (n, _) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(n, 3);
        assert_eq!(&buf[..n], b"def");
    }

    #[test]
    fn quic_stream_recv_empty_buffer_preserves_data_and_reports_terminal_state() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"data").into());
        stream.final_size = Some(4);
        stream.recv = Some(RecvState::SizeKnown);

        let mut empty = [0u8; 0];
        assert_eq!(conn.stream_recv(sid, &mut empty).unwrap(), (0, false));

        let mut buf = [0u8; 4];
        let (n, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"data");
        assert!(fin);

        assert_eq!(conn.stream_recv(sid, &mut empty).unwrap(), (0, true));

        let reset_sid = conn.open_bidi_stream().unwrap();
        let reset_stream = conn.streams.get_mut(reset_sid).unwrap();
        reset_stream.recv_offset = 4;
        reset_stream.final_size = Some(4);
        reset_stream.recv_buf.clear();
        reset_stream.recv = Some(RecvState::ResetRecvd);
        reset_stream.reset_error_code = Some(7);

        assert!(matches!(
            conn.stream_recv(reset_sid, &mut empty),
            Err(QuicError::StreamReset(7))
        ));
        assert_eq!(
            conn.streams.get(reset_sid).unwrap().recv,
            Some(RecvState::ResetRead)
        );
        assert_eq!(conn.stream_recv(reset_sid, &mut empty).unwrap(), (0, false));
    }

    #[test]
    fn cancelling_after_peer_reset_preserves_the_unread_reset_through_gc() {
        let mut conn = make_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(stream_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(7);
        }

        assert!(!conn.cancel_stream(stream_id, 0x10c).unwrap());
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(matches!(
            conn.stream_recv(stream_id, &mut []),
            Err(QuicError::StreamReset(7))
        ));
        assert_eq!(conn.stream_recv(stream_id, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn quic_stream_close_queues_fin() {
        let mut conn = make_connected_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        // Sending with fin=true queues a FIN
        let n = conn.stream_send(sid, &[], true).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn stream_send_short_write_suppresses_fin() {
        let mut conn = make_connected_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        // Shrink the stream send window so the write is short
        let stream = conn.streams.get_mut(sid).unwrap();
        stream.flow_control = crate::transport::flow_control::StreamFlowControl::new(10, 10);

        // Try to send 20 bytes with fin=true — only 10 fit
        let data = vec![0xAB; 20];
        let n = conn.stream_send(sid, &data, true).unwrap();
        assert_eq!(n, 10, "should short-write to the window size");

        // The queued frame must NOT carry FIN
        let (_, frame) = conn.pending_frames.back().unwrap();
        match frame {
            Frame::Stream(sf) => {
                assert!(!sf.fin, "FIN must not be sent on a short write");
                assert_eq!(sf.data.len(), 10);
            }
            other => panic!("expected Stream frame, got {:?}", other),
        }

        // Stream should NOT be in DataSent state
        let stream = conn.streams.get(sid).unwrap();
        assert!(!stream.fin_sent);
        assert_ne!(stream.send, Some(SendState::DataSent));
    }

    #[test]
    fn stream_send_all_empty_buffer_still_sends_fin() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let sid = conn.open_bidi_stream()?;

            conn.stream_send_all_with_timeout(
                sid,
                &[],
                true,
                &Some(IOTimeout::Duration(Duration::from_millis(10))),
            )
            .await?;

            let stream = conn.streams.get(sid).unwrap();
            assert!(stream.fin_sent);
            assert_eq!(stream.send, Some(SendState::DataSent));
            assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::Stream(StreamFrame {
                    stream_id,
                    fin: true,
                    data,
                    ..
                }) if *stream_id == sid && data.is_empty()
            )));
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn expired_stream_send_deadline_is_side_effect_free() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let sid = conn.open_bidi_stream()?;

            let error = conn
                .stream_send_all_with_timeout(
                    sid,
                    b"must not queue",
                    true,
                    &Some(IOTimeout::Duration(Duration::ZERO)),
                )
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                QuicError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
            ));
            assert!(crate::deadline::is_requested_deadline_timeout(&error));
            let stream = conn.streams.get(sid).unwrap();
            assert_eq!(stream.send_offset, 0);
            assert!(!stream.fin_sent);
            assert!(!conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::Stream(StreamFrame { stream_id, .. }) if *stream_id == sid
            )));
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn relative_stream_send_deadline_uses_monotonic_elapsed_time() {
        let started_at = Instant::now();
        let deadline =
            RequestedDeadline::capture(IOTimeout::Duration(Duration::from_millis(20)), started_at);
        let unrelated_wall_clock = SystemTime::UNIX_EPOCH;

        assert_eq!(
            deadline
                .remaining_duration(started_at + Duration::from_millis(5), unrelated_wall_clock,),
            Duration::from_millis(15)
        );
        assert!(deadline.has_elapsed(started_at + Duration::from_millis(20), unrelated_wall_clock,));
        assert!(matches!(
            deadline.as_io_timeout(
                started_at + Duration::from_millis(5),
                unrelated_wall_clock,
            ),
            IOTimeout::Duration(remaining) if remaining == Duration::from_millis(15)
        ));
    }

    #[test]
    fn udp_submission_accounts_for_flight_pacing_and_amplification_once() {
        use std::{
            cell::Cell,
            future::{poll_fn, Future},
            rc::Rc,
            task::Poll,
        };
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            let mut conn = make_connected_test_client();
            conn.side = Side::Server;
            conn.peer_addr = receiver.local_addr().unwrap();
            conn.peer_address_validated = false;
            conn.idle_timeout = Duration::from_secs(30);
            let last_receive = Instant::now() - Duration::from_secs(1);
            conn.record_packet_received(last_receive);
            let initial_idle = conn.idle_deadline().unwrap();
            conn.bytes_received = 32;
            conn.bytes_sent = 0;
            let peer = conn.peer_addr;
            let space = PacketNumberSpace::ApplicationData;
            let size = 64;
            let submitted = Rc::new(Cell::new(false));
            conn.pending_frames.clear();
            let packet = |pn| BuiltPacket {
                space,
                pn,
                frames: vec![Frame::MaxData { maximum_data: 1024 }],
                bytes: vec![0; size],
                ack_eliciting: true,
                track_retransmission: true,
                congestion_controlled: true,
                app_kind: None,
            };
            {
                // Drop before registration. Even on IOCP the kernel cannot
                // retain the payload or OVERLAPPED from this cancelled send.
                use std::task::{Context, Waker};
                let mut unsent = Box::pin(conn.send_built_datagram_to_addr_with_behavior(
                    peer,
                    vec![1; size],
                    vec![packet(0)],
                    DatagramOrigin::Pending,
                    UdpSendBehavior::Socket,
                    SendDeadline::default(),
                ));
                assert!(unsent
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
                drop(unsent);
                assert_eq!(conn.bytes_sent, 0);
                assert_eq!(conn.congestion.bytes_in_flight(), 0);
                assert!(conn.udp_submission.get().is_none());
                assert_eq!(conn.idle_deadline(), Some(initial_idle));
                assert!(matches!(
                    receiver.recv_from(&mut [0; 128]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ));
                assert!(matches!(
                    conn.pending_frames.pop_front(),
                    Some((_, Frame::MaxData { maximum_data: 1024 }))
                ));
            }
            {
                let mut send = Box::pin(conn.send_built_datagram_to_addr_with_behavior(
                    peer,
                    vec![0; size],
                    vec![packet(0)],
                    DatagramOrigin::Pending,
                    UdpSendBehavior::HoldCompletion(submitted.clone()),
                    SendDeadline::default(),
                ));
                poll_fn(|cx| {
                    assert!(send.as_mut().poll(cx).is_pending());
                    if submitted.get() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
            // The OS may report send completion before loopback delivery. Only
            // the kernel needs to make progress here; no peer reactor task is involved.
            receiver
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let (received, _) = receiver.recv_from(&mut [0; 128]).unwrap();
            assert_eq!(received, size);
            let sent_at = *conn.udp_submission.get().unwrap();
            assert!(sent_at > last_receive && sent_at < initial_idle);
            // Completion was withheld. Check the old cutoff after the send
            // guard has charged the packet using the actual submission time.
            conn.check_expiry(initial_idle).unwrap();
            assert_eq!(conn.state(), ConnectionState::Connected);
            assert_eq!(conn.idle_deadline(), Some(sent_at + conn.idle_timeout));
            assert_eq!(
                conn.keep_alive_deadline(),
                Some(sent_at + conn.idle_timeout / KEEP_ALIVE_FRACTION)
            );
            assert_eq!(conn.bytes_sent, size);
            assert_eq!(conn.successful_datagram_send_generation(), 0);
            assert!(!conn.can_send_to_addr(peer, size));
            assert!(conn.can_send_to_addr(peer, 32));
            assert!(conn.pending_frames.is_empty());
            assert_eq!(conn.congestion.bytes_in_flight(), size);
            assert!(conn.next_paced_send_time.is_some());
            assert!(conn.sent_frames[space as usize].contains_key(&0));
            conn.next_pn[space as usize] = 1;
            conn.process_frame(space, single_ack(0, None)).unwrap();
            assert!(conn.sent_frames[space as usize].is_empty());
            assert_eq!(conn.congestion.bytes_in_flight(), 0);

            // A confirmed local refusal refunds every budget. An uncertain
            // timeout enters flight; only actual QUIC loss requeues its frame.
            #[cfg(windows)]
            let cancelled = windows::Win32::Foundation::ERROR_OPERATION_ABORTED.0 as i32;
            #[cfg(unix)]
            let cancelled = libc::ECANCELED;
            conn.bytes_received = 1024;
            for (pn, behavior, enters_flight) in [
                (
                    1,
                    UdpSendBehavior::ReturnError(std::io::ErrorKind::TimedOut.into()),
                    false,
                ),
                (
                    2,
                    UdpSendBehavior::SubmissionError(std::io::ErrorKind::WouldBlock.into()),
                    false,
                ),
                (
                    3,
                    UdpSendBehavior::SubmissionError(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        std::io::Error::from_raw_os_error(cancelled),
                    )),
                    false,
                ),
                (
                    4,
                    UdpSendBehavior::SubmissionError(std::io::ErrorKind::TimedOut.into()),
                    true,
                ),
            ] {
                conn.next_pn[space as usize] = pn + 1;
                conn.next_paced_send_time = None;
                let prior = conn.bytes_sent;
                assert!(conn
                    .send_built_datagram_to_addr_with_behavior(
                        peer,
                        vec![0; size],
                        vec![packet(pn)],
                        DatagramOrigin::Pending,
                        behavior,
                        SendDeadline::default(),
                    )
                    .await
                    .is_err());
                if !enters_flight {
                    assert_eq!(conn.bytes_sent, prior);
                    assert_eq!(conn.congestion.bytes_in_flight(), 0);
                    assert!(conn.next_paced_send_time.is_none());
                    assert!(matches!(
                        conn.pending_frames.pop_front(),
                        Some((_, Frame::MaxData { maximum_data: 1024 }))
                    ));
                } else {
                    assert_eq!(conn.bytes_sent, prior + size);
                    assert_eq!(conn.congestion.bytes_in_flight(), size);
                    assert!(conn.next_paced_send_time.is_some());
                    assert!(conn.pending_frames.is_empty());
                    // A later ACK crosses the packet threshold for the uncertain send.
                    conn.next_pn[space as usize] = pn + 4;
                    conn.loss_detection.on_packet_sent(SentPacket {
                        pn: pn + 3,
                        space,
                        time_sent: Instant::now(),
                        size,
                        ack_eliciting: true,
                        ecn_marking: None,
                    });
                    conn.congestion.on_packet_sent(size, Instant::now());
                    conn.process_frame(space, single_ack(pn + 3, None)).unwrap();
                    assert_eq!(conn.congestion.bytes_in_flight(), 0);
                    assert!(conn.sent_frames[space as usize].is_empty());
                    assert!(matches!(
                        conn.pending_frames.pop_front(),
                        Some((_, Frame::MaxData { maximum_data: 1024 }))
                    ));
                }
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn cancelled_coalesced_and_targeted_sends_preserve_deferred_packets() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        use PacketNumberSpace::{ApplicationData, Handshake, Initial};
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_test_client();
            enable_handshake_data(&mut conn);
            enable_application_data(&mut conn);
            conn.side = Side::Server;
            conn.peer_address_validated = true;
            conn.pending_frames.extend([
                (Initial, single_ack(0, None)),
                (Handshake, Frame::Ping),
                (ApplicationData, Frame::Ping),
            ]);
            conn.next_paced_send_time = Some(Instant::now() + Duration::from_secs(30));
            {
                let mut send = Box::pin(conn.send_pending_frames());
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            for space in [Initial, Handshake, ApplicationData] {
                assert_eq!(conn.next_pn[space as usize], 1);
            }
            assert!(conn.ack_needed[Initial as usize]);
            for space in [Handshake, ApplicationData] {
                assert_eq!(
                    conn.pending_frames
                        .iter()
                        .filter(|(s, f)| *s == space && matches!(f, Frame::Ping))
                        .count(),
                    1
                );
            }
            assert_eq!(conn.congestion.bytes_in_flight(), 0);

            let mut conn = make_connected_test_client();
            let candidate = "127.0.0.1:4444".parse().unwrap();
            for (space, byte) in [(Handshake, 1), (ApplicationData, 2), (ApplicationData, 3)] {
                conn.queue_targeted_frame(
                    candidate,
                    space,
                    Frame::PathResponse { data: [byte; 8] },
                );
            }
            conn.next_validation_send_time = Some(Instant::now() + Duration::from_secs(30));
            {
                let mut send = Box::pin(conn.send_targeted_pending_frames(SendDeadline::default()));
                assert!(send
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            let restored: Vec<_> = conn
                .pending_targeted_frames
                .iter()
                .map(|(_, _, f)| match f {
                    Frame::PathResponse { data } => data[0],
                    _ => panic!("unexpected validation frame"),
                })
                .collect();
            assert_eq!(restored, [1, 2, 3]);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn dropping_paced_flush_preserves_stream_ranges_and_credit_for_retry() {
        use std::future::Future;
        use std::task::{Context, Waker};

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            let first = conn.open_bidi_stream()?;
            let sibling = conn.open_bidi_stream()?;
            let data = vec![42; 2 * conn.max_send_udp_payload_size];
            conn.stream_send(first, &data, true)?;
            conn.stream_send(sibling, b"sibling", true)?;
            let space = PacketNumberSpace::ApplicationData;
            conn.pending_frames.push_back((space, Frame::MaxData { maximum_data: 12345678 }));
            let pn = conn.next_pn[space as usize];
            let flight = conn.congestion.bytes_in_flight();
            conn.next_paced_send_time = Some(Instant::now() + Duration::from_secs(30));
            {
                let mut flush = Box::pin(conn.flush());
                assert!(flush.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            }
            assert_eq!(conn.congestion.bytes_in_flight(), flight);
            assert_eq!(conn.next_pn[space as usize], pn + 1);
            // Both the packet at the pacer and the fragment left in the assembler survive.
            let mut offset = 0;
            for (_, f) in &conn.pending_frames {
                if let Frame::Stream(f) = f {
                    if f.stream_id == first {
                        assert_eq!(f.offset, offset as u64);
                        offset += f.data.len();
                        assert_eq!(f.fin, offset == data.len());
                    }
                }
            }
            assert_eq!(offset, data.len());
            conn.abandon_stream(first, 1)?;
            conn.next_paced_send_time = None;
            conn.flush().await?;
            let sent = &conn.sent_frames[space as usize];
            assert!(!sent.contains_key(&pn));
            assert!(sent.values().flatten().any(|f| matches!(f, Frame::Stream(s) if s.stream_id == sibling && s.data == b"sibling" && s.fin)));
            assert!(sent.values().flatten().any(|f| matches!(f, Frame::MaxData { maximum_data: 12345678 })));
            Ok::<(),QuicError>(())
        });
        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn flush_timeout_bounds_pacing_and_restores_stream_frame() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let sid = conn.open_bidi_stream()?;
            conn.stream_send(sid, b"paced", false)?;
            conn.next_paced_send_time = Some(Instant::now() + Duration::from_millis(200));

            let error = conn
                .flush_with_timeout(&Some(IOTimeout::Duration(Duration::from_millis(2))))
                .await
                .unwrap_err();

            assert!(matches!(
                error,
                QuicError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
            ));
            assert!(crate::deadline::is_requested_deadline_timeout(&error));
            assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::Stream(StreamFrame { stream_id, data, .. })
                    if *stream_id == sid && data == b"paced"
            )));
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn close_timeout_bounds_pacing_and_preserves_terminal_state() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.next_paced_send_time = Some(Instant::now() + Duration::from_millis(200));

            let error = conn
                .close_with_timeout(
                    0x101,
                    b"malformed control stream",
                    &Some(IOTimeout::Duration(Duration::from_millis(2))),
                )
                .await
                .unwrap_err();

            assert!(matches!(
                error,
                QuicError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
            ));
            assert!(crate::deadline::is_requested_deadline_timeout(&error));
            assert_eq!(conn.state(), ConnectionState::Closing);
            assert!(conn.closing_response_pending);
            assert!(conn.closing_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::ConnectionClose {
                    is_transport: false,
                    error_code: 0x101,
                    reason,
                    ..
                } if reason == b"malformed control stream"
            )));
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn terminal_shutdown_interrupts_pacing_before_a_best_effort_send() {
        let reactor = Reactor::new();
        let send = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.next_paced_send_time = Some(Instant::now() + Duration::from_secs(30));
            let close = BuiltPacket {
                space: PacketNumberSpace::ApplicationData,
                pn: 0,
                frames: vec![Frame::ConnectionClose {
                    is_transport: false,
                    error_code: 0,
                    frame_type: None,
                    reason: b"terminal shutdown".to_vec(),
                }],
                bytes: vec![0],
                ack_eliciting: false,
                track_retransmission: false,
                congestion_controlled: false,
                app_kind: Some(ApplicationPacketKind::OneRtt),
            };

            let error = conn
                .send_built_datagram_to_addr_with_behavior(
                    conn.peer_addr,
                    vec![0],
                    vec![close],
                    DatagramOrigin::Pending,
                    UdpSendBehavior::ReturnError(std::io::Error::other("best-effort send reached")),
                    SendDeadline::default(),
                )
                .await
                .unwrap_err();

            assert!(matches!(
                error,
                QuicError::Io(ref source) if source.to_string() == "best-effort send reached"
            ));
        });
        let shutdown = reactor.spawn_with_result(async move {
            starfish_reactor::reactor::cooperative_yield().await;
            Reactor::with_local(Reactor::request_terminal_shutdown);
        });

        reactor.run();
        send.unwrap_result();
        shutdown.unwrap_result();
    }

    #[test]
    fn cancelled_whole_buffer_send_exposes_only_the_accepted_prefix() {
        use std::future::Future;
        use std::task::{Context, Waker};
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut conn = make_connected_test_client();
            for credit in [0, 3] {
                let id = conn.open_bidi_stream().unwrap();
                conn.streams
                    .get_mut(id)
                    .unwrap()
                    .flow_control
                    .set_send_max(credit);
                let data = b"abcdef";
                let mut accepted = usize::MAX;
                {
                    let mut send = std::pin::pin!(conn.stream_send_all_with_progress(
                        id,
                        data,
                        true,
                        &None,
                        &mut accepted
                    ));
                    assert!(send
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending());
                }
                assert_eq!(accepted, credit as usize);
                let stream = conn.streams.get_mut(id).unwrap();
                assert_eq!(stream.send_offset, credit);
                assert!(!stream.fin_sent);
                stream.flow_control.update_send_max(data.len() as u64);
                let mut rest = 0;
                conn.stream_send_all_with_progress(id, &data[accepted..], true, &None, &mut rest)
                    .await
                    .unwrap();
                assert_eq!(accepted + rest, data.len());
                assert!(conn.stream_send_closed(id));
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn stream_send_all_timeout_preserves_partial_progress_and_defers_fin() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let sid = conn.open_bidi_stream()?;
            conn.streams.get_mut(sid).unwrap().flow_control =
                StreamFlowControl::new(10, DEFAULT_INITIAL_MAX_STREAM_DATA);

            let error = conn
                .stream_send_all_with_timeout(
                    sid,
                    &[0xAB; 20],
                    true,
                    &Some(IOTimeout::Duration(Duration::from_millis(10))),
                )
                .await
                .unwrap_err();

            assert_eq!(error.stream_send_progress(), Some(10));
            assert!(matches!(
                error,
                QuicError::StreamSendIncomplete {
                    written: 10,
                    source,
                } if matches!(source.as_ref(), QuicError::Io(error)
                    if error.kind() == std::io::ErrorKind::TimedOut)
            ));
            let stream = conn.streams.get(sid).unwrap();
            assert_eq!(stream.send_offset, 10);
            assert!(!stream.fin_sent);
            assert_ne!(stream.send, Some(SendState::DataSent));
            assert!(
                conn.sent_frames[PacketNumberSpace::ApplicationData as usize]
                    .values()
                    .flatten()
                    .any(|frame| matches!(
                        frame,
                        Frame::Stream(StreamFrame {
                            stream_id,
                            fin: false,
                            data,
                            ..
                        }) if *stream_id == sid && data.len() == 10
                    ))
            );
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn connection_send_all_rejects_endpoint_managed_driving() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let sid = conn.open_bidi_stream()?;
            conn.endpoint_managed = true;

            let error = conn
                .stream_send_all_with_timeout(
                    sid,
                    b"endpoint-owned",
                    true,
                    &Some(IOTimeout::Duration(Duration::from_millis(10))),
                )
                .await
                .unwrap_err();

            assert!(matches!(
                error,
                QuicError::Transport(TransportErrorCode::StreamStateError, _)
            ));
            assert_eq!(conn.streams.get(sid).unwrap().send_offset, 0);
            Ok::<(), QuicError>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    // ---- QuicConnection core API tests ----

    #[test]
    fn open_uni_stream_returns_valid_id() {
        let mut conn = make_test_client();
        let stream_id = conn.open_uni_stream().unwrap();
        // Client-initiated unidirectional streams: 2, 6, 10, ... (RFC 9000 §2.1)
        assert_eq!(stream_id, 2);
        let stream_id2 = conn.open_uni_stream().unwrap();
        assert_eq!(stream_id2, 6);
    }

    #[test]
    fn accept_incoming_none_when_empty() {
        let conn = make_test_client();
        assert!(conn.accept_incoming_bidi().is_none());
        assert!(conn.accept_incoming_uni().is_none());
    }

    #[test]
    fn feed_datagram_rejects_truncated() {
        let mut conn = make_test_client();
        // A single byte is too short to parse any valid QUIC header
        let error = conn.feed_datagram(&[0xff]).unwrap_err();
        assert!(matches!(
            error,
            QuicError::UnauthenticatedDatagram { source }
                if matches!(source.as_ref(), QuicError::InvalidPacket(_))
        ));
    }

    #[test]
    fn feed_datagram_empty_is_noop() {
        let mut conn = make_test_client();
        // Empty datagram is silently ignored (no bytes to parse)
        let result = conn.feed_datagram(&[]);
        assert!(result.is_ok());
    }

    // ---- Stateless reset tests (QUIC-23) ----

    #[test]
    fn stateless_reset_detected_and_drains() {
        let mut conn = make_test_client();
        let token: [u8; 16] = [0xAA; 16];

        // Register a peer CID with a known stateless reset token
        let peer_cid = crate::packet::ConnectionId::from_slice(&[9, 10, 11, 12]);
        conn.cid_manager
            .add_peer_cid(1, peer_cid, token, 0)
            .unwrap();

        // Build a fake datagram: short header form (bit 7 = 0) + random bytes + token
        let mut datagram = vec![0x40u8]; // short header form, fixed bit set
        datagram.extend_from_slice(&[0u8; 20]); // random padding
        datagram.extend_from_slice(&token); // last 16 bytes = reset token

        // feed_datagram should detect the stateless reset and transition to Draining
        let result = conn.feed_datagram(&datagram);
        assert!(result.is_ok());
        assert_eq!(conn.state(), ConnectionState::Draining);
    }

    #[test]
    fn stateless_reset_not_matched_propagates_error() {
        let mut conn = make_test_client();

        // No peer tokens registered (initial CID has no token).
        // Build a fake datagram that looks like a short header but can't decrypt.
        let mut datagram = vec![0x40u8]; // short header form
        datagram.extend_from_slice(&[0u8; 30]); // padding + fake token

        let result = conn.feed_datagram(&datagram);
        // Without matching token, should NOT drain. The packet is silently
        // dropped (no 1-RTT keys yet), which is per RFC 9000 §5.2.2.
        assert!(result.is_ok());
        assert_ne!(conn.state(), ConnectionState::Draining);
    }

    #[test]
    fn undecryptable_protected_packet_is_silently_dropped() {
        let mut conn = make_test_client();
        let local_cid = conn.cid_manager.primary_local_cid().clone();
        let peer_cid = conn.cid_manager.active_peer_cid().clone();
        let (mut datagram, _, _) = crate::packet::initial::encode_initial_packet(
            &local_cid,
            &peer_cid,
            &[],
            0,
            0,
            &[0u8; 32],
            16,
        )
        .unwrap();
        datagram.extend_from_slice(&[0u8; 16]);

        let result = conn.feed_datagram(&datagram);
        assert!(result.is_ok(), "{result:?}");
        assert_ne!(conn.state(), ConnectionState::Draining);
    }

    fn server_initial_datagram(
        conn: &QuicConnection,
        server_cid: &ConnectionId,
        payload: &[u8],
    ) -> Vec<u8> {
        let local_cid = conn.cid_manager.primary_local_cid().clone();
        let original_peer_cid = conn.cid_manager.active_peer_cid().clone();
        let provider = rustls::crypto::ring::default_provider();
        let server_keys = crate::crypto::keys::derive_initial_keys(
            original_peer_cid.as_slice(),
            false,
            &provider,
        )
        .unwrap();

        let (mut datagram, pn_offset, pn_len) = crate::packet::initial::encode_initial_packet(
            &local_cid,
            server_cid,
            &[],
            0,
            0,
            payload,
            16,
        )
        .unwrap();
        let mut protected_payload = datagram.split_off(pn_offset + pn_len as usize);
        crate::crypto::aead::encrypt_packet(
            0,
            &datagram,
            &mut protected_payload,
            server_keys.local.packet.as_ref(),
        )
        .unwrap();
        datagram.extend_from_slice(&protected_payload);
        crate::crypto::header_protection::apply_header_protection(
            &mut datagram,
            pn_offset,
            pn_len as usize,
            server_keys.local.header.as_ref(),
        )
        .unwrap();

        datagram
    }

    #[test]
    fn received_close_only_initial_does_not_schedule_ack() {
        let mut conn = make_test_client();
        let mut payload = Vec::new();
        Frame::ConnectionClose {
            is_transport: true,
            error_code: 0,
            frame_type: Some(0),
            reason: vec![],
        }
        .encode(&mut payload)
        .unwrap();
        let cid = conn.cid_manager.active_peer_cid().clone();
        let datagram = server_initial_datagram(&conn, &cid, &payload);
        conn.feed_datagram(&datagram).unwrap();
        assert_eq!(conn.state, ConnectionState::Draining);
        assert!(!conn.ack_needed[PacketNumberSpace::Initial as usize]);
        assert!(conn.last_ack_eliciting_recv[PacketNumberSpace::Initial as usize].is_none());
    }

    #[test]
    fn standalone_receive_before_idle_cutoff_survives_delayed_processing() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut conn = make_test_client_for_peer(peer.local_addr().unwrap());
            let cid = ConnectionId::from_slice(&[0x90, 0x91, 0x92, 0x93]);
            let mut payload = [0u8; 32];
            payload[0] = 1; // PING elicits an ACK.
            let packet = server_initial_datagram(&conn, &cid, &payload);
            peer.send_to(&packet, conn.socket.local_addr().unwrap())
                .unwrap();
            let start = Instant::now();
            let mut wait = ReceiveWait::new(
                None,
                Some(start + Duration::from_secs(5)),
                start,
                SystemTime::now(),
            );
            let received = wait
                .recv(&mut conn.socket, &mut conn.recv_buf)
                .await
                .unwrap();
            let at = received.received_at;
            assert!(at >= start && at <= Instant::now());
            // Place the old cutoff relative to the actual receipt. Even a
            // slow first poll cannot consume this test's processing window.
            let cutoff = at + Duration::from_millis(1);
            conn.idle_timeout_start = start;
            conn.idle_timeout = cutoff - start;
            assert!(cooperative_sleep_until_interruptible(cutoff).await);
            assert!(Instant::now() >= cutoff);
            conn.gap_clock.advance(start.elapsed());
            conn.process_received_datagram(received).unwrap();
            assert_eq!(conn.peer_initial_source_connection_id, Some(cid));
            assert_eq!(conn.last_receive_time(), at);
            assert_eq!(conn.idle_deadline(), Some(at + conn.idle_timeout));
            let initial = PacketNumberSpace::Initial as usize;
            assert_eq!(conn.largest_recv_pn_time[initial], Some(at));
            assert_eq!(conn.last_ack_eliciting_recv[initial], Some(at));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn consecutive_short_waits_cannot_revive_an_idle_connection() {
        let start = Instant::now();
        let idle = Duration::from_millis(10);
        let end = start + idle;
        let now = end - Duration::from_micros(250);
        let mut previous = false;
        assert_eq!(
            allow_receive_after_maintenance(&mut previous, Some(end), now),
            Some(end)
        );
        let floor = allow_receive_after_maintenance(&mut previous, Some(end), now).unwrap();
        assert!(floor > end);

        let tick = Duration::from_micros(1);
        for received_at in [end - tick, end, end + tick] {
            assert!(received_at < floor);
            let mut conn = make_test_client();
            conn.idle_timeout_start = start;
            conn.idle_timeout = idle;
            let server_cid = ConnectionId::from_slice(&[0x90, 0x91, 0x92, 0x93]);
            let packet = server_initial_datagram(&conn, &server_cid, &[0u8; 32]);
            let result = conn
                .process_datagram_from_with_ecn_classified(
                    &packet,
                    conn.peer_addr,
                    None,
                    received_at,
                )
                .map_err(DatagramProcessingError::into_error);
            if received_at < end {
                result.unwrap();
                assert_eq!(conn.peer_initial_source_connection_id, Some(server_cid));
                assert_ne!(conn.state(), ConnectionState::Closed);
            } else {
                assert!(matches!(result, Err(QuicError::ConnectionClosed { .. })));
                assert_eq!(conn.state(), ConnectionState::Closed);
                assert_eq!(conn.idle_timeout_start, start);
                assert!(conn.peer_initial_source_connection_id.is_none());
            }
        }
    }

    #[test]
    fn skipped_application_ack_stays_queued_without_send_keys() {
        let mut conn = make_test_client();
        let app = PacketNumberSpace::ApplicationData;
        assert!(conn.application_send_kind().is_none());
        conn.pending_frames.clear();
        conn.pending_frames.push_back((app, single_ack(0, None)));
        conn.send_pending_frames_before(SendDeadline::default())
            .unwrap_result()
            .unwrap();
        assert!(matches!(
            conn.pending_frames.front(),
            Some((PacketNumberSpace::ApplicationData, Frame::Ack(_)))
        ));
        assert!(!conn.ack_needed[app as usize]);
        assert!(!conn.ack_immediate[app as usize]);
        assert!(conn.ack_deadline(app, Instant::now()).is_none());
    }

    #[test]
    fn client_updates_peer_cid_from_first_authenticated_server_packet() {
        let mut conn = make_test_client();
        let original_peer_cid = conn.cid_manager.active_peer_cid().clone();
        let server_cid = ConnectionId::from_slice(&[0x90, 0x91, 0x92, 0x93]);
        let datagram = server_initial_datagram(&conn, &server_cid, &[0u8; 32]);
        conn.feed_datagram(&datagram).unwrap();

        assert_eq!(
            conn.peer_initial_source_connection_id
                .as_ref()
                .map(ConnectionId::as_slice),
            Some(server_cid.as_slice())
        );
        assert_eq!(
            conn.cid_manager.active_peer_cid().as_slice(),
            server_cid.as_slice()
        );
        assert_ne!(
            conn.cid_manager.active_peer_cid().as_slice(),
            original_peer_cid.as_slice()
        );
    }

    #[test]
    fn version_negotiation_without_v1_is_rejected() {
        let mut conn = make_test_client();
        let packet = crate::packet::version_negotiation::encode_version_negotiation(
            conn.cid_manager.primary_local_cid(),
            conn.cid_manager.active_peer_cid(),
            &[0x0a0a_0a0a],
        );

        let err = conn.feed_datagram(&packet).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::InternalError, _)
        ));
    }

    #[test]
    fn stateless_reset_too_short_ignored() {
        let mut conn = make_test_client();
        let token: [u8; 16] = [0xBB; 16];
        let peer_cid = crate::packet::ConnectionId::from_slice(&[1, 2, 3, 4]);
        conn.cid_manager
            .add_peer_cid(1, peer_cid, token, 0)
            .unwrap();

        // Datagram shorter than 21 bytes — can't be a valid stateless reset.
        // With only 17 bytes it's also too short for a valid short header
        // (1 byte header + 8 byte DCID = 9 minimum), but parse_header
        // accepts it. Without 1-RTT keys the packet is silently dropped.
        let mut datagram = vec![0x40u8];
        datagram.extend_from_slice(&token); // 17 bytes total < 21
        let result = conn.feed_datagram(&datagram);
        assert!(result.is_ok());
        assert_ne!(conn.state(), ConnectionState::Draining);
    }

    #[test]
    fn process_frame_connection_close_sets_draining() {
        let mut conn = make_test_client();
        let frame = Frame::ConnectionClose {
            is_transport: true,
            error_code: 0x00,
            frame_type: Some(0),
            reason: b"bye".to_vec(),
        };
        conn.process_frame(PacketNumberSpace::Initial, frame)
            .unwrap();
        assert_eq!(conn.state(), ConnectionState::Draining);
    }

    #[test]
    fn received_frame_packet_permissions_match_rfc_9000_table_3() {
        fn assert_permissions(frame: Frame, expected: [bool; 4]) {
            let kinds = [
                ReceivedPacketKind::Initial,
                ReceivedPacketKind::Handshake,
                ReceivedPacketKind::ZeroRtt,
                ReceivedPacketKind::OneRtt,
            ];
            let actual = kinds.map(|kind| QuicConnection::frame_allowed_in_packet(kind, &frame));
            assert_eq!(
                actual,
                expected,
                "unexpected packet permissions for {}",
                QuicConnection::frame_kind(&frame)
            );
        }

        let ack = Frame::Ack(AckFrame {
            largest_acknowledged: 0,
            ack_delay: 0,
            ranges: Vec::new(),
            ecn: None,
        });
        let crypto = Frame::Crypto(CryptoFrame {
            offset: 0,
            data: Vec::new(),
        });
        let transport_close = Frame::ConnectionClose {
            is_transport: true,
            error_code: 0,
            frame_type: Some(0),
            reason: Vec::new(),
        };

        for frame in [Frame::Padding, Frame::Ping] {
            assert_permissions(frame, [true, true, true, true]);
        }
        // RFC 9000 §12.5: a transport close (type 0x1c) MAY appear in any
        // packet-number space, including the 0-RTT application-data space.
        assert_permissions(transport_close, [true, true, true, true]);
        for frame in [ack, crypto] {
            assert_permissions(frame, [true, true, false, true]);
        }

        let application_close = Frame::ConnectionClose {
            is_transport: false,
            error_code: 0,
            frame_type: None,
            reason: Vec::new(),
        };
        assert_permissions(application_close, [false, false, true, true]);

        let zero_and_one_rtt_frames = [
            Frame::ResetStream {
                stream_id: 0,
                application_error_code: 0,
                final_size: 0,
            },
            Frame::StopSending {
                stream_id: 0,
                application_error_code: 0,
            },
            Frame::Stream(StreamFrame {
                stream_id: 0,
                offset: 0,
                fin: false,
                data: Vec::new(),
            }),
            Frame::MaxData { maximum_data: 0 },
            Frame::MaxStreamData {
                stream_id: 0,
                maximum_stream_data: 0,
            },
            Frame::MaxStreams {
                bidirectional: true,
                maximum_streams: 0,
            },
            Frame::DataBlocked { maximum_data: 0 },
            Frame::StreamDataBlocked {
                stream_id: 0,
                maximum_stream_data: 0,
            },
            Frame::StreamsBlocked {
                bidirectional: true,
                maximum_streams: 0,
            },
            Frame::NewConnectionId {
                sequence_number: 0,
                retire_prior_to: 0,
                connection_id: vec![1],
                stateless_reset_token: [0; 16],
            },
            Frame::RetireConnectionId { sequence_number: 0 },
            Frame::PathChallenge { data: [0; 8] },
        ];
        for frame in zero_and_one_rtt_frames {
            assert_permissions(frame, [false, false, true, true]);
        }

        let one_rtt_only_frames = [
            Frame::NewToken { token: Vec::new() },
            Frame::PathResponse { data: [0; 8] },
            Frame::HandshakeDone,
        ];
        for frame in one_rtt_only_frames {
            assert_permissions(frame, [false, false, false, true]);
        }
    }

    #[test]
    fn initial_handshake_done_is_rejected_before_state_mutation() {
        let mut conn = make_test_client();
        let state = conn.state();

        let error = conn
            .process_frame(PacketNumberSpace::Initial, Frame::HandshakeDone)
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
        assert_eq!(conn.state(), state);
    }

    #[test]
    fn crypto_reassembly_rejects_offsets_beyond_receive_window() {
        let mut conn = make_test_client();

        let error = conn
            .process_crypto_data(
                PacketNumberSpace::Initial,
                MAX_CRYPTO_REASSEMBLY_BYTES as u64,
                vec![0],
            )
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::CryptoBufferExceeded, _)
        ));
        assert!(conn.crypto_recv_buf[PacketNumberSpace::Initial as usize].is_empty());
    }

    #[test]
    fn crypto_reassembly_bounds_overlapping_allocations() {
        let mut conn = make_test_client();
        let idx = PacketNumberSpace::Initial as usize;

        conn.process_crypto_data(
            PacketNumberSpace::Initial,
            1,
            vec![0; MAX_CRYPTO_REASSEMBLY_BYTES / 2],
        )
        .unwrap();
        conn.process_crypto_data(
            PacketNumberSpace::Initial,
            2,
            vec![0; MAX_CRYPTO_REASSEMBLY_BYTES / 2],
        )
        .unwrap();

        let error = conn
            .process_crypto_data(PacketNumberSpace::Initial, 3, vec![0])
            .unwrap_err();
        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::CryptoBufferExceeded, _)
        ));
        assert_eq!(
            conn.crypto_recv_buffered_bytes[idx],
            MAX_CRYPTO_REASSEMBLY_BYTES
        );
        assert_eq!(conn.crypto_recv_buf[idx].len(), 2);
    }

    #[test]
    fn crypto_reassembly_bounds_tiny_chunk_overhead() {
        let mut conn = make_test_client();
        let idx = PacketNumberSpace::Initial as usize;

        for offset in 1..=MAX_CRYPTO_REASSEMBLY_CHUNKS as u64 {
            conn.process_crypto_data(PacketNumberSpace::Initial, offset, vec![0])
                .unwrap();
        }

        let error = conn
            .process_crypto_data(
                PacketNumberSpace::Initial,
                MAX_CRYPTO_REASSEMBLY_CHUNKS as u64 + 1,
                vec![0],
            )
            .unwrap_err();
        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::CryptoBufferExceeded, _)
        ));
        assert_eq!(
            conn.crypto_recv_buf[idx].len(),
            MAX_CRYPTO_REASSEMBLY_CHUNKS
        );
    }

    #[test]
    fn process_frame_max_streams_rejects_value_above_limit() {
        let mut conn = make_test_client();
        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::MaxStreams {
                    bidirectional: true,
                    maximum_streams: MAX_STREAMS_LIMIT + 1,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::FrameEncodingError, _)
        ));
    }

    #[test]
    fn process_frame_new_connection_id_rejects_invalid_retire_prior_to() {
        let mut conn = make_test_client();
        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::NewConnectionId {
                    sequence_number: 1,
                    retire_prior_to: 2,
                    connection_id: vec![0xaa, 0xbb, 0xcc, 0xdd],
                    stateless_reset_token: [0u8; 16],
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::FrameEncodingError, _)
        ));
    }

    #[test]
    fn process_frame_new_connection_id_enforces_advertised_active_limit() {
        let mut conn = make_test_client();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::NewConnectionId {
                sequence_number: 1,
                retire_prior_to: 0,
                connection_id: vec![0xaa, 0xbb, 0xcc, 0xdd],
                stateless_reset_token: [0x11; 16],
            },
        )
        .unwrap();

        let error = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::NewConnectionId {
                    sequence_number: 2,
                    retire_prior_to: 0,
                    connection_id: vec![0xde, 0xad, 0xbe, 0xef],
                    stateless_reset_token: [0x22; 16],
                },
            )
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ConnectionIdLimitError, _)
        ));
        assert_eq!(conn.cid_manager.active_peer_cid_count(), 2);
    }

    #[test]
    fn process_frame_new_connection_id_can_replace_retired_peer_cid_at_limit() {
        let mut conn = make_test_client();

        for (sequence_number, retire_prior_to) in [(1, 0), (2, 1)] {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::NewConnectionId {
                    sequence_number,
                    retire_prior_to,
                    connection_id: vec![sequence_number as u8; 4],
                    stateless_reset_token: [sequence_number as u8; 16],
                },
            )
            .unwrap();
        }

        assert_eq!(conn.cid_manager.active_peer_cid_count(), 2);
    }

    #[test]
    fn process_frame_new_connection_id_rejects_empty_cid() {
        let mut conn = make_test_client();
        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::NewConnectionId {
                    sequence_number: 1,
                    retire_prior_to: 0,
                    connection_id: vec![],
                    stateless_reset_token: [0u8; 16],
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::FrameEncodingError, _)
        ));
    }

    #[test]
    fn process_frame_stop_sending_unknown_stream_errors() {
        let mut conn = make_test_client();
        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::StopSending {
                    stream_id: 0,
                    application_error_code: 7,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
    }

    #[test]
    fn process_frame_stop_sending_accepts_unknown_peer_initiated_bidi_stream() {
        let mut conn = make_test_client();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::StopSending {
                stream_id: 1,
                application_error_code: 7,
            },
        )
        .unwrap();

        let stream = conn.streams.get(1).unwrap();
        assert_eq!(stream.send, Some(SendState::ResetSent));
        assert!(matches!(
            conn.pending_frames.back(),
            Some((
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id: 1,
                    application_error_code: 7,
                    final_size: 0,
                },
            ))
        ));
    }

    #[test]
    fn process_frame_stop_sending_discards_queued_stream_data() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.stream_send(stream_id, b"obsolete", false).unwrap();
        conn.pending_frames.push_back((
            PacketNumberSpace::ApplicationData,
            Frame::StreamDataBlocked {
                stream_id,
                maximum_stream_data: 8,
            },
        ));

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::StopSending {
                stream_id,
                application_error_code: 7,
            },
        )
        .unwrap();

        assert_eq!(
            conn.streams.get(stream_id).unwrap().send,
            Some(SendState::ResetSent)
        );
        assert!(!conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::Stream(stream) if stream.stream_id == stream_id
        ) || matches!(
            frame,
            Frame::StreamDataBlocked {
                stream_id: queued_stream_id,
                ..
            } if *queued_stream_id == stream_id
        )));
        assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::ResetStream {
                stream_id: queued_stream_id,
                application_error_code: 7,
                ..
            } if *queued_stream_id == stream_id
        )));
    }

    #[test]
    fn process_frame_new_connection_id_conflicting_duplicate_is_protocol_violation() {
        let mut conn = make_test_client();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::NewConnectionId {
                sequence_number: 1,
                retire_prior_to: 0,
                connection_id: vec![0xaa, 0xbb, 0xcc, 0xdd],
                stateless_reset_token: [0x11; 16],
            },
        )
        .unwrap();

        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::NewConnectionId {
                    sequence_number: 1,
                    retire_prior_to: 0,
                    connection_id: vec![0xde, 0xad, 0xbe, 0xef],
                    stateless_reset_token: [0x22; 16],
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
    }

    #[test]
    fn process_frame_stream_transitions_to_data_recvd_when_final_range_complete() {
        let mut conn = make_test_client();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: 1,
                offset: 0,
                fin: true,
                data: b"data".to_vec(),
            }),
        )
        .unwrap();

        let stream = conn.streams.get(1).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRecvd));
        assert_eq!(stream.final_size, Some(4));

        let mut buf = [0u8; 8];
        let (n, fin) = conn.stream_recv(1, &mut buf).unwrap();
        assert_eq!(n, 4);
        assert!(fin);
        assert_eq!(&buf[..n], b"data");
        assert_eq!(conn.streams.get(1).unwrap().recv, Some(RecvState::DataRead));
    }

    #[test]
    fn process_frame_max_data_updates_flow_control() {
        let mut conn = make_test_client();
        let old_window = conn.flow_control.send_window();
        let frame = Frame::MaxData {
            maximum_data: 999_999,
        };
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();
        // Send window should increase after MAX_DATA
        assert!(conn.flow_control.send_window() >= old_window);
    }

    #[test]
    fn process_frame_ping_is_noop() {
        let mut conn = make_test_client();
        let result = conn.process_frame(PacketNumberSpace::ApplicationData, Frame::Ping);
        assert!(result.is_ok());
    }

    #[test]
    fn process_frame_padding_is_noop() {
        let mut conn = make_test_client();
        let result = conn.process_frame(PacketNumberSpace::ApplicationData, Frame::Padding);
        assert!(result.is_ok());
    }

    // ---- process_frame tests for ResetStream, Stream data, NewConnectionId, HandshakeDone ----

    #[test]
    fn process_frame_reset_stream() {
        let mut conn = make_test_client();
        // Accept a remote-initiated bidi stream first
        let sid = 1; // server-initiated bidi
        conn.streams.accept_stream(sid).unwrap();

        let frame = Frame::ResetStream {
            stream_id: sid,
            application_error_code: 42,
            final_size: 100,
        };
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.final_size, Some(100));
        assert_eq!(stream.reset_error_code, Some(42));
        assert_eq!(stream.recv, Some(RecvState::ResetRecvd));
        assert!(stream.recv_buf.is_empty());
    }

    #[test]
    fn reordered_stream_after_reset_is_not_buffered_or_rediscovered_after_consumption() {
        let mut conn = make_test_client();
        let sid = 1; // peer-initiated bidirectional stream
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 5,
            },
        )
        .unwrap();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: false,
                data: b"hello".to_vec(),
            }),
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRecvd));
        assert!(stream.recv_buf.is_empty());
        assert_eq!(conn.accept_incoming_bidi(), Some(sid));

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamReset(42))
        ));
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert!(stream.recv_buf.is_empty());
        assert_eq!(conn.accept_incoming_bidi(), None);

        conn.streams.get_mut(sid).unwrap().send = Some(SendState::DataRecvd);
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.get(sid).is_none());
        assert_eq!(conn.accept_incoming_bidi(), None);
    }

    #[test]
    fn repeated_reset_stream_preserves_the_first_unread_application_code() {
        let mut conn = make_test_client();
        let sid = 1;
        for application_error_code in [42, 99] {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id: sid,
                    application_error_code,
                    final_size: 0,
                },
            )
            .unwrap();
        }

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamReset(42))
        ));
    }

    #[test]
    fn reset_after_fin_preserves_unread_stream_data() {
        let mut conn = make_test_client();
        let sid = 1;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: true,
                data: b"done".to_vec(),
            }),
        )
        .unwrap();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 4,
            },
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRecvd));
        assert_eq!(stream.reset_error_code, None);
        assert_eq!(
            stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
            Some(b"done".as_slice())
        );

        let mut buf = [0u8; 8];
        let (read, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(&buf[..read], b"done");
        assert!(fin);
    }

    #[test]
    fn reset_after_data_read_does_not_block_stream_retirement() {
        let mut conn = make_test_client();
        let sid = 1;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: true,
                data: Vec::new(),
            }),
        )
        .unwrap();
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, true));
        conn.streams.get_mut(sid).unwrap().send = Some(SendState::DataRecvd);

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRead));
        assert_eq!(stream.reset_error_code, None);
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.take_max_streams_updates().0.is_some());
    }

    #[test]
    fn stream_recv_reports_reset_stream_error_code() {
        let mut conn = make_test_client();
        let sid = 1;
        conn.streams.accept_stream(sid).unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 100,
            },
        )
        .unwrap();

        let err = conn.stream_recv(sid, &mut [0u8; 8]).unwrap_err();
        assert!(matches!(err, QuicError::StreamReset(42)));
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn abandoned_peer_reset_is_immediately_retired_and_replenishes_stream_credit() {
        let mut conn = make_test_client();
        let sid = 3; // server-initiated unidirectional stream
        conn.streams.accept_stream(sid).unwrap();
        assert!(conn.abandon_stream(sid, 0x10c).unwrap());
        assert_eq!(conn.accept_incoming_uni(), None);
        assert!(!conn.incoming_uni_stream_ids().contains(&sid));

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert_eq!(stream.reset_error_code, None);
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert_eq!(
            conn.streams.take_max_streams_updates().1,
            Some(DEFAULT_INITIAL_MAX_STREAMS_UNI + 1)
        );
        assert!(conn.drain_retired_stream_errors().is_empty());
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn abandoning_a_live_peer_reset_discards_its_notice_and_replenishes_stream_credit() {
        let mut conn = make_test_client();
        let sid = 3; // server-initiated unidirectional stream
        conn.streams.accept_stream(sid).unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRecvd));
        assert_eq!(stream.reset_error_code, Some(42));
        assert!(conn.is_stream_receive_active(sid));

        assert!(conn.abandon_stream(sid, 0x10c).unwrap());
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert_eq!(stream.reset_error_code, None);
        assert_eq!(stream.local_cancel_error_code, None);
        assert!(stream.discard_receive_notifications);
        assert!(!conn.is_stream_receive_active(sid));
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));

        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert_eq!(
            conn.streams.take_max_streams_updates().1,
            Some(DEFAULT_INITIAL_MAX_STREAMS_UNI + 1)
        );
        assert!(conn.drain_retired_stream_errors().is_empty());
    }

    #[test]
    fn abandoned_peer_fin_is_immediately_retired_and_replenishes_stream_credit() {
        let mut conn = make_test_client();
        let sid = 3; // server-initiated unidirectional stream
        conn.streams.accept_stream(sid).unwrap();
        assert!(conn.abandon_stream(sid, 0x10c).unwrap());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: true,
                data: Vec::new(),
            }),
        )
        .unwrap();

        assert_eq!(conn.streams.get(sid).unwrap().final_size, Some(0));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert_eq!(
            conn.streams.take_max_streams_updates().1,
            Some(DEFAULT_INITIAL_MAX_STREAMS_UNI + 1)
        );
        assert!(conn.drain_retired_stream_errors().is_empty());
        assert!(!conn.is_stream_receive_active(sid));
    }

    #[test]
    fn cancelling_an_already_retired_stream_preserves_its_peer_reset_notice() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();
        assert!(!conn.cancel_stream(sid, 0x10c).unwrap());
        assert_eq!(conn.streams.gc_closed_streams(), 1);

        assert!(!conn.cancel_stream(sid, 7).unwrap());
        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamReset(42))
        ));
        assert!(conn.drain_retired_stream_errors().is_empty());
    }

    #[test]
    fn abandoning_an_already_retired_stream_discards_its_peer_reset_notice() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();
        assert!(!conn.cancel_stream(sid, 0x10c).unwrap());
        assert_eq!(conn.streams.gc_closed_streams(), 1);

        assert!(conn.abandon_stream(sid, 7).unwrap());
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
        assert!(conn.drain_retired_stream_errors().is_empty());
        assert!(!conn.abandon_stream(sid, 7).unwrap());
    }

    #[test]
    fn abandoned_bidirectional_stream_waits_for_its_send_side_before_retirement() {
        let mut conn = make_connected_test_client();
        let sid = conn.open_bidi_stream().unwrap();
        assert!(conn.abandon_stream(sid, 0x10c).unwrap());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert_eq!(stream.send, Some(SendState::ResetSent));
        assert_eq!(conn.streams.gc_closed_streams(), 0);
        assert!(conn.is_stream_active(sid));
        assert!(!conn.is_stream_receive_active(sid));
    }

    #[test]
    fn delivered_local_cancel_suppresses_a_later_peer_reset_notification() {
        let mut conn = make_connected_test_client();
        let sid = conn.open_bidi_stream().unwrap();
        conn.streams.get_mut(sid).unwrap().send = Some(SendState::DataRecvd);
        assert!(conn.cancel_stream(sid, 0x10c).unwrap());
        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamCancelled(0x10c))
        ));

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();

        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.drain_retired_stream_errors().is_empty());
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn completed_data_local_cancel_is_not_superseded_by_a_later_peer_reset() {
        let mut conn = make_connected_test_client();
        let sid = 1; // peer-initiated bidirectional stream
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: true,
                data: b"done".to_vec(),
            }),
        )
        .unwrap();
        assert_eq!(
            conn.streams.get(sid).unwrap().recv,
            Some(RecvState::DataRecvd)
        );

        assert!(conn.cancel_stream(sid, 0x10c).unwrap());
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 4,
            },
        )
        .unwrap();

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamCancelled(0x10c))
        ));
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
    }

    #[test]
    fn cancellation_closes_for_data_received_without_a_final_size() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams.get_mut(sid).unwrap().recv = Some(RecvState::DataRecvd);

        assert!(matches!(
            conn.cancel_stream(sid, 0x10c),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_internal_transport_close(&conn);
    }

    #[test]
    fn abandonment_closes_when_terminal_suppression_rejects_data_read() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams.get_mut(sid).unwrap().recv = Some(RecvState::DataRead);

        assert!(matches!(
            conn.abandon_stream(sid, 0x10c),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_internal_transport_close(&conn);
    }

    #[test]
    fn cancellation_closes_when_receive_transition_rejects_data_read() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams.get_mut(sid).unwrap().recv = Some(RecvState::DataRead);

        assert!(matches!(
            conn.cancel_stream(sid, 0x10c),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_internal_transport_close(&conn);
    }

    #[test]
    fn stream_recv_terminalizes_a_discarded_reset_without_an_error_code() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.reset_error_code = None;
            stream.discard_receive_notifications = true;
        }

        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
        assert_eq!(
            conn.streams.get(sid).unwrap().recv,
            Some(RecvState::ResetRead)
        );
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.take_max_streams_updates().1.is_some());
    }

    #[test]
    fn stream_recv_closes_for_an_undiscarded_reset_without_an_error_code() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
        }

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(conn.state(), ConnectionState::Closing);
        assert!(conn.closing_response_pending);
        assert!(conn.closing_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::ConnectionClose {
                is_transport: true,
                error_code,
                reason,
                ..
            } if *error_code == TransportErrorCode::InternalError.to_u64()
                && reason.is_empty()
        )));
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::ResetRecvd));
        assert!(stream.reset_error_code.is_none());
        assert!(stream.local_cancel_error_code.is_none());
        assert!(!stream.discard_receive_notifications);
    }

    #[test]
    fn stream_recv_internal_failure_without_keys_abandons_locally() {
        let mut conn = make_test_client();
        conn.keys = PacketKeys::new();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
        }

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(conn.state(), ConnectionState::Closed);
        assert!(!conn.closing_response_pending);
        assert!(conn.closing_frames.is_empty());
    }

    #[test]
    fn discarded_reset_without_final_size_is_receive_terminal_but_not_gc_eligible() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.discard_receive_notifications = true;
        }

        assert!(!conn.is_stream_receive_active(sid));
        assert_eq!(conn.streams.gc_closed_streams(), 0);
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
        assert_eq!(
            conn.streams.get(sid).unwrap().recv,
            Some(RecvState::ResetRead)
        );
        assert_eq!(conn.streams.gc_closed_streams(), 0);
    }

    #[test]
    fn gc_retires_discarded_reset_received_without_reader_reentry() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.discard_receive_notifications = true;
        }

        assert!(!conn.is_stream_receive_active(sid));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert_eq!(
            conn.streams.take_max_streams_updates().1,
            Some(DEFAULT_INITIAL_MAX_STREAMS_UNI + 1)
        );
        assert!(conn.drain_retired_stream_errors().is_empty());
    }

    #[test]
    fn public_receive_snapshot_exposes_read_only_lifecycle_details() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();
        assert_eq!(
            conn.inspect_stream_receive(sid),
            Some(StreamReceiveSnapshot {
                read_offset: 0,
                state: Some(StreamReceiveState::Receiving),
                pending_peer_reset_error_code: None,
                pending_local_cancel_error_code: None,
                notifications_discarded: false,
                ended_abnormally: false,
            })
        );
        assert!(conn.cancel_stream(sid, 0x10c).unwrap());
        assert_eq!(
            conn.inspect_stream_receive(sid),
            Some(StreamReceiveSnapshot {
                read_offset: 0,
                state: Some(StreamReceiveState::ResetRead),
                pending_peer_reset_error_code: None,
                pending_local_cancel_error_code: Some(0x10c),
                notifications_discarded: false,
                ended_abnormally: true,
            })
        );
        let cancelled = conn.inspect_stream_receive(sid).unwrap();
        assert_eq!(cancelled.state(), Some(StreamReceiveState::ResetRead));
        assert_eq!(cancelled.pending_peer_reset_error_code(), None);
        assert_eq!(cancelled.pending_local_cancel_error_code(), Some(0x10c));
        assert!(!cancelled.notifications_discarded());
        assert!(cancelled.ended_abnormally());

        assert!(conn.abandon_stream(sid, 0x10c).unwrap());
        assert_eq!(
            conn.inspect_stream_receive(sid),
            Some(StreamReceiveSnapshot {
                read_offset: 0,
                state: Some(StreamReceiveState::ResetRead),
                pending_peer_reset_error_code: None,
                pending_local_cancel_error_code: None,
                notifications_discarded: true,
                ended_abnormally: true,
            })
        );

        let send_only = conn.open_uni_stream().unwrap();
        assert_eq!(
            conn.inspect_stream_receive(send_only).unwrap().state(),
            None
        );
        assert_eq!(conn.inspect_stream_receive(999), None);

        let discarded_data = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(discarded_data).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(0);
        }
        assert!(conn.cancel_stream(discarded_data, 0x10e).unwrap());
        let snapshot = conn.inspect_stream_receive(discarded_data).unwrap();
        assert_eq!(snapshot.state(), Some(StreamReceiveState::DataRead));
        assert!(snapshot.ended_abnormally());
    }

    #[test]
    fn public_receive_state_maps_every_transport_state() {
        let cases = [
            (RecvState::Recv, StreamReceiveState::Receiving),
            (RecvState::SizeKnown, StreamReceiveState::SizeKnown),
            (RecvState::DataRecvd, StreamReceiveState::DataReceived),
            (RecvState::ResetRecvd, StreamReceiveState::ResetReceived),
            (RecvState::DataRead, StreamReceiveState::DataRead),
            (RecvState::ResetRead, StreamReceiveState::ResetRead),
        ];

        for (transport, public) in cases {
            assert_eq!(StreamReceiveState::from(transport), public);
        }
    }

    #[test]
    fn public_receive_snapshot_observes_peer_driven_intermediate_states() {
        let mut conn = make_test_client();

        let size_known = 1;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: size_known,
                offset: 2,
                fin: true,
                data: b"cd".to_vec(),
            }),
        )
        .unwrap();
        assert_eq!(
            conn.inspect_stream_receive(size_known).unwrap().state(),
            Some(StreamReceiveState::SizeKnown)
        );

        let data_received = 5;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: data_received,
                offset: 0,
                fin: true,
                data: b"done".to_vec(),
            }),
        )
        .unwrap();
        assert_eq!(
            conn.inspect_stream_receive(data_received).unwrap().state(),
            Some(StreamReceiveState::DataReceived)
        );

        let reset_received = 9;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: reset_received,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();
        let snapshot = conn.inspect_stream_receive(reset_received).unwrap();
        assert_eq!(snapshot.state(), Some(StreamReceiveState::ResetReceived));
        assert_eq!(snapshot.pending_peer_reset_error_code(), Some(42));
        assert!(snapshot.ended_abnormally());
    }

    #[test]
    fn receive_outcome_classifies_live_and_unavailable_receive_sides() {
        let mut conn = make_test_client();
        let bidi = conn.open_bidi_stream().unwrap();
        let send_only = conn.open_uni_stream().unwrap();

        assert_eq!(
            conn.stream_receive_outcome(bidi).unwrap(),
            StreamReceiveOutcome::Active
        );
        assert_eq!(
            conn.stream_receive_outcome(send_only).unwrap(),
            StreamReceiveOutcome::Unavailable
        );
        assert_eq!(
            conn.stream_receive_outcome(999).unwrap(),
            StreamReceiveOutcome::Unavailable
        );
    }

    #[test]
    fn receive_liveness_tracks_live_and_retired_terminal_notifications() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        assert!(conn.cancel_stream(sid, 0x10c).unwrap());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 42,
                final_size: 0,
            },
        )
        .unwrap();

        assert!(conn.is_stream_receive_active(sid));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(!conn.is_stream_active(sid));
        assert!(conn.is_stream_receive_active(sid));
        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamReset(42))
        ));
        assert!(!conn.is_stream_receive_active(sid));
        assert!(!conn.is_stream_receive_active(7));
    }

    #[test]
    fn buffered_completed_data_keeps_the_receive_half_active() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(4);
            stream.recv_buf.insert(0, (*b"body").into());
        }

        assert!(conn.is_stream_receive_active(sid));
        let mut body = [0u8; 4];
        assert_eq!(conn.stream_recv(sid, &mut body).unwrap(), (4, true));
        assert_eq!(&body, b"body");
        assert!(!conn.is_stream_receive_active(sid));
    }

    #[test]
    fn stream_recv_validates_clean_fin_before_consuming_data() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(4);
            stream.recv_buf.insert(0, (*b"body").into());
            stream.receive_ended_abnormally = true;
        }
        let mut body = [0xaa; 4];

        assert!(matches!(
            conn.stream_recv(sid, &mut body),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(body, [0xaa; 4]);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRecvd));
        assert_eq!(stream.recv_offset, 0);
        assert_eq!(
            stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
            Some(&b"body"[..])
        );
        assert_eq!(conn.state(), ConnectionState::Closing);
    }

    #[test]
    fn stream_recv_rejects_an_offset_beyond_final_size_before_clean_eof() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(3);
            stream.recv_offset = 4;
            assert_eq!(
                QuicConnection::stream_has_received_all_data(stream),
                Err("read offset exceeds final size")
            );
        }
        let mut body = [0xaa; 1];

        assert!(matches!(
            conn.stream_recv(sid, &mut body),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(body, [0xaa]);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRecvd));
        assert_eq!(stream.recv_offset, 4);
        assert!(stream.recv_buf.is_empty());
        assert_eq!(conn.state(), ConnectionState::Closing);
    }

    #[test]
    fn receive_completion_rejects_buffered_coverage_beyond_final_size() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::SizeKnown);
            stream.final_size = Some(3);
            stream.recv_offset = 0;
            stream.recv_buf.insert(0, (*b"body").into());
            assert_eq!(
                QuicConnection::stream_has_received_all_data(stream),
                Err("buffered receive coverage exceeds final size")
            );
        }

        let error = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id: sid,
                    offset: 0,
                    fin: false,
                    data: Vec::new(),
                }),
            )
            .unwrap_err();
        assert!(matches!(error, QuicError::InternalInvariant { .. }));
        assert_eq!(conn.state(), ConnectionState::Closing);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::SizeKnown));
        assert_eq!(stream.final_size, Some(3));
        assert_eq!(
            stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
            Some(&b"body"[..])
        );
    }

    #[test]
    fn stream_recv_post_application_divergence_preserves_only_real_progress() {
        let mut without_progress = make_connected_test_client();
        assert!(matches!(
            without_progress.fail_stream_receive_after_progress(
                0,
                "zero-progress receive-plan divergence".to_string(),
            ),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_internal_transport_close(&without_progress);

        let mut with_progress = make_connected_test_client();
        assert_eq!(
            with_progress
                .fail_stream_receive_after_progress(
                    4,
                    "post-copy receive-plan divergence".to_string(),
                )
                .unwrap(),
            (4, false)
        );
        assert_internal_transport_close(&with_progress);
    }

    #[test]
    fn stream_recv_projection_matches_empty_segment_removal() {
        for buffer_len in [0, 1] {
            let mut conn = make_connected_test_client();
            let sid = 3;
            conn.streams.accept_stream(sid).unwrap();
            {
                let stream = conn.streams.get_mut(sid).unwrap();
                stream.recv = Some(RecvState::DataRecvd);
                stream.final_size = Some(0);
                stream.recv_buf.insert(0, Default::default());
            }
            let mut body = vec![0xaa; buffer_len];

            assert_eq!(conn.stream_recv(sid, &mut body).unwrap(), (0, true));
            assert!(body.iter().all(|byte| *byte == 0xaa));
            let stream = conn.streams.get(sid).unwrap();
            assert_eq!(stream.recv, Some(RecvState::DataRead));
            assert_eq!(stream.recv_offset, 0);
            assert!(stream.recv_buf.is_empty());
            assert_eq!(conn.state(), ConnectionState::Connected);
        }
    }

    #[test]
    fn stream_recv_projection_rejects_any_unvisited_buffer_entry() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(4);
            stream.recv_buf.insert(0, (*b"body").into());
            // This defensive stray segment is not part of the contiguous read
            // plan. Clean FIN must reject it through the range-based projection,
            // without assuming map cardinality, contiguous-key traversal
            // order, or the ordinary reassembly-coalescing invariant.
            stream.recv_buf.insert(8, (*b"stale").into());
        }
        let mut body = [0xaa; 4];

        assert!(matches!(
            conn.stream_recv(sid, &mut body),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(body, [0xaa; 4]);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv_offset, 0);
        assert_eq!(stream.recv_buf.len(), 2);
        assert_eq!(conn.state(), ConnectionState::Closing);
    }

    #[test]
    fn stream_recv_projection_rejects_a_contained_unvisited_buffer_entry() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(4);
            stream.recv_buf.insert(0, (*b"body").into());
            // This defensive overlapping entry lies inside the projected
            // [0, 4) range but can never become the traversal's next offset.
            stream.recv_buf.insert(2, (*b"x").into());
        }
        let mut body = [0xaa; 4];

        assert!(matches!(
            conn.stream_recv(sid, &mut body),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(body, [0xaa; 4]);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv_offset, 0);
        assert_eq!(stream.recv_buf.len(), 2);
        assert_eq!(conn.state(), ConnectionState::Closing);
    }

    #[test]
    fn stream_recv_full_buffer_does_not_count_an_unremoved_next_entry() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(4);
            stream.recv_buf.insert(0, (*b"body").into());
            // A defensive non-empty entry at the final offset is inspected
            // after the caller buffer fills, but the application loop cannot
            // remove it during this read. It must therefore make the
            // pre-mutation clean-drain proof fail.
            stream.recv_buf.insert(4, (*b"x").into());
        }
        let mut body = [0xaa; 4];

        assert!(matches!(
            conn.stream_recv(sid, &mut body),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(body, [0xaa; 4]);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv_offset, 0);
        assert_eq!(stream.recv_buf.len(), 2);
        assert_eq!(conn.state(), ConnectionState::Closing);
    }

    #[test]
    fn pending_stream_data_detects_both_frame_queues_and_their_drain() {
        let mut conn = make_connected_test_client();
        let targeted_sid = conn.open_bidi_stream().unwrap();
        let ordinary_sid = conn.open_bidi_stream().unwrap();
        conn.pending_targeted_frames.push_back((
            conn.peer_addr,
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: targeted_sid,
                offset: 0,
                fin: false,
                data: b"targeted".to_vec(),
            }),
        ));
        conn.pending_frames.push_back((
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: ordinary_sid,
                offset: 0,
                fin: false,
                data: b"ordinary".to_vec(),
            }),
        ));

        assert!(conn.has_pending_stream_data(targeted_sid));
        assert!(conn.has_pending_stream_data(ordinary_sid));
        assert!(!conn.has_pending_stream_data(ordinary_sid + 4));

        conn.pending_targeted_frames.clear();
        assert!(!conn.has_pending_stream_data(targeted_sid));
        assert!(conn.has_pending_stream_data(ordinary_sid));
        conn.pending_frames.clear();
        assert!(!conn.has_pending_stream_data(ordinary_sid));

        // A FIN without payload still requires a send after the body drains.
        assert_eq!(conn.stream_send(targeted_sid, &[], true).unwrap(), 0);
        assert!(conn.has_pending_stream_data(targeted_sid));
        assert!(!conn.has_pending_stream_data(ordinary_sid));
    }

    #[test]
    fn reordered_and_duplicated_stream_partitions_always_reach_clean_eof() {
        let segments: [(u64, &[u8], bool); 4] = [
            (0, b"ab", false),
            (2, b"cd", false),
            (4, b"ef", false),
            (6, b"gh", true),
        ];

        for first in 0..segments.len() {
            for second in 0..segments.len() {
                for third in 0..segments.len() {
                    for fourth in 0..segments.len() {
                        let order = [first, second, third, fourth];
                        if order.iter().copied().collect::<BTreeSet<_>>().len() != segments.len() {
                            continue;
                        }

                        let mut conn = make_connected_test_client();
                        let sid = 1; // peer-initiated bidirectional stream
                        for index in order {
                            let (offset, data, fin) = segments[index];
                            let frame = Frame::Stream(crate::frame::stream::StreamFrame {
                                stream_id: sid,
                                offset,
                                fin,
                                data: data.to_vec(),
                            });
                            // Exercise both arbitrary arrival order and an exact
                            // retransmission of every partition before delivery.
                            conn.process_frame(PacketNumberSpace::ApplicationData, frame.clone())
                                .unwrap();
                            conn.process_frame(PacketNumberSpace::ApplicationData, frame)
                                .unwrap();
                        }

                        let mut buf = [0u8; 8];
                        assert_eq!(
                            conn.stream_recv(sid, &mut buf).unwrap(),
                            (8, true),
                            "order {order:?} did not deliver a clean final read"
                        );
                        assert_eq!(&buf, b"abcdefgh", "order {order:?} changed payload");
                        assert_eq!(conn.state(), ConnectionState::Connected);
                        assert!(conn.streams.get(sid).unwrap().recv_buf.is_empty());
                        assert_eq!(
                            conn.stream_receive_outcome(sid).unwrap(),
                            StreamReceiveOutcome::CleanEof
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn arbitrary_overlapping_reassembly_with_interleaved_reads_reaches_clean_eof() {
        // The byte model is independent of the range index. Verify every
        // stored byte and every hole, including after trimming a partial read.
        fn check_ranges(conn: &QuicConnection, read: usize, model: &[Option<u8>], seed: u64) {
            let stream = conn.streams.get(1).unwrap();
            assert_eq!(stream.recv_offset as usize, read, "seed {seed}");
            let mut actual = vec![None; model.len() - read];
            let mut previous_end = None;
            for (&offset, data) in &stream.recv_buf {
                let start = offset as usize;
                assert!(start >= read && !data.is_empty(), "seed {seed}");
                assert!(previous_end.is_none_or(|end| end < start), "seed {seed}");
                previous_end = Some(start + data.len());
                for (index, &byte) in data.iter().enumerate() {
                    actual[start - read + index] = Some(byte);
                }
            }
            assert_eq!(actual, &model[read..], "seed {seed}");
        }

        fn next_random(state: &mut u64) -> u64 {
            *state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *state
        }

        // Deterministic property coverage for the clean-drain projection:
        // arbitrary valid overlaps, duplicates, arrival order, and reads
        // interleaved before the receive range is complete must never leave an
        // unvisited reassembly entry when final size becomes readable.
        for seed in 0..256u64 {
            let mut random = seed ^ 0xa076_1d64_78bd_642f;
            let payload_len = 1 + (next_random(&mut random) % 64) as usize;
            let payload: Vec<u8> = (0..payload_len)
                .map(|index| (index as u8).wrapping_mul(37).wrapping_add(seed as u8))
                .collect();
            let mut conn = make_connected_test_client();
            let sid = 1; // peer-initiated bidirectional stream

            // Advertise final size before the full range is available so the
            // generated reads exercise SizeKnown as well as DataRecvd.
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(crate::frame::stream::StreamFrame {
                    stream_id: sid,
                    offset: payload_len as u64,
                    fin: true,
                    data: Vec::new(),
                }),
            )
            .unwrap();

            let mut received = Vec::with_capacity(payload_len);
            let mut model = vec![None; payload_len];
            check_ranges(&conn, 0, &model, seed);
            let mut finished = false;
            for _ in 0..96 {
                let start = (next_random(&mut random) % payload_len as u64) as usize;
                let remaining = payload_len - start;
                let len = 1 + (next_random(&mut random) % remaining as u64) as usize;
                let frame = Frame::Stream(crate::frame::stream::StreamFrame {
                    stream_id: sid,
                    offset: start as u64,
                    fin: false,
                    data: payload[start..start + len].to_vec(),
                });
                conn.process_frame(PacketNumberSpace::ApplicationData, frame.clone())
                    .unwrap();
                for i in start..start + len {
                    model[i] = Some(payload[i]);
                }
                check_ranges(&conn, received.len(), &model, seed);
                if next_random(&mut random) >> 63 == 0 {
                    // Exercise exact retransmission after arbitrary overlap.
                    conn.process_frame(PacketNumberSpace::ApplicationData, frame)
                        .unwrap();
                    check_ranges(&conn, received.len(), &model, seed);
                }

                if next_random(&mut random) >> 63 == 0 {
                    let read_len = 1 + (next_random(&mut random) % 16) as usize;
                    let mut chunk = vec![0u8; read_len];
                    let (n, fin) = conn.stream_recv(sid, &mut chunk).unwrap();
                    let contiguous = model[received.len()..]
                        .iter()
                        .take_while(|b| b.is_some())
                        .count();
                    assert_eq!(n, contiguous.min(read_len), "seed {seed}");
                    received.extend_from_slice(&chunk[..n]);
                    check_ranges(&conn, received.len(), &model, seed);
                    assert_eq!(fin, received.len() == payload_len, "seed {seed}");
                    assert_eq!(
                        received.as_slice(),
                        &payload[..received.len()],
                        "seed {seed} changed the delivered prefix"
                    );
                    if fin {
                        finished = true;
                        break;
                    }
                }
            }

            if !finished {
                // One complete overlapping retransmission fills every gap;
                // Reassembly must trim prefixes the application already read.
                conn.process_frame(
                    PacketNumberSpace::ApplicationData,
                    Frame::Stream(crate::frame::stream::StreamFrame {
                        stream_id: sid,
                        offset: 0,
                        fin: false,
                        data: payload.clone(),
                    }),
                )
                .unwrap();
                for (byte, slot) in payload.iter().zip(&mut model) {
                    *slot = Some(*byte);
                }
                check_ranges(&conn, received.len(), &model, seed);

                while !finished {
                    let read_len = 1 + (next_random(&mut random) % 16) as usize;
                    let mut chunk = vec![0u8; read_len];
                    let (n, fin) = conn.stream_recv(sid, &mut chunk).unwrap();
                    assert!(n > 0 || fin, "seed {seed} stalled after full coverage");
                    received.extend_from_slice(&chunk[..n]);
                    check_ranges(&conn, received.len(), &model, seed);
                    assert_eq!(fin, received.len() == payload_len, "seed {seed}");
                    finished = fin;
                }
            }

            assert_eq!(received, payload, "seed {seed} changed the payload");
            assert_eq!(conn.state(), ConnectionState::Connected);
            let stream = conn.streams.get(sid).unwrap();
            assert_eq!(stream.recv, Some(RecvState::DataRead));
            assert!(stream.recv_buf.is_empty());
        }
    }

    #[test]
    fn receive_liveness_tracks_a_retired_local_cancel_notification() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        assert!(conn.cancel_stream(sid, 0x10c).unwrap());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: true,
                data: Vec::new(),
            }),
        )
        .unwrap();

        assert!(conn.is_stream_receive_active(sid));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(!conn.is_stream_active(sid));
        assert!(conn.is_stream_receive_active(sid));
        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamCancelled(0x10c))
        ));
        assert!(!conn.is_stream_receive_active(sid));
    }

    #[test]
    fn reset_received_without_a_peer_code_preserves_a_local_cancel_notice() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        {
            let stream = conn.streams.get_mut(sid).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.reset_error_code = None;
            stream.local_cancel_error_code = Some(0x10c);
        }

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamCancelled(0x10c))
        ));
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, false));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.take_max_streams_updates().1.is_some());
    }

    #[test]
    fn terminal_notification_suppression_failure_is_a_release_mode_error() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams.get_mut(sid).unwrap().reset_error_code = Some(42);

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(conn.state(), ConnectionState::Closing);
        assert!(conn.closing_response_pending);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(stream.reset_error_code, Some(42));
        assert!(!stream.discard_receive_notifications);
    }

    #[test]
    fn local_cancel_suppression_failure_preserves_the_notice_and_receive_state() {
        let mut conn = make_connected_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams.get_mut(sid).unwrap().local_cancel_error_code = Some(0x10c);

        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::InternalInvariant { .. })
        ));
        assert_eq!(conn.state(), ConnectionState::Closing);
        assert!(conn.closing_response_pending);
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(stream.local_cancel_error_code, Some(0x10c));
        assert!(!stream.discard_receive_notifications);
    }

    #[test]
    fn process_frame_stream_data_ingestion() {
        let mut conn = make_test_client();
        let sid = 1; // remote-initiated bidi

        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: false,
            data: b"hello".to_vec(),
        });
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        // Stream should be auto-accepted and data buffered
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv_buf.get(&0).unwrap(), b"hello");
    }

    #[test]
    fn process_frame_stream_data_with_fin() {
        let mut conn = make_test_client();
        let sid = 1;

        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: true,
            data: b"done".to_vec(),
        });
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.final_size, Some(4));
        assert_eq!(stream.recv, Some(RecvState::DataRecvd));
    }

    #[test]
    fn consumed_stream_retransmission_does_not_invalidate_clean_eof() {
        let mut conn = make_connected_test_client();
        let sid = 1; // peer-initiated bidirectional stream
        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: true,
            data: b"done".to_vec(),
        });

        conn.process_frame(PacketNumberSpace::ApplicationData, frame.clone())
            .unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(conn.stream_recv(sid, &mut buf).unwrap(), (4, true));
        assert_eq!(&buf[..4], b"done");

        // Abandonment suppresses further notifications but the independent
        // local send half remains ResetSent, so the stream is still live and
        // can receive an authenticated retransmission.
        assert!(conn.abandon_stream(sid, 0x10c).unwrap());
        assert!(conn.is_stream_active(sid));
        assert!(!conn.is_stream_receive_active(sid));

        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        assert_eq!(conn.state(), ConnectionState::Connected);
        assert!(conn.streams.get(sid).unwrap().recv_buf.is_empty());
        assert_eq!(
            conn.stream_receive_outcome(sid).unwrap(),
            StreamReceiveOutcome::CleanEof
        );
    }

    #[test]
    fn abandoned_data_received_stream_suppresses_late_reassembly() {
        let mut conn = make_connected_test_client();
        let sid = 1; // peer-initiated bidirectional stream
        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: true,
            data: b"done".to_vec(),
        });

        conn.process_frame(PacketNumberSpace::ApplicationData, frame.clone())
            .unwrap();
        assert_eq!(
            conn.streams.get(sid).unwrap().recv,
            Some(RecvState::DataRecvd)
        );

        assert!(conn.abandon_stream(sid, 0x10c).unwrap());
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRead));
        assert!(stream.receive_ended_abnormally);
        assert!(stream.recv_buf.is_empty());

        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRead));
        assert!(stream.recv_buf.is_empty());
        assert_eq!(
            conn.stream_receive_outcome(sid).unwrap(),
            StreamReceiveOutcome::Reset
        );
    }

    #[test]
    fn stream_reassembly_merges_at_capacity_and_preserves_first_arrival() {
        use crate::transport::stream_manager::MAX_STREAM_REASSEMBLY_RUNS as LIMIT;
        let mut conn = make_connected_test_client();
        let id = 1;
        fill_receive_runs(&mut conn, id, LIMIT);
        // Duplicates, a prepend and gap filling do not need another slot.
        receive_run(&mut conn, id, 2, &[9], false).unwrap();
        receive_run(&mut conn, id, 1, &[1], false).unwrap();
        let stream = conn.streams.get(id).unwrap();
        assert_eq!(stream.recv_buf.len(), LIMIT - 1);
        let end = (LIMIT * 2) as u64;
        receive_run(&mut conn, id, end, &[42], true).unwrap();
        assert_eq!(conn.streams.get(id).unwrap().recv_buf.len(), LIMIT);
        // Bridge all runs, including overlaps, in one insertion.
        receive_run(&mut conn, id, 0, &vec![1; LIMIT * 2], false).unwrap();
        assert_eq!(conn.streams.get(id).unwrap().recv_buf.len(), 1);
        let mut data = vec![0; LIMIT * 2 + 1];
        assert_eq!(conn.stream_recv(id, &mut data[..5]).unwrap(), (5, false));
        assert_eq!(
            conn.stream_recv(id, &mut data[5..]).unwrap(),
            (data.len() - 5, true)
        );
        assert!(data[..LIMIT * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|c| *c == [0, 1]));
        assert_eq!(data[LIMIT * 2], 42);
    }

    fn receive_run(
        conn: &mut QuicConnection,
        id: u64,
        offset: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), QuicError> {
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: id,
                offset,
                fin,
                data: data.to_vec(),
            }),
        )
    }

    fn fill_receive_runs(conn: &mut QuicConnection, id: u64, count: usize) {
        for i in 0..count {
            receive_run(conn, id, (i * 2) as u64, &[0], false).unwrap();
        }
    }

    #[test]
    fn aggregate_credit_error_precedes_reassembly_capacity() {
        use crate::transport::stream_manager::MAX_STREAM_REASSEMBLY_RUNS as LIMIT;
        let mut conn = make_connected_test_client();
        let offset = (LIMIT * 2) as u64;
        conn.flow_control = ConnectionFlowControl::new(0, offset);
        fill_receive_runs(&mut conn, 1, LIMIT);
        let error = receive_run(&mut conn, 1, offset, &[1], true).unwrap_err();
        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::FlowControlError, _)
        ));
        let stream = conn.streams.get(1).unwrap();
        assert_eq!(stream.final_size, None);
        assert_eq!(stream.recv_buf.len(), LIMIT);
        assert_eq!(stream.flow_control.received_delta_to(offset + 1), 2);
        // A contiguous byte can still use the last byte of aggregate credit.
        receive_run(&mut conn, 1, offset - 1, &[1], true).unwrap();
        assert!(!conn.flow_control.can_receive(1));
    }

    #[test]
    fn stream_reassembly_rejects_extra_run_before_committing_fin_or_credit() {
        use crate::transport::stream_manager::MAX_STREAM_REASSEMBLY_RUNS as LIMIT;
        let mut conn = make_connected_test_client();
        fill_receive_runs(&mut conn, 1, LIMIT);
        let offset = (LIMIT * 2) as u64;
        let error = receive_run(&mut conn, 1, offset, &[1], true).unwrap_err();
        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::InternalError, _)
        ));
        assert_internal_transport_close(&conn);
        let stream = conn.streams.get(1).unwrap();
        assert_eq!(stream.final_size, None);
        assert_eq!(stream.flow_control.received_delta_to(offset + 1), 2);
        assert_eq!(stream.recv_buf.len(), LIMIT);
    }

    #[test]
    fn connection_reassembly_releases_capacity_on_read_reset_and_abandonment() {
        use crate::transport::stream_manager::{
            MAX_CONNECTION_REASSEMBLY_RUNS as TOTAL, MAX_STREAM_REASSEMBLY_RUNS as LIMIT,
        };
        let mut conn = make_connected_test_client();
        let count = TOTAL / LIMIT;
        for i in 0..count {
            fill_receive_runs(&mut conn, 1 + 4 * i as u64, LIMIT);
        }
        let next = 1 + 4 * count as u64;
        // Release one slot by reading, then an entire stream by each
        // discard path. Refill each allowance before checking the cap.
        assert_eq!(conn.stream_recv(1, &mut [0]).unwrap(), (1, false));
        receive_run(&mut conn, next, 0, &[0], false).unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: 5,
                application_error_code: 1,
                final_size: (2 * LIMIT - 1) as u64,
            },
        )
        .unwrap();
        fill_receive_runs(&mut conn, next + 4, LIMIT);
        conn.abandon_stream_receive(9, 1).unwrap();
        fill_receive_runs(&mut conn, next + 8, LIMIT);
        assert!(matches!(
            receive_run(&mut conn, next, 2, &[1], false),
            Err(QuicError::Transport(TransportErrorCode::InternalError, _))
        ));
        assert_eq!(conn.streams.get(next).unwrap().recv_buf.len(), 1);
        assert_internal_transport_close(&conn);
    }

    #[test]
    fn stream_reassembly_reverse_order_keeps_one_run_through_partial_reads() {
        let mut conn = make_connected_test_client();
        let body: Vec<_> = (0..4096).map(|i| (i % 251) as u8).collect();
        for i in (0..body.len()).rev() {
            receive_run(&mut conn, 1, i as u64, &body[i..i + 1], i + 1 == body.len()).unwrap();
            assert_eq!(conn.streams.get(1).unwrap().recv_buf.len(), 1);
        }
        let mut out = vec![0; body.len()];
        let mut copied = 0;
        for chunk in out.chunks_mut(37) {
            copied += chunk.len();
            assert_eq!(
                conn.stream_recv(1, chunk).unwrap(),
                (chunk.len(), copied == body.len())
            );
        }
        assert_eq!(out, body);
    }

    #[test]
    fn process_frame_stream_data_merges_overlapping_segments() {
        let mut conn = make_test_client();
        let sid = 1;

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: false,
                data: b"hello".to_vec(),
            }),
        )
        .unwrap();
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 2,
                fin: false,
                data: b"llo world".to_vec(),
            }),
        )
        .unwrap();

        let mut buf = [0u8; 32];
        let (n, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(n, 11);
        assert!(!fin);
        assert_eq!(&buf[..n], b"hello world");
    }

    #[test]
    fn stream_recv_preserves_partial_remainder_on_same_offset_retransmit() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"abcdefghi").into());
        stream.recv = Some(RecvState::Recv);

        let mut buf = [0u8; 3];
        let (n, fin) = conn.stream_recv(sid, &mut buf).unwrap();
        assert_eq!(n, 3);
        assert!(!fin);
        assert_eq!(&buf[..n], b"abc");

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 3,
                fin: false,
                data: b"def".to_vec(),
            }),
        )
        .unwrap();

        let mut tail = [0u8; 16];
        let (n, fin) = conn.stream_recv(sid, &mut tail).unwrap();
        assert_eq!(n, 6);
        assert!(!fin);
        assert_eq!(&tail[..n], b"defghi");
    }

    #[test]
    fn stream_retransmission_straddling_recv_offset_preserves_the_unread_suffix() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"abcdefghi").into());
        stream.recv = Some(RecvState::Recv);

        let mut prefix = [0u8; 3];
        let (n, fin) = conn.stream_recv(sid, &mut prefix).unwrap();
        assert_eq!((n, fin), (3, false));
        assert_eq!(&prefix, b"abc");

        // This duplicate spans the consumed [0, 3) range and the still-unread
        // [3, 9) suffix. Reassembly must trim the prefix before overlap
        // coalescing, or the existing suffix can move back to key zero and
        // become unreachable from recv_offset.
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: false,
                data: b"abcdefghi".to_vec(),
            }),
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv_offset, 3);
        assert_eq!(
            stream.recv_buf.get(&3).cloned().map(Vec::from).as_deref(),
            Some(&b"defghi"[..])
        );
        assert_eq!(stream.recv_buf.len(), 1);

        let mut tail = [0u8; 16];
        let (n, fin) = conn.stream_recv(sid, &mut tail).unwrap();
        assert_eq!((n, fin), (6, false));
        assert_eq!(&tail[..n], b"defghi");
    }

    #[test]
    fn fully_consumed_stream_retransmission_does_not_recreate_buffered_data() {
        let mut conn = make_test_client();
        let sid = conn.open_bidi_stream().unwrap();

        let stream = conn.streams.get_mut(sid).unwrap();
        stream.recv_buf.insert(0, (*b"abcdefghi").into());
        stream.recv = Some(RecvState::Recv);

        let mut consumed = [0u8; 9];
        let (n, fin) = conn.stream_recv(sid, &mut consumed).unwrap();
        assert_eq!((n, fin), (9, false));
        assert_eq!(&consumed, b"abcdefghi");

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: false,
                data: b"abcdefghi".to_vec(),
            }),
        )
        .unwrap();

        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(stream.recv_offset, 9);
        assert!(stream.recv_buf.is_empty());
    }

    #[test]
    fn process_frame_stream_data_rejects_send_only_stream() {
        let mut conn = make_test_client();
        let sid = conn.open_uni_stream().unwrap(); // local uni is send-only

        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: false,
            data: b"invalid".to_vec(),
        });

        let err = conn
            .process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
    }

    #[test]
    fn process_frame_reset_stream_rejects_send_only_stream() {
        let mut conn = make_test_client();
        let sid = conn.open_uni_stream().unwrap(); // local uni is send-only

        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id: sid,
                    application_error_code: 42,
                    final_size: 0,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
    }

    #[test]
    fn process_frame_stream_data_creates_implicit_lower_remote_streams() {
        let mut conn = make_test_client();
        let sid = 9; // server-initiated bidi, implicitly opens 1 and 5 too

        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: false,
            data: b"hello".to_vec(),
        });
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        assert!(conn.streams.get(1).is_some());
        assert!(conn.streams.get(5).is_some());
        assert!(conn.streams.get(9).is_some());
    }

    #[test]
    fn process_frame_stream_data_enforces_remote_stream_limit() {
        let mut conn = make_test_client();
        conn.streams = StreamManager::new(Side::Client, 1, 100, DEFAULT_INITIAL_MAX_STREAM_DATA);

        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: 5, // second server-initiated bidi stream
            offset: 0,
            fin: false,
            data: b"hello".to_vec(),
        });

        let err = conn
            .process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamLimitError, _)
        ));
    }

    #[test]
    fn process_frame_new_connection_id() {
        let mut conn = make_test_client();
        let frame = Frame::NewConnectionId {
            sequence_number: 1,
            retire_prior_to: 0,
            connection_id: vec![0xaa, 0xbb, 0xcc, 0xdd],
            stateless_reset_token: [0u8; 16],
        };
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();
        // Peer CID should still be the original (seq 0), but the new one is stored
    }

    #[test]
    fn process_frame_new_token_client_caches_latest_token() {
        let mut conn = make_test_client();
        let token_cache: ClientTokenCache = Arc::new(Mutex::new(HashMap::new()));
        let cache_key = "localhost:h3".to_string();
        conn.peer_transport_parameter_cache_key = Some(cache_key.clone());
        conn.client_token_cache = Some(token_cache.clone());
        conn.retry_token = vec![0x01, 0x02];

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::NewToken {
                token: vec![0xaa, 0xbb, 0xcc],
            },
        )
        .unwrap();

        assert_eq!(conn.retry_token, vec![0xaa, 0xbb, 0xcc]);
        assert_eq!(
            token_cache.lock().unwrap().get(&cache_key).cloned(),
            Some(vec![0xaa, 0xbb, 0xcc])
        );
    }

    #[test]
    fn process_frame_new_token_server_is_protocol_violation() {
        let mut conn = make_test_client();
        conn.side = Side::Server;

        let err = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::NewToken {
                    token: vec![0xaa, 0xbb, 0xcc],
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
    }

    #[test]
    fn queue_new_token_frame_server_queues_token_once() {
        let mut conn = make_test_client();
        enable_application_data(&mut conn);
        conn.side = Side::Server;
        conn.new_token_secret = Some([0x33; 32]);

        conn.queue_new_token_frame();
        conn.queue_new_token_frame();

        let new_tokens: Vec<Vec<u8>> = conn
            .pending_frames
            .iter()
            .filter_map(|(space, frame)| match (space, frame) {
                (&PacketNumberSpace::ApplicationData, Frame::NewToken { token }) => {
                    Some(token.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(new_tokens.len(), 1);
        assert!(retry::validate_new_token(&new_tokens[0], &conn.peer_addr, &[0x33; 32]).unwrap());
    }

    #[test]
    fn retire_connection_id_for_active_local_cid_issues_replacement() {
        let mut conn = make_connected_test_client();
        conn.peer_active_connection_id_limit = 2;

        conn.generate_connection_id_updates().unwrap();
        conn.pending_frames.clear();

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::RetireConnectionId { sequence_number: 0 },
        )
        .unwrap();

        conn.generate_connection_id_updates().unwrap();

        assert!(conn.pending_frames.iter().any(|(_, frame)| matches!(
            frame,
            Frame::NewConnectionId {
                sequence_number,
                retire_prior_to: 1,
                ..
            } if *sequence_number > 0
        )));
    }

    #[test]
    fn retire_connection_id_rejects_carrying_packet_dcid() {
        let mut conn = make_connected_test_client();
        let packet_dcid = conn.cid_manager.primary_local_cid().clone();
        let peer_addr = conn.peer_addr;

        let error = conn
            .process_frame_from_packet(
                PacketNumberSpace::ApplicationData,
                ReceivedPacketKind::OneRtt,
                Frame::RetireConnectionId { sequence_number: 0 },
                peer_addr,
                Some(&packet_dcid),
            )
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
        assert_eq!(
            conn.cid_manager.primary_local_cid().as_slice(),
            packet_dcid.as_slice()
        );
    }

    #[test]
    fn process_frame_handshake_done_client() {
        let mut conn = make_test_client();
        // Set state to Handshake first (as would be the case in real flow)
        enable_handshake_data(&mut conn);
        let handshake_idx = PacketNumberSpace::Handshake as usize;
        conn.ack_needed[handshake_idx] = true;
        conn.recv_pn_ranges[handshake_idx].push((1, 1));
        conn.pending_frames
            .push_back((PacketNumberSpace::Handshake, Frame::Ping));

        conn.process_frame(PacketNumberSpace::ApplicationData, Frame::HandshakeDone)
            .unwrap();
        assert_eq!(conn.state(), ConnectionState::Connected);
        assert!(conn.handshake_confirmed);
        assert!(conn.keys.get(PacketNumberSpace::Handshake).is_none());
        assert!(!conn.ack_needed[handshake_idx]);
        assert!(conn.recv_pn_ranges[handshake_idx].is_empty());
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(space, _)| *space == PacketNumberSpace::Handshake));
    }

    #[test]
    fn process_frame_handshake_done_server_is_protocol_violation() {
        let mut conn = make_connected_test_client();
        conn.side = Side::Server;
        let state = conn.state();

        let error = conn
            .process_frame(PacketNumberSpace::ApplicationData, Frame::HandshakeDone)
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
        assert_eq!(conn.state(), state);
        assert!(!conn.handshake_confirmed);
    }

    #[test]
    fn server_waits_for_tls_completion_before_confirming_handshake() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        enable_application_data(&mut conn);
        assert!(conn.tls.is_handshaking());

        conn.maybe_confirm_server_handshake();

        assert!(!conn.handshake_confirmed);
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(_, frame)| matches!(frame, Frame::HandshakeDone)));
    }

    #[test]
    fn server_tls_completion_confirms_handshake_and_queues_signals_once() {
        let mut conn = make_test_client();
        conn.side = Side::Server;
        conn.new_token_secret = Some([0x44; 32]);
        enable_handshake_data(&mut conn);
        enable_application_data(&mut conn);
        let handshake_idx = PacketNumberSpace::Handshake as usize;
        conn.ack_needed[handshake_idx] = true;
        conn.recv_pn_ranges[handshake_idx].push((1, 1));
        conn.pending_frames
            .push_back((PacketNumberSpace::Handshake, Frame::Ping));

        conn.confirm_server_handshake_if_ready(false);
        conn.confirm_server_handshake_if_ready(false);

        assert!(conn.handshake_confirmed);
        assert!(conn.keys.get(PacketNumberSpace::Handshake).is_none());
        assert!(!conn.ack_needed[handshake_idx]);
        assert!(conn.recv_pn_ranges[handshake_idx].is_empty());
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(space, _)| *space == PacketNumberSpace::Handshake));
        assert_eq!(
            conn.pending_frames
                .iter()
                .filter(|(space, frame)| {
                    *space == PacketNumberSpace::ApplicationData
                        && matches!(frame, Frame::HandshakeDone)
                })
                .count(),
            1
        );
        let new_tokens: Vec<&[u8]> = conn
            .pending_frames
            .iter()
            .filter_map(|(space, frame)| match (space, frame) {
                (&PacketNumberSpace::ApplicationData, Frame::NewToken { token }) => {
                    Some(token.as_slice())
                }
                _ => None,
            })
            .collect();
        assert_eq!(new_tokens.len(), 1);
        assert!(retry::validate_new_token(new_tokens[0], &conn.peer_addr, &[0x44; 32]).unwrap());
    }

    #[test]
    fn process_frame_stream_flow_control_violation() {
        let mut conn = make_test_client();
        let sid = 1;

        // Send data exceeding the per-stream recv limit.
        // The stream flow control recv_max is DEFAULT_INITIAL_MAX_STREAM_DATA (262144).
        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: false,
            data: vec![0u8; (DEFAULT_INITIAL_MAX_STREAM_DATA + 1) as usize],
        });
        let result = conn.process_frame(PacketNumberSpace::ApplicationData, frame);
        assert!(result.is_err());
        let stream = conn.streams.get(sid).unwrap();
        assert!(stream.flow_control.check_recv_limit());
        assert!(conn.flow_control.check_recv_limit());
    }

    #[test]
    fn reset_stream_flow_control_violation_does_not_mutate_receive_accounting() {
        let mut conn = make_test_client();
        let sid = 1;
        let excessive_final_size = DEFAULT_INITIAL_MAX_STREAM_DATA + 1;

        let error = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id: sid,
                    application_error_code: 0x10c,
                    final_size: excessive_final_size,
                },
            )
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::FlowControlError, _)
        ));
        let stream = conn.streams.get(sid).unwrap();
        assert!(stream.flow_control.check_recv_limit());
        assert!(stream.final_size.is_none());
        assert!(conn.flow_control.check_recv_limit());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 0x10c,
                final_size: 1,
            },
        )
        .unwrap();
        assert_eq!(conn.streams.get(sid).unwrap().final_size, Some(1));
    }

    #[test]
    fn conflicting_stream_fin_does_not_buffer_data_before_final_size_rejection() {
        let mut conn = make_test_client();
        let sid = 1;

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: sid,
                offset: 8,
                fin: true,
                data: Vec::new(),
            }),
        )
        .unwrap();
        assert_eq!(conn.streams.get(sid).unwrap().final_size, Some(8));
        assert!(conn.streams.get(sid).unwrap().recv_buf.is_empty());

        let error = conn
            .process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id: sid,
                    offset: 0,
                    fin: true,
                    data: vec![1; 7],
                }),
            )
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::FinalSizeError, _)
        ));
        let stream = conn.streams.get(sid).unwrap();
        assert_eq!(stream.final_size, Some(8));
        assert!(stream.recv_buf.is_empty());
    }

    #[test]
    fn default_server_windows_bound_unaccepted_streams_and_leave_control_credit() {
        let mut conn = make_connected_test_client();
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(rustls::server::ResolvesServerCertUsingSni::new()));
        let server = crate::QuicServerConfig::new(tls);
        let window = server.initial_max_stream_data;
        assert_eq!(window, 16 * 1024);
        assert_eq!(server.initial_max_data, DEFAULT_RECEIVE_SLOTS * window);
        assert_eq!(
            server.max_connections as u64 * server.initial_max_data,
            4800 * 1024 * 1024
        );
        conn.side = Side::Server;
        conn.streams = StreamManager::new(
            Side::Server,
            DEFAULT_INITIAL_MAX_STREAMS_BIDI,
            DEFAULT_INITIAL_MAX_STREAMS_UNI,
            window,
        );
        conn.flow_control = ConnectionFlowControl::new(0, server.initial_max_data);
        let mut buf = vec![7; window as usize];
        for i in 0..DEFAULT_INITIAL_MAX_STREAMS_BIDI {
            receive_run(&mut conn, i * 4, 0, &buf, false).unwrap();
        }
        // Count the actual unread payload, excluding allocator metadata.
        let held: usize = (0..DEFAULT_INITIAL_MAX_STREAMS_BIDI)
            .map(|i| conn.streams.get(i * 4).unwrap().recv_buf[&0].len())
            .sum();
        assert_eq!(held, 1600 * 1024);
        receive_run(&mut conn, 2, 0, &[1], false).unwrap();
        assert_eq!(conn.stream_recv(2, &mut buf).unwrap(), (1, false));
        // Select just one request and leave all the other uploads unread.
        for turn in 1..=3 {
            assert_eq!(conn.stream_recv(0, &mut buf).unwrap(), (buf.len(), false));
            conn.generate_flow_control_updates();
            receive_run(&mut conn, 0, turn * window, &buf, false).unwrap();
        }
    }

    #[test]
    fn full_idle_streams_leave_credit_for_an_active_reader_and_peer_control() {
        let mut conn = make_connected_test_client();
        let space = PacketNumberSpace::ApplicationData;
        let window = DEFAULT_INITIAL_MAX_STREAM_DATA;
        // Sparse last bytes charge the entire window without large allocations.
        for i in 0..DEFAULT_INITIAL_MAX_STREAMS_BIDI {
            conn.process_frame(
                space,
                Frame::Stream(StreamFrame {
                    stream_id: 1 + 4 * i,
                    offset: window - 1,
                    fin: false,
                    data: vec![1],
                }),
            )
            .unwrap();
        }
        let active = conn.open_bidi_stream().unwrap();
        let mut buf = vec![0; window as usize];
        for turn in 0..3 {
            conn.process_frame(
                space,
                Frame::Stream(StreamFrame {
                    stream_id: active,
                    offset: turn * window,
                    fin: false,
                    data: vec![2; buf.len()],
                }),
            )
            .unwrap();
            assert_eq!(
                conn.stream_recv(active, &mut buf).unwrap(),
                (buf.len(), false)
            );
            conn.generate_flow_control_updates();
            assert!(conn.pending_frames.iter().any(|(_, f)| matches!(f,
                Frame::MaxStreamData { stream_id, maximum_stream_data }
                if *stream_id == active && *maximum_stream_data == (turn + 2) * window)));
        }
        conn.process_frame(
            space,
            Frame::Stream(StreamFrame {
                stream_id: 3,
                offset: 0,
                fin: false,
                data: vec![3],
            }),
        )
        .unwrap();
        assert_eq!(conn.stream_recv(3, &mut buf).unwrap(), (1, false));
        assert_eq!(buf[0], 3);
        assert!(!conn.pending_frames.iter().any(|(_, f)| matches!(f,
            Frame::MaxStreamData { stream_id, .. } if *stream_id % 4 == 1)));
    }

    #[test]
    fn process_frame_connection_flow_control_violation() {
        let mut conn = make_test_client();
        conn.flow_control = ConnectionFlowControl::new(0, 1 << 20);

        // Per-stream limit is 256 KB, connection limit is 1 MB.
        // Send data across 5 streams, each at the stream limit (256 KB).
        // Total = 5 * 256 KB = 1.25 MB > 1 MB connection limit.
        let per_stream = DEFAULT_INITIAL_MAX_STREAM_DATA as usize; // 262144

        for i in 0..5u64 {
            let sid = 1 + i * 4; // server-initiated bidi: 1, 5, 9, 13, 17
            let frame = Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: false,
                data: vec![0u8; per_stream],
            });
            let result = conn.process_frame(PacketNumberSpace::ApplicationData, frame);
            if result.is_err() {
                // Should fail on the stream that pushes total past 1 MB
                assert!(
                    i >= 4,
                    "connection flow control should trigger after 4 full streams, failed at stream {i}"
                );
                return;
            }
        }
        panic!("expected connection-level FlowControlError");
    }

    #[test]
    fn stream_send_respects_connection_level_flow_control_and_unblocks_after_max_data() {
        let mut conn = make_connected_test_client();
        conn.flow_control.set_send_max(8);

        let first = conn.open_bidi_stream().unwrap();
        let second = conn.open_bidi_stream().unwrap();

        assert_eq!(conn.stream_send(first, b"hello", false).unwrap(), 5);
        assert_eq!(conn.stream_send(second, b"world", false).unwrap(), 3);
        assert_eq!(conn.flow_control.send_window(), 0);

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::MaxData { maximum_data: 12 },
        )
        .unwrap();

        assert_eq!(conn.stream_send(second, b"ld", false).unwrap(), 2);
    }

    // ---- find_incoming tests ----

    #[test]
    fn generate_flow_control_updates_queues_max_data() {
        let mut conn = make_test_client();
        let window = 1 << 20;
        conn.flow_control = ConnectionFlowControl::new(0, window);

        // Connection window = 1 MB, half = 512 KB.
        // Per-stream limit = 256 KB, so spread across 3 streams (200 KB each = 600 KB total).
        let per_stream = 200_000usize;
        for i in 0..3u64 {
            let sid = 1 + i * 4; // server-initiated bidi: 1, 5, 9
            let frame = Frame::Stream(crate::frame::stream::StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: false,
                data: vec![0u8; per_stream],
            });
            conn.process_frame(PacketNumberSpace::ApplicationData, frame)
                .unwrap();
        }

        conn.generate_flow_control_updates();
        assert!(!conn
            .pending_frames
            .iter()
            .any(|(_, f)| matches!(f, Frame::MaxData { .. })));
        // Release the three charged prefixes by a read, a local discard and
        // a peer reset. Replaying the reset must not credit the bytes twice.
        assert_eq!(
            conn.stream_recv(1, &mut vec![0; per_stream]).unwrap().0,
            per_stream
        );
        conn.abandon_stream_receive(5, 0).unwrap();
        for _ in 0..2 {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::ResetStream {
                    stream_id: 9,
                    application_error_code: 7,
                    final_size: per_stream as u64 + 3,
                },
            )
            .unwrap();
        }
        conn.generate_flow_control_updates();

        let has_max_data = conn
            .pending_frames
            .iter()
            .any(|(_, f)| matches!(f, Frame::MaxData { maximum_data } if *maximum_data == window + 600_003));
        assert!(has_max_data, "expected MAX_DATA frame in pending_frames");
    }

    #[test]
    fn generate_flow_control_updates_queues_max_stream_data() {
        let mut conn = make_test_client();

        // Receive data past the half-window threshold on a single stream.
        // Stream window = 256 KB, threshold = 256 KB - 128 KB = 128 KB.
        let sid = 1;
        let half_plus_one = (DEFAULT_INITIAL_MAX_STREAM_DATA / 2 + 1) as usize;
        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: sid,
            offset: 0,
            fin: false,
            data: vec![0u8; half_plus_one],
        });
        conn.process_frame(PacketNumberSpace::ApplicationData, frame)
            .unwrap();

        conn.generate_flow_control_updates();

        assert!(!conn
            .pending_frames
            .iter()
            .any(|(_, f)| matches!(f, Frame::MaxStreamData { .. })));
        assert_eq!(
            conn.stream_recv(sid, &mut vec![0; half_plus_one])
                .unwrap()
                .0,
            half_plus_one
        );
        assert!(
            conn.has_pending_send_work(),
            "a read alone must wake the send path"
        );
        conn.generate_flow_control_updates();
        let has_max_stream_data = conn
            .pending_frames
            .iter()
            .any(|(_, f)| matches!(f, Frame::MaxStreamData { stream_id, .. } if *stream_id == sid));
        assert!(
            has_max_stream_data,
            "expected MAX_STREAM_DATA frame in pending_frames"
        );
    }

    #[test]
    fn generate_flow_control_updates_skips_send_only_streams() {
        let mut conn = make_test_client();
        let sid = conn.open_uni_stream().unwrap();

        conn.generate_flow_control_updates();

        let has_max_stream_data = conn
            .pending_frames
            .iter()
            .any(|(_, f)| matches!(f, Frame::MaxStreamData { stream_id, .. } if *stream_id == sid));
        assert!(
            !has_max_stream_data,
            "did not expect MAX_STREAM_DATA for send-only stream"
        );
    }

    // ---- find_incoming tests ----

    #[test]
    fn find_incoming_bidi_with_data() {
        let mut conn = make_test_client();
        // Inject a server-initiated bidi stream with data
        let sid = 1; // server-initiated bidi (bit 0 = 1, bit 1 = 0)
        conn.streams.accept_stream(sid).unwrap();
        conn.streams
            .get_mut(sid)
            .unwrap()
            .recv_buf
            .insert(0, (*b"request").into());

        assert_eq!(conn.accept_incoming_bidi(), Some(sid));
    }

    #[test]
    fn idle_owner_time_does_not_age_waiting_or_resolved_initial_gaps() {
        let mut conn = make_test_client();
        let receive = |conn: &mut QuicConnection, stream_id, offset| {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset,
                    fin: false,
                    data: vec![1],
                }),
            )
            .unwrap();
        };
        for id in [1, 3] {
            receive(&mut conn, id, 1);
        }
        let charged = Duration::from_millis(1);
        conn.gap_clock.advance(charged);
        // Both first bytes can be queued at the socket before the owner
        // returns. No receive drive ran during this interval.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(conn.incoming_stream_gaps().count(), 2);
        assert!(conn
            .incoming_stream_gaps()
            .all(|(_, gap)| gap == InitialStreamGap::Waiting(charged)));
        receive(&mut conn, 1, 0);
        conn.gap_clock.advance(Duration::from_secs(1));
        receive(&mut conn, 3, 0);
        for (id, gap) in conn.incoming_stream_gaps() {
            let expected = if id == 1 {
                charged
            } else {
                charged + Duration::from_secs(1)
            };
            assert_eq!(gap, InitialStreamGap::Resolved(expected));
        }
        assert_eq!(conn.incoming_stream_gaps().count(), 2);
    }

    #[test]
    fn empty_stream_openers_start_one_gap_timer_until_data_or_fin() {
        let mut conn = make_test_client();
        let receive = |conn: &mut QuicConnection, stream_id, fin, data: &[u8]| {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset: 0,
                    fin,
                    data: data.to_vec(),
                }),
            )
            .unwrap();
        };
        for id in [1, 3] {
            receive(&mut conn, id, false, &[]);
            assert!(conn.accept_incoming_bidi().is_none());
            assert!(conn.accept_incoming_uni().is_none());
            let (pending, started) = conn.incoming_stream_gaps().next().unwrap();
            assert_eq!(pending, id);
            // Make a timer refresh observable even on a coarse monotonic clock.
            assert_eq!(started, InitialStreamGap::Waiting(Duration::ZERO));
            conn.gap_clock.advance(Duration::from_secs(1));
            let original = InitialStreamGap::Waiting(Duration::from_secs(1));
            receive(&mut conn, id, false, &[]);
            assert_eq!(
                conn.incoming_stream_gaps().collect::<Vec<_>>(),
                [(id, original)]
            );
            receive(&mut conn, id, true, &[]);
            assert!(matches!(conn.incoming_stream_gaps().next(),
                Some((_, InitialStreamGap::Resolved(elapsed))) if elapsed >= Duration::from_secs(1)
            ));
            assert_eq!(
                conn.accept_incoming_bidi()
                    .or_else(|| conn.accept_incoming_uni()),
                Some(id)
            );
            assert_eq!(conn.stream_recv(id, &mut [0; 1]).unwrap(), (0, true));
            assert!(conn.incoming_stream_gaps().next().is_none());
        }
        // A peer may also deliver byte zero after an empty opener, or
        // supply FIN immediately without opening a gap at all.
        receive(&mut conn, 5, false, &[]);
        receive(&mut conn, 5, false, b"x");
        let frozen = conn.incoming_stream_gaps().next().unwrap();
        assert!(matches!(frozen, (5, InitialStreamGap::Resolved(_))));
        receive(&mut conn, 5, false, &[]);
        receive(&mut conn, 5, false, b"x");
        receive(&mut conn, 7, true, &[]);
        assert_eq!(conn.incoming_stream_gaps().collect::<Vec<_>>(), [frozen]);
        assert_eq!(conn.accept_incoming_bidi(), Some(5));
        assert_eq!(conn.accept_incoming_uni(), Some(7));
    }

    #[test]
    fn initial_gaps_include_peer_uni_but_exclude_local_reads_and_abandoned_streams() {
        let mut conn = make_test_client();
        let local = conn.open_bidi_stream().unwrap();
        for stream_id in [local, 3] {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset: 4,
                    data: vec![],
                    fin: true,
                }),
            )
            .unwrap();
        }
        assert_eq!(
            conn.incoming_stream_gaps()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            [3]
        );
        assert!(conn.incoming_uni_stream_ids().is_empty());
        conn.abandon_stream(3, 0).unwrap();
        assert!(conn.incoming_stream_gaps().next().is_none());
    }

    #[test]
    fn incoming_bidi_ignores_gaps_until_the_next_offset_arrives() {
        let mut conn = make_test_client();
        let receive = |conn: &mut QuicConnection, stream_id, offset, data: &[u8], fin| {
            conn.process_frame(
                PacketNumberSpace::ApplicationData,
                Frame::Stream(StreamFrame {
                    stream_id,
                    offset,
                    fin,
                    data: data.to_vec(),
                }),
            )
            .unwrap();
        };
        receive(&mut conn, 1, 2, b"c", true);
        let (id, since) = conn.incoming_stream_gaps().next().unwrap();
        assert_eq!(id, 1);
        receive(&mut conn, 1, 2, b"c", true);
        assert_eq!(
            conn.incoming_stream_gaps().collect::<Vec<_>>(),
            [(1, since)]
        );
        receive(&mut conn, 5, 0, b"x", false);
        assert_eq!(conn.stream_recv(1, &mut [0; 4]).unwrap(), (0, false));
        assert_eq!(conn.incoming_bidi_stream_ids().collect::<Vec<_>>(), [5]);
        assert_eq!(conn.stream_recv(5, &mut [0; 4]).unwrap(), (1, false));
        receive(&mut conn, 1, 0, b"a", false);
        assert!(matches!(
            conn.incoming_stream_gaps().next(),
            Some((1, InitialStreamGap::Resolved(_)))
        ));
        assert_eq!(conn.accept_incoming_bidi(), Some(1));
        assert_eq!(conn.stream_recv(1, &mut [0; 4]).unwrap(), (1, false));
        assert!(conn.incoming_stream_gaps().next().is_none());
        assert_eq!(conn.accept_incoming_bidi(), None);
        receive(&mut conn, 1, 1, b"b", false);
        assert_eq!(conn.accept_incoming_bidi(), Some(1));
        let mut buf = [0; 2];
        assert_eq!(conn.stream_recv(1, &mut buf).unwrap(), (2, true));
        assert_eq!(&buf, b"bc");
        assert_eq!(conn.accept_incoming_bidi(), None);
    }

    #[test]
    fn find_incoming_bidi_without_data() {
        let mut conn = make_test_client();
        let sid = 1;
        conn.streams.accept_stream(sid).unwrap();
        // No data in recv_buf
        assert!(conn.accept_incoming_bidi().is_none());
    }

    #[test]
    fn locally_cancelled_incoming_stream_is_not_rediscovered() {
        let mut conn = make_test_client();
        let sid = 1;
        conn.streams.accept_stream(sid).unwrap();

        assert!(conn.cancel_stream(sid, 0x10c).unwrap());
        assert!(conn.accept_incoming_bidi().is_none());

        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 7,
                final_size: 0,
            },
        )
        .unwrap();
        assert!(conn.accept_incoming_bidi().is_none());
        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamReset(7))
        ));
    }

    #[test]
    fn find_incoming_bidi_with_zero_byte_fin_can_be_consumed_and_retired() {
        let mut conn = make_test_client();
        let sid = 1;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::Stream(StreamFrame {
                stream_id: sid,
                offset: 0,
                fin: true,
                data: Vec::new(),
            }),
        )
        .unwrap();
        conn.streams.get_mut(sid).unwrap().send = Some(SendState::DataRecvd);

        assert_eq!(conn.accept_incoming_bidi(), Some(sid));
        assert_eq!(conn.stream_recv(sid, &mut []).unwrap(), (0, true));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.take_max_streams_updates().0.is_some());
    }

    #[test]
    fn find_incoming_uni_with_data() {
        let mut conn = make_test_client();
        // Server-initiated unidirectional stream (bit 0 = 1, bit 1 = 1)
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        conn.streams
            .get_mut(sid)
            .unwrap()
            .recv_buf
            .insert(0, (*b"control").into());

        assert_eq!(conn.accept_incoming_uni(), Some(sid));
    }

    #[test]
    fn find_incoming_uni_without_data() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.streams.accept_stream(sid).unwrap();
        assert!(conn.accept_incoming_uni().is_none());
    }

    #[test]
    fn find_incoming_uni_with_reset_before_data_can_be_consumed_and_retired() {
        let mut conn = make_test_client();
        let sid = 3;
        conn.process_frame(
            PacketNumberSpace::ApplicationData,
            Frame::ResetStream {
                stream_id: sid,
                application_error_code: 0x10c,
                final_size: 0,
            },
        )
        .unwrap();

        assert_eq!(conn.incoming_uni_stream_ids(), vec![sid]);
        assert!(matches!(
            conn.stream_recv(sid, &mut []),
            Err(QuicError::StreamReset(0x10c))
        ));
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.take_max_streams_updates().1.is_some());
    }

    // ---- split_frame tests ----

    #[test]
    fn split_frame_crypto_splits_at_budget() {
        // CRYPTO frame with 2000 bytes of data — must be split for a small budget.
        let frame = Frame::Crypto(crate::frame::crypto::CryptoFrame {
            offset: 100,
            data: vec![0xAA; 2000],
        });

        // Budget of 500 bytes: overhead is ~5 bytes (type + offset + length varints),
        // so roughly 495 bytes of data should fit.
        let (head, tail) = QuicConnection::split_frame(&frame, 500).unwrap();

        match (&head, &tail) {
            (Frame::Crypto(h), Frame::Crypto(t)) => {
                // Head must fit within budget
                let mut buf = Vec::new();
                head.encode(&mut buf).unwrap();
                assert!(buf.len() <= 500, "head {} > budget 500", buf.len());
                // Head starts at original offset
                assert_eq!(h.offset, 100);
                // Tail starts where head ended
                assert_eq!(t.offset, 100 + h.data.len() as u64);
                // All data accounted for
                assert_eq!(h.data.len() + t.data.len(), 2000);
            }
            _ => panic!("expected CRYPTO frames"),
        }
    }

    #[test]
    fn split_frame_stream_preserves_fin_on_tail() {
        let frame = Frame::Stream(crate::frame::stream::StreamFrame {
            stream_id: 4,
            offset: 0,
            fin: true,
            data: vec![0xBB; 2000],
        });

        let (head, tail) = QuicConnection::split_frame(&frame, 500).unwrap();

        match (&head, &tail) {
            (Frame::Stream(h), Frame::Stream(t)) => {
                assert!(!h.fin, "FIN must not be on the head fragment");
                assert!(t.fin, "FIN must be on the tail fragment");
                assert_eq!(h.stream_id, 4);
                assert_eq!(t.stream_id, 4);
                assert_eq!(t.offset, h.data.len() as u64);
                assert_eq!(h.data.len() + t.data.len(), 2000);
            }
            _ => panic!("expected STREAM frames"),
        }
    }

    #[test]
    fn split_frame_uses_actual_fragment_encoding_budget() {
        let frame = Frame::Crypto(crate::frame::crypto::CryptoFrame {
            offset: 0,
            data: vec![0xAA; 200],
        });
        let mut expected_head = Vec::new();
        Frame::Crypto(crate::frame::crypto::CryptoFrame {
            offset: 0,
            data: vec![0xAA; 63],
        })
        .encode(&mut expected_head)
        .unwrap();

        let (head, tail) = QuicConnection::split_frame(&frame, expected_head.len()).unwrap();

        match (&head, &tail) {
            (Frame::Crypto(h), Frame::Crypto(t)) => {
                let mut head_buf = Vec::new();
                head.encode(&mut head_buf).unwrap();
                assert_eq!(head_buf.len(), expected_head.len());
                assert_eq!(h.data.len(), 63);
                assert_eq!(h.data.len() + t.data.len(), 200);
            }
            _ => panic!("expected CRYPTO frames"),
        }
    }

    #[test]
    fn split_frame_returns_none_for_small_frame() {
        let frame = Frame::Crypto(crate::frame::crypto::CryptoFrame {
            offset: 0,
            data: vec![0xCC; 10],
        });
        // Budget larger than the encoded frame — no split needed
        assert!(QuicConnection::split_frame(&frame, 500).is_none());
    }

    #[test]
    fn split_frame_returns_none_for_non_data_frame() {
        assert!(QuicConnection::split_frame(&Frame::Ping, 500).is_none());
        assert!(QuicConnection::split_frame(&Frame::Padding, 500).is_none());
        assert!(QuicConnection::split_frame(
            &Frame::MaxData {
                maximum_data: 99999
            },
            5
        )
        .is_none());
    }

    #[test]
    fn record_recv_pn_merges_ranges_across_out_of_order_insertions() {
        let mut conn = make_connected_test_client();

        for pn in [10, 8, 9, 6, 7, 5, 3, 4] {
            conn.record_recv_pn(PacketNumberSpace::ApplicationData, pn);
        }

        assert_eq!(
            conn.recv_pn_ranges[PacketNumberSpace::ApplicationData as usize],
            vec![(3, 10)]
        );
    }

    #[test]
    fn record_recv_pn_trims_oldest_ranges() {
        let mut conn = make_connected_test_client();

        for pn in (0..(MAX_TRACKED_RECV_PN_RANGES as u64 + 4)).map(|n| n * 2) {
            conn.record_recv_pn(PacketNumberSpace::ApplicationData, pn);
        }

        let ranges = &conn.recv_pn_ranges[PacketNumberSpace::ApplicationData as usize];
        assert_eq!(ranges.len(), MAX_TRACKED_RECV_PN_RANGES);
        assert_eq!(ranges.first(), Some(&(70, 70)));
        assert_eq!(ranges.last(), Some(&(8, 8)));
    }

    #[test]
    fn packet_number_adjacency_does_not_wrap_at_u64_max() {
        assert!(QuicConnection::packet_numbers_are_adjacent(
            u64::MAX - 1,
            u64::MAX
        ));
        assert!(!QuicConnection::packet_numbers_are_adjacent(u64::MAX, 0));
        assert!(!QuicConnection::packet_numbers_are_adjacent(
            u64::MAX,
            u64::MAX
        ));
    }
}
