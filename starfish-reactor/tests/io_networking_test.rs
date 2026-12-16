use std::future::{Future, poll_fn};
use std::net::{self, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use std::{error, io, str, time};

use rstest::rstest;

use starfish_reactor::cooperative_io::async_read::{AsyncRead, AsyncReadExtension};
use starfish_reactor::cooperative_io::async_write::AsyncWriteExtension;
use starfish_reactor::cooperative_io::io_timeout::{IODeadline, IOTimeout};

use starfish_reactor::cooperative_io::tcp_listener::TcpListener;
use starfish_reactor::cooperative_io::tcp_stream::TcpStream;
#[cfg(target_os = "linux")]
use starfish_reactor::cooperative_io::udp_socket::UdpEcnCodepoint;
use starfish_reactor::cooperative_io::udp_socket::UdpSocket;

use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_reactor::reactor::Reactor;

async fn http_perform_get_request(url: String) -> Result<String, Box<dyn error::Error>> {
    println!("verify_tcp_connect");

    let socket_address = url.to_socket_addrs().unwrap().next().unwrap();
    let mut tcp_stream = TcpStream::connect(socket_address).await?;

    let request_str =
        "GET / HTTP/1.1\r\nHost: www.wp.pl\r\nUser-Agent: curl\r\nAccept: */*\r\n\r\n";

    let _written_bytes = tcp_stream
        .write(request_str.as_bytes().to_vec().as_mut_slice())
        .await?;

    let mut buffer: Vec<u8> = vec![1; 32 * 1024];

    let read_bytes = tcp_stream.read(buffer.as_mut_slice()).await?;

    let response = str::from_utf8(&buffer[..read_bytes])?.to_string();

    println!("{}", response);

    drop(tcp_stream);

    Ok(response)
}

async fn verify_http_get_request(url: String) -> Result<bool, Box<dyn error::Error>> {
    http_perform_get_request(url).await?;

    Ok(true)
}

#[test]
fn test_tcp_read() {
    let reactor = Reactor::new();

    //let mut result_wait = reactor.spawn_with_result(verify_tcp_connect("127.0.0.1:80".to_string()));
    let result_wait =
        reactor.spawn_with_result(verify_http_get_request("www.wp.pl:80".to_string()));

    reactor.run();

    assert!(matches!(result_wait.unwrap_result(), Ok(true)));
}

async fn handle_tcp_client(mut tcp_listener: TcpListener) -> Result<bool, Box<dyn error::Error>> {
    println!("handle_tcp_client");

    let (mut tcp_stream, _) = tcp_listener.accept().await?;

    let mut buffer: Vec<u8> = vec![1; 1024];

    let read_bytes = tcp_stream.read(buffer.as_mut_slice()).await?;

    let body = str::from_utf8(&buffer[..read_bytes])?;

    println!("body: {}", body);

    let reply_string = "reply string";

    let written_bytes = tcp_stream
        .write(reply_string.as_bytes().to_vec().as_mut_slice())
        .await?;

    Ok(read_bytes == written_bytes)
}

async fn create_tcp_server(address: String) -> Result<bool, Box<dyn error::Error>> {
    let tcp_listener = TcpListener::bind(address.clone()).await.unwrap();

    let (result, client_result) = Reactor::with_local(|reactor| {
        (
            reactor.spawn_with_result(handle_tcp_client(tcp_listener)),
            reactor.spawn_with_result(http_perform_get_request(address.clone())),
        )
    });

    result.await?;
    client_result.await?;

    println!("done");

    Ok(true)
}

#[test]
fn test_tcp_server() {
    let reactor = Reactor::new();

    let result_wait = reactor.spawn_with_result(create_tcp_server("127.0.0.1:9099".to_string()));

    reactor.run();

    assert!(matches!(result_wait.unwrap_result(), Ok(true)));
}

fn drop_before_registration(future: impl Future) {
    use std::task::{Context, Waker};
    let mut first = std::pin::pin!(future);
    assert!(
        first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

// Probe with std so failures from the reactor itself are never skipped.
fn ipv6_loopback_available() -> bool {
    #[cfg(unix)]
    const FAMILY_UNSUPPORTED: i32 = libc::EAFNOSUPPORT;
    #[cfg(windows)]
    const FAMILY_UNSUPPORTED: i32 = windows::Win32::Networking::WinSock::WSAEAFNOSUPPORT.0;

    match net::UdpSocket::bind("[::1]:0") {
        Ok(_) => true,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
            ) || e.raw_os_error() == Some(FAMILY_UNSUPPORTED) =>
        {
            eprintln!("Skipping IPv6 loopback case: {e}");
            false
        }
        Err(e) => panic!("IPv6 loopback probe failed: {e}"),
    }
}

#[test]
fn accept_returns_the_client_address_with_and_without_timeout() {
    let reactor = Reactor::new();
    let task = reactor.spawn_with_result(async {
        let budget = Duration::from_secs(5);
        let timeout = Some(IOTimeout::Duration(budget));
        for bind_addr in [
            net::SocketAddr::from((net::Ipv4Addr::LOCALHOST, 0)),
            net::SocketAddr::from((net::Ipv6Addr::LOCALHOST, 0)),
        ] {
            if bind_addr.is_ipv6() && !ipv6_loopback_available() {
                continue;
            }
            let mut listener = TcpListener::bind(bind_addr).await.unwrap();
            let addr = listener.local_addr().unwrap();
            for timed in [false, true] {
                let peer = net::TcpStream::connect_timeout(&addr, budget).unwrap();
                let (stream, client_addr) = if timed {
                    listener.accept_with_timeout(&timeout).await.unwrap()
                } else {
                    listener.accept().await.unwrap()
                };
                assert_eq!(client_addr, peer.local_addr().unwrap());
                drop(stream);
            }
        }
    });
    reactor.run();
    task.unwrap_result();
}

#[test]
fn accept_preserves_the_peer_when_it_resets_before_delivery() {
    let reactor = Reactor::new();
    let task = reactor.spawn_with_result(async {
        let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let budget = Duration::from_secs(5);
        let peer =
            net::TcpStream::connect_timeout(&listener.local_addr().unwrap(), budget).unwrap();
        let expected = peer.local_addr().unwrap();
        let peer = socket2::Socket::from(peer);
        peer.set_linger(Some(Duration::ZERO)).unwrap();

        // This checks delivery through the public API. The backend unit
        // test also waits for the server to observe ConnectionReset.
        // On resumption accept has completed but its result is still pending.
        let timeout = Some(IOTimeout::Duration(budget));
        let mut accept = std::pin::pin!(listener.accept_with_timeout(&timeout));
        let mut peer = Some(peer);
        let mut parked = false;
        let (_stream, address) = poll_fn(|cx| {
            if parked {
                drop(peer.take());
            }
            parked = true;
            accept.as_mut().poll(cx)
        })
        .await
        .unwrap();
        assert!(peer.is_none());
        assert_eq!(address, expected);
    });
    reactor.run();
    task.unwrap_result();
}

fn check_cancelled_tcp(reactor: Reactor) {
    let task = reactor.spawn_with_result(async {
        let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let timeout = Some(IOTimeout::Duration(Duration::from_secs(3)));

        // A cancelled ConnectEx must not leave a ghost connection in the
        // listen queue. An unpublished AcceptEx must not consume the next one.
        #[cfg(windows)]
        drop_before_registration(TcpStream::connect(address));
        drop_before_registration(listener.accept());
        let mut peer = TcpStream::connect_with_timeout(address, &timeout)
            .await
            .unwrap();
        let (mut stream, _) = listener.accept_with_timeout(&timeout).await.unwrap();

        let mut bytes = [0; 4];
        drop_before_registration(stream.read(&mut bytes));
        drop_before_registration(peer.write(b"lost"));
        peer.write_all_with_timeout(b"next", &timeout)
            .await
            .unwrap();
        stream
            .read_exact_with_timeout(&mut bytes, &timeout)
            .await
            .unwrap();
        assert_eq!(&bytes, b"next");
    });
    reactor.run();
    task.unwrap_result();
}

#[test]
fn dropping_tcp_before_registration_preserves_the_next_operation() {
    check_cancelled_tcp(Reactor::new());
}

#[cfg(windows)]
#[test]
fn polling_tcp_drop_before_registration() {
    use starfish_reactor::cooperative_io::pooling_io_manager::PoolingIOManagerCreateOptions;
    check_cancelled_tcp(
        Reactor::try_new_with_io_manager(PoolingIOManagerCreateOptions::new()).unwrap(),
    );
}

fn check_cancelled_udp(reactor: Reactor) {
    let task = reactor.spawn_with_result(async {
        let mut socket = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let peer = net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let timeout = Some(IOTimeout::Duration(Duration::from_secs(2)));
        let mut bytes = [0; 32];
        drop_before_registration(socket.recv_from_with_timeout(&mut bytes, &timeout));
        peer.send_to(b"next", socket.local_addr().unwrap()).unwrap();
        let (n, from) = socket
            .recv_from_with_timeout(&mut bytes, &timeout)
            .await
            .unwrap();
        assert_eq!(from, peer.local_addr().unwrap());
        assert_eq!(&bytes[..n], b"next");
    });
    reactor.run();
    task.unwrap_result();
}

#[test]
fn dropping_udp_receive_before_registration_leaves_the_next_datagram() {
    check_cancelled_udp(Reactor::new());
}

#[cfg(windows)]
#[test]
fn polling_udp_drop_before_registration() {
    use starfish_reactor::cooperative_io::pooling_io_manager::PoolingIOManagerCreateOptions;
    check_cancelled_udp(
        Reactor::try_new_with_io_manager(PoolingIOManagerCreateOptions::new()).unwrap(),
    );
}

#[cfg(windows)]
#[test]
fn polling_manager_submits_and_completes_udp_sends() {
    use starfish_reactor::cooperative_io::pooling_io_manager::PoolingIOManagerCreateOptions;

    let reactor = Reactor::try_new_with_io_manager(PoolingIOManagerCreateOptions::new()).unwrap();
    let task = reactor.spawn_with_result(async {
        let receiver = net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let destination = receiver.local_addr().unwrap();
        let mut sender = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let timeout = Some(IOTimeout::Duration(Duration::from_secs(2)));
        let mut payload = *b"tracked";
        let receipt = Arc::new(OnceLock::new());
        assert_eq!(
            sender
                .send_to_with_submission(destination, &mut payload, &timeout, None, receipt.clone())
                .await
                .unwrap(),
            payload.len()
        );
        assert!(receipt.get().is_some());
        let mut bytes = [0; 32];
        let (n, _) = receiver.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..n], &payload);
    });
    reactor.run();
    task.unwrap_result();
}

#[test]
fn expired_connect_and_ready_read_leave_tcp_untouched() {
    let reactor = Reactor::new();
    let task = reactor.spawn_with_result(async {
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let expired_waits = [
            IOTimeout::Duration(Duration::ZERO),
            IOTimeout::monotonic(Duration::ZERO),
            IOTimeout::at_time(time::SystemTime::UNIX_EPOCH),
        ];
        for expired in expired_waits {
            let timeout = Some(expired);
            let mut connect = std::pin::pin!(TcpStream::connect_with_timeout(addr, &timeout));
            assert!(matches!(
                connect.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())),
                std::task::Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::TimedOut
            ));
        }
        // A live connect gives the peer a positive control. The first accept
        // must belong to it, with no connection from the expired attempts.
        let budget = IOTimeout::monotonic(Duration::from_secs(5));
        let mut live = TcpStream::connect_with_timeout(addr, &Some(budget))
            .await
            .unwrap();
        let mut peer = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(!budget.remaining_duration().is_zero());
                    std::thread::yield_now();
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        };
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        // Already queued bytes must survive an expired read too.
        use std::io::Write;
        peer.set_nonblocking(false).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        peer.write_all(b"x").unwrap();
        while !live.is_read_ready().unwrap() {
            assert!(!budget.remaining_duration().is_zero());
            std::thread::yield_now();
        }
        let mut byte = [0];
        for expired in expired_waits {
            assert_eq!(
                live.read_with_timeout(&mut byte, &Some(expired))
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(byte, [0]);
        }
        // A parent future can do work between publishing a child wait and
        // returning Pending to the reactor. Hold it until the entire fresh
        // interval has elapsed, with a byte already available to the OS.
        {
            let interval = Duration::from_millis(50);
            let timeout = Some(IOTimeout::Duration(interval));
            let mut read = std::pin::pin!(live.read_with_timeout(&mut byte, &timeout));
            let mut published = false;
            let result = std::future::poll_fn(|cx| {
                let result = read.as_mut().poll(cx);
                if !published {
                    assert!(result.is_pending());
                    published = true;
                    std::thread::sleep(interval);
                }
                result
            })
            .await;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
        assert_eq!(byte, [0]);
        assert!(live.is_read_ready().unwrap());
        live.read_exact_with_timeout(&mut byte, &Some(budget))
            .await
            .unwrap();
        assert_eq!(&byte, b"x");
    });
    reactor.run();
    task.unwrap_result();
}

#[test]
fn tracked_udp_send_respects_both_limits_and_commits_once() {
    let reactor = Reactor::new();
    let task = reactor.spawn_with_result(async {
        let receiver = net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let destination = receiver.local_addr().unwrap();
        let mut sender = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let receipt = Arc::new(OnceLock::new());
        let now = time::Instant::now();
        let wall = time::SystemTime::now();
        let budget = Duration::from_secs(60);
        for (clock, cutoff) in [
            (Some(wall), now + budget),
            (Some(wall + budget), now),
            (None, now),
        ] {
            let err = sender
                .send_to_with_submission_until_capped(
                    destination,
                    &mut [1],
                    clock.map(IODeadline::Absolute),
                    Some(cutoff),
                    None,
                    receipt.clone(),
                )
                .await
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(receipt.get().is_none());
        }
        let n = sender
            .send_to_with_submission_until_capped(
                destination,
                &mut [2],
                Some(IODeadline::Absolute(wall + budget)),
                Some(now + budget),
                None,
                receipt.clone(),
            )
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert!(receipt.get().is_some());
        let mut buf = [0];
        receiver.recv_from(&mut buf).unwrap();
        assert_eq!(buf, [2]);
        receiver.set_nonblocking(true).unwrap();
        assert_eq!(
            receiver.recv_from(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    });
    reactor.run();
    task.unwrap_result();
}

#[test]
fn expired_tracked_udp_send_leaves_no_receipt_or_datagram() {
    let reactor = Reactor::new();
    let task = reactor.spawn_with_result(async {
        let receiver = net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut sender = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let receipt = Arc::new(OnceLock::new());
        // Model a caller descheduled during the handoff. Restarting this
        // positive budget at UDP entry would send a real loopback datagram.
        let started = time::Instant::now() - Duration::from_secs(2);
        let deadline = IODeadline::capture(IOTimeout::Duration(Duration::from_secs(1)), started);
        let result = sender
            .send_to_with_submission_until(
                receiver.local_addr().unwrap(),
                &mut [1],
                Some(deadline),
                None,
                receipt.clone(),
            )
            .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(receipt.get().is_none());
        assert!(matches!(
            receiver.recv_from(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    });
    reactor.run();
    task.unwrap_result();
}

fn udp_net_server(udp_server_socket: net::UdpSocket) {
    let mut buffer: Vec<u8> = vec![1; 1024];

    let (received, socket_addr) = udp_server_socket.recv_from(&mut buffer).unwrap();

    println!("[]udp_net_server::received {} {:?}", received, socket_addr);

    std::thread::sleep(time::Duration::from_secs(5));

    udp_server_socket
        .send_to(&buffer[..512], socket_addr)
        .unwrap();
}

async fn udp_cooperative_client(
    udp_server_port: u16,
    send_timeout: Option<IOTimeout>,
    recv_timeout: Option<IOTimeout>,
) -> Result<bool, Box<dyn error::Error>> {
    let source_address = "0.0.0.0:0"
        .to_socket_addrs()?
        .next()
        .ok_or(io::Error::other("failed to resolve address"))?;

    let mut udp_client_socket = UdpSocket::bind(source_address).await?;

    let mut buffer: Vec<u8> = vec![1; 1024];

    let destination_address = format!("127.0.0.1:{}", udp_server_port)
        .to_socket_addrs()?
        .next()
        .ok_or(io::Error::other("failed to resolve address"))?;

    let send_bytes = if send_timeout.is_some() {
        let receipt = Arc::new(OnceLock::new());
        let bytes = {
            let mut send = std::pin::pin!(udp_client_socket.send_to_with_submission(
                destination_address,
                &mut buffer,
                &send_timeout,
                None,
                receipt.clone(),
            ));
            let mut first_poll = true;
            poll_fn(|cx| {
                let result = send.as_mut().poll(cx);
                if first_poll && result.is_pending() {
                    // Every backend needs the reactor to register or service this wait.
                    assert!(receipt.get().is_none());
                }
                first_poll = false;
                result
            })
            .await?
        };
        assert!(receipt.get().is_some());
        let reused = udp_client_socket
            .send_to_with_submission(
                destination_address,
                &mut buffer,
                &send_timeout,
                None,
                receipt,
            )
            .await;
        assert_eq!(reused.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        bytes
    } else {
        udp_client_socket
            .send_to_with_timeout(destination_address, &mut buffer, &send_timeout)
            .await?
    };

    println!("[]::udp_cooperative_client::send {}", send_bytes);

    let (recive_bytes, source_address) = udp_client_socket
        .recv_from_with_timeout(&mut buffer, &recv_timeout)
        .await?;

    println!(
        "[]::udp_cooperative_client::recv {} from:{:?}",
        recive_bytes, source_address
    );

    Ok(recive_bytes == 512 && send_bytes == 1024)
}

#[rstest]
#[case(None, None)]
#[case(Some(IOTimeout::from_duration(Duration::from_secs(4))), None)]
fn test_udp_client(
    #[case] send_timeout_in_sec: Option<IOTimeout>,
    #[case] recv_timeout_in_sec: Option<IOTimeout>,
) {
    println!("test_udp_client");

    let udp_server_socket = net::UdpSocket::bind("127.0.0.1:0").unwrap();

    let udp_server_port = udp_server_socket.local_addr().unwrap().port();

    let udp_thread_handle = std::thread::spawn(move || {
        udp_net_server(udp_server_socket);
    });

    let reactor = Reactor::new();

    let result_future = reactor.spawn_with_result(udp_cooperative_client(
        udp_server_port,
        send_timeout_in_sec,
        recv_timeout_in_sec,
    ));

    reactor.run();

    assert!(matches!(result_future.unwrap_result(), Ok(true)));

    udp_thread_handle.join().unwrap();
}

// ---- Timeout tests ----

/// TCP accept times out when no client connects.
#[test]
fn test_tcp_accept_timeout() {
    let reactor = Reactor::new();
    let task = reactor.spawn_with_result(async {
        let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let timeout = Some(IOTimeout::from_duration(Duration::from_millis(200)));
        let Err(error) = listener.accept_with_timeout(&timeout).await else {
            panic!("accepted a connection without a client");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    });
    reactor.run();
    task.unwrap_result();
}

/// TCP read times out when the peer never sends data.
#[test]
fn test_tcp_read_timeout() {
    // Bind a std listener to get an OS-assigned port.
    let std_listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server_addr = std_listener.local_addr().unwrap();

    // Server thread: accept the connection but never send any data.
    let server_handle = std::thread::spawn(move || {
        let (_stream, _) = std_listener.accept().unwrap();
        // Hold connection open while the client times out.
        std::thread::sleep(Duration::from_secs(3));
    });

    async fn read_with_short_timeout(addr: std::net::SocketAddr) -> io::Result<bool> {
        let mut tcp_stream = TcpStream::connect(addr).await?;
        let timeout = Some(IOTimeout::from_duration(Duration::from_millis(500)));
        let mut buf = vec![0u8; 1024];

        let result = tcp_stream.read_with_timeout(&mut buf, &timeout).await;
        assert!(result.is_err(), "read should have timed out");
        Ok(true)
    }

    let reactor = Reactor::new();
    let result = reactor.spawn_with_result(read_with_short_timeout(server_addr));
    reactor.run();
    assert!(matches!(result.unwrap_result(), Ok(true)));

    server_handle.join().unwrap();
}

/// TCP connect times out when targeting a non-routable address.
#[test]
fn test_tcp_connect_timeout() {
    async fn connect_with_short_timeout() -> io::Result<bool> {
        // 192.0.2.1 is TEST-NET-1 (RFC 5737) — packets are dropped, so connect hangs.
        let addr: std::net::SocketAddr = "192.0.2.1:12345".parse().unwrap();
        let timeout = Some(IOTimeout::from_duration(Duration::from_millis(500)));

        let result = TcpStream::connect_with_timeout(addr, &timeout).await;

        assert!(result.is_err(), "connect should have timed out");
        Ok(true)
    }

    let reactor = Reactor::new();
    let result = reactor.spawn_with_result(connect_with_short_timeout());
    reactor.run();
    assert!(matches!(result.unwrap_result(), Ok(true)));
}

/// TCP connect fails when the target port has no listener.
#[test]
fn test_tcp_connect_refused() {
    let std_listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    drop(std_listener);

    async fn connect_refused(addr: std::net::SocketAddr) -> io::Result<bool> {
        let result = TcpStream::connect(addr).await;
        assert!(
            result.is_err(),
            "connect should fail when no listener exists"
        );
        Ok(true)
    }

    let reactor = Reactor::new();
    let result = reactor.spawn_with_result(connect_refused(addr));
    reactor.run();
    assert!(matches!(result.unwrap_result(), Ok(true)));
}

fn check_udp_recv_timeout(reactor: Reactor, source_address: net::SocketAddr) {
    let result = reactor.spawn_with_result(async move {
        if source_address.is_ipv6() && !ipv6_loopback_available() {
            return Ok(());
        }
        let mut udp_socket = UdpSocket::bind(source_address).await?;

        let timeout = Some(IOTimeout::from_duration(Duration::from_millis(200)));
        let mut buf = vec![0u8; 1024];

        let result = udp_socket.recv_from_with_timeout(&mut buf, &timeout).await;

        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // Completion backends cancel the actual operation. A readiness deadline
        // on kqueue can expire before the callback issues a syscall.
        assert_eq!(
            starfish_reactor::cooperative_io::udp_socket::is_io_cancelled_by_kernel(&error),
            cfg!(any(target_os = "linux", windows))
        );
        // Reuse the same socket and buffer. Once cancellation completes,
        // only the next receive can take this datagram.
        let peer = net::UdpSocket::bind(source_address)?;
        peer.send_to(b"after timeout", udp_socket.local_addr()?)?;
        let timeout = Some(IOTimeout::from_duration(Duration::from_secs(2)));
        let (n, from) = udp_socket
            .recv_from_with_timeout(&mut buf, &timeout)
            .await?;
        assert_eq!(from, peer.local_addr()?);
        assert_eq!(&buf[..n], b"after timeout");
        Ok::<(), io::Error>(())
    });
    reactor.run();
    result.unwrap_result().unwrap();
}

#[test]
fn test_udp_recv_timeout() {
    check_udp_recv_timeout(Reactor::new(), "127.0.0.1:0".parse().unwrap());
}

#[cfg(windows)]
#[rstest]
#[case::ipv4("127.0.0.1:0")]
#[case::ipv6("[::1]:0")]
fn polling_udp_recv_timeout(#[case] address: &str) {
    use starfish_reactor::cooperative_io::pooling_io_manager::PoolingIOManagerCreateOptions;

    let reactor = Reactor::try_new_with_io_manager(PoolingIOManagerCreateOptions::new()).unwrap();
    check_udp_recv_timeout(reactor, address.parse().unwrap());
}

// ---- IPv6 UDP tests ----

fn udp6_net_server(udp_server_socket: net::UdpSocket) {
    let mut buffer: Vec<u8> = vec![1; 1024];

    let (received, socket_addr) = udp_server_socket.recv_from(&mut buffer).unwrap();

    println!("[]udp6_net_server::received {} {:?}", received, socket_addr);

    std::thread::sleep(time::Duration::from_secs(5));

    udp_server_socket
        .send_to(&buffer[..512], socket_addr)
        .unwrap();
}

async fn udp6_cooperative_client(
    udp_server_port: u16,
    send_timeout: Option<IOTimeout>,
    recv_timeout: Option<IOTimeout>,
) -> Result<bool, Box<dyn error::Error>> {
    let source_address: std::net::SocketAddr = "[::]:0".parse()?;

    let mut udp_client_socket = UdpSocket::bind(source_address).await?;

    let mut buffer: Vec<u8> = vec![1; 1024];

    let destination_address: std::net::SocketAddr = format!("[::1]:{}", udp_server_port).parse()?;

    let send_bytes = udp_client_socket
        .send_to_with_timeout(destination_address, &mut buffer, &send_timeout)
        .await?;

    println!("[]::udp6_cooperative_client::send {}", send_bytes);

    let (receive_bytes, source_address) = udp_client_socket
        .recv_from_with_timeout(&mut buffer, &recv_timeout)
        .await?;

    println!(
        "[]::udp6_cooperative_client::recv {} from:{:?}",
        receive_bytes, source_address
    );

    assert!(source_address.is_ipv6(), "source address should be IPv6");

    Ok(receive_bytes == 512 && send_bytes == 1024)
}

#[rstest]
#[case(None, None)]
#[case(Some(IOTimeout::from_duration(Duration::from_secs(4))), None)]
fn test_udp6_client(
    #[case] send_timeout_in_sec: Option<IOTimeout>,
    #[case] recv_timeout_in_sec: Option<IOTimeout>,
) {
    if !ipv6_loopback_available() {
        return;
    }

    let udp_server_socket = net::UdpSocket::bind("[::1]:0").unwrap();

    let udp_server_port = udp_server_socket.local_addr().unwrap().port();

    let udp_thread_handle = std::thread::spawn(move || {
        udp6_net_server(udp_server_socket);
    });

    let reactor = Reactor::new();

    let result_future = reactor.spawn_with_result(udp6_cooperative_client(
        udp_server_port,
        send_timeout_in_sec,
        recv_timeout_in_sec,
    ));

    reactor.run();

    assert!(matches!(result_future.unwrap_result(), Ok(true)));

    udp_thread_handle.join().unwrap();
}

/// IPv6 UDP recv_from times out when no one sends.
#[test]
fn test_udp6_recv_timeout() {
    check_udp_recv_timeout(Reactor::new(), "[::1]:0".parse().unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn test_udp_loopback_preserves_ecn_codepoint() {
    let std_server_socket = net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = std_server_socket.local_addr().unwrap();
    let server_socket = UdpSocket::new(std_server_socket);
    let client_socket = UdpSocket::new(net::UdpSocket::bind("127.0.0.1:0").unwrap());

    let reactor = Reactor::new();

    let server_result = reactor.spawn_with_result(async move {
        let mut server_socket = server_socket;
        let mut buf = [0u8; 32];
        let (received, _peer_addr, ecn) = server_socket.recv_from_with_ecn(&mut buf).await?;
        assert_eq!(&buf[..received], b"ecn");
        Ok::<Option<UdpEcnCodepoint>, io::Error>(ecn)
    });

    let client_result = reactor.spawn_with_result(async move {
        let mut client_socket = client_socket;
        let mut payload = b"ecn".to_vec();
        let sent = client_socket
            .send_to_with_ecn(server_addr, &mut payload, Some(UdpEcnCodepoint::Ect0))
            .await?;
        Ok::<usize, io::Error>(sent)
    });

    reactor.run();

    assert_eq!(client_result.unwrap_result().unwrap(), 3);
    assert_eq!(
        server_result.unwrap_result().unwrap(),
        Some(UdpEcnCodepoint::Ect0)
    );
}
