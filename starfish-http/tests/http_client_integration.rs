use rcgen::{CertifiedKey, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_http::h1::server::H1Server;
use starfish_http::{
    ContentCoding, ContentDecodingError, HttpClient, HttpError, HttpServer, ProxyConfig,
};
use starfish_reactor::cooperative_io::async_read::AsyncReadExtension;
use starfish_reactor::cooperative_io::async_write::AsyncWriteExtension;
use starfish_reactor::cooperative_io::tcp_listener::TcpListener;
use starfish_reactor::reactor::Reactor;
use starfish_tls::tls_server::TlsServer;
use std::io::Write;
use std::net::SocketAddr;

fn next_addr() -> SocketAddr {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    drop(socket);
    addr
}

fn generate_self_signed_cert() -> Result<CertifiedKey, rcgen::Error> {
    let subject_alt_names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let mut params = rcgen::CertificateParams::new(subject_alt_names)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");

    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;
    Ok(CertifiedKey { cert, key_pair })
}

fn make_tls_configs() -> (ServerConfig, ClientConfig) {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let certified = generate_self_signed_cert().unwrap();
    let key_der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

    let server_tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key_der)
        .unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let mut client_tls = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_tls.alpn_protocols = vec![b"http/1.1".to_vec()];

    (server_tls, client_tls)
}

mod terminal_and_tls {
    use super::*;
    use starfish_reactor::cooperative_io::{
        async_read::AsyncRead, async_write::AsyncWrite, io_timeout::IOTimeout,
        tcp_stream::TcpStream,
    };
    use starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep;
    use starfish_tls::tls_client::TlsClient;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(5);

    async fn reject_upload(stream: impl AsyncRead + AsyncWrite) {
        let mut server = H1Server::new(stream);
        server.set_max_raw_request_body_size(8);
        assert!(matches!(
            server.recv_request().await,
            Err(HttpError::RawRequestBodyTooLarge { limit: 8 })
        ));
        let response = http::Response::builder()
            .status(413)
            .body(b"too large".to_vec())
            .unwrap();
        server.send_error_response(response).await.unwrap();
        server.shutdown(TIMEOUT).await.unwrap();
    }

    async fn upload(mut stream: impl AsyncRead + AsyncWrite, deadline: Option<IOTimeout>) {
        // Larger than both H1's read buffer and a single TLS record.
        let mut wire =
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 32768\r\n\r\n".to_vec();
        wire.extend_from_slice(&[b'x'; 32768]);
        stream
            .write_all_with_timeout(&wire, &deadline)
            .await
            .unwrap();
        let mut received = Vec::new();
        let mut buf = [0; 1024];
        loop {
            let n = stream.read_with_timeout(&mut buf, &deadline).await.unwrap();
            if n == 0 {
                break;
            } // Requires close_notify on TLS.
            received.extend_from_slice(&buf[..n]);
        }
        assert!(received.starts_with(b"HTTP/1.1 413 "));
        assert!(received.ends_with(b"\r\n\r\ntoo large"));
        stream.shutdown_write_with_timeout(&deadline).await.unwrap();
    }

    #[test]
    fn terminal_response_reaches_tcp_and_tls_clients_with_unread_upload_data() {
        for encrypted in [false, true] {
            let (server_config, client_config) = make_tls_configs();
            let reactor = Reactor::new();
            let exchange = reactor.spawn_with_result(async move {
                let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let deadline = Some(IOTimeout::from_duration(TIMEOUT));
                let client = Reactor::with_local(|r| {
                    r.spawn_with_result(async move {
                        let socket = TcpStream::connect_with_timeout(addr, &deadline)
                            .await
                            .unwrap();
                        if encrypted {
                            let tls = TlsClient::new_with_timeout(
                                socket,
                                client_config,
                                "localhost",
                                &deadline,
                            )
                            .await
                            .unwrap();
                            upload(tls, deadline).await;
                        } else {
                            upload(socket, deadline).await;
                        }
                    })
                });
                let (socket, _) = listener.accept_with_timeout(&deadline).await.unwrap();
                if encrypted {
                    let tls = TlsServer::new_with_timeout(socket, server_config, &deadline)
                        .await
                        .unwrap();
                    reject_upload(tls).await;
                } else {
                    reject_upload(socket).await;
                }
                client.await
            });
            reactor.run();
            exchange.unwrap_result();
        }
    }

    async fn receive_head(stream: &mut impl AsyncRead, deadline: &Option<IOTimeout>) -> Vec<u8> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            assert!(head.len() < 8192);
            let mut byte = [0];
            stream
                .read_exact_with_timeout(&mut byte, deadline)
                .await
                .unwrap();
            head.push(byte[0]);
        }
        head
    }

    #[test]
    fn shutdown_times_out_while_peer_keeps_its_write_side_open() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Some(IOTimeout::from_duration(TIMEOUT));
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut peer = TcpStream::connect_with_timeout(addr, &deadline)
                        .await
                        .unwrap();
                    // Release a stuck server even if its deadline fails to fire.
                    let mut byte = [0];
                    assert_eq!(
                        peer.read_with_timeout(&mut byte, &deadline).await.unwrap(),
                        0
                    );
                    cooperative_sleep(Duration::from_secs(1)).await;
                })
            });
            let (stream, _) = listener.accept_with_timeout(&deadline).await.unwrap();
            let server = H1Server::new(stream);
            let error = server
                .shutdown(Duration::from_millis(100))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            client.await;
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn http10_pool_reuses_fixed_length_then_replaces_faulty_transfer_framing() {
        let reactor = Reactor::new();
        let exchange = reactor.spawn_with_result(async {
            let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Some(IOTimeout::monotonic(TIMEOUT));
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = HttpClient::new();
                    client.set_read_timeout(Some(TIMEOUT));
                    client.set_write_timeout(Some(TIMEOUT));
                    let request = |path: &str| {
                        http::Request::get(format!("http://{addr}/{path}"))
                            .body(Vec::new())
                            .unwrap()
                    };
                    assert_eq!(client.send(request("first")).await.unwrap().body(), b"ok");
                    assert!(matches!(
                        client.send(request("second")).await,
                        Err(HttpError::Parse(_))
                    ));
                    assert_eq!(client.send(request("third")).await.unwrap().status(), 204);
                })
            });
            let (mut first, _) = listener.accept_with_timeout(&deadline).await.unwrap();
            for (path, framing) in [
                ("first", "Content-Length: 2\r\n\r\nok"),
                ("second", "Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            ] {
                assert!(receive_head(&mut first, &deadline)
                    .await
                    .starts_with(format!("GET /{path} ").as_bytes()));
                let response = format!("HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n{framing}");
                first
                    .write_all_with_timeout(response.as_bytes(), &deadline)
                    .await
                    .unwrap();
            }
            // Keep the first peer open so a server close cannot force the replacement.
            let (mut replacement, _) = listener.accept_with_timeout(&deadline).await.unwrap();
            assert!(receive_head(&mut replacement, &deadline)
                .await
                .starts_with(b"GET /third "));
            replacement
                .write_all_with_timeout(b"HTTP/1.1 204 No Content\r\n\r\n", &deadline)
                .await
                .unwrap();
            client.await;
        });
        reactor.run();
        exchange.unwrap_result();
    }

    #[test]
    fn range_negotiation_preserves_the_callers_choice_on_the_wire() {
        let reactor = Reactor::new();
        let exchange = reactor.spawn_with_result(async {
            let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Some(IOTimeout::from_duration(TIMEOUT));
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = HttpClient::new();
                    client.set_read_timeout(Some(TIMEOUT));
                    client.set_write_timeout(Some(TIMEOUT));
                    for encoding in [None, Some("gzip")] {
                        let mut request = http::Request::get(format!("http://{addr}/file"))
                            .header("range", "bytes=2-");
                        if let Some(value) = encoding {
                            request = request.header("accept-encoding", value);
                        }
                        let response = client
                            .send(request.body(Vec::new()).unwrap())
                            .await
                            .unwrap();
                        assert_eq!(response.status(), 206);
                        assert_eq!(response.body(), b"cd");
                    }
                })
            });
            let (mut stream, _) = listener.accept_with_timeout(&deadline).await.unwrap();
            for expected in ["identity", "gzip"] {
                let head = String::from_utf8(receive_head(&mut stream, &deadline).await)
                    .unwrap()
                    .to_ascii_lowercase();
                assert!(head.contains("range: bytes=2-\r\n"));
                assert_eq!(head.matches("accept-encoding:").count(), 1);
                assert!(head.contains(&format!("accept-encoding: {expected}\r\n")));
                let response = b"HTTP/1.1 206 Partial Content\r\n\
                                 Content-Range: bytes 2-3/4\r\nContent-Length: 2\r\n\r\ncd";
                stream
                    .write_all_with_timeout(response, &deadline)
                    .await
                    .unwrap();
            }
            client.await;
        });
        reactor.run();
        exchange.unwrap_result();
    }

    #[test]
    fn https_checkout_reuses_a_quiet_connection_with_default_tickets() {
        let (server_config, client_config) = make_tls_configs();
        assert!(server_config.send_tls13_tickets > 0);
        let reactor = Reactor::new();
        let exchange = reactor.spawn_with_result(async move {
            let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let deadline = Some(IOTimeout::from_duration(TIMEOUT));
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = HttpClient::new();
                    client.set_read_timeout(Some(TIMEOUT));
                    client.set_write_timeout(Some(TIMEOUT));
                    client.set_tls_config(client_config);
                    for path in ["first", "second"] {
                        let request = http::Request::get(format!("https://{addr}/{path}"))
                            .body(Vec::new())
                            .unwrap();
                        assert_eq!(client.send(request).await.unwrap().status(), 204);
                    }
                })
            });
            let (tcp, _) = listener.accept_with_timeout(&deadline).await.unwrap();
            let mut tls = TlsServer::new_with_timeout(tcp, server_config, &deadline)
                .await
                .unwrap();
            assert_eq!(
                tls.protocol_version(),
                Some(rustls::ProtocolVersion::TLSv1_3)
            );
            for path in ["first", "second"] {
                assert!(receive_head(&mut tls, &deadline)
                    .await
                    .starts_with(format!("GET /{path} ").as_bytes()));
                tls.write_all_with_timeout(b"HTTP/1.1 204 No Content\r\n\r\n", &deadline)
                    .await
                    .unwrap();
            }
            client.await;
        });
        reactor.run();
        exchange.unwrap_result();
    }

    #[test]
    fn http_client_checks_alpn_before_http_bytes_directly_and_in_tunnels() {
        for (protocol, proxy) in [
            ("", false),
            ("http/1.1", false),
            ("h2", false),
            ("h2", true),
        ] {
            let (mut server_config, mut client_config) = make_tls_configs();
            server_config.send_tls13_tickets = 0;
            if !protocol.is_empty() {
                server_config
                    .alpn_protocols
                    .push(protocol.as_bytes().to_vec());
            }
            client_config.alpn_protocols.push(b"h2".to_vec());
            let reactor = Reactor::new();
            let exchange = reactor.spawn_with_result(async move {
                let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let deadline = Some(IOTimeout::from_duration(TIMEOUT));
                let client = Reactor::with_local(|r| {
                    r.spawn_with_result(async move {
                        let mut client = HttpClient::new();
                        client.set_tls_config(client_config);
                        client.set_read_timeout(Some(TIMEOUT));
                        client.set_write_timeout(Some(TIMEOUT));
                        if proxy {
                            client.set_proxy(Some(
                                ProxyConfig::parse(&format!("http://{addr}")).unwrap(),
                            ));
                        }
                        let request =
                            http::Request::get(format!("https://localhost:{}/", addr.port()))
                                .body(Vec::new())
                                .unwrap();
                        client.send(request).await
                    })
                });
                let (mut socket, _) = listener.accept_with_timeout(&deadline).await.unwrap();
                if proxy {
                    assert!(receive_head(&mut socket, &deadline)
                        .await
                        .starts_with(b"CONNECT "));
                    socket
                        .write_all_with_timeout(b"HTTP/1.1 200 OK\r\n\r\n", &deadline)
                        .await
                        .unwrap();
                }
                let mut tls = TlsServer::new_with_timeout(socket, server_config, &deadline)
                    .await
                    .unwrap();
                if protocol == "h2" {
                    assert!(matches!(client.await, Err(HttpError::LocalPolicy(_))));
                    let read = tls.read_with_timeout(&mut [0; 1], &deadline).await;
                    match read {
                        Ok(n) => assert_eq!(n, 0),
                        Err(e) => assert!(
                            matches!(
                                e.kind(),
                                std::io::ErrorKind::UnexpectedEof
                                    | std::io::ErrorKind::ConnectionReset
                            ),
                            "{e}"
                        ),
                    }
                } else {
                    assert!(receive_head(&mut tls, &deadline)
                        .await
                        .starts_with(b"GET / HTTP/1.1"));
                    tls.write_all_with_timeout(b"HTTP/1.1 204 No Content\r\n\r\n", &deadline)
                        .await
                        .unwrap();
                    assert_eq!(client.await.unwrap().status(), 204);
                }
            });
            reactor.run();
            exchange.unwrap_result();
        }
    }
}

#[test]
fn stalled_tls_handshake_honors_http_timeout_directly_and_through_proxies() {
    use std::io::{BufRead, BufReader, Read};
    use std::time::Duration;

    for proxy_scheme in [None, Some("http"), Some("socks5")] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut socket = BufReader::new(socket);
            if proxy_scheme == Some("http") {
                let mut line = String::new();
                socket.read_line(&mut line).unwrap();
                assert!(line.starts_with("CONNECT "));
                while line != "\r\n" {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).unwrap(), 0);
                }
                socket
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
                    .unwrap();
            } else if proxy_scheme == Some("socks5") {
                let mut greeting = [0; 3];
                socket.read_exact(&mut greeting).unwrap();
                assert_eq!(greeting, [5, 1, 0]);
                socket.get_mut().write_all(&[5, 0]).unwrap();
                let mut connect = [0; 10];
                socket.read_exact(&mut connect).unwrap();
                assert_eq!(connect[..4], [5, 1, 0, 1]);
                socket
                    .get_mut()
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .unwrap();
            }
            let mut header = [0; 5];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 22);
            let len = u16::from_be_bytes([header[3], header[4]]);
            socket.read_exact(&mut vec![0; usize::from(len)]).unwrap();
            // Stay silent until the client closes or the independent watchdog fires.
            let _ = std::io::copy(&mut socket, &mut std::io::sink());
        });
        let reactor = Reactor::new();
        let result = reactor.spawn_with_result(async move {
            let mut client = HttpClient::new();
            if let Some(scheme) = proxy_scheme {
                client.set_proxy(Some(
                    ProxyConfig::parse(&format!("{scheme}://{addr}")).unwrap(),
                ));
                client.set_write_timeout(Some(Duration::from_millis(300)));
            } else {
                client.set_read_timeout(Some(Duration::from_millis(300)));
            }
            let request = http::Request::get(format!("https://{addr}/"))
                .body(Vec::new())
                .unwrap();
            client.send(request).await
        });
        reactor.run();
        let result = result.unwrap_result();
        peer.join().unwrap();
        assert!(
            matches!(result, Err(HttpError::Timeout)),
            "proxy={proxy_scheme:?}: {result:?}"
        );
    }
}

#[test]
fn h1_server_distinguishes_idle_tls_eof_from_a_truncated_next_request() {
    use starfish_reactor::cooperative_io::tcp_stream::TcpStream;
    use starfish_tls::tls_client::TlsClient;
    for partial in [false, true] {
        let addr = next_addr();
        let (server_tls, client_tls) = make_tls_configs();
        let reactor = Reactor::new();
        let server = reactor.spawn_with_result(async move {
            let mut listener = TcpListener::bind(addr).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let tls = TlsServer::new(stream, server_tls).await.unwrap();
            let mut server = H1Server::new(tls);
            assert_eq!(server.recv_request().await.unwrap().unwrap().uri(), "/");
            server
                .send_response(
                    http::Response::builder()
                        .status(204)
                        .body(Vec::new())
                        .unwrap(),
                )
                .await
                .unwrap();
            let next = server.recv_request().await;
            if partial {
                assert!(matches!(next, Err(HttpError::UnexpectedEof)));
            } else {
                assert!(next.unwrap().is_none());
            }
        });
        let client = reactor.spawn_with_result(async move {
            let socket = TcpStream::connect(addr).await.unwrap();
            let mut tls = TlsClient::new(socket, client_tls, "localhost")
                .await
                .unwrap();
            let mut wire = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec();
            if partial {
                wire.extend_from_slice(b"GET /next");
            }
            tls.write_all(&wire).await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                tls.read_exact(&mut byte).await.unwrap();
                headers.push(byte[0]);
            }
            // Drop the transport without sending close_notify.
        });
        reactor.run();
        client.unwrap_result();
        server.unwrap_result();
    }
}

#[test]
fn https_response_framing_distinguishes_tls_shutdown_from_tcp_eof() {
    use starfish_reactor::cooperative_io::async_write::AsyncWrite;
    for (fixed_length, clean_shutdown) in [(false, false), (false, true), (true, false)] {
        let addr = next_addr();
        let (server_tls, client_tls) = make_tls_configs();
        let reactor = Reactor::new();
        let server = reactor.spawn_with_result(async move {
            let mut listener = TcpListener::bind(addr).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let tls = TlsServer::new(stream, server_tls).await.unwrap();
            let mut conn = H1Server::new(tls);
            conn.recv_request().await.unwrap().unwrap();
            let mut tls = conn.into_connection().into_stream();
            let length = if fixed_length {
                "Content-Length: 4\r\n"
            } else {
                ""
            };
            let wire = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{length}\r\ndata");
            tls.write_all(wire.as_bytes()).await.unwrap();
            if clean_shutdown {
                tls.close().await.unwrap();
            }
        });
        let client = reactor.spawn_with_result(async move {
            let mut client = HttpClient::new();
            client.set_tls_config(client_tls);
            client.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let req = http::Request::get(format!("https://localhost:{}/", addr.port()))
                .body(Vec::new())
                .unwrap();
            client.send(req).await
        });
        reactor.run();
        server.unwrap_result();
        let result = client.unwrap_result();
        if clean_shutdown || fixed_length {
            assert_eq!(result.unwrap().body(), b"data");
        } else {
            assert!(
                matches!(result, Err(HttpError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof)
            );
        }
    }
}

#[test]
fn http11_server_flushes_continue_before_client_sends_body() {
    use starfish_reactor::cooperative_io::{io_timeout::IOTimeout, tcp_stream::TcpStream};

    let reactor = Reactor::new();
    let addr = next_addr();
    let server = reactor.spawn_with_result(async move {
        let mut listener = HttpServer::bind(addr).await?;
        let mut conn = listener.accept().await?;
        let request = conn.recv_request().await?.ok_or(HttpError::UnexpectedEof)?;
        assert_eq!(request.body(), b"data");
        conn.send_response(
            http::Response::builder()
                .status(204)
                .body(Vec::new())
                .unwrap(),
        )
        .await
    });
    let client = reactor.spawn_with_result(async move {
        let timeout = Some(IOTimeout::Duration(std::time::Duration::from_secs(5)));
        let mut stream = TcpStream::connect_with_timeout(addr, &timeout).await?;
        stream.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n").await?;
        stream.flush().await?;
        let mut interim = [0; b"HTTP/1.1 100 Continue\r\n\r\n".len()];
        stream.read_exact_with_timeout(&mut interim, &timeout).await?;
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        stream.write_all(b"data").await?;
        stream.flush().await?;
        let mut response = [0; b"HTTP/1.1 204 No Content\r\n\r\n".len()];
        stream.read_exact_with_timeout(&mut response, &timeout).await?;
        assert_eq!(&response, b"HTTP/1.1 204 No Content\r\n\r\n");
        Ok::<(), std::io::Error>(())
    });
    reactor.run();
    client.unwrap_result().unwrap();
    server.unwrap_result().unwrap();
}

#[test]
fn redirect_chain_keeps_upload_metadata_only_while_preserving_the_body() {
    for (method, rewrite) in [
        (http::Method::POST, 301),
        (http::Method::POST, 302),
        (http::Method::PUT, 303),
    ] {
        let reactor = Reactor::new();
        let addr = next_addr();
        let upload = method.clone();
        let is_put = method == http::Method::PUT;
        let server = reactor.spawn_with_result(async move {
            let mut listener = HttpServer::bind(addr).await.unwrap();
            let mut conn = listener.accept().await.unwrap();
            let mut requests = Vec::new();
            let mut hops = vec![307u16, 308];
            if is_put {
                hops.extend([301, 302]);
            }
            hops.extend([rewrite, 307, 200]);
            for (hop, status) in hops.into_iter().enumerate() {
                requests.push(conn.recv_request().await.unwrap().unwrap());
                let mut response = http::Response::builder().status(status);
                if status != 200 {
                    response = response.header(http::header::LOCATION, format!("/hop/{hop}"));
                }
                conn.send_response(response.body(Vec::new()).unwrap())
                    .await
                    .unwrap();
            }
            requests
        });
        let client = reactor.spawn_with_result(async move {
            let request = http::Request::builder()
                .method(upload)
                .uri(format!("http://{addr}/first"))
                .header(http::header::CONTENT_RANGE, "bytes 0-5/12")
                .header("content-digest", "sha-256=:YWJjZA==:")
                .header("repr-digest", "sha-256=:YWJjZA==:")
                .header("digest", "sha-256=YWJjZA==")
                .header(http::header::LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
                .header(http::header::RANGE, "bytes=6-")
                .header(http::header::CONTENT_TYPE, "text/plain")
                .header(http::header::EXPECT, "100-continue")
                .body(b"update".to_vec())
                .unwrap();
            HttpClient::new().send(request).await
        });
        reactor.run();
        assert_eq!(client.unwrap_result().unwrap().status(), 200);
        let requests = server.unwrap_result();
        let (uploads, gets) = requests.split_at(requests.len() - 2);
        for request in &requests {
            assert_eq!(request.headers()[http::header::RANGE], "bytes=6-");
        }
        for request in uploads {
            assert_eq!(request.method(), method);
            assert_eq!(request.body(), b"update");
            assert_eq!(
                request.headers()[http::header::CONTENT_RANGE],
                "bytes 0-5/12"
            );
            assert_eq!(request.headers()["content-digest"], "sha-256=:YWJjZA==:");
            assert_eq!(request.headers()["repr-digest"], "sha-256=:YWJjZA==:");
            assert_eq!(request.headers()["digest"], "sha-256=YWJjZA==");
            assert_eq!(
                request.headers()[http::header::LAST_MODIFIED],
                "Wed, 21 Oct 2015 07:28:00 GMT"
            );
            assert_eq!(request.headers()[http::header::CONTENT_TYPE], "text/plain");
        }
        for request in gets {
            assert_eq!(request.method(), http::Method::GET);
            assert!(request.body().is_empty());
            assert!(!request.headers().contains_key(http::header::CONTENT_RANGE));
            for name in ["content-digest", "digest", "repr-digest", "last-modified"] {
                assert!(!request.headers().contains_key(name));
            }
            assert!(!request.headers().contains_key(http::header::CONTENT_TYPE));
            assert!(!request.headers().contains_key(http::header::EXPECT));
        }
    }
}

#[test]
fn redirect_chain_strips_caller_credentials_and_returns_not_modified() {
    let reactor = Reactor::new();
    let addr = next_addr();
    let timeout = std::time::Duration::from_secs(5);

    let server = reactor.spawn_with_result(async move {
        let mut listener = TcpListener::bind(addr).await.unwrap();
        let accept_timeout =
            Some(starfish_reactor::cooperative_io::io_timeout::IOTimeout::Duration(timeout));
        for (path, location, status) in [
            (
                "/start",
                format!("http://localhost:{}/dir/middle", addr.port()),
                302,
            ),
            ("/dir/middle", format!("http://{addr}/dir/../finish"), 307),
            ("/finish", "http://[".to_string(), 304),
        ] {
            let (stream, _) = listener.accept_with_timeout(&accept_timeout).await.unwrap();
            let mut server = H1Server::new(stream);
            let request = server.recv_request().await.unwrap().unwrap();
            assert_eq!(request.uri().path(), path);
            for header in [http::header::AUTHORIZATION, http::header::COOKIE] {
                assert_eq!(request.headers().contains_key(header), path == "/start");
            }
            server
                .send_response(
                    http::Response::builder()
                        .status(status)
                        .header(http::header::LOCATION, location)
                        .header(http::header::CONNECTION, "close")
                        .body(Vec::new())
                        .unwrap(),
                )
                .await
                .unwrap();
        }
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_read_timeout(Some(timeout));
        client
            .send(
                http::Request::builder()
                    .uri(format!("http://{addr}/start"))
                    .header(http::header::AUTHORIZATION, "test-value")
                    .header(http::header::COOKIE, "preference=compact")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
    });
    reactor.run();
    server.unwrap_result();
    assert_eq!(
        client.unwrap_result().unwrap().status(),
        http::StatusCode::NOT_MODIFIED
    );
}

#[test]
fn http_client_supports_https_roundtrip() {
    let reactor = Reactor::new();
    let addr = next_addr();
    let (server_tls, client_tls) = make_tls_configs();

    let server = reactor.spawn_with_result(async move {
        let mut listener = TcpListener::bind(addr).await.map_err(|e| e.to_string())?;
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let tls_stream = TlsServer::new(stream, server_tls)
            .await
            .map_err(|e| e.to_string())?;
        let mut server = H1Server::new(tls_stream);

        let Some(request) = server.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing HTTPS request".into());
        };
        if request.uri().path() != "/secure" {
            return Err(format!("unexpected HTTPS path: {}", request.uri()));
        }

        server
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"tls-ok".to_vec())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_tls_config(client_tls);

        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("https://localhost:{}/secure", addr.port()))
                    .header(http::header::HOST, format!("localhost:{}", addr.port()))
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        if response.status() != http::StatusCode::OK || response.body().as_slice() != b"tls-ok" {
            return Err(format!("unexpected HTTPS response: {:?}", response));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_propagates_the_decoded_body_limit_to_h1() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing request".into());
        };

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![b'x'; 4096]).unwrap();
        let compressed = encoder.finish().unwrap();
        conn.send_response(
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
        let mut client = HttpClient::new();
        client.set_max_decoded_body_size(1024);
        let result = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/compressed"))
                    .header(http::header::HOST, addr.to_string())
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
fn http_client_propagates_the_raw_identity_body_limit_to_h1() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing request".into());
        };
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"five!".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_max_raw_response_body_size(4);
        client.set_max_decoded_body_size(usize::MAX);
        let result = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/identity"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;

        if !matches!(result, Err(HttpError::RawResponseBodyTooLarge { limit: 4 })) {
            return Err(format!("unexpected raw-body result: {result:?}"));
        }
        Ok::<bool, String>(true)
    });

    reactor.run();
    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_does_not_pool_after_a_raw_body_limit_error() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut first_conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(_) = first_conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing first request".into());
        };
        first_conn
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"five!".to_vec())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        drop(first_conn);

        let mut second_conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(second_request) = second_conn
            .recv_request()
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err("raw-body rejection did not open a fresh connection".into());
        };
        if second_request.uri().path() != "/second" {
            return Err(format!(
                "unexpected second request path: {}",
                second_request.uri()
            ));
        }
        second_conn
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"ok".to_vec())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_max_raw_response_body_size(4);
        client.set_read_timeout(Some(std::time::Duration::from_secs(10)));

        let first = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/first"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(first, Err(HttpError::RawResponseBodyTooLarge { limit: 4 })) {
            return Err(format!("unexpected first response: {first:?}"));
        }

        let second = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/second"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if second.body().as_slice() != b"ok" {
            return Err(format!("unexpected second response: {second:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_reuses_connection_after_decoded_body_limit_error() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing first request".into());
        };

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![b'x'; 4096]).unwrap();
        let compressed = encoder.finish().unwrap();
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "gzip")
                .body(compressed)
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let Some(second_request) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("decoded-body rejection discarded the reusable connection".into());
        };
        if second_request.uri().path() != "/second" {
            return Err(format!(
                "unexpected second request path: {}",
                second_request.uri()
            ));
        }
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"reused".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_max_decoded_body_size(1024);
        client.set_read_timeout(Some(std::time::Duration::from_secs(10)));

        let first = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/first"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(first, Err(HttpError::DecodedBodyTooLarge { limit: 1024 })) {
            return Err(format!("unexpected first response: {first:?}"));
        }

        let second = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/second"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if second.body().as_slice() != b"reused" {
            return Err(format!("unexpected second response: {second:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_does_not_pool_connection_close_after_decoding_error() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut first_conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(_) = first_conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing first request".into());
        };

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![b'x'; 4096]).unwrap();
        let compressed = encoder.finish().unwrap();
        first_conn
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .header(http::header::CONNECTION, "close")
                    .header(http::header::CONTENT_ENCODING, "gzip")
                    .body(compressed)
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        drop(first_conn);

        let mut second_conn = server.accept().await.map_err(|e| e.to_string())?;
        let Some(second_request) = second_conn
            .recv_request()
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err("decoding error reused a connection marked close".into());
        };
        if second_request.uri().path() != "/second" {
            return Err(format!(
                "unexpected second request path: {}",
                second_request.uri()
            ));
        }
        second_conn
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"fresh connection".to_vec())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_max_decoded_body_size(1024);
        client.set_read_timeout(Some(std::time::Duration::from_secs(10)));

        let first = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/first"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(first, Err(HttpError::DecodedBodyTooLarge { limit: 1024 })) {
            return Err(format!("unexpected first response: {first:?}"));
        }

        let second = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/second"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if second.body().as_slice() != b"fresh connection" {
            return Err(format!("unexpected second response: {second:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_reuses_connection_after_depth_and_window_policy_errors() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing depth-policy request".into());
        };
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "gzip, br, zstd, gzip")
                .body(Vec::new())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("depth-policy rejection discarded the reusable connection".into());
        };
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(27).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder
            .write_all(b"small body with an oversized window")
            .unwrap();
        let oversized_window = encoder.finish().unwrap();
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "zstd")
                .body(oversized_window)
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let Some(third_request) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("window-policy rejection discarded the reusable connection".into());
        };
        if third_request.uri().path() != "/after-policy-errors" {
            return Err(format!(
                "unexpected third request path: {}",
                third_request.uri()
            ));
        }
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"reused after policy errors".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_max_decoded_body_size(1024);
        client.set_read_timeout(Some(std::time::Duration::from_secs(10)));

        let depth_error = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/depth-policy"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(
            depth_error,
            Err(HttpError::TooManyContentEncodingLayers { limit: 3 })
        ) {
            return Err(format!("unexpected depth-policy result: {depth_error:?}"));
        }

        let window_error = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/window-policy"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(
            window_error,
            Err(HttpError::ContentDecodingWindowTooLarge {
                encoding: ContentCoding::Zstandard,
                ..
            })
        ) {
            return Err(format!("unexpected window-policy result: {window_error:?}"));
        }

        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/after-policy-errors"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if response.body().as_slice() != b"reused after policy errors" {
            return Err(format!("unexpected final response: {response:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_reuses_connection_after_budget_and_corrupt_stream_errors() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut inner = Vec::new();
        for _ in 0..5 {
            let mut member = flate2::GzBuilder::new()
                .extra(vec![0; u16::MAX as usize])
                .write(Vec::new(), flate2::Compression::none());
            member.write_all(&[]).unwrap();
            inner.extend_from_slice(&member.finish().unwrap());
        }
        let mut budget_fixture = Vec::new();
        {
            let mut outer = brotli::CompressorWriter::new(&mut budget_fixture, 4096, 5, 22);
            outer.write_all(&inner).unwrap();
        }

        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing cumulative-budget request".into());
        };
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "gzip, br")
                .header(http::header::SET_COOKIE, "rejected=1; Path=/")
                .body(budget_fixture)
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let Some(second_request) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("budget rejection discarded the reusable connection".into());
        };
        if second_request.headers().contains_key(http::header::COOKIE) {
            return Err("cookie from rejected response was applied".into());
        }
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_ENCODING, "gzip")
                .body(b"not a gzip stream".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let Some(_) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("corrupt-stream rejection discarded the reusable connection".into());
        };
        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"reused after decode errors".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_max_decoded_body_size(0);
        client.set_read_timeout(Some(std::time::Duration::from_secs(10)));

        let budget_error = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/budget"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(
            budget_error,
            Err(HttpError::ContentDecodingBudgetExceeded { .. })
        ) {
            return Err(format!(
                "unexpected cumulative-budget result: {budget_error:?}"
            ));
        }

        let corrupt_error = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/corrupt"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await;
        if !matches!(
            corrupt_error,
            Err(HttpError::ContentDecoding(ContentDecodingError::Decoder {
                encoding: ContentCoding::Gzip,
                ..
            }))
        ) {
            return Err(format!(
                "unexpected corrupt-stream result: {corrupt_error:?}"
            ));
        }

        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/after-decode-errors"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if response.body().as_slice() != b"reused after decode errors" {
            return Err(format!("unexpected final response: {response:?}"));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn cookie_expiry_is_applied_before_following_each_redirect() {
    let reactor = Reactor::new();
    let addr = next_addr();
    let server = reactor.spawn_with_result(async move {
        let mut listener = HttpServer::bind(addr).await.unwrap();
        let mut conn = listener.accept().await.unwrap();
        for (path, expected) in [
            ("/start", None),
            ("/next", Some("view=list")),
            ("/end", None),
        ] {
            let request = conn.recv_request().await.unwrap().unwrap();
            assert_eq!(request.uri().path(), path);
            assert_eq!(
                request
                    .headers()
                    .get(http::header::COOKIE)
                    .map(|v| v.to_str().unwrap()),
                expected
            );
            let response = match path {
                "/start" => http::Response::builder()
                    .status(302)
                    .header(http::header::LOCATION, "/next")
                    .header(
                        http::header::SET_COOKIE,
                        "view=list; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=600",
                    ),
                "/next" => http::Response::builder()
                    .status(307)
                    .header(http::header::LOCATION, "/end")
                    .header(
                        http::header::SET_COOKIE,
                        "view=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
                    ),
                _ => http::Response::builder().status(200),
            };
            conn.send_response(response.body(Vec::new()).unwrap())
                .await
                .unwrap();
        }
    });
    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        client
            .send(
                http::Request::get(format!("http://{addr}/start"))
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
    });
    reactor.run();
    server.unwrap_result();
    assert_eq!(
        client.unwrap_result().unwrap().status(),
        http::StatusCode::OK
    );
}

#[test]
fn http_client_reuses_set_cookie_on_follow_up_request() {
    let reactor = Reactor::new();
    let addr = next_addr();

    let server = reactor.spawn_with_result(async move {
        let mut server = HttpServer::bind(addr).await.map_err(|e| e.to_string())?;
        let mut conn = server.accept().await.map_err(|e| e.to_string())?;

        let Some(first_request) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing first request".into());
        };
        if first_request.headers().get(http::header::COOKIE).is_some() {
            return Err("unexpected cookie on first request".into());
        }

        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::SET_COOKIE, "session=abc; Path=/")
                .body(b"first".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        let Some(second_request) = conn.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing second request".into());
        };
        if second_request
            .headers()
            .get(http::header::COOKIE)
            .and_then(|value| value.to_str().ok())
            != Some("session=abc")
        {
            return Err(format!(
                "missing cookie on second request: {:?}",
                second_request.headers()
            ));
        }

        conn.send_response(
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(b"second".to_vec())
                .unwrap(),
        )
        .await
        .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();

        let first = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/one"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if first.body().as_slice() != b"first" {
            return Err(format!("unexpected first response: {:?}", first));
        }

        let second = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri(format!("http://{addr}/two"))
                    .header(http::header::HOST, addr.to_string())
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;
        if second.body().as_slice() != b"second" {
            return Err(format!("unexpected second response: {:?}", second));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(server.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn https_proxy_credentials_are_sent_on_connect_and_scoped_to_one_tunnel() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use std::time::Duration;

    let addr = next_addr();
    let (server_tls, client_tls) = make_tls_configs();
    let reactor = Reactor::new();
    let proxy = reactor.spawn_with_result(async move {
        let mut listener = TcpListener::bind(addr).await.unwrap();
        let mut observed = Vec::new();
        let mut connections = Vec::new();
        for _ in 0..3 {
            let timeout = Some(IOTimeout::Duration(Duration::from_secs(5)));
            let (stream, _) = listener.accept_with_timeout(&timeout).await.unwrap();
            let mut proxy = H1Server::new(stream);
            let connect = proxy.recv_request().await.unwrap().unwrap();
            assert_eq!(connect.method(), http::Method::CONNECT);
            let mut socket = proxy.into_connection().into_stream();
            socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut origin =
                H1Server::new(TlsServer::new(socket, server_tls.clone()).await.unwrap());
            let request = origin.recv_request().await.unwrap().unwrap();
            observed.push((connect, request));
            origin
                .send_response(http::Response::new(Vec::new()))
                .await
                .unwrap();
            connections.push(origin);
        }
        observed
    });
    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_proxy(Some(ProxyConfig::parse(&format!("http://{addr}")).unwrap()));
        client.set_tls_config(client_tls);
        client.set_read_timeout(Some(Duration::from_secs(3)));
        for proxy_auth in [None, Some("Bearer first"), Some("Bearer second")] {
            let mut req = http::Request::get("https://localhost/resource")
                .header(http::header::AUTHORIZATION, "Bearer origin");
            if let Some(value) = proxy_auth {
                req = req.header(http::header::PROXY_AUTHORIZATION, value);
            }
            client.send(req.body(Vec::new()).unwrap()).await?;
        }
        Ok::<(), HttpError>(())
    });
    reactor.run();
    client.unwrap_result().unwrap();
    for ((connect, request), expected) in
        proxy
            .unwrap_result()
            .into_iter()
            .zip([None, Some("Bearer first"), Some("Bearer second")])
    {
        assert_eq!(
            connect
                .headers()
                .get(http::header::PROXY_AUTHORIZATION)
                .map(|v| v.to_str().unwrap()),
            expected
        );
        assert!(!connect.headers().contains_key(http::header::AUTHORIZATION));
        assert!(!request
            .headers()
            .contains_key(http::header::PROXY_AUTHORIZATION));
        assert_eq!(
            request.headers()[http::header::AUTHORIZATION],
            "Bearer origin"
        );
    }
}

#[test]
fn http_client_supports_http_proxy_requests() {
    let reactor = Reactor::new();
    let proxy_addr = next_addr();

    let proxy = reactor.spawn_with_result(async move {
        let mut listener = TcpListener::bind(proxy_addr)
            .await
            .map_err(|e| e.to_string())?;
        let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let mut proxy = H1Server::new(stream);

        let Some(request) = proxy.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing proxy request".into());
        };
        if request.uri() != &http::Uri::from_static("http://example.test/proxied?x=1") {
            return Err(format!("unexpected proxy URI: {}", request.uri()));
        }

        proxy
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"proxied".to_vec())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_proxy(Some(
            ProxyConfig::parse(&format!("http://127.0.0.1:{}", proxy_addr.port()))
                .map_err(|e| e.to_string())?,
        ));

        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("http://example.test/proxied?x=1")
                    .header(http::header::HOST, "example.test")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        if response.body().as_slice() != b"proxied" {
            return Err(format!("unexpected proxy response: {:?}", response));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(proxy.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}

#[test]
fn http_client_supports_socks5_proxy_requests() {
    let reactor = Reactor::new();
    let proxy_addr = next_addr();

    let proxy = reactor.spawn_with_result(async move {
        let mut listener = TcpListener::bind(proxy_addr)
            .await
            .map_err(|e| e.to_string())?;
        let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;

        let mut greeting = [0u8; 3];
        stream
            .read_exact(&mut greeting)
            .await
            .map_err(|e| e.to_string())?;
        if greeting != [0x05, 0x01, 0x00] {
            return Err(format!("unexpected SOCKS greeting: {greeting:?}"));
        }
        stream
            .write_all(&[0x05, 0x00])
            .await
            .map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut request_head = [0u8; 4];
        stream
            .read_exact(&mut request_head)
            .await
            .map_err(|e| e.to_string())?;
        if request_head[..3] != [0x05, 0x01, 0x00] {
            return Err(format!("unexpected SOCKS request head: {request_head:?}"));
        }

        let target_host = match request_head[3] {
            0x03 => {
                let mut len = [0u8; 1];
                stream
                    .read_exact(&mut len)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut host = vec![0u8; len[0] as usize];
                stream
                    .read_exact(&mut host)
                    .await
                    .map_err(|e| e.to_string())?;
                String::from_utf8(host).map_err(|e| e.to_string())?
            }
            other => return Err(format!("unexpected SOCKS address type: {other:#x}")),
        };
        if target_host != "example.test" {
            return Err(format!("unexpected SOCKS target host: {target_host}"));
        }

        let mut port = [0u8; 2];
        stream
            .read_exact(&mut port)
            .await
            .map_err(|e| e.to_string())?;
        if u16::from_be_bytes(port) != 80 {
            return Err(format!(
                "unexpected SOCKS target port: {}",
                u16::from_be_bytes(port)
            ));
        }

        stream
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await
            .map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut server = H1Server::new(stream);
        let Some(request) = server.recv_request().await.map_err(|e| e.to_string())? else {
            return Err("missing tunneled HTTP request".into());
        };
        if request.uri().path() != "/socks" {
            return Err(format!("unexpected tunneled path: {}", request.uri()));
        }

        server
            .send_response(
                http::Response::builder()
                    .status(http::StatusCode::OK)
                    .body(b"socks-ok".to_vec())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        Ok::<bool, String>(true)
    });

    let client = reactor.spawn_with_result(async move {
        let mut client = HttpClient::new();
        client.set_proxy(Some(
            ProxyConfig::parse(&format!("socks5://127.0.0.1:{}", proxy_addr.port()))
                .map_err(|e| e.to_string())?,
        ));

        let response = client
            .send(
                http::Request::builder()
                    .method(http::Method::GET)
                    .uri("http://example.test/socks")
                    .header(http::header::HOST, "example.test")
                    .body(Vec::new())
                    .unwrap(),
            )
            .await
            .map_err(|e| e.to_string())?;

        if response.body().as_slice() != b"socks-ok" {
            return Err(format!("unexpected SOCKS response: {:?}", response));
        }

        Ok::<bool, String>(true)
    });

    reactor.run();

    assert!(proxy.unwrap_result().unwrap());
    assert!(client.unwrap_result().unwrap());
}
