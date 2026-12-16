//! Opt-in HTTP/3 server interoperability test for the external `loadgen-rs`
//! client. Set `STARFISH_LOADGEN_BIN` to override the executable path. Every
//! external invocation is bounded so a broken client cannot hang the test run.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rcgen::{CertifiedKey, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::ServerConfig;
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_http::h3::server::H3Server;
use starfish_quic::QuicServerConfig;
use starfish_reactor::reactor::Reactor;

mod support;

use support::{command_available, output_with_timeout, CommandOutcome};

const REQUESTS: usize = 4;
const LOADGEN_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const LOADGEN_RUN_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(unix)]
#[test]
fn background_drop_termination_error_falls_back_without_blocking() {
    support::assert_background_drop_termination_error_falls_back_without_blocking();
}

#[cfg(unix)]
#[test]
fn try_wait_error_cleans_up_without_blocking() {
    support::assert_try_wait_error_cleans_up_without_blocking();
}

#[cfg(unix)]
#[test]
fn wait_error_cleans_up_without_blocking() {
    support::assert_wait_error_cleans_up_without_blocking();
}

fn next_addr() -> SocketAddr {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    drop(socket);
    addr
}

fn generate_self_signed_cert() -> Result<CertifiedKey, rcgen::Error> {
    let subject_alt_names = vec!["localhost".to_string()];
    let mut params = rcgen::CertificateParams::new(subject_alt_names)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");

    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;
    Ok(CertifiedKey { cert, key_pair })
}

fn make_server_config(certified: &CertifiedKey) -> QuicServerConfig {
    let key_der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

    let mut server_tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key_der)
        .unwrap();
    server_tls.alpn_protocols = vec![b"h3".to_vec()];

    QuicServerConfig::new(server_tls)
}

fn loadgen_client() -> PathBuf {
    std::env::var_os("STARFISH_LOADGEN_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("loadgen-rs"))
}

fn loadgen_client_or_skip() -> Option<PathBuf> {
    let client = loadgen_client();
    if command_available(&client, LOADGEN_PROBE_TIMEOUT) {
        Some(client)
    } else {
        eprintln!(
            "skipping loadgen HTTP/3 interop test: set STARFISH_LOADGEN_BIN to a valid loadgen-rs binary"
        );
        None
    }
}

#[test]
fn h3_server_interops_with_loadgen_client() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Some(loadgen_client) = loadgen_client_or_skip() else {
        return;
    };

    let certified = generate_self_signed_cert().unwrap();
    let server_config = make_server_config(&certified);
    let addr = next_addr();

    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (result_tx, result_rx) = mpsc::channel::<Result<(), String>>();

    thread::spawn(move || {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let server = reactor.spawn_with_result(async move {
            let mut server = match H3Server::bind(addr, server_config).await {
                Ok(server) => {
                    let _ = ready_tx.send(Ok(()));
                    server
                }
                Err(err) => {
                    let message = err.to_string();
                    let _ = ready_tx.send(Err(message.clone()));
                    return Err(message);
                }
            };

            let mut conn = server
                .accept()
                .await
                .map_err(|e| format!("accept failed: {e}"))?;

            for index in 0..REQUESTS {
                let Some((stream_id, request)) = conn
                    .recv_request()
                    .await
                    .map_err(|e| format!("recv_request failed: {e}"))?
                else {
                    return Err(format!("server stopped after {index} requests"));
                };

                if request.method() != http::Method::POST {
                    return Err(format!("unexpected request method: {}", request.method()));
                }
                if request.uri().path() != "/loadgen" {
                    return Err(format!("unexpected request path: {}", request.uri().path()));
                }
                if request
                    .headers()
                    .get("user-agent")
                    .and_then(|value| value.to_str().ok())
                    != Some("starfish-loadgen-interop")
                {
                    return Err("missing loadgen user-agent header".into());
                }
                if request.body().as_slice() != b"ping-from-loadgen" {
                    return Err(format!("unexpected request body: {:?}", request.body()));
                }

                let response = http::Response::builder()
                    .status(http::StatusCode::OK)
                    .header("content-type", "text/plain")
                    .body(format!("starfish-loadgen-ok-{index}").into_bytes())
                    .unwrap();
                conn.send_response(stream_id, response)
                    .await
                    .map_err(|e| format!("send_response failed: {e}"))?;
            }

            Ok::<(), String>(())
        });

        reactor.run();
        let _ = result_tx.send(server.unwrap_result());
    });

    match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("server failed before loadgen client started: {err}"),
        Err(err) => panic!("timed out waiting for H3 server readiness: {err}"),
    }

    let url = format!("https://localhost:{}/loadgen", addr.port());
    let mut command = Command::new(&loadgen_client);
    command
        .args(["-n", &REQUESTS.to_string()])
        .args(["-c", "1"])
        .args(["-t", "1"])
        .args(["-m", &REQUESTS.to_string()])
        .args(["-4", "-k"])
        .args(["--method", "POST"])
        .args(["--data", "ping-from-loadgen"])
        .args(["-H", "user-agent: starfish-loadgen-interop"])
        .args(["--alpn-list", "h3"])
        .args(["--no-human", "--format", "jsonl"])
        .arg(&url);
    let output = match output_with_timeout(&mut command, LOADGEN_RUN_TIMEOUT).unwrap() {
        CommandOutcome::Exited(output) => output,
        CommandOutcome::TimedOut(output) => {
            let server_result = result_rx.recv_timeout(Duration::from_secs(2));
            panic!(
                "loadgen client {:?} timed out after {:?}.\nstdout:\n{}\nstderr:\n{}\nserver result: {:?}",
                loadgen_client,
                LOADGEN_RUN_TIMEOUT,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
                server_result,
            );
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let server_result = result_rx.recv_timeout(Duration::from_secs(2));

    assert!(
        output.status.success(),
        "loadgen client failed with status {}.\nstdout:\n{}\nstderr:\n{}\nserver result: {:?}",
        output.status,
        stdout,
        stderr,
        server_result,
    );
    assert!(
        stdout.contains("\"proto\":\"h3\""),
        "loadgen output did not report H3.\nstdout:\n{}\nstderr:\n{}\nserver result: {:?}",
        stdout,
        stderr,
        server_result,
    );
    assert!(
        stdout.contains(&format!("\"ok\":{REQUESTS}")),
        "loadgen output did not report {REQUESTS} successful requests.\nstdout:\n{}\nstderr:\n{}\nserver result: {:?}",
        stdout,
        stderr,
        server_result,
    );
    assert!(
        stdout.contains("\"err_total\":0"),
        "loadgen output reported request errors.\nstdout:\n{}\nstderr:\n{}\nserver result: {:?}",
        stdout,
        stderr,
        server_result,
    );
    assert!(
        stdout.contains(&format!("\"requests_completed\":{REQUESTS}")),
        "loadgen output did not report {REQUESTS} completed requests.\nstdout:\n{}\nstderr:\n{}\nserver result: {:?}",
        stdout,
        stderr,
        server_result,
    );

    match server_result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("H3 server task failed during loadgen interop: {err}"),
        Err(err) => panic!("timed out waiting for H3 server result: {err}"),
    }
}

#[cfg(unix)]
#[test]
fn external_command_timeout_kills_child_and_captures_diagnostics() {
    let mut command = Command::new("sh");
    command.args(["-c", "printf timeout-output; exec sleep 10"]);

    let started = Instant::now();
    let outcome = output_with_timeout(&mut command, Duration::from_millis(50)).unwrap();
    let CommandOutcome::TimedOut(output) = outcome else {
        panic!("command unexpectedly exited before the timeout");
    };

    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "timeout-output");
}

#[cfg(unix)]
#[test]
fn external_command_output_larger_than_pipe_capacity_does_not_deadlock() {
    const OUTPUT_BYTES: usize = 128 * 1024;
    let mut command = Command::new("sh");
    command.args(["-c", &format!("yes x | head -c {OUTPUT_BYTES}")]);

    let outcome = output_with_timeout(&mut command, Duration::from_secs(5)).unwrap();
    let CommandOutcome::Exited(output) = outcome else {
        panic!("large-output command was misreported as a timeout");
    };

    assert!(output.status.success());
    assert_eq!(output.stdout.len(), OUTPUT_BYTES);
}

#[cfg(unix)]
#[test]
fn external_command_grandchild_inheriting_output_does_not_extend_timeout() {
    struct ProcessGuard(i32);

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            // SAFETY: the shell reports the PID of the `sleep` process that
            // this test spawned solely to exercise inherited output.
            let _ = unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    let mut command = Command::new("sh");
    command.args([
        "-c",
        "sleep 10 & printf '%s' \"$!\" >&2; printf direct-output",
    ]);

    let started = Instant::now();
    let outcome = output_with_timeout(&mut command, Duration::from_secs(1)).unwrap();
    let CommandOutcome::Exited(output) = outcome else {
        panic!("direct child was misreported as a timeout");
    };
    let grandchild_pid: i32 = String::from_utf8(output.stderr).unwrap().parse().unwrap();
    let _grandchild = ProcessGuard(grandchild_pid);

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "direct-output");
}

#[cfg(windows)]
#[test]
fn background_command_termination_kills_windows_descendants() {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-Command",
        "$p = Start-Process powershell.exe -ArgumentList '-NoProfile -Command Start-Sleep -Seconds 120' -PassThru; [Console]::Error.WriteLine($p.Id); Start-Sleep -Seconds 120",
    ]);

    let started = Instant::now();
    let mut process = support::BackgroundCommand::spawn(&mut command).unwrap();
    let readiness_deadline = Instant::now() + Duration::from_secs(30);
    let grandchild_pid = loop {
        let stderr = String::from_utf8(process.stderr().unwrap()).unwrap();
        if let Some(pid) = stderr.lines().find(|line| !line.trim().is_empty()) {
            break pid
                .trim()
                .parse::<u32>()
                .expect("PowerShell reported a non-numeric descendant PID");
        }
        if let Some(status) = process.try_wait().unwrap() {
            panic!("command exited with {status} before reporting its descendant PID");
        }
        assert!(
            Instant::now() < readiness_deadline,
            "PowerShell did not report a descendant PID before the startup deadline"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let _output = process.terminate_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));
    let grandchild_pid = grandchild_pid.to_string();

    // `taskkill` succeeds only if the descendant survived the Job Object
    // termination. Running it also makes this regression self-cleaning if the
    // assertion ever fails.
    let survived = Command::new("taskkill")
        .args(["/PID", grandchild_pid.trim(), "/F"])
        .status()
        .unwrap()
        .success();
    assert!(!survived, "terminated descendant remained alive");
}

#[cfg(windows)]
#[test]
fn external_command_timeout_kills_windows_child() {
    let mut command = Command::new("cmd.exe");
    command.args(["/C", "ping -n 120 127.0.0.1 >NUL"]);

    let started = Instant::now();
    let outcome = output_with_timeout(&mut command, Duration::from_millis(100)).unwrap();

    assert!(matches!(outcome, CommandOutcome::TimedOut(_)));
    assert!(started.elapsed() < Duration::from_secs(5));
}
