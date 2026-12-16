//! Deadline capture, pacing, receive scheduling and timeout classification.
//!
//! ReceiveWait resamples competing wall and protocol clocks at most 25 ms
//! apart while parked. It timestamps each successful socket receive before
//! the drivers update gap accounting or copy the payload. After maintenance,
//! the receive helpers bound retries for stale timers and give queued input
//! a chance on consecutive short waits.
//! SendDeadline keeps the caller's clock alongside monotonic flush and
//! protocol cutoffs through pacing and tracked UDP submission.
//!
//! [`RequestedDeadline`] measures relative deadlines with monotonic [`std::time::Instant`]
//! time while preserving caller-supplied absolute deadlines as [`std::time::SystemTime`].
//! Wall-clock and lower-level I/O projections clamp extreme relative durations
//! to a representable lower-level wait while the original monotonic operation
//! deadline remains authoritative. Absolute deadlines intentionally retain
//! caller-selected wall-clock semantics. The private
//! `RequestedDeadlineElapsed` sentinel distinguishes an elapsed requested
//! budget—the only timeout callers may retry—from unrelated I/O timeouts.

use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};
use std::{fmt, io};

pub(crate) use starfish_reactor::cooperative_io::io_timeout::IODeadline as RequestedDeadline;
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use starfish_reactor::cooperative_io::udp_socket::{UdpEcnCodepoint, UdpSocket};

use crate::error::QuicError;

// Only an explicit wall deadline competing with a protocol timer needs
// periodic sampling. A monotonic slice also bounds a backward wall step.
const MIXED_CLOCK_RECHECK: Duration = Duration::from_millis(25);

/// Only monotonic cutoffs can be combined up front. Keep a caller's
/// absolute deadline live so a wall-clock step affects even a short flush.
#[derive(Clone, Copy, Default)]
pub(crate) struct SendDeadline {
    pub(crate) caller: Option<RequestedDeadline>,
    pub(crate) cutoff: Option<Instant>,
}

impl From<Option<RequestedDeadline>> for SendDeadline {
    fn from(caller: Option<RequestedDeadline>) -> Self {
        Self {
            caller,
            cutoff: None,
        }
    }
}

impl SendDeadline {
    pub(crate) fn capped(mut self, end: Option<Instant>) -> Self {
        if let Some(end) = end {
            self.cutoff = Some(self.cutoff.map_or(end, |at| at.min(end)));
        }
        self
    }

    pub(crate) fn has_elapsed(self, now: Instant, wall: SystemTime) -> bool {
        self.cutoff.is_some_and(|end| now >= end)
            || self.caller.is_some_and(|d| d.has_elapsed(now, wall))
    }
}

/// A pacing wake keeps the earliest monotonic instant intact. An absolute
/// caller can move in either direction, so sample it again on every wake.
pub(crate) fn pacing_wake(
    paced: Instant,
    connection_cutoff: Option<Instant>,
    caller: Option<RequestedDeadline>,
    now: Instant,
    wall: SystemTime,
) -> Instant {
    let end = connection_cutoff.map_or(paced, |cutoff| cutoff.min(paced));
    match caller {
        Some(RequestedDeadline::Relative {
            started_at,
            duration,
        }) => started_at
            .checked_add(duration)
            .map_or(end, |at| at.min(end)),
        Some(RequestedDeadline::Absolute(at)) => {
            let slice = at
                .duration_since(wall)
                .unwrap_or_default()
                .min(MIXED_CLOCK_RECHECK);
            now.checked_add(slice).map_or(end, |at| at.min(end))
        }
        None => end,
    }
}

/// Metadata for the bytes just received into the driver's UDP buffer.
#[derive(Debug)]
pub(crate) struct ReceivedDatagram {
    pub(crate) len: usize,
    pub(crate) peer_addr: SocketAddr,
    pub(crate) ecn: Option<UdpEcnCodepoint>,
    pub(crate) received_at: Instant,
}

pub(crate) struct ReceiveWait {
    pub(crate) timeout: Option<IOTimeout>,
    pub(crate) caller_timeout: bool,
    mixed: Option<(SystemTime, Instant)>,
}

impl ReceiveWait {
    pub(crate) fn new(
        requested: Option<RequestedDeadline>,
        internal: Option<Instant>,
        now: Instant,
        wall: SystemTime,
    ) -> Self {
        if let Some(RequestedDeadline::Absolute(end)) = requested {
            let Some(timer) = internal else {
                return Self {
                    timeout: Some(IOTimeout::at_time(end)),
                    caller_timeout: true,
                    mixed: None,
                };
            };
            let mut wait = Self {
                timeout: None,
                caller_timeout: false,
                mixed: Some((end, timer)),
            };
            wait.resample(now, wall);
            return wait;
        }
        let delay = internal.map(|end| end.saturating_duration_since(now));
        if let Some(deadline) = requested {
            if delay.is_none_or(|delay| deadline.remaining_duration(now, wall) <= delay) {
                return Self {
                    timeout: Some(
                        deadline
                            .remaining_io_timeout()
                            .unwrap_or(IOTimeout::Duration(Duration::ZERO)),
                    ),
                    caller_timeout: true,
                    mixed: None,
                };
            }
        }
        Self {
            timeout: delay.map(|duration| IOTimeout::Monotonic {
                started_at: now,
                duration,
            }),
            caller_timeout: false,
            mixed: None,
        }
    }

    /// Return true to rearm the receive. Keep the original deadlines across
    /// wakeups and give the caller precedence on a tie.
    fn resample(&mut self, now: Instant, wall: SystemTime) -> bool {
        let Some((end, timer)) = self.mixed else {
            // kqueue fires a relative interval even for an absolute wait.
            // After a clock step the same wall deadline can still be live.
            return matches!(self.timeout, Some(IOTimeout::AbsoluteTime(end)) if wall < end);
        };
        let duration = end
            .duration_since(wall)
            .unwrap_or_default()
            .min(timer.saturating_duration_since(now))
            .min(MIXED_CLOCK_RECHECK);
        self.timeout = Some(IOTimeout::Monotonic {
            started_at: now,
            duration,
        });
        if duration.is_zero() {
            self.caller_timeout = wall >= end;
            self.mixed = None;
            return false;
        }
        true
    }

    pub(crate) async fn recv(
        &mut self,
        socket: &mut UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<ReceivedDatagram> {
        loop {
            match socket
                .recv_from_with_timeout_and_ecn(buf, &self.timeout)
                .await
            {
                Ok((len, peer_addr, ecn)) => {
                    return Ok(ReceivedDatagram {
                        len,
                        peer_addr,
                        ecn,
                        received_at: Instant::now(),
                    });
                }
                Err(error)
                    if error.kind() == io::ErrorKind::TimedOut
                        && self.resample(Instant::now(), SystemTime::now()) =>
                {
                    continue
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Give the socket a chance to receive when a timer is still due after
/// maintenance. Bound repeated wakeups until traffic or a future timer resets it.
pub(crate) const EXPIRED_INTERNAL_DEADLINE_REARM_DELAY: Duration = Duration::from_millis(1);
pub(crate) const MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY: Duration = Duration::from_millis(64);

/// Service the first timer crossed during a flush immediately. If every
/// pass crosses another timer, give UDP a real receive opportunity before
/// more maintenance. Include sub-millisecond waits that can expire before
/// submission. The caller deadline still caps the wait. Dispatch checks the
/// connection's idle deadline independently before accepting a datagram.
pub(crate) fn allow_receive_after_maintenance(
    previous_short_wait: &mut bool,
    internal: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    let floor = now + EXPIRED_INTERNAL_DEADLINE_REARM_DELAY;
    let short = internal.is_some_and(|end| end < floor);
    let previous = std::mem::replace(previous_short_wait, short);
    if short && previous {
        Some(floor)
    } else {
        internal
    }
}

pub(crate) fn next_expired_internal_rearm_delay(
    current: Duration,
    internal_deadline: Option<Instant>,
    now: Instant,
) -> Duration {
    if internal_deadline.is_some_and(|deadline| deadline <= now) {
        current
            .saturating_mul(2)
            .min(MAX_EXPIRED_INTERNAL_DEADLINE_REARM_DELAY)
    } else {
        EXPIRED_INTERNAL_DEADLINE_REARM_DELAY
    }
}

#[derive(Debug)]
struct RequestedDeadlineElapsed(&'static str);

impl fmt::Display for RequestedDeadlineElapsed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for RequestedDeadlineElapsed {}

/// Clone the private requested-deadline sentinel without flattening its
/// provenance into an ordinary `TimedOut` string error.
///
/// `std::io::Error` is not generally cloneable, so [`crate::error::QuicError`]
/// delegates this one classification-bearing source back to its owner before
/// applying the generic kind-and-message fallback.
pub(crate) fn clone_requested_deadline_io_error(error: &std::io::Error) -> Option<std::io::Error> {
    let elapsed = error
        .get_ref()?
        .downcast_ref::<RequestedDeadlineElapsed>()?;
    Some(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        RequestedDeadlineElapsed(elapsed.0),
    ))
}

pub(crate) fn requested_deadline_timeout(message: &'static str) -> QuicError {
    QuicError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        RequestedDeadlineElapsed(message),
    ))
}

pub(crate) fn is_requested_deadline_timeout(error: &QuicError) -> bool {
    match error {
        QuicError::Io(error) => error
            .get_ref()
            .is_some_and(|source| source.downcast_ref::<RequestedDeadlineElapsed>().is_some()),
        QuicError::StreamSendIncomplete { source, .. } => is_requested_deadline_timeout(source),
        _ => false,
    }
}

/// Classify a raw lower-level timeout when that wait was armed directly from
/// the caller's requested operation deadline.
///
/// Provenance is captured before awaiting instead of reconstructed with a
/// second clock read: a timer may fire at the deadline boundary while that
/// later read still reports a marginally live budget.
pub(crate) fn classify_armed_requested_io_timeout(
    error: QuicError,
    requested_timeout_armed: bool,
    message: &'static str,
) -> QuicError {
    if matches!(&error, QuicError::Io(source) if source.kind() == std::io::ErrorKind::TimedOut)
        && requested_timeout_armed
    {
        requested_deadline_timeout(message)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_wakes_at_the_original_close_or_caller_instant() {
        let start = Instant::now();
        let wall = SystemTime::now();
        let now = start + Duration::from_millis(3);
        let paced = start + Duration::from_secs(2);
        let end = start + Duration::from_millis(12);
        let caller = |ms| {
            Some(RequestedDeadline::Relative {
                started_at: start,
                duration: Duration::from_millis(ms),
            })
        };
        for clock in [
            wall,
            wall - Duration::from_secs(600),
            wall + Duration::from_secs(600),
        ] {
            assert_eq!(pacing_wake(paced, Some(end), caller(50), now, clock), end);
            assert_eq!(
                pacing_wake(paced, Some(end), caller(7), now, clock),
                start + Duration::from_millis(7)
            );
            assert_eq!(pacing_wake(paced, None, None, now, clock), paced);
        }
        let absolute = Some(RequestedDeadline::Absolute(wall + Duration::from_millis(5)));
        let first = pacing_wake(paced, Some(end), absolute, now, wall);
        assert_eq!(first, now + Duration::from_millis(5));
        assert_eq!(
            pacing_wake(
                paced,
                Some(end),
                absolute,
                first,
                wall - Duration::from_secs(1)
            ),
            end
        );
        assert_eq!(
            pacing_wake(
                paced,
                Some(end),
                absolute,
                first,
                wall + Duration::from_secs(1)
            ),
            first
        );
    }

    #[test]
    fn idle_endpoint_rearms_absolute_receive_after_backward_wall_step() {
        // An empty endpoint has no protocol timer. Model kqueue firing the
        // interval it sampled at registration after the wall clock moved back.
        let start = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let interval = Duration::from_secs(5);
        let end = wall + interval;
        let mut wait = ReceiveWait::new(Some(RequestedDeadline::Absolute(end)), None, start, wall);
        let step = Duration::from_secs(30);
        assert!(wait.resample(start + interval, end - step));
        assert!(matches!(wait.timeout, Some(IOTimeout::AbsoluteTime(t)) if t == end));
        assert!(!wait.resample(start + interval + step, end));
        assert!(wait.caller_timeout);
    }

    #[test]
    fn mixed_wait_resamples_both_original_deadlines_after_arming() {
        let now = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        let step = Duration::from_secs(120);
        let timer = now + Duration::from_secs(1);
        let remaining = |wait: &ReceiveWait, at| {
            RequestedDeadline::capture(wait.timeout.unwrap(), at).remaining_duration(at, wall)
        };
        // The internal timer is initially earlier. A forward wall step
        // expires the caller during the first parked slice.
        let mut forward = ReceiveWait::new(
            Some(RequestedDeadline::Absolute(wall + Duration::from_secs(60))),
            Some(timer),
            now,
            wall,
        );
        assert_eq!(remaining(&forward, now), MIXED_CLOCK_RECHECK);
        assert!(!forward.resample(now + MIXED_CLOCK_RECHECK, wall + step));
        assert!(forward.caller_timeout);

        // The caller initially wins, then its clock steps back. Rechecking
        // must leave the monotonic timer at its original instant.
        let short = Duration::from_millis(3);
        let mut backward = ReceiveWait::new(
            Some(RequestedDeadline::Absolute(wall + short)),
            Some(timer),
            now,
            wall,
        );
        assert_eq!(remaining(&backward, now), short);
        assert!(backward.resample(now + short, wall - step));
        assert_eq!(remaining(&backward, now + short), MIXED_CLOCK_RECHECK);
        assert!(backward.resample(timer - short, wall - step));
        assert_eq!(remaining(&backward, timer - short), short);
        assert!(!backward.resample(timer, wall - step));
        assert!(!backward.caller_timeout);

        let mut tie = ReceiveWait::new(
            Some(RequestedDeadline::Absolute(wall + short)),
            Some(now + short),
            now,
            wall,
        );
        assert!(!tie.resample(now + short, wall + short));
        assert!(tie.caller_timeout);
    }

    #[test]
    fn only_the_requested_deadline_sentinel_is_classified_as_retryable() {
        let sentinel = requested_deadline_timeout("requested deadline");
        assert!(is_requested_deadline_timeout(&sentinel));

        let unrelated = QuicError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "socket timeout",
        ));
        assert!(!is_requested_deadline_timeout(&unrelated));
    }

    #[test]
    fn armed_requested_io_timeout_is_reclassified_without_a_second_clock_check() {
        let timed_out = || {
            QuicError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "lower I/O timeout",
            ))
        };
        assert!(!is_requested_deadline_timeout(
            &classify_armed_requested_io_timeout(timed_out(), false, "operation deadline",)
        ));
        assert!(is_requested_deadline_timeout(
            &classify_armed_requested_io_timeout(timed_out(), true, "operation deadline",)
        ));
    }
}
