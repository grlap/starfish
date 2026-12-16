//! Readiness starts a borrowed operation except for TCP connect, where
//! writability reports completion of an already issued syscall. Regular
//! file operations run immediately after parking.

use crate::cooperative_io::io_deadlines::WaitDeadlines;
use crate::cooperative_io::io_operation_future::{IOCallback, IOOperationFuture};
#[cfg(all(test, not(loom)))]
use crate::cooperative_io::io_timeout::IOTimeout;
use crate::cooperative_io::unix::socket_ready;
use kqueue_sys::kevent;
use std::io;
use std::time::{Duration, Instant, SystemTime};

pub(crate) struct IOOperation {
    pub(super) k_event: Option<kevent>,
    ready: OnReady,
}

enum OnReady {
    Attempt(IOCallback<usize>),
    SendDatagram(IOCallback<usize>),
    ConnectComplete,
}

impl IOOperation {
    pub(super) fn udp_send(event: kevent, ready: IOCallback<usize>) -> Self {
        Self {
            k_event: Some(event),
            ready: OnReady::SendDatagram(ready),
        }
    }

    pub(in crate::cooperative_io) fn is_connect_completion(&self) -> bool {
        matches!(self.ready, OnReady::ConnectComplete)
    }

    pub(super) fn expired_registration(&self) -> io::Result<usize> {
        // An issued connect may have finished before its timer was armed.
        // A pending socket can also have SO_ERROR == 0. Only resume the
        // owner to read SO_ERROR if poll reports writability or an error.
        if self.is_connect_completion()
            && let Some(event) = self.k_event
            && socket_ready(event.ident as i32, libc::POLLOUT)?
        {
            return Ok(0);
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

pub(super) async fn submit_and_wait(
    k_event: impl Into<Option<kevent>>,
    deadlines: WaitDeadlines,
    action: impl FnMut() -> io::Result<usize>,
) -> io::Result<usize> {
    IOCallback::run(deadlines, action, |ready| IOOperation {
        k_event: k_event.into(),
        ready: OnReady::Attempt(ready),
    })
    .await
}

impl IOOperationFuture {
    // Keep both clocks live for capped datagrams. Absolute UDP sends
    // also follow wall-clock changes while waiting for writability.
    pub(in crate::cooperative_io) fn uses_reactor_timer(&self) -> bool {
        self.operation.k_event.is_some()
            && self.deadlines.absolute.is_some()
            && (self.deadlines.monotonic.is_some()
                || matches!(self.operation.ready, OnReady::SendDatagram(_)))
    }

    /// A one-shot timer measures a fixed interval. Project a standalone
    /// wall deadline once so dispatch still uses the same deadline after
    /// a clock change. The future keeps the only copy of that deadline.
    pub(super) fn kqueue_timer_interval(&mut self) -> Option<Duration> {
        if self.uses_reactor_timer() {
            return None;
        }
        if let Some(end) = self.deadlines.monotonic {
            return Some(end.saturating_duration_since(Instant::now()));
        }
        let wall = self.deadlines.absolute.take()?;
        let start = Instant::now();
        let remaining = wall
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(Duration::from_nanos(i64::MAX as u64));
        let end = start.checked_add(remaining).unwrap_or(start);
        self.deadlines.monotonic = Some(end);
        Some(end.saturating_duration_since(start))
    }

    pub(super) fn connect_completion(k_event: kevent, deadlines: WaitDeadlines) -> Self {
        Self::prepare(
            IOOperation {
                k_event: Some(k_event),
                ready: OnReady::ConnectComplete,
            },
            deadlines,
        )
    }

    pub(super) fn attempt(&mut self) {
        let result = match &self.operation.ready {
            // SAFETY: the registered task owns the callback and its borrows.
            OnReady::Attempt(action) | OnReady::SendDatagram(action) => unsafe { action.call() },
            // The resumed owner reads SO_ERROR before returning the stream.
            OnReady::ConnectComplete => Ok(0),
        };
        if self.operation.k_event.is_none()
            || !matches!(&result, Err(err) if err.kind() == io::ErrorKind::WouldBlock)
        {
            self.set_io_result(result);
        }
    }

    #[cfg(all(test, not(loom)))]
    pub(super) fn test_read(k_event: impl Into<Option<kevent>>, deadlines: WaitDeadlines) -> Self {
        Self::prepare(
            IOOperation {
                k_event: k_event.into(),
                ready: OnReady::Attempt(IOCallback::stub(|_| Ok(1))),
            },
            deadlines,
        )
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn new_for_test(timeout: &Option<IOTimeout>) -> Self {
        Self::test_read(
            kevent::new(
                0,
                kqueue_sys::EventFilter::EVFILT_READ,
                kqueue_sys::EventFlag::empty(),
                kqueue_sys::FilterFlag::empty(),
            ),
            WaitDeadlines::resolve(timeout),
        )
    }
}
