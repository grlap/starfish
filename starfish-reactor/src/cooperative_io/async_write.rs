//! Asynchronous write trait and extension methods.
//!
//! Defines `AsyncWrite` for cooperative non-blocking writes with optional timeouts,
//! and `AsyncWriteExtension` providing convenience methods like `write_all`.
//! Write shutdown allows a transport to finish output while remaining readable.

use std::future::Future;
use std::io;

use super::io_timeout::IOTimeout;

/// A [`io::ErrorKind::TimedOut`] payload indicating that the remaining
/// write shutdown can safely be retried with a fresh deadline. A wrapper
/// may already have sent its final protocol records. Retrying shutdown
/// must not replay those records. A completed protocol close stays closed.
#[derive(Debug)]
pub struct WriteShutdownDeadlineElapsed;

impl std::fmt::Display for WriteShutdownDeadlineElapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("write shutdown deadline elapsed before half-close")
    }
}

impl std::error::Error for WriteShutdownDeadlineElapsed {}

pub trait AsyncWrite {
    /// Attempts to write the contents of `buf` into this writer.
    /// Returns the number of bytes written or an error.
    ///
    fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<usize>>;

    fn flush_with_timeout(
        &mut self,
        _: &Option<IOTimeout>,
    ) -> impl std::future::Future<Output = io::Result<()>> {
        async { Ok(()) }
    }

    /// Finish writes while allowing the owner to read the peer's remaining data.
    /// The default returns `Unsupported`. Transports that support a half-close should
    /// finish their protocol output and shut down the underlying write side.
    /// A `TimedOut` error alone does not guarantee the transport is untouched.
    /// Use [`WriteShutdownDeadlineElapsed`] to signal a retryable half-close.
    fn shutdown_write_with_timeout(
        &mut self,
        _timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<()>> {
        async { Err(io::ErrorKind::Unsupported.into()) }
    }

    fn close(&mut self) -> impl std::future::Future<Output = io::Result<()>> {
        self.flush_with_timeout(&None)
    }
}

pub trait AsyncWriteExtension: AsyncWrite {
    fn write_all_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> impl Future<Output = io::Result<()>> {
        async move {
            let mut written = 0;
            while written < buf.len() {
                match self.write_with_timeout(&buf[written..], timeout).await? {
                    0 => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write whole buffer",
                        ));
                    }
                    n => written += n,
                }
            }
            Ok(())
        }
    }

    fn write(&mut self, buf: &[u8]) -> impl Future<Output = io::Result<usize>> {
        self.write_with_timeout(buf, &None)
    }

    fn write_all(&mut self, buf: &[u8]) -> impl Future<Output = io::Result<()>> {
        self.write_all_with_timeout(buf, &None)
    }

    fn flush(&mut self) -> impl std::future::Future<Output = io::Result<()>> {
        self.flush_with_timeout(&None)
    }
}

// Implement the extension trait for all types that implement AsyncWrite.
//
impl<T: AsyncWrite> AsyncWriteExtension for T {}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    #[test]
    fn a_flush_only_writer_cannot_claim_a_half_close() {
        struct Sink;
        impl AsyncWrite for Sink {
            async fn write_with_timeout(
                &mut self,
                buf: &[u8],
                _: &Option<IOTimeout>,
            ) -> io::Result<usize> {
                Ok(buf.len())
            }
        }
        let error = Sink
            .shutdown_write_with_timeout(&None)
            .unwrap_result()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
}
