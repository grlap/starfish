use rcgen::{CertifiedKey, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_http::h3::client::H3Client;
use starfish_http::h3::error::{H3_EXCESSIVE_LOAD, H3_MESSAGE_ERROR, H3_REQUEST_CANCELLED};
use starfish_http::h3::server::H3Server;
use starfish_http::HttpError;
use starfish_quic::{QuicClient, QuicClientConfig, QuicServerConfig};
use starfish_reactor::cooperative_synchronization::event_future::CooperativeEventFuture;
use starfish_reactor::reactor::Reactor;
use std::io::Write;
use std::net::SocketAddr;

struct SignalEventOnDrop(CooperativeEventFuture);

impl Drop for SignalEventOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

fn next_addr() -> SocketAddr {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    drop(socket);
    addr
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
    // The private-reader unit fixture in `src/h3/test_support.rs` performs the
    // same certificate bootstrap but pins H3 ALPN explicitly because it also
    // drives raw QUIC endpoints that bypass the production `force_h3_alpn`
    // path used by this integration surface.
    let certified = generate_self_signed_cert().unwrap();
    let key_der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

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

#[test]
fn h3_roundtrip_request_response() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some((stream_id, request)) = conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive request".into());
        };

        if request.uri().path() != "/hello" {
            return Err(format!("unexpected request path: {}", request.uri().path()));
        }

        let response = http::Response::builder()
            .status(http::StatusCode::OK)
            .header("content-type", "text/plain")
            .body(b"world".to_vec())
            .unwrap();
        conn.send_response(stream_id, response)
            .await
            .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://localhost/hello")
            .header("user-agent", "starfish-http-test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).await.map_err(|e| e.to_string())?;
        if response.status() != http::StatusCode::OK {
            return Err(format!("unexpected response status: {}", response.status()));
        }
        if response.body().as_slice() != b"world" {
            return Err(format!("unexpected response body: {:?}", response.body()));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

fn exchange_fields(pairs: &[(&str, &'static str)]) -> starfish_http::h3::H3HeaderFields {
    pairs
        .iter()
        .map(|(name, value)| {
            (
                (*name).to_owned(),
                bytes::Bytes::from_static(value.as_bytes()),
            )
        })
        .collect()
}

// Match h3::test_support::test_phase_timeout, which is private to library tests.
fn test_phase_timeout() -> std::time::Duration {
    std::env::var("STARFISH_H3_TEST_PHASE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(std::time::Duration::from_millis)
        .unwrap_or(std::time::Duration::from_secs(10))
}

#[derive(Clone)]
struct TestListener {
    address: std::rc::Rc<std::cell::Cell<Option<SocketAddr>>>,
    bound: CooperativeEventFuture,
}

impl TestListener {
    fn new(reactor: &Reactor) -> Self {
        Self {
            address: Default::default(),
            bound: reactor.create_event(),
        }
    }

    async fn bind(&self, config: QuicServerConfig) -> H3Server {
        let server = H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
            .await
            .unwrap();
        self.address.set(Some(server.local_addr()));
        self.bound.signal();
        server
    }

    async fn address(&self) -> SocketAddr {
        self.bound.cooperative_wait().await;
        self.address.get().expect("server bound its socket")
    }
}

#[test]
fn multiplexed_tunnel_survives_a_blocked_upload_and_its_cancellation() {
    check_blocked_upload_cancellation(None);
}

#[test]
fn driver_view_rejects_an_invalid_reset_then_delivers_the_selected_code() {
    check_blocked_upload_cancellation(Some(0x1234));
}

fn check_blocked_upload_cancellation(reset: Option<u64>) {
    use starfish_http::{H3Driver, H3Event, H3StreamHandle};
    use std::task::Poll;
    use std::time::Instant;

    async fn accept(driver: &mut H3Driver<'_>) -> H3StreamHandle {
        let deadline = Instant::now() + test_phase_timeout();
        loop {
            if let Some(handle) = driver.try_accept().await.unwrap() {
                return handle;
            }
            assert!(
                Instant::now() < deadline,
                "request starved behind a sibling"
            );
            driver.drive().await.unwrap();
        }
    }

    async fn next(
        driver: &mut H3Driver<'_>,
        handle: &H3StreamHandle,
    ) -> Result<Option<H3Event>, HttpError> {
        let deadline = Instant::now() + test_phase_timeout();
        loop {
            if let Poll::Ready(event) = driver.exchange(handle)?.try_recv().await? {
                return Ok(event);
            }
            assert!(
                Instant::now() < deadline,
                "stalled stream {}",
                handle.stream_id()
            );
            driver.drive().await?;
        }
    }

    async fn expect_body(driver: &mut H3Driver<'_>, handle: &H3StreamHandle, mut expected: &[u8]) {
        while let Some(event) = next(driver, handle).await.unwrap() {
            let H3Event::Data(data) = event else {
                panic!("unexpected body event {event:?}");
            };
            expected = expected
                .strip_prefix(data.as_ref())
                .expect("unexpected body bytes");
        }
        assert!(expected.is_empty(), "premature FIN");
    }

    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let addr = listener.clone();
    let (sc, cc) = make_configs();
    let half_window = sc.initial_max_stream_data as usize / 2;
    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(sc).await;
        let mut conn = server.accept().await.unwrap();
        let mut driver = conn.multiplex();
        let ok = exchange_fields(&[(":status", "200")]);
        let tunnel = accept(&mut driver).await;
        assert!(matches!(
            driver
                .exchange(&tunnel)
                .unwrap()
                .send_response_headers(&ok)
                .await,
            Err(HttpError::LocalPolicy(_))
        ));
        assert!(matches!(
            next(&mut driver, &tunnel).await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        driver
            .exchange(&tunnel)
            .unwrap()
            .send_response_headers(&ok)
            .await
            .unwrap();
        assert!(driver.exchange(&tunnel).unwrap().is_tunnel());

        let upload = accept(&mut driver).await;
        assert!(matches!(
            next(&mut driver, &upload).await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        driver
            .exchange(&upload)
            .unwrap()
            .send_response_headers(&ok)
            .await
            .unwrap();
        // Leave the upload body in QUIC. Accept must skip it even when readable.
        let get = accept(&mut driver).await;
        assert_ne!(get.stream_id(), upload.stream_id());
        assert!(matches!(
            next(&mut driver, &get).await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        assert!(next(&mut driver, &get).await.unwrap().is_none());
        {
            let mut response = driver.exchange(&get).unwrap();
            response.send_response_headers(&ok).await.unwrap();
            response.send_data(b"independent").await.unwrap();
            response.finish_send().await.unwrap();
        }
        drop(get);
        // Exchange repeated feedback on the tunnel without selecting the POST.
        // The third turn releases enough POST bytes to renew its stream credit.
        for turn in 1..=3 {
            assert!(matches!(next(&mut driver, &tunnel).await.unwrap(),
                Some(H3Event::Data(data)) if data.as_ref() == [turn]));
            if turn == 3 {
                let mut read = 0;
                while read < half_window {
                    let Some(H3Event::Data(data)) = next(&mut driver, &upload).await.unwrap()
                    else {
                        panic!("upload ended before its window reopened");
                    };
                    read += data.len();
                }
            }
            driver
                .exchange(&tunnel)
                .unwrap()
                .send_data(&[turn])
                .await
                .unwrap();
        }
        loop {
            match next(&mut driver, &upload).await {
                Ok(Some(H3Event::Data(_))) => continue,
                Err(HttpError::H3PeerStreamReset { code, .. }) => {
                    assert_eq!(code, reset.unwrap_or(H3_REQUEST_CANCELLED));
                    break;
                }
                other => panic!("expected upload cancellation, got {other:?}"),
            }
        }
        assert!(driver.exchange(&upload).is_err());
        expect_body(&mut driver, &tunnel, b"ping").await;
        let mut tunnel = driver.exchange(&tunnel).unwrap();
        tunnel.send_data(b"pong").await.unwrap();
        tunnel.finish_send().await.unwrap();
    });
    let client = reactor.spawn_with_result(async move {
        let mut conn = H3Client::connect(addr.address().await, "localhost", cc)
            .await
            .unwrap();
        let mut driver = conn.multiplex();
        let tunnel = driver
            .open(&exchange_fields(&[
                (":method", "CONNECT"),
                (":authority", "localhost:443"),
            ]))
            .await
            .unwrap();
        assert!(matches!(
            next(&mut driver, &tunnel).await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        assert!(driver.exchange(&tunnel).unwrap().is_tunnel());
        let request = |method| {
            exchange_fields(&[
                (":method", method),
                (":scheme", "https"),
                (":authority", "localhost"),
                (":path", "/"),
            ])
        };
        let upload = driver.open(&request("POST")).await.unwrap();
        assert!(matches!(
            next(&mut driver, &upload).await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        {
            let mut writer = driver.exchange(&upload).unwrap();
            let chunk = vec![1; 16384];
            for _ in 0..20 {
                if writer.try_send_data(&chunk).await.unwrap() == 0 {
                    break;
                }
            }
            assert_eq!(
                writer.try_send_data(b"x").await.unwrap(),
                0,
                "upload must be flow-control blocked"
            );
        }
        let get = driver.open(&request("GET")).await.unwrap();
        driver.exchange(&get).unwrap().finish_send().await.unwrap();
        assert!(matches!(
            next(&mut driver, &get).await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        expect_body(&mut driver, &get, b"independent").await;
        for turn in 1..=3 {
            assert_eq!(
                driver
                    .exchange(&upload)
                    .unwrap()
                    .try_send_data(b"x")
                    .await
                    .unwrap(),
                0,
                "sibling feedback renewed the idle POST window"
            );
            driver
                .exchange(&tunnel)
                .unwrap()
                .send_data(&[turn])
                .await
                .unwrap();
            assert!(matches!(next(&mut driver, &tunnel).await.unwrap(),
                Some(H3Event::Data(data)) if data.as_ref() == [turn]));
        }
        let deadline = Instant::now() + test_phase_timeout();
        while driver
            .exchange(&upload)
            .unwrap()
            .try_send_data(b"x")
            .await
            .unwrap()
            == 0
        {
            assert!(
                Instant::now() < deadline,
                "POST did not resume after a read"
            );
            driver.drive().await.unwrap();
        }
        if let Some(code) = reset {
            assert!(driver
                .exchange(&upload)
                .unwrap()
                .reset(starfish_quic::MAX_VARINT + 1)
                .is_err());
            driver.exchange(&upload).unwrap().reset(code).unwrap();
            assert!(driver.exchange(&upload).is_err());
        } else {
            drop(upload);
        }
        driver
            .exchange(&tunnel)
            .unwrap()
            .send_data(b"ping")
            .await
            .unwrap();
        driver
            .exchange(&tunnel)
            .unwrap()
            .finish_send()
            .await
            .unwrap();
        expect_body(&mut driver, &tunnel, b"pong").await;
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

#[test]
fn incremental_body_and_connect_roundtrip_before_fin() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (server_config, client_config) = make_configs();
    let rejected_at_server = reactor.create_event();
    let stop_observed = reactor.create_event();
    let server = reactor.spawn_with_result(serve_incremental_exchanges(
        listener,
        server_config,
        rejected_at_server.clone(),
        stop_observed.clone(),
    ));
    let client = reactor.spawn_with_result(async move {
        run_incremental_client(
            client_address.address().await,
            client_config,
            rejected_at_server,
            stop_observed,
        )
        .await
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

async fn serve_incremental_exchanges(
    listener: TestListener,
    server_config: QuicServerConfig,
    rejected_at_server: CooperativeEventFuture,
    stop_observed: CooperativeEventFuture,
) {
    use starfish_http::H3Event;
    let rejected_at_server = SignalEventOnDrop(rejected_at_server);
    let mut server = listener.bind(server_config).await;
    let mut conn = server.accept().await.unwrap();
    for tunnel in [false, true, true] {
        let (head, mut exchange) = conn.accept_exchange().await.unwrap();
        assert!(head
            .iter()
            .any(|(k, v)| k == ":method" && v == if tunnel { "CONNECT" } else { "POST" }));
        if tunnel {
            assert!(exchange.try_recv().await.unwrap().is_pending());
            assert!(matches!(
                exchange.recv().await,
                Err(HttpError::H3Stream {
                    code: H3_MESSAGE_ERROR,
                    ..
                })
            ));
        }
        exchange
            .send_response_headers(&exchange_fields(&[(":status", "200")]))
            .await
            .unwrap();
        assert_eq!(exchange.is_tunnel(), tunnel);
        assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "first"));
        exchange.send_data(b"early").await.unwrap();
        assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "last"));
        assert!(exchange.recv().await.unwrap().is_none());
        exchange.send_data(b"after-fin").await.unwrap();
        exchange.finish_send().await.unwrap();
    }
    let (_, mut refused_connect) = conn.accept_exchange().await.unwrap();
    refused_connect
        .send_response_headers(&exchange_fields(&[(":status", "403")]))
        .await
        .unwrap();
    assert!(refused_connect.recv().await.unwrap().is_none());
    refused_connect.send_data(b"denied").await.unwrap();
    refused_connect.finish_send().await.unwrap();
    drop(refused_connect);
    let (_, mut rejected) = conn.accept_exchange().await.unwrap();
    rejected
        .send_response_headers(&exchange_fields(&[(":status", "403")]))
        .await
        .unwrap();
    assert!(!rejected.is_tunnel());
    rejected.send_data(b"denied").await.unwrap();
    {
        // The uncontended write queues FIN synchronously. Cancel at the first
        // socket flush wait, before the reactor can submit that datagram.
        let mut finish = std::pin::pin!(rejected.finish_send());
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(finish.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    drop(rejected);
    // The deferred STOP_SENDING worker can flush. Hold further request reads
    // so MAX_STREAM_DATA cannot race the stop and legitimately admit FIN.
    drop(rejected_at_server);
    stop_observed.cooperative_wait().await;
    let (_, mut reset) = conn.accept_exchange().await.unwrap();
    reset
        .send_response_headers(&exchange_fields(&[(":status", "200")]))
        .await
        .unwrap();
    let err = reset.recv().await.unwrap_err();
    assert!(
        matches!(err, HttpError::H3PeerStreamReset { code, ..} if code == starfish_http::h3::error::H3_CONNECT_ERROR)
    );
}
async fn run_incremental_client(
    addr: SocketAddr,
    client_config: QuicClientConfig,
    rejected_at_server: CooperativeEventFuture,
    stop_observed: CooperativeEventFuture,
) {
    let stop_observed = SignalEventOnDrop(stop_observed);
    use starfish_http::H3Event;
    let mut client = H3Client::connect(addr, "localhost", client_config)
        .await
        .unwrap();
    let connect = exchange_fields(&[(":method", "CONNECT"), (":authority", "localhost:443")]);
    let post = exchange_fields(&[
        (":method", "POST"),
        (":scheme", "https"),
        (":authority", "localhost"),
        (":path", "/stream"),
        ("content-length", "9"),
    ]);
    let mut zero_connect = connect.clone();
    zero_connect.push(("content-length".into(), bytes::Bytes::from_static(b"0")));
    for fields in [&post, &connect, &zero_connect] {
        let mut exchange = client.open_exchange(fields).await.unwrap();
        if fields == &post {
            assert!(exchange
                .try_send_data(b"longer than declared")
                .await
                .is_err());
            exchange.send_data(b"first").await.unwrap();
        } else {
            assert!(matches!(
                exchange.send_data(b"first").await,
                Err(HttpError::H3Stream {
                    code: H3_MESSAGE_ERROR,
                    ..
                })
            ));
            assert!(matches!(
                exchange.try_send_data(b"first").await,
                Err(HttpError::H3Stream {
                    code: H3_MESSAGE_ERROR,
                    ..
                })
            ));
        }
        assert!(matches!(
            exchange.recv().await.unwrap(),
            Some(H3Event::Headers(_))
        ));
        assert_eq!(exchange.is_tunnel(), fields != &post);
        if exchange.is_tunnel() {
            exchange.send_data(b"first").await.unwrap();
        }
        assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "early"));
        exchange.send_data(b"last").await.unwrap();
        exchange.finish_send().await.unwrap();
        assert!(
            matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "after-fin")
        );
        assert!(exchange.recv().await.unwrap().is_none());
    }
    let mut rejected = client.open_exchange(&connect).await.unwrap();
    assert!(
        matches!(rejected.recv().await.unwrap(), Some(H3Event::Headers(h)) if h.iter().any(|(k, v)| k == ":status" && v == "403"))
    );
    assert!(!rejected.is_tunnel());
    assert!(matches!(
        rejected.send_data(b"x").await,
        Err(HttpError::H3Stream {
            code: H3_MESSAGE_ERROR,
            ..
        })
    ));
    assert!(matches!(rejected.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "denied"));
    assert!(rejected.recv().await.unwrap().is_none());
    drop(rejected);
    // A non-CONNECT upload can still observe STOP_SENDING and read the full response.
    let mut upload = post.clone();
    upload.pop();
    let mut rejected = client.open_exchange(&upload).await.unwrap();
    // Wait without receiving UDP. The peer has finished its rejection, while
    // this sender still sees just the initial credit. One full default
    // server window plus framing leaves a DATA suffix and FIN pending.
    rejected_at_server.cooperative_wait().await;
    let payload = [0; 16 * 1024];
    assert_eq!(
        rejected.try_send_data(&payload).await.unwrap(),
        payload.len()
    );
    assert_eq!(rejected.try_send_data(b"blocked").await.unwrap(), 0);
    assert!(!rejected.try_finish_send().await.unwrap());
    assert!(matches!(
        rejected.recv().await.unwrap(),
        Some(H3Event::Headers(_))
    ));
    let deadline = std::time::Instant::now() + test_phase_timeout();
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "server did not stop the upload"
        );
        match rejected.try_finish_send().await {
            Ok(false) => rejected.drive().await.unwrap(),
            Ok(true) => panic!("stopped upload reported an accepted FIN"),
            Err(HttpError::Quic(starfish_quic::QuicError::Transport(
                starfish_quic::TransportErrorCode::StreamStateError,
                _,
            ))) => break,
            Err(e) => panic!("unexpected upload failure: {e:?}"),
        }
    }
    assert!(rejected.try_finish_send().await.is_err());
    assert!(matches!(rejected.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "denied"));
    assert!(rejected.recv().await.unwrap().is_none());
    assert!(rejected.finish_send().await.is_err());
    drop(stop_observed);
    drop(rejected);
    let mut reset = client.open_exchange(&connect).await.unwrap();
    assert!(matches!(
        reset.recv().await.unwrap(),
        Some(H3Event::Headers(_))
    ));
    reset
        .reset(starfish_http::h3::error::H3_CONNECT_ERROR)
        .unwrap();
    client.connection_mut().quic_mut().flush().await.unwrap();
}

async fn transfer_tunnel(
    exchange: &mut starfish_http::H3Exchange<'_>,
    send: u8,
    expect: u8,
    sealed: CooperativeEventFuture,
    peer_sealed: CooperativeEventFuture,
) {
    // DATA alone equals the initial stream window. Its frame headers guarantee
    // the final frame is only partially accepted until the peer consumes DATA.
    const SIZE: usize = 256 * 1024;
    let sealed = SignalEventOnDrop(sealed);
    let chunk = [send; 16384];
    for _ in 0..SIZE / chunk.len() {
        assert_eq!(exchange.try_send_data(&chunk).await.unwrap(), chunk.len());
    }
    assert!(!exchange.try_finish_send().await.unwrap());
    assert!(exchange.try_send_data(b"late").await.is_err());
    drop(sealed);
    peer_sealed.cooperative_wait().await;

    let mut received = 0;
    let mut eof = false;
    loop {
        let finished = exchange.try_finish_send().await.unwrap();
        if !eof {
            match exchange.try_recv().await.unwrap() {
                std::task::Poll::Ready(Some(starfish_http::H3Event::Data(bytes))) => {
                    assert!(bytes.iter().all(|&byte| byte == expect));
                    received += bytes.len();
                    continue;
                }
                std::task::Poll::Ready(None) => eof = true,
                std::task::Poll::Pending => {}
                event => panic!("unexpected tunnel event: {event:?}"),
            }
        }
        if finished && eof {
            break;
        }
        exchange.drive().await.unwrap();
    }
    assert_eq!(received, SIZE);
}

#[test]
fn connect_reads_while_both_sends_exceed_the_stream_window() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (mut server_config, client_config) = make_configs();
    // transfer_tunnel fills equal windows on both peers before either reads.
    server_config.initial_max_stream_data = client_config.initial_max_stream_data;
    let server_sealed = reactor.create_event();
    let client_sealed = reactor.create_event();
    let server_signal = server_sealed.clone();
    let client_signal = client_sealed.clone();
    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(server_config).await;
        let mut conn = server.accept().await.unwrap();
        let (_, mut exchange) = conn.accept_exchange().await.unwrap();
        exchange
            .send_response_headers(&exchange_fields(&[(":status", "200")]))
            .await
            .unwrap();
        transfer_tunnel(&mut exchange, 1, 2, server_signal, client_sealed).await;
        drop(exchange);
        // Keep driving QUIC until the client confirms it received the tunnel FIN.
        let (id, request) = conn.recv_request().await.unwrap().unwrap();
        assert_eq!(request.uri().path(), "/received-fin");
        conn.send_response(id, http::Response::new(Vec::new()))
            .await
            .unwrap();
    });
    let client = reactor.spawn_with_result(async move {
        let addr = client_address.address().await;
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .unwrap();
        let fields = exchange_fields(&[
            (":method", "CONNECT"),
            (":authority", "localhost:443"),
            ("content-length", "0"),
        ]);
        let mut exchange = client.open_exchange(&fields).await.unwrap();
        assert!(matches!(
            exchange.recv().await.unwrap(),
            Some(starfish_http::H3Event::Headers(_))
        ));
        transfer_tunnel(&mut exchange, 2, 1, client_signal, server_sealed).await;
        drop(exchange);
        let receipt = http::Request::get("https://localhost/received-fin")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            client.send(receipt).await.unwrap().status(),
            http::StatusCode::OK
        );
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

#[test]
fn exchange_reset_codes_preserve_the_quic_boundary_on_both_peers() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (server_config, client_config) = make_configs();
    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(server_config).await;
        let mut conn = server.accept().await.unwrap();
        for code in [starfish_quic::MAX_VARINT, starfish_quic::MAX_VARINT + 1] {
            let (_, mut incoming) = conn.accept_exchange().await.unwrap();
            incoming.send_response_headers(&exchange_fields(&[(":status", "200")])).await.unwrap();
            let expected = if code == starfish_quic::MAX_VARINT { code } else { H3_REQUEST_CANCELLED };
            assert!(matches!(incoming.recv().await, Err(HttpError::H3PeerStreamReset {code, ..}) if code == expected));
            drop(incoming);
            let (_, outgoing) = conn.accept_exchange().await.unwrap();
            let result = outgoing.reset(code);
            if code == starfish_quic::MAX_VARINT { result.unwrap(); }
            else { assert!(matches!(result, Err(HttpError::Quic(starfish_quic::QuicError::InvalidFrame(_))))); }
        }
        let (id, _) = conn.recv_request().await.unwrap().unwrap();
        conn.send_response(id, http::Response::new(vec![])).await.unwrap();
    });
    let client = reactor.spawn_with_result(async move {
        let addr = client_address.address().await;
        let mut client = H3Client::connect(addr, "localhost", client_config).await.unwrap();
        let fields = exchange_fields(&[(":method", "CONNECT"), (":authority", "localhost:443")]);
        for code in [starfish_quic::MAX_VARINT, starfish_quic::MAX_VARINT + 1] {
            let mut outgoing = client.open_exchange(&fields).await.unwrap();
            assert!(matches!(outgoing.recv().await.unwrap(), Some(starfish_http::H3Event::Headers(_))));
            let result = outgoing.reset(code);
            if code == starfish_quic::MAX_VARINT { result.unwrap(); }
            else { assert!(matches!(result, Err(HttpError::Quic(starfish_quic::QuicError::InvalidFrame(_))))); }
            let mut incoming = client.open_exchange(&fields).await.unwrap();
            let expected = if code == starfish_quic::MAX_VARINT { code } else { H3_REQUEST_CANCELLED };
            assert!(matches!(incoming.recv().await, Err(HttpError::H3PeerStreamReset {code, ..}) if code == expected));
        }
        client.send(http::Request::get("https://localhost/done").body(vec![]).unwrap()).await.unwrap();
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

#[test]
fn streaming_request_limit_releases_stream_for_next_request() {
    use starfish_http::h3::exchange::H3Event;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (server_config, client_config) = make_configs();
    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(server_config).await;
        let mut conn = server.accept().await.unwrap();
        conn.set_max_raw_request_body_size(3);
        let (_, mut exchange) = conn.accept_exchange().await.unwrap();
        assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(b)) if b == "abc"));
        assert!(matches!(
            exchange.recv().await,
            Err(HttpError::RawRequestBodyTooLarge { limit: 3 })
        ));
        drop(exchange);
        let (id, _) = conn.recv_request().await.unwrap().unwrap();
        conn.send_response(id, http::Response::new(b"ok".to_vec()))
            .await
            .unwrap();
    });
    let client = reactor.spawn_with_result(async move {
        let addr = client_address.address().await;
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .unwrap();
        let head = exchange_fields(&[
            (":method", "POST"),
            (":scheme", "https"),
            (":authority", "localhost"),
            (":path", "/"),
        ]);
        let mut exchange = client.open_exchange(&head).await.unwrap();
        exchange.send_data(b"abc").await.unwrap();
        exchange.send_data(b"d").await.unwrap();
        exchange.finish_send().await.unwrap();
        assert!(matches!(
            exchange.recv().await,
            Err(HttpError::H3PeerStreamReset {
                code: H3_EXCESSIVE_LOAD,
                ..
            })
        ));
        drop(exchange);
        let request = http::Request::get("https://localhost/")
            .body(Vec::new())
            .unwrap();
        assert_eq!(client.send(request).await.unwrap().body(), b"ok");
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

#[test]
fn dropping_buffered_response_after_a_short_write_rejects_batch_retry() {
    use std::future::{poll_fn, Future};
    use std::task::Poll;

    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (server_config, client_config) = make_configs();
    let saw_prefix = std::rc::Rc::new(std::cell::Cell::new(false));
    let cancel = saw_prefix.clone();
    let completed = std::rc::Rc::new(std::cell::Cell::new(false));
    let client_done = completed.clone();
    let server = reactor.spawn_with_result(async move {
        let mut listener = listener.bind(server_config).await;
        let mut conn = listener.accept().await.unwrap();
        let (id, _) = conn.recv_request().await.unwrap().unwrap();
        let (next, _) = conn.recv_request().await.unwrap().unwrap();
        {
            // The response exceeds the initial stream window. Reading one byte
            // cannot grant enough credit for FIN, even if the peer sends an ACK.
            let mut sending =
                Box::pin(conn.send_response(id, http::Response::new(vec![0; 320 * 1024])));
            poll_fn(|cx| {
                if cancel.get() {
                    Poll::Ready(())
                } else {
                    assert!(sending.as_mut().poll(cx).is_pending());
                    Poll::Pending
                }
            })
            .await;
        }
        assert!(conn
            .send_responses(vec![(id, http::Response::new(vec![]))])
            .await
            .is_err());
        conn.send_response(next, http::Response::new(b"ok".to_vec()))
            .await
            .unwrap();
        // QUIC may still need ACKs to transmit the reset and the sibling's
        // response. Keep driving the owner until the client observes both.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !client_done.get() {
            assert!(
                std::time::Instant::now() < deadline,
                "client did not receive both results"
            );
            conn.poll().await.unwrap();
        }
    });
    let client = reactor.spawn_with_result(async move {
        let addr = client_address.address().await;
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .unwrap();
        let request = || {
            http::Request::get("https://localhost/")
                .body(vec![])
                .unwrap()
        };
        let id = client.send_request(request()).await.unwrap();
        let next = client.send_request(request()).await.unwrap();
        let quic = client.connection_mut().quic_mut();
        while quic.stream_recv(id, &mut [0]).unwrap().0 == 0 {
            quic.poll().await.unwrap();
        }
        saw_prefix.set(true);
        assert_eq!(client.recv_response(next).await.unwrap().body(), b"ok");
        let quic = client.connection_mut().quic_mut();
        loop {
            match quic.stream_recv(id, &mut [0; 4096]) {
                Err(starfish_quic::QuicError::StreamReset(H3_REQUEST_CANCELLED)) => break,
                Ok((0, false)) => quic.poll().await.unwrap(),
                Ok((_, false)) => {}
                result => panic!("expected cancellation of the partial response, got {result:?}"),
            }
        }
        completed.set(true);
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

#[test]
fn h3_server_reports_the_qpack_error_for_each_instruction_stream() {
    use starfish_http::h3::error::{QPACK_DECODER_STREAM_ERROR, QPACK_ENCODER_STREAM_ERROR};
    use std::time::{Duration, Instant};

    let _ = rustls::crypto::ring::default_provider().install_default();
    for (stream_type, instruction, expected) in [
        (0x02, 0x20, QPACK_ENCODER_STREAM_ERROR),
        (0x03, 0x80, QPACK_DECODER_STREAM_ERROR),
    ] {
        let reactor = Reactor::new();
        let addr = next_addr();
        let (server_config, mut client_config) = make_configs();
        client_config.tls_config.alpn_protocols = vec![b"h3".to_vec()];
        let done = reactor.create_event();
        let peer_done = done.clone();
        let server = reactor.spawn_with_result(async move {
            let _done = SignalEventOnDrop(done);
            let mut server = H3Server::bind(addr, server_config).await?;
            let mut conn = server.accept().await?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                conn.poll().await?;
            }
            Ok::<(), HttpError>(())
        });
        let peer = reactor.spawn_with_result(async move {
            let mut conn = QuicClient::connect(addr, "localhost", client_config)
                .await
                .unwrap();
            let stream = conn.open_uni_stream().unwrap();
            conn.stream_send_all(stream, &[stream_type, instruction], false)
                .await
                .unwrap();
            conn.flush().await.unwrap();
            peer_done.cooperative_wait().await;
        });
        reactor.run();
        peer.unwrap_result();
        let error = server.unwrap_result().unwrap_err();
        let primary = error.primary_cause().unwrap_or(&error);
        assert!(
            matches!(primary, HttpError::H3Connection { code, .. } if *code == expected),
            "{error:?}"
        );
    }
}

#[test]
fn endpoint_handles_priority_updates_and_a_stalled_request_independently() {
    use starfish_http::h3::{error::H3_ID_ERROR, frame::H3Frame, qpack::encoder::QpackEncoder};
    use std::time::{Duration, Instant};
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, mut client_config) = make_configs();
    client_config.tls_config.alpn_protocols = vec![b"h3".to_vec()];
    let finished = reactor.create_event();
    let wait = finished.clone();
    let requests_done = reactor.create_event();
    let permit_update = requests_done.clone();
    let server = reactor.spawn_with_result(async move {
        let _done = SignalEventOnDrop(finished);
        let requests_done = SignalEventOnDrop(requests_done);
        let mut server = H3Server::bind(addr, server_config).await?;
        let mut conn = server.accept().await?;
        conn.set_request_read_timeout(Duration::from_millis(100));
        let mut timed_out = false;
        let mut completed = false;
        for _ in 0..2 {
            match conn.recv_request().await {
                Err(HttpError::H3Stream {
                    code: H3_REQUEST_CANCELLED,
                    ..
                }) => timed_out = true,
                Ok(Some((4, req))) if req.uri().path() == "/" => {
                    completed = true;
                    conn.send_response(4, http::Response::new(Vec::new()))
                        .await?;
                }
                other => panic!("unexpected request result: {other:?}"),
            }
        }
        assert!(completed && timed_out);
        drop(requests_done);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "missing priority range error");
            if let Err(error) = conn.poll().await {
                assert!(
                    matches!(
                        error.primary_cause().unwrap_or(&error),
                        HttpError::H3Connection {
                            code: H3_ID_ERROR,
                            ..
                        }
                    ),
                    "{error:?}"
                );
                break;
            }
        }
        Ok::<(), HttpError>(())
    });
    let peer = reactor.spawn_with_result(async move {
        let mut conn = QuicClient::connect(addr, "localhost", client_config)
            .await
            .unwrap();
        let control = conn.open_uni_stream().unwrap();
        let mut prefix = vec![0];
        H3Frame::Settings(vec![]).encode(&mut prefix).unwrap();
        H3Frame::PriorityUpdateRequest {
            stream_id: 4,
            value: vec![],
        }
        .encode(&mut prefix)
        .unwrap();
        conn.stream_send_all(control, &prefix, false).await.unwrap();
        let mut encoder = QpackEncoder::new();
        for fin in [false, true] {
            let id = conn.open_bidi_stream().unwrap();
            let headers = encoder
                .encode_header_block(
                    id,
                    &[
                        (":method", "GET"),
                        (":scheme", "https"),
                        (":authority", "localhost"),
                        (":path", "/"),
                    ],
                )
                .unwrap();
            let mut wire = Vec::new();
            H3Frame::Headers(headers).encode(&mut wire).unwrap();
            conn.stream_send_all(id, &wire, fin).await.unwrap();
        }
        conn.flush().await.unwrap();
        permit_update.cooperative_wait().await;
        let mut wire = Vec::new();
        H3Frame::PriorityUpdateRequest {
            stream_id: 1 << 30,
            value: vec![],
        }
        .encode(&mut wire)
        .unwrap();
        conn.stream_send_all(control, &wire, false).await.unwrap();
        conn.flush().await.unwrap();
        wait.cooperative_wait().await;
    });
    reactor.run();
    server.unwrap_result().unwrap();
    peer.unwrap_result();
}

#[test]
fn h3_server_reports_terminal_request_stream_events_without_closing_connection() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, mut client_config) = make_configs();
    client_config.tls_config.alpn_protocols = vec![b"h3".to_vec()];
    let server_complete = reactor.create_event();
    let client_wait = server_complete.clone();

    let server = reactor.spawn_with_result(async move {
        let _signal_on_drop = SignalEventOnDrop(server_complete);
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|error| error.to_string())?;
        let mut conn = server.accept().await.map_err(|error| error.to_string())?;

        let errors = [
            conn.recv_request().await.unwrap_err(),
            conn.recv_request().await.unwrap_err(),
        ];
        if !errors.iter().any(|error| {
            matches!(
                error,
                HttpError::H3PeerStreamReset {
                    code: H3_REQUEST_CANCELLED,
                    ..
                }
            )
        }) || !errors.iter().any(|error| {
            matches!(
                error,
                HttpError::H3Stream {
                    code: H3_MESSAGE_ERROR,
                    ..
                }
            )
        }) {
            return Err(format!("unexpected terminal request errors: {errors:?}"));
        }

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut conn = QuicClient::connect(addr, "localhost", client_config)
            .await
            .map_err(|error| error.to_string())?;

        let reset_stream = conn.open_bidi_stream().map_err(|error| error.to_string())?;
        conn.cancel_stream(reset_stream, H3_REQUEST_CANCELLED)
            .map_err(|error| error.to_string())?;

        let empty_fin_stream = conn.open_bidi_stream().map_err(|error| error.to_string())?;
        conn.stream_send_all(empty_fin_stream, &[], true)
            .await
            .map_err(|error| error.to_string())?;
        conn.flush().await.map_err(|error| error.to_string())?;

        client_wait.cooperative_wait().await;
        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_server_bounds_buffered_request_bodies_per_stream() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        conn.set_max_raw_request_body_size(1024);

        // The oversized request is a stream-scoped policy rejection charged
        // from its DATA frame header, not a connection-terminal failure.
        let error = conn.recv_request().await.unwrap_err();
        if !matches!(error, HttpError::RawRequestBodyTooLarge { limit: 1024 }) {
            return Err(format!("unexpected oversized-request error: {error:?}"));
        }

        // The connection stays usable for the next, compliant request.
        let Some((stream_id, request)) = conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive the follow-up request".into());
        };
        if request.body().len() != 512 {
            return Err(format!(
                "unexpected follow-up body length: {}",
                request.body().len()
            ));
        }
        conn.send_response(
            stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(Vec::new())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;

        let oversized = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://localhost/upload")
            .body(vec![0u8; 16 * 1024])
            .unwrap();
        let error = client.send(oversized).await.unwrap_err();
        let reset_matches = matches!(
            &error,
            HttpError::H3PeerStreamReset {
                code: H3_EXCESSIVE_LOAD,
                ..
            }
        ) || matches!(
            &error,
            HttpError::Quic(starfish_quic::QuicError::StreamReset(H3_EXCESSIVE_LOAD))
        );
        if !reset_matches {
            return Err(format!("unexpected oversized-request result: {error:?}"));
        }

        let follow_up = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://localhost/upload")
            .body(vec![0u8; 512])
            .unwrap();
        let response = client.send(follow_up).await.map_err(|e| e.to_string())?;
        if response.status() != http::StatusCode::OK {
            return Err(format!(
                "unexpected follow-up status: {}",
                response.status()
            ));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_server_rejects_body_forbidden_and_informational_final_responses() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some((stream_id, request)) = conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive request".into());
        };
        if request.method() != http::Method::HEAD {
            return Err(format!("unexpected request method: {}", request.method()));
        }

        let head_body_error = conn
            .send_response(
                stream_id,
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"forbidden".to_vec())
                    .unwrap(),
            )
            .await
            .unwrap_err();
        if !matches!(&head_body_error, HttpError::H3Stream { message, .. } if message.contains("DATA is forbidden"))
        {
            return Err(format!("unexpected HEAD-body result: {head_body_error:?}"));
        }

        let informational_error = conn
            .send_response(
                stream_id,
                http::Response::builder()
                    .status(http::StatusCode::EARLY_HINTS)
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .unwrap_err();
        if !matches!(&informational_error, HttpError::H3Stream { message, .. } if message.contains("final-response API"))
        {
            return Err(format!(
                "unexpected informational response result: {informational_error:?}"
            ));
        }

        conn.send_response(
            stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(Vec::new())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;
        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::HEAD)
                    .uri("https://localhost/head")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if response.status() != http::StatusCode::OK || !response.body().is_empty() {
            return Err(format!("unexpected HEAD response: {response:?}"));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();
    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_client_applies_its_public_decoded_body_limit() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some((stream_id, _)) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("server did not receive request".into());
        };

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![b'x'; 4096]).unwrap();
        let compressed = encoder.finish().unwrap();
        conn.send_response(
            stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "gzip")
                .body(compressed)
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let late_push = conn
            .send_push(
                stream_id,
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/late.css")
                    .body(Vec::new())
                    .unwrap(),
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .unwrap_err();
        if !matches!(&late_push, HttpError::H3Stream { message, .. } if message.contains("no outstanding response"))
        {
            return Err(format!("unexpected late-push result: {late_push:?}"));
        }

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;
        client.set_max_decoded_body_size(1024);
        let result = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/compressed")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;

        if !matches!(result, Err(HttpError::DecodedBodyTooLarge { limit: 1024 })) {
            return Err(format!("unexpected bounded-decoding result: {result:?}"));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_client_applies_its_public_raw_compressed_body_limit() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(&vec![b'x'; 4096]).unwrap();
    let compressed = encoder.finish().unwrap();
    let raw_limit = compressed.len() - 1;

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some((stream_id, _)) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("server did not receive request".into());
        };

        conn.send_response(
            stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "gzip")
                .body(compressed)
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;
        client.set_max_raw_response_body_size(raw_limit);
        client.set_max_decoded_body_size(usize::MAX);
        let result = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/raw-compressed")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;

        if !matches!(
            result,
            Err(HttpError::RawResponseBodyTooLarge { limit }) if limit == raw_limit
        ) {
            return Err(format!("unexpected raw-body result: {result:?}"));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();
    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_client_applies_its_public_response_framing_limit() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some((stream_id, _)) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("server did not receive request".into());
        };
        conn.send_response(
            stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(Vec::new())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;
        client.set_max_response_framing_size(0);
        let result = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/framing-limit")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;

        if !matches!(
            result,
            Err(HttpError::H3ResponseFramingTooLarge { limit: 0 })
        ) {
            return Err(format!("unexpected framing-limit result: {result:?}"));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();
    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_client_can_pipeline_multiple_requests() {
    check_pipelined_responses(Pipeline::SecondReplyFirst);
}

#[test]
fn buffered_client_reads_second_response_before_a_serial_reply_larger_than_stream_credit() {
    check_pipelined_responses(Pipeline::Serial);
}

#[test]
fn streaming_open_waits_for_the_caller_to_collect_a_large_buffered_reply() {
    check_pipelined_responses(Pipeline::StreamingAfterBuffered);
}

#[test]
fn buffered_upload_releases_credit_for_a_serial_reply_before_reading_responses() {
    check_pipelined_responses(Pipeline::SerialWithUpload);
}

#[test]
fn buffered_upload_drives_a_push_before_the_server_reads_the_post() {
    check_pipelined_responses(Pipeline::PushWithUpload);
}

#[test]
fn buffered_upload_keeps_an_early_413_when_the_peer_stops_reading() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (sc, cc) = make_configs();
    const SIZE: usize = 300 * 1024;
    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(sc).await;
        let mut conn = server.accept().await.unwrap();
        let (_, mut exchange) = conn.accept_exchange().await.unwrap();
        exchange
            .send_response_headers(&exchange_fields(&[(":status", "413")]))
            .await
            .unwrap();
        // The reply also exceeds stream credit, so part of it is already
        // in the client's read-ahead buffer when the stop arrives.
        exchange.send_data(&vec![0x5a; SIZE]).await.unwrap();
        exchange.finish_send().await.unwrap();
        drop(exchange); // STOP_SENDING(H3_NO_ERROR), without reading the POST.
        let (id, request) = conn.recv_request().await.unwrap().unwrap();
        assert_eq!(request.uri().path(), "/next");
        conn.send_response(id, http::Response::new(Vec::new()))
            .await
            .unwrap();
    });
    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(client_address.address().await, "localhost", cc)
            .await
            .unwrap();
        let request = http::Request::post("https://localhost/large")
            .body(vec![0x3c; SIZE])
            .unwrap();
        let id = client.send_request(request).await.unwrap();
        assert!(client.connection_mut().quic_mut().stream_send_closed(id));
        let response = client.recv_response(id).await.unwrap();
        assert_eq!(response.status(), http::StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(response.body(), &vec![0x5a; SIZE]);
        let request = http::Request::get("https://localhost/next")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            client.send(request).await.unwrap().status(),
            http::StatusCode::OK
        );
    });
    reactor.run();
    client.unwrap_result();
    server.unwrap_result();
}

#[test]
fn buffered_upload_receives_an_early_response_on_its_own_stream() {
    use starfish_http::H3Event;
    use std::task::Poll;
    use std::time::Instant;

    const SIZE: usize = 300 * 1024;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (sc, cc) = make_configs();
    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(sc).await;
        let mut conn = server.accept().await.unwrap();
        let (head, mut exchange) = conn.accept_exchange().await.unwrap();
        assert!(head.iter().any(|(k, v)| k == ":method" && v == "POST"));
        exchange
            .send_response_headers(&exchange_fields(&[(":status", "200")]))
            .await
            .unwrap();
        // Neither direction fits in one stream window. The server makes
        // no more upload credit available until it has sent response FIN.
        exchange.send_data(&vec![0x5a; SIZE]).await.unwrap();
        exchange.finish_send().await.unwrap();
        let deadline = Instant::now() + test_phase_timeout();
        let mut received = 0;
        loop {
            assert!(
                Instant::now() < deadline,
                "POST stalled after {received} bytes"
            );
            match exchange.try_recv().await.unwrap() {
                Poll::Ready(Some(H3Event::Data(bytes))) => {
                    assert!(bytes.iter().all(|&b| b == 0x3c));
                    received += bytes.len();
                }
                Poll::Ready(None) => break,
                Poll::Pending => exchange.drive().await.unwrap(),
                event => panic!("unexpected upload event {event:?}"),
            }
        }
        assert_eq!(received, SIZE);
        drop(exchange);
        let (id, request) = conn.recv_request().await.unwrap().unwrap();
        assert_eq!(request.uri().path(), "/received-post");
        conn.send_response(id, http::Response::new(Vec::new()))
            .await
            .unwrap();
    });
    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(client_address.address().await, "localhost", cc)
            .await
            .unwrap();
        let request = http::Request::post("https://localhost/early")
            .body(vec![0x3c; SIZE])
            .unwrap();
        let id = client.send_request(request).await.unwrap();
        assert!(!client
            .connection_mut()
            .quic_mut()
            .has_pending_stream_data(id));
        let response = client.recv_response(id).await.unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body().len(), SIZE);
        assert!(response.body().iter().all(|&b| b == 0x5a));
        // The early response does not acknowledge receipt of the POST. Keep
        // driving loss recovery until the server confirms the full upload.
        let receipt = http::Request::get("https://localhost/received-post")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            client.send(receipt).await.unwrap().status(),
            http::StatusCode::OK
        );
    });
    reactor.run();
    server.unwrap_result();
    client.unwrap_result();
}

#[derive(Clone, Copy, PartialEq)]
enum Pipeline {
    SecondReplyFirst,
    Serial,
    SerialWithUpload,
    PushWithUpload,
    StreamingAfterBuffered,
}

fn check_pipelined_responses(case: Pipeline) {
    let body = if matches!(
        case,
        Pipeline::Serial | Pipeline::SerialWithUpload | Pipeline::StreamingAfterBuffered
    ) {
        vec![0x5a; 300 * 1024]
    } else {
        b"first".to_vec()
    };
    let expected = body.clone();
    let upload = if matches!(case, Pipeline::SerialWithUpload | Pipeline::PushWithUpload) {
        vec![0x3c; 300 * 1024]
    } else {
        Vec::new()
    };
    let expected_upload = upload.clone();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let listener = TestListener::new(&reactor);
    let client_address = listener.clone();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = listener.bind(server_config).await;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some((first_stream, first_request)) =
            conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive first request".into());
        };
        if case == Pipeline::PushWithUpload {
            conn.send_push(
                first_stream,
                http::Request::get("https://localhost/large")
                    .body(vec![])
                    .unwrap(),
                http::Response::new(vec![0x71; 300 * 1024]),
            )
            .await
            .map_err(|e| e.to_string())?;
        }
        let first_response = http::Response::builder()
            .status(http::StatusCode::OK)
            .header("x-path", "/one")
            .body(body)
            .unwrap();
        // In the upload case both directions exceed the initial stream
        // window. Request two receives no read credit until reply one drains.
        let pending = if matches!(
            case,
            Pipeline::SerialWithUpload | Pipeline::StreamingAfterBuffered
        ) {
            conn.send_response(first_stream, first_response)
                .await
                .map_err(|e| e.to_string())?;
            None
        } else {
            Some((first_stream, first_response))
        };
        let Some((second_stream, second_request)) =
            conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive second request".into());
        };

        if first_request.uri().path() != "/one" {
            return Err(format!(
                "unexpected first request path: {}",
                first_request.uri().path()
            ));
        }
        if second_request.uri().path() != "/two" {
            return Err(format!(
                "unexpected second request path: {}",
                second_request.uri().path()
            ));
        }

        if second_request.body() != &expected_upload {
            return Err("second request upload did not arrive intact".into());
        }
        let second_response = http::Response::builder()
            .status(http::StatusCode::OK)
            .header("x-path", "/two")
            .body(b"second".to_vec())
            .unwrap();
        let mut replies = vec![(second_stream, second_response)];
        replies.extend(pending);
        if case == Pipeline::Serial {
            replies.reverse();
        }
        for (stream, response) in replies {
            conn.send_response(stream, response)
                .await
                .map_err(|e| e.to_string())?;
        }

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let addr = client_address.address().await;
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;

        let first_request = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://localhost/one")
            .body(Vec::new())
            .unwrap();
        let second_request = http::Request::builder()
            .method(if upload.is_empty() {
                http::Method::GET
            } else {
                http::Method::POST
            })
            .uri("https://localhost/two")
            .body(upload)
            .unwrap();

        let first_stream = client
            .send_request(first_request)
            .await
            .map_err(|e| e.to_string())?;
        if case == Pipeline::StreamingAfterBuffered {
            check_streaming_transition(&mut client, first_stream, &expected).await;
            return Ok(true);
        }
        let second_stream = client
            .send_request(second_request)
            .await
            .map_err(|e| e.to_string())?;

        let second_response = client
            .recv_response(second_stream)
            .await
            .map_err(|e| e.to_string())?;
        let first_response = client
            .recv_response(first_stream)
            .await
            .map_err(|e| e.to_string())?;

        if case == Pipeline::PushWithUpload {
            let push = client.recv_push().await.map_err(|e| e.to_string())?;
            assert_eq!(push.push_id, 0);
            assert_eq!(push.body.len(), 300 * 1024);
            assert!(push.body.iter().all(|&b| b == 0x71));
        }
        if second_response
            .headers()
            .get("x-path")
            .and_then(|value| value.to_str().ok())
            != Some("/two")
        {
            return Err("unexpected second response headers".into());
        }
        if second_response.body().as_slice() != b"second" {
            return Err(format!(
                "unexpected second response body: {:?}",
                second_response.body()
            ));
        }
        if first_response
            .headers()
            .get("x-path")
            .and_then(|value| value.to_str().ok())
            != Some("/one")
        {
            return Err("unexpected first response headers".into());
        }
        if first_response.body() != &expected {
            return Err(format!(
                "unexpected first response body ({} bytes)",
                first_response.body().len()
            ));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

async fn check_streaming_transition(client: &mut H3Client, first: u64, expected: &[u8]) {
    use starfish_http::H3Event;
    use std::task::Poll;
    use std::time::Instant;

    let fields = exchange_fields(&[
        (":method", "GET"),
        (":scheme", "https"),
        (":authority", "localhost"),
        (":path", "/two"),
    ]);
    assert!(matches!(
        client.open_exchange(&fields).await,
        Err(HttpError::LocalPolicy(_))
    ));
    {
        let mut driver = client.multiplex();
        assert!(matches!(
            driver.open(&fields).await,
            Err(HttpError::LocalPolicy(_))
        ));
    }
    // The serial peer cannot finish this reply until the client reads more
    // than one window. The refused opens must leave both the reader and
    // the next request stream ID available.
    assert_eq!(client.recv_response(first).await.unwrap().body(), expected);
    let mut driver = client.multiplex();
    let second = driver.open(&fields).await.unwrap();
    assert_eq!(second.stream_id(), first + 4);
    driver
        .exchange(&second)
        .unwrap()
        .finish_send()
        .await
        .unwrap();
    let deadline = Instant::now() + test_phase_timeout();
    let mut headers_seen = false;
    let mut body = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "streaming reply stalled");
        let event = driver.exchange(&second).unwrap().try_recv().await.unwrap();
        match event {
            Poll::Ready(Some(H3Event::Headers(fields))) => {
                assert!(fields.iter().any(|(k, v)| k == "x-path" && v == "/two"));
                headers_seen = true;
            }
            Poll::Ready(Some(H3Event::Data(bytes))) => body.extend_from_slice(&bytes),
            Poll::Ready(None) => break,
            Poll::Pending => driver.drive().await.unwrap(),
            event => panic!("unexpected streaming reply {event:?}"),
        }
    }
    assert!(headers_seen);
    assert_eq!(body, b"second");
}

#[test]
fn h3_split_workflows_cancel_abandoned_streams_and_forget_method_state() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();
    let (cancellation_complete, client_done) = std::sync::mpsc::channel();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some((first_stream, first_request)) =
            conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive first request".into());
        };
        if first_request.uri().path() != "/server-abandons" {
            return Err(format!(
                "unexpected first request path: {}",
                first_request.uri().path()
            ));
        }
        if !conn
            .abandon_request(first_stream)
            .await
            .map_err(|e| e.to_string())?
            || conn
                .abandon_request(first_stream)
                .await
                .map_err(|e| e.to_string())?
        {
            return Err("server abandonment was not idempotent".into());
        }

        // Keep driving QUIC so a queued or lost RESET_STREAM can reach the
        // client even when the first flush did not deliver it.
        while matches!(
            client_done.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            conn.poll().await.map_err(|e| e.to_string())?;
        }

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let result = async {
            let mut client = H3Client::connect(addr, "localhost", client_config)
                .await
                .map_err(|e| e.to_string())?;

            let first_stream = client
                .send_request(
                    http::Request::builder()
                        .method(http::Method::GET)
                        .uri("https://localhost/server-abandons")
                        .body(Vec::new())
                        .unwrap(),
                )
                .await
                .map_err(|e| e.to_string())?;
            match client.recv_response(first_stream).await {
                Err(HttpError::H3PeerStreamReset {
                    code: H3_REQUEST_CANCELLED,
                    ..
                })
                | Err(HttpError::Quic(starfish_quic::QuicError::StreamReset(
                    H3_REQUEST_CANCELLED,
                ))) => {}
                other => {
                    return Err(format!(
                        "expected peer cancellation on stream {first_stream}, got {other:?}"
                    ))
                }
            }

            let second_stream = client
                .send_request(
                    http::Request::builder()
                        .method(http::Method::GET)
                        .uri("https://localhost/client-abandons")
                        .body(Vec::new())
                        .unwrap(),
                )
                .await
                .map_err(|e| e.to_string())?;
            if !client
                .abandon_response(second_stream)
                .map_err(|e| e.to_string())?
                || client
                    .abandon_response(second_stream)
                    .map_err(|e| e.to_string())?
            {
                return Err("client abandonment was not idempotent".into());
            }
            if client.recv_response(second_stream).await.is_ok() {
                return Err("client-abandoned response unexpectedly remained readable".into());
            }

            // A subsequent request flushes the queued cancellation without an
            // unbounded poll waiting for a peer response.
            let flush_stream = client
                .send_request(
                    http::Request::builder()
                        .method(http::Method::GET)
                        .uri("https://localhost/flush-cancel")
                        .body(Vec::new())
                        .unwrap(),
                )
                .await
                .map_err(|e| e.to_string())?;
            client
                .abandon_response(flush_stream)
                .map_err(|e| e.to_string())?;
            Ok::<bool, String>(true)
        }
        .await;
        let _ = cancellation_complete.send(());
        result
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_client_receives_server_push() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();
    let mut push_encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    push_encoder.write_all(b"body { color: black; }").unwrap();
    let pushed_wire_body = push_encoder.finish().unwrap();
    let expected_pushed_wire_body = pushed_wire_body.clone();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some((stream_id, request)) = conn.recv_request().await.map_err(|e| e.to_string())?
        else {
            return Err("server did not receive request".into());
        };
        if request.uri().path() != "/" {
            return Err(format!("unexpected request path: {}", request.uri().path()));
        }

        let invalid_push = conn
            .send_push(
                stream_id,
                http::Request::builder()
                    .method(http::Method::HEAD)
                    .uri("https://localhost/head.css")
                    .body(Vec::new())
                    .unwrap(),
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"forbidden".to_vec())
                    .unwrap(),
            )
            .await
            .unwrap_err();
        if !matches!(&invalid_push, HttpError::H3Stream { message, .. } if message.contains("DATA is forbidden"))
        {
            return Err(format!("unexpected pushed HEAD-body result: {invalid_push:?}"));
        }

        conn.send_push(
            stream_id,
            http::Request::builder()
                .method(http::Method::GET)
                .uri("https://localhost/style.css")
                .body(Vec::new())
                .unwrap(),
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header("content-type", "text/css")
                .header(http::header::CONTENT_ENCODING, "gzip")
                .body(pushed_wire_body)
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        conn.send_push(
            stream_id,
            http::Request::builder()
                .method(http::Method::GET)
                .uri("https://localhost/plain.css")
                .body(Vec::new())
                .unwrap(),
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header("content-type", "text/css")
                .body(b"body { color: blue; }".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        conn.send_response(
            stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header("content-type", "text/html")
                .body(b"<html></html>".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|e| e.to_string())?;
        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if response.body().as_slice() != b"<html></html>" {
            return Err(format!("unexpected response body: {:?}", response.body()));
        }

        let first_push = client.recv_push().await.map_err(|e| e.to_string())?;
        let second_push = client.recv_push().await.map_err(|e| e.to_string())?;
        let (pushed, plain_push) = match (first_push.push_id, second_push.push_id) {
            (0, 1) => (first_push, second_push),
            (1, 0) => (second_push, first_push),
            ids => return Err(format!("unexpected push IDs: {ids:?}")),
        };

        if pushed
            .request_headers
            .iter()
            .find(|(name, _)| name == ":path")
            .map(|(_, value)| value.as_ref())
            != Some(b"/style.css".as_slice())
            || pushed
                .response_headers
                .iter()
                .find(|(name, _)| name == "content-encoding")
                .map(|(_, value)| value.as_ref())
                != Some(b"gzip".as_slice())
            || pushed.body != expected_pushed_wire_body
        {
            return Err(format!("unexpected pushed response: {:?}", pushed));
        }

        if plain_push
            .request_headers
            .iter()
            .find(|(name, _)| name == ":path")
            .map(|(_, value)| value.as_ref())
            != Some(b"/plain.css".as_slice())
            || plain_push
                .response_headers
                .iter()
                .any(|(name, _)| name == "content-encoding")
            || plain_push.body.as_slice() != b"body { color: blue; }"
        {
            return Err(format!("unexpected plain pushed response: {plain_push:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn h3_decoded_push_uses_promised_method_and_client_decoding_policy() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();
    let cases = ["gzip", "limit", "head", "corrupt", "identity"];
    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config).await?;
        let mut conn = server.accept().await?;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(b"push").unwrap();
        let encoded = gzip.finish().unwrap();
        for case in cases {
            let (parent, request) = conn.recv_request().await?.ok_or(HttpError::UnexpectedEof)?;
            assert_eq!(request.headers()["x-request"].as_bytes(), b"\xff\x80");
            let method = if case == "head" {
                http::Method::HEAD
            } else {
                http::Method::GET
            };
            let promise = http::Request::builder()
                .method(method)
                .uri(format!("https://localhost/assets/{case}"))
                .header("x-promise", b"\xfe".as_slice())
                .body(Vec::new())
                .unwrap();
            let mut push = http::Response::builder()
                .status(200)
                .header("x-push", b"\xff".as_slice());
            if case != "identity" {
                push = push.header(http::header::CONTENT_ENCODING, "gzip");
            }
            let body = match case {
                "head" => {
                    push = push.header(http::header::CONTENT_LENGTH, encoded.len());
                    Vec::new()
                }
                "corrupt" => b"invalid gzip".to_vec(),
                "identity" => b"plain".to_vec(),
                _ => encoded.clone(),
            };
            conn.send_push(parent, promise, push.body(body).unwrap())
                .await?;
            conn.send_response(
                parent,
                http::Response::builder()
                    .header("x-reply", b"\xfd".as_slice())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await?;
        }
        Ok::<(), HttpError>(())
    });
    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config).await?;
        for (id, case) in cases.into_iter().enumerate() {
            client.set_max_decoded_body_size(if case == "limit" { 3 } else { 4 });
            let reply = client
                .send(
                    http::Request::get("https://localhost/")
                        .header("x-request", b"\xff\x80".as_slice())
                        .body(Vec::new())
                        .unwrap(),
                )
                .await?;
            assert_eq!(reply.headers()["x-reply"].as_bytes(), b"\xfd");
            let result = client.recv_push_decoded().await;
            if case == "limit" {
                assert!(matches!(
                    result,
                    Err(HttpError::DecodedBodyTooLarge { limit: 3 })
                ));
                continue;
            }
            if case == "corrupt" {
                assert!(result.unwrap_err().is_content_decoding());
                continue;
            }
            let pushed = result?;
            assert_eq!(pushed.push_id, id as u64);
            assert!(pushed
                .request_headers
                .contains(&(":path".into(), format!("/assets/{case}").into())));
            assert!(pushed
                .request_headers
                .iter()
                .any(|(name, value)| name == "x-promise" && value.as_ref() == b"\xfe"));
            let response = pushed.response;
            assert_eq!(response.version(), http::Version::HTTP_3);
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["x-push"].as_bytes(), b"\xff");
            match case {
                "gzip" => {
                    assert_eq!(response.body(), b"push");
                    assert!(!response
                        .headers()
                        .contains_key(http::header::CONTENT_ENCODING));
                    assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "4");
                }
                "head" => {
                    assert!(response.body().is_empty());
                    assert_eq!(response.headers()[http::header::CONTENT_ENCODING], "gzip");
                    assert!(response
                        .headers()
                        .contains_key(http::header::CONTENT_LENGTH));
                }
                _ => assert_eq!(response.body(), b"plain"),
            }
        }
        Ok::<(), HttpError>(())
    });
    reactor.run();
    server.unwrap_result().unwrap();
    client.unwrap_result().unwrap();
}

#[test]
fn h3_client_cancel_push_retires_the_server_stream_and_preserves_the_connection() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_config, client_config) = make_configs();

    let server = reactor.spawn_with_result(async move {
        let mut server = H3Server::bind(addr, server_config)
            .await
            .map_err(|error| error.to_string())?;
        let mut conn = server.accept().await.map_err(|error| error.to_string())?;

        let Some((first_stream_id, first_request)) = conn
            .recv_request()
            .await
            .map_err(|error| error.to_string())?
        else {
            return Err("server did not receive the first request".into());
        };
        if first_request.uri().path() != "/first" {
            return Err(format!(
                "unexpected first request path: {}",
                first_request.uri().path()
            ));
        }

        let push_id = conn
            .send_push(
                first_stream_id,
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/cancelled.css")
                    .body(Vec::new())
                    .unwrap(),
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(vec![b'x'; 64 * 1024])
                    .unwrap(),
            )
            .await
            .map_err(|error| format!("sending the push: {error}"))?;
        if push_id != 0 {
            return Err(format!("unexpected first push ID: {push_id}"));
        }
        conn.send_response(
            first_stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"first".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|error| format!("sending the first response: {error}"))?;

        // recv_request polls the control stream first. The client's
        // CANCEL_PUSH therefore removes the push association and asks the
        // endpoint to retire its QUIC stream before this next exchange.
        let Some((second_stream_id, second_request)) = conn
            .recv_request()
            .await
            .map_err(|error| format!("receiving the second request: {error}"))?
        else {
            return Err("server did not receive the second request".into());
        };
        if second_request.uri().path() != "/second" {
            return Err(format!(
                "unexpected second request path: {}",
                second_request.uri().path()
            ));
        }
        conn.send_response(
            second_stream_id,
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"second".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|error| format!("sending the second response: {error}"))?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = H3Client::connect(addr, "localhost", client_config)
            .await
            .map_err(|error| error.to_string())?;
        let first_stream_id = client
            .send_request(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/first")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let first_response = client
            .recv_response(first_stream_id)
            .await
            .map_err(|error| format!("receiving the first response: {error}"))?;
        if first_response.body().as_slice() != b"first" {
            return Err(format!("unexpected first response: {first_response:?}"));
        }

        client
            .cancel_push(0)
            .await
            .map_err(|error| format!("cancelling the push: {error}"))?;

        let second_response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/second")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|error| format!("exchanging the second request: {error}"))?;
        if second_response.body().as_slice() != b"second" {
            return Err(format!("unexpected second response: {second_response:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    let server_result = server.unwrap_result();
    let client_result = client.unwrap_result();
    assert_eq!((server_result, client_result), (Ok(true), Ok(true)));
}
