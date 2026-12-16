//! Cooperative HTTP/3 multiplexing. One driver borrows the connection and owns
//! every parser. Handles identify entries without borrowing the driver. Selecting
//! an entry lends its state to an ordinary H3Exchange for one or more operations.
//! Unselected readers leave DATA and flow-control credit in QUIC.
//! At most `min(initial_max_data, 32 × initial_max_stream_data)` bytes
//! of receive credit can be held by these handles. The defaults allow
//! 512 KiB on a server and 8 MiB on a client.

use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use super::{
    ExchangeState, H3Connection, H3Exchange, H3HeaderFields, H3ServerConnection, HttpError, Peer,
    Storage,
};

/// Identifies one live exchange in its originating [`H3Driver`].
///
/// Dropping the handle releases the stream on the next driver operation or
/// driver drop. For an immediate explicit reset use [`H3Exchange::reset`].
#[must_use = "keep the handle to continue the exchange"]
#[derive(Debug)]
pub struct H3StreamHandle {
    id: u64,
    token: Rc<()>,
}

impl H3StreamHandle {
    /// QUIC stream identifier for diagnostics.
    pub fn stream_id(&self) -> u64 {
        self.id
    }
}

struct Entry {
    token: Weak<()>,
    state: Box<ExchangeState>,
}

/// A single cooperative driver for independent HTTP/3 exchanges.
///
/// Obtain one from [`crate::H3Client::multiplex`] or
/// [`crate::H3ServerConnection::multiplex`]. Keep the handles and borrow a
/// temporary [`Self::exchange`] view for each turn. Try reads and short writes
/// on each live stream, then call [`Self::drive`] when none makes progress.
/// A blocking operation on a selected view occupies the driver until it returns.
///
/// Up to 32 streams can be live. Each retains at most one incomplete field
/// block (512 KiB or the smaller configured framing limit), a 16 KiB read
/// fragment and one outgoing DATA frame of up to 16 KiB plus framing.
/// Separately, each unread stream can occupy its configured QUIC receive
/// window. Reserve connection credit beyond the idle streams' combined
/// windows so that other requests, control and QPACK streams can progress.
/// The driver has no event backlog. Dropping it releases all exchanges
/// and returns the connection to the caller.
pub struct H3Driver<'a> {
    peer: Peer<'a>,
    streams: HashMap<u64, Entry>,
}

impl Peer<'_> {
    fn reborrow(&mut self) -> Peer<'_> {
        match self {
            Self::Client(c) => Peer::Client(c),
            Self::Server(c) => Peer::Server(c),
        }
    }
}

impl H3Exchange<'_> {
    fn into_state(mut self) -> Box<ExchangeState> {
        let Storage::Owned(state) = std::mem::replace(&mut self.state, Storage::Transferred) else {
            unreachable!("only a freshly opened exchange can enter the driver")
        };
        state
    }
}

impl<'a> H3Driver<'a> {
    /// Maximum number of simultaneous exchanges, including unread requests.
    pub const MAX_STREAMS: usize = 32;
    const MAX_FIELD_BYTES: usize = 512 * 1024;

    pub(in crate::h3) fn client(conn: &'a mut H3Connection) -> Self {
        Self {
            peer: Peer::Client(conn),
            streams: HashMap::new(),
        }
    }

    pub(in crate::h3) fn server(conn: &'a mut H3ServerConnection) -> Self {
        Self {
            peer: Peer::Server(conn),
            streams: HashMap::new(),
        }
    }

    fn reap(&mut self) {
        let now = Instant::now();
        let header_timeout = match &self.peer {
            Peer::Server(c) => Some(c.request_header_timeout()),
            Peer::Client(_) => None,
        };
        let released = self.streams.extract_if(|_, entry| {
            // A slow header cannot keep a slot just because its owner is
            // serving other handles. Owned Drop uses H3_REQUEST_CANCELLED.
            entry.token.strong_count() == 0
                || entry.state.retired
                || entry.state.interrupted
                || (!entry.state.received_head
                    && header_timeout.is_some_and(|limit| {
                        now.saturating_duration_since(entry.state.started) >= limit
                    }))
        });
        for (_, entry) in released {
            drop(H3Exchange {
                peer: self.peer.reborrow(),
                state: Storage::Owned(entry.state),
            });
        }
    }

    fn at_capacity(&mut self) -> bool {
        self.reap();
        self.streams.len() >= Self::MAX_STREAMS
    }

    fn track(&mut self, mut state: Box<ExchangeState>) -> H3StreamHandle {
        state.limits.framing_limit = state.limits.framing_limit.min(Self::MAX_FIELD_BYTES);
        let handle = H3StreamHandle {
            id: state.id,
            token: Rc::new(()),
        };
        self.streams.insert(
            state.id,
            Entry {
                token: Rc::downgrade(&handle.token),
                state,
            },
        );
        handle
    }

    /// Start a client request and return its handle after sending HEADERS.
    /// At capacity or with outstanding buffered responses, returns
    /// [`HttpError::LocalPolicy`] without opening a stream. In the latter
    /// case, drop the driver, receive or abandon those replies on the
    /// client, then borrow a driver again.
    pub async fn open(&mut self, headers: &H3HeaderFields) -> Result<H3StreamHandle, HttpError> {
        if self.at_capacity() {
            return Err(HttpError::LocalPolicy(
                "HTTP/3 driver stream limit reached".into(),
            ));
        }
        let Peer::Client(conn) = &mut self.peer else {
            return Err(HttpError::LocalPolicy(
                "only a client can open a request".into(),
            ));
        };
        // Bound the retained method even before the peer advertises a limit.
        crate::h3::validate_outbound_field_section_size(
            headers,
            Some(crate::h3::LOCAL_MAX_FIELD_SECTION_SIZE),
        )
        .map_err(|_| HttpError::LocalPolicy("HTTP/3 driver request field limit exceeded".into()))?;
        let state = conn.open_exchange(headers).await?.into_state();
        Ok(self.track(state))
    }

    /// Claim the lowest eligible readable request ID without waiting for
    /// complete headers. A stream missing byte zero occupies no handle.
    /// Read its initial [`super::H3Event::Headers`] before sending a response.
    /// A partial field block on one request cannot hold up later accepts.
    /// At capacity this returns `Ok(None)`. The next driver operation releases
    /// incomplete requests past their header deadline, invalidating those handles.
    /// Select new handles promptly. The deadline starts at acceptance and
    /// includes time the owner spends on siblings. Even fully buffered headers
    /// must be parsed by the deadline to keep the handle.
    pub async fn try_accept(&mut self) -> Result<Option<H3StreamHandle>, HttpError> {
        if self.at_capacity() && matches!(self.peer, Peer::Server(_)) {
            return Ok(None);
        }
        let Peer::Server(conn) = &mut self.peer else {
            return Err(HttpError::LocalPolicy(
                "only a server can accept a request".into(),
            ));
        };
        let state = conn
            .next_streaming_request(|id| self.streams.contains_key(&id))
            .await?
            .map(H3Exchange::into_state);
        Ok(state.map(|s| self.track(s)))
    }

    /// Select a stream for a turn. Dropping this view keeps the handle usable.
    /// Handles from another driver are rejected even when stream IDs match.
    /// Cancelling a view operation mid-read or mid-write can retire that
    /// handle on the next driver turn, even if no bytes moved. Use
    /// [`H3Exchange::try_recv`] for a read without waiting for a datagram.
    pub fn exchange<'d>(
        &'d mut self,
        handle: &'d H3StreamHandle,
    ) -> Result<H3Exchange<'d>, HttpError> {
        self.reap();
        let entry = self
            .streams
            .get_mut(&handle.id)
            .filter(|entry| entry.token.ptr_eq(&Rc::downgrade(&handle.token)))
            .ok_or_else(|| {
                HttpError::LocalPolicy("unknown or inactive HTTP/3 stream handle".into())
            })?;
        Ok(H3Exchange {
            peer: self.peer.reborrow(),
            state: Storage::View(&mut entry.state),
        })
    }

    /// Drive QUIC and connection control streams once. Retry pending application
    /// reads and writes through their selected views after this call.
    /// An idle client's UDP poll waits up to 10 ms per turn, about 100
    /// wakeups per second in a loop. Wait for application work when idle.
    pub async fn drive(&mut self) -> Result<(), HttpError> {
        self.reap();
        match &mut self.peer {
            Peer::Client(c) => {
                c.poll_control().await?;
                let result = c
                    .quic_mut()
                    .poll_with_timeout(&Some(IOTimeout::Duration(Duration::from_millis(10))))
                    .await
                    .map_err(HttpError::Quic);
                match result {
                    Err(e) if e.is_retryable_quic_io_readiness() => {}
                    other => c.terminalize_connection_result(other).await?,
                }
                c.poll_control().await
            }
            Peer::Server(c) => c.poll().await,
        }
    }
}

impl Drop for H3Driver<'_> {
    fn drop(&mut self) {
        for (_, entry) in self.streams.drain() {
            drop(H3Exchange {
                peer: self.peer.reborrow(),
                state: Storage::Owned(entry.state),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::connection::text_fields;
    use crate::h3::test_support::{make_configs, test_phase_timeout};
    use crate::{H3Client, H3Event, H3Server};
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::reactor::Reactor;
    use std::cell::Cell;
    use std::task::Poll;

    async fn accept(driver: &mut H3Driver<'_>, deadline: Instant) -> H3StreamHandle {
        loop {
            if let Some(h) = driver.try_accept().await.unwrap() {
                return h;
            }
            assert!(
                Instant::now() < deadline,
                "no free slot for a ready request"
            );
            driver.drive().await.unwrap();
        }
    }

    #[test]
    fn stopped_undecided_connect_releases_its_slot_and_preserves_a_sibling() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (sc, cc) = make_configs();
            let mut server = H3Server::bind("127.0.0.1:0".parse().unwrap(), sc)
                .await
                .unwrap();
            let addr = server.local_addr();
            let deadline = Instant::now() + test_phase_timeout();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = H3Client::connect(addr, "localhost", cc).await.unwrap();
                    for _ in 0..2 {
                        let mut stream = client
                            .open_exchange(&text_fields(&[
                                (":method", "CONNECT"),
                                (":authority", "localhost:443"),
                            ]))
                            .await
                            .unwrap();
                        // Drop after FIN stops only the response half.
                        stream.finish_send().await.unwrap();
                    }
                    let mut sibling = client
                        .open_exchange(&text_fields(&[
                            (":method", "GET"),
                            (":scheme", "https"),
                            (":authority", "localhost"),
                            (":path", "/"),
                        ]))
                        .await
                        .unwrap();
                    sibling.finish_send().await.unwrap();
                    loop {
                        assert!(Instant::now() < deadline, "sibling response stalled");
                        match sibling.try_recv().await.unwrap() {
                            Poll::Ready(Some(H3Event::Headers(_))) => break,
                            Poll::Pending => sibling.drive().await.unwrap(),
                            other => panic!("expected response headers, got {other:?}"),
                        }
                    }
                })
            });
            let mut conn = server.accept().await.unwrap();
            let mut driver = conn.multiplex();
            let mut handles = Vec::new();
            for _ in 0..3 {
                handles.push(accept(&mut driver, deadline).await);
            }
            handles.sort_by_key(|h| h.id);
            let ok = text_fields(&[(":status", "200")]);
            for h in &handles[..2] {
                loop {
                    assert!(Instant::now() < deadline, "missing STOP_SENDING");
                    let Peer::Server(server) = &mut driver.peer else {
                        unreachable!()
                    };
                    if server.exchange_send_stopped(h.id).await.unwrap() {
                        break;
                    }
                    driver.drive().await.unwrap();
                }
                let mut view = driver.exchange(h).unwrap();
                assert!(matches!(
                    view.try_recv().await.unwrap(),
                    Poll::Ready(Some(H3Event::Headers(_)))
                ));
                if h.id == 0 {
                    assert!(view.send_response_headers(&ok).await.is_err());
                } else {
                    assert!(matches!(
                        view.try_recv().await,
                        Err(HttpError::H3Stream {
                            code: crate::h3::error::H3_REQUEST_CANCELLED,
                            ..
                        })
                    ));
                }
                drop(view);
                assert!(driver.exchange(h).is_err());
            }
            assert_eq!(driver.streams.len(), 1);
            let mut sibling = driver.exchange(&handles[2]).unwrap();
            assert!(matches!(
                sibling.try_recv().await.unwrap(),
                Poll::Ready(Some(H3Event::Headers(_)))
            ));
            sibling.send_response_headers(&ok).await.unwrap();
            sibling.finish_send().await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn body_limit_errors_retire_only_the_failed_driver_views() {
        async fn next(
            driver: &mut H3Driver<'_>,
            handle: &H3StreamHandle,
            deadline: Instant,
        ) -> Result<Option<H3Event>, HttpError> {
            loop {
                assert!(Instant::now() < deadline, "stalled stream {}", handle.id);
                if let Poll::Ready(event) = driver.exchange(handle)?.try_recv().await? {
                    return Ok(event);
                }
                driver.drive().await?;
            }
        }

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (sc, cc) = make_configs();
            let mut server = H3Server::bind("127.0.0.1:0".parse().unwrap(), sc).await.unwrap();
            let addr = server.local_addr();
            let deadline = Instant::now() + test_phase_timeout();
            let client = Reactor::with_local(|r| r.spawn_with_result(async move {
                let mut client = H3Client::connect(addr, "localhost", cc).await.unwrap();
                client.set_max_raw_response_body_size(1);
                let mut driver = client.multiplex();
                let headers = text_fields(&[
                    (":method", "POST"), (":scheme", "https"),
                    (":authority", "localhost"), (":path", "/"),
                ]);
                let mut handles = Vec::new();
                for i in 0..3 {
                    let h = driver.open(&headers).await.unwrap();
                    let mut view = driver.exchange(&h).unwrap();
                    if i == 0 {
                        view.send_data(b"ab").await.unwrap();
                    }
                    view.finish_send().await.unwrap();
                    drop(view);
                    handles.push(h);
                }
                let failed = &handles[1];
                assert!(matches!(next(&mut driver, failed, deadline).await, Ok(Some(H3Event::Headers(_)))));
                assert!(matches!(next(&mut driver, failed, deadline).await, Err(HttpError::RawResponseBodyTooLarge { limit: 1 })));
                assert!(driver.exchange(failed).is_err());
                let sibling = &handles[2];
                assert!(matches!(next(&mut driver, sibling, deadline).await, Ok(Some(H3Event::Headers(_)))));
                assert!(matches!(next(&mut driver, sibling, deadline).await, Ok(Some(H3Event::Data(bytes))) if bytes == "z"));
                assert!(next(&mut driver, sibling, deadline).await.unwrap().is_none());
                drop(driver);
                for h in handles {
                    assert!(client.connection_mut().request_method(h.id).is_none());
                }
            }));
            let mut conn = server.accept().await.unwrap();
            conn.set_max_raw_request_body_size(1);
            let mut driver = conn.multiplex();
            let mut handles = Vec::new();
            for _ in 0..3 {
                handles.push(accept(&mut driver, deadline).await);
            }
            handles.sort_by_key(|h| h.id);
            for h in &handles {
                assert!(matches!(next(&mut driver, h, deadline).await, Ok(Some(H3Event::Headers(_)))));
                if h.id == 0 {
                    assert!(matches!(next(&mut driver, h, deadline).await, Err(HttpError::RawRequestBodyTooLarge { limit: 1 })));
                    assert!(driver.exchange(h).is_err());
                    assert_eq!(driver.streams.len(), 2);
                    continue;
                }
                assert!(next(&mut driver, h, deadline).await.unwrap().is_none());
                let mut view = driver.exchange(h).unwrap();
                view.send_response_headers(&text_fields(&[(":status", "200")])).await.unwrap();
                view.send_data(if h.id == 4 { b"ab" } else { b"z" }).await.unwrap();
                view.finish_send().await.unwrap();
            }
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn client_reaps_interrupted_upload_but_preserves_a_dropped_handles_fin() {
        use crate::h3::test_support::poll_quic_before;
        use std::future::Future;
        use std::task::{Context, Waker};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async {
            let (sc, cc) = make_configs();
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                    .await
                    .unwrap();
            let addr = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = H3Client::connect(addr, "localhost", cc).await.unwrap();
                    let mut driver = client.multiplex();
                    let headers = text_fields(&[
                        (":method", "POST"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ]);
                    assert!(matches!(
                        driver.try_accept().await,
                        Err(HttpError::LocalPolicy(_))
                    ));
                    let mut large = headers.clone();
                    large.push((
                        "x-large".into(),
                        vec![b'a'; crate::h3::LOCAL_MAX_FIELD_SECTION_SIZE as usize].into(),
                    ));
                    assert!(matches!(
                        driver.open(&large).await,
                        Err(HttpError::LocalPolicy(_))
                    ));
                    let finished = driver.open(&headers).await.unwrap();
                    let interrupted = driver.open(&headers).await.unwrap();
                    assert_eq!((finished.id, interrupted.id), (0, 4));
                    driver
                        .exchange(&finished)
                        .unwrap()
                        .finish_send()
                        .await
                        .unwrap();
                    drop(finished);
                    {
                        let mut view = driver.exchange(&interrupted).unwrap();
                        // The server has not read any of this upload. The whole
                        // body cannot be accepted within the initial window.
                        let bytes = vec![42; 300 * 1024];
                        let mut write = std::pin::pin!(view.send_data(&bytes));
                        assert!(write
                            .as_mut()
                            .poll(&mut Context::from_waker(Waker::noop()))
                            .is_pending());
                    }
                    assert!(driver.exchange(&interrupted).is_err());
                    assert!(driver.streams.is_empty());
                    drop(driver);
                    let conn = client.connection_mut();
                    assert!(conn.request_method(0).is_none());
                    assert!(conn.request_method(4).is_none());
                    conn.flush_pending().await.unwrap();
                })
            });
            let mut server = listener.accept().await.unwrap();
            let deadline = Instant::now() + test_phase_timeout();
            let mut buf = [0; 1024];
            let mut saw_fin = false;
            let mut saw_reset = false;
            while !saw_fin || !saw_reset {
                poll_quic_before(&mut server, deadline, "waiting for client FIN and reset")
                    .await
                    .unwrap();
                if !saw_fin && server.is_stream_receive_active(0) {
                    saw_fin = server.stream_recv(0, &mut buf).unwrap().1;
                }
                if !saw_reset && server.is_stream_receive_active(4) {
                    match server.stream_recv(4, &mut buf) {
                        Err(starfish_quic::QuicError::StreamReset(
                            crate::h3::error::H3_REQUEST_CANCELLED,
                        )) => saw_reset = true,
                        Ok((_, false)) => {}
                        other => panic!("expected upload cancellation, got {other:?}"),
                    }
                }
            }
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn partial_headers_release_capacity_and_driver_drop_cancels_live_handles() {
        let budget = test_phase_timeout().min(crate::h3::DEFAULT_REQUEST_READ_TIMEOUT);
        crate::h3::test_support::prepare_clock_history(budget);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let test = reactor.spawn_with_result(async move {
            let (sc, cc) = make_configs();
            let mut server = H3Server::bind("127.0.0.1:0".parse().unwrap(), sc)
                .await
                .unwrap();
            let addr = server.local_addr();
            let partial_seen = Rc::new(Cell::new(false));
            let release = Rc::new(Cell::new(false));
            let ready = partial_seen.clone();
            let finished = release.clone();
            let deadline = Instant::now() + test_phase_timeout();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = H3Client::connect(addr, "localhost", cc).await.unwrap();
                    let c = client.connection_mut();
                    c.open_control_stream().await.unwrap();
                    let id = c.quic_mut().open_bidi_stream().unwrap();
                    c.quic_mut()
                        .stream_send_all(id, &[1, 9, 0], false)
                        .await
                        .unwrap();
                    c.flush_pending().await.unwrap();
                    let mut driver = client.multiplex();
                    while !ready.get() {
                        assert!(Instant::now() < deadline);
                        driver.drive().await.unwrap();
                    }
                    let headers = text_fields(&[
                        (":method", "POST"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ]);
                    let mut handles = Vec::new();
                    for _ in 0..H3Driver::MAX_STREAMS {
                        handles.push(driver.open(&headers).await.unwrap());
                    }
                    assert!(matches!(
                        driver.open(&headers).await,
                        Err(HttpError::LocalPolicy(_))
                    ));
                    while !finished.get() {
                        assert!(Instant::now() < deadline, "server did not recover a slot");
                        driver.drive().await.unwrap();
                    }
                    drop(driver);
                    let c = client.connection_mut();
                    assert!(handles.iter().all(|h| c.request_method(h.id).is_none()));
                    c.flush_pending().await.unwrap();
                })
            });
            let mut conn = server.accept().await.unwrap();
            conn.set_request_read_timeout(budget);
            let mut driver = conn.multiplex();
            assert!(matches!(
                driver.open(&Vec::new()).await,
                Err(HttpError::LocalPolicy(_))
            ));
            let partial = accept(&mut driver, deadline).await;
            assert!(driver
                .exchange(&partial)
                .unwrap()
                .try_recv()
                .await
                .unwrap()
                .is_pending());
            partial_seen.set(true);
            let mut live = Vec::new();
            for _ in 1..H3Driver::MAX_STREAMS {
                let h = accept(&mut driver, deadline).await;
                let foreign = H3StreamHandle {
                    id: h.id,
                    token: Rc::new(()),
                };
                assert!(driver.exchange(&foreign).is_err());
                assert!(matches!(
                    driver.exchange(&h).unwrap().recv().await.unwrap(),
                    Some(H3Event::Headers(_))
                ));
                live.push(h);
            }
            assert!(driver.try_accept().await.unwrap().is_none());
            // Advance only the partial stream's age. No sleep or polling that
            // stream again should be necessary for the next accept to succeed.
            driver.streams.get_mut(&partial.id).unwrap().state.started -= budget;
            let last = accept(&mut driver, deadline).await;
            assert_ne!(last.id, partial.id);
            assert!(driver.exchange(&partial).is_err());
            assert!(matches!(
                driver.exchange(&last).unwrap().recv().await.unwrap(),
                Some(H3Event::Headers(_))
            ));
            release.set(true);
            loop {
                let result = driver.exchange(&last).unwrap().try_recv().await;
                match result {
                    Err(HttpError::H3PeerStreamReset {
                        code: crate::h3::error::H3_REQUEST_CANCELLED,
                        ..
                    }) => break,
                    Ok(Poll::Pending) => {
                        assert!(
                            Instant::now() < deadline,
                            "driver drop did not reset the request"
                        );
                        driver.drive().await.unwrap();
                    }
                    other => panic!("expected peer cancellation, got {other:?}"),
                }
            }
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }
}
