//! Flow control (RFC 9000 §4).
//!
//! QUIC has two levels of flow control:
//! - **Connection-level**: limits total data across all streams
//! - **Stream-level**: limits data on each individual stream
//!
//! Credits are granted via MAX_DATA and MAX_STREAM_DATA frames.
//! Highest received offsets charge both limits immediately, including gaps.
//! Connection credit is checked before reassembly admission and charged only
//! after the data passes both checks.
//! Only reads and deliberate discards replenish either window. BLOCKED hints
//! can expedite an update but never increase the amount released.
//! Locally abandoned streams stop receiving per-stream credit, while their
//! accepted-and-discarded bytes still advance connection credit so unrelated
//! live streams cannot be starved.

fn next_limit(consumed: u64, window: u64) -> u64 {
    consumed.saturating_add(window).min(crate::MAX_VARINT)
}

/// Batch at half a window, or sooner when the remaining credit is small.
/// A sender can stop short of the limit without emitting a BLOCKED frame.
fn pending_limit(consumed: u64, received: u64, limit: u64, window: u64) -> Option<u64> {
    let next = next_limit(consumed, window);
    let released = next.saturating_sub(limit);
    let remaining = limit.saturating_sub(received);
    (released > 0
        && (released >= window.div_ceil(2)
            || released >= remaining
            || remaining <= (window / 8).min(64 * 1024)))
    .then_some(next)
}

/// Connection-level flow control state.
#[derive(Debug)]
pub struct ConnectionFlowControl {
    /// Maximum data the peer allows us to send (their MAX_DATA).
    send_max: u64,
    /// Total bytes we have sent across all streams.
    sent: u64,
    /// Maximum data we allow the peer to send (our MAX_DATA).
    recv_max: u64,
    /// Total bytes received across all streams.
    received: u64,
    /// Sum of released offsets, including retired streams.
    consumed: u64,
    /// The initial window size for auto-tuning.
    initial_window: u64,
}

impl ConnectionFlowControl {
    pub(crate) fn initial_receive_window(&self) -> u64 {
        self.initial_window
    }

    pub fn new(initial_send_max: u64, initial_recv_max: u64) -> Self {
        Self {
            send_max: initial_send_max,
            sent: 0,
            recv_max: initial_recv_max,
            received: 0,
            consumed: 0,
            initial_window: initial_recv_max,
        }
    }

    /// How many bytes we can still send at the connection level.
    pub fn send_window(&self) -> u64 {
        self.send_max.saturating_sub(self.sent)
    }

    /// Record that we sent `n` bytes.
    pub fn on_data_sent(&mut self, n: u64) {
        self.sent += n;
    }

    /// Update the send limit (peer sent MAX_DATA).
    pub fn update_send_max(&mut self, new_max: u64) {
        if new_max > self.send_max {
            self.send_max = new_max;
        }
    }

    /// Includes bytes reserved for queued frames and bytes in flight.
    pub(crate) fn exceeds_send_limit(&self) -> bool {
        self.sent > self.send_max
    }

    /// Set the send limit from peer transport parameters.
    pub fn set_send_max(&mut self, new_max: u64) {
        self.send_max = new_max;
    }

    /// Check aggregate credit before reserving local reassembly resources.
    pub(crate) fn can_receive(&self, n: u64) -> bool {
        self.received
            .checked_add(n)
            .is_some_and(|total| total <= self.recv_max)
    }

    /// Record that we received `n` new bytes from the peer at the connection
    /// level. The caller is responsible for computing the delta (new bytes
    /// only) so that retransmissions are not double-counted.
    ///
    /// Returns `false`, without changing the receive total, when adding `n`
    /// would overflow or exceed the advertised connection receive limit.
    #[must_use]
    pub fn on_data_received(&mut self, n: u64) -> bool {
        if !self.can_receive(n) {
            return false;
        }
        self.received += n;
        true
    }

    /// Release a contiguous read or a discarded prefix exactly once at both
    /// levels. Sparse gaps stay charged until read or explicitly abandoned.
    pub(crate) fn consume_through(&mut self, stream: &mut StreamFlowControl, offset: u64) {
        let end = offset.min(stream.received);
        if end > stream.consumed {
            self.consumed += end - stream.consumed;
            stream.consumed = end;
        }
    }

    pub(crate) fn discard_received(&mut self, stream: &mut StreamFlowControl) {
        self.consume_through(stream, stream.received);
    }

    /// Return released connection credit before a peer runs out of room.
    pub fn should_send_max_data(&self) -> Option<u64> {
        pending_limit(
            self.consumed,
            self.received,
            self.recv_max,
            self.initial_window,
        )
    }

    /// Commit a MAX_DATA update that we're about to send.
    pub fn commit_max_data(&mut self, new_max: u64) {
        self.recv_max = new_max;
    }

    /// Resend the current limit or advertise any newly released credit early.
    /// Treat the peer's `blocked_at` only as a trigger. Using it as the base
    /// for MAX_DATA would let the peer bypass the local receive window.
    pub fn update_from_data_blocked(&mut self, blocked_at: u64) -> Option<u64> {
        if blocked_at >= self.recv_max {
            self.recv_max = self
                .recv_max
                .max(next_limit(self.consumed, self.initial_window));
        }
        Some(self.recv_max)
    }

    /// Check if the peer has exceeded our flow control limit.
    #[cfg(test)]
    pub(crate) fn check_recv_limit(&self) -> bool {
        self.received <= self.recv_max
    }
}

/// Per-stream flow control state.
#[derive(Debug)]
pub struct StreamFlowControl {
    /// Maximum data the peer allows us to send on this stream.
    send_max: u64,
    /// Bytes sent on this stream.
    sent: u64,
    /// Maximum data we allow the peer to send on this stream.
    recv_max: u64,
    /// Highest byte offset received on this stream (`offset + data.len()`).
    /// RFC 9000 §4.1: flow control is based on the maximum offset, not
    /// cumulative bytes, so retransmissions at overlapping offsets are not
    /// double-counted.
    received: u64,
    /// Highest offset released by a read or deliberate discard.
    consumed: u64,
    /// Initial window for auto-tuning.
    initial_window: u64,
}

impl StreamFlowControl {
    pub fn new(initial_send_max: u64, initial_recv_max: u64) -> Self {
        Self {
            send_max: initial_send_max,
            sent: 0,
            recv_max: initial_recv_max,
            received: 0,
            consumed: 0,
            initial_window: initial_recv_max,
        }
    }

    /// How many bytes we can still send on this stream.
    pub fn send_window(&self) -> u64 {
        self.send_max.saturating_sub(self.sent)
    }

    /// Record bytes sent.
    pub fn on_data_sent(&mut self, n: u64) {
        self.sent += n;
    }

    /// Update the send limit (peer sent MAX_STREAM_DATA).
    pub fn update_send_max(&mut self, new_max: u64) {
        if new_max > self.send_max {
            self.send_max = new_max;
        }
    }

    /// Includes bytes reserved for queued frames and bytes in flight.
    pub(crate) fn exceeds_send_limit(&self) -> bool {
        self.sent > self.send_max
    }

    /// Set the send limit from peer transport parameters.
    pub fn set_send_max(&mut self, new_max: u64) {
        self.send_max = new_max;
    }

    /// Test helper that updates the highest byte offset received on this stream.
    ///
    /// Returns the number of *new* bytes (the delta) that connection-level flow
    /// control should charge, or `None` when `offset + len` is not representable.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn on_data_received(&mut self, offset: u64, len: u64) -> Option<u64> {
        let end = offset.checked_add(len)?;
        Some(self.commit_receive_through(end))
    }

    /// Commit the already-validated highest received offset `end`.
    ///
    /// Returns the same connection-level delta projected by
    /// [`Self::received_delta_to`]. Callers that already computed `end` use
    /// this helper so validation and mutation share one value. The validated
    /// end must come from checked peer-controlled range arithmetic; silently
    /// saturating it would corrupt receive accounting. Overlapping or
    /// retransmitted ranges return zero and are not charged twice (RFC 9000
    /// section 4.1).
    #[must_use]
    pub fn commit_receive_through(&mut self, end: u64) -> u64 {
        if end > self.received {
            let delta = end - self.received;
            self.received = end;
            delta
        } else {
            0
        }
    }

    /// Additional connection-level credit charged if the stream's highest
    /// received offset advances to `end`.
    pub fn received_delta_to(&self, end: u64) -> u64 {
        end.saturating_sub(self.received)
    }

    /// Whether advancing the stream's highest received offset to `end` stays
    /// within the advertised stream receive limit.
    pub fn can_receive_through(&self, end: u64) -> bool {
        end.max(self.received) <= self.recv_max
    }

    /// Check whether we should send MAX_STREAM_DATA.
    pub fn should_send_max_stream_data(&self) -> Option<u64> {
        pending_limit(
            self.consumed,
            self.received,
            self.recv_max,
            self.initial_window,
        )
    }

    /// Commit a MAX_STREAM_DATA update.
    pub fn commit_max_stream_data(&mut self, new_max: u64) {
        self.recv_max = new_max;
    }

    /// A STREAM_DATA_BLOCKED hint can advertise only credit already released.
    /// Deriving MAX_STREAM_DATA from the untrusted `blocked_at` offset would
    /// let a peer grow the window without the application consuming data.
    pub fn update_from_stream_data_blocked(&mut self, blocked_at: u64) -> Option<u64> {
        if blocked_at >= self.recv_max {
            self.recv_max = self
                .recv_max
                .max(next_limit(self.consumed, self.initial_window));
        }
        Some(self.recv_max)
    }

    /// Check if the peer has exceeded this stream's flow control limit.
    #[cfg(test)]
    pub(crate) fn check_recv_limit(&self) -> bool {
        self.received <= self.recv_max
    }

    #[cfg(test)]
    pub(crate) fn recv_max(&self) -> u64 {
        self.recv_max
    }

    /// Highest byte offset received on the stream.
    pub fn received_max_offset(&self) -> u64 {
        self.received
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_flow_control_basic() {
        let mut fc = ConnectionFlowControl::new(1000, 1000);
        assert_eq!(fc.send_window(), 1000);

        fc.on_data_sent(300);
        assert_eq!(fc.send_window(), 700);

        fc.update_send_max(2000);
        assert_eq!(fc.send_window(), 1700);
    }

    #[test]
    fn connection_flow_control_recv_limit() {
        let mut fc = ConnectionFlowControl::new(1000, 1000);
        assert!(fc.on_data_received(500));
        assert!(fc.check_recv_limit());

        assert!(!fc.on_data_received(501));
        assert!(fc.check_recv_limit());
    }

    #[test]
    fn connection_flow_control_auto_extend() {
        let mut fc = ConnectionFlowControl::new(1000, 1000);
        // Threshold = 1000 - 500 = 500
        assert!(fc.on_data_received(499));
        assert!(fc.should_send_max_data().is_none());

        assert!(fc.on_data_received(1));
        assert!(fc.should_send_max_data().is_none());
        let mut stream = StreamFlowControl::new(0, 1000);
        assert_eq!(stream.commit_receive_through(500), 500);
        fc.consume_through(&mut stream, 500);
        let new_max = fc.should_send_max_data().unwrap();
        assert_eq!(new_max, 500 + 1000);
        fc.commit_max_data(new_max);
    }

    #[test]
    fn connection_receive_projection_rejects_overflow_without_mutation() {
        let mut fc = ConnectionFlowControl::new(0, u64::MAX);
        assert!(fc.on_data_received(u64::MAX - 1));

        assert!(fc.check_recv_limit());
        assert!(!fc.on_data_received(2));
        assert!(fc.check_recv_limit());
    }

    #[test]
    fn short_of_either_limit_a_small_read_reopens_credit_without_blocked_hints() {
        let mut fc = ConnectionFlowControl::new(0, 1024);
        let mut stream = StreamFlowControl::new(0, 1024);
        assert!(fc.on_data_received(stream.commit_receive_through(1016)));
        assert_eq!(fc.should_send_max_data(), None);
        assert_eq!(stream.should_send_max_stream_data(), None);
        fc.consume_through(&mut stream, 3);
        assert_eq!(fc.should_send_max_data(), Some(1027));
        assert_eq!(stream.should_send_max_stream_data(), Some(1027));
        fc.commit_max_data(1027);
        stream.commit_max_stream_data(1027);
        assert_eq!(fc.should_send_max_data(), None);
        assert_eq!(stream.should_send_max_stream_data(), None);
    }

    #[test]
    fn unread_ranges_stay_charged_and_discard_releases_only_the_remainder() {
        let mut fc = ConnectionFlowControl::new(1000, 1000);
        let mut stream = StreamFlowControl::new(0, 1000);
        assert!(fc.on_data_received(stream.commit_receive_through(1000)));
        assert_eq!(fc.should_send_max_data(), None);
        fc.consume_through(&mut stream, 1);
        assert_eq!(fc.should_send_max_data(), Some(1001));
        fc.discard_received(&mut stream);
        fc.discard_received(&mut stream);
        assert_eq!(fc.should_send_max_data(), Some(2000));
    }

    #[test]
    fn data_blocked_only_releases_consumed_bytes() {
        let mut fc = ConnectionFlowControl::new(1000, 1024);
        let mut stream = StreamFlowControl::new(0, 1024);
        assert!(fc.on_data_received(stream.commit_receive_through(900)));
        assert_eq!(fc.update_from_data_blocked(u64::MAX), Some(1024));
        fc.consume_through(&mut stream, 100);
        for _ in 0..3 {
            assert_eq!(fc.update_from_data_blocked(u64::MAX), Some(1124));
        }
        assert!(fc.check_recv_limit());
    }

    #[test]
    fn stream_flow_control_basic() {
        let mut fc = StreamFlowControl::new(500, 500);
        assert_eq!(fc.send_window(), 500);

        fc.on_data_sent(200);
        assert_eq!(fc.send_window(), 300);

        fc.update_send_max(800);
        assert_eq!(fc.send_window(), 600);
    }

    #[test]
    fn stream_flow_control_auto_extend() {
        let mut fc = StreamFlowControl::new(1000, 1000);
        assert_eq!(fc.on_data_received(0, 500), Some(500));
        assert_eq!(fc.should_send_max_stream_data(), None);
        let mut conn = ConnectionFlowControl::new(0, 1000);
        assert!(conn.on_data_received(500));
        conn.consume_through(&mut fc, 500);
        let new_max = fc.should_send_max_stream_data().unwrap();
        assert_eq!(new_max, 1500);
        fc.commit_max_stream_data(new_max);
    }

    #[test]
    fn stream_receive_projection_saturates_without_repeating_current_limit() {
        let mut fc = StreamFlowControl::new(0, u64::MAX);
        assert_eq!(fc.on_data_received(0, u64::MAX), Some(u64::MAX));
        assert_eq!(fc.on_data_received(1, u64::MAX), None);

        assert_eq!(fc.should_send_max_stream_data(), None);
        assert!(fc.check_recv_limit());
    }

    #[test]
    fn stream_data_blocked_cannot_extend_an_unread_stream() {
        let mut fc = StreamFlowControl::new(1000, 2048);
        assert_eq!(fc.on_data_received(2047, 1), Some(2048));
        for _ in 0..3 {
            assert_eq!(fc.update_from_stream_data_blocked(u64::MAX), Some(2048));
        }
        assert!(fc.check_recv_limit());
    }

    #[test]
    fn stream_flow_control_dedup_retransmission() {
        let mut fc = StreamFlowControl::new(1000, 1000);

        // First receive: offset 0, 100 bytes → max offset = 100
        let delta = fc.on_data_received(0, 100).unwrap();
        assert_eq!(delta, 100);

        // Retransmission of the same range — delta should be 0
        let delta = fc.on_data_received(0, 100).unwrap();
        assert_eq!(delta, 0);

        // Overlapping range: offset 50, 100 bytes → end = 150, new bytes = 50
        let delta = fc.on_data_received(50, 100).unwrap();
        assert_eq!(delta, 50);

        assert!(fc.check_recv_limit()); // 150 <= 1000
    }
}
