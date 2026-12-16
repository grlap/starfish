//! TLS client implementation for async streams.
//!
//! Provides `TlsClient<S>`, a wrapper that adds TLS encryption to any stream
//! implementing `AsyncRead + AsyncWrite`. Performs automatic handshake on
//! construction and implements async read/write traits with timeout support.
//! Idle clients can inspect buffered input and the underlying transport.
//! Write shutdown sends close_notify before half-closing the transport.
//! An expired deadline at entry leaves output untouched. Drop the stream
//! after failure or cancellation during output. Interrupted ciphertext
//! writes make further writes and shutdown attempts return BrokenPipe.

use std::io;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, ProtocolVersion, SupportedCipherSuite};
use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_write::AsyncWrite;
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

use crate::error::TlsError;

// Create a TLS client that wraps an async stream
pub struct TlsClient<S> {
    connection: ClientConnection,
    stream: S,
    tls: crate::TlsIo,
}

impl<S> TlsClient<S>
where
    S: AsyncRead + AsyncWrite,
{
    /// Create a new TLS client without a handshake deadline.
    pub async fn new(
        stream: S,
        config: ClientConfig,
        server_name_string: impl Into<String>,
    ) -> Result<Self, TlsError> {
        Self::new_with_timeout(stream, config, server_name_string, &None).await
    }

    /// Create a TLS client with one optional I/O deadline for the entire handshake.
    /// Relative timeouts stay monotonic across short writes, flushes and reads.
    /// Explicit absolute deadlines retain their wall-clock value.
    pub async fn new_with_timeout(
        stream: S,
        config: ClientConfig,
        server_name_string: impl Into<String>,
        timeout: &Option<IOTimeout>,
    ) -> Result<Self, TlsError> {
        let budget = crate::Budget::new(timeout);
        // Parse server name.
        //
        let server_name = ServerName::try_from(server_name_string.into())?;

        // Create TLS connection.
        //
        let connection = ClientConnection::new(Arc::new(config), server_name)?;

        // Create client.
        //
        let mut client = Self {
            connection,
            stream,
            tls: Default::default(),
        };

        crate::handshake(
            &mut client.connection,
            &mut client.stream,
            &mut client.tls,
            budget,
        )
        .await?;
        Ok(client)
    }
}

impl<S> TlsClient<S> {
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

impl<S> AsyncRead for TlsClient<S>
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

impl<S> AsyncWrite for TlsClient<S>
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
