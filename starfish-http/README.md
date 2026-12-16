# starfish-http

HTTP/1.1 and HTTP/3 for the Starfish runtime.

## Overview

`starfish-http` provides both HTTP/1.1 (RFC 9112) and HTTP/3 (RFC 9114) client and server implementations. HTTP/1.1 operates over TCP; the client supports optional TLS via `starfish-tls`, while the current `HttpServer` accepts plaintext TCP. HTTP/3 runs over QUIC (`starfish-quic`). All I/O is built on `starfish-reactor`'s `AsyncRead` / `AsyncWrite` traits.

Start with the [HTTP/1.1 client and server guide](docs/http1.md) for a loopback
example, TLS setup, body limits and connection reuse. The guide also explains
how to handle failed or cancelled exchanges.

## Modules

| Module | Description |
|--------|-------------|
| `h1::parser` | Incremental HTTP/1.1 request and response parser |
| `h1::encoder` | HTTP/1.1 request and response serialization |
| `h1::chunked` | Chunked transfer-encoding encoder and decoder |
| `h1::connection` | HTTP/1.1 keep-alive connection management |
| `h1::client` | `H1Client` — HTTP/1.1 client |
| `h1::server` | `H1Server` — HTTP/1.1 server |
| `h3::exchange` | Incremental HTTP/3 exchanges, CONNECT tunnels and multiplexed dispatch |
| `h3::frame` | HTTP/3 frame encoding and decoding |
| `h3::qpack` | QPACK header compression (RFC 9204) |
| `h3::connection` | HTTP/3 connection management over QUIC |
| `h3::client` | `H3Client` — HTTP/3 client |
| `h3::server` | `H3Server` / `H3ServerConnection` — HTTP/3 server |
| `h3::error` | HTTP/3 error codes (RFC 9114 §8) |
| `content_coding` | Internal bounded gzip, Brotli, and Zstandard response decoding; raw/identity bodies bypass its decoded-size ceiling |
| `client` | `HttpClient` — HTTP/1.1 client with pooling, TLS, cookies, redirects, and proxies |
| `server` | `HttpServer` — plaintext HTTP/1.1 TCP server |
| `pool` | Connection pool for HTTP/1.1 keep-alive reuse |
| `error` | `HttpError` and `ContentDecodingError` — non-exhaustive HTTP and decoding failures |

## Key Types & Traits

| Type | Description |
|------|-------------|
| `H1Client<S>` | HTTP/1.1 client, generic over any `AsyncRead + AsyncWrite` stream |
| `H1Server<S>` | HTTP/1.1 server connection handler |
| `H3Client` | HTTP/3 client over QUIC |
| `H3Server` | HTTP/3 server listener |
| `H3ServerConnection` | Per-connection HTTP/3 server state |
| `H3Exchange` / `H3Event` | Bidirectional request/response stream and its header, DATA and trailer events |
| `H3Driver` / `H3StreamHandle` | Cooperative client and server multiplexing on one connection |
| `H3Priority` | RFC 9218 extensible priorities |
| `H3Push` | Server push promise tracking |
| `H3DecodedPush` | Push ID, promised request headers and HTTP/3 response with the same decoding rules as regular replies |
| `HttpClient` | Unified HTTP/1.1 client with pooling, TLS, cookies, redirects, and proxies |
| `HttpServer` | Plaintext HTTP/1.1 TCP server |
| `HttpError` | Non-exhaustive error type covering I/O, TLS, QUIC, parsing, QPACK, resource-policy failures, peer-code-preserving `H3PeerStreamReset`, structural `Cleanup { cleanup, primary }` causality, retryable outbound `RequestCleanup` identities, and sticky `DeferredCleanupTerminal` failures |
| `ContentCoding` | Typed identifier for the supported gzip, Brotli, and Zstandard codings |
| `ContentDecodingError` | Non-exhaustive decoding failure that preserves codec identity and its underlying error source |
| `ConnectionPool` | HTTP/1.1 keep-alive connection pool |
| `ProxyConfig` / `ProxyKind` | Proxy configuration (HTTP CONNECT, SOCKS5) |
| `QpackEncoder` / `QpackDecoder` | QPACK header compression codec |
| `DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE` | Secure default ceiling for response bodies before content decoding (64 MiB) |
| `MAX_H3_RESPONSE_FRAMING_SIZE` | Default ceiling for retained regular-response HTTP/3 frame headers, non-DATA payloads, and decoded frame metadata (8 MiB) |
| `DEFAULT_MAX_DECODED_BODY_SIZE` | Secure default ceiling for final content-decoded response bodies (64 MiB) |

## HTTP/1.1 connection pooling

Previously, `ConnectionPool::put` discarded the incoming connection when
a key was full. It now keeps that connection and evicts the entry returned
first for that key. A capacity of zero disables retention. `take` returns
the most recently added entry first.

`HttpClient` groups connections by host, port, TLS and proxy. It keeps up
to eight idle connections per key and 64 overall. On checkout and return
it removes expired entries across all keys. A connection that expires
during response decoding cannot displace a live entry on return.
The global limit evicts the
connection with the earliest last activity, regardless of return order.
Both `HttpClient` and direct `H1Client` calls stop reusing a connection
one second before the peer's advertised idle timeout. If a pooled
connection expires or becomes readable before the first write, `HttpClient` finds another
connection for the unsent request. It never retries a failed write.
Direct clients can combine the HTTP checks with a transport probe using
[`H1Client::is_reusable_with`](docs/http1.md#https-and-client-policy).
For TLS, reject buffered input, including a failure saved after a complete
response.

## Response-body limits

HTTP/1.1 and regular HTTP/3 responses first pass an independent pre-decode wire
ceiling, `DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE` (64 MiB). HTTP/1 rejects an
oversized body-bearing `Content-Length` at the header boundary and checks
chunked and close-delimited accumulation incrementally. The public standalone
`h1::chunked::ChunkedDecoder` applies the same secure default and exposes
`with_max_output_size` for a custom ceiling. Its monotonically charged
per-message budget is not restored when incremental callers drain decoded
output with `take_body`. Because that public codec is
direction-neutral, request-side users deliberately receive the response-named
`RawResponseBodyTooLarge` policy error when they reuse it. HTTP/3 charges the declared payload
length of every DATA frame as soon as its complete frame header arrives, before
waiting for the payload. Exceeding the body ceiling returns
`HttpError::RawResponseBodyTooLarge`. Regular response streams separately
charge frame headers, non-DATA payloads, and one retained decoded-frame value
per frame against the framing budget, returning
`HttpError::H3ResponseFramingTooLarge`. Repeated empty DATA or ignored
extension frames therefore cannot grow either the whole-stream accumulator or
the decoded frame vector without consuming a memory-correlated budget. Known
control frames and HTTP/2-reserved frame types are rejected from their headers
before waiting for or decoding their declared payloads; that forbidden-frame
rejection applies to buffered request/response (bidirectional) streams, not to
control or push streams, which have their own validation. The framing budget
is independent of the DATA-body ceiling but its effective default is derived
from it: unless set explicitly, it is
`max(MAX_H3_RESPONSE_FRAMING_SIZE, body ceiling / 8)` (8 MiB at the 64 MiB
default, so default behavior is unchanged). One-eighth keeps retained framing
metadata proportional to the body policy a caller already accepted while
still admitting compliant responses fragmented down to roughly 350-byte
average DATA frames — QUIC-packet-sized fragmentation fits with ample margin.
An explicit `set_max_response_framing_size` always wins; highly fragmented
responses consume whichever budget is in force faster.
The body limit applies equally to identity responses and compressed wire input.
Neither regular-response setting applies
to request bodies or to HTTP/3 pushes, whose raw bodies retain their separate
fixed 1 MiB bound.

`H3Client::recv_push()` returns the raw push. `recv_push_decoded()` consumes
the next push from the same queue and applies the regular response decoder
and its configured decoded-size limit. It preserves representation headers
for HEAD promises. A decoding error consumes only the affected push.

Low-level HTTP/3 reads, push promises and QPACK decoding expose
`h3::H3HeaderFields`, an ordered `Vec<(String, bytes::Bytes)>`. Field values
retain their wire bytes, including non-UTF-8 values and repeated fields.
Call `value.as_ref()` for a byte slice or `std::str::from_utf8(&value)` when
the field's syntax requires text. Existing text send methods accept `&str`
pairs; the corresponding `send_request_fields`, `send_response_fields` and
`send_push_fields` methods accept the byte-valued fields directly.

HTTP/1.1 requests require one valid `Host` field. For absolute-form requests,
the URI authority supplies the host exposed to the application. The low-level
HTTP/1 encoder emits an empty `Host` when neither the URI nor the caller
supplies an authority. In HTTP/3, a regular request with only `Host` gets the
same absolute URI as one with `:authority`. An `OPTIONS *` request preserves
the asterisk and exposes its authority in `Host`.

The HTTP/1 parser and low-level encoder require a `CONNECT` target in
`host:port` form. HTTP/3 applies the same port requirement to `:authority`.
When the high-level HTTP client builds a `CONNECT` request from a URL, it
writes the destination port explicitly, including the scheme's default.

Buffered server request bodies are bounded symmetrically by
`DEFAULT_MAX_RAW_REQUEST_BODY_SIZE` (64 MiB). `H1Server` and
`RequestParser::with_max_raw_request_body_size` reject an oversized H1
`Content-Length` declaration before reading any payload byte and bound
chunked accumulation incrementally at each declared chunk.
`H3ServerConnection` (via `set_max_raw_request_body_size`) and the direct
`H3Connection` server role charge declared request DATA lengths from complete
frame headers before payload arrival, and additionally bound retained request
framing with `MAX_H3_REQUEST_FRAMING_SIZE` (8 MiB,
`set_max_request_framing_size`). Oversized requests fail with
`HttpError::RawRequestBodyTooLarge` (framing floods with
`HttpError::H3RequestFramingTooLarge`); the rejection is stream-scoped on H3
(reset `H3_EXCESSIVE_LOAD`, connection stays usable) and is answerable once on
H1 through `send_error_response`, typically with `413 Content Too Large`.
On each `H1Server`, `set_header_timeout`, `set_body_timeout` and
`set_keep_alive_timeout` independently limit [request waits](docs/http1.md#request-timeouts).
All three default to unbounded.
After the final reply, call [`H1Server::shutdown(timeout)`](docs/http1.md)
to half-close the transport and drain any upload still in progress.
The timeout sets a cancellation deadline. Pending I/O can outlast it because
the reactor must wait for backend completion before releasing buffers.
Identity and content-encoded request bodies consume the same raw ceiling;
servers never content-decode request bodies.

Buffered HTTP/1.1 and HTTP/3 clients send `Accept-Encoding: identity` for `Range`
requests unless the caller supplies an `Accept-Encoding` header.
Streaming HTTP/3 exchanges such as `H3Client::open_exchange` use your
fields as supplied. Add `accept-encoding: identity` yourself if needed.
The shared client decoder preserves `206 Partial Content` responses in their
original content coding. Range offsets refer to these bytes. The raw body
limit applies to single and multipart ranges. The decoded limit does not.

For complete representations, clients cap the final content-decoded representation
at `DEFAULT_MAX_DECODED_BODY_SIZE` (64 MiB), preventing a small gzip, Brotli, or
Zstandard response from expanding without bound. Bodies that undergo content
decoding must fit both limits. Identity responses use the raw limit. Up to three
stacked codings are decoded as one streaming pipeline. A shared budget charges
the raw encoded size and every layer's output; its ceiling is four times the
final limit plus 1/64 of that limit and 256 KiB of base allowance for format
overhead and decoder read-ahead. Brotli permits its full standard 16 MiB window,
while Zstandard uses the remaining decoder-window schedule derived from the
final ceiling.

Each Zstandard layer retains an 8 MiB interoperability floor; Zstandard-only chains
at the 64 MiB default permit 64/32/16 MiB per layer for one/two/three layers.
Brotli allocations reduce the Zstandard allowance in mixed chains. Aggregate
codec-window state never exceeds
64 MiB per in-flight response at the default, and a shared per-reactor-thread
ledger additionally caps the summed Brotli/Zstandard window reservations of
all concurrently in-flight decodes at 256 MiB
(`DECODER_WINDOW_AGGREGATE_BUDGET`). A reactor can wait for capacity for up to
64 additional decodes before returning `ContentDecodingWindowBudgetExhausted`.
Identity and gzip-only chains reserve no window budget. Raw input and layer
output share a 256 KiB scheduling slice, including reads that produce no final
body bytes. Brotli rejects the non-standard large-window extension, and
its declared standard window is checked before ring allocation. Zstandard frames
requiring larger windows are rejected with
`HttpError::ContentDecodingWindowTooLarge`; the unsupported non-standard Brotli
large-window extension returns
`ContentDecodingError::UnsupportedExtension`. The Zstandard policy
intentionally rejects some `zstd --long` and `zstd --ultra` output that
previously decoded. The Brotli pre-allocation check mirrors
`brotli-decompressor` 5.0.3's internal LSB-first `DecodeWindowBits` grammar
(verified unchanged from 4.0.3 during the 2026-11 upgrade review). The pin is
exact, so routine `cargo update` cannot advance it: review every newer release
or security advisory deliberately, revalidate the `DecodeWindowBits` contract
and the prefix-policy tests, and update the pin and this README together.
6.x adoption is tracked separately (`w-2285bae187de`) because its dynamic
ring buffer changes allocation behavior this policy reasons about.
Repeated
`Content-Encoding` field lines are combined in wire order, and coding tokens are
case-insensitive.
Invalid non-ASCII coding values and unsupported codings fail closed without
mutating the response.

Use `set_max_raw_response_body_size` and `set_max_decoded_body_size` on
`H1Client` or `H3Client` to configure the independent protocol-specific
ceilings. `H3Client::set_max_response_framing_size` configures the separate H3
framing budget. `H3Connection` exposes both response-wire setters for direct
split-API users; those setters select the client role and report an error if it
cannot be selected, including an already-selected server role or incompatible
buffered peer control state. Direct H1 parser users can construct
`ResponseParser::with_max_raw_response_body_size` for the same policy.
`HttpClient` drives HTTP/1.1 only and propagates both values to each internal
`H1Client`; configure an `H3Client` directly for HTTP/3. Responses exceeding
the final ceiling return
`HttpError::DecodedBodyTooLarge`, while stacked decoding that exceeds its
cumulative budget returns `HttpError::ContentDecodingBudgetExceeded`. Excessive
layer depth and decoder-window refusals have their own policy error variants.
Corrupt streams and unsupported or invalid coding metadata return
`HttpError::ContentDecoding`.
Even a zero final-body ceiling retains the 256 KiB base cumulative allowance for
codec framing and intermediate work, plus a fixed 8 MiB interoperability floor
for each Zstandard window and full support for Brotli's standard 16 MiB maximum;
the setter does not reduce those values.
The codec runs on the caller's thread and yields between work slices when
running on a Starfish reactor. A custom HTTP/1 transport can also decode
responses outside the reactor.

Both 64 MiB defaults are intentional behavior changes: callers that accept
larger wire bodies or decoded artifacts must raise the applicable ceiling
explicitly. `ResponseParser::take_response` now rejects incomplete messages
instead of releasing a partial body and restoring accumulation capacity.
Making `HttpError`,
`ContentDecodingError`, and `ContentCoding` non-exhaustive is also an intentional
source-level compatibility break for downstream exhaustive matches, preventing
later error or coding additions from repeating that break. Content-coding
tokens are now case-insensitive, concatenated gzip
members are fully decoded, and malformed trailing bytes after gzip, Brotli, or
Zstandard streams fail closed. HTTP/1.1 framing is also stricter for both
clients and servers: Transfer-Encoding plus Content-Length, bare-LF message
lines (including embedded LF), malformed status-code delimiters or ranges,
unsupported or repeated transfer codings, malformed chunk extensions, and
invalid header or trailer field names are
rejected consistently by the request parser, response parser, and public
chunked decoder. For HTTP/1.1 requests, a transfer coding list must end in
`chunked` without parameters. Invalid framing calls for 400 and close.
A well-framed chain with unsupported codings returns
`HttpError::UnsupportedTransferCoding` so servers can select a 501 response.
HTTP/1.0 messages with transfer coding fail and prevent reuse, including
when a HEAD or 304 response carries the field as metadata. A successful
proxy CONNECT ignores framing fields and starts the tunnel at the end of
the headers for both HTTP/1.0 and HTTP/1.1. The parsers
and standalone decoder budget one eighth of the raw body limit for chunk
framing per message, with a 1 MiB minimum. Exceeding this allowance returns
`HttpError::ChunkFramingTooLarge`. Body and trailer limits remain separate.
Body-bearing responses currently decode only the
`chunked` transfer coding, so otherwise valid chains such as `gzip, chunked` fail with that typed
unsupported-coding error rather than exposing still-transfer-coded bytes. A present `Transfer-Encoding` field must contain at least one
coding; an empty or comma-only value fails closed. Chunk-size lines are capped at 1 KiB, which accommodates
signature-sized extensions while bounding incomplete-line buffering, and trailing whitespace after
the hexadecimal size is rejected rather than treated as legacy optional whitespace.
The public buffered H1 encoders are fallible: body-bearing messages accept only
one `chunked` transfer coding, serialize the buffered body as a complete chunked
message including the final zero chunk, and reject other chains rather than
advertising framing they did not emit. HEAD and 304 transfer-coding metadata
remains bodyless.
Response status lines tolerate an omitted reason phrase and its otherwise
required separator for compatibility, but any present suffix must begin with a
space. Parsed chunked messages are exposed as buffered representations: `Transfer-Encoding`,
`Trailer`, and any wire `Content-Length` are replaced by the exact decoded
`Content-Length`. The H1 server ignores one leading CRLF before a request line
and retains bytes for a pipelined next request
instead of discarding them when both requests arrive in one read. A request
declaring `Connection: close` ends the receive boundary, so already-buffered
later request bytes are never surfaced. Sending a response that declares
`Connection: close` likewise latches the connection non-reusable and discards
buffered pipelined requests. Responses must follow FIFO request
order; sending without a pending request fails,
no more than 1024 unanswered requests are retained,
and abandoning or partially writing an exchange disables later response writes
on the connection. After terminal request parsing fails, the server can send
one 4xx/5xx response with `Connection: close` once all earlier pipelined requests
have received their ordered responses. Client delivery normalizes every buffered,
body-bearing response to representation framing by removing wire
`Transfer-Encoding`/`Trailer` and setting the exact `Content-Length`, even when
no content coding was present. Legal Transfer-Encoding or Content-Length
metadata is preserved individually on HEAD and 304 responses without enabling
a message body, but the two fields are never accepted together; both
framing fields are forbidden on 1xx and 204 responses. Status 205 likewise
forbids content, but retains ordinary HTTP/1.1 framing: the parser accepts a
zero Content-Length, a final zero chunk, or an empty close-delimited response
and rejects any actual content. The response encoder
strips forbidden framing and content from 1xx/204 responses, canonicalizes 205
to `Content-Length: 0`, and suppresses content for 304. The standalone public
`encode_response` function cannot infer that a response answers `HEAD`; the
method-aware `H1Server` response path suppresses `HEAD` content and preserves or
derives descriptive metadata for those bodyless responses. The fallible buffered encoders reject
Transfer-Encoding plus Content-Length, parse repeated Content-Length list values
as identical decimal integers, require body-bearing lengths to match the exact
buffered body, and emit one canonical length. The method-aware server path for
HEAD and the standalone 304 path may retain a validated descriptive length for
their suppressed representation. Successful CONNECT responses ignore any
`Content-Length` or `Transfer-Encoding` fields as required by RFC 9110 and stop
at the header boundary. Non-success CONNECT responses use ordinary response
framing and content decoding, so a fully consumed response can remain reusable;
successful responses are rejected by `H1Client`, which has
no tunnel-handoff API. `H1Server` also rejects successful CONNECT responses
because its buffered response API cannot hand off a live tunnel stream; the
unified client's dedicated proxy CONNECT path applies
the same header-boundary semantics, consumes at most 16 interim responses, and remains
the supported tunneling entry point. It reports a non-success proxy status from
its headers without waiting for an optional error body or EOF. Protocol-switching 101 responses are rejected because
the client cannot hand buffered upgraded-protocol bytes to callers, and no more
than 16 interim responses are accepted per exchange. HTTP/3 validates every
initial, trailer, PUSH_PROMISE, and pushed-response field section, rejects
connection-specific fields, malformed request pseudo-header values (including
missing authority/Host or disagreeing `:authority` and `Host`, asterisk-form
paths outside `OPTIONS`), client-created push streams, and edge
whitespace forbidden by RFC 9114, accepts only a bounded comma list whose
nonempty `TE` members are `trailers`, and
rejects DATA on HEAD, 1xx, 204, 205, and 304 responses in both receive and outbound
final-response APIs. Repeated `Content-Length` values must be identical decimal
values and, except for legal descriptive HEAD/304 metadata, must match the exact
DATA length; the field is forbidden on 1xx and 204 responses, while 205 permits
only zero. Outbound requests, responses, push promises, and pushed responses
honor the peer's `SETTINGS_MAX_FIELD_SECTION_SIZE` before QPACK or transport
mutation. Both local HTTP/3 drivers advertise their matching 256 KiB decoded
field-section ceiling; exceeding it surfaces a typed policy error and resets
only the affected stream rather than misclassifying the input as connection-fatal
QPACK corruption. Request `PRIORITY_UPDATE` identifiers must name in-limit client-initiated
bidirectional streams; RFC 9218 permits the update to arrive before the request
stream because HTTP/3 streams are independently ordered. The endpoint server applies request priority hints and valid updates to competing
responses submitted with `H3ServerConnection::send_responses`. Urgency determines the
relative share of bytes. Incremental responses use smaller bursts, and streams waiting for
flow-control credit yield their turn.

### HTTP/3 buffered requests and streaming exchanges

`H3Client::open_exchange` and `H3ServerConnection::accept_exchange` expose raw headers
and body chunks before FIN. These single-stream calls borrow the connection until
the exchange is dropped. For buffered requests, `send_request` returns a stream ID
so the client can submit multiple requests before collecting responses.
While waiting for a reply or for upload credit, the client can read ahead
on buffered replies, including an early reply to the current POST. A blocked
upload also processes control streams and server pushes, and wakes for
missing stream type bytes even on a quiet socket. This lets a server
finish a large reply or push before reading the POST. If the server stops
the upload early, `send_request` still returns the stream ID. Use
`recv_response` to collect the reply or its reset. The ID alone does not
confirm that the server received the whole body.
Cancelling a buffered upload or reaching its 30-second deadline abandons
both directions. Even after QUIC accepts FIN, a drain timeout discards any
prefetched response because the client has yet to return its stream ID.

Collect the response containing `PUSH_PROMISE` before waiting for its push.
`recv_push` and `recv_push_decoded` read ahead on outstanding buffered
responses so a serial server can finish those replies before sending the
push. If the allowance stays full for 30 seconds without progress on a
promised push, collect the buffered replies and retry the push wait.

Read-ahead shares an 8 MiB wire-byte limit per connection. This includes
complete replies awaiting collection. Reading through FIN frees QUIC
connection credit so the server can send the next reply even when the
caller collects them in reverse order. At capacity the client pauses
read-ahead and QUIC applies backpressure to the other
streams. The selected read can still finish. If it makes no progress for
30 seconds while the allowance is full, it times out. If QUIC temporarily
refuses to reset a failed read, the client retries on subsequent drives,
including for one-shot `send` calls. For large serial
replies, read in server send order or use the streaming driver. Always
receive each outstanding response or call `abandon_response` to free its
prefix. If QUIC temporarily refuses cancellation, `abandon_response`
returns the error but releases the prefix immediately. The client stops
reading that response and retries the reset on subsequent drives.
Dropping a pending `recv_response` abandons that reply, preserves
the request FIN and leaves sibling responses readable. A body or framing
limit error stays with the affected response.
Keep each response on one read API. If a raw QUIC read consumes part of a
buffered reply, selecting it returns `HttpError::LocalPolicy` on a gap.

#### Migrating between buffered and streaming requests

Before switching to streaming, call `recv_response` or `abandon_response`
for each outstanding buffered request. Both `open_exchange` and
`driver.open` return `HttpError::LocalPolicy` before allocating a stream
while a buffered response is outstanding. This includes a read-ahead error
waiting for collection. If you already borrowed the driver, drop it to
regain the client. The buffered replies are still available.

#### Multiplexing, limits and interoperability

HTTP/3 startup requires at least 15 bytes of `initial_max_stream_data` and
17 bytes of `initial_max_data` on each side. These minima cover the control
stream type, SETTINGS, MAX_PUSH_ID and the two QPACK stream types.
`H3Client::connect` and `H3Server::bind` reject smaller local windows with
`HttpError::LocalPolicy` before socket setup. Direct `H3Connection` users
get the same check when opening control streams. For regular traffic, size
the windows for concurrent requests and control traffic.

To keep a CONNECT tunnel open while other streams progress, call `multiplex()`
on the client or server connection. Keep the resulting `H3Driver` for the whole
session. The client obtains handles with `driver.open(&headers).await?`.
The server calls `driver.try_accept().await?` and reads the initial
`H3Event::Headers` on each new handle. Calling `send_response_headers`
before reading those headers returns `HttpError::LocalPolicy`. Other requests
can proceed while a field block is incomplete. Select each new handle promptly.
The header timeout includes time waiting for the application to select the
handle, even when the complete field block has already arrived.

Dropping a pending server `recv_request` after stream selection cancels that
request. A later `try_accept` skips it while cleanup is pending. Other requests
on the connection remain available.
Direct `H3Connection::read_request` also cancels on drop and retries refused
cleanup on subsequent drives. Start each request at byte zero. After raw QUIC
reads consume part of a request, a fresh buffered reader rejects the suffix.

Select each handle in turn with `driver.exchange(&handle)?`. Dropping the view
preserves its parser and pending writes. Use `try_recv`, `try_send_data` and
`try_finish_send` on those views, then `driver.drive().await?` if no stream
made progress. Both peers use a 10 ms idle UDP polling slice. An idle loop
can wake about 100 times per second. When no streams need service, wait for
application work before driving the client again. Blocking
operations on a view occupy the driver until they return.
Dropping a handle schedules cleanup on the next driver operation or driver drop.
Use `driver.exchange(&handle)?.reset(code)?` for explicit cancellation.
Dropping the driver releases all its streams and invalidates the handles.

The server selects the lowest readable request ID after excluding assigned
streams and pending cleanup. A request missing byte zero occupies no handle.
While the connection is driven, the server cancels that request if the gap
persists for the request-read timeout from the first explicit STREAM frame,
including an empty opener without FIN. QUIC measures transport drive time.
Pauses between calls cost no gap budget. A shared socket receive counts
even if another connection owner drives the endpoint.
A late first byte still triggers cancellation if the server checks after
arrival. For a timely first byte the usual request deadline starts at
acceptance. Direct buffered reads, blocked uploads, control writes and sends waiting for
queued DATA and FIN to leave QUIC also wake for earlier gaps on other
streams. Handling a gap preserves the original read or send deadline.
Both clients and servers apply a fixed 30 s limit to a missing first byte
on an incoming unidirectional stream, independent of the request timeout.
An expired untyped stream closes the connection with `H3_EXCESSIVE_LOAD`
because the receiver cannot tell whether it is critical. Peers that create
streams lazily should send the type byte promptly after opening each stream.

The driver supports 32 live streams. At capacity, a client open returns
`HttpError::LocalPolicy` and server `try_accept` returns `Ok(None)`. Each driver
operation checks the original deadline of every incomplete request. Expired
requests are cancelled and their handles become inactive even when another
stream is selected. The timer includes time the owner spends on other streams.
Select new handles promptly so buffered headers are parsed before expiry.
Each stream retains one incomplete field block of at most
512 KiB (or the smaller configured limit), one 16 KiB receive fragment and one
16 KiB DATA write plus framing. Client request fields have a 256 KiB limit using
HTTP/3 field-section accounting. Unread bytes remain subject to QUIC flow control.
The 32 handles together can occupy up to
`min(initial_max_data, 32 × initial_max_stream_data)` bytes of QUIC credit.
The defaults allow 512 KiB out of 4,800 KiB on servers and 8 MiB out of
75 MiB on clients. If you lower the aggregate window
or increase the per-stream window, leave room for control and QPACK streams
alongside idle requests. Streaming handles never use the buffered client's
read-ahead allowance.

For large uploads and CONNECT tunnels, the default server receive window
allows roughly 16 KiB per round trip on one stream, about 160 KiB/s at
100 ms RTT. Increase `QuicServerConfig::initial_max_stream_data` for higher
rates and size `initial_max_data` for concurrent uploads and control traffic.

QUIC now returns receive credit on reads or explicit discards. Blocking
`send_data` and `finish_send` drive transport feedback without reading inbound
DATA. A blocked client processes control streams and checks their type
deadlines while waiting for credit. A pending suffix from `try_send_data`
shares the next blocking write's time budget.
If both peers block on writes larger than the available windows, they
can wait for each other until timeout.

For duplex traffic, call `try_send_data` and `try_recv`. If `try_send_data(buf)`
returns `n`, keep `&buf[n..]` for the next call. When neither direction makes
progress, call `drive` to receive QUIC feedback and advance buffered bytes.
Then pass the remaining slice to `try_send_data`.
Call `try_finish_send` after the final chunk. While it returns false, keep reading
and driving the exchange so both peers can obtain credit for their final DATA and FIN.
Once QUIC accepts the local FIN, keep reading until peer EOF. Call `finish_send`
before you stop driving the connection, even if `try_finish_send` returned true.
For one-way writes, use `send_data` for each chunk and `finish_send` at the end.
`finish_send` and the server's buffered `send_response` drive feedback until
this stream's DATA and FIN leave the QUIC send queue. If the peer sends
STOP_SENDING after QUIC accepts FIN, the drain succeeds because the peer
has cancelled the remaining transmission. Success does not confirm delivery.
Both buffered server
APIs share one 30-second budget between waiting for credit and draining the
queue. While waiting for response credit, both servers read peer control
streams so the client can finish sending priority updates before reading
the response. Streaming `finish_send` allows separate 30-second budgets for a
pending suffix and for draining after FIN. You can retry a timed-out drain
on the same exchange. A terminal drain error retires the exchange, since a
connection close can discard queued DATA and FIN.
Sequential sends larger than the congestion window can take several
round trips each. A cancelled partial response is reset. A cancelled partial
control frame, including SETTINGS or a priority update, makes the connection
unusable. A direct `H3Connection` can retry setup before the first byte of
each preface or during the final flush without opening duplicate streams.
Peer ACKs and loss recovery can still require later connection drives.
Releasing an unfinished exchange requests
cancellation. After QUIC accepts FIN, cleanup stops only the unread direction.
An ordinary CONNECT uses the same API with
`:method` and `:authority`. Omit request `Content-Length` or set it to zero.
A positive length is a message error. The client can send nonempty DATA after
receiving a 2xx response. The server decides on CONNECT before reading tunnel
bytes. Accepting delivers any early peer DATA in order; rejecting stops the
request direction and preserves the ordinary error response. The server omits
`Content-Length` on success. The client ignores and removes that field from a
received 2xx CONNECT response, as required by RFC 9110 §9.3.6. Streaming exchanges and tunnels have no default lifetime
DATA quota. Setting `set_max_raw_response_body_size` or `set_max_raw_request_body_size`
explicitly imposes a cumulative inbound DATA limit through FIN. On these APIs the
framing limit bounds each retained HEADERS or PUSH_PROMISE including its wire header.
DATA and unknown payloads are consumed in chunks. Each exchange accepts up to 65,536 empty DATA or non-DATA
frames per one-second window. Nonempty DATA remains subject to flow control and any
explicit DATA quota. A peer `STOP_SENDING` before FIN closes the writer. Both
finish methods report the stop even if a read or `drive` discovered it. A client
can still read the response. A server can continue reading the request
unless it still owes a CONNECT decision. In that case, a read or response
attempt retires the handle and cancels the request without exposing tunnel DATA.
Dropping a server exchange after finishing its response stops the unread request
body and preserves the response FIN. The deferred worker uses the connection cleanup
budget for a request-body stop. If it exhausts that budget, it abandons the
connection, including other streams. The buffered client rejects CONNECT.
On the server, `recv_request` returns a bodyless CONNECT only after the peer sends
FIN. If the client keeps its sending half open while awaiting a decision, use
`accept_exchange`. To reject that request, send final headers with a non-2xx
status (for example `403`) using `send_response_headers`, then call `finish_send`.
A successful 2xx decision establishes the tunnel.
The default request-read timeout is 30 seconds. For buffered requests it runs through FIN.
For streaming requests it runs through the initial HEADERS, allowing uploads to continue afterward.
`set_request_read_timeout` adjusts this limit. Expiry
cancels that stream and the application can receive the next request.
Client and server message readers use QUIC receive-half liveness after zero
progress, returning `H3_REQUEST_CANCELLED` promptly when that half terminates
even if the independent bidirectional send half remains live.
Final-response send methods require a final status. Streaming clients can receive informational headers; received pushed
responses may contain up to 16 informational field sections before the required
final response. Request-method bookkeeping is capped at 1024 outstanding
streams before new local streams are opened or newly accepted requests are
exposed. Server sends wait for endpoint-lock access and flow-control credit under
one overall deadline, recheck it after transport flushes, and retry in short
fair-lock slices with bounded exponential backoff on idle slices so unrelated
endpoint connections can continue to drive without a 1 kHz retry loop.
The accept drive slice and maximum idle backoff are configurable so deployments
can choose the listener wakeup/handshake-latency tradeoff while an event-driven
shared endpoint driver remains future work. Both setters clamp input to the
inclusive one-millisecond through 30-second range before downstream monotonic
or wall-clock deadline projection.
Targeted owner polls and flushes surface the selected connection's original
non-timeout drive error while endpoint-wide maintenance isolates unrelated
handles. Isolated host UDP failures and malformed unauthenticated datagrams do
not reap the selected handle, so a later operation can retry; QUIC bounds
repeated non-deadline host failures per handle. Expiry of the bounded owner-poll
slice remains ordinary no-progress rather than a connection failure;
critical-stream bootstrap is failure-atomic, cannot be retried after partial
stream creation, and removes a failed accepted connection from the shared
endpoint. Lock waiters retain FIFO order and cancel safely when that deadline
expires. Endpoint accept and poll waits use the same bounded slices, so an idle
connection cannot hold the shared driver across unrelated work. Split APIs
expose idempotent abandonment that releases method state and defers QUIC
`STOP_SENDING` and `RESET_STREAM` with `H3_REQUEST_CANCELLED` without extending
the failing caller's deadline. One coalesced cleanup worker retries endpoint
lock acquisition in 50 ms slices; each pending reset-intent generation owns one
nonrefreshing absolute budget, retaining unperformed reset intent without
immediately abandoning the healthy multiplexed connection. Dropping its H3
connection converts the work to durable transport abandonment so the worker
exits instead of retaining the reactor for the normal 30-second stream-send
budget. If the deferred worker encounters a fatal close, reset, or flush
failure, it records the original QUIC error before removing the handle; every later operation
on the owning `H3ServerConnection` (including `abandon_request`) clears all
request/push associations and returns a connection-terminal
`HttpError::DeferredCleanupTerminal` whose `source()` preserves that original
error. The same sticky check runs after a lock-held targeted flush, so a
successful flush racing with cleanup publication cannot retain stale HTTP/3
bookkeeping. If QUIC is already `Closing`, `Draining`, or `Closed`, redundant queued
stream cleanup is vacuously complete; its secondary refusal cannot replace the
transport's real terminal cause with a new sticky H3 failure. A bounded
flush timeout remains best effort because the handle and queued transport work
remain available to ordinary endpoint driving. A bounded close timeout removes
the handle and is therefore retained as the terminal owner-visible failure. Abandonment
suppresses obsolete stream-data retransmission, and rejects later operations on
that stream. Only the typed pre-mutation cancellation-capacity refusal retains
a tracked method entry or a bounded pre-tracking stream cleanup intent so a
direct caller can retry through `abandon_request` after peer final-size
progress. Ordinary driving prunes pre-tracking intents only after both live
stream state and any retained one-shot receive outcome are gone, and saturation
fails with `H3_EXCESSIVE_LOAD` instead of growing peer-influenced state.
Permanent cleanup errors release the failed bounded state. The
endpoint-backed worker uses the same predicate, retains its exact reset intent
across capacity refusal, and uses bounded, connection-focused
receive drives to process the peer FIN or RESET_STREAM that releases capacity
even without an owner poll. Retryable QUIC drive errors may replace the pending
diagnostic but never refresh that reset-intent generation's one-second absolute
deadline. Once
reset frames are queued, ordinary endpoint driving owns their transmission and
the cleanup worker can finish. Lock contention and capacity refusal share the
same deadline and capped exponential delay, so neither path can hot-contend or
keep that generation retrying indefinitely. If that budget expires, the worker records the acquisition
timeout or typed capacity refusal and
spends one further bounded interval trying to acquire the endpoint and abandon
the connection locally. If endpoint-lock contention outlives that interval, the
worker records the handle in the server-owned abandonment map and exits; the
next owner operation makes a bounded drain attempt before surfacing the sticky
failure, and listener acquisition also drains that durable fallback.
If a durable fallback has no separately published cleanup failure, publishing
it immediately sets an owner-local tombstone. The owner returns
`QuicError::ConnectionDraining` and releases its HTTP/3 bookkeeping instead of
continuing with an already-removed endpoint handle, even when an endpoint-lock
wait times out. A listener-first drain reinforces the tombstone through a weak
owner reference before consuming the global entry, and a worker that abandons
the handle directly publishes the same state, so the result survives every lock
ordering. Any owner operation whose handle was already reaped by ordinary
endpoint maintenance also returns the stable
`ConnectionDraining` terminal result and releases HTTP/3 bookkeeping rather
than exposing an internal unknown-handle diagnostic.
If QUIC has already reaped the endpoint handle through ordinary peer close or
timeout, queued stream cleanup is vacuously complete and does not publish an
unknown-handle error as a new sticky failure.
Direct-driver terminal send/read failures preserve the primary error. When
synchronous cleanup either exposes a connection-terminal QUIC invariant failure
or is refused before mutation while the connection remains live,
`HttpError::Cleanup { cleanup, primary }` keeps cleanup and the initiating
operation as separate structural causes. The live refusal also retains a
tracked method entry or a bounded untracked inbound cleanup intent so
`abandon_request` can retry. When outbound request creation cannot otherwise
return its newly allocated stream ID, `HttpError::RequestCleanup` preserves the
same two causes and `request_cleanup_stream_id()` exposes the exact stream for
`abandon_request` / `abandon_response`. Cleanup-specific classifications take
precedence and otherwise fall back to the primary cause, so cleanup cannot erase
an earlier content-decoding or HTTP/3 close/reset classification. Send and
owner-poll retry delegate to the authoritative
`QuicError::is_transient_host_io_drive_error()` classification for `TimedOut`,
`WouldBlock`, and `Interrupted`; a cleanup-side fatal QUIC error
prevents fallback to a retryable primary operation. Generic
`Error::source()` traversal follows the cleanup branch; `cleanup_cause()` and
`primary_cause()` expose both branches directly.
Neither diagnostic is copied into a transport close reason. Once cleanup terminalizes QUIC, no second application close is attempted because
the transport is already closing. Endpoint-backed deferred cleanup returns the initiating error first
and checks for any later terminal cleanup result both when each subsequent owner
operation starts and after it waits for the shared endpoint lock. Cleanup always
releases the failed method, and terminal cleanup clears every request and push
association. `CANCEL_PUSH` is client-to-server: a client may send it only for
an observed push ID, and a client receiving it from a server fails the
connection with `H3_FRAME_UNEXPECTED`. The server retains at most 17
in-flight, cancellable outbound push-stream associations, prunes each after the
QUIC stream is acknowledged and collected, and cancels the associated stream
when requested. Batched cancellations process every queued stream and preserve
error priority by surfacing a newly triggered QUIC invariant failure without a
now-moot targeted flush; otherwise reset-flush failure precedes individual
stream-cleanup failure. A post-promise send failure resets the already-reserved push
stream. Dropping a pending `send_push` also retires the unfinished push.
The parent can still send its response unless QUIC accepted only part of
the promise. After QUIC accepts the push FIN, keep driving the connection
to deliver both streams.
Server push remains disabled until a
client advertises `MAX_PUSH_ID` (including an explicit zero), and push promises
are limited to safe, cacheable `GET` or `HEAD` requests without content and can
be emitted only while the parent request still awaits its final response. Completed pushes
awaiting promises are capped at 17 entries. This client advertises a fixed
`MAX_PUSH_ID` of 16, accepts at most 17 pushes over the connection lifetime,
and retains each canonical promise to validate repeats; completed entries can
retain at most one MiB each and are evicted if either endpoint validly cancels
the push.

Peer violations that RFC 9114 or RFC 9204 defines as connection errors return the typed
`HttpError::H3Connection { code, message }`. Both the direct and endpoint-backed
drivers terminalize the transport and best-effort send that application error
code in QUIC `CONNECTION_CLOSE`; the connection is never reused after the
error. A retryable request-stream cancellation-capacity refusal remains a
secondary cleanup diagnostic and does not suppress that connection close.
Structural frame failures, excessive-load bounds, and the three assigned
QPACK failure classes preserve their exact application codes. The local decoded
field-section ceiling is not a QPACK interpretation failure: servers reject an
oversized request stream with `H3_EXCESSIVE_LOAD`, while clients cancel an
oversized response stream with `H3_REQUEST_CANCELLED` and keep the multiplexed
connection healthy.

`H3Server` and `H3ServerConnection` are owner-reactor-local (`!Send`) because the
shared `QuicEndpoint` contains owner-local congestion-controller state. Their
cooperative lock coordinates futures on that reactor; it is not a cross-thread
handoff mechanism. Shutdown code that stops accepting can call
`H3Server::drain_abandoned_connections` to deterministically remove connection
handles recorded by dropped owners.
Once local QPACK instructions leave the codec, a transport failure during
their write closes the connection with `H3_INTERNAL_ERROR`. If a peer stream
type deadline expires first, the close code remains `H3_EXCESSIVE_LOAD`.
Malformed request, response, trailer, and push field sections instead return
`HttpError::H3Stream { code: H3_MESSAGE_ERROR, message }`; inbound cleanup sends
that stream-scoped code in `RESET_STREAM`/`STOP_SENDING`, while locally rejected
outbound operations continue to use `H3_REQUEST_CANCELLED`. Request/response
message readers map a peer `RESET_STREAM` to
`HttpError::H3PeerStreamReset { stream_id, code,
message }`, preserving application codes such as `H3_REQUEST_REJECTED` for
programmatic retry decisions. That peer-selected code is never reflected into
locally emitted cleanup, which remains `H3_REQUEST_CANCELLED`. A local receive
cancellation remains typed with its locally chosen application code, while
other QUIC failures remain `HttpError::Quic`. This dedicated peer-reset variant
replaces the previous `HttpError::Quic(QuicError::StreamReset(_))` surface. If the best-effort
request-cleanup stream abandonment exposes an internal QUIC receive-state invariant failure,
the transport enters terminal closing, all outstanding request and push
bookkeeping is released, and that terminal cleanup error is returned rather
than continuing the HTTP/3 connection; endpoint-backed deferred cleanup exposes
it on every later owner operation. An invariant error
reported after QUIC was already closing does not let an untracked cleanup erase
unrelated request or push bookkeeping.

Promises or push streams that race with a local cancellation are validated as
the first delivery and discarded rather than being misclassified as reused;
actually duplicated or delivered push IDs still fail closed. A
content-decoding failure returns no response
metadata, so headers such as `Set-Cookie` are not applied; after a fully framed
HTTP/1.1 response, the healthy transport can nevertheless remain pooled. The decoded limit is not a
complete process-memory limit—the bounded raw wire body, decoder state, and
final body may coexist. HTTP/3 pushed responses separately cap their aggregate
encoded header/trailer blocks and raw body at 1 MiB each; they are not affected
by either regular-response setting.

## Dependencies

```toml
[dependencies]
bytes = "1"
# Pinned because content_coding.rs mirrors this decoder's WBITS grammar.
brotli-decompressor = "=5.0.3"
flate2 = "1.1"
http = "1.3"
qpack = "0.1"
rustls = "0.23"
starfish-reactor = "0.1"
starfish-tls = "0.1"
starfish-quic = "0.1"
webpki-roots = "0.26"
zstd = "0.13"

[dev-dependencies]
# Compression fixture generation for content-decoding tests.
brotli = "7.0"
```

## HTTP/3 benchmarks

Run `cargo bench -p starfish-http --bench h3 -- --profile smoke` for a short
loopback check, or replace `smoke` with `all` for the five standard workloads.
The [benchmark guide](docs/benchmarks.md) covers single and multiplexed GETs,
streaming uploads and downloads, CONNECT, QUIC receive windows, JSON metrics
and CPU profiles on Linux.

## Optional HTTP/3 interoperability tests

The private `h3::test_support` module supplies real loopback QUIC/TLS fixtures
for in-crate HTTP/3 lifecycle regressions that need access to driver internals.
Hook-free worker, tombstone, and accept-timing regressions run in the ordinary
debug/release library-test lanes. Tests that deliberately manufacture invalid
QUIC state additionally require both the explicit
`starfish-http/lifecycle-test-support` feature, which forwards to
`starfish-quic/test-support`, and the `starfish_quic_unstable_test_hooks`
compiler cfg. Ordinary tests and production artifacts omit the deliberately
conspicuous `unstable_test_hooks` namespace; additive Cargo feature unification
alone cannot expose it. CI first proves that isolation with
`cargo check --workspace`, then deliberately enables both gates for optimized
all-target checking and tests so the invalid-state paths also run without debug
assertions. These hooks are not a supported application contract.

Repository quality gates therefore compile `cargo check --workspace` without
`--all-targets` before the dev-target lanes, ensuring ordinary feature-off
production code cannot accidentally call those hooks. They then compile
`RUSTFLAGS="--cfg starfish_quic_unstable_test_hooks" cargo check --release --workspace --all-targets --features starfish-http/lifecycle-test-support`,
proving that the explicitly gated release test graph compiles the hooks and
every matching caller. Run the lifecycle tests and Clippy with the same cfg and
feature in both debug and release profiles so neither cfg projection escapes
validation.

Changing the workspace resolver or explicit feature gates requires rerunning
both feature-off and explicitly feature-enabled release checks.

The in-crate loopback HTTP/3 lifecycle regressions use a 10-second budget per
network phase. Slow or instrumented CI lanes can override it with
`STARFISH_H3_TEST_PHASE_TIMEOUT_MS`; the value is a positive integer number of
milliseconds.

The `h3_interop_loadgen` integration test exercises the Starfish HTTP/3 server
against the external `loadgen-rs` client. It is skipped when the executable is
unavailable. Set `STARFISH_LOADGEN_BIN` to an explicit binary path to enable the
lane. Both the availability probe and the client run have hard timeouts; a
timeout terminates the child process tree and reports its captured stdout and
stderr.

The `h3_interop_quiche` lane similarly requires external `quiche-server` and
`quiche-client` binaries. Set `STARFISH_QUICHE_SERVER` and
`STARFISH_QUICHE_CLIENT` to explicit binary paths when they are not available
on `PATH`. The lane enables info-level server logs and treats the `listening on
{addr}` log record as the default readiness signal. Set
`STARFISH_QUICHE_READY_TEXT` when a quiche version uses a different marker; the
optional `{addr}` placeholder expands to the selected socket address. Captured
logs are reported when the lane fails.

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-reactor` | Async I/O reactor (TCP, UDP) |
| `starfish-tls` | TLS/SSL for HTTPS connections |
| `starfish-quic` | QUIC transport for HTTP/3 |
