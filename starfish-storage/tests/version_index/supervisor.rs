//! Bound the entire two-reactor test, including startup and shutdown.
//! Only the child owns the coordinator, so a stuck operation cannot
//! trap the supervising test in Coordinator::drop.
//! Synthetic children wait for stdin EOF after emitting zero, one or both
//! writer markers. To model a kill racing an independent exit, inject a
//! successful kill request and classify the real child's final status.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TEST: &str = "bounded_scans_keep_stable_neighbors_during_cross_reactor_reinsertion";
const CHILD: &str = "STARFISH_VERSION_INDEX_SCAN_CHILD";
const FINISHED: &str = "version index scan finished";
const STALLED: &str = "version index writer stalled";
const FALLBACK: &str = "version index writer fallback";
const LIMIT: Duration = Duration::from_secs(30);
const WATCHDOG_EXIT: i32 = 124;
const EOF_EXIT: i32 = 125;

pub fn run(scan: fn(bool)) {
    match std::env::var(CHILD).as_deref() {
        Ok(mode @ ("run" | "stall" | "silent" | "signal-then-wait" | "fallback-then-wait")) => {
            // Only this single-test child owns the reactors. If the runner
            // kills its parent, a stuck reactor must not outlive it forever.
            thread::spawn(|| {
                thread::sleep(LIMIT + Duration::from_secs(5));
                std::process::exit(WATCHDOG_EXIT);
            });
            if !matches!(mode, "run" | "stall") {
                match mode {
                    "fallback-then-wait" => println!("\n{STALLED}\n{FALLBACK}"),
                    "signal-then-wait" => println!("\n{STALLED}"),
                    _ => {}
                }
                let mut line = String::new();
                assert_eq!(std::io::stdin().read_line(&mut line).unwrap(), 0);
                std::process::exit(EOF_EXIT);
            }
            scan(mode == "stall");
            println!("\n{FINISHED}");
        }
        Err(std::env::VarError::NotPresent) => {
            if let Err(timeout) = supervise("run", LIMIT, Fixture::Reactors) {
                panic!(
                    "{TEST} timed out after {:?}, child stopped",
                    timeout.elapsed
                );
            }
        }
        _ => panic!("invalid {CHILD}"),
    }
}

pub fn stall() -> ! {
    println!("\n{STALLED}");
    // Keep the injected failure finite even if the test runner kills
    // the parent. Normally the supervisor stops us after 100 ms.
    thread::sleep(Duration::from_secs(5));
    println!("\n{FALLBACK}");
    panic!("the supervisor did not stop the stalled writer");
}

pub fn check_stall() {
    check_stall_with(LIMIT, Fixture::Reactors);
}

fn check_stall_with(limit: Duration, fixture: Fixture) {
    let timeout = supervise("stall", limit, fixture).unwrap_err();
    assert!(
        timeout.writer_stalled,
        "timed out before reaching the writer"
    );
}

#[derive(Debug)]
struct Timeout {
    writer_stalled: bool,
    elapsed: Duration,
}

#[derive(Debug, PartialEq)]
enum Observation {
    Expired,
    Exited(ExitStatus),
    Stalled { deadline: Instant },
    Pending,
}

fn classify(
    now: Instant,
    deadline: Instant,
    status: Option<ExitStatus>,
    stalled: bool,
) -> Observation {
    // The parent must observe an event strictly before the deadline.
    if now >= deadline {
        Observation::Expired
    } else if let Some(status) = status {
        Observation::Exited(status)
    } else if stalled {
        Observation::Stalled {
            deadline: deadline.min(now + Duration::from_millis(100)),
        }
    } else {
        Observation::Pending
    }
}

#[test]
fn stall_limits_remaining_time_to_100_ms_without_extending_an_earlier_deadline() {
    let now = Instant::now();
    for (remaining, expected) in [(25, 25), (100, 100), (1_000, 100)] {
        let base = now + Duration::from_millis(remaining);
        assert_eq!(
            classify(now, base, None, true),
            Observation::Stalled {
                deadline: now + Duration::from_millis(expected),
            }
        );
    }
}

#[test]
fn deadline_excludes_late_stall_signals_and_successful_exits() {
    let now = Instant::now();
    let tick = Duration::from_millis(1);
    let deadline = now + tick;
    let success = ExitStatus::default();
    assert_eq!(
        classify(now, deadline, None, true),
        Observation::Stalled { deadline }
    );
    assert_eq!(
        classify(now, deadline, Some(success), false),
        Observation::Exited(success)
    );
    for at in [deadline, deadline + tick] {
        assert_eq!(classify(at, deadline, None, true), Observation::Expired);
        assert_eq!(
            classify(at, deadline, Some(success), false),
            Observation::Expired
        );
    }
}

fn spawn_child(mode: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        // --nocapture lets the parent see STALLED before the test returns.
        .args(["--exact", TEST, "--nocapture"])
        .env(CHILD, mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("could not start the cross-reactor test")
}

#[derive(Debug, PartialEq)]
enum Termination {
    Killed,
    Exited(ExitStatus),
}

fn stop(child: &mut Child, fixture: Fixture) -> Termination {
    // kill() can succeed even if the child exited after the last poll.
    let request = match fixture {
        Fixture::Reactors | Fixture::Silent | Fixture::Fallback => child.kill(),
        Fixture::ExitBeforeKill => {
            // Inject only the successful request. The child exits on EOF,
            // and wait below collects its actual status. Waiting for stdout
            // EOF before a real kill would still race process teardown.
            drop(child.stdin.take());
            Ok(())
        }
    };
    if let Err(error) = request {
        if let Some(status) = child.try_wait().expect("could not check scan process") {
            return Termination::Exited(status);
        }
        panic!("could not stop timed-out scan process: {error}");
    }
    let status = child.wait().expect("could not reap timed-out scan process");
    #[cfg(unix)]
    let killed = std::os::unix::process::ExitStatusExt::signal(&status) == Some(9); // SIGKILL
    // Child::kill uses TerminateProcess with code 1. The test child
    // returns 0 on success, 101 on panic, 124 on watchdog expiry or 125 on EOF.
    #[cfg(windows)]
    let killed = status.code() == Some(1);
    if killed {
        Termination::Killed
    } else {
        Termination::Exited(status)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Fixture {
    Reactors,
    Silent,
    Fallback,
    ExitBeforeKill,
}

#[test]
#[should_panic(expected = "stall control: child exited before the supervisor stopped it")]
fn independent_exit_after_the_stall_signal_fails_the_control() {
    check_stall_with(LIMIT, Fixture::ExitBeforeKill);
}

#[test]
#[should_panic(expected = "timed out before reaching the writer")]
fn timeout_before_the_stall_signal_fails_the_control() {
    check_stall_with(Duration::from_millis(150), Fixture::Silent);
}

#[test]
#[should_panic(expected = "stall control: writer reached its fallback")]
fn forced_stop_after_the_fallback_marker_fails_the_control() {
    check_stall_with(LIMIT, Fixture::Fallback);
}

#[test]
#[should_panic(expected = "child exited independently")]
fn independent_exit_after_the_scan_deadline_is_still_a_timeout() {
    let _ = supervise("run", Duration::from_millis(150), Fixture::ExitBeforeKill);
}

#[test]
fn base_deadline_stops_and_reaps_a_child_before_the_writer_signals() {
    let limit = Duration::from_millis(150);
    let timeout = supervise("run", limit, Fixture::Silent).expect_err("silent child returned");
    // Allow scheduling delays, but catch accidentally using the 30 s limit.
    assert!(
        (limit..Duration::from_secs(10)).contains(&timeout.elapsed),
        "{timeout:?}"
    );
    assert!(!timeout.writer_stalled);
}

fn supervise(mode: &str, limit: Duration, fixture: Fixture) -> Result<(), Timeout> {
    let start = Instant::now();
    let mut child = spawn_child(match fixture {
        Fixture::Reactors => mode,
        Fixture::Fallback => "fallback-then-wait",
        Fixture::ExitBeforeKill if mode == "stall" => "signal-then-wait",
        Fixture::Silent | Fixture::ExitBeforeKill => "silent",
    });

    // Drain stdout during execution. Keep panic diagnostics on stderr.
    // A successful exit without FINISHED could mean the filter ran zero tests.
    let stdout = child.stdout.take().unwrap();
    let (stalled, signal) = mpsc::channel();
    let output = thread::spawn(move || {
        let mut finished = false;
        let mut fallback = false;
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if line == STALLED {
                let _ = stalled.send(());
            }
            finished |= line == FINISHED;
            fallback |= line == FALLBACK;
        }
        (finished, fallback)
    });

    let mut deadline = start + limit;
    let mut writer_stalled = false;
    let (status, expired) = loop {
        let status = child.try_wait().unwrap();
        let signalled = signal.try_recv().is_ok();
        let now = Instant::now();
        match classify(now, deadline, status, signalled) {
            Observation::Expired => break (status, true),
            Observation::Exited(status) => break (Some(status), false),
            Observation::Stalled {
                deadline: shortened,
            } => {
                writer_stalled = true;
                deadline = shortened;
            }
            Observation::Pending => {}
        }
        thread::sleep(Duration::from_millis(5));
    };
    // try_wait already reaped any exit observed during the poll.
    let termination = status.map_or_else(|| stop(&mut child, fixture), Termination::Exited);
    let (finished, fallback) = output.join().unwrap();
    let elapsed = start.elapsed();
    // Check the injected path only after reaping and draining the child.
    if fixture == Fixture::ExitBeforeKill {
        assert!(expired && status.is_none());
        assert_eq!(writer_stalled, mode == "stall");
        assert!(
            matches!(termination, Termination::Exited(s) if s.code() == Some(EOF_EXIT)),
            "{termination:?}"
        );
    }
    match termination {
        Termination::Killed => {
            if fixture == Fixture::Fallback {
                assert!(writer_stalled, "fallback fixture missed the writer signal");
            }
            // The child can be killed while unwinding the fallback panic.
            assert!(!fallback, "stall control: writer reached its fallback");
            Err(Timeout {
                writer_stalled,
                elapsed,
            })
        }
        Termination::Exited(status) => {
            assert!(
                mode != "stall",
                "stall control: child exited before the supervisor stopped it ({status})"
            );
            assert!(
                !expired,
                "{TEST} timed out after {elapsed:?}, child exited independently ({status})"
            );
            assert!(
                status.success() && finished,
                "{TEST} failed or did not run ({status})"
            );
            Ok(())
        }
    }
}
