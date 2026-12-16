//! Async TLS/SSL support for the Starfish reactor using rustls.
//!
//! Provides `TlsClient` and `TlsServer` wrappers that add TLS encryption
//! to any async stream implementing `AsyncRead + AsyncWrite`. Configure
//! trusted roots in rustls. A rejected peer certificate is reported as
//! [`TlsError::Tls`], while transport failures use [`TlsError::Io`].
//! For local tests, add the test certificate to a dedicated trust store.
//! Only the opt-in `dangerous-insecure-testing` feature exposes the
//! deprecated verifier that disables certificate and signature checks.
//! Reading into an empty buffer returns zero without touching the transport.
//! After buffered plaintext is drained, a peer's `close_notify` ends reads
//! cleanly. A transport EOF without that alert yields `UnexpectedEof`.
//! If rustls refuses ciphertext already read from the transport, the
//! input probe stays active. Reads return earlier authenticated plaintext
//! before reporting the failure locally.
//! An already expired deadline rejects output before it starts. Once output
//! starts, interruption is terminal. Drop the stream after an interrupted
//! write, flush or shutdown. This includes a transport flush with no
//! new ciphertext. After the final ciphertext write, the
//! transport decides whether its flush needs any remaining time.
//! After a successful close, reads can continue
//! and flush succeeds without touching the transport. A transport without
//! half-close support leaves the TLS close intact. A shutdown timeout
//! carrying [`WriteShutdownDeadlineElapsed`] allows a retry of the
//! remaining steps, including the alert if it has not been queued yet.

#![cfg_attr(doctest, doc = include_str!("../README.md"))]
#![cfg_attr(
    all(doctest, not(feature = "dangerous-insecure-testing")),
    doc = r#"
The default build excludes the legacy test verifier.

```compile_fail,E0432
use starfish_tls::accept_any_server_cert_verifier::AcceptAnyServerCertVerifier;
```
"#
)]

use std::io::{self, Read, Write};
use std::time::Instant;

use rustls::{ConnectionCommon, SideData};
use starfish_reactor::cooperative_io::{
    async_read::AsyncRead,
    async_write::{AsyncWrite, WriteShutdownDeadlineElapsed},
    io_timeout::{IODeadline, IOTimeout},
};

use crate::error::TlsError;

#[cfg(feature = "dangerous-insecure-testing")]
#[deprecated(
    note = "Disables certificate and signature verification. Use a test root store instead."
)]
pub mod accept_any_server_cert_verifier;
pub mod error;
pub mod tls_client;
pub mod tls_server;

/// Minimum transport read size. Records can span multiple reads.
const MIN_READ_BUF_SIZE: usize = 16384;

// rustls exposes plaintext availability but not pending record bytes.
// Count only the five-byte TLS header and its declared length across
// reads, including the handshake. rustls still validates every record.
// Neither allocation nor the length of a transport read depends on this hint.
#[derive(Default)]
struct RecordBoundary {
    header: [u8; 5],
    filled: usize,
    remaining: usize,
}

impl RecordBoundary {
    fn pending(&self) -> bool {
        self.filled != 0 || self.remaining != 0
    }

    // Only count bytes accepted by rustls. A refusal loses the unread
    // tail of this transport read, even at an otherwise idle boundary.
    fn ingest(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        bytes: &mut &[u8],
    ) -> io::Result<usize> {
        let before = *bytes;
        let n = conn.read_tls(bytes)?;
        self.observe(&before[..n]);
        Ok(n)
    }

    fn observe(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.remaining != 0 {
                let n = self.remaining.min(data.len());
                self.remaining -= n;
                data = &data[n..];
                continue;
            }
            let n = data.len().min(self.header.len() - self.filled);
            self.header[self.filled..self.filled + n].copy_from_slice(&data[..n]);
            self.filled += n;
            data = &data[n..];
            if self.filled == self.header.len() {
                self.remaining = u16::from_be_bytes([self.header[3], self.header[4]]) as usize;
                self.filled = 0;
            }
        }
    }
}

#[derive(Default)]
struct TlsInput {
    encrypted: Vec<u8>,
    // Ciphertext already read from the transport but not yet given to rustls.
    unread: std::ops::Range<usize>,
    record: RecordBoundary,
    failure: Option<io::Error>,
}

impl TlsInput {
    fn previous_failure() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "TLS input previously failed")
    }

    // Once the original error has been reported, reject all further
    // transport reads even at a clean record boundary.
    fn mark_failed(&mut self) {
        self.failure.get_or_insert_with(Self::previous_failure);
    }

    fn pending(&self, conn: &mut ConnectionCommon<impl SideData>) -> bool {
        self.failure.is_some()
            || !self.unread.is_empty()
            || self.record.pending()
            || !matches!(conn.reader().into_first_chunk(),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    }

    fn ingest_handshake(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        mut bytes: &[u8],
    ) -> Result<(), TlsError> {
        while !bytes.is_empty() {
            if self
                .record
                .ingest(conn, &mut bytes)
                .inspect_err(|_| self.mark_failed())?
                == 0
            {
                self.mark_failed();
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            if !bytes.is_empty() {
                conn.process_new_packets()
                    .inspect_err(|_| self.mark_failed())?;
            }
        }
        Ok(())
    }
}

// Both sides must flush their final flight (including a TLS 1.3 client
// Finished) even when rustls no longer reports a handshake in progress.
async fn handshake(
    conn: &mut ConnectionCommon<impl SideData>,
    stream: &mut (impl AsyncRead + AsyncWrite),
    tls: &mut TlsIo,
    budget: Budget,
) -> Result<(), TlsError> {
    let mut buf = [0; 4096];
    loop {
        conn.process_new_packets()?;
        if conn.wants_write() {
            tls.drain(conn, stream, || budget.remaining(), |_| Ok(()))
                .await?;
        }
        if !conn.is_handshaking() {
            return Ok(());
        }
        let count = stream
            .read_with_timeout(&mut buf, &budget.remaining()?)
            .await?;
        if count == 0 {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "EOF during handshake").into(),
            );
        }
        tls.input.ingest_handshake(conn, &buf[..count])?;
    }
}

// A single TLS operation may span many short transport reads or writes.
// Recompute relative waits without turning them into wall-clock deadlines.
#[derive(Clone, Copy)]
struct Budget(Option<IODeadline>);

impl Budget {
    fn new(timeout: &Option<IOTimeout>) -> Self {
        Self(timeout.map(|value| IODeadline::capture(value, Instant::now())))
    }

    fn remaining(&self) -> io::Result<Option<IOTimeout>> {
        self.0.map(IODeadline::remaining_io_timeout).transpose()
    }
}

#[derive(Default, PartialEq)]
enum WriteState {
    #[default]
    Open,
    Interrupted,
    AlertSent,
    Shutdown,
}

#[derive(Default)]
struct TlsIo {
    input: TlsInput,
    encrypted: Vec<u8>,
    state: WriteState,
}

impl TlsIo {
    fn prepare(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        budget: Budget,
    ) -> io::Result<()> {
        if self.state != WriteState::Open {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        budget.remaining()?;
        // rustls retains fatal input errors. Surface the cause before
        // accepting plaintext, queuing an alert or marking output interrupted.
        conn.process_new_packets().map_err(|error| {
            self.input.mark_failed();
            io::Error::other(error)
        })?;
        Ok(())
    }

    async fn write(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        stream: &mut impl AsyncWrite,
        buf: &[u8],
        budget: Budget,
    ) -> io::Result<usize> {
        self.prepare(conn, budget)?;
        self.drain(
            conn,
            stream,
            || budget.remaining(),
            |conn| conn.writer().write(buf),
        )
        .await
    }

    async fn flush(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        stream: &mut impl AsyncWrite,
        budget: Budget,
    ) -> io::Result<()> {
        // Both successful close states already drained the final alert.
        if matches!(self.state, WriteState::AlertSent | WriteState::Shutdown) {
            return Ok(());
        }
        self.prepare(conn, budget)?;
        self.drain(conn, stream, || budget.remaining(), |_| Ok(()))
            .await
    }

    async fn drain<S: SideData, T>(
        &mut self,
        conn: &mut ConnectionCommon<S>,
        stream: &mut impl AsyncWrite,
        remaining: impl Fn() -> io::Result<Option<IOTimeout>>,
        enqueue: impl FnOnce(&mut ConnectionCommon<S>) -> io::Result<T>,
    ) -> io::Result<T> {
        // Processing packets can consume the budget. Refuse before accepting
        // plaintext, queuing close_notify or removing ciphertext from rustls.
        // The first transport call receives the same running deadline.
        let mut timeout = remaining()?;
        let accepted = enqueue(conn)?;
        loop {
            self.encrypted.clear();
            if conn.write_tls(&mut self.encrypted)? == 0 {
                break;
            }
            let mut pending = &self.encrypted[..];
            while !pending.is_empty() {
                // From here cancellation or failure can mean partial delivery.
                self.state = WriteState::Interrupted;
                let n = stream.write_with_timeout(pending, &timeout).await?;
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                pending = &pending[n..];
                if !pending.is_empty() || conn.wants_write() {
                    timeout = remaining()?;
                }
            }
        }
        // A completed write can use up the budget. Pass the same running
        // deadline to the transport. A buffered writer must confirm
        // delivery even if rustls had no new ciphertext for this flush.
        self.state = WriteState::Interrupted;
        stream.flush_with_timeout(&timeout).await?;
        self.state = WriteState::Open;
        Ok(accepted)
    }

    async fn close(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        stream: &mut impl AsyncWrite,
        budget: Budget,
    ) -> io::Result<()> {
        match self.state {
            WriteState::Interrupted => return Err(io::ErrorKind::BrokenPipe.into()),
            WriteState::AlertSent | WriteState::Shutdown => return Ok(()),
            WriteState::Open => {}
        }
        self.prepare(conn, budget)?;
        self.drain(
            conn,
            stream,
            || budget.remaining(),
            |conn| {
                conn.send_close_notify();
                Ok(())
            },
        )
        .await?;
        self.state = WriteState::AlertSent;
        Ok(())
    }

    async fn shutdown(
        &mut self,
        conn: &mut ConnectionCommon<impl SideData>,
        stream: &mut impl AsyncWrite,
        budget: Budget,
    ) -> io::Result<()> {
        let retryable_timeout =
            || io::Error::new(io::ErrorKind::TimedOut, WriteShutdownDeadlineElapsed);
        if let Err(error) = self.close(conn, stream, budget).await {
            // Only a refusal before queuing the alert leaves output open.
            // A timeout during its write or flush can mean partial delivery.
            if self.state == WriteState::Open && error.kind() == io::ErrorKind::TimedOut {
                return Err(retryable_timeout());
            }
            return Err(error);
        }
        if self.state != WriteState::Shutdown {
            // The alert is fully flushed. No transport half-close has begun.
            let remaining = budget.remaining().map_err(|_| retryable_timeout())?;
            self.state = WriteState::Interrupted;
            if let Err(error) = stream.shutdown_write_with_timeout(&remaining).await {
                // Retry only a refused half-close. An unmarked timeout can
                // mean the transport already acted, so it stays terminal.
                if error.kind() == io::ErrorKind::Unsupported
                    || (error.kind() == io::ErrorKind::TimedOut
                        && error
                            .get_ref()
                            .is_some_and(|e| e.is::<WriteShutdownDeadlineElapsed>()))
                {
                    self.state = WriteState::AlertSent;
                }
                return Err(error);
            }
            self.state = WriteState::Shutdown;
        }
        Ok(())
    }
}

async fn read_plaintext(
    conn: &mut ConnectionCommon<impl SideData>,
    stream: &mut impl AsyncRead,
    input_state: &mut TlsInput,
    buf: &mut [u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let budget = Budget::new(timeout);
    read_plaintext_with_budget(conn, stream, input_state, buf, || budget.remaining()).await
}

async fn read_plaintext_with_budget(
    conn: &mut ConnectionCommon<impl SideData>,
    stream: &mut impl AsyncRead,
    input_state: &mut TlsInput,
    buf: &mut [u8],
    mut remaining: impl FnMut() -> io::Result<Option<IOTimeout>>,
) -> io::Result<usize> {
    loop {
        // rustls can authenticate several records before rejecting a later
        // one in the same transport read. Drain that prefix even on failure.
        match conn.reader().read(buf) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            result => return result,
        }
        if let Some(error) = input_state.failure.as_mut() {
            return Err(std::mem::replace(error, TlsInput::previous_failure()));
        }

        let encrypted = &mut input_state.encrypted;
        let mut pending = std::mem::take(&mut input_state.unread);
        if pending.is_empty() {
            encrypted.resize(buf.len().max(MIN_READ_BUF_SIZE), 0);
            let count = stream.read_with_timeout(encrypted, &remaining()?).await?;
            if count == 0 {
                // Let rustls distinguish transport EOF from close_notify.
                conn.read_tls(&mut io::empty())
                    .inspect_err(|_| input_state.mark_failed())?;
                return conn.reader().read(buf);
            }
            pending = 0..count;
        }
        let end = pending.end;
        let mut input = &encrypted[pending];
        let mut filled = 0;
        while !input.is_empty() {
            match input_state.record.ingest(conn, &mut input) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    input_state.failure = Some(error);
                    break;
                }
            }
            let state = match conn.process_new_packets() {
                Ok(state) => state,
                Err(error) => {
                    input_state.failure = Some(io::Error::other(error));
                    break;
                }
            };
            if state.plaintext_bytes_to_read() > 0 {
                filled += conn.reader().read(&mut buf[filled..])?;
                if filled == buf.len() {
                    // Drain queued plaintext before the next read_tls. Feeding
                    // the tail now could hit rustls's plaintext queue limit.
                    input_state.unread = end - input.len()..end;
                    break;
                }
            }
        }
        if filled > 0 {
            return Ok(filled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Budget, RecordBoundary, TlsIo};

    fn new_client() -> rustls::ClientConnection {
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::aws_lc_rs::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        rustls::ClientConnection::new(config.into(), "localhost".try_into().unwrap()).unwrap()
    }

    #[test]
    fn expiry_between_prepare_and_drain_preserves_queued_output() {
        use super::{AsyncWrite, IOTimeout, WriteState};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use std::io;
        use std::time::Duration;

        #[derive(Default)]
        struct Sink {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl AsyncWrite for Sink {
            async fn write_with_timeout(
                &mut self,
                buf: &[u8],
                _: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            async fn flush_with_timeout(&mut self, _: &Option<IOTimeout>) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let mut conn = new_client();
        let mut tls = TlsIo::default();
        let mut sink = Sink::default();
        // Exercise a queued ClientHello, then an empty flush. Inject expiry
        // at the drain boundary without depending on scheduler latency.
        for queued in [true, false] {
            tls.prepare(&mut conn, Budget(None)).unwrap();
            assert_eq!(conn.wants_write(), queued);
            let before = (sink.bytes.len(), sink.flushes);
            let expired = Budget::new(&Some(IOTimeout::Duration(Duration::ZERO)));
            let error = tls
                .drain(
                    &mut conn,
                    &mut sink,
                    || expired.remaining(),
                    |_| -> io::Result<()> { panic!("accepted new output after expiry") },
                )
                .unwrap_result()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(tls.state == WriteState::Open);
            assert_eq!(conn.wants_write(), queued);
            assert_eq!((sink.bytes.len(), sink.flushes), before);
            tls.flush(&mut conn, &mut sink, Budget(None))
                .unwrap_result()
                .unwrap();
            assert_eq!(sink.bytes.len() > before.0, queued);
            assert_eq!(sink.flushes, before.1 + 1);
        }
    }

    #[test]
    fn interrupted_empty_transport_flush_disables_output() {
        use super::{AsyncWrite, IOTimeout};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use std::future::Future;
        use std::io;
        use std::task::{Context, Waker};

        struct FlushOnly {
            cancel: bool,
            calls: usize,
        }
        impl AsyncWrite for FlushOnly {
            async fn write_with_timeout(
                &mut self,
                _: &[u8],
                _: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                panic!("unexpected ciphertext")
            }
            async fn flush_with_timeout(&mut self, _: &Option<IOTimeout>) -> io::Result<()> {
                self.calls += 1;
                if self.cancel {
                    std::future::pending().await
                } else {
                    Err(io::ErrorKind::TimedOut.into())
                }
            }
        }

        for cancel in [false, true] {
            let mut conn = new_client();
            // Consume the ClientHello before exercising a flush with no records.
            conn.write_tls(&mut io::sink()).unwrap();
            assert!(!conn.wants_write());
            let mut tls = TlsIo::default();
            let mut stream = FlushOnly { cancel, calls: 0 };
            let budget = Budget(None);
            {
                let flush = tls.flush(&mut conn, &mut stream, budget);
                if cancel {
                    let mut flush = std::pin::pin!(flush);
                    assert!(flush
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending());
                } else {
                    assert_eq!(
                        flush.unwrap_result().unwrap_err().kind(),
                        io::ErrorKind::TimedOut
                    );
                }
            }
            for error in [
                tls.write(&mut conn, &mut stream, b"x", budget)
                    .unwrap_result()
                    .unwrap_err(),
                tls.flush(&mut conn, &mut stream, budget)
                    .unwrap_result()
                    .unwrap_err(),
                tls.close(&mut conn, &mut stream, budget)
                    .unwrap_result()
                    .unwrap_err(),
                tls.shutdown(&mut conn, &mut stream, budget)
                    .unwrap_result()
                    .unwrap_err(),
            ] {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            }
            assert_eq!(stream.calls, 1);
        }
    }

    #[test]
    fn expiry_at_ciphertext_completion_preserves_the_transport_flush_result() {
        use super::{AsyncWrite, IOTimeout, WriteState};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use std::cell::Cell;
        use std::io;
        use std::time::{Duration, Instant};

        struct Sink<'a> {
            now: &'a Cell<Instant>,
            partial: bool,
            buffered: bool,
            wrote: bool,
            flushed: bool,
        }
        impl AsyncWrite for Sink<'_> {
            async fn write_with_timeout(
                &mut self,
                buf: &[u8],
                timeout: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                assert!(!self.wrote, "started a second write after the deadline");
                self.wrote = true;
                let Some(IOTimeout::Monotonic {
                    started_at,
                    duration,
                }) = *timeout
                else {
                    panic!("expected a running deadline");
                };
                assert_eq!(self.now.get(), started_at);
                self.now.set(started_at + duration);
                Ok(if self.partial { 1 } else { buf.len() })
            }

            async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
                let Some(IOTimeout::Monotonic {
                    started_at,
                    duration,
                }) = *timeout
                else {
                    panic!("expected the original running deadline");
                };
                assert_eq!(self.now.get(), started_at + duration);
                self.flushed = true;
                if self.buffered {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(())
            }
        }

        for (partial, buffered) in [(false, false), (false, true), (true, false)] {
            let mut conn = new_client();
            let mut tls = TlsIo::default();
            // Advance the same clock at write completion, independent of
            // the time taken to schedule the first write.
            let started_at = Instant::now();
            let duration = Duration::from_millis(100);
            let now = Cell::new(started_at);
            let remaining = || {
                if now.get() >= started_at + duration {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(Some(IOTimeout::Monotonic {
                    started_at,
                    duration,
                }))
            };
            let mut sink = Sink {
                now: &now,
                partial,
                buffered,
                wrote: false,
                flushed: false,
            };
            tls.prepare(&mut conn, Budget(None)).unwrap();
            let result = tls
                .drain(&mut conn, &mut sink, remaining, |_| Ok(()))
                .unwrap_result();
            assert!(sink.wrote);
            assert_eq!(sink.flushed, !partial);
            if partial || buffered {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
                assert_eq!(
                    tls.prepare(&mut conn, Budget(None)).unwrap_err().kind(),
                    io::ErrorKind::BrokenPipe
                );
            } else {
                result.unwrap();
                assert!(tls.state == WriteState::Open);
            }
        }
    }

    #[test]
    fn expiry_after_a_partial_tls_record_prevents_a_second_read() {
        use super::{read_plaintext_with_budget, AsyncRead, IOTimeout, TlsInput};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use std::{cell::Cell, io, time::Duration};

        struct Partial<'a>(&'a Cell<bool>);
        impl AsyncRead for Partial<'_> {
            async fn read_with_timeout(
                &mut self,
                buf: &mut [u8],
                timeout: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                assert!(matches!(timeout, Some(IOTimeout::Monotonic { .. })));
                assert!(!self.0.replace(true), "second read after expiry");
                buf[0] = 23;
                Ok(1)
            }
        }

        let delivered = Cell::new(false);
        let mut input = TlsInput::default();
        let error = read_plaintext_with_budget(
            &mut new_client(),
            &mut Partial(&delivered),
            &mut input,
            &mut [0],
            || {
                let duration = if delivered.get() {
                    Duration::ZERO
                } else {
                    Duration::MAX
                };
                Budget::new(&Some(IOTimeout::Duration(duration))).remaining()
            },
        )
        .unwrap_result()
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(delivered.get() && input.record.pending());
    }

    #[test]
    fn read_tls_failure_keeps_input_non_idle() {
        use super::{read_plaintext, AsyncRead, IOTimeout, TlsInput};
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use std::io;

        const RECORD: &[u8] = &[21, 3, 3, 0, 2, 2, 40];
        #[derive(Default)]
        struct Stream(usize);
        impl AsyncRead for Stream {
            async fn read_with_timeout(
                &mut self,
                buf: &mut [u8],
                _: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                self.0 += 1;
                buf[..RECORD.len()].copy_from_slice(RECORD);
                Ok(RECORD.len())
            }
        }

        for handshake in [false, true] {
            let mut conn = new_client();
            // Fill the rustls deframer without processing packets. Even a
            // whole record will now be refused before any bytes are taken.
            let mut data = &[0; 65536][..];
            let refusal = loop {
                match conn.read_tls(&mut data) {
                    Ok(0) => panic!("expected rustls backpressure"),
                    Ok(_) => continue,
                    Err(error) => break error,
                }
            };
            let mut input = TlsInput::default();
            let mut stream = Stream::default();
            assert!(!input.pending(&mut conn));
            let error = if handshake {
                let Err(super::TlsError::Io(error)) = input.ingest_handshake(&mut conn, RECORD)
                else {
                    panic!("expected the original read_tls I/O refusal");
                };
                error
            } else {
                read_plaintext(&mut conn, &mut stream, &mut input, &mut [0], &None)
                    .unwrap_result()
                    .unwrap_err()
            };
            assert_eq!(error.kind(), refusal.kind());
            assert_eq!(error.to_string(), refusal.to_string());
            assert!(!input.record.pending());
            assert!(input.pending(&mut conn));
            let retry = read_plaintext(&mut conn, &mut stream, &mut input, &mut [0], &None)
                .unwrap_result()
                .unwrap_err();
            assert_eq!(retry.kind(), io::ErrorKind::InvalidData);
            assert_eq!(stream.0, usize::from(!handshake));
        }
    }

    #[test]
    fn handshake_packet_error_with_unread_input_preserves_tls_cause() {
        let mut conn = new_client();
        let mut input = super::TlsInput::default();
        // Exceed one read_tls call so ingest_handshake must process the
        // fatal handshake_failure alert before accepting the remaining bytes.
        let mut bytes = vec![0; 65536];
        bytes[..7].copy_from_slice(&[21, 3, 3, 0, 2, 2, 40]);
        let error = input.ingest_handshake(&mut conn, &bytes).unwrap_err();
        assert!(
            matches!(
                error,
                super::TlsError::Tls(rustls::Error::AlertReceived(
                    rustls::AlertDescription::HandshakeFailure
                ))
            ),
            "{error:?}"
        );
        assert!(input.failure.is_some());
        assert!(input.pending(&mut conn));
    }

    #[test]
    fn fatal_packet_seen_during_output_preparation_marks_input_failed() {
        let mut conn = new_client();
        let mut tls = TlsIo::default();
        // Stage a complete fatal handshake_failure alert without running
        // the read path's process_new_packets first.
        let alert = [21, 3, 3, 0, 2, 2, 40];
        assert_eq!(conn.read_tls(&mut alert.as_slice()).unwrap(), alert.len());
        assert!(!tls.input.pending(&mut conn));
        let fatal = tls.prepare(&mut conn, Budget(None)).unwrap_err();
        assert!(fatal.get_ref().unwrap().is::<rustls::Error>());
        assert!(tls.input.pending(&mut conn));
        assert_eq!(
            tls.prepare(&mut conn, Budget(None))
                .unwrap_err()
                .to_string(),
            fatal.to_string()
        );
    }

    #[test]
    fn incomplete_record_survives_every_header_and_body_split() {
        let record = [23, 3, 3, 0, 3, 1, 2, 3];
        for prefix in 1..record.len() {
            for split in 0..=prefix {
                let mut state = RecordBoundary::default();
                state.observe(&record[..split]);
                state.observe(&record[split..prefix]);
                assert!(state.pending());
                state.observe(&record[prefix..]);
                assert!(!state.pending());
                state.observe(&[&record[..], &record[..prefix]].concat());
                assert!(state.pending());
            }
        }
    }
}
