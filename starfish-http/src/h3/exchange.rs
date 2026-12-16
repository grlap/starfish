//! Incremental HTTP/3 request and response bodies and ordinary CONNECT tunnels.
//!
//! [`H3Exchange`] yields [`H3Event`]s. It can own a single exchange or
//! temporarily borrow one parser from an [`H3Driver`] by [`H3StreamHandle`].
//! An interrupted operation requires cleanup. Dropping a partial exchange resets
//! the stream; a server that already queued its response FIN stops only the unread
//! request body. The server decides CONNECT before exposing tunnel DATA.
//! STOP_SENDING preserves the reader except when it prevents the server
//! from deciding CONNECT. A duplex writer can queue FIN while
//! reading for credit, then drain the stream with [`H3Exchange::finish_send`].
//! A blocked client write processes peer control streams and observes their
//! initial gap deadlines. It leaves response DATA for the selected reader.
//! Initial request headers have a deadline. Retained header blocks and overhead
//! frame rates are bounded; lifetime DATA quotas are applied when configured.

use std::task::Poll;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use http::StatusCode;
use starfish_quic::decode_varint;

use super::connection::{ExchangeCleanup, H3Connection};
use super::frame::{validate_message_frame_type, H3Frame};
use super::server::H3ServerConnection;
use super::{
    ensure_message_stream_receive_active, error, h3_connection_frame_unexpected, h3_frame_error,
    h3_message_error, message_stream_receive_error, parse_content_length,
    request_stream_reset_code_for_error, response_content_length,
    select_outbound_request_cleanup_error, stream_reset_code_for_error, validate_request_headers,
    validate_request_trailers, validate_response_fields, validate_response_trailers,
    H3HeaderFields, MessageRole,
};
use crate::error::HttpError;

/// One validated event from the peer. DATA contains raw representation or tunnel bytes.
#[derive(Debug)]
pub enum H3Event {
    /// Initial request headers or the final response headers.
    Headers(H3HeaderFields),
    /// An informational response preceding the final response.
    Informational(H3HeaderFields),
    /// Part or all of a DATA frame, carrying tunnel bytes after a successful CONNECT.
    Data(Bytes),
    /// The trailing field section preceding the end of the message.
    Trailers(H3HeaderFields),
}

mod driver;
pub use driver::{H3Driver, H3StreamHandle};

enum Peer<'a> {
    Client(&'a mut H3Connection),
    Server(&'a mut H3ServerConnection),
}

#[derive(Default)]
struct BodyLength {
    expected: Option<u64>,
    transferred: u64,
}

impl BodyLength {
    fn request(method: &str, declared: Option<u64>) -> Self {
        // A CONNECT has zero HTTP request content. Establishing the tunnel
        // switches both directions to independent byte streams.
        Self {
            expected: if method == "CONNECT" {
                Some(0)
            } else {
                declared
            },
            transferred: 0,
        }
    }

    fn response(method: &str, status: StatusCode, declared: Option<u64>) -> Self {
        let expected = if method == "HEAD" || crate::response_status_forbids_content(status) {
            Some(0)
        } else {
            declared
        };
        Self {
            expected,
            transferred: 0,
        }
    }

    fn total_after(&self, n: u64) -> Result<u64, HttpError> {
        let total = self
            .transferred
            .checked_add(n)
            .ok_or_else(|| h3_message_error("streaming body length overflow"))?;
        if self.expected.is_some_and(|limit| total > limit) {
            return Err(h3_message_error("DATA exceeds the permitted body length"));
        }
        Ok(total)
    }

    fn advance(&mut self, n: u64) -> Result<(), HttpError> {
        self.transferred = self.total_after(n)?;
        Ok(())
    }

    fn finish(&self) -> Result<(), HttpError> {
        if self.expected.is_some_and(|n| n != self.transferred) {
            return Err(h3_message_error("FIN before declared Content-Length"));
        }
        Ok(())
    }
}

/// Keep a streaming parser's retained field block and frame-processing work bounded.
/// DATA is delivered incrementally. Only an explicit raw-body quota lasts until FIN.
struct StreamingLimits {
    role: MessageRole,
    body_limit: Option<usize>,
    body_bytes: usize,
    framing_limit: usize,
    window_start: Instant,
    frames: u32,
}

impl StreamingLimits {
    const FRAMES_PER_SECOND: u32 = 65_536;

    fn new(role: MessageRole, (body_limit, framing_limit): (Option<usize>, usize)) -> Self {
        Self {
            role,
            body_limit,
            body_bytes: 0,
            framing_limit,
            window_start: Instant::now(),
            frames: 0,
        }
    }

    fn charge(
        &mut self,
        kind: u64,
        length: u64,
        header_bytes: usize,
        now: Instant,
    ) -> Result<(), HttpError> {
        // A burst of buffered DATA reflects reader scheduling as much as peer rate.
        // Nonempty DATA advances the body and remains subject to flow control and quota.
        if kind != 0 || length == 0 {
            if now.duration_since(self.window_start) >= Duration::from_secs(1) {
                self.window_start = now;
                self.frames = 0;
            }
            if self.frames == Self::FRAMES_PER_SECOND {
                return Err(HttpError::H3Stream {
                    code: error::H3_EXCESSIVE_LOAD,
                    message: "streaming overhead frame rate exceeded".into(),
                });
            }
            self.frames += 1;
        }
        if kind == 0 {
            if let Some(limit) = self.body_limit {
                if length > limit.saturating_sub(self.body_bytes) as u64 {
                    return Err(match self.role {
                        MessageRole::Request => HttpError::RawRequestBodyTooLarge { limit },
                        MessageRole::Response => HttpError::RawResponseBodyTooLarge { limit },
                    });
                }
                self.body_bytes += length as usize;
            }
        }
        // HEADERS and PUSH_PROMISE are assembled for QPACK. DATA and unknown
        // frame payloads are consumed a chunk at a time.
        if matches!(kind, 1 | 5)
            && (header_bytes > self.framing_limit
                || length > self.framing_limit.saturating_sub(header_bytes) as u64)
        {
            return Err(match self.role {
                MessageRole::Request => HttpError::H3RequestFramingTooLarge {
                    limit: self.framing_limit,
                },
                MessageRole::Response => HttpError::H3ResponseFramingTooLarge {
                    limit: self.framing_limit,
                },
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendState {
    Open,
    FinPending,
    FinAccepted,
    PeerStopped,
}

impl SendState {
    fn fin_accepted(self) -> Result<bool, HttpError> {
        match self {
            Self::PeerStopped => Err(HttpError::Quic(starfish_quic::QuicError::Transport(
                starfish_quic::TransportErrorCode::StreamStateError,
                "peer stopped the send before QUIC accepted FIN".into(),
            ))),
            Self::FinAccepted => Ok(true),
            Self::Open | Self::FinPending => Ok(false),
        }
    }
}

/// A streaming request and response on one connection. Call `finish_send` to
/// half-close and read until `recv` returns `None`. Dropping an unfinished
/// standalone exchange requests cancellation. With [`H3Driver`], dropping a
/// view only returns the borrow. Drop its handle to release the exchange.
/// After FIN acceptance, cleanup stops only the unread direction.
/// Use [`Self::try_send_data`] and [`Self::try_finish_send`] for duplex traffic that
/// must read while send credit is exhausted.
/// Drop or reset the exchange if a pending operation is cancelled.
/// Inbound streaming DATA has a lifetime limit only when the raw body limit was set explicitly.
/// Each retained field block obeys the framing limit. The per-second work budget
/// counts empty DATA and non-DATA frames. Nonempty DATA advances the body.
pub struct H3Exchange<'a> {
    peer: Peer<'a>,
    state: Storage<'a>,
}

// A standalone exchange owns its parser. A driver lends one parser for
// the duration of a selected exchange view. Only the owner runs cleanup.
enum Storage<'a> {
    Owned(Box<ExchangeState>),
    View(&'a mut ExchangeState),
    Transferred,
}

impl std::ops::Deref for Storage<'_> {
    type Target = ExchangeState;
    fn deref(&self) -> &ExchangeState {
        match self {
            Self::Owned(s) => s,
            Self::View(s) => s,
            Self::Transferred => unreachable!("state transferred to driver"),
        }
    }
}

impl std::ops::DerefMut for Storage<'_> {
    fn deref_mut(&mut self) -> &mut ExchangeState {
        match self {
            Self::Owned(s) => s,
            Self::View(s) => s,
            Self::Transferred => unreachable!("state transferred to driver"),
        }
    }
}

struct ExchangeState {
    id: u64,
    method: String,
    started: Instant,
    limits: StreamingLimits,
    wire: BytesMut,
    pending_send: Bytes,
    send_state: SendState,
    frame: Option<(u64, u64)>,
    fin: bool,
    received_head: bool,
    sent_head: bool,
    received_trailers: bool,
    informational: usize,
    incoming: BodyLength,
    outgoing: BodyLength,
    read_done: bool,
    interrupted: bool,
    #[cfg(test)]
    timeout_after_fin: bool,
    retired: bool,
    tunnel: bool,
}

impl<'a> H3Exchange<'a> {
    pub(super) fn client(
        conn: &'a mut H3Connection,
        id: u64,
        method: String,
        expected: Option<u64>,
        limits: (Option<usize>, usize),
    ) -> Self {
        let mut stream = Self::new(Peer::Client(conn), id, MessageRole::Response, limits);
        stream.state.outgoing = BodyLength::request(&method, expected);
        stream.state.method = method;
        stream.state.sent_head = true;
        stream
    }

    pub(super) fn server(
        conn: &'a mut H3ServerConnection,
        id: u64,
        limits: (Option<usize>, usize),
    ) -> Self {
        Self::new(Peer::Server(conn), id, MessageRole::Request, limits)
    }

    fn new(peer: Peer<'a>, id: u64, role: MessageRole, limits: (Option<usize>, usize)) -> Self {
        Self {
            peer,
            state: Storage::Owned(Box::new(ExchangeState {
                id,
                method: String::new(),
                started: Instant::now(),
                limits: StreamingLimits::new(role, limits),
                wire: BytesMut::new(),
                pending_send: Bytes::new(),
                send_state: SendState::Open,
                frame: None,
                fin: false,
                received_head: false,
                sent_head: false,
                received_trailers: false,
                informational: 0,
                incoming: BodyLength::default(),
                outgoing: BodyLength::default(),
                read_done: false,
                interrupted: false,
                #[cfg(test)]
                timeout_after_fin: false,
                retired: false,
                tunnel: false,
            })),
        }
    }

    /// QUIC stream ID for diagnostics and cancellation.
    pub fn stream_id(&self) -> u64 {
        self.state.id
    }

    /// True after a successful response to an ordinary CONNECT.
    pub fn is_tunnel(&self) -> bool {
        self.state.tunnel
    }

    fn ready(&self) -> Result<(), HttpError> {
        if self.state.interrupted || self.state.retired {
            return Err(h3_message_error("streaming exchange was interrupted"));
        }
        Ok(())
    }

    /// Terminate both halves with an application error code, e.g. H3_CONNECT_ERROR
    /// when the service backing a tunnel fails. An out-of-range code returns an
    /// error. A driver handle remains usable in that case. A standalone
    /// exchange is consumed and runs its normal drop cleanup, which cancels
    /// an unfinished send with H3_REQUEST_CANCELLED.
    pub fn reset(mut self, code: u64) -> Result<(), HttpError> {
        if code > starfish_quic::MAX_VARINT {
            return Err(HttpError::Quic(starfish_quic::QuicError::InvalidFrame(
                format!("application error code {code} exceeds the QUIC varint range"),
            )));
        }
        self.cancel(code)
    }

    fn cancel(&mut self, code: u64) -> Result<(), HttpError> {
        if self.state.retired {
            return Ok(());
        }
        self.state.retired = true;
        match &mut self.peer {
            Peer::Client(c) => {
                match c.cleanup_exchange(self.state.id, ExchangeCleanup::Reset(code)) {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
            Peer::Server(c) => {
                c.defer_stream_error_cleanup(self.state.id, code);
                Ok(())
            }
        }
    }

    // Preserve the opposite direction unless CONNECT still needs a decision,
    // including when a read or drive discovers the stop while flushing DATA.
    async fn handle_peer_stop(&mut self, error: &HttpError) -> bool {
        use starfish_quic::{ConnectionState, QuicError, TransportErrorCode};
        let HttpError::Quic(cause) = error else {
            return false;
        };
        let mut cause = cause;
        while let QuicError::StreamSendIncomplete { source, .. } = cause {
            cause = source.as_ref();
        }
        if !matches!(
            cause,
            QuicError::Transport(TransportErrorCode::StreamStateError, _)
        ) || self.state.send_state == SendState::FinAccepted
        {
            return false;
        }
        let stopped = match &mut self.peer {
            Peer::Client(c) => {
                let quic = c.quic_mut();
                quic.state() == ConnectionState::Connected && quic.stream_send_closed(self.state.id)
            }
            Peer::Server(c) => c
                .exchange_send_stopped(self.state.id)
                .await
                .unwrap_or(false),
        };
        if !stopped {
            return false;
        }
        if self.awaiting_connect_decision() {
            // Without a response we can neither accept the tunnel nor
            // surface the buffered bytes as a normal request body.
            let _ = self.cancel(error::H3_REQUEST_CANCELLED);
            return true;
        }
        self.state.pending_send = Bytes::new();
        self.state.send_state = SendState::PeerStopped;
        self.state.interrupted = false;
        true
    }

    pub(super) async fn write_wire(&mut self, buf: &[u8], fin: bool) -> Result<(), HttpError> {
        self.write_wire_since(buf, fin, Instant::now()).await
    }

    async fn write_wire_since(
        &mut self,
        buf: &[u8],
        fin: bool,
        started: Instant,
    ) -> Result<(), HttpError> {
        self.ready()?;
        self.state.interrupted = true;
        let result = async {
            let pending = std::mem::take(&mut self.state.pending_send);
            match &mut self.peer {
                Peer::Client(c) => {
                    c.flush_qpack_stream_data().await?;
                    c.write_exchange(self.state.id, &pending, buf, fin, started)
                        .await?;
                }
                Peer::Server(c) => {
                    c.flush_qpack_stream_data().await?;
                    if !pending.is_empty() {
                        c.send_stream_all(self.state.id, &pending, false).await?;
                    }
                    c.send_stream_all(self.state.id, buf, fin).await?;
                    if !fin {
                        c.flush_endpoint_connection().await?;
                    }
                }
            }
            // Cancellation during the socket flush cannot undo QUIC's accepted
            // FIN. Drop must preserve that send half, even with an unread upload.
            if fin {
                self.state.send_state = SendState::FinAccepted;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if self.handle_peer_stop(&e).await {
                return Err(e);
            }
            return Err(self.fail(e).await);
        }
        self.state.interrupted = false;
        if fin {
            // The send is committed. A drain timeout must not reset the stream.
            self.flush_finished_stream().await?;
        }
        Ok(())
    }

    async fn flush_finished_stream(&mut self) -> Result<(), HttpError> {
        let result = match &mut self.peer {
            Peer::Client(c) => c.flush_finished_stream(self.state.id).await,
            Peer::Server(c) => c.flush_finished_stream(self.state.id).await,
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(self.drive_error(error).await),
        }
    }

    /// Send the server's final response headers after reading the request
    /// headers. Responding earlier returns [`HttpError::LocalPolicy`].
    /// A 2xx response to CONNECT switches both halves to tunnel DATA.
    pub async fn send_response_headers(
        &mut self,
        fields: &H3HeaderFields,
    ) -> Result<(), HttpError> {
        self.ready()?;
        if self.state.sent_head {
            return Err(h3_message_error("final headers already sent"));
        }
        let Peer::Server(c) = &mut self.peer else {
            return Err(h3_message_error("client cannot send response headers"));
        };
        if !self.state.received_head {
            return Err(HttpError::LocalPolicy(
                "read the request headers before responding".into(),
            ));
        }
        let status = validate_response_fields(fields)?;
        if status.is_informational() {
            return Err(h3_message_error("final response status required"));
        }
        let declared = response_content_length(fields, status)?;
        let establish = self.state.method == "CONNECT" && status.is_success();
        if establish && declared.is_some() {
            return Err(h3_message_error("Content-Length on a successful CONNECT"));
        }
        let buf = c.exchange_response_headers(self.state.id, fields)?;
        self.write_wire(&buf, false).await?;
        self.state.sent_head = true;
        self.state.tunnel = establish;
        if establish {
            self.state.incoming = BodyLength::default();
            self.state.outgoing = BodyLength::default();
        } else {
            self.state.outgoing = BodyLength::response(&self.state.method, status, declared);
            if self.state.method == "CONNECT" {
                // Discard optimistic tunnel bytes on rejection and preserve the
                // send half for the ordinary HTTP error response.
                if let Peer::Server(c) = &self.peer {
                    c.stop_unread_request_body(self.state.id);
                }
                self.state.read_done = true;
            }
        }
        Ok(())
    }

    fn ensure_data_writable(&self) -> Result<(), HttpError> {
        if !self.state.sent_head || self.state.send_state != SendState::Open {
            self.state.send_state.fin_accepted()?;
            return Err(h3_message_error("stream is not open for DATA"));
        }
        Ok(())
    }

    /// Accept up to one 16 KiB DATA frame without waiting for peer flow-control credit.
    /// Returns the number of caller bytes accepted. A zero with nonempty input means
    /// the preceding frame still needs credit. Read a peer event or call [`Self::drive`]
    /// before retrying the unaccepted suffix. Reads also advance the buffered frame.
    pub async fn try_send_data(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        self.ready()?;
        self.ensure_data_writable()?;
        let count = data.len().min(16384);
        let new_total = self.state.outgoing.total_after(count as u64)?;
        self.state.interrupted = true;
        let result = async {
            self.flush_data_prefix().await?;
            if !self.state.pending_send.is_empty() || data.is_empty() {
                return Ok(0);
            }
            let mut wire = Vec::new();
            H3Frame::Data(data[..count].to_vec()).encode(&mut wire)?;
            self.state.outgoing.transferred = new_total;
            self.state.pending_send = Bytes::from(wire);
            self.flush_data_prefix().await?;
            Ok(count)
        }
        .await;
        match result {
            Ok(n) => {
                self.state.interrupted = false;
                Ok(n)
            }
            Err(e) if self.handle_peer_stop(&e).await => Err(e),
            Err(e) => Err(self.fail(e).await),
        }
    }

    async fn flush_data_prefix(&mut self) -> Result<(), HttpError> {
        let fin = self.state.send_state == SendState::FinPending;
        if self.state.pending_send.is_empty() && !fin {
            return Ok(());
        }
        let n = match &mut self.peer {
            Peer::Client(c) => {
                c.quic_mut()
                    .stream_send(self.state.id, &self.state.pending_send, fin)?
            }
            Peer::Server(c) => {
                c.exchange_send_prefix(self.state.id, &self.state.pending_send, fin)
                    .await?
            }
        };
        self.state.pending_send.advance(n);
        // QUIC accepts FIN only when it accepts the entire suffix, including
        // the zero-length case. A short write leaves both DATA and FIN resumable.
        let accepted_fin = fin && self.state.pending_send.is_empty();
        if accepted_fin {
            self.state.send_state = SendState::FinAccepted;
            // Cancelling the flush cannot undo FIN. A later view can drain it.
            self.state.interrupted = false;
            #[cfg(test)]
            if std::mem::take(&mut self.state.timeout_after_fin) {
                return Err(HttpError::Quic(starfish_quic::QuicError::Io(
                    std::io::ErrorKind::TimedOut.into(),
                )));
            }
        }
        if n != 0 || accepted_fin {
            match &mut self.peer {
                Peer::Client(c) => c.flush_pending().await?,
                Peer::Server(c) => c.flush_endpoint_connection().await?,
            }
        }
        Ok(())
    }

    // Only transport progress can be retried here. A parser failure still
    // retires the exchange, including after the local FIN was accepted.
    async fn drive_error(&mut self, error: HttpError) -> HttpError {
        if self.state.send_state == SendState::FinAccepted && error.is_retryable_quic_io_readiness()
        {
            return error;
        }
        self.fail(error).await
    }

    async fn advance_pending_send(&mut self) -> Result<(), HttpError> {
        if let Err(e) = self.flush_data_prefix().await {
            if !self.handle_peer_stop(&e).await {
                return Err(self.drive_error(e).await);
            }
        }
        Ok(())
    }

    /// Drive incoming QUIC feedback and retry the pending DATA prefix. Use this
    /// when waiting for send credit without expecting an inbound HTTP event.
    pub async fn drive(&mut self) -> Result<(), HttpError> {
        self.ready()?;
        let result = match &mut self.peer {
            Peer::Client(c) => c.poll().await,
            Peer::Server(c) => c.poll().await,
        };
        if let Err(e) = result {
            return Err(self.drive_error(e).await);
        }
        self.advance_pending_send().await
    }

    /// Send a body chunk under QUIC flow control. Progress is visible before FIN.
    /// The client shares one 30-second write budget across any pending suffix
    /// and all new frames. While blocked it services earlier stream-type deadlines.
    /// This call does not read peer DATA. If both peers block here with full
    /// receive windows, neither can return credit before timeout. For duplex
    /// traffic, alternate [`Self::try_send_data`] with [`Self::try_recv`].
    pub async fn send_data(&mut self, data: &[u8]) -> Result<(), HttpError> {
        self.ready()?;
        self.ensure_data_writable()?;
        self.state.outgoing.advance(data.len() as u64)?;
        let started = Instant::now();
        for chunk in data.chunks(16384) {
            let mut buf = Vec::new();
            H3Frame::Data(chunk.to_vec()).encode(&mut buf)?;
            self.write_wire_since(&buf, false, started).await?;
        }
        Ok(())
    }

    /// Queue FIN after the last accepted DATA without waiting for peer flow-control credit.
    /// A false result seals the write half to new DATA. Continue reading or driving the
    /// exchange and retry until true. A true result means QUIC accepted FIN.
    /// Call [`Self::finish_send`] to drain queued frames before ceasing to drive
    /// the connection, also after a retryable flush error following FIN acceptance.
    /// A peer stop before FIN makes both finish methods return
    /// an error while the opposite direction remains readable.
    pub async fn try_finish_send(&mut self) -> Result<bool, HttpError> {
        self.ready()?;
        if self.state.send_state.fin_accepted()? {
            return Ok(true);
        }
        if !self.state.sent_head {
            return Err(h3_message_error("missing initial headers"));
        }
        self.state.outgoing.finish()?;
        self.state.send_state = SendState::FinPending;
        self.state.interrupted = true;
        match self.flush_data_prefix().await {
            Ok(()) => {
                self.state.interrupted = false;
                self.state.send_state.fin_accepted()
            }
            Err(e) if self.handle_peer_stop(&e).await => Err(e),
            Err(e) => Err(self.drive_error(e).await),
        }
    }

    /// Close the local sending half and drive this stream's queued DATA and FIN
    /// through congestion, including after [`Self::try_finish_send`] returns true.
    /// Writing a pending suffix and draining the queue after FIN acceptance
    /// have separate 30-second budgets. A drain timeout preserves the accepted
    /// FIN, so another call can resume draining without sending it twice.
    /// A terminal error retires the exchange. Closing a connection can
    /// discard queued frames, so an empty queue alone cannot confirm FIN.
    /// A peer STOP_SENDING after FIN acceptance completes the drain
    /// successfully even if the peer cancels the remaining queued bytes.
    /// Peer ACKs may arrive later. This call does not consume inbound DATA.
    /// When both peers have pending writes, waiting here without reading can
    /// exhaust both receive windows until timeout. Use [`Self::try_finish_send`]
    /// and [`Self::try_recv`] while the peer still needs receive credit.
    pub async fn finish_send(&mut self) -> Result<(), HttpError> {
        self.ready()?;
        if self.state.send_state.fin_accepted()? {
            return self.flush_finished_stream().await;
        }
        if !self.state.sent_head {
            return Err(h3_message_error("missing initial headers"));
        }
        self.state.outgoing.finish()?;
        self.write_wire(&[], true).await
    }

    fn awaiting_connect_decision(&self) -> bool {
        matches!(self.peer, Peer::Server(_))
            && self.state.method == "CONNECT"
            && !self.state.sent_head
    }

    async fn connect_decision_pending(&mut self) -> Result<bool, HttpError> {
        if !self.awaiting_connect_decision() {
            return Ok(false);
        }
        // STOP_SENDING can arrive before the first response write is tried.
        if let Peer::Server(server) = &mut self.peer {
            if server.exchange_send_stopped(self.state.id).await? {
                self.cancel(error::H3_REQUEST_CANCELLED)?;
                return Err(HttpError::H3Stream {
                    code: error::H3_REQUEST_CANCELLED,
                    message: "peer stopped the response before the CONNECT decision".into(),
                });
            }
        }
        Ok(true)
    }

    /// Receive the next event. A DATA event can contain a fragment of a wire frame.
    /// Calling this before the server sends its final CONNECT response returns
    /// a recoverable `H3_MESSAGE_ERROR`. The server can still send the response
    /// and continue reading. [`Self::try_recv`] returns `Pending` until that decision.
    /// If the peer stops the response first, the exchange is retired instead.
    pub async fn recv(&mut self) -> Result<Option<H3Event>, HttpError> {
        self.ready()?;
        if self.connect_decision_pending().await? {
            return Err(h3_message_error(
                "send final CONNECT response before reading tunnel data",
            ));
        }
        // Keep the initial header deadline active across feedback waits.
        let _headers = self.header_deadline();
        loop {
            if let Poll::Ready(event) = self.try_recv().await? {
                return Ok(event);
            }
            self.drive().await?;
        }
    }

    fn header_deadline(&self) -> Option<super::server::DeadlineScope> {
        match &self.peer {
            Peer::Server(c) if !self.state.received_head => {
                c.request_deadline(self.state.id, self.state.started)
            }
            _ => None,
        }
    }

    /// Consume buffered input without waiting for another QUIC datagram. A duplex relay
    /// can try both directions before calling [`Self::drive`] when neither progresses.
    pub async fn try_recv(&mut self) -> Result<Poll<Option<H3Event>>, HttpError> {
        self.ready()?;
        if self.connect_decision_pending().await? {
            // Leave even coalesced DATA untouched until the server accepts the tunnel.
            return Ok(Poll::Pending);
        }
        if self.state.read_done {
            return Ok(Poll::Ready(None));
        }
        // Driver views can assemble a request header across many selections.
        // All selections use the original stream start time, including QPACK.
        let headers = self.header_deadline();
        self.advance_pending_send().await?;
        self.state.interrupted = true;
        match self.next_event().await {
            Ok(event) => {
                if let Some(Err(e)) = headers.as_ref().map(|scope| scope.remaining()) {
                    return Err(self.fail(e).await);
                }
                self.state.interrupted = false;
                self.state.read_done = matches!(event, Poll::Ready(None));
                Ok(event)
            }
            Err(e) => Err(self.fail(e).await),
        }
    }

    async fn fail(&mut self, error: HttpError) -> HttpError {
        let code = match self.peer {
            Peer::Client(_) => stream_reset_code_for_error(&error),
            Peer::Server(_) => request_stream_reset_code_for_error(&error),
        };
        let cleanup = self.cancel(code).err();
        let error = select_outbound_request_cleanup_error(error, cleanup, self.state.id);
        let result = match &mut self.peer {
            Peer::Client(c) => c.terminalize_connection_result::<()>(Err(error)).await,
            Peer::Server(c) => c.terminalize_connection_result::<()>(Err(error)).await,
        };
        result.expect_err("terminalizing an error preserves failure")
    }

    async fn read_available(&mut self) -> Result<bool, HttpError> {
        let mut buf = [0; 16384];
        let (n, fin) = match &mut self.peer {
            Peer::Client(c) => {
                let quic = c.quic_mut();
                let result = quic.stream_recv(self.state.id, &mut buf).map_err(|e| {
                    message_stream_receive_error(MessageRole::Response, self.state.id, e)
                })?;
                if result == (0, false) {
                    ensure_message_stream_receive_active(
                        MessageRole::Response,
                        self.state.id,
                        || Ok(quic.is_stream_receive_active(self.state.id)),
                    )?;
                }
                result
            }
            Peer::Server(c) => {
                c.exchange_read_once(
                    self.state.id,
                    (!self.state.received_head).then_some(self.state.started),
                    &mut buf,
                )
                .await?
            }
        };
        self.state.wire.extend_from_slice(&buf[..n]);
        self.state.fin = fin;
        Ok(n != 0 || fin)
    }

    async fn decode_fields(&mut self, block: &[u8]) -> Result<H3HeaderFields, HttpError> {
        match &mut self.peer {
            Peer::Client(c) => c.decode_header_block_wait(self.state.id, block).await,
            Peer::Server(c) => c.decode_header_block_wait(self.state.id, block).await,
        }
    }

    fn receive_headers(&mut self, mut fields: H3HeaderFields) -> Result<H3Event, HttpError> {
        if self.state.received_head {
            match self.peer {
                Peer::Client(_) => validate_response_trailers(&fields)?,
                Peer::Server(_) => validate_request_trailers(&fields)?,
            }
            self.state.received_trailers = true;
            return Ok(H3Event::Trailers(fields));
        }
        match self.peer {
            Peer::Client(_) => {
                let status = validate_response_fields(&fields)?;
                self.state.tunnel = self.state.method == "CONNECT" && status.is_success();
                if self.state.tunnel {
                    // RFC 9110 §9.3.6: ignore even a conflicting or nonnumeric
                    // Content-Length. HTTP/3 field syntax was still validated.
                    fields.retain(|(name, _)| name != "content-length");
                    self.state.incoming = BodyLength::default();
                    self.state.outgoing = BodyLength::default();
                } else {
                    let declared = response_content_length(&fields, status)?;
                    if status.is_informational() {
                        self.state.informational += 1;
                        if self.state.informational > crate::MAX_INFORMATIONAL_RESPONSES {
                            return Err(h3_message_error("too many informational responses"));
                        }
                        return Ok(H3Event::Informational(fields));
                    }
                    self.state.incoming =
                        BodyLength::response(&self.state.method, status, declared);
                }
            }
            Peer::Server(_) => {
                self.state.method = validate_request_headers(&fields)?
                    .method
                    .expect("validated method")
                    .to_owned();
                self.state.incoming =
                    BodyLength::request(&self.state.method, parse_content_length(&fields)?);
            }
        }
        self.state.received_head = true;
        Ok(H3Event::Headers(fields))
    }

    async fn next_event(&mut self) -> Result<Poll<Option<H3Event>>, HttpError> {
        loop {
            if self.state.frame.is_none() {
                if let Some((kind, len, header_bytes)) = frame_header(&self.state.wire) {
                    validate_message_frame_type(kind)?;
                    if kind == 1 && (self.state.received_trailers || self.state.tunnel) {
                        return Err(h3_connection_frame_unexpected(
                            "unexpected trailing HEADERS",
                        ));
                    }
                    if kind == 0 && (!self.state.received_head || self.state.received_trailers) {
                        return Err(h3_connection_frame_unexpected("DATA outside message body"));
                    }
                    if kind == 5 && (matches!(self.peer, Peer::Server(_)) || self.state.tunnel) {
                        return Err(h3_connection_frame_unexpected("unexpected PUSH_PROMISE"));
                    }
                    self.state
                        .limits
                        .charge(kind, len, header_bytes, Instant::now())?;
                    if kind == 0 {
                        self.state.incoming.advance(len)?;
                    }
                    self.state.wire.advance(header_bytes);
                    self.state.frame = Some((kind, len));
                }
            }
            if let Some((kind, len)) = self.state.frame {
                if kind != 1 && kind != 5 {
                    let n = len.min(self.state.wire.len() as u64);
                    let part = self.state.wire.split_to(n as usize).freeze();
                    if n == len {
                        self.state.frame = None;
                    } else {
                        self.state.frame = Some((kind, len - n));
                    }
                    if kind == 0 && n != 0 {
                        return Ok(Poll::Ready(Some(H3Event::Data(part))));
                    }
                    if self.state.frame.is_none() {
                        continue;
                    }
                } else if len <= self.state.wire.len() as u64 {
                    let payload = self.state.wire.split_to(len as usize).freeze();
                    self.state.frame = None;
                    if kind == 1 {
                        let fields = self.decode_fields(&payload).await?;
                        return self
                            .receive_headers(fields)
                            .map(|event| Poll::Ready(Some(event)));
                    }
                    let (id, n) =
                        decode_varint(&payload).map_err(|_| h3_frame_error("truncated push ID"))?;
                    let fields = self.decode_fields(&payload[n..]).await?;
                    if let Peer::Client(c) = &mut self.peer {
                        c.store_promised_push(id, fields)?;
                    }
                    continue;
                }
            }
            if self.state.fin {
                if self.state.frame.is_some() || !self.state.wire.is_empty() {
                    return Err(h3_frame_error("truncated HTTP/3 frame"));
                }
                if !self.state.received_head {
                    return Err(h3_message_error("missing initial headers"));
                }
                self.state.incoming.finish()?;
                return Ok(Poll::Ready(None));
            }
            if !self.read_available().await? {
                return Ok(Poll::Pending);
            }
        }
    }
}

fn frame_header(buf: &[u8]) -> Option<(u64, u64, usize)> {
    let (kind, n) = decode_varint(buf).ok()?;
    let (length, m) = decode_varint(&buf[n..]).ok()?;
    Some((kind, length, n + m))
}

impl Drop for H3Exchange<'_> {
    fn drop(&mut self) {
        if !matches!(self.state, Storage::Owned(_)) {
            return;
        }
        if let Peer::Server(c) = &mut self.peer {
            c.forget_exchange_priority(self.state.id);
        }
        if self.state.retired {
            return;
        }
        if self.state.send_state == SendState::FinAccepted && !self.state.read_done {
            match &mut self.peer {
                Peer::Server(c) => c.stop_unread_request_body(self.state.id),
                Peer::Client(c) => {
                    let _ = c.cleanup_exchange(
                        self.state.id,
                        ExchangeCleanup::StopResponse(error::H3_REQUEST_CANCELLED),
                    );
                }
            }
            return;
        }
        if self.state.read_done
            && matches!(
                self.state.send_state,
                SendState::PeerStopped | SendState::FinAccepted
            )
        {
            if let Peer::Client(c) = &mut self.peer {
                c.complete_exchange(self.state.id);
            }
        } else {
            let _ = self.cancel(error::H3_REQUEST_CANCELLED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::connection::text_fields;
    use crate::h3::test_support::make_configs;
    use crate::{H3Client, H3Server};
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::reactor::Reactor;
    use std::{cell::Cell, rc::Rc, time::Duration};

    #[test]
    fn control_error_during_fin_drain_retires_the_exchange() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let queued = reactor.create_event();
        let ready = queued.clone();
        let test = reactor.spawn_with_result(async move {
            let (mut sc, cc) = make_configs();
            sc.initial_max_stream_data = 128 * 1024;
            let mut listener =
                starfish_quic::QuicListener::bind("127.0.0.1:0".parse().unwrap(), sc)
                    .await
                    .unwrap();
            let address = listener.local_addr().unwrap();
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = H3Client::connect(address, "localhost", cc).await.unwrap();
                    let mut stream = client
                        .open_exchange(&text_fields(&[
                            (":method", "POST"),
                            (":scheme", "https"),
                            (":authority", "localhost"),
                            (":path", "/"),
                        ]))
                        .await
                        .unwrap();
                    let id = stream.stream_id();
                    stream.send_data(&vec![42; 64 * 1024]).await.unwrap();
                    assert!(stream.try_finish_send().await.unwrap());
                    let Peer::Client(c) = &mut stream.peer else {
                        unreachable!()
                    };
                    assert!(c.quic_mut().has_pending_stream_data(id));
                    ready.signal();
                    let err = stream.finish_send().await.unwrap_err();
                    assert!(
                        matches!(
                            err,
                            HttpError::H3Connection {
                                code: error::H3_FRAME_UNEXPECTED,
                                ..
                            }
                        ),
                        "{err:?}"
                    );
                    assert!(stream.state.retired);
                    assert!(stream.finish_send().await.is_err());
                    assert!(stream.try_finish_send().await.is_err());
                    drop(stream);
                    let conn = client.connection_mut();
                    assert!(!conn.quic_mut().has_pending_stream_data(id));
                    assert!(conn.flush_finished_stream(id).await.is_err());
                })
            });
            let mut server = listener.accept().await.unwrap();
            // Withhold ACKs until the upload FIN is congestion blocked, then
            // send a control stream with two empty SETTINGS frames.
            queued.cooperative_wait().await;
            let id = server.open_uni_stream().unwrap();
            server
                .stream_send_all(id, &[0, 4, 0, 4, 0], false)
                .await
                .unwrap();
            server.flush().await.unwrap();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn early_response_upload_drains_after_fin_acceptance() {
        check_upload_after_response(Response::Complete);
    }

    #[test]
    fn stopped_response_keeps_request_readable_through_fin() {
        check_upload_after_response(Response::Stopped);
    }

    #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
    #[test]
    fn deferred_response_stop_preserves_queued_upload_through_fin() {
        check_upload_after_response(Response::Unread);
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Response {
        Complete,
        Stopped,
        #[cfg(all(feature = "lifecycle-test-support", starfish_quic_unstable_test_hooks))]
        Unread,
    }

    fn check_upload_after_response(response: Response) {
        let stop_response = response == Response::Stopped;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let resume = reactor.create_event();
        let queued = resume.clone();
        let done = reactor.create_event();
        let received = done.clone();
        let test = reactor.spawn_with_result(async move {
            let (mut config, cc) = make_configs();
            // This fixture withholds all feedback until the 64 KiB upload
            // and its FIN have been accepted. Only congestion should block.
            config.initial_max_stream_data = 128 * 1024;
            let mut listener = H3Server::bind("127.0.0.1:0".parse().unwrap(), config)
                .await
                .unwrap();
            let address = listener.local_addr();
            let size = if stop_response { 4 } else { 64 * 1024 };
            let client = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    let mut client = H3Client::connect(address, "localhost", cc).await.unwrap();
                    let mut stream = client
                        .open_exchange(&text_fields(&[
                            (":method", "POST"),
                            (":scheme", "https"),
                            (":authority", "localhost"),
                            (":path", "/"),
                        ]))
                        .await
                        .unwrap();
                    let id = stream.stream_id();
                    assert!(matches!(
                        stream.recv().await.unwrap(),
                        Some(H3Event::Headers(_))
                    ));
                    if stop_response {
                        let Peer::Client(c) = &mut stream.peer else {
                            unreachable!()
                        };
                        assert!(c
                            .quic_mut()
                            .abandon_stream_receive(id, error::H3_NO_ERROR)
                            .unwrap());
                        c.flush_pending().await.unwrap();
                    } else if response == Response::Complete {
                        assert!(stream.recv().await.unwrap().is_none());
                    }
                    stream.send_data(&vec![42; size]).await.unwrap();
                    if !stop_response {
                        stream.state.timeout_after_fin = true;
                        let error = stream.try_finish_send().await.unwrap_err();
                        assert!(error.is_retryable_quic_io_readiness());
                    }
                    assert!(stream.try_finish_send().await.unwrap());
                    if !stop_response {
                        let Peer::Client(c) = &mut stream.peer else {
                            unreachable!()
                        };
                        assert!(c.quic_mut().has_pending_stream_data(id));
                    }
                    queued.signal();
                    #[cfg(all(
                        feature = "lifecycle-test-support",
                        starfish_quic_unstable_test_hooks
                    ))]
                    if response == Response::Unread {
                        let Peer::Client(c) = &mut stream.peer else {
                            unreachable!()
                        };
                        c.preload_cancelled_receive_capacity_for_test(0);
                        drop(stream);
                        let c = client.connection_mut();
                        assert_eq!(c.request_method(id), Some("POST"));
                        assert!(c.quic_mut().is_stream_receive_active(id));
                        c.preload_cancelled_receive_capacity_for_test(usize::MAX);
                        c.poll_control().await.unwrap();
                        assert_eq!(c.request_method(id), None);
                        assert!(!c.quic_mut().is_stream_receive_active(id));
                        assert!(c.quic_mut().has_pending_stream_data(id));
                        c.flush_finished_stream(id).await.unwrap();
                        received.cooperative_wait().await;
                        return;
                    }
                    stream.finish_send().await.unwrap();
                    let Peer::Client(c) = &mut stream.peer else {
                        unreachable!()
                    };
                    assert!(!c.quic_mut().has_pending_stream_data(id));
                    // Keep the owner alive without driving the transport again.
                    received.cooperative_wait().await;
                })
            });
            let mut conn = listener.accept().await.unwrap();
            let (_, mut stream) = conn.accept_exchange().await.unwrap();
            stream
                .send_response_headers(&text_fields(&[(":status", "200")]))
                .await
                .unwrap();
            if response == Response::Complete {
                stream.finish_send().await.unwrap();
            }
            // Withhold feedback until the client has enqueued its entire upload.
            resume.cooperative_wait().await;
            let deadline = Instant::now() + crate::h3::test_support::test_phase_timeout();
            if stop_response {
                let id = stream.stream_id();
                loop {
                    let Peer::Server(s) = &mut stream.peer else {
                        unreachable!()
                    };
                    if s.exchange_send_stopped(id).await.unwrap() {
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    stream.drive().await.unwrap();
                }
                assert!(matches!(
                    stream.send_data(b"tail").await,
                    Err(HttpError::Quic(starfish_quic::QuicError::Transport(
                        starfish_quic::TransportErrorCode::StreamStateError,
                        _
                    )))
                ));
                assert!(stream.state.send_state == SendState::PeerStopped);
                assert!(stream.finish_send().await.is_err());
            }
            let mut body = Vec::new();
            loop {
                assert!(Instant::now() < deadline, "missing upload FIN");
                match stream.try_recv().await.unwrap() {
                    Poll::Ready(Some(H3Event::Data(bytes))) => body.extend_from_slice(&bytes),
                    Poll::Ready(None) => break,
                    Poll::Pending => stream.drive().await.unwrap(),
                    other => panic!("unexpected upload event {other:?}"),
                }
            }
            assert_eq!(body, vec![42; size]);
            done.signal();
            client.await;
        });
        reactor.run();
        test.unwrap_result();
    }

    #[test]
    fn streaming_limits_bound_retained_sections_and_work_independently_of_volume() {
        let mut limits = StreamingLimits::new(MessageRole::Request, (None, 12));
        let start = limits.window_start;
        for _ in 0..2 {
            assert!(limits.charge(0, 64 * 1024 * 1024, 5, start).is_ok());
            assert!(limits.charge(1, 10, 2, start).is_ok());
        }
        assert!(matches!(
            limits.charge(5, 11, 2, start),
            Err(HttpError::H3RequestFramingTooLarge { limit: 12 })
        ));
        limits.frames = StreamingLimits::FRAMES_PER_SECOND;
        for _ in 0..=StreamingLimits::FRAMES_PER_SECOND {
            limits.charge(0, 1, 2, start).unwrap();
        }
        assert_eq!(limits.frames, StreamingLimits::FRAMES_PER_SECOND);
        assert!(matches!(
            limits.charge(0, 0, 2, start),
            Err(HttpError::H3Stream {
                code: error::H3_EXCESSIVE_LOAD,
                ..
            })
        ));
        assert!(limits
            .charge(0, 0, 2, start + Duration::from_secs(1))
            .is_ok());
    }

    #[test]
    fn accepted_post_reads_body_after_its_header_budget_has_elapsed() {
        crate::h3::test_support::prepare_clock_history(Duration::from_secs(11));
        let _ = rustls::crypto::ring::default_provider().install_default();
        let reactor = Reactor::new();
        let (server_config, client_config) = make_configs();
        let address = Rc::new(Cell::new(None));
        let bound_address = address.clone();
        let bound = reactor.create_event();
        let listening = bound.clone();
        let server = reactor.spawn_with_result(async move {
            let mut server = H3Server::bind("127.0.0.1:0".parse().unwrap(), server_config).await.unwrap();
            bound_address.set(Some(server.local_addr()));
            bound.signal();
            let mut connection = server.accept().await.unwrap();
            connection.set_request_read_timeout(Duration::from_secs(10));
            let (_, mut exchange) = connection.accept_exchange().await.unwrap();
            exchange.state.started = Instant::now() - Duration::from_secs(11);
            exchange.send_response_headers(&text_fields(&[(":status", "200")])).await.unwrap();
            assert!(matches!(exchange.recv().await.unwrap(), Some(H3Event::Data(data)) if data == "part"));
            assert!(exchange.recv().await.unwrap().is_none());
            exchange.finish_send().await.unwrap();
            // A prohibited HEADERS is identifiable even without its QPACK payload.
            for (trailers, tunnel) in [(true, false), (false, true)] {
                exchange.state.received_trailers = trailers;
                exchange.state.tunnel = tunnel;
                exchange.state.wire.clear();
                exchange.state.wire.extend_from_slice(&[1, 1]);
                assert!(matches!(exchange.next_event().await, Err(HttpError::H3Connection { code: error::H3_FRAME_UNEXPECTED, .. })));
            }
            exchange.state.tunnel = false;
            exchange.state.received_trailers = false;
            exchange.state.received_head = false;
            exchange.state.fin = false;
            exchange.state.wire.clear();
            assert!(matches!(exchange.next_event().await, Err(HttpError::H3Stream {code: error::H3_REQUEST_CANCELLED, ..})));
        });
        let client = reactor.spawn_with_result(async move {
            listening.cooperative_wait().await;
            let mut client = H3Client::connect(address.get().unwrap(), "localhost", client_config)
                .await
                .unwrap();
            let mut exchange = client
                .open_exchange(&text_fields(&[
                    (":method", "POST"),
                    (":scheme", "https"),
                    (":authority", "localhost"),
                    (":path", "/"),
                ]))
                .await
                .unwrap();
            assert!(matches!(
                exchange.recv().await.unwrap(),
                Some(H3Event::Headers(_))
            ));
            exchange.send_data(b"part").await.unwrap();
            exchange.finish_send().await.unwrap();
            assert!(exchange.recv().await.unwrap().is_none());
        });
        reactor.run();
        server.unwrap_result();
        client.unwrap_result();
    }
}
