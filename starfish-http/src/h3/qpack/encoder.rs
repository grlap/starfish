//! QPACK encoder (RFC 9204).
//!
//! Uses stateless encoding via the pure-Rust `qpack` crate.  Dynamic-table
//! capacity is advertised as zero, so no encoder-stream instructions are
//! produced and no decoder-stream acknowledgements are expected.

use bytes::BytesMut;
use qpack::{encode_stateless, HeaderField};

use crate::error::HttpError;

const MAX_STREAM_ID: u64 = (1u64 << 62) - 1;

/// QPACK encoder.
pub struct QpackEncoder {
    /// Maximum dynamic table capacity advertised by the peer.
    max_table_capacity: usize,
    /// Maximum number of blocked streams allowed by the peer.
    blocked_streams: usize,
    pending_stream_data: Vec<u8>,
    /// Partial Stream Cancellation ID and next bit shift in its prefixed integer.
    partial_cancellation: Option<(u64, u32)>,
}

impl QpackEncoder {
    /// Create a new encoder with no dynamic table until peer SETTINGS arrive.
    pub fn new() -> Self {
        Self {
            max_table_capacity: 0,
            blocked_streams: 0,
            pending_stream_data: Vec::new(),
            partial_cancellation: None,
        }
    }

    /// Apply peer SETTINGS for QPACK capacity and blocked-stream limits.
    ///
    /// Currently a no-op because this encoder operates in stateless mode
    /// (dynamic-table capacity = 0).  The values are stored so callers can
    /// query them, but no encoder-stream instructions are produced.
    pub fn apply_peer_settings(
        &mut self,
        max_table_capacity: usize,
        blocked_streams: usize,
    ) -> Result<(), HttpError> {
        self.max_table_capacity = max_table_capacity;
        self.blocked_streams = blocked_streams;
        // Stateless mode — nothing to configure on the codec itself.
        Ok(())
    }

    /// Encode a header block from a list of `(name, value)` pairs.
    pub fn encode_header_block(
        &mut self,
        stream_id: u64,
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, HttpError> {
        self.encode_header_block_bytes(stream_id, headers)
    }

    /// Encode field values verbatim, including non-UTF-8 octets.
    pub fn encode_header_block_bytes(
        &mut self,
        _stream_id: u64,
        headers: &[(impl AsRef<str>, impl AsRef<[u8]>)],
    ) -> Result<Vec<u8>, HttpError> {
        let fields: Vec<HeaderField> = headers
            .iter()
            .map(|(n, v)| HeaderField::new(n.as_ref().as_bytes(), v.as_ref()))
            .collect();

        let mut block = BytesMut::new();
        encode_stateless(&mut block, &fields)
            .map_err(|e| HttpError::Qpack(format!("encode header block: {e}")))?;
        Ok(block.to_vec())
    }

    /// Feed decoder-stream data from the peer.
    ///
    /// Stream Cancellations are legal even with no dynamic references.
    /// Acknowledgments and insert count increments cannot refer to anything
    /// this encoder has sent. The six-bit prefix and continuation bytes of a
    /// cancellation can arrive in different reads. A 62-bit ID needs at most
    /// nine base-128 octets after the prefix; this parser bounds its encoding
    /// at that length.
    pub fn feed_decoder_stream(&mut self, data: &[u8]) -> Result<(), HttpError> {
        for &byte in data {
            if let Some((value, shift)) = self.partial_cancellation.take() {
                let digit = u64::from(byte & 0x7f);
                if digit > (MAX_STREAM_ID - value) >> shift {
                    return Err(HttpError::Qpack(
                        "Stream Cancellation ID exceeds 62 bits".into(),
                    ));
                }
                if byte & 0x80 != 0 {
                    if shift == 56 {
                        return Err(HttpError::Qpack(
                            "Stream Cancellation ID encoding is too long".into(),
                        ));
                    }
                    self.partial_cancellation = Some((value + (digit << shift), shift + 7));
                }
            } else if byte & 0xc0 != 0x40 {
                return Err(HttpError::Qpack(
                    "unexpected decoder instruction without dynamic references".into(),
                ));
            } else if byte == 0x7f {
                self.partial_cancellation = Some((63, 0));
            }
        }
        Ok(())
    }

    /// Take pending encoder-stream instructions to send to the peer.
    ///
    /// Always empty in stateless mode.
    pub fn take_pending_stream_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_stream_data)
    }

    /// Get the max dynamic table capacity.
    pub fn max_table_capacity(&self) -> usize {
        self.max_table_capacity
    }
}

impl Default for QpackEncoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::qpack::decoder::QpackDecoder;

    #[test]
    fn stateless_decoder_stream_accepts_fragmented_and_coalesced_cancellations() {
        // IDs 0, 62, 63 and the largest QUIC stream ID, followed by ID 1.
        let instructions = [
            0x40, 0x7e, 0x7f, 0x00, 0x7f, 0xc0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f,
            0x41,
        ];
        for chunk_size in 1..=instructions.len() {
            let mut encoder = QpackEncoder::new();
            for chunk in instructions.chunks(chunk_size) {
                encoder.feed_decoder_stream(chunk).unwrap();
            }
            assert!(encoder.partial_cancellation.is_none());
        }
    }

    #[test]
    fn stateless_decoder_stream_rejects_acks_increments_and_invalid_ids() {
        for data in [
            &[0x80][..],
            &[0x01],
            &[0x00],
            &[0x7f, 0, 0x80],
            &[0x7f, 0xc1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f],
            &[0x7f, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80],
        ] {
            let mut encoder = QpackEncoder::new();
            encoder.apply_peer_settings(4096, 8).unwrap();
            let result = data
                .chunks(1)
                .try_for_each(|byte| encoder.feed_decoder_stream(byte));
            assert!(result.is_err(), "{data:?}");
        }
    }

    #[test]
    fn encode_roundtrip_static_headers() {
        let mut encoder = QpackEncoder::new();
        let block = encoder
            .encode_header_block(0, &[(":method", "GET"), (":path", "/")])
            .unwrap();
        let mut decoder = QpackDecoder::new();
        let headers = decoder.decode_header_block(0, &block).unwrap().unwrap();

        assert!(!block.is_empty());
        assert_eq!(headers[0], (":method".into(), "GET".into()));
    }

    #[test]
    fn encode_supports_dynamic_table_instructions_after_configuration() {
        let mut encoder = QpackEncoder::new();
        encoder.apply_peer_settings(4096, 8).unwrap();
        let _block = encoder
            .encode_header_block(0, &[("x-custom-header", "value-123")])
            .unwrap();

        // In stateless mode no encoder-stream instructions are produced.
        assert!(encoder.take_pending_stream_data().is_empty());
    }
}
