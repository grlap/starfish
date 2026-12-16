//! I/O manager trait and associated types.
//!
//! Defines `IOManager`, the platform-agnostic trait for submitting and completing
//! async I/O operations, along with `IOManagerHolder` and `IOManagerCreateOptions`
//! for reactor-level I/O manager lifecycle management.
//! `with_local_io_manager<T, R>()` provides closure-scoped access to the
//! thread-local manager downcast to a concrete type, returning `None` when no
//! reactor is running on the current thread.

use std::any;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::reactor::FutureRuntime;

use crate::cooperative_io::io_operation_future::IOOperationFuture;

/// Runs `operation` with the thread-local `IOManager` downcast to `T`, if a
/// reactor is running on the current thread.
///
/// Neither the scoped reactor reference nor the I/O-manager borrow guard can
/// escape this call, so no retained `RefMut` can outlive its reactor.
pub(crate) fn with_local_io_manager<T, R>(operation: impl FnOnce(&mut T) -> R) -> Option<R>
where
    T: IOManager + 'static,
{
    use crate::reactor::Reactor;

    if !Reactor::has_local_instance() {
        return None;
    }

    Reactor::with_local(|reactor| reactor.with_concrete_io_manager::<T, R>(operation))
}

/// Cross-thread handle for waking one reactor I/O manager.
///
/// This is deliberately separate from [`IOManager`]: the manager itself is
/// mutated only by its owning reactor thread, while cloned wake handles may be
/// used concurrently by external schedulers.
pub(crate) trait IOWaker: Send + Sync {
    fn wake(&self);
}

#[derive(Default)]
struct NoopIOWaker;

impl IOWaker for NoopIOWaker {
    fn wake(&self) {}
}

/// Outcome of a blocking [`IOManager::wait_for_io`] call.
///
/// Advisory only: the reactor re-scans all of its queues after any wait
/// outcome, so a conservative result (e.g. `TimedOut` instead of `Woken`)
/// affects latency accounting, never correctness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitResult {
    /// At least one I/O completion is ready for delivery via `completed_io`.
    IoCompleted,
    /// The wait was interrupted by [`IOManager::wake`].
    Woken,
    /// The timeout expired (or the backend cannot sleep and returned at once).
    TimedOut,
}

pub(crate) const TERMINAL_IO_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn terminal_io_deadline() -> Instant {
    Instant::now() + TERMINAL_IO_TIMEOUT
}

/// IO manager handles pooling and tracking of I/O operations.
///
pub(crate) trait IOManager: any::Any {
    fn has_active_io(&self) -> bool;

    /// Returns FutureRuntime associated with next completed IO Future if available.
    ///
    fn completed_io(&mut self) -> Option<(FutureRuntime, *const IOOperationFuture)>;

    /// Registers a pinned wait after its owning runtime has been parked.
    /// Managers issue the operation here. A submission error
    /// returns directly to the parked task without adding an active operation.
    ///
    fn register_io_wait(
        &mut self,
        io_wait_future_ptr: *const IOOperationFuture,
    ) -> Result<(), io::Error>;

    /// Request cancellation of an outstanding operation. Its runtime and buffers
    /// remain parked until completion, including when the request fails.
    /// Return `WouldBlock` only for a transient refusal before staging any
    /// cancellation. The reactor will retry while the operation is still parked.
    fn cancel_io_wait(
        &mut self,
        io_wait_future_ptr: *const IOOperationFuture,
    ) -> Result<(), io::Error>;

    /// Request cancellation, then return owners whose kernel operations have
    /// ended. On deadline expiry any remaining owners must stay pinned and
    /// visible to `has_active_io` so the reactor can report shutdown failure.
    fn drain_terminated_io(&mut self, _deadline: Instant) -> Vec<FutureRuntime> {
        Vec::new()
    }

    /// Blocks the calling (reactor) thread until an I/O completion is ready,
    /// [`IOManager::wake`] is called from another thread, or `timeout`
    /// expires (`None` = wait indefinitely).
    ///
    /// The implementation must be race-free against its own completion
    /// source: entering the wait must atomically observe completions that
    /// arrived just before (io_uring_enter / kevent / GQCSEx all guarantee
    /// this). The reactor separately guards the external-futures queue with
    /// its own sleeping-flag handshake before calling this.
    ///
    /// The default keeps the legacy busy-spin behavior — it returns
    /// `TimedOut` immediately and never blocks — so backends that do not
    /// sleep remain correct, just inefficient: `NoopIOManager` (used by the
    /// scheduling-only benchmarks) and the Windows `PoolingIOManager`
    /// fallback both rely on it.
    fn wait_for_io(&mut self, _timeout: Option<std::time::Duration>) -> WaitResult {
        WaitResult::TimedOut
    }

    /// Returns an independently owned, thread-safe wake handle.
    ///
    /// Backends that never sleep use the no-op default.
    fn waker(&self) -> Arc<dyn IOWaker> {
        Arc::new(NoopIOWaker)
    }

    /// Wakes a thread blocked in [`IOManager::wait_for_io`].
    ///
    /// Kept for direct backend tests; cross-thread reactor scheduling uses
    /// [`IOManager::waker`] so it never aliases the mutable manager object.
    fn wake(&self) {}

    fn as_any(&mut self) -> &mut dyn any::Any
    where
        Self: 'static;
}

pub struct IOManagerHolder {
    pub(crate) io_manager: Box<dyn IOManager>,
}

pub trait IOManagerCreateOptions {
    fn try_new_io_manager(&self) -> io::Result<IOManagerHolder>;
}

/// No operation IOManager.
///
pub(crate) struct NoopIOManager {}

impl NoopIOManager {
    pub(crate) fn new() -> Self {
        NoopIOManager {}
    }
}

impl IOManager for NoopIOManager {
    fn has_active_io(&self) -> bool {
        false
    }

    fn completed_io(&mut self) -> Option<(FutureRuntime, *const IOOperationFuture)> {
        None
    }

    fn register_io_wait(&mut self, _: *const IOOperationFuture) -> Result<(), io::Error> {
        Ok(())
    }

    fn cancel_io_wait(&mut self, _: *const IOOperationFuture) -> Result<(), io::Error> {
        Ok(())
    }

    fn as_any(&mut self) -> &mut dyn any::Any
    where
        Self: 'static,
    {
        self
    }
}

// Implements IOManager create options.
//
pub struct NoopIOManagerCreateOptions {}

impl NoopIOManagerCreateOptions {
    pub fn new() -> Self {
        NoopIOManagerCreateOptions {}
    }
}

impl Default for NoopIOManagerCreateOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl IOManagerCreateOptions for NoopIOManagerCreateOptions {
    fn try_new_io_manager(&self) -> io::Result<IOManagerHolder> {
        Ok(IOManagerHolder {
            io_manager: Box::new(NoopIOManager::new()),
        })
    }
}
