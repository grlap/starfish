# HTTP/1.1 client and server guide

**Status:** IMPLEMENTED
**Crate:** starfish-http
**Key files:** `src/client.rs`, `src/h1/client.rs`, `src/h1/server.rs`, `src/h1/parser.rs`

Use HTTP/1.1 for request/response exchanges whose bodies fit in memory.
Both sides use `http::Request<Vec<u8>>` and `http::Response<Vec<u8>>`.
The parser accepts partial reads, but the application receives a complete body.
Even a chunked upload is buffered before the handler sees it.

| Starting point | API | What the caller owns |
|---|---|---|
| An HTTP or HTTPS URL | [`HttpClient`](../src/client.rs) | Keep a client per session to reuse its pool and cookie jar. |
| A connected stream | [`H1Client::new(stream)`](../src/h1/client.rs) | Establish TCP or TLS and send one request at a time. |
| A plaintext TCP address | [`HttpServer::bind(addr)`](../src/server.rs) | Call `accept().await` for each connection and schedule its handler. |
| An accepted TCP or TLS stream | [`H1Server::new(stream)`](../src/h1/server.rs) | Read requests and send final responses in order. |

The stream adapters require Starfish `AsyncRead + AsyncWrite`. `HttpClient`
uses HTTP/1.1 even for HTTPS. Select `H3Client` explicitly for HTTP/3.

## Two requests on one connection

The example uses `starfish-http`, `starfish-reactor`, `starfish-core` and
`http` 1.x. It needs [TCP loopback and a working reactor](VERIFICATION.md#h1-checks).
It binds an OS-assigned port before starting the client.
The server accepts exactly once, so the second POST exercises
connection reuse. The 1 MiB limits and five-second timeouts are example settings.
The example uses `unwrap` to fail on unexpected results. See
[Handling a connection](#handling-a-connection) for the server error paths.

```rust
use http::{Request, Response};
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_http::{H1Server, HttpClient};
use starfish_reactor::{cooperative_io::tcp_listener::TcpListener, reactor::Reactor};
use std::{net::SocketAddr, time::Duration};

async fn post_twice(addr: SocketAddr) -> Vec<Vec<u8>> {
    let mut client = HttpClient::new();
    client.set_read_timeout(Some(Duration::from_secs(5)));
    client.set_write_timeout(Some(Duration::from_secs(5)));
    client.set_max_raw_response_body_size(1024 * 1024);
    client.set_max_decoded_body_size(1024 * 1024);

    let mut replies = Vec::new();
    for text in ["first", "second"] {
        let request = Request::post(format!("http://{addr}/echo"))
            .body(text.as_bytes().to_vec())
            .unwrap();
        let response = client.send(request).await.unwrap();
        assert_eq!(response.status(), 200);
        replies.push(response.into_body());
    }
    replies
}

fn main() {
    let reactor = Reactor::new();
    let exchange = reactor.spawn_with_result(async {
        let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_task = Reactor::with_local(|r| r.spawn_with_result(post_twice(addr)));

        let (stream, _) = listener.accept().await.unwrap();
        let mut conn = H1Server::new(stream);
        conn.set_max_raw_request_body_size(1024 * 1024);
        conn.set_header_timeout(Some(Duration::from_secs(5)));
        conn.set_body_timeout(Some(Duration::from_secs(5)));
        conn.set_keep_alive_timeout(Some(Duration::from_secs(5)));
        for _ in 0..2 {
            let request = conn.recv_request().await.unwrap().unwrap();
            assert_eq!(request.method(), http::Method::POST);
            assert_eq!(request.uri().path(), "/echo");
            conn.send_response(Response::new(request.into_body()))
                .await
                .unwrap();
        }
        client_task.await
    });
    reactor.run();
    let replies = exchange.unwrap_result();
    assert_eq!(replies, [b"first".to_vec(), b"second".to_vec()]);
}
```

The server task returns the client's replies only after sending both echoes.
`FutureExtension::unwrap_result` polls once, so this test calls it after
`reactor.run()` returns. Inside a reactor task, use `.await` to wait for a result.

For a fixed plaintext address, `HttpServer::bind(addr).await?` wraps the
listener and `server.accept().await?` returns an `H1Server<TcpStream>` directly.
A service normally keeps accepting connections while earlier handlers run.
Bound the number of active handlers as well as the bytes per message.

## HTTPS and client policy

For HTTPS, pass an absolute `https://` URI to `HttpClient::send`. The default
TLS configuration uses Web PKI roots and offers `http/1.1` via ALPN.
With a custom configuration, the client accepts `http/1.1` or no negotiated
protocol. Any other selection returns `HttpError::LocalPolicy` before the
first HTTP request inside TLS, including after a proxy CONNECT.
`set_tls_config` and `set_proxy` each clear the idle pool. Use separate
clients for independent cookie jars.

Build the server configuration once, before accepting connections. This
workspace enables both AWS-LC and ring in `rustls` 0.23. Without a process
default, `ServerConfig::builder()` can panic because it cannot choose between
them. `HttpClient::new()` tries to install ring as the process default if none
is set. The example selects AWS-LC with `builder_with_provider` so the server
configuration works regardless of whether a client was created first.

Pass your DER certificate chain (leaf first) and matching private key to
`https_config`. For each accepted TCP stream, call
`accept_https(stream, config.clone()).await`. The five-second deadline covers
only the TLS handshake. The server offers HTTP/1.1 and requires no client
certificate.

```rust
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use starfish_http::H1Server;
use starfish_reactor::cooperative_io::{io_timeout::IOTimeout, tcp_stream::TcpStream};
use starfish_tls::{error::TlsError, tls_server::TlsServer};
use std::time::Duration;

fn https_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, rustls::Error> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let mut config = ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

async fn accept_https(
    stream: TcpStream,
    config: ServerConfig,
) -> Result<H1Server<TlsServer<TcpStream>>, TlsError> {
    let deadline = Some(IOTimeout::Duration(Duration::from_secs(5)));
    let tls = TlsServer::new_with_timeout(stream, config, &deadline).await?;
    Ok(H1Server::new(tls))
}
```

See the [HTTPS round trip](../tests/http_client_integration.rs) for test
certificates and a matching client trust store.

- **Timeouts.** Client read and write timeouts use a monotonic clock and
  default to `None`. For a new
  connection, `HttpClient` uses the shorter configured duration across TCP
  connection attempts, proxy negotiation and the TLS handshake. Name resolution
  is synchronous. The request write and flush share a deadline.
  Each response read starts a fresh timeout. A slow response
  or a redirect chain can therefore take longer than the configured duration.
- **Redirects.** The default is ten hops. Set `set_max_redirects(0)` to inspect
  the first redirect. The client derives `Host` from the URI and strips caller
  `Authorization` and `Cookie` headers when the origin changes.
  When POST follows 301 or 302, or a method other than GET or HEAD follows
  303, the client switches to GET. It drops the upload and its headers,
  including `Content-Range`, `Content-Digest`, `Repr-Digest`, `Digest` and
  `Last-Modified`, for all later hops.
  `Range` still selects response bytes. A 307 or 308 preserves the current
  method, body and metadata.
- **Proxies.** `ProxyConfig` supports HTTP and SOCKS5. HTTPS over an HTTP proxy
  uses a dedicated CONNECT negotiation internally. A successful HTTP/1.0 or
  HTTP/1.1 proxy reply starts the tunnel immediately after the headers, even
  if it includes `Content-Length` or `Transfer-Encoding`. The buffered H1 APIs reject
  successful application CONNECT tunnels and `101 Switching Protocols` because
  they cannot hand over the stream with its unread bytes.
- **Reuse.** `HttpClient` retains at most eight idle connections per pool key
  and 64 in total. Checkout and return prune expired entries across all keys
  before applying capacity limits.
  The global limit evicts connections by earliest last activity.
  The pool has a 60-second local idle limit. Both `HttpClient` and a direct
  `H1Client` retire connections one second before the peer's advertised
  `Keep-Alive: timeout`. A hint of
  one second or less disables reuse.
  The client treats `max` as a remaining request count. Each final response
  replaces the previous hints, including clearing omitted values.
- **Idle connections.** Before pool admission and again at checkout,
  the client discards connections with buffered input
  (including an incomplete TLS record), socket read readiness, EOF or a
  probe error. A complete HTTP response can precede a corrupt TLS record
  in the same read. The client returns that response and drops the failed
  transport before it can displace a healthy idle connection.
  A late TLS session ticket or key update can therefore cause a
  reconnect. `HttpClient` repeats the probe and checks the idle limit after
  encoding, immediately before the first write. If either check fails, it
  selects another connection for the unsent request. A peer can still close
  just after the check. Once a write starts, a failure ends the exchange
  without an automatic retry.
  A content-decoding error after complete framing permits reuse. A raw limit
  failure or cancellation during transport I/O prevents reuse.
- **Direct clients.** `H1Client::is_reusable()` checks HTTP framing and
  keep-alive policy only. For `H1Client<TlsClient<TcpStream>>`, check
  `client.is_reusable_with(|tls| !tls.has_buffered_input() && matches!(tls.get_ref().is_read_ready(), Ok(false)))`
  before the next request. Drop the client if the check fails. A successful
  check cannot predict future socket activity.
- **Cookies.** Each `Set-Cookie` field value can contain up to 4,096 bytes.
  For a live cookie, the stored name, equals sign, value, domain and path
  together must also fit in 4,096 bytes. A matching deletion such as
  `Max-Age=0` needs no storage. The field limit and `Secure` protection
  still apply to deletions. The jar retains
  50 cookies per domain and 3,000 overall. It removes expired entries before
  evicting the least recently used eligible cookie. Replacing a cookie or
  including it in the generated header refreshes its access time. Creation
  order breaks ties. A plaintext response cannot evict a
  `Secure` cookie. If every candidate is protected, the jar ignores the new
  cookie. The generated `Cookie` value includes complete pairs
  in longest-path-first order up to 4,096 bytes. At the first pair that
  would exceed the limit, the client omits that pair and all later pairs.
  A caller-supplied field wins.
- **Uploads.** The buffered client writes and flushes the full request before
  reading a response, even with `Expect: 100-continue`. Set a write timeout.
  A peer that declines the body can cause a write failure before the client
  sees the rejection.

## Choosing body limits

| Input | Default per message | Setter |
|---|---:|---|
| Request received by `H1Server` | 64 MiB | `set_max_raw_request_body_size` |
| Response received by either client before content decoding | 64 MiB | `set_max_raw_response_body_size` |
| Final decoded response on either client | 64 MiB | `set_max_decoded_body_size` |

Set request limits before reading a new request. The parser checks a declared
`Content-Length` at the end of the headers and charges chunked bodies as each
chunk size arrives. The server removes chunk framing and leaves content
decoding to the application. For example, a gzip upload reaches the handler
as compressed bytes.

Chunk-size lines, extensions and data delimiters share a separate allowance
per message. This is one eighth of the configured raw body limit, with a
1 MiB minimum. The default 64 MiB body limit allows 8 MiB of framing.
Each one-byte chunk needs at least five bytes of framing, so a stream of
tiny chunks can exhaust this budget well before the body limit. Batch small
events into larger chunks when latency permits.
Exceeding this local limit returns `HttpError::ChunkFramingTooLarge { limit }`.
Trailers have an independent 8 KiB limit. Discard the parser or decoder
after any parsing or limit failure.

For `Range` requests the client sends `Accept-Encoding: identity` by default.
Set `Accept-Encoding` yourself to request ranges of a coded representation.
If the server ignores the range and returns a complete `200` response, the
usual decoding rules apply.

An identity response uses only the raw limit. A `206 Partial Content` response
also uses only the raw limit. The client keeps byte ranges in their original
content coding so the offsets remain valid, including for multipart ranges.
A complete gzip, Brotli or Zstandard
response must also fit the decoded limit and the [decoder budgets](../README.md#response-body-limits).
These settings bound individual inputs. Budget separately for concurrent
requests, outgoing bodies, encoding buffers and decoder memory.

## Handling a connection

For a sequential server, answer each `Ok(Some(request))` from `recv_request`
before reading again. Send the final response even when the request asks for
`Connection: close`. Then check `is_reusable()` before continuing.
`Ok(None)` ends the receive loop. A truncated request can return
`HttpError::UnexpectedEof`.

| Event | Handler action |
|---|---|
| Several requests arrived together | Keep the same `H1Server`. It retains unread bytes. If reading ahead, send responses in request order. At most 1,024 requests can await final responses. |
| `TooManyPendingResponses` | Send the oldest outstanding final response before trying to read more requests. |
| `PriorResponsePendingForContinue` | Finish earlier responses and retry `recv_request`. The server can then send the pending `100 Continue` before reading more body bytes. |
| `RawRequestBodyTooLarge` or `ChunkFramingTooLarge` from `recv_request` | Answer earlier requests first if the connection permits. Use `send_error_response` once with 413. It adds `Connection: close`. A client can also encounter `ChunkFramingTooLarge` while reading a response. |
| Other terminal parse error | Answer earlier requests first if the connection permits. Use `send_error_response` once with a 4xx or 5xx status. It adds `Connection: close`. |
| Final response specifies `Connection: close` | Stop processing this connection. Later pipelined requests lose their response slots. |
| Response write interrupted or response abandoned | Retire the connection. Retrying a partial write or skipping a response would break message order. |

If an upload may still be arriving after your last response, call
`conn.shutdown(Duration::from_secs(5)).await?` before leaving the handler.
It consumes the server, sends TLS `close_notify` when applicable, closes the
TCP write side and discards input until EOF. An immediate drop with unread
data can reset the socket before the client sees a response such as `413`.

Over TLS, a peer that closes TCP without sending `close_notify` can cause
`shutdown` to return `UnexpectedEof`. The peer may already have received
the response, but the missing alert prevents confirmation of a clean TLS
shutdown. Retire the connection and avoid replaying the response.

Write shutdown and all reads share one **cancellation deadline**. Choose a
short interval. The drain has no byte cap, so a peer can keep the handler
busy for the full interval by continuing to send data. In this
example, after five seconds the reactor requests cancellation of pending I/O.
It keeps the buffers alive until the backend confirms completion, so the
handler may run longer. On Linux the reactor retries if the submission
queue was full. A stalled backend can still delay completion indefinitely.

With `Duration::ZERO`, shutdown consumes the server and returns `TimedOut`
without sending `close_notify`, explicitly half-closing TCP or draining input.
Custom streams must honor timeouts and implement write shutdown. The default
returns `Unsupported`.

For HTTP/1.0 requests send a final response without `Transfer-Encoding`.
The server handles persistence for a peer that asks for keep-alive. It
rejects both informational and transfer-coded replies to these requests.
The client also rejects HTTP/1.0 `Transfer-Encoding` metadata on HEAD and
304 replies. Successful CONNECT replies ignore framing fields.

If you cancel `recv_request`, resume on the same server **only if both**
conditions hold. Otherwise close the connection.

1. `conn.is_reusable()` returns `true`. The receive future can also write
   and flush an automatic `100 Continue`. Cancelling that write or flush
   makes the connection unusable.
2. The transport guarantees that cancelling a pending read loses no bytes.
   `H1Server` retains the partial request it has parsed, but `AsyncRead`
   alone provides no such guarantee for bytes still inside the transport.

Neither Starfish `TcpStream` nor `TlsServer` promises lossless read cancellation.
With either transport, close the connection after cancelling `recv_request`,
even when `is_reusable()` returns `true`.

### Request timeouts

Each `H1Server` limit defaults to `None` (unbounded). Configure the accepted
connection before calling `recv_request`. Each phase starts one monotonic
budget when it first needs I/O. Partial reads, a resumed receive and changes
to the configured limit leave that budget unchanged.

| Setter | What the limit covers |
|---|---|
| `set_header_timeout` | The first receive on a new connection, including a silent peer. On later requests the header budget begins once the request line has started, if the request line or headers still need input. |
| `set_body_timeout` | From parsing the headers of an incomplete body through the last byte of fixed or chunked input, including trailers. Waiting for earlier replies, writing and flushing an automatic `100 Continue` and reading the body share the budget. |
| `set_keep_alive_timeout` | From calling `recv_request` after an accepted request until the next request line starts. Time spent handling a request before the next call is excluded. |

The server parses pipelined bytes first. If the next request has started,
it skips the idle wait. One ignored leading CRLF leaves the idle clock
running, even if the two bytes arrive separately. A complete buffered
request needs no timer. A zero limit expires before the next I/O
in its phase. After `PriorResponsePendingForContinue`, the body clock
keeps running while the handler sends earlier responses. No background
timer frees the partial upload or interrupts an earlier response write.
The next `recv_request` checks expiry before sending `100 Continue`.
Bound handler work separately. The final shutdown drain has its own timeout.

On `HttpError::Io` with `ErrorKind::TimedOut`, stop reading. The server
discards the incomplete request and disables reuse. Finish any earlier
accepted responses in order. The last one carries `Connection: close`.
The timeout creates no response slot for the incomplete request. If the
automatic `100 Continue` write or flush times out, the peer may have
received a partial response. The server discards the request and disables
both directions. A later `recv_request` reports a terminal exchange.
Other transport errors such as a reset also disable reuse. They leave
any queued response headers unchanged because delivery may already
be impossible. Expiry requests cancellation and the reactor waits for
terminal completion.
Custom transports must honor the supplied timeouts.

## Verification and remaining work

Run the [focused tests](VERIFICATION.md#h1-checks) for parsing, connection
reuse, TLS and proxy behavior. The [V4 corpus](VERIFICATION.md#3-planned-artifacts)
already tests each framing case at every byte split in both the request and
response parsers. It checks error classification and the exact boundary of
each accepted message.

| Area | What remains to demonstrate |
|---|---|
| Parser validation | Fuzz the request, response and chunked parsers with arbitrary input and feed boundaries. See [V1](VERIFICATION.md#3-planned-artifacts). |
| Streaming | Deliver body chunks with bounded buffering and backpressure. Test cancellation mid-body and the next request on a persistent connection. |
| Performance | Measure HTTP/1.1 connection setup and reuse separately, including TLS, concurrency and body sizes. The [existing benchmarks](benchmarks.md) measure HTTP/3. |
| TLS and protocol handoff | Integrate TLS into the listener API. For Upgrade and CONNECT, preserve bytes read beyond the headers when transferring ownership. |
