//! QUIC stream — `AsyncRead + AsyncWrite` over a QUIC stream.
//!
//! [`QuicStream`] wraps a stream ID and a reference to the parent
//! [`QuicConnection`], providing the familiar async I/O interface. Terminal
//! receive halves map a proven clean FIN to `AsyncRead` EOF without waiting for
//! unrelated activity on a bidirectional send half. Reset and cancellation
//! notifications are delivered exactly once, but the adapter also consults the
//! transport classification after notification consumption: a reconstructed
//! handle still reports EOF for a recent clean retirement and `ConnectionReset`
//! for a recent reset retirement. Outcomes evicted from the bounded history
//! fail closed as `UnexpectedEof`. One handle additionally latches the exact
//! reset message or EOF so repeated reads remain stable. Connection teardown is
//! terminal for the adapter and is latched independently by its read and write
//! paths as `ConnectionAborted`. Fatal connection-drive failures enter the
//! peer-visible transport-closing path when packet-protection keys exist,
//! falling back to local abandonment otherwise, and latch `ConnectionAborted`;
//! host readiness failures and malformed unauthenticated datagrams remain
//! non-terminal and one-shot. Other host-I/O failures consume a three-strike
//! unmanaged-adapter budget, reset only by a successful datagram send, so a
//! short route outage remains recoverable without retaining a permanently
//! broken socket forever.
//! Positive write progress receives one best-effort connection drive
//! before it is reported. Every post-progress drive failure preserves the
//! accepted count. Non-terminal failures are retained for the next non-empty
//! write, flush, or close only while that stream still has queued STREAM data;
//! a host I/O error after the drive already drained those frames is not
//! carried forward as a stale error. A fatal drive failure also terminalizes
//! the connection and is replayed as sticky
//! `ConnectionAborted` by that next operation. Native
//! retryable errors replay from their OS code; contextual
//! errors replay their captured kind and diagnostic. A flush attempts delivery
//! before interpreting an older retryable failure: a successful drive that
//! leaves no queued STREAM frames clears a stale readiness diagnostic, while a
//! malformed-datagram diagnostic remains observable once. A failed
//! flush reports its current failure. Retryable failures are otherwise
//! consumed after their one report; `close` queues FIN before reporting one. A
//! failed FIN submission reports that current failure while preserving the
//! older diagnostic. Once FIN is queued, `close` drives it before reporting the
//! older diagnostic, so a conventional single-call shutdown still attempts
//! delivery. A successful
//! close drive is latched on the adapter, so later closes are immediate no-ops.
//! Reconstructing an adapter after transport GC recognizes a retired send half
//! as already closed, so idempotent close does not attempt to recreate its FIN.
//! Terminal connection teardown remains latched for the adapter lifetime.
//! Empty reads are no-op `Ok(0)` operations and neither consume buffered bytes
//! nor observe a pending or latched terminal error.

use std::io;

use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_write::AsyncWrite;
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use crate::connection::{QuicConnection, StreamReceiveOutcome};
use crate::transport::stream_manager::StreamId;

/// Consecutive non-readiness host-I/O failures tolerated by a direct adapter
/// without an intervening successful datagram send.
const MAX_CONSECUTIVE_UNMANAGED_HOST_IO_FAILURES: usize = 3;

struct LatchedIoError {
    error: io::Error,
}

impl LatchedIoError {
    fn new(kind: io::ErrorKind, message: String) -> Self {
        Self {
            error: io::Error::new(kind, message),
        }
    }

    fn from_io_error(error: &io::Error) -> Self {
        Self {
            error: crate::error::clone_io_error(error),
        }
    }

    fn as_io_error(&self) -> io::Error {
        crate::error::clone_io_error(&self.error)
    }
}

/// A single QUIC stream providing `AsyncRead + AsyncWrite`.
///
/// Obtained by calling `QuicConnection::open_bidi_stream()` or by
/// accepting a remotely-initiated stream. Typed reset/cancellation notices are
/// exactly-once, so a low-level consumer can remove the precise error code
/// before this adapter observes it. Live state classifies clean and abnormal
/// termination; transport retirement retains one keyed bounded history with
/// independent quotas for recent clean and abnormal outcomes. Reconstructed adapters therefore return
/// EOF for a retained clean FIN and `ConnectionReset` for a retained reset or
/// cancellation, while aged-out outcomes return conservative `UnexpectedEof`.
/// A terminal error observed by this adapter is also latched on the handle so
/// later reads repeat the same kind and message; an observed clean FIN is
/// likewise latched so later reads remain EOF after retirement.
/// Connection teardown and fatal protocol/connection-drive failures are
/// latched as `ConnectionAborted`; fatal drive failures also enter peer-visible
/// closing when keys exist, or abandon locally otherwise, so a reconstructed
/// adapter cannot resume the connection. Empty reads are
/// no-op `Ok(0)` operations, matching the adapter's empty-write behavior.
pub struct QuicStream<'a> {
    pub(crate) stream_id: StreamId,
    pub(crate) conn: &'a mut QuicConnection,
    terminal_read_error: Option<LatchedIoError>,
    terminal_write_error: Option<LatchedIoError>,
    deferred_write_error: Option<LatchedIoError>,
    unmanaged_host_io_failures: usize,
    unmanaged_host_io_success_generation: u64,
    read_eof: bool,
    write_fin_queued: bool,
    write_closed: bool,
}

impl<'a> QuicStream<'a> {
    /// Create a new QuicStream handle.
    ///
    /// Reconstructing a handle after transport GC uses one bounded keyed
    /// history with independent clean and abnormal quotas. Entries that
    /// have aged out fail closed with `UnexpectedEof` rather than guessing.
    pub fn new(stream_id: StreamId, conn: &'a mut QuicConnection) -> Self {
        let write_closed = conn.streams.is_retired_send_stream(stream_id);
        let unmanaged_host_io_success_generation = conn.successful_datagram_send_generation();
        let write_fin_queued = write_closed
            || conn
                .streams
                .get(stream_id)
                .is_some_and(|stream| stream.fin_sent);
        Self {
            stream_id,
            conn,
            terminal_read_error: None,
            terminal_write_error: None,
            deferred_write_error: None,
            unmanaged_host_io_failures: 0,
            unmanaged_host_io_success_generation,
            read_eof: false,
            write_fin_queued,
            write_closed,
        }
    }

    /// Get the stream ID.
    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    fn latch_read_error(&mut self, kind: io::ErrorKind, message: String) -> io::Error {
        let error = LatchedIoError::new(kind, message);
        let result = error.as_io_error();
        self.terminal_read_error = Some(error);
        result
    }

    fn latch_write_error(&mut self, kind: io::ErrorKind, message: String) -> io::Error {
        let error = LatchedIoError::new(kind, message);
        let result = error.as_io_error();
        self.deferred_write_error = None;
        self.terminal_write_error = Some(error);
        result
    }

    fn map_read_connection_error(&mut self, error: crate::error::QuicError) -> io::Error {
        match error {
            error @ (crate::error::QuicError::ConnectionClosed { .. }
            | crate::error::QuicError::InternalInvariant { .. }
            | crate::error::QuicError::ConnectionDraining
            // Reactor shutdown is a local lifecycle event, but it is equally
            // terminal for this adapter: no further reads can progress.
            | crate::error::QuicError::ReactorShutdown) => {
                self.latch_read_error(io::ErrorKind::ConnectionAborted, error.to_string())
            }
            // Host I/O remains a one-shot operation error even if a separate
            // transport transition has already made the connection terminal.
            // Preserve the native kind; typed connection errors above carry
            // the authoritative teardown classification.
            crate::error::QuicError::Io(error) => error,
            error
                if matches!(
                    self.conn.state(),
                    crate::connection::ConnectionState::Closing
                        | crate::connection::ConnectionState::Draining
                        | crate::connection::ConnectionState::Closed
                ) =>
            {
                // Some stream APIs report STREAM_STATE_ERROR after connection
                // teardown. Classify the accompanying terminal connection
                // state so AsyncRead matches AsyncWrite and remains stable.
                self.latch_read_error(io::ErrorKind::ConnectionAborted, error.to_string())
            }
            error => io::Error::other(error.to_string()),
        }
    }

    fn map_write_connection_error(&mut self, error: crate::error::QuicError) -> io::Error {
        match error {
            error @ (crate::error::QuicError::ConnectionClosed { .. }
            | crate::error::QuicError::InternalInvariant { .. }
            | crate::error::QuicError::ConnectionDraining
            // Reactor shutdown is a local lifecycle event, but it is equally
            // terminal for this adapter: no further writes can progress.
            | crate::error::QuicError::ReactorShutdown) => {
                self.latch_write_error(io::ErrorKind::ConnectionAborted, error.to_string())
            }
            // A host socket failure is not itself proof of QUIC teardown.
            // Keep its platform-derived kind even when connection state also
            // happens to be terminal; a typed connection error is latched.
            crate::error::QuicError::Io(error) => error,
            error
                if matches!(
                    self.conn.state(),
                    crate::connection::ConnectionState::Closing
                        | crate::connection::ConnectionState::Draining
                        | crate::connection::ConnectionState::Closed
                ) =>
            {
                // `stream_send` deliberately reports an unsendable connection
                // as STREAM_STATE_ERROR. Classify the accompanying terminal
                // connection state here so AsyncWrite has one stable teardown
                // result regardless of which transport operation observed it.
                self.latch_write_error(io::ErrorKind::ConnectionAborted, error.to_string())
            }
            error => io::Error::other(error.to_string()),
        }
    }

    fn map_read_drive_error(&mut self, error: crate::error::QuicError) -> io::Error {
        if error.is_retryable_direct_drive_error() {
            return self.map_read_connection_error(error);
        }
        if error.host_io_drive_error_kind().is_some()
            && !self.unmanaged_host_io_failure_budget_exhausted()
        {
            return self.map_read_connection_error(error);
        }
        let message = error.to_string();
        self.terminalize_after_unmanaged_drive_error(&error);
        self.latch_read_error(io::ErrorKind::ConnectionAborted, message)
    }

    fn map_write_drive_error(&mut self, error: crate::error::QuicError) -> io::Error {
        if error.is_retryable_direct_drive_error() {
            return self.map_write_connection_error(error);
        }
        if error.host_io_drive_error_kind().is_some()
            && !self.unmanaged_host_io_failure_budget_exhausted()
        {
            return self.map_write_connection_error(error);
        }
        let message = error.to_string();
        self.terminalize_after_unmanaged_drive_error(&error);
        self.latch_write_error(io::ErrorKind::ConnectionAborted, message)
    }

    fn terminalize_after_unmanaged_drive_error(&mut self, error: &crate::error::QuicError) {
        if error.host_io_drive_error_kind().is_some() {
            // A local socket failure is not peer protocol misconduct. With no
            // endpoint-owned retry budget, abandon locally rather than sending
            // an INTERNAL_ERROR close over the same broken path.
            self.conn.abandon();
        } else {
            self.conn.terminate_after_fatal_drive_error(error);
        }
    }

    fn unmanaged_host_io_failure_budget_exhausted(&mut self) -> bool {
        let successful_datagram_send_generation = self.conn.successful_datagram_send_generation();
        if self.unmanaged_host_io_success_generation != successful_datagram_send_generation {
            self.unmanaged_host_io_failures = 0;
            self.unmanaged_host_io_success_generation = successful_datagram_send_generation;
        }
        self.unmanaged_host_io_failures = self.unmanaged_host_io_failures.saturating_add(1);
        self.unmanaged_host_io_failures >= MAX_CONSECUTIVE_UNMANAGED_HOST_IO_FAILURES
    }

    fn defer_retryable_write_drive_error(&mut self, error: crate::error::QuicError) {
        debug_assert!(error.is_retryable_direct_drive_error());
        let mapped = self.map_write_connection_error(error);
        self.deferred_write_error = Some(LatchedIoError::from_io_error(&mapped));
    }

    fn take_pending_write_error(&mut self) -> Option<io::Error> {
        if let Some(error) = &self.terminal_write_error {
            return Some(error.as_io_error());
        }
        self.deferred_write_error
            .take()
            .map(|error| error.as_io_error())
    }

    fn finish_successful_flush_drive(&mut self) -> io::Result<()> {
        let deferred_error = self.deferred_write_error.take();
        match deferred_error {
            Some(error)
                if self.conn.has_pending_stream_data(self.stream_id)
                    || !crate::error::is_transient_host_io_kind(error.as_io_error().kind()) =>
            {
                Err(error.as_io_error())
            }
            _ => Ok(()),
        }
    }

    fn terminal_receive_result(
        &mut self,
        receive_outcome: StreamReceiveOutcome,
    ) -> Option<io::Result<usize>> {
        match receive_outcome {
            StreamReceiveOutcome::Active => None,
            StreamReceiveOutcome::CleanEof => {
                self.read_eof = true;
                Some(Ok(0))
            }
            StreamReceiveOutcome::Reset => {
                let message = format!(
                    "stream {} receive side ended by reset or cancellation before clean FIN",
                    self.stream_id
                );
                Some(Err(
                    self.latch_read_error(io::ErrorKind::ConnectionReset, message)
                ))
            }
            StreamReceiveOutcome::Retired => {
                let message = format!(
                    "stream {} retired without a classifiable receive outcome",
                    self.stream_id
                );
                Some(Err(
                    self.latch_read_error(io::ErrorKind::UnexpectedEof, message)
                ))
            }
            StreamReceiveOutcome::Unavailable => {
                // Defensive-only: stream_recv rejects unknown and send-only
                // streams before outcome classification. Match those ordinary
                // StreamStateError paths by leaving this nonterminal misuse
                // retryable rather than latching it as a receive outcome.
                let message = format!(
                    "stream {} has no classifiable receive outcome",
                    self.stream_id
                );
                Some(Err(io::Error::other(message)))
            }
        }
    }
}

impl<'a> AsyncRead for QuicStream<'a> {
    async fn read_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(error) = &self.terminal_read_error {
            return Err(error.as_io_error());
        }
        if self.read_eof {
            return Ok(0);
        }

        loop {
            // Try to read from the stream's receive buffer
            match self.conn.stream_recv(self.stream_id, buf) {
                Ok((n, fin)) => {
                    if fin {
                        self.read_eof = true;
                        return Ok(n);
                    }
                    if n > 0 {
                        return Ok(n);
                    }
                    let receive_outcome = match self.conn.stream_receive_outcome(self.stream_id) {
                        Ok(outcome) => outcome,
                        Err(error) => return Err(self.map_read_connection_error(error)),
                    };
                    if let Some(result) = self.terminal_receive_result(receive_outcome) {
                        return result;
                    }
                    // No data is available yet — drive the connection so
                    // receive-side state can advance.
                    if let Err(error) = self.conn.poll_with_timeout(timeout).await {
                        return Err(self.map_read_drive_error(error));
                    }
                }
                Err(
                    error @ (crate::error::QuicError::StreamReset(_)
                    | crate::error::QuicError::StreamCancelled(_)),
                ) => {
                    let message = error.to_string();
                    return Err(self.latch_read_error(io::ErrorKind::ConnectionReset, message));
                }
                Err(error) => return Err(self.map_read_connection_error(error)),
            }
        }
    }
}

/// Coroutine-aware stream writes with explicit accepted-prefix accounting.
///
/// Once a call returns `Ok(n)`, transport owns those `n` bytes even if the
/// best-effort connection drive performed after acceptance found a fatal
/// connection error. Callers must subsequently call `flush_with_timeout` or
/// `close` (or attempt another non-empty write) before treating the accepted
/// prefix as delivered; those operations surface the latched
/// [`io::ErrorKind::ConnectionAborted`] failure. Dropping the adapter directly
/// after `Ok(n)` deliberately gives up that observation point.
impl<'a> AsyncWrite for QuicStream<'a> {
    async fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(error) = self.take_pending_write_error() {
            return Err(error);
        }

        loop {
            let n = match self.conn.stream_send(self.stream_id, buf, false) {
                Ok(n) => n,
                Err(error) => return Err(self.map_write_connection_error(error)),
            };

            // Once transport accepts bytes, still give the queued STREAM frame
            // one best-effort drive. Non-terminal readiness failures preserve
            // AsyncWrite's accepted-prefix accounting and are retained for the
            // next non-empty write, flush, or close while the STREAM frame
            // remains queued. A malformed-datagram diagnostic is also retained
            // once. A fatal protocol/connection failure additionally enters
            // transport closing and latches ConnectionAborted, but this call must
            // still report `n`: returning an error after transport accepted
            // bytes would make AsyncWrite callers lose the accepted-prefix
            // accounting and potentially resend it elsewhere.
            if n > 0 {
                if let Err(error) = self.conn.poll_with_timeout(timeout).await {
                    if error.is_retryable_direct_drive_error() {
                        // A readiness error after this drive already drained the
                        // stream's queued frames is only a later socket
                        // observation. Carrying it into the next operation
                        // would turn transmitted progress into a stale error.
                        // A malformed datagram remains a distinct one-shot
                        // diagnostic even when outgoing frames also drained.
                        if matches!(
                            &error,
                            crate::error::QuicError::UnauthenticatedDatagram { .. }
                        ) || self.conn.has_pending_stream_data(self.stream_id)
                        {
                            self.defer_retryable_write_drive_error(error);
                        }
                    } else if error.host_io_drive_error_kind().is_some() {
                        let mapped = self.map_write_drive_error(error);
                        if self.terminal_write_error.is_none() {
                            self.deferred_write_error =
                                Some(LatchedIoError::from_io_error(&mapped));
                        }
                    } else {
                        let _ = self.map_write_drive_error(error);
                    }
                }
                return Ok(n);
            }

            // No progress means flow control may be blocking the stream. Drive
            // the connection so MAX_DATA / MAX_STREAM_DATA updates can arrive.
            if let Err(error) = self.conn.poll_with_timeout(timeout).await {
                return Err(self.map_write_drive_error(error));
            }
        }
    }

    async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        if let Some(error) = &self.terminal_write_error {
            return Err(error.as_io_error());
        }

        // Flush is an active recovery attempt for any retryable post-progress
        // drive failure. A successful drive that leaves this stream with no
        // queued STREAM frames proves delivery to the UDP socket and clears an
        // older readiness diagnostic, including one observed after the frames
        // had already drained. A malformed-datagram diagnostic remains
        // observable once. A failed drive reports its current result. Terminal
        // connection state is still mapped and latched by the common error mapper.
        match self.conn.poll_with_timeout(timeout).await {
            Ok(()) => self.finish_successful_flush_drive(),
            Err(error) => {
                self.deferred_write_error.take();
                Err(self.map_write_drive_error(error))
            }
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        if let Some(error) = &self.terminal_write_error {
            return Err(error.as_io_error());
        }
        // A retryable post-progress drive failure still belongs to this next
        // operation, but it must not prevent close from terminalizing or
        // driving the send half. Queue FIN once, drive it, then report the
        // one-shot deferred error. If FIN submission or its drive fails, report
        // that current result and retain the older deferred diagnostic for a
        // later successful drive; this avoids a one-generation-stale error
        // rotation on every retry.
        let deferred_error = self.deferred_write_error.take();
        if self.write_closed {
            return deferred_error.map_or(Ok(()), |error| Err(error.as_io_error()));
        }
        if !self.write_fin_queued {
            if let Err(error) = self.conn.stream_send(self.stream_id, &[], true) {
                let current_error = self.map_write_connection_error(error);
                if let Some(terminal_error) = &self.terminal_write_error {
                    return Err(terminal_error.as_io_error());
                }
                if let Some(deferred_error) = deferred_error {
                    self.deferred_write_error = Some(deferred_error);
                }
                return Err(current_error);
            }
            self.write_fin_queued = true;
        }
        match self.conn.poll().await {
            Ok(()) => {
                self.write_closed = true;
                deferred_error.map_or(Ok(()), |error| Err(error.as_io_error()))
            }
            Err(error) => {
                let current_error = self.map_write_drive_error(error);
                if self.terminal_write_error.is_none() {
                    self.deferred_write_error = deferred_error;
                }
                Err(current_error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    use crate::connection::{
        ConnectionState, DEFAULT_IDLE_TIMEOUT_MS, DEFAULT_INITIAL_MAX_DATA,
        DEFAULT_INITIAL_MAX_STREAMS_BIDI, DEFAULT_INITIAL_MAX_STREAMS_UNI,
        DEFAULT_INITIAL_MAX_STREAM_DATA, MAX_LOCAL_UDP_PAYLOAD_SIZE,
    };
    use crate::crypto::keys::derive_initial_keys;
    use crate::packet;
    use crate::packet::header::PacketNumberSpace;
    use crate::packet::ConnectionId;
    use crate::transport::stream_manager::{
        RecvState, SendState, MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES,
        MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES,
    };

    fn make_connected_test_client() -> QuicConnection {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let std_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = starfish_reactor::cooperative_io::udp_socket::UdpSocket::new(std_socket);
        let peer_addr = "127.0.0.1:4433".parse().unwrap();
        let local_cid = ConnectionId::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let remote_cid =
            ConnectionId::from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x11, 0x22]);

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

        let provider = rustls::crypto::ring::default_provider();
        let keys = derive_initial_keys(&[1, 2, 3, 4, 5, 6, 7, 8], true, &provider).unwrap();
        conn.keys
            .set_from_quic_keys(PacketNumberSpace::ApplicationData, keys);
        conn.state = ConnectionState::Connected;
        conn.endpoint_managed = true;
        conn.pending_frames.clear();
        conn
    }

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
            vec![
                rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
                rustls::SignatureScheme::RSA_PSS_SHA256,
                rustls::SignatureScheme::RSA_PKCS1_SHA256,
            ]
        }
    }

    #[test]
    fn read_with_timeout_consumes_buffered_data_and_fin() {
        let mut conn = make_connected_test_client();
        let stream_id = 3; // peer-initiated unidirectional receive stream
        conn.streams.accept_stream(stream_id).unwrap();
        let stream_state = conn.streams.get_mut(stream_id).unwrap();
        stream_state.recv_buf.insert(0, (*b"hello").into());
        stream_state.final_size = Some(5);
        stream_state.recv = Some(RecvState::SizeKnown);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let mut buf = [0u8; 8];

        let n = stream
            .read_with_timeout(&mut buf, &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf[..n], b"hello");

        // The final payload carried FIN. Both this adapter's EOF latch and the
        // connection's compact retired classification preserve that outcome.
        assert_eq!(stream.conn.streams.gc_closed_streams(), 1);

        let eof = stream
            .read_with_timeout(&mut buf, &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(eof, 0);
    }

    #[test]
    fn read_error_mapping_preserves_io_kind_without_latching_it() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let error = stream.map_read_connection_error(crate::error::QuicError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "requested deadline elapsed",
        )));

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(stream.terminal_read_error.is_none());
    }

    #[test]
    fn latched_requested_deadline_preserves_private_timeout_provenance() {
        let crate::error::QuicError::Io(error) =
            crate::deadline::requested_deadline_timeout("latched requested deadline")
        else {
            unreachable!();
        };
        let latched = LatchedIoError::from_io_error(&error);
        let replayed = crate::error::QuicError::Io(latched.as_io_error());

        assert!(crate::deadline::is_requested_deadline_timeout(&replayed));
        assert_eq!(
            replayed.to_string(),
            "I/O error: latched requested deadline"
        );
    }

    #[test]
    fn connection_draining_latches_connection_aborted_per_io_direction() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let read_error =
            stream.map_read_connection_error(crate::error::QuicError::ConnectionDraining);
        assert_eq!(read_error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(
            stream
                .terminal_read_error
                .as_ref()
                .unwrap()
                .as_io_error()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );

        stream.deferred_write_error = Some(LatchedIoError::new(
            io::ErrorKind::TimedOut,
            "older deferred timeout".into(),
        ));
        let write_error =
            stream.map_write_connection_error(crate::error::QuicError::ConnectionDraining);
        assert_eq!(write_error.kind(), io::ErrorKind::ConnectionAborted);
        assert!(stream.deferred_write_error.is_none());
        assert_eq!(
            stream
                .write_with_timeout(&[], &None)
                .unwrap_result()
                .unwrap(),
            0
        );
        let repeated = stream
            .flush_with_timeout(&None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(repeated.to_string(), write_error.to_string());
    }

    #[test]
    fn terminal_connection_write_latches_connection_aborted_from_stream_send() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.abandon();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let first = stream
            .write_with_timeout(b"payload", &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::ConnectionAborted);
        assert!(first.to_string().contains("connection state is Closed"));

        assert_eq!(
            stream
                .write_with_timeout(&[], &None)
                .unwrap_result()
                .unwrap(),
            0
        );
        let repeated = stream
            .write_with_timeout(b"again", &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(repeated.to_string(), first.to_string());
    }

    #[test]
    fn terminal_connection_read_latches_connection_aborted_from_stream_state_error() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.abandon();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let first = stream.map_read_connection_error(crate::error::QuicError::Transport(
            crate::error::TransportErrorCode::StreamStateError,
            "stream is unavailable after connection teardown".into(),
        ));
        assert_eq!(first.kind(), io::ErrorKind::ConnectionAborted);

        let repeated = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(repeated.to_string(), first.to_string());
    }

    #[test]
    fn host_io_errors_preserve_their_kind_after_connection_teardown() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.abandon();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let read_error = stream.map_read_connection_error(crate::error::QuicError::Io(
            io::Error::new(io::ErrorKind::TimedOut, "late receive timeout"),
        ));
        assert_eq!(read_error.kind(), io::ErrorKind::TimedOut);
        assert!(stream.terminal_read_error.is_none());

        let write_error = stream.map_write_connection_error(crate::error::QuicError::Io(
            io::Error::new(io::ErrorKind::Interrupted, "late send interruption"),
        ));
        assert_eq!(write_error.kind(), io::ErrorKind::Interrupted);
        assert!(stream.terminal_write_error.is_none());
    }

    #[test]
    fn terminal_connection_close_latches_connection_aborted_from_stream_send() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.abandon();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let first = stream.close().unwrap_result().unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::ConnectionAborted);
        assert!(first.to_string().contains("connection state is Closed"));

        let repeated = stream
            .flush_with_timeout(&None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(repeated.to_string(), first.to_string());
    }

    #[test]
    fn unavailable_receive_outcome_is_error_kind_other_without_a_terminal_latch() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let error = stream
            .terminal_receive_result(StreamReceiveOutcome::Unavailable)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error
            .to_string()
            .contains("no classifiable receive outcome"));
        assert!(stream.terminal_read_error.is_none());
    }

    #[test]
    fn write_error_mapping_preserves_io_kind_without_latching_it() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let error = stream.map_write_connection_error(crate::error::QuicError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "requested deadline elapsed",
        )));

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(stream.terminal_write_error.is_none());
    }

    #[test]
    fn readiness_drive_errors_do_not_abandon_the_connection() {
        let mut read_conn = make_connected_test_client();
        let read_stream_id = read_conn.open_bidi_stream().unwrap();
        let mut read_stream = QuicStream::new(read_stream_id, &mut read_conn);
        let read_error = read_stream.map_read_drive_error(crate::error::QuicError::Io(
            io::Error::new(io::ErrorKind::TimedOut, "transient UDP receive timeout"),
        ));
        assert_eq!(read_error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(read_stream.conn.state(), ConnectionState::Connected);
        assert!(read_stream.terminal_read_error.is_none());

        let mut write_conn = make_connected_test_client();
        let write_stream_id = write_conn.open_bidi_stream().unwrap();
        let mut write_stream = QuicStream::new(write_stream_id, &mut write_conn);
        let write_error = write_stream.map_write_drive_error(crate::error::QuicError::Io(
            io::Error::new(io::ErrorKind::WouldBlock, "transient UDP send backpressure"),
        ));
        assert_eq!(write_error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(write_stream.conn.state(), ConnectionState::Connected);
        assert!(write_stream.terminal_write_error.is_none());
        let resumed = write_stream
            .conn
            .stream_send(write_stream_id, b"still usable", false)
            .unwrap();
        assert_eq!(resumed, b"still usable".len());
        assert_eq!(write_stream.conn.state(), ConnectionState::Connected);
    }

    #[test]
    fn unmanaged_host_io_failures_use_a_finite_consecutive_budget() {
        for kind in [
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::ConnectionRefused,
        ] {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            let mut stream = QuicStream::new(stream_id, &mut conn);
            let error = stream.map_read_drive_error(crate::error::QuicError::Io(io::Error::new(
                kind,
                "temporary route failure",
            )));
            assert_eq!(error.kind(), kind);
            assert_eq!(stream.conn.state(), ConnectionState::Connected);
            assert!(stream.terminal_read_error.is_none());
        }

        let mut read_conn = make_connected_test_client();
        let read_stream_id = read_conn.open_bidi_stream().unwrap();
        let mut read_stream = QuicStream::new(read_stream_id, &mut read_conn);
        for attempt in 1..MAX_CONSECUTIVE_UNMANAGED_HOST_IO_FAILURES {
            let read_error =
                read_stream.map_read_drive_error(crate::error::QuicError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "persistent UDP receive refusal",
                )));
            assert_eq!(read_error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(read_stream.conn.state(), ConnectionState::Connected);
            assert!(read_stream.terminal_read_error.is_none());
            assert_eq!(read_stream.unmanaged_host_io_failures, attempt);
        }
        let read_error =
            read_stream.map_read_drive_error(crate::error::QuicError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "persistent UDP receive refusal",
            )));
        assert_eq!(read_error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(read_stream.conn.state(), ConnectionState::Closed);
        assert!(read_stream.terminal_read_error.is_some());

        let mut write_conn = make_connected_test_client();
        let write_stream_id = write_conn.open_bidi_stream().unwrap();
        let mut write_stream = QuicStream::new(write_stream_id, &mut write_conn);
        for _ in 1..MAX_CONSECUTIVE_UNMANAGED_HOST_IO_FAILURES {
            let write_error =
                write_stream.map_write_drive_error(crate::error::QuicError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "persistent UDP send refusal",
                )));
            assert_eq!(write_error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(write_stream.conn.state(), ConnectionState::Connected);
            assert!(write_stream.terminal_write_error.is_none());
        }
        let write_error =
            write_stream.map_write_drive_error(crate::error::QuicError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "persistent UDP send refusal",
            )));
        assert_eq!(write_error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(write_stream.conn.state(), ConnectionState::Closed);
        assert!(write_stream.terminal_write_error.is_some());
    }

    #[test]
    fn successful_datagram_send_resets_the_unmanaged_host_io_budget() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        for _ in 1..MAX_CONSECUTIVE_UNMANAGED_HOST_IO_FAILURES {
            let error = stream.map_read_drive_error(crate::error::QuicError::Io(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                "route unavailable",
            )));
            assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
        }
        assert_eq!(
            stream.unmanaged_host_io_failures,
            MAX_CONSECUTIVE_UNMANAGED_HOST_IO_FAILURES - 1
        );

        stream.conn.record_successful_datagram_send_for_test();
        let error = stream.map_read_drive_error(crate::error::QuicError::Io(io::Error::new(
            io::ErrorKind::HostUnreachable,
            "new route unavailable",
        )));
        assert_eq!(error.kind(), io::ErrorKind::HostUnreachable);
        assert_eq!(stream.unmanaged_host_io_failures, 1);
        assert_eq!(stream.conn.state(), ConnectionState::Connected);
        assert!(stream.terminal_read_error.is_none());
    }

    #[test]
    fn fatal_protocol_drive_errors_enter_peer_visible_closing() {
        let mut read_conn = make_connected_test_client();
        let read_stream_id = read_conn.open_bidi_stream().unwrap();
        let mut read_stream = QuicStream::new(read_stream_id, &mut read_conn);
        let read_error = read_stream.map_read_drive_error(crate::error::QuicError::Transport(
            crate::error::TransportErrorCode::ProtocolViolation,
            "invalid frame placement".into(),
        ));
        assert_eq!(read_error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(read_stream.conn.state(), ConnectionState::Closing);
        assert!(read_stream.terminal_read_error.is_some());

        let mut write_conn = make_connected_test_client();
        let write_stream_id = write_conn.open_bidi_stream().unwrap();
        let mut write_stream = QuicStream::new(write_stream_id, &mut write_conn);
        let write_error = write_stream.map_write_drive_error(
            crate::error::QuicError::InvalidFrame("malformed frame".into()),
        );
        assert_eq!(write_error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(write_stream.conn.state(), ConnectionState::Closing);
        assert!(write_stream.terminal_write_error.is_some());
    }

    #[test]
    fn deferred_write_error_replay_preserves_raw_os_error() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);
        // Select a native retryable code from the platform's own mapping so the
        // assertion stays valid across Unix errno and Windows WSA/Win32 tables.
        let raw_os_error = (1..=20_000)
            .find(|raw_os_error| {
                matches!(
                    io::Error::from_raw_os_error(*raw_os_error).kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                )
            })
            .expect("the platform must expose a retryable native I/O code");
        let original = io::Error::from_raw_os_error(raw_os_error);
        let expected_kind = original.kind();
        let expected_message = original.to_string();

        stream.defer_retryable_write_drive_error(crate::error::QuicError::Io(original));

        let replayed = stream
            .take_pending_write_error()
            .expect("the deferred OS error must remain pending");
        assert_eq!(replayed.raw_os_error(), Some(raw_os_error));
        assert_eq!(replayed.kind(), expected_kind);
        assert_eq!(replayed.to_string(), expected_message);
        assert!(stream.take_pending_write_error().is_none());
    }

    #[test]
    fn recreated_adapter_preserves_clean_eof_after_transport_gc() {
        let mut conn = make_connected_test_client();
        let stream_id = 3;
        conn.streams.accept_stream(stream_id).unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv_buf.insert(0, (*b"hello").into());
            stream_state.final_size = Some(5);
            stream_state.recv = Some(RecvState::SizeKnown);
        }

        {
            let mut stream = QuicStream::new(stream_id, &mut conn);
            let mut buf = [0u8; 8];
            let n = stream
                .read_with_timeout(&mut buf, &None)
                .unwrap_result()
                .unwrap();
            assert_eq!(n, 5);
            assert_eq!(&buf[..n], b"hello");
        }

        assert_eq!(conn.streams.gc_closed_streams(), 1);
        let mut recreated = QuicStream::new(stream_id, &mut conn);
        let eof = recreated
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(eof, 0);
    }

    #[test]
    fn read_with_timeout_surfaces_reset_stream_errors() {
        let mut conn = make_connected_test_client();
        let stream_id = 1;
        conn.streams.accept_stream(stream_id).unwrap();
        let stream_state = conn.streams.get_mut(stream_id).unwrap();
        stream_state.recv = Some(RecvState::ResetRecvd);
        stream_state.reset_error_code = Some(42);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let mut buf = [0u8; 8];

        let err = stream
            .read_with_timeout(&mut buf, &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        assert!(err.to_string().contains("stream reset with code 42"));

        let empty = stream
            .read_with_timeout(&mut [], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(empty, 0);

        let repeated = stream
            .read_with_timeout(&mut buf, &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(repeated.to_string(), err.to_string());
    }

    #[test]
    fn read_with_timeout_surfaces_local_cancellation_errors() {
        let mut conn = make_connected_test_client();
        let stream_id = 1;
        conn.streams.accept_stream(stream_id).unwrap();
        let stream_state = conn.streams.get_mut(stream_id).unwrap();
        stream_state.recv = Some(RecvState::ResetRead);
        stream_state.local_cancel_error_code = Some(0x10c);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let mut buf = [0u8; 8];

        let err = stream
            .read_with_timeout(&mut buf, &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        assert!(err
            .to_string()
            .contains("stream cancelled locally with code 268"));

        let repeated = stream
            .read_with_timeout(&mut buf, &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(repeated.to_string(), err.to_string());
    }

    #[test]
    fn read_with_timeout_empty_buffer_is_a_noop_with_buffered_data() {
        let mut conn = make_connected_test_client();
        let stream_id = 1;
        conn.streams.accept_stream(stream_id).unwrap();
        let stream_state = conn.streams.get_mut(stream_id).unwrap();
        stream_state.recv = Some(RecvState::Recv);
        stream_state.recv_buf.insert(0, (*b"buffered").into());

        let mut stream = QuicStream::new(stream_id, &mut conn);
        stream.terminal_read_error = Some(LatchedIoError::new(
            io::ErrorKind::ConnectionReset,
            "latched reset".into(),
        ));
        let n = stream
            .read_with_timeout(&mut [], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(n, 0);
        assert!(stream.terminal_read_error.is_some());
        let stream_state = stream.conn.streams.get(stream_id).unwrap();
        assert_eq!(stream_state.recv_offset, 0);
        assert_eq!(
            stream_state
                .recv_buf
                .get(&0)
                .cloned()
                .map(Vec::from)
                .as_deref(),
            Some(&b"buffered"[..])
        );
    }

    #[test]
    fn recreated_adapter_preserves_live_reset_classification() {
        let mut conn = make_connected_test_client();
        let stream_id = 1;
        conn.streams.accept_stream(stream_id).unwrap();
        let stream_state = conn.streams.get_mut(stream_id).unwrap();
        stream_state.recv = Some(RecvState::ResetRecvd);
        stream_state.reset_error_code = Some(42);

        {
            let mut stream = QuicStream::new(stream_id, &mut conn);
            let error = stream
                .read_with_timeout(&mut [0u8; 1], &None)
                .unwrap_result()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        }

        let mut recreated = QuicStream::new(stream_id, &mut conn);
        let error = recreated
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(error.to_string().contains("ended by reset or cancellation"));
    }

    #[test]
    fn recreated_adapter_preserves_data_read_local_cancellation_classification() {
        let mut conn = make_connected_test_client();
        let stream_id = 1;
        conn.streams.accept_stream(stream_id).unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv = Some(RecvState::DataRead);
            stream_state.final_size = Some(0);
            stream_state.local_cancel_error_code = Some(0x10c);
        }

        assert!(matches!(
            conn.stream_recv(stream_id, &mut []),
            Err(crate::error::QuicError::StreamCancelled(0x10c))
        ));
        let mut recreated = QuicStream::new(stream_id, &mut conn);
        let error = recreated
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(error.to_string().contains("ended by reset or cancellation"));
    }

    #[test]
    fn low_level_notice_consumption_preserves_live_reset_classification() {
        let mut conn = make_connected_test_client();
        let stream_id = 1;
        conn.streams.accept_stream(stream_id).unwrap();
        let stream_state = conn.streams.get_mut(stream_id).unwrap();
        stream_state.recv = Some(RecvState::ResetRecvd);
        stream_state.reset_error_code = Some(42);

        assert!(matches!(
            conn.stream_recv(stream_id, &mut []),
            Err(crate::error::QuicError::StreamReset(42))
        ));
        let mut stream = QuicStream::new(stream_id, &mut conn);
        let error = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(error.to_string().contains("ended by reset or cancellation"));
    }

    #[test]
    fn non_notification_transport_errors_remain_error_kind_other() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_uni_stream().unwrap();
        let mut stream = QuicStream::new(stream_id, &mut conn);

        let error = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("send-only"));
    }

    #[test]
    fn read_with_timeout_rejects_a_reset_receive_half_with_a_live_send_half() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv = Some(RecvState::ResetRead);
            stream_state.final_size = Some(0);
            assert!(stream_state.suppress_receive_notifications());
        }
        assert!(conn.is_stream_active(stream_id));
        assert!(!conn.is_stream_receive_active(stream_id));

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let error = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(stream.conn.is_stream_active(stream_id));
    }

    #[test]
    fn read_with_timeout_returns_eof_for_a_clean_receive_half_with_a_live_send_half() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv = Some(RecvState::DataRead);
            stream_state.final_size = Some(0);
            assert!(stream_state.suppress_receive_notifications());
        }
        assert!(conn.is_stream_active(stream_id));
        assert!(!conn.is_stream_receive_active(stream_id));

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let eof = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(eof, 0);
        assert!(stream.conn.is_stream_active(stream_id));

        let empty = stream
            .read_with_timeout(&mut [], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(empty, 0);
        let repeated = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(repeated, 0);
    }

    #[test]
    fn read_with_timeout_rejects_data_read_without_final_size_proof() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        conn.streams.get_mut(stream_id).unwrap().recv = Some(RecvState::DataRead);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let error = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert!(error
            .to_string()
            .contains("without drained final-size proof"));
        let repeated = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(repeated.to_string(), error.to_string());
        assert_eq!(
            stream.conn.state(),
            crate::connection::ConnectionState::Closing
        );
    }

    #[test]
    fn read_with_timeout_preserves_reset_after_transport_retirement() {
        let mut conn = make_connected_test_client();
        let stream_id = 3;
        conn.streams.accept_stream(stream_id).unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv = Some(RecvState::ResetRead);
            stream_state.final_size = Some(0);
            assert!(stream_state.suppress_receive_notifications());
        }
        assert_eq!(conn.streams.gc_closed_streams(), 1);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let error = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(error.to_string().contains("ended by reset or cancellation"));
    }

    #[test]
    fn reconstructed_recent_clean_retired_stream_preserves_eof() {
        let mut conn = make_connected_test_client();
        let stream_id = 3;
        conn.streams.accept_stream(stream_id).unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv = Some(RecvState::DataRead);
            stream_state.final_size = Some(0);
        }
        assert_eq!(conn.streams.gc_closed_streams(), 1);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let eof = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap();
        assert_eq!(eof, 0);
    }

    #[test]
    fn defensive_discarded_reset_reconstructs_as_connection_reset_after_gc() {
        let mut conn = make_connected_test_client();
        let stream_id = 3;
        conn.streams.accept_stream(stream_id).unwrap();
        {
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.recv = Some(RecvState::ResetRecvd);
            stream_state.final_size = Some(0);
            stream_state.discard_receive_notifications = true;
            assert!(!stream_state.receive_ended_abnormally);
        }
        assert_eq!(conn.streams.gc_closed_streams(), 1);

        let mut stream = QuicStream::new(stream_id, &mut conn);
        let error = stream
            .read_with_timeout(&mut [0u8; 8], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert!(error.to_string().contains("ended by reset or cancellation"));
    }

    #[test]
    fn evicted_abnormal_retired_outcome_repeats_unexpected_eof() {
        let mut conn = make_connected_test_client();
        let stream_count = MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES as u64 + 1;
        conn.streams.update_max_bidi_streams(stream_count);

        let mut oldest_id = None;
        for _ in 0..stream_count {
            let stream_id = conn.open_bidi_stream().unwrap();
            oldest_id.get_or_insert(stream_id);
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.send = Some(SendState::DataRecvd);
            stream_state.final_size = Some(0);
            assert!(stream_state.terminalize_and_suppress_receive_notifications(
                RecvState::ResetRead,
                true,
                true,
            ));
            assert_eq!(conn.streams.gc_closed_streams(), 1);
        }

        let mut stream = QuicStream::new(oldest_id.unwrap(), &mut conn);
        let first = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::UnexpectedEof);
        assert!(first.to_string().contains("without a classifiable"));

        let repeated = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(repeated.to_string(), first.to_string());
    }

    #[test]
    fn evicted_clean_retired_outcome_repeats_unexpected_eof() {
        let mut conn = make_connected_test_client();
        let stream_count = MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES as u64 + 1;
        conn.streams.update_max_bidi_streams(stream_count);

        let mut oldest_id = None;
        for _ in 0..stream_count {
            let stream_id = conn.open_bidi_stream().unwrap();
            oldest_id.get_or_insert(stream_id);
            let stream_state = conn.streams.get_mut(stream_id).unwrap();
            stream_state.send = Some(SendState::DataRecvd);
            stream_state.recv = Some(RecvState::DataRead);
            stream_state.final_size = Some(0);
            assert_eq!(conn.streams.gc_closed_streams(), 1);
        }

        let mut stream = QuicStream::new(oldest_id.unwrap(), &mut conn);
        let first = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::UnexpectedEof);
        assert!(first.to_string().contains("without a classifiable"));

        let repeated = stream
            .read_with_timeout(&mut [0u8; 1], &None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(repeated.to_string(), first.to_string());
    }

    #[test]
    fn write_with_timeout_sends_stream_data_frame() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            let packet_number_before =
                conn.next_pn[PacketNumberSpace::ApplicationData as usize];

            let mut stream = QuicStream::new(stream_id, &mut conn);
            let written = stream
                .write_with_timeout(b"hello", &None)
                .await
                .map_err(|e| e.to_string())?;

            let state = stream.conn.streams.get(stream_id).unwrap();
            let packet_number_after =
                stream.conn.next_pn[PacketNumberSpace::ApplicationData as usize];
            if written != 5
                || state.send_offset != 5
                || state.fin_sent
                || packet_number_after <= packet_number_before
            {
                return Err(format!(
                    "unexpected stream state: written={written} offset={} fin_sent={} packet_numbers={packet_number_before}->{packet_number_after}",
                    state.send_offset, state.fin_sent,
                ));
            }

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn successful_flush_recovers_a_deferred_post_progress_timeout() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.endpoint_managed = false;
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            conn.peer_addr = peer.local_addr().unwrap();
            let client_addr = conn.socket.local_addr().unwrap();
            // The standalone drive flushes frames and then polls its socket.
            // Give it a readable datagram without changing QUIC state.
            peer.send_to(&[], client_addr).unwrap();
            let stream_id = conn.open_bidi_stream().unwrap();
            let written = conn
                .stream_send(stream_id, b"hello", false)
                .map_err(|error| error.to_string())?;
            let mut stream = QuicStream::new(stream_id, &mut conn);
            stream.deferred_write_error = Some(LatchedIoError::new(
                io::ErrorKind::TimedOut,
                "deferred post-progress timeout".into(),
            ));

            let state = stream.conn.streams.get(stream_id).unwrap();
            if written != 5 || state.send_offset != 5 {
                return Err(format!(
                    "accepted write progress was not reported: written={written} offset={}",
                    state.send_offset
                ));
            }

            if !stream.conn.has_pending_stream_data(stream_id) {
                return Err("recovery flush had no queued STREAM data to transmit".into());
            }
            stream
                .flush_with_timeout(&None)
                .await
                .map_err(|error| format!("successful recovery flush failed: {error}"))?;
            if stream.conn.has_pending_stream_data(stream_id) {
                return Err("recovery flush left queued STREAM data pending".into());
            }
            if stream.deferred_write_error.is_some() {
                return Err("successful flush drive did not clear the stale timeout".into());
            }
            let (size, from) = peer.recv_from(&mut [0; 1500]).unwrap();
            assert!(size > 0);
            assert_eq!(from, client_addr);

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn retryable_flush_failure_replaces_and_consumes_an_older_diagnostic() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.endpoint_managed = false;
            let stream_id = conn.open_bidi_stream().unwrap();
            let mut stream = QuicStream::new(stream_id, &mut conn);
            stream.deferred_write_error = Some(LatchedIoError::new(
                io::ErrorKind::WouldBlock,
                "older deferred diagnostic".into(),
            ));
            let timeout = Some(IOTimeout::from_duration(std::time::Duration::ZERO));

            let error = stream
                .flush_with_timeout(&timeout)
                .await
                .expect_err("zero-budget recovery drive must report its current timeout");
            if error.kind() != io::ErrorKind::TimedOut
                || error.to_string().contains("older deferred diagnostic")
                || stream.deferred_write_error.is_some()
                || stream.terminal_write_error.is_some()
            {
                return Err(format!(
                    "retryable flush did not replace and consume the stale diagnostic: {error}"
                ));
            }

            let resumed = stream
                .write_with_timeout(b"again", &timeout)
                .await
                .map_err(|error| format!("write did not resume after flush timeout: {error}"))?;
            if resumed != 5
                || stream
                    .conn
                    .streams
                    .get(stream_id)
                    .is_none_or(|state| state.send_offset != 5)
            {
                return Err(format!(
                    "write progress did not resume after retryable flush failure: {resumed}"
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn terminal_drive_failure_after_write_progress_reports_count_then_latches() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.set_idle_timeout_for_test(std::time::Duration::from_nanos(1));

            let mut stream = QuicStream::new(stream_id, &mut conn);
            let written = stream
                .write_with_timeout(b"hello", &None)
                .await
                .map_err(|error| format!("accepted write progress was hidden: {error}"))?;
            let state = stream.conn.streams.get(stream_id).unwrap();
            if written != 5
                || state.send_offset != 5
                || stream.conn.state() != ConnectionState::Closed
            {
                return Err(format!(
                    "fatal write did not report accepted progress and close: written={written} offset={} state={:?}",
                    state.send_offset,
                    stream.conn.state()
                ));
            }

            let repeated = stream
                .write_with_timeout(b"again", &None)
                .await
                .expect_err("terminal drive failure must remain sticky");
            if repeated.kind() != io::ErrorKind::ConnectionAborted
                || !repeated.to_string().contains("idle timeout")
            {
                return Err(format!("unexpected latched write error: {repeated}"));
            }

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn malformed_queued_packet_is_a_recoverable_async_read_error() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.endpoint_managed = true;
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.incoming_datagrams.push_back(vec![0x80]);

            let mut stream = QuicStream::new(stream_id, &mut conn);
            let first = stream
                .read_with_timeout(&mut [0u8; 1], &None)
                .await
                .expect_err("invalid queued packet must be reported");
            if first.kind() != io::ErrorKind::Other
                || !first.to_string().contains("invalid packet")
                || stream.conn.state() != ConnectionState::Connected
                || stream.terminal_read_error.is_some()
            {
                return Err(format!(
                    "malformed datagram incorrectly terminalized the read path: {first}"
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn malformed_queued_packet_after_write_progress_defers_a_recoverable_error() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.endpoint_managed = true;
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.incoming_datagrams.push_back(vec![0x80]);

            let mut stream = QuicStream::new(stream_id, &mut conn);
            let written = stream
                .write_with_timeout(b"hello", &None)
                .await
                .map_err(|error| format!("accepted write progress was hidden: {error}"))?;
            let state = stream.conn.streams.get(stream_id).unwrap();
            if written != 5
                || state.send_offset != 5
                || stream.conn.state() != ConnectionState::Connected
                || stream.deferred_write_error.is_none()
                || stream.terminal_write_error.is_some()
            {
                return Err(format!(
                    "malformed datagram did not preserve accepted progress: written={written} offset={} state={:?}",
                    state.send_offset,
                    stream.conn.state()
                ));
            }
            let deferred = stream
                .write_with_timeout(b"again", &None)
                .await
                .expect_err("the recoverable packet diagnostic must be reported once");
            if deferred.kind() != io::ErrorKind::Other
                || !deferred.to_string().contains("invalid packet")
                || stream.conn.streams.get(stream_id).unwrap().send_offset != 5
            {
                return Err(format!(
                    "unexpected deferred malformed-packet diagnostic: {deferred}"
                ));
            }
            let resumed = stream
                .write_with_timeout(b"again", &None)
                .await
                .map_err(|error| format!("write did not resume after malformed datagram: {error}"))?;
            if resumed != 5
                || stream.conn.streams.get(stream_id).unwrap().send_offset != 10
                || stream.conn.state() != ConnectionState::Connected
            {
                return Err(format!(
                    "write did not recover after malformed datagram: resumed={resumed} state={:?}",
                    stream.conn.state()
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn terminal_flush_failure_supersedes_an_older_deferred_write_error() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            let mut stream = QuicStream::new(stream_id, &mut conn);
            stream.deferred_write_error = Some(LatchedIoError::new(
                io::ErrorKind::TimedOut,
                "older deferred timeout".into(),
            ));
            stream.conn.abandon();

            let first = stream
                .flush_with_timeout(&None)
                .await
                .expect_err("terminal teardown must supersede the older retryable error");
            if first.kind() != io::ErrorKind::ConnectionAborted
                || first.to_string().contains("older deferred timeout")
                || stream.deferred_write_error.is_some()
            {
                return Err(format!(
                    "flush did not replace the deferred diagnostic with terminal teardown: {first}"
                ));
            }
            let repeated = stream
                .flush_with_timeout(&None)
                .await
                .expect_err("terminal flush failure must remain sticky");
            if repeated.kind() != io::ErrorKind::ConnectionAborted
                || repeated.to_string() != first.to_string()
            {
                return Err(format!(
                    "terminal flush failure was not stable: first={first} repeated={repeated}"
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn reconstructed_adapter_does_not_resubmit_an_already_queued_fin() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.stream_send(stream_id, &[], true)
                .map_err(|error| error.to_string())?;

            let mut stream = QuicStream::new(stream_id, &mut conn);
            if !stream.write_fin_queued {
                return Err("reconstructed adapter forgot the queued FIN".into());
            }
            stream
                .close()
                .await
                .map_err(|error| format!("reconstructed close resubmitted FIN: {error}"))?;
            let state = stream.conn.streams.get(stream_id).unwrap();
            if !state.fin_sent || state.send != Some(SendState::DataSent) {
                return Err(format!(
                    "reconstructed close changed terminal send state: {:?}",
                    state.send
                ));
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn reconstructed_adapter_treats_a_gc_retired_send_half_as_closed() {
        let mut conn = make_connected_test_client();
        let stream_id = conn.open_bidi_stream().unwrap();
        {
            let stream = conn.streams.get_mut(stream_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.final_size = Some(0);
        }
        assert_eq!(conn.streams.gc_closed_streams(), 1);
        assert!(conn.streams.is_retired_send_stream(stream_id));

        let mut stream = QuicStream::new(stream_id, &mut conn);
        assert!(stream.write_fin_queued);
        assert!(stream.write_closed);
        stream.close().unwrap_result().unwrap();
        assert!(!stream.conn.is_stream_active(stream_id));
    }

    #[test]
    fn close_reports_current_fin_failure_without_rotating_deferred_errors() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::ResetRecvd);
            let mut stream = QuicStream::new(stream_id, &mut conn);
            stream.deferred_write_error = Some(LatchedIoError::new(
                io::ErrorKind::TimedOut,
                "older deferred timeout".into(),
            ));

            let first = stream
                .close()
                .await
                .expect_err("close must report the current FIN-submission failure");
            if first.kind() != io::ErrorKind::Other {
                return Err(format!("close changed its current failure: {first}"));
            }
            let pending = stream
                .deferred_write_error
                .as_ref()
                .ok_or_else(|| "close lost the older deferred failure".to_string())?
                .as_io_error();
            if pending.kind() != io::ErrorKind::TimedOut
                || !pending.to_string().contains("older deferred timeout")
            {
                return Err(format!(
                    "close replaced the older deferred failure: {pending}"
                ));
            }

            stream.conn.streams.get_mut(stream_id).unwrap().send = Some(SendState::Ready);
            let deferred = stream
                .close()
                .await
                .expect_err("queueing FIN must surface the older deferred failure");
            if deferred.kind() != io::ErrorKind::TimedOut
                || !deferred.to_string().contains("older deferred timeout")
            {
                return Err(format!("close lost the deferred failure: {deferred}"));
            }
            if !stream.write_fin_queued || stream.deferred_write_error.is_some() {
                return Err("close did not queue FIN and consume the deferred failure".into());
            }
            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn close_drives_fin_before_reporting_a_deferred_retryable_error() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            conn.endpoint_managed = false;
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            conn.peer_addr = peer.local_addr().unwrap();
            // Standalone poll reads the socket after flushing FIN.
            peer.send_to(&[], conn.socket.local_addr().unwrap()).unwrap();
            let stream_id = conn.open_bidi_stream().unwrap();
            let written = conn
                .stream_send(stream_id, b"hello", false)
                .map_err(|error| error.to_string())?;
            let mut stream = QuicStream::new(stream_id, &mut conn);
            stream.deferred_write_error = Some(LatchedIoError::new(
                io::ErrorKind::TimedOut,
                "deferred post-progress timeout".into(),
            ));
            if written != 5 {
                return Err(format!("accepted write reported {written} bytes instead of 5"));
            }

            let deferred = stream
                .close()
                .await
                .expect_err("close must report the deferred write-drive timeout");
            if deferred.kind() != io::ErrorKind::TimedOut
                || deferred.to_string() != "deferred post-progress timeout"
            {
                return Err(format!("close returned an unexpected error: {deferred}"));
            }
            let state = stream.conn.streams.get(stream_id).unwrap();
            if !state.fin_sent || state.send_offset != 5 {
                return Err(format!(
                    "close did not queue and drive FIN before reporting the deferred error: fin_sent={} offset={}",
                    state.fin_sent, state.send_offset
                ));
            }
            if !stream.write_closed {
                return Err("close reported the older error before completing its FIN drive".into());
            }
            if stream.conn.state() != ConnectionState::Connected {
                return Err(format!(
                    "retryable deferred error unexpectedly terminalized the connection: {:?}",
                    stream.conn.state()
                ));
            }

            stream
                .close()
                .await
                .map_err(|error| format!("idempotent close replayed the consumed error: {error}"))?;
            let state = stream.conn.streams.get(stream_id).unwrap();
            if !state.fin_sent || state.send_offset != 5 {
                return Err(format!(
                    "retrying close changed the queued FIN state: fin_sent={} offset={}",
                    state.fin_sent, state.send_offset
                ));
            }

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn write_with_timeout_waits_when_flow_control_is_blocked() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();
            conn.flow_control.set_send_max(0);
            conn.streams
                .get_mut(stream_id)
                .unwrap()
                .flow_control
                .set_send_max(0);

            let mut stream = QuicStream::new(stream_id, &mut conn);
            let timeout = Some(IOTimeout::from_duration(std::time::Duration::from_millis(
                1,
            )));
            match stream.write_with_timeout(b"hello", &timeout).await {
                Ok(n) => Err(format!(
                    "expected blocked write to wait or error, got Ok({n})"
                )),
                Err(_) => {
                    let state = conn.streams.get(stream_id).unwrap();
                    assert_eq!(state.send_offset, 0);
                    Ok::<(), String>(())
                }
            }
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }

    #[test]
    fn close_sends_fin_frame_and_latches_success() {
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut conn = make_connected_test_client();
            let stream_id = conn.open_bidi_stream().unwrap();

            let mut stream = QuicStream::new(stream_id, &mut conn);
            stream.close().await.map_err(|e| e.to_string())?;

            let state = stream.conn.streams.get(stream_id).unwrap();
            if !state.fin_sent || state.send_offset != 0 {
                return Err(format!(
                    "unexpected close state: offset={} fin_sent={}",
                    state.send_offset, state.fin_sent
                ));
            }
            if !stream.write_closed {
                return Err("successful close did not latch completion".into());
            }

            // Prove the second close is a handle-local no-op rather than
            // another connection drive: a drive after abandonment would fail.
            stream.conn.abandon();
            stream
                .close()
                .await
                .map_err(|error| format!("repeated successful close polled again: {error}"))?;

            Ok::<(), String>(())
        });

        reactor.run();
        task.unwrap_result().unwrap();
    }
}
