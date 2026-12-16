//! HTTP/3 client (RFC 9114).
//!
//! [`H3Client`] establishes an HTTP/3 connection to a remote server and offers
//! both a convenience `send()` API and split request/response methods so
//! callers can pipeline multiple streams. [`H3Client::open_exchange`] exposes
//! incremental headers and DATA for an individual stream. [`H3Client::multiplex`]
//! shares the connection across independent handles. Request, response, and push headers
//! reject HTTP/3-forbidden connection-specific fields. Regular responses use
//! independent configurable raw-body, retained-framing, and content-decoded
//! ceilings. [`H3Client::recv_push`] exposes the raw push under its fixed
//! wire-size bound. [`H3Client::recv_push_decoded`] also applies the client's
//! content-decoding policy. Both APIs preserve coded 206 byte ranges.
//! Buffered Range requests default to Accept-Encoding: identity. Streaming
//! exchanges use the caller's fields.
//! Request-failure
//! cleanup preserves both causes through `HttpError::Cleanup`, while a peer
//! reset of the response stream is reported as `HttpError::H3PeerStreamReset`
//! with the peer's application error code intact.

use super::H3HeaderFields;

use std::net::SocketAddr;

use starfish_quic::{QuicClient, QuicClientConfig};

use super::connection::{ExchangeCleanup, H3Connection, H3Push};
use super::{
    force_h3_alpn, h3_message_error, request_pseudo_headers, validate_request_body_semantics,
    validate_request_header, validate_request_headers, validate_response_body_semantics,
    validate_response_headers, LOCAL_MAX_PUSH_ID,
};
use crate::content_coding;
use crate::error::HttpError;
use crate::DEFAULT_MAX_DECODED_BODY_SIZE;

type H3RequestParts<'a> = (H3HeaderFields, Option<&'a [u8]>);

/// A pushed HTTP/3 response processed with the client's content-decoding policy.
#[derive(Debug)]
pub struct H3DecodedPush {
    /// Push ID shared with the corresponding PUSH_PROMISE.
    pub push_id: u64,
    /// Promised request fields, including the HTTP/3 pseudo-headers.
    pub request_headers: H3HeaderFields,
    /// Final response with status, headers and decoded representation.
    /// A 206 keeps the original content coding and byte range offsets.
    pub response: http::Response<Vec<u8>>,
}

pub use super::H3Priority;

/// HTTP/3 client.
pub struct H3Client {
    conn: H3Connection,
    max_decoded_body_size: usize,
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    forced_priority_update_error: Option<HttpError>,
}

impl H3Client {
    /// Connect to a remote HTTP/3 server.
    /// The local QUIC windows must hold the startup frames (at least 15
    /// bytes per stream and 17 bytes total). Smaller windows return
    /// [`HttpError::LocalPolicy`] before opening a socket.
    pub async fn connect(
        addr: SocketAddr,
        server_name: &str,
        mut config: QuicClientConfig,
    ) -> Result<Self, HttpError> {
        super::check_bootstrap_windows(config.initial_max_data, config.initial_max_stream_data)?;
        force_h3_alpn(&mut config.tls_config.alpn_protocols);
        let quic = QuicClient::connect(addr, server_name, config)
            .await
            .map_err(HttpError::Quic)?;

        let mut conn = H3Connection::new(quic);
        conn.open_control_stream().await?;
        conn.send_max_push_id(LOCAL_MAX_PUSH_ID).await?;

        Ok(Self {
            conn,
            max_decoded_body_size: DEFAULT_MAX_DECODED_BODY_SIZE,
            #[cfg(all(
                test,
                feature = "lifecycle-test-support",
                starfish_quic_unstable_test_hooks
            ))]
            forced_priority_update_error: None,
        })
    }

    /// Set the maximum response-body size after content decoding.
    ///
    /// The default is [`DEFAULT_MAX_DECODED_BODY_SIZE`]. This sets only the
    /// final decoded representation ceiling for regular responses and
    /// [`Self::recv_push_decoded`]. The crate-level content-decoding policy
    /// documents the separate cumulative-work and decoder-window bounds.
    /// Identity bodies and `206 Partial Content` bypass the decoded ceiling
    /// and keep their original bytes. [`H3Push`] bodies always remain raw.
    pub fn set_max_decoded_body_size(&mut self, max: usize) {
        self.max_decoded_body_size = max;
    }

    /// Set the maximum response DATA bytes buffered before content decoding.
    ///
    /// The default is [`crate::DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE`]. This
    /// independent wire-size ceiling applies to identity and encoded regular
    /// buffered responses. An explicit setting also caps cumulative inbound DATA on
    /// future streaming exchanges, including tunnels. Pushed [`H3Push`] bodies retain their separate bound.
    pub fn set_max_raw_response_body_size(&mut self, max: usize) {
        self.conn.set_client_max_raw_response_body_size(max);
    }

    /// Set the maximum retained framing cost for a regular response stream.
    ///
    /// The default is [`crate::MAX_H3_RESPONSE_FRAMING_SIZE`]. This independent
    /// budget covers frame headers, non-DATA payloads, and retained frame
    /// metadata. Raise it explicitly when accepting highly fragmented responses
    /// or after substantially raising the raw DATA-body ceiling. On a streaming
    /// exchange this limits each retained HEADERS or PUSH_PROMISE block including its wire header.
    pub fn set_max_response_framing_size(&mut self, max: usize) {
        self.conn.set_client_max_response_framing_size(max);
    }

    /// Send request headers/body on a new stream and return the stream ID.
    ///
    /// While waiting for upload credit the client processes pushes and reads
    /// ahead on earlier and current responses under the shared 8 MiB allowance.
    /// If the peer stops the upload early, the ID still lets you collect the
    /// response or its reset through [`Self::recv_response`].
    /// Cancellation or timeout during upload resets both halves and discards
    /// any prefetched response, even during the drain after FIN acceptance.
    /// Once the upload has drained, cancelling a pending
    /// priority update stops the response and leaves the upload intact.
    /// Cancelling a partially written priority update abandons the connection.
    ///
    /// If request transmission or its priority update fails while cleanup is
    /// temporarily refused, [`HttpError::request_cleanup_stream_id`] exposes
    /// the retained stream for [`Self::abandon_response`].
    pub async fn send_request(
        &mut self,
        request: http::Request<Vec<u8>>,
    ) -> Result<u64, HttpError> {
        let priority = request.extensions().get::<H3Priority>().copied();
        let (header_storage, body) = request_into_h3_parts(&request)?;
        let stream_id = self.conn.send_request_fields(&header_storage, body).await?;
        if let Some(priority) = priority {
            let priority_value = priority.as_header_value();
            #[cfg(all(
                test,
                feature = "lifecycle-test-support",
                starfish_quic_unstable_test_hooks
            ))]
            if let Some(error) = self.forced_priority_update_error.take() {
                return Err(self.conn.finish_failed_outbound_request(stream_id, error));
            }
            if let Err(error) = self
                .conn
                .with_buffered_cleanup(
                    stream_id,
                    ExchangeCleanup::StopResponse(super::error::H3_REQUEST_CANCELLED),
                    async |conn| {
                        conn.send_priority_update(stream_id, priority_value.as_bytes())
                            .await
                    },
                )
                .await
            {
                return Err(self.conn.finish_failed_outbound_request(stream_id, error));
            }
        }
        Ok(stream_id)
    }

    /// Borrow this connection for multiple independent streaming requests.
    /// Receive or abandon outstanding buffered responses before opening
    /// streams. Otherwise the driver's `open` returns [`HttpError::LocalPolicy`].
    /// See [`super::exchange::H3Driver`] for the cooperative dispatch loop.
    pub fn multiplex(&mut self) -> super::exchange::H3Driver<'_> {
        super::exchange::H3Driver::client(&mut self.conn)
    }

    /// Open a raw streaming HTTP/3 exchange using byte-preserving pseudo-fields and headers.
    /// Supply `accept-encoding` explicitly to select a coding for a range.
    /// This method does not add the buffered client's default.
    /// Outstanding buffered replies must first be received or abandoned.
    /// Until then, this returns [`HttpError::LocalPolicy`] without opening a stream.
    /// The exchange borrows this connection until dropped. A live CONNECT
    /// tunnel therefore prevents opening or servicing sibling requests here.
    /// Use [`Self::multiplex`] to keep other requests active alongside a tunnel.
    pub async fn open_exchange(
        &mut self,
        headers: &H3HeaderFields,
    ) -> Result<super::exchange::H3Exchange<'_>, HttpError> {
        self.conn.open_exchange(headers).await
    }

    /// Read the response for a previously-sent request stream.
    /// Range requests use `Accept-Encoding: identity` unless the caller supplies
    /// the header. A 206 retains its coding so range offsets remain valid.
    /// Other buffered responses, including complete replies, share up to 8 MiB
    /// of prefetch space. When full, read-ahead pauses and the selected read
    /// times out after 30 seconds without progress. Receive every outstanding
    /// response or use [`Self::abandon_response`] to release its prefix.
    /// Dropping a pending response read abandons that response. The client
    /// preserves the request FIN and retries any refused stop on later drives.
    pub async fn recv_response(
        &mut self,
        stream_id: u64,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        let request_method = self
            .conn
            .request_method(stream_id)
            .map(str::as_bytes)
            .map(http::Method::from_bytes)
            .transpose()
            .map_err(|_| h3_message_error("retained request method is invalid"))?
            .ok_or_else(|| {
                h3_message_error(format!(
                    "unknown, completed, or abandoned request stream {stream_id}"
                ))
            })?;
        let result = self.conn.read_response(stream_id).await;
        let (resp_headers, resp_body) = result?;
        response_from_h3_parts(
            resp_headers,
            resp_body,
            Some(&request_method),
            self.max_decoded_body_size,
        )
        .await
    }

    /// Send an HTTP/3 request and receive the response.
    ///
    /// If a response read fails and QUIC temporarily refuses its reset, the
    /// connection retries the reset on later drives without a caller-owned ID.
    pub async fn send(
        &mut self,
        request: http::Request<Vec<u8>>,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        let stream_id = self.send_request(request).await?;
        self.recv_response(stream_id).await
    }

    /// Receive the next completed pushed response without content decoding.
    ///
    /// [`H3Push::body`] contains the raw response payload. The decoded-body
    /// ceiling does not apply because this method performs no expansion.
    /// Read the response carrying PUSH_PROMISE first. While waiting for the
    /// push, other buffered responses share the normal read-ahead allowance.
    /// A timeout at capacity leaves those responses available for collection.
    pub async fn recv_push(&mut self) -> Result<H3Push, HttpError> {
        self.conn.wait_for_push().await
    }

    /// Receive the next completed push and decode it like [`Self::recv_response`].
    /// A 206 push retains its original content coding and range bytes.
    ///
    /// This consumes one push from the same queue as [`Self::recv_push`].
    /// A content-decoding error consumes that push. Subsequent pushes remain
    /// available. HEAD responses preserve their representation headers.
    pub async fn recv_push_decoded(&mut self) -> Result<H3DecodedPush, HttpError> {
        let push = self.recv_push().await?;
        // Only validated GET and HEAD promises can enter the ready queue.
        let method = if push
            .request_headers
            .iter()
            .any(|(name, value)| name == ":method" && value == "HEAD")
        {
            http::Method::HEAD
        } else {
            http::Method::GET
        };
        let response = response_from_h3_parts(
            push.response_headers,
            push.body,
            Some(&method),
            self.max_decoded_body_size,
        )
        .await?;
        Ok(H3DecodedPush {
            push_id: push.push_id,
            request_headers: push.request_headers,
            response,
        })
    }

    /// Cancel a server push that has already been observed by promise or stream.
    pub async fn cancel_push(&mut self, push_id: u64) -> Result<(), HttpError> {
        self.conn.cancel_push(push_id).await
    }

    /// Cancel a split-API response and release its bounded method metadata.
    ///
    /// The next poll or request flush transmits the queued `H3_REQUEST_CANCELLED`.
    /// If QUIC temporarily refuses cancellation of an outstanding response,
    /// this returns the refusal, discards the prefix and queues a retry.
    /// The response can no longer be read.
    pub fn abandon_response(&mut self, stream_id: u64) -> Result<bool, HttpError> {
        self.conn.abandon_request(stream_id)
    }

    /// Drive the underlying QUIC/H3 connection.
    pub async fn poll(&mut self) -> Result<(), HttpError> {
        self.conn.poll().await
    }

    /// Get a mutable reference to the underlying H3 connection.
    pub fn connection_mut(&mut self) -> &mut H3Connection {
        &mut self.conn
    }
}

fn request_into_h3_parts(
    request: &http::Request<Vec<u8>>,
) -> Result<H3RequestParts<'_>, HttpError> {
    let mut headers = request_pseudo_headers(request.method(), request.uri())?;

    let mut has_priority = false;
    for (name, value) in request.headers() {
        let v = value.as_bytes();
        validate_request_header(name.as_str(), v)?;
        if name.as_str().eq_ignore_ascii_case("priority") {
            has_priority = true;
        }
        headers.push((name.as_str().to_string(), bytes::Bytes::copy_from_slice(v)));
    }

    if let Some(encoding) = content_coding::implicit_accept_encoding(request.headers()) {
        headers.push((
            http::header::ACCEPT_ENCODING.as_str().to_string(),
            encoding.into(),
        ));
    }
    if !has_priority {
        if let Some(priority) = request.extensions().get::<H3Priority>() {
            headers.push(("priority".to_string(), priority.as_header_value().into()));
        }
    }

    validate_request_headers(&headers)?;
    validate_request_body_semantics(&headers, request.body().len())?;

    let body = if request.body().is_empty() {
        None
    } else {
        Some(request.body().as_slice())
    };

    Ok((headers, body))
}

async fn response_from_h3_parts(
    resp_headers: H3HeaderFields,
    resp_body: Vec<u8>,
    request_method: Option<&http::Method>,
    max_decoded_body_size: usize,
) -> Result<http::Response<Vec<u8>>, HttpError> {
    let status = validate_response_headers(&resp_headers)?;
    validate_response_body_semantics(
        &resp_headers,
        status,
        request_method.map(http::Method::as_str),
        resp_body.len(),
    )?;

    let mut builder = http::Response::builder()
        .version(http::Version::HTTP_3)
        .status(status);
    for (name, value) in &resp_headers {
        if !name.starts_with(':') {
            builder = builder.header(name.as_str(), value.as_ref());
        }
    }

    let mut response = builder
        .body(resp_body)
        .map_err(|e| HttpError::Parse(format!("build response: {e}")))?;
    content_coding::decode_response_body_for_request(
        &mut response,
        request_method,
        max_decoded_body_size,
    )
    .await?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::H3HeaderFields;
    use super::{force_h3_alpn, request_into_h3_parts, H3Priority};
    use crate::error::HttpError;
    use crate::h3::error;
    use crate::h3::select_terminal_cleanup_error;
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use crate::h3::test_support::{
        accept_endpoint_before, connect_quic_before, drive_endpoint_connection_before,
        make_configs, test_phase_timeout, CompletionFlagOnDrop, SignalEventOnDrop,
    };
    use crate::DEFAULT_MAX_DECODED_BODY_SIZE;
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use starfish_quic::QuicEndpoint;
    use starfish_quic::{QuicError, TransportErrorCode};
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use starfish_reactor::reactor::Reactor;
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use std::cell::{Cell, RefCell};
    use std::io::Write;
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use std::rc::Rc;
    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    use std::time::Instant;

    /// Drive the async production helper to completion on a dedicated reactor
    /// so the existing synchronous assertions keep exercising it unchanged.
    fn response_from_h3_parts(
        resp_headers: H3HeaderFields,
        resp_body: Vec<u8>,
        request_method: Option<&http::Method>,
        max_decoded_body_size: usize,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension as _;

        let request_method = request_method.cloned();
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            super::response_from_h3_parts(
                resp_headers,
                resp_body,
                request_method.as_ref(),
                max_decoded_body_size,
            )
            .await
        });
        reactor.run();
        task.unwrap_result()
    }

    #[cfg(all(
        test,
        feature = "lifecycle-test-support",
        starfish_quic_unstable_test_hooks
    ))]
    #[test]
    fn retained_request_cleanup_is_recoverable_through_h3_client() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let server_addr = Rc::new(RefCell::new(None));
        let server_addr_writer = Rc::clone(&server_addr);
        let server_ready = reactor.create_event();
        let client_ready = server_ready.clone();
        let client_finished = Rc::new(Cell::new(false));
        let server_client_finished = Rc::clone(&client_finished);

        let server = reactor.spawn_with_result(async move {
            let ready_guard = SignalEventOnDrop::new(server_ready);
            let mut endpoint = QuicEndpoint::bind("127.0.0.1:0".parse().unwrap(), server_config)
                .await
                .map_err(|error| error.to_string())?;
            *server_addr_writer.borrow_mut() =
                Some(endpoint.local_addr().map_err(|error| error.to_string())?);
            ready_guard.signal();
            let handle = accept_endpoint_before(
                &mut endpoint,
                Instant::now() + test_phase_timeout(),
                "server waiting for the H3Client cleanup-recovery handshake",
            )
            .await?;
            let teardown_deadline = Instant::now() + test_phase_timeout();
            while !server_client_finished.get() {
                drive_endpoint_connection_before(
                    &mut endpoint,
                    handle,
                    teardown_deadline,
                    "server driving H3Client cleanup recovery",
                )
                .await?;
            }
            Ok::<(), String>(())
        });

        let client = reactor.spawn_with_result(async move {
            let transport_finished = Rc::clone(&client_finished);
            let _setup_done_guard = CompletionFlagOnDrop::new(client_finished);
            let result = async {
                client_ready.cooperative_wait().await;
                let addr = server_addr
                    .borrow()
                    .as_ref()
                    .copied()
                    .ok_or_else(|| "server failed before publishing its address".to_string())?;
                let quic = connect_quic_before(
                    addr,
                    client_config,
                    Instant::now() + test_phase_timeout(),
                    "client waiting for the H3Client cleanup-recovery handshake",
                )
                .await?;
                let mut conn = super::super::connection::H3Connection::new(quic);
                conn.open_control_stream()
                    .await
                    .map_err(|error| error.to_string())?;
                conn.send_max_push_id(super::super::LOCAL_MAX_PUSH_ID)
                    .await
                    .map_err(|error| error.to_string())?;
                conn.preload_cancelled_receive_capacity_for_test(0);
                let mut client = super::H3Client {
                    conn,
                    max_decoded_body_size: DEFAULT_MAX_DECODED_BODY_SIZE,
                    forced_priority_update_error: Some(HttpError::Parse(
                        "injected priority update failure".to_string(),
                    )),
                };
                // Drop this guard before the established transport, including
                // on assertion failure, so the peer stops driving first.
                let _transport_done_guard = CompletionFlagOnDrop::new(transport_finished);
                let mut request = http::Request::builder()
                    .method(http::Method::GET)
                    .uri("https://localhost/cleanup-recovery")
                    .body(Vec::new())
                    .unwrap();
                request.extensions_mut().insert(H3Priority::new(2, true));

                let error = client
                    .send_request(request)
                    .await
                    .expect_err("injected priority failure must retain cleanup identity");
                let stream_id = error.request_cleanup_stream_id().ok_or_else(|| {
                    format!("H3Client hid the retained request stream: {error:?}")
                })?;
                if !matches!(
                    error.cleanup_cause(),
                    Some(HttpError::Quic(
                        QuicError::CancelledReceiveCapacityExhausted { .. }
                    ))
                ) {
                    return Err(format!("unexpected retained cleanup error: {error:?}"));
                }

                client
                    .conn
                    .preload_cancelled_receive_capacity_for_test(usize::MAX);
                if !client
                    .abandon_response(stream_id)
                    .map_err(|error| error.to_string())?
                {
                    return Err("H3Client did not retry the retained request cleanup".to_string());
                }
                Ok::<(), String>(())
            }
            .await;
            result
        });

        reactor.run();
        client.unwrap_result().unwrap();
        server.unwrap_result().unwrap();
    }

    #[test]
    fn force_h3_alpn_overrides_existing_protocols() {
        let mut protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        force_h3_alpn(&mut protocols);
        assert_eq!(protocols, vec![b"h3".to_vec()]);
    }

    #[test]
    fn priority_update_failure_prefers_a_terminal_cleanup_error() {
        let priority_error = HttpError::Parse("priority update failed".to_string());
        let cleanup_error = HttpError::Quic(QuicError::ConnectionClosed {
            error_code: TransportErrorCode::InternalError,
            reason: "request cleanup violated a receive invariant".to_string(),
        });

        let selected = select_terminal_cleanup_error(priority_error, Some(cleanup_error));
        assert!(matches!(
            &selected,
            HttpError::Cleanup { cleanup, primary }
                if matches!(cleanup.as_ref(),
                    HttpError::Quic(QuicError::ConnectionClosed {
                        error_code: TransportErrorCode::InternalError,
                        reason,
                    }) if reason == "request cleanup violated a receive invariant")
                    && matches!(primary.as_ref(), HttpError::Parse(message)
                        if message == "priority update failed")
        ));
        let selected_diagnostic = selected.to_string();
        assert!(selected_diagnostic.contains("request cleanup violated a receive invariant"));
        assert!(selected_diagnostic
            .contains("primary operation error: parse error: priority update failed"));

        let primary = select_terminal_cleanup_error(
            HttpError::Parse("priority update failed".to_string()),
            None,
        );
        assert!(matches!(
            primary,
            HttpError::Parse(message) if message == "priority update failed"
        ));

        let defensive_cleanup = select_terminal_cleanup_error(
            HttpError::Parse("priority update failed".to_string()),
            Some(HttpError::H3Stream {
                code: error::H3_REQUEST_CANCELLED,
                message: "unexpected cleanup failure".to_string(),
            }),
        );
        assert!(matches!(
            &defensive_cleanup,
            HttpError::Cleanup { cleanup, primary }
                if matches!(cleanup.as_ref(), HttpError::H3Stream { code, message }
                    if *code == error::H3_REQUEST_CANCELLED && message == "unexpected cleanup failure")
                    && matches!(primary.as_ref(), HttpError::Parse(message) if message == "priority update failed")
        ));
        assert_eq!(
            defensive_cleanup.h3_stream_reset(),
            Some(error::H3_REQUEST_CANCELLED)
        );
        let diagnostic = defensive_cleanup.to_string();
        assert!(diagnostic.contains("unexpected cleanup failure"));
        assert!(diagnostic.contains("primary operation error: parse error: priority update failed"));
    }

    #[test]
    fn response_from_h3_parts_rejects_non_numeric_status() {
        let err = response_from_h3_parts(
            vec![(":status".into(), "wat".into())],
            Vec::new(),
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();

        assert!(
            matches!(err, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("invalid :status"))
        );
    }

    #[test]
    fn response_from_h3_parts_rejects_invalid_status_code() {
        for status in ["600", "101"] {
            let err = response_from_h3_parts(
                vec![(":status".into(), status.into())],
                Vec::new(),
                None,
                DEFAULT_MAX_DECODED_BODY_SIZE,
            )
            .unwrap_err();

            assert!(matches!(
                err,
                HttpError::H3Stream {
                    code: error::H3_MESSAGE_ERROR,
                    message
                } if message.contains("H3_MESSAGE_ERROR")
            ));
        }
    }

    #[test]
    fn response_from_h3_parts_rejects_invalid_header_name() {
        let err = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("bad header".into(), "value".into()),
            ],
            Vec::new(),
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();

        assert!(
            matches!(err, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
        );
    }

    #[test]
    fn response_from_h3_parts_rejects_missing_status() {
        let err = response_from_h3_parts(
            vec![("content-type".into(), "text/plain".into())],
            Vec::new(),
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();

        assert!(
            matches!(err, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
        );
    }

    #[test]
    fn response_from_h3_parts_rejects_duplicate_status() {
        let err = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                (":status".into(), "204".into()),
            ],
            Vec::new(),
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();

        assert!(
            matches!(err, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
        );
    }

    #[test]
    fn response_from_h3_parts_enforces_content_length_against_data() {
        let mismatched = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("content-length".into(), "4".into()),
            ],
            b"abc".to_vec(),
            Some(&http::Method::GET),
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();
        assert!(
            matches!(mismatched, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("does not match"))
        );

        let head = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("content-length".into(), "99".into()),
            ],
            Vec::new(),
            Some(&http::Method::HEAD),
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap();
        assert_eq!(head.headers()[http::header::CONTENT_LENGTH], "99");
    }

    #[test]
    fn response_from_h3_parts_rejects_unexpected_pseudo_header() {
        let err = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                (":path".into(), "/".into()),
            ],
            Vec::new(),
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();

        assert!(
            matches!(err, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
        );
    }

    #[test]
    fn request_into_h3_parts_adds_accept_encoding_and_priority() {
        let mut request = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://example.com/")
            .body(Vec::new())
            .unwrap();
        request.extensions_mut().insert(H3Priority::new(2, true));

        let (headers, _) = request_into_h3_parts(&request).unwrap();

        assert!(headers
            .iter()
            .any(|(name, value)| name == "accept-encoding" && value == "gzip, br, zstd"));
        assert!(headers
            .iter()
            .any(|(name, value)| name == "priority" && value == "u=2, i"));
    }

    #[test]
    fn range_requests_only_default_to_identity_when_encoding_is_absent() {
        for override_value in [None, Some("br"), Some("")] {
            let mut request =
                http::Request::get("https://example.com/file").header("range", "bytes=2-");
            if let Some(value) = override_value {
                request = request.header("accept-encoding", value);
            }
            let request = request.body(Vec::new()).unwrap();
            let (headers, _) = request_into_h3_parts(&request).unwrap();
            let encodings: Vec<_> = headers
                .iter()
                .filter(|(name, _)| name == "accept-encoding")
                .map(|(_, value)| value.as_ref())
                .collect();
            assert_eq!(encodings, [override_value.unwrap_or("identity").as_bytes()]);
        }
    }

    #[test]
    fn request_into_h3_parts_rejects_mismatched_content_length() {
        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri("https://example.test/upload")
            .header(http::header::CONTENT_LENGTH, "4")
            .body(b"abc".to_vec())
            .unwrap();

        assert!(matches!(
            request_into_h3_parts(&request),
            Err(HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message }) if message.contains("does not match")
        ));
    }

    #[test]
    fn request_into_h3_parts_uses_connect_pseudo_header_shape() {
        let request = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri("example.com:443")
            .body(Vec::new())
            .unwrap();

        let (headers, _) = request_into_h3_parts(&request).unwrap();
        assert!(headers
            .iter()
            .any(|(name, value)| name == ":method" && value == "CONNECT"));
        assert!(headers
            .iter()
            .any(|(name, value)| name == ":authority" && value == "example.com:443"));
        assert!(!headers.iter().any(|(name, _)| name == ":scheme"));
        assert!(!headers.iter().any(|(name, _)| name == ":path"));
    }

    #[test]
    fn h3_rejects_connection_specific_fields_and_invalid_te() {
        for name in [
            "connection",
            "proxy-connection",
            "keep-alive",
            "transfer-encoding",
            "upgrade",
        ] {
            let error = response_from_h3_parts(
                vec![
                    (":status".into(), "200".into()),
                    (name.into(), "value".into()),
                ],
                Vec::new(),
                None,
                DEFAULT_MAX_DECODED_BODY_SIZE,
            )
            .unwrap_err();
            assert!(
                matches!(error, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
            );

            let request = http::Request::builder()
                .uri("https://example.com/")
                .header(name, "value")
                .body(Vec::new())
                .unwrap();
            let error = request_into_h3_parts(&request).unwrap_err();
            assert!(
                matches!(error, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
            );
        }

        let invalid_te = http::Request::builder()
            .uri("https://example.com/")
            .header("te", "gzip")
            .body(Vec::new())
            .unwrap();
        assert!(request_into_h3_parts(&invalid_te).is_err());

        let valid_te = http::Request::builder()
            .uri("https://example.com/")
            .header("te", "trailers")
            .body(Vec::new())
            .unwrap();
        assert!(request_into_h3_parts(&valid_te).is_ok());
    }

    #[test]
    fn h3_response_rejects_te_even_without_content_encoding() {
        let error = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("te".into(), "trailers".into()),
            ],
            Vec::new(),
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_err();

        assert!(
            matches!(error, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
        );
    }

    #[test]
    fn response_from_h3_parts_preserves_coded_partial_content() {
        // Both buffered replies and decoded pushes use this conversion.
        let response = response_from_h3_parts(
            vec![
                (":status".into(), "206".into()),
                ("content-encoding".into(), "gzip".into()),
                ("content-range".into(), "bytes 4-6/24".into()),
            ],
            vec![1, 2, 3],
            Some(&http::Method::GET),
            0,
        )
        .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        assert_eq!(response.headers()["content-range"], "bytes 4-6/24");
        assert_eq!(response.body(), &[1, 2, 3]);
    }

    #[test]
    fn response_from_h3_parts_decodes_gzip_body() {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"h3-compressed").unwrap();
        let compressed = encoder.finish().unwrap();

        let response = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("content-encoding".into(), "gzip".into()),
            ],
            compressed,
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap();

        assert_eq!(response.version(), http::Version::HTTP_3);
        assert_eq!(response.body().as_slice(), b"h3-compressed");
        assert!(response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .is_none());
    }

    #[test]
    fn response_from_h3_parts_combines_repeated_content_encoding_fields() {
        let original = b"repeated h3 content encoding";
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(original).unwrap();
        let gzip_encoded = gzip.finish().unwrap();
        let mut compressed = Vec::new();
        {
            let mut brotli = brotli::CompressorWriter::new(&mut compressed, 4096, 5, 22);
            brotli.write_all(&gzip_encoded).unwrap();
        }

        let response = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("content-encoding".into(), "gzip".into()),
                ("content-encoding".into(), "br".into()),
            ],
            compressed,
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap();

        assert_eq!(response.body(), original);
        assert!(response
            .headers()
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .next()
            .is_none());
    }

    #[test]
    fn response_from_h3_parts_rejects_decoded_body_over_limit() {
        let expanded = vec![b'x'; 4096];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&expanded).unwrap();
        let compressed = encoder.finish().unwrap();

        let error = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("content-encoding".into(), "gzip".into()),
            ],
            compressed,
            None,
            1024,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            HttpError::DecodedBodyTooLarge { limit: 1024 }
        ));
    }

    #[test]
    fn response_from_h3_parts_skips_decode_for_head_requests() {
        let response = response_from_h3_parts(
            vec![
                (":status".into(), "200".into()),
                ("content-encoding".into(), "gzip".into()),
                ("content-length".into(), "24".into()),
            ],
            Vec::new(),
            Some(&http::Method::HEAD),
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap();

        assert!(response.body().is_empty());
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some("gzip")
        );
    }

    #[test]
    fn response_from_h3_parts_rejects_data_when_body_is_forbidden() {
        for (status, method) in [
            ("103", Some(&http::Method::GET)),
            ("204", Some(&http::Method::GET)),
            ("304", Some(&http::Method::GET)),
            ("200", Some(&http::Method::HEAD)),
        ] {
            let error = response_from_h3_parts(
                vec![(":status".into(), status.into())],
                b"forbidden".to_vec(),
                method,
                DEFAULT_MAX_DECODED_BODY_SIZE,
            )
            .unwrap_err();

            assert!(
                matches!(error, HttpError::H3Stream { code: error::H3_MESSAGE_ERROR, message } if message.contains("H3_MESSAGE_ERROR"))
            );
        }
    }
}
