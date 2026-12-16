//! Shared whole-buffer QUIC stream-send driver and retry loop.
//!
//! [`stream_send_all_with_timeout`] checks its captured operation deadline
//! before every mutating send, passes FIN only with the still-unsent remainder
//! (the transport suppresses FIN on a short write), and reports accepted-prefix
//! progress on failure. After a zero-byte write, an advance of the focused
//! connection's authenticated receive time permits another immediate attempt.
//! Idle turns use exponential cooperative backoff from one to 64 milliseconds. An
//! explicitly unbounded operation (`None`) remains live until credit arrives,
//! the transport driver reports a terminal connection failure, or terminal
//! reactor shutdown interrupts its retry delay. A shutdown-interrupted wait
//! reports the typed [`QuicError::ReactorShutdown`] (progress-wrapped like
//! every other failure) rather than conflating the local runtime lifecycle
//! with the transport's `ConnectionDraining` state.

use std::time::{Duration, Instant, SystemTime};

use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep_interruptible;

use crate::deadline::{requested_deadline_timeout, RequestedDeadline};
use crate::error::QuicError;

const STREAM_SEND_ZERO_PROGRESS_DELAY: Duration = Duration::from_millis(1);
const MAX_STREAM_SEND_ZERO_PROGRESS_DELAY: Duration = Duration::from_millis(64);

fn bounded_zero_progress_delay(
    deadline: Option<RequestedDeadline>,
    backoff: Duration,
    now_instant: Instant,
    now_system: SystemTime,
) -> Duration {
    deadline.map_or(backoff, |deadline| {
        deadline
            .remaining_duration(now_instant, now_system)
            .min(backoff)
    })
}

fn next_zero_progress_delay(current: Duration, idle: bool) -> Duration {
    if idle {
        current
            .saturating_mul(2)
            .min(MAX_STREAM_SEND_ZERO_PROGRESS_DELAY)
    } else {
        STREAM_SEND_ZERO_PROGRESS_DELAY
    }
}

pub(crate) trait StreamSendDriver {
    /// Attempt to accept bytes into the transport send buffer.
    ///
    /// If this returns a short write while `fin` is true, the implementation
    /// must suppress FIN until a later call accepts the complete offered
    /// remainder. A successful return must never exceed `data.len()`. The
    /// whole-buffer driver validates both transport invariants.
    fn send_chunk(&mut self, data: &[u8], fin: bool) -> Result<usize, QuicError>;

    async fn flush_send(&mut self, deadline: Option<RequestedDeadline>) -> Result<(), QuicError>;

    /// Did this connection's authenticated receive time advance during the drive?
    /// This is an idle hint. A credit update may still be behind other packets.
    async fn drive_send(&mut self, deadline: Option<RequestedDeadline>) -> Result<bool, QuicError>;
}

pub(crate) async fn stream_send_all_with_timeout<D: StreamSendDriver>(
    driver: &mut D,
    data: &[u8],
    fin: bool,
    timeout: &Option<IOTimeout>,
) -> Result<(), QuicError> {
    let deadline = timeout
        .as_ref()
        .copied()
        .map(|timeout| RequestedDeadline::capture(timeout, Instant::now()));
    let mut offset = 0usize;
    let mut zero_progress_delay = STREAM_SEND_ZERO_PROGRESS_DELAY;

    loop {
        if deadline.is_some_and(|deadline| deadline.has_elapsed(Instant::now(), SystemTime::now()))
        {
            return Err(requested_deadline_timeout(
                "timed out waiting for QUIC stream send credit",
            )
            .with_stream_send_progress(offset));
        }

        let written = driver
            .send_chunk(&data[offset..], fin)
            .map_err(|error| error.with_stream_send_progress(offset))?;
        if written > data.len() - offset {
            return Err(QuicError::Transport(
                crate::error::TransportErrorCode::InternalError,
                "stream-send driver accepted more bytes than it was offered".into(),
            )
            .with_stream_send_progress(offset));
        }
        offset += written;
        if offset == data.len() {
            return Ok(());
        }

        driver
            .flush_send(deadline)
            .await
            .map_err(|error| error.with_stream_send_progress(offset))?;
        if deadline.is_some_and(|deadline| deadline.has_elapsed(Instant::now(), SystemTime::now()))
        {
            return Err(requested_deadline_timeout(
                "timed out waiting for QUIC stream send credit",
            )
            .with_stream_send_progress(offset));
        }

        let received = driver
            .drive_send(deadline)
            .await
            .map_err(|error| error.with_stream_send_progress(offset))?;

        if deadline.is_some_and(|deadline| deadline.has_elapsed(Instant::now(), SystemTime::now()))
        {
            return Err(requested_deadline_timeout(
                "timed out waiting for QUIC stream send credit",
            )
            .with_stream_send_progress(offset));
        }

        let idle = written == 0 && !received;
        if idle {
            let delay = bounded_zero_progress_delay(
                deadline,
                zero_progress_delay,
                Instant::now(),
                SystemTime::now(),
            );
            if delay.is_zero() {
                return Err(requested_deadline_timeout(
                    "timed out waiting for QUIC stream send credit",
                )
                .with_stream_send_progress(offset));
            }
            if !cooperative_sleep_interruptible(delay).await {
                // Terminal reactor shutdown is a local runtime lifecycle
                // event, not the transport draining state; report it as the
                // distinct typed outcome so retry/pooling classification by
                // error variant stays truthful.
                return Err(QuicError::ReactorShutdown.with_stream_send_progress(offset));
            }
        }
        zero_progress_delay = next_zero_progress_delay(zero_progress_delay, idle);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::reactor::Reactor;

    use super::*;

    #[derive(Default)]
    struct ScriptedDriver {
        writes: VecDeque<usize>,
        offers: Vec<(usize, bool)>,
        committed_fin: Vec<bool>,
        flush_deadlines: Vec<Option<RequestedDeadline>>,
        drive_deadlines: Vec<Option<RequestedDeadline>>,
        flushes: usize,
        drives: usize,
        received: bool,
        drive_error: Option<QuicError>,
    }

    impl StreamSendDriver for ScriptedDriver {
        fn send_chunk(&mut self, data: &[u8], fin: bool) -> Result<usize, QuicError> {
            self.offers.push((data.len(), fin));
            let written = self.writes.pop_front().unwrap_or(data.len());
            assert!(written <= data.len(), "scripted write exceeded its offer");
            // Model the trait contract: a short write suppresses FIN even when
            // the whole-buffer driver requested it for the offered remainder.
            self.committed_fin.push(fin && written == data.len());
            Ok(written)
        }

        async fn flush_send(
            &mut self,
            deadline: Option<RequestedDeadline>,
        ) -> Result<(), QuicError> {
            self.flush_deadlines.push(deadline);
            self.flushes += 1;
            Ok(())
        }

        async fn drive_send(
            &mut self,
            deadline: Option<RequestedDeadline>,
        ) -> Result<bool, QuicError> {
            self.drive_deadlines.push(deadline);
            self.drives += 1;
            if let Some(error) = self.drive_error.take() {
                return Err(error);
            }
            Ok(self.received)
        }
    }

    #[test]
    fn authenticated_feedback_ahead_of_credit_uses_one_deadline_without_idle_sleeps() {
        use std::future::{poll_fn, Future};

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut driver = ScriptedDriver {
                writes: VecDeque::from(vec![0; 512]),
                received: true,
                ..ScriptedDriver::default()
            };
            {
                let timeout = Some(IOTimeout::Duration(Duration::from_secs(30)));
                let mut send = std::pin::pin!(stream_send_all_with_timeout(
                    &mut driver,
                    b"tail",
                    true,
                    &timeout
                ));
                // All scripted operations are ready. Even a single backoff
                // would suspend this poll before the credit grant.
                poll_fn(|cx| {
                    let result = send.as_mut().poll(cx);
                    assert!(result.is_ready(), "slept through receive progress");
                    result
                })
                .await
                .unwrap();
            }
            assert_eq!(driver.drives, 512);
            let deadline = driver.drive_deadlines[0].unwrap();
            assert!(driver.drive_deadlines.iter().all(|d| *d == Some(deadline)));
            assert_eq!(driver.flush_deadlines, driver.drive_deadlines);
            assert_eq!(driver.committed_fin.iter().filter(|&&fin| fin).count(), 1);
        });
        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn scripted_short_write_reoffers_only_the_remainder_and_defers_fin() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut driver = ScriptedDriver {
                writes: VecDeque::from([2, 3]),
                ..ScriptedDriver::default()
            };

            stream_send_all_with_timeout(&mut driver, b"whole", true, &None)
                .await
                .unwrap();

            assert_eq!(driver.offers, vec![(5, true), (3, true)]);
            assert_eq!(driver.committed_fin, vec![false, true]);
            assert_eq!(driver.flushes, 1);
            assert_eq!(driver.drives, 1);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn unbounded_send_still_terminates_on_connection_failure() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut driver = ScriptedDriver {
                writes: VecDeque::from([0]),
                drive_error: Some(QuicError::ConnectionDraining),
                ..ScriptedDriver::default()
            };

            let error = stream_send_all_with_timeout(&mut driver, b"whole", true, &None)
                .await
                .unwrap_err();

            assert!(matches!(error, QuicError::ConnectionDraining));
            assert_eq!(driver.flushes, 1);
            assert_eq!(driver.drives, 1);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn terminal_shutdown_interrupts_an_unbounded_zero_progress_send() {
        let reactor = Reactor::new();
        let send = reactor.spawn_with_result(async move {
            let mut driver = ScriptedDriver {
                writes: VecDeque::from([0]),
                ..ScriptedDriver::default()
            };

            let error = stream_send_all_with_timeout(&mut driver, b"whole", true, &None)
                .await
                .unwrap_err();

            // The local runtime lifecycle event is typed distinctly from the
            // transport's draining state.
            assert!(matches!(error, QuicError::ReactorShutdown));
            assert_eq!(driver.flushes, 1);
            assert_eq!(driver.drives, 1);
        });
        let shutdown = reactor.spawn_with_result(async move {
            starfish_reactor::reactor::cooperative_yield().await;
            Reactor::with_local(Reactor::request_terminal_shutdown);
        });

        reactor.run();
        send.unwrap_result();
        shutdown.unwrap_result();
    }

    #[test]
    fn terminal_shutdown_preserves_partial_progress_reporting() {
        let reactor = Reactor::new();
        let send = reactor.spawn_with_result(async move {
            let mut driver = ScriptedDriver {
                // One accepted prefix, then zero-progress rounds until the
                // reactor's terminal shutdown interrupts a backoff sleep.
                writes: VecDeque::from([2, 0, 0, 0, 0, 0, 0, 0]),
                ..ScriptedDriver::default()
            };

            let error = stream_send_all_with_timeout(&mut driver, b"whole", true, &None)
                .await
                .unwrap_err();

            assert_eq!(error.stream_send_progress(), Some(2));
            let QuicError::StreamSendIncomplete { source, .. } = &error else {
                panic!("shutdown after an accepted prefix lost its progress wrapper: {error:?}");
            };
            assert!(matches!(source.as_ref(), QuicError::ReactorShutdown));
        });
        let shutdown = reactor.spawn_with_result(async move {
            starfish_reactor::reactor::cooperative_yield().await;
            Reactor::with_local(Reactor::request_terminal_shutdown);
        });

        reactor.run();
        send.unwrap_result();
        shutdown.unwrap_result();
    }

    #[test]
    fn driver_cannot_report_more_progress_than_it_was_offered() {
        struct InvalidDriver;

        impl StreamSendDriver for InvalidDriver {
            fn send_chunk(&mut self, data: &[u8], _: bool) -> Result<usize, QuicError> {
                Ok(data.len() + 1)
            }

            async fn flush_send(&mut self, _: Option<RequestedDeadline>) -> Result<(), QuicError> {
                unreachable!()
            }

            async fn drive_send(
                &mut self,
                _: Option<RequestedDeadline>,
            ) -> Result<bool, QuicError> {
                unreachable!()
            }
        }

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let error = stream_send_all_with_timeout(&mut InvalidDriver, b"whole", true, &None)
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                QuicError::Transport(crate::error::TransportErrorCode::InternalError, _)
            ));
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn zero_progress_backoff_doubles_caps_and_resets_after_progress() {
        let mut delay = STREAM_SEND_ZERO_PROGRESS_DELAY;
        for expected_ms in [2, 4, 8, 16, 32, 64, 64] {
            delay = next_zero_progress_delay(delay, true);
            assert_eq!(delay, Duration::from_millis(expected_ms));
        }
        assert_eq!(
            next_zero_progress_delay(delay, false),
            STREAM_SEND_ZERO_PROGRESS_DELAY
        );
    }

    #[test]
    fn relative_operation_deadline_is_not_reanchored_between_send_hops() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut driver = ScriptedDriver {
                writes: VecDeque::from([2, 3]),
                ..ScriptedDriver::default()
            };

            stream_send_all_with_timeout(
                &mut driver,
                b"whole",
                true,
                &Some(IOTimeout::Duration(Duration::from_secs(1))),
            )
            .await
            .unwrap();

            assert_eq!(driver.flush_deadlines.len(), 1);
            assert_eq!(driver.drive_deadlines, driver.flush_deadlines);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn zero_progress_sleep_is_clamped_to_the_remaining_operation_budget() {
        let now_instant = Instant::now();
        let now_system = SystemTime::now();
        let deadline =
            RequestedDeadline::capture(IOTimeout::Duration(Duration::from_millis(5)), now_instant);

        assert_eq!(
            bounded_zero_progress_delay(
                Some(deadline),
                MAX_STREAM_SEND_ZERO_PROGRESS_DELAY,
                now_instant + Duration::from_millis(3),
                now_system,
            ),
            Duration::from_millis(2)
        );
        assert_eq!(
            bounded_zero_progress_delay(
                Some(deadline),
                STREAM_SEND_ZERO_PROGRESS_DELAY,
                now_instant + Duration::from_millis(5),
                now_system,
            ),
            Duration::ZERO
        );
    }
}
