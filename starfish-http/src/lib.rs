//! HTTP/1.1 and HTTP/3 for the Starfish async runtime.
//!
//! This crate provides:
//! - **HTTP/1.1** (RFC 9112): incremental parser, encoder, chunked transfer,
//!   keep-alive connection management, client and server.
//! - **HTTP/3** (RFC 9114): frame codec, QPACK header compression (RFC 9204),
//!   client and server over QUIC (`starfish-quic`).
//! - **Unified HTTP/1.1 layer**: `HttpClient` with connection pooling, TLS,
//!   cookies, redirects, and proxies; `HttpServer` over TCP. HTTP/3 callers use
//!   [`H3Client`] or [`H3Server`] directly.
//!
//! All I/O is built on `starfish-reactor`'s `AsyncRead` / `AsyncWrite` traits.
//!
//! [`H3Driver`] selects independent exchanges using [`H3StreamHandle`].
//! [`H3Exchange`] delivers incremental DATA through [`H3Event`]. Streaming
//! bodies and CONNECT tunnels have a cumulative DATA quota only when the caller
//! explicitly sets a raw-body limit.
//!
//! Buffered response-body accumulation is bounded before content decoding by
//! [`DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE`]. Regular HTTP/3 responses also cap
//! frame headers, non-DATA payloads, and retained frame metadata through the
//! configurable budget whose default is [`MAX_H3_RESPONSE_FRAMING_SIZE`].
//! Ignored extension frames and empty DATA floods therefore cannot evade the
//! body ceiling or amplify a bounded wire buffer into an unbounded frame
//! vector. Forbidden frame types fail from their headers before waiting for
//! their declared payload or performing nested decoding. Buffered server
//! request bodies are bounded symmetrically by
//! [`DEFAULT_MAX_RAW_REQUEST_BODY_SIZE`] (with the independent
//! [`MAX_H3_REQUEST_FRAMING_SIZE`] budget on HTTP/3 request streams):
//! oversized declarations fail before payload accumulation where framing
//! permits. Content decoding then
//! applies an independent final-body ceiling, a three-layer cap, a shared
//! cumulative-byte budget, per-response decoder-window policy, and a
//! per-reactor-thread aggregate decoder-window ledger across concurrent
//! decodes. The final-body default is [`DEFAULT_MAX_DECODED_BODY_SIZE`].
//! Buffered HTTP/1.1 and HTTP/3 clients apply only the raw body ceiling to
//! identity responses and `206 Partial Content`. They preserve the content
//! coding of byte ranges so the offsets still match the returned bytes.
//! Bodies that undergo content decoding must fit both limits.
//! Decoding runs on the calling reactor thread but
//! yields cooperatively between bounded work slices. The crate
//! README's **Response-body limits** section is the canonical policy reference.

pub mod error;
pub mod h1;
pub mod h3;

pub mod client;
mod content_coding;
pub mod pool;
pub mod server;

/// Validate the URI host and optional port without accepting userinfo, a path,
/// a query or a fragment. Callers decide whether an empty Host is permitted.
fn valid_host_authority(value: &str, require_port: bool) -> bool {
    let reference = format!("//{value}");
    fluent_uri::UriRef::parse(reference.as_str()).is_ok_and(|uri| {
        uri.authority().is_some_and(|authority| {
            authority.as_str() == value
                && authority.userinfo().is_none()
                && !authority.host().is_empty()
                && (!require_port || matches!(authority.port_to_u16(), Ok(Some(_))))
        })
    })
}

/// Maximum interim responses accepted before one final response.
pub(crate) const MAX_INFORMATIONAL_RESPONSES: usize = 16;
/// Maximum request methods retained while their responses remain outstanding.
pub(crate) const MAX_TRACKED_REQUEST_METHODS: usize = 1024;

/// Default maximum response-body bytes accumulated before content decoding.
pub const DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE: usize = 64 * 1024 * 1024;

/// Default maximum raw request-body bytes a buffered server accumulates.
///
/// H1 rejects oversized `Content-Length` declarations before reading payload
/// bytes and bounds chunked accumulation incrementally; H3 charges aggregate
/// DATA lengths from frame headers before full payload arrival. Oversized
/// requests fail with [`error::HttpError::RawRequestBodyTooLarge`].
pub const DEFAULT_MAX_RAW_REQUEST_BODY_SIZE: usize = 64 * 1024 * 1024;

/// Whether an HTTP response status forbids content bytes.
pub(crate) fn response_status_forbids_content(status: http::StatusCode) -> bool {
    status.is_informational()
        || status == http::StatusCode::NO_CONTENT
        || status == http::StatusCode::RESET_CONTENT
        || status == http::StatusCode::NOT_MODIFIED
}

pub use client::{HttpClient, ProxyConfig, ProxyKind};
#[doc(hidden)]
#[cfg(feature = "fuzz-support")]
pub use content_coding::fuzz_decode_response_input;
pub use content_coding::{
    ContentCoding, DECODER_WINDOW_AGGREGATE_BUDGET, DEFAULT_MAX_DECODED_BODY_SIZE,
};
pub use error::{ContentDecodingError, HttpError};
pub use h1::client::H1Client;
pub use h1::server::H1Server;
pub use h3::client::{H3Client, H3DecodedPush};
pub use h3::connection::H3Push;
pub use h3::exchange::{H3Driver, H3Event, H3Exchange, H3StreamHandle};
pub use h3::server::{H3Server, H3ServerConnection};
pub use h3::H3Priority;
pub use h3::{MAX_H3_REQUEST_FRAMING_SIZE, MAX_H3_RESPONSE_FRAMING_SIZE};
pub use pool::ConnectionPool;
pub use server::HttpServer;
