//! A pinned operation publishes a scheduling request on its first poll.
//! The reactor parks the whole task before the manager can submit the operation.
//! Completion or a refusal before submission releases the task for another poll.
//! First poll and registration check the captured deadline before issuing I/O.
//! A completed operation takes priority over expiry on either clock.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime};

use super::io_deadlines::WaitDeadlines;
use super::io_operation::IOOperation;
use crate::reactor::{FutureRuntime, Reactor, ScheduleReason};

/// Backends use the address of this pinned operation as the completion key.
pub(crate) struct IOOperationFuture {
    future_runtime: Option<FutureRuntime>,
    pub(super) operation: IOOperation,
    io_result: Option<io::Result<usize>>,
    pub(super) deadlines: WaitDeadlines,
}

impl IOOperationFuture {
    pub(super) fn prepare(operation: IOOperation, deadlines: WaitDeadlines) -> Self {
        Self {
            future_runtime: None,
            operation,
            io_result: None,
            deadlines,
        }
    }

    pub(crate) fn park(&mut self, runtime: FutureRuntime) {
        debug_assert!(self.future_runtime.is_none());
        self.future_runtime = Some(runtime);
    }

    pub(crate) fn take_future_runtime(&mut self) -> Option<FutureRuntime> {
        self.future_runtime.take()
    }

    pub(crate) fn set_io_result(&mut self, result: io::Result<usize>) {
        self.io_result = Some(result);
    }

    /// Inspect a completion that poll has yet to deliver to the caller.
    #[cfg(target_os = "linux")]
    pub(super) fn unconsumed_result(&self) -> Option<&io::Result<usize>> {
        self.io_result.as_ref()
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn has_result(&self) -> bool {
        self.io_result.is_some()
    }

    pub(crate) fn deadlines(&self) -> WaitDeadlines {
        self.deadlines
    }

    /// Only for unpublished or parked operations the backend has not accepted.
    /// After submission, only delivery of the backend result releases the wait.
    pub(crate) fn check_deadline(&self) -> io::Result<()> {
        // macOS checked before connect(2). Registration must resolve any
        // available socket result if the budget elapsed during handoff.
        #[cfg(target_os = "macos")]
        if self.operation.is_connect_completion() {
            return Ok(());
        }
        if self.deadlines.has_elapsed(Instant::now, SystemTime::now) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    /// Timers the reactor must arm after backend registration. A backend
    /// that wakes the wait itself still needs its deadline at dispatch.
    pub(crate) fn reactor_deadlines(&self) -> WaitDeadlines {
        #[cfg(target_os = "macos")]
        if !self.uses_reactor_timer() {
            return WaitDeadlines::default();
        }
        self.deadlines()
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), test, not(loom)))]
    pub(super) fn take_io_result_for_test(&mut self) -> io::Result<usize> {
        self.io_result.take().expect("io_result not set")
    }
}

impl Future for IOOperationFuture {
    type Output = io::Result<usize>;

    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(result) = self.io_result.take() {
            return Poll::Ready(result);
        }
        // Check at first poll so a delay after preparation also counts.
        // Once submitted, the backend result above takes precedence, even
        // when completion arrives after the cancellation deadline.
        if let Err(error) = self.check_deadline() {
            // The parent can poll again before it yields, then keep this
            // completed branch alive while publishing a different wait.
            self.withdraw_wait();
            return Poll::Ready(Err(error));
        }
        let operation = ptr::from_mut(self.as_mut().get_mut());
        Reactor::with_local(|reactor| {
            reactor.set_schedule_reason(ScheduleReason::IOWait(operation));
        });
        Poll::Pending
    }
}

impl IOOperationFuture {
    fn withdraw_wait(&self) {
        if Reactor::has_local_instance() {
            Reactor::with_local(|reactor| reactor.clear_io_schedule_reason(ptr::from_ref(self)));
        }
    }
}

impl Drop for IOOperationFuture {
    fn drop(&mut self) {
        debug_assert!(
            self.future_runtime.is_none(),
            "parked runtime still attached"
        );
        self.withdraw_wait();
    }
}

/// A callback borrowed from the parked async frame. The manager invokes it
/// after parking, at registration or on a readiness event. The closure keeps
/// its typed borrows in the caller's frame without a heap allocation.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) struct IOCallback<T> {
    context: *mut (),
    invoke: unsafe fn(*mut ()) -> io::Result<T>,
}

#[cfg(any(windows, target_os = "macos"))]
impl<T> IOCallback<T> {
    pub(super) async fn run<F: FnMut() -> io::Result<T>>(
        deadlines: WaitDeadlines,
        mut action: F,
        prepare: impl FnOnce(Self) -> IOOperation,
    ) -> io::Result<usize> {
        unsafe fn invoke<T, F: FnMut() -> io::Result<T>>(context: *mut ()) -> io::Result<T> {
            // SAFETY: run pairs invoke::<T, F> only with its own pinned F.
            // The manager has exclusive access during each invocation.
            unsafe { (&mut *context.cast::<F>())() }
        }

        let callback = Self {
            context: ptr::addr_of_mut!(action).cast(),
            invoke: invoke::<T, F>,
        };
        IOOperationFuture::prepare(prepare(callback), deadlines).await
    }

    /// # Safety
    /// Invoke only on the reactor thread while the originating task is parked.
    pub(super) unsafe fn call(&self) -> io::Result<T> {
        // SAFETY: the parked task owns the callback for the invocation.
        unsafe { (self.invoke)(self.context) }
    }

    #[cfg(all(test, not(loom)))]
    pub(super) fn stub(invoke: fn(*mut ()) -> io::Result<T>) -> Self {
        Self {
            context: ptr::null_mut(),
            invoke,
        }
    }
}

/// A tracked operation takes its completion timers from the same receipt
/// that checks expiry at submission.
pub(crate) enum Submission {
    Untracked(WaitDeadlines),
    Tracked(SubmissionReceipt),
}

impl Submission {
    pub(super) fn into_parts(self) -> (WaitDeadlines, Option<SubmissionReceipt>) {
        match self {
            Self::Untracked(deadlines) => (deadlines, None),
            Self::Tracked(receipt) => (receipt.deadlines, Some(receipt)),
        }
    }
}

/// Optional observation of the instant an operation becomes committed.
/// Check the deadline after any wait for queue space or socket readiness.
pub(crate) struct SubmissionReceipt {
    slot: Arc<OnceLock<Instant>>,
    deadlines: WaitDeadlines,
}

impl SubmissionReceipt {
    pub(super) fn new(slot: Arc<OnceLock<Instant>>, deadlines: WaitDeadlines) -> Self {
        Self { slot, deadlines }
    }

    pub(super) fn submit<T>(
        receipt: Option<&Self>,
        issue: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let Some(receipt) = receipt else {
            return issue();
        };
        receipt.submit_at(Instant::now(), SystemTime::now(), issue)
    }

    fn submit_at<T>(
        &self,
        now: Instant,
        wall: SystemTime,
        issue: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        if self.deadlines.has_elapsed(|| now, || wall) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "I/O expired before submission",
            ));
        }
        let result = issue()?;
        // Publish only after acceptance, using the instant checked before
        // issue. A pause inside the syscall must not shift the idle clock.
        self.slot.get_or_init(|| now);
        Ok(result)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::super::io_timeout::{IODeadline, IOTimeout};
    use super::*;
    use crate::cooperative_synchronization::delayed_future::cooperative_sleep;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    #[test]
    #[should_panic(expected = "a wall limit requires a monotonic primary")]
    fn secondary_timer_cannot_be_registered_without_a_primary() {
        WaitDeadlines::new(None, Some(SystemTime::now()));
    }

    #[test]
    #[should_panic(expected = "a wall limit requires a monotonic primary")]
    fn two_wall_deadlines_are_rejected() {
        let end = SystemTime::now();
        WaitDeadlines::new(Some(IOTimeout::at_time(end)), Some(end));
    }

    #[test]
    fn capped_submission_uses_the_earlier_monotonic_instant() {
        use std::time::Duration;
        let now = Instant::now();
        let close = now + Duration::from_secs(10);
        let wall = SystemTime::now();
        for (start, budget, expires) in [
            (now, Duration::from_secs(5), now + Duration::from_secs(5)),
            (now, Duration::MAX, close),
        ] {
            let caller = IODeadline::Relative {
                started_at: start,
                duration: budget,
            };
            let limits = WaitDeadlines::for_datagram(Some(caller), Some(close)).unwrap();
            let receipt = SubmissionReceipt::new(Arc::default(), limits);
            assert_eq!(limits.monotonic, Some(expires));
            assert!(!limits.has_elapsed(|| now, || wall));
            let error = receipt
                .submit_at::<()>(expires, wall, || panic!("late send"))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(receipt.slot.get().is_none());
        }
    }

    #[test]
    fn capped_submission_clamps_a_future_start_before_comparing_deadlines() {
        use std::time::Duration;
        let budget = Duration::from_secs(1);
        let now = Instant::now();
        let cutoff = now + Duration::from_secs(60);
        let caller = IODeadline::Relative {
            started_at: cutoff,
            duration: budget,
        };
        let limits = WaitDeadlines::for_datagram(Some(caller), Some(cutoff)).unwrap();
        assert!((now + budget..=Instant::now() + budget).contains(&limits.monotonic.unwrap()));
        assert_eq!(limits.absolute, None);
    }

    #[test]
    fn cutoff_alone_limits_a_datagram() {
        let now = Instant::now();
        let cutoff = now + std::time::Duration::from_secs(60);
        let limits = WaitDeadlines::for_datagram(None, Some(cutoff)).unwrap();
        assert_eq!(limits.monotonic, Some(cutoff));
        assert_eq!(limits.absolute, None);
        let expired = WaitDeadlines::for_datagram(None, Some(now)).unwrap_err();
        assert_eq!(expired.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn capped_submission_observes_clock_steps_before_commit_and_completion() {
        use super::super::io_deadlines::IODeadlines;
        use std::time::Duration;
        let now = Instant::now();
        let wall = SystemTime::now();
        let end = wall + Duration::from_secs(30);
        let close = now + Duration::from_secs(60);
        let slot = Arc::new(OnceLock::new());
        let limits =
            WaitDeadlines::for_datagram(Some(IODeadline::Absolute(end)), Some(close)).unwrap();
        let receipt = SubmissionReceipt::new(slot.clone(), limits);
        assert_eq!(limits.absolute, Some(end));
        assert_eq!(limits.monotonic, Some(close));
        let late = now + Duration::from_secs(31);
        // Forward step before staging, or close expiry with a live caller.
        for (at, clock) in [(now, end), (close, wall)] {
            let error = receipt
                .submit_at::<()>(at, clock, || panic!("late submission"))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(slot.get().is_none());
        }

        // A backward step leaves both clocks live past the original estimate.
        receipt.submit_at(late, wall, || Ok(())).unwrap();
        let stamp = *slot.get().unwrap();
        assert_eq!(stamp, late, "use the checked submission instant");
        let key = ptr::dangling();
        for (at, clock) in [(late, end), (close, wall), (close, end)] {
            let mut timers = IODeadlines::default();
            timers.insert(key, limits);
            assert_eq!(timers.pop_expired(|| late, || wall), None);
            assert_eq!(timers.next_wait(|| late, || wall), Some(close - late));
            assert_eq!(timers.pop_expired(|| at, || clock), Some(key));
            assert_eq!(timers.pop_expired(|| close, || end), None);
            assert_eq!(timers.next_wait(|| close, || end), None);
            assert_eq!(slot.get(), Some(&stamp));
        }
    }

    #[test]
    fn expired_repoll_withdraws_wait_before_replacement_without_drop() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let mut wait = Box::pin(IOOperationFuture::new_for_test(&None));
            std::future::poll_fn(|cx| {
                assert!(wait.as_mut().poll(cx).is_pending());
                wait.deadlines =
                    WaitDeadlines::resolve(&Some(IOTimeout::at_time(SystemTime::UNIX_EPOCH)));
                assert!(matches!(wait.as_mut().poll(cx), Poll::Ready(Err(e))
                    if e.kind() == io::ErrorKind::TimedOut));
                Poll::Ready(())
            })
            .await;
            cooperative_sleep(std::time::Duration::from_millis(1)).await;
            drop(wait);
        });
        reactor.run();
        task.unwrap_result();
    }
}
