//! kqueue-based I/O manager for the reactor.
//!
//! Readiness and relative timers use kqueue. The reactor tracks UDP sends
//! with a wall deadline, including dual-clock sends. Regular files complete at registration
//! after the runtime parks. Both paths put results in one FIFO. The pending
//! list retains each owner until delivery or terminal drain.
//!
//! # Invariants
//!
//! 1. **Retain the first notification for each pending operation.** I/O
//!    events are registered edge-triggered (`EV_CLEAR`) and I/O timeouts are
//!    `EV_ONESHOT` timers, so the reap is the only notification kqueue gives.
//!    Real events reaped by `wait_for_io`'s blocking `kevent` are buffered in
//!    `buffered_events` for `completed_io` to deliver; dropping one would
//!    strand its parked task forever. Recheck the registration interval
//!    before issuing I/O on readiness. A writable connect event reports
//!    an existing result and needs no fresh budget. Once a result is saved, a sibling
//!    notification for the same operation can be discarded.
//! 2. **The wake channel is not I/O.** The `EVFILT_USER` event
//!    (`WAKEUP_IDENT`, registered `EV_CLEAR` at construction) is never counted
//!    in the pending list — it can neither keep the reactor loop alive nor be
//!    delivered as a completion. Both reap sites classify it by
//!    ident+filter and consume it: interpreting it as I/O would dereference
//!    its null `udata`. `wake()` posts `NOTE_TRIGGER` from any thread
//!    (kqueue changelists are thread-safe); triggers coalesce until the next
//!    reap, where `EV_CLEAR` auto-resets the event.
//! 3. **A `kevent()` error yields no events.** On `-1` the eventlist is
//!    meaningless; error paths return without interpreting it (this formerly
//!    dereferenced a stack-initialized struct through `udata`).
//! 4. **Sleeping is interruptible** (mirror of the Linux manager's
//!    invariant 4): if the `EVFILT_USER` registration failed at construction,
//!    `wait_for_io` caps every sleep at `MAX_UNWAKEABLE_SLEEP` so reactor
//!    liveness never depends on the wake channel.
//! 5. **Delivery purges buffered siblings.** A wait with a timer filter owns two
//!    knotes — the readiness event and an `EV_ONESHOT` `EVFILT_TIMER`, both
//!    stamping the same `IOOperationFuture` into `udata` — and `wait_for_io`'s
//!    batch reap can copy BOTH out of the kernel in one call (data arriving
//!    as the timeout expires). The kernel-side `EV_DELETE` issued at
//!    delivery retracts the sibling's pending activation only while it is
//!    still in the kqueue; it cannot reach a copy already reaped into
//!    `buffered_events`. `completed_io` therefore scrubs the delivered
//!    future's remaining buffered events — a surviving sibling would be
//!    delivered again after the task (and its `IOOperationFuture`) is freed: a
//!    use-after-free plus duplicate delivery.
//! 6. **Every delivery unregisters before release.** Completion, timeout,
//!    timer setup failure and terminal drain retain the parked runtime until
//!    both filters are gone and buffered siblings have been purged. A failed
//!    deletion is retried without calling the operation again.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use kqueue_sys::{EventFilter, EventFlag, FilterFlag, kevent, kqueue};

use crate::cooperative_io::io_manager::{
    IOManager, IOManagerCreateOptions, IOManagerHolder, IOWaker, WaitResult,
};
use crate::reactor::FutureRuntime;

use crate::cooperative_io::io_operation_future::IOOperationFuture;

/// `ident` of the cross-thread wake event (module invariant 2). `EVFILT_USER`
/// idents are a private per-kqueue namespace, so this cannot collide with
/// real registrations (fd numbers and `IOOperationFuture` addresses).
const WAKEUP_IDENT: usize = usize::MAX;

/// `NOTE_TRIGGER` from `<sys/event.h>`: fires a registered `EVFILT_USER`
/// event. Missing from kqueue-sys 1.0.4's darwin constants, hence the raw
/// bit; `from_bits_unchecked` is "unsafe" only as an API contract (the bit is
/// real, just outside the crate's defined set).
const NOTE_TRIGGER: FilterFlag = unsafe { FilterFlag::from_bits_unchecked(0x0100_0000) };

/// Maximum batch for a blocking reap and maximum notifications examined
/// before giving queued completions a delivery attempt.
const WAIT_EVENT_BATCH: usize = 16;

/// Sleep cap when the wake channel is unavailable (module invariant 4).
const MAX_UNWAKEABLE_SLEEP: Duration = Duration::from_millis(1);

/// True for reaps of the `EVFILT_USER` wake event (module invariant 2).
fn is_wake_event(k_event: &kevent) -> bool {
    k_event.filter == EventFilter::EVFILT_USER && k_event.ident == WAKEUP_IDENT
}

pub(crate) struct KqueueIOManager {
    kqueue_file: Arc<File>,
    // Operations with results, including local completions and retries
    // awaiting confirmed removal of their filters.
    completed: VecDeque<*const IOOperationFuture>,
    #[cfg(test)]
    fail_delete: Option<EventFilter>,
    #[cfg(test)]
    fail_timer_registration: bool,
    pending_io_futures: Vec<*const IOOperationFuture>,

    /// Real I/O events reaped by `wait_for_io`'s blocking `kevent` but not
    /// yet delivered; `completed_io` drains this before polling the kqueue
    /// (module invariant 1).
    buffered_events: VecDeque<kevent>,

    /// Whether the `EVFILT_USER` wake event was registered at construction.
    /// When false, `wake()` is a no-op and `wait_for_io` bounds every sleep
    /// (module invariant 4).
    wake_registered: bool,
}

impl KqueueIOManager {
    pub(crate) fn try_new() -> io::Result<Self> {
        let kqueue_fd = unsafe { kqueue() };

        if kqueue_fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let kqueue_file = Arc::new(unsafe { File::from_raw_fd(kqueue_fd) });

        // Register the wake channel (module invariant 2). `EV_CLEAR` makes
        // the event auto-reset when reaped, coalescing triggers in between.
        // Registration failure degrades to bounded sleeps (invariant 4)
        // instead of failing reactor construction.
        let wake_event = kevent {
            ident: WAKEUP_IDENT,
            filter: EventFilter::EVFILT_USER,
            flags: EventFlag::EV_ADD | EventFlag::EV_CLEAR,
            fflags: FilterFlag::empty(),
            data: 0,
            udata: ptr::null_mut(),
        };

        // SAFETY: valid kq fd; the changelist points at one initialized
        // kevent; nevents = 0 means the eventlist is unused and the call
        // cannot block.
        let result = unsafe {
            kevent(
                kqueue_file.as_raw_fd(),
                &wake_event,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };

        Ok(KqueueIOManager {
            kqueue_file,
            completed: VecDeque::new(),
            #[cfg(test)]
            fail_delete: None,
            #[cfg(test)]
            fail_timer_registration: false,
            pending_io_futures: Vec::new(),
            buffered_events: VecDeque::new(),
            wake_registered: result != -1,
        })
    }

    /// Next deliverable event: drains `buffered_events` (filled by
    /// `wait_for_io` — module invariant 1) before polling the kqueue without
    /// blocking. Returns `None` when nothing is pending or `kevent()` fails
    /// (module invariant 3: an errored eventlist must not be interpreted).
    fn next_event(&mut self) -> Option<kevent> {
        if let Some(k_event) = self.buffered_events.pop_front() {
            return Some(k_event);
        }

        let mut k_event = kevent::new(
            0,
            EventFilter::EVFILT_SYSCOUNT,
            EventFlag::empty(),
            FilterFlag::empty(),
        );

        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };

        // SAFETY: valid kq fd; the eventlist points at one writable kevent;
        // the zero timeout makes this a non-blocking poll.
        let event_count = unsafe {
            kevent(
                self.kqueue_file.as_raw_fd(),
                ptr::null(),
                0,
                &mut k_event,
                1,
                &timeout,
            )
        };

        if event_count <= 0 {
            return None;
        }

        Some(k_event)
    }

    /// Drops buffered events that belong to the future being delivered
    /// (module invariant 5). Both of a timed wait's knotes stamp the future
    /// into `udata`, so address equality identifies every sibling; the wake
    /// event (null `udata`) is never buffered, so it cannot be falsely
    /// matched.
    fn purge_buffered_events(&mut self, io_wait_future_ptr: *const IOOperationFuture) {
        self.buffered_events.retain(|k_event| {
            !ptr::eq(
                k_event.udata as *const IOOperationFuture,
                io_wait_future_ptr,
            )
        });
    }

    fn remove_pending(&mut self, io_wait_future_ptr: *const IOOperationFuture) {
        let index = self
            .pending_io_futures
            .iter()
            .position(|pending| ptr::eq(*pending, io_wait_future_ptr))
            .expect("completed kqueue future must remain registered");
        self.pending_io_futures.swap_remove(index);
    }

    fn register_timer(
        &self,
        wait: *const IOOperationFuture,
        remaining: Duration,
    ) -> io::Result<()> {
        debug_assert!(!remaining.is_zero());
        let event = kevent {
            ident: wait as usize,
            filter: EventFilter::EVFILT_TIMER,
            flags: EventFlag::EV_ADD | EventFlag::EV_ONESHOT,
            fflags: FilterFlag::NOTE_NSECONDS,
            data: remaining.as_nanos().min(i64::MAX as u128) as i64,
            udata: wait.cast_mut().cast(),
        };
        #[cfg(test)]
        if self.fail_timer_registration {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        // SAFETY: one initialized change, no event output. The parked owner
        // keeps the timer's token valid until removal or expiry.
        let result = unsafe {
            kevent(
                self.kqueue_file.as_raw_fd(),
                &event,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn try_deliver(
        &mut self,
        wait: *const IOOperationFuture,
    ) -> Option<(FutureRuntime, *const IOOperationFuture)> {
        if self.unregister_wait(wait).is_err() {
            // The result is final. A buffered sibling should not keep waking
            // the reactor during the bounded sleep between deletion attempts.
            self.purge_buffered_events(wait);
            self.completed.push_back(wait);
            return None;
        }
        self.remove_pending(wait);
        // SAFETY: the owner remains pinned and exclusively parked until
        // unregister_wait has removed every possible source of delivery.
        let operation = unsafe { &mut *wait.cast_mut() };
        Some((operation.take_future_runtime().unwrap(), wait))
    }

    fn unregister_wait(&mut self, io_wait_future_ptr: *const IOOperationFuture) -> io::Result<()> {
        // SAFETY: pending_io_futures contains only registered, pinned waits
        // whose owning runtime remains self-held by this IOOperationFuture.
        let io_wait_future = unsafe { &*io_wait_future_ptr };
        let Some(readiness) = io_wait_future.operation.k_event else {
            // This operation completed at registration without any knotes.
            return Ok(());
        };
        let delete_events = [
            kevent {
                ident: readiness.ident,
                filter: readiness.filter,
                flags: EventFlag::EV_DELETE,
                fflags: FilterFlag::empty(),
                data: 0,
                udata: ptr::null_mut(),
            },
            kevent {
                ident: io_wait_future_ptr as usize,
                filter: EventFilter::EVFILT_TIMER,
                flags: EventFlag::EV_DELETE,
                fflags: FilterFlag::empty(),
                data: 0,
                udata: ptr::null_mut(),
            },
        ];
        // Delete separately: an already absent readiness filter must not
        // prevent deletion of its timer. Each successful call is synchronous.
        // Remove the private timer first so that a retry never deletes a
        // readiness registration installed after this one was removed.
        for event in delete_events.iter().rev() {
            #[cfg(test)]
            if self.fail_delete == Some(event.filter) {
                self.fail_delete = None;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            // SAFETY: event is a single initialized change and no events are returned.
            let result = unsafe {
                kevent(
                    self.kqueue_file.as_raw_fd(),
                    event,
                    1,
                    ptr::null_mut(),
                    0,
                    ptr::null(),
                )
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ENOENT) {
                    return Err(error);
                }
            }
        }
        self.purge_buffered_events(io_wait_future_ptr);
        Ok(())
    }

    fn dispatch(
        &mut self,
        now: impl Fn() -> Instant,
        wall_now: impl Fn() -> SystemTime,
    ) -> Option<(FutureRuntime, *const IOOperationFuture)> {
        // Admit a kernel result before delivering from the FIFO. A task
        // that immediately registers more file I/O goes behind that result.
        // Repeated notifications from a filter awaiting deletion must not
        // keep us reaping indefinitely. Only delivery can remove that filter.
        for _ in 0..WAIT_EVENT_BATCH {
            if self.pending_io_futures.len() == self.completed.len() {
                break;
            }
            let Some(event) = self.next_event() else {
                break;
            };
            if is_wake_event(&event) {
                if !self.completed.is_empty() {
                    break;
                }
                continue;
            }
            let wait = event.udata.cast::<IOOperationFuture>();
            // SAFETY: the manager has exclusive access to this pinned wait
            // until both knotes and all buffered copies have been removed.
            let future = unsafe { &mut *wait };
            if future.has_result() {
                // A sibling notification while deletion is pending.
                continue;
            }
            // Buffered readiness may start a new syscall only before expiry.
            // A connect is already in flight, so event order decides its result.
            if event.filter == EventFilter::EVFILT_TIMER
                || (!future.operation.is_connect_completion()
                    && future.deadlines().has_elapsed(&now, &wall_now))
            {
                future.set_io_result(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "I/O operation timed out",
                )));
            } else {
                future.attempt();
            }
            if future.has_result() {
                self.completed.push_back(wait);
            }
            if !self.completed.is_empty() {
                break;
            }
        }

        // Try each saved result once per pass. A failed deletion must
        // neither starve unrelated operations nor run the callback twice.
        for _ in 0..self.completed.len() {
            let wait = self.completed.pop_front().unwrap();
            if let Some(completion) = self.try_deliver(wait) {
                return Some(completion);
            }
        }
        None
    }
}

impl IOManager for KqueueIOManager {
    fn has_active_io(&self) -> bool {
        !self.pending_io_futures.is_empty()
    }

    fn completed_io(&mut self) -> Option<(FutureRuntime, *const IOOperationFuture)> {
        self.dispatch(Instant::now, SystemTime::now)
    }

    /// See [`IOManager::register_io_wait`].
    ///
    fn register_io_wait(
        &mut self,
        io_wait_future_ptr: *const IOOperationFuture,
    ) -> Result<(), std::io::Error> {
        // SAFETY: the reactor parked the pinned runtime before registration.
        // This manager has exclusive access until it returns the runtime.
        let io_wait_future = unsafe { &mut *io_wait_future_ptr.cast_mut() };
        let Some(event) = io_wait_future.operation.k_event.as_mut() else {
            // The deadline includes time spent waiting to be parked.
            // A synchronous file syscall cannot be cancelled once it starts.
            if io_wait_future
                .deadlines()
                .has_elapsed(Instant::now, SystemTime::now)
            {
                io_wait_future.set_io_result(Err(io::ErrorKind::TimedOut.into()));
            } else {
                io_wait_future.attempt();
            }
            self.pending_io_futures.push(io_wait_future_ptr);
            self.completed.push_back(io_wait_future_ptr);
            return Ok(());
        };
        event.udata = io_wait_future_ptr.cast_mut().cast();
        let k_event_ptr = ptr::from_ref(event);

        // SAFETY: one initialized change and no event output. The task stays
        // parked through cleanup, including if subsequent timer setup fails.
        let result = unsafe {
            kevent(
                self.kqueue_file.as_raw_fd(),
                k_event_ptr,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };

        if result == -1 {
            return Err(io::Error::last_os_error());
        }

        if let Some(remaining) = io_wait_future.kqueue_timer_interval() {
            // The readiness filter is live. Save any local result before
            // dispatch and keep the owner parked through deletion retries.
            if remaining.is_zero() {
                io_wait_future.set_io_result(io_wait_future.operation.expired_registration());
                self.completed.push_back(io_wait_future_ptr);
            } else if let Err(error) = self.register_timer(io_wait_future_ptr, remaining) {
                io_wait_future.set_io_result(Err(error));
                self.completed.push_back(io_wait_future_ptr);
            }
        }

        self.pending_io_futures.push(io_wait_future_ptr);
        Ok(())
    }

    /// See [`IOManager::cancel_io_wait`].
    ///
    fn cancel_io_wait(&mut self, key: *const IOOperationFuture) -> Result<(), io::Error> {
        // UDP sends with a wall limit keep reactor timers. Readiness does not
        // start asynchronous kernel I/O, so store a local result and let
        // normal delivery remove the filter and any buffered notifications.
        if let Some(&wait) = self
            .pending_io_futures
            .iter()
            .find(|&&pending| pending == key)
        {
            // SAFETY: the pending list still owns this pinned wait exclusively.
            let operation = unsafe { &mut *wait.cast_mut() };
            if !operation.has_result() {
                operation.set_io_result(Err(io::ErrorKind::TimedOut.into()));
                self.completed.push_back(wait);
            }
        }
        Ok(())
    }

    fn drain_terminated_io(&mut self, deadline: std::time::Instant) -> Vec<FutureRuntime> {
        let mut runtimes = Vec::with_capacity(self.pending_io_futures.len());
        let mut index = 0;
        while !self.pending_io_futures.is_empty() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            if index == self.pending_io_futures.len() {
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
                index = 0;
                continue;
            }
            let wait = self.pending_io_futures[index];
            if self.unregister_wait(wait).is_err() {
                index += 1;
                continue;
            }
            self.pending_io_futures.swap_remove(index);
            // SAFETY: both filters have been removed and any buffered events
            // for this pointer purged before recovering its pinned owner.
            let io_wait_future = unsafe { &mut *wait.cast_mut() };
            runtimes.push(io_wait_future.take_future_runtime().unwrap());
            self.completed.retain(|pending| *pending != wait);
        }
        runtimes
    }

    /// See [`IOManager::wait_for_io`].
    ///
    /// Race-free against its completion source: kqueue makes event collection
    /// atomic with blocking, so events — including a wake triggered between
    /// the reactor's sleeping-flag handshake and this call — that arrived
    /// just before blocking are returned, never lost. Real events reaped here
    /// are buffered for `completed_io` (module invariant 1).
    fn wait_for_io(&mut self, timeout: Option<Duration>) -> WaitResult {
        if !self.buffered_events.is_empty() {
            return WaitResult::IoCompleted;
        }

        // Without the wake channel an unbounded sleep could never be
        // interrupted by wake(); bound it so liveness never depends on the
        // wake event (module invariant 4).
        // Pending deletes need another attempt even on a quiet socket.
        let effective_timeout = if self.wake_registered && self.completed.is_empty() {
            timeout
        } else {
            Some(
                timeout
                    .unwrap_or(MAX_UNWAKEABLE_SLEEP)
                    .min(MAX_UNWAKEABLE_SLEEP),
            )
        };

        let timeout_spec = effective_timeout.map(|duration| libc::timespec {
            // Saturate far-future deadlines instead of overflowing time_t.
            tv_sec: duration.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
            tv_nsec: duration.subsec_nanos() as i64,
        });

        // NULL = block until an event or a wake arrives.
        let timeout_ptr = timeout_spec
            .as_ref()
            .map_or(ptr::null(), |timespec| ptr::addr_of!(*timespec));

        let mut events = [kevent::new(
            0,
            EventFilter::EVFILT_SYSCOUNT,
            EventFlag::empty(),
            FilterFlag::empty(),
        ); WAIT_EVENT_BATCH];

        // SAFETY: valid kq fd; the eventlist points at WAIT_EVENT_BATCH
        // writable kevents; timeout_ptr is null or points at a timespec that
        // outlives the call.
        let event_count = unsafe {
            kevent(
                self.kqueue_file.as_raw_fd(),
                ptr::null(),
                0,
                events.as_mut_ptr(),
                WAIT_EVENT_BATCH as i32,
                timeout_ptr,
            )
        };

        if event_count < 0 {
            // The eventlist must not be interpreted on error (module
            // invariant 3). EINTR ends the sleep like a wake; either way the
            // result is advisory and the reactor re-scans its queues.
            return if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                WaitResult::Woken
            } else {
                WaitResult::TimedOut
            };
        }

        let mut woken = false;
        for k_event in &events[..event_count as usize] {
            if is_wake_event(k_event) {
                // Consumed by this reap; EV_CLEAR already reset the event
                // (module invariant 2).
                woken = true;
            } else {
                self.buffered_events.push_back(*k_event);
            }
        }

        if !self.buffered_events.is_empty() {
            WaitResult::IoCompleted
        } else if woken {
            WaitResult::Woken
        } else {
            WaitResult::TimedOut
        }
    }

    /// See [`IOManager::wake`]. Thread-safe: posting a kqueue changelist
    /// entry is safe from any thread by the kqueue contract, and no manager
    /// state is touched. `NOTE_TRIGGER` fires the registered `EVFILT_USER`
    /// event; triggers posted before the sleeper reaps coalesce into one
    /// delivery (module invariant 2).
    fn wake(&self) {
        KqueueWaker::wake_kqueue(&self.kqueue_file, self.wake_registered);
    }

    fn waker(&self) -> Arc<dyn IOWaker> {
        Arc::new(KqueueWaker {
            kqueue_file: Arc::clone(&self.kqueue_file),
            wake_registered: self.wake_registered,
        })
    }

    fn as_any(&mut self) -> &mut dyn std::any::Any
    where
        Self: 'static,
    {
        self
    }
}

struct KqueueWaker {
    kqueue_file: Arc<File>,
    wake_registered: bool,
}

impl KqueueWaker {
    fn wake_kqueue(kqueue_file: &File, wake_registered: bool) {
        if !wake_registered {
            // Degraded mode: sleeps are bounded, so the reactor notices work
            // without an explicit wake.
            return;
        }

        let trigger_event = kevent {
            ident: WAKEUP_IDENT,
            filter: EventFilter::EVFILT_USER,
            flags: EventFlag::empty(),
            fflags: NOTE_TRIGGER,
            data: 0,
            udata: ptr::null_mut(),
        };
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };

        // SAFETY: valid kq fd for the handle's lifetime; one initialized
        // changelist entry; nevents = 0 means the call cannot block.
        unsafe {
            kevent(
                kqueue_file.as_raw_fd(),
                &trigger_event,
                1,
                ptr::null_mut(),
                0,
                &timeout,
            )
        };
    }
}

impl IOWaker for KqueueWaker {
    fn wake(&self) {
        Self::wake_kqueue(&self.kqueue_file, self.wake_registered);
    }
}

// Implement reactor create options.
//
pub struct KqueueIOManagerReactorCreateOptions {}

impl Default for KqueueIOManagerReactorCreateOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl KqueueIOManagerReactorCreateOptions {
    pub fn new() -> Self {
        KqueueIOManagerReactorCreateOptions {}
    }
}

impl IOManagerCreateOptions for KqueueIOManagerReactorCreateOptions {
    fn try_new_io_manager(&self) -> io::Result<IOManagerHolder> {
        Ok(IOManagerHolder {
            io_manager: Box::new(KqueueIOManager::try_new()?),
        })
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::completion_signaler::CancellationReason;
    use crate::cooperative_io::io_deadlines::WaitDeadlines;
    use crate::cooperative_io::io_timeout::{IODeadline, IOTimeout};
    use crate::reactor::test_support::test_future_runtime;
    use crate::reactor::{FutureRuntimeTrait, ReactorRemote};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    impl KqueueIOManager {
        // A relative read uses a private EVFILT_TIMER. Rearm it only when
        // registration has succeeded and no local result is awaiting delivery.
        pub(crate) fn shorten_registered_timer(&self) {
            let &[wait] = self.pending_io_futures.as_slice() else {
                panic!("expected one registered read");
            };
            assert!(self.completed.is_empty());
            self.register_timer(wait, Duration::from_millis(1)).unwrap();
        }
    }

    /// Minimal runtime so `wait.take().unwrap()` has something to
    /// deliver; the tests drive the manager directly, no reactor involved.
    struct StubRuntime;

    impl FutureRuntimeTrait for StubRuntime {
        fn poll_future(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            Poll::Ready(())
        }
        fn is_first_yield(&self) -> bool {
            false
        }
        fn set_first_yield(&mut self, _: bool) {}
        fn increment_execution_count(&mut self) {}
        fn signal_completed(&self) {}
        fn cancel(&self, _: CancellationReason) {}
        fn assigned_reactor(&self) -> Option<&ReactorRemote> {
            None
        }
    }

    /// RAII pipe; `read_fd`/`write_fd` stay open for the struct's lifetime.
    struct Pipe {
        read: File,
        write: File,
    }

    impl Pipe {
        fn new() -> Self {
            let mut fds = [0i32; 2];
            // SAFETY: fds is a valid out-array of two c_ints.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            // SAFETY: fresh fds exclusively owned by the two Files.
            unsafe {
                Pipe {
                    read: File::from_raw_fd(fds[0]),
                    write: File::from_raw_fd(fds[1]),
                }
            }
        }

        fn write_byte(&self) {
            // SAFETY: valid write end; 1-byte write from a live buffer.
            assert_eq!(
                unsafe { libc::write(self.write.as_raw_fd(), b"x".as_ptr().cast(), 1) },
                1
            );
        }
    }

    /// Match the readiness registration used by io_network and io_file.
    fn read_event(read_fd: i32) -> kevent {
        kevent {
            ident: read_fd as usize,
            filter: EventFilter::EVFILT_READ,
            flags: EventFlag::EV_ADD | EventFlag::EV_ENABLE | EventFlag::EV_CLEAR,
            fflags: FilterFlag::empty(),
            data: 0,
            udata: ptr::null_mut(),
        }
    }

    fn new_read_wait(read_fd: i32, timeout: Option<IOTimeout>) -> IOOperationFuture {
        IOOperationFuture::test_read(read_event(read_fd), WaitDeadlines::resolve(&timeout))
    }

    #[test]
    fn local_file_completions_allow_pipe_readiness_and_timer_delivery() {
        for timed_out in [false, true] {
            let mut manager = KqueueIOManager::try_new().unwrap();
            let pipe = Pipe::new();
            let mut kernel = new_read_wait(pipe.read.as_raw_fd(), None);
            kernel.park(Box::pin(StubRuntime));
            let kernel_ptr = ptr::from_mut(&mut kernel).cast_const();
            manager.register_io_wait(kernel_ptr).unwrap();
            if timed_out {
                // Arm only after the readiness filter is live. Expiry during
                // registration would queue a local result ahead of the file.
                manager
                    .register_timer(kernel_ptr, Duration::from_millis(1))
                    .unwrap();
                assert_eq!(
                    manager.wait_for_io(Some(Duration::from_secs(2))),
                    WaitResult::IoCompleted
                );
                assert!(manager.buffered_events[0].filter == EventFilter::EVFILT_TIMER);
            } else {
                // Leave the ready event in the kernel.
                pipe.write_byte();
            }

            // Model a file task that immediately queues its next operation.
            let mut file = IOOperationFuture::test_read(None, WaitDeadlines::default());
            file.park(Box::pin(StubRuntime));
            let file_ptr = ptr::from_mut(&mut file).cast_const();
            manager.register_io_wait(file_ptr).unwrap();
            assert_eq!(manager.completed_io().unwrap().1, file_ptr);
            assert_eq!(file.take_io_result_for_test().unwrap(), 1);

            file.park(Box::pin(StubRuntime));
            let file_ptr = ptr::from_mut(&mut file).cast_const();
            manager.register_io_wait(file_ptr).unwrap();
            assert_eq!(manager.completed_io().unwrap().1, kernel_ptr);
            let result = kernel.take_io_result_for_test();
            if timed_out {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                assert_eq!(result.unwrap(), 1);
            }
            assert_eq!(manager.completed_io().unwrap().1, file_ptr);
            assert!(!manager.has_active_io());
        }
    }

    #[test]
    fn registration_result_is_pending_without_filters_or_reactor_timer() {
        for expired in [true, false] {
            let mut manager = KqueueIOManager::try_new().unwrap();
            let timeout = if expired {
                IOTimeout::at_time(SystemTime::UNIX_EPOCH)
            } else {
                IOTimeout::Duration(Duration::from_secs(60))
            };
            let mut file =
                IOOperationFuture::test_read(None, WaitDeadlines::resolve(&Some(timeout)));
            file.park(Box::pin(StubRuntime));
            let wait = ptr::from_mut(&mut file).cast_const();
            manager.register_io_wait(wait).unwrap();
            assert!(manager.has_active_io());
            assert!(manager.next_event().is_none());
            assert_eq!(manager.completed_io().unwrap().1, wait);
            assert!(!file.deadlines().is_empty());
            assert!(file.reactor_deadlines().is_empty());
            let result = file.take_io_result_for_test();
            if expired {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                assert_eq!(result.unwrap(), 1);
            }
            assert!(!manager.has_active_io());
            assert!(manager.completed_io().is_none());
        }
    }

    fn dual_clock_read(pipe: &Pipe, cutoff: Instant, wall_end: SystemTime) -> IOOperationFuture {
        let deadlines =
            WaitDeadlines::for_datagram(Some(IODeadline::Absolute(wall_end)), Some(cutoff))
                .unwrap();
        IOOperationFuture::test_read(read_event(pipe.read.as_raw_fd()), deadlines)
    }

    #[test]
    fn dual_clock_dispatch_checks_each_limit_before_readiness() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let cutoff = now + Duration::from_secs(60);
        let end = wall + Duration::from_secs(60);
        for (at, clock, expired) in [(cutoff, wall, true), (now, end, true), (now, wall, false)] {
            let pipe = Pipe::new();
            let mut read = dual_clock_read(&pipe, cutoff, end);
            let mut manager = KqueueIOManager::try_new().unwrap();
            read.park(Box::pin(StubRuntime));
            let wait = ptr::from_mut(&mut read).cast_const();
            manager.register_io_wait(wait).unwrap();
            pipe.write_byte();
            assert_eq!(
                manager.wait_for_io(Some(Duration::from_secs(1))),
                WaitResult::IoCompleted
            );
            assert_eq!(manager.dispatch(|| at, || clock).unwrap().1, wait);
            let result = read.take_io_result_for_test();
            if expired {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                assert_eq!(result.unwrap(), 1);
            }
            assert!(!manager.has_active_io());
            assert!(manager.completed_io().is_none());
        }
    }

    #[test]
    fn dual_clock_cancellation_retires_queued_readiness_once() {
        let pipe = Pipe::new();
        let budget = Duration::from_secs(60);
        let mut read = dual_clock_read(&pipe, Instant::now() + budget, SystemTime::now() + budget);
        let mut manager = KqueueIOManager::try_new().unwrap();
        read.park(Box::pin(StubRuntime));
        let wait = ptr::from_mut(&mut read).cast_const();
        manager.register_io_wait(wait).unwrap();
        assert!(read.deadlines().monotonic.is_some() && read.deadlines().absolute.is_some());
        assert_eq!(read.reactor_deadlines(), read.deadlines());
        pipe.write_byte();
        assert_eq!(
            manager.wait_for_io(Some(Duration::from_secs(1))),
            WaitResult::IoCompleted
        );
        manager.cancel_io_wait(wait).unwrap();
        assert_eq!(manager.completed_io().unwrap().1, wait);
        assert_eq!(
            read.take_io_result_for_test().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(manager.buffered_events.is_empty());
        assert!(!manager.has_active_io());
    }

    #[test]
    fn completed_connect_survives_expiry_before_registration() {
        use crate::reactor::Reactor;
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut event = read_event(socket.as_raw_fd());
            event.filter = EventFilter::EVFILT_WRITE;
            // Model a delay after the syscall completed but before the
            // first poll. Exercise both handoff checks and timer setup.
            let expired = Some(IOTimeout::at_time(SystemTime::UNIX_EPOCH));
            IOOperationFuture::connect_completion(event, WaitDeadlines::resolve(&expired))
                .await
                .unwrap();
            assert!(socket.take_error().unwrap().is_none());
            assert_eq!(socket.peer_addr().unwrap(), addr);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn absolute_udp_send_rechecks_wall_time_at_dispatch() {
        use crate::cooperative_io::io_operation::IOOperation;
        use crate::cooperative_io::io_operation_future::IOCallback;

        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let budget = Duration::from_secs(60);
        for forward in [true, false] {
            let mut manager = KqueueIOManager::try_new().unwrap();
            let mut event = read_event(socket.as_raw_fd());
            event.filter = EventFilter::EVFILT_WRITE;
            let wall = SystemTime::now();
            let end = wall + budget;
            // Only the callback can produce Ok(1). No datagram is needed.
            let operation = IOOperation::udp_send(event, IOCallback::stub(|_| Ok(1)));
            let mut send = IOOperationFuture::prepare(
                operation,
                WaitDeadlines::resolve(&Some(IOTimeout::at_time(end))),
            );
            send.park(Box::pin(StubRuntime));
            let wait = ptr::from_mut(&mut send).cast_const();
            manager.register_io_wait(wait).unwrap();
            assert_eq!(send.deadlines().absolute, Some(end));
            assert_eq!(send.reactor_deadlines(), send.deadlines());
            assert_eq!(
                manager.wait_for_io(Some(Duration::from_secs(2))),
                WaitResult::IoCompleted
            );
            // Jump past the wall deadline immediately, or move wall time
            // back while the original projected interval elapses.
            let (now, stepped) = if forward {
                (Instant::now(), end + budget)
            } else {
                (Instant::now() + budget, wall - budget)
            };
            assert_eq!(manager.dispatch(|| now, || stepped).unwrap().1, wait);
            let result = send.take_io_result_for_test();
            if forward {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                assert_eq!(result.unwrap(), 1);
            }
            assert!(!manager.has_active_io());
            assert!(manager.completed_io().is_none());
        }
    }

    fn dispatch_late_connect(addr: std::net::SocketAddr) -> socket2::Socket {
        use socket2::{Domain, Protocol, SockAddr, Socket, Type};

        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        socket.set_nonblocking(true).unwrap();
        if let Err(err) = socket.connect(&SockAddr::from(addr)) {
            assert_eq!(err.raw_os_error(), Some(libc::EINPROGRESS));
        }
        let mut event = read_event(socket.as_raw_fd());
        event.filter = EventFilter::EVFILT_WRITE;
        let budget = Duration::from_secs(60);
        let mut connect = IOOperationFuture::connect_completion(
            event,
            WaitDeadlines::resolve(&Some(IOTimeout::Duration(budget))),
        );
        let mut manager = KqueueIOManager::try_new().unwrap();
        connect.park(Box::pin(StubRuntime));
        let wait = ptr::from_mut(&mut connect).cast_const();
        if let Err(error) = manager.register_io_wait(wait) {
            connect.take_future_runtime().unwrap();
            panic!("connect registration failed: {error}");
        }
        let result = manager.wait_for_io(Some(Duration::from_secs(2)));
        let writable = manager
            .buffered_events
            .front()
            .is_some_and(|event| event.filter == EventFilter::EVFILT_WRITE);
        let late = Instant::now() + budget;
        let completion = manager.dispatch(|| late, SystemTime::now);
        // Detach the parked owner before an assertion can unwind the fixture.
        if completion.is_none() {
            drop(manager.drain_terminated_io(Instant::now() + Duration::from_secs(1)));
        }
        assert_eq!(result, WaitResult::IoCompleted);
        assert!(writable);
        assert!(connect.reactor_deadlines().is_empty());
        assert!(connect.deadlines().monotonic.is_some());
        assert_eq!(completion.unwrap().1, wait);
        connect.take_io_result_for_test().unwrap();
        assert!(manager.buffered_events.is_empty());
        assert!(!manager.has_active_io());
        assert!(manager.completed_io().is_none());
        socket
    }

    #[test]
    fn buffered_connect_completion_survives_late_dispatch() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = dispatch_late_connect(addr);
        assert!(socket.take_error().unwrap().is_none());
        assert_eq!(socket.peer_addr().unwrap().as_socket(), Some(addr));
    }

    #[test]
    fn buffered_connect_refusal_survives_late_dispatch() {
        // On macOS a bound, non-listening socket can leave the SYN pending.
        // Release the OS-assigned port so loopback returns a refusal.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let socket = dispatch_late_connect(addr);
        let error = socket.take_error().unwrap().expect("missing SO_ERROR");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn buffered_readiness_cannot_start_io_after_expiry() {
        let budget = Duration::from_secs(60);
        for timeout in [
            IOTimeout::Duration(budget),
            IOTimeout::from_duration(budget),
        ] {
            let mut manager = KqueueIOManager::try_new().unwrap();
            let pipe = Pipe::new();
            let mut read = new_read_wait(pipe.read.as_raw_fd(), Some(timeout));
            let original = read.deadlines();
            read.park(Box::pin(StubRuntime));
            let wait = ptr::from_mut(&mut read).cast_const();
            manager.register_io_wait(wait).unwrap();
            assert!(read.reactor_deadlines().is_empty());
            assert!(read.deadlines().absolute.is_none());
            let end = read.deadlines().monotonic.unwrap();
            if let Some(original_end) = original.monotonic {
                assert_eq!(end, original_end);
            } else {
                assert!(end > Instant::now());
            }
            pipe.write_byte();
            assert_eq!(
                manager.wait_for_io(Some(Duration::from_secs(1))),
                WaitResult::IoCompleted
            );
            assert_eq!(manager.buffered_events.len(), 1);
            assert!(manager.buffered_events[0].filter == EventFilter::EVFILT_READ);
            // Only readiness is queued. Advance the dispatch clock without
            // delivering a timer event. The read stub would return Ok(1).
            assert_eq!(
                manager
                    .dispatch(|| end, || SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .1,
                wait
            );
            assert_eq!(
                read.take_io_result_for_test().unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(!manager.has_active_io());
            assert!(manager.completed_io().is_none());
        }
    }

    #[test]
    fn expiry_at_timer_setup_beats_queued_readiness_and_retries_cleanup() {
        let mut manager = KqueueIOManager::try_new().unwrap();
        let pipe = Pipe::new();
        pipe.write_byte();
        // Enter the manager directly to model expiry after the reactor's
        // pre-check. The first deadline sample follows EVFILT_READ setup.
        let mut read = new_read_wait(
            pipe.read.as_raw_fd(),
            Some(IOTimeout::Duration(Duration::ZERO)),
        );
        read.park(Box::pin(StubRuntime));
        let wait = ptr::from_mut(&mut read).cast_const();
        manager.register_io_wait(wait).unwrap();
        assert_eq!(manager.completed.front(), Some(&wait));
        manager.fail_delete = Some(EventFilter::EVFILT_READ);
        assert!(manager.completed_io().is_none());
        assert!(manager.has_active_io());
        assert_eq!(manager.completed_io().unwrap().1, wait);
        assert_eq!(
            read.take_io_result_for_test().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(read.reactor_deadlines().is_empty());
        assert!(!manager.has_active_io());
        assert!(manager.completed_io().is_none());
    }

    #[test]
    fn timer_registration_error_survives_failed_readiness_cleanup() {
        let mut manager = KqueueIOManager::try_new().unwrap();
        let pipe = Pipe::new();
        let dropped = Arc::new(AtomicBool::new(false));
        // Reach the injected registration error even after a setup pause.
        let mut read = new_read_wait(
            pipe.read.as_raw_fd(),
            Some(IOTimeout::Duration(Duration::MAX)),
        );
        read.park(test_future_runtime(Arc::clone(&dropped)));
        let wait = ptr::from_mut(&mut read).cast_const();
        manager.fail_timer_registration = true;
        manager.register_io_wait(wait).unwrap();
        manager.fail_delete = Some(EventFilter::EVFILT_READ);
        assert!(manager.completed_io().is_none());
        assert!(manager.has_active_io());
        assert!(!dropped.load(Ordering::Acquire));

        // The filter is still installed. Its event cannot run the callback
        // or replace the original registration error with a successful read.
        pipe.write_byte();
        assert_eq!(
            manager.wait_for_io(Some(Duration::from_secs(1))),
            WaitResult::IoCompleted
        );
        assert_eq!(manager.completed_io().unwrap().1, wait);
        assert!(dropped.load(Ordering::Acquire));
        assert!(read.reactor_deadlines().is_empty());
        assert_eq!(
            read.take_io_result_for_test().unwrap_err().raw_os_error(),
            Some(libc::ENOMEM)
        );
        assert!(manager.buffered_events.is_empty());
        assert!(!manager.has_active_io());
        assert!(manager.completed_io().is_none());
    }

    #[test]
    fn failed_delete_retains_the_result_and_allows_sibling_delivery() {
        for filter in [EventFilter::EVFILT_READ, EventFilter::EVFILT_TIMER] {
            let mut manager = KqueueIOManager::try_new().unwrap();
            let first = Pipe::new();
            let other = Pipe::new();
            let dropped = Arc::new(AtomicBool::new(false));
            let mut a = new_read_wait(
                first.read.as_raw_fd(),
                Some(IOTimeout::from_duration(Duration::from_secs(10))),
            );
            let mut b = new_read_wait(other.read.as_raw_fd(), None);
            a.park(test_future_runtime(Arc::clone(&dropped)));
            b.park(Box::pin(StubRuntime));
            let a_ptr = ptr::from_mut(&mut a).cast_const();
            let b_ptr = ptr::from_mut(&mut b).cast_const();
            manager.register_io_wait(a_ptr).unwrap();
            manager.register_io_wait(b_ptr).unwrap();

            manager.fail_delete = Some(filter);
            first.write_byte();
            assert_eq!(
                manager.wait_for_io(Some(Duration::from_secs(1))),
                WaitResult::IoCompleted
            );
            assert!(manager.completed_io().is_none());
            assert!(!dropped.load(Ordering::Acquire));
            assert_eq!(manager.completed.front(), Some(&a_ptr));
            manager.fail_delete = Some(filter);
            other.write_byte();
            assert_eq!(manager.completed_io().unwrap().1, b_ptr);
            assert!(manager.has_active_io());
            assert_eq!(manager.completed_io().unwrap().1, a_ptr);
            assert!(dropped.load(Ordering::Acquire));
            assert!(!manager.has_active_io());
            assert!(manager.completed_io().is_none());
        }
    }

    #[test]
    fn repeated_readiness_cannot_delay_delivery_past_one_batch() {
        let mut manager = KqueueIOManager::try_new().unwrap();
        let first = Pipe::new();
        let other = Pipe::new();
        let mut a = new_read_wait(first.read.as_raw_fd(), None);
        let mut b = new_read_wait(other.read.as_raw_fd(), None);
        a.park(Box::pin(StubRuntime));
        b.park(Box::pin(StubRuntime));
        let a_ptr = ptr::from_mut(&mut a).cast_const();
        let b_ptr = ptr::from_mut(&mut b).cast_const();
        manager.register_io_wait(a_ptr).unwrap();
        manager.register_io_wait(b_ptr).unwrap();

        // Keep the first filter live with its result already saved.
        manager.fail_delete = Some(EventFilter::EVFILT_READ);
        first.write_byte();
        assert_eq!(
            manager.wait_for_io(Some(Duration::from_secs(1))),
            WaitResult::IoCompleted
        );
        let repeated = *manager.buffered_events.front().unwrap();
        assert!(manager.completed_io().is_none());
        assert_eq!(manager.completed.front(), Some(&a_ptr));

        // Model repeated edges ahead of a real sibling event. The sibling
        // marks how far admission got before retrying the first deletion.
        other.write_byte();
        assert_eq!(
            manager.wait_for_io(Some(Duration::from_secs(1))),
            WaitResult::IoCompleted
        );
        for _ in 0..=WAIT_EVENT_BATCH {
            manager.buffered_events.push_front(repeated);
        }
        assert_eq!(manager.completed_io().unwrap().1, a_ptr);
        assert_eq!(manager.buffered_events.len(), 1);
        let sibling = manager.buffered_events[0].udata.cast::<IOOperationFuture>();
        assert_eq!(sibling.cast_const(), b_ptr);
        assert_eq!(manager.completed_io().unwrap().1, b_ptr);
        assert!(!manager.has_active_io());
        assert!(manager.completed_io().is_none());
    }

    #[test]
    fn terminal_drain_unregisters_and_returns_pending_runtime() {
        let mut manager = KqueueIOManager::try_new().unwrap();
        let pipe = Pipe::new();
        let dropped = Arc::new(AtomicBool::new(false));
        let mut io_wait_future = new_read_wait(pipe.read.as_raw_fd(), None);
        io_wait_future.park(test_future_runtime(Arc::clone(&dropped)));
        let io_wait_future_ptr = ptr::from_mut(&mut io_wait_future).cast_const();

        manager.register_io_wait(io_wait_future_ptr).unwrap();
        let runtimes =
            manager.drain_terminated_io(crate::cooperative_io::io_manager::terminal_io_deadline());

        assert!(!manager.has_active_io());
        assert!(manager.pending_io_futures.is_empty());
        assert_eq!(runtimes.len(), 1);
        drop(runtimes);
        assert!(dropped.load(Ordering::Acquire));
    }

    // Arm a real one-shot timer after readiness registration. The kernel
    // may deliver the two notifications together or in separate reaps.
    // Keep both buffered until the test calls completed_io.
    fn buffer_siblings(
        manager: &mut KqueueIOManager,
        wait: *const IOOperationFuture,
        readiness: EventFilter,
    ) {
        manager
            .register_timer(wait, Duration::from_millis(1))
            .unwrap();
        let bound = Some(Duration::from_secs(2));
        assert_eq!(manager.wait_for_io(bound), WaitResult::IoCompleted);
        if manager.buffered_events.len() == 1 {
            // wait_for_io returns immediately while its buffer is nonempty.
            let first = manager.buffered_events.pop_front().unwrap();
            assert_eq!(manager.wait_for_io(bound), WaitResult::IoCompleted);
            manager.buffered_events.push_front(first);
        }
        let events = &manager.buffered_events;
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|e| e.udata.cast::<IOOperationFuture>().cast_const() == wait)
        );
        assert!(events.iter().any(|e| e.filter == readiness));
        assert!(events.iter().any(|e| e.filter == EventFilter::EVFILT_TIMER));
    }

    #[test]
    fn connect_timer_and_writability_follow_dispatch_order() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        for timer_first in [true, false] {
            let socket = std::net::TcpStream::connect_timeout(
                &listener.local_addr().unwrap(),
                Duration::from_secs(2),
            )
            .unwrap();
            socket.set_nonblocking(true).unwrap();
            let mut manager = KqueueIOManager::try_new().unwrap();
            let mut event = read_event(socket.as_raw_fd());
            event.filter = EventFilter::EVFILT_WRITE;
            let mut connect =
                IOOperationFuture::connect_completion(event, WaitDeadlines::default());
            connect.park(Box::pin(StubRuntime));
            let wait = ptr::from_mut(&mut connect).cast_const();
            manager.register_io_wait(wait).unwrap();
            buffer_siblings(&mut manager, wait, EventFilter::EVFILT_WRITE);
            if (manager.buffered_events[0].filter == EventFilter::EVFILT_TIMER) != timer_first {
                manager.buffered_events.swap(0, 1);
            }
            assert_eq!(manager.completed_io().unwrap().1, wait);
            let result = connect.take_io_result_for_test();
            if timer_first {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            } else {
                result.unwrap();
                assert!(socket.take_error().unwrap().is_none());
            }
            assert!(manager.buffered_events.is_empty());
            assert!(!manager.has_active_io());
            assert!(manager.completed_io().is_none());
        }
    }

    /// Module invariant 5 regression. Delivery must purge the sibling
    /// notification before the parked task can free its operation.
    #[test]
    fn delivery_purges_buffered_sibling_events() {
        let mut manager = KqueueIOManager::try_new().unwrap();
        let pipe = Pipe::new();

        let mut io_wait_future = new_read_wait(pipe.read.as_raw_fd(), None);
        io_wait_future.park(Box::pin(StubRuntime));
        let io_wait_future_ptr = ptr::from_mut(&mut io_wait_future).cast_const();

        manager.register_io_wait(io_wait_future_ptr).unwrap();
        assert!(manager.has_active_io());

        pipe.write_byte();
        buffer_siblings(&mut manager, io_wait_future_ptr, EventFilter::EVFILT_READ);

        let (_runtime, delivered_ptr) = manager.completed_io().expect("one delivery");
        assert_eq!(delivered_ptr, io_wait_future_ptr);
        assert!(
            manager.buffered_events.is_empty(),
            "delivery must purge the buffered sibling (module invariant 5)"
        );
        assert!(!manager.has_active_io());

        assert!(
            manager.completed_io().is_none(),
            "the purged sibling must never be delivered"
        );
    }

    /// A wake that lands while the reactor is awake stays pending in the
    /// kqueue until `completed_io`'s poll reaps it; it must be skipped, not
    /// interpreted as a completion (its `udata` is null — module invariant 2).
    #[test]
    fn completed_io_skips_stale_wake_events() {
        let mut manager = KqueueIOManager::try_new().unwrap();
        let pipe = Pipe::new();

        // A registered-but-quiet wait keeps the pending list nonempty so the scenario
        // matches the reactor's gate for calling completed_io at all.
        let mut io_wait_future = new_read_wait(pipe.read.as_raw_fd(), None);
        io_wait_future.park(Box::pin(StubRuntime));
        let io_wait_future_ptr = ptr::from_mut(&mut io_wait_future).cast_const();
        manager.register_io_wait(io_wait_future_ptr).unwrap();

        manager.wake();

        assert!(manager.completed_io().is_none());
        assert!(
            manager.has_active_io(),
            "the wake must not consume real I/O"
        );

        pipe.write_byte();
        let (_runtime, completed) = manager.completed_io().expect("readable pipe must complete");
        assert_eq!(completed, io_wait_future_ptr);
        assert!(!manager.has_active_io());
    }

    /// A wake posted before the sleep must end it immediately — kqueue's
    /// atomic collect-pending-then-block is what closes the reactor's
    /// store-flag/recheck handshake against lost wakeups.
    #[test]
    fn wake_before_wait_prevents_blocking() {
        let mut manager = KqueueIOManager::try_new().unwrap();

        manager.wake();

        let start = Instant::now();
        let result = manager.wait_for_io(Some(Duration::from_secs(5)));
        assert_eq!(result, WaitResult::Woken);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "pre-posted wake was lost: wait blocked for the full timeout"
        );
    }

    /// With nothing pending the wait must block for the requested bound and
    /// report the timeout.
    #[test]
    fn wait_times_out_when_idle() {
        let mut manager = KqueueIOManager::try_new().unwrap();

        let start = Instant::now();
        let result = manager.wait_for_io(Some(Duration::from_millis(30)));

        assert_eq!(result, WaitResult::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(25));
    }
}
