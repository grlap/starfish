//! Async I/O abstractions and platform-specific backends.
//!
//! Re-exports cross-platform traits (`AsyncRead`, `AsyncWrite`, `IOManager`) and
//! concrete types (`File`, `TcpListener`, `TcpStream`, `UdpSocket`), along with
//! the platform-appropriate I/O backend (io_uring, kqueue, or IOCP).
//!
//! A polled I/O branch may be dropped before the reactor consumes its borrowed
//! scheduling reason; its drop glue clears that unpublished pointer. Once an
//! operation is registered, however, the backend owns the entire pinned task
//! runtime, so the child `IOOperationFuture` cannot be dropped independently. Normal
//! completion returns that runtime only after deregistration, and terminal
//! teardown drains or cancels backend registrations before dropping runtimes.

pub mod async_read;
pub mod async_write;
pub mod file;
pub mod file_open_options;
pub(crate) mod io_deadlines;
pub mod io_manager;
pub(crate) mod io_operation_future;
pub mod io_timeout;
pub mod tcp_listener;
pub mod tcp_stream;
pub mod udp_socket;

#[cfg(unix)]
mod unix {
    //! Non-consuming socket probes shared by TCP and the kqueue backend.
    use std::io;

    pub(super) fn socket_ready(
        socket: std::os::fd::RawFd,
        events: libc::c_short,
    ) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: socket,
            events,
            revents: 0,
        };
        loop {
            // SAFETY: poll borrows one initialized record for this call only.
            // The stream or parked connect owns the socket for the entire probe.
            let ready = unsafe { libc::poll(&mut fd, 1, 0) };
            if ready >= 0 {
                if fd.revents & libc::POLLNVAL != 0 {
                    return Err(io::Error::from_raw_os_error(libc::EBADF));
                }
                return Ok(ready != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

// Windows
//
#[cfg(windows)]
pub mod io_windows;
#[cfg(windows)]
pub use self::io_windows::*;

// MacOS
//
#[cfg(target_os = "macos")]
pub mod io_macos;
#[cfg(target_os = "macos")]
pub use self::io_macos::*;

// Linux
//
#[cfg(target_os = "linux")]
pub mod io_linux;
#[cfg(target_os = "linux")]
pub use self::io_linux::*;
