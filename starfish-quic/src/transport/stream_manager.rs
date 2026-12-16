//! Stream lifecycle management (RFC 9000 §3).
//!
//! QUIC streams have independent send and receive state machines.
//! Stream IDs encode directionality and initiator:
//! - Bit 0: 0 = client-initiated, 1 = server-initiated
//! - Bit 1: 0 = bidirectional, 1 = unidirectional
//!
//! Incoming readiness requires contiguous data at the read offset or an
//! unread terminal event. [`InitialStreamGap`] records when a peer stream
//! first waited for byte zero and freezes the duration on resolution.
//! Owners can check that duration before accepting a newly readable stream.
//! Reassembly stores ordered, non-adjacent byte ranges. Each stream and
//! connection bounds the number of live ranges independently of byte credit.
//! Reads release flow-control credit. Pending stream credit can wake a send
//! even when there are no application frames or ACKs queued.
//!
//! Final sizes are validated while a receive stream is live. Once both halves
//! are terminal, RFC 9000 permits the endpoint to discard the stream and ignore
//! later STREAM or RESET_STREAM frames for it. A bounded notification history
//! retains peer-reset and local-cancellation errors until the application
//! observes them. Each error class has an independent bounded quota, so a peer
//! cannot exhaust the capacity reserved for locally generated cancellation
//! notices; only streams carrying an unread terminal notification are kept
//! live when that notification class is full. Explicit notification discard is
//! permitted only after the receive side is terminal. Public abandonment has
//! already entered `ResetRead`; a later FIN or reset records its final size and
//! makes the receive side collectable without recreating an application
//! notification. Defensive GC also accepts an internally discarded
//! final-size-complete `ResetRecvd` state. GC retains one keyed history of
//! recent clean and abnormal receive retirements for reconstructed async
//! adapters without keeping full stream state indefinitely. Independent
//! per-class quotas prevent ordinary clean churn from evicting reset
//! classifications while ensuring one stream ID can have only one outcome. If
//! defensive FIFO/count metadata ever diverges, insertion fails soft instead
//! of panicking or exceeding the affected quota.

use crate::error::{QuicError, TransportErrorCode};
use crate::transport::flow_control::StreamFlowControl;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;

// Byte credit charges offsets, including gaps, but does not bound the
// allocation overhead of individual out-of-order runs.
pub(crate) const MAX_STREAM_REASSEMBLY_RUNS: usize = 1024;
pub(crate) const MAX_CONNECTION_REASSEMBLY_RUNS: usize = 16 * 1024;

/// Maximum locally cancelled receive sides allowed to await a peer final size.
///
/// Refusing an additional cancellation keeps this peer-withheld state bounded
/// without discarding the final-size and connection flow-control obligations.
pub(crate) const MAX_CANCELLED_RECV_STREAMS: usize = 1024;

/// Maximum terminal receive notifications retained per error class after GC.
pub(crate) const MAX_RETIRED_RECV_NOTIFICATIONS: usize = 1024;

/// Maximum clean receive outcomes retained after stream GC.
///
/// This bounded history lets a reconstructed async adapter preserve a recent
/// proven clean EOF after live stream state has been reclaimed. Clean evidence
/// uses a smaller quota than abnormal evidence because eviction degrades only
/// to conservative `UnexpectedEof`; reset/cancellation evidence retains the
/// larger safety-oriented window. Older entries fail closed rather than being
/// guessed clean.
pub(crate) const MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES: usize = 256;

/// Maximum abnormal notification-free receive outcomes retained after stream GC.
///
/// This history is independent of clean outcomes so ordinary successful stream
/// churn cannot evict recent reset/cancellation classifications. Older evicted
/// abnormal outcomes use the conservative unclassifiable-retirement fallback.
pub(crate) const MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetiredReceiveNotification {
    PeerReset(u64),
    LocalCancel(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiveRetirementOutcome {
    NoReceiveHalf,
    Clean,
    Abnormal,
}

/// Keyed retirement classification plus the token carried by its FIFO index.
///
/// Eviction can leave an older per-class FIFO token behind after its keyed
/// record has been removed. Comparing the monotonic sequence lets eviction
/// skip that stale token in O(1) without scanning or duplicating the record.
#[derive(Debug, Clone, Copy)]
struct RetiredReceiveOutcomeRecord {
    outcome: ReceiveRetirementOutcome,
    sequence: u64,
}

/// Stream ID type.
pub type StreamId = u64;

/// Who initiated the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamInitiator {
    Client,
    Server,
}

/// Stream directionality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamDirection {
    Bidirectional,
    Unidirectional,
}

/// Send-side state machine (RFC 9000 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendState {
    Ready,
    Send,
    DataSent,
    ResetSent,
    DataRecvd,
    ResetRecvd,
}

/// Receive-side state machine (RFC 9000 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecvState {
    Recv,
    SizeKnown,
    DataRecvd,
    ResetRecvd,
    DataRead,
    ResetRead,
}

/// Exactly one terminal receive outcome consumed from `ResetRecvd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsumedReceiveNotification {
    PeerReset(u64),
    LocalCancellation(u64),
    Suppressed,
}

/// Snapshot of receive-drive time spent waiting for a peer stream to start.
/// Query again after driving the socket. Time between drives is excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialStreamGap {
    /// Accumulated wait since a STREAM left byte zero missing.
    Waiting(Duration),
    /// Time until byte zero or an empty FIN arrived. This stays fixed even if
    /// another task drove the endpoint before the stream owner ran.
    Resolved(Duration),
}

impl InitialStreamGap {
    /// Time charged to the initial reassembly deadline.
    pub fn elapsed(self) -> Duration {
        match self {
            Self::Waiting(duration) | Self::Resolved(duration) => duration,
        }
    }
}

/// The socket's cumulative drive time is shared across streams. Snapshot
/// it at both edges so application scheduling cannot age a gap.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InitialGapTimer {
    started: Option<Duration>,
    elapsed: Duration,
}

impl InitialGapTimer {
    pub(crate) fn start(now: Duration) -> Self {
        Self {
            started: Some(now),
            elapsed: Duration::ZERO,
        }
    }

    pub(crate) fn resolve(&mut self, now: Duration) {
        if let Some(start) = self.started.take() {
            self.elapsed += now - start;
        }
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn set_age_for_test(&mut self, age: Duration) {
        assert!(self.started.is_some());
        self.elapsed = age;
    }

    fn snapshot(self, now: Duration) -> InitialStreamGap {
        match self.started {
            Some(start) => InitialStreamGap::Waiting(self.elapsed + (now - start)),
            None => InitialStreamGap::Resolved(self.elapsed),
        }
    }
}

/// Per-stream state.
///
/// Production transitions maintain this receive-notification invariant:
/// `discard_receive_notifications` implies a terminal receive side and no
/// retained `reset_error_code` or `local_cancel_error_code`. Suppression must
/// therefore go through [`Self::suppress_receive_notifications`] or
/// [`Self::terminalize_and_suppress_receive_notifications`]. The
/// `receive_ended_abnormally` classification is monotonic for the lifetime of
/// live stream state and is set by every validated reset/cancellation path.
#[derive(Debug)]
pub(crate) struct StreamState {
    pub(crate) send: Option<SendState>,
    pub(crate) recv: Option<RecvState>,
    pub(crate) flow_control: StreamFlowControl,
    /// Disjoint, non-adjacent unread runs keyed by start offset. A deque
    /// allows reverse-order delivery and partial reads without shifting a run.
    pub(crate) recv_buf: BTreeMap<u64, VecDeque<u8>>,
    /// Next expected receive offset (for in-order delivery).
    pub(crate) recv_offset: u64,
    /// First explicit STREAM while byte zero was missing, even an empty
    /// non-FIN opener. Implicitly opened IDs have no timer. Retransmissions
    /// cannot extend the application owner's initial reassembly budget.
    pub(crate) initial_gap: Option<InitialGapTimer>,
    /// The final size, if known (FIN received).
    pub(crate) final_size: Option<u64>,
    /// Application error code received in RESET_STREAM and not yet reported.
    pub(crate) reset_error_code: Option<u64>,
    /// Locally supplied cancellation code, reported once to the receive caller.
    pub(crate) local_cancel_error_code: Option<u64>,
    /// Sticky classification for a receive half ended by reset/cancellation,
    /// including explicit abandonment while complete FIN-terminated data
    /// remains unread. Abandonment after that data has already been drained
    /// remains a clean EOF.
    ///
    /// Unlike the exactly-once error codes, this survives notification
    /// consumption so a reconstructed async adapter cannot misclassify a live
    /// reset stream as clean EOF. Transport GC transfers the classification to
    /// the bounded recent-outcome cache before removing live stream state;
    /// adapters fail closed only after that cache entry is evicted.
    pub(crate) receive_ended_abnormally: bool,
    /// Whether the application explicitly abandoned all receive notifications.
    ///
    /// Higher protocol layers set this when they will never read the stream
    /// again. The receive API also sets it after delivering the final terminal
    /// error. A later peer reset must not recreate an unread notification for
    /// such a stream.
    pub(crate) discard_receive_notifications: bool,
    /// Next send offset.
    pub(crate) send_offset: u64,
    /// Whether we have sent FIN.
    pub(crate) fin_sent: bool,
    /// Acknowledged sent byte ranges, stored as sorted half-open intervals.
    pub(crate) acked_send_ranges: Vec<(u64, u64)>,
    /// Whether a FIN-bearing STREAM frame has been acknowledged.
    pub(crate) fin_acked: bool,
}

impl StreamState {
    fn new(
        direction: StreamDirection,
        is_local: bool,
        initial_send_max: u64,
        initial_recv_max: u64,
    ) -> Self {
        let (send, recv) = match direction {
            StreamDirection::Bidirectional => (Some(SendState::Ready), Some(RecvState::Recv)),
            StreamDirection::Unidirectional => {
                if is_local {
                    (Some(SendState::Ready), None) // local uni = send only
                } else {
                    (None, Some(RecvState::Recv)) // remote uni = recv only
                }
            }
        };
        Self {
            send,
            recv,
            flow_control: StreamFlowControl::new(initial_send_max, initial_recv_max),
            recv_buf: BTreeMap::new(),
            recv_offset: 0,
            initial_gap: None,
            final_size: None,
            reset_error_code: None,
            local_cancel_error_code: None,
            receive_ended_abnormally: false,
            discard_receive_notifications: false,
            send_offset: 0,
            fin_sent: false,
            acked_send_ranges: Vec::new(),
            fin_acked: false,
        }
    }

    /// Read the current receive-side state without bypassing lifecycle logic.
    pub(crate) fn receive_state(&self) -> Option<RecvState> {
        self.recv
    }

    /// Read the peer reset code that remains observable exactly once.
    pub(crate) fn pending_peer_reset_error_code(&self) -> Option<u64> {
        self.reset_error_code
    }

    /// Read the local cancellation code that remains observable exactly once.
    pub(crate) fn pending_local_cancel_error_code(&self) -> Option<u64> {
        self.local_cancel_error_code
    }

    /// Whether current and future receive notifications were suppressed.
    pub(crate) fn receive_notifications_discarded(&self) -> bool {
        self.discard_receive_notifications
    }

    /// Whether reset or cancellation ended this receive half.
    pub(crate) fn receive_ended_abnormally(&self) -> bool {
        self.receive_ended_abnormally
    }

    pub(crate) fn acknowledge_sent_data(&mut self, offset: u64, len: usize, fin: bool) {
        let end = offset + len as u64;
        if offset < end {
            self.acked_send_ranges.push((offset, end));
            self.acked_send_ranges
                .sort_unstable_by_key(|(start, _)| *start);

            let mut merged = Vec::with_capacity(self.acked_send_ranges.len());
            for (range_start, range_end) in self.acked_send_ranges.drain(..) {
                if let Some((_, last_end)) = merged.last_mut() {
                    if range_start <= *last_end {
                        *last_end = (*last_end).max(range_end);
                        continue;
                    }
                }
                merged.push((range_start, range_end));
            }
            self.acked_send_ranges = merged;
        }

        if fin {
            self.fin_acked = true;
        }
    }

    pub(crate) fn all_sent_data_acked(&self) -> bool {
        if !self.fin_sent || !self.fin_acked {
            return false;
        }

        if self.send_offset == 0 {
            return true;
        }

        let mut covered_end = 0u64;
        for (range_start, range_end) in &self.acked_send_ranges {
            if *range_start > covered_end {
                return false;
            }
            covered_end = covered_end.max(*range_end);
            if covered_end >= self.send_offset {
                return true;
            }
        }

        false
    }

    /// Whether the receive half has no further application-visible progress.
    pub(crate) fn receive_is_terminal(&self) -> bool {
        matches!(
            self.recv,
            None | Some(RecvState::DataRead | RecvState::ResetRead)
        ) || (self.recv == Some(RecvState::ResetRecvd) && self.discard_receive_notifications)
    }

    /// Whether STREAM payload can still contribute application-readable data.
    ///
    /// This is deliberately narrower than [`Self::receive_is_active`]: an
    /// unread `ResetRecvd` notification keeps the receive half application-
    /// active, but RFC 9000 reset processing has already discarded its data and
    /// later reordered STREAM frames must not recreate buffered payload.
    pub(crate) fn receive_accepts_stream_data(&self) -> bool {
        matches!(self.recv, Some(RecvState::Recv | RecvState::SizeKnown))
    }

    fn receive_notification_invariant_holds(&self) -> bool {
        !self.discard_receive_notifications
            || (self.receive_is_terminal()
                && self.reset_error_code.is_none()
                && self.local_cancel_error_code.is_none())
    }

    /// Whether a read can still produce data or a one-shot terminal event.
    ///
    /// This is application receive-half liveness. Incoming-stream discovery
    /// instead uses [`Self::has_pending_incoming_event`] to ask whether an
    /// already-created peer stream has an event that makes it discoverable.
    pub(crate) fn receive_is_active(&self) -> bool {
        !self.receive_is_terminal()
            || self.reset_error_code.is_some()
            || self.local_cancel_error_code.is_some()
    }

    /// Whether a completed-data receive half has a validated, fully drained FIN.
    ///
    /// This is the single clean-EOF proof shared by transition validation,
    /// transport retirement, and the async adapter. Keeping it here prevents
    /// those callers from assigning incompatible meanings to `DataRead`.
    pub(crate) fn receive_is_cleanly_drained(&self) -> bool {
        matches!(self.recv, Some(RecvState::DataRecvd | RecvState::DataRead))
            && self.clean_receive_proof_holds()
    }

    fn clean_receive_proof_holds_at(&self, recv_offset: u64, receive_buffer_empty: bool) -> bool {
        !self.receive_ended_abnormally
            && self.reset_error_code.is_none()
            && self.local_cancel_error_code.is_none()
            && self
                .final_size
                .is_some_and(|final_size| recv_offset == final_size)
            && receive_buffer_empty
    }

    fn clean_receive_proof_holds(&self) -> bool {
        self.clean_receive_proof_holds_at(self.recv_offset, self.recv_buf.is_empty())
    }

    /// Whether a planned read can finish application delivery as clean EOF.
    ///
    /// `stream_recv` uses this projection before it mutates the receive buffer,
    /// so a defensive invariant failure cannot consume data and then return an
    /// error without reporting the consumed byte count.
    pub(crate) fn can_finish_clean_receive_delivery_after(
        &self,
        recv_offset: u64,
        receive_buffer_empty: bool,
    ) -> bool {
        matches!(
            self.recv,
            Some(RecvState::SizeKnown | RecvState::DataRecvd | RecvState::DataRead)
        ) && self.clean_receive_proof_holds_at(recv_offset, receive_buffer_empty)
    }

    /// Finish application delivery of a validated, fully drained clean FIN.
    ///
    /// Validation happens before mutation. This is the sole production path
    /// from `SizeKnown`/`DataRecvd` to `DataRead`, so release builds cannot
    /// publish FIN while leaving buffered bytes or abnormal evidence behind.
    pub(crate) fn finish_clean_receive_delivery(&mut self) -> bool {
        if !matches!(
            self.recv,
            Some(RecvState::SizeKnown | RecvState::DataRecvd | RecvState::DataRead)
        ) || !self.clean_receive_proof_holds()
        {
            return false;
        }

        self.recv = Some(RecvState::DataRead);
        true
    }

    /// Classify a receive half that transport GC may safely remove.
    ///
    /// A clean `DataRead` outcome requires the same drained final-size proof
    /// used by the async adapter. Reset states and retained terminal notices
    /// are always abnormal even if a defensive fixture missed the sticky bit.
    fn classify_receive_retirement_outcome(&self) -> Option<ReceiveRetirementOutcome> {
        let has_abnormal_evidence = self.receive_ended_abnormally
            || self.reset_error_code.is_some()
            || self.local_cancel_error_code.is_some();
        match self.recv {
            None => Some(ReceiveRetirementOutcome::NoReceiveHalf),
            Some(RecvState::DataRead) if has_abnormal_evidence => self
                .final_size
                .is_some()
                .then_some(ReceiveRetirementOutcome::Abnormal),
            Some(RecvState::DataRead) if self.receive_is_cleanly_drained() => {
                Some(ReceiveRetirementOutcome::Clean)
            }
            Some(RecvState::ResetRead) => self
                .final_size
                .is_some()
                .then_some(ReceiveRetirementOutcome::Abnormal),
            // Defensive-only recovery for an internally inconsistent state.
            // Public abandonment reaches ResetRead before setting discard.
            Some(RecvState::ResetRecvd) if self.discard_receive_notifications => self
                .final_size
                .is_some()
                .then_some(ReceiveRetirementOutcome::Abnormal),
            _ => None,
        }
    }

    fn receive_retirement_outcome(&self) -> Option<ReceiveRetirementOutcome> {
        // Validated transitions establish the drained-final-size proof before
        // entering DataRead. If internal state is nevertheless inconsistent,
        // retain the stream in every profile instead of turning a defensive GC
        // pass into a debug-only process abort.
        self.classify_receive_retirement_outcome()
    }

    fn data_read_target_is_valid(
        &self,
        clear_receive_buffer: bool,
        will_end_abnormally: bool,
    ) -> bool {
        matches!(self.recv, Some(RecvState::DataRecvd | RecvState::DataRead))
            && if will_end_abnormally {
                self.final_size.is_some()
            } else {
                !clear_receive_buffer && self.receive_is_cleanly_drained()
            }
    }

    /// Suppress all current and future receive notifications.
    ///
    /// Callers must terminalize the receive state first. This method enforces
    /// that ordering before mutation so an abandoned live receive side cannot
    /// disappear before RFC 9000 final-size and flow-control obligations are
    /// satisfied.
    pub(crate) fn suppress_receive_notifications(&mut self) -> bool {
        if self.recv.is_none() {
            return false;
        }
        if !self.receive_is_terminal() {
            return false;
        }
        self.receive_ended_abnormally |= self.recv == Some(RecvState::ResetRead)
            || self.reset_error_code.is_some()
            || self.local_cancel_error_code.is_some();
        self.reset_error_code = None;
        self.local_cancel_error_code = None;
        self.discard_receive_notifications = true;
        debug_assert!(self.receive_notification_invariant_holds());
        true
    }

    /// Apply a validated terminal receive transition and suppress notices.
    ///
    /// The target is checked before any field is changed, so cancellation can
    /// fail closed without partially applying a non-terminal abandonment. The
    /// caller retains control of receive-buffer clearing because already-read
    /// terminal states do not need a redundant mutation.
    pub(crate) fn terminalize_and_suppress_receive_notifications(
        &mut self,
        target: RecvState,
        clear_receive_buffer: bool,
        receive_ended_abnormally: bool,
    ) -> bool {
        let will_end_abnormally = receive_ended_abnormally
            || self.receive_ended_abnormally
            || self.reset_error_code.is_some()
            || self.local_cancel_error_code.is_some()
            || target == RecvState::ResetRead;
        if self.recv.is_none()
            || !matches!(target, RecvState::DataRead | RecvState::ResetRead)
            || (target == RecvState::DataRead
                && !self.data_read_target_is_valid(clear_receive_buffer, will_end_abnormally))
        {
            return false;
        }
        self.recv = Some(target);
        if clear_receive_buffer {
            self.recv_buf.clear();
        }
        self.receive_ended_abnormally |= will_end_abnormally;
        self.reset_error_code = None;
        self.local_cancel_error_code = None;
        self.discard_receive_notifications = true;
        debug_assert!(self.receive_notification_invariant_holds());
        true
    }

    /// Apply the receive-side portion of an ordinary local cancellation.
    ///
    /// The target and notice are validated before mutation. A retained local
    /// cancellation may only be installed on a terminal receive side, and a
    /// previously discarded receive side may never regain a notification.
    pub(crate) fn apply_local_receive_cancellation(
        &mut self,
        target: Option<RecvState>,
        clear_receive_buffer: bool,
        local_error_code: Option<u64>,
    ) -> bool {
        let will_end_abnormally = self.receive_ended_abnormally
            || self.reset_error_code.is_some()
            || self.local_cancel_error_code.is_some()
            || local_error_code.is_some()
            || target == Some(RecvState::ResetRead);
        if target.is_none() != self.recv.is_none()
            || target
                .is_some_and(|state| !matches!(state, RecvState::DataRead | RecvState::ResetRead))
            || (local_error_code.is_some()
                && (target.is_none() || self.discard_receive_notifications))
            || (target == Some(RecvState::DataRead)
                && !self.data_read_target_is_valid(clear_receive_buffer, will_end_abnormally))
        {
            return false;
        }

        self.recv = target;
        if clear_receive_buffer {
            self.recv_buf.clear();
        }
        if let Some(error_code) = local_error_code {
            self.local_cancel_error_code = Some(error_code);
        }
        self.receive_ended_abnormally |= will_end_abnormally;
        debug_assert!(self.receive_notification_invariant_holds());
        true
    }

    /// Consume the one terminal outcome attached to `ResetRecvd`.
    ///
    /// An undiscarded reset must retain either the peer reset code or the local
    /// cancellation it superseded. The caller treats absence of both as a
    /// connection-level invariant failure. Successful consumption advances to
    /// `ResetRead` and enforces the suppression invariant atomically.
    pub(crate) fn consume_reset_received_notification(
        &mut self,
    ) -> Result<ConsumedReceiveNotification, ()> {
        if self.recv != Some(RecvState::ResetRecvd) {
            return Err(());
        }

        let notification = match (self.reset_error_code, self.local_cancel_error_code) {
            (Some(error_code), _) => ConsumedReceiveNotification::PeerReset(error_code),
            (None, Some(error_code)) => ConsumedReceiveNotification::LocalCancellation(error_code),
            (None, None) if self.discard_receive_notifications => {
                ConsumedReceiveNotification::Suppressed
            }
            (None, None) => return Err(()),
        };

        self.recv = Some(RecvState::ResetRead);
        self.receive_ended_abnormally = true;
        // record_peer_reset clears ordinary reassembly before entering
        // ResetRecvd. Keep consumption defensive as well: a reordered STREAM
        // frame or hand-constructed inconsistent state must not leave
        // unreachable bytes discoverable after the one-shot notice is read.
        self.recv_buf.clear();
        self.reset_error_code = None;
        self.local_cancel_error_code = None;
        self.discard_receive_notifications = true;
        debug_assert!(self.receive_notification_invariant_holds());
        Ok(notification)
    }

    /// Record a validated peer reset while preserving notification policy.
    pub(crate) fn record_peer_reset(&mut self, application_error_code: u64) {
        self.receive_ended_abnormally = true;
        if self.discard_receive_notifications {
            debug_assert!(
                self.local_cancel_error_code.is_none(),
                "discarded receive notifications cannot retain a local cancellation"
            );
            self.reset_error_code = None;
        } else {
            // RESET_STREAM retransmissions preserve the first application code
            // that became observable. A later frame with the same validated
            // final size must not rewrite an unread one-shot notification.
            self.reset_error_code.get_or_insert(application_error_code);
        }

        // The RESET_STREAM handler calls this only before completed-data states,
        // so a peer reset supersedes a still-unread cancellation of a live
        // receive side. Once the application has discarded notifications, both
        // remain suppressed.
        self.local_cancel_error_code = None;
        self.recv_buf.clear();
        if self.recv != Some(RecvState::ResetRead) {
            // Public abandonment has already moved the receive side to
            // ResetRead. The discarded branch is defensive recovery for an
            // internally inconsistent state: unlike an orphaned notification
            // on a live receive side, this validated reset supplies the final
            // size needed to repair the state without losing flow-control
            // accounting.
            self.recv = Some(if self.discard_receive_notifications {
                RecvState::ResetRead
            } else {
                RecvState::ResetRecvd
            });
        }
        debug_assert!(self.receive_notification_invariant_holds());
        debug_assert!(!self.discard_receive_notifications || self.receive_is_terminal());
    }

    /// Insert only gaps in the received range. Previously buffered bytes win
    /// on overlap. The caller checks credit, end arithmetic and run capacity
    /// before committing the frame.
    pub(crate) fn buffer_stream_data(&mut self, offset: u64, data: Vec<u8>) {
        let end = offset + data.len() as u64;
        let start = offset.max(self.recv_offset);
        if start >= end {
            return;
        }
        let mut base = start;
        let mut cursor = start;
        let mut merged = VecDeque::new();
        if let Some((&left, bytes)) = self.recv_buf.range(..=start).next_back() {
            let left_end = left + bytes.len() as u64;
            if left_end >= end {
                return;
            }
            if left_end >= start {
                base = left;
                cursor = left_end;
                merged = self.recv_buf.remove(&left).expect("predecessor just found");
            }
        }

        // Visit only the runs this frame touches. Move the smaller side of
        // each join so repeatedly prepending bytes has amortized linear cost.
        while let Some((&at, _)) = self.recv_buf.range(cursor..=end).next() {
            merged.extend(&data[(cursor - offset) as usize..(at - offset) as usize]);
            let mut right = self.recv_buf.remove(&at).expect("successor just found");
            cursor = at + right.len() as u64;
            if merged.len() < right.len() {
                right.reserve(merged.len());
                for byte in merged.into_iter().rev() {
                    right.push_front(byte);
                }
                merged = right;
            } else {
                merged.append(&mut right);
            }
            if cursor >= end {
                break;
            }
        }
        if cursor == offset && merged.is_empty() {
            merged = data.into();
        } else if cursor < end {
            merged.extend(&data[(cursor - offset) as usize..]);
        }
        self.recv_buf.insert(base, merged);
    }

    /// Whether incoming-stream discovery has an event to expose.
    ///
    /// Unlike [`Self::receive_is_active`], this does not answer whether an
    /// already-known receive half could make future progress. A fragment
    /// beyond a gap consumes credit but cannot yet satisfy a read.
    fn has_pending_incoming_event(&self) -> bool {
        self.recv_buf
            .get(&self.recv_offset)
            .is_some_and(|data| !data.is_empty())
            || (self.reset_error_code.is_some() && self.recv != Some(RecvState::ResetRead))
            || self.recv == Some(RecvState::DataRecvd)
    }
}

/// Extract stream properties from a stream ID.
pub(crate) fn stream_initiator(id: StreamId) -> StreamInitiator {
    if id & 0x01 == 0 {
        StreamInitiator::Client
    } else {
        StreamInitiator::Server
    }
}

pub(crate) fn stream_direction(id: StreamId) -> StreamDirection {
    if id & 0x02 == 0 {
        StreamDirection::Bidirectional
    } else {
        StreamDirection::Unidirectional
    }
}

/// Which side of the connection we are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Client,
    Server,
}

/// Manages all streams for a QUIC connection.
#[derive(Debug)]
pub(crate) struct StreamManager {
    streams: HashMap<StreamId, StreamState>,
    /// Reused scratch storage for terminal stream classifications collected
    /// during GC: stream ID, receive outcome, and pending notification.
    gc_terminal_streams: Vec<(
        StreamId,
        ReceiveRetirementOutcome,
        Option<RetiredReceiveNotification>,
    )>,
    /// Reused scratch storage for receive outcomes collected during GC.
    gc_receive_outcomes: Vec<(StreamId, ReceiveRetirementOutcome)>,
    /// Recent receive outcomes keyed by retired stream ID.
    ///
    /// Each ID has one structural classification. Per-class FIFO indexes carry
    /// the same monotonic retirement sequence so oldest-first eviction remains
    /// amortized O(1) without duplicating the keyed classification.
    retired_receive_outcomes: HashMap<StreamId, RetiredReceiveOutcomeRecord>,
    retired_clean_receive_outcome_order: VecDeque<(StreamId, u64)>,
    retired_abnormal_receive_outcome_order: VecDeque<(StreamId, u64)>,
    retired_clean_receive_outcome_count: usize,
    retired_abnormal_receive_outcome_count: usize,
    next_retired_receive_outcome_sequence: u64,
    retired_recv_notifications: HashMap<StreamId, RetiredReceiveNotification>,
    retired_peer_reset_notifications: usize,
    retired_local_cancel_notifications: usize,
    cancelled_recv_awaiting_final_size: usize,
    side: Side,
    /// Next stream ID for locally-initiated bidirectional streams.
    next_bidi_id: StreamId,
    /// Next stream ID for locally-initiated unidirectional streams.
    next_uni_id: StreamId,
    /// Maximum number of bidirectional streams the peer allows.
    max_bidi_streams: u64,
    /// Maximum number of unidirectional streams the peer allows.
    max_uni_streams: u64,
    /// Number of locally-initiated bidirectional streams opened.
    bidi_opened: u64,
    /// Number of locally-initiated unidirectional streams opened.
    uni_opened: u64,
    /// Maximum number of remotely-initiated bidirectional streams we allow.
    local_max_bidi_streams: u64,
    /// Maximum number of remotely-initiated unidirectional streams we allow.
    local_max_uni_streams: u64,
    /// Largest MAX_STREAMS value already advertised for remotely-initiated bidirectional streams.
    advertised_local_max_bidi_streams: u64,
    /// Largest MAX_STREAMS value already advertised for remotely-initiated unidirectional streams.
    advertised_local_max_uni_streams: u64,
    /// Number of remotely-initiated bidirectional streams opened so far.
    remote_bidi_opened: u64,
    /// Number of remotely-initiated unidirectional streams opened so far.
    remote_uni_opened: u64,
    /// Our receive limit for locally-initiated bidirectional streams.
    local_bidi_local_recv_max: u64,
    /// Our receive limit for remotely-initiated bidirectional streams.
    local_bidi_remote_recv_max: u64,
    /// Our receive limit for remotely-initiated unidirectional streams.
    local_uni_recv_max: u64,
    /// The peer's receive limit for remotely-initiated bidirectional streams.
    peer_bidi_local_send_max: u64,
    /// The peer's receive limit for locally-initiated bidirectional streams.
    peer_bidi_remote_send_max: u64,
    /// The peer's receive limit for locally-initiated unidirectional streams.
    peer_uni_send_max: u64,
}

impl StreamManager {
    pub(crate) fn initial_uni_receive_window(&self) -> u64 {
        self.local_uni_recv_max
    }

    /// Use exactly the windows advertised to the peer for local receives.
    /// The peer's parameters replace the provisional send credit separately.
    pub(crate) fn from_local_parameters(
        side: Side,
        local: &crate::packet::LocalTransportParameters,
        initial_peer_flow: u64,
    ) -> Self {
        Self {
            local_bidi_local_recv_max: local.initial_max_stream_data_bidi_local,
            local_bidi_remote_recv_max: local.initial_max_stream_data_bidi_remote,
            local_uni_recv_max: local.initial_max_stream_data_uni,
            ..Self::new(
                side,
                local.initial_max_streams_bidi,
                local.initial_max_streams_uni,
                initial_peer_flow,
            )
        }
    }

    pub(crate) fn new(side: Side, max_bidi: u64, max_uni: u64, initial_flow: u64) -> Self {
        let (next_bidi, next_uni) = match side {
            Side::Client => (0, 2), // client bidi=0,4,8,... uni=2,6,10,...
            Side::Server => (1, 3), // server bidi=1,5,9,... uni=3,7,11,...
        };
        Self {
            streams: HashMap::new(),
            gc_terminal_streams: Vec::new(),
            gc_receive_outcomes: Vec::new(),
            retired_receive_outcomes: HashMap::new(),
            retired_clean_receive_outcome_order: VecDeque::new(),
            retired_abnormal_receive_outcome_order: VecDeque::new(),
            retired_clean_receive_outcome_count: 0,
            retired_abnormal_receive_outcome_count: 0,
            next_retired_receive_outcome_sequence: 0,
            retired_recv_notifications: HashMap::new(),
            retired_peer_reset_notifications: 0,
            retired_local_cancel_notifications: 0,
            cancelled_recv_awaiting_final_size: 0,
            side,
            next_bidi_id: next_bidi,
            next_uni_id: next_uni,
            max_bidi_streams: max_bidi,
            max_uni_streams: max_uni,
            bidi_opened: 0,
            uni_opened: 0,
            local_max_bidi_streams: max_bidi,
            local_max_uni_streams: max_uni,
            advertised_local_max_bidi_streams: max_bidi,
            advertised_local_max_uni_streams: max_uni,
            remote_bidi_opened: 0,
            remote_uni_opened: 0,
            local_bidi_local_recv_max: initial_flow,
            local_bidi_remote_recv_max: initial_flow,
            local_uni_recv_max: initial_flow,
            peer_bidi_local_send_max: initial_flow,
            peer_bidi_remote_send_max: initial_flow,
            peer_uni_send_max: initial_flow,
        }
    }

    fn is_local_initiated(&self, id: StreamId) -> bool {
        matches!(
            (self.side, stream_initiator(id)),
            (Side::Client, StreamInitiator::Client) | (Side::Server, StreamInitiator::Server)
        )
    }

    fn remote_stream_base(&self, direction: StreamDirection) -> StreamId {
        match (self.side, direction) {
            (Side::Client, StreamDirection::Bidirectional) => 1,
            (Side::Client, StreamDirection::Unidirectional) => 3,
            (Side::Server, StreamDirection::Bidirectional) => 0,
            (Side::Server, StreamDirection::Unidirectional) => 2,
        }
    }

    fn local_stream_base(&self, direction: StreamDirection) -> StreamId {
        match (self.side, direction) {
            (Side::Client, StreamDirection::Bidirectional) => 0,
            (Side::Client, StreamDirection::Unidirectional) => 2,
            (Side::Server, StreamDirection::Bidirectional) => 1,
            (Side::Server, StreamDirection::Unidirectional) => 3,
        }
    }

    /// Zero-based ordinal within one QUIC stream-ID class.
    fn stream_ordinal(id: StreamId, base: StreamId) -> Option<u64> {
        if id % 4 != base % 4 {
            return None;
        }
        id.checked_sub(base).map(|distance| distance / 4)
    }

    fn initial_limits_for_stream(&self, id: StreamId, is_local: bool) -> (u64, u64) {
        match (stream_direction(id), is_local) {
            (StreamDirection::Bidirectional, true) => (
                self.peer_bidi_remote_send_max,
                self.local_bidi_local_recv_max,
            ),
            (StreamDirection::Bidirectional, false) => (
                self.peer_bidi_local_send_max,
                self.local_bidi_remote_recv_max,
            ),
            (StreamDirection::Unidirectional, true) => (self.peer_uni_send_max, 0),
            (StreamDirection::Unidirectional, false) => (0, self.local_uni_recv_max),
        }
    }

    /// Apply the peer's initial stream limits from transport parameters.
    pub(crate) fn apply_peer_initial_limits(
        &mut self,
        bidi_local_send_max: u64,
        bidi_remote_send_max: u64,
        uni_send_max: u64,
        max_bidi: u64,
        max_uni: u64,
    ) {
        self.peer_bidi_local_send_max = bidi_local_send_max;
        self.peer_bidi_remote_send_max = bidi_remote_send_max;
        self.peer_uni_send_max = uni_send_max;
        self.max_bidi_streams = max_bidi;
        self.max_uni_streams = max_uni;

        let side = self.side;
        let peer_bidi_local_send_max = self.peer_bidi_local_send_max;
        let peer_bidi_remote_send_max = self.peer_bidi_remote_send_max;
        let peer_uni_send_max = self.peer_uni_send_max;

        for (id, stream) in &mut self.streams {
            let is_local = matches!(
                (side, stream_initiator(*id)),
                (Side::Client, StreamInitiator::Client) | (Side::Server, StreamInitiator::Server)
            );
            let send_max = match (stream_direction(*id), is_local) {
                (StreamDirection::Bidirectional, true) => peer_bidi_remote_send_max,
                (StreamDirection::Bidirectional, false) => peer_bidi_local_send_max,
                (StreamDirection::Unidirectional, true) => peer_uni_send_max,
                (StreamDirection::Unidirectional, false) => 0,
            };
            stream.flow_control.set_send_max(send_max);
        }
    }

    /// Check reservations made against remembered limits before 1-RTT replay.
    pub(crate) fn exceeds_peer_initial_limits(&self) -> bool {
        self.bidi_opened > self.max_bidi_streams
            || self.uni_opened > self.max_uni_streams
            || self
                .streams
                .values()
                .any(|s| s.flow_control.exceeds_send_limit())
    }

    /// Open a new locally-initiated bidirectional stream.
    ///
    /// Unread local-cancellation notifications backpressure only bidirectional opens,
    /// whether the cancelled stream was locally or remotely initiated: a new
    /// bidirectional stream can add another local receive-cancellation notice,
    /// while a locally initiated unidirectional stream has no receive side and
    /// cannot. Peer resets use an independent quota but apply the same bound: a
    /// newly opened bidirectional stream could otherwise add another unread
    /// reset-bearing live stream after that compact history fills. Callers that
    /// deliberately leave terminal notifications unread can release this
    /// pressure with `drain_retired_stream_errors`.
    /// Peer MAX_STREAMS exhaustion takes precedence so callers can continue
    /// waiting for transport credit before addressing local notification pressure.
    pub(crate) fn open_bidi(&mut self) -> Result<StreamId, QuicError> {
        if self.bidi_opened >= self.max_bidi_streams {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamLimitError,
                "bidirectional stream limit reached".into(),
            ));
        }
        if self.retired_local_cancel_notifications >= MAX_RETIRED_RECV_NOTIFICATIONS {
            return Err(QuicError::RetiredReceiveCancellationCapacityExhausted {
                limit: MAX_RETIRED_RECV_NOTIFICATIONS,
            });
        }
        if self.retired_peer_reset_notifications >= MAX_RETIRED_RECV_NOTIFICATIONS {
            return Err(QuicError::RetiredReceiveResetCapacityExhausted {
                limit: MAX_RETIRED_RECV_NOTIFICATIONS,
            });
        }
        let id = self.next_bidi_id;
        self.next_bidi_id += 4;
        self.bidi_opened += 1;
        self.streams.insert(
            id,
            StreamState::new(
                StreamDirection::Bidirectional,
                true,
                self.peer_bidi_remote_send_max,
                self.local_bidi_local_recv_max,
            ),
        );
        Ok(id)
    }

    /// Open a new locally-initiated unidirectional stream.
    pub(crate) fn open_uni(&mut self) -> Result<StreamId, QuicError> {
        if self.uni_opened >= self.max_uni_streams {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamLimitError,
                "unidirectional stream limit reached".into(),
            ));
        }
        let id = self.next_uni_id;
        self.next_uni_id += 4;
        self.uni_opened += 1;
        self.streams.insert(
            id,
            StreamState::new(
                StreamDirection::Unidirectional,
                true,
                self.peer_uni_send_max,
                0,
            ),
        );
        Ok(id)
    }

    /// Accept a remotely-initiated stream (created implicitly by receiving a STREAM frame).
    pub(crate) fn accept_stream(&mut self, id: StreamId) -> Result<(), QuicError> {
        if self.streams.contains_key(&id) {
            return Ok(());
        }

        if self.is_local_initiated(id) {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!("stream {id} is locally initiated"),
            ));
        }

        let direction = stream_direction(id);
        let base = self.remote_stream_base(direction);
        if id % 4 != base % 4 {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamStateError,
                format!(
                    "stream {id} does not match remote {:?} stream numbering",
                    direction
                ),
            ));
        }
        let opened = Self::stream_ordinal(id, base)
            .and_then(|ordinal| ordinal.checked_add(1))
            .ok_or_else(|| {
                QuicError::Transport(
                    TransportErrorCode::StreamStateError,
                    format!(
                        "stream {id} is below remote {:?} stream base {base}",
                        direction
                    ),
                )
            })?;
        let (limit, already_opened) = match direction {
            StreamDirection::Bidirectional => {
                (self.local_max_bidi_streams, self.remote_bidi_opened)
            }
            StreamDirection::Unidirectional => (self.local_max_uni_streams, self.remote_uni_opened),
        };

        if opened > limit {
            return Err(QuicError::Transport(
                TransportErrorCode::StreamLimitError,
                format!(
                    "stream {id} exceeds remote {:?} stream limit {limit}",
                    direction
                ),
            ));
        }

        if opened <= already_opened {
            return Ok(());
        }

        for index in already_opened..opened {
            let stream_id = base + index * 4;
            let (initial_send_max, initial_recv_max) =
                self.initial_limits_for_stream(stream_id, false);
            self.streams.insert(
                stream_id,
                StreamState::new(direction, false, initial_send_max, initial_recv_max),
            );
        }

        match direction {
            StreamDirection::Bidirectional => self.remote_bidi_opened = opened,
            StreamDirection::Unidirectional => self.remote_uni_opened = opened,
        }

        Ok(())
    }

    /// Get a stream by ID.
    pub(crate) fn get(&self, id: StreamId) -> Option<&StreamState> {
        self.streams.get(&id)
    }

    /// Get a mutable stream reference for transport-owned state transitions.
    ///
    /// Both manager views are crate-internal; the public read-only surface is
    /// `QuicConnection::inspect_stream_receive`. The pre-1.0 mutable manager
    /// escape hatch has been removed.
    pub(crate) fn get_mut(&mut self, id: StreamId) -> Option<&mut StreamState> {
        self.streams.get_mut(&id)
    }

    /// Number of locally abandoned receive sides still awaiting FIN or RESET_STREAM.
    pub(crate) fn cancelled_recv_streams_awaiting_final_size(&self) -> usize {
        self.cancelled_recv_awaiting_final_size
    }

    #[cfg(all(feature = "test-support", starfish_quic_unstable_test_hooks))]
    pub(crate) fn preload_cancelled_recv_capacity_for_test(&mut self, available_slots: usize) {
        self.cancelled_recv_awaiting_final_size =
            MAX_CANCELLED_RECV_STREAMS.saturating_sub(available_slots);
    }

    pub(crate) fn begin_cancelled_recv_wait(&mut self) {
        self.cancelled_recv_awaiting_final_size += 1;
    }

    pub(crate) fn finish_cancelled_recv_wait(&mut self) {
        debug_assert!(self.cancelled_recv_awaiting_final_size > 0);
        self.cancelled_recv_awaiting_final_size =
            self.cancelled_recv_awaiting_final_size.saturating_sub(1);
    }

    /// Whether GC retained a one-shot terminal receive notification for `id`.
    pub(crate) fn has_retired_receive_notification(&self, id: StreamId) -> bool {
        self.retired_recv_notifications.contains_key(&id)
    }

    /// Take a locally generated cancellation notification retained after GC.
    pub(crate) fn take_retired_receive_cancel_error(&mut self, id: StreamId) -> Option<u64> {
        match self.retired_recv_notifications.get(&id).copied() {
            Some(RetiredReceiveNotification::LocalCancel(error_code)) => {
                self.retired_recv_notifications.remove(&id);
                debug_assert!(self.retired_local_cancel_notifications > 0);
                self.retired_local_cancel_notifications =
                    self.retired_local_cancel_notifications.saturating_sub(1);
                Some(error_code)
            }
            _ => None,
        }
    }

    /// Take a peer reset notification retained after GC.
    pub(crate) fn take_retired_receive_reset_error(&mut self, id: StreamId) -> Option<u64> {
        match self.retired_recv_notifications.get(&id).copied() {
            Some(RetiredReceiveNotification::PeerReset(error_code)) => {
                self.retired_recv_notifications.remove(&id);
                debug_assert!(self.retired_peer_reset_notifications > 0);
                self.retired_peer_reset_notifications =
                    self.retired_peer_reset_notifications.saturating_sub(1);
                Some(error_code)
            }
            _ => None,
        }
    }

    /// Drain every terminal receive notification retained after stream GC.
    ///
    /// The iteration order is unspecified. This bulk path lets callers that
    /// no longer retain individual stream IDs observe every typed error and
    /// release bounded notification capacity without weakening exactly-once
    /// delivery.
    pub(crate) fn drain_retired_receive_notifications(
        &mut self,
    ) -> Vec<(StreamId, RetiredReceiveNotification)> {
        self.retired_peer_reset_notifications = 0;
        self.retired_local_cancel_notifications = 0;
        self.retired_recv_notifications.drain().collect()
    }

    /// Remove a retained terminal notification for an already-retired stream
    /// that the application has explicitly abandoned.
    pub(crate) fn discard_retired_receive_notification(&mut self, id: StreamId) -> bool {
        let Some(notification) = self.retired_recv_notifications.remove(&id) else {
            return false;
        };
        self.decrement_retired_notification_count(notification);
        true
    }

    #[cfg(test)]
    fn retired_receive_notification_count(&self) -> usize {
        self.retired_recv_notifications.len()
    }

    fn decrement_retired_notification_count(&mut self, notification: RetiredReceiveNotification) {
        match notification {
            RetiredReceiveNotification::PeerReset(_) => {
                debug_assert!(self.retired_peer_reset_notifications > 0);
                self.retired_peer_reset_notifications =
                    self.retired_peer_reset_notifications.saturating_sub(1);
            }
            RetiredReceiveNotification::LocalCancel(_) => {
                debug_assert!(self.retired_local_cancel_notifications > 0);
                self.retired_local_cancel_notifications =
                    self.retired_local_cancel_notifications.saturating_sub(1);
            }
        }
    }

    /// Whether a previously opened stream has been removed from active state.
    pub(crate) fn is_retired(&self, id: StreamId) -> bool {
        if self.streams.contains_key(&id) {
            return false;
        }

        let local = self.is_local_initiated(id);
        let direction = stream_direction(id);
        let opened = match (local, direction) {
            (true, StreamDirection::Bidirectional) => self.bidi_opened,
            (true, StreamDirection::Unidirectional) => self.uni_opened,
            (false, StreamDirection::Bidirectional) => self.remote_bidi_opened,
            (false, StreamDirection::Unidirectional) => self.remote_uni_opened,
        };
        let base = if local {
            self.local_stream_base(direction)
        } else {
            self.remote_stream_base(direction)
        };
        // accept_stream() eagerly materializes every implicit lower stream ID
        // before advancing the relevant `*_opened` high-water mark. Therefore
        // an ordinal below that mark can be absent only after terminal GC; a
        // reordered frame for an implicit lower stream remains active here.
        Self::stream_ordinal(id, base).is_some_and(|ordinal| ordinal < opened)
    }

    /// Whether a retired stream had a receive side at this endpoint.
    pub(crate) fn is_retired_receive_stream(&self, id: StreamId) -> bool {
        self.is_retired(id)
            && (stream_direction(id) == StreamDirection::Bidirectional
                || !self.is_local_initiated(id))
    }

    /// Retained outcome for a GC-retired receive stream.
    ///
    /// `None` means the classification aged out or the ID has no retired
    /// receive half, so callers that require proof must use a conservative
    /// fallback.
    pub(crate) fn retired_receive_outcome(&self, id: StreamId) -> Option<ReceiveRetirementOutcome> {
        if !self.is_retired_receive_stream(id) {
            return None;
        }
        self.retired_receive_outcomes
            .get(&id)
            .map(|record| record.outcome)
    }

    /// Whether a GC-retired receive stream has a retained abnormal outcome.
    #[cfg(test)]
    pub(crate) fn has_retired_abnormal_receive_outcome(&self, id: StreamId) -> bool {
        self.retired_receive_outcome(id) == Some(ReceiveRetirementOutcome::Abnormal)
    }

    /// Whether a GC-retired receive stream has a retained clean outcome.
    #[cfg(test)]
    pub(crate) fn has_retired_clean_receive_outcome(&self, id: StreamId) -> bool {
        self.retired_receive_outcome(id) == Some(ReceiveRetirementOutcome::Clean)
    }

    /// Whether a retired stream had a send side at this endpoint.
    pub(crate) fn is_retired_send_stream(&self, id: StreamId) -> bool {
        self.is_retired(id)
            && (stream_direction(id) == StreamDirection::Bidirectional
                || self.is_local_initiated(id))
    }

    /// Update the peer's MAX_STREAMS for bidirectional streams.
    pub(crate) fn update_max_bidi_streams(&mut self, max: u64) {
        if max > self.max_bidi_streams {
            self.max_bidi_streams = max;
        }
    }

    /// Update the peer's MAX_STREAMS for unidirectional streams.
    pub(crate) fn update_max_uni_streams(&mut self, max: u64) {
        if max > self.max_uni_streams {
            self.max_uni_streams = max;
        }
    }

    /// Reclaimed slots need a flush even when no byte-level credit is due.
    pub(crate) fn has_pending_stream_limits(&self) -> bool {
        self.local_max_bidi_streams > self.advertised_local_max_bidi_streams
            || self.local_max_uni_streams > self.advertised_local_max_uni_streams
    }

    /// Take MAX_STREAMS updates that should be advertised to the peer.
    pub(crate) fn take_max_streams_updates(&mut self) -> (Option<u64>, Option<u64>) {
        let bidi = (self.local_max_bidi_streams > self.advertised_local_max_bidi_streams)
            .then_some(self.local_max_bidi_streams);
        let uni = (self.local_max_uni_streams > self.advertised_local_max_uni_streams)
            .then_some(self.local_max_uni_streams);

        if let Some(max) = bidi {
            self.advertised_local_max_bidi_streams = max;
        }
        if let Some(max) = uni {
            self.advertised_local_max_uni_streams = max;
        }

        (bidi, uni)
    }

    pub fn local_max_streams(&self, bidirectional: bool) -> u64 {
        if bidirectional {
            self.local_max_bidi_streams
        } else {
            self.local_max_uni_streams
        }
    }

    /// Largest cumulative remotely-initiated bidirectional stream count
    /// already advertised to the peer.
    ///
    /// This is the peer-visible limit: the initial transport parameter plus
    /// every MAX_STREAMS update taken for sending. A locally raised
    /// `local_max_bidi_streams` that has not yet been taken by
    /// [`Self::take_max_streams_updates`] is deliberately excluded because
    /// the peer cannot have observed it.
    pub(crate) fn advertised_remote_bidi_stream_limit(&self) -> u64 {
        self.advertised_local_max_bidi_streams
    }

    /// Iterate over all stream IDs.
    pub fn stream_ids(&self) -> impl Iterator<Item = &StreamId> {
        self.streams.keys()
    }

    /// A duplicate or a frame touching an existing run never needs a new
    /// slot. Count live entries only on growth so reads, reset, abandonment
    /// and collection release capacity without a second ledger.
    pub(crate) fn can_reassemble(&self, stream: &StreamState, offset: u64, end: u64) -> bool {
        let start = offset.max(stream.recv_offset);
        if start >= end
            || stream
                .recv_buf
                .range(..=end)
                .next_back()
                .is_some_and(|(&at, bytes)| at + bytes.len() as u64 >= start)
        {
            return true;
        }
        stream.recv_buf.len() < MAX_STREAM_REASSEMBLY_RUNS
            && (self.streams.len() <= MAX_CONNECTION_REASSEMBLY_RUNS / MAX_STREAM_REASSEMBLY_RUNS
                || self
                    .streams
                    .values()
                    .map(|s| s.recv_buf.len())
                    .sum::<usize>()
                    < MAX_CONNECTION_REASSEMBLY_RUNS)
    }

    /// An application read can reopen a window after the last ACK was sent.
    pub(crate) fn has_pending_stream_credit(&self) -> bool {
        self.streams.values().any(|stream| {
            stream.recv == Some(RecvState::Recv)
                && stream.flow_control.should_send_max_stream_data().is_some()
        })
    }

    /// Keep the observed duration through the first readable event, including
    /// an unread FIN. After consumption, subsequent gaps belong to the reader.
    pub(crate) fn incoming_stream_gaps(
        &self,
        now: Duration,
    ) -> impl Iterator<Item = (StreamId, InitialStreamGap)> + '_ {
        self.streams.iter().filter_map(move |(&id, state)| {
            let gap = state.initial_gap?.snapshot(now);
            (!self.is_local_initiated(id)
                && state.recv_offset == 0
                && (state.receive_accepts_stream_data()
                    || state.recv == Some(RecvState::DataRecvd)))
            .then_some((id, gap))
        })
    }

    /// Find a remotely-initiated bidirectional stream with readable data or an
    /// unread terminal receive event.
    ///
    /// Used by servers to discover incoming request streams. Zero-byte FIN and
    /// reset-before-data streams must be returned so the application can consume
    /// their terminal state and let transport GC replenish peer stream credit.
    pub fn find_incoming_bidi(&self) -> Option<StreamId> {
        self.incoming_bidi_ids().next()
    }

    pub(crate) fn incoming_bidi_ids(&self) -> impl Iterator<Item = StreamId> + '_ {
        let remote_initiator = match self.side {
            Side::Client => 1u64, // server-initiated bidi: bit 0 = 1, bit 1 = 0
            Side::Server => 0u64, // client-initiated bidi: bit 0 = 0, bit 1 = 0
        };

        self.streams
            .iter()
            .filter(move |(id, state)| {
                // Remote-initiated bidirectional stream
                **id & 0x01 == remote_initiator
                    && **id & 0x02 == 0
                    && state.has_pending_incoming_event()
            })
            .map(|(id, _)| *id)
    }

    /// Find a remotely-initiated unidirectional stream with readable data or an
    /// unread terminal receive event.
    ///
    /// Used to discover incoming control, push, and QPACK streams.
    pub fn find_incoming_uni(&self) -> Option<StreamId> {
        self.incoming_uni_ids().into_iter().next()
    }

    /// Collect remotely-initiated unidirectional streams that currently have
    /// contiguous data at the read offset or an unread terminal receive event.
    pub fn incoming_uni_ids(&self) -> Vec<StreamId> {
        let remote_initiator = match self.side {
            Side::Client => 1u64, // server-initiated uni: bit 0 = 1, bit 1 = 1
            Side::Server => 0u64, // client-initiated uni: bit 0 = 0, bit 1 = 1
        };

        let mut incoming: Vec<StreamId> = self
            .streams
            .iter()
            .filter(|(id, state)| {
                // Remote-initiated unidirectional stream
                **id & 0x01 == remote_initiator
                    && **id & 0x02 == 0x02
                    && state.has_pending_incoming_event()
            })
            .map(|(id, _)| *id)
            .collect();
        incoming.sort_unstable();
        incoming
    }

    /// Number of active streams, exposed only to transport regression tests.
    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.streams.len()
    }

    /// Remove streams that are fully closed (both send and recv in terminal states).
    /// Returns the number of streams removed.
    pub(crate) fn gc_closed_streams(&mut self) -> usize {
        let before = self.streams.len();
        let side = self.side;
        let mut retired_remote_bidi = 0u64;
        let mut retired_remote_uni = 0u64;
        let mut terminal_streams = std::mem::take(&mut self.gc_terminal_streams);
        terminal_streams.clear();
        terminal_streams.extend(self.streams.iter().filter_map(|(id, stream)| {
            debug_assert!(
                stream.receive_notification_invariant_holds(),
                "stream {id} violated the receive-notification suppression invariant"
            );
            let send_done = matches!(
                stream.send,
                Some(SendState::DataRecvd | SendState::ResetRecvd) | None
            );
            // ResetRead records that the application abandoned the receive
            // side, not that the peer's final size is known. The centralized
            // classifier keeps such state live until FIN or RESET_STREAM
            // supplies that size, and applies the full drained proof before a
            // DataRead receive half can be cached as clean.
            if !send_done {
                return None;
            }
            let receive_outcome = stream.receive_retirement_outcome()?;
            let notification = Self::pending_retired_receive_notification(stream);
            Some((*id, receive_outcome, notification))
        }));

        // RFC 9000 section 3 permits discarding fully closed streams and
        // silently ignoring later STREAM/RESET_STREAM frames for them. Preserve
        // only terminal errors the application has not observed. If that
        // compact notification history for that error class is full, keep
        // another error-bearing stream live so delivery remains exactly once
        // without allowing peer resets to consume local-cancellation capacity.
        let mut available_peer_resets =
            MAX_RETIRED_RECV_NOTIFICATIONS.saturating_sub(self.retired_peer_reset_notifications);
        let mut available_local_cancels =
            MAX_RETIRED_RECV_NOTIFICATIONS.saturating_sub(self.retired_local_cancel_notifications);
        let (peer_reset_demand, local_cancel_demand) = terminal_streams.iter().fold(
            (0usize, 0usize),
            |(peer_resets, local_cancels), (_, _, notification)| match notification {
                Some(RetiredReceiveNotification::PeerReset(_)) => (peer_resets + 1, local_cancels),
                Some(RetiredReceiveNotification::LocalCancel(_)) => {
                    (peer_resets, local_cancels + 1)
                }
                None => (peer_resets, local_cancels),
            },
        );
        if peer_reset_demand > available_peer_resets
            || local_cancel_demand > available_local_cancels
        {
            // Contested exactly-once notification capacity uses deterministic
            // stream-ID priority.
            terminal_streams.sort_unstable_by_key(|(id, _, _)| *id);
        }

        let mut retired_receive_outcomes = std::mem::take(&mut self.gc_receive_outcomes);
        retired_receive_outcomes.clear();

        for (id, receive_outcome, notification) in terminal_streams.drain(..) {
            match notification {
                Some(RetiredReceiveNotification::PeerReset(_)) if available_peer_resets == 0 => {
                    continue;
                }
                Some(RetiredReceiveNotification::LocalCancel(_))
                    if available_local_cancels == 0 =>
                {
                    continue;
                }
                Some(_) => {}
                None => {}
            }
            #[cfg(debug_assertions)]
            if let Some(stream) = self.streams.get(&id) {
                debug_assert_eq!(
                    stream.receive_retirement_outcome(),
                    Some(receive_outcome),
                    "terminal stream {id} changed receive-retirement classification before removal"
                );
                debug_assert_eq!(
                    Self::pending_retired_receive_notification(stream),
                    notification,
                    "terminal stream {id} changed pending notification before removal"
                );
            }
            let Some(stream) = self.streams.remove(&id) else {
                debug_assert!(false, "terminal stream {id} disappeared before removal");
                continue;
            };
            match receive_outcome {
                ReceiveRetirementOutcome::NoReceiveHalf => {}
                ReceiveRetirementOutcome::Clean => {
                    retired_receive_outcomes.push((id, ReceiveRetirementOutcome::Clean));
                }
                ReceiveRetirementOutcome::Abnormal => {
                    retired_receive_outcomes.push((id, ReceiveRetirementOutcome::Abnormal));
                }
            }
            let notification_inserted = stream.recv.is_some()
                && self.record_retired_receive_notification(
                    id,
                    stream.reset_error_code,
                    stream.local_cancel_error_code,
                    stream.discard_receive_notifications,
                );
            if notification_inserted {
                match notification {
                    Some(RetiredReceiveNotification::PeerReset(_)) => {
                        available_peer_resets -= 1;
                    }
                    Some(RetiredReceiveNotification::LocalCancel(_)) => {
                        available_local_cancels -= 1;
                    }
                    None => unreachable!("an inserted notification was classified before removal"),
                }
            }

            let is_local = matches!(
                (side, stream_initiator(id)),
                (Side::Client, StreamInitiator::Client) | (Side::Server, StreamInitiator::Server)
            );
            if !is_local {
                match stream_direction(id) {
                    StreamDirection::Bidirectional => retired_remote_bidi += 1,
                    StreamDirection::Unidirectional => retired_remote_uni += 1,
                }
            }
        }
        self.local_max_bidi_streams = self
            .local_max_bidi_streams
            .saturating_add(retired_remote_bidi);
        self.local_max_uni_streams = self
            .local_max_uni_streams
            .saturating_add(retired_remote_uni);
        // All streams removed by one GC pass have the same retirement age.
        // Stream ID provides a deterministic tie-break within that batch.
        retired_receive_outcomes.sort_unstable_by_key(|(id, _)| *id);
        for (id, outcome) in retired_receive_outcomes.drain(..) {
            self.record_retired_receive_outcome(id, outcome);
        }
        self.gc_terminal_streams = terminal_streams;
        self.gc_receive_outcomes = retired_receive_outcomes;
        before - self.streams.len()
    }

    fn record_retired_receive_outcome(&mut self, id: StreamId, outcome: ReceiveRetirementOutcome) {
        if outcome == ReceiveRetirementOutcome::NoReceiveHalf {
            debug_assert!(
                false,
                "receive-less streams have no retirement outcome history"
            );
            return;
        }

        if let Some(previous) = self.retired_receive_outcomes.remove(&id) {
            debug_assert!(false, "retired stream {id} was classified more than once");
            self.decrement_retired_receive_outcome_count(previous.outcome);
            // The keyed map is authoritative. Remove the old generation from
            // its per-class FIFO as part of the same defensive repair so a
            // stream ID that is classified twice cannot grow metadata beyond
            // the bounded keyed history in release builds.
            self.resynchronize_retired_receive_outcome_class(previous.outcome);
        }

        let at_capacity = match outcome {
            ReceiveRetirementOutcome::Clean => {
                self.retired_clean_receive_outcome_count >= MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES
            }
            ReceiveRetirementOutcome::Abnormal => {
                self.retired_abnormal_receive_outcome_count >= MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES
            }
            ReceiveRetirementOutcome::NoReceiveHalf => false,
        };
        if at_capacity && !self.evict_oldest_retired_receive_outcome(outcome) {
            // The keyed map is authoritative. Rebuild the per-class FIFO and
            // count after defensive metadata divergence so one stale token
            // cannot disable this outcome class for the connection lifetime.
            self.resynchronize_retired_receive_outcome_class(outcome);
            let still_at_capacity = match outcome {
                ReceiveRetirementOutcome::Clean => {
                    self.retired_clean_receive_outcome_count >= MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES
                }
                ReceiveRetirementOutcome::Abnormal => {
                    self.retired_abnormal_receive_outcome_count
                        >= MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES
                }
                ReceiveRetirementOutcome::NoReceiveHalf => false,
            };
            if still_at_capacity && !self.evict_oldest_retired_receive_outcome(outcome) {
                // A second miss after rebuilding is an internal invariant
                // failure. Omit only this classification so reconstructed
                // adapters fail closed instead of panicking in release.
                debug_assert!(false, "rebuilt retirement outcome index could not evict");
                return;
            }
        }

        if self.next_retired_receive_outcome_sequence == u64::MAX {
            // A connection can retire at most the 62-bit QUIC stream-ID space,
            // so production cannot exhaust this counter. Renumber the bounded
            // history defensively instead of introducing a release panic if
            // internal test/corrupt state reaches the bound.
            self.renumber_retired_receive_outcome_sequences();
        }
        let sequence = self.next_retired_receive_outcome_sequence;
        self.next_retired_receive_outcome_sequence = sequence.saturating_add(1);
        self.retired_receive_outcomes
            .insert(id, RetiredReceiveOutcomeRecord { outcome, sequence });
        match outcome {
            ReceiveRetirementOutcome::Clean => self
                .retired_clean_receive_outcome_order
                .push_back((id, sequence)),
            ReceiveRetirementOutcome::Abnormal => self
                .retired_abnormal_receive_outcome_order
                .push_back((id, sequence)),
            ReceiveRetirementOutcome::NoReceiveHalf => {}
        }
        self.increment_retired_receive_outcome_count(outcome);
    }

    fn evict_oldest_retired_receive_outcome(&mut self, outcome: ReceiveRetirementOutcome) -> bool {
        loop {
            let Some(candidate) = (match outcome {
                ReceiveRetirementOutcome::Clean => {
                    self.retired_clean_receive_outcome_order.pop_front()
                }
                ReceiveRetirementOutcome::Abnormal => {
                    self.retired_abnormal_receive_outcome_order.pop_front()
                }
                ReceiveRetirementOutcome::NoReceiveHalf => None,
            }) else {
                return false;
            };

            let (oldest_id, sequence) = candidate;
            let is_current = self
                .retired_receive_outcomes
                .get(&oldest_id)
                .is_some_and(|record| record.outcome == outcome && record.sequence == sequence);
            if !is_current {
                // Defensive duplicate classification can leave a stale FIFO
                // token. The sequence prevents it from evicting a newer record
                // for the same ID in release builds.
                continue;
            }

            let Some(removed) = self.retired_receive_outcomes.remove(&oldest_id) else {
                continue;
            };
            self.decrement_retired_receive_outcome_count(removed.outcome);
            return true;
        }
    }

    fn resynchronize_retired_receive_outcome_class(&mut self, outcome: ReceiveRetirementOutcome) {
        let mut ordered: Vec<(StreamId, u64)> = self
            .retired_receive_outcomes
            .iter()
            .filter_map(|(&id, record)| {
                (record.outcome == outcome).then_some((id, record.sequence))
            })
            .collect();
        ordered.sort_unstable_by_key(|&(id, sequence)| (sequence, id));
        let count = ordered.len();
        match outcome {
            ReceiveRetirementOutcome::Clean => {
                self.retired_clean_receive_outcome_order = ordered.into();
                self.retired_clean_receive_outcome_count = count;
            }
            ReceiveRetirementOutcome::Abnormal => {
                self.retired_abnormal_receive_outcome_order = ordered.into();
                self.retired_abnormal_receive_outcome_count = count;
            }
            ReceiveRetirementOutcome::NoReceiveHalf => {
                debug_assert!(false, "receive-less streams have no outcome index");
            }
        }
    }

    fn renumber_retired_receive_outcome_sequences(&mut self) {
        let mut ordered: Vec<(StreamId, u64)> = self
            .retired_receive_outcomes
            .iter()
            .map(|(&id, record)| (id, record.sequence))
            .collect();
        ordered.sort_unstable_by_key(|&(id, sequence)| (sequence, id));
        for (sequence, (id, _)) in ordered.into_iter().enumerate() {
            if let Some(record) = self.retired_receive_outcomes.get_mut(&id) {
                record.sequence = sequence as u64;
            }
        }
        self.next_retired_receive_outcome_sequence = self.retired_receive_outcomes.len() as u64;
        self.resynchronize_retired_receive_outcome_class(ReceiveRetirementOutcome::Clean);
        self.resynchronize_retired_receive_outcome_class(ReceiveRetirementOutcome::Abnormal);
    }

    fn increment_retired_receive_outcome_count(&mut self, outcome: ReceiveRetirementOutcome) {
        match outcome {
            ReceiveRetirementOutcome::Clean => self.retired_clean_receive_outcome_count += 1,
            ReceiveRetirementOutcome::Abnormal => self.retired_abnormal_receive_outcome_count += 1,
            ReceiveRetirementOutcome::NoReceiveHalf => {}
        }
    }

    fn decrement_retired_receive_outcome_count(&mut self, outcome: ReceiveRetirementOutcome) {
        match outcome {
            ReceiveRetirementOutcome::Clean => {
                debug_assert!(self.retired_clean_receive_outcome_count > 0);
                self.retired_clean_receive_outcome_count =
                    self.retired_clean_receive_outcome_count.saturating_sub(1);
            }
            ReceiveRetirementOutcome::Abnormal => {
                debug_assert!(self.retired_abnormal_receive_outcome_count > 0);
                self.retired_abnormal_receive_outcome_count = self
                    .retired_abnormal_receive_outcome_count
                    .saturating_sub(1);
            }
            ReceiveRetirementOutcome::NoReceiveHalf => {}
        }
    }

    #[cfg(test)]
    fn retired_abnormal_receive_outcome_count(&self) -> usize {
        self.retired_abnormal_receive_outcome_count
    }

    #[cfg(test)]
    fn retired_clean_receive_outcome_count(&self) -> usize {
        self.retired_clean_receive_outcome_count
    }

    fn record_retired_receive_notification(
        &mut self,
        id: StreamId,
        reset_error_code: Option<u64>,
        local_cancel_error_code: Option<u64>,
        discard_receive_notifications: bool,
    ) -> bool {
        if discard_receive_notifications {
            return false;
        }
        let notification = reset_error_code
            .map(RetiredReceiveNotification::PeerReset)
            .or_else(|| local_cancel_error_code.map(RetiredReceiveNotification::LocalCancel));
        if let Some(notification) = notification {
            if self.retired_recv_notifications.contains_key(&id) {
                return false;
            }
            match notification {
                RetiredReceiveNotification::PeerReset(_) => {
                    debug_assert!(
                        self.retired_peer_reset_notifications < MAX_RETIRED_RECV_NOTIFICATIONS
                    );
                    self.retired_peer_reset_notifications += 1;
                }
                RetiredReceiveNotification::LocalCancel(_) => {
                    debug_assert!(
                        self.retired_local_cancel_notifications < MAX_RETIRED_RECV_NOTIFICATIONS
                    );
                    self.retired_local_cancel_notifications += 1;
                }
            }
            self.retired_recv_notifications.insert(id, notification);
            true
        } else {
            false
        }
    }

    fn pending_retired_receive_notification(
        stream: &StreamState,
    ) -> Option<RetiredReceiveNotification> {
        if stream.recv.is_none() || stream.discard_receive_notifications {
            return None;
        }
        stream
            .reset_error_code
            .map(RetiredReceiveNotification::PeerReset)
            .or_else(|| {
                stream
                    .local_cancel_error_code
                    .map(RetiredReceiveNotification::LocalCancel)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_id_properties() {
        // Client bidi: 0, 4, 8, ...
        assert_eq!(stream_initiator(0), StreamInitiator::Client);
        assert_eq!(stream_direction(0), StreamDirection::Bidirectional);

        // Server bidi: 1, 5, 9, ...
        assert_eq!(stream_initiator(1), StreamInitiator::Server);
        assert_eq!(stream_direction(1), StreamDirection::Bidirectional);

        // Client uni: 2, 6, 10, ...
        assert_eq!(stream_initiator(2), StreamInitiator::Client);
        assert_eq!(stream_direction(2), StreamDirection::Unidirectional);

        // Server uni: 3, 7, 11, ...
        assert_eq!(stream_initiator(3), StreamInitiator::Server);
        assert_eq!(stream_direction(3), StreamDirection::Unidirectional);
    }

    #[test]
    fn advertised_remote_bidi_limit_tracks_only_peer_visible_updates() {
        let mut mgr = StreamManager::new(Side::Server, 10, 10, 65536);
        // The initial transport parameter is peer-visible immediately.
        assert_eq!(mgr.advertised_remote_bidi_stream_limit(), 10);

        // A locally raised limit is excluded until its MAX_STREAMS update is
        // taken for sending.
        mgr.local_max_bidi_streams = 16;
        assert_eq!(mgr.advertised_remote_bidi_stream_limit(), 10);
        let (bidi, uni) = mgr.take_max_streams_updates();
        assert_eq!((bidi, uni), (Some(16), None));
        assert_eq!(mgr.advertised_remote_bidi_stream_limit(), 16);
    }

    #[test]
    fn client_opens_bidi_streams() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        let id1 = mgr.open_bidi().unwrap();
        assert_eq!(id1, 0); // first client bidi
        let id2 = mgr.open_bidi().unwrap();
        assert_eq!(id2, 4); // second client bidi

        assert!(mgr.get(0).is_some());
        assert!(mgr.get(4).is_some());
        assert_eq!(mgr.active_count(), 2);
    }

    #[test]
    fn server_opens_uni_streams() {
        let mut mgr = StreamManager::new(Side::Server, 10, 10, 65536);

        let id1 = mgr.open_uni().unwrap();
        assert_eq!(id1, 3); // first server uni
        let id2 = mgr.open_uni().unwrap();
        assert_eq!(id2, 7); // second server uni
    }

    #[test]
    fn stream_limit_error() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);

        mgr.open_bidi().unwrap();
        assert!(mgr.open_bidi().is_err());
    }

    #[test]
    fn accept_remote_stream() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        // Server-initiated bidi stream
        mgr.accept_stream(1).unwrap();
        let stream = mgr.get(1).unwrap();
        assert!(stream.send.is_some());
        assert!(stream.recv.is_some());
    }

    #[test]
    fn accept_remote_uni_stream() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        // Server-initiated uni stream — client can only receive
        mgr.accept_stream(3).unwrap();
        let stream = mgr.get(3).unwrap();
        assert!(stream.send.is_none()); // can't send on remote uni
        assert!(stream.recv.is_some()); // can receive
    }

    #[test]
    fn gc_closed_streams_removes_terminal() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        let id = mgr.open_bidi().unwrap();
        assert_eq!(mgr.active_count(), 1);

        // Transition send to terminal state
        let stream = mgr.get_mut(id).unwrap();
        stream.send = Some(SendState::DataRecvd);
        stream.recv = Some(RecvState::DataRead);
        stream.final_size = Some(0);

        let removed = mgr.gc_closed_streams();
        assert_eq!(removed, 1);
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn retirement_classifier_requires_drained_final_size_before_clean_eof() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.recv_offset = 3;
            stream.final_size = Some(4);
        }

        assert_eq!(
            mgr.get(id).unwrap().classify_receive_retirement_outcome(),
            None
        );
        assert!(!mgr.get(id).unwrap().receive_is_cleanly_drained());

        mgr.get_mut(id).unwrap().recv_offset = 4;
        assert!(mgr.get(id).unwrap().receive_is_cleanly_drained());
        assert_eq!(
            mgr.get(id).unwrap().classify_receive_retirement_outcome(),
            Some(ReceiveRetirementOutcome::Clean)
        );
    }

    #[test]
    fn clean_receive_delivery_validates_before_transitioning_to_data_read() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);
        let id = mgr.open_bidi().unwrap();
        let stream = mgr.get_mut(id).unwrap();
        stream.recv = Some(RecvState::SizeKnown);
        stream.final_size = Some(4);
        stream.recv_offset = 4;
        stream.recv_buf.insert(4, (*b"stale").into());

        assert!(!stream.finish_clean_receive_delivery());
        assert_eq!(stream.recv, Some(RecvState::SizeKnown));

        stream.recv_buf.clear();
        assert!(stream.finish_clean_receive_delivery());
        assert_eq!(stream.recv, Some(RecvState::DataRead));
        assert!(stream.receive_is_cleanly_drained());
    }

    #[test]
    fn gc_retains_data_read_without_drained_final_size_proof_in_every_profile() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);
        let id = mgr.open_bidi().unwrap();
        let stream = mgr.get_mut(id).unwrap();
        stream.send = Some(SendState::DataRecvd);
        stream.recv = Some(RecvState::DataRead);
        stream.recv_offset = 3;
        stream.final_size = Some(4);

        assert_eq!(mgr.gc_closed_streams(), 0);
        assert!(mgr.get(id).is_some());
    }

    #[test]
    fn gc_closed_streams_keeps_active() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        let id = mgr.open_bidi().unwrap();
        // Stream is still active (Ready/Recv states)
        let removed = mgr.gc_closed_streams();
        assert_eq!(removed, 0);
        assert_eq!(mgr.active_count(), 1);
        assert!(mgr.get(id).is_some());
    }

    #[test]
    fn gc_closed_streams_reset_states() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        let id = mgr.open_bidi().unwrap();
        let stream = mgr.get_mut(id).unwrap();
        stream.send = Some(SendState::ResetRecvd);
        stream.recv = Some(RecvState::ResetRead);
        stream.final_size = Some(0);

        let removed = mgr.gc_closed_streams();
        assert_eq!(removed, 1);
        assert!(mgr.has_retired_abnormal_receive_outcome(id));
    }

    #[test]
    fn gc_defensive_discarded_reset_is_always_cached_as_abnormal() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::ResetRecvd);
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.discard_receive_notifications = true;
            assert!(!stream.receive_ended_abnormally);
        }

        assert_eq!(mgr.gc_closed_streams(), 1);
        assert!(mgr.has_retired_abnormal_receive_outcome(id));
    }

    #[test]
    fn gc_closed_remote_stream_replenishes_max_streams() {
        let mut mgr = StreamManager::new(Side::Client, 2, 2, 65536);

        mgr.accept_stream(1).unwrap();
        {
            let stream = mgr.get_mut(1).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.final_size = Some(0);
        }

        assert_eq!(mgr.gc_closed_streams(), 1);
        assert_eq!(mgr.take_max_streams_updates(), (Some(3), None));
        assert_eq!(mgr.take_max_streams_updates(), (None, None));
    }

    #[test]
    fn gc_closed_cancelled_remote_stream_retains_error_and_replenishes_credit() {
        let mut mgr = StreamManager::new(Side::Client, 2, 2, 65536);
        mgr.accept_stream(1).unwrap();
        {
            let stream = mgr.get_mut(1).unwrap();
            stream.send = Some(SendState::ResetRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.local_cancel_error_code = Some(0x10c);
        }

        assert_eq!(mgr.gc_closed_streams(), 1);
        assert_eq!(mgr.take_max_streams_updates(), (Some(3), None));
        assert_eq!(mgr.take_retired_receive_cancel_error(1), Some(0x10c));
        assert_eq!(mgr.take_retired_receive_cancel_error(1), None);
    }

    #[test]
    fn retired_receive_notification_uses_one_structural_slot_per_stream() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(7);
            stream.local_cancel_error_code = Some(9);
        }

        assert_eq!(mgr.gc_closed_streams(), 1);
        assert_eq!(mgr.retired_receive_notification_count(), 1);
        assert_eq!(mgr.take_retired_receive_reset_error(id), Some(7));
        assert_eq!(mgr.take_retired_receive_cancel_error(id), None);
    }

    #[test]
    fn duplicate_retired_notification_does_not_consume_an_accounting_slot() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);

        assert!(mgr.record_retired_receive_notification(0, Some(7), None, false));
        assert_eq!(mgr.retired_peer_reset_notifications, 1);

        assert!(!mgr.record_retired_receive_notification(0, Some(7), None, false));
        assert_eq!(mgr.retired_peer_reset_notifications, 1);
        assert_eq!(mgr.retired_receive_notification_count(), 1);
    }

    #[test]
    fn bulk_draining_retired_notifications_releases_local_open_capacity() {
        let stream_count = MAX_RETIRED_RECV_NOTIFICATIONS as u64;
        let mut mgr = StreamManager::new(Side::Client, stream_count + 1, 0, 65536);

        for _ in 0..stream_count {
            let id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.local_cancel_error_code = Some(0x10c);
        }
        assert_eq!(mgr.gc_closed_streams(), stream_count as usize);
        assert!(matches!(
            mgr.open_bidi(),
            Err(QuicError::RetiredReceiveCancellationCapacityExhausted { .. })
        ));

        let drained = mgr.drain_retired_receive_notifications();
        assert_eq!(drained.len(), stream_count as usize);
        assert!(drained.iter().all(|(_, notification)| matches!(
            notification,
            RetiredReceiveNotification::LocalCancel(0x10c)
        )));
        assert!(mgr.open_bidi().is_ok());
    }

    #[test]
    fn peer_reset_history_backpressures_local_bidi_opens_until_errors_are_drained() {
        let stream_count = MAX_RETIRED_RECV_NOTIFICATIONS as u64;
        let extra_cycles = 17u64;
        let mut mgr = StreamManager::new(Side::Client, stream_count + extra_cycles, 0, 65536);

        for _ in 0..stream_count {
            let id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(7);
        }
        assert_eq!(mgr.gc_closed_streams(), stream_count as usize);
        assert_eq!(mgr.retired_peer_reset_notifications, stream_count as usize);
        assert_eq!(mgr.retired_local_cancel_notifications, 0);
        assert_eq!(mgr.active_count(), 0);

        for sequence in 0..extra_cycles {
            assert!(matches!(
                mgr.open_bidi(),
                Err(QuicError::RetiredReceiveResetCapacityExhausted { .. })
            ));

            let retired_id = sequence * 4;
            assert_eq!(mgr.take_retired_receive_reset_error(retired_id), Some(7));
            let replacement = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(replacement).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(7);

            assert_eq!(mgr.gc_closed_streams(), 1);
            assert_eq!(mgr.active_count(), 0);
        }
    }

    #[test]
    fn discarded_terminal_notifications_do_not_consume_retired_capacity() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(7);
            stream.local_cancel_error_code = Some(9);
        }
        assert!(mgr.get_mut(id).unwrap().suppress_receive_notifications());

        assert_eq!(mgr.gc_closed_streams(), 1);
        assert_eq!(mgr.retired_receive_notification_count(), 0);
        assert_eq!(mgr.take_retired_receive_reset_error(id), None);
        assert_eq!(mgr.take_retired_receive_cancel_error(id), None);
    }

    #[test]
    fn notification_suppression_fails_closed_for_a_non_terminal_receive_side() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.reset_error_code = Some(7);
            stream.local_cancel_error_code = Some(9);
        }

        assert!(!mgr.get_mut(id).unwrap().suppress_receive_notifications());
        let stream = mgr.get(id).unwrap();
        assert!(!stream.discard_receive_notifications);
        assert_eq!(stream.reset_error_code, Some(7));
        assert_eq!(stream.local_cancel_error_code, Some(9));
    }

    #[test]
    fn read_only_receive_notification_accessors_follow_validated_transitions() {
        let mut mgr = StreamManager::new(Side::Client, 2, 0, 65536);

        let peer_reset_id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get(peer_reset_id).unwrap();
            assert_eq!(stream.receive_state(), Some(RecvState::Recv));
            assert_eq!(stream.pending_peer_reset_error_code(), None);
            assert_eq!(stream.pending_local_cancel_error_code(), None);
            assert!(!stream.receive_notifications_discarded());
        }
        {
            let stream = mgr.get_mut(peer_reset_id).unwrap();
            stream.record_peer_reset(7);
        }
        {
            let stream = mgr.get(peer_reset_id).unwrap();
            assert_eq!(stream.receive_state(), Some(RecvState::ResetRecvd));
            assert_eq!(stream.pending_peer_reset_error_code(), Some(7));
            assert_eq!(stream.pending_local_cancel_error_code(), None);
            assert!(!stream.receive_notifications_discarded());
        }

        let local_cancel_id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(local_cancel_id).unwrap();
            assert!(stream.apply_local_receive_cancellation(
                Some(RecvState::ResetRead),
                true,
                Some(9),
            ));
        }
        {
            let stream = mgr.get(local_cancel_id).unwrap();
            assert_eq!(stream.receive_state(), Some(RecvState::ResetRead));
            assert_eq!(stream.pending_peer_reset_error_code(), None);
            assert_eq!(stream.pending_local_cancel_error_code(), Some(9));
            assert!(!stream.receive_notifications_discarded());
        }
        {
            let stream = mgr.get_mut(local_cancel_id).unwrap();
            assert!(stream.suppress_receive_notifications());
        }
        let stream = mgr.get(local_cancel_id).unwrap();
        assert_eq!(stream.receive_state(), Some(RecvState::ResetRead));
        assert_eq!(stream.pending_peer_reset_error_code(), None);
        assert_eq!(stream.pending_local_cancel_error_code(), None);
        assert!(stream.receive_notifications_discarded());
    }

    #[test]
    fn terminalizing_suppression_validates_its_target_before_mutation() {
        let mut mgr = StreamManager::new(Side::Client, 1, 1, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.recv_buf.insert(0, (*b"pending").into());
            stream.reset_error_code = Some(7);
            stream.local_cancel_error_code = Some(9);
            assert!(!stream.terminalize_and_suppress_receive_notifications(
                RecvState::Recv,
                true,
                true
            ));
        }

        let stream = mgr.get(id).unwrap();
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(
            stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
            Some(&b"pending"[..])
        );
        assert_eq!(stream.reset_error_code, Some(7));
        assert_eq!(stream.local_cancel_error_code, Some(9));
        assert!(!stream.discard_receive_notifications);

        {
            let stream = mgr.get_mut(id).unwrap();
            assert!(!stream.terminalize_and_suppress_receive_notifications(
                RecvState::DataRead,
                false,
                false
            ));
            assert_eq!(stream.recv, Some(RecvState::Recv));
            assert_eq!(
                stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
                Some(&b"pending"[..])
            );
            assert!(!stream.discard_receive_notifications);

            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(7);
            assert!(stream.terminalize_and_suppress_receive_notifications(
                RecvState::DataRead,
                true,
                false
            ));
        }
        let stream = mgr.get(id).unwrap();
        assert_eq!(stream.recv, Some(RecvState::DataRead));
        assert!(stream.recv_buf.is_empty());
        assert!(stream.receive_ended_abnormally);
        assert!(stream.reset_error_code.is_none());
        assert!(stream.local_cancel_error_code.is_none());
        assert!(stream.discard_receive_notifications);

        let send_only_id = mgr.open_uni().unwrap();
        {
            let stream = mgr.get_mut(send_only_id).unwrap();
            assert_eq!(stream.recv, None);
            assert!(!stream.terminalize_and_suppress_receive_notifications(
                RecvState::ResetRead,
                true,
                true,
            ));
        }
        let send_only = mgr.get(send_only_id).unwrap();
        assert_eq!(send_only.recv, None);
        assert!(!send_only.discard_receive_notifications);
    }

    #[test]
    fn local_cancellation_transition_validates_before_mutation() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.recv_buf.insert(0, (*b"pending").into());
            assert!(!stream.apply_local_receive_cancellation(Some(RecvState::Recv), true, Some(9),));
            assert!(!stream.apply_local_receive_cancellation(None, true, Some(9)));
            assert!(!stream.apply_local_receive_cancellation(
                Some(RecvState::DataRead),
                true,
                Some(9),
            ));
        }

        let stream = mgr.get(id).unwrap();
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(
            stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
            Some(&b"pending"[..])
        );
        assert!(stream.local_cancel_error_code.is_none());

        {
            let stream = mgr.get_mut(id).unwrap();
            stream.recv = Some(RecvState::ResetRead);
            assert!(stream.suppress_receive_notifications());
            assert!(!stream.apply_local_receive_cancellation(
                Some(RecvState::ResetRead),
                false,
                Some(9),
            ));
        }
        let stream = mgr.get(id).unwrap();
        assert!(stream.local_cancel_error_code.is_none());
        assert!(stream.discard_receive_notifications);
    }

    #[test]
    fn local_cancellation_transition_rejects_receive_half_removal_before_mutation() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        {
            let stream = mgr.get_mut(id).unwrap();
            stream.recv_buf.insert(0, (*b"pending").into());
            stream.final_size = Some(7);
            assert!(!stream.apply_local_receive_cancellation(None, true, None));
        }

        let stream = mgr.get(id).unwrap();
        assert_eq!(stream.recv, Some(RecvState::Recv));
        assert_eq!(
            stream.recv_buf.get(&0).cloned().map(Vec::from).as_deref(),
            Some(&b"pending"[..])
        );
        assert_eq!(stream.final_size, Some(7));
        assert!(!stream.discard_receive_notifications);
    }

    #[test]
    fn reset_received_consumption_applies_suppression_atomically() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        let stream = mgr.get_mut(id).unwrap();
        assert_eq!(stream.consume_reset_received_notification(), Err(()));
        assert_eq!(stream.recv, Some(RecvState::Recv));
        stream.recv = Some(RecvState::ResetRecvd);
        stream.recv_buf.insert(0, (*b"stale").into());
        stream.reset_error_code = Some(7);
        stream.local_cancel_error_code = Some(9);

        assert_eq!(
            stream.consume_reset_received_notification(),
            Ok(ConsumedReceiveNotification::PeerReset(7))
        );
        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert!(stream.recv_buf.is_empty());
        assert!(stream.reset_error_code.is_none());
        assert!(stream.local_cancel_error_code.is_none());
        assert!(stream.discard_receive_notifications);
    }

    #[test]
    fn discarded_reset_received_state_is_repaired_without_recreating_a_notice() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        let id = mgr.open_bidi().unwrap();
        let stream = mgr.get_mut(id).unwrap();
        stream.recv = Some(RecvState::ResetRecvd);
        stream.discard_receive_notifications = true;
        stream.record_peer_reset(7);

        assert_eq!(stream.recv, Some(RecvState::ResetRead));
        assert!(stream.reset_error_code.is_none());
        assert!(stream.local_cancel_error_code.is_none());
        assert!(stream.discard_receive_notifications);
    }

    #[test]
    fn normal_receive_retirement_has_no_connection_lifetime_cap() {
        let stream_count = MAX_RETIRED_RECV_NOTIFICATIONS as u64 + 17;
        let mut mgr = StreamManager::new(Side::Client, stream_count, 0, 65536);

        for _ in 0..stream_count {
            let id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.recv_offset = id + 1;
            stream.final_size = Some(id + 1);
        }

        assert_eq!(mgr.gc_closed_streams(), stream_count as usize);
        assert_eq!(mgr.active_count(), 0);
        mgr.update_max_bidi_streams(stream_count + 1);
        assert!(mgr.open_bidi().is_ok());
    }

    #[test]
    fn clean_stream_churn_uses_only_its_bounded_retirement_history() {
        let stream_count = MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES as u64 + 17;
        let mut mgr = StreamManager::new(Side::Client, stream_count, 0, 65536);
        let mut latest_id = 0;

        for _ in 0..stream_count {
            latest_id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(latest_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.final_size = Some(0);
            assert_eq!(mgr.gc_closed_streams(), 1);
        }

        assert_eq!(mgr.retired_abnormal_receive_outcome_count(), 0);
        assert!(!mgr.has_retired_abnormal_receive_outcome(0));
        assert_eq!(
            mgr.retired_clean_receive_outcome_count(),
            MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES
        );
        assert!(!mgr.has_retired_clean_receive_outcome(0));
        assert!(mgr.has_retired_clean_receive_outcome(latest_id));
    }

    #[test]
    fn retirement_outcome_eviction_self_heals_when_fifo_metadata_is_stale() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        mgr.retired_clean_receive_outcome_count = MAX_RETIRED_CLEAN_RECEIVE_OUTCOMES;
        mgr.retired_clean_receive_outcome_order.push_back((99, 7));

        mgr.record_retired_receive_outcome(0, ReceiveRetirementOutcome::Clean);

        assert_eq!(mgr.retired_clean_receive_outcome_count(), 1);
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&0)
                .map(|record| record.outcome),
            Some(ReceiveRetirementOutcome::Clean)
        );
        assert_eq!(
            mgr.retired_clean_receive_outcome_order.front(),
            Some(&(0, 0))
        );
        assert_eq!(mgr.next_retired_receive_outcome_sequence, 1);

        mgr.record_retired_receive_outcome(4, ReceiveRetirementOutcome::Clean);
        assert_eq!(mgr.retired_clean_receive_outcome_count(), 2);
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&0)
                .map(|record| record.outcome),
            Some(ReceiveRetirementOutcome::Clean)
        );
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&4)
                .map(|record| record.outcome),
            Some(ReceiveRetirementOutcome::Clean)
        );
    }

    #[test]
    fn retirement_outcome_resynchronization_removes_a_stale_class_generation() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        mgr.record_retired_receive_outcome(0, ReceiveRetirementOutcome::Clean);

        // Model the release-only duplicate-classification repair immediately
        // after the keyed record has changed class but before the previous
        // FIFO metadata is rebuilt. This avoids deliberately tripping the
        // production debug assertion while still pinning the repair itself in
        // the default test lane.
        mgr.retired_receive_outcomes.insert(
            0,
            RetiredReceiveOutcomeRecord {
                outcome: ReceiveRetirementOutcome::Abnormal,
                sequence: 1,
            },
        );
        mgr.retired_abnormal_receive_outcome_order.push_back((0, 1));
        mgr.retired_abnormal_receive_outcome_count = 1;

        mgr.resynchronize_retired_receive_outcome_class(ReceiveRetirementOutcome::Clean);

        assert_eq!(mgr.retired_clean_receive_outcome_count(), 0);
        assert!(mgr.retired_clean_receive_outcome_order.is_empty());
        assert_eq!(mgr.retired_abnormal_receive_outcome_count(), 1);
        assert_eq!(
            mgr.retired_abnormal_receive_outcome_order,
            VecDeque::from([(0, 1)])
        );
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&0)
                .map(|record| record.outcome),
            Some(ReceiveRetirementOutcome::Abnormal)
        );
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn duplicate_retirement_classification_removes_its_stale_fifo_generation() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        mgr.record_retired_receive_outcome(0, ReceiveRetirementOutcome::Clean);
        mgr.record_retired_receive_outcome(0, ReceiveRetirementOutcome::Abnormal);

        assert_eq!(mgr.retired_clean_receive_outcome_count(), 0);
        assert!(mgr.retired_clean_receive_outcome_order.is_empty());
        assert_eq!(mgr.retired_abnormal_receive_outcome_count(), 1);
        assert_eq!(
            mgr.retired_abnormal_receive_outcome_order,
            VecDeque::from([(0, 1)])
        );
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&0)
                .map(|record| record.outcome),
            Some(ReceiveRetirementOutcome::Abnormal)
        );
    }

    #[test]
    fn retirement_outcome_sequence_renumbers_instead_of_panicking() {
        let mut mgr = StreamManager::new(Side::Client, 1, 0, 65536);
        mgr.record_retired_receive_outcome(0, ReceiveRetirementOutcome::Clean);
        mgr.record_retired_receive_outcome(4, ReceiveRetirementOutcome::Abnormal);
        mgr.next_retired_receive_outcome_sequence = u64::MAX;

        mgr.record_retired_receive_outcome(8, ReceiveRetirementOutcome::Clean);

        assert_eq!(mgr.next_retired_receive_outcome_sequence, 3);
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&0)
                .map(|record| record.sequence),
            Some(0)
        );
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&4)
                .map(|record| record.sequence),
            Some(1)
        );
        assert_eq!(
            mgr.retired_receive_outcomes
                .get(&8)
                .map(|record| record.sequence),
            Some(2)
        );
        assert_eq!(
            mgr.retired_clean_receive_outcome_order,
            VecDeque::from([(0, 0), (8, 2)])
        );
        assert_eq!(
            mgr.retired_abnormal_receive_outcome_order,
            VecDeque::from([(4, 1)])
        );
    }

    #[test]
    fn one_abnormal_gc_batch_uses_stream_id_as_a_deterministic_retirement_tie_break() {
        let stream_count = MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES as u64 + 17;
        let mut mgr = StreamManager::new(Side::Client, stream_count, 0, 65536);
        let mut latest_id = 0;

        for _ in 0..stream_count {
            latest_id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(latest_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.final_size = Some(0);
            assert!(stream.terminalize_and_suppress_receive_notifications(
                RecvState::ResetRead,
                true,
                true,
            ));
        }

        assert_eq!(mgr.gc_closed_streams(), stream_count as usize);
        assert_eq!(
            mgr.retired_abnormal_receive_outcome_count(),
            MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES
        );
        assert!(!mgr.has_retired_abnormal_receive_outcome(0));
        assert!(mgr.has_retired_abnormal_receive_outcome(latest_id));
    }

    #[test]
    fn a_recent_low_id_abnormal_outcome_survives_older_high_id_stream_classes() {
        let stream_count = MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES as u64;
        let mut mgr = StreamManager::new(Side::Client, stream_count, 1, 65536);
        let recent_low_id = 3; // server-initiated unidirectional stream
        mgr.accept_stream(recent_low_id).unwrap();

        let mut latest_high_id = 0;
        for _ in 0..stream_count {
            latest_high_id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(latest_high_id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.final_size = Some(0);
            assert!(stream.terminalize_and_suppress_receive_notifications(
                RecvState::ResetRead,
                true,
                true,
            ));
            assert_eq!(mgr.gc_closed_streams(), 1);
        }

        let stream = mgr.get_mut(recent_low_id).unwrap();
        stream.final_size = Some(0);
        assert!(stream.terminalize_and_suppress_receive_notifications(
            RecvState::ResetRead,
            true,
            true,
        ));
        assert_eq!(mgr.gc_closed_streams(), 1);

        assert_eq!(
            mgr.retired_abnormal_receive_outcome_count(),
            MAX_RETIRED_ABNORMAL_RECEIVE_OUTCOMES
        );
        assert!(!mgr.has_retired_abnormal_receive_outcome(0));
        assert!(mgr.has_retired_abnormal_receive_outcome(latest_high_id));
        assert!(mgr.has_retired_abnormal_receive_outcome(recent_low_id));
    }

    #[test]
    fn normal_remote_retirement_keeps_replenishing_stream_credit() {
        let stream_count = MAX_RETIRED_RECV_NOTIFICATIONS as u64 + 1;
        let initial_limit = stream_count;
        let mut mgr = StreamManager::new(Side::Server, initial_limit, 0, 65536);

        for sequence in 0..stream_count {
            let id = sequence * 4;
            mgr.accept_stream(id).unwrap();
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.final_size = Some(0);
        }

        assert_eq!(mgr.gc_closed_streams(), stream_count as usize);
        assert_eq!(mgr.active_count(), 0);
        assert_eq!(
            mgr.take_max_streams_updates(),
            (Some(initial_limit + stream_count), None)
        );
        assert_eq!(mgr.take_max_streams_updates(), (None, None));
    }

    #[test]
    fn unread_terminal_notifications_are_bounded_without_stalling_normal_gc() {
        let stream_count = MAX_RETIRED_RECV_NOTIFICATIONS as u64 + 1;
        let mut mgr = StreamManager::new(Side::Client, stream_count, 0, 65536);

        for _ in 0..stream_count {
            let id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.local_cancel_error_code = Some(0x10c);
        }

        assert_eq!(mgr.gc_closed_streams(), MAX_RETIRED_RECV_NOTIFICATIONS);
        assert_eq!(mgr.active_count(), 1);
        assert_eq!(mgr.take_retired_receive_cancel_error(0), Some(0x10c));
        assert_eq!(mgr.gc_closed_streams(), 1);
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn send_only_streams_do_not_consume_receive_notification_capacity() {
        let stream_count = MAX_RETIRED_RECV_NOTIFICATIONS as u64;
        let mut mgr = StreamManager::new(Side::Client, stream_count + 1, stream_count + 1, 65536);

        for _ in 0..stream_count {
            let id = mgr.open_bidi().unwrap();
            let stream = mgr.get_mut(id).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::ResetRead);
            stream.final_size = Some(0);
            stream.local_cancel_error_code = Some(0x10c);
        }
        assert_eq!(mgr.gc_closed_streams(), MAX_RETIRED_RECV_NOTIFICATIONS);

        let send_only = mgr.open_uni().unwrap();
        let stream = mgr.get_mut(send_only).unwrap();
        stream.send = Some(SendState::DataRecvd);
        stream.local_cancel_error_code = Some(0x10c);

        assert_eq!(mgr.gc_closed_streams(), 1);
        assert!(mgr.get(send_only).is_none());
    }

    #[test]
    fn cancelled_receive_final_size_waits_are_counted_incrementally() {
        let mut mgr = StreamManager::new(Side::Client, 1, 1, 65536);

        assert_eq!(mgr.cancelled_recv_streams_awaiting_final_size(), 0);
        mgr.begin_cancelled_recv_wait();
        mgr.begin_cancelled_recv_wait();
        assert_eq!(mgr.cancelled_recv_streams_awaiting_final_size(), 2);
        mgr.finish_cancelled_recv_wait();
        assert_eq!(mgr.cancelled_recv_streams_awaiting_final_size(), 1);
        mgr.finish_cancelled_recv_wait();
        assert_eq!(mgr.cancelled_recv_streams_awaiting_final_size(), 0);
    }

    #[test]
    fn stream_state_transitions() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        let id = mgr.open_bidi().unwrap();
        let stream = mgr.get(id).unwrap();
        assert_eq!(stream.send, Some(SendState::Ready));
        assert_eq!(stream.recv, Some(RecvState::Recv));
    }

    #[test]
    fn apply_peer_initial_limits_updates_existing_and_future_streams() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);
        let local_bidi = mgr.open_bidi().unwrap();
        let local_uni = mgr.open_uni().unwrap();
        mgr.accept_stream(1).unwrap(); // server-initiated bidi

        mgr.apply_peer_initial_limits(111, 222, 333, 4, 5);

        assert_eq!(mgr.max_bidi_streams, 4);
        assert_eq!(mgr.max_uni_streams, 5);
        assert_eq!(mgr.get(local_bidi).unwrap().flow_control.send_window(), 222);
        assert_eq!(mgr.get(local_uni).unwrap().flow_control.send_window(), 333);
        assert_eq!(mgr.get(1).unwrap().flow_control.send_window(), 111);

        let new_local_bidi = mgr.open_bidi().unwrap();
        assert_eq!(
            mgr.get(new_local_bidi).unwrap().flow_control.send_window(),
            222
        );
    }

    #[test]
    fn accept_stream_creates_implicit_lower_remote_streams() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        mgr.accept_stream(9).unwrap();

        assert!(mgr.get(1).is_some());
        assert!(mgr.get(5).is_some());
        assert!(mgr.get(9).is_some());
    }

    #[test]
    fn retiring_a_high_remote_stream_preserves_implicit_lower_streams() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);
        mgr.accept_stream(9).unwrap();

        {
            let high = mgr.get_mut(9).unwrap();
            high.send = None;
            high.recv = Some(RecvState::DataRead);
            high.final_size = Some(0);
        }
        mgr.gc_closed_streams();

        assert!(mgr.is_retired(9));
        assert!(mgr.get(5).is_some());
        assert!(!mgr.is_retired(5));
    }

    #[test]
    fn stream_ordinals_are_relative_to_their_stream_id_class() {
        assert_eq!(StreamManager::stream_ordinal(0, 0), Some(0));
        assert_eq!(StreamManager::stream_ordinal(8, 0), Some(2));
        assert_eq!(StreamManager::stream_ordinal(1, 1), Some(0));
        assert_eq!(StreamManager::stream_ordinal(9, 1), Some(2));
        assert_eq!(StreamManager::stream_ordinal(2, 2), Some(0));
        assert_eq!(StreamManager::stream_ordinal(10, 2), Some(2));
        assert_eq!(StreamManager::stream_ordinal(3, 3), Some(0));
        assert_eq!(StreamManager::stream_ordinal(11, 3), Some(2));
        assert_eq!(StreamManager::stream_ordinal(0, 1), None);
    }

    #[test]
    fn accept_stream_enforces_remote_stream_limit() {
        let mut mgr = StreamManager::new(Side::Client, 1, 10, 65536);

        let err = mgr.accept_stream(5).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamLimitError, _)
        ));
    }

    #[test]
    fn accept_stream_rejects_locally_initiated_id() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        let err = mgr.accept_stream(0).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ));
    }

    #[test]
    fn accept_stream_ignores_retransmit_for_gced_remote_stream() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        mgr.accept_stream(1).unwrap();
        {
            let stream = mgr.get_mut(1).unwrap();
            stream.send = Some(SendState::DataRecvd);
            stream.recv = Some(RecvState::DataRead);
            stream.final_size = Some(0);
        }
        mgr.gc_closed_streams();

        assert!(mgr.accept_stream(1).is_ok());
        assert!(mgr.get(1).is_none());
    }

    #[test]
    fn incoming_uni_ids_returns_all_remote_uni_streams_with_data() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        mgr.accept_stream(3).unwrap();
        mgr.accept_stream(7).unwrap();
        mgr.accept_stream(11).unwrap();
        mgr.get_mut(3)
            .unwrap()
            .recv_buf
            .insert(0, (*b"control").into());
        mgr.get_mut(7)
            .unwrap()
            .recv_buf
            .insert(0, (*b"encoder").into());

        let incoming = mgr.incoming_uni_ids();

        assert_eq!(incoming, vec![3, 7]);
        assert_eq!(mgr.find_incoming_uni(), Some(3));
    }

    #[test]
    fn incoming_stream_discovery_includes_terminal_events_without_data() {
        let mut mgr = StreamManager::new(Side::Client, 10, 10, 65536);

        mgr.accept_stream(1).unwrap();
        {
            let stream = mgr.get_mut(1).unwrap();
            stream.recv = Some(RecvState::DataRecvd);
            stream.final_size = Some(0);
        }
        mgr.accept_stream(3).unwrap();
        {
            let stream = mgr.get_mut(3).unwrap();
            stream.recv = Some(RecvState::ResetRecvd);
            stream.final_size = Some(0);
            stream.reset_error_code = Some(0x10c);
        }

        assert_eq!(mgr.find_incoming_bidi(), Some(1));
        assert_eq!(mgr.incoming_uni_ids(), vec![3]);
        assert_eq!(mgr.find_incoming_uni(), Some(3));
    }
}
