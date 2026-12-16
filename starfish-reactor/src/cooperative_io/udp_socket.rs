//! Cooperative async UDP socket.
//!
//! Provides `UdpSocket` for asynchronous `send_to` and `recv_from` operations
//! within the reactor's cooperative scheduler, including optional ECN send and
//! receive metadata and portable oversized-datagram error classification for
//! transports like QUIC. [`UdpSocket::send_to_with_submission`] records when
//! the backend commits a datagram, even if its completion future is dropped.
//! [`UdpSocket::send_to_with_submission_until_capped`] checks the caller's
//! deadline and a monotonic cutoff at commitment. Both limits also govern
//! completion cancellation without changing an existing submission receipt.
//! [`UdpSocket::ensure_recv_buffer_size`] lets a transport request more kernel
//! receive capacity before sharing a socket. Linux probes the capped grant
//! before attempting to resize an existing queue.

use std::{
    io,
    net::{self, SocketAddr},
    sync::{Arc, OnceLock},
    time::Instant,
};

use super::{
    io_deadlines::WaitDeadlines,
    io_network::{udp_recv_from, udp_send_to, udp_socket_bind, udp_socket_enable_ecn},
    io_operation_future::{Submission, SubmissionReceipt},
    io_timeout::{IODeadline, IOTimeout},
};

/// Returns whether the kernel reported cancellation of the I/O operation itself.
/// A deadline without this completion leaves a submitted UDP send uncertain.
pub fn is_io_cancelled_by_kernel(error: &io::Error) -> bool {
    #[cfg(windows)]
    let cancelled = windows::Win32::Foundation::ERROR_OPERATION_ABORTED.0 as i32;
    #[cfg(unix)]
    let cancelled = libc::ECANCELED;

    error.kind() == io::ErrorKind::TimedOut
        && error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<io::Error>())
            .and_then(io::Error::raw_os_error)
            == Some(cancelled)
}

/// Returns whether `error` reports that a UDP datagram exceeded the local
/// socket or network-stack send limit.
///
/// Transports that perform path-MTU discovery can treat this as negative probe
/// feedback instead of failing the connection. Unix targets match `EMSGSIZE`;
/// Windows matches `WSAEMSGSIZE`. Other targets conservatively return `false`
/// until their native error is classified.
pub fn is_udp_datagram_too_large(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::EMSGSIZE)
    }

    #[cfg(windows)]
    {
        use windows::Win32::Networking::WinSock::WSAEMSGSIZE;

        error.raw_os_error() == Some(WSAEMSGSIZE.0)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpEcnCodepoint {
    Ect0,
    Ect1,
    Ce,
}

impl UdpEcnCodepoint {
    pub fn from_bits(bits: u8) -> Option<Self> {
        match bits & 0b11 {
            0b10 => Some(Self::Ect0),
            0b01 => Some(Self::Ect1),
            0b11 => Some(Self::Ce),
            _ => None,
        }
    }

    pub fn bits(self) -> u8 {
        match self {
            Self::Ect0 => 0b10,
            Self::Ect1 => 0b01,
            Self::Ce => 0b11,
        }
    }
}

pub struct UdpSocket {
    inner: net::UdpSocket,
}

impl UdpSocket {
    pub fn new(inner: net::UdpSocket) -> UdpSocket {
        let _ = udp_socket_enable_ecn(&inner);
        UdpSocket { inner }
    }
    pub async fn bind(socket_address: SocketAddr) -> io::Result<UdpSocket> {
        Ok(UdpSocket::new(udp_socket_bind(socket_address).await?))
    }

    /// Create a duplicate handle to the same underlying socket.
    ///
    /// The clone shares the same local address and port. Both handles
    /// can send independently, but only one should call `recv_from` at a time.
    pub fn try_clone(&self) -> io::Result<UdpSocket> {
        Ok(UdpSocket::new(self.inner.try_clone()?))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// Request `minimum` bytes of `SO_RCVBUF` if the OS reports less.
    /// Pass zero to query the current value without setting it.
    ///
    /// Returns the OS readback in bytes, which may be below the request.
    /// Linux caps ordinary requests at `net.core.rmem_max` and doubles the
    /// result for accounting. A preconfigured socket can exceed that cap.
    /// On Linux we first try the request on an unbound socket of the same
    /// address family and skip the update if it would not grow the queue.
    /// This needs one temporary file descriptor. Descriptor exhaustion or
    /// a sandbox that denies socket creation can make the probe fail. In
    /// that case the error is returned without modifying this socket.
    ///
    /// Configure once before cloning. All handles share the option, and the
    /// check, set and readback are separate calls. Concurrent changes to the
    /// socket or system limits can still reduce the final value.
    pub fn ensure_recv_buffer_size(&self, minimum: usize) -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        let probe = |size| {
            let socket = socket2::Socket::new(
                socket2::Domain::for_address(self.local_addr()?),
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            socket.set_recv_buffer_size(size)?;
            socket.recv_buffer_size()
        };
        #[cfg(not(target_os = "linux"))]
        let probe = Ok;
        let socket = socket2::SockRef::from(&self.inner);
        Self::request_recv_buffer_size(
            minimum,
            || socket.recv_buffer_size(),
            probe,
            |size| socket.set_recv_buffer_size(size),
        )
    }

    fn request_recv_buffer_size(
        minimum: usize,
        mut read: impl FnMut() -> io::Result<usize>,
        probe: impl FnOnce(usize) -> io::Result<usize>,
        set: impl FnOnce(usize) -> io::Result<()>,
    ) -> io::Result<usize> {
        if minimum > i32::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP receive buffer size exceeds the socket option range",
            ));
        }
        let current = read()?;
        if current >= minimum || probe(minimum)? <= current {
            return Ok(current);
        }
        set(minimum)?;
        read()
    }

    pub async fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let (len, addr, _) = self.recv_from_with_timeout_and_ecn(buf, &None).await?;
        Ok((len, addr))
    }

    pub async fn recv_from_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<(usize, SocketAddr)> {
        let (len, addr, _) = self.recv_from_with_timeout_and_ecn(buf, timeout).await?;
        Ok((len, addr))
    }

    pub async fn recv_from_with_ecn(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<UdpEcnCodepoint>)> {
        self.recv_from_with_timeout_and_ecn(buf, &None).await
    }

    pub async fn recv_from_with_timeout_and_ecn(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<(usize, SocketAddr, Option<UdpEcnCodepoint>)> {
        udp_recv_from(&self.inner, buf, timeout).await
    }

    pub async fn send_to(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        self.send_to_with_timeout_and_ecn(destination_address, buf, &None, None)
            .await
    }

    pub async fn send_to_with_timeout(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        self.send_to_with_timeout_and_ecn(destination_address, buf, timeout, None)
            .await
    }

    pub async fn send_to_with_ecn(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
        ecn: Option<UdpEcnCodepoint>,
    ) -> io::Result<usize> {
        self.send_to_with_timeout_and_ecn(destination_address, buf, &None, ecn)
            .await
    }

    pub async fn send_to_with_timeout_and_ecn(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
        ecn: Option<UdpEcnCodepoint>,
    ) -> io::Result<usize> {
        udp_send_to(
            &self.inner,
            destination_address,
            buf,
            Submission::Untracked(WaitDeadlines::resolve(timeout)),
            ecn,
        )
        .await
    }

    /// Send with a receipt that remains observable if the future is dropped.
    /// Supply an empty, caller-owned slot dedicated to this datagram. Only the
    /// backend writes it: after a successful kqueue sendmsg, staging an io_uring
    /// entry, or Winsock accepting an overlapped send. The recorded instant
    /// is sampled immediately before issuing the operation. A set slot means that
    /// delivery is possible; a definitive send error can still rule it out.
    /// If the timeout elapses before commitment, the receipt stays empty.
    pub async fn send_to_with_submission(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
        ecn: Option<UdpEcnCodepoint>,
        submission: Arc<OnceLock<Instant>>,
    ) -> io::Result<usize> {
        let deadline = timeout.map(|timeout| IODeadline::capture(timeout, Instant::now()));
        self.send_to_with_submission_until(destination_address, buf, deadline, ecn, submission)
            .await
    }

    /// Send with the receipt semantics of [`Self::send_to_with_submission`] and
    /// a deadline captured by the caller. Backend commitment and the completion
    /// timer both consume the original operation budget on its original clock.
    pub async fn send_to_with_submission_until(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
        deadline: Option<IODeadline>,
        ecn: Option<UdpEcnCodepoint>,
        submission: Arc<OnceLock<Instant>>,
    ) -> io::Result<usize> {
        self.send_to_with_submission_until_capped(
            destination_address,
            buf,
            deadline,
            None,
            ecn,
            submission,
        )
        .await
    }

    /// As [`Self::send_to_with_submission_until`], with an additional monotonic
    /// cutoff. Both clocks are checked immediately before commitment. Either
    /// deadline can request cancellation while the backend owns the datagram.
    pub async fn send_to_with_submission_until_capped(
        &mut self,
        destination_address: SocketAddr,
        buf: &mut [u8],
        deadline: Option<IODeadline>,
        cutoff: Option<Instant>,
        ecn: Option<UdpEcnCodepoint>,
        submission: Arc<OnceLock<Instant>>,
    ) -> io::Result<usize> {
        if submission.get().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP submission slot already used",
            ));
        }
        let deadlines = WaitDeadlines::for_datagram(deadline, cutoff)?;
        let receipt = SubmissionReceipt::new(submission, deadlines);
        udp_send_to(
            &self.inner,
            destination_address,
            buf,
            Submission::Tracked(receipt),
            ecn,
        )
        .await
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn tracked_send_completion_keeps_the_submission_clock_and_origin() {
        use crate::cooperative_io::io_operation_future::IOOperationFuture;
        use std::time::{Duration, SystemTime};

        let budget = Duration::from_secs(60);
        for deadline in [
            IODeadline::capture(IOTimeout::Duration(budget), Instant::now()),
            IODeadline::Absolute(SystemTime::now() + budget),
        ] {
            let slot = Arc::new(OnceLock::new());
            let timeout = deadline.remaining_io_timeout().unwrap();
            let deadlines = WaitDeadlines::for_datagram(Some(deadline), None).unwrap();
            let receipt = SubmissionReceipt::new(slot.clone(), deadlines);
            let operation = IOOperationFuture::new_for_test(&Some(timeout));
            assert_eq!(operation.deadlines(), deadlines);
            assert!(slot.get().is_none());
            SubmissionReceipt::submit(Some(&receipt), || Ok(())).unwrap();
            assert!(slot.get().is_some());
        }
    }

    #[test]
    fn udp_ecn_codepoint_round_trips_known_bits() {
        for codepoint in [
            UdpEcnCodepoint::Ect0,
            UdpEcnCodepoint::Ect1,
            UdpEcnCodepoint::Ce,
        ] {
            assert_eq!(
                UdpEcnCodepoint::from_bits(codepoint.bits()),
                Some(codepoint)
            );
        }
    }

    #[test]
    fn udp_ecn_codepoint_masks_unrelated_bits_and_rejects_non_ecn() {
        assert_eq!(
            UdpEcnCodepoint::from_bits(0b10),
            Some(UdpEcnCodepoint::Ect0)
        );
        assert_eq!(
            UdpEcnCodepoint::from_bits(0b1010),
            Some(UdpEcnCodepoint::Ect0)
        );
        assert_eq!(
            UdpEcnCodepoint::from_bits(0b0101),
            Some(UdpEcnCodepoint::Ect1)
        );
        assert_eq!(
            UdpEcnCodepoint::from_bits(0b1111),
            Some(UdpEcnCodepoint::Ce)
        );
        assert_eq!(UdpEcnCodepoint::from_bits(0b00), None);
        assert_eq!(UdpEcnCodepoint::from_bits(0b1100), None);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn identifies_udp_datagram_too_large_errors() {
        #[cfg(unix)]
        let raw_error = libc::EMSGSIZE;
        #[cfg(windows)]
        let raw_error = windows::Win32::Networking::WinSock::WSAEMSGSIZE.0;

        assert!(is_udp_datagram_too_large(&io::Error::from_raw_os_error(
            raw_error
        )));
    }

    #[test]
    fn rejects_non_datagram_size_errors() {
        #[cfg(unix)]
        let wrong_raw_error = libc::EINVAL;
        #[cfg(windows)]
        let wrong_raw_error = windows::Win32::Networking::WinSock::WSAEINVAL.0;
        #[cfg(not(any(unix, windows)))]
        let wrong_raw_error = 1;

        assert!(!is_udp_datagram_too_large(&io::Error::from_raw_os_error(
            wrong_raw_error
        )));
    }

    #[test]
    fn receive_buffer_reports_os_capacity_and_preserves_larger_queues() {
        let sock = UdpSocket::new(net::UdpSocket::bind("127.0.0.1:0").unwrap());
        let actual = socket2::SockRef::from(&sock.inner);
        let before = actual.recv_buffer_size().unwrap();
        assert_eq!(sock.ensure_recv_buffer_size(0).unwrap(), before);
        assert_eq!(sock.ensure_recv_buffer_size(before / 2).unwrap(), before);
        assert_eq!(actual.recv_buffer_size().unwrap(), before);
        assert_eq!(
            sock.ensure_recv_buffer_size(i32::MAX as usize + 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(actual.recv_buffer_size().unwrap(), before);
    }

    #[test]
    fn receive_buffer_skips_capped_or_failed_probe_before_setting() {
        let current = 64 * 1024;
        let target = 2 * current;
        let read = || Ok(current);
        let no_set = |_| -> io::Result<()> { panic!("unexpected resize") };
        for grant in [current - 1, current] {
            let result = UdpSocket::request_recv_buffer_size(target, read, |_| Ok(grant), no_set);
            assert_eq!(result.unwrap(), current);
        }
        let error = UdpSocket::request_recv_buffer_size(
            target,
            read,
            |_| Err(io::ErrorKind::PermissionDenied.into()),
            no_set,
        );
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            UdpSocket::request_recv_buffer_size(
                current,
                read,
                |_| panic!("unexpected probe"),
                no_set
            )
            .unwrap(),
            current
        );
    }

    #[test]
    fn receive_buffer_growth_sets_requested_size_and_returns_live_readback() {
        let current = 64 * 1024;
        let target = 2 * current;
        let probe_grant = current + 1;
        let readback = current + 2;
        // The live grant can differ from both the probe and the request.
        let live = std::cell::Cell::new(current);
        let result = UdpSocket::request_recv_buffer_size(
            target,
            || Ok(live.get()),
            |size| {
                assert_eq!(size, target);
                assert_eq!(live.get(), current);
                Ok(probe_grant)
            },
            |size| {
                assert_eq!(size, target);
                live.set(readback);
                Ok(())
            },
        );
        assert_eq!(live.get(), readback);
        assert_eq!(result.unwrap(), readback);
    }

    #[test]
    fn receive_buffer_growth_matches_native_socket_and_is_shared() {
        let bind = || net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let reference = bind();
        let native = socket2::SockRef::from(&reference);
        let sock = UdpSocket::new(bind());
        let target = 256 * 1024;
        let before = native.recv_buffer_size().unwrap();
        if before < target
            && let Err(error) = native.set_recv_buffer_size(target)
        {
            assert_eq!(
                sock.ensure_recv_buffer_size(target).unwrap_err().kind(),
                error.kind()
            );
            return;
        }
        let granted = native.recv_buffer_size().unwrap();
        #[cfg(target_os = "linux")]
        let granted = granted.max(before);
        assert_eq!(sock.ensure_recv_buffer_size(target).unwrap(), granted);
        let clone = sock.try_clone().unwrap();
        assert_eq!(clone.ensure_recv_buffer_size(0).unwrap(), granted);
    }

    #[test]
    fn try_clone_shares_local_addr() {
        let std_sock = net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let local_addr = std_sock.local_addr().unwrap();
        let sock = UdpSocket::new(std_sock);

        let cloned = sock.try_clone().unwrap();
        assert_eq!(cloned.inner.local_addr().unwrap(), local_addr);
    }
}
