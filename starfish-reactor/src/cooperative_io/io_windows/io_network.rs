//! Windows network I/O via OVERLAPPED sockets.
//!
//! Implements async TCP (bind, accept, connect, read, write) and UDP (bind, send_to,
//! recv_from) operations using Windows overlapped socket APIs (AcceptEx, ConnectEx,
//! WSASend, WSARecv, etc.) for integration with the IOCP backend. The cross-platform
//! UDP API also accepts ECN parameters even though Windows currently reports no ECN
//! receive metadata and ignores outbound ECN markings in this backend.
//! Both Windows managers submit socket operations after the reactor parks
//! the owning task. It keeps the socket, payload, address buffers and OVERLAPPED
//! alive until completion delivery.

use crate::cooperative_io::io_deadlines::WaitDeadlines;
use std::io;
use std::mem;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::net::UdpSocket;
use std::os::windows::io::AsRawSocket;
use std::os::windows::io::RawSocket;
use std::ptr;

use socket2::Domain;
use socket2::Protocol;
use socket2::SockAddr;
use socket2::Socket;
use socket2::Type;
use windows::Win32::Foundation::BOOL;
use windows::Win32::Foundation::ERROR_IO_PENDING;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Networking::WinSock::AcceptEx;
use windows::Win32::Networking::WinSock::GetAcceptExSockaddrs;
use windows::Win32::Networking::WinSock::SIO_GET_EXTENSION_FUNCTION_POINTER;
use windows::Win32::Networking::WinSock::SO_UPDATE_ACCEPT_CONTEXT;
use windows::Win32::Networking::WinSock::SO_UPDATE_CONNECT_CONTEXT;
use windows::Win32::Networking::WinSock::SOCKADDR;
use windows::Win32::Networking::WinSock::SOCKADDR_STORAGE;
use windows::Win32::Networking::WinSock::SOCKET;
use windows::Win32::Networking::WinSock::SOL_SOCKET;
use windows::Win32::Networking::WinSock::WSABUF;
use windows::Win32::Networking::WinSock::WSAGetLastError;
use windows::Win32::Networking::WinSock::WSAID_CONNECTEX;
use windows::Win32::Networking::WinSock::WSAIoctl;
use windows::Win32::Networking::WinSock::WSARecv;
use windows::Win32::Networking::WinSock::WSARecvFrom;
use windows::Win32::Networking::WinSock::WSASend;
use windows::Win32::Networking::WinSock::WSASendTo;
use windows::Win32::Networking::WinSock::setsockopt;
use windows::Win32::System::IO::OVERLAPPED;
use windows::core::GUID;
use windows::core::PSTR;

use crate::cooperative_io::{
    io_manager::with_local_io_manager,
    io_operation_future::{Submission, SubmissionReceipt},
    io_timeout::IOTimeout,
    udp_socket::UdpEcnCodepoint,
};

use super::{completion_port_io_manager::CompletionPortIOManager, io_operation::submit_and_wait};

const ACCEPT_EX_SOCKET_BUFFER_SIZE: u32 = mem::size_of::<SOCKADDR_STORAGE>() as u32 + 16;

const ACCEPT_EX_BUFFER_SIZE: usize = ACCEPT_EX_SOCKET_BUFFER_SIZE as usize * 2;

// Winsock reports both synchronous success and WSA_IO_PENDING through
// the completion path. Only other errors release the task immediately.
fn socket_submitted(success: bool) -> io::Result<()> {
    if !success {
        // SAFETY: called immediately after the failing call on this thread.
        let error = unsafe { WSAGetLastError() };
        if error.0 != ERROR_IO_PENDING.0 as i32 {
            return Err(io::Error::from_raw_os_error(error.0));
        }
    }
    Ok(())
}

async fn socket_io(
    socket: SOCKET,
    deadlines: WaitDeadlines,
    issue: impl FnMut(*mut OVERLAPPED) -> io::Result<()>,
) -> io::Result<usize> {
    submit_and_wait(
        HANDLE(socket.0 as isize),
        OVERLAPPED::default(),
        deadlines,
        issue,
    )
    .await
}

/// Registers a Socket Handle with IOManager.
///
fn prepare_io_with_socket(socket: &SOCKET) -> Result<(), io::Error> {
    with_local_io_manager::<CompletionPortIOManager, _>(|io_manager| {
        io_manager.prepare_io(HANDLE(socket.0 as isize))
    })
    .unwrap_or(Ok(()))
}

fn prepare_io_with_raw_socket(raw_socket: &RawSocket) -> Result<(), io::Error> {
    with_local_io_manager::<CompletionPortIOManager, _>(|io_manager| {
        io_manager.prepare_io(HANDLE(*raw_socket as isize))
    })
    .unwrap_or(Ok(()))
}

fn create_socket(domain: Domain, socket_type: Type, protocol: Protocol) -> io::Result<Socket> {
    Socket::new(domain, socket_type, Some(protocol))
}

fn from_domain(domain: Domain) -> io::Result<Socket> {
    create_socket(domain, Type::STREAM, Protocol::TCP)
}

pub(crate) async fn tcp_stream_connect(
    socket_address: SocketAddr,
    timeout: &Option<IOTimeout>,
) -> io::Result<TcpStream> {
    let domain = SockAddr::from(socket_address).domain();

    let local_addr = if socket_address.is_ipv4() {
        SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0)
    } else {
        SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0)
    };

    let socket: Socket = from_domain(domain)?;

    socket.bind(&local_addr.into())?;

    let raw_socket = SOCKET(socket.as_raw_socket() as usize);

    // Get the connectionEx function.
    //
    let mut connect_ex_fn: Option<
        unsafe extern "system" fn(
            SOCKET,
            *const SOCKADDR,
            i32,
            *const std::ffi::c_void,
            u32,
            *mut u32,
            *mut OVERLAPPED,
        ) -> BOOL,
    > = None;

    let mut connectex_guid = WSAID_CONNECTEX;
    let mut bytes: u32 = 0;

    let status = unsafe {
        WSAIoctl(
            raw_socket,
            SIO_GET_EXTENSION_FUNCTION_POINTER,
            Some(&mut connectex_guid as *mut _ as *mut std::ffi::c_void),
            mem::size_of::<GUID>() as u32,
            Some(&mut connect_ex_fn as *mut _ as *mut std::ffi::c_void),
            mem::size_of::<usize>() as u32,
            &mut bytes,
            None,
            None,
        )
    };

    if status != 0 {
        return Err(io::Error::last_os_error());
    }

    let connect_ex = connect_ex_fn.unwrap();

    // Register connected socket with IOManager (associate handle with completion port).
    //
    prepare_io_with_socket(&raw_socket)?;

    // ConnectEx.
    //
    let sock_addr = socket2::SockAddr::from(socket_address);

    socket_io(raw_socket, WaitDeadlines::resolve(timeout), |overlapped| {
        // SAFETY: the parked task retains the socket, address and OVERLAPPED
        // through completion. ConnectEx sends no initial data.
        let result = unsafe {
            connect_ex(
                raw_socket,
                sock_addr.as_ptr().cast(),
                sock_addr.len(),
                ptr::null(),
                0,
                ptr::null_mut(),
                overlapped,
            )
        };
        socket_submitted(result.as_bool())
    })
    .await?;

    let result = unsafe { setsockopt(raw_socket, SOL_SOCKET, SO_UPDATE_CONNECT_CONTEXT, None) };
    if result != 0 {
        let error = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(error.0));
    }

    let tcp_stream = TcpStream::from(socket);

    Ok(tcp_stream)
}

pub(crate) async fn tcp_stream_read(
    tcp_stream: &mut TcpStream,
    buffer: &mut [u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    let socket = SOCKET(tcp_stream.as_raw_socket() as usize);
    let wsabuf = socket_buffer(buffer.as_mut_ptr(), buffer.len())?;
    let mut flags = 0;
    socket_io(socket, WaitDeadlines::resolve(timeout), |overlapped| {
        // SAFETY: Winsock captures the descriptor during submission. The
        // parked task retains flags and the exclusive buffer borrow.
        let result = unsafe {
            WSARecv(
                socket,
                &[wsabuf],
                None,
                ptr::addr_of_mut!(flags),
                Some(overlapped),
                None,
            )
        };
        socket_submitted(result == 0)
    })
    .await
}

pub(crate) async fn tcp_stream_write(
    tcp_stream: &mut TcpStream,
    buffer: &[u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    let socket = SOCKET(tcp_stream.as_raw_socket() as usize);
    let wsabuf = socket_buffer(buffer.as_ptr().cast_mut(), buffer.len())?;
    socket_io(socket, WaitDeadlines::resolve(timeout), |overlapped| {
        // SAFETY: Winsock captures the descriptor during submission and the
        // parked task retains the socket and payload borrow until completion.
        let result = unsafe { WSASend(socket, &[wsabuf], None, 0, Some(overlapped), None) };
        socket_submitted(result == 0)
    })
    .await
}

pub(crate) async fn tcp_listener_bind<A: ToSocketAddrs>(
    socket_address: A,
) -> io::Result<TcpListener> {
    let tcp_listener = TcpListener::bind(socket_address)?;

    // Register bound socket with IOManager (associate handle with completion port).
    //
    prepare_io_with_raw_socket(&tcp_listener.as_raw_socket())?;

    Ok(tcp_listener)
}

pub(crate) async fn tcp_listener_accept(
    tcp_listener: &mut TcpListener,
    timeout: &Option<IOTimeout>,
) -> io::Result<(TcpStream, SocketAddr)> {
    let raw_listen_socket = SOCKET(tcp_listener.as_raw_socket() as usize);

    // Infer address family from the listener's local address.
    //
    let domain = match tcp_listener.local_addr()? {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };

    // Create Accept socket matching the listener's address family.
    //
    let accept_socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    let raw_accept_socket = SOCKET(accept_socket.as_raw_socket() as usize);

    let mut accept_buffer = [0u8; ACCEPT_EX_BUFFER_SIZE];
    socket_io(
        raw_listen_socket,
        WaitDeadlines::resolve(timeout),
        |overlapped| {
            // SAFETY: the parked task retains both sockets and the storage for
            // two address records until AcceptEx completes.
            let result = unsafe {
                AcceptEx(
                    raw_listen_socket,
                    raw_accept_socket,
                    accept_buffer.as_mut_ptr().cast(),
                    0,
                    ACCEPT_EX_SOCKET_BUFFER_SIZE,
                    ACCEPT_EX_SOCKET_BUFFER_SIZE,
                    ptr::null_mut(),
                    overlapped,
                )
            };
            socket_submitted(result.as_bool())
        },
    )
    .await?;

    let listen_socket_bytes = raw_listen_socket.0.to_ne_bytes();

    let result = unsafe {
        setsockopt(
            raw_accept_socket,
            SOL_SOCKET,
            SO_UPDATE_ACCEPT_CONTEXT,
            Some(&listen_socket_bytes),
        )
    };

    if result != 0 {
        let error = unsafe { WSAGetLastError() };
        return Err(io::Error::from_raw_os_error(error.0));
    }

    let stream = TcpStream::from(accept_socket);
    #[cfg(all(test, not(loom)))]
    crate::cooperative_io::tcp_listener::tests::before_peer_address(&stream);

    // Register accepted socket with IOManager (associate handle with completion port).
    //
    prepare_io_with_socket(&raw_accept_socket)?;

    let peer = accepted_peer(&accept_buffer)?;
    Ok((stream, peer))
}

// Read the address captured by AcceptEx even if the peer has since reset.
fn accepted_peer(buffer: &[u8; ACCEPT_EX_BUFFER_SIZE]) -> io::Result<SocketAddr> {
    let mut local = ptr::null_mut();
    let mut remote = ptr::null_mut();
    let mut local_len = 0;
    let mut remote_len = 0;
    // SAFETY: The completed AcceptEx used this buffer and the same lengths.
    // Winsock returns pointers into the buffer, which stays live for the copy.
    unsafe {
        GetAcceptExSockaddrs(
            buffer.as_ptr().cast(),
            0,
            ACCEPT_EX_SOCKET_BUFFER_SIZE,
            ACCEPT_EX_SOCKET_BUFFER_SIZE,
            &mut local,
            &mut local_len,
            &mut remote,
            &mut remote_len,
        );
    }
    // SAFETY: The remote address is a Winsock sockaddr. Copy its bytes into
    // aligned storage after checking capacity, without dereferencing it as
    // an aligned Rust struct.
    let (_, address) = unsafe {
        SockAddr::try_init(|storage, len| {
            if remote.is_null() || remote_len <= 0 || remote_len > *len {
                return Err(io::ErrorKind::InvalidData.into());
            }
            ptr::copy_nonoverlapping(remote.cast::<u8>(), storage.cast(), remote_len as usize);
            *len = remote_len;
            Ok(())
        })
    }?;
    address
        .as_socket()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid TCP peer address"))
}

pub(crate) async fn udp_socket_bind<A: ToSocketAddrs>(socket_address: A) -> io::Result<UdpSocket> {
    let udp_socket = UdpSocket::bind(socket_address)?;

    // Registration and ECN setup happens in UdpSocket::new() via udp_socket_enable_ecn.

    Ok(udp_socket)
}

/// Register a UDP socket with the IOCP completion port and enable ECN
/// receive metadata (IP_ECN / IPV6_ECN).
pub(crate) fn udp_socket_enable_ecn(udp_socket: &UdpSocket) -> io::Result<()> {
    // Associate the socket handle with the reactor's IOCP completion port
    // so overlapped I/O completions are delivered.
    prepare_io_with_raw_socket(&udp_socket.as_raw_socket())?;

    let raw_socket = SOCKET(udp_socket.as_raw_socket() as usize);

    // Suppress WSAECONNRESET (10054) on UDP sockets. Windows reports ICMP
    // port-unreachable as a connection-reset error on subsequent send/recv,
    // which is incorrect for connectionless UDP.
    const SIO_UDP_CONNRESET: u32 = 0x9800000C;
    let disable: u32 = 0;
    let mut bytes_returned: u32 = 0;
    // SAFETY: raw_socket is a live UDP socket, disable/bytes_returned are
    // valid for the duration of the call.
    unsafe {
        let _ = WSAIoctl(
            raw_socket,
            SIO_UDP_CONNRESET,
            Some(&disable as *const u32 as *const std::ffi::c_void),
            std::mem::size_of::<u32>() as u32,
            None,
            0,
            &mut bytes_returned,
            None,
            None,
        );
    }

    // Enable ECN codepoint reception (Windows 10 1703+).
    // IP_ECN = 50, IPV6_ECN = 50
    const IP_ECN: i32 = 50;
    const IPV6_ECN: i32 = 50;
    let one: i32 = 1;

    // SAFETY: raw_socket is a live UDP socket and `one` is valid for the
    // duration of the setsockopt calls.
    unsafe {
        // IPv4 — ignore errors on dual-stack or unsupported builds.
        let _ = setsockopt(
            raw_socket,
            windows::Win32::Networking::WinSock::IPPROTO_IP.0,
            IP_ECN,
            Some(&one.to_ne_bytes()),
        );
        // IPv6
        let _ = setsockopt(
            raw_socket,
            windows::Win32::Networking::WinSock::IPPROTO_IPV6.0,
            IPV6_ECN,
            Some(&one.to_ne_bytes()),
        );
    }

    Ok(())
}

pub(crate) async fn udp_recv_from(
    udp_socket: &UdpSocket,
    buffer: &mut [u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<(usize, SocketAddr, Option<UdpEcnCodepoint>)> {
    let socket = SOCKET(udp_socket.as_raw_socket() as usize);
    let wsabuf = socket_buffer(buffer.as_mut_ptr(), buffer.len())?;
    let mut address = SOCKADDR_STORAGE::default();
    let mut len = mem::size_of::<SOCKADDR_STORAGE>() as i32;
    let mut flags = 0;
    let received = socket_io(socket, WaitDeadlines::resolve(timeout), |overlapped| {
        // SAFETY: the parked task retains the socket, exclusive payload
        // borrow and all three output fields until Winsock completes.
        let result = unsafe {
            WSARecvFrom(
                socket,
                &[wsabuf],
                None,
                ptr::addr_of_mut!(flags),
                Some(ptr::addr_of_mut!(address).cast()),
                Some(ptr::addr_of_mut!(len)),
                Some(overlapped),
                None,
            )
        };
        socket_submitted(result == 0)
    })
    .await?;

    // SAFETY: Winsock completed the receive into this storage and returned
    // the address length. The two sockaddr_storage types share the C layout.
    #[allow(clippy::missing_transmute_annotations)]
    let sock_addr = unsafe { SockAddr::new(mem::transmute(address), len) };

    let socket_addr = sock_addr.as_socket().ok_or(io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid socket address",
    ))?;

    Ok((received, socket_addr, None))
}

fn socket_buffer(data: *mut u8, len: usize) -> io::Result<WSABUF> {
    Ok(WSABUF {
        len: u32::try_from(len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket buffer exceeds WSABUF length",
            )
        })?,
        buf: PSTR(data),
    })
}

pub(crate) async fn udp_send_to(
    udp_socket: &UdpSocket,
    socket_address: SocketAddr,
    buffer: &[u8],
    submission: Submission,
    _ecn: Option<UdpEcnCodepoint>,
) -> io::Result<usize> {
    let (deadlines, receipt) = submission.into_parts();
    let socket = SOCKET(udp_socket.as_raw_socket() as usize);
    let destination = SockAddr::from(socket_address);
    let wsabuf = socket_buffer(buffer.as_ptr().cast_mut(), buffer.len())?;
    socket_io(socket, deadlines, |overlapped| {
        SubmissionReceipt::submit(receipt.as_ref(), || {
            // SAFETY: Winsock captures the descriptor during submission.
            // The parked task retains the destination and payload borrow.
            let result = unsafe {
                WSASendTo(
                    socket,
                    &[wsabuf],
                    None,
                    0,
                    Some(destination.as_ptr().cast()),
                    destination.len(),
                    Some(overlapped),
                    None,
                )
            };
            socket_submitted(result == 0)
        })
    })
    .await
}
