//! [`WaitDeadlines`] resolves at most one deadline per clock for each wait.
//! A tracked datagram can pair a monotonic cutoff with a wall deadline.
//! The reactor indexes the clocks separately so a wall-clock adjustment
//! only affects absolute waits.

use super::io_operation_future::IOOperationFuture;
use super::io_timeout::{IODeadline, IOTimeout};
use starfish_core::data_structures::Treap;
use std::time::{Duration, Instant, SystemTime};

type Operation = *const IOOperationFuture;

/// Resolved once per wait. A clock with no deadline has no timer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WaitDeadlines {
    pub(super) monotonic: Option<Instant>,
    pub(super) absolute: Option<SystemTime>,
}

impl WaitDeadlines {
    /// Resolve at I/O preparation, when a fresh duration starts running.
    pub(super) fn resolve(timeout: &Option<IOTimeout>) -> Self {
        Self::new(*timeout, None)
    }

    /// A standalone wall deadline is valid. An additional wall deadline
    /// accompanies a running monotonic cutoff on a tracked datagram.
    pub(super) fn new(timeout: Option<IOTimeout>, additional_absolute: Option<SystemTime>) -> Self {
        assert!(
            additional_absolute.is_none() || matches!(timeout, Some(IOTimeout::Monotonic { .. })),
            "a wall limit requires a monotonic primary"
        );
        match timeout.map(|t| IODeadline::for_wait(t, Instant::now())) {
            Some(IODeadline::Relative {
                started_at,
                duration,
            }) => Self {
                // If even the capped interval cannot fit, expire immediately.
                monotonic: Some(started_at.checked_add(duration).unwrap_or(started_at)),
                absolute: additional_absolute,
            },
            Some(IODeadline::Absolute(end)) => Self {
                monotonic: None,
                absolute: Some(end),
            },
            None => Self::default(),
        }
    }

    /// Submission and completion share the same resolved deadlines.
    /// Only deadlines on the same clock can be compared.
    pub(super) fn for_datagram(
        caller: Option<IODeadline>,
        cutoff: Option<Instant>,
    ) -> std::io::Result<Self> {
        let timeout = caller.map(IODeadline::remaining_io_timeout).transpose()?;
        let caller = Self::resolve(&timeout);
        let Some(end) = cutoff else {
            return Ok(caller);
        };
        let now = Instant::now();
        if end <= now {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        // Compare the resolved deadline so a future start cannot extend the
        // caller's budget. Both the clamp and the projection cap apply first.
        if caller.monotonic.is_some_and(|deadline| deadline <= end) {
            return Ok(caller);
        }
        let limit = IOTimeout::Monotonic {
            started_at: now,
            duration: end - now,
        };
        Ok(Self::new(Some(limit), caller.absolute))
    }

    pub(crate) fn is_empty(self) -> bool {
        self.monotonic.is_none() && self.absolute.is_none()
    }

    pub(super) fn has_elapsed(
        self,
        now: impl FnOnce() -> Instant,
        wall: impl FnOnce() -> SystemTime,
    ) -> bool {
        self.monotonic.is_some_and(|end| now() >= end)
            || self.absolute.is_some_and(|end| wall() >= end)
    }
}

/// Timer entries borrow the manager's key. Removing a timer only requests
/// cancellation. The manager still owns the parked runtime until completion.
#[derive(Default)]
pub(crate) struct IODeadlines {
    relative: Treap<Operation, (), Instant>,
    absolute: Treap<Operation, (), SystemTime>,
}

impl IODeadlines {
    pub(crate) fn insert(&mut self, key: Operation, deadlines: WaitDeadlines) {
        if let Some(end) = deadlines.monotonic {
            self.relative.insert(key, (), end);
        }
        if let Some(end) = deadlines.absolute {
            self.absolute.insert(key, (), end);
        }
    }

    pub(crate) fn retry_cancel(&mut self, key: Operation, now: Instant) {
        let retry = now.checked_add(Duration::from_millis(1)).unwrap_or(now);
        self.relative.insert(key, (), retry);
    }

    pub(crate) fn remove(&mut self, key: Operation) {
        // A refused cancellation can add a monotonic retry even for an
        // absolute wait.
        self.relative.remove(&key);
        self.absolute.remove(&key);
    }

    pub(crate) fn pop_expired(
        &mut self,
        now: impl FnOnce() -> Instant,
        wall: impl FnOnce() -> SystemTime,
    ) -> Option<Operation> {
        // Keep clock reads off the hot path when no timers are armed.
        if let Some((&key, _, &end)) = self.relative.get_min_priority_node()
            && end <= now()
        {
            // One cancellation consumes both constraints, including on a tie.
            self.remove(key);
            return Some(key);
        }
        if let Some((&key, _, &end)) = self.absolute.get_min_priority_node()
            && end <= wall()
        {
            self.remove(key);
            return Some(key);
        }
        None
    }

    pub(crate) fn next_wait(
        &self,
        now: impl FnOnce() -> Instant,
        wall: impl FnOnce() -> SystemTime,
    ) -> Option<Duration> {
        let relative = self
            .relative
            .get_min_priority_node()
            .map(|(_, _, end)| end.saturating_duration_since(now()));
        let absolute = self
            .absolute
            .get_min_priority_node()
            .map(|(_, _, end)| end.duration_since(wall()).unwrap_or_default());
        relative.into_iter().chain(absolute).min()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::super::io_timeout::MAX_IO_TIMEOUT;
    use super::*;

    #[test]
    fn handoffs_keep_the_original_deadline_through_io_preparation() {
        let start = Instant::now();
        let budget = Duration::from_secs(60);
        let deadline = IODeadline::capture(IOTimeout::Duration(budget), start);
        let handoff = deadline.remaining_io_timeout().unwrap();
        // Model a layer that starts work well after it received the timeout.
        let later = start + Duration::from_secs(20);
        let nested = IODeadline::capture(handoff, later);
        assert_eq!(nested, deadline);
        let transport = nested.remaining_io_timeout().unwrap();
        assert_eq!(IODeadline::for_wait(transport, later), deadline);
        let op = IOOperationFuture::new_for_test(&Some(transport));
        assert_eq!(op.deadlines().monotonic, Some(start + budget));
        let mut timers = IODeadlines::default();
        timers.insert(&op, op.deadlines());
        assert_eq!(
            timers.next_wait(|| later, || unreachable!()),
            Some(Duration::from_secs(40))
        );
        assert_eq!(
            timers.pop_expired(|| start + budget, || unreachable!()),
            Some(&op as *const _)
        );
    }

    #[test]
    fn expired_handoff_finishes_without_registering_io() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        for timeout in [
            IOTimeout::Duration(Duration::ZERO),
            IOTimeout::monotonic(Duration::ZERO),
            IOTimeout::at_time(SystemTime::UNIX_EPOCH),
        ] {
            let mut op = std::pin::pin!(IOOperationFuture::new_for_test(&Some(timeout)));
            assert!(matches!(
                op.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Err(error)) if error.kind() == std::io::ErrorKind::TimedOut
            ));
        }
    }

    #[test]
    fn completed_io_wins_even_if_the_deadline_passed_before_delivery() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let timeout = IOTimeout::at_time(SystemTime::UNIX_EPOCH);
        let mut op = std::pin::pin!(IOOperationFuture::new_for_test(&Some(timeout)));
        op.set_io_result(Ok(3));
        assert!(matches!(
            op.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(3))
        ));
    }

    #[test]
    fn prepared_operation_charges_time_before_registration_on_its_original_clock() {
        let budget = Duration::from_secs(5);
        let before = Instant::now();
        let op = IOOperationFuture::new_for_test(&Some(IOTimeout::Duration(budget)));
        let deadline = op.deadlines();
        let started_at = deadline.monotonic.unwrap() - budget;
        assert!((before..=Instant::now()).contains(&started_at));
        let mut timers = IODeadlines::default();
        let registered = started_at + Duration::from_secs(2);
        timers.insert(&op, deadline);
        assert_eq!(
            timers.next_wait(|| registered, || unreachable!()),
            Some(Duration::from_secs(3))
        );
        let wall = SystemTime::now();
        let absolute = IOOperationFuture::new_for_test(&Some(IOTimeout::AbsoluteTime(wall)));
        assert_eq!(absolute.deadlines().absolute, Some(wall));
        assert_eq!(absolute.deadlines().monotonic, None);
    }

    #[test]
    fn completion_disarms_retry_before_the_operation_key_can_be_reused() {
        let mut timers = IODeadlines::default();
        let key = std::ptr::dangling();
        let wall = SystemTime::now();
        for deadline in [
            WaitDeadlines::resolve(&Some(IOTimeout::at_time(wall))),
            WaitDeadlines::resolve(&Some(IOTimeout::monotonic(Duration::ZERO))),
        ] {
            let now = Instant::now();
            timers.insert(key, deadline);
            assert_eq!(timers.pop_expired(|| now, || wall), Some(key));
            timers.retry_cancel(key, now);
            assert_eq!(
                timers.next_wait(|| now, || unreachable!()),
                Some(Duration::from_millis(1))
            );
            timers.remove(key);
            let new_wait =
                WaitDeadlines::resolve(&Some(IOTimeout::at_time(wall + Duration::from_secs(10))));
            timers.insert(key, new_wait);
            assert_eq!(
                timers.pop_expired(|| now + Duration::from_secs(1), || wall),
                None
            );
            timers.remove(key);
        }
    }

    #[test]
    fn oversized_budget_is_bounded_before_timer_registration() {
        let mut waits = IODeadlines::default();
        let start = Instant::now();
        let deadline = WaitDeadlines::resolve(&Some(IOTimeout::Monotonic {
            started_at: start,
            duration: Duration::MAX,
        }));
        waits.insert(std::ptr::dangling(), deadline);
        assert_eq!(
            waits.next_wait(|| start, SystemTime::now),
            Some(MAX_IO_TIMEOUT)
        );
        assert_eq!(waits.pop_expired(|| start, SystemTime::now), None);
    }

    #[test]
    fn parked_io_observes_wall_clock_steps_only_for_absolute_deadlines() {
        let mut waits = IODeadlines::default();
        let first: Operation = std::ptr::dangling();
        let second = first.wrapping_add(1);
        let start = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let budget = Duration::from_secs(5);
        let relative = WaitDeadlines::resolve(&Some(IOTimeout::Monotonic {
            started_at: start,
            duration: budget,
        }));
        let absolute = WaitDeadlines::resolve(&Some(IOTimeout::at_time(wall + budget)));
        waits.insert(first, relative);
        waits.insert(second, absolute);
        let earlier = || wall - budget;
        let later = || wall + budget;
        assert_eq!(waits.next_wait(|| start, earlier), Some(budget));
        assert_eq!(waits.next_wait(|| start, later), Some(Duration::ZERO));
        assert_eq!(waits.pop_expired(|| start, later), Some(second));
        assert_eq!(waits.pop_expired(|| start, later), None);
        assert_eq!(waits.pop_expired(|| start + budget, earlier), Some(first));
        assert_eq!(waits.pop_expired(|| start + budget, earlier), None);
        waits.insert(first, relative);
        waits.insert(second, absolute);
        waits.remove(first);
        assert_eq!(waits.next_wait(|| start, earlier), Some(2 * budget));
        waits.remove(second);
        assert_eq!(waits.next_wait(|| start, later), None);
    }
}
