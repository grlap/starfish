//! HTTP/1.1 connection with keep-alive management.
//!
//! [`H1Connection`] wraps any `AsyncRead + AsyncWrite` stream and tracks
//! keep-alive state across multiple request/response exchanges. Tracks
//! last activity and peer idle timeouts. The unified client checks socket
//! readiness separately when it takes a connection out of the pool.

use std::time::{Duration, Instant};

use starfish_reactor::cooperative_io::async_read::AsyncRead;
use starfish_reactor::cooperative_io::async_write::AsyncWrite;

#[cfg(test)]
type AfterEncode<S> = Box<dyn FnOnce(&mut H1Connection<S>) + Send + Sync>;

/// An HTTP/1.1 connection wrapping an underlying stream.
pub struct H1Connection<S> {
    /// The underlying transport stream.
    pub(crate) stream: S,
    /// Whether keep-alive is enabled for this connection.
    pub(crate) keep_alive: bool,
    /// Number of request/response exchanges completed on this connection.
    pub(crate) request_count: u64,
    /// Maximum number of requests allowed (from Keep-Alive header), if any.
    pub(crate) max_requests: Option<u64>,
    /// Peer-provided upper bound on idle reuse after the last response.
    pub(crate) idle_timeout: Option<Duration>,
    /// When this connection last completed a request/response exchange.
    pub(crate) last_activity: Instant,
    #[cfg(test)]
    pub(crate) after_encode: Option<AfterEncode<S>>,
}

impl<S: AsyncRead + AsyncWrite> H1Connection<S> {
    /// Create a new H1Connection wrapping the given stream.
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            keep_alive: true,
            request_count: 0,
            max_requests: None,
            idle_timeout: None,
            last_activity: Instant::now(),
            #[cfg(test)]
            after_encode: None,
        }
    }

    /// Whether this connection can be reused for another request.
    /// The peer's idle cutoff applies even outside a pool. Only pooled
    /// connections have an additional local idle limit.
    pub fn is_reusable(&self) -> bool {
        if !self.keep_alive {
            return false;
        }
        if let Some(max) = self.max_requests {
            if self.request_count >= max {
                return false;
            }
        }
        self.idle_timeout.is_none() || self.is_likely_healthy(Duration::MAX)
    }

    /// Whether the connection is likely still alive based on idle time.
    ///
    /// The local idle limit and the peer's Keep-Alive timeout both apply.
    /// Retire one second before the peer's advertised cutoff to allow for
    /// transit time. Hints of one second or less disable idle reuse.
    pub fn is_likely_healthy(&self, idle_timeout: Duration) -> bool {
        self.is_likely_healthy_at(Instant::now(), idle_timeout)
    }

    pub(crate) fn is_likely_healthy_at(&self, now: Instant, idle_timeout: Duration) -> bool {
        now.saturating_duration_since(self.last_activity) < self.idle_limit(idle_timeout)
    }

    fn idle_limit(&self, local: Duration) -> Duration {
        self.idle_timeout.map_or(local, |peer| {
            local.min(peer.saturating_sub(Duration::from_secs(1)))
        })
    }

    /// Update the last activity timestamp to now.
    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Latch keep-alive state from response headers or transport health.
    ///
    /// Once disabled, reuse cannot be resurrected by a later exchange.
    pub fn update_keep_alive(&mut self, keep_alive: bool) {
        self.keep_alive &= keep_alive;
    }

    /// Increment the request counter.
    pub fn increment_request_count(&mut self) {
        self.request_count += 1;
    }

    /// Get a mutable reference to the underlying stream.
    pub fn stream_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    /// Consume the connection and return the underlying stream.
    pub fn into_stream(self) -> S {
        self.stream
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{AsyncRead, AsyncWrite, Duration, H1Connection};
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

    impl<S> H1Connection<S> {
        /// Simulate idle time before a real send. If the clock cannot
        /// represent the earlier activity, shorten the peer hint by the
        /// same amount so the remaining window stays equivalent.
        pub(crate) fn elapse_peer_idle(&mut self, age: Duration) {
            if let Some(earlier) = self.last_activity.checked_sub(age) {
                self.last_activity = earlier;
            } else {
                let hint = self.idle_timeout.as_mut().expect("peer idle hint");
                *hint = hint.saturating_sub(age);
            }
        }
    }

    /// Minimal mock stream for testing H1Connection (not async-dependent).
    pub(crate) struct MockStream;
    impl AsyncRead for MockStream {
        async fn read_with_timeout(
            &mut self,
            _buf: &mut [u8],
            _timeout: &Option<IOTimeout>,
        ) -> std::io::Result<usize> {
            Ok(0)
        }
    }
    impl AsyncWrite for MockStream {
        async fn write_with_timeout(
            &mut self,
            buf: &[u8],
            _timeout: &Option<IOTimeout>,
        ) -> std::io::Result<usize> {
            Ok(buf.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::MockStream;
    use super::*;
    use std::time::Duration;

    #[test]
    fn new_connection_is_reusable() {
        let conn = H1Connection::new(MockStream);
        assert!(conn.is_reusable());
    }

    #[test]
    fn not_reusable_after_keep_alive_disabled() {
        let mut conn = H1Connection::new(MockStream);
        conn.update_keep_alive(false);
        conn.update_keep_alive(true);
        assert!(!conn.is_reusable());
    }

    #[test]
    fn reusable_under_max_requests() {
        let mut conn = H1Connection::new(MockStream);
        conn.max_requests = Some(3);
        conn.increment_request_count();
        conn.increment_request_count();
        assert!(conn.is_reusable()); // 2 < 3
    }

    #[test]
    fn not_reusable_at_max_requests() {
        let mut conn = H1Connection::new(MockStream);
        conn.max_requests = Some(2);
        conn.increment_request_count();
        conn.increment_request_count();
        assert!(!conn.is_reusable()); // 2 >= 2
    }

    #[test]
    fn not_reusable_over_max_requests() {
        let mut conn = H1Connection::new(MockStream);
        conn.max_requests = Some(1);
        conn.increment_request_count();
        conn.increment_request_count();
        assert!(!conn.is_reusable()); // 2 >= 1
    }

    #[test]
    fn reusable_no_max_with_many_requests() {
        let mut conn = H1Connection::new(MockStream);
        for _ in 0..100 {
            conn.increment_request_count();
        }
        assert!(conn.is_reusable()); // no max_requests set
    }

    #[test]
    fn into_stream_returns_stream() {
        let conn = H1Connection::new(MockStream);
        let _stream: MockStream = conn.into_stream();
    }

    #[test]
    fn peer_timeout_margin_never_extends_the_local_limit() {
        let mut conn = H1Connection::new(MockStream);
        let local = Duration::from_secs(60);
        assert_eq!(conn.idle_limit(local), local);
        for (seconds, limit) in [(0, 0), (1, 0), (2, 1), (60, 59), (90, 60)] {
            conn.idle_timeout = Some(Duration::from_secs(seconds));
            assert_eq!(conn.idle_limit(local), Duration::from_secs(limit));
            if limit == 0 {
                assert!(!conn.is_likely_healthy(local));
            }
        }
    }

    #[test]
    fn is_likely_healthy_true_for_recent() {
        let conn = H1Connection::new(MockStream);
        assert!(conn.is_likely_healthy(Duration::from_secs(60)));
    }

    #[test]
    fn is_likely_healthy_false_for_expired() {
        let conn = H1Connection::new(MockStream);
        let ttl = Duration::from_secs(60);
        assert!(!conn.is_likely_healthy_at(conn.last_activity + ttl, ttl));
    }

    #[test]
    fn touch_resets_last_activity() {
        let mut conn = H1Connection::new(MockStream);
        // Use a future sentinel so even a coarse clock can detect a no-op.
        conn.last_activity += Duration::from_secs(120);
        let before = Instant::now();
        conn.touch();
        assert!((before..=Instant::now()).contains(&conn.last_activity));
        assert!(conn.is_likely_healthy(Duration::from_secs(60)));
    }
}
