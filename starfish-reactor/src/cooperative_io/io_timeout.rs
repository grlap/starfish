//! I/O timeout specification for async operations.
//!
//! `IOTimeout` specifies a fresh relative wait, a running monotonic budget
//! or a wall-clock deadline for requesting I/O cancellation.
//! [`IODeadline`] preserves the original clock and budget across handoffs.
//! The backend must still complete pending I/O before its buffers can be released.

use std::io;
use std::time::{Duration, Instant, SystemTime};

/// I/O cancellation policy. Wrappers should forward a supplied timeout
/// unchanged when several operations share a running budget.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum IOTimeout {
    /// Relative wait. The reactor starts a monotonic clock when preparing
    /// each operation. A zero duration expires before submission, even when
    /// a socket is ready. Use [`IODeadline`] for a shared multi-operation budget.
    Duration(Duration),
    /// An already running relative wait. Obtain this from
    /// [`IODeadline::remaining_io_timeout`] to charge handoff delays too.
    /// A future `started_at` is clamped to the time of capture.
    Monotonic {
        started_at: Instant,
        duration: Duration,
    },
    /// A deadline on the system clock. See [`IOTimeout::at_time`].
    AbsoluteTime(SystemTime),
}

impl IOTimeout {
    /// Start a monotonic budget now. Passing it to multiple I/O operations
    /// charges every wait and any delays between them to the same budget.
    pub fn monotonic(duration: Duration) -> Self {
        Self::Monotonic {
            started_at: Instant::now(),
            duration,
        }
    }

    /// Capture an absolute deadline now. If the addition would overflow,
    /// use the reactor's 100-year projection, or expire immediately if
    /// even that is outside the platform clock range.
    pub fn from_duration(duration: Duration) -> Self {
        Self::Duration(duration).normalize()
    }

    /// Set a wall-clock cancellation deadline. Linux and Windows compare
    /// it to the wall clock on reactor turns. macOS does the same for
    /// UDP sends. Other kqueue waits use the interval at registration,
    /// which stays fixed through subsequent wall-clock changes.
    pub fn at_time(time: SystemTime) -> Self {
        Self::AbsoluteTime(time)
    }

    pub fn cancel_at_time(&self) -> SystemTime {
        match self {
            Self::Duration(_) | Self::Monotonic { .. } => {
                let now = SystemTime::now();
                now.checked_add(self.remaining_duration())
                    .or_else(|| now.checked_add(MAX_IO_TIMEOUT))
                    .unwrap_or(now)
            }
            Self::AbsoluteTime(time) => *time,
        }
    }

    /// Explicitly convert a fresh or running wait to a wall-clock deadline now.
    /// An existing absolute deadline is returned unchanged.
    ///
    /// This conversion makes the wait sensitive to system clock changes.
    /// For one monotonic wait, pass [`IOTimeout::Duration`] directly. For a
    /// shared budget, capture it once with [`IODeadline::capture`] and call
    /// [`IODeadline::remaining_io_timeout`] before each operation.
    pub fn normalize(self) -> Self {
        Self::AbsoluteTime(self.cancel_at_time())
    }

    /// Returns the remaining duration until the timeout expires.
    /// A fresh `Duration` returns its full length. Running waits subtract
    /// elapsed time on their original clock.
    pub fn remaining_duration(&self) -> Duration {
        match self {
            Self::Duration(duration) => *duration,
            Self::Monotonic {
                started_at,
                duration,
            } => duration.saturating_sub(started_at.elapsed()),
            Self::AbsoluteTime(time) => time
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::from_secs(0)),
        }
    }
}

/// Largest relative timeout projected into reactor I/O.
///
/// One hundred years remains representable by Windows FILETIME and Unix
/// `SystemTime` while keeping every lower-level wait bounded.
pub(super) const MAX_IO_TIMEOUT: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// An operation deadline that keeps its clock origin across I/O layers.
/// Relative budgets use monotonic time. Absolute deadlines follow the wall clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IODeadline {
    Relative {
        started_at: Instant,
        duration: Duration,
    },
    Absolute(SystemTime),
}

impl IODeadline {
    // Apply the per-wait ceiling before parking. A delay before registration
    // consumes the same capped budget on every backend, including kqueue.
    pub(super) fn for_wait(timeout: IOTimeout, now: Instant) -> Self {
        match Self::capture(timeout, now) {
            Self::Relative {
                started_at,
                duration,
            } => Self::Relative {
                started_at,
                duration: duration.min(MAX_IO_TIMEOUT),
            },
            absolute => absolute,
        }
    }

    /// Capture the clock origin of an operation that accepts an I/O timeout.
    /// A running budget keeps its original start time up to `now`. A future
    /// start cannot postpone the beginning of this operation's budget.
    pub fn capture(timeout: IOTimeout, now: Instant) -> Self {
        match timeout {
            IOTimeout::Duration(duration) => Self::Relative {
                started_at: now,
                duration,
            },
            IOTimeout::Monotonic {
                started_at,
                duration,
            } => Self::Relative {
                started_at: started_at.min(now),
                duration,
            },
            IOTimeout::AbsoluteTime(deadline) => Self::Absolute(deadline),
        }
    }

    /// Project this deadline onto the wall clock.
    ///
    /// Extremely large relative durations are valid API inputs. Their wall-clock
    /// projection is clamped while the outer operation retains the original
    /// monotonic deadline.
    pub fn as_system_time(
        self,
        now_instant: Instant,
        now_system: SystemTime,
    ) -> Option<SystemTime> {
        match self {
            Self::Relative {
                started_at,
                duration,
            } => now_system.checked_add(
                duration
                    .saturating_sub(now_instant.saturating_duration_since(started_at))
                    .min(MAX_IO_TIMEOUT),
            ),
            Self::Absolute(deadline) => Some(deadline),
        }
    }

    /// Whether the budget has expired at these clock readings.
    pub fn has_elapsed(self, now_instant: Instant, now_system: SystemTime) -> bool {
        match self {
            Self::Relative {
                started_at,
                duration,
            } => now_instant.saturating_duration_since(started_at) >= duration,
            Self::Absolute(deadline) => now_system >= deadline,
        }
    }

    /// Time left at these clock readings, or zero after expiry.
    pub fn remaining_duration(self, now_instant: Instant, now_system: SystemTime) -> Duration {
        match self {
            Self::Relative {
                started_at,
                duration,
            } => duration.saturating_sub(now_instant.saturating_duration_since(started_at)),
            Self::Absolute(deadline) => deadline
                .duration_since(now_system)
                .unwrap_or(Duration::ZERO),
        }
    }

    /// Get a timeout for the next operation on the original clock.
    /// Returns `TimedOut` if the budget has already elapsed. Call this
    /// before each wait. The returned timeout keeps the original start time
    /// even if the next layer prepares the operation later.
    pub fn remaining_io_timeout(self) -> io::Result<IOTimeout> {
        let now = Instant::now();
        let wall = SystemTime::now();
        if self.has_elapsed(now, wall) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(match self {
            Self::Relative {
                started_at,
                duration,
            } => IOTimeout::Monotonic {
                started_at,
                duration,
            },
            Self::Absolute(deadline) => IOTimeout::AbsoluteTime(deadline),
        })
    }

    /// Take a snapshot of the remaining budget at the supplied clock readings.
    ///
    /// The relative interval is capped at 100 years and starts anew on use.
    /// Use [`Self::remaining_io_timeout`] for handoffs that must include delays.
    pub fn as_io_timeout(self, now_instant: Instant, now_system: SystemTime) -> IOTimeout {
        match self {
            Self::Relative { .. } => {
                let remaining = self
                    .remaining_duration(now_instant, now_system)
                    .min(MAX_IO_TIMEOUT);
                IOTimeout::Duration(remaining)
            }
            Self::Absolute(deadline) => IOTimeout::AbsoluteTime(deadline),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::{IODeadline, IOTimeout, MAX_IO_TIMEOUT};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};

    #[test]
    fn monotonic_capture_cannot_start_after_preparation() {
        let start = Instant::now();
        let duration = Duration::from_secs(10);
        let now = start + Duration::from_secs(4);
        let wall = SystemTime::UNIX_EPOCH;
        for origin in [start, now, now + Duration::from_secs(60)] {
            let supplied = IOTimeout::Monotonic {
                started_at: origin,
                duration,
            };
            let captured = IODeadline::capture(supplied, now);
            let wait = IODeadline::for_wait(supplied, now);
            assert_eq!(captured, wait);
            let expected = if origin < now {
                Duration::from_secs(6)
            } else {
                duration
            };
            assert_eq!(wait.remaining_duration(now, wall), expected);
            assert!(wait.has_elapsed(now + expected, wall));
        }
    }

    #[test]
    fn wait_cap_applies_before_registration_and_only_to_relative_timeouts() {
        let start = Instant::now();
        let wall = SystemTime::UNIX_EPOCH;
        let delay = Duration::from_secs(3);
        let wait = IODeadline::for_wait(IOTimeout::Duration(Duration::MAX), start);
        assert_eq!(
            wait.remaining_duration(start + delay, wall),
            MAX_IO_TIMEOUT - delay
        );
        let far = SystemTime::now() + MAX_IO_TIMEOUT + delay;
        assert_eq!(
            IODeadline::for_wait(IOTimeout::at_time(far), start),
            IODeadline::Absolute(far)
        );
        for deadline in [
            IODeadline::capture(IOTimeout::Duration(Duration::ZERO), start),
            IODeadline::Absolute(wall),
        ] {
            assert!(matches!(deadline.remaining_io_timeout(),
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut));
        }
    }

    #[test]
    fn from_duration_captures_deadline_immediately() {
        let timeout = IOTimeout::from_duration(Duration::from_millis(50));

        thread::sleep(Duration::from_millis(10));

        let remaining = timeout.remaining_duration();
        assert!(remaining <= Duration::from_millis(50));
        assert!(remaining >= Duration::from_millis(20));
    }

    #[test]
    fn normalize_preserves_absolute_deadlines_exactly() {
        for time in [
            SystemTime::UNIX_EPOCH,
            SystemTime::now() + Duration::from_secs(3600),
        ] {
            let twice = IOTimeout::at_time(time).normalize().normalize();
            assert!(matches!(twice, IOTimeout::AbsoluteTime(deadline) if deadline == time));
        }
    }

    #[test]
    fn normalize_turns_relative_timeout_into_absolute_deadline() {
        let normalized = IOTimeout::Duration(Duration::from_millis(25)).normalize();

        assert!(matches!(normalized, IOTimeout::AbsoluteTime(_)));

        let deadline = normalized.cancel_at_time();
        assert!(deadline >= SystemTime::now());
    }

    #[test]
    fn unrepresentable_relative_timeouts_have_a_finite_projection() {
        let start = SystemTime::now();
        let relative = IOTimeout::Duration(Duration::MAX);
        for end in [
            relative.cancel_at_time(),
            relative.normalize().cancel_at_time(),
            IOTimeout::from_duration(Duration::MAX).cancel_at_time(),
        ] {
            assert!(end >= start + MAX_IO_TIMEOUT);
            assert!(end <= SystemTime::now() + MAX_IO_TIMEOUT);
        }
    }

    #[test]
    fn extreme_relative_deadline_clamps_wall_clock_projection_without_panicking() {
        let now_instant = Instant::now();
        let now_system = SystemTime::now();
        let deadline = IODeadline::capture(IOTimeout::Duration(Duration::MAX), now_instant);

        // The clamped wall-clock projection lands exactly at now + MAX_IO_TIMEOUT
        // because no monotonic time elapsed since capture.
        assert_eq!(
            deadline.as_system_time(now_instant, now_system),
            now_system.checked_add(MAX_IO_TIMEOUT)
        );
        assert!(deadline.as_system_time(now_instant, now_system).is_some());
        let projected = deadline.as_io_timeout(now_instant, now_system);
        assert!(matches!(
            projected,
            IOTimeout::Duration(duration) if duration == MAX_IO_TIMEOUT
        ));
        assert!(matches!(projected.normalize(), IOTimeout::AbsoluteTime(_)));
        assert!(!deadline.has_elapsed(now_instant, SystemTime::now()));
    }

    #[test]
    fn absolute_deadlines_preserve_wall_clock_semantics() {
        let now_instant = Instant::now();
        let now_system = SystemTime::UNIX_EPOCH + Duration::from_secs(100);

        for (deadline, elapsed, remaining) in [
            (now_system - Duration::from_secs(1), true, Duration::ZERO),
            (now_system, true, Duration::ZERO),
            (
                now_system + Duration::from_secs(1),
                false,
                Duration::from_secs(1),
            ),
        ] {
            let requested = IODeadline::capture(IOTimeout::AbsoluteTime(deadline), now_instant);

            assert_eq!(
                requested.as_system_time(now_instant, now_system),
                Some(deadline)
            );
            assert_eq!(requested.has_elapsed(now_instant, now_system), elapsed);
            assert_eq!(
                requested.remaining_duration(now_instant, now_system),
                remaining
            );
            assert!(matches!(
                requested.as_io_timeout(now_instant, now_system),
                IOTimeout::AbsoluteTime(projected) if projected == deadline
            ));
        }
    }
}
