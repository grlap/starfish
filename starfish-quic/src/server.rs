//! QUIC server — accepts incoming QUIC connections.
//! The local receive windows in [`QuicServerConfig`] determine both
//! advertised transport parameters and read-driven credit replenishment.
//! Server defaults reserve 16 KiB per receive slot, limiting the aggregate
//! credit held by idle readers across the endpoint. For sustained uploads,
//! size the stream window for the intended rate and round-trip time.
//! [`QuicEndpoint::incoming_bidi_stream_ids`] lets a connection owner find
//! unassigned streams without consuming bytes from stalled readers.
//! [`QuicEndpoint::drive_connection_with_timeout_progress`] distinguishes
//! receive activity on one connection from traffic on the shared socket.
//! Stateless replies and the first handshake flight retain the endpoint
//! drive deadline, including time spent preparing the datagrams.
//! Successive maintenance passes that cross timers still leave time for UDP.
//! All connections on one endpoint share a single clock for initial gaps.
//! On Windows the listener and endpoint size the shared UDP receive queue
//! once at bind time, before any connection clones the socket.
//!
//! [`QuicListener`] binds a UDP socket and accepts individual connections.
//! [`QuicEndpoint`] provides DCID-based datagram routing for concurrent
//! connections on a single socket. Both support optional address validation
//! via Retry packets ([`QuicServerConfig::require_retry`]). Endpoints also
//! enforce a configurable connection cap and silently drop new Initial packets
//! while that cap is reached, so refused clients fail through their handshake
//! timeout without allocating additional server connection state. Endpoint
//! stream cancellation delegates to the routed connection and is transmitted
//! by the next endpoint flush or drive; explicit stream abandonment suppresses
//! terminal notifications that a higher layer will never read. A receive-side
//! activity query distinguishes terminal `(0, false)` from backpressure even
//! while a bidirectional send half remains live, and a read-only connection
//! state query lets endpoint users stop work after terminal transport failure.
//! Whole-buffer
//! stream sends use a finite default deadline and also expose an explicit
//! timeout variant. Targeted
//! flush/drive calls preserve the selected connection's error and bound pacing
//! plus UDP readiness; connection close has the same bounded variant and drops
//! only its failed handle. Unrelated flushes share the caller deadline
//! and get a separate monotonic slice during bounded drives. Endpoint-wide
//! maintenance isolates unrelated failures. Datagrams are timestamped
//! on receive, before header parsing. If the selected connection's local
//! idle deadline has elapsed at that timestamp, routing retires the handle
//! before authentication and reports `ConnectionClosed` to a focused drive.
//! Otherwise, invalid unauthenticated input is discarded without damaging
//! the connection. An authenticated protocol failure triggers an attempt to
//! send the corresponding transport close before retirement.
//! Opt-in trace diagnostics are constructed lazily, so peer-controlled discard
//! traffic does not allocate or render error chains while tracing is disabled.
//! Deterministic local drive failures remove their handle immediately, while
//! repeated non-readiness host-I/O failures without an intervening successful
//! datagram send are retained only for a configurable finite budget.
//! Socket-readiness
//! failures and caller-requested deadline expiry are transient and neither
//! reset nor consume that budget; successful no-op flushes do not reset it.
//! Managed flushes reconcile connection IDs and accept readiness before
//! returning, including retained failures and deadlines that expired before
//! socket work began. Higher protocols can immediately abandon a failed
//! bootstrap handle. Each Connected
//! handle is announced through `accept` exactly once; later flushes retain the
//! announcement marker instead of re-queueing an already owned connection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use rustls::ServerConfig;
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use starfish_reactor::cooperative_io::udp_socket::{UdpEcnCodepoint, UdpSocket};

use crate::connection::{
    GapClock, QuicConnection, DEFAULT_IDLE_TIMEOUT_MS, DEFAULT_INITIAL_MAX_STREAMS_BIDI,
    DEFAULT_INITIAL_MAX_STREAMS_UNI, DEFAULT_RECEIVE_SLOTS, DEFAULT_STREAM_SEND_TIMEOUT,
    MAX_LOCAL_UDP_PAYLOAD_SIZE,
};
use crate::deadline::{
    allow_receive_after_maintenance, classify_armed_requested_io_timeout,
    is_requested_deadline_timeout, next_expired_internal_rearm_delay, requested_deadline_timeout,
    ReceiveWait, ReceivedDatagram, RequestedDeadline, SendDeadline,
    EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
};
use crate::error::QuicError;
use crate::packet::header::{self, LongPacketType, PacketHeader};
use crate::packet::retry;
use crate::packet::{self, ConnectionId};
use crate::stream_send::{
    stream_send_all_with_timeout as drive_stream_send_all_with_timeout, StreamSendDriver,
};
use crate::transport::stream_manager::{InitialStreamGap, StreamId};

/// Default maximum number of connections managed by one [`QuicEndpoint`].
pub const DEFAULT_MAX_ENDPOINT_CONNECTIONS: usize = 1024;

// Scale both windows together. Even if every peer request remains
// unaccepted, independent streams can still use their full windows.
const SERVER_STREAM_WINDOW: u64 = 16 * 1024;

/// Prevent maintenance for one connection from monopolizing an endpoint drive
/// that is focused on another connection.
const BACKGROUND_CONNECTION_FLUSH_SLICE: Duration = Duration::from_millis(1);

struct EndpointStreamSendDriver<'a> {
    endpoint: &'a mut QuicEndpoint,
    handle: ConnectionHandle,
    stream_id: StreamId,
}

impl StreamSendDriver for EndpointStreamSendDriver<'_> {
    fn send_chunk(&mut self, data: &[u8], fin: bool) -> Result<usize, QuicError> {
        self.endpoint
            .stream_send(self.handle, self.stream_id, data, fin)
    }

    async fn flush_send(&mut self, deadline: Option<RequestedDeadline>) -> Result<(), QuicError> {
        self.endpoint
            .flush_connection_result(
                self.handle,
                "flushing whole-buffer stream send",
                deadline.into(),
            )
            .await
    }

    async fn drive_send(&mut self, deadline: Option<RequestedDeadline>) -> Result<bool, QuicError> {
        self.endpoint
            .drive_connection_before_progress(self.handle, deadline)
            .await
    }
}

/// Configuration for a QUIC server.
///
/// Size [`Self::max_connections`] with the receive windows in mind. Each
/// connection advertises 4,800 KiB of aggregate credit by default, or
/// 4,800 MiB across 1,024 connections. These limits cover outstanding offsets.
/// Buffers grow on demand and reassembly metadata uses additional memory.
pub struct QuicServerConfig {
    /// TLS server configuration.
    pub tls_config: ServerConfig,
    /// Connection ID length (default: 8 bytes).
    pub cid_len: u8,
    /// Connection receive window in bytes (default 4,800 KiB, positive QUIC varint).
    /// A smaller aggregate window bounds unread data more tightly but lets
    /// idle streams consume the credit needed by other streams.
    /// Do not reduce this limit while accepting 0-RTT under larger limits.
    pub initial_max_data: u64,
    /// Receive window in bytes for each stream direction we can read
    /// (default 16 KiB, positive QUIC varint).
    /// A single upload can sustain at most about one window per round trip,
    /// roughly 160 KiB/s at 100 ms RTT with the default. For higher rates,
    /// allow the target bytes per second times RTT in seconds plus room for
    /// batched updates. Scale [`Self::initial_max_data`] for concurrent streams.
    /// Larger windows still allow only 1,024 disjoint receive ranges per
    /// stream and 16,384 per connection. Heavily reordered data can reach
    /// the range limit and close the connection before exhausting credit.
    /// Do not reduce this limit while accepting 0-RTT under larger limits.
    pub initial_max_stream_data: u64,
    /// Whether to require address validation via Retry packets (RFC 9000 §8.1.2).
    ///
    /// When enabled, the server sends a Retry packet in response to the first
    /// Initial from a client. The client must echo the token in a new Initial.
    pub require_retry: bool,
    /// Maximum simultaneous connections managed by a [`QuicEndpoint`].
    ///
    /// Previously routed packets remain serviceable at the limit. New Initial
    /// packets are silently dropped until a connection is removed, so clients
    /// observe their handshake timeout rather than an immediate refusal. This
    /// deliberately declines RFC 9000 section 5.2.2's recommendation to send a
    /// `CONNECTION_REFUSED` close so the overload path remains stateless and
    /// allocation-free. A value of zero disables new endpoint-managed
    /// connections.
    pub max_connections: usize,
    /// Consecutive non-readiness host-I/O failures allowed for one managed
    /// connection without an intervening successful datagram send.
    ///
    /// The default is three. Increase this for mobile or roaming deployments
    /// where short `NetworkUnreachable` / `HostUnreachable` bursts should not
    /// immediately reap an otherwise healthy connection. A value of zero
    /// removes the connection on the first such failure. Requested deadlines
    /// and socket-readiness errors do not consume this budget.
    pub max_consecutive_host_io_failures: usize,
    /// Secret key for generating and validating Retry tokens.
    /// Randomly generated at construction time.
    pub(crate) retry_secret: [u8; 32],
}

impl QuicServerConfig {
    /// Create a new QuicServerConfig with the given TLS config.
    pub fn new(tls_config: ServerConfig) -> Self {
        use rand::Rng;
        let mut retry_secret = [0u8; 32];
        rand::rng().fill(&mut retry_secret);
        Self {
            tls_config,
            cid_len: 8,
            initial_max_data: DEFAULT_RECEIVE_SLOTS * SERVER_STREAM_WINDOW,
            initial_max_stream_data: SERVER_STREAM_WINDOW,
            require_retry: false,
            max_connections: DEFAULT_MAX_ENDPOINT_CONNECTIONS,
            max_consecutive_host_io_failures: MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES,
            retry_secret,
        }
    }

    /// Enable Retry-based address validation.
    pub fn with_retry(mut self) -> Self {
        self.require_retry = true;
        self
    }

    /// Set the maximum simultaneous connections managed by a [`QuicEndpoint`].
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections;
        self
    }

    /// Set the consecutive non-readiness host-I/O failure budget for each
    /// endpoint-managed connection.
    pub fn with_max_consecutive_host_io_failures(mut self, failures: usize) -> Self {
        self.max_consecutive_host_io_failures = failures;
        self
    }

    /// Enable QUIC 0-RTT acceptance for resumed sessions.
    pub fn enable_early_data(mut self) -> Self {
        self.tls_config.max_early_data_size = u32::MAX;
        self
    }
}

/// Maximum UDP datagram size for receiving.
const MAX_RECV_SIZE: usize = MAX_LOCAL_UDP_PAYLOAD_SIZE;

/// Default protection against a persistently broken host-I/O path retaining an
/// endpoint slot forever. [`QuicServerConfig::max_consecutive_host_io_failures`]
/// makes the deployment policy explicit; typed caller-requested deadlines and
/// transient socket-readiness conditions are exempt.
const MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES: usize = 3;

fn generate_stateless_reset_token() -> [u8; 16] {
    use rand::Rng;

    let mut token = [0u8; 16];
    rand::rng().fill(&mut token);
    token
}

fn queue_established_handle(
    queue: &mut VecDeque<ConnectionHandle>,
    queued: &mut HashSet<ConnectionHandle>,
    handle: ConnectionHandle,
) {
    if queued.insert(handle) {
        queue.push_back(handle);
    }
}

fn dequeue_established_handle(queue: &mut VecDeque<ConnectionHandle>) -> Option<ConnectionHandle> {
    queue.pop_front()
}

fn unqueue_established_handle(
    queue: &mut VecDeque<ConnectionHandle>,
    queued: &mut HashSet<ConnectionHandle>,
    handle: ConnectionHandle,
) {
    if !queued.remove(&handle) {
        return;
    }
    queue.retain(|queued_handle| *queued_handle != handle);
}

fn register_connection_cids(
    cid_to_handle: &mut HashMap<Vec<u8>, ConnectionHandle>,
    handle: ConnectionHandle,
    conn: &QuicConnection,
) {
    for cid in conn.local_cid_bytes() {
        cid_to_handle.insert(cid, handle);
    }
}

fn register_connection_reset_tokens(
    cid_to_reset_token: &mut HashMap<Vec<u8>, [u8; 16]>,
    conn: &QuicConnection,
) {
    for (cid, token) in conn.local_cid_reset_tokens() {
        cid_to_reset_token.insert(cid, token);
    }
}

fn cids_for_handle(
    cid_to_handle: &HashMap<Vec<u8>, ConnectionHandle>,
    handle: ConnectionHandle,
) -> HashSet<Vec<u8>> {
    cid_to_handle
        .iter()
        .filter(|(_, mapped_handle)| **mapped_handle == handle)
        .map(|(cid, _)| cid.clone())
        .collect()
}

/// Emit an opt-in trace without constructing its diagnostic on the ordinary
/// disabled path. Routed discard traffic is peer-controlled, so callers must
/// pass formatting as a closure rather than eagerly allocating a `String`.
fn trace_server_event(message: impl FnOnce() -> String) {
    if std::env::var_os("STARFISH_QUIC_TRACE").is_some() {
        eprintln!("starfish-quic-server: {}", message());
    }
}

fn is_timeout_error(error: &QuicError) -> bool {
    is_requested_deadline_timeout(error)
}

fn should_surface_connection_maintenance_error(
    focused_handle: Option<ConnectionHandle>,
    failed_handle: ConnectionHandle,
) -> bool {
    focused_handle == Some(failed_handle)
}

fn prioritize_focused_handle(
    handles: &mut [ConnectionHandle],
    focused_handle: Option<ConnectionHandle>,
) {
    let Some(focused_handle) = focused_handle else {
        return;
    };
    if let Some(index) = handles.iter().position(|handle| *handle == focused_handle) {
        handles.swap(0, index);
    }
}

fn unknown_connection_handle(handle: ConnectionHandle) -> QuicError {
    QuicError::Transport(
        crate::error::TransportErrorCode::InternalError,
        format!("unknown connection handle {handle}"),
    )
}

struct ConnectionUpdate {
    local_cids: Vec<Vec<u8>>,
    reset_tokens: Vec<(Vec<u8>, [u8; 16])>,
    established: bool,
    closed: bool,
    successful_datagram_send_generation: u64,
}

impl ConnectionUpdate {
    fn capture(conn: &QuicConnection) -> Self {
        Self {
            local_cids: conn.local_cid_bytes(),
            reset_tokens: conn.local_cid_reset_tokens(),
            established: conn.is_established(),
            closed: matches!(conn.state(), crate::connection::ConnectionState::Closed),
            successful_datagram_send_generation: conn.successful_datagram_send_generation(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ManagedHostIoFailureState {
    failures: usize,
    successful_datagram_send_generation: u64,
}

fn version_negotiation_ids(parsed: &PacketHeader) -> Option<(ConnectionId, ConnectionId)> {
    match parsed {
        PacketHeader::Long(h) if h.version != 0 && h.version != packet::QUIC_VERSION_1 => {
            Some((h.scid.clone(), h.dcid.clone()))
        }
        _ => None,
    }
}

async fn send_version_negotiation(
    socket: &mut UdpSocket,
    peer_addr: SocketAddr,
    dcid: &ConnectionId,
    scid: &ConnectionId,
    deadline: Option<RequestedDeadline>,
) -> Result<(), QuicError> {
    let mut packet = packet::version_negotiation::encode_version_negotiation(
        dcid,
        scid,
        &[packet::QUIC_VERSION_1],
    );
    send_stateless_datagram_before(
        socket,
        peer_addr,
        &mut packet,
        deadline,
        "version-negotiation send deadline elapsed",
    )
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InitialTokenDecision {
    SendRetry,
    Drop,
    Proceed {
        original_dcid: ConnectionId,
        retry_source_connection_id: Option<ConnectionId>,
        peer_address_validated: bool,
    },
}

fn evaluate_initial_token(
    require_retry: bool,
    initial_token: &[u8],
    peer_addr: &SocketAddr,
    initial_dcid: &ConnectionId,
    retry_secret: &[u8; 32],
) -> Result<InitialTokenDecision, QuicError> {
    if initial_token.is_empty() {
        return Ok(if require_retry {
            InitialTokenDecision::SendRetry
        } else {
            InitialTokenDecision::Proceed {
                original_dcid: initial_dcid.clone(),
                retry_source_connection_id: None,
                peer_address_validated: false,
            }
        });
    }

    if require_retry {
        match retry::validate_retry_token(initial_token, peer_addr, retry_secret)? {
            retry::RetryTokenValidation::Valid(original_dcid) => {
                return Ok(InitialTokenDecision::Proceed {
                    original_dcid,
                    retry_source_connection_id: Some(initial_dcid.clone()),
                    peer_address_validated: true,
                });
            }
            retry::RetryTokenValidation::Invalid => return Ok(InitialTokenDecision::Drop),
            retry::RetryTokenValidation::Unknown => {}
        }
    }

    if retry::validate_new_token(initial_token, peer_addr, retry_secret)? {
        return Ok(InitialTokenDecision::Proceed {
            original_dcid: initial_dcid.clone(),
            retry_source_connection_id: None,
            peer_address_validated: true,
        });
    }

    Ok(if require_retry {
        InitialTokenDecision::SendRetry
    } else {
        InitialTokenDecision::Proceed {
            original_dcid: initial_dcid.clone(),
            retry_source_connection_id: None,
            peer_address_validated: false,
        }
    })
}

async fn send_retry_for_initial(
    socket: &mut UdpSocket,
    peer_addr: SocketAddr,
    client_dcid: &ConnectionId,
    client_scid: &ConnectionId,
    cid_len: u8,
    retry_secret: &[u8; 32],
    deadline: Option<RequestedDeadline>,
) -> Result<(), QuicError> {
    let retry_cid = ConnectionId::generate(cid_len);
    let token = retry::encode_retry_token(&peer_addr, client_dcid, retry_secret);

    let mut retry_pkt = retry::encode_retry_packet(client_scid, &retry_cid, &token);
    let tag = retry::compute_retry_integrity_tag(client_dcid, &retry_pkt)?;
    retry_pkt.extend_from_slice(&tag);

    send_stateless_datagram_before(
        socket,
        peer_addr,
        &mut retry_pkt,
        deadline,
        "Retry send deadline elapsed",
    )
    .await
}

fn stateless_send_timeout(
    deadline: Option<RequestedDeadline>,
    timeout_message: &'static str,
) -> Result<Option<IOTimeout>, QuicError> {
    deadline
        .map(RequestedDeadline::remaining_io_timeout)
        .transpose()
        .map_err(|_| requested_deadline_timeout(timeout_message))
}

async fn send_stateless_datagram_before(
    socket: &mut UdpSocket,
    peer_addr: SocketAddr,
    packet: &mut [u8],
    deadline: Option<RequestedDeadline>,
    timeout_message: &'static str,
) -> Result<(), QuicError> {
    let timeout = stateless_send_timeout(deadline, timeout_message)?;
    let requested_timeout_armed = timeout.is_some();
    socket
        .send_to_with_timeout(peer_addr, packet, &timeout)
        .await
        .map(|_| ())
        .map_err(QuicError::Io)
        .map_err(|error| {
            classify_armed_requested_io_timeout(error, requested_timeout_armed, timeout_message)
        })
}

fn bounded_stateless_send_outcome(result: Result<(), QuicError>) -> Result<bool, QuicError> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if is_requested_deadline_timeout(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn should_ignore_listener_connection_error(err: &QuicError) -> bool {
    matches!(
        err,
        QuicError::ConnectionDraining
            | QuicError::ConnectionClosed { .. }
            | QuicError::Transport(_, _)
            | QuicError::UnauthenticatedDatagram { .. }
            | QuicError::InvalidFrame(_)
            | QuicError::BufferTooSmall
            | QuicError::Tls(_)
    )
}

/// QUIC listener — accepts incoming connections on a UDP socket.
pub struct QuicListener {
    socket: UdpSocket,
    config: Arc<QuicServerConfig>,
}

impl QuicListener {
    /// Bind a QUIC listener to the given address.
    pub async fn bind(addr: SocketAddr, config: QuicServerConfig) -> Result<Self, QuicError> {
        let socket = crate::connection::bind_udp_socket(
            addr,
            config.initial_max_data,
            config.initial_max_stream_data,
        )
        .await?;
        Ok(Self {
            socket,
            config: Arc::new(config),
        })
    }

    /// Returns the local socket address this listener is bound to.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Accept an incoming QUIC connection (single-connection model).
    ///
    /// Waits for an Initial packet from a client, creates a server-side
    /// connection, and drives the handshake to completion.
    ///
    /// For concurrent connections, use [`QuicEndpoint`] instead.
    pub async fn accept(&mut self) -> Result<QuicConnection, QuicError> {
        let mut recv_buf = vec![0u8; MAX_RECV_SIZE];

        'accept: loop {
            let (len, peer_addr, ecn) = self.socket.recv_from_with_ecn(&mut recv_buf).await?;
            let received_at = Instant::now();
            let data = &recv_buf[..len];

            // Parse the header
            let cid_len = self.config.cid_len as usize;
            let parsed_header = match header::parse_header(data, cid_len) {
                Ok(h) => h,
                Err(_) => continue, // Skip malformed packets
            };

            if let Some((dcid, scid)) = version_negotiation_ids(&parsed_header) {
                send_version_negotiation(&mut self.socket, peer_addr, &dcid, &scid, None).await?;
                continue;
            }

            // Only accept Initial packets for new connections
            let (dcid, scid, initial_token) = match &parsed_header {
                PacketHeader::Long(ref h) if h.packet_type == LongPacketType::Initial => {
                    // Parse Initial fields to extract the token
                    let fields = crate::packet::initial::parse_initial_fields(
                        data,
                        h.header_len,
                        h.first_byte,
                    )
                    .ok();
                    let token = fields.map_or(&[][..], |f| f.token);
                    trace_server_event(|| {
                        format!(
                            "listener initial peer={} dcid_len={} scid_len={} token_len={}",
                            peer_addr,
                            h.dcid.len(),
                            h.scid.len(),
                            token.len()
                        )
                    });
                    (h.dcid.clone(), h.scid.clone(), token)
                }
                _ => continue,
            };

            let (original_dcid, retry_source_connection_id, peer_address_validated) =
                match evaluate_initial_token(
                    self.config.require_retry,
                    initial_token,
                    &peer_addr,
                    &dcid,
                    &self.config.retry_secret,
                )? {
                    InitialTokenDecision::SendRetry => {
                        send_retry_for_initial(
                            &mut self.socket,
                            peer_addr,
                            &dcid,
                            &scid,
                            self.config.cid_len,
                            &self.config.retry_secret,
                            None,
                        )
                        .await?;
                        continue;
                    }
                    InitialTokenDecision::Drop => continue,
                    InitialTokenDecision::Proceed {
                        original_dcid,
                        retry_source_connection_id,
                        peer_address_validated,
                    } => (
                        original_dcid,
                        retry_source_connection_id,
                        peer_address_validated,
                    ),
                };

            // Generate our local CID
            let local_cid = ConnectionId::generate(self.config.cid_len);
            let stateless_reset_token =
                (self.config.cid_len != 0).then(generate_stateless_reset_token);
            let original_dcid_len = original_dcid.len();
            let peer_scid_len = scid.len();

            // Create rustls QUIC server connection
            let mut transport_params = packet::LocalTransportParameters::new(
                self.config.initial_max_data,
                self.config.initial_max_stream_data,
                DEFAULT_INITIAL_MAX_STREAMS_BIDI,
                DEFAULT_INITIAL_MAX_STREAMS_UNI,
            );
            transport_params.max_idle_timeout_ms = DEFAULT_IDLE_TIMEOUT_MS;
            transport_params.stateless_reset_token = stateless_reset_token;
            transport_params.max_udp_payload_size = MAX_LOCAL_UDP_PAYLOAD_SIZE as u64;
            transport_params.original_destination_connection_id = Some(original_dcid.clone());
            transport_params.initial_source_connection_id = Some(local_cid.clone());
            transport_params.retry_source_connection_id = retry_source_connection_id.clone();

            let encoded = packet::encode_transport_parameters(&transport_params)?;

            let tls = rustls::quic::ServerConnection::new(
                Arc::new(self.config.tls_config.clone()),
                rustls::quic::Version::V1,
                encoded,
            )
            .map_err(QuicError::Tls)?;

            // Clone the listener socket so the connection responds from the same address.
            let conn_socket = self.socket.try_clone()?;

            let mut conn = QuicConnection::new_server(
                conn_socket,
                peer_addr,
                local_cid,
                scid,
                tls,
                &transport_params,
                dcid.as_slice(),
                original_dcid,
                retry_source_connection_id,
                Some(self.config.retry_secret),
                peer_address_validated,
            )?;
            if let Some(token) = stateless_reset_token {
                conn.set_primary_local_stateless_reset_token(token);
            }
            trace_server_event(|| {
                format!(
                    "listener created connection peer={} original_dcid_len={} peer_scid_len={}",
                    peer_addr, original_dcid_len, peer_scid_len
                )
            });

            // Feed the received Initial packet data to the connection.
            if let Err(err) = conn.feed_datagram_from_with_ecn(data, peer_addr, ecn, received_at) {
                if should_ignore_listener_connection_error(&err) {
                    continue;
                }
                return Err(err);
            }

            // Drive the handshake.
            if let Err(err) = conn.process_tls_output() {
                if should_ignore_listener_connection_error(&err) {
                    continue;
                }
                return Err(err);
            }
            if let Err(err) = conn.send_pending_frames().await {
                if should_ignore_listener_connection_error(&err) {
                    continue;
                }
                return Err(err);
            }

            // Continue polling until handshake completes.
            while !conn.is_established() {
                match conn.poll().await {
                    Ok(()) => {}
                    Err(err) => {
                        if should_ignore_listener_connection_error(&err) {
                            continue 'accept;
                        }
                        return Err(err);
                    }
                }
            }

            return Ok(conn);
        }
    }
}

// ---- QUIC-6: Multi-connection server endpoint ----

/// Opaque handle to a connection managed by [`QuicEndpoint`].
pub type ConnectionHandle = u64;

/// Multi-connection QUIC server endpoint with DCID-based datagram routing.
///
/// Unlike [`QuicListener`] which handles one connection at a time, `QuicEndpoint`
/// owns the UDP socket and routes incoming datagrams to the correct connection
/// by Destination Connection ID. Connections are endpoint-managed — they don't
/// read from the socket directly; the endpoint dispatches datagrams to them.
///
/// # Usage
///
/// This greeting server assumes peers allow a server-initiated unidirectional
/// stream and returns on the first error. [`accept`](Self::accept) drives the
/// endpoint while waiting for new connections. Call [`drive`](Self::drive)
/// when servicing existing connections without accepting new ones.
///
/// ```no_run
/// use starfish_quic::{QuicEndpoint, QuicError, QuicServerConfig};
/// use std::net::SocketAddr;
///
/// async fn serve(addr: SocketAddr, config: QuicServerConfig) -> Result<(), QuicError> {
///     let mut endpoint = QuicEndpoint::bind(addr, config).await?;
///     loop {
///         let handle = endpoint.accept().await?;
///         let stream = endpoint.open_uni_stream(handle)?;
///         endpoint.stream_send_all(handle, stream, b"hello", true).await?;
///     }
/// }
/// ```
pub struct QuicEndpoint {
    socket: UdpSocket,
    gap_clock: GapClock,
    config: Arc<QuicServerConfig>,
    /// All managed connections, keyed by handle.
    connections: HashMap<ConnectionHandle, QuicConnection>,
    /// Maps local CID bytes → connection handle for routing received datagrams.
    cid_to_handle: HashMap<Vec<u8>, ConnectionHandle>,
    /// Maps initial DCID (before CID is assigned) → handle for handshaking connections.
    initial_dcid_to_handle: HashMap<Vec<u8>, ConnectionHandle>,
    /// Stateless reset tokens indexed by local CID bytes.
    cid_to_reset_token: HashMap<Vec<u8>, [u8; 16]>,
    next_handle: ConnectionHandle,
    /// Handles of connections that completed the handshake and are ready for
    /// `accept()`. `established_set` deliberately retains both queued and
    /// already-delivered handles while they remain Connected so a later flush
    /// cannot announce the same connection twice.
    established_queue: VecDeque<ConnectionHandle>,
    established_set: HashSet<ConnectionHandle>,
    /// Non-readiness host-I/O failures observed since the most recent
    /// successful datagram send for a particular managed connection.
    /// Caller-requested deadlines and transient socket-readiness conditions do
    /// not consume this budget.
    host_io_drive_failures: HashMap<ConnectionHandle, ManagedHostIoFailureState>,
    /// Persists across `drive_once` calls so a stuck expired timer cannot
    /// restart at the one-millisecond fallback on every caller iteration.
    expired_internal_rearm_delay: Duration,
    previous_short_wait: bool,
    recv_buf: Vec<u8>,
}

impl QuicEndpoint {
    fn has_connection_capacity(&self) -> bool {
        self.connections.len() < self.config.max_connections
    }

    fn next_connection_deadline(&self) -> Option<Instant> {
        self.connections
            .values()
            .filter_map(QuicConnection::next_internal_deadline)
            .min()
    }

    fn apply_connection_update(&mut self, handle: ConnectionHandle, update: ConnectionUpdate) {
        if update.closed {
            self.remove_connection(handle);
            return;
        }

        if self
            .host_io_drive_failures
            .get(&handle)
            .is_some_and(|state| {
                state.successful_datagram_send_generation
                    != update.successful_datagram_send_generation
            })
        {
            self.host_io_drive_failures.remove(&handle);
        }

        let previous_cids = cids_for_handle(&self.cid_to_handle, handle);
        let current_cids: HashSet<Vec<u8>> = update.local_cids.iter().cloned().collect();
        self.cid_to_handle
            .retain(|cid, mapped_handle| *mapped_handle != handle || current_cids.contains(cid));
        self.cid_to_reset_token
            .retain(|cid, _| !previous_cids.contains(cid) || current_cids.contains(cid));

        for cid in update.local_cids {
            self.cid_to_handle.insert(cid, handle);
        }
        for (cid, token) in update.reset_tokens {
            self.cid_to_reset_token.insert(cid, token);
        }
        if update.established {
            queue_established_handle(
                &mut self.established_queue,
                &mut self.established_set,
                handle,
            );
        } else {
            unqueue_established_handle(
                &mut self.established_queue,
                &mut self.established_set,
                handle,
            );
        }
    }

    async fn flush_connection_result(
        &mut self,
        handle: ConnectionHandle,
        context: &str,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        let conn = self
            .connections
            .get_mut(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?;
        let now = Instant::now();
        let result = if let Err(error) = conn.check_expiry(now) {
            Err(error)
        } else if deadline.has_elapsed(now, SystemTime::now()) {
            Err(requested_deadline_timeout(
                "timed out flushing a managed QUIC connection",
            ))
        } else {
            conn.flush_before(deadline).await
        };
        let update = ConnectionUpdate::capture(conn);
        self.finish_connection_flush_result(
            handle,
            context,
            deadline.caller.is_some(),
            result,
            update,
        )
    }

    fn finish_connection_flush_result(
        &mut self,
        handle: ConnectionHandle,
        context: &str,
        requested_timeout_armed: bool,
        result: Result<(), QuicError>,
        update: ConnectionUpdate,
    ) -> Result<(), QuicError> {
        // A failed flush can still advance lifecycle state, issue or retire
        // connection IDs, queue establishment, or successfully transmit an
        // earlier datagram before the failing send. Reconcile that state before
        // deciding whether endpoint error policy retains the handle.
        self.apply_connection_update(handle, update);
        match result {
            Ok(()) => Ok(()),
            Err(err) => {
                let err = classify_armed_requested_io_timeout(
                    err,
                    requested_timeout_armed,
                    "timed out flushing a managed QUIC connection",
                );
                self.apply_connection_drive_error_policy(handle, context, &err);
                Err(err)
            }
        }
    }

    fn apply_connection_drive_error_policy(
        &mut self,
        handle: ConnectionHandle,
        context: &str,
        error: &QuicError,
    ) {
        let remove = if !error.is_retryable_drive_error() {
            true
        } else if is_requested_deadline_timeout(error) || error.is_transient_host_io_drive_error() {
            false
        } else if error.host_io_drive_error_kind().is_some() {
            let Some(successful_datagram_send_generation) = self
                .connections
                .get(&handle)
                .map(QuicConnection::successful_datagram_send_generation)
            else {
                return;
            };
            let state =
                self.host_io_drive_failures
                    .entry(handle)
                    .or_insert(ManagedHostIoFailureState {
                        failures: 0,
                        successful_datagram_send_generation,
                    });
            if state.successful_datagram_send_generation != successful_datagram_send_generation {
                state.failures = 0;
                state.successful_datagram_send_generation = successful_datagram_send_generation;
            }
            state.failures = state.failures.saturating_add(1);
            state.failures >= self.config.max_consecutive_host_io_failures
        } else {
            false
        };

        if remove {
            trace_server_event(|| {
                format!("{context} connection handle={handle} dropped after error: {error}")
            });
            self.remove_connection(handle);
        }
    }

    async fn flush_connection(&mut self, handle: ConnectionHandle, context: &str) {
        let _ = self
            .flush_connection_result(handle, context, SendDeadline::default())
            .await;
    }

    async fn route_datagram_to_connection(
        &mut self,
        handle: ConnectionHandle,
        data: &[u8],
        peer_addr: SocketAddr,
        ecn: Option<UdpEcnCodepoint>,
        deadline: SendDeadline,
        received_at: Instant,
    ) -> Result<(), QuicError> {
        let mut unauthenticated_terminal_error = None;
        let connection = self
            .connections
            .get_mut(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?;
        let feed_result =
            connection.feed_datagram_from_with_ecn_classified(data, peer_addr, ecn, received_at);
        if let Err(error) = feed_result {
            if error.is_retryable_untrusted_input() {
                trace_server_event(|| {
                    format!(
                    "routing datagram connection handle={handle} discarded unauthenticated input: {}",
                    error.error()
                )
                });
                // Earlier authenticated packets in the same coalesced
                // datagram may already have queued ACK/CRYPTO output. Discard
                // only the malformed suffix and preserve the common flush.
            } else {
                let authenticated = error.is_authenticated();
                let error = error.into_error();
                if !authenticated {
                    // An idle cutoff can close the handle before packet
                    // authentication. Retire it without letting an expired
                    // caller budget turn that result into a retryable timeout.
                    if connection.state() == crate::connection::ConnectionState::Closed {
                        self.remove_connection(handle);
                        return Err(error);
                    }
                    // A live connection can still have output from earlier
                    // authenticated packets in a coalesced datagram.
                    unauthenticated_terminal_error = Some(error);
                } else {
                    trace_server_event(|| {
                        format!(
                        "routing datagram connection handle={handle} closing after authenticated error: {error}"
                    )
                    });
                    return self
                        .terminate_authenticated_routed_error(handle, error, deadline)
                        .await;
                }
            }
        }
        let flush_result = self
            .flush_connection_result(handle, "routing datagram", deadline)
            .await;
        unauthenticated_terminal_error.map_or(flush_result, Err)
    }

    async fn terminate_authenticated_routed_error(
        &mut self,
        handle: ConnectionHandle,
        error: QuicError,
        deadline: SendDeadline,
    ) -> Result<(), QuicError> {
        let state = {
            let connection = self
                .connections
                .get_mut(&handle)
                .ok_or_else(|| unknown_connection_handle(handle))?;
            connection.terminate_after_fatal_drive_error(&error);
            connection.state()
        };

        if state == crate::connection::ConnectionState::Closed {
            self.remove_connection(handle);
        } else if state == crate::connection::ConnectionState::Closing {
            // The authenticated protocol error remains the authoritative local
            // result. The close-flush result only decides whether ordinary
            // endpoint policy retains the closing handle for another attempt.
            let _ = self
                .flush_connection_result(handle, "flushing authenticated transport close", deadline)
                .await;
        }
        Err(error)
    }

    fn receive_wait(
        &mut self,
        requested: Option<RequestedDeadline>,
        maintained_at: Instant,
        clocks: impl Fn() -> (Instant, SystemTime),
    ) -> ReceiveWait {
        let now = clocks().0;
        let internal = self
            .connections
            .values()
            .filter_map(|conn| {
                conn.recv_deadline_after_maintenance(
                    maintained_at,
                    now,
                    self.expired_internal_rearm_delay,
                )
            })
            .min();
        // The scan itself can cross another deadline on a busy endpoint.
        let (now, wall) = clocks();
        let internal =
            allow_receive_after_maintenance(&mut self.previous_short_wait, internal, now);
        ReceiveWait::new(requested, internal, now, wall)
    }

    fn connection_operation_deadline(
        requested: Option<RequestedDeadline>,
        focused_handle: Option<ConnectionHandle>,
        handle: ConnectionHandle,
        now: Instant,
    ) -> SendDeadline {
        let deadline = SendDeadline::from(requested);
        if requested.is_none() || focused_handle == Some(handle) {
            return deadline;
        }
        // Charge unrelated work to the caller as well as its own slice.
        // A wall deadline can move in either direction while the send waits.
        deadline.capped(Some(now + BACKGROUND_CONNECTION_FLUSH_SLICE))
    }

    async fn handle_connection_timeouts(
        &mut self,
        now: Instant,
        deadline: Option<RequestedDeadline>,
        focused_handle: Option<ConnectionHandle>,
    ) -> Result<(), QuicError> {
        let mut handles: Vec<ConnectionHandle> = self.connections.keys().copied().collect();
        // The requested deadline belongs to the focused operation. Maintain
        // that connection before any independently sliced background work can
        // consume the shared budget.
        prioritize_focused_handle(&mut handles, focused_handle);
        let mut closed_handles = Vec::new();
        let mut focused_error = None;

        for handle in handles {
            let should_flush = if let Some(conn) = self.connections.get_mut(&handle) {
                use crate::connection::ConnectionState;
                if let Err(error) = conn.handle_internal_timers(now) {
                    // Match expiry during flush. Finish the pass and retire
                    // every closed handle before returning the focused error.
                    if should_surface_connection_maintenance_error(focused_handle, handle) {
                        focused_error = Some(error);
                    }
                    closed_handles.push(handle);
                    false
                } else {
                    conn.state() != ConnectionState::Draining
                }
            } else {
                false
            };

            if should_flush {
                let flush_deadline = Self::connection_operation_deadline(
                    deadline,
                    focused_handle,
                    handle,
                    Instant::now(),
                );
                if let Err(error) = self
                    .flush_connection_result(handle, "flushing timed connection", flush_deadline)
                    .await
                {
                    if should_surface_connection_maintenance_error(focused_handle, handle) {
                        focused_error = Some(error);
                        // Preserve the focused caller's error, but do not stop
                        // unrelated connections from receiving maintenance.
                    } else {
                        // Endpoint-wide maintenance isolates errors from an
                        // unrelated connection. flush_connection_result already
                        // removes terminal connections; callers focused on a
                        // different handle must not observe this failure.
                    }
                }
            }
        }

        for handle in closed_handles {
            self.remove_connection(handle);
        }
        focused_error.map_or(Ok(()), Err)
    }

    /// Bind a QUIC endpoint to the given address.
    pub async fn bind(addr: SocketAddr, config: QuicServerConfig) -> Result<Self, QuicError> {
        let socket = crate::connection::bind_udp_socket(
            addr,
            config.initial_max_data,
            config.initial_max_stream_data,
        )
        .await?;
        Ok(Self {
            socket,
            config: Arc::new(config),
            gap_clock: GapClock::default(),
            connections: HashMap::new(),
            cid_to_handle: HashMap::new(),
            initial_dcid_to_handle: HashMap::new(),
            cid_to_reset_token: HashMap::new(),
            next_handle: 0,
            established_queue: VecDeque::new(),
            established_set: HashSet::new(),
            host_io_drive_failures: HashMap::new(),
            expired_internal_rearm_delay: EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
            previous_short_wait: false,
            recv_buf: vec![0u8; MAX_RECV_SIZE],
        })
    }

    /// Returns the local socket address this endpoint is bound to.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Accept a new fully-handshaked connection. Blocks until one is ready.
    /// Each managed handle is returned at most once.
    pub async fn accept(&mut self) -> Result<ConnectionHandle, QuicError> {
        loop {
            if let Some(handle) = dequeue_established_handle(&mut self.established_queue) {
                return Ok(handle);
            }
            self.drive_once().await?;
        }
    }

    /// Wait for an established connection for at most `timeout`.
    ///
    /// Returning `Ok(None)` leaves the endpoint ready for another bounded
    /// drive slice. This is useful when an outer multiplexer must release its
    /// own synchronization between UDP waits.
    pub async fn accept_with_timeout(
        &mut self,
        timeout: &Option<IOTimeout>,
    ) -> Result<Option<ConnectionHandle>, QuicError> {
        self.accept_with_timeout_progress(timeout)
            .await
            .map(|(handle, _)| handle)
    }

    /// Wait for an established connection for at most `timeout`. The progress
    /// flag is `false` for a previously queued handle. Otherwise it has the
    /// same meaning as the result of [`Self::drive_with_timeout`], including
    /// expiry during a stateless reply after the input was consumed.
    ///
    /// Each managed handle is returned at most once. A higher-level listener
    /// can use the progress flag to avoid applying an
    /// idle backoff while a multi-datagram handshake is actively advancing.
    pub async fn accept_with_timeout_progress(
        &mut self,
        timeout: &Option<IOTimeout>,
    ) -> Result<(Option<ConnectionHandle>, bool), QuicError> {
        if let Some(handle) = dequeue_established_handle(&mut self.established_queue) {
            return Ok((Some(handle), false));
        }
        let progress = self.drive_with_timeout(timeout).await?;
        Ok((
            dequeue_established_handle(&mut self.established_queue),
            progress,
        ))
    }

    /// Receive one datagram and route it; process pending sends for all connections.
    ///
    /// This can wait for socket input. After [`stream_recv`](Self::stream_recv)
    /// returns data without FIN, drain that stream with a non-empty buffer until
    /// it returns `(0, false)` before driving the endpoint again.
    pub async fn drive(&mut self) -> Result<(), QuicError> {
        self.drive_once().await
    }

    /// Drive once with an optional caller deadline.
    ///
    /// Returns `Ok(true)` after handling a datagram, including a silent discard.
    /// `Ok(false)` reports a timeout. The endpoint may already have consumed
    /// the datagram if the caller deadline expired while preparing or sending
    /// Version Negotiation, Retry or a stateless reset. With no caller deadline,
    /// servicing an internal timer without input can also return `Ok(false)`.
    ///
    /// If the budget runs out before receive, even a queued datagram stays
    /// on the socket until a later drive with a fresh deadline.
    /// Background flushes use the same deadline and have a separate
    /// one-millisecond limit each during a bounded drive.
    /// Prefer [`IOTimeout::monotonic`] for long waits. With a wall deadline
    /// and a protocol timer, idle receives recheck both clocks every 25 ms
    /// or sooner, which can require repeated UDP cancellation and rearming.
    pub async fn drive_with_timeout(
        &mut self,
        timeout: &Option<IOTimeout>,
    ) -> Result<bool, QuicError> {
        self.drive_once_for_handle_with_timeout(timeout.as_ref(), None)
            .await
    }

    /// Drive the shared endpoint for one connection while preserving failures
    /// from that connection instead of isolating them as background work.
    /// Expiry of its closing or draining period returns
    /// [`QuicError::ConnectionDraining`] before another socket wait. If a
    /// datagram was already received, routing it precedes this error.
    /// An expired idle timer returns [`QuicError::ConnectionClosed`] and
    /// retires the handle even when the caller deadline also elapsed.
    /// The progress flag follows [`Self::drive_with_timeout`], including
    /// the case where a stateless reply times out after a receive.
    pub async fn drive_connection_with_timeout(
        &mut self,
        handle: ConnectionHandle,
        timeout: &Option<IOTimeout>,
    ) -> Result<bool, QuicError> {
        let deadline = timeout
            .as_ref()
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.drive_connection_before(handle, deadline).await
    }

    /// Drive once as in [`Self::drive_connection_with_timeout`], returning
    /// whether the selected connection's authenticated receive time advanced.
    /// Use this hint for idle backoff. Two packets in one clock tick can
    /// produce `false`, and `true` does not guarantee new stream credit.
    pub async fn drive_connection_with_timeout_progress(
        &mut self,
        handle: ConnectionHandle,
        timeout: &Option<IOTimeout>,
    ) -> Result<bool, QuicError> {
        let deadline = timeout.map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.drive_connection_before_progress(handle, deadline)
            .await
    }

    async fn drive_connection_before_progress(
        &mut self,
        handle: ConnectionHandle,
        deadline: Option<RequestedDeadline>,
    ) -> Result<bool, QuicError> {
        let before = self.get_conn_mut(handle)?.last_receive_time();
        self.drive_connection_before(handle, deadline).await?;
        Ok(self
            .connections
            .get(&handle)
            .is_some_and(|conn| conn.last_receive_time() > before))
    }

    async fn drive_connection_before(
        &mut self,
        handle: ConnectionHandle,
        deadline: Option<RequestedDeadline>,
    ) -> Result<bool, QuicError> {
        self.get_conn_mut(handle)?;
        self.drive_once_for_handle_before(deadline, Some(handle), Instant::now)
            .await
    }

    /// Internal: receive one datagram, route, and flush all connections.
    async fn drive_once(&mut self) -> Result<(), QuicError> {
        self.drive_once_for_handle_with_timeout(None, None)
            .await
            .map(|_| ())
    }

    /// Drive once with the progress semantics of [`Self::drive_with_timeout`].
    ///
    /// Internal connection deadlines wake the receive so timers can be
    /// serviced, but do not consume a longer caller-supplied timeout.
    /// Relative waits retain their monotonic origin. An explicit wall
    /// deadline competing with a protocol timer uses bounded monotonic
    /// slices so both clocks are sampled again after each idle slice.
    #[cfg(test)]
    async fn drive_once_with_timeout(
        &mut self,
        requested_timeout: Option<&IOTimeout>,
    ) -> Result<bool, QuicError> {
        self.drive_once_for_handle_with_timeout(requested_timeout, None)
            .await
    }

    async fn drive_once_for_handle_with_timeout(
        &mut self,
        requested_timeout: Option<&IOTimeout>,
        focused_handle: Option<ConnectionHandle>,
    ) -> Result<bool, QuicError> {
        // Preserve the caller's clock across protocol wakeups. Only a wall
        // deadline competing with a monotonic timer needs bounded rechecks.
        let requested_deadline = requested_timeout
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.drive_once_for_handle_before(requested_deadline, focused_handle, Instant::now)
            .await
    }

    async fn drive_once_for_handle_before(
        &mut self,
        requested_deadline: Option<RequestedDeadline>,
        focused_handle: Option<ConnectionHandle>,
        mut expiry_clock: impl FnMut() -> Instant,
    ) -> Result<bool, QuicError> {
        let result = self
            .receive_and_route(requested_deadline, focused_handle, &mut expiry_clock)
            .await;
        // Finish routing a datagram we already consumed, even if another
        // connection reached its close or idle deadline.
        self.check_focused_expiry(focused_handle, expiry_clock)?;
        result
    }

    fn check_focused_expiry(
        &mut self,
        focus: Option<ConnectionHandle>,
        now: impl FnOnce() -> Instant,
    ) -> Result<(), QuicError> {
        let Some(handle) = focus else { return Ok(()) };
        let Some(conn) = self.connections.get_mut(&handle) else {
            return Ok(());
        };
        let Err(error) = conn.check_expiry(now()) else {
            return Ok(());
        };
        self.remove_connection(handle);
        Err(error)
    }

    async fn receive_and_route(
        &mut self,
        requested_deadline: Option<RequestedDeadline>,
        focused_handle: Option<ConnectionHandle>,
        expiry_clock: &mut impl FnMut() -> Instant,
    ) -> Result<bool, QuicError> {
        let ReceivedDatagram {
            len,
            peer_addr,
            ecn,
            received_at,
        } = loop {
            let started = Instant::now();
            if let Err(error) = self
                .handle_connection_timeouts(started, requested_deadline, focused_handle)
                .await
            {
                if is_timeout_error(&error)
                    && requested_deadline.is_some_and(|deadline| {
                        deadline.has_elapsed(Instant::now(), SystemTime::now())
                    })
                {
                    return Ok(false);
                }
                return Err(error);
            }
            // The focus was maintained first. Background flushes can cross
            // its cutoff before the shared socket gets a receive window.
            self.check_focused_expiry(focused_handle, &mut *expiry_clock)?;
            let mut wait = self.receive_wait(requested_deadline, started, || {
                (Instant::now(), SystemTime::now())
            });
            let received = wait.recv(&mut self.socket, &mut self.recv_buf).await;
            // The socket serves every connection, including when a different
            // owner is waiting. Account for quiet waits before routing byte zero.
            self.gap_clock.advance(started.elapsed());
            match received {
                Ok(result) => {
                    self.expired_internal_rearm_delay = EXPIRED_INTERNAL_DEADLINE_REARM_DELAY;
                    self.previous_short_wait = false;
                    break result;
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    let now = Instant::now();
                    self.expired_internal_rearm_delay = next_expired_internal_rearm_delay(
                        self.expired_internal_rearm_delay,
                        self.next_connection_deadline(),
                        started,
                    );
                    if !wait.caller_timeout
                        && requested_deadline.is_some_and(|deadline| {
                            !deadline.has_elapsed(Instant::now(), SystemTime::now())
                        })
                    {
                        continue;
                    }
                    if let Err(error) = self
                        .handle_connection_timeouts(now, requested_deadline, focused_handle)
                        .await
                    {
                        if is_timeout_error(&error)
                            && requested_deadline.is_some_and(|deadline| {
                                deadline.has_elapsed(Instant::now(), SystemTime::now())
                            })
                        {
                            return Ok(false);
                        }
                        return Err(error);
                    }
                    return Ok(false);
                }
                Err(e) => return Err(QuicError::Io(e)),
            }
        };
        let data = self.recv_buf[..len].to_vec();

        let cid_len = self.config.cid_len as usize;
        let parsed = match header::parse_header(&data, cid_len) {
            Ok(h) => h,
            Err(_) => return Ok(true),
        };

        if let Some((dcid, scid)) = version_negotiation_ids(&parsed) {
            return bounded_stateless_send_outcome(
                send_version_negotiation(
                    &mut self.socket,
                    peer_addr,
                    &dcid,
                    &scid,
                    requested_deadline,
                )
                .await,
            );
        }

        // Extract the received DCID (which is our local CID)
        let dcid_bytes = match &parsed {
            PacketHeader::Long(h) => h.dcid.as_slice().to_vec(),
            PacketHeader::Short(h) => h.dcid.as_slice().to_vec(),
            PacketHeader::VersionNegotiation { .. } => return Ok(true),
        };

        // During the handshake a peer may still use its initial DCID.
        // Both routes must preserve the selected connection's terminal error.
        if let Some(&handle) = self
            .cid_to_handle
            .get(&dcid_bytes)
            .or_else(|| self.initial_dcid_to_handle.get(&dcid_bytes))
        {
            let route_deadline = Self::connection_operation_deadline(
                requested_deadline,
                focused_handle,
                handle,
                Instant::now(),
            );
            if let Err(error) = self
                .route_datagram_to_connection(
                    handle,
                    &data,
                    peer_addr,
                    ecn,
                    route_deadline,
                    received_at,
                )
                .await
            {
                if focused_handle == Some(handle) {
                    return Err(error);
                }
            }
            return Ok(true);
        }

        if let Some(token) = self.cid_to_reset_token.get(&dcid_bytes).copied() {
            if let Some(mut packet) = QuicConnection::encode_stateless_reset(token, data.len()) {
                return bounded_stateless_send_outcome(
                    send_stateless_datagram_before(
                        &mut self.socket,
                        peer_addr,
                        &mut packet,
                        requested_deadline,
                        "stateless-reset send deadline elapsed",
                    )
                    .await,
                );
            }
            return Ok(true);
        }

        // New connection — must be an Initial packet
        let (initial_dcid, scid, initial_token) = match &parsed {
            PacketHeader::Long(h) if h.packet_type == LongPacketType::Initial => {
                let fields =
                    crate::packet::initial::parse_initial_fields(&data, h.header_len, h.first_byte)
                        .ok();
                let token = fields.map_or(&[][..], |f| f.token);
                (h.dcid.clone(), h.scid.clone(), token)
            }
            _ => return Ok(true),
        };

        if !self.has_connection_capacity() {
            trace_server_event(|| {
                format!(
                    "dropping new Initial from {peer_addr}: endpoint connection limit {} reached",
                    self.config.max_connections
                )
            });
            return Ok(true);
        }

        let (original_dcid, retry_source_connection_id, peer_address_validated) =
            match evaluate_initial_token(
                self.config.require_retry,
                initial_token,
                &peer_addr,
                &initial_dcid,
                &self.config.retry_secret,
            )? {
                InitialTokenDecision::SendRetry => {
                    return bounded_stateless_send_outcome(
                        send_retry_for_initial(
                            &mut self.socket,
                            peer_addr,
                            &initial_dcid,
                            &scid,
                            self.config.cid_len,
                            &self.config.retry_secret,
                            requested_deadline,
                        )
                        .await,
                    );
                }
                InitialTokenDecision::Drop => return Ok(true),
                InitialTokenDecision::Proceed {
                    original_dcid,
                    retry_source_connection_id,
                    peer_address_validated,
                } => (
                    original_dcid,
                    retry_source_connection_id,
                    peer_address_validated,
                ),
            };

        let local_cid = ConnectionId::generate(self.config.cid_len);
        let local_cid_bytes = local_cid.as_slice().to_vec();
        let stateless_reset_token = (self.config.cid_len != 0).then(generate_stateless_reset_token);

        let mut transport_params = packet::LocalTransportParameters::new(
            self.config.initial_max_data,
            self.config.initial_max_stream_data,
            DEFAULT_INITIAL_MAX_STREAMS_BIDI,
            DEFAULT_INITIAL_MAX_STREAMS_UNI,
        );
        transport_params.max_idle_timeout_ms = DEFAULT_IDLE_TIMEOUT_MS;
        transport_params.stateless_reset_token = stateless_reset_token;
        transport_params.max_udp_payload_size = MAX_LOCAL_UDP_PAYLOAD_SIZE as u64;
        transport_params.original_destination_connection_id = Some(original_dcid.clone());
        transport_params.initial_source_connection_id = Some(local_cid.clone());
        transport_params.retry_source_connection_id = retry_source_connection_id.clone();

        let encoded = packet::encode_transport_parameters(&transport_params)?;

        let tls = rustls::quic::ServerConnection::new(
            Arc::new(self.config.tls_config.clone()),
            rustls::quic::Version::V1,
            encoded,
        )
        .map_err(QuicError::Tls)?;

        let conn_socket = self.socket.try_clone()?;

        let mut conn = QuicConnection::new_server(
            conn_socket,
            peer_addr,
            local_cid,
            scid,
            tls,
            &transport_params,
            initial_dcid.as_slice(),
            original_dcid,
            retry_source_connection_id,
            Some(self.config.retry_secret),
            peer_address_validated,
        )?;
        if let Some(token) = stateless_reset_token {
            conn.set_primary_local_stateless_reset_token(token);
        }

        conn.attach_endpoint(&self.gap_clock);
        if let Err(err) = conn.feed_datagram_from_with_ecn(&data, peer_addr, ecn, received_at) {
            trace_server_event(|| {
                format!("dropping new connection from {peer_addr} after receive error: {err}")
            });
            return Ok(true);
        }
        if let Err(err) = conn.flush_before(requested_deadline.into()).await {
            let err = classify_armed_requested_io_timeout(
                err,
                requested_deadline.is_some(),
                "timed out flushing a new managed QUIC connection",
            );
            if !is_timeout_error(&err) {
                trace_server_event(|| {
                    format!("dropping new connection from {peer_addr} after flush error: {err}")
                });
                return Ok(true);
            }
            // A bounded endpoint slice can expire while pacing the first
            // handshake flight. `flush_before` restores unsent frames so
            // the next driver slice can continue on this connection.
        }

        let handle = self.next_handle;
        self.next_handle += 1;

        self.cid_to_handle.insert(local_cid_bytes, handle);
        register_connection_cids(&mut self.cid_to_handle, handle, &conn);
        register_connection_reset_tokens(&mut self.cid_to_reset_token, &conn);
        self.initial_dcid_to_handle
            .insert(initial_dcid.as_slice().to_vec(), handle);

        if conn.is_established() {
            queue_established_handle(
                &mut self.established_queue,
                &mut self.established_set,
                handle,
            );
        }
        self.connections.insert(handle, conn);

        Ok(true)
    }

    // ---- Delegated stream API ----

    /// Return the current state of one managed connection.
    ///
    /// An unknown or already-reaped handle returns an internal transport error.
    pub fn connection_state(
        &self,
        handle: ConnectionHandle,
    ) -> Result<crate::connection::ConnectionState, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .state())
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn receive_initial_gap_for_test(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        empty_opener: bool,
        since: Instant,
    ) -> Result<(), QuicError> {
        self.get_conn_mut(handle)?
            .receive_initial_gap_for_test(stream_id, empty_opener, since)
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn force_data_received_without_final_size_for_test(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
    ) -> Result<(), QuicError> {
        self.get_conn_mut(handle)?
            .force_data_received_without_final_size_for_test(stream_id)
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn preload_cancelled_receive_capacity_for_test(
        &mut self,
        handle: ConnectionHandle,
        available_slots: usize,
    ) -> Result<(), QuicError> {
        self.get_conn_mut(handle)?
            .preload_cancelled_receive_capacity_for_test(available_slots);
        Ok(())
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn set_connection_next_paced_send_time_for_test(
        &mut self,
        handle: ConnectionHandle,
        deadline: Instant,
    ) -> Result<(), QuicError> {
        self.get_conn_mut(handle)?
            .set_next_paced_send_time_for_test(deadline);
        Ok(())
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn truncated_initial_for_connection_for_test(
        &self,
        handle: ConnectionHandle,
    ) -> Result<Vec<u8>, QuicError> {
        let connection = self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?;
        let local_cids = connection.local_cid_bytes();
        let dcid = local_cids.first().ok_or_else(|| {
            QuicError::Transport(
                crate::error::TransportErrorCode::InternalError,
                format!("connection handle {handle} has no local connection ID"),
            )
        })?;
        let mut datagram = Vec::new();
        header::encode_long_header(
            LongPacketType::Initial,
            &ConnectionId::from_slice(dcid),
            &ConnectionId::from_slice(&[0x42; 8]),
            1,
            &mut datagram,
        );
        Ok(datagram)
    }

    /// Open a new bidirectional stream on a connection.
    ///
    /// [`QuicError::RetiredReceiveCancellationCapacityExhausted`] or
    /// [`QuicError::RetiredReceiveResetCapacityExhausted`] means one of the two
    /// independent terminal-notification histories filled its per-connection
    /// quota. Applications that no longer retain every completed stream ID
    /// should call [`Self::drain_retired_stream_errors`] before retrying.
    pub fn open_bidi_stream(&mut self, handle: ConnectionHandle) -> Result<StreamId, QuicError> {
        self.get_conn_mut(handle)?.open_bidi_stream()
    }

    /// Open a new unidirectional stream on a connection.
    pub fn open_uni_stream(&mut self, handle: ConnectionHandle) -> Result<StreamId, QuicError> {
        self.get_conn_mut(handle)?.open_uni_stream()
    }

    /// Whether further application writes are closed, as in [`QuicConnection::stream_send_closed`].
    pub fn stream_send_closed(
        &self,
        handle: ConnectionHandle,
        id: StreamId,
    ) -> Result<bool, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .stream_send_closed(id))
    }

    /// Whether the connection has STREAM frames queued on any path.
    /// Application schedulers can wait for these frames to leave the send queue
    /// before selecting the next stream. Data already in flight is excluded.
    pub fn has_queued_stream_data(&self, handle: ConnectionHandle) -> Result<bool, QuicError> {
        Ok(self.queued_stream_ids(handle)?.next().is_some())
    }

    /// Stream IDs of queued STREAM frames on any path, including FIN and
    /// retransmissions. An ID can appear more than once. Frames already in
    /// flight are excluded.
    pub fn queued_stream_ids(
        &self,
        handle: ConnectionHandle,
    ) -> Result<impl Iterator<Item = StreamId> + '_, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .queued_stream_ids())
    }

    /// Write data to a stream.
    pub fn stream_send(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) -> Result<usize, QuicError> {
        self.get_conn_mut(handle)?.stream_send(stream_id, data, fin)
    }

    /// Flush pending frames for one managed connection.
    ///
    /// Unlike [`Self::flush_all`], this preserves and returns the target
    /// connection's original send error. A caller-supplied timeout bounds both
    /// pacing delay and UDP socket readiness; timeout leaves the connection in
    /// the endpoint so the caller can decide whether to abandon it.
    pub async fn flush_connection_with_timeout(
        &mut self,
        handle: ConnectionHandle,
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        let deadline = timeout
            .as_ref()
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.flush_connection_result(handle, "flushing requested connection", deadline.into())
            .await
    }

    /// Remove a managed connection immediately without attempting wire close.
    ///
    /// This is intended for higher protocol bootstrap failures where the
    /// connection cannot safely remain reachable or be retried.
    pub fn abandon_connection(&mut self, handle: ConnectionHandle) -> bool {
        let existed = self.connections.contains_key(&handle);
        if existed {
            self.remove_connection(handle);
        }
        existed
    }

    /// Write an entire application buffer, waiting for QUIC flow-control credit.
    ///
    /// The endpoint is driven whenever [`Self::stream_send`] reports a short
    /// write so peer `MAX_DATA` and `MAX_STREAM_DATA` updates can arrive. The
    /// convenience call uses [`DEFAULT_STREAM_SEND_TIMEOUT`].
    /// If an error occurs after a prefix is accepted,
    /// [`QuicError::StreamSendIncomplete`] reports the accepted byte count;
    /// retrying the complete buffer would duplicate bytes.
    pub async fn stream_send_all(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) -> Result<(), QuicError> {
        self.stream_send_all_with_timeout(
            handle,
            stream_id,
            data,
            fin,
            &Some(IOTimeout::Duration(DEFAULT_STREAM_SEND_TIMEOUT)),
        )
        .await
    }

    /// Write an entire application buffer with an optional overall deadline.
    ///
    /// A relative timeout is captured once across every endpoint drive.
    /// `None` can remain pending until peer credit arrives, endpoint lifecycle
    /// handling closes the connection, or the transport driver reports a
    /// terminal failure. Terminal local reactor shutdown interrupting a
    /// flow-control wait reports the typed [`QuicError::ReactorShutdown`],
    /// never [`QuicError::ConnectionDraining`].
    /// If the operation fails after queuing a prefix,
    /// [`QuicError::StreamSendIncomplete`] reports the accepted byte count.
    /// Success queues the complete buffer and FIN; callers still flush or drive
    /// the endpoint to transmit the queued frames.
    pub async fn stream_send_all_with_timeout(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        let mut driver = EndpointStreamSendDriver {
            endpoint: self,
            handle,
            stream_id,
        };
        drive_stream_send_all_with_timeout(&mut driver, data, fin, timeout).await
    }

    /// Cancel both directions of an application stream.
    ///
    /// The resulting `STOP_SENDING` and `RESET_STREAM` frames are transmitted
    /// by the next [`flush_all`](Self::flush_all) or [`drive`](Self::drive).
    /// A defensive receive-state invariant failure terminates the delegated
    /// connection and returns [`QuicError::InternalInvariant`]; that result is
    /// not a recoverable per-stream cancellation failure.
    pub fn cancel_stream(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        application_error_code: u64,
    ) -> Result<bool, QuicError> {
        self.get_conn_mut(handle)?
            .cancel_stream(stream_id, application_error_code)
    }

    /// Drain terminal reset and cancellation errors retained after stream GC.
    ///
    /// This endpoint-managed form is useful when higher layers no longer
    /// retain every completed stream ID. The returned errors are delivered
    /// exactly once and have unspecified order. Unread local-cancellation and
    /// peer-reset notifications use independent quotas, and either full history
    /// can backpressure local bidirectional stream opens until it is drained.
    pub fn drain_retired_stream_errors(
        &mut self,
        handle: ConnectionHandle,
    ) -> Result<Vec<(StreamId, QuicError)>, QuicError> {
        Ok(self.get_conn_mut(handle)?.drain_retired_stream_errors())
    }

    /// Abandon a stream without retaining terminal receive notifications.
    ///
    /// Use this when the higher protocol has permanently discarded the stream
    /// and will never call [`Self::stream_recv`] for it again. Once peer FIN or
    /// RESET_STREAM supplies the final size, the discarded receive half becomes
    /// eligible for transport GC and peer stream-credit replenishment when an
    /// independent send half is also terminal, without consuming
    /// retired-notification capacity. As a defensive invariant check, a future
    /// internal transition that failed to select a valid terminal receive
    /// target would enter peer-visible connection closing and return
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
        handle: ConnectionHandle,
        stream_id: StreamId,
        application_error_code: u64,
    ) -> Result<bool, QuicError> {
        self.get_conn_mut(handle)?
            .abandon_stream(stream_id, application_error_code)
    }

    /// Discard incoming stream data while allowing queued outgoing data and FIN to arrive.
    pub fn abandon_stream_receive(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        code: u64,
    ) -> Result<bool, QuicError> {
        self.get_conn_mut(handle)?
            .abandon_stream_receive(stream_id, code)
    }

    /// Whether transport state for `stream_id` is still live on a connection.
    pub fn is_stream_active(
        &self,
        handle: ConnectionHandle,
        stream_id: StreamId,
    ) -> Result<bool, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .is_stream_active(stream_id))
    }

    /// Whether a stream's receive half can still produce data or an unconsumed
    /// one-shot reset/cancellation notification.
    ///
    /// Retained one-shot reset/cancellation notifications keep this `true`
    /// after stream GC. FIN is consumed by [`Self::stream_recv`] before this
    /// predicate becomes `false`; subsequent reads may still return the
    /// idempotent `(0, true)` sentinel. Send-only streams have no receive half
    /// and return `false`, as do unknown stream IDs; an unknown connection
    /// handle returns an error.
    pub fn is_stream_receive_active(
        &self,
        handle: ConnectionHandle,
        stream_id: StreamId,
    ) -> Result<bool, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .is_stream_receive_active(stream_id))
    }

    /// Read data from a stream.
    ///
    /// Returns `(bytes_read, fin)`. Drain buffered data with a non-empty `buf`
    /// by reading while `bytes_read > 0`; call [`drive`](Self::drive) only after
    /// `(0, false)`. A zero-length buffer never copies or consumes buffered data,
    /// so it cannot establish that the stream is drained and must not be used as
    /// the drain signal. It can still report a known FIN at the current receive
    /// offset or surface a pending stream-reset or local-cancellation error. A
    /// terminal stream error is
    /// reported exactly once: observing it marks the reset as read, so later
    /// reads return `(0, false)`. Direct endpoint callers that choose an
    /// empty-buffer probe must not discard that error. [`crate::QuicStream`]
    /// instead follows the conventional zero-length `AsyncRead` no-op and does
    /// not delegate such a probe to this method. Explicitly discarded resets also
    /// return `(0, false)` without recreating a terminal notification; use
    /// [`Self::is_stream_receive_active`] to distinguish that terminal result
    /// from backpressure. Driving after a partial read can wait for another
    /// datagram while this stream still has readable bytes buffered. If
    /// internally inconsistent state retains a terminal notification before
    /// its receive state is terminal, or if `ResetRecvd` retains no notice,
    /// this leaves the stream untouched, enters peer-visible connection closing,
    /// and returns [`QuicError::InternalInvariant`].
    pub fn stream_recv(
        &mut self,
        handle: ConnectionHandle,
        stream_id: StreamId,
        buf: &mut [u8],
    ) -> Result<(usize, bool), QuicError> {
        self.get_conn_mut(handle)?.stream_recv(stream_id, buf)
    }

    /// Find an incoming bidirectional stream with readable data or an unread
    /// terminal receive event.
    pub fn accept_incoming_bidi(&self, handle: ConnectionHandle) -> Option<StreamId> {
        self.connections.get(&handle)?.accept_incoming_bidi()
    }

    /// Initial reassembly gaps for one connection, including incoming
    /// unidirectional streams. See [`QuicConnection::incoming_stream_gaps`].
    pub fn incoming_stream_gaps(
        &self,
        handle: ConnectionHandle,
    ) -> Result<impl Iterator<Item = (StreamId, InitialStreamGap)> + '_, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .incoming_stream_gaps())
    }

    /// Iterate over peer bidirectional streams with contiguous data or unread terminal
    /// events. An owner can skip streams already assigned to active readers
    /// without consuming their data or returning flow-control credit.
    pub fn incoming_bidi_stream_ids(
        &self,
        handle: ConnectionHandle,
    ) -> Result<impl Iterator<Item = StreamId> + '_, QuicError> {
        Ok(self
            .connections
            .get(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))?
            .incoming_bidi_stream_ids())
    }

    /// Find an incoming unidirectional stream with readable data or an unread
    /// terminal receive event.
    pub fn accept_incoming_uni(&self, handle: ConnectionHandle) -> Option<StreamId> {
        self.connections.get(&handle)?.accept_incoming_uni()
    }

    /// Peer-visible remotely-initiated bidirectional stream limit for `handle`.
    ///
    /// See [`QuicConnection::advertised_remote_bidi_stream_limit`].
    pub fn advertised_remote_bidi_stream_limit(
        &self,
        handle: ConnectionHandle,
    ) -> Result<u64, QuicError> {
        self.connections
            .get(&handle)
            .map(QuicConnection::advertised_remote_bidi_stream_limit)
            .ok_or_else(|| unknown_connection_handle(handle))
    }

    /// Snapshot peer unidirectional streams with readable data or unread terminal events.
    pub fn incoming_uni_stream_ids(&self, handle: ConnectionHandle) -> Vec<StreamId> {
        self.connections
            .get(&handle)
            .map(QuicConnection::incoming_uni_stream_ids)
            .unwrap_or_default()
    }

    /// Close a connection.
    pub async fn close_connection(
        &mut self,
        handle: ConnectionHandle,
        error_code: u64,
        reason: &[u8],
    ) -> Result<(), QuicError> {
        self.close_connection_before(handle, error_code, reason, None)
            .await
    }

    /// Close a connection under a caller-supplied send deadline.
    ///
    /// The deadline bounds pacing delay and UDP socket readiness. Any failure,
    /// including timeout, removes the managed connection so a caller holding a
    /// shared endpoint lock cannot leave a half-closed handle behind.
    pub async fn close_connection_with_timeout(
        &mut self,
        handle: ConnectionHandle,
        error_code: u64,
        reason: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> Result<(), QuicError> {
        let deadline = timeout
            .as_ref()
            .copied()
            .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
        self.close_connection_before(handle, error_code, reason, deadline)
            .await
    }

    async fn close_connection_before(
        &mut self,
        handle: ConnectionHandle,
        error_code: u64,
        reason: &[u8],
        deadline: Option<RequestedDeadline>,
    ) -> Result<(), QuicError> {
        let close_result = match self.connections.get_mut(&handle) {
            Some(conn) => conn.close_before(error_code, reason, deadline).await,
            None => return Ok(()),
        };

        if let Err(err) = close_result {
            trace_server_event(|| {
                format!("closing connection handle={handle} failed; dropping handle: {err}")
            });
            self.remove_connection(handle);
            return Err(err);
        }
        unqueue_established_handle(
            &mut self.established_queue,
            &mut self.established_set,
            handle,
        );
        Ok(())
    }

    /// Send pending frames for all managed connections.
    ///
    /// Per-connection flush failures are isolated to the failing handle and do
    /// not abort the endpoint-wide pass.
    pub async fn flush_all(&mut self) {
        let handles: Vec<ConnectionHandle> = self.connections.keys().copied().collect();
        for handle in handles {
            self.flush_connection(handle, "flushing all managed connections")
                .await;
        }
    }

    fn get_conn_mut(&mut self, handle: ConnectionHandle) -> Result<&mut QuicConnection, QuicError> {
        self.connections
            .get_mut(&handle)
            .ok_or_else(|| unknown_connection_handle(handle))
    }

    fn remove_connection(&mut self, handle: ConnectionHandle) {
        let previous_cids = cids_for_handle(&self.cid_to_handle, handle);
        self.connections.remove(&handle);
        self.cid_to_handle.retain(|_, h| *h != handle);
        self.initial_dcid_to_handle.retain(|_, h| *h != handle);
        self.cid_to_reset_token
            .retain(|cid, _| !previous_cids.contains(cid));
        self.host_io_drive_failures.remove(&handle);
        unqueue_established_handle(
            &mut self.established_queue,
            &mut self.established_set,
            handle,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        bounded_stateless_send_outcome, dequeue_established_handle, evaluate_initial_token,
        prioritize_focused_handle, queue_established_handle,
        should_ignore_listener_connection_error, should_surface_connection_maintenance_error,
        unqueue_established_handle, ConnectionHandle, ConnectionUpdate, InitialTokenDecision,
        QuicEndpoint, QuicServerConfig, RequestedDeadline, SendDeadline,
        EXPIRED_INTERNAL_DEADLINE_REARM_DELAY, MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES,
    };
    use crate::client::{QuicClient, QuicClientConfig};
    use crate::connection::{ConnectionState, QuicConnection};
    use crate::deadline::{
        is_requested_deadline_timeout, next_expired_internal_rearm_delay,
        requested_deadline_timeout, MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
    };
    use crate::error::QuicError;
    use crate::frame::stream::StreamFrame;
    use crate::frame::Frame;
    use crate::packet::header::{self, LongPacketType, PacketNumberSpace};
    use crate::packet::{self, retry, ConnectionId};
    use crate::transport::stream_manager::RecvState;
    use rcgen::{CertifiedKey, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{RootCertStore, ServerConfig};
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use starfish_reactor::reactor::Reactor;
    use std::collections::{HashSet, VecDeque};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};

    #[test]
    fn endpoint_wide_maintenance_never_surfaces_background_errors() {
        assert!(!should_surface_connection_maintenance_error(None, 7));
        assert!(!should_surface_connection_maintenance_error(Some(8), 7));
        assert!(should_surface_connection_maintenance_error(Some(7), 7));
        assert!(
            QuicEndpoint::connection_operation_deadline(None, None, 7, Instant::now())
                .cutoff
                .is_none()
        );
    }

    #[test]
    fn background_flush_observes_wall_steps_and_monotonic_cutoffs() {
        use crate::deadline::pacing_wake;

        let start = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let caller = Some(RequestedDeadline::Absolute(
            wall + Duration::from_micros(300),
        ));
        let slice = start + Duration::from_millis(1);
        let paced = start + Duration::from_secs(1);
        for focus in [None, Some(8)] {
            let send = QuicEndpoint::connection_operation_deadline(caller, focus, 7, start);
            // These are the two inputs to tracked UDP submission. A wall
            // step cannot change the slice or replace the caller's deadline.
            assert_eq!((send.caller, send.cutoff), (caller, Some(slice)));
            let now = start + Duration::from_micros(100);
            let forward = wall + Duration::from_secs(1);
            let backward = wall - Duration::from_secs(1);
            assert!(send.has_elapsed(now, forward));
            assert_eq!(
                pacing_wake(paced, send.cutoff, send.caller, now, forward),
                now
            );
            // The initial 300 us projection has elapsed, but both clocks
            // still allow a send after the backward step.
            let later = start + Duration::from_micros(500);
            assert!(!send.has_elapsed(later, backward));
            assert_eq!(
                pacing_wake(paced, send.cutoff, send.caller, later, backward),
                slice
            );
            assert!(send.has_elapsed(slice, backward));
            let cutoff = start + Duration::from_micros(750);
            let capped = send.capped(Some(cutoff)).capped(Some(paced));
            assert_eq!((capped.caller, capped.cutoff), (caller, Some(cutoff)));
            assert!(capped.has_elapsed(cutoff, backward));
        }
        let focused = QuicEndpoint::connection_operation_deadline(caller, Some(7), 7, start);
        assert_eq!((focused.caller, focused.cutoff), (caller, None));
    }

    #[test]
    fn listener_surfaces_local_internal_invariants() {
        assert!(!should_ignore_listener_connection_error(
            &QuicError::ReactorShutdown
        ));
        assert!(!should_ignore_listener_connection_error(
            &QuicError::InternalInvariant {
                reason: "local receive state corruption".into(),
            }
        ));
        assert!(should_ignore_listener_connection_error(
            &QuicError::ConnectionDraining
        ));
        assert!(should_ignore_listener_connection_error(
            &QuicError::UnauthenticatedDatagram {
                source: Box::new(QuicError::InvalidPacket("untrusted Initial".into())),
            }
        ));
        assert!(!should_ignore_listener_connection_error(
            &QuicError::InvalidPacket("local header protection failed".into())
        ));
    }

    #[test]
    fn focused_connection_is_maintained_before_background_handles() {
        for handles in [vec![25, 26, 27], vec![27, 26, 25], vec![26, 25, 27]] {
            let mut handles = handles;
            prioritize_focused_handle(&mut handles, Some(25));
            assert_eq!(handles.first(), Some(&25));
        }

        let mut handles = vec![26, 27];
        prioritize_focused_handle(&mut handles, Some(25));
        assert_eq!(handles, vec![26, 27]);
    }

    #[test]
    fn stateless_reply_keeps_the_drive_deadline_through_delayed_submission() {
        let start = Instant::now();
        let budget = Duration::from_secs(60);
        let submitted = start + budget;
        let wall = SystemTime::now() + budget;
        for deadline in [
            RequestedDeadline::capture(IOTimeout::Duration(budget), start),
            RequestedDeadline::Absolute(wall),
        ] {
            let timeout = super::stateless_send_timeout(Some(deadline), "reply")
                .unwrap()
                .unwrap();
            // Model a handoff that uses up the rest of the drive budget.
            let armed = RequestedDeadline::capture(timeout, submitted);
            assert_eq!(armed, deadline);
            assert!(armed.has_elapsed(submitted, wall));
        }
        assert!(super::stateless_send_timeout(None, "reply")
            .unwrap()
            .is_none());
    }

    #[test]
    fn stateless_requested_deadline_expiry_is_a_bounded_drive_outcome() {
        for expired in [
            RequestedDeadline::capture(IOTimeout::Duration(Duration::ZERO), Instant::now()),
            RequestedDeadline::Absolute(SystemTime::UNIX_EPOCH),
        ] {
            let result = super::stateless_send_timeout(Some(expired), "reply").map(|_| ());
            assert!(!bounded_stateless_send_outcome(result).unwrap());
        }
        assert!(
            !bounded_stateless_send_outcome(Err(crate::deadline::requested_deadline_timeout(
                "stateless response deadline elapsed"
            )))
            .unwrap()
        );

        let unrelated = QuicError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "unrelated socket timeout",
        ));
        assert!(matches!(
            bounded_stateless_send_outcome(Err(unrelated)),
            Err(QuicError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut
        ));
        assert!(bounded_stateless_send_outcome(Ok(())).unwrap());
    }

    #[test]
    fn established_queue_side_index_prevents_duplicates() {
        let mut queue = VecDeque::new();
        let mut announced = HashSet::new();

        queue_established_handle(&mut queue, &mut announced, 7);
        queue_established_handle(&mut queue, &mut announced, 7);

        assert_eq!(queue.len(), 1);
        assert_eq!(dequeue_established_handle(&mut queue), Some(7));
        assert!(queue.is_empty());
        assert!(announced.contains(&7));
    }

    #[test]
    fn established_handle_is_announced_once_until_it_leaves_connected() {
        let mut queue = VecDeque::new();
        let mut announced = HashSet::new();

        queue_established_handle(&mut queue, &mut announced, 7);
        assert_eq!(dequeue_established_handle(&mut queue), Some(7));

        queue_established_handle(&mut queue, &mut announced, 7);
        assert!(queue.is_empty());

        unqueue_established_handle(&mut queue, &mut announced, 7);
        queue_established_handle(&mut queue, &mut announced, 7);
        assert_eq!(dequeue_established_handle(&mut queue), Some(7));
    }

    #[test]
    fn endpoint_update_does_not_reannounce_an_accepted_connected_handle() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let handle = 7;
            let update = || ConnectionUpdate {
                local_cids: Vec::new(),
                reset_tokens: Vec::new(),
                established: true,
                closed: false,
                successful_datagram_send_generation: 0,
            };

            endpoint.apply_connection_update(handle, update());
            assert_eq!(
                endpoint.accept().await.map_err(|error| error.to_string())?,
                handle
            );
            endpoint.apply_connection_update(handle, update());

            assert!(endpoint.established_queue.is_empty());
            assert!(endpoint.established_set.contains(&handle));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn evaluate_initial_token_requests_retry_when_required_and_missing() {
        let peer_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let initial_dcid = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let secret = [0x11; 32];

        let decision =
            evaluate_initial_token(true, &[], &peer_addr, &initial_dcid, &secret).unwrap();
        assert!(matches!(decision, InitialTokenDecision::SendRetry));
    }

    #[test]
    fn evaluate_initial_token_accepts_new_token_when_retry_required() {
        let peer_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let initial_dcid = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let secret = [0x22; 32];
        let token = retry::encode_new_token(&peer_addr, &secret);

        let decision =
            evaluate_initial_token(true, &token, &peer_addr, &initial_dcid, &secret).unwrap();
        match decision {
            InitialTokenDecision::Proceed {
                original_dcid,
                retry_source_connection_id,
                peer_address_validated,
            } => {
                assert_eq!(original_dcid, initial_dcid);
                assert!(retry_source_connection_id.is_none());
                assert!(peer_address_validated);
            }
            other => panic!("expected validated NEW_TOKEN decision, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_initial_token_drops_identifiable_invalid_retry_token() {
        let peer_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let wrong_addr: SocketAddr = "127.0.0.2:4433".parse().unwrap();
        let initial_dcid = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let secret = [0x33; 32];
        let token = retry::encode_retry_token(&wrong_addr, &initial_dcid, &secret);

        let decision =
            evaluate_initial_token(true, &token, &peer_addr, &initial_dcid, &secret).unwrap();
        assert!(matches!(decision, InitialTokenDecision::Drop));
    }

    #[test]
    fn evaluate_initial_token_proceeds_unvalidated_without_retry() {
        let peer_addr: SocketAddr = "127.0.0.1:4433".parse().unwrap();
        let initial_dcid = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let secret = [0x44; 32];

        let decision =
            evaluate_initial_token(false, &[], &peer_addr, &initial_dcid, &secret).unwrap();
        match decision {
            InitialTokenDecision::Proceed {
                original_dcid,
                retry_source_connection_id,
                peer_address_validated,
            } => {
                assert_eq!(original_dcid, initial_dcid);
                assert!(retry_source_connection_id.is_none());
                assert!(!peer_address_validated);
            }
            other => panic!("expected unvalidated proceed decision, got {other:?}"),
        }
    }

    fn generate_self_signed_cert() -> Result<CertifiedKey, rcgen::Error> {
        let subject_alt_names = vec!["localhost".to_string()];
        let mut params = rcgen::CertificateParams::new(subject_alt_names)?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "localhost");

        let key_pair = KeyPair::generate()?;
        let cert = params.self_signed(&key_pair)?;
        Ok(CertifiedKey { cert, key_pair })
    }

    fn make_configs() -> (QuicServerConfig, QuicClientConfig) {
        let certified = generate_self_signed_cert().unwrap();
        let key_der =
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));
        let tls_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key_der)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certified.cert.der().clone()).unwrap();
        let client_tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();

        (
            QuicServerConfig::new(tls_config),
            QuicClientConfig::new(client_tls),
        )
    }

    fn make_server_config() -> QuicServerConfig {
        make_configs().0
    }

    #[test]
    fn receive_window_config_rejects_zero_and_out_of_range_before_binding() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let addr = "127.0.0.1:0".parse().unwrap();
            for (aggregate, stream) in [(0, 1), (1, 0), (packet::MAX_VARINT + 1, 1), (1, packet::MAX_VARINT + 1)] {
                let server = || {
                    let mut config = make_server_config();
                    config.initial_max_data = aggregate;
                    config.initial_max_stream_data = stream;
                    config
                };
                let (_, mut client) = make_configs();
                client.initial_max_data = aggregate;
                client.initial_max_stream_data = stream;
                let invalid = |err| matches!(err, Some(QuicError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput);
                assert!(invalid(super::QuicListener::bind(addr, server()).await.err()));
                assert!(invalid(QuicEndpoint::bind(addr, server()).await.err()));
                assert!(invalid(QuicClient::connect_start(addr, "localhost", client).await.err()));
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn quic_bind_uses_one_platform_receive_queue_per_socket() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            use starfish_reactor::cooperative_io::udp_socket::UdpSocket;

            let addr = "127.0.0.1:0".parse().unwrap();
            let reference = UdpSocket::bind(addr).await.unwrap();
            // Respect host limits, including a refused or capped request.
            #[cfg(windows)]
            let _ =
                reference.ensure_recv_buffer_size(crate::connection::WINDOWS_UDP_RECV_BUFFER_BYTES);
            let expected = reference.ensure_recv_buffer_size(0).unwrap();

            let (server, client) = make_configs();
            let listener = super::QuicListener::bind(addr, server).await.unwrap();
            let endpoint = QuicEndpoint::bind(addr, make_server_config())
                .await
                .unwrap();
            let conn =
                QuicClient::connect_start(endpoint.local_addr().unwrap(), "localhost", client)
                    .await
                    .unwrap();
            let clone = endpoint.socket.try_clone().unwrap();
            for socket in [&conn.socket, &listener.socket, &endpoint.socket, &clone] {
                assert_eq!(socket.ensure_recv_buffer_size(0).unwrap(), expected);
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn receive_windows_match_peer_credit_on_listener_and_endpoint() {
        fn check(conn: &mut QuicConnection, local: u64, peer: u64, peer_bidi: u64) {
            // Each connection grants one and a half stream windows. Neither
            // side should use its own receive settings as peer send credit.
            let bidi = conn.open_bidi_stream().unwrap();
            let uni = conn.open_uni_stream().unwrap();
            assert_eq!(conn.flow_control.send_window(), peer + peer / 2);
            assert_eq!(
                conn.stream_send(bidi, &[0; 4096], false).unwrap() as u64,
                peer
            );
            assert_eq!(
                conn.stream_send(uni, &[0; 4096], false).unwrap() as u64,
                peer / 2
            );
            assert_eq!(conn.flow_control.send_window(), 0);
            conn.streams.accept_stream(peer_bidi).unwrap();
            conn.streams.accept_stream(peer_bidi + 2).unwrap();
            for id in [bidi, peer_bidi, peer_bidi + 2] {
                assert_eq!(conn.streams.get(id).unwrap().flow_control.recv_max(), local);
            }
            assert!(conn.flow_control.on_data_received(local + local / 2));
            assert!(!conn.flow_control.on_data_received(1));
        }

        let _ = rustls::crypto::ring::default_provider().install_default();
        for managed in [false, true] {
            let reactor = Reactor::new();
            let task = reactor.spawn_with_result(async move {
                let (mut server, mut client) = make_configs();
                server.initial_max_data = 3072;
                server.initial_max_stream_data = 2048;
                client.initial_max_data = 1536;
                client.initial_max_stream_data = 1024;
                let bind = "127.0.0.1:0".parse().unwrap();
                let start_client = |addr| {
                    Reactor::with_local(|r| {
                        r.spawn_with_result(async move {
                            let mut conn = QuicClient::connect(addr, "localhost", client)
                                .await
                                .unwrap();
                            check(&mut conn, 1024, 2048, 1);
                            conn
                        })
                    })
                };
                if managed {
                    let mut endpoint = QuicEndpoint::bind(bind, server).await.unwrap();
                    let peer = start_client(endpoint.local_addr().unwrap());
                    let handle = endpoint.accept().await.unwrap();
                    check(
                        endpoint.connections.get_mut(&handle).unwrap(),
                        2048,
                        1024,
                        0,
                    );
                    peer.await;
                } else {
                    let mut listener = super::QuicListener::bind(bind, server).await.unwrap();
                    let peer = start_client(listener.local_addr().unwrap());
                    check(&mut listener.accept().await.unwrap(), 2048, 1024, 0);
                    peer.await;
                }
            });
            reactor.run();
            task.unwrap_result();
        }
    }

    #[test]
    fn endpoint_drops_new_initial_at_connection_limit() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, client_config) = make_configs();
            let mut endpoint = QuicEndpoint::bind(
                "127.0.0.1:0".parse().unwrap(),
                server_config.with_max_connections(0),
            )
            .await
            .map_err(|e| e.to_string())?;
            let endpoint_addr = endpoint.local_addr().map_err(|e| e.to_string())?;

            let _client = QuicClient::connect_start(endpoint_addr, "localhost", client_config)
                .await
                .map_err(|e| e.to_string())?;
            // Loopback delivery is normally immediate, but give heavily loaded
            // CI hosts enough margin to fail diagnostically instead of flaking.
            let timeout = IOTimeout::from_duration(Duration::from_secs(5));
            let (accepted, received) = endpoint
                .accept_with_timeout_progress(&Some(timeout))
                .await
                .map_err(|e| e.to_string())?;
            assert!(accepted.is_none());
            assert!(
                received,
                "timed out waiting for the client Initial datagram"
            );

            assert!(endpoint.connections.is_empty());
            assert!(endpoint.cid_to_handle.is_empty());
            assert!(endpoint.initial_dcid_to_handle.is_empty());

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn endpoint_receive_timeout_preserves_the_selected_clock_across_wall_steps() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let start = Instant::now();
            let now = start + Duration::from_millis(10);
            let wall = SystemTime::now();
            let relative =
                RequestedDeadline::capture(IOTimeout::Duration(Duration::from_secs(60)), start);
            let absolute = RequestedDeadline::Absolute(wall + Duration::from_secs(60));
            assert!(endpoint
                .receive_wait(None, start, || (now, wall))
                .timeout
                .is_none());
            for requested in [relative, absolute] {
                let timeout = endpoint
                    .receive_wait(Some(requested), start, || (now, wall))
                    .timeout
                    .unwrap();
                assert_eq!(RequestedDeadline::capture(timeout, now), requested);
            }

            let mut conn =
                make_managed_server_connection(&endpoint, "127.0.0.1:44451".parse().unwrap(), 1)
                    .unwrap();
            conn.set_idle_timeout_for_test(Duration::from_millis(20));
            let end = conn.next_internal_deadline().unwrap();
            endpoint.connections.insert(1, conn);
            let delay = Duration::from_millis(5);
            let before = end - delay;
            for stepped in [SystemTime::UNIX_EPOCH, wall + Duration::from_secs(3600)] {
                let timeout = endpoint
                    .receive_wait(Some(relative), before, || (before, stepped))
                    .timeout
                    .unwrap();
                let armed = RequestedDeadline::capture(timeout, before);
                assert_eq!(armed.remaining_duration(before, wall), delay);
                assert!(armed.has_elapsed(end, stepped));
            }
            let rearmed = endpoint
                .receive_wait(None, end, || (end, wall))
                .timeout
                .unwrap();
            assert_eq!(
                RequestedDeadline::capture(rearmed, end).remaining_duration(end, wall),
                EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
            );
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn endpoint_receive_preserves_internal_timer_across_a_backward_wall_step() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let mut conn =
                make_managed_server_connection(&endpoint, "127.0.0.1:44451".parse().unwrap(), 1)
                    .unwrap();
            conn.set_idle_timeout_for_test(Duration::from_millis(75));
            let end = conn.next_internal_deadline().unwrap();
            endpoint.connections.insert(1, conn);
            // At first the caller has only 5 ms left. Sample the real wall
            // clock on wakeup to model a backward step while parked.
            let wall = SystemTime::now() + Duration::from_secs(5);
            let now = Instant::now();
            let mut wait = endpoint.receive_wait(
                Some(RequestedDeadline::Absolute(wall + Duration::from_millis(5))),
                now,
                || (now, wall),
            );
            let error = wait
                .recv(&mut endpoint.socket, &mut endpoint.recv_buf)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert!(!wait.caller_timeout);
            assert!(Instant::now() >= end);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn stale_internal_deadline_rearm_uses_bounded_backoff() {
        let now = Instant::now();
        let expired = now
            .checked_sub(Duration::from_secs(1))
            .expect("the monotonic clock should exceed one second");
        let mut delay = EXPIRED_INTERNAL_DEADLINE_REARM_DELAY;

        for _ in 0..16 {
            delay = next_expired_internal_rearm_delay(delay, Some(expired), now);
        }
        assert_eq!(delay, MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY);
        assert_eq!(
            next_expired_internal_rearm_delay(delay, Some(now + Duration::from_secs(1)), now,),
            EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
        );
    }

    #[test]
    fn expired_endpoint_drive_leaves_queued_input_for_a_live_receive() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let peer = bind_test_peer().unwrap();
            peer.send_to(b"queued", endpoint.local_addr().unwrap())
                .unwrap();
            assert!(!endpoint
                .drive_with_timeout(&Some(IOTimeout::Duration(Duration::ZERO)))
                .await
                .unwrap());
            assert!(endpoint
                .drive_with_timeout(&Some(IOTimeout::Duration(Duration::from_secs(2))))
                .await
                .unwrap());
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn successive_crossed_timers_give_a_queued_endpoint_datagram_a_turn() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.send_to(b"queued", endpoint.local_addr().unwrap())
                .unwrap();
            let conn =
                make_managed_server_connection(&endpoint, peer.local_addr().unwrap(), 1).unwrap();
            endpoint.connections.insert(1, conn);
            // Model a different deadline crossing during each maintenance
            // pass. The first pass may go straight back to maintenance.
            let limit = Instant::now() + Duration::from_secs(3);
            for pass in 0.. {
                assert!(Instant::now() < limit, "queued datagram was starved");
                let conn = endpoint.connections.get_mut(&1).unwrap();
                conn.set_idle_timeout_for_test(Duration::from_nanos(1));
                let end = conn.next_internal_deadline().unwrap();
                let started = end - Duration::from_nanos(1);
                let now = Instant::now().max(end);
                let mut wait = endpoint.receive_wait(None, started, || (now, SystemTime::now()));
                let budget = RequestedDeadline::capture(wait.timeout.unwrap(), now)
                    .remaining_duration(now, SystemTime::now());
                if pass == 0 {
                    assert_eq!(budget, Duration::ZERO);
                    continue;
                }
                assert_eq!(budget, EXPIRED_INTERNAL_DEADLINE_REARM_DELAY);
                // A scheduler pause can consume a real 1 ms wait before
                // submission. Check the armed duration on every attempt.
                let received = match wait
                    .recv(&mut endpoint.socket, &mut endpoint.recv_buf)
                    .await
                {
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                    result => result.unwrap(),
                };
                assert_eq!(received.peer_addr, peer.local_addr().unwrap());
                assert_eq!(&endpoint.recv_buf[..received.len], b"queued");
                let expired = RequestedDeadline::capture(IOTimeout::Duration(Duration::ZERO), now);
                let caller =
                    endpoint.receive_wait(Some(expired), started, || (now, SystemTime::now()));
                assert!(caller.caller_timeout);
                assert_eq!(caller.timeout.unwrap().remaining_duration(), Duration::ZERO);
                break;
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn amplification_blocked_handshake_ack_waits_for_input() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let endpoint = QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                .await
                .unwrap();
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut conn = make_unvalidated_managed_server_connection(
                &endpoint,
                peer.local_addr().unwrap(),
                1,
            )
            .unwrap();
            let keys = crate::crypto::keys::derive_initial_keys(
                &[7; 8],
                true,
                &rustls::crypto::ring::default_provider(),
            )
            .unwrap();
            let space = PacketNumberSpace::Handshake;
            conn.keys.set_from_quic_keys(space, keys);
            conn.recv_pn_ranges[space as usize].push((0, 0));
            conn.ack_needed[space as usize] = true;
            let now = Instant::now();
            let retry = conn.recv_deadline_after_maintenance(
                now,
                now,
                EXPIRED_INTERNAL_DEADLINE_REARM_DELAY,
            );
            assert!(retry.is_none_or(|at| at > now + MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY));
            conn.flush().await.unwrap();
            assert_eq!(conn.next_pn[space as usize], 0);
            assert!(
                conn.ack_needed[space as usize]
                    || conn
                        .pending_frames
                        .iter()
                        .any(|(s, frame)| *s == space && matches!(frame, Frame::Ack(_)))
            );
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn stale_timer_backoff_does_not_delay_another_timer_or_immediate_ack() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            endpoint.expired_internal_rearm_delay = MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY;
            let mut deadlines = Vec::new();
            for id in [1, 2] {
                let mut conn = make_managed_server_connection(
                    &endpoint,
                    "127.0.0.1:44451".parse().unwrap(),
                    id as u8,
                )
                .unwrap();
                conn.set_idle_timeout_for_test(Duration::from_millis(if id == 1 { 1 } else { 20 }));
                deadlines.push(conn.next_internal_deadline().unwrap());
                endpoint.connections.insert(id, conn);
            }
            let delay = Duration::from_millis(5);
            let now = deadlines[1] - delay;
            assert!(deadlines[0] < now);
            let wall = SystemTime::now();
            let wait = endpoint
                .receive_wait(None, now, || (now, wall))
                .timeout
                .unwrap();
            assert_eq!(
                RequestedDeadline::capture(wait, now).remaining_duration(now, wall),
                delay
            );
            // Model a slice-limited flush that left an Initial ACK pending
            // on the second connection while the first timer stayed due.
            let ack = endpoint.connections.get_mut(&2).unwrap();
            let space = PacketNumberSpace::Initial as usize;
            ack.recv_pn_ranges[space].push((0, 0));
            ack.ack_needed[space] = true;
            let wait = endpoint
                .receive_wait(None, now, || (now, wall))
                .timeout
                .unwrap();
            assert_eq!(
                RequestedDeadline::capture(wait, now).remaining_duration(now, wall),
                EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
            );
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn sliced_initial_flush_keeps_the_handshake_ack_on_a_short_retry() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut conn =
                make_managed_server_connection(&endpoint, peer.local_addr().unwrap(), 1).unwrap();
            let keys = crate::crypto::keys::derive_initial_keys(
                &[7; 8],
                true,
                &rustls::crypto::ring::default_provider(),
            )
            .unwrap();
            let handshake = PacketNumberSpace::Handshake;
            conn.keys.set_from_quic_keys(handshake, keys);
            conn.recv_pn_ranges[handshake as usize].push((0, 0));
            conn.ack_needed[handshake as usize] = true;
            // Force multiple Initial packets so the first datagram must
            // be submitted before assembly reaches the Handshake space.
            conn.pending_frames.push_back((
                PacketNumberSpace::Initial,
                Frame::Crypto(crate::frame::crypto::CryptoFrame {
                    offset: 0,
                    data: vec![0; 4096],
                }),
            ));
            // Enter the managed connection flush directly with a spent slice
            // so the first send observes expiry after ACK generation.
            let expired =
                RequestedDeadline::capture(IOTimeout::Duration(Duration::ZERO), Instant::now());
            let err = conn.flush_before(Some(expired).into()).await.unwrap_err();
            assert!(is_requested_deadline_timeout(&err));
            assert!(conn.next_pn[PacketNumberSpace::Initial as usize] >= 2);
            assert_eq!(conn.next_pn[handshake as usize], 0);
            endpoint.connections.insert(1, conn);
            endpoint.expired_internal_rearm_delay = MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY;
            let now = Instant::now();
            let wall = SystemTime::now();
            let wait = endpoint
                .receive_wait(None, now, || (now, wall))
                .timeout
                .unwrap();
            assert_eq!(
                RequestedDeadline::capture(wait, now).remaining_duration(now, wall),
                EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
            );

            let retry =
                RequestedDeadline::capture(IOTimeout::Duration(Duration::from_secs(5)), now);
            // Continuing to exhaust the slice without sending anything
            // must not keep the endpoint on a permanent 1 ms timer.
            for ms in [2, 4, 8, 16, 32, 64, 64] {
                let conn = endpoint.connections.get_mut(&1).unwrap();
                let err = conn.flush_before(Some(expired).into()).await.unwrap_err();
                assert!(is_requested_deadline_timeout(&err));
                let at = Instant::now();
                let wait = endpoint
                    .receive_wait(None, at, || (at, wall))
                    .timeout
                    .unwrap();
                assert_eq!(
                    RequestedDeadline::capture(wait, at).remaining_duration(at, wall),
                    Duration::from_millis(ms)
                );
            }
            endpoint
                .flush_connection_result(1, "retry", Some(retry).into())
                .await
                .unwrap();
            let conn = &endpoint.connections[&1];
            assert_eq!(conn.next_pn[handshake as usize], 1);
            assert!(!conn.ack_needed[handshake as usize]);
            assert!(!conn
                .pending_frames
                .iter()
                .any(|(_, frame)| matches!(frame, Frame::Ack(_))));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn relative_requested_deadline_uses_monotonic_elapsed_time() {
        let started_at = Instant::now();
        let deadline =
            RequestedDeadline::capture(IOTimeout::Duration(Duration::from_millis(20)), started_at);
        let wall_clock_before_start = SystemTime::UNIX_EPOCH;

        assert!(!deadline.has_elapsed(
            started_at + Duration::from_millis(10),
            wall_clock_before_start
        ));
        assert!(deadline.has_elapsed(
            started_at + Duration::from_millis(20),
            wall_clock_before_start
        ));
        assert_eq!(
            deadline.as_system_time(
                started_at + Duration::from_millis(10),
                wall_clock_before_start
            ),
            Some(wall_clock_before_start + Duration::from_millis(10))
        );
    }

    #[test]
    fn absolute_requested_deadline_preserves_wall_clock_semantics() {
        let now_instant = Instant::now();
        let now_system = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let absolute = now_system + Duration::from_millis(20);
        let deadline = RequestedDeadline::capture(IOTimeout::at_time(absolute), now_instant);

        assert_eq!(
            deadline.as_system_time(now_instant + Duration::from_secs(1), now_system),
            Some(absolute)
        );
        assert!(!deadline.has_elapsed(now_instant + Duration::from_secs(1), now_system));
        assert!(deadline.has_elapsed(
            now_instant + Duration::from_secs(1),
            absolute + Duration::from_nanos(1)
        ));
    }

    #[test]
    fn focused_idle_expiry_survives_routing_and_maintenance() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let peer = bind_test_peer().unwrap();
            let addr = peer.local_addr().unwrap();
            let background = make_managed_server_connection(&endpoint, addr, 2).unwrap();
            endpoint.connections.insert(2, background);
            for during_routing in [true, false] {
                for budget in [Duration::from_secs(60), Duration::ZERO] {
                    let mut conn = make_managed_server_connection(&endpoint, addr, 1).unwrap();
                    let cid = conn.local_cid_bytes()[0].clone();
                    conn.set_idle_timeout_for_test(Duration::from_secs(5));
                    let cutoff = conn.next_internal_deadline().unwrap();
                    endpoint.connections.insert(1, conn);
                    endpoint.cid_to_handle.insert(cid.clone(), 1);
                    let deadline = Some(RequestedDeadline::capture(
                        IOTimeout::Duration(budget),
                        Instant::now(),
                    ));
                    // At the cutoff the connection must expire before parsing
                    // or flushing, even if the caller would time out too.
                    let result = if during_routing {
                        endpoint
                            .route_datagram_to_connection(
                                1,
                                &truncated_initial_for_dcid(&cid),
                                addr,
                                None,
                                deadline.into(),
                                cutoff,
                            )
                            .await
                    } else {
                        endpoint
                            .handle_connection_timeouts(cutoff, deadline, Some(1))
                            .await
                    };
                    assert!(
                        matches!(&result, Err(QuicError::ConnectionClosed { reason, .. })
                        if reason == "idle timeout"),
                        "{result:?}"
                    );
                    assert!(!endpoint.connections.contains_key(&1));
                    assert!(!endpoint.cid_to_handle.contains_key(&cid));
                    assert!(endpoint.connections.contains_key(&2));
                }
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn focused_close_crossing_background_flush_or_receive_preserves_other_input() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            for state in [ConnectionState::Closing, ConnectionState::Draining] {
                for expire_after_receive in [false, true] {
                    let mut endpoint =
                        QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                            .await
                            .unwrap();
                    let peer = bind_test_peer().unwrap();
                    let addr = peer.local_addr().unwrap();
                    let mut focused = make_managed_server_connection(&endpoint, addr, 1).unwrap();
                    let background = make_managed_server_connection(&endpoint, addr, 2).unwrap();
                    let cid = background.local_cid_bytes()[0].clone();
                    let data = truncated_initial_for_dcid(&cid);
                    let start = Instant::now();
                    let end = start + Duration::from_secs(60);
                    focused.state = state;
                    focused.set_close_deadline_for_test(end);
                    endpoint.connections.insert(1, focused);
                    endpoint.connections.insert(2, background);
                    endpoint.cid_to_handle.insert(cid.clone(), 2);
                    endpoint.previous_short_wait = true;
                    peer.send_to(&data, endpoint.local_addr().unwrap()).unwrap();

                    // Advance to the cutoff as background flushing finishes,
                    // or only once the queued datagram has been routed.
                    let mut first = true;
                    let result = endpoint
                        .drive_once_for_handle_before(
                            Some(RequestedDeadline::capture(
                                IOTimeout::Duration(Duration::from_secs(2)),
                                start,
                            )),
                            Some(1),
                            || {
                                if std::mem::take(&mut first) && expire_after_receive {
                                    start
                                } else {
                                    end
                                }
                            },
                        )
                        .await;
                    assert!(
                        matches!(result, Err(QuicError::ConnectionDraining)),
                        "{result:?}"
                    );
                    assert!(!endpoint.connections.contains_key(&1));
                    assert_eq!(endpoint.cid_to_handle.get(&cid), Some(&2));
                    if !expire_after_receive {
                        // Maintenance retired the focus before receiving. The
                        // next drive must still be able to take this datagram.
                        assert!(endpoint
                            .drive_with_timeout(&Some(IOTimeout::Duration(Duration::from_secs(2))))
                            .await
                            .unwrap());
                    }
                    assert_eq!(&endpoint.recv_buf[..data.len()], data.as_slice());
                    assert!(endpoint.connections.contains_key(&2));
                }
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn focused_drive_reports_close_expiry_before_waiting_on_udp() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let peer = bind_test_peer().unwrap();
            for state in [ConnectionState::Closing, ConnectionState::Draining] {
                for budget in [None, Some(IOTimeout::Duration(Duration::ZERO))] {
                    let mut conn =
                        make_managed_server_connection(&endpoint, peer.local_addr().unwrap(), 1)
                            .unwrap();
                    conn.state = state;
                    conn.set_close_deadline_for_test(Instant::now());
                    endpoint.connections.insert(1, conn);
                    // A quiet endpoint with no caller timeout would hang if
                    // maintenance removed the handle and went on to receive.
                    let result = std::pin::pin!(endpoint.drive_connection_with_timeout(1, &budget))
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()));
                    assert!(
                        matches!(result, Poll::Ready(Err(QuicError::ConnectionDraining))),
                        "{result:?}"
                    );
                    assert!(!endpoint.connections.contains_key(&1));
                }
            }

            let mut background =
                make_managed_server_connection(&endpoint, peer.local_addr().unwrap(), 2).unwrap();
            background.state = ConnectionState::Draining;
            background.set_close_deadline_for_test(Instant::now());
            endpoint.connections.insert(2, background);
            let live =
                make_managed_server_connection(&endpoint, peer.local_addr().unwrap(), 3).unwrap();
            endpoint.connections.insert(3, live);
            assert!(!endpoint
                .drive_connection_with_timeout(3, &Some(IOTimeout::Duration(Duration::ZERO)))
                .await
                .unwrap());
            assert!(!endpoint.connections.contains_key(&2));
            assert!(endpoint.connections.contains_key(&3));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn endpoint_receive_turn_advances_the_same_gap_clock_for_both_owners() {
        use crate::transport::stream_manager::InitialGapTimer;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .unwrap();
            let peer = bind_test_peer().unwrap();
            for id in [1, 2] {
                let mut conn =
                    make_managed_server_connection(&endpoint, peer.local_addr().unwrap(), id as u8)
                        .unwrap();
                conn.streams.accept_stream(0).unwrap();
                conn.streams.get_mut(0).unwrap().initial_gap =
                    Some(InitialGapTimer::start(endpoint.gap_clock.now()));
                endpoint.connections.insert(id, conn);
            }
            let wait = Some(IOTimeout::Duration(Duration::from_millis(20)));
            assert!(!endpoint
                .drive_connection_with_timeout(1, &wait)
                .await
                .unwrap());
            let after_timeout = endpoint.gap_clock.now();
            assert!(after_timeout > Duration::ZERO);
            for id in [1, 2] {
                let (_, gap) = endpoint.incoming_stream_gaps(id).unwrap().next().unwrap();
                assert_eq!(gap.elapsed(), after_timeout);
            }
            peer.send_to(&[0], endpoint.local_addr().unwrap()).unwrap();
            assert!(endpoint
                .drive_connection_with_timeout(
                    2,
                    &Some(IOTimeout::Duration(Duration::from_secs(1)))
                )
                .await
                .unwrap());
            for id in [1, 2] {
                let (_, gap) = endpoint.incoming_stream_gaps(id).unwrap().next().unwrap();
                assert_eq!(gap.elapsed(), endpoint.gap_clock.now());
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn endpoint_internal_deadline_does_not_consume_requested_timeout() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;
            let handle: ConnectionHandle = 51;
            let mut conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44451".parse().unwrap(),
                0x51,
            )?;
            conn.set_idle_timeout_for_test(Duration::from_millis(5));
            endpoint.connections.insert(handle, conn);

            let started_at = Instant::now();
            let timeout = IOTimeout::Duration(Duration::from_millis(100));
            let received = endpoint
                .drive_once_with_timeout(Some(&timeout))
                .await
                .map_err(|e| e.to_string())?;
            let elapsed = started_at.elapsed();

            assert!(!received);
            assert!(!endpoint.connections.contains_key(&handle));
            assert!(
                elapsed >= Duration::from_millis(50),
                "internal wake consumed the caller timeout after {elapsed:?}"
            );
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    fn make_managed_server_connection(
        endpoint: &QuicEndpoint,
        peer_addr: SocketAddr,
        seed: u8,
    ) -> Result<QuicConnection, String> {
        make_managed_server_connection_with_validation(endpoint, peer_addr, seed, true)
    }

    fn make_unvalidated_managed_server_connection(
        endpoint: &QuicEndpoint,
        peer_addr: SocketAddr,
        seed: u8,
    ) -> Result<QuicConnection, String> {
        make_managed_server_connection_with_validation(endpoint, peer_addr, seed, false)
    }

    fn make_managed_server_connection_with_validation(
        endpoint: &QuicEndpoint,
        peer_addr: SocketAddr,
        seed: u8,
        peer_address_validated: bool,
    ) -> Result<QuicConnection, String> {
        let local_cid = ConnectionId::from_slice(&[seed; 8]);
        let remote_cid = ConnectionId::from_slice(&[seed.wrapping_add(1); 8]);
        let original_dcid = ConnectionId::from_slice(&[seed.wrapping_add(2); 8]);
        let original_dcid_bytes = original_dcid.as_slice().to_vec();

        let mut transport_params = packet::LocalTransportParameters::new(
            endpoint.config.initial_max_data,
            endpoint.config.initial_max_stream_data,
            crate::connection::DEFAULT_INITIAL_MAX_STREAMS_BIDI,
            crate::connection::DEFAULT_INITIAL_MAX_STREAMS_UNI,
        );
        transport_params.max_idle_timeout_ms = crate::connection::DEFAULT_IDLE_TIMEOUT_MS;
        transport_params.max_udp_payload_size =
            crate::connection::MAX_LOCAL_UDP_PAYLOAD_SIZE as u64;

        let encoded =
            packet::encode_transport_parameters(&transport_params).map_err(|e| e.to_string())?;
        let tls = rustls::quic::ServerConnection::new(
            Arc::new(endpoint.config.tls_config.clone()),
            rustls::quic::Version::V1,
            encoded,
        )
        .map_err(|e| e.to_string())?;

        let mut conn = QuicConnection::new_server(
            endpoint.socket.try_clone().map_err(|e| e.to_string())?,
            peer_addr,
            local_cid,
            remote_cid,
            tls,
            &transport_params,
            &original_dcid_bytes,
            original_dcid,
            None,
            Some(endpoint.config.retry_secret),
            peer_address_validated,
        )
        .map_err(|e| e.to_string())?;
        conn.attach_endpoint(&endpoint.gap_clock);
        Ok(conn)
    }

    fn authenticated_invalid_initial(seed: u8) -> Result<Vec<u8>, String> {
        let dcid = ConnectionId::from_slice(&[seed.wrapping_add(2); 8]);
        let scid = ConnectionId::from_slice(&[seed.wrapping_add(1); 8]);
        let provider = rustls::crypto::ring::default_provider();
        let client_keys =
            crate::crypto::keys::derive_initial_keys(dcid.as_slice(), true, &provider)
                .map_err(|error| error.to_string())?;

        // 0x1f is not a registered QUIC v1 frame type. The remainder keeps
        // the protected Initial above the minimum datagram size so the test
        // exercises authenticated frame decoding rather than packet sizing.
        let mut payload = vec![0u8; 1_200];
        payload[0] = 0x1f;
        let (mut datagram, pn_offset, pn_len) =
            crate::packet::initial::encode_initial_packet(&dcid, &scid, &[], 0, 0, &payload, 16)
                .map_err(|error| error.to_string())?;
        let header_end = pn_offset + pn_len as usize;
        let mut protected_payload = datagram.split_off(header_end);
        crate::crypto::aead::encrypt_packet(
            0,
            &datagram,
            &mut protected_payload,
            client_keys.local.packet.as_ref(),
        )
        .map_err(|error| error.to_string())?;
        datagram.extend_from_slice(&protected_payload);
        crate::crypto::header_protection::apply_header_protection(
            &mut datagram,
            pn_offset,
            pn_len as usize,
            client_keys.local.header.as_ref(),
        )
        .map_err(|error| error.to_string())?;
        Ok(datagram)
    }

    fn bind_test_peer() -> Result<std::net::UdpSocket, String> {
        std::net::UdpSocket::bind("127.0.0.1:0").map_err(|error| error.to_string())
    }

    #[test]
    fn removing_connection_restores_endpoint_capacity() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint = QuicEndpoint::bind(
                "127.0.0.1:0".parse().unwrap(),
                make_server_config().with_max_connections(1),
            )
            .await
            .map_err(|e| e.to_string())?;
            assert!(endpoint.has_connection_capacity());

            let handle: ConnectionHandle = 41;
            let conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44441".parse().unwrap(),
                0x41,
            )?;
            endpoint.connections.insert(handle, conn);
            assert!(!endpoint.has_connection_capacity());

            endpoint.remove_connection(handle);
            assert!(endpoint.has_connection_capacity());
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    fn truncated_initial_for_dcid(dcid: &[u8]) -> Vec<u8> {
        let mut packet = Vec::new();
        header::encode_long_header(
            LongPacketType::Initial,
            &ConnectionId::from_slice(dcid),
            &ConnectionId::from_slice(&[0x42; 8]),
            1,
            &mut packet,
        );
        packet
    }

    #[test]
    fn endpoint_drive_discards_unauthenticated_routing_errors() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;
            let addr = endpoint.socket.local_addr().map_err(|e| e.to_string())?;

            let bad_handle: ConnectionHandle = 7;
            let good_handle: ConnectionHandle = 8;
            let bad_conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44431".parse().unwrap(),
                0x10,
            )?;
            let bad_dcid = bad_conn.local_cid_bytes()[0].clone();
            endpoint.connections.insert(bad_handle, bad_conn);
            endpoint.cid_to_handle.insert(bad_dcid.clone(), bad_handle);

            let good_conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44432".parse().unwrap(),
                0x20,
            )?;
            let good_dcid = good_conn.local_cid_bytes()[0].clone();
            endpoint.connections.insert(good_handle, good_conn);
            endpoint.cid_to_handle.insert(good_dcid, good_handle);

            let sender = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
            sender
                .send_to(&truncated_initial_for_dcid(&bad_dcid), addr)
                .map_err(|e| e.to_string())?;

            endpoint.drive().await.map_err(|e| e.to_string())?;

            assert!(endpoint.connections.contains_key(&bad_handle));
            assert!(endpoint.connections.contains_key(&good_handle));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn focused_endpoint_discards_unauthenticated_error_and_keeps_connections_routable() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let focused_handle: ConnectionHandle = 9;
            let unrelated_handle: ConnectionHandle = 10;
            let focused_peer = bind_test_peer()?;
            let focused_peer_addr = focused_peer
                .local_addr()
                .map_err(|error| error.to_string())?;
            let focused = make_managed_server_connection(&endpoint, focused_peer_addr, 0x31)?;
            let focused_dcid = focused.local_cid_bytes()[0].clone();
            endpoint.connections.insert(focused_handle, focused);
            endpoint
                .cid_to_handle
                .insert(focused_dcid.clone(), focused_handle);

            let unrelated_peer = bind_test_peer()?;
            let unrelated = make_managed_server_connection(
                &endpoint,
                unrelated_peer
                    .local_addr()
                    .map_err(|error| error.to_string())?,
                0x41,
            )?;
            let unrelated_dcid = unrelated.local_cid_bytes()[0].clone();
            endpoint.connections.insert(unrelated_handle, unrelated);
            endpoint
                .cid_to_handle
                .insert(unrelated_dcid.clone(), unrelated_handle);

            // The shared socket did receive a datagram, but it cannot
            // justify skipping backoff for the focused writer.
            let timeout = Some(IOTimeout::Duration(Duration::from_secs(1)));
            let address = endpoint.local_addr().unwrap();
            let foreign = truncated_initial_for_dcid(&unrelated_dcid);
            unrelated_peer.send_to(&foreign, address).unwrap();
            assert!(endpoint
                .drive_connection_with_timeout(focused_handle, &timeout)
                .await
                .unwrap());
            unrelated_peer.send_to(&foreign, address).unwrap();
            assert!(!endpoint
                .drive_connection_with_timeout_progress(focused_handle, &timeout)
                .await
                .unwrap());

            endpoint
                .route_datagram_to_connection(
                    focused_handle,
                    &truncated_initial_for_dcid(&focused_dcid),
                    focused_peer_addr,
                    None,
                    SendDeadline::default(),
                    Instant::now(),
                )
                .await
                .map_err(|error| error.to_string())?;
            assert!(endpoint.connections.contains_key(&focused_handle));
            assert!(endpoint.connections.contains_key(&unrelated_handle));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn discarded_unauthenticated_input_still_flushes_pending_connection_output() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let peer =
                std::net::UdpSocket::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
            peer.set_read_timeout(Some(Duration::from_millis(250)))
                .map_err(|error| error.to_string())?;

            let handle = 100;
            let peer_addr = peer.local_addr().map_err(|error| error.to_string())?;
            let mut connection = make_managed_server_connection(&endpoint, peer_addr, 0x49)?;
            let local_cid = connection.local_cid_bytes()[0].clone();
            connection
                .pending_frames
                .push_back((PacketNumberSpace::Initial, Frame::Ping));
            endpoint.connections.insert(handle, connection);

            endpoint
                .route_datagram_to_connection(
                    handle,
                    &truncated_initial_for_dcid(&local_cid),
                    peer_addr,
                    None,
                    SendDeadline::default(),
                    Instant::now(),
                )
                .await
                .map_err(|error| error.to_string())?;

            let mut datagram = [0u8; 2048];
            let (received, _) = peer
                .recv_from(&mut datagram)
                .map_err(|error| error.to_string())?;
            assert!(
                received > 0,
                "discarding unauthenticated input skipped the connection flush"
            );
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn endpoint_drive_error_policy_drops_local_packet_failures_and_bounds_host_io() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let peer = bind_test_peer()?;
            let peer_addr = peer.local_addr().map_err(|error| error.to_string())?;

            let packet_failure_handle = 101;
            let packet_failure = make_managed_server_connection(&endpoint, peer_addr, 0x51)?;
            endpoint
                .connections
                .insert(packet_failure_handle, packet_failure);
            endpoint.apply_connection_drive_error_policy(
                packet_failure_handle,
                "testing local packet construction",
                &QuicError::InvalidPacket("header protection encrypt failed".into()),
            );
            assert!(!endpoint.connections.contains_key(&packet_failure_handle));

            let host_io_handle = 102;
            let host_io = make_managed_server_connection(&endpoint, peer_addr, 0x61)?;
            endpoint.connections.insert(host_io_handle, host_io);
            endpoint.apply_connection_drive_error_policy(
                host_io_handle,
                "testing an isolated host I/O failure",
                &QuicError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "isolated host refusal",
                )),
            );
            endpoint.apply_connection_drive_error_policy(
                host_io_handle,
                "testing a requested deadline between host failures",
                &requested_deadline_timeout("bounded operation expired"),
            );
            assert_eq!(
                endpoint
                    .host_io_drive_failures
                    .get(&host_io_handle)
                    .map(|state| state.failures),
                Some(1),
                "a requested deadline must not erase or consume a prior host-I/O failure"
            );
            let no_op_update =
                ConnectionUpdate::capture(endpoint.connections.get(&host_io_handle).unwrap());
            endpoint.apply_connection_update(host_io_handle, no_op_update);
            assert_eq!(
                endpoint
                    .host_io_drive_failures
                    .get(&host_io_handle)
                    .map(|state| state.failures),
                Some(1),
                "a successful no-op flush must not erase the failure streak"
            );
            for attempt in 2..MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES {
                endpoint.apply_connection_drive_error_policy(
                    host_io_handle,
                    "testing persistent host I/O",
                    &QuicError::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "persistent host refusal",
                    )),
                );
                assert!(
                    endpoint.connections.contains_key(&host_io_handle),
                    "host I/O attempt {attempt} exhausted the budget early"
                );
            }
            endpoint.apply_connection_drive_error_policy(
                host_io_handle,
                "testing persistent host I/O",
                &QuicError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "persistent host refusal",
                )),
            );
            assert!(!endpoint.connections.contains_key(&host_io_handle));

            let wrapped_host_io_handle = 104;
            let wrapped_host_io = make_managed_server_connection(&endpoint, peer_addr, 0x69)?;
            endpoint
                .connections
                .insert(wrapped_host_io_handle, wrapped_host_io);
            for attempt in 1..MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES {
                endpoint.apply_connection_drive_error_policy(
                    wrapped_host_io_handle,
                    "testing partial-send wrapped host I/O",
                    &QuicError::StreamSendIncomplete {
                        written: attempt,
                        source: Box::new(QuicError::Io(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "wrapped persistent host refusal",
                        ))),
                    },
                );
                assert!(
                    endpoint.connections.contains_key(&wrapped_host_io_handle),
                    "wrapped host I/O attempt {attempt} exhausted the budget early"
                );
            }
            endpoint.apply_connection_drive_error_policy(
                wrapped_host_io_handle,
                "testing partial-send wrapped host I/O",
                &QuicError::StreamSendIncomplete {
                    written: MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES,
                    source: Box::new(QuicError::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "wrapped persistent host refusal",
                    ))),
                },
            );
            assert!(!endpoint.connections.contains_key(&wrapped_host_io_handle));

            let recovered_host_io_handle = 105;
            let recovered_host_io = make_managed_server_connection(&endpoint, peer_addr, 0x70)?;
            endpoint
                .connections
                .insert(recovered_host_io_handle, recovered_host_io);
            endpoint.apply_connection_drive_error_policy(
                recovered_host_io_handle,
                "testing host-I/O recovery",
                &QuicError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "isolated host refusal before recovery",
                )),
            );
            let mut progress_update = ConnectionUpdate::capture(
                endpoint.connections.get(&recovered_host_io_handle).unwrap(),
            );
            progress_update.successful_datagram_send_generation = progress_update
                .successful_datagram_send_generation
                .wrapping_add(1);
            endpoint.apply_connection_update(recovered_host_io_handle, progress_update);
            assert!(
                !endpoint
                    .host_io_drive_failures
                    .contains_key(&recovered_host_io_handle),
                "a successful datagram send must reset the failure streak"
            );

            for (case, kind) in [
                std::io::ErrorKind::TimedOut,
                std::io::ErrorKind::WouldBlock,
                std::io::ErrorKind::Interrupted,
            ]
            .into_iter()
            .enumerate()
            {
                let readiness_handle = 106 + case as u64;
                let readiness =
                    make_managed_server_connection(&endpoint, peer_addr, 0x72 + case as u8)?;
                endpoint.connections.insert(readiness_handle, readiness);
                for _ in 0..=MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES {
                    endpoint.apply_connection_drive_error_policy(
                        readiness_handle,
                        "testing persistent socket readiness failure",
                        &QuicError::Io(std::io::Error::new(kind, "socket remained unready")),
                    );
                }
                assert!(
                    endpoint.connections.contains_key(&readiness_handle),
                    "transient readiness kind {kind:?} consumed the endpoint removal budget",
                );
                assert!(
                    !endpoint
                        .host_io_drive_failures
                        .contains_key(&readiness_handle),
                    "transient readiness kind {kind:?} recorded a budget strike",
                );
            }

            let retained_error_handle = 109;
            let retained_error = make_managed_server_connection(&endpoint, peer_addr, 0x75)?;
            let original_cid = retained_error.local_cid_bytes()[0].clone();
            endpoint
                .cid_to_handle
                .insert(original_cid, retained_error_handle);
            endpoint
                .connections
                .insert(retained_error_handle, retained_error);
            let reconciled_cid = vec![0x76; 8];
            let mut retained_update = ConnectionUpdate::capture(
                endpoint.connections.get(&retained_error_handle).unwrap(),
            );
            retained_update.local_cids.push(reconciled_cid.clone());
            retained_update.established = true;
            let retained_result = endpoint.finish_connection_flush_result(
                retained_error_handle,
                "testing retained flush reconciliation",
                false,
                Err(requested_deadline_timeout("bounded operation expired")),
                retained_update,
            );
            assert!(is_requested_deadline_timeout(
                retained_result.as_ref().unwrap_err()
            ));
            assert_eq!(
                endpoint.cid_to_handle.get(&reconciled_cid),
                Some(&retained_error_handle),
                "retained flush failure skipped CID reconciliation",
            );
            assert!(endpoint.established_set.contains(&retained_error_handle));
            assert!(endpoint.connections.contains_key(&retained_error_handle));

            let preexpired_handle = 110;
            let preexpired = make_managed_server_connection(&endpoint, peer_addr, 0x77)?;
            let preexpired_cid = preexpired.local_cid_bytes()[0].clone();
            endpoint.connections.insert(preexpired_handle, preexpired);
            let preexpired_result = endpoint
                .flush_connection_result(
                    preexpired_handle,
                    "testing pre-expired flush reconciliation",
                    Some(RequestedDeadline::capture(
                        IOTimeout::Duration(Duration::ZERO),
                        Instant::now(),
                    ))
                    .into(),
                )
                .await;
            assert!(is_requested_deadline_timeout(
                preexpired_result.as_ref().unwrap_err()
            ));
            assert_eq!(
                endpoint.cid_to_handle.get(&preexpired_cid),
                Some(&preexpired_handle),
                "pre-expired flush skipped connection metadata reconciliation",
            );
            assert!(endpoint.connections.contains_key(&preexpired_handle));

            let deadline_handle = 103;
            let deadline = make_managed_server_connection(&endpoint, peer_addr, 0x71)?;
            endpoint.connections.insert(deadline_handle, deadline);
            for _ in 0..=MAX_CONSECUTIVE_MANAGED_HOST_IO_FAILURES {
                endpoint.apply_connection_drive_error_policy(
                    deadline_handle,
                    "testing requested deadlines",
                    &requested_deadline_timeout("bounded operation expired"),
                );
            }
            assert!(endpoint.connections.contains_key(&deadline_handle));
            assert!(!endpoint
                .host_io_drive_failures
                .contains_key(&deadline_handle));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn configured_host_io_budget_tolerates_short_unreachable_bursts() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let configured_budget = 5;
            let mut endpoint = QuicEndpoint::bind(
                "127.0.0.1:0".parse().unwrap(),
                make_server_config().with_max_consecutive_host_io_failures(configured_budget),
            )
            .await
            .map_err(|error| error.to_string())?;
            let peer = bind_test_peer()?;
            let peer_addr = peer.local_addr().map_err(|error| error.to_string())?;
            let handle = 115;
            let connection = make_managed_server_connection(&endpoint, peer_addr, 0x88)?;
            endpoint.connections.insert(handle, connection);

            for attempt in 1..configured_budget {
                let kind = if attempt % 2 == 0 {
                    std::io::ErrorKind::HostUnreachable
                } else {
                    std::io::ErrorKind::NetworkUnreachable
                };
                endpoint.apply_connection_drive_error_policy(
                    handle,
                    "testing a roaming-path reachability burst",
                    &QuicError::Io(std::io::Error::new(kind, "route temporarily unavailable")),
                );
                assert!(
                    endpoint.connections.contains_key(&handle),
                    "configured host-I/O budget was exhausted at attempt {attempt}",
                );
            }

            endpoint.apply_connection_drive_error_policy(
                handle,
                "testing persistent path unreachability",
                &QuicError::Io(std::io::Error::new(
                    std::io::ErrorKind::NetworkUnreachable,
                    "route remained unavailable",
                )),
            );
            assert!(!endpoint.connections.contains_key(&handle));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn authenticated_malformed_initial_credits_unvalidated_path_before_close_flush() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let peer = bind_test_peer()?;
            peer.set_read_timeout(Some(Duration::from_millis(250)))
                .map_err(|error| error.to_string())?;
            let peer_addr = peer.local_addr().map_err(|error| error.to_string())?;
            let handle = 116;
            let seed = 0x91;
            let connection =
                make_unvalidated_managed_server_connection(&endpoint, peer_addr, seed)?;
            endpoint.connections.insert(handle, connection);
            let datagram = authenticated_invalid_initial(seed)?;

            let error = endpoint
                .route_datagram_to_connection(
                    handle,
                    &datagram,
                    peer_addr,
                    None,
                    SendDeadline::default(),
                    Instant::now(),
                )
                .await
                .expect_err("the authenticated malformed frame must remain caller-visible");
            assert!(matches!(error, QuicError::InvalidFrame(_)));
            let connection = endpoint.connections.get(&handle).ok_or_else(|| {
                "closing connection was removed before peer close delivery".to_string()
            })?;
            assert_eq!(connection.state(), ConnectionState::Closing);
            assert!(connection.has_transport_close_for_test(
                crate::error::TransportErrorCode::FrameEncodingError
            ));

            let mut close = [0u8; 2048];
            let (received, _) = peer
                .recv_from(&mut close)
                .map_err(|error| error.to_string())?;
            assert!(
                received > 0,
                "authenticated datagram credit did not permit the transport close"
            );
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn authenticated_routed_violation_flushes_the_exact_transport_close() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let peer =
                std::net::UdpSocket::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
            peer.set_read_timeout(Some(Duration::from_millis(250)))
                .map_err(|error| error.to_string())?;
            let handle = 104;
            let connection = make_managed_server_connection(
                &endpoint,
                peer.local_addr().map_err(|error| error.to_string())?,
                0x81,
            )?;
            endpoint.connections.insert(handle, connection);
            queue_established_handle(
                &mut endpoint.established_queue,
                &mut endpoint.established_set,
                handle,
            );
            let error = endpoint
                .terminate_authenticated_routed_error(
                    handle,
                    QuicError::Transport(
                        crate::error::TransportErrorCode::ProtocolViolation,
                        "authenticated invalid packet-space frame".into(),
                    ),
                    SendDeadline::default(),
                )
                .await
                .expect_err("the authenticated violation must remain caller-visible");
            assert!(matches!(
                error,
                QuicError::Transport(crate::error::TransportErrorCode::ProtocolViolation, _)
            ));
            let connection = endpoint.connections.get(&handle).ok_or_else(|| {
                "closing connection was removed before peer close delivery".to_string()
            })?;
            assert_eq!(connection.state(), ConnectionState::Closing);
            assert!(!endpoint.established_set.contains(&handle));
            assert!(connection
                .has_transport_close_for_test(crate::error::TransportErrorCode::ProtocolViolation));
            let mut datagram = [0u8; 2048];
            let (received, _) = peer
                .recv_from(&mut datagram)
                .map_err(|error| error.to_string())?;
            assert!(
                received > 0,
                "authenticated close flush emitted no datagram"
            );
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn close_connection_keeps_managed_connection_routable_while_closing() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let handle: ConnectionHandle = 11;
            let conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44433".parse().unwrap(),
                0x30,
            )?;
            let local_cid = conn.local_cid_bytes()[0].clone();
            endpoint.connections.insert(handle, conn);
            endpoint.cid_to_handle.insert(local_cid.clone(), handle);
            queue_established_handle(
                &mut endpoint.established_queue,
                &mut endpoint.established_set,
                handle,
            );

            endpoint
                .close_connection(handle, 0x1234, b"bye")
                .await
                .map_err(|e| e.to_string())?;

            let conn = endpoint
                .connections
                .get(&handle)
                .ok_or_else(|| "connection removed too early".to_string())?;
            assert_eq!(conn.state(), ConnectionState::Closing);
            assert_eq!(endpoint.cid_to_handle.get(&local_cid), Some(&handle));
            assert!(!endpoint.established_set.contains(&handle));
            assert!(endpoint.established_queue.is_empty());
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn delegated_stream_api_handles_uni_send_and_receive() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let handle: ConnectionHandle = 21;
            let mut conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44434".parse().unwrap(),
                0x50,
            )?;
            let provider = rustls::crypto::ring::default_provider();
            let keys = crate::crypto::keys::derive_initial_keys(
                &[1, 2, 3, 4, 5, 6, 7, 8],
                true,
                &provider,
            )
            .map_err(|e| e.to_string())?;
            conn.keys.set_from_quic_keys(
                crate::packet::header::PacketNumberSpace::ApplicationData,
                keys,
            );
            conn.state = ConnectionState::Connected;
            endpoint.connections.insert(handle, conn);

            let local_uni = endpoint
                .open_uni_stream(handle)
                .map_err(|e| e.to_string())?;
            assert_eq!(local_uni, 3);
            assert!(!endpoint.stream_send_closed(handle, local_uni).unwrap());
            assert_eq!(
                endpoint
                    .stream_send(handle, local_uni, b"ctrl", true)
                    .map_err(|e| e.to_string())?,
                4
            );

            let sent = endpoint
                .connections
                .get(&handle)
                .and_then(|conn| conn.pending_frames.back())
                .map(|(_, frame)| frame.clone())
                .ok_or_else(|| "missing delegated send frame".to_string())?;
            match sent {
                Frame::Stream(frame) => {
                    assert_eq!(frame.stream_id, local_uni);
                    assert!(frame.fin);
                    assert_eq!(frame.data, b"ctrl".to_vec());
                }
                other => return Err(format!("expected STREAM frame, got {other:?}")),
            }

            let remote_uni = 2;
            let conn = endpoint
                .connections
                .get_mut(&handle)
                .ok_or_else(|| "missing managed connection".to_string())?;
            conn.streams
                .accept_stream(remote_uni)
                .map_err(|e| e.to_string())?;
            let stream = conn
                .streams
                .get_mut(remote_uni)
                .ok_or_else(|| "missing remote unidirectional stream".to_string())?;
            stream.recv_buf.insert(0, (*b"peer").into());
            stream.final_size = Some(4);
            stream.recv = Some(RecvState::SizeKnown);

            assert_eq!(endpoint.accept_incoming_uni(handle), Some(remote_uni));
            assert_eq!(endpoint.incoming_uni_stream_ids(handle), vec![remote_uni]);
            assert!(endpoint.stream_send_closed(handle, remote_uni).unwrap());
            assert!(endpoint.stream_send_closed(handle, local_uni).unwrap());

            let mut buf = [0u8; 8];
            let (n, fin) = endpoint
                .stream_recv(handle, remote_uni, &mut buf)
                .map_err(|e| e.to_string())?;
            assert_eq!(&buf[..n], b"peer");
            assert!(fin);
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn incoming_bidi_stream_ids_checks_the_handle_and_keeps_all_readable_streams() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut endpoint = QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                .await.unwrap();
            let handle = 21;
            assert!(matches!(endpoint.incoming_bidi_stream_ids(handle),
                Err(QuicError::Transport(_, message)) if message.contains("unknown connection handle")));
            let mut conn = make_managed_server_connection(
                &endpoint, "127.0.0.1:44434".parse().unwrap(), 0x50,
            ).unwrap();
            // Stream 4 has only a fragment beyond a gap. Stream 2 is readable
            // but unidirectional. Neither belongs in the bidi result.
            for id in [0, 4, 8, 2] {
                conn.streams.accept_stream(id).unwrap();
                let offset = if id == 4 { 1 } else { 0 };
                conn.streams.get_mut(id).unwrap().recv_buf.insert(offset, [1].into());
            }
            endpoint.connections.insert(handle, conn);
            for _ in 0..2 {
                let mut ids: Vec<_> = endpoint.incoming_bidi_stream_ids(handle).unwrap().collect();
                ids.sort_unstable();
                assert_eq!(ids, [0, 8]);
            }
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn endpoint_stream_send_all_wrapper_routes_unknown_handle_errors() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            assert!(matches!(endpoint.advertised_remote_bidi_stream_limit(22),
                Err(QuicError::Transport(_, message)) if message.contains("unknown connection handle 22")));
            let error = endpoint
                .stream_send_all(22, 0, b"complete", true)
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                QuicError::Transport(_, ref message)
                    if message.contains("unknown connection handle 22")
            ));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn endpoint_stream_send_all_enforces_one_overall_deadline() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;
            let handle: ConnectionHandle = 23;
            let mut conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44436".parse().unwrap(),
                0x53,
            )?;
            let provider = rustls::crypto::ring::default_provider();
            let keys = crate::crypto::keys::derive_initial_keys(
                &[9, 8, 7, 6, 5, 4, 3, 2],
                true,
                &provider,
            )
            .map_err(|e| e.to_string())?;
            conn.keys.set_from_quic_keys(
                crate::packet::header::PacketNumberSpace::ApplicationData,
                keys,
            );
            conn.state = ConnectionState::Connected;
            endpoint.connections.insert(handle, conn);

            assert_eq!(
                endpoint.connection_state(handle).unwrap(),
                ConnectionState::Connected
            );
            assert!(endpoint.connection_state(handle + 1).is_err());

            let stream_id = endpoint
                .open_bidi_stream(handle)
                .map_err(|e| e.to_string())?;
            endpoint
                .connections
                .get_mut(&handle)
                .unwrap()
                .streams
                .get_mut(stream_id)
                .unwrap()
                .flow_control = crate::transport::flow_control::StreamFlowControl::new(
                4,
                crate::connection::DEFAULT_INITIAL_MAX_STREAM_DATA,
            );

            let error = endpoint
                .stream_send_all_with_timeout(
                    handle,
                    stream_id,
                    b"eightbyt",
                    true,
                    &Some(IOTimeout::Duration(Duration::from_millis(10))),
                )
                .await
                .unwrap_err();
            assert_eq!(error.stream_send_progress(), Some(4));
            assert!(matches!(
                error,
                QuicError::StreamSendIncomplete {
                    written: 4,
                    source,
                } if matches!(source.as_ref(), QuicError::Io(error)
                    if error.kind() == std::io::ErrorKind::TimedOut)
            ));
            let stream = endpoint.connections[&handle]
                .streams
                .get(stream_id)
                .unwrap();
            assert_eq!(stream.send_offset, 4);
            assert!(!stream.fin_sent);
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn expired_endpoint_stream_send_deadline_is_side_effect_free() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let handle: ConnectionHandle = 230;
            let mut conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44439".parse().unwrap(),
                0x57,
            )?;
            conn.state = ConnectionState::Connected;
            endpoint.connections.insert(handle, conn);
            let stream_id = endpoint
                .open_bidi_stream(handle)
                .map_err(|error| error.to_string())?;

            let error = endpoint
                .stream_send_all_with_timeout(
                    handle,
                    stream_id,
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
            let conn = &endpoint.connections[&handle];
            let stream = conn.streams.get(stream_id).unwrap();
            assert_eq!(stream.send_offset, 0);
            assert!(!stream.fin_sent);
            assert!(!conn.pending_frames.iter().any(|(_, frame)| matches!(
                frame,
                Frame::Stream(StreamFrame { stream_id: id, .. }) if *id == stream_id
            )));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn targeted_endpoint_flush_honors_deadline_without_dropping_connection() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let handle: ConnectionHandle = 24;
            let mut conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44437".parse().unwrap(),
                0x54,
            )?;
            let provider = rustls::crypto::ring::default_provider();
            let keys = crate::crypto::keys::derive_initial_keys(
                &[7, 6, 5, 4, 3, 2, 1, 0],
                true,
                &provider,
            )
            .map_err(|error| error.to_string())?;
            conn.keys.set_from_quic_keys(
                crate::packet::header::PacketNumberSpace::ApplicationData,
                keys,
            );
            conn.state = ConnectionState::Connected;
            endpoint.connections.insert(handle, conn);

            let stream_id = endpoint
                .open_uni_stream(handle)
                .map_err(|error| error.to_string())?;
            endpoint
                .stream_send(handle, stream_id, b"paced", false)
                .map_err(|error| error.to_string())?;
            endpoint
                .connections
                .get_mut(&handle)
                .unwrap()
                .set_next_paced_send_time_for_test(Instant::now() + Duration::from_millis(200));

            let error = endpoint
                .flush_connection_with_timeout(
                    handle,
                    &Some(IOTimeout::Duration(Duration::from_millis(2))),
                )
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                QuicError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
            ));
            assert!(endpoint.connections.contains_key(&handle));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn focused_endpoint_drive_bounds_other_connection_pacing() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let focused: ConnectionHandle = 25;
            let backgrounds: Vec<ConnectionHandle> = (26..34).collect();
            for (index, handle) in std::iter::once(focused)
                .chain(backgrounds.iter().copied())
                .enumerate()
            {
                let port = 44438 + index as u16;
                let cid_byte = 0x55 + index as u8;
                let mut conn = make_managed_server_connection(
                    &endpoint,
                    format!("127.0.0.1:{port}").parse().unwrap(),
                    cid_byte,
                )?;
                let provider = rustls::crypto::ring::default_provider();
                let keys = crate::crypto::keys::derive_initial_keys(
                    &[7, 6, 5, 4, 3, 2, 1, 0],
                    true,
                    &provider,
                )
                .map_err(|error| error.to_string())?;
                conn.keys.set_from_quic_keys(
                    crate::packet::header::PacketNumberSpace::ApplicationData,
                    keys,
                );
                conn.state = ConnectionState::Connected;
                endpoint.connections.insert(handle, conn);
            }

            for background in &backgrounds {
                let background_stream = endpoint
                    .open_uni_stream(*background)
                    .map_err(|error| error.to_string())?;
                endpoint
                    .stream_send(*background, background_stream, b"paced", false)
                    .map_err(|error| error.to_string())?;
                endpoint
                    .connections
                    .get_mut(background)
                    .unwrap()
                    .set_next_paced_send_time_for_test(Instant::now() + Duration::from_millis(200));
            }

            let started = Instant::now();
            let arrived = endpoint
                .drive_connection_with_timeout(
                    focused,
                    &Some(IOTimeout::Duration(Duration::from_millis(5))),
                )
                .await
                .map_err(|error| error.to_string())?;
            assert!(!arrived);
            assert!(started.elapsed() < Duration::from_millis(100));
            assert!(endpoint.connections.contains_key(&focused));
            assert!(backgrounds
                .iter()
                .all(|handle| endpoint.connections.contains_key(handle)));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn delegated_cancel_stream_routes_validates_and_flushes() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let handle: ConnectionHandle = 22;
            let mut conn = make_managed_server_connection(
                &endpoint,
                "127.0.0.1:44435".parse().unwrap(),
                0x52,
            )?;
            let provider = rustls::crypto::ring::default_provider();
            let keys = crate::crypto::keys::derive_initial_keys(
                &[8, 7, 6, 5, 4, 3, 2, 1],
                true,
                &provider,
            )
            .map_err(|e| e.to_string())?;
            conn.keys.set_from_quic_keys(
                crate::packet::header::PacketNumberSpace::ApplicationData,
                keys,
            );
            conn.state = ConnectionState::Connected;
            endpoint.connections.insert(handle, conn);

            let stream_id = endpoint
                .open_bidi_stream(handle)
                .map_err(|e| e.to_string())?;
            assert!(endpoint.is_stream_active(handle, stream_id).unwrap());
            assert!(endpoint
                .is_stream_receive_active(handle, stream_id)
                .unwrap());
            assert!(endpoint.is_stream_active(handle + 1, stream_id).is_err());
            assert!(endpoint
                .is_stream_receive_active(handle + 1, stream_id)
                .is_err());
            assert!(endpoint
                .cancel_stream(handle, stream_id, 0x10c)
                .map_err(|e| e.to_string())?);
            assert!(endpoint
                .is_stream_receive_active(handle, stream_id)
                .unwrap());
            assert!(matches!(
                endpoint.stream_recv(handle, stream_id, &mut []),
                Err(QuicError::StreamCancelled(0x10c))
            ));
            assert!(!endpoint
                .is_stream_receive_active(handle, stream_id)
                .unwrap());
            assert!(!endpoint
                .cancel_stream(handle, stream_id, 0x10c)
                .map_err(|e| e.to_string())?);
            assert!(endpoint
                .drain_retired_stream_errors(handle)
                .map_err(|e| e.to_string())?
                .is_empty());

            let send_only = endpoint
                .open_uni_stream(handle)
                .map_err(|e| e.to_string())?;
            assert!(!endpoint
                .is_stream_receive_active(handle, send_only)
                .unwrap());

            let retired_with_notice = endpoint
                .open_bidi_stream(handle)
                .map_err(|e| e.to_string())?;
            {
                let stream = endpoint
                    .connections
                    .get_mut(&handle)
                    .unwrap()
                    .streams
                    .get_mut(retired_with_notice)
                    .unwrap();
                stream.final_size = Some(0);
            }
            assert!(endpoint
                .cancel_stream(handle, retired_with_notice, 0x10d)
                .map_err(|e| e.to_string())?);
            {
                let connection = endpoint.connections.get_mut(&handle).unwrap();
                connection
                    .streams
                    .get_mut(retired_with_notice)
                    .unwrap()
                    .send = Some(crate::transport::stream_manager::SendState::DataRecvd);
                assert_eq!(connection.streams.gc_closed_streams(), 1);
            }
            assert!(endpoint
                .is_stream_receive_active(handle, retired_with_notice)
                .unwrap());
            assert!(matches!(
                endpoint.stream_recv(handle, retired_with_notice, &mut []),
                Err(QuicError::StreamCancelled(0x10d))
            ));
            assert!(!endpoint
                .is_stream_receive_active(handle, retired_with_notice)
                .unwrap());

            assert!(endpoint
                .stream_send_closed(handle, retired_with_notice)
                .unwrap());
            assert!(!endpoint
                .abandon_stream_receive(handle, retired_with_notice, 0x100)
                .unwrap());
            let retired_without_notice = endpoint
                .open_bidi_stream(handle)
                .map_err(|e| e.to_string())?;
            {
                let stream = endpoint
                    .connections
                    .get_mut(&handle)
                    .unwrap()
                    .streams
                    .get_mut(retired_without_notice)
                    .unwrap();
                stream.final_size = Some(0);
            }
            assert!(endpoint
                .abandon_stream(handle, retired_without_notice, 0x10e)
                .map_err(|e| e.to_string())?);
            {
                let connection = endpoint.connections.get_mut(&handle).unwrap();
                connection
                    .streams
                    .get_mut(retired_without_notice)
                    .unwrap()
                    .send = Some(crate::transport::stream_manager::SendState::DataRecvd);
                assert_eq!(connection.streams.gc_closed_streams(), 1);
            }
            assert!(!endpoint
                .is_stream_receive_active(handle, retired_without_notice)
                .unwrap());

            let queued = &endpoint.connections.get(&handle).unwrap().pending_frames;
            assert!(queued.iter().any(|(_, frame)| matches!(
                frame,
                Frame::StopSending {
                    stream_id: queued_id,
                    application_error_code: 0x10c,
                } if *queued_id == stream_id
            )));
            assert!(queued.iter().any(|(_, frame)| matches!(
                frame,
                Frame::ResetStream {
                    stream_id: queued_id,
                    application_error_code: 0x10c,
                    ..
                } if *queued_id == stream_id
            )));

            // Exercise the endpoint delegation path for a real fail-closed
            // cancellation invariant. DataRecvd without final size is not a
            // valid transport state, so cancellation must terminalize the
            // managed connection and surface the connection-level error.
            let inconsistent = endpoint
                .open_bidi_stream(handle)
                .map_err(|e| e.to_string())?;
            endpoint
                .connections
                .get_mut(&handle)
                .unwrap()
                .streams
                .get_mut(inconsistent)
                .unwrap()
                .recv = Some(RecvState::DataRecvd);
            let invariant_error = endpoint.cancel_stream(handle, inconsistent, 0x10f);
            assert!(matches!(
                invariant_error,
                Err(QuicError::InternalInvariant { .. })
            ));
            assert_eq!(
                endpoint.connection_state(handle).unwrap(),
                ConnectionState::Closing
            );
            assert_eq!(
                endpoint
                    .connections
                    .get(&handle)
                    .unwrap()
                    .streams
                    .get(inconsistent)
                    .unwrap()
                    .recv,
                Some(RecvState::DataRecvd)
            );

            let unknown = endpoint.cancel_stream(handle + 1, stream_id, 0x10c);
            assert!(matches!(
                unknown,
                Err(QuicError::Transport(
                    crate::error::TransportErrorCode::InternalError,
                    _
                ))
            ));

            endpoint.flush_all().await;
            let queued = &endpoint.connections.get(&handle).unwrap().pending_frames;
            assert!(!queued.iter().any(|(_, frame)| matches!(
                frame,
                Frame::StopSending {
                    stream_id: queued_id,
                    ..
                } | Frame::ResetStream {
                    stream_id: queued_id,
                    ..
                } if *queued_id == stream_id
            )));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn abandon_connection_removes_routes_tokens_and_accept_queue_state() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;
            let handle: ConnectionHandle = 11;
            let peer: SocketAddr = "127.0.0.1:4433".parse().unwrap();
            let conn = make_managed_server_connection(&endpoint, peer, 0x3f)?;
            let local_cid = conn.local_cid_bytes()[0].clone();
            let initial_dcid = vec![0xaa, 0xbb];
            endpoint.connections.insert(handle, conn);
            endpoint.cid_to_handle.insert(local_cid.clone(), handle);
            endpoint
                .initial_dcid_to_handle
                .insert(initial_dcid.clone(), handle);
            endpoint
                .cid_to_reset_token
                .insert(local_cid.clone(), [7; 16]);
            queue_established_handle(
                &mut endpoint.established_queue,
                &mut endpoint.established_set,
                handle,
            );

            assert!(endpoint.abandon_connection(handle));
            assert!(!endpoint.abandon_connection(handle));
            assert!(!endpoint.connections.contains_key(&handle));
            assert!(!endpoint.cid_to_handle.contains_key(&local_cid));
            assert!(!endpoint.initial_dcid_to_handle.contains_key(&initial_dcid));
            assert!(!endpoint.cid_to_reset_token.contains_key(&local_cid));
            assert!(!endpoint.established_set.contains(&handle));
            assert!(endpoint.established_queue.is_empty());
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn close_connection_drops_handle_when_close_send_fails() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let handle: ConnectionHandle = 12;
            let bad_peer: SocketAddr = "[::1]:4433".parse().unwrap();
            let conn = make_managed_server_connection(&endpoint, bad_peer, 0x40)?;
            let local_cid = conn.local_cid_bytes()[0].clone();
            endpoint.connections.insert(handle, conn);
            endpoint.cid_to_handle.insert(local_cid.clone(), handle);
            queue_established_handle(
                &mut endpoint.established_queue,
                &mut endpoint.established_set,
                handle,
            );

            let err = endpoint
                .close_connection(handle, 0x1234, b"bye")
                .await
                .expect_err("close should fail on IPv4 socket -> IPv6 peer");
            assert!(matches!(err, QuicError::Io(_)));
            assert!(!endpoint.connections.contains_key(&handle));
            assert!(!endpoint.cid_to_handle.contains_key(&local_cid));
            assert!(!endpoint.established_set.contains(&handle));
            assert!(endpoint.established_queue.is_empty());
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn deadline_bounded_close_drops_only_the_timed_out_handle() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|error| error.to_string())?;

            let timed_out: ConnectionHandle = 13;
            let unrelated: ConnectionHandle = 14;
            for (handle, port, cid_byte) in [(timed_out, 44440, 0x41), (unrelated, 44441, 0x42)] {
                let conn = make_managed_server_connection(
                    &endpoint,
                    format!("127.0.0.1:{port}").parse().unwrap(),
                    cid_byte,
                )?;
                let local_cid = conn.local_cid_bytes()[0].clone();
                endpoint.connections.insert(handle, conn);
                endpoint.cid_to_handle.insert(local_cid, handle);
                queue_established_handle(
                    &mut endpoint.established_queue,
                    &mut endpoint.established_set,
                    handle,
                );
            }
            endpoint
                .connections
                .get_mut(&timed_out)
                .unwrap()
                .set_next_paced_send_time_for_test(Instant::now() + Duration::from_millis(200));

            let error = endpoint
                .close_connection_with_timeout(
                    timed_out,
                    0x1234,
                    b"bye",
                    &Some(IOTimeout::Duration(Duration::ZERO)),
                )
                .await
                .expect_err("zero-duration close should time out");
            assert!(matches!(
                error,
                QuicError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
            ));
            assert!(!endpoint.connections.contains_key(&timed_out));
            assert!(!endpoint.established_set.contains(&timed_out));
            assert!(endpoint.connections.contains_key(&unrelated));
            assert!(endpoint.established_set.contains(&unrelated));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn apply_connection_update_prunes_retired_cid_routes_and_tokens() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let handle: ConnectionHandle = 31;
            let retired_cid = vec![0x31; 8];
            let active_cid = vec![0x32; 8];
            let active_token = [0x32; 16];

            endpoint.cid_to_handle.insert(retired_cid.clone(), handle);
            endpoint
                .cid_to_reset_token
                .insert(retired_cid.clone(), [0x31; 16]);

            endpoint.apply_connection_update(
                handle,
                ConnectionUpdate {
                    local_cids: vec![active_cid.clone()],
                    reset_tokens: vec![(active_cid.clone(), active_token)],
                    established: false,
                    closed: false,
                    successful_datagram_send_generation: 0,
                },
            );

            assert!(!endpoint.cid_to_handle.contains_key(&retired_cid));
            assert!(!endpoint.cid_to_reset_token.contains_key(&retired_cid));
            assert_eq!(endpoint.cid_to_handle.get(&active_cid), Some(&handle));
            assert_eq!(
                endpoint.cid_to_reset_token.get(&active_cid),
                Some(&active_token)
            );
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn remove_connection_clears_stateless_reset_tokens() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut endpoint =
                QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), make_server_config())
                    .await
                    .map_err(|e| e.to_string())?;

            let handle: ConnectionHandle = 32;
            let local_cid = vec![0x40; 8];
            endpoint.cid_to_handle.insert(local_cid.clone(), handle);
            endpoint
                .cid_to_reset_token
                .insert(local_cid.clone(), [0x40; 16]);

            endpoint.remove_connection(handle);

            assert!(!endpoint.cid_to_handle.contains_key(&local_cid));
            assert!(!endpoint.cid_to_reset_token.contains_key(&local_cid));
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }
}
