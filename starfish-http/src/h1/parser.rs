//! Incremental HTTP/1.1 request and response parsers (RFC 9112).
//!
//! Both [`RequestParser`] and [`ResponseParser`] are state machines that
//! accept bytes via `feed()` and produce parsed messages once complete.
//! They handle `Content-Length`, chunked transfer-encoding, and
//! connection-close body framing. Chunked messages distinguish each data
//! terminator from the final trailer section and do not complete until the
//! empty line after every trailer field has been consumed. Chunk-size lines,
//! data terminators, trailer lines, start lines, and header lines require CRLF.
//! Completed chunked messages are returned as buffered representations:
//! `Transfer-Encoding`, `Trailer`, and any wire `Content-Length` are removed and
//! replaced with the decoded body's exact `Content-Length`. Request-aware
//! response feeding stops HEAD and CONNECT exchanges at the header boundary so
//! following protocol bytes remain unconsumed. Successful CONNECT responses
//! ignore HTTP framing headers before the tunnel handoff, as RFC 9110 requires. Empty
//! Transfer-Encoding fields fail closed. Although 205 responses cannot contain
//! content, they still use ordinary HTTP/1.1 message framing; zero-length
//! fixed, chunked, and close-delimited forms are accepted without treating the
//! header boundary as the end of every 205 response.
//!
//! Response wire bodies are bounded during fixed-length, chunked, and
//! close-delimited accumulation. The raw ceiling is independent of the later
//! content-decoded output ceiling. Request wire bodies are bounded the same
//! way: an oversized `Content-Length` declaration fails before any payload
//! byte is read, each declared chunk is checked against the remaining
//! allowance before its data is buffered, and both report
//! `HttpError::RawRequestBodyTooLarge`.
//! Size lines and payload delimiters share a framing budget of one eighth
//! of the raw body limit, with a 1 MiB minimum per message.
//! Feed errors are terminal. HTTP/1.0 cannot carry Transfer-Encoding.

use super::{
    has_header_token, parse_content_length, parse_transfer_coding_names, strip_chunk_crlf,
    strip_strict_crlf, validate_trailer_line, ChunkFraming, MAX_CHUNK_SIZE_LINE,
    MAX_TRAILER_SECTION_SIZE,
};
use crate::error::HttpError;
use crate::{DEFAULT_MAX_RAW_REQUEST_BODY_SIZE, DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE};

/// Maximum header section size (8 KiB).
const MAX_HEADER_SIZE: usize = 8 * 1024;

fn strip_message_crlf(buf: &[u8]) -> Result<Option<&[u8]>, HttpError> {
    strip_strict_crlf(buf).map_err(|()| HttpError::Parse("HTTP/1.x lines must end in CRLF".into()))
}

/// How the message body length is determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    /// Fixed-length body via Content-Length header.
    ContentLength(u64),
    /// Chunked transfer-encoding.
    Chunked,
    /// Read until the connection closes (no length indicator).
    UntilClose,
    /// No body (HEAD response, 204, 304, etc.).
    None,
}

/// Parser state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    /// Parsing the request line (method SP request-target SP HTTP-version CRLF).
    RequestLine,
    /// Parsing the status line (with a compatibility exception for an omitted empty reason).
    StatusLine,
    /// Parsing header fields.
    HeaderLine,
    /// Reading a fixed-length body.
    Body,
    /// Reading chunk size line.
    ChunkSize,
    /// Reading chunk data.
    ChunkData {
        remaining: usize,
    },
    /// Reading the CRLF after a non-final chunk's data.
    ChunkDataTerminator,
    /// Reading trailer fields after the zero-length final chunk.
    ChunkTrailer,
    /// Message is complete.
    Complete,
    Failed,
}

// ─── Response Parser ─────────────────────────────────────────────────

/// Incremental HTTP/1.1 response parser.
pub struct ResponseParser {
    state: ParseState,
    buf: Vec<u8>,
    status: Option<u16>,
    version: Option<u8>, // 0 = HTTP/1.0, 1 = HTTP/1.1
    headers: http::HeaderMap,
    body: Vec<u8>,
    body_kind: BodyKind,
    body_remaining: u64,
    max_raw_response_body_size: usize,
    header_bytes_read: usize,
    trailer_bytes_read: usize,
    framing: ChunkFraming,
}

impl ResponseParser {
    pub fn new() -> Self {
        Self::with_max_raw_response_body_size(DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE)
    }

    /// Create a response parser with a pre-decode wire-body ceiling.
    pub fn with_max_raw_response_body_size(max: usize) -> Self {
        Self {
            state: ParseState::StatusLine,
            buf: Vec::new(),
            status: None,
            version: None,
            headers: http::HeaderMap::new(),
            body: Vec::new(),
            body_kind: BodyKind::None,
            body_remaining: 0,
            max_raw_response_body_size: max,
            header_bytes_read: 0,
            trailer_bytes_read: 0,
            framing: ChunkFraming::new(max),
        }
    }

    fn ensure_raw_body_capacity(&self, additional: usize) -> Result<(), HttpError> {
        if additional
            > self
                .max_raw_response_body_size
                .saturating_sub(self.body.len())
        {
            Err(HttpError::RawResponseBodyTooLarge {
                limit: self.max_raw_response_body_size,
            })
        } else {
            Ok(())
        }
    }

    /// Feed bytes into the parser. Returns `(consumed, complete)`.
    pub fn feed(&mut self, data: &[u8]) -> Result<(usize, bool), HttpError> {
        self.feed_internal(data, false, false, false)
    }

    /// Feed a response to a HEAD request, stopping exactly at the end of the
    /// header section while preserving legal descriptive framing metadata.
    pub fn feed_without_body(&mut self, data: &[u8]) -> Result<(usize, bool), HttpError> {
        self.feed_internal(data, true, false, false)
    }

    /// Feed a response using the body semantics of the originating request.
    ///
    /// HEAD and successful CONNECT responses stop at the header boundary.
    /// Successful CONNECT responses ignore framing headers before callers hand
    /// off the tunnel; non-success responses use ordinary response framing.
    pub fn feed_for_request_method(
        &mut self,
        data: &[u8],
        method: &http::Method,
    ) -> Result<(usize, bool), HttpError> {
        self.feed_internal(
            data,
            method == http::Method::HEAD,
            method == http::Method::CONNECT,
            false,
        )
    }

    /// Feed a proxy CONNECT handshake, stopping at every response header
    /// boundary so a non-success status can be reported without awaiting its
    /// optional body or connection close. The proxy caller treats every such
    /// non-success result as terminal and drops the transport, so unread body
    /// bytes can never return to the connection pool.
    pub(crate) fn feed_connect_tunnel_response(
        &mut self,
        data: &[u8],
    ) -> Result<(usize, bool), HttpError> {
        self.feed_internal(data, false, true, true)
    }

    fn feed_internal(
        &mut self,
        data: &[u8],
        response_to_head: bool,
        response_to_connect: bool,
        stop_connect_at_header_boundary: bool,
    ) -> Result<(usize, bool), HttpError> {
        if self.state == ParseState::Failed {
            return Err(HttpError::Parse("response parser already failed".into()));
        }
        self.parse_input(
            data,
            response_to_head,
            response_to_connect,
            stop_connect_at_header_boundary,
        )
        .inspect_err(|_| self.state = ParseState::Failed)
    }

    fn parse_input(
        &mut self,
        data: &[u8],
        response_to_head: bool,
        response_to_connect: bool,
        stop_connect_at_header_boundary: bool,
    ) -> Result<(usize, bool), HttpError> {
        let mut pos = 0;
        while pos < data.len() && self.state != ParseState::Complete {
            match self.state {
                ParseState::StatusLine => {
                    pos += self.parse_status_line(&data[pos..])?;
                }
                ParseState::HeaderLine => {
                    pos += self.parse_header_line(
                        &data[pos..],
                        response_to_head,
                        response_to_connect,
                        stop_connect_at_header_boundary,
                    )?;
                }
                ParseState::Body => {
                    pos += self.read_body(&data[pos..])?;
                }
                ParseState::ChunkSize => {
                    pos += self.parse_chunk_size(&data[pos..])?;
                }
                ParseState::ChunkData { .. } => {
                    pos += self.read_chunk_data(&data[pos..])?;
                }
                ParseState::ChunkDataTerminator => {
                    pos += self.parse_chunk_data_terminator(&data[pos..])?;
                }
                ParseState::ChunkTrailer => {
                    pos += self.parse_chunk_trailer(&data[pos..])?;
                }
                ParseState::Complete => break,
                _ => return Err(HttpError::Parse("unexpected parser state".into())),
            }
            if (response_to_head || stop_connect_at_header_boundary) && self.is_head_complete() {
                self.complete_without_body();
            }
        }
        Ok((pos, self.state == ParseState::Complete))
    }

    /// Extract the completed response once. An early call leaves the parser
    /// unchanged. Connection metadata remains available after extraction.
    ///
    /// For chunked messages, framing headers are normalized to one computed
    /// `Content-Length`; `Transfer-Encoding` and `Trailer` are removed.
    pub fn take_response(&mut self) -> Result<http::Response<Vec<u8>>, HttpError> {
        if self.state != ParseState::Complete {
            return Err(HttpError::Parse(
                "cannot take an incomplete HTTP response".into(),
            ));
        }
        let status = self
            .status
            .take()
            .ok_or_else(|| HttpError::Parse("HTTP response already taken".into()))?;
        let status = http::StatusCode::from_u16(status)
            .map_err(|e| HttpError::Parse(format!("invalid status: {e}")))?;

        let version = match self.version {
            Some(0) => http::Version::HTTP_10,
            Some(1) => http::Version::HTTP_11,
            _ => http::Version::HTTP_11,
        };

        let normalize_chunked = self.body_kind == BodyKind::Chunked;
        let body = std::mem::take(&mut self.body);
        let mut builder = http::Response::builder().status(status).version(version);
        for (name, value) in &self.headers {
            if normalize_chunked
                && (name == http::header::TRANSFER_ENCODING
                    || name == http::header::TRAILER
                    || name == http::header::CONTENT_LENGTH)
            {
                continue;
            }
            builder = builder.header(name, value);
        }
        if normalize_chunked {
            builder = builder.header(http::header::CONTENT_LENGTH, body.len().to_string());
        }

        builder
            .body(body)
            .map_err(|e| HttpError::Parse(format!("build response: {e}")))
    }

    /// Whether the connection should be kept alive based on headers and version.
    pub fn keep_alive(&self) -> bool {
        if self.state == ParseState::Failed {
            return false;
        }
        match self.version {
            Some(1) => {
                // HTTP/1.1: keep-alive by default unless "close"
                !has_header_token(&self.headers, "connection", "close")
            }
            _ => {
                // HTTP/1.0: close by default unless "keep-alive"
                has_header_token(&self.headers, "connection", "keep-alive")
                    && !has_header_token(&self.headers, "connection", "close")
            }
        }
    }

    /// Parse `Keep-Alive: max=N` from the response headers.
    ///
    /// Returns `Some(N)` if the header is present and contains a valid `max` parameter.
    pub fn keep_alive_max(&self) -> Option<u64> {
        keep_alive_parameter(&self.headers, "max")
    }

    pub(super) fn keep_alive_timeout(&self) -> Option<std::time::Duration> {
        keep_alive_parameter(&self.headers, "timeout").map(std::time::Duration::from_secs)
    }

    /// Returns true once the status line and all headers have been parsed.
    pub fn is_head_complete(&self) -> bool {
        matches!(
            self.state,
            ParseState::Body
                | ParseState::ChunkSize
                | ParseState::ChunkData { .. }
                | ParseState::ChunkDataTerminator
                | ParseState::ChunkTrailer
                | ParseState::Complete
        )
    }

    /// Mark the response complete without reading a message body.
    pub fn complete_without_body(&mut self) {
        if !self.is_head_complete() {
            return;
        }

        self.buf.clear();
        self.body.clear();
        self.body_kind = BodyKind::None;
        self.body_remaining = 0;
        self.state = ParseState::Complete;
    }

    // ── Internal parsing methods ──

    fn parse_status_line(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            self.header_bytes_read += 1;
            if self.header_bytes_read > MAX_HEADER_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_message_crlf(&self.buf)? {
                if content.len() < 12
                    || !content.starts_with(b"HTTP/1.")
                    || content[8] != b' '
                    || content.get(12).is_some_and(|&byte| byte != b' ')
                {
                    return Err(HttpError::Parse("invalid status line".into()));
                }
                let version = match content[7] {
                    b'0' => 0,
                    b'1' => 1,
                    byte => {
                        return Err(HttpError::Parse(format!(
                            "unsupported HTTP version: HTTP/1.{}",
                            char::from(byte)
                        )))
                    }
                };
                let status = http::StatusCode::from_bytes(&content[9..12])
                    .map_err(|_| HttpError::Parse("invalid status code".into()))?;
                if status.as_u16() > 599 {
                    return Err(HttpError::Parse(format!("invalid status: {status}")));
                }
                // RFC 9112 §4 permits obs-text in the optional reason phrase.
                if content
                    .iter()
                    .skip(13)
                    .any(|&byte| !super::is_text_octet(byte))
                {
                    return Err(HttpError::Parse("invalid status reason phrase".into()));
                }
                self.version = Some(version);
                self.status = Some(status.as_u16());

                self.buf.clear();
                self.state = ParseState::HeaderLine;
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn parse_header_line(
        &mut self,
        data: &[u8],
        response_to_head: bool,
        response_to_connect: bool,
        stop_connect_at_header_boundary: bool,
    ) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            self.header_bytes_read += 1;
            if self.header_bytes_read > MAX_HEADER_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_message_crlf(&self.buf)? {
                if content.is_empty() {
                    // Empty line = end of headers
                    self.buf.clear();
                    self.determine_body_kind(
                        response_to_head,
                        response_to_connect,
                        stop_connect_at_header_boundary,
                    )?;
                    return Ok(i + 1);
                }

                let (name, value) = parse_header_field(content)?;
                self.headers.append(name, value);

                self.buf.clear();
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn determine_body_kind(
        &mut self,
        response_to_head: bool,
        response_to_connect: bool,
        stop_connect_at_header_boundary: bool,
    ) -> Result<(), HttpError> {
        let successful_connect = response_to_connect
            && self
                .status
                .is_some_and(|status| (200..300).contains(&status));
        if successful_connect {
            // RFC 9110 section 9.3.6 requires clients to ignore
            // Content-Length and Transfer-Encoding on a successful CONNECT.
            // Completing before framing validation also preserves tunneled
            // bytes for the caller's protocol handoff.
            self.body_kind = BodyKind::None;
            self.state = ParseState::Complete;
            return Ok(());
        }
        // Reject HTTP/1.0 transfer coding even as HEAD or 304 metadata.
        // Only the successful CONNECT handoff ignores these fields.
        check_transfer_version(self.version, &self.headers)?;
        // These statuses forbid the fields themselves, regardless of decoder support.
        if let Some(status @ (100..=199 | 204)) = self.status {
            for field in ["Transfer-Encoding", "Content-Length"] {
                if self.headers.contains_key(field) {
                    return Err(HttpError::Parse(format!(
                        "{field} is forbidden on status {status}"
                    )));
                }
            }
        }
        let mode =
            if response_to_head || stop_connect_at_header_boundary || self.status == Some(304) {
                Framing::Metadata
            } else {
                Framing::Response
            };
        let (has_transfer_encoding, content_length) = parse_framing(&mut self.headers, mode)?;

        // HEAD responses and informational, 204, and 304 statuses are terminated
        // by the header section. A 205 forbids content semantically, but RFC 9112
        // does not give it header-terminated framing, so it is handled below by
        // the ordinary Content-Length, chunked, or close-delimited paths.
        // HEAD and 304 may retain Transfer-Encoding metadata describing the
        // corresponding body-bearing response.
        if self.status == Some(205) && content_length.is_some_and(|length| length != 0) {
            return Err(HttpError::Parse(
                "Content-Length on status 205 must be zero".into(),
            ));
        }
        if response_to_head {
            self.body_kind = BodyKind::None;
            self.state = ParseState::Complete;
            return Ok(());
        }
        if let Some(status) = self.status {
            if (100..200).contains(&status) || status == 204 || status == 304 {
                self.body_kind = BodyKind::None;
                self.state = ParseState::Complete;
                return Ok(());
            }
        }
        if stop_connect_at_header_boundary {
            // The dedicated proxy path reports the status from headers and
            // drops the transport on failure, so it never accumulates or
            // reuses an optional error response body.
            self.body_kind = BodyKind::None;
            self.state = ParseState::Complete;
            return Ok(());
        }

        // Check transfer-encoding
        if has_transfer_encoding {
            self.body_kind = BodyKind::Chunked;
            self.state = ParseState::ChunkSize;
            return Ok(());
        }

        // Check content-length
        if let Some(len) = content_length {
            if len > self.max_raw_response_body_size as u64 {
                return Err(HttpError::RawResponseBodyTooLarge {
                    limit: self.max_raw_response_body_size,
                });
            }
            if len == 0 {
                self.body_kind = BodyKind::None;
                self.state = ParseState::Complete;
            } else {
                self.body_kind = BodyKind::ContentLength(len);
                self.body_remaining = len;
                self.state = ParseState::Body;
            }
            return Ok(());
        }

        // With no length indicator at all, the response is read to EOF.
        self.body_kind = BodyKind::UntilClose;
        self.state = ParseState::Body;
        Ok(())
    }

    fn read_body(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        match self.body_kind {
            BodyKind::ContentLength(_) => {
                let want = self.body_remaining.min(data.len() as u64) as usize;
                self.ensure_raw_body_capacity(want)?;
                self.body.extend_from_slice(&data[..want]);
                self.body_remaining -= want as u64;
                if self.body_remaining == 0 {
                    self.state = ParseState::Complete;
                }
                Ok(want)
            }
            BodyKind::UntilClose => {
                // Caller signals EOF by providing 0 bytes or calling a separate method
                if self.status == Some(205) && !data.is_empty() {
                    return Err(HttpError::Parse(
                        "status 205 response must not contain content".into(),
                    ));
                }
                self.ensure_raw_body_capacity(data.len())?;
                self.body.extend_from_slice(data);
                Ok(data.len())
            }
            _ => Err(HttpError::Parse("unexpected response body state".into())),
        }
    }

    fn parse_chunk_size(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            if self.buf.len() > MAX_CHUNK_SIZE_LINE {
                return Err(HttpError::InvalidChunkEncoding);
            }
            if let Some(content) = strip_chunk_crlf(&self.buf)? {
                let size = self.framing.accept(content)?;

                if self.status == Some(205) && size != 0 {
                    return Err(HttpError::Parse(
                        "status 205 response must not contain content".into(),
                    ));
                }

                self.ensure_raw_body_capacity(size)?;

                self.buf.clear();
                if size == 0 {
                    self.state = ParseState::ChunkTrailer;
                } else {
                    self.state = ParseState::ChunkData { remaining: size };
                }
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn read_chunk_data(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        if let ParseState::ChunkData { remaining } = &mut self.state {
            let take = data.len().min(*remaining);
            self.body.extend_from_slice(&data[..take]);
            *remaining -= take;
            if *remaining == 0 {
                self.state = ParseState::ChunkDataTerminator;
            }
            Ok(take)
        } else {
            Err(HttpError::Parse(
                "unexpected response chunk-data state".into(),
            ))
        }
    }

    fn parse_chunk_data_terminator(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            match self.buf.as_slice() {
                b"\r" => {}
                b"\r\n" => {
                    self.buf.clear();
                    self.state = ParseState::ChunkSize;
                    return Ok(i + 1);
                }
                _ => {
                    return Err(HttpError::InvalidChunkEncoding);
                }
            }
        }
        Ok(data.len())
    }

    fn parse_chunk_trailer(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            self.trailer_bytes_read += 1;
            if self.trailer_bytes_read > MAX_TRAILER_SECTION_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_chunk_crlf(&self.buf)? {
                if content.is_empty() {
                    self.buf.clear();
                    self.state = ParseState::Complete;
                    return Ok(i + 1);
                }
                validate_trailer_line(content)?;
                self.buf.clear();
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    /// Signal end-of-stream (for `UntilClose` body kind).
    pub fn signal_eof(&mut self) {
        if self.state == ParseState::Body && self.body_kind == BodyKind::UntilClose {
            self.state = ParseState::Complete;
        }
    }

    /// Returns true if parsing is complete.
    pub fn is_complete(&self) -> bool {
        self.state == ParseState::Complete
    }
}

impl Default for ResponseParser {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Request Parser ──────────────────────────────────────────────────

/// Incremental HTTP/1.1 request parser.
pub struct RequestParser {
    state: ParseState,
    buf: Vec<u8>,
    method: Option<http::Method>,
    uri: Option<http::Uri>,
    pub(super) continue_pending: bool,
    version: Option<u8>,
    headers: http::HeaderMap,
    body: Vec<u8>,
    body_kind: BodyKind,
    body_remaining: u64,
    max_raw_request_body_size: usize,
    header_bytes_read: usize,
    trailer_bytes_read: usize,
    framing: ChunkFraming,
    ignored_leading_empty_line: bool,
}

impl RequestParser {
    pub fn new() -> Self {
        Self::with_max_raw_request_body_size(DEFAULT_MAX_RAW_REQUEST_BODY_SIZE)
    }

    /// Create a request parser with a raw wire-body ceiling.
    ///
    /// An oversized `Content-Length` declaration fails before any payload
    /// byte is read; chunked accumulation is bounded incrementally at each
    /// declared chunk size.
    pub fn with_max_raw_request_body_size(max: usize) -> Self {
        Self {
            state: ParseState::RequestLine,
            buf: Vec::new(),
            continue_pending: false,
            method: None,
            uri: None,
            version: None,
            headers: http::HeaderMap::new(),
            body: Vec::new(),
            body_kind: BodyKind::None,
            body_remaining: 0,
            max_raw_request_body_size: max,
            header_bytes_read: 0,
            trailer_bytes_read: 0,
            framing: ChunkFraming::new(max),
            ignored_leading_empty_line: false,
        }
    }

    fn ensure_raw_body_capacity(&self, additional: usize) -> Result<(), HttpError> {
        if additional
            > self
                .max_raw_request_body_size
                .saturating_sub(self.body.len())
        {
            Err(HttpError::RawRequestBodyTooLarge {
                limit: self.max_raw_request_body_size,
            })
        } else {
            Ok(())
        }
    }

    /// Feed bytes into the parser. Returns `(consumed, complete)`.
    pub fn feed(&mut self, data: &[u8]) -> Result<(usize, bool), HttpError> {
        if self.state == ParseState::Failed {
            return Err(HttpError::Parse("request parser already failed".into()));
        }
        self.parse_input(data)
            .inspect_err(|_| self.state = ParseState::Failed)
    }

    fn parse_input(&mut self, data: &[u8]) -> Result<(usize, bool), HttpError> {
        let mut pos = 0;
        while pos < data.len() && self.state != ParseState::Complete {
            match self.state {
                ParseState::RequestLine => {
                    pos += self.parse_request_line(&data[pos..])?;
                }
                ParseState::HeaderLine => {
                    pos += self.parse_header_line(&data[pos..])?;
                }
                ParseState::Body => {
                    pos += self.read_body(&data[pos..])?;
                }
                ParseState::ChunkSize => {
                    pos += self.parse_chunk_size(&data[pos..])?;
                }
                ParseState::ChunkData { .. } => {
                    pos += self.read_chunk_data(&data[pos..])?;
                }
                ParseState::ChunkDataTerminator => {
                    pos += self.parse_chunk_data_terminator(&data[pos..])?;
                }
                ParseState::ChunkTrailer => {
                    pos += self.parse_chunk_trailer(&data[pos..])?;
                }
                ParseState::Complete => break,
                _ => return Err(HttpError::Parse("unexpected parser state".into())),
            }
        }
        Ok((pos, self.state == ParseState::Complete))
    }

    /// Extract the parsed request. Only valid after `feed()` returns `complete = true`.
    ///
    /// For chunked messages, framing headers are normalized to one computed
    /// `Content-Length`; `Transfer-Encoding` and `Trailer` are removed.
    pub fn take_request(&mut self) -> Result<http::Request<Vec<u8>>, HttpError> {
        if !self.is_complete() {
            return Err(HttpError::Parse(
                "cannot take an incomplete HTTP request".into(),
            ));
        }
        // Keep the method available for HEAD error responses until all
        // fallible extraction steps are complete.
        let uri = self
            .uri
            .take()
            .ok_or_else(|| HttpError::Parse("no URI".into()))?;
        let method = self
            .method
            .take()
            .ok_or_else(|| HttpError::Parse("no method".into()))?;
        let mut request = http::Request::new(std::mem::take(&mut self.body));
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        *request.version_mut() = match self.version {
            Some(0) => http::Version::HTTP_10,
            _ => http::Version::HTTP_11,
        };
        request.headers_mut().clone_from(&self.headers);
        if self.body_kind == BodyKind::Chunked {
            let length = http::HeaderValue::from(request.body().len());
            let headers = request.headers_mut();
            headers.remove(http::header::TRANSFER_ENCODING);
            headers.remove(http::header::TRAILER);
            headers.insert(http::header::CONTENT_LENGTH, length);
        }
        Ok(request)
    }

    /// Reset parser for the next request on a keep-alive connection.
    pub fn reset(&mut self) {
        self.state = ParseState::RequestLine;
        self.buf.clear();
        self.continue_pending = false;
        self.method = None;
        self.uri = None;
        self.version = None;
        self.headers.clear();
        self.body.clear();
        self.body_kind = BodyKind::None;
        self.body_remaining = 0;
        self.header_bytes_read = 0;
        self.trailer_bytes_read = 0;
        self.framing = ChunkFraming::new(self.max_raw_request_body_size);
        self.ignored_leading_empty_line = false;
    }

    /// Whether the connection should be kept alive based on headers and version.
    pub fn keep_alive(&self) -> bool {
        if self.state == ParseState::Failed {
            return false;
        }
        match self.version {
            Some(1) => !has_header_token(&self.headers, "connection", "close"),
            _ => {
                has_header_token(&self.headers, "connection", "keep-alive")
                    && !has_header_token(&self.headers, "connection", "close")
            }
        }
    }

    /// Parse `Keep-Alive: max=N` from the request headers.
    pub fn keep_alive_max(&self) -> Option<u64> {
        keep_alive_parameter(&self.headers, "max")
    }

    /// Returns true if parsing is complete.
    pub fn is_complete(&self) -> bool {
        self.state == ParseState::Complete
    }

    /// Includes chunk framing and trailers until the request is complete.
    pub(super) fn reading_body(&self) -> bool {
        matches!(
            self.state,
            ParseState::Body
                | ParseState::ChunkSize
                | ParseState::ChunkData { .. }
                | ParseState::ChunkDataTerminator
                | ParseState::ChunkTrailer
        )
    }

    /// Whether input beyond an optional ignored leading CRLF has started a request.
    pub(crate) fn has_started_request(&self) -> bool {
        self.state != ParseState::RequestLine || !self.buf.is_empty() || self.method.is_some()
    }

    /// Between requests, keep waiting on the idle clock through the optional
    /// leading CRLF. A split CR still counts as incomplete input at EOF.
    pub(super) fn waiting_for_request_line(&self) -> bool {
        !self.has_started_request()
            || (self.state == ParseState::RequestLine
                && !self.ignored_leading_empty_line
                && self.buf == b"\r")
    }

    /// Return the parsed request method when the request line was complete.
    pub(crate) fn request_method(&self) -> Option<&http::Method> {
        self.method.as_ref()
    }

    // ── Internal parsing methods ──

    pub(super) fn supports_transfer_encoding(&self) -> bool {
        self.version == Some(1)
    }

    fn parse_request_line(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            self.header_bytes_read += 1;
            if self.header_bytes_read > MAX_HEADER_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_message_crlf(&self.buf)? {
                if content.is_empty() {
                    if self.ignored_leading_empty_line {
                        return Err(HttpError::Parse(
                            "more than one empty line before request line".into(),
                        ));
                    }
                    self.ignored_leading_empty_line = true;
                    self.buf.clear();
                    return Ok(i + 1);
                }
                let line = std::str::from_utf8(content)
                    .map_err(|_| HttpError::Parse("invalid UTF-8 in request line".into()))?;

                // "METHOD SP URI SP HTTP/1.x"
                let mut parts = line.splitn(3, ' ');
                let method = parts
                    .next()
                    .ok_or_else(|| HttpError::Parse("missing method".into()))?;
                let uri = parts
                    .next()
                    .ok_or_else(|| HttpError::Parse("missing URI".into()))?;
                let version_str = parts
                    .next()
                    .ok_or_else(|| HttpError::Parse("missing HTTP version".into()))?;

                if version_str.len() != 8 || !version_str.starts_with("HTTP/1.") {
                    return Err(HttpError::Parse(format!(
                        "unsupported version: {version_str}"
                    )));
                }

                let version_byte = version_str.as_bytes()[7];
                if version_byte != b'0' && version_byte != b'1' {
                    return Err(HttpError::Parse(format!(
                        "unsupported HTTP version: HTTP/1.{}",
                        version_byte as char
                    )));
                }

                self.method = Some(
                    method
                        .parse()
                        .map_err(|e| HttpError::Parse(format!("invalid method: {e}")))?,
                );
                // Uri parsing drops fragments, so check the original request target.
                if uri.contains('#') {
                    return Err(HttpError::Parse("fragment in HTTP request target".into()));
                }
                self.uri = Some(
                    uri.parse()
                        .map_err(|e| HttpError::Parse(format!("invalid URI: {e}")))?,
                );
                self.version = Some(version_byte - b'0');

                self.buf.clear();
                self.state = ParseState::HeaderLine;
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn parse_header_line(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            self.header_bytes_read += 1;
            if self.header_bytes_read > MAX_HEADER_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_message_crlf(&self.buf)? {
                if content.is_empty() {
                    self.buf.clear();
                    self.resolve_request_host()?;
                    self.determine_body_kind()?;
                    self.continue_pending = self.version == Some(1)
                        && self.state != ParseState::Complete
                        && has_header_token(&self.headers, "expect", "100-continue");
                    return Ok(i + 1);
                }

                let (name, value) = parse_header_field(content)?;
                self.headers.append(name, value);

                self.buf.clear();
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn resolve_request_host(&mut self) -> Result<(), HttpError> {
        let host = super::checked_host_field(&self.headers)?;
        if self.version == Some(1) && host.is_none() {
            return Err(HttpError::Parse("missing HTTP/1.1 Host field".into()));
        }
        // Absolute-form and CONNECT authority-form identify the host in the target.
        let uri = self
            .uri
            .as_ref()
            .expect("request line parsed before headers");
        let method = self
            .method
            .as_ref()
            .expect("request line parsed before headers");
        if let Some(authority) = super::target_authority(method, uri)? {
            let value = http::HeaderValue::from_str(authority)
                .map_err(|_| HttpError::Parse("invalid request target authority".into()))?;
            self.headers.insert(http::header::HOST, value);
        }
        Ok(())
    }

    fn determine_body_kind(&mut self) -> Result<(), HttpError> {
        check_transfer_version(self.version, &self.headers)?;
        let (has_transfer_encoding, content_length) =
            parse_framing(&mut self.headers, Framing::Request)?;

        // Check transfer-encoding
        if has_transfer_encoding {
            self.body_kind = BodyKind::Chunked;
            self.state = ParseState::ChunkSize;
            return Ok(());
        }

        // Check content-length
        if let Some(len) = content_length {
            // Reject the declaration before reading any payload byte.
            if len > self.max_raw_request_body_size as u64 {
                return Err(HttpError::RawRequestBodyTooLarge {
                    limit: self.max_raw_request_body_size,
                });
            }
            if len == 0 {
                self.body_kind = BodyKind::None;
                self.state = ParseState::Complete;
            } else {
                self.body_kind = BodyKind::ContentLength(len);
                self.body_remaining = len;
                self.state = ParseState::Body;
            }
            return Ok(());
        }

        // No body for requests without Content-Length or Transfer-Encoding
        self.body_kind = BodyKind::None;
        self.state = ParseState::Complete;
        Ok(())
    }

    fn read_body(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        if !matches!(self.body_kind, BodyKind::ContentLength(_)) {
            return Err(HttpError::Parse("unexpected request body state".into()));
        }
        let want = self.body_remaining.min(data.len() as u64) as usize;
        self.ensure_raw_body_capacity(want)?;
        self.body.extend_from_slice(&data[..want]);
        self.body_remaining -= want as u64;
        if self.body_remaining == 0 {
            self.state = ParseState::Complete;
        }
        Ok(want)
    }

    fn parse_chunk_size(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            if self.buf.len() > MAX_CHUNK_SIZE_LINE {
                return Err(HttpError::InvalidChunkEncoding);
            }
            if let Some(content) = strip_chunk_crlf(&self.buf)? {
                let size = self.framing.accept(content)?;

                // Reject each declared chunk against the remaining allowance
                // before buffering its data bytes.
                self.ensure_raw_body_capacity(size)?;

                self.buf.clear();
                if size == 0 {
                    self.state = ParseState::ChunkTrailer;
                } else {
                    self.state = ParseState::ChunkData { remaining: size };
                }
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn read_chunk_data(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        if let ParseState::ChunkData { remaining } = &mut self.state {
            let take = data.len().min(*remaining);
            self.body.extend_from_slice(&data[..take]);
            *remaining -= take;
            if *remaining == 0 {
                self.state = ParseState::ChunkDataTerminator;
            }
            Ok(take)
        } else {
            Err(HttpError::Parse(
                "unexpected request chunk-data state".into(),
            ))
        }
    }

    fn parse_chunk_data_terminator(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            match self.buf.as_slice() {
                b"\r" => {}
                b"\r\n" => {
                    self.buf.clear();
                    self.state = ParseState::ChunkSize;
                    return Ok(i + 1);
                }
                _ => {
                    return Err(HttpError::InvalidChunkEncoding);
                }
            }
        }
        Ok(data.len())
    }

    fn parse_chunk_trailer(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &b) in data.iter().enumerate() {
            self.buf.push(b);
            self.trailer_bytes_read += 1;
            if self.trailer_bytes_read > MAX_TRAILER_SECTION_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_chunk_crlf(&self.buf)? {
                if content.is_empty() {
                    self.buf.clear();
                    self.state = ParseState::Complete;
                    return Ok(i + 1);
                }
                validate_trailer_line(content)?;
                self.buf.clear();
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }
}

impl Default for RequestParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse a numeric parameter from the `Keep-Alive` fields.
///
/// The header format is `Keep-Alive: timeout=5, max=100`.
/// Returns the first valid numeric value for the requested parameter.
/// Handles arbitrary whitespace around `=` and is case-insensitive.
fn keep_alive_parameter(headers: &http::HeaderMap, name: &str) -> Option<u64> {
    for raw in headers
        .get_all("keep-alive")
        .iter()
        .flat_map(|v| v.as_bytes().split(|&byte| byte == b','))
    {
        let Ok(param) = std::str::from_utf8(raw) else {
            continue;
        };
        if let Some((key, val)) = param.split_once('=') {
            if key.trim().eq_ignore_ascii_case(name) {
                if let Ok(n) = val.trim().parse::<u64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Parse one header field while rejecting whitespace or non-token bytes in its name.
fn parse_header_field(content: &[u8]) -> Result<(http::HeaderName, http::HeaderValue), HttpError> {
    let colon = content
        .iter()
        .position(|&byte| byte == b':')
        .ok_or_else(|| HttpError::Parse("malformed header field".into()))?;
    let name = http::HeaderName::from_bytes(&content[..colon])
        .map_err(|_| HttpError::Parse("invalid header field name".into()))?;
    let value = http::HeaderValue::from_bytes(super::trim_ows(&content[colon + 1..]))
        .map_err(|_| HttpError::Parse("invalid header field value".into()))?;
    Ok((name, value))
}

/// Validate message boundaries before reporting unsupported coding capabilities.
/// A proxy error or HEAD/304 metadata never needs a body decoder.
#[derive(Clone, Copy, PartialEq)]
enum Framing {
    Request,
    Response,
    Metadata,
}

fn parse_framing(
    headers: &mut http::HeaderMap,
    mode: Framing,
) -> Result<(bool, Option<u64>), HttpError> {
    let length = parse_content_length(headers)?;
    if let Some(n) = length {
        if headers.contains_key(http::header::TRANSFER_ENCODING) {
            return Err(HttpError::Parse(
                "Transfer-Encoding and Content-Length cannot be combined".into(),
            ));
        }
        let values = headers.get_all(http::header::CONTENT_LENGTH);
        if values.iter().nth(1).is_some() || values.iter().any(|v| v.as_bytes().contains(&b',')) {
            headers.insert(http::header::CONTENT_LENGTH, n.into());
        }
        return Ok((false, Some(n)));
    }
    Ok((parse_transfer_encoding(headers, mode)?, None))
}

fn parse_transfer_encoding(headers: &http::HeaderMap, mode: Framing) -> Result<bool, HttpError> {
    if !headers.contains_key(http::header::TRANSFER_ENCODING) {
        return Ok(false);
    }
    let mut chunked = false;
    let mut unsupported = None;
    for value in headers.get_all(http::header::TRANSFER_ENCODING) {
        for coding in parse_transfer_coding_names(value.as_bytes())? {
            if chunked {
                return Err(HttpError::Parse(
                    "chunked must be the final Transfer-Encoding coding and occur once".into(),
                ));
            }
            if coding.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else {
                unsupported.get_or_insert(coding);
            }
        }
    }
    if !chunked && (mode == Framing::Request || unsupported.is_none()) {
        return Err(HttpError::Parse(
            "Transfer-Encoding requires a coding and requests must end in chunked".into(),
        ));
    }
    if mode != Framing::Metadata {
        if let Some(coding) = unsupported {
            return Err(HttpError::UnsupportedTransferCoding {
                coding: coding.to_owned(),
            });
        }
    }
    Ok(true)
}

fn check_transfer_version(version: Option<u8>, headers: &http::HeaderMap) -> Result<(), HttpError> {
    if version == Some(0) && headers.contains_key(http::header::TRANSFER_ENCODING) {
        return Err(HttpError::Parse("Transfer-Encoding on HTTP/1.0".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_corpus_compares_requests_and_responses_at_every_split() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Outcome {
            Complete,
            Malformed,
            Unsupported,
            BadChunk,
        }
        use Outcome::*;

        fn replay(
            mut feed: impl FnMut(&[u8]) -> Result<(usize, bool), HttpError>,
            wire: &[u8],
            split: usize,
        ) -> Result<usize, HttpError> {
            let (head, tail) = wire.split_at(split);
            let (used, done) = feed(head)?;
            if done {
                return Ok(used);
            }
            assert_eq!(used, head.len());
            let (more, done) = feed(tail)?;
            assert!(done, "incomplete at {split}: {wire:?}");
            Ok(used + more)
        }

        // Use the same fields and payload for both roles. Only a response
        // can end in a non-chunked coding and rely on EOF for its boundary.
        let chunked = "Transfer-Encoding: chunked\r\n\r\n";
        let cases = [
            ("Content-Length: 1, 1\r\n\r\nx", Complete, Complete),
            ("Content-Length: 1, 2\r\n\r\nx", Malformed, Malformed),
            ("Content-Length: 1\n\nx", Malformed, Malformed),
            ("Transfer-Encoding: gzip\r\n\r\n", Malformed, Unsupported),
            (
                "Transfer-Encoding: gzip, chunked\r\n\r\n",
                Unsupported,
                Unsupported,
            ),
            (
                "Transfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n",
                Unsupported,
                Unsupported,
            ),
            (
                "Transfer-Encoding: gzip, chunked\r\nContent-Length: 1\r\n\r\nx",
                Malformed,
                Malformed,
            ),
            (
                "Content-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\nx",
                Malformed,
                Malformed,
            ),
            (
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: gzip\r\n\r\n",
                Malformed,
                Malformed,
            ),
            (
                "Transfer-Encoding: gzip, chunked;q=1\r\n\r\n",
                Malformed,
                Malformed,
            ),
        ];
        let valid = format!("{chunked}1;name=\"a,b\"\r\nx\r\n0\r\n\r\n");
        let invalid = format!("{chunked}1;name=\r\nx\r\n0\r\n\r\n");
        for (fields, request, response) in cases.into_iter().chain([
            (valid.as_str(), Complete, Complete),
            (invalid.as_str(), BadChunk, BadChunk),
        ]) {
            for (start, expected, is_request) in [
                ("POST / HTTP/1.1\r\nHost: example.test", request, true),
                ("HTTP/1.1 200 OK", response, false),
            ] {
                let message = format!("{start}\r\n{fields}");
                let wire = format!("{message}NEXT");
                for split in 0..=wire.len() {
                    let result = if is_request {
                        let mut parser = RequestParser::new();
                        replay(|data| parser.feed(data), wire.as_bytes(), split)
                    } else {
                        let mut parser = ResponseParser::new();
                        replay(|data| parser.feed(data), wire.as_bytes(), split)
                    };
                    let actual = match result {
                        Ok(used) => {
                            assert_eq!(&wire[used..], "NEXT");
                            Complete
                        }
                        Err(HttpError::Parse(_)) => Malformed,
                        Err(HttpError::UnsupportedTransferCoding { .. }) => Unsupported,
                        Err(HttpError::InvalidChunkEncoding) => BadChunk,
                        Err(error) => panic!("{message:?} at {split}: {error}"),
                    };
                    assert_eq!(actual, expected, "{message:?} at {split}");
                }
            }
        }
    }

    #[test]
    fn request_framing_precedes_decoder_selection_at_every_split() {
        for (fields, unsupported) in [
            ("gzip", false),
            ("gzip, chunked", true),
            ("gzip\r\nTransfer-Encoding: chunked", true),
            ("gzip\r\nTransfer-Encoding: @@@", false),
            ("gzip, chunked, chunked", false),
            ("gzip, chunked\r\nContent-Length: 0", false),
            ("gzip, CHUNKED; key=value", false),
        ] {
            let wire = format!(
                "POST / HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: {fields}\r\n\r\n"
            );
            for split in 0..=wire.len() {
                let mut parser = RequestParser::new();
                let (head, tail) = wire.as_bytes().split_at(split);
                let error = parser
                    .feed(head)
                    .and_then(|_| parser.feed(tail))
                    .unwrap_err();
                if unsupported {
                    assert!(
                        matches!(error, HttpError::UnsupportedTransferCoding { .. }),
                        "{fields} at {split}"
                    );
                } else {
                    assert!(matches!(error, HttpError::Parse(_)), "{fields} at {split}");
                }
                assert!(!parser.keep_alive());
                assert!(parser.feed(b"\r\n").is_err());
                assert!(parser.take_request().is_err());
            }
        }
    }

    #[test]
    fn failed_response_cannot_be_completed_by_eof_or_another_feed() {
        let mut parser = ResponseParser::with_max_raw_response_body_size(2);
        parser.feed(b"HTTP/1.1 200 OK\r\n\r\nok").unwrap();
        assert!(parser.feed(b"!").is_err());
        parser.signal_eof();
        parser.complete_without_body();
        assert!(parser.feed(b"").is_err());
        assert!(!parser.keep_alive());
        assert!(parser.take_response().is_err());
    }

    #[test]
    fn proxy_failure_uses_status_without_decoding_an_unused_body() {
        let mut parser = ResponseParser::new();
        let header = b"HTTP/1.1 407 Proxy Authentication Required\r\nTransfer-Encoding: gzip, chunked\r\n\r\n";
        assert_eq!(
            parser.feed_connect_tunnel_response(header).unwrap(),
            (header.len(), true)
        );
        assert_eq!(parser.take_response().unwrap().status(), 407);
        let mut malformed = ResponseParser::new();
        assert!(malformed
            .feed_connect_tunnel_response(
                b"HTTP/1.1 407 Error\r\nTransfer-Encoding: chunked, gzip\r\n\r\n"
            )
            .is_err());
    }

    #[test]
    fn failed_extraction_preserves_head_for_the_error_response() {
        let mut parser = RequestParser::new();
        parser.feed(b"HEAD / HTTP/1.0\r\n\r\n").unwrap();
        // Simulate a missing parsed field after framing completed.
        let uri = parser.uri.take();
        assert!(matches!(parser.take_request(), Err(HttpError::Parse(_))));
        assert_eq!(parser.request_method(), Some(&http::Method::HEAD));
        assert!(!parser.supports_transfer_encoding());
        parser.uri = uri;
        let request = parser.take_request().unwrap();
        assert_eq!(request.method(), http::Method::HEAD);
        assert_eq!(request.version(), http::Version::HTTP_10);
    }

    #[test]
    fn early_request_extraction_preserves_the_partial_message() {
        for (headers, first, rest) in [
            ("Content-Length: 3, 3\r\nContent-Length: 3", "ab", "c"),
            ("Transfer-Encoding: chunked", "3\r\nab", "c\r\n0\r\n\r\n"),
        ] {
            let mut parser = RequestParser::new();
            let wire =
                format!("POST /body HTTP/1.1\r\nHost: example.test\r\n{headers}\r\n\r\n{first}");
            assert!(!parser.feed(wire.as_bytes()).unwrap().1);
            assert!(parser.take_request().is_err());
            assert!(parser.feed(rest.as_bytes()).unwrap().1);
            let request = parser.take_request().unwrap();
            assert_eq!(request.uri().path(), "/body");
            assert_eq!(request.body(), b"abc");
            assert_eq!(
                request.headers().get_all("content-length").iter().count(),
                1
            );
            assert_eq!(request.headers()["content-length"], "3");
            assert!(parser.take_request().is_err());
        }
    }

    #[test]
    fn equal_lengths_collapse_to_one_field_including_descriptive_lengths() {
        for (method, status, body) in [("HEAD", 200, ""), ("GET", 304, ""), ("GET", 200, "abc")] {
            let wire = format!("HTTP/1.1 {status} Response\r\nContent-Length: 3, 3\r\nContent-Length: 3\r\n\r\n{body}");
            let mut parser = ResponseParser::new();
            assert!(
                parser
                    .feed_for_request_method(wire.as_bytes(), &method.parse().unwrap())
                    .unwrap()
                    .1
            );
            let response = parser.take_response().unwrap();
            assert_eq!(
                response.headers().get_all("content-length").iter().count(),
                1
            );
            assert_eq!(response.headers()["content-length"], "3");
            assert_eq!(response.body(), body.as_bytes());
        }
    }

    #[test]
    fn inbound_authority_uses_the_absolute_target_for_host() {
        for version in ["HTTP/1.0", "HTTP/1.1"] {
            let mut parser = RequestParser::new();
            let wire =
                format!("GET http://[::1]:8080/index?q=1 {version}\r\nHost: alias.test\r\n\r\n");
            assert!(parser.feed(wire.as_bytes()).unwrap().1);
            let request = parser.take_request().unwrap();
            assert_eq!(request.headers()[http::header::HOST], "[::1]:8080");
            assert_eq!(request.uri().authority().unwrap().as_str(), "[::1]:8080");
        }
    }

    #[test]
    fn inbound_authority_checks_host_before_reading_a_body() {
        for fields in [
            "",
            "Host: a.test\r\nHost: a.test\r\n",
            "Host: a.test:service\r\n",
            "Host: user@a.test\r\n",
        ] {
            let wire = format!(
                "POST / HTTP/1.1\r\n{fields}Expect: 100-continue\r\nContent-Length: 3\r\n\r\n"
            );
            assert!(matches!(
                RequestParser::new().feed(wire.as_bytes()),
                Err(HttpError::Parse(_))
            ));
        }
        assert!(
            RequestParser::new()
                .feed(b"GET / HTTP/1.0\r\n\r\n")
                .unwrap()
                .1
        );
        assert!(
            RequestParser::new()
                .feed(b"OPTIONS * HTTP/1.1\r\nHost:\r\n\r\n")
                .unwrap()
                .1
        );
    }

    #[test]
    fn opaque_fields_round_trip_in_fragmented_requests_and_responses() {
        let mut request = RequestParser::new();
        let mut response = ResponseParser::new();
        request
            .feed(b"GET / HTTP/1.1\r\nHost: example.test\r\n")
            .unwrap();
        response.feed(b"HTTP/1.1 200 OK\r\n").unwrap();
        for byte in b"X-Value: \xff\x80\t\r\nX-Value: \xef\xbf\xbd\r\nContent-Length: 0\r\n\r\n" {
            request.feed(std::slice::from_ref(byte)).unwrap();
            response.feed(std::slice::from_ref(byte)).unwrap();
        }
        let request = request.take_request().unwrap();
        let response = response.take_response().unwrap();
        for headers in [request.headers(), response.headers()] {
            assert!(headers
                .get_all("x-value")
                .iter()
                .map(http::HeaderValue::as_bytes)
                .eq([b"\xff\x80".as_slice(), b"\xef\xbf\xbd".as_slice()]));
        }
    }

    #[test]
    fn transfer_coding_preserves_opaque_quoted_parameters_on_304() {
        let wire = b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: custom; note=\"\xff\", chunked\r\n\r\n";
        let mut parser = ResponseParser::new();
        assert_eq!(parser.feed(wire).unwrap(), (wire.len(), true));
        let response = parser.take_response().unwrap();
        let value = response.headers()[http::header::TRANSFER_ENCODING].as_bytes();
        assert_eq!(value, b"custom; note=\"\xff\", chunked");
        let encoded = crate::h1::encoder::encode_response(&response).unwrap();
        assert!(encoded.windows(value.len()).any(|part| part == value));
    }

    #[test]
    fn request_target_preserves_encoded_hash_and_rejects_a_wire_fragment() {
        for target in ["/docs", "http://example.test/docs"] {
            for suffix in ["#part", "?q=x#part"] {
                let wire = format!("GET {target}{suffix} HTTP/1.1\r\nHost: example.test\r\n\r\n");
                assert!(RequestParser::new().feed(wire.as_bytes()).is_err());
            }
            let wire = format!("GET {target}%23part?q=%23 HTTP/1.1\r\nHost: example.test\r\n\r\n");
            let mut parser = RequestParser::new();
            assert!(parser.feed(wire.as_bytes()).unwrap().1);
            assert_eq!(
                parser
                    .take_request()
                    .unwrap()
                    .uri()
                    .path_and_query()
                    .unwrap()
                    .as_str(),
                "/docs%23part?q=%23"
            );
        }
    }

    #[test]
    fn reason_phrase_accepts_opaque_octets_and_rejects_controls() {
        let mut response = ResponseParser::new();
        assert!(response.feed(b"HTTP/1.1 204 ok\t\xff\r\n\r\n").unwrap().1);
        assert_eq!(response.take_response().unwrap().status(), 204);
        for control in [0, 0x1f, 0x7f] {
            let mut response = ResponseParser::new();
            response.feed(b"HTTP/1.1 204 ok").unwrap();
            assert!(response.feed(&[control, b'\r', b'\n']).is_err());
        }
    }

    fn chunked_response_error(body: &[u8]) -> HttpError {
        let mut message = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        message.extend_from_slice(body);
        ResponseParser::new().feed(&message).unwrap_err()
    }

    fn chunked_request_error(body: &[u8]) -> HttpError {
        let mut message =
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec();
        message.extend_from_slice(body);
        RequestParser::new().feed(&message).unwrap_err()
    }

    #[test]
    fn parse_simple_response() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let (consumed, complete) = parser.feed(data).unwrap();
        assert_eq!(consumed, data.len());
        assert!(complete);

        let resp = parser.take_response().unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.body(), b"hello");
    }

    #[test]
    fn raw_response_limit_rejects_declared_fixed_length_before_body_bytes() {
        let mut parser = ResponseParser::with_max_raw_response_body_size(4);
        let error = parser
            .feed(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n")
            .unwrap_err();

        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert!(parser.body.is_empty());
    }

    #[test]
    fn response_extraction_is_single_use_and_preserves_connection_metadata() {
        for (framing, body) in [
            ("Content-Length: 3\r\n\r\nabc", "abc"),
            (
                "Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
                "abc",
            ),
            ("\r\nabc", "abc"),
            ("Content-Length: 0\r\n\r\n", ""),
        ] {
            let mut parser = ResponseParser::new();
            let wire = format!("HTTP/1.1 200 OK\r\nKeep-Alive: max=5, timeout=10\r\n{framing}");
            parser.feed(wire.as_bytes()).unwrap();
            if !parser.is_complete() {
                assert!(parser.take_response().is_err());
                parser.signal_eof();
            }
            assert_eq!(parser.take_response().unwrap().body(), body.as_bytes());
            assert!(matches!(parser.take_response(), Err(HttpError::Parse(_))));
            assert!(parser.is_complete() && parser.is_head_complete());
            assert!(parser.keep_alive());
            assert_eq!(parser.keep_alive_max(), Some(5));
            assert_eq!(
                parser.keep_alive_timeout(),
                Some(std::time::Duration::from_secs(10))
            );
        }
    }

    #[test]
    fn incomplete_response_body_cannot_be_drained_to_restore_its_budget() {
        let mut parser = ResponseParser::with_max_raw_response_body_size(4);
        let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nab";

        assert_eq!(parser.feed(partial).unwrap(), (partial.len(), false));
        assert!(matches!(
            parser.take_response(),
            Err(HttpError::Parse(message))
                if message == "cannot take an incomplete HTTP response"
        ));
        assert_eq!(parser.feed(b"cd").unwrap(), (2, true));
        assert_eq!(parser.take_response().unwrap().body(), b"abcd");
    }

    #[test]
    fn raw_response_limit_counts_chunk_payloads_across_frames() {
        let mut parser = ResponseParser::with_max_raw_response_body_size(4);
        parser
            .feed(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n")
            .unwrap();
        let error = parser.feed(b"2\r\n").unwrap_err();

        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert_eq!(parser.body, b"abc");
    }

    #[test]
    fn raw_response_limit_bounds_close_delimited_bodies() {
        let mut parser = ResponseParser::with_max_raw_response_body_size(4);
        let error = parser.feed(b"HTTP/1.1 200 OK\r\n\r\nhello").unwrap_err();

        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert!(parser.body.is_empty());
    }

    #[test]
    fn raw_response_limit_accepts_the_exact_boundary_and_ignores_head_metadata() {
        let mut fixed = ResponseParser::with_max_raw_response_body_size(4);
        assert!(
            fixed
                .feed(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody")
                .unwrap()
                .1
        );
        assert_eq!(fixed.take_response().unwrap().body(), b"body");

        let mut head = ResponseParser::with_max_raw_response_body_size(0);
        assert!(
            head.feed_for_request_method(
                b"HTTP/1.1 200 OK\r\nContent-Length: 999\r\n\r\nnext",
                &http::Method::HEAD,
            )
            .unwrap()
            .1
        );
        assert!(head.take_response().unwrap().body().is_empty());
    }

    #[test]
    fn parse_chunked_response() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let (consumed, complete) = parser.feed(data).unwrap();
        assert_eq!(consumed, data.len());
        assert!(complete);

        let resp = parser.take_response().unwrap();
        assert_eq!(resp.body(), b"hello");
        assert!(!resp.headers().contains_key(http::header::TRANSFER_ENCODING));
        assert_eq!(resp.headers()[http::header::CONTENT_LENGTH], "5");
    }

    #[test]
    fn chunked_response_consumes_every_trailer_line_across_split_boundaries() {
        let message = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-One: 1\r\nX-Two: 2\r\n\r\n";

        for split in 0..=message.len() {
            let mut parser = ResponseParser::new();
            let (first_consumed, first_complete) = parser.feed(&message[..split]).unwrap();
            assert_eq!(first_consumed, split);
            assert_eq!(first_complete, split == message.len());

            if !first_complete {
                let (second_consumed, second_complete) = parser.feed(&message[split..]).unwrap();
                assert_eq!(second_consumed, message.len() - split);
                assert!(second_complete, "split at byte {split} did not complete");
            }
            assert_eq!(parser.take_response().unwrap().body(), b"hello");
        }

        let mut combined = message.to_vec();
        combined.extend_from_slice(b"unsolicited bytes");
        let mut parser = ResponseParser::new();
        let (consumed, complete) = parser.feed(&combined).unwrap();
        assert!(complete);
        assert_eq!(consumed, message.len());
    }

    #[test]
    fn transfer_encoding_rejects_unsupported_and_repeated_codings() {
        fn fields(values: &[&str]) -> http::HeaderMap {
            let mut headers = http::HeaderMap::new();
            for value in values {
                headers.append(http::header::TRANSFER_ENCODING, value.parse().unwrap());
            }
            headers
        }

        let unsupported = fields(&["gzip, chunked"]);
        assert!(matches!(
            parse_transfer_encoding(&unsupported, Framing::Request),
            Err(HttpError::UnsupportedTransferCoding { coding }) if coding == "gzip"
        ));

        let chunked_not_final = fields(&["chunked, gzip"]);
        assert!(matches!(
            parse_transfer_encoding(&chunked_not_final, Framing::Request),
            Err(HttpError::Parse(message)) if message.contains("must be the final")
        ));

        let repeated = fields(&["chunked", "chunked"]);
        assert!(matches!(
            parse_transfer_encoding(&repeated, Framing::Request),
            Err(HttpError::Parse(_))
        ));

        for value in [", chunked", "chunked,", ",, chunked,,"] {
            let headers = fields(&[value]);
            assert!(parse_transfer_encoding(&headers, Framing::Request).unwrap());
        }

        let excessive_empty = ",".repeat(super::super::MAX_EMPTY_TRANSFER_CODING_ELEMENTS + 1);
        let headers = fields(&[&excessive_empty]);
        assert!(matches!(
            parse_transfer_encoding(&headers, Framing::Request),
            Err(HttpError::Parse(_))
        ));

        for malformed in ["@@@", "chunked;", "chunked; bad name=value"] {
            let headers = fields(&[malformed]);
            assert!(matches!(
                parse_transfer_encoding(&headers, Framing::Request),
                Err(HttpError::Parse(_))
            ));
        }

        let quoted_comma = fields(&["gzip; note=\"a,b\", chunked"]);
        assert!(matches!(
            parse_transfer_encoding(&quoted_comma, Framing::Request),
            Err(HttpError::UnsupportedTransferCoding { coding }) if coding == "gzip"
        ));

        let parameterized_chunked = fields(&["chunked; extension=accepted"]);
        assert!(parse_transfer_encoding(&parameterized_chunked, Framing::Request).is_err());
        assert!(parse_transfer_encoding(&parameterized_chunked, Framing::Metadata).is_err());
    }

    #[test]
    fn malformed_transfer_codings_are_parse_errors_for_requests_and_responses() {
        for wire in [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: @@@\r\n\r\n".as_slice(),
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked;\r\n\r\n",
        ] {
            let error = if wire.starts_with(b"HTTP/") {
                ResponseParser::new().feed(wire).unwrap_err()
            } else {
                RequestParser::new().feed(wire).unwrap_err()
            };
            assert!(matches!(error, HttpError::Parse(_)));
        }
    }

    #[test]
    fn body_messages_tolerate_bounded_empty_transfer_coding_elements() {
        for wire in [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: , chunked,\r\n\r\n0\r\n\r\n".as_slice(),
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: ,,chunked,\r\n\r\n0\r\n\r\n",
        ] {
            if wire.starts_with(b"HTTP/") {
                let mut parser = ResponseParser::new();
                assert!(parser.feed(wire).unwrap().1);
            } else {
                let mut parser = RequestParser::new();
                assert!(parser.feed(wire).unwrap().1);
            }
        }
    }

    #[test]
    fn empty_transfer_encoding_fields_fail_closed_at_every_split() {
        for wire in [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: , ,\r\nContent-Length: 0\r\n\r\n".as_slice(),
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding:\r\nContent-Length: 0\r\n\r\n",
        ] {
            for split in 0..=wire.len() {
                let error = if wire.starts_with(b"HTTP/") {
                    let mut parser = ResponseParser::new();
                    match parser.feed(&wire[..split]) {
                        Err(error) => error,
                        Ok(_) => parser.feed(&wire[split..]).unwrap_err(),
                    }
                } else {
                    let mut parser = RequestParser::new();
                    match parser.feed(&wire[..split]) {
                        Err(error) => error,
                        Ok(_) => parser.feed(&wire[split..]).unwrap_err(),
                    }
                };
                assert!(matches!(error, HttpError::Parse(_)), "split at {split}");
            }
        }

        for wire in [
            b"HTTP/1.1 204 No Content\r\nTransfer-Encoding:\r\n\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: ,\r\n\r\n",
        ] {
            let mut parser = ResponseParser::new();
            assert!(parser.feed_without_body(wire).is_err());
        }
    }

    #[test]
    fn response_rejects_unsupported_transfer_coding_chain() {
        let mut parser = ResponseParser::new();
        let data =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        assert!(matches!(
            parser.feed(data),
            Err(HttpError::UnsupportedTransferCoding { coding }) if coding == "gzip"
        ));
    }

    #[test]
    fn parse_no_body_204() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 204 No Content\r\n\r\n";
        let (_, complete) = parser.feed(data).unwrap();
        assert!(complete);

        let resp = parser.take_response().unwrap();
        assert_eq!(resp.status(), 204);
        assert!(resp.body().is_empty());
    }

    #[test]
    fn reset_content_uses_ordinary_framing_but_rejects_content_at_every_split() {
        for valid in [
            b"HTTP/1.1 205 Reset Content\r\nContent-Length: 0\r\n\r\nnext".as_slice(),
            b"HTTP/1.1 205 Reset Content\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\nnext",
        ] {
            let message_len = valid.len() - b"next".len();
            for split in 0..=valid.len() {
                let mut parser = ResponseParser::new();
                let (consumed, complete) = parser.feed(&valid[..split]).unwrap();
                if complete {
                    assert_eq!(consumed, message_len);
                } else {
                    let (second_consumed, second_complete) = parser.feed(&valid[split..]).unwrap();
                    assert!(second_complete, "split at {split}");
                    assert_eq!(split + second_consumed, message_len);
                }
                assert!(parser.take_response().unwrap().body().is_empty());
            }
        }

        let close_delimited = b"HTTP/1.1 205 Reset Content\r\nConnection: close\r\n\r\n";
        let mut parser = ResponseParser::new();
        assert_eq!(
            parser.feed(close_delimited).unwrap(),
            (close_delimited.len(), false)
        );
        parser.signal_eof();
        assert!(parser.is_complete());
        assert!(parser.take_response().unwrap().body().is_empty());

        for wire in [
            b"HTTP/1.1 205 Reset Content\r\nContent-Length: 1\r\n\r\nx".as_slice(),
            b"HTTP/1.1 205 Reset Content\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n",
        ] {
            for split in 0..=wire.len() {
                let mut parser = ResponseParser::new();
                let error = match parser.feed(&wire[..split]) {
                    Err(error) => error,
                    Ok(_) => parser.feed(&wire[split..]).unwrap_err(),
                };
                assert!(matches!(error, HttpError::Parse(_)), "split at {split}");
            }
        }

        let delayed_content = b"HTTP/1.1 205 Reset Content\r\n\r\n";
        let mut parser = ResponseParser::new();
        assert_eq!(
            parser.feed(delayed_content).unwrap(),
            (delayed_content.len(), false)
        );
        assert!(matches!(parser.feed(b"x"), Err(HttpError::Parse(_))));
    }

    #[test]
    fn head_and_not_modified_responses_preserve_legal_transfer_encoding_metadata() {
        let head_wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\nnext response";
        let mut head = ResponseParser::new();
        let (consumed, complete) = head.feed_without_body(head_wire).unwrap();
        assert!(complete);
        assert_eq!(consumed, head_wire.len() - b"next response".len());
        assert_eq!(
            head.take_response().unwrap().headers()[http::header::TRANSFER_ENCODING],
            "gzip, chunked"
        );

        let mut not_modified = ResponseParser::new();
        let wire =
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: custom; level=fast, chunked\r\n\r\n";
        assert!(not_modified.feed(wire).unwrap().1);
        assert_eq!(
            not_modified.take_response().unwrap().headers()[http::header::TRANSFER_ENCODING],
            "custom; level=fast, chunked"
        );

        for wire in [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nnext response".as_slice(),
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: gzip\r\n\r\n",
        ] {
            let mut parser = ResponseParser::new();
            let (_, complete) = if wire.starts_with(b"HTTP/1.1 200") {
                parser.feed_without_body(wire).unwrap()
            } else {
                parser.feed(wire).unwrap()
            };
            assert!(complete);
            assert_eq!(
                parser.take_response().unwrap().headers()[http::header::TRANSFER_ENCODING],
                "gzip"
            );
        }

        for wire in [
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: chunked, gzip\r\n\r\n".as_slice(),
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: gzip, chunked\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"HTTP/1.1 304 Not Modified\r\nTransfer-Encoding: gzip\r\nContent-Length: 9\r\n\r\n",
        ] {
            for split in 0..=wire.len() {
                let mut parser = ResponseParser::new();
                let error = match parser.feed(&wire[..split]) {
                    Err(error) => error,
                    Ok(_) => parser.feed(&wire[split..]).unwrap_err(),
                };
                assert!(matches!(error, HttpError::Parse(_)), "split at {split}");
            }
        }

        let head_conflict =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\nContent-Length: 9\r\n\r\n";
        for split in 0..=head_conflict.len() {
            let mut parser = ResponseParser::new();
            let error = match parser.feed_without_body(&head_conflict[..split]) {
                Err(error) => error,
                Ok(_) => parser
                    .feed_without_body(&head_conflict[split..])
                    .unwrap_err(),
            };
            assert!(matches!(error, HttpError::Parse(_)), "split at {split}");
        }
    }

    #[test]
    fn informational_and_no_content_responses_reject_framing_headers() {
        for status in [
            "100 Continue",
            "101 Switching Protocols",
            "103 Early Hints",
            "204 No Content",
        ] {
            for framing_header in [
                "Transfer-Encoding: chunked",
                "Transfer-Encoding: gzip",
                "Transfer-Encoding: gzip, chunked",
                "Content-Length: 4",
            ] {
                let wire = format!("HTTP/1.1 {status}\r\n{framing_header}\r\n\r\nnext");
                for split in 0..=wire.len() {
                    let mut parser = ResponseParser::new();
                    let error = match parser.feed(&wire.as_bytes()[..split]) {
                        Err(error) => error,
                        Ok(_) => parser.feed(&wire.as_bytes()[split..]).unwrap_err(),
                    };
                    assert!(matches!(error, HttpError::Parse(_)), "split at {split}");

                    let mut head_parser = ResponseParser::new();
                    let head_error = match head_parser.feed_without_body(&wire.as_bytes()[..split])
                    {
                        Err(error) => error,
                        Ok(_) => head_parser
                            .feed_without_body(&wire.as_bytes()[split..])
                            .unwrap_err(),
                    };
                    assert!(
                        matches!(head_error, HttpError::Parse(_)),
                        "HEAD split at {split}"
                    );
                }
            }
        }
    }

    #[test]
    fn successful_connect_stops_at_the_header_boundary() {
        for version in ["HTTP/1.0", "HTTP/1.1"] {
            for framing in [
                "",
                "Content-Length: 999\r\n",
                "Transfer-Encoding: gzip\r\n",
                "Content-Length: 999\r\nTransfer-Encoding: chunked\r\n",
            ] {
                let head = format!("{version} 200 Connection Established\r\n{framing}\r\n");
                let mut wire = head.as_bytes().to_vec();
                wire.extend_from_slice(b"tunneled protocol bytes");

                for proxy in [false, true] {
                    for split in 0..=wire.len() {
                        let mut parser = ResponseParser::new();
                        let mut feed = |part: &[u8]| {
                            if proxy {
                                parser.feed_connect_tunnel_response(part)
                            } else {
                                parser.feed_for_request_method(part, &http::Method::CONNECT)
                            }
                            .unwrap()
                        };
                        let (first, complete) = feed(&wire[..split]);
                        let (rest, complete) = if complete {
                            (0, true)
                        } else {
                            feed(&wire[split..])
                        };
                        assert_eq!(
                            (first + rest, complete),
                            (head.len(), true),
                            "{version}, proxy={proxy}, framing {framing:?}, split at {split}"
                        );
                        let response = parser.take_response().unwrap();
                        assert_eq!(response.status(), 200);
                        assert!(response.body().is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn unsuccessful_connect_uses_ordinary_response_framing() {
        let wire = b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 5\r\n\r\nerror";
        for split in 0..=wire.len() {
            let mut parser = ResponseParser::new();
            let (first_consumed, first_complete) = parser
                .feed_for_request_method(&wire[..split], &http::Method::CONNECT)
                .unwrap();
            let (total_consumed, complete) = if first_complete {
                (first_consumed, true)
            } else {
                let (consumed, complete) = parser
                    .feed_for_request_method(&wire[split..], &http::Method::CONNECT)
                    .unwrap();
                (first_consumed + consumed, complete)
            };
            assert!(complete, "split at {split}");
            assert_eq!(total_consumed, wire.len(), "split at {split}");
            assert_eq!(parser.take_response().unwrap().body(), b"error");
        }
    }

    #[test]
    fn parse_incremental_feed() {
        let mut parser = ResponseParser::new();

        let (_, complete) = parser.feed(b"HTTP/1.1 200 OK\r\n").unwrap();
        assert!(!complete);

        let (_, complete) = parser.feed(b"Content-Length: 3\r\n\r\n").unwrap();
        assert!(!complete);

        let (_, complete) = parser.feed(b"abc").unwrap();
        assert!(complete);

        let resp = parser.take_response().unwrap();
        assert_eq!(resp.body(), b"abc");
    }

    #[test]
    fn parse_simple_request() {
        let mut parser = RequestParser::new();
        let data = b"GET /index.html HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let (consumed, complete) = parser.feed(data).unwrap();
        assert_eq!(consumed, data.len());
        assert!(complete);

        let req = parser.take_request().unwrap();
        assert_eq!(req.method(), http::Method::GET);
        assert_eq!(req.uri(), "/index.html");
        assert_eq!(
            req.headers().get("Host").unwrap().to_str().unwrap(),
            "example.com"
        );
    }

    #[test]
    fn request_ignores_one_leading_empty_line_but_rejects_two() {
        let wire = b"\r\nGET /index.html HTTP/1.1\r\nHost: example.com\r\n\r\n";
        for split in 0..=wire.len() {
            let mut parser = RequestParser::new();
            let (_, first_complete) = parser.feed(&wire[..split]).unwrap();
            let complete = if first_complete {
                true
            } else {
                parser.feed(&wire[split..]).unwrap().1
            };
            assert!(complete, "split at byte {split} did not complete");
            assert_eq!(parser.take_request().unwrap().uri().path(), "/index.html");
        }

        let mut parser = RequestParser::new();
        assert!(parser
            .feed(b"\r\n\r\nGET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .is_err());
    }

    #[test]
    fn parse_post_with_body() {
        let mut parser = RequestParser::new();
        let data = b"POST /api HTTP/1.1\r\nHost: example.test\r\nContent-Length: 13\r\n\r\n{\"key\":\"val\"}";
        let (_, complete) = parser.feed(data).unwrap();
        assert!(complete);

        let req = parser.take_request().unwrap();
        assert_eq!(req.method(), http::Method::POST);
        assert_eq!(req.body(), b"{\"key\":\"val\"}");
    }

    #[test]
    fn parse_chunked_request_normalizes_framing_headers() {
        let mut parser = RequestParser::new();
        let data =
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let (consumed, complete) = parser.feed(data).unwrap();
        assert_eq!(consumed, data.len());
        assert!(complete);

        let req = parser.take_request().unwrap();
        assert_eq!(req.method(), http::Method::POST);
        assert_eq!(req.body(), b"hello");
        assert!(!req.headers().contains_key(http::header::TRANSFER_ENCODING));
        assert_eq!(req.headers()[http::header::CONTENT_LENGTH], "5");
    }

    #[test]
    fn request_rejects_unsupported_transfer_coding_chain() {
        let mut parser = RequestParser::new();
        let data =
            b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: gzip, chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        assert!(matches!(
            parser.feed(data),
            Err(HttpError::UnsupportedTransferCoding { coding }) if coding == "gzip"
        ));
    }

    #[test]
    fn chunked_request_consumes_every_trailer_line_across_split_boundaries() {
        let message = b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-One: 1\r\nX-Two: 2\r\n\r\n";

        for split in 0..=message.len() {
            let mut parser = RequestParser::new();
            let (first_consumed, first_complete) = parser.feed(&message[..split]).unwrap();
            assert_eq!(first_consumed, split);
            assert_eq!(first_complete, split == message.len());

            if !first_complete {
                let (second_consumed, second_complete) = parser.feed(&message[split..]).unwrap();
                assert_eq!(second_consumed, message.len() - split);
                assert!(second_complete, "split at byte {split} did not complete");
            }
            assert_eq!(parser.take_request().unwrap().body(), b"hello");
        }
    }

    #[test]
    fn chunk_framing_requires_crlf_and_an_unsigned_hexadecimal_size() {
        let malformed: &[&[u8]] = &[
            b"5\nhello\r\n0\r\n\r\n",
            b"5\r\nhello\n0\r\n\r\n",
            b"5\r\nhello\r\n0\n\n",
            b"5\r\nhello\r\n0\r\nX-One: 1\n\r\n",
            b"5\rX\r\nhello\r\n0\r\n\r\n",
            b"0\r\nX-One: 1\rX-Two: 2\r\n\r\n",
            b"+5\r\nhello\r\n0\r\n\r\n",
            b" 5\r\nhello\r\n0\r\n\r\n",
        ];

        for body in malformed {
            assert!(matches!(
                chunked_response_error(body),
                HttpError::InvalidChunkEncoding
            ));
            assert!(matches!(
                chunked_request_error(body),
                HttpError::InvalidChunkEncoding
            ));
        }
    }

    #[test]
    fn malformed_chunk_terminators_and_trailers_fail_closed_for_both_parsers() {
        let malformed: &[&[u8]] = &[
            b"5\r\nhelloX",
            b"5\r\nhello\rX",
            b"5; bad name=value\r\nhello\r\n0\r\n\r\n",
            b"5;name=\r\nhello\r\n0\r\n\r\n",
            b"5;name=\"unterminated\r\nhello\r\n0\r\n\r\n",
            b"0\r\nX-One 1\r\n\r\n",
            b"0\r\n: value\r\n\r\n",
            b"0\r\nBad Name: value\r\n\r\n",
            b"0\r\nX-One : value\r\n\r\n",
            b"0\r\nX-Control: \x01\r\n\r\n",
        ];

        for body in malformed {
            assert!(matches!(
                chunked_response_error(body),
                HttpError::InvalidChunkEncoding
            ));
            assert!(matches!(
                chunked_request_error(body),
                HttpError::InvalidChunkEncoding
            ));
        }
    }

    #[test]
    fn transfer_encoding_and_content_length_conflicts_fail_at_every_split() {
        let response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let request = b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n";

        for split in 0..=response.len() {
            let mut parser = ResponseParser::new();
            let error = match parser.feed(&response[..split]) {
                Err(error) => error,
                Ok(_) => parser.feed(&response[split..]).unwrap_err(),
            };
            assert!(
                matches!(error, HttpError::Parse(message) if message.contains("cannot be combined")),
                "response split at {split} did not reject the framing conflict"
            );
        }

        for split in 0..=request.len() {
            let mut parser = RequestParser::new();
            let error = match parser.feed(&request[..split]) {
                Err(error) => error,
                Ok(_) => parser.feed(&request[split..]).unwrap_err(),
            };
            assert!(
                matches!(error, HttpError::Parse(message) if message.contains("cannot be combined")),
                "request split at {split} did not reject the framing conflict"
            );
        }
    }

    #[test]
    fn request_rejects_unsupported_transfer_coding() {
        let mut parser = RequestParser::new();
        let error = parser
            .feed(b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: gzip\r\n\r\n")
            .unwrap_err();
        assert!(matches!(error, HttpError::Parse(_)));
    }

    #[test]
    fn header_field_names_reject_whitespace_before_the_colon() {
        let mut response = ResponseParser::new();
        assert!(matches!(
            response.feed(b"HTTP/1.1 200 OK\r\nContent-Length : 0\r\n\r\n"),
            Err(HttpError::Parse(message)) if message.contains("header field name")
        ));

        let mut request = RequestParser::new();
        assert!(matches!(
            request.feed(b"GET / HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding : chunked\r\n\r\n0\r\n\r\n"),
            Err(HttpError::Parse(message)) if message.contains("header field name")
        ));
    }

    #[test]
    fn oversized_chunk_trailer_sections_fail_closed_for_both_parsers() {
        let mut body = b"0\r\nX-Big: ".to_vec();
        body.extend(std::iter::repeat_n(b'a', MAX_TRAILER_SECTION_SIZE));
        body.extend_from_slice(b"\r\n\r\n");

        assert!(matches!(
            chunked_response_error(&body),
            HttpError::HeaderTooLarge
        ));
        assert!(matches!(
            chunked_request_error(&body),
            HttpError::HeaderTooLarge
        ));
    }

    #[test]
    fn header_and_trailer_sections_have_independent_limits() {
        let header_padding = "a".repeat(4_000);
        let trailer_padding = "b".repeat(5_000);
        let response = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Pad: {header_padding}\r\n\r\n0\r\nX-Trailer: {trailer_padding}\r\n\r\n"
        );
        let request = format!(
            "POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\nX-Pad: {header_padding}\r\n\r\n0\r\nX-Trailer: {trailer_padding}\r\n\r\n"
        );

        assert!(ResponseParser::new().feed(response.as_bytes()).unwrap().1);
        assert!(RequestParser::new().feed(request.as_bytes()).unwrap().1);
    }

    #[test]
    fn header_too_large() {
        let mut parser = RequestParser::new();
        let huge_line = format!(
            "GET / HTTP/1.1\r\nHost: example.test\r\nX-Big: {}\r\n\r\n",
            "A".repeat(MAX_HEADER_SIZE)
        );
        let result = parser.feed(huge_line.as_bytes());
        assert!(matches!(result, Err(HttpError::HeaderTooLarge)));
    }

    #[test]
    fn keep_alive_http11() {
        let mut parser = ResponseParser::new();
        parser
            .feed(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        assert!(parser.keep_alive());
    }

    #[test]
    fn keep_alive_close() {
        for connection_headers in [
            "Connection: close\r\n",
            "Connection: keep-alive, close\r\n",
            "Connection: keep-alive\r\nConnection: close\r\n",
        ] {
            let mut parser = ResponseParser::new();
            let message =
                format!("HTTP/1.1 200 OK\r\n{connection_headers}Content-Length: 0\r\n\r\n");
            parser.feed(message.as_bytes()).unwrap();
            assert!(!parser.keep_alive());
        }
    }

    #[test]
    fn request_connection_close_token_disables_keep_alive() {
        let mut parser = RequestParser::new();
        parser
            .feed(b"GET / HTTP/1.1\r\nHost: example.test\r\nConnection: upgrade, close\r\n\r\n")
            .unwrap();
        assert!(!parser.keep_alive());
    }

    #[test]
    fn response_rejects_bare_lf_framing() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 200 OK\nContent-Length: 5\n\nhello";
        assert!(matches!(parser.feed(data), Err(HttpError::Parse(_))));
    }

    #[test]
    fn response_rejects_embedded_lf_and_malformed_status_at_every_split() {
        let malformed: &[&[u8]] = &[
            b"HTTP/1.1 200 OK\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 099 Invalid\r\n\r\n",
            b"HTTP/1.1 600 Invalid\r\n\r\n",
            b"HTTP/1.1 2000 Invalid\r\n\r\n",
            b"HTTP/1.1 200X\r\n\r\n",
        ];

        for message in malformed {
            for split in 0..=message.len() {
                let mut parser = ResponseParser::new();
                let error = match parser.feed(&message[..split]) {
                    Err(error) => error,
                    Ok(_) => parser.feed(&message[split..]).unwrap_err(),
                };
                assert!(
                    matches!(error, HttpError::Parse(_)),
                    "split at {split} accepted malformed response {message:?}"
                );
            }
        }
    }

    #[test]
    fn response_accepts_an_empty_reason_phrase_without_a_trailing_space() {
        let message = b"HTTP/1.1 200\r\nContent-Length: 0\r\n\r\n";
        for split in 0..=message.len() {
            let mut parser = ResponseParser::new();
            let (_, first_complete) = parser.feed(&message[..split]).unwrap();
            if !first_complete {
                let (_, complete) = parser.feed(&message[split..]).unwrap();
                assert!(complete, "split at {split} did not complete");
            }
            assert_eq!(parser.take_response().unwrap().status(), 200);
        }
    }

    #[test]
    fn request_rejects_bare_lf_framing() {
        let mut parser = RequestParser::new();
        let data = b"GET /index.html HTTP/1.1\nHost: example.com\n\n";
        assert!(matches!(parser.feed(data), Err(HttpError::Parse(_))));
    }

    #[test]
    fn chunked_message_rejects_bare_lf_from_the_start_line() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 200 OK\nTransfer-Encoding: chunked\n\n5\nhello\n0\n\n";
        assert!(matches!(parser.feed(data), Err(HttpError::Parse(_))));
    }

    #[test]
    fn response_rejects_invalid_version_byte() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.9 200 OK\r\nContent-Length: 0\r\n\r\n";
        let result = parser.feed(data);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HttpError::Parse(msg) if msg.contains("unsupported HTTP version")));
    }

    #[test]
    fn http10_rejects_transfer_encoding_even_as_response_metadata() {
        for (method, status) in [
            (http::Method::HEAD, "200 OK"),
            (http::Method::GET, "304 Not Modified"),
        ] {
            let wire = format!(
                "HTTP/1.0 {status}\r\nConnection: keep-alive\r\nTransfer-Encoding: chunked\r\n\r\n"
            );
            let mut parser = ResponseParser::new();
            assert!(
                matches!(parser.feed_for_request_method(wire.as_bytes(), &method),
                Err(HttpError::Parse(reason)) if reason.contains("HTTP/1.0"))
            );
            assert!(parser.feed(b"").is_err());
        }
    }

    #[test]
    fn response_accepts_http10() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (_, complete) = parser.feed(data).unwrap();
        assert!(complete);
        let resp = parser.take_response().unwrap();
        assert_eq!(resp.version(), http::Version::HTTP_10);
    }

    #[test]
    fn request_rejects_invalid_version_byte() {
        for version in ["HTTP/1.2", "HTTP/1.", "HTTP/1.1extra"] {
            let mut parser = RequestParser::new();
            let message = format!("GET / {version}\r\nHost: x\r\n\r\n");
            let error = parser.feed(message.as_bytes()).unwrap_err();
            assert!(matches!(error, HttpError::Parse(message) if message.contains("unsupported")));
        }
    }

    #[test]
    fn request_accepts_http10() {
        let mut parser = RequestParser::new();
        let data = b"GET / HTTP/1.0\r\nHost: x\r\n\r\n";
        let (_, complete) = parser.feed(data).unwrap();
        assert!(complete);
        let req = parser.take_request().unwrap();
        assert_eq!(req.version(), http::Version::HTTP_10);
    }

    #[test]
    fn response_rejects_invalid_content_length() {
        for value in ["abc", "+5", "-1", ""] {
            let mut parser = ResponseParser::new();
            let message = format!("HTTP/1.1 200 OK\r\nContent-Length: {value}\r\n\r\n");
            assert!(
                matches!(parser.feed(message.as_bytes()), Err(HttpError::Parse(msg)) if msg.contains("invalid Content-Length"))
            );
        }
    }

    #[test]
    fn request_rejects_invalid_content_length() {
        for value in ["abc", "+5", "-1", ""] {
            let mut parser = RequestParser::new();
            let message =
                format!("POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: {value}\r\n\r\n");
            assert!(
                matches!(parser.feed(message.as_bytes()), Err(HttpError::Parse(msg)) if msg.contains("invalid Content-Length"))
            );
        }
    }

    #[test]
    fn response_rejects_conflicting_duplicate_content_length_headers() {
        let mut parser = ResponseParser::new();
        let result =
            parser.feed(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 10\r\n\r\nhello");
        assert!(
            matches!(result, Err(HttpError::Parse(msg)) if msg.contains("conflicting Content-Length"))
        );
    }

    #[test]
    fn request_rejects_conflicting_duplicate_content_length_headers() {
        let mut parser = RequestParser::new();
        let result =
            parser.feed(b"POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\nContent-Length: 10\r\n\r\n");
        assert!(
            matches!(result, Err(HttpError::Parse(msg)) if msg.contains("conflicting Content-Length"))
        );
    }

    #[test]
    fn response_accepts_matching_duplicate_content_length_headers() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
        let (_, complete) = parser.feed(data).unwrap();
        assert!(complete);

        let resp = parser.take_response().unwrap();
        assert_eq!(resp.body(), b"hello");
    }

    #[test]
    fn response_accepts_matching_comma_separated_content_length_values() {
        let mut parser = ResponseParser::new();
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n\r\nhello";
        let (_, complete) = parser.feed(data).unwrap();
        assert!(complete);

        let resp = parser.take_response().unwrap();
        assert_eq!(resp.body(), b"hello");
    }

    #[test]
    fn keep_alive_max_parsed() {
        let mut parser = ResponseParser::new();
        parser
            .feed(b"HTTP/1.1 200 OK\r\nKeep-Alive: timeout=5, max=100\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        assert_eq!(parser.keep_alive_max(), Some(100));
    }

    #[test]
    fn keep_alive_max_missing() {
        let mut parser = ResponseParser::new();
        parser
            .feed(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        assert_eq!(parser.keep_alive_max(), None);
    }

    #[test]
    fn keep_alive_max_only() {
        let mut parser = ResponseParser::new();
        parser
            .feed(b"HTTP/1.1 200 OK\r\nKeep-Alive: max=50\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        assert_eq!(parser.keep_alive_max(), Some(50));
    }

    #[test]
    fn keep_alive_max_spaces_around_equals() {
        let mut parser = ResponseParser::new();
        parser
            .feed(
                b"HTTP/1.1 200 OK\r\nKeep-Alive: timeout=5, max = 100\r\nContent-Length: 0\r\n\r\n",
            )
            .unwrap();
        assert_eq!(parser.keep_alive_max(), Some(100));
    }

    #[test]
    fn keep_alive_max_case_insensitive() {
        let mut parser = ResponseParser::new();
        parser
            .feed(b"HTTP/1.1 200 OK\r\nKeep-Alive: MAX=75\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        assert_eq!(parser.keep_alive_max(), Some(75));
    }

    #[test]
    fn parser_1xx_consumed_bytes_correct() {
        // Simulate 100 Continue + 200 OK in the same buffer
        let data = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

        let mut parser = ResponseParser::new();
        let (consumed, complete) = parser.feed(data).unwrap();

        // Parser completes at the 100 boundary
        assert!(complete);
        let resp = parser.take_response().unwrap();
        assert_eq!(resp.status(), 100);
        assert!(resp.body().is_empty());

        // Remaining bytes should parse as the 200 response
        assert!(consumed < data.len());
        let mut parser2 = ResponseParser::new();
        let (consumed2, complete2) = parser2.feed(&data[consumed..]).unwrap();
        assert!(complete2);
        assert_eq!(consumed2, data.len() - consumed);

        let resp2 = parser2.take_response().unwrap();
        assert_eq!(resp2.status(), 200);
        assert_eq!(resp2.body(), b"ok");
    }

    #[test]
    fn chunk_size_line_too_long_rejected() {
        let mut parser = ResponseParser::new();
        parser
            .feed(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        // Feed a chunk-size line that exceeds the limit
        let huge_line = "A".repeat(MAX_CHUNK_SIZE_LINE + 10);
        let result = parser.feed(huge_line.as_bytes());
        assert!(matches!(result, Err(HttpError::InvalidChunkEncoding)));
    }

    #[test]
    fn request_content_length_over_limit_fails_before_any_payload_byte() {
        let mut parser = RequestParser::with_max_raw_request_body_size(4);
        // The header section alone must trigger the rejection: no payload
        // byte is offered to the parser.
        let result = parser
            .feed(b"POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\n\r\n");
        assert!(matches!(
            result,
            Err(HttpError::RawRequestBodyTooLarge { limit: 4 })
        ));
    }

    #[test]
    fn request_fixed_body_at_exact_limit_is_accepted() {
        let mut parser = RequestParser::with_max_raw_request_body_size(4);
        let (_, complete) = parser
            .feed(b"POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: 4\r\n\r\nwxyz")
            .unwrap();
        assert!(complete);
        let request = parser.take_request().unwrap();
        assert_eq!(request.body(), b"wxyz");
    }

    #[test]
    fn request_chunked_accumulation_is_bounded_at_each_declared_chunk() {
        let mut parser = RequestParser::with_max_raw_request_body_size(4);
        parser
            .feed(b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        parser.feed(b"3\r\nabc\r\n").unwrap();
        // The second declared chunk exceeds the remaining allowance; the
        // rejection happens at its size line, before its data bytes.
        let result = parser.feed(b"2\r\n");
        assert!(matches!(
            result,
            Err(HttpError::RawRequestBodyTooLarge { limit: 4 })
        ));
    }

    #[test]
    fn request_chunked_body_at_exact_limit_is_accepted_and_normalized() {
        let mut parser = RequestParser::with_max_raw_request_body_size(4);
        let (_, complete) = parser
            .feed(b"POST /upload HTTP/1.1\r\nHost: example.test\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n1\r\nd\r\n0\r\n\r\n")
            .unwrap();
        assert!(complete);
        let request = parser.take_request().unwrap();
        assert_eq!(request.body(), b"abcd");
        assert_eq!(
            request
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("4")
        );
    }

    #[test]
    fn request_parser_reset_preserves_the_configured_body_ceiling() {
        let mut parser = RequestParser::with_max_raw_request_body_size(4);
        let (_, complete) = parser
            .feed(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        assert!(complete);
        parser.take_request().unwrap();
        parser.reset();

        let result = parser
            .feed(b"POST /upload HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\n\r\n");
        assert!(matches!(
            result,
            Err(HttpError::RawRequestBodyTooLarge { limit: 4 })
        ));
    }
}
