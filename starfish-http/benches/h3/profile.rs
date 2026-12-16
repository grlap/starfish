//! Workload selection and reporting for the HTTP/3 loopback benchmark.

use bytes::Bytes;
use serde_json::{json, Value};
use starfish_http::h3::{frame::H3Frame, qpack::encoder::QpackEncoder, H3HeaderFields};
use starfish_http::H3Driver;
use starfish_quic::MAX_VARINT;
use std::time::Duration;

pub const HELP: &str = "cargo bench -p starfish-http --bench h3 -- --profile NAME [options]
Profiles: smoke (short sweep), all, get, multiplex, upload, download, connect
Options: --requests N --warmup N --bytes N --streams N (multiplex only)
         --server-window N --client-window N (each receive stream, 15 to 2^62-1 bytes)
         Concurrent multiplex requests must fit HEADERS in the server window.
         --timeout-secs N (per profile, default 120)
Output: one JSON object per profile. See starfish-http/docs/benchmarks.md.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Get,
    Multiplex,
    Upload,
    Download,
    Connect,
}

#[derive(Clone, Copy, Debug)]
pub struct Profile {
    pub kind: Kind,
    pub name: &'static str,
    pub bytes: usize,
    pub streams: usize,
    pub requests: usize,
    pub warmup: usize,
    pub server_window: Option<u64>,
    pub client_window: Option<u64>,
    pub timeout: Duration,
}

impl Profile {
    fn new(kind: Kind, smoke: bool) -> Self {
        let (name, bytes, streams, requests, warmup) = match kind {
            Kind::Get => ("get", 1024, 1, 1024, 32),
            Kind::Multiplex => ("multiplex", 1024, 8, 1024, 32),
            Kind::Upload => ("upload", 256 * 1024, 1, 128, 4),
            Kind::Download => ("download", 256 * 1024, 1, 128, 4),
            Kind::Connect => ("connect", 4096, 1, 256, 16),
        };
        Self {
            kind,
            name,
            streams,
            bytes: if smoke { bytes.min(32 * 1024) } else { bytes },
            requests: if smoke { streams.max(3) } else { requests },
            warmup: if smoke { 1 } else { warmup },
            server_window: None,
            client_window: None,
            timeout: Duration::from_secs(120),
        }
    }

    pub fn headers(self) -> H3HeaderFields {
        let method = match self.kind {
            Kind::Upload => "POST",
            Kind::Connect => "CONNECT",
            _ => "GET",
        };
        let mut headers = vec![
            (":method".into(), Bytes::from_static(method.as_bytes())),
            (":authority".into(), Bytes::from_static(b"localhost:443")),
        ];
        if self.kind != Kind::Connect {
            headers.push((":scheme".into(), Bytes::from_static(b"https")));
            headers.push((":path".into(), Bytes::from_static(b"/bench")));
        }
        headers
    }

    // The serial server can be sending reply A while the client opens B.
    // Opening B must not wait for the server to read more of its HEADERS
    // because the client starts reading A only after that open returns.
    fn check_open_credit(self) -> Result<(), String> {
        let Some(window) = self.server_window else {
            return Ok(());
        };
        if self.streams.min(self.requests.max(self.warmup)) < 2 {
            return Ok(());
        }
        // QPACK is stateless here. Every GET uses the same header block.
        let block = QpackEncoder::new()
            .encode_header_block_bytes(0, &self.headers())
            .map_err(|e| e.to_string())?;
        let mut wire = Vec::new();
        H3Frame::Headers(block)
            .encode(&mut wire)
            .map_err(|e| e.to_string())?;
        if window < wire.len() as u64 {
            return Err(format!(
                "concurrent multiplex needs --server-window >= {} bytes for request HEADERS",
                wire.len()
            ));
        }
        Ok(())
    }

    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Vec<Self>, String> {
        let mut name = String::from("smoke");
        let mut overrides = Vec::new();
        while let Some(key) = args.next() {
            // Cargo supplies --bench when invoking a harness-free target.
            if key == "--bench" {
                continue;
            }
            let value = args
                .next()
                .ok_or_else(|| format!("missing value for {key}"))?;
            if key == "--profile" {
                name = value;
            } else {
                let n = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid {key}: {value}"))?;
                overrides.push((key, n));
            }
        }
        let smoke = name == "smoke";
        let mut cases = Vec::new();
        for kind in [
            Kind::Get,
            Kind::Multiplex,
            Kind::Upload,
            Kind::Download,
            Kind::Connect,
        ] {
            let mut p = Self::new(kind, smoke);
            if !smoke && name != "all" && p.name != name {
                continue;
            }
            for (key, n) in &overrides {
                let n = *n;
                match key.as_str() {
                    "--requests" if (1..=1_000_000).contains(&n) => p.requests = n as usize,
                    "--warmup" if n <= 1_000_000 => p.warmup = n as usize,
                    "--bytes" if (1..=8 * 1024 * 1024).contains(&n) => p.bytes = n as usize,
                    "--streams"
                        if matches!(name.as_str(), "multiplex" | "smoke" | "all")
                            && (1..=H3Driver::MAX_STREAMS as u64).contains(&n) =>
                    {
                        if kind == Kind::Multiplex {
                            p.streams = n as usize;
                        }
                    }
                    "--server-window" if (15..=MAX_VARINT).contains(&n) => {
                        p.server_window = Some(n)
                    }
                    "--client-window" if (15..=MAX_VARINT).contains(&n) => {
                        p.client_window = Some(n)
                    }
                    "--timeout-secs" if (1..=86400).contains(&n) => {
                        p.timeout = Duration::from_secs(n)
                    }
                    _ => return Err(format!("unsupported option or value for {name}: {key} {n}")),
                }
            }
            p.check_open_credit()?;
            cases.push(p);
        }
        if cases.is_empty() {
            return Err(format!("unknown profile: {name}"));
        }
        Ok(cases)
    }

    pub fn report(
        self,
        mut samples: Vec<Duration>,
        elapsed: Duration,
        server_window: u64,
        client_window: u64,
        credit_waits: usize,
    ) -> Value {
        assert_eq!(samples.len(), self.requests);
        samples.sort_unstable();
        // Nearest rank. The same sample can represent p95 and p99 in a short run.
        let ms = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1].as_secs_f64() * 1000.0;
        let rps = samples.len() as f64 / elapsed.as_secs_f64();
        let request = if matches!(self.kind, Kind::Upload | Kind::Connect) {
            self.bytes
        } else {
            0
        };
        let response = if self.kind == Kind::Upload {
            0
        } else {
            self.bytes
        };
        json!({
            "profile": self.name,
            "requests": samples.len(),
            "errors": 0,
            "stream_credit_waits": credit_waits,
            "warmup": self.warmup,
            "streams": self.streams.min(self.requests),
            "request_bytes": request,
            "response_bytes": response,
            "server_window": server_window,
            "client_window": client_window,
            "elapsed_s": elapsed.as_secs_f64(),
            "requests_s": rps,
            "payload_mib_s": rps * (request + response) as f64 / 1048576.0,
            "p50_ms": ms(50),
            "p95_ms": ms(95),
            "p99_ms": ms(99),
            "max_ms": ms(100)
        })
    }
}
