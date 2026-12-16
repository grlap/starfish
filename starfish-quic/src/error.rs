//! Typed error types for starfish-quic.
//!
//! [`QuicError`] provides structured error variants for QUIC transport failures,
//! TLS errors, protocol violations, and locally detected connection-terminal
//! invariants. An origin-preserving unauthenticated-datagram wrapper separates
//! recoverable inbound noise from deterministic local packet construction. Its
//! public drive classifiers let higher protocol layers share the transport's
//! authoritative host-readiness policy without re-listing platform error kinds.
//! Supports the `?` operator via `From` impls.

use std::fmt;

/// QUIC transport error codes (RFC 9000 §20.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum TransportErrorCode {
    NoError = 0x00,
    InternalError = 0x01,
    ConnectionRefused = 0x02,
    FlowControlError = 0x03,
    StreamLimitError = 0x04,
    StreamStateError = 0x05,
    FinalSizeError = 0x06,
    FrameEncodingError = 0x07,
    TransportParameterError = 0x08,
    ConnectionIdLimitError = 0x09,
    ProtocolViolation = 0x0a,
    InvalidToken = 0x0b,
    ApplicationError = 0x0c,
    CryptoBufferExceeded = 0x0d,
    KeyUpdateError = 0x0e,
    AeadLimitReached = 0x0f,
    NoViablePath = 0x10,
    /// TLS alert codes are 0x0100 + alert code.
    CryptoError(u8),
}

impl TransportErrorCode {
    pub fn from_u64(code: u64) -> Self {
        match code {
            0x00 => Self::NoError,
            0x01 => Self::InternalError,
            0x02 => Self::ConnectionRefused,
            0x03 => Self::FlowControlError,
            0x04 => Self::StreamLimitError,
            0x05 => Self::StreamStateError,
            0x06 => Self::FinalSizeError,
            0x07 => Self::FrameEncodingError,
            0x08 => Self::TransportParameterError,
            0x09 => Self::ConnectionIdLimitError,
            0x0a => Self::ProtocolViolation,
            0x0b => Self::InvalidToken,
            0x0c => Self::ApplicationError,
            0x0d => Self::CryptoBufferExceeded,
            0x0e => Self::KeyUpdateError,
            0x0f => Self::AeadLimitReached,
            0x10 => Self::NoViablePath,
            c if (0x0100..=0x01ff).contains(&c) => Self::CryptoError((c - 0x0100) as u8),
            _ => Self::InternalError,
        }
    }

    pub fn to_u64(self) -> u64 {
        match self {
            Self::NoError => 0x00,
            Self::InternalError => 0x01,
            Self::ConnectionRefused => 0x02,
            Self::FlowControlError => 0x03,
            Self::StreamLimitError => 0x04,
            Self::StreamStateError => 0x05,
            Self::FinalSizeError => 0x06,
            Self::FrameEncodingError => 0x07,
            Self::TransportParameterError => 0x08,
            Self::ConnectionIdLimitError => 0x09,
            Self::ProtocolViolation => 0x0a,
            Self::InvalidToken => 0x0b,
            Self::ApplicationError => 0x0c,
            Self::CryptoBufferExceeded => 0x0d,
            Self::KeyUpdateError => 0x0e,
            Self::AeadLimitReached => 0x0f,
            Self::NoViablePath => 0x10,
            Self::CryptoError(alert) => 0x0100 + alert as u64,
        }
    }
}

impl fmt::Display for TransportErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoError => write!(f, "NO_ERROR"),
            Self::InternalError => write!(f, "INTERNAL_ERROR"),
            Self::ConnectionRefused => write!(f, "CONNECTION_REFUSED"),
            Self::FlowControlError => write!(f, "FLOW_CONTROL_ERROR"),
            Self::StreamLimitError => write!(f, "STREAM_LIMIT_ERROR"),
            Self::StreamStateError => write!(f, "STREAM_STATE_ERROR"),
            Self::FinalSizeError => write!(f, "FINAL_SIZE_ERROR"),
            Self::FrameEncodingError => write!(f, "FRAME_ENCODING_ERROR"),
            Self::TransportParameterError => write!(f, "TRANSPORT_PARAMETER_ERROR"),
            Self::ConnectionIdLimitError => write!(f, "CONNECTION_ID_LIMIT_ERROR"),
            Self::ProtocolViolation => write!(f, "PROTOCOL_VIOLATION"),
            Self::InvalidToken => write!(f, "INVALID_TOKEN"),
            Self::ApplicationError => write!(f, "APPLICATION_ERROR"),
            Self::CryptoBufferExceeded => write!(f, "CRYPTO_BUFFER_EXCEEDED"),
            Self::KeyUpdateError => write!(f, "KEY_UPDATE_ERROR"),
            Self::AeadLimitReached => write!(f, "AEAD_LIMIT_REACHED"),
            Self::NoViablePath => write!(f, "NO_VIABLE_PATH"),
            Self::CryptoError(alert) => write!(f, "CRYPTO_ERROR(0x{:02x})", alert),
        }
    }
}

/// Error returned by QUIC operations.
///
/// This enum is non-exhaustive so transport, TLS, stream-lifecycle, and local
/// policy failures can gain typed variants without breaking downstream match
/// expressions. Callers outside this crate must retain a catch-all arm.
/// Cloning preserves every QUIC variant. For I/O errors, a native OS code is
/// reconstructed when available; otherwise the clone preserves the error kind
/// and rendered diagnostic because `std::io::Error` has no general clone
/// operation for opaque custom sources.
#[derive(Debug)]
#[non_exhaustive]
pub enum QuicError {
    /// An I/O error occurred on the underlying UDP socket.
    Io(std::io::Error),

    /// A TLS error occurred during the QUIC-TLS handshake.
    Tls(rustls::Error),

    /// A QUIC transport error (RFC 9000 §20).
    Transport(TransportErrorCode, String),

    /// Packet parsing, protection, or construction failed.
    ///
    /// Inbound failures that occurred before authentication are exposed
    /// through [`Self::UnauthenticatedDatagram`] so callers can distinguish
    /// recoverable peer noise from a deterministic local failure.
    InvalidPacket(String),

    /// One externally supplied datagram could not be parsed or authenticated.
    ///
    /// The source preserves the parser or packet-protection diagnostic while
    /// the wrapper records that the failure came from discardable untrusted
    /// inbound input. Valid pre-authentication protocol results that terminate
    /// an operation are not wrapped.
    /// Connection drivers may retry after this error without confusing it with
    /// an identically shaped local packet-construction failure.
    UnauthenticatedDatagram {
        /// The parser or packet-protection failure caused by the datagram.
        source: Box<QuicError>,
    },

    /// A stream was reset by the peer with an application error code.
    StreamReset(u64),

    /// The receive side was cancelled locally with an application error code.
    StreamCancelled(u64),

    /// The connection was closed by the peer.
    ConnectionClosed {
        error_code: TransportErrorCode,
        reason: String,
    },

    /// A local transport invariant failed and terminalized the connection.
    ///
    /// The connection enters the ordinary peer-visible `INTERNAL_ERROR`
    /// closing path, but the detailed reason remains local. Keeping this
    /// distinct from [`Self::ConnectionClosed`] lets higher layers identify
    /// invariant-triggered teardown without inferring it from a transport code
    /// that also represents ordinary runtime exhaustion.
    InternalInvariant {
        /// Local diagnostic describing the invariant that failed.
        reason: String,
    },

    /// The connection has entered the draining or closed state.
    ConnectionDraining,

    /// Terminal local reactor shutdown interrupted the operation's wait.
    ///
    /// This is a runtime lifecycle event on the local thread, not a QUIC
    /// transport transition: the connection never entered the draining period
    /// and no CONNECTION_CLOSE was exchanged. It stays distinct from
    /// [`Self::ConnectionDraining`] so retry and pooling policy cannot
    /// misclassify a shutdown-interrupted operation as a peer-visible
    /// connection teardown. The operation cannot be retried on this reactor,
    /// but the transport state it observed remains whatever it was before the
    /// wait began.
    ReactorShutdown,

    /// A frame encoding or decoding error.
    InvalidFrame(String),

    /// Buffer too small for the requested operation.
    BufferTooSmall,

    /// The retired receive history is full of unread local cancellations.
    ///
    /// Draining the retained errors releases this backpressure on new local
    /// bidirectional streams. Peer resets use an independent quota.
    RetiredReceiveCancellationCapacityExhausted { limit: usize },

    /// The retired receive history is full of unread peer resets.
    ///
    /// Draining the retained errors releases this backpressure on new local
    /// bidirectional streams. Local cancellations use an independent quota.
    RetiredReceiveResetCapacityExhausted { limit: usize },

    /// Too many locally-cancelled receive streams still await peer final sizes.
    ///
    /// This discriminant is separate from general local limits so higher
    /// protocol layers can escalate this bounded-ledger exhaustion to a
    /// terminal connection close or local connection abandonment.
    CancelledReceiveCapacityExhausted { limit: usize },

    /// A whole-buffer stream send failed after accepting a prefix.
    ///
    /// `written` is the accepted prefix of one logical whole-buffer send.
    /// Internal helper layers wrapping the same logical operation accumulate
    /// their offsets so callers can use it for diagnostics or an explicitly
    /// coordinated resume.
    StreamSendIncomplete {
        written: usize,
        source: Box<QuicError>,
    },
}

impl Clone for QuicError {
    fn clone(&self) -> Self {
        match self {
            Self::Io(error) => Self::Io(clone_io_error(error)),
            Self::Tls(error) => Self::Tls(error.clone()),
            Self::Transport(code, reason) => Self::Transport(*code, reason.clone()),
            Self::InvalidPacket(message) => Self::InvalidPacket(message.clone()),
            Self::UnauthenticatedDatagram { source } => Self::UnauthenticatedDatagram {
                source: Box::new((**source).clone()),
            },
            Self::StreamReset(code) => Self::StreamReset(*code),
            Self::StreamCancelled(code) => Self::StreamCancelled(*code),
            Self::ConnectionClosed { error_code, reason } => Self::ConnectionClosed {
                error_code: *error_code,
                reason: reason.clone(),
            },
            Self::InternalInvariant { reason } => Self::InternalInvariant {
                reason: reason.clone(),
            },
            Self::ConnectionDraining => Self::ConnectionDraining,
            Self::ReactorShutdown => Self::ReactorShutdown,
            Self::InvalidFrame(message) => Self::InvalidFrame(message.clone()),
            Self::BufferTooSmall => Self::BufferTooSmall,
            Self::RetiredReceiveCancellationCapacityExhausted { limit } => {
                Self::RetiredReceiveCancellationCapacityExhausted { limit: *limit }
            }
            Self::RetiredReceiveResetCapacityExhausted { limit } => {
                Self::RetiredReceiveResetCapacityExhausted { limit: *limit }
            }
            Self::CancelledReceiveCapacityExhausted { limit } => {
                Self::CancelledReceiveCapacityExhausted { limit: *limit }
            }
            Self::StreamSendIncomplete { written, source } => Self::StreamSendIncomplete {
                written: *written,
                source: Box::new((**source).clone()),
            },
        }
    }
}

pub(crate) fn clone_io_error(error: &std::io::Error) -> std::io::Error {
    // io::Error is not Clone. Native errors can be reconstructed exactly from
    // their OS code. Preserve the private requested-deadline sentinel because
    // retry policy depends on its provenance; other contextual errors retain
    // their public kind and diagnostic while intentionally flattening an
    // uncloneable custom source chain.
    if let Some(cloned) = crate::deadline::clone_requested_deadline_io_error(error) {
        cloned
    } else if let Some(raw_os_error) = error.raw_os_error() {
        std::io::Error::from_raw_os_error(raw_os_error)
    } else {
        std::io::Error::new(error.kind(), error.to_string())
    }
}

impl QuicError {
    /// Whether a connection-drive failure is safe to retry without treating the
    /// QUIC state machine as terminal.
    ///
    /// Host UDP errors and unauthenticated datagrams describe one socket
    /// operation or untrusted packet, not a validated transport failure.
    /// Callers may report the error for the current operation, but may preserve
    /// the connection so a later drive can retry. Endpoint owners can still
    /// impose a finite retry budget on repeated host failures. Typed protocol,
    /// local packet-construction, and connection errors remain terminal.
    pub fn is_retryable_drive_error(&self) -> bool {
        let mut error = self;
        loop {
            match error {
                Self::Io(_) | Self::UnauthenticatedDatagram { .. } => return true,
                Self::StreamSendIncomplete { source, .. } => error = source.as_ref(),
                _ => return false,
            }
        }
    }

    /// Whether an unmanaged/direct adapter may retry a drive failure without a
    /// separate host-I/O failure budget.
    ///
    /// Readiness errors and unauthenticated packet noise are transient by
    /// construction. Other host-I/O failures need an external finite budget;
    /// [`crate::server::QuicEndpoint`] provides one, while a direct
    /// [`crate::stream::QuicStream`] treats the first such failure as fatal so
    /// a permanently broken socket cannot be retried forever.
    pub(crate) fn is_retryable_direct_drive_error(&self) -> bool {
        let mut error = self;
        loop {
            match error {
                Self::Io(source) => return is_transient_host_io_kind(source.kind()),
                Self::UnauthenticatedDatagram { .. } => return true,
                Self::StreamSendIncomplete { source, .. } => error = source.as_ref(),
                _ => return false,
            }
        }
    }

    /// Whether a host-I/O drive failure is a transient readiness condition.
    ///
    /// Both managed endpoints and unmanaged stream adapters use this predicate
    /// so `TimedOut`, `WouldBlock`, and `Interrupted` cannot drift into
    /// different lifecycle policies. Partial-send wrappers preserve the inner
    /// host error's classification.
    pub fn is_transient_host_io_drive_error(&self) -> bool {
        let mut error = self;
        loop {
            match error {
                Self::Io(source) => return is_transient_host_io_kind(source.kind()),
                Self::StreamSendIncomplete { source, .. } => error = source.as_ref(),
                _ => return false,
            }
        }
    }

    /// Return the host-I/O kind beneath an optional partial-send wrapper.
    pub(crate) fn host_io_drive_error_kind(&self) -> Option<std::io::ErrorKind> {
        let mut error = self;
        loop {
            match error {
                Self::Io(source) => return Some(source.kind()),
                Self::StreamSendIncomplete { source, .. } => error = source.as_ref(),
                _ => return None,
            }
        }
    }

    pub(crate) fn with_stream_send_progress(self, written: usize) -> Self {
        if written == 0 {
            self
        } else {
            match self {
                Self::StreamSendIncomplete {
                    written: inner_written,
                    source,
                } => Self::StreamSendIncomplete {
                    written: written.saturating_add(inner_written),
                    source,
                },
                source => Self::StreamSendIncomplete {
                    written,
                    source: Box::new(source),
                },
            }
        }
    }

    /// Returns the accepted prefix length for a failed whole-buffer send.
    pub fn stream_send_progress(&self) -> Option<usize> {
        match self {
            Self::StreamSendIncomplete { written, .. } => Some(*written),
            _ => None,
        }
    }

    /// Whether this error, including the source of a partial-send wrapper,
    /// reports a local invariant failure that terminalized the QUIC connection.
    pub fn is_internal_invariant_failure(&self) -> bool {
        let mut error = self;
        loop {
            match error {
                Self::InternalInvariant { .. } => return true,
                Self::StreamSendIncomplete { source, .. } => error = source.as_ref(),
                _ => return false,
            }
        }
    }
}

pub(crate) fn is_transient_host_io_kind(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
    )
}

// --- From impls for ? operator ---

impl From<std::io::Error> for QuicError {
    fn from(err: std::io::Error) -> Self {
        QuicError::Io(err)
    }
}

impl From<rustls::Error> for QuicError {
    fn from(err: rustls::Error) -> Self {
        QuicError::Tls(err)
    }
}

// --- Display ---

impl fmt::Display for QuicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QuicError::Io(e) => write!(f, "I/O error: {e}"),
            QuicError::Tls(e) => write!(f, "TLS error: {e}"),
            QuicError::Transport(code, reason) => {
                write!(f, "transport error {code}: {reason}")
            }
            QuicError::InvalidPacket(msg) => write!(f, "invalid packet: {msg}"),
            QuicError::UnauthenticatedDatagram { source } => {
                write!(f, "unauthenticated datagram: {source}")
            }
            QuicError::StreamReset(code) => write!(f, "stream reset with code {code}"),
            QuicError::StreamCancelled(code) => {
                write!(f, "stream cancelled locally with code {code}")
            }
            QuicError::ConnectionClosed { error_code, reason } => {
                write!(f, "connection closed: {error_code} ({reason})")
            }
            QuicError::InternalInvariant { reason } => {
                write!(
                    f,
                    "connection closed after internal invariant failure: {reason}"
                )
            }
            QuicError::ConnectionDraining => write!(f, "connection draining"),
            QuicError::ReactorShutdown => {
                write!(
                    f,
                    "terminal local reactor shutdown interrupted the operation"
                )
            }
            QuicError::InvalidFrame(msg) => write!(f, "invalid frame: {msg}"),
            QuicError::BufferTooSmall => write!(f, "buffer too small"),
            QuicError::RetiredReceiveCancellationCapacityExhausted { limit } => write!(
                f,
                "retired receive-cancellation notification capacity exhausted (limit: {limit})"
            ),
            QuicError::RetiredReceiveResetCapacityExhausted { limit } => write!(
                f,
                "retired receive-reset notification capacity exhausted (limit: {limit})"
            ),
            QuicError::CancelledReceiveCapacityExhausted { limit } => {
                write!(
                    f,
                    "cancelled receive-stream final-size capacity exhausted (limit: {limit})"
                )
            }
            QuicError::StreamSendIncomplete { written, source } => {
                write!(
                    f,
                    "stream send failed after accepting {written} bytes: {source}"
                )
            }
        }
    }
}

// --- Error trait ---

impl std::error::Error for QuicError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            QuicError::Io(e) => Some(e),
            QuicError::Tls(e) => Some(e),
            QuicError::UnauthenticatedDatagram { source } => Some(source.as_ref()),
            QuicError::StreamSendIncomplete { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    fn expected_drive_classification(
        error: &QuicError,
    ) -> (bool, bool, bool, Option<std::io::ErrorKind>, bool) {
        match error {
            QuicError::Io(source) => (
                true,
                matches!(
                    source.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ),
                matches!(
                    source.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ),
                Some(source.kind()),
                false,
            ),
            QuicError::UnauthenticatedDatagram { .. } => (true, true, false, None, false),
            QuicError::InternalInvariant { .. } => (false, false, false, None, true),
            QuicError::StreamSendIncomplete { source, .. } => expected_drive_classification(source),
            QuicError::Tls(_)
            | QuicError::Transport(_, _)
            | QuicError::InvalidPacket(_)
            | QuicError::StreamReset(_)
            | QuicError::StreamCancelled(_)
            | QuicError::ConnectionClosed { .. }
            | QuicError::ConnectionDraining
            | QuicError::ReactorShutdown
            | QuicError::InvalidFrame(_)
            | QuicError::BufferTooSmall
            | QuicError::RetiredReceiveCancellationCapacityExhausted { .. }
            | QuicError::RetiredReceiveResetCapacityExhausted { .. }
            | QuicError::CancelledReceiveCapacityExhausted { .. } => {
                (false, false, false, None, false)
            }
        }
    }

    #[test]
    fn from_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        let quic_err = QuicError::from(io_err);
        assert!(matches!(quic_err, QuicError::Io(_)));
        assert!(quic_err.source().is_some());
        assert!(quic_err.to_string().contains("I/O error"));
    }

    #[test]
    fn cloned_io_error_preserves_raw_os_error() {
        let raw_os_error = 12_345;
        let original = QuicError::Io(std::io::Error::from_raw_os_error(raw_os_error));
        let cloned = original.clone();

        assert!(matches!(
            cloned,
            QuicError::Io(error) if error.raw_os_error() == Some(raw_os_error)
        ));
    }

    #[test]
    fn cloned_custom_io_error_preserves_kind_and_diagnostic() {
        let original = QuicError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "custom deadline",
        ));
        let cloned = original.clone();

        assert!(matches!(
            cloned,
            QuicError::Io(error)
                if error.kind() == std::io::ErrorKind::TimedOut
                    && error.to_string() == "custom deadline"
        ));
    }

    #[test]
    fn cloned_requested_deadline_preserves_timeout_provenance() {
        let original = crate::deadline::requested_deadline_timeout("clone deadline sentinel")
            .with_stream_send_progress(7);
        let cloned = original.clone();

        assert!(crate::deadline::is_requested_deadline_timeout(&original));
        assert!(crate::deadline::is_requested_deadline_timeout(&cloned));
        assert_eq!(cloned.to_string(), original.to_string());
        assert_eq!(cloned.stream_send_progress(), Some(7));
    }

    #[test]
    fn cloned_custom_io_error_explicitly_flattens_its_source_chain() {
        #[derive(Debug)]
        struct Inner;

        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("inner clone sentinel")
            }
        }

        impl Error for Inner {}

        #[derive(Debug)]
        struct Outer(Inner);

        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("outer clone sentinel")
            }
        }

        impl Error for Outer {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&self.0)
            }
        }

        let original = std::io::Error::other(Outer(Inner));
        assert!(original.get_ref().and_then(Error::source).is_some());

        let cloned = clone_io_error(&original);
        assert_eq!(cloned.kind(), std::io::ErrorKind::Other);
        assert_eq!(cloned.to_string(), "outer clone sentinel");
        assert!(cloned.get_ref().and_then(Error::source).is_none());
    }

    #[test]
    fn cloned_tls_error_preserves_variant_and_diagnostic() {
        let original = QuicError::Tls(rustls::Error::General("tls clone sentinel".into()));
        let cloned = original.clone();

        assert!(matches!(
            &cloned,
            QuicError::Tls(rustls::Error::General(message))
                if message == "tls clone sentinel"
        ));
        assert_eq!(cloned.to_string(), original.to_string());
    }

    #[test]
    fn cloned_partial_send_recursively_preserves_progress_and_io_source() {
        let raw_os_error = 12_346;
        let original = QuicError::StreamSendIncomplete {
            written: 17,
            source: Box::new(QuicError::Io(std::io::Error::from_raw_os_error(
                raw_os_error,
            ))),
        };
        let cloned = original.clone();

        let QuicError::StreamSendIncomplete { written, source } = cloned else {
            panic!("cloned partial send lost its wrapper");
        };
        assert_eq!(written, 17);
        assert!(matches!(
            source.as_ref(),
            QuicError::Io(error) if error.raw_os_error() == Some(raw_os_error)
        ));
    }

    #[test]
    fn clone_preserves_every_current_variant_and_diagnostic() {
        let cases = vec![
            QuicError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "io clone sentinel",
            )),
            QuicError::Tls(rustls::Error::General("tls clone sentinel".into())),
            QuicError::Transport(
                TransportErrorCode::ProtocolViolation,
                "transport clone sentinel".into(),
            ),
            QuicError::InvalidPacket("packet clone sentinel".into()),
            QuicError::UnauthenticatedDatagram {
                source: Box::new(QuicError::InvalidPacket(
                    "unauthenticated clone sentinel".into(),
                )),
            },
            QuicError::StreamReset(17),
            QuicError::StreamCancelled(19),
            QuicError::ConnectionClosed {
                error_code: TransportErrorCode::ApplicationError,
                reason: "close clone sentinel".into(),
            },
            QuicError::InternalInvariant {
                reason: "invariant clone sentinel".into(),
            },
            QuicError::ConnectionDraining,
            QuicError::ReactorShutdown,
            QuicError::InvalidFrame("frame clone sentinel".into()),
            QuicError::BufferTooSmall,
            QuicError::RetiredReceiveCancellationCapacityExhausted { limit: 23 },
            QuicError::RetiredReceiveResetCapacityExhausted { limit: 29 },
            QuicError::CancelledReceiveCapacityExhausted { limit: 31 },
            QuicError::StreamSendIncomplete {
                written: 37,
                source: Box::new(QuicError::InvalidFrame("nested clone sentinel".into())),
            },
        ];

        for original in cases {
            let expected_classification = expected_drive_classification(&original);
            let expected_requested_deadline =
                crate::deadline::is_requested_deadline_timeout(&original);
            let expected_variant = std::mem::discriminant(&original);
            let expected_diagnostic = original.to_string();
            let cloned = original.clone();
            assert_eq!(std::mem::discriminant(&cloned), expected_variant);
            assert_eq!(cloned.to_string(), expected_diagnostic);
            for candidate in [&original, &cloned] {
                assert_eq!(
                    (
                        candidate.is_retryable_drive_error(),
                        candidate.is_retryable_direct_drive_error(),
                        candidate.is_transient_host_io_drive_error(),
                        candidate.host_io_drive_error_kind(),
                        candidate.is_internal_invariant_failure(),
                    ),
                    expected_classification,
                    "classifier drift for {candidate:?}",
                );
                assert_eq!(
                    crate::deadline::is_requested_deadline_timeout(candidate),
                    expected_requested_deadline,
                    "requested-deadline classifier drift for {candidate:?}",
                );
            }
        }
    }

    #[test]
    fn local_stream_cancellation_is_typed_and_rendered() {
        let error = QuicError::StreamCancelled(0x10c);
        assert_eq!(error.to_string(), "stream cancelled locally with code 268");
        assert!(error.source().is_none());
    }

    #[test]
    fn internal_invariant_classification_is_distinct_from_internal_error_close() {
        let invariant = QuicError::InternalInvariant {
            reason: "receive state diverged".into(),
        };
        assert!(invariant.is_internal_invariant_failure());
        assert!(invariant.to_string().contains("receive state diverged"));

        let wrapped_invariant = invariant.with_stream_send_progress(7);
        assert!(wrapped_invariant.is_internal_invariant_failure());

        let ordinary_close = QuicError::ConnectionClosed {
            error_code: TransportErrorCode::InternalError,
            reason: "packet number space exhausted".into(),
        };
        assert!(!ordinary_close.is_internal_invariant_failure());
    }

    #[test]
    fn cancelled_receive_capacity_is_typed_and_rendered() {
        let error = QuicError::CancelledReceiveCapacityExhausted { limit: 1024 };
        assert_eq!(
            error.to_string(),
            "cancelled receive-stream final-size capacity exhausted (limit: 1024)"
        );
        assert!(error.source().is_none());
    }

    #[test]
    fn retired_receive_cancellation_capacity_is_typed_and_rendered() {
        let error = QuicError::RetiredReceiveCancellationCapacityExhausted { limit: 1024 };
        assert_eq!(
            error.to_string(),
            "retired receive-cancellation notification capacity exhausted (limit: 1024)"
        );
        assert!(error.source().is_none());
    }

    #[test]
    fn retired_receive_reset_capacity_is_typed_and_rendered() {
        let error = QuicError::RetiredReceiveResetCapacityExhausted { limit: 1024 };
        assert_eq!(
            error.to_string(),
            "retired receive-reset notification capacity exhausted (limit: 1024)"
        );
        assert!(error.source().is_none());
    }

    #[test]
    fn partial_stream_send_reports_progress_and_source() {
        let error = QuicError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "send deadline",
        ))
        .with_stream_send_progress(7);

        assert_eq!(error.stream_send_progress(), Some(7));
        assert!(error.to_string().contains("after accepting 7 bytes"));
        assert!(error.source().is_some());
    }

    #[test]
    fn composing_stream_send_progress_flattens_the_error_chain() {
        let error = QuicError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "send deadline",
        ))
        .with_stream_send_progress(7)
        .with_stream_send_progress(5);

        assert_eq!(error.stream_send_progress(), Some(12));
        let QuicError::StreamSendIncomplete { source, .. } = &error else {
            panic!("missing stream-send progress wrapper");
        };
        assert!(matches!(source.as_ref(), QuicError::Io(_)));
        assert!(crate::deadline::is_requested_deadline_timeout(
            &crate::deadline::requested_deadline_timeout("deadline")
                .with_stream_send_progress(1)
                .with_stream_send_progress(2)
        ));
    }

    #[test]
    fn transport_error_code_roundtrip() {
        for code in [0x00, 0x01, 0x03, 0x0a, 0x10] {
            let tec = TransportErrorCode::from_u64(code);
            assert_eq!(tec.to_u64(), code);
        }
    }

    #[test]
    fn crypto_error_code_roundtrip() {
        let tec = TransportErrorCode::from_u64(0x0148); // TLS alert 72
        assert!(matches!(tec, TransportErrorCode::CryptoError(72)));
        assert_eq!(tec.to_u64(), 0x0148);
    }

    #[test]
    fn question_mark_converts_into_box_dyn_error() {
        fn returns_boxed() -> Result<(), Box<dyn Error>> {
            let err = QuicError::InvalidPacket("test".into());
            Err(err)?
        }
        let err = returns_boxed().unwrap_err();
        assert!(err.to_string().contains("invalid packet"));
    }

    #[test]
    fn retryable_drive_errors_do_not_claim_transport_teardown() {
        assert!(QuicError::Io(std::io::Error::other("host UDP failure")).is_retryable_drive_error());
        assert!(QuicError::UnauthenticatedDatagram {
            source: Box::new(QuicError::InvalidPacket("unauthenticated noise".into())),
        }
        .is_retryable_drive_error());
        assert!(
            QuicError::Io(std::io::Error::other("wrapped host UDP failure"))
                .with_stream_send_progress(1)
                .is_retryable_drive_error()
        );
        assert!(
            !QuicError::InvalidPacket("local packet construction failed".into())
                .is_retryable_drive_error()
        );
        assert!(!QuicError::Transport(
            TransportErrorCode::ProtocolViolation,
            "validated protocol failure".into(),
        )
        .is_retryable_drive_error());
        assert!(!QuicError::ConnectionDraining.is_retryable_drive_error());
        assert!(!QuicError::ReactorShutdown.is_retryable_drive_error());
    }

    #[test]
    fn reactor_shutdown_is_typed_distinctly_from_connection_draining() {
        let shutdown = QuicError::ReactorShutdown;
        assert_ne!(
            std::mem::discriminant(&shutdown),
            std::mem::discriminant(&QuicError::ConnectionDraining)
        );
        assert_eq!(
            shutdown.to_string(),
            "terminal local reactor shutdown interrupted the operation"
        );
        assert!(shutdown.source().is_none());

        // Partial-progress wrapping preserves the shutdown classification.
        let wrapped = QuicError::ReactorShutdown.with_stream_send_progress(3);
        assert_eq!(wrapped.stream_send_progress(), Some(3));
        assert!(matches!(
            &wrapped,
            QuicError::StreamSendIncomplete { source, .. }
                if matches!(source.as_ref(), QuicError::ReactorShutdown)
        ));
    }
}
