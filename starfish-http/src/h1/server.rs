//! HTTP/1.1 server — reads requests and sends responses.
//!
//! [`H1Server`] wraps an [`H1Connection`] and provides methods for
//! reading incoming requests and sending responses on a per-connection basis.
//! Optional monotonic timeouts bound the header, body and idle waits separately.
//! Bytes following a complete request in the same read are retained for the
//! next call, including pipelined requests. Responses must be sent in request
//! order. HTTP/1.0 clients receive neither transfer codings nor 1xx responses.
//! A request declaring `Connection: close` ends that receive boundary;
//! any already-buffered later request bytes are discarded while its accepted
//! response remains writable and automatically carries `Connection: close`.
//! A final response independently declaring `Connection: close`
//! ends both directions: buffered bytes and already accepted later pipelined
//! requests are discarded, and no further response may be written.
//! Abandoning or partially writing one response makes the connection unusable
//! for further response writes. A terminal parsing failure may be
//! answered exactly once with [`H1Server::send_error_response`] after all
//! previously accepted requests have received their ordered responses. At most
//! 1024 unanswered requests are retained, at most 16 informational responses
//! may precede each final response, and successful CONNECT responses are
//! rejected because this buffered API cannot hand off a live tunnel stream.
//! After sending a final reply, [`H1Server::shutdown`] drains unread input
//! with a cancellation deadline before dropping the transport.

use std::collections::VecDeque;
use std::time::Duration;

use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_write::{AsyncWrite, AsyncWriteExtension};
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use super::connection::H1Connection;
use super::encoder;
use super::parser::RequestParser;
use crate::error::HttpError;

/// HTTP/1.1 server connection handler.
pub struct H1Server<S> {
    conn: H1Connection<S>,
    read_ahead: Vec<u8>,
    partial_request: Option<RequestParser>,
    header_timeout: Option<Duration>,
    body_timeout: Option<Duration>,
    keep_alive_timeout: Option<Duration>,
    // Keep the original clock across short reads and resumed recv_request calls.
    active_phase: Option<(ReceivePhase, Option<IOTimeout>)>,
    pending_response_methods: VecDeque<PendingResponse>,
    pending_informational_responses: usize,
    terminal_request_error: Option<FailedRequest>,
    response_writes_disabled: bool,
    max_raw_request_body_size: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceivePhase {
    Idle,
    Headers,
    Body,
}

struct FailedRequest {
    method: Option<http::Method>,
    supports_transfer_encoding: bool,
}

#[derive(Clone, Debug)]
struct PendingResponse {
    method: http::Method,
    version: http::Version,
    close_after_final: bool,
}

impl PendingResponse {
    fn new(method: http::Method, version: http::Version, close_after_final: bool) -> Self {
        Self {
            method,
            version,
            close_after_final,
        }
    }
}

impl<S: AsyncRead + AsyncWrite> H1Server<S> {
    /// Create a new H1Server wrapping the given stream.
    pub fn new(stream: S) -> Self {
        Self {
            conn: H1Connection::new(stream),
            read_ahead: Vec::new(),
            partial_request: None,
            header_timeout: None,
            body_timeout: None,
            keep_alive_timeout: None,
            active_phase: None,
            pending_response_methods: VecDeque::new(),
            pending_informational_responses: 0,
            terminal_request_error: None,
            response_writes_disabled: false,
            max_raw_request_body_size: crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE,
        }
    }

    /// Set the maximum raw request-body bytes buffered per request.
    ///
    /// The default is [`crate::DEFAULT_MAX_RAW_REQUEST_BODY_SIZE`]. An
    /// oversized `Content-Length` declaration fails before any payload byte is
    /// read, chunked accumulation is bounded incrementally, and both report
    /// [`HttpError::RawRequestBodyTooLarge`]. Like other terminal request
    /// parse failures, the rejection may be answered exactly once with
    /// [`H1Server::send_error_response`] (typically `413 Content Too Large`)
    /// after earlier accepted requests are answered.
    pub fn set_max_raw_request_body_size(&mut self, max: usize) {
        self.max_raw_request_body_size = max;
    }

    /// Limit the entire request line and headers. Starts at the first
    /// receive on a new connection and after the idle wait on later requests.
    /// Buffered input is parsed before starting a wait. Defaults to unbounded.
    pub fn set_header_timeout(&mut self, timeout: Option<Duration>) {
        self.header_timeout = timeout;
    }

    /// Limit the time to finish an incomplete body after parsing its headers,
    /// including chunk trailers, waiting for prior replies and writing the
    /// automatic 100 Continue. Defaults to unbounded.
    pub fn set_body_timeout(&mut self, timeout: Option<Duration>) {
        self.body_timeout = timeout;
    }

    /// Limit waiting for the next request line to start. An ignored leading
    /// CRLF leaves the idle clock running. Starts on receive, excluding
    /// application processing between calls. Defaults to unbounded.
    pub fn set_keep_alive_timeout(&mut self, timeout: Option<Duration>) {
        self.keep_alive_timeout = timeout;
    }

    /// Read the next HTTP request from the connection.
    ///
    /// Returns `None` if the connection was closed cleanly. Reading pauses with
    /// [`HttpError::TooManyPendingResponses`] once 1024 accepted requests are
    /// awaiting their ordered responses. An HTTP/1.1 request expecting
    /// 100 Continue receives it before the next body read. On
    /// [`HttpError::PriorResponsePendingForContinue`], send the outstanding
    /// final responses, then resume this call.
    ///
    /// Each phase samples its limit once. Partial reads and resuming a
    /// cancelled receive preserve the running monotonic budget. Zero expires
    /// before the next I/O. Expiry returns an I/O timeout and stops further
    /// reads. Earlier requests can still be answered in order. A failed
    /// automatic 100 Continue write or flush also disables all output.
    ///
    /// # Cancellation
    ///
    /// The parser retains the partial request. Resume only if
    /// [`Self::is_reusable`] returns true and the transport guarantees that
    /// cancelling a pending read loses no bytes. Otherwise close the connection.
    /// Cancelling the automatic 100 Continue write or flush makes the
    /// connection non-reusable.
    pub async fn recv_request(&mut self) -> Result<Option<http::Request<Vec<u8>>>, HttpError> {
        if self.terminal_request_error.is_some() || self.response_writes_disabled {
            return Err(HttpError::Parse(
                "H1Server cannot read another request after a terminal exchange".into(),
            ));
        }
        if !self.conn.keep_alive {
            // A previously accepted request disabled keep-alive. Bytes read
            // past that request are outside the receive boundary and must
            // never become another application request. A request-count reuse
            // policy is not itself a receive boundary for bytes already read.
            // The accepted response remains writable.
            self.read_ahead.clear();
            return Ok(None);
        }
        if self.pending_response_methods.len() >= crate::MAX_TRACKED_REQUEST_METHODS {
            return Err(HttpError::TooManyPendingResponses {
                limit: crate::MAX_TRACKED_REQUEST_METHODS,
            });
        }
        if !self.read_ahead.is_empty() {
            let buffered = std::mem::take(&mut self.read_ahead);
            if let Some(request) = self.feed_request(&buffered)? {
                return Ok(Some(request));
            }
        }

        let mut read_buf = [0u8; 4096];
        loop {
            let timeout = self.receive_timeout();
            if timeout.is_some_and(|t| t.remaining_duration().is_zero()) {
                return Err(self.fail_receive(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "HTTP request deadline elapsed before I/O",
                )));
            }
            if let Some(parser) = &mut self.partial_request {
                if parser.continue_pending {
                    if !self.pending_response_methods.is_empty() {
                        return Err(HttpError::PriorResponsePendingForContinue);
                    }
                    parser.continue_pending = false;
                    self.write_response_bytes(b"HTTP/1.1 100 Continue\r\n\r\n", timeout)
                        .await?;
                    self.pending_informational_responses += 1;
                    continue;
                }
            }
            let n = match self
                .conn
                .stream
                .read_with_timeout(&mut read_buf, &timeout)
                .await
            {
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => 0,
                Err(error) => return Err(self.fail_receive(error)),
            };
            if n == 0 {
                self.conn.update_keep_alive(false);
                if let Some(parser) = self.partial_request.take() {
                    if parser.has_started_request() {
                        self.record_terminal_request_error(&parser);
                        return Err(HttpError::UnexpectedEof);
                    }
                }
                return Ok(None);
            }
            if let Some(request) = self.feed_request(&read_buf[..n])? {
                return Ok(Some(request));
            }
        }
    }

    fn receive_timeout(&mut self) -> Option<IOTimeout> {
        let (phase, limit) = match self.partial_request.as_ref() {
            Some(parser) if parser.reading_body() => (ReceivePhase::Body, self.body_timeout),
            parser
                if self.conn.request_count != 0
                    && parser.is_none_or(RequestParser::waiting_for_request_line) =>
            {
                (ReceivePhase::Idle, self.keep_alive_timeout)
            }
            _ => (ReceivePhase::Headers, self.header_timeout),
        };
        if let Some((active, timeout)) = self.active_phase {
            if active == phase {
                return timeout;
            }
        }
        let timeout = limit.map(IOTimeout::monotonic);
        self.active_phase = Some((phase, timeout));
        timeout
    }

    fn stop_receiving(&mut self) {
        self.partial_request = None;
        self.active_phase = None;
        self.read_ahead.clear();
        self.conn.update_keep_alive(false);
    }

    fn fail_receive(&mut self, error: std::io::Error) -> HttpError {
        self.stop_receiving();
        if error.kind() == std::io::ErrorKind::TimedOut {
            if let Some(last) = self.pending_response_methods.back_mut() {
                last.close_after_final = true;
            }
        }
        HttpError::Io(error)
    }

    fn feed_request(&mut self, bytes: &[u8]) -> Result<Option<http::Request<Vec<u8>>>, HttpError> {
        let mut parser = self.partial_request.take().unwrap_or_else(|| {
            RequestParser::with_max_raw_request_body_size(self.max_raw_request_body_size)
        });
        let error = match parser.feed(bytes) {
            Ok((consumed, true)) => {
                self.active_phase = None;
                self.read_ahead.extend_from_slice(&bytes[consumed..]);
                return self.finish_request(parser).map(Some);
            }
            Ok((consumed, false)) if consumed == bytes.len() => {
                self.partial_request = Some(parser);
                return Ok(None);
            }
            Ok(_) => HttpError::Parse("incomplete request parser left unconsumed bytes".into()),
            Err(error) => error,
        };
        self.record_terminal_request_error(&parser);
        Err(error)
    }

    /// Send an HTTP response for the oldest request awaiting a response.
    ///
    /// Response content is suppressed for `HEAD` while representation metadata
    /// such as `Content-Length` is preserved. A successful response to CONNECT
    /// is rejected because this API has no streaming tunnel handoff. The final
    /// response to a non-persistent request automatically carries
    /// `Connection: close`. For HTTP/1.0 requests the caller must supply a
    /// final response without Transfer-Encoding. Rejection leaves the slot open.
    pub async fn send_response(
        &mut self,
        mut response: http::Response<Vec<u8>>,
    ) -> Result<(), HttpError> {
        if self.response_writes_disabled {
            return Err(HttpError::Parse(
                "H1Server response writes are disabled after a terminal exchange".into(),
            ));
        }
        let Some(pending_response) = self.pending_response_methods.front().cloned() else {
            return Err(HttpError::Parse(
                "H1Server has no request awaiting a response".into(),
            ));
        };
        let request_method = pending_response.method;
        if response.status() == http::StatusCode::SWITCHING_PROTOCOLS {
            return Err(HttpError::Parse(
                "H1Server cannot hand off an upgraded protocol stream".into(),
            ));
        }
        if request_method == http::Method::CONNECT && response.status().is_success() {
            return Err(HttpError::Parse(
                "H1Server successful CONNECT requires a streaming tunnel API".into(),
            ));
        }
        if pending_response.version == http::Version::HTTP_10 {
            if response.status().is_informational()
                || response
                    .headers()
                    .contains_key(http::header::TRANSFER_ENCODING)
            {
                return Err(HttpError::Parse(
                    "HTTP/1.0 requires a final response without Transfer-Encoding".into(),
                ));
            }
            if !pending_response.close_after_final
                && !super::connection_requests_close(response.headers())
                && !super::has_header_token(response.headers(), "connection", "keep-alive")
            {
                response.headers_mut().append(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("keep-alive"),
                );
            }
        }
        if pending_response.close_after_final && !response.status().is_informational() {
            response.headers_mut().insert(
                http::header::CONNECTION,
                http::HeaderValue::from_static("close"),
            );
        }
        let response_requests_close = super::connection_requests_close(response.headers());
        if response.status().is_informational() && response_requests_close {
            return Err(HttpError::Parse(
                "H1Server cannot send Connection: close on an informational response".into(),
            ));
        }
        if response.status().is_informational()
            && self.pending_informational_responses >= crate::MAX_INFORMATIONAL_RESPONSES
        {
            return Err(HttpError::Parse(format!(
                "H1Server cannot send more than {} informational responses for one request",
                crate::MAX_INFORMATIONAL_RESPONSES
            )));
        }
        let wire = encoder::encode_response_for_method(&response, Some(&request_method))?;
        if response_requests_close {
            self.stop_receiving();
        }
        self.write_response_bytes(&wire, None).await?;
        if response.status().is_informational() {
            self.pending_informational_responses += 1;
        } else {
            self.pending_response_methods.pop_front();
            self.pending_informational_responses = 0;
            if response_requests_close {
                // The close response is the final message on this connection.
                // Requests accepted from earlier pipelined reads no longer have
                // a legal response slot and must not remain writable.
                self.pending_response_methods.clear();
                self.pending_informational_responses = 0;
                self.terminal_request_error = None;
                self.response_writes_disabled = true;
            }
        }
        Ok(())
    }

    /// Send one terminal error response after request parsing failed.
    ///
    /// The response is permitted only after every previously accepted request
    /// has received its ordered response. It must have a 4xx or 5xx status;
    /// `Connection: close` is inserted and the connection is permanently made
    /// non-reusable before any bytes are written. If the peer may still be
    /// uploading, follow a successful response with [`Self::shutdown`].
    /// Flushing alone cannot ensure that the peer receives the response.
    pub async fn send_error_response(
        &mut self,
        mut response: http::Response<Vec<u8>>,
    ) -> Result<(), HttpError> {
        if self.response_writes_disabled {
            return Err(HttpError::Parse(
                "H1Server response writes are disabled after a terminal exchange".into(),
            ));
        }
        let Some(failed) = &self.terminal_request_error else {
            return Err(HttpError::Parse(
                "H1Server has no terminal request parsing error to answer".into(),
            ));
        };
        if !failed.supports_transfer_encoding
            && response
                .headers()
                .contains_key(http::header::TRANSFER_ENCODING)
        {
            return Err(HttpError::Parse(
                "error response requires an HTTP/1.1 request for Transfer-Encoding".into(),
            ));
        }
        if !self.pending_response_methods.is_empty() {
            return Err(HttpError::Parse(
                "H1Server must answer previously accepted requests before the terminal parsing error"
                    .into(),
            ));
        }
        if !response.status().is_client_error() && !response.status().is_server_error() {
            return Err(HttpError::Parse(
                "H1Server terminal request error requires a 4xx or 5xx response".into(),
            ));
        }

        response.headers_mut().insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("close"),
        );
        let wire = encoder::encode_response_for_method(&response, failed.method.as_ref())?;

        // Latch the terminal state before I/O so a partial write or flush
        // failure can never be retried on a desynchronized connection.
        self.terminal_request_error = None;
        self.response_writes_disabled = true;
        self.conn.update_keep_alive(false);
        self.conn
            .stream
            .write_all(&wire)
            .await
            .map_err(HttpError::Io)?;
        self.conn.stream.flush().await.map_err(HttpError::Io)
    }

    /// Finish writes and discard unread input with a cancellation deadline.
    ///
    /// Call after the last response. This consumes the connection, including
    /// any pipelined requests. TCP sends a FIN and TLS first sends close_notify.
    /// This reduces the risk of resetting the connection with unread input.
    /// Success reports a clean peer EOF. It cannot confirm that the peer's
    /// application processed the response.
    /// TLS can report `UnexpectedEof` when the peer drops TCP without
    /// sending `close_notify`, even after receiving the response.
    ///
    /// Write shutdown and all drain reads share one timeout. Choose a short
    /// timeout because a continuously sending peer can keep the drain busy
    /// for the entire interval. There is no byte cap. A zero timeout
    /// consumes the server and returns `TimedOut` before sending a TLS alert,
    /// explicitly half-closing the transport or reading input.
    ///
    /// Expiry requests cancellation of pending I/O. The reactor must keep
    /// buffers alive until the backend confirms completion, so this method
    /// can return after the deadline. Linux retries cancellation when its
    /// submission queue was full. A stalled backend can still delay completion
    /// indefinitely. Custom transports must honor timeouts and implement
    /// write shutdown.
    pub async fn shutdown(mut self, timeout: std::time::Duration) -> std::io::Result<()> {
        use starfish_reactor::cooperative_io::io_timeout::IODeadline;
        use std::time::Instant;

        let budget = IODeadline::capture(IOTimeout::Duration(timeout), Instant::now());
        self.conn
            .stream
            .shutdown_write_with_timeout(&Some(budget.remaining_io_timeout()?))
            .await?;
        let mut buf = [0; 4096];
        while self
            .conn
            .stream
            .read_with_timeout(&mut buf, &Some(budget.remaining_io_timeout()?))
            .await?
            != 0
        {}
        Ok(())
    }

    /// Abandon the oldest request awaiting a response.
    ///
    /// HTTP/1.1 responses are ordered on the connection, so skipping an
    /// exchange cannot be recovered in place. This consumes the pending method
    /// and permanently disables further response writes on this server.
    pub fn abandon_response(&mut self) -> Result<(), HttpError> {
        if self.response_writes_disabled {
            return Err(HttpError::Parse(
                "H1Server response writes are already disabled".into(),
            ));
        }
        if self.pending_response_methods.pop_front().is_none() {
            return Err(HttpError::Parse(
                "H1Server has no request awaiting a response".into(),
            ));
        }
        self.pending_informational_responses = 0;
        self.response_writes_disabled = true;
        self.conn.update_keep_alive(false);
        Ok(())
    }

    /// Whether the connection should accept more requests.
    pub fn is_reusable(&self) -> bool {
        self.terminal_request_error.is_none()
            && !self.response_writes_disabled
            && self.conn.is_reusable()
    }

    /// Consume the server and return the underlying connection.
    ///
    /// Partial requests, buffered pipelined bytes and pending responses
    /// cannot be represented by [`H1Connection`], so any of these marks the
    /// returned connection non-reusable. Call [`Self::recv_request`] and
    /// [`Self::send_response`] to drain them before consuming the server.
    pub fn into_connection(mut self) -> H1Connection<S> {
        if self.terminal_request_error.is_some()
            || self.response_writes_disabled
            || self.partial_request.is_some()
            || !self.read_ahead.is_empty()
            || !self.pending_response_methods.is_empty()
        {
            self.conn.update_keep_alive(false);
        }
        self.conn
    }

    fn finish_request(
        &mut self,
        mut parser: RequestParser,
    ) -> Result<http::Request<Vec<u8>>, HttpError> {
        let keep_alive = parser.keep_alive();
        let request = match parser.take_request() {
            Ok(request) => request,
            Err(error) => {
                self.record_terminal_request_error(&parser);
                return Err(error);
            }
        };
        self.pending_response_methods
            .push_back(PendingResponse::new(
                request.method().clone(),
                request.version(),
                !keep_alive,
            ));
        self.conn.update_keep_alive(keep_alive);
        self.conn.increment_request_count();
        self.conn.touch();
        Ok(request)
    }

    async fn write_response_bytes(
        &mut self,
        wire: &[u8],
        timeout: Option<IOTimeout>,
    ) -> Result<(), HttpError> {
        // A cancelled write may have already reached the peer.
        self.response_writes_disabled = true;
        if let Err(error) = self
            .conn
            .stream
            .write_all_with_timeout(wire, &timeout)
            .await
        {
            self.finish_failed_response_write();
            return Err(HttpError::Io(error));
        }
        if let Err(error) = self.conn.stream.flush_with_timeout(&timeout).await {
            self.finish_failed_response_write();
            return Err(HttpError::Io(error));
        }
        self.response_writes_disabled = false;
        Ok(())
    }

    fn finish_failed_response_write(&mut self) {
        self.pending_response_methods.pop_front();
        self.pending_informational_responses = 0;
        self.response_writes_disabled = true;
        self.stop_receiving();
    }

    fn record_terminal_request_error(&mut self, parser: &RequestParser) {
        self.terminal_request_error = Some(FailedRequest {
            method: parser.request_method().cloned(),
            supports_transfer_encoding: parser.supports_transfer_encoding(),
        });
        self.conn.update_keep_alive(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io;
    use std::rc::Rc;

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BlockOn {
        Write,
        Flush,
    }

    #[derive(Default)]
    struct MockState {
        reads: VecDeque<io::Result<Vec<u8>>>,
        waits: Vec<Option<IOTimeout>>,
        written: Vec<u8>,
        flushes: usize,
        pending_when_empty: bool,
        block_on: Option<BlockOn>,
        write_error: Option<io::ErrorKind>,
        flush_error: Option<io::ErrorKind>,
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
                    ..MockState::default()
                })),
            }
        }

        fn with_write_failure() -> Self {
            let stream = Self::default();
            stream.state.borrow_mut().write_error = Some(io::ErrorKind::BrokenPipe);
            stream
        }

        fn with_flush_failure(reads: Vec<io::Result<Vec<u8>>>) -> Self {
            let stream = Self::with_reads(reads);
            stream.state.borrow_mut().flush_error = Some(io::ErrorKind::BrokenPipe);
            stream
        }

        fn written_bytes(&self) -> Vec<u8> {
            self.state.borrow().written.clone()
        }

        fn flush_count(&self) -> usize {
            self.state.borrow().flushes
        }

        fn assert_phase_waits(&self, phases: &[(u64, usize)]) {
            let state = self.state.borrow();
            let mut waits = state.waits.as_slice();
            for &(seconds, count) in phases {
                let (phase, rest) = waits.split_at(count);
                let Some(IOTimeout::Monotonic {
                    started_at,
                    duration,
                }) = phase[0]
                else {
                    panic!("expected a running monotonic timeout");
                };
                assert_eq!(duration, Duration::from_secs(seconds));
                for wait in phase {
                    assert!(
                        matches!(*wait, Some(IOTimeout::Monotonic { started_at: start, duration: limit })
                        if start == started_at && limit == duration)
                    );
                }
                waits = rest;
            }
            assert!(waits.is_empty());
        }
    }

    impl AsyncRead for MockStream {
        fn read_with_timeout(
            &mut self,
            buf: &mut [u8],
            timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<usize>> {
            self.state.borrow_mut().waits.push(*timeout);
            let next = self.state.borrow_mut().reads.pop_front();
            let pending = self.state.borrow().pending_when_empty;
            async move {
                let chunk = match next {
                    Some(result) => result?,
                    None if pending => std::future::pending().await,
                    None => Vec::new(),
                };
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
            timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<usize>> {
            self.state.borrow_mut().waits.push(*timeout);
            let state = self.state.clone();
            let data = buf.to_vec();
            async move {
                if state.borrow().block_on == Some(BlockOn::Write) {
                    std::future::pending::<()>().await;
                }
                if let Some(kind) = state.borrow().write_error {
                    return Err(io::Error::new(kind, "write failed"));
                }
                state.borrow_mut().written.extend_from_slice(&data);
                Ok(data.len())
            }
        }

        fn flush_with_timeout(
            &mut self,
            timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<()>> {
            self.state.borrow_mut().waits.push(*timeout);
            let state = self.state.clone();
            async move {
                if state.borrow().block_on == Some(BlockOn::Flush) {
                    std::future::pending::<()>().await;
                }
                if let Some(kind) = state.borrow().flush_error {
                    return Err(io::Error::new(kind, "flush failed"));
                }
                state.borrow_mut().flushes += 1;
                Ok(())
            }
        }
    }

    fn poll_once_pending(future: impl Future) {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(future.as_mut().poll(&mut context).is_pending());
    }

    #[test]
    fn request_timeouts_survive_fragmentation_continue_and_receive_cancellation() {
        let stream = MockStream::with_reads(vec![
            Ok(b"POST / HTTP/1.1\r\nHo".to_vec()),
            Ok(b"st: example.test\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n".to_vec()),
            Ok(b"ab".to_vec()),
        ]);
        stream.state.borrow_mut().pending_when_empty = true;
        let mut server = H1Server::new(stream.clone());
        server.set_header_timeout(Some(Duration::from_secs(10)));
        server.set_body_timeout(Some(Duration::from_secs(20)));
        server.set_keep_alive_timeout(Some(Duration::from_secs(30)));
        poll_once_pending(server.recv_request());
        stream
            .state
            .borrow_mut()
            .reads
            .push_back(Ok(b"cd".to_vec()));
        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.body(), b"abcd");
        poll_once_pending(server.recv_request());
        // A restarted phase would now expire before the resumed read.
        server.set_keep_alive_timeout(Some(Duration::ZERO));
        stream
            .state
            .borrow_mut()
            .reads
            .push_back(Ok(b"GET /next HTTP/1.1\r\n".to_vec()));
        poll_once_pending(server.recv_request());
        server.set_header_timeout(Some(Duration::ZERO));
        stream
            .state
            .borrow_mut()
            .reads
            .push_back(Ok(b"Host: example.test\r\n\r\n".to_vec()));
        let second = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(second.uri(), "/next");

        // The body budget includes the Continue write and flush. Each
        // cancelled read and its retry must share the same clock.
        stream.assert_phase_waits(&[(10, 2), (20, 5), (30, 2), (10, 2)]);
    }

    #[test]
    fn chunk_framing_and_trailers_share_the_body_deadline() {
        let stream = MockStream::with_reads(vec![
            Ok(b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec()),
            Ok(b"2\r\n".to_vec()),
            Ok(b"hi".to_vec()),
            Ok(b"\r\n0\r\n".to_vec()),
            Ok(b"X-Checksum: ok\r\n".to_vec()),
            Err(io::ErrorKind::TimedOut.into()),
        ]);
        let mut server = H1Server::new(stream.clone());
        server.set_header_timeout(Some(Duration::from_secs(10)));
        server.set_body_timeout(Some(Duration::from_secs(20)));
        assert!(matches!(server.recv_request().unwrap_result(),
            Err(HttpError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        stream.assert_phase_waits(&[(10, 1), (20, 5)]);
        assert!(!server.is_reusable());
    }

    #[test]
    fn timed_out_continue_discards_input_and_keeps_output_disabled() {
        for step in [BlockOn::Write, BlockOn::Flush] {
            let stream = MockStream::with_reads(vec![Ok(
                b"POST / HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n"
                    .to_vec(),
            )]);
            match step {
                BlockOn::Write => {
                    stream.state.borrow_mut().write_error = Some(io::ErrorKind::TimedOut)
                }
                BlockOn::Flush => {
                    stream.state.borrow_mut().flush_error = Some(io::ErrorKind::TimedOut)
                }
            }
            let mut server = H1Server::new(stream.clone());
            server.set_header_timeout(Some(Duration::from_secs(10)));
            server.set_body_timeout(Some(Duration::from_secs(20)));
            assert!(matches!(server.recv_request().unwrap_result(),
                Err(HttpError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
            stream.assert_phase_waits(&[(10, 1), (20, if step == BlockOn::Write { 1 } else { 2 })]);
            assert!(server.partial_request.is_none());
            assert!(server.active_phase.is_none());
            assert!(server.response_writes_disabled);
            assert!(!server.is_reusable());
            assert!(matches!(
                server.recv_request().unwrap_result(),
                Err(HttpError::Parse(_))
            ));
        }
    }

    #[test]
    fn pipelined_timeout_skips_idle_and_preserves_ordered_replies() {
        let stream = MockStream::with_reads(vec![
            Ok(b"GET /one HTTP/1.1\r\nHost: a\r\n\r\nGET /two HTTP/1.1\r\nHost: a\r\n\r\nGET /three HTTP/1.1\r\n".to_vec()),
            Err(io::ErrorKind::TimedOut.into()),
        ]);
        let mut server = H1Server::new(stream.clone());
        server.set_keep_alive_timeout(Some(Duration::ZERO));
        server.set_header_timeout(Some(Duration::from_secs(5)));
        for uri in ["/one", "/two"] {
            assert_eq!(
                server
                    .recv_request()
                    .unwrap_result()
                    .unwrap()
                    .unwrap()
                    .uri(),
                uri
            );
        }
        assert!(matches!(server.recv_request().unwrap_result(),
            Err(HttpError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        assert_eq!(stream.state.borrow().waits.len(), 2);
        assert!(!server.is_reusable());
        assert!(server.recv_request().unwrap_result().unwrap().is_none());
        for body in ["first", "second"] {
            server
                .send_response(http::Response::new(body.as_bytes().to_vec()))
                .unwrap_result()
                .unwrap();
        }
        let wire = String::from_utf8(stream.written_bytes())
            .unwrap()
            .to_ascii_lowercase();
        assert!(wire.find("first").unwrap() < wire.find("connection: close").unwrap());
        assert!(wire.ends_with("second"));
    }

    #[test]
    fn expired_body_timeout_prevents_continue_and_further_input() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST / HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 1\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.set_body_timeout(Some(Duration::ZERO));
        assert!(matches!(server.recv_request().unwrap_result(),
            Err(HttpError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        assert!(stream.written_bytes().is_empty());
        assert!(!server.is_reusable());
        assert!(server.recv_request().unwrap_result().unwrap().is_none());
    }

    #[test]
    fn continue_is_flushed_once_before_waiting_for_the_body() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nExpect: 100-Continue\r\nContent-Length: 4\r\n\r\n".to_vec(),
        )]);
        stream.state.borrow_mut().pending_when_empty = true;
        let mut server = H1Server::new(stream.clone());
        poll_once_pending(server.recv_request());
        assert_eq!(stream.written_bytes(), b"HTTP/1.1 100 Continue\r\n\r\n");
        assert_eq!(stream.flush_count(), 1);
        stream
            .state
            .borrow_mut()
            .reads
            .push_back(Ok(b"data".to_vec()));
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.body(), b"data");
        assert_eq!(stream.flush_count(), 1);
    }

    #[test]
    fn paused_continue_observes_body_expiry_only_when_receiving_resumes() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /one HTTP/1.1\r\nHost: a\r\n\r\nPOST /two HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 1\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.set_body_timeout(Some(Duration::from_secs(5)));
        server.recv_request().unwrap_result().unwrap().unwrap();
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::PriorResponsePendingForContinue)
        ));

        // Advance the running body clock while the application owns the turn.
        let Some((
            ReceivePhase::Body,
            Some(IOTimeout::Monotonic {
                started_at,
                duration,
            }),
        )) = &mut server.active_phase
        else {
            panic!("missing body clock")
        };
        *started_at -= *duration;
        let first = http::Response::builder()
            .status(204)
            .body(Vec::new())
            .unwrap();
        server.send_response(first).unwrap_result().unwrap();
        assert!(server.partial_request.is_some());
        assert!(matches!(server.recv_request().unwrap_result(),
            Err(HttpError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        assert!(server.partial_request.is_none());
        assert!(!server.is_reusable());
        assert_eq!(stream.written_bytes(), b"HTTP/1.1 204 No Content\r\n\r\n");
    }

    #[test]
    fn pipelined_continue_waits_for_the_earlier_final_response() {
        let stream = MockStream::with_reads(vec![
            Ok(b"GET /one HTTP/1.1\r\nHost: example.test\r\n\r\nPOST /two HTTP/1.1\r\nHost: example.test\r\nExpect: 100-continue\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec()),
            Ok(b"4\r\ndata\r\n0\r\n\r\n".to_vec()),
        ]);
        let mut server = H1Server::new(stream.clone());
        assert_eq!(
            server
                .recv_request()
                .unwrap_result()
                .unwrap()
                .unwrap()
                .uri(),
            "/one"
        );
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::PriorResponsePendingForContinue)
        ));
        assert!(stream.written_bytes().is_empty());
        let first = http::Response::builder()
            .status(204)
            .body(Vec::new())
            .unwrap();
        server.send_response(first).unwrap_result().unwrap();
        let second = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(second.body(), b"data");
        assert_eq!(
            stream.written_bytes(),
            b"HTTP/1.1 204 No Content\r\n\r\nHTTP/1.1 100 Continue\r\n\r\n"
        );
        assert_eq!(server.pending_informational_responses, 1);
    }

    #[test]
    fn continue_is_skipped_for_http_10_and_complete_requests() {
        for (version, length, buffered, next_read) in
            [("1.0", 1, "", "x"), ("1.1", 0, "", ""), ("1.1", 1, "x", "")]
        {
            let wire = format!("POST / HTTP/{version}\r\nHost: example.test\r\nContent-Length: {length}\r\nExpect: 100-continue\r\n\r\n{buffered}");
            let stream = MockStream::with_reads(vec![
                Ok(wire.into_bytes()),
                Ok(next_read.as_bytes().to_vec()),
            ]);
            let mut server = H1Server::new(stream.clone());
            server.recv_request().unwrap_result().unwrap().unwrap();
            assert!(stream.written_bytes().is_empty());
        }
    }

    #[test]
    fn oversized_request_receives_no_continue() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST / HTTP/1.1\r\nHost: example.test\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.set_max_raw_request_body_size(3);
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::RawRequestBodyTooLarge { limit: 3 })
        ));
        assert!(stream.written_bytes().is_empty());
    }

    #[test]
    fn shutdown_charges_half_close_and_each_positive_read_to_one_deadline() {
        use std::time::{Duration, Instant};

        struct Drain<'a> {
            waits: &'a mut Vec<(Duration, Duration)>,
        }

        impl Drain<'_> {
            fn step(&mut self, timeout: &Option<IOTimeout>) {
                let Some(wait @ IOTimeout::Monotonic { .. }) = *timeout else {
                    panic!("shutdown must pass its running budget");
                };
                let remaining = wait.remaining_duration();
                // Measure the time actually spent inside the transport. No
                // upper bound on scheduler latency is needed for the comparison.
                let start = Instant::now();
                std::thread::sleep(Duration::from_millis(2));
                self.waits.push((remaining, start.elapsed()));
            }
        }

        impl AsyncWrite for Drain<'_> {
            async fn write_with_timeout(
                &mut self,
                _: &[u8],
                _: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                unreachable!("shutdown must not write another response")
            }

            async fn shutdown_write_with_timeout(
                &mut self,
                timeout: &Option<IOTimeout>,
            ) -> io::Result<()> {
                assert!(self.waits.is_empty());
                self.step(timeout);
                Ok(())
            }
        }

        impl AsyncRead for Drain<'_> {
            async fn read_with_timeout(
                &mut self,
                buf: &mut [u8],
                timeout: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                assert!((1..=3).contains(&self.waits.len()));
                self.step(timeout);
                if self.waits.len() == 4 {
                    return Ok(0);
                }
                buf[0] = 1;
                Ok(1)
            }
        }

        let mut waits = Vec::new();
        let budget = Duration::from_secs(60);
        H1Server::new(Drain { waits: &mut waits })
            .shutdown(budget)
            .unwrap_result()
            .unwrap();
        assert_eq!(waits.len(), 4); // half-close, two positive reads, EOF
        assert!(waits[0].0 <= budget);
        for pair in waits.windows(2) {
            let (before, elapsed) = pair[0];
            let (after, _) = pair[1];
            assert!(!elapsed.is_zero());
            assert!(after + elapsed <= before, "{waits:?}");
        }
    }

    #[test]
    fn shutdown_with_no_budget_does_not_wait_for_input() {
        let server = H1Server::new(MockStream::with_reads(Vec::new()));
        let error = server
            .shutdown(std::time::Duration::ZERO)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn cancelled_request_read_resumes_on_the_same_frame() {
        let stream = MockStream::with_reads(vec![Ok(b"GET /split HTTP/1.1\r\nHo".to_vec())]);
        stream.state.borrow_mut().pending_when_empty = true;
        let mut server = H1Server::new(stream.clone());
        poll_once_pending(server.recv_request());
        assert!(server.is_reusable());
        stream
            .state
            .borrow_mut()
            .reads
            .push_back(Ok(b"st: example.test\r\n\r\n".to_vec()));
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.uri(), "/split");
    }

    #[test]
    fn cancelling_automatic_continue_prevents_request_reuse() {
        let headers = b"POST / HTTP/1.1\r\nHost: example.test\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n";
        for stage in [BlockOn::Write, BlockOn::Flush] {
            let stream = MockStream::with_reads(vec![Ok(headers.to_vec()), Ok(b"data".to_vec())]);
            stream.state.borrow_mut().block_on = Some(stage);
            let mut server = H1Server::new(stream.clone());

            poll_once_pending(server.recv_request());
            stream.state.borrow_mut().block_on = None;
            let expected: &[u8] = match stage {
                BlockOn::Write => b"",
                BlockOn::Flush => b"HTTP/1.1 100 Continue\r\n\r\n",
            };
            assert_eq!(stream.written_bytes(), expected);
            assert!(!server.is_reusable());
            assert!(matches!(
                server.recv_request().unwrap_result(),
                Err(HttpError::Parse(_))
            ));
            assert_eq!(stream.state.borrow().reads.len(), 1);
            assert_eq!(stream.written_bytes(), expected);
            assert_eq!(stream.flush_count(), 0);
        }
    }

    #[test]
    fn cancelled_response_flush_prevents_repeating_the_response() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.recv_request().unwrap_result().unwrap().unwrap();
        stream.state.borrow_mut().block_on = Some(BlockOn::Flush);
        poll_once_pending(server.send_response(http::Response::new(Vec::new())));
        let written = stream.written_bytes();
        stream.state.borrow_mut().block_on = None;
        assert!(server
            .send_response(http::Response::new(Vec::new()))
            .unwrap_result()
            .is_err());
        assert_eq!(stream.written_bytes(), written);
        assert!(!server.into_connection().is_reusable());
    }

    #[test]
    fn recv_request_parses_request_and_reports_clean_close() {
        let stream = MockStream::with_reads(vec![
            Ok(
                b"POST /submit HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\n\r\nhello"
                    .to_vec(),
            ),
            Ok(Vec::new()),
        ]);
        let mut server = H1Server::new(stream.clone());

        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.method(), http::Method::POST);
        assert_eq!(request.uri().path(), "/submit");
        assert_eq!(request.body().as_slice(), b"hello");
        assert!(server.is_reusable());

        let no_request = server.recv_request().unwrap_result().unwrap();
        assert!(no_request.is_none());
        assert!(!server.is_reusable());
    }

    #[test]
    fn recv_request_preserves_a_pipelined_request_from_the_same_read() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /second HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream);

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");
        assert!(server.is_reusable());

        let second = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(second.uri().path(), "/second");
        assert!(!server.is_reusable());
    }

    #[test]
    fn request_count_reuse_cap_does_not_discard_buffered_request() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /buffered HTTP/1.1\r\nHost: example.test\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream);
        server.conn.max_requests = Some(1);

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");
        assert!(!server.is_reusable());

        let buffered = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(buffered.uri().path(), "/buffered");
    }

    #[test]
    fn http10_transfer_encoding_retires_the_pipeline_and_limits_error_framing() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST / HTTP/1.0\r\nConnection: keep-alive\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\nGET /later HTTP/1.0\r\n\r\n".to_vec()
        )]);
        let mut server = H1Server::new(stream.clone());
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::Parse(_))
        ));
        assert!(!server.is_reusable());
        assert!(server.recv_request().unwrap_result().is_err());
        let bad = http::Response::builder()
            .status(400)
            .header("transfer-encoding", "chunked")
            .body(Vec::new())
            .unwrap();
        assert!(server.send_error_response(bad).unwrap_result().is_err());
        assert!(stream.written_bytes().is_empty());
        let error = http::Response::builder()
            .status(400)
            .body(Vec::new())
            .unwrap();
        server.send_error_response(error).unwrap_result().unwrap();
        let wire = String::from_utf8(stream.written_bytes())
            .unwrap()
            .to_ascii_lowercase();
        assert!(wire.contains("connection: close\r\n"));
        assert!(!wire.contains("transfer-encoding"));
    }

    #[test]
    fn pipelined_responses_follow_each_requests_version_and_preserve_rejected_slots() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /a HTTP/1.0\r\nConnection: keep-alive\r\n\r\nGET /b HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec()
        )]);
        let mut server = H1Server::new(stream.clone());
        for path in ["/a", "/b"] {
            assert_eq!(
                server
                    .recv_request()
                    .unwrap_result()
                    .unwrap()
                    .unwrap()
                    .uri()
                    .path(),
                path
            );
        }
        let status = |code: u16| {
            http::Response::builder()
                .status(code)
                .body(Vec::new())
                .unwrap()
        };
        let chunked = || {
            http::Response::builder()
                .header("transfer-encoding", "chunked")
                .body(b"b".to_vec())
                .unwrap()
        };
        for response in [status(103), chunked(), status(600)] {
            assert!(server.send_response(response).unwrap_result().is_err());
            assert!(stream.written_bytes().is_empty());
        }
        server.send_response(status(599)).unwrap_result().unwrap();
        let first = String::from_utf8(stream.written_bytes())
            .unwrap()
            .to_ascii_lowercase();
        assert!(first.contains("connection: keep-alive\r\n"));
        assert!(first.contains("content-length: 0\r\n"));
        server.send_response(status(103)).unwrap_result().unwrap();
        server.send_response(chunked()).unwrap_result().unwrap();
        assert!(server.is_reusable());
        let wire = String::from_utf8(stream.written_bytes())
            .unwrap()
            .to_ascii_lowercase();
        assert!(wire.ends_with("1\r\nb\r\n0\r\n\r\n"));
        assert_eq!(wire.matches("transfer-encoding: chunked").count(), 1);
    }

    #[test]
    fn connection_close_request_ends_the_pipelined_receive_boundary() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\nGET /second HTTP/1.1\r\nHost: example.test\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");
        assert!(!server.is_reusable());
        assert!(server.recv_request().unwrap_result().unwrap().is_none());

        server
            .send_response(http::Response::new(b"first response".to_vec()))
            .unwrap_result()
            .unwrap();
        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written
            .to_ascii_lowercase()
            .contains("\r\nconnection: close\r\n"));
        assert!(written.ends_with("first response"));
    }

    #[test]
    fn recv_request_preserves_partial_pipelined_read_ahead() {
        let stream = MockStream::with_reads(vec![
            Ok(b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /sec".to_vec()),
            Ok(b"ond HTTP/1.1\r\nHost: example.test\r\nX-Split: yes\r\n\r\n".to_vec()),
        ]);
        let mut server = H1Server::new(stream);

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");

        let second = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(second.uri().path(), "/second");
        assert_eq!(second.headers()["x-split"], "yes");
        assert!(server.is_reusable());
    }

    #[test]
    fn tls_transport_eof_is_clean_only_between_requests() {
        for (wire, partial) in [
            (&b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"[..], false),
            (
                &b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nGET /next"[..],
                true,
            ),
        ] {
            let stream = MockStream::with_reads(vec![
                Ok(wire.to_vec()),
                Err(std::io::ErrorKind::UnexpectedEof.into()),
            ]);
            let mut server = H1Server::new(stream);
            server.recv_request().unwrap_result().unwrap().unwrap();
            let next = server.recv_request().unwrap_result();
            if partial {
                assert!(matches!(next, Err(HttpError::UnexpectedEof)));
            } else {
                assert!(next.unwrap().is_none());
            }
        }
    }

    #[test]
    fn partial_pipelined_read_ahead_followed_by_eof_is_an_error() {
        let stream = MockStream::with_reads(vec![
            Ok(b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /partial".to_vec()),
            Ok(Vec::new()),
        ]);
        let mut server = H1Server::new(stream.clone());

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");
        let error = server.recv_request().unwrap_result().unwrap_err();
        assert!(matches!(error, HttpError::UnexpectedEof));
        assert!(!server.is_reusable());

        let first_response = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(b"first".to_vec())
            .unwrap();
        server
            .send_response(first_response)
            .unwrap_result()
            .unwrap();
        let terminal = http::Response::builder()
            .status(http::StatusCode::BAD_REQUEST)
            .body(b"truncated".to_vec())
            .unwrap();
        server
            .send_error_response(terminal)
            .unwrap_result()
            .unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(written.contains("firstHTTP/1.1 400 Bad Request\r\n"));
        assert!(written.ends_with("truncated"));
    }

    #[test]
    fn premature_eof_after_head_request_line_allows_a_bodyless_error_response() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HEAD /truncated HTTP/1.1\r\nHost: example.test\r\n".to_vec()),
            Ok(Vec::new()),
        ]);
        let mut server = H1Server::new(stream.clone());

        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::UnexpectedEof)
        ));
        let response = http::Response::builder()
            .status(http::StatusCode::BAD_REQUEST)
            .body(b"bad request".to_vec())
            .unwrap();
        server
            .send_error_response(response)
            .unwrap_result()
            .unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(written.contains("Content-Length: 11\r\n"));
        assert!(written.ends_with("\r\n\r\n"));
        assert!(!written.ends_with("bad request"));
    }

    #[test]
    fn oversized_request_body_declaration_is_rejected_and_answerable_once() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: 9\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.set_max_raw_request_body_size(8);

        // The declaration alone is rejected: no payload bytes were offered.
        let error = server.recv_request().unwrap_result().unwrap_err();
        assert!(matches!(
            error,
            HttpError::RawRequestBodyTooLarge { limit: 8 }
        ));

        // The protocol-specific cleanup contract is preserved: the terminal
        // failure may be answered exactly once.
        let response = http::Response::builder()
            .status(http::StatusCode::PAYLOAD_TOO_LARGE)
            .body(b"too large".to_vec())
            .unwrap();
        server
            .send_error_response(response)
            .unwrap_result()
            .unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 413 Payload Too Large\r\n"));
        assert!(written.ends_with("too large"));
    }

    #[test]
    fn excessive_chunk_framing_allows_a_terminal_413() {
        let mut wire =
            b"POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        // Each one-byte chunk spends 1024 bytes on framing. The last
        // size line crosses the framing limit without exceeding the body cap.
        let chunk = format!("1;v={}\r\nx\r\n", "a".repeat(1016));
        for _ in 0..1024 {
            wire.extend_from_slice(chunk.as_bytes());
        }
        wire.extend_from_slice(b"0\r\n\r\n");
        let stream =
            MockStream::with_reads(wire.chunks(4096).map(|part| Ok(part.to_vec())).collect());
        let mut server = H1Server::new(stream.clone());
        server.set_max_raw_request_body_size(1024);
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::ChunkFramingTooLarge { .. })
        ));
        let response = http::Response::builder()
            .status(http::StatusCode::PAYLOAD_TOO_LARGE)
            .body(Vec::new())
            .unwrap();
        server
            .send_error_response(response)
            .unwrap_result()
            .unwrap();
        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 413 "));
        assert!(written
            .to_ascii_lowercase()
            .contains("connection: close\r\n"));
    }

    #[test]
    fn request_body_at_the_configured_ceiling_is_accepted() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: 8\r\n\r\nexactly8"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream);
        server.set_max_raw_request_body_size(8);

        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.body(), b"exactly8");
    }

    #[test]
    fn ignored_leading_crlf_preserves_the_keep_alive_clock() {
        let post = b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\n\r\nx";
        for split in 0..=2 {
            let mut first = post.to_vec();
            first.extend_from_slice(&b"\r\n"[..split]);
            let mut reads = vec![Ok(first)];
            for &byte in &b"\r\n"[split..] {
                reads.push(Ok(vec![byte]));
            }
            reads.push(Err(io::ErrorKind::TimedOut.into()));
            let stream = MockStream::with_reads(reads);
            let mut server = H1Server::new(stream.clone());
            server.set_header_timeout(Some(Duration::from_secs(10)));
            server.set_keep_alive_timeout(Some(Duration::from_secs(30)));
            let request = server.recv_request().unwrap_result().unwrap().unwrap();
            assert_eq!(request.body(), b"x");
            assert!(matches!(server.recv_request().unwrap_result(),
                Err(HttpError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
            stream.assert_phase_waits(&[(10, 1), (30, 3 - split)]);
            assert!(!server.is_reusable());
        }
    }

    #[test]
    fn ignored_line_keeps_initial_header_clock_and_real_input_ends_idle() {
        let stream = MockStream::with_reads(vec![
            Ok(b"\r\n".to_vec()),
            Ok(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".to_vec()),
            Ok(b"\r\nG".to_vec()),
            Ok(b"ET /next HTTP/1.1\r\nHost: a\r\n\r\n".to_vec()),
            Ok(b"\r".to_vec()),
            Ok(Vec::new()),
        ]);
        let mut server = H1Server::new(stream.clone());
        server.set_header_timeout(Some(Duration::from_secs(10)));
        server.set_keep_alive_timeout(Some(Duration::from_secs(30)));
        for uri in ["/", "/next"] {
            let request = server.recv_request().unwrap_result().unwrap().unwrap();
            assert_eq!(request.uri(), uri);
        }
        // A lone CR still needs its LF even though we await it on the idle clock.
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::UnexpectedEof)
        ));
        stream.assert_phase_waits(&[(10, 2), (30, 1), (10, 1), (30, 2)]);
    }

    #[test]
    fn ignored_leading_crlf_in_read_ahead_followed_by_eof_is_a_clean_close() {
        let stream = MockStream::with_reads(vec![
            Ok(b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\n\r\n".to_vec()),
            Ok(Vec::new()),
        ]);
        let mut server = H1Server::new(stream);

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");

        let no_request = server.recv_request().unwrap_result().unwrap();
        assert!(no_request.is_none());
        assert!(!server.is_reusable());
    }

    #[test]
    fn into_connection_disables_reuse_when_a_pipelined_request_is_buffered() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /buffered HTTP/1.1\r\nHost: example.test\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream);

        let first = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(first.uri().path(), "/first");

        let connection = server.into_connection();
        assert!(!connection.is_reusable());
    }

    #[test]
    fn into_connection_disables_reuse_while_a_response_is_pending() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /pending HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream);

        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.uri().path(), "/pending");

        let connection = server.into_connection();
        assert!(!connection.is_reusable());
    }

    #[test]
    fn recv_request_io_failure_disables_reuse() {
        let stream = MockStream::with_reads(vec![
            Ok(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".to_vec()),
            Err(io::ErrorKind::ConnectionReset.into()),
        ]);
        let mut server = H1Server::new(stream);
        server.recv_request().unwrap_result().unwrap().unwrap();
        let error = server.recv_request().unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Io(e) if e.kind() == io::ErrorKind::ConnectionReset));
        assert!(
            !server
                .pending_response_methods
                .front()
                .unwrap()
                .close_after_final
        );
        assert!(!server.is_reusable());
    }

    #[test]
    fn recv_request_rejects_ambiguous_framing_and_disables_reuse() {
        let stream = MockStream::with_reads(vec![Ok(
            b"POST /smuggle HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n0\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());

        let error = server.recv_request().unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(_)));
        assert!(!server.is_reusable());

        let response = http::Response::builder()
            .status(http::StatusCode::BAD_REQUEST)
            .body(b"bad request".to_vec())
            .unwrap();
        server
            .send_error_response(response)
            .unwrap_result()
            .unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(written.contains("connection: close\r\n"));
        assert!(written.ends_with("bad request"));
    }

    #[test]
    fn terminal_error_for_a_parsed_head_request_suppresses_response_content() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HEAD /broken HTTP/1.1\r\nHost: example.test\r\nMalformed\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());

        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::Parse(_))
        ));
        let response = http::Response::builder()
            .status(http::StatusCode::BAD_REQUEST)
            .body(b"bad request".to_vec())
            .unwrap();
        server
            .send_error_response(response)
            .unwrap_result()
            .unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(written.contains("Content-Length: 11\r\n"));
        assert!(written.ends_with("\r\n\r\n"));
        assert!(!written.ends_with("bad request"));
    }

    #[test]
    fn terminal_parse_error_waits_for_prior_pipelined_response() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nPOST /bad HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\nContent-Length: 1\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.uri(), "/first");
        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::Parse(_))
        ));

        let premature = http::Response::builder()
            .status(http::StatusCode::BAD_REQUEST)
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            server.send_error_response(premature).unwrap_result(),
            Err(HttpError::Parse(_))
        ));

        let first = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(b"first".to_vec())
            .unwrap();
        server.send_response(first).unwrap_result().unwrap();
        let terminal = http::Response::builder()
            .status(http::StatusCode::BAD_REQUEST)
            .body(b"bad".to_vec())
            .unwrap();
        server
            .send_error_response(terminal)
            .unwrap_result()
            .unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(written.contains("firstHTTP/1.1 400 Bad Request\r\n"));
        assert!(written.ends_with("bad"));
        assert!(!server.is_reusable());
    }

    #[test]
    fn send_response_writes_wire_response() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /create HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.recv_request().unwrap_result().unwrap().unwrap();
        let response = http::Response::builder()
            .status(201)
            .header("Content-Type", "text/plain")
            .body(b"created".to_vec())
            .unwrap();

        server.send_response(response).unwrap_result().unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 201 Created\r\n"));
        assert!(written.contains("content-type: text/plain\r\n"));
        assert!(written.contains("Content-Length: 7\r\n"));
        assert!(written.ends_with("created"));
        assert_eq!(stream.flush_count(), 1);
    }

    #[test]
    fn send_response_suppresses_content_for_the_corresponding_head_request() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HEAD /asset HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.method(), http::Method::HEAD);

        let informational = http::Response::builder()
            .status(http::StatusCode::EARLY_HINTS)
            .body(Vec::new())
            .unwrap();
        server.send_response(informational).unwrap_result().unwrap();

        let response = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(b"representation".to_vec())
            .unwrap();
        server.send_response(response).unwrap_result().unwrap();

        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.starts_with("HTTP/1.1 103 Early Hints\r\n"));
        assert!(written.contains("Content-Length: 14\r\n"));
        assert!(written.ends_with("\r\n\r\n"));
        assert!(!written.ends_with("representation"));
    }

    #[test]
    fn informational_connection_close_is_rejected_without_consuming_the_exchange() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.recv_request().unwrap_result().unwrap().unwrap();

        let informational = http::Response::builder()
            .status(http::StatusCode::EARLY_HINTS)
            .header(http::header::CONNECTION, "close")
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            server.send_response(informational).unwrap_result(),
            Err(HttpError::Parse(message)) if message.contains("informational")
        ));
        assert!(stream.written_bytes().is_empty());
        assert_eq!(server.pending_response_methods.len(), 1);
        assert!(server.is_reusable());

        let final_response = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(Vec::new())
            .unwrap();
        server
            .send_response(final_response)
            .unwrap_result()
            .unwrap();
        assert!(server.pending_response_methods.is_empty());
    }

    #[test]
    fn informational_response_count_is_bounded_without_consuming_the_exchange() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream);
        server.recv_request().unwrap_result().unwrap().unwrap();

        for _ in 0..crate::MAX_INFORMATIONAL_RESPONSES {
            let informational = http::Response::builder()
                .status(http::StatusCode::EARLY_HINTS)
                .body(Vec::new())
                .unwrap();
            server.send_response(informational).unwrap_result().unwrap();
        }
        let excessive = http::Response::builder()
            .status(http::StatusCode::EARLY_HINTS)
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            server.send_response(excessive).unwrap_result(),
            Err(HttpError::Parse(message)) if message.contains("informational responses")
        ));
        assert_eq!(server.pending_response_methods.len(), 1);
        assert!(server.is_reusable());

        let final_response = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(Vec::new())
            .unwrap();
        server
            .send_response(final_response)
            .unwrap_result()
            .unwrap();
        assert!(server.pending_response_methods.is_empty());
        assert_eq!(server.pending_informational_responses, 0);
    }

    #[test]
    fn connection_close_response_discards_buffered_pipelined_requests() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /second HTTP/1.1\r\nHost: example.test\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream);
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.uri(), "/first");
        assert!(!server.read_ahead.is_empty());

        let response = http::Response::builder()
            .status(http::StatusCode::OK)
            .header(http::header::CONNECTION, "keep-alive, close")
            .body(Vec::new())
            .unwrap();
        server.send_response(response).unwrap_result().unwrap();

        assert!(!server.is_reusable());
        assert!(server.read_ahead.is_empty());
        let error = server.recv_request().unwrap_result().unwrap_err();
        assert!(
            matches!(error, HttpError::Parse(message) if message.contains("terminal exchange"))
        );
    }

    #[test]
    fn connection_close_response_abandons_already_accepted_pipelined_requests() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /second HTTP/1.1\r\nHost: example.test\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        assert_eq!(
            server
                .recv_request()
                .unwrap_result()
                .unwrap()
                .unwrap()
                .uri(),
            "/first"
        );
        assert_eq!(
            server
                .recv_request()
                .unwrap_result()
                .unwrap()
                .unwrap()
                .uri(),
            "/second"
        );
        assert_eq!(server.pending_response_methods.len(), 2);

        let closing = http::Response::builder()
            .status(http::StatusCode::OK)
            .header(http::header::CONNECTION, "close")
            .body(b"first".to_vec())
            .unwrap();
        server.send_response(closing).unwrap_result().unwrap();

        let forbidden = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(b"second".to_vec())
            .unwrap();
        assert!(matches!(
            server.send_response(forbidden).unwrap_result(),
            Err(HttpError::Parse(message)) if message.contains("terminal exchange")
        ));
        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert!(written.ends_with("first"));
        assert!(!written.contains("second"));
        assert!(!server.is_reusable());
        assert!(server.pending_response_methods.is_empty());
    }

    #[test]
    fn successful_connect_requires_a_streaming_tunnel_api() {
        let stream = MockStream::with_reads(vec![Ok(
            b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.method(), http::Method::CONNECT);

        let success = http::Response::builder()
            .status(http::StatusCode::OK)
            .body(b"must not be written".to_vec())
            .unwrap();
        assert!(matches!(
            server.send_response(success).unwrap_result(),
            Err(HttpError::Parse(message)) if message.contains("streaming tunnel API")
        ));
        assert!(stream.written_bytes().is_empty());

        let refused = http::Response::builder()
            .status(http::StatusCode::BAD_GATEWAY)
            .body(b"refused".to_vec())
            .unwrap();
        server.send_response(refused).unwrap_result().unwrap();
        assert!(String::from_utf8(stream.written_bytes())
            .unwrap()
            .ends_with("refused"));
    }

    #[test]
    fn unanswered_request_tracking_is_bounded_before_more_bytes_are_read() {
        let stream = MockStream::with_reads(vec![Ok(
            b"GET /blocked HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream);
        server.pending_response_methods.extend(std::iter::repeat_n(
            PendingResponse::new(http::Method::GET, http::Version::HTTP_11, false),
            crate::MAX_TRACKED_REQUEST_METHODS,
        ));

        assert!(matches!(
            server.recv_request().unwrap_result(),
            Err(HttpError::TooManyPendingResponses { limit })
                if limit == crate::MAX_TRACKED_REQUEST_METHODS
        ));
        server.pending_response_methods.pop_front();
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.uri(), "/blocked");
    }

    #[test]
    fn send_response_io_failure_disables_reuse() {
        let stream = MockStream::with_write_failure();
        let mut server = H1Server::new(stream);
        server
            .pending_response_methods
            .push_back(PendingResponse::new(
                http::Method::GET,
                http::Version::HTTP_11,
                false,
            ));
        let response = http::Response::builder()
            .status(200)
            .body(Vec::new())
            .unwrap();

        let error = server.send_response(response).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Io(_)));
        assert!(!server.is_reusable());
        assert!(server.pending_response_methods.is_empty());

        let retry = http::Response::builder()
            .status(200)
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            server.send_response(retry).unwrap_result(),
            Err(HttpError::Parse(_))
        ));
    }

    #[test]
    fn send_response_requires_a_pending_request() {
        let stream = MockStream::default();
        let mut server = H1Server::new(stream.clone());
        let response = http::Response::builder()
            .status(200)
            .body(Vec::new())
            .unwrap();

        let error = server.send_response(response).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(_)));
        assert!(stream.written_bytes().is_empty());
    }

    #[test]
    fn flush_failure_consumes_the_exchange_and_disables_retries() {
        let stream = MockStream::with_flush_failure(vec![Ok(
            b"HEAD /asset HTTP/1.1\r\nHost: example.test\r\n\r\n".to_vec(),
        )]);
        let mut server = H1Server::new(stream);
        server.recv_request().unwrap_result().unwrap().unwrap();
        let response = http::Response::builder()
            .status(200)
            .body(b"representation".to_vec())
            .unwrap();

        let error = server.send_response(response).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Io(_)));
        assert!(server.pending_response_methods.is_empty());
        assert!(!server.is_reusable());
    }

    #[test]
    fn abandoning_a_response_disables_later_pipelined_responses() {
        let stream = MockStream::with_reads(vec![Ok(
            b"HEAD /first HTTP/1.1\r\nHost: example.test\r\n\r\nGET /second HTTP/1.1\r\nHost: example.test\r\n\r\n"
                .to_vec(),
        )]);
        let mut server = H1Server::new(stream.clone());
        server.recv_request().unwrap_result().unwrap().unwrap();
        server.recv_request().unwrap_result().unwrap().unwrap();

        server.abandon_response().unwrap();
        let response = http::Response::builder()
            .status(200)
            .body(Vec::new())
            .unwrap();
        let error = server.send_response(response).unwrap_result().unwrap_err();

        assert!(matches!(error, HttpError::Parse(_)));
        assert!(stream.written_bytes().is_empty());
        assert!(!server.is_reusable());
    }
}
