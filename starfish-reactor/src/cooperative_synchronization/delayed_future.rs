//! Cooperative sleep and delayed execution.
//!
//! Provides `DelayedFuture` and cooperative sleep functions, allowing tasks to
//! yield to the reactor until a monotonic deadline without blocking the thread.
//! Dropping a polled delay clears its matching scheduler reason so select-style
//! poll-then-drop paths cannot leave the surrounding task parked on a stale timer.
//! Shutdown-aware delays are reactivated during terminal lifecycle shutdown and
//! report interruption instead of leaving protocol cleanup parked until teardown.

use std::{
    future::Future,
    pin::Pin,
    ptr,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use crate::reactor::{Reactor, ScheduleReason};

pub struct DelayedFuture {
    activate_at: Instant,
    interrupt_on_terminal_shutdown: bool,
}

impl DelayedFuture {
    fn new(activate_at: Instant, interrupt_on_terminal_shutdown: bool) -> Self {
        DelayedFuture {
            activate_at,
            interrupt_on_terminal_shutdown,
        }
    }

    fn poll_outcome(self: Pin<&mut Self>) -> Poll<bool> {
        if self.interrupt_on_terminal_shutdown
            && Reactor::with_local(Reactor::is_terminal_shutdown_requested)
        {
            return Poll::Ready(false);
        }

        let now = Instant::now();

        if now >= self.activate_at {
            Poll::Ready(true)
        } else {
            // Update the reactor with rescheduling reason.
            //
            let delayed_future_ptr = ptr::from_ref(self.as_ref().get_ref());
            Reactor::with_local(|reactor| {
                reactor.set_schedule_reason(ScheduleReason::DelayedWait {
                    delayed_future_ptr,
                    activate_at: self.activate_at,
                    interrupt_on_terminal_shutdown: self.interrupt_on_terminal_shutdown,
                });
            });

            Poll::Pending
        }
    }
}

impl Future for DelayedFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        self.poll_outcome().map(|_| ())
    }
}

struct InterruptibleDelayedFuture {
    delay: DelayedFuture,
}

impl Future for InterruptibleDelayedFuture {
    type Output = bool;

    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.delay).poll_outcome()
    }
}

impl Drop for DelayedFuture {
    fn drop(&mut self) {
        if Reactor::has_local_instance() {
            let delayed_future_ptr = ptr::from_ref(self);
            Reactor::with_local(|reactor| {
                reactor.clear_delayed_schedule_reason(delayed_future_ptr);
            });
        }
    }
}

// Pick a representable long delay even for Duration::MAX. The usual
// path needs only one checked addition.
fn wake_time(mut duration: Duration) -> Instant {
    let now = Instant::now();
    loop {
        if let Some(end) = now.checked_add(duration) {
            return end;
        }
        duration /= 2;
    }
}

/// Sleep for a monotonic interval. Durations outside the platform's
/// instant range are halved until the wake time can be represented.
#[inline]
pub async fn cooperative_sleep(duration: Duration) {
    DelayedFuture::new(wake_time(duration), false).await;
}

/// Sleep cooperatively, returning `false` when terminal reactor shutdown
/// interrupts the wait before its duration elapses.
///
/// Unlike [`cooperative_sleep`], an already-parked interruptible delay is
/// reactivated during terminal shutdown. Callers must treat `false` as a
/// terminal condition rather than retrying the same wait, which would otherwise
/// turn shutdown into a busy loop.
#[inline]
pub async fn cooperative_sleep_interruptible(duration: Duration) -> bool {
    cooperative_sleep_until_interruptible(wake_time(duration)).await
}

/// Sleep until the original monotonic deadline. Returns `false` on terminal
/// reactor shutdown, including when shutdown was requested before polling.
#[inline]
pub async fn cooperative_sleep_until_interruptible(activate_at: Instant) -> bool {
    InterruptibleDelayedFuture {
        delay: DelayedFuture::new(activate_at, true),
    }
    .await
}
