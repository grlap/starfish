# HTTP/3 loopback benchmarks

Run from the workspace root. The standalone `h3` Cargo benchmark needs only the
crate's development dependencies. It generates a fresh localhost certificate,
trusts it for this run and binds an ephemeral IPv4 loopback UDP port.
Select the workload explicitly with `--bench h3`. The default Cargo bench
selection skips this target so filters for other benchmarks pass through.

```sh
cargo bench -p starfish-http --bench h3 -- --profile smoke
cargo bench -p starfish-http --bench h3 -- --profile all
cargo bench -p starfish-http --bench h3 -- --profile multiplex --streams 16 --requests 4096
```

## Workloads

Each profile uses one client, one server, one reactor and one QUIC connection.
Each measured operation opens a fresh bidirectional stream. The client uses
`H3Driver` and gives every active stream a turn before waiting for another
datagram. The server accepts streaming exchanges serially. Multiplex measures
overlapping client requests against that server. It does not measure parallel
server handlers.

| Profile | Request | Response | Max in flight | Warmup | Measured |
| --- | --- | --- | ---: | ---: | ---: |
| `get` | GET | 1 KiB | 1 | 32 | 1,024 |
| `multiplex` | GET | 1 KiB | 8 | 32 | 1,024 |
| `upload` | POST 256 KiB | empty | 1 | 4 | 128 |
| `download` | GET | 256 KiB | 1 | 4 | 128 |
| `connect` | 4 KiB tunnel DATA | 4 KiB tunnel DATA | 1 | 16 | 256 |

`all` runs these five cases in order. `smoke` (the default for `--bench h3`) performs one
warmup, up to 32 KiB per payload and three measured operations per case except
for eight in multiplex. Use it to verify a build. Its sample count is too
small for tail-latency comparisons.

The opt-in tests run all five smoke cases, refill two multiplex slots
with a 15-byte client window and a 64-byte server window, and exercise
a delayed MAX_STREAMS update with only one initial request slot left.

```sh
cargo test -p starfish-http --test h3_bench_profiles -- --ignored
```

For CONNECT the server accepts the tunnel, consumes and verifies the client
payload through FIN, then sends the same bytes back and finishes its half.
The measurement includes tunnel establishment on the existing connection.
Each peer checks the expected headers and payload bytes. A premature FIN,
an unexpected status or event, or a transport error fails the run.
The server continues polling for tail retransmissions until the client
validates the last response FIN.

## Comparing runs

```sh
cargo bench -p starfish-http --bench h3 -- --profile upload --bytes 262144 --server-window 16384
cargo bench -p starfish-http --bench h3 -- --profile upload --bytes 262144 --server-window 262144
cargo bench -p starfish-http --bench h3 -- --profile download --bytes 1048576 --client-window 65536
```

- `--requests` sets the measured count (1 to 1,000,000). `--warmup` accepts
  0 to 1,000,000. The measured phase starts after all warmup responses finish.
- `--bytes` sets each nonempty payload in bytes (1 to 8,388,608).
- `--streams` sets the maximum outstanding requests for `multiplex` (1 to 32).
  In `all` and `smoke` it changes only the multiplex case.
- `--server-window` and `--client-window` accept 15 through 2^62 − 1 bytes.
  These initial receive limits apply to every incoming stream direction,
  including the unidirectional control and QPACK streams. Starfish needs
  15 bytes of control-stream credit at startup. The upper bound is the
  largest QUIC variable-length integer. Connection credit stays at its default.
- For simultaneous GETs, the server window must also hold one complete
  encoded request HEADERS frame. The client opens the next request before
  reading earlier replies, and the serial server may still be sending one.
  The runner checks the encoded size before startup and reports the required
  minimum. For smaller windows select `--streams 1`.
- `--timeout-secs` bounds a complete profile, including setup, warmup and
  reactor teardown (1 to 86,400 seconds, default 120). Protocol deadlines
  still apply.

The program prints one JSON object per successful profile on stdout. On failure
it stops at the first error, reports the profile and reason and exits nonzero.
Discard the failed run. The error count is a fail-fast diagnostic.

| Fields | Meaning |
| --- | --- |
| `profile`, `requests`, `warmup`, `streams` | Workload, completed measurements, excluded warmups and effective concurrency limit |
| `stream_credit_waits` | Measured requests delayed by the peer's limit on bidirectional streams, counted once per request |
| `request_bytes`, `response_bytes` | Application payload per exchange in each direction |
| `server_window`, `client_window` | Actual initial per-stream receive credit in bytes |
| `elapsed_s`, `requests_s` | Wall time of the measured phase and completed requests per second |
| `payload_mib_s` | Sum of request and response payload bytes divided by 1,048,576 and elapsed seconds |
| `p50_ms`, `p95_ms`, `p99_ms`, `max_ms` | Client latency from starting stream open through validated response FIN, nearest rank in milliseconds |

The latency clock includes scheduling, flow control, body validation and
congestion waits. If a local open runs out of bidirectional stream credit
before allocating an ID, the client continues reading existing replies and
driving QUIC until MAX_STREAMS replenishes credit or the watchdog expires.
Retries keep the original start time. Other open errors fail the run. Certificate generation, connection setup, warmup and
sorting are outside the measurement. Throughput uses wall time even when
request lifetimes overlap. The client starts another request when a slot
frees up, so long delays reduce the offered rate. No external arrivals,
simulated latency or packet loss are injected.

Use the same revision, dependency versions, build profile and host, and keep
other load low. Repeat each case several times. Compare per-run results and
retain the original JSON lines. For p99 use at least 1,000 measured requests
where practical. Loopback numbers alone cannot establish a deployment SLA.

## CPU profiling on Linux

With Bash, Python 3 and GNU gprofng available, run one workload per capture.

```sh
bash starfish-http/scripts/profile-h3.sh get
bash starfish-http/scripts/profile-h3.sh multiplex --streams 16
bash starfish-http/scripts/profile-h3.sh upload --server-window 262144 --requests 1024
```

The helper asks Cargo for the exact optimized executable with debug symbols,
then starts only that process under the sampler. By default it collects
12,000 operations for GET, multiplex and CONNECT or 512 for each bulk transfer.
Use `--requests` to change the sample duration. The helper prints the output
directory under Cargo’s configured target directory and saves `result.json`, `run.log`, `functions.txt`, `calltree.txt`
and the native `cpu.er` experiment there.

The sampled stacks include both peers, setup and warmup. Exclusive CPU time
identifies functions doing work. It does not account for time blocked on
timers or datagrams. Compare latency and throughput using separate runs
without the profiler.
