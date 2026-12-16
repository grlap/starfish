//! Test-only HTTP/3 transport, TLS, deadline, and completion helpers.
//!
//! The call-site regressions using this module require private H3 reader APIs,
//! so they run in the library test target. Rust builds the library without
//! `cfg(test)` for integration tests, which prevents `tests/h3_integration.rs`
//! from sharing this private fixture without exposing a production feature.
//! This raw QUIC fixture also sets the H3 ALPN explicitly; the integration
//! harness enters through H3 wrappers that apply their ALPN policy themselves.
//! The generic fixtures compile in every library-test build. Individual tests
//! that call invalid-state QUIC hooks additionally require the explicit
//! `starfish-http/lifecycle-test-support` feature (which forwards to
//! `starfish-quic/test-support`) and the independent
//! `starfish_quic_unstable_test_hooks` compiler cfg. Production builds never
//! compile this module.

use std::time::Duration;

use std::io::ErrorKind;
use std::time::Instant;

use std::cell::Cell;
#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
use std::net::SocketAddr;
use std::rc::Rc;

use rcgen::{CertifiedKey, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
use starfish_quic::{ConnectionHandle, QuicClient, QuicEndpoint};
use starfish_quic::{
    QuicClientConfig, QuicConnection, QuicError, QuicServerConfig, StreamReceiveState,
};
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
use starfish_reactor::cooperative_synchronization::event_future::CooperativeEventFuture;

use crate::HttpError;

use super::H3_ALPN;

const TEST_DRIVE_SLICE: Duration = Duration::from_millis(20);
const DEFAULT_TEST_PHASE_TIMEOUT: Duration = Duration::from_secs(10);

// Allow time for the endpoint lock and FIN admission before the drain.
// Slow lanes can extend this without approaching a fresh 30 s deadline.
fn late_send_budget(phase: Duration) -> Duration {
    (phase / 10).clamp(Duration::from_secs(1), Duration::from_secs(3))
}

/// Establish enough monotonic clock history for simulated elapsed time.
/// On a freshly booted host, wait before starting any reactor or phase timer.
/// Concurrent fixtures share one wait. Recheck the clock in short slices
/// so we only wait for the missing part of the longest requested history.
pub(crate) fn prepare_clock_history(age: Duration) {
    static WAIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if Instant::now().checked_sub(age).is_some() {
        return;
    }
    let _wait = WAIT.lock().unwrap();
    while Instant::now().checked_sub(age).is_none() {
        std::thread::sleep(age.min(Duration::from_millis(50)));
    }
}

/// Model a late grant of send credit without sleeping for a full send timeout.
/// The peer withholds feedback until the sender reports the expired drain.
pub(crate) fn late_send_start() -> Instant {
    let remaining = late_send_budget(test_phase_timeout());
    Instant::now() - (starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT - remaining)
}

/// Wall-clock budget for one network-test phase.
///
/// Slow or instrumented CI lanes can override the default with
/// `STARFISH_H3_TEST_PHASE_TIMEOUT_MS`.
pub(crate) fn test_phase_timeout() -> Duration {
    std::env::var("STARFISH_H3_TEST_PHASE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|milliseconds| *milliseconds > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TEST_PHASE_TIMEOUT)
}

fn drive_timeout_before(deadline: Instant, context: &str) -> Result<Option<IOTimeout>, String> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| format!("{context} timed out"))?;
    Ok(Some(IOTimeout::Duration(remaining.min(TEST_DRIVE_SLICE))))
}

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
pub(crate) struct SignalEventOnDrop(Option<CooperativeEventFuture>);

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
impl SignalEventOnDrop {
    pub(crate) fn new(event: CooperativeEventFuture) -> Self {
        Self(Some(event))
    }

    pub(crate) fn signal(mut self) {
        if let Some(event) = self.0.take() {
            event.signal();
        }
    }
}

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
impl Drop for SignalEventOnDrop {
    fn drop(&mut self) {
        if let Some(event) = self.0.take() {
            event.signal();
        }
    }
}

pub(crate) struct CompletionFlagOnDrop(Rc<Cell<bool>>);

impl CompletionFlagOnDrop {
    pub(crate) fn new(flag: Rc<Cell<bool>>) -> Self {
        Self(flag)
    }
}

impl Drop for CompletionFlagOnDrop {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

/// Stop the response without reading any datagrams that might generate ACKs.
/// Only STOP_SENDING can release the congested tail of the response.
pub(crate) async fn stop_queued_response(client: &mut crate::H3Client, id: u64) {
    assert!(client.abandon_response(id).unwrap());
    client
        .connection_mut()
        .quic_mut()
        .flush_with_timeout(&Some(IOTimeout::Duration(test_phase_timeout())))
        .await
        .unwrap();
}

/// Only for responses smaller than a receive window. Once all offsets up to
/// FIN are present the buffered reader needs no more network input.
pub(crate) async fn wait_for_response_fin(client: &mut crate::H3Client, id: u64) {
    let deadline = Instant::now() + test_phase_timeout();
    let quic = client.connection_mut().quic_mut();
    loop {
        let state = quic.inspect_stream_receive(id).and_then(|s| s.state());
        match state {
            Some(StreamReceiveState::DataReceived) => return,
            Some(StreamReceiveState::Receiving | StreamReceiveState::SizeKnown) => {
                poll_quic_before(quic, deadline, "waiting for response FIN")
                    .await
                    .unwrap();
            }
            other => panic!("stream {id} ended before response FIN: {other:?}"),
        }
    }
}

/// The three parents have zero, partial and complete promise credit.
/// A valid ignored extension occupies the whole first response window.
pub(crate) fn push_window_filler() -> [u8; 64] {
    let mut frame = [0; 64];
    frame[..2].copy_from_slice(&[0x21, 62]);
    frame
}

pub(crate) fn cancel_on_first_wait<T: std::fmt::Debug>(
    future: impl std::future::Future<Output = T>,
) {
    use std::task::{Context, Poll, Waker};
    let mut future = std::pin::pin!(future);
    if let Poll::Ready(result) = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        panic!("expected a short push write, got {result:?}");
    }
}

pub(crate) async fn check_cancelled_push_parents(
    addr: std::net::SocketAddr,
    mut config: QuicClientConfig,
) {
    config.initial_max_stream_data = 64;
    let mut client = crate::H3Client::connect(addr, "localhost", config)
        .await
        .unwrap();
    for id in [0, 4, 8] {
        let request = http::Request::get("https://localhost/")
            .body(vec![])
            .unwrap();
        assert_eq!(client.send_request(request).await.unwrap(), id);
        let deadline = Instant::now() + test_phase_timeout();
        let quic = client.connection_mut().quic_mut();
        let mut wire = Vec::new();
        let mut buf = [0; 64];
        loop {
            match quic.stream_recv(id, &mut buf) {
                Ok((n, fin)) => {
                    wire.extend_from_slice(&buf[..n]);
                    if fin {
                        assert_ne!(id, 4);
                        let frames = super::frame::decode_all_frames_at_eof(&wire).unwrap();
                        assert!(
                            matches!(frames.last(), Some(super::frame::H3Frame::Data(data)) if data == b"ok")
                        );
                        assert_eq!(
                            frames
                                .iter()
                                .any(|f| matches!(f, super::frame::H3Frame::PushPromise { .. })),
                            id == 8
                        );
                        break;
                    }
                    if n != 0 {
                        continue;
                    }
                }
                Err(QuicError::StreamReset(super::error::H3_REQUEST_CANCELLED)) if id == 4 => break,
                other => panic!("unexpected result on push parent {id}: {other:?}"),
            }
            poll_quic_before(quic, deadline, "waiting for push parent")
                .await
                .unwrap();
        }
    }
}

/// Wait for the server to start a response larger than our receive window.
/// Finish more than one window of priority updates before releasing response
/// credit. Both peers must keep reading the streams the other is writing.
pub(crate) async fn read_response_after_control_burst(
    client: &mut crate::H3Client,
    id: u64,
    expected: &[u8],
    deadline: Instant,
) {
    use super::frame::{decode_all_frames_at_eof, H3Frame};
    let quic = client.connection_mut().quic_mut();
    let mut wire = vec![0];
    while quic.stream_recv(id, &mut wire).unwrap() == (0, false) {
        poll_quic_before(quic, deadline, "response prefix")
            .await
            .unwrap();
    }
    for _ in 0..32 {
        client
            .connection_mut()
            .send_priority_update(id, b"u=2")
            .await
            .unwrap();
        assert!(Instant::now() < deadline, "control credit stalled");
    }
    let quic = client.connection_mut().quic_mut();
    let mut chunk = [0; 8192];
    loop {
        let (n, fin) = quic.stream_recv(id, &mut chunk).unwrap();
        wire.extend_from_slice(&chunk[..n]);
        if fin {
            break;
        }
        poll_quic_before(quic, deadline, "multi-window response")
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "{e} at {} bytes, {:?}",
                    wire.len(),
                    quic.inspect_stream_receive(id)
                )
            });
    }
    let frames = decode_all_frames_at_eof(&wire).unwrap();
    assert!(
        matches!(frames.as_slice(), [H3Frame::Headers(_), H3Frame::Data(bytes)] if bytes == expected)
    );
}

pub(crate) async fn poll_quic_before(
    connection: &mut QuicConnection,
    deadline: Instant,
    context: &str,
) -> Result<(), String> {
    let timeout = drive_timeout_before(deadline, context)?;
    match connection.poll_with_timeout(&timeout).await {
        Ok(()) => Ok(()),
        Err(error) => ensure_quic_readiness_remains_retryable(
            HttpError::Quic(error),
            Instant::now(),
            deadline,
            context,
        ),
    }
}

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
pub(crate) async fn connect_quic_before(
    addr: SocketAddr,
    config: QuicClientConfig,
    deadline: Instant,
    context: &str,
) -> Result<QuicConnection, String> {
    let mut connection = QuicClient::connect_start(addr, "localhost", config)
        .await
        .map_err(|error| error.to_string())?;
    while !connection.is_established() {
        poll_quic_before(&mut connection, deadline, context).await?;
    }
    Ok(connection)
}

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
pub(crate) async fn accept_endpoint_before(
    endpoint: &mut QuicEndpoint,
    deadline: Instant,
    context: &str,
) -> Result<ConnectionHandle, String> {
    loop {
        let timeout = drive_timeout_before(deadline, context)?;
        match endpoint.accept_with_timeout(&timeout).await {
            Ok(Some(handle)) => return Ok(handle),
            Ok(None) if Instant::now() >= deadline => {
                return Err(format!("{context} timed out"));
            }
            Ok(None) => {}
            Err(error) => ensure_quic_readiness_remains_retryable(
                HttpError::Quic(error),
                Instant::now(),
                deadline,
                context,
            )?,
        }
    }
}

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
pub(crate) async fn drive_endpoint_connection_before(
    endpoint: &mut QuicEndpoint,
    handle: ConnectionHandle,
    deadline: Instant,
    context: &str,
) -> Result<(), String> {
    let timeout = drive_timeout_before(deadline, context)?;
    match endpoint
        .drive_connection_with_timeout(handle, &timeout)
        .await
    {
        Ok(_) => {
            if Instant::now() >= deadline {
                Err(format!("{context} timed out"))
            } else {
                Ok(())
            }
        }
        Err(error) => ensure_quic_readiness_remains_retryable(
            HttpError::Quic(error),
            Instant::now(),
            deadline,
            context,
        ),
    }
}

fn ensure_quic_readiness_remains_retryable(
    error: HttpError,
    now: Instant,
    deadline: Instant,
    context: &str,
) -> Result<(), String> {
    if !error.is_retryable_quic_io_readiness() {
        return Err(format!("{context}: {error}"));
    }
    if now >= deadline {
        return Err(format!("{context} timed out: {error}"));
    }
    Ok(())
}

#[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
pub(crate) async fn flush_endpoint_connection_before(
    endpoint: &mut QuicEndpoint,
    handle: ConnectionHandle,
    deadline: Instant,
    context: &str,
) -> Result<(), String> {
    loop {
        let timeout = drive_timeout_before(deadline, context)?;
        match endpoint
            .flush_connection_with_timeout(handle, &timeout)
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                let error = HttpError::Quic(error);
                ensure_quic_readiness_remains_retryable(error, Instant::now(), deadline, context)?;
            }
        }
    }
}

pub(crate) fn make_configs() -> (QuicServerConfig, QuicClientConfig) {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");
    let key_pair = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key_pair).unwrap();
    let certified = CertifiedKey { cert, key_pair };

    let key_der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));
    let mut server_tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key_der)
        .unwrap();
    // These tests also drive raw QUIC endpoints, bypassing the H3 wrappers
    // that normally install the protocol identifier.
    server_tls.alpn_protocols = vec![H3_ALPN.to_vec()];

    let mut roots = RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let mut client_tls = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_tls.alpn_protocols = vec![H3_ALPN.to_vec()];

    (
        QuicServerConfig::new(server_tls),
        QuicClientConfig::new(client_tls),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_send_budget_scales_for_slow_hosts_but_stays_below_a_fresh_timeout() {
        assert_eq!(
            late_send_budget(DEFAULT_TEST_PHASE_TIMEOUT),
            Duration::from_secs(1)
        );
        assert_eq!(
            late_send_budget(Duration::from_secs(20)),
            Duration::from_secs(2)
        );
        assert_eq!(late_send_budget(Duration::MAX), Duration::from_secs(3));
        assert!(late_send_budget(Duration::MAX) < starfish_quic::DEFAULT_STREAM_SEND_TIMEOUT);
    }

    #[test]
    fn flush_readiness_retries_only_before_the_absolute_deadline() {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(1);
        let timeout = || {
            HttpError::Quic(QuicError::Io(std::io::Error::new(
                ErrorKind::TimedOut,
                "bounded flush slice",
            )))
        };

        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::WouldBlock,
            ErrorKind::Interrupted,
        ] {
            assert!(ensure_quic_readiness_remains_retryable(
                HttpError::Quic(QuicError::Io(std::io::Error::new(
                    kind,
                    "bounded flush slice",
                ))),
                started,
                deadline,
                "flushing test connection",
            )
            .is_ok());
        }

        let expired = ensure_quic_readiness_remains_retryable(
            timeout(),
            deadline,
            deadline,
            "flushing test connection",
        )
        .unwrap_err();
        assert!(expired.contains("timed out"));

        let fatal = ensure_quic_readiness_remains_retryable(
            HttpError::Quic(QuicError::InvalidPacket("local encode failure".into())),
            started,
            deadline,
            "flushing test connection",
        )
        .unwrap_err();
        assert!(fatal.contains("local encode failure"));
    }
}
