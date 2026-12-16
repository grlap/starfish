# starfish-tls

Async TLS/SSL support for the Starfish reactor using rustls.

`TlsClient::new_with_timeout` and `TlsServer::new_with_timeout` apply one
deadline across all handshake reads, writes and flushes. Pass
`IOTimeout::Duration` for a monotonic budget or `IOTimeout::at_time`
for a wall-clock deadline. A TLS reader delivers buffered plaintext first,
even with a zero or expired timeout. If it needs more ciphertext, an
expired budget returns `TimedOut` before any transport read. A zero
timeout therefore cannot poll the socket for new TLS records.
After the buffered data, a peer's `close_notify`
returns EOF and a bare transport close returns `io::ErrorKind::UnexpectedEof`.

## Overview

`starfish-tls` provides TLS client and server wrappers that integrate with the `starfish-reactor` async I/O system. It uses rustls (a pure-Rust TLS implementation) for cryptographic operations, requiring no OpenSSL dependency.

## Features

- **Async TLS client** - Wrap any async stream with TLS encryption
- **Async TLS server** - Accept TLS connections with custom certificates
- **Timeout support** - Set deadlines for handshake, read, write, flush and write shutdown
- **Crypto provider** - Uses rustls with AWS-LC-RS by default
- **Stream-agnostic** - Works with any type implementing AsyncRead + AsyncWrite

## Quick Start

### TLS client

For a standalone client in `examples/tls-client/` inside the RustCoroutines
checkout, save this as `Cargo.toml`. Adjust the three paths if you move it.
The empty workspace table keeps the example independent of the parent workspace.

```toml
[package]
name = "tls-client"
version = "0.1.0"
edition = "2021"

[workspace]

[dependencies]
starfish-core = { path = "../../starfish-core" }
starfish-reactor = { path = "../../starfish-reactor" }
starfish-tls = { path = "../../starfish-tls" }
rustls = "0.23"
webpki-roots = "0.26"
```

Save the following as `src/main.rs` and run `cargo check` in the client directory.
Resolve the hostname before running the reactor because `to_socket_addrs`
can block. Pass the resulting socket address to TCP and the original DNS
name to TLS for certificate verification. The example tries the first
address and prints the first response chunk.

```no_run
use std::{error::Error, io, net::ToSocketAddrs};
use rustls::{ClientConfig, RootCertStore};
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_reactor::{
    cooperative_io::{
        async_read::AsyncReadExtension,
        async_write::{AsyncWrite, AsyncWriteExtension},
        tcp_stream::TcpStream,
    },
    reactor::Reactor,
};
use starfish_tls::tls_client::TlsClient;

fn main() -> Result<(), Box<dyn Error>> {
    let host = "example.com";
    let addr = (host, 443).to_socket_addrs()?.next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, host))?;
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.into() };
    let config = ClientConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();

    let reactor = Reactor::new();
    let response = reactor.spawn_with_result(async move {
        let stream = TcpStream::connect(addr).await?;
        let mut tls = TlsClient::new(stream, config, host).await?;
        let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        tls.write_all(request.as_bytes()).await?;
        tls.flush().await?;
        let mut buf = [0; 4096];
        let n = tls.read(&mut buf).await?;
        println!("{}", String::from_utf8_lossy(&buf[..n]));
        tls.close().await?;
        Ok::<(), Box<dyn Error>>(())
    });
    reactor.run();
    response.unwrap_result()
}
```

### TLS server

Call this helper inside a reactor task with a configured `rustls::ServerConfig`.
It accepts one local connection and echoes one chunk.

```no_run
use starfish_reactor::cooperative_io::{
    async_read::AsyncReadExtension,
    async_write::{AsyncWrite, AsyncWriteExtension},
    tcp_listener::TcpListener,
};
use starfish_tls::tls_server::TlsServer;

async fn echo_once(config: rustls::ServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    let mut listener = TcpListener::bind("127.0.0.1:8443").await?;
    let (stream, _) = listener.accept().await?;
    let mut tls = TlsServer::new(stream, config).await?;
    let mut buf = [0; 1024];
    let n = tls.read(&mut buf).await?;
    tls.write_all(&buf[..n]).await?;
    tls.close().await?;
    Ok(())
}
```

### Self-signed certificates in tests

Append this section to the standalone client's `Cargo.toml`.

```toml
[dev-dependencies]
rcgen = "0.13"
```

Save the code below as `examples/local_identity.rs` in the client project
and run `cargo run --example local_identity` there. It creates both TLS
configurations locally and exits without opening a socket.

Give the server its private key and add just the certificate to the
client's trust store. Use
`"localhost"` as the name in `TlsClient::new`, even when TCP connects to
`127.0.0.1`. A mismatched name or an untrusted issuer fails the handshake
with `TlsError::Tls(rustls::Error::InvalidCertificate(_))`.

```rust
use rustls::{ClientConfig, RootCertStore, ServerConfig, pki_types::PrivatePkcs8KeyDer};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let cert = identity.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der());
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let _server_config = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key.into())?;

    let mut roots = RootCertStore::empty();
    roots.add(cert)?;
    let _client_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(())
}
```

### Migration

The default build no longer exports
`accept_any_server_cert_verifier::AcceptAnyServerCertVerifier`. The deprecated
module remains behind the non-default `dangerous-insecure-testing` feature
for compatibility. Its verifier disables certificate and signature checks.
Migrate tests to a local trust store as shown above.

If you previously downcast the inner error of `TlsError::Io` to inspect
a rustls handshake failure, match `TlsError::Tls(error)` directly.
Transport errors, handshake timeouts and unexpected transport EOF still
use `TlsError::Io`.

## Modules

| Module | Description |
|--------|-------------|
| `tls_client` | `TlsClient<S>` wraps a stream and checks the peer using the supplied client configuration |
| `tls_server` | `TlsServer<S>` accepts a stream with the supplied server configuration |
| `error` | `TlsError` distinguishes invalid server names, rustls errors and transport errors during setup |

Both wrappers expose `protocol_version()`, `negotiated_cipher_suite()`,
`peer_certificates()` and `alpn_protocol()` after the handshake.

## AsyncRead/AsyncWrite Traits

`AsyncWrite::close()` has no deadline. It can wait indefinitely for the
transport to flush `close_notify` and leaves the transport open.
For a staged close, call `AsyncWrite::shutdown_write_with_timeout` with
`Some(IOTimeout::Duration(...))`. Both TLS
wrappers send `close_notify`, flush it and forward write shutdown to the
transport. The alert, partial writes, flush and half-close share one deadline.
On TCP you can continue reading until the peer closes its side.
After a successful close or write shutdown, `flush()` succeeds without
another transport call. New writes fail with `BrokenPipe`.
If the transport refuses the half-close with `Unsupported` after flushing
`close_notify`, shutdown returns that error. The TLS close remains complete.
You can still call `flush()` or `close()` without resending the alert.
If the budget expires before TLS queues the alert or after the alert flush
and before TCP half-close, shutdown returns `TimedOut` with the
`WriteShutdownDeadlineElapsed` payload. Retry shutdown with a fresh budget.
The first case still needs the alert. The second retries only the half-close.
A plain `TimedOut` gives no such guarantee.
An already expired deadline returns `TimedOut` before accepting plaintext,
queuing an alert or draining ciphertext. You can then supply a fresh deadline.
If the last ciphertext write consumes the budget, the transport still
receives the original deadline for its final flush. TCP has no buffered
output to flush. A buffered transport can still report a timeout.
Once a transport write or flush begins, an error or cancellation disables
further output (`BrokenPipe`). Drop the stream. This also applies when
rustls had no new ciphertext to flush. A custom transport can still have
buffered data whose delivery the wrapper cannot confirm.

On either wrapper, `has_buffered_input()` checks for plaintext, unread
ciphertext, an incomplete TLS record, EOF or a TLS input failure without
consuming bytes. Small reads drain authenticated plaintext before feeding
more buffered ciphertext to rustls. An incomplete
record still needs more input. If rustls rejects ciphertext or reports a fatal
packet error, reads return any earlier authenticated plaintext before
reporting the error. Further reads fail locally. A writer also reports any fatal
packet error retained by rustls before accepting data. Use `get_ref()` for
separate transport checks.

Both wrappers implement `AsyncRead` and `AsyncWrite`. Reading into an empty
buffer returns `Ok(0)` immediately, even with an expired timeout. This leaves
buffered input and any pending failure for the next nonempty read.

Extension traits provide convenience methods:
- `read()` - Read without timeout
- `write()` - Write without timeout
- `write_all()` - Write entire buffer
- `flush()` - Flush without timeout

## TLS Handshake

The TLS handshake is performed automatically during `TlsClient::new()` or `TlsServer::new()`. The handshake:

1. Exchanges TLS hello messages
2. Negotiates cipher suite and protocol version
3. Verifies certificates (client verifies server, optionally mutual)
4. Establishes encrypted channel

If the handshake fails, the constructor returns an error.

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-reactor` | Async I/O reactor (provides TcpStream, etc.) |
| `starfish-http` | HTTP protocol support |
| `starfish-core` | Core utilities |

## License

See the repository root for license information.
