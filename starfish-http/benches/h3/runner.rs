//! Run the two HTTP/3 peers on one reactor, with an independent watchdog.

use super::profile::{self, Kind, Profile};
use bytes::Bytes;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde_json::{json, Value};
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_http::h3::H3HeaderFields;
use starfish_http::{H3Client, H3Driver, H3Event, H3Server, H3StreamHandle, HttpError};
use starfish_quic::{QuicClientConfig, QuicError, QuicServerConfig, TransportErrorCode};
use starfish_reactor::reactor::Reactor;
use std::cell::Cell;
use std::error::Error;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc;
use std::task::Poll;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Outcome = std::result::Result<Value, String>;

fn configs(p: Profile) -> Result<(QuicServerConfig, QuicClientConfig)> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.der().clone())?;
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut server = QuicServerConfig::new(
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())?,
    );
    let mut client = QuicClientConfig::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    if let Some(n) = p.server_window {
        server.initial_max_stream_data = n;
    }
    if let Some(n) = p.client_window {
        client.initial_max_stream_data = n;
    }
    Ok((server, client))
}

#[derive(Clone)]
struct Workload {
    headers: H3HeaderFields,
    request: Bytes,
    response: Bytes,
}

impl Workload {
    fn new(p: Profile) -> Self {
        let headers = p.headers();
        let data: Bytes = (0..p.bytes).map(|i| (i % 251) as u8).collect();
        let request = if matches!(p.kind, Kind::Upload | Kind::Connect) {
            data.clone()
        } else {
            Bytes::new()
        };
        let response = if p.kind == Kind::Upload {
            Bytes::new()
        } else {
            data
        };
        Self {
            headers,
            request,
            response,
        }
    }
}

// Consume fragments without constructing another copy of a large body.
fn consume(expected: &[u8], offset: &mut usize, data: &[u8]) -> Result<()> {
    if !expected[*offset..].starts_with(data) {
        return Err(format!("unexpected DATA at byte {offset}").into());
    }
    *offset += data.len();
    Ok(())
}

async fn serve(
    mut server: H3Server,
    p: Profile,
    work: Workload,
    finished: Rc<Cell<bool>>,
) -> Result<()> {
    let mut conn = server.accept().await?;
    let ok = vec![(":status".into(), Bytes::from_static(b"200"))];
    for _ in 0..p.warmup + p.requests {
        let (headers, mut exchange) = conn.accept_exchange().await?;
        if !work.headers.iter().all(|h| headers.contains(h)) {
            return Err("unexpected request headers".into());
        }
        if p.kind == Kind::Connect {
            exchange.send_response_headers(&ok).await?;
        }
        let mut offset = 0;
        while let Some(event) = exchange.recv().await? {
            let H3Event::Data(data) = event else {
                return Err("unexpected request event".into());
            };
            consume(&work.request, &mut offset, &data)?;
        }
        if offset != work.request.len() {
            return Err("truncated request body".into());
        }
        if p.kind != Kind::Connect {
            exchange.send_response_headers(&ok).await?;
        }
        if !work.response.is_empty() {
            exchange.send_data(&work.response).await?;
        }
        exchange.finish_send().await?;
    }
    // finish_send drains the send queue, but the tail may still need
    // retransmission. Keep driving the endpoint until the client sees FIN.
    while !finished.get() {
        conn.poll().await?;
    }
    Ok(())
}

fn check_status(event: Option<H3Event>) -> Result<()> {
    if matches!(event, Some(H3Event::Headers(fields)) if fields.iter().any(|(k,v)| k == ":status" && v == "200"))
    {
        Ok(())
    } else {
        Err("expected HTTP/3 status 200".into())
    }
}

struct Pending {
    handle: H3StreamHandle,
    start: Instant,
    received_status: bool,
    offset: usize,
}

// QUIC also uses STREAM_LIMIT_ERROR for peer violations and unidirectional
// opens. Only this local refusal from StreamManager::open_bidi is guaranteed
// to precede stream ID allocation. Fail closed if its diagnostic changes.
pub fn waiting_for_bidi_credit(error: &HttpError) -> bool {
    matches!(error, HttpError::Quic(QuicError::Transport(
        TransportErrorCode::StreamLimitError, reason
    )) if reason == "bidirectional stream limit reached")
}

async fn phase(
    driver: &mut H3Driver<'_>,
    p: Profile,
    work: &Workload,
    count: usize,
) -> Result<(Vec<Duration>, Duration, usize)> {
    let mut samples = Vec::with_capacity(count);
    let mut active = Vec::with_capacity(p.streams);
    let mut waiting_since = None;
    let mut credit_waits = 0;
    let started = Instant::now();
    while samples.len() < count {
        while active.len() < p.streams && active.len() + samples.len() < count {
            let start = waiting_since.unwrap_or_else(Instant::now);
            let handle = match driver.open(&work.headers).await {
                Ok(handle) => handle,
                Err(error) if waiting_for_bidi_credit(&error) => {
                    // Keep draining active replies, or drive QUIC below if idle.
                    // Retry the same request under the original profile watchdog.
                    if waiting_since.is_none() {
                        waiting_since = Some(start);
                        credit_waits += 1;
                    }
                    break;
                }
                Err(error) => return Err(error.into()),
            };
            waiting_since = None;
            {
                let mut stream = driver.exchange(&handle)?;
                if p.kind == Kind::Connect {
                    check_status(stream.recv().await?)?;
                    if !stream.is_tunnel() {
                        return Err("CONNECT was not established".into());
                    }
                }
                if !work.request.is_empty() {
                    stream.send_data(&work.request).await?;
                }
                stream.finish_send().await?;
            }
            active.push(Pending {
                handle,
                start,
                received_status: p.kind == Kind::Connect,
                offset: 0,
            });
        }
        // Give each active stream one turn, without waiting for a slower sibling.
        let mut progress = false;
        for i in (0..active.len()).rev() {
            let slot = &mut active[i];
            let event = driver.exchange(&slot.handle)?.try_recv().await?;
            let Poll::Ready(event) = event else {
                continue;
            };
            progress = true;
            if !slot.received_status {
                check_status(event)?;
                slot.received_status = true;
            } else {
                match event {
                    Some(H3Event::Data(data)) => consume(&work.response, &mut slot.offset, &data)?,
                    None if slot.offset == work.response.len() => {
                        samples.push(slot.start.elapsed());
                        active.swap_remove(i);
                    }
                    None => return Err("truncated response body".into()),
                    Some(_) => return Err("unexpected response event".into()),
                }
            }
        }
        if !progress {
            driver.drive().await?;
        }
    }
    Ok((samples, started.elapsed(), credit_waits))
}

type Setup = fn(&mut H3Client) -> Result<()>;

async fn benchmark(p: Profile, failed: mpsc::Sender<Outcome>, setup: Setup) -> Result<Value> {
    let (server_config, client_config) = configs(p)?;
    let server_window = server_config.initial_max_stream_data;
    let client_window = client_config.initial_max_stream_data;
    let work = Workload::new(p);
    let peer = work.clone();
    let server = H3Server::bind("127.0.0.1:0".parse()?, server_config).await?;
    let addr = server.local_addr();
    let finished = Rc::new(Cell::new(false));
    let observed = Rc::clone(&finished);
    let served = Reactor::with_local(|reactor| {
        reactor.spawn(async move {
            if let Err(error) = serve(server, p, peer, observed).await {
                let _ = failed.send(Err(format!("server: {error}")));
            }
        })
    });
    let mut client = H3Client::connect(addr, "localhost", client_config).await?;
    setup(&mut client)?;
    let mut driver = client.multiplex();
    phase(&mut driver, p, &work, p.warmup).await?;
    let (samples, elapsed, credit_waits) = phase(&mut driver, p, &work, p.requests).await?;
    finished.set(true);
    served.await;
    Ok(p.report(samples, elapsed, server_window, client_window, credit_waits))
}

// Keep the watchdog off the reactor. A failed peer can leave the other side
// waiting for a datagram. Failure can leave a detached worker until process
// exit, so callers must stop the run on the first error.
pub fn run(p: Profile) -> Outcome {
    run_with_setup(p, |_| Ok(()))
}

pub fn run_with_setup(p: Profile, setup: Setup) -> Outcome {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let reactor = Reactor::new();
        let failed = tx.clone();
        let task = reactor.spawn_with_result(async move {
            match benchmark(p, failed.clone(), setup).await {
                Ok(row) => Some(row),
                Err(e) => {
                    let _ = failed.send(Err(e.to_string()));
                    None
                }
            }
        });
        reactor.run();
        // Include reactor shutdown in the watchdog, outside the timed phase.
        let report = task.unwrap_result();
        drop(reactor);
        if let Some(row) = report {
            let _ = tx.send(Ok(row));
        }
    });
    let report = rx
        .recv_timeout(p.timeout)
        .map_err(|e| format!("benchmark worker: {e}"))??;
    worker.join().map_err(|_| "benchmark worker panicked")?;
    Ok(report)
}

pub fn dispatch(args: Vec<String>) -> ExitCode {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{}", profile::HELP);
        return ExitCode::SUCCESS;
    }
    // Cargo test --benches may pass a filter or test options without --bench.
    // Direct invocations (including the profiler) choose an explicit profile.
    if !args
        .iter()
        .any(|arg| arg == "--bench" || arg == "--profile")
    {
        eprintln!("h3 skipped: select a workload with --profile NAME (try --profile smoke)");
        return ExitCode::SUCCESS;
    }
    let cases = match Profile::parse(args.into_iter()) {
        Ok(profiles) => profiles,
        Err(e) => {
            eprintln!("{e}\n{}", profile::HELP);
            return ExitCode::from(2);
        }
    };
    for p in cases {
        match run(p) {
            Ok(row) => println!("{row}"),
            Err(error) => {
                println!("{}", json!({"profile":p.name,"errors":1,"error":error}));
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}
