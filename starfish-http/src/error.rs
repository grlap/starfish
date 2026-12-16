//! HTTP error types.
//!
//! [`HttpError`] and [`ContentDecodingError`] cover failures from both
//! HTTP/1.1 and HTTP/3 paths, including I/O, TLS, QUIC transport, parsing,
//! typed HTTP/3 connection/local-stream failures, peer stream resets with
//! preserved application codes, structured cleanup/primary failure chains
//! with retained outbound request identities when explicit retry is possible,
//! sticky deferred-cleanup terminal failures with their original error source,
//! QPACK, and independent response body, HTTP/1 and HTTP/3 framing, and decoded-output
//! resource-policy errors.

use std::fmt;

use crate::content_coding::ContentCoding;

/// Failure while interpreting Content-Encoding metadata or decoding a body.
#[derive(Debug)]
#[non_exhaustive]
pub enum ContentDecodingError {
    /// Content-Encoding metadata is not valid for decoding.
    InvalidMetadata(String),
    /// The peer selected a content coding that Starfish does not support.
    UnsupportedEncoding(String),
    /// A supported coding used a non-standard extension that Starfish rejects.
    UnsupportedExtension {
        /// Codec whose extension was rejected.
        encoding: ContentCoding,
        /// Stable extension name suitable for diagnostics.
        extension: String,
    },
    /// A supported codec rejected or could not finish the encoded stream.
    Decoder {
        /// Codec that failed.
        encoding: ContentCoding,
        /// Underlying decoder error, retained for programmatic inspection.
        source: std::io::Error,
    },
    /// A local allocation or bookkeeping operation failed.
    Resource(std::io::Error),
    /// A decoding failure could not be attributed to a specific codec.
    Other(std::io::Error),
}

impl fmt::Display for ContentDecodingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMetadata(message) => write!(f, "invalid metadata: {message}"),
            Self::UnsupportedEncoding(encoding) => {
                write!(f, "unsupported content-encoding: {encoding}")
            }
            Self::UnsupportedExtension {
                encoding,
                extension,
            } => write!(f, "unsupported {encoding} extension: {extension}"),
            Self::Decoder { encoding, source } => {
                write!(f, "{encoding} decode failed: {source}")
            }
            Self::Resource(source) => write!(f, "resource failure: {source}"),
            Self::Other(source) => source.fmt(f),
        }
    }
}

impl std::error::Error for ContentDecodingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decoder { source, .. } | Self::Resource(source) | Self::Other(source) => {
                Some(source)
            }
            Self::InvalidMetadata(_)
            | Self::UnsupportedEncoding(_)
            | Self::UnsupportedExtension { .. } => None,
        }
    }
}

/// Unified error type for the HTTP crate.
///
/// This enum is non-exhaustive so protocol and resource-policy errors can be
/// added without breaking downstream exhaustive matches.
#[derive(Debug)]
#[non_exhaustive]
pub enum HttpError {
    /// Underlying I/O error.
    Io(std::io::Error),
    /// TLS error from `starfish-tls`.
    Tls(starfish_tls::error::TlsError),
    /// QUIC transport error.
    Quic(starfish_quic::QuicError),
    /// Cleanup failed while handling an earlier operation failure.
    ///
    /// The cleanup failure is reported first, while classification preserves
    /// both causes: cleanup-specific classifications take precedence and fall
    /// back to the primary operation when cleanup has no value for that query.
    /// If either branch requires an HTTP/3 connection close, that
    /// connection-wide classification suppresses any stream-reset
    /// classification from the other branch.
    /// [`std::error::Error::source`] exposes the cleanup failure; callers can
    /// inspect both branches through [`HttpError::cleanup_cause`] and
    /// [`HttpError::primary_cause`].
    Cleanup {
        /// Failure produced by transport or protocol cleanup.
        cleanup: Box<HttpError>,
        /// Earlier operation failure that made cleanup necessary.
        primary: Box<HttpError>,
    },
    /// An outbound request failed after allocating a stream, and retryable
    /// cleanup retained that stream for explicit abandonment.
    ///
    /// [`Self::cleanup_cause`] and [`Self::primary_cause`] expose the same
    /// structural branches as [`Self::Cleanup`].
    RequestCleanup {
        /// Request stream that remains available to `abandon_request`.
        stream_id: u64,
        /// Retryable cleanup refusal that left the stream untouched.
        cleanup: Box<HttpError>,
        /// Earlier request send operation failure.
        primary: Box<HttpError>,
    },
    /// Deferred cleanup could not complete safely and terminalized the
    /// connection.
    ///
    /// Unlike [`Self::Cleanup`], there is no earlier synchronous operation
    /// available to pair with this asynchronously published failure. `cause`
    /// is the original cleanup failure and is exposed through
    /// [`std::error::Error::source`].
    DeferredCleanupTerminal {
        /// Original QUIC or protocol cleanup failure.
        cause: Box<HttpError>,
    },
    /// Malformed request or response (parse failure).
    Parse(String),
    /// A peer violation that requires terminating the HTTP/3 connection.
    H3Connection {
        /// RFC 9114 application error code sent in QUIC CONNECTION_CLOSE.
        code: u64,
        /// Human-readable protocol diagnostic.
        message: String,
    },
    /// A stream-scoped HTTP/3 failure associated with one request or push stream.
    ///
    /// This includes message violations and locally selected receive
    /// cancellation codes that may be reused for `RESET_STREAM` or
    /// `STOP_SENDING` cleanup. Peer-selected reset codes use
    /// [`Self::H3PeerStreamReset`] instead and are never reflected automatically.
    H3Stream {
        /// HTTP/3 application error code selected for local stream cleanup.
        code: u64,
        /// Human-readable protocol diagnostic.
        message: String,
    },
    /// A peer reset an HTTP/3 request or response stream before message FIN.
    ///
    /// The peer-selected application code is preserved for retry and policy
    /// decisions, but is never reused automatically for locally emitted
    /// `RESET_STREAM` or `STOP_SENDING` cleanup.
    H3PeerStreamReset {
        /// QUIC stream ID carrying the interrupted HTTP/3 message.
        stream_id: u64,
        /// Application error code supplied by the peer.
        code: u64,
        /// Human-readable protocol diagnostic.
        message: String,
    },
    /// A syntactically valid HTTP/1 transfer coding is unsupported locally.
    ///
    /// Servers can distinguish this from malformed framing and answer 501 Not
    /// Implemented as required by RFC 9110.
    UnsupportedTransferCoding {
        /// Unsupported transfer-coding token from the wire.
        coding: String,
    },
    /// A local HTTP policy refused an otherwise well-formed operation.
    LocalPolicy(String),
    /// A fully framed response body or its Content-Encoding metadata could not be decoded.
    ContentDecoding(ContentDecodingError),
    /// Header section exceeds maximum allowed size.
    HeaderTooLarge,
    /// A decoded HTTP/3 field section exceeds the advertised local limit.
    H3FieldSectionTooLarge {
        /// Decoded field-section size using the RFC 9114 calculation.
        size: u64,
        /// Advertised maximum decoded field-section size.
        limit: u64,
    },
    /// Earlier pipelined requests need final responses before sending 100 Continue.
    PriorResponsePendingForContinue,
    /// Too many accepted requests are still awaiting ordered responses.
    TooManyPendingResponses {
        /// Maximum retained request methods per connection.
        limit: usize,
    },
    /// A response body exceeds the configured pre-decode wire-size limit.
    RawResponseBodyTooLarge {
        /// Configured maximum raw response size in bytes.
        limit: usize,
    },
    /// HTTP/3 response framing exceeds the configured retained-memory budget.
    H3ResponseFramingTooLarge {
        /// Maximum retained frame-header, non-DATA payload, and frame-value bytes.
        limit: usize,
    },
    /// A request body exceeds the configured server-side raw wire-size limit.
    ///
    /// H1 rejects oversized `Content-Length` declarations before reading any
    /// payload bytes and bounds chunked accumulation incrementally; H3 charges
    /// aggregate DATA lengths from frame headers before full payload arrival.
    RawRequestBodyTooLarge {
        /// Configured maximum raw request-body size in bytes.
        limit: usize,
    },
    /// HTTP/3 request framing exceeds the configured retained-memory budget.
    H3RequestFramingTooLarge {
        /// Maximum retained frame-header, non-DATA payload, and frame-value bytes.
        limit: usize,
    },
    /// A content-decoded response body exceeds the configured size limit.
    DecodedBodyTooLarge {
        /// Configured maximum decoded size in bytes.
        limit: usize,
    },
    /// Stacked content decoding exceeds the cumulative intermediate-work budget.
    ContentDecodingBudgetExceeded {
        /// Derived cumulative decoded-byte budget.
        limit: usize,
    },
    /// The response declares more content-coding layers than policy permits.
    TooManyContentEncodingLayers {
        /// Maximum accepted number of non-identity coding layers.
        limit: usize,
    },
    /// A decoder frame requires a window larger than policy permits.
    ContentDecodingWindowTooLarge {
        /// Content-coding name whose decoder rejected the frame.
        encoding: ContentCoding,
        /// Base-2 logarithm of the largest accepted decoder window.
        max_window_log: u32,
    },
    /// Concurrent decodes exhausted the reactor thread's aggregate
    /// decoder-window allowance.
    ///
    /// Per-response decoder windows stay individually bounded, but their sum
    /// across concurrently in-flight decodes on one reactor thread is also
    /// capped so concurrency cannot amplify attacker-controlled window
    /// declarations into unbounded aggregate decoder state. The rejection
    /// happens before any codec allocation, the response is left unmodified,
    /// and the reactor already has 64 decodes waiting for capacity, or no
    /// active reactor can wait. The original HTTP request may have completed.
    ContentDecodingWindowBudgetExhausted {
        /// Aggregate decoder-window budget in bytes for one reactor thread.
        limit: usize,
    },
    /// Invalid chunked transfer-encoding.
    InvalidChunkEncoding,
    /// Chunk-size lines, extensions and delimiters exceed the local HTTP/1 budget.
    ChunkFramingTooLarge {
        /// Maximum framing bytes allowed for this message.
        limit: usize,
    },
    /// Connection closed before expected data was received.
    UnexpectedEof,
    /// Peer closed the connection.
    ConnectionClosed,
    /// Operation timed out.
    Timeout,
    /// QPACK header compression error.
    Qpack(String),
}

impl HttpError {
    /// Return the cleanup failure paired with an earlier operation failure.
    ///
    /// This is the same branch exposed by [`std::error::Error::source`]. Use
    /// [`Self::primary_cause`] to inspect the operation that required cleanup.
    pub fn cleanup_cause(&self) -> Option<&HttpError> {
        match self {
            Self::Cleanup { cleanup, .. } | Self::RequestCleanup { cleanup, .. } => Some(cleanup),
            _ => None,
        }
    }

    /// Return the earlier operation failure paired with a cleanup failure.
    ///
    /// Generic error-chain walkers see the cleanup branch through
    /// [`std::error::Error::source`]; this accessor preserves direct access to
    /// the independent primary branch.
    pub fn primary_cause(&self) -> Option<&HttpError> {
        match self {
            Self::Cleanup { primary, .. } | Self::RequestCleanup { primary, .. } => Some(primary),
            _ => None,
        }
    }

    /// Return the request stream retained for an explicit cleanup retry.
    ///
    /// This is present only when an outbound request API could not return its
    /// newly allocated stream ID normally and cleanup was refused before
    /// mutation. Pass the ID to `H3Connection::abandon_request` or
    /// `H3Client::abandon_response` after peer final-size progress.
    pub fn request_cleanup_stream_id(&self) -> Option<u64> {
        match self {
            Self::RequestCleanup { stream_id, .. } => Some(*stream_id),
            _ => None,
        }
    }

    /// Whether this failure happened after HTTP framing completed, while
    /// interpreting or decoding response content.
    ///
    /// For [`Self::Cleanup`], either cause can establish that content decoding
    /// failed; cleanup must not erase the primary operation's classification.
    pub fn is_content_decoding(&self) -> bool {
        match self {
            Self::Cleanup { cleanup, primary }
            | Self::RequestCleanup {
                cleanup, primary, ..
            } => cleanup.is_content_decoding() || primary.is_content_decoding(),
            Self::DeferredCleanupTerminal { .. } => false,
            Self::ContentDecoding(_)
            | Self::DecodedBodyTooLarge { .. }
            | Self::ContentDecodingBudgetExceeded { .. }
            | Self::TooManyContentEncodingLayers { .. }
            | Self::ContentDecodingWindowTooLarge { .. }
            | Self::ContentDecodingWindowBudgetExhausted { .. } => true,
            Self::Io(_)
            | Self::Tls(_)
            | Self::Quic(_)
            | Self::Parse(_)
            | Self::H3Connection { .. }
            | Self::H3Stream { .. }
            | Self::H3PeerStreamReset { .. }
            | Self::UnsupportedTransferCoding { .. }
            | Self::LocalPolicy(_)
            | Self::HeaderTooLarge
            | Self::H3FieldSectionTooLarge { .. }
            | Self::PriorResponsePendingForContinue
            | Self::TooManyPendingResponses { .. }
            | Self::RawResponseBodyTooLarge { .. }
            | Self::H3ResponseFramingTooLarge { .. }
            | Self::RawRequestBodyTooLarge { .. }
            | Self::H3RequestFramingTooLarge { .. }
            | Self::ChunkFramingTooLarge { .. }
            | Self::InvalidChunkEncoding
            | Self::UnexpectedEof
            | Self::ConnectionClosed
            | Self::Timeout
            | Self::Qpack(_) => false,
        }
    }

    /// Whether either structural cause is an oversized HTTP/3 field section.
    ///
    /// Cleanup wrapping preserves both independent failures. Classifiers must
    /// therefore inspect both branches instead of silently changing the
    /// peer-visible reset or QPACK mapping after cleanup also fails.
    pub(crate) fn is_h3_field_section_too_large(&self) -> bool {
        match self {
            Self::Cleanup { cleanup, primary }
            | Self::RequestCleanup {
                cleanup, primary, ..
            } => cleanup.is_h3_field_section_too_large() || primary.is_h3_field_section_too_large(),
            Self::H3FieldSectionTooLarge { .. } => true,
            _ => false,
        }
    }

    /// Whether either structural cause identifies an oversized inbound request
    /// for HTTP/3 stream reset selection. HTTP/1 `ChunkFramingTooLarge` can
    /// also describe a response. Only the HTTP/1 receiver knows its direction.
    ///
    /// Like [`Self::is_h3_field_section_too_large`], cleanup wrapping
    /// preserves both independent failures, so both branches are inspected.
    pub(crate) fn is_raw_request_too_large(&self) -> bool {
        match self {
            Self::Cleanup { cleanup, primary }
            | Self::RequestCleanup {
                cleanup, primary, ..
            } => cleanup.is_raw_request_too_large() || primary.is_raw_request_too_large(),
            Self::RawRequestBodyTooLarge { .. } | Self::H3RequestFramingTooLarge { .. } => true,
            _ => false,
        }
    }

    /// Whether the authoritative structural cause is retryable QUIC readiness I/O.
    ///
    /// `Cleanup` preserves two failures in causal order. A QUIC classification
    /// on the cleanup branch is authoritative, including a non-timeout fatal
    /// error; the primary branch is consulted only when cleanup contains no
    /// QUIC classification at all.
    pub(crate) fn is_retryable_quic_io_readiness(&self) -> bool {
        self.retryable_quic_io_readiness_classification()
            .unwrap_or(false)
    }

    fn retryable_quic_io_readiness_classification(&self) -> Option<bool> {
        match self {
            Self::Cleanup { cleanup, primary }
            | Self::RequestCleanup {
                cleanup, primary, ..
            } => cleanup
                .retryable_quic_io_readiness_classification()
                .or_else(|| primary.retryable_quic_io_readiness_classification()),
            Self::Quic(error) => Some(error.is_transient_host_io_drive_error()),
            _ => None,
        }
    }

    /// Return the HTTP/3 application close code and diagnostic for a
    /// connection-wide peer violation.
    pub(crate) fn h3_connection_close(&self) -> Option<(u64, &str)> {
        match self {
            Self::Cleanup { cleanup, primary }
            | Self::RequestCleanup {
                cleanup, primary, ..
            } => cleanup
                .h3_connection_close()
                .or_else(|| primary.h3_connection_close()),
            Self::DeferredCleanupTerminal { .. } => None,
            Self::H3Connection { code, message } => Some((*code, message)),
            Self::Io(_)
            | Self::Tls(_)
            | Self::Quic(_)
            | Self::Parse(_)
            | Self::H3Stream { .. }
            | Self::H3PeerStreamReset { .. }
            | Self::UnsupportedTransferCoding { .. }
            | Self::LocalPolicy(_)
            | Self::ContentDecoding(_)
            | Self::HeaderTooLarge
            | Self::H3FieldSectionTooLarge { .. }
            | Self::PriorResponsePendingForContinue
            | Self::TooManyPendingResponses { .. }
            | Self::RawResponseBodyTooLarge { .. }
            | Self::H3ResponseFramingTooLarge { .. }
            | Self::RawRequestBodyTooLarge { .. }
            | Self::H3RequestFramingTooLarge { .. }
            | Self::DecodedBodyTooLarge { .. }
            | Self::ContentDecodingBudgetExceeded { .. }
            | Self::TooManyContentEncodingLayers { .. }
            | Self::ContentDecodingWindowTooLarge { .. }
            | Self::ContentDecodingWindowBudgetExhausted { .. }
            | Self::ChunkFramingTooLarge { .. }
            | Self::InvalidChunkEncoding
            | Self::UnexpectedEof
            | Self::ConnectionClosed
            | Self::Timeout
            | Self::Qpack(_) => None,
        }
    }

    /// Return the HTTP/3 application reset code for a stream-scoped peer violation.
    ///
    /// A connection-wide violation in either structural [`Self::Cleanup`]
    /// branch takes precedence over every stream-scoped violation. Returning
    /// `None` in that case prevents callers from emitting a reset after the
    /// same error has already selected an HTTP/3 connection close.
    pub(crate) fn h3_stream_reset(&self) -> Option<u64> {
        if self.h3_connection_close().is_some() {
            return None;
        }
        self.h3_stream_reset_without_connection_close()
    }

    fn h3_stream_reset_without_connection_close(&self) -> Option<u64> {
        match self {
            Self::Cleanup { cleanup, primary }
            | Self::RequestCleanup {
                cleanup, primary, ..
            } => cleanup
                .h3_stream_reset_without_connection_close()
                .or_else(|| primary.h3_stream_reset_without_connection_close()),
            Self::DeferredCleanupTerminal { .. } => None,
            Self::H3Stream { code, .. } => Some(*code),
            Self::Io(_)
            | Self::Tls(_)
            | Self::Quic(_)
            | Self::Parse(_)
            | Self::H3Connection { .. }
            | Self::H3PeerStreamReset { .. }
            | Self::UnsupportedTransferCoding { .. }
            | Self::LocalPolicy(_)
            | Self::ContentDecoding(_)
            | Self::HeaderTooLarge
            | Self::H3FieldSectionTooLarge { .. }
            | Self::PriorResponsePendingForContinue
            | Self::TooManyPendingResponses { .. }
            | Self::RawResponseBodyTooLarge { .. }
            | Self::H3ResponseFramingTooLarge { .. }
            | Self::RawRequestBodyTooLarge { .. }
            | Self::H3RequestFramingTooLarge { .. }
            | Self::DecodedBodyTooLarge { .. }
            | Self::ContentDecodingBudgetExceeded { .. }
            | Self::TooManyContentEncodingLayers { .. }
            | Self::ContentDecodingWindowTooLarge { .. }
            | Self::ContentDecodingWindowBudgetExhausted { .. }
            | Self::ChunkFramingTooLarge { .. }
            | Self::InvalidChunkEncoding
            | Self::UnexpectedEof
            | Self::ConnectionClosed
            | Self::Timeout
            | Self::Qpack(_) => None,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Tls(e) => write!(f, "TLS error: {e}"),
            Self::Quic(e) => write!(f, "QUIC error: {e}"),
            Self::Cleanup { cleanup, primary } => {
                write!(f, "cleanup error: {cleanup}; primary operation error: {primary}")
            }
            Self::RequestCleanup {
                stream_id,
                cleanup,
                primary,
            } => write!(
                f,
                "request stream {stream_id} retained after cleanup error: {cleanup}; primary operation error: {primary}"
            ),
            Self::DeferredCleanupTerminal { cause } => {
                write!(f, "deferred cleanup terminalized the connection: {cause}")
            }
            Self::Parse(msg) => write!(f, "parse error: {msg}"),
            Self::H3Connection { code, message } => {
                write!(f, "HTTP/3 connection error 0x{code:04x}: {message}")
            }
            Self::H3Stream { code, message } => {
                write!(f, "HTTP/3 stream error 0x{code:04x}: {message}")
            }
            Self::H3PeerStreamReset {
                stream_id,
                code,
                message,
            } => write!(
                f,
                "HTTP/3 peer reset stream {stream_id} with application error 0x{code:04x}: {message}"
            ),
            Self::UnsupportedTransferCoding { coding } => {
                write!(f, "unsupported HTTP/1 transfer coding: {coding}")
            }
            Self::LocalPolicy(message) => {
                write!(f, "local HTTP policy refused operation: {message}")
            }
            Self::ContentDecoding(error) => write!(f, "content decoding failed: {error}"),
            Self::HeaderTooLarge => write!(f, "header section too large"),
            Self::H3FieldSectionTooLarge { size, limit } => write!(
                f,
                "decoded HTTP/3 field section is {size} bytes, exceeding the {limit}-byte local limit"
            ),
            Self::PriorResponsePendingForContinue => {
                write!(f, "answer earlier requests before resuming a request awaiting 100 Continue")
            }
            Self::TooManyPendingResponses { limit } => {
                write!(f, "more than {limit} requests are awaiting responses")
            }
            Self::RawResponseBodyTooLarge { limit } => {
                write!(f, "raw response body exceeds {limit} bytes")
            }
            Self::H3ResponseFramingTooLarge { limit } => write!(
                f,
                "HTTP/3 response framing exceeds {limit} retained bytes"
            ),
            Self::RawRequestBodyTooLarge { limit } => {
                write!(f, "raw request body exceeds {limit} bytes")
            }
            Self::H3RequestFramingTooLarge { limit } => write!(
                f,
                "HTTP/3 request framing exceeds {limit} retained bytes"
            ),
            Self::DecodedBodyTooLarge { limit } => {
                write!(f, "decoded response body exceeds {limit} bytes")
            }
            Self::ContentDecodingBudgetExceeded { limit } => {
                write!(f, "cumulative content decoding exceeds {limit} bytes")
            }
            Self::TooManyContentEncodingLayers { limit } => {
                write!(f, "response has more than {limit} content-encoding layers")
            }
            Self::ContentDecodingWindowBudgetExhausted { limit } => write!(
                f,
                "concurrent decoder windows exceed the {limit}-byte aggregate budget"
            ),
            Self::ContentDecodingWindowTooLarge {
                encoding,
                max_window_log,
            } => write!(
                f,
                "{encoding} decoder window exceeds the 2^{max_window_log}-byte policy limit"
            ),
            Self::ChunkFramingTooLarge { limit } => write!(
                f,
                "HTTP/1 chunk framing exceeds the {limit}-byte local limit"
            ),
            Self::InvalidChunkEncoding => write!(f, "invalid chunked transfer-encoding"),
            Self::UnexpectedEof => write!(f, "unexpected end of stream"),
            Self::ConnectionClosed => write!(f, "connection closed"),
            Self::Timeout => write!(f, "timeout"),
            Self::Qpack(msg) => write!(f, "QPACK error: {msg}"),
        }
    }
}

impl std::error::Error for HttpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Tls(e) => Some(e),
            Self::Quic(e) => Some(e),
            Self::Cleanup { cleanup, .. } | Self::RequestCleanup { cleanup, .. } => {
                Some(cleanup.as_ref())
            }
            Self::DeferredCleanupTerminal { cause } => Some(cause.as_ref()),
            Self::ContentDecoding(error) => Some(error),
            Self::Parse(_)
            | Self::H3Connection { .. }
            | Self::H3Stream { .. }
            | Self::H3PeerStreamReset { .. }
            | Self::UnsupportedTransferCoding { .. }
            | Self::LocalPolicy(_)
            | Self::HeaderTooLarge
            | Self::H3FieldSectionTooLarge { .. }
            | Self::PriorResponsePendingForContinue
            | Self::TooManyPendingResponses { .. }
            | Self::RawResponseBodyTooLarge { .. }
            | Self::H3ResponseFramingTooLarge { .. }
            | Self::RawRequestBodyTooLarge { .. }
            | Self::H3RequestFramingTooLarge { .. }
            | Self::DecodedBodyTooLarge { .. }
            | Self::ContentDecodingBudgetExceeded { .. }
            | Self::TooManyContentEncodingLayers { .. }
            | Self::ContentDecodingWindowTooLarge { .. }
            | Self::ContentDecodingWindowBudgetExhausted { .. }
            | Self::ChunkFramingTooLarge { .. }
            | Self::InvalidChunkEncoding
            | Self::UnexpectedEof
            | Self::ConnectionClosed
            | Self::Timeout
            | Self::Qpack(_) => None,
        }
    }
}

impl From<std::io::Error> for HttpError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<starfish_tls::error::TlsError> for HttpError {
    fn from(e: starfish_tls::error::TlsError) -> Self {
        Self::Tls(e)
    }
}

impl From<starfish_quic::QuicError> for HttpError {
    fn from(e: starfish_quic::QuicError) -> Self {
        Self::Quic(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn only_request_specific_limits_select_an_oversized_request_reset() {
        assert!(HttpError::RawRequestBodyTooLarge { limit: 1 }.is_raw_request_too_large());
        assert!(HttpError::H3RequestFramingTooLarge { limit: 1 }.is_raw_request_too_large());
        assert!(!HttpError::ChunkFramingTooLarge { limit: 1 }.is_raw_request_too_large());
    }

    #[test]
    fn wrapped_errors_preserve_display_and_source() {
        let io_error = HttpError::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert!(io_error.to_string().contains("IO error"));
        assert!(io_error.source().is_some());

        let tls_error = HttpError::from(starfish_tls::error::TlsError::from(
            rustls::Error::General("bad tls".into()),
        ));
        assert!(tls_error.to_string().contains("TLS error"));
        assert!(tls_error.source().is_some());

        let quic_error =
            HttpError::from(starfish_quic::QuicError::InvalidPacket("bad packet".into()));
        assert!(quic_error.to_string().contains("QUIC error"));
        assert!(quic_error.source().is_some());

        let decoding_error = HttpError::ContentDecoding(ContentDecodingError::Decoder {
            encoding: ContentCoding::Gzip,
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt stream"),
        });
        let decoding_source = decoding_error.source().unwrap();
        assert!(decoding_source.source().is_some());

        let resource_error = HttpError::ContentDecoding(ContentDecodingError::Resource(
            std::io::Error::other("allocation failed"),
        ));
        assert!(resource_error.source().unwrap().source().is_some());

        let other_error = HttpError::ContentDecoding(ContentDecodingError::Other(
            std::io::Error::other("defensive fallback"),
        ));
        assert!(other_error.source().unwrap().source().is_some());
    }

    #[test]
    fn cleanup_classification_preserves_cleanup_and_primary_causes() {
        let decoding_cleanup = HttpError::Cleanup {
            cleanup: Box::new(HttpError::DecodedBodyTooLarge { limit: 1 }),
            primary: Box::new(HttpError::Parse("primary".into())),
        };
        assert!(decoding_cleanup.is_content_decoding());
        assert_eq!(decoding_cleanup.h3_connection_close(), None);
        assert_eq!(decoding_cleanup.h3_stream_reset(), None);
        assert!(matches!(
            decoding_cleanup.cleanup_cause(),
            Some(HttpError::DecodedBodyTooLarge { limit: 1 })
        ));
        assert!(matches!(
            decoding_cleanup.primary_cause(),
            Some(HttpError::Parse(message)) if message == "primary"
        ));
        let source = std::error::Error::source(&decoding_cleanup)
            .expect("cleanup must remain the generic error source")
            .downcast_ref::<HttpError>()
            .expect("cleanup source must preserve its HttpError type");
        assert!(std::ptr::eq(
            source,
            decoding_cleanup
                .cleanup_cause()
                .expect("cleanup accessor must expose the same branch")
        ));

        let request_cleanup = HttpError::RequestCleanup {
            stream_id: 12,
            cleanup: Box::new(HttpError::Quic(
                starfish_quic::QuicError::CancelledReceiveCapacityExhausted { limit: 3 },
            )),
            primary: Box::new(HttpError::Parse("request send failed".into())),
        };
        assert_eq!(request_cleanup.request_cleanup_stream_id(), Some(12));
        assert!(matches!(
            request_cleanup.cleanup_cause(),
            Some(HttpError::Quic(
                starfish_quic::QuicError::CancelledReceiveCapacityExhausted { limit: 3 }
            ))
        ));
        assert!(matches!(
            request_cleanup.primary_cause(),
            Some(HttpError::Parse(message)) if message == "request send failed"
        ));
        assert!(request_cleanup
            .to_string()
            .contains("request stream 12 retained"));

        let connection_cleanup = HttpError::Cleanup {
            cleanup: Box::new(HttpError::H3Connection {
                code: 0x102,
                message: "cleanup close".into(),
            }),
            primary: Box::new(HttpError::ContentDecodingBudgetExceeded { limit: 2 }),
        };
        assert!(connection_cleanup.is_content_decoding());
        assert_eq!(
            connection_cleanup.h3_connection_close(),
            Some((0x102, "cleanup close"))
        );
        assert_eq!(connection_cleanup.h3_stream_reset(), None);

        let stream_cleanup = HttpError::Cleanup {
            cleanup: Box::new(HttpError::H3Stream {
                code: 0x10e,
                message: "cleanup reset".into(),
            }),
            primary: Box::new(HttpError::H3Connection {
                code: 0x101,
                message: "primary close".into(),
            }),
        };
        assert_eq!(
            stream_cleanup.h3_connection_close(),
            Some((0x101, "primary close"))
        );
        assert_eq!(
            stream_cleanup.h3_stream_reset(),
            None,
            "connection close must dominate a stream reset across Cleanup branches"
        );

        let timeout_cleanup = HttpError::Cleanup {
            cleanup: Box::new(HttpError::Parse("cleanup".into())),
            primary: Box::new(HttpError::Quic(starfish_quic::QuicError::Io(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "primary timeout"),
            ))),
        };
        assert!(timeout_cleanup.is_retryable_quic_io_readiness());

        let partial_timeout = HttpError::Quic(starfish_quic::QuicError::StreamSendIncomplete {
            written: 3,
            source: Box::new(starfish_quic::QuicError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "partial send timeout",
            ))),
        });
        assert!(partial_timeout.is_retryable_quic_io_readiness());

        for kind in [
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Interrupted,
        ] {
            let readiness = HttpError::Quic(starfish_quic::QuicError::StreamSendIncomplete {
                written: 3,
                source: Box::new(starfish_quic::QuicError::Io(std::io::Error::new(
                    kind,
                    "partial send readiness",
                ))),
            });
            assert!(readiness.is_retryable_quic_io_readiness());
        }

        let partial_host_failure =
            HttpError::Quic(starfish_quic::QuicError::StreamSendIncomplete {
                written: 3,
                source: Box::new(starfish_quic::QuicError::Io(std::io::Error::other(
                    "partial send host failure",
                ))),
            });
        assert!(!partial_host_failure.is_retryable_quic_io_readiness());

        let oversized_cleanup = HttpError::Cleanup {
            cleanup: Box::new(HttpError::Parse("cleanup".into())),
            primary: Box::new(HttpError::H3FieldSectionTooLarge { size: 2, limit: 1 }),
        };
        assert!(oversized_cleanup.is_h3_field_section_too_large());

        let deferred = HttpError::DeferredCleanupTerminal {
            cause: Box::new(HttpError::Quic(
                starfish_quic::QuicError::CancelledReceiveCapacityExhausted { limit: 7 },
            )),
        };
        assert!(!deferred.is_content_decoding());
        assert_eq!(deferred.h3_connection_close(), None);
        assert_eq!(deferred.h3_stream_reset(), None);
        assert!(deferred.cleanup_cause().is_none());
        assert!(deferred.primary_cause().is_none());
        let source = std::error::Error::source(&deferred)
            .expect("deferred cleanup must expose its original failure");
        assert!(source
            .to_string()
            .contains("cancelled receive-stream final-size capacity exhausted"));
    }

    #[test]
    fn quic_readiness_classification_delegates_to_the_transport() {
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::Other,
        ] {
            let direct = starfish_quic::QuicError::Io(std::io::Error::new(
                kind,
                "direct host-I/O classification",
            ));
            let expected = direct.is_transient_host_io_drive_error();
            assert_eq!(
                HttpError::Quic(direct).is_retryable_quic_io_readiness(),
                expected,
                "direct host-I/O classifier drift for {kind:?}",
            );

            let wrapped = starfish_quic::QuicError::StreamSendIncomplete {
                written: 3,
                source: Box::new(starfish_quic::QuicError::Io(std::io::Error::new(
                    kind,
                    "wrapped host-I/O classification",
                ))),
            };
            let expected = wrapped.is_transient_host_io_drive_error();
            assert_eq!(
                HttpError::Quic(wrapped).is_retryable_quic_io_readiness(),
                expected,
                "wrapped host-I/O classifier drift for {kind:?}",
            );
        }
    }

    #[test]
    fn leaf_variants_render_expected_messages() {
        assert_eq!(ContentCoding::Gzip.to_string(), "gzip");
        assert_eq!(ContentCoding::Brotli.to_string(), "br");
        assert_eq!(ContentCoding::Zstandard.to_string(), "zstd");
        assert_eq!(
            ContentDecodingError::InvalidMetadata("bad header".into()).to_string(),
            "invalid metadata: bad header"
        );
        assert_eq!(
            ContentDecodingError::UnsupportedEncoding("deflate".into()).to_string(),
            "unsupported content-encoding: deflate"
        );
        assert_eq!(
            ContentDecodingError::UnsupportedExtension {
                encoding: ContentCoding::Brotli,
                extension: "large-window".into(),
            }
            .to_string(),
            "unsupported br extension: large-window"
        );
        assert_eq!(
            HttpError::ContentDecoding(ContentDecodingError::Decoder {
                encoding: ContentCoding::Gzip,
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt stream"),
            })
            .to_string(),
            "content decoding failed: gzip decode failed: corrupt stream"
        );
        assert_eq!(
            ContentDecodingError::Resource(std::io::Error::other("allocation failed")).to_string(),
            "resource failure: allocation failed"
        );
        assert_eq!(
            ContentDecodingError::Other(std::io::Error::other("defensive fallback")).to_string(),
            "defensive fallback"
        );
        assert_eq!(
            HttpError::HeaderTooLarge.to_string(),
            "header section too large"
        );
        assert_eq!(
            HttpError::UnsupportedTransferCoding {
                coding: "gzip".into(),
            }
            .to_string(),
            "unsupported HTTP/1 transfer coding: gzip"
        );
        assert_eq!(
            HttpError::LocalPolicy("push limit reached".into()).to_string(),
            "local HTTP policy refused operation: push limit reached"
        );
        assert_eq!(
            HttpError::H3Connection {
                code: 0x105,
                message: "H3_FRAME_UNEXPECTED: DATA on control stream".into(),
            }
            .to_string(),
            "HTTP/3 connection error 0x0105: H3_FRAME_UNEXPECTED: DATA on control stream"
        );
        assert_eq!(
            HttpError::H3Stream {
                code: 0x10e,
                message: "H3_MESSAGE_ERROR: malformed request".into(),
            }
            .to_string(),
            "HTTP/3 stream error 0x010e: H3_MESSAGE_ERROR: malformed request"
        );
        assert_eq!(
            HttpError::H3PeerStreamReset {
                stream_id: 4,
                code: 0x10b,
                message: "request was not processed".into(),
            }
            .to_string(),
            "HTTP/3 peer reset stream 4 with application error 0x010b: request was not processed"
        );
        assert_eq!(
            HttpError::InvalidChunkEncoding.to_string(),
            "invalid chunked transfer-encoding"
        );
        assert_eq!(
            HttpError::DecodedBodyTooLarge { limit: 1024 }.to_string(),
            "decoded response body exceeds 1024 bytes"
        );
        assert_eq!(
            HttpError::ContentDecodingBudgetExceeded { limit: 4096 }.to_string(),
            "cumulative content decoding exceeds 4096 bytes"
        );
        assert_eq!(
            HttpError::TooManyContentEncodingLayers { limit: 3 }.to_string(),
            "response has more than 3 content-encoding layers"
        );
        assert_eq!(
            HttpError::ContentDecodingWindowTooLarge {
                encoding: ContentCoding::Zstandard,
                max_window_log: 26,
            }
            .to_string(),
            "zstd decoder window exceeds the 2^26-byte policy limit"
        );
        assert_eq!(
            HttpError::TooManyPendingResponses { limit: 1024 }.to_string(),
            "more than 1024 requests are awaiting responses"
        );
        assert_eq!(
            HttpError::RawResponseBodyTooLarge { limit: 2048 }.to_string(),
            "raw response body exceeds 2048 bytes"
        );
        assert_eq!(
            HttpError::H3ResponseFramingTooLarge { limit: 1024 }.to_string(),
            "HTTP/3 response framing exceeds 1024 retained bytes"
        );
        assert_eq!(
            HttpError::UnexpectedEof.to_string(),
            "unexpected end of stream"
        );
        assert_eq!(HttpError::ConnectionClosed.to_string(), "connection closed");
        assert_eq!(HttpError::Timeout.to_string(), "timeout");
        assert_eq!(
            HttpError::Qpack("decoder failed".into()).to_string(),
            "QPACK error: decoder failed"
        );
    }

    #[test]
    fn content_decoding_classifier_covers_every_current_variant() {
        let decoding_errors = [
            HttpError::ContentDecoding(ContentDecodingError::Other(std::io::Error::other(
                "decoder",
            ))),
            HttpError::DecodedBodyTooLarge { limit: 1 },
            HttpError::ContentDecodingBudgetExceeded { limit: 1 },
            HttpError::TooManyContentEncodingLayers { limit: 1 },
            HttpError::ContentDecodingWindowTooLarge {
                encoding: ContentCoding::Brotli,
                max_window_log: 24,
            },
        ];
        assert!(decoding_errors.iter().all(HttpError::is_content_decoding));
        assert!(!HttpError::RawResponseBodyTooLarge { limit: 1 }.is_content_decoding());
        assert!(!HttpError::H3ResponseFramingTooLarge { limit: 1 }.is_content_decoding());
        assert!(!HttpError::Parse("not decoding".into()).is_content_decoding());
        assert!(!HttpError::UnsupportedTransferCoding {
            coding: "gzip".into(),
        }
        .is_content_decoding());
        assert!(!HttpError::LocalPolicy("not decoding".into()).is_content_decoding());
    }
}
