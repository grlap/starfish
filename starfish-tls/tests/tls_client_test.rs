use std::{
    error, io,
    net::SocketAddr,
    str,
    sync::{Arc, LazyLock, Once},
};

use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{RootCertStore, ServerConfig};

use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_read::AsyncReadExtension;
use starfish_reactor::cooperative_io::async_write::AsyncWrite;
use starfish_reactor::cooperative_io::async_write::AsyncWriteExtension;
use starfish_reactor::cooperative_io::async_write::WriteShutdownDeadlineElapsed;
use starfish_reactor::cooperative_io::tcp_listener::TcpListener;
use starfish_reactor::cooperative_io::tcp_stream::TcpStream;
use starfish_reactor::reactor::Reactor;

use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

use starfish_tls::error::TlsError;
use starfish_tls::tls_client::TlsClient;
use starfish_tls::tls_server::TlsServer;

static RUSTLS_PROVIDER: Once = Once::new();

#[cfg(feature = "dangerous-insecure-testing")]
#[test]
#[allow(deprecated)]
fn legacy_verifier_remains_available_to_opted_in_callers() {
    use starfish_tls::accept_any_server_cert_verifier::AcceptAnyServerCertVerifier;
    fn assert_verifier<T: rustls::client::danger::ServerCertVerifier>() {}
    assert_verifier::<AcceptAnyServerCertVerifier>();
}

fn install_rustls_provider() {
    RUSTLS_PROVIDER.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

// Share only the identity. Each test builds fresh configs and session caches.
static LOCALHOST: LazyLock<rcgen::CertifiedKey> =
    LazyLock::new(|| rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap());

fn create_client_config() -> rustls::ClientConfig {
    install_rustls_provider();
    let mut roots = RootCertStore::empty();
    roots.add(LOCALHOST.cert.der().clone()).unwrap();
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn test_listener(reactor: &Reactor) -> (TcpListener, SocketAddr) {
    let bound = reactor.spawn_with_result(TcpListener::bind("127.0.0.1:0"));
    reactor.run();
    let listener = bound.unwrap_result().unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

fn create_server_config() -> ServerConfig {
    install_rustls_provider();

    let key = PrivatePkcs8KeyDer::from(LOCALHOST.key_pair.serialize_der());
    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![LOCALHOST.cert.der().clone()], key.into())
        .unwrap()
}

pub async fn tls_http_perform_get_request<S>(
    stream: S,
    server: &str,
    path: &str,
) -> Result<String, Box<dyn std::error::Error>>
where
    S: AsyncRead + AsyncWrite,
{
    let config = create_client_config();

    // Establish TLS connection
    let mut tcp_client = TlsClient::new(stream, config, server).await?;
    // Prepare HTTP request

    let request = format!(
        "GET {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: close\r\n\
         \r\n",
        path, server
    );

    println!("[] HttpRequest: {}", request);

    // Send request.
    //
    tcp_client.write_all(request.as_bytes()).await?;
    tcp_client.flush().await?;

    println!("Request written_all");

    // Read response.
    //
    let mut response_buf = Vec::new();
    loop {
        let mut buf = [0u8; 16384];
        let count = tcp_client.read(&mut buf).await.unwrap();
        if count == 0 {
            break;
        }
        response_buf.extend_from_slice(&buf[..count]);
    }

    // Close connection.
    //
    tcp_client.close().await?;

    // Convert response to string
    let response_str = String::from_utf8_lossy(&response_buf).to_string();

    Ok(response_str)
}

async fn tls_get_request(
    addr: SocketAddr,
    server_name: &str,
    path: &str,
) -> Result<String, Box<dyn error::Error>> {
    let tcp_stream = TcpStream::connect(addr).await?;

    tls_http_perform_get_request(tcp_stream, server_name, path).await
}

async fn test_ssl_tcp_server(mut tcp_listener: TcpListener) -> bool {
    let config = create_server_config();

    let (tcp_stream, _) = tcp_listener.accept().await.unwrap();

    let mut tls_server = TlsServer::new(tcp_stream, config).await.unwrap();

    let mut buffer: Vec<u8> = vec![1; 1024];

    let read_bytes = tls_server
        .read(buffer.as_mut_slice())
        .await
        .expect("tcp_read failed");

    let body = str::from_utf8(&buffer[..read_bytes]).unwrap();

    println!("body: {}", body);

    let reply_string = "reply string\n\n";

    let written_bytes = tls_server
        .write(reply_string.as_bytes().to_vec().as_mut_slice())
        .await
        .expect("tcp_write failed");

    println!("written: {}:", written_bytes);

    tls_server.close().await.unwrap();

    true
}

#[test]
fn test_ssl_read() {
    let reactor = Reactor::new();
    let (listener, addr) = test_listener(&reactor);

    let result_server_wait = reactor.spawn_with_result(test_ssl_tcp_server(listener));

    let result_client_wait = reactor.spawn_with_result(async move {
        let response = tls_get_request(addr, "localhost", "/").await?;
        Ok::<bool, Box<dyn error::Error>>(response.contains("reply string"))
    });

    reactor.run();

    assert!(result_server_wait.unwrap_result());
    assert!(result_client_wait.unwrap_result().unwrap());
}

#[test]
fn test_ssl_server() {
    let reactor = Reactor::new();
    let (listener, addr) = test_listener(&reactor);

    let result_server_wait = reactor.spawn_with_result(test_ssl_tcp_server(listener));

    let result_client_wait = reactor.spawn_with_result(async move {
        let response = tls_get_request(addr, "localhost", "/").await?;
        Ok::<bool, Box<dyn error::Error>>(response.contains("reply string"))
    });

    reactor.run();

    assert!(result_server_wait.unwrap_result());
    assert!(result_client_wait.unwrap_result().unwrap());
}

// --- New tests ---

/// Test multiple read/write round-trips on a single TLS connection.
#[test]
fn test_multiple_round_trips() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let _server = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        for i in 0u32..5 {
            let mut buf = [0u8; 256];
            let n = tls.read(&mut buf).await.unwrap();
            let msg = str::from_utf8(&buf[..n]).unwrap();
            assert_eq!(msg, format!("ping {}", i));

            let reply = format!("pong {}", i);
            tls.write_all(reply.as_bytes()).await.unwrap();
            tls.flush().await.unwrap();
        }

        tls.close().await.unwrap();
        true
    });

    let _client = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        for i in 0u32..5 {
            let msg = format!("ping {}", i);
            tls.write_all(msg.as_bytes()).await.unwrap();
            tls.flush().await.unwrap();

            let mut buf = [0u8; 256];
            let n = tls.read(&mut buf).await.unwrap();
            let reply = str::from_utf8(&buf[..n]).unwrap();
            assert_eq!(reply, format!("pong {}", i));
        }

        tls.close().await.unwrap();
        true
    });

    reactor.run();

    assert!(_server.unwrap_result());
    assert!(_client.unwrap_result());
}

/// Test transferring a large payload (128 KB) over TLS.
#[test]
fn test_large_payload() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let payload_size: usize = 128 * 1024;

    let _server = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        // Read until we get the full payload.
        let mut received = Vec::new();
        loop {
            let mut buf = [0u8; 8192];
            let n = tls.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            if received.len() >= payload_size {
                break;
            }
        }

        assert_eq!(received.len(), payload_size);
        // Verify content pattern.
        for (i, byte) in received.iter().enumerate() {
            assert_eq!(*byte, (i % 251) as u8);
        }

        // Echo back the length as confirmation.
        let reply = format!("{}", received.len());
        tls.write_all(reply.as_bytes()).await.unwrap();
        tls.close().await.unwrap();
        true
    });

    let _client = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        // Build a deterministic payload.
        let mut payload = vec![0u8; payload_size];
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }

        tls.write_all(&payload).await.unwrap();
        tls.flush().await.unwrap();

        // Read confirmation.
        let mut buf = [0u8; 64];
        let n = tls.read(&mut buf).await.unwrap();
        let reply = str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(reply, format!("{}", payload_size));

        tls.close().await.unwrap();
        true
    });

    reactor.run();

    assert!(_server.unwrap_result());
    assert!(_client.unwrap_result());
}

/// Test reading with a very small buffer to exercise partial-read paths.
#[test]
fn test_small_buffer_reads() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let _server = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        let message = "Hello, this is a test message for small buffer reads!";
        tls.write_all(message.as_bytes()).await.unwrap();
        tls.close().await.unwrap();
        true
    });

    let _client = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        // Read with a tiny 4-byte buffer.
        let mut received = Vec::new();
        loop {
            let mut buf = [0u8; 4];
            let n = tls.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }

        let result = String::from_utf8(received).unwrap();
        assert_eq!(
            result,
            "Hello, this is a test message for small buffer reads!"
        );
        true
    });

    reactor.run();

    assert!(_server.unwrap_result());
    assert!(_client.unwrap_result());
}

/// Test server writing first before client sends anything.
#[test]
fn test_server_writes_first() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let _server = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        // Server sends first without waiting for client data.
        let greeting = "welcome";
        tls.write_all(greeting.as_bytes()).await.unwrap();
        tls.flush().await.unwrap();

        // Then read the client's response.
        let mut buf = [0u8; 256];
        let n = tls.read(&mut buf).await.unwrap();
        let msg = str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(msg, "thanks");

        tls.close().await.unwrap();
        true
    });

    let _client = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        // Client reads first — server sends greeting.
        let mut buf = [0u8; 256];
        let n = tls.read(&mut buf).await.unwrap();
        let greeting = str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(greeting, "welcome");

        // Reply.
        tls.write_all(b"thanks").await.unwrap();
        tls.close().await.unwrap();
        true
    });

    reactor.run();

    assert!(_server.unwrap_result());
    assert!(_client.unwrap_result());
}

/// Test multiple concurrent TLS connections on the same reactor.
#[test]
fn test_concurrent_connections() {
    let reactor = Reactor::new();
    let (mut listener, addr1) = test_listener(&reactor);
    let (second_listener, addr2) = test_listener(&reactor);

    // Server 1
    let _s1 = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        let mut buf = [0u8; 256];
        let n = tls.read(&mut buf).await.unwrap();
        assert_eq!(str::from_utf8(&buf[..n]).unwrap(), "conn1");
        tls.write_all(b"ack1").await.unwrap();
        tls.close().await.unwrap();
        true
    });

    // Server 2
    let _s2 = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let mut listener = second_listener;
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        let mut buf = [0u8; 256];
        let n = tls.read(&mut buf).await.unwrap();
        assert_eq!(str::from_utf8(&buf[..n]).unwrap(), "conn2");
        tls.write_all(b"ack2").await.unwrap();
        tls.close().await.unwrap();
        true
    });

    // Client 1
    let _c1 = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr1).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        tls.write_all(b"conn1").await.unwrap();
        tls.flush().await.unwrap();
        let mut buf = [0u8; 256];
        let n = tls.read(&mut buf).await.unwrap();
        assert_eq!(str::from_utf8(&buf[..n]).unwrap(), "ack1");
        tls.close().await.unwrap();
        true
    });

    // Client 2
    let _c2 = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr2).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        tls.write_all(b"conn2").await.unwrap();
        tls.flush().await.unwrap();
        let mut buf = [0u8; 256];
        let n = tls.read(&mut buf).await.unwrap();
        assert_eq!(str::from_utf8(&buf[..n]).unwrap(), "ack2");
        tls.close().await.unwrap();
        true
    });

    reactor.run();

    assert!(_s1.unwrap_result());
    assert!(_s2.unwrap_result());
    assert!(_c1.unwrap_result());
    assert!(_c2.unwrap_result());
}

#[test]
fn interrupted_close_notify_disables_writes_and_transport_shutdown() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use std::{
        cell::Cell,
        future::Future,
        task::{Context, Waker},
        time::Duration,
    };

    #[derive(Clone, Copy)]
    enum Fault {
        FirstWrite,
        PartialWrite,
        CancelPartialWrite,
        Flush,
    }

    struct Faulty {
        tcp: TcpStream,
        fault: Cell<Option<Fault>>,
        accepted: bool,
    }
    impl AsyncRead for Faulty {
        async fn read_with_timeout(
            &mut self,
            buf: &mut [u8],
            timeout: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            self.tcp.read_with_timeout(buf, timeout).await
        }
    }
    impl AsyncWrite for Faulty {
        async fn write_with_timeout(
            &mut self,
            buf: &[u8],
            timeout: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            match self.fault.get() {
                None => self.tcp.write_with_timeout(buf, timeout).await,
                Some(Fault::FirstWrite) => Err(io::ErrorKind::TimedOut.into()),
                Some(Fault::Flush) => Ok(buf.len()),
                Some(_) if !self.accepted => {
                    assert!(buf.len() > 1);
                    self.accepted = true;
                    Ok(1)
                }
                Some(Fault::CancelPartialWrite) => std::future::pending().await,
                Some(Fault::PartialWrite) => Err(io::ErrorKind::TimedOut.into()),
            }
        }
        async fn flush_with_timeout(&mut self, _: &Option<IOTimeout>) -> io::Result<()> {
            if matches!(self.fault.get(), Some(Fault::Flush)) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        }
        async fn shutdown_write_with_timeout(&mut self, _: &Option<IOTimeout>) -> io::Result<()> {
            panic!("must not send FIN after an interrupted alert");
        }
    }

    async fn check(mut tls: impl AsyncWrite, fault: Fault) {
        if matches!(fault, Fault::CancelPartialWrite) {
            let mut shutting_down = std::pin::pin!(tls.shutdown_write_with_timeout(&None));
            assert!(shutting_down
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
        } else {
            let error = tls.shutdown_write_with_timeout(&None).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(!error
                .get_ref()
                .is_some_and(|e| e.is::<WriteShutdownDeadlineElapsed>()));
        }
        for result in [
            tls.shutdown_write_with_timeout(&None).await,
            tls.close().await,
            tls.flush().await,
            tls.write_all(b"more").await,
        ] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        }
    }

    for fault in [
        Fault::FirstWrite,
        Fault::PartialWrite,
        Fault::CancelPartialWrite,
        Fault::Flush,
    ] {
        let reactor = Reactor::new();
        let (mut listener, addr) = test_listener(&reactor);
        let exchange = reactor.spawn_with_result(async move {
            let deadline = Some(IOTimeout::from_duration(Duration::from_secs(5)));
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let tcp = TcpStream::connect_with_timeout(addr, &deadline)
                        .await
                        .unwrap();
                    TlsClient::new_with_timeout(
                        Faulty {
                            tcp,
                            fault: Cell::new(None),
                            accepted: false,
                        },
                        create_client_config(),
                        "localhost",
                        &deadline,
                    )
                    .await
                    .unwrap()
                })
            });
            let (tcp, _) = listener.accept_with_timeout(&deadline).await.unwrap();
            let server = TlsServer::new_with_timeout(
                Faulty {
                    tcp,
                    fault: Cell::new(None),
                    accepted: false,
                },
                create_server_config(),
                &deadline,
            )
            .await
            .unwrap();
            let client = client.await;
            client.get_ref().fault.set(Some(fault));
            server.get_ref().fault.set(Some(fault));
            check(client, fault).await;
            check(server, fault).await;
        });
        reactor.run();
        exchange.unwrap_result();
    }
}

#[test]
fn short_tls_operations_consume_one_relative_budget() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };

    // Use a real handshake, then take control of transport progress.
    struct Short {
        tcp: TcpStream,
        active: Cell<bool>,
        steps: Vec<(&'static str, Instant, Duration)>,
    }

    impl Short {
        fn record(&mut self, step: &'static str, timeout: &Option<IOTimeout>) {
            let Some(IOTimeout::Monotonic {
                started_at,
                duration,
            }) = *timeout
            else {
                panic!("expected a running budget at {step}");
            };
            self.steps.push((step, started_at, duration));
        }
    }

    impl AsyncWrite for Short {
        async fn write_with_timeout(
            &mut self,
            buf: &[u8],
            timeout: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            if !self.active.get() {
                return self.tcp.write_with_timeout(buf, timeout).await;
            }
            self.record("write", timeout);
            Ok(if self.steps.len() == 1 { 1 } else { buf.len() })
        }

        async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
            if self.active.get() {
                self.record("flush", timeout);
            }
            Ok(())
        }

        async fn shutdown_write_with_timeout(
            &mut self,
            timeout: &Option<IOTimeout>,
        ) -> io::Result<()> {
            self.record("shutdown", timeout);
            Ok(())
        }
    }

    impl AsyncRead for Short {
        async fn read_with_timeout(
            &mut self,
            buf: &mut [u8],
            timeout: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            if !self.active.get() {
                return self.tcp.read_with_timeout(buf, timeout).await;
            }
            // A partial header needs a second transport read. Record its
            // original budget before simulating the transport timeout.
            let second = self.steps.last().is_some_and(|step| step.0 == "read");
            self.record("read", timeout);
            if second {
                return Err(io::ErrorKind::TimedOut.into());
            }
            buf[0] = 23;
            Ok(1)
        }
    }

    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);
    let deadline = Some(IOTimeout::from_duration(Duration::from_secs(10)));
    let client = reactor.spawn_with_result(async move {
        let tcp = TcpStream::connect_with_timeout(addr, &deadline)
            .await
            .unwrap();
        TlsClient::new_with_timeout(tcp, create_client_config(), "localhost", &deadline)
            .await
            .unwrap()
    });
    let server = reactor.spawn_with_result(async move {
        let (tcp, _) = listener.accept_with_timeout(&deadline).await.unwrap();
        let stream = Short {
            tcp,
            active: Cell::new(false),
            steps: Vec::new(),
        };
        let mut tls = TlsServer::new_with_timeout(stream, create_server_config(), &deadline)
            .await
            .unwrap();
        tls.get_ref().active.set(true);
        let timeout = Some(IOTimeout::Duration(Duration::from_secs(60)));
        tls.shutdown_write_with_timeout(&timeout).await.unwrap();
        tls.flush().await.unwrap();
        let steps = &tls.get_ref().steps;
        assert_eq!(
            steps.iter().map(|step| step.0).collect::<Vec<_>>(),
            ["write", "write", "flush", "shutdown"]
        );
        assert!(steps.iter().all(
            |&(_, start, duration)| start == steps[0].1 && duration == Duration::from_secs(60)
        ));
        let timeout = Some(IOTimeout::monotonic(Duration::from_secs(60)));
        let error = tls.read_with_timeout(&mut [0], &timeout).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let Some(IOTimeout::Monotonic {
            started_at,
            duration,
        }) = timeout
        else {
            unreachable!()
        };
        assert_eq!(
            &tls.get_ref().steps[4..],
            &[("read", started_at, duration); 2]
        );
    });
    reactor.run();
    server.unwrap_result();
    drop(client.unwrap_result());
}

#[test]
fn handshake_preserves_the_clock_and_rechecks_after_short_writes() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use std::time::{Duration, SystemTime};

    struct Probe {
        hello: Vec<u8>,
        calls: Vec<IOTimeout>,
        short_write: bool,
        expire: bool,
    }
    impl AsyncRead for &mut Probe {
        async fn read_with_timeout(
            &mut self,
            buf: &mut [u8],
            timeout: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            self.calls.push(timeout.unwrap());
            let bytes = std::mem::take(&mut self.hello);
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }
    impl AsyncWrite for &mut Probe {
        async fn write_with_timeout(
            &mut self,
            buf: &[u8],
            timeout: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            let wait = timeout.unwrap();
            self.calls.push(wait);
            // Force one short write on each side.
            if std::mem::take(&mut self.short_write) {
                assert!(buf.len() > 1);
                let delay = if self.expire {
                    wait.remaining_duration() + Duration::from_millis(1)
                } else {
                    Duration::from_millis(2)
                };
                std::thread::sleep(delay);
                return Ok(1);
            }
            Ok(buf.len())
        }
        async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
            self.calls.push(timeout.unwrap());
            Ok(())
        }
    }

    let config = create_client_config();
    let mut client =
        rustls::ClientConnection::new(Arc::new(config.clone()), "localhost".try_into().unwrap())
            .unwrap();
    let mut hello = Vec::new();
    client.write_tls(&mut hello).unwrap();
    let wall = SystemTime::now() + Duration::from_secs(60);
    for server in [false, true] {
        for timeout in [
            IOTimeout::Duration(Duration::from_secs(10)),
            IOTimeout::monotonic(Duration::from_secs(60)),
            IOTimeout::at_time(wall),
            IOTimeout::Duration(Duration::from_millis(100)),
        ] {
            let expire = matches!(timeout, IOTimeout::Duration(d) if d < Duration::from_secs(1));
            let mut probe = Probe {
                hello: if server { hello.clone() } else { Vec::new() },
                calls: Vec::new(),
                short_write: true,
                expire,
            };
            let error = if server {
                TlsServer::new_with_timeout(&mut probe, create_server_config(), &Some(timeout))
                    .unwrap_result()
                    .err()
                    .unwrap()
            } else {
                TlsClient::new_with_timeout(&mut probe, config.clone(), "localhost", &Some(timeout))
                    .unwrap_result()
                    .err()
                    .unwrap()
            };
            let TlsError::Io(error) = error else {
                panic!("{error}")
            };
            if expire {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                assert_eq!(probe.calls.len(), usize::from(server) + 1);
                continue;
            }
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            let writes = &probe.calls[usize::from(server)..];
            assert!(writes.len() >= 4); // two writes, flush, next read
            match timeout {
                IOTimeout::Duration(duration) | IOTimeout::Monotonic { duration, .. } => {
                    let IOTimeout::Monotonic { started_at, .. } = probe.calls[0] else {
                        panic!("handshake lost its monotonic budget");
                    };
                    if let IOTimeout::Monotonic {
                        started_at: original,
                        ..
                    } = timeout
                    {
                        assert_eq!(started_at, original);
                    }
                    assert!(probe.calls.iter().all(|wait| matches!(wait,
                        IOTimeout::Monotonic { started_at: start, duration: d }
                        if *start == started_at && *d == duration)));
                }
                IOTimeout::AbsoluteTime(_) => assert!(probe
                    .calls
                    .iter()
                    .all(|wait| matches!(wait, IOTimeout::AbsoluteTime(t) if *t == wall))),
                _ => unreachable!("test inputs cover only relative and absolute waits"),
            }
        }
    }
}

mod in_memory_peer {
    use super::*;
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

    const RESPONSE: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\n";
    #[derive(Clone, Copy, PartialEq)]
    enum Delivery {
        Complete,
        PartialNextRecord,
        Corrupt,
        ValidThenCorrupt(usize),
        SplitRecords,
    }
    struct Peer {
        server: rustls::ServerConnection,
        delivery: Delivery,
        delivered: bool,
        tail: Vec<u8>,
        closed: bool,
        flushes: usize,
        first_shutdown_error: Option<io::Error>,
        shutdowns: usize,
    }
    impl AsyncWrite for Peer {
        async fn write_with_timeout(
            &mut self,
            mut buf: &[u8],
            _: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            assert!(!self.closed, "write after close_notify");
            let n = self.server.read_tls(&mut buf)?;
            self.closed = self
                .server
                .process_new_packets()
                .map_err(io::Error::other)?
                .peer_has_closed();
            Ok(n)
        }

        async fn flush_with_timeout(&mut self, _: &Option<IOTimeout>) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }

        async fn shutdown_write_with_timeout(&mut self, _: &Option<IOTimeout>) -> io::Result<()> {
            assert!(self.closed, "half-close before close_notify");
            self.shutdowns += 1;
            if let Some(error) = self.first_shutdown_error.take() {
                if error.kind() == io::ErrorKind::Unsupported {
                    self.first_shutdown_error = Some(io::ErrorKind::Unsupported.into());
                }
                return Err(error);
            }
            Ok(())
        }
    }
    impl AsyncRead for Peer {
        async fn read_with_timeout(
            &mut self,
            mut buf: &mut [u8],
            _: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            if self.server.is_handshaking() {
                return self.server.write_tls(&mut buf);
            }
            if !self.tail.is_empty() {
                let tail = std::mem::take(&mut self.tail);
                buf[..tail.len()].copy_from_slice(&tail);
                return Ok(tail.len());
            }
            assert!(!self.delivered, "unexpected second transport read");
            self.delivered = true;
            if self.delivery == Delivery::SplitRecords {
                // Finish a large partial record and supply two more records
                // together. Eager ingestion can overfill rustls's plaintext queue.
                let mut wire = Vec::new();
                let mut split = 0;
                for (byte, size) in [(1, 16_000), (2, 1024), (3, 14_000)] {
                    std::io::Write::write_all(&mut self.server.writer(), &vec![byte; size])?;
                    while self.server.wants_write() {
                        self.server.write_tls(&mut wire)?;
                    }
                    if byte == 1 {
                        split = wire.len() - 1;
                    }
                }
                buf[..split].copy_from_slice(&wire[..split]);
                self.tail = wire.split_off(split);
                return Ok(split);
            }
            std::io::Write::write_all(&mut self.server.writer(), RESPONSE)?;
            let mut wire = Vec::new();
            while self.server.wants_write() {
                self.server.write_tls(&mut wire)?;
            }
            match self.delivery {
                Delivery::Complete => {}
                Delivery::SplitRecords => unreachable!(),
                Delivery::PartialNextRecord => wire.extend_from_slice(&[23, 3, 3, 0, 50, 1]),
                Delivery::Corrupt => *wire.last_mut().unwrap() ^= 1,
                Delivery::ValidThenCorrupt(size) => {
                    // Drain the valid record before producing and damaging the next one.
                    std::io::Write::write_all(&mut self.server.writer(), &vec![0; size])?;
                    while self.server.wants_write() {
                        self.server.write_tls(&mut wire)?;
                    }
                    *wire.last_mut().unwrap() ^= 1;
                }
            }
            // Deliver all ciphertext in one read, leaving nothing in the transport.
            buf[..wire.len()].copy_from_slice(&wire);
            Ok(wire.len())
        }
    }
    fn connected_client(delivery: Delivery) -> TlsClient<Peer> {
        connected_client_with_shutdown_error(delivery, Some(io::ErrorKind::Unsupported.into()))
    }

    fn connected_client_with_shutdown_error(
        delivery: Delivery,
        first_shutdown_error: Option<io::Error>,
    ) -> TlsClient<Peer> {
        TlsClient::new(
            peer(delivery, first_shutdown_error),
            create_client_config(),
            "localhost",
        )
        .unwrap_result()
        .unwrap()
    }

    fn peer(delivery: Delivery, first_shutdown_error: Option<io::Error>) -> Peer {
        let mut config = create_server_config();
        config.send_tls13_tickets = 0;
        Peer {
            server: rustls::ServerConnection::new(Arc::new(config)).unwrap(),
            delivery,
            delivered: false,
            tail: Vec::new(),
            closed: false,
            flushes: 0,
            first_shutdown_error,
            shutdowns: 0,
        }
    }

    #[test]
    fn certificate_rejection_preserves_rustls_error() {
        let server = peer(Delivery::Complete, None);
        let untrusted = rustls::ClientConfig::builder()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let error = TlsClient::new(server, untrusted, "localhost")
            .unwrap_result()
            .err()
            .expect("untrusted server certificate accepted");
        assert!(
            matches!(
                error,
                TlsError::Tls(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer
                ))
            ),
            "{error:?}"
        );

        let error = TlsClient::new(
            peer(Delivery::Complete, None),
            create_client_config(),
            "other.test",
        )
        .unwrap_result()
        .err()
        .expect("certificate for a different name accepted");
        assert!(
            matches!(
                error,
                TlsError::Tls(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidForNameContext { .. }
                ))
            ),
            "{error:?}"
        );
        connected_client(Delivery::Complete);
    }

    #[test]
    fn empty_read_skips_transport_and_preserves_plaintext() {
        let mut tls = connected_client(Delivery::Complete);
        assert_eq!(tls.read(&mut []).unwrap_result().unwrap(), 0);
        assert!(!tls.get_ref().delivered);
        let mut buf = [0; RESPONSE.len()];
        assert_eq!(tls.read(&mut buf[..1]).unwrap_result().unwrap(), 1);
        assert_eq!(tls.read(&mut []).unwrap_result().unwrap(), 0);
        assert!(tls.has_buffered_input());
        tls.read_exact(&mut buf[1..]).unwrap_result().unwrap();
        assert_eq!(buf, RESPONSE);
    }

    #[test]
    fn expired_reads_allow_buffered_plaintext_but_skip_transport_io() {
        use std::time::{Duration, SystemTime};

        for expired in [
            IOTimeout::Duration(Duration::ZERO),
            IOTimeout::monotonic(Duration::ZERO),
            IOTimeout::at_time(SystemTime::UNIX_EPOCH),
        ] {
            let mut tls = connected_client(Delivery::Complete);
            let mut buf = [0u8; 1];
            let error = tls
                .read_with_timeout(&mut buf, &Some(expired))
                .unwrap_result()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(!tls.get_ref().delivered);
            assert_eq!(tls.read(&mut buf).unwrap_result().unwrap(), 1);
            assert_eq!(buf[0], RESPONSE[0]);
            assert!(tls.get_ref().delivered);
            assert_eq!(
                tls.read_with_timeout(&mut buf, &Some(expired))
                    .unwrap_result()
                    .unwrap(),
                1
            );
            assert_eq!(buf[0], RESPONSE[1]);
        }
    }

    #[test]
    fn expiry_before_alert_preserves_the_entire_shutdown_for_retry() {
        use std::time::{Duration, SystemTime};

        let mut tls = connected_client_with_shutdown_error(Delivery::Complete, None);
        let before = tls.get_ref().flushes;
        for expired in [
            IOTimeout::Duration(Duration::ZERO),
            IOTimeout::monotonic(Duration::ZERO),
            IOTimeout::at_time(SystemTime::UNIX_EPOCH),
        ] {
            let error = tls
                .shutdown_write_with_timeout(&Some(expired))
                .unwrap_result()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(error
                .get_ref()
                .is_some_and(|e| e.is::<WriteShutdownDeadlineElapsed>()));
            assert!(!tls.get_ref().closed);
            assert_eq!(tls.get_ref().flushes, before);
            assert_eq!(tls.get_ref().shutdowns, 0);
        }
        let fresh = Some(IOTimeout::Duration(Duration::from_secs(5)));
        tls.shutdown_write_with_timeout(&fresh)
            .unwrap_result()
            .unwrap();
        assert!(tls.get_ref().closed);
        assert_eq!(tls.get_ref().flushes, before + 1);
        assert_eq!(tls.get_ref().shutdowns, 1);
    }

    #[test]
    fn expiry_after_alert_flush_allows_only_the_remaining_half_close() {
        let mut tls = connected_client_with_shutdown_error(Delivery::Complete, None);
        let before = tls.get_ref().flushes;
        // Split at the same AlertSent boundary used by shutdown so expiry
        // after the flush does not depend on a narrow timing window.
        tls.close().unwrap_result().unwrap();
        assert!(tls.get_ref().closed);
        let expired = Some(IOTimeout::Duration(std::time::Duration::ZERO));
        let error = tls
            .shutdown_write_with_timeout(&expired)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error
            .get_ref()
            .unwrap()
            .is::<WriteShutdownDeadlineElapsed>());
        assert_eq!(tls.get_ref().shutdowns, 0);
        assert_eq!(
            tls.write(b"late").unwrap_result().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        tls.shutdown_write_with_timeout(&None)
            .unwrap_result()
            .unwrap();
        assert_eq!(tls.get_ref().shutdowns, 1);
        assert_eq!(tls.get_ref().flushes, before + 1);
    }

    #[test]
    fn only_a_refused_half_close_can_be_retried_after_timeout() {
        for refused in [true, false] {
            let error = if refused {
                io::Error::new(io::ErrorKind::TimedOut, WriteShutdownDeadlineElapsed)
            } else {
                io::ErrorKind::TimedOut.into()
            };
            let mut tls = connected_client_with_shutdown_error(Delivery::Complete, Some(error));
            let before = tls.get_ref().flushes;
            let budget = Some(IOTimeout::Duration(std::time::Duration::from_secs(5)));
            let result = tls.shutdown_write_with_timeout(&budget).unwrap_result();
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(tls.get_ref().shutdowns, 1);
            let flush = tls.flush().unwrap_result();
            let close = tls.close().unwrap_result();
            let retry = tls.shutdown_write_with_timeout(&budget).unwrap_result();
            if refused {
                flush.unwrap();
                close.unwrap();
                retry.unwrap();
                assert_eq!(tls.get_ref().shutdowns, 2);
            } else {
                for result in [flush, close, retry] {
                    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
                }
                assert_eq!(tls.get_ref().shutdowns, 1);
            }
            assert_eq!(tls.get_ref().flushes, before + 1);
        }
    }

    #[test]
    fn unsupported_half_close_preserves_the_flushed_alert() {
        for close_first in [false, true] {
            let mut tls = connected_client(Delivery::Complete);
            let before = tls.get_ref().flushes;
            if close_first {
                tls.close().unwrap_result().unwrap();
            }
            for _ in 0..2 {
                let error = tls
                    .shutdown_write_with_timeout(&None)
                    .unwrap_result()
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::Unsupported);
                assert!(tls.get_ref().closed);
                tls.flush().unwrap_result().unwrap();
                tls.close().unwrap_result().unwrap();
                assert_eq!(tls.get_ref().flushes, before + 1);
                assert_eq!(
                    tls.write(b"late").unwrap_result().unwrap_err().kind(),
                    io::ErrorKind::BrokenPipe
                );
            }
        }
    }

    #[test]
    fn small_reads_preserve_split_and_coalesced_tls_records() {
        let mut tls = connected_client(Delivery::SplitRecords);
        let expected = [vec![1; 16_000], vec![2; 1024], vec![3; 14_000]].concat();
        let mut received = Vec::new();
        let mut buf = [0; 37];
        while received.len() < expected.len() {
            // Both transport reads precede the first plaintext. Even an
            // expired timeout must allow the rest of the buffered input.
            let timeout =
                (!received.is_empty()).then_some(IOTimeout::Duration(std::time::Duration::ZERO));
            let n = tls
                .read_with_timeout(&mut buf, &timeout)
                .unwrap_result()
                .unwrap();
            assert!(n > 0);
            received.extend_from_slice(&buf[..n]);
            assert_eq!(tls.has_buffered_input(), received.len() < expected.len());
        }
        assert_eq!(received, expected);
    }

    #[test]
    fn authenticated_plaintext_precedes_a_fatal_record_in_the_same_read() {
        // The longer corrupt record spans multiple rustls read_tls calls.
        for size in [16, 12_000] {
            for capacity in [3, 128] {
                let mut tls = connected_client(Delivery::ValidThenCorrupt(size));
                let mut buf = vec![0; capacity];
                let mut received = Vec::new();
                while received.len() < RESPONSE.len() {
                    let n = tls.read(&mut buf).unwrap_result().unwrap();
                    assert!(n > 0);
                    received.extend_from_slice(&buf[..n]);
                    assert!(tls.has_buffered_input());
                }
                assert_eq!(received, RESPONSE);
                assert_eq!(tls.read(&mut []).unwrap_result().unwrap(), 0);
                assert!(tls.has_buffered_input());
                let fatal = tls.read(&mut buf).unwrap_result().unwrap_err();
                assert!(fatal
                    .get_ref()
                    .is_some_and(|cause| cause.is::<rustls::Error>()));
                assert!(tls.read(&mut buf).unwrap_result().is_err());
                assert!(tls.has_buffered_input());
            }
        }
    }

    #[test]
    fn input_probe_distinguishes_record_boundaries_and_fatal_errors() {
        for delivery in [
            Delivery::Complete,
            Delivery::PartialNextRecord,
            Delivery::Corrupt,
        ] {
            let mut tls = connected_client(delivery);
            assert!(!tls.has_buffered_input());
            let mut buf = [0; 128];
            let result = tls.read(&mut buf).unwrap_result();
            assert!(tls.get_ref().delivered);
            if delivery == Delivery::Corrupt {
                let fatal = result.unwrap_err();
                assert!(tls.has_buffered_input());
                assert!(tls.read(&mut buf).unwrap_result().is_err());
                for error in [
                    tls.flush().unwrap_result().unwrap_err(),
                    tls.write(b"data").unwrap_result().unwrap_err(),
                    tls.close().unwrap_result().unwrap_err(),
                ] {
                    assert!(
                        error
                            .get_ref()
                            .is_some_and(|cause| cause.is::<rustls::Error>()),
                        "{error}"
                    );
                    assert_eq!(error.to_string(), fatal.to_string());
                }
            } else {
                assert_eq!(&buf[..result.unwrap()], RESPONSE);
                assert_eq!(
                    tls.has_buffered_input(),
                    delivery == Delivery::PartialNextRecord
                );
            }
        }
    }
}

#[test]
fn test_clean_shutdown() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use std::time::{Duration, SystemTime};

    async fn check_expired_output(tls: &mut impl AsyncWrite) {
        for timeout in [
            Some(IOTimeout::Duration(Duration::ZERO)),
            Some(IOTimeout::at_time(SystemTime::UNIX_EPOCH)),
        ] {
            let error = tls
                .write_with_timeout(b"unexpected", &timeout)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            let error = tls.flush_with_timeout(&timeout).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            let error = tls.shutdown_write_with_timeout(&timeout).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(error
                .get_ref()
                .is_some_and(|e| e.is::<WriteShutdownDeadlineElapsed>()));
        }
    }
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let _server = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        // Empty reads must complete in a single poll even with an expired deadline.
        let expired = Some(IOTimeout::Duration(Duration::ZERO));
        assert_eq!(
            tls.read_with_timeout(&mut [], &expired)
                .unwrap_result()
                .unwrap(),
            0
        );
        check_expired_output(&mut tls).await;
        let deadline = Some(IOTimeout::monotonic(Duration::from_secs(5)));
        let mut buf = [0; 5];
        tls.read_exact_with_timeout(&mut buf[..1], &deadline)
            .await
            .unwrap();
        assert!(tls.has_buffered_input());
        assert_eq!(tls.read(&mut []).unwrap_result().unwrap(), 0);
        assert!(tls.has_buffered_input());
        tls.read_exact_with_timeout(&mut buf[1..], &deadline)
            .await
            .unwrap();
        assert_eq!(&buf, b"hello");
        // The client waits for our goodbye before it sends close_notify.
        assert!(!tls.has_buffered_input());
        tls.write_all(b"goodbye").await.unwrap();
        tls.close().await.unwrap();
        tls.flush().await.unwrap();
        assert_eq!(
            tls.write(b"late").await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(tls.read_with_timeout(&mut buf, &deadline).await.unwrap(), 0);
        assert!(tls.has_buffered_input());
        true
    });

    let _client = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        check_expired_output(&mut tls).await;
        tls.write_all(b"hello").await.unwrap();
        tls.flush().await.unwrap();
        // Reading just one byte leaves the rest of this record in rustls.
        let mut buf = [0u8; 256];
        assert_eq!(tls.read(&mut buf[..1]).await.unwrap(), 1);
        assert!(tls.has_buffered_input());
        assert!(tls.has_buffered_input());
        let n = tls.read(&mut buf[1..]).await.unwrap();
        assert_eq!(str::from_utf8(&buf[..=n]).unwrap(), "goodbye");

        // Next read should return 0 (EOF from close_notify).
        let n = tls.read(&mut buf).await.unwrap();
        assert_eq!(n, 0);
        assert!(tls.has_buffered_input());

        tls.close().await.unwrap();
        tls.flush().await.unwrap();
        assert_eq!(
            tls.write(b"late").await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        true
    });

    reactor.run();

    assert!(_server.unwrap_result());
    assert!(_client.unwrap_result());
}

#[test]
fn server_handshake_times_out_while_peer_stays_connected() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    use std::time::Duration;

    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);
    let server = reactor.spawn_with_result(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let timeout = Some(IOTimeout::Duration(Duration::from_millis(200)));
        matches!(
            TlsServer::new_with_timeout(stream, create_server_config(), &timeout).await,
            Err(TlsError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        )
    });
    let client = reactor.spawn_with_result(async move {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let watchdog = Some(IOTimeout::from_duration(Duration::from_secs(4)));
        stream.read_with_timeout(&mut [0], &watchdog).await
    });
    reactor.run();
    assert!(server.unwrap_result());
    assert_eq!(client.unwrap_result().unwrap(), 0);
}

#[test]
fn server_reads_buffered_data_then_reports_tls_shutdown() {
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
    for clean_shutdown in [false, true] {
        let reactor = Reactor::new();
        let (mut listener, addr) = test_listener(&reactor);
        let server = reactor.spawn_with_result(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut tls = TlsServer::new(stream, create_server_config())
                .await
                .unwrap();
            let mut payload = [0; 4];
            for byte in &mut payload {
                tls.read_exact(std::slice::from_mut(byte)).await?;
            }
            assert_eq!(&payload, b"ping");
            tls.write_all(b"!").await?;
            let mut byte = [0];
            for _ in 0..2 {
                let result = tls.read(&mut byte).await;
                if clean_shutdown {
                    assert_eq!(result?, 0);
                } else {
                    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
                }
            }
            if clean_shutdown {
                tls.write_all(b"k").await?;
            }
            Ok::<(), io::Error>(())
        });
        let client = reactor.spawn_with_result(async move {
            let stream = TcpStream::connect(addr).await?;
            let mut tls = TlsClient::new(stream, create_client_config(), "localhost")
                .await
                .unwrap();
            tls.write_all(b"ping").await?;
            let mut ack = [0];
            tls.read_exact(&mut ack).await?;
            assert_eq!(&ack, b"!");
            if clean_shutdown {
                tls.close().await?;
                let deadline = Some(IOTimeout::from_duration(std::time::Duration::from_secs(5)));
                let mut reply = [0];
                tls.read_exact_with_timeout(&mut reply, &deadline).await?;
                assert_eq!(&reply, b"k");
            }
            Ok::<(), io::Error>(())
        });
        reactor.run();
        server.unwrap_result().unwrap();
        client.unwrap_result().unwrap();
    }
}

/// Test transferring a 1 MB payload in both directions over TLS.
#[test]
fn test_1mb_payload() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let payload_size: usize = 1024 * 1024; // 1 MB

    let _server = reactor.spawn_with_result(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let mut tls = TlsServer::new(stream, config).await.unwrap();

        // Read the full payload.
        let mut received = Vec::new();
        loop {
            let mut buf = [0u8; 16384];
            let n = tls.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            if received.len() >= payload_size {
                break;
            }
        }

        assert_eq!(received.len(), payload_size);

        // Verify content.
        for (i, byte) in received.iter().enumerate() {
            assert_eq!(*byte, (i % 251) as u8, "mismatch at byte {}", i);
        }

        // Echo back the payload (server -> client large transfer).
        tls.write_all(&received).await.unwrap();
        tls.close().await.unwrap();
        true
    });

    let _client = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tls = TlsClient::new(stream, config, "localhost").await.unwrap();

        // Build deterministic payload.
        let mut payload = vec![0u8; payload_size];
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }

        // Send 1 MB to server.
        tls.write_all(&payload).await.unwrap();
        tls.flush().await.unwrap();

        // Read 1 MB echo back from server.
        let mut received = Vec::new();
        loop {
            let mut buf = [0u8; 16384];
            let n = tls.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            if received.len() >= payload_size {
                break;
            }
        }

        assert_eq!(received.len(), payload_size);
        assert_eq!(received, payload, "echoed payload does not match");

        tls.close().await.unwrap();
        true
    });

    reactor.run();

    assert!(_server.unwrap_result());
    assert!(_client.unwrap_result());
}

#[test]
fn test_invalid_server_name_returns_typed_error() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let _server = reactor.spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        // Client will fail before handshake, just accept and drop.
    });

    let result = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();

        // "not a valid name!!!" is not a valid DNS name — fails at ServerName::try_from,
        // before any I/O, and produces TlsError::InvalidServerName.
        match TlsClient::new(stream, config, "not a valid name!!!").await {
            Err(TlsError::InvalidServerName(_)) => true,
            Err(other) => panic!("expected InvalidServerName, got: {other}"),
            Ok(_) => panic!("expected error, got Ok"),
        }
    });

    reactor.run();
    assert!(result.unwrap_result());
}

#[test]
fn test_connection_metadata_after_handshake() {
    let reactor = Reactor::new();
    let (mut listener, addr) = test_listener(&reactor);

    let _server = reactor.spawn(async move {
        let config = create_server_config();
        let (stream, _) = listener.accept().await.unwrap();
        let server = TlsServer::new(stream, config).await.unwrap();

        // Server should also see the negotiated metadata.
        assert!(
            server.protocol_version().is_some(),
            "server should have protocol version"
        );
        assert!(
            server.negotiated_cipher_suite().is_some(),
            "server should have cipher suite"
        );

        // No client certificate was presented (no mutual TLS).
        assert!(server.peer_certificates().is_none());
    });

    let result = reactor.spawn_with_result(async move {
        let config = create_client_config();
        let stream = TcpStream::connect(addr).await.unwrap();
        let client = TlsClient::new(stream, config, "localhost").await.unwrap();

        // After handshake, protocol version and cipher suite must be available.
        let version = client
            .protocol_version()
            .expect("protocol_version should be Some after handshake");
        let cipher = client
            .negotiated_cipher_suite()
            .expect("negotiated_cipher_suite should be Some after handshake");

        // Verify they are reasonable values.
        println!("negotiated: {:?}, cipher: {:?}", version, cipher);

        // ALPN is None because we didn't configure it — that's expected.
        assert!(client.alpn_protocol().is_none());

        true
    });

    reactor.run();
    assert!(result.unwrap_result());
}
