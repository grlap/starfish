//! HTTP/3 loopback benchmark. One reactor drives both ends of a real QUIC
//! connection. Setup and warmup are outside the client latency samples.

mod profile;
mod runner;

fn main() -> std::process::ExitCode {
    runner::dispatch(std::env::args().skip(1).collect())
}
