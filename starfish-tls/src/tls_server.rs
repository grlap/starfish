//! TLS server implementation for async streams.
//!
//! Provides `TlsServer<S>`, a wrapper that adds server-side TLS encryption
//! to any stream implementing `AsyncRead + AsyncWrite`. Performs automatic
//! handshake on construction and implements async read/write with timeout support.
//! Write shutdown sends close_notify before half-closing the transport.
//! An expired deadline at entry leaves output untouched. Drop the stream
//! after failure or cancellation during output. Interrupted ciphertext
//! writes make further writes and shutdown attempts return BrokenPipe.

use std::io;
use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use rustls::{ProtocolVersion, ServerConfig, ServerConnection, SupportedCipherSuite};
use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_write::AsyncWrite;
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use crate::error::TlsError;

/// TLS server that wraps an async stream
pub struct TlsServer<S> {
    connection: ServerConnection,
    stream: S,
    tls: crate::TlsIo,
}

impl<S> TlsServer<S>
where
    S: AsyncRead + AsyncWrite,
{
    /// Create a new TLS server without a handshake deadline.
    pub async fn new(stream: S, config: ServerConfig) -> Result<Self, TlsError> {
        Self::new_with_timeout(stream, config, &None).await
    }

    /// Create a TLS server with one optional I/O deadline for the entire handshake.
    /// Relative timeouts stay monotonic across short writes, flushes and reads.
    /// Explicit absolute deadlines retain their wall-clock value.
    pub async fn new_with_timeout(
        stream: S,
        config: ServerConfig,
        timeout: &Option<IOTimeout>,
    ) -> Result<Self, TlsError> {
        let budget = crate::Budget::new(timeout);
        // Create server connection
        let connection = ServerConnection::new(Arc::new(config))?;

        // Create server
        let mut server = Self {
            connection,
            stream,
            tls: Default::default(),
        };

        crate::handshake(
            &mut server.connection,
            &mut server.stream,
            &mut server.tls,
            budget,
        )
        .await?;
        Ok(server)
    }
}

impl<S> TlsServer<S> {
    /// Borrow the transport for non-consuming queries such as socket readiness.
    pub fn get_ref(&self) -> &S {
        &self.stream
    }

    /// Check for plaintext, unread ciphertext, an incomplete record, EOF
    /// or a TLS input failure without consuming bytes. An incomplete
    /// record still needs more input before a plaintext read can complete.
    pub fn has_buffered_input(&mut self) -> bool {
        self.tls.input.pending(&mut self.connection)
    }

    /// Returns the negotiated TLS protocol version, if the handshake has completed.
    pub fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.connection.protocol_version()
    }

    /// Returns the negotiated cipher suite, if the handshake has completed.
    pub fn negotiated_cipher_suite(&self) -> Option<SupportedCipherSuite> {
        self.connection.negotiated_cipher_suite()
    }

    /// Returns the peer's certificate chain, if available.
    pub fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        self.connection.peer_certificates()
    }

    /// Returns the negotiated ALPN protocol, if any.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.connection.alpn_protocol()
    }
}

// Implement AsyncRead for our TLS server
impl<S> AsyncRead for TlsServer<S>
where
    S: AsyncRead + AsyncWrite,
{
    /// Return buffered plaintext first. A zero or expired deadline returns
    /// `TimedOut` if the next step requires reading from the transport.
    async fn read_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        crate::read_plaintext(
            &mut self.connection,
            &mut self.stream,
            &mut self.tls.input,
            buf,
            timeout,
        )
        .await
    }
}

// Implement AsyncWrite for our TLS server
impl<S> AsyncWrite for TlsServer<S>
where
    S: AsyncRead + AsyncWrite,
{
    async fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        self.tls
            .write(
                &mut self.connection,
                &mut self.stream,
                buf,
                crate::Budget::new(timeout),
            )
            .await
    }

    async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        self.tls
            .flush(
                &mut self.connection,
                &mut self.stream,
                crate::Budget::new(timeout),
            )
            .await
    }

    async fn shutdown_write_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        self.tls
            .shutdown(
                &mut self.connection,
                &mut self.stream,
                crate::Budget::new(timeout),
            )
            .await
    }

    /// Flush `close_notify` without a deadline, leaving the transport open.
    /// Use `shutdown_write_with_timeout` for a timed write half-close.
    async fn close(&mut self) -> io::Result<()> {
        self.tls
            .close(&mut self.connection, &mut self.stream, crate::Budget(None))
            .await
    }
}
