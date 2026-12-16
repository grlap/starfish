//! HTTP/1.1 client — sends requests and reads responses.
//!
//! [`H1Client`] wraps an [`H1Connection`] and provides a simple
//! `send()` method for request/response exchanges. Supports optional
//! read and write timeouts via the reactor's `IOTimeout` mechanism. Raw wire
//! bodies and content-decoded response bodies use independent configurable,
//! secure-by-default ceilings; callers downloading larger artifacts must raise
//! the applicable limit explicitly.
//! Successful CONNECT and 101 responses fail at the header boundary because
//! this request/response API cannot hand an upgraded transport to the caller.
//! Non-success CONNECT responses use ordinary response framing and decoding.
//! Range requests default to identity encoding. Encoded 206 responses
//! preserve range bytes. Each response replaces the
//! peer's idle timeout and remaining-request hints. The pooled client can
//! recover an unsent request if the idle cutoff passes before writing.
//! Direct clients can combine HTTP policy with a non-consuming transport
//! probe using [`H1Client::is_reusable_with`].

use std::time::Duration;

use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_write::{AsyncWrite, AsyncWriteExtension};
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use super::connection::H1Connection;
use super::encoder;
use super::parser::ResponseParser;
use crate::content_coding;
use crate::error::HttpError;
use crate::{
    DEFAULT_MAX_DECODED_BODY_SIZE, DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE, MAX_INFORMATIONAL_RESPONSES,
};

/// HTTP/1.1 client over an existing connection.
pub struct H1Client<S> {
    conn: H1Connection<S>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    max_raw_response_body_size: usize,
    max_decoded_body_size: usize,
}

type CompletedResponse = (http::Response<Vec<u8>>, bool);

impl<S: AsyncRead + AsyncWrite> H1Client<S> {
    /// Create a new H1Client wrapping the given stream.
    pub fn new(stream: S) -> Self {
        Self {
            conn: H1Connection::new(stream),
            read_timeout: None,
            write_timeout: None,
            max_raw_response_body_size: DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE,
            max_decoded_body_size: DEFAULT_MAX_DECODED_BODY_SIZE,
        }
    }

    /// Create from an existing H1Connection.
    pub fn from_connection(conn: H1Connection<S>) -> Self {
        Self {
            conn,
            read_timeout: None,
            write_timeout: None,
            max_raw_response_body_size: DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE,
            max_decoded_body_size: DEFAULT_MAX_DECODED_BODY_SIZE,
        }
    }

    /// Set the read timeout for response reads.
    ///
    /// Each individual read call will time out after this duration.
    /// `None` disables the timeout (reads can block indefinitely).
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    /// Set the write timeout for request writes.
    ///
    /// The entire request write must complete within this duration.
    /// `None` disables the timeout.
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    /// Set the maximum response-body bytes buffered before content decoding.
    ///
    /// The default is [`DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE`]. This independent
    /// wire-size ceiling applies to fixed-length, chunked, and close-delimited
    /// responses, including identity bodies and compressed input.
    pub fn set_max_raw_response_body_size(&mut self, max: usize) {
        self.max_raw_response_body_size = max;
    }

    /// Set the maximum response-body size after content decoding.
    ///
    /// The default is [`DEFAULT_MAX_DECODED_BODY_SIZE`]. This sets only the
    /// final decoded representation ceiling; the crate-level content-decoding
    /// policy documents the separate cumulative-work and decoder-window bounds
    /// and their error variants. Identity bodies and `206 Partial Content` retain
    /// their original bytes and use [`Self::set_max_raw_response_body_size`].
    pub fn set_max_decoded_body_size(&mut self, max: usize) {
        self.max_decoded_body_size = max;
    }

    /// Apply the status semantics shared by in-band and EOF completion.
    ///
    /// `Ok(None)` means an informational response was consumed and the caller
    /// must continue reading for a final response.
    fn classify_completed_response(
        response: http::Response<Vec<u8>>,
        request_method: &http::Method,
        reusable: bool,
        informational_responses: &mut usize,
    ) -> Result<Option<CompletedResponse>, HttpError> {
        if response.status() == http::StatusCode::SWITCHING_PROTOCOLS {
            return Err(HttpError::Parse(
                "HTTP/1.1 protocol upgrades are not supported".into(),
            ));
        }
        if request_method == http::Method::CONNECT && response.status().is_success() {
            return Err(HttpError::Parse(
                "successful CONNECT tunnels are not supported by H1Client".into(),
            ));
        }
        if response.status().is_informational() {
            *informational_responses += 1;
            if *informational_responses > MAX_INFORMATIONAL_RESPONSES {
                return Err(HttpError::Parse(format!(
                    "more than {MAX_INFORMATIONAL_RESPONSES} informational responses"
                )));
            }
            return Ok(None);
        }

        Ok(Some((response, reusable)))
    }

    /// Send an HTTP request and read the response.
    ///
    /// Automatically handles up to 16 interim informational responses: 100
    /// and 102–199 responses are consumed and discarded, then the parser is
    /// reset to read the final response. HTTP/1.1 protocol upgrades (101) are
    /// rejected because this client cannot hand buffered upgraded-protocol
    /// bytes to the caller. Unconsumed bytes from the same read buffer are
    /// re-fed to the new parser. For body-bearing responses this buffered API
    /// decodes only a single `chunked` transfer coding; syntactically valid
    /// alternatives such as `gzip, chunked` fail closed with
    /// [`HttpError::UnsupportedTransferCoding`] instead of exposing
    /// still-transfer-coded bytes as a decoded representation.
    /// Dropping the send future during transport I/O leaves the connection
    /// unavailable for reuse because the exchange boundary is unknown.
    pub async fn send(
        &mut self,
        mut request: http::Request<Vec<u8>>,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        self.try_send(&mut request, None, |_| true)
            .await?
            .ok_or(HttpError::ConnectionClosed)
    }

    /// Only `Ok(None)` returns an unsent request to the pool owner. Once a
    /// transport write is attempted, every failure propagates as an error.
    pub(crate) async fn try_send(
        &mut self,
        request: &mut http::Request<Vec<u8>>,
        pool_idle_limit: Option<Duration>,
        transport_idle: impl FnOnce(&mut S) -> bool,
    ) -> Result<Option<http::Response<Vec<u8>>>, HttpError> {
        if !self.conn.is_reusable() {
            return Ok(None);
        }
        let request_method = request.method().clone();
        content_coding::ensure_accept_encoding(request.headers_mut());

        // Encode and send the request (with write timeout)
        let write_to = self.write_timeout.map(IOTimeout::monotonic);
        let wire = encoder::encode_request(request)?;
        let request_allows_reuse = !super::connection_requests_close(request.headers());
        // One-shot per-connection test hook for input or expiry during
        // encoding, immediately before the final pre-write probe.
        #[cfg(test)]
        if let Some(after_encode) = self.conn.after_encode.take() {
            after_encode(&mut self.conn);
        }
        // Input can arrive or the idle limit can pass while encoding. Only
        // the pool owner knows how to probe its transport without reading.
        if (pool_idle_limit.is_some() && !transport_idle(&mut self.conn.stream))
            || !self
                .conn
                .is_likely_healthy(pool_idle_limit.unwrap_or(Duration::MAX))
        {
            return Ok(None);
        }
        // A cancelled future never runs its error path. Mark the connection
        // busy before the first write and release it only at a final boundary.
        self.conn.keep_alive = false;
        self.conn
            .stream
            .write_all_with_timeout(&wire, &write_to)
            .await
            .map_err(Self::map_timeout_error)?;
        self.conn
            .stream
            .flush_with_timeout(&write_to)
            .await
            .map_err(Self::map_timeout_error)?;

        // Read the response, restarting on every 1xx informational response.
        // One socket read may contain multiple informational responses and the
        // final response, so keep an offset into the current buffer.
        let mut parser =
            ResponseParser::with_max_raw_response_body_size(self.max_raw_response_body_size);
        let mut read_buf = [0u8; 4096];
        let mut informational_responses = 0;
        let mut informational_responses_allow_reuse = true;
        let (mut response, reusable) = 'response: loop {
            let read_to = self.read_timeout.map(IOTimeout::monotonic);
            let n = self
                .conn
                .stream
                .read_with_timeout(&mut read_buf, &read_to)
                .await
                .map_err(Self::map_timeout_error)?;

            if n == 0 {
                parser.signal_eof();
                if !parser.is_complete() {
                    return Err(HttpError::UnexpectedEof);
                }
                break 'response Self::classify_completed_response(
                    parser.take_response()?,
                    &request_method,
                    false,
                    &mut informational_responses,
                )?
                .ok_or(HttpError::UnexpectedEof)?;
            }

            let mut offset = 0;
            while offset < n {
                let (consumed, complete) =
                    parser.feed_for_request_method(&read_buf[offset..n], &request_method)?;
                offset += consumed;
                if !complete {
                    if offset != n {
                        return Err(HttpError::Parse(
                            "incomplete response parser left unconsumed socket bytes".into(),
                        ));
                    }
                    break;
                }

                let response = parser.take_response()?;
                let parser_allows_reuse = parser.keep_alive();
                let reusable =
                    offset == n && parser_allows_reuse && informational_responses_allow_reuse;
                let completion = Self::classify_completed_response(
                    response,
                    &request_method,
                    reusable,
                    &mut informational_responses,
                )?;
                match completion {
                    Some(completion) => break 'response completion,
                    None => {
                        informational_responses_allow_reuse &= parser_allows_reuse;
                        parser = ResponseParser::with_max_raw_response_body_size(
                            self.max_raw_response_body_size,
                        );
                        continue;
                    }
                }
            }
        };

        // Update connection state
        self.conn.keep_alive = request_allows_reuse && reusable;
        self.conn.increment_request_count();
        // Treat max as a hint about remaining requests, refreshed per response.
        self.conn.max_requests = parser
            .keep_alive_max()
            .map(|remaining| self.conn.request_count.saturating_add(remaining));
        self.conn.idle_timeout = parser.keep_alive_timeout();
        self.conn.touch();

        content_coding::decode_response_body_for_request(
            &mut response,
            Some(&request_method),
            self.max_decoded_body_size,
        )
        .await?;
        Ok(Some(response))
    }

    /// Whether HTTP framing, connection policy and peer hints permit reuse.
    /// The peer's idle timeout includes a one-second safety margin here and
    /// before sending. This does not inspect the underlying transport.
    /// Use [`Self::is_reusable_with`] to check TLS or socket state as well.
    pub fn is_reusable(&self) -> bool {
        self.conn.is_reusable()
    }

    /// Check HTTP reuse policy and then probe the transport without consuming
    /// input. For a TLS client, `client.is_reusable_with(|tls| !tls.has_buffered_input())`
    /// also rejects a fatal record that followed a complete response.
    /// Drop the connection if this returns false. A successful check is a
    /// snapshot and cannot rule out a subsequent failure.
    pub fn is_reusable_with(&mut self, idle: impl FnOnce(&mut S) -> bool) -> bool {
        self.is_reusable() && idle(&mut self.conn.stream)
    }

    /// Consume the client and return the underlying connection.
    pub fn into_connection(self) -> H1Connection<S> {
        self.conn
    }

    /// Map I/O errors, converting `TimedOut` to `HttpError::Timeout`.
    fn map_timeout_error(e: std::io::Error) -> HttpError {
        if e.kind() == std::io::ErrorKind::TimedOut {
            HttpError::Timeout
        } else {
            HttpError::Io(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io;
    use std::io::Write;
    use std::rc::Rc;

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

    #[derive(Default)]
    struct MockState {
        reads: VecDeque<io::Result<Vec<u8>>>,
        wait_for_more_input: bool,
        written: Vec<u8>,
        flushes: usize,
    }

    #[derive(Clone, Default)]
    struct MockStream {
        state: Rc<RefCell<MockState>>,
    }

    impl MockStream {
        fn with_reads(reads: Vec<io::Result<Vec<u8>>>) -> Self {
            Self {
                state: Rc::new(RefCell::new(MockState {
                    reads: VecDeque::from(reads),
                    wait_for_more_input: false,
                    written: Vec::new(),
                    flushes: 0,
                })),
            }
        }

        fn written_bytes(&self) -> Vec<u8> {
            self.state.borrow().written.clone()
        }

        fn flush_count(&self) -> usize {
            self.state.borrow().flushes
        }

        fn remaining_reads(&self) -> usize {
            self.state.borrow().reads.len()
        }
    }

    impl AsyncRead for MockStream {
        fn read_with_timeout(
            &mut self,
            buf: &mut [u8],
            _timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<usize>> {
            let mut state = self.state.borrow_mut();
            let next = state.reads.pop_front();
            let wait = next.is_none() && state.wait_for_more_input;

            async move {
                if wait {
                    std::future::pending::<()>().await;
                }
                let chunk = next.transpose()?.unwrap_or_default();
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                Ok(n)
            }
        }
    }

    impl AsyncWrite for MockStream {
        fn write_with_timeout(
            &mut self,
            buf: &[u8],
            _timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<usize>> {
            let state = self.state.clone();
            let data = buf.to_vec();
            async move {
                state.borrow_mut().written.extend_from_slice(&data);
                Ok(data.len())
            }
        }

        fn flush_with_timeout(
            &mut self,
            _timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<()>> {
            let state = self.state.clone();
            async move {
                state.borrow_mut().flushes += 1;
                Ok(())
            }
        }
    }

    #[test]
    fn send_writes_request_and_reads_response() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nKeep-Alive: max=2\r\n\r\nhello".to_vec(),
        )]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method("POST")
            .uri("/submit")
            .header("Host", "example.test")
            .body(b"payload".to_vec())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body().as_slice(), b"hello");
        assert!(client.is_reusable());

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("POST /submit HTTP/1.1\r\n"));
        assert!(written.contains("Content-Length: 7\r\n"));
        assert!(written.ends_with("payload"));
        assert_eq!(stream.flush_count(), 1);
    }

    #[test]
    fn extreme_timeouts_keep_one_deadline_for_partial_writes_and_flush() {
        use starfish_reactor::cooperative_io::io_timeout::IODeadline;
        use std::time::Instant;

        struct ShortWrites {
            inner: MockStream,
            deadlines: Vec<IODeadline>,
        }
        impl AsyncWrite for ShortWrites {
            async fn write_with_timeout(
                &mut self,
                bytes: &[u8],
                timeout: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                self.deadlines
                    .push(IODeadline::capture(timeout.unwrap(), Instant::now()));
                Ok(bytes.len().min(3))
            }
            async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
                self.deadlines
                    .push(IODeadline::capture(timeout.unwrap(), Instant::now()));
                Ok(())
            }
        }
        impl AsyncRead for ShortWrites {
            async fn read_with_timeout(
                &mut self,
                buf: &mut [u8],
                timeout: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                assert!(matches!(
                    timeout,
                    Some(IOTimeout::Monotonic {
                        duration: Duration::MAX,
                        ..
                    })
                ));
                assert!(!timeout.unwrap().remaining_duration().is_zero());
                self.inner.read_with_timeout(buf, timeout).await
            }
        }
        let mut client = H1Client::new(ShortWrites {
            inner: MockStream::with_reads(vec![Ok(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec())]),
            deadlines: Vec::new(),
        });
        client.set_read_timeout(Some(Duration::MAX));
        client.set_write_timeout(Some(Duration::MAX));
        let req = http::Request::get("/")
            .header("host", "example.test")
            .body(Vec::new())
            .unwrap();
        client.send(req).unwrap_result().unwrap();
        let deadlines = client.into_connection().into_stream().deadlines;
        assert!(deadlines.len() > 2);
        assert!(matches!(
            deadlines[0],
            IODeadline::Relative {
                duration: Duration::MAX,
                ..
            }
        ));
        assert!(deadlines.iter().all(|t| *t == deadlines[0]));
    }

    #[test]
    fn direct_client_rejects_expired_peer_idle_hints_before_writing() {
        let request = || {
            http::Request::get("/")
                .header("host", "example.test")
                .body(Vec::new())
                .unwrap()
        };
        for seconds in [0, 1, 120] {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nKeep-Alive: timeout={seconds}\r\n\r\n"
            );
            let stream = MockStream::with_reads(vec![Ok(reply.into_bytes())]);
            let mut client = H1Client::new(stream.clone());
            client.send(request()).unwrap_result().unwrap();
            if seconds == 120 {
                // Beyond the pool's local TTL but still within the peer's window.
                client.conn.elapse_peer_idle(Duration::from_secs(70));
                assert!(client.is_reusable());
                client.conn.elapse_peer_idle(Duration::from_secs(49));
            }
            let sent = stream.written_bytes();
            assert!(!client.is_reusable());
            assert!(matches!(
                client.send(request()).unwrap_result(),
                Err(HttpError::ConnectionClosed)
            ));
            assert_eq!(stream.written_bytes(), sent);
        }
    }

    #[test]
    fn split_keep_alive_fields_apply_the_first_valid_hint_for_each_limit() {
        for (max, seconds, reusable) in [(2, 60, true), (0, 60, false), (2, 1, false)] {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\
                 Keep-Alive: max=bad, timeout=-1\r\n\
                 Keep-Alive: MAX={max}\r\n\
                 Keep-Alive: timeout={seconds}, max=9\r\n\
                 Keep-Alive: timeout=9\r\n\r\n"
            );
            let mut client = H1Client::new(MockStream::with_reads(vec![Ok(reply.into_bytes())]));
            let request = http::Request::get("/")
                .header("host", "example.test")
                .body(Vec::new())
                .unwrap();
            client.send(request).unwrap_result().unwrap();
            assert_eq!(client.conn.max_requests, Some(1 + max));
            assert_eq!(client.conn.idle_timeout, Some(Duration::from_secs(seconds)));
            assert_eq!(client.is_reusable(), reusable);
        }
    }

    #[test]
    fn keep_alive_hints_are_remaining_counts_refreshed_per_response() {
        let hints = ["max=2, timeout=15", "max=1", "max=1", "", "max=0"];
        let replies = hints
            .iter()
            .map(|hint| {
                let header = if hint.is_empty() {
                    String::new()
                } else {
                    format!("Keep-Alive: {hint}\r\n")
                };
                Ok(format!("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n{header}\r\n").into_bytes())
            })
            .collect();
        let mut client = H1Client::new(MockStream::with_reads(replies));
        for (i, limit) in [Some(3), Some(3), Some(4), None, Some(5)]
            .into_iter()
            .enumerate()
        {
            let request = http::Request::get("/")
                .header("host", "example.test")
                .body(Vec::new())
                .unwrap();
            client.send(request).unwrap_result().unwrap();
            assert_eq!(client.conn.max_requests, limit);
            assert_eq!(
                client.conn.idle_timeout,
                (i == 0).then(|| std::time::Duration::from_secs(15))
            );
            assert_eq!(client.is_reusable(), i != 4);
        }
    }

    #[test]
    fn eof_framed_response_is_never_reusable() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 200 OK\r\n\r\nclose-delimited".to_vec()),
            Ok(Vec::new()),
        ]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method("GET")
            .uri("/until-close")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.body(), b"close-delimited");
        assert!(!client.is_reusable());
    }

    #[test]
    fn http10_allows_fixed_length_reuse_and_rejects_transfer_encoding() {
        for (framing, valid) in [
            ("Content-Length: 0\r\n\r\n", true),
            ("Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n", false),
        ] {
            let wire = format!("HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n{framing}");
            let mut client = H1Client::new(MockStream::with_reads(vec![Ok(wire.into_bytes())]));
            let request = http::Request::get("/")
                .header("host", "example.test")
                .body(Vec::new())
                .unwrap();
            assert_eq!(client.send(request).unwrap_result().is_ok(), valid);
            assert_eq!(client.is_reusable(), valid);
        }
    }

    #[test]
    fn partial_content_keeps_encoded_offsets_and_payloads() {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(b"a partial representation").unwrap();
        let encoded = gzip.finish().unwrap();
        for offset in [0, 5] {
            let content_type = "text/plain";
            let bytes = &encoded[offset..];
            let range = format!("bytes {offset}-{}/{}", encoded.len() - 1, encoded.len());
            let mut wire = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: {content_type}\r\n\
                 Content-Length: {}\r\nContent-Encoding: gzip\r\nContent-Range: {range}\r\n\r\n",
                bytes.len()
            )
            .into_bytes();
            wire.extend_from_slice(bytes);
            let stream = MockStream::with_reads(vec![Ok(wire)]);
            let mut client = H1Client::new(stream.clone());
            let mut request = http::Request::get("/")
                .header("host", "example.test")
                .header("range", format!("bytes={offset}-"))
                .body(Vec::new())
                .unwrap();
            if offset != 0 {
                request
                    .headers_mut()
                    .insert(http::header::ACCEPT_ENCODING, "gzip".parse().unwrap());
            }
            let response = client.send(request).unwrap_result().unwrap();
            let written = String::from_utf8(stream.written_bytes())
                .unwrap()
                .to_ascii_lowercase();
            let expected = if offset == 0 { "identity" } else { "gzip" };
            assert_eq!(written.matches("accept-encoding:").count(), 1);
            assert!(written.contains(&format!("accept-encoding: {expected}\r\n")));
            assert_eq!(response.body(), bytes);
            assert_eq!(response.headers()["content-encoding"], "gzip");
            assert_eq!(response.headers()["content-range"], range);
            assert_eq!(
                response.headers()["content-length"],
                bytes.len().to_string()
            );
            assert!(client.is_reusable());
        }
    }

    #[test]
    fn multipart_ranges_keep_part_metadata_and_obey_the_raw_budget() {
        let parts = b"--parts\r\nContent-Range: bytes 0-1/10\r\n\r\nab\r\n--parts\r\nContent-Range: bytes 8-9/10\r\n\r\nij\r\n--parts--\r\n";
        let mut wire = format!(
            "HTTP/1.1 206 Partial Content\r\n\
             Content-Type: multipart/byteranges; boundary=parts\r\nContent-Length: {}\r\n\r\n",
            parts.len()
        )
        .into_bytes();
        wire.extend_from_slice(parts);
        for limit in [parts.len() - 1, parts.len()] {
            let mut client = H1Client::new(MockStream::with_reads(vec![Ok(wire.clone())]));
            client.set_max_raw_response_body_size(limit);
            let request = http::Request::get("/")
                .header("host", "example.test")
                .header("range", "bytes=0-1,8-9")
                .body(Vec::new())
                .unwrap();
            let result = client.send(request).unwrap_result();
            if limit < parts.len() {
                assert!(matches!(
                    result,
                    Err(HttpError::RawResponseBodyTooLarge { .. })
                ));
                assert!(!client.is_reusable());
            } else {
                let response = result.unwrap();
                assert_eq!(response.body(), parts);
                assert_eq!(
                    response.headers()["content-type"],
                    "multipart/byteranges; boundary=parts"
                );
                assert!(!response.headers().contains_key("content-range"));
            }
        }
    }

    #[test]
    fn reset_content_without_length_waits_and_rejects_delayed_bytes() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 205 Reset Content\r\n\r\n".to_vec()),
            Ok(b"unexpected".to_vec()),
        ]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method("GET")
            .uri("/reset")
            .body(Vec::new())
            .unwrap();

        assert!(matches!(
            client.send(request).unwrap_result(),
            Err(HttpError::Parse(_))
        ));
        assert_eq!(stream.remaining_reads(), 0);
        assert!(!client.is_reusable());
    }

    #[test]
    fn send_maps_timed_out_reads_to_http_timeout() {
        let stream = MockStream::with_reads(vec![Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "read timed out",
        ))]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method("GET")
            .uri("/slow")
            .body(Vec::new())
            .unwrap();

        let err = client.send(request).unwrap_result().unwrap_err();
        assert!(matches!(err, HttpError::Timeout));
        assert!(!client.is_reusable());
    }

    #[test]
    fn send_adds_accept_encoding_and_decodes_gzip_response() {
        let original = vec![b'x'; 2 * crate::content_coding::DECODE_WORK_SLICE_BYTES];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        )
        .into_bytes();
        response.extend_from_slice(&compressed);

        let stream = MockStream::with_reads(vec![Ok(response)]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method("GET")
            .uri("/gzip")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.body().as_slice(), original);
        assert!(response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .is_none());

        let written = String::from_utf8(stream.written_bytes())
            .unwrap()
            .to_ascii_lowercase();
        assert!(written.contains("accept-encoding: gzip, br, zstd\r\n"));
    }

    #[test]
    fn send_combines_repeated_content_encoding_fields_in_wire_order() {
        let original = b"repeated h1 content encoding";
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(original).unwrap();
        let gzip_encoded = gzip.finish().unwrap();
        let mut compressed = Vec::new();
        {
            let mut brotli = brotli::CompressorWriter::new(&mut compressed, 4096, 5, 22);
            brotli.write_all(&gzip_encoded).unwrap();
        }

        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        )
        .into_bytes();
        response.extend_from_slice(&compressed);

        let stream = MockStream::with_reads(vec![Ok(response)]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method("GET")
            .uri("/stacked")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.body(), original);
        assert!(response
            .headers()
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .next()
            .is_none());
    }

    #[test]
    fn send_rejects_a_decoded_body_over_the_configured_limit() {
        let expanded = vec![b'x'; 4096];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&expanded).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        )
        .into_bytes();
        response.extend_from_slice(&compressed);

        let stream = MockStream::with_reads(vec![Ok(response)]);
        let mut client = H1Client::new(stream);
        client.set_max_decoded_body_size(1024);
        let request = http::Request::builder()
            .method("GET")
            .uri("/gzip-bomb")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();
        assert!(matches!(
            error,
            HttpError::DecodedBodyTooLarge { limit: 1024 }
        ));
    }

    #[test]
    fn send_rejects_compressed_wire_body_over_the_raw_limit_before_decoding() {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![b'x'; 4096]).unwrap();
        let compressed = encoder.finish().unwrap();
        let raw_limit = compressed.len() - 1;

        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        )
        .into_bytes();
        response.extend_from_slice(&compressed);

        let stream = MockStream::with_reads(vec![Ok(response)]);
        let mut client = H1Client::new(stream);
        client.set_max_raw_response_body_size(raw_limit);
        client.set_max_decoded_body_size(usize::MAX);
        let request = http::Request::builder()
            .method("GET")
            .uri("/raw-gzip-limit")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();
        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit } if limit == raw_limit
        ));
        assert!(!client.is_reusable());
    }

    #[test]
    fn send_rejects_aggregate_chunked_wire_body_over_the_raw_limit() {
        let response =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let stream = MockStream::with_reads(vec![Ok(response.to_vec())]);
        let mut client = H1Client::new(stream);
        client.set_max_raw_response_body_size(4);
        let request = http::Request::builder()
            .method("GET")
            .uri("/raw-chunked-limit")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();
        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert!(!client.is_reusable());
    }

    #[test]
    fn send_surfaces_the_stacked_content_decoding_budget() {
        let mut inner = Vec::new();
        for _ in 0..5 {
            let mut member = flate2::GzBuilder::new()
                .extra(vec![0; u16::MAX as usize])
                .write(Vec::new(), flate2::Compression::none());
            member.write_all(&[]).unwrap();
            inner.extend_from_slice(&member.finish().unwrap());
        }
        let mut compressed = Vec::new();
        {
            let mut outer = brotli::CompressorWriter::new(&mut compressed, 4096, 5, 22);
            outer.write_all(&inner).unwrap();
        }

        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip, br\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        )
        .into_bytes();
        response.extend_from_slice(&compressed);

        let stream = MockStream::with_reads(vec![Ok(response)]);
        let mut client = H1Client::new(stream);
        client.set_max_decoded_body_size(0);
        let request = http::Request::builder()
            .method("GET")
            .uri("/stacked-budget")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecodingBudgetExceeded { limit }
                if limit == crate::content_coding::STACKED_ENCODING_OVERHEAD_ALLOWANCE
        ));
    }

    #[test]
    fn decode_error_waits_for_all_chunked_trailers_before_reuse() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\n\r\n3\r\nbad\r\n0\r\nX-One: 1\r\n".to_vec()),
            Ok(b"X-Two: 2\r".to_vec()),
            Ok(b"\n\r\n".to_vec()),
        ]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method("GET")
            .uri("/chunked-trailers")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecoding(crate::ContentDecodingError::Decoder {
                encoding: crate::ContentCoding::Gzip,
                ..
            })
        ));
        assert_eq!(stream.remaining_reads(), 0);
        assert!(client.is_reusable());
    }

    #[test]
    fn decode_error_with_bytes_past_final_response_is_not_reusable() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\n\r\n3\r\nbad\r\n0\r\n\r\nunsolicited bytes"
                .to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method("GET")
            .uri("/trailing-bytes")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::ContentDecoding(_)));
        assert!(!client.is_reusable());
    }

    #[test]
    fn send_discards_every_informational_response_in_one_read() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 103 Early Hints\r\nLink: </style.css>\r\n\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
                .to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/informational")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body(), b"ok");
        assert!(client.is_reusable());
    }

    #[test]
    fn cancelling_an_incomplete_exchange_disables_reuse() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na".to_vec(),
        )]);
        stream.state.borrow_mut().wait_for_more_input = true;
        let mut client = H1Client::new(stream.clone());
        let mut exchange = Box::pin(client.send(http::Request::default()));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(exchange.as_mut().poll(&mut cx).is_pending());
        let sent = stream.written_bytes();
        assert!(!sent.is_empty());
        drop(exchange);
        let mut client = H1Client::from_connection(client.into_connection());
        assert!(!client.is_reusable());
        assert!(matches!(
            client.send(http::Request::default()).unwrap_result(),
            Err(HttpError::ConnectionClosed)
        ));
        assert_eq!(stream.written_bytes(), sent);
    }

    #[test]
    fn request_connection_close_ends_reuse_even_without_response_close() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .uri("/")
            .header("Connection", "keep-alive")
            .header("Connection", "example, ClOsE")
            .body(Vec::new())
            .unwrap();
        assert_eq!(client.send(request).unwrap_result().unwrap().body(), b"ok");
        assert!(!client.is_reusable());
        assert!(matches!(
            client.send(http::Request::default()).unwrap_result(),
            Err(HttpError::ConnectionClosed)
        ));
    }

    #[test]
    fn informational_connection_close_prevents_final_response_reuse() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 103 Early Hints\r\nConnection: close\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
                .to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/informational-close")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body(), b"ok");
        assert!(!client.is_reusable());
    }

    #[test]
    fn send_discards_informational_response_split_across_socket_reads() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 103 Early".to_vec()),
            Ok(b" Hints\r\nLink: </style.css>\r\n\r\nHTTP/1.1 2".to_vec()),
            Ok(b"00 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()),
        ]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/split-informational")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body(), b"ok");
        assert!(client.is_reusable());
    }

    #[test]
    fn send_rejects_excessive_informational_responses() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INFORMATIONAL_RESPONSES + 1);
        let stream = MockStream::with_reads(vec![Ok(wire)]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/too-many-informational")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(message) if message.contains("informational")));
        assert!(!client.is_reusable());
    }

    #[test]
    fn switching_protocols_is_rejected_without_reading_upgraded_bytes() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n"
                .to_vec()),
            Ok(b"upgraded protocol bytes".to_vec()),
        ]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/upgrade")
            .header("Host", "example.test")
            .header("Connection", "upgrade")
            .header("Upgrade", "websocket")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(message) if message.contains("upgrades")));
        assert_eq!(stream.remaining_reads(), 1);
        assert!(!client.is_reusable());
    }

    #[test]
    fn successful_connect_is_rejected_without_reading_tunneled_bytes() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec()),
            Ok(b"tunneled protocol bytes".to_vec()),
        ]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri("example.test:443")
            .header("Host", "example.test:443")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(message) if message.contains("CONNECT")));
        assert_eq!(stream.remaining_reads(), 1);
        assert!(!client.is_reusable());
    }

    #[test]
    fn unsuccessful_connect_reads_a_late_fixed_length_error_body() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 5\r\n\r\n".to_vec()),
            Ok(b"error".to_vec()),
        ]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri("example.test:443")
            .header("Host", "example.test:443")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(
            response.status(),
            http::StatusCode::PROXY_AUTHENTICATION_REQUIRED
        );
        assert_eq!(response.body(), b"error");
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "5");
        assert_eq!(stream.remaining_reads(), 0);
        assert!(client.is_reusable());
    }

    #[test]
    fn unsuccessful_connect_reads_and_normalizes_chunked_response_framing() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 407 Proxy Authentication Required\r\nTransfer-Encoding: chunked\r\nTrailer: x-checksum\r\n\r\n".to_vec()),
            Ok(b"5\r\nerror\r\n0\r\nx-checksum: ignored\r\n\r\n".to_vec()),
        ]);
        let mut client = H1Client::new(stream.clone());
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri("example.test:443")
            .header("Host", "example.test:443")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(
            response.status(),
            http::StatusCode::PROXY_AUTHENTICATION_REQUIRED
        );
        assert_eq!(response.body(), b"error");
        assert!(!response
            .headers()
            .contains_key(http::header::TRANSFER_ENCODING));
        assert!(!response.headers().contains_key(http::header::TRAILER));
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "5");
        assert_eq!(stream.remaining_reads(), 0);
        assert!(client.is_reusable());
    }

    #[test]
    fn head_request_discards_informational_response_before_final_headers() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 103 Early Hints\r\nLink: </style.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 24\r\n\r\n"
                .to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::HEAD)
            .uri("/head-after-hints")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert!(response.body().is_empty());
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "24");
        assert!(client.is_reusable());
    }

    #[test]
    fn final_response_after_informational_with_extra_bytes_is_not_reusable() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokunsolicited"
                .to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/informational-trailing")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body(), b"ok");
        assert!(!client.is_reusable());
    }

    #[test]
    fn head_response_with_unsolicited_body_bytes_is_not_reusable() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nevil".to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::HEAD)
            .uri("/head-with-body")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert!(response.body().is_empty());
        assert!(!client.is_reusable());
    }

    #[test]
    fn framing_error_marks_the_connection_non_reusable() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 1\r\n\r\n0\r\n\r\n"
                .to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("/ambiguous")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let error = client.send(request).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(_)));
        assert!(!client.is_reusable());
    }

    #[test]
    fn malformed_status_lines_mark_the_connection_non_reusable() {
        for wire in [
            b"HTTP/1.1 200 OK\nContent-Length: 0\r\n\r\n".as_slice(),
            b"HTTP/1.1 099 Invalid\r\n\r\n",
            b"HTTP/1.1 200X\r\n\r\n",
        ] {
            let stream = MockStream::with_reads(vec![Ok(wire.to_vec())]);
            let mut client = H1Client::new(stream);
            let request = http::Request::builder()
                .method(http::Method::GET)
                .uri("/malformed-status")
                .header("Host", "example.test")
                .body(Vec::new())
                .unwrap();

            let error = client.send(request).unwrap_result().unwrap_err();

            assert!(matches!(error, HttpError::Parse(_)));
            assert!(!client.is_reusable());
        }
    }

    #[test]
    fn head_response_with_content_encoding_skips_body_decode() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 24\r\n\r\n".to_vec(),
        )]);
        let mut client = H1Client::new(stream);
        let request = http::Request::builder()
            .method(http::Method::HEAD)
            .uri("/head")
            .header("Host", "example.test")
            .body(Vec::new())
            .unwrap();

        let response = client.send(request).unwrap_result().unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert!(response.body().is_empty());
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("24")
        );
        assert!(client.is_reusable());
    }
}
