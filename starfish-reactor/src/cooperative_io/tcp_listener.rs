//! Cooperative async TCP listener.
//!
//! Both accept methods return `(TcpStream, SocketAddr)`. The operating system
//! captures the peer's IP address and port when it accepts the connection.

use std::{
    io,
    net::{self, ToSocketAddrs},
};

use super::{
    io_network::{tcp_listener_accept, tcp_listener_bind},
    io_timeout::IOTimeout,
    tcp_stream::TcpStream,
};

pub struct TcpListener {
    inner: net::TcpListener,
}

impl TcpListener {
    pub async fn bind<A: ToSocketAddrs>(socket_address: A) -> io::Result<TcpListener> {
        Ok(TcpListener {
            inner: tcp_listener_bind(socket_address).await?,
        })
    }

    /// Returns the local socket address, including the port assigned by the OS.
    pub fn local_addr(&self) -> io::Result<net::SocketAddr> {
        self.inner.local_addr()
    }

    /// Accept a connection and return the stream and the peer's IP address and port.
    pub async fn accept(&mut self) -> io::Result<(TcpStream, net::SocketAddr)> {
        self.accept_with_timeout(&None).await
    }

    /// Like [`Self::accept`], with a timeout for the accept operation.
    pub async fn accept_with_timeout(
        &mut self,
        timeout: &Option<IOTimeout>,
    ) -> io::Result<(TcpStream, net::SocketAddr)> {
        let (stream, peer) = tcp_listener_accept(&mut self.inner, timeout).await?;
        Ok((TcpStream::new(stream), peer))
    }
}

#[cfg(all(test, not(loom), any(target_os = "linux", windows)))]
pub(super) mod tests {
    use super::*;
    use crate::reactor::Reactor;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        static RESET_PEER: Cell<Option<socket2::Socket>> = const { Cell::new(None) };
    }

    // The backend has a live stream but has yet to decode the accept buffer.
    // A zero-linger close only initiates the reset. Wait for the server to
    // observe it before letting address delivery proceed.
    pub(in crate::cooperative_io) fn before_peer_address(stream: &net::TcpStream) {
        let Some(peer) = RESET_PEER.take() else {
            return;
        };
        drop(peer);
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let error = stream.peek(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }

    #[test]
    fn accept_delivers_the_address_after_the_server_observes_reset() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let budget = Duration::from_secs(5);
            let peer =
                net::TcpStream::connect_timeout(&listener.local_addr().unwrap(), budget).unwrap();
            let expected = peer.local_addr().unwrap();
            let peer = socket2::Socket::from(peer);
            peer.set_linger(Some(Duration::ZERO)).unwrap();
            RESET_PEER.set(Some(peer));

            let (_stream, address) = listener
                .accept_with_timeout(&Some(IOTimeout::Duration(budget)))
                .await
                .unwrap();
            assert!(
                RESET_PEER.take().is_none(),
                "backend did not observe the reset"
            );
            assert_eq!(address, expected);
        });
        reactor.run();
        task.unwrap_result();
    }
}
