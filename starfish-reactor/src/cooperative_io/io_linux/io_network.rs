//! Linux network I/O via io_uring opcodes.
//!
//! Implements async TCP (bind, accept, connect, read, write) and UDP (bind, send_to,
//! recv_from) operations by submitting io_uring opcodes for non-blocking socket I/O,
//! including ECN-aware UDP send/receive metadata used by [`crate::cooperative_io::udp_socket`].

use std::io;
use std::marker::PhantomData;
use std::mem;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::pin::Pin;
use std::ptr;

use socket2::{Domain, Protocol, SockAddr};

use io_uring::{opcode, types};

use crate::cooperative_io::{io_timeout::IOTimeout, udp_socket::UdpEcnCodepoint};

use crate::cooperative_io::io_operation_future::{IOOperationFuture, Submission};

#[repr(C)]
struct ControlMessageBuffer {
    bytes: [u8; 64],
    _align: [libc::cmsghdr; 0],
}

impl ControlMessageBuffer {
    fn new() -> Self {
        Self {
            bytes: [0; 64],
            _align: [],
        }
    }

    fn as_mut_ptr(&mut self) -> *mut libc::c_void {
        self.bytes.as_mut_ptr().cast()
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }
}

struct AcceptAddress {
    storage: libc::sockaddr_storage,
    len: libc::socklen_t,
}

impl AcceptAddress {
    fn new() -> Self {
        Self {
            // SAFETY: Zero is a valid initial value for sockaddr_storage.
            storage: unsafe { mem::zeroed() },
            len: mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
        }
    }
}

/// Own the descriptor returned by a single-shot Socket or Accept,
/// including between completion and the next poll.
struct SocketWait<'a>(IOOperationFuture, PhantomData<&'a mut AcceptAddress>);

impl<'a> SocketWait<'a> {
    fn socket(domain: Domain, timeout: &Option<IOTimeout>) -> Self {
        let entry = opcode::Socket::new(
            domain.into(),
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            Protocol::TCP.into(),
        )
        .build();
        Self(IOOperationFuture::new(entry, timeout), PhantomData)
    }

    fn accept(
        listener: &'a TcpListener,
        address: &'a mut AcceptAddress,
        timeout: &Option<IOTimeout>,
    ) -> Self {
        let entry = opcode::Accept::new(
            types::Fd(listener.as_raw_fd()),
            ptr::addr_of_mut!(address.storage).cast(),
            &mut address.len,
        )
        .flags(libc::SOCK_CLOEXEC)
        .build();
        Self(IOOperationFuture::new(entry, timeout), PhantomData)
    }

    async fn into_stream(mut self) -> io::Result<TcpStream> {
        let fd = (&mut self.0).await?;
        // SAFETY: Both constructors request a fresh TCP descriptor. Poll
        // took the result, so Drop can no longer close it.
        Ok(unsafe { TcpStream::from_raw_fd(fd as _) })
    }
}

impl Drop for SocketWait<'_> {
    fn drop(&mut self) {
        if let Some(&Ok(fd)) = self.0.unconsumed_result() {
            // SAFETY: The kernel completed successfully but the task was
            // discarded before poll could transfer the descriptor.
            drop(unsafe { OwnedFd::from_raw_fd(fd as _) });
        }
    }
}

pub(crate) async fn tcp_stream_connect(
    socket_address: SocketAddr,
    timeout: &Option<IOTimeout>,
) -> io::Result<TcpStream> {
    let address = SockAddr::from(socket_address);
    let socket = SocketWait::socket(address.domain(), timeout);
    #[cfg(all(test, not(loom)))]
    let socket_deadline = socket.0.deadlines();
    let tcp_stream = socket.into_stream().await?;
    // The test hook advances only this task's budget after a successful
    // Socket CQE, so a slow socket creation cannot satisfy the regression.
    #[cfg(all(test, not(loom)))]
    let timeout = &tests::after_socket(&tcp_stream, socket_deadline, *timeout);
    let address = std::pin::pin!(address);

    let operation = IOOperationFuture::new(
        opcode::Connect::new(
            types::Fd(tcp_stream.as_raw_fd()),
            address.as_ptr() as *const _,
            address.len(),
        )
        .build(),
        timeout,
    );

    let _ = operation.await?;

    Ok(tcp_stream)
}

pub(crate) async fn tcp_stream_read(
    tcp_stream: &mut TcpStream,
    buf: &mut [u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    let operation = IOOperationFuture::new(
        opcode::Read::new(
            types::Fd(tcp_stream.as_raw_fd()),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
        .build(),
        timeout,
    );

    operation.await
}

pub(crate) async fn tcp_stream_write(
    tcp_stream: &mut TcpStream,
    buf: &[u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    let operation = IOOperationFuture::new(
        opcode::Write::new(
            types::Fd(tcp_stream.as_raw_fd()),
            buf.as_ptr(),
            buf.len() as u32,
        )
        .build(),
        timeout,
    );

    operation.await
}

pub(crate) async fn tcp_listener_bind<A: ToSocketAddrs>(
    socket_address: A,
) -> io::Result<TcpListener> {
    let tcp_listener = TcpListener::bind(socket_address)?;

    tcp_listener.set_nonblocking(true)?;

    Ok(tcp_listener)
}

pub(crate) async fn tcp_listener_accept(
    tcp_listener: &mut TcpListener,
    timeout: &Option<IOTimeout>,
) -> io::Result<(TcpStream, SocketAddr)> {
    // The parked task retains both output fields until the Accept CQE.
    // The peer may have reset the connection by the time we resume.
    let mut address = AcceptAddress::new();
    let stream = SocketWait::accept(tcp_listener, &mut address, timeout)
        .into_stream()
        .await?;
    #[cfg(all(test, not(loom)))]
    crate::cooperative_io::tcp_listener::tests::before_peer_address(&stream);
    let peer = sockaddr_storage_to_socket_addr(&address.storage)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid TCP peer address"))?;
    Ok((stream, peer))
}

pub(crate) async fn udp_socket_bind<A: ToSocketAddrs>(socket_address: A) -> io::Result<UdpSocket> {
    let udp_socket = UdpSocket::bind(socket_address)?;

    Ok(udp_socket)
}

fn ignore_unsupported_sockopt_error(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code)
            if code == libc::ENOPROTOOPT
                || code == libc::EINVAL
                || code == libc::EOPNOTSUPP
                || code == libc::ENOTSUP =>
        {
            Ok(())
        }
        _ => Err(err),
    }
}

pub(crate) fn udp_socket_enable_ecn(udp_socket: &UdpSocket) -> io::Result<()> {
    let one: libc::c_int = 1;
    let fd = udp_socket.as_raw_fd();

    // SAFETY: `fd` is a live UDP socket and the `one` pointers are valid for
    // the duration of the `setsockopt` calls.
    unsafe {
        ignore_unsupported_sockopt_error(libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_RECVTOS,
            (&one as *const libc::c_int).cast(),
            mem::size_of_val(&one) as libc::socklen_t,
        ))?;
        ignore_unsupported_sockopt_error(libc::setsockopt(
            fd,
            libc::IPPROTO_IPV6,
            libc::IPV6_RECVTCLASS,
            (&one as *const libc::c_int).cast(),
            mem::size_of_val(&one) as libc::socklen_t,
        ))?;
    }

    Ok(())
}

fn parse_ecn_from_msghdr(msghdr: &mut libc::msghdr) -> Option<UdpEcnCodepoint> {
    // SAFETY: `msghdr` comes from `recvmsg`, so its control buffer pointers are
    // initialized by the kernel for the lifetime of this walk.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(msghdr);
        while !cmsg.is_null() {
            match ((*cmsg).cmsg_level, (*cmsg).cmsg_type) {
                (libc::IPPROTO_IP, libc::IP_TOS) => {
                    // The Linux kernel delivers IP_TOS as a single byte
                    // (ip_cmsg_recv_tos calls put_cmsg with len=1).
                    if (*cmsg).cmsg_len < libc::CMSG_LEN(mem::size_of::<u8>() as _) as _ {
                        return None;
                    }
                    let tos = *(libc::CMSG_DATA(cmsg) as *const u8);
                    return UdpEcnCodepoint::from_bits(tos);
                }
                (libc::IPPROTO_IPV6, libc::IPV6_TCLASS) => {
                    if (*cmsg).cmsg_len < libc::CMSG_LEN(mem::size_of::<libc::c_int>() as _) as _ {
                        return None;
                    }
                    let tclass = *(libc::CMSG_DATA(cmsg) as *const libc::c_int) as u8;
                    return UdpEcnCodepoint::from_bits(tclass);
                }
                _ => {
                    cmsg = libc::CMSG_NXTHDR(msghdr, cmsg);
                }
            }
        }
    }

    None
}

fn populate_send_ecn_msghdr(
    msghdr: &mut libc::msghdr,
    control: &mut ControlMessageBuffer,
    destination_address: SocketAddr,
    ecn: Option<UdpEcnCodepoint>,
) {
    msghdr.msg_control = ptr::null_mut();
    msghdr.msg_controllen = 0;

    let Some(ecn) = ecn else {
        return;
    };

    // SAFETY: `control` is aligned for `cmsghdr`, large enough for a single
    // `c_int` payload, and remains alive while the msghdr references it.
    unsafe {
        msghdr.msg_control = control.as_mut_ptr();
        msghdr.msg_controllen = control.len();

        let cmsg = libc::CMSG_FIRSTHDR(msghdr);
        if cmsg.is_null() {
            msghdr.msg_control = ptr::null_mut();
            msghdr.msg_controllen = 0;
            return;
        }

        (*cmsg).cmsg_level = if destination_address.is_ipv4() {
            libc::IPPROTO_IP
        } else {
            libc::IPPROTO_IPV6
        };
        (*cmsg).cmsg_type = if destination_address.is_ipv4() {
            libc::IP_TOS
        } else {
            libc::IPV6_TCLASS
        };
        (*cmsg).cmsg_len = libc::CMSG_LEN(mem::size_of::<libc::c_int>() as _) as _;
        *(libc::CMSG_DATA(cmsg) as *mut libc::c_int) = ecn.bits() as libc::c_int;
        msghdr.msg_controllen = libc::CMSG_SPACE(mem::size_of::<libc::c_int>() as _) as _;
    }
}

fn sockaddr_storage_to_socket_addr(storage: &libc::sockaddr_storage) -> Option<SocketAddr> {
    // Create a SockAddr from the sockaddr_storage.
    // First determine the length based on the address family.
    //
    let len = match storage.ss_family as libc::c_int {
        libc::AF_INET => std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        libc::AF_INET6 => std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        libc::AF_UNIX => {
            // For Unix sockets, we need to determine the actual path length
            // This is a simplification - in practice you might need to calculate this differently.
            //
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t
        }
        // Unsupported address family.
        //
        _ => return None,
    };

    // Use socket2's SockAddr::new constructor which takes the sockaddr_storage directly.
    //
    // SAFETY: `storage` comes from the OS and `len` matches the active family.
    let sock_addr = unsafe { SockAddr::new(*storage, len) };

    // Convert to std::net::SocketAddr.
    //
    sock_addr.as_socket()
}

pub(crate) async fn udp_recv_from(
    udp_socket: &UdpSocket,
    buf: &mut [u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<(usize, SocketAddr, Option<UdpEcnCodepoint>)> {
    // Create a buffer to store the sender's address.
    // sockaddr_storage is large enough to hold any address type.
    //
    struct UdpRecvFromToken<'a> {
        addr_storage: libc::sockaddr_storage,
        control: ControlMessageBuffer,
        iov: libc::iovec,
        msghdr: libc::msghdr,
        buf: &'a mut [u8],
    }

    let addr_len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;

    let mut token: UdpRecvFromToken = UdpRecvFromToken {
        // SAFETY: sockaddr_storage is a C struct where all-zero bytes is a valid representation.
        addr_storage: unsafe { mem::zeroed() },
        control: ControlMessageBuffer::new(),
        iov: libc::iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        },
        buf,
        // SAFETY: msghdr is a C struct where all-zero bytes is a valid representation.
        msghdr: unsafe { mem::zeroed() },
    };
    token.iov = libc::iovec {
        iov_base: token.buf.as_mut_ptr().cast(),
        iov_len: token.buf.len(),
    };

    // Initialize msghdr with pointers to token's fields.
    // This creates a self-referential structure, so token must not move after this.
    //
    token.msghdr = libc::msghdr {
        msg_name: &mut token.addr_storage as *mut _ as *mut libc::c_void,
        msg_namelen: addr_len,
        msg_iov: &mut token.iov,
        msg_iovlen: 1,
        msg_control: token.control.as_mut_ptr(),
        msg_controllen: token.control.len(),
        msg_flags: 0,
    };

    // SAFETY: `token` is a stack local that won't be moved before the await completes.
    // Pin documents that token is self-referential (msghdr points to addr_storage/bufs).
    //
    let mut token_pinned: Pin<&mut UdpRecvFromToken> = unsafe { Pin::new_unchecked(&mut token) };

    let operation = IOOperationFuture::new(
        opcode::RecvMsg::new(types::Fd(udp_socket.as_raw_fd()), &mut token_pinned.msghdr).build(),
        timeout,
    );

    // Await the completion of the I/O operation.
    //
    let bytes_received = operation.await?;

    let sock_addr = sockaddr_storage_to_socket_addr(&token_pinned.addr_storage).ok_or(
        io::Error::new(io::ErrorKind::InvalidData, "Invalid socket address"),
    )?;
    let ecn = parse_ecn_from_msghdr(&mut token_pinned.msghdr);

    Ok((bytes_received, sock_addr, ecn))
}

pub(crate) async fn udp_send_to(
    udp_socket: &UdpSocket,
    destination_address: SocketAddr,
    buf: &mut [u8],
    submission: Submission,
    ecn: Option<UdpEcnCodepoint>,
) -> io::Result<usize> {
    struct UdpSendToToken<'a> {
        destination_addr: SockAddr,
        control: ControlMessageBuffer,
        iov: libc::iovec,
        msghdr: libc::msghdr,
        buf: &'a mut [u8],
    }

    let mut token: UdpSendToToken = UdpSendToToken {
        destination_addr: SockAddr::from(destination_address),
        control: ControlMessageBuffer::new(),
        iov: libc::iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        },
        buf,
        // SAFETY: msghdr is a C struct where all-zero bytes is a valid representation.
        msghdr: unsafe { mem::zeroed() },
    };
    token.iov = libc::iovec {
        iov_base: token.buf.as_mut_ptr().cast(),
        iov_len: token.buf.len(),
    };

    // Initialize msghdr with pointers to token's fields.
    // This creates a self-referential structure, so token must not move after this.
    //
    token.msghdr = libc::msghdr {
        msg_name: token.destination_addr.as_ptr() as *mut _,
        msg_namelen: token.destination_addr.len(),
        msg_iov: &mut token.iov,
        msg_iovlen: 1,
        msg_control: ptr::null_mut(),
        msg_controllen: 0,
        msg_flags: 0,
    };
    populate_send_ecn_msghdr(
        &mut token.msghdr,
        &mut token.control,
        destination_address,
        ecn,
    );

    // SAFETY: `token` is a stack local that won't be moved before the await completes.
    // Pin documents that token is self-referential (msghdr points to destination_addr/bufs).
    //
    let token_pinned: Pin<&mut UdpSendToToken> = unsafe { Pin::new_unchecked(&mut token) };

    IOOperationFuture::with_submission(
        opcode::SendMsg::new(types::Fd(udp_socket.as_raw_fd()), &token_pinned.msghdr).build(),
        submission,
    )
    .await
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::super::uring_io_manager::UringIOManager;
    use super::*;
    use crate::cooperative_io::io_deadlines::WaitDeadlines;
    use crate::cooperative_io::io_manager::{IOManager, WaitResult, terminal_io_deadline};
    use crate::cooperative_io::tcp_stream;
    use crate::reactor::Reactor;
    use crate::reactor::test_support::test_future_runtime;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        static EXPIRE_AFTER_SOCKET: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn after_socket(
        socket: &TcpStream,
        socket_deadline: WaitDeadlines,
        timeout: Option<IOTimeout>,
    ) -> Option<IOTimeout> {
        if !EXPIRE_AFTER_SOCKET.take() {
            return timeout;
        }
        assert_eq!(socket.local_addr().unwrap().port(), 0);
        let Some(IOTimeout::Monotonic {
            started_at,
            duration,
        }) = timeout
        else {
            panic!("Connect must inherit a running deadline");
        };
        assert_eq!(socket_deadline.monotonic, started_at.checked_add(duration));
        assert_eq!(socket_deadline.absolute, None);
        // Exhaust the inherited budget at the Socket CQE without moving
        // its origin back past the earliest representable instant.
        Some(IOTimeout::Monotonic {
            started_at,
            duration: started_at.elapsed(),
        })
    }

    #[test]
    fn terminal_drain_releases_undelivered_socket_and_accept_results() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut address = AcceptAddress::new();
        for operation in [
            SocketWait::socket(Domain::IPV4, &None),
            SocketWait::accept(&listener, &mut address, &None),
        ] {
            // The stub runtime stands in for the task that normally owns
            // this pinned wait. The manager must drop first on test failure.
            let mut wait = Box::new(operation);
            wait.0.park(test_future_runtime(Default::default()));
            let mut manager = UringIOManager::try_new(8).unwrap();
            manager
                .register_io_wait(ptr::from_mut(&mut wait.0))
                .unwrap();
            let deadline = terminal_io_deadline();
            while manager.wait_for_io(Some(Duration::from_secs(1))) != WaitResult::IoCompleted {
                assert!(std::time::Instant::now() < deadline);
            }
            // Reap without calling completed_io or polling the task again.
            let owners = manager.drain_terminated_io(deadline);
            assert_eq!(owners.len(), 1);
            let &Ok(fd) = wait.0.unconsumed_result().unwrap() else {
                panic!("expected a successful socket completion")
            };
            // SAFETY: The parked SocketWait owns this live descriptor.
            // F_GETFD only reads its descriptor flags and takes no argument.
            let flags = unsafe { libc::fcntl(fd as libc::c_int, libc::F_GETFD) };
            assert_ne!(flags, -1, "{}", io::Error::last_os_error());
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
            // Compare the socket identity, since another parallel test
            // may reuse the descriptor number immediately after drop.
            let path = format!("/proc/self/fd/{fd}");
            let link = std::fs::read_link(&path).unwrap();
            drop(owners);
            drop(wait);
            assert_ne!(std::fs::read_link(path).ok(), Some(link));
            assert!(!manager.has_active_io());
        }
    }

    #[test]
    fn delivered_socket_and_accept_results_belong_to_the_streams() {
        let mut listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let socket = SocketWait::socket(Domain::IPV4, &None)
                .into_stream()
                .await
                .unwrap();
            let (accepted, address) = tcp_listener_accept(&mut listener, &None).await.unwrap();
            // Both waits have dropped. The streams must still own live descriptors.
            assert_eq!(socket.local_addr().unwrap().port(), 0);
            assert_eq!(address, peer.local_addr().unwrap());
            assert_eq!(accepted.peer_addr().unwrap(), address);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn successful_socket_creation_consumes_the_connect_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let budget = IOTimeout::Duration(Duration::from_secs(60));
            EXPIRE_AFTER_SOCKET.set(true);
            let result = tcp_stream::TcpStream::connect_with_timeout(addr, &Some(budget)).await;
            assert!(!EXPIRE_AFTER_SOCKET.take(), "Socket did not complete");
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
        });
        reactor.run();
        task.unwrap_result();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
