//! HTTP/3 frame encoding and decoding (RFC 9114 §7).
//!
//! HTTP/3 frames are carried inside QUIC streams and use variable-length
//! integer encoding for frame type and length. `MessageStreamLengthTracker`
//! accounts declared response DATA lengths and retained framing cost
//! incrementally. The framing budget includes encoded framing, non-DATA
//! payloads, and one retained [`H3Frame`] value per frame; its next frame
//! offset may lie beyond the buffered prefix after a complete header, but each
//! header is charged exactly once before scanning resumes. Frame types that
//! are forbidden on request/response streams are rejected from that header,
//! before waiting for or decoding their declared payload.

use crate::error::HttpError;
use starfish_quic::{decode_varint as quic_decode_varint, encode_varint};

/// HTTP/3 frame types.
#[derive(Debug, Clone, PartialEq)]
pub enum H3Frame {
    /// DATA frame (type 0x00) — carries request/response body.
    Data(Vec<u8>),
    /// HEADERS frame (type 0x01) — QPACK-encoded header block.
    Headers(Vec<u8>),
    /// CANCEL_PUSH frame (type 0x03).
    CancelPush(u64),
    /// SETTINGS frame (type 0x04).
    Settings(Vec<H3Setting>),
    /// PUSH_PROMISE frame (type 0x05).
    PushPromise { push_id: u64, headers: Vec<u8> },
    /// GOAWAY frame (type 0x07).
    GoAway(u64),
    /// MAX_PUSH_ID frame (type 0x0d).
    MaxPushId(u64),
    /// PRIORITY_UPDATE request frame (RFC 9218 §7.2, type 0xF0700).
    PriorityUpdateRequest { stream_id: u64, value: Vec<u8> },
    /// PRIORITY_UPDATE push frame (RFC 9218 §7.2, type 0xF0701).
    PriorityUpdatePush { push_id: u64, value: Vec<u8> },
    /// Unknown/reserved frame type — skip.
    Unknown { frame_type: u64, data: Vec<u8> },
}

/// A single HTTP/3 setting key-value pair.
#[derive(Debug, Clone, PartialEq)]
pub struct H3Setting {
    pub id: u64,
    pub value: u64,
}

/// Well-known HTTP/3 setting identifiers.
pub mod setting_id {
    /// QPACK max table capacity.
    pub const QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
    /// Max header list size.
    pub const MAX_FIELD_SECTION_SIZE: u64 = 0x06;
    /// QPACK blocked streams.
    pub const QPACK_BLOCKED_STREAMS: u64 = 0x07;
}

// Frame/setting identifiers reserved by RFC 9114 because they were used by HTTP/2.
// Receipt of any of these is a connection error (H3_FRAME_UNEXPECTED for frame
// types per §7.2.8; H3_SETTINGS_ERROR for setting IDs per §7.2.4.1 / §11.6) — they
// must be rejected, NOT skipped like generic unknown/extension frames.
pub(crate) fn is_reserved_http2_setting_id(setting_id: u64) -> bool {
    matches!(setting_id, 0x00 | 0x02 | 0x03 | 0x04 | 0x05)
}

fn is_reserved_http2_frame_type(frame_type: u64) -> bool {
    matches!(frame_type, 0x02 | 0x06 | 0x08 | 0x09)
}

fn is_control_frame_type(frame_type: u64) -> bool {
    matches!(frame_type, 0x03 | 0x04 | 0x07 | 0x0d | 0x0f0700 | 0x0f0701)
}

pub(super) fn validate_message_frame_type(frame_type: u64) -> Result<(), HttpError> {
    if is_reserved_http2_frame_type(frame_type) {
        return Err(crate::h3::h3_connection_frame_unexpected(format!(
            "reserved HTTP/2 frame type 0x{frame_type:02x}",
        )));
    }
    if is_control_frame_type(frame_type) {
        return Err(crate::h3::h3_connection_frame_unexpected(format!(
            "control frame type 0x{frame_type:x} on request stream",
        )));
    }
    Ok(())
}

impl H3Frame {
    /// Encode this frame into the given buffer.
    pub fn encode(&self, buf: &mut Vec<u8>) -> Result<(), HttpError> {
        match self {
            Self::Data(data) => {
                encode_varint(0x00, buf).map_err(HttpError::Quic)?;
                encode_varint(data.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(data);
            }
            Self::Headers(data) => {
                encode_varint(0x01, buf).map_err(HttpError::Quic)?;
                encode_varint(data.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(data);
            }
            Self::CancelPush(push_id) => {
                encode_varint(0x03, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                encode_varint(*push_id, &mut payload).map_err(HttpError::Quic)?;
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::Settings(settings) => {
                encode_varint(0x04, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                for s in settings {
                    encode_varint(s.id, &mut payload).map_err(HttpError::Quic)?;
                    encode_varint(s.value, &mut payload).map_err(HttpError::Quic)?;
                }
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::PushPromise { push_id, headers } => {
                encode_varint(0x05, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                encode_varint(*push_id, &mut payload).map_err(HttpError::Quic)?;
                payload.extend_from_slice(headers);
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::GoAway(id) => {
                encode_varint(0x07, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                encode_varint(*id, &mut payload).map_err(HttpError::Quic)?;
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::MaxPushId(id) => {
                encode_varint(0x0d, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                encode_varint(*id, &mut payload).map_err(HttpError::Quic)?;
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::PriorityUpdateRequest { stream_id, value } => {
                encode_varint(0x0f0700, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                encode_varint(*stream_id, &mut payload).map_err(HttpError::Quic)?;
                payload.extend_from_slice(value);
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::PriorityUpdatePush { push_id, value } => {
                encode_varint(0x0f0701, buf).map_err(HttpError::Quic)?;
                let mut payload = Vec::new();
                encode_varint(*push_id, &mut payload).map_err(HttpError::Quic)?;
                payload.extend_from_slice(value);
                encode_varint(payload.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(&payload);
            }
            Self::Unknown { frame_type, data } => {
                encode_varint(*frame_type, buf).map_err(HttpError::Quic)?;
                encode_varint(data.len() as u64, buf).map_err(HttpError::Quic)?;
                buf.extend_from_slice(data);
            }
        }

        Ok(())
    }

    /// Decode a single frame from the buffer.
    ///
    /// Returns `(frame, bytes_consumed)` or an error.
    /// Returns `Ok(None)` if there aren't enough bytes yet.
    pub fn decode(buf: &[u8]) -> Result<Option<(Self, usize)>, HttpError> {
        let mut pos = 0;

        let (frame_type, n) = match decode_varint(&buf[pos..]) {
            Some(v) => v,
            None => return Ok(None),
        };
        pos += n;

        let (length, n) = match decode_varint(&buf[pos..]) {
            Some(v) => v,
            None => return Ok(None),
        };
        pos += n;

        let length = usize::try_from(length)
            .map_err(|_| crate::h3::h3_frame_error("frame length exceeds platform usize"))?;
        if buf.len() - pos < length {
            return Ok(None); // need more data
        }

        let payload = &buf[pos..pos + length];
        pos += length;

        let frame = match frame_type {
            frame_type if is_reserved_http2_frame_type(frame_type) => {
                return Err(crate::h3::h3_connection_frame_unexpected(format!(
                    "reserved HTTP/2 frame type 0x{frame_type:02x}",
                )));
            }
            0x00 => Self::Data(payload.to_vec()),
            0x01 => Self::Headers(payload.to_vec()),
            0x03 => Self::CancelPush(decode_exact_varint_payload(payload, "CANCEL_PUSH")?),
            0x04 => {
                let mut settings = Vec::new();
                let mut sp = 0;
                while sp < payload.len() {
                    let (id, n) = decode_varint(&payload[sp..])
                        .ok_or_else(|| crate::h3::h3_frame_error("truncated SETTINGS id"))?;
                    sp += n;
                    let (value, n) = decode_varint(&payload[sp..])
                        .ok_or_else(|| crate::h3::h3_frame_error("truncated SETTINGS value"))?;
                    sp += n;
                    settings.push(H3Setting { id, value });
                }
                Self::Settings(settings)
            }
            0x05 => {
                let (push_id, n) = decode_varint(payload)
                    .ok_or_else(|| crate::h3::h3_frame_error("truncated PUSH_PROMISE"))?;
                Self::PushPromise {
                    push_id,
                    headers: payload[n..].to_vec(),
                }
            }
            0x07 => Self::GoAway(decode_exact_varint_payload(payload, "GOAWAY")?),
            0x0d => Self::MaxPushId(decode_exact_varint_payload(payload, "MAX_PUSH_ID")?),
            0x0f0700 => {
                let (stream_id, n) = decode_varint(payload).ok_or_else(|| {
                    crate::h3::h3_frame_error("truncated PRIORITY_UPDATE request")
                })?;
                Self::PriorityUpdateRequest {
                    stream_id,
                    value: payload[n..].to_vec(),
                }
            }
            0x0f0701 => {
                let (push_id, n) = decode_varint(payload)
                    .ok_or_else(|| crate::h3::h3_frame_error("truncated PRIORITY_UPDATE push"))?;
                Self::PriorityUpdatePush {
                    push_id,
                    value: payload[n..].to_vec(),
                }
            }
            _ => Self::Unknown {
                frame_type,
                data: payload.to_vec(),
            },
        };

        Ok(Some((frame, pos)))
    }
}

/// Decode all frames from a stream that has reached FIN.
///
/// Returns an error if the buffer ends with a partial frame instead of a
/// complete frame boundary.
pub(crate) fn decode_all_frames_at_eof(buf: &[u8]) -> Result<Vec<H3Frame>, HttpError> {
    let mut frames = Vec::new();
    let mut pos = 0;

    while pos < buf.len() {
        match H3Frame::decode(&buf[pos..])? {
            Some((frame, consumed)) => {
                frames.push(frame);
                pos += consumed;
            }
            None => {
                return Err(crate::h3::h3_frame_error(
                    "truncated HTTP/3 frame at end of stream",
                ));
            }
        }
    }

    Ok(frames)
}

/// Incrementally accounts declared message DATA length and retained framing
/// cost without waiting for frame payload bytes to arrive.
///
/// The same accounting bounds buffered responses on the client and buffered
/// requests on the server; the message role only selects which typed policy
/// error an exceeded limit reports.
///
/// `next_frame_offset` may point beyond the currently buffered prefix while a
/// frame payload is incomplete. Its header has already been charged exactly
/// once; scanning resumes at the next frame boundary after enough bytes arrive.
#[derive(Debug)]
pub(crate) struct MessageStreamLengthTracker {
    role: crate::h3::MessageRole,
    next_frame_offset: usize,
    body_bytes: usize,
    framing_bytes: usize,
    body_limit: usize,
    framing_limit: usize,
}

impl MessageStreamLengthTracker {
    pub(crate) fn new(
        role: crate::h3::MessageRole,
        body_limit: usize,
        framing_limit: usize,
    ) -> Self {
        Self {
            role,
            next_frame_offset: 0,
            body_bytes: 0,
            framing_bytes: 0,
            body_limit,
            framing_limit,
        }
    }

    /// Buffer a request or response, charging complete frame headers as soon as they arrive.
    /// The reader drives the transport when this stream is pending. Other streams
    /// may remain active for any number of polls before this one receives more data.
    pub(crate) async fn read_to_fin(
        self,
        receive: impl AsyncFnMut(&mut [u8]) -> Result<(usize, bool), HttpError>,
    ) -> Result<Vec<u8>, HttpError> {
        self.read_after_prefix(Vec::new(), false, receive).await
    }

    /// Resume a buffered sibling at its exact wire offset. Recheck the prefix
    /// against the limits in force when the caller selects this response.
    pub(crate) async fn read_after_prefix(
        mut self,
        mut accumulated: Vec<u8>,
        fin_received: bool,
        mut receive: impl AsyncFnMut(&mut [u8]) -> Result<(usize, bool), HttpError>,
    ) -> Result<Vec<u8>, HttpError> {
        self.observe(&accumulated)?;
        if fin_received {
            return Ok(accumulated);
        }
        let mut buf = vec![0; 16384];
        loop {
            let (n, fin) = receive(&mut buf).await?;
            if n > 0 {
                accumulated.extend_from_slice(&buf[..n]);
                self.observe(&accumulated)?;
            }
            if fin {
                return Ok(accumulated);
            }
        }
    }

    fn body_limit_error(&self) -> HttpError {
        match self.role {
            crate::h3::MessageRole::Request => HttpError::RawRequestBodyTooLarge {
                limit: self.body_limit,
            },
            crate::h3::MessageRole::Response => HttpError::RawResponseBodyTooLarge {
                limit: self.body_limit,
            },
        }
    }

    fn framing_limit_error(&self) -> HttpError {
        match self.role {
            crate::h3::MessageRole::Request => HttpError::H3RequestFramingTooLarge {
                limit: self.framing_limit,
            },
            crate::h3::MessageRole::Response => HttpError::H3ResponseFramingTooLarge {
                limit: self.framing_limit,
            },
        }
    }

    pub(crate) fn observe(&mut self, buf: &[u8]) -> Result<(), HttpError> {
        loop {
            if self.next_frame_offset >= buf.len() {
                return Ok(());
            }

            let frame_start = self.next_frame_offset;
            let (frame_type, type_bytes) = match decode_varint(&buf[frame_start..]) {
                Some(decoded) => decoded,
                None => return Ok(()),
            };
            let length_start = frame_start + type_bytes;
            let (length, length_bytes) = match decode_varint(&buf[length_start..]) {
                Some(decoded) => decoded,
                None => return Ok(()),
            };
            let payload_start = length_start + length_bytes;
            let header_bytes = payload_start - frame_start;

            let length = self.charge_header(frame_type, length, header_bytes)?;
            self.next_frame_offset = payload_start.checked_add(length).ok_or_else(|| {
                crate::h3::h3_frame_error("frame boundary exceeds platform usize")
            })?;
        }
    }

    pub(super) fn charge_header(
        &mut self,
        frame_type: u64,
        length: u64,
        header_bytes: usize,
    ) -> Result<usize, HttpError> {
        validate_message_frame_type(frame_type)?;

        let framing_increment = (header_bytes as u64)
            .checked_add(if frame_type == 0x00 { 0 } else { length })
            .and_then(|bytes| bytes.checked_add(std::mem::size_of::<H3Frame>() as u64))
            .ok_or_else(|| crate::h3::h3_frame_error("frame accounting overflow"))?;

        if frame_type == 0x00 && length > self.body_limit.saturating_sub(self.body_bytes) as u64 {
            return Err(self.body_limit_error());
        }
        if framing_increment > self.framing_limit.saturating_sub(self.framing_bytes) as u64 {
            return Err(self.framing_limit_error());
        }
        let length = usize::try_from(length)
            .map_err(|_| crate::h3::h3_frame_error("frame length exceeds platform usize"))?;
        if frame_type == 0x00 {
            self.body_bytes += length;
        }
        self.framing_bytes += usize::try_from(framing_increment)
            .expect("validated framing increment fits the remaining usize budget");
        Ok(length)
    }
}

// ─── Variable-length integer decoding ────────────────────────────────
//
// Encoding uses `starfish_quic::packet::encode_varint` directly (re-imported above).
// Decoding wraps the QUIC version to return `Option` instead of `Result`.

/// Decode a variable-length integer. Returns `(value, bytes_consumed)` or `None`.
fn decode_varint(buf: &[u8]) -> Option<(u64, usize)> {
    quic_decode_varint(buf).ok()
}

fn decode_exact_varint_payload(payload: &[u8], label: &str) -> Result<u64, HttpError> {
    let (value, consumed) = decode_varint(payload)
        .ok_or_else(|| crate::h3::h3_frame_error(format!("truncated {label}")))?;
    if consumed != payload.len() {
        return Err(crate::h3::h3_connection_error(
            crate::h3::error::H3_FRAME_ERROR,
            "H3_FRAME_ERROR",
            format!("{label} frame has trailing bytes"),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for &v in &[0u64, 37, 63, 64, 16383, 16384, 1073741823, 1073741824] {
            let mut buf = Vec::new();
            encode_varint(v, &mut buf).unwrap();
            let (decoded, len) = decode_varint(&buf).unwrap();
            assert_eq!(decoded, v);
            assert_eq!(len, buf.len());
        }
    }

    #[test]
    fn data_frame_roundtrip() {
        let frame = H3Frame::Data(b"hello".to_vec());
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();

        let (decoded, consumed) = H3Frame::decode(&buf).unwrap().unwrap();
        assert_eq!(consumed, buf.len());
        assert_eq!(decoded, frame);
    }

    #[test]
    fn derived_framing_default_accepts_packet_sized_fragmentation_at_large_ceilings() {
        // A compliant sender fragmenting a 256 MiB response into
        // QUIC-packet-sized (~1200 byte) DATA frames retains a few bytes of
        // header plus one in-memory `H3Frame` value per frame. The derived
        // default (ceiling / 8 = 32 MiB) accepts that fragmentation with
        // ample margin, while the fixed 8 MiB floor alone would reject it —
        // exactly the gap the derivation closes without weakening the
        // proportional retained-memory bound.
        let raw_ceiling = 256 * 1024 * 1024usize;
        let frame_payload = 1200usize;
        let frame_count = raw_ceiling.div_ceil(frame_payload);
        // Type varint (1 byte for 0x00) plus length varint (2 bytes for 1200).
        let header_bytes = 3usize;
        let per_frame_cost = header_bytes + std::mem::size_of::<H3Frame>();
        let total_framing_cost = frame_count * per_frame_cost;

        let derived = crate::h3::derived_framing_default(
            raw_ceiling,
            crate::h3::MAX_H3_RESPONSE_FRAMING_SIZE,
        );
        assert_eq!(derived, raw_ceiling / 8);
        assert!(
            total_framing_cost <= derived,
            "packet-sized fragmentation must fit the derived budget \
             ({total_framing_cost} > {derived})"
        );
        assert!(
            total_framing_cost > crate::h3::MAX_H3_RESPONSE_FRAMING_SIZE,
            "the fixed floor alone would already accept this workload, \
             so the derivation would be unnecessary"
        );
    }

    #[test]
    fn pending_message_survives_unrelated_transport_progress() {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

        for role in [
            crate::h3::MessageRole::Request,
            crate::h3::MessageRole::Response,
        ] {
            let mut polls = 0;
            let bytes = MessageStreamLengthTracker::new(role, 1, usize::MAX)
                .read_to_fin(async |buf| {
                    polls += 1;
                    match polls {
                        1 => {
                            buf[..2].copy_from_slice(&[0, 1]);
                            Ok((2, false))
                        }
                        2..=1025 => Ok((0, false)),
                        _ => {
                            buf[0] = b'x';
                            Ok((1, true))
                        }
                    }
                })
                .unwrap_result()
                .unwrap();
            assert_eq!(bytes, [0, 1, b'x']);
        }
    }

    #[test]
    fn response_stream_tracker_rejects_aggregate_data_length_from_the_header() {
        let mut encoded = Vec::new();
        H3Frame::Headers(vec![1, 2, 3])
            .encode(&mut encoded)
            .unwrap();
        H3Frame::Data(b"abc".to_vec()).encode(&mut encoded).unwrap();
        encode_varint(0x00, &mut encoded).unwrap();
        encode_varint(2, &mut encoded).unwrap();

        let mut tracker =
            MessageStreamLengthTracker::new(crate::h3::MessageRole::Response, 4, usize::MAX);
        let error = tracker.observe(&encoded).unwrap_err();

        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert_eq!(tracker.body_bytes, 3);
    }

    #[test]
    fn response_stream_tracker_handles_fragmented_headers_and_exact_boundary() {
        let mut encoded = Vec::new();
        H3Frame::Data(b"body".to_vec())
            .encode(&mut encoded)
            .unwrap();
        let retained_cost = 2 + std::mem::size_of::<H3Frame>();
        let mut tracker =
            MessageStreamLengthTracker::new(crate::h3::MessageRole::Response, 4, retained_cost);

        tracker.observe(&encoded[..1]).unwrap();
        assert_eq!(tracker.body_bytes, 0);
        tracker.observe(&encoded[..2]).unwrap();
        assert_eq!(tracker.body_bytes, 4);
        tracker.observe(&encoded).unwrap();
        assert_eq!(tracker.body_bytes, 4);
        assert_eq!(tracker.framing_bytes, retained_cost);
    }

    #[test]
    fn response_stream_tracker_rejects_large_unknown_frame_from_its_header() {
        let mut encoded = Vec::new();
        encode_varint(0x21, &mut encoded).unwrap();
        encode_varint(1 << 40, &mut encoded).unwrap();
        let mut tracker =
            MessageStreamLengthTracker::new(crate::h3::MessageRole::Response, usize::MAX, 32);

        let error = tracker.observe(&encoded).unwrap_err();

        assert!(matches!(
            error,
            HttpError::H3ResponseFramingTooLarge { limit: 32 }
        ));
        assert_eq!(tracker.framing_bytes, 0);
    }

    #[test]
    fn response_stream_tracker_rejects_forbidden_frames_before_payload_or_budget() {
        for frame_type in [0x02, 0x04] {
            let mut encoded = Vec::new();
            encode_varint(frame_type, &mut encoded).unwrap();
            encode_varint(1 << 40, &mut encoded).unwrap();
            let mut tracker =
                MessageStreamLengthTracker::new(crate::h3::MessageRole::Response, usize::MAX, 1);

            let error = tracker.observe(&encoded).unwrap_err();

            assert!(matches!(
                error,
                HttpError::H3Connection {
                    code: crate::h3::error::H3_FRAME_UNEXPECTED,
                    ..
                }
            ));
            assert_eq!(tracker.framing_bytes, 0);
            assert_eq!(tracker.next_frame_offset, 0);
        }
    }

    #[test]
    fn response_stream_tracker_charges_zero_length_data_headers() {
        let mut encoded = Vec::new();
        H3Frame::Data(Vec::new()).encode(&mut encoded).unwrap();
        H3Frame::Data(Vec::new()).encode(&mut encoded).unwrap();
        let one_frame_cost = 2 + std::mem::size_of::<H3Frame>();
        let mut tracker = MessageStreamLengthTracker::new(
            crate::h3::MessageRole::Response,
            0,
            one_frame_cost * 2 - 1,
        );

        let error = tracker.observe(&encoded).unwrap_err();

        assert!(matches!(
            error,
            HttpError::H3ResponseFramingTooLarge { limit }
                if limit == one_frame_cost * 2 - 1
        ));
        assert_eq!(tracker.body_bytes, 0);
        assert_eq!(tracker.framing_bytes, one_frame_cost);
    }

    #[test]
    fn response_stream_tracker_charges_retained_frame_metadata_at_the_header() {
        let mut encoded = Vec::new();
        H3Frame::Data(Vec::new()).encode(&mut encoded).unwrap();
        H3Frame::Data(Vec::new()).encode(&mut encoded).unwrap();
        let one_frame_cost = 2 + std::mem::size_of::<H3Frame>();
        let mut tracker =
            MessageStreamLengthTracker::new(crate::h3::MessageRole::Response, 0, one_frame_cost);

        let error = tracker.observe(&encoded).unwrap_err();

        assert!(matches!(
            error,
            HttpError::H3ResponseFramingTooLarge { limit }
                if limit == one_frame_cost
        ));
        assert_eq!(tracker.framing_bytes, one_frame_cost);
        assert_eq!(tracker.next_frame_offset, 2);
    }

    #[test]
    fn response_stream_tracker_accepts_many_small_data_frames_with_explicit_budgets() {
        const FRAME_COUNT: usize = 128;
        let mut encoded = Vec::new();
        for _ in 0..FRAME_COUNT {
            H3Frame::Data(vec![b'x']).encode(&mut encoded).unwrap();
        }
        let framing_limit = FRAME_COUNT * (2 + std::mem::size_of::<H3Frame>());
        let mut tracker = MessageStreamLengthTracker::new(
            crate::h3::MessageRole::Response,
            FRAME_COUNT,
            framing_limit,
        );

        tracker.observe(&encoded).unwrap();

        assert_eq!(tracker.body_bytes, FRAME_COUNT);
        assert_eq!(tracker.framing_bytes, framing_limit);
        assert_eq!(tracker.next_frame_offset, encoded.len());
    }

    #[test]
    fn response_stream_tracker_classifies_huge_data_length_as_a_body_limit() {
        let mut encoded = Vec::new();
        encode_varint(0x00, &mut encoded).unwrap();
        encode_varint(u64::from(u32::MAX) + 1, &mut encoded).unwrap();
        let mut tracker = MessageStreamLengthTracker::new(crate::h3::MessageRole::Response, 4, 64);

        let error = tracker.observe(&encoded).unwrap_err();

        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert_eq!(tracker.body_bytes, 0);
    }

    #[test]
    fn headers_frame_roundtrip() {
        let frame = H3Frame::Headers(vec![1, 2, 3, 4]);
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();

        let (decoded, _) = H3Frame::decode(&buf).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn settings_frame_roundtrip() {
        let frame = H3Frame::Settings(vec![
            H3Setting {
                id: setting_id::QPACK_MAX_TABLE_CAPACITY,
                value: 4096,
            },
            H3Setting {
                id: setting_id::MAX_FIELD_SECTION_SIZE,
                value: 16384,
            },
        ]);
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();

        let (decoded, _) = H3Frame::decode(&buf).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn goaway_frame_roundtrip() {
        let frame = H3Frame::GoAway(42);
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();

        let (decoded, _) = H3Frame::decode(&buf).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn priority_update_request_roundtrip() {
        let frame = H3Frame::PriorityUpdateRequest {
            stream_id: 9,
            value: b"u=1, i".to_vec(),
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();

        let (decoded, _) = H3Frame::decode(&buf).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn incomplete_returns_none() {
        let frame = H3Frame::Data(b"test".to_vec());
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();

        // Feed only part of the frame
        assert!(H3Frame::decode(&buf[..2]).unwrap().is_none());
    }

    #[test]
    fn decode_all_frames_at_eof_rejects_truncated_frame() {
        let frame = H3Frame::Data(b"hello".to_vec());
        let mut buf = Vec::new();
        frame.encode(&mut buf).unwrap();
        buf.pop();

        let err = decode_all_frames_at_eof(&buf).unwrap_err();
        assert!(matches!(
            err,
            HttpError::H3Connection {
                code: crate::h3::error::H3_FRAME_ERROR,
                message,
            } if message.contains("truncated HTTP/3 frame")
        ));
    }

    #[test]
    fn unknown_frame_type() {
        let mut buf = Vec::new();
        encode_varint(0xff, &mut buf).unwrap(); // unknown type
        encode_varint(3, &mut buf).unwrap();
        buf.extend_from_slice(b"abc");

        let (decoded, _) = H3Frame::decode(&buf).unwrap().unwrap();
        match decoded {
            H3Frame::Unknown { frame_type, data } => {
                assert_eq!(frame_type, 0xff);
                assert_eq!(data, b"abc");
            }
            _ => panic!("expected Unknown frame"),
        }
    }

    #[test]
    fn reserved_http2_frame_type_is_rejected() {
        let mut buf = Vec::new();
        encode_varint(0x06, &mut buf).unwrap();
        encode_varint(0, &mut buf).unwrap();

        let err = H3Frame::decode(&buf).unwrap_err();
        assert!(matches!(
            err,
            HttpError::H3Connection {
                code: crate::h3::error::H3_FRAME_UNEXPECTED,
                ..
            }
        ));
    }

    #[test]
    fn cancel_push_rejects_trailing_bytes() {
        let mut buf = Vec::new();
        encode_varint(0x03, &mut buf).unwrap();
        let mut payload = Vec::new();
        encode_varint(7, &mut payload).unwrap();
        payload.push(0);
        encode_varint(payload.len() as u64, &mut buf).unwrap();
        buf.extend_from_slice(&payload);

        let err = H3Frame::decode(&buf).unwrap_err();
        assert!(matches!(
            err,
            HttpError::H3Connection {
                code: crate::h3::error::H3_FRAME_ERROR,
                ..
            }
        ));
    }

    #[test]
    fn goaway_rejects_trailing_bytes() {
        let mut buf = Vec::new();
        encode_varint(0x07, &mut buf).unwrap();
        let mut payload = Vec::new();
        encode_varint(4, &mut payload).unwrap();
        payload.push(0);
        encode_varint(payload.len() as u64, &mut buf).unwrap();
        buf.extend_from_slice(&payload);

        let err = H3Frame::decode(&buf).unwrap_err();
        assert!(matches!(
            err,
            HttpError::H3Connection {
                code: crate::h3::error::H3_FRAME_ERROR,
                ..
            }
        ));
    }

    #[test]
    fn max_push_id_rejects_trailing_bytes() {
        let mut buf = Vec::new();
        encode_varint(0x0d, &mut buf).unwrap();
        let mut payload = Vec::new();
        encode_varint(9, &mut payload).unwrap();
        payload.push(0);
        encode_varint(payload.len() as u64, &mut buf).unwrap();
        buf.extend_from_slice(&payload);

        let err = H3Frame::decode(&buf).unwrap_err();
        assert!(matches!(
            err,
            HttpError::H3Connection {
                code: crate::h3::error::H3_FRAME_ERROR,
                ..
            }
        ));
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn decode_rejects_frame_length_larger_than_usize() {
        let mut buf = Vec::new();
        encode_varint(0x00, &mut buf).unwrap();
        encode_varint(u32::MAX as u64 + 1, &mut buf).unwrap();

        let err = H3Frame::decode(&buf).unwrap_err();
        assert!(matches!(
            err,
            HttpError::H3Connection {
                code: crate::h3::error::H3_FRAME_ERROR,
                message,
            } if message.contains("frame length exceeds platform usize")
        ));
    }
}
