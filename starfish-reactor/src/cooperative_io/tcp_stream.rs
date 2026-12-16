//! Cooperative async TCP stream.
//!
//! Provides `TcpStream` with `AsyncRead` and `AsyncWrite` implementations for
//! non-blocking TCP communication within the reactor's cooperative scheduler.
//! Idle owners can check read readiness without consuming bytes. A write-side
//! shutdown leaves the stream readable until the peer closes.

use std::{
    future::Future,
    io,
    net::{self, SocketAddr},
};

use super::{
    async_read::AsyncRead,
    async_write::{AsyncWrite, WriteShutdownDeadlineElapsed},
    io_network::{tcp_stream_connect, tcp_stream_read, tcp_stream_write},
    io_timeout::{IODeadline, IOTimeout},
};

#[cfg(windows)]
fn windows_read_ready(
    ready: i32,
    events: windows::Win32::Networking::WinSock::WSAPOLL_EVENT_FLAGS,
) -> io::Result<bool> {
    use windows::Win32::Networking::WinSock::{POLLNVAL, WSAENOTSOCK};

    if events.contains(POLLNVAL) {
        return Err(io::Error::from_raw_os_error(WSAENOTSOCK.0));
    }
    Ok(ready != 0)
}

pub struct TcpStream {
    inner: net::TcpStream,
}

impl TcpStream {
    pub(super) fn new(inner: net::TcpStream) -> TcpStream {
        TcpStream { inner }
    }

    /// Check for readable bytes, EOF or a pending socket error without waiting.
    /// An invalid socket returns an error. The peer may still close after this snapshot.
    #[cfg(unix)]
    pub fn is_read_ready(&self) -> io::Result<bool> {
        use std::os::fd::AsRawFd;

        super::unix::socket_ready(self.inner.as_raw_fd(), libc::POLLIN)
    }

    /// Check for readable bytes, EOF or a pending socket error without waiting.
    /// An invalid socket returns an error. The peer may still close after this snapshot.
    #[cfg(windows)]
    pub fn is_read_ready(&self) -> io::Result<bool> {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            POLLRDNORM, SOCKET, WSAGetLastError, WSAPOLLFD, WSAPoll,
        };

        let mut fd = WSAPOLLFD {
            fd: SOCKET(self.inner.as_raw_socket() as usize),
            events: POLLRDNORM,
            revents: Default::default(),
        };
        // SAFETY: the socket and one exclusively borrowed, initialized record
        // outlive this synchronous call. WSAPoll retains neither.
        match unsafe { WSAPoll(&mut fd, 1, 0) } {
            // SAFETY: read the current thread's Winsock error immediately.
            -1 => Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0)),
            ready => windows_read_ready(ready, fd.revents),
        }
    }

    pub async fn connect(socket_address: SocketAddr) -> io::Result<TcpStream> {
        TcpStream::connect_with_timeout(socket_address, &None).await
    }

    /// One deadline covers socket creation and connection establishment.
    /// An expired budget at the first poll prevents both operations.
    pub async fn connect_with_timeout(
        socket_address: SocketAddr,
        timeout: &Option<IOTimeout>,
    ) -> io::Result<TcpStream> {
        // Socket creation can itself park on Linux. Both phases must
        // consume the same budget, including any delay between polls.
        let timeout = timeout
            .map(|wait| IODeadline::capture(wait, std::time::Instant::now()).remaining_io_timeout())
            .transpose()?;
        Ok(TcpStream::new(
            tcp_stream_connect(socket_address, &timeout).await?,
        ))
    }
}

impl AsyncRead for TcpStream {
    fn read_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<usize>> {
        tcp_stream_read(&mut self.inner, buf, timeout)
    }
}

impl AsyncWrite for TcpStream {
    /// Refuse expired waits before the synchronous write half-close. A
    /// [`WriteShutdownDeadlineElapsed`] error leaves the socket writable.
    async fn shutdown_write_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        if timeout.is_some_and(|wait| wait.remaining_duration().is_zero()) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                WriteShutdownDeadlineElapsed,
            ));
        }
        self.inner.shutdown(net::Shutdown::Write)
    }

    fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<usize>> {
        tcp_stream_write(&mut self.inner, buf, timeout)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use std::io::{Read, Write};
    use std::time::{Duration, Instant, SystemTime};

    #[cfg(windows)]
    #[test]
    fn windows_poll_rejects_invalid_socket() {
        use windows::Win32::Networking::WinSock::{
            POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, WSAENOTSOCK,
        };

        for flags in [POLLNVAL, POLLNVAL | POLLRDNORM] {
            let error = windows_read_ready(1, flags).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(WSAENOTSOCK.0));
        }
        for flags in [POLLERR, POLLHUP, POLLRDNORM] {
            assert!(windows_read_ready(1, flags).unwrap());
        }
        assert!(!windows_read_ready(0, Default::default()).unwrap());
    }

    #[test]
    fn expired_write_shutdown_leaves_tcp_writable() {
        let timeout = Duration::from_secs(5);
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer =
            net::TcpStream::connect_timeout(&listener.local_addr().unwrap(), timeout).unwrap();
        let mut socket = TcpStream::new(listener.accept().unwrap().0);
        peer.set_read_timeout(Some(timeout)).unwrap();
        socket.inner.set_write_timeout(Some(timeout)).unwrap();

        for expired in [
            IOTimeout::Duration(Duration::ZERO),
            IOTimeout::monotonic(Duration::ZERO),
            IOTimeout::at_time(SystemTime::UNIX_EPOCH),
        ] {
            let error = socket
                .shutdown_write_with_timeout(&Some(expired))
                .unwrap_result()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(
                error
                    .get_ref()
                    .unwrap()
                    .is::<WriteShutdownDeadlineElapsed>()
            );
            socket.inner.write_all(b"x").unwrap();
            let mut byte = [0];
            peer.read_exact(&mut byte).unwrap();
            assert_eq!(&byte, b"x");
        }
        socket
            .shutdown_write_with_timeout(&Some(IOTimeout::Duration(timeout)))
            .unwrap_result()
            .unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn idle_readable_and_peer_fin_are_observable_without_consuming_input() {
        let timeout = Duration::from_secs(5);
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer =
            net::TcpStream::connect_timeout(&listener.local_addr().unwrap(), timeout).unwrap();
        let mut socket = TcpStream::new(listener.accept().unwrap().0);
        peer.set_write_timeout(Some(timeout)).unwrap();
        socket.inner.set_read_timeout(Some(timeout)).unwrap();
        let wait_readable = |tcp: &TcpStream| {
            let start = Instant::now();
            while !tcp.is_read_ready().unwrap() {
                assert!(start.elapsed() < timeout);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        assert!(!socket.is_read_ready().unwrap());
        peer.write_all(b"a").unwrap();
        wait_readable(&socket);
        let mut byte = [0];
        socket.inner.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"a");
        assert!(!socket.is_read_ready().unwrap());
        peer.shutdown(net::Shutdown::Write).unwrap();
        wait_readable(&socket);
        assert_eq!(socket.inner.read(&mut byte).unwrap(), 0);
    }
}
