//! HTTP/3 server (RFC 9114).
//! [`H3ServerConnection::accept_exchange`] opens an incremental request/response stream.
//! [`H3ServerConnection::multiplex`] assigns concurrent streams to independent
//! handles before header assembly so a stalled reader cannot hide new requests.
//! [`H3ServerConnection::send_responses`] schedules buffered responses using retained request priorities.
//! Blocking response completion drives the selected streams until queued DATA
//! and FIN leave QUIC's send queue, with a bounded wait for peer feedback.
//! Between short response writes the owner reads incoming control streams
//! under the same deadline and flushes the released credit.
//!
//! [`H3Server`] listens for incoming HTTP/3 connections and processes
//! requests over QUIC streams via the endpoint-based server transport. Accept
//! driving releases the shared endpoint lock between bounded slices and uses a
//! configurable capped idle backoff so established connections can acquire the
//! same fair lock while operators balance wake frequency against handshake
//! latency; public timing setters clamp inputs to a representable 1 ms through
//! 30 s range.
//! Incoming messages and outbound final responses are validated against their
//! field-section, content-length, method, and status semantics. Split workflows
//! can explicitly cancel unanswered request streams. Server push remains
//! disabled until the peer advertises a `MAX_PUSH_ID` limit; a bounded mapping
//! keeps issued push streams cancellable when the client sends `CANCEL_PUSH`,
//! and a client GOAWAY makes its Push ID the first one no longer admitted.
//! A cancelled push with a partial promise queues cleanup for both
//! streams. Otherwise the parent remains available for its response.
//! Peer field-section limits are enforced before QPACK or request-stream
//! mutation, and request PRIORITY_UPDATE identifiers require request-stream
//! IDs within the advertised client-bidirectional stream limit
//! (`H3_ID_ERROR` beyond it) but may precede the independently ordered
//! request stream. Buffered request bodies and retained request framing are
//! bounded before accumulation; oversized requests reset only their stream
//! with `H3_EXCESSIVE_LOAD`.
//! Flow-controlled sends retry in short endpoint-lock slices under one overall
//! deadline so unrelated connections retain fair access to the shared driver;
//! only idle slices back off. Incoming datagrams can carry credit behind
//! concurrent upload data. Backoff stops promptly during terminal shutdown.
//! Deferred close/cancellation work is coalesced per connection and retries
//! endpoint-lock acquisition in 50 ms slices. Owner drop first records a durable server-owned
//! abandonment obligation; a best-effort worker or the next endpoint
//! acquisition drains it, so lock contention cannot silently lose cleanup.
//! When an owner drains its own durable abandonment without a separately
//! published cleanup failure, that operation returns `ConnectionDraining`
//! immediately instead of continuing into an unknown-handle transport error.
//! Each generation of stream-only reset cleanup has one nonrefreshing absolute
//! budget spanning endpoint-lock acquisition and any later QUIC
//! cancellation-capacity retry.
//! Within that budget, unperformed reset intents remain queued with capped
//! backoff rather than immediately abandoning the healthy multiplexed
//! connection. A pre-mutation QUIC cancellation
//! capacity refusal likewise retains the exact reset intent while a bounded,
//! connection-focused endpoint drive receives the peer final size that releases
//! capacity even when no owner poll is active. Lock
//! contention and capacity-refusal retries use capped exponential delay so the
//! detached worker cannot hot-contend with owner operations. Budget expiry
//! records either the acquisition timeout or the typed refusal and gives the
//! worker one bounded interval to acquire the endpoint and abandon locally.
//! Owner polling and bounded send/flush slices treat QUIC `TimedOut`,
//! `WouldBlock`, and `Interrupted` host-I/O causes uniformly as retryable
//! readiness while preserving every other failure for the caller.
//! Prolonged contention during that
//! terminal-abandon phase publishes an owner-local tombstone, moves the removal
//! intent to the server-owned abandonment map, and terminates the worker.
//! Draining that map reinforces the tombstone through a weak owner reference
//! before removing the global entry, so a listener that wins the endpoint lock
//! cannot erase `ConnectionDraining` from a still-live connection owner. A
//! worker that abandons the handle directly publishes the same tombstone. Any
//! owner operation whose handle was already reaped by ordinary endpoint
//! maintenance publishes that tombstone and returns `ConnectionDraining`
//! instead of an internal unknown-handle diagnostic. If deferred cleanup itself cannot be
//! completed safely, the worker
//! records the original QUIC failure before removing the handle; owner
//! operations check that sticky state both at entry and after endpoint-lock
//! waits or lock-held targeted flushes, clear all request/push bookkeeping when
//! they surface it, and expose
//! the preserved cause through `HttpError::DeferredCleanupTerminal`.
//! A handle already reaped by ordinary QUIC close or timeout, or a connection
//! already in `Closing`/`Draining`/`Closed`, makes queued stream cleanup
//! vacuously complete rather than manufacturing a sticky secondary transport
//! error. That fast exit preserves any independently published durable
//! abandonment record until an endpoint owner drains it.
//! Shutdown paths can explicitly drain server-owned abandonment records rather
//! than depending on another accept iteration or the best-effort worker.
//! Targeted owner polls and flushes surface that connection's non-timeout drive
//! failures while endpoint-wide maintenance continues isolating unrelated
//! handles. While reset intent remains pending, retryable QUIC drive errors can
//! replace its diagnostic but never refresh that intent generation's absolute
//! deadline;
//! after reset frames are queued, ordinary endpoint driving owns their
//! transmission. Endpoint policy separately bounds consecutive non-deadline
//! host-I/O failures on one handle. Expiry of the bounded owner-poll slice
//! remains ordinary no-progress.
//! Critical-stream bootstrap
//! is terminal and removes the accepted handle after any partial failure.
//! Batched `CANCEL_PUSH` cleanup processes every queued stream and immediately
//! surfaces a newly triggered transport invariant failure without attempting a
//! now-moot flush; otherwise a failed reset flush precedes an individual
//! per-stream cleanup error.
//! Request accumulation checks receive-half liveness after zero progress, so a
//! terminal request half fails promptly instead of relying only on the bounded
//! empty-poll ceiling while whole-stream transport state remains active.
//! Buffered requests have independent raw-body, framing, and receive-time limits.

use super::H3HeaderFields;

use std::cell::{Cell, RefCell};
mod scheduling;

use std::collections::{HashMap, HashSet};
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use starfish_quic::{
    decode_varint, encode_varint, ConnectionHandle, ConnectionState, QuicEndpoint, QuicError,
    QuicServerConfig, DEFAULT_STREAM_SEND_TIMEOUT,
};
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep_interruptible;
use starfish_reactor::cooperative_synchronization::lock::{CooperativeFairLock, LockResult};
use starfish_reactor::reactor::{cooperative_yield, Reactor};

use super::error;
use super::frame::{decode_all_frames_at_eof, H3Frame, H3Setting, MessageStreamLengthTracker};
use super::qpack::decoder::QpackDecoder;
use super::qpack::encoder::QpackEncoder;
use super::{
    connection_close_for_error, ensure_initial_headers_seen, ensure_message_stream_receive_active,
    ensure_outbound_push_capacity, ensure_push_parent_active, ensure_request_method_capacity,
    force_h3_alpn, h3_connection_error, h3_connection_frame_unexpected,
    h3_critical_stream_send_error, h3_excessive_load, h3_id_error, h3_message_error,
    h3_stream_creation_error, local_settings, map_peer_uni_stream_recv_error,
    message_stream_receive_error, push_id_before_goaway, push_id_within_limit,
    qpack_decoder_stream_error, qpack_decompression_failed, qpack_encoder_stream_error,
    quic_cleanup_terminalized_transport, release_terminal_http3_bookkeeping,
    request_pseudo_headers, request_stream_reset_code_for_error,
    stream_cleanup_refusal_is_retryable, track_request_method, update_peer_goaway_id,
    update_peer_max_push_id, validate_cancel_push_id, validate_outbound_field_section_size,
    validate_outbound_response, validate_priority_update_push_id,
    validate_priority_update_request_id, validate_push_request_headers,
    validate_request_body_semantics, validate_request_header, validate_request_headers,
    validate_request_trailers, validate_response_header, validate_settings, MessageRole,
    PendingPush, LOCAL_QPACK_BLOCKED_STREAMS, LOCAL_QPACK_MAX_TABLE_CAPACITY,
};
use crate::error::HttpError;

const CONTROL_STREAM_TYPE: u64 = 0x00;
const PUSH_STREAM_TYPE: u64 = 0x01;
const QPACK_ENCODER_STREAM_TYPE: u64 = 0x02;
const QPACK_DECODER_STREAM_TYPE: u64 = 0x03;
const MAX_UNI_STREAM_TYPE_BYTES: usize = 8;
const MAX_UNI_STREAM_PENDING_BYTES: usize = 64 * 1024;
/// Maximum time one endpoint drive may hold the shared fair lock while a send
/// waits for peer flow-control credit.
const ENDPOINT_SEND_DRIVE_SLICE: Duration = Duration::from_millis(10);
/// One endpoint-lock acquisition slice for detached cleanup.
///
/// Owner loss still terminates cleanup through durable connection abandonment;
/// while the owner remains live, stream-only reset intent survives a contended
/// slice and retries without abandoning the multiplexed connection.
const DEFERRED_ENDPOINT_CLEANUP_TIMEOUT: Duration = Duration::from_millis(50);
/// Absolute budget for acquiring the endpoint and applying one generation of
/// pending stream-cleanup intent.
///
/// The deadline starts when that generation is first observed and is not
/// refreshed by lock contention or a later capacity refusal. Once the
/// generation completes without a refusal, a subsequently queued reset starts
/// a new budget. Expiry preserves the acquisition timeout or typed refusal for
/// the owner and abandons the connection locally.
const DEFERRED_STREAM_CLEANUP_RETRY_BUDGET: Duration = Duration::from_secs(1);
/// Absolute budget for the cleanup worker to acquire the endpoint solely to
/// remove a connection after publishing a sticky terminal cleanup failure.
///
/// Expiry transfers the removal intent to the server-owned abandonment map so
/// the detached worker cannot remain alive for the connection lifetime under
/// sustained endpoint-lock contention.
const DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET: Duration = Duration::from_secs(1);
const DEFAULT_ENDPOINT_ACCEPT_DRIVE_SLICE: Duration = Duration::from_millis(10);
/// Keep caller-configured accept timings representable by both the monotonic
/// and wall-clock deadline arithmetic used by the reactor I/O stack.
const MAX_ENDPOINT_ACCEPT_TIMING: Duration = Duration::from_secs(30);
const ENDPOINT_ZERO_PROGRESS_DELAY: Duration = Duration::from_millis(1);
const MAX_ENDPOINT_ZERO_PROGRESS_DELAY: Duration = Duration::from_millis(64);

type DeferredAbandonOwners = HashMap<ConnectionHandle, Weak<Cell<bool>>>;
type SharedDeferredAbandons = Rc<RefCell<DeferredAbandonOwners>>;

async fn wait_for_endpoint_retry(delay: Duration) -> Result<(), HttpError> {
    if cooperative_sleep_interruptible(delay).await {
        Ok(())
    } else {
        Err(HttpError::Quic(QuicError::ReactorShutdown))
    }
}

fn accept_idle_backoff_after_drive(
    received_datagram: bool,
    current: Duration,
    maximum: Duration,
) -> (Option<Duration>, Duration) {
    if received_datagram {
        (None, ENDPOINT_ZERO_PROGRESS_DELAY)
    } else {
        (Some(current), current.saturating_mul(2).min(maximum))
    }
}

fn bounded_endpoint_accept_timing(value: Duration) -> Duration {
    value.clamp(Duration::from_millis(1), MAX_ENDPOINT_ACCEPT_TIMING)
}

fn deferred_cleanup_retry_backoff(current: Duration) -> (Duration, Duration) {
    let delay = current.min(MAX_ENDPOINT_ZERO_PROGRESS_DELAY);
    (
        delay,
        delay
            .saturating_mul(2)
            .min(MAX_ENDPOINT_ZERO_PROGRESS_DELAY),
    )
}

#[derive(Debug)]
struct DeferredStreamCleanupRetry {
    deadline: Instant,
    error: QuicError,
}

#[derive(Clone, Copy, Debug)]
struct DeferredTerminalAbandonRetry {
    deadline: Instant,
}

impl DeferredTerminalAbandonRetry {
    fn with_budget(now: Instant, budget: Duration) -> Self {
        Self {
            deadline: now + budget,
        }
    }

    fn acquisition_deadline(&self, now: Instant) -> Instant {
        (now + DEFERRED_ENDPOINT_CLEANUP_TIMEOUT).min(self.deadline)
    }

    fn retry_delay(&self, now: Instant, current: Duration) -> Option<(Duration, Duration)> {
        let remaining = self.deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return None;
        }
        let (delay, next) = deferred_cleanup_retry_backoff(current);
        Some((delay.min(remaining), next))
    }
}

impl DeferredStreamCleanupRetry {
    fn with_budget(now: Instant, budget: Duration, error: QuicError) -> Self {
        Self {
            deadline: now + budget,
            error,
        }
    }

    fn acquisition_deadline(&self, now: Instant) -> Instant {
        (now + DEFERRED_ENDPOINT_CLEANUP_TIMEOUT).min(self.deadline)
    }

    fn retry_delay(
        &self,
        now: Instant,
        current: Duration,
        minimum: Duration,
    ) -> Option<(Duration, Duration)> {
        let remaining = self.deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return None;
        }
        let (delay, next) = deferred_cleanup_retry_backoff(current.max(minimum));
        Some((delay.min(remaining), next))
    }

    fn expired_error(&self, now: Instant) -> Option<QuicError> {
        (now >= self.deadline).then(|| self.error.clone())
    }
}

/// HTTP/3 server listener.
///
/// This listener is owner-reactor local because its [`QuicEndpoint`] contains
/// owner-local congestion-controller state. Share work through accepted
/// application messages rather than moving the listener between OS threads.
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<starfish_http::h3::server::H3Server>();
/// ```
pub struct H3Server {
    endpoint: CooperativeFairLock<QuicEndpoint>,
    deferred_abandons: SharedDeferredAbandons,
    local_addr: SocketAddr,
    endpoint_accept_drive_slice: Duration,
    endpoint_accept_idle_backoff: Duration,
}

impl H3Server {
    /// Bind an HTTP/3 server to the given address.
    /// Local QUIC windows below 15 bytes per stream or 17 bytes total
    /// return [`HttpError::LocalPolicy`] before binding the socket.
    pub async fn bind(addr: SocketAddr, mut config: QuicServerConfig) -> Result<Self, HttpError> {
        super::check_bootstrap_windows(config.initial_max_data, config.initial_max_stream_data)?;
        force_h3_alpn(&mut config.tls_config.alpn_protocols);
        let endpoint = QuicEndpoint::bind(addr, config)
            .await
            .map_err(HttpError::Quic)?;
        let local_addr = endpoint.local_addr().map_err(HttpError::Io)?;
        Ok(Self {
            endpoint: CooperativeFairLock::new(endpoint),
            deferred_abandons: Rc::new(RefCell::new(HashMap::new())),
            local_addr,
            endpoint_accept_drive_slice: DEFAULT_ENDPOINT_ACCEPT_DRIVE_SLICE,
            endpoint_accept_idle_backoff: MAX_ENDPOINT_ZERO_PROGRESS_DELAY,
        })
    }

    /// Returns the local socket address this server is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Set the maximum UDP-drive interval performed while holding the shared
    /// endpoint lock in [`Self::accept`].
    ///
    /// Smaller values reduce contention with established connections. Values
    /// are clamped to the inclusive range from one millisecond through
    /// thirty seconds, keeping downstream deadline arithmetic representable
    /// even for adversarial configuration input.
    pub fn set_accept_drive_slice(&mut self, slice: Duration) {
        self.endpoint_accept_drive_slice = bounded_endpoint_accept_timing(slice);
    }

    /// Set the maximum idle delay between bounded endpoint-drive attempts in
    /// [`Self::accept`].
    ///
    /// A larger value reduces wakeups for an idle listener at the cost of
    /// delaying a newly arriving handshake by at most this duration. Values
    /// are clamped to the inclusive range from one millisecond through
    /// thirty seconds, keeping downstream sleep/deadline arithmetic
    /// representable even for adversarial configuration input.
    pub fn set_accept_idle_backoff(&mut self, backoff: Duration) {
        self.endpoint_accept_idle_backoff = bounded_endpoint_accept_timing(backoff);
    }

    /// Deterministically remove connections recorded by dropped connection owners.
    ///
    /// Normal operation drains this queue from the best-effort cleanup worker
    /// and from [`Self::accept`]. A graceful shutdown that stops accepting can
    /// call this method before dropping the server endpoint.
    pub async fn drain_abandoned_connections(&self) {
        let mut endpoint = self.endpoint.acquire().await;
        drain_deferred_abandons(&mut endpoint, &self.deferred_abandons, None);
    }

    /// Accept the next HTTP/3 connection.
    pub async fn accept(&mut self) -> Result<H3ServerConnection, HttpError> {
        let mut idle_backoff = ENDPOINT_ZERO_PROGRESS_DELAY;
        let handle = loop {
            let (accepted, received_datagram) = {
                let mut endpoint = self.endpoint.acquire().await;
                drain_deferred_abandons(&mut endpoint, &self.deferred_abandons, None);
                endpoint
                    .accept_with_timeout_progress(&Some(IOTimeout::Duration(
                        self.endpoint_accept_drive_slice,
                    )))
                    .await
                    .map_err(HttpError::Quic)?
            };
            if let Some(handle) = accepted {
                break handle;
            }
            let (delay, next_backoff) = accept_idle_backoff_after_drive(
                received_datagram,
                idle_backoff,
                self.endpoint_accept_idle_backoff,
            );
            idle_backoff = next_backoff;
            if let Some(delay) = delay {
                wait_for_endpoint_retry(delay).await?;
            }
        };

        let mut conn = H3ServerConnection::new(
            self.endpoint.clone(),
            Rc::clone(&self.deferred_abandons),
            handle,
        );
        conn.open_control_stream().await?;
        Ok(conn)
    }
}

/// A single HTTP/3 server connection, handling requests from one client.
///
/// Dropping this value cannot await the shared endpoint lock, so it records
/// forced abandonment; cleanup is drained by the detached best-effort worker
/// or a later owner/listener endpoint acquisition. If neither can run, the
/// endpoint retains the handle until it is dropped.
/// An owner operation that drains its own fallback returns
/// `QuicError::ConnectionDraining` and releases HTTP/3 bookkeeping rather than
/// continuing with the now-removed endpoint handle.
/// Listener-first draining publishes the same result through an owner-local
/// tombstone, so consuming the shared fallback never degrades a later owner
/// call to an unknown-handle error.
/// A terminal error discovered by deferred cleanup is recorded before the
/// worker removes the QUIC handle. Every later owner operation returns
/// [`HttpError::DeferredCleanupTerminal`] with the original QUIC failure as its
/// error source and releases all request/push bookkeeping.
/// Like [`H3Server`], a connection stays on its owner reactor.
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<starfish_http::h3::server::H3ServerConnection>();
/// ```
pub struct H3ServerConnection {
    endpoint: CooperativeFairLock<QuicEndpoint>,
    deferred_abandons: SharedDeferredAbandons,
    durable_abandon_observed: Rc<Cell<bool>>,
    handle: ConnectionHandle,
    encoder: QpackEncoder,
    decoder: QpackDecoder,
    peer_settings: Option<Vec<H3Setting>>,
    peer_max_field_section_size: Option<u64>,
    control_stream_opened: bool,
    critical_stream_failed: bool,
    local_control_stream_id: Option<u64>,
    local_qpack_encoder_stream_id: Option<u64>,
    local_qpack_decoder_stream_id: Option<u64>,
    uni_stream_states: HashMap<u64, UniStreamState>,
    peer_control_stream_id: Option<u64>,
    peer_qpack_encoder_stream_id: Option<u64>,
    peer_qpack_decoder_stream_id: Option<u64>,
    peer_max_push_id: Option<u64>,
    /// First Push ID rejected by a client GOAWAY, if received.
    peer_goaway_push_id: Option<u64>,
    next_local_push_id: u64,
    outbound_push_streams: HashMap<u64, u64>,
    cancelled_outbound_push_streams: Vec<u64>,
    request_methods: HashMap<u64, http::Method>,
    priorities: HashMap<u64, super::H3Priority>,
    deferred_cleanup: Rc<RefCell<DeferredEndpointCleanup>>,
    cleanup_owner_alive: Rc<Cell<bool>>,
    /// Maximum DATA payload bytes accepted on one inbound request stream.
    max_raw_request_body_size: Option<usize>,
    request_read_timeout: Duration,
    /// Only one operation owns this connection. The guard restores its parent budget
    /// when an operation returns or its future is cancelled.
    operation_deadline: Rc<Cell<Option<OwnerDeadline>>>,
    /// Explicit retained-framing budget for inbound request streams, when set.
    ///
    /// `None` derives the effective default from the raw request-body
    /// ceiling; see `crate::h3::derived_framing_default`.
    max_request_framing_size: Option<usize>,
}

/// The accumulator lives in the buffered read future. Once selected, a
/// request must never be handed to a fresh parser after that future is lost.
struct BufferedRequestRead<'a> {
    conn: &'a mut H3ServerConnection,
    id: u64,
    cancel_on_drop: bool,
}

impl Drop for BufferedRequestRead<'_> {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            // No method slot exists until validation succeeds. Publishing the
            // intent also excludes the stream from immediate driver selection.
            self.conn.priorities.remove(&self.id);
            self.conn
                .defer_stream_error_cleanup(self.id, error::H3_REQUEST_CANCELLED);
        }
    }
}

/// Owns the final response while QUIC can accept only a prefix of it.
struct BufferedResponseSend<'a> {
    conn: &'a mut H3ServerConnection,
    id: u64,
    accepted: usize,
    wire_len: usize,
}

impl Drop for BufferedResponseSend<'_> {
    fn drop(&mut self) {
        if self.accepted == self.wire_len {
            self.conn.request_methods.remove(&self.id);
            self.conn.priorities.remove(&self.id);
        } else if self.accepted > 0 {
            self.conn.finish_failed_request(self.id);
        }
    }
}

#[derive(Clone, Copy)]
struct OwnerDeadline {
    at: Instant,
    request: Option<u64>,
}

impl OwnerDeadline {
    fn error(self) -> HttpError {
        match self.request {
            Some(id) => super::request_read_timeout_error(id),
            None => H3ServerConnection::send_timeout_error(),
        }
    }

    fn remaining(self) -> Result<Duration, HttpError> {
        let left = self.at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(self.error())
        } else {
            Ok(left)
        }
    }
}

pub(super) struct DeadlineScope {
    active: Rc<Cell<Option<OwnerDeadline>>>,
    previous: Option<OwnerDeadline>,
}

impl DeadlineScope {
    pub(super) fn remaining(&self) -> Result<Duration, HttpError> {
        self.active
            .get()
            .expect("installed operation deadline")
            .remaining()
    }

    fn set(&self, deadline: OwnerDeadline) {
        self.active.set(Some(
            self.previous
                .filter(|p| p.at <= deadline.at)
                .unwrap_or(deadline),
        ));
    }
}

impl Drop for DeadlineScope {
    fn drop(&mut self) {
        self.active.set(self.previous);
    }
}

// These borrows are disjoint from the endpoint lock. Control-frame processing
// can lock a cloned handle and then update H3 state under that same guard.
struct EndpointOwner<'a> {
    handle: ConnectionHandle,
    abandons: &'a SharedDeferredAbandons,
    observed: &'a Cell<bool>,
    cleanup: &'a Rc<RefCell<DeferredEndpointCleanup>>,
    methods: &'a mut HashMap<u64, http::Method>,
    pushes: &'a mut HashMap<u64, u64>,
    cancelled: &'a mut Vec<u64>,
}

impl EndpointOwner<'_> {
    async fn acquire<'a>(
        self,
        lock: &'a CooperativeFairLock<QuicEndpoint>,
        deadline: Option<OwnerDeadline>,
    ) -> Result<LockResult<'a, QuicEndpoint>, HttpError> {
        let acquired = match deadline {
            Some(d) => lock.acquire_before(d.at).await.ok_or_else(|| d.error()),
            None => Ok(lock.acquire().await),
        };
        let result = acquired.and_then(|mut guard| {
            drain_deferred_abandons(&mut guard, self.abandons, Some(self.handle));
            observe_reaped_owner_handle(&guard, self.abandons, self.handle, self.observed);
            if let Some(d) = deadline {
                d.remaining()?;
            }
            Ok(guard)
        });
        deferred_abandon_owner_result(
            self.cleanup,
            self.methods,
            self.pushes,
            self.cancelled,
            self.observed.get(),
            result,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamCleanup {
    Reset(u64),
    StopRequestBody,
}

struct DeferredEndpointCleanup {
    scheduled: bool,
    close: Option<(u64, Vec<u8>)>,
    abandon_connection: bool,
    stream_resets: HashMap<u64, StreamCleanup>,
    /// Sticky owner-visible failure recorded before the worker removes a
    /// connection whose deferred cleanup could not be completed safely.
    terminal_failure: Option<QuicError>,
    /// Test-observation counter only; production retry decisions use the
    /// deadline state owned by the deferred-cleanup worker.
    #[cfg(test)]
    retryable_stream_cleanup_refusals: usize,
    /// Retry budget stored here so focused tests can shorten it; production
    /// instances retain `DEFERRED_STREAM_CLEANUP_RETRY_BUDGET`.
    #[cfg(test)]
    stream_cleanup_retry_budget: Duration,
    /// Terminal-abandon budget stored here so focused tests can shorten it;
    /// production instances retain `DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET`.
    #[cfg(test)]
    terminal_abandon_retry_budget: Duration,
}

// In production the test-observation fields below are cfg-elided, making this
// projection look derivable to Clippy. Keep one implementation across both
// projections so adding a production field cannot silently diverge from the
// test defaults, whose retry budgets intentionally have nonzero values.
#[allow(clippy::derivable_impls)]
impl Default for DeferredEndpointCleanup {
    fn default() -> Self {
        Self {
            scheduled: false,
            close: None,
            abandon_connection: false,
            stream_resets: HashMap::new(),
            terminal_failure: None,
            #[cfg(test)]
            retryable_stream_cleanup_refusals: 0,
            #[cfg(test)]
            stream_cleanup_retry_budget: DEFERRED_STREAM_CLEANUP_RETRY_BUDGET,
            #[cfg(test)]
            terminal_abandon_retry_budget: DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeferredCleanupTimeoutAction {
    RetryStreamResets,
    RetryTerminalAbandon,
    RecordConnectionAbandon,
    Complete,
}

fn deferred_cleanup_timeout_action(
    owner_alive: bool,
    pending: &DeferredEndpointCleanup,
) -> DeferredCleanupTimeoutAction {
    if !owner_alive || pending.close.is_some() {
        DeferredCleanupTimeoutAction::RecordConnectionAbandon
    } else if pending.terminal_failure.is_some() && pending.abandon_connection {
        DeferredCleanupTimeoutAction::RetryTerminalAbandon
    } else if pending.abandon_connection {
        DeferredCleanupTimeoutAction::RecordConnectionAbandon
    } else if pending.stream_resets.is_empty() {
        DeferredCleanupTimeoutAction::Complete
    } else {
        DeferredCleanupTimeoutAction::RetryStreamResets
    }
}

fn deferred_cleanup_error_requires_connection_abandon(error: &QuicError) -> bool {
    !error.is_retryable_drive_error()
}

fn classify_deferred_cleanup_progress_error(
    retry: Option<&mut DeferredStreamCleanupRetry>,
    error: QuicError,
) -> Option<QuicError> {
    if deferred_cleanup_error_requires_connection_abandon(&error) {
        return Some(error);
    }
    if let Some(retry) = retry {
        // A retryable drive error can replace the diagnostic, but it must not
        // refresh the absolute deadline established for this pending reset-
        // intent generation.
        retry.error = error;
    }
    None
}

fn deferred_stream_cleanup_acquisition_timeout() -> QuicError {
    QuicError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "timed out acquiring the shared QUIC endpoint for deferred stream cleanup",
    ))
}

fn deferred_stream_cleanup_is_vacuously_complete(state: ConnectionState) -> bool {
    matches!(
        state,
        ConnectionState::Closing | ConnectionState::Draining | ConnectionState::Closed
    )
}

fn deferred_stream_cleanup_retry_budget(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
) -> Duration {
    #[cfg(test)]
    {
        pending.borrow().stream_cleanup_retry_budget
    }
    #[cfg(not(test))]
    {
        let _ = pending;
        DEFERRED_STREAM_CLEANUP_RETRY_BUDGET
    }
}

fn deferred_terminal_abandon_retry_budget(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
) -> Duration {
    #[cfg(test)]
    {
        pending.borrow().terminal_abandon_retry_budget
    }
    #[cfg(not(test))]
    {
        let _ = pending;
        DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET
    }
}

impl DeferredEndpointCleanup {
    fn queue_stream_cleanup(&mut self, stream_id: u64, intent: StreamCleanup) {
        let entry = self.stream_resets.entry(stream_id).or_insert(intent);
        if *entry == StreamCleanup::StopRequestBody {
            *entry = intent;
        }
    }
}

fn record_deferred_terminal_cleanup_failure(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
    error: QuicError,
) {
    pending.borrow_mut().terminal_failure.get_or_insert(error);
    finish_deferred_cleanup(pending);
}

fn finish_deferred_cleanup(pending: &Rc<RefCell<DeferredEndpointCleanup>>) {
    let mut pending = pending.borrow_mut();
    pending.scheduled = false;
    pending.close = None;
    pending.abandon_connection = false;
    pending.stream_resets.clear();
}

fn promote_deferred_terminal_cleanup_failure_to_abandon(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
    error: QuicError,
) {
    let mut pending = pending.borrow_mut();
    pending.terminal_failure.get_or_insert(error);
    pending.close = None;
    pending.abandon_connection = true;
    pending.stream_resets.clear();
    // Keep the existing worker responsible for removing the endpoint handle.
    // Owner calls may surface the sticky error immediately, but cleanup no
    // longer depends on an unrelated listener operation draining a queue.
    pending.scheduled = true;
}

fn record_deferred_close_failure(pending: &Rc<RefCell<DeferredEndpointCleanup>>, error: QuicError) {
    // QuicEndpoint::close_connection_with_timeout removes the managed handle
    // on every error, including a bounded timeout. Unlike a flush timeout,
    // there is no live handle or queued close left for ordinary driving, so
    // every close failure must remain owner-visible.
    record_deferred_terminal_cleanup_failure(pending, error);
}

fn deferred_terminal_cleanup_failure(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
) -> Option<HttpError> {
    pending
        .borrow()
        .terminal_failure
        .clone()
        .map(|cause| HttpError::DeferredCleanupTerminal {
            cause: Box::new(HttpError::Quic(cause)),
        })
}

/// Prefer a sticky failure published while an owner operation awaited the
/// shared endpoint lock.
///
/// Public operations check at entry, but the detached cleanup worker can win
/// the lock in between that check and acquisition. Applying this selector
/// after every wait prevents the removed handle's secondary error from hiding
/// the connection-terminal cleanup result and its preserved source.
fn prefer_deferred_terminal_cleanup_failure<T>(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
    request_methods: &mut HashMap<u64, http::Method>,
    outbound_push_streams: &mut HashMap<u64, u64>,
    cancelled_outbound_push_streams: &mut Vec<u64>,
    result: Result<T, HttpError>,
) -> Result<T, HttpError> {
    match deferred_terminal_cleanup_failure(pending) {
        Some(error) => {
            request_methods.clear();
            outbound_push_streams.clear();
            cancelled_outbound_push_streams.clear();
            Err(error)
        }
        None => result,
    }
}

fn deferred_abandon_owner_result<T>(
    pending: &Rc<RefCell<DeferredEndpointCleanup>>,
    request_methods: &mut HashMap<u64, http::Method>,
    outbound_push_streams: &mut HashMap<u64, u64>,
    cancelled_outbound_push_streams: &mut Vec<u64>,
    durable_abandon_observed: bool,
    result: Result<T, HttpError>,
) -> Result<T, HttpError> {
    let result = if durable_abandon_observed {
        request_methods.clear();
        outbound_push_streams.clear();
        cancelled_outbound_push_streams.clear();
        let cleanup = HttpError::Quic(QuicError::ConnectionDraining);
        match result {
            Ok(_) => Err(cleanup),
            Err(primary) => Err(HttpError::Cleanup {
                cleanup: Box::new(cleanup),
                primary: Box::new(primary),
            }),
        }
    } else {
        result
    };
    // A separately published cleanup failure remains the authoritative cause
    // even when this call also drained the durable abandonment fallback.
    prefer_deferred_terminal_cleanup_failure(
        pending,
        request_methods,
        outbound_push_streams,
        cancelled_outbound_push_streams,
        result,
    )
}

fn drain_deferred_abandons(
    endpoint: &mut QuicEndpoint,
    deferred_abandons: &SharedDeferredAbandons,
    watched_handle: Option<ConnectionHandle>,
) -> bool {
    let handles = mem::take(&mut *deferred_abandons.borrow_mut());
    let watched_was_abandoned = watched_handle.is_some_and(|handle| handles.contains_key(&handle));
    for (handle, owner_observed) in handles {
        endpoint.abandon_connection(handle);
        // Removing the server-owned fallback must not erase the terminal state
        // from a still-live connection owner. A weak flag avoids retaining a
        // dropped owner merely to preserve an otherwise useless tombstone.
        if let Some(owner_observed) = owner_observed.upgrade() {
            owner_observed.set(true);
        }
    }
    watched_was_abandoned
}

fn observe_reaped_owner_handle(
    endpoint: &QuicEndpoint,
    deferred_abandons: &SharedDeferredAbandons,
    handle: ConnectionHandle,
    durable_abandon_observed: &Cell<bool>,
) {
    if endpoint.connection_state(handle).is_err() {
        // Ordinary endpoint maintenance can reap a peer-closed or timed-out
        // connection before any owner operation acquires the shared endpoint.
        // Publish the same local tombstone used by explicit abandonment so no
        // operation can leak a raw unknown-handle diagnostic or stale H3 state.
        durable_abandon_observed.set(true);
        deferred_abandons.borrow_mut().remove(&handle);
    }
}

fn record_deferred_abandon(
    deferred_abandons: &SharedDeferredAbandons,
    handle: ConnectionHandle,
    owner_observed: &Rc<Cell<bool>>,
) {
    // Publishing the durable fallback is itself a terminal owner event. Set
    // the owner-local tombstone before inserting the global record so an
    // operation whose endpoint-lock wait times out concurrently cannot return
    // the secondary acquisition error and continue using this connection.
    owner_observed.set(true);
    deferred_abandons
        .borrow_mut()
        .insert(handle, Rc::downgrade(owner_observed));
}

fn abandon_endpoint_connection_for_live_owner(
    endpoint: &mut QuicEndpoint,
    deferred_abandons: &SharedDeferredAbandons,
    handle: ConnectionHandle,
    owner_observed: &Rc<Cell<bool>>,
) {
    owner_observed.set(true);
    endpoint.abandon_connection(handle);
    deferred_abandons.borrow_mut().remove(&handle);
}

fn remove_redundant_deferred_abandon(
    deferred_abandons: &SharedDeferredAbandons,
    handle: ConnectionHandle,
    durable_abandon_observed: &Cell<bool>,
) {
    // A previously published fallback is the durable owner-loss obligation.
    // A later worker may discover that its stream cleanup is vacuous, but it
    // must not erase that independent obligation before an endpoint owner has
    // consumed it. Without the owner tombstone there is no such obligation,
    // so an incidental stale entry can be discarded.
    if !durable_abandon_observed.get() {
        deferred_abandons.borrow_mut().remove(&handle);
    }
}

/// Detached owner-reactor task that serializes all deferred endpoint cleanup.
///
/// Keeping the task inputs and retry state on one named value makes ownership
/// explicit at the spawn boundary. Each transition method owns a short-lived
/// RefCell borrow and releases it before awaiting endpoint progress or a
/// cooperative backoff.
struct DeferredCleanupWorker {
    endpoint: CooperativeFairLock<QuicEndpoint>,
    handle: ConnectionHandle,
    pending: Rc<RefCell<DeferredEndpointCleanup>>,
    owner_alive: Rc<Cell<bool>>,
    durable_abandon_observed: Rc<Cell<bool>>,
    deferred_abandons: SharedDeferredAbandons,
    stream_reset_retry_delay: Duration,
    terminal_abandon_retry_delay: Duration,
    stream_reset_retry: Option<DeferredStreamCleanupRetry>,
    terminal_abandon_retry: Option<DeferredTerminalAbandonRetry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeferredCleanupWorkerControl {
    Continue,
    Stop,
}

impl DeferredCleanupWorker {
    fn new(
        endpoint: CooperativeFairLock<QuicEndpoint>,
        handle: ConnectionHandle,
        pending: Rc<RefCell<DeferredEndpointCleanup>>,
        owner_alive: Rc<Cell<bool>>,
        durable_abandon_observed: Rc<Cell<bool>>,
        deferred_abandons: SharedDeferredAbandons,
    ) -> Self {
        Self {
            endpoint,
            handle,
            pending,
            owner_alive,
            durable_abandon_observed,
            deferred_abandons,
            stream_reset_retry_delay: ENDPOINT_ZERO_PROGRESS_DELAY,
            terminal_abandon_retry_delay: ENDPOINT_ZERO_PROGRESS_DELAY,
            stream_reset_retry: None,
            terminal_abandon_retry: None,
        }
    }

    fn observe_owner_and_retry_state(&mut self, now: Instant) -> Option<Instant> {
        if !self.owner_alive.get() {
            let mut pending = self.pending.borrow_mut();
            pending.close = None;
            pending.stream_resets.clear();
            pending.abandon_connection = true;
        }

        let (connection_cleanup_pending, stream_resets_pending) = {
            let pending = self.pending.borrow();
            (
                pending.close.is_some() || pending.abandon_connection,
                !pending.stream_resets.is_empty(),
            )
        };
        if connection_cleanup_pending {
            // Connection-terminal cleanup supersedes the retry budget for one
            // stream reset.
            self.stream_reset_retry = None;
            self.stream_reset_retry_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
        } else if stream_resets_pending {
            self.stream_reset_retry.get_or_insert_with(|| {
                DeferredStreamCleanupRetry::with_budget(
                    now,
                    deferred_stream_cleanup_retry_budget(&self.pending),
                    deferred_stream_cleanup_acquisition_timeout(),
                )
            });
        } else {
            self.stream_reset_retry = None;
            self.stream_reset_retry_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
        }

        let terminal_abandon_pending = {
            let pending = self.pending.borrow();
            pending.terminal_failure.is_some() && pending.abandon_connection
        };
        if terminal_abandon_pending {
            self.terminal_abandon_retry.get_or_insert_with(|| {
                DeferredTerminalAbandonRetry::with_budget(
                    now,
                    deferred_terminal_abandon_retry_budget(&self.pending),
                )
            });
        } else {
            self.terminal_abandon_retry = None;
            self.terminal_abandon_retry_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
        }

        if let Some(error) = self
            .stream_reset_retry
            .as_ref()
            .and_then(|retry| retry.expired_error(now))
        {
            promote_deferred_terminal_cleanup_failure_to_abandon(&self.pending, error);
            self.stream_reset_retry = None;
            self.stream_reset_retry_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
            return None;
        }

        let mut deadline = self
            .stream_reset_retry
            .as_ref()
            .map_or(now + DEFERRED_ENDPOINT_CLEANUP_TIMEOUT, |retry| {
                retry.acquisition_deadline(now)
            });
        if let Some(retry) = self.terminal_abandon_retry {
            deadline = deadline.min(retry.acquisition_deadline(now));
        }
        Some(deadline)
    }

    fn record_durable_abandon_and_finish(&self) {
        record_deferred_abandon(
            &self.deferred_abandons,
            self.handle,
            &self.durable_abandon_observed,
        );
        finish_deferred_cleanup(&self.pending);
    }

    async fn handle_acquisition_timeout(&mut self) -> DeferredCleanupWorkerControl {
        let action = {
            let pending = self.pending.borrow();
            deferred_cleanup_timeout_action(self.owner_alive.get(), &pending)
        };

        match action {
            DeferredCleanupTimeoutAction::RetryStreamResets => {
                // Keep one worker and its coalesced reset map alive across lock
                // contention. Capped exponential delay prevents it from
                // hot-contending with owner operations, while the absolute
                // budget prevents a detached worker from living forever.
                let retry_budget = deferred_stream_cleanup_retry_budget(&self.pending);
                let retry = self.stream_reset_retry.get_or_insert_with(|| {
                    DeferredStreamCleanupRetry::with_budget(
                        Instant::now(),
                        retry_budget,
                        deferred_stream_cleanup_acquisition_timeout(),
                    )
                });
                let Some((delay, next_delay)) = retry.retry_delay(
                    Instant::now(),
                    self.stream_reset_retry_delay,
                    Duration::ZERO,
                ) else {
                    promote_deferred_terminal_cleanup_failure_to_abandon(
                        &self.pending,
                        retry.error.clone(),
                    );
                    self.stream_reset_retry = None;
                    self.stream_reset_retry_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
                    return DeferredCleanupWorkerControl::Continue;
                };
                self.stream_reset_retry_delay = next_delay;
                if cooperative_sleep_interruptible(delay).await {
                    DeferredCleanupWorkerControl::Continue
                } else {
                    self.record_durable_abandon_and_finish();
                    DeferredCleanupWorkerControl::Stop
                }
            }
            DeferredCleanupTimeoutAction::RetryTerminalAbandon => {
                let Some((delay, next_delay)) = self.terminal_abandon_retry.and_then(|retry| {
                    retry.retry_delay(Instant::now(), self.terminal_abandon_retry_delay)
                }) else {
                    self.record_durable_abandon_and_finish();
                    return DeferredCleanupWorkerControl::Stop;
                };
                self.terminal_abandon_retry_delay = next_delay;
                if cooperative_sleep_interruptible(delay).await {
                    DeferredCleanupWorkerControl::Continue
                } else {
                    self.record_durable_abandon_and_finish();
                    DeferredCleanupWorkerControl::Stop
                }
            }
            DeferredCleanupTimeoutAction::RecordConnectionAbandon => {
                self.record_durable_abandon_and_finish();
                DeferredCleanupWorkerControl::Stop
            }
            DeferredCleanupTimeoutAction::Complete => {
                finish_deferred_cleanup(&self.pending);
                DeferredCleanupWorkerControl::Stop
            }
        }
    }

    fn endpoint_cleanup_is_vacuous(&self, endpoint: &QuicEndpoint) -> bool {
        match endpoint.connection_state(self.handle) {
            Err(_) => true,
            Ok(state) => deferred_stream_cleanup_is_vacuously_complete(state),
        }
    }

    fn finish_vacuous_cleanup(&self) {
        // A previously published owner-loss fallback remains authoritative;
        // otherwise an incidental stale entry can be removed.
        remove_redundant_deferred_abandon(
            &self.deferred_abandons,
            self.handle,
            &self.durable_abandon_observed,
        );
        finish_deferred_cleanup(&self.pending);
    }

    fn apply_stream_resets(
        &mut self,
        endpoint: &mut QuicEndpoint,
        stream_resets: HashMap<u64, StreamCleanup>,
    ) -> (Option<QuicError>, Option<QuicError>) {
        let mut first_cleanup_error = None;
        let mut internal_invariant_error = None;
        let mut retryable_stream_cleanup_refusal = None;

        for (stream_id, intent) in stream_resets {
            let previous_state = endpoint.connection_state(self.handle).ok();
            let result = match intent {
                StreamCleanup::Reset(code) => endpoint.abandon_stream(self.handle, stream_id, code),
                StreamCleanup::StopRequestBody => {
                    endpoint.abandon_stream_receive(self.handle, stream_id, error::H3_NO_ERROR)
                }
            };
            match result {
                Ok(_) => {}
                Err(error) if stream_cleanup_refusal_is_retryable(&error) => {
                    retryable_stream_cleanup_refusal.get_or_insert_with(|| error.clone());
                    #[cfg(test)]
                    {
                        self.pending.borrow_mut().retryable_stream_cleanup_refusals += 1;
                    }
                    // Capacity can recover only after peer final-size progress.
                    // Preserve the exact reset intent within the absolute retry
                    // budget.
                    self.pending
                        .borrow_mut()
                        .queue_stream_cleanup(stream_id, intent);
                }
                Err(error) => {
                    if previous_state
                        .is_some_and(|state| quic_cleanup_terminalized_transport(state, &error))
                    {
                        internal_invariant_error.get_or_insert(error);
                    } else {
                        first_cleanup_error.get_or_insert(error);
                    }
                }
            }
        }

        if let Some(error) = retryable_stream_cleanup_refusal {
            if let Some(retry) = self.stream_reset_retry.as_mut() {
                // Preserve the original nonrefreshing deadline while replacing
                // the provisional acquisition timeout with the authoritative
                // transport refusal that an owner can act on.
                retry.error = error;
            } else {
                self.stream_reset_retry = Some(DeferredStreamCleanupRetry::with_budget(
                    Instant::now(),
                    deferred_stream_cleanup_retry_budget(&self.pending),
                    error,
                ));
            }
        } else {
            self.stream_reset_retry = None;
            self.stream_reset_retry_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
        }

        (internal_invariant_error, first_cleanup_error)
    }

    async fn apply_acquired_cleanup(
        &mut self,
        endpoint: &mut QuicEndpoint,
    ) -> DeferredCleanupWorkerControl {
        if !self.owner_alive.get() {
            endpoint.abandon_connection(self.handle);
            self.deferred_abandons.borrow_mut().remove(&self.handle);
            finish_deferred_cleanup(&self.pending);
            return DeferredCleanupWorkerControl::Stop;
        }

        let (close, abandon_connection, stream_resets) = {
            let mut pending = self.pending.borrow_mut();
            (
                pending.close.take(),
                mem::take(&mut pending.abandon_connection),
                mem::take(&mut pending.stream_resets),
            )
        };

        if let Some((code, reason)) = close {
            if let Err(error) = endpoint
                .close_connection_with_timeout(
                    self.handle,
                    code,
                    &reason,
                    &Some(IOTimeout::Duration(ENDPOINT_SEND_DRIVE_SLICE)),
                )
                .await
            {
                // Endpoint close removes the managed handle on every failure.
                record_deferred_close_failure(&self.pending, error);
                self.durable_abandon_observed.set(true);
                self.deferred_abandons.borrow_mut().remove(&self.handle);
                return DeferredCleanupWorkerControl::Stop;
            }
        } else if abandon_connection {
            abandon_endpoint_connection_for_live_owner(
                endpoint,
                &self.deferred_abandons,
                self.handle,
                &self.durable_abandon_observed,
            );
        } else {
            // Cleanup after an already-reaped/terminal connection is vacuous;
            // manufacturing another stream error would hide the real terminal
            // cause.
            if self.endpoint_cleanup_is_vacuous(endpoint) {
                self.finish_vacuous_cleanup();
                return DeferredCleanupWorkerControl::Stop;
            }

            let (internal_invariant_error, first_cleanup_error) =
                self.apply_stream_resets(endpoint, stream_resets);
            let progress_error = match if self.stream_reset_retry.is_some() {
                endpoint
                    .drive_connection_with_timeout(
                        self.handle,
                        &Some(IOTimeout::Duration(ENDPOINT_SEND_DRIVE_SLICE)),
                    )
                    .await
                    .map(|_| ())
            } else {
                endpoint
                    .flush_connection_with_timeout(
                        self.handle,
                        &Some(IOTimeout::Duration(ENDPOINT_SEND_DRIVE_SLICE)),
                    )
                    .await
            } {
                Ok(()) => None,
                // Queued reset frames survive a bounded timeout for the next
                // slice. Retryable failures update only the diagnostic; the
                // nonrefreshing stream-cleanup deadline remains authoritative.
                Err(error) => classify_deferred_cleanup_progress_error(
                    self.stream_reset_retry.as_mut(),
                    error,
                ),
            };

            if let Some(error) = internal_invariant_error
                .or(progress_error)
                .or(first_cleanup_error)
            {
                record_deferred_terminal_cleanup_failure(&self.pending, error);
                abandon_endpoint_connection_for_live_owner(
                    endpoint,
                    &self.deferred_abandons,
                    self.handle,
                    &self.durable_abandon_observed,
                );
                return DeferredCleanupWorkerControl::Stop;
            }
        }

        if let Some(error) = self
            .stream_reset_retry
            .as_ref()
            .and_then(|retry| retry.expired_error(Instant::now()))
        {
            record_deferred_terminal_cleanup_failure(&self.pending, error);
            abandon_endpoint_connection_for_live_owner(
                endpoint,
                &self.deferred_abandons,
                self.handle,
                &self.durable_abandon_observed,
            );
            return DeferredCleanupWorkerControl::Stop;
        }

        DeferredCleanupWorkerControl::Continue
    }

    async fn backoff_after_endpoint_attempt(&mut self) -> DeferredCleanupWorkerControl {
        let Some(retry) = self.stream_reset_retry.as_ref() else {
            return DeferredCleanupWorkerControl::Continue;
        };

        // A capacity refusal already consumed one bounded endpoint drive slice.
        // Sleep for at least that slice so detached cleanup cannot dominate
        // endpoint ownership.
        let Some((delay, next_delay)) = retry.retry_delay(
            Instant::now(),
            self.stream_reset_retry_delay,
            ENDPOINT_SEND_DRIVE_SLICE,
        ) else {
            promote_deferred_terminal_cleanup_failure_to_abandon(
                &self.pending,
                retry.error.clone(),
            );
            return DeferredCleanupWorkerControl::Continue;
        };
        self.stream_reset_retry_delay = next_delay;
        if cooperative_sleep_interruptible(delay).await {
            DeferredCleanupWorkerControl::Continue
        } else {
            self.record_durable_abandon_and_finish();
            DeferredCleanupWorkerControl::Stop
        }
    }

    fn finish_if_idle(&self) -> bool {
        let pending = self.pending.borrow();
        let idle = pending.close.is_none()
            && !pending.abandon_connection
            && pending.stream_resets.is_empty();
        drop(pending);
        if idle {
            finish_deferred_cleanup(&self.pending);
        }
        idle
    }

    async fn run(mut self) {
        loop {
            let Some(deadline) = self.observe_owner_and_retry_state(Instant::now()) else {
                // An expired stream-reset retry was just promoted to terminal
                // connection abandonment. Yield once before observing the new
                // state so this defensive transition can never become an
                // await-free detached-worker retry loop.
                cooperative_yield().await;
                continue;
            };

            // Acquire through a local clone so the guard does not borrow the
            // worker while transition methods update its retry state.
            let endpoint_lock = self.endpoint.clone();
            let Some(mut endpoint) = endpoint_lock.acquire_before(deadline).await else {
                if self.handle_acquisition_timeout().await == DeferredCleanupWorkerControl::Continue
                {
                    continue;
                }
                return;
            };

            if self.apply_acquired_cleanup(&mut endpoint).await
                == DeferredCleanupWorkerControl::Stop
            {
                return;
            }
            drop(endpoint);

            if self.backoff_after_endpoint_attempt().await == DeferredCleanupWorkerControl::Stop {
                return;
            }
            if self.finish_if_idle() {
                return;
            }
        }
    }
}

impl Drop for H3ServerConnection {
    fn drop(&mut self) {
        self.cleanup_owner_alive.set(false);
        if self.durable_abandon_observed.get() {
            return;
        }
        // Drop cannot await the shared endpoint lock. Record owner loss in the
        // server-owned queue first, so the next endpoint acquisition must
        // remove the handle even if no detached worker can run or lock
        // contention outlives that worker's short budget.
        record_deferred_abandon(
            &self.deferred_abandons,
            self.handle,
            &self.durable_abandon_observed,
        );
    }
}

impl H3ServerConnection {
    fn new(
        endpoint: CooperativeFairLock<QuicEndpoint>,
        deferred_abandons: SharedDeferredAbandons,
        handle: ConnectionHandle,
    ) -> Self {
        Self {
            endpoint,
            deferred_abandons,
            durable_abandon_observed: Rc::new(Cell::new(false)),
            handle,
            encoder: QpackEncoder::new(),
            decoder: QpackDecoder::with_capacity(
                LOCAL_QPACK_MAX_TABLE_CAPACITY as usize,
                LOCAL_QPACK_BLOCKED_STREAMS as usize,
            ),
            peer_settings: None,
            peer_max_field_section_size: None,
            control_stream_opened: false,
            critical_stream_failed: false,
            local_control_stream_id: None,
            local_qpack_encoder_stream_id: None,
            local_qpack_decoder_stream_id: None,
            uni_stream_states: HashMap::new(),
            peer_control_stream_id: None,
            peer_qpack_encoder_stream_id: None,
            peer_qpack_decoder_stream_id: None,
            peer_max_push_id: None,
            peer_goaway_push_id: None,
            next_local_push_id: 0,
            outbound_push_streams: HashMap::new(),
            cancelled_outbound_push_streams: Vec::new(),
            request_methods: HashMap::new(),
            priorities: HashMap::new(),
            deferred_cleanup: Rc::new(RefCell::new(DeferredEndpointCleanup::default())),
            cleanup_owner_alive: Rc::new(Cell::new(true)),
            max_raw_request_body_size: None,
            request_read_timeout: super::DEFAULT_REQUEST_READ_TIMEOUT,
            operation_deadline: Rc::default(),
            max_request_framing_size: None,
        }
    }

    /// Set the maximum DATA bytes buffered for one inbound request body.
    /// An explicit setting also caps cumulative inbound DATA on future streaming exchanges and tunnels.
    ///
    /// The default is [`crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE`]. Aggregate
    /// DATA lengths are charged from frame headers before full payload
    /// arrival; an oversized request fails with
    /// [`HttpError::RawRequestBodyTooLarge`] and resets only that request
    /// stream, leaving the connection usable for further requests.
    pub fn set_max_raw_request_body_size(&mut self, max: usize) {
        self.max_raw_request_body_size = Some(max);
    }

    /// Set the time allowed to read an accepted request. For buffered requests
    /// this covers the body through FIN. For streaming exchanges it covers
    /// initial headers. This limit also bounds a separate wait for a missing
    /// byte zero before acceptance. Expiry cancels only the affected request.
    pub fn set_request_read_timeout(&mut self, timeout: Duration) {
        self.request_read_timeout = timeout;
    }

    /// Set the maximum retained framing cost for one inbound request stream.
    /// For streaming exchanges this bounds each retained HEADERS or PUSH_PROMISE including its wire header.
    ///
    /// Complete frame headers, non-DATA payloads, and retained decoded-frame
    /// metadata consume this budget independently of the raw request-body
    /// ceiling, so unknown frames and empty-DATA framing floods cannot grow
    /// the encoded accumulator or decoded frame vector without bound. When it
    /// is not set explicitly, the effective default is
    /// `max(`[`crate::MAX_H3_REQUEST_FRAMING_SIZE`]`, request-body ceiling / 8)`;
    /// an explicit setting always wins.
    pub fn set_max_request_framing_size(&mut self, max: usize) {
        self.max_request_framing_size = Some(max);
    }

    fn effective_request_framing_size(&self) -> usize {
        self.max_request_framing_size.unwrap_or_else(|| {
            crate::h3::derived_framing_default(
                self.max_raw_request_body_size
                    .unwrap_or(crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE),
                crate::h3::MAX_H3_REQUEST_FRAMING_SIZE,
            )
        })
    }

    pub(super) async fn terminalize_connection_result<T>(
        &mut self,
        result: Result<T, HttpError>,
    ) -> Result<T, HttpError> {
        if let Some((code, reason)) = result.as_ref().err().and_then(connection_close_for_error) {
            let lock_until = self
                .bounded_send_deadline(Instant::now() + ENDPOINT_SEND_DRIVE_SLICE)
                .at;
            if let Some(mut endpoint) = self.endpoint.acquire_before(lock_until).await {
                let abandoned = drain_deferred_abandons(
                    &mut endpoint,
                    &self.deferred_abandons,
                    Some(self.handle),
                );
                let full_slice_fits = self
                    .operation_deadline
                    .get()
                    .is_none_or(|budget| Instant::now() + ENDPOINT_SEND_DRIVE_SLICE <= budget.at);
                if !abandoned && !full_slice_fits {
                    // Preserve the caller's operation deadline. The cleanup worker
                    // gives the protocol close its own bounded send opportunity.
                    self.defer_connection_close(code, reason);
                } else if !abandoned
                    && endpoint
                        .close_connection_with_timeout(
                            self.handle,
                            code,
                            &reason,
                            &Some(IOTimeout::Duration(ENDPOINT_SEND_DRIVE_SLICE)),
                        )
                        .await
                        .is_err()
                {
                    // close_connection_with_timeout has already reaped the
                    // handle on failure. Publish the owner-local tombstone as
                    // part of the same transition so later calls cannot
                    // degrade into an unknown-handle error or retain H3 state.
                    abandon_endpoint_connection_for_live_owner(
                        &mut endpoint,
                        &self.deferred_abandons,
                        self.handle,
                        &self.durable_abandon_observed,
                    );
                }
            } else {
                self.defer_connection_close(code, reason);
            }
        }
        // The detached cleanup worker can publish its sticky terminal result
        // and remove the handle while this call is suspended on either the
        // endpoint lock or the bounded close drive. Recheck after the complete
        // wait sequence so the authoritative cleanup failure wins this call,
        // not merely the next owner operation.
        deferred_abandon_owner_result(
            &self.deferred_cleanup,
            &mut self.request_methods,
            &mut self.outbound_push_streams,
            &mut self.cancelled_outbound_push_streams,
            self.durable_abandon_observed.get(),
            result,
        )
    }

    pub(super) async fn surface_deferred_terminal_cleanup_failure(
        &mut self,
    ) -> Result<(), HttpError> {
        // A terminal-abandon worker that exhausts its own lock budget moves the
        // handle into the server-owned fallback map. Do not let the sticky
        // error prevent this owner from making one bounded drain attempt before
        // returning it. If contention persists, the durable record remains for
        // the next owner or listener acquisition.
        // End the immutable RefCell borrow before the branch can call
        // drain_deferred_abandons, which needs a mutable borrow of the map.
        let has_deferred_abandon = { self.deferred_abandons.borrow().contains_key(&self.handle) };
        if has_deferred_abandon {
            let deadline = self
                .bounded_send_deadline(Instant::now() + ENDPOINT_SEND_DRIVE_SLICE)
                .at;
            if let Some(mut endpoint) = self.endpoint.acquire_before(deadline).await {
                drain_deferred_abandons(&mut endpoint, &self.deferred_abandons, Some(self.handle));
            }
        }
        deferred_abandon_owner_result(
            &self.deferred_cleanup,
            &mut self.request_methods,
            &mut self.outbound_push_streams,
            &mut self.cancelled_outbound_push_streams,
            self.durable_abandon_observed.get(),
            Ok(()),
        )
    }

    async fn send_critical_stream_all(
        &mut self,
        stream_id: u64,
        data: &[u8],
        stream_label: &str,
    ) -> Result<(), HttpError> {
        if let Err(source) = self.send_stream_all(stream_id, data, false).await {
            self.critical_stream_failed = true;
            let error = h3_critical_stream_send_error(stream_label, source);
            return self.terminalize_connection_result(Err(error)).await;
        }
        Ok(())
    }

    fn defer_connection_close(&self, code: u64, reason: Vec<u8>) {
        self.schedule_deferred_cleanup(Some((code, reason)), Vec::new(), false);
    }

    fn schedule_deferred_cleanup(
        &self,
        close: Option<(u64, Vec<u8>)>,
        stream_resets: Vec<(u64, u64)>,
        abandon_connection: bool,
    ) {
        // One owner-local worker drains and merges all cleanup intent for this
        // connection. The initiating API already returns the original
        // protocol/transport error. A later terminal cleanup failure is kept
        // sticky in terminal_failure for every subsequent owner operation;
        // other cleanup remains best effort, and this cannot create an
        // unbounded detached-task or endpoint-lock wait backlog.
        let should_spawn = {
            let mut pending = self.deferred_cleanup.borrow_mut();
            if pending.terminal_failure.is_some() {
                return;
            }
            if pending.close.is_none() {
                pending.close = close;
            }
            pending.abandon_connection |= abandon_connection;
            for (stream_id, error_code) in stream_resets {
                pending.queue_stream_cleanup(stream_id, StreamCleanup::Reset(error_code));
            }
            if pending.scheduled {
                false
            } else {
                pending.scheduled = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let endpoint = self.endpoint.clone();
        let handle = self.handle;
        let pending = Rc::clone(&self.deferred_cleanup);
        let owner_alive = Rc::clone(&self.cleanup_owner_alive);
        let durable_abandon_observed = Rc::clone(&self.durable_abandon_observed);
        let deferred_abandons = Rc::clone(&self.deferred_abandons);
        // Every caller is executing inside an H3 server future on the owner
        // reactor. Keeping that invariant explicit matters because with_local
        // intentionally panics outside an installed reactor context.
        std::mem::drop(Reactor::with_local(|reactor| {
            reactor.spawn(
                DeferredCleanupWorker::new(
                    endpoint,
                    handle,
                    pending,
                    owner_alive,
                    durable_abandon_observed,
                    deferred_abandons,
                )
                .run(),
            )
        }));
    }

    fn send_timeout_error() -> HttpError {
        HttpError::Quic(QuicError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for HTTP/3 stream send credit",
        )))
    }

    fn remaining_send_time(deadline: Instant) -> Result<Duration, HttpError> {
        Self::remaining_send_time_at(deadline, Instant::now())
    }

    fn remaining_send_time_at(deadline: Instant, now: Instant) -> Result<Duration, HttpError> {
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            Err(Self::send_timeout_error())
        } else {
            Ok(remaining)
        }
    }

    /// Report a completed transport acceptance before consulting the deadline.
    ///
    /// The deadline prevents a subsequent mutation. It must not turn an
    /// already-committed complete buffer (and requested FIN) into a timeout.
    fn stream_send_completed_at(
        offset: usize,
        total_len: usize,
        deadline: Instant,
        now: Instant,
    ) -> Result<bool, HttpError> {
        if offset == total_len {
            Ok(true)
        } else {
            Self::remaining_send_time_at(deadline, now)?;
            Ok(false)
        }
    }

    fn classify_stream_send_drive_result(
        result: Result<(), HttpError>,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), HttpError> {
        match result {
            Ok(()) => Ok(()),
            Err(error) if error.is_retryable_quic_io_readiness() && now < deadline => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn defer_transport_cleanup(&self, stream_ids: Vec<u64>, abandon_connection: bool) {
        self.schedule_deferred_cleanup(
            None,
            stream_ids
                .into_iter()
                .map(|stream_id| (stream_id, error::H3_REQUEST_CANCELLED))
                .collect(),
            abandon_connection,
        );
    }

    pub(super) fn defer_stream_error_cleanup(&self, stream_id: u64, error_code: u64) {
        self.schedule_deferred_cleanup(None, vec![(stream_id, error_code)], false);
    }

    pub(super) fn forget_exchange_priority(&mut self, id: u64) {
        self.priorities.remove(&id);
    }

    pub(super) fn stop_unread_request_body(&self, id: u64) {
        if self.deferred_cleanup.borrow().terminal_failure.is_some() {
            return;
        }
        self.deferred_cleanup
            .borrow_mut()
            .queue_stream_cleanup(id, StreamCleanup::StopRequestBody);
        self.schedule_deferred_cleanup(None, Vec::new(), false);
    }

    fn enter_deadline(&self, deadline: OwnerDeadline) -> DeadlineScope {
        let scope = DeadlineScope {
            previous: self.operation_deadline.get(),
            active: self.operation_deadline.clone(),
        };
        scope.set(deadline);
        scope
    }

    pub(super) fn request_header_timeout(&self) -> Duration {
        self.request_read_timeout
    }

    pub(super) fn request_deadline(&self, id: u64, started: Instant) -> Option<DeadlineScope> {
        started.checked_add(self.request_read_timeout).map(|at| {
            self.enter_deadline(OwnerDeadline {
                at,
                request: Some(id),
            })
        })
    }

    fn bounded_send_deadline(&self, at: Instant) -> OwnerDeadline {
        self.operation_deadline
            .get()
            .filter(|d| d.at <= at)
            .unwrap_or(OwnerDeadline { at, request: None })
    }

    fn endpoint_parts(&mut self) -> (&CooperativeFairLock<QuicEndpoint>, EndpointOwner<'_>) {
        (
            &self.endpoint,
            EndpointOwner {
                handle: self.handle,
                abandons: &self.deferred_abandons,
                observed: &self.durable_abandon_observed,
                cleanup: &self.deferred_cleanup,
                methods: &mut self.request_methods,
                pushes: &mut self.outbound_push_streams,
                cancelled: &mut self.cancelled_outbound_push_streams,
            },
        )
    }

    async fn acquire_endpoint(&mut self) -> Result<LockResult<'_, QuicEndpoint>, HttpError> {
        let deadline = self.operation_deadline.get();
        let (lock, owner) = self.endpoint_parts();
        owner.acquire(lock, deadline).await
    }

    async fn acquire_endpoint_until(
        &mut self,
        at: Instant,
    ) -> Result<(LockResult<'_, QuicEndpoint>, Duration), HttpError> {
        let deadline = self.bounded_send_deadline(at);
        let (lock, owner) = self.endpoint_parts();
        let guard = owner.acquire(lock, Some(deadline)).await?;
        Ok((guard, deadline.remaining()?))
    }

    pub(super) async fn flush_endpoint_connection(&mut self) -> Result<(), HttpError> {
        let deadline = self
            .bounded_send_deadline(Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT)
            .at;
        let handle = self.handle;
        loop {
            let result = {
                let (mut endpoint, remaining) = self.acquire_endpoint_until(deadline).await?;
                endpoint
                    .flush_connection_with_timeout(
                        handle,
                        &Some(IOTimeout::Duration(
                            remaining.min(ENDPOINT_SEND_DRIVE_SLICE),
                        )),
                    )
                    .await
                    .map_err(HttpError::Quic)
            };
            // A detached cleanup worker can publish its authoritative terminal
            // failure while this owner holds the endpoint lock and awaits the
            // targeted flush. Recheck after the guard drops so even transport
            // success cannot hide terminal cleanup or retain H3 bookkeeping.
            let result = deferred_abandon_owner_result(
                &self.deferred_cleanup,
                &mut self.request_methods,
                &mut self.outbound_push_streams,
                &mut self.cancelled_outbound_push_streams,
                self.durable_abandon_observed.get(),
                result,
            );
            match result {
                Ok(()) => {
                    // A successful flush has already committed the requested
                    // transport work. Let that success win even when the
                    // deadline elapsed inside the awaited operation; the
                    // deadline guards the next mutation, not completed work.
                    return Ok(());
                }
                Err(error)
                    if error.is_retryable_quic_io_readiness() && Instant::now() < deadline =>
                {
                    wait_for_endpoint_retry(
                        Self::remaining_send_time(deadline)?.min(ENDPOINT_ZERO_PROGRESS_DELAY),
                    )
                    .await?;
                }
                Err(error) => {
                    return self.terminalize_connection_result(Err(error)).await;
                }
            }
        }
    }

    async fn open_control_stream(&mut self) -> Result<(), HttpError> {
        if self.critical_stream_failed {
            return Err(HttpError::LocalPolicy(
                "HTTP/3 local critical stream previously failed".into(),
            ));
        }
        if self.control_stream_opened {
            return Ok(());
        }

        let handle = self.handle;
        let result = async {
            let (control_stream_id, encoder_stream_id, decoder_stream_id) = {
                let mut endpoint = self.acquire_endpoint().await?;
                (
                    endpoint.open_uni_stream(handle).map_err(HttpError::Quic)?,
                    endpoint.open_uni_stream(handle).map_err(HttpError::Quic)?,
                    endpoint.open_uni_stream(handle).map_err(HttpError::Quic)?,
                )
            };

            let mut control_buf = Vec::new();
            encode_varint(CONTROL_STREAM_TYPE, &mut control_buf).map_err(HttpError::Quic)?;
            H3Frame::Settings(local_settings()).encode(&mut control_buf)?;
            self.send_stream_all(control_stream_id, &control_buf, false)
                .await?;

            let mut encoder_buf = Vec::new();
            encode_varint(QPACK_ENCODER_STREAM_TYPE, &mut encoder_buf).map_err(HttpError::Quic)?;
            self.send_stream_all(encoder_stream_id, &encoder_buf, false)
                .await?;

            let mut decoder_buf = Vec::new();
            encode_varint(QPACK_DECODER_STREAM_TYPE, &mut decoder_buf).map_err(HttpError::Quic)?;
            self.send_stream_all(decoder_stream_id, &decoder_buf, false)
                .await?;

            self.flush_endpoint_connection().await?;
            Ok((control_stream_id, encoder_stream_id, decoder_stream_id))
        }
        .await;

        match result {
            Ok((control_stream_id, encoder_stream_id, decoder_stream_id)) => {
                self.control_stream_opened = true;
                self.local_control_stream_id = Some(control_stream_id);
                self.local_qpack_encoder_stream_id = Some(encoder_stream_id);
                self.local_qpack_decoder_stream_id = Some(decoder_stream_id);
                Ok(())
            }
            Err(error) => {
                self.critical_stream_failed = true;
                self.defer_transport_cleanup(Vec::new(), true);
                Err(error)
            }
        }
    }

    /// Send one complete HTTP/3 buffer without holding the shared endpoint
    /// lock across an unbounded flow-control wait.
    pub(super) async fn send_stream_all(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), HttpError> {
        self.send_stream_all_counted(stream_id, data, fin, &mut 0)
            .await
    }

    // Publish accepted bytes synchronously, before the next lock or I/O wait.
    // A response owner can then distinguish a partial message from an
    // accepted FIN even when its future is dropped at the next suspension.
    async fn send_stream_all_counted(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
        accepted: &mut usize,
    ) -> Result<(), HttpError> {
        let budget = self.bounded_send_deadline(Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT);
        let _scope = self.enter_deadline(budget);
        let deadline = budget.at;
        let handle = self.handle;
        let mut zero_progress_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
        loop {
            let written = {
                let (mut endpoint, _) = self.acquire_endpoint_until(deadline).await?;
                endpoint
                    .stream_send(handle, stream_id, &data[*accepted..], fin)
                    .map_err(HttpError::Quic)?
            };
            *accepted += written;
            if Self::stream_send_completed_at(*accepted, data.len(), deadline, Instant::now())? {
                // The transport accepted the entire remaining buffer (and FIN
                // when requested). Do not reinterpret that committed success
                // as a timeout merely because the synchronous call crossed
                // the deadline boundary.
                return Ok(());
            }

            // The peer may need control-stream credit to finish a priority
            // update before it starts reading this response. Process it
            // outside the send lock, before flushing the returned credit.
            if stream_id & 2 == 0 || fin {
                let result = self.read_peer_control().await;
                self.terminalize_connection_result(result).await?;
            }
            let flush_result = {
                let (mut endpoint, remaining) = self.acquire_endpoint_until(deadline).await?;
                endpoint
                    .flush_connection_with_timeout(
                        handle,
                        &Some(IOTimeout::Duration(
                            remaining.min(ENDPOINT_SEND_DRIVE_SLICE),
                        )),
                    )
                    .await
                    .map_err(HttpError::Quic)
            };
            if let Err(error) =
                Self::classify_stream_send_drive_result(flush_result, deadline, Instant::now())
            {
                return self.terminalize_connection_result(Err(error)).await;
            }

            let drive_result = {
                let (mut endpoint, remaining) = self.acquire_endpoint_until(deadline).await?;
                endpoint
                    .drive_connection_with_timeout_progress(
                        handle,
                        &Some(IOTimeout::Duration(
                            remaining.min(ENDPOINT_SEND_DRIVE_SLICE),
                        )),
                    )
                    .await
                    .map_err(HttpError::Quic)
            };
            let received_on_connection = matches!(drive_result, Ok(true));
            if let Err(error) = Self::classify_stream_send_drive_result(
                drive_result.map(|_| ()),
                deadline,
                Instant::now(),
            ) {
                return self.terminalize_connection_result(Err(error)).await;
            }
            Self::remaining_send_time(deadline)?;
            // A credit update may be behind many packets from this peer.
            // Unrelated endpoint traffic must not reset the idle backoff.
            if written == 0 && !received_on_connection {
                wait_for_endpoint_retry(
                    Self::remaining_send_time(deadline)?.min(zero_progress_delay),
                )
                .await?;
                zero_progress_delay = zero_progress_delay
                    .saturating_mul(2)
                    .min(MAX_ENDPOINT_ZERO_PROGRESS_DELAY);
            } else {
                zero_progress_delay = ENDPOINT_ZERO_PROGRESS_DELAY;
            }
        }
    }

    /// Borrow this connection for multiple independent streaming requests.
    /// See [`super::exchange::H3Driver::try_accept`] for request dispatch.
    pub fn multiplex(&mut self) -> super::exchange::H3Driver<'_> {
        super::exchange::H3Driver::server(self)
    }

    pub(super) async fn next_streaming_request(
        &mut self,
        assigned: impl Fn(u64) -> bool,
    ) -> Result<Option<super::exchange::H3Exchange<'_>>, HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        self.open_control_stream().await?;
        self.poll_control().await?;
        let id = self.first_unassigned_request(assigned).await?;
        let Some(id) = id else { return Ok(None) };
        self.priorities.remove(&id);
        let limits = (
            self.max_raw_request_body_size,
            self.effective_request_framing_size(),
        );
        Ok(Some(super::exchange::H3Exchange::server(self, id, limits)))
    }

    /// Accept streaming request headers before FIN. The returned exchange owns
    /// both halves of this stream and borrows this connection until dropped.
    /// A long-lived tunnel delays the acceptance and service of sibling requests.
    /// Use [`Self::multiplex`] to serve independent requests alongside a tunnel.
    /// The request-read timeout bounds initial header assembly. After headers
    /// are accepted, callers control the streaming body lifetime.
    pub async fn accept_exchange(
        &mut self,
    ) -> Result<(H3HeaderFields, super::exchange::H3Exchange<'_>), HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        self.open_control_stream().await?;
        let id = loop {
            self.poll_control().await?;
            if let Some(id) = self.accept_incoming_bidi().await? {
                break id;
            }
            self.poll().await?;
        };
        self.priorities.remove(&id);
        let limits = (
            self.max_raw_request_body_size,
            self.effective_request_framing_size(),
        );
        let mut stream = super::exchange::H3Exchange::server(self, id, limits);
        match stream.recv().await? {
            Some(super::exchange::H3Event::Headers(fields)) => Ok((fields, stream)),
            _ => Err(h3_message_error("missing initial request headers")),
        }
    }

    pub(super) fn exchange_response_headers(
        &mut self,
        id: u64,
        headers: &H3HeaderFields,
    ) -> Result<Vec<u8>, HttpError> {
        validate_outbound_field_section_size(headers, self.peer_max_field_section_size)?;
        let mut wire = Vec::new();
        H3Frame::Headers(self.encoder.encode_header_block_bytes(id, headers)?).encode(&mut wire)?;
        Ok(wire)
    }

    pub(super) async fn flush_finished_stream(&mut self, id: u64) -> Result<(), HttpError> {
        let _budget = self.enter_deadline(OwnerDeadline {
            at: Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT,
            request: None,
        });
        self.flush_endpoint_connection().await?;
        self.drain_queued_streams(|queued| queued == id).await?;
        self.poll_control().await
    }

    // A successful flush can still leave STREAM frames behind the congestion
    // window. Keep the caller's deadline across lock waits, feedback and retries.
    async fn drain_queued_streams(&mut self, owns: impl Fn(u64) -> bool) -> Result<(), HttpError> {
        let handle = self.handle;
        loop {
            {
                let endpoint = self.acquire_endpoint().await?;
                // A connection close also empties the queue. Check both
                // observations under the same lock, including on retries.
                if endpoint.connection_state(handle)? != ConnectionState::Connected {
                    return Err(HttpError::ConnectionClosed);
                }
                if !endpoint.queued_stream_ids(handle)?.any(&owns) {
                    return Ok(());
                }
            }
            self.poll().await?;
            self.flush_endpoint_connection().await?;
        }
    }

    pub(super) async fn exchange_send_stopped(&mut self, id: u64) -> Result<bool, HttpError> {
        let handle = self.handle;
        let (endpoint, _) = self
            .acquire_endpoint_until(Instant::now() + DEFAULT_STREAM_SEND_TIMEOUT)
            .await?;
        Ok(
            endpoint.connection_state(handle)? == starfish_quic::ConnectionState::Connected
                && endpoint.stream_send_closed(handle, id)?,
        )
    }

    pub(super) async fn exchange_send_prefix(
        &mut self,
        id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<usize, HttpError> {
        let handle = self.handle;
        Ok(self
            .acquire_endpoint()
            .await?
            .stream_send(handle, id, data, fin)?)
    }

    pub(super) async fn exchange_read_once(
        &mut self,
        id: u64,
        started: Option<Instant>,
        buf: &mut [u8],
    ) -> Result<(usize, bool), HttpError> {
        let handle = self.handle;
        let _header_budget = started.and_then(|start| self.request_deadline(id, start));
        let mut endpoint = self.acquire_endpoint().await?;
        let result = endpoint
            .stream_recv(handle, id, buf)
            .map_err(|e| message_stream_receive_error(MessageRole::Request, id, e))?;
        if result != (0, false) {
            return Ok(result);
        }
        ensure_message_stream_receive_active(MessageRole::Request, id, || {
            endpoint
                .is_stream_receive_active(handle, id)
                .map_err(HttpError::Quic)
        })?;
        Ok(result)
    }

    /// Accept the next request on this connection.
    ///
    /// Returns the stream ID and parsed request. The `Option` is reserved for a
    /// future graceful-drain result; the current transport reports connection
    /// closure as an error and therefore does not return `Ok(None)`. A peer
    /// reset or malformed request stream is reported as a stream-scoped error
    /// without closing the HTTP/3 connection; callers may continue with
    /// another `recv_request` after handling that error. Errors carrying an
    /// HTTP/3 connection-close code are terminal. A bodyless buffered CONNECT
    /// is returned only after request FIN. Use [`Self::accept_exchange`] to
    /// accept or reject a CONNECT while the peer keeps its send half open.
    /// Dropping a pending read after selection cancels that request. A later
    /// buffered or multiplexed accept skips it even while cleanup is pending.
    pub async fn recv_request(
        &mut self,
    ) -> Result<Option<(u64, http::Request<Vec<u8>>)>, HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        let stream_id = loop {
            self.poll_control().await?;
            if let Some(id) = self.accept_incoming_bidi().await? {
                break id;
            }

            self.poll().await?;
            if let Some(id) = self.accept_incoming_bidi().await? {
                break id;
            }
        };

        if let Err(error) = ensure_request_method_capacity(&self.request_methods, stream_id) {
            self.priorities.remove(&stream_id);
            self.defer_transport_cleanup(vec![stream_id], false);
            return Err(error);
        }

        let read = {
            let mut attempt = BufferedRequestRead {
                conn: self,
                id: stream_id,
                cancel_on_drop: true,
            };
            let result = attempt.conn.read_request(stream_id).await;
            // Explicit errors below retain their specific reset code.
            attempt.cancel_on_drop = false;
            result
        };
        let result = read.and_then(|(headers, body)| {
            let request = request_from_h3_parts(headers, body)?;
            track_request_method(
                &mut self.request_methods,
                stream_id,
                request.method().clone(),
            )?;
            Ok(request)
        });
        match result {
            Ok(request) => {
                if !self.priorities.contains_key(&stream_id) {
                    self.record_request_priority(stream_id, request.headers());
                }
                Ok(Some((stream_id, request)))
            }
            Err(error) => {
                self.priorities.remove(&stream_id);
                self.defer_stream_error_cleanup(
                    stream_id,
                    request_stream_reset_code_for_error(&error),
                );
                self.terminalize_connection_result(Err(error)).await
            }
        }
    }

    /// Send the final response on a request stream.
    ///
    /// Informational statuses and DATA forbidden by the request method or
    /// response status are rejected during validation and leave the request available.
    /// Dropping the future before QUIC accepts any response bytes also permits retry.
    /// An explicit transport error during the write attempt retires the request
    /// even at zero bytes. Dropping a partial response resets the stream.
    /// Once QUIC accepts FIN, the response is final. Success waits for this
    /// stream's queued DATA and FIN to leave the send queue. ACKs may follow.
    /// A peer STOP_SENDING after FIN acceptance ends this wait successfully
    /// because QUIC cancels the remaining transmission.
    pub async fn send_response(
        &mut self,
        stream_id: u64,
        response: http::Response<Vec<u8>>,
    ) -> Result<(), HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        self.open_control_stream().await?;
        self.poll_control().await?;

        let buf = self.response_wire(stream_id, &response)?;
        self.send_response_wire(stream_id, &buf, Instant::now())
            .await
    }

    async fn send_response_wire(
        &mut self,
        stream_id: u64,
        buf: &[u8],
        started: Instant,
    ) -> Result<(), HttpError> {
        // Both the counted write and the post-FIN drain inherit this limit.
        let _budget = self.enter_deadline(OwnerDeadline {
            at: started + DEFAULT_STREAM_SEND_TIMEOUT,
            request: None,
        });
        {
            let mut attempt = BufferedResponseSend {
                conn: self,
                id: stream_id,
                accepted: 0,
                wire_len: buf.len(),
            };
            let result = async {
                attempt.conn.flush_qpack_stream_data().await?;
                attempt
                    .conn
                    .send_stream_all_counted(stream_id, buf, true, &mut attempt.accepted)
                    .await
            }
            .await;
            if let Err(error) = result {
                // An explicit transport failure also terminates a zero-byte attempt.
                if attempt.accepted == 0 {
                    attempt.conn.finish_failed_request(stream_id);
                }
                return Err(error);
            }
        }
        self.flush_finished_stream(stream_id).await
    }

    fn response_wire(
        &mut self,
        stream_id: u64,
        response: &http::Response<Vec<u8>>,
    ) -> Result<Vec<u8>, HttpError> {
        let headers = response_into_h3_headers(response)?;
        let request_method = self
            .request_methods
            .get(&stream_id)
            .cloned()
            .ok_or_else(|| {
                h3_message_error(format!(
                    "unknown, completed, or abandoned request stream {stream_id}"
                ))
            })?;
        validate_outbound_response(
            &headers,
            response.status(),
            Some(request_method.as_str()),
            response.body().len(),
        )?;

        validate_outbound_field_section_size(&headers, self.peer_max_field_section_size)?;

        let mut buf = Vec::new();
        let header_block = self
            .encoder
            .encode_header_block_bytes(stream_id, &headers)?;
        H3Frame::Headers(header_block).encode(&mut buf)?;
        if !response.body().is_empty() {
            H3Frame::Data(response.body().clone()).encode(&mut buf)?;
        }

        Ok(buf)
    }

    /// Send a server push promise plus final pushed response for a parent request stream.
    ///
    /// The promised request must be a content-free GET or HEAD whose parent
    /// still awaits a final response. Informational statuses and forbidden DATA
    /// are rejected before the promise is emitted. Once the complete promise
    /// is queued, a later pushed-stream failure resets only that push rather
    /// than cancelling the parent exchange.
    ///
    /// Cancelling an unfinished push resets the push stream. Only a partial
    /// promise also resets the parent. Cancellation after push FIN acceptance
    /// leaves both streams queued for the next connection drive.
    pub async fn send_push(
        &mut self,
        parent_stream_id: u64,
        request: http::Request<Vec<u8>>,
        response: http::Response<Vec<u8>>,
    ) -> Result<u64, HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        self.open_control_stream().await?;
        self.poll_control().await?;
        ensure_push_parent_active(&self.request_methods, parent_stream_id)?;

        if !request.body().is_empty() {
            return Err(h3_message_error(
                "PUSH_PROMISE request must not contain request content",
            ));
        }

        if !push_id_within_limit(self.next_local_push_id, self.peer_max_push_id) {
            return Err(HttpError::LocalPolicy(
                "peer did not permit another server push".into(),
            ));
        }
        if !push_id_before_goaway(self.next_local_push_id, self.peer_goaway_push_id) {
            return Err(HttpError::ConnectionClosed);
        }
        let handle = self.handle;
        let active_push_streams: Vec<(u64, u64)> = self
            .outbound_push_streams
            .iter()
            .map(|(&push_id, &stream_id)| (push_id, stream_id))
            .collect();
        let inactive = {
            let endpoint = self.acquire_endpoint().await?;
            let mut inactive = Vec::new();
            for (push_id, stream_id) in active_push_streams {
                if !endpoint
                    .is_stream_active(handle, stream_id)
                    .map_err(HttpError::Quic)?
                {
                    inactive.push(push_id);
                }
            }
            inactive
        };
        for push_id in inactive {
            self.outbound_push_streams.remove(&push_id);
        }
        ensure_outbound_push_capacity(self.outbound_push_streams.len())?;
        let push_id = self.next_local_push_id;

        let request_headers = request_into_h3_headers(&request)?;
        validate_push_request_headers(&request_headers)?;

        let response_headers = response_into_h3_headers(&response)?;
        validate_outbound_response(
            &response_headers,
            response.status(),
            Some(request.method().as_str()),
            response.body().len(),
        )?;

        validate_outbound_field_section_size(&request_headers, self.peer_max_field_section_size)?;
        validate_outbound_field_section_size(&response_headers, self.peer_max_field_section_size)?;

        let mut promise_buf = Vec::new();
        let request_block = self
            .encoder
            .encode_header_block_bytes(parent_stream_id, &request_headers)?;
        H3Frame::PushPromise {
            push_id,
            headers: request_block,
        }
        .encode(&mut promise_buf)?;

        let push_stream_id = {
            let mut endpoint = self.acquire_endpoint().await?;
            endpoint.open_uni_stream(handle).map_err(HttpError::Quic)?
        };
        let mut push_buf = Vec::new();
        let build_result = (|| -> Result<(), HttpError> {
            encode_varint(PUSH_STREAM_TYPE, &mut push_buf).map_err(HttpError::Quic)?;
            encode_varint(push_id, &mut push_buf).map_err(HttpError::Quic)?;
            let response_block = self
                .encoder
                .encode_header_block_bytes(push_stream_id, &response_headers)?;
            H3Frame::Headers(response_block).encode(&mut push_buf)?;
            if !response.body().is_empty() {
                H3Frame::Data(response.body().clone()).encode(&mut push_buf)?;
            }
            Ok(())
        })();
        if let Err(build_error) = build_result {
            self.defer_transport_cleanup(vec![push_stream_id], false);
            return Err(build_error);
        }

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
                .send_stream_all_counted(parent_stream_id, &promise_buf, false, &mut send.accepted)
                .await?;
            send.conn
                .send_stream_all(push_stream_id, &push_buf, true)
                .await
        }
        .await;
        send.finish(result)?;
        if let Err(error) = async {
            self.flush_endpoint_connection().await?;
            self.poll_control().await
        }
        .await
        {
            self.finish_failed_push(push_id, push_stream_id, None);
            return Err(error);
        }
        Ok(push_id)
    }

    /// Cancel an unanswered request stream and release its method state even
    /// when the endpoint has already retired the transport stream.
    pub async fn abandon_request(&mut self, stream_id: u64) -> Result<bool, HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        self.priorities.remove(&stream_id);
        if self.request_methods.remove(&stream_id).is_none() {
            return Ok(false);
        }
        self.defer_transport_cleanup(vec![stream_id], false);
        Ok(true)
    }

    fn finish_failed_request(&mut self, stream_id: u64) {
        self.priorities.remove(&stream_id);
        if self.request_methods.remove(&stream_id).is_none() {
            return;
        }
        self.defer_transport_cleanup(vec![stream_id], false);
    }

    fn finish_failed_push(
        &mut self,
        push_id: u64,
        push_stream_id: u64,
        partial_parent: Option<u64>,
    ) -> Option<HttpError> {
        self.outbound_push_streams.remove(&push_id);
        let mut cleanup_streams = vec![push_stream_id];
        if let Some(parent_stream_id) = partial_parent {
            self.request_methods.remove(&parent_stream_id);
            self.priorities.remove(&parent_stream_id);
            cleanup_streams.push(parent_stream_id);
        }
        self.defer_transport_cleanup(cleanup_streams, false);
        None
    }

    /// Drive the underlying QUIC/H3 connection.
    ///
    /// Expiry of this method's bounded UDP-drive slice is ordinary zero
    /// progress. Other errors are returned to the owner, including non-readiness
    /// host-I/O errors for which QUIC may retain the connection under its
    /// finite endpoint retry budget; callers decide whether to retry the
    /// current HTTP/3 operation.
    pub async fn poll(&mut self) -> Result<(), HttpError> {
        self.surface_deferred_terminal_cleanup_failure().await?;
        let handle = self.handle;
        let deadline = self.operation_deadline.get();
        let drive_result = {
            let mut endpoint = self.acquire_endpoint().await?;
            let slice = deadline
                .map(OwnerDeadline::remaining)
                .transpose()?
                .unwrap_or(ENDPOINT_SEND_DRIVE_SLICE)
                .min(ENDPOINT_SEND_DRIVE_SLICE);
            classify_owner_poll_drive_result(
                endpoint
                    .drive_connection_with_timeout(handle, &Some(IOTimeout::Duration(slice)))
                    .await,
            )
        };
        self.terminalize_connection_result(drive_result).await?;
        self.poll_control().await
    }

    async fn accept_incoming_bidi(&mut self) -> Result<Option<u64>, HttpError> {
        self.first_unassigned_request(|_| false).await
    }

    async fn first_unassigned_request(
        &mut self,
        assigned: impl Fn(u64) -> bool,
    ) -> Result<Option<u64>, HttpError> {
        let handle = self.handle;
        let lock = self.endpoint.clone();
        let deadline = self.operation_deadline.get();
        let endpoint = self.endpoint_parts().1.acquire(&lock, deadline).await?;
        // A sibling can drive the shared endpoint between the control sweep
        // and this acquisition. Classify newly readable requests under the
        // same guard used for selection, before allocating a driver slot.
        let expired = super::expired_request_gaps(
            endpoint
                .incoming_stream_gaps(handle)?
                .filter(|(id, _)| id & 2 == 0),
            self.request_read_timeout,
        )?;
        self.defer_expired_requests(expired);
        let pending = self.deferred_cleanup.borrow();
        // Exclude pending resets before choosing the oldest eligible stream
        // by ID. Buffered bytes awaiting cleanup cannot starve later requests.
        let ids = endpoint.incoming_bidi_stream_ids(handle)?;
        Ok(ids
            .filter(|id| !assigned(*id) && !pending.stream_resets.contains_key(id))
            .min())
    }

    async fn read_request(
        &mut self,
        stream_id: u64,
    ) -> Result<(H3HeaderFields, Vec<u8>), HttpError> {
        let budget = self.request_deadline(stream_id, Instant::now());
        self.poll_control().await?;

        let handle = self.handle;
        let accumulated = MessageStreamLengthTracker::new(
            MessageRole::Request,
            self.max_raw_request_body_size
                .unwrap_or(crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE),
            self.effective_request_framing_size(),
        )
        .read_to_fin(async |buf| {
            let mut endpoint = self.acquire_endpoint().await?;
            let (n, fin) = endpoint
                .stream_recv(handle, stream_id, buf)
                .map_err(|error| {
                    message_stream_receive_error(MessageRole::Request, stream_id, error)
                })?;
            if n == 0 && !fin {
                ensure_message_stream_receive_active(MessageRole::Request, stream_id, || {
                    endpoint
                        .is_stream_receive_active(handle, stream_id)
                        .map_err(HttpError::Quic)
                })?;
                drop(endpoint);
                self.poll().await?;
            }
            Ok((n, fin))
        })
        .await?;
        drop(budget); // The buffered request reached FIN.

        let mut headers = Vec::new();
        let mut body = Vec::new();
        let mut saw_initial_headers = false;
        let mut saw_trailers = false;

        for frame in decode_all_frames_at_eof(&accumulated)? {
            match frame {
                H3Frame::Headers(block) => {
                    if !saw_initial_headers {
                        headers = self.decode_header_block_wait(stream_id, &block).await?;
                        saw_initial_headers = true;
                    } else if !saw_trailers {
                        let trailers = self.decode_header_block_wait(stream_id, &block).await?;
                        validate_request_trailers(&trailers)?;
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
                H3Frame::PushPromise { .. } => {
                    return Err(h3_connection_frame_unexpected(
                        "PUSH_PROMISE on request stream",
                    ));
                }
                H3Frame::Unknown { .. } => {}
            }
        }

        ensure_initial_headers_seen(saw_initial_headers, "request")?;
        validate_request_headers(&headers)?;
        validate_request_body_semantics(&headers, body.len())?;
        Ok((headers, body))
    }

    async fn poll_control(&mut self) -> Result<(), HttpError> {
        let result = self.poll_control_inner().await;
        self.terminalize_connection_result(result).await
    }

    fn defer_expired_requests(&mut self, expired: Vec<u64>) {
        if expired.is_empty() {
            return;
        }
        for id in &expired {
            self.priorities.remove(id);
        }
        // No method slot or driver token yet. Use the same retryable cleanup
        // worker as rejected incoming requests.
        self.defer_transport_cleanup(expired, false);
    }

    async fn poll_control_inner(&mut self) -> Result<(), HttpError> {
        self.read_peer_control().await?;
        self.flush_qpack_stream_data().await
    }

    // Short writes can return control credit without recursively starting
    // another whole-buffer write on a local critical stream.
    async fn read_peer_control(&mut self) -> Result<(), HttpError> {
        let mut recv_buf = vec![0u8; 4096];
        let mut pending_streams: HashSet<u64> = self.uni_stream_states.keys().copied().collect();
        let handle = self.handle;
        let timeout = self.request_read_timeout;
        let expired = {
            let endpoint = self.acquire_endpoint().await?;
            pending_streams.extend(endpoint.incoming_uni_stream_ids(handle));
            let gaps = endpoint.incoming_stream_gaps(handle)?;
            super::expired_request_gaps(gaps, timeout)?
        };
        self.defer_expired_requests(expired);

        let endpoint_lock = self.endpoint.clone();
        for stream_id in pending_streams {
            let critical_stream_label = self
                .is_peer_critical_stream(stream_id)
                .then(|| self.critical_stream_label(stream_id));
            let mut peer_reset_noncritical_stream = false;
            let stream_finished = loop {
                // Retain this endpoint guard through synchronous control-frame processing:
                // each priority update observes the same stream state as the bytes just read.
                // No suspension occurs between removing a stream state and saving its suffix.
                let deadline = self.operation_deadline.get();
                let mut endpoint = self
                    .endpoint_parts()
                    .1
                    .acquire(&endpoint_lock, deadline)
                    .await?;
                let advertised_limit = endpoint.advertised_remote_bidi_stream_limit(handle)?;
                let (n, fin) = match endpoint.stream_recv(handle, stream_id, &mut recv_buf) {
                    Ok(result) => result,
                    Err(error) => {
                        map_peer_uni_stream_recv_error(error, critical_stream_label)?;
                        self.uni_stream_states.remove(&stream_id);
                        peer_reset_noncritical_stream = true;
                        break true;
                    }
                };
                let mut state = self
                    .uni_stream_states
                    .remove(&stream_id)
                    .unwrap_or_default();
                state.ingest(&recv_buf[..n], fin)?;
                self.process_uni_stream(stream_id, &mut state, fin, advertised_limit, |id| {
                    endpoint.stream_send_closed(handle, id)
                })?;
                if !fin {
                    self.uni_stream_states.insert(stream_id, state);
                }
                if fin || n == 0 {
                    break fin;
                }
            };

            if peer_reset_noncritical_stream {
                // Unknown peer streams can be reset before their type header;
                // discard any partial state without affecting other requests.
                continue;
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
        }

        if !self.cancelled_outbound_push_streams.is_empty() {
            let mut first_error = None;
            let mut internal_invariant_error = None;
            {
                let deadline = self.operation_deadline.get();
                let mut endpoint = self
                    .endpoint_parts()
                    .1
                    .acquire(&endpoint_lock, deadline)
                    .await?;
                for stream_id in mem::take(&mut self.cancelled_outbound_push_streams) {
                    let previous_state = match endpoint.connection_state(handle) {
                        Ok(state) => state,
                        Err(error) => {
                            // An absent handle makes every queued per-stream
                            // reset moot: no connection remains to consume it.
                            // Preserve the handle error for this batch, but do
                            // not requeue transport work that cannot be sent.
                            first_error.get_or_insert(error);
                            continue;
                        }
                    };
                    if let Err(error) =
                        endpoint.cancel_stream(handle, stream_id, error::H3_REQUEST_CANCELLED)
                    {
                        if quic_cleanup_terminalized_transport(previous_state, &error) {
                            internal_invariant_error.get_or_insert(error);
                        } else {
                            first_error.get_or_insert(error);
                        }
                    }
                }
            }
            if internal_invariant_error.is_some() {
                release_terminal_http3_bookkeeping(
                    &mut self.request_methods,
                    &mut self.outbound_push_streams,
                    true,
                );
            }
            // Process every queued stream. Once an invariant failure has
            // already terminalized QUIC, queued per-stream reset work is moot
            // and a long targeted flush can only delay the authoritative
            // failure. Otherwise, preserve a flush failure before a per-stream
            // error because it proves queued reset work did not leave the host.
            let flush_result = if internal_invariant_error.is_some() {
                Ok(())
            } else {
                self.flush_endpoint_connection().await
            };
            select_cancelled_push_cleanup_result(
                internal_invariant_error,
                first_error,
                flush_result,
            )?;
        }

        Ok(())
    }

    fn process_uni_stream(
        &mut self,
        stream_id: u64,
        state: &mut UniStreamState,
        fin: bool,
        advertised_limit: u64,
        send_closed: impl Fn(u64) -> Result<bool, QuicError>,
    ) -> Result<(), HttpError> {
        match state.stream_type() {
            Some(CONTROL_STREAM_TYPE) => {
                register_peer_uni_stream(&mut self.peer_control_stream_id, stream_id, "control")?;
                for frame in state.ingest_control_frames(fin)? {
                    self.process_control_frame(stream_id, frame, advertised_limit, &send_closed)?;
                }
            }
            Some(QPACK_ENCODER_STREAM_TYPE) => {
                register_peer_uni_stream(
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
                register_peer_uni_stream(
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
                return Err(h3_stream_creation_error(
                    "client opened a server-only push stream",
                ));
            }
            Some(_) => {
                state.pending.clear();
            }
            None => {}
        }

        Ok(())
    }

    fn process_control_frame(
        &mut self,
        stream_id: u64,
        frame: H3Frame,
        advertised_limit: u64,
        send_closed: &impl Fn(u64) -> Result<bool, QuicError>,
    ) -> Result<(), HttpError> {
        match frame {
            H3Frame::Settings(settings) => {
                if self.peer_control_stream_id != Some(stream_id) {
                    return Err(h3_stream_creation_error(
                        "SETTINGS received on non-control stream",
                    ));
                }
                self.apply_peer_settings(settings)?;
            }
            H3Frame::GoAway(first_rejected_push_id) => {
                update_peer_goaway_id(&mut self.peer_goaway_push_id, first_rejected_push_id)?;
            }
            H3Frame::MaxPushId(max_push_id) => {
                update_peer_max_push_id(&mut self.peer_max_push_id, max_push_id)?;
            }
            H3Frame::CancelPush(push_id) => {
                validate_cancel_push_id(self.peer_max_push_id, push_id)?;
                if push_id >= self.next_local_push_id {
                    return Err(h3_id_error(format!(
                        "CANCEL_PUSH referenced unpromised push ID {push_id}"
                    )));
                }
                if let Some(stream_id) = self.outbound_push_streams.remove(&push_id) {
                    self.cancelled_outbound_push_streams.push(stream_id);
                }
            }
            H3Frame::PriorityUpdateRequest {
                stream_id: prioritized_stream_id,
                value,
            } => {
                validate_priority_update_request_id(prioritized_stream_id, advertised_limit)?;
                if !send_closed(prioritized_stream_id)?
                    && !self
                        .deferred_cleanup
                        .borrow()
                        .stream_resets
                        .contains_key(&prioritized_stream_id)
                {
                    self.record_peer_priority(prioritized_stream_id, &value);
                }
            }
            H3Frame::PriorityUpdatePush { push_id, .. } => {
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
            H3Frame::Unknown { .. } => {}
        }
        Ok(())
    }

    fn apply_peer_settings(&mut self, settings: Vec<H3Setting>) -> Result<(), HttpError> {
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

    pub(super) async fn flush_qpack_stream_data(&mut self) -> Result<(), HttpError> {
        if !self.control_stream_opened {
            return Ok(());
        }

        let encoder_pending = self.encoder.take_pending_stream_data();
        let decoder_pending = self.decoder.take_pending_stream_data();

        if encoder_pending.is_empty() && decoder_pending.is_empty() {
            return Ok(());
        }

        if let Some(stream_id) = self.local_qpack_encoder_stream_id {
            if !encoder_pending.is_empty() {
                // The encoder already drained these instructions, so any
                // incomplete critical-stream send makes the connection's
                // QPACK state unrecoverable.
                self.send_critical_stream_all(stream_id, &encoder_pending, "QPACK encoder")
                    .await?;
            }
        }
        if let Some(stream_id) = self.local_qpack_decoder_stream_id {
            if !decoder_pending.is_empty() {
                self.send_critical_stream_all(stream_id, &decoder_pending, "QPACK decoder")
                    .await?;
            }
        }
        self.flush_endpoint_connection().await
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

            self.poll().await?;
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
}

fn classify_owner_poll_drive_result(result: Result<bool, QuicError>) -> Result<(), HttpError> {
    match result {
        Ok(_) => Ok(()),
        Err(error) => {
            let error = HttpError::Quic(error);
            if error.is_retryable_quic_io_readiness() {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

#[derive(Debug, Default)]
struct UniStreamState {
    stream_type: Option<u64>,
    pending: Vec<u8>,
    settings_seen: bool,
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

    fn ingest_control_frames(&mut self, fin: bool) -> Result<Vec<H3Frame>, HttpError> {
        let mut frames = Vec::new();
        loop {
            match H3Frame::decode(&self.pending)? {
                Some((frame, consumed)) => {
                    self.pending.drain(..consumed);
                    if !self.settings_seen {
                        match &frame {
                            H3Frame::Settings(_) => self.settings_seen = true,
                            _ => {
                                return Err(h3_connection_error(
                                    error::H3_MISSING_SETTINGS,
                                    "H3_MISSING_SETTINGS",
                                    format!(
                                        "first frame on control stream must be SETTINGS, got {:?}",
                                        mem::discriminant(&frame),
                                    ),
                                ));
                            }
                        }
                    } else if matches!(frame, H3Frame::Settings(_)) {
                        return Err(h3_connection_frame_unexpected(
                            "duplicate SETTINGS frame on control stream",
                        ));
                    }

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

    fn ensure_pending_limit(&self) -> Result<(), HttpError> {
        if self.stream_type.is_some() && self.pending.len() > MAX_UNI_STREAM_PENDING_BYTES {
            return Err(h3_connection_error(
                error::H3_EXCESSIVE_LOAD,
                "H3_EXCESSIVE_LOAD",
                format!(
                    "peer unidirectional stream buffered more than {} bytes without a complete frame",
                    MAX_UNI_STREAM_PENDING_BYTES,
                ),
            ));
        }

        Ok(())
    }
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

fn request_from_h3_parts(
    headers: H3HeaderFields,
    body: Vec<u8>,
) -> Result<http::Request<Vec<u8>>, HttpError> {
    let pseudo = validate_request_headers(&headers)?;
    validate_request_body_semantics(&headers, body.len())?;
    let method: http::Method = pseudo
        .method
        .expect("validated :method pseudo-header")
        .parse()
        .map_err(|e| HttpError::Parse(format!("invalid method: {e}")))?;

    let authority = pseudo.authority.expect("validated request authority");
    let asterisk = pseudo.path == Some("*");
    let uri = if method == http::Method::CONNECT {
        authority
            .parse()
            .map_err(|e| HttpError::Parse(format!("invalid URI: {e}")))?
    } else if asterisk {
        http::Uri::from_static("*")
    } else {
        http::Uri::builder()
            .scheme(pseudo.scheme.expect("validated :scheme pseudo-header"))
            .authority(authority)
            .path_and_query(pseudo.path.expect("validated :path pseudo-header"))
            .build()
            .map_err(|e| HttpError::Parse(format!("invalid URI: {e}")))?
    };

    let mut builder = http::Request::builder()
        .version(http::Version::HTTP_3)
        .method(method)
        .uri(uri);
    // An asterisk-form URI cannot carry an authority in http::Request.
    if asterisk && !headers.iter().any(|(name, _)| name == "host") {
        builder = builder.header(http::header::HOST, authority);
    }
    for (name, value) in &headers {
        if !name.starts_with(':') {
            builder = builder.header(name.as_str(), value.as_ref());
        }
    }

    builder
        .body(body)
        .map_err(|e| HttpError::Parse(format!("build request: {e}")))
}

fn response_into_h3_headers(
    response: &http::Response<Vec<u8>>,
) -> Result<H3HeaderFields, HttpError> {
    let mut headers = vec![(
        ":status".into(),
        response.status().as_u16().to_string().into(),
    )];
    for (name, value) in response.headers() {
        validate_response_header(name.as_str(), value.as_bytes())?;
        headers.push((
            name.to_string(),
            bytes::Bytes::copy_from_slice(value.as_bytes()),
        ));
    }
    Ok(headers)
}

fn request_into_h3_headers(request: &http::Request<Vec<u8>>) -> Result<H3HeaderFields, HttpError> {
    let mut headers = request_pseudo_headers(request.method(), request.uri())?;
    for (name, value) in request.headers() {
        let value = value.as_bytes();
        validate_request_header(name.as_str(), value)?;
        headers.push((
            name.as_str().to_string(),
            bytes::Bytes::copy_from_slice(value),
        ));
    }
    validate_request_headers(&headers)?;
    Ok(headers)
}

fn select_cancelled_push_cleanup_result(
    internal_invariant_error: Option<QuicError>,
    per_stream_error: Option<QuicError>,
    flush_result: Result<(), HttpError>,
) -> Result<(), HttpError> {
    if let Some(error) = internal_invariant_error {
        return Err(HttpError::Quic(error));
    }
    flush_result?;
    if let Some(error) = per_stream_error {
        return Err(HttpError::Quic(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{abandon_endpoint_connection_for_live_owner, drain_deferred_abandons};
    use super::{
        accept_idle_backoff_after_drive, bounded_endpoint_accept_timing,
        classify_deferred_cleanup_progress_error, deferred_abandon_owner_result,
        deferred_cleanup_error_requires_connection_abandon, deferred_cleanup_retry_backoff,
        deferred_cleanup_timeout_action, deferred_stream_cleanup_is_vacuously_complete,
        deferred_stream_cleanup_retry_budget, deferred_terminal_abandon_retry_budget,
        ensure_initial_headers_seen, ensure_outbound_push_capacity, finish_deferred_cleanup,
        force_h3_alpn, prefer_deferred_terminal_cleanup_failure, push_id_within_limit,
        quic_cleanup_terminalized_transport, record_deferred_abandon,
        record_deferred_close_failure, record_deferred_terminal_cleanup_failure,
        release_terminal_http3_bookkeeping, remove_redundant_deferred_abandon,
        request_from_h3_parts, select_cancelled_push_cleanup_result,
        stream_cleanup_refusal_is_retryable, update_peer_max_push_id, validate_cancel_push_id,
        validate_settings, DeferredCleanupTimeoutAction, DeferredEndpointCleanup,
        DeferredStreamCleanupRetry, DeferredTerminalAbandonRetry, UniStreamState,
        CONTROL_STREAM_TYPE, DEFERRED_ENDPOINT_CLEANUP_TIMEOUT,
        DEFERRED_STREAM_CLEANUP_RETRY_BUDGET, DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET,
        ENDPOINT_SEND_DRIVE_SLICE, ENDPOINT_ZERO_PROGRESS_DELAY, MAX_ENDPOINT_ACCEPT_TIMING,
        MAX_ENDPOINT_ZERO_PROGRESS_DELAY, MAX_UNI_STREAM_PENDING_BYTES,
    };
    use crate::error::HttpError;
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use crate::h3::test_support::{
        accept_endpoint_before, connect_quic_before, poll_quic_before, CompletionFlagOnDrop,
        SignalEventOnDrop,
    };
    use crate::h3::test_support::{make_configs, test_phase_timeout};
    use crate::h3::{error, MAX_OUTBOUND_PUSHES};
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_quic::encode_varint;
    use starfish_quic::{ConnectionState, QuicError, TransportErrorCode};
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep_interruptible;
    use starfish_reactor::reactor::Reactor;

    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::io;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use crate::h3::frame::{H3Frame, H3Setting};

    #[test]
    fn bootstrap_windows_cover_control_and_both_qpack_prefaces() {
        use crate::h3::{
            local_settings, LOCAL_MAX_PUSH_ID, MIN_BOOTSTRAP_WINDOW, MIN_CONTROL_WINDOW,
        };
        let mut flight = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut flight).unwrap();
        H3Frame::Settings(local_settings())
            .encode(&mut flight)
            .unwrap();
        H3Frame::MaxPushId(LOCAL_MAX_PUSH_ID)
            .encode(&mut flight)
            .unwrap();
        assert_eq!(flight.len() as u64, MIN_CONTROL_WINDOW);
        encode_varint(super::QPACK_ENCODER_STREAM_TYPE, &mut flight).unwrap();
        encode_varint(super::QPACK_DECODER_STREAM_TYPE, &mut flight).unwrap();
        assert_eq!(flight.len() as u64, MIN_BOOTSTRAP_WINDOW);
    }

    #[test]
    fn bootstrap_windows_reject_small_limits_and_allow_a_request_at_the_boundary() {
        use crate::h3::{MIN_BOOTSTRAP_WINDOW, MIN_CONTROL_WINDOW};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let bind = "127.0.0.1:0".parse().unwrap();
            for (aggregate, stream) in [
                (4096, 1),
                (4096, MIN_CONTROL_WINDOW - 1),
                (MIN_BOOTSTRAP_WINDOW - 1, 4096),
            ] {
                let (mut sc, mut cc) = make_configs();
                sc.initial_max_data = aggregate;
                cc.initial_max_data = aggregate;
                sc.initial_max_stream_data = stream;
                cc.initial_max_stream_data = stream;
                assert!(matches!(
                    super::H3Server::bind(bind, sc).await,
                    Err(HttpError::LocalPolicy(_))
                ));
                assert!(matches!(
                    crate::H3Client::connect(bind, "localhost", cc).await,
                    Err(HttpError::LocalPolicy(_))
                ));
            }
            let (mut sc, mut cc) = make_configs();
            sc.initial_max_data = MIN_BOOTSTRAP_WINDOW;
            cc.initial_max_data = MIN_BOOTSTRAP_WINDOW;
            sc.initial_max_stream_data = MIN_CONTROL_WINDOW;
            cc.initial_max_stream_data = MIN_CONTROL_WINDOW;
            let mut server = super::H3Server::bind(bind, sc).await.unwrap();
            let addr = server.local_addr();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let request = http::Request::get("https://localhost/boundary")
                        .body(vec![])
                        .unwrap();
                    let response = client.send(request).await.unwrap();
                    assert_eq!(response.body(), b"ok");
                })
            });
            let mut owner = server.accept().await.unwrap();
            let (id, request) = owner.recv_request().await.unwrap().unwrap();
            assert_eq!(request.uri().path(), "/boundary");
            owner
                .send_response(id, http::Response::new(b"ok".to_vec()))
                .await
                .unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn bootstrap_windows_reject_tiny_direct_quic_before_opening_streams() {
        use crate::h3::connection::H3Connection;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (mut sc, mut cc) = make_configs();
            sc.initial_max_stream_data = 1;
            cc.initial_max_stream_data = 1;
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let quic = starfish_quic::QuicClient::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let mut direct = H3Connection::new(quic);
                    assert!(matches!(
                        direct.open_control_stream().await,
                        Err(HttpError::LocalPolicy(_))
                    ));
                    assert_eq!(direct.quic_mut().open_uni_stream().unwrap(), 2);
                })
            });
            let mut direct = H3Connection::new(listener.accept().await.unwrap());
            assert!(matches!(
                direct.open_control_stream().await,
                Err(HttpError::LocalPolicy(_))
            ));
            assert_eq!(direct.quic_mut().open_uni_stream().unwrap(), 3);
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn cancelling_endpoint_push_only_resets_a_partial_promise() {
        use crate::h3::test_support::{
            cancel_on_first_wait, check_cancelled_push_parents, make_configs, push_window_filler,
        };
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::reactor::Reactor;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (config, cc) = make_configs();
            let mut listener = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
                .await
                .unwrap();
            let addr = listener.local_addr();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(check_cancelled_push_parents(addr, cc))
            });
            let mut server = listener.accept().await.unwrap();
            for id in [0, 4, 8] {
                assert_eq!(server.recv_request().await.unwrap().unwrap().0, id);
                if id == 0 {
                    server
                        .send_stream_all(id, &push_window_filler(), false)
                        .await
                        .unwrap();
                }
                let url = format!(
                    "https://localhost/{}",
                    "x".repeat(if id == 4 { 256 } else { 1 })
                );
                let request = http::Request::get(url).body(vec![]).unwrap();
                cancel_on_first_wait(server.send_push(
                    id,
                    request,
                    http::Response::new(vec![7; 128]),
                ));
                assert_eq!(server.next_local_push_id, id / 4 + 1);
                assert!(server.outbound_push_streams.is_empty());
                assert_eq!(server.request_methods.contains_key(&id), id != 4);
                let response = server
                    .send_response(id, http::Response::new(b"ok".to_vec()))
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
    fn cancelled_buffered_request_cannot_reenter_the_driver_at_data() {
        use crate::h3::connection::text_fields;
        use crate::h3::test_support::poll_quic_before;
        use std::future::Future;
        use std::task::{Context, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let (sc, cc) = make_configs();
            let mut server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), sc)
                .await
                .unwrap();
            let addr = server.local_addr();
            let deadline = Instant::now() + test_phase_timeout();
            let release = Rc::new(Cell::new(false));
            let cancelled = release.clone();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let conn = client.connection_mut();
                    conn.open_control_stream().await.unwrap();
                    let id = conn.quic_mut().open_bidi_stream().unwrap();
                    assert_eq!(id, 0);
                    let block = super::QpackEncoder::new()
                        .encode_header_block(
                            id,
                            &[
                                (":method", "POST"),
                                (":scheme", "https"),
                                (":authority", "localhost"),
                                (":path", "/interrupted"),
                            ],
                        )
                        .unwrap();
                    let mut wire = Vec::new();
                    H3Frame::Headers(block).encode(&mut wire).unwrap();
                    conn.quic_mut()
                        .stream_send_all(id, &wire, false)
                        .await
                        .unwrap();
                    conn.flush_pending().await.unwrap();
                    while !cancelled.get() {
                        assert!(Instant::now() < deadline, "waiting for the buffered read");
                        starfish_reactor::reactor::cooperative_yield().await;
                    }
                    // Queue DATA before processing the server's cancellation.
                    wire.clear();
                    H3Frame::Data(b"tail".to_vec()).encode(&mut wire).unwrap();
                    conn.quic_mut()
                        .stream_send_all(id, &wire, true)
                        .await
                        .unwrap();
                    let request = http::Request::get("https://localhost/sibling")
                        .body(vec![])
                        .unwrap();
                    let sibling = client.send_request(request).await.unwrap();
                    assert_eq!(sibling, 4);
                    let quic = client.connection_mut().quic_mut();
                    loop {
                        match quic.stream_recv(id, &mut [0; 1]) {
                            Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                            Ok((0, false)) => {
                                poll_quic_before(quic, deadline, "cancelled buffered request")
                                    .await
                                    .unwrap()
                            }
                            other => panic!("unexpected cancelled response {other:?}"),
                        }
                    }
                    crate::h3::test_support::wait_for_response_fin(&mut client, sibling).await;
                    let response = client.recv_response(sibling).await.unwrap();
                    assert_eq!(response.body(), b"ok");
                })
            });
            let mut owner = server.accept().await.unwrap();
            while owner.accept_incoming_bidi().await.unwrap() != Some(0) {
                assert!(Instant::now() < deadline, "missing initial HEADERS");
                owner.poll().await.unwrap();
            }
            {
                let mut read = std::pin::pin!(owner.recv_request());
                assert!(read
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            // No further drive has run since Drop. The prefix is consumed
            // and the reset intent is visible before its worker can run.
            assert_eq!(
                owner
                    .endpoint
                    .try_acquire()
                    .unwrap()
                    .accept_incoming_bidi(owner.handle),
                None
            );
            assert!(owner
                .deferred_cleanup
                .borrow()
                .stream_resets
                .contains_key(&0));
            assert!(!owner.request_methods.contains_key(&0));
            release.set(true);
            let mut driver = owner.multiplex();
            let sibling = loop {
                assert!(Instant::now() < deadline, "sibling was not accepted");
                if let Some(h) = driver.try_accept().await.unwrap() {
                    break h;
                }
                driver.drive().await.unwrap();
            };
            assert_eq!(sibling.stream_id(), 4);
            let mut view = driver.exchange(&sibling).unwrap();
            assert!(matches!(
                view.recv().await.unwrap(),
                Some(crate::H3Event::Headers(_))
            ));
            assert!(view.recv().await.unwrap().is_none());
            view.send_response_headers(&text_fields(&[(":status", "200")]))
                .await
                .unwrap();
            view.send_data(b"ok").await.unwrap();
            view.finish_send().await.unwrap();
            client.await;
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn initial_request_gap_expires_without_blocking_ready_driver_handles() {
        check_initial_request_gap(false, false);
    }

    #[test]
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn empty_request_opener_expires_without_blocking_ready_driver_handles() {
        check_initial_request_gap(true, false);
    }

    #[test]
    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn late_byte_zero_before_owner_selection_cannot_erase_initial_request_gap() {
        crate::h3::test_support::prepare_clock_history(Duration::from_millis(5));
        check_initial_request_gap(false, true);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    fn check_initial_request_gap(empty_opener: bool, resolve_late: bool) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (sc, cc) = make_configs();
            let mut server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), sc)
                .await
                .unwrap();
            let addr = server.local_addr();
            let deadline = Instant::now() + test_phase_timeout();
            let release = Reactor::with_local(|r| r.create_event());
            let released = release.clone();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = crate::H3Client::connect(addr, "localhost", cc)
                        .await
                        .unwrap();
                    let gap = client
                        .connection_mut()
                        .quic_mut()
                        .open_bidi_stream()
                        .unwrap();
                    assert_eq!(gap, 0);
                    for id in [4, 8] {
                        let request = http::Request::get("https://localhost/")
                            .body(vec![])
                            .unwrap();
                        assert_eq!(client.send_request(request).await.unwrap(), id);
                    }
                    let conn = client.connection_mut().quic_mut();
                    if resolve_late {
                        released.cooperative_wait().await;
                        conn.stream_send_all(gap, &[1, 1], true).await.unwrap();
                        conn.flush().await.unwrap();
                    }
                    loop {
                        match conn.stream_recv(gap, &mut [0; 1]) {
                            Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED)) => break,
                            Ok((0, false)) => poll_quic_before(conn, deadline, "missing gap reset")
                                .await
                                .unwrap(),
                            other => panic!("unexpected gap result {other:?}"),
                        }
                    }
                })
            });

            let mut owner = server.accept().await.unwrap();
            let handle = owner.handle;
            loop {
                assert!(Instant::now() < deadline, "missing ready siblings");
                if owner
                    .endpoint
                    .acquire()
                    .await
                    .incoming_bidi_stream_ids(handle)
                    .unwrap()
                    .count()
                    == 2
                {
                    break;
                }
                owner.poll().await.unwrap();
            }
            let since = if resolve_late {
                owner.set_request_read_timeout(Duration::from_millis(2));
                Instant::now() - Duration::from_millis(5)
            } else {
                Instant::now()
            };
            {
                let mut endpoint = owner.endpoint.acquire().await;
                starfish_quic::unstable_test_hooks::receive_endpoint_initial_gap(
                    &mut endpoint,
                    handle,
                    0,
                    empty_opener,
                    since,
                )
                .unwrap();
                assert_eq!(endpoint.incoming_stream_gaps(handle).unwrap().count(), 1);
                if resolve_late {
                    // Simulate another owner driving the shared socket through
                    // byte zero and FIN before HTTP/3 checks the expired gap.
                    release.signal();
                    while !endpoint
                        .incoming_bidi_stream_ids(handle)
                        .unwrap()
                        .any(|id| id == 0)
                    {
                        crate::h3::test_support::drive_endpoint_connection_before(
                            &mut endpoint,
                            handle,
                            deadline,
                            "late request byte zero",
                        )
                        .await
                        .unwrap();
                    }
                }
            }
            if resolve_late {
                assert_eq!(owner.accept_incoming_bidi().await.unwrap(), Some(4));
                assert!(owner
                    .deferred_cleanup
                    .borrow()
                    .stream_resets
                    .contains_key(&0));
            } else {
                owner.poll_control().await.unwrap();
                assert_eq!(owner.accept_incoming_bidi().await.unwrap(), Some(4));
                assert!(owner.deferred_cleanup.borrow().stream_resets.is_empty());
                // Expire the separate wait for byte zero without a wall-clock sleep.
                owner.set_request_read_timeout(Duration::ZERO);
                owner.poll_control().await.unwrap();
            }
            owner.set_request_read_timeout(test_phase_timeout());
            let mut driver = owner.multiplex();
            let first = driver.try_accept().await.unwrap().unwrap();
            let second = driver.try_accept().await.unwrap().unwrap();
            assert_eq!([first.stream_id(), second.stream_id()], [4, 8]);
            assert!(driver.try_accept().await.unwrap().is_none());
            for h in [&first, &second] {
                assert!(matches!(
                    driver.exchange(h).unwrap().recv().await.unwrap(),
                    Some(crate::H3Event::Headers(_))
                ));
            }
            client.await;
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn exchange_delivers_interim_headers_trailers_and_push_and_enforces_tunnel_limits() {
        use crate::{H3Client, H3Event};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (config, client_config) = make_configs();
        let addr = Rc::new(Cell::new(None));
        let server_addr = addr.clone();
        let ready = reactor.create_event();
        let bound = ready.clone();
        let header_expired = reactor.create_event();
        let after_expiry = header_expired.clone();
        let invalid_rejected = reactor.create_event();
        let after_rejection = invalid_rejected.clone();
        let buffered_rejected = reactor.create_event();
        let after_buffered_rejection = buffered_rejected.clone();
        let server = reactor.spawn_with_result(async move {
            let mut server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
                .await
                .unwrap();
            server_addr.set(Some(server.local_addr()));
            bound.signal();
            let mut owner = server.accept().await.unwrap();
            let (id, _) = owner.recv_request().await.unwrap().unwrap();
            owner
                .send_push(
                    id,
                    http::Request::get("https://localhost/asset")
                        .body(vec![])
                        .unwrap(),
                    http::Response::new(b"asset".to_vec()),
                )
                .await
                .unwrap();
            let mut wire = owner
                .exchange_response_headers(
                    id,
                    &crate::h3::connection::text_fields(&[(":status", "103")]),
                )
                .unwrap();
            wire.extend(
                owner
                    .exchange_response_headers(
                        id,
                        &crate::h3::connection::text_fields(&[(":status", "200")]),
                    )
                    .unwrap(),
            );
            H3Frame::Data(b"body".to_vec()).encode(&mut wire).unwrap();
            wire.extend(
                owner
                    .exchange_response_headers(
                        id,
                        &crate::h3::connection::text_fields(&[("x-check", "ok")]),
                    )
                    .unwrap(),
            );
            owner.send_stream_all(id, &wire, true).await.unwrap();
            owner.flush_endpoint_connection().await.unwrap();
            let partial_id = loop {
                if let Some(id) = owner.accept_incoming_bidi().await.unwrap() {
                    break id;
                }
                owner.poll().await.unwrap();
            };
            owner.set_request_read_timeout(Duration::from_millis(25));
            let lock = owner.endpoint.clone();
            let mut partial = crate::H3Exchange::server(&mut owner, partial_id, (None, 1024));
            // Consume the HEADERS prefix; the field section is still incomplete.
            assert!(partial.try_recv().await.unwrap().is_pending());
            let held = lock.acquire().await;
            let error = partial.recv().await.unwrap_err();
            assert!(matches!(
                error,
                HttpError::H3Stream {
                    code: error::H3_REQUEST_CANCELLED,
                    ..
                }
            ));
            drop(held);
            drop(partial);
            assert!(owner.operation_deadline.get().is_none());
            owner.set_request_read_timeout(Duration::from_secs(30));
            // Cancel a view while waiting for the endpoint, before any I/O
            // registration. The next selection must retire the interrupted read.
            {
                use std::future::Future;
                use std::task::{Context, Waker};
                let mut driver = owner.multiplex();
                let deadline = Instant::now() + test_phase_timeout();
                let handle = loop {
                    if let Some(h) = driver.try_accept().await.unwrap() {
                        break h;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "second partial request did not arrive"
                    );
                    driver.drive().await.unwrap();
                };
                assert_ne!(handle.stream_id(), partial_id);
                let held = lock.acquire().await;
                {
                    let mut view = driver.exchange(&handle).unwrap();
                    let mut read = Box::pin(view.try_recv());
                    assert!(read
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending());
                }
                drop(held);
                assert!(driver.exchange(&handle).is_err());
            }
            assert!(owner.operation_deadline.get().is_none());
            header_expired.signal();
            assert!(matches!(
                owner.accept_exchange().await,
                Err(HttpError::H3Stream {
                    code: error::H3_MESSAGE_ERROR,
                    ..
                })
            ));
            invalid_rejected.signal();
            let buffered = owner.recv_request().await;
            buffered_rejected.signal();
            assert_h3_message_error(buffered.unwrap_err(), "buffered CONNECT");
            // A peer may have coalesced optimistic tunnel DATA with its CONNECT.
            let (_, mut optimistic) = owner.accept_exchange().await.unwrap();
            assert!(optimistic.try_recv().await.unwrap().is_pending());
            optimistic
                .send_response_headers(&crate::h3::connection::text_fields(&[(":status", "200")]))
                .await
                .unwrap();
            assert!(
                matches!(optimistic.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "early")
            );
            assert!(optimistic.recv().await.unwrap().is_none());
            optimistic.finish_send().await.unwrap();
            drop(optimistic);

            let (_, mut tunnel) = owner.accept_exchange().await.unwrap();
            let invalid =
                crate::h3::connection::text_fields(&[(":status", "200"), ("content-length", "0")]);
            assert!(matches!(
                tunnel.send_response_headers(&invalid).await,
                Err(HttpError::H3Stream {
                    code: error::H3_MESSAGE_ERROR,
                    ..
                })
            ));
            // Exercise a nonconforming proxy on the wire. Both lengths are ignored,
            // even for a successful status that ordinarily forbids response content.
            let fields = [
                (":status", "204"),
                ("content-length", "0"),
                ("content-length", "invalid"),
            ];
            let block = super::QpackEncoder::new()
                .encode_header_block(tunnel.stream_id(), &fields)
                .unwrap();
            let mut wire = Vec::new();
            H3Frame::Headers(block).encode(&mut wire).unwrap();
            H3Frame::Data(b"abc".to_vec()).encode(&mut wire).unwrap();
            H3Frame::Data(b"d".to_vec()).encode(&mut wire).unwrap();
            tunnel.write_wire(&wire, true).await.unwrap();
        });
        let client = reactor.spawn_with_result(async move {
            ready.cooperative_wait().await;
            let mut client = H3Client::connect(addr.get().unwrap(), "localhost", client_config).await.unwrap();
            let head = crate::h3::connection::text_fields(&[(":method","GET"),(":scheme","https"),(":authority","localhost"),(":path","/")]);
            let mut exchange = client.open_exchange(&head).await.unwrap();
            exchange.finish_send().await.unwrap();
            assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Informational(h)) if h[0].1 == "103"));
            assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Headers(h)) if h[0].1 == "200"));
            assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "body"));
            assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Trailers(h)) if h[0].0 == "x-check"));
            assert!(exchange.recv().await.unwrap().is_none());
            drop(exchange);
            assert_eq!(client.recv_push().await.unwrap().body, b"asset");
            let transport = client.connection_mut().quic_mut();
            let partial = transport.open_bidi_stream().unwrap();
            transport.stream_send_all(partial, &[1, 9, 0], false).await.unwrap();
            let other = transport.open_bidi_stream().unwrap();
            transport.stream_send_all(other, &[1, 9, 0], false).await.unwrap();
            transport.flush().await.unwrap();
            after_expiry.cooperative_wait().await;
            let invalid = crate::h3::connection::text_fields(&[
                (":method", "CONNECT"), (":authority", "localhost:443"), ("content-length", "42"),
            ]);
            assert!(matches!(client.open_exchange(&invalid).await,
                Err(HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, .. })));
            // Bypass the client's validator to exercise the peer's request path.
            let transport = client.connection_mut().quic_mut();
            let id = transport.open_bidi_stream().unwrap();
            let block = super::QpackEncoder::new().encode_header_block_bytes(id, &invalid).unwrap();
            let mut wire = Vec::new();
            H3Frame::Headers(block).encode(&mut wire).unwrap();
            transport.stream_send_all(id, &wire, true).await.unwrap();
            transport.flush().await.unwrap();
            after_rejection.cooperative_wait().await;
            let transport = client.connection_mut().quic_mut();
            let id = transport.open_bidi_stream().unwrap();
            let block = super::QpackEncoder::new().encode_header_block(id, &[(":method","CONNECT"),(":authority","localhost:443")]).unwrap();
            let mut wire = Vec::new();
            H3Frame::Headers(block).encode(&mut wire).unwrap();
            H3Frame::Data(b"early".to_vec()).encode(&mut wire).unwrap();
            transport.stream_send_all(id, &wire, true).await.unwrap();
            transport.flush().await.unwrap();
            after_buffered_rejection.cooperative_wait().await;
            // Replay the same static QPACK headers and DATA on a new stream.
            // The streaming server can accept these bytes as tunnel data.
            let id = transport.open_bidi_stream().unwrap();
            transport.stream_send_all(id, &wire, true).await.unwrap();
            transport.flush().await.unwrap();
            // Wait for the server to finish using this raw stream before opening the next.
            let mut reply = [0u8; 64];
            loop {
                let (n, fin) = transport.stream_recv(id, &mut reply).unwrap();
                if fin {break;}
                if n == 0 {transport.poll().await.unwrap();}
            }
            client.set_max_raw_response_body_size(3);
            let mut tunnel = client.open_exchange(&crate::h3::connection::text_fields(&[(":method","CONNECT"),(":authority","localhost:443")])).await.unwrap();
            assert!(matches!(tunnel.recv().await.unwrap(), Some(H3Event::Headers(h)) if h.iter().all(|(name,_)| name != "content-length")));
            assert!(tunnel.is_tunnel());
            assert!(matches!(tunnel.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "abc"));
            assert!(matches!(tunnel.recv().await, Err(crate::HttpError::RawResponseBodyTooLarge {limit:3})));
        });
        reactor.run();
        server.unwrap_result();
        client.unwrap_result();
    }

    #[test]
    fn deferred_cleanup_budget_stays_shorter_than_a_normal_stream_send() {
        assert_eq!(
            DEFERRED_ENDPOINT_CLEANUP_TIMEOUT,
            ENDPOINT_SEND_DRIVE_SLICE * 5
        );
        assert!(DEFERRED_ENDPOINT_CLEANUP_TIMEOUT < starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT);
        assert!(DEFERRED_STREAM_CLEANUP_RETRY_BUDGET < starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT);
        assert!(
            DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET < starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT
        );
    }

    #[test]
    fn default_cleanup_state_uses_production_retry_budgets() {
        let pending = Rc::new(RefCell::new(DeferredEndpointCleanup::default()));

        assert_eq!(
            deferred_stream_cleanup_retry_budget(&pending),
            DEFERRED_STREAM_CLEANUP_RETRY_BUDGET
        );
        assert_eq!(
            deferred_terminal_abandon_retry_budget(&pending),
            DEFERRED_TERMINAL_ABANDON_RETRY_BUDGET
        );
    }

    #[test]
    fn vacuous_cleanup_preserves_a_published_durable_abandon() {
        let deferred_abandons = Rc::new(RefCell::new(HashMap::new()));
        let owner_observed = Rc::new(Cell::new(false));
        let handle = 41;
        record_deferred_abandon(&deferred_abandons, handle, &owner_observed);

        remove_redundant_deferred_abandon(&deferred_abandons, handle, &owner_observed);

        assert!(owner_observed.get());
        assert!(deferred_abandons.borrow().contains_key(&handle));
    }

    #[test]
    fn vacuous_cleanup_removes_an_unpublished_stale_entry() {
        let deferred_abandons = Rc::new(RefCell::new(HashMap::new()));
        let owner_observed = Rc::new(Cell::new(false));
        let handle = 42;
        deferred_abandons
            .borrow_mut()
            .insert(handle, Rc::downgrade(&owner_observed));

        remove_redundant_deferred_abandon(&deferred_abandons, handle, &owner_observed);

        assert!(!owner_observed.get());
        assert!(!deferred_abandons.borrow().contains_key(&handle));
    }

    #[test]
    fn cleanup_finalizer_clears_all_worker_intent_and_preserves_diagnostics() {
        let terminal_failure = QuicError::InternalInvariant {
            reason: "terminal cleanup failed".into(),
        };
        let pending = Rc::new(RefCell::new(DeferredEndpointCleanup {
            scheduled: true,
            close: Some((error::H3_INTERNAL_ERROR, b"close".to_vec())),
            abandon_connection: true,
            stream_resets: HashMap::from([(
                4,
                super::StreamCleanup::Reset(error::H3_REQUEST_CANCELLED),
            )]),
            terminal_failure: Some(terminal_failure.clone()),
            retryable_stream_cleanup_refusals: 3,
            stream_cleanup_retry_budget: Duration::from_millis(7),
            terminal_abandon_retry_budget: Duration::from_millis(11),
        }));

        finish_deferred_cleanup(&pending);

        let pending = pending.borrow();
        assert!(!pending.scheduled);
        assert!(pending.close.is_none());
        assert!(!pending.abandon_connection);
        assert!(pending.stream_resets.is_empty());
        assert!(matches!(
            pending.terminal_failure.as_ref(),
            Some(QuicError::InternalInvariant { reason }) if reason == "terminal cleanup failed"
        ));
        assert_eq!(pending.retryable_stream_cleanup_refusals, 3);
        assert_eq!(
            pending.stream_cleanup_retry_budget,
            Duration::from_millis(7)
        );
        assert_eq!(
            pending.terminal_abandon_retry_budget,
            Duration::from_millis(11)
        );
    }

    #[test]
    fn send_retry_uses_cleanup_precedence_and_accepts_quic_readiness_io() {
        let quic_timeout = HttpError::Quic(QuicError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "QUIC drive timed out",
        )));
        assert!(quic_timeout.is_retryable_quic_io_readiness());

        let wrapped_quic_timeout = HttpError::Cleanup {
            cleanup: Box::new(HttpError::Parse("cleanup".into())),
            primary: Box::new(HttpError::Quic(QuicError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "wrapped QUIC drive timed out",
            )))),
        };
        assert!(wrapped_quic_timeout.is_retryable_quic_io_readiness());

        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::Interrupted] {
            assert!(HttpError::Quic(QuicError::Io(io::Error::new(
                kind,
                "retryable QUIC readiness",
            )))
            .is_retryable_quic_io_readiness());

            let now = Instant::now();
            let deadline = now + Duration::from_secs(1);
            assert!(
                super::H3ServerConnection::classify_stream_send_drive_result(
                    Err(HttpError::Quic(QuicError::Io(io::Error::new(
                        kind,
                        "targeted send drive readiness",
                    )))),
                    deadline,
                    now,
                )
                .is_ok()
            );
            assert!(
                super::H3ServerConnection::classify_stream_send_drive_result(
                    Err(HttpError::Quic(QuicError::Io(io::Error::new(
                        kind,
                        "targeted send drive deadline",
                    )))),
                    deadline,
                    deadline,
                )
                .is_err()
            );
        }

        let fatal_cleanup_with_timed_out_primary = HttpError::Cleanup {
            cleanup: Box::new(HttpError::Quic(QuicError::InternalInvariant {
                reason: "cleanup terminalized transport".into(),
            })),
            primary: Box::new(HttpError::Quic(QuicError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "primary QUIC drive timed out",
            )))),
        };
        assert!(!fatal_cleanup_with_timed_out_primary.is_retryable_quic_io_readiness());

        assert!(!HttpError::Timeout.is_retryable_quic_io_readiness());
        assert!(
            !HttpError::Io(io::Error::new(io::ErrorKind::TimedOut, "non-QUIC timeout",))
                .is_retryable_quic_io_readiness()
        );
    }

    #[test]
    fn capacity_refusal_retry_uses_one_nonrefreshing_absolute_deadline() {
        let started = Instant::now();
        let budget = Duration::from_millis(10);
        let retry = DeferredStreamCleanupRetry::with_budget(
            started,
            budget,
            QuicError::CancelledReceiveCapacityExhausted { limit: 1024 },
        );

        assert_eq!(retry.deadline, started + budget);
        assert_eq!(
            retry.acquisition_deadline(started),
            started + budget.min(DEFERRED_ENDPOINT_CLEANUP_TIMEOUT)
        );
        let (post_drive_delay, next_delay) = retry
            .retry_delay(
                started,
                ENDPOINT_ZERO_PROGRESS_DELAY,
                ENDPOINT_SEND_DRIVE_SLICE,
            )
            .expect("the full retry budget remains");
        assert_eq!(post_drive_delay, ENDPOINT_SEND_DRIVE_SLICE);
        assert_eq!(next_delay, ENDPOINT_SEND_DRIVE_SLICE * 2);
        let (last_delay, _) = retry
            .retry_delay(
                started + Duration::from_millis(9),
                MAX_ENDPOINT_ZERO_PROGRESS_DELAY,
                Duration::ZERO,
            )
            .expect("one millisecond remains in the absolute budget");
        assert_eq!(last_delay, Duration::from_millis(1));
        assert!(matches!(
            retry.expired_error(started + budget),
            Some(QuicError::CancelledReceiveCapacityExhausted { limit: 1024 })
        ));
    }

    #[test]
    fn terminal_transport_makes_deferred_stream_cleanup_vacuously_complete() {
        assert!(!deferred_stream_cleanup_is_vacuously_complete(
            ConnectionState::Initial
        ));
        assert!(!deferred_stream_cleanup_is_vacuously_complete(
            ConnectionState::Handshake
        ));
        assert!(!deferred_stream_cleanup_is_vacuously_complete(
            ConnectionState::Connected
        ));
        assert!(deferred_stream_cleanup_is_vacuously_complete(
            ConnectionState::Closing
        ));
        assert!(deferred_stream_cleanup_is_vacuously_complete(
            ConnectionState::Draining
        ));
        assert!(deferred_stream_cleanup_is_vacuously_complete(
            ConnectionState::Closed
        ));
    }

    #[test]
    fn terminal_abandon_retry_uses_one_nonrefreshing_absolute_deadline() {
        let started = Instant::now();
        let budget = Duration::from_millis(10);
        let retry = DeferredTerminalAbandonRetry::with_budget(started, budget);

        assert_eq!(retry.deadline, started + budget);
        assert_eq!(
            retry.acquisition_deadline(started),
            started + budget.min(DEFERRED_ENDPOINT_CLEANUP_TIMEOUT)
        );
        let (first_delay, next_delay) = retry
            .retry_delay(started, ENDPOINT_ZERO_PROGRESS_DELAY)
            .expect("the full retry budget remains");
        assert_eq!(first_delay, ENDPOINT_ZERO_PROGRESS_DELAY);
        assert_eq!(next_delay, ENDPOINT_ZERO_PROGRESS_DELAY * 2);
        let (last_delay, _) = retry
            .retry_delay(
                started + budget - Duration::from_micros(250),
                MAX_ENDPOINT_ZERO_PROGRESS_DELAY,
            )
            .expect("a fraction of the absolute budget remains");
        assert_eq!(last_delay, Duration::from_micros(250));
        assert!(retry
            .retry_delay(started + budget, ENDPOINT_ZERO_PROGRESS_DELAY)
            .is_none());
    }

    #[test]
    fn deferred_cleanup_of_an_already_reaped_handle_is_vacuously_complete() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let missing_handle = 777;
            let connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                missing_handle,
            );

            connection.schedule_deferred_cleanup(
                None,
                vec![(0, error::H3_REQUEST_CANCELLED)],
                false,
            );
            let deadline = Instant::now() + test_phase_timeout();
            loop {
                if !connection.deferred_cleanup.borrow().scheduled {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("cleanup worker did not finish the missing-handle no-op".into());
                }
                if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                    return Err("reactor stopped while waiting for missing-handle cleanup".into());
                }
            }

            let pending = connection.deferred_cleanup.borrow();
            if pending.terminal_failure.is_some()
                || !pending.stream_resets.is_empty()
                || pending.abandon_connection
            {
                return Err(format!(
                    "already-reaped cleanup published a failure or retained work: failure={:?} resets={:?} abandon={}",
                    pending.terminal_failure,
                    pending.stream_resets,
                    pending.abandon_connection,
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn terminal_abandon_retry_expiry_transfers_to_the_durable_fallback() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let missing_handle = 778;
            let connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                missing_handle,
            );
            let mut endpoint_guard = server.endpoint.acquire().await;

            // Schedule while the endpoint is locked, then publish the same
            // terminal-abandon state produced when a capacity-retry budget
            // expires. The spawned worker cannot run until the first await, so
            // it observes the complete state and the test-only short budget.
            connection.schedule_deferred_cleanup(None, Vec::new(), true);
            {
                let mut pending = connection.deferred_cleanup.borrow_mut();
                pending.terminal_failure = Some(QuicError::ConnectionDraining);
                pending.terminal_abandon_retry_budget = Duration::from_millis(10);
            }

            let deadline = Instant::now() + test_phase_timeout();
            loop {
                if !connection.deferred_cleanup.borrow().scheduled {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("terminal-abandon worker did not exhaust its retry budget".into());
                }
                if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                    return Err("reactor stopped while waiting for terminal-abandon expiry".into());
                }
            }

            {
                let pending = connection.deferred_cleanup.borrow();
                if !matches!(pending.terminal_failure, Some(QuicError::ConnectionDraining))
                    || pending.abandon_connection
                    || !pending.stream_resets.is_empty()
                {
                    return Err(format!(
                        "terminal-abandon expiry changed sticky state: failure={:?} resets={:?} abandon={}",
                        pending.terminal_failure,
                        pending.stream_resets,
                        pending.abandon_connection,
                    ));
                }
            }
            if !server
                .deferred_abandons
                .borrow()
                .contains_key(&missing_handle)
            {
                return Err("terminal-abandon expiry did not record the durable fallback".into());
            }

            // Releasing the contended lock lets the ordinary drain path consume
            // the durable obligation. The fake handle is intentionally absent;
            // abandonment remains an idempotent local cleanup operation.
            drop(endpoint_guard);
            endpoint_guard = server.endpoint.acquire().await;
            if !drain_deferred_abandons(
                &mut endpoint_guard,
                &server.deferred_abandons,
                Some(missing_handle),
            ) || !server.deferred_abandons.borrow().is_empty()
            {
                return Err("durable terminal-abandon fallback was not drained".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn stream_reset_lock_contention_expires_into_durable_terminal_abandonment() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let missing_handle = 779;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                missing_handle,
            );
            connection.request_methods.insert(0, http::Method::GET);
            connection.outbound_push_streams.insert(7, 3);
            connection.cancelled_outbound_push_streams.push(11);
            {
                let mut pending = connection.deferred_cleanup.borrow_mut();
                pending.stream_cleanup_retry_budget = Duration::from_millis(10);
                pending.terminal_abandon_retry_budget = Duration::from_millis(10);
            }

            let held_endpoint = server.endpoint.acquire().await;
            connection.schedule_deferred_cleanup(
                None,
                vec![(0, error::H3_REQUEST_CANCELLED)],
                false,
            );
            let deadline = Instant::now() + test_phase_timeout();
            loop {
                if !connection.deferred_cleanup.borrow().scheduled {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(
                        "stream-reset lock contention did not exhaust its absolute budgets".into(),
                    );
                }
                if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                    return Err(
                        "reactor stopped while waiting for stream-reset contention expiry".into(),
                    );
                }
            }

            {
                let pending = connection.deferred_cleanup.borrow();
                if !matches!(
                    pending.terminal_failure,
                    Some(QuicError::Io(ref source))
                        if source.kind() == io::ErrorKind::TimedOut
                            && source.to_string().contains("deferred stream cleanup")
                ) || pending.abandon_connection
                    || !pending.stream_resets.is_empty()
                {
                    return Err(format!(
                        "contention expiry did not preserve bounded terminal state: failure={:?} resets={:?} abandon={}",
                        pending.terminal_failure,
                        pending.stream_resets,
                        pending.abandon_connection,
                    ));
                }
            }
            if !connection.durable_abandon_observed.get()
                || !server
                    .deferred_abandons
                    .borrow()
                    .contains_key(&missing_handle)
            {
                return Err("contention expiry did not publish durable abandonment".into());
            }

            drop(held_endpoint);
            let surfaced = connection
                .surface_deferred_terminal_cleanup_failure()
                .await
                .expect_err("the acquisition timeout must remain owner-visible");
            if !matches!(
                surfaced,
                HttpError::DeferredCleanupTerminal { ref cause }
                    if matches!(
                        cause.as_ref(),
                        HttpError::Quic(QuicError::Io(source))
                            if source.kind() == io::ErrorKind::TimedOut
                                && source.to_string().contains("deferred stream cleanup")
                    )
            ) {
                return Err(format!("unexpected contention-expiry result: {surfaced:?}"));
            }
            if !connection.request_methods.is_empty()
                || !connection.outbound_push_streams.is_empty()
                || !connection.cancelled_outbound_push_streams.is_empty()
                || server.deferred_abandons.borrow().contains_key(&missing_handle)
            {
                return Err("contention expiry retained owner bookkeeping or fallback state".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn terminal_failure_published_during_endpoint_operation_overrides_success_and_failure() {
        let pending = Rc::new(RefCell::new(DeferredEndpointCleanup::default()));
        let mut request_methods = HashMap::from([(0, http::Method::GET)]);
        let mut outbound_push_streams = HashMap::from([(7, 3)]);
        let mut cancelled_outbound_push_streams = vec![11];
        assert!(prefer_deferred_terminal_cleanup_failure(
            &pending,
            &mut request_methods,
            &mut outbound_push_streams,
            &mut cancelled_outbound_push_streams,
            Ok(()),
        )
        .is_ok());
        assert_eq!(request_methods.len(), 1);
        assert_eq!(outbound_push_streams.len(), 1);
        assert_eq!(cancelled_outbound_push_streams, [11]);

        record_deferred_terminal_cleanup_failure(
            &pending,
            QuicError::Transport(
                TransportErrorCode::StreamStateError,
                "deferred stream cleanup failed".into(),
            ),
        );
        let selected_success = prefer_deferred_terminal_cleanup_failure::<()>(
            &pending,
            &mut request_methods,
            &mut outbound_push_streams,
            &mut cancelled_outbound_push_streams,
            Ok(()),
        )
        .expect_err("a terminal failure published during a successful wait must win");
        assert!(matches!(
            selected_success,
            HttpError::DeferredCleanupTerminal { cause }
                if matches!(
                    cause.as_ref(),
                    HttpError::Quic(QuicError::Transport(
                        TransportErrorCode::StreamStateError,
                        reason,
                    )) if reason == "deferred stream cleanup failed"
                )
        ));
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());
        assert!(cancelled_outbound_push_streams.is_empty());

        request_methods.insert(0, http::Method::GET);
        outbound_push_streams.insert(7, 3);
        cancelled_outbound_push_streams.push(11);
        let selected = prefer_deferred_terminal_cleanup_failure::<()>(
            &pending,
            &mut request_methods,
            &mut outbound_push_streams,
            &mut cancelled_outbound_push_streams,
            Err(HttpError::Quic(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                "unknown endpoint handle".into(),
            ))),
        )
        .expect_err("the sticky cleanup failure must win after the lock wait");
        assert!(matches!(
            selected,
            HttpError::DeferredCleanupTerminal { cause }
                if matches!(
                    cause.as_ref(),
                    HttpError::Quic(QuicError::Transport(
                        TransportErrorCode::StreamStateError,
                        reason,
                    )) if reason == "deferred stream cleanup failed"
                )
        ));
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());
        assert!(cancelled_outbound_push_streams.is_empty());
    }

    #[test]
    fn drained_durable_abandon_without_a_sticky_failure_is_connection_draining() {
        let pending = Rc::new(RefCell::new(DeferredEndpointCleanup::default()));
        let mut request_methods = HashMap::from([(0, http::Method::GET)]);
        let mut outbound_push_streams = HashMap::from([(7, 3)]);
        let mut cancelled_outbound_push_streams = vec![11];

        let error = deferred_abandon_owner_result::<()>(
            &pending,
            &mut request_methods,
            &mut outbound_push_streams,
            &mut cancelled_outbound_push_streams,
            true,
            Ok(()),
        )
        .expect_err("a drained owner fallback must stop the operation");
        assert!(matches!(
            error,
            HttpError::Quic(QuicError::ConnectionDraining)
        ));
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());
        assert!(cancelled_outbound_push_streams.is_empty());
    }

    #[test]
    fn drained_durable_abandon_preserves_the_primary_operation_error() {
        let pending = Rc::new(RefCell::new(DeferredEndpointCleanup::default()));
        let mut request_methods = HashMap::from([(0, http::Method::GET)]);
        let mut outbound_push_streams = HashMap::from([(7, 3)]);
        let mut cancelled_outbound_push_streams = vec![11];

        let error = deferred_abandon_owner_result::<()>(
            &pending,
            &mut request_methods,
            &mut outbound_push_streams,
            &mut cancelled_outbound_push_streams,
            true,
            Err(HttpError::H3Connection {
                code: error::H3_INTERNAL_ERROR,
                message: "primary protocol failure".into(),
            }),
        )
        .expect_err("durable abandonment must remain terminal");

        assert!(matches!(
            error.cleanup_cause(),
            Some(HttpError::Quic(QuicError::ConnectionDraining))
        ));
        assert!(matches!(
            error.primary_cause(),
            Some(HttpError::H3Connection { code, message })
                if *code == error::H3_INTERNAL_ERROR && message == "primary protocol failure"
        ));
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());
        assert!(cancelled_outbound_push_streams.is_empty());
    }

    #[test]
    fn sticky_failure_drains_a_durable_abandon_before_it_surfaces() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            record_deferred_abandon(
                &server.deferred_abandons,
                handle,
                &connection.durable_abandon_observed,
            );
            record_deferred_terminal_cleanup_failure(
                &connection.deferred_cleanup,
                QuicError::CancelledReceiveCapacityExhausted { limit: 7 },
            );

            let error = connection
                .surface_deferred_terminal_cleanup_failure()
                .await
                .expect_err("sticky deferred cleanup must remain owner-visible");
            if !matches!(
                &error,
                HttpError::DeferredCleanupTerminal { ref cause }
                    if matches!(
                        cause.as_ref(),
                        HttpError::Quic(
                            QuicError::CancelledReceiveCapacityExhausted { limit: 7 }
                        )
                    )
            ) {
                return Err(format!(
                    "unexpected sticky cleanup classification: {error:?}"
                ));
            }
            if server.deferred_abandons.borrow().contains_key(&handle) {
                return Err("sticky owner path did not drain durable abandonment".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn cancelling_a_contended_control_poll_preserves_the_next_frame() {
        use std::future::Future;
        use std::task::{Context, Waker};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let (config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
                .await
                .unwrap();
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                22,
            );
            let mut bytes = vec![0];
            H3Frame::Settings(vec![]).encode(&mut bytes).unwrap();
            H3Frame::PriorityUpdateRequest {
                stream_id: 4,
                value: vec![],
            }
            .encode(&mut bytes)
            .unwrap();
            H3Frame::MaxPushId(7).encode(&mut bytes).unwrap();
            let last = bytes.pop().unwrap();
            let mut state = UniStreamState::default();
            state.ingest(&bytes, false).unwrap();
            connection
                .process_uni_stream(2, &mut state, false, 2, |_| Ok(false))
                .unwrap();
            connection.uni_stream_states.insert(2, state);
            let held = server.endpoint.acquire().await;
            {
                let mut poll = Box::pin(connection.poll_control_inner());
                assert!(poll
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            drop(held);
            let mut state = connection.uni_stream_states.remove(&2).unwrap();
            assert!(state.settings_seen);
            state.ingest(&[last], false).unwrap();
            connection
                .process_uni_stream(2, &mut state, false, 2, |_| Ok(false))
                .unwrap();
            assert_eq!(connection.peer_max_push_id, Some(7));
            connection.priorities.clear();
            connection.request_methods.insert(0, http::Method::GET);
            connection.record_peer_priority(0, b"u=1");
            for i in 1..=crate::MAX_TRACKED_REQUEST_METHODS as u64 {
                connection.record_peer_priority(4 * i, b"u=7");
            }
            assert_eq!(
                connection.priorities.len(),
                crate::MAX_TRACKED_REQUEST_METHODS
            );
            assert_eq!(connection.priorities[&0], crate::H3Priority::new(1, false));
            let next = 4 * (crate::MAX_TRACKED_REQUEST_METHODS as u64 + 1);
            connection.request_methods.insert(next, http::Method::GET);
            let mut headers = http::HeaderMap::new();
            headers.append("priority", http::HeaderValue::from_static("u=0"));
            headers.append("priority", http::HeaderValue::from_static("i"));
            connection.record_request_priority(next, &headers);
            assert_eq!(
                connection.priorities[&next],
                crate::H3Priority::new(0, true)
            );
            connection.priorities.remove(&0);
            connection
                .process_control_frame(
                    2,
                    H3Frame::PriorityUpdateRequest {
                        stream_id: 0,
                        value: b"u=1".to_vec(),
                    },
                    2,
                    &|_| Ok(true),
                )
                .unwrap();
            assert!(!connection.priorities.contains_key(&0));
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn durable_abandon_without_a_sticky_failure_surfaces_connection_draining() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            connection.request_methods.insert(0, http::Method::GET);
            connection.outbound_push_streams.insert(7, 3);
            connection.cancelled_outbound_push_streams.push(11);
            record_deferred_abandon(
                &server.deferred_abandons,
                handle,
                &connection.durable_abandon_observed,
            );

            let error = connection
                .surface_deferred_terminal_cleanup_failure()
                .await
                .expect_err("drained durable abandonment must stop the owner operation");
            if !matches!(error, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!("unexpected durable-abandon result: {error:?}"));
            }
            if !connection.request_methods.is_empty()
                || !connection.outbound_push_streams.is_empty()
                || !connection.cancelled_outbound_push_streams.is_empty()
            {
                return Err("durable abandonment retained H3 bookkeeping".into());
            }
            if server.deferred_abandons.borrow().contains_key(&handle) {
                return Err("owner path did not drain the durable abandonment".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn listener_first_durable_abandon_remains_owner_visible() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX - 1;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            connection.request_methods.insert(0, http::Method::GET);
            connection.outbound_push_streams.insert(7, 3);
            connection.cancelled_outbound_push_streams.push(11);
            record_deferred_abandon(
                &server.deferred_abandons,
                handle,
                &connection.durable_abandon_observed,
            );

            // Model the listener winning the endpoint lock before the owner
            // resumes. The global queue is consumed, but the weak owner flag
            // must preserve the terminal result locally.
            server.drain_abandoned_connections().await;
            if !server.deferred_abandons.borrow().is_empty()
                || !connection.durable_abandon_observed.get()
            {
                return Err("listener drain did not publish the owner tombstone".into());
            }

            let error = connection
                .surface_deferred_terminal_cleanup_failure()
                .await
                .expect_err("listener-first abandonment must remain owner-visible");
            if !matches!(error, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!("unexpected listener-first result: {error:?}"));
            }
            if !connection.request_methods.is_empty()
                || !connection.outbound_push_streams.is_empty()
                || !connection.cancelled_outbound_push_streams.is_empty()
            {
                return Err("listener-first abandonment retained H3 bookkeeping".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn endpoint_acquisition_drain_releases_owner_bookkeeping() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX - 2;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            connection.request_methods.insert(0, http::Method::GET);
            connection.outbound_push_streams.insert(7, 3);
            connection.cancelled_outbound_push_streams.push(11);
            record_deferred_abandon(
                &server.deferred_abandons,
                handle,
                &connection.durable_abandon_observed,
            );

            // This is the acquisition-side race window: the operation's entry
            // check has already passed, then the fallback appears before the
            // endpoint lock is obtained.
            let error = match connection.acquire_endpoint().await {
                Ok(_) => return Err("acquisition continued after durable abandonment".into()),
                Err(error) => error,
            };
            if !matches!(error, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!("unexpected acquisition-drain result: {error:?}"));
            }
            if !connection.request_methods.is_empty()
                || !connection.outbound_push_streams.is_empty()
                || !connection.cancelled_outbound_push_streams.is_empty()
            {
                return Err("acquisition drain retained H3 bookkeeping".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn endpoint_acquisition_drains_fallback_before_sticky_failure_precedence() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX - 3;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            record_deferred_abandon(
                &server.deferred_abandons,
                handle,
                &connection.durable_abandon_observed,
            );
            record_deferred_terminal_cleanup_failure(
                &connection.deferred_cleanup,
                QuicError::CancelledReceiveCapacityExhausted { limit: 9 },
            );

            let error = match connection.acquire_endpoint().await {
                Ok(_) => return Err("sticky acquisition unexpectedly continued".into()),
                Err(error) => error,
            };
            if !matches!(
                error,
                HttpError::DeferredCleanupTerminal { ref cause }
                    if matches!(
                        cause.as_ref(),
                        HttpError::Quic(
                            QuicError::CancelledReceiveCapacityExhausted { limit: 9 }
                        )
                    )
            ) {
                return Err(format!("unexpected sticky acquisition result: {error:?}"));
            }
            if server.deferred_abandons.borrow().contains_key(&handle) {
                return Err("sticky acquisition returned before draining its fallback".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn timed_acquisition_prefers_a_concurrent_durable_abandon() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX - 4;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            connection.request_methods.insert(0, http::Method::GET);

            let held_endpoint = server.endpoint.acquire().await;
            record_deferred_abandon(
                &server.deferred_abandons,
                handle,
                &connection.durable_abandon_observed,
            );
            let error = match connection.acquire_endpoint_until(Instant::now()).await {
                Ok(_) => return Err("expired acquisition unexpectedly continued".into()),
                Err(error) => error,
            };
            drop(held_endpoint);

            if !matches!(
                error.cleanup_cause(),
                Some(HttpError::Quic(QuicError::ConnectionDraining))
            ) || !matches!(
                error.primary_cause(),
                Some(HttpError::Quic(QuicError::Io(io_error)))
                    if io_error.kind() == io::ErrorKind::TimedOut
            ) {
                return Err(format!(
                    "timed acquisition did not preserve both durable abandonment and the primary timeout: {error:?}"
                ));
            }
            if !connection.request_methods.is_empty() {
                return Err("timed abandonment retained owner bookkeeping".into());
            }
            server.drain_abandoned_connections().await;
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn worker_abandon_publishes_a_live_owner_tombstone() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let handle = u64::MAX - 5;
            let mut connection = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            connection.request_methods.insert(0, http::Method::GET);
            connection.outbound_push_streams.insert(7, 3);

            {
                let mut endpoint = server.endpoint.acquire().await;
                abandon_endpoint_connection_for_live_owner(
                    &mut endpoint,
                    &server.deferred_abandons,
                    handle,
                    &connection.durable_abandon_observed,
                );
            }
            let error = connection
                .surface_deferred_terminal_cleanup_failure()
                .await
                .expect_err("worker abandonment must remain owner-visible");
            if !matches!(error, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!("unexpected worker-abandon result: {error:?}"));
            }
            if !connection.request_methods.is_empty()
                || !connection.outbound_push_streams.is_empty()
            {
                return Err("worker abandonment retained owner bookkeeping".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn every_owner_operation_maps_an_already_reaped_handle_to_connection_draining() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            let missing_handle = u64::MAX - 17;
            let mut owner = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                missing_handle,
            );
            owner.request_methods.insert(0, http::Method::GET);
            owner.outbound_push_streams.insert(7, 3);
            owner.cancelled_outbound_push_streams.push(11);

            let error = owner
                .accept_incoming_bidi()
                .await
                .expect_err("the reaped handle must terminate a non-poll owner operation");
            if !matches!(error, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!("unexpected owner-operation error: {error:?}"));
            }
            if !owner.durable_abandon_observed.get()
                || !owner.request_methods.is_empty()
                || !owner.outbound_push_streams.is_empty()
                || !owner.cancelled_outbound_push_streams.is_empty()
            {
                return Err(
                    "reaped owner handle did not publish and release terminal state".into(),
                );
            }
            let repeated = owner
                .poll()
                .await
                .expect_err("the owner tombstone must remain terminal");
            if !matches!(repeated, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!(
                    "unexpected repeated focused poll error: {repeated:?}"
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn owner_poll_discards_unauthenticated_endpoint_routing_failure() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();

        let server = reactor.spawn_with_result(async move {
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            *server_addr_writer.borrow_mut() = Some(server.local_addr());
            ready_guard.signal();
            let handle = {
                let mut endpoint = server.endpoint.acquire().await;
                accept_endpoint_before(
                    &mut endpoint,
                    Instant::now() + test_phase_timeout(),
                    "server waiting for focused-routing QUIC handshake",
                )
                .await?
            };
            let mut owner = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            let malformed = {
                let endpoint = server.endpoint.acquire().await;
                starfish_quic::unstable_test_hooks::truncated_initial_for_endpoint_connection(
                    &endpoint, handle,
                )
                .map_err(|error| error.to_string())?
            };
            let sender =
                std::net::UdpSocket::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
            sender
                .send_to(&malformed, server.local_addr())
                .map_err(|error| error.to_string())?;

            for _ in 0..3 {
                owner.poll().await.map_err(|error| {
                    format!("unauthenticated datagram reached owner: {error:?}")
                })?;
            }
            let endpoint = server.endpoint.acquire().await;
            if endpoint.connection_state(handle).is_err() {
                return Err("unauthenticated datagram removed the H3 owner connection".into());
            }
            Ok::<(), String>(())
        });

        let client = reactor.spawn_with_result(async move {
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .ok_or_else(|| "server did not publish its address".to_string())?;
            let _connection = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client completing focused-routing QUIC handshake",
            )
            .await?;
            Ok::<(), String>(())
        });

        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }

    #[test]
    fn owner_poll_drive_classification_retries_readiness_and_surfaces_other_failures() {
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Interrupted,
        ] {
            assert!(super::classify_owner_poll_drive_result(Err(QuicError::Io(
                std::io::Error::new(kind, "bounded poll slice"),
            )))
            .is_ok());
        }

        let host_error = super::classify_owner_poll_drive_result(Err(QuicError::Io(
            std::io::Error::other("transient UDP failure"),
        )))
        .unwrap_err();
        assert!(matches!(host_error, HttpError::Quic(QuicError::Io(_))));

        let error = super::classify_owner_poll_drive_result(Err(QuicError::Transport(
            starfish_quic::TransportErrorCode::ProtocolViolation,
            "validated protocol failure".into(),
        )))
        .unwrap_err();
        assert!(matches!(
            error,
            HttpError::Quic(QuicError::Transport(
                starfish_quic::TransportErrorCode::ProtocolViolation,
                _
            ))
        ));
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn failed_terminal_close_publishes_the_live_owner_tombstone() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let client_connected = Rc::new(Cell::new(false));
        let server_client_connected = Rc::clone(&client_connected);
        let server_finished = Rc::new(Cell::new(false));
        let client_server_finished = Rc::clone(&server_finished);

        let server = reactor.spawn_with_result(async move {
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            *server_addr_writer.borrow_mut() = Some(server.local_addr());
            ready_guard.signal();
            let handle = {
                let mut endpoint = server.endpoint.acquire().await;
                accept_endpoint_before(
                    &mut endpoint,
                    Instant::now() + test_phase_timeout(),
                    "server waiting for terminal-close QUIC handshake",
                )
                .await?
            };
            let handshake_deadline = Instant::now() + test_phase_timeout();
            while !server_client_connected.get() {
                if Instant::now() >= handshake_deadline {
                    return Err("client did not finish the terminal-close handshake".into());
                }
                let mut endpoint = server.endpoint.acquire().await;
                match endpoint
                    .drive_connection_with_timeout(
                        handle,
                        &Some(IOTimeout::Duration(Duration::from_millis(10))),
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(QuicError::Io(error))
                        if matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(error) => {
                        return Err(format!(
                            "server handshake drive failed before terminal-close test: {error}"
                        ));
                    }
                }
            }
            let mut owner = super::H3ServerConnection::new(
                server.endpoint.clone(),
                Rc::clone(&server.deferred_abandons),
                handle,
            );
            // Drop this guard before `owner` and `server`, so the client stops
            // waiting before either transport socket disappears.
            let _transport_done_guard = CompletionFlagOnDrop::new(server_finished);
            owner.request_methods.insert(0, http::Method::GET);
            owner.outbound_push_streams.insert(7, 3);
            owner.cancelled_outbound_push_streams.push(11);
            {
                let mut endpoint = server.endpoint.acquire().await;
                starfish_quic::unstable_test_hooks::set_endpoint_connection_next_paced_send_time(
                    &mut endpoint,
                    handle,
                    Instant::now() + Duration::from_millis(200),
                )
                .map_err(|error| error.to_string())?;
            }

            let error = owner
                .terminalize_connection_result::<()>(Err(HttpError::H3Connection {
                    code: error::H3_INTERNAL_ERROR,
                    message: "primary terminal error".into(),
                }))
                .await
                .expect_err("bounded close failure must remain owner-visible");
            if !matches!(
                error.cleanup_cause(),
                Some(HttpError::Quic(QuicError::ConnectionDraining))
            ) || !matches!(
                error.primary_cause(),
                Some(HttpError::H3Connection { code, message })
                    if *code == error::H3_INTERNAL_ERROR && message == "primary terminal error"
            ) {
                return Err(format!("unexpected terminal-close result: {error:?}"));
            }
            if !owner.durable_abandon_observed.get()
                || !owner.request_methods.is_empty()
                || !owner.outbound_push_streams.is_empty()
                || !owner.cancelled_outbound_push_streams.is_empty()
            {
                return Err("failed terminal close did not publish and consume owner state".into());
            }
            {
                let endpoint = server.endpoint.acquire().await;
                if endpoint.connection_state(handle).is_ok() {
                    return Err("failed terminal close retained the endpoint handle".into());
                }
            }
            if server.deferred_abandons.borrow().contains_key(&handle) {
                return Err("failed terminal close retained a stale fallback entry".into());
            }
            let repeated = owner
                .poll()
                .await
                .expect_err("owner tombstone must stop every later operation");
            if !matches!(repeated, HttpError::Quic(QuicError::ConnectionDraining)) {
                return Err(format!("unexpected repeated terminal result: {repeated:?}"));
            }
            drop(owner);
            if server.deferred_abandons.borrow().contains_key(&handle) {
                return Err("owner Drop republished an already-consumed fallback".into());
            }
            Ok::<(), String>(())
        });

        let client = reactor.spawn_with_result(async move {
            let connected_signal = Rc::clone(&client_connected);
            let _setup_done_guard = CompletionFlagOnDrop::new(client_connected);
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .ok_or_else(|| "server did not publish its address".to_string())?;
            let _connection = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client completing terminal-close QUIC handshake",
            )
            .await?;
            connected_signal.set(true);
            let completion_deadline = Instant::now() + test_phase_timeout();
            while !client_server_finished.get() {
                if Instant::now() >= completion_deadline {
                    return Err("server did not finish the terminal-close test".into());
                }
                if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                    return Err("reactor stopped during terminal-close teardown".into());
                }
            }
            Ok::<(), String>(())
        });

        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }

    #[test]
    fn endpoint_invariant_failure_releases_request_and_push_bookkeeping() {
        let mut request_methods = HashMap::from([(0, http::Method::GET), (4, http::Method::POST)]);
        let mut outbound_push_streams = HashMap::from([(2, 7), (3, 11)]);
        let error = QuicError::InternalInvariant {
            reason: "receive lifecycle invariant failed".into(),
        };

        release_terminal_http3_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            quic_cleanup_terminalized_transport(ConnectionState::Connected, &error),
        );
        assert!(request_methods.is_empty());
        assert!(outbound_push_streams.is_empty());

        let mut request_methods = HashMap::from([(0, http::Method::GET), (4, http::Method::POST)]);
        let mut outbound_push_streams = HashMap::from([(2, 7), (3, 11)]);
        release_terminal_http3_bookkeeping(
            &mut request_methods,
            &mut outbound_push_streams,
            quic_cleanup_terminalized_transport(ConnectionState::Draining, &error),
        );
        assert_eq!(request_methods.len(), 2);
        assert_eq!(outbound_push_streams.len(), 2);
    }

    #[test]
    fn cancelled_push_cleanup_preserves_invariant_over_flush_and_stream_error_priority() {
        let invariant = QuicError::InternalInvariant {
            reason: "invariant cleanup failure".into(),
        };
        let stream_error = QuicError::Transport(
            TransportErrorCode::StreamStateError,
            "per-stream cleanup failure".into(),
        );
        let flush_error = HttpError::Quic(QuicError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "flush failure",
        )));
        let error = select_cancelled_push_cleanup_result(
            Some(invariant),
            Some(stream_error),
            Err(flush_error),
        )
        .unwrap_err();
        assert!(error.to_string().contains("invariant cleanup failure"));

        let stream_error = QuicError::Transport(
            TransportErrorCode::StreamStateError,
            "per-stream cleanup failure".into(),
        );
        let flush_error = HttpError::Quic(QuicError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "flush failure",
        )));
        let error =
            select_cancelled_push_cleanup_result(None, Some(stream_error), Err(flush_error))
                .unwrap_err();
        assert!(error.to_string().contains("flush failure"));

        let stream_error = QuicError::Transport(
            TransportErrorCode::StreamStateError,
            "per-stream cleanup failure".into(),
        );
        let error =
            select_cancelled_push_cleanup_result(None, Some(stream_error), Ok(())).unwrap_err();
        assert!(error.to_string().contains("per-stream cleanup failure"));
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn deferred_cleanup_retries_after_receive_capacity_returns() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let capacity_retry_done = reactor.create_event();
        let client_capacity_retry_done = capacity_retry_done.clone();
        let capacity_refusal_observed = reactor.create_event();
        let client_capacity_refusal_observed = capacity_refusal_observed.clone();
        let server_finished = Rc::new(Cell::new(false));
        let client_server_finished = Rc::clone(&server_finished);

        let server = reactor.spawn_with_result(async move {
            // The outer guard releases the peer on setup failures; the inner
            // guard below releases it before an established transport drops.
            let transport_finished = Rc::clone(&server_finished);
            let _setup_done_guard = CompletionFlagOnDrop::new(server_finished);
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let result = async {
                let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                    .await
                    .map_err(|error| error.to_string())?;
                *server_addr_writer.borrow_mut() = Some(server.local_addr());
                ready_guard.signal();
                let accept_deadline = Instant::now() + test_phase_timeout();
                let handle = {
                    let mut endpoint = server.endpoint.acquire().await;
                    accept_endpoint_before(
                        &mut endpoint,
                        accept_deadline,
                        "server waiting for the QUIC handshake",
                    )
                    .await?
                };
                let mut connection = super::H3ServerConnection::new(
                    server.endpoint.clone(),
                    Rc::clone(&server.deferred_abandons),
                    handle,
                );
                let connection_handle = connection.handle;
                // Drop the completion guard before `connection` and `server`,
                // so the peer stops driving before their UDP socket disappears.
                let _transport_done_guard = CompletionFlagOnDrop::new(transport_finished);
                connection
                    .open_control_stream()
                    .await
                    .map_err(|error| error.to_string())?;

                let capacity_release_deadline = Instant::now() + test_phase_timeout();
                let capacity_release_stream_id = loop {
                    if let Some(stream_id) = connection
                        .accept_incoming_bidi()
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        break stream_id;
                    }
                    if Instant::now() >= capacity_release_deadline {
                        return Err(
                            "server timed out waiting for the capacity-release stream".into()
                        );
                    }
                    connection.poll().await.map_err(|error| error.to_string())?;
                };
                {
                    let mut endpoint = connection
                        .acquire_endpoint()
                        .await
                        .map_err(|error| error.to_string())?;
                    // Leave one real ledger slot, consume it by abandoning this
                    // live receive half, and let the peer FIN below release it
                    // through the production final-size path. No post-refusal
                    // test hook mutation is allowed to make the retry succeed.
                    starfish_quic::unstable_test_hooks::preload_endpoint_cancelled_receive_capacity(
                        &mut endpoint,
                        connection_handle,
                        1,
                    )
                    .map_err(|error| error.to_string())?;
                    if !endpoint
                        .abandon_stream(
                            connection_handle,
                            capacity_release_stream_id,
                            error::H3_REQUEST_CANCELLED,
                        )
                        .map_err(|error| error.to_string())?
                    {
                        return Err(
                            "capacity-release stream did not reserve the final ledger slot".into(),
                        );
                    }
                }

                let retry_stream_deadline = Instant::now() + test_phase_timeout();
                let retry_stream_id = loop {
                    if let Some(stream_id) = connection
                        .accept_incoming_bidi()
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        break stream_id;
                    }
                    if Instant::now() >= retry_stream_deadline {
                        return Err("server timed out waiting for the cleanup-retry stream".into());
                    }
                    connection.poll().await.map_err(|error| error.to_string())?;
                };
                connection.schedule_deferred_cleanup(
                    None,
                    vec![(retry_stream_id, error::H3_REQUEST_CANCELLED)],
                    false,
                );
                let refusal_deadline = Instant::now() + test_phase_timeout();
                loop {
                    if connection
                        .deferred_cleanup
                        .borrow()
                        .retryable_stream_cleanup_refusals
                        > 0
                    {
                        break;
                    }
                    if Instant::now() >= refusal_deadline {
                        return Err(
                            "deferred cleanup did not observe the forced capacity refusal".into(),
                        );
                    }
                    if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                        return Err(
                            "reactor stopped while waiting for cleanup capacity refusal".into()
                        );
                    }
                }
                capacity_refusal_observed.signal();
                let retry_completion_deadline = Instant::now() + test_phase_timeout();
                loop {
                    let cleanup_complete = {
                        let pending = connection.deferred_cleanup.borrow();
                        !pending.scheduled
                            && pending.stream_resets.is_empty()
                            && pending.terminal_failure.is_none()
                    };
                    if cleanup_complete {
                        break;
                    }
                    if Instant::now() >= retry_completion_deadline {
                        return Err(
                            "deferred cleanup did not complete after capacity became available"
                                .into(),
                        );
                    }
                    if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                        return Err("reactor stopped while waiting for cleanup retry".into());
                    }
                }
                {
                    let endpoint = connection
                        .acquire_endpoint()
                        .await
                        .map_err(|error| error.to_string())?;
                    if !endpoint
                        .is_stream_active(connection_handle, retry_stream_id)
                        .map_err(|error| error.to_string())?
                        || endpoint
                            .is_stream_receive_active(connection_handle, retry_stream_id)
                            .map_err(|error| error.to_string())?
                    {
                        return Err(
                            "retried cleanup did not terminalize only the receive half".into()
                        );
                    }
                }
                capacity_retry_done.signal();
                Ok::<(), String>(())
            }
            .await;
            result
        });

        let client = reactor.spawn_with_result(async move {
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| "server failed before publishing its address".to_string())?;
            let mut quic = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client waiting for the QUIC handshake",
            )
            .await?;
            let capacity_release_stream_id =
                quic.open_bidi_stream().map_err(|error| error.to_string())?;
            if quic
                .stream_send(capacity_release_stream_id, b"x", false)
                .map_err(|error| error.to_string())?
                != 1
            {
                return Err("client did not queue the capacity-release stream byte".into());
            }
            let retry_stream_id = quic.open_bidi_stream().map_err(|error| error.to_string())?;
            if quic
                .stream_send(retry_stream_id, b"x", false)
                .map_err(|error| error.to_string())?
                != 1
            {
                return Err("client did not queue the cleanup-retry stream byte".into());
            }
            quic.flush().await.map_err(|error| error.to_string())?;
            client_capacity_refusal_observed.cooperative_wait().await;
            if quic
                .stream_send(capacity_release_stream_id, &[], true)
                .map_err(|error| error.to_string())?
                != 0
            {
                return Err("client FIN unexpectedly accepted payload bytes".into());
            }
            quic.flush().await.map_err(|error| error.to_string())?;
            client_capacity_retry_done.cooperative_wait().await;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !client_server_finished.get() {
                poll_quic_before(
                    &mut quic,
                    teardown_deadline,
                    "client waiting for the capacity-retry server to finish",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn endpoint_reader_and_deferred_cleanup_surface_terminal_transport_state() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let server_finished = Rc::new(Cell::new(false));
        let client_server_finished = Rc::clone(&server_finished);

        let server = reactor.spawn_with_result(async move {
            let transport_finished = Rc::clone(&server_finished);
            let _setup_done_guard = CompletionFlagOnDrop::new(server_finished);
            let ready_guard = SignalEventOnDrop::new(server_ready);
            async {
                let server =
                    super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                        .await
                        .map_err(|error| error.to_string())?;
                *server_addr_writer.borrow_mut() = Some(server.local_addr());
                ready_guard.signal();
                let handle = {
                    let mut endpoint = server.endpoint.acquire().await;
                    accept_endpoint_before(
                        &mut endpoint,
                        Instant::now() + test_phase_timeout(),
                        "server waiting for the terminal-state QUIC handshake",
                    )
                    .await?
                };
                let mut connection = super::H3ServerConnection::new(
                    server.endpoint.clone(),
                    Rc::clone(&server.deferred_abandons),
                    handle,
                );
                let connection_handle = connection.handle;
                let _transport_done_guard = CompletionFlagOnDrop::new(transport_finished);
                connection
                    .open_control_stream()
                    .await
                    .map_err(|error| error.to_string())?;

                let stream_deadline = Instant::now() + test_phase_timeout();
                let stream_id = loop {
                    if let Some(stream_id) = connection
                        .accept_incoming_bidi()
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        break stream_id;
                    }
                    if Instant::now() >= stream_deadline {
                        return Err("server timed out waiting for the request reset stream".into());
                    }
                    connection.poll().await.map_err(|error| error.to_string())?;
                };
                {
                    let mut endpoint = connection
                        .acquire_endpoint()
                        .await
                        .map_err(|error| error.to_string())?;
                    if !matches!(
                        endpoint.stream_recv(connection_handle, stream_id, &mut []),
                        Err(QuicError::StreamReset(error::H3_REQUEST_CANCELLED))
                    ) {
                        return Err("endpoint did not expose the peer reset".into());
                    }
                    if !endpoint
                        .is_stream_active(connection_handle, stream_id)
                        .map_err(|error| error.to_string())?
                        || endpoint
                            .is_stream_receive_active(connection_handle, stream_id)
                            .map_err(|error| error.to_string())?
                    {
                        return Err(
                            "test did not preserve active transport state with a terminal receive half"
                                .into(),
                        );
                    }
                }

                let read_error = match connection.read_request(stream_id).await {
                    Ok(_) => return Err("endpoint reader unexpectedly succeeded".into()),
                    Err(error) => error,
                };
                if !matches!(
                    read_error,
                    HttpError::H3Stream {
                        code: error::H3_REQUEST_CANCELLED,
                        ..
                    }
                ) {
                    return Err(format!("unexpected endpoint-reader error: {read_error:?}"));
                }

                connection
                    .request_methods
                    .insert(stream_id, http::Method::GET);
                connection
                    .request_methods
                    .insert(stream_id + 4, http::Method::POST);
                connection.outbound_push_streams.insert(7, stream_id + 2);
                {
                    let mut endpoint = connection
                        .acquire_endpoint()
                        .await
                        .map_err(|error| error.to_string())?;
                    starfish_quic::unstable_test_hooks::force_endpoint_data_received_without_final_size(
                        &mut endpoint,
                        connection_handle,
                        stream_id,
                    )
                    .map_err(|error| error.to_string())?;
                }
                connection.schedule_deferred_cleanup(
                    None,
                    vec![(stream_id, error::H3_REQUEST_CANCELLED)],
                    false,
                );

                let cleanup_deadline = Instant::now() + test_phase_timeout();
                loop {
                    if connection
                        .deferred_cleanup
                        .borrow()
                        .terminal_failure
                        .is_some()
                    {
                        break;
                    }
                    if Instant::now() >= cleanup_deadline {
                        return Err(
                            "deferred cleanup did not publish its terminal failure".into(),
                        );
                    }
                    if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                        return Err("reactor stopped while waiting for deferred cleanup".into());
                    }
                }
                if !connection.durable_abandon_observed.get() {
                    return Err("terminal cleanup did not set the owner tombstone".into());
                }

                connection.cancelled_outbound_push_streams.push(11);
                let cleanup_error = connection
                    .terminalize_connection_result::<()>(Err(HttpError::H3Connection {
                        code: error::H3_INTERNAL_ERROR,
                        message: "secondary terminalization result".into(),
                    }))
                    .await
                    .expect_err(
                        "connection terminalization must recheck deferred cleanup after its wait",
                    );
                if !matches!(
                    &cleanup_error,
                    HttpError::DeferredCleanupTerminal { cause }
                        if matches!(
                            cause.as_ref(),
                            HttpError::Quic(QuicError::InternalInvariant { reason })
                                if reason.contains("DataRecvd without a final size")
                        )
                ) {
                    return Err(format!(
                        "unexpected deferred-cleanup terminal error: {cleanup_error:?}"
                    ));
                }
                if !connection.request_methods.is_empty()
                    || !connection.outbound_push_streams.is_empty()
                    || !connection.cancelled_outbound_push_streams.is_empty()
                {
                    return Err(
                        "terminal deferred cleanup retained request/push bookkeeping".into(),
                    );
                }
                let repeated = connection
                    .poll()
                    .await
                    .expect_err("deferred terminal cleanup failure must stay sticky");
                if !matches!(
                    &repeated,
                    HttpError::DeferredCleanupTerminal { cause }
                        if matches!(
                            cause.as_ref(),
                            HttpError::Quic(QuicError::InternalInvariant { reason })
                                if reason.contains("DataRecvd without a final size")
                        )
                ) {
                    return Err(format!(
                        "sticky deferred cleanup changed classification: {repeated:?}"
                    ));
                }
                if connection.deferred_cleanup.borrow().scheduled {
                    return Err(
                        "sticky terminal cleanup failure allowed another worker to spawn".into(),
                    );
                }
                Ok::<(), String>(())
            }
            .await
        });

        let client = reactor.spawn_with_result(async move {
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| "server failed before publishing its address".to_string())?;
            let mut quic = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client waiting for the terminal-state QUIC handshake",
            )
            .await?;
            let reset_stream_id = quic.open_bidi_stream().map_err(|error| error.to_string())?;
            quic.cancel_stream(reset_stream_id, error::H3_REQUEST_CANCELLED)
                .map_err(|error| error.to_string())?;
            quic.flush().await.map_err(|error| error.to_string())?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !client_server_finished.get() {
                poll_quic_before(
                    &mut quic,
                    teardown_deadline,
                    "client driving the request reset",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn deferred_cleanup_capacity_retry_expiry_is_sticky_and_abandons_connection() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let server_finished = Rc::new(Cell::new(false));
        let client_server_finished = Rc::clone(&server_finished);

        let server = reactor.spawn_with_result(async move {
            let transport_finished = Rc::clone(&server_finished);
            let _setup_done_guard = CompletionFlagOnDrop::new(server_finished);
            let ready_guard = SignalEventOnDrop::new(server_ready);
            async {
                let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                    .await
                    .map_err(|error| error.to_string())?;
                *server_addr_writer.borrow_mut() = Some(server.local_addr());
                ready_guard.signal();
                let handle = {
                    let mut endpoint = server.endpoint.acquire().await;
                    accept_endpoint_before(
                        &mut endpoint,
                        Instant::now() + test_phase_timeout(),
                        "server waiting for the retry-expiry QUIC handshake",
                    )
                    .await?
                };
                let mut connection = super::H3ServerConnection::new(
                    server.endpoint.clone(),
                    Rc::clone(&server.deferred_abandons),
                    handle,
                );
                let connection_handle = connection.handle;
                let _transport_done_guard = CompletionFlagOnDrop::new(transport_finished);
                connection
                    .open_control_stream()
                    .await
                    .map_err(|error| error.to_string())?;

                let stream_deadline = Instant::now() + test_phase_timeout();
                let stream_id = loop {
                    if let Some(stream_id) = connection
                        .accept_incoming_bidi()
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        break stream_id;
                    }
                    if Instant::now() >= stream_deadline {
                        return Err("server timed out waiting for the expiry stream".into());
                    }
                    connection.poll().await.map_err(|error| error.to_string())?;
                };
                {
                    let mut endpoint = connection
                        .acquire_endpoint()
                        .await
                        .map_err(|error| error.to_string())?;
                    starfish_quic::unstable_test_hooks::preload_endpoint_cancelled_receive_capacity(
                        &mut endpoint,
                        connection_handle,
                        0,
                    )
                    .map_err(|error| error.to_string())?;
                }
                connection
                    .deferred_cleanup
                    .borrow_mut()
                    .stream_cleanup_retry_budget = Duration::from_millis(40);
                connection.request_methods = HashMap::from([
                    (stream_id, http::Method::GET),
                    (stream_id + 4, http::Method::POST),
                ]);
                connection.outbound_push_streams = HashMap::from([(7, stream_id + 2)]);
                connection
                    .cancelled_outbound_push_streams
                    .push(stream_id + 6);
                connection.schedule_deferred_cleanup(
                    None,
                    vec![(stream_id, error::H3_REQUEST_CANCELLED)],
                    false,
                );

                let expiry_deadline = Instant::now() + test_phase_timeout();
                loop {
                    if connection
                        .deferred_cleanup
                        .borrow()
                        .terminal_failure
                        .is_some()
                    {
                        break;
                    }
                    if Instant::now() >= expiry_deadline {
                        return Err("capacity retry did not expire".into());
                    }
                    if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                        return Err("reactor stopped while waiting for retry expiry".into());
                    }
                }
                if connection
                    .deferred_cleanup
                    .borrow()
                    .retryable_stream_cleanup_refusals
                    == 0
                {
                    return Err("worker expired without observing a capacity refusal".into());
                }
                for attempt in 0..2 {
                    let surfaced = connection
                        .poll()
                        .await
                        .expect_err("retry expiry must remain sticky for the owner");
                    if !matches!(
                        &surfaced,
                        HttpError::DeferredCleanupTerminal { cause }
                            if matches!(
                            cause.as_ref(),
                            HttpError::Quic(
                                QuicError::CancelledReceiveCapacityExhausted { .. }
                            )
                        )
                    ) {
                        return Err(format!(
                            "retry expiry changed classification on attempt {attempt}: {surfaced:?}"
                        ));
                    }
                }
                if !connection.request_methods.is_empty()
                    || !connection.outbound_push_streams.is_empty()
                    || !connection.cancelled_outbound_push_streams.is_empty()
                {
                    return Err("sticky retry expiry retained H3 bookkeeping".into());
                }

                let removal_deadline = Instant::now() + test_phase_timeout();
                loop {
                    let endpoint = server.endpoint.acquire().await;
                    if endpoint.connection_state(connection_handle).is_err() {
                        break;
                    }
                    drop(endpoint);
                    if Instant::now() >= removal_deadline {
                        return Err(
                            "expired cleanup retained the endpoint connection without external draining"
                                .into(),
                        );
                    }
                    if !cooperative_sleep_interruptible(Duration::from_millis(1)).await {
                        return Err("reactor stopped while waiting for endpoint removal".into());
                    }
                }
                // Retry expiry publishes the sticky error before the worker
                // reacquires the endpoint to abandon the connection.
                if !connection.durable_abandon_observed.get() {
                    return Err("endpoint removal did not set the owner tombstone".into());
                }
                if server
                    .deferred_abandons
                    .borrow()
                    .contains_key(&connection_handle)
                {
                    return Err("worker left a redundant deferred-abandon entry".into());
                }
                Ok::<(), String>(())
            }
            .await
        });

        let client = reactor.spawn_with_result(async move {
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| "server failed before publishing its address".to_string())?;
            let mut quic = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client waiting for the retry-expiry QUIC handshake",
            )
            .await?;
            let stream_id = quic.open_bidi_stream().map_err(|error| error.to_string())?;
            if quic
                .stream_send(stream_id, b"x", false)
                .map_err(|error| error.to_string())?
                != 1
            {
                return Err("client did not queue the expiry stream byte".into());
            }
            quic.flush().await.map_err(|error| error.to_string())?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !client_server_finished.get() {
                poll_quic_before(
                    &mut quic,
                    teardown_deadline,
                    "client driving the retry-expiry connection",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn cancelled_push_cleanup_surfaces_endpoint_invariant_failure() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let server_finished = Rc::new(Cell::new(false));
        let client_server_finished = Rc::clone(&server_finished);

        let server = reactor.spawn_with_result(async move {
            let transport_finished = Rc::clone(&server_finished);
            let _setup_done_guard = CompletionFlagOnDrop::new(server_finished);
            let ready_guard = SignalEventOnDrop::new(server_ready);
            async {
                let server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                    .await
                    .map_err(|error| error.to_string())?;
                *server_addr_writer.borrow_mut() = Some(server.local_addr());
                ready_guard.signal();
                let handle = {
                    let mut endpoint = server.endpoint.acquire().await;
                    accept_endpoint_before(
                        &mut endpoint,
                        Instant::now() + test_phase_timeout(),
                        "server waiting for the cancelled-push QUIC handshake",
                    )
                    .await?
                };
                let mut connection = super::H3ServerConnection::new(
                    server.endpoint.clone(),
                    Rc::clone(&server.deferred_abandons),
                    handle,
                );
                let connection_handle = connection.handle;
                let _transport_done_guard = CompletionFlagOnDrop::new(transport_finished);
                connection
                    .open_control_stream()
                    .await
                    .map_err(|error| error.to_string())?;

                let stream_deadline = Instant::now() + test_phase_timeout();
                let stream_id = loop {
                    if let Some(stream_id) = connection
                        .accept_incoming_bidi()
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        break stream_id;
                    }
                    if Instant::now() >= stream_deadline {
                        return Err("server timed out waiting for the cancelled push stream".into());
                    }
                    connection.poll().await.map_err(|error| error.to_string())?;
                };

                {
                    let mut endpoint = connection
                        .acquire_endpoint()
                        .await
                        .map_err(|error| error.to_string())?;
                    starfish_quic::unstable_test_hooks::force_endpoint_data_received_without_final_size(
                        &mut endpoint,
                        connection_handle,
                        stream_id,
                    )
                    .map_err(|error| error.to_string())?;
                }
                connection
                    .request_methods
                    .insert(stream_id, http::Method::GET);
                connection.outbound_push_streams.insert(7, stream_id);
                connection.cancelled_outbound_push_streams.push(stream_id);

                let error = connection
                    .poll_control_inner()
                    .await
                    .expect_err("cancelled push cleanup must surface the invariant failure");
                if !matches!(
                    error,
                    HttpError::Quic(QuicError::InternalInvariant { ref reason })
                        if reason.contains("DataRecvd without a final size")
                ) {
                    return Err(format!(
                        "cancelled push cleanup changed terminal classification: {error:?}"
                    ));
                }
                if !connection.request_methods.is_empty()
                    || !connection.outbound_push_streams.is_empty()
                {
                    return Err(
                        "cancelled push invariant failure retained HTTP/3 bookkeeping".into(),
                    );
                }
                Ok::<(), String>(())
            }
            .await
        });

        let client = reactor.spawn_with_result(async move {
            client_ready.cooperative_wait().await;
            let addr = server_addr
                .borrow()
                .as_ref()
                .copied()
                .ok_or_else(|| "server failed before publishing its address".to_string())?;
            let mut quic = connect_quic_before(
                addr,
                client_config,
                Instant::now() + test_phase_timeout(),
                "client waiting for the cancelled-push QUIC handshake",
            )
            .await?;
            let stream_id = quic.open_bidi_stream().map_err(|error| error.to_string())?;
            quic.stream_send(stream_id, b"request", false)
                .map_err(|error| error.to_string())?;
            quic.flush().await.map_err(|error| error.to_string())?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !client_server_finished.get() {
                poll_quic_before(
                    &mut quic,
                    teardown_deadline,
                    "client driving the cancelled-push invariant regression",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }

    #[test]
    fn post_lock_send_budget_uses_the_current_instant() {
        let before_lock = Instant::now();
        let deadline = before_lock + Duration::from_millis(10);

        assert_eq!(
            super::H3ServerConnection::remaining_send_time_at(deadline, before_lock).unwrap(),
            Duration::from_millis(10)
        );
        assert!(super::H3ServerConnection::remaining_send_time_at(deadline, deadline).is_err());
    }

    #[test]
    fn committed_stream_send_wins_the_deadline_boundary() {
        let deadline = Instant::now();
        let after_deadline = deadline + Duration::from_millis(1);

        assert!(super::H3ServerConnection::stream_send_completed_at(
            8,
            8,
            deadline,
            after_deadline,
        )
        .unwrap());
        assert!(super::H3ServerConnection::stream_send_completed_at(
            7,
            8,
            deadline,
            after_deadline,
        )
        .is_err());
    }

    #[test]
    fn shutdown_during_endpoint_backoff_reports_local_shutdown() {
        let reactor = Reactor::new();
        let wait =
            reactor.spawn_with_result(super::wait_for_endpoint_retry(Duration::from_secs(30)));
        let shutdown = reactor.spawn_with_result(async {
            starfish_reactor::reactor::cooperative_yield().await;
            Reactor::with_local(Reactor::request_terminal_shutdown);
        });
        reactor.run();
        shutdown.unwrap_result();
        assert!(matches!(
            wait.unwrap_result(),
            Err(HttpError::Quic(QuicError::ReactorShutdown))
        ));
    }

    #[test]
    fn accept_idle_backoff_is_reserved_for_zero_progress_slices() {
        let current = Duration::from_millis(8);
        let maximum = Duration::from_millis(32);
        assert_eq!(
            accept_idle_backoff_after_drive(true, current, maximum),
            (None, ENDPOINT_ZERO_PROGRESS_DELAY)
        );
        assert_eq!(
            accept_idle_backoff_after_drive(false, current, maximum),
            (Some(current), Duration::from_millis(16))
        );
        assert_eq!(
            accept_idle_backoff_after_drive(false, maximum, maximum),
            (Some(maximum), maximum)
        );
    }

    #[test]
    fn accept_timing_configuration_is_bounded_before_deadline_projection() {
        assert_eq!(
            bounded_endpoint_accept_timing(Duration::ZERO),
            Duration::from_millis(1)
        );
        assert_eq!(
            bounded_endpoint_accept_timing(Duration::from_millis(17)),
            Duration::from_millis(17)
        );
        assert_eq!(
            bounded_endpoint_accept_timing(Duration::MAX),
            MAX_ENDPOINT_ACCEPT_TIMING
        );
    }

    #[test]
    fn accept_timing_setters_store_the_bounded_public_configuration() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (server_config, _) = make_configs();
            let mut server = super::H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;

            for (input, expected) in [
                (Duration::ZERO, Duration::from_millis(1)),
                (Duration::from_millis(17), Duration::from_millis(17)),
                (Duration::MAX, MAX_ENDPOINT_ACCEPT_TIMING),
            ] {
                server.set_accept_drive_slice(input);
                if server.endpoint_accept_drive_slice != expected {
                    return Err(format!(
                        "accept drive slice stored {:?}, expected {expected:?}",
                        server.endpoint_accept_drive_slice
                    ));
                }
                server.set_accept_idle_backoff(input);
                if server.endpoint_accept_idle_backoff != expected {
                    return Err(format!(
                        "accept idle backoff stored {:?}, expected {expected:?}",
                        server.endpoint_accept_idle_backoff
                    ));
                }
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn deferred_abandon_intent_is_durable_and_deduplicated() {
        let deferred = Rc::new(RefCell::new(HashMap::new()));
        let owner_seven = Rc::new(Cell::new(false));
        let owner_eleven = Rc::new(Cell::new(false));

        record_deferred_abandon(&deferred, 7, &owner_seven);
        record_deferred_abandon(&deferred, 7, &owner_seven);
        record_deferred_abandon(&deferred, 11, &owner_eleven);

        let deferred = deferred.borrow();
        assert_eq!(deferred.len(), 2);
        assert!(deferred.contains_key(&7));
        assert!(deferred.contains_key(&11));
    }

    #[test]
    fn stream_only_cleanup_timeout_does_not_abandon_the_connection() {
        let mut pending = DeferredEndpointCleanup::default();
        pending
            .stream_resets
            .insert(7, super::StreamCleanup::Reset(0x10c));
        assert_eq!(
            deferred_cleanup_timeout_action(true, &pending),
            DeferredCleanupTimeoutAction::RetryStreamResets
        );

        pending.close = Some((0x102, b"protocol error".to_vec()));
        assert_eq!(
            deferred_cleanup_timeout_action(true, &pending),
            DeferredCleanupTimeoutAction::RecordConnectionAbandon
        );
        pending.close = None;
        pending.abandon_connection = true;
        assert_eq!(
            deferred_cleanup_timeout_action(true, &pending),
            DeferredCleanupTimeoutAction::RecordConnectionAbandon
        );
        pending.terminal_failure =
            Some(QuicError::CancelledReceiveCapacityExhausted { limit: 1024 });
        assert_eq!(
            deferred_cleanup_timeout_action(true, &pending),
            DeferredCleanupTimeoutAction::RetryTerminalAbandon
        );
        pending.terminal_failure = None;
        pending.abandon_connection = false;
        assert_eq!(
            deferred_cleanup_timeout_action(false, &pending),
            DeferredCleanupTimeoutAction::RecordConnectionAbandon
        );

        pending.stream_resets.clear();
        assert_eq!(
            deferred_cleanup_timeout_action(true, &pending),
            DeferredCleanupTimeoutAction::Complete
        );
    }

    #[test]
    fn retryable_deferred_stream_cleanup_refusal_preserves_reset_intent() {
        let capacity_error = QuicError::CancelledReceiveCapacityExhausted { limit: 1024 };
        assert!(stream_cleanup_refusal_is_retryable(&capacity_error));
        assert!(!stream_cleanup_refusal_is_retryable(
            &QuicError::ConnectionDraining
        ));

        let mut pending = DeferredEndpointCleanup::default();
        for intent in [
            super::StreamCleanup::StopRequestBody,
            super::StreamCleanup::Reset(error::H3_REQUEST_CANCELLED),
            super::StreamCleanup::Reset(error::H3_NO_ERROR),
            super::StreamCleanup::StopRequestBody,
        ] {
            pending.queue_stream_cleanup(7, intent);
        }
        assert_eq!(
            pending.stream_resets.get(&7),
            Some(&super::StreamCleanup::Reset(error::H3_REQUEST_CANCELLED))
        );
        assert!(pending.terminal_failure.is_none());
        assert!(!pending.abandon_connection);
    }

    #[test]
    fn deferred_stream_cleanup_retry_backoff_is_exponential_and_capped() {
        let (first_delay, mut next_delay) =
            deferred_cleanup_retry_backoff(ENDPOINT_ZERO_PROGRESS_DELAY);
        assert_eq!(first_delay, ENDPOINT_ZERO_PROGRESS_DELAY);
        assert_eq!(next_delay, ENDPOINT_ZERO_PROGRESS_DELAY * 2);

        for _ in 0..16 {
            let (delay, next) = deferred_cleanup_retry_backoff(next_delay);
            assert!(delay <= MAX_ENDPOINT_ZERO_PROGRESS_DELAY);
            assert!(next >= delay);
            next_delay = next;
        }
        assert_eq!(next_delay, MAX_ENDPOINT_ZERO_PROGRESS_DELAY);
        assert_eq!(
            deferred_cleanup_retry_backoff(next_delay),
            (
                MAX_ENDPOINT_ZERO_PROGRESS_DELAY,
                MAX_ENDPOINT_ZERO_PROGRESS_DELAY
            )
        );
    }

    #[test]
    fn deferred_cleanup_retries_drive_errors_while_all_close_failures_publish() {
        let timeout = QuicError::Io(io::Error::new(io::ErrorKind::TimedOut, "cleanup slice"));
        assert!(!deferred_cleanup_error_requires_connection_abandon(
            &timeout
        ));
        assert!(!deferred_cleanup_error_requires_connection_abandon(
            &QuicError::Io(io::Error::other("transient host UDP failure"))
        ));
        assert!(!deferred_cleanup_error_requires_connection_abandon(
            &QuicError::UnauthenticatedDatagram {
                source: Box::new(QuicError::InvalidPacket("untrusted noise".into())),
            }
        ));
        assert!(deferred_cleanup_error_requires_connection_abandon(
            &QuicError::InvalidPacket("local packet construction failed".into())
        ));
        assert!(deferred_cleanup_error_requires_connection_abandon(
            &QuicError::ConnectionDraining
        ));

        let started = Instant::now();
        let mut retry = DeferredStreamCleanupRetry::with_budget(
            started,
            Duration::from_millis(10),
            QuicError::CancelledReceiveCapacityExhausted { limit: 1024 },
        );
        let original_deadline = retry.deadline;
        assert!(classify_deferred_cleanup_progress_error(
            Some(&mut retry),
            QuicError::Io(io::Error::other("intermittent host UDP failure")),
        )
        .is_none());
        assert_eq!(retry.deadline, original_deadline);
        assert!(matches!(
            retry.expired_error(original_deadline),
            Some(QuicError::Io(ref error))
                if error.kind() == io::ErrorKind::Other
                    && error.to_string() == "intermittent host UDP failure"
        ));
        assert!(matches!(
            classify_deferred_cleanup_progress_error(
                Some(&mut retry),
                QuicError::ConnectionDraining,
            ),
            Some(QuicError::ConnectionDraining)
        ));

        let pending = Rc::new(RefCell::new(DeferredEndpointCleanup::default()));
        record_deferred_close_failure(
            &pending,
            QuicError::Io(io::Error::new(io::ErrorKind::TimedOut, "close slice")),
        );
        assert!(matches!(
            pending.borrow().terminal_failure,
            Some(QuicError::Io(ref error)) if error.kind() == io::ErrorKind::TimedOut
        ));

        let fatal_pending = Rc::new(RefCell::new(DeferredEndpointCleanup::default()));
        record_deferred_close_failure(
            &fatal_pending,
            QuicError::InvalidFrame("fatal deferred close failure".into()),
        );
        assert!(matches!(
            fatal_pending.borrow().terminal_failure,
            Some(QuicError::InvalidFrame(ref reason))
                if reason == "fatal deferred close failure"
        ));
    }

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

    fn assert_h3_message_error(error: HttpError, text: &str) {
        match error {
            HttpError::H3Stream {
                code: crate::h3::error::H3_MESSAGE_ERROR,
                message,
            } => assert!(
                message.contains(text),
                "{message:?} did not contain {text:?}"
            ),
            other => panic!("expected HTTP/3 message error, got {other:?}"),
        }
    }

    #[test]
    fn force_h3_alpn_overrides_existing_protocols() {
        let mut protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        force_h3_alpn(&mut protocols);
        assert_eq!(protocols, vec![b"h3".to_vec()]);
    }

    #[test]
    fn connect_request_uses_only_method_and_authority_pseudo_headers() {
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri("example.com:443")
            .body(Vec::new())
            .unwrap();
        let headers = super::request_into_h3_headers(&request).unwrap();

        assert!(headers
            .iter()
            .any(|(name, value)| name == ":authority" && value == "example.com:443"));
        assert!(!headers.iter().any(|(name, _)| name == ":scheme"));
        assert!(!headers.iter().any(|(name, _)| name == ":path"));
        let buffered = request_from_h3_parts(headers, Vec::new()).unwrap();
        assert_eq!(buffered.method(), http::Method::CONNECT);
        assert!(buffered.body().is_empty());
    }

    #[test]
    fn cancel_push_ids_are_bounded_by_the_advertised_maximum() {
        validate_cancel_push_id(Some(2), 0).unwrap();
        validate_cancel_push_id(Some(2), 2).unwrap();
        assert!(validate_cancel_push_id(Some(2), 3).is_err());
        ensure_outbound_push_capacity(MAX_OUTBOUND_PUSHES - 1).unwrap();
        assert!(ensure_outbound_push_capacity(MAX_OUTBOUND_PUSHES).is_err());
    }

    #[test]
    fn inbound_authority_reconstructs_the_same_uri_from_host_or_pseudo_header() {
        for name in [":authority", "host"] {
            let request = request_from_h3_parts(
                vec![
                    (":method".into(), "GET".into()),
                    (":scheme".into(), "https".into()),
                    (":path".into(), "/index?q=1".into()),
                    (name.into(), "[::1]:8443".into()),
                ],
                Vec::new(),
            )
            .unwrap();
            assert_eq!(request.uri().to_string(), "https://[::1]:8443/index?q=1");
        }
    }

    #[test]
    fn options_asterisk_keeps_the_server_authority() {
        for name in [":authority", "host"] {
            let request = request_from_h3_parts(
                vec![
                    (":method".into(), "OPTIONS".into()),
                    (":scheme".into(), "https".into()),
                    (":path".into(), "*".into()),
                    (name.into(), "example.test".into()),
                ],
                Vec::new(),
            )
            .unwrap();
            assert_eq!(request.uri(), "*");
            assert_eq!(request.headers().get_all("host").iter().count(), 1);
            assert_eq!(request.headers()["host"], "example.test");
        }
    }

    #[test]
    fn request_from_h3_parts_rejects_invalid_method() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "BAD METHOD".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "invalid method");
    }

    #[test]
    fn request_from_h3_parts_rejects_invalid_uri() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "bad path".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "invalid URI");
    }

    #[test]
    fn request_from_h3_parts_rejects_invalid_header_name() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/".into()),
                ("bad header".into(), "value".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn request_from_h3_parts_rejects_connection_fields_and_invalid_te() {
        for (name, value) in [
            ("connection", "close"),
            ("proxy-connection", "close"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "websocket"),
            ("te", "gzip"),
        ] {
            let err = request_from_h3_parts(
                vec![
                    (":method".into(), "GET".into()),
                    (":scheme".into(), "https".into()),
                    (":authority".into(), "example.com".into()),
                    (":path".into(), "/".into()),
                    (name.into(), value.into()),
                ],
                Vec::new(),
            )
            .unwrap_err();

            assert_h3_message_error(err, "H3_MESSAGE_ERROR");
        }

        let request = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/".into()),
                ("te".into(), "trailers".into()),
            ],
            Vec::new(),
        )
        .unwrap();
        assert_eq!(request.version(), http::Version::HTTP_3);
        assert_eq!(request.headers()["te"], "trailers");
    }

    #[test]
    fn request_from_h3_parts_rejects_missing_method() {
        let err = request_from_h3_parts(
            vec![
                (":scheme".into(), "https".into()),
                (":path".into(), "/".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn request_from_h3_parts_rejects_missing_scheme() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                (":path".into(), "/".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn request_from_h3_parts_rejects_duplicate_method() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                (":method".into(), "POST".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn request_from_h3_parts_rejects_unexpected_pseudo_header() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/".into()),
                (":status".into(), "200".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn request_from_h3_parts_rejects_pseudo_header_after_regular_header() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "GET".into()),
                ("x-test".into(), "1".into()),
                (":scheme".into(), "https".into()),
                (":path".into(), "/".into()),
            ],
            Vec::new(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn request_from_h3_parts_rejects_content_length_mismatch() {
        let err = request_from_h3_parts(
            vec![
                (":method".into(), "POST".into()),
                (":scheme".into(), "https".into()),
                (":authority".into(), "example.com".into()),
                (":path".into(), "/upload".into()),
                ("content-length".into(), "4".into()),
            ],
            b"abc".to_vec(),
        )
        .unwrap_err();

        assert_h3_message_error(err, "does not match");
    }

    #[test]
    fn request_from_h3_parts_rejects_connect_without_authority() {
        let err = request_from_h3_parts(vec![(":method".into(), "CONNECT".into())], Vec::new())
            .unwrap_err();

        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }

    #[test]
    fn validate_settings_rejects_reserved_ids() {
        let result = validate_settings(&[H3Setting { id: 0x02, value: 1 }]);
        assert!(result.is_err());
        assert_h3_connection_error(
            result.unwrap_err(),
            crate::h3::error::H3_SETTINGS_ERROR,
            "reserved HTTP/2",
        );
    }

    #[test]
    fn update_peer_max_push_id_rejects_decrease() {
        let mut current = Some(8);
        let err = update_peer_max_push_id(&mut current, 7).unwrap_err();
        assert_h3_connection_error(err, crate::h3::error::H3_ID_ERROR, "reduced MAX_PUSH_ID");
    }

    #[test]
    fn push_id_limit_is_inclusive() {
        assert!(!push_id_within_limit(0, None));
        assert!(push_id_within_limit(0, Some(0)));
        assert!(push_id_within_limit(16, Some(16)));
        assert!(!push_id_within_limit(17, Some(16)));
    }

    #[test]
    fn control_stream_state_rejects_excessive_buffering() {
        let mut state = UniStreamState::default();
        let mut encoded = Vec::new();
        encode_varint(CONTROL_STREAM_TYPE, &mut encoded).unwrap();
        H3Frame::Unknown {
            frame_type: 0x21,
            data: vec![0u8; MAX_UNI_STREAM_PENDING_BYTES + 1],
        }
        .encode(&mut encoded)
        .unwrap();

        let err = state.ingest(&encoded, false).unwrap_err();
        assert_h3_connection_error(err, crate::h3::error::H3_EXCESSIVE_LOAD, "buffered");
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
        assert_h3_connection_error(
            err,
            crate::h3::error::H3_FRAME_UNEXPECTED,
            "duplicate SETTINGS",
        );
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
        assert_h3_connection_error(err, crate::h3::error::H3_FRAME_UNEXPECTED, "not allowed");
    }

    #[test]
    fn ensure_initial_headers_seen_rejects_missing_initial_headers() {
        let err = ensure_initial_headers_seen(false, "request").unwrap_err();
        assert_h3_message_error(err, "H3_MESSAGE_ERROR");
    }
}
