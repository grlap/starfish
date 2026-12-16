//! Check benchmark options and statistics. Real loopback traffic is opt-in.

#[path = "../benches/h3/profile.rs"]
mod profile;
#[path = "../benches/h3/runner.rs"]
mod runner;

use profile::{Kind, Profile};
use std::time::Duration;

fn parse(args: &str) -> Result<Vec<Profile>, String> {
    Profile::parse(args.split_whitespace().map(str::to_owned))
}

#[test]
fn smoke_covers_every_workload_and_respects_overrides() {
    let smoke = parse("--bench").unwrap();
    let full = parse("--profile all --bench").unwrap();
    assert_eq!(smoke.len(), 5);
    assert_eq!(full.len(), smoke.len());
    for (short, normal) in smoke.iter().zip(&full) {
        assert_eq!(short.kind, normal.kind);
        assert!(profile::HELP.contains(short.name));
        assert!(short.requests < normal.requests);
        assert!(normal.requests >= 100);
    }
    let p = parse("--profile multiplex --streams 32 --requests 33 --warmup 0 --server-window 65536 --client-window 131072 --timeout-secs 30").unwrap()[0];
    assert_eq!(p.kind, Kind::Multiplex);
    assert_eq!((p.streams, p.requests, p.warmup), (32, 33, 0));
    assert_eq!(
        (p.server_window, p.client_window),
        (Some(65536), Some(131072))
    );
    assert_eq!(p.timeout, Duration::from_secs(30));
}

#[test]
fn reject_invalid_profiles_before_starting_network_io() {
    for args in [
        "--profile unknown",
        "--profile get --streams 2",
        "--profile multiplex --streams 33",
        "--requests 0",
        "--warmup -1",
        "--bytes 0",
        "--bytes 8388609",
        "--timeout-secs 0",
        "--server-window 1",
        "--client-window 1",
        "--unknown 1",
        "--requests",
    ] {
        assert!(parse(args).is_err(), "{args}");
    }
}

#[test]
fn percentiles_use_nearest_rank_and_goodput_counts_both_tunnel_directions() {
    let p = parse("--profile connect --requests 100 --bytes 1048576").unwrap()[0];
    let samples = (1..=100).rev().map(Duration::from_millis).collect();
    let row = p.report(samples, Duration::from_secs(2), 16384, 262144, 0);
    assert_eq!(row["p50_ms"], 50.0);
    assert_eq!(row["p95_ms"], 95.0);
    assert_eq!(row["p99_ms"], 99.0);
    assert_eq!(row["max_ms"], 100.0);
    assert_eq!(row["requests_s"], 50.0);
    assert_eq!(row["payload_mib_s"], 100.0);
    assert_eq!(row["errors"], 0);
}

#[test]
fn single_upload_has_no_response_payload() {
    let p = parse("--profile upload --requests 1 --bytes 1024").unwrap()[0];
    let row = p.report(
        vec![Duration::from_millis(10)],
        Duration::from_millis(10),
        16384,
        262144,
        0,
    );
    assert_eq!(row["p99_ms"], 10.0);
    assert_eq!(row["request_bytes"], 1024);
    assert_eq!(row["response_bytes"], 0);
    assert_eq!(row["requests_s"], 100.0);
}

#[test]
fn window_limits_are_checked_before_starting_a_reactor() {
    let max = starfish_quic::MAX_VARINT;
    for option in ["--server-window", "--client-window"] {
        for window in [15, max] {
            let p = parse(&format!("--profile get {option} {window}")).unwrap()[0];
            assert_eq!(p.server_window.or(p.client_window), Some(window));
        }
        for window in [14, max + 1, u64::MAX] {
            assert!(parse(&format!("--profile get {option} {window}")).is_err());
        }
    }
}

#[test]
fn concurrent_opens_require_a_complete_headers_frame_even_during_warmup() {
    let args = "--profile multiplex --streams 2 --client-window 15 --server-window 15";
    for counts in ["--requests 2 --warmup 0", "--requests 1 --warmup 2"] {
        let err = parse(&format!("{args} {counts}")).unwrap_err();
        assert!(err.contains("HEADERS"), "{err}");
    }
    assert!(parse(&format!("{args} --requests 1 --warmup 1")).is_ok());
    for sweep in ["all", "smoke"] {
        let cases = parse(&format!("--profile {sweep} --streams 3")).unwrap();
        for p in cases {
            assert_eq!(p.streams, if p.kind == Kind::Multiplex { 3 } else { 1 });
        }
    }
}

#[test]
#[ignore = "runs all five HTTP/3 workloads over loopback UDP"]
fn loopback_smoke_and_small_window_multiplex() {
    let mut cases = parse("--profile smoke --streams 2 --timeout-secs 15").unwrap();
    cases.extend(parse("--profile multiplex --warmup 0 --requests 3 --streams 2 --server-window 64 --client-window 15 --timeout-secs 15").unwrap());
    for p in cases {
        let result = runner::run(p).unwrap_or_else(|e| panic!("{}: {e}", p.name));
        assert_eq!(result["profile"], p.name);
        assert_eq!(result["requests"], p.requests);
        assert_eq!(result["errors"], 0);
    }
}

#[test]
#[ignore = "exercises MAX_STREAMS replenishment over loopback UDP"]
fn delayed_stream_credit_does_not_abort_the_next_request() {
    let p = parse("--profile multiplex --streams 2 --requests 3 --warmup 0 --timeout-secs 15")
        .unwrap()[0];
    let row = runner::run_with_setup(p, |client| {
        // Reserve all but one of the server's 100 initial slots locally.
        // No bytes are sent on these streams. The second open needs the
        // first response to drain and a real MAX_STREAMS to arrive.
        for _ in 0..99 {
            client.connection_mut().quic_mut().open_bidi_stream()?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(row["requests"], 3);
    assert_eq!(row["errors"], 0);
    assert!(row["stream_credit_waits"].as_u64().unwrap() > 0);
}

#[test]
fn only_a_local_bidi_credit_refusal_is_retryable() {
    use starfish_http::HttpError;
    use starfish_quic::{QuicError, TransportErrorCode};
    for reason in [
        "unidirectional stream limit reached",
        "stream 4 exceeds remote Bidirectional stream limit 1",
    ] {
        let err = HttpError::Quic(QuicError::Transport(
            TransportErrorCode::StreamLimitError,
            reason.into(),
        ));
        assert!(!runner::waiting_for_bidi_credit(&err));
    }
    assert!(!runner::waiting_for_bidi_credit(
        &HttpError::ConnectionClosed
    ));
}

#[test]
fn dispatch_skips_cargo_filters_but_rejects_invalid_benchmark_arguments() {
    use std::process::ExitCode;
    let invoke =
        |args: &str| runner::dispatch(args.split_whitespace().map(str::to_owned).collect());
    assert_eq!(invoke("skip_list --exact"), ExitCode::SUCCESS);
    assert_eq!(invoke("--help"), ExitCode::SUCCESS);
    assert_eq!(invoke("--profile unknown"), ExitCode::from(2));
    assert_eq!(invoke("--client-window 14 --bench"), ExitCode::from(2));
}
